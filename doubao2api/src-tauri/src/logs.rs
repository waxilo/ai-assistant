//! 运行日志：统一的一份日志流，落盘跨重启保留。

use chrono::Local;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

const LOG_FILE: &str = "app-logs.jsonl";
const MAX_LOGS: usize = 500;

pub const CAT_SYSTEM: &str = "system";
pub const CAT_API: &str = "api";
pub const CAT_CHECKIN: &str = "checkin";
pub const CAT_NOTIFY: &str = "notify";

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct LogEntry {
    pub at: String,
    pub at_ms: i64,
    pub category: String,
    pub account: String,
    pub message: String,
    pub success: bool,
}

#[derive(Default)]
struct Store {
    dir: Option<PathBuf>,
    entries: Vec<LogEntry>,
}

fn store() -> &'static Mutex<Store> {
    static STORE: OnceLock<Mutex<Store>> = OnceLock::new();
    STORE.get_or_init(|| Mutex::new(Store::default()))
}

fn log_path(dir: &Path) -> PathBuf {
    dir.join(LOG_FILE)
}

fn read_file(path: &Path) -> Vec<LogEntry> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(|l| serde_json::from_str::<LogEntry>(l).ok())
        .collect()
}

fn write_file(path: &Path, entries: &[LogEntry]) -> std::io::Result<()> {
    let mut buf = String::with_capacity(entries.len() * 160);
    for e in entries {
        buf.push_str(&serde_json::to_string(e).map_err(std::io::Error::other)?);
        buf.push('\n');
    }
    crate::doubao::accounts::write_atomic(path, &buf)
}

fn ensure_loaded<'a>(store: &'a mut Store, dir: &Path) -> &'a mut Vec<LogEntry> {
    if store.dir.as_deref() != Some(dir) {
        store.entries = read_file(&log_path(dir));
        store.dir = Some(dir.to_path_buf());
    }
    &mut store.entries
}

pub fn push(dir: &Path, category: &str, account: &str, message: &str, success: bool) {
    let now = Local::now();
    let entry = LogEntry {
        at: now.format("%Y-%m-%d %H:%M:%S").to_string(),
        at_ms: now.timestamp_millis(),
        category: category.to_string(),
        account: account.to_string(),
        message: message.to_string(),
        success,
    };
    let mut guard = store().lock().unwrap();
    let entries = ensure_loaded(&mut guard, dir);
    entries.push(entry);
    if entries.len() > MAX_LOGS {
        let cut = entries.len() - MAX_LOGS;
        entries.drain(0..cut);
    }
    let snapshot = entries.clone();
    drop(guard);
    let _ = write_file(&log_path(dir), &snapshot);
}

pub fn entries(dir: &Path) -> Vec<LogEntry> {
    let mut guard = store().lock().unwrap();
    let entries = ensure_loaded(&mut guard, dir);
    let mut out = entries.clone();
    out.sort_by_key(|e| std::cmp::Reverse(e.at_ms));
    out
}

pub fn clear(dir: &Path) {
    let mut guard = store().lock().unwrap();
    let entries = ensure_loaded(&mut guard, dir);
    entries.clear();
    drop(guard);
    let _ = write_file(&log_path(dir), &[]);
}
