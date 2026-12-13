//! 剪贴板历史（重启不丢）。
//!
//! 常驻：给面板窗口挂一个 `AddClipboardFormatListener`，每次剪贴板变化就收一条进
//! `clipboard.db`（SQLite，见 `netspeed_core::clip`）。
//! 查看：`Alt+V` 弹一个小窗，↑↓ 选、回车粘贴到原来的窗口、Del 删掉这条、Esc 关掉。
//!
//! 原则：只存文本和图片本身，不记来源程序、不上传、不做云同步；
//! 自己写回剪贴板的那一次用 `SUPPRESS` 挡掉，不会自己复制自己。

use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use netspeed_core::clip::{ClipItem, ClipKind, ClipStore};
use windows_sys::Win32::Foundation::{GlobalFree, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, CreateFontW, CreateSolidBrush, DeleteObject, DrawTextW, EndPaint, FillRect,
    GetMonitorInfoW, InvalidateRect, MonitorFromPoint, SelectObject, SetBkMode, SetTextColor,
    CLEARTYPE_QUALITY, DEFAULT_CHARSET, DT_CENTER, DT_END_ELLIPSIS, DT_LEFT, DT_RIGHT,
    DT_SINGLELINE, DT_VCENTER, HGDIOBJ, MONITORINFO, MONITOR_DEFAULTTONEAREST, PAINTSTRUCT,
};
use windows_sys::Win32::UI::Shell::{
    SHGetFileInfoW, SHFILEINFOW, SHGFI_ICON, SHGFI_SMALLICON,
};
use windows_sys::Win32::System::DataExchange::{
    AddClipboardFormatListener, CloseClipboard, EmptyClipboard, GetClipboardData,
    IsClipboardFormatAvailable, OpenClipboard, RegisterClipboardFormatW, RemoveClipboardFormatListener,
    SetClipboardData,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::keybd_event;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyIcon, DestroyWindow, DrawIconEx, GetClientRect,
    GetCursorPos, GetForegroundWindow, GetSystemMetrics, LoadCursorW, RegisterClassW,
    SetForegroundWindow, ShowWindow, CS_DROPSHADOW, DI_NORMAL, HICON, IDC_ARROW, SM_CXSCREEN,
    SM_CYSCREEN, SW_SHOW, WM_CHAR, WM_CLOSE, WM_DESTROY, WM_KEYDOWN, WM_KILLFOCUS, WM_LBUTTONDOWN,
    WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_PAINT, WNDCLASSW, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
    WS_VISIBLE,
};

use crate::theme::{ui, ui_face, wide};

const CLASS: &str = "NetSpeedTaskbarRs.ClipHistory";
const CF_UNICODETEXT: u32 = 13;
const CF_DIB: u32 = 8;
const MAX_ROWS: i64 = 200;

/// 窗口逻辑尺寸
const WINDOW_W: f32 = 420.0;
const WINDOW_H: f32 = 540.0;
/// 标题 + 搜索框占的高度
const HEADER_H: f32 = 118.0;
/// 分组胶囊的高度 / 间距
const CHIP_H: f32 = 26.0;
const CHIP_GAP: f32 = 6.0;
const CHIP_W: f32 = 88.0;
/// 底部提示条
const FOOTER_H: f32 = 30.0;
const ROW_H: f32 = 50.0;

static STORE: Mutex<Option<ClipStore>> = Mutex::new(None);
static ENABLED: AtomicBool = AtomicBool::new(false);
/// 自己写回剪贴板时置位：下一次剪贴板变化不记录（否则会自己复制自己）。
/// 存的是置位时刻的毫秒时间戳而不是 bool —— 万一把同样的内容写回去、系统没发
/// WM_CLIPBOARDUPDATE，纯 bool 会一直挂着，把用户下一次真正的复制吃掉。
static SUPPRESS_AT: AtomicU64 = AtomicU64::new(0);

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

fn suppress_next_update() {
    SUPPRESS_AT.store(now_ms().max(1), Ordering::SeqCst);
}

/// 这次更新要不要跳过：只有在「刚写回剪贴板」的 1 秒内才算自己的
fn take_suppress() -> bool {
    let at = SUPPRESS_AT.swap(0, Ordering::SeqCst);
    at != 0 && now_ms().saturating_sub(at) < 1_000
}
static POPUP: AtomicIsize = AtomicIsize::new(0);
/// 弹窗打开前的前台窗口，粘贴完还给它
static PREV_FOCUS: AtomicIsize = AtomicIsize::new(0);

fn store_slot() -> std::sync::MutexGuard<'static, Option<ClipStore>> {
    let mut guard = STORE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if guard.is_none() {
        *guard = ClipStore::open_default();
    }
    guard
}

fn with_store<T>(run: impl FnOnce(&mut ClipStore) -> T) -> Option<T> {
    store_slot().as_mut().map(run)
}

/// 主窗口开关剪贴板历史：开着才挂监听、才建库
pub fn set_enabled(panel: HWND, enabled: bool) {
    ENABLED.store(enabled, Ordering::SeqCst);
    if enabled {
        unsafe {
            AddClipboardFormatListener(panel);
        }
        // 刚打开时把当前剪贴板也收一条（用户可能先复制、后开功能）
        capture();
    } else {
        unsafe {
            RemoveClipboardFormatListener(panel);
        }
        let popup = POPUP.swap(0, Ordering::SeqCst) as HWND;
        if !popup.is_null() {
            unsafe {
                DestroyWindow(popup);
            }
        }
    }
}

/// 面板收到 WM_CLIPBOARDUPDATE 时调这个
pub fn on_clipboard_update() {
    if !ENABLED.load(Ordering::SeqCst) {
        return;
    }
    if take_suppress() {
        return;
    }
    capture();
}

/// 密码管理器之类：从这些程序复制出来的东西不进历史（哪怕用户开了功能）
const PRIVATE_APPS: [&str; 12] = [
    "keepass",
    "keepassxc",
    "1password",
    "bitwarden",
    "enpass",
    "lastpass",
    "roboform",
    "dashlane",
    "keeper",
    "nordpass",
    "protonpass",
    "safeincloud",
];

fn foreground_is_private_app() -> bool {
    crate::foreground_exe_stem()
        .map(|name| PRIVATE_APPS.contains(&name.as_str()))
        .unwrap_or(false)
}

/// 剪贴板自己也可能带着「别记录」的标记：
/// - `ExcludeClipboardContentFromMonitorProcessing`：Windows 给剪贴板监视器的跳过标记；
/// - `CanIncludeInClipboardHistory = 0`：明确说不要进历史。
fn clipboard_is_private() -> bool {
    unsafe {
        let excluded = RegisterClipboardFormatW(wide("ExcludeClipboardContentFromMonitorProcessing").as_ptr());
        if excluded != 0 && IsClipboardFormatAvailable(excluded) != 0 {
            return true;
        }
        let can_include = RegisterClipboardFormatW(wide("CanIncludeInClipboardHistory").as_ptr());
        if can_include != 0 && IsClipboardFormatAvailable(can_include) != 0 {
            let handle = GetClipboardData(can_include);
            if !handle.is_null() {
                let pointer = GlobalLock(handle) as *const u32;
                if !pointer.is_null() {
                    let value = std::ptr::read_unaligned(pointer);
                    GlobalUnlock(handle);
                    if value == 0 {
                        return true;
                    }
                }
            }
        }
        false
    }
}

/// 后台线程读剪贴板并落库：读的时候不能占着锁，也不能卡 UI 线程
fn capture() {
    if foreground_is_private_app() {
        crate::debug_log("clip: 前台是密码管理器，这一条不记");
        return;
    }
    // 来源程序在「复制那一刻」的前台窗口上取：等线程跑起来，焦点可能已经变了
    let source = crate::foreground_exe_path().unwrap_or_default();
    std::thread::spawn(move || {
        let Some(payload) = read_clipboard() else {
            return;
        };
        let inserted = with_store(|store| match &payload {
            Payload::Text(text) => store.add_text(text, &source),
            Payload::Image {
                width,
                height,
                pixels,
            } => store.add_image(*width, *height, pixels, &source),
        })
        .unwrap_or(false);
        if inserted {
            // 弹窗开着就顺手刷新一下
            let popup = POPUP.load(Ordering::SeqCst) as HWND;
            if !popup.is_null() {
                unsafe {
                    crate::debug_log("clip: 收到新内容");
                    InvalidateRect(popup, std::ptr::null(), 0);
                }
            }
        }
    });
}

enum Payload {
    Text(String),
    Image {
        width: i32,
        height: i32,
        pixels: Vec<u8>,
    },
}

/// 剪贴板经常被别的程序短暂占着，重试几次
fn read_clipboard() -> Option<Payload> {
    unsafe {
        let mut opened = false;
        for _ in 0..8 {
            if OpenClipboard(std::ptr::null_mut()) != 0 {
                opened = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        if !opened {
            return None;
        }
        let payload = read_clipboard_locked();
        CloseClipboard();
        payload
    }
}

unsafe fn read_clipboard_locked() -> Option<Payload> {
    // 程序挂了「别记录」的标记就当作没看见
    if clipboard_is_private() {
        crate::debug_log("clip: 剪贴板本身标了「不要记录」，跳过");
        return None;
    }
    // 文本优先：浏览器里的「复制」既有文字也有 HTML，我们要的是文字
    let handle = GetClipboardData(CF_UNICODETEXT);
    if !handle.is_null() {
        // 不信「一定有 0 结尾」：按 GlobalSize 给出的真实长度再夹一次
        let max_units = (GlobalSize(handle) / 2).min(400_000);
        let pointer = GlobalLock(handle) as *const u16;
        if !pointer.is_null() && max_units > 0 {
            let mut len = 0usize;
            while len < max_units && *pointer.add(len) != 0 {
                len += 1;
            }
            let text = String::from_utf16_lossy(std::slice::from_raw_parts(pointer, len));
            GlobalUnlock(handle);
            if !text.trim().is_empty() {
                return Some(Payload::Text(text));
            }
        }
    }
    read_dib()
}

/// CF_DIB：BITMAPINFOHEADER + 像素。只认 32/24 位、不压缩、自顶向下或自底向上
unsafe fn read_dib() -> Option<Payload> {
    let handle = GetClipboardData(CF_DIB);
    if handle.is_null() {
        return None;
    }
    let pointer = GlobalLock(handle) as *const u8;
    if pointer.is_null() {
        return None;
    }
    // 剪贴板里的 DIB 有多长只有 GlobalSize 知道：越界读就是把进程读崩
    let size = windows_sys::Win32::System::Memory::GlobalSize(handle);
    let payload = parse_dib(pointer, size);
    GlobalUnlock(handle);
    payload
}

unsafe fn parse_dib(pointer: *const u8, size: usize) -> Option<Payload> {
    if size < 40 {
        return None;
    }
    let read_i32 = |offset: isize| -> i32 { std::ptr::read_unaligned(pointer.offset(offset) as *const i32) };
    let read_u16 = |offset: isize| -> u16 { std::ptr::read_unaligned(pointer.offset(offset) as *const u16) };

    let header_size = read_i32(0);
    if !(40..=124).contains(&header_size) {
        return None;
    }
    let width = read_i32(4);
    let raw_height = read_i32(8);
    let bit_count = read_u16(14) as i32;
    let compression = read_i32(16);
    if width <= 0 || raw_height == 0 || compression != 0 {
        return None;
    }
    let top_down = raw_height < 0;
    let height = raw_height.abs();
    if width > 16_384 || height > 16_384 {
        return None;
    }
    let bytes_per_pixel = match bit_count {
        32 => 4,
        24 => 3,
        _ => return None,
    };
    let bpp = bytes_per_pixel as usize;
    let stride = ((width * bytes_per_pixel + 3) & !3) as usize;
    let header = header_size as usize;
    let total = stride * height as usize;
    if header + total > size {
        return None;
    }
    // 先按字节预算卡住再分配：16384×16384 的图要先吃 1 GB 才在最后被拒绝，那是崩溃不是拒绝
    let wanted = (width as i64) * (height as i64) * 4;
    if wanted > netspeed_core::clip::MAX_IMAGE_BYTES as i64 {
        return None;
    }
    let source = std::slice::from_raw_parts(pointer.add(header), total);

    let mut pixels = vec![0u8; (width * height * 4) as usize];
    for row in 0..height as usize {
        // 自底向上的 DIB：第一行是画面最下面那行
        let source_row = if top_down { row } else { height as usize - 1 - row };
        let src = &source[source_row * stride..source_row * stride + stride];
        let dst = row * width as usize * 4;
        for column in 0..width as usize {
            let s = column * bpp;
            let d = dst + column * 4;
            pixels[d] = src[s];
            pixels[d + 1] = src[s + 1];
            pixels[d + 2] = src[s + 2];
            pixels[d + 3] = if bpp == 4 { src[s + 3] } else { 255 };
        }
    }
    if pixels.len() > netspeed_core::clip::MAX_IMAGE_BYTES {
        return None;
    }
    Some(Payload::Image {
        width,
        height,
        pixels,
    })
}
// ---------------------------------------------------------------- 弹窗

struct State {
    hwnd: HWND,
    items: Vec<ClipItem>,
    query: String,
    selected: usize,
    scroll: usize,
    hover: Option<usize>,
    /// 已有分组（来自库），配合 `group` 下标用
    groups: Vec<String>,
    /// 0 = 全部，1 = 未分组，2.. = groups[index - 2]
    group: usize,
    /// 正在输入组名（F2）：Some(缓冲)。回车落库，Esc 取消
    editing: Option<String>,
    /// 来源程序图标缓存：exe 路径 → HICON（0 = 没有）。窗口销毁时统一 DestroyIcon
    icons: std::collections::HashMap<String, isize>,
}

impl State {
    /// 当前过滤用的分组：None = 全部，Some("") = 未分组
    fn filter(&self) -> Option<String> {
        match self.group {
            0 => None,
            1 => Some(String::new()),
            index => self.groups.get(index - 2).cloned(),
        }
    }
}

impl Drop for State {
    fn drop(&mut self) {
        for icon in self.icons.values() {
            if *icon != 0 {
                unsafe {
                    DestroyIcon(*icon as HICON);
                }
            }
        }
    }
}

fn popup_state(hwnd: HWND) -> *mut State {
    unsafe { windows_sys::Win32::UI::WindowsAndMessaging::GetWindowLongPtrW(hwnd, -21) as *mut State }
}

fn s(value: f32) -> i32 {
    crate::shot::s(value)
}

/// Alt+V：开 / 关
pub fn toggle(panel: HWND) {
    unsafe {
        let existing = POPUP.load(Ordering::SeqCst) as HWND;
        if !existing.is_null() {
            DestroyWindow(existing);
            return;
        }
        PREV_FOCUS.store(GetForegroundWindow() as isize, Ordering::SeqCst);
        open(panel);
    }
}

unsafe fn open(panel: HWND) {
    let _ = panel;
    let instance = GetModuleHandleW(std::ptr::null());
    let class = wide(CLASS);
    let wc = WNDCLASSW {
        style: CS_DROPSHADOW,
        lpfnWndProc: Some(popup_proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: instance,
        hIcon: crate::tray::shared_icon(),
        hCursor: LoadCursorW(std::ptr::null_mut(), IDC_ARROW),
        hbrBackground: std::ptr::null_mut(),
        lpszMenuName: std::ptr::null(),
        lpszClassName: class.as_ptr(),
    };
    RegisterClassW(&wc);

    let width = s(WINDOW_W);
    let height = s(WINDOW_H);
    // 跟着鼠标走，但夹在**鼠标所在那块屏**的工作区里：
    // 用主屏尺寸去夹副屏会算出屏幕外的坐标（多屏用户直接看不见窗口）
    let mut point = POINT { x: 0, y: 0 };
    GetCursorPos(&mut point);
    let monitor = MonitorFromPoint(point, MONITOR_DEFAULTTONEAREST);
    let mut info: MONITORINFO = std::mem::zeroed();
    info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
    let area = if !monitor.is_null() && GetMonitorInfoW(monitor, &mut info) != 0 {
        info.rcWork
    } else {
        RECT {
            left: 0,
            top: 0,
            right: GetSystemMetrics(SM_CXSCREEN),
            bottom: GetSystemMetrics(SM_CYSCREEN),
        }
    };
    let max_x = area.right - width - s(8.0);
    let max_y = area.bottom - height - s(8.0);
    let x = (point.x - s(40.0)).clamp(area.left + s(8.0), max_x.max(area.left + s(8.0)));
    let y = (point.y - s(60.0)).clamp(area.top + s(8.0), max_y.max(area.top + s(8.0)));

    let hwnd = CreateWindowExW(
        WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
        class.as_ptr(),
        wide("剪贴板历史").as_ptr(),
        WS_POPUP | WS_VISIBLE,
        x,
        y,
        width,
        height,
        std::ptr::null_mut(),
        std::ptr::null_mut(),
        instance,
        std::ptr::null(),
    );
    if hwnd.is_null() {
        return;
    }
    let groups = with_store(|store| store.groups()).unwrap_or_default();
    let state = Box::new(State {
        hwnd,
        items: Vec::new(),
        query: String::new(),
        selected: 0,
        scroll: 0,
        hover: None,
        groups,
        group: 0,
        editing: None,
        icons: std::collections::HashMap::new(),
    });
    let pointer = Box::into_raw(state);
    windows_sys::Win32::UI::WindowsAndMessaging::SetWindowLongPtrW(hwnd, -21, pointer as isize);
    // 先把 State 挂上去，再查库（load_items 要读 state 的分组和关键字）
    let items = load_items(&*pointer);
    (*pointer).items = items;
    POPUP.store(hwnd as isize, Ordering::SeqCst);
    ShowWindow(hwnd, SW_SHOW);
    SetForegroundWindow(hwnd);
    InvalidateRect(hwnd, std::ptr::null(), 0);
}

fn load_items(state: &State) -> Vec<ClipItem> {
    let filter = state.filter();
    with_store(|store| store.list(filter.as_deref(), &state.query, MAX_ROWS)).unwrap_or_default()
}

unsafe fn reload(state: &mut State) {
    state.items = load_items(state);
    let groups = with_store(|store| store.groups()).unwrap_or_default();
    state.groups = groups;
    if state.group >= 2 + state.groups.len() {
        state.group = 0;
        state.items = load_items(state);
    }
    state.selected = 0;
    state.scroll = 0;
    InvalidateRect(state.hwnd, std::ptr::null(), 0);
}

/// 列表可见行数
fn visible_rows(client: RECT) -> i32 {
    ((client.bottom - s(HEADER_H) - s(FOOTER_H)) / s(ROW_H)).max(1)
}

fn row_at(state: &State, y: i32) -> Option<usize> {
    let top = s(HEADER_H);
    if y < top {
        return None;
    }
    let index = state.scroll as i32 + (y - top) / s(ROW_H);
    if index < 0 || index as usize >= state.items.len() {
        return None;
    }
    Some(index as usize)
}

fn ago(created_at: i64) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() as i64)
        .unwrap_or(created_at);
    let delta = (now - created_at).max(0);
    match delta {
        0..=59 => "刚刚".to_string(),
        60..=3599 => format!("{} 分钟前", delta / 60),
        3600..=86_399 => format!("{} 小时前", delta / 3600),
        _ => format!("{} 天前", delta / 86_400),
    }
}

/// 顶部分组胶囊的文案：全部 / 未分组 / 各分组（分组名太长就截断）
fn chip_labels(groups: &[String]) -> Vec<String> {
    let mut labels = vec!["全部".to_string(), "未分组".to_string()];
    for group in groups.iter().take(6) {
        let mut text: String = group.chars().take(5).collect();
        if group.chars().count() > 5 {
            text.push('…');
        }
        labels.push(text);
    }
    labels
}

/// 窗口里放得下几个胶囊：分组多了就只显示放得下的那些（否则点不到还画到外面）
fn visible_chips(client: RECT, groups: usize) -> usize {
    let available = (client.right - s(32.0)).max(s(CHIP_W));
    let fit = (available / (s(CHIP_W) + s(CHIP_GAP))).max(1) as usize;
    (2 + groups.min(6)).min(fit)
}

/// 第几个胶囊被点到（返回下标）
fn chip_at(client: RECT, state: &State, point: POINT) -> Option<usize> {
    let count = visible_chips(client, state.groups.len());
    let top = s(80.0);
    if point.y < top || point.y > top + s(CHIP_H) {
        return None;
    }
    for index in 0..count {
        let left = s(16.0) + index as i32 * (s(CHIP_W) + s(CHIP_GAP));
        if point.x >= left && point.x < left + s(CHIP_W) {
            let _ = client;
            return Some(index);
        }
    }
    None
}

/// 来源程序的小图标（按 exe 路径缓存；拿不到返回 0，由调用方画占位点）
fn source_icon(cache: &mut std::collections::HashMap<String, isize>, source: &str) -> isize {
    if let Some(icon) = cache.get(source) {
        return *icon;
    }
    let icon = unsafe {
        if source.is_empty() {
            0
        } else {
            let path = wide(source);
            let mut info: SHFILEINFOW = std::mem::zeroed();
            let ok = SHGetFileInfoW(
                path.as_ptr(),
                0,
                &mut info,
                std::mem::size_of::<SHFILEINFOW>() as u32,
                SHGFI_ICON | SHGFI_SMALLICON,
            );
            if ok != 0 {
                info.hIcon as isize
            } else {
                0
            }
        }
    };
    cache.insert(source.to_string(), icon);
    icon
}

fn popup_paint(hwnd: HWND) {
    unsafe {
        let mut paint: PAINTSTRUCT = std::mem::zeroed();
        let dc = BeginPaint(hwnd, &mut paint);
        let mut client: RECT = std::mem::zeroed();
        GetClientRect(hwnd, &mut client);
        let state = popup_state(hwnd);
        // 防御：WM_PAINT 理论上在我们挂上 State 之后才来，但窗口创建过程里
        // 万一先到一帧，这里不能直接解引用空指针
        if state.is_null() {
            EndPaint(hwnd, &mut paint);
            return;
        }
        let state = &mut *state;
        let c = ui();

        // 底
        let bg = CreateSolidBrush(c.surface);
        FillRect(dc, &client, bg);
        DeleteObject(bg as *mut _);

        // 边框
        let border = CreateSolidBrush(c.border);
        FillRect(
            dc,
            &RECT {
                left: 0,
                top: 0,
                right: client.right,
                bottom: s(1.0),
            },
            border,
        );
        FillRect(
            dc,
            &RECT {
                left: 0,
                top: client.bottom - s(1.0),
                right: client.right,
                bottom: client.bottom,
            },
            border,
        );
        DeleteObject(border as *mut _);

        SetBkMode(dc, 1);
        let title_font = CreateFontW(
            -s(15.0),
            0,
            0,
            0,
            700,
            0,
            0,
            0,
            DEFAULT_CHARSET as u32,
            0,
            0,
            CLEARTYPE_QUALITY as u32,
            0,
            ui_face().as_ptr(),
        );
        let text_font = CreateFontW(
            -s(13.0),
            0,
            0,
            0,
            400,
            0,
            0,
            0,
            DEFAULT_CHARSET as u32,
            0,
            0,
            CLEARTYPE_QUALITY as u32,
            0,
            ui_face().as_ptr(),
        );
        let old = SelectObject(dc, title_font as HGDIOBJ);
        SetTextColor(dc, c.text);
        let mut title = RECT {
            left: s(16.0),
            top: s(14.0),
            right: client.right - s(16.0),
            bottom: s(40.0),
        };
        DrawTextW(
            dc,
            wide("剪贴板历史").as_ptr(),
            -1,
            &mut title,
            DT_LEFT | DT_SINGLELINE | DT_VCENTER,
        );
        SetTextColor(dc, c.text3);
        let count = format!("{} 条", state.items.len());
        let mut count_rect = RECT {
            left: s(16.0),
            top: s(14.0),
            right: client.right - s(16.0),
            bottom: s(40.0),
        };
        SelectObject(dc, text_font as HGDIOBJ);
        DrawTextW(
            dc,
            wide(&count).as_ptr(),
            -1,
            &mut count_rect,
            DT_RIGHT | DT_SINGLELINE | DT_VCENTER,
        );

        // 搜索框
        let search = RECT {
            left: s(16.0),
            top: s(48.0),
            right: client.right - s(16.0),
            bottom: s(76.0),
        };
        let chip = CreateSolidBrush(c.chip);
        FillRect(dc, &search, chip);
        DeleteObject(chip as *mut _);
        let (search_text, search_color) = if state.query.is_empty() {
            ("输入关键字筛选…".to_string(), c.text3)
        } else {
            (state.query.clone(), c.text)
        };
        SetTextColor(dc, search_color);
        let mut search_rect = search;
        search_rect.left += s(10.0);
        DrawTextW(
            dc,
            wide(&search_text).as_ptr(),
            -1,
            &mut search_rect,
            DT_LEFT | DT_SINGLELINE | DT_VCENTER,
        );

        // 分组胶囊：全部 / 未分组 / 各分组
        let chip_labels = chip_labels(&state.groups);
        let chip_top = s(80.0);
        let chip_count = visible_chips(client, state.groups.len());
        for (index, label) in chip_labels.iter().enumerate().take(chip_count) {
            let left = s(16.0) + index as i32 * (s(CHIP_W) + s(CHIP_GAP));
            let rect = RECT {
                left,
                top: chip_top,
                right: left + s(CHIP_W),
                bottom: chip_top + s(CHIP_H),
            };
            let active = index == state.group;
            let fill = if active { c.accent } else { c.chip };
            let brush = CreateSolidBrush(fill);
            FillRect(dc, &rect, brush);
            DeleteObject(brush as *mut _);
            SetTextColor(dc, if active { 0x00FF_FFFF } else { c.text2 });
            let mut label_rect = rect;
            label_rect.left += s(4.0);
            label_rect.right -= s(4.0);
            DrawTextW(
                dc,
                wide(label).as_ptr(),
                -1,
                &mut label_rect,
                DT_CENTER | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS,
            );
        }

        // 列表
        let rows = visible_rows(client);
        let row_height = s(ROW_H);
        for slot in 0..rows as usize {
            let index = state.scroll + slot;
            if index >= state.items.len() {
                break;
            }
            let item = &state.items[index];
            let top = s(HEADER_H) + slot as i32 * row_height;
            let row = RECT {
                left: s(8.0),
                top,
                right: client.right - s(8.0),
                bottom: top + row_height - s(2.0),
            };            if index == state.selected {
                let selected_bg = CreateSolidBrush(c.accent);
                FillRect(dc, &row, selected_bg);
                DeleteObject(selected_bg as *mut _);
            } else if state.hover == Some(index) {
                let hover_bg = CreateSolidBrush(c.chip);
                FillRect(dc, &row, hover_bg);
                DeleteObject(hover_bg as *mut _);
            }

            let ink = if index == state.selected {
                0x00FF_FFFF
            } else {
                c.text
            };
            SetTextColor(dc, ink);
            SelectObject(dc, text_font as HGDIOBJ);
            // 左边先画来源程序图标（拿不到就画一个小圆点占位，保持对齐）
            let icon = source_icon(&mut state.icons, &item.source);
            let icon_y = row.top + (row_height - s(16.0)) / 2;
            if icon != 0 {
                DrawIconEx(dc, row.left + s(8.0), icon_y, icon as HICON, s(16.0), s(16.0), 0, std::ptr::null_mut(), DI_NORMAL);
            } else {
                let dot = CreateSolidBrush(if index == state.selected { 0x00FF_FFFF } else { c.text3 });
                let centre = row.left + s(16.0);
                let mid = row.top + row_height / 2;
                FillRect(
                    dc,
                    &RECT {
                        left: centre - s(2.0),
                        top: mid - s(2.0),
                        right: centre + s(2.0),
                        bottom: mid + s(2.0),
                    },
                    dot,
                );
                DeleteObject(dot as *mut _);
            }
            // 图片：左边一个小图标位 + 尺寸文字
            let badge = match item.kind {
                ClipKind::Text => String::new(),
                ClipKind::Image => format!("{}×{}", item.width, item.height),
            };
            let mut text_rect = RECT {
                left: row.left + s(32.0),
                top: row.top,
                right: row.right - s(112.0),
                bottom: row.bottom,
            };
            if item.kind == ClipKind::Image {
                DrawTextW(
                    dc,
                    wide("图片").as_ptr(),
                    -1,
                    &mut text_rect,
                    DT_LEFT | DT_SINGLELINE | DT_VCENTER,
                );
                text_rect.left += s(38.0);
            }
            DrawTextW(
                dc,
                wide(&item.preview(52)).as_ptr(),
                -1,
                &mut text_rect,
                DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS,
            );
            // 右边：来源程序 · 时间（有分组时再带上组名）
            let source_name = item.source_name();
            let mut meta = if item.kind == ClipKind::Image {
                format!("{badge} · {}", ago(item.created_at))
            } else {
                ago(item.created_at)
            };
            if !source_name.is_empty() {
                meta = format!("{source_name} · {meta}");
            }
            if !item.group.is_empty() {
                meta = format!("{} · {meta}", item.group);
            }
            let mut meta_rect = RECT {
                left: row.right - s(180.0),
                top: row.top,
                right: row.right - s(8.0),
                bottom: row.bottom,
            };
            SetTextColor(
                dc,
                if index == state.selected {
                    0x00FF_FFFF
                } else {
                    c.text3
                },
            );
            DrawTextW(
                dc,
                wide(&meta).as_ptr(),
                -1,
                &mut meta_rect,
                DT_RIGHT | DT_SINGLELINE | DT_VCENTER,
            );
        }

        // 空列表
        if state.items.is_empty() {
            SetTextColor(dc, c.text3);
            let mut empty = RECT {
                left: 0,
                top: s(HEADER_H) + s(40.0),
                right: client.right,
                bottom: s(HEADER_H) + s(120.0),
            };
            DrawTextW(
                dc,
                wide(if state.query.is_empty() {
                    "还没有记录 —— 复制点什么试试"
                } else {
                    "没有匹配的内容"
                })
                .as_ptr(),
                -1,
                &mut empty,
                DT_CENTER | DT_SINGLELINE | DT_VCENTER,
            );
        }

        // 底部提示（正在输入组名时换成输入框）
        SetTextColor(dc, c.text3);
        if let Some(buffer) = state.editing.as_ref() {
            let bar = RECT {
                left: s(8.0),
                top: client.bottom - s(FOOTER_H) - s(30.0),
                right: client.right - s(8.0),
                bottom: client.bottom - s(FOOTER_H),
            };
            let brush = CreateSolidBrush(c.chip);
            FillRect(dc, &bar, brush);
            DeleteObject(brush as *mut _);
            SetTextColor(dc, c.text);
            let mut text = buffer.clone();
            if text.is_empty() {
                text.push_str("（输入组名，空 = 移出分组）");
            } else {
                text.push('_');
            }
            let mut rect = bar;
            rect.left += s(10.0);
            rect.right -= s(10.0);
            DrawTextW(
                dc,
                wide(&text).as_ptr(),
                -1,
                &mut rect,
                DT_LEFT | DT_SINGLELINE | DT_VCENTER,
            );
            SetTextColor(dc, c.text3);
        }
        let mut hint = RECT {
            left: s(16.0),
            top: client.bottom - s(FOOTER_H),
            right: client.right - s(16.0),
            bottom: client.bottom,
        };
        let hint_text = if state.editing.is_some() {
            "回车确认 · Esc 取消".to_string()
        } else {
            format!(
                "↑↓ 选择 · 回车粘贴 · Del 删除 · F2 归组 · Tab 切分组（{} 项）",
                state.items.len()
            )
        };
        DrawTextW(
            dc,
            wide(&hint_text).as_ptr(),
            -1,
            &mut hint,
            DT_LEFT | DT_SINGLELINE | DT_VCENTER,
        );

        SelectObject(dc, old);
        DeleteObject(title_font as *mut _);
        DeleteObject(text_font as *mut _);
        EndPaint(hwnd, &mut paint);
    }
}

/// 把一条内容写回剪贴板，然后把焦点还给原来的窗口并粘上去。
///
/// 先取数据、再关窗：`paste` 里不能还拿着 `State` 的引用去 DestroyWindow
/// （窗口一销毁 State 就跟着放了）。
unsafe fn paste(hwnd: HWND, item: Option<ClipItem>) {
    let Some(item) = item else {
        return;
    };
    let copied = match item.kind {
        ClipKind::Text => write_text(&item.text),
        ClipKind::Image => with_store(|store| store.image(item.id))
            .flatten()
            .map(|(width, height, pixels)| write_image(width, height, &pixels))
            .unwrap_or(false),
    };
    if !copied {
        return;
    }
    let target = PREV_FOCUS.load(Ordering::SeqCst) as HWND;
    DestroyWindow(hwnd);
    if !target.is_null() {
        SetForegroundWindow(target);
    }
    std::thread::sleep(Duration::from_millis(80));
    send_paste();
}

unsafe fn write_text(text: &str) -> bool {
    if OpenClipboard(std::ptr::null_mut()) == 0 {
        return false;
    }
    let ok = write_text_locked(text);
    CloseClipboard();
    if ok {
        suppress_next_update();
    }
    ok
}

unsafe fn write_text_locked(text: &str) -> bool {
    let units: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let bytes = units.len() * 2;
    let handle = GlobalAlloc(GMEM_MOVEABLE, bytes);
    if handle.is_null() {
        return false;
    }
    let pointer = GlobalLock(handle) as *mut u16;
    if pointer.is_null() {
        GlobalFree(handle);
        return false;
    }
    std::ptr::copy_nonoverlapping(units.as_ptr(), pointer, units.len());
    GlobalUnlock(handle);
    EmptyClipboard();
    if SetClipboardData(CF_UNICODETEXT, handle).is_null() {
        GlobalFree(handle);
        return false;
    }
    true
}

unsafe fn write_image(width: i32, height: i32, pixels: &[u8]) -> bool {
    if OpenClipboard(std::ptr::null_mut()) == 0 {
        return false;
    }
    let ok = write_image_locked(width, height, pixels);
    CloseClipboard();
    if ok {
        suppress_next_update();
    }
    ok
}

unsafe fn write_image_locked(width: i32, height: i32, pixels: &[u8]) -> bool {
    // 存的是自顶向下 BGRA；DIB 用正高度（自底向上）兼容性最好，写之前翻一下行序
    let header = std::mem::size_of::<windows_sys::Win32::Graphics::Gdi::BITMAPINFOHEADER>();
    let row_bytes = (width * 4) as usize;
    let total = header + row_bytes * height as usize;
    let handle = GlobalAlloc(GMEM_MOVEABLE, total);
    if handle.is_null() {
        return false;
    }
    let base = GlobalLock(handle) as *mut u8;
    if base.is_null() {
        GlobalFree(handle);
        return false;
    }
    let info = base as *mut windows_sys::Win32::Graphics::Gdi::BITMAPINFOHEADER;
    std::ptr::write_bytes(info, 0, 1);
    (*info).biSize = header as u32;
    (*info).biWidth = width;
    (*info).biHeight = height;
    (*info).biPlanes = 1;
    (*info).biBitCount = 32;
    // 有些接收方（老 Office / 画图）会看这个字段，不填会被当成 0 字节图
    (*info).biSizeImage = (row_bytes * height as usize) as u32;
    let target = base.add(header);
    for row in 0..height as usize {
        let source_row = height as usize - 1 - row;
        let source = &pixels[source_row * row_bytes..source_row * row_bytes + row_bytes];
        std::ptr::copy_nonoverlapping(
            source.as_ptr(),
            target.add(row * row_bytes),
            row_bytes,
        );
    }
    GlobalUnlock(handle);
    EmptyClipboard();
    if SetClipboardData(CF_DIB, handle).is_null() {
        GlobalFree(handle);
        return false;
    }
    true
}

/// 给当前前台窗口发一次 Ctrl+V
fn send_paste() {
    const VK_CONTROL: u8 = 0x11;
    const VK_V: u8 = 0x56;
    unsafe {
        keybd_event(VK_CONTROL, 0, 0, 0);
        keybd_event(VK_V, 0, 0, 0);
        keybd_event(VK_V, 0, 2, 0); // KEYEVENTF_KEYUP
        keybd_event(VK_CONTROL, 0, 2, 0);
    }
}

unsafe extern "system" fn popup_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_PAINT => {
            popup_paint(hwnd);
            0
        }
        WM_MOUSEMOVE => {
            let state = popup_state(hwnd);
            if !state.is_null() {
                let y = ((lparam as i32) >> 16) & 0xFFFF;
                let index = row_at(&*state, y);
                if (*state).hover != index {
                    (*state).hover = index;
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
            }
            0
        }
        WM_LBUTTONDOWN => {
            let state = popup_state(hwnd);
            if !state.is_null() {
                let x = ((lparam as i32) & 0xFFFF) as i16 as i32;
                let y = ((lparam as i32) >> 16) & 0xFFFF;
                let mut client: RECT = std::mem::zeroed();
                GetClientRect(hwnd, &mut client);
                // 先看是不是点在分组胶囊上
                if let Some(index) = chip_at(client, &*state, POINT { x, y }) {
                    let state = &mut *state;
                    state.group = index;
                    reload(state);
                    return 0;
                }
                // 正在输入组名时，底部那条输入栏盖住了最后一行：别让点它变成粘贴
                if (*state).editing.is_some() && y > client.bottom - s(FOOTER_H) - s(30.0) {
                    return 0;
                }
                if let Some(index) = row_at(&*state, y) {
                    let state = &mut *state;
                    let item = state.items.get(index).cloned();
                    state.selected = index;
                    paste(hwnd, item);
                    return 0;
                }
            }
            0
        }
        WM_MOUSEWHEEL => {
            let state = popup_state(hwnd);
            if !state.is_null() {
                let state = &mut *state;
                let delta = ((wparam as i32) >> 16) as i16 as i32;
                let step = if delta < 0 { 3 } else { -3 };
                // 最大滚动量按「可见行数」算：按条数算会滚出一片空白
                let mut client: RECT = std::mem::zeroed();
                GetClientRect(hwnd, &mut client);
                let rows = visible_rows(client).max(1) as usize;
                let max = state.items.len().saturating_sub(rows) as i32;
                state.scroll = (state.scroll as i32 + step).clamp(0, max.max(0)) as usize;
                if state.selected < state.scroll {
                    state.selected = state.scroll;
                }
                InvalidateRect(hwnd, std::ptr::null(), 0);
            }
            0
        }
        WM_KEYDOWN => {
            let state = popup_state(hwnd);
            if state.is_null() {
                return 0;
            }
            let state = &mut *state;
            // 正在输入组名：这一层只处理确认/取消/退格，其余按键不往下走
            if state.editing.is_some() {
                match wparam as u32 {
                    0x1B => {
                        state.editing = None;
                        InvalidateRect(hwnd, std::ptr::null(), 0);
                    }
                    0x0D => {
                        let name = state.editing.take().unwrap_or_default();
                        if let Some(item) = state.items.get(state.selected) {
                            let id = item.id;
                            with_store(|store| store.set_group(id, &name));
                        }
                        reload(state);
                    }
                    0x08 => {
                        if let Some(buffer) = state.editing.as_mut() {
                            buffer.pop();
                        }
                        InvalidateRect(hwnd, std::ptr::null(), 0);
                    }
                    _ => {}
                }
                return 0;
            }
            match wparam as u32 {
                0x1B => {
                    DestroyWindow(hwnd);
                }
                0x0D => {
                    let item = state.items.get(state.selected).cloned();
                    paste(hwnd, item);
                }
                0x09 => {
                    // Tab：在「全部 / 未分组 / 各分组」之间切（只切屏幕上看得见的那几个）
                    let mut client: RECT = std::mem::zeroed();
                    GetClientRect(hwnd, &mut client);
                    let count = visible_chips(client, state.groups.len()).max(1);
                    if state.group >= count {
                        state.group = 0;
                    }
                    state.group = (state.group + 1) % count;
                    reload(state);
                }
                0x71 => {
                    // F2：给选中项归组（预填当前组名）
                    let current = state
                        .items
                        .get(state.selected)
                        .map(|item| item.group.clone())
                        .unwrap_or_default();
                    state.editing = Some(current);
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
                0x26 => {
                    // ↑
                    if state.selected > 0 {
                        state.selected -= 1;
                        if state.selected < state.scroll {
                            state.scroll = state.selected;
                        }
                        InvalidateRect(hwnd, std::ptr::null(), 0);
                    }
                }
                0x28 => {
                    // ↓
                    if state.selected + 1 < state.items.len() {
                        state.selected += 1;
                        let mut client: RECT = std::mem::zeroed();
                        GetClientRect(hwnd, &mut client);
                        let rows = visible_rows(client) as usize;
                        if state.selected >= state.scroll + rows {
                            state.scroll = state.selected + 1 - rows;
                        }
                        InvalidateRect(hwnd, std::ptr::null(), 0);
                    }
                }
                0x2E => {
                    // Del：删掉这一条
                    if let Some(item) = state.items.get(state.selected) {
                        let id = item.id;
                        with_store(|store| store.remove(id));
                        state.items.remove(state.selected);
                        if state.selected >= state.items.len() && state.selected > 0 {
                            state.selected -= 1;
                        }
                        InvalidateRect(hwnd, std::ptr::null(), 0);
                    }
                }
                0x08 => {
                    // 退格：删搜索关键字
                    if state.query.pop().is_some() {
                        reload(state);
                    }
                }
                _ => {}
            }
            0
        }
        WM_CHAR => {
            let state = popup_state(hwnd);
            if !state.is_null() {
                let state = &mut *state;
                let ch = wparam as u32;
                if ch >= 0x20 && ch != 0x7F {
                    if let Some(character) = char::from_u32(ch) {
                        if let Some(buffer) = state.editing.as_mut() {
                            if buffer.chars().count() < 20 {
                                buffer.push(character);
                                InvalidateRect(hwnd, std::ptr::null(), 0);
                            }
                        } else if state.query.chars().count() < 60 {
                            state.query.push(character);
                            reload(state);
                        }
                    }
                }
            }
            0
        }
        WM_KILLFOCUS => {
            // 点到别处就收起来，别挡路
            DestroyWindow(hwnd);
            0
        }
        WM_CLOSE => {
            DestroyWindow(hwnd);
            0
        }
        WM_DESTROY => {
            let state = popup_state(hwnd);
            if !state.is_null() {
                drop(Box::from_raw(state));
                windows_sys::Win32::UI::WindowsAndMessaging::SetWindowLongPtrW(hwnd, -21, 0);
            }
            POPUP.store(0, Ordering::SeqCst);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chips_never_overflow_the_window() {
        // 窗口 420 宽：16 边距 + 88 宽 + 6 间距 → 最多放 4 个
        let client = RECT {
            left: 0,
            top: 0,
            right: 420,
            bottom: 540,
        };
        assert_eq!(visible_chips(client, 0), 2, "至少放得下「全部 / 未分组」");
        assert_eq!(visible_chips(client, 10), 4, "分组再多也不会画出窗口");
    }

    #[test]
    fn group_labels_are_truncated_not_dropped() {
        let groups = vec!["工作".to_string(), "一个特别长的分组名字".to_string()];
        let labels = chip_labels(&groups);
        assert_eq!(labels[0], "全部");
        assert_eq!(labels[1], "未分组");
        assert_eq!(labels[2], "工作");
        assert_eq!(labels[3], "一个特别长…", "超长组名截断但保留可辨识前缀");
    }

    #[test]
    fn at_most_six_groups_are_shown() {
        let groups: Vec<String> = (0..12).map(|index| format!("g{index}")).collect();
        let labels = chip_labels(&groups);
        assert_eq!(labels.len(), 8, "全部 + 未分组 + 最多 6 个分组");
    }

    #[test]
    fn suppress_window_expires_instead_of_swallowing_a_real_copy() {
        // 刚写回剪贴板：下一次更新要跳过
        suppress_next_update();
        assert!(take_suppress());
        // 跳过之后就恢复，不会再吃掉用户真正的复制
        assert!(!take_suppress());
    }
}
