//! 积分缓存池：所有积分读写的**唯一门面**。
//!
//! 后端唯一的池就是 [`crate::ledger::Store`]（进程内 `Mutex<Ledger>` + 落盘
//! `credit_ledger.json`）。这个模块不做第二份内存，只把「怎么读、怎么拉、怎么判新鲜」
//! 收成三条原语，让账号页、签到状态、积分简报、智能接管都走同一条路：
//!
//! - **读缓存**：[`fact`] / [`facts`] / [`snapshot`] —— 直接取池里现值，不碰网络；
//! - **要实时**：[`refresh_one`] / [`refresh_many`] —— 拉取 → 写池 → 从池读回，
//!   调用方不再自己拼 `ledger::Reading`、也不接触 `store.apply`；
//! - **判新鲜**：[`is_stale`] —— 统一 TTL（[`SNAPSHOT_TTL`]），看 `probed_at`
//!   （最近一次尝试时刻：缺失 / 空串 / 格式非法 / 超时都算过期）。

use crate::accounts::{Account, CreditSnapshot};
use crate::checkin::{self, ResourceView};
use crate::ledger::{self, Ledger, Mode, Reading};
use reqwest::Client;
use std::path::Path;
use std::time::Duration;

/// 缓存读数的新鲜度阈值：超过它就认为需要重新打一次 `ide_user_ent_usage`。
pub const SNAPSHOT_TTL: Duration = Duration::from_secs(600);

/// 批量采样时账号之间留的抖动（与旧 `fetch_samples` 里的 1200ms 一致）。
const BATCH_GAP: Duration = Duration::from_millis(1200);

/// 一次实时拉取的结果（池里的值请用 [`fact`] / [`facts`] 读回，池是唯一读来源）。
#[derive(Clone, Debug, PartialEq)]
pub struct RefreshOutcome {
    /// 本轮接口**实时读到**的有效读数（credits / unlimited / 到期 任一有值）。
    /// 用于「读到积分 → 清除账号失效标记」这类活性判断。
    pub got: bool,
    /// 本轮官方接口亲自拒绝了这张票（HTTP 401）：交由调用方判定是否判死。
    pub auth_rejected: bool,
}

/// 批量实时拉取的结果：采样时刻 + 逐账号结果 + 落盘错误（内存仍有效）。
#[derive(Clone, Debug)]
pub struct RefreshBatch {
    /// 这批读数入池所用的时刻（本地 `YYYY-MM-DD HH:MM:SS`）；简报起点条目须用同一个。
    pub at: String,
    pub outcomes: Vec<RefreshOutcome>,
    pub save_error: Option<String>,
}

/// 池里某个账号的积分事实：展示快照 + 最近一次拉取尝试时刻。
#[derive(Clone, Debug, PartialEq)]
pub struct CreditFact {
    pub snapshot: CreditSnapshot,
    /// 最近一次**尝试拉取**的时刻（成功 / 失败都推进）——新鲜度判断看它。
    pub probed_at: String,
}

fn project(led: &Ledger, id: &str) -> Option<CreditFact> {
    let a = led.accts.get(id)?;
    if a.credits_at.is_empty() && a.probed_at.is_empty() {
        return None;
    }
    let probed_at = if a.probed_at.is_empty() {
        a.credits_at.clone()
    } else {
        a.probed_at.clone()
    };
    Some(CreditFact {
        snapshot: CreditSnapshot {
            credits: a.credits.map(|c| c.round() as i64),
            unlimited: a.unlimited,
            earliest_expiry_ms: a.earliest_expiry_ms,
            fetched_at: a.credits_at.clone(),
            packages: a.packages.clone(),
        },
        probed_at,
    })
}

/// 池里某个账号的积分事实（只读缓存）；池里没有该账号的任何记录时为 `None`。
pub fn fact(dir: &Path, id: &str) -> Option<CreditFact> {
    ledger::store(dir).read(|led| project(led, id))
}

/// 批量读池（与 `ids` 一一对应，缺失项为 `None`）。
pub fn facts(dir: &Path, ids: &[String]) -> Vec<Option<CreditFact>> {
    let store = ledger::store(dir);
    store.read(|led| ids.iter().map(|id| project(led, id)).collect())
}

/// 界面口径的积分快照（等于 [`fact`] 的 `snapshot`）。
pub fn snapshot(dir: &Path, id: &str) -> Option<CreditSnapshot> {
    fact(dir, id).map(|f| f.snapshot)
}

/// 缓存读数是否过期：缺失 / 空串 / 格式非法 / 超过 [`SNAPSHOT_TTL`] 都算过期。
pub fn is_stale(fact: Option<&CreditFact>, now_ms: i64) -> bool {
    let Some(f) = fact else { return true };
    let at = if f.probed_at.is_empty() {
        f.snapshot.fetched_at.as_str()
    } else {
        f.probed_at.as_str()
    };
    if at.is_empty() {
        return true;
    }
    let Ok(t) = chrono::NaiveDateTime::parse_from_str(at, "%Y-%m-%d %H:%M:%S") else {
        return true;
    };
    let Some(t) = t.and_local_timezone(chrono::Local).single() else {
        return true;
    };
    now_ms / 1000 - t.timestamp() >= SNAPSHOT_TTL.as_secs() as i64
}

/// 这一轮 `ResourceView` 是否读到了有效读数（unlimited 账号的 `credits` 恒为 `None`）。
pub fn got(view: &ResourceView) -> bool {
    view.credits.is_some() || view.unlimited || view.earliest_expiry_ms.is_some()
}

/// 把一次 `ResourceView` 转成台账读数（含展示明细投影）。
pub fn to_reading(id: &str, view: &ResourceView) -> Reading {
    Reading {
        id: id.to_string(),
        packages: view.packages.clone(),
        credits: view.credits,
        expiry_ms: view.earliest_expiry_ms,
        unlimited: view.unlimited,
        snapshot_packages: checkin::to_credit_packages(view.packages.clone()),
    }
}

/// 实时拉一个账号的积分：拉取 → 写池（失败也只推进尝试时刻）→ 池里读回靠 [`fact`]。
pub async fn refresh_one(
    dir: &Path,
    client: &Client,
    account: &Account,
    mode: Mode,
) -> RefreshOutcome {
    let mut batch = refresh_many(dir, client, std::slice::from_ref(account), mode, false).await;
    batch.outcomes.pop().unwrap_or(RefreshOutcome {
        got: false,
        auth_rejected: false,
    })
}

/// 批量实时拉取：逐账号 `fetch_resource_view_with` → 一次性写池。
///
/// `gap = true` 时账号之间留 [`BATCH_GAP`]（批量采样走它，避免零间隔连发；
/// 接管选号补拉只有一两个账号时不额外等待）。
pub async fn refresh_many(
    dir: &Path,
    client: &Client,
    accounts: &[Account],
    mode: Mode,
    gap: bool,
) -> RefreshBatch {
    let at = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let mut readings: Vec<Reading> = Vec::with_capacity(accounts.len());
    let mut outcomes: Vec<RefreshOutcome> = Vec::with_capacity(accounts.len());
    for (i, a) in accounts.iter().enumerate() {
        if gap && i > 0 {
            tokio::time::sleep(BATCH_GAP).await;
        }
        let view = checkin::fetch_resource_view_with(client, a).await;
        readings.push(to_reading(&a.id, &view));
        outcomes.push(RefreshOutcome {
            got: got(&view),
            auth_rejected: view.auth_rejected,
        });
    }
    let save_error = ledger::store(dir)
        .apply(&readings, &at, mode)
        .err()
        .map(|e| e.to_string());
    RefreshBatch {
        at,
        outcomes,
        save_error,
    }
}

/// 一次性迁移：把旧版 `accounts.json` 里的 `credit_snapshot` 搬进缓存池。
///
/// 只在池里还没有该账号读数（`credits_at` 为空）时播种，不覆盖池里更新的读数；
/// 不碰 `pkgs` / `seeded`（首次真实观测仍按既有语义对齐基线）。返回播种条数。
pub fn migrate_legacy(dir: &Path) -> usize {
    migrate_legacy_in(ledger::store(dir), dir)
}

pub(crate) fn migrate_legacy_in(store: &ledger::Store, dir: &Path) -> usize {
    let Ok(raw) = std::fs::read_to_string(dir.join(crate::accounts::accounts_path())) else {
        return 0;
    };
    let Ok(list) = serde_json::from_str::<Vec<serde_json::Value>>(&raw) else {
        return 0;
    };
    let mut seeds: Vec<(String, CreditSnapshot)> = Vec::new();
    for item in list {
        let Some(id) = item.get("id").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) else {
            continue;
        };
        let Some(snap_val) = item.get("credit_snapshot").filter(|v| !v.is_null()) else {
            continue;
        };
        let Ok(snap) = serde_json::from_value::<CreditSnapshot>(snap_val.clone()) else {
            continue;
        };
        if snap.fetched_at.is_empty() {
            continue;
        }
        seeds.push((id.to_string(), snap));
    }
    if seeds.is_empty() {
        return 0;
    }
    let count = store
        .update(|led| {
            let mut n = 0usize;
            for (id, snap) in &seeds {
                let entry = led.accts.entry(id.clone()).or_default();
                if !entry.credits_at.is_empty() {
                    continue;
                }
                entry.credits = snap.credits.map(|c| c as f64);
                entry.earliest_expiry_ms = snap.earliest_expiry_ms;
                entry.unlimited = snap.unlimited;
                entry.packages = snap.packages.clone();
                entry.credits_at = snap.fetched_at.clone();
                entry.probed_at = snap.fetched_at.clone();
                n += 1;
            }
            n
        })
        .unwrap_or(0);
    count
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::PkgView;

    fn store_in(name: &str) -> (std::path::PathBuf, ledger::Store) {
        let dir = std::env::temp_dir().join(format!(
            "trae-credit-pool-{name}-{}",
            uuid::Uuid::new_v4()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let store = ledger::Store::open(dir.clone());
        (dir, store)
    }

    fn record(
        store: &ledger::Store,
        id: &str,
        view: &ResourceView,
        at: &str,
        mode: Mode,
    ) -> std::io::Result<Option<CreditFact>> {
        let r = to_reading(id, view);
        store.apply(std::slice::from_ref(&r), at, mode)?;
        Ok(store.read(|led| project(led, id)))
    }

    fn view(credits: f64, expiry_ms: i64) -> ResourceView {
        ResourceView {
            credits: Some(credits),
            unlimited: false,
            earliest_expiry_ms: Some(expiry_ms),
            packages: vec![
                PkgView {
                    key: "p1".into(),
                    name: "测试包".into(),
                    size: credits,
                    used: 0.0,
                    cycle_start: String::new(),
                    expiry_ms: Some(expiry_ms),
                },
                // 余量为 0 的包不进展示明细
                PkgView {
                    key: "p2".into(),
                    name: "用光的包".into(),
                    size: 10.0,
                    used: 10.0,
                    cycle_start: String::new(),
                    expiry_ms: Some(expiry_ms),
                },
            ],
            auth_rejected: false,
        }
    }

    fn fact_at(at: &str) -> CreditFact {
        CreditFact {
            snapshot: CreditSnapshot {
                credits: None,
                unlimited: false,
                earliest_expiry_ms: None,
                fetched_at: at.to_string(),
                packages: Vec::new(),
            },
            probed_at: at.to_string(),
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
        assert!(is_stale(Some(&fact_at("not-a-time")), now), "格式非法算过期");
        assert!(!is_stale(Some(&fact_at(&at(-9 * 60))), now), "9 分钟内算新鲜");
        assert!(is_stale(Some(&fact_at(&at(-11 * 60))), now), "超过 10 分钟算过期");
    }

    #[test]
    fn probed_at_drives_staleness_even_when_the_reading_is_old() {
        let now = chrono::Local::now().timestamp_millis();
        let mut f = fact_at("2000-01-01 00:00:00");
        f.probed_at = (chrono::Local::now() - chrono::Duration::seconds(60))
            .format("%Y-%m-%d %H:%M:%S")
            .to_string();
        assert!(
            !is_stale(Some(&f), now),
            "最近刚尝试过（即使读数是旧的）⇒ 10 分钟内不再重拉"
        );
    }

    #[test]
    fn to_reading_maps_all_fields_and_projects_display_packages() {
        let v = view(123.0, 1_800_000_000_000);
        let r = to_reading("acct-1", &v);
        assert_eq!(r.id, "acct-1");
        assert_eq!(r.credits, Some(123.0));
        assert_eq!(r.expiry_ms, Some(1_800_000_000_000));
        assert!(!r.unlimited);
        assert_eq!(r.packages.len(), 2, "台账输入保留全部包（含用光的）");
        assert_eq!(r.snapshot_packages.len(), 1, "展示明细只留还有余量的包");
        assert_eq!(r.snapshot_packages[0].name, "测试包");
        assert_eq!(r.snapshot_packages[0].remaining, 123);
        assert_eq!(r.snapshot_packages[0].expiry_ms, 1_800_000_000_000);
    }

    #[test]
    fn record_view_writes_pool_and_fact_reads_it_back() {
        let (_, store) = store_in("write");
        let out = record(
            &store,
            "a1",
            &view(100.0, 1_800_000_000_000),
            "2026-12-31 10:00:00",
            Mode::Normal,
        )
        .unwrap();
        let f = out.expect("写后应能从池读回");
        assert_eq!(f.snapshot.credits, Some(100));
        assert_eq!(f.snapshot.earliest_expiry_ms, Some(1_800_000_000_000));
        assert_eq!(f.snapshot.fetched_at, "2026-12-31 10:00:00");
        assert_eq!(f.snapshot.packages.len(), 1);
        assert_eq!(f.snapshot.packages[0].remaining, 100);
        assert_eq!(f.probed_at, "2026-12-31 10:00:00");
    }

    #[test]
    fn record_view_overwrites_with_latest_values() {
        let (_, store) = store_in("overwrite");
        record(
            &store,
            "a1",
            &view(100.0, 1_800_000_000_000),
            "2026-12-31 10:00:00",
            Mode::Normal,
        )
        .unwrap();
        record(
            &store,
            "a1",
            &view(80.0, 1_800_000_000_001),
            "2026-12-31 10:05:00",
            Mode::Normal,
        )
        .unwrap();
        let f = store.read(|led| project(led, "a1")).unwrap();
        assert_eq!(f.snapshot.credits, Some(80));
        assert_eq!(f.snapshot.earliest_expiry_ms, Some(1_800_000_000_001));
        assert_eq!(f.snapshot.fetched_at, "2026-12-31 10:05:00");
        assert_eq!(f.snapshot.packages[0].remaining, 80);
    }

    #[test]
    fn failed_round_keeps_the_old_snapshot_but_advances_probe_time() {
        let (_, store) = store_in("keep");
        record(
            &store,
            "a1",
            &view(100.0, 1_800_000_000_000),
            "2026-12-31 10:00:00",
            Mode::Normal,
        )
        .unwrap();
        let failed = ResourceView::default();
        let out = record(&store, "a1", &failed, "2026-12-31 10:05:00", Mode::Normal)
            .unwrap()
            .unwrap();
        assert_eq!(out.snapshot.credits, Some(100), "失败轮不得抹掉旧读数");
        assert_eq!(out.snapshot.earliest_expiry_ms, Some(1_800_000_000_000));
        assert_eq!(out.snapshot.packages.len(), 1, "展示明细也原样保留");
        assert_eq!(out.snapshot.fetched_at, "2026-12-31 10:00:00", "成功读数时刻不动");
        assert_eq!(out.probed_at, "2026-12-31 10:05:00", "尝试时刻推进");
    }

    #[test]
    fn unlimited_view_without_credits_still_lands_in_the_pool() {
        let (_, store) = store_in("unlimited");
        let v = ResourceView {
            credits: None,
            unlimited: true,
            earliest_expiry_ms: None,
            packages: Vec::new(),
            auth_rejected: false,
        };
        let f = record(&store, "a1", &v, "2026-12-31 10:00:00", Mode::Normal)
            .unwrap()
            .expect("unlimited 也是有效读数");
        assert!(f.snapshot.unlimited);
        assert_eq!(f.snapshot.credits, None);
        assert_eq!(f.snapshot.fetched_at, "2026-12-31 10:00:00");
    }

    #[test]
    fn migrate_legacy_seeds_empty_pool_and_never_overwrites_existing_reading() {
        let (dir, store) = store_in("migrate");
        let accounts = r#"[
            {"id":"a1","name":"一号","token":"t","credit_snapshot":{"credits":321,"unlimited":false,"earliest_expiry_ms":1800000000000,"fetched_at":"2026-12-30 09:00:00","packages":[{"name":"包","remaining":321,"expiry_ms":1800000000000}]}},
            {"id":"a2","name":"二号","token":"t2","credit_snapshot":{"credits":50,"unlimited":false,"earliest_expiry_ms":null,"fetched_at":"2026-12-30 09:00:00","packages":[]}}
        ]"#;
        std::fs::write(dir.join(crate::accounts::accounts_path()), accounts).unwrap();
        // a2 在池里已有更新的读数 → 迁移不得覆盖
        record(
            &store,
            "a2",
            &view(77.0, 1_800_000_000_002),
            "2026-12-31 08:00:00",
            Mode::Normal,
        )
        .unwrap();

        let n = migrate_legacy_in(&store, &dir);
        assert_eq!(n, 1, "只播种池里没有读数的 a1");

        let a1 = store.read(|led| project(led, "a1")).unwrap();
        assert_eq!(a1.snapshot.credits, Some(321));
        assert_eq!(a1.snapshot.fetched_at, "2026-12-30 09:00:00");
        assert_eq!(a1.probed_at, "2026-12-30 09:00:00");
        assert_eq!(a1.snapshot.packages.len(), 1);
        assert!(store.read(|led| !led.accts["a1"].seeded), "迁移不碰记账基线");
        assert!(store.read(|led| led.accts["a1"].pkgs.is_empty()), "迁移不碰逐包累计");

        let a2 = store.read(|led| project(led, "a2")).unwrap();
        assert_eq!(a2.snapshot.credits, Some(77), "池里已有读数不许被旧快照覆盖");

        // 幂等：再跑一遍没有可播种项
        assert_eq!(migrate_legacy_in(&store, &dir), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_refresh_on_a_never_read_account_returns_a_probe_only_fact() {
        let (_, store) = store_in("probe-only");
        record(&store, "a1", &ResourceView::default(), "2026-12-31 10:00:00", Mode::Normal)
            .unwrap();
        let f = store.read(|led| project(led, "a1")).expect("有尝试记录就可读回");
        assert_eq!(f.snapshot.credits, None);
        assert_eq!(f.snapshot.fetched_at, "", "还没成功读过");
        assert_eq!(f.probed_at, "2026-12-31 10:00:00");
        let now = chrono::Local::now().timestamp_millis();
        // 刚尝试过 ⇒ 不判定过期（避免每请求重打）；时间久远则过期
        let mut fresh = f.clone();
        fresh.probed_at = (chrono::Local::now() - chrono::Duration::seconds(60))
            .format("%Y-%m-%d %H:%M:%S")
            .to_string();
        assert!(!is_stale(Some(&fresh), now));
    }
}
