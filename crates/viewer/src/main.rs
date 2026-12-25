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

use image::{DynamicImage, ImageDecoder};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, CreateDIBSection, CreateFontW,
    CreateSolidBrush, DeleteDC, DeleteObject, EndPaint, FillRect, GetDC, GetStockObject,
    InvalidateRect, ReleaseDC, ScreenToClient, SelectObject, SetBkMode, SetBrushOrgEx,
    SetStretchBltMode, SetTextColor, StretchBlt, TextOutW, UpdateWindow, BITMAPINFO,
    BITMAPINFOHEADER, BI_RGB, BLACK_BRUSH, CLEARTYPE_QUALITY, DEFAULT_CHARSET, DIB_RGB_COLORS,
    HALFTONE, HBRUSH, HBITMAP, HDC, HFONT, HGDIOBJ, PAINTSTRUCT, SRCCOPY,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect, GetMessageW,
    GetWindowLongPtrW, LoadCursorW, PostQuitMessage, RegisterClassW, SetWindowLongPtrW,
    SetWindowTextW, ShowWindow, TranslateMessage, CS_HREDRAW, CS_VREDRAW, CW_USEDEFAULT, IDC_ARROW,
    MSG, SW_SHOWNORMAL, WM_CLOSE, WM_DESTROY, WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_CAPTURECHANGED, WM_ERASEBKGND, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_PAINT, WM_SIZE, WNDCLASSW,
    WS_EX_APPWINDOW, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
};

const APP_TITLE: &str = "NetSpeed 看图";
/// COLORREF：0x00BBGGRR，即 RGB(0x24, 0x20, 0x20)
const BACKGROUND: u32 = 0x0020_2024;
const BACKGROUND_R: u8 = 0x24;
const BACKGROUND_G: u8 = 0x20;
const BACKGROUND_B: u8 = 0x20;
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
    /// 窗口大小的双缓冲：拖拽/缩放时先离屏画好整帧，再一次性 BitBlt 上屏，
    /// 不能先往客户区铺深色底再 StretchBlt，否则每帧都会闪一下底色
    back: Option<BackBuffer>,
    /// 状态条字体与背景刷缓存：热路径每帧 CreateFontW/CreateSolidBrush 既慢又容易闪
    font: HFONT,
    brush: HBRUSH,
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

struct BackBuffer {
    dc: HDC,
    bitmap: HBITMAP,
    old: HGDIOBJ,
    width: i32,
    height: i32,
}

impl Drop for BackBuffer {
    fn drop(&mut self) {
        unsafe {
            // 位图还选在 DC 里时 DeleteObject 会失败：先换回原 1×1 位图再删
            if !self.old.is_null() {
                SelectObject(self.dc, self.old);
            }
            DeleteDC(self.dc);
            if !self.bitmap.is_null() {
                DeleteObject(self.bitmap as *mut _);
            }
        }
    }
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
            // 非图片文件（比如命令行直接传了 .txt）只打开它自己，让它走「打不开这张图」，
            // 不能混进同目录图片列表后默认显示第一张，看起来像打开了别的图
            let siblings = if is_image(&path) {
                siblings_of(&path)
            } else {
                vec![path.clone()]
            };
            let index = sibling_index(&siblings, &path);
            run(path, siblings, index);
        }
        None => run(PathBuf::new(), Vec::new(), 0),
    }
}

fn siblings_of(path: &Path) -> Vec<PathBuf> {
    let folder = folder_for(path);
    let Ok(entries) = std::fs::read_dir(folder) else {
        return vec![path.to_path_buf()];
    };
    let mut files: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        // 目录也可能叫 `相册.png`：只按后缀会把它当图片排进列表，翻到就报错
        .filter(|candidate| candidate.is_file() && is_image(candidate))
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

fn folder_for(path: &Path) -> &Path {
    // 只传文件名（如 `netspeed-view.exe a.png`）时 parent() 是空路径，
    // read_dir("") 会失败 → 同目录其他图片全找不到、←/→ 只能停在这张（1/1）
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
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

fn path_eq(a: &Path, b: &Path) -> bool {
    // Windows 路径不区分大小写，命令行大小写 / 正反斜杠 / 短文件名都可能和
    // read_dir 返回的规范路径不同；直接比较 PathBuf 会匹配失败，退成显示第一张图
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase(),
        _ => a == b,
    }
}

fn sibling_index(siblings: &[PathBuf], target: &Path) -> usize {
    siblings
        .iter()
        .position(|item| path_eq(item, target))
        .unwrap_or(0)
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
                if !self.build_canvas() {
                    // 画布都建不出来（多半是内存/GDI 分配失败）：别留着一张 600MB 的
                    // Picture 还显示成正常空窗口，释放图片并明确报错
                    self.image = None;
                    self.status = "内存不足，无法显示这张图".to_string();
                }
                self.update_title();
            }
            Err(error) => {
                self.image = None;
                // 上一张大图的 DIB 也一起放掉：坏图可能只是临时文件，别一直占着几百 MB
                self.release_canvas();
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
        } else if self.path.as_os_str().is_empty() {
            // 无参数启动时 name 本身就是 APP_TITLE，别再拼成「NetSpeed 看图 · NetSpeed 看图」
            APP_TITLE.to_string()
        } else {
            format!("{name}  ·  {APP_TITLE}")
        };
        unsafe {
            SetWindowTextW(self.hwnd, wide(&title).as_ptr());
        }
    }

    /// 把原图搬进 DIB（只在换图时做一次）；返回是否成功建好画布
    fn build_canvas(&mut self) -> bool {
        self.release_canvas();
        unsafe {
            let Some(picture) = self.image.as_ref() else {
                return false;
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
                let old = SelectObject(dc, bitmap as HGDIOBJ);
                if !old.is_null() {
                    self.canvas = Some((dc, bitmap));
                    ReleaseDC(std::ptr::null_mut(), screen);
                    true
                } else {
                    DeleteDC(dc);
                    DeleteObject(bitmap as *mut _);
                    ReleaseDC(std::ptr::null_mut(), screen);
                    false
                }
            } else {
                if !bitmap.is_null() {
                    DeleteObject(bitmap as *mut _);
                }
                DeleteDC(dc);
                ReleaseDC(std::ptr::null_mut(), screen);
                false
            }
        }
    }

    fn release_canvas(&mut self) {
        if let Some((dc, bitmap)) = self.canvas.take() {
            unsafe {
                // 先删 DC 再删位图：位图还选在 DC 里时 DeleteObject 会失败（等于泄漏）
                DeleteDC(dc);
                DeleteObject(bitmap as *mut _);
            }
        }
    }

    fn client(&self) -> RECT {
        let mut rect: RECT = unsafe { std::mem::zeroed() };
        unsafe {
            GetClientRect(self.hwnd, &mut rect);
        }
        rect
    }

    /// 保证离屏缓冲正好是当前客户区大小；只有窗口尺寸变化时才重建
    fn ensure_back(&mut self, width: i32, height: i32) {
        if width <= 0 || height <= 0 {
            self.back = None;
            return;
        }
        if self
            .back
            .as_ref()
            .is_some_and(|back| back.width == width && back.height == height)
        {
            return;
        }
        self.back = None;
        unsafe {
            let screen = GetDC(self.hwnd);
            let dc = CreateCompatibleDC(screen);
            let bitmap = CreateCompatibleBitmap(screen, width, height);
            ReleaseDC(self.hwnd, screen);
            if !dc.is_null() && !bitmap.is_null() {
                let old = SelectObject(dc, bitmap as HGDIOBJ);
                // 新建内存 DC 里必有默认 1×1 位图，SelectObject 成功时返回非空旧句柄；
                // 返回空说明没选进去，不能拿默认 1×1 位图当离屏缓冲（会画不全/全黑）
                if !old.is_null() {
                    self.back = Some(BackBuffer {
                        dc,
                        bitmap,
                        old,
                        width,
                        height,
                    });
                } else {
                    DeleteDC(dc);
                    DeleteObject(bitmap as *mut _);
                }
            } else {
                if !bitmap.is_null() {
                    DeleteObject(bitmap as *mut _);
                }
                if !dc.is_null() {
                    DeleteDC(dc);
                }
            }
        }
    }

    /// 适应窗口时的倍率（大图可能低于 5%）
    fn fit_scale(&self) -> f32 {
        let Some(picture) = self.image.as_ref() else {
            return 1.0;
        };
        let client = self.client();
        let width = (client.right - client.left).max(1) as f32;
        let height = (client.bottom - client.top).max(1) as f32;
        (width / picture.width as f32)
            .min(height / picture.height as f32)
            .min(1.0)
    }

    /// 当前实际缩放倍率（`zoom == 0` 表示适应窗口）
    fn scale(&self) -> f32 {
        if self.zoom > 0.0 {
            self.zoom
        } else {
            self.fit_scale()
        }
    }

    fn zoom_at(&mut self, factor: f32, anchor: POINT) {
        let before = self.scale();
        // 下限不能死写 5%：3 万像素大图在普通窗口里适应倍率可能只有 2%–3%，
        // 从适应状态滚一格会被直接拉到 5%，之后也退不回适应倍率
        let next = zoom_after(before, self.fit_scale(), factor);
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
        self.cancel_drag();
        let count = self.siblings.len() as i32;
        self.index = (((self.index as i32 + delta) % count) + count) as usize % count as usize;
        self.load_current();
    }

    /// 键盘换图/适应窗口/缩放或窗口尺寸变化时结束当前拖动：
    /// 这些操作会改写 zoom/offset，继续沿用旧拖动基线会让下一次鼠标移动突然跳位
    fn cancel_drag(&mut self) {
        if self.dragging {
            self.dragging = false;
            unsafe {
                ReleaseCapture();
            }
        }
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
        self.release_canvas();
        self.back = None;
        unsafe {
            if !self.font.is_null() {
                DeleteObject(self.font as *mut _);
            }
            if !self.brush.is_null() {
                DeleteObject(self.brush as *mut _);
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
    // ImageReader::decode 不会自动应用 EXIF Orientation；手机竖拍 JPEG 的
    // Orientation=6/8 会横着显示，这里手动读取方向并转正
    let mut decoder = reader.into_decoder().map_err(|error| error.to_string())?;
    // 文件可能在这两次 open 之间被替换：按最终解码器报的尺寸再卡一次上限，
    // 不能只信第一次探测的尺寸直接分配大缓冲
    let (width, height) = decoder.dimensions();
    guard_size(width, height)?;
    let orientation = decoder
        .orientation()
        .unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut decoded = DynamicImage::from_decoder(decoder).map_err(|error| error.to_string())?;
    decoded.apply_orientation(orientation);
    let rgba = decoded.to_rgba8();
    // DynamicImage 在转完 RGBA 后就没用了，先释放再原地转 BGRA：大图少占一份
    // 同尺寸缓冲（30k×5k 这种 600 MB 的图不再同时占 decoded + rgba + pixels 三份）
    drop(decoded);
    let (width, height) = (rgba.width() as i32, rgba.height() as i32);
    let mut pixels = rgba.into_raw();
    for pixel in pixels.chunks_exact_mut(4) {
        // GDI 的 32bpp DIB/StretchBlt 不按 alpha 合成；透明 PNG 若直接丢弃 alpha，
        // 透明区（通常 RGB=0）会显示成黑块、半透明边缘会带黑边，这里先合成到窗口底色
        let (red, green, blue, alpha) = (pixel[0], pixel[1], pixel[2], pixel[3]);
        pixel[0] = blend_over_background(blue, BACKGROUND_B, alpha);
        pixel[1] = blend_over_background(green, BACKGROUND_G, alpha);
        pixel[2] = blend_over_background(red, BACKGROUND_R, alpha);
        pixel[3] = 255;
    }
    Ok(Picture {
        width,
        height,
        pixels,
    })
}

fn blend_over_background(foreground: u8, background: u8, alpha: u8) -> u8 {
    if alpha == 255 {
        foreground
    } else if alpha == 0 {
        background
    } else {
        let alpha = alpha as u32;
        ((foreground as u32 * alpha + background as u32 * (255 - alpha) + 127) / 255) as u8
    }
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
    let viewer_ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Viewer;
    if viewer_ptr.is_null() {
        // 窗口刚创建、UserData 还没挂上时可能先来一帧：画个底色就够
        let background = CreateSolidBrush(BACKGROUND);
        FillRect(dc, &client, background);
        DeleteObject(background as *mut _);
        EndPaint(hwnd, &mut paint);
        return;
    }
    let viewer = &mut *viewer_ptr;
    let client_w = client.right - client.left;
    let client_h = client.bottom - client.top;
    if client_w <= 0 || client_h <= 0 {
        EndPaint(hwnd, &mut paint);
        return;
    }
    viewer.ensure_back(client_w, client_h);
    // 优先画进离屏缓冲，整帧画完再一次性上屏；分配失败时退回直接画窗口 DC
    let target = viewer.back.as_ref().map(|back| back.dc).unwrap_or(dc);
    // 背景刷创建失败时退回系统黑刷，别让 FillRect 失败后把未初始化的离屏位图露出来
    let background = if viewer.brush.is_null() {
        GetStockObject(BLACK_BRUSH) as HBRUSH
    } else {
        viewer.brush
    };
    FillRect(target, &client, background);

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
                SetStretchBltMode(target, HALFTONE);
                SetBrushOrgEx(target, 0, 0, std::ptr::null_mut());
                StretchBlt(
                    target,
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
    let old = SelectObject(target, viewer.font as HGDIOBJ);
    SetBkMode(target, 1);
    SetTextColor(target, if viewer.status.is_empty() { TEXT_DIM } else { TEXT });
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
        target,
        12,
        client.bottom - 26,
        units.as_ptr(),
        units.len() as i32,
    );
    SelectObject(target, old);

    if target != dc {
        BitBlt(dc, 0, 0, client_w, client_h, target, 0, 0, SRCCOPY);
    }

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
        // 双缓冲整帧上屏，不需要系统擦背景；返回 1 免得 DefWindowProc 再刷一层
        WM_ERASEBKGND => 1,
        WM_SIZE => {
            // 窗口缩小/变窄后原来允许的偏移可能把图整个推到客户区外（只剩深色底，
            // 看起来像黑屏）；尺寸变化要按新客户区重新限位
            let pointer = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Viewer;
            if !pointer.is_null() {
                let client = (*pointer).client();
                // 最小化时客户区是 0×0，不要拿它把原本的平移位置清掉
                if client.right > client.left && client.bottom > client.top {
                    (*pointer).cancel_drag();
                    (*pointer).clamp_pan();
                }
            }
            InvalidateRect(hwnd, std::ptr::null(), 0);
            0
        }
        WM_MOUSEWHEEL => {
            let viewer = &mut *(GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Viewer);
            let delta = ((wparam as i32) >> 16) as i16 as i32;
            // 极少数触摸板/驱动会送 0 增量；不能把「没滚」当成缩小
            if delta == 0 {
                return 0;
            }
            let mut point = POINT {
                x: ((lparam as i32) & 0xFFFF) as i16 as i32,
                y: (((lparam as i32) >> 16) & 0xFFFF) as i16 as i32,
            };
            ScreenToClient(hwnd, &mut point);
            viewer.zoom_at(wheel_zoom_factor(delta), point);
            if viewer.dragging {
                // 滚轮缩放会改写 offset；拖动基线也要跟着更新，否则下一次鼠标移动
                // 会用缩放前的 offset_from 把刚缩好的位置覆盖掉，画面突然跳一下
                viewer.drag_from = point;
                viewer.offset_from = viewer.offset;
            }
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
        WM_CAPTURECHANGED => {
            // 鼠标捕获被 Alt+Tab / 其他窗口抢走时不会再来 WM_LBUTTONUP；
            // 不清掉 dragging，后面不按键移动鼠标也会继续拖图
            let pointer = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Viewer;
            if !pointer.is_null() {
                (*pointer).dragging = false;
            }
            0
        }
        WM_KEYDOWN => {
            let viewer = &mut *(GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Viewer);
            match wparam as u32 {
                0x1B | 0x51 => {
                    DestroyWindow(hwnd);
                }
                0x20 => {
                    viewer.cancel_drag();
                    viewer.zoom = 0.0;
                    viewer.offset = (0.0, 0.0);
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
                0x31 => {
                    viewer.cancel_drag();
                    viewer.zoom = 1.0;
                    viewer.offset = (0.0, 0.0);
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
                0x25 | 0x21 => viewer.step(-1),
                0x27 | 0x22 => viewer.step(1),
                0x6B | 0xBB | 0x6D | 0xBD => {
                    viewer.cancel_drag();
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

/// 滚轮/键盘缩放后的倍率：常规下限 5%，但适应倍率本身低于 5% 时以适应倍率为准
fn zoom_after(before: f32, fit: f32, factor: f32) -> f32 {
    (before * factor).clamp(fit.min(0.05), 16.0)
}

/// 滚轮增量按 WHEEL_DELTA(120) 比例换算缩放倍率：标准鼠标一格仍是 1.15×，
/// 触摸板/高精度滚轮的小增量（如 ±30）不会再被当成整整一格
fn wheel_zoom_factor(delta: i32) -> f32 {
    1.15_f32.powf(delta as f32 / 120.0)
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

    #[test]
    fn zoom_from_fit_below_five_percent_starts_smoothly_and_can_return() {
        // 6000×4000 大图在小窗口里适应倍率约 3%，旧实现一滚就跳到 5%，而且退不回来
        let fit = 0.03_f32;
        let zoomed = zoom_after(fit, fit, 1.15);
        assert!(
            (zoomed - fit * 1.15).abs() < 1e-6,
            "从适应状态放大应只乘 1.15，不应被拉到 5%: {zoomed}"
        );
        let back = zoom_after(zoomed, fit, 1.0 / 1.15);
        assert!(
            (back - fit).abs() < 1e-6,
            "再缩回应回到适应倍率附近: {back}"
        );
        // 正常大图适应倍率高于 5% 时，仍保留原来的 5% 下限
        assert!((zoom_after(0.055, 0.4, 1.0 / 1.15) - 0.05).abs() < 1e-6);
        assert!((zoom_after(1.0, 0.4, 1.15) - 1.15).abs() < 1e-6);
    }

    #[test]
    fn sibling_index_tolerates_path_case_and_non_image_files() {
        let dir = std::env::temp_dir().join(format!("nst-viewer-review-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("AAA-review.png");
        let z = dir.join("ZZZ-Review.PNG");
        std::fs::write(&a, b"a").unwrap();
        std::fs::write(&z, b"z").unwrap();
        let siblings = vec![a.clone(), z.clone()];
        let lower = dir.join("zzz-review.png");
        assert_eq!(sibling_index(&siblings, &lower), 1, "大小写不同也应匹配到原图");
        // 不支持的文件不应混进图片列表（否则会显示成同目录第一张图）
        let txt = dir.join("review.txt");
        std::fs::write(&txt, b"txt").unwrap();
        assert!(!is_image(&txt));
        assert_eq!(sibling_index(&[txt.clone()], &txt), 0);
        let fake_album = dir.join("album.png");
        std::fs::create_dir_all(&fake_album).unwrap();
        let listed = siblings_of(&z);
        assert!(listed.iter().any(|item| item == &z));
        assert!(
            !listed.iter().any(|item| item == &fake_album),
            "名字叫 .png 的目录不能当图片排进列表"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bare_relative_path_still_looks_in_current_folder() {
        // 命令行直接写 `a.png` 时 parent 是空路径，不能拿空路径去 read_dir
        assert_eq!(folder_for(Path::new("a.png")), Path::new("."));
        assert_eq!(folder_for(Path::new("pics/a.png")), Path::new("pics"));
    }

    #[test]
    fn transparent_pixels_blend_over_viewer_background() {
        assert_eq!((BACKGROUND & 0xFF) as u8, BACKGROUND_R);
        assert_eq!(((BACKGROUND >> 8) & 0xFF) as u8, BACKGROUND_G);
        assert_eq!(((BACKGROUND >> 16) & 0xFF) as u8, BACKGROUND_B);
        assert_eq!(blend_over_background(200, 36, 255), 200);
        assert_eq!(blend_over_background(200, 36, 0), 36);
        // 半透明：(200*128 + 36*127)/255 = 118.32 → 118
        assert_eq!(blend_over_background(200, 36, 128), 118);
    }

    #[test]
    fn wheel_zoom_factor_is_proportional_to_delta() {
        assert!((wheel_zoom_factor(120) - 1.15).abs() < 1e-6);
        assert!((wheel_zoom_factor(-120) - 1.15_f32.recip()).abs() < 1e-6);
        assert!((wheel_zoom_factor(240) - 1.15 * 1.15).abs() < 1e-5);
        assert!((wheel_zoom_factor(30) - 1.15_f32.powf(0.25)).abs() < 1e-6);
        assert_eq!(wheel_zoom_factor(0), 1.0);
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
        let brush = CreateSolidBrush(BACKGROUND);
        let viewer = Box::new(Viewer {
            hwnd,
            path: path.clone(),
            siblings,
            index,
            image: None,
            canvas: None,
            back: None,
            font,
            brush,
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
