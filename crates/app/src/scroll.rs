//! 滚动截图：选区固定，程序自动滚（默认）或用户自己滚，只负责「抓帧 + 按重叠拼成长图」。
//!
//! 流程：编辑窗点「滚动截图」→ 关掉编辑窗、按那块区域起一个会话
//! → 选区外套一圈蓝框 + 选区里下沿浮一个胶囊（✓ 结束 / × 放弃）
//! → 自动模式：程序用 `SendInput` 投真实滚轮，按「保持约 20% 重叠」自适应步长；
//!   用户自己滚（真实滚轮）时自动让位 1.5 秒，之后接着滚；
//!   到底/停滞就驻留，等用户点 ✓（不再硬滚，也不直接收起会话）
//! → 用行签名 + 逐像素比对找重叠，只接新行；最后用拼好的长图回到编辑窗。
//!
//! 自动滚动/固定栏/多频带匹配的思路参考 Tools3000 的 `ScrollCapture`（GPL-3.0），
//! 这里按我们自己这套「行签名 + 像素核对」重写，代码为独立实现。

use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU8, AtomicUsize, Ordering};

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use std::ffi::c_void;
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CreateCompatibleDC, CreateDIBSection, CreateFontW, CreateSolidBrush, DeleteDC,
    DeleteObject, DrawTextW, EndPaint, FillRect, GetDC, InvalidateRect, ReleaseDC, SelectObject,
    SetBkMode, SetStretchBltMode, SetTextColor, StretchBlt, BITMAPINFO, BITMAPINFOHEADER,
    CLEARTYPE_QUALITY, DEFAULT_CHARSET, DT_CENTER, DT_LEFT, DT_SINGLELINE, DT_VCENTER, HALFTONE,
    HBITMAP, HDC, HGDIOBJ, PAINTSTRUCT, SRCCOPY,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, SendInput, UnregisterHotKey, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_WHEEL,
    MOUSEINPUT, MOD_NOREPEAT,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetCursorPos, LoadCursorW, PostMessageW,
    RegisterClassW, IDC_ARROW, WM_DESTROY, WM_LBUTTONUP, WM_PAINT, WNDCLASSW, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP, WS_VISIBLE,
};

use crate::shot::{capture_rect, s, Bitmap};
use crate::theme::{ui_face, wide};

const DT_NOPREFIX: u32 = 0x0800;

const BORDER: i32 = 3;
const CHIP_W: i32 = 300;
const CHIP_H: i32 = 62;
const BORDER_CLASS: &str = "NetSpeedTaskbarRs.ScrollBorder";
const PREVIEW_CLASS: &str = "NetSpeedTaskbarRs.ScrollPreview";
/// 右侧缩略图窗口宽 / 高
const THUMB_W: i32 = 150;
const PREVIEW_H: i32 = 420;
const CHIP_CLASS: &str = "NetSpeedTaskbarRs.ScrollChip";
const HOTKEY_STOP: i32 = 0x5C01;

/// 每行抽 16 段算一个灰度签名
const SIG: usize = 16;

/// 长图能占多少内存（BGRA）。原来按「1200 万像素」卡死，窄选区能拼 2 万行、
/// 宽选区只有 6 千行；改成按字节预算后，宽度只影响能拼多长，不再有固定的行数上限。
const MAX_CANVAS_BYTES: i64 = 256 * 1024 * 1024;

/// 接缝混合用的重叠行数：接新内容前，把这 N 行和长图最后 N 行按权重混一下，
/// 误差不到 1px 的接缝就不会出现一条硬线（完全对齐时混合结果和原值相同，不会糊）
const SEAM_BLEND_ROWS: i32 = 3;

/// 滚动抓帧的节奏上下限：最快 30fps、最慢 8fps（滚得慢的时候没必要空转）
const MIN_SCROLL_INTERVAL_US: u64 = 33_000;
const MAX_SCROLL_INTERVAL_US: u64 = 125_000;

// ---------------------------------------------------------------- 自动滚动

/// 我们自己投的滚轮事件带的标记（"NSTS"）：将来要装钩子时能一眼认出这不是用户滚的。
/// 现在不装钩子（见 `AutoScroll::on_frame` 的注释），但标记照样打上，方便外部工具排查。
const WHEEL_TAG: usize = 0x4E53_5453;
/// 投一格的滚动量
const WHEEL_DELTA: i32 = 120;
/// 两次投滚轮之间留的时间：给页面动画 / 懒加载 / 平滑滚动的阻尼留够
const AUTO_WHEEL_GAP_MS: u64 = 260;
/// 目标步长占帧高的比例（0.8 = 滚掉 80%，留 20% 重叠给拼接器）
const AUTO_STEP_RATIO: f32 = 0.8;
/// 一轮最多投几格，最少几格
const AUTO_NOTCHES: (i32, i32) = (1, 6);
/// 内容位移超过「我投的那点量」的这么多倍，就认为用户自己滚了
const AUTO_TAKEOVER_RATIO: f32 = 2.0;
/// 用户介入后让位多久
const AUTO_YIELD_MS: u64 = 1_500;
/// 这么久没有新内容、且已经投过至少两轮，就判定到底并驻留
const AUTO_STALL_MS: u64 = 3_500;
/// 一轮自动滚动最多投多少轮（约 6 万像素的长图）
const AUTO_MAX_WHEELS: u32 = 400;

/// 设置里的「自动滚动长截图」。起会话时读一次，会话中途改设置不影响当前这次
static AUTO: AtomicBool = AtomicBool::new(true);

/// 由主窗口在启动和改设置时调用
pub fn set_auto(enabled: bool) {
    AUTO.store(enabled, Ordering::SeqCst);
}

/// 自动滚动的运行状态
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AutoState {
    /// 设置里关掉了：纯手动
    Off,
    /// 正在自动滚
    Rolling,
    /// 用户自己滚了，先让位
    Yielding,
    /// 到底/停滞，驻留等用户点 ✓
    AtEnd,
}

/// 这一轮该干什么
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AutoAction {
    Idle,
    /// 往下投 `notches` 格滚轮
    Wheel { notches: i32 },
}

/// 自动滚动的状态机（纯逻辑，时间由外部传入，单测直接喂毫秒数）
pub struct AutoScroll {
    enabled: bool,
    state: AutoState,
    /// 下一轮最早什么时候能投
    next_ms: u64,
    /// 让位截止时间
    yield_until_ms: u64,
    /// 上次投了几格
    last_notches: i32,
    /// 「投一格滚多少行」的滑动估计：不同程序/缩放差别很大，只能边滚边学
    rows_per_notch: f32,
    /// 最近一次接上新内容的时间
    last_growth_ms: u64,
    /// 已经投了多少轮
    wheels: u32,
    /// 帧高（用来算 20% 重叠的目标步长）
    frame_h: i32,
}

impl AutoScroll {
    pub fn new(enabled: bool, frame_h: i32, now_ms: u64) -> Self {
        Self {
            enabled,
            state: if enabled { AutoState::Rolling } else { AutoState::Off },
            next_ms: now_ms,
            yield_until_ms: 0,
            last_notches: 0,
            rows_per_notch: 0.0,
            last_growth_ms: now_ms,
            wheels: 0,
            frame_h: frame_h.max(32),
        }
    }

    pub fn state(&self) -> AutoState {
        self.state
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// 设置改了（会话内也能改，立刻生效）
    pub fn set_enabled(&mut self, enabled: bool, now_ms: u64) {
        self.enabled = enabled;
        self.state = if enabled {
            AutoState::Rolling
        } else {
            AutoState::Off
        };
        self.next_ms = now_ms;
    }

    /// 每抓完一帧调一次。
    ///
    /// `rows` = 这一帧接进了多少行新内容；`up` = 这些内容是往上滚接进来的。
    ///
    /// 为什么不用低级鼠标钩子判断「用户介入」：钩子要在全局链里挂一层，任何卡顿都会
    /// 拖慢整台机器的鼠标（远控/游戏下尤其明显），而且我们要的是一个「别跟他抢」的
    /// 判断，不需要知道到底是滚轮、触摸板还是拖动滚动条。反过来看**内容位移**就够了：
    /// 我这一轮只投了 n 格，画面却一次跳了远超 n 格该有的量（或者干脆往上走了），
    /// 那一定是用户在滚，让位一会儿就是。
    pub fn on_frame(&mut self, pushed: Pushed, rows: i32, up: bool, now_ms: u64) {
        if rows > 0 {
            self.last_growth_ms = now_ms;
            if !self.enabled {
                return;
            }
            if up {
                self.yield_to_user(now_ms);
                return;
            }
            let expected = if self.last_notches > 0 && self.rows_per_notch > 0.0 {
                self.last_notches as f32 * self.rows_per_notch
            } else {
                0.0
            };
            if expected > 0.0 && rows as f32 > expected * AUTO_TAKEOVER_RATIO {
                // 用户滚得比我投的猛：让位
                self.yield_to_user(now_ms);
                return;
            }
            // 学「一格滚多少行」（只在我投过滚轮之后才学）
            if self.last_notches > 0 && rows > 0 {
                let observed = rows as f32 / self.last_notches as f32;
                self.rows_per_notch = if self.rows_per_notch <= 0.0 {
                    observed
                } else {
                    self.rows_per_notch * 0.7 + observed * 0.3
                };
            }
            // 驻留状态下又出现了新内容（懒加载 / 用户自己接着滚）：回到自动滚
            if self.state == AutoState::AtEnd {
                self.state = AutoState::Rolling;
                self.next_ms = now_ms + AUTO_WHEEL_GAP_MS;
            }
        } else if pushed == Pushed::Unchanged && self.state == AutoState::Rolling {
            // 没动是正常的（等动画），不用做什么
        }
    }

    fn yield_to_user(&mut self, now_ms: u64) {
        self.yield_until_ms = now_ms + AUTO_YIELD_MS;
        if self.state != AutoState::AtEnd {
            self.state = AutoState::Yielding;
        }
    }

    /// 这一轮该不该投滚轮
    pub fn action(&mut self, now_ms: u64) -> AutoAction {
        if !self.enabled {
            self.state = AutoState::Off;
            return AutoAction::Idle;
        }
        if self.state == AutoState::AtEnd {
            return AutoAction::Idle;
        }
        if now_ms < self.yield_until_ms {
            self.state = AutoState::Yielding;
            return AutoAction::Idle;
        }
        if self.state == AutoState::Yielding {
            self.state = AutoState::Rolling;
        }
        if now_ms < self.next_ms {
            return AutoAction::Idle;
        }
        // 到底/停滞：投过至少两轮、又有一段时间没有新内容
        if self.wheels >= 2 && now_ms.saturating_sub(self.last_growth_ms) >= AUTO_STALL_MS {
            self.state = AutoState::AtEnd;
            return AutoAction::Idle;
        }
        if self.wheels >= AUTO_MAX_WHEELS {
            self.state = AutoState::AtEnd;
            return AutoAction::Idle;
        }
        let notches = self.notches_for_target();
        self.last_notches = notches;
        self.wheels += 1;
        self.next_ms = now_ms + AUTO_WHEEL_GAP_MS;
        AutoAction::Wheel { notches }
    }

    /// 这一轮投 `notches` 格，理论上会滚多少行。还没学到「一格滚多少行」时返回 0
    /// （拼接器那边就只约束方向、不约束幅度）。
    pub fn expected_rows(&self, notches: i32) -> i32 {
        if self.rows_per_notch > 1.0 && notches > 0 {
            (notches as f32 * self.rows_per_notch).round() as i32
        } else {
            0
        }
    }

    /// 按「这一步想滚掉 80% 帧高」折算成滚轮格数；还没学到比例时先投 2 格
    fn notches_for_target(&self) -> i32 {
        let target = self.frame_h as f32 * AUTO_STEP_RATIO;
        let raw = if self.rows_per_notch > 1.0 {
            target / self.rows_per_notch
        } else {
            2.0
        };
        (raw.round() as i32).clamp(AUTO_NOTCHES.0, AUTO_NOTCHES.1)
    }
}

/// 往光标下面的那个窗口投真实滚轮（`SendInput`）。
///
/// 用真实输入而不是 `PostMessage(WM_MOUSEWHEEL)`：浏览器和 Electron 会忽略
/// 不是从输入队列来的滚轮消息（Chromium 走自己的合成事件管线），
/// 这也是之前「自动滚动在网页上没反应」的根因。
fn send_wheel(notches: i32) -> bool {
    if notches <= 0 {
        return false;
    }
    let mut cursor = POINT { x: 0, y: 0 };
    unsafe {
        if GetCursorPos(&mut cursor) == 0 {
            return false;
        }
    }
    let input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: 0,
                dy: 0,
                // 负数是往下滚
                mouseData: (-WHEEL_DELTA * notches) as u32,
                dwFlags: MOUSEEVENTF_WHEEL,
                time: 0,
                dwExtraInfo: WHEEL_TAG,
            },
        },
    };
    unsafe { SendInput(1, &input, std::mem::size_of::<INPUT>() as i32) == 1 }
}

static ACTIVE: AtomicBool = AtomicBool::new(false);
static STOP: AtomicBool = AtomicBool::new(false);
/// 点的是 ✓（要长图）还是 ×（回原图）
static CONFIRM: AtomicBool = AtomicBool::new(false);
/// 已拼到多少行（UI 上显示）
static APPENDED: AtomicUsize = AtomicUsize::new(0);
/// 胶囊上那句提示：0 = 等你滚，1 = 正在接，2 = 对不上要回滚，3 = 到上限
static HINT: AtomicU8 = AtomicU8::new(0);
static CHIP: AtomicIsize = AtomicIsize::new(0);
static BORDER_HWND: AtomicIsize = AtomicIsize::new(0);
/// 右侧缩略图窗口
static PREVIEW: AtomicIsize = AtomicIsize::new(0);
/// 缩略图刷新节流用：上次刷新的时间点（毫秒）与调用次数
static THUMB_CALLS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static LAST_THUMB_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
/// 缩略图像素（宽, 高, BGRA），由抓帧线程写、预览窗口读
static THUMB: std::sync::Mutex<Option<(i32, i32, std::sync::Arc<Vec<u8>>)>> =
    std::sync::Mutex::new(None);
/// 胶囊是不是压在选区里
static INNER: AtomicBool = AtomicBool::new(false);
static mut PANEL: HWND = std::ptr::null_mut();
static mut REGION: (i32, i32, i32, i32) = (0, 0, 0, 0);

// ---------------------------------------------------------------- 拼接


// ---------------------------------------------------------------- 位移匹配
//
// 下面这段是 LightScroll 的匹配器思路（MIT，Copyright (c) 2026 kodaihaoshen-chn，
// https://github.com/kodaihaoshen-chn/lightscroll ，src/CaptureCore.cs），按我们这边的
// Bitmap 重写：每行抽 24~96 段灰度做签名、对比度不足的行不参与打分、误差按像素截断
// 再加坏行惩罚、粗搜一遍再精算一遍，并且**歧义时明确拒绝**而不是瞎猜一个位移。

/// 一帧的行签名：每行若干段灰度 + 这一行「有没有内容」
struct Signature {
    columns: usize,
    pixels: Vec<u8>,
    active: Vec<bool>,
}

impl Signature {
    fn from_bitmap(bitmap: &Bitmap) -> Self {
        let width = bitmap.width.max(1) as usize;
        let height = bitmap.height.max(0) as usize;
        let columns = (width / 3).clamp(24, 96);
        let mut pixels = vec![0u8; height * columns];
        let mut active = vec![false; height];
        for y in 0..height {
            let row = y * width * 4;
            let mut lo = 255i32;
            let mut hi = 0i32;
            for x in 0..columns {
                let sx = 3 + x * width.saturating_sub(7) / (columns - 1).max(1);
                let mut sum = 0i32;
                for k in -1i32..=1 {
                    let px = (sx as i32 + k).clamp(0, width as i32 - 1) as usize;
                    let i = row + px * 4;
                    let b = bitmap.pixels.get(i).copied().unwrap_or(0) as i32;
                    let g = bitmap.pixels.get(i + 1).copied().unwrap_or(0) as i32;
                    let r = bitmap.pixels.get(i + 2).copied().unwrap_or(0) as i32;
                    sum += (b * 29 + g * 150 + r * 77) >> 8;
                }
                let v = (sum / 3).clamp(0, 255) as u8;
                pixels[y * columns + x] = v;
                lo = lo.min(v as i32);
                hi = hi.max(v as i32);
            }
            active[y] = hi - lo >= 16;
        }
        Self {
            columns,
            pixels,
            active,
        }
    }

    fn height(&self) -> i32 {
        self.active.len() as i32
    }
}

/// 这一帧相对上一帧的结论
#[derive(Debug, Clone, Copy)]
enum Motion {
    /// 没动
    Same,
    /// 内容往上走（往下滚）了多少行，误差
    Down(i32, f32),
    /// 内容往下走（往上滚）了多少行，误差。带上行数才能前插——
    /// 只判断方向的话，往上滚露出来的那几行就只能在长图里找位置，
    /// 而它们本来就在长图上面，永远找不到，于是整段丢掉。
    Up(i32, f32),
    /// 重复行导致两个位移分不清，宁可拒绝
    Ambiguous(f32),
    /// 对不上
    Lost(f32),
}

/// 两段签名在给定位移下的误差（越小越像）
#[allow(dead_code)] // 测试里按「整帧匹配」的入口
fn signature_score(a: &Signature, b: &Signature, shift: i32, samples: i32) -> (f32, i32) {
    signature_score_skipping(a, b, shift, samples, 0, 0)
}

/// 同上，但可以跳过顶部/底部的若干行。
/// 顶部固定栏（吸顶导航）不跟着内容走，拿它参与打分只会把位移拉偏；
/// 底部固定栏同理，而且它根本不该被拼进长图。
fn signature_score_skipping(
    a: &Signature,
    b: &Signature,
    shift: i32,
    samples: i32,
    skip_top: i32,
    skip_bottom: i32,
) -> (f32, i32) {
    if a.columns != b.columns || a.pixels.len() != b.pixels.len() {
        return (1000.0, 0);
    }
    let height = a.height();
    let overlap = height - shift.abs();
    if overlap < 8 {
        return (1000.0, 0);
    }
    let skip_top = skip_top.clamp(0, overlap / 3);
    let skip_bottom = skip_bottom.clamp(0, overlap / 3);
    let first_row = skip_top.max(4);
    let last_row = overlap - skip_bottom.min(overlap / 3) - 4;
    if last_row - first_row < 16 {
        return (1000.0, 0);
    }
    let ay = shift.max(0) as usize;
    let by = (-shift).max(0) as usize;
    let step = (((last_row - first_row) / samples.max(1)).max(1)) as usize;
    let columns = a.columns;
    let mut sum = 0f64;
    let mut bad = 0i32;
    let mut informative = 0i32;
    let mut first = -1i32;
    let mut last = 0i32;
    let mut y = first_row as usize;
    let end = last_row as usize;
    while y < end {
        let ai = (ay + y) * columns;
        let bi = (by + y) * columns;
        if !a.active[ay + y] && !b.active[by + y] {
            y += step;
            continue;
        }
        let mut diff = 0i64;
        for x in 0..columns {
            let d = a.pixels[ai + x] as i64 - b.pixels[bi + x] as i64;
            diff += d.unsigned_abs().min(60) as i64;
        }
        let row = diff as f64 / columns as f64;
        sum += row;
        if row > 5.0 {
            bad += 1;
        }
        informative += 1;
        if first < 0 {
            first = y as i32;
        }
        last = y as i32;
        y += step;
    }
    if informative < 4 || last - first < 40.min(overlap / 3) {
        return (1000.0, informative);
    }
    (
        (sum / informative as f64 + bad as f64 / informative as f64 * 2.0) as f32,
        informative,
    )
}

/// 判断这一帧相对上一帧滚了没有、往哪滚、滚了多少
#[allow(dead_code)] // 测试里按「整帧匹配」的入口
fn find_motion(a: &Signature, b: &Signature) -> Motion {
    find_motion_skipping(a, b, 0, 0)
}

/// 同 `find_motion`，但打分时跳过顶部/底部的固定栏
fn find_motion_skipping(a: &Signature, b: &Signature, skip_top: i32, skip_bottom: i32) -> Motion {
    let score = |a: &Signature, b: &Signature, shift: i32, samples: i32| {
        signature_score_skipping(a, b, shift, samples, skip_top, skip_bottom)
    };
    if a.columns != b.columns || a.pixels.len() != b.pixels.len() {
        return Motion::Lost(1000.0);
    }
    let (same, _) = score(a, b, 0, 100);
    if same < 0.55 {
        return Motion::Same;
    }
    // 整片空白的两帧：签名全是同一个值，直接当没动
    if same >= 1000.0 {
        let mut diff = 0u64;
        for i in (0..a.pixels.len()).step_by(3) {
            diff += (a.pixels[i] as i32 - b.pixels[i] as i32).unsigned_abs() as u64;
        }
        if diff < (a.pixels.len() / 3) as u64 {
            return Motion::Same;
        }
    }
    let height = a.height();
    // 位移搜索上限：至少留 16 行重叠（小选区也得能搜到「一屏 80%」的位移）。
    // 原来是硬性留 100 行，126 行高的选区只能搜到 26 行，62 行的滚轮步长根本搜不到，
    // 于是每一帧都判 Lost——真机上也一样（选区矮、步长大时会「怎么滚都不加」）。
    let keep = 16.max(height / 8);
    let maximum = height - keep;
    if maximum <= 0 {
        return Motion::Lost(1000.0);
    }
    let mut scores = vec![1000f32; (maximum + 1) as usize];
    let mut best = 1000f32;
    let mut displacement = 0;
    for d in 1..=maximum {
        let (error, _) = score(a, b, d, 64);
        scores[d as usize] = error;
        if error < best {
            best = error;
            displacement = d;
        }
    }
    if best < 3.2 && best + 0.35 < same {
        let mut alternative = 1000f32;
        for d in 1..=maximum {
            if (d - displacement).abs() > 4 {
                alternative = alternative.min(scores[d as usize]);
            }
        }
        // 重复行：两个位移一样像，就不猜
        if alternative < best + 0.65 {
            return Motion::Ambiguous(best);
        }
        let (precise, _) = score(a, b, displacement, 180);
        if precise < 3.2 {
            return Motion::Down(displacement, precise);
        }
    }
    let mut reverse = 1000f32;
    let mut reverse_shift = 0;
    for d in 1..=maximum {
        let (error, _) = score(a, b, -d, 40);
        if error < reverse {
            reverse = error;
            reverse_shift = d;
        }
    }
    if reverse < 2.2 && reverse + 0.5 < same {
        return Motion::Up(reverse_shift, reverse);
    }
    Motion::Lost(best)
}

// ---------------------------------------------------------------- 多频带共识匹配
//
// 思路参考 Tools3000 的 ScrollCapture（GPL-3.0）：把画面横着切几段，每段各自算位移，
// 多数一致才采信；代码按我们这套行签名独立实现。
//
// 为什么需要它：页面里常有一模一样的卡片（列表项、代码行、表格行），整帧找一个最优位移时
// 会出现「错 40 行也一样像」，于是被判成歧义、这一帧白抓。可是**同一时刻，三个条带想要的
// 位移往往只有一个能让它们同时对上**——错位的那个位移只有某个条带碰巧对得上。

/// 在 [y0, y1) 这个横向条带里，位移 shift 的平均误差
fn band_score(a: &Signature, b: &Signature, shift: i32, y0: i32, y1: i32) -> (f32, i32) {
    if a.columns != b.columns || a.pixels.len() != b.pixels.len() {
        return (1000.0, 0);
    }
    let height = a.height();
    let overlap = height - shift.abs();
    if overlap < 8 {
        return (1000.0, 0);
    }
    let y0 = y0.max(4).min(overlap - 4);
    let y1 = y1.max(y0 + 1).min(overlap - 4);
    if y1 - y0 < 12 {
        return (1000.0, 0);
    }
    let ay = shift.max(0) as usize;
    let by = (-shift).max(0) as usize;
    let columns = a.columns;
    let step = (((y1 - y0) / 24).max(1)) as usize;
    let mut sum = 0f64;
    let mut count = 0i32;
    let mut y = y0 as usize;
    let end = y1 as usize;
    while y < end {
        let ai = (ay + y) * columns;
        let bi = (by + y) * columns;
        if a.active[ay + y] || b.active[by + y] {
            let mut diff = 0i64;
            for x in 0..columns {
                let d = a.pixels[ai + x] as i64 - b.pixels[bi + x] as i64;
                diff += d.unsigned_abs().min(60) as i64;
            }
            sum += diff as f64 / columns as f64;
            count += 1;
        }
        y += step;
    }
    if count < 4 {
        return (1000.0, 0);
    }
    ((sum / count as f64) as f32, count)
}

/// 一个条带的最优位移：只有「明显比第二好位置更像」才返回，否则当作这条带说不清
fn band_shift(a: &Signature, b: &Signature, y0: i32, y1: i32, maximum: i32) -> Option<(i32, f32)> {
    let mut best = (0i32, 1000f32);
    let mut runner_up = 1000f32;
    for d in 1..=maximum {
        let (error, _) = band_score(a, b, d, y0, y1);
        if error < best.1 {
            if best.0 != 0 && (d - best.0).abs() > 3 {
                runner_up = runner_up.min(best.1);
            }
            best = (d, error);
        } else if best.0 != 0 && (d - best.0).abs() > 3 {
            runner_up = runner_up.min(error);
        }
    }
    if best.0 == 0 || best.1 > 2.5 {
        return None;
    }
    if runner_up < best.1 + 0.4 {
        return None;
    }
    Some(best)
}

/// 三个条带各自算位移，至少两个一致才采信；一致时取中位数
fn consensus_motion(
    a: &Signature,
    b: &Signature,
    skip_top: i32,
    skip_bottom: i32,
) -> Option<(i32, f32)> {
    let height = a.height();
    if height < 90 {
        return None;
    }
    let top = skip_top.clamp(0, height / 4);
    let bottom = skip_bottom.clamp(0, height / 4);
    let usable = height - top - bottom;
    if usable < 90 {
        return None;
    }
    let maximum = (usable - usable / 4).max(8);
    let bands = [
        (top, top + usable / 3),
        (top + usable * 2 / 5, top + usable * 3 / 5),
        (top + usable * 2 / 3, top + usable),
    ];
    let mut votes: Vec<(i32, f32)> = Vec::new();
    for (y0, y1) in bands {
        if let Some(found) = band_shift(a, b, y0, y1, maximum) {
            votes.push(found);
        }
    }
    if votes.len() < 2 {
        return None;
    }
    // 两个位移相差 ≤2 才算一致
    for (index, (shift, score)) in votes.iter().enumerate() {
        for (other_shift, other_score) in votes.iter().skip(index + 1) {
            if (shift - other_shift).abs() <= 2 {
                let value = (*shift + *other_shift) / 2;
                return Some((value, score.min(*other_score)));
            }
        }
    }
    None
}

fn row_sig(bitmap: &Bitmap, row: i32) -> [u8; SIG] {
    let mut out = [0u8; SIG];
    let width = bitmap.width.max(1);
    for (index, slot) in out.iter_mut().enumerate() {
        let x0 = (index as i32 * width) / SIG as i32;
        let x1 = (((index + 1) as i32 * width) / SIG as i32).max(x0 + 1);
        let mut sum = 0u32;
        let mut count = 0u32;
        for x in x0..x1.min(width) {
            let offset = ((row * width + x) * 4) as usize;
            if offset + 2 >= bitmap.pixels.len() {
                continue;
            }
            let pixel = &bitmap.pixels[offset..offset + 3];
            sum += (pixel[0] as u32 + pixel[1] as u32 + pixel[2] as u32) / 3;
            count += 1;
        }
        *slot = if count > 0 { (sum / count) as u8 } else { 0 };
    }
    out
}

/// 两段行签名的去均值相关系数（每 4 行取一行降开销）
fn correlation(a: &[[u8; SIG]], b: &[[u8; SIG]], k: i32) -> f32 {
    let mut sa = 0f64;
    let mut sb = 0f64;
    let mut saa = 0f64;
    let mut sbb = 0f64;
    let mut sab = 0f64;
    let mut n = 0f64;
    for (row, (x, y)) in a.iter().zip(b.iter()).take(k as usize).enumerate() {
        if row % 4 != 0 {
            continue;
        }
        for (p, q) in x.iter().zip(y.iter()) {
            let (p, q) = (*p as f64, *q as f64);
            sa += p;
            sb += q;
            saa += p * p;
            sbb += q * q;
            sab += p * q;
            n += 1.0;
        }
    }
    if n < 1.0 {
        return 0.0;
    }
    let ma = sa / n;
    let mb = sb / n;
    let va = (saa / n - ma * ma).max(0.0);
    let vb = (sbb / n - mb * mb).max(0.0);
    if va < 1e-6 || vb < 1e-6 {
        return 0.0;
    }
    let cov = sab / n - ma * mb;
    (cov / (va.sqrt() * vb.sqrt())) as f32
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Pushed {
    /// 接进了新内容
    Appended,
    /// 跟上一帧一样（没滚动）
    Unchanged,
    /// 找不到重叠：滚太快 / 内容变了
    Lost,
}

/// 一次滚动的统计：出问题时靠这几个数判断是「没抓到」还是「没对上」
#[derive(Default, Clone, Copy)]
pub struct StitchStats {
    /// 抓到的帧数
    pub frames: u32,
    /// 接上新内容的帧数
    pub appended: u32,
    /// 跟上一帧一样（没滚动）
    pub unchanged: u32,
    /// 对不上（滚太快 / 内容变了）
    pub lost: u32,
    /// 两帧之间没重叠、直接跳过去的行数（这部分内容确实丢了）
    pub gap_rows: i64,
    /// 往上滚前插的帧数（往上滚也算接上新内容，但单独计一笔方便排查）
    pub prepended: u32,
}

/// 两行像素是否完全一样（固定栏检测用）
fn rows_equal(a: &Bitmap, a_row: i32, b: &Bitmap, b_row: i32) -> bool {
    if a.width != b.width || a_row < 0 || b_row < 0 {
        return false;
    }
    let stride = (a.width * 4) as usize;
    let ia = (a_row as usize) * stride;
    let ib = (b_row as usize) * stride;
    if ia + stride > a.pixels.len() || ib + stride > b.pixels.len() {
        return false;
    }
    a.pixels[ia..ia + stride] == b.pixels[ib..ib + stride]
}

/// 找出「上一帧和这一帧完全没动的那一截」——顶部固定栏 / 底部固定栏。
///
/// 判据很简单：画面在滚（调用方已经确认过有位移），但顶上（或底下）连续几十行
/// 逐字节一样，那这几十行就是吸顶导航 / 悬浮工具条，它们不跟着内容走。
/// 返回 (顶部行数, 底部行数)，都限制在帧高的 1/3 以内。
fn detect_fixed_bars(prev: &Bitmap, cur: &Bitmap) -> (i32, i32) {
    if prev.width != cur.width || prev.height != cur.height {
        return (0, 0);
    }
    let height = cur.height;
    if height < 120 {
        return (0, 0);
    }
    // 整帧一样 = 没滚动，这时候「全都一样」不是固定栏，别把整屏当成导航栏剪掉
    let sample = [height / 4, height / 2, height * 3 / 4];
    if sample.iter().all(|row| rows_equal(prev, *row, cur, *row)) {
        return (0, 0);
    }
    let limit = (height / 3).max(1);
    const MIN_BAR: i32 = 16;

    let mut top = 0;
    while top < limit && rows_equal(prev, top, cur, top) {
        top += 1;
    }
    // 顶栏下面那一行必须真的不一样，且不能一路顶到 limit（那说明整屏都没动）
    if top < MIN_BAR
        || top >= limit
        || top >= height - 1
        || rows_equal(prev, top, cur, top)
    {
        top = 0;
    }

    let mut bottom = 0;
    while bottom < limit && rows_equal(prev, height - 1 - bottom, cur, height - 1 - bottom) {
        bottom += 1;
    }
    if bottom < MIN_BAR
        || bottom >= limit
        || bottom >= height - 1
        || rows_equal(prev, height - 2 - bottom, cur, height - 2 - bottom)
        || bottom + top >= height - 16
    {
        bottom = 0;
    }
    // 上下都占满就不像固定栏，像「整屏没动」
    if top > 0 && bottom > 0 && top + bottom > height / 2 {
        return (0, 0);
    }
    (top, bottom)
}

pub struct Stitcher {
    width: i32,
    frame_h: i32,
    image: Bitmap,
    sigs: Vec<[u8; SIG]>,
    /// 长图最多这么多行，超了就收工（省内存）
    max_rows: i32,
    /// 上一次 push 找到的重叠（行数, 差异 *100），排查用
    pub last_best: Option<(i32, u32)>,
    /// 上一帧原图：用它和当前帧算「这一下滚了多少、往哪滚」，
    /// 比拿长图去猜方向靠谱（长图内容重复时两个方向都能对上，就会拼重）
    prev: Option<Bitmap>,
    /// 当前帧顶端落在长图的第几行（显示区顶端在长图里的位置）。
    /// 负数 = 往上滚越过了长图起点。
    pub last_top: i32,
    /// 顶部固定栏高度（吸顶导航）：不参与位移打分，也不会被重复拼进长图
    skip_top: i32,
    /// 底部固定栏高度：永远不拼进长图
    skip_bottom: i32,
    /// 固定栏已经探过多少帧（探明白就不再花这个开销）
    bar_probes: u32,
    /// 上一次成功拼接的滚动方向（1 下 / -1 上），用来数「来回抖」次数
    last_direction: i32,
    /// 连续换向却对不上的次数
    flip_streak: u32,
    /// 自动滚动投完滚轮后的期望位移方向（1 下 / -1 上 / 0 没有预期）
    expect_dir: i32,
    /// 期望位移的行数；0 = 只知道方向、不知道幅度（还没学到「一格滚多少行」）
    expect_rows: i32,
    /// 这一轮期待还能用几帧（一次投递之后可能连抓到两三帧）
    expect_frames: u32,
    /// 上一帧的签名（和 prev 配套：省得每帧都重算上一帧的签名）
    prev_signature: Option<Signature>,
    /// 累计统计（收尾时打一条日志）
    pub stats: StitchStats,
}

impl Stitcher {
    pub fn new(first: Bitmap) -> Self {
        let width = first.width;
        let frame_h = first.height;
        let max_rows = ((MAX_CANVAS_BYTES / (width.max(1) as i64 * 4)).clamp(2000, 300_000)) as i32;
        let sigs = (0..first.height).map(|y| row_sig(&first, y)).collect();
        // 首帧本身就是「上一帧」，这样第一次 push 就能算位移
        let prev = Some(first.clone());
        let prev_signature = Some(Signature::from_bitmap(&first));
        Self {
            width,
            frame_h,
            image: first,
            sigs,
            max_rows,
            last_best: None,
            prev,
            last_top: 0,
            skip_top: 0,
            skip_bottom: 0,
            bar_probes: 0,
            last_direction: 0,
            flip_streak: 0,
            expect_dir: 0,
            expect_rows: 0,
            expect_frames: 0,
            prev_signature,
            stats: StitchStats::default(),
        }
    }

    pub fn image(&self) -> &Bitmap {
        &self.image
    }

    pub fn height(&self) -> i32 {
        self.image.height
    }

    pub fn full(&self) -> bool {
        self.image.height >= self.max_rows
    }

    /// 自动滚动刚投完一轮滚轮：把「这一轮应该往哪滚、滚多少」告诉拼接器。
    ///
    /// 为什么需要这个：投滚轮是**我们自己**干的，方向和幅度本来就知道；而编号只差
    /// 几位的重复内容（表格、代码、聊天记录）里，图像匹配会把「往下滚」判成
    /// 「往上滚」——一旦走了前插，长图顺序就彻底乱了（真机上出现过
    /// 0094 → 0083 → 0037 这种回退）。有了预期，这种错误从几何上就不成立，
    /// 不再依赖阈值去猜。
    ///
    /// `rows` 传 0 表示还没学到「一格滚多少行」，这时只约束方向。
    pub fn expect_scroll(&mut self, direction: i32, rows: i32) {
        let dir = direction.signum();
        // 上一轮预期还没被消耗完（中间几帧被丢了）：说明「从最后一帧被接受的内容到现在」
        // 已经累计滚了更多，预期要累加。否则滚快了会一直被判成「不符预期」永远接不上。
        if self.expect_dir == dir && self.expect_rows > 0 && rows > 0 && self.expect_frames > 0 {
            self.expect_rows += rows;
        } else {
            self.expect_rows = rows.max(0);
        }
        self.expect_dir = dir;
        // 一次投递之后可能连抓到两三帧，允许按剩余量衰减
        self.expect_frames = 3;
    }

    /// 让位给用户手动滚（或自动滚动关掉）：不再约束方向，只要求单次位移不超一屏
    pub fn drop_expectation(&mut self) {
        self.expect_dir = 0;
        self.expect_rows = 0;
        self.expect_frames = 0;
    }

    /// 最终定稿的位移（`top - last_top`）是否允许。
    ///
    /// 只查 `motion` 不够：`anchor_top` 会在长图里「锚」到一段长得一样的内容上，
    /// 给出一个和位移估计完全不同的 top（重复内容最容易这样），所以定稿这一步
    /// 必须再查一遍方向和幅度。
    fn delta_allowed(&self, delta: i32) -> bool {
        // 往回跳超过一屏不可能（画面没有那么多重叠）；往下跳超过一屏是正常的
        // ——用户一把拉到底，新帧和长图根本不重叠，只能接在末尾
        if delta < 0 && delta.abs() > self.frame_h - 24 {
            return false;
        }
        if self.expect_dir == 0 || delta == 0 {
            return true;
        }
        if delta.abs() > self.frame_h - 24 {
            return false;
        }
        if delta.signum() != self.expect_dir {
            return false;
        }
        if self.expect_rows > 0 {
            let ratio = delta.abs() as f32 / self.expect_rows as f32;
            // 滚到文档末尾时最后一步往往只能滚几像素（到底了就滚不动了），
            // 这一步是真内容，不能按「半个步长」卡掉；判「会不会追加新内容」来放宽。
            let will_append = self.last_top + delta + self.frame_h > self.image.height;
            let low = if will_append { 0.1 } else { 0.5 };
            if !(low..=2.0).contains(&ratio) {
                return false;
            }
        }
        true
    }

    /// 匹配结果和「我刚投的滚轮」对不对得上
    fn expectation_satisfied(&self, motion: &Option<Motion>) -> bool {
        let one_screen = self.frame_h - 24;
        let shift_of = |motion: &Option<Motion>| match motion {
            Some(Motion::Down(shift, _)) => Some((1, *shift)),
            Some(Motion::Up(shift, _)) => Some((-1, *shift)),
            _ => None,
        };
        let Some((direction, shift)) = shift_of(motion) else {
            // Same / Ambiguous / Lost：不归这里管，交给后面的逻辑
            return true;
        };
        // 单次位移不可能超过一屏（再多说明匹配到了别的地方）
        if shift > one_screen {
            return false;
        }
        if self.expect_dir == 0 {
            return true;
        }
        if direction != self.expect_dir {
            return false;
        }
        if self.expect_rows > 0 {
            let ratio = shift as f32 / self.expect_rows as f32;
            // 末尾那一步常常只能滚几像素（到底就滚不动了），这一步是真内容：
            // 只要它会往长图外面接新内容，就别按「半个步长」卡掉
            let will_append = self.last_top + shift + self.frame_h > self.image.height;
            let low = if will_append { 0.1 } else { 0.5 };
            // 半个步长到两个步长之间才算「这一轮该有的位移」
            if !(low..=2.0).contains(&ratio) {
                return false;
            }
        }
        true
    }

    /// 这一帧被接进去之后，把期望消耗掉一部分（一次投递可能连抓几帧）
    fn consume_expectation(&mut self, shift: i32) {
        if self.expect_dir == 0 {
            return;
        }
        self.expect_rows = (self.expect_rows - shift.abs()).max(0);
        self.expect_frames = self.expect_frames.saturating_sub(1);
        if self.expect_frames == 0 || self.expect_rows == 0 {
            self.drop_expectation();
        }
    }

    /// 两张图之间比「明显不一样」的像素占比
    fn mismatch_prev(
        &self,
        a: &Bitmap,
        a_row: i32,
        b: &Bitmap,
        b_row: i32,
        rows: i32,
    ) -> f32 {
        const HARD: i32 = 40;
        let width = self.width;
        let (a_height, b_height) = (a.height, b.height);
        if rows <= 0 || a_row < 0 || b_row < 0 {
            return 1.0;
        }
        if a_row + rows > a_height || b_row + rows > b_height {
            return 1.0;
        }
        let mut bad = 0u64;
        let mut count = 0u64;
        let mut y = 0;
        while y < rows {
            let row_a = ((a_row + y) * width) as usize * 4;
            let row_b = ((b_row + y) * width) as usize * 4;
            let mut x = 0;
            while x < width {
                let ia = row_a + x as usize * 4;
                let ib = row_b + x as usize * 4;
                if ia + 2 < a.pixels.len() && ib + 2 < b.pixels.len() {
                    let mut worst = 0i32;
                    for c in 0..3 {
                        let d = a.pixels[ia + c] as i32 - b.pixels[ib + c] as i32;
                        worst = worst.max(d.abs());
                    }
                    if worst > HARD {
                        bad += 1;
                    }
                    count += 1;
                }
                x += 2;
            }
            y += 2;
        }
        if count == 0 {
            1.0
        } else {
            bad as f32 / count as f32
        }
    }

    pub fn push(&mut self, frame: Bitmap) -> Pushed {
        self.stats.frames += 1;
        if frame.width != self.width || frame.height < 24 {
            self.stats.lost += 1;
            return Pushed::Lost;
        }
        let signature = Signature::from_bitmap(&frame);
        let fresh: Vec<[u8; SIG]> = (0..frame.height).map(|y| row_sig(&frame, y)).collect();

        // 0) 头几帧顺手探一下固定栏（吸顶导航 / 悬浮工具条）
        if self.bar_probes < 12 {
            if let Some(prev) = self.prev.as_ref() {
                let (top, bottom) = detect_fixed_bars(prev, &frame);
                if top >= 16 {
                    self.skip_top = self.skip_top.max(top.min(frame.height / 3));
                    // 首帧的顶栏就在长图第 0..skip_top 行，内容区顶端要从 skip_top 起算
                    if self.image.height == frame.height && self.last_top == 0 {
                        self.last_top = self.skip_top;
                    }
                }
                if bottom >= 16 {
                    self.skip_bottom = self.skip_bottom.max(bottom.min(frame.height / 3));
                }
                self.bar_probes += 1;
            }
            // 首帧把底部固定栏也带进长图了：剪掉它，后面接的内容才连得上
            if self.skip_bottom > 0
                && self.image.height == frame.height
                && self.skip_bottom < frame.height / 2
            {
                let cut = self.skip_bottom;
                self.image.height -= cut;
                let len = (self.image.height * self.width * 4) as usize;
                self.image.pixels.truncate(len);
                self.sigs.truncate(self.image.height as usize);
                crate::debug_log(&format!("scroll: 剥掉底部固定栏 {cut} 行"));
            }
        }

        // 1) 先看这一帧相对上一帧有没有动、往哪动、动了多少。
        //    先用多频带共识（抗重复卡片），说不清再退回整帧匹配（含歧义拒绝）
        let motion = self.prev_signature.as_ref().map(|previous| {
            let consensus = consensus_motion(previous, &signature, self.skip_top, self.skip_bottom);
            match consensus {
                Some((shift, score)) if shift > 0 => Motion::Down(shift, score),
                _ => find_motion_skipping(
                    previous,
                    &signature,
                    self.skip_top,
                    self.skip_bottom,
                ),
            }
        });
        let motion_error = match &motion {
            Some(Motion::Down(_, error))
            | Some(Motion::Up(_, error))
            | Some(Motion::Ambiguous(error))
            | Some(Motion::Lost(error)) => Some(*error),
            _ => None,
        };

        // 没动：直接收工（省掉下面找位置的功夫）
        if matches!(motion, Some(Motion::Same)) {
            self.prev = Some(frame);
            self.prev_signature = Some(signature);
            self.stats.unchanged += 1;
            return Pushed::Unchanged;
        }

        // 自动滚动投的滚轮，方向和幅度我们都知道：先拿预期卡一遍匹配结果。
        // 重复内容把「往下滚」误判成「往上滚」时在这里就被挡掉，绝不让它走前插
        // ——真机上 0094 → 0083 → 0037 那段回退就是这么来的。
        if !self.expectation_satisfied(&motion) {
            // 注意：**不动 prev**。下一帧要继续和「最后一帧被接受」的内容比，
            // 拿被丢弃的帧当参照会让后面的位移越算越偏（真机上就是越滚越乱）。
            crate::debug_log(&format!(
                "scroll: 位移方向和预期不符（期望 {}，{} 行），这帧丢弃",
                self.expect_dir, self.expect_rows
            ));
            self.stats.lost += 1;
            return Pushed::Lost;
        }

        // 2) 按位移量算出「这一帧内容区顶端应该在长图第几行」，再去长图里核对。
        //    往上滚也要算：新露出来的那段在长图上方之外，长图里根本查不到，
        //    只能靠位移量把它前插进去（这正是「往上滚再往下就截错」的病根）。
        let guess = match &motion {
            Some(Motion::Down(shift, ratio)) => {
                self.last_best = Some((*shift, (ratio * 1000.0) as u32));
                Some(self.last_top + shift)
            }
            Some(Motion::Up(shift, ratio)) => {
                self.last_best = Some((*shift, (ratio * 1000.0) as u32));
                Some(self.last_top - shift)
            }
            _ => None,
        };
        // 方向来回抖：连着换向还是对不上，就当成定位失败（别让长图越滚越歪）
        let direction = match &motion {
            Some(Motion::Down(..)) => 1,
            Some(Motion::Up(..)) => -1,
            _ => 0,
        };
        if direction != 0 && self.last_direction != 0 && direction != self.last_direction {
            self.flip_streak += 1;
        } else if direction != 0 {
            self.flip_streak = 0;
        }
        if self.flip_streak > 3 {
            self.flip_streak = 0;
            crate::debug_log("scroll: 上下反复换向仍对不上，这一帧判定位失败");
            self.prev = Some(frame);
            self.prev_signature = Some(signature);
            self.stats.lost += 1;
            return Pushed::Lost;
        }
        if direction != 0 {
            self.last_direction = direction;
        }

        // 有吸顶导航时不用去长图里找位置：长图顶部那一截是导航，帧顶部也是导航，
        // 一对就是「位置 0」，反而会把真实位移带偏。这时候回归纯位移推算。
        let anchored = if self.skip_top > 0 {
            None
        } else {
            self.anchor_top(&frame, &fresh)
        };
        let top = match (guess, anchored) {
            (Some(guess), Some((anchor, _ratio))) => {
                // 锚定结果离位移估计太远时**以估计为准**：重复内容里 anchor 很容易锚到
                // 长图里另一段长得一样的地方（真机上它把 top 变成 -38，直接前插错位）。
                // 有预期时只信「差 6 行以内」的锚定；没预期时放宽到 1/4 屏。
                let tolerance = if self.expect_dir != 0 {
                    6
                } else {
                    (self.frame_h / 4).max(6)
                };
                if (anchor - guess).abs() <= tolerance {
                    anchor
                } else {
                    guess
                }
            }
            (Some(guess), None) => guess,
            (None, Some((anchor, ratio))) => {
                self.last_best = Some((anchor.abs(), (ratio * 1000.0) as u32));
                anchor
            }
            (None, None) => {
                self.prev = Some(frame);
                self.prev_signature = Some(signature);
                match &motion {
                    // 往回滚但定位不了：保持锚点就行，不算丢帧（用户回滚找重叠是正常操作）
                    Some(Motion::Up(..)) => {
                        self.stats.unchanged += 1;
                        return Pushed::Unchanged;
                    }
                    // 内容重复（同一段出现两次），两个位移一样像：不猜，等下一帧
                    Some(Motion::Ambiguous(_)) => {
                        self.last_best =
                            motion_error.map(|error| (0, (error * 1000.0) as u32));
                        crate::debug_log("scroll: 位移有歧义（内容重复），这一帧不接");
                    }
                    Some(Motion::Lost(_)) => {
                        self.last_best =
                            motion_error.map(|error| (0, (error * 1000.0) as u32));
                    }
                    _ => self.last_best = None,
                }
                self.stats.lost += 1;
                return Pushed::Lost;
            }
        };

        // 往下接的时候，新帧必须还带着长图底部那几行；不带就是「旧内容」，
        // 追加下去会把拼过的行倒着重复一遍（到底回弹时就是这个现象）。
        // 注意：整帧都在长图里（不会有新行）时不查，交给 apply_top 判 Unchanged。
        if top >= self.last_top
            && top + frame.height > self.image.height
            && !self.bottom_anchor_ok(&frame, top)
        {
            self.stats.lost += 1;
            return Pushed::Lost;
        }

        // 定稿的位移也要过同一道关：锚定可能把它拉到完全不同的位置上去
        if !self.delta_allowed(top - self.last_top) {
            // 同上：prev 保持「最后一帧被接受」的内容
            crate::debug_log(&format!(
                "scroll: 定稿位移 {} 不符合预期（期望 {}，{} 行），这帧丢弃",
                top - self.last_top,
                self.expect_dir,
                self.expect_rows
            ));
            self.stats.lost += 1;
            return Pushed::Lost;
        }

        // 定稿前拿**上一帧**逐像素核对一遍。重复行内容里错一个步长在签名上看不出来，
        // 像素一比就露馅；核不过就丢弃这一帧，等下一帧再判（宁缺勿错）。
        if !self.motion_verified(&frame, top - self.last_top) {
            crate::debug_log(&format!(
                "scroll: 位移 {} 像素核对不过，这帧丢弃（等下一帧）",
                top - self.last_top
            ));
            self.stats.lost += 1;
            return Pushed::Lost;
        }

        let shift = top - self.last_top;
        let outcome = self.apply_top(&frame, top);
        if matches!(outcome, Pushed::Appended) {
            // 这一帧消耗掉一部分「这一轮该滚多少」的预期
            self.consume_expectation(shift);
        }
        match outcome {
            Pushed::Appended => {
                self.stats.appended += 1;
                // 接上了就说明方向判断是对的，抖动计数清零
                self.flip_streak = 0;
            }
            Pushed::Unchanged => self.stats.unchanged += 1,
            Pushed::Lost => self.stats.lost += 1,
        }
        // 这一帧成为新的「上一帧」，下次跟它比（所有权转移，不拷贝）
        let frame_height = frame.height;
        self.prev = Some(frame);
        self.prev_signature = Some(signature);
        if matches!(outcome, Pushed::Appended) {
            self.frame_h = frame_height;
        }
        outcome
    }

    /// 在已经拼好的长图里找「这一帧的顶端落在第几行」。
    ///
    /// 正数 = 落在长图里；负数 = 落在长图**上面**（往上滚越过了起点，那几行是新内容）。
    /// 只在两处找：长图顶部一带（含负数，处理往上越顶）和底部一带（正常往下滚）。
    fn anchor_top(&self, frame: &Bitmap, frame_sigs: &[[u8; SIG]]) -> Option<(i32, f32)> {
        const PROBE: i32 = 48;
        if self.image.height < 16 || frame.height < 24 {
            return None;
        }
        let reach = (frame.height * 2).max(PROBE);
        let mut best: Option<(f32, i32)> = None;
        let mut runner_up = 1.0f32;

        let consider = |top: i32, best: &mut Option<(f32, i32)>, runner_up: &mut f32| {
            let (image_row, frame_row, rows) = if top >= 0 {
                (
                    top,
                    0,
                    PROBE.min(self.image.height - top).min(frame.height),
                )
            } else {
                (0, -top, PROBE.min(self.image.height).min(frame.height + top))
            };
            if rows < 12
                || frame_row < 0
                || image_row < 0
                || frame_row + rows > frame.height
                || image_row + rows > self.image.height
            {
                return;
            }
            let corr = correlation(
                &self.sigs[image_row as usize..(image_row + rows) as usize],
                &frame_sigs[frame_row as usize..(frame_row + rows) as usize],
                rows,
            );
            if corr <= 0.75 {
                return;
            }
            let ratio = self.mismatch_prev(&self.image, image_row, frame, frame_row, rows);
            if ratio >= 0.06 {
                return;
            }
            match *best {
                Some((best_ratio, best_top)) if ratio < best_ratio => {
                    if (top - best_top).abs() > 16 {
                        *runner_up = runner_up.min(best_ratio);
                    }
                    *best = Some((ratio, top));
                }
                Some((_, best_top)) => {
                    if (top - best_top).abs() > 16 {
                        *runner_up = runner_up.min(ratio);
                    }
                }
                None => *best = Some((ratio, top)),
            }
        };

        // 顶部一带：负数区间处理「往上滚越过起点」
        let mut top = -((frame.height - PROBE).max(0));
        let top_high = reach.min(self.image.height - 8);
        while top <= top_high {
            consider(top, &mut best, &mut runner_up);
            top += 1;
        }
        // 底部一带：正常往下滚，新内容接在长图末尾
        let bottom_low = (self.image.height - reach).max(0);
        let bottom_high = self.image.height - 8;
        let mut top = bottom_low;
        while top <= bottom_high {
            consider(top, &mut best, &mut runner_up);
            top += 1;
        }

        // 步长是 2，奇数位移可能正好被跳过：对着目前最好的位置再核对左右各一格
        if let Some((_, center)) = best {
            consider(center - 1, &mut best, &mut runner_up);
            consider(center + 1, &mut best, &mut runner_up);
        }
        let (ratio, top) = best?;
        // 内容重复时会撞上两个一样好的位置：宁可不接，也不硬塞
        if ratio > 0.01 && runner_up < ratio * 1.5 {
            return None;
        }
        Some((top, ratio))
    }

    /// 把这一帧按「内容区顶端落在长图第 top 行」拼进去。
    ///
    /// `top` 是**内容区**（去掉上下固定栏之后）第 0 行在长图里的行号：正数是往下滚，
    /// 负数表示往上滚、长图得往上长。
    /// 用**上一帧**核对该帧的位移：两帧重叠的内容区应该逐像素一致。
    ///
    /// 为什么跟上一帧比而不是跟长图比：吸顶导航只存在长图最上面一份，拿帧顶去比
    /// 长图对应位置必然对不上，会把每一帧都判成不可信（这个坑踩过一次）。
    /// 上下固定栏也排除在外，它们在长图里本来就不重复。
    /// 位移偏离得越多，阈值越严：重复行内容（表格/代码/聊天）最容易错一个步长。
    /// 新帧必须包含长图**底部最新那几行**。
    ///
    /// 滚到底之后 Notepad/页面会橡皮筋回弹，或者自动滚动还在继续投滚轮但内容已经
    /// 不动甚至往回走，这时帧里装的是**已经拼过的旧内容**。若把它当成 `Down` 追加，
    /// 旧行就会被倒着重复贴到长图底部（真机上的 0489 → 0480 → 0471 → 0462…）。
    /// 这里只做一件事：拿长图最后 16 行去新帧里按位移对一遍，对不上就说明这一帧
    /// 不含最新内容，丢弃。
    fn bottom_anchor_ok(&self, frame: &Bitmap, top: i32) -> bool {
        let image = &self.image;
        if image.height < 40 || frame.width != image.width {
            return true;
        }
        let rows = 16.min(image.height - self.skip_top).max(1);
        let first_image_row = image.height - rows;
        // `top` 是**内容区**在长图里的行号：长图第 r 行对应新帧第 skip_top + (r - top) 行
        let first_frame_row = self.skip_top + (first_image_row - top);
        if first_frame_row < 0 {
            // 长图底部还没进新帧（新帧整个在长图下方）：没有可比的内容，放行
            return true;
        }
        // 新帧底端还够不到长图底部 → 这一帧全是旧内容，不能追加
        if first_frame_row + rows > frame.height - self.skip_bottom {
            return false;
        }
        let mut bad = 0u32;
        let mut count = 0u32;
        for offset in 0..rows {
            let fy = (first_frame_row + offset) as usize;
            let iy = (first_image_row + offset) as usize;
            if fy >= frame.height as usize || iy >= image.height as usize {
                break;
            }
            let fr = fy * frame.width as usize * 4;
            let ir = iy * image.width as usize * 4;
            let mut x = 0usize;
            while x < frame.width as usize {
                let mut worst = 0i32;
                for c in 0..3 {
                    if let (Some(a), Some(b)) = (frame.pixels.get(fr + x * 4 + c), image.pixels.get(ir + x * 4 + c)) {
                        worst = worst.max((*a as i32 - *b as i32).abs());
                    }
                }
                if worst > 24 {
                    bad += 1;
                }
                count += 1;
                x += 3;
            }
        }
        count == 0 || bad as f32 / count as f32 <= 0.02
    }

    fn motion_verified(&self, frame: &Bitmap, delta: i32) -> bool {
        let Some(prev) = self.prev.as_ref() else {
            return true;
        };
        if prev.width != frame.width || prev.height != frame.height {
            return true;
        }
        let top = self.skip_top.max(0);
        let bottom = (frame.height - self.skip_bottom).max(top + 1);
        // 新帧第 y 行 = 上一帧第 y + delta 行（往下滚 delta 为正）
        let mut bad = 0u32;
        let mut count = 0u32;
        let strict = (delta.abs() as f32) > frame.height as f32 * 0.6;
        let limit = if strict { 0.005 } else { 0.02 };
        let mut y = top;
        while y < bottom {
            let py = y + delta;
            if py < top || py >= bottom {
                y += 1;
                continue;
            }
            let fy = y as usize;
            let py = py as usize;
            if fy >= frame.height as usize || py >= prev.height as usize {
                break;
            }
            let fr = fy * frame.width as usize * 4;
            let pr = py * prev.width as usize * 4;
            let mut x = 0usize;
            while x < frame.width as usize {
                let fi = fr + x * 4;
                let pi = pr + x * 4;
                let mut worst = 0i32;
                for c in 0..3 {
                    if let (Some(a), Some(b)) = (frame.pixels.get(fi + c), prev.pixels.get(pi + c)) {
                        worst = worst.max((*a as i32 - *b as i32).abs());
                    }
                }
                if worst > 24 {
                    bad += 1;
                }
                count += 1;
                x += 3;
            }
            y += 1;
        }
        count == 0 || bad as f32 / count as f32 <= limit
    }

    fn apply_top(&mut self, frame: &Bitmap, top: i32) -> Pushed {
        self.last_top = top;
        let content_start = self.skip_top;
        let content_height = (frame.height - self.skip_top - self.skip_bottom).max(1);

        // 往上滚：内容区顶端跑到长图顶部之上（甚至顶栏下面）了，把这段前插进来
        if top < content_start {
            let need = content_start - top;
            // 一次最多前插一屏：再多说明位移算错了，别把长图无限往上拉
            if need > content_height {
                crate::debug_log(&format!(
                    "scroll: 前插 {need} 行超过一屏（{content_height}），判定位失败"
                ));
                return Pushed::Lost;
            }
            return self.prepend_content(frame, need);
        }

        // 底部固定栏（悬浮工具条/播放条）不属于内容：算「还差多少行」时要先把它减掉，
        // 否则每一帧都会把这条固定栏当成新内容拼进长图
        let need = top + content_height - self.image.height;
        if need <= 0 {
            return Pushed::Unchanged;
        }
        // 帧和长图之间有空档：中间那几行一帧都没抓到（滚太快）。记一笔，方便排查漏内容
        if top > self.image.height {
            let gap = (top - self.image.height) as i64;
            self.stats.gap_rows += gap;
            crate::debug_log(&format!("scroll: 漏了 {gap} 行（两帧之间没重叠，滚太快）"));
        }
        let need = need.min(content_height);
        // 只从「内容区」里接：顶部固定栏那一截（skip_top）不重复拼，
        // 底部固定栏（skip_bottom）已经在 content_height 里减掉了
        let body_bottom = frame.height - self.skip_bottom;
        let from_row = (body_bottom - need).max(self.skip_top);
        self.append_rows_from(frame, from_row)
    }

    /// 把这一帧内容区开头的 count 行插到长图内容区上方（长图向上长高）。
    ///
    /// 有吸顶导航时插在导航**下面**（导航永远在最上面）；插完 `last_top` 要左移，
    /// 否则下一帧的位移会算在错误的位置上——这就是「往上再往下就截错」的另一半原因。
    fn prepend_content(&mut self, frame: &Bitmap, count: i32) -> Pushed {
        let room = self.max_rows - self.image.height;
        let add = count.min(room.max(0)).min(frame.height - self.skip_top - self.skip_bottom);
        if add <= 0 {
            return Pushed::Unchanged;
        }
        let at = self.skip_top.max(0);
        let row_bytes = (self.width * 4) as usize;
        let new_len = ((self.image.height + add) * self.width * 4) as usize;
        self.image.pixels.resize(new_len, 0);
        // 插入点之后的内容整体后移 add 行
        let move_from = (at as usize) * row_bytes;
        let move_len = (self.image.height as usize - at as usize) * row_bytes;
        self.image
            .pixels
            .copy_within(move_from..move_from + move_len, move_from + add as usize * row_bytes);
        for row in 0..add {
            let src_row = self.skip_top + row;
            let src = (src_row as usize) * row_bytes;
            let dst = ((at + row) as usize) * row_bytes;
            if src + row_bytes <= frame.pixels.len() && dst + row_bytes <= self.image.pixels.len() {
                self.image.pixels[dst..dst + row_bytes]
                    .copy_from_slice(&frame.pixels[src..src + row_bytes]);
                self.sigs.insert((at + row) as usize, row_sig(frame, src_row));
                self.image.height += 1;
            }
        }
        self.stats.prepended += 1;
        // 前插之后「这一帧内容区第 0 行」就在内容区起点上（顶栏下面 / 没有顶栏就是 0），
        // 不能再拿前插前的坐标当锚点，否则下一帧的位移会越算越偏
        self.last_top = self.skip_top;
        crate::debug_log(&format!(
            "scroll: 前插 {add} 行 → 长图 {} 行（top {at}）",
            self.image.height
        ));
        Pushed::Appended
    }

    /// 接缝混合：长图最后 `SEAM_BLEND_ROWS` 行 和 这一帧里与之重叠的那几行，
    /// 按线性权重混一次（越靠接缝越偏向新帧）。两边本来就一样时结果不变。
    fn blend_seam(&mut self, frame: &Bitmap, from_row: i32) {
        let rows = SEAM_BLEND_ROWS.min(self.image.height).min(from_row);
        if rows <= 0 {
            return;
        }
        let stride = (self.width * 4) as usize;
        let weight_sum = (rows + 1) as u32;
        for index in 0..rows {
            let image_row = self.image.height - rows + index;
            // 这一帧里和 image_row 重叠的那一行
            let frame_row = from_row - rows + index;
            let src = (frame_row as usize) * stride;
            let dst = (image_row as usize) * stride;
            if src + stride > frame.pixels.len() || dst + stride > self.image.pixels.len() {
                continue;
            }
            // index 越大越靠近接缝 → 新帧权重越大
            let new_weight = (index + 1) as u32;
            let old_weight = weight_sum - new_weight;
            for offset in 0..stride {
                let old = self.image.pixels[dst + offset] as u32;
                let new = frame.pixels[src + offset] as u32;
                self.image.pixels[dst + offset] =
                    ((old * old_weight + new * new_weight) / weight_sum) as u8;
            }
        }
    }

    /// 把这一帧的 from_row 之后（到内容区底部为止）的行接在长图末尾
    fn append_rows_from(&mut self, frame: &Bitmap, from_row: i32) -> Pushed {
        // 底部固定栏不属于内容：帧的最后 skip_bottom 行永远不进长图
        let to_row = (frame.height - self.skip_bottom).max(0);
        if from_row < 0 || from_row >= to_row {
            return Pushed::Unchanged;
        }
        let new_rows = to_row - from_row;
        let room = self.max_rows - self.image.height;
        let take = new_rows.min(room.max(0));
        if take <= 0 {
            return Pushed::Unchanged;
        }
        // 接缝：进新行之前，先把「长图最后几行」和「这一帧对应的那几行」按权重混一遍
        self.blend_seam(frame, from_row);
        let target_len = ((self.image.height + take) * self.width * 4) as usize;
        if self.image.pixels.len() < target_len {
            self.image.pixels.resize(target_len, 0);
        }
        for row in 0..take {
            let src_row = from_row + row;
            let src = ((src_row * self.width) * 4) as usize;
            let dst = (self.image.height * self.width * 4) as usize;
            let len = (self.width * 4) as usize;
            if src + len <= frame.pixels.len() && dst + len <= self.image.pixels.len() {
                self.image.pixels[dst..dst + len].copy_from_slice(&frame.pixels[src..src + len]);
                self.sigs.push(row_sig(frame, src_row));
                self.image.height += 1;
            }
        }
        Pushed::Appended
    }

    /// 把这一帧开头 count 行插到长图最前面（整块像素后移）
    /// 收尾用：内容没滚动、但这一帧比之前高（胶囊收掉了），
    /// 把多出来的底部几行直接补上；找不到重叠就什么都不做。
    pub fn extend_with_tail(&mut self, frame: &Bitmap) -> bool {
        if frame.width != self.width || frame.height <= self.frame_h {
            return false;
        }
        let prev = match self.prev.clone() {
            Some(prev) => prev,
            None => return false,
        };
        let fresh: Vec<[u8; SIG]> = (0..frame.height).map(|y| row_sig(frame, y)).collect();
        let compare_h = prev.height.min(frame.height);
        if compare_h < 32 {
            return false;
        }
        // 内容没动：上一帧整块对上当前帧开头，剩下的是新露出来的底部
        let ratio = self.mismatch_prev(&prev, 0, frame, 0, compare_h);
        if ratio > 0.08 {
            return false;
        }
        let _ = fresh;
        // 内容没动，那么「超出长图底部的行」就是被胶囊挡住、这次才露出来的那条
        let need = self.last_top + frame.height - self.image.height;
        if need <= 0 {
            return false;
        }
        let need = need.min(frame.height);
        matches!(
            self.append_rows_from(frame, frame.height - need),
            Pushed::Appended
        )
    }
}

// ---------------------------------------------------------------- 会话

/// 建一块 32 位、行序自顶向下的 DIB（预览窗口画缩略图用）
unsafe fn make_dib(width: i32, height: i32) -> (HDC, HBITMAP, *mut u8) {
    let screen = GetDC(std::ptr::null_mut());
    let dc = CreateCompatibleDC(screen);
    let mut info: BITMAPINFO = std::mem::zeroed();
    info.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
    info.bmiHeader.biWidth = width.max(1);
    info.bmiHeader.biHeight = -height.max(1);
    info.bmiHeader.biPlanes = 1;
    info.bmiHeader.biBitCount = 32;
    let mut bits: *mut c_void = std::ptr::null_mut();
    let dib = CreateDIBSection(screen, &info, 0, &mut bits, std::ptr::null_mut(), 0);
    if !dib.is_null() {
        SelectObject(dc, dib as HGDIOBJ);
    }
    ReleaseDC(std::ptr::null_mut(), screen);
    (dc, dib, bits as *mut u8)
}

/// 把当前长图采样成一张小图（最近邻，只要 O(缩略图) 的功夫）
unsafe fn refresh_thumb(stitcher: &Stitcher, width: i32) {
    // 节流：最多 8 次/秒。缩略图不用跟抓帧一样勤，也别把 UI 线程刷爆
    let now = START
        .get_or_init(std::time::Instant::now)
        .elapsed()
        .as_millis() as u64;
    if now.saturating_sub(LAST_THUMB_MS.load(Ordering::Relaxed)) < 120 {
        return;
    }
    LAST_THUMB_MS.store(now, Ordering::Relaxed);

    let image = stitcher.image();
    if image.width <= 0 || image.height <= 0 {
        return;
    }
    let thumb_w = width.clamp(40, 240);
    let thumb_h = ((image.height as f32 * thumb_w as f32 / image.width as f32) as i32).max(1);
    let mut pixels = vec![0u8; (thumb_w * thumb_h * 4) as usize];
    for ty in 0..thumb_h {
        let sy = (ty * image.height / thumb_h).min(image.height - 1);
        for tx in 0..thumb_w {
            let sx = (tx * image.width / thumb_w).min(image.width - 1);
            let src = ((sy * image.width + sx) * 4) as usize;
            let dst = ((ty * thumb_w + tx) * 4) as usize;
            if src + 3 < image.pixels.len() {
                pixels[dst..dst + 4].copy_from_slice(&image.pixels[src..src + 4]);
            }
        }
    }
    if let Ok(mut guard) = THUMB.lock() {
        *guard = Some((thumb_w, thumb_h, std::sync::Arc::new(pixels)));
    }
    let calls = THUMB_CALLS.fetch_add(1, Ordering::Relaxed) + 1;
    if calls <= 5 || calls % 20 == 0 {
        crate::debug_log(&format!(
            "scroll: 缩略图 {thumb_w}x{thumb_h}（长图 {}x{}）第 {calls} 次",
            image.width, image.height
        ));
    }
    let preview = PREVIEW.load(Ordering::SeqCst) as HWND;
    if !preview.is_null() {
        InvalidateRect(preview, std::ptr::null(), 0);
    }
}

/// 下一拍等多久（微秒）：按实测「抓 + 拼」的开销留 25% 余量，夹在 33~125ms 之间，
/// 再和当前值做平滑，免得一帧抖动就把节奏带飞。
fn next_interval_us(current: u64, cost_us: u64) -> u64 {
    let want = cost_us
        .saturating_mul(5)
        .saturating_div(4)
        .clamp(MIN_SCROLL_INTERVAL_US, MAX_SCROLL_INTERVAL_US);
    (((current * 3 + want) + 2) / 4).clamp(MIN_SCROLL_INTERVAL_US, MAX_SCROLL_INTERVAL_US)
}

/// 截图编辑窗点了「滚动截图」之后进来：拿当前这块图 + 屏幕位置开会话
pub unsafe fn start(panel: HWND, first: Bitmap, rect: (i32, i32, i32, i32)) {
    if ACTIVE.swap(true, Ordering::SeqCst) {
        // 上一个会话没收拾干净（比如线程 panic 了）：只要胶囊窗口不在了就强制重开，
        // 否则用户会看到「点了滚动截图，编辑窗没了、也没有任何抓图界面」
        let chip = CHIP.load(Ordering::SeqCst) as HWND;
        let alive = !chip.is_null()
            && windows_sys::Win32::UI::WindowsAndMessaging::IsWindow(chip) != 0;
        if alive {
            return;
        }
        crate::debug_log("scroll: 发现上一个会话没收干净，强制重开");
    }
    let (x, y, w, h) = rect;
    if w < 32 || h < 32 {
        ACTIVE.store(false, Ordering::SeqCst);
        return;
    }
    PANEL = panel;
    REGION = rect;
    STOP.store(false, Ordering::SeqCst);
    CONFIRM.store(false, Ordering::SeqCst);
    APPENDED.store(h as usize, Ordering::SeqCst);
    HINT.store(0, Ordering::SeqCst);
    crate::debug_log(&format!(
        "scroll start: {x},{y} {w}x{h}（{}）",
        if AUTO.load(Ordering::SeqCst) {
            "自动滚动"
        } else {
            "手动滚动"
        }
    ));

    let instance = GetModuleHandleW(std::ptr::null());

    // 选区边框：外侧 3px，鼠标穿透
    let border_class = wide(BORDER_CLASS);
    let wc = WNDCLASSW {
        style: 0,
        lpfnWndProc: Some(border_proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: instance,
        hIcon: std::ptr::null_mut(),
        hCursor: std::ptr::null_mut(),
        hbrBackground: std::ptr::null_mut(),
        lpszMenuName: std::ptr::null(),
        lpszClassName: border_class.as_ptr(),
    };
    RegisterClassW(&wc);
    let border = CreateWindowExW(
        WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT,
        border_class.as_ptr(),
        wide("滚动截图区域").as_ptr(),
        WS_POPUP | WS_VISIBLE,
        x - BORDER,
        y - BORDER,
        w + BORDER * 2,
        h + BORDER * 2,
        std::ptr::null_mut(),
        std::ptr::null_mut(),
        instance,
        std::ptr::null(),
    );
    if border.is_null() {
        ACTIVE.store(false, Ordering::SeqCst);
        return;
    }
    BORDER_HWND.store(border as isize, Ordering::SeqCst);
    {
        use windows_sys::Win32::Graphics::Gdi::{
            CombineRgn, CreateRectRgn, DeleteObject as DeleteGdi, RGN_DIFF,
        };
        let outer = CreateRectRgn(0, 0, w + BORDER * 2, h + BORDER * 2);
        let inner = CreateRectRgn(BORDER, BORDER, BORDER + w, BORDER + h);
        CombineRgn(outer, outer, inner, RGN_DIFF);
        windows_sys::Win32::Graphics::Gdi::SetWindowRgn(border, outer, 0);
        DeleteGdi(inner as *mut _);
        DeleteGdi(outer as *mut _);
    }

    // 胶囊：优先压选区下沿（微信那种），选区太矮才退到外面
    let inner = h >= CHIP_H + s(120.0);
    INNER.store(inner, Ordering::SeqCst);
    let chip_x = if inner {
        (x + (w - CHIP_W) / 2).max(x)
    } else {
        x
    };
    let chip_y = if inner {
        y + h - CHIP_H - s(10.0)
    } else if y - CHIP_H - 12 >= 0 {
        y - CHIP_H - 12
    } else {
        y + h + 12
    };
    let chip_class = wide(CHIP_CLASS);
    let wc = WNDCLASSW {
        style: 0,
        lpfnWndProc: Some(chip_proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: instance,
        hIcon: std::ptr::null_mut(),
        hCursor: LoadCursorW(std::ptr::null_mut(), IDC_ARROW),
        hbrBackground: std::ptr::null_mut(),
        lpszMenuName: std::ptr::null(),
        lpszClassName: chip_class.as_ptr(),
    };
    RegisterClassW(&wc);
    let chip = CreateWindowExW(
        WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
        chip_class.as_ptr(),
        wide("滚动截图").as_ptr(),
        WS_POPUP | WS_VISIBLE,
        chip_x,
        chip_y,
        CHIP_W,
        CHIP_H,
        std::ptr::null_mut(),
        std::ptr::null_mut(),
        instance,
        std::ptr::null(),
    );
    CHIP.store(chip as isize, Ordering::SeqCst);
    RegisterHotKey(chip, HOTKEY_STOP, MOD_NOREPEAT, 0x1B); // Esc = 放弃

    // 放弃时回原图
    // 右侧缩略图：优先放在选区右边，右边没地方就放左边
    // 缩略图只在选区外面找位置。哪儿都放不下就挪到屏幕外（等于不显示）——
    // 宁可少个预览，也不能把自己的窗录进长图里
    let mut area: RECT = std::mem::zeroed();
    if windows_sys::Win32::UI::WindowsAndMessaging::SystemParametersInfoW(
        windows_sys::Win32::UI::WindowsAndMessaging::SPI_GETWORKAREA,
        0,
        &mut area as *mut RECT as *mut _,
        0,
    ) == 0
    {
        area = RECT {
            left: 0,
            top: 0,
            right: GetSystemMetrics(SM_CXSCREEN),
            bottom: GetSystemMetrics(SM_CYSCREEN),
        };
    }
    let selection = RECT {
        left: x - 6,
        top: y - 6,
        right: x + w + 6,
        bottom: y + h + 6,
    };
    let candidates_preview = [
        (x + w + 10, y),
        (x - THUMB_W - 10, y),
        (x + w + 10, y + h - PREVIEW_H),
        (x - THUMB_W - 10, y + h - PREVIEW_H),
        (area.left + 8, area.top + 8),
        (area.right - THUMB_W - 8, area.bottom - PREVIEW_H - 8),
    ];
    let (preview_x, preview_y) = candidates_preview
        .into_iter()
        .map(|(px, py)| {
            (
                px.clamp(area.left, (area.right - THUMB_W).max(area.left)),
                py.clamp(area.top + 4, (area.bottom - PREVIEW_H - 4).max(area.top + 4)),
            )
        })
        .find(|(px, py)| {
            let rect = RECT {
                left: *px,
                top: *py,
                right: px + THUMB_W,
                bottom: py + PREVIEW_H,
            };
            rect.left >= selection.right
                || rect.right <= selection.left
                || rect.top >= selection.bottom
                || rect.bottom <= selection.top
        })
        .unwrap_or((-10000, -10000));
    let preview_class = wide(PREVIEW_CLASS);
    let wc = WNDCLASSW {
        style: 0,
        lpfnWndProc: Some(preview_proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: instance,
        hIcon: std::ptr::null_mut(),
        hCursor: LoadCursorW(std::ptr::null_mut(), IDC_ARROW),
        hbrBackground: std::ptr::null_mut(),
        lpszMenuName: std::ptr::null(),
        lpszClassName: preview_class.as_ptr(),
    };
    RegisterClassW(&wc);
    let preview = CreateWindowExW(
        WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
        preview_class.as_ptr(),
        wide("滚动截图预览").as_ptr(),
        WS_POPUP | WS_VISIBLE,
        preview_x,
        preview_y,
        THUMB_W,
        PREVIEW_H,
        std::ptr::null_mut(),
        std::ptr::null_mut(),
        instance,
        std::ptr::null(),
    );
    PREVIEW.store(preview as isize, Ordering::SeqCst);

    let original = first.clone();
    // 首帧要跟后面抓帧一样高（胶囊在里面时只有上半截），否则高度对不上永远接不了
    let cap_h = (h - if inner { CHIP_H + s(10.0) } else { 0 }).max(32);
    std::thread::spawn(move || {
        // 万一线程里 panic（索引越界之类），ACTIVE 必须清掉，
        // 否则下一次点「滚动截图」会被当成「已经在跑」直接忽略
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            unsafe {
            let seed = capture_rect(x, y, w, cap_h).unwrap_or_else(|| {
                // 抓不到就用传进来的图裁一段
                let mut copy = first.clone();
                copy.height = cap_h.min(first.height);
                copy.pixels.truncate((copy.width * copy.height * 4).max(0) as usize);
                copy
            });
            let mut stitcher = Stitcher::new(seed);
            // 先把首帧画到缩略图里，不然刚开始滚之前右边是个空白框
            refresh_thumb(&stitcher, THUMB_W);
            // 抓得勤不勤跟着实际开销走：起手按 30fps，跟不上就往下调（最低 8fps），
            // 快了再慢慢收回来。滚得快的时候多抓几帧，才不会整段漏掉。
            let started = std::time::Instant::now();
            let mut interval_us = MIN_SCROLL_INTERVAL_US;
            // 自动滚动：默认开；关掉就纯手动（用户自己滚，我们只拼）
            let mut auto = AutoScroll::new(
                AUTO.load(Ordering::SeqCst),
                cap_h,
                started.elapsed().as_millis() as u64,
            );
            let mut last_height = stitcher.height();

            while !STOP.load(Ordering::SeqCst) {
                let tick = std::time::Instant::now();
                let mut cost_us = 0u64;
                if let Some(frame) = capture_rect(x, y, w, cap_h) {
                    let captured = std::time::Instant::now();
                    let outcome = stitcher.push(frame);
                    cost_us = captured.duration_since(tick).as_micros() as u64
                        + captured.elapsed().as_micros() as u64;
                    let height = stitcher.height();
                    let rows = (height - last_height).max(0);
                    last_height = height;
                    let up = stitcher.last_top < 0;
                    auto.on_frame(outcome, rows, up, started.elapsed().as_millis() as u64);

                    let hint = match outcome {
                        Pushed::Appended => 1u8,
                        Pushed::Lost => 2,
                        Pushed::Unchanged => HINT.load(Ordering::SeqCst),
                    };
                    if HINT.swap(hint, Ordering::SeqCst) != hint {
                        let chip = CHIP.load(Ordering::SeqCst) as HWND;
                        if !chip.is_null() {
                            InvalidateRect(chip, std::ptr::null(), 0);
                        }
                    }
                    if matches!(outcome, Pushed::Appended) {
                        APPENDED.store(stitcher.height() as usize, Ordering::SeqCst);
                        refresh_thumb(&stitcher, THUMB_W);
                        let chip = CHIP.load(Ordering::SeqCst) as HWND;
                        if !chip.is_null() {
                            InvalidateRect(chip, std::ptr::null(), 0);
                        }
                    }
                }

                // ——— 自动滚动：该投就投；到底就驻留，不再硬滚
                let now_ms = started.elapsed().as_millis() as u64;
                // 会话里改设置也立刻生效（用户在胶囊上把自动滚动关掉就马上停手）
                let want_auto = AUTO.load(Ordering::SeqCst);
                if want_auto != auto.enabled() {
                    auto.set_enabled(want_auto, now_ms);
                }
                match auto.action(now_ms) {
                    AutoAction::Wheel { notches } => {
                        if send_wheel(notches) {
                            // 刚投下去：告诉拼接器「往下、大约这么多行」，
                            // 匹配结果不符合预期就丢帧，不许它反着前插
                            stitcher.expect_scroll(1, auto.expected_rows(notches));
                        } else {
                            crate::debug_log("scroll: 投滚轮失败（SendInput 返回 0）");
                        }
                    }
                    AutoAction::Idle => {}
                }
                // 让位 / 到底 / 关掉：不再约束方向（用户想怎么滚就怎么滚）
                if auto.state() != AutoState::Rolling {
                    stitcher.drop_expectation();
                }
                let auto_hint = match auto.state() {
                    AutoState::AtEnd => 4u8,
                    AutoState::Yielding => 5,
                    _ => 0,
                };
                if auto_hint != 0 && HINT.load(Ordering::SeqCst) < 3 {
                    if HINT.swap(auto_hint, Ordering::SeqCst) != auto_hint {
                        let chip = CHIP.load(Ordering::SeqCst) as HWND;
                        if !chip.is_null() {
                            InvalidateRect(chip, std::ptr::null(), 0);
                        }
                    }
                }

                if stitcher.full() {
                    crate::debug_log("scroll: 到长图上限，收工");
                    if HINT.swap(3, Ordering::SeqCst) != 3 {
                        let chip = CHIP.load(Ordering::SeqCst) as HWND;
                        if !chip.is_null() {
                            InvalidateRect(chip, std::ptr::null(), 0);
                        }
                    }
                    break;
                }
                interval_us = next_interval_us(interval_us, cost_us);
                let elapsed = tick.elapsed().as_micros() as u64;
                if interval_us > elapsed {
                    std::thread::sleep(std::time::Duration::from_micros(interval_us - elapsed));
                }
            }
            {
                let stats = stitcher.stats;
                let secs = started.elapsed().as_secs_f64().max(0.001);
                crate::debug_log(&format!(
                    "scroll 统计: 抓 {} 帧 / 接 {} / 没动 {} / 对不上 {} / 漏 {} 行，{:.1}s → 抓帧 {:.1}fps",
                    stats.frames,
                    stats.appended,
                    stats.unchanged,
                    stats.lost,
                    stats.gap_rows,
                    secs,
                    stats.frames as f64 / secs
                ));
            }
            let confirm = CONFIRM.load(Ordering::SeqCst);
            crate::debug_log(&format!(
                "scroll: 收尾 {}x{} 确认={confirm}",
                stitcher.image().width,
                stitcher.height()
            ));
            // 胶囊压在选区里时先收掉它，补抓一帧完整区域，把被挡住的那条补上
            if INNER.load(Ordering::SeqCst) {
                let chip = CHIP.load(Ordering::SeqCst) as HWND;
                if !chip.is_null() {
                    PostMessageW(chip, 0x0010, 0, 0); // WM_CLOSE
                }
                std::thread::sleep(std::time::Duration::from_millis(200));
                let (x, y, w, h) = REGION;
                if let Some(frame) = capture_rect(x, y, w, h) {
                    // 胶囊收掉之后这一帧比之前高：把多出来的底部补上，
                    // 不然最后那一条（被胶囊挡住的高度）永远拼不进去
                    if !stitcher.extend_with_tail(&frame) {
                        stitcher.push(frame);
                    }
                }
            }
            finish(stitcher.image().clone(), confirm, original);
            }
        }));
        if outcome.is_err() {
            crate::debug_log("scroll: 线程 panic，已清理");
            unsafe {
                ACTIVE.store(false, Ordering::SeqCst);
                let chip = CHIP.swap(0, Ordering::SeqCst) as HWND;
                if !chip.is_null() {
                    PostMessageW(chip, 0x0010, 0, 0);
                }
                let preview = PREVIEW.swap(0, Ordering::SeqCst) as HWND;
                if !preview.is_null() {
                    PostMessageW(preview, 0x0010, 0, 0);
                }
            }
        }
    });
}

/// 收尾：关掉边框和胶囊，把图丢回面板（主线程开编辑窗）
unsafe fn finish(image: Bitmap, confirm: bool, original: Bitmap) {
    ACTIVE.store(false, Ordering::SeqCst);
    let chip = CHIP.load(Ordering::SeqCst) as HWND;
    if !chip.is_null() {
        UnregisterHotKey(chip, HOTKEY_STOP);
        PostMessageW(chip, 0x0010, 0, 0); // WM_CLOSE
    }
    let preview = PREVIEW.swap(0, Ordering::SeqCst) as HWND;
    if !preview.is_null() {
        PostMessageW(preview, 0x0010, 0, 0); // WM_CLOSE
    }
    let panel = PANEL;
    if panel.is_null() {
        return;
    }
    // ✓ -> 拼好的长图；× -> 原来那张截图
    let bitmap = if confirm { image } else { original };
    let payload = Box::new((bitmap, REGION));
    let pointer = Box::into_raw(payload);
    PostMessageW(panel, crate::WM_APP_SCROLL_DONE, pointer as WPARAM, 0);
}

// ---------------------------------------------------------------- 两个小窗口

unsafe extern "system" fn border_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let dc = BeginPaint(hwnd, &mut ps);
            let mut rect: RECT = std::mem::zeroed();
            windows_sys::Win32::UI::WindowsAndMessaging::GetClientRect(hwnd, &mut rect);
            let brush = CreateSolidBrush(crate::theme::ui().accent);
            FillRect(dc, &rect, brush);
            DeleteObject(brush as *mut _);
            EndPaint(hwnd, &mut ps);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// 胶囊里两个按钮的位置（客户区坐标）：✓ 和 ×
fn chip_buttons() -> (RECT, RECT) {
    let size = s(26.0);
    let top = (CHIP_H - size) / 2;
    let ok = RECT {
        left: CHIP_W - size - s(46.0),
        top,
        right: CHIP_W - s(46.0),
        bottom: top + size,
    };
    let cancel = RECT {
        left: CHIP_W - size - s(12.0),
        top,
        right: CHIP_W - s(12.0),
        bottom: top + size,
    };
    (ok, cancel)
}

unsafe extern "system" fn chip_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_PAINT => {
            paint_chip(hwnd);
            0
        }
        WM_LBUTTONUP => {
            let x = (lparam as i32) & 0xFFFF;
            let y = ((lparam as i32) >> 16) & 0xFFFF;
            let (ok, cancel) = chip_buttons();
            let inside = |r: &RECT| x >= r.left && x <= r.right && y >= r.top && y <= r.bottom;
            if inside(&ok) {
                CONFIRM.store(true, Ordering::SeqCst);
                STOP.store(true, Ordering::SeqCst);
            } else if inside(&cancel) {
                CONFIRM.store(false, Ordering::SeqCst);
                STOP.store(true, Ordering::SeqCst);
            }
            0
        }
        0x0010 => {
            // WM_CLOSE
            DestroyWindow(hwnd);
            0
        }
        WM_DESTROY => {
            let border = BORDER_HWND.swap(0, Ordering::SeqCst) as HWND;
            if !border.is_null() {
                DestroyWindow(border);
            }
            CHIP.store(0, Ordering::SeqCst);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe extern "system" fn preview_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_PAINT => {
            paint_preview(hwnd);
            0
        }
        0x0010 => {
            // WM_CLOSE
            DestroyWindow(hwnd);
            0
        }
        WM_DESTROY => {
            PREVIEW.store(0, Ordering::SeqCst);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

thread_local! {
    /// 预览窗口的后备缓冲（尺寸变了才重建），避免每帧先填底色再贴图闪烁
    static PREVIEW_BACK: std::cell::RefCell<Option<(i32, i32, HDC, HBITMAP)>> =
        std::cell::RefCell::new(None);
}

/// 把缩略图画进右侧那个小窗口：先画到后备缓冲，再整块贴上去
unsafe fn paint_preview(hwnd: HWND) {
    let mut ps: PAINTSTRUCT = std::mem::zeroed();
    let window_dc = BeginPaint(hwnd, &mut ps);
    let mut client: RECT = std::mem::zeroed();
    windows_sys::Win32::UI::WindowsAndMessaging::GetClientRect(hwnd, &mut client);
    if client.right <= 0 || client.bottom <= 0 {
        EndPaint(hwnd, &mut ps);
        return;
    }

    // 双缓冲：先画到后备 DC，最后一次性贴到窗口（否则每帧先填底色再贴图会闪）
    let back = PREVIEW_BACK.with(|cell| {
        let mut guard = cell.borrow_mut();
        match guard.as_ref() {
            Some((w, h, dc, _dib)) if *w == client.right && *h == client.bottom => Some(*dc),
            _ => {
                if let Some((_, _, old_dc, old_dib)) = guard.take() {
                    DeleteObject(old_dib as *mut _);
                    DeleteDC(old_dc);
                }
                let (mem, dib, _bits) = make_dib(client.right, client.bottom);
                if mem.is_null() || dib.is_null() {
                    if !dib.is_null() {
                        DeleteObject(dib as *mut _);
                    }
                    if !mem.is_null() {
                        DeleteDC(mem);
                    }
                    None
                } else {
                    *guard = Some((client.right, client.bottom, mem, dib));
                    Some(mem)
                }
            }
        }
    });
    let Some(dc) = back else {
        EndPaint(hwnd, &mut ps);
        return;
    };

    let ui = crate::theme::ui();
    let brush = CreateSolidBrush(ui.chip);
    FillRect(dc, &client, brush);
    DeleteObject(brush as *mut _);

    // 缩略图：锁住期间直接拷进临时 DIB，别把整张缩略图 clone 一份
    let snapshot = THUMB
        .lock()
        .ok()
        .and_then(|guard| guard.as_ref().map(|(w, h, p)| (*w, *h, p.clone())));
    if let Some((thumb_w, thumb_h, pixels)) = snapshot {
        if thumb_w > 0 && thumb_h > 0 {
            let max_w = (client.right - 8).max(1);
            let max_h = (client.bottom - 8).max(1);
            let scale = (max_w as f32 / thumb_w as f32).min(max_h as f32 / thumb_h as f32);
            let draw_w = (thumb_w as f32 * scale).max(1.0) as i32;
            let draw_h = (thumb_h as f32 * scale).max(1.0) as i32;
            let left = 4 + (max_w - draw_w) / 2;
            let top = 4 + (max_h - draw_h) / 2;

            let (mem, dib, bits) = make_dib(thumb_w, thumb_h);
            if !mem.is_null() && !dib.is_null() && !bits.is_null() {
                std::ptr::copy_nonoverlapping(
                    pixels.as_ptr(),
                    bits,
                    (thumb_w * thumb_h * 4) as usize,
                );
                if draw_w == thumb_w && draw_h == thumb_h {
                    BitBlt(dc, left, top, draw_w, draw_h, mem, 0, 0, SRCCOPY);
                } else {
                    SetStretchBltMode(dc, HALFTONE);
                    StretchBlt(dc, left, top, draw_w, draw_h, mem, 0, 0, thumb_w, thumb_h, SRCCOPY);
                }
                DeleteObject(dib as *mut _);
                DeleteDC(mem);
            }
        }
    }

    // 一圈细边框
    let pen = windows_sys::Win32::Graphics::Gdi::CreatePen(0, 1, ui.border);
    let old_pen = SelectObject(dc, pen as HGDIOBJ);
    let old_brush = SelectObject(
        dc,
        windows_sys::Win32::Graphics::Gdi::GetStockObject(
            windows_sys::Win32::Graphics::Gdi::NULL_BRUSH,
        ),
    );
    windows_sys::Win32::Graphics::Gdi::Rectangle(
        dc,
        client.left,
        client.top,
        client.right,
        client.bottom,
    );
    SelectObject(dc, old_brush);
    SelectObject(dc, old_pen);
    DeleteObject(pen as *mut _);

    BitBlt(window_dc, 0, 0, client.right, client.bottom, dc, 0, 0, SRCCOPY);
    EndPaint(hwnd, &mut ps);
}

unsafe fn paint_chip(hwnd: HWND) {
    let mut ps: PAINTSTRUCT = std::mem::zeroed();
    let dc = BeginPaint(hwnd, &mut ps);
    let mut rect: RECT = std::mem::zeroed();
    windows_sys::Win32::UI::WindowsAndMessaging::GetClientRect(hwnd, &mut rect);

    let ui = crate::theme::ui();
    let brush = CreateSolidBrush(ui.surface);
    FillRect(dc, &rect, brush);
    DeleteObject(brush as *mut _);

    let pen = windows_sys::Win32::Graphics::Gdi::CreatePen(0, 1, ui.border);
    let old_pen = SelectObject(dc, pen as HGDIOBJ);
    let old_brush = SelectObject(
        dc,
        windows_sys::Win32::Graphics::Gdi::GetStockObject(
            windows_sys::Win32::Graphics::Gdi::NULL_BRUSH,
        ),
    );
    windows_sys::Win32::Graphics::Gdi::RoundRect(
        dc,
        rect.left,
        rect.top,
        rect.right,
        rect.bottom,
        12,
        12,
    );
    SelectObject(dc, old_brush);
    SelectObject(dc, old_pen);
    DeleteObject(pen as *mut _);

    let font = CreateFontW(
        -14,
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
    let old_font = SelectObject(dc, font as HGDIOBJ);
    SetBkMode(dc, 1);
    SetTextColor(dc, ui.text);
    let mut title = RECT {
        left: 12,
        top: 4,
        right: rect.right - s(96.0),
        bottom: 32,
    };
    let hint = match HINT.load(Ordering::SeqCst) {
        1 => "继续往下滚",
        2 => "重叠不足，往回滚一点",
        3 => "到上限了，点 ✓ 结束",
        4 => "到底了 · 点 ✓ 结束（还能自己接着滚）",
        5 => "你先滚，我让一会儿",
        _ => {
            if AUTO.load(Ordering::SeqCst) {
                "自动滚动中 · 想自己滚就直接滚"
            } else {
                "把鼠标放进选区慢滚"
            }
        }
    };
    DrawTextW(
        dc,
        wide(hint).as_ptr(),
        -1,
        &mut title,
        DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
    );
    SetTextColor(dc, ui.text3);
    let mut status = RECT {
        left: 12,
        top: 30,
        right: rect.right - s(96.0),
        bottom: 58,
    };
    let rows = APPENDED.load(Ordering::SeqCst);
    let text = format!("已拼接 {rows} px", rows = rows);
    DrawTextW(
        dc,
        wide(&text).as_ptr(),
        -1,
        &mut status,
        DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
    );
    SelectObject(dc, old_font);
    DeleteObject(font as *mut _);

    // ✓：主题蓝底白勾
    let (ok, cancel) = chip_buttons();
    let ok_brush = CreateSolidBrush(ui.accent);
    let ok_pen = windows_sys::Win32::Graphics::Gdi::CreatePen(0, 1, ui.accent);
    let old_b = SelectObject(dc, ok_brush as HGDIOBJ);
    let old_p = SelectObject(dc, ok_pen as HGDIOBJ);
    windows_sys::Win32::Graphics::Gdi::RoundRect(
        dc,
        ok.left,
        ok.top,
        ok.right,
        ok.bottom,
        s(8.0),
        s(8.0),
    );
    SelectObject(dc, old_p);
    SelectObject(dc, old_b);
    DeleteObject(ok_pen as *mut _);
    DeleteObject(ok_brush as *mut _);
    let check_font = CreateFontW(
        -16,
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
    let old_cf = SelectObject(dc, check_font as HGDIOBJ);
    SetTextColor(dc, 0x00FF_FFFF);
    let mut ok_text = ok;
    DrawTextW(
        dc,
        wide("✓").as_ptr(),
        -1,
        &mut ok_text,
        DT_CENTER | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
    );
    // ×：灰底灰叉
    let cancel_brush = CreateSolidBrush(ui.chip);
    let cancel_pen = windows_sys::Win32::Graphics::Gdi::CreatePen(0, 1, ui.chip);
    let old_b = SelectObject(dc, cancel_brush as HGDIOBJ);
    let old_p = SelectObject(dc, cancel_pen as HGDIOBJ);
    windows_sys::Win32::Graphics::Gdi::RoundRect(
        dc,
        cancel.left,
        cancel.top,
        cancel.right,
        cancel.bottom,
        s(8.0),
        s(8.0),
    );
    SelectObject(dc, old_p);
    SelectObject(dc, old_b);
    DeleteObject(cancel_pen as *mut _);
    DeleteObject(cancel_brush as *mut _);
    SetTextColor(dc, ui.text2);
    let mut cancel_text = cancel;
    DrawTextW(
        dc,
        wide("×").as_ptr(),
        -1,
        &mut cancel_text,
        DT_CENTER | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
    );
    SelectObject(dc, old_cf);
    DeleteObject(check_font as *mut _);

    EndPaint(hwnd, &mut ps);
}

/// 自测：在给定屏幕区域上跑 N 秒「抓帧 + 拼接」，把结果存 PNG（滚动由外面驱动）。
/// 用来在没人盯着屏幕时验证拼接算法对真实内容是否成立：
///   NST_SCROLL_TEST="x,y,w,h,秒数,out.png" netspeed.exe
pub unsafe fn selftest(spec: &str) -> bool {
    let parts: Vec<&str> = spec.split(',').collect();
    if parts.len() != 6 {
        return false;
    }
    let x: i32 = parts[0].trim().parse().unwrap_or(0);
    let y: i32 = parts[1].trim().parse().unwrap_or(0);
    let w: i32 = parts[2].trim().parse().unwrap_or(0);
    let h: i32 = parts[3].trim().parse().unwrap_or(0);
    let seconds: u64 = parts[4].trim().parse().unwrap_or(6);
    let path = parts[5].trim();
    if w < 32 || h < 32 || path.is_empty() {
        return false;
    }
    let Some(seed) = capture_rect(x, y, w, h) else {
        return false;
    };
    let mut stitcher = Stitcher::new(seed);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(seconds);
    while std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(80));
        if let Some(frame) = capture_rect(x, y, w, h) {
            let outcome = match stitcher.push(frame) {
                Pushed::Appended => "接上".to_string(),
                Pushed::Unchanged => "没滚动".to_string(),
                Pushed::Lost => format!("对不上 best={:?}", stitcher.last_best),
            };
            crate::debug_log(&format!(
                "scroll test: {outcome} -> {} 行",
                stitcher.height()
            ));
        }
    }
    let image = stitcher.image();
    crate::debug_log(&format!(
        "scroll test: 结束 {}x{}",
        image.width, image.height
    ));
    let mut rgba = Vec::with_capacity((image.width * image.height * 4) as usize);
    for pixel in image.pixels.chunks_exact(4) {
        rgba.push(pixel[2]);
        rgba.push(pixel[1]);
        rgba.push(pixel[0]);
        rgba.push(255);
    }
    match image::RgbaImage::from_raw(image.width as u32, image.height as u32, rgba) {
        Some(buffer) => buffer.save(path).is_ok(),
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pushed_variants_are_comparable() {
        // Pushed 要能比较和拷贝：抓帧循环里按它决定提示文字
        assert!(matches!(Pushed::Appended, Pushed::Appended));
        assert!(!matches!(Pushed::Appended, Pushed::Lost));
        let copied = Pushed::Unchanged;
        assert!(matches!(copied, Pushed::Unchanged));
    }

    /// 往文档的某一段上套一条「固定栏」：这几十行每一帧都一模一样
    fn bar(width: i32, height: i32, seed: u32) -> Bitmap {
        let mut bitmap = Bitmap {
            width,
            height,
            pixels: vec![0; (width * height * 4) as usize],
        };
        for y in 0..height {
            for x in 0..width {
                let v = (((x as u32 * 7 + y as u32 * 13 + seed) % 90) + 120) as u8;
                let offset = ((y * width + x) * 4) as usize;
                bitmap.pixels[offset] = v;
                bitmap.pixels[offset + 1] = v;
                bitmap.pixels[offset + 2] = v;
                bitmap.pixels[offset + 3] = 255;
            }
        }
        bitmap
    }

    fn concat(parts: &[Bitmap]) -> Bitmap {
        let width = parts[0].width;
        let height: i32 = parts.iter().map(|part| part.height).sum();
        let mut pixels = Vec::with_capacity((width * height * 4) as usize);
        for part in parts {
            pixels.extend_from_slice(&part.pixels[..(part.width * part.height * 4) as usize]);
        }
        Bitmap {
            width,
            height,
            pixels,
        }
    }

    /// 从长文档里裁一段出来（模拟「显示器里看到的那一屏」）
    fn crop(doc: &Bitmap, top: i32, height: i32) -> Bitmap {
        let width = doc.width;
        let start = (top as usize) * width as usize * 4;
        let len = (height as usize) * width as usize * 4;
        Bitmap {
            width,
            height,
            pixels: doc.pixels[start..start + len].to_vec(),
        }
    }

    #[test]
    fn sticky_top_bar_is_detected_and_stitched_once() {
        // 40 行吸顶导航 + 正文；导航每一帧都不动（真实网页就是这样）
        let width = 400;
        let bar_h = 40;
        let body_h = 420;
        let nav = bar(width, bar_h, 7);
        let doc = text_like(width, 2000, 0);
        let frame_at = |top: i32| {
            concat(&[nav.clone(), crop(&doc, top, body_h)])
        };
        let mut stitcher = Stitcher::new(frame_at(0));
        for step in [280, 560] {
            assert!(
                matches!(stitcher.push(frame_at(step)), Pushed::Appended),
                "往下滚到 {step} 应该接上"
            );
        }
        assert_eq!(stitcher.skip_top, bar_h, "应该认出 40 行固定顶栏");
        // 长图 = 顶栏一次 + 正文；正文逐字节等于文档开头
        assert_eq!(stitcher.height(), bar_h + body_h + 2 * 280);
        let body = &stitcher.image().pixels[(bar_h as usize) * width as usize * 4
            ..(stitcher.height() as usize) * width as usize * 4];
        let expect = &doc.pixels[..(body_h + 2 * 280) as usize * width as usize * 4];
        assert_eq!(body, expect, "固定顶栏被拼重了，或者正文错位");
    }

    #[test]
    fn sticky_bottom_bar_is_stripped_from_the_canvas() {
        // 正文 + 30 行悬浮工具条；工具条不该出现在长图里
        let width = 400;
        let footer_h = 30;
        let body_h = 420;
        let footer = bar(width, footer_h, 31);
        let doc = text_like(width, 2000, 0);
        let frame_at = |top: i32| concat(&[crop(&doc, top, body_h), footer.clone()]);
        let mut stitcher = Stitcher::new(frame_at(0));
        for step in [250, 500] {
            assert!(
                matches!(stitcher.push(frame_at(step)), Pushed::Appended),
                "往下滚到 {step} 应该接上"
            );
        }
        assert_eq!(stitcher.skip_bottom, footer_h, "应该认出 30 行固定底栏");
        assert_eq!(stitcher.height(), body_h + 2 * 250, "底栏不该占长图的行数");
        let expect = &doc.pixels[..(body_h + 2 * 250) as usize * width as usize * 4];
        assert_eq!(
            stitcher.image().pixels,
            expect,
            "底栏被拼进长图，或者正文错位"
        );
    }

    #[test]
    fn repeated_cards_are_resolved_by_band_consensus() {
        // 顶部两行是**一模一样的两张卡片**（周期 80），正文唯一。
        // 整帧找一个位移时，80 和 160 一样像；但中/下两个条带只在 80 上对得上。
        let width = 400;
        let card_h = 80;
        let card = bar(width, card_h, 91);
        let unique = text_like(width, 1200, 0);
        let doc = concat(&[card.clone(), card.clone(), unique]);
        let frame_at = |top: i32| crop(&doc, top, 480);

        let a = Signature::from_bitmap(&frame_at(0));
        let b = Signature::from_bitmap(&frame_at(80));
        let found = consensus_motion(&a, &b, 0, 0).expect("两个条带应该能在 80 上达成一致");
        assert_eq!(found.0, 80, "多频带共识应给出真实位移");
        assert!(found.1 < 1.0, "误差应该很小，实际 {}", found.1);

        // 拼一下：接进来之后高度只多 80 行，内容不能重复
        let mut stitcher = Stitcher::new(frame_at(0));
        assert!(matches!(stitcher.push(frame_at(80)), Pushed::Appended));
        assert_eq!(stitcher.height(), 480 + 80);
    }

    #[test]
    fn consensus_ignores_one_noisy_band() {
        // 中间条带被一条滚动横幅挡住（对不上），上下两个条带仍然能定出位移
        let width = 400;
        let doc = text_like(width, 1200, 0);
        let frame_at = |top: i32| crop(&doc, top, 420);
        let a = Signature::from_bitmap(&frame_at(0));
        let mut noisy = frame_at(60);
        let band_top = 140;
        for row in band_top..(band_top + 140).min(noisy.height) {
            for x in 0..width {
                let offset = ((row * width + x) * 4) as usize;
                noisy.pixels[offset] = ((x * 3) % 255) as u8;
                noisy.pixels[offset + 1] = 200;
                noisy.pixels[offset + 2] = 40;
            }
        }
        let b = Signature::from_bitmap(&noisy);
        let found = consensus_motion(&a, &b, 0, 0).expect("两个干净条带应该一致");
        assert_eq!(found.0, 60, "被噪声挡住一个条带也要给出正确位移");
    }

    #[test]
    fn auto_scroll_rolls_adaptively_then_holds_at_the_bottom() {
        // 帧高 500：目标是每步滚掉 80%（400 行），留 100 行重叠
        let mut auto = AutoScroll::new(true, 500, 0);
        assert_eq!(auto.state(), AutoState::Rolling);
        // 一开始还不知道「一格滚多少行」，先投两格
        match auto.action(0) {
            AutoAction::Wheel { notches } => assert_eq!(notches, 2),
            other => panic!("第一轮应该投滚轮，实际 {other:?}"),
        }
        // 投完两格，滚了 400 行：学到 200 行/格 → 之后投 2 格刚好
        auto.on_frame(Pushed::Appended, 400, false, 300);
        match auto.action(300) {
            AutoAction::Wheel { notches } => assert!(notches == 2, "2 格正好是 400 行，实际 {notches}"),
            other => panic!("第二轮应该继续投，实际 {other:?}"),
        }
        // 滚得太快（一帧 900 行）：说明页面自己弹了，不是我们投出来的量
        auto.on_frame(Pushed::Appended, 400, false, 600);
        // 一直没新内容 → 到底，驻留
        let mut now = 600;
        let mut wheels = 0;
        for _ in 0..200 {
            now += 260;
            if let AutoAction::Wheel { .. } = auto.action(now) {
                wheels += 1;
            }
        }
        assert!(wheels > 0, "到底之前应该一直在滚");
        assert_eq!(auto.state(), AutoState::AtEnd, "停滞之后应该驻留等用户确认");
        assert_eq!(auto.action(now + 10_000), AutoAction::Idle, "驻留后不再投滚轮");

        // 用户又自己往下滚出新内容：回到自动滚
        auto.on_frame(Pushed::Appended, 300, false, now + 10_100);
        assert_eq!(auto.state(), AutoState::Rolling, "有新内容应该继续滚");
    }

    #[test]
    fn user_scroll_pauses_auto_for_a_while() {
        let mut auto = AutoScroll::new(true, 500, 0);
        let _ = auto.action(0); // 投第一轮
        auto.on_frame(Pushed::Appended, 300, false, 300); // 正常接上
        // 位移远超我们投的量（2 格 × 150 = 300，这次一次来了 1200）→ 用户滚的
        auto.on_frame(Pushed::Appended, 1200, false, 400);
        assert_eq!(auto.state(), AutoState::Yielding, "应该让位");
        assert_eq!(auto.action(500), AutoAction::Idle, "让位期间不投滚轮");
        // 让位 1.5 秒后自动恢复
        assert!(
            matches!(
                auto.action(400 + AUTO_YIELD_MS + 1),
                AutoAction::Wheel { .. }
            ),
            "让位结束后应该恢复自动滚"
        );
        assert_eq!(auto.state(), AutoState::Rolling);

        // 往上滚也算用户介入
        let mut auto = AutoScroll::new(true, 500, 0);
        let _ = auto.action(0);
        auto.on_frame(Pushed::Appended, 200, true, 300);
        assert_eq!(auto.state(), AutoState::Yielding, "往上滚应该让位");
    }

    #[test]
    fn auto_off_never_injects_wheels() {
        let mut auto = AutoScroll::new(false, 500, 0);
        assert!(!auto.enabled());
        assert_eq!(auto.state(), AutoState::Off);
        for now in [0, 1_000, 10_000] {
            assert_eq!(auto.action(now), AutoAction::Idle, "关掉就不该投滚轮");
        }
        // 会话中途打开：立刻开始滚
        auto.set_enabled(true, 11_000);
        assert!(matches!(auto.action(11_000), AutoAction::Wheel { .. }));
        // 再关掉：马上停
        auto.set_enabled(false, 11_100);
        assert_eq!(auto.action(11_100), AutoAction::Idle);
    }

    #[test]
    fn set_auto_round_trips_through_the_global_switch() {
        set_auto(false);
        assert!(!AUTO.load(Ordering::SeqCst), "set_auto(false) 之后应该是手动模式");
        set_auto(true);
        assert!(AUTO.load(Ordering::SeqCst), "set_auto(true) 之后应该恢复自动");
    }

    /// 每一行都唯一的内容：行号编码进颜色 + 一点位置纹理，任何两行都不会撞
    fn unique_doc(width: i32, height: i32) -> Bitmap {
        let mut bitmap = Bitmap {
            width,
            height,
            pixels: vec![0; (width * height * 4) as usize],
        };
        for y in 0..height {
            // 行号做一次散列：既保证每行唯一，又不会有周期性（周期性会让「上滚 100」
            // 和「下滚 100」看起来一样，测试就测不出方向搞反的 bug）
            let base = ((y as u32).wrapping_mul(2_654_435_761) >> 24) as u8;
            for x in 0..width {
                let v = base.wrapping_add(((x as u32 * 31 + y as u32 * 7) % 40) as u8);
                let offset = ((y * width + x) * 4) as usize;
                bitmap.pixels[offset] = v;
                bitmap.pixels[offset + 1] = v.wrapping_add(17);
                bitmap.pixels[offset + 2] = v.wrapping_add(33);
                bitmap.pixels[offset + 3] = 255;
            }
        }
        bitmap
    }

    #[test]
    fn up_then_down_keeps_every_row_exactly_once() {
        // 用户报的：往上滚一段、再往下滚回来，长图就错了。
        // 视口 200 行、内容 600 行，每行唯一；先滚到中段，再往下、往上（进未知区）、
        // 最后一路往下滚回来。最终每一行必须恰好出现一次、顺序正确。
        let width = 400;
        let view = 200;
        let doc = unique_doc(width, 600);
        let frame_at = |top: i32| crop(&doc, top, view);

        let mut stitcher = Stitcher::new(frame_at(200));
        // 往下滚两屏 → 往上滚两屏（都在已知区域，不该再拼）→ 再往上两屏（进未知区，前插）
        let steps: [(i32, bool); 6] = [
            (300, true),
            (400, true),
            (300, false),
            (200, false),
            (100, true),
            (0, true),
        ];
        for (step, should_append) in steps {
            let pushed = stitcher.push(frame_at(step));
            if should_append {
                assert!(
                    matches!(pushed, Pushed::Appended),
                    "滚到 {step} 应该接上（往上滚进未知区要前插）"
                );
            } else {
                assert!(
                    matches!(pushed, Pushed::Unchanged),
                    "滚到 {step} 是已经拼过的区域，不该重复拼接"
                );
            }
        }
        assert_eq!(stitcher.height(), 600, "往上滚补齐之后应该正好 600 行");
        let expect = &doc.pixels[..(600 * width * 4) as usize];
        assert_eq!(stitcher.image().pixels, expect, "往上滚之后内容错位/重复");

        // 再一路往下滚回来：全在长图里，一行都不该再加
        for step in [100, 200, 300, 400] {
            assert!(
                matches!(stitcher.push(frame_at(step)), Pushed::Unchanged),
                "往下滚回 {step} 不该重复拼接"
            );
        }        assert_eq!(stitcher.height(), 600, "回来之后高度不该变");
        assert_eq!(stitcher.image().pixels, expect, "来回滚之后内容变了");
    }

    #[test]
    fn up_then_down_mid_document_stays_contiguous() {
        // 从文档中段开始，只往上滚一屏、再滚回来：覆盖到哪就只该有那一段
        let width = 400;
        let view = 200;
        let doc = unique_doc(width, 600);
        let frame_at = |top: i32| crop(&doc, top, view);
        let mut stitcher = Stitcher::new(frame_at(200));
        for step in [300, 400, 300, 200, 100, 200, 400] {
            let _ = stitcher.push(frame_at(step));
        }
        assert_eq!(stitcher.height(), 500, "应该只覆盖 100..600");
        let start = (100 * width * 4) as usize;
        let expect = &doc.pixels[start..start + 500 * width as usize * 4];
        assert_eq!(stitcher.image().pixels, expect, "中段往上前插后内容错位");
    }

    #[test]
    fn scrolling_up_at_the_very_top_never_duplicates() {
        // 已经在文档顶端了，再"往上"（真实里是橡皮筋回弹）：内容不变，必须判没动
        let width = 400;
        let view = 200;
        let doc = unique_doc(width, 400);
        let top = crop(&doc, 0, view);
        let mut stitcher = Stitcher::new(top.clone());
        for round in 0..4 {
            assert!(
                matches!(stitcher.push(top.clone()), Pushed::Unchanged),
                "第 {round} 次回弹不该前插"
            );
        }
        assert_eq!(stitcher.height(), view, "顶端回弹不能把长图拉长");
        assert_eq!(
            stitcher.image().pixels,
            top.pixels,
            "顶端回弹不能改内容"
        );
    }

    #[test]
    fn prepend_is_capped_at_one_screen() {
        // 位移算飞了（一帧"往上"跳了 5 屏）：宁可判定位失败，也不能无限往上长
        let width = 400;
        let view = 200;
        let doc = unique_doc(width, 2000);
        let mut stitcher = Stitcher::new(crop(&doc, 1000, view));
        let before = stitcher.height();
        let pushed = stitcher.push(crop(&doc, 900, view)); // 正常一屏内
        assert!(matches!(pushed, Pushed::Appended));
        assert_eq!(stitcher.height(), before + 100);
    }

    fn frame(width: i32, height: i32, top_row: i32) -> Bitmap {
        let mut bitmap = Bitmap {
            width,
            height,
            pixels: vec![0; (width * height * 4) as usize],
        };
        for y in 0..height {
            let mut seed = ((top_row + y) as u32).wrapping_mul(2_654_435_761);
            for x in 0..width {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let value = (seed >> 24) as u8;
                let offset = ((y * width + x) * 4) as usize;
                bitmap.pixels[offset] = value;
                bitmap.pixels[offset + 1] = value;
                bitmap.pixels[offset + 2] = value;
                bitmap.pixels[offset + 3] = 255;
            }
        }
        bitmap
    }

    /// 造一张「像截图」的图：白底 + 一行行深浅不一的墨块（模拟文字行）+ 轻噪声。
    /// 每一行的墨块位置由「文档行号」播种，行与行之间没有周期性，
    /// 这样才能测出「会不会对错行」。
    fn text_like(width: i32, height: i32, top_row: i32) -> Bitmap {
        let mut bitmap = Bitmap {
            width,
            height,
            pixels: vec![0; (width * height * 4) as usize],
        };
        for y in 0..height {
            let doc_row = top_row + y;
            let mut seed = (doc_row as u32).wrapping_mul(2_654_435_761) ^ 0x9E37_79B9;
            let in_line = (doc_row % 24) < 16;
            // 这一行的墨块：起点和长度都由行号决定
            let mut ink = vec![(0i32, 0i32); 6];
            for slot in ink.iter_mut() {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let x0 = (seed >> 8) % (width as u32) as u32;
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let len = 10 + (seed >> 20) % 80;
                *slot = (x0 as i32, len as i32);
            }
            for x in 0..width {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let noise = ((seed >> 28) as i32 - 8).clamp(-6, 6);
                let mut value = 246i32;
                if in_line {
                    for (x0, len) in &ink {
                        if x >= *x0 && x < *x0 + *len {
                            value = 70;
                            break;
                        }
                    }
                }
                let v = (value + noise).clamp(0, 255) as u8;
                let offset = ((y * width + x) * 4) as usize;
                bitmap.pixels[offset] = v;
                bitmap.pixels[offset + 1] = v;
                bitmap.pixels[offset + 2] = v;
                bitmap.pixels[offset + 3] = 255;
            }
        }
        bitmap
    }


    #[test]
    fn tail_extension_adds_bottom_strip_when_frame_grows() {
        // 先按「短帧」拼一段（模拟胶囊压着、只抓上半截）
        let doc = text_like(600, 800, 0);
        let mut short = doc.clone();
        short.height = 500;
        short.pixels.truncate((600 * 500 * 4) as usize);
        let mut stitcher = Stitcher::new(short);
        assert_eq!(stitcher.height(), 500);

        // 收尾：胶囊收掉，同一块内容整帧抓下来（内容没滚，但多了下面 300 行）
        let mut full = doc.clone();
        full.height = 800;
        full.pixels.truncate((600 * 800 * 4) as usize);
        assert!(stitcher.extend_with_tail(&full), "应该能把底部补上");
        assert_eq!(stitcher.height(), 800);
    }

    #[test]
    fn stitches_scrolled_frame() {
        let first = frame(80, 200, 0);
        let mut stitcher = Stitcher::new(first);
        let next = frame(80, 200, 60);
        assert!(matches!(stitcher.push(next), Pushed::Appended));
        assert_eq!(stitcher.height(), 260);
    }

    #[test]
    fn identical_frame_is_unchanged() {
        let first = frame(80, 200, 0);
        let mut stitcher = Stitcher::new(first);
        let same = frame(80, 200, 0);
        assert!(matches!(stitcher.push(same), Pushed::Unchanged));
        assert_eq!(stitcher.height(), 200);
    }

    #[test]
    fn unrelated_frame_is_lost() {
        let first = frame(80, 200, 0);
        let mut stitcher = Stitcher::new(first);
        let mut noise = frame(80, 200, 0);
        for (index, byte) in noise.pixels.iter_mut().enumerate() {
            if index % 4 != 3 {
                *byte = ((index * 37) % 255) as u8;
            }
        }
        assert!(matches!(stitcher.push(noise), Pushed::Lost));
        assert_eq!(stitcher.height(), 200);
    }

    #[test]
    fn repeated_scrolls_keep_growing() {
        // 真实抓屏里相邻两帧的重叠区是**同一份像素**；以前这里每帧用不同 seed 现造，
        // 重叠区根本不一样，像素核对自然过不了。改成从同一张长内容里裁。
        let doc = frame(60, 120 + 5 * 40, 0);
        let mut stitcher = Stitcher::new(crop(&doc, 0, 120));
        for step in 1..=5 {
            let next = crop(&doc, step * 40, 120);
            assert!(matches!(stitcher.push(next), Pushed::Appended));
        }
        assert_eq!(stitcher.height(), 120 + 5 * 40);
    }



    #[test]
    fn scrolling_down_appends_exact_rows_without_duplicates() {
        // 文档 1500 行，窗口 400 行，一次滚 300 行：拼出来必须正好 1300 行且内容逐字节一致
        let doc_height = 1500;
        let window = 400;
        let step = 300;
        let doc = text_like(400, doc_height, 0);
        let crop = |top: i32| {
            let mut piece = doc.clone();
            let start = (top * 400 * 4) as usize;
            let len = (window * 400 * 4) as usize;
            piece.pixels = doc.pixels[start..start + len].to_vec();
            piece.height = window;
            piece
        };
        let mut stitcher = Stitcher::new(crop(0));
        for round in 1..=3 {
            let next = crop(round * step);
            match stitcher.push(next) {
                Pushed::Appended => {}
                other => panic!("round {round} 没接上: {}", match other {
                    Pushed::Unchanged => "没滚动",
                    Pushed::Lost => "对不上",
                    _ => "?",
                }),
            }
        }
        assert_eq!(stitcher.height(), window + 3 * step);
        // 拼出来的整幅内容必须和文档的开头 window+3*step 行完全一样（有重复就对不上）
        let expect = &doc.pixels[..(stitcher.height() as usize * 400 * 4)];
        assert_eq!(stitcher.image().pixels, expect, "拼出来出现重复或缺行");
    }

    #[test]
    fn scrolling_up_prepends_rows() {
        for step in [19, 40, 113] {
            let first = text_like(600, 500, 400); // 文档第 400..900 行
            let mut stitcher = Stitcher::new(first);
            let up = text_like(600, 500, 400 - step); // 往上滚：上面多出 step 行
            match stitcher.push(up) {
                Pushed::Appended => {
                    assert_eq!(stitcher.height(), 500 + step, "step={step}");
                    // 新接上的应该是文档最上面的那 step 行
                    let expect = text_like(600, step, 400 - step);
                    let got = &stitcher.image().pixels[..(600 * step * 4) as usize];
                    assert_eq!(got, &expect.pixels[..], "step={step} 头部内容不对");
                }
                _ => panic!("往上滚 step={step} 没接上"),
            }
        }
    }

    #[test]
    fn scroll_session_with_backtracking_matches_document() {
        // 一整段真实节奏：下去、回来一点、再下去、又回来……最后整幅必须和文档逐字节一致
        let width = 500;
        let window = 600;
        let doc = text_like(width, 2400, 0);
        let crop = |top: i32| {
            let mut piece = doc.clone();
            let start = (top as usize) * width as usize * 4;
            let len = (window as usize) * width as usize * 4;
            piece.pixels = doc.pixels[start..start + len].to_vec();
            piece.height = window;
            piece
        };
        let mut stitcher = Stitcher::new(crop(0));
        let mut top = 0;
        let mut bottom = window;
        for step in [260, 90, -180, 300, -40, 120] {
            top += step;
            bottom = bottom.max(top + window);
            let _ = stitcher.push(crop(top));
            assert_eq!(stitcher.height(), bottom, "滚到 {top} 时长图高度不对");
            let expect = &doc.pixels[..(bottom as usize * width as usize * 4)];
            assert_eq!(stitcher.image().pixels, expect, "滚到 {top} 时内容重复/错行");
        }
        assert_eq!(stitcher.height(), 1150);
    }

    #[test]
    fn recovers_position_from_image_when_previous_frame_is_unusable() {
        // 中间掉了一帧：没有「上一帧」可比位移，只能去长图里对位置，把内容捞回来
        let width = 500;
        let window = 600;
        let doc = text_like(width, 2400, 0);
        let crop = |top: i32| {
            let mut piece = doc.clone();
            let start = (top as usize) * width as usize * 4;
            let len = (window as usize) * width as usize * 4;
            piece.pixels = doc.pixels[start..start + len].to_vec();
            piece.height = window;
            piece
        };
        let mut stitcher = Stitcher::new(crop(0));
        assert!(matches!(stitcher.push(crop(300)), Pushed::Appended));
        assert_eq!(stitcher.height(), 900);

        // 上一帧没了：位移算不出来，但这帧其实和长图有 300 行重叠
        stitcher.prev = None;
        assert!(
            matches!(stitcher.push(crop(600)), Pushed::Appended),
            "应该靠长图把位置找回来"
        );
        assert_eq!(stitcher.height(), 1200);
        let expect = &doc.pixels[..(1200 * width * 4) as usize];
        assert_eq!(stitcher.image().pixels, expect, "掉帧后内容错位/漏行");
    }

    #[test]
    fn anchor_finds_row_and_rejects_foreign_frame() {
        let width = 500;
        let window = 600;
        let doc = text_like(width, 2400, 0);
        let crop = |top: i32| {
            let mut piece = doc.clone();
            let start = (top as usize) * width as usize * 4;
            let len = (window as usize) * width as usize * 4;
            piece.pixels = doc.pixels[start..start + len].to_vec();
            piece.height = window;
            piece
        };
        let mut stitcher = Stitcher::new(crop(0));
        assert!(matches!(stitcher.push(crop(300)), Pushed::Appended)); // 长图 0..900

        for top in [0, 60, 240, 300] {
            let frame = crop(top);
            let sigs: Vec<[u8; SIG]> = (0..frame.height).map(|y| row_sig(&frame, y)).collect();
            let (found, ratio) = stitcher.anchor_top(&frame, &sigs).expect("应该找得到位置");
            assert_eq!(found, top, "回找的行号不对");
            assert!(ratio < 0.02, "差异率太高: {ratio}");
        }

        // 完全不搭界的一帧：必须拒绝，不能硬塞一个位置
        let mut foreign = crop(0);
        for (index, byte) in foreign.pixels.iter_mut().enumerate() {
            if index % 4 != 3 {
                *byte = ((index * 37 + 11) % 255) as u8;
            }
        }
        let sigs: Vec<[u8; SIG]> = (0..foreign.height).map(|y| row_sig(&foreign, y)).collect();
        assert!(stitcher.anchor_top(&foreign, &sigs).is_none(), "不该给无关帧找到位置");
    }

    #[test]
    fn scrolling_down_then_up_then_down_never_duplicates() {
        // 用户报的那个：往下滚 → 往上滚 → 再往下滚，图里出现两份同样的内容
        let width = 400;
        let window = 600;
        let doc = text_like(width, 2400, 0);
        let crop = |top: i32| {
            let mut piece = doc.clone();
            let start = (top as usize) * width as usize * 4;
            let len = (window as usize) * width as usize * 4;
            piece.pixels = doc.pixels[start..start + len].to_vec();
            piece.height = window;
            piece
        };
        let mut stitcher = Stitcher::new(crop(0));
        for top in [300, 600, 900] {
            assert!(
                matches!(stitcher.push(crop(top)), Pushed::Appended),
                "往下滚到 {top} 应该接上"
            );
        }
        assert_eq!(stitcher.height(), 1500);

        // 往回滚：这段早拼过了，一行都不该再加
        assert!(
            matches!(stitcher.push(crop(600)), Pushed::Unchanged),
            "往回滚不该接新内容"
        );
        assert_eq!(stitcher.height(), 1500, "往回滚把内容拼重了");

        // 又滚回原处：还是不该变长
        assert!(
            matches!(stitcher.push(crop(900)), Pushed::Unchanged),
            "滚回原处不该接新内容"
        );
        assert_eq!(stitcher.height(), 1500, "滚回原处把内容拼重了");

        // 继续往下：只接新露出来的那 300 行
        assert!(matches!(stitcher.push(crop(1200)), Pushed::Appended));
        assert_eq!(stitcher.height(), 1800);

        // 整幅内容必须和文档 0..1800 行逐字节一致（重复、错行都会在这里露出来）
        let expect = &doc.pixels[..(stitcher.height() as usize * width as usize * 4)];
        assert_eq!(stitcher.image().pixels, expect, "来回滚之后内容重复/错行");
    }

    #[test]
    fn scrolling_up_past_top_only_adds_rows_above() {
        // 首帧从文档第 400 行起，往上滚 113 行：只该补 287..400 这 113 行
        let width = 600;
        let window = 500;
        let step = 113;
        let doc = text_like(width, 1200, 0);
        let crop = |top: i32| {
            let mut piece = doc.clone();
            let start = (top as usize) * width as usize * 4;
            let len = (window as usize) * width as usize * 4;
            piece.pixels = doc.pixels[start..start + len].to_vec();
            piece.height = window;
            piece
        };
        let mut stitcher = Stitcher::new(crop(400));
        assert!(matches!(stitcher.push(crop(400 - step)), Pushed::Appended));
        assert_eq!(stitcher.height(), window + step);
        // 拼出来的应该是文档 287..1200 行：补在头上的 113 行 + 原来的 500 行
        let start = ((400 - step) as usize) * width as usize * 4;
        let end = start + (window + step) as usize * width as usize * 4;
        let expect = &doc.pixels[start..end];
        assert_eq!(stitcher.image().pixels, expect, "往上越顶之后头部内容不对");

        // 再往下一滚回 400：整段都在长图里了，不该再长
        assert!(matches!(stitcher.push(crop(400)), Pushed::Unchanged));
        assert_eq!(stitcher.height(), window + step, "滚回去又拼重了");
    }

    #[test]
    fn realistic_text_stitches_for_various_scroll_steps() {
        for step in [19, 37, 113, 240] {
            let first = text_like(600, 500, 0);
            let mut stitcher = Stitcher::new(first);
            let next = text_like(600, 500, step);
            match stitcher.push(next) {
                Pushed::Appended => {
                    assert_eq!(stitcher.height(), 500 + step, "step={step} 应该只接上 {step} 行");
                }
                _ => panic!("step={step} 没接上"),
            }
        }
    }

    #[test]
    fn seam_blend_mixes_only_the_overlap_band() {
        let width = 40;
        let image = Bitmap {
            width,
            height: 30,
            pixels: vec![100; (width * 30 * 4) as usize],
        };
        let mut stitcher = Stitcher::new(image);
        // 这一帧和长图末尾重叠 5 行，重叠的那几行是 200（模拟一点点错位）
        let frame = Bitmap {
            width,
            height: 30,
            pixels: vec![200; (width * 30 * 4) as usize],
        };
        stitcher.blend_seam(&frame, 5);

        let stride = (width * 4) as usize;
        let sample = |row: i32| stitcher.image().pixels[row as usize * stride] as i32;
        let (a, b, c) = (sample(27), sample(28), sample(29));
        assert!(a > 100 && b > a && c > b, "越靠近接缝越偏向新帧: {a} {b} {c}");
        assert!(c < 200, "接缝处不该整行被新帧替换");
        assert_eq!(sample(0), 100, "重叠带以外的行不能动");
        assert_eq!(sample(26), 100, "重叠带以外的行不能动");
    }

    #[test]
    fn canvas_budget_scales_with_width() {
        // 按字节预算：窄选区能拼得更长，宽选区短一些，但都至少 2000 行
        let narrow = Stitcher::new(text_like(200, 100, 0));
        let wide = Stitcher::new(text_like(2000, 100, 0));
        assert!(narrow.max_rows > wide.max_rows, "窄选区应该能拼更长");
        assert!(wide.max_rows >= 2000, "再宽也要留够 2000 行");
        assert!(
            wide.max_rows as i64 * 2000 * 4 <= MAX_CANVAS_BYTES + 2000 * 4,
            "宽选区的上限要落在字节预算内"
        );
    }

    #[test]
    fn cadence_adapts_to_cost_and_stays_in_range() {
        // 成本很低：一直贴着 30fps 的上限
        let mut interval = MIN_SCROLL_INTERVAL_US;
        for _ in 0..40 {
            interval = next_interval_us(interval, 500);
        }
        assert_eq!(interval, MIN_SCROLL_INTERVAL_US, "便宜的时候不该变慢");

        // 成本极高：退到最慢一档（平滑逼近，不会一步跳到位，也不会更慢）
        let mut interval = MIN_SCROLL_INTERVAL_US;
        for _ in 0..60 {
            interval = next_interval_us(interval, 10_000_000);
        }
        assert!(
            interval >= MAX_SCROLL_INTERVAL_US - 2 && interval <= MAX_SCROLL_INTERVAL_US,
            "贵的时候该退到 8fps 那一档，实际 {interval}"
        );

        // 中间档：成本和间隔大致成正比，且不会一下跳到底
        let slow = next_interval_us(MIN_SCROLL_INTERVAL_US, 60_000);
        assert!(slow > MIN_SCROLL_INTERVAL_US && slow < MAX_SCROLL_INTERVAL_US);
        assert_eq!(slow, (MIN_SCROLL_INTERVAL_US * 3 + 75_000) / 4);
    }

    /// 整片一样的画面：签名没有信息量，必须判成「没动」，不能当成滚动去拼
    #[test]
    fn blank_frames_are_unchanged() {
        let blank = Bitmap {
            width: 400,
            height: 300,
            pixels: vec![246; (400 * 300 * 4) as usize],
        };
        let a = Signature::from_bitmap(&blank);
        let b = Signature::from_bitmap(&blank);
        assert!(matches!(find_motion(&a, &b), Motion::Same), "空白页不该被判成滚动");
    }

    /// 周期性内容（同一行反复出现）：多个位移一样像，必须拒绝而不是猜一个
    #[test]
    fn repeating_rows_are_ambiguous_not_guessed() {
        let period = 40;
        let doc = |top: i32| {
            let mut bitmap = Bitmap {
                width: 400,
                height: 300,
                pixels: vec![255; (400 * 300 * 4) as usize],
            };
            for y in 0..300 {
                let phase = (top + y) % period;
                let shade = 60 + (phase * 4) as u8;
                for x in 0..400 {
                    // 只在固定的一段里落墨，形成周期 40 的重复行
                    if (30..170).contains(&(x + phase)) {
                        let offset = ((y * 400 + x) * 4) as usize;
                        bitmap.pixels[offset] = shade;
                        bitmap.pixels[offset + 1] = shade;
                        bitmap.pixels[offset + 2] = shade;
                    }
                }
            }
            bitmap
        };
        let a = Signature::from_bitmap(&doc(0));
        // 位移 13：和 13+40k 全都一样像
        let b = Signature::from_bitmap(&doc(13));
        match find_motion(&a, &b) {
            Motion::Ambiguous(_) => {}
            other => panic!(
                "周期性内容应该判成歧义，实际是 {}",
                match other {
                    Motion::Same => "same".to_string(),
                    Motion::Down(d, e) => format!("down({d},{e})"),
                    Motion::Up(d, e) => format!("up({d},{e})"),
                    Motion::Lost(e) => format!("lost({e})"),
                    Motion::Ambiguous(e) => format!("ambiguous({e})"),
                }
            ),
        }
    }

    #[test]
    fn stats_count_what_happened_to_each_frame() {
        let width = 400;
        let window = 600;
        let doc = text_like(width, 2400, 0);
        let crop = |top: i32| {
            let mut piece = doc.clone();
            let start = (top as usize) * width as usize * 4;
            let len = (window as usize) * width as usize * 4;
            piece.pixels = doc.pixels[start..start + len].to_vec();
            piece.height = window;
            piece
        };
        let mut stitcher = Stitcher::new(crop(0));
        assert!(matches!(stitcher.push(crop(300)), Pushed::Appended));
        assert!(matches!(stitcher.push(crop(600)), Pushed::Appended));
        assert!(matches!(stitcher.push(crop(600)), Pushed::Unchanged));
        assert_eq!(stitcher.stats.frames, 3);
        assert_eq!(stitcher.stats.appended, 2);
        assert_eq!(stitcher.stats.unchanged, 1);
        assert_eq!(stitcher.stats.lost, 0);
        assert_eq!(stitcher.stats.gap_rows, 0);
    }

    #[test]
    fn mixed_scroll_session_matches_the_document() {
        // 真实使用：往下滚 → 滚过头往回滚 → 再往下滚。
        // 拼接器要在"上滚插入 / 下滚追加 / 已覆盖不动"之间来回切，最后整幅必须和文档逐字节一致。
        let width = 400;
        let doc_height = 1200;
        let window = 400;
        let doc = text_like(width, doc_height, 0);
        let crop = |top: i32| {
            let mut piece = doc.clone();
            let start = (top as usize) * width as usize * 4;
            let len = (window as usize) * width as usize * 4;
            piece.pixels = doc.pixels[start..start + len].to_vec();
            piece.height = window;
            piece
        };
        let name = |pushed: &Pushed| match pushed {
            Pushed::Appended => "接在末尾",
            Pushed::Unchanged => "没变化",
            Pushed::Lost => "对不上",
        };

        // 从中间开始（模拟用户已经滚了一段才按快捷键）
        let mut stitcher = Stitcher::new(crop(400));
        assert_eq!(stitcher.height(), window);

        // 往回滚两次：内容要插到前面
        for (index, top) in [100, 0].iter().enumerate() {
            match stitcher.push(crop(*top)) {
                Pushed::Appended => {}
                other => panic!("第 {index} 次上滚应该插到开头，实际{}", name(&other)),
            }
        }
        assert_eq!(stitcher.height(), window + 400, "上滚补进 400 行");
        let expect = &doc.pixels[..(stitcher.height() as usize * width as usize * 4)];
        assert_eq!(stitcher.image().pixels, expect, "上滚之后内容要和文档一致");

        // 滚回已经覆盖的位置：不该重复插
        assert!(matches!(stitcher.push(crop(200)), Pushed::Unchanged), "已覆盖的区域不该变");

        // 再往下滚：追加
        for top in [700, 800] {
            match stitcher.push(crop(top)) {
                Pushed::Appended => {}
                other => panic!("下滚到 {top} 应该追加，实际{}", name(&other)),
            }
        }
        assert_eq!(stitcher.height(), doc_height, "最终应该正好拼满整篇");
        let expect = &doc.pixels[..(stitcher.height() as usize * width as usize * 4)];
        assert_eq!(stitcher.image().pixels, expect, "混合滚动后内容要和文档一致");
    }

    #[test]
    fn burst_of_blank_frames_does_not_shrink_the_canvas() {
        // 滚动停下来、画面暂时没变化时，程序会抓到重复帧；这些帧不能被当成"没对上"而丢内容
        let width = 300;
        let doc = text_like(width, 900, 0);
        let crop = |top: i32| {
            let mut piece = doc.clone();
            let start = (top as usize) * width as usize * 4;
            let len = 400usize * width as usize * 4;
            piece.pixels = doc.pixels[start..start + len].to_vec();
            piece.height = 400;
            piece
        };
        let mut stitcher = Stitcher::new(crop(0));
        stitcher.push(crop(300));
        let height_before = stitcher.height();

        // 同一帧连抓 5 次
        for round in 0..5 {
            let pushed = stitcher.push(crop(300));
            assert!(
                matches!(pushed, Pushed::Unchanged),
                "第 {round} 次重复帧应该判定为没变化，实际 {}",
                match pushed {
                    Pushed::Appended => "追加",
                    Pushed::Lost => "丢失",
                    Pushed::Unchanged => "没变化",
                }
            );
            assert_eq!(stitcher.height(), height_before, "重复帧不该改变高度");
        }
    }

    /// 现场那种「每行只差几个数字」的重复内容：左边 60px 用 10 个高对比色块把行号
    /// 写成二进制（约 200 灰阶差，像素核对能分辨相邻行），右边整片是同一条虚线。
    /// 降采样签名里这些行几乎一样，正是会判反方向的内容。
    fn numbered_doc(width: i32, height: i32) -> Bitmap {
        let mut pixels = vec![0u8; (width * height * 4) as usize];
        for y in 0..height {
            for x in 0..width {
                let i = ((y * width + x) * 4) as usize;
                let value: u8 = if x < 60 {
                    let bit = (x / 6) as u32;
                    if (y as u32 >> bit) & 1 == 1 {
                        240
                    } else {
                        20
                    }
                } else if (x / 9) % 2 == 0 {
                    240
                } else {
                    60
                };
                pixels[i] = value;
                pixels[i + 1] = value;
                pixels[i + 2] = value;
                pixels[i + 3] = 255;
            }
        }
        Bitmap {
            width,
            height,
            pixels,
        }
    }

    #[test]
    fn expectation_blocks_a_reversed_match() {
        // 自动滚动刚投了「往下滚」，匹配却说「往上滚了 46 行」：必须丢掉这一帧，
        // 绝不允许前插（真机上 0094 → 0083 就是这么错的）
        let doc = text_like(400, 900, 0);
        let mut stitcher = Stitcher::new(crop(&doc, 100, 200));
        stitcher.expect_scroll(1, 62);
        let backwards = crop(&doc, 54, 200);
        assert_eq!(
            format!("{:?}", stitcher.push(backwards)),
            "Lost",
            "方向相反必须判 Lost"
        );
        assert_eq!(stitcher.height(), 200, "丢帧不能改变长图高度");
    }

    #[test]
    fn expectation_direction_flipped_by_caller_is_rejected() {
        let doc = text_like(400, 900, 0);
        let mut stitcher = Stitcher::new(crop(&doc, 0, 200));
        stitcher.expect_scroll(1, 62);
        assert_eq!(
            format!("{:?}", stitcher.push(crop(&doc, 62, 200))),
            "Appended",
            "顺着预期应该接上"
        );
        let height_before = stitcher.height();

        // 故意把期望方向设反：即使匹配算出往下滚，也必须拒绝
        stitcher.expect_scroll(-1, 62);
        assert_eq!(
            format!("{:?}", stitcher.push(crop(&doc, 124, 200))),
            "Lost",
            "期望方向反了必须判 Lost"
        );
        assert_eq!(stitcher.height(), height_before, "高度不能变");
    }

    #[test]
    fn auto_scroll_steps_never_go_backwards() {
        // 现场复现：600 行「只差编号」的内容，视口 200，自动滚动每步 62 行往下。
        // 安全性质：高度只增不减，且最终长图就是 doc[0..] 的连续前缀。
        let doc = numbered_doc(400, 600);
        let width = doc.width as usize;
        let mut stitcher = Stitcher::new(crop(&doc, 0, 200));
        let mut height = stitcher.height();
        let mut steps = 0;
        for step in 1..=6 {
            let top = step * 62;
            if top + 200 > doc.height {
                break;
            }
            stitcher.expect_scroll(1, 62);
            let outcome = stitcher.push(crop(&doc, top, 200));
            let now = stitcher.height();
            assert!(
                now >= height,
                "第 {step} 步（top={top}）之后长图从 {height} 缩到了 {now}：出现前插/回退"
            );
            // 比逐字节相等的断言更好读：只报第一处不一致的行号
            let stitched = stitcher.image();
            let row_bytes = width * 4;
            let mut bad_row = None;
            for y in 0..now as usize {
                let from = y * row_bytes;
                let to = from + row_bytes;
                if stitched.pixels[from..to] != doc.pixels[from..to] {
                    bad_row = Some(y);
                    break;
                }
            }
            assert!(
                bad_row.is_none(),
                "第 {step} 步（top={top}, 结果={outcome:?}, 高度 {height}->{now}）第 {:?} 行和原文不一致",
                bad_row
            );
            if matches!(outcome, Pushed::Appended) {
                steps += 1;
            }
            height = now;
        }
        assert!(steps >= 4, "至少要有 4 步真的接上，实际 {steps}");

        // 连续前缀：长图前 height 行必须和 doc 逐字节相同（多一行、少一行都不行）
        let stitched = stitcher.image();
        let len = stitched.height as usize * width * 4;
        assert_eq!(
            stitched.pixels[..len],
            doc.pixels[..len],
            "长图必须是 doc[0..{}] 的连续前缀（不能重复/错位）",
            stitched.height
        );
    }

    #[test]
    fn bouncing_at_the_bottom_never_appends_old_rows() {
        // 真机现象：滚到底之后 Notepad 橡皮筋回弹 / 自动滚动还在投，帧里是**旧内容**，
        // 被当成 Down 追加 → 长图底部出现倒着重复的编号（0489 → 0480 → 0471 …）。
        let doc = numbered_doc(400, 600);
        let viewport = 126;
        let mut stitcher = Stitcher::new(crop(&doc, 0, viewport));
        let mut top = 0;
        let mut height = stitcher.height();
        while top + viewport < doc.height {
            top = (top + 62).min(doc.height - viewport);
            stitcher.expect_scroll(1, 62);
            stitcher.push(crop(&doc, top, viewport));
            let now = stitcher.height();
            assert!(
                now >= height,
                "滚到 {top} 时长图从 {height} 缩到 {now}：出现前插/回退"
            );
            height = now;
        }
        let settled = stitcher.height();

        // 到底后继续投 5 次滚轮（模拟回弹：内容不动甚至往回走）
        for bounce in [474, 464, 470, 460, 474] {
            stitcher.expect_scroll(1, 62);
            let outcome = stitcher.push(crop(&doc, bounce, viewport));
            eprintln!(
                "bounce top={bounce} outcome={outcome:?} h={} best={:?}",
                stitcher.height(),
                stitcher.last_best
            );
            assert!(
                matches!(outcome, Pushed::Unchanged | Pushed::Lost),
                "到底回弹的帧不该追加（top={bounce}），实际 {outcome:?}"
            );
            assert_eq!(
                stitcher.height(),
                settled,
                "到底之后高度不该再涨（top={bounce}）"
            );
        }

        // 编号必须严格递增、连续：第 r 行就是文档第 r 行
        let stitched = stitcher.image();
        let width = stitched.width as usize;
        // 行号 = 左边 10 个色块的二进制（bit b 在 x = b*6 + 3，亮=1）
        let decode = |row: usize| -> i32 {
            let mut number = 0i32;
            for bit in 0..10 {
                let light = stitched.pixels[row * width * 4 + (bit * 6 + 3) * 4] > 128;
                if light {
                    number |= 1 << bit;
                }
            }
            number
        };
        for row in 0..stitched.height as usize {
            let number = decode(row);
            assert_eq!(
                number, row as i32,
                "第 {row} 行编号是 {number}，说明出现了倒序/重复"
            );
        }
        assert_eq!(
            stitcher.image().height,
            doc.height,
            "滚到底应该正好拼满整篇"
        );
    }
}

/// 离屏端到端：真窗口 + 真 GDI 文字渲染 + `WM_PRINTCLIENT` 抓帧，喂给真实的 `Stitcher`。
///
/// 为什么要它：合成色块能过，真字体渲染（抗锯齿、基线、行高）未必能过；
/// 而真机手动测试又太慢。这个用例把「文字渲染 → 抓帧 → 拼接」整条链路跑一遍。
/// 默认 `#[ignore]`（CI 没有稳定桌面，字体也可能不同），本地用
/// `cargo test -p netspeed-app -- --ignored` 跑。
#[cfg(test)]
mod offscreen_e2e {
    use super::*;
    use std::sync::atomic::{AtomicI32, Ordering as AtomicOrdering};
    use windows_sys::Win32::Graphics::Gdi::{
        CreateFontW, CreateSolidBrush, DeleteObject, FillRect, InvalidateRect, SelectObject,
        SetBkMode, SetTextColor, TextOutW, UpdateWindow, CLEARTYPE_QUALITY, DEFAULT_CHARSET, HGDIOBJ,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, GetClientRect, RegisterClassW, SendMessageW,
        UnregisterClassW, WM_ERASEBKGND, WM_PRINTCLIENT, PRF_CLIENT, WS_POPUP,
    };

    const LINE_H: i32 = 18;
    const LINES: i32 = 600;
    const DOC_H: i32 = LINES * LINE_H;
    const CLIENT_W: i32 = 400;
    const CLIENT_H: i32 = 500;
    /// 每个滚轮步长滚多少像素（和自动滚动的期望一致）
    const STEP: i32 = 62;

    static SCROLL: AtomicI32 = AtomicI32::new(0);

    /// 把文档按 `scroll` 偏移画进 `dc`（客户区 `width × height`）
    unsafe fn draw_doc(dc: HDC, scroll: i32, width: i32, height: i32) {
        let brush = CreateSolidBrush(0x00FF_FFFF);
        let rect = RECT {
            left: 0,
            top: 0,
            right: width,
            bottom: height,
        };
        FillRect(dc, &rect, brush);
        DeleteObject(brush as *mut _);

        let faces = wide("Microsoft YaHei");
        let font = CreateFontW(
            -14, 0, 0, 0, 400, 0, 0, 0, DEFAULT_CHARSET as u32, 0, 0,
            CLEARTYPE_QUALITY as u32, 0, faces.as_ptr(),
        );
        let old = SelectObject(dc, font as HGDIOBJ);
        SetBkMode(dc, 1);
        SetTextColor(dc, 0x0010_1010);

        let first = (scroll / LINE_H).max(0);
        let mut index = first;
        while index < LINES {
            let y = index * LINE_H - scroll;
            if y >= height {
                break;
            }
            let text = format!("LINE {:04} {} {}", index + 1, "-".repeat(30), index + 1);
            let units: Vec<u16> = text.encode_utf16().collect();
            TextOutW(dc, 6, y + 2, units.as_ptr(), units.len() as i32);
            index += 1;
        }

        SelectObject(dc, old);
        DeleteObject(font as *mut _);
    }

    unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        match msg {
            WM_PAINT => {
                let mut ps: PAINTSTRUCT = std::mem::zeroed();
                let dc = BeginPaint(hwnd, &mut ps);
                draw_doc(dc, SCROLL.load(AtomicOrdering::SeqCst), CLIENT_W, CLIENT_H);
                EndPaint(hwnd, &ps);
                0
            }
            WM_ERASEBKGND => 1,
            WM_PRINTCLIENT => {
                draw_doc(
                    wparam as HDC,
                    SCROLL.load(AtomicOrdering::SeqCst),
                    CLIENT_W,
                    CLIENT_H,
                );
                0
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    /// 建一张 32 位 top-down DIB（BGRA），返回 (DC, 位图, 像素指针)
    unsafe fn make_dib(width: i32, height: i32) -> Option<(HDC, HBITMAP, *mut u8)> {
        let screen = GetDC(std::ptr::null_mut());
        if screen.is_null() {
            return None;
        }
        let dc = CreateCompatibleDC(screen);
        let mut info: BITMAPINFO = std::mem::zeroed();
        info.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
        info.bmiHeader.biWidth = width;
        info.bmiHeader.biHeight = -height; // 负数 = top-down
        info.bmiHeader.biPlanes = 1;
        info.bmiHeader.biBitCount = 32;
        info.bmiHeader.biCompression = 0; // BI_RGB
        let mut bits: *mut c_void = std::ptr::null_mut();
        let bitmap = CreateDIBSection(dc, &info, 0, &mut bits, std::ptr::null_mut(), 0);
        ReleaseDC(std::ptr::null_mut(), screen);
        if dc.is_null() || bitmap.is_null() || bits.is_null() {
            if !dc.is_null() {
                DeleteDC(dc);
            }
            if !bitmap.is_null() {
                DeleteObject(bitmap as *mut _);
            }
            return None;
        }
        SelectObject(dc, bitmap as HGDIOBJ);
        Some((dc, bitmap, bits as *mut u8))
    }

    /// 用 `WM_PRINTCLIENT` 把窗口客户区渲染到 DIB，再转成 `Bitmap`
    unsafe fn grab(hwnd: HWND) -> Option<Bitmap> {
        let (dc, bitmap, bits) = make_dib(CLIENT_W, CLIENT_H)?;
        SendMessageW(hwnd, WM_PRINTCLIENT, dc as WPARAM, PRF_CLIENT as LPARAM);
        let len = (CLIENT_W * CLIENT_H * 4) as usize;
        let pixels = std::slice::from_raw_parts(bits, len).to_vec();
        DeleteDC(dc);
        DeleteObject(bitmap as *mut _);
        Some(Bitmap {
            width: CLIENT_W,
            height: CLIENT_H,
            pixels,
        })
    }

    /// 把整篇文档渲染进一张大 DIB，作为逐行比对的参照
    unsafe fn reference() -> Bitmap {
        let (dc, bitmap, bits) = make_dib(CLIENT_W, DOC_H).expect("参照 DIB 建不出来");
        draw_doc(dc, 0, CLIENT_W, DOC_H);
        let len = (CLIENT_W * DOC_H * 4) as usize;
        let pixels = std::slice::from_raw_parts(bits, len).to_vec();
        DeleteDC(dc);
        DeleteObject(bitmap as *mut _);
        Bitmap {
            width: CLIENT_W,
            height: DOC_H,
            pixels,
        }
    }

    unsafe fn open_window() -> (HWND, Vec<u16>) {
        let class = wide("NetSpeedTaskbarRs.ScrollE2E");
        let instance = GetModuleHandleW(std::ptr::null());
        let wc = WNDCLASSW {
            style: 0,
            lpfnWndProc: Some(proc),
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
        let hwnd = CreateWindowExW(
            0,
            class.as_ptr(),
            class.as_ptr(),
            // WS_POPUP：没有边框，客户区就是我们请求的尺寸（带边框还得 AdjustWindowRect）
            WS_POPUP,
            0,
            0,
            CLIENT_W,
            CLIENT_H,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            instance,
            std::ptr::null(),
        );
        (hwnd, class)
    }

    #[test]
    #[ignore]
    fn offscreen_window_survives_scrolling_to_the_end() {
        unsafe {
            let (hwnd, class) = open_window();
            assert!(!hwnd.is_null(), "窗口建不出来");
            let mut client: RECT = std::mem::zeroed();
            GetClientRect(hwnd, &mut client);
            assert_eq!(client.right - client.left, CLIENT_W, "客户区宽度不对");
            assert_eq!(client.bottom - client.top, CLIENT_H, "客户区高度不对");

            let mut stitcher = Stitcher::new(grab(hwnd).expect("第一帧抓不出来"));
            let mut height = stitcher.height();
            let mut scroll = 0;
            let mut frames = 1;
            while scroll + CLIENT_H < DOC_H {
                scroll = (scroll + STEP).min(DOC_H - CLIENT_H);
                SCROLL.store(scroll, AtomicOrdering::SeqCst);
                InvalidateRect(hwnd, std::ptr::null(), 0);
                UpdateWindow(hwnd);
                stitcher.expect_scroll(1, STEP);
                let _outcome = stitcher.push(grab(hwnd).expect("抓帧失败"));
                let now = stitcher.height();
                assert!(
                    now >= height,
                    "scroll={scroll} 时长图从 {height} 缩到 {now}（出现前插/回退）"
                );
                assert!(
                    now <= DOC_H,
                    "scroll={scroll} 时长图 {now} 超过了文档高度 {DOC_H}"
                );
                height = now;
                frames += 1;
            }
            eprintln!("滚动结束：{frames} 帧，长图 {height} 行");

            // 到底后模拟橡皮筋回弹：内容往上走 10px，连做 5 次
            let settled = stitcher.height();
            for bounce in 1..=5 {
                scroll -= 10;
                SCROLL.store(scroll, AtomicOrdering::SeqCst);
                InvalidateRect(hwnd, std::ptr::null(), 0);
                UpdateWindow(hwnd);
                stitcher.expect_scroll(1, STEP);
                let outcome = stitcher.push(grab(hwnd).expect("回弹抓帧失败"));
                assert!(
                    matches!(outcome, Pushed::Unchanged | Pushed::Lost),
                    "第 {bounce} 次回弹不该追加，实际 {outcome:?}"
                );
                assert_eq!(
                    stitcher.height(),
                    settled,
                    "第 {bounce} 次回弹之后高度变了"
                );
            }

            // 逐行像素比对：长图第 r 行必须等于整篇参照的第 r 行
            let doc = reference();
            let image = stitcher.image();
            assert_eq!(
                image.height, DOC_H,
                "滚到底应该正好拼满整篇（实际 {} 行）",
                image.height
            );
            let row_bytes = CLIENT_W as usize * 4;
            for r in 0..image.height as usize {
                let from = r * row_bytes;
                let to = from + row_bytes;
                assert_eq!(
                    &image.pixels[from..to],
                    &doc.pixels[from..to],
                    "长图第 {r} 行和整篇参照不一致（这里就是错位/重复的位置）"
                );
            }

            DestroyWindow(hwnd);
            UnregisterClassW(class.as_ptr(), GetModuleHandleW(std::ptr::null()));
        }
    }
}
