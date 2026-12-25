//! 轻量截图 + 标注（自研，纯 Win32/GDI）。
//!
//! 交互参考 Snow Shot，但代码全部自己写，不引入其 GPL-3.0 实现：
//!   Ctrl+Shift+A / 右键菜单「截图…」
//!   → 全屏遮罩选区（带尺寸提示）
//!   → 编辑窗（椭圆 / 箭头 / 矩形 / 画笔 / 文字 / 马赛克 / OCR，可移动标注、撤销、复制、保存、贴图；
//!     工具栏是微信那种一条图标底栏）
//!
//! 画面全部走 GDI 双缓冲；贴图窗口是置顶无边框窗口。

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows_sys::Win32::Graphics::Dwm::{
    DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS,
};
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CreateBitmap, CreateCompatibleDC, CreateDIBSection, CreateFontW, CreatePen,
    CreateSolidBrush, DeleteDC, DeleteObject, DrawTextW, EndPaint, FillRect, GetDC,
    AlphaBlend, BLENDFUNCTION, GetStockObject, IntersectClipRect, InvalidateRect, LineTo, MoveToEx, Polygon, Polyline,
    ReleaseDC, RestoreDC, SaveDC, SelectObject,
    ScreenToClient, SetBkColor, SetBkMode, SetStretchBltMode, SetTextColor, SetViewportOrgEx, StretchBlt, TextOutW, BITMAPINFO,
    BITMAPINFOHEADER,
    CLEARTYPE_QUALITY, COLORONCOLOR, DEFAULT_CHARSET, DT_CENTER, DT_LEFT, DT_SINGLELINE, DT_VCENTER,
    HALFTONE, HBITMAP, HDC, HFONT, HGDIOBJ, NULL_BRUSH, PAINTSTRUCT, SRCCOPY, TRANSPARENT,
    UpdateWindow,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, ReleaseCapture, SetCapture, SetFocus, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT,
};
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::Foundation::GlobalFree;
use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows_sys::Win32::System::SystemInformation::GetLocalTime as GetLocalTime2;
use windows_sys::Win32::UI::Controls::Dialogs::{
    CommDlgExtendedError, GetSaveFileNameW, OFN_OVERWRITEPROMPT, OFN_PATHMUSTEXIST, OPENFILENAMEW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use crate::theme::{ui_face, wide};

mod annotations;
mod iconexport;
mod specicons;
mod geometry;
mod titlebar;
mod toolbar;

use toolbar::tool_for_letter;
use annotations::*;
pub use iconexport::export as export_icons;
use geometry::*;
use titlebar::draw_title_bar;
use toolbar::draw_toolbar;

const DT_NOPREFIX: u32 = 0x0800;
const WM_MOUSELEAVE: u32 = 0x02A3;
const CF_DIB: u32 = 8;
const CAPTUREBLT: u32 = 0x4000_0000;

const OVERLAY_CLASS: &str = "NetSpeedTaskbarRs.ShotOverlay";
const EDITOR_CLASS: &str = "NetSpeedTaskbarRs.ShotEditor";
const PIN_CLASS: &str = "NetSpeedTaskbarRs.ShotPin";

/// 编辑窗的「小提示该消失了」
const WM_APP_EDITOR_TOAST: u32 = WM_APP + 40;

use crate::WM_APP_SHOT_FIRE;

/// 标记：截图/编辑进行中（面板的自动显示要让路）。
static ACTIVE: AtomicBool = AtomicBool::new(false);
/// Shift+F1 已排队的重复截图：复用 WM_APP_SHOT_FIRE 回到 UI 线程再抓屏，
/// 不另加主窗口消息常量（main.rs 是 CRLF，能不动就不动）
static REPEAT_PENDING: AtomicBool = AtomicBool::new(false);
/// 设置里的取字（OCR）开关：关掉后截图工具栏不出现 OCR，热键也不会触发
static OCR_ENABLED: AtomicBool = AtomicBool::new(false);
/// 设置里填了翻译 Key 之后，工具栏才出现「翻译」
static TRANSLATE_ENABLED: AtomicBool = AtomicBool::new(false);

pub fn set_translate_enabled(enabled: bool) {
    TRANSLATE_ENABLED.store(enabled, Ordering::Relaxed);
}

pub(crate) fn translate_enabled() -> bool {
    TRANSLATE_ENABLED.load(Ordering::Relaxed)
}

pub fn set_ocr_enabled(enabled: bool) {
    OCR_ENABLED.store(enabled, Ordering::Relaxed);
}

fn ocr_enabled() -> bool {
    OCR_ENABLED.load(Ordering::Relaxed)
}

static mut PANEL: HWND = std::ptr::null_mut();
static mut RESTORE_PANEL: bool = false;

pub fn active() -> bool {
    ACTIVE.load(Ordering::Relaxed)
}

/// 选区确认后做什么：进编辑窗，还是直接取字，还是开始录 GIF
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Edit,
    Ocr,
    Gif,
    /// 滚动长截图：选完区域直接开滚，不用先进编辑窗再点工具栏
    Scroll,
}

static mut MODE: Mode = Mode::Edit;
/// 录 GIF 时：选区在屏幕上的位置（物理像素）和帧率
static mut GIF_RECT: (i32, i32, i32, i32) = (0, 0, 0, 0);
static GIF_FPS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(30);
/// 录制画质（libwebp quality）：跟着设置走，下一次录制生效
static GIF_QUALITY: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(65);
/// 录制时长上限（秒）
static GIF_SECONDS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(20);
/// 录屏是否自动运镜（设置里开）
static GIF_AUTO_ZOOM: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// 触发一次截图：先把任务栏面板藏起来（别把自己拍进去），稍等一下再抓屏。
/// Shift+F1：按上次确认的选区再截一张（跳过框选）。还没截过就退回普通截图。
pub fn request_repeat(panel: HWND) {
    if ACTIVE.load(Ordering::SeqCst) || crate::gifrec::is_recording() {
        return;
    }
    let (_, _, w, h) = unsafe { GIF_RECT };
    if w < 8 || h < 8 {
        request(panel);
        return;
    }
    if ACTIVE.swap(true, Ordering::SeqCst) {
        return;
    }
    unsafe {
        MODE = Mode::Edit;
        PANEL = panel;
        RESTORE_PANEL = IsWindowVisible(panel) != 0;
        if RESTORE_PANEL {
            ShowWindow(panel, SW_HIDE);
        }
    }
    REPEAT_PENDING.store(true, Ordering::SeqCst);
    // 和普通截图一样先藏面板、等 DWM 合成完成再抓屏：以前这里是同步直接抓，
    // 面板没藏且 ACTIVE 没置位，截到任务栏区域会把面板自己拍进去、热键还能重入
    let handle = panel as usize;
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(140));
        unsafe {
            PostMessageW(handle as HWND, WM_APP_SHOT_FIRE, 0, 0);
        }
    });
}

/// Shift+F1 的延时抓屏回调：面板已隐藏，按上次区域截图并直接进编辑窗
pub(crate) unsafe fn fire_repeat(panel: HWND) {
    let (x, y, w, h) = GIF_RECT;
    if w < 8 || h < 8 {
        finish_capture();
        return;
    }
    let Some(bitmap) = capture_rect(x, y, w, h) else {
        finish_capture();
        return;
    };
    open_editor(panel, bitmap, GIF_RECT);
}

pub fn request(panel: HWND) {
    start(panel, Mode::Edit);
}

/// 滚动长截图直通车（Ctrl+Shift+W）：框完区域直接开始滚，不经过编辑窗
pub fn request_scroll(panel: HWND) {
    start(panel, Mode::Scroll);
}

/// 截图后直接取字（PaddleOCR）
pub fn request_ocr(panel: HWND) {
    if !ocr_enabled() {
        return;
    }
    start(panel, Mode::Ocr);
}

/// 框一块区域录成 GIF：复用截图那套遮罩选区，选完直接开录。
pub fn request_gif(panel: HWND, fps: u32, quality: u32, seconds: u32, auto_zoom: bool) {
    if crate::gifrec::is_recording() || ACTIVE.load(Ordering::Relaxed) {
        return;
    }
    GIF_FPS.store(fps, Ordering::Relaxed);
    GIF_QUALITY.store(quality.clamp(1, 100), Ordering::Relaxed);
    GIF_SECONDS.store(seconds.clamp(5, 60), Ordering::Relaxed);
    GIF_AUTO_ZOOM.store(auto_zoom, Ordering::Relaxed);
    start(panel, Mode::Gif);
}

fn start(panel: HWND, mode: Mode) {
    if ACTIVE.swap(true, Ordering::SeqCst) {
        return;
    }
    REPEAT_PENDING.store(false, Ordering::SeqCst);

    unsafe {
        MODE = mode;
        PANEL = panel;
        RESTORE_PANEL = IsWindowVisible(panel) != 0;
        if RESTORE_PANEL {
            ShowWindow(panel, SW_HIDE);
        }
        // 用户从哪块屏开始截图，整套窗口（遮罩/编辑器/贴图）就按那块屏的缩放
        let mut cursor = POINT { x: 0, y: 0 };
        GetCursorPos(&mut cursor);
        use_scale_at(cursor);
    }

    // 让 DWM 先完成「面板消失」的合成，再抓屏，否则截图里会残留半个面板
    // 让 DWM 先完成「面板消失」的合成，再抓屏，否则截图里会残留半个面板
    let handle = panel as usize;
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(140));
        unsafe {
            PostMessageW(handle as HWND, WM_APP_SHOT_FIRE, 0, 0);
        }
    });
}
/// 选区确认：按模式进编辑窗 / 直接取字 / 开始录 GIF
unsafe fn deliver(panel: HWND, bitmap: Bitmap) {
    match MODE {
        Mode::Ocr => crate::ocr::recognize_async(panel, bitmap),
        Mode::Gif => crate::gifrec::start(
            panel,
            GIF_RECT,
            GIF_FPS.load(Ordering::Relaxed),
            GIF_QUALITY.load(Ordering::Relaxed),
            GIF_SECONDS.load(Ordering::Relaxed),
            GIF_AUTO_ZOOM.load(Ordering::Relaxed),
        ),
        Mode::Edit => open_editor(panel, bitmap, GIF_RECT),
        Mode::Scroll => crate::scroll::start(panel, bitmap, GIF_RECT),
    }
}

unsafe fn finish_capture() {
    ACTIVE.store(false, Ordering::SeqCst);
    if RESTORE_PANEL && !PANEL.is_null() && IsWindow(PANEL) != 0 {
        ShowWindow(PANEL, SW_SHOWNOACTIVATE);
    }
    RESTORE_PANEL = false;
}

// ---------------------------------------------------------------- 位图

#[derive(Clone)]
pub struct Bitmap {
    pub width: i32,
    pub height: i32,
    /// BGRA，行序自顶向下
    pub pixels: Vec<u8>,
}

impl Bitmap {
    pub(crate) fn new(width: i32, height: i32) -> Self {
        Self {
            width,
            height,
            pixels: vec![0; (width * height * 4).max(1) as usize],
        }
    }

    fn crop(&self, x: i32, y: i32, w: i32, h: i32) -> Bitmap {
        let mut out = Bitmap::new(w, h);
        for row in 0..h {
            let src = ((y + row) * self.width + x) as usize * 4;
            let dst = row as usize * 4 * w as usize;
            let len = w as usize * 4;
            if src + len <= self.pixels.len() && dst + len <= out.pixels.len() {
                out.pixels[dst..dst + len].copy_from_slice(&self.pixels[src..src + len]);
            }
        }
        out
    }
}

fn make_dib(width: i32, height: i32) -> (HDC, HBITMAP, *mut u8) {
    unsafe {
        let screen = GetDC(std::ptr::null_mut());
        let dc = CreateCompatibleDC(screen);
        if dc.is_null() {
            ReleaseDC(std::ptr::null_mut(), screen);
            return (std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut());
        }

        let mut info: BITMAPINFO = std::mem::zeroed();
        info.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
        info.bmiHeader.biWidth = width.max(1);
        info.bmiHeader.biHeight = -height.max(1);
        info.bmiHeader.biPlanes = 1;
        info.bmiHeader.biBitCount = 32;
        info.bmiHeader.biCompression = 0;

        let mut bits: *mut c_void = std::ptr::null_mut();
        let dib = CreateDIBSection(screen, &info, 0, &mut bits, std::ptr::null_mut(), 0);
        if dib.is_null() {
            // 失败时把 DC 也收掉；原来返回 dc 非空、dib 为空，调用方只看 dib 时会漏掉 DC
            DeleteDC(dc);
            ReleaseDC(std::ptr::null_mut(), screen);
            return (std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut());
        }
        SelectObject(dc, dib as HGDIOBJ);
        ReleaseDC(std::ptr::null_mut(), screen);
        (dc, dib, bits as *mut u8)
    }
}

pub(crate) fn capture_rect(x: i32, y: i32, width: i32, height: i32) -> Option<Bitmap> {
    if width <= 0 || height <= 0 {
        return None;
    }

    unsafe {
        let screen = GetDC(std::ptr::null_mut());
        let (dc, dib, bits) = make_dib(width, height);
        if dib.is_null() || dc.is_null() {
            if !dc.is_null() {
                DeleteDC(dc);
            }
            ReleaseDC(std::ptr::null_mut(), screen);
            return None;
        }

        let ok = BitBlt(dc, 0, 0, width, height, screen, x, y, SRCCOPY | CAPTUREBLT) != 0;
        let mut bitmap = Bitmap::new(width, height);
        if ok && !bits.is_null() {
            std::ptr::copy_nonoverlapping(bits, bitmap.pixels.as_mut_ptr(), bitmap.pixels.len());
        }

        DeleteObject(dib as *mut _);
        DeleteDC(dc);
        ReleaseDC(std::ptr::null_mut(), screen);

        if ok {
            Some(bitmap)
        } else {
            None
        }
    }
}

/// 把位图画到任意 DC（1:1 或按 scale 缩放）。
unsafe fn blit_bitmap(dc: HDC, bitmap: &Bitmap, left: i32, top: i32, width: i32, height: i32) {
    let (mem_dc, dib, bits) = make_dib(bitmap.width, bitmap.height);
    if dib.is_null() {
        return;
    }
    if !bits.is_null() {
        std::ptr::copy_nonoverlapping(bitmap.pixels.as_ptr(), bits, bitmap.pixels.len());
    }

    if width == bitmap.width && height == bitmap.height {
        // 贴图/导出 1:1 时直接 BitBlt：HALFTONE StretchBlt 同尺寸也可能做重采样，
        // 而且 BitBlt 更快、像素严格不变
        BitBlt(dc, left, top, width, height, mem_dc, 0, 0, SRCCOPY);
    } else {
        SetStretchBltMode(dc, HALFTONE);
        StretchBlt(
            dc,
            left,
            top,
            width,
            height,
            mem_dc,
            0,
            0,
            bitmap.width,
            bitmap.height,
            SRCCOPY,
        );
    }

    DeleteObject(dib as *mut _);
    DeleteDC(mem_dc);
}

/// 这套窗口（截图遮罩 / 编辑器 / 贴图）所在屏的缩放，打开时定下来
static UI_SCALE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

fn ui_scale() -> f32 {
    let bits = UI_SCALE.load(std::sync::atomic::Ordering::Relaxed);
    if bits == 0 {
        crate::screen_scale()
    } else {
        f32::from_bits(bits)
    }
}

/// 按某个屏幕坐标所在显示器定缩放（多屏缩放不同时，窗口开在哪就按哪算）
fn use_scale_at(point: POINT) {
    UI_SCALE.store(
        crate::scale_at(point).to_bits(),
        std::sync::atomic::Ordering::Relaxed,
    );
}

thread_local! {
    /// 图标导出的额外倍率（平时是 1.0）。导出时放大，线条才够粗。
    static ICON_EXPORT_SCALE: std::cell::Cell<f32> = const { std::cell::Cell::new(1.0) };
}

pub(super) fn icon_export_scale() -> f32 {
    ICON_EXPORT_SCALE.with(|cell| cell.get())
}

pub(super) fn set_icon_export_scale(value: f32) {
    ICON_EXPORT_SCALE.with(|cell| cell.set(value));
}

pub(crate) fn s(value: f32) -> i32 {
    let extra = ICON_EXPORT_SCALE.with(|cell| cell.get());
    (value * ui_scale() * extra).round() as i32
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

thread_local! {
    /// 字体缓存。CreateFontW 要建一份字库，拖拽时每帧都建一次会明显发顿。
    /// 缓存里的句柄常驻，调用方**不要** DeleteObject。
    static FONTS: RefCell<HashMap<(i32, i32, i32), HFONT>> = RefCell::new(HashMap::new());
}

fn cached_font(points: f32, weight: i32) -> HFONT {
    // 缩放也进缓存键：窗口被拖到另一块缩放不同的屏时，字号要重新建，
    // 不然会沿用旧屏那份（偏小/偏大）
    let key = (
        (points * 10.0).round() as i32,
        weight,
        (ui_scale() * 100.0).round() as i32,
    );
    FONTS.with(|cell| {
        if let Some(handle) = cell.borrow().get(&key) {
            return *handle;
        }
        let handle = make_font(points, weight);
        cell.borrow_mut().insert(key, handle);
        handle
    })
}

/// 把位图拷进一个常驻的内存 DC（只做一次，之后每帧直接 blit）。
unsafe fn source_dc(bitmap: &Bitmap) -> Option<(HDC, HBITMAP)> {
    let (dc, dib, bits) = make_dib(bitmap.width, bitmap.height);
    if dc.is_null() || dib.is_null() {
        return None;
    }
    if !bits.is_null() {
        std::ptr::copy_nonoverlapping(bitmap.pixels.as_ptr(), bits, bitmap.pixels.len());
    }
    Some((dc, dib))
}

/// 从常驻 DC 贴到目标：1:1 用 BitBlt（最快），缩放才走 HALFTONE StretchBlt。
unsafe fn blit_cached(
    dc: HDC,
    source: HDC,
    src_w: i32,
    src_h: i32,
    left: i32,
    top: i32,
    width: i32,
    height: i32,
) {
    if src_w == width && src_h == height {
        BitBlt(dc, left, top, width, height, source, 0, 0, SRCCOPY);
    } else {
        SetStretchBltMode(dc, HALFTONE);
        StretchBlt(dc, left, top, width, height, source, 0, 0, src_w, src_h, SRCCOPY);
    }
}

// ---------------------------------------------------------------- 选区遮罩

struct Overlay {
    shot: Bitmap,
    dimmed: Vec<u8>,
    origin: (i32, i32),
    start: Option<POINT>,
    /// 按下但还没拖动：用来区分「单击截窗口」和「拖框选区」
    press: Option<POINT>,
    current: POINT,
    /// 鼠标下自动聚焦的窗口（截图坐标）：没拖动时就是默认选区
    hover: Option<RECT>,
    /// 常驻的整屏画布：每帧只改动选区那几行，不再整屏重新分配 + 拷 14 MB
    canvas: Option<(HDC, HBITMAP, *mut u8)>,
    /// 上一帧的选区（用来把那些行恢复成压暗版本）
    last_rect: Option<RECT>,
    /// 上一帧「宽 × 高」标签胶囊的区域（同样要恢复，不然会叠字/留残影）
    last_label: Option<RECT>,
    /// 放大镜取色用的鼠标位置（截图坐标）
    cursor: POINT,
}

/// 把整屏画布上某块矩形恢复成「压暗版」像素。
unsafe fn restore_rows(bits: *mut u8, dimmed: &[u8], width: i32, height: i32, rect: RECT) {
    let top = rect.top.max(0).min(height);
    let bottom = rect.bottom.max(0).min(height);
    let left = rect.left.max(0).min(width);
    let right = rect.right.max(0).min(width);
    if right <= left || bottom <= top {
        return;
    }

    let len = (right - left) as usize * 4;
    for row in top..bottom {
        let offset = (row * width) as usize * 4 + left as usize * 4;
        if offset + len <= dimmed.len() {
            std::ptr::copy_nonoverlapping(dimmed.as_ptr().add(offset), bits.add(offset), len);
        }
    }
}

/// 把矩形往外扩 `pad` 像素（还原上一帧时把描边/文字的抗锯齿边一起抹掉）。
fn inflate(rect: RECT, pad: i32, width: i32, height: i32) -> RECT {
    RECT {
        left: (rect.left - pad).max(0),
        top: (rect.top - pad).max(0),
        right: (rect.right + pad).min(width),
        bottom: (rect.bottom + pad).min(height),
    }
}

unsafe fn dim_pixels(shot: &Bitmap) -> Vec<u8> {
    let mut out = Vec::with_capacity(shot.pixels.len());
    for pixel in shot.pixels.chunks_exact(4) {
        // 灰度 + 压暗：截图外区域变暗，选区保持原样更醒目
        let gray = (pixel[0] as u32 * 30 + pixel[1] as u32 * 59 + pixel[2] as u32 * 11) / 100;
        let v = (gray * 42 / 100) as u8;
        out.extend_from_slice(&[v, v, v, 255]);
    }
    out
}

fn selection(overlay: &Overlay) -> Option<RECT> {
    // 还没开始拖：用鼠标下自动聚焦的窗口当默认选区（微信那种「点一下截这个窗口」）
    let Some(start) = overlay.start else {
        return overlay.hover;
    };
    let [left, top, right, bottom] = selection_rect(
        (start.x, start.y),
        (overlay.current.x, overlay.current.y),
        overlay.shot.width,
        overlay.shot.height,
    )?;
    Some(RECT {
        left,
        top,
        right,
        bottom,
    })
}

// ---------------------------------------------------------------- 窗口自动聚焦

/// 截图自己的窗口和 shell 的桌面/任务栏不算「目标窗口」。
fn is_not_target(class: &str) -> bool {
    class == OVERLAY_CLASS
        || class == EDITOR_CLASS
        || class == PIN_CLASS
        || class == "NetSpeedTaskbarRs.Panel"
        || class == "NetSpeedTaskbarRs.Hint"
        || class == "NetSpeedTaskbarRs.Menu"
        || class == "Shell_TrayWnd"
        || class == "Shell_SecondaryTrayWnd"
        || class == "Progman"
        || class == "WorkerW"
}

struct WindowQuery {
    point: POINT,
    found: Option<RECT>,
}

/// 鼠标下那个窗口的屏幕矩形（微信那种「自动聚焦窗口」）。
///
/// EnumWindows 按 z-order 从上到下枚举，第一个包含鼠标点、可见且没被 DWM
/// 藏起来的顶层窗口，就是用户实际看到的那个；跳过桌面、任务栏和截图自己的窗口。
unsafe fn window_rect_under(point: POINT) -> Option<RECT> {
    let mut query = WindowQuery {
        point,
        found: None,
    };
    EnumWindows(
        Some(find_window_under),
        &mut query as *mut WindowQuery as isize,
    );
    query.found
}

unsafe extern "system" fn find_window_under(hwnd: HWND, lparam: LPARAM) -> i32 {
    let query = &mut *(lparam as *mut WindowQuery);

    if IsWindowVisible(hwnd) == 0 || IsIconic(hwnd) != 0 {
        return 1;
    }

    let mut class = [0u16; 128];
    let length = GetClassNameW(hwnd, class.as_mut_ptr(), class.len() as i32).max(0) as usize;
    let name = String::from_utf16_lossy(&class[..length]);
    if is_not_target(&name) {
        return 1;
    }

    // 点击穿透的覆盖层（自己画的提示条之类）不是用户想截的对象
    if GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TRANSPARENT != 0 {
        return 1;
    }

    // UWP 切到后台后窗口还在 z-order 里，但 DWM 已经把它藏了
    let mut cloaked = 0_u32;
    if DwmGetWindowAttribute(
        hwnd,
        DWMWA_CLOAKED as u32,
        &mut cloaked as *mut u32 as *mut c_void,
        std::mem::size_of::<u32>() as u32,
    ) == 0
        && cloaked != 0
    {
        return 1;
    }

    let mut rect = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    if GetWindowRect(hwnd, &mut rect) == 0 {
        return 1;
    }

    // 窗口的实际可见边界（不含那圈看不见的拖拽边框）：
    // 最大化窗口的 GetWindowRect 会往外多出十几像素，直接用会截偏、还会被屏幕裁掉一截
    let mut frame: RECT = std::mem::zeroed();
    if DwmGetWindowAttribute(
        hwnd,
        DWMWA_EXTENDED_FRAME_BOUNDS as u32,
        &mut frame as *mut RECT as *mut c_void,
        std::mem::size_of::<RECT>() as u32,
    ) == 0
        && frame.right - frame.left >= 16
        && frame.bottom - frame.top >= 16
    {
        rect = frame;
    }

    if query.point.x < rect.left
        || query.point.x >= rect.right
        || query.point.y < rect.top
        || query.point.y >= rect.bottom
    {
        return 1;
    }

    if rect.right - rect.left < 16 || rect.bottom - rect.top < 16 {
        return 1;
    }

    query.found = Some(rect);
    0 // 找到就停：EnumWindows 是按 z-order 从上层往下的
}

/// 屏幕矩形 → 截图坐标（多屏时截图原点可能不是 0,0）
fn shot_rect(rect: RECT, origin: (i32, i32), width: i32, height: i32) -> Option<RECT> {
    let [left, top, right, bottom] =
        window_to_shot([rect.left, rect.top, rect.right, rect.bottom], origin, width, height)?;
    Some(RECT {
        left,
        top,
        right,
        bottom,
    })
}

fn rect_key(rect: Option<RECT>) -> Option<(i32, i32, i32, i32)> {
    rect.map(|r| (r.left, r.top, r.right, r.bottom))
}

unsafe fn overlay_paint(hwnd: HWND) {
    let state = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Overlay;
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
    let width = state.shot.width;
    let height = state.shot.height;

    let (dc, dib, bits) = match state.canvas {
        Some((dc, dib, bits)) => (dc, dib, bits),
        None => {
            let (dc, dib, bits) = make_dib(width, height);
            if dib.is_null() {
                return;
            }
            if !bits.is_null() {
                // 只铺一次压暗版
                std::ptr::copy_nonoverlapping(state.dimmed.as_ptr(), bits, state.dimmed.len());
            }
            state.canvas = Some((dc, dib, bits));
            (dc, dib, bits)
        }
    };
    let _ = dib;

    if !bits.is_null() {
        // 先把上一帧的选区 + 尺寸标签恢复成压暗版，再把这一帧的选区还原成原始像素。
        // 标签画在选区外面，如果不单独还原，每次重绘都会把字叠一遍——看起来又粗又糊，
        // 换窗口时还会留下上一个尺寸的残影。
        if let Some(rect) = state.last_rect {
            restore_rows(bits, &state.dimmed, width, height, inflate(rect, s(2.0), width, height));
        }
        if let Some(rect) = state.last_label {
            restore_rows(bits, &state.dimmed, width, height, inflate(rect, s(2.0), width, height));
        }

        let current = selection(state);
        if let Some(rect) = current {
            for row in rect.top..rect.bottom {
                let offset = (row * width) as usize * 4;
                let from = offset + rect.left as usize * 4;
                let len = (rect.right - rect.left) as usize * 4;
                std::ptr::copy_nonoverlapping(
                    state.shot.pixels.as_ptr().add(from),
                    bits.add(from),
                    len,
                );
            }
        }
        state.last_rect = current;
    }

    // 选区边框 + 尺寸
    if let Some(rect) = selection(state) {
        let pen = CreatePen(0, s(1.0), 0x00FF_FFFF);
        let old_pen = SelectObject(dc, pen as HGDIOBJ);
        let brush = GetStockObject(NULL_BRUSH);
        let old_brush = SelectObject(dc, brush);
        windows_sys::Win32::Graphics::Gdi::Rectangle(dc, rect.left, rect.top, rect.right, rect.bottom);
        SelectObject(dc, old_brush);
        SelectObject(dc, old_pen);
        DeleteObject(pen as *mut _);

        let label = format!("{} × {}", rect.right - rect.left, rect.bottom - rect.top);
        let font = cached_font(9.0, 700);
        let old_font = SelectObject(dc, font as HGDIOBJ);
        let text_w = wide_width(dc, &label);
        let pad_x = s(7.0);
        let pill_w = (text_w + pad_x * 2).max(s(40.0));
        let pill_h = s(20.0);
        // 选区贴右边缘时标签原来直接顶到 rect.left，宽度被画布裁掉、尺寸数字看不全；
        // 夹进画布内，宁可盖住一点选区也要让数字完整
        let pill_left = rect.left.max(0).min((width - pill_w).max(0));
        let pill_top = (rect.top - s(24.0)).max(0);
        let pill = RECT {
            left: pill_left,
            top: pill_top,
            right: pill_left + pill_w,
            bottom: pill_top + pill_h,
        };

        // 深色胶囊打底：白字直接画在花花绿绿的壁纸/窗口上会发虚，也容易糊成一片
        let fill = 0x0018_1818;
        round_rect_aa(dc, &pill, s(5.0), fill, fill);

        SetBkMode(dc, TRANSPARENT as i32);
        SetTextColor(dc, 0x00FF_FFFF);

        let mut label_rect = RECT {
            left: pill.left + pad_x,
            top: pill.top,
            right: pill.right - pad_x,
            bottom: pill.bottom,
        };
        DrawTextW(
            dc,
            wide(&label).as_ptr(),
            -1,
            &mut label_rect,
            DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
        );

        SelectObject(dc, old_font);
        state.last_label = Some(pill);
    }

    let mut ps: PAINTSTRUCT = std::mem::zeroed();
    let hdc = BeginPaint(hwnd, &mut ps);
    BitBlt(hdc, 0, 0, width, height, dc, 0, 0, SRCCOPY);
    // 放大镜直接画在窗口 DC 上，不去动常驻画布（每帧重画，不会有残影）
    draw_loupe(hdc, state);
    EndPaint(hwnd, &mut ps);
}

/// 微信那种放大镜：光标附近放大 8 倍、画格子、标中心像素，下面给坐标和色值
unsafe fn draw_loupe(dc: HDC, state: &Overlay) {
    let (cx, cy) = (state.cursor.x, state.cursor.y);
    if cx < 0 || cy < 0 || cx >= state.shot.width || cy >= state.shot.height {
        return;
    }

    let zoom = s(4.0).max(3);
    let cells = 19;
    let grid = cells * zoom;
    let pad = s(1.0);
    let info_h = s(72.0);
    let width = (grid + pad * 2).max(s(150.0));
    let height = grid + pad * 2 + info_h;

    // 默认放鼠标右下，贴边就翻到另一侧
    let gap = s(26.0);
    let mut left = cx + gap;
    let mut top = cy + gap;
    if left + width > state.shot.width {
        left = cx - gap - width;
    }
    if top + height > state.shot.height {
        top = cy - gap - height;
    }
    let left = left.max(0).min((state.shot.width - width).max(0));
    let top = top.max(0).min((state.shot.height - height).max(0));

    // 面板：浅色圆角底 + 细边框
    let panel = 0x00F7_F8FA;
    let border = 0x00D8_DCE0;
    round_rect_aa(
        dc,
        &RECT {
            left,
            top,
            right: left + width,
            bottom: top + height,
        },
        s(8.0),
        panel,
        border,
    );

    let half = cells / 2;
    let mut sample = vec![0u8; (cells * cells * 4) as usize];
    for row in 0..cells {
        for col in 0..cells {
            let sx = (cx - half + col).clamp(0, state.shot.width - 1);
            let sy = (cy - half + row).clamp(0, state.shot.height - 1);
            let src = ((sy * state.shot.width + sx) as usize) * 4;
            let dst = ((row * cells + col) as usize) * 4;
            sample[dst..dst + 4].copy_from_slice(&state.shot.pixels[src..src + 4]);
        }
    }

    let screen = GetDC(std::ptr::null_mut());
    let memory = CreateCompatibleDC(screen);
    let old_bitmap = SelectObject(
        memory,
        CreateBitmap(cells, cells, 1, 32, sample.as_ptr() as *const _) as HGDIOBJ,
    );
    let saved = SaveDC(dc);
    IntersectClipRect(dc, left + pad, top + pad, left + pad + grid, top + pad + grid);
    SetStretchBltMode(dc, COLORONCOLOR);
    StretchBlt(
        dc,
        left + pad,
        top + pad,
        grid,
        grid,
        memory,
        0,
        0,
        cells,
        cells,
        SRCCOPY,
    );
    RestoreDC(dc, saved);
    let bitmap = SelectObject(memory, old_bitmap);
    DeleteObject(bitmap as *mut _);
    DeleteDC(memory);
    ReleaseDC(std::ptr::null_mut(), screen);

    // 网格线
    let grid_pen = CreatePen(0, 1, 0x00C8_CDD2);
    let old = SelectObject(dc, grid_pen as HGDIOBJ);
    for index in 1..cells {
        let x = left + pad + index * zoom;
        MoveToEx(dc, x, top + pad, std::ptr::null_mut());
        LineTo(dc, x, top + pad + grid);
        let y = top + pad + index * zoom;
        MoveToEx(dc, left + pad, y, std::ptr::null_mut());
        LineTo(dc, left + pad + grid, y);
    }
    SelectObject(dc, old);
    DeleteObject(grid_pen as *mut _);

    // 中心像素：套一个白框，一眼看出取的是哪个点
    let center = CreatePen(0, s(1.6).max(1), 0x00FF_FFFF);
    let old = SelectObject(dc, center as HGDIOBJ);
    let box_left = left + pad + half * zoom;
    let box_top = top + pad + half * zoom;
    MoveToEx(dc, box_left, box_top, std::ptr::null_mut());
    LineTo(dc, box_left + zoom, box_top);
    LineTo(dc, box_left + zoom, box_top + zoom);
    LineTo(dc, box_left, box_top + zoom);
    LineTo(dc, box_left, box_top);
    SelectObject(dc, old);
    DeleteObject(center as *mut _);

    // 下面写坐标 / 色值
    let index = ((cy * state.shot.width + cx) as usize) * 4;
    let pixel = &state.shot.pixels[index..index + 3];
    let hex = format!("#{:02X}{:02X}{:02X}", pixel[2], pixel[1], pixel[0]);
    let screen_x = state.origin.0 + cx;
    let screen_y = state.origin.1 + cy;

    SetBkMode(dc, TRANSPARENT as i32);
    SetTextColor(dc, 0x0030_3438);
    let font = cached_font(9.0, 400);
    let old_font = SelectObject(dc, font as HGDIOBJ);
    let line = s(22.0);
    let mut text_top = top + pad + grid + s(6.0);

    for (label, value) in [
        ("坐标", format!("{screen_x}, {screen_y}")),
        ("色值", hex.clone()),
    ] {
        let mut rect = RECT {
            left: left + s(10.0),
            top: text_top,
            right: left + width - s(10.0),
            bottom: text_top + line,
        };
        DrawTextW(
            dc,
            wide(label).as_ptr(),
            -1,
            &mut rect,
            DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
        );
        let mut value_rect = RECT {
            left: left + s(52.0),
            ..rect
        };
        DrawTextW(
            dc,
            wide(&value).as_ptr(),
            -1,
            &mut value_rect,
            DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
        );
        text_top += line;
    }

    SetTextColor(dc, 0x0080_868C);
    let small = cached_font(8.5, 400);
    SelectObject(dc, small as HGDIOBJ);
    let mut hint = RECT {
        left: left + s(10.0),
        top: text_top,
        right: left + width - s(10.0),
        bottom: text_top + line,
    };
    DrawTextW(
        dc,
        wide("按 Ctrl+C 复制色值").as_ptr(),
        -1,
        &mut hint,
        DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
    );
    SelectObject(dc, old_font);
}


unsafe extern "system" fn overlay_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_LBUTTONDOWN => {
            let state = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Overlay;
            if !state.is_null() {
                let mut point = POINT { x: 0, y: 0 };
                GetCursorPos(&mut point);
                let state = &mut *state;
                let press = POINT {
                    x: (point.x - state.origin.0).clamp(0, state.shot.width),
                    y: (point.y - state.origin.1).clamp(0, state.shot.height),
                };
                // 先不急着开始拖：没移动就是「单击截取高亮窗口」
                state.press = Some(press);
                state.current = press;
                state.start = None;
                SetCapture(hwnd);
            }
            0
        }
        WM_MOUSEMOVE => {
            let state = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Overlay;
            if !state.is_null() {
                let mut point = POINT { x: 0, y: 0 };
                GetCursorPos(&mut point);
                let state = &mut *state;
                let current = POINT {
                    x: (point.x - state.origin.0).clamp(0, state.shot.width),
                    y: (point.y - state.origin.1).clamp(0, state.shot.height),
                };

                if let Some(press) = state.press {
                    // 移动超过阈值才算框选，否则这次按下/抬起就是「点选窗口」
                    if state.start.is_none() {
                        let dx = current.x - press.x;
                        let dy = current.y - press.y;
                        let threshold = s(3.0).max(2);
                        if dx * dx + dy * dy >= threshold * threshold {
                            state.start = Some(press);
                        }
                    }
                    if state.start.is_some() {
                        state.current = current;
                        state.cursor = current;
                        InvalidateRect(hwnd, std::ptr::null(), 0);
                    }
                } else {
                    // 没按下：跟着鼠标换高亮窗口，同时让放大镜跟着走
                    let hover = window_rect_under(point)
                        .and_then(|rect| shot_rect(rect, state.origin, state.shot.width, state.shot.height));
                    let moved = state.cursor.x != current.x || state.cursor.y != current.y;
                    state.cursor = current;
                    if rect_key(hover) != rect_key(state.hover) || moved {
                        state.hover = hover;
                        InvalidateRect(hwnd, std::ptr::null(), 0);
                    }
                }
            }
            0
        }
        WM_LBUTTONUP => {
            ReleaseCapture();
            let state = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Overlay;
            if !state.is_null() {
                let state = &mut *state;
                // 拖过就用手画的框，没拖就截鼠标下高亮的窗口
                let rect = if state.start.is_some() {
                    selection(state)
                } else {
                    state.hover
                };
                state.press = None;
                state.start = None;

                if let Some(rect) = rect {
                    let cropped = state.shot.crop(
                        rect.left,
                        rect.top,
                        rect.right - rect.left,
                        rect.bottom - rect.top,
                    );
                    GIF_RECT = (
                        state.origin.0 + rect.left,
                        state.origin.1 + rect.top,
                        rect.right - rect.left,
                        rect.bottom - rect.top,
                    );
                    let panel = PANEL;
                    DestroyWindow(hwnd);
                    deliver(panel, cropped);
                }
            }
            0
        }
        WM_RBUTTONUP | WM_MBUTTONUP => {
            DestroyWindow(hwnd);
            0
        }
        WM_SETCURSOR => {
            SetCursor(LoadCursorW(std::ptr::null_mut(), IDC_CROSS));
            1
        }
        WM_KEYDOWN => {
            match wparam as u32 {
                // S：就地切成「1:1 正方形」选区（菜单里的「正方形截图」是直接带着这个状态进来）
                // Esc / 右键 = 取消
                0x1B => {
                    DestroyWindow(hwnd);
                }
                // Ctrl+C = 复制放大镜中心那一点的色值
                0x43 => {
                    let state = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Overlay;
                    if !state.is_null() && GetKeyState(0x11) < 0 {
                        let state = &*state;
                        let (cx, cy) = (state.cursor.x, state.cursor.y);
                        if cx >= 0
                            && cy >= 0
                            && cx < state.shot.width
                            && cy < state.shot.height
                        {
                            let index = ((cy * state.shot.width + cx) as usize) * 4;
                            let pixel = &state.shot.pixels[index..index + 3];
                            let hex = format!(
                                "#{:02X}{:02X}{:02X}",
                                pixel[2], pixel[1], pixel[0]
                            );
                            let _ = crate::ocr::copy_text(&hex);
                        }
                    }
                }
                // Enter = 用当前选区
                0x0D => {
                    let state = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Overlay;
                    if !state.is_null() {
                        let state = &mut *state;
                        if let Some(rect) = selection(state) {
                            let cropped = state.shot.crop(
                                rect.left,
                                rect.top,
                                rect.right - rect.left,
                                rect.bottom - rect.top,
                            );
                            GIF_RECT = (
                                state.origin.0 + rect.left,
                                state.origin.1 + rect.top,
                                rect.right - rect.left,
                                rect.bottom - rect.top,
                            );
                            let panel = PANEL;
                            DestroyWindow(hwnd);
                            deliver(panel, cropped);
                        }
                    }
                }
                _ => {}
            }
            0
        }
        WM_ERASEBKGND => 1,
        WM_PAINT => {
            overlay_paint(hwnd);
            0
        }
        WM_DESTROY => {
            let state = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Overlay;
            if !state.is_null() {
                let state = Box::from_raw(state);
                if let Some((dc, dib, _)) = state.canvas {
                    DeleteObject(dib as *mut _);
                    DeleteDC(dc);
                }
                drop(state);
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            }
            finish_capture();
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// 抓屏并铺开选区遮罩。
pub unsafe fn begin(panel: HWND) {
    // Shift+F1 重复上次区域：和普通截图共用「延时 PostMessage 回 UI 线程」的入口，
    // 但跳过遮罩直接按上次区域抓屏开编辑窗
    if REPEAT_PENDING.swap(false, Ordering::SeqCst) {
        fire_repeat(panel);
        return;
    }
    PANEL = panel;

    let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
    let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
    let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1);
    let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1);

    let Some(shot) = capture_rect(vx, vy, vw, vh) else {
        finish_capture();
        return;
    };

    let instance = GetModuleHandleW(std::ptr::null());
    let class = wide(OVERLAY_CLASS);
    let wc = WNDCLASSW {
        style: 0,
        lpfnWndProc: Some(overlay_proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: instance,
        hIcon: std::ptr::null_mut(),
        hCursor: LoadCursorW(std::ptr::null_mut(), IDC_CROSS),
        hbrBackground: std::ptr::null_mut(),
        lpszMenuName: std::ptr::null(),
        lpszClassName: class.as_ptr(),
    };
    RegisterClassW(&wc);

    let dimmed = dim_pixels(&shot);

    // 打开遮罩前先看鼠标压在哪个窗口上：直接把它当成默认选区
    let mut cursor = POINT { x: 0, y: 0 };
    GetCursorPos(&mut cursor);
    // 多屏不同缩放时，遮罩的放大镜/尺寸标签要按鼠标所在屏的 DPI 算，不能沿用面板那块屏的
    use_scale_at(cursor);
    let hover = window_rect_under(cursor).and_then(|rect| shot_rect(rect, (vx, vy), vw, vh));
    // 初始放大镜要落在真实鼠标位置：原来 cursor 先写死成屏幕中心，
    // 用户不移动鼠标就按热键时，第一帧放大镜会显示屏幕中心而不是光标下像素
    let pointer = POINT {
        x: (cursor.x - vx).clamp(0, (vw - 1).max(0)),
        y: (cursor.y - vy).clamp(0, (vh - 1).max(0)),
    };

    let state = Box::into_raw(Box::new(Overlay {
        shot,
        dimmed,
        origin: (vx, vy),
        start: None,
        press: None,
        current: pointer,
        hover,
        canvas: None,
        last_rect: None,
        last_label: None,
        cursor: pointer,
    }));

    let hwnd = CreateWindowExW(
        WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
        class.as_ptr(),
        wide("截图").as_ptr(),
        WS_POPUP | WS_VISIBLE,
        vx,
        vy,
        vw,
        vh,
        std::ptr::null_mut(),
        std::ptr::null_mut(),
        instance,
        std::ptr::null(),
    );

    if hwnd.is_null() {
        drop(Box::from_raw(state));
        finish_capture();
        return;
    }

    SetWindowLongPtrW(hwnd, GWLP_USERDATA, state as isize);
    // 编辑窗不加 DWM 圆角：圆角会把图片的四个角切掉，描边看起来就只剩四条边中间一段
    crate::ui::square_corners(hwnd);
    ShowWindow(hwnd, SW_SHOW);
    SetForegroundWindow(hwnd);
    SetFocus(hwnd);
    UpdateWindow(hwnd);
}

// ---------------------------------------------------------------- 编辑窗

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tool {
    /// 没选任何工具：可以拖动已有标注，空白处拖动平移图片
    None,
    /// 选择 / 移动：拖动已有标注改位置，空白处拖动平移图片
    Move,
    Arrow,
    Rect,
    /// 正方形画框（拖出来宽高始终一样）
    Square,
    /// 空心椭圆（微信那排第一个）
    Ellipse,
    /// 直线
    Line,
    Pen,
    /// 高亮笔：半透明黄，压在字上面还能看清
    Marker,
    /// 聚光灯：拖出一块，其余压暗
    Spotlight,
    /// 序号：点一下放一个自动递增的圆标
    Numbered,
    /// 橡皮：点哪条删哪条
    Eraser,
    Text,
    Mosaic,
    /// 拖框选一块区域做 OCR
    Ocr,
    /// 拖框选一块区域：OCR 后发给 ChatGPT / DeepSeek 翻译
    Translate,
}

#[derive(Clone, PartialEq)]
enum Shape {
    Arrow {
        a: (i32, i32),
        b: (i32, i32),
        stroke: u8,
    },
    Rect {
        a: (i32, i32),
        b: (i32, i32),
        stroke: u8,
    },
    Square {
        a: (i32, i32),
        b: (i32, i32),
        stroke: u8,
    },
    Ellipse {
        a: (i32, i32),
        b: (i32, i32),
        stroke: u8,
    },
    Line {
        a: (i32, i32),
        b: (i32, i32),
        stroke: u8,
    },
    Marker {
        points: Vec<(i32, i32)>,
        stroke: u8,
    },
    Spotlight {
        a: (i32, i32),
        b: (i32, i32),
    },
    Numbered {
        at: (i32, i32),
        n: i32,
    },
    Pen {
        points: Vec<(i32, i32)>,
        stroke: u8,
    },
    Text {
        at: (i32, i32),
        text: String,
    },
    Mosaic {
        a: (i32, i32),
        b: (i32, i32),
        stroke: u8,
    },
}

/// 描边浓淡：细 / 中 / 粗（倍数）
const STROKE_LABELS: [&str; 3] = ["细", "中", "粗"];
const STROKE_FACTORS: [f32; 3] = [1.0, 1.8, 3.0];

fn stroke_width(scale: f32, stroke: u8) -> i32 {
    let factor = STROKE_FACTORS[stroke.min(2) as usize];
    ((2.0 * factor) * scale).round().max(2.0) as i32
}

/// 序号红圈的显示半径：低倍缩放下最小 7 显示像素（见 draw_numbered）
fn numbered_display_radius(scale: f32) -> f32 {
    (11.0 * scale.abs()).round().max(7.0)
}

/// 序号红圈在图片坐标下的半径：命中/夹取必须和实际绘制的 round 结果一致，
/// 不能单独用未取整的 11 或 7/scale 各算一份（中低缩放下最多差近 0.5 显示像素）
fn numbered_radius(scale: f32) -> f32 {
    numbered_display_radius(scale) / scale.abs().max(1e-4)
}

/// 马赛克格子也跟着浓淡走：细 = 格子更小（更细的码）
fn mosaic_block(scale: f32, stroke: u8) -> i32 {
    let factor = [6.0, 8.0, 12.0][stroke.min(2) as usize];
    (factor * scale).round().max(4.0) as i32
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Action {
    /// 置顶开关（默认关）
    Topmost,
    /// 描边浓淡切换（细 / 中 / 粗）
    Stroke,
    Tool(Tool),
    /// 顺时针转 90°
    Rotate,
    /// 美化开关（导出/复制时加留白和背景）
    Beautify,
    Undo,
    Redo,
    Copy,
    Save,
    Pin,
    /// 滚动截图：拿当前这块的区域继续往下滚，拼成长图
    Scroll,
    /// 完成：复制到剪贴板 + 关窗（微信那条栏最右边的 ✓）
    Done,
    Minimize,
    Close,
}

struct TextEdit {
    hwnd: HWND,
    at: (i32, i32),
    /// 拖出来的框宽（图片坐标），输入时画框用
    width: i32,
}

/// 正在拖动的已有标注：索引、按下时的图片坐标、拖动前的快照
struct MoveDrag {
    index: usize,
    origin: (i32, i32),
    original: Shape,
}

/// 一步撤销要恢复的完整编辑状态
#[derive(Clone)]
struct HistoryState {
    shapes: Vec<Shape>,
    next_number: i32,
}

/// 这次平移是哪个键发起的：只有发起平移的那个键抬起才结束平移
const PAN_NONE: u8 = 0;
const PAN_LEFT: u8 = 1;
const PAN_RIGHT: u8 = 2;
const PAN_MIDDLE: u8 = 3;

struct Editor {
    base: Bitmap,
    /// 这块图在屏幕上的位置（滚动截图要按这个位置继续抓屏）
    screen: (i32, i32, i32, i32),
    /// 打开窗口时算出来的「适配缩放」，= 1 倍时的 scale
    base_scale: f32,
    /// 用户放大/缩小的倍数（1.0 = 适配）
    zoom: f32,
    /// 左键拖拽平移：起点 + 起始的 image_left/top
    pan: Option<((i32, i32), (i32, i32))>,
    /// 这次平移由哪个键发起（PAN_*）：混按多个鼠标键时，只有发起的那个键抬起才结束平移
    pan_source: u8,
    shapes: Vec<Shape>,
    /// 撤销历史：每次改动前存一份状态快照，画、删、移动都能撤销（序号也一起恢复）
    history: Vec<HistoryState>,
    /// 重做历史：撤销时把改动前的快照放进来，做了新改动就清空
    future: Vec<HistoryState>,
    /// 正在拖动已有标注
    moving: Option<MoveDrag>,
    /// 正在主动调用 ReleaseCapture：同步收到的 WM_CAPTURECHANGED 不该清掉待收笔状态
    releasing: bool,
    /// 下一个序号
    next_number: i32,
    /// 美化：导出时加留白、背景和圆角
    beautify: bool,
    /// 顶部窗口栏高度（拖窗口用）
    title_h: i32,
    /// 顶部窗口栏的实际矩形（宽度跟图片一致）
    title_rect: RECT,
    /// 图片下方的带子高度（工具栏浮在这条带子里）
    bottom_strip: i32,
    /// 诊断用：只探测一次窗口顶部压着什么
    probed: bool,
    /// 底栏的矩形（客户区坐标）：按钮命中判定只在这块里做，
    /// 免得别处的残影/旧矩形把画布上的点击吞掉
    bar: RECT,
    tool: Tool,
    scale: f32,
    image_left: i32,
    image_top: i32,
    drag_from: Option<(i32, i32)>,
    drag_to: Option<(i32, i32)>,
    pen_points: Vec<(i32, i32)>,
    text: Option<TextEdit>,
    /// 描边浓淡：0 细 / 1 中 / 2 粗
    stroke: u8,
    buttons: Vec<(RECT, Action)>,
    /// 正按着哪个按钮（按下高亮、松开才执行）
    pressed: Option<Action>,
    /// 鼠标停在哪个按钮上（图标没有文字，靠它弹小标签）
    hover: Option<Action>,
    /// 当前悬停小标签的矩形：它弹在工具栏上方，可能超出图片/底栏区域，
    /// 画窗口区域时要把它并进去，否则窄截图两侧按钮的标签会被窗口区域裁掉
    tooltip_rect: RECT,
    /// 底部 toast 胶囊的矩形：它跨在图片和底栏之间的 3px 缝上，
    /// 也要并进窗口区域，否则中间会被透明缝切掉、窄图两侧也会被裁
    toast_rect: RECT,
    /// 底部小提示（复制成功之类），带出现时间
    toast: Option<(String, std::time::Instant)>,
    /// 是否置顶（默认关，截图完不挡别的窗口）
    topmost: bool,
    /// 原图只拷进内存 DC 一次，之后每帧直接 blit
    source: Option<(HDC, HBITMAP)>,
    /// 客户区双缓冲（尺寸变了才重建）
    back: Option<(HDC, HBITMAP, i32, i32)>,
}

impl Default for Editor {
    fn default() -> Self {
        Self {
            base: Bitmap::new(1, 1),
            screen: (0, 0, 0, 0),
            base_scale: 1.0,
            zoom: 1.0,
            pan: None,
            pan_source: PAN_NONE,
            shapes: Vec::new(),
            history: Vec::new(),
            future: Vec::new(),
            moving: None,
            releasing: false,
            next_number: 1,
            beautify: false,
            title_h: 0,
            title_rect: RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            },
            bottom_strip: 0,
            probed: false,
            bar: RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            },
            tool: Tool::None,
            scale: 1.0,
            image_left: 0,
            image_top: 0,
            drag_from: None,
            drag_to: None,
            pen_points: Vec::new(),
            text: None,
            stroke: 0,
            buttons: Vec::new(),
            pressed: None,
            hover: None,
            tooltip_rect: RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            },
            toast_rect: RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            },
            toast: None,
            topmost: false,
            source: None,
            back: None,
        }
    }
}

const ANNOT: u32 = 0x003A_3AE0; // 0x00BBGGRR，红
/// 序号的底色（微信那个红）
const NUMBER_RED: u32 = 0x0040_43E6;

fn editor_state(hwnd: HWND) -> *mut Editor {
    unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Editor }
}

/// 抬起发起平移的那个鼠标键才结束平移；别的键（或根本没在平移）直接忽略，
/// 不能顺手 ReleaseCapture，否则会把左键正在进行的拖拽/绘制打断。
unsafe fn end_pan(hwnd: HWND, source: u8) {
    let editor = editor_state(hwnd);
    if editor.is_null() {
        return;
    }
    let editor = &mut *editor;
    if editor.pan.is_none() || editor.pan_source != source {
        return;
    }
    editor.pan = None;
    editor.pan_source = PAN_NONE;
    release_capture_self(hwnd);
    InvalidateRect(hwnd, std::ptr::null(), 0);
}

/// 从 lParam 拆出有符号坐标。
/// 鼠标捕获时客户区坐标可能为负（拖出窗口左/上边）；WM_NCHITTEST 和 WM_MOUSEWHEEL 里
/// 放的是屏幕坐标，副屏在主屏左/上方时也是负数。直接 `& 0xFFFF` 会变成 6 万多，导致错位。
fn lparam_point(lparam: LPARAM) -> (i32, i32) {
    ((lparam as i16) as i32, ((lparam >> 16) as i16) as i32)
}

/// 自己调 ReleaseCapture：会同步触发 WM_CAPTURECHANGED，打个标记让处理器放行，
/// 由调用方（WM_LBUTTONUP / WM_RBUTTONUP / 标题栏拖动）自己收尾。
unsafe fn release_capture_self(hwnd: HWND) {
    let editor = editor_state(hwnd);
    if !editor.is_null() {
        (*editor).releasing = true;
    }
    ReleaseCapture();
    if !editor.is_null() {
        (*editor).releasing = false;
    }
}

/// 底部小提示：显示 1.4 秒后自己消失。
///
/// 本进程里 `SetTimer` / `WM_TIMER` 不触发（见 README），所以用线程睡完再投递消息。
fn show_toast(hwnd: HWND, text: &str) {
    unsafe {
        let editor = editor_state(hwnd);
        if editor.is_null() {
            return;
        }
        (*editor).toast = Some((text.to_string(), std::time::Instant::now()));
        InvalidateRect(hwnd, std::ptr::null(), 0);
    }

    let raw = hwnd as isize;
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(1400));
        unsafe {
            PostMessageW(raw as HWND, WM_APP_EDITOR_TOAST, 0, 0);
        }
    });
}

fn text_of_action(action: Action) -> &'static str {
    match action {
        Action::Tool(Tool::None) => "",
        Action::Tool(Tool::Move) => "移动",
        Action::Tool(Tool::Arrow) => "箭头",
        Action::Tool(Tool::Rect) => "矩形",
        Action::Tool(Tool::Square) => "正方形",
        Action::Tool(Tool::Ellipse) => "椭圆",
        Action::Tool(Tool::Line) => "直线",
        Action::Tool(Tool::Marker) => "高亮",
        Action::Tool(Tool::Spotlight) => "聚光灯",
        Action::Tool(Tool::Numbered) => "序号",
        Action::Tool(Tool::Eraser) => "橡皮",
        Action::Tool(Tool::Pen) => "画笔",
        Action::Tool(Tool::Text) => "文字",
        Action::Tool(Tool::Mosaic) => "马赛克",
        Action::Tool(Tool::Ocr) => "OCR",
        Action::Tool(Tool::Translate) => "翻译",
        Action::Undo => "撤销",
        Action::Redo => "重做",
        Action::Rotate => "旋转",
        Action::Beautify => "美化",
        Action::Copy => "复制",
        Action::Save => "保存",
        Action::Stroke => "浓淡",
        Action::Topmost => "置顶",
        Action::Pin => "贴图",
        Action::Scroll => "滚动截图",
        Action::Done => "完成",
        Action::Minimize => "最小化",
        Action::Close => "取消",
    }
}

/// 图形都存「图片坐标」，画到窗口上要乘显示缩放。
///
/// 大图（整屏截图）会被缩到工作区的 85% 显示，之前只平移没缩放，
/// 箭头 / 矩形就会画在离左上角更近的地方 —— 用户看到的「标注错位」就是这个。
fn scaled(point: (i32, i32), scale: f32) -> (i32, i32) {
    (
        (point.0 as f32 * scale).round() as i32,
        (point.1 as f32 * scale).round() as i32,
    )
}

/// 把拖拽的两个点补成正方形：边长取长边，方向跟着终点走
fn squared(a: (i32, i32), b: (i32, i32)) -> (i32, i32) {
    let dx = b.0 - a.0;
    let dy = b.1 - a.1;
    let side = dx.abs().max(dy.abs());
    (
        a.0 + if dx < 0 { -side } else { side },
        a.1 + if dy < 0 { -side } else { side },
    )
}

/// 客户区首选宽度：装得下图片和整条工具栏，并给工具栏两侧各留 s(8) 的边距。
/// open_editor / fit_window / 换屏重排 / 绘制兜底都用它，避免各算各的导致窗口反复长胖。
fn preferred_client_width(image_w: i32) -> i32 {
    image_w.max(toolbar_width() + s(16.0)).max(s(240.0))
}

/// 让窗口刚好装下「当前缩放下的图 + 标题栏 + 底栏」。
/// 缩放、旋转之后都调一次：不然图缩了窗口还留着，底下就是一大片空白。
unsafe fn fit_window_to_image(hwnd: HWND, editor: &mut Editor) {
    // 用窗口中心所在显示器的工作区：用户可能把鼠标甩到另一块屏上再滚轮缩放，
    // 按光标所在屏算会把窗口挪到另一块屏去
    let mut rect: RECT = std::mem::zeroed();
    GetWindowRect(hwnd, &mut rect);
    let anchor = POINT {
        x: (rect.left + rect.right) / 2,
        y: (rect.top + rect.bottom) / 2,
    };
    let work = crate::work_area_at(anchor);
    let max_w = (work.right - work.left - s(24.0)).max(s(320.0));
    let max_h = ((work.bottom - work.top) - s(48.0)).max(s(240.0));

    let image_w = (editor.base.width as f32 * editor.scale).round() as i32;
    let image_h = (editor.base.height as f32 * editor.scale).round() as i32;
    // 窗口高度要算上顶部标题栏：漏了它会让窗口矮 30px，图片底部被裁掉
    let margin = editor.title_h + editor.bottom_strip;
    let mut width = preferred_client_width(image_w).min(max_w);
    let mut height = image_h + margin;
    if height > max_h {
        height = max_h;
    }
    width = width.max(s(240.0));

    let mut x = rect.left;
    let mut y = rect.top;
    // 左/上也要夹：窗口被拖到屏幕左/上方一部分出界后再缩放，不能继续留在外面
    if x < work.left {
        x = work.left;
    }
    if y < work.top {
        y = work.top;
    }
    if x + width > work.right {
        x = (work.right - width).max(work.left);
    }
    if y + height > work.bottom {
        y = (work.bottom - height).max(work.top);
    }
    SetWindowPos(
        hwnd,
        std::ptr::null_mut(),
        x,
        y,
        width,
        height,
        SWP_NOZORDER | SWP_NOACTIVATE,
    );

    let mut client: RECT = std::mem::zeroed();
    GetClientRect(hwnd, &mut client);
    clamp_image(editor, client);
}

/// 顺时针转 90°：图转、图形坐标跟着转、再按显示区重新适配
unsafe fn rotate_editor(hwnd: HWND, editor: &mut Editor) {
    let (width, height) = (editor.base.width, editor.base.height);
    if width <= 0 || height <= 0 {
        return;
    }
    // 转之前先把还在拖的标注落定，历史快照才能跟当前坐标一起转
    editor.finish_move();
    let mut rotated = Bitmap {
        width: height,
        height: width,
        pixels: vec![0u8; (width * height * 4) as usize],
    };
    for y in 0..height {
        for x in 0..width {
            let src = ((y * width + x) * 4) as usize;
            let dst = ((x * height + (height - 1 - y)) * 4) as usize;
            rotated.pixels[dst..dst + 4].copy_from_slice(&editor.base.pixels[src..src + 4]);
        }
    }
    editor.base = rotated;
    // 底图缓存（常驻 DIB）是旧方向的，不丢掉的话下一帧会拿旧像素按新宽高去 blit：
    // 画面上底图还是旧的/花屏，只有标注转过去了。丢掉让下一帧按新底图重建。
    if let Some((dc, dib)) = editor.source.take() {
        DeleteObject(dib as *mut _);
        DeleteDC(dc);
    }

    // 旋转改的是底图：当前图形和历史快照一起转，别让旋转后 Ctrl+Z 失效，
    // 也别让旧快照恢复出旋转前的坐标
    editor.rotate_shapes(width, height);
    editor.moving = None;

    let mut client: RECT = std::mem::zeroed();
    GetClientRect(hwnd, &mut client);
    let mut rect: RECT = std::mem::zeroed();
    GetWindowRect(hwnd, &mut rect);
    let anchor = POINT {
        x: (rect.left + rect.right) / 2,
        y: (rect.top + rect.bottom) / 2,
    };
    let work = crate::work_area_at(anchor);
    let work_w = (work.right - work.left).max(1);
    let work_h = (work.bottom - work.top).max(1);
    refit_after_rotate(editor, client, work_w, work_h);
    let panning = editor.pan.is_some();
    editor.drag_from = None;
    editor.drag_to = None;
    editor.pen_points.clear();
    // 按住某个工具栏按钮时按 Ctrl+R：旧按钮不能再在松手时触发（否则旋转后突然撤销/复制）
    editor.pressed = None;
    fit_window_to_image(hwnd, editor);
    if panning {
        // 右键/中键拖着平移时按 Ctrl+R：旋转会改 scale/窗口位置，平移基准必须跟着挪到新位置上
        let mut cursor = POINT { x: 0, y: 0 };
        GetCursorPos(&mut cursor);
        ScreenToClient(hwnd, &mut cursor);
        editor.pan = Some(((cursor.x, cursor.y), (editor.image_left, editor.image_top)));
    }
    InvalidateRect(hwnd, std::ptr::null(), 0);
}

/// 看图片四条边的整体亮度：深色图要白描边，浅色图要浅灰描边
/// 图形的包围盒（橡皮命中测试用）
/// 橡皮：点在哪里，返回最上面那条被点中的图形
/// 直线/箭头：离 0/45/90/135 度不到 2 度就吸过去
/// 窗口栏标题：没选工具是「截图」，选了就带上当前提示
fn title_text(tool: Tool) -> String {
    if matches!(tool, Tool::None) {
        "截图".to_string()
    } else {
        // 窗口栏放不下长句子，只取提示的前半句
        let hint = hint_for(tool);
        let short = hint.split('·').next().unwrap_or(hint).trim();
        format!("截图 · {short}")
    }
}

/// 拖直线/箭头时在终点旁边显示角度（0~180 度，水平是 0）
fn draw_angle_hint(
    dc: HDC,
    from: (i32, i32),
    to: (i32, i32),
    scale: f32,
    bounds: (i32, i32),
) {
    let dx = (to.0 - from.0) as f32;
    let dy = (to.1 - from.1) as f32;
    // 阈值按显示像素算：dx/dy 是图片坐标，600% 时 12 图片像素=72 屏幕像素，
    // 原来拖 70px 的箭头一直不出角度；缩到 20% 时两三像素的误触反而弹角度标签
    let display_length = (dx * dx + dy * dy).sqrt() * scale.abs();
    if display_length < s(12.0) as f32 {
        return;
    }
    let mut angle = dy.atan2(dx).to_degrees();
    if angle < 0.0 {
        angle += 180.0;
    }
    if angle >= 180.0 {
        angle -= 180.0;
    }
    let text = format!("{:.0}°", angle);
    let (x, y) = scaled(to, scale);
    unsafe {
        let font = cached_font(9.0, 600);
        let old_font = SelectObject(dc, font as HGDIOBJ);
        SetBkMode(dc, TRANSPARENT as i32);
        let width = wide_width(dc, &text) + s(14.0);
        let height = s(20.0);
        // 角度胶囊夹进图片里：箭头往右/下边缘拖时原来胶囊会跑到图片外，被窗口区域裁掉
        let pill_left = (x + s(12.0)).min((bounds.0 - width).max(0)).max(0);
        let pill_top = (y + s(10.0)).min((bounds.1 - height).max(0)).max(0);
        let pill = RECT {
            left: pill_left,
            top: pill_top,
            right: pill_left + width,
            bottom: pill_top + height,
        };
        round_rect_aa(dc, &pill, height, 0x00F2_3A3A, 0x00F2_3A3A);
        SetTextColor(dc, 0x00FF_FFFF);
        let mut text_rect = pill;
        DrawTextW(
            dc,
            wide(&text).as_ptr(),
            -1,
            &mut text_rect,
            DT_CENTER | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
        );
        SelectObject(dc, old_font);
    }
}

/// 高亮笔：把笔迹铺进一张自带 alpha 的图层，再 AlphaBlend 上去。
/// 这样不管画到后台缓冲还是导出用的 composite 上，都能透出下面的字。
/// 聚光灯：框外压暗（黑色 45%），框里保持原样
/// 序号：红底白字的圆标，圆心就是点下去的位置
/// 拖拽时的选框：虚线边框 + 右上角的尺寸标签，让「框到哪儿」一眼看得见
fn hint_for(tool: Tool) -> &'static str {
    match tool {
        Tool::None => "拖动标注移动位置 · 拖空白平移 · Enter/Ctrl+C 复制 · Ctrl+S 保存 · Esc 关闭",
        Tool::Move => "拖动标注移动位置 · 拖空白平移",
        Tool::Text => "点一下或拖出位置后直接输入 · Enter 提交 · Esc 取消",
        Tool::Ellipse => "拖出椭圆 · Esc 取消",
        Tool::Square => "拖出正方形（宽高始终一样）· Esc 取消",
        Tool::Ocr => "拖框选择要识别的区域（不拖就识别整张图）· Esc 取消",
        Tool::Line => "拖一条直线 · Esc 取消",
        Tool::Marker => "按住拖，高亮一块（半透明）",
        Tool::Spotlight => "拖出一块，其余地方压暗",
        Tool::Numbered => "点一下放一个序号（自动递增）",
        Tool::Eraser => "点一下删掉那条标注",
        Tool::Translate => "拖出要翻译的区域 · 只把文字发给 API",
        Tool::Mosaic => "拖出要打码的区域 · Esc 取消",
        _ => "拖动绘制 · Enter 复制 · Esc 取消",
    }
}

unsafe fn editor_paint(hwnd: HWND) {
    let started = std::time::Instant::now();
    let editor = editor_state(hwnd);
    if editor.is_null() {
        return;
    }
    let editor = &mut *editor;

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

    let (dc, dib) = match editor.back {
        Some((dc, dib, w, h)) if w == client.right && h == client.bottom => (dc, dib),
        _ => {
            if let Some((old_dc, old_dib, _, _)) = editor.back.take() {
                DeleteObject(old_dib as *mut _);
                DeleteDC(old_dc);
            }
            let (dc, dib, _bits) = make_dib(client.right, client.bottom);
            if dc.is_null() || dib.is_null() {
                if !dc.is_null() {
                    DeleteDC(dc);
                }
                if !dib.is_null() {
                    DeleteObject(dib as *mut _);
                }
                return;
            }
            editor.back = Some((dc, dib, client.right, client.bottom));
            (dc, dib)
        }
    };
    let _ = dib;

    if !editor.probed && editor_debug() {
        editor.probed = true;
        unsafe {
            let mut rect: RECT = std::mem::zeroed();
            GetWindowRect(hwnd, &mut rect);
            for offset in [8, 30, 60, 90] {
                let point = POINT {
                    x: rect.left + 200,
                    y: rect.top + offset,
                };
                let under = WindowFromPoint(point);
                let mut name = [0u16; 128];
                let len = GetClassNameW(under, name.as_mut_ptr(), name.len() as i32);
                let class = String::from_utf16_lossy(&name[..len.max(0) as usize]);
                crate::debug_log(&format!(
                    "editor 顶部探测: y+{offset} -> hwnd={under:?} class={class} 本窗={}",
                    under == hwnd
                ));
            }
            // 也看看窗口自己有没有非客户区（有标题栏时 client 会比 window 矮一截）
            crate::debug_log(&format!(
                "editor 尺寸: window={}x{} client={}x{}",
                rect.right - rect.left,
                rect.bottom - rect.top,
                client.right,
                client.bottom
            ));
        }
    }
    editor_draw(dc, editor, client);
    // 工具栏不缩，如果窗口还比它窄（截图很窄 / 缩放比例换算差一点），
    // 就把窗口撑到刚好装下整条工具条 + 两侧边距，别让最右边的 ✓ 被切掉。
    // 宽度用 preferred_client_width 算，别按 bar.right+10 递推（会每帧长几像素、图片也不居中）。
    {
        let need = preferred_client_width(0);
        if need > client.right {
            let mut rect: RECT = std::mem::zeroed();
            GetWindowRect(hwnd, &mut rect);
            // 撑宽时窗口可能贴着右边缘：只改宽度会直接伸到工作区外，先按窗口中心所在屏夹 x/y
            let anchor = POINT {
                x: (rect.left + rect.right) / 2,
                y: (rect.top + rect.bottom) / 2,
            };
            let work = crate::work_area_at(anchor);
            let height = rect.bottom - rect.top;
            let x = rect
                .left
                .min((work.right - need).max(work.left))
                .max(work.left);
            let y = rect
                .top
                .min((work.bottom - height).max(work.top))
                .max(work.top);
            SetWindowPos(
                hwnd,
                std::ptr::null_mut(),
                x,
                y,
                need,
                height,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
            // 窗口变宽后把图片重新居中，别让图和居中的标题栏错位
            let mut new_client: RECT = std::mem::zeroed();
            GetClientRect(hwnd, &mut new_client);
            clamp_image(editor, new_client);
            // 这一帧的背缓冲/窗口区域还是旧宽度，强制再绘一帧让新宽度生效
            InvalidateRect(hwnd, std::ptr::null(), 0);
        }
    }

    // 只保留「图片 / 窗口栏 / 工具栏」三块，其余裁掉（透明 + 点击穿透）
    {
        let [image_rect, title, _] = window_rects(
            editor.image_left,
            editor.image_top,
            (editor.base.width as f32 * editor.scale).round() as i32,
            (editor.base.height as f32 * editor.scale).round() as i32,
            editor.title_rect,
            editor.bar,
            client,
        );
        let image = windows_sys::Win32::Graphics::Gdi::CreateRectRgn(
            image_rect.left,
            image_rect.top,
            image_rect.right,
            image_rect.bottom,
        );
        let title_rgn = windows_sys::Win32::Graphics::Gdi::CreateRectRgn(
            title.left,
            title.top,
            title.right,
            title.bottom,
        );
        windows_sys::Win32::Graphics::Gdi::CombineRgn(
            image,
            image,
            title_rgn,
            windows_sys::Win32::Graphics::Gdi::RGN_OR,
        );
        windows_sys::Win32::Graphics::Gdi::DeleteObject(title_rgn as *mut _);
        let bar = editor.bar;
        let bar_rgn = windows_sys::Win32::Graphics::Gdi::CreateRoundRectRgn(
            bar.left - s(6.0),
            bar.top - s(5.0),
            bar.right + s(6.0),
            bar.bottom + s(5.0),
            s(14.0),
            s(14.0),
        );
        windows_sys::Win32::Graphics::Gdi::CombineRgn(
            image,
            image,
            bar_rgn,
            windows_sys::Win32::Graphics::Gdi::RGN_OR,
        );
        // 悬停标签弹在底栏上方，宽度可能超出图片/底栏；不并进窗口区域的话，
        // 窄截图两侧按钮的标签会被区域裁掉（预览是整张 DIB 所以看不出来）
        let tip = editor.tooltip_rect;
        if tip.right > tip.left && tip.bottom > tip.top {
            let tip_rgn = windows_sys::Win32::Graphics::Gdi::CreateRoundRectRgn(
                tip.left - s(1.0),
                tip.top - s(1.0),
                tip.right + s(1.0),
                tip.bottom + s(1.0),
                s(10.0),
                s(10.0),
            );
            windows_sys::Win32::Graphics::Gdi::CombineRgn(
                image,
                image,
                tip_rgn,
                windows_sys::Win32::Graphics::Gdi::RGN_OR,
            );
            windows_sys::Win32::Graphics::Gdi::DeleteObject(tip_rgn as *mut _);
        }
        let toast = editor.toast_rect;
        if toast.right > toast.left && toast.bottom > toast.top {
            let toast_rgn = windows_sys::Win32::Graphics::Gdi::CreateRoundRectRgn(
                toast.left - s(1.0),
                toast.top - s(1.0),
                toast.right + s(1.0),
                toast.bottom + s(1.0),
                s(26.0),
                s(26.0),
            );
            windows_sys::Win32::Graphics::Gdi::CombineRgn(
                image,
                image,
                toast_rgn,
                windows_sys::Win32::Graphics::Gdi::RGN_OR,
            );
            windows_sys::Win32::Graphics::Gdi::DeleteObject(toast_rgn as *mut _);
        }
        windows_sys::Win32::Graphics::Gdi::SetWindowRgn(hwnd, image, 1);
        windows_sys::Win32::Graphics::Gdi::DeleteObject(bar_rgn as *mut _);
    }

    let mut ps: PAINTSTRUCT = std::mem::zeroed();
    let hdc = BeginPaint(hwnd, &mut ps);
    BitBlt(hdc, 0, 0, client.right, client.bottom, dc, 0, 0, SRCCOPY);
    EndPaint(hwnd, &mut ps);

    // 拖拽时每帧都走这里，超过一帧（16ms）就记一笔，方便以后查回归
    let cost_us = started.elapsed().as_micros();
    if cost_us > 16_000 {
        crate::debug_log(&format!("editor paint={cost_us}us"));
    }
}

/// 图片显示区高度：去掉顶部窗口栏和底部工具栏带子后，真正能显示图片的高度
fn editor_visible_height(editor: &Editor, client: RECT) -> i32 {
    (client.bottom - editor.title_h - editor.bottom_strip).max(0)
}

/// 整张图塞进可视区的缩放比例（旋转后重新适配用）
fn fit_scale(width: i32, height: i32, view_w: i32, view_h: i32) -> f32 {
    if width <= 0 || height <= 0 || view_w <= 0 || view_h <= 0 {
        return 1.0;
    }
    // 下限放到 0.001：滚动长图（比如 40000px 高）打开时适配比例本来就可能小于 0.05，
    // 旋转后不能反被 0.05 的下限“放大”到超出工作区
    (view_w as f32 / width as f32)
        .min(view_h as f32 / height as f32)
        .clamp(0.001, 4.0)
}

/// 把编辑窗画进任意 DC（窗口用背缓冲，预览用离屏 DIB）
/// 缩放之后把图片夹回显示区：比显示区小就居中，比它大就不许整块划出去
fn clamp_image(editor: &mut Editor, client: RECT) {
    let view_h = editor_visible_height(editor, client);
    let width = (editor.base.width as f32 * editor.scale).round() as i32;
    let height = (editor.base.height as f32 * editor.scale).round() as i32;
    if width <= client.right {
        editor.image_left = (client.right - width) / 2;
    } else {
        editor.image_left = editor.image_left.clamp(client.right - width, 0);
    }
    // 图片始终贴顶：垂直居中会留一条空白带，点上去会被当成「在图片外」而没反应。
    // 注意 clamp 的 min 必须 <= max：图比显示区矮的时候 title + view_h - height 是正数，
    // 直接 clamp(正数, 0) 会 panic（之前就是这个把整个绘制打断的）。
    // 上面是窗口栏、下面是工具栏带子，图片在中间这段里活动
    let title = editor.title_h;
    if height >= view_h {
        editor.image_top = editor.image_top.clamp(title + view_h - height, title);
    } else {
        editor.image_top = title;
    }
}

/// 旋转后按新方向重新适配整张图：按工作区选比例（和 open_editor 同一套 85%/80% 规则），
/// 不能拿旋转前的旧窗口高度去套，否则小图转个方向就被缩成一半。
/// 同时把缩放基准重置成新适配比例：否则 base_scale/zoom 还是旋转前的值，
/// 之后 Ctrl+0 会回到旧方向的适配比例，滚轮倍率范围也会错。
fn refit_after_rotate(editor: &mut Editor, client: RECT, work_w: i32, work_h: i32) {
    let (view_w, view_h) = fit_view_size(work_w, work_h, editor.title_h, editor.bottom_strip);
    let fitted = fit_scale(editor.base.width, editor.base.height, view_w, view_h).min(1.0);
    editor.scale = fitted;
    editor.base_scale = fitted;
    editor.zoom = 1.0;
    clamp_image(editor, client);
}

/// 适配显示区大小：首开、换屏重排、旋转后重适配三处共用同一套 85%/80% 取整公式。
/// 原来三处分别用截断/不取整/四舍五入，奇偶工作区下会差 1px，同一张图转一下方向适配比例就变。
fn fit_view_size(work_w: i32, work_h: i32, title: i32, strip: i32) -> (i32, i32) {
    (
        ((work_w.max(1) as f32) * 0.85).round().max(1.0) as i32,
        (((work_h.max(1) as f32) * 0.8).round() as i32 - title - strip).max(1),
    )
}

/// 键盘缩放锚点：图片可视区中心（不含标题栏和工具栏带子）
unsafe fn editor_zoom_anchor(hwnd: HWND, client: RECT) -> (i32, i32) {
    let state = editor_state(hwnd);
    let center_y = if state.is_null() {
        client.bottom / 2
    } else {
        let editor = &*state;
        editor.title_h + editor_visible_height(editor, client) / 2
    };
    (client.right / 2, center_y)
}

/// 按倍数缩放，锚点（客户区坐标）下的那个像素保持不动
pub(crate) unsafe fn editor_zoom(hwnd: HWND, factor: f32, anchor: (i32, i32)) {
    let state = editor_state(hwnd);
    if state.is_null() {
        return;
    }
    // 文字输入框开着时先提交：缩放会改 image_left/scale，EDIT 子窗不会跟着动
    commit_text(hwnd);
    let editor = &mut *state;
    let old_scale = editor.scale.max(1e-4);
    let zoom = (editor.zoom * factor).clamp(0.2, 6.0);
    let new_scale = editor.base_scale * zoom;
    if (new_scale - old_scale).abs() < 1e-5 {
        return;
    }
    // 拖标注时滚轮缩放：旧 origin 是按旧 scale 算的，接着拖会跳，先把这次移动落定
    editor.finish_move();
    let panning = editor.pan.is_some();
    let ratio = new_scale / old_scale;
    editor.image_left = anchor.0 - ((anchor.0 - editor.image_left) as f32 * ratio) as i32;
    editor.image_top = anchor.1 - ((anchor.1 - editor.image_top) as f32 * ratio) as i32;
    editor.zoom = zoom;
    editor.scale = new_scale;

    // 缩放之后把窗口也调到刚好装下：不然缩小了留一大片空白、放大了又挤
    fit_window_to_image(hwnd, editor);
    let mut client: RECT = std::mem::zeroed();
    GetClientRect(hwnd, &mut client);
    clamp_image(editor, client);
    if panning {
        // 右键拖动平移时滚轮缩放：把平移基准挪到当前光标和新位置上，接着拖不会跳回去
        let mut cursor = POINT { x: 0, y: 0 };
        GetCursorPos(&mut cursor);
        ScreenToClient(hwnd, &mut cursor);
        editor.pan = Some(((cursor.x, cursor.y), (editor.image_left, editor.image_top)));
    }
    InvalidateRect(hwnd, std::ptr::null(), 0);
}

/// 工具条自然宽度（按钮不缩，窗口至少要这么宽）
/// 工具栏内容：唯一事实来源（绘制和宽度计算都读它，别再各自数按钮）
/// 窗口区域的三块矩形（图片 / 窗口栏 / 工具栏），全部夹进客户区。
/// 抽成纯函数是为了能测：这块一错位，整个编辑区就「点不到」。
/// 编辑器诊断开关：只有设了 NST_EDITOR_DEBUG 才写日志/做探测
fn editor_debug() -> bool {
    std::env::var_os("NST_EDITOR_DEBUG").is_some()
}

unsafe fn editor_draw(dc: HDC, editor: &mut Editor, client: RECT) {
    // 每帧重排按钮表（窗口栏那三个 + 工具栏那一排都在这里登记）
    editor.buttons.clear();
    editor.toast_rect = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    let toolbar = s(44.0);
    let bg = CreateSolidBrush(crate::theme::ui().bg);
    let all = RECT {
        left: 0,
        top: 0,
        right: client.right,
        bottom: client.bottom,
    };
    FillRect(dc, &all, bg);
    DeleteObject(bg as *mut _);

    // 图片显示区 = 工具栏和提示条上面那块；放大时图片只在这里面显示（超出就裁掉）
    let hint_h = s(24.0);
    let view = RECT {
        left: 0,
        top: 0,
        right: client.right,
        bottom: (client.bottom - editor.bottom_strip).max(0),
    };
    if std::env::var_os("NST_EDITOR_DEBUG").is_some() {
        crate::debug_log(&format!(
            "editor 布局: client={}x{} image={}x{} scale={} left={} top={} view_bottom={} hint={} toolbar={}",
            client.right,
            client.bottom,
            editor.base.width,
            editor.base.height,
            editor.scale,
            editor.image_left,
            editor.image_top,
            (client.bottom - hint_h - toolbar).max(0),
            hint_h,
            toolbar,
        ));
    }
    let saved = SaveDC(dc);
    IntersectClipRect(dc, view.left, view.top, view.right, view.bottom);

    // 原图只拷一次
    if editor.source.is_none() {
        editor.source = source_dc(&editor.base);
    }

    // 图片（从常驻 DC 直接贴，不再每帧分配 + 拷整张图）
    if let Some((source, _)) = editor.source {
        blit_cached(
            dc,
            source,
            editor.base.width,
            editor.base.height,
            editor.image_left,
            editor.image_top,
            (editor.base.width as f32 * editor.scale).round() as i32,
            (editor.base.height as f32 * editor.scale).round() as i32,
        );
    }

    // 图形画完，恢复裁剪，再把工具栏那条铺上底色
    RestoreDC(dc, saved);
    let band = CreateSolidBrush(crate::theme::ui().bg);
    let below = RECT {
        left: 0,
        top: view.bottom,
        right: client.right,
        bottom: client.bottom,
    };
    FillRect(dc, &below, band);
    DeleteObject(band as *mut _);

    // 图形都在「图片坐标系」里，这里把视口原点挪到图片左上角
    let mut old_origin = POINT { x: 0, y: 0 };
    SetViewportOrgEx(dc, editor.image_left, editor.image_top, &mut old_origin);

    // 已提交的图形
    draw_shapes(dc, editor, 0);

    // 正在拖拽的图形（临时）
    let width = stroke_width(editor.scale, editor.stroke);
    let preview_bounds = (
        (editor.base.width as f32 * editor.scale).round() as i32,
        (editor.base.height as f32 * editor.scale).round() as i32,
    );
    if let (Some(from), Some(to)) = (editor.drag_from, editor.drag_to) {
        match editor.tool {
            Tool::Arrow => {
                let to = snap_angle(from, to);
                draw_arrow(dc, from, to, width, editor.scale);
                draw_angle_hint(dc, from, to, editor.scale, preview_bounds);
            }
            Tool::Rect => draw_rect(dc, from, to, width, editor.scale),
            Tool::Square => draw_rect(dc, from, squared(from, to), width, editor.scale),
            Tool::Ellipse => draw_ellipse(dc, from, to, width, editor.scale),
            Tool::Line => {
                let to = snap_angle(from, to);
                draw_line(dc, from, to, width, editor.scale);
                draw_angle_hint(dc, from, to, editor.scale, preview_bounds);
            }
            // 序号是点一下放一个，提交时用的是按下点 from；预览也跟着按下的点走，别跟着鼠标跑
            Tool::Numbered => draw_numbered(dc, from, editor.next_number, editor.scale),
            Tool::Spotlight => draw_spotlight(dc, from, to, editor.scale, editor),
            Tool::Mosaic => {
                // 实时看到打码效果，外面再套一层选框（坐标就是图片坐标，换算交给 draw_mosaic）
                draw_mosaic(dc, &editor.base, from, to, editor.scale, mosaic_block(editor.scale, editor.stroke));
                draw_drag_frame(dc, from, to, editor.scale, preview_bounds);
            }
            Tool::Text | Tool::Ocr | Tool::Translate => {
                draw_drag_frame(dc, from, to, editor.scale, preview_bounds)
            }
            _ => {}
        }
    }
    if editor.tool == Tool::Pen && editor.pen_points.len() > 1 {
        draw_pen(dc, &editor.pen_points, width, editor.scale);
    }
    if editor.tool == Tool::Marker && editor.pen_points.len() > 1 {
        draw_marker(dc, editor.scale, &editor.pen_points, editor.stroke);
    }

    // 正在输入文字：把位置框出来，免得白底白字看不见输入框在哪
    if let Some(text) = &editor.text {
        // 必须和 start_text 里实际 EDIT 子窗的尺寸一致（含窄图/低缩放下的尺寸上限）
        let (width, height) = text_edit_metrics(
            editor.base.width,
            editor.base.height,
            editor.scale,
            text.width,
        );
        let (left, top) = scaled(text.at, editor.scale);
        let right = left + width;
        let bottom = top + height;
        let pen = CreatePen(2, 1, crate::theme::ui().accent); // PS_DOT
        let old = SelectObject(dc, pen as HGDIOBJ);
        MoveToEx(dc, left, top, std::ptr::null_mut());
        LineTo(dc, right, top);
        LineTo(dc, right, bottom);
        LineTo(dc, left, bottom);
        LineTo(dc, left, top);
        SelectObject(dc, old);
        DeleteObject(pen as *mut _);
    }

    SetViewportOrgEx(dc, old_origin.x, old_origin.y, std::ptr::null_mut());

    let _ = draw_title_bar(dc, editor, client);

    // 图片四周一圈极淡的描边：让「图」和窗口底色分开，知道边界在哪。
    // 画在图片边界「里面」并夹进客户区：图片贴着窗口左边/上边时，画外面会被裁掉，
    // 于是只剩右、下两条边（就是之前那个「只有右边和下边有描边」的 bug）。
    {
        let left = editor.image_left.max(0);
        let top = editor.image_top.max(0);
        let right = (editor.image_left + (editor.base.width as f32 * editor.scale).round() as i32)
            .min(client.right - 1);
        let bottom = (editor.image_top + (editor.base.height as f32 * editor.scale).round() as i32)
            .min(view.bottom.saturating_sub(1));
        if right > left + 1 && bottom > top + 1 {
            // 图边上是深色就画白线，浅色就画浅灰线，保证描边总看得见
            let border = if edge_is_dark(&editor.base) {
                0x00FF_FFFF
            } else {
                0x00DA_DDE2
            };
            let pen = windows_sys::Win32::Graphics::Gdi::CreatePen(0, 1, border);
            let old = SelectObject(dc, pen as HGDIOBJ);
            let brush = SelectObject(dc, GetStockObject(5) as HGDIOBJ); // NULL_BRUSH
            // 描边画在图片边界的「内侧」1px：四边都缩进 1px，图贴边时也能看见。
            // GDI Rectangle 的 right/bottom 是排他坐标，传 right/bottom 才落在
            // right-1/bottom-1；旧写法传 right-1/bottom-1，导致右/下各多缩 1px、四边不对称
            windows_sys::Win32::Graphics::Gdi::Rectangle(dc, left + 1, top + 1, right, bottom);
            SelectObject(dc, brush);
            SelectObject(dc, old);
            DeleteObject(pen as *mut _);
        }
    }

    let _ = draw_toolbar(dc, editor, client);

    // 小提示（复制成功 / 已保存）：底部中间一个深色胶囊，1.4 秒后自己消失
    if let Some((text, at)) = &editor.toast {
        if at.elapsed() < std::time::Duration::from_millis(1400) {
            let ui = crate::theme::ui();
            let font = cached_font(9.0, 600);
            let old_toast_font = SelectObject(dc, font as HGDIOBJ);
            SetBkMode(dc, TRANSPARENT as i32);
            let text_w = wide_width(dc, text) + s(28.0);
            let height_px = s(26.0);
            let left = (client.right - text_w) / 2;
            let top = client.bottom - s(60.0);
            let rect = RECT {
                left,
                top,
                right: left + text_w,
                bottom: top + height_px,
            };
            editor.toast_rect = rect;
            round_rect_aa(dc, &rect, height_px, ui.text, ui.text);

            SetTextColor(dc, ui.bg);
            let mut text_rect = rect;
            text_rect.bottom += 1;
            DrawTextW(
                dc,
                wide(text).as_ptr(),
                -1,
                &mut text_rect,
                DT_CENTER | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
            );
            SelectObject(dc, old_toast_font);
        }
    }


    let _ = toolbar;
    let _ = all;
}

/// 调试用：把编辑窗（图片 + 一条底栏）离屏画出来存成 PNG，不弹窗。
/// 设了 `NST_EDITOR_PREVIEW=<路径>` 就走这里，改工具栏 / 图标时不用真截图就能看效果。
pub unsafe fn preview_png(path: &str) -> bool {
    // 和真实编辑窗一样给工具栏两侧留 s(16) 边距；原来宽度只取 toolbar_width()，
    // draw_toolbar 的 bar_left 被 max(s8) 顶到 8，最右按钮/阴影超出画布被裁掉
    let width = (toolbar_width() + s(16.0)).max(900);
    let height = 560;

    // 假的「截图内容」：上面一条深色标题栏，下面浅灰底 + 两个色块，方便看底栏压在哪里
    let mut base = Bitmap::new(width, height);
    for y in 0..height {
        for x in 0..width {
            let index = ((y * width + x) * 4) as usize;
            let (mut r, mut g, mut b) = if y < 52 {
                (34u8, 36u8, 40u8)
            } else {
                (246u8, 246u8, 248u8)
            };
            if y >= 120 && y < 260 && x >= 60 && x < 400 {
                (r, g, b) = (232, 240, 252);
            }
            if y >= 300 && y < 440 && x >= 60 && x < 400 {
                (r, g, b) = (240, 250, 236);
            }
            if y >= 120 && y < 440 && x >= 460 && x < 840 {
                (r, g, b) = (250, 244, 236);
            }
            base.pixels[index] = b;
            base.pixels[index + 1] = g;
            base.pixels[index + 2] = r;
            base.pixels[index + 3] = 255;
        }
    }

    // 预览窗口底边 = 标题栏 + 图片 + 底栏；只按工具栏/提示高度算会把图片底部裁掉
    let title = s(30.0);
    let strip = s(54.0);
    let client = RECT {
        left: 0,
        top: 0,
        right: width,
        bottom: title + height + strip,
    };

    let (dc, dib, bits) = make_dib(client.right, client.bottom);
    if dc.is_null() || dib.is_null() {
        return false;
    }

    let preview_zoom = std::env::var("NST_EDITOR_ZOOM")
        .ok()
        .and_then(|v| v.parse::<f32>().ok())
        .unwrap_or(1.0f32)
        .clamp(0.2, 6.0);
    let mut editor = Editor {
        base,
        screen: (0, 0, width, height),
        base_scale: 1.0,
        zoom: preview_zoom,
        pan: None,
        pan_source: PAN_NONE,
        shapes: Vec::new(),
        history: Vec::new(),
        future: Vec::new(),
        moving: None,
        releasing: false,
        next_number: 1,
        beautify: false,
        title_h: title,
        title_rect: RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        },
        bottom_strip: strip,
        probed: false,
        bar: RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        },
        // 选一个正在用的工具、一个 hover 项：一张图里能同时看到「选中」和「悬停提示」
        tool: Tool::Rect,
        scale: preview_zoom,
        image_left: 0,
        image_top: title,
        drag_from: None,
        drag_to: None,
        pen_points: Vec::new(),
        text: None,
        stroke: 1,
        buttons: Vec::new(),
        pressed: None,
        hover: Some(Action::Tool(Tool::Mosaic)),
        tooltip_rect: RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        },
        toast_rect: RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        },
        toast: None,
        topmost: false,
        source: None,
        back: None,
    };

    editor_draw(dc, &mut editor, client);
    windows_sys::Win32::Graphics::Gdi::GdiFlush();

    // BGRA（自顶向下）→ PNG 要的 RGBA
    let mut rgba = Vec::with_capacity((client.right * client.bottom * 4) as usize);
    let raw = std::slice::from_raw_parts(bits, (client.right * client.bottom * 4) as usize);
    for pixel in raw.chunks_exact(4) {
        rgba.push(pixel[2]);
        rgba.push(pixel[1]);
        rgba.push(pixel[0]);
        rgba.push(255);
    }
    let ok = match image::RgbaImage::from_raw(
        client.right as u32,
        client.bottom as u32,
        rgba,
    ) {
        Some(buffer) => buffer.save(path).is_ok(),
        None => false,
    };

    if let Some((source, _)) = editor.source.take() {
        DeleteDC(source);
    }
    DeleteObject(dib as *mut _);
    DeleteDC(dc);
    ok
}

/// 量文字宽度（设置窗画光标用）
pub(crate) unsafe fn text_width(dc: HDC, text: &str, font: HFONT) -> i32 {
    let old = SelectObject(dc, font as HGDIOBJ);
    let width = wide_width(dc, text);
    SelectObject(dc, old);
    width
}

fn wide_width(dc: HDC, text: &str) -> i32 {
    unsafe {
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        DrawTextW(
            dc,
            wide(text).as_ptr(),
            -1,
            &mut rect,
            DT_CALCRECT | DT_SINGLELINE | DT_NOPREFIX,
        );
        rect.right - rect.left
    }
}

const DT_CALCRECT: u32 = 0x0400;

thread_local! {
    /// 文字输入框背景画刷：WM_CTLCOLOREDIT 每次重绘都会来要一次，旧代码每次
    /// CreateSolidBrush 且不释放，输入/滚动时 GDI 句柄会一直涨；每线程缓存一个。
    static EDIT_BRUSH: std::cell::Cell<isize> = const { std::cell::Cell::new(0) };
    /// 量文字尺寸用的离屏 DC（每线程一个，常驻；别在热路径反复建）
    static MEASURE_DC: std::cell::Cell<isize> = const { std::cell::Cell::new(0) };
    /// 文字尺寸缓存：ui_scale 百分比 -> (文本 -> (宽, 高))。外层按 DPI 分桶，
    /// 查找时用 `&str` 不再临时 `to_string()`：命中测试在鼠标移动/悬停热路径上会被频繁调用。
    static TEXT_SIZES: RefCell<HashMap<i32, HashMap<String, (i32, i32)>>> =
        RefCell::new(HashMap::new());
    /// 当前 DPI 下的行高缓存（不依赖具体文本，避免每次命中都去量一遍 "A"）
    static TEXT_HEIGHTS: RefCell<HashMap<i32, i32>> = RefCell::new(HashMap::new());
}

/// 用真实 GDI 字体量文字在图片坐标下的宽高：和 `draw_shapes` 的 `cached_font(12*scale, 700)`
/// 同源（`cached_font(12.0)` 在 scale=1 时就是它的显示尺寸，DPI 已经乘进去了）。
/// 高度也要按 GDI 实测（16px 字号 cy 约 19，不是 16），否则竖排夹取/命中会偏小。
/// 缓存避免鼠标移动时每帧重新排版整串文字。
pub(super) fn measured_text_size(text: &str) -> (i32, i32) {
    if text.is_empty() {
        return (0, 0);
    }
    let dpi_key = (ui_scale() * 100.0).round() as i32;
    if let Some(size) = TEXT_SIZES.with(|cache| {
        cache
            .borrow()
            .get(&dpi_key)
            .and_then(|sizes| sizes.get(text).copied())
    }) {
        return size;
    }
    let measured = unsafe {
        let mut dc = MEASURE_DC.with(|cell| cell.get() as HDC);
        if dc.is_null() {
            let screen = GetDC(std::ptr::null_mut());
            dc = CreateCompatibleDC(screen);
            ReleaseDC(std::ptr::null_mut(), screen);
            MEASURE_DC.with(|cell| cell.set(dc as isize));
        }
        if dc.is_null() {
            (0, 0)
        } else {
            let font = cached_font(12.0, 700);
            let old = SelectObject(dc, font as HGDIOBJ);
            let units = wide(text);
            let mut size: SIZE = std::mem::zeroed();
            windows_sys::Win32::Graphics::Gdi::GetTextExtentPoint32W(
                dc,
                units.as_ptr(),
                units.len().saturating_sub(1) as i32,
                &mut size,
            );
            SelectObject(dc, old);
            (size.cx, size.cy)
        }
    };
    // GDI 异常时退回估算，别让命中/夹取拿到 0
    let size = if measured.0 > 0 && measured.1 > 0 {
        measured
    } else {
        let scale = ui_scale().max(0.5);
        let natural: f32 = text
            .chars()
            .map(|c| if c.is_ascii() { 9.0 } else { 16.0 })
            .sum();
        ((natural * scale).round() as i32, (19.0 * scale).round() as i32)
    };
    TEXT_SIZES.with(|cache| {
        cache
            .borrow_mut()
            .entry(dpi_key)
            .or_default()
            .insert(text.to_string(), size)
    });
    size
}

/// 当前字体/DPI 下的文字行高（图片坐标）：用于不依赖具体文本的包围盒/夹取。
pub(super) fn measured_text_height() -> i32 {
    let dpi_key = (ui_scale() * 100.0).round() as i32;
    if let Some(height) = TEXT_HEIGHTS.with(|cache| cache.borrow().get(&dpi_key).copied()) {
        return height;
    }
    let (_, height) = measured_text_size("A");
    let height = height.max((16.0 * ui_scale().max(0.5)).round() as i32);
    TEXT_HEIGHTS.with(|cache| cache.borrow_mut().insert(dpi_key, height));
    height
}

/// 小工具：画一条线
/// 圆角矩形：优先走 GDI+ 抗锯齿（圆角不再有台阶），GDI+ 不可用时退回 GDI
unsafe fn round_rect_aa(dc: HDC, rect: &RECT, radius: i32, fill: u32, border: u32) {
    if crate::aa::round(
        dc,
        rect.left,
        rect.top,
        rect.right,
        rect.bottom,
        radius,
        fill,
        border,
    ) {
        return;
    }
    let brush = CreateSolidBrush(fill);
    let pen = CreatePen(0, 1, border);
    let old_brush = SelectObject(dc, brush as HGDIOBJ);
    let old_pen = SelectObject(dc, pen as HGDIOBJ);
    windows_sys::Win32::Graphics::Gdi::RoundRect(
        dc,
        rect.left,
        rect.top,
        rect.right,
        rect.bottom,
        radius,
        radius,
    );
    SelectObject(dc, old_pen);
    SelectObject(dc, old_brush);
    DeleteObject(pen as *mut _);
    DeleteObject(brush as *mut _);
}

unsafe fn icon_line(dc: HDC, x1: i32, y1: i32, x2: i32, y2: i32, width: i32, color: u32) {
    if crate::aa::line(dc, x1, y1, x2, y2, color, width) {
        return;
    }
    let pen = CreatePen(0, width.max(1), color);
    let old = SelectObject(dc, pen as HGDIOBJ);
    MoveToEx(dc, x1, y1, std::ptr::null_mut());
    LineTo(dc, x2, y2);
    SelectObject(dc, old);
    DeleteObject(pen as *mut _);
}

/// 小工具：画一串折线（不闭合）
unsafe fn icon_polyline(dc: HDC, points: &[POINT], width: i32, color: u32, close: bool) {
    if points.len() >= 2 {
        let mut ok = true;
        for pair in points.windows(2) {
            ok &= crate::aa::line(dc, pair[0].x, pair[0].y, pair[1].x, pair[1].y, color, width);
        }
        if close {
            let first = points[0];
            let last = points[points.len() - 1];
            ok &= crate::aa::line(dc, last.x, last.y, first.x, first.y, color, width);
        }
        if ok {
            return;
        }
    }
    let pen = CreatePen(0, width.max(1), color);
    let old = SelectObject(dc, pen as HGDIOBJ);
    Polyline(dc, points.as_ptr(), points.len() as i32);
    if close {
        // GDI 的 Polyline 不闭合，补最后一笔
        let first = points[0];
        let last = points[points.len() - 1];
        MoveToEx(dc, last.x, last.y, std::ptr::null_mut());
        LineTo(dc, first.x, first.y);
    }
    SelectObject(dc, old);
    DeleteObject(pen as *mut _);
}

/// 小工具：描一个圆角矩形 / 圆（空心，细线）
/// 图标内部的浅色填充（规范里的「双色填充体系」）
unsafe fn icon_fill_round(
    dc: HDC,
    radius: i32,
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
    color: u32,
) {
    if crate::aa::round(dc, left, top, right, bottom, radius * 2, color, color) {
        return;
    }
    let brush = CreateSolidBrush(color);
    let old_brush = SelectObject(dc, brush as HGDIOBJ);
    let old_pen = SelectObject(
        dc,
        windows_sys::Win32::Graphics::Gdi::GetStockObject(
            windows_sys::Win32::Graphics::Gdi::NULL_PEN,
        ) as HGDIOBJ,
    );
    windows_sys::Win32::Graphics::Gdi::RoundRect(dc, left, top, right, bottom, radius * 2, radius * 2);
    SelectObject(dc, old_pen);
    SelectObject(dc, old_brush);
    DeleteObject(brush as *mut _);
}

unsafe fn icon_outline(
    dc: HDC,
    kind: u8,
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
    width: i32,
    color: u32,
) {
    // 圆角框直接走抗锯齿；要在选画笔之前决定，否则会漏掉 SelectObject 的还原
    if kind >= 2 && crate::aa::ring(dc, left, top, right, bottom, s(4.0), color, width) {
        return;
    }
    let pen = CreatePen(0, width.max(1), color);
    let old_pen = SelectObject(dc, pen as HGDIOBJ);
    let old_brush = SelectObject(dc, GetStockObject(NULL_BRUSH));
    match kind {
        0 => {
            windows_sys::Win32::Graphics::Gdi::Rectangle(dc, left, top, right, bottom);
        }
        1 => {
            windows_sys::Win32::Graphics::Gdi::Ellipse(dc, left, top, right, bottom);
        }
        _ => {
            windows_sys::Win32::Graphics::Gdi::RoundRect(
                dc,
                left,
                top,
                right,
                bottom,
                s(4.0),
                s(4.0),
            );
        }
    }
    SelectObject(dc, old_brush);
    SelectObject(dc, old_pen);
    DeleteObject(pen as *mut _);
}

/// 小工具：实心小方块（只给马赛克的格子用）
unsafe fn icon_dot(dc: HDC, left: i32, top: i32, right: i32, bottom: i32, color: u32) {
    let brush = CreateSolidBrush(color);
    let pen = CreatePen(0, 1, color);
    let old_brush = SelectObject(dc, brush as HGDIOBJ);
    let old_pen = SelectObject(dc, pen as HGDIOBJ);
    windows_sys::Win32::Graphics::Gdi::Rectangle(dc, left, top, right, bottom);
    SelectObject(dc, old_pen);
    SelectObject(dc, old_brush);
    DeleteObject(pen as *mut _);
    DeleteObject(brush as *mut _);
}

// ---------------------------------------------------------------- 图标素材包
// 截图工具栏用 icons.png 里的彩色素材（96×96 一格，共 27 格），
// 找不到才退回下面自绘的那套线条图标。

const PACK_CELL: i32 = 96;
/// 27 格：工具栏里 24 个有素材（「移动」没有素材格，走自绘）+ 最小化 / 关闭 / 完成
const PACK_COUNT: usize = 27;

/// 编进 exe 的那份素材包（仓库根 `icons.png`）。
///
/// 发布包以前只带 exe：别人机器上同目录没有 icons.png，就退回自绘的线条图标，
/// 截图工具栏看着像另一个软件。现在把素材包编进来，在哪儿跑都是同一套。
/// 想改图标：换仓库根的 icons.png 重新编译；或者直接丢一份到 exe 同目录覆盖。
const PACK_EMBEDDED: &[u8] = include_bytes!("../../../../icons.png");

struct IconPack {
    /// 每格 PACK_CELL×PACK_CELL 的 RGBA 像素（彩色，直通 alpha）
    cells: Vec<Vec<u8>>,
}

static PACK: std::sync::OnceLock<Option<IconPack>> = std::sync::OnceLock::new();

fn icon_pack() -> &'static Option<IconPack> {
    PACK.get_or_init(load_icon_pack)
}

fn load_icon_pack() -> Option<IconPack> {
    // exe 同目录的 icons.png 优先：调图标时换张图就行，不用重新编译
    if let Some(bytes) = exe_dir_icons() {
        if let Some(pack) = parse_pack(&bytes) {
            crate::debug_log("editor: 图标用 exe 同目录的 icons.png");
            return Some(pack);
        }
    }

    let pack = parse_pack(PACK_EMBEDDED);
    crate::debug_log(if pack.is_some() {
        "editor: 图标用内嵌素材包"
    } else {
        "editor: 素材包解析失败，退回自绘图标"
    });
    pack
}

fn exe_dir_icons() -> Option<Vec<u8>> {
    unsafe {
        let mut buf = [0u16; 1024];
        let len = windows_sys::Win32::System::LibraryLoader::GetModuleFileNameW(
            std::ptr::null_mut(),
            buf.as_mut_ptr(),
            buf.len() as u32,
        );
        if len == 0 {
            return None;
        }
        let mut path = std::path::PathBuf::from(String::from_utf16_lossy(&buf[..len as usize]));
        path.pop();
        path.push("icons.png");
        std::fs::read(&path).ok()
    }
}

fn parse_pack(bytes: &[u8]) -> Option<IconPack> {
    let img = image::load_from_memory(bytes).ok()?.to_rgba8();
    let (width, height) = img.dimensions();
    if height != PACK_CELL as u32 || width < PACK_CELL as u32 * PACK_COUNT as u32 {
        return None;
    }
    let mut cells = Vec::with_capacity(PACK_COUNT);
    for index in 0..PACK_COUNT {
        let mut cell = Vec::with_capacity((PACK_CELL * PACK_CELL * 4) as usize);
        for y in 0..PACK_CELL as u32 {
            for x in 0..PACK_CELL as u32 {
                let pixel = img.get_pixel(index as u32 * PACK_CELL as u32 + x, y).0;
                cell.extend_from_slice(&pixel);
            }
        }
        cells.push(cell);
    }
    Some(IconPack { cells })
}

/// 动作 → 素材包里的第几格（显式编号，相对顺序 = 工具栏顺序 + 窗口栏三个，见 .scratch/pack_extract2.py）。
/// 「移动」没有素材格（`None`），用自绘图标；导出表要和这个顺序保持一致。
fn pack_index(action: Action) -> Option<usize> {
    Some(match action {
        Action::Tool(Tool::Rect) => 0,
        Action::Tool(Tool::Square) => 1,
        Action::Tool(Tool::Ellipse) => 2,
        Action::Tool(Tool::Line) => 3,
        Action::Tool(Tool::Arrow) => 4,
        Action::Tool(Tool::Pen) => 5,
        Action::Tool(Tool::Marker) => 6,
        Action::Tool(Tool::Spotlight) => 7,
        Action::Tool(Tool::Numbered) => 8,
        Action::Tool(Tool::Mosaic) => 9,
        Action::Tool(Tool::Eraser) => 10,
        Action::Tool(Tool::Text) => 11,
        Action::Tool(Tool::Ocr) => 12,
        Action::Tool(Tool::Translate) => 13,
        Action::Scroll => 14,
        Action::Rotate => 15,
        Action::Beautify => 16,
        Action::Stroke => 17,
        Action::Undo => 18,
        Action::Redo => 19,
        Action::Topmost => 20,
        Action::Copy => 21,
        Action::Save => 22,
        Action::Pin => 23,
        Action::Minimize => 24,
        Action::Close => 25,
        Action::Done => 26,
        _ => return None,
    })
}

thread_local! {
    /// 缩放/着色后的图标位图缓存：key = (格子, 颜色, 宽, 高, 是否彩色)
    static TINTED: RefCell<HashMap<(usize, u32, i32, i32, bool), (HDC, HBITMAP)>> =
        RefCell::new(HashMap::new());
}

/// 用素材包画一个图标：盒采样到目标尺寸 → 预乘 → AlphaBlend。
///
/// `colored = true` 时保留素材本身的颜色（规范里的彩色图标）；
/// 否则用 `color` 当作纯色（选中 / 悬停时的反白图标）。
unsafe fn draw_pack_icon(dc: HDC, index: usize, rect: RECT, color: u32, colored: bool) {
    let Some(pack) = icon_pack() else {
        return;
    };
    let width = (rect.right - rect.left).max(1);
    let height = (rect.bottom - rect.top).max(1);
    let key = (index, if colored { 0 } else { color }, width, height, colored);

    let cached = TINTED.with(|cell| cell.borrow().get(&key).copied());
    let source = match cached {
        Some(handle) => handle,
        None => {
            let cell = &pack.cells[index];
            let (mem, dib, bits) = make_dib(width, height);
            if mem.is_null() || dib.is_null() || bits.is_null() {
                if !dib.is_null() {
                    DeleteObject(dib as *mut _);
                }
                if !mem.is_null() {
                    DeleteDC(mem);
                }
                return;
            }
            // 主题色是 0x00BBGGRR（Win32 COLORREF），低字节是红
            let (red, green, blue) = (
                (color & 0xFF) as u32,
                ((color >> 8) & 0xFF) as u32,
                ((color >> 16) & 0xFF) as u32,
            );
            for y in 0..height {
                let sy0 = (y as f32 * PACK_CELL as f32 / height as f32) as i32;
                let sy1 = (((y + 1) as f32 * PACK_CELL as f32 / height as f32).ceil() as i32)
                    .max(sy0 + 1)
                    .min(PACK_CELL);
                for x in 0..width {
                    let sx0 = (x as f32 * PACK_CELL as f32 / width as f32) as i32;
                    let sx1 = (((x + 1) as f32 * PACK_CELL as f32 / width as f32).ceil() as i32)
                        .max(sx0 + 1)
                        .min(PACK_CELL);
                    // 盒采样：目标像素覆盖的源像素取平均（彩色时 RGB 和 alpha 都平均）
                    let mut sum_r = 0u32;
                    let mut sum_g = 0u32;
                    let mut sum_b = 0u32;
                    let mut sum_a = 0u32;
                    let mut count = 0u32;
                    for sy in sy0..sy1 {
                        for sx in sx0..sx1 {
                            let offset = ((sy * PACK_CELL + sx) * 4) as usize;
                            let alpha = cell[offset + 3] as u32;
                            // 这里存的是"直通色"，最后统一预乘一次（预乘两次会发黑）
                            sum_r += cell[offset] as u32;
                            sum_g += cell[offset + 1] as u32;
                            sum_b += cell[offset + 2] as u32;
                            sum_a += alpha;
                            count += 1;
                        }
                    }
                    let offset = ((y * width + x) * 4) as usize;
                    if count == 0 || sum_a == 0 {
                        *bits.add(offset) = 0;
                        *bits.add(offset + 1) = 0;
                        *bits.add(offset + 2) = 0;
                        *bits.add(offset + 3) = 0;
                        continue;
                    }
                    let alpha = (sum_a / count) as u8;
                    let a = alpha as u32;
                    if colored {
                        let r = sum_r / count * a / 255;
                        let g = sum_g / count * a / 255;
                        let b = sum_b / count * a / 255;
                        *bits.add(offset) = b.min(255) as u8;
                        *bits.add(offset + 1) = g.min(255) as u8;
                        *bits.add(offset + 2) = r.min(255) as u8;
                    } else {
                        *bits.add(offset) = (blue * a / 255) as u8;
                        *bits.add(offset + 1) = (green * a / 255) as u8;
                        *bits.add(offset + 2) = (red * a / 255) as u8;
                    }
                    *bits.add(offset + 3) = alpha;
                }
            }
            TINTED.with(|cache| cache.borrow_mut().insert(key, (mem, dib)));
            (mem, dib)
        }
    };

    let blend = BLENDFUNCTION {
        BlendOp: 0,
        BlendFlags: 0,
        SourceConstantAlpha: 255,
        AlphaFormat: 1,
    };
    let old = SelectObject(source.0, source.1 as HGDIOBJ);
    AlphaBlend(dc, rect.left, rect.top, width, height, source.0, 0, 0, width, height, blend);
    SelectObject(source.0, old);
}

/// 没有素材包时的兜底配色（规范六组语义色，0x00BBGGRR）
fn icon_color(action: Action) -> (u32, u32) {
    const BLUE: u32 = 0x00EB6225;
    const BLUE_FILL: u32 = 0x00FBD4BF;
    const AMBER: u32 = 0x000577D9;
    const AMBER_FILL: u32 = 0x00AAD6FE;
    const PURPLE: u32 = 0x00EC3A7C;
    const PURPLE_FILL: u32 = 0x00FADBEF;
    const TEAL: u32 = 0x0087940D;
    const TEAL_FILL: u32 = 0x00E0E6B8;
    const GREEN: u32 = 0x004AA216;
    const GREEN_FILL: u32 = 0x00C8E9BB;
    const RED: u32 = 0x00481CE1;
    const RED_FILL: u32 = 0x00C5D2F8;
    const ORANGE: u32 = 0x000C58E9;

    match action {
        Action::Tool(Tool::Move)
        | Action::Tool(Tool::Rect)
        | Action::Tool(Tool::Square)
        | Action::Tool(Tool::Ellipse)
        | Action::Tool(Tool::Line)
        | Action::Tool(Tool::Arrow)
        | Action::Tool(Tool::Numbered)
        | Action::Tool(Tool::Text)
        | Action::Stroke => (BLUE, BLUE_FILL),
        Action::Tool(Tool::Marker) | Action::Tool(Tool::Spotlight) | Action::Pin => {
            (AMBER, AMBER_FILL)
        }
        Action::Tool(Tool::Pen) => (ORANGE, AMBER_FILL),
        Action::Tool(Tool::Ocr)
        | Action::Tool(Tool::Translate)
        | Action::Tool(Tool::Mosaic)
        | Action::Scroll
        | Action::Beautify => (PURPLE, PURPLE_FILL),
        Action::Rotate | Action::Undo | Action::Redo | Action::Topmost | Action::Copy => {
            (TEAL, TEAL_FILL)
        }
        Action::Save | Action::Done => (GREEN, GREEN_FILL),
        Action::Tool(Tool::Eraser) | Action::Close | Action::Minimize => (RED, RED_FILL),
        _ => (BLUE, BLUE_FILL),
    }
}

fn draw_action_icon(dc: HDC, action: Action, rect: RECT, color: u32, stroke: u8, colored: bool) {
    // 有 icons.png 素材包就贴图（微信原图），没有才走下面的自绘
    if let Some(index) = pack_index(action) {
        if icon_pack().is_some() {
            // 素材包每格自带 8% 留白，这里再收一点，视觉大小和自绘图标齐平
            let inset = s(2.0);
            let target = RECT {
                left: rect.left + inset,
                top: rect.top + inset,
                right: rect.right - inset,
                bottom: rect.bottom - inset,
            };
            unsafe { draw_pack_icon(dc, index, target, color, colored) };
            return;
        }
    }
    // 彩色模式下优先用「规范版」画法（软盘、U 型箭头、图钉…），不认识的再走老画法
    if colored && unsafe { specicons::draw(dc, action, rect) } {
        return;
    }
    let (color, fill) = if colored {
        let (ink, tint) = icon_color(action);
        (ink, Some(tint))
    } else {
        (color, None)
    };
    unsafe {
        let w = rect.right - rect.left;
        let h = rect.bottom - rect.top;
        let cx = (rect.left + rect.right) / 2;
        let cy = (rect.top + rect.bottom) / 2;
        let r = (w.min(h) as f32 * 0.30).round().max(3.0) as i32;
        let pen = s(1.4).max(1); // 微信那套是 1.5px 细线
        let rx = cx - r;
        let ry = cy - r;
        let bx = cx + r;
        let by = cy + r;

        match action {
            // ✥ 四向箭头（移动 / 选择）
            Action::Tool(Tool::Move) => {
                if let Some(tint) = fill {
                    icon_fill_round(dc, 2, rx, ry, bx, by, tint);
                }
                icon_line(dc, cx - r, cy, cx + r, cy, pen, color);
                icon_line(dc, cx, cy - r, cx, cy + r, pen, color);
                let arm = s(3.6).max(2);
                for (dx, dy) in [(-1, 0), (1, 0), (0, -1), (0, 1)] {
                    let (tx, ty) = (cx + dx * r, cy + dy * r);
                    if dx != 0 {
                        icon_line(dc, tx, ty, tx - dx * arm, ty - arm, pen, color);
                        icon_line(dc, tx, ty, tx - dx * arm, ty + arm, pen, color);
                    } else {
                        icon_line(dc, tx, ty, tx - arm, ty - dy * arm, pen, color);
                        icon_line(dc, tx, ty, tx + arm, ty - dy * arm, pen, color);
                    }
                }
            }
            // ▢ 圆角矩形
            Action::Tool(Tool::Rect) => {
                if let Some(tint) = fill {
                    icon_fill_round(dc, 2, rx, ry, bx, by, tint);
                }
                icon_outline(dc, 2, rx, ry, bx, by, pen, color)
            }
            // ◯ 正圆
            Action::Tool(Tool::Ellipse) => icon_outline(dc, 1, rx, ry, bx, by, pen, color),
            // ↗ 斜线 + 开口的 V 形箭头（微信不是实心箭头）
            Action::Tool(Tool::Arrow) => {
                let (ax, ay) = (cx - r, cy + r);
                let (tx, ty) = (cx + r, cy - r);
                icon_line(dc, ax, ay, tx - s(1.0), ty + s(1.0), pen, color);
                let arm = s(7.0);
                icon_line(dc, tx, ty, tx - arm, ty + s(1.0), pen, color);
                icon_line(dc, tx, ty, tx - s(1.0), ty + arm, pen, color);
            }
            // ✎ 空心铅笔：笔杆 + 笔尖
            Action::Tool(Tool::Pen) => {
                // 45° 笔杆的「垂直方向」也是 45°，所以两个角点各自 ±(hx, hx)
                let hx = s(2.6);
                let (x1, y1) = (cx - r + s(3.0), cy + r - s(3.0)); // 笔尖
                let (x2, y2) = (cx + r - s(3.0), cy - r + s(3.0)); // 笔尾
                let body = [
                    POINT { x: x1, y: y1 },
                    POINT { x: x1 + hx, y: y1 + hx },
                    POINT { x: x2 + hx, y: y2 + hx },
                    POINT { x: x2 - hx, y: y2 - hx },
                    POINT { x: x1 - hx, y: y1 - hx },
                ];
                icon_polyline(dc, &body, pen, color, true);
                // 笔尖那道分界线
                icon_line(dc, x1 + hx, y1 + hx, x1 - hx, y1 - hx, pen, color);
            }
            // ▦ 方框里一个棋盘（微信就是框 + 格子）
            Action::Tool(Tool::Mosaic) => {
                if let Some(tint) = fill {
                    icon_fill_round(dc, 2, rx, ry, bx, by, tint);
                }
                icon_outline(dc, 2, rx, ry, bx, by, pen, color);
                let inset = s(3.0);
                let cell = ((r * 2 - inset * 2) as f32 / 3.0).max(2.0);
                let cell = cell.round() as i32;
                for gy in 0..3 {
                    for gx in 0..3 {
                        if (gx + gy) % 2 != 0 {
                            continue;
                        }
                        let l = cx - r + inset + gx * cell;
                        let t = cy - r + inset + gy * cell;
                        icon_dot(dc, l, t, l + cell - s(1.0), t + cell - s(1.0), color);
                    }
                }
            }
            // A 加一条下划线（翻译）
            Action::Tool(Tool::Translate) => {
                if let Some(tint) = fill {
                    icon_fill_round(dc, 2, rx, ry, bx, by, tint);
                }
                icon_outline(dc, 2, rx, ry, bx, by, pen, color);
                draw_glyph_sized(dc, "A", rect, color, 8.0);
                icon_line(dc, cx - s(6.0), cy + s(7.0), cx + s(6.0), cy + s(7.0), pen, color);
            }
            // T（外面一个方框，和微信一致）
            Action::Tool(Tool::Text) => {
                if let Some(tint) = fill {
                    icon_fill_round(dc, 2, rx, ry, bx, by, tint);
                }
                icon_outline(dc, 2, rx, ry, bx, by, pen, color);
                let bar = (r as f32 * 0.45) as i32;
                icon_line(dc, cx - bar, cy - bar, cx + bar, cy - bar, pen, color);
                icon_line(dc, cx, cy - bar, cx, cy + bar, pen, color);
            }
            // Ⓐ 方框里一个 A（取字）
            Action::Tool(Tool::Ocr) => {
                if let Some(tint) = fill {
                    icon_fill_round(dc, 2, rx, ry, bx, by, tint);
                }
                icon_outline(dc, 2, rx, ry, bx, by, pen, color);
                draw_glyph_sized(dc, "A", rect, color, 8.0);
            }
            // ≡ 三条粗细递增的线 + 当前档小圆点（微信没有，保持细线风格）
            Action::Stroke => {
                let current = stroke.min(2) as usize;
                for (i, level) in [1i32, 2, 3].iter().enumerate() {
                    let ly = cy - s(6.0) + i as i32 * s(6.0);
                    icon_line(dc, cx - r, ly, cx + r - s(4.0), ly, (*level * s(1.0)).max(1), color);
                    if i == current {
                        let dot = s(1.6).max(1);
                        icon_dot(dc, cx + r - dot, ly - dot, cx + r + dot, ly + dot, color);
                    }
                }
            }
            // 一条粗斜笔迹（和细线区分开）
            Action::Tool(Tool::Marker) => {
                icon_line(dc, cx - r, cy + r - s(2.0), cx + r, cy - r + s(2.0), s(4.0).max(2), color);
            }
            // ╱ 一条斜线
            Action::Tool(Tool::Line) => {
                icon_line(dc, cx - r, cy + r, cx + r, cy - r, pen, color);
            }
            // 实心圆里一个 1（序号）
            Action::Tool(Tool::Numbered) => {
                let brush = CreateSolidBrush(color);
                let old_b = SelectObject(dc, brush as HGDIOBJ);
                let outline = CreatePen(0, 1, color);
                let old_p = SelectObject(dc, outline as HGDIOBJ);
                windows_sys::Win32::Graphics::Gdi::Ellipse(dc, rx, ry, bx, by);
                SelectObject(dc, old_p);
                DeleteObject(outline as *mut _);
                SelectObject(dc, old_b);
                DeleteObject(brush as *mut _);
                draw_glyph_sized(dc, "1", rect, 0x00FF_FFFF, 9.0);
            }
            // 橡皮：斜的方块 + 一道斜线
            Action::Tool(Tool::Eraser) => {
                let hx = s(3.0);
                let body = [
                    POINT { x: cx - r, y: cy - r + s(5.0) },
                    POINT { x: cx - r + s(6.0), y: cy - r },
                    POINT { x: cx + r, y: cy + r - s(5.0) },
                    POINT { x: cx + r - s(6.0), y: cy + r },
                ];
                icon_polyline(dc, &body, pen, color, true);
                icon_line(dc, cx - hx, cy + hx, cx + hx, cy - hx, pen, color);
            }
            // 方框外压暗、中间亮（聚光灯）
            Action::Tool(Tool::Spotlight) => {
                if let Some(tint) = fill {
                    icon_fill_round(dc, 2, rx, ry, bx, by, tint);
                }
                icon_outline(dc, 2, rx, ry, bx, by, pen, color);
                let inner = s(5.0);
                icon_dot(dc, cx - inner, cy - inner, cx + inner, cy + inner, color);
                icon_outline(dc, 1, cx - inner, cy - inner, cx + inner, cy + inner, pen, color);
            }
            // ▣ 双层框（美化：图外面再套一层）
            Action::Beautify => {
                if let Some(tint) = fill {
                    icon_fill_round(dc, 2, rx, ry, bx, by, tint);
                }
                icon_outline(dc, 2, rx, ry, bx, by, pen, color);
                let inset = s(3.0);
                icon_outline(dc, 0, rx + inset, ry + inset, bx - inset, by - inset, pen, color);
            }
            // ↻ 顺时针整圈 + 箭头
            Action::Rotate => {
                let arc_pen = CreatePen(0, pen, color);
                let old = SelectObject(dc, arc_pen as HGDIOBJ);
                windows_sys::Win32::Graphics::Gdi::Arc(
                    dc,
                    cx - r,
                    cy - r,
                    cx + r,
                    cy + r,
                    cx + r,
                    cy,
                    cx,
                    cy + r,
                );
                SelectObject(dc, old);
                DeleteObject(arc_pen as *mut _);
                let arm = s(5.0);
                icon_line(dc, cx + r, cy, cx + r - arm, cy - s(3.0), pen, color);
                icon_line(dc, cx + r, cy, cx + r - s(2.0), cy + s(1.0), pen, color);
            }
            // ↷ 上半圈 + 右端开口箭头（和撤销左右对称）
            Action::Redo => {
                let arc_pen = CreatePen(0, pen, color);
                let old = SelectObject(dc, arc_pen as HGDIOBJ);
                windows_sys::Win32::Graphics::Gdi::Arc(
                    dc,
                    cx - r,
                    cy - r,
                    cx + r,
                    cy + r,
                    cx - r,
                    cy,
                    cx + r,
                    cy,
                );
                SelectObject(dc, old);
                DeleteObject(arc_pen as *mut _);
                let arm = s(5.0);
                icon_line(dc, cx + r, cy, cx + r - s(1.0), cy - arm, pen, color);
                icon_line(dc, cx + r, cy, cx + r + arm, cy - s(1.0), pen, color);
            }
            // ↶ 上半圈 + 开口箭头
            Action::Undo => {
                let arc_pen = CreatePen(0, pen, color);
                let old = SelectObject(dc, arc_pen as HGDIOBJ);
                windows_sys::Win32::Graphics::Gdi::Arc(
                    dc,
                    cx - r,
                    cy - r,
                    cx + r,
                    cy + r,
                    cx + r,
                    cy,
                    cx - r,
                    cy,
                );
                SelectObject(dc, old);
                DeleteObject(arc_pen as *mut _);
                // 左端向下的开口箭头
                let arm = s(5.0);
                icon_line(dc, cx - r, cy, cx - r + s(1.0), cy - arm, pen, color);
                icon_line(dc, cx - r, cy, cx - r - arm, cy - s(1.0), pen, color);
            }
            // ⤓ 方框里一个向下的箭头（微信的下载/保存就是这样）
            Action::Save => {
                if let Some(tint) = fill {
                    icon_fill_round(dc, 2, rx, ry, bx, by, tint);
                }
                icon_outline(dc, 2, rx, ry, bx, by, pen, color);
                let tip = cy + s(4.0);
                icon_line(dc, cx, cy - s(5.0), cx, tip, pen, color);
                let arm = s(4.0);
                icon_line(dc, cx, tip, cx - arm, tip - arm, pen, color);
                icon_line(dc, cx, tip, cx + arm, tip - arm, pen, color);
            }
            // 📌 空心图钉：梯形头 + 针 + 底座
            Action::Pin => {
                let head_w = (r as f32 * 0.62) as i32;
                let head_h = (r as f32 * 0.95) as i32;
                let head = [
                    POINT { x: cx - head_w, y: cy - r },
                    POINT { x: cx + head_w, y: cy - r },
                    POINT { x: cx + s(1.5), y: cy - r + head_h },
                    POINT { x: cx - s(1.5), y: cy - r + head_h },
                ];
                icon_polyline(dc, &head, pen, color, true);
                icon_line(dc, cx, cy - r + head_h, cx, cy + r, pen, color);
                // 底座那一道横线（微信的图钉有）
                let base = (r as f32 * 0.45) as i32;
                icon_line(dc, cx - base, cy + r, cx + base, cy + r, pen, color);
            }
            // ⧉ 两张叠起来的方框（复制）
            Action::Copy => {
                let d = (r as f32 * 0.78) as i32;
                icon_outline(
                    dc,
                    2,
                    cx - d,
                    cy - d + s(3.0),
                    cx + d - s(3.0),
                    cy + d,
                    pen,
                    color,
                );
                icon_outline(
                    dc,
                    2,
                    cx - d + s(3.0),
                    cy - d,
                    cx + d,
                    cy + d - s(3.0),
                    pen,
                    color,
                );
            }
            // 置顶：顶上一横 + 向上箭头（微信没有这个按钮，保持同一套画法）
            Action::Topmost => {
                icon_line(dc, cx - r, cy - r, cx + r, cy - r, pen, color);
                icon_line(dc, cx, cy + r, cx, cy - r + s(3.0), pen, color);
                let arm = s(4.0);
                icon_line(dc, cx, cy - r + s(3.0), cx - arm, cy - r + s(3.0) + arm, pen, color);
                icon_line(dc, cx, cy - r + s(3.0), cx + arm, cy - r + s(3.0) + arm, pen, color);
            }
            Action::Minimize => icon_line(dc, cx - r, cy, cx + r, cy, pen, color),
            // × 微信是红的
            Action::Close => {
                let arm = (r as f32 * 0.85) as i32;
                icon_line(dc, cx - arm, cy - arm, cx + arm, cy + arm, pen + 1, color);
                icon_line(dc, cx - arm, cy + arm, cx + arm, cy - arm, pen + 1, color);
            }
            // ✓ 微信是绿的
            Action::Done => {
                icon_line(dc, cx - r, cy, cx - s(2.0), cy + r - s(2.0), pen + 2, color);
                icon_line(
                    dc,
                    cx - s(2.0),
                    cy + r - s(2.0),
                    cx + r,
                    cy - r + s(1.0),
                    pen + 2,
                    color,
                );
            }
            _ => {}
        }
    }
}

/// 按指定字号画一个居中字符（T / A 用）
fn draw_glyph_sized(dc: HDC, text: &str, rect: RECT, color: u32, points: f32) {
    unsafe {
        let font = cached_font(points, 400);
        let old = SelectObject(dc, font as HGDIOBJ);
        SetBkMode(dc, TRANSPARENT as i32);
        SetTextColor(dc, color);
        let mut target = rect;
        DrawTextW(
            dc,
            wide(text).as_ptr(),
            -1,
            &mut target,
            DT_CENTER | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
        );
        SelectObject(dc, old);
    }
}

/// hover 时在底栏上方弹一个小标签（图标没文字，靠它认工具）
unsafe fn composite(editor: &Editor) -> Bitmap {
    let (dc, dib, bits) = make_dib(editor.base.width, editor.base.height);
    let mut out = Bitmap::new(editor.base.width, editor.base.height);
    if dib.is_null() {
        return out;
    }

    let mut copy = editor.clone_for_render();
    copy.scale = 1.0;
    copy.image_left = 0;
    copy.image_top = 0;

    blit_bitmap(dc, &editor.base, 0, 0, editor.base.width, editor.base.height);
    draw_shapes(dc, &copy, 0);

    if !bits.is_null() {
        std::ptr::copy_nonoverlapping(bits, out.pixels.as_mut_ptr(), out.pixels.len());
    }

    DeleteObject(dib as *mut _);
    DeleteDC(dc);

    if editor.beautify {
        beautify_bitmap(&out)
    } else {
        out
    }
}

/// 美化：四周留白 + 淡渐变底 + 圆角。只在导出/复制/贴图这条路上做，
/// 编辑窗里不动像素（想改随时关掉再导出）。
fn beautify_bitmap(source: &Bitmap) -> Bitmap {
    let pad = 28.max((source.width.min(source.height) as f32 * 0.06) as i32);
    let width = source.width + pad * 2;
    let height = source.height + pad * 2;
    let min_side = source.width.min(source.height);
    // 小图（<28px）上 radius 不能超过短边一半，否则左右圆角判定区间重叠、四角切得不对称；
    // 1px/2px 图任意像素都是角落，radius 必须为 0，否则原图像素会被整块切光只剩背景
    let radius = if min_side < 3 {
        0
    } else {
        14.max((min_side as f32 * 0.02) as i32).min(min_side / 2)
    };
    let mut out = Bitmap {
        width,
        height,
        pixels: vec![0u8; (width * height * 4) as usize],
    };

    // 底色：上浅下深，很淡
    for y in 0..height {
        let t = y as f32 / height.max(1) as f32;
        let r = (246.0 - 10.0 * t) as u8;
        let g = (247.0 - 9.0 * t) as u8;
        let b = (250.0 - 8.0 * t) as u8;
        for x in 0..width {
            let offset = ((y * width + x) * 4) as usize;
            out.pixels[offset] = b;
            out.pixels[offset + 1] = g;
            out.pixels[offset + 2] = r;
            out.pixels[offset + 3] = 255;
        }
    }

    // 贴图，四个角按半径切掉（圆角矩形判定）
    for y in 0..source.height {
        for x in 0..source.width {
            let dx = if x < radius {
                radius - x
            } else if x >= source.width - radius {
                x - (source.width - radius - 1)
            } else {
                0
            };
            let dy = if y < radius {
                radius - y
            } else if y >= source.height - radius {
                y - (source.height - radius - 1)
            } else {
                0
            };
            if dx > 0 && dy > 0 && dx * dx + dy * dy > radius * radius {
                continue;
            }
            let src = ((y * source.width + x) * 4) as usize;
            let dst = (((y + pad) * width + (x + pad)) * 4) as usize;
            out.pixels[dst..dst + 4].copy_from_slice(&source.pixels[src..src + 4]);
        }
    }
    out
}

impl Editor {
    fn snapshot(&self) -> HistoryState {
        HistoryState {
            shapes: self.shapes.clone(),
            next_number: self.next_number,
        }
    }

    /// 新画的图形入栈，同时把重做栈清掉（和常见编辑器一致）
    fn push_shape(&mut self, shape: Shape) {
        let before = self.snapshot();
        self.shapes.push(shape);
        self.history.push(before);
        self.future.clear();
    }

    /// 删掉一条标注；先存快照，Ctrl+Z 能恢复
    fn remove_shape(&mut self, index: usize) {
        if index >= self.shapes.len() {
            return;
        }
        let before = self.snapshot();
        self.shapes.remove(index);
        self.history.push(before);
        self.future.clear();
    }

    /// 拖动结束：真有位移才记一条历史，单击没动不留空撤销
    fn commit_move(&mut self, drag: MoveDrag) {
        let Some(current) = self.shapes.get(drag.index) else {
            return;
        };
        if *current == drag.original {
            return;
        }
        let mut before = self.snapshot();
        if let Some(slot) = before.shapes.get_mut(drag.index) {
            *slot = drag.original;
        }
        self.history.push(before);
        self.future.clear();
    }

    /// 结束当前拖动：有位移就落一条历史；丢焦点 / 切工具 / 撤销前都要调用，
    /// 否则 `moving` 里的索引会指向已经被改过的 shapes。
    fn finish_move(&mut self) {
        if let Some(drag) = self.moving.take() {
            self.commit_move(drag);
        }
    }

    /// 鼠标捕获被外部抢走（Alt+Tab / 弹窗）：没等到 WM_LBUTTONUP，把没收笔的
    /// 移动、平移、绘制、按钮按压全部收掉；正在拖的标注先落定到当前位置。
    fn abort_interaction(&mut self) {
        self.finish_move();
        self.pan = None;
        self.pan_source = PAN_NONE;
        self.drag_from = None;
        self.drag_to = None;
        self.pen_points.clear();
        self.pressed = None;
    }

    fn undo(&mut self) -> bool {
        self.finish_move();
        let Some(previous) = self.history.pop() else {
            return false;
        };
        let current = self.snapshot();
        self.future.push(current);
        self.shapes = previous.shapes;
        self.next_number = previous.next_number;
        true
    }

    fn redo(&mut self) -> bool {
        self.finish_move();
        let Some(next) = self.future.pop() else {
            return false;
        };
        let current = self.snapshot();
        self.history.push(current);
        self.shapes = next.shapes;
        self.next_number = next.next_number;
        true
    }

    /// 旋转：把当前图形和历史快照里的坐标一起转，旋转后撤销还能用
    fn rotate_shapes(&mut self, width: i32, height: i32) {
        for shape in self.shapes.iter_mut() {
            *shape = rotate_shape(shape, width, height);
        }
        for state in self.history.iter_mut().chain(self.future.iter_mut()) {
            for shape in state.shapes.iter_mut() {
                *shape = rotate_shape(shape, width, height);
            }
        }
    }

    /// 只为了给 composite 传一份 scale=1 的参数
    fn clone_for_render(&self) -> Editor {
        Editor {
            base: self.base.clone(),
            shapes: self.shapes.clone(),
            history: Vec::new(),
            future: Vec::new(),
            moving: None,
            releasing: false,
            next_number: self.next_number,
            beautify: self.beautify,
            title_h: self.title_h,
            title_rect: self.title_rect,
            bottom_strip: self.bottom_strip,
            probed: true,
            bar: self.bar,
            screen: self.screen,
            base_scale: self.base_scale,
            zoom: self.zoom,
            pan: None,
            pan_source: PAN_NONE,
            tool: self.tool,
            scale: 1.0,
            image_left: 0,
            image_top: 0,
            drag_from: None,
            drag_to: None,
            pen_points: Vec::new(),
            text: None,
            stroke: 1,
            topmost: self.topmost,
            buttons: Vec::new(),
            pressed: None,
            hover: None,
            tooltip_rect: RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            },
            toast_rect: RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            },
            toast: None,
            source: None,
            back: None,
        }
    }
}

fn clipboard_bitmap(bitmap: &Bitmap) -> bool {
    unsafe {
        let header = 40usize;
        let stride = bitmap.width as usize * 4;
        let size = header + stride * bitmap.height as usize;
        let handle = GlobalAlloc(GMEM_MOVEABLE, size);
        if handle.is_null() {
            return false;
        }

        let pointer = GlobalLock(handle) as *mut u8;
        if pointer.is_null() {
            let _ = GlobalFree(handle);
            return false;
        }

        // BITMAPINFOHEADER，高度为正 = 行序自底向上
        std::ptr::write_bytes(pointer, 0, header);
        let mut info: BITMAPINFOHEADER = std::mem::zeroed();
        info.biSize = header as u32;
        info.biWidth = bitmap.width;
        info.biHeight = bitmap.height;
        info.biPlanes = 1;
        info.biBitCount = 32;
        info.biCompression = 0;
        info.biSizeImage = (stride * bitmap.height as usize) as u32;
        std::ptr::copy_nonoverlapping(
            &info as *const _ as *const u8,
            pointer,
            header,
        );

        for row in 0..bitmap.height {
            let src = (bitmap.height - 1 - row) as usize * stride;
            let dst = header + row as usize * stride;
            std::ptr::copy_nonoverlapping(
                bitmap.pixels.as_ptr().add(src),
                pointer.add(dst),
                stride,
            );
        }

        GlobalUnlock(handle);

        if OpenClipboard(std::ptr::null_mut()) != 0 {
            EmptyClipboard();
            // 成功时所有权交给剪贴板；失败要自己释放，否则这块内存就漏了
            let ok = !SetClipboardData(CF_DIB, handle as *mut _).is_null();
            if !ok {
                let _ = GlobalFree(handle);
            }
            CloseClipboard();
            ok
        } else {
            let _ = GlobalFree(handle);
            false
        }
    }
}

/// 提交当前文字并复制合成结果；返回是否真的写进剪贴板。
/// 剪贴板被别的程序占着时 OpenClipboard 会失败，旧代码不管成败都提示「已复制」并直接关窗，
/// 用户会丢掉刚编辑好的图；现在失败要保留编辑窗并提示失败。
unsafe fn copy_current(hwnd: HWND) -> bool {
    commit_text(hwnd);
    let editor = editor_state(hwnd);
    if editor.is_null() {
        return false;
    }
    let bitmap = composite(&*editor);
    clipboard_bitmap(&bitmap)
}

unsafe fn copy_and_report(hwnd: HWND) {
    if copy_current(hwnd) {
        SetWindowTextW(hwnd, wide("截图编辑 · 已复制到剪贴板").as_ptr());
        show_toast(hwnd, "已复制到剪贴板");
    } else {
        SetWindowTextW(hwnd, wide("截图编辑 · 复制失败").as_ptr());
        show_toast(hwnd, "复制失败：剪贴板被占用");
    }
}

/// 保存结果：取消和真失败要区分开 —— 用户点「取消」不该弹权限/磁盘的警告
enum SaveOutcome {
    /// 存成功了：带上路径，确认框里要拿它「打开」
    Saved(String),
    Cancelled,
    Failed,
}

fn save_bitmap(bitmap: &Bitmap, owner: HWND) -> SaveOutcome {
    unsafe {
        let mut name = vec![0u16; 512];
        let mut filter: Vec<u16> = "PNG 图片\0*.png\0所有文件\0*.*\0\0".encode_utf16().collect();
        let mut title = wide("保存截图");
        let mut ext = wide("png");

        let mut local: windows_sys::Win32::Foundation::SYSTEMTIME = std::mem::zeroed();
        GetLocalTime2(&mut local);
        let default_name = format!(
            "Shot_{:04}{:02}{:02}_{:02}{:02}{:02}.png",
            local.wYear, local.wMonth, local.wDay, local.wHour, local.wMinute, local.wSecond
        );
        let default: Vec<u16> = default_name.encode_utf16().collect();
        name[..default.len()].copy_from_slice(&default);

        let mut dialog: OPENFILENAMEW = std::mem::zeroed();
        dialog.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
        dialog.hwndOwner = owner;
        dialog.lpstrFilter = filter.as_mut_ptr();
        dialog.lpstrFile = name.as_mut_ptr();
        dialog.nMaxFile = name.len() as u32;
        dialog.lpstrFileTitle = std::ptr::null_mut();
        dialog.nMaxFileTitle = 0;
        dialog.lpstrInitialDir = std::ptr::null();
        dialog.lpstrTitle = title.as_mut_ptr();
        dialog.lpstrDefExt = ext.as_mut_ptr();
        dialog.Flags = OFN_OVERWRITEPROMPT | OFN_PATHMUSTEXIST;

        if GetSaveFileNameW(&mut dialog) == 0 {
            // 对话框返回 0 有两种：用户点了取消（扩展错误码为 0），或者真出错
            return if CommDlgExtendedError() == 0 {
                SaveOutcome::Cancelled
            } else {
                SaveOutcome::Failed
            };
        }

        let length = name.iter().position(|c| *c == 0).unwrap_or(name.len());
        let path = String::from_utf16_lossy(&name[..length]);

        let mut rgba = Vec::with_capacity(bitmap.pixels.len());
        for pixel in bitmap.pixels.chunks_exact(4) {
            rgba.push(pixel[2]);
            rgba.push(pixel[1]);
            rgba.push(pixel[0]);
            rgba.push(255);
        }

        let buffer = match image::RgbaImage::from_raw(
            bitmap.width as u32,
            bitmap.height as u32,
            rgba,
        ) {
            Some(buffer) => buffer,
            None => return SaveOutcome::Failed,
        };

        // 始终按 PNG 编码：README 承诺「另存为 PNG」，而 image::save 会按扩展名猜格式；
        // 用户从「所有文件」里敲个 .jpg/.bmp 时，旧代码要么按错格式保存、要么直接失败并误报磁盘/权限问题
        if buffer
            .save_with_format(&path, image::ImageFormat::Png)
            .is_ok()
        {
            SaveOutcome::Saved(path)
        } else {
            SaveOutcome::Failed
        }
    }
}

fn open_pin(bitmap: Bitmap) -> bool {
    unsafe {
        let instance = GetModuleHandleW(std::ptr::null());
        let class = wide(PIN_CLASS);
        let wc = WNDCLASSW {
            // 要收到 WM_LBUTTONDBLCLK 必须在注册类时带 CS_DBLCLKS；
            // 原来 style=0，README 写的「双击关闭贴图」实际收不到消息
            style: CS_DBLCLKS,
            lpfnWndProc: Some(pin_proc),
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

        let mut cursor = POINT { x: 0, y: 0 };
        GetCursorPos(&mut cursor);

        // 贴图按图片像素 1:1 显示（位图本身是物理像素，不能再除 ui_scale，
        // 否则 150% 屏上贴图会缩成 2/3 大小）；也不再改全局 UI_SCALE，
        // 免得编辑窗还开着时被贴图所在屏的缩放带偏
        let width = bitmap.width;
        let height = bitmap.height;
        // 贴图从鼠标位置弹出来；点击「贴图」按钮时鼠标在屏幕下方，不夹进工作区的话
        // 整张图会从按钮处往下弹、大部分落在屏幕外（尤其高 DPI 1:1 尺寸下更明显）
        let work = crate::work_area_at(cursor);
        let win_w = width.max(60);
        let win_h = height.max(40);
        let x = cursor.x.clamp(work.left, (work.right - win_w).max(work.left));
        let y = cursor.y.clamp(work.top, (work.bottom - win_h).max(work.top));

        let state = Box::into_raw(Box::new(bitmap));
        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            class.as_ptr(),
            wide("贴图").as_ptr(),
            WS_POPUP | WS_VISIBLE,
            x,
            y,
            win_w,
            win_h,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            instance,
            std::ptr::null(),
        );

        if hwnd.is_null() {
            drop(Box::from_raw(state));
            return false;
        }

        SetWindowLongPtrW(hwnd, GWLP_USERDATA, state as isize);
        ShowWindow(hwnd, SW_SHOW);
        // 贴图要能直接按 Esc 关闭：显式拿前台/焦点，别让 Esc 落到后面的编辑窗上
        SetForegroundWindow(hwnd);
        SetFocus(hwnd);
        SetWindowPos(hwnd, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
        true
    }
}

unsafe extern "system" fn pin_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_LBUTTONDOWN => {
            ReleaseCapture();
            SendMessageW(hwnd, WM_NCLBUTTONDOWN, HTCAPTION as WPARAM, 0);
            0
        }
        WM_LBUTTONDBLCLK | WM_RBUTTONUP => {
            DestroyWindow(hwnd);
            0
        }
        WM_KEYDOWN => {
            if wparam as u32 == 0x1B {
                DestroyWindow(hwnd);
            }
            0
        }
        WM_ERASEBKGND => 1,
        WM_PAINT => {
            let state = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Bitmap;
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let hdc = BeginPaint(hwnd, &mut ps);
            if !state.is_null() {
                let bitmap = &*state;
                let mut client = RECT {
                    left: 0,
                    top: 0,
                    right: 0,
                    bottom: 0,
                };
                GetClientRect(hwnd, &mut client);
                blit_bitmap(hdc, bitmap, 0, 0, client.right, client.bottom);
            }
            EndPaint(hwnd, &mut ps);
            0
        }
        WM_DESTROY => {
            let state = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Bitmap;
            if !state.is_null() {
                drop(Box::from_raw(state));
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            }
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

// 文字工具用真正的 EDIT 子窗口：这样才能用中文输入法
static mut TEXT_OLD_PROC: isize = 0;

unsafe extern "system" fn text_edit_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let parent = GetParent(hwnd);
    match msg {
        WM_KEYDOWN => {
            let key = wparam as u32;
            if key == 0x0D {
                commit_text(parent);
                return 0;
            }
            if key == 0x1B {
                cancel_text(parent);
                return 0;
            }
            // 正在输入文字时焦点在 EDIT 上，父窗口收不到 Ctrl+S；提交文字后转给父窗口保存，
            // 不然 README 写的 Ctrl+S 在文字输入状态下完全没反应
            if key == 0x53 && GetKeyState(0x11) < 0 {
                commit_text(parent);
                SendMessageW(parent, WM_KEYDOWN, wparam, lparam);
                return 0;
            }
        }
        WM_MOUSEWHEEL => {
            // 滚轮默认发给焦点窗口（这里是 EDIT 子窗），父窗口收不到；先提交文字再转给父窗口缩放，
            // 否则正在输入文字时滚轮缩放完全没反应
            commit_text(parent);
            SendMessageW(parent, WM_MOUSEWHEEL, wparam, lparam);
            return 0;
        }
        WM_KILLFOCUS => {
            commit_text(parent);
            return 0;
        }
        _ => {}
    }

    let old: unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT =
        std::mem::transmute(TEXT_OLD_PROC);
    CallWindowProcW(Some(old), hwnd, msg, wparam, lparam)
}

unsafe fn cancel_text(parent: HWND) {
    let editor = editor_state(parent);
    if editor.is_null() {
        return;
    }
    if let Some(text) = (*editor).text.take() {
        DestroyWindow(text.hwnd);
    }
    let editor = &mut *editor;
    editor.text = None;
    SetFocus(parent);
    InvalidateRect(parent, std::ptr::null(), 0);
}

unsafe fn commit_text(parent: HWND) {
    let editor = editor_state(parent);
    if editor.is_null() {
        return;
    }
    let text_widget = (*editor).text.take();
    let Some(text_widget) = text_widget else {
        return;
    };

    // 按实际长度取：旧实现固定 512 的缓冲，长文本（>511 个 UTF-16 单元）提交时会被静默截断
    let capacity = (GetWindowTextLengthW(text_widget.hwnd).max(0) as usize).saturating_add(1);
    let mut buffer = vec![0u16; capacity.max(1)];
    let length = GetWindowTextW(text_widget.hwnd, buffer.as_mut_ptr(), buffer.len() as i32);
    let value = String::from_utf16_lossy(&buffer[..length.max(0) as usize]);

    DestroyWindow(text_widget.hwnd);

    let editor = &mut *editor;
    if !value.trim().is_empty() {
        editor.push_shape(Shape::Text {
            at: text_widget.at,
            text: value,
        });
    }
    SetFocus(parent);
    InvalidateRect(parent, std::ptr::null(), 0);
}

/// 文字输入框的实际物理宽高：start_text、输入虚线框、贴边夹取三处共用。
/// 最小 s160×18；但图片本身显示得比这更窄/更矮时，编辑框不能超出图片可视区，
/// 否则会被窗口区域裁掉（窄截图/极低缩放下打字看不见光标）。
fn text_edit_metrics(base_w: i32, base_h: i32, scale: f32, box_width: i32) -> (i32, i32) {
    let display_w = (base_w.max(1) as f32 * scale).round().max(1.0) as i32;
    let display_h = (base_h.max(1) as f32 * scale).round().max(1.0) as i32;
    let min_w = s(160.0).min(display_w);
    let min_h = 18.min(display_h);
    (
        ((box_width as f32 * scale).round() as i32).max(min_w),
        ((s(26.0) as f32 * scale).round() as i32).max(min_h),
    )
}

unsafe fn start_text(parent: HWND, at: (i32, i32), box_width: i32) {
    let editor = editor_state(parent);
    if editor.is_null() {
        return;
    }
    // 先收掉旧的输入框再取引用：commit_text 会改 Editor，不能一边拿着 &Editor 一边让它可变
    if (*editor).text.is_some() {
        commit_text(parent);
    }
    let editor_ref = &*editor;

    let instance = GetModuleHandleW(std::ptr::null());
    let scale = editor_ref.scale;
    // 输入框里的字必须和画上去的一样大：提交后 Shape::Text 用 12×scale 画，
    // 输入时却用 12 号字的话，缩放一放大就会「打完字突然变大」
    let (width, height) = text_edit_metrics(
        editor_ref.base.width,
        editor_ref.base.height,
        scale,
        box_width,
    );
    // 和 draw_shapes 一样用 round（scaled）：截断会让输入框和落笔位置在非整数缩放下差 1px
    let (at_x, at_y) = scaled(at, scale);
    let left = editor_ref.image_left + at_x;
    let top = editor_ref.image_top + at_y;

    let edit = CreateWindowExW(
        0,
        wide("EDIT").as_ptr(),
        std::ptr::null(),
        WS_CHILD | WS_VISIBLE | 0x0080, // ES_AUTOHSCROLL
        left,
        top,
        width,
        height,
        parent,
        std::ptr::null_mut(),
        instance,
        std::ptr::null(),
    );

    if edit.is_null() {
        return;
    }

    let font = cached_font(12.0 * scale, 700);
    SendMessageW(edit, WM_SETFONT, font as WPARAM, 1);
    TEXT_OLD_PROC = SetWindowLongPtrW(edit, GWLP_WNDPROC, text_edit_proc as *const () as isize);

    let editor = &mut *editor;
    editor.text = Some(TextEdit {
        hwnd: edit,
        at,
        width: box_width,
    });
    SetFocus(edit);
    InvalidateRect(parent, std::ptr::null(), 0);
}


unsafe fn editor_command(hwnd: HWND, action: Action) {
    let editor = editor_state(hwnd);
    if editor.is_null() {
        return;
    }

    match action {
        Action::Tool(tool) => {
            commit_text(hwnd);
            let editor = &mut *editor;
            editor.finish_move();
            // 再点一次同一个工具就取消选中
            editor.tool = if editor.tool == tool { Tool::None } else { tool };
            InvalidateRect(hwnd, std::ptr::null(), 0);
        }
        Action::Undo => {
            // 输入框里的内容还没入历史：先提交再撤销，避免先撤掉旧标注、之后提交又清掉重做栈
            commit_text(hwnd);
            let editor = &mut *editor;
            editor.undo();
            InvalidateRect(hwnd, std::ptr::null(), 0);
        }
        Action::Redo => {
            commit_text(hwnd);
            let editor = &mut *editor;
            editor.redo();
            InvalidateRect(hwnd, std::ptr::null(), 0);
        }
        Action::Rotate => {
            // 先收掉文字输入：输入框里的坐标是按旋转前的图算的
            commit_text(hwnd);
            let editor = &mut *editor;
            rotate_editor(hwnd, editor);
        }
        Action::Beautify => {
            let editor = &mut *editor;
            editor.beautify = !editor.beautify;
            show_toast(
                hwnd,
                if editor.beautify {
                    "美化：已开（复制/保存/贴图时加留白）"
                } else {
                    "美化：已关"
                },
            );
            InvalidateRect(hwnd, std::ptr::null(), 0);
        }
        Action::Stroke => {
            let editor = &mut *editor;
            editor.stroke = (editor.stroke + 1) % 3;
            let label = STROKE_LABELS[editor.stroke.min(2) as usize];
            // hover 时 tooltip 虽会变，但鼠标一移开就看不到当前档位；给个短提示
            show_toast(hwnd, &format!("笔触：{label}"));
            InvalidateRect(hwnd, std::ptr::null(), 0);
        }
        Action::Copy => {
            // ⧉ 复制：复制完直接收工，不用再点一次 ×
            // 剪贴板写失败时不能关窗，否则用户丢掉当前编辑结果
            if copy_current(hwnd) {
                DestroyWindow(hwnd);
            } else {
                show_toast(hwnd, "复制失败：剪贴板被占用");
            }
        }
        Action::Save => {
            commit_text(hwnd);
            let editor = &*editor;
            let bitmap = composite(editor);
            match save_bitmap(&bitmap, hwnd) {
                SaveOutcome::Saved(path) => {
                    SetWindowTextW(hwnd, wide("截图编辑 · 已保存").as_ptr());
                    if crate::dialog::saved_prompt(hwnd, "截图已保存", &path) {
                        crate::ui::open_path(&path);
                    }
                }
                // 用户自己点了取消，什么都不用说
                SaveOutcome::Cancelled => {}
                SaveOutcome::Failed => {
                    // 以前失败是完全静默的：磁盘满/没权限时用户以为存上了
                    MessageBoxW(
                        hwnd,
                        wide("保存失败：磁盘空间不足、没有写入权限，或路径无效。")
                            .as_ptr(),
                        wide("保存截图").as_ptr(),
                        MB_OK | MB_ICONWARNING,
                    );
                }
            }
        }
        Action::Pin => {
            commit_text(hwnd);
            let editor = &*editor;
            let bitmap = composite(editor);
            if !open_pin(bitmap) {
                // 以前 CreateWindow 失败完全静默，用户点了「贴图」什么都没发生
                show_toast(hwnd, "贴图失败：无法创建贴图窗口");
            }
        }
        Action::Topmost => {
            let editor = &mut *editor;
            editor.topmost = !editor.topmost;
            crate::set_editor_topmost(PANEL, editor.topmost);
            let insert = if editor.topmost { HWND_TOPMOST } else { HWND_NOTOPMOST };
            // 置顶要盖过任务栏：先补上 WS_EX_TOPMOST，再插到 topmost 组的最前面
            let style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
            let style = if editor.topmost {
                style | WS_EX_TOPMOST
            } else {
                style & !WS_EX_TOPMOST
            };
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, style as isize);
            SetWindowPos(hwnd, insert, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
            if editor.topmost {
                // 任务栏也是 topmost：把自己再抬到 topmost 组最前面，并激活一下，才盖得住
                SetForegroundWindow(hwnd);
                SetWindowPos(hwnd, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE);
            }
            SetWindowTextW(
                hwnd,
                wide(if editor.topmost {
                    "截图编辑 · 已置顶"
                } else {
                    "截图编辑 · 不置顶"
                })
                .as_ptr(),
            );
            show_toast(hwnd, if editor.topmost { "已置顶" } else { "已取消置顶" });
        }
        Action::Minimize => {
            ShowWindow(hwnd, SW_MINIMIZE);
        }
        Action::Scroll => {
            commit_text(hwnd);
            let editor = &*editor;
            let bitmap = editor.base.clone();
            let screen = editor.screen;
            let panel = PANEL;
            DestroyWindow(hwnd);
            crate::scroll::start(panel, bitmap, screen);
        }
        Action::Done => {
            // 微信的 ✓：复制到剪贴板然后直接收工
            if copy_current(hwnd) {
                DestroyWindow(hwnd);
            } else {
                show_toast(hwnd, "复制失败：剪贴板被占用");
            }
        }
        Action::Close => {
            DestroyWindow(hwnd);
        }
    }
}

/// 键盘选工具：和工具栏选工具一致，先落定正在拖的标注、清掉未收笔的预览
unsafe fn select_tool_by_key(hwnd: HWND, tool: Tool) {
    let editor = editor_state(hwnd);
    if editor.is_null() {
        return;
    }
    let editor = &mut *editor;
    editor.finish_move();
    editor.tool = tool;
    editor.drag_from = None;
    editor.drag_to = None;
    editor.pen_points.clear();
    // 鼠标正按着某个工具栏按钮时按字母切工具：松开鼠标不能再触发那个旧按钮
    // （否则按着「复制」按 V，松手会复制并关窗）
    editor.pressed = None;
    InvalidateRect(hwnd, std::ptr::null(), 0);
}

unsafe fn hit_button(editor: &Editor, point: POINT) -> Option<Action> {
    // 不在底栏那一条里就不可能是点按钮：直接放行给画布
    let bar = editor.bar;
    let title = editor.title_rect;
    let in_bar = point.y >= bar.top && point.y <= bar.bottom;
    let in_title = point.y >= title.top && point.y <= title.bottom;
    if !in_bar && !in_title {
        return None;
    }
    for (rect, action) in &editor.buttons {
        if point.x >= rect.left && point.x <= rect.right && point.y >= rect.top && point.y <= rect.bottom {
            return Some(*action);
        }
    }
    None
}

/// 窗口被拖到另一块缩放不同的屏：按新屏的缩放重排（工具条高度、图片显示比例、居中偏移）。
///
/// 不处理 `WM_DPICHANGED` 的话，`s()` 和图片 `scale` 都还是旧屏那份，
/// 箭头 / 矩形就会重新出现偏移（就是修掉的那个「错位」的另一种触发方式）。
unsafe fn editor_relayout(hwnd: HWND, suggested: *const RECT) {
    let pointer = editor_state(hwnd);
    if pointer.is_null() {
        return;
    }
    // 换屏会改 scale/位置/字号基准：先把正在输入的文字按旧布局提交掉
    commit_text(hwnd);
    // 换屏后缩放会变：正在拖的标注先落定，旧的平移基准作废，免得下次鼠标移动时跳一下。
    // 清状态的同时要主动放掉鼠标捕获，否则右键平移的 WM_RBUTTONUP 看到 pan 已空，
    // 不会再调 ReleaseCapture，捕获就永远留在窗口上了。
    let had_interaction = {
        let editor = &mut *pointer;
        let had = editor.moving.is_some()
            || editor.pan.is_some()
            || editor.pressed.is_some()
            || editor.drag_from.is_some()
            || !editor.pen_points.is_empty();
        editor.abort_interaction();
        had
    };
    if had_interaction {
        release_capture_self(hwnd);
    }
    let editor = &mut *pointer;

    // 按窗口中心所在的显示器重定缩放
    let mut rect: RECT = std::mem::zeroed();
    if GetWindowRect(hwnd, &mut rect) == 0 {
        return;
    }
    // 用 Windows 给的 suggested rect 取中心：换屏时 GetWindowRect 可能还是旧屏位置，
    // 按旧中心算工作区会把窗口又夹回旧屏，拖不过去
    let anchor = if suggested.is_null() {
        POINT {
            x: (rect.left + rect.right) / 2,
            y: (rect.top + rect.bottom) / 2,
        }
    } else {
        POINT {
            x: (*suggested).left + ((*suggested).right - (*suggested).left) / 2,
            y: (*suggested).top + ((*suggested).bottom - (*suggested).top) / 2,
        }
    };
    use_scale_at(anchor);

    let work = crate::work_area_at(anchor);
    let work_w = (work.right - work.left).max(1);
    let work_h = (work.bottom - work.top).max(1);
    let title = s(30.0);
    let strip = s(54.0);
    let (max_w, max_h) = fit_view_size(work_w, work_h, title, strip);
    let scale = (max_w as f32 / editor.base.width as f32)
        .min(max_h as f32 / editor.base.height as f32)
        .min(1.0);

    // 换屏只更新「适配缩放」，用户当前的放大倍数要保留；标题栏/底栏尺寸也要按新屏重算，
    // 否则 s() 变了但 title_h/bottom_strip 还是旧值，命中区和工具栏位置会错位
    editor.title_h = title;
    editor.bottom_strip = strip;
    editor.base_scale = scale;
    editor.zoom = editor.zoom.clamp(0.2, 6.0);
    editor.scale = scale * editor.zoom;

    // 窗口尺寸要按「保留 zoom 后的实际显示尺寸」算：只看 fit 尺寸的话，放大状态下切屏
    // 窗口会被缩回 fit 大小，图片只剩左上角一块能看
    let image_w = (editor.base.width as f32 * editor.scale).round() as i32;
    let image_h = (editor.base.height as f32 * editor.scale).round() as i32;
    let win_max_w = (work_w - s(24.0)).max(s(320.0));
    let win_max_h = (work_h - s(48.0)).max(s(240.0));
    let mut client_w = preferred_client_width(image_w).min(win_max_w);
    client_w = client_w.max(s(240.0));
    let mut client_h = (title + image_h + strip).max(s(120.0));
    if client_h > win_max_h {
        client_h = win_max_h;
    }

    let (mut x, mut y) = if suggested.is_null() {
        (rect.left, rect.top)
    } else {
        ((*suggested).left, (*suggested).top)
    };
    x = x.clamp(work.left, (work.right - client_w).max(work.left));
    y = y.clamp(work.top, (work.bottom - client_h).max(work.top));
    // 背缓冲尺寸变了会自己重建；这里只管窗口尺寸和坐标
    SetWindowPos(
        hwnd,
        std::ptr::null_mut(),
        x,
        y,
        client_w,
        client_h,
        SWP_NOZORDER | SWP_NOACTIVATE,
    );
    let mut client: RECT = std::mem::zeroed();
    GetClientRect(hwnd, &mut client);
    editor.image_left = (client.right - image_w) / 2;
    editor.image_top = title;
    clamp_image(editor, client);
    InvalidateRect(hwnd, std::ptr::null(), 0);
}

unsafe extern "system" fn editor_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_DPICHANGED => {
            editor_relayout(hwnd, lparam as *const RECT);
            0
        }
        // 置顶着的时候，被别的窗口/任务栏顶下去就再顶回来
        WM_ACTIVATE | WM_WINDOWPOSCHANGED => {
            let editor = editor_state(hwnd);
            if !editor.is_null() && (*editor).topmost {
                SetWindowPos(
                    hwnd,
                    HWND_TOPMOST,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_APP_EDITOR_TOAST => {
            let editor = editor_state(hwnd);
            if !editor.is_null() {
                let expired = (*editor)
                    .toast
                    .as_ref()
                    .map(|(_, at)| at.elapsed() >= std::time::Duration::from_millis(1400))
                    .unwrap_or(true);
                if expired {
                    (*editor).toast = None;
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
            }
            0
        }
        WM_NCHITTEST => {
            // 无边框窗口：顶部窗口栏按住能拖窗口，按钮还是要能点
            let (x, y) = lparam_point(lparam);
            let mut point = POINT { x, y };
            ScreenToClient(hwnd, &mut point);
            let editor = editor_state(hwnd);
            // 拖动区域只到标题栏底(editor.title_h)；之前写死 s(44) 会吃掉图片顶部 14px，
            // 贴顶的标注点不中、拖不动
            if !editor.is_null() && point.y < (*editor).title_h {
                for (rect, _) in &(*editor).buttons {
                    if point.x >= rect.left
                        && point.x <= rect.right
                        && point.y >= rect.top
                        && point.y <= rect.bottom
                    {
                        return HTCLIENT as LRESULT;
                    }
                }
                return HTCAPTION as LRESULT;
            }
            HTCLIENT as LRESULT
        }
        WM_SETCURSOR => {
            // 移动模式下鼠标停在标注上显示四向箭头；平移时显示手型
            if (wparam & 0xFFFF) as u32 == HTCLIENT as u32 {
                let editor = editor_state(hwnd);
                if !editor.is_null() {
                    let editor = &*editor;
                    if editor.pan.is_some() {
                        crate::ui::set_hand_cursor();
                        return 1;
                    }
                    if editor.moving.is_some() {
                        SetCursor(LoadCursorW(std::ptr::null_mut(), IDC_SIZEALL));
                        return 1;
                    }
                    if matches!(editor.tool, Tool::None | Tool::Move) {
                        let mut point = POINT { x: 0, y: 0 };
                        GetCursorPos(&mut point);
                        ScreenToClient(hwnd, &mut point);
                        let mut client: RECT = std::mem::zeroed();
                        GetClientRect(hwnd, &mut client);
                        let view_bottom =
                            (client.bottom - editor.bottom_strip).max(editor.title_h);
                        if point.y >= editor.title_h
                            && point.y < view_bottom
                            && hit_button(editor, point).is_none()
                        {
                            if let Some(at) = client_to_image_checked(
                                (point.x, point.y),
                                editor.image_left,
                                editor.image_top,
                                editor.scale,
                                editor.base.width,
                                editor.base.height,
                            ) {
                                if shape_at(editor, at).is_some() {
                                    SetCursor(LoadCursorW(std::ptr::null_mut(), IDC_SIZEALL));
                                    return 1;
                                }
                            }
                        }
                    }
                }
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_CAPTURECHANGED => {
            // 被别的窗口/系统抢走鼠标捕获（Alt+Tab、弹窗）时不会收到 WM_LBUTTONUP：
            // 这里把未收笔的移动、平移、绘制、按钮按压都收尾，否则鼠标随便动就会继续拖标注、
            // 继续画预览，或者按钮一直亮着。自己 ReleaseCapture 的情况由标记放行，让调用方收尾。
            let editor = editor_state(hwnd);
            if !editor.is_null() {
                let editor = &mut *editor;
                if editor.releasing {
                    return 0;
                }
                editor.abort_interaction();
                InvalidateRect(hwnd, std::ptr::null(), 0);
            }
            0
        }
        WM_CTLCOLOREDIT => {
            // 文字输入框：浅蓝底 + 深色字，图片上是白的也能看出输入框在哪
            let dc = wparam as HDC;
            SetBkColor(dc, 0x00FF_F2_E8);
            SetTextColor(dc, 0x001A_1614);
            let brush = EDIT_BRUSH.with(|cell| {
                let mut handle = cell.get();
                if handle == 0 {
                    handle = CreateSolidBrush(0x00FF_F2_E8) as isize;
                    cell.set(handle);
                }
                handle
            });
            brush as LRESULT
        }
        WM_RBUTTONDOWN | WM_MBUTTONDOWN => {
            // 右键 / 中键按住 = 拖动图片（不管当前选的是什么工具）
            let editor = editor_state(hwnd);
            if editor.is_null() {
                return 0;
            }
            // 文字输入框开着时先提交：右键平移会移动图片，EDIT 子窗可不会跟着走
            commit_text(hwnd);
            let editor = &mut *editor;
            // 左键正在拖标注 / 画图形 / 按工具按钮时，别再用右键插入一次平移：
            // 两个状态并存会让 WM_LBUTTONUP 先走 pan 分支，把 moving/pressed 留在原地。
            if editor.moving.is_some()
                || editor.pan.is_some()
                || editor.pressed.is_some()
                || editor.drag_from.is_some()
                || !editor.pen_points.is_empty()
            {
                return 0;
            }
            let (x, y) = lparam_point(lparam);
            let point = POINT { x, y };
            editor.pan = Some(((point.x, point.y), (editor.image_left, editor.image_top)));
            editor.pan_source = if msg == WM_RBUTTONDOWN {
                PAN_RIGHT
            } else {
                PAN_MIDDLE
            };
            SetCapture(hwnd);
            crate::ui::set_hand_cursor();
            0
        }
        WM_RBUTTONUP => {
            end_pan(hwnd, PAN_RIGHT);
            0
        }
        WM_MBUTTONUP => {
            end_pan(hwnd, PAN_MIDDLE);
            0
        }
        WM_LBUTTONDOWN => {
            let (x, y) = lparam_point(lparam);
            let mut point = POINT { x, y };
            let editor = editor_state(hwnd);
            if editor.is_null() {
                return 0;
            }
            // 右键/中键正在平移时忽略左键，避免 left 收笔时先清 pan 把 moving/pressed 落单
            if (*editor).pan.is_some() {
                return 0;
            }
            // 文字输入框开着时先提交：点工具栏（旋转/撤销等）、拖标题栏、点画布都先收掉输入框，
            // 否则旋转/缩放/重排后 TextEdit.at 还是旧坐标，之后提交会落到错误位置
            commit_text(hwnd);

            // 先看是不是点在按钮上（窗口栏右上角那三个），再考虑拖窗口
            if let Some(action) = hit_button(&*editor, point) {
                // 按下有反馈，松开鼠标才执行
                let editor = &mut *editor;
                editor.pressed = Some(action);
                SetCapture(hwnd);
                InvalidateRect(hwnd, std::ptr::null(), 0);
                return 0;
            }
            if point.y < (*editor).title_h {
                // 顶部窗口栏空白处：直接交给系统拖动
                release_capture_self(hwnd);
                SendMessageW(hwnd, WM_NCLBUTTONDOWN, HTCAPTION as WPARAM, 0);
                return 0;
            }
            // 工具栏带子里的空白（按钮之间、两侧）不是画布，别把点击灌给画布
            let mut client: RECT = std::mem::zeroed();
            GetClientRect(hwnd, &mut client);
            let view_bottom = (client.bottom - (*editor).bottom_strip).max((*editor).title_h);
            if point.y >= view_bottom {
                return 0;
            }

            let editor = &mut *editor;
            let raw = client_to_image_checked(
                (point.x, point.y),
                editor.image_left,
                editor.image_top,
                editor.scale,
                editor.base.width,
                editor.base.height,
            );
            // 边缘外一点点也要能起笔（用户按在图片边上是很常见的），夹到边界里就行
            let ix = (((point.x - editor.image_left) as f32 / editor.scale) as i32)
                .clamp(0, editor.base.width);
            let iy = (((point.y - editor.image_top) as f32 / editor.scale) as i32)
                .clamp(0, editor.base.height);

            if editor_debug() {
                crate::debug_log(&format!(
                "editor 点击: point=({}, {}) 图位置=({}, {}) scale={:.3} -> 图坐标=({}, {}) 画布={}x{}",
                point.x,
                point.y,
                editor.image_left,
                editor.image_top,
                editor.scale,
                ix,
                iy,
                editor.base.width,
                editor.base.height,
            ));
            }
            let _ = &mut point;
            match editor.tool {
                Tool::None | Tool::Move => {
                    let hit = raw.and_then(|at| shape_at(editor, at).map(|index| (index, at)));
                    if let Some((index, origin)) = hit {
                        editor.moving = Some(MoveDrag {
                            index,
                            origin,
                            original: editor.shapes[index].clone(),
                        });
                    } else {
                        // 点在空白处：平移（放大之后用它看别处）
                        editor.pan = Some(((point.x, point.y), (editor.image_left, editor.image_top)));
                        editor.pan_source = PAN_LEFT;
                    }
                    SetCapture(hwnd);
                }
                Tool::Text => {
                    // 文字支持点一下直接输入，也支持拖出输入框宽度；点图片外留白不算
                    let Some(at) = raw else {
                        return 0;
                    };
                    editor.drag_from = Some(at);
                    editor.drag_to = Some(at);
                    SetCapture(hwnd);
                }
                Tool::Ocr => {
                    // 取字支持拖框选区域，也支持点一下识别整张图；点图片外留白不算
                    let Some(at) = raw else {
                        return 0;
                    };
                    editor.drag_from = Some(at);
                    editor.drag_to = Some(at);
                    SetCapture(hwnd);
                }
                Tool::Pen | Tool::Marker => {
                    editor.pen_points = vec![(ix, iy)];
                    SetCapture(hwnd);
                }
                Tool::Numbered | Tool::Eraser => {
                    // 点图片外的留白不算：否则夹到边缘会误删贴边标注、或在边角放序号
                    let Some(at) = raw else {
                        return 0;
                    };
                    editor.drag_from = Some(at);
                    editor.drag_to = Some(at);
                    SetCapture(hwnd);
                }
                _ => {
                    editor.drag_from = Some((ix, iy));
                    editor.drag_to = Some((ix, iy));
                    SetCapture(hwnd);
                }
            }
            InvalidateRect(hwnd, std::ptr::null(), 0);
            0
        }
        WM_MOUSEWHEEL => {
            // 滚轮 = 缩放（向上放大），锚点就是鼠标所在位置
            let delta = ((wparam >> 16) as i16) as i32;
            if delta != 0 {
                let (sx, sy) = lparam_point(lparam);
                let mut client = POINT { x: sx, y: sy };
                ScreenToClient(hwnd, &mut client);
                let factor = if delta > 0 { 1.25 } else { 1.0 / 1.25 };
                editor_zoom(hwnd, factor, (client.x, client.y));
            }
            0
        }
        WM_MOUSEMOVE => {
            let editor = editor_state(hwnd);
            if editor.is_null() {
                return 0;
            }
            let editor = &mut *editor;
            // 工具栏图标没有文字，hover 时要在上方弹小标签：这里维护 hover 状态
            let (cx, cy) = lparam_point(lparam);
            let cursor_point = POINT { x: cx, y: cy };
            let hover = hit_button(editor, cursor_point);
            if editor.hover != hover {
                editor.hover = hover;
                InvalidateRect(hwnd, std::ptr::null(), 0);
            }
            // 让鼠标离开客户区时能收到 WM_MOUSELEAVE，把高亮和标签清掉
            let mut track = TRACKMOUSEEVENT {
                cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE,
                hwndTrack: hwnd,
                dwHoverTime: 0,
            };
            TrackMouseEvent(&mut track);

            let ix = (cursor_point.x - editor.image_left) as f32 / editor.scale;
            let iy = (cursor_point.y - editor.image_top) as f32 / editor.scale;
            let raw_point = (ix as i32, iy as i32);
            let width = editor.base.width;
            let height = editor.base.height;
            let scale = editor.scale;
            // 绘制/文字/OCR 的坐标夹在图片范围内：拖出左/上边界不能产生负坐标，
            // 否则文字输入框会跑到窗口外，OCR 的 crop 也会取错区域。移动标注用原始坐标，
            // 由 clamp_shape_delta 单独把标注夹在图片里。
            let point = (
                raw_point.0.clamp(0, width.max(0)),
                raw_point.1.clamp(0, height.max(0)),
            );

            if let Some(((start_x, start_y), (left, top))) = editor.pan {
                let mut client: RECT = std::mem::zeroed();
                GetClientRect(hwnd, &mut client);
                let dx = cursor_point.x - start_x;
                let dy = cursor_point.y - start_y;
                editor.image_left = left + dx;
                editor.image_top = top + dy;
                clamp_image(editor, client);
                InvalidateRect(hwnd, std::ptr::null(), 0);
                return 0;
            }

            if let Some(moving) = editor.moving.as_ref() {
                let (dx, dy) = clamp_shape_delta(
                    &moving.original,
                    raw_point.0 - moving.origin.0,
                    raw_point.1 - moving.origin.1,
                    width,
                    height,
                    scale,
                );
                let moved = translate_shape(&moving.original, dx, dy);
                if let Some(slot) = editor.shapes.get_mut(moving.index) {
                    *slot = moved;
                }
                InvalidateRect(hwnd, std::ptr::null(), 0);
                return 0;
            }

            if matches!(editor.tool, Tool::Pen | Tool::Marker) {
                if let Some(last) = editor.pen_points.last() {
                    if (last.0 - point.0).abs() + (last.1 - point.1).abs() >= 2 {
                        editor.pen_points.push(point);
                        InvalidateRect(hwnd, std::ptr::null(), 0);
                    }
                }
            } else if editor.drag_from.is_some() {
                editor.drag_to = Some(point);
                InvalidateRect(hwnd, std::ptr::null(), 0);
            }
            0
        }
        // 鼠标移出客户区：把 hover 高亮和小标签收掉
        WM_MOUSELEAVE => {
            let editor = editor_state(hwnd);
            if !editor.is_null() && (*editor).hover.is_some() {
                (*editor).hover = None;
                InvalidateRect(hwnd, std::ptr::null(), 0);
            }

            0
        }
        WM_LBUTTONUP => {
            let editor = editor_state(hwnd);
            if editor.is_null() {
                release_capture_self(hwnd);
                return 0;
            }
            // 右键/中键平移时左键按下已被忽略，这里左键抬起也别结束它的平移
            let pan_source = (*editor).pan_source;
            if (*editor).pan.is_some() && pan_source != PAN_LEFT {
                return 0;
            }
            release_capture_self(hwnd);
            let editor = &mut *editor;

            let had_pan = editor.pan.take().is_some();
            if had_pan {
                editor.pan_source = PAN_NONE;
            }
            let had_move = editor.moving.is_some();
            if had_move {
                editor.finish_move();
            }
            if had_pan || had_move {
                InvalidateRect(hwnd, std::ptr::null(), 0);
                return 0;
            }

            // 按钮：松开时还停在同一个按钮上才算点击
            if let Some(action) = editor.pressed.take() {
                let (x, y) = lparam_point(lparam);
                let point = POINT { x, y };
                let same = hit_button(editor, point) == Some(action);
                InvalidateRect(hwnd, std::ptr::null(), 0);
                if same {
                    editor_command(hwnd, action);
                }
                return 0;
            }

            // 序号 / 橡皮是「点一下」的工具，不走拖拽
            if matches!(editor.tool, Tool::Numbered | Tool::Eraser) {
                if let Some(at) = editor.drag_from {
                    match editor.tool {
                        Tool::Numbered => {
                            let n = editor.next_number;
                            // 先压栈（快照里 next_number 还是 n），再递增：撤销后下一个序号不会跳号
                            editor.push_shape(Shape::Numbered { at, n });
                            editor.next_number += 1;
                        }
                        Tool::Eraser => {
                            if let Some(index) = shape_at(editor, at) {
                                editor.remove_shape(index);
                            }
                        }
                        _ => {}
                    }
                }
                editor.drag_from = None;
                editor.drag_to = None;
                InvalidateRect(hwnd, std::ptr::null(), 0);
                return 0;
            }

            // 文字输入框要等放下 &mut Editor 再建：start_text 会重新取 editor 并改 text，
            // 不能一边拿着可变引用一边让它内部再拿一份
            let mut pending_text: Option<((i32, i32), i32)> = None;
            if matches!(editor.tool, Tool::Pen | Tool::Marker) {
                if editor.pen_points.len() > 1 {
                    let points = std::mem::take(&mut editor.pen_points);
                    let shape = if editor.tool == Tool::Marker {
                        Shape::Marker {
                            points,
                            stroke: editor.stroke,
                        }
                    } else {
                        Shape::Pen {
                            points,
                            stroke: editor.stroke,
                        }
                    };
                    editor.push_shape(shape);
                } else {
                    editor.pen_points.clear();
                }
            } else if let (Some(from), Some(to)) = (editor.drag_from, editor.drag_to) {
                let left = from.0.min(to.0);
                let top = from.1.min(to.1);
                let right = from.0.max(to.0);
                let bottom = from.1.max(to.1);
                let wide_enough = right - left >= 8 && bottom - top >= 8;
                crate::debug_log(&format!(
                    "editor 收笔: from=({}, {}) to=({}, {}) 框={}x{}",
                    from.0, from.1, to.0, to.1, right - left, bottom - top
                ));

                match editor.tool {
                    Tool::Text => {
                        // 点一下也能输入（不要求拖出 8×8 的框）；拖过就沿用框宽。
                        // 文字框高度始终由字号决定，拖拽高度本来就没参与布局。
                        // 点击/几乎没拖时按 300 逻辑像素显示宽给默认输入框：高倍缩放下字体很大，
                        // 若仍只给 160 物理像素，输入框里只能看到一两个大字
                        let scale = editor.scale.max(0.01);
                        let image_w = editor.base.width.max(1);
                        let image_h = editor.base.height.max(1);
                        // 输入框高度（图片坐标，和 text_edit_metrics 的实际物理高度对应）
                        let edit_h =
                            (text_edit_metrics(image_w, image_h, scale, 0).1 as f32 / scale).ceil()
                                as i32;
                        let mut text_left = left;
                        let box_width = if right - left >= 8 {
                            right - left
                        } else {
                            let want = (((s(300.0)) as f32) / scale).ceil() as i32;
                            // 最小输入框在窄图上会被压到图片显示宽度，下面的 min_w 跟着实际走
                            let display_w =
                                (image_w as f32 * scale).round().max(1.0) as i32;
                            let min_w =
                                (((s(160.0).min(display_w)) as f32) / scale).ceil() as i32;
                            if left + want <= image_w {
                                want
                            } else if image_w - left >= min_w {
                                // 右边放不下 300，但还够一个最小输入框：收窄到贴右边，不动起笔点
                                image_w - left
                            } else {
                                // 离右边缘太近：收窄到最小输入框并把它贴到右边，起笔点只左移
                                // 刚好够用的距离；否则 EDIT 子窗被窗口区域裁掉，打长一点光标就看不见了
                                let w = min_w.min(image_w);
                                text_left = (image_w - w).max(0);
                                w
                            }
                        };
                        // 拖动框比最小输入框（s160）还窄、又贴着右边缘时，实际 EDIT 会按 160 宽
                        // 向右溢出；按实际宽度再夹一次起笔点
                        let physical_w = text_edit_metrics(image_w, image_h, scale, box_width).0;
                        let needed_w = (physical_w as f32 / scale).ceil() as i32;
                        if text_left + needed_w > image_w {
                            text_left = (image_w - needed_w).max(0);
                        }
                        // 贴下边缘点文字时同样把起笔点上移，避免输入框落在图片可视区外被裁掉
                        let text_top = top.min((image_h - edit_h).max(0));
                        pending_text = Some(((text_left, text_top), box_width));
                    }
                    Tool::Translate if wide_enough => {
                        let region = editor.base.crop(left, top, right - left, bottom - top);
                        editor.tool = Tool::None;
                        crate::translate::translate_region_async(PANEL, region);
                        // 翻译结果窗接管屏幕：编辑窗直接关掉，别挡在后面
                        DestroyWindow(hwnd);
                        return 0;
                    }
                    Tool::Ocr => {
                        // 拖过框就只识别框里这块；点一下/几乎没拖就识别整张图（README 的承诺）
                        let region = if wide_enough {
                            editor.base.crop(left, top, right - left, bottom - top)
                        } else {
                            editor.base.clone()
                        };
                        editor.tool = Tool::None;
                        let panel = PANEL;
                        crate::ocr::recognize_async(panel, region);
                        // 取字结果窗接管屏幕：编辑窗直接关掉
                        DestroyWindow(hwnd);
                        return 0;
                    }
                    tool => {
                        // 几何类工具统一走纯函数，规则和 geometry::drag_tests 保持一致；
                        // 别在这里再抄一份判定，否则测试通过、真拖拽却走另一套阈值
                        if let Some(shape) = shape_from_drag(tool, from, to, editor.stroke) {
                            editor.push_shape(shape);
                        }
                    }
                }
            }

            editor.drag_from = None;
            editor.drag_to = None;
            if let Some((at, width)) = pending_text {
                start_text(hwnd, at, width);
            }
            InvalidateRect(hwnd, std::ptr::null(), 0);
            0
        }
        WM_KEYDOWN => {
            // 正在输入文字时，字母归输入框
            let typing = {
                let editor = editor_state(hwnd);
                !editor.is_null() && (*editor).text.is_some()
            };
            if !typing {
                // 鼠标正按着某个工具栏/标题栏按钮时按了键盘（切工具、Ctrl+Z、Ctrl+S、Enter…）：
                // 这次按压作废，松手不能再去执行旧按钮（例如按着「复制」按 V 松手会关窗）
                let pressed = editor_state(hwnd);
                if !pressed.is_null() && (*pressed).pressed.take().is_some() {
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
            }
            if !typing {
                let ctrl = GetKeyState(0x11) < 0;
                let alt = GetKeyState(0x12) < 0;
                if !ctrl && !alt {
                    let shift = GetKeyState(0x10) < 0;
                    if let Some(tool) = tool_for_letter(wparam as u32, shift) {
                        select_tool_by_key(hwnd, tool);
                        return 0;
                    }
                }
            }
            match wparam as u32 {
                // 编辑窗内快捷键：Ctrl+R 旋转、Ctrl+Shift+T 选翻译。
                // （OCR 的 Ctrl+Shift+O 是主窗口全局热键，会被系统先截走，这里不再重复处理）
                0x52 if GetKeyState(0x11) < 0 => {
                    editor_command(hwnd, Action::Rotate);
                }
                0x54
                    if GetKeyState(0x11) < 0
                        && GetKeyState(0x10) < 0
                        && translate_enabled() =>
                {
                    select_tool_by_key(hwnd, Tool::Translate);
                }
                // + / = 放大，- 缩小，0 回到适配大小（锚点取图片可视区中心）
                0xBB | 0x6B | 0x6A => {
                    let mut client: RECT = std::mem::zeroed();
                    GetClientRect(hwnd, &mut client);
                    editor_zoom(hwnd, 1.25, editor_zoom_anchor(hwnd, client));
                }
                0xBD | 0x6D => {
                    let mut client: RECT = std::mem::zeroed();
                    GetClientRect(hwnd, &mut client);
                    editor_zoom(hwnd, 1.0 / 1.25, editor_zoom_anchor(hwnd, client));
                }
                0x30 if GetKeyState(0x11) < 0 => {
                    // Ctrl+0：回到 1 倍
                    let state = editor_state(hwnd);
                    if !state.is_null() {
                        let editor = &mut *state;
                        let factor = 1.0 / editor.zoom;
                        editor_zoom(hwnd, factor, (0, 0));
                    }
                }
                0x1B => {
                    // Esc：取消文字输入 → 退出取字框选 → 否则关闭窗口
                    let editor = editor_state(hwnd);
                    if !editor.is_null() && (*editor).text.is_some() {
                        cancel_text(hwnd);
                    } else if !editor.is_null() && (*editor).tool == Tool::Ocr {
                        (*editor).tool = Tool::None;
                        InvalidateRect(hwnd, std::ptr::null(), 0);
                    } else {
                        DestroyWindow(hwnd);
                    }
                }
                0x0D => {
                    copy_and_report(hwnd);
                }
                0x59 if GetKeyState(0x11) < 0 => {
                    // Ctrl+Y：重做
                    editor_command(hwnd, Action::Redo);
                }
                0x5A if GetKeyState(0x11) < 0 => {
                    // Ctrl+Z：撤销（走命令，重做栈才对得上）
                    editor_command(hwnd, Action::Undo);
                }
                0x43 if GetKeyState(0x11) < 0 => {
                    copy_and_report(hwnd);
                }
                0x53 if GetKeyState(0x11) < 0 => {
                    commit_text(hwnd);
                    let editor = &*editor_state(hwnd);
                    let bitmap = composite(editor);
                    match save_bitmap(&bitmap, hwnd) {
                        SaveOutcome::Saved(path) => {
                            SetWindowTextW(hwnd, wide("截图编辑 · 已保存").as_ptr());
                            if crate::dialog::saved_prompt(hwnd, "截图已保存", &path) {
                                crate::ui::open_path(&path);
                            }
                        }
                        SaveOutcome::Cancelled => {}
                        SaveOutcome::Failed => {
                            MessageBoxW(
                                hwnd,
                                wide("保存失败：磁盘空间不足、没有写入权限，或路径无效。")
                                    .as_ptr(),
                                wide("保存截图").as_ptr(),
                                MB_OK | MB_ICONWARNING,
                            );
                        }
                    }
                }
                _ => {}
            }
            0
        }
        WM_ERASEBKGND => 1,
        // 系统切明暗主题：工具栏/胶囊要跟着换色
        WM_SETTINGCHANGE => {
            InvalidateRect(hwnd, std::ptr::null(), 0);
            0
        }
        WM_PAINT => {
            editor_paint(hwnd);
            0
        }
        WM_DESTROY => {
            let editor = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Editor;
            if !editor.is_null() {
                let editor = Box::from_raw(editor);
                if let Some((dc, dib)) = editor.source {
                    DeleteObject(dib as *mut _);
                    DeleteDC(dc);
                }
                if let Some((dc, dib, _, _)) = editor.back {
                    DeleteObject(dib as *mut _);
                    DeleteDC(dc);
                }
                drop(editor);
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            }
            finish_capture();
            // 截图流程到此为止：DIB / 编辑缓冲都释放了，把工作集还给系统。
            // 这里天然是「冷路径」（窗口已经销毁），不会碰到绘制循环。
            crate::trim_working_set();
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// 打开编辑窗（截图选好区域后调用）。
pub unsafe fn open_editor(panel: HWND, bitmap: Bitmap, rect: (i32, i32, i32, i32)) {
    PANEL = panel;
    // 遮罩确认后先 DestroyWindow 再 deliver，finish_capture 已经把 ACTIVE 清掉并把面板恢复；
    // 编辑窗同样是一次截图会话：这里重新占位并藏起面板，否则编辑期间面板会自动弹出、
    // 截图热键也能再叠一层遮罩。重复截图路径已占位时保持原来的 RESTORE_PANEL 不变。
    if !ACTIVE.swap(true, Ordering::SeqCst) {
        RESTORE_PANEL = IsWindowVisible(panel) != 0;
        if RESTORE_PANEL {
            ShowWindow(panel, SW_HIDE);
        }
    }

    let instance = GetModuleHandleW(std::ptr::null());
    let class = wide(EDITOR_CLASS);
    let wc = WNDCLASSW {
        style: CS_DROPSHADOW,
        lpfnWndProc: Some(editor_proc),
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

    // 显示尺寸：不超过「截图所在那块屏」工作区的 85%
    // 用截图区域中心而不是当前鼠标位置选屏：Shift+F1 重复上次区域时鼠标可能已经移到
    // 另一块不同 DPI 的屏，按光标算会把窗口缩放/夹到错误显示器、还沿用错屏的字号
    let anchor = POINT {
        x: rect.0 + rect.2 / 2,
        y: rect.1 + rect.3 / 2,
    };
    use_scale_at(anchor);
    let work = crate::work_area_at(anchor);
    // 顶部标题栏 + 底部工具栏带子都要占高度，算缩放时先扣掉，否则窗口比屏幕高、底部会被裁掉
    let title = s(30.0);
    let strip = s(54.0);
    let chrome = title + strip;
    let work_w = work.right - work.left;
    let work_h = work.bottom - work.top;
    let (max_w, max_h) = fit_view_size(work_w, work_h, title, strip);

    let mut scale = (max_w as f32 / bitmap.width as f32)
        .min(max_h as f32 / bitmap.height as f32)
        .min(1.0);

    // 原位摆放装不下（比如整窗最大化，底下没地方放工具栏）就缩一点，
    // 保证「标题栏 + 整张图 + 底栏」都在屏幕里 —— 宁可稍微缩小，也不能把图裁掉
    let fits_in_place = |scale: f32| {
        let height = (bitmap.height as f32 * scale).round() as i32 + chrome;
        rect.1 >= work.top && rect.1 + height <= work.bottom
    };
    if !fits_in_place(scale) {
        let fit_h = ((work_h - chrome) as f32 / bitmap.height as f32).min(1.0);
        let fit_w = ((work_w - s(24.0)) as f32 / bitmap.width as f32).min(1.0);
        scale = scale.min(fit_h).min(fit_w);
    }

    let image_w = (bitmap.width as f32 * scale).round() as i32;
    let image_h = (bitmap.height as f32 * scale).round() as i32;

    let client_w = preferred_client_width(image_w);
    let client_h = (title + image_h + strip).max(s(120.0));

    let image_left = (client_w - image_w) / 2;
    let mut image_top = title;
    let mut window_x = rect.0 - image_left;
    let mut window_y = rect.1;
    if !fits_in_place(scale) {
        // 原位放不下：整窗居中，图片完整显示（不裁切）。image_top 仍要留出标题栏，
        // 否则标题栏会盖住图片顶部 30px、底部反而空出一条
        window_y = work.top + ((work_h - client_h) / 2).max(0);
        image_top = title;
    } else if window_y < work.top {
        window_y = work.top;
    }
    if window_y + client_h > work.bottom {
        window_y = (work.bottom - client_h).max(work.top);
    }
    // 整窗必须装得下：否则底部（图片下半截）会被屏幕切掉
    if client_h <= work.bottom - work.top && window_y + client_h > work.bottom {
        window_y = (work.bottom - client_h).max(work.top);
    }
    if window_x + client_w > work.right {
        window_x = (work.right - client_w).max(work.left);
    }
    if window_x < work.left {
        window_x = work.left;
    }

    let state = Box::into_raw(Box::new(Editor {
        base: bitmap,
        screen: rect,
        base_scale: scale,
        title_h: title,
        bottom_strip: strip,
        scale,
        image_left,
        image_top,
        stroke: 1,
        topmost: crate::editor_topmost(panel),
        ..Editor::default()
    }));

    let hwnd = CreateWindowExW(
        0,
        class.as_ptr(),
        wide("截图编辑").as_ptr(),
        WS_POPUP | WS_VISIBLE,
        window_x,
        window_y,
        client_w,
        client_h,
        std::ptr::null_mut(),
        std::ptr::null_mut(),
        instance,
        std::ptr::null(),
    );

    if hwnd.is_null() {
        drop(Box::from_raw(state));
        finish_capture();
        return;
    }

    SetWindowLongPtrW(hwnd, GWLP_USERDATA, state as isize);
    // 编辑窗不加 DWM 圆角：圆角会把图片的四个角切掉，描边看起来就只剩四条边中间一段
    crate::ui::square_corners(hwnd);
    ShowWindow(hwnd, SW_SHOW);
    SetForegroundWindow(hwnd);
    SetFocus(hwnd);
    UpdateWindow(hwnd);

    // 上次选了置顶就沿用
    let editor = editor_state(hwnd);
    if !editor.is_null() && (*editor).topmost {
        let style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 | WS_EX_TOPMOST;
        SetWindowLongPtrW(hwnd, GWL_EXSTYLE, style as isize);
        SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
    }
}

#[cfg(test)]
mod editor_history_tests {
    use super::*;

    fn rect(a: (i32, i32), b: (i32, i32)) -> Shape {
        Shape::Rect { a, b, stroke: 1 }
    }

    #[test]
    fn push_remove_and_move_are_one_undo_step_each() {
        let mut editor = Editor::default();
        editor.push_shape(rect((10, 10), (40, 40)));
        editor.push_shape(rect((50, 50), (80, 80)));
        assert_eq!(editor.shapes.len(), 2);

        let drag = MoveDrag {
            index: 0,
            origin: (10, 10),
            original: editor.shapes[0].clone(),
        };
        editor.shapes[0] = translate_shape(&editor.shapes[0], 20, 15);
        editor.commit_move(drag);
        assert_eq!(shape_bounds(&editor.shapes[0]), (30, 25, 60, 55));
        assert_eq!(editor.history.len(), 3, "两次绘制 + 一次移动");

        editor.remove_shape(1);
        assert_eq!(editor.shapes.len(), 1);
        assert_eq!(editor.history.len(), 4);
    }

    #[test]
    fn click_without_moving_does_not_add_history() {
        let mut editor = Editor::default();
        editor.push_shape(rect((10, 10), (40, 40)));
        let drag = MoveDrag {
            index: 0,
            origin: (10, 10),
            original: editor.shapes[0].clone(),
        };
        editor.commit_move(drag);
        assert_eq!(editor.history.len(), 1, "没位移不该多一条撤销");
    }

    #[test]
    fn undo_and_redo_restore_moves_and_removals() {
        let mut editor = Editor::default();
        editor.push_shape(rect((10, 10), (40, 40)));
        let drag = MoveDrag {
            index: 0,
            origin: (10, 10),
            original: editor.shapes[0].clone(),
        };
        editor.shapes[0] = translate_shape(&editor.shapes[0], 20, 15);
        editor.commit_move(drag);
        assert_eq!(shape_bounds(&editor.shapes[0]), (30, 25, 60, 55));

        assert!(editor.undo());
        assert_eq!(shape_bounds(&editor.shapes[0]), (10, 10, 40, 40), "撤销应回到移动前");
        assert!(editor.redo());
        assert_eq!(shape_bounds(&editor.shapes[0]), (30, 25, 60, 55));
        assert!(editor.undo());
        assert_eq!(shape_bounds(&editor.shapes[0]), (10, 10, 40, 40));
        // 再撤销一步会把新增的标注也去掉
        assert!(editor.undo());
        assert!(editor.shapes.is_empty());
    }

    #[test]
    fn undo_restores_number_sequence() {
        let mut editor = Editor::default();
        let n = editor.next_number;
        editor.push_shape(Shape::Numbered { at: (5, 5), n });
        editor.next_number += 1;
        assert_eq!(editor.next_number, 2, "递增应在压栈之后");

        assert!(editor.undo());
        assert_eq!(editor.next_number, 1, "撤销序号标注后下一个序号还是 1");
        assert!(editor.redo());
        assert_eq!(editor.shapes.len(), 1);
        assert_eq!(editor.next_number, 2);
    }

    #[test]
    fn undo_while_moving_reverts_the_drag() {
        let mut editor = Editor::default();
        editor.push_shape(rect((10, 10), (40, 40)));
        editor.moving = Some(MoveDrag {
            index: 0,
            origin: (10, 10),
            original: editor.shapes[0].clone(),
        });
        editor.shapes[0] = translate_shape(&editor.shapes[0], 25, 25);
        assert!(editor.undo(), "拖到一半按撤销也要能落定并回退");
        assert_eq!(shape_bounds(&editor.shapes[0]), (10, 10, 40, 40));
        assert!(editor.moving.is_none());
    }

    #[test]
    fn stale_move_index_is_ignored() {
        let mut editor = Editor::default();
        editor.push_shape(rect((10, 10), (40, 40)));
        editor.commit_move(MoveDrag {
            index: 99,
            origin: (0, 0),
            original: rect((10, 10), (40, 40)),
        });
        assert_eq!(editor.history.len(), 1, "失效索引不能凭空多一条历史");
    }

    #[test]
    fn rotate_keeps_history_usable_with_rotated_coords() {
        let mut editor = Editor::default();
        editor.push_shape(rect((10, 10), (30, 20)));
        editor.push_shape(rect((50, 50), (70, 60)));
        editor.rotate_shapes(100, 100);
        // 旋转后当前标注坐标已转：第一块 (10,10)-(30,20) → (80,10)-(90,30)
        // （闭合矩形按排他边界映射，不能像像素点那样左偏 1px）
        assert_eq!(shape_bounds(&editor.shapes[0]), (80, 10, 90, 30));
        assert!(editor.undo(), "旋转后仍能撤销上一笔");
        assert_eq!(editor.shapes.len(), 1);
        assert_eq!(
            shape_bounds(&editor.shapes[0]),
            (80, 10, 90, 30),
            "恢复出来的历史快照也要是旋转后的坐标"
        );
        // 撤销前那次旋转也把 future 里的快照转了：重做回来的是旋转后的坐标
        assert!(editor.redo());
        assert_eq!(editor.shapes.len(), 2);
        assert_eq!(shape_bounds(&editor.shapes[1]), (40, 50, 50, 70));
    }

    #[test]
    fn capture_loss_finishes_move_and_clears_pending_input() {
        let mut editor = Editor::default();
        editor.push_shape(rect((10, 10), (40, 40)));
        editor.moving = Some(MoveDrag {
            index: 0,
            origin: (10, 10),
            original: editor.shapes[0].clone(),
        });
        editor.shapes[0] = translate_shape(&editor.shapes[0], 12, 8);
        editor.pan = Some(((1, 2), (0, 0)));
        editor.pan_source = PAN_RIGHT;
        editor.drag_from = Some((5, 5));
        editor.drag_to = Some((6, 6));
        editor.pen_points = vec![(1, 1), (2, 2)];
        editor.pressed = Some(Action::Undo);

        editor.abort_interaction();

        // 已经拖出去的位置要保住，并留下一条撤销
        assert_eq!(shape_bounds(&editor.shapes[0]), (22, 18, 52, 48));
        assert_eq!(editor.history.len(), 2);
        assert!(editor.moving.is_none());
        assert!(editor.pan.is_none() && editor.pan_source == PAN_NONE);
        assert!(editor.drag_from.is_none() && editor.drag_to.is_none());
        assert!(editor.pen_points.is_empty());
        assert!(editor.pressed.is_none());
    }

    #[test]
    fn undo_redo_restores_removed_shape() {
        let mut editor = Editor::default();
        editor.push_shape(rect((10, 10), (30, 20)));
        editor.push_shape(rect((40, 40), (60, 50)));
        editor.remove_shape(0);
        assert_eq!(editor.shapes.len(), 1);
        assert_eq!(shape_bounds(&editor.shapes[0]), (40, 40, 60, 50));
        assert!(editor.undo(), "删除后撤销要能把标注找回来");
        assert_eq!(editor.shapes.len(), 2);
        assert_eq!(shape_bounds(&editor.shapes[0]), (10, 10, 30, 20));
        assert!(editor.redo());
        assert_eq!(editor.shapes.len(), 1);
        assert_eq!(shape_bounds(&editor.shapes[0]), (40, 40, 60, 50));
    }
}

#[cfg(test)]
mod square_tool_tests {
    use super::*;

    #[test]
    fn squared_uses_long_side() {
        assert_eq!(squared((10, 10), (110, 60)), (110, 110));
        assert_eq!(squared((10, 10), (60, 110)), (110, 110));
    }

    #[test]
    fn squared_follows_direction() {
        assert_eq!(squared((110, 110), (10, 60)), (10, 10));
        assert_eq!(squared((110, 110), (60, 10)), (10, 10));
    }

    #[test]
    fn squared_of_equal_side_is_unchanged() {
        assert_eq!(squared((0, 0), (50, 50)), (50, 50));
    }
}

#[cfg(test)]
mod beautify_tests {
    use super::*;

    fn solid(width: i32, height: i32) -> Bitmap {
        let mut bitmap = Bitmap {
            width,
            height,
            pixels: vec![0u8; (width * height * 4) as usize],
        };
        for pixel in bitmap.pixels.chunks_exact_mut(4) {
            pixel[0] = 30; // B
            pixel[1] = 60; // G
            pixel[2] = 200; // R
            pixel[3] = 255;
        }
        bitmap
    }

    #[test]
    fn beautify_adds_padding_and_keeps_the_picture() {
        let source = solid(200, 100);
        let out = beautify_bitmap(&source);
        assert!(out.width > source.width && out.height > source.height, "应该四周留白");
        // 左右/上下留白一样宽
        assert_eq!(out.width - source.width, out.height - source.height);
        // 正中那一点还是原图颜色
        let center = ((out.height / 2) * out.width + out.width / 2) as usize * 4;
        assert_eq!(&out.pixels[center..center + 3], &[30, 60, 200]);
        // 四个角是背景（不是原图颜色）
        for (x, y) in [(0, 0), (out.width - 1, 0), (0, out.height - 1), (out.width - 1, out.height - 1)] {
            let offset = ((y * out.width + x) * 4) as usize;
            assert_ne!(&out.pixels[offset..offset + 3], &[30, 60, 200], "角落应被切掉");
        }
    }

    #[test]
    fn beautify_keeps_alpha_opaque() {
        let out = beautify_bitmap(&solid(64, 64));
        assert!(out.pixels.chunks_exact(4).all(|pixel| pixel[3] == 255));
    }

    #[test]
    fn beautify_small_image_clamps_radius_symmetrically() {
        // 20x20 的图旧实现 radius=14>短边一半，左右圆角判定区间重叠，切角不对称
        let out = beautify_bitmap(&solid(20, 20));
        let pad = 28;
        let pixel = |x: i32, y: i32| -> [u8; 3] {
            let offset = (((y + pad) * out.width + (x + pad)) as usize) * 4;
            [out.pixels[offset], out.pixels[offset + 1], out.pixels[offset + 2]]
        };
        let source = [30u8, 60, 200];
        assert_eq!(pixel(10, 10), source, "中心像素必须保留");
        assert_eq!(pixel(2, 5), source, "左侧圆角内应保留原图");
        assert_eq!(pixel(17, 5), source, "右侧对称位置也应保留原图");
        assert_ne!(pixel(0, 0), source, "角落应被背景色切掉");
    }

    #[test]
    fn beautify_two_pixel_image_keeps_all_pixels() {
        // 2×2 的有效截图在旧逻辑下 radius=1，四个像素全算角落被切光，导出只剩留白
        let out = beautify_bitmap(&solid(2, 2));
        let pad = 28;
        for (x, y) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
            let offset = (((y + pad) * out.width + (x + pad)) as usize) * 4;
            assert_eq!(
                &out.pixels[offset..offset + 3],
                &[30, 60, 200],
                "2×2 原图的 ({x},{y}) 不能因圆角被切掉"
            );
        }
    }
}

#[cfg(test)]
mod editor_geometry_tests {
    use super::*;

    fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
        RECT {
            left,
            top,
            right,
            bottom,
        }
    }

    #[test]
    fn window_rects_clamps_everything_into_client() {
        let client = rect(0, 0, 300, 200);
        // 图片比客户区大、还滚到负坐标：三块都要被夹进来，且不能 panic
        let [image, title, bar] = window_rects(
            -50,
            -20,
            500,
            400,
            rect(10, 0, 290, 30),
            rect(0, 160, 300, 200),
            client,
        );
        for r in [image, title, bar] {
            assert!(r.left >= 0 && r.top >= 0, "左上不能出界: {:?}", (r.left, r.top));
            assert!(r.right <= client.right && r.bottom <= client.bottom, "右下不能出界: {:?}", (r.right, r.bottom));
        }
    }

    #[test]
    fn window_rects_keeps_image_when_it_fits() {
        let client = rect(0, 0, 300, 200);
        let [image, _, _] = window_rects(
            20,
            30,
            100,
            80,
            rect(20, 0, 120, 30),
            rect(0, 170, 300, 200),
            client,
        );
        assert_eq!((image.left, image.top, image.right, image.bottom), (20, 30, 120, 110));
    }

    #[test]
    fn toolbar_width_follows_item_count() {
        let all = toolbar_width_for(true, true);
        let none = toolbar_width_for(false, false);
        let expected_all = TOOLBAR_ITEMS.len() as i32 * s(30.0);
        assert!(all > expected_all, "全显示时宽度至少装得下所有按钮");
        assert!(none < all, "隐藏 OCR/翻译后不能还按完整工具栏占宽度");
        let hidden = TOOLBAR_ITEMS.len() as i32 - 2;
        assert!(none >= hidden * s(30.0), "隐藏后仍要装得下剩下的按钮");
        // 分隔线数量变了宽度也要变（防止再出现「写死 26 个」的旧问题）
        let groups = TOOLBAR_ITEMS.iter().filter(|(_, sep)| *sep).count() as i32;
        assert!(groups > 0, "工具栏应该至少有一处分组");
    }

    #[test]
    fn visible_height_excludes_title_and_toolbar() {
        let mut editor = Editor::default();
        editor.title_h = 30;
        editor.bottom_strip = 54;
        let client = rect(0, 0, 400, 300);
        assert_eq!(editor_visible_height(&editor, client), 216);
        // 窗口特别矮时不能算出负数
        assert_eq!(editor_visible_height(&editor, rect(0, 0, 400, 40)), 0);
    }

    #[test]
    fn fit_scale_keeps_rotated_image_inside_visible_area() {
        // 1920x1080 转成 1080x1920 后，可视区只有 1357x818：高度必须塞得下
        let scale = fit_scale(1080, 1920, 1357, 818);
        assert!((1920.0 * scale - 818.0).abs() < 0.5, "旋转后高度要贴合可视区");
        assert!(1080.0 * scale <= 1357.0);
        // 小图可以放大，但有上限；非法尺寸不 panic
        assert_eq!(fit_scale(100, 100, 1000, 1000), 4.0);
        assert_eq!(fit_scale(0, 100, 100, 100), 1.0);
        // 超长滚动截图旋转后（40000x2400）适配比例本来会小于 0.05，不能被下限抬到超宽
        let long = fit_scale(40000, 2400, 1632, 748);
        assert!(long < 0.05, "长图适配比例应小于 0.05，实得 {long}");
        assert!(40000.0 * long <= 1632.5, "旋转后不能超出工作区宽度");
    }

    #[test]
    fn fit_view_size_rounds_consistently_for_odd_work_areas() {
        // 1921×1041 这种奇数工作区：85%/80% 都四舍五入，首开/换屏/旋转三处结果必须一致
        assert_eq!(fit_view_size(1921, 1041, 30, 54), (1633, 749));
        // 极端小工作区不能给出 0 或负的可视尺寸
        assert_eq!(fit_view_size(0, 0, 30, 54), (1, 1));
    }

    #[test]
    fn rotate_refit_resets_zoom_basis_and_fits_work_area() {
        let mut editor = Editor::default();
        // 横向 1920x1080 转成竖向 1080x1920
        editor.base = Bitmap {
            width: 1080,
            height: 1920,
            pixels: Vec::new(),
        };
        editor.title_h = 30;
        editor.bottom_strip = 54;
        editor.base_scale = 0.9;
        editor.zoom = 3.0;
        editor.scale = 2.7;
        let client = rect(0, 0, 1357, 902);
        refit_after_rotate(&mut editor, client, 1920, 1040);
        assert_eq!(editor.zoom, 1.0, "旋转后缩放倍率回到适配");
        assert!((editor.base_scale - editor.scale).abs() < 1e-6, "缩放基准要同步");
        // 工作区 1920x1040：可视高 = 0.8*1040 - 30 - 54 = 748
        assert!(
            1920.0 * editor.scale <= 748.5,
            "旋转后整张图高必须塞进工作区可视区，实得 {}",
            1920.0 * editor.scale
        );
        assert!(editor.image_top >= editor.title_h);

        // 小图 800x400 转成 400x800：旧逻辑按旧窗口高 400 会缩到 0.5，现在应按工作区保持接近 1:1
        let mut small = Editor::default();
        small.base = Bitmap {
            width: 400,
            height: 800,
            pixels: Vec::new(),
        };
        small.title_h = 30;
        small.bottom_strip = 54;
        refit_after_rotate(&mut small, rect(0, 0, 849, 484), 1920, 1040);
        assert!(
            small.scale > 0.9,
            "小图旋转后不该被旧窗口高度缩成一半，实得 {}",
            small.scale
        );
        assert!(800.0 * small.scale <= 748.5);
    }

    #[test]
    fn lparam_point_sign_extends_negative_coordinates() {
        let pack = |x: i16, y: i16| -> LPARAM {
            (((y as u16 as usize) << 16) | (x as u16 as usize)) as isize
        };
        assert_eq!(lparam_point(pack(10, 20)), (10, 20));
        assert_eq!(lparam_point(pack(-10, -20)), (-10, -20));
        assert_eq!(lparam_point(pack(-1, 32767)), (-1, 32767));
        assert_eq!(lparam_point(pack(0, -32768)), (0, -32768));
    }

    #[test]
    fn snap_angle_pulls_nearby_angles_straight() {
        // 几乎水平 → 吸成水平
        let to = snap_angle((0, 0), (100, 2));
        assert_eq!(to.1, 0, "2 度以内应该吸到水平");
        // 45 度附近 → 吸成真正的 45 度（两个分量相等）
        let to = snap_angle((0, 0), (100, 97));
        assert_eq!(to.0, to.1, "45 度吸附后两轴应该一样长");
        // 明显不是标准角 → 原样返回
        let to = snap_angle((0, 0), (100, 30));
        assert_eq!(to, (100, 30));
    }

    #[test]
    fn shape_bounds_covers_every_kind() {
        let cases = [
            Shape::Arrow { a: (10, 10), b: (20, 5), stroke: 0 },
            Shape::Rect { a: (30, 40), b: (10, 20), stroke: 0 },
            Shape::Line { a: (5, 5), b: (50, 60), stroke: 0 },
            Shape::Spotlight { a: (0, 0), b: (30, 30) },
            Shape::Mosaic { a: (12, 12), b: (8, 8), stroke: 0 },
        ];
        for shape in cases {
            let (left, top, right, bottom) = shape_bounds(&shape);
            assert!(left <= right && top <= bottom, "包围盒要正向: {:?}", (left, top, right, bottom));
        }
        let pen = Shape::Pen {
            points: vec![(10, 10), (30, 40), (20, 60)],
            stroke: 0,
        };
        assert_eq!(shape_bounds(&pen), (10, 10, 30, 60));
    }
}

#[cfg(test)]
mod pack_tests {
    use super::*;

    /// 内嵌素材包必须能解析成 27 格：换 icons.png 时尺寸/格式不对，这里先炸
    #[test]
    fn embedded_pack_parses() {
        let pack = parse_pack(PACK_EMBEDDED).expect("icons.png 应该能解析成 27 格");
        assert_eq!(pack.cells.len(), PACK_COUNT);
        // 每格 96×96×4 字节，而且得有透明像素（不是一整块实心方块）
        for cell in &pack.cells {
            assert_eq!(cell.len(), (PACK_CELL * PACK_CELL * 4) as usize);
            assert!(cell.chunks(4).any(|pixel| pixel[3] == 0), "图标格子得透明底");
        }
    }
}
