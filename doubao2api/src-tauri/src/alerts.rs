//! 续签失败告警：把需要人介入的续签失败推到 webhook，并按 key 冷却去重。
//!
//! 复用全局通知开关（`notify_enabled && notify_webhook` 非空）。未开启时不占冷却名额；
//! 名额先占后发，记账落盘 `alert_state.json`，跨重启有效。

use crate::doubao::State;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

const STATE_FILE: &str = "alert_state.json";
const CHANNEL: &str = "续签告警";

/// 临时失败（网络异常）的冷却：6 小时。
pub const COOLDOWN_MS: i64 = 6 * 3600 * 1000;
/// 会话已失效（只有重新登录能救）的冷却：24 小时。
pub const DEAD_COOLDOWN_MS: i64 = 24 * 3600 * 1000;

pub fn due(now_ms: i64, last_ms: Option<i64>, cooldown_ms: i64) -> bool {
    match last_ms {
        Some(t) if now_ms > t && now_ms - t < cooldown_ms => false,
        _ => true,
    }
}

#[derive(Serialize, Deserialize, Default)]
struct AlertState {
    #[serde(default)]
    alerts: HashMap<String, i64>,
}

fn memory() -> &'static Mutex<HashMap<String, i64>> {
    static CELL: OnceLock<Mutex<HashMap<String, i64>>> = OnceLock::new();
    CELL.get_or_init(|| Mutex::new(HashMap::new()))
}

fn state_path(dir: &Path) -> PathBuf {
    dir.join(STATE_FILE)
}

fn read_state(dir: &Path) -> AlertState {
    let Ok(text) = std::fs::read_to_string(state_path(dir)) else {
        return AlertState::default();
    };
    serde_json::from_str(&text).unwrap_or_default()
}

fn write_state(dir: &Path, st: &AlertState) -> std::io::Result<()> {
    let json = serde_json::to_string_pretty(st)?;
    crate::doubao::accounts::write_atomic(&state_path(dir), &json)
}

/// 占用一个告警名额：`true` 表示本次可以推送（并已记账）。
pub fn claim(dir: &Path, key: &str, now_ms: i64, cooldown_ms: i64) -> bool {
    let mem_last = memory()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(key)
        .copied();
    let disk_last = read_state(dir).alerts.get(key).copied();
    let last = match (mem_last, disk_last) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    };
    if !due(now_ms, last, cooldown_ms) {
        return false;
    }
    if let Ok(mut m) = memory().lock() {
        m.insert(key.to_string(), now_ms);
    }
    let mut st = read_state(dir);
    st.alerts.insert(key.to_string(), now_ms);
    if let Err(e) = write_state(dir, &st) {
        crate::logs::push(
            dir,
            crate::logs::CAT_NOTIFY,
            CHANNEL,
            &format!("告警记账落盘失败：{e}"),
            false,
        );
    }
    true
}

pub fn batch_message(headline: &str, lines: &[String], footnote: &str) -> String {
    let mut s = headline.to_string();
    for l in lines.iter().take(5) {
        s.push_str(&format!("\n· {l}"));
    }
    if lines.len() > 5 {
        s.push_str(&format!("\n…另有 {} 条", lines.len() - 5));
    }
    if !footnote.trim().is_empty() {
        s.push_str(&format!("\n{footnote}"));
    }
    s
}

/// 一轮续签扫描后的失败告警。`expired` / `errors` 是 `(账号 id, 展示名)`。
/// 只推送冷却到期（新出现或久未提醒）的账号。
pub fn notify_renew_failures(
    state: &Arc<State>,
    expired: &[(String, String)],
    errors: &[(String, String)],
) {
    let settings = state.settings.lock().unwrap().clone();
    let webhook = settings.notify_webhook.trim().to_string();
    if !settings.notify_enabled || webhook.is_empty() {
        return;
    }
    let now = chrono::Utc::now().timestamp_millis();
    let mut lines: Vec<String> = Vec::new();

    for (id, name) in expired {
        if claim(&state.dir, &format!("renew-expired:{id}"), now, DEAD_COOLDOWN_MS) {
            lines.push(format!("{name}：会话已失效，请在豆包客户端重新登录"));
        }
    }
    for (id, name) in errors {
        if claim(&state.dir, &format!("renew-error:{id}"), now, COOLDOWN_MS) {
            lines.push(format!("{name}：续签请求异常（网络或上游服务问题）"));
        }
    }
    if lines.is_empty() {
        return;
    }
    let msg = batch_message(
        &format!("续签失败 {} 个账号", lines.len()),
        &lines,
        "登录失效的账号无法自动恢复，请尽快重新登录豆包客户端。",
    );
    crate::notify::fire(&state.dir, &webhook, &msg, CHANNEL);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "doubao2api-alerts-{name}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn cooldown_window_and_clock_rollback() {
        assert!(due(1000, None, 500));
        assert!(!due(1200, Some(1000), 500));
        assert!(due(1500, Some(1000), 500));
        assert!(due(900, Some(1000), 500), "时钟回拨算到期");
    }

    #[test]
    fn claim_persists_and_blocks_duplicates() {
        let dir = tmp("claim");
        assert!(claim(&dir, "k1", 10_000, 1000));
        assert!(!claim(&dir, "k1", 10_500, 1000));
        assert!(claim(&dir, "k1", 11_500, 1000));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn batch_message_truncates_after_five_lines() {
        let lines: Vec<String> = (0..7).map(|i| format!("a{i}")).collect();
        let m = batch_message("head", &lines, "foot");
        assert!(m.contains("头") == false);
        assert!(m.contains("a4"));
        assert!(!m.contains("a5"));
        assert!(m.contains("另有 2 条"));
        assert!(m.ends_with("foot"));
    }
}
