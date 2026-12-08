//! 活动统计窗口：年报版式（纸白 + 墨黑 + 单一藏蓝）。
//!
//! 三页：键鼠 / 活动历史 / 应用使用。整页只用矩形、1px 细线和文字，
//! 没有阴影、圆角、渐变——一是这套版式本来就不需要，二是 GDI 画它们最贵。
//!
//! 绘制入口是 [`paint`]，它只依赖 `HDC` 和数据快照，不碰窗口消息；
//! 窗口代码（[`open`]）只负责建窗、双缓冲、命中测试。这样同一份绘制代码
//! 既能给正式窗口用，也能在离屏 DIB 上渲染出来核对像素。

use windows_sys::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, CreateFontW, CreatePen, CreateSolidBrush,
    DeleteDC, DeleteObject, DrawTextW, FillRect, GetDC, GetMonitorInfoW, GetTextExtentPoint32W,
    InvalidateRect, LineTo, MonitorFromPoint, MoveToEx, ReleaseDC, SelectObject, SetBkMode,
    SetTextColor, UpdateWindow, BITMAPINFO, BITMAPINFOHEADER, CLEARTYPE_QUALITY, DEFAULT_CHARSET,
    DIB_RGB_COLORS, FW_NORMAL, FW_SEMIBOLD, HBITMAP, HDC, HFONT, HGDIOBJ, MONITORINFO,
    MONITOR_DEFAULTTOPRIMARY, SRCCOPY, TRANSPARENT,
};
use windows_sys::Win32::Foundation::POINT;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetClientRect, GetWindowLongPtrW, GetWindowRect,
    LoadCursorW, RegisterClassW, SetWindowLongPtrW, SetWindowPos, ShowWindow, CS_HREDRAW,
    CS_VREDRAW, CW_USEDEFAULT, GWLP_USERDATA, IDC_ARROW, SWP_NOACTIVATE, SWP_NOZORDER,
    SW_SHOWNORMAL, WM_ACTIVATE, WM_CLOSE, WM_DESTROY, WM_DPICHANGED, WM_ERASEBKGND, WM_KEYDOWN,
    WM_LBUTTONDOWN, WM_PAINT, WM_RBUTTONDOWN, WM_SIZE, WNDCLASSW, WS_MAXIMIZEBOX,
    WS_OVERLAPPEDWINDOW, WS_THICKFRAME, WS_VISIBLE,
};

pub const CLASS_NAME: &str = "NetSpeedTaskbarRs.Stats";

/// 逻辑尺寸（96 DPI）。实际像素按 `scale` 放大。
const W: f32 = 900.0;
const H: f32 = 680.0;
const MARGIN: f32 = 36.0;

// ---------------------------------------------------------------- 配色

#[derive(Clone, Copy)]
pub struct Palette {
    pub paper: u32,
    pub ink: u32,
    pub ink2: u32,
    pub ink3: u32,
    pub rule: u32,
    pub rule2: u32,
    pub accent: u32,
    pub accent2: u32,
    /// 热力 0..4，0 = 无数据
    pub ramp: [u32; 5],
}

impl Palette {
    pub fn light() -> Self {
        Self {
            paper: rgb(0xFA, 0xF8, 0xF3),
            ink: rgb(0x15, 0x14, 0x0F),
            ink2: rgb(0x6E, 0x67, 0x5C),
            ink3: rgb(0x8A, 0x83, 0x78),
            rule: rgb(0xDE, 0xD6, 0xC6),
            rule2: rgb(0xE4, 0xDC, 0xCC),
            accent: rgb(0x1E, 0x3A, 0x5F),
            accent2: rgb(0x6E, 0x88, 0xA4),
            ramp: [
                rgb(0xED, 0xE7, 0xDA),
                rgb(0xDF, 0xDC, 0xD2),
                rgb(0xB7, 0xC2, 0xCE),
                rgb(0x6E, 0x88, 0xA4),
                rgb(0x1E, 0x3A, 0x5F),
            ],
        }
    }

    /// 深色版：纸换成近黑，墨反向；藏蓝提亮成可读的浅蓝。
    pub fn dark() -> Self {
        Self {
            paper: rgb(0x16, 0x16, 0x1A),
            ink: rgb(0xEF, 0xED, 0xE6),
            ink2: rgb(0xA8, 0xA2, 0x96),
            ink3: rgb(0x7C, 0x77, 0x6D),
            rule: rgb(0x33, 0x32, 0x30),
            rule2: rgb(0x27, 0x26, 0x25),
            accent: rgb(0x7F, 0xA6, 0xD9),
            accent2: rgb(0x4C, 0x6B, 0x8E),
            ramp: [
                rgb(0x22, 0x22, 0x22),
                rgb(0x2B, 0x30, 0x38),
                rgb(0x3A, 0x4A, 0x5E),
                rgb(0x54, 0x72, 0x96),
                rgb(0x7F, 0xA6, 0xD9),
            ],
        }
    }

    pub fn for_dark(dark: bool) -> Self {
        if dark {
            Self::dark()
        } else {
            Self::light()
        }
    }
}

pub fn rgb(r: u8, g: u8, b: u8) -> u32 {
    (r as u32) | ((g as u32) << 8) | ((b as u32) << 16)
}

// ---------------------------------------------------------------- 字体

pub struct Fonts {
    /// 报头「活动统计」
    pub mast: HFONT,
    /// 栏目标签（9px，大开字距）
    pub label: HFONT,
    /// 正文 / 应用名
    pub body: HFONT,
    /// 次级说明
    pub small: HFONT,
    /// 脚注 / 单位
    pub tiny: HFONT,
    /// 主数字（Cambria 46px）
    pub num: HFONT,
    /// 次级数字（Cambria 21px）
    pub num_s: HFONT,
    /// 表格数字（Cambria 13px）
    pub num_xs: HFONT,
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 版式是 900×680 逻辑像素。碰上 150% 缩放 + 1366×768 的笔记本，直接乘 1.5 就超出屏幕了，
/// 所以按显示器工作区再压一道：宁可字小一点，也别让窗口一半在屏幕外。
fn fit_scale(dpi_scale: f32) -> f32 {
    unsafe {
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..std::mem::zeroed()
        };
        let monitor = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
        let mut fit = dpi_scale;
        if !monitor.is_null() && GetMonitorInfoW(monitor, &mut info) != 0 {
            let work_w = (info.rcWork.right - info.rcWork.left).max(320) as f32;
            let work_h = (info.rcWork.bottom - info.rcWork.top).max(240) as f32;
            // 留一点边，别贴着屏幕沿
            fit = fit.min(work_w / (W + 24.0)).min(work_h / (H + 24.0));
        }
        fit.clamp(0.55, dpi_scale.max(0.55))
    }
}

fn make_font(face: &[u16], px: f32, weight: i32) -> HFONT {
    unsafe {
        CreateFontW(
            -(px.round() as i32),
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            DEFAULT_CHARSET as u32,
            0,
            0,
            CLEARTYPE_QUALITY as u32,
            0,
            face.as_ptr(),
        )
    }
}

impl Fonts {
    pub fn create(scale: f32) -> Self {
        let sans = wide("Microsoft YaHei UI");
        let face = wide("Cambria");
        let s = |v: f32| v * scale;
        Self {
            mast: make_font(&sans, s(23.0), FW_SEMIBOLD as i32),
            label: make_font(&sans, s(9.5), FW_NORMAL as i32),
            body: make_font(&sans, s(11.5), FW_NORMAL as i32),
            small: make_font(&sans, s(10.0), FW_NORMAL as i32),
            tiny: make_font(&sans, s(9.0), FW_NORMAL as i32),
            num: make_font(&face, s(46.0), FW_NORMAL as i32),
            num_s: make_font(&face, s(21.0), FW_NORMAL as i32),
            num_xs: make_font(&face, s(13.5), FW_NORMAL as i32),
        }
    }
}

impl Drop for Fonts {
    fn drop(&mut self) {
        unsafe {
            for f in [
                self.mast, self.label, self.body, self.small, self.tiny, self.num, self.num_s,
                self.num_xs,
            ] {
                DeleteObject(f as *mut _);
            }
        }
    }
}

// ---------------------------------------------------------------- 数据

/// 一屏要用的全部数字。采集层接进来之前先用 [`Snapshot::demo`] 跑通版式。
pub struct Snapshot {
    pub today_keys: u64,
    pub peak_kpm: u32,
    pub peak_apm: u32,
    pub clicks: u32,
    pub scroll: u32,
    pub week: [u32; 7],
    pub fingers: [f32; 10],
    pub correction: f32,
    /// (磨损比例, 剩余年限)
    pub life: [(f32, f32); 3],    /// 今日 24 小时按键
    pub hours: [u32; 24],
    /// 近 30 天
    pub month: Vec<u32>,
    /// 五维年度墙（365 天 × 5 维），0..4
    pub wall: [[u8; 365]; 5],
    /// 每个虚拟键的累计次数（热力图 / 十指 / 纠错都从这儿算）
    pub keys: [u32; 256],
    /// 应用使用按小时的秒数（应用页的分布图用这个，不是按键）
    pub app_hours: [u32; 24],
    /// 来源占比：代码 / 通讯 / 浏览 / 其他
    pub source_share: [f32; 4],
    pub apps: Vec<(String, u32, u32)>, // (名称, 秒, 有效比例‰)
    /// 今日前台总秒数（和 apps 同一口径）
    pub app_secs: u64,
    pub active_ratio: f32,
    pub switches: u32,
    /// 当天最长连续专注（秒）
    pub longest_focus: u32,
    pub streak_days: u32,
    pub recording: bool,
    /// 库文件大小（字节），页脚显示
    pub db_bytes: u64,
    /// 抬头日期，形如「2026 年 12 月 8 日 · 周一」
    pub date_label: String,
    /// 历史页当前范围与数据
    pub window: Window,
    /// 应用排行里不显示的程序（小写 exe 名）
    pub excluded: Vec<String>,
    /// 成就（已按进度排好，取前三条显示）
    pub achievements: Vec<AchievementView>,
    pub achieved_total: u32,
    pub achievement_total: u32,
    /// 采集线程最后一次心跳（没有过就是 None）
    pub last_beat: Option<i64>,
}

/// 历史页的时间范围
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Range {
    Today,
    Yesterday,
    Week,
    Month,
    Year,
    All,
}

impl Range {
    pub const ALL: [Range; 6] = [
        Range::Today,
        Range::Yesterday,
        Range::Week,
        Range::Month,
        Range::Year,
        Range::All,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Range::Today => "今天",
            Range::Yesterday => "昨天",
            Range::Week => "近七天",
            Range::Month => "近 30 天",
            Range::Year => "今年",
            Range::All => "全部",
        }
    }

    /// 区间标题里用的那种名字
    pub fn series_title(self) -> String {
        match self {
            Range::Today => "今天 · 每日按键".to_string(),
            Range::Yesterday => "昨天 · 每日按键".to_string(),
            Range::Week => "近七天 · 每日按键".to_string(),
            Range::Month => "近 30 天 · 每日按键".to_string(),
            Range::Year => "近一年 · 每日按键".to_string(),
            Range::All => "全部 · 每日按键".to_string(),
        }
    }
}

/// 一条成就（界面用，阈值已经在 core 里算好）
#[derive(Clone, Debug)]
pub struct AchievementView {
    pub title: String,
    pub progress: u32,
    pub target: u32,
    pub unit: String,
    pub achieved: bool,
}

/// 历史页一次查询的内容（切范围时整块换掉）
#[derive(Clone, Debug)]
pub struct Window {
    pub range: Range,
    pub keys: u64,
    pub wheel: u64,
    /// 应用前台时长（秒）
    pub app_secs: u64,
    /// 有效活跃占比
    pub active_ratio: f32,
    pub delta_keys: f32,
    pub delta_wheel: f32,
    pub delta_app: f32,
    pub delta_active: f32,
    /// 7×24 节律（计数，画的时候再归一到 5 档）
    pub rhythm: [[u32; 24]; 7],
    /// 每日按键：横轴标签 + 值
    pub series: Vec<(String, u32)>,
    /// 比如「12/02—12/08」
    pub span: String,
    /// 分钟级数据还在不在（7 天外就只剩日汇总）
    pub hours_available: bool,
    pub days_recorded: u32,
    /// 每个键的累计次数（热力图 / 十指 / 纠错）
    pub keys_by_vk: [u32; 256],
    /// 按小时的按键分布（只有 7 天内才有内容）
    pub hours: [u32; 24],
    /// 应用前台秒数按小时分布
    pub app_hours: [u32; 24],
    /// 应用排行：(名字, 秒, 有效百分比)
    pub apps: Vec<(String, u32, u32)>,
    pub clicks: u64,
    pub peak_kpm: u32,
    pub fingers: [f32; 10],
    pub correction: f32,
    pub source_share: [f32; 4],
}

impl Window {
    pub fn demo(range: Range) -> Self {
        // 点数跟着范围走：今天/昨天只有一个点，今年是 365 点
        let n = match range {
            Range::Today | Range::Yesterday => 1,
            Range::Week => 7,
            Range::Month => 30,
            Range::Year => 365,
            Range::All => 64,
        };
        let series: Vec<(String, u32)> = (0..n)
            .map(|i| {
                let v = 6_000 + ((i * 37) % 41) as u32 * 320;
                (format!("d{i}"), v)
            })
            .collect();
        let hours_available = matches!(range, Range::Today | Range::Yesterday | Range::Week);
        let mut keys_by_vk = [0u32; 256];
        for row in KEY_VKS.iter() {
            for vk in row.iter() {
                keys_by_vk[*vk as usize] = 1_200 + ((*vk as u32 * 37) % 2_600);
            }
        }
        keys_by_vk[0x20] = 4_200;
        keys_by_vk[0x08] = 105;
        let mut hours = [0u32; 24];
        for (h, v) in hours.iter_mut().enumerate() {
            *v = if (9..19).contains(&h) { 400 + (h * 97) as u32 % 700 } else { 0 };
        }
        let mut app_hours = [0u32; 24];
        for (h, v) in app_hours.iter_mut().enumerate() {
            *v = if (9..22).contains(&h) { 600 + ((h * 137) % 900) as u32 } else { 0 };
        }
        let apps = vec![
            ("Visual Studio Code".to_string(), 6_120, 78),
            ("WeChat".to_string(), 2_280, 41),
            ("文件资源管理器".to_string(), 1_440, 66),
            ("Google Chrome".to_string(), 1_080, 72),
            ("Windows Terminal".to_string(), 540, 88),
        ];
        let total: u32 = apps.iter().map(|a| a.1).sum();
        let mut fingers = [0f32; 10];
        fingers[3] = 0.19;
        fingers[6] = 0.19;
        fingers[4] = 0.17;
        fingers[2] = 0.13;
        fingers[7] = 0.14;
        fingers[1] = 0.09;
        fingers[8] = 0.06;
        fingers[0] = 0.05;
        fingers[5] = 0.04;
        fingers[9] = 0.03;
        Self {
            range,
            keys: 89_204,
            wheel: 27_136,
            clicks: 12_400,
            peak_kpm: 412,
            app_secs: total as u64,
            active_ratio: 0.68,
            delta_keys: 8.2,
            delta_wheel: 5.5,
            delta_app: -13.1,
            delta_active: -3.0,
            rhythm: [[0, 0, 0, 0, 0, 4, 18, 52, 96, 148, 132, 88, 60, 92, 126, 140, 120, 84, 40, 16, 6, 2, 0, 0]; 7],
            series,
            span: "12/02—12/08".to_string(),
            hours_available,
            days_recorded: 12,
            keys_by_vk,
            hours,
            app_hours,
            apps,
            fingers,
            correction: 0.82,
            source_share: [0.53, 0.20, 0.18, 0.09],
        }
    }
}


impl Snapshot {
    /// 选的是「今天」以外的范围吗
    fn rangy(&self) -> bool {
        self.window.range != Range::Today
    }

    /// 页面上用来修饰标题的那个词：「今日」或「近七天」
    fn scope(&self) -> &'static str {
        if self.rangy() {
            self.window.range.label()
        } else {
            "今日"
        }
    }

    fn keys_vk(&self) -> &[u32; 256] {
        if self.rangy() {
            &self.window.keys_by_vk
        } else {
            &self.keys
        }
    }

    fn total_keys(&self) -> u64 {
        if self.rangy() {
            self.window.keys
        } else {
            self.today_keys
        }
    }

    fn total_clicks(&self) -> u64 {
        if self.rangy() {
            self.window.clicks
        } else {
            self.clicks as u64
        }
    }

    fn total_wheel(&self) -> u64 {
        if self.rangy() {
            self.window.wheel
        } else {
            self.scroll as u64
        }
    }

    fn peak_kpm_now(&self) -> u32 {
        if self.rangy() {
            self.window.peak_kpm
        } else {
            self.peak_kpm
        }
    }

    fn key_hours(&self) -> &[u32; 24] {
        if self.rangy() {
            &self.window.hours
        } else {
            &self.hours
        }
    }

    fn hours_visible(&self) -> bool {
        !self.rangy() || self.window.hours_available
    }

    fn fingers_now(&self) -> &[f32; 10] {
        if self.rangy() {
            &self.window.fingers
        } else {
            &self.fingers
        }
    }

    fn correction_now(&self) -> f32 {
        if self.rangy() {
            self.window.correction
        } else {
            self.correction
        }
    }

    fn backspace_now(&self) -> u64 {
        self.keys_vk()[0x08] as u64
    }

    fn app_list(&self) -> &[(String, u32, u32)] {
        if self.rangy() {
            &self.window.apps
        } else {
            &self.apps
        }
    }

    /// 过滤掉排除名单之后的应用（排行要用的就是这个）
    fn visible_apps(&self) -> Vec<(String, u32, u32)> {
        if self.excluded.is_empty() {
            return self.app_list().to_vec();
        }
        self.app_list()
            .iter()
            .filter(|(name, _, _)| !self.excluded.iter().any(|x| x == &name.to_lowercase()))
            .cloned()
            .collect()
    }

    fn app_hours_now(&self) -> &[u32; 24] {
        if self.rangy() {
            &self.window.app_hours
        } else {
            &self.app_hours
        }
    }

    fn app_secs_now(&self) -> u64 {
        if self.rangy() {
            self.window.app_secs
        } else {
            self.app_secs
        }
    }

    fn active_now(&self) -> f32 {
        if self.rangy() {
            self.window.active_ratio
        } else {
            self.active_ratio
        }
    }

    fn source_share_now(&self) -> [f32; 4] {
        if self.rangy() {
            self.window.source_share
        } else {
            self.source_share
        }
    }

    /// 一条数据都没有的样子，用来核对空态
    #[allow(dead_code)]
    pub fn empty() -> Self {
        Self {
            today_keys: 0,
            peak_kpm: 0,
            peak_apm: 0,
            clicks: 0,
            scroll: 0,
            week: [0; 7],
            fingers: [0.0; 10],
            correction: 0.0,
            life: [(0.0, 4.0), (0.0, 4.0), (0.0, 4.0)],
            hours: [0; 24],
            month: vec![0; 30],
            wall: [[0; 365]; 5],
            keys: [0; 256],
            app_hours: [0; 24],
            source_share: [0.0; 4],
            apps: Vec::new(),
            app_secs: 0,
            active_ratio: 0.0,
            switches: 0,
            longest_focus: 0,
            streak_days: 0,
            recording: false,
            db_bytes: 0,
            date_label: "今天".to_string(),
            window: Window::demo(Range::Week),
            excluded: Vec::new(),
            achievements: Vec::new(),
            achieved_total: 0,
            achievement_total: 6,
            last_beat: None,
        }
    }

    pub fn demo() -> Self {
        let mut hours = [0u32; 24];
        let curve = [
            12u32, 7, 5, 4, 6, 20, 180, 620, 1180, 1620, 1480, 1120, 860, 1040, 1420, 1780, 1600,
            1320, 1100, 880, 640, 420, 260, 120,
        ];
        hours.copy_from_slice(&curve);
        let mut month = vec![0u32; 30];
        for (i, v) in month.iter_mut().enumerate() {
            *v = 8000 + ((i * 37) % 9) as u32 * 480;
        }
        // 演示用的按键分布：常见字母热、功能键冷
        let mut keys = [0u32; 256];
        for (ri, row) in KEY_VKS.iter().enumerate() {
            for (ci, vk) in row.iter().enumerate() {
                let base = match ri {
                    0 => 120,
                    1 => 900,
                    2 => 2_600,
                    3 => 3_100,
                    4 => 1_400,
                    _ => 800,
                };
                let wobble = ((ri * 31 + ci * 17) % 40) as u32 * 55;
                keys[*vk as usize] = base + wobble;
            }
        }
        keys[0x20] = 4_200; // 空格
        keys[0x08] = 105; // 退格
        let mut wall = [[0u8; 365]; 5];
        for d in 0..5 {
            for i in 0..365 {
                let seed = (i * 37 + d * 11) % 23;
                wall[d][i] = if seed < 3 {
                    0
                } else {
                    ((seed / 6) as u8).min(4)
                };
            }
        }
        Self {
            today_keys: 12_847,
            peak_kpm: 412,
            peak_apm: 638,
            clicks: 2_318,
            scroll: 1_942,
            week: [9_840, 11_260, 12_140, 10_420, 13_610, 6_180, 12_847],
            fingers: [0.06, 0.09, 0.13, 0.17, 0.04, 0.05, 0.19, 0.14, 0.10, 0.03],
            correction: 0.82,
            life: [(0.41, 2.4), (0.28, 2.9), (0.12, 3.5)],
            hours,
            month,
            wall,
            keys,
            // 应用页的小时分布单独一条曲线（晚上更重），别跟按键曲线共用
            app_hours: {
                let mut ah = [0u32; 24];
                for (h, v) in ah.iter_mut().enumerate() {
                    *v = if (9..22).contains(&h) {
                        600 + ((h * 137) % 900) as u32
                    } else {
                        0
                    };
                }
                ah
            },
            source_share: [0.53, 0.20, 0.18, 0.09],
            apps: vec![
                ("Visual Studio Code".into(), 6_120, 78),
                ("WeChat".into(), 2_280, 41),
                ("文件资源管理器".into(), 1_440, 66),
                ("Google Chrome".into(), 1_080, 72),
                ("Windows Terminal".into(), 540, 88),
            ],
            app_secs: 11_460,
            active_ratio: 0.68,
            switches: 146,
            longest_focus: 3_120,
            streak_days: 12,
            recording: true,
            db_bytes: 4_100_000,
            date_label: "2026 年 12 月 8 日 · 周一".to_string(),
            window: Window::demo(Range::Week),
            excluded: Vec::new(),
            achievements: vec![
                AchievementView {
                    title: "连续记录 30 天".into(),
                    progress: 12,
                    target: 30,
                    unit: "天".into(),
                    achieved: false,
                },
                AchievementView {
                    title: "累计按键 100 万".into(),
                    progress: 1_284_000,
                    target: 1_000_000,
                    unit: "键".into(),
                    achieved: true,
                },
                AchievementView {
                    title: "单日一万键".into(),
                    progress: 9_412,
                    target: 10_000,
                    unit: "键".into(),
                    achieved: false,
                },
            ],
            achieved_total: 2,
            achievement_total: 6,
            last_beat: None,
        }
    }
}

// ---------------------------------------------------------------- 绘制工具

struct Painter<'a> {
    dc: HDC,
    pal: &'a Palette,
    f: &'a Fonts,
    scale: f32,
}

impl<'a> Painter<'a> {
    fn px(&self, v: f32) -> i32 {
        (v * self.scale).round() as i32
    }

    unsafe fn fill(&self, x: f32, y: f32, w: f32, h: f32, color: u32) {
        let brush = CreateSolidBrush(color as COLORREF);
        let rect = RECT {
            left: self.px(x),
            top: self.px(y),
            right: self.px(x + w),
            bottom: self.px(y + h),
        };
        FillRect(self.dc, &rect, brush);
        DeleteObject(brush as *mut _);
    }

    unsafe fn hline(&self, x: f32, w: f32, y: f32, color: u32, thickness: f32) {
        self.fill(x, y, w, thickness.max(1.0 / self.scale), color);
    }

    /// 直线（折线图用）。GDI 的 1px 笔比 FillRect 更容易糊，所以只在画曲线时用。
    unsafe fn line(&self, x1: f32, y1: f32, x2: f32, y2: f32, color: u32, width: f32) {
        let pen = CreatePen(0, (width * self.scale).round().max(1.0) as i32, color);
        let old = SelectObject(self.dc, pen as HGDIOBJ);
        MoveToEx(self.dc, self.px(x1), self.px(y1), std::ptr::null_mut());
        LineTo(self.dc, self.px(x2), self.px(y2));
        SelectObject(self.dc, old);
        DeleteObject(pen as *mut _);
    }

    unsafe fn text_w(&self, font: HFONT, s: &str) -> f32 {
        let w = wide(s);
        let old = SelectObject(self.dc, font as HGDIOBJ);
        let mut size = windows_sys::Win32::Foundation::SIZE { cx: 0, cy: 0 };
        GetTextExtentPoint32W(self.dc, w.as_ptr(), s.encode_utf16().count() as i32, &mut size);
        SelectObject(self.dc, old);
        size.cx as f32 / self.scale
    }

    /// 在矩形里画单行文字。`align`: 0 左 / 1 中 / 2 右；垂直居中。
    unsafe fn text(&self, font: HFONT, color: u32, s: &str, x: f32, y: f32, w: f32, h: f32, align: u32) {
        if s.is_empty() || w <= 0.0 {
            return;
        }
        let text = wide(s);
        let old = SelectObject(self.dc, font as HGDIOBJ);
        SetTextColor(self.dc, color as COLORREF);
        SetBkMode(self.dc, TRANSPARENT as i32);
        let mut rc = RECT {
            left: self.px(x),
            top: self.px(y),
            right: self.px(x + w),
            bottom: self.px(y + h),
        };
        let mut flags =
            windows_sys::Win32::Graphics::Gdi::DT_SINGLELINE | windows_sys::Win32::Graphics::Gdi::DT_VCENTER;
        flags |= match align {
            1 => windows_sys::Win32::Graphics::Gdi::DT_CENTER,
            2 => windows_sys::Win32::Graphics::Gdi::DT_RIGHT,
            _ => windows_sys::Win32::Graphics::Gdi::DT_LEFT,
        };
        DrawTextW(self.dc, text.as_ptr(), -1, &mut rc, flags);
        SelectObject(self.dc, old);
    }

    unsafe fn text_right(&self, font: HFONT, color: u32, s: &str, x: f32, y: f32, w: f32, h: f32) {
        self.text(font, color, s, x, y, w, h, 2);
    }

    fn level_color(&self, level: u8) -> u32 {
        self.pal.ramp[(level as usize).min(4)]
    }
}

// ---------------------------------------------------------------- 公共骨架

const TABS: [&str; 3] = ["键鼠", "活动历史", "应用使用"];

unsafe fn chrome(p: &Painter, snap: &Snapshot, page: usize, recording: bool, toast: Option<&str>) {
    let pal = p.pal;
    p.fill(0.0, 0.0, W, H, pal.paper);

    // 报头
    p.text(p.f.mast, pal.ink, "活动统计", MARGIN, 14.0, 220.0, 34.0, 0);
    p.text(
        p.f.small,
        pal.ink3,
        &snap.date_label,
        MARGIN + 118.0,
        24.0,
        260.0,
        16.0,
        0,
    );
    p.text_right(
        p.f.small,
        pal.ink3,
        &format!("已记录 {} 天 · 全部本地", snap.streak_days),
        W - MARGIN - 260.0,
        24.0,
        260.0,
        16.0,
    );
    p.hline(MARGIN, W - MARGIN * 2.0, 60.0, pal.ink, 2.0);
    p.hline(MARGIN, W - MARGIN * 2.0, 63.5, pal.rule, 1.0);

    // 导航
    let mut x = MARGIN;
    for (i, label) in TABS.iter().enumerate() {
        let w = NAV_W[i];
        p.text(
            p.f.body,
            if i == page { pal.ink } else { pal.ink2 },
            label,
            x,
            72.0,
            w,
            20.0,
            0,
        );
        if i == page {
            p.hline(x, w, 92.0, pal.accent, 2.0);
        }
        x += w + NAV_GAP;
    }
    // 右上角两个动作
    p.text(
        p.f.small,
        pal.ink2,
        if recording { "暂停统计" } else { "开始记录" },
        ACT_PAUSE.0,
        72.0,
        ACT_PAUSE.1 - ACT_PAUSE.0,
        20.0,
        2,
    );
    p.text(
        p.f.small,
        pal.ink2,
        "统计设置",
        ACT_SETTINGS.0,
        72.0,
        ACT_SETTINGS.1 - ACT_SETTINGS.0,
        20.0,
        2,
    );

    // 页脚
    p.hline(MARGIN, W - MARGIN * 2.0, 604.0, pal.ink, 1.0);
    let status = if snap.recording {
        "口径：前台窗口按秒归属 · 空闲 15 分不计 · 锁屏不计 · 不读窗口标题"
    } else if snap.streak_days == 0 {
        "尚未开始记录 · 右上角点「开始记录」"
    } else {
        "已暂停 · 暂停期间不累计"
    };
    // 采集线程挂了 / 被系统干掉时，这里要看得出来，别让人对着不动的数字等
    let stalled = snap
        .last_beat
        .map(|beat| snap_elapsed_secs(beat) > 120)
        .unwrap_or(false);
    let (status_text, status_color) = if !snap.recording {
        (status.to_string(), pal.ink3)
    } else if stalled {
        let mins = snap
            .last_beat
            .map(|beat| snap_elapsed_secs(beat) / 60)
            .unwrap_or(0);
        (
            format!("采集可能已停止 · 最后心跳 {mins} 分钟前 · 试试重开「记录活动统计」"),
            pal.ink,
        )
    } else {
        (status.to_string(), pal.ink3)
    };
    p.text(
        p.f.tiny,
        status_color,
        toast.unwrap_or(&status_text),
        MARGIN,
        612.0,
        560.0,
        16.0,
        0,
    );
    let size = if snap.db_bytes == 0 {
        "尚未建库".to_string()
    } else if snap.db_bytes < 1024 * 1024 {
        format!("本地 SQLite · {:.0} KB", snap.db_bytes as f64 / 1024.0)
    } else {
        format!("本地 SQLite · {:.1} MB", snap.db_bytes as f64 / 1_048_576.0)
    };
    p.text_right(
        p.f.tiny,
        pal.ink3,
        &size,
        W - MARGIN - 200.0,
        612.0,
        200.0,
        16.0,
    );
}

unsafe fn col_labels(p: &Painter, x: f32, w: f32, y: f32, text: &str) {
    p.text(p.f.label, p.pal.ink3, text, x, y, w, 14.0, 0);
}

unsafe fn vertical_rule(p: &Painter, x: f32, top: f32, bottom: f32) {
    p.fill(x, top, 1.0 / p.scale, bottom - top, p.pal.rule);
}

/// 一行「标签 + 数字 + 单位」，带上方细线，返回下一行的 y
unsafe fn stat_row(
    p: &Painter,
    x: f32,
    w: f32,
    y: f32,
    label: &str,
    value: &str,
    unit: &str,
) -> f32 {
    p.hline(x, w, y, p.pal.rule2, 1.0);
    p.text(p.f.body, p.pal.ink2, label, x, y + 6.0, w * 0.6, 18.0, 0);
    let unit_w = p.text_w(p.f.tiny, unit);
    p.text_right(p.f.num_xs, p.pal.ink, value, x, y + 5.0, w - unit_w - 6.0, 20.0);
    p.text(p.f.tiny, p.pal.ink3, unit, x + w - unit_w, y + 8.0, unit_w, 16.0, 0);
    y + 34.0
}

// ---------------------------------------------------------------- 页 1：键鼠

const KEY_ROWS: [&[(&str, f32)]; 6] = [
    &[
        ("Esc", 1.0), ("F1", 1.0), ("F2", 1.0), ("F3", 1.0), ("F4", 1.0), ("F5", 1.0),
        ("F6", 1.0), ("F7", 1.0), ("F8", 1.0), ("F9", 1.0), ("F10", 1.0), ("F11", 1.0),
        ("F12", 1.0), ("PrtSc", 1.0), ("Del", 1.0),
    ],
    &[
        ("`", 1.0), ("1", 1.0), ("2", 1.0), ("3", 1.0), ("4", 1.0), ("5", 1.0), ("6", 1.0),
        ("7", 1.0), ("8", 1.0), ("9", 1.0), ("0", 1.0), ("-", 1.0), ("=", 1.0), ("⌫", 1.7),
    ],
    &[
        ("Tab", 1.7), ("Q", 1.0), ("W", 1.0), ("E", 1.0), ("R", 1.0), ("T", 1.0), ("Y", 1.0),
        ("U", 1.0), ("I", 1.0), ("O", 1.0), ("P", 1.0), ("[", 1.0), ("]", 1.0), ("\\", 1.0),
    ],
    &[
        ("Caps", 1.9), ("A", 1.0), ("S", 1.0), ("D", 1.0), ("F", 1.0), ("G", 1.0), ("H", 1.0),
        ("J", 1.0), ("K", 1.0), ("L", 1.0), (";", 1.0), ("'", 1.0), ("Enter", 2.2),
    ],
    &[
        ("Shift", 1.9), ("Z", 1.0), ("X", 1.0), ("C", 1.0), ("V", 1.0), ("B", 1.0), ("N", 1.0),
        ("M", 1.0), (",", 1.0), (".", 1.0), ("/", 1.0), ("Shift", 1.9),
    ],
    &[
        ("Ctrl", 1.3), ("Win", 1.3), ("Alt", 1.3), ("Space", 6.6), ("Alt", 1.3), ("Fn", 1.2),
        ("Ctrl", 1.3),
    ],
];

/// 示例热度：QWERTY 区热，功能键冷。真实数据接进来后换成按 VK 计数。
/// 每一格对应的虚拟键码，跟 `KEY_ROWS` 一一对应（热力图靠它取真实计数）
const KEY_VKS: [&[u16]; 6] = [
    &[
        0x1B, 0x70, 0x71, 0x72, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7A, 0x7B, 0x2C,
        0x2E,
    ],
    &[
        0xC0, 0x31, 0x32, 0x33, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39, 0x30, 0xBD, 0xBB, 0x08,
    ],
    &[
        0x09, 0x51, 0x57, 0x45, 0x52, 0x54, 0x59, 0x55, 0x49, 0x4F, 0x50, 0xDB, 0xDD, 0xDC,
    ],
    &[
        0x14, 0x41, 0x53, 0x44, 0x46, 0x47, 0x48, 0x4A, 0x4B, 0x4C, 0xBA, 0xDE, 0x0D,
    ],
    &[0xA0, 0x5A, 0x58, 0x43, 0x56, 0x42, 0x4E, 0x4D, 0xBC, 0xBE, 0xBF, 0xA1],
    &[0xA2, 0x5B, 0xA4, 0x20, 0xA5, 0x5D, 0xA3],
];

unsafe fn page_keyboard(p: &Painter, snap: &Snapshot) {
    let pal = p.pal;
    let left_w = 196.0;
    let mid_x = 254.0;
    let mid_w = 420.0;
    let right_x = 698.0;
    let right_w = 166.0;
    vertical_rule(p, 242.0, 108.0, 596.0);
    vertical_rule(p, 686.0, 108.0, 596.0);

    // 左栏
    col_labels(p, MARGIN, left_w, 108.0, &format!("{}按键", snap.scope()));
    p.text(
        p.f.num,
        pal.ink,
        &format_num(snap.total_keys()),
        MARGIN,
        124.0,
        left_w,
        56.0,
        0,
    );
    let delta = snap.window.delta_keys;
    let trend = if !snap.rangy() || delta.abs() < 0.05 {
        if snap.rangy() {
            format!("{} 天有记录", snap.window.days_recorded)
        } else {
            format!("峰值 KPM {}", snap.peak_kpm_now())
        }
    } else {
        format!(
            "较上一周期 {}{:.1}%",
            if delta > 0.0 { "+" } else { "−" },
            delta.abs()
        )
    };    p.text(p.f.small, pal.ink3, &trend, MARGIN, 180.0, left_w, 16.0, 0);

    let mut y = 206.0;
    y = stat_row(
        p,
        MARGIN,
        left_w,
        y,
        "峰值 KPM",
        &snap.peak_kpm_now().to_string(),
        "键/分",
    );
    y = stat_row(p, MARGIN, left_w, y, "峰值 APM", &snap.peak_apm.to_string(), "次/分");
    y = stat_row(
        p,
        MARGIN,
        left_w,
        y,
        "点击合计",
        &format_num(snap.total_clicks()),
        "次",
    );    let _ = stat_row(
        p,
        MARGIN,
        left_w,
        y,
        "滚轮里程",
        &format_num(snap.total_wheel()),
        "格",
    );

    // 左下：今天给七日柱，其它范围给每日曲线
    if snap.rangy() {
        col_labels(
            p,
            MARGIN,
            left_w,
            372.0,
            &format!("{} · 每日按键", snap.scope()),
        );
        let bar_top = 392.0;
        let bar_h = 92.0;
        let series = &snap.window.series;
        if series.is_empty() {
            p.text(p.f.tiny, pal.ink3, "没有记录", MARGIN, bar_top + 30.0, left_w, 14.0, 1);
        } else {
            let max = series.iter().map(|(_, v)| *v).max().unwrap_or(1).max(1) as f32;
            let n = series.len();
            let step = left_w / n as f32;
            for (i, (_, v)) in series.iter().enumerate() {
                let h = (*v as f32 / max) * bar_h;
                let bw = (step - 2.0).max(1.0);
                p.fill(
                    MARGIN + i as f32 * step,
                    bar_top + bar_h - h,
                    bw,
                    h,
                    if i + 1 == n { pal.accent } else { pal.rule },
                );
            }
        }
        p.hline(MARGIN, left_w, bar_top + bar_h, pal.rule, 1.0);
        p.text(p.f.tiny, pal.ink3, &snap.window.span, MARGIN, bar_top + bar_h + 4.0, left_w, 12.0, 0);
    } else {
        col_labels(p, MARGIN, left_w, 372.0, "近七日 · 每日按键");
        let bar_top = 392.0;
        let bar_h = 92.0;
        let max = *snap.week.iter().max().unwrap_or(&1) as f32;
        let bw = (left_w - 6.0 * 6.0) / 7.0;
        for (i, v) in snap.week.iter().enumerate() {
            let h = (*v as f32 / max) * bar_h;
            let x = MARGIN + i as f32 * (bw + 6.0);
            p.fill(x, bar_top + bar_h - h, bw, h, pal.rule);
        }
        let last = MARGIN + 6.0 * (bw + 6.0);
        let last_h = (snap.week[6] as f32 / max) * bar_h;
        p.fill(last, bar_top + bar_h - last_h, bw, last_h, pal.accent);
        p.hline(MARGIN, left_w, bar_top + bar_h, pal.rule, 1.0);
        p.text(p.f.tiny, pal.ink3, "12/02", MARGIN, bar_top + bar_h + 4.0, 40.0, 12.0, 0);
        p.text_right(
            p.f.tiny,
            pal.ink3,
            "12/08",
            MARGIN + left_w - 40.0,
            bar_top + bar_h + 4.0,
            40.0,
            12.0,
        );
    }

    // 中栏：键盘
    col_labels(
        p,
        mid_x,
        mid_w,
        108.0,
        &format!("键盘热力图 · ANSI 104 · {}累计", snap.scope()),
    );
    let gap = 1.0;
    let unit = (mid_w - 14.0 * gap) / 15.0;
    let key_h = 22.0;
    // 真实计数归一：0 次 = 空，最大值 = 最深；空键盘就整片留白
    let counts = snap.keys_vk();
    let peak = counts.iter().copied().max().unwrap_or(0);
    let mut ky = 128.0;
    for (ri, row) in KEY_ROWS.iter().enumerate() {
        let mut kx = mid_x;
        for (ci, (label, units)) in row.iter().enumerate() {
            let kw = units * unit + (units - 1.0) * gap;
            let count = KEY_VKS
                .get(ri)
                .and_then(|r| r.get(ci))
                .map(|vk| counts[*vk as usize])
                .unwrap_or(0);
            let level = if count == 0 || peak == 0 {
                0
            } else {
                ((count as f32 / peak as f32) * 4.0).ceil().clamp(1.0, 4.0) as u8
            };
            p.fill(kx, ky, kw, key_h, p.level_color(level));
            let fg = if level >= 3 { pal.paper } else { pal.ink2 };
            p.text(p.f.tiny, fg, label, kx, ky, kw, key_h, 1);
            kx += kw + gap;
        }
        ky += key_h + gap;
    }

    // 节奏（今日或所选范围）
    col_labels(
        p,
        mid_x,
        mid_w,
        300.0,
        &format!("{}节奏 · 每小时按键", snap.scope()),
    );
    let chart_top = 318.0;
    let chart_h = 70.0;
    let step = mid_w / 23.0;
    if !snap.hours_visible() {
        p.text(
            p.f.body,
            pal.ink2,
            "这段时间只有日汇总",
            mid_x,
            chart_top + 18.0,
            mid_w,
            20.0,
            1,
        );
        p.text(
            p.f.small,
            pal.ink3,
            "小时粒度保留 7 天，更早的按天记",
            mid_x,
            chart_top + 42.0,
            mid_w,
            18.0,
            1,
        );
        p.hline(mid_x, mid_w, chart_top + chart_h, pal.rule, 1.0);
    } else {
        let hours = snap.key_hours();
        let max_h = hours.iter().copied().max().unwrap_or(0).max(1) as f32;
        let mut prev: Option<(f32, f32)> = None;
        for i in 0..24 {
            let x = mid_x + i as f32 * step;
            let y = chart_top + chart_h - (hours[i] as f32 / max_h) * chart_h;
            if let Some((px, py)) = prev {
                p.line(px, py, x, y, pal.ink2, 1.0);
            }
            prev = Some((x, y));
        }
        // 峰值单点
        let peak_i = hours
            .iter()
            .enumerate()
            .max_by_key(|(_, v)| **v)
            .map(|(i, _)| i)
            .unwrap_or(0);
        let peak_x = mid_x + peak_i as f32 * step;
        let peak_y = chart_top + chart_h - (hours[peak_i] as f32 / max_h) * chart_h;
        p.fill(peak_x - 2.0, peak_y - 2.0, 4.0, 4.0, pal.accent);
        p.hline(mid_x, mid_w, chart_top + chart_h, pal.rule, 1.0);
    }
    for (i, label) in ["00", "06", "12", "18"].iter().enumerate() {
        p.text(
            p.f.tiny,
            pal.ink3,
            label,
            mid_x + i as f32 * step * 6.0,
            chart_top + chart_h + 3.0,
            24.0,
            12.0,
            0,
        );
    }

    // 读法
    p.hline(mid_x, mid_w, 520.0, pal.rule2, 1.0);
    col_labels(p, mid_x, mid_w, 528.0, "读法");
    p.text(
        p.f.small,
        pal.ink2,
        "色深 = 当日累计按键数；凌晨格子为空表示无输入。",
        mid_x,
        548.0,
        mid_w,
        18.0,
        0,
    );
    p.text(
        p.f.small,
        pal.ink2,
        "窗口关闭不中断采集，热力图打开时按当前累计重画。",
        mid_x,
        566.0,
        mid_w,
        18.0,
        0,
    );

    // 右栏：十指
    col_labels(p, right_x, right_w, 108.0, "十指负载");
    let names = ["左小", "左无", "左中", "左食", "左拇", "右拇", "右食", "右中", "右无", "右小"];
    let mut fy = 128.0;
    for (i, v) in snap.fingers_now().iter().enumerate() {
        // v 是 0..1 的占比
        let track_w = right_w - 62.0;
        p.text(p.f.tiny, pal.ink2, names[i], right_x, fy, 32.0, 14.0, 0);
        p.fill(right_x + 34.0, fy + 5.0, track_w, 5.0, pal.rule2);
        let w = track_w * (*v / 0.19).min(1.0);
        p.fill(
            right_x + 34.0,
            fy + 5.0,
            w,
            5.0,
            if *v >= 0.17 { pal.accent } else { pal.ink2 },
        );
        p.text_right(
            p.f.tiny,
            pal.ink3,
            &format!("{:.0}%", v * 100.0),
            right_x + right_w - 26.0,
            fy,
            26.0,
            14.0,
        );
        fy += 14.0;
    }

    // 纠错
    col_labels(p, right_x, right_w, 290.0, "纠错比例");
    p.text(p.f.num_s, pal.ink, &format!("{:.2}", snap.correction_now()), right_x, 306.0, 70.0, 26.0, 0);
    p.text(p.f.tiny, pal.ink3, "%", right_x + 62.0, 314.0, 12.0, 14.0, 0);
    p.text(
        p.f.tiny,
        pal.ink3,
        &format!("退格 {} 次 · 健康 < 1.5%", snap.backspace_now()),
        right_x,
        334.0,
        right_w,
        14.0,
        0,
    );

    // 寿命
    col_labels(p, right_x, right_w, 380.0, "硬件寿命");
    let life_names = ["键帽", "微动", "滚轮"];
    let mut ly = 398.0;
    for (i, (wear, years)) in snap.life.iter().enumerate() {
        p.text(p.f.tiny, pal.ink2, life_names[i], right_x, ly, 26.0, 14.0, 0);
        let track_w = right_w - 62.0;
        p.fill(right_x + 28.0, ly + 5.0, track_w, 3.0, pal.rule2);
        p.fill(right_x + 28.0, ly + 5.0, track_w * wear, 3.0, pal.ink);
        p.text_right(
            p.f.tiny,
            pal.ink3,
            &format!("{:.1} 年", years),
            right_x + right_w - 32.0,
            ly,
            32.0,
            14.0,
        );
        ly += 20.0;
    }
}

// ---------------------------------------------------------------- 页 2：活动历史

unsafe fn page_history(p: &Painter, snap: &Snapshot) {
    let pal = p.pal;
    let win = &snap.window;
    vertical_rule(p, 242.0, 108.0, 460.0);
    vertical_rule(p, 686.0, 108.0, 460.0);

    // ---- 左：时间范围（可点）
    col_labels(p, MARGIN, 196.0, 108.0, "时间范围");
    let mut y = RANGE_TOP;
    for range in Range::ALL {
        let active = range == win.range;
        if active {
            // 选中行：左边一个小方块 + 深色字，不用底色块
            p.fill(MARGIN, y + 6.0, 4.0, 4.0, pal.accent);
        }
        p.text(
            p.f.body,
            if active { pal.ink } else { pal.ink2 },
            range.label(),
            MARGIN + 10.0,
            y,
            100.0,
            18.0,
            0,
        );
        if active {
            p.text_right(p.f.tiny, pal.ink3, &win.span, MARGIN, y + 2.0, 196.0, 16.0);
        }
        p.hline(MARGIN, 196.0, y + 26.0, pal.rule2, 1.0);
        y += RANGE_ROW_H;
    }

    // ---- 左：总览环比
    col_labels(p, MARGIN, 196.0, 340.0, "总览环比");
    let active_secs = win.app_secs;
    let rows = [
        ("按键", format_num(win.keys), win.delta_keys),
        ("滚轮", format_num(win.wheel), win.delta_wheel),
        (
            "应用",
            format!("{}:{:02}", active_secs / 3600, (active_secs % 3600) / 60),
            win.delta_app,
        ),
        ("活跃", format!("{:.0}%", win.active_ratio * 100.0), win.delta_active),
    ];
    let mut cy = 362.0;
    for (name, value, delta) in rows {
        p.hline(MARGIN, 196.0, cy, pal.rule2, 1.0);
        p.text(p.f.small, pal.ink2, name, MARGIN, cy + 5.0, 70.0, 16.0, 0);
        p.text_right(p.f.num_xs, pal.ink, &value, MARGIN + 70.0, cy + 4.0, 76.0, 18.0);
        if delta.is_finite() && delta.abs() >= 0.05 {
            let up = delta > 0.0;
            let text = format!("{}{:.1}%", if up { "+" } else { "−" }, delta.abs());
            p.text_right(
                p.f.tiny,
                if up { pal.accent } else { pal.ink3 },
                &text,
                MARGIN + 150.0,
                cy + 5.0,
                46.0,
                16.0,
            );
        }
        cy += 26.0;
    }

    // ---- 中：7×24 节律
    col_labels(p, 254.0, 420.0, 108.0, "7×24 昼夜节律 · 本地时间 · 1h 分桶");
    if win.hours_available {
        for (i, label) in ["00", "06", "12", "18"].iter().enumerate() {
            p.text(
                p.f.tiny,
                pal.ink3,
                label,
                254.0 + 18.0 + i as f32 * 96.0,
                124.0,
                24.0,
                12.0,
                0,
            );
        }
        let cell = 15.0;
        let days = ["一", "二", "三", "四", "五", "六", "日"];
        let peak = win.rhythm.iter().flatten().copied().max().unwrap_or(0).max(1);
        let mut my = 140.0;
        for d in 0..7 {
            p.text(p.f.tiny, pal.ink3, days[d], 254.0, my, 16.0, cell, 0);
            for h in 0..24 {
                let count = win.rhythm[d][h];
                let level = if count == 0 {
                    0
                } else {
                    ((count as f32 / peak as f32) * 4.0).ceil().clamp(1.0, 4.0) as u8
                };
                p.fill(
                    254.0 + 18.0 + h as f32 * (cell + 1.0),
                    my,
                    cell,
                    cell,
                    p.level_color(level),
                );
            }
            my += cell + 1.0;
        }
    } else {
        p.text(
            p.f.body,
            pal.ink2,
            "这段时间只有日汇总",
            254.0,
            200.0,
            420.0,
            20.0,
            1,
        );
        p.text(
            p.f.small,
            pal.ink3,
            "小时粒度保留 7 天，更早的按天记",
            254.0,
            226.0,
            420.0,
            18.0,
            1,
        );
    }

    // ---- 中：每日按键曲线
    col_labels(p, 254.0, 420.0, 300.0, &win.range.series_title());
    if win.series.is_empty() {
        p.text(
            p.f.small,
            pal.ink3,
            "这段时间还没有记录",
            254.0,
            340.0,
            420.0,
            18.0,
            1,
        );
    } else {
        let max = win.series.iter().map(|(_, v)| *v).max().unwrap_or(1).max(1) as f32;
        let n = win.series.len();
        if n == 1 {
            // 只有一个点（今天 / 昨天）：放中间点一个圆点，别缩在左下角
            let (_, v) = win.series[0];
            let y = 396.0 - (v as f32 / max) * 80.0;
            let x = 254.0 + 210.0;
            p.fill(x - 2.5, y - 2.5, 5.0, 5.0, pal.ink);
            p.text_right(p.f.tiny, pal.ink3, &format_num(v as u64), 254.0, y - 20.0, 420.0 - 6.0, 16.0);
        } else {
            let step = 420.0 / (n - 1) as f32;
            let mut prev: Option<(f32, f32)> = None;
            for (i, (_, v)) in win.series.iter().enumerate() {
                let x = 254.0 + i as f32 * step;
                let y = 396.0 - (*v as f32 / max) * 80.0;
                if let Some((px, py)) = prev {
                    p.line(px, py, x, y, pal.ink2, 1.0);
                }
                prev = Some((x, y));
            }
            if let (Some((first, _)), Some((last, _))) = (win.series.first(), win.series.last()) {
                p.text(p.f.tiny, pal.ink3, first, 254.0, 400.0, 80.0, 14.0, 0);
                p.text_right(p.f.tiny, pal.ink3, last, 254.0, 400.0, 420.0, 14.0);
            }
        }
        p.hline(254.0, 420.0, 396.0, pal.rule, 1.0);
    }

    // ---- 右：本地成就
    col_labels(
        p,
        698.0,
        166.0,
        108.0,
        &format!(
            "本地成就 · 已达成 {}/{}",
            snap.achieved_total, snap.achievement_total
        ),
    );
    let mut ay = 128.0;
    if snap.achievements.is_empty() {
        p.text(p.f.small, pal.ink3, "开始记录后解锁", 698.0, 132.0, 166.0, 18.0, 0);
    }
    for ach in snap.achievements.iter().take(3) {
        p.fill(698.0, ay + 6.0, 5.0, 5.0, pal.accent);
        p.text(p.f.small, pal.ink2, &ach.title, 710.0, ay, 120.0, 18.0, 0);
        let note = if ach.achieved {
            "已达成".to_string()
        } else if ach.target >= 100_000 {
            format!("{} 万/{} 万", ach.progress / 10_000, ach.target / 10_000)
        } else {
            format!("{}/{} {}", ach.progress, ach.target, ach.unit)
        };
        p.text_right(p.f.tiny, pal.ink3, &note, 698.0, ay + 1.0, 166.0, 16.0);
        p.hline(698.0, 166.0, ay + 24.0, pal.rule2, 1.0);
        ay += 28.0;
    }

    col_labels(p, 698.0, 166.0, 240.0, "数据说明");
    let notes = [
        "分钟级保留 7 天，日汇总保留一年，",
        "应用时长保留 30 天。",
        "全部区间只统计库里还在的天数。",
    ];
    let mut ny = 260.0;
    for line in notes {
        p.text(p.f.small, pal.ink2, line, 698.0, ny, 166.0, 18.0, 0);
        ny += 18.0;
    }
    p.text(
        p.f.tiny,
        pal.ink3,
        &format!("共 {} 天有记录", win.days_recorded),
        698.0,
        ny + 8.0,
        166.0,
        16.0,
        0,
    );

    // 通栏：年度墙
    p.hline(MARGIN, W - MARGIN * 2.0, 470.0, pal.rule, 1.0);
    col_labels(p, MARGIN, 400.0, 478.0, "年度活动墙 · 五维 · 近 365 天");
    let dims = ["按键", "滚轮", "应用", "点击", "夜间"];
    let wall_x = MARGIN + 34.0;
    let wall_w = W - MARGIN * 2.0 - 34.0;
    let pitch = wall_w / 365.0;
    for d in 0..5 {
        let wy = 500.0 + d as f32 * 18.0;
        p.text(p.f.tiny, pal.ink3, dims[d], MARGIN, wy, 30.0, 14.0, 0);
        for i in 0..365 {
            let level = snap.wall[d][i];
            let x = wall_x + i as f32 * pitch;
            let w = (pitch - 0.35).max(1.0 / p.scale);
            p.fill(x, wy, w, 12.0, p.level_color(level));
        }
    }
    p.hline(MARGIN, W - MARGIN * 2.0, 596.0, pal.rule, 1.0);
}

// ---------------------------------------------------------------- 页 3：应用使用

unsafe fn page_apps(p: &Painter, snap: &Snapshot) {
    let pal = p.pal;
    vertical_rule(p, 242.0, 108.0, 596.0);
    vertical_rule(p, 686.0, 108.0, 596.0);

    // 左栏底部：导出 CSV（纸面是细线按钮，不是填充块）
    {
        let (x1, x2) = EXPORT_RECT;
        let (y1, y2) = (EXPORT_Y.0, EXPORT_Y.1);
        let hair = 1.0 / p.scale;
        p.fill(x1, y1, x2 - x1, hair, pal.rule);
        p.fill(x1, y2 - hair, x2 - x1, hair, pal.rule);
        p.fill(x1, y1, hair, y2 - y1, pal.rule);
        p.fill(x2 - hair, y1, hair, y2 - y1, pal.rule);
        p.text(p.f.small, pal.ink2, "导出 CSV", x1, y1, x2 - x1, y2 - y1, 1);
    }

    // 左：合计
    col_labels(
        p,
        MARGIN,
        196.0,
        108.0,
        &format!("前台停留 · {}", snap.scope()),
    );
    let app_secs = snap.app_secs_now();
    let hh = app_secs / 3600;
    let mm = (app_secs % 3600) / 60;
    p.text(p.f.num, pal.ink, &format!("{}:{:02}", hh, mm), MARGIN, 124.0, 196.0, 56.0, 0);
    p.text(
        p.f.small,
        pal.ink3,
        &format!("有效活跃 {:.0}%", snap.active_now() * 100.0),
        MARGIN,
        180.0,
        196.0,
        16.0,
        0,
    );
    let mut y = 206.0;
    let active_secs = (app_secs as f32 * snap.active_now()) as u64;
    y = stat_row(
        p,
        MARGIN,
        196.0,
        y,
        "有效活跃",
        &format!("{}:{:02}", active_secs / 3600, (active_secs % 3600) / 60),
        "",
    );
    // 切换 / 专注本来就是按天算的，范围变了就换个更有意义的口径
    if snap.rangy() {
        y = stat_row(
            p,
            MARGIN,
            196.0,
            y,
            "有记录的天数",
            &snap.window.days_recorded.to_string(),
            "天",
        );
        y = stat_row(
            p,
            MARGIN,
            196.0,
            y,
            "日均停留",
            &format!(
                "{}:{:02}",
                (app_secs / 60) / snap.window.days_recorded.max(1) as u64 / 60,
                ((app_secs / 60) / snap.window.days_recorded.max(1) as u64) % 60
            ),
            "",
        );
    } else {
        y = stat_row(p, MARGIN, 196.0, y, "切换次数", &snap.switches.to_string(), "次");
        let focus = snap.longest_focus / 60;
        y = stat_row(
            p,
            MARGIN,
            196.0,
            y,
            "最长专注",
            &if focus > 0 { focus.to_string() } else { "—".into() },
            "分",
        );
    }
    let _ = stat_row(p, MARGIN, 196.0, y, "空闲不计", "15", "分");

    // 中：排行
    col_labels(
        p,
        254.0,
        420.0,
        108.0,
        &format!("应用排行 · 前台停留 · {}", snap.scope()),
    );
    let apps = snap.visible_apps();
    let total: u64 = apps.iter().map(|a| a.1 as u64).sum();
    let mut ry = 128.0;
    for (name, secs, active) in &apps {
        let icon = name.chars().next().unwrap_or('·').to_string();
        p.fill(254.0, ry + 2.0, 20.0, 20.0, pal.rule2);
        p.text(p.f.tiny, pal.ink2, &icon, 254.0, ry + 2.0, 20.0, 20.0, 1);
        p.text(p.f.body, pal.ink, name, 282.0, ry, 220.0, 18.0, 0);
        p.text(
            p.f.tiny,
            pal.ink3,
            &format!("{} · 有效 {}%", fmt_hms(*secs), active),
            282.0,
            ry + 17.0,
            220.0,
            14.0,
            0,
        );
        let pct = if total > 0 { *secs as f32 / total as f32 } else { 0.0 };
        p.text_right(p.f.num_xs, pal.ink, &format!("{:.0}%", pct * 100.0), 254.0, ry + 2.0, 420.0, 20.0);
        // 细占比条
        p.fill(254.0, ry + 38.0, 420.0, 2.0, pal.rule2);
        p.fill(254.0, ry + 38.0, 420.0 * pct, 2.0, pal.accent);
        ry += 46.0;
    }

    // 「已排除 N 个」提示（点一下全部恢复）
    if !snap.excluded.is_empty() {
        let (y1, y2) = APP_NOTICE_Y;
        p.text(
            p.f.tiny,
            pal.ink3,
            &format!(
                "已排除 {} 个应用 · 右键排行里的应用可排除 · 点这里全部恢复",
                snap.excluded.len()
            ),
            254.0,
            y1,
            420.0,
            y2 - y1,
            0,
        );
    }

    // 今日小时分布（应用前台时长，不是按键）
    col_labels(
        p,
        254.0,
        420.0,
        400.0,
        &format!("{}小时分布 · 前台时长", snap.scope()),
    );
    let app_hours = snap.app_hours_now();
    let max = app_hours.iter().copied().max().unwrap_or(0).max(1) as f32;
    let step = 420.0 / 24.0;
    for i in 0..24 {
        let h = (app_hours[i] as f32 / max) * 90.0;
        if h > 0.0 {
            p.fill(254.0 + i as f32 * step, 512.0 - h, step - 2.0, h, pal.accent2);
        }
    }
    p.hline(254.0, 420.0, 512.0, pal.rule, 1.0);
    for (i, label) in ["00", "06", "12", "18"].iter().enumerate() {
        p.text(p.f.tiny, pal.ink3, label, 254.0 + i as f32 * step * 6.0, 516.0, 24.0, 12.0, 0);
    }

    // 右：来源占比
    col_labels(p, 698.0, 166.0, 108.0, "来源占比");
    let sources = ["代码", "通讯", "浏览", "其他"];
    let mut sy = 128.0;
    let shares = snap.source_share_now();
    for (i, name) in sources.iter().enumerate() {
        let v = shares[i].clamp(0.0, 1.0);
        let color = [pal.ink, pal.accent, pal.accent2, pal.rule][i.min(3)];
        p.fill(698.0, sy + 7.0, 5.0, 5.0, color);
        p.text(p.f.small, pal.ink2, name, 712.0, sy, 60.0, 18.0, 0);
        let track_w = 70.0;
        p.fill(698.0 + 66.0, sy + 8.0, track_w, 4.0, pal.rule2);
        if v > 0.0 {
            p.fill(698.0 + 66.0, sy + 8.0, track_w * v, 4.0, color);
        }
        p.text_right(p.f.tiny, pal.ink3, &format!("{:.0}%", v * 100.0), 698.0, sy, 166.0, 16.0);
        sy += 22.0;
    }

    col_labels(p, 698.0, 166.0, 240.0, "采集边界");
    let lines = ["只记录 EXE 路径与分钟", "聚合时长；不读窗口标题、", "文档或 URL；锁屏与休眠", "期间不计时。"];
    for (i, line) in lines.iter().enumerate() {
        p.text(p.f.small, pal.ink2, line, 698.0, 260.0 + i as f32 * 17.0, 166.0, 16.0, 0);
    }

    col_labels(p, 698.0, 166.0, 372.0, &format!("{} Top 3", snap.scope()));
    let mut ty = 392.0;
    let top_base = apps.iter().map(|a| a.1).max().unwrap_or(1).max(1) as f32;
    for (name, secs, _) in apps.iter().take(3) {
        p.text(p.f.tiny, pal.ink2, name, 698.0, ty, 100.0, 14.0, 0);
        p.fill(698.0, ty + 15.0, 166.0, 3.0, pal.rule2);
        let w = 166.0 * (*secs as f32 / top_base).min(1.0);
        p.fill(698.0, ty + 15.0, w, 3.0, pal.ink);
        p.text_right(p.f.tiny, pal.ink3, &fmt_short(*secs), 698.0, ty, 166.0, 14.0);
        ty += 28.0;
    }
}

// ---------------------------------------------------------------- 数字格式化

/// 距某个时间戳过了多少秒（心跳新鲜度用）
fn snap_elapsed_secs(beat: i64) -> i64 {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    (now - beat).max(0)
}

fn format_num(v: u64) -> String {
    let s = v.to_string();
    let mut out = String::new();
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

fn fmt_hms(secs: u32) -> String {
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    if h > 0 {
        format!("{} 小时 {} 分", h, m)
    } else {
        format!("{} 分", m)
    }
}

fn fmt_short(secs: u32) -> String {
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    if h > 0 {
        format!("{}h{:02}", h, m)
    } else {
        format!("{}m", m)
    }
}

// ---------------------------------------------------------------- 绘制入口

/// 空态：整页只留一句话，别让人对着一屏 0 猜。
unsafe fn empty_state(p: &Painter, title: &str, body: &str, note: &str) {
    let pal = p.pal;
    let w = 480.0;
    let x = (W - w) / 2.0;
    let mut y = 236.0;
    p.hline(x, w, y, pal.rule, 1.0);
    y += 28.0;
    p.text(p.f.mast, pal.ink, title, x, y, w, 32.0, 1);
    y += 48.0;
    p.text(p.f.body, pal.ink2, body, x, y, w, 20.0, 1);
    y += 26.0;
    p.text(p.f.small, pal.ink3, note, x, y + 4.0, w, 18.0, 1);
    p.hline(x, w, y + 34.0, pal.rule, 1.0);
}

pub fn paint(
    dc: HDC,
    scale: f32,
    dark: bool,
    page: usize,
    snap: &Snapshot,
    recording: bool,
    toast: Option<&str>,
) {
    let pal = Palette::for_dark(dark);
    let fonts = Fonts::create(scale);
    let p = Painter {
        dc,
        pal: &pal,
        f: &fonts,
        scale,
    };
    unsafe {
        chrome(&p, snap, page, recording, toast);
        // 空态优先：没有数据就别画一屏 0
        match page {
            0 if snap.today_keys == 0 => {
                empty_state(
                    &p,
                    "今天还没有记录",
                    "在托盘菜单里打开「记录活动统计」，第一个按键就会被记下来。",
                    "数据存在 %LOCALAPPDATA%\\NetSpeedTaskbar\\stats.db，只在本机",
                );
                return;
            }
            1 if snap.today_keys == 0 && snap.month.iter().all(|v| *v == 0) => {
                empty_state(
                    &p,
                    "这段时间还没有数据",
                    "开启记录后，等第一个小时过去就能看到昼夜节律。",
                    "历史按本地时间分桶，换时区不会打乱已有记录",
                );
                return;
            }
            2 if snap.apps.is_empty() => {
                empty_state(
                    &p,
                    "还没有应用使用记录",
                    "开启记录后，前台窗口会按秒累计停留时长。",
                    "只记 EXE 路径与时长，不读窗口标题、文档或 URL",
                );
                return;
            }
            _ => {}
        }
        match page {
            0 => page_keyboard(&p, snap),
            1 => page_history(&p, snap),
            _ => page_apps(&p, snap),
        }
    }
}

// ---------------------------------------------------------------- 窗口

struct State {
    pub page: usize,
    pub dark: bool,
    pub scale: f32,
    pub back: HDC,
    pub back_bitmap: HBITMAP,
    pub width: i32,
    pub height: i32,
    pub snap: Snapshot,
    /// 「暂停 / 开始记录」的中文状态，点了立刻改，不等下次查询
    pub recording: bool,
    /// 页脚临时提示（导出路径之类）
    pub toast: Option<String>,
}

/// 点击命中
#[derive(Clone, Copy, PartialEq, Eq)]
enum Action {
    Tab(usize),
    ToggleRecording,
    OpenSettings,
    ExportCsv,
    Range(Range),
    /// 右键某个应用：加/减排除名单
    ExcludeApp(usize),
    /// 点「已排除 N 个」那一行：全部恢复
    ClearExclusions,
}

const NAV_W: [f32; 3] = [40.0, 66.0, 66.0];
const NAV_GAP: f32 = 22.0;
/// 右上角两个文字按钮（x 区间，y 固定 70..94）
const ACT_SETTINGS: (f32, f32) = (W - MARGIN - 72.0, W - MARGIN);
const ACT_PAUSE: (f32, f32) = (W - MARGIN - 72.0 - 16.0 - 72.0, W - MARGIN - 72.0 - 16.0);
/// 第三页左栏底部的「导出今日 CSV」按钮
const EXPORT_RECT: (f32, f32) = (MARGIN, MARGIN + 150.0);
const EXPORT_Y: (f32, f32) = (404.0, 434.0);
/// 历史页时间范围列表：第一行顶部与行高
const RANGE_TOP: f32 = 128.0;
const RANGE_ROW_H: f32 = 30.0;
/// 应用排行：第一行顶部、行高、「已排除」提示那一行
const APP_RANK_TOP: f32 = 128.0;
const APP_RANK_H: f32 = 46.0;
const APP_NOTICE_Y: (f32, f32) = (366.0, 390.0);

fn hit(state: &State, x: f32, y: f32) -> Option<Action> {
    if (70.0..96.0).contains(&y) {
        if x >= ACT_SETTINGS.0 && x <= ACT_SETTINGS.1 {
            return Some(Action::OpenSettings);
        }
        if x >= ACT_PAUSE.0 && x <= ACT_PAUSE.1 {
            return Some(Action::ToggleRecording);
        }
        let mut left = MARGIN;
        for (i, w) in NAV_W.iter().enumerate() {
            if x >= left && x <= left + *w {
                return Some(Action::Tab(i));
            }
            left += w + NAV_GAP;
        }
    }
    if state.page == 2
        && (EXPORT_Y.0..EXPORT_Y.1).contains(&y)
        && x >= EXPORT_RECT.0
        && x <= EXPORT_RECT.1
    {
        return Some(Action::ExportCsv);
    }
    // 历史页：时间范围那六行
    if state.page == 1 && x >= MARGIN && x <= MARGIN + 196.0 && y >= RANGE_TOP {
        let index = ((y - RANGE_TOP) / RANGE_ROW_H).floor() as usize;
        if index < Range::ALL.len() {
            return Some(Action::Range(Range::ALL[index]));
        }
    }
    // 应用页：排行行（左键不用，右键用）+「已排除」那一行可以点
    if state.page == 2 && x >= 254.0 && x <= 674.0 {
        if !state.snap.excluded.is_empty() && (APP_NOTICE_Y.0..APP_NOTICE_Y.1).contains(&y) {
            return Some(Action::ClearExclusions);
        }
    }
    None
}

/// 右键命中：应用排行里某一行
fn hit_app_row(state: &State, x: f32, y: f32) -> Option<Action> {
    if state.page != 2 || !(254.0..674.0).contains(&x) {
        return None;
    }
    let rows = state.snap.visible_apps().len();
    if y < APP_RANK_TOP {
        return None;
    }
    let index = ((y - APP_RANK_TOP) / APP_RANK_H).floor() as usize;
    if index < rows {
        return Some(Action::ExcludeApp(index));
    }
    None
}

fn state_of(hwnd: HWND) -> *mut State {
    unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut State }
}

fn backbuffer(state: &mut State, dc: HDC, width: i32, height: i32) {
    unsafe {
        if state.back.is_null() || state.width != width || state.height != height {
            if !state.back.is_null() {
                DeleteObject(state.back_bitmap as *mut _);
                DeleteDC(state.back);
            }
            state.back = CreateCompatibleDC(dc);
            state.back_bitmap = CreateCompatibleBitmap(dc, width, height);
            SelectObject(state.back, state.back_bitmap as HGDIOBJ);
            state.width = width;
            state.height = height;
        }
    }
}

fn repaint(hwnd: HWND, state: &mut State, dc: HDC) {
    let mut client = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    unsafe { GetClientRect(hwnd, &mut client) };
    let (w, h) = (client.right, client.bottom);
    if w <= 0 || h <= 0 {
        return;
    }
    backbuffer(state, dc, w, h);
    // 先把整块客户区铺成纸色：窗口被拉大时不会露出未绘制的区域
    let paper = Palette::for_dark(state.dark).paper;
    unsafe {
        let brush = CreateSolidBrush(paper as COLORREF);
        FillRect(
            state.back,
            &RECT {
                left: 0,
                top: 0,
                right: w,
                bottom: h,
            },
            brush,
        );
        DeleteObject(brush as *mut _);
    }
    // 布局按 900×680 设计，窗口拉大时整体靠左上，不拉伸
    paint(
        state.back,
        state.scale,
        state.dark,
        state.page,
        &state.snap,
        state.recording,
        state.toast.as_deref(),
    );
    unsafe {
        BitBlt(dc, 0, 0, w, h, state.back, 0, 0, SRCCOPY);
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_ERASEBKGND => 1,
        WM_PAINT => {
            let mut ps = std::mem::zeroed();
            let dc = windows_sys::Win32::Graphics::Gdi::BeginPaint(hwnd, &mut ps);
            let state = state_of(hwnd);
            if !state.is_null() {
                repaint(hwnd, &mut *state, dc);
            }
            windows_sys::Win32::Graphics::Gdi::EndPaint(hwnd, &ps);
            0
        }
        WM_SIZE => {
            let state = state_of(hwnd);
            if !state.is_null() {
                let dc = GetDC(hwnd);
                repaint(hwnd, &mut *state, dc);
                ReleaseDC(hwnd, dc);
            }
            0
        }
        // 切回这个窗口时重新取一次数：开着放一天也不会是一直不动的旧快照
        WM_ACTIVATE => {
            if (wp & 0xFFFF) != 0 {
                let state = state_of(hwnd);
                if !state.is_null() {
                    let state = &mut *state;
                    let range = state.snap.window.range;
                    state.snap = crate::stats_snapshot();
                    state.snap.window = crate::stats_window(range);
                    state.recording = state.snap.recording;
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
            }
            0
        }
        // 右键：把这一行的应用加进/移出排除名单
        WM_RBUTTONDOWN => {
            let state = state_of(hwnd);
            if !state.is_null() {
                let state = &mut *state;
                let x = (wp & 0xffff) as i16 as f32 / state.scale;
                let y = ((wp >> 16) & 0xffff) as i16 as f32 / state.scale;
                if let Some(Action::ExcludeApp(index)) = hit_app_row(state, x, y) {
                    let apps = state.snap.visible_apps();
                    if let Some((name, _, _)) = apps.get(index) {
                        let name = name.clone();
                        crate::toggle_stats_exclusion(&name);
                        // 名单是设置里的，改完重新读一次
                        state.snap.excluded = crate::stats_excluded_list();
                        state.toast = Some(format!("已把「{name}」从排行里排除"));
                        InvalidateRect(hwnd, std::ptr::null(), 0);
                    }
                }
            }
            0
        }
        WM_LBUTTONDOWN => {
            let state = state_of(hwnd);
            if !state.is_null() {
                let state = &mut *state;
                let x = (wp & 0xffff) as i16 as f32 / state.scale;
                let y = ((wp >> 16) & 0xffff) as i16 as f32 / state.scale;
                match hit(state, x, y) {
                    Some(Action::Tab(page)) => {
                        state.page = page;
                        state.toast = None;
                        InvalidateRect(hwnd, std::ptr::null(), 0);
                    }
                    Some(Action::ToggleRecording) => {
                        let next = !state.recording;
                        state.recording = next;
                        state.snap.recording = next;
                        crate::apply_stats_enabled(next);
                        state.toast = Some(if next {
                            "已开始记录".to_string()
                        } else {
                            "已暂停 · 暂停期间不累计".to_string()
                        });
                        InvalidateRect(hwnd, std::ptr::null(), 0);
                    }
                    Some(Action::OpenSettings) => {
                        crate::open_settings_window();
                    }
                    Some(Action::ExportCsv) => {
                        state.toast = Some(crate::export_stats_csv(state.snap.window.range));
                        InvalidateRect(hwnd, std::ptr::null(), 0);
                    }
                    Some(Action::Range(range)) => {
                        state.snap.window = crate::stats_window(range);
                        InvalidateRect(hwnd, std::ptr::null(), 0);
                    }
                    Some(Action::ClearExclusions) => {
                        crate::clear_stats_exclusion();
                        state.snap.excluded.clear();
                        InvalidateRect(hwnd, std::ptr::null(), 0);
                    }
                    Some(Action::ExcludeApp(_)) => {}
                    None => {}
                }
            }
            0
        }
        WM_KEYDOWN => {
            if wp == 0x1B {
                DestroyWindow(hwnd);
            }
            0
        }
        WM_DPICHANGED => {
            // 换屏后重新算「能塞进工作区」的缩放，再按这个尺寸摆窗口
            let state = state_of(hwnd);
            if !state.is_null() {
                let dpi = unsafe { GetDpiForWindow(hwnd) };
                let scale = fit_scale(dpi as f32 / 96.0);
                (*state).scale = scale;
                let width = (W * scale) as i32;
                let height = (H * scale) as i32;
                // 位置：系统建议的左上角优先，没有就保持原位
                let mut pos: RECT = std::mem::zeroed();
                if lp != 0 {
                    pos = *(lp as *const RECT);
                } else {
                    GetWindowRect(hwnd, &mut pos);
                }
                SetWindowPos(
                    hwnd,
                    std::ptr::null_mut(),
                    pos.left,
                    pos.top,
                    width,
                    height,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
                InvalidateRect(hwnd, std::ptr::null(), 0);
            }
            0
        }
        WM_CLOSE => {
            DestroyWindow(hwnd);
            0
        }
        WM_DESTROY => {
            let state = state_of(hwnd);
            if !state.is_null() {
                let boxed = Box::from_raw(state);
                if !boxed.back.is_null() {
                    DeleteObject(boxed.back_bitmap as *mut _);
                    DeleteDC(boxed.back);
                }
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            }
            0
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

/// 打开统计窗口。已开着就前置。`dark` 由调用方按系统主题决定。
pub fn open(dark: bool, snapshot: Snapshot) -> HWND {
    unsafe {
        let instance = GetModuleHandleW(std::ptr::null());
        let class = wide(CLASS_NAME);
        let mut wc: WNDCLASSW = std::mem::zeroed();
        wc.style = CS_HREDRAW | CS_VREDRAW;
        wc.lpfnWndProc = Some(wndproc);
        wc.hInstance = instance;
        wc.hCursor = LoadCursorW(std::ptr::null_mut(), IDC_ARROW);
        wc.lpszClassName = class.as_ptr();
        RegisterClassW(&wc);

        let title = wide("活动统计");
        let dpi = 96u32;
        let scale = fit_scale(dpi as f32 / 96.0);
        let hwnd = CreateWindowExW(
            0,
            class.as_ptr(),
            title.as_ptr(),
            // 固定尺寸：这套版式是 900×680 的，允许拖拽只会露出一块空白
            (WS_OVERLAPPEDWINDOW & !WS_THICKFRAME & !WS_MAXIMIZEBOX) | WS_VISIBLE,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            (W * scale) as i32,
            (H * scale) as i32,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            instance,
            std::ptr::null(),
        );
        if hwnd.is_null() {
            return hwnd;
        }

        let mut state = Box::new(State {
            page: 0,
            dark,
            scale,
            back: std::ptr::null_mut(),
            back_bitmap: std::ptr::null_mut(),
            width: 0,
            height: 0,
            recording: snapshot.recording,
            toast: None,
            snap: snapshot,
        });
        let dpi = GetDpiForWindow(hwnd);
        if dpi > 0 {
            state.scale = dpi as f32 / 96.0;
        }
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, Box::into_raw(state) as isize);
        ShowWindow(hwnd, SW_SHOWNORMAL);
        UpdateWindow(hwnd);
        hwnd
    }
}

/// 提前建类：让主程序启动时就能注册好，避免第一次打开闪一下
#[allow(dead_code)]
pub fn register() {
    unsafe {
        let instance = GetModuleHandleW(std::ptr::null());
        let class = wide(CLASS_NAME);
        let mut wc: WNDCLASSW = std::mem::zeroed();
        wc.style = CS_HREDRAW | CS_VREDRAW;
        wc.lpfnWndProc = Some(wndproc);
        wc.hInstance = instance;
        wc.hCursor = LoadCursorW(std::ptr::null_mut(), IDC_ARROW);
        wc.lpszClassName = class.as_ptr();
        RegisterClassW(&wc);
    }
}

/// 离屏渲染一页（预览 / 截图核对用），返回 DIB 位图与 DC
pub struct Offscreen {
    pub dc: HDC,
    pub bitmap: HBITMAP,
    pub width: i32,
    pub height: i32,
    bits: *mut u8,
}

impl Offscreen {
    pub fn render(page: usize, scale: f32, dark: bool, snap: &Snapshot) -> Option<Self> {
        unsafe {
            let screen = GetDC(std::ptr::null_mut());
            let dc = CreateCompatibleDC(screen);
            let (w, h) = ((W * scale) as i32, (H * scale) as i32);
            let mut info: BITMAPINFO = std::mem::zeroed();
            info.bmiHeader = BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: 0,
                biSizeImage: 0,
                biXPelsPerMeter: 0,
                biYPelsPerMeter: 0,
                biClrUsed: 0,
                biClrImportant: 0,
            };
            let mut raw: *mut std::ffi::c_void = std::ptr::null_mut();
            let bitmap = windows_sys::Win32::Graphics::Gdi::CreateDIBSection(
                screen,
                &info,
                DIB_RGB_COLORS,
                &mut raw,
                std::ptr::null_mut(),
                0,
            );
            ReleaseDC(std::ptr::null_mut(), screen);
            if bitmap.is_null() {
                return None;
            }
            SelectObject(dc, bitmap as HGDIOBJ);
            paint(dc, scale, dark, page, snap, true, None);
            Some(Self {
                dc,
                bitmap,
                width: w,
                height: h,
                bits: raw as *mut u8,
            })
        }
    }

    /// BGRA 像素（top-down，32bpp）
    pub fn bits(&self) -> *mut u8 {
        self.bits
    }
}

impl Drop for Offscreen {
    fn drop(&mut self) {
        unsafe {
            DeleteObject(self.bitmap as *mut _);
            DeleteDC(self.dc);
        }
    }
}
