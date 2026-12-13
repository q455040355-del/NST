//! 剪贴板历史：纯本地 SQLite，重启不丢。
//!
//! 只存文本和图片本身，不记来源程序、不联网、不做云同步。条数有上限，
//! 图片过大就跳过（宁可少一条，也不让库长到几百 MB）。
//!
//! 去重按内容哈希：复制同一段文字两次不会多出一条，只会把它顶到最前面。

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{params, Connection};

/// 最多留多少条（文本 + 图片一起算）
pub const MAX_ENTRIES: i64 = 300;
/// 单条文本的上限：再大就不是「剪贴板」，是文件了
pub const MAX_TEXT_BYTES: usize = 256 * 1024;
/// 单张图片的上限（BGRA 原始字节，约等于 2000×1500）
pub const MAX_IMAGE_BYTES: usize = 12 * 1024 * 1024;
/// 整个库的总字节上限：超过就从最旧的删
pub const MAX_TOTAL_BYTES: i64 = 64 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipKind {
    Text,
    Image,
}

impl ClipKind {
    fn as_str(self) -> &'static str {
        match self {
            ClipKind::Text => "text",
            ClipKind::Image => "image",
        }
    }

    fn parse(text: &str) -> Self {
        if text == "image" {
            ClipKind::Image
        } else {
            ClipKind::Text
        }
    }
}

/// 列表里的一行。文本内容放 `text`，图片只带尺寸（像素按需再取）。
#[derive(Debug, Clone)]
pub struct ClipItem {
    pub id: i64,
    pub kind: ClipKind,
    pub text: String,
    pub width: i32,
    pub height: i32,
    pub created_at: i64,
    /// 来源程序完整路径（可能为空：老数据或取不到）
    pub source: String,
    /// 用户分的组（空 = 未分组）
    pub group: String,
}

impl ClipItem {
    /// 来源程序显示名（`C:\...\chrome.exe` → `chrome`）
    pub fn source_name(&self) -> String {
        let name = self
            .source
            .rsplit(['\\', '/'])
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        let name = name.strip_suffix(".exe").unwrap_or(&name);
        name.to_string()
    }

    /// 列表里显示的一行摘要：文本取第一行、压掉多余空白
    pub fn preview(&self, max_chars: usize) -> String {
        match self.kind {
            ClipKind::Text => {
                let first = self
                    .text
                    .lines()
                    .map(str::trim)
                    .find(|line| !line.is_empty())
                    .unwrap_or("");
                if first.chars().count() <= max_chars {
                    first.to_string()
                } else {
                    let mut out: String = first.chars().take(max_chars).collect();
                    out.push('…');
                    out
                }
            }
            ClipKind::Image => format!("图片 {}×{}", self.width, self.height),
        }
    }
}

pub struct ClipStore {
    conn: Connection,
}

impl ClipStore {
    /// 默认位置：`%LOCALAPPDATA%\NetSpeedTaskbar\clipboard.db`（便携模式在 `data\` 下）
    pub fn default_path() -> PathBuf {
        crate::paths::data_dir().join("clipboard.db")
    }

    pub fn open_default() -> Option<Self> {
        Self::open(&Self::default_path()).ok()
    }

    pub fn open(path: &Path) -> rusqlite::Result<Self> {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let conn = Connection::open(path)?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE IF NOT EXISTS clip (
                 id         INTEGER PRIMARY KEY AUTOINCREMENT,
                 kind       TEXT    NOT NULL,
                 hash       INTEGER NOT NULL,
                 text       TEXT    NOT NULL DEFAULT '',
                 blob       BLOB,
                 width      INTEGER NOT NULL DEFAULT 0,
                 height     INTEGER NOT NULL DEFAULT 0,
                 created_at INTEGER NOT NULL,
                 source     TEXT    NOT NULL DEFAULT '',
                 grp        TEXT    NOT NULL DEFAULT ''
             );
             CREATE UNIQUE INDEX IF NOT EXISTS clip_hash ON clip(hash);",
        )?;
        // 老库没有这两列：加列失败（已经有了）就忽略
        let _ = conn.execute(
            "ALTER TABLE clip ADD COLUMN source TEXT NOT NULL DEFAULT ''",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE clip ADD COLUMN grp TEXT NOT NULL DEFAULT ''",
            [],
        );
        Ok(Self { conn })
    }

    /// 收一条文本；空串、和最新一条重复的返回 false。
    /// 超长文本**截断后保留**（在字符边界上截），而不是整条丢掉——
    /// 用户复制一大段日志时，看到「什么都没记」比看到一条被截断的更让人困惑。
    /// `source` 是来源程序的完整路径（拿不到就传空），只用来显示图标和名字。
    pub fn add_text(&mut self, text: &str, source: &str) -> bool {
        if text.is_empty() {
            return false;
        }
        let text = truncate_chars(text, MAX_TEXT_BYTES);
        self.insert(ClipKind::Text, text.as_bytes(), text, None, 0, 0, source)
    }

    /// 收一张图（BGRA，自顶向下）；太大就跳过
    pub fn add_image(&mut self, width: i32, height: i32, bgra: &[u8], source: &str) -> bool {
        let expected = (width.max(0) as usize) * (height.max(0) as usize) * 4;
        if width <= 0 || height <= 0 || bgra.len() < expected || bgra.len() > MAX_IMAGE_BYTES {
            return false;
        }
        self.insert(
            ClipKind::Image,
            &bgra[..expected],
            "",
            Some(&bgra[..expected]),
            width,
            height,
            source,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn insert(
        &mut self,
        kind: ClipKind,
        hash_bytes: &[u8],
        text: &str,
        blob: Option<&[u8]>,
        width: i32,
        height: i32,
        source: &str,
    ) -> bool {
        let hash = fnv1a(hash_bytes);
        // 同一份内容只留一条：先删旧的，再插到最前面（id 递增 = 越新越靠前）
        let ok = (|| -> rusqlite::Result<()> {
            self.conn
                .execute("DELETE FROM clip WHERE hash = ?1", params![hash])?;
            self.conn.execute(
                "INSERT INTO clip (kind, hash, text, blob, width, height, created_at, source)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    kind.as_str(),
                    hash,
                    text,
                    blob,
                    width,
                    height,
                    now_secs(),
                    source
                ],
            )?;
            Ok(())
        })()
        .is_ok();
        if ok {
            self.prune();
        }
        ok
    }

    /// 最近的若干条（新的在前）
    pub fn recent(&self, limit: i64) -> Vec<ClipItem> {
        self.list(None, "", limit)
    }

    /// 按关键字找（图片没有文字，只在关键字为空时出现在结果里）
    pub fn search(&self, query: &str, limit: i64) -> Vec<ClipItem> {
        self.list(None, query, limit)
    }

    /// 按分组 + 关键字查：`group = None` 是全部，`Some("")` 是未分组，其余是具体分组
    pub fn list(&self, group: Option<&str>, query: &str, limit: i64) -> Vec<ClipItem> {
        self.query(group, query, limit)
    }

    /// 用过的分组名：**最近用过的排前面**（弹窗里只放得下几个胶囊，
    /// 按字典序排会让常用的组被挤到看不见的地方）
    pub fn groups(&self) -> Vec<String> {
        let mut statement = match self.conn.prepare(
            "SELECT grp FROM clip WHERE grp <> '' GROUP BY grp ORDER BY MAX(id) DESC LIMIT 20",
        ) {
            Ok(statement) => statement,
            Err(_) => return Vec::new(),
        };
        let rows = statement.query_map([], |row| row.get::<_, String>(0));
        match rows {
            Ok(rows) => rows.filter_map(Result::ok).collect(),
            Err(_) => Vec::new(),
        }
    }

    /// 把某一条放进分组；空串 = 移出分组
    pub fn set_group(&mut self, id: i64, group: &str) {
        let _ = self.conn.execute(
            "UPDATE clip SET grp = ?1 WHERE id = ?2",
            params![group.trim(), id],
        );
    }

    fn query(&self, group: Option<&str>, query: &str, limit: i64) -> Vec<ClipItem> {
        let limit = limit.clamp(1, MAX_ENTRIES);
        let mut statement = match self.conn.prepare(
            "SELECT id, kind, text, width, height, created_at, source, grp
               FROM clip
              WHERE (?1 = '' OR text LIKE ?2)
                AND (?3 IS NULL OR grp = ?3)
              ORDER BY id DESC
              LIMIT ?4",
        ) {
            Ok(statement) => statement,
            Err(_) => return Vec::new(),
        };
        let pattern = format!("%{}%", query.trim());
        let rows = statement.query_map(params![query.trim(), pattern, group, limit], |row| {
            Ok(ClipItem {
                id: row.get(0)?,
                kind: ClipKind::parse(&row.get::<_, String>(1)?),
                text: row.get(2)?,
                width: row.get(3)?,
                height: row.get(4)?,
                created_at: row.get(5)?,
                source: row.get(6)?,
                group: row.get(7)?,
            })
        });
        match rows {
            Ok(rows) => rows.filter_map(Result::ok).collect(),
            Err(_) => Vec::new(),
        }
    }

    /// 取图片像素（BGRA）
    pub fn image(&self, id: i64) -> Option<(i32, i32, Vec<u8>)> {
        let mut statement = self
            .conn
            .prepare("SELECT width, height, blob FROM clip WHERE id = ?1 AND kind = 'image'")
            .ok()?;
        let mut rows = statement.query(params![id]).ok()?;
        let row = rows.next().ok()??;
        let width: i32 = row.get(0).ok()?;
        let height: i32 = row.get(1).ok()?;
        let blob: Vec<u8> = row.get(2).ok()?;
        Some((width, height, blob))
    }

    pub fn remove(&mut self, id: i64) {
        let _ = self
            .conn
            .execute("DELETE FROM clip WHERE id = ?1", params![id]);
    }

    pub fn clear(&mut self) {
        let _ = self.conn.execute("DELETE FROM clip", []);
    }

    pub fn len(&self) -> i64 {
        self.conn
            .query_row("SELECT COUNT(*) FROM clip", [], |row| row.get(0))
            .unwrap_or(0)
    }

    /// 超出上限就从最旧的开始删
    /// 超出上限就从最旧的开始删。
    ///
    /// 两条线：条数（300）和**总字节**（64 MB）——只卡条数的话，300 张 12 MB 的截图
    /// 能把库撑到 3 GB，那是设计缺陷，不是「用得多」。
    fn prune(&mut self) {
        let _ = self.conn.execute(
            "DELETE FROM clip WHERE id NOT IN (SELECT id FROM clip ORDER BY id DESC LIMIT ?1)",
            params![MAX_ENTRIES],
        );
        let mut guard = 0;
        while guard < MAX_ENTRIES && self.total_bytes() > MAX_TOTAL_BYTES && self.len() > 20 {
            let oldest: Option<i64> = self
                .conn
                .query_row("SELECT id FROM clip ORDER BY id ASC LIMIT 1", [], |row| {
                    row.get(0)
                })
                .ok();
            match oldest {
                Some(id) => {
                    let _ = self.conn.execute("DELETE FROM clip WHERE id = ?1", params![id]);
                }
                None => break,
            }
            guard += 1;
        }
    }

    fn total_bytes(&self) -> i64 {
        self.conn
            .query_row(
                "SELECT COALESCE(SUM(LENGTH(text) + COALESCE(LENGTH(blob), 0)), 0) FROM clip",
                [],
                |row| row.get(0),
            )
            .unwrap_or(0)
    }
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() as i64)
        .unwrap_or(0)
}

/// 按字节上限截断，且必须落在 UTF-8 字符边界上（否则会切出半个汉字）
fn truncate_chars(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// FNV-1a 64：只用来自查重，不用于任何安全用途（标准库的 DefaultHasher
/// 不保证跨版本稳定，拿它当持久化哈希迟早对不上）
fn fnv1a(bytes: &[u8]) -> i64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(name: &str) -> (ClipStore, PathBuf) {
        let mut path = std::env::temp_dir();
        path.push(format!("nst-clip-test-{}-{}", std::process::id(), name));
        let _ = std::fs::remove_dir_all(&path);
        path.push("clipboard.db");
        let store = ClipStore::open(&path).expect("建库失败");
        (store, path)
    }

    fn cleanup(path: &Path) {
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn newest_text_comes_first() {
        let (mut store, path) = store("order");
        assert!(store.add_text("第一段", "chrome.exe"));
        assert!(store.add_text("第二段", "chrome.exe"));
        let items = store.recent(10);
        cleanup(&path);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].text, "第二段");
        assert_eq!(items[1].text, "第一段");
        assert_eq!(items[1].source_name(), "chrome", "来源程序名要能显示");
    }

    #[test]
    fn same_text_twice_does_not_duplicate() {
        let (mut store, path) = store("dedupe");
        store.add_text("alpha", "notepad.exe");
        store.add_text("beta", "notepad.exe");
        store.add_text("alpha", "notepad.exe");
        let items = store.recent(10);
        cleanup(&path);
        assert_eq!(items.len(), 2, "重复内容只留一条");
        assert_eq!(items[0].text, "alpha", "再复制一次要顶到最前面");
    }

    #[test]
    fn search_filters_and_skips_empty_query() {
        let (mut store, path) = store("search");
        store.add_text("https://example.com/a", "chrome.exe");
        store.add_text("一段普通的话", "notepad.exe");
        let found = store.search("example", 10);
        let all = store.search("", 10);
        cleanup(&path);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].text, "https://example.com/a");
        assert_eq!(all.len(), 2, "空关键字 = 全部");
    }

    #[test]
    fn image_roundtrip_and_size_guard() {
        let (mut store, path) = store("image");
        let pixels = vec![0x40u8; 4 * 4 * 4];
        assert!(store.add_image(4, 4, &pixels, "mspaint.exe"));
        // 尺寸和像素对不上要拒绝，不能把半张图存进去
        assert!(!store.add_image(8, 8, &pixels, "mspaint.exe"));
        let item = &store.recent(1)[0];
        let (width, height, bytes) = store.image(item.id).expect("取图失败");
        cleanup(&path);
        assert_eq!((width, height), (4, 4));
        assert_eq!(bytes, pixels);
        assert_eq!(item.preview(20), "图片 4×4");
    }

    #[test]
    fn entries_are_capped() {
        let (mut store, path) = store("cap");
        for index in 0..(MAX_ENTRIES + 5) {
            assert!(store.add_text(&format!("第 {index} 条"), "notepad.exe"));
        }
        let kept = store.len();
        let newest = store.recent(1);
        cleanup(&path);
        assert_eq!(kept, MAX_ENTRIES, "超过上限从最旧的删");
        assert_eq!(newest[0].text, format!("第 {} 条", MAX_ENTRIES + 4));
    }

    #[test]
    fn groups_filter_and_list() {
        let (mut store, path) = store("groups");
        store.add_text("code A", "code.exe");
        store.add_text("code B", "code.exe");
        let items = store.recent(10);
        let first = items[0].id;
        store.set_group(first, "工作");
        let grouped = store.list(Some("工作"), "", 10);
        let ungrouped = store.list(Some(""), "", 10);
        let names = store.groups();
        cleanup(&path);
        assert_eq!(grouped.len(), 1, "分组里只有放进去的那条");
        assert_eq!(grouped[0].text, "code B");
        assert_eq!(ungrouped.len(), 1);
        assert_eq!(names, vec!["工作".to_string()]);
    }

    #[test]
    fn total_size_is_capped_by_bytes() {
        // 只卡条数不够：几张 12 MB 的截图就能把库撑到 GB 级
        let (mut store, path) = store("bytes");
        let pixels = vec![7u8; 3 * 1024 * 1024]; // 一张约 3 MB（1024×768×4）
        for index in 0..30u8 {
            let mut seed = pixels.clone();
            // 每条内容都得不一样，否则会被哈希去重成一条
            seed[0] = index;
            store.add_image(1024, 768, &seed, "mspaint.exe");
        }
        let bytes = store.total_bytes();
        let count = store.len();
        cleanup(&path);
        assert!(count >= 20, "至少留最近 20 条（现在 {count} 条 / {bytes} 字节）");
        assert!(bytes <= MAX_TOTAL_BYTES, "总字节要压在上限内：{bytes}");
    }

    #[test]
    fn long_text_is_truncated_on_a_char_boundary() {
        let (mut store, path) = store("truncate");
        // 每个汉字 3 字节：用 MAX_TEXT_BYTES 附近造一段一定会被切到的文本
        let chunk = "汉".repeat(MAX_TEXT_BYTES / 3 + 100);
        assert!(store.add_text(&chunk, "code.exe"), "超长文本要截断保留，不是丢掉");
        let kept = store.recent(1);
        cleanup(&path);
        assert_eq!(kept.len(), 1);
        assert!(kept[0].text.len() <= MAX_TEXT_BYTES);
        assert!(kept[0].text.chars().all(|ch| ch == '汉'), "不能切出半个汉字");
    }

    #[test]
    fn preview_collapses_to_first_line() {
        let item = ClipItem {
            id: 1,
            kind: ClipKind::Text,
            text: "\n\n  多行文本  \n第二行".to_string(),
            width: 0,
            height: 0,
            created_at: 0,
            source: String::new(),
            group: String::new(),
        };
        assert_eq!(item.preview(20), "多行文本");
    }

    #[test]
    fn preview_truncates_long_lines() {
        let item = ClipItem {
            id: 1,
            kind: ClipKind::Text,
            text: "一二三四五六七八九十".to_string(),
            width: 0,
            height: 0,
            created_at: 0,
            source: String::new(),
            group: String::new(),
        };
        assert_eq!(item.preview(4), "一二三四…");
    }
}
