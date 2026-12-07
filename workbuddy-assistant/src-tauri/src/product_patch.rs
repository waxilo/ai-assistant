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
            match patch_file(&path, url) {
                Ok(Some(Some(prev))) => {
                    let key = norm_key(&path);
                    let orig = original_for(&prev, backup.entries.get(&key));
                    if backup.entries.get(&key) != Some(&orig) {
                        backup_dirty = true;
                    }
                    backup.entries.insert(key, orig);
                    changed.push(path.clone());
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

    /// 单文件立即接管（watcher 用）：patch + 备份 + 基线同步，与 [`Self::run`]
    /// 共用判定与备份语义。返回值与 [`patch_file`] 相同（Some(Some(prev)) = 实际
    /// 改写，prev 为改写前 endpoint）；None 还包括「不该 watch 的路径 / 半份文件」。
    pub fn patch_path(&mut self, path: &Path, url: &str, data_dir: &Path) -> Option<Option<String>> {
        if !should_watch(path) {
            return None;
        }
        match patch_file(path, url) {
            Ok(Some(Some(prev))) => {
                let mut backup = load_backup(data_dir);
                let key = norm_key(path);
                let orig = original_for(&prev, backup.entries.get(&key));
                backup.entries.insert(key, orig);
                save_backup(data_dir, &backup).ok()?;
                // 基线取 patch 后的 mtime/size，心跳才不会对同一文件重复解析
                if let Ok(m) = fs::metadata(path) {
                    self.seen.insert(
                        path.to_path_buf(),
                        (m.modified().unwrap_or(SystemTime::UNIX_EPOCH), m.len()),
                    );
                }
                Some(Some(prev))
            }
            Ok(Some(None)) => {
                // 已是目标值：接住孤儿备份（上轮崩溃残留），并进基线防心跳重复解析
                let mut backup = load_backup(data_dir);
                let key = norm_key(path);
                if !backup.entries.contains_key(&key) {
                    backup.entries.insert(key, None);
                    save_backup(data_dir, &backup).ok();
                }
                if let Ok(m) = fs::metadata(path) {
                    self.seen.insert(
                        path.to_path_buf(),
                        (m.modified().unwrap_or(SystemTime::UNIX_EPOCH), m.len()),
                    );
                }
                Some(None)
            }
            Ok(None) => None,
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
                if let Some(Some(_)) = outcome {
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

// ---------------------------------------------------------------------------
// 镜像层（env 重定向）
// ---------------------------------------------------------------------------

/// 镜像文件名（落在本应用数据目录）
const MIRROR_FILE: &str = "product-config-override.json";

/// 用户级环境变量：CLI 的 `EnvProductProvider`（优先级 ENV=20000）读它指向的
/// 文件并 merge 进配置，压过官方 spill（19999）与 settings endpoint（6005）。
pub const ENV_PRODUCT_CONFIG_PATH: &str = "ACC_PRODUCT_CONFIG_PATH";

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

/// 全文镜像 + 钉 endpoint。源非法（半份文件）时直接报错，调用方保留旧镜像 ——
/// 宁可晚一轮，绝不把残缺配置推到 20000 优先级上。
fn mirror_write(src: &Path, dst: &Path, url: &str) -> Result<(), String> {
    let text = fs::read_to_string(src).map_err(|e| format!("读取 {src:?}：{e}"))?;
    let mut v: Value = serde_json::from_str(&text)
        .map_err(|_| format!("{src:?} 不是合法 JSON（可能正在被写），本轮跳过"))?;
    let obj = v
        .as_object_mut()
        .ok_or_else(|| format!("{src:?} 根不是 JSON 对象"))?;
    // 接管开着 ⇒ endpoint 必须是反代地址；源里没有也要补上（镜像是我们说了算的层）
    obj.insert("endpoint".into(), Value::String(url.to_string()));
    let out = serde_json::to_string_pretty(&v).map_err(|e| e.to_string())?;
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    crate::netfix::write_atomic(dst, &format!("{out}\n")).map_err(|e| e.to_string())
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

/// 用户级 env 安装（Windows：`setx` 自带 WM_SETTINGCHANGE 广播；对已有值幂等）。
/// env 链是增强、文件 patch 是保底，失败只记日志不阻断接管。
#[cfg(windows)]
pub fn env_install(mirror: &Path) -> Result<(), String> {
    let out = std::process::Command::new("setx")
        .arg(ENV_PRODUCT_CONFIG_PATH)
        .arg(mirror)
        .output()
        .map_err(|e| format!("setx 启动失败：{e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(format!(
            "setx 失败：{}",
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

/// 用户级 env 清除。置空而非删键：setx 空串同样广播，且桌面端 `!!process.env[..]`
/// 对空串判 false、CLI 侧 `if (S)` 亦 falsy，等效删除还少一次注册表操作。
#[cfg(windows)]
pub fn env_remove() -> Result<(), String> {
    let out = std::process::Command::new("setx")
        .arg(ENV_PRODUCT_CONFIG_PATH)
        .arg("")
        .output()
        .map_err(|e| format!("setx 启动失败：{e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(format!(
            "setx 失败：{}",
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

#[cfg(not(windows))]
pub fn env_install(_mirror: &Path) -> Result<(), String> {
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
            assert_eq!(
                backup.entries.get(&norm_key(&p)),
                Some(&Some(OFFICIAL.to_string())),
                "原值应为官方地址：{p:?}"
            );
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
        assert_eq!(patcher.install(&home, URL_8787, &data).len(), 0, "已是目标值不算改写");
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
        assert_eq!(patcher.enforce(&home, URL_8787, &data).len(), 0);

        let fresh = home.join(".workbuddy/cache/conversation-product-spill/acc-product-config-v3-new.json");
        mk(&fresh, Some(OFFICIAL));
        let n = patcher.enforce(&home, URL_8787, &data);
        assert_eq!(n.len(), 1, "新落盘的 spill 文件要被增量轮接住");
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
        assert_eq!(out, Some(Some(OFFICIAL.to_string())), "应实际改写并返回原值");
        assert_eq!(read_endpoint(&p).as_deref(), Some(URL_8787));
        let backup = load_backup(&data);
        assert_eq!(
            backup.entries.get(&norm_key(&p)),
            Some(&Some(OFFICIAL.to_string())),
            "原值要进备份"
        );

        // 已是目标值：不再改写（Some(None)），孤儿备份补记
        let out2 = patcher.patch_path(&p, URL_8787, &data);
        assert_eq!(out2, Some(None), "已是目标值不应重复改写");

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
        assert_eq!(patcher.patch_path(&p, URL_8787, &data), Some(Some(OFFICIAL.to_string())));

        // 官方刷回新地址（模拟桌面端 config.fetch）
        mk(&p, Some("https://www.workbuddy.cn/again"));
        let changed = patcher.enforce(&home, URL_8787, &data);
        assert_eq!(changed.len(), 1, "watcher 失手时心跳兜底要接住");
        assert_eq!(read_endpoint(&p).as_deref(), Some(URL_8787));

        let backup = load_backup(&data);
        assert_eq!(
            backup.entries.get(&norm_key(&p)),
            Some(&Some("https://www.workbuddy.cn/again".to_string())),
            "备份原值要跟进到最新官方值"
        );

        let _ = fs::remove_dir_all(home.parent().unwrap());
    }
}
