//! Rust 版任务栏网速插件（阶段一：面板 + 网速/内存 + 指示条 + 右键菜单）。
//!
//! 和 C# 版共用 `%LOCALAPPDATA%\NetSpeedTaskbar\settings.ini`，可以并行试跑。

#![windows_subsystem = "windows"]

mod aa;
mod clip_ui;
mod diag;
mod dialog;
mod dxgi;
mod gifrec;
mod history_ui;
mod hint;
mod netproc;
mod autostart;
mod menu;
mod ocr;
mod ocr_ui;
mod presenter;
mod translate;
mod panel;
mod settings_ui;
mod scroll;
mod shot;
mod stats_ui;
mod theme;
mod tray;
mod ui;
mod update;

use netspeed_core::settings::{parse_hotkey, Settings};
use panel::Panel;
use std::ffi::c_void;
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, SetLastError, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM,
};
use windows_sys::Win32::Graphics::Gdi::{GetDC, GetDeviceCaps, ReleaseDC};
use windows_sys::Win32::Graphics::Gdi::{
    GetMonitorInfoW, InvalidateRect, MonitorFromPoint, MonitorFromWindow, HMONITOR, MONITORINFO,
    MONITOR_DEFAULTTONEAREST,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteTreeW, RegSetValueExW, HKEY, HKEY_CURRENT_USER,
    KEY_WRITE, REG_SZ,
};
use windows_sys::Win32::System::Threading::{
    CreateMutexW, GetCurrentProcess, OpenProcess, QueryFullProcessImageNameW,
    SetProcessWorkingSetSize, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows_sys::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY,
    NOTIFYICONDATAW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    ShowWindow, SW_HIDE, SW_SHOWNOACTIVATE,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, ReleaseCapture, SetCapture, TrackMouseEvent, UnregisterHotKey, TME_LEAVE,
    TRACKMOUSEEVENT,
};
use windows_sys::Win32::UI::WindowsAndMessaging::*;
use theme::wide;

const WM_APP_TICK: u32 = WM_APP + 1;
const WM_APP_TRAY: u32 = WM_APP + 2;
const WM_APP_SHOW_MENU: u32 = WM_APP + 3;
pub(crate) const WM_APP_SHOT_FIRE: u32 = WM_APP + 4;
const WM_APP_OCR_READY: u32 = WM_APP + 5;
const WM_APP_TRANSLATE_READY: u32 = WM_APP + 11;
/// OCR 好了、翻译还没好：先把窗口开出来显示原文
const WM_APP_TRANSLATE_OCR: u32 = WM_APP + 12;
/// 结果窗里换了目标语言：写进设置，下次翻译照这个来
const WM_APP_OCR_TARGET: u32 = WM_APP + 13;
pub(crate) const WM_APP_GIF_DONE: u32 = WM_APP + 9;
pub(crate) const WM_APP_SCROLL_DONE: u32 = WM_APP + 10;
const WM_APP_ANIM: u32 = WM_APP + 6;
/// 另一个实例启动时叫醒已有面板（单实例互斥体挡住重复启动，但得给点反馈）
const WM_APP_REVEAL: u32 = WM_APP + 7;
/// 冒烟测试用：模拟「换到另一块屏」的 DPI 变化。
/// （WM_DPICHANGED 是系统消息，跨进程 PostMessage 会被系统挡掉，测不了）
const WM_APP_DPI_TEST: u32 = WM_APP + 8;
/// 冒烟测试用：把面板自己压到任务栏下面，复现「面板被任务栏盖住」。
/// 外部进程调 SetWindowPos 压不动（系统不让改别人 owner 窗口的 z 序），只能自己压。
const WM_APP_COVER_TEST: u32 = WM_APP + 14;
/// 双击 Ctrl：开 / 关演示放大（检测线程投过来的）
pub(crate) const WM_APP_PRESENTER_TOGGLE: u32 = WM_APP + 15;
pub(crate) const WM_APP_PRESENTER_CLOSE: u32 = WM_APP + 16;

/// windows-sys 0.59 没导出 WM_MOUSELEAVE，自己补一个
/// （不能省：漏了会变成变量绑定模式，把后面的消息分支全吃掉）
const WM_MOUSELEAVE: u32 = 0x02A3;
/// DWM 重启 / 桌面合成重开：分层窗口的画面必须重新提交一次
const WM_DWMCOMPOSITIONCHANGED: u32 = 0x031E;
/// 系统主题（明暗）换了
const WM_THEMECHANGED: u32 = 0x031A;
const HOTKEY_SHOT: i32 = 1;
const HOTKEY_OCR: i32 = 2;
const HOTKEY_GIF: i32 = 3;
/// 剪贴板历史（Alt+V）
const HOTKEY_CLIP: i32 = 4;
/// 重复上次截图区域（Shift+F1）
const HOTKEY_SHOT_REPEAT: i32 = 5;
/// 滚动长截图直通车（Ctrl+Shift+W）
const HOTKEY_SCROLL: i32 = 6;
const TRAY_ID: u32 = 1;

thread_local! {
    /// 上一次写进托盘的提示文本
    static LAST_TIP: std::cell::RefCell<String> = std::cell::RefCell::new(String::new());
}

/// 任务栏句柄：用来发现 Explorer 重启（我们的子窗口会被连带销毁）
static mut TASKBAR: HWND = std::ptr::null_mut();

/// 用户从菜单里「隐藏面板」后不再自动显示（只有双击托盘才恢复）
static mut HIDDEN_BY_USER: bool = false;

/// 指示条动画是否在跑（ticker 线程看它决定推不推帧）
static ANIM_ACTIVE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// 叫醒 ticker 线程用（它空闲时会睡到下一个采样点）
static TICK_WAKE: std::sync::OnceLock<(std::sync::Mutex<()>, std::sync::Condvar)> =
    std::sync::OnceLock::new();
/// 是否已经向系统登记了 WM_MOUSELEAVE
static mut TRACKING_LEAVE: bool = false;

/// 上一次 tick 记下的显示状态：诊断日志只在变化时写一行（不刷屏）
static mut LAST_STATE: (bool, bool, bool, bool) = (false, false, false, false);

fn tick_wake() -> &'static (std::sync::Mutex<()>, std::sync::Condvar) {
    TICK_WAKE.get_or_init(|| (std::sync::Mutex::new(()), std::sync::Condvar::new()))
}

pub(crate) fn request_anim(active: bool) {
    let was = ANIM_ACTIVE.swap(active, std::sync::atomic::Ordering::Relaxed);
    if active && !was {
        // ticker 空闲时睡到下一个采样点（最长 500ms）：这里直接叫醒它，
        // 否则动画要白等半秒才起步
        let (lock, wake) = tick_wake();
        if let Ok(_guard) = lock.lock() {
            wake.notify_all();
        }
    }
}

// 拖动面板（左键按住移动）：记起点和窗口原位，超过 3px 才算拖动
static mut DRAG_ACTIVE: bool = false;
static mut DRAG_MOVED: bool = false;
static mut DRAG_FROM: POINT = POINT { x: 0, y: 0 };
static mut DRAG_WINDOW: (i32, i32) = (0, 0);

/// 托盘图标句柄（进程内唯一）
static mut TRAY_ICON: windows_sys::Win32::UI::WindowsAndMessaging::HICON = std::ptr::null_mut();

const CLASS_NAME: &str = "NetSpeedTaskbarRs.Panel";
const WINDOW_TITLE: &str = "NetSpeedTaskbar";

const ID_VIEW_CYCLE: usize = 1306;
const ID_SPEED: usize = 1001;
const ID_MEMORY: usize = 1002;
const ID_TEMPERATURE: usize = 1003;
const ID_AI: usize = 1004;
const ID_GAUGE_MEMORY: usize = 1103;
const ID_GAUGE_AI: usize = 1105;
const ID_GAUGE_NONE: usize = 1106;
const ID_HISTORY: usize = 1300;
const ID_SETTINGS: usize = 1301;
const ID_PANEL_HIDE: usize = 1200;
const ID_PANEL_SNAP: usize = 1201;
const ID_SHOT: usize = 1302;
const ID_OCR: usize = 1303;
const ID_GIF: usize = 1304;
/// 用自带看图器打开一张图
const ID_VIEWER: usize = 1308;
/// 导出诊断信息（本地脱敏）
const ID_DIAG: usize = 1307;
const ID_QUIT: usize = 1099;

fn main() {
    // 提权助手模式：同一个 exe，只跑 ETW 采集 + 写管道，不开窗口、不抢单实例互斥体。
    // 必须放在 DPI / 互斥体 / 托盘之前——它就是被面板 `runas` 拉起来的那个进程。
    if std::env::args().any(|arg| arg == netproc::HELPER_ARG) {
        netproc::run_helper();
        return;
    }

    install_panic_hook();
    unsafe {
        // 必须在任何窗口/坐标计算之前：否则进程是 DPI 不感知的，
        // 系统会把坐标和尺寸按 150% 缩放虚拟化（面板位置/大小全错）。
        // Win10 1703+ 才有 SetProcessDpiAwarenessContext，老系统动态取，取不到退回系统 DPI 感知。
        let user32 = windows_sys::Win32::System::LibraryLoader::GetModuleHandleW(wide("user32.dll").as_ptr());
        let proc = windows_sys::Win32::System::LibraryLoader::GetProcAddress(
            user32,
            b"SetProcessDpiAwarenessContext\0".as_ptr(),
        );
        let mut applied = false;
        if let Some(function) = proc {
            let function: unsafe extern "system" fn(isize) -> i32 = std::mem::transmute(function);
            // DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2 = -4
            applied = function(-4) != 0;
        }
        if !applied {
            windows_sys::Win32::UI::WindowsAndMessaging::SetProcessDPIAware();
        }

        // 调试用：在给定区域上跑一遍「抓帧 + 拼接」，把长图存 PNG（滚动由外部脚本驱动）
        if let Some(spec) = std::env::var_os("NST_SCROLL_TEST") {
            let ok = scroll::selftest(&spec.to_string_lossy());
            crate::debug_log(&format!("scroll test -> {ok}"));
            return;
        }

        // 调试用：录一段 mp4 直接落盘，验证编码输出（画面/方向）
        if let Some(spec) = std::env::var_os("NST_REC_TEST") {
            let ok = gifrec::selftest(&spec.to_string_lossy());
            crate::debug_log(&format!("rec test -> {ok}"));
            return;
        }

        // 调试用：把现成 mp4 的首帧解成 PNG，用来查录制画面对不对（歪没歪、颜色正不正）
        if let Some(spec) = std::env::var_os("NST_REC_PROBE") {
            let ok = gifrec::probe_to_png(&spec.to_string_lossy());
            crate::debug_log(&format!("rec probe -> {ok}"));
            return;
        }

        // 调试用：直接按 NV12 解首帧（不经过视频处理器），用来判断码流本身歪没歪
        if let Some(spec) = std::env::var_os("NST_REC_PROBE_NV12") {
            let ok = gifrec::probe_nv12_to_png(&spec.to_string_lossy());
            crate::debug_log(&format!("nv12 probe -> {ok}"));
            return;
        }

        // 调试用：抓一帧原始画面（不走编码器），判断「歪」是采集还是编码的锅
        if let Some(spec) = std::env::var_os("NST_REC_RAW") {
            let ok = gifrec::raw_frame_to_png(&spec.to_string_lossy());
            crate::debug_log(&format!("raw frame -> {ok}"));
            return;
        }

        // 调试用：用一张假图把编辑窗开出来（试悬停提示、工具栏位置时用）
        if std::env::var_os("NST_EDITOR_DEMO").is_some() {
            let width = 360;
            let height = 22;
            let mut bitmap = shot::Bitmap::new(width, height);
            for y in 0..height {
                for x in 0..width {
                    let index = ((y * width + x) * 4) as usize;
                    bitmap.pixels[index] = 200;
                    bitmap.pixels[index + 1] = 220;
                    bitmap.pixels[index + 2] = 240;
                    bitmap.pixels[index + 3] = 255;
                }
            }
            shot::open_editor(
                std::ptr::null_mut(),
                bitmap,
                (0, 0, width, height),
            );
        }

        // 调试用：直接把结果窗按示例内容打开（点按钮、试悬停时用）
        if std::env::var_os("NST_OCR_DEMO").is_some() {
            let source = "Latency budget\nThe panel samples the taskbar twice a second.\nIf sampling fails, the last good color is kept for 30 seconds before we retry,\nso the background never flickers between two close shades.";
            let translated = "延迟预算\n面板每秒采样任务栏两次。\n如果采样失败，会保留上一次成功的颜色 30 秒再重试，\n所以背景不会在两种接近的色值之间来回跳。";
            ocr_ui::open_translate(std::ptr::null_mut(), source, translated, None);
        }

        // 调试用：把取字 / 翻译结果窗离屏画成 PNG（改这块布局时做像素比对）
        if let Some(path) = std::env::var_os("NST_OCR_PREVIEW") {
            let view = std::env::var("NST_OCR_PREVIEW_VIEW").unwrap_or_else(|_| "default".into());
            let ok = ocr_ui::preview_png(&path.to_string_lossy(), &view);
            crate::debug_log(&format!("ocr preview -> {ok}"));
            return;
        }

        // 调试用：把用量历史窗离屏画成 PNG（改图表布局时做像素比对）
        if let Some(path) = std::env::var_os("NST_HISTORY_PREVIEW") {
            let ok = history_ui::preview_png(&path.to_string_lossy());
            crate::debug_log(&format!(
                "history preview -> {} ({})",
                path.to_string_lossy(),
                if ok { "ok" } else { "failed" }
            ));
            return;
        }

        // 调试用：活动统计三页 × 明暗，离屏渲染成 PNG（NST_STATS_PREVIEW=D:\tmp\stats.png）
        if let Some(path) = std::env::var_os("NST_STATS_PREVIEW") {
            let base = path
                .to_string_lossy()
                .trim_end_matches(".png")
                .to_string();
            let snapshot = stats_ui::Snapshot::demo();
            let mut ok = true;
            for (page, name) in ["keyboard", "history", "apps"].iter().enumerate() {
                for (dark, theme_name) in [(false, "light"), (true, "dark")] {
                    ok &= save_stats_png(
                        &format!("{base}-{name}-{theme_name}.png"),
                        page,
                        dark,
                        &snapshot,
                    );
                }
            }
            crate::debug_log(&format!("stats preview -> {ok}"));
            return;
        }

        // 调试用：把设置窗离屏画成 PNG（改设置布局时做像素比对）
        if let Some(path) = std::env::var_os("NST_SETTINGS_PREVIEW") {
            let ok = settings_ui::preview_png(&path.to_string_lossy());
            crate::debug_log(&format!(
                "settings preview -> {} ({})",
                path.to_string_lossy(),
                if ok { "ok" } else { "failed" }
            ));
            return;
        }

        // 调试用：把工具栏每个图标导出成独立 PNG + 一张总表（拿去重设计用）
        if let Some(dir) = std::env::var_os("NST_ICONS_EXPORT") {
            let ok = shot::export_icons(&dir.to_string_lossy());
            crate::debug_log(&format!("icons export -> {ok}"));
            return;
        }

        // 调试用：把截图编辑窗（含一条底栏）离屏画成 PNG，不弹窗、不进托盘。
        // 改工具栏 / 图标时用：NST_EDITOR_PREVIEW=D:\tmp\editor.png netspeed.exe
        if let Some(path) = std::env::var_os("NST_EDITOR_PREVIEW") {
            let ok = shot::preview_png(&path.to_string_lossy());
            crate::debug_log(&format!(
                "editor preview -> {} ({})",
                path.to_string_lossy(),
                if ok { "ok" } else { "failed" }
            ));
            return;
        }

        // 调试用：看一眼「存完文件」的确认框（NST_DIALOG_PREVIEW=C:\\tmp\\x.png）
        if let Some(path) = std::env::var_os("NST_DIALOG_PREVIEW") {
            let open = dialog::saved_prompt(
                std::ptr::null_mut(),
                "截图已保存",
                &path.to_string_lossy(),
            );
            crate::debug_log(&format!("dialog preview -> open={open}"));
            return;
        }

        // 通用对话框（另存为）需要 COM 单元，不开的话 GetSaveFileNameW 会直接失败
        windows_sys::Win32::System::Com::CoInitializeEx(
            std::ptr::null(),
            windows_sys::Win32::System::Com::COINIT_APARTMENTTHREADED as u32,
        );

        let mutex_name = wide("Local\\NetSpeedTaskbar.Rust");
        // 先清掉上一次调用留下的错误码：不然上一次的 183 会被当成「已经有一个在跑」
        SetLastError(0);
        let mutex = CreateMutexW(std::ptr::null(), 0, mutex_name.as_ptr());
        let mutex_error = GetLastError();
        if mutex.is_null() {
            // 互斥体都建不出来：单实例是保证不了了，但更不能让用户双击了没反应
            debug_log(&format!(
                "start: 建互斥体失败（err={mutex_error}），照常启动"
            ));
        } else if mutex_error == 183 {
            // 互斥体在，但要真有面板窗口才算「已经在跑」。残留句柄（崩溃/被强杀、
            // 或者别的进程拿着这个名字）会让后面每一次双击都静默退出——用户再也打不开。
            if existing_panel().is_null() {
                debug_log("start: 互斥体在但没有面板窗口（残留），照常启动");
            } else {
                // 已经在跑了：把已有面板叫出来，别让用户双击了没反应
                debug_log(&format!(
                    "start: 已有实例在跑（mutex={mutex:?} err={mutex_error}），不再重复启动"
                ));
                reveal_existing();
                return;
            }
        }
        debug_log(&format!("start: pid={}", std::process::id()));

        let instance = GetModuleHandleW(std::ptr::null());

        let class_name = wide(CLASS_NAME);
        let wc = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: instance,
            hIcon: std::ptr::null_mut(),
            hCursor: LoadCursorW(std::ptr::null_mut(), IDC_ARROW),
            hbrBackground: std::ptr::null_mut(),
            lpszMenuName: std::ptr::null(),
            lpszClassName: class_name.as_ptr(),
        };
        RegisterClassW(&wc);

        let taskbar = FindWindowW(wide("Shell_TrayWnd").as_ptr(), std::ptr::null());
        if taskbar.is_null() {
            debug_log("start: 找不到 Shell_TrayWnd（Explorer 没起来？），面板不启动");
            return;
        }
        TASKBAR = taskbar;

        let settings = Settings::load();
        // 自启项对一遍：exe 挪过位置的话这里会把注册表里的路径修正
        autostart::sync(settings.auto_start);
        let width = scale_for_dpi(settings.panel_width);
        let height = scale_for_dpi(40);

        // 顶层 + 分层：任务栏会不断重绘自己的子窗口区域，挂在下面会被刷掉；
        // 分层窗口自己负责呈现（UpdateLayeredWindow），和 AgentSpeed / C# 稳定版一致
        let hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST,
            class_name.as_ptr(),
            wide(WINDOW_TITLE).as_ptr(),
            WS_POPUP | WS_VISIBLE,
            0,
            0,
            width,
            height,
            taskbar, // owner = 任务栏：拥有窗口永远排在 owner 之上，Explorer 重绘也盖不住
            std::ptr::null_mut(),
            instance,
            std::ptr::null(),
        );

        if hwnd.is_null() {
            debug_log(&format!(
                "start: CreateWindowExW 失败（err={}），面板不启动",
                GetLastError()
            ));
            return;
        }

        position_panel(hwnd, taskbar, width, height);
        keep_on_top(hwnd);
        keep_above_taskbar(hwnd);
        add_tray(hwnd);

        // 注意：本进程里的 SetTimer / WM_TIMER 完全不可靠（实测 set 成功但永不触发，
        // 回调形式也一样），所以周期刷新用一个后台线程投递消息，保证一定能到。
        start_ticker(hwnd);

        // 全局热键按设置注册（截图 / 取字都有开关，关掉的不占组合键）
        shot::set_ocr_enabled(settings.ocr_enabled);
        shot::set_translate_enabled(settings.translate_enabled);
        // 演示放大：开着才起「双击 Ctrl」的检测线程；倍率读设置
        presenter::set_enabled(hwnd, settings.presenter_zoom);
        presenter::set_zoom(settings.presenter_zoom_level as u32);
        // 滚动截图：默认自动滚（设置里能关），每次起会话读一次
        scroll::set_auto(settings.scroll_auto);
        // 剪贴板历史：开着才挂监听（默认关，关着不碰剪贴板、不建库）
        clip_ui::set_enabled(hwnd, settings.clipboard_enabled);
        // 看图器的右键菜单跟着设置走：程序换了目录，菜单里的路径也要更新
        if settings.viewer_enabled {
            install_viewer_menu();
        }
        register_hotkeys(hwnd);

        // 调试/快捷入口：netspeed.exe --settings 直接打开设置窗口
        if std::env::args().any(|arg| arg == "--settings") {
            settings_ui::open(hwnd, &settings);
        }
        if std::env::args().any(|arg| arg == "--history") {
            history_ui::open(hwnd);
        }

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

/// 临时调试日志（排查 DPI / 主题时用）。
pub fn debug_log(message: &str) {
    use std::io::Write;
    let path = std::env::temp_dir().join("netspeed-rs.log");

    // 日志只在诊断时用，长时间跑也别长到几十 MB：超过 1 MB 就滚一份。
    // 以前是直接删掉重建，出问题时上一段现场正好没了——现在留一代 netspeed-rs.log.1
    if let Ok(meta) = std::fs::metadata(&path) {
        if meta.len() > 1_000_000 {
            let rotated = std::env::temp_dir().join("netspeed-rs.log.1");
            let _ = std::fs::remove_file(&rotated);
            let _ = std::fs::rename(&path, &rotated);
        }
    }

    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(file, "{message}");
    }
}

/// 冷路径归还物理内存：把本进程里已经不再访问的页面交还给系统。
///
/// 只该在「重型操作收尾」时调用：截图编辑窗关闭、录屏封装完成、OCR 识别结束。
/// **绝不能放进渲染循环、钩子回调、Timer 或动画帧里** —— 热路径上修剪会把马上要用的
/// 页面换出去，再访问就是页错误，表现就是掉帧、掉手感。
pub fn trim_working_set() {
    // 连着收尾好几次（连拍几张图 / 连着识别）没必要反复修剪，1 秒内只做一次
    static LAST_TRIM_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0);
    let last = LAST_TRIM_MS.load(std::sync::atomic::Ordering::Relaxed);
    if now.saturating_sub(last) < 1_000 {
        return;
    }
    if LAST_TRIM_MS
        .compare_exchange(
            last,
            now,
            std::sync::atomic::Ordering::Relaxed,
            std::sync::atomic::Ordering::Relaxed,
        )
        .is_err()
    {
        return;
    }

    // (SIZE_T)-1 / (SIZE_T)-1 是「让内存管理器自己看着收」，等价于 EmptyWorkingSet：
    // 未修改的页面进备用列表，进程的物理占用立刻降下来，下次访问再换回来
    unsafe {
        let _ok = SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
    }
}

/// 崩溃现场：GUI 程序挂掉时托盘图标直接消失，不落盘就完全查不到原因
fn install_panic_hook() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let location = info
            .location()
            .map(|location| format!("{}:{}", location.file(), location.line()))
            .unwrap_or_else(|| "?".to_string());
        let message = if let Some(text) = info.payload().downcast_ref::<&str>() {
            (*text).to_string()
        } else if let Some(text) = info.payload().downcast_ref::<String>() {
            text.clone()
        } else {
            "?".to_string()
        };
        debug_log(&format!("PANIC {location}: {message}"));
        default(info);
    }));
}

fn scale_for_dpi(value: i32) -> i32 {
    let dpi = unsafe {
        let screen = GetDC(std::ptr::null_mut());
        let dpi = GetDeviceCaps(screen, 88) as u32; // LOGPIXELSX
        ReleaseDC(std::ptr::null_mut(), screen);
        dpi.max(96)
    };
    panel::scale(dpi, value)
}

/// 面板所在显示器上的任务栏。
///
/// 主屏是 `Shell_TrayWnd`，副屏是各自的 `Shell_SecondaryTrayWnd`——以前一律拿主任务栏，
/// 面板拖到副屏后位置会按主屏的托盘算，跑偏。
pub(crate) fn taskbar_for(hwnd: HWND) -> HWND {
    unsafe {
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let primary = FindWindowW(wide("Shell_TrayWnd").as_ptr(), std::ptr::null());
        if !primary.is_null() && MonitorFromWindow(primary, MONITOR_DEFAULTTONEAREST) == monitor {
            return primary;
        }

        let mut query = TaskbarQuery {
            monitor,
            found: std::ptr::null_mut(),
        };
        EnumWindows(Some(find_taskbar), &mut query as *mut TaskbarQuery as isize);
        if query.found.is_null() {
            primary
        } else {
            query.found
        }
    }
}

struct TaskbarQuery {
    monitor: HMONITOR,
    found: HWND,
}

unsafe extern "system" fn find_taskbar(hwnd: HWND, lparam: LPARAM) -> i32 {
    let query = &mut *(lparam as *mut TaskbarQuery);
    let mut class = [0u16; 64];
    let length = GetClassNameW(hwnd, class.as_mut_ptr(), class.len() as i32);
    let name = String::from_utf16_lossy(&class[..length.max(0) as usize]);
    if name != "Shell_TrayWnd" && name != "Shell_SecondaryTrayWnd" {
        return 1;
    }
    if MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) != query.monitor {
        return 1;
    }
    query.found = hwnd;
    0
}

/// 鼠标所在显示器的可用区域：多屏时窗口开在用户正在用的那块屏上
pub(crate) fn work_area() -> RECT {
    unsafe {
        let mut cursor = POINT { x: 0, y: 0 };
        GetCursorPos(&mut cursor);
        work_area_at(cursor)
    }
}

/// 某个点所在显示器的可用区域
pub(crate) fn work_area_at(point: POINT) -> RECT {
    unsafe {
        let monitor = MonitorFromPoint(point, MONITOR_DEFAULTTONEAREST);

        let mut info: MONITORINFO = std::mem::zeroed();
        info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        if GetMonitorInfoW(monitor, &mut info) != 0 {
            return info.rcWork;
        }

        let mut work = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        SystemParametersInfoW(SPI_GETWORKAREA, 0, &mut work as *mut _ as *mut _, 0);
        work
    }
}

/// 某块显示器当前的 DPI（per-monitor 生效值；失败就按 96 算）
pub(crate) fn dpi_for_monitor(monitor: HMONITOR) -> u32 {
    use windows_sys::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};

    unsafe {
        let mut x = 96_u32;
        let mut y = 96_u32;
        if GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut x, &mut y) == 0 {
            x.max(96)
        } else {
            96
        }
    }
}

/// 鼠标所在显示器的缩放（1.0 = 100%）
pub(crate) fn cursor_scale() -> f32 {
    unsafe {
        let mut cursor = POINT { x: 0, y: 0 };
        GetCursorPos(&mut cursor);
        let monitor = MonitorFromPoint(cursor, MONITOR_DEFAULTTONEAREST);
        dpi_for_monitor(monitor) as f32 / 96.0
    }
}

/// 屏幕坐标附近那块屏的缩放（气泡/菜单贴着面板或鼠标出现时用）
pub(crate) fn scale_at(point: POINT) -> f32 {
    unsafe {
        let monitor = MonitorFromPoint(point, MONITOR_DEFAULTTONEAREST);
        dpi_for_monitor(monitor) as f32 / 96.0
    }
}


/// 按新 DPI 重排面板：字体、尺寸、缓冲区全部重建，位置尽量不动。
/// `dpi == 0` 表示「回到这块屏真正的 DPI」（测试通道用）。
fn apply_dpi(hwnd: HWND, dpi: u32, suggested: *const RECT) {
    unsafe {
        let dpi = if dpi == 0 {
            crate::dpi_for_window(hwnd)
        } else {
            dpi
        };

        if let Some(panel) = panel_mut(hwnd) {
            panel.set_dpi(dpi.max(96));
            let width = panel.desired_width();
            let height = panel.height();

            // 建议矩形给了就用它定位（跨屏拖过来时正好落在边界内），
            // 没给就保持原来的左上角——尺寸一定要按新 DPI 重设，不然字和框对不上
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

            SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                left,
                top,
                width,
                height,
                SWP_NOACTIVATE | SWP_NOOWNERZORDER,
            );
        }
        InvalidateRect(hwnd, std::ptr::null(), 0);
    }
}

/// 顶层置顶窗口不用改 z 序，这里只负责跟随任务栏位置（任务栏可能移动/改尺寸）。
fn keep_on_top(hwnd: HWND) {
    // 每 500ms 的 tick 都会进来：完整的 FindWindow + 两次 GetWindowRect 不必这么勤，
    // 2 秒对一次就够跟上任务栏移动/DPI 变化
    if !place_due() {
        return;
    }

    unsafe {
        // 没手动拖过（PanelX = -1）才跟着托盘自动对齐；拖过之后只做 TOPMOST
        let saved_x = panel_mut(hwnd).map(|panel| panel.settings.panel_x).unwrap_or(-1);

        if saved_x < 0 {
            let taskbar = taskbar_for(hwnd);
            if taskbar.is_null() {
                return;
            }

            let mut bar = RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            GetWindowRect(taskbar, &mut bar);

            let mut rect = RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            GetWindowRect(hwnd, &mut rect);
            let width = rect.right - rect.left;
            let height = rect.bottom - rect.top;

            let tray = FindWindowExW(
                taskbar,
                std::ptr::null_mut(),
                wide("TrayNotifyWnd").as_ptr(),
                std::ptr::null(),
            );
            let gap = scale_for_dpi(8);

            let mut tray_rect = RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            if !tray.is_null() {
                GetWindowRect(tray, &mut tray_rect);
            }

            // 竖排任务栏（Win10 侧边）：面板是横条，塞不进 48px 宽的竖栏，
            // 就贴在栏的外侧、纵向对齐托盘——总比被夹回栏里盖住图标强
            let vertical = (bar.bottom - bar.top) > (bar.right - bar.left) * 2;
            let (left, top) = if vertical {
                let work = work_area_at(POINT {
                    x: bar.left,
                    y: bar.top,
                });
                let on_left = bar.left <= work.left + 2;
                let left = if on_left {
                    bar.right + gap
                } else {
                    bar.left - width - gap
                };
                let center = if !tray.is_null() {
                    (tray_rect.top + tray_rect.bottom) / 2
                } else {
                    (bar.top + bar.bottom) / 2
                };
                let top = (center - height / 2).clamp(work.top, (work.bottom - height).max(work.top));
                (left.clamp(work.left, (work.right - width).max(work.left)), top)
            } else {
                let left = if !tray.is_null() {
                    tray_rect.left - width - gap
                } else {
                    bar.right - width - scale_for_dpi(220)
                };
                let top = panel_top(bar.top, bar.bottom - bar.top, height);
                (
                    left.max(bar.left),
                    top.max(bar.top),
                )
            };

            if rect.left != left || rect.top != top {
                SetWindowPos(
                    hwnd,
                    HWND_TOPMOST,
                    left,
                    top,
                    width,
                    height,
                    SWP_NOACTIVATE | SWP_NOOWNERZORDER,
                );
                return;
            }
        }

        // 只要还是 TOPMOST 就别再动：对「owner 是任务栏」的窗口调 SetWindowPos(HWND_TOPMOST)
        // 会连 owner 一起提前——表现就是网速一跳，任务栏闪到最前面。
        // 真丢了置顶（全屏程序退出之类）才补一次，而且带上 SWP_NOOWNERZORDER。
        if !is_topmost(hwnd) {
            SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
            );
        }
    }
}

/// 窗口现在是不是置顶（WS_EX_TOPMOST）
fn is_topmost(hwnd: HWND) -> bool {
    unsafe {
        let style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        style & WS_EX_TOPMOST != 0
    }
}

/// 面板必须紧贴在任务栏上面。
///
/// `owner = 任务栏` 理论上保证「拥有窗口永远排在 owner 之上」，但任务栏被系统/Explorer
/// 重新提前时（切全屏、显示/隐藏任务栏、任务栏自己的置顶轮询、分辨率变化），面板可能
/// 落到它后面被整块盖住——用户看到的就是「面板不见了，鼠标划过任务栏才又冒出来」。
///
/// 平时一拍都不动（`SetWindowPos` 会牵动 owner，能少一次是一次）；真检测到被盖住了，
/// 才把面板提到置顶层最前面。带 `SWP_NOOWNERZORDER`：只抬面板，不把任务栏一起顶到最前
/// （那样全屏游戏里任务栏会闪）。
fn keep_above_taskbar(hwnd: HWND) {
    unsafe {
        let taskbar = TASKBAR;
        if taskbar.is_null() || IsWindow(taskbar) == 0 {
            return;
        }
        if !taskbar_covers(hwnd, taskbar) {
            return;
        }
        // 只有真被盖住才走到这里：记一笔现场（排查「面板不见了」就看这几行）
        diag_state("covered", hwnd);
        SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
        );
        diag_state("recovered", hwnd);
    }
}

/// 任务栏是不是压在面板上面。
///
/// 从面板往上走 z 序（GW_HWNDPREV 是更靠前的窗口）：先碰到任务栏就是被盖了；
/// 碰到第一个非置顶窗口就说明已经走出置顶层——任务栏也是置顶的，不可能更靠后。
fn taskbar_covers(hwnd: HWND, taskbar: HWND) -> bool {
    unsafe {
        let mut previous = GetWindow(hwnd, GW_HWNDPREV);
        for _ in 0..256 {
            if previous.is_null() {
                return false;
            }
            if previous == taskbar {
                return true;
            }
            if !is_topmost(previous) {
                return false;
            }
            previous = GetWindow(previous, GW_HWNDPREV);
        }
        false
    }
}

/// 记一行面板当前的显示状态：排查「面板不见了 / 被盖住」时一条日志就够定位。
///
/// 只在显示状态真的变了的时候调用（tick 里拿状态跟上一拍比），平时不写日志。
pub(crate) fn diag_state(tag: &str, hwnd: HWND) {
    unsafe {
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        GetWindowRect(hwnd, &mut rect);
        let point = POINT {
            x: (rect.left + rect.right) / 2,
            y: (rect.top + rect.bottom) / 2,
        };
        let under = WindowFromPoint(point);
        let mut name = [0u16; 96];
        let length = GetClassNameW(under, name.as_mut_ptr(), name.len() as i32);
        let under_name = String::from_utf16_lossy(&name[..length.max(0) as usize]);
        let previous = GetWindow(hwnd, GW_HWNDPREV);
        let mut above = [0u16; 96];
        let above_length = GetClassNameW(previous, above.as_mut_ptr(), above.len() as i32);
        // DWM 有没有把窗口「cloak」掉（虚拟桌面切换、系统遮罩时会），
        // 这种时候 IsWindowVisible 还是 true，但屏幕上什么都没有
        let mut cloaked: u32 = 0;
        windows_sys::Win32::Graphics::Dwm::DwmGetWindowAttribute(
            hwnd,
            14, // DWMWA_CLOAKED
            &mut cloaked as *mut u32 as *mut _,
            std::mem::size_of::<u32>() as u32,
        );
        debug_log(&format!(
            "{tag} visible={} topmost={} cloaked={cloaked} rect=({},{},{},{}) under={} above={} taskbar_visible={} covered={}",
            IsWindowVisible(hwnd),
            is_topmost(hwnd),
            rect.left,
            rect.top,
            rect.right,
            rect.bottom,
            under_name,
            String::from_utf16_lossy(&above[..above_length.max(0) as usize]),
            IsWindowVisible(TASKBAR),
            taskbar_covers(hwnd, TASKBAR),
        ));
    }
}

/// 已经在跑的面板窗口（没有就返回空）
fn existing_panel() -> HWND {
    unsafe {
        let mut found: HWND = std::ptr::null_mut();
        EnumWindows(Some(find_panel), &mut found as *mut HWND as isize);
        found
    }
}

/// 有第二个实例启动时：找到已经在跑的面板，让它自己亮一下。
///
/// 单实例互斥体挡住重复启动是对的，但以前是静默 `return`——用户双击
/// 快捷方式什么都没发生，会以为程序坏了。
fn reveal_existing() {
    unsafe {
        let found = existing_panel();
        if found.is_null() {
            return;
        }
        // 允许前台化：这是用户主动双击触发的，Windows 会放行
        AllowSetForegroundWindow(0xFFFF_FFFF);
        PostMessageW(found, WM_APP_REVEAL, 0, 0);

        // `netspeed --history` / `--settings` 在已经跑着的时候也要能打开对应窗口，
        // 否则用户从快捷方式带参数启动会什么反应都没有
        for arg in std::env::args() {
            let id = match arg.as_str() {
                "--history" => ID_HISTORY,
                "--settings" => ID_SETTINGS,
                _ => continue,
            };
            PostMessageW(found, menu::WM_APP_MENU_PICK, id, 0);
            break;
        }
    }
}

unsafe extern "system" fn find_panel(hwnd: HWND, lparam: LPARAM) -> i32 {
    let mut class = [0u16; 64];
    let length = GetClassNameW(hwnd, class.as_mut_ptr(), class.len() as i32);
    let name = String::from_utf16_lossy(&class[..length.max(0) as usize]);
    if name == CLASS_NAME {
        *(lparam as *mut HWND) = hwnd;
        return 0;
    }
    1
}

/// 是否到了重新定位面板的时间（2 秒一次）
fn place_due() -> bool {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::OnceLock;

    static START: OnceLock<std::time::Instant> = OnceLock::new();
    static LAST: AtomicU64 = AtomicU64::new(u64::MAX);

    let start = START.get_or_init(std::time::Instant::now);
    let now = start.elapsed().as_millis() as u64;
    let last = LAST.load(Ordering::Relaxed);
    if last != u64::MAX && now.saturating_sub(last) < 2000 {
        return false;
    }

    LAST.store(now, Ordering::Relaxed);
    true
}

/// 面板在任务栏里的纵向位置。
///
/// 面板高度通常就等于任务栏高度，这时必须贴着 bar.top，不能居中——
/// 差 1~2px 就会「浮」在任务栏上下，看起来就不像嵌进去了。
fn panel_top(bar_top: i32, bar_height: i32, height: i32) -> i32 {
    if height >= bar_height - 1 {
        bar_top
    } else {
        bar_top + (bar_height - height) / 2
    }
}

fn position_panel(hwnd: HWND, taskbar: HWND, width: i32, height: i32) {
    unsafe {
        let mut bar = RECT { left: 0, top: 0, right: 0, bottom: 0 };
        GetWindowRect(taskbar, &mut bar);

        let tray = FindWindowExW(
            taskbar,
            std::ptr::null_mut(),
            wide("TrayNotifyWnd").as_ptr(),
            std::ptr::null(),
        );

        let gap = scale_for_dpi(8);
        let default_left = if !tray.is_null() {
            let mut tray_rect = RECT { left: 0, top: 0, right: 0, bottom: 0 };
            GetWindowRect(tray, &mut tray_rect);
            tray_rect.left - width - gap
        } else {
            bar.right - width - scale_for_dpi(220)
        };

        let default_top = panel_top(bar.top, bar.bottom - bar.top, height);

        // 用户拖过就按拖到的位置摆（PanelX / PanelY，-1 = 自动）
        let (saved_x, saved_y) = panel_mut(hwnd)
            .map(|panel| (panel.settings.panel_x, panel.settings.panel_y))
            .unwrap_or((-1, -1));

        let left = if saved_x >= 0 { saved_x } else { default_left };
        let top = if saved_y >= 0 { saved_y } else { default_top };

        // 夹在任务栏范围内，别拖到屏幕外找不回来
        let left = left.clamp(bar.left, (bar.right - width).max(bar.left));
        let top = top.clamp(bar.top, (bar.bottom - height).max(bar.top));

        SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            left,
            top,
            width,
            height,
            SWP_NOACTIVATE | SWP_NOOWNERZORDER,
        );
    }
}

/// 已知的远程控制客户端进程名（小写、去掉 .exe）。
///
/// 前台是这些窗口时，本机只是「控制端」：快捷键会被远控软件同时转发给被控端，
/// 两边都注册了全局热键就会两台机器一起弹截图。这里让控制端自己不触发，
/// 由被控端（前台不是远控窗口）去截图。
const REMOTE_CLIENTS: [&str; 11] = [
    "gameviewer", // 网易 UU 远程
    "uuremote",   // UU 远程的新版 exe 名
    "todesk",
    "sunloginclient", // 向日葵
    "anydesk",
    "teamviewer",
    "teamviewer_service",
    "rustdesk",
    "parsecd", // Parsec
    "mstsc",   // Windows 远程桌面
    "moonlight",
];

#[cfg(test)]
fn is_remote_client_exe(path: &str) -> bool {
    REMOTE_CLIENTS.contains(&exe_stem(path).as_str())
}

/// 前台窗口所属进程的 exe 名（小写、不含 `.exe`）。取不到返回 None。
///
/// 远控识别和剪贴板「跳过密码管理器」都用它——判断依据只有进程名，
/// 不碰窗口标题、不读任何内容。
pub(crate) fn foreground_exe_stem() -> Option<String> {
    foreground_exe_path().map(|path| exe_stem(&path))
}

/// 前台窗口所属进程的完整 exe 路径（剪贴板要拿它取图标）
pub(crate) fn foreground_exe_path() -> Option<String> {
    unsafe {
        let foreground = GetForegroundWindow();
        if foreground.is_null() {
            return None;
        }
        let mut pid = 0_u32;
        GetWindowThreadProcessId(foreground, &mut pid);
        if pid == 0 {
            return None;
        }
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return None;
        }
        let mut buffer = [0u16; 1024];
        let mut size = buffer.len() as u32;
        let ok = QueryFullProcessImageNameW(handle, 0, buffer.as_mut_ptr(), &mut size);
        CloseHandle(handle);
        if ok == 0 {
            return None;
        }
        Some(String::from_utf16_lossy(&buffer[..size as usize]))
    }
}

fn exe_stem(path: &str) -> String {
    let name = path.rsplit(['\\', '/']).next().unwrap_or("").to_ascii_lowercase();
    name.strip_suffix(".exe").unwrap_or(&name).to_string()
}

/// 当前前台窗口是不是远程控制软件（UU 远程 / ToDesk / 向日葵…）。
fn foreground_is_remote_client() -> bool {
    foreground_exe_stem()
        .map(|name| REMOTE_CLIENTS.contains(&name.as_str()))
        .unwrap_or(false)
}

/// 前台是不是一块屏上的真全屏窗口（游戏/视频）。
///
/// 只在它和 `panel` 在**同一块屏**时才算数：主屏打游戏不该把副屏任务栏上的
/// 面板一起藏掉。
fn fullscreen_foreground(panel: HWND) -> bool {
    unsafe {
        let foreground = GetForegroundWindow();
        if foreground.is_null() {
            return false;
        }

        let mut class = [0u16; 96];
        let length = GetClassNameW(foreground, class.as_mut_ptr(), class.len() as i32);
        let name = String::from_utf16_lossy(&class[..length.max(0) as usize]);
        if name == "Shell_TrayWnd"
            || name == "Shell_SecondaryTrayWnd"
            || name == "Progman"
            || name == "WorkerW"
        {
            return false;
        }

        // 有 owner 的窗口是对话框/弹出菜单，不算全屏
        if !GetWindow(foreground, GW_OWNER).is_null() {
            return false;
        }

        let mut rect = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        if GetWindowRect(foreground, &mut rect) == 0 {
            return false;
        }

        let monitor = MonitorFromWindow(foreground, MONITOR_DEFAULTTONEAREST);
        if monitor.is_null() {
            return false;
        }

        // 全屏窗口和面板不在同一块屏：不藏
        if monitor != MonitorFromWindow(panel, MONITOR_DEFAULTTONEAREST) {
            return false;
        }

        let mut info: MONITORINFO = std::mem::zeroed();
        info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        if GetMonitorInfoW(monitor, &mut info) == 0 {
            return false;
        }

        rect.left <= info.rcMonitor.left
            && rect.top <= info.rcMonitor.top
            && rect.right >= info.rcMonitor.right
            && rect.bottom >= info.rcMonitor.bottom
    }
}

/// 全屏程序（游戏/视频）在前台，或者面板自己被藏起来了：这会儿不用采样。
///
/// 面板自己（网卡计数）在 `WM_APP_TICK` 里已经直接返回了；提权助手每秒钟
/// 也问一次这个函数，`true` 就把 ETW provider 关掉——内核不再为每个包产事件，
/// 全屏打游戏时不会因为「记网速」白白吃掉 CPU。
pub fn panel_detection_paused() -> bool {
    unsafe {
        let panel = FindWindowW(wide("NetSpeedTaskbarRs.Panel").as_ptr(), std::ptr::null());
        // 面板还没建好（或正在退出）：别自作主张停
        panel_detection_paused_for(panel)
    }
}

/// 同 `panel_detection_paused`，但直接拿面板句柄（面板自己的 tick 用它）
pub fn panel_detection_paused_for(panel: HWND) -> bool {
    if panel.is_null() {
        return false;
    }
    unsafe { IsWindowVisible(panel) == 0 || fullscreen_foreground(panel) }
}

/// 采样节拍（毫秒）：跟着设置里的刷新间隔走，2 秒档就不用每 500ms 醒一次
static TICK_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(500);

pub(crate) fn set_tick_interval(ms: i32) {
    let ms = ms.clamp(50, 2000) as u64;
    TICK_MS.store(ms, std::sync::atomic::Ordering::Relaxed);
    // 从 2 秒调回 0.5 秒时，线程可能正睡 2 秒：叫醒它按新间隔重算
    let (lock, wake) = tick_wake();
    if let Ok(_guard) = lock.lock() {
        wake.notify_all();
    }
}

/// 周期刷新：后台线程每 500ms 投递一次 WM_APP_TICK。
/// （本进程 SetTimer/WM_TIMER 实测完全收不到，改用线程投递最稳。）
fn start_ticker(hwnd: HWND) {
    let handle = hwnd as usize;
    std::thread::spawn(move || {
        // 采样节拍跟着 RefreshMs 走；指示条动画在跑时按 ~60fps 推帧。
        // （本进程 SetTimer/WM_TIMER 实测完全收不到，只能靠线程投递。）
        //
        // 空闲时直接等到下一个采样点（以前固定每 50ms 醒一次，
        // 一天白醒 170 万次，笔记本上纯属浪费电）。有动画要启动时
        // request_anim 会 notify 立刻把它叫醒。
        let (lock, wake) = tick_wake();
        let mut last_tick = std::time::Instant::now();
        loop {
            let animating = ANIM_ACTIVE.load(std::sync::atomic::Ordering::Relaxed);
            let interval = std::time::Duration::from_millis(
                TICK_MS.load(std::sync::atomic::Ordering::Relaxed).max(50),
            );
            let timeout = if animating {
                std::time::Duration::from_millis(16)
            } else {
                interval
                    .saturating_sub(last_tick.elapsed())
                    .max(std::time::Duration::from_millis(20))
            };

            if let Ok(guard) = lock.lock() {
                let _ = wake.wait_timeout(guard, timeout);
            }

            unsafe {
                let target = handle as HWND;
                if IsWindow(target) == 0 {
                    break;
                }
                let animating = ANIM_ACTIVE.load(std::sync::atomic::Ordering::Relaxed);
                if animating && PostMessageW(target, WM_APP_ANIM, 0, 0) == 0 {
                    break;
                }
                let interval = std::time::Duration::from_millis(
                    TICK_MS.load(std::sync::atomic::Ordering::Relaxed).max(50),
                );
                if last_tick.elapsed() >= interval {
                    last_tick = std::time::Instant::now();
                    if PostMessageW(target, WM_APP_TICK, 0, 0) == 0 {
                        break;
                    }
                }
            }
        }
    });
}
unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_CREATE => {
            let settings = Settings::load();
            let netproc_enabled = settings.netproc_enabled;
            let stats_enabled = settings.stats_enabled;
            let panel = Box::new(Panel::new(hwnd, settings));
            let ptr = Box::into_raw(panel);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, ptr as isize);
            // 设置里开着「进程明细」才去提权拉助手（关着完全不碰 ETW / 不弹 UAC）
            netproc::init(netproc_enabled);
            // 设置里开着「活动统计」才起采集线程（关着不建库、不碰 Raw Input）
            stats_sync(stats_enabled);
            PostMessageW(hwnd, WM_APP_TICK, 0, 0);
            diag_state("created", hwnd);
            0
        }
        // 面板被藏 / 被显示（自己 ShowWindow、切全屏、Explorer 重启…）
        WM_SHOWWINDOW => {
            debug_log(&format!("WM_SHOWWINDOW show={} reason={}", wparam, lparam));
            if wparam != 0 {
                // 重新显示时不一定还压在任务栏上面，顺手补一次
                keep_above_taskbar(hwnd);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        // 面板被拖到另一块显示器 / 那块屏的缩放被改了
        WM_DPICHANGED => {
            apply_dpi(hwnd, ((wparam >> 16) & 0xFFFF) as u32, lparam as *const RECT);
            0
        }
        // 测试通道：和 WM_DPICHANGED 走同一段逻辑
        WM_APP_DPI_TEST => {
            apply_dpi(hwnd, (wparam & 0xFFFF) as u32, std::ptr::null());
            0
        }
        // 测试通道：把面板压到任务栏下面，验证下一拍能自己抬回来
        WM_APP_COVER_TEST => {
            unsafe {
                SetWindowPos(
                    hwnd,
                    TASKBAR,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
                );
            }
            diag_state("cover-test", hwnd);
            0
        }
        // 分辨率 / 显示器布局变了：重新贴回任务栏
        WM_DISPLAYCHANGE => {
            keep_on_top(hwnd);
            InvalidateRect(hwnd, std::ptr::null(), 0);
            0
        }
        WM_APP_TICK => {
            // Explorer 重启后我们的窗口会跟着销毁，这时直接退出进程，
            // 否则会留下「没有窗口但占着互斥体」的僵尸进程，导致再也打不开。
            if !TASKBAR.is_null() && IsWindow(TASKBAR) == 0 {
                debug_log("tick: 任务栏没了（Explorer 重启），面板退出");
                std::process::exit(0);
            }

            // 全屏程序（游戏/视频）在前台：先把自己藏起来，然后这一拍什么都不做。
            // 顺序很关键——以前是先 keep_on_top 再判全屏，全屏里那一手 SetWindowPos
            // 会把 owner（任务栏）顶到全屏画面前面，看起来就是任务栏隔一秒闪一下。
            let fullscreen = fullscreen_foreground(hwnd);
            let visible = IsWindowVisible(hwnd) != 0;
            // 面板/助手都靠这个状态决定「要不要继续采」：全屏或自己藏着时一起停
            netproc::note_paused(fullscreen || !visible);
            if fullscreen {
                if visible {
                    ShowWindow(hwnd, SW_HIDE);
                }
                hint::hide();
                return 0;
            }

            keep_on_top(hwnd);
            // 任务栏被系统/Explorer 提前时会把面板盖住，这里补回 owner 正上方
            keep_above_taskbar(hwnd);

            // 截图/编辑过程中不要把自己弹出来盖住遮罩
            if !shot::active() && !visible && !HIDDEN_BY_USER {
                ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            }

            // 状态变了就记一行：面板「自己不见了 / 被任务栏盖住 / 掉了置顶」
            // 都能在日志里对上时间点（平时状态不变，不写盘）
            let state = (
                IsWindowVisible(hwnd) != 0,
                is_topmost(hwnd),
                taskbar_covers(hwnd, TASKBAR),
                fullscreen,
            );
            if state != LAST_STATE {
                LAST_STATE = state;
                diag_state("tick", hwnd);
            }

            if let Some(panel) = panel_mut(hwnd) {
                panel.tick();
                let tip = panel.tip_text();
                // NIM_MODIFY 只在文字变了才发，否则托盘会频繁闪烁
                let changed = LAST_TIP.with(|cell| {
                    let mut value = cell.borrow_mut();
                    if *value == tip {
                        false
                    } else {
                        *value = tip.clone();
                        true
                    }
                });
                if changed {
                    update_tray(hwnd, &tip);
                }
            }

            // 悬浮说明开着（或鼠标还停在面板上）就顺手刷一下数值：不动鼠标也能看到最新值；
            // 中间某一秒数据变空把气泡收掉了，下一帧也能自己回来
            if hint::visible() || cursor_over_panel(hwnd) {
                update_hover_hint(hwnd);
            }
            0
        }
        WM_APP_REVEAL => {
            // 第二个实例被启动：把面板亮出来（用户双击了图标总得有点反应）
            HIDDEN_BY_USER = false;
            ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            keep_on_top(hwnd);
            if let Some(panel) = panel_mut(hwnd) {
                panel.tick();
            }
            SetForegroundWindow(hwnd);
            hint::hide();
            0
        }
        WM_APP_TRAY => {
            let event = (lparam as u32) & 0xFFFF;
            match event {
                WM_LBUTTONUP => {
                    if HIDDEN_BY_USER {
                        // 面板被手动隐藏时，左键直接唤回（不然左键只弹菜单，永远点不回来）
                        HIDDEN_BY_USER = false;
                        ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                        keep_on_top(hwnd);
                        if let Some(panel) = panel_mut(hwnd) {
                            panel.tick();
                        }
                    } else {
                        show_menu(hwnd);
                    }
                }
                WM_RBUTTONUP => show_menu(hwnd),
                WM_LBUTTONDBLCLK => {
                    HIDDEN_BY_USER = false;
                    ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                    keep_on_top(hwnd);
                    if let Some(panel) = panel_mut(hwnd) {
                        panel.tick();
                    }
                }
                _ => {}
            }
            0
        }
        WM_PAINT => {
            if let Some(panel) = panel_mut(hwnd) {
                panel.paint();
            }
            // 面板是分层窗口，内容用 UpdateLayeredWindow 直接提交，不需要 BeginPaint。
            // 但更新区必须自己清掉：不清的话 WM_PAINT 会一直重发（面板又是 TOPMOST，
            // 每次都排在前面），同线程的其它窗口就拿不到 WM_PAINT ——
            // 截图编辑器里拖箭头/马赛克卡顿就是这么来的。
            windows_sys::Win32::Graphics::Gdi::ValidateRect(hwnd, std::ptr::null());
            0
        }
        WM_PRINTCLIENT => {
            if let Some(panel) = panel_mut(hwnd) {
                panel.render(wparam as windows_sys::Win32::Graphics::Gdi::HDC);
            }
            0
        }
        // 系统主题 / 任务栏外观变了：让它重新采样底色（平时不每 2 秒重采，免得颜色自己抖）
        WM_SETTINGCHANGE => {
            if let Some(panel) = panel_mut(hwnd) {
                panel.forget_background();
            }
            InvalidateRect(hwnd, std::ptr::null(), 0);
            0
        }
        // DWM 重启 / 主题切换：桌面合成从头来过，分层窗口得把画面重新交一遍，
        // 不然这一层就空着（看起来就是「面板不见了」，直到下一次数据变化才画回来）
        WM_DWMCOMPOSITIONCHANGED | WM_THEMECHANGED => {
            debug_log(&format!("WM 0x{msg:04X}: 重新提交面板画面"));
            if let Some(panel) = panel_mut(hwnd) {
                panel.forget_background();
            }
            InvalidateRect(hwnd, std::ptr::null(), 0);
            0
        }
        WM_LBUTTONDOWN => {
            hint::hide();
            // 拖面板挪位置：按下先记起点，移动超过 3px 才算拖动，否则松手还是切视图
            let mut cursor = POINT { x: 0, y: 0 };
            GetCursorPos(&mut cursor);
            let mut rect = RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            GetWindowRect(hwnd, &mut rect);
            DRAG_FROM = cursor;
            DRAG_WINDOW = (rect.left, rect.top);
            DRAG_MOVED = false;
            DRAG_ACTIVE = true;
            SetCapture(hwnd);
            0
        }
        WM_MOUSEMOVE => {
            // 鼠标停在底部指示条上 → 弹个说明
            if !DRAG_ACTIVE {
                track_mouse_leave(hwnd);
                update_hover_hint(hwnd);
                // 顺手补一帧（节流）：万一面板这一层的画面被系统丢了
                // （DWM 重启、显示器休眠回来、切分辨率），鼠标碰一下就能画回来
                if let Some(panel) = panel_mut(hwnd) {
                    panel.request_paint();
                }
                return 0;
            }
            update_hover_hint(hwnd);
            let mut cursor = POINT { x: 0, y: 0 };
            GetCursorPos(&mut cursor);
            let dx = cursor.x - DRAG_FROM.x;
            let dy = cursor.y - DRAG_FROM.y;
            if !DRAG_MOVED && dx.abs() + dy.abs() < 3 {
                return 0;
            }
            DRAG_MOVED = true;
            SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                DRAG_WINDOW.0 + dx,
                DRAG_WINDOW.1 + dy,
                0,
                0,
                SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
            );
            0
        }
        WM_LBUTTONUP => {
            ReleaseCapture();
            let moved = {
                // 单线程 UI，直接读+清标志；以前写 &mut DRAG_ACTIVE 属于可变静态引用
                let active = DRAG_ACTIVE;
                DRAG_ACTIVE = false;
                active && DRAG_MOVED
            };
            if moved {
                // 记住拖到的位置（夹在任务栏里），下次启动还在这儿
                let mut rect = RECT {
                    left: 0,
                    top: 0,
                    right: 0,
                    bottom: 0,
                };
                GetWindowRect(hwnd, &mut rect);
                let taskbar = taskbar_for(hwnd);
                let mut bar = RECT {
                    left: 0,
                    top: 0,
                    right: 0,
                    bottom: 0,
                };
                if !taskbar.is_null() {
                    GetWindowRect(taskbar, &mut bar);
                }
                if let Some(panel) = panel_mut(hwnd) {
                    let width = rect.right - rect.left;
                    let height = rect.bottom - rect.top;
                    // 竖排任务栏装不下横条面板：拖到侧边栏时按整块工作区夹，
                    // 而不是夹进那条 48px 宽的竖栏
                    let vertical = (bar.bottom - bar.top) > (bar.right - bar.left) * 2;
                    let area = if vertical {
                        work_area_at(POINT {
                            x: bar.left,
                            y: bar.top,
                        })
                    } else {
                        bar
                    };
                    panel.settings.panel_x =
                        rect.left.clamp(area.left, (area.right - width).max(area.left));
                    panel.settings.panel_y =
                        rect.top.clamp(area.top, (area.bottom - height).max(area.top));
                    panel.settings.save();
                }
            } else if let Some(panel) = panel_mut(hwnd) {
                panel.cycle_view();
            }
            0
        }
        WM_MOUSELEAVE => {
            unsafe {
                TRACKING_LEAVE = false;
            }
            hint::hide();
            0
        }
        WM_RBUTTONDOWN => {
            hint::hide();
            PostMessageW(hwnd, WM_APP_SHOW_MENU, 0, 0);
            0
        }

        WM_APP_SHOW_MENU => {

            show_menu(hwnd);
            0
        }
        WM_APP_OCR_TARGET => {
            let index = (wparam as usize).min(settings_ui::TARGETS.len() - 1);
            let state = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut panel::Panel;
            if !state.is_null() {
                (*state).settings.translate_target = settings_ui::TARGETS[index].1.to_string();
                (*state).settings.save();
            }
            0
        }
        WM_APP_TRANSLATE_OCR => {
            let pointer = wparam as *mut String;
            if !pointer.is_null() {
                let source = Box::from_raw(pointer);
                ocr_ui::open_pending(&source);
            }
            0
        }
        WM_APP_TRANSLATE_READY => {
            let pointer = wparam as *mut translate::TranslateOutcome;
            if !pointer.is_null() {
                let outcome = Box::from_raw(pointer);
                // 原文和译文分开给：结果窗自己按「逐句 / 整段」排；
                // 窗口通常已经由 WM_APP_TRANSLATE_OCR 开出来了，这里只把译文填进去
                ocr_ui::update_translation(
                    &outcome.source,
                    &outcome.translated,
                    outcome.pairs.clone(),
                    outcome.error.as_deref(),
                );
            }
            0
        }
        WM_APP_ANIM => {
            let mut keep = false;
            if let Some(panel) = panel_mut(hwnd) {
                keep = panel.animate();
            }
            if !keep {
                request_anim(false);
            }
            0
        }
        msg if msg == menu::WM_APP_MENU_PICK => {
            menu::release();
            handle_command(hwnd, wparam);
            0
        }
        WM_APP_SHOT_FIRE => {
            shot::begin(hwnd);
            0
        }
        // 剪贴板变化：收一条进历史（功能关着时下面自己会直接返回）
        0x031D => {
            clip_ui::on_clipboard_update();
            0
        }
        WM_APP_PRESENTER_TOGGLE => {
            presenter::toggle();
            0
        }
        WM_APP_PRESENTER_CLOSE => {
            presenter::close();
            0
        }
        WM_HOTKEY => {
            let settings = panel_mut(hwnd)
                .map(|panel| panel.settings.clone())
                .unwrap_or_default();
            // 本机前台是远控窗口（UU 远程 / ToDesk / 向日葵…）：说明它只是控制端，
            // 这次按键会被远控转发到被控端，让那边去截图，本机不要再弹一份。
            let controller = foreground_is_remote_client();
            match wparam as i32 {
                HOTKEY_SHOT if settings.shot_enabled && !controller => shot::request(hwnd),
                HOTKEY_SHOT_REPEAT if settings.shot_enabled && !controller => {
                    shot::request_repeat(hwnd)
                }
                HOTKEY_SCROLL if settings.shot_enabled && !controller => {
                    shot::request_scroll(hwnd)
                }
                HOTKEY_OCR if settings.ocr_enabled && !controller => shot::request_ocr(hwnd),
                HOTKEY_GIF if settings.gif_enabled && !controller => {
                    // 录着就停，没录就开始选区
                    if gifrec::is_recording() {
                        gifrec::stop();
                    } else {
                        shot::request_gif(
                            hwnd,
                            settings.gif_fps.max(0) as u32,
                            settings.gif_quality as u32,
                            settings.gif_seconds as u32,
                            settings.record_auto_zoom,
                        );
                    }
                }
                HOTKEY_CLIP if settings.clipboard_enabled && !controller => {
                    clip_ui::toggle(hwnd);
                }
                _ => {}
            }
            0
        }
        WM_APP_GIF_DONE => {
            let pointer = wparam as *mut gifrec::RecOutput;
            if !pointer.is_null() {
                let output = *Box::from_raw(pointer);
                // 1 = 复制到剪贴板（默认），2 = 另存为
                if lparam == 2 {
                    gifrec::save_and_notify(hwnd, output);
                } else {
                    gifrec::copy_to_clipboard(hwnd, output);
                }
            }
            0
        }
        WM_APP_SCROLL_DONE => {
            let pointer = wparam as *mut (shot::Bitmap, RECT);
            if !pointer.is_null() {
                let (bitmap, rect) = *Box::from_raw(pointer);
                shot::open_editor(hwnd, bitmap, (rect.left, rect.top, rect.right, rect.bottom));
            }
            0
        }
        WM_APP_OCR_READY => {
            let pointer = wparam as *mut ocr::OcrOutcome;
            if !pointer.is_null() {
                let outcome = Box::from_raw(pointer);
                ocr_ui::open(hwnd, &outcome.text, outcome.table.as_ref(), outcome.error.as_deref());
            }
            0
        }
        WM_DESTROY => {
            hint::hide();
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Panel;
            if !ptr.is_null() {
                drop(Box::from_raw(ptr));
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            }
            remove_tray(hwnd);
            // 窗口没了就退出整个进程（包括托盘/AI 线程），避免留下僵尸占着互斥体
            std::process::exit(0);
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn panel_mut(hwnd: HWND) -> Option<&'static mut Panel> {
    unsafe {
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Panel;
        ptr.as_mut()
    }
}

/// 登记 WM_MOUSELEAVE：鼠标移出面板时才能把悬浮说明收掉
fn track_mouse_leave(hwnd: HWND) {
    unsafe {
        if TRACKING_LEAVE {
            return;
        }
        let mut track = TRACKMOUSEEVENT {
            cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
            dwFlags: TME_LEAVE,
            hwndTrack: hwnd,
            dwHoverTime: 0,
        };
        if TrackMouseEvent(&mut track) != 0 {
            TRACKING_LEAVE = true;
        }
    }
}

/// 鼠标停在面板上时该显示什么：
///
/// * 底部指示条 → 这条指示条代表什么、现在多少；
/// * 网速视图的上传 / 下载行 → 当前速度 + 哪个进程用得最多。
fn update_hover_hint(hwnd: HWND) {
    let Some(panel) = panel_mut(hwnd) else {
        return;
    };
    if unsafe { HIDDEN_BY_USER } || unsafe { IsWindowVisible(hwnd) } == 0 {
        hint::hide();
        return;
    }

    let cursor = hint::cursor();
    let mut frame = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    unsafe { GetWindowRect(hwnd, &mut frame) };

    if let Some(zone) = panel.gauge_hot_rect() {
        if inside(&zone, cursor) {
            let text = panel.gauge_hint();
            unsafe { hint::show_text(frame, &text) };
            return;
        }
    }

    // 上面那行 = 上传，下面那行 = 下载。任何视图都生效：
    // 面板停在内存/温度/AI 视图时以前整块都没热区，鼠标划过去毫无反应
    // 进程明细没开就别在网速上弹浮窗：只报个速度没什么用，还挡着看
    if !panel.settings.netproc_enabled && !crate::netproc::mock() {
        hint::hide();
        return;
    }

    for (index, up) in [(0usize, true), (1usize, false)] {
        let Some(zone) = panel.row_hot_rect(index) else {
            continue;
        };
        if inside(&zone, cursor) {
            let card = panel.process_hint(up);
            if card.is_empty() {
                hint::hide();
                return;
            }
            unsafe { hint::show(frame, &card) };
            return;
        }
    }

    hint::hide();
}

fn inside(zone: &RECT, cursor: POINT) -> bool {
    cursor.x >= zone.left
        && cursor.x < zone.right
        && cursor.y >= zone.top
        && cursor.y < zone.bottom
}

/// 鼠标正下方是不是面板（菜单/设置窗盖在上面时，别再往面板上方弹气泡）
fn cursor_over_panel(hwnd: HWND) -> bool {
    unsafe { WindowFromPoint(hint::cursor()) == hwnd }
}

fn show_menu(hwnd: HWND) {
    hint::hide();
    let Some(panel) = panel_mut(hwnd) else {
        return;
    };

    let view = panel.view().to_string();
    let gauge = panel.gauge_source().to_string();
    let ai = panel.settings.ai_enabled;

    // 面板显示合并成一行：点一下切到下一个视图（和左键点面板一样）
    let view_label = match view.as_str() {
        "speed" => "面板显示：网速",
        "memory" => "面板显示：内存",
        "temperature" => "面板显示：温度",
        _ => "面板显示：AI 速度",
    };
    let mut rows = vec![menu::Entry::item(ID_VIEW_CYCLE, view_label)];
    rows.push(menu::Entry::separator());
    rows.push(menu::Entry::header("底部指示条"));
    rows.push(menu::Entry::radio(ID_GAUGE_MEMORY, "内存占用", gauge == "mem"));
    if ai {
        rows.push(menu::Entry::radio(ID_GAUGE_AI, "Token 速度", gauge == "ai"));
    }
    rows.push(menu::Entry::radio(ID_GAUGE_NONE, "关闭", gauge == "none"));
    rows.push(menu::Entry::separator());
    rows.push(menu::Entry::separator());
    rows.push(menu::Entry::item(ID_SETTINGS, "设置…"));
    rows.push(menu::Entry::item(ID_VIEWER, "用 NetSpeed 看图…"));
    rows.push(menu::Entry::item(ID_DIAG, "导出诊断信息…"));
    rows.push(menu::Entry::separator());
    if panel.settings.shot_enabled {
        rows.push(menu::Entry::hotkey(ID_SHOT, "截图…", panel.settings.shot_hotkey.clone()));
    }
    if panel.settings.ocr_enabled {
        rows.push(menu::Entry::hotkey(
            ID_OCR,
            "取字（OCR）…",
            panel.settings.ocr_hotkey.clone(),
        ));
    }

    if panel.settings.gif_enabled {
        rows.push(menu::Entry::hotkey(
            ID_GIF,
            if gifrec::is_recording() { "结束 MP4 录制" } else { "录制区域 MP4…" },
            panel.settings.gif_hotkey.clone(),
        ));
    }
    rows.push(menu::Entry::separator());
    rows.push(menu::Entry::item(ID_PANEL_SNAP, "吸附到任务栏"));
    rows.push(menu::Entry::item(ID_PANEL_HIDE, "隐藏面板"));
    rows.push(menu::Entry::item(ID_QUIT, "退出"));

    unsafe {
        menu::open(hwnd, rows);
    }
}

fn handle_command(hwnd: HWND, command: usize) {
    unsafe {
        let Some(panel) = panel_mut(hwnd) else {
            return;
        };

        match command {
            ID_VIEW_CYCLE => panel.cycle_view(),
            ID_SPEED => panel.set_view("speed"),
            ID_MEMORY => panel.set_view("memory"),
            ID_TEMPERATURE => panel.set_view("temperature"),
            ID_AI => panel.set_view("ai"),
            ID_GAUGE_MEMORY => panel.set_gauge("mem"),
            ID_GAUGE_AI => panel.set_gauge("ai"),
            ID_GAUGE_NONE => panel.set_gauge("none"),
            ID_SETTINGS => {
                let settings = panel.settings.clone();
                settings_ui::open(hwnd, &settings);
            }
            // `netspeed --history`：直接停在「用量历史」标签
            ID_HISTORY => {
                let settings = panel.settings.clone();
                settings_ui::open_at(hwnd, &settings, 2);
            }
            ID_SHOT => {
                shot::request(hwnd);
            }
            ID_DIAG => {
                diag::export(hwnd, Some(&panel));
            }
            ID_VIEWER => {
                open_viewer_dialog(hwnd);
            }
            ID_OCR => {
                shot::request_ocr(hwnd);
            }
            ID_GIF => {
                if gifrec::is_recording() {
                    gifrec::stop();
                } else {
                    let fps = panel.settings.gif_fps.max(0) as u32;
                    let quality = panel.settings.gif_quality as u32;
                    let seconds = panel.settings.gif_seconds as u32;
                    let auto_zoom = panel.settings.record_auto_zoom;
                    shot::request_gif(hwnd, fps, quality, seconds, auto_zoom);
                }
            }
            ID_PANEL_SNAP => {
                panel.reset_anchor();
                let taskbar = taskbar_for(hwnd);
                position_panel(hwnd, taskbar, panel.desired_width(), panel.height());
                keep_on_top(hwnd);
            }
            ID_PANEL_HIDE => {
                HIDDEN_BY_USER = true;
                ShowWindow(hwnd, SW_HIDE);
            }
            ID_QUIT => {
                DestroyWindow(hwnd);
            }
            _ => {}
        }
    }
}

#[allow(dead_code)]
fn unused(_: *mut c_void) {}

// ---------------------------------------------------------------- 托盘

fn copy_wide(target: &mut [u16], text: &str) {
    let encoded: Vec<u16> = text.encode_utf16().take(target.len() - 1).collect();
    for (index, unit) in encoded.iter().enumerate() {
        target[index] = *unit;
    }
    target[encoded.len()] = 0;
}

fn add_tray(hwnd: HWND) {
    unsafe {
        let icon = tray::create_tray_icon();
        TRAY_ICON = icon;

        let mut data: NOTIFYICONDATAW = std::mem::zeroed();
        data.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        data.hWnd = hwnd;
        data.uID = TRAY_ID;
        data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        data.uCallbackMessage = WM_APP_TRAY;
        data.hIcon = icon;
        copy_wide(&mut data.szTip, "网速插件 (Rust)");

        Shell_NotifyIconW(NIM_ADD, &data);
    }
}

fn update_tray(hwnd: HWND, tip: &str) {
    unsafe {
        let mut data: NOTIFYICONDATAW = std::mem::zeroed();
        data.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        data.hWnd = hwnd;
        data.uID = TRAY_ID;
        data.uFlags = NIF_TIP;
        copy_wide(&mut data.szTip, tip);
        Shell_NotifyIconW(NIM_MODIFY, &data);
    }
}

fn remove_tray(hwnd: HWND) {
    unsafe {
        let mut data: NOTIFYICONDATAW = std::mem::zeroed();
        data.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        data.hWnd = hwnd;
        data.uID = TRAY_ID;
        Shell_NotifyIconW(NIM_DELETE, &data);
        tray::destroy_icon(TRAY_ICON);
        TRAY_ICON = std::ptr::null_mut();
    }
}
// ---------------------------------------------------------------- 设置窗口回调

/// 设置面板宽度并落盘（键盘左右键、离散操作走这里）
pub(crate) fn apply_panel_width(parent: HWND, width: i32) {
    preview_panel_width(parent, width);
    commit_panel_width(parent);
}

/// 拖动滑杆时：只改宽度和位置，不写 ini（一次拖动几十档，落盘没必要）
pub(crate) fn preview_panel_width(parent: HWND, width: i32) {
    if let Some(panel) = panel_mut(parent) {
        panel.preview_panel_width(width);
        let taskbar = taskbar_for(parent);
        position_panel(parent, taskbar, panel.desired_width(), panel.height());
    }
}

/// 松开滑杆：把最终宽度写进 ini
pub(crate) fn commit_panel_width(parent: HWND) {
    if let Some(panel) = panel_mut(parent) {
        panel.commit_panel_width();
    }
}

/// 设置里改字号：重建面板字体，并按新宽度重新贴任务栏。
pub(crate) fn apply_font_scale(parent: HWND, percent: i32) {
    if let Some(panel) = panel_mut(parent) {
        panel.set_font_scale(percent);
        let taskbar = unsafe { FindWindowW(wide("Shell_TrayWnd").as_ptr(), std::ptr::null()) };
        position_panel(parent, taskbar, panel.desired_width(), panel.height());
    }
}

/// 设置窗里改了翻译配置：立刻落盘（下次翻译就用新的）
pub(crate) fn apply_translate_settings(
    parent: HWND,
    provider: &str,
    key: &str,
    model: &str,
    base: &str,
    target: &str,
    profiles: &[netspeed_core::settings::TranslateProfile],
) {
    if let Some(panel) = panel_mut(parent) {
        panel.settings.translate_provider = provider.to_string();
        panel.settings.translate_key = key.to_string();
        panel.settings.translate_model = model.to_string();
        panel.settings.translate_base = base.to_string();
        panel.settings.translate_target = target.to_string();
        // 每家一份：切换服务商时互不覆盖
        for (slot, profile) in panel.settings.translate_profiles.iter_mut().zip(profiles) {
            *slot = profile.clone();
        }
        panel.settings.save();
        crate::shot::set_translate_enabled(panel.settings.translate_enabled);
    }
}

/// 设置窗里拨「启用翻译」：落盘 + 让工具栏的翻译按钮跟着出现/消失
pub(crate) fn apply_translate_enabled(parent: HWND, enabled: bool) {
    if let Some(panel) = panel_mut(parent) {
        panel.settings.translate_enabled = enabled;
        panel.settings.save();
        crate::shot::set_translate_enabled(enabled);
    }
}

pub(crate) fn apply_network_interface(parent: HWND, interface: &str) {
    if let Some(panel) = panel_mut(parent) {
        panel.set_network_interface(interface);
    }
}

/// 按面板当前设置注册 / 重注册全局热键：关掉的功能不注册，也不占着组合键。
fn register_hotkeys(hwnd: HWND) {
    let Some(panel) = panel_mut(hwnd) else {
        return;
    };
    let settings = &panel.settings;

    unsafe {
        UnregisterHotKey(hwnd, HOTKEY_SHOT);
        UnregisterHotKey(hwnd, HOTKEY_OCR);
        UnregisterHotKey(hwnd, HOTKEY_GIF);
        UnregisterHotKey(hwnd, HOTKEY_CLIP);
        UnregisterHotKey(hwnd, HOTKEY_SHOT_REPEAT);
        UnregisterHotKey(hwnd, HOTKEY_SCROLL);
        *HOTKEY_CONFLICT.lock().unwrap_or_else(|e| e.into_inner()) = None;

        if settings.clipboard_enabled {
            // 剪贴板历史固定 Alt+V（和 Windows 自带的 Win+V 错开）
            if let Some((mods, vk)) = parse_hotkey("Alt+V") {
                note_hotkey(hwnd, HOTKEY_CLIP, mods, vk, "剪贴板历史");
            }
        }

        if settings.shot_enabled {
            if let Some((mods, vk)) = parse_hotkey(&settings.shot_hotkey) {
                note_hotkey(hwnd, HOTKEY_SHOT, mods, vk, "截图");
            }
            // 重复上次区域固定 Shift+F1（不占设置里那颗可编辑的键）
            if let Some((mods, vk)) = parse_hotkey("Shift+F1") {
                note_hotkey(hwnd, HOTKEY_SHOT_REPEAT, mods, vk, "重复上次截图区域");
            }
            // 滚动长截图直通车：Ctrl+Shift+W，框完区域直接开滚
            if let Some((mods, vk)) = parse_hotkey("Ctrl+Shift+W") {
                note_hotkey(hwnd, HOTKEY_SCROLL, mods, vk, "滚动长截图");
            }
        }
        if settings.ocr_enabled {
            if let Some((mods, vk)) = parse_hotkey(&settings.ocr_hotkey) {
                note_hotkey(hwnd, HOTKEY_OCR, mods, vk, "取字");
            }
        }
        if settings.gif_enabled {
            if let Some((mods, vk)) = parse_hotkey(&settings.gif_hotkey) {
                note_hotkey(hwnd, HOTKEY_GIF, mods, vk, "录制");
            }
        }
    }
}

/// 最近一次注册快捷键失败的原因（设置里改完键位后用来提示用户）
static HOTKEY_CONFLICT: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

fn note_hotkey(hwnd: HWND, id: i32, mods: u32, vk: u32, label: &str) {
    unsafe {
        if RegisterHotKey(hwnd, id, mods, vk) == 0 {
            let text = format!("「{label}」的快捷键已被其它程序占用");
            debug_log(&format!("hotkey: {text}"));
            *HOTKEY_CONFLICT.lock().unwrap_or_else(|e| e.into_inner()) = Some(text);
        }
    }
}

fn hotkey_conflict() -> Option<String> {
    HOTKEY_CONFLICT
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// 设置里打开/关闭截图：菜单项和全局热键一起跟着开关。
pub(crate) fn apply_shot_enabled(parent: HWND, enabled: bool) {
    if let Some(panel) = panel_mut(parent) {
        panel.settings.shot_enabled = enabled;
        panel.settings.save();
    }
    register_hotkeys(parent);
}

/// 设置里打开/关闭取字（OCR）：截图工具栏里的 OCR 按钮也一起隐藏。
pub(crate) fn apply_ocr_enabled(parent: HWND, enabled: bool) {
    if let Some(panel) = panel_mut(parent) {
        panel.settings.ocr_enabled = enabled;
        panel.settings.save();
    }
    shot::set_ocr_enabled(enabled);
    register_hotkeys(parent);
}

/// 设置里改截图 / 取字快捷键（`ocr` = true 时改取字）：立刻重注册。
pub(crate) fn apply_hotkey(parent: HWND, ocr: bool, hotkey: &str) {
    if let Some(panel) = panel_mut(parent) {
        if ocr {
            panel.settings.ocr_hotkey = hotkey.to_string();
        } else {
            panel.settings.shot_hotkey = hotkey.to_string();
        }
        panel.settings.save();
    }
    register_hotkeys(parent);
    // 键位被别的程序占着时当场告诉用户，别让他对着「按了没反应」猜
    if let Some(conflict) = hotkey_conflict() {
        crate::dialog::info(
            parent,
            "快捷键",
            &format!("{conflict}。\n请换一个组合键，或先关掉占用它的程序。"),
        );
    }
}

/// 设置里开关 GIF 录制：菜单项和热键一起跟着开关。
pub(crate) fn apply_gif_enabled(parent: HWND, enabled: bool) {
    if let Some(panel) = panel_mut(parent) {
        panel.settings.gif_enabled = enabled;
        panel.settings.save();
    }
    register_hotkeys(parent);
}

/// 设置里开关「剪贴板历史」：挂/摘剪贴板监听、注册/注销 Alt+V。
pub(crate) fn apply_clipboard_enabled(parent: HWND, enabled: bool) {
    if let Some(panel) = panel_mut(parent) {
        panel.settings.clipboard_enabled = enabled;
        panel.settings.save();
    }
    clip_ui::set_enabled(parent, enabled);
    register_hotkeys(parent);
}

/// 设置里改「演示放大」的倍率：立即生效（下次双击 Ctrl 就用新倍率）
pub(crate) fn apply_presenter_zoom_level(parent: HWND, level: i32) {
    let level = netspeed_core::settings::normalize_presenter_zoom(level);
    if let Some(panel) = panel_mut(parent) {
        panel.settings.presenter_zoom_level = level;
        panel.settings.save();
    }
    presenter::set_zoom(level as u32);
}

/// 设置里开关「图片查看器」：给图片挂/摘右键菜单（只写 HKCU，不动系统关联）。
pub(crate) fn apply_viewer_enabled(parent: HWND, enabled: bool) {
    if let Some(panel) = panel_mut(parent) {
        panel.settings.viewer_enabled = enabled;
        panel.settings.save();
    }
    unsafe {
        if enabled {
            install_viewer_menu();
            if !viewer_available() {
                crate::dialog::info(
                    parent,
                    "图片查看器",
                    "找不到 netspeed-view.exe。\n请把它和 netspeed.exe 放在同一个文件夹里（发布包里就有）。",
                );
            } else {
                // 入口在资源管理器右键菜单里，不说明白用户根本找不到
                crate::dialog::info(
                    parent,
                    "图片查看器",
                    "已启用。用法：\n\
                     · 资源管理器里右键图片 →「用 NetSpeed 看图」\n\
                       （Windows 11 要先点「显示更多选项」）\n\
                     · 或者用面板右键菜单里的「用 NetSpeed 看图…」挑一张\n\n\
                     也可以在命令行直接跑：netspeed-view.exe 图片路径",
                );
            }
        } else {
            remove_viewer_menu();
        }
    }
}

/// 面板菜单 / 设置里的唯一入口：挑一张图，用 netspeed-view.exe 打开
pub(crate) fn open_viewer_dialog(parent: HWND) {
    let Some(viewer) = viewer_exe() else {
        return;
    };
    if !viewer.is_file() {
        crate::dialog::info(
            parent,
            "图片查看器",
            "找不到 netspeed-view.exe。\n请把它和 netspeed.exe 放在同一个文件夹里（发布包里就有）。",
        );
        return;
    }
    let Some(path) = pick_image_file(parent) else {
        return;
    };
    match std::process::Command::new(&viewer).arg(&path).spawn() {
        Ok(_) => {}
        Err(error) => crate::dialog::info(
            parent,
            "图片查看器",
            &format!("启动失败：{error}"),
        ),
    }
}

/// 「打开图片」对话框：只列能看的格式，别让用户选到 mp4 再报错
fn pick_image_file(parent: HWND) -> Option<std::path::PathBuf> {
    use windows_sys::Win32::UI::Controls::Dialogs::{
        GetOpenFileNameW, OFN_FILEMUSTEXIST, OFN_PATHMUSTEXIST, OPENFILENAMEW,
    };
    let mut name = vec![0u16; 512];
    let mut filter: Vec<u16> = "图片\0*.png;*.jpg;*.jpeg;*.jfif;*.bmp\0\
                               所有文件\0*.*\0\0"
        .encode_utf16()
        .collect();
    let mut title = wide("用 NetSpeed 看图");
    let mut dialog: OPENFILENAMEW = unsafe { std::mem::zeroed() };
    dialog.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
    dialog.hwndOwner = parent;
    dialog.lpstrFilter = filter.as_mut_ptr();
    dialog.lpstrFile = name.as_mut_ptr();
    dialog.nMaxFile = name.len() as u32;
    dialog.lpstrTitle = title.as_mut_ptr();
    dialog.Flags = OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST;
    if unsafe { GetOpenFileNameW(&mut dialog) } == 0 {
        return None;
    }
    let length = name.iter().position(|unit| *unit == 0).unwrap_or(name.len());
    Some(std::path::PathBuf::from(String::from_utf16_lossy(
        &name[..length],
    )))
}

/// `HKCU\Software\Classes\SystemFileAssociations\image\shell\NetSpeedView`
const VIEWER_MENU_KEY: &str = "Software\\Classes\\SystemFileAssociations\\image\\shell\\NetSpeedView";

/// 看图器 exe 的路径：优先 exe 同级（便携包），其次主程序所在目录
fn viewer_exe() -> Option<std::path::PathBuf> {
    let exe = std::env::current_exe().ok()?;
    Some(exe.parent()?.join("netspeed-view.exe"))
}

/// 右键菜单只有在看图器真的存在时才有意义：删了 exe 还挂着菜单，点了只会报错
fn viewer_available() -> bool {
    viewer_exe().map(|path| path.is_file()).unwrap_or(false)
}

unsafe fn reg_set_string(key: HKEY, name: &str, value: &str) -> bool {
    let name_wide = wide(name);
    let data: Vec<u16> = value.encode_utf16().chain(std::iter::once(0)).collect();
    let name_pointer = if name.is_empty() {
        std::ptr::null()
    } else {
        name_wide.as_ptr()
    };
    RegSetValueExW(
        key,
        name_pointer,
        0,
        REG_SZ,
        data.as_ptr() as *const u8,
        (data.len() * 2) as u32,
    ) == 0
}

unsafe fn reg_open(path: &str) -> Option<HKEY> {
    let path_wide = wide(path);
    let mut key: HKEY = std::ptr::null_mut();
    let status = RegCreateKeyExW(
        HKEY_CURRENT_USER,
        path_wide.as_ptr(),
        0,
        std::ptr::null(),
        0,
        KEY_WRITE,
        std::ptr::null(),
        &mut key,
        std::ptr::null_mut(),
    );
    if status == 0 {
        Some(key)
    } else {
        None
    }
}

/// 只加「右键 → 用 NetSpeed 看图」，不抢默认打开方式
unsafe fn install_viewer_menu() {
    let Some(viewer) = viewer_exe() else {
        return;
    };
    if !viewer.is_file() {
        debug_log(&format!(
            "viewer: 找不到 {}，跳过右键菜单注册",
            viewer.display()
        ));
        return;
    }
    let exe = viewer.to_string_lossy().to_string();
    if let Some(key) = reg_open(VIEWER_MENU_KEY) {
        reg_set_string(key, "", "用 NetSpeed 看图");
        reg_set_string(key, "Icon", &exe);
        RegCloseKey(key);
    }
    let command_key = format!("{VIEWER_MENU_KEY}\\command");
    if let Some(key) = reg_open(&command_key) {
        reg_set_string(key, "", &format!("\"{exe}\" \"%1\""));
        RegCloseKey(key);
    }
}

unsafe fn remove_viewer_menu() {
    let key_wide = wide(VIEWER_MENU_KEY);
    RegDeleteTreeW(HKEY_CURRENT_USER, key_wide.as_ptr());
}

/// 设置里开关「滚动截图自动滚动」：下一次滚动截图生效（会话中途改不影响当前这次）。
pub(crate) fn apply_scroll_auto(parent: HWND, enabled: bool) {
    if let Some(panel) = panel_mut(parent) {
        panel.settings.scroll_auto = enabled;
        panel.settings.save();
    }
    scroll::set_auto(enabled);
}

/// 设置里开关「录屏自动运镜」：下一次录制生效（只存设置，录制时读）。
pub(crate) fn apply_record_auto_zoom(parent: HWND, enabled: bool) {
    if let Some(panel) = panel_mut(parent) {
        panel.settings.record_auto_zoom = enabled;
        panel.settings.save();
    }
}

/// 设置里开关「演示放大」：起/停双击 Ctrl 的检测线程。
pub(crate) fn apply_presenter_zoom(parent: HWND, enabled: bool) {
    if let Some(panel) = panel_mut(parent) {
        panel.settings.presenter_zoom = enabled;
        panel.settings.save();
    }
    presenter::set_enabled(parent, enabled);
}

/// 设置里改录制帧率（自动 / 30 / 60 / 120）：下一次录制生效。
pub(crate) fn apply_gif_fps(parent: HWND, fps: i32) {
    if let Some(panel) = panel_mut(parent) {
        // 以前这里写死成 `if fps >= 60 { 60 } else { 30 }`，设置界面的 120 存不进去
        panel.settings.gif_fps = netspeed_core::settings::normalize_fps(fps);
        panel.settings.save();
    }
}

/// 设置里改录制画质（50 / 65 / 80）：下一次录制生效。
pub(crate) fn apply_gif_quality(parent: HWND, quality: i32) {
    if let Some(panel) = panel_mut(parent) {
        panel.settings.gif_quality = netspeed_core::settings::normalize_quality(quality);
        panel.settings.save();
    }
}

/// 设置里改录制时长上限（10 / 20 / 30 秒）：下一次录制生效。
pub(crate) fn apply_gif_seconds(parent: HWND, seconds: i32) {
    if let Some(panel) = panel_mut(parent) {
        panel.settings.gif_seconds = netspeed_core::settings::normalize_seconds(seconds);
        panel.settings.save();
    }
}

/// 编辑窗上次是不是置顶（记住用户的选择）
pub(crate) fn editor_topmost(parent: HWND) -> bool {
    panel_mut(parent)
        .map(|panel| panel.settings.shot_topmost)
        .unwrap_or(false)
}

/// 编辑窗上点了置顶：存下来，下次沿用
pub(crate) fn set_editor_topmost(parent: HWND, on: bool) {
    if parent.is_null() {
        return;
    }
    if let Some(panel) = panel_mut(parent) {
        panel.settings.shot_topmost = on;
        panel.settings.save();
    }
}

/// 设置里改 GIF 热键：立刻重注册。
pub(crate) fn apply_gif_hotkey(parent: HWND, hotkey: &str) {
    if let Some(panel) = panel_mut(parent) {
        panel.settings.gif_hotkey = hotkey.to_string();
        panel.settings.save();
    }
    register_hotkeys(parent);
}

/// 设置里改刷新间隔：立刻按新节奏采样重绘。
pub(crate) fn apply_refresh_ms(parent: HWND, ms: i32) {
    if let Some(panel) = panel_mut(parent) {
        panel.set_refresh_ms(ms);
    }
}

pub(crate) fn apply_gauge(parent: HWND, source: &str) {
    if let Some(panel) = panel_mut(parent) {
        panel.set_gauge(source);
    }
}

/// 设置里打开/关闭 AI 统计：开了常驻采集，关了立刻停线程。
pub(crate) fn apply_ai_enabled(parent: HWND, enabled: bool) {
    if let Some(panel) = panel_mut(parent) {
        panel.set_ai_enabled(enabled);
    }
}

/// 设置窗里勾/取消「开机自启」：落盘 + 写注册表
pub(crate) fn apply_auto_start(parent: HWND, enabled: bool) {
    if let Some(panel) = panel_mut(parent) {
        panel.settings.auto_start = enabled;
        panel.settings.save();
    }
    autostart::set(enabled);
}

/// 设置里勾选的 AI 来源（OpenCode / dsh / WorkBuddy / WorkBuddy AI）。
pub(crate) fn apply_ai_sources(parent: HWND, flags: [bool; 6]) {
    if let Some(panel) = panel_mut(parent) {
        panel.set_ai_sources(flags);
    }
}

/// 屏幕缩放比例（DPI/96），和启动时那套一致。
pub(crate) fn screen_scale() -> f32 {
    let dpi = unsafe {
        let screen = GetDC(std::ptr::null_mut());
        let dpi = GetDeviceCaps(screen, 88) as u32;
        ReleaseDC(std::ptr::null_mut(), screen);
        dpi.max(96)
    };
    dpi as f32 / 96.0
}

pub(crate) fn dpi_for_window(hwnd: HWND) -> u32 {
    unsafe {
        // 分层窗口刚创建、还没显示时 GetDC(hwnd)+LOGPIXELSX 会返回 96（虚拟化值），
        // 会让面板算出 109x40 这种未缩放尺寸。优先用 GetDpiForWindow。
        let dpi = windows_sys::Win32::UI::HiDpi::GetDpiForWindow(hwnd);
        if dpi >= 96 {
            return dpi;
        }

        let dc = GetDC(hwnd);
        let dpi = GetDeviceCaps(dc, 88) as u32;
        ReleaseDC(hwnd, dc);
        dpi.max(96)
    }
}

/// 采集线程句柄（关着就是 None）
static STATS_CAPTURE: std::sync::Mutex<Option<netspeed_core::stats_capture::Handle>> =
    std::sync::Mutex::new(None);

/// 按设置开关采集线程：开着且没起就起，关着且起着就停
fn stats_sync(enabled: bool) {
    let Ok(mut slot) = STATS_CAPTURE.lock() else {
        return;
    };
    if enabled {
        if slot.is_none() {
            let db = netspeed_core::stats::default_path();
            let offset = netspeed_core::stats_capture::local_offset_now();
            if let Some(handle) = netspeed_core::stats_capture::start(db, offset) {
                *slot = Some(handle);
            }
        }
    } else if let Some(handle) = slot.take() {
        handle.stop();
    }
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// 时间范围 → (起, 止) 的半开区间。抽出来是为了能单测。
fn range_bounds(range: stats_ui::Range, today: i64, earliest: Option<i64>) -> (i64, i64) {
    let day = 86_400i64;
    let from = match range {
        stats_ui::Range::Today => today,
        stats_ui::Range::Yesterday => today - day,
        stats_ui::Range::Week => today - 6 * day,
        stats_ui::Range::Month => today - 29 * day,
        stats_ui::Range::Year => today - 364 * day,
        stats_ui::Range::All => earliest.unwrap_or(today - 29 * day),
    };
    let to = match range {
        stats_ui::Range::Yesterday => today,
        _ => today + day,
    };
    (from, to)
}

/// 历史页切换时间范围时重新查一次
pub(crate) fn stats_window(range: stats_ui::Range) -> stats_ui::Window {
    let now = unix_now();
    match netspeed_core::stats::Store::open(netspeed_core::stats::default_path()) {
        Ok(store) => window_from(&store, range, now),
        Err(_) => stats_ui::Window::demo(range),
    }
}

/// 真的查询逻辑（从 `stats_window` 里拆出来，方便用临时库单测）
fn window_from(
    store: &netspeed_core::stats::Store,
    range: stats_ui::Range,
    now: i64,
) -> stats_ui::Window {
    let today = netspeed_core::stats::day_start(now);
    let day = 86_400i64;
    let earliest = store.earliest_day().ok().flatten();
    let (from, to) = range_bounds(range, today, earliest);
    let len = (to - from).max(day);
    let cur = store.window_stat(from, to).unwrap_or_default();
    let prev = store.window_stat(from - len, from).unwrap_or_default();
    let pct = |now: u64, before: u64| -> f32 {
        if before == 0 {
            0.0
        } else {
            ((now as f64 - before as f64) / before as f64 * 100.0) as f32
        }
    };

    // 分钟级只保留 7 天：再往前就只剩日汇总
    let hours_available = from >= today - 6 * day;
    let rhythm = if hours_available {
        store.window_rhythm(from, to).unwrap_or([[0; 24]; 7])
    } else {
        [[0; 24]; 7]
    };

    let raw = store.window_series(from, to).unwrap_or_default();
    let offset = netspeed_core::stats_capture::local_offset_now();
    let label = |ts: i64| {
        let days = (ts + offset).div_euclid(86_400);
        let (_, m, d) = netspeed_core::stats::civil_from_days(days);
        format!("{m:02}/{d:02}")
    };
    let series: Vec<(String, u32)> = raw.iter().map(|(ts, v)| (label(*ts), *v)).collect();

    // 排除名单在查询层就生效：排行、总量、小时分布、占比必须口径一致
    let excluded = netspeed_core::settings::Settings::load().stats_exclude;
    let all_apps = store.apps_range(from, to).unwrap_or_default();
    let apps: Vec<_> = all_apps
        .into_iter()
        .filter(|a| {
            !excluded
                .iter()
                .any(|x| *x == a.exe.to_lowercase())
        })
        .collect();
    let app_secs: u64 = apps.iter().map(|a| a.secs).sum();
    let active_secs: u64 = apps.iter().map(|a| a.active_secs).sum();
    let active_ratio = if app_secs > 0 {
        active_secs as f32 / app_secs as f32
    } else {
        0.0
    };

    let span = match (raw.first(), raw.last()) {
        (Some((a, _)), Some((b, _))) => format!("{}—{}", label(*a), label(*b)),
        _ => "还没有数据".to_string(),
    };

    // 三页共用的细粒度数据
    let keys_by_vk = store.window_keys(from, to).unwrap_or([0u32; 256]);
    let total_keys: u32 = keys_by_vk.iter().sum();
    let fingers = netspeed_core::stats::finger_load(&keys_by_vk);
    let correction = if total_keys > 0 {
        keys_by_vk[0x08] as f32 / total_keys as f32 * 100.0
    } else {
        0.0
    };
    let hour_profile = if hours_available {
        store.window_hours(from, to).unwrap_or([0u32; 24])
    } else {
        [0u32; 24]
    };
    let app_hour_profile = store
        .app_hours_excluding(from, to, &excluded)
        .unwrap_or([0u32; 24]);
    let app_list: Vec<(String, u32, u32)> = apps
        .iter()
        .map(|a| {
            let active = if a.secs > 0 {
                (a.active_secs * 100 / a.secs) as u32
            } else {
                0
            };
            (a.exe.clone(), a.secs as u32, active)
        })
        .collect();

    stats_ui::Window {
        range,
        keys: cur.keys,
        wheel: cur.wheel,
        app_secs,
        active_ratio,
        delta_keys: pct(cur.keys, prev.keys),
        delta_wheel: pct(cur.wheel, prev.wheel),
        delta_app: pct(app_secs, apps_before(store, from - len, from)),
        delta_active: 0.0,
        rhythm,
        series,
        span,
        hours_available,
        days_recorded: cur.active_days,
        keys_by_vk,
        hours: hour_profile,
        app_hours: app_hour_profile,
        clicks: cur.clicks,
        peak_kpm: store.window_peak_kpm(from, to).unwrap_or(0),
        fingers,
        correction,
        source_share: source_share(&app_list),
        apps: app_list,
    }
}

fn apps_before(
    store: &netspeed_core::stats::Store,
    from: i64,
    to: i64,
) -> u64 {
    store
        .apps_range(from, to)
        .map(|list| list.iter().map(|a| a.secs).sum())
        .unwrap_or(0)
}

/// 把 core 的查询结果翻成界面要的形状。库不在 / 读失败就退回示例数据。
pub(crate) fn stats_snapshot() -> stats_ui::Snapshot {
    let now = unix_now();
    let path = netspeed_core::stats::default_path();
    let Ok(store) = netspeed_core::stats::Store::open(&path) else {
        return stats_ui::Snapshot::demo();
    };
    let Ok(s) = store.snapshot(now) else {
        return stats_ui::Snapshot::demo();
    };
    let (life_keys, life_clicks, life_wheel) = store.lifetime_totals();
    let wear = |used: u64, rating: u64| (used as f32 / rating as f32).clamp(0.0, 1.0);
    let k = wear(life_keys, 50_000_000);
    let c = wear(life_clicks, 20_000_000);
    let w = wear(life_wheel, 5_000_000);
    let mut apps = Vec::with_capacity(s.apps.len());
    let excluded_now = netspeed_core::settings::Settings::load().stats_exclude;
    for app in &s.apps {
        if excluded_now.iter().any(|x| *x == app.exe.to_lowercase()) {
            continue;
        }
        let active = if app.secs > 0 {
            (app.active_secs * 100 / app.secs) as u32
        } else {
            0
        };
        apps.push((app.exe.clone(), app.secs as u32, active));
    }
    let active_secs: u64 = s
        .apps
        .iter()
        .filter(|a| !excluded_now.iter().any(|x| *x == a.exe.to_lowercase()))
        .map(|a| a.active_secs)
        .sum();
    let total_secs: u64 = s
        .apps
        .iter()
        .filter(|a| !excluded_now.iter().any(|x| *x == a.exe.to_lowercase()))
        .map(|a| a.secs)
        .sum();
    let streak = s.week.iter().rev().take_while(|v| **v > 0).count() as u32;
    let (switches, longest_focus) = store.app_focus(now).unwrap_or((0, 0));
    let excluded = netspeed_core::settings::Settings::load().stats_exclude;
    let achievements_now = achievement_views(&store, now);
    stats_ui::Snapshot {
        today_keys: s.day.keys,
        keys: s.keys,
        app_hours: store
            .app_hours_excluding(
                netspeed_core::stats::day_start(now),
                netspeed_core::stats::day_start(now) + 86_400,
                &excluded_now,
            )
            .unwrap_or([0; 24]),
        source_share: source_share(&apps),
        peak_kpm: s.day.peak_kpm,
        peak_apm: s.day.peak_apm,
        clicks: s.day.clicks as u32,
        scroll: s.day.wheel as u32,
        week: s.week,
        fingers: s.fingers,
        correction: s.correction,
        life: [
            (k, (1.0 - k) * 4.0),
            (c, (1.0 - c) * 4.0),
            (w, (1.0 - w) * 4.0),
        ],
        hours: s.hours,
        month: s.month,
        wall: s.wall,
        apps,
        app_secs: total_secs,
        active_ratio: if total_secs > 0 {
            active_secs as f32 / total_secs as f32
        } else {
            0.0
        },
        switches,
        longest_focus,
        streak_days: streak,
        recording: netspeed_core::stats_capture::is_running(),
        db_bytes: store.size_bytes(),
        date_label: date_label(now),
        window: stats_window(stats_ui::Range::Week),
        excluded,
        achievements: achievements_now.clone(),
        achieved_total: achievements_now.iter().filter(|a| a.achieved).count() as u32,
        achievement_total: netspeed_core::stats::ACHIEVEMENTS.len() as u32,
        last_beat: store.heartbeat(),
        hour_keys: store.keys_since(now, 60).unwrap_or([0; 256]),
    }
}

/// 成就：按进度从高到低排，界面取前三条
fn achievement_views(
    store: &netspeed_core::stats::Store,
    now: i64,
) -> Vec<stats_ui::AchievementView> {
    let mut list = store.achievements(now).unwrap_or_default();
    list.sort_by(|a, b| {
        b.ratio()
            .partial_cmp(&a.ratio())
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    list.into_iter()
        .map(|a| stats_ui::AchievementView {
            title: a.title.to_string(),
            progress: a.progress,
            target: a.target,
            unit: a.unit.to_string(),
            achieved: a.achieved(),
        })
        .collect()
}

/// 把应用按「代码 / 通讯 / 浏览 / 其他」分类，算各占多少前台时间
fn source_share(apps: &[(String, u32, u32)]) -> [f32; 4] {
    const CODE: &[&str] = &[
        "code.exe", "code - insiders.exe", "cursor.exe", "devenv.exe", "idea64.exe",
        "webstorm64.exe", "goland64.exe", "pycharm64.exe", "clion64.exe", "rider64.exe",
        "zed.exe", "sublime_text.exe", "notepad++.exe", "windowsterminal.exe", "wt.exe",
        "powershell.exe", "cmd.exe", "windows terminal.exe", "rustrover64.exe",
    ];
    const CHAT: &[&str] = &[
        "wechat.exe", "weixin.exe", "qq.exe", "tim.exe", "dingtalk.exe", "feishu.exe",
        "lark.exe", "telegram.exe", "discord.exe", "slack.exe", "teams.exe", "ms-teams.exe",
        "wxwork.exe",
    ];
    const BROWSE: &[&str] = &[
        "chrome.exe", "msedge.exe", "firefox.exe", "brave.exe", "opera.exe", "vivaldi.exe",
        "360se.exe", "360chrome.exe", "safari.exe", "arc.exe",
    ];
    let mut buckets = [0f64; 4];
    for (name, secs, _) in apps {
        let lower = name.to_lowercase();
        let idx = if CODE.contains(&lower.as_str()) {
            0
        } else if CHAT.contains(&lower.as_str()) {
            1
        } else if BROWSE.contains(&lower.as_str()) {
            2
        } else {
            3
        };
        buckets[idx] += *secs as f64;
    }
    let total: f64 = buckets.iter().sum();
    let mut out = [0f32; 4];
    if total > 0.0 {
        for i in 0..4 {
            out[i] = (buckets[i] / total) as f32;
        }
    }
    out
}

/// 「2026 年 12 月 8 日 · 周一」
fn date_label(now: i64) -> String {
    let local = now + netspeed_core::stats_capture::local_offset_now();
    let days = local.div_euclid(86_400);
    let (y, m, d) = netspeed_core::stats::civil_from_days(days);
    // 1970-01-01 是周四
    let weekday = ["周四", "周五", "周六", "周日", "周一", "周二", "周三"]
        [(days.rem_euclid(7)) as usize];
    format!("{y} 年 {m} 月 {d} 日 · {weekday}")
}

/// 进程明细是否真的跑起来了（UAC 被拒 / 助手被杀时为 false）
pub(crate) fn netproc_running() -> bool {
    netproc::status().0 == netproc::Status::Running
}

/// 再点一次「重连」：不用先关再开
pub(crate) fn netproc_retry() {
    netproc::retry();
}

/// 设置页的「进程明细」开关：改设置、落盘、启停 ETW 采集
pub(crate) fn apply_netproc_enabled(enabled: bool) {
    unsafe {
        let hwnd = FindWindowW(wide(CLASS_NAME).as_ptr(), std::ptr::null());
        if hwnd.is_null() {
            return;
        }
        if let Some(panel) = panel_mut(hwnd) {
            panel.settings.netproc_enabled = enabled;
            panel.settings.save();
        }
        if enabled {
            // 第一次开会弹一次 UAC：ETW 内核网络事件只有管理员能开
            netproc::enable();
        } else {
            netproc::disable();
            hint::hide();
        }
    }
}

/// 统计窗口的「暂停 / 开始记录」：改设置、落盘、起停采集线程
pub(crate) fn apply_stats_enabled(enabled: bool) {
    unsafe {
        let hwnd = FindWindowW(wide(CLASS_NAME).as_ptr(), std::ptr::null());
        if let Some(panel) = panel_mut(hwnd) {
            panel.settings.stats_enabled = enabled;
            panel.settings.save();
        }
    }
    stats_sync(enabled);
}

/// 真正写文件的那一段（拆出来是为了能用临时库单测）
fn export_csv_files(
    store: &netspeed_core::stats::Store,
    from: i64,
    to: i64,
    dir: &std::path::Path,
    tag: &str,
    stamp: &str,
    range_label: &str,
) -> Result<(usize, usize), String> {
    let apps = store.apps_range(from, to).unwrap_or_default();
    let keys = store.window_keys(from, to).unwrap_or([0u32; 256]);
    std::fs::create_dir_all(dir).map_err(|e| format!("建不了目录：{e}"))?;

    let mut app_csv = format!("# 范围：{range_label}（{stamp}）\n应用,前台秒数,有效秒数,占比\n");
    let total: u64 = apps.iter().map(|a| a.secs).sum();
    for app in &apps {
        let share = if total > 0 {
            app.secs as f64 / total as f64 * 100.0
        } else {
            0.0
        };
        app_csv.push_str(&format!(
            "{},{},{},{:.1}%\n",
            app.exe.replace(',', " "),
            app.secs,
            app.active_secs,
            share
        ));
    }
    std::fs::write(dir.join(format!("app-usage-{tag}-{stamp}.csv")), app_csv)
        .map_err(|e| format!("写应用 CSV 失败：{e}"))?;

    let mut key_csv = format!("# 范围：{range_label}（{stamp}）\n虚拟键码,按键次数,占比\n");
    let key_total: u32 = keys.iter().sum();
    for (vk, count) in keys.iter().enumerate() {
        if *count == 0 {
            continue;
        }
        let share = if key_total > 0 {
            *count as f64 / key_total as f64 * 100.0
        } else {
            0.0
        };
        key_csv.push_str(&format!("{vk:#04X},{count},{share:.2}%\n"));
    }
    std::fs::write(dir.join(format!("key-usage-{tag}-{stamp}.csv")), key_csv)
        .map_err(|e| format!("写按键 CSV 失败：{e}"))?;

    Ok((apps.len(), keys.iter().filter(|c| **c > 0).count()))
}

/// 应用排行的排除名单：加/减一个 exe，写回设置
pub(crate) fn toggle_stats_exclusion(exe: &str) {
    let name = exe.trim().to_lowercase();
    if name.is_empty() {
        return;
    }
    unsafe {
        let hwnd = FindWindowW(wide(CLASS_NAME).as_ptr(), std::ptr::null());
        if let Some(panel) = panel_mut(hwnd) {
            let list = &mut panel.settings.stats_exclude;
            if let Some(pos) = list.iter().position(|x| *x == name) {
                list.remove(pos);
            } else {
                list.push(name);
            }
            panel.settings.save();
        }
    }
}

/// 当前排除名单（界面右键改完要重新读）
pub(crate) fn stats_excluded_list() -> Vec<String> {
    netspeed_core::settings::Settings::load().stats_exclude
}

/// 清空排除名单
pub(crate) fn clear_stats_exclusion() {
    unsafe {
        let hwnd = FindWindowW(wide(CLASS_NAME).as_ptr(), std::ptr::null());
        if let Some(panel) = panel_mut(hwnd) {
            panel.settings.stats_exclude.clear();
            panel.settings.save();
        }
    }
}

/// 导出今天的应用使用 CSV，返回给界面显示的一句话
pub(crate) fn export_stats_csv(range: stats_ui::Range) -> String {
    let now = unix_now();
    let Ok(store) = netspeed_core::stats::Store::open(netspeed_core::stats::default_path()) else {
        return "导出失败：打不开统计库".to_string();
    };
    let today = netspeed_core::stats::day_start(now);
    let earliest = store.earliest_day().ok().flatten();
    let (from, to) = range_bounds(range, today, earliest);
    let dir = netspeed_core::stats::default_path()
        .parent()
        .map(|p| p.join("exports"))
        .unwrap_or_else(std::env::temp_dir);
    let stamp = {
        let local = now + netspeed_core::stats_capture::local_offset_now();
        let days = local.div_euclid(86_400);
        let (y, m, d) = netspeed_core::stats::civil_from_days(days);
        format!("{y:04}{m:02}{d:02}")
    };
    let tag = match range {
        stats_ui::Range::Today => "today",
        stats_ui::Range::Yesterday => "yesterday",
        stats_ui::Range::Week => "week",
        stats_ui::Range::Month => "month",
        stats_ui::Range::Year => "year",
        stats_ui::Range::All => "all",
    };
    match export_csv_files(&store, from, to, &dir, tag, &stamp, range.label()) {
        Ok((apps, keys)) => format!(
            "已导出 {} 天 · 应用 {} 行 / 按键 {} 键 → {}",
            (to - from) / 86_400,
            apps,
            keys,
            dir.display()
        ),
        Err(err) => format!("导出失败：{err}"),
    }
}

/// 1970-01-01 起的天数 → (年, 月, 日)
/// 把活动统计的一页离屏渲染成 PNG（预览用，不进正常运行路径）
unsafe fn save_stats_png(path: &str, page: usize, dark: bool, snapshot: &stats_ui::Snapshot) -> bool {
    let Some(view) = stats_ui::Offscreen::render(page, 1.0, dark, snapshot) else {
        return false;
    };
    let (width, height) = (view.width, view.height);
    let bits = view.bits();
    if bits.is_null() {
        return false;
    }
    let mut rgba = Vec::with_capacity((width * height * 4) as usize);
    for index in 0..(width * height) as usize {
        let offset = index * 4;
        rgba.push(*bits.add(offset + 2));
        rgba.push(*bits.add(offset + 1));
        rgba.push(*bits.add(offset));
        rgba.push(255);
    }
    image::RgbaImage::from_raw(width as u32, height as u32, rgba)
        .map(|buffer| buffer.save(path).is_ok())
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::export_csv_files;
    use super::is_remote_client_exe;
    use super::range_bounds;
    use super::source_share;
    use super::stats_ui;
    use super::window_from;

    #[test]
    fn remote_client_exe_names() {
        assert!(is_remote_client_exe(r"F:\uu\GameViewer\bin\GameViewer.exe"));
        assert!(is_remote_client_exe(
            r"C:\Program Files\UU Remote\UURemote.exe"
        ));
        assert!(is_remote_client_exe(r"C:\Program Files\ToDesk\ToDesk.exe"));
        assert!(is_remote_client_exe(r"C:\Program Files\Sunlogin\SunloginClient.exe"));

        // 名字里只是包含关键词不算
        assert!(!is_remote_client_exe(r"C:\Windows\explorer.exe"));
        assert!(!is_remote_client_exe(r"C:\Tools\GameViewerHelper\foo.exe"));
        assert!(!is_remote_client_exe(""));
    }

    #[test]
    fn window_from_queries_real_ranges() {
        use netspeed_core::stats::{Minute, Store};
        let dir = std::env::temp_dir().join("nst-window-tests");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("win.db");
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{}", path.display(), suffix));
        }
        netspeed_core::stats::set_local_offset(0);
        let mut store = Store::open(&path).expect("open");
        let base = netspeed_core::stats::day_start(1_797_139_200);
        let day = 86_400i64;
        // 10 天，每天 9:00 记 100 键
        let mut rows = Vec::new();
        for d in 0..10i64 {
            let mut counts = [0u32; 256];
            counts[0x41] = 100;
            rows.push(Minute {
                ts: base + d * day + 9 * 3_600,
                counts,
                clicks: 2,
                wheel: 1,
                move_px: 0,
            });
        }
        store.flush(&rows).expect("flush");
        let now = base + 9 * day + 12 * 3_600; // 第 10 天的中午

        let week = window_from(&store, stats_ui::Range::Week, now);
        assert_eq!(week.series.len(), 7, "近七天七个点");
        assert_eq!(week.keys, 700);
        assert!(week.hours_available, "7 天内还有分钟级数据");

        let month = window_from(&store, stats_ui::Range::Month, now);
        assert_eq!(month.keys, 1_000, "30 天窗口把 10 天都包住");
        assert!(!month.hours_available, "超过 7 天就没有小时粒度");
        assert_eq!(month.rhythm.iter().flatten().sum::<u32>(), 0);

        let all = window_from(&store, stats_ui::Range::All, now);
        assert_eq!(all.series.len(), 10, "全部 = 库里有记录的 10 天");
        assert_eq!(all.keys, 1_000);
        assert_eq!(all.days_recorded, 10);

        let today = window_from(&store, stats_ui::Range::Today, now);
        assert_eq!(today.series.len(), 1);
        assert_eq!(today.keys, 100);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn source_share_classifies_apps() {
        let apps = vec![
            ("Code.exe".to_string(), 600u32, 600u32),
            ("WeChat.exe".to_string(), 200, 200),
            ("chrome.exe".to_string(), 100, 100),
            ("explorer.exe".to_string(), 100, 100),
        ];
        let share = source_share(&apps);
        assert!((share[0] - 0.6).abs() < 1e-4, "代码 {}", share[0]);
        assert!((share[1] - 0.2).abs() < 1e-4);
        assert!((share[2] - 0.1).abs() < 1e-4);
        assert!((share[3] - 0.1).abs() < 1e-4);
        assert!((share.iter().sum::<f32>() - 1.0).abs() < 1e-4);
        // 全都不认识就全算「其他」
        let odd = vec![("whatever.exe".to_string(), 10u32, 10u32)];
        assert!((source_share(&odd)[3] - 1.0).abs() < 1e-4);
        // 空列表不能出 NaN
        assert_eq!(source_share(&[]), [0.0; 4]);
    }

    #[test]
    fn csv_export_writes_both_files() {
        use netspeed_core::stats::{Minute, Store};
        let dir = std::env::temp_dir().join(format!("nst-csv-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("stats.db");
        let mut store = Store::open(&db).expect("open");
        netspeed_core::stats::set_local_offset(0);
        let base = netspeed_core::stats::day_start(1_797_139_200);

        // 两分钟按键 + 两条应用记录
        let mut counts = [0u32; 256];
        counts[0x41] = 3;
        counts[0x08] = 1;
        store
            .flush(&[Minute {
                ts: base + 10 * 3_600,
                counts,
                clicks: 1,
                wheel: 0,
                move_px: 0,
            }])
            .expect("flush");
        store
            .add_app_usage(&[
                (base + 10 * 3_600, "Code.exe".to_string(), 60, 60),
                (base + 11 * 3_600, "WeChat.exe".to_string(), 40, 20),
            ])
            .expect("apps");

        let out = dir.join("exports");
        let (apps, keys) =
            export_csv_files(&store, base, base + 86_400, &out, "week", "20261208", "近七天")
                .expect("export");
        assert_eq!(apps, 2);
        assert_eq!(keys, 2, "A 和退格两个键");

        let app_csv = std::fs::read_to_string(out.join("app-usage-week-20261208.csv")).unwrap();
        assert!(app_csv.starts_with("# 范围：近七天"), "带范围注释头");
        assert!(app_csv.contains("应用,前台秒数,有效秒数,占比"));
        assert!(app_csv.contains("Code.exe,60,60,60.0%"));
        assert!(app_csv.contains("WeChat.exe,40,20,40.0%"));

        let key_csv = std::fs::read_to_string(out.join("key-usage-week-20261208.csv")).unwrap();
        assert!(key_csv.contains("虚拟键码,按键次数,占比"));
        assert!(key_csv.contains("0x41,3,75.00%"));
        assert!(key_csv.contains("0x08,1,25.00%"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn range_bounds_are_half_open_and_tile() {
        let today = 20_796 * 86_400i64;
        let day = 86_400i64;
        // 今天 / 昨天 首尾相接
        assert_eq!(
            range_bounds(stats_ui::Range::Today, today, None),
            (today, today + day)
        );
        assert_eq!(
            range_bounds(stats_ui::Range::Yesterday, today, None),
            (today - day, today)
        );
        // 近七天含今天，共 7 天
        let (from, to) = range_bounds(stats_ui::Range::Week, today, None);
        assert_eq!(to - from, 7 * day);
        assert_eq!(to, today + day);
        // 近 30 天 / 今年 的跨度
        assert_eq!(
            range_bounds(stats_ui::Range::Month, today, None).1
                - range_bounds(stats_ui::Range::Month, today, None).0,
            30 * day
        );
        assert_eq!(
            range_bounds(stats_ui::Range::Year, today, None).1
                - range_bounds(stats_ui::Range::Year, today, None).0,
            365 * day
        );
        // 全部：从最早那天开始；没有历史就退回 30 天
        let earliest = today - 100 * day;
        assert_eq!(
            range_bounds(stats_ui::Range::All, today, Some(earliest)),
            (earliest, today + day)
        );
        assert_eq!(
            range_bounds(stats_ui::Range::All, today, None),
            (today - 29 * day, today + day)
        );
    }
}