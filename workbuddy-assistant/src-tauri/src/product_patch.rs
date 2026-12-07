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

//! # 镜像层（env 重定向，优先级 20000，压过官方 spill 的 19999）
//!
//! 5 秒心跳永远赢不了「官方刷回 → CLI 启动即读」的背靠背序列（16:15/16:27 两轮
//! 实测：文件被纠偏回来了，流量却已直连）。所以不再和官方抢同一个文件，而是换
//! 赛道：CLI 的 `EnvProductProvider`（优先级 ENV=20000）会读用户级环境变量
//! `ACC_PRODUCT_CONFIG_PATH` 指向的文件并 merge 进配置 —— 桌面端把这个变量列在
//! 会话 env 白名单里、从自己的 process.env 原样转发给每个 CLI 子进程。
//!
//! - install：把 cache 根下最新的 `acc-product-config-v3-*.json` 全文镜像到本应用
//!   数据目录（顶层 `endpoint` 钉成反代地址），再 `setx` 用户级 env 指向镜像；
//! - 心跳：镜像静默跟随官方刷新（晚几秒无所谓 —— CLI 每次会话启动重读镜像，
//!   我们的文件才是权威，官方刷回影响不到它）；
//! - uninstall/sweep：摘 env（setx 置空，桌面端对空串判 false 等效删除）+ 删镜像。
//!
//! env 与镜像文件都能活过助手进程死亡，所以 sweep 必须一并清理，否则就是
//! 「CLI 还在读镜像里的回环端点而反代已不在」的断网残留。
//!
//! 镜像源只认 **cache 根**的 `acc-product-config-v3-*.json`（桌面端 config.fetch
//! 写的全量配置）；spill/snapshots 是会话级局部覆写、`update-endpoint.json` 是
//! 故障转移端点源，拿它们当镜像源会把 20000 优先级的配置换成残缺内容，一律排除。

use notify::Watcher;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

/// 三类目录里的 product 配置统一叫这个前缀（与本地缓存实测一致）
const PRODUCT_PREFIX: &str = "acc-product-config-v3-";

/// 备份文件名（落在本应用数据目录）
const BACKUP_FILE: &str = "product-endpoints.json";

/// path → 接管前快照。旧版本只记 `endpoint`（值是字符串或 `null`），新版本把被钉过
/// 的其它入口一起记下来 —— 卸载时必须逐字还原，否则 `officialEndpoints` 会永久停在
/// 反代地址上（客户端再也回不到官方源）。
#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
pub struct Backup {
    pub entries: BTreeMap<String, BackupEntry>,
}

/// 单个文件被接管前的快照。字段语义：
/// - `None`：这一轮没接管该字段（还原时不碰）；
/// - `Some(Value::Null)`：接管了，但原本没有这个键（还原时删键）。
#[derive(Serialize, Default, Clone, Debug, PartialEq)]
pub struct BackupEntry {
    /// 顶层 `endpoint` 原值；`None` = 接管时已是回环残留（还原时删键）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    /// `officialEndpoints` 原值
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub official_endpoints: Option<Value>,
    /// `stagingEndpoint` 原值
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub staging_endpoint: Option<Value>,
    /// `productFeatures` 里被我们改过的键的原值
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine: Option<EngineBackup>,
    /// `models[]` 里被我们补过 `url` 的模型 id（还原时把这些 id 的 `url` 删掉）
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub model_urls: Vec<String>,
}

/// 对话引擎开关的原值。键不在 `keys` 里 = 接管前没有这个键（还原时删掉）。
#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
pub struct EngineBackup {
    /// 键 → 原值；键原本不存在就不出现在这里
    #[serde(default, skip_serializing_if = "serde_json::Map::is_empty")]
    pub keys: serde_json::Map<String, Value>,
}

impl<'de> Deserialize<'de> for BackupEntry {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        /// 旧格式：`null` 或 "https://..." 直接就是 endpoint 原值
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Legacy(Option<String>),
            Full(Full),
        }
        #[derive(Deserialize)]
        struct Full {
            #[serde(default)]
            endpoint: Option<String>,
            #[serde(default)]
            official_endpoints: Option<Value>,
            #[serde(default)]
            staging_endpoint: Option<Value>,
            #[serde(default)]
            engine: Option<EngineBackup>,
            #[serde(default)]
            model_urls: Vec<String>,
        }
        Ok(match Raw::deserialize(d)? {
            Raw::Legacy(endpoint) => BackupEntry { endpoint, ..Default::default() },
            Raw::Full(f) => BackupEntry {
                endpoint: f.endpoint,
                official_endpoints: f.official_endpoints,
                staging_endpoint: f.staging_endpoint,
                engine: f.engine,
                model_urls: f.model_urls,
            },
        })
    }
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

/// 三类目录里的 `acc-product-config-v3-*` 全量扫描（不含 `update-endpoint.json`）
fn scan_prefixed(home: &Path) -> Vec<PathBuf> {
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
    out.sort();
    out.dedup();
    out
}

/// 全部 patch 目标。目录不存在就跳过；`update-endpoint.json` 是网络故障转移的
/// 端点源，同样带顶层 `endpoint`，一并纳入。
fn scan_targets(home: &Path) -> Vec<PathBuf> {
    let mut out = scan_prefixed(home);
    out.push(home.join(".workbuddy").join("cache").join("update-endpoint.json"));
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

/// 对单个文件做一轮判定与改写。`known` 是备份里已有的快照（原值优先，绝不被本轮
/// 读到的「已被我们改过的值」覆盖）。
///
/// 一次要把五层入口全钉住，否则对话链路总有旁路可走（实测 5.12.3 就从
/// `officialEndpoints` 里挑地址直连；前四层全钉之后仍直连，是因为 harness 的
/// `models[].url` 优先级更高）。钉不动的字段一律**不钉**：当前值已是回环
/// 地址又没备份记录，说明原值不可知，钉下去就再也还原不了。
enum PatchOutcome {
    /// 与接管无关（无 endpoint 键 / 非对象 / 非法 JSON）
    Skip,
    /// 已是最新，无需写盘；`entry` 是从当前文件推得的快照（接住孤儿用）
    Already(BackupEntry),
    /// 已写盘，`entry` 是接管**前**的快照
    Applied(BackupEntry),
}

fn patch_file(path: &Path, url: &str, known: Option<&BackupEntry>) -> Result<PatchOutcome, String> {
    let Ok(text) = fs::read_to_string(path) else {
        return Ok(PatchOutcome::Skip);
    };
    let Ok(mut v) = serde_json::from_str::<Value>(&text) else {
        return Ok(PatchOutcome::Skip);
    };
    let Some(obj) = v.as_object_mut() else {
        return Ok(PatchOutcome::Skip);
    };
    let Some(cur) = obj.get("endpoint").and_then(Value::as_str) else {
        // 没有 endpoint 键 ⇒ overridesEndpoint 本来就不成立，env 覆盖仍然有效
        return Ok(PatchOutcome::Skip);
    };
    let cur = cur.to_string();

    // ---- 接管前快照 ----
    // 规则统一为「官方现状优先，回环残留不作数」：官方 config.fetch 把文件刷成新
    // 地址后，卸载要还原到最新官方值；而读到回环地址只可能是我们自己的残留，此时
    // 沿用已有记录（没有就记 None = 原值不可知）。
    let mut entry = known.cloned().unwrap_or_default();
    if !is_loopback(&cur) {
        entry.endpoint = Some(cur.clone());
    }

    // ---- 每个字段独立判定：已是目标就跳过，原值不可知就放弃 ----
    let mut plan_official = false;
    if let Some(cur_official) = obj.get("officialEndpoints") {
        if !pinned_single(cur_official, url) {
            if !value_is_loopback_only(cur_official) {
                entry.official_endpoints = Some(cur_official.clone());
            }
            plan_official = entry.official_endpoints.is_some();
        }
    }

    let mut plan_staging = false;
    if let Some(cur_staging) = obj.get("stagingEndpoint") {
        if cur_staging.as_str() != Some(url) {
            if !cur_staging.as_str().is_some_and(is_loopback) {
                entry.staging_endpoint = Some(cur_staging.clone());
            }
            plan_staging = entry.staging_endpoint.is_some();
        }
    }

    // `productFeatures` 只在是对象时才动：脏值（字符串/数组）重建后就回不到原样，
    // 整块缺失时也不凭空造 —— `update-endpoint.json` 这类纯端点文件不该被塞特性开关。
    let plan_engine = match obj.get("productFeatures") {
        Some(Value::Object(f)) => CONVERSATION_ENGINE_KEYS
            .iter()
            .any(|k| f.get(*k).and_then(Value::as_bool) != Some(false)),
        _ => false,
    };
    if plan_engine {
        let prev = known.and_then(|k| k.engine.as_ref());
        entry.engine = Some(EngineBackup {
            keys: engine_originals(obj.get("productFeatures"), prev),
        });
    }

    // ---- 模型层：`models[].url` ----
    // harness 的 `resolveModelBaseURL` 里 `modelConfigUrl` 是**第一优先级**，比
    // product `endpoint`、`settings.env` 都靠前；前四层已被实测证明进不了对话链路，
    // 只有这一层能改到真正发请求的基址（详见 [`model_url_of`]）。
    let (model_ids, need_model_write) = plan_model_urls(obj, url);
    for id in &model_ids {
        if !entry.model_urls.contains(id) {
            entry.model_urls.push(id.clone());
        }
    }

    if cur == url && !plan_official && !plan_staging && !plan_engine && !need_model_write {
        return Ok(PatchOutcome::Already(entry));
    }

    obj.insert("endpoint".into(), Value::String(url.to_string()));
    if plan_official {
        obj.insert("officialEndpoints".into(), Value::Array(vec![Value::String(url.to_string())]));
    }
    if plan_staging {
        obj.insert("stagingEndpoint".into(), Value::String(url.to_string()));
    }
    if plan_engine {
        force_conversation_engine_off(obj);
    }
    if need_model_write {
        apply_model_urls(obj, url);
    }
    let out = serde_json::to_string_pretty(&v).map_err(|e| e.to_string())?;
    crate::netfix::write_atomic(path, &format!("{out}\n")).map_err(|e| e.to_string())?;
    Ok(PatchOutcome::Applied(entry))
}

/// 每个引擎开关的原值：当前值仍是 `false`（我们写的）就沿用已知原值，没有就记
/// `false`（原值不可知）；当前值不是 `false`，说明官方改回来了 ⇒ 以当前值为原值；
/// 键缺失 ⇒ 不记录（还原时删键）。
fn engine_originals(pf: Option<&Value>, prev: Option<&EngineBackup>) -> serde_json::Map<String, Value> {
    let mut keys = serde_json::Map::new();
    let Some(Value::Object(f)) = pf else {
        return keys;
    };
    for key in CONVERSATION_ENGINE_KEYS {
        match f.get(key) {
            Some(v) if v.as_bool() == Some(false) => {
                let orig = prev
                    .and_then(|p| p.keys.get(key).cloned())
                    .unwrap_or(Value::Bool(false));
                keys.insert(key.to_string(), orig);
            }
            Some(v) => {
                keys.insert(key.to_string(), v.clone());
            }
            None => {}
        }
    }
    keys
}

/// 当前值是否已经是「只指向反代」的单元素数组。
fn pinned_single(v: &Value, url: &str) -> bool {
    matches!(v, Value::Array(a) if a.len() == 1 && a[0].as_str() == Some(url))
}

/// 数组里是否只剩回环地址（= 上一轮接管的残留，原值已不可知）。
fn value_is_loopback_only(v: &Value) -> bool {
    match v {
        Value::Array(a) => a.iter().all(|x| x.as_str().is_some_and(is_loopback)),
        Value::String(s) => is_loopback(s),
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// 模型层：`models[].url`
// ---------------------------------------------------------------------------

/// 我们往 `models[].url` 里写的地址。harness 拿到 `url` 后会自己拼
/// `/chat/completions`（实测日志：`Using custom URL for model …:
/// http://127.0.0.1:5680/openai/v1/chat/completions`），所以这里给到 `/v2`，
/// 最终请求正好落到反代已经在处理的 `/v2/chat/completions`。
fn model_url_of(base: &str) -> String {
    format!("{base}/v2")
}

/// 用户自建的模型：`vendor=Custom`、`custom-local:*` / `custom:*` 前缀、或标了
/// `local`。这些的地址由用户自己填，接管时必须绕开，否则等于劫持用户的自定义通道。
fn is_user_model(m: &serde_json::Map<String, Value>) -> bool {
    if m.get("vendor").and_then(Value::as_str).is_some_and(|v| v.eq_ignore_ascii_case("custom")) {
        return true;
    }
    if m.get("local").and_then(Value::as_bool) == Some(true) {
        return true;
    }
    m.get("id")
        .and_then(Value::as_str)
        .is_some_and(|id| id.starts_with("custom-local:") || id.starts_with("custom:"))
}

/// 规划模型层：返回（归我们管的模型 id，是否需要写盘）。
///
/// - 已有非空 `url` 且不是我们的地址 ⇒ 官方或用户指定，**不覆盖**、不记录；
/// - `url` 已经是我们的地址 ⇒ 说明是上一轮接管（回环地址不可能是别人的），
///   记下 id 以便还原，但不需要再写盘；
/// - 没有 `url` ⇒ 补上，需要写盘。
fn plan_model_urls(obj: &serde_json::Map<String, Value>, base: &str) -> (Vec<String>, bool) {
    let pin = model_url_of(base);
    let mut ids = Vec::new();
    let mut need_write = false;
    let Some(Value::Array(models)) = obj.get("models") else {
        // `models` 不是数组（或不存在）⇒ 这一层无从下手，交给上层其它入口
        return (ids, false);
    };
    for m in models {
        let Some(mo) = m.as_object() else { continue };
        if is_user_model(mo) {
            continue;
        }
        let Some(id) = mo.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
            continue;
        };
        match mo.get("url").and_then(Value::as_str).map(str::trim) {
            Some(u) if u == pin.as_str() => ids.push(id.to_string()),
            Some(u) if !u.is_empty() => {}
            _ => {
                ids.push(id.to_string());
                need_write = true;
            }
        }
    }
    (ids, need_write)
}

/// 把 [`plan_model_urls`] 判定要补的地址写进 `models[]`。
fn apply_model_urls(obj: &mut serde_json::Map<String, Value>, base: &str) {
    let pin = model_url_of(base);
    let (ids, need_write) = plan_model_urls(obj, base);
    if !need_write || ids.is_empty() {
        return;
    }
    let Some(Value::Array(models)) = obj.get_mut("models") else { return };
    for m in models.iter_mut() {
        let Some(mo) = m.as_object_mut() else { continue };
        let Some(id) = mo.get("id").and_then(Value::as_str) else { continue };
        if !ids.iter().any(|x| x.as_str() == id) {
            continue;
        }
        mo.insert("url".into(), Value::String(pin.clone()));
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
    /// 返回本轮实际改写的文件清单（journal 点名用）。
    pub fn install(&mut self, home: &Path, url: &str, data_dir: &Path) -> Vec<PathBuf> {
        self.run(home, url, data_dir, false)
    }

    /// 增量纠偏（每轮心跳调用）：只重处理 mtime/size 变化的文件。
    /// 返回本轮实际改写的文件清单（journal 点名用）。
    pub fn enforce(&mut self, home: &Path, url: &str, data_dir: &Path) -> Vec<PathBuf> {
        self.run(home, url, data_dir, true)
    }

    fn run(&mut self, home: &Path, url: &str, data_dir: &Path, incremental: bool) -> Vec<PathBuf> {
        let mut backup = load_backup(data_dir);
        let mut backup_dirty = false;
        let mut changed: Vec<PathBuf> = Vec::new();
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
            let key = norm_key(&path);
            let known = backup.entries.get(&key).cloned();
            match patch_file(&path, url, known.as_ref()) {
                Ok(PatchOutcome::Applied(entry)) => {
                    if backup.entries.get(&key) != Some(&entry) {
                        backup_dirty = true;
                    }
                    backup.entries.insert(key, entry);
                    changed.push(path.clone());
                    fresh.insert(path, stamp);
                }
                Ok(PatchOutcome::Already(entry)) => {
                    // 已是全钉状态：备份里没有记录 ⇒ 接住孤儿（上轮崩溃残留）
                    if !backup.entries.contains_key(&key) {
                        backup.entries.insert(key, entry);
                        backup_dirty = true;
                    }
                    fresh.insert(path, stamp);
                }
                Ok(PatchOutcome::Skip) => {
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

    /// 单文件立即接管（watcher 用）：patch + 备份 + 基线同步，与 [`Self::run`]
    /// 共用判定与备份语义。`Some(true)` = 本事件真的改写了文件；`Some(false)` =
    /// 已是全钉状态；`None` = 不该 watch 的路径 / 半份文件（留给心跳兜底）。
    pub fn patch_path(&mut self, path: &Path, url: &str, data_dir: &Path) -> Option<bool> {
        if !should_watch(path) {
            return None;
        }
        let key = norm_key(path);
        let mut backup = load_backup(data_dir);
        let known = backup.entries.get(&key).cloned();
        match patch_file(path, url, known.as_ref()) {
            Ok(PatchOutcome::Applied(entry)) => {
                backup.entries.insert(key, entry);
                save_backup(data_dir, &backup).ok()?;
                // 基线取 patch 后的 mtime/size，心跳才不会对同一文件重复解析
                if let Ok(m) = fs::metadata(path) {
                    self.seen.insert(
                        path.to_path_buf(),
                        (m.modified().unwrap_or(SystemTime::UNIX_EPOCH), m.len()),
                    );
                }
                Some(true)
            }
            Ok(PatchOutcome::Already(entry)) => {
                // 已是全钉状态：接住孤儿备份（上轮崩溃残留），并进基线防心跳重复解析
                if !backup.entries.contains_key(&key) {
                    backup.entries.insert(key, entry);
                    save_backup(data_dir, &backup).ok();
                }
                if let Ok(m) = fs::metadata(path) {
                    self.seen.insert(
                        path.to_path_buf(),
                        (m.modified().unwrap_or(SystemTime::UNIX_EPOCH), m.len()),
                    );
                }
                Some(false)
            }
            Ok(PatchOutcome::Skip) => None,
            Err(_) => None, // 半份文件（正在被写）：留给下一事件或心跳兜底
        }
    }
}

/// watcher 的路径过滤：只接 scan 面上的文件（三类目录的 acc-product-config-v3-*.json
/// 与 cache 根的 update-endpoint.json）。桌面端一次写盘会连发多个事件，全靠这里过滤。
pub fn should_watch(path: &Path) -> bool {
    let Some(name) = path.file_name().map(|n| n.to_string_lossy().into_owned()) else {
        return false;
    };
    let is_target = name == "update-endpoint.json"
        || (name.starts_with(PRODUCT_PREFIX) && name.ends_with(".json"));
    if !is_target {
        return false;
    }
    let Some(parent) = path.parent().map(|p| p.to_string_lossy().replace('\\', "/")) else {
        return false;
    };
    parent.ends_with("/.workbuddy/cache")
        || parent.ends_with("/.workbuddy/cache/conversation-product-spill")
        || parent.ends_with("/.workbuddy/product-snapshots")
}

/// watcher 守护线程：官方 config.fetch 一写盘就毫秒级再接管，不再和「CLI 启动即读」
/// 赛跑（5 秒心跳必输，桌面端还会自己给 CLI 设 ACC_PRODUCT_CONFIG_PATH 指向它刚
/// 刷的文件 —— 用户级 env 压不过它，见 17:20:32 的 CLI 诊断日志）。
///
/// 接管关闭时事件直接跳过（不读配置不写盘）；端口切换按每事件的 settings 现取。
/// 心跳 enforce 保留作漏网兜底（半份文件、watcher 建立前落盘的文件）。
pub fn spawn_watcher(home: &Path, data_dir: &Path, patcher: Arc<Mutex<Patcher>>) {
    let home = home.to_path_buf();
    let data_dir = data_dir.to_path_buf();
    std::thread::spawn(move || {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut watcher = match notify::recommended_watcher(tx) {
            Ok(w) => w,
            Err(e) => {
                eprintln!("[product_patch] watcher 建立失败（心跳兜底仍在）：{e}");
                return;
            }
        };
        let cache = home.join(".workbuddy").join("cache");
        let spill = cache.join("conversation-product-spill");
        let snapshots = home.join(".workbuddy").join("product-snapshots");
        let watch_res = watcher.watch(&cache, notify::RecursiveMode::Recursive).map(|_| {
            let _ = watcher.watch(&snapshots, notify::RecursiveMode::NonRecursive);
        });
        if let Err(e) = watch_res {
            eprintln!(
                "[product_patch] 目录监听失败（cache={:?} spill={:?} 存在性见上，心跳兜底仍在）：{e}",
                cache.exists(),
                spill.exists(),
            );
            return;
        }
        for res in rx {
            let Ok(event) = res else { continue };
            for path in event.paths {
                if !should_watch(&path) {
                    continue;
                }
                let settings = crate::accounts::load_settings(&data_dir);
                if !settings.proxy_enabled {
                    continue;
                }
                let url = crate::stealth::url_for_port(settings.proxy_port);
                let outcome = patcher
                    .lock()
                    .expect("patcher 锁中毒")
                    .patch_path(&path, &url, &data_dir);
                if let Some(true) = outcome {
                    crate::stealth::journal_append(
                        &data_dir,
                        "patch",
                        &format!(
                            "官方 product 配置刷回，已即时接管（{}）",
                            path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
                        ),
                    );
                }
            }
        }
    });
}

/// 还原（卸载/清扫时调用）：逐字段判断 —— **只还「当前值仍是我的痕迹」的字段**，
/// 官方已另行改写的字段一律不碰。最后删备份文件。返回还原的文件数。
pub fn restore(_home: &Path, url: &str, data_dir: &Path) -> usize {
    let backup = load_backup(data_dir);
    if backup.entries.is_empty() && !backup_path(data_dir).exists() {
        return 0;
    }
    let mut restored = 0usize;
    for (key, entry) in &backup.entries {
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

        let mut touched = false;
        // endpoint：只有当前仍是我们写的地址才还
        if obj.get("endpoint").and_then(Value::as_str) == Some(url) {
            match &entry.endpoint {
                Some(prev) => {
                    obj.insert("endpoint".into(), Value::String(prev.clone()));
                }
                None => {
                    obj.remove("endpoint");
                }
            }
            touched = true;
        }
        // officialEndpoints / stagingEndpoint：只有当前仍是「单元素反代」才还
        if let Some(orig) = &entry.official_endpoints {
            if obj.get("officialEndpoints").is_some_and(|v| pinned_single(v, url)) {
                match orig {
                    Value::Null => {
                        obj.remove("officialEndpoints");
                    }
                    v => {
                        obj.insert("officialEndpoints".into(), v.clone());
                    }
                }
                touched = true;
            }
        }
        if let Some(orig) = &entry.staging_endpoint {
            if obj.get("stagingEndpoint").and_then(Value::as_str) == Some(url) {
                match orig {
                    Value::Null => {
                        obj.remove("stagingEndpoint");
                    }
                    v => {
                        obj.insert("stagingEndpoint".into(), v.clone());
                    }
                }
                touched = true;
            }
        }
        // 引擎开关：只还「当前仍是 false」的键；原本没有的键直接删掉
        if let Some(eb) = &entry.engine {
            // take 出来改再放回，避免 `obj.remove("productFeatures")` 与借用打架
            if let Some(Value::Object(mut features)) = obj.remove("productFeatures") {
                for k in CONVERSATION_ENGINE_KEYS {
                    match eb.keys.get(k) {
                        Some(orig) => {
                            if features.get(k).and_then(Value::as_bool) == Some(false) {
                                features.insert(k.to_string(), orig.clone());
                            }
                        }
                        None => {
                            features.remove(k);
                        }
                    }
                }
                if !features.is_empty() {
                    obj.insert("productFeatures".into(), Value::Object(features));
                }
                touched = true;
            }
        }

        // 模型层：只删「仍是我们写的地址」的那些 `url`，官方/用户自己设的不碰
        if !entry.model_urls.is_empty() {
            let pin = model_url_of(url);
            if let Some(Value::Array(models)) = obj.get_mut("models") {
                for m in models.iter_mut() {
                    let Some(mo) = m.as_object_mut() else { continue };
                    let Some(id) = mo.get("id").and_then(Value::as_str) else { continue };
                    if !entry.model_urls.iter().any(|x| x.as_str() == id) {
                        continue;
                    }
                    if mo.get("url").and_then(Value::as_str) == Some(pin.as_str()) {
                        mo.remove("url");
                        touched = true;
                    }
                }
            }
        }

        if touched {
            if let Ok(out) = serde_json::to_string_pretty(&v) {
                if crate::netfix::write_atomic(&path, &format!("{out}\n")).is_ok() {
                    restored += 1;
                }
            }
        }
    }
    let _ = fs::remove_file(backup_path(data_dir));
    restored
}

// ---------------------------------------------------------------------------
// 镜像层（env 重定向）
// ---------------------------------------------------------------------------

/// 镜像文件名（落在本应用数据目录）
const MIRROR_FILE: &str = "product-config-override.json";

/// 用户级环境变量：CLI 的 `EnvProductProvider`（优先级 ENV=20000）读它指向的
/// 文件并 merge 进配置，压过官方 spill（19999）与 settings endpoint（6005）。
pub const ENV_PRODUCT_CONFIG_PATH: &str = "ACC_PRODUCT_CONFIG_PATH";

/// 内联配置环境变量：优先级高于 PATH，且是桌面端 bootstrap 的 `keep-existing`
/// 唯一凭据 —— 不装它，桌面端会把我们装的 PATH 顶掉（见 [`inline_v3`]）。
pub const ENV_PRODUCT_CONFIG_V3: &str = "ACC_PRODUCT_CONFIG_V3";

/// 本地对话引擎开关（5.12.3 客户端）。
///
/// 这一版把对话执行搬进了客户端内置的 agent-sdk 运行时：它自己发 HTTP，基址既
/// 不读 product `endpoint`，也不经过带 `trustedOrigins` 的网络失败转移层（实测
/// 8787 零入站、`network-failover.jsonl` 无 `chat.stream`、daemon 无
/// `/v2/chat/completions`）⇒ endpoint/文件/env 三层接管全部落空。
///
/// **注意：这两个键实测压不过远端下发值**。app.asar 里的
/// `applyConversationEngineRemoteFeatures(t,n)` 会用服务端特性覆盖本地
/// `productFeatures`，所以写 `false` 不会真的退回 CLI 引擎（实测关掉后
/// `perf-metrics-cli-pids.json` 仍是 `{"pids":[]}`，一个 CLI 子进程都没起）。
/// 保留它只是为了让磁盘上的配置与「官方意图」一致；真正生效的是
/// `models[].url`（见 [`model_url_of`]）。
pub const CONVERSATION_ENGINE_KEYS: [&str; 2] =
    ["ConversationEngine", "ProjectLocalConversationEngine"];

pub fn mirror_path(data_dir: &Path) -> PathBuf {
    data_dir.join(MIRROR_FILE)
}

/// 镜像源：cache 根下 mtime 最新的 `acc-product-config-v3-*.json`。只认全量
/// 配置（见模块注释），spill/snapshots/update-endpoint 一律不作源。
fn newest_cache_config(home: &Path) -> Option<PathBuf> {
    let cache = home.join(".workbuddy").join("cache");
    let mut best: Option<(SystemTime, PathBuf)> = None;
    if let Ok(rd) = fs::read_dir(&cache) {
        for e in rd.flatten() {
            let name = e.file_name();
            let name = name.to_string_lossy();
            if !name.starts_with(PRODUCT_PREFIX) || !name.ends_with(".json") {
                continue;
            }
            let path = e.path();
            if let Ok(m) = fs::metadata(&path) {
                let mt = m.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                if best.as_ref().map_or(true, |(t, _)| mt > *t) {
                    best = Some((mt, path));
                }
            }
        }
    }
    best.map(|(_, p)| p)
}

/// 全文镜像 + 钉住全部端点入口。源非法（半份文件）时直接报错，调用方保留旧镜像 ——
/// 宁可晚一轮，绝不把残缺配置推到 20000 优先级上。
fn mirror_write(src: &Path, dst: &Path, url: &str) -> Result<(), String> {
    let text = fs::read_to_string(src).map_err(|e| format!("读取 {src:?}：{e}"))?;
    let mut v: Value = serde_json::from_str(&text)
        .map_err(|_| format!("{src:?} 不是合法 JSON（可能正在被写），本轮跳过"))?;
    let obj = v
        .as_object_mut()
        .ok_or_else(|| format!("{src:?} 根不是 JSON 对象"))?;
    pin_endpoints(obj, url);
    force_conversation_engine_off(obj);
    // 镜像层是我们完全说了算的一份，模型地址照钉 —— 万一官方 cache 被刷回，
    // 20000 优先级的这份仍带着 `models[].url`。
    apply_model_urls(obj, url);
    let out = serde_json::to_string_pretty(&v).map_err(|e| e.to_string())?;
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    crate::netfix::write_atomic(dst, &format!("{out}\n")).map_err(|e| e.to_string())
}

/// 把配置里**所有**端点入口钉到反代地址。
///
/// 只钉顶层 `endpoint` 不够：`officialEndpoints` 是官方源列表（对话链路的优选/
/// 失败转移从这里取址），`stagingEndpoint` 是灰度源。实测 5.12.3 的对话请求仍
/// 直连 `www.workbuddy.cn`，走的就是这些旁路入口 —— 全部收成单元素数组/单值，
/// 才没有第二条出站路径。
fn pin_endpoints(obj: &mut serde_json::Map<String, Value>, url: &str) {
    // 接管开着 ⇒ endpoint 必须是反代地址；源里没有也要补上（镜像是我们说了算的层）
    obj.insert("endpoint".into(), Value::String(url.to_string()));
    obj.insert(
        "officialEndpoints".into(),
        Value::Array(vec![Value::String(url.to_string())]),
    );
    obj.insert("stagingEndpoint".into(), Value::String(url.to_string()));
}

/// 把 `productFeatures` 里的本地对话引擎开关钉成 `false`（缺失时补建）。
///
/// 只覆盖 [`CONVERSATION_ENGINE_KEYS`] 这两个键，官方其余特性开关原样保留；
/// `productFeatures` 是脏值（字符串/数组）时重建为对象 —— 宁可丢一个坏字段，
/// 也不能让整个镜像变成非法配置传到 20000 优先级上。
fn force_conversation_engine_off(obj: &mut serde_json::Map<String, Value>) {
    let slot = obj
        .entry("productFeatures")
        .or_insert_with(|| Value::Object(serde_json::Map::new()));
    if !slot.is_object() {
        *slot = Value::Object(serde_json::Map::new());
    }
    if let Some(features) = slot.as_object_mut() {
        for key in CONVERSATION_ENGINE_KEYS {
            features.insert(key.to_string(), Value::Bool(false));
        }
    }
}

/// 镜像同步器：监督线程持有，用 mtime/size 基线把例行心跳的成本压到「stat 一个
/// 文件」。返回 `Some(源路径)` 表示本轮镜像更新了（首轮 install 与官方刷回后各
/// 一次），例行无变化返回 None。
pub struct MirrorSyncer {
    seen: Option<(PathBuf, SystemTime, u64)>,
}

impl Default for MirrorSyncer {
    fn default() -> Self {
        Self::new()
    }
}

impl MirrorSyncer {
    pub fn new() -> Self {
        Self { seen: None }
    }

    pub fn sync(&mut self, home: &Path, url: &str, data_dir: &Path) -> Option<PathBuf> {
        let src = newest_cache_config(home)?;
        let stamp = match fs::metadata(&src) {
            Ok(m) => (m.modified().unwrap_or(SystemTime::UNIX_EPOCH), m.len()),
            Err(_) => return None,
        };
        if self.seen.as_ref() == Some(&(src.clone(), stamp.0, stamp.1)) {
            return None;
        }
        match mirror_write(&src, &mirror_path(data_dir), url) {
            Ok(()) => {
                self.seen = Some((src.clone(), stamp.0, stamp.1));
                Some(src)
            }
            Err(e) => {
                // 不进基线：下一轮心跳源没变也会因 seen 缺失而重试
                eprintln!("[product_patch] 镜像同步失败（保留旧镜像）：{e}");
                None
            }
        }
    }
}

/// 内联 V3 覆盖层：桌面端 bootstrap 只在 **V3 已存在**时走 `keep-existing`，
/// 否则它会生成一整份官方配置写回 V3、并把 `ACC_PRODUCT_CONFIG_PATH` 指向自己刚
/// `config.fetch` 下来的 cache 文件 —— 我们的镜像连读都读不到（18:22 实测：
/// `pathKey=ACC_PRODUCT_CONFIG_PATH` 指向官方 cache，`inlinePresent=[]`）。
///
/// 所以必须同时放一份最小 V3：既拿到 keep-existing 豁免（不再被覆盖），又把
/// 端点和两个引擎开关在最高优先级再钉一次（PATH 万一被抢也还有它兜住）。
fn inline_v3(url: &str) -> String {
    let mut features = serde_json::Map::new();
    for key in CONVERSATION_ENGINE_KEYS {
        features.insert(key.to_string(), Value::Bool(false));
    }
    let mut root = serde_json::Map::new();
    root.insert("endpoint".into(), Value::String(url.to_string()));
    root.insert("productFeatures".into(), Value::Object(features));
    Value::Object(root).to_string()
}

/// 单个用户级变量的写入（`setx` 自带 WM_SETTINGCHANGE 广播）。
#[cfg(windows)]
fn setx(key: &str, value: &str) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let out = std::process::Command::new("setx")
        .arg(key)
        .arg(value)
        // GUI 进程直接 spawn 会闪黑框；开关切换每次都装/摘，必现
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("setx {key} 启动失败：{e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(format!(
            "setx {key} 失败：{}",
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

/// 用户级 env 安装：**必须两个变量一起装**（只装 PATH 时桌面端会 generate 覆盖它）。
/// env 链是增强、文件 patch 是保底，失败只记日志不阻断接管。
#[cfg(windows)]
pub fn env_install(mirror: &Path, url: &str) -> Result<(), String> {
    setx(ENV_PRODUCT_CONFIG_PATH, &mirror.to_string_lossy())?;
    setx(ENV_PRODUCT_CONFIG_V3, &inline_v3(url))
}

/// 用户级 env 清除。置空而非删键：setx 空串同样广播，且桌面端 `!!process.env[..]`
/// 对空串判 false、CLI 侧 `if (S)` 亦 falsy，等效删除还少一次注册表操作。
#[cfg(windows)]
pub fn env_remove() -> Result<(), String> {
    setx(ENV_PRODUCT_CONFIG_PATH, "")?;
    setx(ENV_PRODUCT_CONFIG_V3, "")
}

#[cfg(not(windows))]
pub fn env_install(_mirror: &Path, _url: &str) -> Result<(), String> {
    Ok(())
}

#[cfg(not(windows))]
pub fn env_remove() -> Result<(), String> {
    Ok(())
}

/// 删镜像文件。返回删除前它是否存在（uninstall 动态据此决定要不要提一句）。
pub fn mirror_remove(data_dir: &Path) -> bool {
    fs::remove_file(mirror_path(data_dir)).is_ok()
}

/// journal 点名用：文件名列表，超过 3 个折叠成「a、b、c 等 N 个」。
pub fn summarize_paths(paths: &[PathBuf]) -> String {
    let names: Vec<String> = paths
        .iter()
        .take(3)
        .map(|p| {
            p.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| p.display().to_string())
        })
        .collect();
    if paths.len() > 3 {
        format!("{} 等 {} 个", names.join("、"), paths.len())
    } else {
        names.join("、")
    }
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

    /// 备份里该文件记的 endpoint 原值
    fn bk_endpoint(path: &Path, data: &Path) -> Option<String> {
        load_backup(data)
            .entries
            .get(&norm_key(path))
            .and_then(|e| e.endpoint.clone())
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
        assert_eq!(n.len(), 4, "四个带 endpoint 的目标都应被接管");

        for p in &paths {
            assert_eq!(read_endpoint(p).as_deref(), Some(URL_8787), "应为反代地址：{p:?}");
            let v: Value = serde_json::from_str(&fs::read_to_string(p).unwrap()).unwrap();
            assert_eq!(v["agents"]["keep"], Value::from(true), "诱饵键不能丢：{p:?}");
        }
        assert_eq!(fs::read_to_string(&noend).unwrap(), noend_before, "无 endpoint 的文件一个字节都不能动");

        let backup = load_backup(&data);
        assert_eq!(backup.entries.len(), 4, "四个原值都应进备份");
        for p in &paths {
            assert_eq!(bk_endpoint(p, &data), Some(OFFICIAL.to_string()), "原值应为官方地址：{p:?}");
        }

        // 幂等：再装一轮（同 url）不改写任何文件
        let n2 = patcher.install(&home, URL_8787, &data);
        assert_eq!(n2.len(), 0, "已是目标值时不应重复改写");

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
                bk_endpoint(p, &data),
                Some(OFFICIAL.to_string()),
                "原值绝不能变成我们自己的回环地址：{p:?}"
            );
        }
        assert_eq!(backup.entries.len(), 4);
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
        assert_eq!(patcher.install(&home, URL_8787, &data).len(), 0, "已是目标值不算改写");
        let backup = load_backup(&data);
        assert!(backup.entries.contains_key(&norm_key(&p)), "孤儿端点要被接住");
        assert_eq!(bk_endpoint(&p, &data), None, "回环残留不能记为原值");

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
        assert_eq!(patcher.enforce(&home, URL_8787, &data).len(), 0);

        // 官方刷回：A 变成新的官方地址（长度不同，确保 size 变化可检测），
        // B 保持我们写入的值不动
        let refreshed = &paths[0];
        mk(refreshed, Some("https://www.workbuddy.cn/refreshed"));
        let untouched = &paths[1];
        let untouched_before = fs::read_to_string(untouched).unwrap();

        let n = patcher.enforce(&home, URL_8787, &data);
        assert_eq!(n.len(), 1, "只有被刷回的那个文件需要重新接管");
        assert_eq!(n[0], *refreshed, "返回的清单应点名被刷回的文件");

        assert_eq!(read_endpoint(refreshed).as_deref(), Some(URL_8787), "刷回后应立即重新接管");
        assert_eq!(fs::read_to_string(untouched).unwrap(), untouched_before, "未变化的文件不应被重写");

        assert_eq!(
            bk_endpoint(refreshed, &data),
            Some("https://www.workbuddy.cn/refreshed".to_string()),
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
        assert_eq!(patcher.enforce(&home, URL_8787, &data).len(), 0);

        let fresh = home.join(".workbuddy/cache/conversation-product-spill/acc-product-config-v3-new.json");
        mk(&fresh, Some(OFFICIAL));
        let n = patcher.enforce(&home, URL_8787, &data);
        assert_eq!(n.len(), 1, "新落盘的 spill 文件要被增量轮接住");
        assert_eq!(read_endpoint(&fresh).as_deref(), Some(URL_8787));
        assert_eq!(bk_endpoint(&fresh, &data), Some(OFFICIAL.to_string()));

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
        assert_eq!(patcher.install(&home, URL_8787, &data).len(), 0);
        assert_eq!(fs::read_to_string(&p).unwrap(), "{\"endpoint\": \"https://www.work", "坏文件不能被改");
        assert!(!backup_path(&data).exists(), "没接管的文件不该进备份");

        let _ = fs::remove_dir_all(home.parent().unwrap());
    }

    // -------------------------------------------------------------------------
    // 镜像层（env 重定向）
    // -------------------------------------------------------------------------

    /// 把文件 mtime 设到固定的秒值，测试里才能稳定控制「谁更新」
    fn set_mtime(path: &Path, secs: u64) {
        let f = fs::OpenOptions::new().write(true).open(path).unwrap();
        f.set_modified(SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(secs))
            .unwrap();
    }

    /// 场景四：镜像 = cache 根最新全量配置的全文拷贝 + endpoint 钉成反代地址；
    /// spill/snapshots 里的文件即使更新也不许当源（20000 优先级上不能放残缺配置）；
    /// 源无变化时零成本跳过；官方刷回后镜像跟随。
    #[test]
    fn mirror_copies_newest_cache_config_and_forces_endpoint() {
        let (home, data) = sandbox();
        let old = home.join(".workbuddy/cache/acc-product-config-v3-1-old.json");
        let new = home.join(".workbuddy/cache/acc-product-config-v3-2-new.json");
        mk(&old, Some(OFFICIAL));
        mk(&new, Some("https://www.workbuddy.cn/newer"));
        // 会话级局部覆写 + 快照 + 故障转移端点：mtime 都比 cache 根的新
        let spill = home.join(".workbuddy/cache/conversation-product-spill/acc-product-config-v3-spill.json");
        fs::create_dir_all(spill.parent().unwrap()).unwrap();
        fs::write(&spill, "{\"endpoint\":\"https://spill.example\",\"only\":\"agent-partial\"}").unwrap();
        let snap = home.join(".workbuddy/product-snapshots/acc-product-config-v3-snap.json");
        fs::create_dir_all(snap.parent().unwrap()).unwrap();
        fs::write(&snap, "{\"endpoint\":\"https://snap.example\"}").unwrap();
        let upd = home.join(".workbuddy/cache/update-endpoint.json");
        fs::write(&upd, "{\"endpoint\":\"https://failover.example\"}").unwrap();
        set_mtime(&old, 1000);
        set_mtime(&new, 2000);
        set_mtime(&spill, 3000);
        set_mtime(&snap, 3000);
        set_mtime(&upd, 3000);

        let mut syncer = MirrorSyncer::new();
        let src = syncer.sync(&home, URL_8787, &data).expect("首轮同步应产出源");
        assert_eq!(src, new, "镜像源必须是 cache 根的全量配置，不能被 spill/snapshots/update-endpoint 抢走");

        let mp = mirror_path(&data);
        let v: Value = serde_json::from_str(&fs::read_to_string(&mp).unwrap()).unwrap();
        assert_eq!(v["endpoint"], Value::from(URL_8787), "镜像的 endpoint 必须钉成反代地址");
        assert_eq!(v["applicationName"], Value::from("WorkBuddy"), "镜像必须是源的全量拷贝");
        assert_eq!(v["agents"]["keep"], Value::from(true), "诱饵键不能丢");

        // 幂等：源无变化 → 不重写（返回 None，mtime 也不动）
        let before = fs::metadata(&mp).unwrap().modified().unwrap();
        assert_eq!(syncer.sync(&home, URL_8787, &data), None, "源无变化时不应重写镜像");
        assert_eq!(fs::metadata(&mp).unwrap().modified().unwrap(), before);

        // 官方刷回：源更新 → 镜像跟随（endpoint 仍钉在反代）
        mk(&new, Some("https://www.workbuddy.cn/refreshed"));
        let src2 = syncer.sync(&home, URL_8787, &data).expect("官方刷回后应重新镜像");
        assert_eq!(src2, new);
        let v2: Value = serde_json::from_str(&fs::read_to_string(&mp).unwrap()).unwrap();
        assert_eq!(v2["endpoint"], Value::from(URL_8787), "镜像 endpoint 恒为反代地址");
        assert_eq!(v2["applicationName"], Value::from("WorkBuddy"));

        let _ = fs::remove_dir_all(home.parent().unwrap());
    }

    /// 场景四补充：最新源是半份非法 JSON（正在被写）→ 本轮跳过、不出镜像，
    /// 官方写完整后下一轮接住。宁可晚一轮，绝不把残缺配置推到 20000 优先级上。
    #[test]
    fn mirror_keeps_old_content_when_newest_source_is_broken() {
        let (home, data) = sandbox();
        let good = home.join(".workbuddy/cache/acc-product-config-v3-good.json");
        let bad = home.join(".workbuddy/cache/acc-product-config-v3-bad.json");
        mk(&good, Some(OFFICIAL));
        fs::write(&bad, "{\"endpoint\": \"https://www.work").unwrap();
        set_mtime(&good, 1000);
        set_mtime(&bad, 2000);

        let mut syncer = MirrorSyncer::new();
        assert_eq!(syncer.sync(&home, URL_8787, &data), None, "最新源非法时应跳过本轮");
        assert!(!mirror_path(&data).exists(), "坏源不能产半份镜像");

        mk(&bad, Some("https://www.workbuddy.cn/fixed"));
        let src = syncer.sync(&home, URL_8787, &data).expect("官方写完整后应接住");
        assert_eq!(src, bad);
        let v: Value = serde_json::from_str(&fs::read_to_string(mirror_path(&data)).unwrap()).unwrap();
        assert_eq!(v["endpoint"], Value::from(URL_8787));

        let _ = fs::remove_dir_all(home.parent().unwrap());
    }

    /// 场景四补充：cache 根没有全量配置（全新机器）→ 不出镜像，env 也不该装
    /// （监督线程以 sync 返回 None 为准不装 env），文件 patch 层照常保底。
    #[test]
    fn mirror_skips_when_no_cache_config_exists() {
        let (home, data) = sandbox();
        let mut syncer = MirrorSyncer::new();
        assert_eq!(syncer.sync(&home, URL_8787, &data), None);
        assert!(!mirror_path(&data).exists());

        let _ = fs::remove_dir_all(home.parent().unwrap());
    }

    /// 场景四补充：镜像删除要真删，且二次删除无害。
    #[test]
    fn mirror_remove_deletes_file() {
        let (home, data) = sandbox();
        let mp = mirror_path(&data);
        fs::write(&mp, "{}").unwrap();
        assert!(mirror_remove(&data), "存在时应返回 true");
        assert!(!mp.exists());
        assert!(!mirror_remove(&data), "不存在时返回 false，不报错");

        let _ = fs::remove_dir_all(home.parent().unwrap());
    }

    /// 场景六（v0.1.78 方案 A）：本地对话引擎必须显式关掉。
    /// 官方只认 `!== false`（缺失也算开），所以「官方给 true」和「官方没这个键」
    /// 两种输入都要变成 false；其余特性开关一个都不能动。
    #[test]
    fn mirror_forces_conversation_engine_off_and_keeps_other_features() {
        let (home, data) = sandbox();
        let src = home.join(".workbuddy/cache/acc-product-config-v3-eng.json");
        fs::create_dir_all(src.parent().unwrap()).unwrap();
        fs::write(
            &src,
            r#"{
  "endpoint": "https://www.workbuddy.cn",
  "applicationName": "WorkBuddy",
  "productFeatures": {
    "ProjectLocalConversationEngine": true,
    "NetworkFailover": true,
    "ImageGen": true
  }
}"#,
        )
        .unwrap();

        let mut syncer = MirrorSyncer::new();
        assert!(syncer.sync(&home, URL_8787, &data).is_some());

        let v: Value =
            serde_json::from_str(&fs::read_to_string(mirror_path(&data)).unwrap()).unwrap();
        assert_eq!(v["endpoint"], Value::from(URL_8787), "endpoint 仍要钉反代");
        assert_eq!(
            v["productFeatures"]["ProjectLocalConversationEngine"],
            Value::from(false),
            "官方给 true 也必须钉成 false"
        );
        assert_eq!(
            v["productFeatures"]["ConversationEngine"],
            Value::from(false),
            "官方缺失该键也要补 false（缺失被官方判为开启）"
        );
        assert_eq!(v["productFeatures"]["NetworkFailover"], Value::from(true), "其它特性不得改动");
        assert_eq!(v["productFeatures"]["ImageGen"], Value::from(true), "其它特性不得改动");

        // 官方刷回（源换内容）→ 重新镜像后开关依然是关的，不被刷回带走
        fs::write(
            &src,
            r#"{
  "endpoint": "https://www.workbuddy.cn/refreshed",
  "productFeatures": {"ProjectLocalConversationEngine": true, "NetworkFailover": false}
}"#,
        )
        .unwrap();
        assert!(syncer.sync(&home, URL_8787, &data).is_some(), "源变了要重新镜像");
        let v2: Value =
            serde_json::from_str(&fs::read_to_string(mirror_path(&data)).unwrap()).unwrap();
        assert_eq!(v2["productFeatures"]["ProjectLocalConversationEngine"], Value::from(false));
        assert_eq!(v2["productFeatures"]["ConversationEngine"], Value::from(false));
        assert_eq!(v2["productFeatures"]["NetworkFailover"], Value::from(false), "官方新值要跟随");

        let _ = fs::remove_dir_all(home.parent().unwrap());
    }

    /// 场景七：`productFeatures` 缺失或为脏值时，镜像要能自建/修复成对象，
    /// 不能因为一个坏字段让整份镜像非法。
    #[test]
    fn mirror_creates_or_repairs_product_features_object() {
        // (a) 源里根本没有 productFeatures
        let (home, data) = sandbox();
        let src = home.join(".workbuddy/cache/acc-product-config-v3-nofeat.json");
        mk(&src, Some(OFFICIAL));
        let mut syncer = MirrorSyncer::new();
        assert!(syncer.sync(&home, URL_8787, &data).is_some());
        let v: Value =
            serde_json::from_str(&fs::read_to_string(mirror_path(&data)).unwrap()).unwrap();
        assert_eq!(v["productFeatures"]["ConversationEngine"], Value::from(false), "缺失时要建出来");
        assert_eq!(v["productFeatures"]["ProjectLocalConversationEngine"], Value::from(false));
        assert_eq!(v["agents"]["keep"], Value::from(true), "源里其它键照旧保留");
        let _ = fs::remove_dir_all(home.parent().unwrap());

        // (b) 源里 productFeatures 是脏值（字符串）
        let (home, data) = sandbox();
        let src = home.join(".workbuddy/cache/acc-product-config-v3-badfeat.json");
        fs::create_dir_all(src.parent().unwrap()).unwrap();
        fs::write(&src, r#"{"endpoint":"https://www.workbuddy.cn","productFeatures":"oops"}"#)
            .unwrap();
        let mut syncer = MirrorSyncer::new();
        assert!(syncer.sync(&home, URL_8787, &data).is_some());
        let v: Value =
            serde_json::from_str(&fs::read_to_string(mirror_path(&data)).unwrap()).unwrap();
        assert!(v["productFeatures"].is_object(), "脏值要重建成对象");
        assert_eq!(v["productFeatures"]["ProjectLocalConversationEngine"], Value::from(false));
        let _ = fs::remove_dir_all(home.parent().unwrap());
    }

    /// 场景八：端点不止 endpoint 一个入口。`officialEndpoints`（对话优选/失败转移
    /// 的官方源列表）与 `stagingEndpoint`（灰度源）都必须一起钉死，否则对话会从
    /// 这两处取到官方域 —— 实测 5.12.3 就是这么绕过去的。
    #[test]
    fn mirror_pins_every_endpoint_entry_not_just_endpoint() {
        let (home, data) = sandbox();
        let src = home.join(".workbuddy/cache/acc-product-config-v3-eps.json");
        fs::create_dir_all(src.parent().unwrap()).unwrap();
        fs::write(
            &src,
            r#"{
  "endpoint": "https://www.workbuddy.cn",
  "officialEndpoints": ["https://www.workbuddy.cn", "https://copilot.tencent.com", "https://wb.tencentbuddy.com"],
  "stagingEndpoint": "https://staging.workbuddy.cn",
  "applicationName": "WorkBuddy"
}"#,
        )
        .unwrap();

        let mut syncer = MirrorSyncer::new();
        assert!(syncer.sync(&home, URL_8787, &data).is_some());

        let v: Value =
            serde_json::from_str(&fs::read_to_string(mirror_path(&data)).unwrap()).unwrap();
        assert_eq!(v["endpoint"], Value::from(URL_8787), "endpoint 要钉");
        assert_eq!(
            v["officialEndpoints"],
            Value::Array(vec![Value::from(URL_8787)]),
            "官方源列表必须收成只剩反代，否则对话仍从官方域取址"
        );
        assert_eq!(v["stagingEndpoint"], Value::from(URL_8787), "灰度源同样要钉");
        assert_eq!(v["applicationName"], Value::from("WorkBuddy"), "其余字段照旧");

        let _ = fs::remove_dir_all(home.parent().unwrap());
    }

    /// 场景八补充：源里没有这两处字段时也要补出来（镜像是我们说了算的层）。
    #[test]
    fn mirror_adds_missing_endpoint_entries() {
        let (home, data) = sandbox();
        let src = home.join(".workbuddy/cache/acc-product-config-v3-noeps.json");
        mk(&src, Some(OFFICIAL)); // 只有 endpoint，没有 officialEndpoints/stagingEndpoint

        let mut syncer = MirrorSyncer::new();
        assert!(syncer.sync(&home, URL_8787, &data).is_some());
        let v: Value =
            serde_json::from_str(&fs::read_to_string(mirror_path(&data)).unwrap()).unwrap();
        assert_eq!(v["officialEndpoints"], Value::Array(vec![Value::from(URL_8787)]));
        assert_eq!(v["stagingEndpoint"], Value::from(URL_8787));

        let _ = fs::remove_dir_all(home.parent().unwrap());
    }

    /// 场景九：内联 V3 覆盖层的内容与体积。它要同时干三件事 —— 触发桌面端
    /// `keep-existing`、钉住 endpoint、钉住两个引擎开关；且必须足够小（环境变量
    /// 单值有长度上限，全量配置 400KB 塞不进去）。
    #[test]
    fn inline_v3_carries_endpoint_and_engine_switches_compactly() {
        let s = inline_v3(URL_8787);
        let v: Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["endpoint"], Value::from(URL_8787));
        assert_eq!(v["productFeatures"]["ConversationEngine"], Value::from(false));
        assert_eq!(v["productFeatures"]["ProjectLocalConversationEngine"], Value::from(false));
        assert!(s.len() < 200, "内联配置必须紧凑，实际 {} 字符", s.len());
    }

    /// journal 点名折叠：≤3 个全列，>3 个折叠成「… 等 N 个」。
    #[test]
    fn summarize_paths_folds_long_lists() {
        let mkp = |n: &str| PathBuf::from(n);
        assert_eq!(summarize_paths(&[mkp("a.json")]), "a.json");
        assert_eq!(summarize_paths(&[mkp("a.json"), mkp("b.json"), mkp("c.json")]), "a.json、b.json、c.json");
        assert_eq!(
            summarize_paths(&[mkp("a.json"), mkp("b.json"), mkp("c.json"), mkp("d.json")]),
            "a.json、b.json、c.json 等 4 个"
        );
    }

    // -------------------------------------------------------------------------
    // watcher（事件驱动毫秒级接管）
    // -------------------------------------------------------------------------

    /// 场景五：should_watch 只放行 scan 面上的文件 —— 三类目录的
    /// acc-product-config-v3-*.json 与 cache 根的 update-endpoint.json；
    /// 无关文件、错误位置、非 json 一律拒绝。
    #[test]
    fn should_watch_filters_to_scan_surface() {
        let home = PathBuf::from("C:/h");
        let ok = [
            home.join(".workbuddy/cache/acc-product-config-v3-a.json"),
            home.join(".workbuddy/cache/conversation-product-spill/acc-product-config-v3-b.json"),
            home.join(".workbuddy/product-snapshots/acc-product-config-v3-c.json"),
            home.join(".workbuddy/cache/update-endpoint.json"),
        ];
        for p in &ok {
            assert!(should_watch(p), "应放行：{p:?}");
        }
        let no = [
            home.join(".workbuddy/cache/other.json"),
            home.join(".workbuddy/cache/acc-product-config-v2-x.json"),
            home.join(".workbuddy/cache/acc-product-config-v3-x.txt"),
            home.join(".workbuddy/cache/update-endpoint.json.bak"),
            home.join(".workbuddy/elsewhere/acc-product-config-v3-x.json"),
            home.join("acc-product-config-v3-root.json"),
        ];
        for p in &no {
            assert!(!should_watch(p), "应拒绝：{p:?}");
        }
        // Windows 反斜杠路径同样要认（read_dir/notify 给的是反斜杠）
        assert!(should_watch(Path::new("C:\\h\\.workbuddy\\cache\\acc-product-config-v3-a.json")));
    }

    /// 场景五补充：patch_path 单文件接管 = 文件改写 + 备份进原值 + 基线进 seen
    /// （基线取 patch 后的 mtime，紧跟的一次 enforce 不重复解析、不重复改写）。
    #[test]
    fn patch_path_patches_backups_and_baselines() {
        let (home, data) = sandbox();
        let p = home.join(".workbuddy/cache/acc-product-config-v3-hot.json");
        mk(&p, Some(OFFICIAL));

        let mut patcher = Patcher::new();
        let out = patcher.patch_path(&p, URL_8787, &data);
        assert_eq!(out, Some(true), "应实际改写");
        assert_eq!(read_endpoint(&p).as_deref(), Some(URL_8787));
        assert_eq!(bk_endpoint(&p, &data), Some(OFFICIAL.to_string()), "原值要进备份");

        // 已是目标值：不再改写（Some(false)），孤儿备份补记
        let out2 = patcher.patch_path(&p, URL_8787, &data);
        assert_eq!(out2, Some(false), "已是目标值不应重复改写");

        // 基线已同步：紧跟的 enforce 对这个文件零改写
        assert_eq!(patcher.enforce(&home, URL_8787, &data).len(), 0);

        // 无关路径直接拒绝
        assert_eq!(patcher.patch_path(&home.join(".workbuddy/cache/other.json"), URL_8787, &data), None);
        assert_eq!(read_endpoint(&p).as_deref(), Some(URL_8787), "拒绝的路径不能误伤别的文件");

        let _ = fs::remove_dir_all(home.parent().unwrap());
    }

    /// 场景五补充：watcher 接管过 + 官方又刷回 → 心跳兜底仍按 mtime 变化接住
    /// （两套通道共用同一份基线与备份，不互相打架）。
    #[test]
    fn watcher_and_heartbeat_share_baseline_and_backup() {
        let (home, data) = sandbox();
        let p = home.join(".workbuddy/cache/acc-product-config-v3-hot.json");
        mk(&p, Some(OFFICIAL));

        let mut patcher = Patcher::new();
        assert_eq!(patcher.patch_path(&p, URL_8787, &data), Some(true));

        // 官方刷回新地址（模拟桌面端 config.fetch）
        mk(&p, Some("https://www.workbuddy.cn/again"));
        let changed = patcher.enforce(&home, URL_8787, &data);
        assert_eq!(changed.len(), 1, "watcher 失手时心跳兜底要接住");
        assert_eq!(read_endpoint(&p).as_deref(), Some(URL_8787));

        assert_eq!(
            bk_endpoint(&p, &data),
            Some("https://www.workbuddy.cn/again".to_string()),
            "备份原值要跟进到最新官方值"
        );

        let _ = fs::remove_dir_all(home.parent().unwrap());
    }

    // -----------------------------------------------------------------------
    // 四层入口全钉（v0.1.78）：endpoint / officialEndpoints / stagingEndpoint /
    // productFeatures 引擎开关。只钉 endpoint 时对话仍有旁路（实测 5.12.3）。
    // -----------------------------------------------------------------------

    /// 官方 5.12.3 配置的真实形态：多源 officialEndpoints + 灰度源 + 特性开关
    fn mk_full(path: &Path) {
        let body = r#"{
  "agents": {"keep": true},
  "endpoint": "https://www.workbuddy.cn",
  "stagingEndpoint": "https://staging.workbuddy.cn",
  "officialEndpoints": ["https://www.workbuddy.cn", "https://copilot.tencent.com"],
  "productFeatures": {
    "ConversationEngine": true,
    "ProjectLocalConversationEngine": true,
    "OtherFeature": true
  }
}"#;
        if let Some(p) = path.parent() {
            fs::create_dir_all(p).unwrap();
        }
        fs::write(path, body).unwrap();
    }

    fn read_json(path: &Path) -> Value {
        serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
    }

    fn bk_entry(path: &Path, data: &Path) -> BackupEntry {
        load_backup(data)
            .entries
            .get(&norm_key(path))
            .cloned()
            .expect("备份里应有该文件")
    }

    const OFFICIAL_LIST: [&str; 2] = ["https://www.workbuddy.cn", "https://copilot.tencent.com"];

    /// 场景七：官方全字段配置一轮钉死四层入口，原值逐字段进备份，再装一次幂等。
    #[test]
    fn patch_pins_official_endpoints_staging_and_engine_switches() {
        let (home, data) = sandbox();
        let p = home.join(".workbuddy/cache/acc-product-config-v3-full.json");
        mk_full(&p);

        let mut patcher = Patcher::new();
        assert_eq!(patcher.install(&home, URL_8787, &data).len(), 1, "应改写这一个文件");

        let v = read_json(&p);
        assert_eq!(v["endpoint"], Value::from(URL_8787));
        assert_eq!(v["officialEndpoints"], serde_json::json!([URL_8787]), "多源要收成单元素");
        assert_eq!(v["stagingEndpoint"], Value::from(URL_8787));
        assert_eq!(v["productFeatures"]["ConversationEngine"], Value::from(false));
        assert_eq!(v["productFeatures"]["ProjectLocalConversationEngine"], Value::from(false));
        assert_eq!(v["productFeatures"]["OtherFeature"], Value::from(true), "官方其它特性不能动");
        assert_eq!(v["agents"]["keep"], Value::from(true), "诱饵键不能丢");

        let e = bk_entry(&p, &data);
        assert_eq!(e.endpoint.as_deref(), Some(OFFICIAL));
        assert_eq!(
            e.official_endpoints,
            Some(serde_json::json!(OFFICIAL_LIST)),
            "官方源列表原值必须记下来，否则卸载还原不回去"
        );
        assert_eq!(e.staging_endpoint, Some(Value::from("https://staging.workbuddy.cn")));
        let eng = e.engine.expect("引擎开关原值要进备份");
        assert_eq!(eng.keys.get("ConversationEngine"), Some(&Value::from(true)));
        assert_eq!(eng.keys.get("ProjectLocalConversationEngine"), Some(&Value::from(true)));

        assert_eq!(patcher.install(&home, URL_8787, &data).len(), 0, "全钉状态不应重复改写");

        let _ = fs::remove_dir_all(home.parent().unwrap());
    }

    /// 场景八：卸载逐字段还原 —— 反序列化后的 JSON 必须与接管前完全相等。
    #[test]
    fn restore_round_trips_every_pinned_field() {
        let (home, data) = sandbox();
        let p = home.join(".workbuddy/cache/acc-product-config-v3-full.json");
        mk_full(&p);
        let before = read_json(&p);

        let mut patcher = Patcher::new();
        patcher.install(&home, URL_8787, &data);
        assert_eq!(restore(&home, URL_8787, &data), 1);
        assert_eq!(read_json(&p), before, "卸载必须逐字段回到原样");

        let _ = fs::remove_dir_all(home.parent().unwrap());
    }

    /// 场景九：上一轮只钉了 endpoint 的残留文件 —— 补齐其余三层，且能记下当时
    /// 还留在文件里的官方原值（endpoint 原值已不可知，只能记 None）。
    #[test]
    fn orphan_pins_remaining_fields_and_records_originals() {
        let (home, data) = sandbox();
        let p = home.join(".workbuddy/cache/acc-product-config-v3-orphan.json");
        mk_full(&p);
        let mut v = read_json(&p);
        v["endpoint"] = Value::from(URL_8787);
        fs::write(&p, serde_json::to_string(&v).unwrap()).unwrap();

        let mut patcher = Patcher::new();
        assert_eq!(patcher.install(&home, URL_8787, &data).len(), 1, "缺口要被补齐");

        let v = read_json(&p);
        assert_eq!(v["officialEndpoints"], serde_json::json!([URL_8787]));
        assert_eq!(v["productFeatures"]["ConversationEngine"], Value::from(false));

        let e = bk_entry(&p, &data);
        assert_eq!(e.endpoint, None, "回环残留不能当原值");
        assert_eq!(
            e.official_endpoints,
            Some(serde_json::json!(OFFICIAL_LIST)),
            "文件里还在的官方原值必须当场记下"
        );

        let _ = fs::remove_dir_all(home.parent().unwrap());
    }

    /// 场景十：某字段早先已被钉过、原值不可知 —— 绝不写假原值，也不制造新的
    /// 不可回滚改动（宁可这个字段停在现状）。
    #[test]
    fn polluted_fields_are_left_alone_without_backup() {
        let (home, data) = sandbox();
        let p = home.join(".workbuddy/cache/acc-product-config-v3-dirty.json");
        mk_full(&p);
        let mut v = read_json(&p);
        v["endpoint"] = Value::from(URL_8787);
        v["officialEndpoints"] = serde_json::json!([URL_8787]);
        v["stagingEndpoint"] = Value::from(URL_8787);
        fs::write(&p, serde_json::to_string(&v).unwrap()).unwrap();

        let mut patcher = Patcher::new();
        patcher.install(&home, URL_8787, &data);

        let e = bk_entry(&p, &data);
        assert_eq!(e.official_endpoints, None, "原值不可知时不能写假原值");
        assert_eq!(e.staging_endpoint, None);
        // 引擎开关在这份文件里仍是 true ⇒ 照钉（原值就在文件里，可回滚）
        assert_eq!(e.engine.and_then(|g| g.keys.get("ConversationEngine").cloned()), Some(Value::from(true)));

        let _ = fs::remove_dir_all(home.parent().unwrap());
    }

    /// 场景十一：旧版备份（值直接是字符串/null）仍能读入并还原 —— 升级不能把
    /// 老机器上的备份作废，否则卸载会留下断网残留。
    #[test]
    fn legacy_backup_entries_still_load_and_restore() {
        let (home, data) = sandbox();
        let p = home.join(".workbuddy/cache/acc-product-config-v3-legacy.json");
        mk(&p, Some(URL_8787));

        let mut entries = serde_json::Map::new();
        entries.insert(norm_key(&p), Value::from(OFFICIAL));
        let legacy = Value::Object(
            [("entries".to_string(), Value::Object(entries))].into_iter().collect(),
        );
        fs::write(backup_path(&data), serde_json::to_string(&legacy).unwrap()).unwrap();

        assert_eq!(restore(&home, URL_8787, &data), 1);
        assert_eq!(read_endpoint(&p).as_deref(), Some(OFFICIAL));

        let _ = fs::remove_dir_all(home.parent().unwrap());
    }

    /// 场景十二：没有 productFeatures / officialEndpoints 的文件只钉 endpoint，
    /// 不凭空补键（update-endpoint.json 这类纯端点文件不该被塞特性开关）。
    #[test]
    fn files_without_engine_block_only_get_endpoint_pinned() {
        let (home, data) = sandbox();
        let p = home.join(".workbuddy/cache/update-endpoint.json");
        mk(&p, Some(OFFICIAL));

        let mut patcher = Patcher::new();
        patcher.install(&home, URL_8787, &data);

        let v = read_json(&p);
        assert_eq!(v["endpoint"], Value::from(URL_8787));
        assert!(v.get("productFeatures").is_none(), "不该塞特性开关");
        assert!(v.get("officialEndpoints").is_none(), "原本没有的键不凭空补");
        assert!(bk_entry(&p, &data).engine.is_none());

        let _ = fs::remove_dir_all(home.parent().unwrap());
    }

    /// 场景十三：引擎键原本不存在 —— 还原时删掉这两个键，官方其它特性与整块
    /// productFeatures 必须原样留着。
    #[test]
    fn missing_engine_keys_are_removed_on_restore() {
        let (home, data) = sandbox();
        let p = home.join(".workbuddy/cache/acc-product-config-v3-partial.json");
        let body = r#"{"endpoint":"https://www.workbuddy.cn","productFeatures":{"OtherFeature":true}}"#;
        fs::write(&p, body).unwrap();
        let before = read_json(&p);

        let mut patcher = Patcher::new();
        patcher.install(&home, URL_8787, &data);
        let v = read_json(&p);
        assert_eq!(v["productFeatures"]["ConversationEngine"], Value::from(false));
        assert_eq!(v["productFeatures"]["ProjectLocalConversationEngine"], Value::from(false));

        assert_eq!(restore(&home, URL_8787, &data), 1);
        assert_eq!(read_json(&p), before, "原本没有的键要删掉，其它键保留");

        let _ = fs::remove_dir_all(home.parent().unwrap());
    }

    // -----------------------------------------------------------------------
    // 模型层（v0.1.79）：`models[].url` 是 harness 解析基址的第一优先级
    // -----------------------------------------------------------------------

    /// 官方配置真实形态的模型表：带地址的自定义模型 + 官方模型混排
    fn mk_models(path: &Path) {
        let body = r#"{
  "endpoint": "https://www.workbuddy.cn",
  "models": [
    {"id": "deepseek-v4.1-flash", "name": "DeepSeek"},
    {"id": "hy3", "name": "HY3"},
    {"id": "custom-local:claude-opus-5.5", "url": "http://127.0.0.1:5680/openai/v1", "vendor": "Custom"},
    {"id": "no-url-custom-vendor", "vendor": "Custom"},
    {"id": "official-with-url", "url": "https://www.workbuddy.cn/v2"}
  ]
}"#;
        if let Some(p) = path.parent() {
            fs::create_dir_all(p).unwrap();
        }
        fs::write(path, body).unwrap();
    }

    fn model_url(path: &Path, id: &str) -> Option<String> {
        let v = read_json(path);
        v["models"]
            .as_array()?
            .iter()
            .find(|m| m["id"].as_str() == Some(id))?
            .get("url")?
            .as_str()
            .map(str::to_string)
    }

    /// 场景十四：只给「官方自有」的模型补地址 —— 用户自定义通道（vendor=Custom、
    /// custom-local 前缀）和官方已经带地址的一律不动。
    #[test]
    fn model_layer_pins_official_models_only() {
        let (home, data) = sandbox();
        let p = home.join(".workbuddy/cache/acc-product-config-v3-models.json");
        mk_models(&p);

        let mut patcher = Patcher::new();
        patcher.install(&home, URL_8787, &data);

        let pin = format!("{URL_8787}/v2");
        assert_eq!(model_url(&p, "deepseek-v4.1-flash").as_deref(), Some(pin.as_str()));
        assert_eq!(model_url(&p, "hy3").as_deref(), Some(pin.as_str()));
        assert_eq!(
            model_url(&p, "custom-local:claude-opus-5.5").as_deref(),
            Some("http://127.0.0.1:5680/openai/v1"),
            "用户自建的模型通道绝不能被劫持"
        );
        assert_eq!(model_url(&p, "no-url-custom-vendor"), None, "vendor=Custom 的不补");
        assert_eq!(
            model_url(&p, "official-with-url").as_deref(),
            Some("https://www.workbuddy.cn/v2"),
            "已有地址的是官方或用户指定，不覆盖"
        );

        let e = bk_entry(&p, &data);
        assert_eq!(
            e.model_urls,
            vec!["deepseek-v4.1-flash".to_string(), "hy3".to_string()],
            "只记录我们补过的模型 id"
        );
        assert_eq!(patcher.install(&home, URL_8787, &data).len(), 0, "全钉状态应幂等");

        let _ = fs::remove_dir_all(home.parent().unwrap());
    }

    /// 场景十五：卸载把补上的 `url` 全删掉，文件逐字回到接管前。
    #[test]
    fn model_layer_round_trips_on_restore() {
        let (home, data) = sandbox();
        let p = home.join(".workbuddy/cache/acc-product-config-v3-models.json");
        mk_models(&p);
        let before = read_json(&p);

        let mut patcher = Patcher::new();
        patcher.install(&home, URL_8787, &data);
        assert_eq!(restore(&home, URL_8787, &data), 1);

        assert_eq!(read_json(&p), before, "补过的 url 要删干净，用户自建的 url 原样留着");

        let _ = fs::remove_dir_all(home.parent().unwrap());
    }

    /// 场景十六：上一轮接管的残留（`url` 已是反代地址、备份无记录）—— 要认领并
    /// 记进备份，否则这条 url 永远回不去。
    #[test]
    fn model_layer_adopts_orphan_url() {
        let (home, data) = sandbox();
        let p = home.join(".workbuddy/cache/acc-product-config-v3-orphan-model.json");
        let pin = format!("{URL_8787}/v2");
        let body = format!(
            r#"{{"endpoint":"{URL_8787}","models":[{{"id":"hy3","url":"{pin}"}},{{"id":"glm-5"}}]}}"#
        );
        fs::write(&p, body).unwrap();

        let mut patcher = Patcher::new();
        patcher.install(&home, URL_8787, &data);

        let e = bk_entry(&p, &data);
        assert!(e.model_urls.contains(&"hy3".to_string()), "残留 url 要被认领");
        assert!(e.model_urls.contains(&"glm-5".to_string()));
        assert_eq!(model_url(&p, "glm-5").as_deref(), Some(pin.as_str()));

        assert_eq!(restore(&home, URL_8787, &data), 1);
        assert_eq!(model_url(&p, "hy3"), None, "认领过的残留也要删掉");
        assert_eq!(model_url(&p, "glm-5"), None);

        let _ = fs::remove_dir_all(home.parent().unwrap());
    }

    /// 场景十七：官方在我们接管后自己把地址改成官方源 —— 还原时不能误删。
    #[test]
    fn model_layer_restore_skips_foreign_url() {
        let (home, data) = sandbox();
        let p = home.join(".workbuddy/cache/acc-product-config-v3-foreign.json");
        mk_models(&p);

        let mut patcher = Patcher::new();
        patcher.install(&home, URL_8787, &data);

        // 官方刷新把地址改回自己的
        let mut v = read_json(&p);
        v["models"][0]["url"] = Value::from("https://www.workbuddy.cn/v2");
        fs::write(&p, serde_json::to_string(&v).unwrap()).unwrap();

        restore(&home, URL_8787, &data);
        assert_eq!(
            model_url(&p, "deepseek-v4.1-flash").as_deref(),
            Some("https://www.workbuddy.cn/v2"),
            "不是我们写的地址就不能删"
        );

        let _ = fs::remove_dir_all(home.parent().unwrap());
    }

    /// 场景十八：`models` 不是数组 / 缺失 —— 这一层直接跳过，其它层照常接管。
    #[test]
    fn model_layer_ignores_non_array_models() {
        let (home, data) = sandbox();
        let p = home.join(".workbuddy/cache/acc-product-config-v3-object-models.json");
        fs::write(&p, r#"{"endpoint":"https://www.workbuddy.cn","models":{"hy3":{"n":1}}}"#).unwrap();
        let before_models = read_json(&p)["models"].clone();

        let mut patcher = Patcher::new();
        assert_eq!(patcher.install(&home, URL_8787, &data).len(), 1);
        assert_eq!(read_json(&p)["models"], before_models, "非数组不碰");
        assert!(bk_entry(&p, &data).model_urls.is_empty());

        let _ = fs::remove_dir_all(home.parent().unwrap());
    }
}
