//! 演示放大（双击 Ctrl）。
//!
//! 做法和演示工具一样保守：**按下时把整块桌面抓成一张静态图**，之后只是把这张图
//! 按鼠标位置放大画出来（2.2 倍，鼠标移到哪看哪）。好处是：
//! - 不会把自己也录进去（没有每帧回读屏幕的反馈）；
//! - 每帧只是 StretchBlt，几乎不占 CPU；
//! - 窗口是点击穿透的，被放大那个程序照常能点、能打字（放大的只是「看到的样子」）。
//!
//! 退出：再双击一次 Ctrl，或按 Esc。
//! 检测双击不装键盘钩子：一个 25ms 的轮询线程看 `GetAsyncKeyState(VK_CONTROL)` 的
//! 按下沿，两次按下沿间隔 < 380ms 就算双击。

use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, AtomicU8, Ordering};
use std::sync::Mutex;

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, CreateFontW, CreateSolidBrush, DeleteDC,
    DeleteObject, GetDC, InvalidateRect, ReleaseDC, SelectObject, SetBkMode, SetStretchBltMode,
    SetTextColor, StretchBlt, TextOutW, CLEARTYPE_QUALITY, DEFAULT_CHARSET, HALFTONE, HBRUSH,
    HBITMAP, HDC, HFONT, HGDIOBJ, SRCCOPY,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetClientRect, GetCursorPos, GetSystemMetrics,
    PostMessageW, RegisterClassW, SetLayeredWindowAttributes, ShowWindow,
    LWA_ALPHA, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
    SW_HIDE, SW_SHOW, WM_DESTROY, WM_PAINT, WNDCLASSW, WS_EX_LAYERED, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP, WS_VISIBLE,
};

use crate::theme::{ui, ui_face, wide};

const CLASS: &str = "NetSpeedTaskbarRs.PresenterZoom";
/// 放大倍率（百分比）：设置里可选，默认 220%（2.2 倍是看代码/演示的舒服区间）
static ZOOM_PERCENT: AtomicU32 = AtomicU32::new(220);
/// 两次 Ctrl 按下沿的最大间隔
const DOUBLE_TAP_MS: u128 = 380;
/// 轮询间隔
const POLL_MS: u64 = 25;

fn zoom() -> f32 {
    (ZOOM_PERCENT.load(Ordering::Relaxed).clamp(120, 500) as f32) / 100.0
}

/// 主窗口在启动 / 改设置时调用。范围夹在 1.2×～5×
pub fn set_zoom(percent: u32) {
    ZOOM_PERCENT.store(percent.clamp(120, 500), Ordering::Relaxed);
}

/// 当前倍率（界面显示用）
#[allow(dead_code)]
pub fn zoom_percent() -> u32 {
    ZOOM_PERCENT.load(Ordering::Relaxed).clamp(120, 500)
}

static ENABLED: AtomicBool = AtomicBool::new(false);
static ACTIVE: AtomicBool = AtomicBool::new(false);
static OVERLAY: AtomicIsize = AtomicIsize::new(0);
/// 抓下来的整块桌面（虚拟屏幕），退出时释放
static SCREEN: Mutex<Option<Shot>> = Mutex::new(None);
/// 说明文字开关（第一帧之后不再画提示，避免挡视线）
static HINT: AtomicU8 = AtomicU8::new(1);

struct Shot {
    width: i32,
    height: i32,
    dc: HDC,
    bitmap: HBITMAP,
    /// 每帧都要用的字体/画刷：开一次、收一次，别在 33ms 的绘制循环里反复 Create/Delete
    font: HFONT,
    brush: HBRUSH,
}

// GDI 的 DC / 位图是进程级句柄，跨线程搬动没问题；这里只是为了能放进 `Mutex`，
// 真正用它的地方始终是面板线程（抓图、画图都在同一个线程里）。
unsafe impl Send for Shot {}

pub fn is_active() -> bool {
    ACTIVE.load(Ordering::SeqCst)
}

/// 主窗口在启动 / 改设置时调用
pub fn set_enabled(panel: HWND, enabled: bool) {
    ENABLED.store(enabled, Ordering::SeqCst);
    if enabled {
        start_watch(panel);
    } else {
        close();
    }
}

/// 双击 Ctrl 的检测线程：只在功能开着的时候活一套，关掉就退出循环
fn start_watch(panel: HWND) {
    static STARTED: AtomicBool = AtomicBool::new(false);
    if STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    let panel = panel as isize;
    std::thread::spawn(move || {
        let panel = panel as HWND;
        let mut was_down = false;
        let mut last_edge: Option<std::time::Instant> = None;
        let mut esc_was_down = false;
        loop {
            if !ENABLED.load(Ordering::SeqCst) {
                // 功能关着就退出，别留一条空转线程。但先把 STARTED 清掉再确认一次：
                // 如果这中间用户又把功能打开（start_watch 看到 STARTED=true 不会另起线程），
                // 直接 return 会留下「开着但没有检测线程」的死状态。
                STARTED.store(false, Ordering::SeqCst);
                if !ENABLED.load(Ordering::SeqCst) {
                    return;
                }
                if STARTED.swap(true, Ordering::SeqCst) {
                    // 已经有别的线程接手了
                    return;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(POLL_MS));
            let ctrl_down = unsafe { GetAsyncKeyState(VK_CONTROL) < 0 };
            if ctrl_down && !was_down {
                let now = std::time::Instant::now();
                match last_edge {
                    Some(edge) if now.duration_since(edge).as_millis() <= DOUBLE_TAP_MS => {
                        last_edge = None;
                        unsafe {
                            PostMessageW(panel, crate::WM_APP_PRESENTER_TOGGLE, 0, 0);
                        }
                    }
                    _ => last_edge = Some(now),
                }
            }
            was_down = ctrl_down;

            // 放大中按 Esc 退出（这时窗口是点击穿透的，收不到键盘消息，只能轮询）
            if is_active() {
                let esc_down = unsafe { GetAsyncKeyState(VK_ESCAPE) < 0 };
                if esc_down && !esc_was_down {
                    unsafe {
                        PostMessageW(panel, crate::WM_APP_PRESENTER_CLOSE, 0, 0);
                    }
                }
                esc_was_down = esc_down;
            } else {
                esc_was_down = false;
            }
        }
    });
}

const VK_CONTROL: i32 = 0x11;
const VK_ESCAPE: i32 = 0x1B;

/// 开 / 关（Esc 或再双击一次也会走这里）
pub fn toggle() {
    if is_active() {
        close();
    } else {
        open();
    }
}

pub fn close() {
    let hwnd = OVERLAY.swap(0, Ordering::SeqCst) as HWND;
    if !hwnd.is_null() {
        unsafe {
            ShowWindow(hwnd, SW_HIDE);
            DestroyWindow(hwnd);
        }
    }
    ACTIVE.store(false, Ordering::SeqCst);
    if let Some(shot) = SCREEN.lock().unwrap_or_else(|e| e.into_inner()).take() {
        unsafe {
            if !shot.font.is_null() {
                DeleteObject(shot.font as *mut _);
            }
            if !shot.brush.is_null() {
                DeleteObject(shot.brush as *mut _);
            }
            // 位图还选在 DC 里时 DeleteObject 会失败：先删 DC
            DeleteDC(shot.dc);
            DeleteObject(shot.bitmap as *mut _);
        }
    }
}

fn open() {
    if ACTIVE.swap(true, Ordering::SeqCst) {
        return;
    }
    unsafe {
        let Some(shot) = grab_screen() else {
            ACTIVE.store(false, Ordering::SeqCst);
            return;
        };
        // 走一遍日志：万一哪天又黑屏，日志里至少能看出「抓到了多大一张图」
        crate::debug_log(&format!(
            "presenter: 抓图 {}x{}（虚拟屏原点 {},{}）",
            shot.width,
            shot.height,
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
        ));
        *SCREEN.lock().unwrap_or_else(|e| e.into_inner()) = Some(shot);
        HINT.store(1, Ordering::SeqCst);

        let instance = GetModuleHandleW(std::ptr::null());
        let class = wide(CLASS);
        let wc = WNDCLASSW {
            style: 0,
            lpfnWndProc: Some(overlay_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: instance,
            hIcon: crate::tray::shared_icon(),
            hCursor: std::ptr::null_mut(),
            hbrBackground: std::ptr::null_mut(),
            lpszMenuName: std::ptr::null(),
            lpszClassName: class.as_ptr(),
        };
        RegisterClassW(&wc);
        let x = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let y = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let width = GetSystemMetrics(SM_CXVIRTUALSCREEN);
        let height = GetSystemMetrics(SM_CYVIRTUALSCREEN);
        let hwnd = CreateWindowExW(
            // TRANSPARENT = 点击穿透：底下那个程序照常能操作
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT | WS_EX_LAYERED,
            class.as_ptr(),
            wide("演示放大").as_ptr(),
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
            close();
            return;
        }
        // 分层窗口默认不响应鼠标，这里不用额外设置 alpha：内容自己画满
        let alpha: u8 = 255;
        SetLayeredWindowAttributes(hwnd, 0, alpha, LWA_ALPHA);
        OVERLAY.store(hwnd as isize, Ordering::SeqCst);
        ShowWindow(hwnd, SW_SHOW);
        start_repaint(hwnd);
    }
}

/// 每 33ms 让窗口重画一次（鼠标一动，放大区域就跟着走）
fn start_repaint(hwnd: HWND) {
    let handle = hwnd as isize;
    std::thread::spawn(move || {
        while ACTIVE.load(Ordering::SeqCst) {
            let hwnd = handle as HWND;
            if hwnd.is_null() {
                break;
            }
            unsafe {
                InvalidateRect(hwnd, std::ptr::null(), 0);
            }
            std::thread::sleep(std::time::Duration::from_millis(33));
        }
    });
}

/// 把整块虚拟屏幕抓成一张位图
fn grab_screen() -> Option<Shot> {
    unsafe {
        let x = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let y = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let width = GetSystemMetrics(SM_CXVIRTUALSCREEN);
        let height = GetSystemMetrics(SM_CYVIRTUALSCREEN);
        if width <= 0 || height <= 0 {
            return None;
        }
        let screen = GetDC(std::ptr::null_mut());
        if screen.is_null() {
            return None;
        }
        let dc = CreateCompatibleDC(screen);
        let bitmap = CreateCompatibleBitmap(screen, width, height);
        let ok = !dc.is_null() && !bitmap.is_null();
        if ok {
            // 位图必须**一直留在 DC 里**：绘制时 `StretchBlt(..., shot.dc, ...)` 读的就是
            // DC 当前选中的那张图。把位图选回老的默认位图（1×1 单色）再画，
            // 拿到的一定是黑的——这就是「双击放大黑屏」的根因。
            SelectObject(dc, bitmap as HGDIOBJ);
            BitBlt(dc, 0, 0, width, height, screen, x, y, SRCCOPY);
        }
        ReleaseDC(std::ptr::null_mut(), screen);
        if !ok {
            if !dc.is_null() {
                DeleteDC(dc);
            }
            if !bitmap.is_null() {
                DeleteObject(bitmap as *mut _);
            }
            return None;
        }
        // 字体和边框画刷只建一次：绘制循环每 33ms 跑一帧，不能在里面 Create/Delete
        let ui = ui();
        let font_size = -((15.0 * (height as f32 / 1080.0).max(1.0)) as i32);
        let font = CreateFontW(
            font_size,
            0,
            0,
            0,
            600,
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
        let brush = CreateSolidBrush(ui.accent);
        Some(Shot {
            width,
            height,
            dc,
            bitmap,
            font,
            brush,
        })
    }
}

unsafe extern "system" fn overlay_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_PAINT => {
            paint(hwnd);
            0
        }
        WM_DESTROY => 0,
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe fn paint(hwnd: HWND) {
    let mut paint: windows_sys::Win32::Graphics::Gdi::PAINTSTRUCT = std::mem::zeroed();
    let dc = windows_sys::Win32::Graphics::Gdi::BeginPaint(hwnd, &mut paint);
    let mut client: RECT = std::mem::zeroed();
    GetClientRect(hwnd, &mut client);
    let guard = SCREEN.lock().unwrap_or_else(|e| e.into_inner());
    let Some(shot) = guard.as_ref() else {
        windows_sys::Win32::Graphics::Gdi::EndPaint(hwnd, &mut paint);
        return;
    };

    let width = client.right.max(1);
    let height = client.bottom.max(1);
    // 鼠标在屏幕上的位置 → 换算成截图里的坐标
    let mut cursor = POINT { x: 0, y: 0 };
    GetCursorPos(&mut cursor);
    let origin_x = GetSystemMetrics(SM_XVIRTUALSCREEN);
    let origin_y = GetSystemMetrics(SM_YVIRTUALSCREEN);
    let local_x = cursor.x - origin_x;
    let local_y = cursor.y - origin_y;

    // 取源区域：比客户区小 zoom 倍，居中在鼠标上，再夹在截图范围内。
    // 注意截图尺寸可能比客户区小（多屏 DPI 混用 / 窗口被系统拉伸）：
    // clamp 的上下界反过来会 panic，所以先夹住取值上限
    let factor = zoom();
    let source_w = ((width as f32 / factor).round() as i32).clamp(1, shot.width.max(1));
    let source_h = ((height as f32 / factor).round() as i32).clamp(1, shot.height.max(1));
    let source_x = (local_x - source_w / 2).clamp(0, (shot.width - source_w).max(0));
    let source_y = (local_y - source_h / 2).clamp(0, (shot.height - source_h).max(0));

    SetStretchBltMode(dc, HALFTONE);
    windows_sys::Win32::Graphics::Gdi::SetBrushOrgEx(dc, 0, 0, std::ptr::null_mut());
    StretchBlt(
        dc,
        0,
        0,
        width,
        height,
        shot.dc,
        source_x,
        source_y,
        source_w,
        source_h,
        SRCCOPY,
    );

    // 边框 + 倍数提示：字体和画刷都在开窗时建好了，这里只画
    let thickness = (3.0 * (width as f32 / 1920.0).max(1.0)) as i32;
    if !shot.brush.is_null() {
        for band in [
            RECT { left: 0, top: 0, right: width, bottom: thickness },
            RECT { left: 0, top: height - thickness, right: width, bottom: height },
            RECT { left: 0, top: 0, right: thickness, bottom: height },
            RECT { left: width - thickness, top: 0, right: width, bottom: height },
        ] {
            windows_sys::Win32::Graphics::Gdi::FillRect(dc, &band, shot.brush);
        }
    }

    let old = if shot.font.is_null() {
        std::ptr::null_mut()
    } else {
        SelectObject(dc, shot.font as HGDIOBJ)
    };
    SetBkMode(dc, 1);
    SetTextColor(dc, 0x00FF_FFFF);
    let hint = if HINT.load(Ordering::SeqCst) == 1 {
        format!(
            "{}× 演示放大 · 移动鼠标看别处 · 双击 Ctrl 或 Esc 退出",
            zoom()
        )
    } else {
        format!("{}× · 双击 Ctrl 退出", zoom())
    };
    let text: Vec<u16> = hint.encode_utf16().collect();
    TextOutW(dc, thickness + 14, height - thickness - 28, text.as_ptr(), text.len() as i32);
    if !old.is_null() {
        SelectObject(dc, old);
    }

    windows_sys::Win32::Graphics::Gdi::EndPaint(hwnd, &mut paint);
}
