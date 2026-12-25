//! 从 GitHub 检查更新并自更新（方案 A：整包替换 exe，不做增量补丁）。

use std::ffi::c_void;
use std::ptr::null_mut;

use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::Networking::WinHttp::{
    WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest, WinHttpReadData,
    WinHttpReceiveResponse, WinHttpSendRequest, WinHttpSetOption, WINHTTP_ACCESS_TYPE_DEFAULT_PROXY,
    WINHTTP_FLAG_SECURE, WINHTTP_OPTION_REDIRECT_POLICY, WINHTTP_OPTION_REDIRECT_POLICY_ALWAYS,
};

use crate::theme::wide;

const API: &str = "https://api.github.com/repos/q455040355-del/NST/releases/latest";
const DOWNLOAD: &str = "https://github.com/q455040355-del/NST/releases/download";

/// 后台检查更新；有新版本就问一句，确认后下载替换并重启
pub fn check(owner: HWND) {
    let owner = owner as usize;
    std::thread::spawn(move || {
        let owner = owner as HWND;
        let Some(body) = http_get(API) else {
            crate::dialog::info(owner, "检查更新", "检查更新失败：连不上 GitHub（可能没网或被墙）。");
            return;
        };
        let json = String::from_utf8_lossy(&body).to_string();
        let Some(tag) = json_field(&json, "tag_name") else {
            return;
        };
        let current = env!("CARGO_PKG_VERSION");
        let latest = tag.trim_start_matches('v').to_string();
        if !is_newer(&latest, current) {
            crate::dialog::info(
                owner,
                "检查更新",
                &format!("已是最新版本 v{current}。"),
            );
            return;
        }

        let text = format!(
            "发现新版本 v{latest}（当前 v{current}）。\n\n现在下载并替换吗？程序会自动重启。"
        );
        if !crate::dialog::confirm(owner, "检查更新", &text) {
            return;
        }

        // Release 里除了 zip 还单独挂了一个 netspeed.exe，直接下它，不用解压
        // 下 exe 之前先把发布方的 SHA256SUMS.txt 拉下来：没有校验和就不更新，
        // 宁可让用户去 Releases 手动下，也不装一个来路不明的可执行文件
        let sums_url = format!("{DOWNLOAD}/v{latest}/SHA256SUMS.txt");
        let Some(sums) = http_get(&sums_url) else {
            crate::dialog::info(
                owner,
                "检查更新",
                "这个版本没有发布校验文件（SHA256SUMS.txt），已放弃自动更新。\n请到 Releases 页面手动下载。",
            );
            return;
        };
        let Some(expected) = parse_checksum(&String::from_utf8_lossy(&sums), "netspeed.exe") else {
            crate::dialog::info(
                owner,
                "检查更新",
                "校验文件里没有 netspeed.exe 的 SHA-256，已放弃自动更新。\n请到 Releases 页面手动下载。",
            );
            return;
        };

        let url = format!("{DOWNLOAD}/v{latest}/netspeed.exe");
        let Some(bytes) = http_get(&url) else {
            crate::dialog::info(
                owner,
                "检查更新",
                "下载失败，请稍后再试（或去 Releases 页面手动下载）。",
            );
            return;
        };
        if bytes.len() < 1_000_000 {
            // 多半是错误页/重定向，别把 exe 覆盖成垃圾
            crate::dialog::info(owner, "检查更新", "下载到的文件不对，已放弃更新。");
            return;
        }

        let Some(actual) = sha256_hex(&bytes) else {
            crate::dialog::info(
                owner,
                "检查更新",
                "算不出下载文件的 SHA-256（系统加密服务不可用），已放弃更新。",
            );
            return;
        };
        if actual != expected {
            crate::dialog::info(
                owner,
                "检查更新",
                &format!(
                    "下载到的文件和发布方的校验和对不上，已放弃更新。\n\n期望 {expected}\n实际 {actual}\n\n请到 Releases 页面手动下载。"
                ),
            );
            return;
        }

        // 看图器是随包发布的第二个 exe：更新时一起带上，否则主程序新了、看图器还是旧的
        // （或者干脆没有）。取不到就跳过——它是可选组件，不该因此挡住主程序更新。
        let viewer = fetch_viewer(&String::from_utf8_lossy(&sums), &latest);

        if let Err(error) = replace_and_restart(&bytes, viewer.as_deref()) {
            crate::dialog::info(owner, "检查更新", &format!("更新失败：{error}"));
        }
    });
}

/// GitHub API / 下载地址 → 文本
fn http_get(url: &str) -> Option<Vec<u8>> {
    let rest = url.strip_prefix("https://")?;
    let (host, path) = match rest.find('/') {
        Some(index) => (&rest[..index], &rest[index..]),
        None => (rest, "/"),
    };
    unsafe {
        let agent = wide("NetSpeedTaskbar");
        let host_w = wide(host);
        let path_w = wide(path);
        let get = wide("GET");
        let session = WinHttpOpen(
            agent.as_ptr(),
            WINHTTP_ACCESS_TYPE_DEFAULT_PROXY,
            null_mut(),
            null_mut(),
            0,
        );
        if session.is_null() {
            return None;
        }
        let connect = WinHttpConnect(session, host_w.as_ptr(), 443, 0);
        if connect.is_null() {
            WinHttpCloseHandle(session);
            return None;
        }
        let request = WinHttpOpenRequest(
            connect,
            get.as_ptr(),
            path_w.as_ptr(),
            null_mut(),
            null_mut(),
            null_mut(),
            WINHTTP_FLAG_SECURE,
        );
        if request.is_null() {
            WinHttpCloseHandle(connect);
            WinHttpCloseHandle(session);
            return None;
        }
        // GitHub 的 release 资产是 302 到 objects.githubusercontent.com 的：
        // WinHTTP 默认不跟重定向，不显式打开的话下到的永远是一个空壳
        let redirect: u32 = WINHTTP_OPTION_REDIRECT_POLICY_ALWAYS;
        WinHttpSetOption(
            request,
            WINHTTP_OPTION_REDIRECT_POLICY,
            &redirect as *const u32 as *const c_void,
            std::mem::size_of::<u32>() as u32,
        );

        let headers = wide("User-Agent: NetSpeedTaskbar\r\nAccept: application/octet-stream, application/vnd.github+json\r\n");
        let mut ok = WinHttpSendRequest(
            request,
            headers.as_ptr(),
            u32::MAX,
            null_mut(),
            0,
            0,
            0,
        );
        if ok != 0 {
            ok = WinHttpReceiveResponse(request, null_mut());
        }
        let mut body: Vec<u8> = Vec::new();
        if ok != 0 {
            loop {
                let mut chunk = vec![0u8; 64 * 1024];
                let mut read: u32 = 0;
                if WinHttpReadData(
                    request,
                    chunk.as_mut_ptr() as *mut c_void,
                    chunk.len() as u32,
                    &mut read,
                ) == 0
                    || read == 0
                {
                    break;
                }
                body.extend_from_slice(&chunk[..read as usize]);
            }
        }
        WinHttpCloseHandle(request);
        WinHttpCloseHandle(connect);
        WinHttpCloseHandle(session);
        if ok == 0 {
            None
        } else {
            Some(body)
        }
    }
}

/// 极简 JSON 取值：只认 `"key":"value"` 这种字符串字段，够用
fn json_field(json: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let start = json.find(&needle)? + needle.len();
    let rest = &json[start..];
    let colon = rest.find(':')? + 1;
    let rest = rest[colon..].trim_start();
    let rest = rest.strip_prefix('"')?;
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

/// 下载并校验看图器（可选组件）。任何一步不满足就返回 None，不影响主程序更新。
fn fetch_viewer(sums: &str, latest: &str) -> Option<Vec<u8>> {
    let expected = parse_checksum(sums, "netspeed-view.exe")?;
    let url = format!("{DOWNLOAD}/v{latest}/netspeed-view.exe");
    let bytes = http_get(&url)?;
    // 看图器 460 KB 左右：太小说明拿到的是错误页
    if bytes.len() < 100_000 {
        return None;
    }
    let actual = sha256_hex(&bytes)?;
    if actual != expected {
        debug_update(&format!(
            "viewer: 校验失败（期望 {expected}，实际 {actual}），这次只更新主程序"
        ));
        return None;
    }
    Some(bytes)
}

fn debug_update(message: &str) {
    crate::debug_log(&format!("update: {message}"));
}

/// 从 `SHA256SUMS.txt` 里挑出某个文件的哈希。
///
/// 格式跟 `sha256sum` 一致：`<64 位十六进制><空白><文件名>`，二进制模式的文件名前面带 `*`。
/// 挑不到 / 格式不对都返回 `None`，调用方按「没校验和」处理（宁可不更新）。
fn parse_checksum(sums: &str, name: &str) -> Option<String> {
    for line in sums.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split_whitespace();
        let (Some(hash), Some(file)) = (parts.next(), parts.next()) else {
            continue;
        };
        let file = file.trim_start_matches('*');
        if file.eq_ignore_ascii_case(name)
            && hash.len() == 64
            && hash.chars().all(|ch| ch.is_ascii_hexdigit())
        {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

/// SHA-256（走系统 CNG，不引第三方 crate）：发布方给的和下载到的必须一致
fn sha256_hex(bytes: &[u8]) -> Option<String> {
    use windows_sys::Win32::Security::Cryptography::{
        BCryptCloseAlgorithmProvider, BCryptHash, BCryptOpenAlgorithmProvider,
        BCRYPT_SHA256_ALGORITHM,
    };

    let mut algorithm: *mut std::ffi::c_void = std::ptr::null_mut();
    let status = unsafe {
        BCryptOpenAlgorithmProvider(&mut algorithm, BCRYPT_SHA256_ALGORITHM, std::ptr::null(), 0)
    };
    if status < 0 {
        return None;
    }
    let mut digest = [0u8; 32];
    let status = unsafe {
        BCryptHash(
            algorithm,
            std::ptr::null(),
            0,
            bytes.as_ptr(),
            bytes.len() as u32,
            digest.as_mut_ptr(),
            digest.len() as u32,
        )
    };
    unsafe {
        BCryptCloseAlgorithmProvider(algorithm, 0);
    }
    if status < 0 {
        return None;
    }
    Some(digest.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn is_newer(latest: &str, current: &str) -> bool {
    let parse = |text: &str| -> (u32, u32, u32) {
        let mut parts = text.split('.').map(|part| part.parse::<u32>().unwrap_or(0));
        (
            parts.next().unwrap_or(0),
            parts.next().unwrap_or(0),
            parts.next().unwrap_or(0),
        )
    };
    parse(latest) > parse(current)
}

/// 新 exe 落到 exe 同目录，写个全 ASCII 的批处理等本进程退出后替换并重启
fn replace_and_restart(bytes: &[u8], viewer: Option<&[u8]>) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|error| error.to_string())?;
    // 关键：批处理里不放任何非 ASCII 路径。cmd 按 OEM 代码页读 .bat，
    // 而这里用 UTF-8 写，路径带中文（比如 OneDrive\桌面）就会被读成乱码，
    // move 永远失败 → 程序退出了却没更新。改成「同目录 + 相对文件名」。
    let dir = exe.parent().ok_or("找不到程序所在目录")?.to_path_buf();
    let fresh = dir.join("netspeed-new.exe");
    std::fs::write(&fresh, bytes).map_err(|error| error.to_string())?;

    // 看图器是同一个目录里的独立 exe：先写成 -new，批处理里一起换
    let mut viewer_ready = false;
    if let Some(viewer_bytes) = viewer {
        let fresh_viewer = dir.join("netspeed-view-new.exe");
        if std::fs::write(&fresh_viewer, viewer_bytes).is_ok() {
            viewer_ready = true;
        }
    }

    let bat = dir.join("update.bat");
    let script = update_batch_script(viewer_ready);
    std::fs::write(&bat, script).map_err(|error| error.to_string())?;

    // CREATE_NO_WINDOW：不弹黑框
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    std::process::Command::new("cmd")
        .args(["/C", "update.bat"])
        .current_dir(&dir)
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|error| error.to_string())?;

    std::process::exit(0);
}

/// 更新批处理：同目录相对文件名 + 全 ASCII。
/// 看图器窗口开着时会锁住 netspeed-view.exe，单靠 move 会静默失败、主程序更新了
/// 看图器还是旧的；看图器只读没有未保存状态，更新时直接结束它再替换。
/// taskkill 返回时文件句柄不一定已释放，move 要重试；延时用 Windows 自带 ping，
/// 不用 timeout（PATH 里混进 MSYS/Git 的 GNU timeout 时会报参数错误、循环空转）。
fn update_batch_script(viewer_ready: bool) -> String {
    let viewer_block = if viewer_ready {
        "if not exist \"netspeed-view-new.exe\" goto after_viewer\r\n\
         taskkill /f /im netspeed-view.exe > nul 2>&1\r\n\
         set /a viewer_try=0\r\n\
         :viewer_loop\r\n\
         move /y \"netspeed-view-new.exe\" \"netspeed-view.exe\" > nul 2>&1\r\n\
         if not exist \"netspeed-view-new.exe\" goto after_viewer\r\n\
         set /a viewer_try=viewer_try+1\r\n\
         if %viewer_try% GEQ 5 goto after_viewer\r\n\
         ping -n 2 127.0.0.1 > nul\r\n\
         goto viewer_loop\r\n\
         :after_viewer\r\n"
    } else {
        ""
    };
    format!(
        "@echo off\r\n\
         cd /d \"%~dp0\"\r\n\
         :retry\r\n\
         move /y \"netspeed-new.exe\" \"netspeed.exe\" > nul 2>&1\r\n\
         {viewer_block}\
         if not exist \"netspeed-new.exe\" goto done\r\n\
         ping -n 2 127.0.0.1 > nul\r\n\
         goto retry\r\n\
         :done\r\n\
         start \"\" \"netspeed.exe\"\r\n"
    )
}

#[cfg(test)]
mod tests {
    /// 真连一次 GitHub，确认 WinHTTP 和 JSON 取值都没问题
    #[test]
    fn fetch_latest_release() {
        let body = super::http_get(super::API).expect("请求 GitHub API 失败");
        let text = String::from_utf8_lossy(&body).to_string();
        assert!(text.contains("tag_name"), "返回内容不像 Release JSON");
        let tag = super::json_field(&text, "tag_name").expect("取不到 tag_name");
        assert!(tag.starts_with('v'), "tag 格式不对: {tag}");
    }

    #[test]
    fn version_compare() {
        assert!(super::is_newer("0.2.0", "0.1.32"));
        assert!(!super::is_newer("0.1.32", "0.1.32"));
        assert!(!super::is_newer("0.1.9", "0.1.32"));
    }

    #[test]
    fn checksum_file_is_parsed_like_sha256sum() {
        // CI 生成的 SHA256SUMS.txt：zip 和 exe 各一行
        let sums = "\
# 每次发布由 release.yml 生成\n\
d7a8fbb307d7809469ca9abcb0082e4f8d5651e46d3cdb762d02d0bf37c9e592  netspeed.exe\n\
9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08 *netspeed-v0.1.139-win64.zip\n";
        assert_eq!(
            super::parse_checksum(sums, "netspeed.exe").as_deref(),
            Some("d7a8fbb307d7809469ca9abcb0082e4f8d5651e46d3cdb762d02d0bf37c9e592")
        );
        // 二进制模式（文件名前带 *）也要认
        assert_eq!(
            super::parse_checksum(sums, "netspeed-v0.1.139-win64.zip").as_deref(),
            Some("9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08")
        );
    }

    #[test]
    fn checksum_parser_rejects_junk() {
        // 少一个字节 / 不是十六进制：都不能拿来当校验和，宁可放弃更新
        let short = "d7a8fbb3  netspeed.exe\n";
        assert!(super::parse_checksum(short, "netspeed.exe").is_none());
        let not_hex = format!("{}  netspeed.exe\n", "z".repeat(64));
        assert!(super::parse_checksum(&not_hex, "netspeed.exe").is_none());
        // 没有这个文件 / 404 页面
        assert!(super::parse_checksum("<html>404</html>", "netspeed.exe").is_none());
        // 大小写归一
        let upper = format!("{}  NETSPEED.EXE\n", "A".repeat(64));
        assert_eq!(
            super::parse_checksum(&upper, "netspeed.exe").as_deref(),
            Some("a".repeat(64).as_str())
        );
    }

    #[test]
    fn update_batch_closes_viewer_before_replacing_it() {
        let script = super::update_batch_script(true);
        assert!(script.contains("taskkill /f /im netspeed-view.exe"));
        assert!(script.contains("netspeed-view-new.exe"));
        assert!(script.contains("netspeed.exe"));
        assert!(script.contains(":viewer_loop"), "句柄释放慢时要重试 move");
        assert!(script.contains("ping -n 2 127.0.0.1"), "延时不能用可能被 PATH 劫持的 timeout");
        // 没有新看图器时不要误杀正在用的看图器
        let without = super::update_batch_script(false);
        assert!(!without.contains("netspeed-view"));
        assert!(without.contains("netspeed-new.exe"));
        assert!(without.contains("ping -n 2 127.0.0.1"));
    }

    #[test]
    fn sha256_matches_the_standard_vectors() {
        // 标准测试向量：用来证明 CNG 这条路径没接错
        assert_eq!(
            super::sha256_hex(b"").as_deref(),
            Some("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855")
        );
        assert_eq!(
            super::sha256_hex(b"abc").as_deref(),
            Some("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
        );
    }
}
