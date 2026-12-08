//! 活动统计的采集端：Raw Input + 前台窗口采样。
//!
//! 一条线程做两件事：
//! 1. 隐藏窗口挂在 `RIDEV_INPUTSINK` 上收键鼠原始事件 —— 后台也收、不抢焦点、
//!    不碰其它进程（低层钩子会给每个进程注入回调，这里不用）。
//! 2. 每秒一次 tick：采样前台进程、给 `Aggregator` 翻分钟桶、到点落库。
//!
//! 不记录按键内容、窗口标题、鼠标轨迹；只累计次数、时长和位移像素。

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::{
    GetCurrentProcessId, OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetLastInputInfo;
use windows_sys::Win32::UI::Input::{
    GetRawInputData, RegisterRawInputDevices, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER,
    RIDEV_INPUTSINK, RIDEV_REMOVE, RID_INPUT, RIM_TYPEKEYBOARD, RIM_TYPEMOUSE,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetForegroundWindow,
    GetMessageW, GetWindowThreadProcessId, PostMessageW, RegisterClassW, TranslateMessage, MSG,
    WNDCLASSW, WS_POPUP,
};

use crate::stats::{Aggregator, Store};

/// 空闲超过这么多秒就不再算「有效活跃」（前台时长照记）
pub const IDLE_THRESHOLD_SECS: u32 = 120;

/// 空闲超过这么多秒就当成「人不在」：连前台时长也不再累计。
///
/// 否则「开着浏览器去睡觉」会记成 8 小时前台停留，这是明显的假数据。
pub const AWAY_THRESHOLD_SECS: u32 = 15 * 60;

/// 这一秒要不要计入：返回 (算前台时长, 算有效活跃)
fn should_count(idle_secs: u32, locked: bool) -> (bool, bool) {
    if locked || idle_secs >= AWAY_THRESHOLD_SECS {
        return (false, false);
    }
    (true, idle_secs < IDLE_THRESHOLD_SECS)
}

const TICK_MS: u64 = 1_000;
const WM_APP_TICK: u32 = 0x8000 + 0x51;
const WM_QUIT: u32 = 0x0012;

static PAUSED: AtomicBool = AtomicBool::new(false);
static RUNNING: AtomicBool = AtomicBool::new(false);

pub struct Handle {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    hwnd: Arc<AtomicUsize>,
}

impl Handle {
    pub fn stop(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let hwnd = self.hwnd.load(Ordering::SeqCst);
        unsafe {
            if hwnd != 0 {
                PostMessageW(hwnd as HWND, WM_QUIT, 0, 0);
            }
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let hwnd = self.hwnd.load(Ordering::SeqCst);
        unsafe {
            if hwnd != 0 && self.thread.is_some() {
                PostMessageW(hwnd as HWND, WM_QUIT, 0, 0);
            }
        }
    }
}

/// 是否在采集（窗口线程活着）
pub fn is_running() -> bool {
    RUNNING.load(Ordering::Relaxed)
}

/// 暂停 / 继续：暂停后仍然连接收，但计数被丢弃（避免暂停期间的按键混进来）
pub fn set_paused(paused: bool) {
    PAUSED.store(paused, Ordering::Relaxed);
}

pub fn is_paused() -> bool {
    PAUSED.load(Ordering::Relaxed)
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 这些进程永远不算「前台应用」：锁屏、登录界面、系统外壳
fn counted_exe(name: &str) -> bool {
    !matches!(
        name.to_ascii_lowercase().as_str(),
        "lockapp.exe" | "logonui.exe" | "winlogon.exe" | "shellexperiencehost.exe"
    )
}

/// 当前会话是不是锁屏了。
///
/// 判断依据：输入桌面还是不是 "Default"。锁屏时输入桌面会切到 Winlogon，
/// 这时候键盘事件属于密码框，既不该计数也不该算应用时长。
fn session_locked() -> bool {
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::System::StationsAndDesktops::{
        CloseDesktop, GetUserObjectInformationW, OpenInputDesktop, DESKTOP_READOBJECTS, UOI_NAME,
    };
    unsafe {
        // 只要求「读对象」权限，够拿到桌面名字就行
        let hdesk = OpenInputDesktop(0, 0, DESKTOP_READOBJECTS);
        if hdesk.is_null() {
            // 打不开就当没锁：宁可多记一点，也别让整段时间凭空消失
            return false;
        }
        let mut buf = [0u16; 64];
        let mut needed = 0u32;
        let ok = GetUserObjectInformationW(
            hdesk as HANDLE,
            UOI_NAME,
            buf.as_mut_ptr() as *mut std::ffi::c_void,
            (buf.len() * 2) as u32,
            &mut needed,
        );
        CloseDesktop(hdesk);
        if ok == 0 {
            return false;
        }
        let len = (needed as usize / 2).min(buf.len());
        if len == 0 {
            return false;
        }
        let name = String::from_utf16_lossy(&buf[..len - 1]);
        !name.eq_ignore_ascii_case("Default")
    }
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// 本地时区相对 UTC 的偏移（秒），按当前时刻算，跟随夏令时
pub fn local_offset_now() -> i64 {
    use windows_sys::Win32::System::SystemInformation::{GetLocalTime, GetSystemTime};
    unsafe {
        let mut local: windows_sys::Win32::Foundation::SYSTEMTIME = std::mem::zeroed();
        let mut utc: windows_sys::Win32::Foundation::SYSTEMTIME = std::mem::zeroed();
        GetLocalTime(&mut local);
        GetSystemTime(&mut utc);
        to_unix(local) - to_unix(utc)
    }
}

/// SYSTEMTIME → Unix 秒（Howard Hinnant 的 days_from_civil）
fn to_unix(t: windows_sys::Win32::Foundation::SYSTEMTIME) -> i64 {
    let (y, m, d) = (t.wYear as i64, t.wMonth as i64, t.wDay as i64);
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    days * 86_400
        + t.wHour as i64 * 3_600
        + t.wMinute as i64 * 60
        + t.wSecond as i64
}

// ---------------------------------------------------------------- 窗口线程

struct Capture {
    agg: Aggregator,
    store: Store,
    /// 当前分钟里每个 exe 的前台秒数与有效秒数
    apps: BTreeMap<String, (u32, u32)>,
    app_minute: i64,
    last_prune_day: i64,
    /// pid → exe 名，省掉每秒一次 OpenProcess
    exe_cache: BTreeMap<u32, String>,
    last_flush: i64,
    /// 上一次探测到的锁屏状态（每秒刷新）
    locked: bool,
    /// 上一次写心跳的时间
    last_beat: i64,
}

impl Capture {
    fn new(store: Store) -> Self {
        Self {
            agg: Aggregator::default(),
            store,
            apps: BTreeMap::new(),
            app_minute: 0,
            last_prune_day: 0,
            exe_cache: BTreeMap::new(),
            last_flush: 0,
            locked: false,
            last_beat: 0,
        }
    }

    /// 每秒一次
    fn tick(&mut self, now: i64) {
        // 锁屏时不采样也不出桶：锁屏期间的前台窗口是 LockApp，记下来只会污染排行
        self.locked = session_locked();
        if !PAUSED.load(Ordering::Relaxed) && !self.locked {
            self.sample_foreground();
        }
        // 心跳：30 秒一次，界面靠它判断采集是不是还活着
        if now - self.last_beat >= 30 {
            self.last_beat = now;
            let _ = self.store.set_heartbeat(now);
        }
        // 分钟边界：出桶
        if let Some(minute) = self.agg.roll(now) {
            let _ = self.store.flush(&[minute]);
            self.roll_app_minute(now);
        }
        // 兜底：每 60 秒把应用时长落一次库（分钟桶可能因为没按键而不存在）
        if now - self.last_flush >= 60 {
            self.last_flush = now;
            self.roll_app_minute(now);
            self.prune_once(now);
        }
    }

    fn sample_foreground(&mut self) {
        let Some((pid, exe)) = foreground_exe(&mut self.exe_cache) else {
            return;
        };
        let _ = pid;
        if !counted_exe(&exe) {
            return;
        }
        let (count_secs, count_active) = should_count(idle_seconds(), self.locked);
        if !count_secs {
            return;
        }
        let entry = self.apps.entry(exe).or_insert((0, 0));
        entry.0 += 1;
        if count_active {
            entry.1 += 1;
        }
    }

    fn roll_app_minute(&mut self, now: i64) {
        if self.apps.is_empty() {
            return;
        }
        let minute = now - now % 60;
        if minute <= self.app_minute {
            return;
        }
        let rows: Vec<(i64, String, u32, u32)> = self
            .apps
            .iter()
            .map(|(exe, (secs, active))| (self.app_minute, exe.clone(), *secs, *active))
            .filter(|(_, _, secs, _)| *secs > 0)
            .collect();
        if !rows.is_empty() {
            let _ = self.store.add_app_usage(&rows);
        }
        self.apps.clear();
        self.app_minute = minute;
    }

    fn prune_once(&mut self, now: i64) {
        let day = crate::stats::day_start(now);
        if day == self.last_prune_day {
            return;
        }
        self.last_prune_day = day;
        let _ = self.store.prune(7, 30, now);
    }
}

/// 当前前台窗口的 (pid, exe 名)
fn foreground_exe(cache: &mut BTreeMap<u32, String>) -> Option<(u32, String)> {
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.is_null() {
            return None;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid == 0 || pid == GetCurrentProcessId() {
            return None;
        }
        if let Some(name) = cache.get(&pid) {
            return Some((pid, name.clone()));
        }
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return None;
        }
        let mut buf = [0u16; 512];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut len);
        windows_sys::Win32::Foundation::CloseHandle(handle);
        if ok == 0 {
            return None;
        }
        let full = String::from_utf16_lossy(&buf[..len as usize]);
        let name = full
            .rsplit(['\\', '/'])
            .next()
            .unwrap_or(&full)
            .to_string();
        if cache.len() > 512 {
            cache.clear();
        }
        cache.insert(pid, name.clone());
        Some((pid, name))
    }
}

/// 距上次输入过了多少秒
fn idle_seconds() -> u32 {
    unsafe {
        let mut info = windows_sys::Win32::UI::Input::KeyboardAndMouse::LASTINPUTINFO {
            cbSize: std::mem::size_of::<windows_sys::Win32::UI::Input::KeyboardAndMouse::LASTINPUTINFO>()
                as u32,
            dwTime: 0,
        };
        if GetLastInputInfo(&mut info) == 0 {
            return 0;
        }
        let now = windows_sys::Win32::System::SystemInformation::GetTickCount();
        now.wrapping_sub(info.dwTime) / 1000
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == 0x00FF {
        // WM_INPUT
        let mut buf = [0u8; 128];
        let mut size = buf.len() as u32;
        let n = GetRawInputData(
            lp as *mut std::ffi::c_void,
            RID_INPUT,
            buf.as_mut_ptr() as *mut std::ffi::c_void,
            &mut size,
            std::mem::size_of::<RAWINPUTHEADER>() as u32,
        );
        if n != u32::MAX {
            let state = windows_sys::Win32::UI::WindowsAndMessaging::GetWindowLongPtrW(
                hwnd,
                windows_sys::Win32::UI::WindowsAndMessaging::GWLP_USERDATA,
            ) as *mut Capture;
            if !state.is_null() {
                feed_raw(&mut *state, buf.as_ptr());
            }
        }
        return 0;
    }
    if msg == WM_APP_TICK {
        let state = windows_sys::Win32::UI::WindowsAndMessaging::GetWindowLongPtrW(
            hwnd,
            windows_sys::Win32::UI::WindowsAndMessaging::GWLP_USERDATA,
        ) as *mut Capture;
        if !state.is_null() {
            (*state).tick(now_secs());
        }
        return 0;
    }
    DefWindowProcW(hwnd, msg, wp, lp)
}

/// 把一条 RAW 输入喂给聚合器。只关心键、按钮、滚轮、位移。
unsafe fn feed_raw(state: &mut Capture, buf: *const u8) {
    if PAUSED.load(Ordering::Relaxed) || state.locked {
        return;
    }
    let header = buf as *const RAWINPUTHEADER;
    match (*header).dwType {
        RIM_TYPEKEYBOARD => {
            let raw = buf as *const RAWINPUT;
            let vk = (*raw).data.keyboard.VKey;
            // 只统计按下，不统计抬起；0xFF 是「假键」
            if vk != 0 && vk < 0xFF {
                state.agg.key(vk as u8);
            }
        }
        RIM_TYPEMOUSE => {
            let raw = buf as *const RAWINPUT;
            let mouse = &(*raw).data.mouse;
            let buttons = mouse.Anonymous.ulButtons;
            if buttons & 0x0000_00FF != 0 || buttons & 0x0000_FF00 != 0 {
                state.agg.click();
            }
            if buttons & 0x0400 != 0 {
                // 滚轮
                let delta = (mouse.Anonymous.ulButtons >> 16) as u16 as i16 as i32;
                state.agg.wheel(if delta == 0 { 1 } else { delta / 120 });
            }
            state.agg.movement(mouse.lLastX, mouse.lLastY);
        }
        _ => {}
    }
}

fn start_thread(db_path: PathBuf, offset: i64) -> Option<Handle> {
    let stop = Arc::new(AtomicBool::new(false));
    let stop_thread = Arc::clone(&stop);
    let hwnd_slot = Arc::new(AtomicUsize::new(0));
    let hwnd_out = Arc::clone(&hwnd_slot);

    let thread = std::thread::Builder::new()
        .name("stats-capture".into())
        .stack_size(512 * 1024)
        .spawn(move || unsafe {
            crate::stats::set_local_offset(offset);
            let class = wide("NetSpeedTaskbarRs.StatsCapture");
            let instance = GetModuleHandleW(std::ptr::null());
            let mut wc: WNDCLASSW = std::mem::zeroed();
            wc.lpfnWndProc = Some(wndproc);
            wc.hInstance = instance;
            wc.lpszClassName = class.as_ptr();
            if RegisterClassW(&wc) == 0 {
                return;
            }
            let hwnd = CreateWindowExW(
                0,
                class.as_ptr(),
                class.as_ptr(),
                WS_POPUP,
                0,
                0,
                0,
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                instance,
                std::ptr::null(),
            );
            if hwnd.is_null() {
                return;
            }
            hwnd_out.store(hwnd as usize, Ordering::SeqCst);

            let devices = [
                RAWINPUTDEVICE {
                    usUsagePage: 1,
                    usUsage: 6, // 键盘
                    dwFlags: RIDEV_INPUTSINK,
                    hwndTarget: hwnd,
                },
                RAWINPUTDEVICE {
                    usUsagePage: 1,
                    usUsage: 2, // 鼠标
                    dwFlags: RIDEV_INPUTSINK,
                    hwndTarget: hwnd,
                },
            ];
            if RegisterRawInputDevices(
                devices.as_ptr(),
                devices.len() as u32,
                std::mem::size_of::<RAWINPUTDEVICE>() as u32,
            ) == 0
            {
                DestroyWindow(hwnd);
                return;
            }

            let Ok(store) = Store::open(&db_path) else {
                DestroyWindow(hwnd);
                return;
            };
            let mut capture = Box::new(Capture::new(store));
            capture.app_minute = now_secs() - now_secs() % 60;
            capture.last_prune_day = 0;
            windows_sys::Win32::UI::WindowsAndMessaging::SetWindowLongPtrW(
                hwnd,
                windows_sys::Win32::UI::WindowsAndMessaging::GWLP_USERDATA,
                Box::into_raw(capture) as isize,
            );

            // 定时器线程：本项目里 SetTimer 不可靠，用线程投递
            let tick_stop = Arc::clone(&stop_thread);
            let tick_hwnd = hwnd as usize;
            std::thread::Builder::new()
                .name("stats-tick".into())
                .spawn(move || loop {
                    std::thread::sleep(std::time::Duration::from_millis(TICK_MS));
                    if tick_stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let target = tick_hwnd as HWND;
                    if PostMessageW(target, WM_APP_TICK, 0, 0) == 0 {
                        break;
                    }
                })
                .ok();

            RUNNING.store(true, Ordering::Relaxed);
            let mut msg: MSG = std::mem::zeroed();
            loop {
                let r = GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0);
                if r <= 0 || msg.message == WM_QUIT {
                    break;
                }
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            RUNNING.store(false, Ordering::Relaxed);

            // 收尾：注销设备、把当前分钟落库
            let devices = [
                RAWINPUTDEVICE {
                    usUsagePage: 1,
                    usUsage: 6,
                    dwFlags: RIDEV_REMOVE,
                    hwndTarget: std::ptr::null_mut(),
                },
                RAWINPUTDEVICE {
                    usUsagePage: 1,
                    usUsage: 2,
                    dwFlags: RIDEV_REMOVE,
                    hwndTarget: std::ptr::null_mut(),
                },
            ];
            let _ = RegisterRawInputDevices(
                devices.as_ptr(),
                devices.len() as u32,
                std::mem::size_of::<RAWINPUTDEVICE>() as u32,
            );
            let state = windows_sys::Win32::UI::WindowsAndMessaging::GetWindowLongPtrW(
                hwnd,
                windows_sys::Win32::UI::WindowsAndMessaging::GWLP_USERDATA,
            ) as *mut Capture;
            if !state.is_null() {
                let mut boxed = Box::from_raw(state);
                let now = now_secs();
                if let Some(minute) = boxed.agg.roll(now + 60) {
                    let _ = boxed.store.flush(&[minute]);
                }
                boxed.roll_app_minute(now + 60);
                windows_sys::Win32::UI::WindowsAndMessaging::SetWindowLongPtrW(
                    hwnd,
                    windows_sys::Win32::UI::WindowsAndMessaging::GWLP_USERDATA,
                    0,
                );
            }
            DestroyWindow(hwnd);
        })
        .ok()?;

    Some(Handle {
        stop,
        thread: Some(thread),
        hwnd: hwnd_slot,
    })
}

/// 启动采集。`db_path` 一般是 `%LOCALAPPDATA%\NetSpeedTaskbar\stats.db`。
pub fn start(db_path: PathBuf, local_offset: i64) -> Option<Handle> {
    if RUNNING.load(Ordering::Relaxed) {
        return None;
    }
    start_thread(db_path, local_offset)
}

/// 采集线程用来做单元测试的入口：不建窗口，直接把一条 RAW 数据喂进去
#[cfg(test)]
mod tests {
    use super::*;

    /// RAWINPUT 要求 8 字节对齐，普通数组不行（未对齐解引用会直接 abort）
    #[repr(C, align(8))]
    struct Aligned([u8; 48]);

    fn key_event(vk: u16) -> Aligned {
        let mut buf = Aligned([0u8; 48]);
        unsafe {
            let header = buf.0.as_mut_ptr() as *mut RAWINPUTHEADER;
            (*header).dwType = RIM_TYPEKEYBOARD;
            (*header).dwSize = 40;
            let raw = buf.0.as_mut_ptr() as *mut RAWINPUT;
            (*raw).data.keyboard.VKey = vk;
        }
        buf
    }

    #[test]
    fn away_and_locked_are_excluded_by_thresholds() {
        // 刚动过鼠标：都算
        assert_eq!(should_count(5, false), (true, true));
        // 空闲 5 分钟：还算前台，但不算有效活跃
        assert_eq!(should_count(300, false), (true, false));
        // 空闲 20 分钟：人不在，连前台时长也不记
        assert_eq!(should_count(1_200, false), (false, false));
        // 锁屏：什么都不算（哪怕刚敲过键）
        assert_eq!(should_count(0, true), (false, false));
        // 边界：正好 15 分钟按「不在」处理
        assert_eq!(should_count(AWAY_THRESHOLD_SECS, false), (false, false));
        assert_eq!(should_count(AWAY_THRESHOLD_SECS - 1, false), (true, false));
        assert_eq!(should_count(IDLE_THRESHOLD_SECS - 1, false), (true, true));
    }

    #[test]
    fn lock_screen_and_shell_processes_are_skipped() {
        assert!(counted_exe("Code.exe"));
        assert!(counted_exe("chrome.exe"));
        assert!(!counted_exe("LockApp.exe"));
        assert!(!counted_exe("LogonUI.exe"));
        assert!(!counted_exe("winlogon.exe"));
        assert!(!counted_exe("ShellExperienceHost.exe"));
    }

    #[test]
    fn locked_state_drops_input() {
        let path = std::env::temp_dir().join(format!("nst-stats-lock-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let store = Store::open(&path).expect("open");
        let mut capture = Capture::new(store);
        PAUSED.store(false, Ordering::Relaxed);
        capture.locked = true;
        let buf = key_event(0x41);
        unsafe { feed_raw(&mut capture, buf.0.as_ptr()) };
        assert_eq!(capture.agg.snapshot()[0x41], 0, "锁屏时的按键不该计数");
        capture.locked = false;
        unsafe { feed_raw(&mut capture, buf.0.as_ptr()) };
        assert_eq!(capture.agg.snapshot()[0x41], 1);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn raw_key_lands_in_aggregator() {
        let path = std::env::temp_dir().join(format!("nst-stats-test-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let store = Store::open(&path).expect("open");
        let mut capture = Capture::new(store);
        PAUSED.store(false, Ordering::Relaxed);
        let buf = key_event(0x41);
        unsafe { feed_raw(&mut capture, buf.0.as_ptr()) };
        assert_eq!(capture.agg.snapshot()[0x41], 1);
        let _ = std::fs::remove_file(&path);
    }
}
