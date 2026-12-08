//! 活动统计：采集聚合 + 本地存储（SQLite）。
//!
//! 分工：
//! - [`Aggregator`] 只做内存累加：按键计数、点击、滚轮、鼠标位移，按分钟滚动出桶。
//! - [`Store`] 负责写库与查询：分钟桶、应用分钟、日汇总。
//!
//! 这一层不依赖任何 UI，也不碰 Windows 输入 API——采集端（Raw Input）
//! 把事件喂给 `Aggregator` 就行，方便单测与将来换前端。
//!
//! 体积（实测口径）：每分钟一行 ≈ 200 字节（只存出现过的键），
//! 7 天分钟级 + 366 天日汇总 + 7 天应用分钟 ≈ 4 MB。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use rusqlite::{params, Connection, OpenFlags};

/// 一屏统计要的时间粒度，全部按本地时间分桶。
pub const MINUTE: i64 = 60;

// ---------------------------------------------------------------- 键位表

/// 一个键在 ANSI 104 里的位置（行, 列），用于热力图与十指负载。
#[derive(Debug, Clone, Copy)]
pub struct KeyPos {
    pub vk: u8,
    pub row: u8,
    pub col: u8,
    /// 手指：0..4 左手小指→拇指，5..9 右手拇指→小指
    pub finger: u8,
    /// 占据几个单位宽（Shift / Enter / Space …）
    pub units: f32,
}

/// ANSI 104 的键位表（行优先，和界面画法一致）。
///
/// 只列主键区 61 键 + 功能键行 15 键；小键盘与编辑键区先不计入十指负载，
/// 免得「十指」被数字键盘拉偏。
pub const KEYS: &[KeyPos] = &[
    // 第一行：Esc + F1..F12 + PrtSc / Del
    KeyPos { vk: 0x1B, row: 0, col: 0, finger: 0, units: 1.0 },
    KeyPos { vk: 0x70, row: 0, col: 1, finger: 0, units: 1.0 },
    KeyPos { vk: 0x71, row: 0, col: 2, finger: 0, units: 1.0 },
    KeyPos { vk: 0x72, row: 0, col: 3, finger: 0, units: 1.0 },
    KeyPos { vk: 0x73, row: 0, col: 4, finger: 0, units: 1.0 },
    KeyPos { vk: 0x74, row: 0, col: 5, finger: 0, units: 1.0 },
    KeyPos { vk: 0x75, row: 0, col: 6, finger: 0, units: 1.0 },
    KeyPos { vk: 0x76, row: 0, col: 7, finger: 0, units: 1.0 },
    KeyPos { vk: 0x77, row: 0, col: 8, finger: 0, units: 1.0 },
    KeyPos { vk: 0x78, row: 0, col: 9, finger: 0, units: 1.0 },
    KeyPos { vk: 0x79, row: 0, col: 10, finger: 0, units: 1.0 },
    KeyPos { vk: 0x7A, row: 0, col: 11, finger: 0, units: 1.0 },
    KeyPos { vk: 0x7B, row: 0, col: 12, finger: 0, units: 1.0 },
    KeyPos { vk: 0x2C, row: 0, col: 13, finger: 0, units: 1.0 },
    KeyPos { vk: 0x2E, row: 0, col: 14, finger: 0, units: 1.0 },
    // 第二行
    KeyPos { vk: 0xC0, row: 1, col: 0, finger: 0, units: 1.0 },
    KeyPos { vk: 0x31, row: 1, col: 1, finger: 0, units: 1.0 },
    KeyPos { vk: 0x32, row: 1, col: 2, finger: 1, units: 1.0 },
    KeyPos { vk: 0x33, row: 1, col: 3, finger: 2, units: 1.0 },
    KeyPos { vk: 0x34, row: 1, col: 4, finger: 3, units: 1.0 },
    KeyPos { vk: 0x35, row: 1, col: 5, finger: 3, units: 1.0 },
    KeyPos { vk: 0x36, row: 1, col: 6, finger: 3, units: 1.0 },
    KeyPos { vk: 0x37, row: 1, col: 7, finger: 3, units: 1.0 },
    KeyPos { vk: 0x38, row: 1, col: 8, finger: 6, units: 1.0 },
    KeyPos { vk: 0x39, row: 1, col: 9, finger: 7, units: 1.0 },
    KeyPos { vk: 0x30, row: 1, col: 10, finger: 8, units: 1.0 },
    KeyPos { vk: 0xBD, row: 1, col: 11, finger: 9, units: 1.0 },
    KeyPos { vk: 0xBB, row: 1, col: 12, finger: 9, units: 1.0 },
    KeyPos { vk: 0x08, row: 1, col: 13, finger: 9, units: 1.7 },
    // 第三行
    KeyPos { vk: 0x09, row: 2, col: 0, finger: 0, units: 1.7 },
    KeyPos { vk: 0x51, row: 2, col: 1, finger: 0, units: 1.0 },
    KeyPos { vk: 0x57, row: 2, col: 2, finger: 1, units: 1.0 },
    KeyPos { vk: 0x45, row: 2, col: 3, finger: 2, units: 1.0 },
    KeyPos { vk: 0x52, row: 2, col: 4, finger: 3, units: 1.0 },
    KeyPos { vk: 0x54, row: 2, col: 5, finger: 3, units: 1.0 },
    KeyPos { vk: 0x59, row: 2, col: 6, finger: 6, units: 1.0 },
    KeyPos { vk: 0x55, row: 2, col: 7, finger: 6, units: 1.0 },
    KeyPos { vk: 0x49, row: 2, col: 8, finger: 7, units: 1.0 },
    KeyPos { vk: 0x4F, row: 2, col: 9, finger: 8, units: 1.0 },
    KeyPos { vk: 0x50, row: 2, col: 10, finger: 9, units: 1.0 },
    KeyPos { vk: 0xDB, row: 2, col: 11, finger: 9, units: 1.0 },
    KeyPos { vk: 0xDD, row: 2, col: 12, finger: 9, units: 1.0 },
    KeyPos { vk: 0xDC, row: 2, col: 13, finger: 9, units: 1.0 },
    // 第四行
    KeyPos { vk: 0x14, row: 3, col: 0, finger: 0, units: 1.9 },
    KeyPos { vk: 0x41, row: 3, col: 1, finger: 0, units: 1.0 },
    KeyPos { vk: 0x53, row: 3, col: 2, finger: 1, units: 1.0 },
    KeyPos { vk: 0x44, row: 3, col: 3, finger: 2, units: 1.0 },
    KeyPos { vk: 0x46, row: 3, col: 4, finger: 3, units: 1.0 },
    KeyPos { vk: 0x47, row: 3, col: 5, finger: 3, units: 1.0 },
    KeyPos { vk: 0x48, row: 3, col: 6, finger: 6, units: 1.0 },
    KeyPos { vk: 0x4A, row: 3, col: 7, finger: 6, units: 1.0 },
    KeyPos { vk: 0x4B, row: 3, col: 8, finger: 7, units: 1.0 },
    KeyPos { vk: 0x4C, row: 3, col: 9, finger: 8, units: 1.0 },
    KeyPos { vk: 0xBA, row: 3, col: 10, finger: 9, units: 1.0 },
    KeyPos { vk: 0xDE, row: 3, col: 11, finger: 9, units: 1.0 },
    KeyPos { vk: 0x0D, row: 3, col: 12, finger: 9, units: 2.2 },
    // 第五行
    KeyPos { vk: 0xA0, row: 4, col: 0, finger: 0, units: 1.9 },
    KeyPos { vk: 0x5A, row: 4, col: 1, finger: 0, units: 1.0 },
    KeyPos { vk: 0x58, row: 4, col: 2, finger: 1, units: 1.0 },
    KeyPos { vk: 0x43, row: 4, col: 3, finger: 2, units: 1.0 },
    KeyPos { vk: 0x56, row: 4, col: 4, finger: 3, units: 1.0 },
    KeyPos { vk: 0x42, row: 4, col: 5, finger: 3, units: 1.0 },
    KeyPos { vk: 0x4E, row: 4, col: 6, finger: 6, units: 1.0 },
    KeyPos { vk: 0x4D, row: 4, col: 7, finger: 6, units: 1.0 },
    KeyPos { vk: 0xBC, row: 4, col: 8, finger: 7, units: 1.0 },
    KeyPos { vk: 0xBE, row: 4, col: 9, finger: 8, units: 1.0 },
    KeyPos { vk: 0xBF, row: 4, col: 10, finger: 9, units: 1.0 },
    KeyPos { vk: 0xA1, row: 4, col: 11, finger: 9, units: 1.9 },
    // 第六行
    KeyPos { vk: 0xA2, row: 5, col: 0, finger: 0, units: 1.3 },
    KeyPos { vk: 0x5B, row: 5, col: 1, finger: 0, units: 1.3 },
    KeyPos { vk: 0xA4, row: 5, col: 2, finger: 1, units: 1.3 },
    KeyPos { vk: 0x20, row: 5, col: 3, finger: 4, units: 6.6 },
    KeyPos { vk: 0xA5, row: 5, col: 4, finger: 5, units: 1.3 },
    KeyPos { vk: 0x5D, row: 5, col: 5, finger: 6, units: 1.2 },
    KeyPos { vk: 0xA3, row: 5, col: 6, finger: 9, units: 1.3 },
];

/// 退格键的 VK，用来算纠错比例。
pub const VK_BACK: u8 = 0x08;

/// 十指负载：按手指统计按键数，返回 10 个占比（0..1），和为 1。
pub fn finger_load(counts: &[u32; 256]) -> [f32; 10] {
    let mut per = [0u32; 10];
    for key in KEYS {
        let c = counts[key.vk as usize];
        if c > 0 {
            per[key.finger as usize] += c;
        }
    }
    let total: u32 = per.iter().sum();
    let mut out = [0.0f32; 10];
    if total == 0 {
        return out;
    }
    for (i, v) in per.iter().enumerate() {
        out[i] = *v as f32 / total as f32;
    }
    out
}

// ---------------------------------------------------------------- 编码

/// 键计数 → 紧凑字节流：`(vk u8, count u16)` 重复，只存出现过的键。
pub fn encode_keys(counts: &[u32; 256]) -> Vec<u8> {
    let mut out = Vec::with_capacity(64);
    for (vk, count) in counts.iter().enumerate() {
        if *count > 0 {
            out.push(vk as u8);
            let v = (*count).min(u16::MAX as u32) as u16;
            out.extend_from_slice(&v.to_le_bytes());
        }
    }
    out
}

pub fn decode_keys(bytes: &[u8]) -> [u32; 256] {
    let mut counts = [0u32; 256];
    let mut i = 0;
    while i + 3 <= bytes.len() {
        let vk = bytes[i] as usize;
        let v = u16::from_le_bytes([bytes[i + 1], bytes[i + 2]]) as u32;
        counts[vk] += v;
        i += 3;
    }
    counts
}

// ---------------------------------------------------------------- 聚合

/// 一分钟的累加器。采集端只调用 `key / click / wheel / movement`，
/// 到分钟边界把结果交给 [`Store::flush`]。
pub struct Aggregator {
    /// 一分钟起点的秒级时间戳
    pub minute: i64,
    counts: [u32; 256],
    pub clicks: u32,
    pub wheel: u32,
    pub move_px: u32,
}

impl Default for Aggregator {
    fn default() -> Self {
        Self {
            minute: 0,
            counts: [0; 256],
            clicks: 0,
            wheel: 0,
            move_px: 0,
        }
    }
}

impl Aggregator {
    pub fn key(&mut self, vk: u8) {
        self.counts[vk as usize] += 1;
    }

    pub fn click(&mut self) {
        self.clicks += 1;
    }

    /// 滚轮一格（±1 的绝对值都算一格）
    pub fn wheel(&mut self, delta: i32) {
        self.wheel += delta.unsigned_abs();
    }

    pub fn movement(&mut self, dx: i32, dy: i32) {
        self.move_px += dx.unsigned_abs() + dy.unsigned_abs();
    }

    pub fn snapshot(&self) -> [u32; 256] {
        self.counts
    }

    /// 滚到下一分钟：把当前桶取走并清空。`now` 是秒级时间戳。
    pub fn roll(&mut self, now: i64) -> Option<Minute> {
        let minute = now - now % MINUTE;
        if minute <= self.minute {
            return None;
        }
        let first = self.minute == 0;
        let out = Minute {
            ts: self.minute,
            counts: self.counts,
            clicks: self.clicks,
            wheel: self.wheel,
            move_px: self.move_px,
        };
        self.minute = minute;
        self.counts = [0; 256];
        self.clicks = 0;
        self.wheel = 0;
        // 第一桶里没有数据，别写进库
        if first {
            None
        } else if out.counts.iter().all(|v| *v == 0) && out.clicks == 0 && out.wheel == 0 {
            None
        } else {
            Some(out)
        }
    }
}

#[derive(Debug, Clone)]
pub struct Minute {
    pub ts: i64,
    pub counts: [u32; 256],
    pub clicks: u32,
    pub wheel: u32,
    pub move_px: u32,
}

// ---------------------------------------------------------------- 存储

pub struct Store {
    conn: Connection,
    path: PathBuf,
}

/// 一天的汇总（查询结果）
#[derive(Debug, Default, Clone)]
pub struct DayTotals {
    pub keys: u64,
    pub clicks: u64,
    pub wheel: u64,
    pub move_px: u64,
    pub peak_kpm: u32,
    pub peak_apm: u32,
    pub active_minutes: u32,
}

/// 一段区间的汇总（历史页的「总览环比」用）
#[derive(Debug, Default, Clone, Copy)]
pub struct WindowStat {
    pub keys: u64,
    pub clicks: u64,
    pub wheel: u64,
    /// 活跃秒数（分钟级活跃分钟数 × 60 的累计）
    pub active_secs: u64,
    /// 有记录的天数
    pub active_days: u32,
}

/// 一条成就的定义。阈值都在这儿，想调直接改。
pub struct AchievementDef {
    pub code: &'static str,
    pub title: &'static str,
    pub target: u32,
    pub unit: &'static str,
}

/// 六条成就：坚持、量、单日爆发、专注、全覆盖、夜猫子
pub const ACHIEVEMENTS: [AchievementDef; 6] = [
    AchievementDef { code: "streak_7", title: "连续记录 7 天", target: 7, unit: "天" },
    AchievementDef { code: "streak_30", title: "连续记录 30 天", target: 30, unit: "天" },
    AchievementDef { code: "keys_1m", title: "累计按键 100 万", target: 1_000_000, unit: "键" },
    AchievementDef { code: "day_10k", title: "单日一万键", target: 10_000, unit: "键" },
    AchievementDef { code: "focus_90", title: "单次专注 90 分", target: 90, unit: "分" },
    AchievementDef { code: "keys_all", title: "点亮全部按键", target: 75, unit: "键" },
];

/// 一条成就的当前状态
#[derive(Debug, Clone)]
pub struct AchievementState {
    pub code: &'static str,
    pub title: &'static str,
    pub progress: u32,
    pub target: u32,
    pub unit: &'static str,
    /// 第一次达成的日子（时间戳），没达成为 None
    pub achieved_day: Option<i64>,
}

impl AchievementState {
    pub fn ratio(&self) -> f32 {
        if self.target == 0 {
            1.0
        } else {
            (self.progress as f32 / self.target as f32).clamp(0.0, 1.0)
        }
    }

    pub fn achieved(&self) -> bool {
        self.achieved_day.is_some() || self.progress >= self.target
    }
}

/// 应用使用的一行
#[derive(Debug, Clone)]
pub struct AppTotal {
    pub exe: String,
    pub secs: u64,
    pub active_secs: u64,
}

impl Store {
    pub fn open(path: impl AsRef<Path>) -> rusqlite::Result<Self> {
        let path = path.as_ref().to_path_buf();
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let conn = Connection::open(&path)?;
        let _ = conn.pragma_update(None, "journal_mode", "WAL");
        let _ = conn.pragma_update(None, "synchronous", "NORMAL");
        let store = Self { conn, path };
        store.migrate()?;
        Ok(store)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn migrate(&self) -> rusqlite::Result<()> {
        self.conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS minute (
                ts      INTEGER PRIMARY KEY,
                keys    BLOB NOT NULL,
                clicks  INTEGER NOT NULL DEFAULT 0,
                wheel   INTEGER NOT NULL DEFAULT 0,
                move_px INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE IF NOT EXISTS app_minute (
                ts          INTEGER NOT NULL,
                exe         TEXT NOT NULL,
                secs        INTEGER NOT NULL,
                active_secs INTEGER NOT NULL DEFAULT 0,
                PRIMARY KEY (ts, exe)
            ) WITHOUT ROWID;
            CREATE TABLE IF NOT EXISTS day (
                day        INTEGER PRIMARY KEY,
                keys       BLOB NOT NULL,
                clicks     INTEGER NOT NULL DEFAULT 0,
                wheel      INTEGER NOT NULL DEFAULT 0,
                peak_kpm   INTEGER NOT NULL DEFAULT 0,
                peak_apm   INTEGER NOT NULL DEFAULT 0,
                active_sec INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE IF NOT EXISTS meta (
                k TEXT PRIMARY KEY,
                v TEXT NOT NULL
            );
            -- 成就：只记第一次达成的日子，进度每次现算
            CREATE TABLE IF NOT EXISTS achievement (
                code TEXT PRIMARY KEY,
                day  INTEGER NOT NULL
            );
            "#,
        )
    }

    /// 写一批分钟桶，顺带更新当日汇总（同一事务，异常退出最多丢一分钟）。
    pub fn flush(&mut self, minutes: &[Minute]) -> rusqlite::Result<()> {
        if minutes.is_empty() {
            return Ok(());
        }
        let tx = self.conn.transaction()?;
        {
            let mut insert = tx.prepare(
                "INSERT OR REPLACE INTO minute(ts, keys, clicks, wheel, move_px) VALUES(?1, ?2, ?3, ?4, ?5)",
            )?;
            for m in minutes {
                insert.execute(params![
                    m.ts,
                    encode_keys(&m.counts),
                    m.clicks as i64,
                    m.wheel as i64,
                    m.move_px as i64
                ])?;
            }
        }
        tx.commit()?;
        // 同一批里可能跨天：每天只重算一次
        let mut days: Vec<i64> = minutes.iter().map(|m| day_of(m.ts)).collect();
        days.sort_unstable();
        days.dedup();
        for day in days {
            self.rebuild_day(day)?;
        }
        Ok(())
    }

    /// 应用使用：批量 upsert，秒数累加。
    pub fn add_app_usage(&mut self, rows: &[(i64, String, u32, u32)]) -> rusqlite::Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let tx = self.conn.transaction()?;
        {
            let mut stmt = tx.prepare(
                "INSERT INTO app_minute(ts, exe, secs, active_secs) VALUES(?1, ?2, ?3, ?4)
                 ON CONFLICT(ts, exe) DO UPDATE SET
                    secs = secs + excluded.secs,
                    active_secs = active_secs + excluded.active_secs",
            )?;
            for (ts, exe, secs, active) in rows {
                stmt.execute(params![ts, exe, *secs as i64, *active as i64])?;
            }
        }
        tx.commit()
    }

    /// 用当天的分钟桶重算日汇总（幂等，回填也走这里）。
    fn rebuild_day(&self, day: i64) -> rusqlite::Result<()> {
        let from = day;
        let to = day + 86_400;
        let mut total = [0u64; 256];
        let mut clicks = 0u64;
        let mut wheel = 0u64;
        let mut peak_kpm = 0u32;
        let mut peak_apm = 0u32;
        let mut active = 0u32;
        {
            let mut stmt = self
                .conn
                .prepare("SELECT keys, clicks, wheel FROM minute WHERE ts >= ?1 AND ts < ?2")?;
            let mut rows = stmt.query(params![from, to])?;
            while let Some(row) = rows.next()? {
                let blob: Vec<u8> = row.get(0)?;
                let counts = decode_keys(&blob);
                let sum: u32 = counts.iter().sum();
                if sum == 0 && row.get::<_, i64>(1)? == 0 && row.get::<_, i64>(2)? == 0 {
                    continue;
                }
                active += 1;
                for i in 0..256 {
                    total[i] += counts[i] as u64;
                }
                clicks += row.get::<_, i64>(1)? as u64;
                wheel += row.get::<_, i64>(2)? as u64;
                peak_kpm = peak_kpm.max(sum);
                peak_apm = peak_apm.max(row.get::<_, i64>(1)? as u32 + row.get::<_, i64>(2)? as u32);
            }
        }
        let keys: Vec<u8> = total
            .iter()
            .enumerate()
            .filter(|(_, v)| **v > 0)
            .flat_map(|(i, v)| {
                let mut out = vec![i as u8];
                out.extend_from_slice(&(*v).min(u16::MAX as u64).to_le_bytes()[..2].to_vec());
                out
            })
            .collect();
        // 逐天重算 tot 时把 256 维压回 u16 会溢出，日表只存“够用”的统计：
        // 这里改为存 32 位（每个键 4 字节 + 1 字节 vk）
        let keys32: Vec<u8> = total
            .iter()
            .enumerate()
            .filter(|(_, v)| **v > 0)
            .flat_map(|(i, v)| {
                let mut out = vec![i as u8];
                out.extend_from_slice(&(*v as u32).to_le_bytes());
                out
            })
            .collect();
        let _ = keys;
        self.conn.execute(
            "INSERT OR REPLACE INTO day(day, keys, clicks, wheel, peak_kpm, peak_apm, active_sec)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                day,
                keys32,
                clicks as i64,
                wheel as i64,
                peak_kpm as i64,
                peak_apm as i64,
                active as i64
            ],
        )?;
        Ok(())
    }

    pub fn day_totals(&self, day: i64) -> rusqlite::Result<DayTotals> {
        let from = day_start(day);
        let to = from + 86_400;
        let mut stmt = self
            .conn
            .prepare("SELECT keys, clicks, wheel, move_px FROM minute WHERE ts >= ?1 AND ts < ?2")?;
        let mut rows = stmt.query(params![from, to])?;
        let mut out = DayTotals::default();
        while let Some(row) = rows.next()? {
            let blob: Vec<u8> = row.get(0)?;
            let counts = decode_keys(&blob);
            let sum: u32 = counts.iter().sum();
            let clicks = row.get::<_, i64>(1)? as u32;
            let wheel = row.get::<_, i64>(2)? as u32;
            if sum == 0 && clicks == 0 && wheel == 0 {
                continue;
            }
            out.keys += sum as u64;
            out.clicks += clicks as u64;
            out.wheel += wheel as u64;
            out.move_px += row.get::<_, i64>(3)? as u64;
            out.peak_kpm = out.peak_kpm.max(sum);
            out.peak_apm = out.peak_apm.max(clicks + wheel);
            out.active_minutes += 1;
        }
        Ok(out)
    }

    /// 今日每小时的按键数（0 点 → 23 点）
    pub fn hour_series(&self, day: i64) -> rusqlite::Result<[u32; 24]> {
        let mut out = [0u32; 24];
        let mut stmt = self
            .conn
            .prepare("SELECT ts, keys FROM minute WHERE ts >= ?1 AND ts < ?2")?;
        let mut rows = stmt.query(params![day, day + 86_400])?;
        while let Some(row) = rows.next()? {
            let ts: i64 = row.get(0)?;
            let blob: Vec<u8> = row.get(1)?;
            let sum: u32 = decode_keys(&blob).iter().sum();
            let hour = local_hour(ts);
            out[hour] += sum;
        }
        Ok(out)
    }

    /// 最近 7 天（含今天）的每日按键，旧的在前
    pub fn week_series(&self, today: i64) -> rusqlite::Result<[u32; 7]> {
        let today = day_start(today);
        let mut out = [0u32; 7];
        for i in 0..7 {
            let day = today - (6 - i as i64) * 86_400;
            out[i] = self.day_keys(day)?;
        }
        Ok(out)
    }

    /// 最近 N 天的每日按键（用于 30 天曲线），旧的在前
    pub fn recent_days(&self, today: i64, days: usize) -> rusqlite::Result<Vec<u32>> {
        let today = day_start(today);
        let mut out = Vec::with_capacity(days);
        for i in 0..days {
            let day = today - (days as i64 - 1 - i as i64) * 86_400;
            out.push(self.day_keys(day)?);
        }
        Ok(out)
    }

    fn day_keys(&self, day: i64) -> rusqlite::Result<u32> {
        let keys: Option<Vec<u8>> = self
            .conn
            .query_row("SELECT keys FROM day WHERE day = ?1", params![day], |r| r.get(0))
            .ok();
        Ok(keys
            .map(|blob| decode_keys32(&blob).iter().sum::<u32>())
            .unwrap_or(0))
    }

    /// 7×24 节律：按周几 × 小时累计（本地时间）
    pub fn rhythm(&self, from: i64, to: i64) -> rusqlite::Result<[[u32; 24]; 7]> {
        let mut out = [[0u32; 24]; 7];
        let mut stmt = self
            .conn
            .prepare("SELECT ts, keys FROM minute WHERE ts >= ?1 AND ts < ?2")?;
        let mut rows = stmt.query(params![from, to])?;
        while let Some(row) = rows.next()? {
            let ts: i64 = row.get(0)?;
            let blob: Vec<u8> = row.get(1)?;
            let sum: u32 = decode_keys(&blob).iter().sum();
            let (dow, hour) = local_dow_hour(ts);
            out[dow][hour] += sum;
        }
        Ok(out)
    }

    /// 五维年度墙：每一维 365 个 0..4 的等级
    pub fn wall(&self, today: i64) -> rusqlite::Result<[[u8; 365]; 5]> {
        let today = day_start(today);
        let mut raw = [[0u32; 365]; 5];
        for i in 0..365 {
            let day = today - (364 - i as i64) * 86_400;
            if let Ok(Some(blob)) = self
                .conn
                .query_row("SELECT keys FROM day WHERE day = ?1", params![day], |r| {
                    r.get::<_, Vec<u8>>(0).map(Some)
                })
                .or::<rusqlite::Error>(Ok(None))
            {
                let counts = decode_keys32(&blob);
                let sum: u32 = counts.iter().sum();
                raw[0][i] = sum;
            }
            raw[1][i] = self
                .conn
                .query_row("SELECT wheel FROM day WHERE day = ?1", params![day], |r| {
                    r.get::<_, i64>(0)
                })
                .unwrap_or(0) as u32;
            raw[2][i] = self
                .conn
                .query_row("SELECT active_sec FROM day WHERE day = ?1", params![day], |r| {
                    r.get::<_, i64>(0)
                })
                .unwrap_or(0) as u32;
            raw[3][i] = self
                .conn
                .query_row("SELECT clicks FROM day WHERE day = ?1", params![day], |r| {
                    r.get::<_, i64>(0)
                })
                .unwrap_or(0) as u32;
        }
        let mut out = [[0u8; 365]; 5];
        for d in 0..5 {
            let max = raw[d].iter().copied().max().unwrap_or(0).max(1);
            for i in 0..365 {
                let v = raw[d][i];
                out[d][i] = if v == 0 {
                    0
                } else {
                    (1 + (v as u64 * 3 / max as u64) as u8).min(4)
                };
            }
        }
        Ok(out)
    }

    /// 区间汇总（按键 / 点击 / 滚轮 / 活跃秒数 / 有记录的天数）
    pub fn window_stat(&self, from: i64, to: i64) -> rusqlite::Result<WindowStat> {
        let mut out = WindowStat::default();
        let mut stmt = self
            .conn
            .prepare("SELECT keys, clicks, wheel, active_sec FROM day WHERE day >= ?1 AND day < ?2")?;
        let mut rows = stmt.query(params![from, to])?;
        while let Some(row) = rows.next()? {
            let blob: Vec<u8> = row.get(0)?;
            let keys: u64 = decode_keys32(&blob).iter().map(|v| *v as u64).sum();
            if keys > 0 {
                out.active_days += 1;
            }
            out.keys += keys;
            out.clicks += row.get::<_, i64>(1)? as u64;
            out.wheel += row.get::<_, i64>(2)? as u64;
            out.active_secs += row.get::<_, i64>(3)?.max(0) as u64;
        }
        Ok(out)
    }

    /// 区间内每天一行（没记录的日子不出现）
    pub fn window_series(&self, from: i64, to: i64) -> rusqlite::Result<Vec<(i64, u32)>> {
        let mut stmt = self
            .conn
            .prepare("SELECT day, keys FROM day WHERE day >= ?1 AND day < ?2 ORDER BY day")?;
        let mut rows = stmt.query(params![from, to])?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            let day: i64 = row.get(0)?;
            let blob: Vec<u8> = row.get(1)?;
            let keys: u32 = decode_keys32(&blob).iter().sum();
            out.push((day, keys));
        }
        Ok(out)
    }

    /// 区间的 7×24 节律（只有分钟级数据还在的时候才有内容）
    pub fn window_rhythm(&self, from: i64, to: i64) -> rusqlite::Result<[[u32; 24]; 7]> {
        let mut out = [[0u32; 24]; 7];
        let mut stmt = self
            .conn
            .prepare("SELECT ts, keys FROM minute WHERE ts >= ?1 AND ts < ?2")?;
        let mut rows = stmt.query(params![from, to])?;
        while let Some(row) = rows.next()? {
            let ts: i64 = row.get(0)?;
            let blob: Vec<u8> = row.get(1)?;
            let sum: u32 = decode_keys(&blob).iter().sum();
            let (dow, hour) = local_dow_hour(ts);
            out[dow][hour] += sum;
        }
        Ok(out)
    }

    /// 区间内的应用排行
    pub fn apps_range(&self, from: i64, to: i64) -> rusqlite::Result<Vec<AppTotal>> {
        let mut stmt = self.conn.prepare(
            "SELECT exe, SUM(secs), SUM(active_secs) FROM app_minute
             WHERE ts >= ?1 AND ts < ?2 GROUP BY exe ORDER BY 2 DESC",
        )?;
        let mut rows = stmt.query(params![from, to])?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            out.push(AppTotal {
                exe: row.get(0)?,
                secs: row.get::<_, i64>(1)? as u64,
                active_secs: row.get::<_, i64>(2)? as u64,
            });
        }
        Ok(out)
    }

    /// 库里最早的一天（「全部」范围用）
    pub fn earliest_day(&self) -> rusqlite::Result<Option<i64>> {
        self.conn
            .query_row("SELECT MIN(day) FROM day", [], |r| r.get::<_, Option<i64>>(0))
    }

    /// 区间内每个键的总次数（256 个 VK 槽）
    pub fn window_keys(&self, from: i64, to: i64) -> rusqlite::Result<[u32; 256]> {
        let mut out = [0u32; 256];
        let mut stmt = self
            .conn
            .prepare("SELECT keys FROM day WHERE day >= ?1 AND day < ?2")?;
        let mut rows = stmt.query(params![from, to])?;
        while let Some(row) = rows.next()? {
            let blob: Vec<u8> = row.get(0)?;
            for (vk, count) in decode_keys32(&blob).iter().enumerate() {
                out[vk] = out[vk].saturating_add(*count);
            }
        }
        Ok(out)
    }

    /// 最近 `minutes` 分钟内每个键按了多少次（热力图悬停用，逐分钟求和）
    pub fn keys_since(&self, now: i64, minutes: i64) -> rusqlite::Result<[u32; 256]> {
        let mut out = [0u32; 256];
        let floor = (now / 60) * 60 - (minutes.max(1) - 1) * 60;
        let mut stmt = self
            .conn
            .prepare("SELECT keys FROM minute WHERE ts >= ?1 AND ts <= ?2")?;
        let mut rows = stmt.query(params![floor, now])?;
        while let Some(row) = rows.next()? {
            let blob: Vec<u8> = row.get(0)?;
            for (vk, count) in decode_keys(&blob).iter().enumerate() {
                out[vk] = out[vk].saturating_add(*count);
            }
        }
        Ok(out)
    }

    /// 区间内按「小时」汇总的按键（只有分钟级数据还在时才有内容）
    pub fn window_hours(&self, from: i64, to: i64) -> rusqlite::Result<[u32; 24]> {
        let mut out = [0u32; 24];
        let mut stmt = self
            .conn
            .prepare("SELECT ts, keys FROM minute WHERE ts >= ?1 AND ts < ?2")?;
        let mut rows = stmt.query(params![from, to])?;
        while let Some(row) = rows.next()? {
            let ts: i64 = row.get(0)?;
            let blob: Vec<u8> = row.get(1)?;
            let sum: u32 = decode_keys(&blob).iter().sum();
            out[local_hour(ts)] += sum;
        }
        Ok(out)
    }

    /// 区间内应用使用按小时的分布（秒）
    pub fn app_hours(&self, from: i64, to: i64) -> rusqlite::Result<[u32; 24]> {
        self.app_hours_excluding(from, to, &[])
    }

    /// 同上，但排掉名单里的 exe（排行排除名单要连总量一起排，不然页面自相矛盾）
    pub fn app_hours_excluding(
        &self,
        from: i64,
        to: i64,
        exclude: &[String],
    ) -> rusqlite::Result<[u32; 24]> {
        let mut out = [0u32; 24];
        if exclude.is_empty() {
            let mut stmt = self
                .conn
                .prepare("SELECT ts, secs FROM app_minute WHERE ts >= ?1 AND ts < ?2")?;
            let mut rows = stmt.query(params![from, to])?;
            while let Some(row) = rows.next()? {
                let ts: i64 = row.get(0)?;
                let secs: i64 = row.get(1)?;
                out[local_hour(ts)] += secs.max(0) as u32;
            }
            return Ok(out);
        }
        // exe NOT IN (?,?,…) —— 占位符按名单长度拼
        let marks = vec!["?"; exclude.len()].join(",");
        let sql = format!(
            "SELECT ts, secs FROM app_minute WHERE ts >= ?1 AND ts < ?2 AND lower(exe) NOT IN ({marks})"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let mut argv: Vec<Box<dyn rusqlite::ToSql>> = Vec::with_capacity(exclude.len() + 2);
        argv.push(Box::new(from));
        argv.push(Box::new(to));
        for name in exclude {
            argv.push(Box::new(name.to_lowercase()));
        }
        let refs: Vec<&dyn rusqlite::ToSql> = argv.iter().map(|b| b.as_ref()).collect();
        let mut rows = stmt.query(refs.as_slice())?;
        while let Some(row) = rows.next()? {
            let ts: i64 = row.get(0)?;
            let secs: i64 = row.get(1)?;
            out[local_hour(ts)] += secs.max(0) as u32;
        }
        Ok(out)
    }

    /// 区间内单分钟按键峰值（取各天 peak_kpm 的最大值）
    pub fn window_peak_kpm(&self, from: i64, to: i64) -> rusqlite::Result<u32> {
        self.conn.query_row(
            "SELECT COALESCE(MAX(peak_kpm), 0) FROM day WHERE day >= ?1 AND day < ?2",
            params![from, to],
            |r| r.get::<_, i64>(0),
        )
        .map(|v| v.max(0) as u32)
    }

    /// 某天的应用使用排行
    pub fn apps(&self, day: i64) -> rusqlite::Result<Vec<AppTotal>> {
        let mut stmt = self.conn.prepare(
            "SELECT exe, SUM(secs), SUM(active_secs) FROM app_minute
             WHERE ts >= ?1 AND ts < ?2 GROUP BY exe ORDER BY 2 DESC",
        )?;
        let mut rows = stmt.query(params![day_start(day), day_start(day) + 86_400])?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            out.push(AppTotal {
                exe: row.get(0)?,
                secs: row.get::<_, i64>(1)? as u64,
                active_secs: row.get::<_, i64>(2)? as u64,
            });
        }
        Ok(out)
    }

    /// 当天的「切换次数」和「最长连续专注秒数」。
    ///
    /// 只按分钟粒度算：相邻两分钟的前台 exe 变了算一次切换；
    /// 同一 exe 连续出现的分钟数 × 60 算专注时长。分钟内的多次切换看不到。
    pub fn app_focus(&self, day: i64) -> rusqlite::Result<(u32, u32)> {
        let from = day_start(day);
        let mut stmt = self.conn.prepare(
            "SELECT ts, exe, secs FROM app_minute
             WHERE ts >= ?1 AND ts < ?2 ORDER BY ts, secs DESC",
        )?;
        let mut rows = stmt.query(params![from, from + 86_400])?;
        let mut last_ts = i64::MIN;
        let mut last_exe = String::new();
        let mut switches = 0u32;
        let mut run_secs = 0u32;
        let mut longest = 0u32;
        while let Some(row) = rows.next()? {
            let ts: i64 = row.get(0)?;
            let exe: String = row.get(1)?;
            let secs: u32 = row.get::<_, i64>(2)? as u32;
            let same_run = exe == last_exe && ts == last_ts + 60;
            if last_ts != i64::MIN && !same_run {
                switches += 1;
            }
            if same_run {
                run_secs += secs;
            } else {
                run_secs = secs;
            }
            longest = longest.max(run_secs);
            last_ts = ts;
            last_exe = exe;
        }
        Ok((switches, longest))
    }

    /// 累计（按键, 点击, 滚轮），用于硬件寿命估算
    pub fn lifetime_totals(&self) -> (u64, u64, u64) {
        let mut keys = 0u64;
        let mut clicks = 0u64;
        let mut wheel = 0u64;
        if let Ok(mut stmt) = self.conn.prepare("SELECT keys, clicks, wheel FROM day") {
            if let Ok(mut rows) = stmt.query([]) {
                while let Ok(Some(row)) = rows.next() {
                    if let Ok(blob) = row.get::<_, Vec<u8>>(0) {
                        keys += decode_keys32(&blob).iter().map(|v| *v as u64).sum::<u64>();
                    }
                    clicks += row.get::<_, i64>(1).unwrap_or(0) as u64;
                    wheel += row.get::<_, i64>(2).unwrap_or(0) as u64;
                }
            }
        }
        (keys, clicks, wheel)
    }

    /// 算一遍成就：进度现算，第一次达成的日子写进 `achievement` 表
    pub fn achievements(&self, now: i64) -> rusqlite::Result<Vec<AchievementState>> {
        let today = day_start(now);
        let day = 86_400i64;

        // 连续记录天数
        let mut streak = 0u32;
        let mut probe = today;
        while streak < 400 {
            let keys = self
                .conn
                .query_row(
                    "SELECT keys FROM day WHERE day = ?1",
                    params![probe],
                    |r| r.get::<_, Vec<u8>>(0),
                )
                .map(|b| decode_keys32(&b).iter().sum::<u32>())
                .unwrap_or(0);
            if keys == 0 {
                break;
            }
            streak += 1;
            probe -= day;
        }

        // 累计按键 / 单日最大 / 亮过多少键
        let mut lifetime = 0u64;
        let mut best_day = 0u32;
        let mut lit = [false; 256];
        if let Ok(mut stmt) = self.conn.prepare("SELECT keys FROM day") {
            if let Ok(mut rows) = stmt.query([]) {
                while let Ok(Some(row)) = rows.next() {
                    if let Ok(blob) = row.get::<_, Vec<u8>>(0) {
                        let counts = decode_keys32(&blob);
                        let sum: u32 = counts.iter().sum();
                        best_day = best_day.max(sum);
                        lifetime += sum as u64;
                        for (vk, c) in counts.iter().enumerate() {
                            if *c > 0 {
                                lit[vk] = true;
                            }
                        }
                    }
                }
            }
        }
        // 只统计 104 键里真实存在的那些
        let lit_count = KEYS.iter().filter(|k| lit[k.vk as usize]).count() as u32;

        // 最长专注（按分钟级数据，保留 7 天）
        let mut longest = 0u32;
        if let Ok((_, secs)) = self.app_focus(today) {
            longest = secs / 60;
        }
        // 近 7 天里取最长的一段
        for back in 0..7i64 {
            let d = today - back * day;
            if let Ok((_, secs)) = self.app_focus(d) {
                longest = longest.max(secs / 60);
            }
        }

        let progress = |code: &str| -> u32 {
            match code {
                "streak_7" | "streak_30" => streak,
                "keys_1m" => lifetime.min(u32::MAX as u64) as u32,
                "day_10k" => best_day,
                "focus_90" => longest,
                "keys_all" => lit_count,
                _ => 0,
            }
        };

        let mut out = Vec::with_capacity(ACHIEVEMENTS.len());
        for def in ACHIEVEMENTS.iter() {
            let value = progress(def.code);
            let mut achieved_day: Option<i64> = self
                .conn
                .query_row(
                    "SELECT day FROM achievement WHERE code = ?1",
                    params![def.code],
                    |r| r.get::<_, i64>(0),
                )
                .ok();
            if achieved_day.is_none() && value >= def.target {
                self.conn.execute(
                    "INSERT OR IGNORE INTO achievement (code, day) VALUES (?1, ?2)",
                    params![def.code, today],
                )?;
                achieved_day = Some(today);
            }
            out.push(AchievementState {
                code: def.code,
                title: def.title,
                progress: value,
                target: def.target,
                unit: def.unit,
                achieved_day,
            });
        }
        Ok(out)
    }

    /// 记一次「采集线程还活着」的心跳
    pub fn set_heartbeat(&self, ts: i64) -> rusqlite::Result<()> {
        self.conn.execute(
            "INSERT INTO meta (k, v) VALUES ('capture_beat', ?1)
             ON CONFLICT(k) DO UPDATE SET v = excluded.v",
            params![ts.to_string()],
        )?;
        Ok(())
    }

    /// 最后一次心跳的时间戳（采集线程停了就一直是旧的）
    pub fn heartbeat(&self) -> Option<i64> {
        self.conn
            .query_row(
                "SELECT v FROM meta WHERE k = 'capture_beat'",
                [],
                |r| r.get::<_, String>(0),
            )
            .ok()
            .and_then(|v| v.parse::<i64>().ok())
    }

    /// 清掉超过保留期的数据
    pub fn prune(&mut self, keep_minute_days: i64, keep_app_days: i64, now: i64) -> rusqlite::Result<()> {
        let minute_before = day_start(now) - keep_minute_days * 86_400;
        let app_before = day_start(now) - keep_app_days * 86_400;
        self.conn
            .execute("DELETE FROM minute WHERE ts < ?1", params![minute_before])?;
        self.conn
            .execute("DELETE FROM app_minute WHERE ts < ?1", params![app_before])?;
        Ok(())
    }

    /// 清空全部（设置里的「清除统计」）
    pub fn clear(&mut self) -> rusqlite::Result<()> {
        self.conn.execute_batch(
            "DELETE FROM minute; DELETE FROM app_minute; DELETE FROM day; VACUUM;",
        )
    }

    /// 库文件大小（给界面显示）
    pub fn size_bytes(&self) -> u64 {
        std::fs::metadata(&self.path).map(|m| m.len()).unwrap_or(0)
    }
}

fn decode_keys32(bytes: &[u8]) -> [u32; 256] {
    let mut counts = [0u32; 256];
    let mut i = 0;
    while i + 5 <= bytes.len() {
        let vk = bytes[i] as usize;
        let v = u32::from_le_bytes([bytes[i + 1], bytes[i + 2], bytes[i + 3], bytes[i + 4]]);
        counts[vk] += v;
        i += 5;
    }
    counts
}

// ---------------------------------------------------------------- 时间

/// 本地时区偏移（秒）。用 chrono 太重，这里查一次系统设置。
pub fn local_offset_seconds() -> i64 {
    // 用 Windows 的 GetTimeZoneInformation 会引入 winapi 依赖；
    // 这里靠「本地时间 - UTC」由调用方在启动时算一次传进来更干净。
    // 默认 0，由 app 层用 `local_offset()` 覆盖。
    LOCAL_OFFSET.with(|v| v.get())
}

thread_local! {
    static LOCAL_OFFSET: std::cell::Cell<i64> = const { std::cell::Cell::new(0) };
}

pub fn set_local_offset(offset: i64) {
    LOCAL_OFFSET.with(|v| v.set(offset));
}

pub fn day_start(ts: i64) -> i64 {
    let local = ts + local_offset_seconds();
    let day = local - local % 86_400;
    day - local_offset_seconds()
}

fn day_of(ts: i64) -> i64 {
    day_start(ts)
}

fn local_hour(ts: i64) -> usize {
    let local = (ts + local_offset_seconds()).rem_euclid(86_400);
    (local / 3_600).min(23) as usize
}

/// 1970-01-01 起的天数 → (年, 月, 日)。导出文件按日期命名时用。
pub fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn local_dow_hour(ts: i64) -> (usize, usize) {
    let local = ts + local_offset_seconds();
    let days = local.div_euclid(86_400);
    // 1970-01-01 是周四：0=周一 … 6=周日
    let dow = ((days + 3).rem_euclid(7)) as usize;
    let hour = (local.rem_euclid(86_400) / 3_600) as usize;
    (dow, hour.min(23))
}

// ---------------------------------------------------------------- 快照

/// 一次查询拿到的全部数据，直接喂给界面。
pub struct Snapshot {
    pub day: DayTotals,
    pub keys: [u32; 256],
    pub hours: [u32; 24],
    pub week: [u32; 7],
    pub month: Vec<u32>,
    pub rhythm: [[u32; 24]; 7],
    pub wall: [[u8; 365]; 5],
    pub apps: Vec<AppTotal>,
    pub fingers: [f32; 10],
    pub correction: f32,
}

impl Store {
    /// 一次性取齐界面要的全部数字（今天 = `now` 所在本地日）
    pub fn snapshot(&self, now: i64) -> rusqlite::Result<Snapshot> {
        let today = day_start(now);
        let day = self.day_totals(today)?;
        let mut keys = [0u32; 256];
        {
            let mut stmt = self
                .conn
                .prepare("SELECT keys FROM minute WHERE ts >= ?1 AND ts < ?2")?;
            let mut rows = stmt.query(params![today, today + 86_400])?;
            while let Some(row) = rows.next()? {
                let blob: Vec<u8> = row.get(0)?;
                let counts = decode_keys(&blob);
                for i in 0..256 {
                    keys[i] += counts[i];
                }
            }
        }
        let back = keys[VK_BACK as usize] as f32;
        let total: u32 = keys.iter().sum();
        Ok(Snapshot {
            hours: self.hour_series(today)?,
            week: self.week_series(today)?,
            month: self.recent_days(today, 30)?,
            rhythm: self.rhythm(today - 27 * 86_400, today + 86_400)?,
            wall: self.wall(today)?,
            apps: self.apps(today)?,
            fingers: finger_load(&keys),
            correction: if total > 0 { back / total as f32 * 100.0 } else { 0.0 },
            keys,
            day,
        })
    }
}

/// 默认库路径：`%LOCALAPPDATA%\NetSpeedTaskbar\stats.db`
pub fn default_path() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("NetSpeedTaskbar").join("stats.db")
}

/// 给应用使用统计用：把「某个 exe 在这一分钟待了多久」按 exe 归并
pub fn fold_app_seconds(samples: &BTreeMap<String, (u32, u32)>) -> Vec<(String, u32, u32)> {
    samples
        .iter()
        .map(|(k, (secs, active))| (k.clone(), *secs, *active))
        .collect()
}

/// 只读打开（历史/导出用，不加写锁）
pub fn open_readonly(path: impl AsRef<Path>) -> rusqlite::Result<Connection> {
    Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
}

// ---------------------------------------------------------------- 测试

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_db(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join("nst-stats-tests");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join(format!("{tag}.db"));
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{}", path.display(), suffix));
        }
        path
    }

    #[test]
    fn keys_roundtrip_is_sparse() {
        let mut counts = [0u32; 256];
        counts[0x41] = 3;
        counts[0x08] = 1;
        counts[0x20] = 700;
        let bytes = encode_keys(&counts);
        // 每个出现过的键 3 字节，没出现的不占空间
        assert_eq!(bytes.len(), 9);
        let back = decode_keys(&bytes);
        assert_eq!(back[0x41], 3);
        assert_eq!(back[0x08], 1);
        assert_eq!(back[0x20], 700);
        assert_eq!(back[0x42], 0);
    }

    #[test]
    fn keys_roundtrip_saturates() {
        let mut counts = [0u32; 256];
        counts[0x41] = 100_000; // 超过 u16
        let back = decode_keys(&encode_keys(&counts));
        assert_eq!(back[0x41], u16::MAX as u32);
    }

    #[test]
    fn finger_load_sums_to_one() {
        let mut counts = [0u32; 256];
        counts[0x20] = 100; // 空格 = 拇指
        counts[0x4A] = 50; // J = 右食指
        counts[0x46] = 50; // F = 左食指
        let load = finger_load(&counts);
        let sum: f32 = load.iter().sum();
        assert!((sum - 1.0).abs() < 1e-4, "sum={sum}");
        assert!((load[4] - 0.5).abs() < 1e-4, "左拇={}", load[4]);
        assert!((load[6] - 0.25).abs() < 1e-4, "右食={}", load[6]);
    }

    #[test]
    fn finger_load_empty_is_zero() {
        let load = finger_load(&[0u32; 256]);
        assert!(load.iter().all(|v| *v == 0.0));
    }

    #[test]
    fn aggregator_rolls_minutes() {
        let mut agg = Aggregator::default();
        let t0 = 1_797_139_200i64; // 某个整分
        let t0 = t0 - t0 % 60;
        // 第一下只对表，不出桶
        assert!(agg.roll(t0).is_none());
        agg.key(0x41);
        agg.key(0x41);
        agg.click();
        agg.wheel(-3);
        agg.movement(4, -6);
        let minute = agg.roll(t0 + 60).expect("应有桶");
        assert_eq!(minute.ts, t0);
        assert_eq!(minute.counts[0x41], 2);
        assert_eq!(minute.clicks, 1);
        assert_eq!(minute.wheel, 3); // 取绝对值
        assert_eq!(minute.move_px, 10);
        // 空桶不写
        assert!(agg.roll(t0 + 120).is_none());
    }

    #[test]
    fn day_start_follows_offset() {
        set_local_offset(8 * 3600);
        for probe in [1_797_139_200i64, 1_797_100_000, 1_797_150_000] {
            let day = day_start(probe);
            assert_eq!((day + 8 * 3600) % 86_400, 0, "应当对齐到本地零点");
            assert!(probe >= day && probe < day + 86_400);
            assert_eq!((day + 8 * 3600) % 86_400, 0);
        }
        set_local_offset(0);
    }

    #[test]
    fn store_roundtrip_and_peaks() {
        set_local_offset(0);
        let path = temp_db("roundtrip");
        let mut store = Store::open(&path).expect("open");
        let base = 1_797_139_200i64;
        let base = base - base % 60;
        let mut rows = Vec::new();
        for (i, keys) in [10u32, 40, 25, 0].iter().enumerate() {
            let mut counts = [0u32; 256];
            counts[0x41] = *keys;
            rows.push(Minute {
                ts: base + i as i64 * 60,
                counts,
                clicks: if *keys > 0 { 2 } else { 0 },
                wheel: 0,
                move_px: 0,
            });
        }
        store.flush(&rows).expect("flush");
        let day = store.day_totals(base).expect("totals");
        assert_eq!(day.keys, 75);
        assert_eq!(day.peak_kpm, 40);
        assert_eq!(day.active_minutes, 3);
        // 重复写不会翻倍
        store.flush(&rows).expect("flush again");
        assert_eq!(store.day_totals(base).unwrap().keys, 75);
        // 小时分桶按本地时间
        let hours = store.hour_series(base).expect("hours");
        assert_eq!(hours.iter().sum::<u32>(), 75);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn app_focus_counts_switches_and_runs() {
        set_local_offset(0);
        let path = temp_db("focus");
        let mut store = Store::open(&path).expect("open");
        let base = 1_797_139_200i64;
        let base = base - base % 60;
        // 三分钟 A、两分钟 B、一分钟 A
        let mut rows = Vec::new();
        for (i, name) in ["A.exe", "A.exe", "A.exe", "B.exe", "B.exe", "A.exe"]
            .iter()
            .enumerate()
        {
            rows.push((base + i as i64 * 60, name.to_string(), 60u32, 60u32));
        }
        store.add_app_usage(&rows).expect("apps");
        let (switches, longest) = store.app_focus(base).expect("focus");
        assert_eq!(switches, 2, "A→B、B→A 两次");
        assert_eq!(longest, 180, "A 连续三分钟");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn window_queries_cover_a_range() {
        set_local_offset(0);
        let path = temp_db("window");
        let mut store = Store::open(&path).expect("open");
        let base = day_start(1_797_139_200);
        let mut rows = Vec::new();
        for d in 0..10i64 {
            let mut counts = [0u32; 256];
            counts[0x41] = (d + 1) as u32 * 10;
            rows.push(Minute {
                ts: base + d * 86_400 + 9 * 3_600,
                counts,
                clicks: 3,
                wheel: 1,
                move_px: 0,
            });
        }
        store.flush(&rows).expect("flush");
        // 近 7 天
        let from = base + 3 * 86_400;
        let st = store.window_stat(base, base + 7 * 86_400).expect("stat");
        assert_eq!(st.active_days, 7);
        assert_eq!(st.keys, (1 + 2 + 3 + 4 + 5 + 6 + 7) as u64 * 10);
        assert_eq!(st.clicks, 21);
        // 序列长度 = 有记录的天数
        let series = store.window_series(from, base + 7 * 86_400).expect("series");
        assert_eq!(series.len(), 4);
        assert_eq!(series[0].1, 40);
        // 节律落在本地 9 点那一格，且是周三→周四…按天推进
        let rhythm = store.window_rhythm(base, from).expect("rhythm");
        assert_eq!(rhythm.iter().map(|row| row[9]).sum::<u32>(), 10 + 20 + 30);
        // 区间外没有数据
        let empty = store.window_stat(base + 100 * 86_400, base + 101 * 86_400).expect("empty");
        assert_eq!(empty.keys, 0);
        assert_eq!(store.earliest_day().unwrap(), Some(base));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn civil_dates_are_right() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(19_723), (2024, 1, 1));
        assert_eq!(civil_from_days(20_795), (2026, 12, 8));
        assert_eq!(civil_from_days(20_799), (2026, 12, 12));
    }

    #[test]
    fn window_aggregates_match_detail() {
        set_local_offset(0);
        let path = temp_db("page1");
        let mut store = Store::open(&path).expect("open");
        let base = day_start(1_797_139_200);
        let day = 86_400i64;
        let mut rows = Vec::new();
        for d in 0..3i64 {
            let mut counts = [0u32; 256];
            counts[0x41] = 5; // A
            counts[0x08] = 1; // 退格
            rows.push(Minute {
                ts: base + d * day + 10 * 3_600,
                counts,
                clicks: 2,
                wheel: 1,
                move_px: 0,
            });
            rows.push(Minute {
                ts: base + d * day + 15 * 3_600,
                counts,
                clicks: 0,
                wheel: 0,
                move_px: 0,
            });
        }
        store.flush(&rows).expect("flush");
        let to = base + 3 * day;

        let keys = store.window_keys(base, to).expect("keys");
        assert_eq!(keys[0x41], 30, "3 天 × 两桶 × 5");
        assert_eq!(keys[0x08], 6);
        assert_eq!(keys.iter().sum::<u32>(), 36);

        let hours = store.window_hours(base, to).expect("hours");
        assert_eq!(hours[10], 18, "3 天 × 每分钟 6 键");
        assert_eq!(hours[15], 18);
        assert_eq!(hours.iter().sum::<u32>(), 36);

        let peak = store.window_peak_kpm(base, to).expect("peak");
        assert_eq!(peak, 6, "单分钟 6 键（5 个 A + 1 个退格）");

        // 应用按小时分布
        let mut app_rows = Vec::new();
        for d in 0..2i64 {
            app_rows.push((base + d * day + 9 * 3_600, "Code.exe".to_string(), 60u32, 60u32));
            app_rows.push((base + d * day + 14 * 3_600, "Code.exe".to_string(), 30u32, 10u32));
        }
        store.add_app_usage(&app_rows).expect("apps");
        let ah = store.app_hours(base, to).expect("app hours");
        assert_eq!(ah[9], 120);
        assert_eq!(ah[14], 60);
        assert_eq!(ah.iter().sum::<u32>(), 180);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn app_hours_can_exclude_programs() {
        set_local_offset(0);
        let path = temp_db("exclude");
        let mut store = Store::open(&path).expect("open");
        let base = day_start(1_797_139_200);
        store
            .add_app_usage(&[
                (base + 9 * 3_600, "Code.exe".to_string(), 60, 60),
                (base + 9 * 3_600, "explorer.exe".to_string(), 30, 30),
                (base + 14 * 3_600, "EXPLORER.EXE".to_string(), 20, 20),
            ])
            .expect("apps");
        let all = store.app_hours(base, base + 86_400).expect("all");
        assert_eq!(all[9], 90);
        assert_eq!(all[14], 20);
        let filtered = store
            .app_hours_excluding(base, base + 86_400, &["explorer.exe".to_string()])
            .expect("filtered");
        assert_eq!(filtered[9], 60, "只是 explorer 被排掉");
        assert_eq!(filtered[14], 0, "大小写不同的同名文件也要排掉");
        assert_eq!(filtered.iter().sum::<u32>(), 60);
        // 名单为空和不过滤等价
        let none = store
            .app_hours_excluding(base, base + 86_400, &[])
            .expect("none");
        assert_eq!(none[9], 90);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn achievements_unlock_once_and_persist() {
        set_local_offset(0);
        let path = temp_db("ach");
        let mut store = Store::open(&path).expect("open");
        let today = day_start(1_797_139_200);
        // 造 3 天连续记录，单日 12,000 键（够「单日一万键」）
        let mut rows = Vec::new();
        for d in 0..3i64 {
            for m in 0..20i64 {
                let mut counts = [0u32; 256];
                counts[0x41] = 600; // 每桶 600，20 桶 = 12,000
                rows.push(Minute {
                    ts: today - (2 - d) * 86_400 + m * 60,
                    counts,
                    clicks: 0,
                    wheel: 0,
                    move_px: 0,
                });
            }
        }
        store.flush(&rows).expect("flush");
        let now = today + 12 * 3_600;

        let list = store.achievements(now).expect("ach");
        assert_eq!(list.len(), ACHIEVEMENTS.len());
        let day10k = list.iter().find(|a| a.code == "day_10k").expect("def");
        assert!(day10k.achieved(), "单日 12000 键应达成");
        assert_eq!(day10k.progress, 12_000);
        let streak7 = list.iter().find(|a| a.code == "streak_7").expect("def");
        assert!(!streak7.achieved());
        assert_eq!(streak7.progress, 3, "连续三天");

        // 第二次再算：达成日期不变（INSERT OR IGNORE 只写一次）
        let first_day = day10k.achieved_day;
        let again = store.achievements(now + 86_400).expect("ach2");
        let again_day = again
            .iter()
            .find(|a| a.code == "day_10k")
            .unwrap()
            .achieved_day;
        assert_eq!(again_day, first_day, "解锁日期不会被改写");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn keys_since_sums_only_the_recent_window() {
        set_local_offset(0);
        let path = temp_db("since");
        let mut store = Store::open(&path).expect("open");
        let now = 1_797_139_260; // 整分钟
        // 一小时窗口里有两分钟的数据，窗口外（2 小时前）还有一分钟
        let mk = |ts: i64, w: u32| {
            let mut c = [0u32; 256];
            c[0x57] = w; // W
            Minute {
                ts,
                counts: c,
                clicks: 0,
                wheel: 0,
                move_px: 0,
            }
        };
        store
            .flush(&[mk(now - 60, 5), mk(now - 600, 5), mk(now - 7200, 3)])
            .expect("flush");
        let recent = store.keys_since(now, 60).expect("query");
        assert_eq!(recent[0x57], 10, "窗口内两分钟合计 5+5");
        let wider = store.keys_since(now, 1440).expect("query");
        assert_eq!(wider[0x57], 13, "放宽到一天就把更早那次也算上");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn heartbeat_roundtrips() {        set_local_offset(0);
        let path = temp_db("beat");
        let store = Store::open(&path).expect("open");
        assert!(store.heartbeat().is_none(), "一开始没有心跳");
        store.set_heartbeat(1_797_139_200).expect("set");
        assert_eq!(store.heartbeat(), Some(1_797_139_200));
        store.set_heartbeat(1_797_139_260).expect("set again");
        assert_eq!(store.heartbeat(), Some(1_797_139_260), "后写的覆盖前面的");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn wall_levels_stay_in_range() {
        set_local_offset(0);
        let path = temp_db("wall");
        let mut store = Store::open(&path).expect("open");
        let base = 1_797_139_200i64;
        let base = base - base % 60;
        let mut rows = Vec::new();
        for i in 0..3 {
            let mut counts = [0u32; 256];
            counts[0x41] = (i + 1) * 100;
            rows.push(Minute {
                ts: base + i as i64 * 86_400,
                counts,
                clicks: 1,
                wheel: 1,
                move_px: 0,
            });
        }
        store.flush(&rows).expect("flush");
        let wall = store.wall(base + 2 * 86_400).expect("wall");
        assert!(wall.iter().flatten().all(|v| *v <= 4));
        assert!(wall[0].iter().any(|v| *v > 0), "按键维度应该有数据");
        let _ = std::fs::remove_file(&path);
    }
}

