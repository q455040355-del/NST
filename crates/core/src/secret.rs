//! 本机凭据保护：API Key 用 Windows DPAPI（当前用户作用域）加密后再落盘。
//!
//! 为什么要这一层：`settings.ini` 是明文配置，会被备份工具、同步盘、排查用的
//! 诊断包、甚至随手一截图带走。翻译服务的 Key 能直接花钱，不该以明文形态躺着。
//! DPAPI 的密文只在「同一个 Windows 用户 + 同一台机器」上解得开，拷走也没用。

use windows_sys::Win32::Foundation::LocalFree;
use windows_sys::Win32::Security::Cryptography::{
    CryptProtectData, CryptUnprotectData, CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN,
};

/// 明文 → DPAPI 密文（小写十六进制）。失败返回 `None`，调用方按「没配 Key」处理。
pub fn protect(plain: &str) -> Option<String> {
    if plain.is_empty() {
        return None;
    }
    let mut output = empty_blob();
    let input = blob(plain.as_bytes());
    let ok = unsafe {
        CryptProtectData(
            &input,
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            // 没窗口、也不需要系统弹「要不要允许」的对话框
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
    };
    if ok == 0 {
        return None;
    }
    Some(to_hex(&take(&mut output)))
}

/// DPAPI 密文（十六进制）→ 明文。解不开、格式坏了都返回 `None`：
/// 换了用户或换了机器解不开是正常情况，不能把密文当 Key 发出去。
pub fn unprotect(encoded: &str) -> Option<String> {
    let bytes = from_hex(encoded)?;
    if bytes.is_empty() {
        return None;
    }
    let mut output = empty_blob();
    let input = blob(&bytes);
    let ok = unsafe {
        CryptUnprotectData(
            &input,
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
    };
    if ok == 0 {
        return None;
    }
    String::from_utf8(take(&mut output)).ok()
}

fn blob(bytes: &[u8]) -> CRYPT_INTEGER_BLOB {
    CRYPT_INTEGER_BLOB {
        cbData: bytes.len() as u32,
        pbData: bytes.as_ptr() as *mut u8,
    }
}

fn empty_blob() -> CRYPT_INTEGER_BLOB {
    CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: std::ptr::null_mut(),
    }
}

/// DPAPI 给的内存归系统管，取完必须 LocalFree，不然就是每次读写漏一块
fn take(output: &mut CRYPT_INTEGER_BLOB) -> Vec<u8> {
    if output.pbData.is_null() || output.cbData == 0 {
        return Vec::new();
    }
    let bytes =
        unsafe { std::slice::from_raw_parts(output.pbData, output.cbData as usize) }.to_vec();
    unsafe {
        LocalFree(output.pbData as *mut core::ffi::c_void);
    }
    *output = empty_blob();
    bytes
}

fn to_hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(DIGITS[(byte >> 4) as usize] as char);
        out.push(DIGITS[(byte & 0x0F) as usize] as char);
    }
    out
}

fn from_hex(text: &str) -> Option<Vec<u8>> {
    let text = text.trim();
    if text.len() % 2 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(text.len() / 2);
    let bytes = text.as_bytes();
    for pair in bytes.chunks_exact(2) {
        let high = (pair[0] as char).to_digit(16)?;
        let low = (pair[1] as char).to_digit(16)?;
        out.push((high * 16 + low) as u8);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_roundtrip() {
        let raw = [0u8, 1, 15, 16, 127, 128, 255];
        assert_eq!(from_hex(&to_hex(&raw)).unwrap(), raw.to_vec());
        assert_eq!(to_hex(&[0xAB, 0x0C]), "ab0c");
        assert!(from_hex("abc").is_none(), "奇数长度不是合法十六进制");
        assert!(from_hex("zz").is_none(), "非十六进制字符要拒绝");
    }

    #[test]
    fn dpapi_roundtrip() {
        // 真调一次 DPAPI：加密再解开必须还是原文
        let plain = "sk-test-0123456789";
        let encrypted = protect(plain).expect("DPAPI 加密失败");
        assert_ne!(encrypted, plain, "不能把明文原样存下来");
        assert_eq!(unprotect(&encrypted).as_deref(), Some(plain));
    }

    #[test]
    fn broken_ciphertext_is_rejected() {
        // 乱码 / 空串 / 别的用户加的密文都不该被当成 Key
        assert!(unprotect("").is_none());
        assert!(unprotect("not-hex-at-all").is_none());
        assert!(unprotect("00112233").is_none());
        assert!(protect("").is_none(), "空 Key 不用加密，直接当没配");
    }
}
