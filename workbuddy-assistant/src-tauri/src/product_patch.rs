//! product 配置层接管：新版 CLI 的端点解析里，product 配置自带的顶层 `endpoint`
//! 优先级压过 settings.json 的 env 覆盖（`overridesEndpoint=true` 时直接跳过 env）。
//! 服务端 2026-12-04 起在下发的 product 配置里加了 `endpoint` 字段，对话流量因此
//! 绕过接管端点直连官方。本模块把「端点覆盖」推进到这一层：
//!
//! - install：扫描四类 product 配置文件，把顶层 `endpoint` 改写为反代地址，
//!   原值记进备份（`product-endpoints.json`，落在本应用数据目录）；
//! - enforce：监督线程每轮心跳做 mtime/size 增量纠偏 —— 官方 config.fetch 把
//!   文件刷回去、或新会话落下新的 spill 文件，都按变化发现并重新接管；
//!   spill 目录有几百个文件，增量化的意义就在这里；
//! - restore：卸载时只还原「当前值仍是我们写的」文件，官方已另行改写的不碰。
//!
//! # 只动 endpoint，别的一律不碰
//!
//! 这些文件是桌面端/CLI 的完整 product 配置（agents、skills、marketplace…），
//! patch 与还原都必须是精确改键，绝不整份重建后顺手丢字段；不是合法 JSON 的
//! 文件（可能正在被写）静默跳过，留给下一轮心跳重试。
//!
//! # 备份里绝不存回环地址
//!
//! 换端口再接管时，文件里的旧值是上一轮我们自己写的 `http://127.0.0.1:8787`。
//! 若照记为「原值」，卸载就会把回环地址当官方值存回去 —— 断网残留。所以原值
//! 只认外部地址；来路是回环的，还原时删键（没有 endpoint ⇒ CLI 退回 env 覆盖，
//! 行为正确）。

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// 三类目录里的 product 配置统一叫这个前缀（与本地缓存实测一致）
const PRODUCT_PREFIX: &str = "acc-product-config-v3-";

/// 备份文件名（落在本应用数据目录）
const BACKUP_FILE: &str = "product-endpoints.json";

/// path → 被接管前的 endpoint 原值。None = 接管时已是回环地址（上一轮接管的
/// 残留），还原时删掉该键。
#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
pub struct Backup {
    pub entries: BTreeMap<String, Option<String>>,
}

pub fn backup_path(data_dir: &Path) -> PathBuf {
    data_dir.join(BACKUP_FILE)
}

fn load_backup(data_dir: &Path) -> Backup {
    fs::read_to_string(backup_path(data_dir))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

fn save_backup(data_dir: &Path, backup: &Backup) -> Result<(), String> {
    let body = serde_json::to_string_pretty(backup).map_err(|e| e.to_string())?;
    if let Some(parent) = backup_path(data_dir).parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    crate::netfix::write_atomic(&backup_path(data_dir), &format!("{body}\n"))
        .map_err(|e| e.to_string())
}

/// 全部 patch 目标。目录不存在就跳过；`update-endpoint.json` 是网络故障转移的
/// 端点源，同样带顶层 `endpoint`，一并纳入。
fn scan_targets(home: &Path) -> Vec<PathBuf> {
    let base = home.join(".workbuddy");
    let mut out = Vec::new();
    for dir in [
        base.join("cache"),
        base.join("cache").join("conversation-product-spill"),
        base.join("product-snapshots"),
    ] {
        if let Ok(rd) = fs::read_dir(&dir) {
            for e in rd.flatten() {
                let name = e.file_name();
                let name = name.to_string_lossy();
                if name.starts_with(PRODUCT_PREFIX) && name.ends_with(".json") {
                    out.push(e.path());
                }
            }
        }
    }
    out.push(base.join("cache").join("update-endpoint.json"));
    out.sort();
    out.dedup();
    out
}

fn is_loopback(url: &str) -> bool {
    url.starts_with("http://127.0.0.1") || url.starts_with("http://localhost")
}

/// 备份键的统一形态。Windows 上 `read_dir` 给反斜杠、调用方拼路径可能给正斜杠，
/// 备份的键必须与「谁存谁查」无关 —— 一律归一成正斜杠（Rust 的 Path 在 Windows
/// 上两种分隔符都认，还原时 `PathBuf::from(key)` 不受影响）。
fn norm_key(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

/// 对单个文件做一轮判定：
/// - `Ok(None)`：与接管无关（无 endpoint 键 / 非对象 / 非法 JSON）；
/// - `Ok(Some(None))`：endpoint 已是目标值，无需改写；
/// - `Ok(Some(Some(prev)))`：已改写为 `url`，`prev` 是改写前的值。
fn patch_file(path: &Path, url: &str) -> Result<Option<Option<String>>, String> {
    let Ok(text) = fs::read_to_string(path) else {
        return Ok(None);
    };
    let Ok(mut v) = serde_json::from_str::<Value>(&text) else {
        return Ok(None);
    };
    let Some(obj) = v.as_object_mut() else {
        return Ok(None);
    };
    let Some(cur) = obj.get("endpoint").and_then(Value::as_str) else {
        // 没有 endpoint 键 ⇒ overridesEndpoint 本来就不成立，env 覆盖仍然有效
        return Ok(None);
    };
    if cur == url {
        return Ok(Some(None));
    }
    let prev = cur.to_string();
    obj.insert("endpoint".into(), Value::String(url.to_string()));
    let out = serde_json::to_string_pretty(&v).map_err(|e| e.to_string())?;
    crate::netfix::write_atomic(path, &format!("{out}\n")).map_err(|e| e.to_string())?;
    Ok(Some(Some(prev)))
}

/// 备份里该记什么原值：外部值照记；回环地址（上一轮接管的残留）绝不记为原值，
/// 沿用已有记录，没有就 None。
fn original_for(prev: &str, known: Option<&Option<String>>) -> Option<String> {
    if is_loopback(prev) {
        known.cloned().flatten()
    } else {
        Some(prev.to_string())
    }
}

/// 监督线程持有的纠偏器：用 mtime/size 基线把每轮心跳的成本压到「stat 几百个
/// 文件」，只对真正变化的文件做解析与改写。
pub struct Patcher {
    seen: HashMap<PathBuf, (SystemTime, u64)>,
}

impl Default for Patcher {
    fn default() -> Self {
        Self::new()
    }
}

impl Patcher {
    pub fn new() -> Self {
        Self { seen: HashMap::new() }
    }

    /// 全量接管（监督线程 install 时调用）：处理所有目标并建立基线。
    /// 返回本轮实际改写的文件数。
    pub fn install(&mut self, home: &Path, url: &str, data_dir: &Path) -> usize {
        self.run(home, url, data_dir, false)
    }

    /// 增量纠偏（每轮心跳调用）：只重处理 mtime/size 变化的文件。
    /// 返回本轮实际改写的文件数。
    pub fn enforce(&mut self, home: &Path, url: &str, data_dir: &Path) -> usize {
        self.run(home, url, data_dir, true)
    }

    fn run(&mut self, home: &Path, url: &str, data_dir: &Path, incremental: bool) -> usize {
        let mut backup = load_backup(data_dir);
        let mut backup_dirty = false;
        let mut changed = 0usize;
        let mut fresh: HashMap<PathBuf, (SystemTime, u64)> = HashMap::new();

        for path in scan_targets(home) {
            let stamp = match fs::metadata(&path).map(|m| {
                (m.modified().unwrap_or(SystemTime::UNIX_EPOCH), m.len())
            }) {
                Ok(s) => s,
                Err(_) => continue,
            };
            if incremental && self.seen.get(&path) == Some(&stamp) {
                fresh.insert(path, stamp);
                continue;
            }
            match patch_file(&path, url) {
                Ok(Some(Some(prev))) => {
                    let key = norm_key(&path);
                    let orig = original_for(&prev, backup.entries.get(&key));
                    if backup.entries.get(&key) != Some(&orig) {
                        backup_dirty = true;
                    }
                    backup.entries.insert(key, orig);
                    changed += 1;
                    fresh.insert(path, stamp);
                }
                Ok(Some(None)) => {
                    // 已是目标值：备份里却没有记录 ⇒ 接住孤儿（上轮崩溃残留），补记 None
                    let key = norm_key(&path);
                    if !backup.entries.contains_key(&key) {
                        backup.entries.insert(key, None);
                        backup_dirty = true;
                    }
                    fresh.insert(path, stamp);
                }
                Ok(None) => {
                    fresh.insert(path, stamp);
                }
                Err(e) => {
                    // 不进基线：下一轮心跳 stamp 不变也会因 seen 缺失而重试
                    eprintln!("[product_patch] patch {path:?} 失败：{e}");
                }
            }
        }
        self.seen = fresh;
        if backup_dirty {
            if let Err(e) = save_backup(data_dir, &backup) {
                eprintln!("[product_patch] 备份写入失败：{e}");
            }
        }
        changed
    }
}

/// 还原（卸载/清扫时调用）：备份里每个文件，只有当前 endpoint **仍是我们写的
/// `url`** 才动手；官方已另行改写的不碰。最后删备份文件。返回还原的文件数。
pub fn restore(_home: &Path, url: &str, data_dir: &Path) -> usize {
    let backup = load_backup(data_dir);
    if backup.entries.is_empty() && !backup_path(data_dir).exists() {
        return 0;
    }
    let mut restored = 0usize;
    for (key, orig) in &backup.entries {
        let path = PathBuf::from(key);
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(mut v) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        let Some(obj) = v.as_object_mut() else {
            continue;
        };
        if obj.get("endpoint").and_then(Value::as_str) != Some(url) {
            continue;
        }
        match orig {
            Some(prev) => obj.insert("endpoint".into(), Value::String(prev.clone())),
            None => obj.remove("endpoint"),
        };
        if let Ok(out) = serde_json::to_string_pretty(&v) {
            if crate::netfix::write_atomic(&path, &format!("{out}\n")).is_ok() {
                restored += 1;
            }
        }
    }
    let _ = fs::remove_file(backup_path(data_dir));
    restored
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    fn sandbox() -> (PathBuf, PathBuf) {
        static N: AtomicU32 = AtomicU32::new(0);
        let base = std::env::temp_dir().join(format!(
            "wb-product-patch-test-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let home = base.join("home");
        let data = base.join("data");
        fs::create_dir_all(home.join(".workbuddy").join("cache").join("conversation-product-spill")).unwrap();
        fs::create_dir_all(home.join(".workbuddy").join("product-snapshots")).unwrap();
        fs::create_dir_all(&data).unwrap();
        (home, data)
    }

    /// 造一个 product 配置文件：endpoint 可选，外加一个必须原样保留的诱饵键
    fn mk(path: &Path, endpoint: Option<&str>) {
        if let Some(p) = path.parent() {
            fs::create_dir_all(p).unwrap();
        }
        let mut body = String::from("{\n  \"agents\": {\"keep\": true},\n");
        if let Some(e) = endpoint {
            body.push_str(&format!("  \"endpoint\": \"{e}\",\n"));
        }
        body.push_str("  \"applicationName\": \"WorkBuddy\"\n}");
        fs::write(path, body).unwrap();
    }

    fn read_endpoint(path: &Path) -> Option<String> {
        let v: Value = serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap();
        v.get("endpoint").and_then(Value::as_str).map(|s| s.to_string())
    }

    const OFFICIAL: &str = "https://www.workbuddy.cn";
    const URL_8787: &str = "http://127.0.0.1:8787";
    const URL_8899: &str = "http://127.0.0.1:8899";

    fn fixture(home: &Path) -> Vec<PathBuf> {
        vec![
            home.join(".workbuddy/cache/acc-product-config-v3-a.json"),
            home.join(".workbuddy/cache/conversation-product-spill/acc-product-config-v3-b.json"),
            home.join(".workbuddy/product-snapshots/acc-product-config-v3-c.json"),
            home.join(".workbuddy/cache/update-endpoint.json"),
        ]
    }

    /// 场景一：install 把四类目标全部接管，原值进备份，无 endpoint 的文件不碰，
    /// 诱饵键原样保留。
    #[test]
    fn install_patches_product_layer_and_records_originals() {
        let (home, data) = sandbox();
        let paths = fixture(&home);
        for p in &paths {
            mk(p, Some(OFFICIAL));
        }
        // 没有 endpoint 的文件：接管前后的字节必须完全一致
        let noend = home.join(".workbuddy/cache/acc-product-config-v3-noend.json");
        mk(&noend, None);
        let noend_before = fs::read_to_string(&noend).unwrap();

        let mut patcher = Patcher::new();
        let n = patcher.install(&home, URL_8787, &data);
        assert_eq!(n, 4, "四个带 endpoint 的目标都应被接管");

        for p in &paths {
            assert_eq!(read_endpoint(p).as_deref(), Some(URL_8787), "应为反代地址：{p:?}");
            let v: Value = serde_json::from_str(&fs::read_to_string(p).unwrap()).unwrap();
            assert_eq!(v["agents"]["keep"], Value::from(true), "诱饵键不能丢：{p:?}");
        }
        assert_eq!(fs::read_to_string(&noend).unwrap(), noend_before, "无 endpoint 的文件一个字节都不能动");

        let backup = load_backup(&data);
        assert_eq!(backup.entries.len(), 4, "四个原值都应进备份");
        for p in &paths {
            assert_eq!(
                backup.entries.get(&norm_key(&p)),
                Some(&Some(OFFICIAL.to_string())),
                "原值应为官方地址：{p:?}"
            );
        }

        // 幂等：再装一轮（同 url）不改写任何文件
        let n2 = patcher.install(&home, URL_8787, &data);
        assert_eq!(n2, 0, "已是目标值时不应重复改写");

        let _ = fs::remove_dir_all(home.parent().unwrap());
    }

    /// 场景二：还原逐文件回到官方原值并删备份；他人改过的不碰；未知原值删键。
    #[test]
    fn restore_returns_official_values_and_skips_foreign_edits() {
        let (home, data) = sandbox();
        let paths = fixture(&home);
        for p in &paths {
            mk(p, Some(OFFICIAL));
        }
        let mut patcher = Patcher::new();
        patcher.install(&home, URL_8787, &data);

        // 其中一个文件在我们接管后被别的程序改成了第三方地址
        let foreign = &paths[0];
        mk(foreign, Some("https://my.own.gateway"));

        let n = restore(&home, URL_8787, &data);
        assert_eq!(n, 3, "被第三方改过的文件不还原，其余 3 个还原");

        assert_eq!(read_endpoint(foreign).as_deref(), Some("https://my.own.gateway"), "他人改写的值不能被覆盖");
        for p in &paths[1..] {
            assert_eq!(read_endpoint(p).as_deref(), Some(OFFICIAL), "必须还原成官方原值：{p:?}");
        }
        assert!(!backup_path(&data).exists(), "备份必须随还原一并删除");

        // 再还原一轮：备份已删，无事可做
        assert_eq!(restore(&home, URL_8787, &data), 0);

        let _ = fs::remove_dir_all(home.parent().unwrap());
    }

    /// 场景二补充：换端口再接管时，备份原值必须是官方地址而不是上一轮我们自己
    /// 写的回环地址 —— 否则卸载会把回环地址当「原值」存回去，留下断网残留。
    #[test]
    fn port_change_keeps_official_original_not_our_own_patch() {
        let (home, data) = sandbox();
        let paths = fixture(&home);
        for p in &paths {
            mk(p, Some(OFFICIAL));
        }
        let mut patcher = Patcher::new();
        patcher.install(&home, URL_8787, &data);
        patcher.install(&home, URL_8899, &data);
        for p in &paths {
            assert_eq!(read_endpoint(p).as_deref(), Some(URL_8899));
        }
        let backup = load_backup(&data);
        for p in &paths {
            assert_eq!(
                backup.entries.get(&norm_key(&p)),
                Some(&Some(OFFICIAL.to_string())),
                "原值绝不能变成我们自己的回环地址：{p:?}"
            );
        }
        assert_eq!(restore(&home, URL_8899, &data), 4);
        for p in &paths {
            assert_eq!(read_endpoint(p).as_deref(), Some(OFFICIAL));
        }

        let _ = fs::remove_dir_all(home.parent().unwrap());
    }

    /// 场景二补充：接管时文件里已是我们端口的回环地址（上轮崩溃残留）——
    /// 备份记 None，还原时删键（无 endpoint ⇒ CLI 退回 env 覆盖，行为正确）。
    #[test]
    fn restore_removes_the_key_when_no_external_original_exists() {
        let (home, data) = sandbox();
        let p = home.join(".workbuddy/cache/acc-product-config-v3-orphan.json");
        mk(&p, Some(URL_8787));

        let mut patcher = Patcher::new();
        assert_eq!(patcher.install(&home, URL_8787, &data), 0, "已是目标值不算改写");
        let backup = load_backup(&data);
        assert_eq!(
            backup.entries.get(&norm_key(&p)),
            Some(&None),
            "孤儿回环端点要被接住并记 None"
        );

        assert_eq!(restore(&home, URL_8787, &data), 1);
        assert_eq!(read_endpoint(&p), None, "没有外部原值时应删键而不是写回回环地址");

        let _ = fs::remove_dir_all(home.parent().unwrap());
    }

    /// 场景三：官方 config.fetch 把文件刷回官方地址后，enforce 按 mtime/size
    /// 发现变化并重新接管；备份原值同步更新为最新官方值；未变化的文件零开销跳过。
    #[test]
    fn enforce_repatches_after_official_refresh_and_updates_backup() {
        let (home, data) = sandbox();
        let paths = fixture(&home);
        for p in &paths {
            mk(p, Some(OFFICIAL));
        }
        let mut patcher = Patcher::new();
        patcher.install(&home, URL_8787, &data);

        // 无变化的一轮：必须 0 改写（只 stat，不解析不改文件）
        assert_eq!(patcher.enforce(&home, URL_8787, &data), 0);

        // 官方刷回：A 变成新的官方地址（长度不同，确保 size 变化可检测），
        // B 保持我们写入的值不动
        let refreshed = &paths[0];
        mk(refreshed, Some("https://www.workbuddy.cn/refreshed"));
        let untouched = &paths[1];
        let untouched_before = fs::read_to_string(untouched).unwrap();

        let n = patcher.enforce(&home, URL_8787, &data);
        assert_eq!(n, 1, "只有被刷回的那个文件需要重新接管");

        assert_eq!(read_endpoint(refreshed).as_deref(), Some(URL_8787), "刷回后应立即重新接管");
        assert_eq!(fs::read_to_string(untouched).unwrap(), untouched_before, "未变化的文件不应被重写");

        let backup = load_backup(&data);
        assert_eq!(
            backup.entries.get(&norm_key(refreshed)),
            Some(&Some("https://www.workbuddy.cn/refreshed".to_string())),
            "备份原值要跟进到最新官方值，卸载时还原的才是官方现状"
        );

        // 卸载：还原到最新官方值
        assert_eq!(restore(&home, URL_8787, &data), 4);
        assert_eq!(read_endpoint(refreshed).as_deref(), Some("https://www.workbuddy.cn/refreshed"));

        let _ = fs::remove_dir_all(home.parent().unwrap());
    }

    /// 场景三补充：新会话落下的新 spill 文件（基线里没有的路径）也要被接住。
    #[test]
    fn enforce_picks_up_newly_created_spill_files() {
        let (home, data) = sandbox();
        let mut patcher = Patcher::new();
        patcher.install(&home, URL_8787, &data);
        assert_eq!(patcher.enforce(&home, URL_8787, &data), 0);

        let fresh = home.join(".workbuddy/cache/conversation-product-spill/acc-product-config-v3-new.json");
        mk(&fresh, Some(OFFICIAL));
        assert_eq!(patcher.enforce(&home, URL_8787, &data), 1, "新落盘的 spill 文件要被增量轮接住");
        assert_eq!(read_endpoint(&fresh).as_deref(), Some(URL_8787));
        let backup = load_backup(&data);
        assert_eq!(
            backup.entries.get(&norm_key(&fresh)),
            Some(&Some(OFFICIAL.to_string()))
        );

        let _ = fs::remove_dir_all(home.parent().unwrap());
    }

    /// 非法 JSON（正在被写的半份文件）不碰，下一轮重试。
    #[test]
    fn skips_unparsable_files_without_touching_them() {
        let (home, data) = sandbox();
        let p = home.join(".workbuddy/cache/acc-product-config-v3-broken.json");
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, "{\"endpoint\": \"https://www.work").unwrap();

        let mut patcher = Patcher::new();
        assert_eq!(patcher.install(&home, URL_8787, &data), 0);
        assert_eq!(fs::read_to_string(&p).unwrap(), "{\"endpoint\": \"https://www.work", "坏文件不能被改");
        assert!(!backup_path(&data).exists(), "没接管的文件不该进备份");

        let _ = fs::remove_dir_all(home.parent().unwrap());
    }
}
