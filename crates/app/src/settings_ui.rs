//! 设置窗口（全自绘，纯 Win32/GDI）。
//!
//! 视觉和历史窗口一致：浅色卡片 + 圆角 + 1px 描边，
//! 控件全部自己画（滑杆 / 下拉 / 按钮），所以没有系统控件的土味边框。
//!
//! 改任何一项都立刻生效并落盘。

use std::ffi::c_void;

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Dwm::DwmSetWindowAttribute;
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, ClientToScreen, CreateCompatibleDC, CreateDIBSection, CreateFontW,
    CreatePen, CreateSolidBrush, DeleteDC, DeleteObject, DrawTextW, EndPaint, FillRect, GetDC,
    InvalidateRect, IntersectClipRect, LineTo, MoveToEx, ReleaseDC, RestoreDC, RoundRect, SaveDC,
    ScreenToClient, SelectObject, SetBkMode, SetTextColor, SetViewportOrgEx, UpdateWindow,
    BITMAPINFO, BITMAPINFOHEADER, CLEARTYPE_QUALITY, DEFAULT_CHARSET, DT_CENTER, DT_LEFT, DT_RIGHT,
    DT_SINGLELINE, DT_VCENTER, HBITMAP, HDC, HFONT, HGDIOBJ, PAINTSTRUCT, SRCCOPY,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, ReleaseCapture, SetCapture, SetFocus};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use crate::theme::{ui_face, wide};
use netspeed_core::settings::{
    format_hotkey, parse_hotkey, Settings, HOTKEY_MOD_ALT, HOTKEY_MOD_CONTROL, HOTKEY_MOD_SHIFT,
    HOTKEY_MOD_WIN,
};

const CLASS_NAME: &str = "NetSpeedTaskbarRs.Settings";
const POPUP_CLASS: &str = "NetSpeedTaskbarRs.Settings.Popup";

/// 下拉里选完，子窗口用这个消息告诉父窗口
const WM_APP_PICK: u32 = WM_APP + 0x31;
/// 动效的一帧（后台线程投递）
const WM_APP_ANIM: u32 = WM_APP + 0x36;
/// 「用量历史」数据还在加载时的轮询定时器：慢速、不占 60fps
const TIMER_HISTORY: usize = 0x51;
/// 模型列表拉回来了（lparam 是 Box<Result<Vec<(id, name)>, String>>）
const WM_APP_MODELS: u32 = WM_APP + 0x37;
/// 连接测试的结果回来了（lparam 是 Box<Result<String, String>>）
const WM_APP_TEST: u32 = WM_APP + 0x38;

const DT_NOPREFIX: u32 = 0x0800;


#[allow(dead_code)]
const ID_WIDTH_LABEL: usize = 2001;
#[allow(dead_code)]
const ID_GAUGE_LABEL: usize = 2004;
#[allow(dead_code)]
const ID_INTERFACE_LABEL: usize = 2007;
#[allow(dead_code)]
const ID_REFRESH_LABEL: usize = 2009;
#[allow(dead_code)]
const ID_FONT_LABEL: usize = 2011;

/// 动画里的开关顺序：AI 统计 / 截图 / 取字 / 录 MP4 / 翻译 / 开机自启
const SW_AI: usize = 0;
const SW_SHOT: usize = 1;
const SW_OCR: usize = 2;
const SW_GIF: usize = 3;
const SW_TRANSLATE: usize = 4;
const SW_AUTOSTART: usize = 5;
const SW_STATS: usize = 6;
const SW_NETPROC: usize = 7;
/// 页脚第四个开关：图片查看器
const SW_VIEWER: usize = 8;

static ANIM_ACTIVE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// 上一帧还没被画完（消息队列里只允许排一帧，排多了会几帧挤在一起跳）
static ANIM_PENDING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static ANIM_THREAD: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// 译成什么语言：(显示名, 存进 ini 的值)
pub(crate) const TARGETS: [(&str, &str); 3] = [
    ("中文", "zh"),
    ("English", "en"),
    ("Srpski (lat.)", "sr"),
];

/// 面板字号（显示文案, 百分比）
const FONT_OPTIONS: [(&str, i32); 4] = [("小", 90), ("标准", 100), ("大", 110), ("特大", 125)];

const GAUGE_OPTIONS: [(&str, &str); 3] = [
    ("内存占用", "mem"),
    ("Token 速度", "ai"),
    ("关闭", "none"),
];

/// 面板刷新间隔（显示文案, 毫秒）
const REFRESH_OPTIONS: [(&str, i32); 3] = [("0.5 秒", 500), ("1 秒", 1000), ("2 秒", 2000)];

const ROW_COUNT: usize = 5;
const ROW_FIRST: f32 = 84.0;
const ROW_STEP: f32 = 62.0;

// 两列：左列「显示 + AI 统计」，右列「截图与取字 + 翻译」。
// 列宽 = (窗口宽 - 左右留白 - 列间距) / 2；标签列固定 100 宽，控件从列左缘 +100 起。
const COL_GUTTER: f32 = 28.0;
const COL_LABEL_W: f32 = 100.0;

// 左列：AI 统计（5 个基础行下面）
const AI_TITLE_TOP: f32 = 410.0; // 「AI 统计」小标题
const AI_TOGGLE_TOP: f32 = 434.0; // 总开关行
const AI_SOURCES_TOP: f32 = 482.0; // 来源格子起点（两列三行）
const AI_ROW_H: f32 = 42.0;
/// 来源格子的行高（两列三行，比整行矮一点，正好铺满）
const AI_SOURCE_ROW_H: f32 = 34.0;
const AI_SOURCE_LABELS: [&str; 6] = [
    "OpenCode",
    "dsh",
    "WorkBuddy",
    "WorkBuddy AI",
    "Claude Code",
    "Codex",
];

// 右列：截图 / 取字（右列顶部，上面就是页头，不再画分隔线）
const SHOT_TITLE_TOP: f32 = 84.0; // 「截图与取字」小标题
const SHOT_FIRST_TOP: f32 = 106.0; // 截图行
const SHOT_OCR_TOP: f32 = 152.0; // 取字行
const SHOT_GIF_TOP: f32 = 198.0; // 录 MP4 行
const SHOT_REC_TOP: f32 = 244.0; // 录制参数行（画质 / 时长 / 帧率）
const SHOT_ROW_H: f32 = 46.0;

// 右列：翻译（截图 / 取字下面）—— 表单式：标签在控件上方，控件铺满整列
const TR_TITLE_TOP: f32 = 312.0; // 「翻译」小标题
const TR_ROW1_TOP: f32 = 352.0;
const TR_ROW2_TOP: f32 = 406.0;
const TR_ROW3_TOP: f32 = 460.0;
const TR_HINT_TOP: f32 = 492.0; // API Key 下面那行说明
const TR_ROW4_TOP: f32 = 530.0;
/// 表单输入框的高度（比老版矮一点，一行行排下来正好铺满）
const TR_BOX_H: f32 = 30.0;

/// 可滚动内容区：分隔线往下到页脚分割线往上
const CONTENT_TOP: f32 = 65.0;
/// 内容总高度（最后一行 + 一点留白）；窗口比这个矮就出现滚动
const CONTENT_BOTTOM: f32 = 690.0;

/// 底部「附加功能」一排胶囊：标签定长，开关状态画在胶囊底色上
const FEATURES: [&str; 4] = [
    "自动滚动长截图",
    "剪贴板历史",
    "双击 Ctrl 放大",
    "录屏自动运镜",
];
const FEATURE_CHIP_TOP: f32 = 626.0;
const FEATURE_CHIP_H: f32 = 30.0;
const FEATURE_CHIP_W: f32 = 164.0;
const FEATURE_GAP: f32 = 8.0;
/// 「附加功能」小标题的位置
const FEATURE_TITLE_TOP: f32 = 600.0;
/// 窗口尺寸（逻辑像素）：和「Token 用量历史」窗一样大，两列铺开，1080p 上不用滚动就能看全
const WINDOW_W: f32 = 900.0;
const WINDOW_H: f32 = 760.0;
/// 页脚（分割线 + 完成按钮）高度
const FOOTER_H: f32 = 64.0;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Hit {
    Close,
    Done,
    Slider,
    Select(usize),
    AiToggle,
    AiSource(usize),
    ShotToggle,
    OcrToggle,
    ShotHotkey,
    OcrHotkey,
    GifToggle,
    GifFps,
    GifQuality,
    GifSeconds,
    GifHotkey,
    Scrollbar,
    AutoStart,
    /// 页脚「活动统计」开关
    StatsToggle,
    /// 页脚「进程明细」开关
    NetprocToggle,
    /// 页脚「图片查看器」开关
    ViewerToggle,
    /// 「双击 Ctrl 放大」的倍率胶囊
    PresenterZoomLevel,    /// 顶部标签页：0 显示设置 / 1 活动统计
    Tab(usize),
    /// 底部「附加功能」胶囊（按下标对应 FEATURES）
    Feature(usize),
    Update,
    /// 「翻译」区块右上角的总开关
    TrToggle,
    TrTarget,
}

struct Fonts {
    title: HFONT,
    label: HFONT,
    value: HFONT,
    small: HFONT,
}

impl Fonts {
    fn create(scale: f32) -> Self {
        Self {
            title: font(12.5, 650, scale),
            label: font(10.5, 600, scale),
            value: font(10.5, 400, scale),
            small: font(9.5, 400, scale),
        }
    }
}

impl Drop for Fonts {
    fn drop(&mut self) {
        unsafe {
            for handle in [self.title, self.label, self.value, self.small] {
                DeleteObject(handle as *mut _);
            }
        }
    }
}

/// NST_TIMING=1 时把打开设置窗 / 首帧的耗时写进调试日志（排查「打开慢」用）。
///
/// 绘制路径上每帧都会问一次，所以读一次就缓存，别每帧去碰环境变量。
fn timing() -> bool {
    static FLAG: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *FLAG.get_or_init(|| std::env::var_os("NST_TIMING").is_some())
}

fn font(points: f32, weight: i32, scale: f32) -> HFONT {
    let height = -((points * scale * 96.0 / 72.0).round() as i32);
    unsafe {
        CreateFontW(
            height,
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
            ui_face().as_ptr(),
        )
    }
}

fn s(value: f32, scale: f32) -> i32 {
    (value * scale).round() as i32
}

/// 加一档对比度的前景色：accent 上的圆钮、勾和滑块都用它（深色下也一样亮）
const KNOB: u32 = 0x00FF_FFFF;

/// 位图 → 偏白（t=0 原色，t=1 纯白）
fn mix_white(color: u32, t: f32) -> u32 {
    let t = t.clamp(0.0, 1.0);
    let ch = |shift: u32| -> u32 {
        let value = ((color >> shift) & 0xFF) as f32;
        (value + (255.0 - value) * t).round() as u32
    };
    (ch(0)) | (ch(8) << 8) | (ch(16) << 16)
}



fn make_dib(width: i32, height: i32) -> (HDC, HBITMAP, *mut u8) {
    unsafe {
        let screen = GetDC(std::ptr::null_mut());
        let dc = CreateCompatibleDC(screen);
        let mut info: BITMAPINFO = std::mem::zeroed();
        info.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
        info.bmiHeader.biWidth = width.max(1);
        info.bmiHeader.biHeight = -height.max(1);
        info.bmiHeader.biPlanes = 1;
        info.bmiHeader.biBitCount = 32;
        info.bmiHeader.biCompression = 0;
        let mut bits: *mut c_void = std::ptr::null_mut();
        let dib = CreateDIBSection(screen, &info, 0, &mut bits, std::ptr::null_mut(), 0);
        if !dib.is_null() {
            SelectObject(dc, dib as HGDIOBJ);
        }
        ReleaseDC(std::ptr::null_mut(), screen);
        (dc, dib, bits as *mut u8)
    }
}

// ---------------------------------------------------------------- 画图小工具

struct Painter {
    dc: HDC,
    scale: f32,
    /// GDI+ 画布：圆角 / 圆 / 斜线走它才有抗锯齿（建不出来就退回 GDI 硬边）
    aa: Option<crate::aa::Canvas>,
}

impl Painter {
    fn s(&self, value: f32) -> i32 {
        s(value, self.scale)
    }

    unsafe fn fill(&self, left: i32, top: i32, right: i32, bottom: i32, color: u32) {
        let brush = CreateSolidBrush(color);
        let rect = RECT {
            left,
            top,
            right,
            bottom,
        };
        FillRect(self.dc, &rect, brush);
        DeleteObject(brush as *mut _);
    }

    unsafe fn round(
        &self,
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
        radius: i32,
        fill: u32,
        border: u32,
    ) {
        if let Some(aa) = &self.aa {
            aa.round(left, top, right, bottom, radius, fill, border);
            return;
        }
        let brush = CreateSolidBrush(fill);
        let pen = CreatePen(0, 1, border);
        let old_brush = SelectObject(self.dc, brush as HGDIOBJ);
        let old_pen = SelectObject(self.dc, pen as HGDIOBJ);
        RoundRect(self.dc, left, top, right, bottom, radius, radius);
        SelectObject(self.dc, old_pen);
        SelectObject(self.dc, old_brush);
        DeleteObject(pen as *mut _);
        DeleteObject(brush as *mut _);
    }

    /// 空心圆角框（键盘焦点框）：只画边，不盖住里面的内容
    unsafe fn ring(
        &self,
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
        radius: i32,
        color: u32,
        width: i32,
    ) {
        if let Some(aa) = &self.aa {
            aa.ring(left, top, right, bottom, radius, color, width);
            return;
        }
        let pen = CreatePen(0, width.max(1), color);
        let old_pen = SelectObject(self.dc, pen as HGDIOBJ);
        let old_brush = SelectObject(
            self.dc,
            windows_sys::Win32::Graphics::Gdi::GetStockObject(
                windows_sys::Win32::Graphics::Gdi::NULL_BRUSH,
            ),
        );
        RoundRect(self.dc, left, top, right, bottom, radius, radius);
        SelectObject(self.dc, old_brush);
        SelectObject(self.dc, old_pen);
        DeleteObject(pen as *mut _);
    }

    unsafe fn line(&self, x1: i32, y1: i32, x2: i32, y2: i32, color: u32, width: i32) {
        if let Some(aa) = &self.aa {
            aa.line(x1, y1, x2, y2, color, width);
            return;
        }
        let pen = CreatePen(0, width.max(1), color);
        let old = SelectObject(self.dc, pen as HGDIOBJ);
        MoveToEx(self.dc, x1, y1, std::ptr::null_mut());
        LineTo(self.dc, x2, y2);
        SelectObject(self.dc, old);
        DeleteObject(pen as *mut _);
    }

    unsafe fn circle(&self, cx: i32, cy: i32, radius: i32, fill: u32, border: u32) {
        if let Some(aa) = &self.aa {
            aa.circle(cx, cy, radius, fill, border);
            return;
        }
        let brush = CreateSolidBrush(fill);
        let pen = CreatePen(0, 1, border);
        let old_brush = SelectObject(self.dc, brush as HGDIOBJ);
        let old_pen = SelectObject(self.dc, pen as HGDIOBJ);
        windows_sys::Win32::Graphics::Gdi::Ellipse(
            self.dc,
            cx - radius,
            cy - radius,
            cx + radius,
            cy + radius,
        );
        SelectObject(self.dc, old_pen);
        SelectObject(self.dc, old_brush);
        DeleteObject(pen as *mut _);
        DeleteObject(brush as *mut _);
    }

    unsafe fn text(
        &self,
        text: &str,
        font: HFONT,
        color: u32,
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
        align: u32,
    ) {
        let old = SelectObject(self.dc, font as HGDIOBJ);
        SetBkMode(self.dc, 1);
        SetTextColor(self.dc, color);
        let mut rect = RECT {
            left,
            top,
            right,
            bottom,
        };
        let units = wide(text);
        DrawTextW(
            self.dc,
            units.as_ptr(),
            (units.len() - 1) as i32,
            &mut rect,
            align | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
        );
        SelectObject(self.dc, old);
    }


}

// ---------------------------------------------------------------- 状态

struct State {
    parent: HWND,
    interfaces: Vec<String>,
    width: i32,
    gauge: usize,
    interface: usize,
    refresh: usize,
    font: usize,
    ai_enabled: bool,
    /// 进程明细开关
    netproc_enabled: bool,
    ai_sources: [bool; 6],
    auto_start: bool,
    /// 活动统计（键鼠 / 历史 / 应用使用）
    stats_enabled: bool,
    shot_enabled: bool,
    /// 滚动截图自动滚动（底部「附加功能」第一颗胶囊，默认开）
    scroll_auto: bool,
    /// 剪贴板历史（第二颗胶囊）
    clipboard_enabled: bool,
    /// 演示放大（第二颗胶囊）
    presenter_zoom: bool,
    /// 演示放大倍率（百分比）
    presenter_zoom_level: i32,
    /// 独立图片查看器（页脚开关）
    viewer_enabled: bool,
    /// 录屏自动运镜（第五颗胶囊）
    record_auto_zoom: bool,
    ocr_enabled: bool,
    gif_enabled: bool,
    gif_fps: i32,
    gif_quality: i32,
    gif_seconds: i32,
    shot_hotkey: String,
    ocr_hotkey: String,
    gif_hotkey: String,
    /// 翻译总开关（和 AI 统计一样：关着的时候整块收起来）
    translate_enabled: bool,
    /// 翻译：服务商 0 = ChatGPT，1 = DeepSeek
    tr_provider: usize,
    tr_key: String,
    tr_model: String,
    tr_base: String,
    /// 正在编辑哪个输入框（None = 没在编辑）
    tr_edit: Option<TrField>,
    /// API Key 点了「显示」：不打码
    tr_show_key: bool,
    /// 「获取模型」拉回来的列表：(模型 id, 显示名)
    models: Vec<(String, String)>,
    /// 正在拉模型
    models_busy: bool,
    /// 拉模型失败的原因（显示在模型那一行下面）
    models_error: Option<String>,
    /// 三家（现在是两家）各自的一套 Key / 模型 / Base，切换服务商时照着搬
    tr_profiles: [netspeed_core::settings::TranslateProfile; 2],
    /// 输入框里的选中范围（字符下标，start..end）；None = 没选中
    tr_sel: Option<(usize, usize)>,
    /// 译成什么语言（TARGETS 的下标）
    tr_target: usize,
    /// 拉模型 / 测连接是给哪家发起的（回来时对不上就丢弃，免得串到别家）
    models_for: usize,
    /// 每个服务商这次会话里拉到的模型列表：再点「获取」直接用，别重复计费
    models_cache: [Vec<(String, String)>; 2],
    test_for: usize,
    /// 正在测连接
    test_busy: bool,
    /// 上一次测连接的结果：(成功?, 说明)
    test_result: Option<(bool, String)>,
    /// 光标位置（按 char 计）
    tr_caret: usize,
    /// 正在录制快捷键：0 = 没在录，1 = 截图，2 = 取字，3 = 录 GIF
    capture: usize,
    fonts: Fonts,
    scale: f32,
    hover: Option<Hit>,
    /// 键盘焦点（Tab 走一圈）；鼠标一动就清掉，避免两个「当前项」打架
    focus: Option<Hit>,
    /// 最近一次操作是键盘：只有键盘操作才画焦点框
    keyboard: bool,
    slider_drag: bool,
    /// 常驻双缓冲：拖动滑杆时每秒要重画几十次，每帧新建 DIB 会明显卡（660×1308 约 3.4 MB）
    back: Option<(HDC, HBITMAP)>,
    back_size: (i32, i32),
    /// 正在拖滚动条滑块
    scroll_drag: bool,
    /// 内容区滚动位置（像素，0 = 顶部）
    scroll: i32,
    /// 自己这个窗口（动效线程要往里投消息）
    hwnd: HWND,
    /// 当前标签页：0 = 显示设置，1 = 活动统计
    tab: usize,
    /// 活动统计面板（第一次切过去才建，没开统计就不用去碰库）
    stats: Option<Box<crate::stats_ui::Panel>>,
    /// 用量历史面板（同理，切过去才加载）
    history: Option<Box<crate::history_ui::Embed>>,
    /// 用量历史整页要重画（切标签、数据/区间变了、窗口尺寸变了）
    hist_full: bool,
    /// 当前定时器间隔（0 = 没开），用来避免每帧重设
    timer_ms: i32,
    /// 标签切换动效：0 = 刚切到，1 = 到位
    tab_anim: f32,
    /// 切换方向：+1 往右滑，-1 往左滑
    tab_dir: f32,
    /// 开关滑块位置（0 = 关，1 = 开）；按下标是 SW_* 那一套
    sw: [f32; 9],
    /// 翻译区块的「展开度」：0 = 收起，1 = 完全展开
    tr_open: f32,
    /// AI 来源那六格的手风琴展开度
    ai_open: f32,
    /// 上一帧动效的时间
    anim_at: Option<std::time::Instant>,
    popup: HWND,
    /// 弹出的下拉是第几行（0 = 没开）——只高亮那一行，别让四个下拉一起变灰
    popup_row: usize,
}

/// 双缓冲是裸 GDI 句柄，`Box<State>` 析构不会替你回收。
///
/// 不删的话每开一次设置窗就漏掉一个内存 DC + 一张整窗 DIB（150% 缩放下约 4.4 MB），
/// 实测开/关 10 次：GDI 句柄 56 → 76、私有内存 52 MB → 96 MB。面板是长期驻留的进程，
/// 漏得越多创建窗口/绘屏越慢，最后连整个桌面都发涩 —— 所以必须在这里收尾。
impl Drop for State {
    fn drop(&mut self) {
        if let Some((dc, dib)) = self.back.take() {
            unsafe {
                DeleteObject(dib as *mut _);
                DeleteDC(dc);
            }
        }
    }
}

struct Layout {
    close: RECT,
    done: RECT,
    /// 滑杆的点击区域（比视觉上的轨道高，好点）
    slider: RECT,
    /// 四个下拉：0 = 字号、1 = 指示条、2 = 网卡、3 = 刷新（行号 = 下标 + 1）
    selects: [RECT; 4],
    ai_toggle: RECT,
    ai_sources: [RECT; 6],
    shot_toggle: RECT,
    ocr_toggle: RECT,
    gif_toggle: RECT,
    /// 「录制」行三颗胶囊：画质 / 时长 / 帧率
    gif_quality: RECT,
    gif_seconds: RECT,
    gif_fps: RECT,
    shot_hotkey: RECT,
    ocr_hotkey: RECT,
    gif_hotkey: RECT,
    /// 底部「附加功能」一排胶囊（下标和 FEATURES 对应）
    feature_chips: [RECT; FEATURES.len()],
    /// 「双击 Ctrl 放大」的倍率胶囊（点一下换一档）
    zoom_pill: RECT,
    /// 页脚左边的「开机自启」整行热区
    auto_start: RECT,
    /// 页脚「检查更新」按钮
    update: RECT,
    /// 页脚「活动统计」开关（在开机自启右边）
    stats_toggle: RECT,
    /// 页脚「进程明细」开关（在活动统计右边）
    netproc_toggle: RECT,
    /// 页脚「图片查看器」开关（在进程明细右边）
    viewer_toggle: RECT,
    /// 翻译区块：两颗服务商胶囊 + 三个输入框
    tr_chatgpt: RECT,
    tr_deepseek: RECT,
    tr_key: RECT,
    tr_model: RECT,
    tr_base: RECT,
    /// API Key 输入框右边的「显示 / 隐藏」热区
    tr_reveal: RECT,
    /// 「翻译」小标题右边那颗总开关
    tr_toggle: RECT,
    /// 模型那一格右边的「获取」
    tr_fetch: RECT,
    /// 「测试连接」
    tr_test: RECT,
    /// 目标语言胶囊（翻译标题右边、总开关左边）
    tr_target: RECT,
}

/// 翻译区块里可编辑的输入框
#[derive(Clone, Copy, PartialEq, Eq)]
enum TrField {
    Key,
    Model,
    Base,
}

/// 翻译输入框的几何：一行高 30，宽度铺满右列
fn input_rect(top: i32, left: i32, right: i32, height: i32) -> RECT {
    RECT {
        left,
        top,
        right,
        bottom: top + height,
    }
}

fn layout(state: &State, client: RECT) -> Layout {
    let scale = state.scale;
    let pad = s(20.0, scale);
    let right = client.right - pad;

    let close_size = s(26.0, scale);
    let close = RECT {
        left: right - close_size,
        top: s(16.0, scale),
        right,
        bottom: s(16.0, scale) + close_size,
    };

    let done_w = s(92.0, scale);
    let done_h = s(32.0, scale);
    let done = RECT {
        left: right - done_w,
        top: client.bottom - pad - done_h,
        right,
        bottom: client.bottom - pad,
    };
    // 页脚左边两个开关：开机自启 + 活动统计
    let auto_right = (pad + s(4.0, scale) + s(170.0, scale)).min(done.left - s(12.0, scale));

    // 两列：左列 pad .. left_right，右列 right_left .. right
    let col_gutter = s(COL_GUTTER, scale);
    let col_w = ((right - pad - col_gutter) / 2).max(s(200.0, scale));
    let left_right = pad + col_w;
    let right_left = left_right + col_gutter;
    // 左列还是「标签在左、控件在右」；右列的翻译是表单，控件从列左缘起
    let control_left = pad + s(COL_LABEL_W, scale);

    let row_center = |index: usize| -> i32 {
        s(ROW_FIRST + ROW_STEP * index as f32, scale) + s(ROW_STEP * 0.5 - 6.0, scale)
    };

    // 第 0 行是字号（下拉），滑杆停在原来的位置（第 1 行）
    let slider = RECT {
        left: control_left,
        top: row_center(1) - s(14.0, scale),
        right: left_right - s(88.0, scale),
        bottom: row_center(1) + s(14.0, scale),
    };

    let mut selects = [RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    }; 4];
    // 字号占第 0 行，其余三个接着往下摆（跳过滑杆那一行）
    let rows = [0usize, 2, 3, 4];
    let height = s(32.0, scale);
    for (slot, row) in selects.iter_mut().zip(rows) {
        let center = row_center(row);
        *slot = RECT {
            left: control_left,
            top: center - height / 2,
            right: left_right,
            bottom: center + height / 2,
        };
    }

    let row_h = s(SHOT_ROW_H, scale);
    let shot_top = s(SHOT_FIRST_TOP, scale);
    let ocr_top = s(SHOT_OCR_TOP, scale);
    let gif_top = s(SHOT_GIF_TOP, scale);
    let switcher_w = s(40.0, scale);
    let hotkey_w = s(116.0, scale);
    let hotkey_h = s(26.0, scale);
    let hotkey_right = right - switcher_w - s(10.0, scale);
    let hotkey_left = hotkey_right - hotkey_w;
    // 「录制」行的三颗胶囊（画质 / 时长 / 帧率），单独占一行，右缘和开关那一列对齐
    let rec_top = s(SHOT_REC_TOP, scale);
    let pill_w = s(74.0, scale);
    let pill_gap = s(8.0, scale);
    let pill_h = s(26.0, scale);
    let pill_x = right - (pill_w * 3 + pill_gap * 2);
    let pill_y = rec_top + (row_h - pill_h) / 2;
    let pill = |index: i32| RECT {
        left: pill_x + index * (pill_w + pill_gap),
        right: pill_x + index * (pill_w + pill_gap) + pill_w,
        top: pill_y,
        bottom: pill_y + pill_h,
    };
    let (quality_pill, seconds_pill, fps_pill) = (pill(0), pill(1), pill(2));

    // 底部「附加功能」：一排胶囊，从左往右排
    let mut feature_chips = [RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    }; FEATURES.len()];
    for (index, slot) in feature_chips.iter_mut().enumerate() {
        let left = pad + index as i32 * (s(FEATURE_CHIP_W, scale) + s(FEATURE_GAP, scale));
        *slot = RECT {
            left,
            top: s(FEATURE_CHIP_TOP, scale),
            right: left + s(FEATURE_CHIP_W, scale),
            bottom: s(FEATURE_CHIP_TOP + FEATURE_CHIP_H, scale),
        };
    }
    // 「双击 Ctrl 放大」的倍率胶囊：紧跟在胶囊排后面，点一下换一档
    let zoom_left = pad
        + FEATURES.len() as i32 * (s(FEATURE_CHIP_W, scale) + s(FEATURE_GAP, scale));
    let zoom_pill = RECT {
        left: zoom_left,
        top: s(FEATURE_CHIP_TOP, scale),
        right: zoom_left + s(92.0, scale),
        bottom: s(FEATURE_CHIP_TOP + FEATURE_CHIP_H, scale),
    };

    Layout {
        close,
        done,
        slider,
        selects,
        ai_toggle: RECT {
            left: pad + s(4.0, scale),
            top: s(AI_TOGGLE_TOP, scale),
            right: left_right,
            bottom: s(AI_TOGGLE_TOP + AI_ROW_H, scale),
        },
        ai_sources: ai_source_rects(scale, pad + s(4.0, scale), left_right),
        shot_toggle: RECT {
            left: right_left,
            top: shot_top,
            right,
            bottom: shot_top + row_h,
        },
        ocr_toggle: RECT {
            left: right_left,
            top: ocr_top,
            right,
            bottom: ocr_top + row_h,
        },
        shot_hotkey: RECT {
            left: hotkey_left,
            top: shot_top + (row_h - hotkey_h) / 2,
            right: hotkey_right,
            bottom: shot_top + (row_h - hotkey_h) / 2 + hotkey_h,
        },
        ocr_hotkey: RECT {
            left: hotkey_left,
            top: ocr_top + (row_h - hotkey_h) / 2,
            right: hotkey_right,
            bottom: ocr_top + (row_h - hotkey_h) / 2 + hotkey_h,
        },
        gif_toggle: RECT {
            left: right_left,
            top: gif_top,
            right,
            bottom: gif_top + row_h,
        },
        gif_fps: fps_pill,
        gif_quality: quality_pill,
        gif_seconds: seconds_pill,
        gif_hotkey: RECT {
            left: hotkey_left,
            top: gif_top + (row_h - hotkey_h) / 2,
            right: hotkey_right,
            bottom: gif_top + (row_h - hotkey_h) / 2 + hotkey_h,
        },
        feature_chips,
        zoom_pill,
        // 页脚左边：标签 + 开关都在这个热区里
        auto_start: RECT {
            left: pad + s(4.0, scale),
            top: done.top,
            right: auto_right,
            bottom: done.bottom,
        },
        // 页脚：开机自启右边的「活动统计」开关
        stats_toggle: RECT {
            left: auto_right + s(14.0, scale),
            top: done.top,
            right: auto_right + s(14.0, scale) + s(132.0, scale),
            bottom: done.bottom,
        },
        // 再往右是「进程明细」（原来在托盘菜单里）
        netproc_toggle: RECT {
            left: auto_right + s(166.0, scale),
            top: done.top,
            right: auto_right + s(166.0, scale) + s(132.0, scale),
            bottom: done.bottom,
        },
        // 页脚第四个开关：图片查看器（放在这里不用挤内容区，也不会多出滚动条）
        viewer_toggle: RECT {
            left: auto_right + s(314.0, scale),
            top: done.top,
            right: auto_right + s(314.0, scale) + s(132.0, scale),
            bottom: done.bottom,
        },
        // 翻译是表单：标签在控件上方，控件铺满整列（从列左缘起，不再空出标签列）
        tr_chatgpt: RECT {
            left: right_left,
            top: s(TR_ROW1_TOP, scale),
            right: right_left + (right - right_left - s(6.0, scale)) / 2,
            bottom: s(TR_ROW1_TOP + TR_BOX_H, scale),
        },
        tr_deepseek: RECT {
            left: right_left + (right - right_left - s(6.0, scale)) / 2 + s(6.0, scale),
            top: s(TR_ROW1_TOP, scale),
            right,
            bottom: s(TR_ROW1_TOP + TR_BOX_H, scale),
        },
        // 翻译标题右边、开关左边的「目标 自动」
        tr_target: RECT {
            left: right - s(184.0, scale),
            top: s(TR_TITLE_TOP + 1.0, scale),
            right: right - s(48.0, scale),
            bottom: s(TR_TITLE_TOP + 27.0, scale),
        },
        // Base URL 下面那行「测试连接」
        tr_test: RECT {
            left: right_left,
            top: s(TR_ROW4_TOP + TR_BOX_H + 8.0, scale),
            right: right_left + s(92.0, scale),
            bottom: s(TR_ROW4_TOP + TR_BOX_H + 32.0, scale),
        },
        // 模型那一格右边的「获取」
        tr_fetch: RECT {
            left: right - s(52.0, scale),
            top: s(TR_ROW2_TOP + 2.0, scale),
            right: right - s(8.0, scale),
            bottom: s(TR_ROW2_TOP + TR_BOX_H - 2.0, scale),
        },
        tr_model: input_rect(
            s(TR_ROW2_TOP, scale),
            right_left,
            right,
            s(TR_BOX_H, scale),
        ),
        tr_key: input_rect(
            s(TR_ROW3_TOP, scale),
            right_left,
            right,
            s(TR_BOX_H, scale),
        ),
        tr_base: input_rect(
            s(TR_ROW4_TOP, scale),
            right_left,
            right,
            s(TR_BOX_H, scale),
        ),
        // 「翻译」标题右边那颗开关：关掉以后整块像手风琴一样收起来
        tr_toggle: RECT {
            left: right - s(34.0, scale),
            top: s(TR_TITLE_TOP + 1.5, scale),
            right,
            bottom: s(TR_TITLE_TOP + 1.5 + 18.0, scale),
        },
        // API Key 输入框右边的「显示 / 隐藏」
        tr_reveal: RECT {
            left: right - s(48.0, scale),
            top: s(TR_ROW3_TOP + 2.0, scale),
            right: right - s(8.0, scale),
            bottom: s(TR_ROW3_TOP + TR_BOX_H - 2.0, scale),
        },
        // 页脚右侧：检查更新，紧挨着「完成」
        update: RECT {
            left: done.left - s(12.0, scale) - s(104.0, scale),
            top: done.top,
            right: done.left - s(12.0, scale),
            bottom: done.bottom,
        },
    }
}

fn ai_source_rects(scale: f32, left: i32, right: i32) -> [RECT; 6] {
    // 两列三行：一列六行会把这一列顶得比左边高
    let gutter = s(12.0, scale);
    let column = ((right - left - gutter) / 2).max(s(80.0, scale));
    let top0 = s(AI_SOURCES_TOP, scale);
    let row_h = s(AI_SOURCE_ROW_H, scale);

    let mut rects = [RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    }; 6];
    for (index, slot) in rects.iter_mut().enumerate() {
        let column_index = (index / 3) as i32;
        let row = (index % 3) as i32;
        let left = left + column_index * (column + gutter);
        let top = top0 + row * row_h;
        *slot = RECT {
            left,
            top,
            right: left + column,
            bottom: top + row_h,
        };
    }
    rects
}

fn contains(rect: &RECT, point: POINT) -> bool {
    point.x >= rect.left && point.x < rect.right && point.y >= rect.top && point.y < rect.bottom
}

/// 内容区在窗口里的可见范围（页头分隔线和页脚分割线之间）
fn content_viewport(state: &State, client: RECT) -> (i32, i32) {
    let top = s(CONTENT_TOP, state.scale);
    let bottom = (client.bottom - s(FOOTER_H, state.scale)).max(top);
    (top, bottom)
}

/// 最多能往下滚多少像素
fn max_scroll(state: &State, client: RECT) -> i32 {
    let (top, bottom) = content_viewport(state, client);
    let content = s(CONTENT_BOTTOM - CONTENT_TOP, state.scale);
    let overflow = content - (bottom - top);
    // 留 2px 容差：默认高度下正好铺满，别因为取整差 1px 就冒出一条没用的滚动条
    if overflow <= s(2.0, state.scale) {
        0
    } else {
        overflow
    }
}

/// 竖向滚动条的几何：绘制和拖动共用同一套算法
struct ScrollBar {
    x: i32,
    track_w: i32,
    track_top: i32,
    track_bottom: i32,
    thumb_h: i32,
    travel: i32,
}

impl ScrollBar {
    fn thumb_top(&self, scroll: i32, max: i32) -> i32 {
        if self.travel <= 0 || max <= 0 {
            return self.track_top;
        }
        let ratio = scroll.clamp(0, max) as f32 / max as f32;
        self.track_top + (self.travel as f32 * ratio).round() as i32
    }

    /// 鼠标 y → 新的 scroll（让滑块中心跟着鼠标走）
    fn scroll_at(&self, y: i32, max: i32) -> i32 {
        if self.travel <= 0 || max <= 0 {
            return 0;
        }
        let offset = y - self.track_top - self.thumb_h / 2;
        let ratio = offset as f32 / self.travel as f32;
        (ratio * max as f32).round().clamp(0.0, max as f32) as i32
    }

    /// 命中区比画出来的 4px 宽一点，不然不好点
    fn hot(&self, scale: f32) -> RECT {
        let pad = s(4.0, scale);
        RECT {
            left: self.x - pad,
            top: self.track_top,
            right: self.x + self.track_w + pad,
            bottom: self.track_bottom,
        }
    }
}

fn scroll_bar(state: &State, client: RECT) -> ScrollBar {
    let scale = state.scale;
    let (view_top, view_bottom) = content_viewport(state, client);
    let track_w = s(4.0, scale);
    let x = client.right - s(9.0, scale);
    let track_top = view_top + s(4.0, scale);
    let track_bottom = view_bottom - s(4.0, scale);
    let track_h = (track_bottom - track_top).max(1);
    let span = s(CONTENT_BOTTOM - CONTENT_TOP, scale).max(1);
    let thumb_h = ((track_h as f32) * (track_h as f32) / (span as f32)).round() as i32;
    let thumb_h = thumb_h.clamp(s(24.0, scale), track_h);
    ScrollBar {
        x,
        track_w,
        track_top,
        track_bottom,
        thumb_h,
        travel: (track_h - thumb_h).max(0),
    }
}

fn state_of(hwnd: HWND) -> *mut State {
    unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut State }
}

fn text_of_row(state: &State, row: usize) -> String {
    match row {
        1 => FONT_OPTIONS
            .get(state.font)
            .map(|(label, _)| *label)
            .unwrap_or("标准")
            .to_string(),
        2 => GAUGE_OPTIONS
            .get(state.gauge)
            .map(|(label, _)| *label)
            .unwrap_or("内存占用")
            .to_string(),
        3 => {
            if state.interface == 0 {
                "自动（全部合计）".to_string()
            } else {
                state
                    .interfaces
                    .get(state.interface - 1)
                    .cloned()
                    .unwrap_or_else(|| "自动（全部合计）".to_string())
            }
        }
        _ => REFRESH_OPTIONS
            .get(state.refresh)
            .map(|(label, _)| *label)
            .unwrap_or("0.5 秒")
            .to_string(),
    }
}

/// 每一行的标题。加/改设置先动这张表，绘制按行号查它。
const ROW_TITLES: [&str; ROW_COUNT] = ["字号", "面板宽度", "底部指示条", "网卡", "刷新间隔"];

/// 某一行的标题（按行号查表，越界返回空串而不是 panic）
fn row_title(row: usize) -> &'static str {
    ROW_TITLES.get(row).copied().unwrap_or("")
}


// ---------------------------------------------------------------- 绘画

unsafe fn paint(hwnd: HWND) {
    let state = state_of(hwnd);
    if state.is_null() {
        return;
    }
    let mut client = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    GetClientRect(hwnd, &mut client);
    if client.right <= 0 || client.bottom <= 0 {
        return;
    }
    let mut ps: PAINTSTRUCT = std::mem::zeroed();
    let hdc = BeginPaint(hwnd, &mut ps);
    paint_into(hdc, &mut *state, client);
    EndPaint(hwnd, &mut ps);
}

/// 活动统计面板在设置窗里的可视区域：缩放比例 + 顶部偏移（客户端像素）。
///
/// 统计版式是 900×680，其中顶部 64 是它自己的页头——嵌进来以后页头由设置窗的标签条
/// 代替，所以那一截会被裁掉。
fn stats_viewport(state: &State, client: RECT) -> (f32, f32) {
    let header = (64.0 * state.scale).max(1.0);
    let avail_w = client.right as f32;
    let avail_h = (client.bottom as f32 - header).max(1.0);
    let body_h = crate::stats_ui::H - crate::stats_ui::MASTHEAD;
    let scale = (avail_w / crate::stats_ui::W)
        .min(avail_h / body_h)
        .clamp(0.45, 1.6);
    let used = body_h * scale;
    // 竖直居中：上下各留一点空白，比在底下堆一大块空更好看
    let top = header + ((avail_h - used) / 2.0).max(0.0);
    (scale, top)
}

/// 把统计面板画进设置窗的后缓冲
unsafe fn draw_stats_panel(dc: HDC, state: &mut State, client: RECT) {
    let Some(panel) = state.stats.as_ref() else {
        return;
    };
    let (scale, top) = stats_viewport(state, client);
    let dark = !crate::theme::taskbar_is_light();
    let saved = SaveDC(dc);
    // 顺序要紧：裁剪矩形吃的是逻辑坐标，必须在改视口原点之前设
    IntersectClipRect(dc, 0, top.round() as i32, client.right, client.bottom);
    let slide = ((1.0 - state.tab_anim) * 36.0 * state.tab_dir * scale).round() as i32;
    SetViewportOrgEx(
        dc,
        slide,
        (top - crate::stats_ui::MASTHEAD * scale).round() as i32,
        std::ptr::null_mut(),
    );
    panel.paint(dc, scale, dark, Some(crate::theme::ui().surface));
    RestoreDC(dc, saved);
}

/// 把「用量历史」画进设置窗的后缓冲。
///
/// 它自己那套版式顶部有一行标题和关闭/最小化按钮——嵌进来以后这些由设置窗负责，
/// 所以把顶部 56px 推到裁剪区外面，剩下的范围药丸、图表、明细表照原样画。
unsafe fn draw_history_panel(dc: HDC, state: &mut State, client: RECT) -> Option<RECT> {
    let header = (64.0 * state.scale).round() as i32;
    let top_gap = (56.0 * state.scale).round() as i32;
    // 右边和底下留 10px：滚动条和表格最后一行不至于贴着卡片边缘被切掉
    let margin = (10.0 * state.scale).round() as i32;
    let width = client.right - margin;
    let height = client.bottom - header + top_gap - margin;
    let slide = ((1.0 - state.tab_anim) * 36.0 * state.tab_dir * state.scale).round() as i32;

    // 整页重画时刷底色（滑入时不会露出上一页）；局部重画时整块都会被覆盖，省掉
    if state.hist_full {
        let brush = CreateSolidBrush(crate::theme::ui().surface);
        let rect = RECT {
            left: 0,
            top: header,
            right: client.right,
            bottom: client.bottom,
        };
        FillRect(dc, &rect, brush);
        DeleteObject(brush as *mut _);
    }

    let Some(embed) = state.history.as_mut() else {
        return None;
    };
    let saved = SaveDC(dc);
    IntersectClipRect(dc, 0, header, client.right, client.bottom);
    SetViewportOrgEx(dc, slide, header - top_gap, std::ptr::null_mut());
    // 这一帧刚把底色刷掉时，内嵌页的缓存虽然有效，也必须整张贴回来
    let dirty = if state.hist_full {
        embed.paint_full(dc, width, height, state.scale)
    } else {
        embed.paint(dc, width, height, state.scale)
    };
    RestoreDC(dc, saved);

    dirty.map(|(l, t, r, b)| RECT {
        left: l + slide,
        top: t + header - top_gap,
        right: r + slide,
        bottom: b + header - top_gap,
    })
}

/// 把界面画到任意 DC（窗口的 WM_PAINT、WM_PRINTCLIENT、离屏预览共用）
unsafe fn paint_into(hdc: HDC, state: &mut State, client: RECT) {
    let frame_start = timing().then(std::time::Instant::now);
    let c = crate::theme::ui();

    // 尺寸没变就复用上一帧的缓冲；变了才重建
    let size = (client.right, client.bottom);
    if state.back.is_none() || state.back_size != size {
        if let Some((old_dc, old_dib)) = state.back.take() {
            DeleteObject(old_dib as *mut _);
            DeleteDC(old_dc);
        }
        let (dc, dib, _bits) = make_dib(size.0, size.1);
        if dc.is_null() || dib.is_null() {
            return;
        }
        state.back = Some((dc, dib));
        state.back_size = size;
    }
    let (dc, _dib) = match state.back {
        Some((dc, dib)) => (dc, dib),
        None => return,
    };

    let p = Painter {
        dc,
        scale: state.scale,
        aa: crate::aa::Canvas::new(dc),
    };

    // 「用量历史」页的动画帧：页头和卡片都没变，只重画下面那块、只贴那一块。
    // 整窗重画 + 两次整窗贴图是之前 4~5ms 的主要开销。
    if state.tab == 2 && !state.hist_full {
        let needs_full = state
            .history
            .as_ref()
            .map(|embed| embed.needs_full())
            .unwrap_or(true);
        if !needs_full {
            let header = (64.0 * state.scale).round() as i32;
            let dirty = draw_history_panel(dc, state, client);
            let area = dirty.unwrap_or(RECT {
                left: 0,
                top: header,
                right: client.right,
                bottom: client.bottom,
            });
            let (left, top) = (area.left.max(0), area.top.max(header));
            let (right, bottom) = (area.right.min(client.right), area.bottom.min(client.bottom));
            if right > left && bottom > top {
                BitBlt(
                    hdc,
                    left,
                    top,
                    right - left,
                    bottom - top,
                    dc,
                    left,
                    top,
                    SRCCOPY,
                );
            }
            if let Some(start) = frame_start {
                crate::debug_log(&format!(
                    "tab2 partial {}us",
                    start.elapsed().as_micros()
                ));
            }
            return;
        }
    }

    let l = layout(state, client);

    // 底色 + 卡片（卡片铺满客户区，圆角靠 DWM）
    p.fill(0, 0, client.right, client.bottom, c.bg);
    p.round(
        0,
        0,
        client.right,
        client.bottom,
        p.s(16.0),
        c.surface,
        c.border,
    );

    let pad = p.s(20.0);
    let content_right = client.right - pad;
    // 两列的边界（和 layout() 里的算法必须一致，否则点击和画面会错位）
    let col_gutter = p.s(COL_GUTTER);
    let col_w = ((content_right - pad - col_gutter) / 2).max(p.s(200.0));
    let left_right = pad + col_w;
    let right_left = left_right + col_gutter;
    let control_left = pad + p.s(COL_LABEL_W);

    // 标签条：显示设置 / 活动统计（原来这里只有一行标题）
    let mut tx = pad + p.s(4.0);
    for (index, label) in ["显示设置", "活动统计", "用量历史"].iter().enumerate() {
        let active = state.tab == index;
        let hovered = state.hover == Some(Hit::Tab(index));
        let tab_w = p.s(120.0);
        let tab_top = p.s(18.0);
        let tab_h = p.s(34.0);
        p.text(
            label,
            state.fonts.title,
            if active {
                c.text
            } else if hovered {
                c.text
            } else {
                c.text3
            },
            tx,
            tab_top,
            tx + tab_w,
            tab_top + tab_h,
            DT_CENTER_ALIGN,
        );
        if active {
            // 选中的标签用一条蓝线压住分隔线，和统计窗口的页签同一套语言
            let y = tab_top + tab_h - p.s(2.0);
            p.fill(tx, y, tx + tab_w, y + p.s(2.0), c.accent);
        }
        tx += tab_w + p.s(6.0);
    }

    // 关闭 ×
    let close_hover = state.hover == Some(Hit::Close);
    if close_hover {
        p.round(
            l.close.left,
            l.close.top,
            l.close.right,
            l.close.bottom,
            p.s(8.0),
            c.chip,
            c.chip,
        );
    }
    let cx = (l.close.left + l.close.right) / 2;
    let cy = (l.close.top + l.close.bottom) / 2;
    let arm = p.s(5.0);
    let ink = if close_hover { c.text } else { c.text2 };
    p.line(cx - arm, cy - arm, cx + arm, cy + arm, ink, p.s(1.4));
    p.line(cx - arm, cy + arm, cx + arm, cy - arm, ink, p.s(1.4));

    // 顶部分割线
    p.fill(0, p.s(64.0), client.right, p.s(65.0), c.border);

    // 用量历史标签页：整块交给历史面板画
    if state.tab == 2 {
        let _ = draw_history_panel(dc, state, client);
        state.hist_full = false;
        BitBlt(hdc, 0, 0, client.right, client.bottom, dc, 0, 0, SRCCOPY);
        if let Some(start) = frame_start {
            crate::debug_log(&format!("settings tab2 frame {}us", start.elapsed().as_micros()));
        }
        return;
    }

    // 活动统计标签页：整块交给统计面板画，设置自己的内容和页脚都不画
    if state.tab == 1 {
        draw_stats_panel(dc, state, client);
        BitBlt(hdc, 0, 0, client.right, client.bottom, dc, 0, 0, SRCCOPY);
        return;
    }

    // ---------------------------------------------------------------- 可滚动内容
    //
    // 窗口比内容矮时（小屏 / 高缩放）只滚中间这一段：页头（标题、×）和
    // 页脚（完成按钮）固定不动。用 GDI 的视口原点做平移，画图函数里的
    // 坐标还是「未滚动」的绝对值，裁剪区负责把超出部分切掉。
    let (view_top, view_bottom) = content_viewport(state, client);
    let max = max_scroll(state, client);
    if state.scroll > max {
        state.scroll = max;
    }
    if state.scroll < 0 {
        state.scroll = 0;
    }
    let scroll = state.scroll;

    // 切标签时的滑入：和另外两个标签一致，页头不动、内容滑
    let slide = ((1.0 - state.tab_anim) * 36.0 * state.tab_dir * state.scale).round() as i32;
    let saved = SaveDC(dc);
    if saved != 0 {
        IntersectClipRect(dc, 0, view_top, client.right, view_bottom);
        SetViewportOrgEx(dc, slide, -scroll, std::ptr::null_mut());
    }
    // GDI+ 不认视口原点和 GDI 裁剪区，滚动那点位移和裁剪区得自己补上，
    // 否则滚起来以后「抗锯齿的那一半」会原地不动 / 画到页头上去
    if let Some(aa) = &p.aa {
        aa.translate(slide, -scroll);
        // 可见带是窗口的 view_top..view_bottom，换算回「没滚动」的内容坐标
        aa.clip_rect(
            -slide,
            view_top + scroll,
            client.right - slide,
            view_bottom + scroll,
        );
    }

    // 两个颜色按 t 混合（开关轨道、手风琴淡入淡出都用它）
    let mix = |a: u32, b: u32, t: f32| -> u32 {
        let t = t.clamp(0.0, 1.0);
        let ch = |shift: u32| -> u32 {
            let av = ((a >> shift) & 0xFF) as f32;
            let bv = ((b >> shift) & 0xFF) as f32;
            ((av + (bv - av) * t).round() as u32) & 0xFF
        };
        ch(0) | (ch(8) << 8) | (ch(16) << 16)
    };

    // 开关：轨道颜色和滑块位置都跟着 t（0 = 关，1 = 开）走，动效就是在改 t
    let switch = |left: i32, top: i32, width: i32, height: i32, t: f32| {
        let t = t.clamp(0.0, 1.0);
        let track = mix(c.chip, c.accent, t);
        p.round(
            left,
            top,
            left + width,
            top + height,
            height,
            track,
            track,
        );
        let pad = p.s(3.0);
        let radius = (height / 2 - pad).max(p.s(2.0));
        let cx0 = left + height / 2;
        let cx1 = left + width - height / 2;
        let cx = cx0 + ((cx1 - cx0) as f32 * t).round() as i32;
        p.circle(cx, top + height / 2, radius, KNOB, KNOB);
    };

    // 区块标题：小号灰字 + 后面拖一条细线（方向 A 的分组语言）
    let section = |text: &str, top: i32, left: i32, rule_right: i32| {
        let width = crate::shot::text_width(p.dc, text, state.fonts.small);
        p.text(
            text,
            state.fonts.small,
            c.text3,
            left,
            top,
            rule_right,
            top + p.s(15.0),
            DT_LEFT,
        );
        let y = top + p.s(7.0);
        p.fill(
            left + width + p.s(10.0),
            y,
            rule_right,
            y + 1,
            mix_white(c.border, 0.25),
        );
    };

    // 行
    for row in 0..ROW_COUNT {
        let top = p.s(ROW_FIRST + ROW_STEP * row as f32);
        let bottom = p.s(ROW_FIRST + ROW_STEP * (row + 1) as f32);
        let center = (top + bottom) / 2 - p.s(6.0);

        let label = row_title(row);
        p.text(
            label,
            state.fonts.label,
            c.text,
            pad + p.s(4.0),
            center - p.s(11.0),
            control_left - p.s(12.0),
            center + p.s(11.0),
            DT_LEFT,
        );

        if row < ROW_COUNT - 1 {
            // 行间很淡的细线（只铺左列）
            p.fill(
                pad + p.s(4.0),
                bottom,
                left_right,
                bottom + 1,
                mix_white(c.border, 0.45),
            );
        }
    }

    // 滑杆
    {
        let track = l.slider;
        let mid = (track.top + track.bottom) / 2;
        let track_h = p.s(4.0);
        let knob_r = if state.slider_drag || state.hover == Some(Hit::Slider) {
            p.s(9.0)
        } else {
            p.s(8.0)
        };

        // 圆钮留出半径，别让它在两端半个身子探出轨道
        let travel_left = track.left + knob_r;
        let travel_right = (track.right - knob_r).max(travel_left + 1);
        let knob_x = travel_left
            + ((state.width - 72) as f32 / (360.0 - 72.0) * (travel_right - travel_left) as f32)
                .round() as i32;

        p.round(
            track.left,
            mid - track_h / 2,
            track.right,
            mid + track_h / 2,
            track_h,
            c.chip,
            c.chip,
        );
        p.round(
            track.left,
            mid - track_h / 2,
            knob_x.max(track.left + track_h),
            mid + track_h / 2,
            track_h,
            c.accent,
            c.accent,
        );
        p.circle(knob_x, mid, knob_r, KNOB, mix_white(c.border, 0.1));
        p.circle(knob_x, mid, knob_r - p.s(3.0), KNOB, KNOB);

        // 数值（固定在列右侧，不跟着圆钮跑，避免文字框被挤成负数）
        p.text(
            &format!("{} px", state.width),
            state.fonts.value,
            c.text2,
            left_right - p.s(80.0),
            mid - p.s(10.0),
            left_right,
            mid + p.s(10.0),
            DT_RIGHT,
        );
    }

    // 四个下拉（字号 / 指示条 / 网卡 / 刷新）
    //
    // 方向 A 的语言：平时不套盒子，就是「值 + 箭头」右对齐；悬停 / 展开才给一层很淡的底。
    for (index, slot) in l.selects.iter().enumerate() {
        let rect = *slot;
        let row = index + 1;
        let hovered = state.hover == Some(Hit::Select(row));
        let open = state.popup != std::ptr::null_mut() && state.popup_row == row;
        if hovered || open {
            p.round(
                rect.left - p.s(8.0),
                rect.top,
                rect.right + p.s(4.0),
                rect.bottom,
                p.s(7.0),
                c.chip,
                c.chip,
            );
        }
        p.text(
            &text_of_row(state, row),
            state.fonts.value,
            c.text,
            rect.left,
            rect.top,
            rect.right - p.s(22.0),
            rect.bottom,
            DT_RIGHT,
        );

        // chevron
        let ax = rect.right - p.s(15.0);
        let ay = (rect.top + rect.bottom) / 2 - p.s(2.0);
        let step = p.s(4.5);
        p.line(ax, ay, ax + step, ay + step, c.text2, p.s(1.4));
        p.line(ax + step, ay + step, ax + step * 2, ay, c.text2, p.s(1.4));
    }

    // ---------------------------------------------------------------- AI 统计
    section("AI 统计", p.s(AI_TITLE_TOP), pad + p.s(4.0), left_right);

    let toggle = l.ai_toggle;
    let mid = (toggle.top + toggle.bottom) / 2;
    if state.hover == Some(Hit::AiToggle) {
        p.round(
            toggle.left,
            toggle.top + p.s(1.0),
            left_right,
            toggle.bottom - p.s(1.0),
            p.s(8.0),
            c.chip,
            c.chip,
        );
    }
    p.text(
        "启用 AI 统计",
        state.fonts.label,
        c.text,
        pad + p.s(4.0),
        toggle.top,
        toggle.right - p.s(70.0),
        toggle.top + p.s(22.0),
        DT_LEFT,
    );
    p.text(
        if state.ai_enabled {
            "常驻采集：停在别的视图也在累计"
        } else {
            "关闭时不起线程、不读任何会话文件"
        },
        state.fonts.small,
        c.text3,
        pad + p.s(4.0),
        mid,
        toggle.right - p.s(70.0),
        toggle.bottom,
        DT_LEFT,
    );

    // 开关本体
    let sw_w = p.s(40.0);
    let sw_h = p.s(22.0);
    switch(left_right - sw_w, mid - sw_h / 2, sw_w, sw_h, state.sw[SW_AI]);

    // 六个来源：排成两列三行（一列六行会顶出窗口）；
    // AI 关掉时这一块也要像手风琴一样收起来
    let ai_shade_open = state.ai_open > 0.01;
    let mut ai_shade_saved: i32 = 0;
    if ai_shade_open {
        let shade_top = p.s(AI_SOURCES_TOP - 4.0);
        let shade_full = p.s(AI_SOURCE_ROW_H * 3.0 + 8.0);
        let shade_bottom = shade_top + (shade_full as f32 * state.ai_open).round() as i32;
        let slide = (((1.0 - state.ai_open) * -8.0) * state.scale).round() as i32;
        ai_shade_saved = SaveDC(dc);
        if ai_shade_saved != 0 {
            IntersectClipRect(dc, 0, shade_top, client.right, shade_bottom);
            SetViewportOrgEx(dc, 0, -scroll + slide, std::ptr::null_mut());
        }
        if let Some(aa) = &p.aa {
            aa.clip_intersect(0, shade_top, client.right, shade_bottom);
            aa.translate(0, slide);
        }
    }
    if ai_shade_open {
        for (index, slot) in l.ai_sources.iter().enumerate() {
            let rect = *slot;
            let right = rect.right;
            let on = state.ai_sources[index];
            if state.ai_enabled && state.hover == Some(Hit::AiSource(index)) {
                p.round(
                    rect.left,
                    rect.top + p.s(1.0),
                    right,
                    rect.bottom - p.s(1.0),
                    p.s(7.0),
                    c.chip,
                    c.chip,
                );
            }
            p.text(
                AI_SOURCE_LABELS[index],
                state.fonts.value,
                mix(c.text3, c.text, state.sw[SW_AI]),
                rect.left + p.s(16.0),
                rect.top,
                right - p.s(30.0),
                rect.bottom,
                DT_LEFT,
            );

            let size = p.s(16.0);
            // 复选框紧跟在文字后面（原来甩在格子最右边，和标签断开了）
            let text_w = crate::shot::text_width(p.dc, AI_SOURCE_LABELS[index], state.fonts.value);
            let bx = (rect.left + p.s(16.0) + text_w + p.s(10.0))
                .min(right - size - p.s(6.0));
            let by = (rect.top + rect.bottom) / 2 - size / 2;
            let (fill, border) = if !state.ai_enabled {
                (c.surface, mix_white(c.border, 0.25))
            } else if on {
                (c.accent, c.accent)
            } else {
                (c.surface, mix_white(c.border, 0.05))
            };
            p.round(bx, by, bx + size, by + size, p.s(4.0), fill, border);
            if on && state.ai_enabled {
                p.line(
                    bx + p.s(4.0),
                    by + p.s(8.0),
                    bx + p.s(7.0),
                    by + p.s(11.0),
                    KNOB,
                    p.s(1.6),
                );
                p.line(
                    bx + p.s(7.0),
                    by + p.s(11.0),
                    bx + p.s(12.0),
                    by + p.s(5.0),
                    KNOB,
                    p.s(1.6),
                );
            }
        }
    }
    if ai_shade_saved != 0 {
        RestoreDC(dc, ai_shade_saved);
    }
    if ai_shade_open {
        if let Some(aa) = &p.aa {
            aa.translate(0, -(((1.0 - state.ai_open) * -8.0) * state.scale).round() as i32);
            aa.clip_rect(0, view_top + scroll, client.right, view_bottom + scroll);
        }
    }

    // ---------------------------------------------------------------- 截图 / 取字
    section("截图与取字", p.s(SHOT_TITLE_TOP), right_left + p.s(4.0), content_right);

    let shot_rows = [
        (
            l.shot_toggle,
            l.shot_hotkey,
            Hit::ShotToggle,
            Hit::ShotHotkey,
            "截图",
            "截图后标注、贴图、另存为",
            state.shot_enabled,
            state.shot_hotkey.as_str(),
            state.capture == 1,
            SW_SHOT,
        ),
        (
            l.ocr_toggle,
            l.ocr_hotkey,
            Hit::OcrToggle,
            Hit::OcrHotkey,
            "取字（OCR）",
            "只管菜单项和取字热键",
            state.ocr_enabled,
            state.ocr_hotkey.as_str(),
            state.capture == 2,
            SW_OCR,
        ),
    ];

    for (row, hotkey_rect, toggle_hit, hotkey_hit, title, subtitle, on, value, capturing, sw_index) in
        shot_rows
    {
        let mid = (row.top + row.bottom) / 2;
        let hovered = state.hover == Some(toggle_hit) || state.hover == Some(hotkey_hit);
        if hovered {
            p.round(
                row.left,
                row.top + p.s(1.0),
                row.right,
                row.bottom - p.s(1.0),
                p.s(8.0),
                c.chip,
                c.chip,
            );
        }

        p.text(
            title,
            state.fonts.label,
            if on { c.text } else { c.text2 },
            row.left + p.s(4.0),
            row.top + p.s(2.0),
            hotkey_rect.left - p.s(10.0),
            row.top + p.s(24.0),
            DT_LEFT,
        );
        p.text(
            subtitle,
            state.fonts.small,
            c.text3,
            row.left + p.s(4.0),
            mid,
            hotkey_rect.left - p.s(10.0),
            row.bottom,
            DT_LEFT,
        );

        // 快捷键胶囊：点一下进入录制，按 Esc 取消（描边款，平时是白底）
        let fill = if capturing {
            c.chip_hover
        } else if state.hover == Some(hotkey_hit) {
            c.chip
        } else {
            c.surface
        };
        let border = if capturing { c.accent } else { c.border };
        p.round(
            hotkey_rect.left,
            hotkey_rect.top,
            hotkey_rect.right,
            hotkey_rect.bottom,
            p.s(8.0),
            fill,
            border,
        );
        p.text(
            if capturing { "按下组合键…" } else { value },
            state.fonts.small,
            if capturing {
                c.text
            } else if on {
                c.text2
            } else {
                c.text3
            },
            hotkey_rect.left + p.s(5.0),
            hotkey_rect.top,
            hotkey_rect.right - p.s(5.0),
            hotkey_rect.bottom,
            DT_CENTER,
        );

        // 开关本体
        let sw_w = p.s(40.0);
        let sw_h = p.s(22.0);
        switch(
            row.right - sw_w,
            mid - sw_h / 2,
            sw_w,
            sw_h,
            state.sw[sw_index],
        );
    }

    // ---------------------------------------------------------------- 截区域录 GIF
    {
        let row = l.gif_toggle;
        let mid = (row.top + row.bottom) / 2;
        let hovered = matches!(
            state.hover,
            Some(Hit::GifToggle) | Some(Hit::GifHotkey)
        );
        if hovered {
            p.round(
                row.left,
                row.top + p.s(1.0),
                row.right,
                row.bottom - p.s(1.0),
                p.s(8.0),
                c.chip,
                c.chip,
            );
        }

        p.text(
            "截区域录 MP4",
            state.fonts.label,
            if state.gif_enabled { c.text } else { c.text2 },
            row.left + p.s(4.0),
            row.top + p.s(2.0),
            l.gif_hotkey.left - p.s(10.0),
            row.top + p.s(24.0),
            DT_LEFT,
        );
        p.text(
            "框一块区域录成视频",
            state.fonts.small,
            c.text3,
            row.left + p.s(4.0),
            mid,
            l.gif_hotkey.left - p.s(10.0),
            row.bottom,
            DT_LEFT,
        );

        // 帧率胶囊搬到了下一行（和画质、时长排一起），这里只保留热键 + 开关

        // 热键胶囊
        let hotkey = l.gif_hotkey;
        let capturing = state.capture == 3;
        let fill = if capturing {
            c.chip_hover
        } else if state.hover == Some(Hit::GifHotkey) {
            c.chip
        } else {
            c.surface
        };
        let border = if capturing { c.accent } else { c.border };
        p.round(
            hotkey.left,
            hotkey.top,
            hotkey.right,
            hotkey.bottom,
            p.s(8.0),
            fill,
            border,
        );
        p.text(
            if capturing {
                "按下组合键…"
            } else {
                state.gif_hotkey.as_str()
            },
            state.fonts.small,
            if capturing {
                c.text
            } else if state.gif_enabled {
                c.text2
            } else {
                c.text3
            },
            hotkey.left + p.s(5.0),
            hotkey.top,
            hotkey.right - p.s(5.0),
            hotkey.bottom,
            DT_CENTER,
        );

        // 开关本体
        let sw_w = p.s(40.0);
        let sw_h = p.s(22.0);
        switch(
            row.right - sw_w,
            mid - sw_h / 2,
            sw_w,
            sw_h,
            state.sw[SW_GIF],
        );

        // 「录制」行：画质 / 时长 / 帧率，三颗胶囊各自循环
        let rec_pills: [(RECT, Hit, String); 3] = [
            (l.gif_quality, Hit::GifQuality, format!("画质 {}", state.gif_quality)),
            (l.gif_seconds, Hit::GifSeconds, format!("{} 秒", state.gif_seconds)),
            (
                l.gif_fps,
                Hit::GifFps,
                if state.gif_fps == 0 {
                    "帧率 自动".to_string()
                } else {
                    format!("帧率 {}", state.gif_fps)
                },
            ),
        ];
        p.text(
            "录制",
            state.fonts.small,
            c.text3,
            row.left + p.s(4.0),
            rec_pills[0].0.top,
            rec_pills[0].0.left - p.s(6.0),
            rec_pills[0].0.bottom,
            DT_LEFT,
        );
        for (rect, hit, label) in rec_pills {
            let fill = if state.hover == Some(hit) {
                c.chip_hover
            } else {
                c.chip
            };
            p.round(rect.left, rect.top, rect.right, rect.bottom, p.s(8.0), fill, fill);
            p.text(
                &label,
                state.fonts.small,
                if state.gif_enabled { c.text2 } else { c.text3 },
                rect.left + p.s(4.0),
                rect.top,
                rect.right - p.s(4.0),
                rect.bottom,
                DT_CENTER,
            );
        }
    }

    // 键盘焦点框：内容区的控件画在滚动坐标系里（还在裁剪区内）
    if state.keyboard {
        if let Some(hit) = state.focus {
            if !matches!(hit, Hit::Done | Hit::AutoStart) {
                if let Some(rect) = focus_rect(state, client, hit) {
                    draw_focus(&p, rect);
                }
            }
        }
    }

    // ---------------------------------------------------------------- 翻译
    {
        section(
            "翻译",
            p.s(TR_TITLE_TOP),
            right_left + p.s(4.0),
            l.tr_target.left - p.s(12.0),
        );
        // 目标语言：一颗小胶囊，点一下在 自动 / 中文 / English / 日本語 之间轮
        {
            let target = l.tr_target;
            let hovered = state.hover == Some(Hit::TrTarget);
            p.round(
                target.left,
                target.top,
                target.right,
                target.bottom,
                p.s(8.0),
                if hovered { c.chip } else { c.surface },
                if hovered { c.chip } else { c.border },
            );
            let label = format!("目标 · {}", TARGETS[state.tr_target.min(TARGETS.len() - 1)].0);
            p.text(
                &label,
                state.fonts.small,
                if hovered { c.text } else { c.text2 },
                target.left + p.s(8.0),
                target.top,
                target.right - p.s(8.0),
                target.bottom,
                DT_CENTER,
            );
        }

        // 总开关：关掉的时候下面四条整个收起来（手风琴）
        let toggle = l.tr_toggle;
        let toggle_mid = (toggle.top + toggle.bottom) / 2;
        let sw_h = toggle.bottom - toggle.top;
        if state.hover == Some(Hit::TrToggle) {
            p.round(
                toggle.left - p.s(6.0),
                toggle.top - p.s(4.0),
                toggle.right + p.s(6.0),
                toggle.bottom + p.s(4.0),
                p.s(7.0),
                c.chip,
                c.chip,
            );
        }
        switch(
            toggle.left,
            toggle.top,
            toggle.right - toggle.left,
            sw_h,
            state.sw[SW_TRANSLATE],
        );
        let _ = toggle_mid;
        {
            // 收起来的提示：只在整个收完之后露出来。
            // 它和「服务商」那一行占的是同一条横带，提前淡入会和正在收的字段叠在一起。
            let hint = ((0.03 - state.tr_open) / 0.03).clamp(0.0, 1.0);
            if hint > 0.02 {
                p.text(
                    "翻译关着：勾上右上角的开关就会出现服务商和 Key",
                    state.fonts.small,
                    mix(c.surface, c.text3, hint),
                    right_left + p.s(4.0),
                    p.s(TR_TITLE_TOP + 22.0),
                    content_right,
                    p.s(TR_TITLE_TOP + 40.0),
                    DT_LEFT,
                );
            }
        }

        // 表单式（方向 C 的输入框）：标签在控件上方，控件铺满整列；
        // 平时是浅灰填充块，聚焦时反白 + 蓝边 + 一圈很淡的外发光。
        // 标签跟控件左缘对齐（标签是「字段的标签」，不是「整列的标签」）
        let form_label = |text: &str, rect: &RECT| {
            p.text(
                text,
                state.fonts.small,
                c.text3,
                rect.left + p.s(2.0),
                rect.top - p.s(14.0),
                rect.right,
                rect.top - p.s(2.0),
                DT_LEFT,
            );
        };
        let glow = mix_white(c.accent, 0.86);
        let field_box = |rect: RECT, editing: bool| {
            if editing {
                p.round(
                    rect.left - p.s(3.0),
                    rect.top - p.s(3.0),
                    rect.right + p.s(3.0),
                    rect.bottom + p.s(3.0),
                    p.s(11.0),
                    glow,
                    glow,
                );
            }
            let fill = if editing { c.surface } else { c.chip };
            p.round(
                rect.left,
                rect.top,
                rect.right,
                rect.bottom,
                p.s(8.0),
                fill,
                fill,
            );
            if editing {
                p.ring(
                    rect.left,
                    rect.top,
                    rect.right,
                    rect.bottom,
                    p.s(8.0),
                    c.accent,
                    p.s(1.5).max(1),
                );
            }
        };

        // 手风琴：展开度就是一块「百叶窗」，从标签上方一路拉到 Base URL 下面；
        // 里面的内容同时从上面滑下来（拉开时往下落 10px，收起时往上抽走），有「抖开」的感觉
        let shade_open = state.tr_open > 0.01;
        let mut shade_saved: i32 = 0;
        if shade_open {
            let shade_top = p.s(TR_ROW1_TOP - 14.0);
            let shade_full = p.s(TR_ROW4_TOP + TR_BOX_H + 40.0) - shade_top;
            let shade_bottom = shade_top + (shade_full as f32 * state.tr_open).round() as i32;
            let slide = (((1.0 - state.tr_open) * -10.0) * state.scale).round() as i32;
            shade_saved = SaveDC(dc);
            if shade_saved != 0 {
                IntersectClipRect(dc, 0, shade_top, client.right, shade_bottom);
                // 裁剪区已经定在设备坐标上，再挪原点只动内容
                SetViewportOrgEx(dc, 0, -scroll + slide, std::ptr::null_mut());
            }
            if let Some(aa) = &p.aa {
                aa.clip_intersect(0, shade_top, client.right, shade_bottom);
                aa.translate(0, slide);
            }
            // 服务商：三颗等宽按钮，选中的那颗是实心强调色
            form_label("服务商", &l.tr_chatgpt);
            for (rect, name, index) in [
                (l.tr_chatgpt, "ChatGPT", 0usize),
                (l.tr_deepseek, "DeepSeek", 1usize),
            ] {
                let active = state.tr_provider == index;
                let (fill, ink) = if active {
                    (c.accent, c.bg)
                } else {
                    (c.chip, c.text2)
                };
                p.round(
                    rect.left,
                    rect.top,
                    rect.right,
                    rect.bottom,
                    p.s(8.0),
                    fill,
                    fill,
                );
                p.text(
                    name,
                    state.fonts.label,
                    ink,
                    rect.left,
                    rect.top,
                    rect.right,
                    rect.bottom,
                    DT_CENTER,
                );
            }

            // 三个输入框
            let fields: [(RECT, TrField, &str, &str); 3] = [
                (l.tr_model, TrField::Model, "模型", "留空用默认"),
                (l.tr_key, TrField::Key, "API Key", "sk-…"),
                (l.tr_base, TrField::Base, "Base URL", "留空用官方地址"),
            ];
            for (rect, field, title, placeholder) in fields {
                form_label(title, &rect);
                let editing = state.tr_edit == Some(field);
                field_box(rect, editing);
                let value = match field {
                    TrField::Key => state.tr_key.as_str(),
                    TrField::Model => state.tr_model.as_str(),
                    TrField::Base => state.tr_base.as_str(),
                };
                let masked = field == TrField::Key && !value.is_empty() && !editing && !state.tr_show_key;
                let shown = if masked {
                    // 没在编辑、也没点「显示」时把 Key 打码，肩窥也不怕
                    let tail: String = value
                        .chars()
                        .rev()
                        .take(4)
                        .collect::<Vec<_>>()
                        .into_iter()
                        .rev()
                        .collect();
                    format!("••••••{tail}")
                } else {
                    value.to_string()
                };
                let (text, color) = if !shown.is_empty() {
                    (shown, c.text)
                } else if editing {
                    // 空着又正在编辑：不画占位符，否则光标会压在第一个字上
                    (String::new(), c.text3)
                } else {
                    (placeholder.to_string(), c.text3)
                };
                // 拉模型失败时，把原因直接写在模型那一格里（不另占一行）
                let (text, color) = if field == TrField::Model {
                    match &state.models_error {
                        Some(error) => (error.clone(), c.accent),
                        None => (text, color),
                    }
                } else {
                    (text, color)
                };
                // API Key 右边留「显示 / 隐藏」，模型那一格留「获取」
                let suffix_w = match field {
                    TrField::Key => rect.right - l.tr_reveal.left + p.s(4.0),
                    TrField::Model => rect.right - l.tr_fetch.left + p.s(4.0),
                    TrField::Base => p.s(10.0),
                };
                let text_left = rect.left + p.s(10.0);
                // 选中的那段先铺一层淡蓝底
                if editing {
                    if let Some((start, end)) = state.tr_sel {
                        if end > start {
                            let prefix: String = text.chars().take(start).collect();
                            let mid: String = text.chars().skip(start).take(end - start).collect();
                            let x0 = text_left + crate::shot::text_width(p.dc, &prefix, state.fonts.label);
                            let x1 = x0 + crate::shot::text_width(p.dc, &mid, state.fonts.label);
                            p.fill(
                                x0,
                                rect.top + p.s(4.0),
                                x1,
                                rect.bottom - p.s(4.0),
                                mix_white(c.accent, 0.78),
                            );
                        }
                    }
                }
                p.text(
                    &text,
                    state.fonts.label,
                    color,
                    text_left,
                    rect.top,
                    rect.right - suffix_w,
                    rect.bottom,
                    DT_LEFT,
                );
                if field == TrField::Model {
                    let fetch = l.tr_fetch;
                    p.text(
                        if state.models_busy { "获取中…" } else { "获取" },
                        state.fonts.small,
                        if state.models_busy { c.text3 } else { c.accent },
                        fetch.left - p.s(4.0),
                        fetch.top,
                        fetch.right,
                        fetch.bottom,
                        DT_RIGHT,
                    );
                }
                if field == TrField::Key {
                    let reveal = l.tr_reveal;
                    p.text(
                        if state.tr_show_key { "隐藏" } else { "显示" },
                        state.fonts.small,
                        c.accent,
                        reveal.left,
                        reveal.top,
                        reveal.right,
                        reveal.bottom,
                        DT_RIGHT,
                    );
                    // 说明文案：存在本机，不上传
                    p.text(
                        "存在本机设置文件里，不上传",
                        state.fonts.small,
                        c.text3,
                        rect.left + p.s(2.0),
                        p.s(TR_HINT_TOP),
                        content_right,
                        p.s(TR_HINT_TOP) + p.s(14.0),
                        DT_LEFT,
                    );
                }
                // 光标：按字符宽度粗略定位（等宽字体不需要，这里用平均宽度）
                if editing {
                    let prefix: String = value.chars().take(state.tr_caret).collect();
                    let caret_x =
                        text_left + crate::shot::text_width(p.dc, &prefix, state.fonts.label);
                    let caret_w = p.s(2.0).max(1);
                    p.fill(
                        caret_x,
                        rect.top + p.s(6.0),
                        caret_x + caret_w,
                        rect.bottom - p.s(6.0),
                        c.accent,
                    );
                }
            }
        }
        if shade_saved != 0 {
            RestoreDC(dc, shade_saved);
        }
        // 测连接：一颗胶囊 + 结果文字（通了是强调色，不通是红字）
        {
            let test = l.tr_test;
            let label = if state.test_busy { "测试中…" } else { "测试连接" };
            let tint = if state.test_busy { c.text3 } else { c.accent };
            p.round(
                test.left,
                test.top,
                test.right,
                test.bottom,
                p.s(8.0),
                c.chip,
                c.chip,
            );
            p.text(
                label,
                state.fonts.small,
                tint,
                test.left + p.s(4.0),
                test.top,
                test.right - p.s(4.0),
                test.bottom,
                DT_CENTER,
            );
            if let Some((ok, message)) = &state.test_result {
                p.text(
                    message,
                    state.fonts.small,
                    if *ok { c.accent } else { 0x003C3CC8 },
                    test.right + p.s(10.0),
                    test.top,
                    content_right,
                    test.bottom,
                    DT_LEFT,
                );
            }
        }
        if shade_open {
            if let Some(aa) = &p.aa {
                // 先把平移还回去，再恢复成滚动那一刀（视口范围）
                aa.translate(0, -(((1.0 - state.tr_open) * -10.0) * state.scale).round() as i32);
                aa.clip_rect(0, view_top + scroll, client.right, view_bottom + scroll);
            }
        }
    }

    // ---------------------------------------------------------------- 底部「附加功能」
    //
    // 这一排是「点了就生效」的胶囊：亮着 = 开着。以后加功能就往 FEATURES 里加一项，
    // 布局按数组长度自动排，不用再手动挪坐标。
    {
        p.text(
            "附加功能",
            state.fonts.small,
            c.text3,
            pad,
            p.s(FEATURE_TITLE_TOP),
            content_right,
            p.s(FEATURE_TITLE_TOP + 16.0),
            DT_LEFT,
        );
        for (index, rect) in l.feature_chips.iter().enumerate() {
            let on = match index {
                0 => state.scroll_auto,
                1 => state.clipboard_enabled,
                2 => state.presenter_zoom,
                3 => state.record_auto_zoom,
                _ => false,
            };
            let hovered = state.hover == Some(Hit::Feature(index));
            let (fill, border, ink) = if on {
                (c.accent, c.accent, 0x00FF_FFFFu32)
            } else if hovered {
                (c.chip, c.accent, c.text)
            } else {
                (c.chip, c.border, c.text2)
            };
            p.round(
                rect.left,
                rect.top,
                rect.right,
                rect.bottom,
                p.s(15.0),
                fill,
                border,
            );
            p.text(
                FEATURES[index],
                state.fonts.small,
                ink,
                rect.left,
                rect.top,
                rect.right,
                rect.bottom,
                DT_CENTER_ALIGN,
            );
        }
        // 「双击 Ctrl 放大」的倍率：点一下 1.5× → 2× → 2.2× → 3× → 4× → 5×
        {
            let rect = l.zoom_pill;
            let hovered = state.hover == Some(Hit::PresenterZoomLevel);
            let (fill, border, ink) = if hovered {
                (c.chip, c.accent, c.text)
            } else {
                (c.chip, c.border, c.text2)
            };
            p.round(
                rect.left,
                rect.top,
                rect.right,
                rect.bottom,
                p.s(15.0),
                fill,
                border,
            );
            p.text(
                &format!("{:.1}×", state.presenter_zoom_level as f32 / 100.0),
                state.fonts.small,
                ink,
                rect.left,
                rect.top,
                rect.right,
                rect.bottom,
                DT_CENTER_ALIGN,
            );
        }
        // 胶囊是「点亮即启用」，但看图器的入口在资源管理器右键菜单里：
        // 不写这一行，用户根本不知道该去哪找（Windows 11 还藏在「显示更多选项」里）
        p.text(
            "点亮即启用 · 右边「2.2×」是双击放大的倍率，点一下换一档 · 看图器是页脚的开关",
            state.fonts.small,
            c.text3,
            pad,
            p.s(FEATURE_TITLE_TOP + 58.0),
            content_right,
            p.s(FEATURE_TITLE_TOP + 76.0),
            DT_LEFT,
        );
    }

    // 内容区结束：恢复裁剪和原点，页脚固定在底部
    if saved != 0 {
        RestoreDC(dc, saved);
    }
    // 页脚画在正常坐标系里，GDI+ 的位移和裁剪要一起复位
    if let Some(aa) = &p.aa {
        aa.reset();
    }

    // 页脚控件的焦点框画在正常坐标系里
    if state.keyboard {
        if let Some(hit @ (Hit::Done | Hit::AutoStart)) = state.focus {
            if let Some(rect) = focus_rect(state, client, hit) {
                draw_focus(&p, rect);
            }
        }
    }

    // 滚动条（只有在内容放不下时才出现）
    if max > 0 {
        let bar = scroll_bar(state, client);
        let track_w = bar.track_w;
        p.round(
            bar.x,
            bar.track_top,
            bar.x + track_w,
            bar.track_bottom,
            track_w,
            mix_white(c.border, 0.35),
            mix_white(c.border, 0.35),
        );

        // 拖动中把滑块画深一点，和悬停的其他控件一个反馈
        let active = if state.scroll_drag || state.hover == Some(Hit::Scrollbar) {
            c.text2
        } else {
            c.text3
        };
        let thumb_top = bar.thumb_top(scroll, max);
        p.round(
            bar.x,
            thumb_top,
            bar.x + track_w,
            thumb_top + bar.thumb_h,
            track_w,
            active,
            active,
        );
    }

    // 底部分割线
    let foot_top = client.bottom - p.s(64.0);    p.fill(0, foot_top, client.right, foot_top + 1, c.border);

    let done_hover = state.hover == Some(Hit::Done);
    let done_fill = if done_hover {
        c.accent_pressed
    } else {
        c.accent
    };
    p.round(
        l.done.left,
        l.done.top,
        l.done.right,
        l.done.bottom,
        p.s(9.0),
        done_fill,
        done_fill,
    );
    p.text(
        "完成",
        state.fonts.value,
        0x00FF_FFFF,
        l.done.left,
        l.done.top,
        l.done.right,
        l.done.bottom,
        DT_CENTER_ALIGN,
    );

    // 页脚左边：开机自启（放在这里就不用让内容区再长一行、也不会多出滚动条）
    {
        // 检查更新（页脚右侧，紧挨「完成」）
        let area = l.update;
        let hovered = state.hover == Some(Hit::Update);
        let (fill, border) = if hovered {
            (c.chip_hover, c.chip_hover)
        } else {
            (c.chip, mix_white(c.border, 0.05))
        };
        p.round(
            area.left,
            area.top + p.s(4.0),
            area.right,
            area.bottom - p.s(4.0),
            p.s(8.0),
            fill,
            border,
        );
        p.text(
            "检查更新",
            state.fonts.value,
            if hovered { c.text } else { c.text2 },
            area.left,
            area.top,
            area.right,
            area.bottom,
            DT_CENTER_ALIGN,
        );

        // 当前版本号，放在页脚最左边
        let auto = l.auto_start;
        p.text(
            &format!("v{}", env!("CARGO_PKG_VERSION")),
            state.fonts.small,
            c.text3,
            auto.left,
            auto.top,
            auto.left + p.s(66.0),
            auto.bottom,
            DT_LEFT,
        );

        let hovered = state.hover == Some(Hit::AutoStart);
        let sw_w = p.s(38.0);
        let sw_h = p.s(22.0);
        let area = l.auto_start;
        let sx = area.right - sw_w;
        let mid = (area.top + area.bottom) / 2;
        let sy = mid - sw_h / 2;

        p.text(
            "开机自启",
            state.fonts.value,
            if hovered { c.text } else { c.text2 },
            area.left + p.s(66.0),
            area.top,
            sx - p.s(10.0),
            area.bottom,
            DT_LEFT,
        );

        switch(sx, sy, sw_w, sw_h, state.sw[SW_AUTOSTART]);
        let _ = mid;

        // 活动统计（页脚第二个开关）
        let area = l.stats_toggle;
        let hovered = state.hover == Some(Hit::StatsToggle);
        let sx = area.right - sw_w;
        let mid = (area.top + area.bottom) / 2;
        let sy = mid - sw_h / 2;
        p.text(
            "活动统计",
            state.fonts.value,
            if hovered { c.text } else { c.text2 },
            area.left,
            area.top,
            sx - p.s(10.0),
            area.bottom,
            DT_LEFT,
        );
        switch(sx, sy, sw_w, sw_h, state.sw[SW_STATS]);

        // 进程明细（页脚第三个开关，原来在托盘菜单里）
        let area = l.netproc_toggle;
        let hovered = state.hover == Some(Hit::NetprocToggle);
        let sx = area.right - sw_w;
        let mid = (area.top + area.bottom) / 2;
        let sy = mid - sw_h / 2;
        p.text(
            "进程明细",
            state.fonts.value,
            if hovered { c.text } else { c.text2 },
            area.left,
            area.top,
            sx - p.s(10.0),
            area.bottom,
            DT_LEFT,
        );
        switch(sx, sy, sw_w, sw_h, state.sw[SW_NETPROC]);

        // 图片查看器（页脚第四个开关：右键菜单挂/摘 netspeed-view.exe）
        let area = l.viewer_toggle;
        let hovered = state.hover == Some(Hit::ViewerToggle);
        let sx = area.right - sw_w;
        let mid = (area.top + area.bottom) / 2;
        let sy = mid - sw_h / 2;
        p.text(
            "看图器",
            state.fonts.value,
            if hovered { c.text } else { c.text2 },
            area.left,
            area.top,
            sx - p.s(10.0),
            area.bottom,
            DT_LEFT,
        );
        switch(sx, sy, sw_w, sw_h, state.sw[SW_VIEWER]);
    }

    // 提交（缓冲是常驻的，由 state.back 管，这里不能删）
    BitBlt(hdc, 0, 0, client.right, client.bottom, dc, 0, 0, SRCCOPY);

    if let Some(start) = frame_start {
        PAINTS.with(|cell| {
            let n = cell.get();
            cell.set(n.saturating_add(1));
            if n < 4 {
                crate::debug_log(&format!("settings paint#{n} {}us", start.elapsed().as_micros()));
            }
        });
    }
}

const DT_CENTER_ALIGN: u32 = 0x0001;

// ---------------------------------------------------------------- 下拉弹窗

struct Popup {
    parent: HWND,
    row: usize,
    /// true = 模型选择框（选完写进「模型」那一格）
    models: bool,
    items: Vec<String>,
    selected: usize,
    hover: Option<usize>,
    /// 顶部第一条的下标（模型列表太长时要能滚）
    scroll: usize,
    scale: f32,
}

fn popup_state(hwnd: HWND) -> *mut Popup {
    unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Popup }
}

const POPUP_PAD: f32 = 6.0;
const POPUP_ITEM: f32 = 36.0;
/// 下拉最多显示几条（模型列表可能几十条，多的靠滚轮）
const POPUP_MAX_ITEMS: usize = 9;

unsafe fn popup_paint(hwnd: HWND) {
    let c = crate::theme::ui();
    let state = popup_state(hwnd);
    if state.is_null() {
        return;
    }
    let state = &mut *state;

    let mut client = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    GetClientRect(hwnd, &mut client);
    if client.right <= 0 || client.bottom <= 0 {
        return;
    }

    let (dc, dib, _bits) = make_dib(client.right, client.bottom);
    if dc.is_null() || dib.is_null() {
        return;
    }
    let p = Painter {
        dc,
        scale: state.scale,
        aa: crate::aa::Canvas::new(dc),
    };

    p.fill(0, 0, client.right, client.bottom, c.surface);
    p.round(
        0,
        0,
        client.right,
        client.bottom,
        p.s(10.0),
        c.surface,
        c.border,
    );

    let item_h = p.s(POPUP_ITEM);
    let pad = p.s(POPUP_PAD);
    let f = font(10.5, 400, state.scale);
    let f_selected = font(10.5, 600, state.scale);

    let visible = ((client.bottom - pad * 2) / item_h).max(1) as usize;
    let start = state.scroll.min(state.items.len().saturating_sub(visible));
    for (slot, (index, item)) in state.items.iter().enumerate().skip(start).take(visible).enumerate() {
        let _ = slot;
        let top = pad + item_h * (index - start) as i32;
        let bottom = top + item_h;
        let hovered = state.hover == Some(index);
        let selected = index == state.selected;

        if hovered {
            p.round(
                pad,
                top,
                client.right - pad,
                bottom,
                p.s(7.0),
                c.chip,
                c.chip,
            );
        }

        p.text(
            item,
            if selected { f_selected } else { f },
            if selected { c.text } else { c.text },
            pad + p.s(10.0),
            top,
            client.right - p.s(34.0),
            bottom,
            DT_LEFT,
        );

        if selected {
            let ax = client.right - p.s(24.0);
            let ay = (top + bottom) / 2;
            p.line(ax, ay, ax + p.s(4.0), ay + p.s(4.0), c.accent, p.s(1.8));
            p.line(
                ax + p.s(4.0),
                ay + p.s(4.0),
                ax + p.s(11.0),
                ay - p.s(5.0),
                c.accent,
                p.s(1.8),
            );
        }
    }

    let mut ps: PAINTSTRUCT = std::mem::zeroed();
    let hdc = BeginPaint(hwnd, &mut ps);
    BitBlt(hdc, 0, 0, client.right, client.bottom, dc, 0, 0, SRCCOPY);
    EndPaint(hwnd, &mut ps);

    DeleteObject(f as *mut _);
    DeleteObject(f_selected as *mut _);
    DeleteObject(dib as *mut _);
    DeleteDC(dc);
}

unsafe extern "system" fn popup_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_PAINT => {
            popup_paint(hwnd);
            0
        }
        WM_MOUSEMOVE => {
            let state = popup_state(hwnd);
            if state.is_null() {
                return 0;
            }
            let state = &mut *state;
            let pad = s(POPUP_PAD, state.scale);
            let item_h = s(POPUP_ITEM, state.scale);
            let y = ((lparam as i32) >> 16) & 0xFFFF;
            let index = if y < pad {
                None
            } else {
                Some(state.scroll + ((y - pad) / item_h) as usize)
            };
            let index = index.filter(|index| *index < state.items.len());
            if state.hover != index {
                state.hover = index;
                InvalidateRect(hwnd, std::ptr::null(), 0);
            }
            0
        }
        WM_MOUSEWHEEL => {
            let state = popup_state(hwnd);
            if state.is_null() {
                return 0;
            }
            let state = &mut *state;
            if state.items.len() > POPUP_MAX_ITEMS {
                let delta = ((wparam >> 16) & 0xFFFF) as i16 as i32;
                if delta < 0 {
                    let max = state.items.len() - POPUP_MAX_ITEMS;
                    state.scroll = (state.scroll + 1).min(max);
                } else {
                    state.scroll = state.scroll.saturating_sub(1);
                }
                InvalidateRect(hwnd, std::ptr::null(), 0);
            }
            0
        }
        WM_LBUTTONUP => {
            let state = popup_state(hwnd);
            if !state.is_null() {
                let state = &*state;
                if let Some(index) = state.hover {
                    let tag = if state.models { 0x100 } else { 0 };
                    PostMessageW(
                        state.parent,
                        WM_APP_PICK,
                        state.row | tag,
                        index as isize,
                    );
                }
            }
            DestroyWindow(hwnd);
            0
        }
        // 下拉窗口不管输入框编辑：它的 USERDATA 是 Popup，按 State 解会读坏内存
        WM_CHAR => 0,
        WM_KEYDOWN => {
            match wparam as u32 {
                0x1B => {
                    DestroyWindow(hwnd);
                }
                0x0D => {
                    let state = popup_state(hwnd);
                    if !state.is_null() {
                        let state = &*state;
                        PostMessageW(
                            state.parent,
                            WM_APP_PICK,
                            state.row,
                            state.selected as isize,
                        );
                    }
                    DestroyWindow(hwnd);
                }
                0x28 | 0x26 => {
                    let state = popup_state(hwnd);
                    if !state.is_null() {
                        let state = &mut *state;
                        let count = state.items.len();
                        if count > 0 {
                            let next = if (wparam as u32) == 0x28 {
                                (state.selected + 1) % count
                            } else {
                                (state.selected + count - 1) % count
                            };
                            state.selected = next;
                            state.hover = Some(next);
                            InvalidateRect(hwnd, std::ptr::null(), 0);
                        }
                    }
                }
                _ => {}
            }
            0
        }
        WM_ACTIVATE => {
            if (wparam as u32 & 0xFFFF) == 0 {
                DestroyWindow(hwnd);
            }
            0
        }
        WM_CLOSE => {
            let state = state_of(hwnd);
            if !state.is_null() && (*state).tr_edit.is_some() {
                commit_translate(&*state);
                (*state).tr_edit = None;
            }
            DestroyWindow(hwnd);
            0
        }
        WM_ERASEBKGND => 1,
        WM_DESTROY => {
            let state = popup_state(hwnd);
            if !state.is_null() {
                let state = Box::from_raw(state);
                let parent = state.parent;
                drop(state);
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                if !parent.is_null() {
                    let settings = state_of(parent);
                    if !settings.is_null() {
                        (*settings).popup = std::ptr::null_mut();
                        (*settings).popup_row = 0;
                        InvalidateRect(parent, std::ptr::null(), 0);
                    }
                }
            }
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe fn open_popup(settings: HWND, row: usize, models_mode: bool) {
    let state = state_of(settings);
    if state.is_null() {
        return;
    }
    let state = &mut *state;
    if !state.popup.is_null() {
        DestroyWindow(state.popup);
        state.popup = std::ptr::null_mut();
    }

    let mut client = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    GetClientRect(settings, &mut client);
    let l = layout(state, client);
    let mut anchor = if models_mode {
        l.tr_model
    } else {
        l.selects[row - 1]
    };
    // 下拉挂在控件下方：控件坐标是「未滚动」的，这里换成窗口坐标
    anchor.top -= state.scroll;
    anchor.bottom -= state.scroll;

    let items: Vec<String> = if models_mode {
        state.models.iter().map(|(id, _)| id.clone()).collect()
    } else {
        match row {
        1 => FONT_OPTIONS.iter().map(|(label, _)| label.to_string()).collect(),
        2 => GAUGE_OPTIONS.iter().map(|(label, _)| label.to_string()).collect(),
        3 => {
            let mut list = vec!["自动（全部合计）".to_string()];
            list.extend(state.interfaces.iter().cloned());
            list
        }
        _ => REFRESH_OPTIONS.iter().map(|(label, _)| label.to_string()).collect(),
        }
    };
    let selected = if models_mode {
        let current = state.tr_model.trim().to_string();
        state
            .models
            .iter()
            .position(|(id, _)| *id == current)
            // 还没选过就一个都不打勾（否则会误标第一项）
            .unwrap_or(usize::MAX)
    } else {
        match row {
            1 => state.font,
            2 => state.gauge,
            3 => state.interface,
            _ => state.refresh,
        }
    };

    let scale = state.scale;
    let width = anchor.right - anchor.left;
    let visible = items.len().min(POPUP_MAX_ITEMS);
    let height = (s(POPUP_PAD * 2.0, scale) + s(POPUP_ITEM, scale) * visible as i32).max(1);

    let mut point = POINT {
        x: anchor.left,
        y: anchor.bottom + s(6.0, scale),
    };
    ClientToScreen(settings, &mut point);

    let mut work = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    SystemParametersInfoW(SPI_GETWORKAREA, 0, &mut work as *mut _ as *mut _, 0);
    let mut top = point.y;
    if top + height > work.bottom {
        // 下面放不下就翻到上方
        let mut above = POINT {
            x: anchor.left,
            y: anchor.top - s(6.0, scale),
        };
        ClientToScreen(settings, &mut above);
        top = (above.y - height).max(work.top);
    }

    let instance = GetModuleHandleW(std::ptr::null());
    let class = wide(POPUP_CLASS);
    let wc = WNDCLASSW {
        style: CS_DROPSHADOW,
        lpfnWndProc: Some(popup_proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: instance,
        hIcon: std::ptr::null_mut(),
        hCursor: LoadCursorW(std::ptr::null_mut(), IDC_ARROW),
        hbrBackground: std::ptr::null_mut(),
        lpszMenuName: std::ptr::null(),
        lpszClassName: class.as_ptr(),
    };
    RegisterClassW(&wc);

    state.popup_row = row;

    let popup_state = Box::into_raw(Box::new(Popup {
        parent: settings,
        row,
        models: models_mode,
        items,
        selected,
        hover: None,
        scroll: 0,
        scale,
    }));

    let popup = CreateWindowExW(
        WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
        class.as_ptr(),
        wide("").as_ptr(),
        WS_POPUP | WS_VISIBLE,
        point.x,
        top,
        width,
        height,
        settings,
        std::ptr::null_mut(),
        instance,
        std::ptr::null(),
    );

    if popup.is_null() {
        let _ = Box::from_raw(popup_state);
        return;
    }

    SetWindowLongPtrW(popup, GWLP_USERDATA, popup_state as isize);
    round_corners(popup);
    ShowWindow(popup, SW_SHOW);
    SetForegroundWindow(popup);
    SetFocus(popup);
    InvalidateRect(popup, std::ptr::null(), 0);
    state.popup = popup;
    InvalidateRect(settings, std::ptr::null(), 0);
}

// ---------------------------------------------------------------- 主窗口

pub fn open(parent: HWND, settings: &Settings) {
    open_at(parent, settings, 0)
}

/// `tab`：0 = 显示设置，1 = 活动统计
pub fn open_at(parent: HWND, settings: &Settings, tab: usize) {
    unsafe {
        // NST_TIMING=1 时把打开设置窗各阶段的耗时写进日志（排查「打开慢」用）
        let trace = timing();
        let t0 = std::time::Instant::now();
        let mark = |label: &str| {
            if trace {
                crate::debug_log(&format!(
                    "settings open[{label}] {}us",
                    t0.elapsed().as_micros()
                ));
            }
        };

        // 已经开着就提到前面（同一时间只允许一个）
        let mut found: HWND = std::ptr::null_mut();
        EnumThreadWindows(
            GetCurrentThreadId(),
            Some(enum_settings),
            &mut found as *mut HWND as isize,
        );
        if !found.is_null() {
            SetForegroundWindow(found);
            return;
        }

        let instance = GetModuleHandleW(std::ptr::null());
        let class_name = wide(CLASS_NAME);

        let wc = WNDCLASSW {
            style: CS_DROPSHADOW | CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(dialog_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: instance,
            hIcon: crate::tray::shared_icon(),
            hCursor: LoadCursorW(std::ptr::null_mut(), IDC_ARROW),
            hbrBackground: std::ptr::null_mut(),
            lpszMenuName: std::ptr::null(),
            lpszClassName: class_name.as_ptr(),
        };
        RegisterClassW(&wc);

        // 窗口开在鼠标那块屏上：缩放按那块屏算（多屏缩放不同也对）
        let scale = crate::cursor_scale();
        // 两列：左列「显示 + AI 统计」，右列「截图与取字 + 翻译」
        let width_px = s(WINDOW_W, scale);
        let mut height_px = s(WINDOW_H, scale);

        let screen = crate::work_area();

        // 小屏 / 高缩放（比如 1366×768 @125%）下 710px 会顶出工作区，
        // 压到工作区里，内容靠滚轮看
        let available = ((screen.bottom - screen.top) - s(48.0, scale)).max(s(360.0, scale));
        if height_px > available {
            height_px = available;
        }

        let left = screen.left + ((screen.right - screen.left) - width_px).max(0) / 2;
        let top = (screen.top + ((screen.bottom - screen.top) - height_px) / 3).max(screen.top);

        let interfaces: Vec<String> = netspeed_core::net::adapters()
            .into_iter()
            .map(|adapter| adapter.alias)
            .collect();
        mark("adapters");

        let gauge = GAUGE_OPTIONS
            .iter()
            .position(|(_, value)| value.eq_ignore_ascii_case(&settings.gauge_source))
            .unwrap_or(0);
        let interface = if settings.network_interface.trim().is_empty()
            || settings.network_interface.eq_ignore_ascii_case("auto")
        {
            0
        } else {
            interfaces
                .iter()
                .position(|alias| alias.eq_ignore_ascii_case(&settings.network_interface))
                .map(|index| index + 1)
                .unwrap_or(0)
        };
        let refresh = REFRESH_OPTIONS
            .iter()
            .position(|(_, ms)| *ms == settings.refresh_ms)
            .unwrap_or(0);
        let font = FONT_OPTIONS
            .iter()
            .position(|(_, percent)| *percent == settings.font_scale)
            .unwrap_or(1);

        let state = Box::into_raw(Box::new(State {
            parent,
            interfaces,
            width: settings.panel_width.clamp(72, 360),
            gauge,
            interface,
            refresh,
            font,
            ai_enabled: settings.ai_enabled,
            ai_sources: [
                settings.ai_opencode,
                settings.ai_dsh,
                settings.ai_workbuddy,
                settings.ai_workbuddy_ai,
                settings.ai_claude,
                settings.ai_codex,
            ],
            auto_start: settings.auto_start,
            stats_enabled: settings.stats_enabled,
            netproc_enabled: settings.netproc_enabled,
            shot_enabled: settings.shot_enabled,
            scroll_auto: settings.scroll_auto,
            clipboard_enabled: settings.clipboard_enabled,
            presenter_zoom: settings.presenter_zoom,
            presenter_zoom_level: settings.presenter_zoom_level,
            viewer_enabled: settings.viewer_enabled,
            record_auto_zoom: settings.record_auto_zoom,
            ocr_enabled: settings.ocr_enabled,
            gif_enabled: settings.gif_enabled,
            gif_fps: settings.gif_fps,
            gif_quality: settings.gif_quality,
            gif_seconds: settings.gif_seconds,
            shot_hotkey: settings.shot_hotkey.clone(),
            ocr_hotkey: settings.ocr_hotkey.clone(),
            gif_hotkey: settings.gif_hotkey.clone(),
            translate_enabled: settings.translate_enabled,
            tr_provider: if settings.translate_provider.eq_ignore_ascii_case("deepseek") {
                1
            } else {
                0
            },
            tr_key: settings.translate_key.clone(),
            tr_model: settings.translate_model.clone(),
            tr_base: settings.translate_base.clone(),
            tr_edit: None,
            tr_show_key: false,
            models: Vec::new(),
            models_busy: false,
            models_error: None,
            tr_profiles: [
                settings.translate_profiles[0].clone(),
                settings.translate_profiles[1].clone(),
            ],
            tr_sel: None,
            tr_target: TARGETS
                .iter()
                .position(|(_, key)| *key == settings.translate_target.trim().to_lowercase())
                .unwrap_or(0),
            models_for: 0,
            models_cache: [Vec::new(), Vec::new()],
            test_for: 0,
            test_busy: false,
            test_result: None,
            tr_caret: 0,
            capture: 0,
            fonts: Fonts::create(scale),
            scale,
            hover: None,
            // 打开时焦点在第一项（字号），按 Tab 就能一路走过去
            focus: Some(Hit::Select(1)),
            keyboard: false,
            slider_drag: false,
            back: None,
            back_size: (0, 0),
            scroll_drag: false,
            scroll: 0,
            hwnd: std::ptr::null_mut(),
            tab,
            stats: None,
            history: None,
            hist_full: true,
            timer_ms: 0,
            tab_anim: 1.0,
            tab_dir: 1.0,
            sw: [
                if settings.ai_enabled { 1.0 } else { 0.0 },
                if settings.shot_enabled { 1.0 } else { 0.0 },
                if settings.ocr_enabled { 1.0 } else { 0.0 },
                if settings.gif_enabled { 1.0 } else { 0.0 },
                if settings.translate_enabled { 1.0 } else { 0.0 },
                if settings.auto_start { 1.0 } else { 0.0 },
                if settings.stats_enabled { 1.0 } else { 0.0 },
                if settings.netproc_enabled { 1.0 } else { 0.0 },
                if settings.viewer_enabled { 1.0 } else { 0.0 },
            ],
            tr_open: if settings.translate_enabled { 1.0 } else { 0.0 },
            ai_open: if settings.ai_enabled { 1.0 } else { 0.0 },
            anim_at: None,
            popup: std::ptr::null_mut(),
            popup_row: 0,
        }));
        mark("state+fonts");

        // 直接从「活动统计」标签打开时，先把数据取好
        if (*state).tab == 1 {
            (*state).stats = Some(Box::new(crate::stats_ui::Panel::new(
                crate::stats_snapshot(),
            )));
        } else if (*state).tab == 2 {
            (*state).history = Some(Box::new(crate::history_ui::Embed::new()));
        }

        let hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW,
            class_name.as_ptr(),
            wide("网速显示设置").as_ptr(),
            WS_POPUP | WS_VISIBLE,
            left,
            top,
            width_px,
            height_px,
            // 不挂面板当 owner：面板会带 TOPMOST，设置窗会跟着置顶压住别的窗口
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            instance,
            std::ptr::null(),
        );

        if hwnd.is_null() {
            let _ = Box::from_raw(state);
            return;
        }

        SetWindowLongPtrW(hwnd, GWLP_USERDATA, state as isize);
        (*state).hwnd = hwnd;
        LAST_HWND.with(|cell| cell.set(hwnd as isize));
        mark("create");
        round_corners(hwnd);
        ShowWindow(hwnd, SW_SHOW);
        SetForegroundWindow(hwnd);
        SetFocus(hwnd);
        mark("show");
        UpdateWindow(hwnd);
        mark("first-paint");
    }
}

thread_local! {
    /// 最近一次打开的设置窗（离屏预览用）
    static LAST_HWND: std::cell::Cell<isize> = const { std::cell::Cell::new(0) };
    /// 已经画过几帧（NST_TIMING 只记最前面几帧，别刷日志）
    static PAINTS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// 最近一次打开的设置窗句柄
pub fn last_hwnd() -> HWND {
    LAST_HWND.with(|cell| cell.get() as HWND)
}

/// 离屏渲染设置窗到 PNG（改布局时用来做像素比对）
pub unsafe fn preview_png(path: &str) -> bool {
    let settings = Settings::load();
    // NST_SETTINGS_TAB=1 时渲染「活动统计」标签，方便核对内嵌后的版式
    let tab = std::env::var("NST_SETTINGS_TAB")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(0);
    open_at(std::ptr::null_mut(), &settings, tab);
    let hwnd = last_hwnd();
    if hwnd.is_null() {
        return false;
    }
    // 让它把第一帧画完
    let mut message: MSG = std::mem::zeroed();
    for _ in 0..6 {
        while PeekMessageW(&mut message, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
            TranslateMessage(&message);
            DispatchMessageW(&message);
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }

    // NST_SETTINGS_CLICKTEST=1：对着第 4 个区间药丸发一次真实点击，看区间有没有变
    if std::env::var("NST_SETTINGS_CLICKTEST").is_ok() {
        let state = state_of(hwnd);
        if !state.is_null() {
            // 先把数据等齐（文件那批可能要几秒）
            for _ in 0..300 {
                let mut waiting = false;
                if let Some(embed) = (*state).history.as_mut() {
                    embed.pump();
                    waiting = embed.is_loading();
                }
                if !waiting {
                    break;
                }
                while PeekMessageW(&mut message, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                    TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            // 画一帧，让药丸/滚动条的矩形算出来
            SendMessageW(hwnd, WM_APP_ANIM, 0, 0);
            let pill = (*state)
                .history
                .as_ref()
                .and_then(|embed| embed.pills().get(3).copied());
            let before = (*state).history.as_ref().map(|e| e.range()).unwrap_or(9);
            crate::debug_log(&format!("clicktest pill={pill:?} before={before}"));
            if let Some((left, top, right, bottom)) = pill {
                let x = (left + right) / 2;
                let y = (top + bottom) / 2;
                let lp = (((y as isize) << 16) | (x as isize & 0xFFFF)) as isize;
                SendMessageW(hwnd, WM_LBUTTONDOWN, 0, lp);
                SendMessageW(hwnd, WM_LBUTTONUP, 0, lp);
                let t0 = std::time::Instant::now();
                while t0.elapsed() < std::time::Duration::from_millis(700) {
                    while PeekMessageW(&mut message, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                        TranslateMessage(&message);
                        DispatchMessageW(&message);
                    }
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
            }
            let after = (*state).history.as_ref().map(|e| e.range()).unwrap_or(9);
            crate::debug_log(&format!("clicktest after={after}"));

            // 明细表滚动条：按下去、往下拖 60px，看滚动行数
            let bar = (*state).history.as_ref().and_then(|e| e.bar_rect());
            crate::debug_log(&format!("dragtest bar={bar:?}"));
            if let Some((left, top, right, bottom)) = bar {
                let x = (left + right) / 2;
                let y0 = (top + bottom) / 2;
                let y1 = (y0 + 80).min(bottom - 2);
                let lp = |y: i32| (((y as isize) << 16) | (x as isize & 0xFFFF)) as isize;
                let before = (*state).history.as_ref().map(|e| e.scroll_rows()).unwrap_or(9);
                SendMessageW(hwnd, WM_LBUTTONDOWN, 0, lp(y0));
                SendMessageW(hwnd, WM_MOUSEMOVE, 0, lp(y1));
                SendMessageW(hwnd, WM_LBUTTONUP, 0, lp(y1));
                let after = (*state).history.as_ref().map(|e| e.scroll_rows()).unwrap_or(9);
                crate::debug_log(&format!("dragtest before={before} after={after}"));
            }
        }
    }

    // NST_SETTINGS_ANIMATE=1：模拟点一次「7 天」，跑 0.5 秒动画，用来量帧开销
    if std::env::var("NST_SETTINGS_ANIMATE").is_ok() {
        let state = state_of(hwnd);
        if !state.is_null() {
            if let Some(embed) = (*state).history.as_mut() {
                let next = if embed.range() == 2 { 4 } else { 2 };
                embed.click_range(next);
            }
            SetTimer(hwnd, TIMER_HISTORY, 16, None);
            start_anim(hwnd);
            let t0 = std::time::Instant::now();
            while t0.elapsed() < std::time::Duration::from_millis(600) {
                while PeekMessageW(&mut message, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                    TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
        }
    }

    // NST_SETTINGS_SCROLL=3：把用量明细表滚到第 N 行，用来核对滚动
    if let Ok(v) = std::env::var("NST_SETTINGS_SCROLL") {
        if let Ok(row) = v.trim().parse::<usize>() {
            let state = state_of(hwnd);
            if !state.is_null() {
                if let Some(embed) = (*state).history.as_mut() {
                    embed.set_scroll(row);
                }
            }
        }
    }

    // NST_SETTINGS_ANIM=0.4：把标签切换动效停在半路，用来核对滑入的样子
    if let Ok(v) = std::env::var("NST_SETTINGS_ANIM") {
        if let Ok(t) = v.trim().parse::<f32>() {
            let state = state_of(hwnd);
            if !state.is_null() {
                (*state).tab_anim = t.clamp(0.0, 1.0);
            }
        }
    }

    // 历史标签的数据是后台加载的，预览时等它到齐（最多 4 秒）
    {
        let state = state_of(hwnd);
        if !state.is_null() && (*state).tab == 2 {
            for _ in 0..80 {
                if let Some(embed) = (*state).history.as_mut() {
                    embed.pump();
                    if !embed.is_loading() {
                        break;
                    }
                } else {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
    }

    // NST_SETTINGS_HOVER=x,y：把面板的鼠标位置设到某处，用来核对悬停提示
    if let Ok(spec) = std::env::var("NST_SETTINGS_HOVER") {
        if let Some((x, y)) = spec.split_once(',') {
            let hx: f32 = x.trim().parse().unwrap_or(0.0);
            let hy: f32 = y.trim().parse().unwrap_or(0.0);
            let state = state_of(hwnd);
            if !state.is_null() {
                if let Some(panel) = (*state).stats.as_mut() {
                    panel.hover = Some((hx, hy));
                }
            }
        }
    }

    let mut client: RECT = std::mem::zeroed();
    GetClientRect(hwnd, &mut client);
    let width = (client.right - client.left).max(1);
    let height = (client.bottom - client.top).max(1);

    let (dc, dib, bits) = make_dib(width, height);
    if dc.is_null() || bits.is_null() {
        DestroyWindow(hwnd);
        return false;
    }
    // 走 WM_PRINTCLIENT：和真实绘制同一条代码路径，不依赖 PrintWindow
    SendMessageW(hwnd, WM_PRINTCLIENT, dc as usize, 0);

    let mut rgba = Vec::with_capacity((width * height * 4) as usize);
    for index in 0..(width * height) as usize {
        let offset = index * 4;
        rgba.push(*bits.add(offset + 2));
        rgba.push(*bits.add(offset + 1));
        rgba.push(*bits.add(offset));
        rgba.push(255);
    }
    let saved = match image::RgbaImage::from_raw(width as u32, height as u32, rgba) {
        Some(buffer) => buffer.save(path).is_ok(),
        None => false,
    };
    DeleteObject(dib as *mut _);
    DeleteDC(dc);
    DestroyWindow(hwnd);
    saved
}

/// Win11 圆角（Win10 上会失败，无所谓）
unsafe fn round_corners(hwnd: HWND) {
    const DWMWA_WINDOW_CORNER_PREFERENCE: u32 = 33;
    const DWMWCP_ROUND: i32 = 2;
    let value = DWMWCP_ROUND;
    DwmSetWindowAttribute(
        hwnd,
        DWMWA_WINDOW_CORNER_PREFERENCE,
        &value as *const i32 as *const _,
        std::mem::size_of::<i32>() as u32,
    );
}

unsafe extern "system" fn enum_settings(hwnd: HWND, lparam: LPARAM) -> i32 {
    let mut class = [0u16; 128];
    let length = GetClassNameW(hwnd, class.as_mut_ptr(), class.len() as i32);
    if length > 0 {
        let name = String::from_utf16_lossy(&class[..length as usize]);
        if name == CLASS_NAME && IsWindowVisible(hwnd) != 0 {
            *(lparam as *mut HWND) = hwnd;
            return 0;
        }
    }
    1
}

unsafe fn hit_test(state: &State, client: RECT, point: POINT) -> Option<Hit> {
    let l = layout(state, client);
    if contains(&l.close, point) {
        return Some(Hit::Close);
    }
    // 顶部标签条：宽度和绘制那边保持一致（96 + 6 间距）
    let tab_w = s(120.0, state.scale);
    let tab_left = s(24.0, state.scale);
    if point.y >= s(18.0, state.scale) && point.y <= s(52.0, state.scale) {
        for index in 0..3usize {
            let x = tab_left + index as i32 * (tab_w + s(6.0, state.scale));
            if point.x >= x && point.x <= x + tab_w {
                return Some(Hit::Tab(index));
            }
        }
    }
    // 活动统计页整块交给统计面板，别让下面的控件抢走点击
    if state.tab == 1 {
        return None;
    }
    if contains(&l.done, point) {
        return Some(Hit::Done);
    }
    // 「检查更新」压在「开机自启」的热区范围里，必须先判它
    if contains(&l.update, point) {
        return Some(Hit::Update);
    }
    if contains(&l.stats_toggle, point) {
        return Some(Hit::StatsToggle);
    }
    if contains(&l.netproc_toggle, point) {
        return Some(Hit::NetprocToggle);
    }
    if contains(&l.viewer_toggle, point) {
        return Some(Hit::ViewerToggle);
    }
    if contains(&l.auto_start, point) {
        return Some(Hit::AutoStart);
    }

    // 滚动条比内容区窄，得先判：否则会被下面「内容区偏移」的逻辑吃掉
    if max_scroll(state, client) > 0 {
        let bar = scroll_bar(state, client);
        if contains(&bar.hot(state.scale), point) {
            return Some(Hit::Scrollbar);
        }
    }

    // 滚出可见区的控件既不该响应悬停也不该响应点击
    let (top, bottom) = content_viewport(state, client);
    if point.y < top || point.y >= bottom {
        return None;
    }
    let point = POINT {
        x: point.x,
        y: point.y + state.scroll,
    };

    if contains(&l.slider, point) {
        return Some(Hit::Slider);
    }
    for (index, rect) in l.selects.iter().enumerate() {
        if contains(rect, point) {
            return Some(Hit::Select(index + 1));
        }
    }
    if contains(&l.tr_toggle, point) {
        return Some(Hit::TrToggle);
    }
    if contains(&l.tr_target, point) {
        return Some(Hit::TrTarget);
    }
    // 快捷键胶囊比整行矮，得先判
    if contains(&l.shot_hotkey, point) {
        return Some(Hit::ShotHotkey);
    }
    if contains(&l.ocr_hotkey, point) {
        return Some(Hit::OcrHotkey);
    }
    if contains(&l.gif_hotkey, point) {
        return Some(Hit::GifHotkey);
    }
    if contains(&l.gif_fps, point) {
        return Some(Hit::GifFps);
    }
    for (index, rect) in l.feature_chips.iter().enumerate() {
        if contains(rect, point) {
            return Some(Hit::Feature(index));
        }
    }
    if contains(&l.zoom_pill, point) {
        return Some(Hit::PresenterZoomLevel);
    }
    if contains(&l.shot_toggle, point) {
        return Some(Hit::ShotToggle);
    }
    if contains(&l.ocr_toggle, point) {
        return Some(Hit::OcrToggle);
    }
    if contains(&l.gif_toggle, point) {
        return Some(Hit::GifToggle);
    }
    // 「录制」行三颗胶囊在 gif 行下沿，先判它们再判整行热区
    for (rect, hit) in [
        (l.gif_quality, Hit::GifQuality),
        (l.gif_seconds, Hit::GifSeconds),
        (l.gif_fps, Hit::GifFps),
    ] {
        if contains(&rect, point) {
            return Some(hit);
        }
    }
    if contains(&l.ai_toggle, point) {
        return Some(Hit::AiToggle);
    }
    for (index, rect) in l.ai_sources.iter().enumerate() {
        if contains(rect, point) {
            return Some(Hit::AiSource(index));
        }
    }
    None
}

/// 键盘能走到的控件（顺序 = Tab 顺序）。AI 关着时那几行不参与。
fn nav_items(state: &State) -> Vec<Hit> {
    let mut items = vec![
        Hit::Select(1),
        Hit::Slider,
        Hit::Select(2),
        Hit::Select(3),
        Hit::Select(4),
    ];
    if state.ai_enabled {
        items.push(Hit::AiToggle);
        for index in 0..6 {
            items.push(Hit::AiSource(index));
        }
    }
    items.push(Hit::ShotToggle);
    items.push(Hit::ShotHotkey);
    items.push(Hit::OcrToggle);
    items.push(Hit::OcrHotkey);
    items.push(Hit::GifToggle);
    items.push(Hit::GifQuality);
    items.push(Hit::GifSeconds);
    items.push(Hit::GifFps);
    items.push(Hit::GifHotkey);
    items.push(Hit::TrToggle);
    items.push(Hit::TrTarget);
    for index in 0..FEATURES.len() {
        items.push(Hit::Feature(index));
    }
    items.push(Hit::PresenterZoomLevel);
    items.push(Hit::ViewerToggle);
    items.push(Hit::AutoStart);
    items.push(Hit::Done);
    items
}

/// 某个控件的矩形（焦点框用）
fn focus_rect(state: &State, client: RECT, hit: Hit) -> Option<RECT> {
    let l = layout(state, client);
    Some(match hit {
        Hit::Slider => l.slider,
        Hit::Select(row) => *l.selects.get(row.checked_sub(1)?)?,
        Hit::AiToggle => l.ai_toggle,
        Hit::AiSource(index) => *l.ai_sources.get(index)?,
        Hit::ShotToggle => l.shot_toggle,
        Hit::OcrToggle => l.ocr_toggle,
        Hit::ShotHotkey => l.shot_hotkey,
        Hit::OcrHotkey => l.ocr_hotkey,
        Hit::GifToggle => l.gif_toggle,
        Hit::GifQuality => l.gif_quality,
        Hit::GifSeconds => l.gif_seconds,
        Hit::GifFps => l.gif_fps,
        Hit::GifHotkey => l.gif_hotkey,
        Hit::Feature(index) => *l.feature_chips.get(index)?,
        Hit::PresenterZoomLevel => l.zoom_pill,
        Hit::TrToggle => l.tr_toggle,
        Hit::TrTarget => l.tr_target,
        Hit::AutoStart => l.auto_start,
        Hit::StatsToggle => l.stats_toggle,
        Hit::ViewerToggle => l.viewer_toggle,
        Hit::Done => l.done,
        _ => return None,
    })
}

/// 下拉选中某一项：鼠标点选和键盘改值共用
/// 把翻译配置写回设置（点服务商、编辑结束、关窗时调）
fn commit_translate(state: &State) {
    let provider = if state.tr_provider == 1 { "deepseek" } else { "chatgpt" };
    // 把当前这套写进它自己那格，再整体交出去（切走切回都不丢）
    let mut profiles = state.tr_profiles.clone();
    profiles[state.tr_provider.min(1)] = netspeed_core::settings::TranslateProfile {
        key: state.tr_key.clone(),
        model: state.tr_model.clone(),
        base: state.tr_base.clone(),
    };
    crate::apply_translate_settings(
        state.parent,
        provider,
        &state.tr_key,
        &state.tr_model,
        &state.tr_base,
        TARGETS[state.tr_target.min(TARGETS.len() - 1)].1,
        &profiles,
    );
}

fn choose(state: &mut State, row: usize, index: usize) {
    match row {
        1 => {
            if let Some((_, percent)) = FONT_OPTIONS.get(index) {
                state.font = index;
                crate::apply_font_scale(state.parent, *percent);
            }
        }
        2 => {
            if let Some((_, value)) = GAUGE_OPTIONS.get(index) {
                state.gauge = index;
                crate::apply_gauge(state.parent, value);
            }
        }
        3 => {
            state.interface = index;
            let alias = if index == 0 {
                "auto".to_string()
            } else {
                state
                    .interfaces
                    .get(index - 1)
                    .cloned()
                    .unwrap_or_else(|| "auto".to_string())
            };
            crate::apply_network_interface(state.parent, &alias);
        }
        _ => {
            if let Some((_, ms)) = REFRESH_OPTIONS.get(index) {
                state.refresh = index;
                crate::apply_refresh_ms(state.parent, *ms);
            }
        }
    }
}

/// 键盘左右/上下改值：在当前项附近循环
fn shift_choice(state: &mut State, row: usize, delta: i32) {
    let (current, len) = match row {
        1 => (state.font, FONT_OPTIONS.len()),
        2 => (state.gauge, GAUGE_OPTIONS.len()),
        // 第 0 项是「自动（全部合计）」，所以要多一个
        3 => (state.interface, state.interfaces.len() + 1),
        _ => (state.refresh, REFRESH_OPTIONS.len()),
    };
    let next = step_choice(current, len, delta);
    choose(state, row, next);
}

/// 在 [0, len) 里按 delta 走一步，走到头折回去。len 为 0 时返回 0。
fn step_choice(current: usize, len: usize, delta: i32) -> usize {
    let len_i = len.max(1) as i32;
    (current as i32 + delta).rem_euclid(len_i) as usize
}

fn toggle_ai(state: &mut State) {
    let (enabled, sources) = ai_toggle_plan(state.ai_enabled, state.ai_sources);
    if let Some(sources) = sources {
        state.ai_sources = sources;
        crate::apply_ai_sources(state.parent, state.ai_sources);
    }
    state.ai_enabled = enabled;
    crate::apply_ai_enabled(state.parent, enabled);
    start_anim(state.hwnd);
}

/// 点总开关之后应该变成什么：(新的总开关, 需要一并改动的来源列表)。
///
/// 规则：**打开**总开关时如果来源全关着，就默认全开 —— 否则开关看着是开的、
/// 实际什么也采不到，这种"静默失效"最难查。
fn ai_toggle_plan(enabled: bool, sources: [bool; 6]) -> (bool, Option<[bool; 6]>) {
    let next = !enabled;
    if next && !sources.iter().any(|flag| *flag) {
        (next, Some([true; 6]))
    } else {
        (next, None)
    }
}

fn toggle_source(state: &mut State, index: usize) {
    if !state.ai_enabled {
        return;
    }
    state.ai_sources[index] = !state.ai_sources[index];
    crate::apply_ai_sources(state.parent, state.ai_sources);
}

/// 读剪贴板里的文字（CF_UNICODETEXT）
fn clipboard_text() -> Option<String> {
    use windows_sys::Win32::System::DataExchange::{CloseClipboard, GetClipboardData, OpenClipboard};
    use windows_sys::Win32::System::Memory::{GlobalLock, GlobalUnlock};
    const CF_UNICODETEXT: u32 = 13;
    unsafe {
        if OpenClipboard(std::ptr::null_mut()) == 0 {
            return None;
        }
        let handle = GetClipboardData(CF_UNICODETEXT);
        let mut text = None;
        if !handle.is_null() {
            let pointer = GlobalLock(handle as *mut _) as *const u16;
            if !pointer.is_null() {
                let mut length = 0usize;
                while *pointer.add(length) != 0 {
                    length += 1;
                }
                text = Some(String::from_utf16_lossy(std::slice::from_raw_parts(
                    pointer, length,
                )));
                GlobalUnlock(handle as *mut _);
            }
        }
        CloseClipboard();
        text
    }
}

/// 把选中的那段删掉（没有选中就什么都不做），返回删完后的光标位置
fn delete_selection(state: &mut State, field: TrField) -> Option<usize> {
    let (start, end) = state.tr_sel?;
    if end <= start {
        state.tr_sel = None;
        return None;
    }
    let buffer = match field {
        TrField::Key => &mut state.tr_key,
        TrField::Model => &mut state.tr_model,
        TrField::Base => &mut state.tr_base,
    };
    let mut chars: Vec<char> = buffer.chars().collect();
    let start = start.min(chars.len());
    let end = end.min(chars.len());
    chars.drain(start..end);
    *buffer = chars.into_iter().collect();
    state.tr_caret = start;
    state.tr_sel = None;
    Some(start)
}

/// 把一段文字插到光标的当前位置（换行/制表符会被丢掉，key 里不可能有这些）
fn insert_at_caret(state: &mut State, field: TrField, text: &str) {
    let clean: String = text
        .chars()
        .filter(|c| *c != '\r' && *c != '\n' && *c != '\t')
        .collect();
    delete_selection(state, field);
    let buffer = match field {
        TrField::Key => &mut state.tr_key,
        TrField::Model => &mut state.tr_model,
        TrField::Base => &mut state.tr_base,
    };
    let mut chars: Vec<char> = buffer.chars().collect();
    let caret = state.tr_caret.min(chars.len());
    let mut added = 0usize;
    for ch in clean.chars() {
        chars.insert(caret + added, ch);
        added += 1;
    }
    *buffer = chars.into_iter().collect();
    state.tr_caret = caret + added;
    state.models_error = None;
}

/// 去服务商拉模型列表（后台线程），回来再弹选择框
fn start_model_fetch(state: &mut State) {
    if state.models_busy {
        return;
    }
    // 这次会话里已经拉过同一家：直接用，省一次请求
    let cached = state.models_cache[state.tr_provider.min(1)].clone();
    if !cached.is_empty() {
        state.models = cached;
        state.models_error = None;
        let hwnd = state.hwnd;
        unsafe {
            open_popup(hwnd, 0, true);
            InvalidateRect(hwnd, std::ptr::null(), 0);
        }
        return;
    }
    state.models_busy = true;
    state.models_error = None;
    state.models_for = state.tr_provider;
    let raw = state.hwnd as isize;
    let provider = if state.tr_provider == 1 { "deepseek" } else { "chatgpt" }.to_string();
    let base = state.tr_base.clone();
    let key = state.tr_key.clone();
    unsafe {
        InvalidateRect(state.hwnd, std::ptr::null(), 0);
    }
    std::thread::spawn(move || {
        let result = crate::translate::fetch_models(&provider, &base, &key);
        let boxed = Box::into_raw(Box::new(result));
        unsafe {
            // 线程里不能带 HWND（不是 Send），只传地址
            let hwnd = raw as HWND;
            if PostMessageW(hwnd, WM_APP_MODELS, 0, boxed as isize) == 0 {
                drop(Box::from_raw(boxed));
            }
        }
    });
}

/// 测连接：后台发一条最短的 chat/completions，结果投回窗口
fn start_connection_test(state: &mut State) {
    if state.test_busy {
        return;
    }
    state.test_busy = true;
    state.test_result = None;
    state.test_for = state.tr_provider;
    let raw = state.hwnd as isize;
    let provider = if state.tr_provider == 1 { "deepseek" } else { "chatgpt" }.to_string();
    let base = state.tr_base.clone();
    let key = state.tr_key.clone();
    let model = state.tr_model.clone();
    unsafe {
        InvalidateRect(state.hwnd, std::ptr::null(), 0);
    }
    std::thread::spawn(move || {
        let result = crate::translate::test_connection(&provider, &base, &key, &model);
        let boxed = Box::into_raw(Box::new(result));
        unsafe {
            let hwnd = raw as HWND;
            if PostMessageW(hwnd, WM_APP_TEST, 0, boxed as isize) == 0 {
                drop(Box::from_raw(boxed));
            }
        }
    });
}

/// 起一轮动效：后台线程按 16ms 往窗口里投 WM_APP_ANIM，直到所有值都到位
fn start_anim(hwnd: HWND) {
    use std::sync::atomic::Ordering;
    if hwnd.is_null() {
        return;
    }
    ANIM_ACTIVE.store(true, Ordering::Relaxed);
    if ANIM_THREAD.swap(true, Ordering::Relaxed) {
        return;
    }
    let raw = hwnd as isize;
    std::thread::spawn(move || {
        use std::time::{Duration, Instant};
        let frame = Duration::from_micros(16_000);
        let mut next = Instant::now();
        loop {
            if !ANIM_ACTIVE.load(Ordering::Relaxed) {
                break;
            }
            // 等上一帧画完再发下一帧：消息队列里永远只排一帧，节奏才是匀的
            let deadline = Instant::now() + Duration::from_millis(80);
            while ANIM_PENDING.load(Ordering::Relaxed) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }

            next += frame;
            let now = Instant::now();
            if now > next + frame * 3 {
                // 落后太多就不追了，重新对齐（免得一口气补好几帧）
                next = now;
            }
            // Windows 默认 Sleep 精度是 15.6ms，睡到 16ms 会变成 31ms 一顿一顿的：
            // 所以大头用 sleep，最后 2ms 自旋，保证真的 60fps
            loop {
                let now = Instant::now();
                if now >= next {
                    break;
                }
                let left = next - now;
                if left > Duration::from_millis(2) {
                    std::thread::sleep(left - Duration::from_millis(2));
                } else {
                    std::hint::spin_loop();
                }
            }

            ANIM_PENDING.store(true, Ordering::Relaxed);
            unsafe {
                if PostMessageW(raw as HWND, WM_APP_ANIM, 0, 0) == 0 {
                    break;
                }
            }
        }
        ANIM_PENDING.store(false, Ordering::Relaxed);
        ANIM_THREAD.store(false, Ordering::Relaxed);
    });
}

/// 推一帧动效：所有值都朝目标走，全部到位就停下来
fn advance_anim(state: &mut State) {
    use std::sync::atomic::Ordering;
    let now = std::time::Instant::now();
    let dt = state
        .anim_at
        .map(|last| now.duration_since(last).as_secs_f32())
        .unwrap_or(0.016)
        .clamp(0.001, 0.05);
    state.anim_at = Some(now);

    let targets = [
        state.ai_enabled,
        state.shot_enabled,
        state.ocr_enabled,
        state.gif_enabled,
        state.translate_enabled,
        state.auto_start,
        state.stats_enabled,
        state.netproc_enabled,
    ];
    let mut busy = false;
    let k = 1.0 - (-dt * 22.0).exp();
    for (slot, target) in state.sw.iter_mut().zip(targets) {
        let goal = if target { 1.0 } else { 0.0 };
        if (*slot - goal).abs() > 0.004 {
            *slot += (goal - *slot) * k;
            busy = true;
        } else {
            *slot = goal;
        }
    }
    let goal = if state.translate_enabled { 1.0 } else { 0.0 };
    if (state.tr_open - goal).abs() > 0.004 {
        state.tr_open += (goal - state.tr_open) * (1.0 - (-dt * 12.0).exp());
        busy = true;
    } else {
        state.tr_open = goal;
    }
    let goal = if state.ai_enabled { 1.0 } else { 0.0 };
    if (state.ai_open - goal).abs() > 0.004 {
        state.ai_open += (goal - state.ai_open) * (1.0 - (-dt * 12.0).exp());
        busy = true;
    } else {
        state.ai_open = goal;
    }

    // 「用量历史」的柱形动画：搭 60fps 线程的车（实测 WM_TIMER 只有 ~15Hz，太顿）
    if state.tab == 2 {
        if let Some(embed) = state.history.as_mut() {
            embed.pump();
            if embed.step() {
                busy = true;
            }
        }
    }

    // 标签切换的滑入
    if state.tab_anim < 1.0 {
        state.tab_anim += (1.0 - state.tab_anim) * (1.0 - (-dt * 20.0).exp());
        if 1.0 - state.tab_anim < 0.01 {
            state.tab_anim = 1.0;
        } else {
            busy = true;
        }
    }

    // 「用量历史」标签：把后台加载的数据抽进来，没齐就继续跑动画线程

    ANIM_ACTIVE.store(busy, Ordering::Relaxed);
    unsafe {
        InvalidateRect(state.hwnd, std::ptr::null(), 0);
    }
}

fn toggle_translate(state: &mut State) {
    state.translate_enabled = !state.translate_enabled;
    if !state.translate_enabled {
        // 收起之前先把正在编辑的那一格收尾
        if state.tr_edit.is_some() {
            commit_translate(state);
            state.tr_edit = None;
        }
        state.tr_show_key = false;
    }
    crate::apply_translate_enabled(state.parent, state.translate_enabled);
    start_anim(state.hwnd);
}

/// 切标签页：切到统计时懒加载面板（没开统计也就不用查库）
fn switch_tab(state: &mut State, tab: usize) {
    if state.tab == tab {
        return;
    }
    // 往右切就向右滑，往左切就向左滑
    state.tab_dir = if tab > state.tab { 1.0 } else { -1.0 };
    state.tab_anim = 0.0;
    state.tab = tab;
    match tab {
        1 => {
            if state.stats.is_none() {
                state.stats = Some(Box::new(crate::stats_ui::Panel::new(crate::stats_snapshot())));
            } else if let Some(panel) = state.stats.as_mut() {
                panel.refresh();
            }
        }
        2 => {
            state.hist_full = true;
            if state.history.is_none() {
                state.history = Some(Box::new(crate::history_ui::Embed::new()));
            }
        }
        _ => {}
    }
    state.scroll = 0;
    unsafe {
        if tab == 2 {
            // 数据是后台线程分批送来的，200ms 看一次就够，别拿 60fps 动画线程去转
            SetTimer(state.hwnd, TIMER_HISTORY, 200, None);
            state.timer_ms = 200;
        } else {
            KillTimer(state.hwnd, TIMER_HISTORY);
            state.timer_ms = 0;
        }
    }
    start_anim(state.hwnd);
    unsafe {
        InvalidateRect(state.hwnd, std::ptr::null(), 0);
    }
}

fn toggle_auto_start(state: &mut State) {
    state.auto_start = !state.auto_start;
    crate::apply_auto_start(state.parent, state.auto_start);
    start_anim(state.hwnd);
}

/// 开/关活动统计：起停采集线程、落盘，开关本身也会动画
fn toggle_netproc(state: &mut State) {
    // 开着但没跑起来（上次 UAC 被拒 / 助手被杀）：再点一次就当「重连」
    if state.netproc_enabled && !crate::netproc_running() {
        crate::netproc_retry();
        return;
    }
    state.netproc_enabled = !state.netproc_enabled;
    let enabled = state.netproc_enabled;
    // 开关落在设置文件里，由主窗口那边真正启停采集
    crate::apply_netproc_enabled(enabled);
    start_anim(state.hwnd);
}

fn toggle_stats(state: &mut State) {
    state.stats_enabled = !state.stats_enabled;
    crate::apply_stats_enabled(state.stats_enabled);
    start_anim(state.hwnd);
}

fn toggle_shot(state: &mut State) {
    state.shot_enabled = !state.shot_enabled;
    crate::apply_shot_enabled(state.parent, state.shot_enabled);
    start_anim(state.hwnd);
}

fn toggle_ocr(state: &mut State) {
    state.ocr_enabled = !state.ocr_enabled;
    crate::apply_ocr_enabled(state.parent, state.ocr_enabled);
    start_anim(state.hwnd);
}

fn toggle_gif(state: &mut State) {
    state.gif_enabled = !state.gif_enabled;
    crate::apply_gif_enabled(state.parent, state.gif_enabled);
    start_anim(state.hwnd);
}

/// 底部「附加功能」胶囊：点一下切换，立刻生效并落盘
fn toggle_feature(state: &mut State, index: usize) {
    match index {
        // 0 = 自动滚动长截图
        0 => {
            state.scroll_auto = !state.scroll_auto;
            crate::apply_scroll_auto(state.parent, state.scroll_auto);
        }
        // 1 = 剪贴板历史
        1 => {
            state.clipboard_enabled = !state.clipboard_enabled;
            crate::apply_clipboard_enabled(state.parent, state.clipboard_enabled);
        }
        // 2 = 演示放大
        2 => {
            state.presenter_zoom = !state.presenter_zoom;
            crate::apply_presenter_zoom(state.parent, state.presenter_zoom);
        }
        // 3 = 录屏自动运镜
        3 => {
            state.record_auto_zoom = !state.record_auto_zoom;
            crate::apply_record_auto_zoom(state.parent, state.record_auto_zoom);
        }
        _ => return,
    }
    start_anim(state.hwnd);
}

/// 演示放大倍率：在 PRESENTER_ZOOMS 里循环
fn cycle_presenter_zoom(state: &mut State) {
    let zooms = netspeed_core::settings::PRESENTER_ZOOMS;
    let next = zooms
        .iter()
        .position(|zoom| *zoom == state.presenter_zoom_level)
        .map(|index| (index + 1) % zooms.len())
        .unwrap_or(2);
    state.presenter_zoom_level = zooms[next];
    crate::apply_presenter_zoom_level(state.parent, zooms[next]);
    start_anim(state.hwnd);
}

/// 帧率胶囊：30 → 60 → 120 → 自动 → 30
fn cycle_gif_fps(state: &mut State) {
    state.gif_fps = match state.gif_fps {
        0 => 30,
        30 => 60,
        60 => 120,
        _ => 0,
    };
    crate::apply_gif_fps(state.parent, state.gif_fps);
}

/// 画质胶囊：50 → 65 → 80 → 50
fn cycle_gif_quality(state: &mut State) {
    state.gif_quality = match state.gif_quality {
        50 => 65,
        65 => 80,
        _ => 50,
    };
    crate::apply_gif_quality(state.parent, state.gif_quality);
}

/// 时长胶囊：10 → 20 → 30 → 10 秒
fn cycle_gif_seconds(state: &mut State) {
    state.gif_seconds = match state.gif_seconds {
        10 => 20,
        20 => 30,
        _ => 10,
    };
    crate::apply_gif_seconds(state.parent, state.gif_seconds);
}

/// 把当前按下的组合键写进对应那一行
fn accept_hotkey(state: &mut State, vk: u32) {
    let mut mods = 0_u32;
    unsafe {
        if GetKeyState(0x11) < 0 {
            mods |= HOTKEY_MOD_CONTROL;
        }
        if GetKeyState(0x10) < 0 {
            mods |= HOTKEY_MOD_SHIFT;
        }
        if GetKeyState(0x12) < 0 {
            mods |= HOTKEY_MOD_ALT;
        }
        if GetKeyState(0x5B) < 0 || GetKeyState(0x5C) < 0 {
            mods |= HOTKEY_MOD_WIN;
        }
    }

    let text = format_hotkey(mods, vk);
    if parse_hotkey(&text).is_none() {
        return;
    }

    if state.capture == 1 {
        state.shot_hotkey = text.clone();
        crate::apply_hotkey(state.parent, false, &text);
    } else if state.capture == 3 {
        state.gif_hotkey = text.clone();
        crate::apply_gif_hotkey(state.parent, &text);
    } else {
        state.ocr_hotkey = text.clone();
        crate::apply_hotkey(state.parent, true, &text);
    }
    state.capture = 0;
}

/// 键盘焦点框：比控件大 3px 的空心圆角框，不挡住里面的内容
fn draw_focus(p: &Painter, rect: RECT) {
    let pad = p.s(3.0);
    unsafe {
        p.ring(
            rect.left - pad,
            rect.top - pad,
            rect.right + pad,
            rect.bottom + pad,
            p.s(10.0),
            crate::theme::ui().accent,
            p.s(2.0),
        );
    }
}

unsafe fn apply_width(hwnd: HWND, state: *mut State, x: i32, client: RECT) {
    let l = layout(&*state, client);
    let span = (l.slider.right - l.slider.left).max(1) as f32;
    let t = ((x - l.slider.left) as f32 / span).clamp(0.0, 1.0);
    let width = (72.0 + t * (360.0 - 72.0)).round() as i32;
    let width = (width / 4 * 4).clamp(72, 360); // 4px 一档，拖着不抖

    let state = &mut *state;
    if state.width == width {
        return;
    }
    state.width = width;
    // 拖动过程中只预览，松手（WM_LBUTTONUP）再落盘
    crate::preview_panel_width(state.parent, width);
    InvalidateRect(hwnd, std::ptr::null(), 0);
}

unsafe extern "system" fn dialog_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        // 系统切了明暗主题：整套颜色会变，重画一次就够了（内部按 2 秒缓存读注册表）
        WM_SETTINGCHANGE => {
            InvalidateRect(hwnd, std::ptr::null(), 0);
            0
        }
        // 离屏渲染（NST_SETTINGS_PREVIEW / 系统打印对话框）走同一条绘制路径
        WM_PRINTCLIENT => {
            let state = state_of(hwnd);
            if !state.is_null() {
                let mut client: RECT = std::mem::zeroed();
                GetClientRect(hwnd, &mut client);
                if client.right > 0 && client.bottom > 0 {
                    paint_into(wparam as HDC, &mut *state, client);
                }
            }
            0
        }
        WM_PAINT => {
            paint(hwnd);
            0
        }
        WM_ERASEBKGND => 1,
        WM_NCHITTEST => {
            let state = state_of(hwnd);
            if state.is_null() {
                return DefWindowProcW(hwnd, msg, wparam, lparam);
            }
            let mut point = POINT {
                x: (lparam as i32) & 0xFFFF,
                y: ((lparam as i32) >> 16) & 0xFFFF,
            };
            ScreenToClient(hwnd, &mut point);
            let mut client = RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            GetClientRect(hwnd, &mut client);
            let l = layout(&*state, client);
            // 标签条要能点，不能当成标题栏拖动（否则点「活动统计」只会拖动窗口）
            let tab_w = s(120.0, (*state).scale);
            let tab_left = s(24.0, (*state).scale);
            let tab_right = tab_left + 3 * tab_w + s(6.0, (*state).scale);
            let in_tabs = point.y >= s(16.0, (*state).scale)
                && point.y <= s(56.0, (*state).scale)
                && point.x >= tab_left
                && point.x <= tab_right;
            // 顶部空白 + 标题区域都能拖窗口（关闭按钮和标签条除外）
            if point.y < s(64.0, (*state).scale) && !in_tabs && !contains(&l.close, point) {
                return HTCAPTION as LRESULT;
            }
            HTCLIENT as LRESULT
        }
        WM_MOUSEMOVE => {
            let state = state_of(hwnd);
            if state.is_null() {
                return 0;
            }
            let state = &mut *state;
            let point = POINT {
                x: (lparam as i32) & 0xFFFF,
                y: ((lparam as i32) >> 16) & 0xFFFF,
            };
            let mut client = RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            GetClientRect(hwnd, &mut client);

            if state.slider_drag {
                apply_width(hwnd, state, point.x, client);
                return 0;
            }

            if state.scroll_drag {
                let max = max_scroll(state, client);
                let bar = scroll_bar(state, client);
                let next = bar.scroll_at(point.y, max);
                if next != state.scroll {
                    state.scroll = next;
                    state.hover = None;
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
                return 0;
            }

            // 用量历史：柱子上的悬停高亮
            if state.tab == 2 {
                let header = (64.0 * state.scale).round() as i32;
                let top_gap = (56.0 * state.scale).round() as i32;
                let slide = ((1.0 - state.tab_anim) * 36.0 * state.tab_dir * state.scale).round() as i32;
                let ex = point.x - slide;
                let ey = point.y - (header - top_gap);
                if let Some(embed) = state.history.as_mut() {
                    if embed.dragging() {
                        if embed.drag_to(ey) {
                            InvalidateRect(hwnd, std::ptr::null(), 0);
                        }
                    } else if embed.hover(ex, ey) {
                        InvalidateRect(hwnd, std::ptr::null(), 0);
                    }
                }
                return 0;
            }

            // 活动统计页：把鼠标位置换算成面板坐标，热力图靠它出提示
            if state.tab == 1 {
                let (scale, top) = stats_viewport(state, client);
                let lx = point.x as f32 / scale;
                let ly = (point.y as f32 - top) / scale + crate::stats_ui::MASTHEAD;
                let inside = point.x >= 0
                    && point.x <= client.right
                    && point.y as f32 >= top
                    && point.y <= client.bottom;
                let next = if inside { Some((lx, ly)) } else { None };
                let changed = match (&state.stats, next) {
                    (Some(panel), Some(_)) => panel.hover != next,
                    _ => false,
                };
                if let Some(panel) = state.stats.as_mut() {
                    panel.hover = next;
                }
                if changed {
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
                return 0;
            }

            let hover = hit_test(state, client, point);
            if state.hover != hover {
                state.hover = hover;
                InvalidateRect(hwnd, std::ptr::null(), 0);
            }
            0
        }
        // 活动统计页的右键：把排行里那一行排除
        WM_RBUTTONDOWN => {
            let state = state_of(hwnd);
            if !state.is_null() && (*state).tab == 1 {
                let mut client: RECT = std::mem::zeroed();
                GetClientRect(hwnd, &mut client);
                let mut point = POINT {
                    x: (lparam as i32) & 0xFFFF,
                    y: ((lparam as i32) >> 16) & 0xFFFF,
                };
                ScreenToClient(hwnd, &mut point);
                let (scale, top) = stats_viewport(&*state, client);
                let lx = point.x as f32 / scale;
                let ly = (point.y as f32 - top) / scale + crate::stats_ui::MASTHEAD;
                let needs = (*state)
                    .stats
                    .as_mut()
                    .map(|panel| panel.right_click(lx, ly))
                    .unwrap_or(false);
                if needs {
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
            }
            0
        }
        WM_CAPTURECHANGED => {
            let state = state_of(hwnd);
            if !state.is_null() {
                if let Some(embed) = (*state).history.as_mut() {
                    if embed.end_drag() {
                        InvalidateRect(hwnd, std::ptr::null(), 0);
                    }
                }
            }
            0
        }
        WM_LBUTTONDOWN => {
            let state = state_of(hwnd);
            if state.is_null() {
                return 0;
            }
            let state = &mut *state;
            let point = POINT {
                x: (lparam as i32) & 0xFFFF,
                y: ((lparam as i32) >> 16) & 0xFFFF,
            };
            let mut client = RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            GetClientRect(hwnd, &mut client);

            // 翻译：API Key 右边的「显示 / 隐藏」（要排在别的命中判定前面）
            {
                let l = layout(state, client);
                let (view_top, view_bottom) = content_viewport(state, client);
                let y = point.y + state.scroll;
                let reveal = l.tr_reveal;
                if state.translate_enabled
                    && point.y >= view_top
                    && point.y < view_bottom
                    && point.x >= reveal.left
                    && point.x <= reveal.right
                    && y >= reveal.top
                    && y <= reveal.bottom
                {
                    state.tr_show_key = !state.tr_show_key;
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                    return 0;
                }
            }

            // 翻译区块：点一下才生效（鼠标扫过去什么都别做）
            {
                let l = layout(state, client);
                let (view_top, view_bottom) = content_viewport(state, client);
                let y = point.y + state.scroll;
                let inside = |rect: RECT| {
                    point.y >= view_top
                        && point.y < view_bottom
                        && point.x >= rect.left
                        && point.x <= rect.right
                        && y >= rect.top
                        && y <= rect.bottom
                };
                let provider = if !state.translate_enabled {
                    None
                } else if inside(l.tr_chatgpt) {
                    Some(0usize)
                } else if inside(l.tr_deepseek) {
                    Some(1usize)
                } else {
                    None
                };
                if let Some(provider) = provider {
                    if provider != state.tr_provider {
                        // 1) 先把正在填的这套存回原来的服务商
                        state.tr_profiles[state.tr_provider.min(1)] =
                            netspeed_core::settings::TranslateProfile {
                                key: state.tr_key.clone(),
                                model: state.tr_model.clone(),
                                base: state.tr_base.clone(),
                            };
                        // 2) 换上目标服务商上次填的那套（没有就清空，用官方默认）
                        state.tr_provider = provider;
                        let profile = state.tr_profiles[provider.min(1)].clone();
                        state.tr_key = profile.key;
                        state.tr_model = profile.model;
                        state.tr_base = profile.base;
                        state.tr_edit = None;
                        state.tr_sel = None;
                        state.models.clear();
                        state.models_error = None;
                        state.models_busy = false;
                        state.test_result = None;
                        state.test_busy = false;
                        commit_translate(state);
                        InvalidateRect(hwnd, std::ptr::null(), 0);
                    }
                    return 0;
                }

                // 模型那一格右边的「获取」：去服务商拉模型列表
                if state.translate_enabled && inside(l.tr_fetch) && !state.models_busy {
                    start_model_fetch(state);
                    return 0;
                }

                if std::env::var_os("NST_CLICK_LOG").is_some() {
                    crate::debug_log(&format!(
                        "click ({},{}) view({},{}) target ({},{},{},{}) inside={} enabled={}",
                        point.x,
                        point.y,
                        view_top,
                        view_bottom,
                        l.tr_target.left,
                        l.tr_target.top,
                        l.tr_target.right,
                        l.tr_target.bottom,
                        inside(l.tr_target),
                        state.translate_enabled
                    ));
                }
                // 目标语言：点一下换下一个
                if inside(l.tr_target) {
                    state.tr_target = (state.tr_target + 1) % TARGETS.len();
                    commit_translate(state);
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                    return 0;
                }

                // 「测试连接」：真发一条最短的请求，通了才算配好
                if state.translate_enabled && inside(l.tr_test) && !state.test_busy {
                    start_connection_test(state);
                    return 0;
                }
                let hit = if state.translate_enabled && inside(l.tr_key) && !inside(l.tr_reveal) {
                    Some(TrField::Key)
                } else if state.translate_enabled && inside(l.tr_model) {
                    Some(TrField::Model)
                } else if state.translate_enabled && inside(l.tr_base) {
                    Some(TrField::Base)
                } else {
                    None
                };
                if let Some(field) = hit {
                    let value = match field {
                        TrField::Key => &state.tr_key,
                        TrField::Model => &state.tr_model,
                        TrField::Base => &state.tr_base,
                    };
                    state.tr_caret = value.chars().count();
                    state.tr_edit = Some(field);
                    SetFocus(hwnd);
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                    return 0;
                }
                if state.tr_edit.is_some() {
                    // 点到别处 = 结束编辑
                    commit_translate(state);
                    state.tr_edit = None;
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
            }

            // 用量历史标签页：点击换成它自己的像素坐标
            if state.tab == 2 {
                if point.y as f32 <= 64.0 * state.scale {
                    match hit_test(state, client, point) {
                        Some(Hit::Close) | Some(Hit::Done) => {
                            DestroyWindow(hwnd);
                            return 0;
                        }
                        Some(Hit::Tab(index)) => {
                            switch_tab(state, index);
                            InvalidateRect(hwnd, std::ptr::null(), 0);
                        }
                        _ => {}
                    }
                    return 0;
                }
                let header = (64.0 * state.scale).round() as i32;
                let top_gap = (56.0 * state.scale).round() as i32;
                let slide = ((1.0 - state.tab_anim) * 36.0 * state.tab_dir * state.scale).round() as i32;
                let ex = point.x - slide;
                let ey = point.y - (header - top_gap);
                if let Some(embed) = state.history.as_mut() {
                    // 先看是不是按在明细表滚动条上（按下即跳，之后跟着拖）
                    if embed.begin_drag(ex, ey) {
                        SetCapture(hwnd);
                        InvalidateRect(hwnd, std::ptr::null(), 0);
                        return 0;
                    }
                    if embed.click(ex, ey) {
                        // 换区间/来源有柱形动画：交给定时器按墙钟推进
                        state.hist_full = true;
                        SetTimer(hwnd, TIMER_HISTORY, 16, None);
                        state.timer_ms = 16;
                        InvalidateRect(hwnd, std::ptr::null(), 0);
                    }
                }
                return 0;
            }

            // 活动统计标签页：点击先交给统计面板（坐标换算成面板逻辑坐标）
            if state.tab == 1 {
                let (scale, top) = stats_viewport(state, client);
                let lx = point.x as f32 / scale;
                let ly = (point.y as f32 - top) / scale + crate::stats_ui::MASTHEAD;
                // 顶部这一条（关闭按钮、标签条）仍然归设置窗自己
                if point.y as f32 <= 64.0 * state.scale {
                    match hit_test(state, client, point) {
                        Some(Hit::Close) | Some(Hit::Done) => {
                            DestroyWindow(hwnd);
                            return 0;
                        }
                        Some(Hit::Tab(index)) => {
                            switch_tab(state, index);
                            InvalidateRect(hwnd, std::ptr::null(), 0);
                        }
                        _ => {}
                    }
                    return 0;
                }
                let outcome = state
                    .stats
                    .as_mut()
                    .map(|panel| panel.click(lx, ly))
                    .unwrap_or(crate::stats_ui::Outcome::Idle);
                match outcome {
                    crate::stats_ui::Outcome::Idle => {}
                    crate::stats_ui::Outcome::Repaint => {
                        InvalidateRect(hwnd, std::ptr::null(), 0);
                    }
                }
                return 0;
            }

            // 鼠标点谁，焦点就落在谁身上（焦点框只在键盘操作时显示）
            let hit = hit_test(state, client, point);
            if state.capture != 0
                && !matches!(
                    hit,
                    Some(Hit::ShotHotkey) | Some(Hit::OcrHotkey) | Some(Hit::GifHotkey)
                )
            {
                state.capture = 0;
            }
            if let Some(hit) = hit {
                state.focus = Some(hit);
                state.keyboard = false;
            }

            match hit {
                Some(Hit::Close) | Some(Hit::Done) => {
                    DestroyWindow(hwnd);
                }
                Some(Hit::Tab(index)) => {
                    switch_tab(state, index);
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
                Some(Hit::Slider) => {
                    state.slider_drag = true;
                    SetCapture(hwnd);
                    apply_width(hwnd, state, point.x, client);
                }
                Some(Hit::Scrollbar) => {
                    // 按下就跳到鼠标位置（和系统滚动条一样），然后跟着拖
                    let max = max_scroll(state, client);
                    let bar = scroll_bar(state, client);
                    state.scroll_drag = true;
                    SetCapture(hwnd);
                    state.scroll = bar.scroll_at(point.y, max);
                    state.hover = Some(Hit::Scrollbar);
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
                Some(Hit::Select(row)) => {
                    open_popup(hwnd, row, false);
                }
                Some(Hit::AiToggle) => {
                    toggle_ai(state);
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
                Some(Hit::AiSource(index)) => {
                    toggle_source(state, index);
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
                Some(Hit::ShotToggle) => {
                    toggle_shot(state);
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
                Some(Hit::OcrToggle) => {
                    toggle_ocr(state);
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
                Some(Hit::ShotHotkey) => {
                    state.capture = 1;
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
                Some(Hit::OcrHotkey) => {
                    state.capture = 2;
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
                Some(Hit::GifToggle) => {
                    toggle_gif(state);
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
                Some(Hit::Feature(index)) => {
                    toggle_feature(state, index);
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
                Some(Hit::GifFps) => {
                    cycle_gif_fps(state);
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
                Some(Hit::GifQuality) => {
                    cycle_gif_quality(state);
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
                Some(Hit::GifSeconds) => {
                    cycle_gif_seconds(state);
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
                Some(Hit::GifHotkey) => {
                    state.capture = 3;
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
                Some(Hit::TrToggle) => {
                    toggle_translate(state);
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
                Some(Hit::TrTarget) => {
                    state.tr_target = (state.tr_target + 1) % TARGETS.len();
                    commit_translate(state);
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
                Some(Hit::AutoStart) => {
                    toggle_auto_start(state);
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
                Some(Hit::Update) => {
                    crate::update::check(state.parent);
                    return 0;
                }
                Some(Hit::StatsToggle) => {
                    toggle_stats(state);
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
                Some(Hit::NetprocToggle) => {
                    toggle_netproc(state);
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
                Some(Hit::ViewerToggle) => {
                    state.viewer_enabled = !state.viewer_enabled;
                    state.sw[SW_VIEWER] = if state.viewer_enabled { 1.0 } else { 0.0 };
                    crate::apply_viewer_enabled(state.parent, state.viewer_enabled);
                    start_anim(hwnd);
                }
                Some(Hit::PresenterZoomLevel) => {
                    cycle_presenter_zoom(state);
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
                None => {}
            }
            0
        }
        WM_LBUTTONUP => {
            ReleaseCapture();
            let state = state_of(hwnd);
            if !state.is_null() {
                // 拖完滑杆才落盘（拖动过程中只改面板宽度）
                if (*state).slider_drag {
                    crate::commit_panel_width((*state).parent);
                }
                (*state).slider_drag = false;
                (*state).scroll_drag = false;
                // 明细表滚动条松开
                if let Some(embed) = (*state).history.as_mut() {
                    embed.end_drag();
                }
                InvalidateRect(hwnd, std::ptr::null(), 0);
            }
            0
        }
        WM_MOUSEWHEEL => {
            let state = state_of(hwnd);
            if state.is_null() {
                return 0;
            }
            let state = &mut *state;
            let mut client = RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            GetClientRect(hwnd, &mut client);

            // 「用量历史」标签里滚轮滚的是明细表，不是设置内容
            if state.tab == 2 {
                let delta = ((wparam >> 16) as i16) as i32;
                let needs = state
                    .history
                    .as_mut()
                    .map(|embed| embed.wheel(delta))
                    .unwrap_or(false);
                if needs {
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
                return 0;
            }

            let max = max_scroll(state, client);
            if max == 0 {
                return 0;
            }

            // 一格滚轮 120，一次滚 3 行（约 66px）
            let delta = ((wparam >> 16) as i16) as i32;
            let step = s(66.0, state.scale).max(1);
            let next = (state.scroll - delta / 120 * step).clamp(0, max);
            if next != state.scroll {
                state.scroll = next;
                state.hover = None;
                InvalidateRect(hwnd, std::ptr::null(), 0);
            }
            0
        }
        WM_TIMER => {
            if wparam == TIMER_HISTORY {

                let state = state_of(hwnd);
                if !state.is_null() && (*state).tab == 2 {
                    let mut keep = false;
                    let fast = false;
                    if let Some(embed) = (*state).history.as_mut() {
                        embed.pump();
                        // 动画由 60fps 那条线程推进，这里只管数据加载的慢速轮询
                        keep = embed.is_loading();
                    }
                    let _ = fast;
                    let want = if !keep {
                        0
                    } else if fast {
                        16
                    } else {
                        200
                    };
                    // 只在间隔变化时重设：每帧 SetTimer 会把计时重置，反而变慢
                    if want != (*state).timer_ms {
                        if want == 0 {
                            KillTimer(hwnd, TIMER_HISTORY);
                        } else {
                            SetTimer(hwnd, TIMER_HISTORY, want as u32, None);
                        }
                        (*state).timer_ms = want;
                    }
                    if fast {
                        // 动画帧立刻画：等消息队列自然合成会掉帧（和独立窗口一个做法）
                        InvalidateRect(hwnd, std::ptr::null(), 0);
                        UpdateWindow(hwnd);
                    } else {
                        InvalidateRect(hwnd, std::ptr::null(), 0);
                    }
                } else {
                    KillTimer(hwnd, TIMER_HISTORY);
                }
            }
            0
        }
        WM_APP_ANIM => {
            std::sync::atomic::AtomicBool::store(&ANIM_PENDING, false, std::sync::atomic::Ordering::Relaxed);
            let state = state_of(hwnd);
            if !state.is_null() {
                advance_anim(&mut *state);
                if (*state).tab == 2 {
                    // 历史页的柱形动画：立刻画，节奏才跟得上 16ms
                    UpdateWindow(hwnd);
                }
            }
            0
        }
        WM_APP_TEST => {
            let state = state_of(hwnd);
            if state.is_null() {
                return 0;
            }
            let state = &mut *state;
            let result = Box::from_raw(lparam as *mut Result<String, String>);
            state.test_busy = false;
            if state.test_for != state.tr_provider {
                return 0;
            }
            state.test_result = Some(match *result {
                Ok(message) => (true, format!("连通 · {message}")),
                Err(error) => (false, error),
            });
            InvalidateRect(hwnd, std::ptr::null(), 0);
            0
        }
        WM_APP_MODELS => {
            let state = state_of(hwnd);
            if state.is_null() {
                return 0;
            }
            let state = &mut *state;
            let result = Box::from_raw(lparam as *mut Result<Vec<(String, String)>, String>);
            state.models_busy = false;
            if state.models_for != state.tr_provider {
                // 这中间换了服务商：这一批模型不是这家的，丢掉
                return 0;
            }
            if let Ok(list) = result.as_ref() {
                state.models_cache[state.tr_provider.min(1)] = list.clone();
            }
            match *result {
                Ok(models) => {
                    state.models = models;
                    state.models_error = None;
                    open_popup(hwnd, 0, true);
                }
                Err(error) => {
                    state.models.clear();
                    state.models_error = Some(error);
                }
            }
            InvalidateRect(hwnd, std::ptr::null(), 0);
            0
        }
        WM_APP_PICK => {
            let state = state_of(hwnd);
            if state.is_null() {
                return 0;
            }
            let state = &mut *state;
            let index = lparam as usize;
            if wparam & 0x100 != 0 {
                // 从模型列表里选了一个：写进「模型」并立刻生效
                if let Some((id, _)) = state.models.get(index).cloned() {
                    state.tr_model = id;
                    state.models_error = None;
                    commit_translate(state);
                }
            } else {
                choose(state, wparam & 0xFF, index);
            }

            state.popup = std::ptr::null_mut();
            state.popup_row = 0;
            SetForegroundWindow(hwnd);
            SetFocus(hwnd);
            InvalidateRect(hwnd, std::ptr::null(), 0);
            0
        }
        // 设置窗可以拖到另一块屏：缩放跟着那块屏走（字体/尺寸/布局全部重算）
        WM_DPICHANGED => {
            let dpi = ((wparam >> 16) & 0xFFFF) as u32;
            let scale = (dpi.max(96) as f32) / 96.0;
            let state = state_of(hwnd);
            if !state.is_null() {
                (*state).scale = scale;
                (*state).fonts = Fonts::create(scale);
                (*state).scroll = 0;

                let width = s(WINDOW_W, scale);
                let mut height = s(WINDOW_H, scale);
                let suggested = lparam as *const RECT;
                let (left, top) = if suggested.is_null() {
                    let mut rect = RECT {
                        left: 0,
                        top: 0,
                        right: 0,
                        bottom: 0,
                    };
                    GetWindowRect(hwnd, &mut rect);
                    (rect.left, rect.top)
                } else {
                    ((*suggested).left, (*suggested).top)
                };

                let work = crate::work_area_at(POINT { x: left, y: top });
                let available = ((work.bottom - work.top) - s(48.0, scale)).max(s(360.0, scale));
                height = height.min(available);

                SetWindowPos(
                    hwnd,
                    std::ptr::null_mut(),
                    left,
                    top,
                    width,
                    height,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
                InvalidateRect(hwnd, std::ptr::null(), 0);
            }
            0
        }
        WM_CHAR => {
            let state = state_of(hwnd);
            if state.is_null() {
                return 0;
            }
            let state = &mut *state;
            if let Some(field) = state.tr_edit {
                let ch = wparam as u32;
                if ch >= 0x20 && ch != 0x7F {
                    if let Some(c) = char::from_u32(ch) {
                        let buffer = match field {
                            TrField::Key => &mut state.tr_key,
                            TrField::Model => &mut state.tr_model,
                            TrField::Base => &mut state.tr_base,
                        };
                        let mut chars: Vec<char> = buffer.chars().collect();
                        let caret = state.tr_caret.min(chars.len());
                        chars.insert(caret, c);
                        *buffer = chars.into_iter().collect();
                        state.tr_caret = caret + 1;
                        InvalidateRect(hwnd, std::ptr::null(), 0);
                    }
                }
            }
            0
        }
        WM_KEYDOWN => {
            crate::debug_log(&format!("key {wparam}"));
            let state = state_of(hwnd);
            if state.is_null() {
                return 0;
            }
            let state = &mut *state;

            // 正在编辑翻译输入框：先处理编辑键
            if state.tr_edit.is_some() {
                let field = state.tr_edit.unwrap();
                // 只读地拿长度和内容，别在整段里长期占着 &mut
                let snapshot = match field {
                    TrField::Key => state.tr_key.clone(),
                    TrField::Model => state.tr_model.clone(),
                    TrField::Base => state.tr_base.clone(),
                };
                let count = snapshot.chars().count();
                let caret = state.tr_caret.min(count);
                let ctrl = unsafe { GetKeyState(0x11) } < 0;
                let shift = unsafe { GetKeyState(0x10) } < 0;
                // 全选：Ctrl+A（选完直接打字或粘贴就是整格替换）
                if ctrl && (wparam as u32) == 0x41 {
                    state.tr_sel = if count > 0 { Some((0, count)) } else { None };
                    state.tr_caret = count;
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                    return 0;
                }
                // 粘贴：Ctrl+V，或者 Shift+Insert（老的输入习惯也认）
                if (ctrl && (wparam as u32) == 0x56) || (shift && (wparam as u32) == 0x2D) {
                    if let Some(text) = clipboard_text() {
                        insert_at_caret(state, field, &text);
                    }
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                    return 0;
                }
                // 复制：Ctrl+C 优先拷选中的那段，没选中就拷整格（Key 打码时也能拷到真值）
                if ctrl && (wparam as u32) == 0x43 {
                    let text = match state.tr_sel {
                        Some((start, end)) if end > start => snapshot
                            .chars()
                            .skip(start)
                            .take(end - start)
                            .collect::<String>(),
                        _ => snapshot.clone(),
                    };
                    if !text.is_empty() {
                        let _ = crate::ocr::copy_text(&text);
                    }
                    return 0;
                }
                match wparam as u32 {
                    0x08 => {
                        // 退格：有选中就整段删掉，没有才删一个字
                        if delete_selection(state, field).is_some() {
                            InvalidateRect(hwnd, std::ptr::null(), 0);
                            return 0;
                        }
                        if caret > 0 {
                            let buffer = match field {
                                TrField::Key => &mut state.tr_key,
                                TrField::Model => &mut state.tr_model,
                                TrField::Base => &mut state.tr_base,
                            };
                            let mut chars: Vec<char> = buffer.chars().collect();
                            chars.remove(caret - 1);
                            *buffer = chars.into_iter().collect();
                            state.tr_caret = caret - 1;
                        }
                    }
                    0x2E => {
                        // Delete：同样先处理选中
                        if delete_selection(state, field).is_some() {
                            InvalidateRect(hwnd, std::ptr::null(), 0);
                            return 0;
                        }
                        if caret < count {
                            let buffer = match field {
                                TrField::Key => &mut state.tr_key,
                                TrField::Model => &mut state.tr_model,
                                TrField::Base => &mut state.tr_base,
                            };
                            let mut chars: Vec<char> = buffer.chars().collect();
                            chars.remove(caret);
                            *buffer = chars.into_iter().collect();
                        }
                    }
                    0x25 => {
                        state.tr_sel = None;
                        state.tr_caret = caret.saturating_sub(1);
                    }
                    0x27 => {
                        state.tr_sel = None;
                        state.tr_caret = (caret + 1).min(count);
                    }
                    0x24 => {
                        state.tr_sel = None;
                        state.tr_caret = 0;
                    }
                    0x23 => {
                        state.tr_sel = None;
                        state.tr_caret = count;
                    }
                    0x0D | 0x1B => {
                        // 回车 / Esc：结束编辑并落盘
                        state.tr_sel = None;
                        commit_translate(state);
                        state.tr_edit = None;
                    }
                    _ => return 0,
                }
                InvalidateRect(hwnd, std::ptr::null(), 0);
                return 0;
            }

            // 正在录快捷键：这一下按键只用来组合，Esc 取消
            if state.capture != 0 {
                if wparam as u32 == 0x1B {
                    state.capture = 0;
                } else if !matches!(wparam as u32, 0x10 | 0x11 | 0x12 | 0x5B | 0x5C) {
                    accept_hotkey(state, wparam as u32);
                }
                InvalidateRect(hwnd, std::ptr::null(), 0);
                return 0;
            }

            if wparam as u32 == 0x1B {
                if !state.popup.is_null() {
                    DestroyWindow(state.popup);
                } else {
                    DestroyWindow(hwnd);
                }
                return 0;
            }

            // Tab / Shift+Tab：在控件之间走一圈
            if wparam as u32 == 0x09 {
                let shift = unsafe { GetKeyState(0x10) } < 0;
                let items = nav_items(state);
                if items.is_empty() {
                    return 0;
                }
                let current = state
                    .focus
                    .and_then(|hit| items.iter().position(|item| *item == hit));
                let next = match (current, shift) {
                    (Some(index), true) => (index + items.len() - 1) % items.len(),
                    (Some(index), false) => (index + 1) % items.len(),
                    (None, _) => 0,
                };
                state.focus = Some(items[next]);
                state.keyboard = true;
                InvalidateRect(hwnd, std::ptr::null(), 0);
                return 0;
            }

            let Some(hit) = state.focus else {
                return 0;
            };
            state.keyboard = true;

            match wparam as u32 {
                // ↑↓←→：下拉改值、滑杆调宽度
                0x26 | 0x25 | 0x28 | 0x27 => {
                    let delta = if (wparam as u32) == 0x26 || (wparam as u32) == 0x25 {
                        -1
                    } else {
                        1
                    };
                    match hit {
                        Hit::Select(row) => shift_choice(state, row, delta),
                        Hit::Slider => {
                            let width = (state.width + delta * 4).clamp(72, 360);
                            if width != state.width {
                                state.width = width;
                                crate::apply_panel_width(state.parent, width);
                            }
                        }
                        _ => {}
                    }
                }
                // 空格 / 回车：开关、按钮
                0x20 | 0x0D => match hit {
                    Hit::AiToggle => toggle_ai(state),
                    Hit::AiSource(index) => toggle_source(state, index),
                    Hit::ShotToggle => toggle_shot(state),
                    Hit::OcrToggle => toggle_ocr(state),
                    Hit::ShotHotkey => state.capture = 1,
                    Hit::OcrHotkey => state.capture = 2,
                    Hit::GifToggle => toggle_gif(state),
                    Hit::Feature(index) => toggle_feature(state, index),
                    Hit::GifFps => cycle_gif_fps(state),
                    Hit::GifQuality => cycle_gif_quality(state),
                    Hit::GifSeconds => cycle_gif_seconds(state),
                    Hit::GifHotkey => state.capture = 3,
                    Hit::TrToggle => toggle_translate(state),
                    Hit::AutoStart => toggle_auto_start(state),
                    Hit::StatsToggle => toggle_stats(state),
                    Hit::Done => {
                        DestroyWindow(hwnd);
                        return 0;
                    }
                    _ => {}
                },
                _ => return 0,
            }

            InvalidateRect(hwnd, std::ptr::null(), 0);
            0
        }
        WM_SETCURSOR => {
            let state = state_of(hwnd);
            if state.is_null() {
                return DefWindowProcW(hwnd, msg, wparam, lparam);
            }
            let mut point = POINT { x: 0, y: 0 };
            GetCursorPos(&mut point);
            ScreenToClient(hwnd, &mut point);
            let mut client = RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            GetClientRect(hwnd, &mut client);
            let cursor = match hit_test(&*state, client, point) {
                Some(Hit::Slider) => IDC_SIZEWE,
                Some(_) => IDC_HAND,
                None => IDC_ARROW,
            };
            SetCursor(LoadCursorW(std::ptr::null_mut(), cursor));
            1
        }
        WM_CLOSE => {
            DestroyWindow(hwnd);
            0
        }
        WM_DESTROY => {
            let state = state_of(hwnd);
            if !state.is_null() {
                let state = Box::from_raw(state);
                if !state.popup.is_null() {
                    DestroyWindow(state.popup);
                }
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                drop(state);
            }
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

#[cfg(test)]
mod choice_tests {
    use super::*;

    #[test]
    fn step_choice_moves_and_wraps() {
        // 中间往前走
        assert_eq!(step_choice(0, 4, 1), 1);
        // 走到末尾折回开头
        assert_eq!(step_choice(3, 4, 1), 0);
        // 从开头往回走折到末尾
        assert_eq!(step_choice(0, 4, -1), 3);
        // 大步跨越也能正确取模
        assert_eq!(step_choice(1, 4, 7), 0);
        assert_eq!(step_choice(1, 4, -7), 2);
    }

    #[test]
    fn step_choice_handles_degenerate_lengths() {
        // 只有一项时怎么走都还在原地
        assert_eq!(step_choice(0, 1, 1), 0);
        assert_eq!(step_choice(0, 1, -5), 0);
        // len 为 0（比如网卡列表为空时）不能除零 panic
        assert_eq!(step_choice(0, 0, 1), 0);
        // 当前值越界（列表变短过）也不会 panic，会被折回范围内
        assert!(step_choice(9, 4, 0) < 4);
    }

    #[test]
    fn options_tables_are_non_empty_and_consistent() {
        // 下拉框的"标签/值"数量一致，否则 choose() 取到的 value 会对不上
        assert!(!FONT_OPTIONS.is_empty());
        assert!(!GAUGE_OPTIONS.is_empty());
        assert!(!REFRESH_OPTIONS.is_empty());
        // 刷新间隔必须递增，否则 shift_choice 的"下一档"看起来会乱跳
        let mut last = 0;
        for (_, ms) in REFRESH_OPTIONS.iter() {
            assert!(*ms > last, "刷新档位要递增");
            last = *ms;
        }
        // 字号档位也要递增
        let mut last = 0;
        for (_, percent) in FONT_OPTIONS.iter() {
            assert!(*percent > last, "字号档位要递增");
            last = *percent;
        }
    }
}

#[cfg(test)]
mod ai_toggle_tests {
    use super::*;

    #[test]
    fn turning_on_with_all_sources_off_enables_everything() {
        let (enabled, sources) = ai_toggle_plan(false, [false; 6]);
        assert!(enabled, "总开关要打开");
        assert_eq!(sources, Some([true; 6]), "来源全关时必须一起打开");
    }

    #[test]
    fn turning_on_with_some_sources_keeps_them() {
        let mut sources = [false; 6];
        sources[2] = true;
        let (enabled, changed) = ai_toggle_plan(false, sources);
        assert!(enabled);
        assert_eq!(changed, None, "已经有来源开着就不要再动用户的勾选");
    }

    #[test]
    fn turning_off_never_touches_sources() {
        for sources in [[true; 6], [false; 6]] {
            let (enabled, changed) = ai_toggle_plan(true, sources);
            assert!(!enabled);
            assert_eq!(changed, None, "关总开关不该改来源");
        }
    }

    #[test]
    fn all_off_detection_covers_every_position() {
        // 任意一个位置开着都不算"全关"
        for index in 0..6 {
            let mut sources = [false; 6];
            sources[index] = true;
            assert_eq!(ai_toggle_plan(false, sources).1, None, "第 {index} 项开着就不该覆盖");
        }
    }
}
