//! NetSpeed 看图 —— 独立的轻量图片查看器（单文件，目标 < 2 MB）。
//!
//! 为什么单独一个 exe：看图是「双击就要开」的事，不该让主程序常驻去背解码器；
//! 反过来主程序里那些拍摄/OCR 逻辑也不该被塞进来。两个 exe 各自独立，删掉一个另一个照用。
//!
//! 操作：
//! - 滚轮缩放（以鼠标位置为中心）、左键拖动平移
//! - `空格` 适应窗口、`1` 原始大小、`+` / `-` 缩放
//! - `←` / `→`（或 PgUp / PgDn）看同目录上一张 / 下一张
//! - `Esc` 或 `Q` 关闭
//!
//! 命令行：`netspeed-view.exe 图片路径`
//! （同目录的其它图片会一起排进浏览列表，左右键就能翻）

#![windows_subsystem = "windows"]

use std::path::{Path, PathBuf};

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, CreateCompatibleDC, CreateDIBSection, CreateFontW, CreateSolidBrush, DeleteDC,
    DeleteObject, EndPaint, FillRect, GetDC, InvalidateRect, ReleaseDC, ScreenToClient, SelectObject,
    SetBkMode, SetBrushOrgEx, SetStretchBltMode, SetTextColor, StretchBlt, TextOutW, UpdateWindow,
    BITMAPINFO, BITMAPINFOHEADER, BI_RGB, CLEARTYPE_QUALITY, DEFAULT_CHARSET, DIB_RGB_COLORS,
    HALFTONE, HBITMAP, HDC, HGDIOBJ, PAINTSTRUCT, SRCCOPY,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect, GetMessageW,
    GetWindowLongPtrW, LoadCursorW, PostQuitMessage, RegisterClassW, SetWindowLongPtrW,
    SetWindowTextW, ShowWindow, TranslateMessage, CS_HREDRAW, CS_VREDRAW, CW_USEDEFAULT, IDC_ARROW,
    MSG, SW_SHOWNORMAL, WM_CLOSE, WM_DESTROY, WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_PAINT, WM_SIZE, WNDCLASSW, WS_EX_APPWINDOW, WS_OVERLAPPEDWINDOW,
    WS_VISIBLE,
};

const APP_TITLE: &str = "NetSpeed 看图";
const BACKGROUND: u32 = 0x0020_2024;
const TEXT: u32 = 0x00E8_E8EA;
const TEXT_DIM: u32 = 0x0090_9298;

/// 支持的后缀（和 image 的 features 对齐）
const EXTENSIONS: [&str; 5] = ["png", "jpg", "jpeg", "jfif", "bmp"];

const GWLP_USERDATA: i32 = -21;

struct Viewer {
    hwnd: HWND,
    path: PathBuf,
    /// 同目录里的图片，按文件名排序
    siblings: Vec<PathBuf>,
    index: usize,
    /// 原图（BGRA，自顶向下）
    image: Option<Picture>,
    /// 画图用的 DIB（换图时才重建）
    canvas: Option<(HDC, HBITMAP)>,
    /// 0.0 = 适应窗口，其余是实际倍率
    zoom: f32,
    offset: (f32, f32),
    dragging: bool,
    drag_from: POINT,
    offset_from: (f32, f32),
    status: String,
}

struct Picture {
    width: i32,
    height: i32,
    pixels: Vec<u8>,
}

fn main() {
    unsafe {
        // 2 = 每显示器 DPI 感知：放大镜/缩图都按物理像素算，150% 下也不会糊
        windows_sys::Win32::UI::HiDpi::SetProcessDpiAwareness(2);
    }
    let first = std::env::args_os()
        .skip(1)
        .map(PathBuf::from)
        .find(|path| path.is_file());

    match first {
        Some(path) => {
            let siblings = siblings_of(&path);
            let index = siblings.iter().position(|item| item == &path).unwrap_or(0);
            run(path, siblings, index);
        }
        None => run(PathBuf::new(), Vec::new(), 0),
    }
}

fn siblings_of(path: &Path) -> Vec<PathBuf> {
    let Some(folder) = path.parent() else {
        return vec![path.to_path_buf()];
    };
    let Ok(entries) = std::fs::read_dir(folder) else {
        return vec![path.to_path_buf()];
    };
    let mut files: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|candidate| is_image(candidate))
        .collect();
    files.sort_by_key(|candidate| {
        candidate
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_lowercase()
    });
    if files.is_empty() {
        files.push(path.to_path_buf());
    }
    files
}

fn is_image(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| {
            let extension = extension.to_lowercase();
            EXTENSIONS.contains(&extension.as_str())
        })
        .unwrap_or(false)
}

impl Viewer {
    fn load_current(&mut self) {
        let Some(path) = self.siblings.get(self.index).cloned() else {
            self.status = "没有可显示的文件".to_string();
            return;
        };
        self.path = path;
        match decode(&self.path) {
            Ok(picture) => {
                self.status = String::new();
                self.image = Some(picture);
                self.zoom = 0.0;
                self.offset = (0.0, 0.0);
                self.build_canvas();
                self.update_title();
            }
            Err(error) => {
                self.image = None;
                self.status = format!("打不开这张图：{error}");
                self.update_title();
            }
        }
        unsafe {
            InvalidateRect(self.hwnd, std::ptr::null(), 0);
        }
    }

    fn update_title(&self) {
        let name = self
            .path
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_else(|| APP_TITLE.to_string());
        let title = if let Some(picture) = self.image.as_ref() {
            format!(
                "{name}  ({}×{})  ·  {} / {}  ·  {APP_TITLE}",
                picture.width,
                picture.height,
                self.index + 1,
                self.siblings.len()
            )
        } else {
            format!("{name}  ·  {APP_TITLE}")
        };
        unsafe {
            SetWindowTextW(self.hwnd, wide(&title).as_ptr());
        }
    }

    /// 把原图搬进 DIB（只在换图时做一次）
    fn build_canvas(&mut self) {
        unsafe {
            if let Some((dc, bitmap)) = self.canvas.take() {
                // 同上：先 DC 后位图
                DeleteDC(dc);
                DeleteObject(bitmap as *mut _);
            }
            let Some(picture) = self.image.as_ref() else {
                return;
            };
            let screen = GetDC(std::ptr::null_mut());
            let dc = CreateCompatibleDC(screen);
            let mut info: BITMAPINFO = std::mem::zeroed();
            info.bmiHeader = BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: picture.width,
                biHeight: -picture.height, // 负数 = 自顶向下，和像素顺序一致
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..std::mem::zeroed()
            };
            let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
            let bitmap = CreateDIBSection(
                dc,
                &info,
                DIB_RGB_COLORS,
                &mut bits,
                std::ptr::null_mut(),
                0,
            );
            if !bitmap.is_null() && !bits.is_null() {
                std::ptr::copy_nonoverlapping(
                    picture.pixels.as_ptr(),
                    bits as *mut u8,
                    picture.pixels.len(),
                );
                // 必须把 DIB 选进 DC：`paint()` 里 `StretchBlt(dc, ..., source, ...)`
                // 画的是 DC 当前选中的位图，不选就是那张 1×1 默认位图（全黑）
                SelectObject(dc, bitmap as HGDIOBJ);
                self.canvas = Some((dc, bitmap));
            } else {
                if !bitmap.is_null() {
                    DeleteObject(bitmap as *mut _);
                }
                DeleteDC(dc);
            }
            ReleaseDC(std::ptr::null_mut(), screen);
        }
    }

    fn client(&self) -> RECT {
        let mut rect: RECT = unsafe { std::mem::zeroed() };
        unsafe {
            GetClientRect(self.hwnd, &mut rect);
        }
        rect
    }

    /// 当前实际缩放倍率（`zoom == 0` 表示适应窗口）
    fn scale(&self) -> f32 {
        let Some(picture) = self.image.as_ref() else {
            return 1.0;
        };
        if self.zoom > 0.0 {
            return self.zoom;
        }
        let client = self.client();
        let width = (client.right - client.left).max(1) as f32;
        let height = (client.bottom - client.top).max(1) as f32;
        (width / picture.width as f32)
            .min(height / picture.height as f32)
            .min(1.0)
    }

    fn zoom_at(&mut self, factor: f32, anchor: POINT) {
        let before = self.scale();
        let next = (before * factor).clamp(0.05, 16.0);
        self.zoom = next;
        // 以鼠标为锚点：先把鼠标点换算成图像坐标，缩放后让它还落在鼠标下面
        let client = self.client();
        let width = (client.right - client.left) as f32;
        let height = (client.bottom - client.top) as f32;
        let center = (width / 2.0 + self.offset.0, height / 2.0 + self.offset.1);
        let image_point = (
            (anchor.x as f32 - center.0) / before,
            (anchor.y as f32 - center.1) / before,
        );
        self.offset = (
            anchor.x as f32 - image_point.0 * next - width / 2.0,
            anchor.y as f32 - image_point.1 * next - height / 2.0,
        );
        self.clamp_pan();
        unsafe {
            InvalidateRect(self.hwnd, std::ptr::null(), 0);
        }
    }

    fn step(&mut self, delta: i32) {
        if self.siblings.is_empty() {
            return;
        }
        let count = self.siblings.len() as i32;
        self.index = (((self.index as i32 + delta) % count) + count) as usize % count as usize;
        self.load_current();
    }

    /// 平移限位：图片再怎么拖也得留一截在窗口里。
    /// 以前不限制，拖狠一点整张图跑到视口外，窗口里就只剩背景色——看起来就是「黑屏」。
    fn clamp_pan(&mut self) {
        let Some(picture) = self.image.as_ref() else {
            return;
        };
        let client = self.client();
        let scale = self.scale();
        let width = (picture.width as f32 * scale).max(1.0);
        let height = (picture.height as f32 * scale).max(1.0);
        let client_w = (client.right - client.left).max(1) as f32;
        let client_h = (client.bottom - client.top).max(1) as f32;
        // 至少留 48 逻辑像素露在窗口里
        const MARGIN: f32 = 48.0;
        let max_x = ((client_w + width) / 2.0 - MARGIN).max(0.0);
        let max_y = ((client_h + height) / 2.0 - MARGIN).max(0.0);
        self.offset.0 = self.offset.0.clamp(-max_x, max_x);
        self.offset.1 = self.offset.1.clamp(-max_y, max_y);
    }
}

impl Drop for Viewer {
    fn drop(&mut self) {
        if let Some((dc, bitmap)) = self.canvas.take() {
            unsafe {
                // 先删 DC 再删位图：位图还选在 DC 里时 DeleteObject 会失败（等于泄漏）
                DeleteDC(dc);
                DeleteObject(bitmap as *mut _);
            }
        }
    }
}

fn decode(path: &Path) -> Result<Picture, String> {
    let reader = image::ImageReader::open(path)
        .map_err(|error| error.to_string())?
        .with_guessed_format()
        .map_err(|error| error.to_string())?;
    // 先看尺寸再解码：恶意/异常的大图（比如 50000×50000 的 PNG）解码会直接吃掉几 GB，
    // 这里提前拒绝，别把用户的机器拖死
    let (width, height) = match reader.into_dimensions() {
        Ok(size) => size,
        Err(error) => return Err(error.to_string()),
    };
    guard_size(width, height)?;

    let reader = image::ImageReader::open(path)
        .map_err(|error| error.to_string())?
        .with_guessed_format()
        .map_err(|error| error.to_string())?;
    let decoded = reader.decode().map_err(|error| error.to_string())?;
    let rgba = decoded.to_rgba8();
    let (width, height) = (rgba.width() as i32, rgba.height() as i32);
    let mut pixels = Vec::with_capacity(rgba.len());
    for pixel in rgba.pixels() {
        pixels.push(pixel[2]);
        pixels.push(pixel[1]);
        pixels.push(pixel[0]);
        pixels.push(255);
    }
    Ok(Picture {
        width,
        height,
        pixels,
    })
}

/// 尺寸上限：单边 3 万像素、总像素 1.5 亿（RGBA 展开约 600 MB），超过就不看了
fn guard_size(width: u32, height: u32) -> Result<(), String> {
    const MAX_SIDE: u32 = 30_000;
    const MAX_PIXELS: u64 = 150_000_000;
    if width == 0 || height == 0 {
        return Err("尺寸是 0".to_string());
    }
    if width > MAX_SIDE || height > MAX_SIDE || width as u64 * height as u64 > MAX_PIXELS {
        return Err(format!("图片太大：{width}×{height}"));
    }
    Ok(())
}

unsafe fn paint(hwnd: HWND) {
    let mut paint: PAINTSTRUCT = std::mem::zeroed();
    let dc = BeginPaint(hwnd, &mut paint);
    let mut client: RECT = std::mem::zeroed();
    GetClientRect(hwnd, &mut client);
    let background = CreateSolidBrush(BACKGROUND);
    FillRect(dc, &client, background);
    DeleteObject(background as *mut _);

    let viewer_ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Viewer;
    if viewer_ptr.is_null() {
        // 窗口刚创建、UserData 还没挂上时可能先来一帧：画个底色就够
        EndPaint(hwnd, &mut paint);
        return;
    }
    let viewer = &mut *viewer_ptr;
    if let (Some(picture), Some((source, _))) = (viewer.image.as_ref(), viewer.canvas.as_ref()) {
        let scale = viewer.scale();
        let width = (picture.width as f32 * scale).round().max(1.0) as i32;
        let height = (picture.height as f32 * scale).round().max(1.0) as i32;
        let left = (client.right - client.left - width) / 2 + viewer.offset.0.round() as i32;
        let top = (client.bottom - client.top - height) / 2 + viewer.offset.1.round() as i32;

        // 只画露出来的那一块：
        // 1) 拖到窗口外时不至于把一张几十万像素宽的位图交给 GDI（部分驱动会直接失败 → 黑屏）；
        // 2) 每帧只需要拉伸可见区域，拖动手感也不会掉。
        let dx0 = left.max(0);
        let dy0 = top.max(0);
        let dx1 = (left + width).min(client.right);
        let dy1 = (top + height).min(client.bottom);
        if dx1 > dx0 && dy1 > dy0 {
            let to_source = |offset: i32, total: i32, source_len: i32| -> i32 {
                let value = (offset as f32 * source_len as f32 / total.max(1) as f32).round() as i32;
                value.clamp(0, source_len)
            };
            let sx0 = to_source(dx0 - left, width, picture.width);
            let sy0 = to_source(dy0 - top, height, picture.height);
            let sx1 = to_source(dx1 - left, width, picture.width);
            let sy1 = to_source(dy1 - top, height, picture.height);
            if sx1 > sx0 && sy1 > sy0 {
                SetStretchBltMode(dc, HALFTONE);
                SetBrushOrgEx(dc, 0, 0, std::ptr::null_mut());
                StretchBlt(
                    dc,
                    dx0,
                    dy0,
                    dx1 - dx0,
                    dy1 - dy0,
                    *source,
                    sx0,
                    sy0,
                    sx1 - sx0,
                    sy1 - sy0,
                    SRCCOPY,
                );
            }
        }
    }

    // 左下角状态条
    let font = CreateFontW(
        -14,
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
        wide("微软雅黑").as_ptr(),
    );
    let old = SelectObject(dc, font as HGDIOBJ);
    SetBkMode(dc, 1);
    SetTextColor(dc, if viewer.status.is_empty() { TEXT_DIM } else { TEXT });
    let text = if viewer.status.is_empty() {
        format!(
            "{}%  ·  滚轮缩放 · 空格适应窗口 · ←/→ 换图 · Esc 关闭",
            (viewer.scale() * 100.0).round() as i32
        )
    } else {
        viewer.status.clone()
    };
    let units: Vec<u16> = text.encode_utf16().collect();
    TextOutW(
        dc,
        12,
        client.bottom - 26,
        units.as_ptr(),
        units.len() as i32,
    );
    SelectObject(dc, old);
    DeleteObject(font as *mut _);

    EndPaint(hwnd, &mut paint);
}

unsafe extern "system" fn window_proc(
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
        WM_SIZE => {
            InvalidateRect(hwnd, std::ptr::null(), 0);
            0
        }
        WM_MOUSEWHEEL => {
            let viewer = &mut *(GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Viewer);
            let delta = ((wparam as i32) >> 16) as i16 as i32;
            let mut point = POINT {
                x: ((lparam as i32) & 0xFFFF) as i16 as i32,
                y: (((lparam as i32) >> 16) & 0xFFFF) as i16 as i32,
            };
            ScreenToClient(hwnd, &mut point);
            viewer.zoom_at(if delta > 0 { 1.15 } else { 1.0 / 1.15 }, point);
            0
        }
        WM_LBUTTONDOWN => {
            let viewer = &mut *(GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Viewer);
            viewer.dragging = true;
            viewer.drag_from = POINT {
                x: ((lparam as i32) & 0xFFFF) as i16 as i32,
                y: (((lparam as i32) >> 16) & 0xFFFF) as i16 as i32,
            };
            viewer.offset_from = viewer.offset;
            SetCapture(hwnd);
            0
        }
        WM_MOUSEMOVE => {
            let viewer = &mut *(GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Viewer);
            if viewer.dragging {
                let x = ((lparam as i32) & 0xFFFF) as i16 as i32 - viewer.drag_from.x;
                let y = (((lparam as i32) >> 16) & 0xFFFF) as i16 as i32 - viewer.drag_from.y;
                viewer.offset = (
                    viewer.offset_from.0 + x as f32,
                    viewer.offset_from.1 + y as f32,
                );
                viewer.clamp_pan();
                InvalidateRect(hwnd, std::ptr::null(), 0);
            }
            0
        }
        WM_LBUTTONUP => {
            let viewer = &mut *(GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Viewer);
            viewer.dragging = false;
            ReleaseCapture();
            0
        }
        WM_KEYDOWN => {
            let viewer = &mut *(GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Viewer);
            match wparam as u32 {
                0x1B | 0x51 => {
                    DestroyWindow(hwnd);
                }
                0x20 => {
                    viewer.zoom = 0.0;
                    viewer.offset = (0.0, 0.0);
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
                0x31 => {
                    viewer.zoom = 1.0;
                    viewer.offset = (0.0, 0.0);
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
                0x25 | 0x21 => viewer.step(-1),
                0x27 | 0x22 => viewer.step(1),
                0x6B | 0xBB | 0x6D | 0xBD => {
                    let client = viewer.client();
                    let factor = if matches!(wparam as u32, 0x6B | 0xBB) {
                        1.15
                    } else {
                        1.0 / 1.15
                    };
                    viewer.zoom_at(
                        factor,
                        POINT {
                            x: (client.right - client.left) / 2,
                            y: (client.bottom - client.top) / 2,
                        },
                    );
                }
                _ => {}
            }
            0
        }
        WM_CLOSE => {
            DestroyWindow(hwnd);
            0
        }
        WM_DESTROY => {
            let viewer = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Viewer;
            if !viewer.is_null() {
                drop(Box::from_raw(viewer));
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            }
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn size_guard_rejects_huge_images() {
        assert!(guard_size(0, 100).is_err(), "0 宽要拒绝");
        assert!(guard_size(1920, 1080).is_ok());
        assert!(guard_size(40_000, 100).is_err(), "单边超限");
        // 单边没超，但总像素超（5000×5000 = 2500 万没问题，20000×20000 不行）
        assert!(guard_size(20_000, 20_000).is_err());
    }

    #[test]
    fn supported_extensions_are_recognised_case_insensitively() {
        assert!(is_image(Path::new("C:\\pics\\a.PNG")));
        assert!(is_image(Path::new("C:\\pics\\b.jpeg")));
        assert!(is_image(Path::new("C:\\pics\\c.bmp")));
        assert!(!is_image(Path::new("C:\\pics\\movie.mp4")));
        assert!(!is_image(Path::new("C:\\pics\\noext")));
    }
}

fn run(path: PathBuf, siblings: Vec<PathBuf>, index: usize) {
    unsafe {
        let instance = GetModuleHandleW(std::ptr::null());
        let class = wide("NetSpeedViewer");
        let wc = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(window_proc),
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
        let title = wide(APP_TITLE);
        let hwnd = CreateWindowExW(
            WS_EX_APPWINDOW,
            class.as_ptr(),
            title.as_ptr(),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            1100,
            760,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            instance,
            std::ptr::null(),
        );
        if hwnd.is_null() {
            return;
        }
        let viewer = Box::new(Viewer {
            hwnd,
            path: path.clone(),
            siblings,
            index,
            image: None,
            canvas: None,
            zoom: 0.0,
            offset: (0.0, 0.0),
            dragging: false,
            drag_from: POINT { x: 0, y: 0 },
            offset_from: (0.0, 0.0),
            status: String::new(),
        });
        let pointer = Box::into_raw(viewer);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, pointer as isize);
        if path.as_os_str().is_empty() {
            (*pointer).status = "用命令行传一个图片路径，或把文件关联到本程序".to_string();
            (*pointer).update_title();
        } else {
            (*pointer).load_current();
        }
        ShowWindow(hwnd, SW_SHOWNORMAL);
        UpdateWindow(hwnd);

        let mut message: MSG = std::mem::zeroed();
        while GetMessageW(&mut message, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
}
