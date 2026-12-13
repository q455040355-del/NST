//! 用量历史窗口：区间胶囊 + 四张卡片 + 按来源堆叠柱状图 + 每日明细表。
//!
//! 整窗自绘（一个 canvas 子窗口），数据在后台线程加载，弹簧动效和 AgentSpeed 同款参数。

use netspeed_core::ai::now_ms;
use netspeed_core::history::{
    self, all_sources, source_name, DailyRow, UsageRecord, DAY_MS,
};
use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Dwm::DwmFlush;
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CreateCompatibleDC, CreateDIBSection, CreateFontW, CreatePatternBrush, CreatePen, CreateSolidBrush,
    DeleteDC, DeleteObject, DrawTextW, EndPaint, FillRect, GetDC, LineTo, MoveToEx, InvalidateRect, ReleaseDC,
    SelectObject, SetBkMode, SetTextColor, UpdateWindow, BITMAPINFO, BITMAPINFOHEADER,
    CLEARTYPE_QUALITY, DEFAULT_CHARSET, DT_CENTER, DT_LEFT, DT_RIGHT, DT_SINGLELINE, DT_VCENTER,
    HBITMAP, HBRUSH, HDC, HFONT, HGDIOBJ, PAINTSTRUCT, SRCCOPY,
};

const DT_NOPREFIX: u32 = 0x0800;
const DT_CALCRECT: u32 = 0x0400;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use crate::theme::{ui_face, wide};

const CLASS_NAME: &str = "NetSpeedTaskbarRs.History";
const CANVAS_CLASS: &str = "NetSpeedTaskbarRs.HistoryCanvas";

thread_local! {
    static PAINT_LOG: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

const WM_APP_HISTORY_READY: u32 = WM_APP + 30;
const WM_APP_HISTORY_ANIM: u32 = WM_APP + 31;

const RANGE_LABELS: [&str; 5] = ["今天", "昨天", "7 天", "30 天", "全部"];
const SOURCE_LABELS: [&str; 7] = [
    "全部",
    "OpenCode",
    "DSH",
    "WorkBuddy",
    "WorkBuddy AI",
    "Claude Code",
    "Codex",
];

/// 图表的阻尼弹簧：response = 一个来回的周期（秒），damping = 阻尼比（1 = 临界阻尼）。
/// 这两个值沿用 AgentSpeed / C# 版 `DampedSpring(0.30s / 0.86)` 的参数：
/// 0.30s 的周期够快、0.86 的阻尼几乎不过冲，收得干净。
const SPRING_RESPONSE: f64 = 0.30;
const SPRING_DAMPING: f64 = 0.86;
/// AgentSpeed 的 HistoryChart 里有个硬上限：0.45s 到点就收，不等速度衰减完，
/// 免得尾巴上还有肉眼几乎看不见的微动，看起来发飘。
const SPRING_MAX_DURATION: f64 = 0.45;
/// 判定「已经到位」的阈值（值 / 速度），和 AgentSpeed 的 IsSettled(1, 0.002) 一致
const SPRING_EPSILON: f64 = 0.002;

/// 每帧最多推进多少秒（掉帧时别让弹簧一步跳太远）
const MAX_STEP: f64 = 1.0 / 20.0;

/// 动画投递线程的代（每次重启动画就 +1，旧线程看到代变了就退出）
static ANIM_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// 每 16ms 给画布投一次 WM_APP_HISTORY_ANIM。
/// 本进程 SetTimer/WM_TIMER 实测收不到消息，只能用线程投递（和面板刷新同因）。
fn start_animator(canvas: HWND) {
    let generation = ANIM_GEN.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
    let handle = canvas as usize;
    std::thread::spawn(move || loop {
        // 对齐桌面合成的下一帧（≈垂直同步）。AgentSpeed 用 WPF 的
        // CompositionTarget.Rendering 做同样的事：节奏跟着合成器走，不会和
        // DWM 的呈现节拍错开（固定 sleep 16ms 会慢慢漂移，表现为偶发掉帧）。
        if unsafe { DwmFlush() } != 0 {
            std::thread::sleep(std::time::Duration::from_millis(16));
        }
        if ANIM_GEN.load(std::sync::atomic::Ordering::SeqCst) != generation {
            break;
        }
        unsafe {
            let target = handle as HWND;
            if IsWindow(target) == 0 {
                break;
            }
            if PostMessageW(target, WM_APP_HISTORY_ANIM, 0, 0) == 0 {
                break;
            }
        }
    });
}

struct Spring {
    omega: f64,
    damping: f64,
    value: f64,
    velocity: f64,
}

impl Spring {
    fn new(response: f64, damping: f64) -> Self {
        Self {
            omega: 2.0 * std::f64::consts::PI / response.max(0.001),
            damping,
            value: 0.0,
            velocity: 0.0,
        }
    }

    fn step(&mut self, target: f64, dt: f64) {
        if dt <= 0.0 {
            return;
        }

        let x0 = self.value - target;
        let v0 = self.velocity;
        let w = self.omega;
        let z = self.damping;

        let (x, v) = if z < 1.0 {
            let wd = w * (1.0 - z * z).sqrt();
            let e = (-z * w * dt).exp();
            let cos = (wd * dt).cos();
            let sin = (wd * dt).sin();
            (
                e * (x0 * cos + (v0 + z * w * x0) / wd * sin),
                e * (v0 * cos - (z * w * v0 + w * w * x0) / wd * sin),
            )
        } else {
            let c = v0 + w * x0;
            let e = (-w * dt).exp();
            ((x0 + c * dt) * e, (v0 - w * c * dt) * e)
        };

        self.value = target + x;
        self.velocity = v;
    }

    fn settled(&self, target: f64) -> bool {
        (self.value - target).abs() < SPRING_EPSILON && self.velocity.abs() < SPRING_EPSILON * 10.0
    }
}

struct State {
    records: Vec<UsageRecord>,
    range: usize,
    loading: bool,
    days: Vec<DailyRow>,
    stack: Vec<Vec<i64>>,
    from_day: i64,
    to_day: i64,
    spring: Spring,
    from_heights: Vec<f32>,
    to_heights: Vec<f32>,
    now_heights: Vec<f32>,
    /// 逐日、逐来源的堆叠值：换区间/来源时按「同一天」对齐做过渡（同 AgentSpeed 的 Blend）
    from_stack: Vec<Vec<f32>>,
    to_stack: Vec<Vec<f32>>,
    now_stack: Vec<Vec<f32>>,
    /// 上一帧每个日期、每个来源的值
    previous: std::collections::HashMap<i64, Vec<f32>>,
    /// Y 轴最大值也用同一根弹簧，柱子和刻度一起动
    max_from: f32,
    max_to: f32,
    max_now: f32,
    animating: bool,
    animation_elapsed: f64,
    last_tick: std::time::Instant,
    loader: Option<Receiver<Vec<UsageRecord>>>,
    canvas: HWND,
    pill_rects: Vec<RECT>,
    /// 哪几个来源参与统计（all_sources() 的顺序）；全 false 会当成全选
    sources: [bool; 6],
    /// 设置里真正打开的来源：没勾的那几个在历史窗口里直接不出现
    available: [bool; 6],
    /// (0 = 「全部」，1..=6 = 来源下标 + 1, 矩形)
    source_rects: Vec<(usize, RECT)>,
    /// 右上角的关闭按钮
    close_rect: RECT,
    /// 右上角的最小化按钮（在关闭左边）
    minimize_rect: RECT,
    scroll: usize,
    /// 明细表右侧滚动条（内容放得下时为 None）；绘制时更新，鼠标事件用它命中
    table_bar: Option<TableBar>,
    /// 正在拖表格滚动条
    table_drag: bool,
    /// 图表卡片区域（动画期间只重画这块）
    chart_rect: RECT,
    /// 数据或尺寸变了，下一帧必须整页重画
    full_dirty: bool,
    /// 当前是否「按小时」视图（今天 / 昨天）
    hourly: bool,
    /// 鼠标悬停的柱子下标（高亮带 + 提示卡）
    hover: Option<usize>,
    /// 图表绘图区（命中测试用）
    plot: RECT,
}

/// 一份空的界面状态（开窗和内嵌都用它）
fn fresh_state() -> State {
    // 上次看的是哪个区间 / 来源：存在同目录的小文件里
    let (saved_range, saved_sources) = prefs();
    // 设置里没勾的来源，历史窗口里不出现（也不统计）
    let settings = netspeed_core::Settings::load();
    State {
    records: Vec::new(),
    // 上次看的是哪个区间 / 来源：存在同目录的小文件里（不写 settings.ini，
    // 免得和面板那份配置互相覆盖）
    range: saved_range,
    loading: true,
    days: Vec::new(),
    stack: Vec::new(),
    from_day: 0,
    to_day: 0,
    spring: Spring::new(SPRING_RESPONSE, SPRING_DAMPING),
    from_heights: Vec::new(),
    to_heights: Vec::new(),
    now_heights: Vec::new(),
    from_stack: Vec::new(),
    to_stack: Vec::new(),
    now_stack: Vec::new(),
    previous: std::collections::HashMap::new(),
    max_from: 1.0,
    max_to: 1.0,
    max_now: 1.0,
    animating: false,
    animation_elapsed: 0.0,
    last_tick: std::time::Instant::now(),
    loader: None,
    canvas: std::ptr::null_mut(),
    pill_rects: Vec::new(),
    sources: [
    saved_sources & 0b00_0001 != 0,
    saved_sources & 0b00_0010 != 0,
    saved_sources & 0b00_0100 != 0,
    saved_sources & 0b00_1000 != 0,
    saved_sources & 0b01_0000 != 0,
    saved_sources & 0b10_0000 != 0,
    ],
    available: [
    settings.ai_opencode,
    settings.ai_dsh,
    settings.ai_workbuddy,
    settings.ai_workbuddy_ai,
    settings.ai_claude,
    settings.ai_codex,
    ],
    source_rects: Vec::new(),
    close_rect: RECT {
    left: 0,
    top: 0,
    right: 0,
    bottom: 0,
    },
    minimize_rect: RECT {
    left: 0,
    top: 0,
    right: 0,
    bottom: 0,
    },
    scroll: 0,
    table_bar: None,
    table_drag: false,
    chart_rect: RECT {
    left: 0,
    top: 0,
    right: 0,
    bottom: 0,
    },
    hourly: false,
    full_dirty: true,
    hover: None,
    plot: RECT {
    left: 0,
    top: 0,
    right: 0,
    bottom: 0,
    },
    }
}

pub fn open(_parent: HWND) {
    unsafe {
        if let Some(existing) = find_existing() {
            ShowWindow(existing, SW_RESTORE);
            SetForegroundWindow(existing);
            return;
        }

        let instance = GetModuleHandleW(std::ptr::null());
        // 鼠标那块屏的缩放（窗口就开在那块屏上）
        let scale = crate::cursor_scale();
        UI_SCALE.store(scale.to_bits(), std::sync::atomic::Ordering::Relaxed);

        // wide() 的 Vec 必须活到 RegisterClassW 之后
        let class_name = wide(CLASS_NAME);
        let canvas_name = wide(CANVAS_CLASS);
        let window_title = wide("用量历史");

        let wc = WNDCLASSW {
            style: CS_DROPSHADOW | CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(window_proc),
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


        let canvas_wc = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(canvas_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: instance,
            hIcon: crate::tray::shared_icon(),
            hCursor: LoadCursorW(std::ptr::null_mut(), IDC_ARROW),
            hbrBackground: std::ptr::null_mut(),
            lpszMenuName: std::ptr::null(),
            lpszClassName: canvas_name.as_ptr(),
        };
        RegisterClassW(&canvas_wc);

        let width = (900.0 * scale) as i32;
        let mut height = (760.0 * scale) as i32;

        let work = crate::work_area();

        // 小屏 / 高缩放（1366×768 @125% 之类）下 760px 会顶出去，
        // 压到工作区里；图表高度会跟着缩（见 layout），表格至少留一行的高度
        let margin = (48.0 * scale) as i32;
        let available = (work.bottom - work.top - margin).max((560.0 * scale) as i32);
        height = height.min(available);
        let left = work.left + ((work.right - work.left) - width).max(0) / 2;
        let top = (work.top + ((work.bottom - work.top) - height) / 3).max(work.top);

        let state = Box::into_raw(Box::new(fresh_state()));


        let hwnd = CreateWindowExW(
            0,
            class_name.as_ptr(),
            window_title.as_ptr(),
            WS_POPUP | WS_CLIPCHILDREN | WS_SYSMENU | WS_MINIMIZEBOX,
            left,
            top,
            width,
            height,
            // 不要挂到任务栏面板（TOPMOST 的拥有者会把拥有窗口一起变成置顶，挡住别的软件）
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            instance,
            state as *const _,
        );

        if hwnd.is_null() {
            let _ = Box::from_raw(state);
            return;
        }

        SetWindowLongPtrW(hwnd, GWLP_USERDATA, state as isize);
        crate::ui::round_corners(hwnd);

        let canvas = CreateWindowExW(
            0,
            canvas_name.as_ptr(),
            std::ptr::null(),
            WS_CHILD | WS_VISIBLE,
            0,
            0,
            width,
            height,
            hwnd,
            std::ptr::null_mut(),
            instance,
            hwnd as *const _,
        );
        // 存进 State（GWLP_USERDATA+8 是别的槽位，不能随便用）
        {
            let state = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut State;
            if !state.is_null() {
                (*state).canvas = canvas;
            }
        }

        ShowWindow(hwnd, SW_SHOW);
        UpdateWindow(hwnd);
        SetForegroundWindow(hwnd);

        // 后台加载
        start_loading(hwnd);
    }
}

/// 这个窗口所在屏的缩放。窗口打开时定下来，绘制和字体都用它，
/// 免得窗口在副屏、字体却按主屏 DPI 算。
static UI_SCALE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

fn ui_scale() -> f32 {
    let bits = UI_SCALE.load(std::sync::atomic::Ordering::Relaxed);
    if bits == 0 {
        crate::screen_scale()
    } else {
        f32::from_bits(bits)
    }
}

fn prefs_path() -> Option<PathBuf> {
    Some(netspeed_core::paths::data_dir().join("history-prefs.txt"))
}

/// 上次的 (区间, 来源位掩码)。读不到就用「今天 / 全部」。
/// 老版本存的是 `source=0..4`（0 = 全部），加来源之前存的是 4 位掩码，这里都兼容。
fn prefs() -> (usize, u8) {
    let mut range = 0;
    let mut sources: u8 = 0b11_1111;
    let mut legacy_mask = false;
    let mut has_version = false;

    if let Some(path) = prefs_path() {
        if let Ok(text) = std::fs::read_to_string(path) {
            for line in text.lines() {
                let Some((key, value)) = line.split_once('=') else {
                    continue;
                };
                let Ok(value) = value.trim().parse::<usize>() else {
                    continue;
                };
                match key.trim() {
                    "version" => has_version = value >= 2,
                    "range" => range = value.min(RANGE_LABELS.len() - 1),
                    "sources" => {
                        sources = (value as u8) & 0b11_1111;
                        legacy_mask = true;
                    }
                    // 单选的旧格式：0 = 全部，n = 只开第 n-1 路
                    "source" => {
                        sources = if value == 0 {
                            0b11_1111
                        } else {
                            1 << ((value - 1).min(3))
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    // 加来源之前的 4 位掩码：那时「全选」是 0b1111，要展开成 6 位全选，
    // 否则老用户打开历史窗会看不到 Claude / Codex 的数据
    if legacy_mask && !has_version && sources == 0b00_1111 {
        sources = 0b11_1111;
    }

    if sources == 0 {
        sources = 0b11_1111;
    }
    (range, sources)
}

fn save_prefs(range: usize, sources: [bool; 6]) {
    let Some(path) = prefs_path() else {
        return;
    };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let mask = sources
        .iter()
        .enumerate()
        .fold(0u8, |mask, (index, on)| if *on { mask | 1 << index } else { mask });
    let _ = std::fs::write(
        path,
        format!("version=2\nrange={range}\nsources={mask}\n"),
    );
}

fn start_loading(hwnd: HWND) {
    let (sender, receiver) = channel::<Vec<UsageRecord>>();
    unsafe {
        let state = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut State;
        if state.is_null() {
            return;
        }

        (*state).loader = Some(receiver);
        (*state).loading = true;
    }

    let handle = hwnd as usize;
    std::thread::spawn(move || {
        // 第一批：OpenCode 数据库（毫秒级），先让界面有数
        let opencode = history::load_opencode();

        let _ = sender.send(opencode);
        unsafe {
            PostMessageW(handle as HWND, WM_APP_HISTORY_READY, 0, 0);
        }

        // 第二批：DSH / WorkBuddy 文件（可能几十秒）
        let files = history::load_files_only(400);
        let _ = sender.send(files);
        unsafe {
            PostMessageW(handle as HWND, WM_APP_HISTORY_READY, 0, 0);
        }
    });
}

// ---------------------------------------------------------------- 内嵌到设置窗

/// 「用量历史」嵌进设置窗时的一整套状态：自己加载数据、自己画、自己处理点击。
///
/// 和独立窗口的区别只有三点：不起窗口、不跑动画线程（柱子直接到位）、
/// 右上角的关闭/最小化不画（那是窗口自己的事）。
pub struct Embed {
    state: State,
    rx: Option<Receiver<Vec<UsageRecord>>>,
    /// 两批数据都到齐了
    done: bool,
    size: (i32, i32),
    /// 上一次绘制用的缩放（滚动条命中测试要和它对齐）
    scale: f32,
    /// 整页要重画（换区间、来了新数据、尺寸变了）
    cache_dirty: bool,
    /// 只有图表要重画（动画帧、悬停换列）
    chart_dirty: bool,
    /// 上一帧动画的时间（按墙钟补帧）
    anim_at: std::time::Instant,
}

impl Embed {
    pub fn new() -> Self {
        let mut state = fresh_state();
        state.loading = true;
        Self {
            state,
            rx: None,
            done: false,
            size: (0, 0),
            scale: 1.0,
            cache_dirty: true,
            chart_dirty: true,
            anim_at: std::time::Instant::now(),
        }
    }

    /// 每个时间片调一次：第一次会起加载线程，之后把到的数据抽进来
    pub fn pump(&mut self) {
        if self.rx.is_none() && !self.done {
            let (tx, rx) = channel::<Vec<UsageRecord>>();
            std::thread::spawn(move || {
                // 和独立窗口同一套顺序：先 OpenCode（快），再文件来源（慢）
                let _ = tx.send(history::load_opencode());
                let _ = tx.send(history::load_files_only(400));
            });
            self.rx = Some(rx);
        }
        let mut got = false;
        if let Some(rx) = self.rx.as_ref() {
            loop {
                match rx.try_recv() {
                    Ok(mut records) => {
                        if self.state.records.is_empty() {
                            self.state.records = records;
                            self.state.loading = true;
                        } else {
                            self.state.records.append(&mut records);
                            self.state.loading = false;
                            self.done = true;
                        }
                        recalc(&mut self.state);
                        self.anim_at = std::time::Instant::now();
                        self.cache_dirty = true;
                        got = true;
                    }
                    Err(_) => break,
                }
            }
        }
        if got {
            settle(&mut self.state);
        }
    }

    /// 画进宿主的 DC（坐标从 0,0 开始，尺寸自己知道）
    /// 画进宿主的 DC。返回这次真正变动的矩形（缓存坐标），宿主可以只贴这一块。
    pub unsafe fn paint(
        &mut self,
        dc: HDC,
        width: i32,
        height: i32,
        scale: f32,
    ) -> Option<(i32, i32, i32, i32)> {
        if width <= 0 || height <= 0 {
            return None;
        }
        if self.size != (width, height) || (self.scale - scale).abs() > 0.001 {
            self.size = (width, height);
            self.scale = scale;
            self.cache_dirty = true;
        }
        self.scale = scale;

        // 自愈：动画没被推进（线程/定时器卡住）就不要停在旧数据上，下一帧直接到位。
        // 否则用户会看到「换了区间但画面没变」——这正是之前的症状。
        if self.state.animating && self.anim_at.elapsed().as_millis() > 250 {
            settle(&mut self.state);
            self.cache_dirty = true;
        }

        // 整页画进自己的缓存位图：动画帧只重画图表那一块，不然每帧都要重排文字和卡片，
        // 60fps 根本跟不上（这就是之前卡顿的原因）
        let Some(cache) = back_buffer(width, height) else {
            return None;
        };
        let mut ui = crate::theme::ui();
        ui.bg = ui.surface;
        let p = Painter {
            ui,
            dc: cache,
            width,
            height,
            scale,
            aa: crate::aa::Canvas::new(cache),
        };

        let tracing = std::env::var("NST_TIMING").is_ok();
        let t0 = std::time::Instant::now();
        let full = self.cache_dirty;
        let dirty = if self.cache_dirty {
            draw_all(&p, &mut self.state);
            self.cache_dirty = false;
            self.chart_dirty = false;
            (0, 0, width, height)
        } else if self.chart_dirty || self.state.animating {
            draw_chart(&p, &mut self.state);
            self.chart_dirty = false;
            let r = self.state.chart_rect;
            (r.left, r.top, r.right, r.bottom)
        } else {
            return None;
        };

        // 只贴变动的这一块
        let w = (dirty.2 - dirty.0).max(0);
        let h = (dirty.3 - dirty.1).max(0);
        if w > 0 && h > 0 {
            BitBlt(dc, dirty.0, dirty.1, w, h, cache, dirty.0, dirty.1, SRCCOPY);
        }

        if tracing {
            PAINT_LOG.with(|cell| {
                let n = cell.get();
                cell.set(n + 1);
                if n < 40 {
                    crate::debug_log(&format!(
                        "embed paint#{n} {}us full={full} rect={:?}",
                        t0.elapsed().as_micros(),
                        (w, h)
                    ));
                }
            });
        }
        Some(dirty)
    }

    /// 调用方整页重画时用（切 tab、窗口重绘、重新显示）：
    /// 缓存里可能已经有正确内容，但调用方的画布刚被刷成底色——必须整张贴回去，
    /// 否则就是「切到用量历史，只有图表那块有内容、其它地方一片空白」。
    pub unsafe fn paint_full(
        &mut self,
        dc: HDC,
        width: i32,
        height: i32,
        scale: f32,
    ) -> Option<(i32, i32, i32, i32)> {
        self.cache_dirty = true;
        self.paint(dc, width, height, scale)
    }

    /// 预览/自检用：明细表滚动条的命中区
    pub fn bar_rect(&self) -> Option<(i32, i32, i32, i32)> {
        self.state.table_bar.map(|bar| {
            let hit = bar.hit(self.scale);
            (hit.left, hit.top, hit.right, hit.bottom)
        })
    }

    /// 预览/自检用：当前滚动行数
    pub fn scroll_rows(&self) -> usize {
        self.state.scroll
    }

    /// 预览/自检用：当前区间
    pub fn range(&self) -> usize {
        self.state.range
    }

    /// 预览/自检用：区间药丸的矩形
    pub fn pills(&self) -> Vec<(i32, i32, i32, i32)> {
        self.state
            .pill_rects
            .iter()
            .map(|r| (r.left, r.top, r.right, r.bottom))
            .collect()
    }

    /// 预览/自检用：直接换区间（模拟点药丸），用来量动画帧的开销
    pub fn click_range(&mut self, index: usize) {
        if self.state.range == index {
            return;
        }
        self.state.range = index;
        save_prefs(self.state.range, self.state.sources);
        recalc(&mut self.state);
        self.anim_at = std::time::Instant::now();
        self.cache_dirty = true;
    }

    /// 点了哪儿（坐标是面板自己的像素）。返回是否需要重画。
    pub fn click(&mut self, x: i32, y: i32) -> bool {
        for (slot, rect) in self.state.source_rects.clone() {
            if x >= rect.left && x <= rect.right && y >= rect.top && y <= rect.bottom {
                if slot == 0 {
                    for (index, on) in self.state.available.iter().enumerate() {
                        if *on {
                            self.state.sources[index] = true;
                        }
                    }
                } else {
                    let index = slot - 1;
                    self.state.sources[index] = !self.state.sources[index];
                    let any = self
                        .state
                        .available
                        .iter()
                        .enumerate()
                        .any(|(index, on)| *on && self.state.sources[index]);
                    if !any {
                        for (index, on) in self.state.available.iter().enumerate() {
                            if *on {
                                self.state.sources[index] = true;
                            }
                        }
                    }
                }
                save_prefs(self.state.range, self.state.sources);
                recalc(&mut self.state);
                self.cache_dirty = true;
                return true;
            }
        }
        for (index, rect) in self.state.pill_rects.iter().enumerate() {
            if x >= rect.left && x <= rect.right && y >= rect.top && y <= rect.bottom {
                if self.state.range != index {
                    self.state.range = index;
                    save_prefs(self.state.range, self.state.sources);
                    recalc(&mut self.state);
                }
                return true;
            }
        }
        false
    }

    /// 按墙钟推进动画：和独立窗口的 WM_APP_HISTORY_ANIM 同一套插值。
    ///
    /// 关键是把 from_stack → to_stack 按弹簧进度插进 now_stack，不然柱子会停在旧值上
    /// （之前只推进了弹簧、没插值，表现就是「卡在某一页」）。返回是否还在动。
    pub fn step(&mut self) -> bool {
        if !self.state.animating {
            return false;
        }
        let now = std::time::Instant::now();
        let dt = now
            .duration_since(self.anim_at)
            .as_secs_f64()
            .clamp(0.0, MAX_STEP);
        self.anim_at = now;
        self.state.animation_elapsed += dt;
        self.state.spring.step(1.0, dt);

        if self.state.animation_elapsed >= SPRING_MAX_DURATION || self.state.spring.settled(1.0) {
            settle(&mut self.state);
            self.chart_dirty = true;
            return false;
        }

        // 柱子用原始 t（允许回弹），坐标轴最大值把 t 夹在 [0, 1.1]，别让刻度跟着过冲
        let t = self.state.spring.value as f32;
        let axis_t = t.clamp(0.0, 1.1);
        self.state.max_now =
            self.state.max_from + (self.state.max_to - self.state.max_from) * axis_t;
        let mut rows = Vec::with_capacity(self.state.to_stack.len());
        for (index, to_row) in self.state.to_stack.iter().enumerate() {
            let from_row = self.state.from_stack.get(index);
            let mut row = Vec::with_capacity(to_row.len());
            for (slot, to) in to_row.iter().enumerate() {
                let from = from_row.and_then(|r| r.get(slot)).copied().unwrap_or(0.0);
                row.push((from + (to - from) * t).max(0.0));
            }
            rows.push(row);
        }
        self.state.now_heights = rows.iter().map(|row| row.iter().sum()).collect();
        self.state.now_stack = rows;
        self.chart_dirty = true;
        true
    }

    /// 整页要重画吗（数据/区间变了）
    pub fn needs_full(&self) -> bool {
        self.cache_dirty
    }

    /// 数据还在加载？
    pub fn is_loading(&self) -> bool {
        !self.done
    }

    /// 滚轮：一格一行
    pub fn wheel(&mut self, delta: i32) -> bool {
        if delta < 0 {
            self.state.scroll += 1;
        } else if self.state.scroll > 0 {
            self.state.scroll -= 1;
        } else {
            return false;
        }
        // 明细表在整页里，滚动要整页重画（缓存里还是旧行）
        self.cache_dirty = true;
        true
    }

    /// 按在明细表滚动条上：开始拖动
    pub fn begin_drag(&mut self, x: i32, y: i32) -> bool {
        let Some(bar) = self.state.table_bar else {
            return false;
        };
        let hit = bar.hit(self.scale);
        if x >= hit.left && x <= hit.right && y >= hit.top && y <= hit.bottom {
            self.state.table_drag = true;
            self.state.scroll = bar.scroll_at(y);
            self.cache_dirty = true;
            return true;
        }
        false
    }

    /// 拖动中：滑块跟着鼠标走
    pub fn drag_to(&mut self, y: i32) -> bool {
        if !self.state.table_drag {
            return false;
        }
        let Some(bar) = self.state.table_bar else {
            return false;
        };
        let next = bar.scroll_at(y);
        if next == self.state.scroll {
            return false;
        }
        self.state.scroll = next;
        self.cache_dirty = true;
        true
    }

    /// 松开：结束拖动
    pub fn end_drag(&mut self) -> bool {
        if self.state.table_drag {
            self.state.table_drag = false;
            return true;
        }
        false
    }

    pub fn dragging(&self) -> bool {
        self.state.table_drag
    }

    /// 预览用：直接跳到某一行
    pub fn set_scroll(&mut self, row: usize) {
        self.state.scroll = row;
    }


    /// 鼠标悬停：返回是否需要重画（柱子上的高亮带和提示卡）
    pub fn hover(&mut self, x: i32, y: i32) -> bool {
        let plot = self.state.plot;
        let next = if x >= plot.left
            && x <= plot.right
            && y >= plot.top
            && y <= plot.bottom
            && !self.state.days.is_empty()
        {
            let metrics = bar_metrics(
                (plot.right - plot.left).max(1),
                self.state.days.len(),
                plot.left,
            );
            let mut found = None;
            for index in 0..self.state.days.len() {
                let (left, right) = bar_edges(plot.left, index, &metrics);
                if x >= left && x <= right {
                    found = Some(index);
                    break;
                }
            }
            found
        } else {
            None
        };
        if self.state.hover != next {
            self.state.hover = next;
            self.chart_dirty = true;
            return true;
        }
        false
    }
}

/// 动画到位：面板里没有动画线程，柱子直接长到终点
fn settle(state: &mut State) {
    state.now_heights = state.to_heights.clone();
    state.now_stack = state.to_stack.clone();
    state.max_now = state.max_to;
    state.animating = false;
    state.spring.value = 1.0;
    state.spring.velocity = 0.0;
}

/// 离屏渲染历史窗口到 PNG（NST_HISTORY_PREVIEW，改图表布局时做像素比对）
pub unsafe fn preview_png(path: &str) -> bool {
    open(std::ptr::null_mut());
    // 数据是后台线程算的，等它算完再画（最多等 3 秒）
    let mut message: MSG = std::mem::zeroed();
    let mut frame: HWND = std::ptr::null_mut();
    for _ in 0..60 {
        while PeekMessageW(&mut message, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
            TranslateMessage(&message);
            DispatchMessageW(&message);
        }
        if frame.is_null() {
            frame = match find_existing() {
                Some(hwnd) => hwnd,
                None => {
                    std::thread::sleep(std::time::Duration::from_millis(50));
                    continue;
                }
            };
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
        // 画布有内容了（窗口已创建）就可以截了
        if !canvas_of(frame).is_null() {
            break;
        }
    }
    if frame.is_null() {
        return false;
    }
    // 再让加载动画走几帧，保证数据已经灌进 state
    for _ in 0..20 {
        while PeekMessageW(&mut message, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
            TranslateMessage(&message);
            DispatchMessageW(&message);
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }

    let canvas = canvas_of(frame);
    if canvas.is_null() {
        DestroyWindow(frame);
        return false;
    }
    let mut client: RECT = std::mem::zeroed();
    GetClientRect(canvas, &mut client);
    let width = (client.right - client.left).max(1);
    let height = (client.bottom - client.top).max(1);

    let (dc, dib, bits) = crate::ui::make_dib(width, height);
    if dc.is_null() || bits.is_null() {
        DestroyWindow(frame);
        return false;
    }
    SendMessageW(canvas, WM_PRINTCLIENT, dc as usize, 0);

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
    DestroyWindow(frame);
    saved
}

unsafe fn canvas_of(hwnd: HWND) -> HWND {
    let state = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut State;
    if state.is_null() {
        std::ptr::null_mut()
    } else {
        (*state).canvas
    }
}

unsafe fn find_existing() -> Option<HWND> {
    let mut found: HWND = std::ptr::null_mut();
    let class = wide(CLASS_NAME);
    EnumThreadWindows(
        windows_sys::Win32::System::Threading::GetCurrentThreadId(),
        Some(enum_history),
        &mut found as *mut HWND as isize,
    );
    let _ = class;
    if found.is_null() {
        None
    } else {
        Some(found)
    }
}

unsafe extern "system" fn enum_history(hwnd: HWND, lparam: LPARAM) -> i32 {
    let mut class = [0u16; 128];
    let length = GetClassNameW(hwnd, class.as_mut_ptr(), class.len() as i32);
    let name = String::from_utf16_lossy(&class[..length.max(0) as usize]);
    if name == CLASS_NAME && IsWindowVisible(hwnd) != 0 {
        *(lparam as *mut HWND) = hwnd;
        return 0;
    }

    1
}

/// 清掉悬停高亮（移到标题栏、窗口失活、切区间时调用）
unsafe fn clear_hover(hwnd: HWND) {
    let state = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut State;
    if state.is_null() {
        return;
    }
    let state = &mut *state;
    if state.hover.take().is_some() {
        let canvas = state.canvas;
        if !canvas.is_null() {
            let chart = state.chart_rect;
            if chart_ready(&chart) {
                InvalidateRect(canvas, &chart, 0);
                UpdateWindow(canvas);
            }
        }
    }
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        // 系统切明暗主题：父窗口也要重画（canvas 那边同样会收到）
        WM_SETTINGCHANGE => {
            InvalidateRect(hwnd, std::ptr::null(), 0);
            0
        }
        WM_ACTIVATE => {
            // 窗口失活就收掉高亮，别让提示卡留在别的窗口上
            if (wparam as u32 & 0xFFFF) == 0 {
                clear_hover(hwnd);
            }
            0
        }
        WM_NCMOUSEMOVE => {
            // 光标移到标题栏/边框，说明已经离开图表
            clear_hover(hwnd);
            0
        }
        WM_SIZE => {
            let canvas = canvas_of(hwnd);
            if !canvas.is_null() {
                let mut rect = RECT {
                    left: 0,
                    top: 0,
                    right: 0,
                    bottom: 0,
                };
                GetClientRect(hwnd, &mut rect);
                SetWindowPos(
                    canvas,
                    std::ptr::null_mut(),
                    0,
                    0,
                    rect.right,
                    rect.bottom,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            0
        }
        WM_APP_HISTORY_READY => {
            let state = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut State;
            if !state.is_null() {
                let state = &mut *state;

                if let Some(loader) = state.loader.as_ref() {
                    if let Ok(mut records) = loader.try_recv() {
                        // 第一批是 OpenCode（直接覆盖），第二批是文件来源（追加）
                        if state.records.is_empty() {
                            state.records = records;
                            state.loading = true;
                        } else {
                            state.records.append(&mut records);
                            state.loading = false;
                            state.loader = None;
                        }

                        recalc(state);

                        let canvas = canvas_of(hwnd);
                        if !canvas.is_null() {
                            start_animator(canvas);
                        }
                    }
                }
            }

            let canvas = canvas_of(hwnd);
            if !canvas.is_null() {
                InvalidateRect(canvas, std::ptr::null(), 0);
                UpdateWindow(canvas);
            }
            0
        }
        WM_DESTROY => {
            let state = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut State;
            if !state.is_null() {
                drop(Box::from_raw(state));
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            }
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn range_days(range: usize, today: i64) -> (i64, i64) {
    match range {
        0 => (today, today),
        1 => (today - 1, today - 1),
        2 => (today - 6, today),
        3 => (today - 29, today),
        _ => {
            // 全部：由调用方用最早一条记录覆盖
            (today - 29, today)
        }
    }
}

/// 来源名 → all_sources() 里的下标
fn source_slot(source: &str) -> Option<usize> {
    all_sources().iter().position(|name| *name == source)
}

/// 实际参与统计的来源：设置里开了 + 窗口里勾了。
fn effective_sources(state: &State) -> [bool; 6] {
    let mut out = [false; 6];
    for index in 0..6 {
        out[index] = state.available[index] && state.sources[index];
    }
    out
}

/// 勾选的来源列表（按 all_sources() 顺序）。一个都没勾时退回全选。
fn enabled_sources(state: &State) -> Vec<&'static str> {
    let all = all_sources();
    let active = effective_sources(state);
    let list: Vec<&'static str> = all
        .iter()
        .enumerate()
        .filter(|(index, _)| active[*index])
        .map(|(_, name)| *name)
        .collect();
    if list.is_empty() {
        // 设置里一个来源都没开：什么都不统计，别把没勾的又拉回来
        if state.available.iter().any(|on| *on) {
            all.iter()
                .enumerate()
                .filter(|(index, _)| state.available[*index])
                .map(|(_, name)| *name)
                .collect()
        } else {
            Vec::new()
        }
    } else {
        list
    }
}

/// 把没勾选的来源列清零（列顺序固定是 all_sources()，这样图例和配色不用动）
fn zero_disabled_columns(rows: &mut [Vec<i64>], sources: [bool; 6]) {
    if sources.iter().all(|on| *on) {
        return;
    }
    for row in rows {
        for (slot, value) in row.iter_mut().enumerate() {
            if !sources.get(slot).copied().unwrap_or(true) {
                *value = 0;
            }
        }
    }
}

fn recalc(state: &mut State) {
    let now = now_ms();
    let today = history::today(now);
    let (mut from, to) = range_days(state.range, today);

    let sources = enabled_sources(state);

    if state.range == 4 {
        from = state
            .records
            .iter()
            .filter(|record| sources.contains(&record.source))
            .map(|record| record.day)
            .min()
            .unwrap_or(today);
    }

    state.from_day = from;
    state.to_day = to;

    // 「今天 / 昨天」按小时看：横轴是 0-23 点
    let hourly = state.range <= 1;
    state.hourly = hourly;

    if hourly {
        let day = from;
        let hours = history::summarize_hours(&state.records, day, &sources);
        state.days = hours
            .iter()
            .map(|row| DailyRow {
                day: row.hour as i64,
                output: row.output,
                input: row.input,
                cache_read: row.cache_read,
                requests: row.requests,
                measured_output: row.measured_output,
                measured_ms: row.measured_ms,
                peak_speed: row.peak_speed,
                main_model: row.main_model.clone(),
            })
            .collect();

        // 列始终按 all_sources() 排，没勾的来源清零（图例/颜色不用跟着变）
        let mut rows = history::hourly_by_source(&state.records, day, &all_sources());
        zero_disabled_columns(&mut rows, effective_sources(state));
        state.stack = rows;
    } else {
        state.days = history::summarize_filtered(&state.records, from, to, &sources);
        // daily_by_source 是按「区间内每一天」返回的，而 days 只含「有记录的天」，
        // 直接按下标取会错位（柱子会全部落空），这里按日期重新对齐。
        let mut rows = history::daily_by_source(&state.records, from, to, &all_sources());
        zero_disabled_columns(&mut rows, effective_sources(state));
        state.stack = state
            .days
            .iter()
            .map(|day| {
                let index = (day.day - from).max(0) as usize;
                rows.get(index).cloned().unwrap_or_default()
            })
            .collect();
    }

    let target: Vec<f32> = state
        .days
        .iter()
        .map(|day| day.output as f32)
        .collect();

    // 过渡起点：按「同一天」从上一帧取值（AgentSpeed 的 HistoryBars.Blend 就是这么做的）。
    // 换区间时同一根柱子保持高度、只是重新排布，而不是全体从 0 长出来。
    // 小时的键用 day*24+hour，日视图用 day*24，两种模式不会互相污染。
    let slot_key = |index: usize, value: i64| -> i64 {
        if hourly {
            from * 24 + index as i64
        } else {
            value * 24
        }
    };
    let source_count = all_sources().len();
    state.from_stack = state
        .days
        .iter()
        .enumerate()
        .map(|(index, day)| {
            state
                .previous
                .get(&slot_key(index, day.day))
                .cloned()
                .unwrap_or_else(|| vec![0.0; source_count])
        })
        .collect();
    state.to_stack = state
        .stack
        .iter()
        .map(|row| row.iter().map(|value| *value as f32).collect())
        .collect();
    state.now_stack = state.from_stack.clone();
    state.previous = state
        .days
        .iter()
        .enumerate()
        .zip(state.to_stack.iter())
        .map(|((index, day), row)| (slot_key(index, day.day), row.clone()))
        .collect();

    state.from_heights = state.now_stack.iter().map(|row| row.iter().sum()).collect();
    state.to_heights = target;
    state.now_heights = state.from_heights.clone();

    // Y 轴最大值跟着一起弹，柱子和刻度不会各跳各的
    let target_max = state
        .days
        .iter()
        .map(|day| day.output)
        .max()
        .unwrap_or(0)
        .max(1) as f32;
    state.max_from = if state.max_now > 0.0 { state.max_now } else { target_max };
    state.max_to = target_max;
    state.max_now = state.max_from;

    state.spring = Spring::new(SPRING_RESPONSE, SPRING_DAMPING);
    state.animating = true;
    state.animation_elapsed = 0.0;
    state.last_tick = std::time::Instant::now();
}

unsafe extern "system" fn canvas_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        // Esc 关闭：焦点通常在 canvas 上（它铺满整个窗口），父窗口收不到
        WM_KEYDOWN => {
            if wparam as u32 == 0x1B {
                DestroyWindow(GetParent(hwnd));
            }
            0
        }
        // 系统切明暗主题：整套配色要重画
        WM_SETTINGCHANGE => {
            InvalidateRect(hwnd, std::ptr::null(), 0);
            0
        }
        WM_APP_HISTORY_ANIM => {
            let parent = GetParent(hwnd);
            let state = GetWindowLongPtrW(parent, GWLP_USERDATA) as *mut State;
            if !state.is_null() {
                let state = &mut *state;
                let now = std::time::Instant::now();
                let dt = now
                    .duration_since(state.last_tick)
                    .as_secs_f64()
                    .clamp(0.0, MAX_STEP);
                state.last_tick = now;
                state.animation_elapsed += dt;

                state.spring.step(1.0, dt);

                // 和 AgentSpeed 的 HistoryChart 一样：0.45s 到点、或者判定已到位，就收尾吸附
                if state.animation_elapsed >= SPRING_MAX_DURATION || state.spring.settled(1.0) {
                    state.now_heights = state.to_heights.clone();
                    state.now_stack = state.to_stack.clone();
                    state.max_now = state.max_to;
                    state.animating = false;
                    // 让投递线程自然退出
                    ANIM_GEN.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                    UpdateWindow(hwnd);
                    return 0;
                }

                // 柱子用原始 t（允许回弹），坐标轴最大值把 t 夹在 [0, 1.1]，别让刻度跟着过冲
                let t = state.spring.value as f32;
                let axis_t = t.clamp(0.0, 1.1);
                state.max_now = state.max_from + (state.max_to - state.max_from) * axis_t;
                // 逐日逐来源插值：换区间时同一根柱子按日期对齐，不会整体从 0 冒出来
                let mut rows = Vec::with_capacity(state.to_stack.len());
                for (index, to_row) in state.to_stack.iter().enumerate() {
                    let from_row = state.from_stack.get(index);
                    let mut row = Vec::with_capacity(to_row.len());
                    for (slot, to) in to_row.iter().enumerate() {
                        let from = from_row.and_then(|r| r.get(slot)).copied().unwrap_or(0.0);
                        row.push((from + (to - from) * t).max(0.0));
                    }
                    rows.push(row);
                }
                state.now_heights = rows.iter().map(|row| row.iter().sum()).collect();
                state.now_stack = rows;

                InvalidateRect(hwnd, std::ptr::null(), 0);
                UpdateWindow(hwnd);
            }
            0
        }
        WM_LBUTTONDOWN => {
            // 无边框窗口：右上角 × 关闭，标题栏空白处按住可以拖窗口
            let x = (lparam as i32) & 0xFFFF;
            let y = ((lparam as i32) >> 16) & 0xFFFF;
            let parent = GetParent(hwnd);
            let state = GetWindowLongPtrW(parent, GWLP_USERDATA) as *mut State;
            if !state.is_null() {
                let state = &mut *state;
                let m = state.minimize_rect;
                if x >= m.left && x <= m.right && y >= m.top && y <= m.bottom {
                    ShowWindow(parent, SW_MINIMIZE);
                    return 0;
                }

                let c = state.close_rect;
                if x >= c.left && x <= c.right && y >= c.top && y <= c.bottom {
                    DestroyWindow(parent);
                    return 0;
                }

                let on_chip = state
                    .pill_rects
                    .iter()
                    .chain(state.source_rects.iter().map(|(_, rect)| rect))
                    .any(|r| x >= r.left && x <= r.right && y >= r.top && y <= r.bottom);
                if y < crate::ui::s(70.0, ui_scale()) && !on_chip {
                    ReleaseCapture();
                    SendMessageW(parent, WM_NCLBUTTONDOWN, HTCAPTION as WPARAM, 0);
                    return 0;
                }

                // 明细表右侧滚动条：按下即跳，之后跟着拖
                if let Some(bar) = state.table_bar {
                    let hit = bar.hit(ui_scale());
                    if x >= hit.left && x <= hit.right && y >= hit.top && y <= hit.bottom {
                        state.table_drag = true;
                        SetCapture(hwnd);
                        state.scroll = bar.scroll_at(y);
                        InvalidateRect(hwnd, std::ptr::null(), 0);
                        return 0;
                    }
                }
            }
            0
        }
        WM_LBUTTONUP => {
            let x = (lparam as i32) & 0xFFFF;
            let y = ((lparam as i32) >> 16) & 0xFFFF;
            let parent = GetParent(hwnd);
            let state = GetWindowLongPtrW(parent, GWLP_USERDATA) as *mut State;
            if !state.is_null() {
                let state = &mut *state;

                // 松开表格滚动条：结束拖动
                if state.table_drag {
                    state.table_drag = false;
                    ReleaseCapture();
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                    return 0;
                }

                for (slot, rect) in state.source_rects.clone() {
                    if x >= rect.left && x <= rect.right && y >= rect.top && y <= rect.bottom {
                        // slot 0 = 「全部」：把设置里开着的来源一次全选上
                        if slot == 0 {
                            for (index, on) in state.available.iter().enumerate() {
                                if *on {
                                    state.sources[index] = true;
                                }
                            }
                            save_prefs(state.range, state.sources);
                            recalc(state);
                            start_animator(hwnd);
                        } else {
                            let index = slot - 1;
                            state.sources[index] = !state.sources[index];
                            // 设置里开着的来源至少留一个
                            let any = state
                                .available
                                .iter()
                                .enumerate()
                                .any(|(index, on)| *on && state.sources[index]);
                            if !any {
                                for (index, on) in state.available.iter().enumerate() {
                                    if *on {
                                        state.sources[index] = true;
                                    }
                                }
                            }
                            save_prefs(state.range, state.sources);
                            recalc(state);
                            start_animator(hwnd);
                        }
                        InvalidateRect(hwnd, std::ptr::null(), 0);
                        return 0;
                    }
                }

                for (index, rect) in state.pill_rects.iter().enumerate() {
                    if x >= rect.left && x <= rect.right && y >= rect.top && y <= rect.bottom {
                        if state.range != index {
                            state.range = index;
                            save_prefs(state.range, state.sources);
                            recalc(state);
                            start_animator(hwnd);
                        }
                        InvalidateRect(hwnd, std::ptr::null(), 0);
                        break;
                    }
                }
            }
            0
        }
        WM_MOUSEMOVE => {
            let x = (lparam as i32) & 0xFFFF;
            let y = ((lparam as i32) >> 16) & 0xFFFF;
            let parent = GetParent(hwnd);
            let state = GetWindowLongPtrW(parent, GWLP_USERDATA) as *mut State;
            if !state.is_null() {
                let state = &mut *state;

                // 正在拖表格滚动条：只更新滚动位置
                if state.table_drag {
                    if let Some(bar) = state.table_bar {
                        let next = bar.scroll_at(y);
                        if next != state.scroll {
                            state.scroll = next;
                            InvalidateRect(hwnd, std::ptr::null(), 0);
                        }
                    }
                    return 0;
                }

                let plot = state.plot;
                let count = state.days.len();
                let hover = if count > 0
                    && x >= plot.left
                    && x <= plot.right
                    && y >= plot.top - (plot.bottom - plot.top) / 3
                    && y <= plot.bottom + (plot.bottom - plot.top) / 6
                {
                    let slot = (plot.right - plot.left) as f32 / count as f32;
                    let index = (((x - plot.left) as f32) / slot.max(1.0)) as usize;
                    Some(index.min(count - 1))
                } else {
                    None
                };

                if hover != state.hover {
                    state.hover = hover;
                    let chart = state.chart_rect;
                    if chart_ready(&chart) {
                        InvalidateRect(hwnd, &chart, 0);
                        UpdateWindow(hwnd);
                    }
                }
            }
            0
        }
        WM_MOUSEWHEEL => {
            let parent = GetParent(hwnd);
            let state = GetWindowLongPtrW(parent, GWLP_USERDATA) as *mut State;
            if !state.is_null() {
                let state = &mut *state;
                let delta = ((wparam >> 16) as i16) as i32;
                if delta < 0 {
                    state.scroll += 1;
                } else if state.scroll > 0 {
                    state.scroll -= 1;
                }
                InvalidateRect(hwnd, std::ptr::null(), 0);
            }
            0
        }
        WM_ERASEBKGND => 1,
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let hdc = BeginPaint(hwnd, &mut ps);
            paint(hwnd, hdc, &ps);
            EndPaint(hwnd, &mut ps);
            0
        }
        // 离屏渲染（NST_HISTORY_PREVIEW）：和真实绘制走同一条路径。
        // paint() 最后按 ps.rcPaint 做 BitBlt，所以这里必须把脏区设成整个客户区，
        // 否则离屏那张图是空白的。
        WM_PRINTCLIENT => {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let mut client: RECT = std::mem::zeroed();
            GetClientRect(hwnd, &mut client);
            ps.rcPaint = client;
            paint(hwnd, wparam as HDC, &mut ps);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

// ---------------------------------------------------------------- 绘制

use std::cell::RefCell;
use std::collections::HashMap;

/// 复用的后台 DIB（避免每帧 CreateDIBSection 5 MB）
struct BackBuffer {
    dc: HDC,
    bitmap: HBITMAP,
    old: HGDIOBJ,
    width: i32,
    height: i32,
}

thread_local! {
    static BACK: RefCell<Option<BackBuffer>> = RefCell::new(None);
    static FONTS: RefCell<HashMap<(i32, i32), HFONT>> = RefCell::new(HashMap::new());
}

/// 字体缓存：每帧现建现删 HFONT 是这窗口最贵的操作之一
fn font(points: f32, weight: i32) -> HFONT {
    let key = ((points * 100.0).round() as i32, weight);
    FONTS.with(|cache| {
        if let Some(handle) = cache.borrow().get(&key) {
            return *handle;
        }
        let handle = make_font(points, weight);
        cache.borrow_mut().insert(key, handle);
        handle
    })
}

thread_local! {
    /// 「今天」柱子的斜纹画刷（按颜色缓存）
    static HATCH: RefCell<std::collections::HashMap<u32, HBRUSH>> =
        RefCell::new(std::collections::HashMap::new());
}

/// 6×6 的斜纹图案：淡色底 + 一道斜线，表示当天数据还在涨
unsafe fn hatch_brush(color: u32) -> HBRUSH {
    HATCH.with(|cell| {
        if let Some(handle) = cell.borrow().get(&color) {
            return *handle;
        }

        // 鼠标那块屏的缩放（打开时定下来）
        let scale = crate::screen_scale();
        let size = (6.0 * scale).round().max(6.0) as i32;

        let screen = GetDC(std::ptr::null_mut());
        let dc = CreateCompatibleDC(screen);
        let mut info: BITMAPINFO = std::mem::zeroed();
        info.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
        info.bmiHeader.biWidth = size;
        info.bmiHeader.biHeight = -size;
        info.bmiHeader.biPlanes = 1;
        info.bmiHeader.biBitCount = 32;
        info.bmiHeader.biCompression = 0;
        let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
        let dib = CreateDIBSection(screen, &info, 0, &mut bits, std::ptr::null_mut(), 0);
        ReleaseDC(std::ptr::null_mut(), screen);
        if dib.is_null() || dc.is_null() {
            return std::ptr::null_mut();
        }

        let old = SelectObject(dc, dib as HGDIOBJ);
        let tint = CreateSolidBrush(mix_white(color, 0.62));
        let rect = RECT {
            left: 0,
            top: 0,
            right: size,
            bottom: size,
        };
        FillRect(dc, &rect, tint);
        DeleteObject(tint as *mut _);

        let pen = CreatePen(0, (1.4 * scale).round().max(1.0) as i32, mix_white(color, 0.05));
        let old_pen = SelectObject(dc, pen as HGDIOBJ);
        MoveToEx(dc, -size / 6, size + size / 6, std::ptr::null_mut());
        LineTo(dc, size + size / 6, -size / 6);
        SelectObject(dc, old_pen);
        DeleteObject(pen as *mut _);
        SelectObject(dc, old);
        DeleteDC(dc);

        let brush = CreatePatternBrush(dib);
        DeleteObject(dib as *mut _);
        cell.borrow_mut().insert(color, brush);
        brush
    })
}

fn back_buffer(width: i32, height: i32) -> Option<HDC> {
    BACK.with(|cell| {
        let mut slot = cell.borrow_mut();
        let resize = match slot.as_ref() {
            Some(buffer) => buffer.width != width || buffer.height != height,
            None => true,
        };
        if resize {
            if let Some(old) = slot.take() {
                unsafe {
                    SelectObject(old.dc, old.old);
                    DeleteObject(old.bitmap as *mut _);
                    DeleteDC(old.dc);
                }
            }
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
                let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
                let bitmap = CreateDIBSection(screen, &info, 0, &mut bits, std::ptr::null_mut(), 0);
                ReleaseDC(std::ptr::null_mut(), screen);
                if bitmap.is_null() || dc.is_null() {
                    return None;
                }
                let old = SelectObject(dc, bitmap as HGDIOBJ);
                *slot = Some(BackBuffer {
                    dc,
                    bitmap,
                    old,
                    width,
                    height,
                });
            }
        }
        slot.as_ref().map(|buffer| buffer.dc)
    })
}


fn series_color(source: &str) -> u32 {
    let base = match source {
        "opencode" => 0x00F6_823B,   // #3B82F6
        "dsh" => 0x00F6_5C8B,        // #8B5CF6
        "workbuddy" => 0x000B_9EF5,  // #F59E0B
        "claude" => 0x004E_8CC4,     // #C48C4E（Claude 的暖橙棕）
        "codex" => 0x00A0_A0A0,      // 灰
        _ => 0x0081_B910,            // #10B981
    };
    // 深色底上把系列色提亮一点，否则紫/蓝在 #1B1C1E 上发闷
    if crate::theme::is_dark() {
        mix_white(base, 0.18)
    } else {
        base
    }
}

/// 把颜色往白色方向混，模拟「同色按不透明度叠在白卡片上」
fn mix_white(color: u32, amount: f32) -> u32 {
    let t = amount.clamp(0.0, 1.0);
    let mix = |shift: u32| {
        let value = ((color >> shift) & 0xFF) as f32;
        ((value + (255.0 - value) * t).round() as u32) & 0xFF
    };
    mix(0) | (mix(8) << 8) | (mix(16) << 16)
}

fn thousands(value: i64) -> String {
    let text = value.to_string();
    let mut out = String::new();
    let bytes = text.as_bytes();
    for (index, ch) in bytes.iter().enumerate() {
        if index > 0 && (bytes.len() - index) % 3 == 0 {
            out.push(',');
        }
        out.push(*ch as char);
    }
    out
}

struct Painter {
    ui: crate::theme::Ui,
    dc: HDC,
    width: i32,
    height: i32,
    scale: f32,
    /// GDI+ 画布：圆角 / 斜线走它才有抗锯齿（建不出来就退回 GDI 硬边）
    aa: Option<crate::aa::Canvas>,
}

impl Painter {
    fn s(&self, value: f32) -> i32 {
        (value * self.scale).round() as i32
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
        windows_sys::Win32::Graphics::Gdi::RoundRect(
            self.dc,
            left,
            top,
            right,
            bottom,
            radius,
            radius,
        );
        SelectObject(self.dc, old_pen);
        SelectObject(self.dc, old_brush);
        DeleteObject(pen as *mut _);
        DeleteObject(brush as *mut _);
    }

    unsafe fn dashed(&self, x1: i32, y1: i32, x2: i32, y2: i32, color: u32) {
        let pen = CreatePen(2, 1, color); // PS_DOT
        let old = SelectObject(self.dc, pen as HGDIOBJ);
        MoveToEx(self.dc, x1, y1, std::ptr::null_mut());
        LineTo(self.dc, x2, y2);
        SelectObject(self.dc, old);
        DeleteObject(pen as *mut _);
    }

    unsafe fn solid_line(&self, x1: i32, y1: i32, x2: i32, y2: i32, color: u32) {
        if let Some(aa) = &self.aa {
            aa.line(x1, y1, x2, y2, color, 1);
            return;
        }
        let pen = CreatePen(0, 1, color);
        let old = SelectObject(self.dc, pen as HGDIOBJ);
        MoveToEx(self.dc, x1, y1, std::ptr::null_mut());
        LineTo(self.dc, x2, y2);
        SelectObject(self.dc, old);
        DeleteObject(pen as *mut _);
    }

    /// 竖向渐变：自上而下逐渐变淡（模拟同色 62% 不透明度叠在白卡片上）
    unsafe fn vertical_fade(&self, left: i32, top: i32, right: i32, bottom: i32, color: u32) {
        let height = bottom - top;
        if height <= 0 || right <= left {
            return;
        }
        const STEPS: i32 = 10;
        for step in 0..STEPS {
            let y0 = top + height * step / STEPS;
            let y1 = top + height * (step + 1) / STEPS;
            if y1 <= y0 {
                continue;
            }
            let t = (step + 1) as f32 / STEPS as f32;
            self.fill(left, y0, right, y1, mix_white(color, 0.38 * t));
        }
    }

    unsafe fn fill_brush(&self, left: i32, top: i32, right: i32, bottom: i32, brush: HBRUSH) {
        let rect = RECT {
            left,
            top,
            right,
            bottom,
        };
        FillRect(self.dc, &rect, brush);
    }

    unsafe fn dot(&self, cx: i32, cy: i32, radius: i32, color: u32) {
        let brush = CreateSolidBrush(color);
        let pen = CreatePen(0, 1, color);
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
        points: f32,
        weight: i32,
        color: u32,
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
        align: u32,
    ) {
        let handle = font(points, weight);
        let old = SelectObject(self.dc, handle as HGDIOBJ);
        SetBkMode(self.dc, 1);
        SetTextColor(self.dc, color);
        let mut rect = RECT {
            left,
            top,
            right,
            bottom,
        };
        let wide_text = wide(text);
        DrawTextW(
            self.dc,
            wide_text.as_ptr(),
            (wide_text.len() - 1) as i32,
            &mut rect,
            align | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
        );
        SelectObject(self.dc, old);
    }

    unsafe fn text_width(&self, text: &str, points: f32, weight: i32) -> i32 {
        let handle = font(points, weight);
        let old = SelectObject(self.dc, handle as HGDIOBJ);
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        let wide_text = wide(text);
        DrawTextW(
            self.dc,
            wide_text.as_ptr(),
            (wide_text.len() - 1) as i32,
            &mut rect,
            DT_CALCRECT | DT_SINGLELINE | DT_NOPREFIX,
        );
        SelectObject(self.dc, old);
        rect.right - rect.left
    }
}

fn make_font(points: f32, weight: i32) -> HFONT {
    let height = -((points * ui_scale() * 96.0 / 72.0).round() as i32);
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

/// 版式：整页和「只重画图表」两条路径共用
struct Layout {
    pad: i32,
    row_top: i32,
    chips_h: i32,
    /// 来源组所在行（窄窗口时换到第二行）
    source_top: i32,
    /// 两组胶囊是否分了两行
    wrap: bool,
    cards_top: i32,
    cards_h: i32,
    chart_top: i32,
    chart_bottom: i32,
    table_top: i32,
    table_bottom: i32,
}

/// 把轴上限凑成 1/2/2.5/5 × 10ⁿ 的整数刻度，返回 (轴上限, 单格步长)
/// 柱状图里一根柱子占的位置：槽宽、柱宽、圆角。
///
/// 抽出来是为了能测：柱子算窄了会看不清、算宽了会互相压住，
/// 而这类错误只有"看图表"才能发现，很费眼睛。
struct BarMetrics {
    slot: f32,
    bar_width: f32,
    radius: i32,
}

fn bar_metrics(plot_width: i32, count: usize, _plot_left: i32) -> BarMetrics {
    let slot = plot_width as f32 / count.max(1) as f32;
    let bar_width = (slot * 0.58).clamp(4.0, 40.0);
    let radius = (bar_width * 0.28).clamp(2.0, 8.0) as i32;
    BarMetrics {
        slot,
        bar_width,
        radius,
    }
}

/// 第 index 根柱子的左右边界（像素对齐，避免 1px 的边糊掉）
fn bar_edges(plot_left: i32, index: usize, metrics: &BarMetrics) -> (i32, i32) {
    let slot_left = plot_left as f32 + metrics.slot * index as f32;
    let left = (slot_left + (metrics.slot - metrics.bar_width) / 2.0).round() as i32;
    let right = (slot_left + (metrics.slot + metrics.bar_width) / 2.0).round() as i32;
    (left, right)
}

fn nice_axis(max: f32, intervals: i32) -> (f64, f64) {
    let raw = (max / intervals as f32).max(1.0) as f64;
    let magnitude = 10f64.powf(raw.log10().floor());
    let normalized = raw / magnitude;
    let factor = if normalized <= 1.0 {
        1.0
    } else if normalized <= 2.0 {
        2.0
    } else if normalized <= 2.5 {
        2.5
    } else if normalized <= 5.0 {
        5.0
    } else {
        10.0
    };
    let step = factor * magnitude;
    (step * intervals as f64, step)
}


fn chart_ready(rect: &RECT) -> bool {
    rect.right > rect.left && rect.bottom > rect.top
}

/// 两组胶囊各自的宽度（含组内间距和「来源」小标题）：布局和绘制共用
/// 历史窗口里真正要画的来源胶囊：设置里关掉的不出现（下标 0 = 「全部」）
fn visible_source_labels(available: &[bool; 6]) -> Vec<&'static str> {
    let mut labels = vec![SOURCE_LABELS[0]];
    for (index, label) in SOURCE_LABELS.iter().enumerate().skip(1) {
        if available.get(index - 1).copied().unwrap_or(false) {
            labels.push(*label);
        }
    }
    labels
}

unsafe fn chip_widths(p: &Painter, available: &[bool; 6]) -> (i32, i32) {
    let chip_pad = p.s(14.0);
    let gap = p.s(4.0);

    let mut range = 0;
    for label in RANGE_LABELS {
        range += p.text_width(label, 8.5, 500) + chip_pad * 2;
    }
    range += gap * (RANGE_LABELS.len() as i32 - 1);

    let mut source = p.text_width("来源", 8.5, 400) + p.s(14.0) + p.s(16.0);
    let visible = visible_source_labels(available);
    for (index, label) in visible.iter().enumerate() {
        source += p.text_width(label, 8.5, 500) + p.s(26.0);
        if index > 0 {
            source += p.s(10.0);
        }
    }
    source += gap * (visible.len() as i32 - 1);

    (range, source)
}

fn layout(p: &Painter, available: &[bool; 6]) -> Layout {
    let pad = p.s(26.0);
    let row_top = p.s(86.0);
    let chips_h = p.s(30.0);

    // 窗口窄（1366×768 @125% 这种）时两组胶囊挤不进一行：来源组挪到第二行，
    // 以前是右对齐硬摆，两组的字会直接叠在一起
    let (range_w, source_w) = unsafe { chip_widths(p, available) };
    let wrap = range_w + source_w > p.width - pad * 2;
    let source_top = row_top + if wrap { p.s(32.0) } else { 0 };

    // 换行时卡片要整体下移，给第二行胶囊留出位置
    let cards_top = if wrap {
        source_top + chips_h + p.s(10.0)
    } else {
        p.s(130.0)
    };
    let cards_h = p.s(92.0);
    let chart_top = cards_top + p.s(108.0);

    // 窗口矮的时候优先压图表，别把下面的明细表挤没（小屏 / 高缩放）
    let table_min = p.s(150.0);
    let chart_h = (p.height - p.s(16.0) - chart_top - p.s(16.0) - table_min)
        .clamp(p.s(96.0), p.s(250.0));
    let chart_bottom = chart_top + chart_h;
    let table_top = chart_bottom + p.s(16.0);
    Layout {
        pad,
        row_top,
        chips_h,
        source_top,
        wrap,
        cards_top,
        cards_h,
        chart_top,
        chart_bottom,
        table_top,
        table_bottom: p.height - p.s(16.0),
    }
}

unsafe fn draw_chip(
    p: &Painter,
    rect: RECT,
    label: &str,
    active: bool,
    accent: Option<u32>,
    on: bool,
) {
    if active {
        p.round(
            rect.left,
            rect.top,
            rect.right,
            rect.bottom,
            (rect.bottom - rect.top) / 2,
            p.ui.dark,
            p.ui.dark,
        );
    }

    // 三档：实心胶囊（选中的档位/全部）> 勾选 > 未勾选
    let color = if active {
        0x00FF_FFFF
    } else if on {
        p.ui.text
    } else {
        p.ui.text3
    };
    if let Some(dot_color) = accent {
        let cx = rect.left + p.s(12.0);
        let cy = (rect.top + rect.bottom) / 2;
        let dot = if active {
            0x00FF_FFFF
        } else if on {
            dot_color
        } else {
            mix_white(dot_color, 0.45)
        };
        p.dot(cx, cy, p.s(3.0), dot);
    }
    p.text(
        label,
        8.5,
        if active { 600 } else { 400 },
        color,
        rect.left,
        rect.top,
        rect.right,
        rect.bottom + 1,
        DT_CENTER,
    );
}

/// 整页绘制（数据变化、尺寸变化、露出时用）
unsafe fn draw_all(p: &Painter, state: &mut State) {
    let l = layout(p, &state.available);
    p.fill(0, 0, p.width, p.height, p.ui.bg);

    // ---- 标题
    p.text(
        "用量历史",
        17.0,
        700,
        p.ui.text,
        l.pad,
        p.s(18.0),
        p.width - l.pad,
        p.s(48.0),
        DT_LEFT,
    );

    // 右上角关闭 ×
    let close_size = p.s(28.0);
    state.close_rect = RECT {
        left: p.width - l.pad - close_size,
        top: p.s(12.0),
        right: p.width - l.pad,
        bottom: p.s(12.0) + close_size,
    };
    state.minimize_rect = RECT {
        left: state.close_rect.left - p.s(4.0) - close_size,
        top: state.close_rect.top,
        right: state.close_rect.left - p.s(4.0),
        bottom: state.close_rect.bottom,
    };
    {
        let c = state.close_rect;
        let cx = (c.left + c.right) / 2;
        let cy = (c.top + c.bottom) / 2;
        let arm = p.s(5.0);
        p.solid_line(cx - arm, cy - arm, cx + arm, cy + arm, p.ui.text3);
        p.solid_line(cx - arm, cy + arm, cx + arm, cy - arm, p.ui.text3);
    }
    {
        // 最小化：一条横线，和系统窗口按钮同一套符号
        let m = state.minimize_rect;
        let mx = (m.left + m.right) / 2;
        let my = (m.top + m.bottom) / 2;
        let arm = p.s(6.0);
        p.solid_line(mx - arm, my, mx + arm, my, p.ui.text3);
    }

    let subtitle = if state.loading {
        "正在读取…".to_string()
    } else {
        let active = effective_sources(state);
        let count = if active.iter().all(|on| *on) {
            thousands(state.records.len() as i64)
        } else {
            thousands(
                state
                    .records
                    .iter()
                    .filter(|record| {
                        active[source_slot(record.source).unwrap_or(0)]
                            && record.day >= state.from_day
                            && record.day <= state.to_day
                    })
                    .count() as i64,
            )
        };
        if state.from_day == state.to_day {
            format!("{}   ·   {} 条记录", format_day(state.from_day), count)
        } else {
            format!(
                "{} – {}   ·   {} 条记录",
                format_day(state.from_day),
                format_day(state.to_day),
                count
            )
        }
    };
    p.text(
        &subtitle,
        8.5,
        400,
        p.ui.text3,
        l.pad,
        p.s(50.0),
        p.width - l.pad,
        p.s(70.0),
        DT_LEFT,
    );

    // ---- 区间：分段控件
    state.pill_rects.clear();
    let chip_pad = p.s(14.0);
    let gap = p.s(4.0);
    let mut widths = [0_i32; 5];
    let mut total = 0;
    for (index, label) in RANGE_LABELS.iter().enumerate() {
        widths[index] = p.text_width(label, 8.5, 500) + chip_pad * 2;
        total += widths[index];
    }
    total += gap * (RANGE_LABELS.len() as i32 - 1);

    let group = RECT {
        left: l.pad,
        top: l.row_top - p.s(3.0),
        right: l.pad + total + p.s(6.0),
        bottom: l.row_top + l.chips_h + p.s(3.0),
    };
    p.round(
        group.left,
        group.top,
        group.right,
        group.bottom,
        (group.bottom - group.top) / 2,
        p.ui.chip,
        p.ui.chip,
    );

    let mut x = group.left + p.s(3.0);
    for (index, label) in RANGE_LABELS.iter().enumerate() {
        let rect = RECT {
            left: x,
            top: l.row_top,
            right: x + widths[index],
            bottom: l.row_top + l.chips_h,
        };
        draw_chip(p, rect, label, index == state.range, None, true);
        state.pill_rects.push(rect);
        x += widths[index] + gap;
    }

    // ---- 来源：右侧轻量按钮（窄窗口时换到第二行，从左边排）
    state.source_rects.clear();
    // 设置里没勾的来源直接不画（下标 0 = 「全部」，其余是来源下标 + 1）
    let mut visible: Vec<(usize, &'static str)> = vec![(0, SOURCE_LABELS[0])];
    for (index, label) in SOURCE_LABELS.iter().enumerate().skip(1) {
        if state.available.get(index - 1).copied().unwrap_or(false) {
            visible.push((index, *label));
        }
    }
    let labels = visible;
    let mut widths = vec![0_i32; labels.len()];
    let mut total = 0;
    for (index, (_, label)) in labels.iter().enumerate() {
        widths[index] = p.text_width(label, 8.5, 500) + p.s(26.0) + if index == 0 { 0 } else { p.s(10.0) };
        total += widths[index];
    }
    total += gap * (labels.len() as i32 - 1);
    let label_width = p.text_width("来源", 8.5, 400) + p.s(14.0);
    let mut sx = if l.wrap {
        l.pad + label_width
    } else {
        p.width - l.pad - total - label_width - p.s(16.0)
    };
    p.text(
        "来源",
        8.5,
        400,
        p.ui.text3,
        if l.wrap { l.pad } else { sx - label_width },
        l.source_top,
        if l.wrap { sx - p.s(8.0) } else { sx - p.s(12.0) },
        l.source_top + l.chips_h,
        DT_RIGHT,
    );

    for (index, (slot, label)) in labels.iter().enumerate() {
        let rect = RECT {
            left: sx,
            top: l.source_top,
            right: sx + widths[index],
            bottom: l.source_top + l.chips_h,
        };
        let accent = if *slot == 0 {
            None
        } else {
            Some(series_color(all_sources()[slot - 1]))
        };
        // 0 = 「全部」：可用来源全开时高亮；其余是单路开关
        let all_on = state
            .available
            .iter()
            .enumerate()
            .all(|(index, on)| !*on || state.sources[index]);
        let (active, on) = if *slot == 0 {
            (all_on, all_on)
        } else {
            (false, state.sources[slot - 1])
        };
        draw_chip(p, rect, label, active, accent, on);
        state.source_rects.push((*slot, rect));
        sx += widths[index] + gap;
    }

    // ---- 卡片
    let gap_card = p.s(14.0);
    let card_w = (p.width - l.pad * 2 - gap_card * 3) / 4;

    let total_output: i64 = state.days.iter().map(|day| day.output).sum();
    let total_input: i64 = state.days.iter().map(|day| day.input).sum();
    let total_cache: i64 = state.days.iter().map(|day| day.cache_read).sum();
    let total_requests: i64 = state.days.iter().map(|day| day.requests).sum();
    let measured_output: i64 = state.days.iter().map(|day| day.measured_output).sum();
    let measured_ms: i64 = state.days.iter().map(|day| day.measured_ms).sum();
    let speed = if measured_ms > 0 {
        measured_output as f64 * 1000.0 / measured_ms as f64
    } else {
        0.0
    };
    let days_count = state.days.len().max(1) as i64;

    // 缓存命中率 = 命中的输入 token / 全部输入 token（输入里已经含缓存部分）
    let hit_rate = if total_input > 0 {
        total_cache as f64 * 100.0 / total_input as f64
    } else {
        0.0
    };

    let per = if state.hourly { "时均" } else { "日均" };
    let cards: [(&str, String, String, u32); 4] = [
        (
            "输出 tokens",
            history::format_tokens(total_output),
            format!("{per} {}", history::format_tokens(total_output / days_count)),
            series_color("opencode"),
        ),
        (
            "输入 tokens",
            history::format_tokens(total_input),
            if total_output > 0 {
                format!("输入 / 输出 {}×", total_input / total_output.max(1))
            } else {
                "含缓存".to_string()
            },
            series_color("workbuddyAi"),
        ),
        (
            "请求数",
            thousands(total_requests),
            if total_requests > 0 {
                format!(
                    "{per} {} · 命中 {:.2}%",
                    thousands(total_requests / days_count),
                    hit_rate
                )
            } else {
                format!("{per} {}", thousands(total_requests / days_count))
            },
            series_color("dsh"),
        ),
        (
            "平均速度",
            if speed > 0.0 {
                format!("{speed:.1} t/s")
            } else {
                "—".to_string()
            },
            "按生成中的请求估算".to_string(),
            series_color("workbuddy"),
        ),
    ];

    for (index, (title, value, caption, accent)) in cards.iter().enumerate() {
        let left = l.pad + (card_w + gap_card) * index as i32;
        p.round(
            left,
            l.cards_top,
            left + card_w,
            l.cards_top + l.cards_h,
            p.s(14.0),
            p.ui.surface,
            p.ui.border,
        );

        let dot_y = l.cards_top + p.s(22.0);
        p.dot(left + p.s(16.0), dot_y, p.s(3.5), *accent);
        p.text(
            title,
            8.5,
            400,
            p.ui.text2,
            left + p.s(26.0),
            dot_y - p.s(10.0),
            left + card_w - p.s(14.0),
            dot_y + p.s(10.0),
            DT_LEFT,
        );
        p.text(
            value,
            17.5,
            700,
            p.ui.text,
            left + p.s(15.0),
            l.cards_top + p.s(32.0),
            left + card_w - p.s(12.0),
            l.cards_top + p.s(66.0),
            DT_LEFT,
        );
        p.text(
            caption,
            8.0,
            400,
            p.ui.text3,
            left + p.s(16.0),
            l.cards_top + p.s(64.0),
            left + card_w - p.s(12.0),
            l.cards_top + p.s(84.0),
            DT_LEFT,
        );
    }

    draw_chart(p, state);
    draw_table(p, state, &l);
}

/// 只重画图表卡片（动画期间用，其它区域保持不动）
unsafe fn draw_chart(p: &Painter, state: &mut State) {
    let l = layout(p, &state.available);
    state.chart_rect = RECT {
        left: l.pad,
        top: l.chart_top,
        right: p.width - l.pad,
        bottom: l.chart_bottom,
    };

    p.round(
        l.pad,
        l.chart_top,
        p.width - l.pad,
        l.chart_bottom,
        p.s(14.0),
        p.ui.surface,
        p.ui.border,
    );

    p.text(
        if state.hourly { "每小时输出" } else { "每日输出" },
        9.5,
        600,
        p.ui.text,
        l.pad + p.s(18.0),
        l.chart_top + p.s(10.0),
        l.pad + p.s(200.0),
        l.chart_top + p.s(32.0),
        DT_LEFT,
    );

    // 图例
    let chart_title = if state.hourly { "每小时输出" } else { "每日输出" };
    let mut legend_x = l.pad + p.s(18.0) + p.text_width(chart_title, 9.5, 600) + p.s(18.0);
    let legend_limit = p.width - l.pad - p.s(18.0);
    let sources = all_sources();
    for source in sources {
        let index = sources.iter().position(|item| *item == source).unwrap_or(0);
        let has = state
            .stack
            .iter()
            .any(|row| row.get(index).copied().unwrap_or(0) > 0);
        if !has {
            continue;
        }
        let name = source_name(source);
        let item_width = p.text_width(name, 8.0, 400) + p.s(28.0);
        // 来源变多后一行可能放不下：放不下就不再画，别糊到图表外面
        if legend_x + item_width > legend_limit {
            break;
        }
        p.dot(
            legend_x + p.s(4.0),
            l.chart_top + p.s(21.0),
            p.s(3.5),
            series_color(source),
        );
        p.text(
            name,
            8.0,
            400,
            p.ui.text2,
            legend_x + p.s(12.0),
            l.chart_top + p.s(10.0),
            legend_x + p.s(140.0),
            l.chart_top + p.s(32.0),
            DT_LEFT,
        );
        legend_x += p.text_width(name, 8.0, 400) + p.s(28.0);
    }

    let plot_left = l.pad + p.s(54.0);
    let plot_right = p.width - l.pad - p.s(18.0);
    let plot_top = l.chart_top + p.s(46.0);
    let plot_bottom = l.chart_bottom - p.s(30.0);
    let plot_height = (plot_bottom - plot_top).max(10);
    let plot_width = (plot_right - plot_left).max(10);

    state.plot = RECT {
        left: plot_left,
        top: plot_top,
        right: plot_right,
        bottom: plot_bottom,
    };

    // 悬停：整列浅色高亮带（画在柱子下层）
    let bar_count = state.days.len();
    let bar_slot = plot_width as f32 / bar_count.max(1) as f32;
    if let Some(index) = state.hover {
        if index < bar_count {
            let width = (bar_slot * 0.9).max(8.0);
            let cx = plot_left as f32 + bar_slot * (index as f32 + 0.5);
            p.round(
                (cx - width / 2.0) as i32,
                plot_top - p.s(4.0),
                (cx + width / 2.0) as i32,
                plot_bottom + p.s(4.0),
                p.s(6.0),
                p.ui.row_tint,
                p.ui.row_tint,
            );
        }
    }

    // 轴上限取「好看的」整数刻度（1/2/2.5/5 × 10ⁿ），柱子按它缩放。
    // 图表被压矮时少画两条刻度线，不然 Y 轴数字自己先叠在一起
    let ticks = ((plot_height / p.s(46.0)).clamp(1, 3)) as i32;
    let (axis_max, tick_step) = nice_axis(state.max_now.max(1.0), ticks);

    // 网格 + 刻度
    for step in 0..=ticks {
        let y = plot_bottom - plot_height * step / ticks;
        p.dashed(plot_left, y, plot_right, y, p.ui.border);
        let value = (tick_step * step as f64) as i64;
        let label = if value == 0 {
            "0".to_string()
        } else {
            history::format_tokens(value)
        };
        p.text(
            &label,
            7.5,
            400,
            p.ui.text3,
            l.pad,
            y - p.s(9.0),
            plot_left - p.s(10.0),
            y + p.s(9.0),
            DT_RIGHT,
        );
    }

    let count = state.days.len();
    if count == 0 {
        return;
    }

    let max_output = axis_max as f32;
    let metrics = bar_metrics(plot_width, count, plot_left);
    let slot = metrics.slot;
    let radius = metrics.radius;

    for index in 0..state.days.len() {
        let Some(row) = state.now_stack.get(index) else {
            continue;
        };
        let total: f32 = row.iter().sum();
        if total <= 0.5 {
            continue;
        }


        let single = row.iter().filter(|value| **value > 0.0).count() == 1;
        // 堆叠时只有最上面那一段带圆角：找出最高的一段（从下往上画，最后画的就是它）
        let top_slot = (0..row.len())
            .rev()
            .find(|slot| row.get(*slot).copied().unwrap_or(0.0) > 0.0);
        // 像素对齐，1px 的边不会糊
        let (left, right) = bar_edges(plot_left, index, &metrics);
        let mut bottom = plot_bottom as f32;

        for (slot_index, source) in sources.iter().enumerate() {
            let value = row.get(slot_index).copied().unwrap_or(0.0);
            if value <= 0.0 {
                continue;
            }

            // 段高直接按数值换算，和整根柱子的高度一致（逐来源过渡）
            let segment = plot_height as f32 * value / max_output;
            bottom -= segment;
            if segment < 1.0 {
                continue;
            }

            let color = series_color(source);
            let top = bottom.round() as i32;
            let bottom_px = (bottom + segment).round() as i32;
            // 只有整根柱子最上面一段带圆角，堆叠处保持平直
            let is_top = top_slot == Some(slot_index);
            let is_today = !state.hourly
                && state.days.get(index).map(|day| day.day).unwrap_or(-1)
                    == history::today(now_ms());
            if is_top && is_today {
                // 今天那根：淡色圆角顶 + 斜纹主体（数据还在增长）
                let tint = mix_white(color, 0.62);
                p.round(left, top, right, bottom_px, radius, tint, tint);
                let brush = hatch_brush(color);
                if !brush.is_null() {
                    p.fill_brush(left, top + radius, right, bottom_px, brush);
                }
            } else if is_top {
                p.round(left, top, right, bottom_px, radius, color, color);
                if bottom_px - radius > top {
                    p.fill(left, bottom_px - radius, right, bottom_px, color);
                }
                // 单一来源的柱子再叠一层竖向渐变（上满色 → 下 62% 不透明度）
                if single {
                    p.vertical_fade(left, top + radius, right, bottom_px, color);
                }
            } else {
                p.fill(left, top, right, bottom_px, color);
            }
        }
    }

    // 悬停提示卡：日期/小时 + 输出 / 输入 / 请求
    if let Some(index) = state.hover {
        if let Some(day) = state.days.get(index) {
            let title = if state.hourly {
                format!("{:02}:00", day.day)
            } else {
                day_full_label(day.day)
            };
            let tokens = format!(
                "输出 {} · 输入 {}",
                history::format_tokens(day.output),
                history::format_tokens(day.input)
            );
            let requests = format!("请求 {}", thousands(day.requests));
            let padding = p.s(12.0);
            let width = (p
                .text_width(&title, 8.5, 600)
                .max(p.text_width(&tokens, 8.0, 400))
                .max(p.text_width(&requests, 8.0, 400))
                + padding * 2)
                .max(p.s(150.0));
            let height = p.s(72.0);

            let total = *state.now_heights.get(index).unwrap_or(&0.0);
            let bar_top = if total > 0.0 {
                plot_bottom - (plot_height as f32 * total / max_output).max(1.0) as i32
            } else {
                plot_bottom
            };

            let cx = plot_left as f32 + slot * (index as f32 + 0.5);
            let min_left = l.pad + p.s(10.0);
            let max_left = p.width - l.pad - width - p.s(10.0);
            let left = ((cx - width as f32 / 2.0) as i32).clamp(min_left, max_left.max(min_left));

            let mut top = bar_top - height - p.s(10.0);
            if top < l.chart_top + p.s(36.0) {
                top = (bar_top + p.s(10.0)).min(plot_bottom - height - p.s(6.0));
            }

            p.round(
                left,
                top,
                left + width,
                top + height,
                p.s(10.0),
                0x00FF_FFFF,
                p.ui.border,
            );
            p.text(
                &title,
                8.5,
                600,
                p.ui.text,
                left + padding,
                top + p.s(4.0),
                left + width - padding,
                top + p.s(26.0),
                DT_LEFT,
            );
            p.text(
                &tokens,
                8.0,
                400,
                p.ui.text2,
                left + padding,
                top + p.s(24.0),
                left + width - padding,
                top + p.s(46.0),
                DT_LEFT,
            );
            p.text(
                &requests,
                8.0,
                400,
                p.ui.text2,
                left + padding,
                top + p.s(44.0),
                left + width - padding,
                top + p.s(66.0),
                DT_LEFT,
            );
        }
    }

    // X 轴
    let label_step = (count / 8).max(1);
    for (index, day) in state.days.iter().enumerate() {
        if index % label_step != 0 && index + 1 != count {
            continue;
        }
        let x = plot_left as f32 + slot * index as f32;
        p.text(
            &if state.hourly { format!("{:02}", day.day) } else { day_label(day.day) },
            7.5,
            400,
            p.ui.text3,
            (x - p.s(22.0) as f32) as i32,
            plot_bottom + p.s(6.0),
            (x + slot + p.s(22.0) as f32) as i32,
            plot_bottom + p.s(26.0),
            DT_CENTER,
        );
    }
}

/// 明细表右侧的滚动条几何（绘制和拖动共用）
#[derive(Clone, Copy)]
struct TableBar {
    x: i32,
    track_w: i32,
    top: i32,
    bottom: i32,
    thumb_h: i32,
    travel: i32,
    max_scroll: usize,
}

impl TableBar {
    fn thumb_top(&self, scroll: usize) -> i32 {
        if self.travel <= 0 || self.max_scroll == 0 {
            return self.top;
        }
        let ratio = scroll.min(self.max_scroll) as f32 / self.max_scroll as f32;
        self.top + (self.travel as f32 * ratio).round() as i32
    }

    /// 鼠标 y → 新的滚动行数（滑块中心跟鼠标）
    fn scroll_at(&self, y: i32) -> usize {
        if self.travel <= 0 || self.max_scroll == 0 {
            return 0;
        }
        let offset = y - self.top - self.thumb_h / 2;
        let ratio = (offset as f32 / self.travel as f32).clamp(0.0, 1.0);
        (ratio * self.max_scroll as f32).round() as usize
    }

    /// 命中区比 4px 的轨道宽一点，好点
    fn hit(&self, scale: f32) -> RECT {
        let pad = crate::ui::s(6.0, scale);
        RECT {
            left: self.x - pad,
            top: self.top,
            right: self.x + self.track_w + pad,
            bottom: self.bottom,
        }
    }
}

unsafe fn draw_table(p: &Painter, state: &mut State, l: &Layout) {
    p.round(
        l.pad,
        l.table_top,
        p.width - l.pad,
        l.table_bottom,
        p.s(14.0),
        p.ui.surface,
        p.ui.border,
    );

    let columns = [0.17f32, 0.10, 0.12, 0.12, 0.10, 0.10, 0.28];
    let mut left = l.pad + p.s(18.0);
    let usable = p.width - l.pad * 2 - p.s(36.0);
    let mut column_left = [0_i32; 7];
    for (index, weight) in columns.iter().enumerate() {
        column_left[index] = left;
        left += (usable as f32 * weight) as i32;
    }

    let header_top = l.table_top + p.s(10.0);
    let header_bottom = header_top + p.s(22.0);
    let headers = [if state.hourly { "小时" } else { "日期" }, "请求", "输出", "输入", "速度", "峰值", "主要模型"];
    for (index, header) in headers.iter().enumerate() {
        let align = if index == 0 || index == 6 { DT_LEFT } else { DT_RIGHT };
        let right = if index == 6 {
            column_left[index] + p.s(220.0)
        } else {
            column_left[index] + (usable as f32 * columns[index]) as i32 - p.s(10.0)
        };
        p.text(
            header,
            8.0,
            500,
            p.ui.text3,
            column_left[index],
            header_top,
            right,
            header_bottom,
            align,
        );
    }

    p.solid_line(
        l.pad + p.s(14.0),
        header_bottom + p.s(4.0),
        p.width - l.pad - p.s(14.0),
        header_bottom + p.s(4.0),
        p.ui.border,
    );

    let row_height = p.s(30.0);
    let list_top = header_bottom + p.s(10.0);
    let available = ((l.table_bottom - list_top - p.s(6.0)) / row_height).max(1) as usize;
    let max_scroll = state
        .days
        .iter()
        .filter(|day| day.requests > 0)
        .count()
        .saturating_sub(available);
    if state.scroll > max_scroll {
        state.scroll = max_scroll;
    }

    let rows: Vec<&DailyRow> = state.days.iter().rev().filter(|day| day.requests > 0).collect();
    if std::env::var("NST_TIMING").is_ok() {
        crate::debug_log(&format!(
            "table rows={} available={} table_top={} table_bottom={} w={} h={}",
            rows.len(),
            available,
            l.table_top,
            l.table_bottom,
            p.width,
            p.height
        ));
    }

    // 滚动条几何（内容放得下就不画）：明细表右侧，和设置窗一个手感
    let track_top = list_top;
    let track_bottom = (l.table_bottom - p.s(10.0)).max(track_top + 1);
    let track_h = (track_bottom - track_top).max(1);
    let mut bar: Option<TableBar> = None;
    if max_scroll > 0 {
        let base = TableBar {
            x: p.width - l.pad - p.s(11.0),
            track_w: p.s(4.0),
            top: track_top,
            bottom: track_bottom,
            thumb_h: ((track_h as f32 * available as f32 / rows.len().max(1) as f32).round() as i32)
                .clamp(p.s(24.0), track_h),
            travel: 0,
            max_scroll,
        };
        let filled = TableBar {
            travel: (track_h - base.thumb_h).max(0),
            ..base
        };
        state.table_bar = Some(filled);
        bar = Some(filled);
    } else {
        state.table_bar = None;
    }

    let mut y = list_top;
    for (index, day) in rows.iter().skip(state.scroll).take(available).enumerate() {
        if index % 2 == 1 {
            p.fill(
                l.pad + p.s(8.0),
                y,
                p.width - l.pad - p.s(8.0),
                y + row_height,
                p.ui.row_tint,
            );
        }

        let text_bottom = y + row_height;
        p.text(
            &if state.hourly { format!("{:02}:00", day.day) } else { day_full_label(day.day) },
            8.5,
            500,
            p.ui.text,
            column_left[0],
            y,
            column_left[0] + p.s(120.0),
            text_bottom,
            DT_LEFT,
        );

        let numbers = [
            (1, thousands(day.requests)),
            (2, history::format_tokens(day.output)),
            (3, history::format_tokens(day.input)),
            (
                4,
                if day.speed() > 0.0 {
                    format!("{:.0} t/s", day.speed())
                } else {
                    "—".to_string()
                },
            ),
            (
                5,
                if day.peak_speed > 0.0 {
                    format!("{:.0} t/s", day.peak_speed)
                } else {
                    "—".to_string()
                },
            ),
        ];

        for (column, text) in numbers {
            let right =
                column_left[column] + (usable as f32 * columns[column]) as i32 - p.s(12.0);
            p.text(
                &text,
                8.5,
                400,
                if column == 5 { p.ui.text3 } else { p.ui.text },
                column_left[column],
                y,
                right,
                text_bottom,
                DT_RIGHT,
            );
        }

        p.text(
            &day.main_model,
            8.5,
            400,
            p.ui.text3,
            column_left[6],
            y,
            column_left[6] + p.s(250.0),
            text_bottom,
            DT_LEFT,
        );

        y += row_height;
    }
    // 滚动条画在最后：表格的隔行底色会盖住它，不放在最后就会被切得一段一段
    if let Some(bar) = bar {
        let track_w = bar.track_w;
        let active = if state.table_drag { p.ui.text2 } else { p.ui.text3 };
        p.round(
            bar.x,
            bar.top,
            bar.x + track_w,
            bar.bottom,
            track_w,
            p.ui.row_tint,
            p.ui.row_tint,
        );
        let thumb_top = bar.thumb_top(state.scroll);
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
}

fn paint(hwnd: HWND, hdc: HDC, ps: &PAINTSTRUCT) {
    unsafe {
        let parent = GetParent(hwnd);
        let state = GetWindowLongPtrW(parent, GWLP_USERDATA) as *mut State;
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
        let Some(dc) = back_buffer(client.right, client.bottom) else {
            return;
        };

        let p = Painter {
            ui: crate::theme::ui(),
            dc,
            width: client.right,
            height: client.bottom,
            scale: ui_scale(),
            aa: crate::aa::Canvas::new(dc),
        };

        let chart = state.chart_rect;
        let dirty = ps.rcPaint;
        let chart_only = !state.full_dirty
            && chart_ready(&chart)
            && dirty.left >= chart.left
            && dirty.top >= chart.top
            && dirty.right <= chart.right
            && dirty.bottom <= chart.bottom;

        if chart_only {
            draw_chart(&p, state);
        } else {
            draw_all(&p, state);
            state.full_dirty = false;
        }


        BitBlt(
            hdc,
            dirty.left,
            dirty.top,
            dirty.right - dirty.left,
            dirty.bottom - dirty.top,
            dc,
            dirty.left,
            dirty.top,
            SRCCOPY,
        );
    }
}

fn format_day(day: i64) -> String {
    let date = day_to_date(day);
    format!("{:04}-{:02}-{:02}", date.0, date.1, date.2)
}

fn day_label(day: i64) -> String {
    let date = day_to_date(day);
    format!("{:02}-{:02}", date.1, date.2)
}

fn day_full_label(day: i64) -> String {
    let date = day_to_date(day);
    let today = history::today(now_ms());
    if day == today {
        "今天".to_string()
    } else if day == today - 1 {
        "昨天".to_string()
    } else {
        format!("{:02}/{:02} ({})", date.1, date.2, weekday_name(date.3))
    }
}

fn weekday_name(weekday: i64) -> &'static str {
    match weekday {
        1 => "周一",
        2 => "周二",
        3 => "周三",
        4 => "周四",
        5 => "周五",
        6 => "周六",
        _ => "周日",
    }
}

/// day 序号 → (年, 月, 日, 星期)
fn day_to_date(day: i64) -> (i32, u32, u32, i64) {
    let date = civil_from_days(day);
    // 1970-01-01（第 0 天）是周四 = 4，所以从 (day + 3) 取模再加 1：1=周一 … 7=周日。
    // 注意别再加两次 1（这行以前写成了还多套一层 rem_euclid + 1，整整差一天）。
    let weekday = (day + 3).rem_euclid(7) + 1;
    (date.0, date.1, date.2, weekday)
}

/// 天数（1970-01-01 起）转公历。
fn civil_from_days(days: i64) -> (i32, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };

    (y as i32, m as u32, d as u32)
}

#[allow(dead_code)]
fn days_from_civil(y: i32, m: u32, d: u32) -> i64 {
    let y = y as i64 - if m <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if m > 2 { m as i64 - 3 } else { m as i64 + 9 };
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[allow(dead_code)]
fn day_from_ms(ms: i64) -> i64 {
    ms.div_euclid(DAY_MS)
}

#[cfg(test)]
mod date_and_axis_tests {
    use super::*;

    #[test]
    fn civil_dates_convert_back_and_forth() {
        // 1970-01-01 = 第 0 天
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        // 已知锚点
        assert_eq!(civil_from_days(18_262), (2020, 1, 1));
        assert_eq!(days_from_civil(2020, 1, 1), 18_262);
        // 闰日
        assert_eq!(civil_from_days(19_782), (2024, 2, 29));
        // 来回转换要自洽（随机一批日子）
        for day in [0, 1, 365, 10_957, 18_262, 19_782, 20_000, 25_000] {
            let (y, m, d) = civil_from_days(day);
            assert_eq!(days_from_civil(y, m, d), day, "第 {day} 天来回转换不一致");
        }
    }

    #[test]
    fn weekday_matches_known_dates() {
        // 星期编号：1 = 周一 … 7 = 周日
        // 1970-01-01 是星期四
        assert_eq!(day_to_date(0).3, 4, "1970-01-01 应该是周四");
        // 2024-01-01 是星期一（第 19723 天）
        assert_eq!(day_to_date(19_723).3, 1, "2024-01-01 应该是周一");
        // 2020-01-01 是星期三（第 18262 天）
        assert_eq!(day_to_date(18_262).3, 3, "2020-01-01 应该是周三");
        // 连续 7 天应该正好绕一圈
        let start = 19_723;
        let mut seen: Vec<i64> = (0..7).map(|offset| day_to_date(start + offset).3).collect();
        seen.sort_unstable();
        assert_eq!(seen, vec![1, 2, 3, 4, 5, 6, 7], "一周七天要各不相同");
    }

    #[test]
    fn weekday_name_covers_every_number() {
        assert_eq!(weekday_name(1), "周一");
        assert_eq!(weekday_name(7), "周日");
        for day in 1..=7 {
            assert!(!weekday_name(day).is_empty());
        }
    }

    #[test]
    fn axis_rounds_up_to_nice_steps() {
        // 刻度要"好看"：1 / 2 / 2.5 / 5 的整数倍
        for (max, intervals) in [(100.0f32, 4), (1000.0, 5), (37.0, 4), (1.0, 4), (999_999.0, 6)] {
            let (top, step) = nice_axis(max, intervals);
            assert!(step > 0.0, "步长必须为正，实际 {step}");
            assert!(
                (top - step * intervals as f64).abs() < 1e-6,
                "顶端必须等于 步长×刻度数：{top} vs {step}×{intervals}"
            );
            assert!(top >= max as f64, "顶端不能比最大值小：{top} < {max}");
            // 步长的首位数字必须是 1 / 2 / 2.5 / 5
            let magnitude = 10f64.powf(step.log10().floor());
            let normalized = (step / magnitude * 10.0).round() / 10.0;
            assert!(
                [1.0, 2.0, 2.5, 5.0, 10.0].contains(&normalized),
                "步长 {step} 的首位是 {normalized}，不是好看的档位"
            );
        }
    }

    #[test]
    fn axis_handles_degenerate_input() {
        // 全零 / 负数 / 0 个刻度都不能 panic 或算出 NaN
        let (top, step) = nice_axis(0.0, 4);
        assert!(step.is_finite() && step > 0.0);
        assert!(top.is_finite() && top > 0.0);

        let (top, step) = nice_axis(-5.0, 4);
        assert!(step.is_finite() && top.is_finite());
    }

    #[test]
    fn day_labels_and_full_labels() {
        let day = 19_723; // 2024-01-01
        assert_eq!(format_day(day), "2024-01-01");
        assert_eq!(day_label(day), "01-01");
        assert_eq!(day_full_label(day), "01/01 (周一)");
        // 今天 / 昨天用中文
        let today = history::today(now_ms());
        assert_eq!(day_full_label(today), "今天");
        assert_eq!(day_full_label(today - 1), "昨天");
    }

    #[test]
    fn bars_never_overlap_and_never_get_too_narrow() {
        // 30 天塞进 600px：柱子要有最小宽度，但不能宽到互相压住
        for (width, count) in [(600, 30), (300, 30), (1200, 7), (400, 90)] {
            let metrics = bar_metrics(width, count, 0);
            assert!(
                metrics.bar_width >= 4.0 - 1e-3,
                "{count} 根柱子放 {width}px 时太窄：{}",
                metrics.bar_width
            );
            assert!(
                metrics.bar_width <= metrics.slot + 1e-3,
                "{count} 根柱子放 {width}px 时会互相压住：柱宽 {} 槽宽 {}",
                metrics.bar_width,
                metrics.slot
            );
            // 圆角不能超过柱子一半，否则画出来是个药丸
            assert!(metrics.radius as f32 <= metrics.bar_width / 2.0);
        }
    }

    #[test]
    fn bar_edges_stay_inside_the_slot() {
        // 每根柱子都要落在自己的槽里，且左右有序
        let metrics = bar_metrics(600, 30, 0);
        for index in 0..30 {
            let (left, right) = bar_edges(100, index, &metrics);
            assert!(right > left, "第 {index} 根柱子宽度必须为正");
            let slot_left = 100.0 + metrics.slot * index as f32;
            let slot_right = slot_left + metrics.slot;
            assert!(
                left as f32 >= slot_left - 1.0,
                "第 {index} 根柱子越到左边去了：{left} < {slot_left}"
            );
            assert!(
                right as f32 <= slot_right + 1.0,
                "第 {index} 根柱子越到右边去了：{right} > {slot_right}"
            );
        }
    }

    #[test]
    fn bar_geometry_survives_silly_inputs() {
        // 0 / 1 根柱子、宽度为 0 都不能 panic 或算出 NaN
        let metrics = bar_metrics(0, 0, 0);
        assert!(metrics.slot.is_finite());
        assert!(metrics.bar_width >= 4.0);
        let metrics = bar_metrics(10, 1000, 0);
        assert!(metrics.slot > 0.0 && metrics.bar_width >= 4.0);
        let (left, right) = bar_edges(0, 0, &metrics);
        assert!(right >= left);
    }
}
