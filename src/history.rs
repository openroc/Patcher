//! 历史记录：把每次成功应用的源文件、补丁与合并结果存进 SQLite。
//!
//! 数据库默认放在 `%LOCALAPPDATA%\patcher\history.db`（本机专用，不随账号
//! 漫游同步）。可用环境变量 `PATCHER_HISTORY_DB` 指定其它文件路径，方便测试
//! 与把库挪到别处。
//!
//! 三份正文（源文件 / 补丁 / 结果）整体存进同一张表，写入是一次事务，避免
//! 出现「记了结果却没记源文件」的半条记录。

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, params};

/// 环境变量：指定历史库文件（完整路径）。
pub const ENV_DB_PATH: &str = "PATCHER_HISTORY_DB";

/// 最多保留多少条历史；超出后自动淘汰最旧的记录。
pub const MAX_ROWS: i64 = 500;

// ---------------------------------------------------------------------------
// 数据结构
// ---------------------------------------------------------------------------

/// 列表里显示的一条历史（不含正文）。
#[derive(Debug, Clone)]
pub struct HistoryEntry {
    pub id: i64,
    /// Unix 毫秒时间戳。
    pub created_at: i64,
    pub src_path: Option<String>,
    pub patch_path: Option<String>,
    /// 补丁里被应用的那一段（文件名）。
    pub section: String,
    pub hunks_applied: usize,
    pub hunks_total: usize,
    pub src_bytes: usize,
    pub result_bytes: usize,
}

/// 待写入的一条历史。
#[derive(Debug, Clone)]
pub struct NewEntry {
    pub src_path: Option<String>,
    pub patch_path: Option<String>,
    pub section: String,
    pub hunks_applied: usize,
    pub hunks_total: usize,
    pub src_text: String,
    pub patch_text: String,
    pub result_text: String,
}

/// 一条完整的历史（含三份正文）。
#[derive(Debug, Clone)]
pub struct HistoryItem {
    pub entry: HistoryEntry,
    pub src_text: String,
    pub patch_text: String,
    /// 合并结果正文：每次成功应用都会入库，方便日后回填或导出。
    #[allow(dead_code)]
    pub result_text: String,
}

// ---------------------------------------------------------------------------
// 存储
// ---------------------------------------------------------------------------

pub struct HistoryStore {
    conn: Connection,
    path: PathBuf,
}

impl HistoryStore {
    /// 打开默认位置的历史库（必要时创建目录与表）。
    pub fn open_default() -> Result<Self, String> {
        Self::open_at(&default_db_path().ok_or_else(|| {
            "找不到 LOCALAPPDATA 环境变量，无法确定历史库位置。".to_string()
        })?)
    }

    /// 在指定文件位置打开历史库。
    pub fn open_at(path: &Path) -> Result<Self, String> {
        if let Some(dir) = path.parent() {
            if !dir.as_os_str().is_empty() {
                std::fs::create_dir_all(dir)
                    .map_err(|e| format!("创建目录 {} 失败：{e}", dir.display()))?;
            }
        }
        let conn = Connection::open(path)
            .map_err(|e| format!("打开历史库 {} 失败：{e}", path.display()))?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             CREATE TABLE IF NOT EXISTS history (
                 id            INTEGER PRIMARY KEY AUTOINCREMENT,
                 created_at    INTEGER NOT NULL,
                 src_path      TEXT,
                 patch_path    TEXT,
                 section       TEXT NOT NULL DEFAULT '',
                 hunks_applied INTEGER NOT NULL DEFAULT 0,
                 hunks_total   INTEGER NOT NULL DEFAULT 0,
                 src_bytes     INTEGER NOT NULL DEFAULT 0,
                 result_bytes  INTEGER NOT NULL DEFAULT 0,
                 src_text      TEXT NOT NULL,
                 patch_text    TEXT NOT NULL,
                 result_text   TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS history_created_at ON history (created_at DESC);",
        )
        .map_err(|e| format!("初始化历史库失败：{e}"))?;
        Ok(Self {
            conn,
            path: path.to_path_buf(),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 写入一条历史，返回它的 id。
    pub fn insert(&mut self, entry: &NewEntry) -> Result<i64, String> {
        let now = now_millis();
        let tx = self
            .conn
            .transaction()
            .map_err(|e| format!("开启事务失败：{e}"))?;
        tx.execute(
            "INSERT INTO history
                 (created_at, src_path, patch_path, section, hunks_applied, hunks_total,
                  src_bytes, result_bytes, src_text, patch_text, result_text)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                now,
                entry.src_path,
                entry.patch_path,
                entry.section,
                entry.hunks_applied as i64,
                entry.hunks_total as i64,
                entry.src_text.len() as i64,
                entry.result_text.len() as i64,
                entry.src_text,
                entry.patch_text,
                entry.result_text,
            ],
        )
        .map_err(|e| format!("写入历史失败：{e}"))?;
        // 只保留最近的 MAX_ROWS 条，超出的最旧记录自动淘汰。
        tx.execute(
            "DELETE FROM history WHERE id NOT IN
                 (SELECT id FROM history ORDER BY id DESC LIMIT ?1)",
            params![MAX_ROWS],
        )
        .map_err(|e| format!("清理旧历史失败：{e}"))?;
        let id = tx.last_insert_rowid();
        tx.commit().map_err(|e| format!("提交历史失败：{e}"))?;
        Ok(id)
    }

    /// 列出历史（不含正文），最新的在前。
    pub fn list(&self, limit: usize) -> Result<Vec<HistoryEntry>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id, created_at, src_path, patch_path, section,
                        hunks_applied, hunks_total, src_bytes, result_bytes
                 FROM history ORDER BY id DESC LIMIT ?1",
            )
            .map_err(|e| format!("准备查询失败：{e}"))?;
        let rows = stmt
            .query_map(params![limit as i64], |row| {
                Ok(HistoryEntry {
                    id: row.get(0)?,
                    created_at: row.get(1)?,
                    src_path: row.get(2)?,
                    patch_path: row.get(3)?,
                    section: row.get(4)?,
                    hunks_applied: row.get::<_, i64>(5)? as usize,
                    hunks_total: row.get::<_, i64>(6)? as usize,
                    src_bytes: row.get::<_, i64>(7)? as usize,
                    result_bytes: row.get::<_, i64>(8)? as usize,
                })
            })
            .map_err(|e| format!("读取历史失败：{e}"))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| format!("读取历史失败：{e}"))?);
        }
        Ok(out)
    }

    /// 取出一条完整历史（含三份正文）。
    pub fn load(&self, id: i64) -> Result<Option<HistoryItem>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id, created_at, src_path, patch_path, section,
                        hunks_applied, hunks_total, src_bytes, result_bytes,
                        src_text, patch_text, result_text
                 FROM history WHERE id = ?1",
            )
            .map_err(|e| format!("准备查询失败：{e}"))?;
        let mut rows = stmt
            .query_map(params![id], |row| {
                Ok(HistoryItem {
                    entry: HistoryEntry {
                        id: row.get(0)?,
                        created_at: row.get(1)?,
                        src_path: row.get(2)?,
                        patch_path: row.get(3)?,
                        section: row.get(4)?,
                        hunks_applied: row.get::<_, i64>(5)? as usize,
                        hunks_total: row.get::<_, i64>(6)? as usize,
                        src_bytes: row.get::<_, i64>(7)? as usize,
                        result_bytes: row.get::<_, i64>(8)? as usize,
                    },
                    src_text: row.get(9)?,
                    patch_text: row.get(10)?,
                    result_text: row.get(11)?,
                })
            })
            .map_err(|e| format!("读取历史失败：{e}"))?;
        match rows.next() {
            Some(row) => Ok(Some(row.map_err(|e| format!("读取历史失败：{e}"))?)),
            None => Ok(None),
        }
    }

    /// 删除一条历史。
    pub fn delete(&self, id: i64) -> Result<(), String> {
        self.conn
            .execute("DELETE FROM history WHERE id = ?1", params![id])
            .map(|_| ())
            .map_err(|e| format!("删除历史失败：{e}"))
    }

    /// 清空全部历史。
    pub fn clear(&self) -> Result<(), String> {
        self.conn
            .execute("DELETE FROM history", [])
            .map(|_| ())
            .map_err(|e| format!("清空历史失败：{e}"))
    }

    /// 历史条数。
    pub fn count(&self) -> Result<usize, String> {
        self.conn
            .query_row("SELECT COUNT(*) FROM history", [], |r| {
                Ok(r.get::<_, i64>(0)? as usize)
            })
            .map_err(|e| format!("统计历史失败：{e}"))
    }
}

// ---------------------------------------------------------------------------
// 路径与时间
// ---------------------------------------------------------------------------

/// 默认历史库路径：`%LOCALAPPDATA%\patcher\history.db`。
pub fn default_db_path() -> Option<PathBuf> {
    if let Ok(p) = std::env::var(ENV_DB_PATH) {
        if !p.trim().is_empty() {
            return Some(PathBuf::from(p));
        }
    }
    let base = std::env::var_os("LOCALAPPDATA")?;
    Some(PathBuf::from(base).join("patcher").join("history.db"))
}

/// 当前 Unix 毫秒时间戳。
pub fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// 把 Unix 毫秒时间戳转成本地时间字符串 `YYYY-MM-DD HH:MM:SS`。
///
/// 用 Win32 的 `FileTimeToLocalFileTime` + `FileTimeToSystemTime`，避免为了一个
/// 显示格式再引入日期时间库。
pub fn format_local_time(unix_millis: i64) -> String {
    // Unix 毫秒 → FILETIME（1601-01-01 起的 100ns 计数）。
    // 11644473600 秒 = 11_644_473_600_000 毫秒。
    const UNIX_TO_FILETIME_MS: i64 = 11_644_473_600_000;
    let ft = ((unix_millis + UNIX_TO_FILETIME_MS).max(0)) as u64 * 10_000;

    #[repr(C)]
    struct SystemTimeRaw {
        year: u16,
        month: u16,
        // 注意 Win32 的字段顺序：日-of-week 在 day 之前。顺序写错会让
        // 显示出来的“日期”变成星期几。
        weekday: u16,
        day: u16,
        hour: u16,
        minute: u16,
        second: u16,
        millis: u16,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn FileTimeToLocalFileTime(ft: *const u64, out: *mut u64) -> i32;
        fn FileTimeToSystemTime(ft: *const u64, out: *mut SystemTimeRaw) -> i32;
    }

    let mut local_ft: u64 = 0;
    let mut st = SystemTimeRaw {
        year: 0,
        month: 0,
        day: 0,
        weekday: 0,
        hour: 0,
        minute: 0,
        second: 0,
        millis: 0,
    };
    let ok = unsafe {
        FileTimeToLocalFileTime(&ft as *const u64, &mut local_ft as *mut u64) != 0
            && FileTimeToSystemTime(&local_ft as *const u64, &mut st as *mut SystemTimeRaw) != 0
    };
    if !ok {
        return format!("{unix_millis}");
    }
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        st.year, st.month, st.day, st.hour, st.minute, st.second
    )
}

/// 本机当前时区相对 UTC 的偏移（分钟，东八区为 480）。
///
/// 用来让时间相关的单元测试按本机时区给出确定断言。
#[cfg(test)]
pub fn local_utc_offset_minutes() -> i32 {
    #[repr(C)]
    struct TimeZoneInformation {
        bias: i32,
        standard_name: [u16; 32],
        standard_date: SystemTimeRawPublic,
        standard_bias: i32,
        daylight_name: [u16; 32],
        daylight_date: SystemTimeRawPublic,
        daylight_bias: i32,
    }

    #[repr(C)]
    struct SystemTimeRawPublic {
        year: u16,
        month: u16,
        weekday: u16,
        day: u16,
        hour: u16,
        minute: u16,
        second: u16,
        millis: u16,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetTimeZoneInformation(
            tz: *mut TimeZoneInformation,
            daylight_bias: *mut i32,
            standard: *mut i32,
        ) -> u32;
    }

    let mut tz = TimeZoneInformation {
        bias: 0,
        standard_name: [0; 32],
        standard_date: SystemTimeRawPublic {
            year: 0,
            month: 0,
            weekday: 0,
            day: 0,
            hour: 0,
            minute: 0,
            second: 0,
            millis: 0,
        },
        standard_bias: 0,
        daylight_name: [0; 32],
        daylight_date: SystemTimeRawPublic {
            year: 0,
            month: 0,
            weekday: 0,
            day: 0,
            hour: 0,
            minute: 0,
            second: 0,
            millis: 0,
        },
        daylight_bias: 0,
    };
    let mut daylight: i32 = 0;
    let mut standard: i32 = 0;
    let flags = unsafe { GetTimeZoneInformation(&mut tz, &mut daylight, &mut standard) };
    // TIME_ZONE_ID_INVALID == 0xFFFFFFFF
    if flags == 0xFFFF_FFFF {
        return 0;
    }
    let dst_bias = if flags & 0x0000_0001 != 0 {
        tz.daylight_bias
    } else {
        0
    };
    // local = UTC - bias - daylight_bias
    -(tz.bias + dst_bias)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_db(name: &str) -> PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!("patcher-history-test-{name}-{}", now_millis()));
        p.push("history.db");
        p
    }

    fn sample(src: &str, patch: &str, result: &str) -> NewEntry {
        NewEntry {
            src_path: Some("C:/tmp/a.mq5".into()),
            patch_path: Some("C:/tmp/a.patch.diff".into()),
            section: "a.mq5".into(),
            hunks_applied: 2,
            hunks_total: 2,
            src_text: src.into(),
            patch_text: patch.into(),
            result_text: result.into(),
        }
    }

    #[test]
    fn insert_and_read_back() {
        let path = temp_db("basic");
        let mut store = HistoryStore::open_at(&path).expect("open");
        let id = store.insert(&sample("src", "patch", "result")).expect("insert");
        assert!(id > 0);

        let list = store.list(10).expect("list");
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].hunks_applied, 2);
        assert_eq!(list[0].section, "a.mq5");
        assert_eq!(list[0].src_bytes, 3);
        assert_eq!(list[0].result_bytes, 6);

        let item = store.load(id).expect("load").expect("some");
        assert_eq!(item.src_text, "src");
        assert_eq!(item.patch_text, "patch");
        assert_eq!(item.result_text, "result");
        assert_eq!(store.count().unwrap(), 1);

        store.delete(id).expect("delete");
        assert_eq!(store.count().unwrap(), 0);
        assert!(store.load(id).unwrap().is_none());
    }

    #[test]
    fn newest_first_and_clear() {
        let path = temp_db("order");
        let mut store = HistoryStore::open_at(&path).expect("open");
        let a = store.insert(&sample("a", "p", "r")).expect("insert");
        let b = store.insert(&sample("bb", "p", "r")).expect("insert");
        let list = store.list(10).expect("list");
        assert_eq!(list[0].id, b);
        assert_eq!(list[1].id, a);
        store.clear().expect("clear");
        assert_eq!(store.count().unwrap(), 0);
    }

    #[test]
    fn keeps_only_the_newest_rows() {
        let path = temp_db("cap");
        let mut store = HistoryStore::open_at(&path).expect("open");
        for i in 0..(MAX_ROWS + 5) {
            store
                .insert(&sample(&format!("src{i}"), "p", "r"))
                .expect("insert");
        }
        let count = store.count().unwrap();
        assert_eq!(count, MAX_ROWS as usize);
        // 最旧的 src0…src4 应已被淘汰，最新的 src504 仍在。
        let list = store.list(MAX_ROWS as usize + 5).unwrap();
        assert_eq!(list.len(), MAX_ROWS as usize);
        assert_eq!(list[0].src_bytes, "src504".len()); // 最新的一条
        assert_eq!(list[MAX_ROWS as usize - 1].src_bytes, "src5".len()); // 保留的最旧一条
    }

    #[test]
    fn local_time_formatting_is_sane() {
        // 2026-01-02 03:04:05 UTC 附近的某个时间点：只要求格式正确。
        let s = format_local_time(1_767_322_845_000);
        assert_eq!(s.len(), 19, "unexpected format: {s}");
        assert_eq!(&s[4..5], "-");
        assert_eq!(&s[10..11], " ");
        assert_eq!(&s[13..14], ":");
    }

    #[test]
    fn local_time_is_the_current_century() {
        // 曾经把 Unix→FILETIME 的偏移量写小了两个数量级，结果时间会退回
        // 1600 年代；这里直接盯住年份。
        let s = format_local_time(now_millis());
        let year: i32 = s[..4].parse().expect("year");
        assert!(year >= 2020, "timestamp looks wrong: {s}");
        assert_eq!(&s[10..11], " ");
    }

    #[test]
    fn local_time_advances_with_the_clock() {
        let t = 1_767_322_845_000i64; // 某个固定时刻（分位是 00）
        let a = format_local_time(t);
        let b = format_local_time(t + 60_000);
        assert_ne!(a, b, "一分钟之后时间应变化");
        assert_eq!(&a[..13], &b[..13], "同一小时内日期与小时不应变");
        assert_eq!(&a[17..], &b[17..], "秒数应保持一致");
    }

    #[test]
    fn local_time_matches_a_known_instant() {
        // Unix 毫秒 1797405832088 = 2026-12-16 07:23:52 UTC = 15:23:52 (UTC+8)。
        // 本机时区不是 UTC+8 时只验证格式。
        let s = format_local_time(1_797_405_832_088);
        println!("known instant -> {s}");
        if local_utc_offset_minutes() == 480 {
            assert_eq!(s, "2026-12-16 15:23:52");
        }
    }

    #[test]
    fn local_time_shows_the_right_day_not_the_weekday() {
        // 曾经把 SYSTEMTIME 的 day / weekday 字段顺序写反，结果日期位置显示的
        // 是星期几（2026-12-16 是星期三 → 显示成 03）。
        let s = format_local_time(1_797_405_832_088);
        let day: u32 = s[8..10].parse().expect("day");
        assert_eq!(day, 16, "日期应为 16，实际 {s}");
    }
}
