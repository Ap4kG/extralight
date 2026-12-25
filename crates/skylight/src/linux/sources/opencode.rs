//! OpenCode sessions and spending, read from its local SQLite database.
//! The database is opened read-only and only the tables needed for the
//! island's status and usage figures are read.

use super::{plain, Activity, Phase, Update, Usage, OPENCODE_TOOL};
use crate::sources::{post, Event};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::ffi::CString;
use std::os::raw::{c_char, c_int, c_void};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const SQLITE_OK: c_int = 0;
const SQLITE_ROW: c_int = 100;
const SQLITE_DONE: c_int = 101;
const SQLITE_OPEN_READONLY: c_int = 0x0000_0001;
const SQLITE_INTEGER: c_int = 1;
const SQLITE_FLOAT: c_int = 2;
const SQLITE_NULL: c_int = 5;

#[repr(C)]
struct Sqlite {
    _private: [u8; 0],
}
#[repr(C)]
struct Stmt {
    _private: [u8; 0],
}

#[link(name = "sqlite3")]
extern "C" {
    fn sqlite3_open_v2(filename: *const c_char, db: *mut *mut Sqlite, flags: c_int, vfs: *const c_char) -> c_int;
    fn sqlite3_close(db: *mut Sqlite) -> c_int;
    fn sqlite3_busy_timeout(db: *mut Sqlite, ms: c_int) -> c_int;
    fn sqlite3_prepare_v2(db: *mut Sqlite, sql: *const c_char, bytes: c_int, stmt: *mut *mut Stmt, tail: *mut *const c_char) -> c_int;
    fn sqlite3_bind_int64(stmt: *mut Stmt, col: c_int, value: i64) -> c_int;
    fn sqlite3_bind_text(stmt: *mut Stmt, col: c_int, text: *const c_char, bytes: c_int, destroy: *mut c_void) -> c_int;
    fn sqlite3_step(stmt: *mut Stmt) -> c_int;
    fn sqlite3_finalize(stmt: *mut Stmt) -> c_int;
    fn sqlite3_column_count(stmt: *mut Stmt) -> c_int;
    fn sqlite3_column_type(stmt: *mut Stmt, col: c_int) -> c_int;
    fn sqlite3_column_int64(stmt: *mut Stmt, col: c_int) -> i64;
    fn sqlite3_column_double(stmt: *mut Stmt, col: c_int) -> f64;
    fn sqlite3_column_text(stmt: *mut Stmt, col: c_int) -> *const c_char;
    fn sqlite3_column_bytes(stmt: *mut Stmt, col: c_int) -> c_int;
}

enum Cell {
    Null,
    Int(i64),
    Real(f64),
    Text(String),
}

struct Row(Vec<Cell>);

impl Row {
    fn int(&self, i: usize) -> i64 {
        match self.0.get(i) {
            Some(Cell::Int(v)) => *v,
            Some(Cell::Real(v)) => *v as i64,
            Some(Cell::Text(s)) => s.parse().unwrap_or(0),
            _ => 0,
        }
    }

    fn real(&self, i: usize) -> f64 {
        match self.0.get(i) {
            Some(Cell::Int(v)) => *v as f64,
            Some(Cell::Real(v)) => *v,
            Some(Cell::Text(s)) => s.parse().unwrap_or(0.0),
            _ => 0.0,
        }
    }

    fn text(&self, i: usize) -> String {
        match self.0.get(i) {
            Some(Cell::Text(s)) => s.clone(),
            Some(Cell::Int(v)) => v.to_string(),
            Some(Cell::Real(v)) => v.to_string(),
            _ => String::new(),
        }
    }
}

enum Arg<'a> {
    Int(i64),
    Text(&'a str),
}

struct Db(*mut Sqlite);

impl Drop for Db {
    fn drop(&mut self) {
        unsafe { sqlite3_close(self.0) };
    }
}

impl Db {
    fn open(path: &Path) -> Option<Self> {
        let name = CString::new(path.to_str()?.as_bytes()).ok()?;
        let mut db = std::ptr::null_mut();
        let code = unsafe { sqlite3_open_v2(name.as_ptr(), &mut db, SQLITE_OPEN_READONLY, std::ptr::null()) };
        if code != SQLITE_OK {
            if !db.is_null() {
                unsafe { sqlite3_close(db) };
            }
            return None;
        }
        unsafe { sqlite3_busy_timeout(db, 300) };
        Some(Self(db))
    }

    fn query(&self, sql: &str, args: &[Arg]) -> Option<Vec<Row>> {
        let text = CString::new(sql).ok()?;
        let mut stmt: *mut Stmt = std::ptr::null_mut();
        let code = unsafe { sqlite3_prepare_v2(self.0, text.as_ptr(), -1, &mut stmt, std::ptr::null_mut()) };
        if code != SQLITE_OK || stmt.is_null() {
            return None;
        }
        let mut ok = true;
        for (i, arg) in args.iter().enumerate() {
            let index = (i + 1) as c_int;
            let rc = unsafe {
                match arg {
                    Arg::Int(v) => sqlite3_bind_int64(stmt, index, *v),
                    Arg::Text(s) => sqlite3_bind_text(stmt, index, s.as_ptr().cast(), s.len() as c_int, (-1isize) as *mut c_void),
                }
            };
            if rc != SQLITE_OK {
                ok = false;
            }
        }
        let mut rows = vec![];
        if ok {
            loop {
                match unsafe { sqlite3_step(stmt) } {
                    SQLITE_ROW => {
                        let count = unsafe { sqlite3_column_count(stmt) };
                        let mut cells = Vec::with_capacity(count.max(0) as usize);
                        for col in 0..count {
                            cells.push(unsafe { cell(stmt, col) });
                        }
                        rows.push(Row(cells));
                    }
                    SQLITE_DONE => break,
                    _ => {
                        ok = false;
                        break;
                    }
                }
            }
        }
        unsafe { sqlite3_finalize(stmt) };
        ok.then_some(rows)
    }
}

unsafe fn cell(stmt: *mut Stmt, col: c_int) -> Cell {
    match sqlite3_column_type(stmt, col) {
        SQLITE_NULL => Cell::Null,
        SQLITE_INTEGER => Cell::Int(sqlite3_column_int64(stmt, col)),
        SQLITE_FLOAT => Cell::Real(sqlite3_column_double(stmt, col)),
        _ => {
            let ptr = sqlite3_column_text(stmt, col);
            let len = sqlite3_column_bytes(stmt, col);
            if ptr.is_null() || len <= 0 {
                Cell::Text(String::new())
            } else {
                let bytes = std::slice::from_raw_parts(ptr.cast::<u8>(), len as usize);
                Cell::Text(String::from_utf8_lossy(bytes).into_owned())
            }
        }
    }
}

fn base(data: bool) -> Option<PathBuf> {
    if data {
        std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
    } else {
        std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
    }
}

fn db_path() -> Option<PathBuf> {
    Some(base(true)?.join("opencode").join("opencode.db"))
}

/// Whether OpenCode is installed here. No settings are changed to read its
/// database.
pub fn available() -> bool {
    if db_path().is_some_and(|p| p.is_file()) {
        return true;
    }
    if base(false).is_some_and(|p| p.join("opencode").is_dir()) {
        return true;
    }
    std::env::var_os("PATH").is_some_and(|path| {
        std::env::split_paths(&path).any(|dir| dir.join("opencode").is_file())
    })
}

const SESSIONS: &str = "\
SELECT id, directory, title, time_busy, time_idle FROM session_v2
WHERE (parent_id IS NULL OR parent_id = '') AND (time_updated >= ?1 OR time_busy > COALESCE(time_idle, 0))
ORDER BY time_updated DESC LIMIT 3";

const WAITING: &str = "\
SELECT 1 FROM session_part
WHERE session_id = ?1 AND type = 'tool'
  AND json_extract(data, '$.name') = 'question'
  AND json_extract(data, '$.state.status') IN ('pending', 'running')
LIMIT 1";

const REPLY: &str = "\
SELECT data FROM session_part
WHERE session_id = ?1 AND type = 'text' AND message_id = (
  SELECT id FROM session_message
  WHERE session_id = ?1 AND type = 'assistant'
  ORDER BY seq DESC LIMIT 1
)
ORDER BY ordinal";

const USAGE: &str = "\
SELECT
  COALESCE(SUM(CASE WHEN time_created >= ?1 THEN CAST(json_extract(data, '$.cost') AS REAL) ELSE 0 END), 0),
  COALESCE(SUM(CAST(json_extract(data, '$.cost') AS REAL)), 0),
  COALESCE(SUM(CASE WHEN time_created >= ?1 THEN
    COALESCE(CAST(json_extract(data, '$.tokens.input') AS INTEGER), 0) +
    COALESCE(CAST(json_extract(data, '$.tokens.output') AS INTEGER), 0) +
    COALESCE(CAST(json_extract(data, '$.tokens.reasoning') AS INTEGER), 0)
    ELSE 0 END), 0),
  COALESCE(SUM(
    COALESCE(CAST(json_extract(data, '$.tokens.input') AS INTEGER), 0) +
    COALESCE(CAST(json_extract(data, '$.tokens.output') AS INTEGER), 0) +
    COALESCE(CAST(json_extract(data, '$.tokens.reasoning') AS INTEGER), 0)
  ), 0)
FROM session_message
WHERE type = 'assistant' AND time_created >= ?2";

/// Local midnight and local Monday midnight, in Unix seconds.
fn bounds(now: i64) -> (i64, i64) {
    unsafe {
        let t = now as libc::time_t;
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&t, &mut tm).is_null() {
            return (now - 86_400, now - 7 * 86_400);
        }
        let since_monday = if tm.tm_wday == 0 { 6 } else { tm.tm_wday - 1 };
        let mut start: libc::tm = std::mem::zeroed();
        start.tm_year = tm.tm_year;
        start.tm_mon = tm.tm_mon;
        start.tm_mday = tm.tm_mday;
        start.tm_isdst = -1;
        let mut week = start;
        week.tm_mday -= since_monday;
        let week_start = libc::mktime(&mut week);
        let day_start = libc::mktime(&mut start);
        if day_start < 0 || week_start < 0 {
            return (now - 86_400, now - 7 * 86_400);
        }
        (day_start as i64, week_start as i64)
    }
}

fn reading(db: &Db, now: i64) -> Option<Usage> {
    let (day, week) = bounds(now);
    let rows = db.query(USAGE, &[Arg::Int(day * 1000), Arg::Int(week * 1000)])?;
    let row = rows.first()?;
    Some(Usage {
        today_cost: row.real(0),
        week_cost: row.real(1),
        today_tokens: row.int(2).max(0) as u64,
        week_tokens: row.int(3).max(0) as u64,
        at: now,
    })
}

fn last_reply(db: &Db, session: &str) -> Option<String> {
    let rows = db.query(REPLY, &[Arg::Text(session)])?;
    let mut text = String::new();
    for row in rows {
        let Ok(v) = serde_json::from_str::<Value>(&row.text(0)) else { continue };
        if let Some(part) = v.get("text").and_then(Value::as_str) {
            if !part.trim().is_empty() {
                if !text.is_empty() {
                    text.push_str("\n\n");
                }
                text.push_str(part);
            }
        }
    }
    Some(text)
}

struct Seen {
    phase: Option<Phase>,
}

fn gone(session: String) {
    post(Event::Ai(OPENCODE_TOOL, Update::Activity(Activity {
        session,
        phase: Phase::Gone,
        folder: String::new(),
        pids: vec![],
        owner: None,
        reply: None,
        mark: None,
    })));
}

/// Looks at the database once. Returns whether any session is busy.
fn poll(db: &Db, now: i64, seen: &mut HashMap<String, Seen>) -> bool {
    let recent = (now - 10 * 60) * 1000;
    let Some(rows) = db.query(SESSIONS, &[Arg::Int(recent)]) else { return false };
    let mut here = HashSet::new();
    let mut busy_any = false;
    for row in rows {
        let id = row.text(0);
        if id.is_empty() {
            continue;
        }
        here.insert(id.clone());
        let directory = row.text(1);
        let title = row.text(2);
        let folder = Path::new(&directory)
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .or_else(|| (!title.is_empty()).then_some(title.clone()))
            .unwrap_or_default();
        let busy = row.int(3) > row.int(4);
        let before = seen.get(&id).and_then(|s| s.phase);
        let asking = busy && db.query(WAITING, &[Arg::Text(&id)]).is_some_and(|r| !r.is_empty());
        let phase = if asking {
            Phase::Waiting
        } else if busy {
            Phase::Working
        } else if matches!(before, Some(Phase::Working | Phase::Waiting)) {
            Phase::Done
        } else {
            Phase::Idle
        };
        let reply = (phase == Phase::Done)
            .then(|| last_reply(db, &id))
            .flatten()
            .map(|text| plain(&text))
            .filter(|text| !text.is_empty());
        seen.insert(id.clone(), Seen { phase: Some(phase) });
        busy_any |= matches!(phase, Phase::Working | Phase::Waiting);
        post(Event::Ai(OPENCODE_TOOL, Update::Activity(Activity {
            session: id,
            phase,
            folder,
            pids: vec![],
            owner: None,
            reply,
            mark: None,
        })));
    }
    let stale: Vec<String> = seen
        .iter()
        .filter(|(id, state)| !here.contains(*id) && state.phase != Some(Phase::Gone))
        .map(|(id, _)| id.clone())
        .collect();
    for id in stale {
        seen.remove(&id);
        gone(id);
    }
    busy_any
}

/// Watches OpenCode's database for as long as the app runs. Looks now and then
/// rather than every instant, so a large database is not read for nothing.
pub fn start() {
    std::thread::spawn(|| {
        let mut seen: HashMap<String, Seen> = HashMap::new();
        let mut usage: Option<Usage> = None;
        let mut tick: u64 = 0;
        loop {
            let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
            let mut busy = false;
            if let Some(db) = db_path().and_then(|path| Db::open(&path)) {
                busy = poll(&db, now, &mut seen);
                let every = if busy { 2 } else { 6 };
                if tick % every == 0 || usage.is_none() {
                    if let Some(fresh) = reading(&db, now) {
                        let changed = usage.is_none_or(|old| {
                            (old.today_cost - fresh.today_cost).abs() > 1e-9
                                || (old.week_cost - fresh.week_cost).abs() > 1e-9
                                || old.today_tokens != fresh.today_tokens
                                || old.week_tokens != fresh.week_tokens
                        });
                        if changed || usage.is_some_and(|old| fresh.at - old.at >= 30) {
                            usage = Some(fresh);
                            post(Event::Ai(OPENCODE_TOOL, Update::Usage(fresh)));
                        }
                    }
                }
            } else {
                let stale: Vec<String> = seen.keys().cloned().collect();
                seen.clear();
                for id in stale {
                    gone(id);
                }
                usage = None;
            }
            tick = tick.wrapping_add(1);
            std::thread::sleep(Duration::from_millis(if busy { 1500 } else { 3000 }));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn figures_read_from_the_local_database() {
        let Some(path) = db_path().filter(|p| p.is_file()) else { return };
        let Some(db) = Db::open(&path) else { return };
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64;
        let (day, week) = bounds(now);
        assert!(day <= now && day > now - 2 * 86_400);
        assert!(week <= day && week >= day - 7 * 86_400);
        let usage = reading(&db, now).expect("usage");
        assert!(usage.today_cost >= 0.0 && usage.week_cost >= usage.today_cost - 1e-9);
        assert!(usage.today_tokens <= usage.week_tokens);
    }
}
