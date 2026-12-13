//! 数据目录：便携模式优先。
//!
//! 规则（和常见绿色软件一致）：
//! 1. `netspeed.exe` 旁边有 `portable.txt` 或 `data\` 目录 → 配置、数据库都放
//!    `data\`，整个文件夹拷走就能带走所有设置和历史；
//! 2. 否则放 `%LOCALAPPDATA%\NetSpeedTaskbar\`（老行为）。
//!
//! 注意：这个函数会在启动早期被调用，不要在这里建目录（各模块自己按需建）。

use std::path::PathBuf;

/// 便携模式的根目录（已经算上 `data\`）；不是便携模式返回 None
pub fn portable_root() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?.to_path_buf();
    if dir.join("portable.txt").is_file() {
        return Some(dir.join("data"));
    }
    if dir.join("data").is_dir() {
        return Some(dir.join("data"));
    }
    None
}

/// 所有本地数据的根目录（不含具体文件名）
pub fn data_dir() -> PathBuf {
    if let Some(dir) = portable_root() {
        return dir;
    }
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("NetSpeedTaskbar")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn falls_back_to_local_appdata_when_not_portable() {
        // 测试进程的 exe 在 target\debug\deps 下，旁边没有 data\ 也没有 portable.txt
        if portable_root().is_none() {
            let dir = data_dir();
            assert!(dir.ends_with("NetSpeedTaskbar"), "回退到 LOCALAPPDATA：{dir:?}");
        }
    }
}
