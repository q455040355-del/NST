//! 导出诊断信息（本地脱敏，不联网）。
//!
//! 借鉴 Tools3000 的「Feedback / 诊断包」：用户点一下菜单就能生成一份可以贴到 issue 里的
//! 文本，**在落盘前就把隐私抹掉**——用户名、邮箱、IP、API Key、带 token 的配置行。
//! 只写一个 .txt，不打包、不上传，路径由用户自己选。

use std::path::PathBuf;

use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::Graphics::Gdi::{GetDC, GetDeviceCaps};
use windows_sys::Win32::UI::Controls::Dialogs::{
    CommDlgExtendedError, GetSaveFileNameW, OFN_OVERWRITEPROMPT, OFN_PATHMUSTEXIST, OPENFILENAMEW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};

use crate::theme::wide;

/// 菜单入口：生成报告 → 让用户选保存位置 → 写文件
pub fn export(parent: HWND, panel: Option<&crate::panel::Panel>) {
    let report = build_report(panel);
    let Some(path) = ask_path(parent) else {
        return;
    };
    match std::fs::write(&path, report.as_bytes()) {
        Ok(()) => crate::dialog::info(
            parent,
            "诊断信息",
            &format!("已导出到：\n{}\n\n里面已经去掉了用户名、邮箱、IP 和 API Key，可以直接贴到 issue 里。", path.display()),
        ),
        Err(error) => crate::dialog::info(
            parent,
            "诊断信息",
            &format!("写入失败：{error}\n\n换个目录再试一次。"),
        ),
    }
}

fn ask_path(parent: HWND) -> Option<PathBuf> {
    let mut name = vec![0u16; 512];
    let mut filter: Vec<u16> = "文本文件\0*.txt\0所有文件\0*.*\0\0".encode_utf16().collect();
    let mut title = wide("导出诊断信息");
    let mut ext = wide("txt");
    let default = format!("netspeed-diag-{}.txt", timestamp());
    let default: Vec<u16> = default.encode_utf16().collect();
    name[..default.len()].copy_from_slice(&default);

    let mut dialog: OPENFILENAMEW = unsafe { std::mem::zeroed() };
    dialog.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
    dialog.hwndOwner = parent;
    dialog.lpstrFilter = filter.as_mut_ptr();
    dialog.lpstrFile = name.as_mut_ptr();
    dialog.nMaxFile = name.len() as u32;
    dialog.lpstrTitle = title.as_mut_ptr();
    dialog.lpstrDefExt = ext.as_mut_ptr();
    dialog.Flags = OFN_OVERWRITEPROMPT | OFN_PATHMUSTEXIST;

    if unsafe { GetSaveFileNameW(&mut dialog) } == 0 {
        let _ = unsafe { CommDlgExtendedError() };
        return None;
    }
    let length = name.iter().position(|unit| *unit == 0).unwrap_or(name.len());
    Some(PathBuf::from(String::from_utf16_lossy(&name[..length])))
}

fn timestamp() -> String {
    unsafe {
        let mut time: windows_sys::Win32::Foundation::SYSTEMTIME = std::mem::zeroed();
        windows_sys::Win32::System::SystemInformation::GetLocalTime(&mut time);
        format!(
            "{:04}{:02}{:02}-{:02}{:02}{:02}",
            time.wYear, time.wMonth, time.wDay, time.wHour, time.wMinute, time.wSecond
        )
    }
}

fn build_report(panel: Option<&crate::panel::Panel>) -> String {
    let mut out = String::new();
    out.push_str("NetSpeedTaskbar 诊断信息（本地生成，已脱敏）\n");
    out.push_str(&"=".repeat(48));
    out.push('\n');
    out.push_str(&format!("版本      : {}\n", env!("CARGO_PKG_VERSION")));
    out.push_str(&format!("导出时间  : {}\n", readable_now()));
    let (screen_w, screen_h) = unsafe {
        (
            GetSystemMetrics(SM_CXSCREEN),
            GetSystemMetrics(SM_CYSCREEN),
        )
    };
    out.push_str(&format!("屏幕      : {screen_w}×{screen_h}\n"));
    out.push_str(&format!(
        "缩放      : {}%\n",
        unsafe { dpi_percent() }
    ));
    out.push_str(&format!(
        "便携模式  : {}\n",
        if netspeed_core::paths::portable_root().is_some() {
            "是"
        } else {
            "否"
        }
    ));
    out.push_str(&format!(
        "数据目录  : {}\n",
        netspeed_core::paths::data_dir().display()
    ));
    out.push_str(&format!(
        "设置文件  : {}\n",
        netspeed_core::settings::Settings::path().display()
    ));

    out.push_str("\n--- 运行状态 ---\n");
    if let Some(panel) = panel {
        let s = &panel.settings;
        out.push_str(&format!(
            "截图/取字/录制 : {}/{}/{}\n",
            s.shot_enabled, s.ocr_enabled, s.gif_enabled
        ));
        out.push_str(&format!(
            "翻译            : {}（{}）\n",
            s.translate_enabled, s.translate_provider
        ));
        out.push_str(&format!(
            "活动统计/进程明细: {}/{}\n",
            s.stats_enabled, s.netproc_enabled
        ));
        out.push_str(&format!(
            "活动统计采集运行: {}\n",
            crate::netproc_running()
        ));
        out.push_str(&format!(
            "附加功能        : 自动滚动={} 剪贴板={} 演示放大={}（{}%） 看图器={} 自动运镜={}\n",
            s.scroll_auto,
            s.clipboard_enabled,
            s.presenter_zoom,
            s.presenter_zoom_level,
            s.viewer_enabled,
            s.record_auto_zoom
        ));
    }

    out.push_str("\n--- 设置（已抹掉 Key/Token） ---\n");
    match std::fs::read_to_string(netspeed_core::settings::Settings::path()) {
        Ok(ini) => {
            // 只留认识的普通设置行，密钥行整行抹掉
            for line in ini.lines() {
                let trimmed = line.trim();
                if trimmed.is_empty() || trimmed.starts_with('#') {
                    continue;
                }
                out.push_str(&redact(trimmed));
                out.push('\n');
            }
        }
        Err(error) => out.push_str(&format!("（读不到设置文件：{error}）\n")),
    }

    out.push_str("\n--- 日志（最后 120 行，已脱敏） ---\n");
    let log_path = std::env::temp_dir().join("netspeed-rs.log");
    match std::fs::read_to_string(&log_path) {
        Ok(log) => {
            let lines: Vec<&str> = log.lines().collect();
            let start = lines.len().saturating_sub(120);
            for line in &lines[start..] {
                out.push_str(&redact(line));
                out.push('\n');
            }
        }
        Err(error) => out.push_str(&format!("（读不到日志：{error}）\n")),
    }

    out.push_str("\n--- 提示 ---\n这个文件只在你选的目录里，程序没有上传任何东西。\n");
    redact(&out)
}

unsafe fn dpi_percent() -> u32 {
    let screen = GetDC(std::ptr::null_mut());
    if screen.is_null() {
        return 100;
    }
    let dpi = GetDeviceCaps(screen, 88); // LOGPIXELSX
    windows_sys::Win32::Graphics::Gdi::ReleaseDC(std::ptr::null_mut(), screen);
    if dpi <= 0 {
        100
    } else {
        (dpi as u32 * 100 + 48) / 96
    }
}

fn readable_now() -> String {
    unsafe {
        let mut time: windows_sys::Win32::Foundation::SYSTEMTIME = std::mem::zeroed();
        windows_sys::Win32::System::SystemInformation::GetLocalTime(&mut time);
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
            time.wYear, time.wMonth, time.wDay, time.wHour, time.wMinute, time.wSecond
        )
    }
}

/// 脱敏：用户名路径 / 邮箱 / IPv4 / 常见 Key 形态 / 带 key|token|secret|password 的行。
///
/// 纯函数、没有正则依赖：宁可多抹一点，也不能把用户的东西带出去。
pub fn redact(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 16);
    for line in text.split_inclusive('\n') {
        let body = line.trim_end_matches(['\r', '\n']);
        let ending = &line[body.len()..];
        // 1) 明显的密钥行：整行只留键名
        if let Some((key, _)) = body.split_once('=') {
            let lower = key.trim().to_ascii_lowercase();
            let sensitive = ["key", "token", "secret", "password", "passwd", "apikey"]
                .iter()
                .any(|needle| lower.contains(needle));
            // 排除「Hotkey=」这种键名里带 key 的正常设置
            let is_hotkey = lower.contains("hotkey") || lower.ends_with("target");
            if sensitive && !is_hotkey && !lower.contains("enabled") {
                out.push_str(key);
                out.push_str("=<已抹掉>");
                out.push_str(ending);
                continue;
            }
        }
        // 2) 路径里的用户名
        out.push_str(&scrub_user_paths(body));
        out.push_str(ending);
    }
    let mut text = out;
    text = scrub_ipv4(&text);
    text = scrub_emails(&text);
    text = scrub_tokens(&text);
    text
}

/// `C:\Users\alice\...` → `C:\Users\<user>\...`
fn scrub_user_paths(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut index = 0usize;
    while index < bytes.len() {
        let rest = &text[index..];
        let lower = rest.to_ascii_lowercase();
        if lower.starts_with(":\\users\\") || lower.starts_with(":/users/") {
            // rest 从冒号开始：`:\\Users\\` 里的分隔符在第 1 个字节
            let separator = rest.as_bytes().get(1).copied().unwrap_or(b'\\') as char;
            out.push_str(&rest[..8]); // ":\Users\"
            let after = &rest[8..];
            match after.find(separator) {
                Some(end) => {
                    out.push_str("<user>");
                    index += 8 + end;
                    continue;
                }
                None => {
                    // 路径到末尾就结束了
                    out.push_str("<user>");
                    break;
                }
            }
        }
        // 一次拷一个 UTF-8 字符
        let ch = rest.chars().next().unwrap_or('\0');
        out.push(ch);
        index += ch.len_utf8();
    }
    out
}

fn scrub_ipv4(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let chars: Vec<char> = text.chars().collect();
    let mut index = 0usize;
    while index < chars.len() {
        // 从数字开始试一个 a.b.c.d
        if chars[index].is_ascii_digit() {
            let start = index;
            let mut parts = 0;
            let mut cursor = index;
            let mut ok = true;
            while parts < 4 {
                let digits_start = cursor;
                while cursor < chars.len() && chars[cursor].is_ascii_digit() && cursor - digits_start < 3 {
                    cursor += 1;
                }
                if cursor == digits_start {
                    ok = false;
                    break;
                }
                parts += 1;
                if parts < 4 {
                    if cursor < chars.len() && chars[cursor] == '.' {
                        cursor += 1;
                    } else {
                        ok = false;
                        break;
                    }
                }
            }
            // 前后都必须是「边界」：前面不能是数字或点，后面也不能是数字或点，
            // 否则 1.2.3.4.5 会被从第 2 段开始切成一个假 IP
            let head_ok = index == 0
                || (!chars[index - 1].is_ascii_digit() && chars[index - 1] != '.');
            // 后面不能紧跟数字/点（避免把版本号 1.2.3.4.5 切成两段乱抹）
            let tail_ok = cursor >= chars.len() || (!chars[cursor].is_ascii_digit() && chars[cursor] != '.');
            if ok && parts == 4 && head_ok && tail_ok {
                out.push_str("<ip>");
                index = cursor;
                let _ = start;
                continue;
            }
        }
        out.push(chars[index]);
        index += 1;
    }
    out
}

fn scrub_emails(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for token in text.split_inclusive(|c: char| c.is_whitespace() || c == ',' || c == ';') {
        let body = token.trim_end_matches(|c: char| c.is_whitespace() || c == ',' || c == ';');
        let ending = &token[body.len()..];
        let looks_like_email = body
            .split_once('@')
            .map(|(left, right)| !left.is_empty() && right.contains('.') && !right.ends_with('.'))
            .unwrap_or(false);
        if looks_like_email {
            out.push_str("<email>");
        } else {
            out.push_str(body);
        }
        out.push_str(ending);
    }
    out
}

fn scrub_tokens(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for token in text.split_inclusive(|c: char| c.is_whitespace() || c == '=' || c == '"') {
        let body = token.trim_end_matches(|c: char| c.is_whitespace() || c == '=' || c == '"');
        let ending = &token[body.len()..];
        let lower = body.to_ascii_lowercase();
        let looks_like_key = (lower.starts_with("sk-") && body.len() >= 12)
            || (lower.starts_with("ghp_") && body.len() >= 12)
            || (body.len() >= 32
                && body.chars().all(|c| c.is_ascii_alphanumeric())
                && body.chars().any(|c| c.is_ascii_digit())
                && body.chars().any(|c| c.is_ascii_alphabetic()));
        if looks_like_key {
            out.push_str("<key>");
        } else {
            out.push_str(body);
        }
        out.push_str(ending);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_names_in_paths_are_scrubbed() {
        assert_eq!(
            redact(r"配置在 C:\Users\alice\AppData\Roaming\netspeed.ini"),
            r"配置在 C:\Users\<user>\AppData\Roaming\netspeed.ini"
        );
    }

    #[test]
    fn emails_ips_and_tokens_are_scrubbed() {
        let text = "server=192.168.1.20 mail alice@example.com key sk-abcdefghijklmnopqrstuvwxyz";
        let cleaned = redact(text);
        assert!(cleaned.contains("<ip>"), "{cleaned}");
        assert!(cleaned.contains("<email>"), "{cleaned}");
        assert!(cleaned.contains("<key>"), "{cleaned}");
        assert!(!cleaned.contains("alice@example.com"));
        assert!(!cleaned.contains("192.168.1.20"));
    }

    #[test]
    fn secret_lines_are_blanked_but_hotkeys_survive() {
        let text = "TranslateKey=sk-123456\nShotHotkey=Ctrl+Shift+A\nRefreshMs=500\n";
        let cleaned = redact(text);
        assert!(cleaned.contains("TranslateKey=<已抹掉>"), "{cleaned}");
        assert!(cleaned.contains("ShotHotkey=Ctrl+Shift+A"), "快捷键不是秘密：{cleaned}");
        assert!(cleaned.contains("RefreshMs=500"), "{cleaned}");
    }

    #[test]
    fn version_numbers_are_not_mistaken_for_ips() {
        let cleaned = redact("版本 1.2.3.4.5 和 0.1.138");
        assert!(!cleaned.contains("<ip>"), "{cleaned}");
        assert!(cleaned.contains("1.2.3.4.5"), "{cleaned}");
    }

    #[test]
    fn empty_and_plain_text_survive() {
        assert_eq!(redact(""), "");
        assert_eq!(redact("网速 12.3 MB/s"), "网速 12.3 MB/s");
    }
}
