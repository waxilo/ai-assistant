//! 积分缓存池：所有积分读写的**唯一门面**。
//!
//! 后端唯一的池就是 [`crate::ledger::Store`]（进程内 `Mutex<Ledger>` + 落盘
//! `credit_ledger.json`）。这个模块不做第二份内存，只把「怎么读、怎么拉、怎么判新鲜」
//! 收成三条原语，让账号页、积分简报、智能接管都走同一条路：
//!
//! - **读缓存**：[`fact`] / [`facts`] —— 直接取池里现值，不碰网络；
//! - **要实时**：[`refresh_one`] / [`refresh_many`] —— 拉取 → 写池 → **从池读回**返回，
//!   调用方不再自己拼 `ledger::Reading`、也不接触 `store.apply`；
//! - **判新鲜**：[`is_stale`] —— 统一 TTL（[`SNAPSHOT_TTL`]）；缺失 / 空串 / 格式非法 /
//!   超时都算过期。

use crate::checkin::ResourceView;
use crate::ledger::{self, CreditFact, Mode, Reading};
use reqwest::Client;
use std::path::Path;
use std::time::Duration;

/// 缓存读数的新鲜度阈值：超过它就认为需要重新打一次 `get-user-resource`。
pub const SNAPSHOT_TTL: Duration = Duration::from_secs(600);

/// 一次实时拉取的结果（池里的值请用 [`fact`] / [`facts`] 读回，池是唯一读来源）。
#[derive(Clone, Debug)]
pub struct RefreshOutcome {
    /// 本轮接口**实时读到**的剩余积分（`None` = 本轮没读到，不代表池里的值）。
    /// 用于「读到积分 → 清除账号失效标记」这类活性判断。
    pub credits: Option<f64>,
    /// 本轮官方接口亲自拒绝了这张票（HTTP 401）：交由调用方判定是否判死。
    pub auth_rejected: bool,
}

/// 批量实时拉取的结果：逐账号结果 + 落盘错误（内存仍有效）。
#[derive(Clone, Debug)]
pub struct RefreshBatch {
    pub outcomes: Vec<RefreshOutcome>,
    pub save_error: Option<String>,
}

/// 拉取目标：账号 id、API host、当前 token。
pub struct Target {
    pub id: String,
    pub host: String,
    pub token: String,
}

/// 池里某个账号的积分事实（只读缓存）。
pub fn fact(dir: &Path, id: &str) -> Option<CreditFact> {
    ledger::store(dir).fact_of(id)
}

/// 批量读池（与 `ids` 一一对应，缺失项为 `None`）。
pub fn facts(dir: &Path, ids: &[String]) -> Vec<Option<CreditFact>> {
    let store = ledger::store(dir);
    ids.iter().map(|id| store.fact_of(id)).collect()
}

/// 缓存读数是否过期：缺失 / 空串 / 格式非法 / 超过 [`SNAPSHOT_TTL`] 都算过期。
pub fn is_stale(fact: Option<&CreditFact>, now_ms: i64) -> bool {
    let Some(fact) = fact else { return true };
    if fact.at.is_empty() {
        return true;
    }
    let Ok(t) = chrono::NaiveDateTime::parse_from_str(&fact.at, "%Y-%m-%d %H:%M:%S") else {
        return true;
    };
    let Some(t) = t.and_local_timezone(chrono::Local).single() else {
        return true;
    };
    now_ms / 1000 - t.timestamp() >= SNAPSHOT_TTL.as_secs() as i64
}

/// 把一次 `ResourceView` 转成台账读数（纯映射，四字段一一对应）。
pub fn to_reading(id: &str, view: &ResourceView) -> Reading {
    Reading {
        id: id.to_string(),
        packages: view.packages.clone(),
        credits: view.credits,
        expiry_ms: view.earliest_expiry_ms,
    }
}

/// 写入口：把一次 `ResourceView` 并入池，返回池里读回的事实。
///
/// 注意：`view.credits == None`（这一轮没读到汇总值）时由 `ledger::observe` 保留旧读数，
/// 不会把池里已有的数抹成 0 / 空。
pub fn record_view(
    dir: &Path,
    id: &str,
    view: &ResourceView,
    at: &str,
    mode: Mode,
) -> std::io::Result<Option<CreditFact>> {
    record_view_in(ledger::store(dir), id, view, at, mode)
}

pub(crate) fn record_view_in(
    store: &ledger::Store,
    id: &str,
    view: &ResourceView,
    at: &str,
    mode: Mode,
) -> std::io::Result<Option<CreditFact>> {
    let reading = to_reading(id, view);
    store.apply(std::slice::from_ref(&reading), at, mode)?;
    Ok(store.fact_of(id))
}

/// 实时拉一个账号的积分：拉取 → 写池 → 从池读回。
pub async fn refresh_one(
    dir: &Path,
    client: &Client,
    target: Target,
    mode: Mode,
) -> RefreshOutcome {
    let mut batch = refresh_many(dir, client, &[target], mode, false).await;
    batch.outcomes.pop().unwrap_or(RefreshOutcome {
        credits: None,
        auth_rejected: false,
    })
}

/// 批量实时拉取：逐账号 `fetch_resource_view` → 一次性写池 → 逐个从池读回。
///
/// `gap = true` 时账号之间留 `http::account_gap()`（批量采样 / 手动刷新走它，
/// 避免零间隔连发；接管选号补拉只有一两个账号时不额外等待）。
pub async fn refresh_many(
    dir: &Path,
    client: &Client,
    targets: &[Target],
    mode: Mode,
    gap: bool,
) -> RefreshBatch {
    let at = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let mut readings: Vec<Reading> = Vec::with_capacity(targets.len());
    let mut live: Vec<(Option<f64>, bool)> = Vec::with_capacity(targets.len());
    for (i, t) in targets.iter().enumerate() {
        if gap && i > 0 {
            crate::http::account_gap().await;
        }
        let view = crate::checkin::fetch_resource_view(client, &t.host, &t.token).await;
        readings.push(to_reading(&t.id, &view));
        live.push((view.credits, view.auth_rejected));
    }
    let save_error = ledger::store(dir).apply(&readings, &at, mode).err().map(|e| e.to_string());
    let outcomes = live
        .into_iter()
        .map(|(credits, auth_rejected)| RefreshOutcome {
            credits,
            auth_rejected,
        })
        .collect();
    RefreshBatch { outcomes, save_error }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::PkgView;

    fn store_in(name: &str) -> ledger::Store {
        let dir = std::env::temp_dir().join(format!(
            "wb-credit-pool-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        ledger::Store::open(dir)
    }

    fn view(credits: f64, expiry_ms: i64, key: &str) -> ResourceView {
        ResourceView {
            credits: Some(credits),
            earliest_expiry_ms: Some(expiry_ms),
            packages: vec![PkgView {
                key: key.to_string(),
                name: "测试包".into(),
                size: credits,
                used: 0.0,
                cycle_start: "2026-12".into(),
                expiry_ms: Some(expiry_ms),
                remaining: credits,
            }],
            auth_rejected: false,
        }
    }

    fn fact_at(at: &str) -> CreditFact {
        CreditFact {
            at: at.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn is_stale_covers_missing_empty_malformed_fresh_and_expired() {
        let now = chrono::Local::now().timestamp_millis();
        let at = |offset_secs: i64| {
            (chrono::Local::now() + chrono::Duration::seconds(offset_secs))
                .format("%Y-%m-%d %H:%M:%S")
                .to_string()
        };
        assert!(is_stale(None, now), "缺失读数算过期");
        assert!(is_stale(Some(&fact_at("")), now), "空读数时刻算过期");
        assert!(
            is_stale(Some(&fact_at("not-a-time")), now),
            "格式非法算过期"
        );
        assert!(!is_stale(Some(&fact_at(&at(-9 * 60))), now), "9 分钟内算新鲜");
        assert!(is_stale(Some(&fact_at(&at(-11 * 60))), now), "超过 10 分钟算过期");
    }

    #[test]
    fn to_reading_maps_all_four_fields() {
        let v = view(123.45, 1_800_000_000_000, "p1");
        let r = to_reading("acct-1", &v);
        assert_eq!(r.id, "acct-1");
        assert_eq!(r.credits, Some(123.45));
        assert_eq!(r.expiry_ms, Some(1_800_000_000_000));
        assert_eq!(r.packages.len(), 1);
        assert_eq!(r.packages[0].key, "p1");
    }

    #[test]
    fn record_view_writes_pool_and_fact_reads_it_back() {
        let store = store_in("write");
        let out = record_view_in(&store, "a1", &view(100.0, 1_800_000_000_000, "p1"), "2026-12-31 10:00:00", Mode::Normal).unwrap();
        assert!(out.is_some(), "写后应能从池读回");
        let f = store.fact_of("a1").expect("池里有读数");
        assert_eq!(f.credits, Some(100.0));
        assert_eq!(f.earliest_expiry_ms, Some(1_800_000_000_000));
        assert_eq!(f.at, "2026-12-31 10:00:00");
        assert_eq!(f.packages.len(), 1);
        assert_eq!(f.packages[0].remaining, 100.0);
    }

    #[test]
    fn record_view_overwrites_with_latest_values() {
        let store = store_in("overwrite");
        record_view_in(&store, "a1", &view(100.0, 1_800_000_000_000, "p1"), "2026-12-31 10:00:00", Mode::Normal).unwrap();
        record_view_in(&store, "a1", &view(80.0, 1_800_000_000_001, "p1"), "2026-12-31 10:05:00", Mode::Normal).unwrap();
        let f = store.fact_of("a1").unwrap();
        assert_eq!(f.credits, Some(80.0));
        assert_eq!(f.earliest_expiry_ms, Some(1_800_000_000_001));
        assert_eq!(f.at, "2026-12-31 10:05:00");
        assert_eq!(f.packages[0].remaining, 80.0);
    }

    #[test]
    fn record_view_with_no_credits_keeps_previous_reading() {
        let store = store_in("keep");
        record_view_in(&store, "a1", &view(100.0, 1_800_000_000_000, "p1"), "2026-12-31 10:00:00", Mode::Normal).unwrap();
        let failed = ResourceView::default(); // credits=None, packages 空
        record_view_in(&store, "a1", &failed, "2026-12-31 10:05:00", Mode::Normal).unwrap();
        let f = store.fact_of("a1").unwrap();
        assert_eq!(f.credits, Some(100.0), "失败轮不得抹掉旧读数");
        assert_eq!(f.at, "2026-12-31 10:00:00");
    }
}
