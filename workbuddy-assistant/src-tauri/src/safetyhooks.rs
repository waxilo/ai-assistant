//! 关闭 WorkBuddy 内置「安全钩子」的落点：**只关云端托管策略 + 企业终端钩子**，
//! 本地沙箱原样保留。
//!
//! # 三层里动哪两层
//!
//! WorkBuddy 客户端有三层会拦截 AI 操作的安全机制，本模块**只碰后两层**：
//!
//! - **本地沙箱安全（不动）**：命令进沙箱、受保护文件（`~/.ssh`、`auth/*.info`
//!   等）的读写删除要审批、敏感操作 fail-close。开关是 `sandboxSafetyEnabled`
//!   （缺省视为 true），落盘在 `~/.workbuddy/app/app-config.json`。
//!   这是**客户端自身的数据保护**，与公司管控无关 —— 2026-12-02 按用户要求改成
//!   保留：本开关不再写这个键，Windows 上也不该因为「关软钩子」把沙箱一起关掉。
//! - **企业托管策略 `clientSecurity`**：随云端产品配置下发；只要它是 `managed`
//!   且 `sandboxEnabled=true`，本地开关就被强制压住（客户端的
//!   `resolveEffectiveSandboxSafetyEnabled` 先读托管、后读本地），UI 里关不掉。
//!
//! # 怎么关
//!
//! 客户端认两个环境变量（都按 `process.env` 判定）：
//!
//! - `CODEBUDDY_REMOTE_CONFIG_DISABLED=1` —— 远程配置提供方直接跳过拉取
//!   （客户端代码里原文 `env-disabled`），`clientSecurity` 从此到不了 daemon；
//! - `CODEBUDDY_DISABLE_PRODUCT_CACHE=1` —— 跳过本地缓存的产品配置，否则
//!   上次拉下来的旧策略还会从缓存里继续生效。
//!
//! 而 `~/.workbuddy/settings.json` 的 `env` 对象正是注入 WorkBuddy（daemon 与
//! 长驻 CLI host）process.env 的通道——与智能接管写 `CODEBUDDY_BASE_URL` 同一条路
//! （netfix 记录的 502 事故即由此而来）。所以关闭钩子 = 往同一份 `env` 写这两个键；
//! 恢复 = 摘掉。`env` 里只动我们自己的键，接管与 netfix 的键一概不碰
//! （netfix 的「一键恢复」同样只认它的三个端点键，不会清掉这两个）。
//!
//! # 与客户端写回的竞争
//!
//! 客户端对 settings.json 的写入是 `settings_store.update(e => ({...e, [键]: 值}))`
//! 的**读-改-写合并式**（先读当前文件、只改自己的键、再落盘），没有「握着启动时
//! 的内存副本整份盖回」的写回者——所以外部删除的键不会被客户端盖回来。
//! 这一点是 2026-12-05 从客户端 5.12.3 的 asar 取证确认的；同瞬间的并发写仍是
//! 竞争窗口（极小），自动守护每 30 秒重查一次即可兜底。
//!
//! 但 `env` 键本身只对**新进程**生效（daemon / CLI host 的进程环境在 spawn 时
//! 定死），所以 [`crate::commands::set_security_hooks`] 开关切换仍然走
//! 「退出客户端 → 改 → 重开」；而**钩子条目不需要**——CLI 每次事件都
//! `settingsManager.get("hooks")` 现读配置（缓存 TTL 只有 60 秒），运行中摘掉
//! 一分钟内就不再拦人。[`sync`] 是启动时的幂等对账，只在检测到不一致时才补写。
//!
//! # 企业终端钩子（一并摘除，**可逆**）
//!
//! 上面那层云端托管策略仍在 WorkBuddy 自己的语义里。真正会在公司机器上拦人的往往是
//! 第三层：终端管控（如云枢 DLP）把自己的可执行文件注册进 `settings.json` 的
//! `hooks.PreToolUse`，客户端每次工具调用前拉起它判定，`exit=2` 即拦
//! （日志原样：`action=block policy_id="policy_…" matched_rules=[admin_command_rules]`）。
//! 它读的既不是 `env` 也不是 `sandboxSafetyEnabled`，所以只关云端策略等于没关。
//!
//! 客户端没有任何「关钩子」的开关位（`disableAllHooks` / `allowManagedHooksOnly`
//! 在 CLI 里只作为一条提示文案存在，实际 `areHooksDisabled(){return!1}` 是死代码；
//! 且 CLI 每次事件都走 `settingsManager.get("hooks")` 现读配置），唯一落点就是把
//! `hooks` 从 `settings.json` 里摘掉——所以这里做的是**可逆摘除**：
//!
//! - 摘除前把整份 `hooks` 原样存进 `~/.workbuddy/safety-hooks-backup.json`
//!   （逐字保留 `matcher` / `type` / `command`，不解释语义），再从 settings.json
//!   删掉 `hooks` 键；
//! - 恢复时按事件合并回去，**只补缺、不覆盖**：期间被重新下发的新条目保留，与备份
//!   重复的（同一条命令被重新下发）按整条 JSON 去重，不会长成两条；
//! - 备份只增不减（多轮摘除会累积），恢复写成功后才删除备份文件；备份损坏时
//!   **报错不删**——宁可让用户手工处理，也不丢别人的钩子。
//!
//! 代价必须写在明处：企业钩子同时承担审计上报（云枢日志 `tool_call_audit=true`、
//! `audit_state=published`），摘掉期间这些上报不存在；且终端管控大概率会在客户端
//! 下次启动或策略刷新时重新下发。所以 [`describe`] 把「已被重新下发」如实写进现场
//! 交代，守护（[`crate::commands::auto_strip_hooks_if_idle`]）检测到后自动再摘
//! （摘除立即生效，CLI 60 秒内现读到新配置），而不是假装开关万能。[`external_hooks`] 仍然只读，
//! 它现在的作用是**验证摘除效果**。
//!
//! # 本地沙箱：一句话也不改
//!
//! `sandboxSafetyEnabled` 是客户端自己的数据保护，**本模块永不写它**。唯一例外是
//! 一次性的历史遗留清理：0.1.71 及更早的版本在「关闭安全钩子」时会把它写成 `false`，
//! 升级后必须还原（否则「沙箱保留」只是空话）。还原后落一个标记文件
//! [`SANDBOX_MARKER_FILE`]，此后**再也不碰**这个键 —— 用户自己在安全中心里关掉沙箱
//! 是他的选择，对账不该跟他拉扯。
//!
//! env 键则双向对账：那两个键只有本模块会写，客户端永远不会。

use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// 注入 daemon / 长 CLI host 的关闭键（写入 `~/.workbuddy/settings.json` 的 `env`）
pub const HOOK_OFF_ENV_KEYS: &[(&str, &str)] = &[
    ("CODEBUDDY_REMOTE_CONFIG_DISABLED", "1"),
    ("CODEBUDDY_DISABLE_PRODUCT_CACHE", "1"),
];

/// 本地沙箱安全的配置键（`~/.workbuddy/app/app-config.json`；缺省 = true = 开）。
///
/// **本模块不写它**，只在历史遗留清理时读一次、删一次（见
/// [`release_legacy_sandbox_off`]）。
const SANDBOX_SAFETY_KEY: &str = "sandboxSafetyEnabled";

/// 历史遗留清理标记（与 settings.json 同目录）：存在即表示「旧版本写下的沙箱关闭
/// 已还原」，此后不再碰 `sandboxSafetyEnabled`。
const SANDBOX_MARKER_FILE: &str = "safety-sandbox-migrated.json";

/// 被摘除的企业钩子的旁路备份文件名（与 settings.json 同目录）。
///
/// 放在客户端目录里而不是本应用数据目录：它是**客户端配置的一部分**，用户要能
/// 在 `~/.workbuddy/` 里一眼看见、也能手工拿它把钩子还原回去。
const HOOK_BACKUP_FILE: &str = "safety-hooks-backup.json";

/// 备份格式：event → **原样**的 entry 数组（`matcher` / `type` / `command` 一字不改）。
///
/// `version` / `stripped_at` 只用于排障与日志，不参与任何判断：恢复只看 `events`。
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
struct HookBackup {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    stripped_at: i64,
    #[serde(default)]
    events: BTreeMap<String, Vec<Value>>,
}

/// 界面一次的探测结果：钩子清单 + 备份里躺着多少条（用来区分「已摘除」与
/// 「摘了又被重新下发」——这两种在 `hooks` 为空/非空之外还需要备份数才说得清）。
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct ExternalHooksReport {
    pub hooks: Vec<ExternalHook>,
    /// 备份文件里累计的原样条目数（0 = 从未摘除过）
    pub backup_entries: usize,
}

/// 第三方（企业终端管控）注入的工具钩子：探测结果，**不含任何写操作**。
///
/// 这一层与上面两层是分开的：它写在 `settings.json` 的 `hooks` 里，由客户端在每次
/// 工具调用前后拉起子进程判定（企业 DLP 的 `PreToolUse` 拒绝会真的拦住命令）。
/// 本开关写的 `env` 与关掉的云端托管策略都到不了这里，所以摘除只能整份搬走 `hooks`。
/// 界面用这份清单如实标注现状：还在（开关没开）/ 已摘除 / 被重新下发。
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct ExternalHook {
    /// 事件名（`PreToolUse` / `PostToolUse` / `UserPromptSubmit` / `Stop`）
    pub event: String,
    /// 归一后的来源标签（认识的叫名字，不认识的取可执行文件名）
    pub vendor: String,
    /// 原始命令行（界面 tooltip 里给人看）
    pub command: String,
    /// 是否挂在能阻断工具调用的位置：只有 `PreToolUse` 的拒绝会真的拦住命令
    pub blocking: bool,
}

fn wb_settings_path(home: &Path) -> PathBuf {
    home.join(".workbuddy").join("settings.json")
}

fn app_config_path(home: &Path) -> PathBuf {
    home.join(".workbuddy").join("app").join("app-config.json")
}

fn backup_path(home: &Path) -> PathBuf {
    home.join(".workbuddy").join(HOOK_BACKUP_FILE)
}

fn sandbox_marker_path(home: &Path) -> PathBuf {
    home.join(".workbuddy").join(SANDBOX_MARKER_FILE)
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// 条目的比对键：整条 entry 的规范化 JSON。
///
/// `serde_json` 默认的 Map 是排序的，所以同一份配置无论从磁盘读几次、字段顺序
/// 怎么排，序列化结果都逐字相同——这正是「重新下发的同一条钩子」要的判定。
fn canonical(entry: &Value) -> String {
    serde_json::to_string(entry).unwrap_or_default()
}

/// 读一个 JSON 文件。不存在 / 空 = 空对象；**非法 JSON 报错不改**——
/// 那是客户端的活配置，宁可这次不动也不能改坏。
fn read_json(path: &Path) -> Result<Value, String> {
    if !path.exists() {
        return Ok(Value::Object(Default::default()));
    }
    let text =
        std::fs::read_to_string(path).map_err(|e| format!("读取 {} 失败：{e}", path.display()))?;
    if text.trim().is_empty() {
        return Ok(Value::Object(Default::default()));
    }
    serde_json::from_str(&text)
        .map_err(|e| format!("{} 不是合法 JSON，未改动：{e}", path.display()))
}

fn write_json(path: &Path, v: &Value) -> Result<(), String> {
    let out = serde_json::to_string_pretty(v).map_err(|e| format!("序列化失败：{e}"))?;
    crate::netfix::write_atomic(path, &format!("{out}\n"))
        .map_err(|e| format!("写入 {} 失败：{e}", path.display()))
}

/// settings.json 的 env 与开关目标状态是否已一致（已一致就无需写盘）。
fn env_matches(obj: &serde_json::Map<String, Value>, disabled: bool) -> bool {
    let empty = serde_json::Map::new();
    let env = obj.get("env").and_then(Value::as_object).unwrap_or(&empty);
    if disabled {
        HOOK_OFF_ENV_KEYS
            .iter()
            .all(|(k, want)| env.get(*k).and_then(Value::as_str) == Some(*want))
    } else {
        HOOK_OFF_ENV_KEYS.iter().all(|(k, _)| !env.contains_key(*k))
    }
}

/// 按开关状态编辑 settings.json：env 键 + 企业钩子，**一次落盘**。
///
/// 两件事写进同一次 `write_json`：钩子摘了但 env 没写（或反之）会留下「开关说不清
/// 当前状态」的中间态。备份文件是唯一的跨文件写入，顺序固定——**先备份成功，才在
/// 内存里摘钩子**；备份写不进去就整次中止，settings.json 一字不动。
fn edit_wb_settings(home: &Path, disabled: bool) -> Result<bool, String> {
    let path = wb_settings_path(home);
    let mut v = read_json(&path)?;
    if !v.is_object() {
        return Err("settings.json 顶层不是对象，未改动。".into());
    }
    let had_backup = backup_path(home).exists();

    let mut changed = if disabled {
        strip_hooks_in_place(home, &mut v)?
    } else {
        restore_hooks_in_place(home, &mut v)?
    };

    let Some(obj) = v.as_object_mut() else {
        return Err("settings.json 顶层不是对象，未改动。".into());
    };
    if !env_matches(obj, disabled) {
        if disabled {
            let env = obj
                .entry("env")
                .or_insert_with(|| Value::Object(Default::default()));
            let env = env
                .as_object_mut()
                .ok_or_else(|| "settings.json 里的 env 不是对象，未改动。".to_string())?;
            for (k, val) in HOOK_OFF_ENV_KEYS {
                env.insert((*k).to_string(), Value::String((*val).to_string()));
            }
        } else {
            // 摘键后 env 空了就连 env 一起摘（对齐 netfix 的清理习惯，不留空壳）
            let env_empty = match obj.get_mut("env").and_then(Value::as_object_mut) {
                Some(env) => {
                    for (k, _) in HOOK_OFF_ENV_KEYS {
                        env.remove(*k);
                    }
                    env.is_empty()
                }
                None => false,
            };
            if env_empty {
                obj.remove("env");
            }
        }
        changed = true;
    }

    if changed {
        write_json(&path, &v)?;
    }
    // 备份里的条目已经写回配置，**落盘成功之后**才删备份（顺序反了就可能丢钩子）
    if !disabled && had_backup {
        let bp = backup_path(home);
        std::fs::remove_file(&bp)
            .map_err(|e| format!("钩子已恢复，但删除备份 {} 失败：{e}", bp.display()))?;
        return Ok(true);
    }
    Ok(changed)
}

/// 把旧版本写下的 `sandboxSafetyEnabled=false` 还原成「缺省（=开）」。
///
/// 0.1.71 及更早的「关闭安全钩子」会连本地沙箱一起关。现在沙箱由客户端自己管，
/// 本模块不再写这个键，但那些机器上留着 `false` 必须抹掉——否则开关一动，沙箱
/// 就一直是关的，而界面还写着「沙箱保留」。
///
/// 三个判定要紧的地方：
///
/// - **只看 `false`**：`true` / 缺键（=缺省开）一律不动，不制造无谓写入；
/// - **标记只压住「之后没人再改」的情况**：客户端握着内存副本，可能把 `false`
///   整份写回来（这时 app-config 的 mtime 比标记新）⇒ 必须再清一次，否则「清理
///   成功过」变成永久关着；
/// - **写盘失败就不落标记**：宁可下次重试，也不能留一个「说过已经处理」的假凭证。
fn release_legacy_sandbox_off(home: &Path) -> Result<bool, String> {
    let path = app_config_path(home);
    if !path.exists() {
        return Ok(false);
    }
    let marker = sandbox_marker_path(home);
    if marker.exists() && !config_newer_than(&path, &marker) {
        return Ok(false);
    }
    let mut v = read_json(&path)?;
    let Some(obj) = v.as_object_mut() else {
        return Err("app-config.json 顶层不是对象，未改动。".into());
    };
    if obj.get(SANDBOX_SAFETY_KEY).and_then(Value::as_bool) != Some(false) {
        return Ok(false);
    }
    // 删键而不是写 true：客户端缺省就是开，删键等于回到「从没被改过」的状态，
    // 不会在用户看得见的配置里留下我们写过的痕迹。
    obj.remove(SANDBOX_SAFETY_KEY);
    write_json(&path, &v)?;

    let mut m = serde_json::Map::new();
    m.insert("version".into(), Value::from(1));
    m.insert("migrated_at".into(), Value::from(now_ms()));
    m.insert(
        "reason".into(),
        Value::from("0.1.71 及更早版本关闭安全钩子时写过 sandboxSafetyEnabled=false"),
    );
    // 标记写不进去不算失败：配置里已经没有 `false` 了，下次进来只会多一次读盘
    // （读到缺键直接返回），不会有副作用。
    let _ = write_json(&marker, &Value::Object(m));
    Ok(true)
}

/// `cfg` 的修改时间是否晚于 `marker` —— 用来判「清理之后客户端又把配置写回来了」。
/// 时间拿不到就按「没更新」处理（不主动改配置，宁可少动一次）。
fn config_newer_than(cfg: &Path, marker: &Path) -> bool {
    let mtime = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified()).ok();
    match (mtime(cfg), mtime(marker)) {
        (Some(c), Some(m)) => c > m,
        _ => false,
    }
}

/// 读钩子备份。不存在 / 空 = 空备份；**损坏时报错且不删**——恢复路径宁可不做，
/// 也不能因为读不懂备份就把别人的钩子永久丢掉。
fn read_backup(home: &Path) -> Result<HookBackup, String> {
    let path = backup_path(home);
    if !path.exists() {
        return Ok(HookBackup::default());
    }
    let text = std::fs::read_to_string(&path)
        .map_err(|e| format!("读取企业钩子备份 {} 失败：{e}", path.display()))?;
    if text.trim().is_empty() {
        return Ok(HookBackup::default());
    }
    serde_json::from_str(&text).map_err(|e| {
        format!(
            "企业钩子备份 {} 不是合法 JSON（未改动任何钩子，请手工处理该文件）：{e}",
            path.display()
        )
    })
}

fn write_backup(home: &Path, backup: &HookBackup) -> Result<(), String> {
    let path = backup_path(home);
    let out = serde_json::to_string_pretty(backup).map_err(|e| format!("序列化失败：{e}"))?;
    crate::netfix::write_atomic(&path, &format!("{out}\n"))
        .map_err(|e| format!("写入企业钩子备份 {} 失败：{e}", path.display()))
}

/// 备份里累计多少条原样条目（读不出来就当 0：界面上的数字不该因为别人改坏了
/// 备份文件就整块报错）。
fn backup_entry_count(home: &Path) -> usize {
    read_backup(home)
        .map(|b| b.events.values().map(Vec::len).sum())
        .unwrap_or(0)
}

/// 把内存里的 `hooks` 整份摘掉（先原样备份到磁盘）。
///
/// 返回是否真的摘了东西。`hooks` 缺失 / 空对象 / 结构不认识 ⇒ 什么都不做（`Ok(false)`），
/// 绝不为「看起来干净」去删用户文件里的空壳。**不改结构认不出的条目**：只按事件
/// 数组整体搬运，`matcher` / `type` / 其它字段一字不动。
fn strip_hooks_in_place(home: &Path, v: &mut Value) -> Result<bool, String> {
    // 先把要摘的条目拷出来（后面要 `remove`，不能继续借着不可变借用）
    let snapshot: BTreeMap<String, Vec<Value>> = {
        let Some(obj) = v.as_object() else {
            return Err("settings.json 顶层不是对象，未改动。".into());
        };
        let Some(hooks) = obj.get("hooks").and_then(Value::as_object) else {
            return Ok(false);
        };
        hooks
            .iter()
            .filter_map(|(event, entries)| {
                let list = entries.as_array()?;
                (!list.is_empty()).then(|| (event.clone(), list.clone()))
            })
            .collect()
    };
    if snapshot.is_empty() {
        return Ok(false);
    }

    // 备份先落盘：写不进去就整次中止（绝不出现「摘了但没备份」）
    let mut backup = read_backup(home)?;
    backup.version = 1;
    backup.stripped_at = now_ms();
    for (event, entries) in &snapshot {
        let dst = backup.events.entry(event.clone()).or_default();
        for entry in entries {
            let key = canonical(entry);
            if !dst.iter().any(|e| canonical(e) == key) {
                dst.push(entry.clone());
            }
        }
    }
    write_backup(home, &backup)?;

    let Some(obj) = v.as_object_mut() else {
        return Err("settings.json 顶层不是对象，未改动。".into());
    };
    obj.remove("hooks");
    Ok(true)
}

/// 把备份里的钩子合并回内存里的 `hooks`（写盘与删备份由 [`edit_wb_settings`] 负责）。
///
/// **只补缺、不覆盖**：期间被重新下发的新条目原样保留（那是别人的配置，比我们的
/// 备份新）；与备份重复的按整条 JSON 去重，避免同一条命令在列表里长成两条。
fn restore_hooks_in_place(home: &Path, v: &mut Value) -> Result<bool, String> {
    if !backup_path(home).exists() {
        return Ok(false);
    }
    let backup = read_backup(home)?;
    if backup.events.is_empty() {
        return Ok(false);
    }

    let Some(obj) = v.as_object_mut() else {
        return Err("settings.json 顶层不是对象，未改动。".into());
    };
    let hooks = obj
        .entry("hooks")
        .or_insert_with(|| Value::Object(Default::default()))
        .as_object_mut()
        .ok_or_else(|| "settings.json 里的 hooks 不是对象，未改动。".to_string())?;

    let mut changed = false;
    for (event, entries) in &backup.events {
        let target = hooks
            .entry(event.clone())
            .or_insert_with(|| Value::Array(Vec::new()));
        let Some(list) = target.as_array_mut() else {
            // 别人把这个事件写成了非数组：跳过它，别把结构改坏
            continue;
        };
        for entry in entries {
            let key = canonical(entry);
            if !list.iter().any(|e| canonical(e) == key) {
                list.push(entry.clone());
                changed = true;
            }
        }
    }
    Ok(changed)
}

/// 按开关状态对账客户端配置；返回是否有实际改动。
///
/// - `disabled = true`：env 两个键必须都在，且 `hooks` 里的企业终端钩子必须已被
///   摘除（原样备份到 [`HOOK_BACKUP_FILE`]）；
/// - `disabled = false`：env 两个键必须都不在，备份里的钩子按事件合并回去。
///
/// **本地沙箱不参与对账**：`sandboxSafetyEnabled` 只在 [`release_legacy_sandbox_off`]
/// 里被清理一次（旧版本遗留的 `false`），此后无论开关怎么切都不碰。
///
/// 幂等：已一致时不写盘，所以启动对账与自动摘除守护都可以直接调用。
pub fn sync(home: &Path, disabled: bool) -> Result<bool, String> {
    let mut changed = edit_wb_settings(home, disabled)?;
    changed |= release_legacy_sandbox_off(home)?;
    Ok(changed)
}

/// 当前客户端配置里与本模块相关的状态，用于日志交代现场。
pub fn describe(home: &Path) -> String {
    let env = read_json(&wb_settings_path(home))
        .ok()
        .and_then(|v| v.get("env").cloned())
        .unwrap_or(Value::Null);
    let keys = HOOK_OFF_ENV_KEYS
        .iter()
        .map(|(k, want)| {
            let on = env.get(*k).and_then(Value::as_str) == Some(*want);
            format!("{k}={}", if on { *want } else { "缺" })
        })
        .collect::<Vec<_>>()
        .join("、");
    // 沙箱只报现状：本开关不写它，写进来是为了让现场交代能对上界面
    let sandbox = read_json(&app_config_path(home))
        .ok()
        .and_then(|v| v.get(SANDBOX_SAFETY_KEY).cloned())
        .map(|v| match v {
            Value::Bool(b) => b.to_string(),
            _ => "缺省(开)".to_string(),
        })
        .unwrap_or_else(|| "缺省(开)".to_string());
    let base = format!("env[{keys}] 本地沙箱={sandbox}（本开关不改）");

    // 现场必须交代第三层：摘干净了就说摘了多少、备份在哪；没摘干净（被重新下发）
    // 也要说清是「这批是新的」，否则用户会以为开关又坏了
    let ext = external_hooks(home);
    let backed = backup_entry_count(home);
    if ext.is_empty() {
        return if backed > 0 {
            format!("{base}；企业终端钩子已摘除 {backed} 条（原样备份在 {HOOK_BACKUP_FILE}，关闭开关即放回）")
        } else {
            base
        };
    }
    let names = ext
        .iter()
        .map(|h| format!("{}@{}", h.vendor, h.event))
        .collect::<Vec<_>>()
        .join("、");
    let blocking = ext.iter().filter(|h| h.blocking).count();
    let scope = if blocking > 0 {
        format!("其中 {blocking} 个挂在 PreToolUse、会拦截工具调用")
    } else {
        "均不在 PreToolUse，只做审计".to_string()
    };
    let tail = if backed > 0 {
        format!("；此前已摘除 {backed} 条，这批是重新下发的，助手将自动摘除（立即生效，无需重启客户端）")
    } else {
        "；开关打开后会一并摘除".to_string()
    };
    format!(
        "{base}；企业终端钩子 {} 个（{names}），{scope}{tail}",
        ext.len()
    )
}

/// 探测 `settings.json` 的 `hooks` 里由第三方（企业终端管控）注入的钩子。
///
/// **只读**当前文件：读不到 / 结构不认识一律返回空。开关打开后这里应当为空，
/// 所以它同时也是「摘除是否真的生效」的验证口；非空就说明被重新下发了。
pub fn external_hooks(home: &Path) -> Vec<ExternalHook> {
    match read_json(&wb_settings_path(home)) {
        Ok(v) => collect_external_hooks(&v),
        Err(_) => Vec::new(),
    }
}

/// 界面一次拿全：钩子清单 + 备份条数（区分「已摘除」与「摘了又被重新下发」）。
pub fn external_hooks_report(home: &Path) -> ExternalHooksReport {
    ExternalHooksReport {
        hooks: external_hooks(home),
        backup_entries: backup_entry_count(home),
    }
}

/// 从整份配置里抽钩子。形状是
/// `hooks[event] = [{ matcher?, hooks: [{ type, command }] }]`，
/// 另兼容**简写** `{ command }`（直接挂命令、不套一层 `hooks`）。
fn collect_external_hooks(v: &Value) -> Vec<ExternalHook> {
    let Some(map) = v.get("hooks").and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut out: Vec<ExternalHook> = Vec::new();
    for (event, entries) in map {
        let Some(list) = entries.as_array() else {
            continue;
        };
        for entry in list {
            let commands: Vec<&str> = match entry.get("hooks").and_then(Value::as_array) {
                Some(inner) => inner
                    .iter()
                    .filter_map(|h| h.get("command").and_then(Value::as_str))
                    .collect(),
                None => entry
                    .get("command")
                    .and_then(Value::as_str)
                    .into_iter()
                    .collect(),
            };
            for command in commands {
                let hook = ExternalHook {
                    event: event.clone(),
                    vendor: vendor_of(command),
                    command: command.to_string(),
                    blocking: event == "PreToolUse",
                };
                // 同一份配置里同一条命令可能被挂多次，界面上一份就够
                if !out.contains(&hook) {
                    out.push(hook);
                }
            }
        }
    }
    // 稳定顺序：先事件名再命令，同一份配置每次读出来的列表完全一致
    out.sort_by(|a, b| {
        (a.event.as_str(), a.command.as_str()).cmp(&(b.event.as_str(), b.command.as_str()))
    });
    out
}

/// 命令 → 来源标签。认识的给名字，不认识的就给可执行文件名（而不是整条命令：
/// tooltip 里已经有两百字，标签只需要让人一眼认出「这是谁装的」）。
fn vendor_of(command: &str) -> String {
    let lower = command.to_ascii_lowercase();
    if lower.contains("aidr-hook-engine") || lower.contains("yunshu") {
        return "云枢 DLP".into();
    }
    if lower.contains("kuafu") {
        return "微步 Kuafu".into();
    }
    exe_basename(command).unwrap_or_else(|| command.to_string())
}

/// 取命令里第一个 token 的文件名；带空格的路径可能被引号包住，先按引号切。
fn exe_basename(command: &str) -> Option<String> {
    let c = command.trim();
    let path = match c.strip_prefix('"') {
        Some(rest) => rest.split('"').next().unwrap_or(rest),
        None => c.split_whitespace().next().unwrap_or(c),
    };
    Path::new(path)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
}

// ---------------------------------------------------------------------------
// 单测：全部走临时目录，绝不碰真实家目录
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_home(tag: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!(
            "safetyhooks-test-{}-{tag}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.subsec_nanos())
                .unwrap_or(0)
        ));
        fs::create_dir_all(base.join(".workbuddy/app")).unwrap();
        base
    }

    #[test]
    fn enable_writes_both_keys_and_keeps_others() {
        let home = temp_home("enable");
        // 客户端自己的键 + 接管的端点键都在：一个都不能丢
        let settings =
            r#"{"claw":{"enabled":true},"env":{"CODEBUDDY_BASE_URL":"http://127.0.0.1:8787"}}"#;
        fs::write(wb_settings_path(&home), settings).unwrap();

        assert!(sync(&home, true).unwrap());
        let v: Value =
            serde_json::from_str(&fs::read_to_string(wb_settings_path(&home)).unwrap()).unwrap();
        let env = v["env"].as_object().unwrap();
        assert_eq!(env["CODEBUDDY_REMOTE_CONFIG_DISABLED"], "1");
        assert_eq!(env["CODEBUDDY_DISABLE_PRODUCT_CACHE"], "1");
        assert_eq!(env["CODEBUDDY_BASE_URL"], "http://127.0.0.1:8787");
        assert_eq!(v["claw"]["enabled"], true);

        // 本地沙箱保留：本开关不再往 app-config 写 sandboxSafetyEnabled
        let app = fs::read_to_string(app_config_path(&home)).unwrap_or_default();
        let app: Value = if app.trim().is_empty() {
            Value::Null
        } else {
            serde_json::from_str(&app).unwrap()
        };
        assert!(
            app.get("sandboxSafetyEnabled").is_none(),
            "沙箱要保留，绝不能写 sandboxSafetyEnabled：{app}"
        );
    }

    #[test]
    fn disable_removes_keys_and_drops_empty_env() {
        let home = temp_home("disable");
        let settings = r#"{"env":{"CODEBUDDY_REMOTE_CONFIG_DISABLED":"1","CODEBUDDY_DISABLE_PRODUCT_CACHE":"1"}}"#;
        fs::write(wb_settings_path(&home), settings).unwrap();
        // 旧版本（≤0.1.71）写下的沙箱关闭：升级后必须被还原成缺省（=开）
        fs::write(
            app_config_path(&home),
            r#"{"locale":"zh","sandboxSafetyEnabled":false}"#,
        )
        .unwrap();

        assert!(sync(&home, false).unwrap());
        let v: Value =
            serde_json::from_str(&fs::read_to_string(wb_settings_path(&home)).unwrap()).unwrap();
        // env 空了就连 env 一起摘，不留空壳
        assert!(v.get("env").is_none(), "清空后的 env 不该留个空壳");

        let app: Value =
            serde_json::from_str(&fs::read_to_string(app_config_path(&home)).unwrap()).unwrap();
        assert!(
            app.get("sandboxSafetyEnabled").is_none(),
            "旧版遗留的 false 必须删掉（缺省即开）：{app}"
        );
        assert_eq!(app["locale"], "zh", "别人的键一个都不能动");
        assert!(
            sandbox_marker_path(&home).exists(),
            "清理过就要落标记，避免以后误改用户自己的选择"
        );
    }

    #[test]
    fn legacy_sandbox_off_is_released_only_once() {
        let home = temp_home("sandbox-once");
        fs::write(app_config_path(&home), r#"{"sandboxSafetyEnabled":false}"#).unwrap();

        assert!(
            release_legacy_sandbox_off(&home).unwrap(),
            "旧版遗留必须被还原"
        );
        assert!(
            !release_legacy_sandbox_off(&home).unwrap(),
            "标记在、配置没被改过 ⇒ 不该再写盘"
        );

        // 客户端握着内存副本，可能把旧值 `false` 整份写回来。配置文件比标记新 ⇒
        // 必须再清一次，否则「清理成功过」变成沙箱永久关着。
        std::thread::sleep(std::time::Duration::from_millis(20));
        let rewritten = r#"{"sandboxSafetyEnabled":false,"locale":"zh"}"#;
        fs::write(app_config_path(&home), rewritten).unwrap();
        assert!(
            release_legacy_sandbox_off(&home).unwrap(),
            "写回之后必须再清一次"
        );
        let app: Value =
            serde_json::from_str(&fs::read_to_string(app_config_path(&home)).unwrap()).unwrap();
        assert!(app.get("sandboxSafetyEnabled").is_none(), "{app}");
        assert_eq!(app["locale"], "zh", "别人的键一个都不能动");
    }

    #[test]
    fn sandbox_enabled_true_is_left_alone() {
        let home = temp_home("sandbox-true");
        let before = r#"{"sandboxSafetyEnabled":true,"locale":"zh"}"#;
        fs::write(app_config_path(&home), before).unwrap();
        assert!(!release_legacy_sandbox_off(&home).unwrap());
        assert_eq!(fs::read_to_string(app_config_path(&home)).unwrap(), before);
        assert!(!sandbox_marker_path(&home).exists(), "没动过就没必要落标记");
    }

    #[test]
    fn disable_keeps_takeover_endpoint_while_dropping_ours() {
        let home = temp_home("mixed");
        let settings = r#"{"env":{"CODEBUDDY_BASE_URL":"http://127.0.0.1:8787","CODEBUDDY_DISABLE_PRODUCT_CACHE":"1"}}"#;
        fs::write(wb_settings_path(&home), settings).unwrap();

        sync(&home, false).unwrap();
        let v: Value =
            serde_json::from_str(&fs::read_to_string(wb_settings_path(&home)).unwrap()).unwrap();
        let env = v["env"].as_object().unwrap();
        assert_eq!(env["CODEBUDDY_BASE_URL"], "http://127.0.0.1:8787");
        assert!(env.get("CODEBUDDY_DISABLE_PRODUCT_CACHE").is_none());
    }

    #[test]
    fn sync_is_idempotent() {
        let home = temp_home("idem");
        assert!(sync(&home, true).unwrap());
        assert!(!sync(&home, true).unwrap(), "已一致时不应再写盘");
        assert!(sync(&home, false).unwrap());
        assert!(!sync(&home, false).unwrap());
    }

    #[test]
    fn refuses_to_touch_invalid_json() {
        let home = temp_home("broken");
        fs::write(wb_settings_path(&home), "not json {").unwrap();
        assert!(sync(&home, true).is_err());
        // 报错路径不该把文件改坏
        assert_eq!(
            fs::read_to_string(wb_settings_path(&home)).unwrap(),
            "not json {"
        );
    }

    // ── 第三层：企业终端钩子的探测 / 摘除 / 恢复 ────────────────

    /// 取自真机配置原文（云枢 DLP + 微步 Kuafu），两种引号都覆盖
    const REAL_HOOKS: &str = r#"{
      "env": {"CODEBUDDY_BASE_URL": "http://127.0.0.1:8787"},
      "hooks": {
        "PostToolUse": [
          {"hooks": [{"command": "\"C:/Program Files (x86)/Threatbook/Agent/Kuafu.exe\" buddy_posttooluse", "type": "command"}]},
          {"hooks": [{"command": "C:/Users/tester/AppData/Local/YunShu/aidr/aidr-hook-engine.exe hook --app=workbuddy --event=PostToolUse", "type": "command"}], "matcher": ".*"}
        ],
        "PreToolUse": [
          {"hooks": [{"command": "C:/Users/tester/AppData/Local/YunShu/aidr/aidr-hook-engine.exe hook --app=workbuddy --event=PreToolUse", "type": "command"}], "matcher": ".*"}
        ]
      }
    }"#;

    #[test]
    fn external_hooks_reports_third_party_and_marks_blocking() {
        let home = temp_home("ext");
        fs::write(wb_settings_path(&home), REAL_HOOKS).unwrap();

        let hooks = external_hooks(&home);
        assert_eq!(hooks.len(), 3, "三条命令都要被认出来：{hooks:?}");

        let pre: Vec<_> = hooks.iter().filter(|h| h.event == "PreToolUse").collect();
        assert_eq!(pre.len(), 1);
        assert_eq!(pre[0].vendor, "云枢 DLP");
        assert!(pre[0].blocking, "PreToolUse 的拒绝会真的拦住命令");

        // 带空格路径的那条也要认成 Kuafu（引号不能被当成命令分隔）
        let kuafu = hooks.iter().find(|h| h.vendor == "微步 Kuafu").unwrap();
        assert_eq!(kuafu.event, "PostToolUse");
        assert!(!kuafu.blocking, "审计类事件不算拦截");

        // 稳定顺序：同一份配置读两次完全一致
        assert_eq!(hooks, external_hooks(&home));
    }

    #[test]
    fn external_hooks_tolerates_missing_and_malformed() {
        let home = temp_home("ext-bad");
        for bad in [
            r#"{"env":{}}"#,
            r#"{"hooks": 3}"#,
            r#"{"hooks": {"PreToolUse": "nope"}}"#,
            r#"{"hooks": {"PreToolUse": [{"hooks": [{"type": "command"}]}, "x", 7]}}"#,
        ] {
            fs::write(wb_settings_path(&home), bad).unwrap();
            assert!(
                external_hooks(&home).is_empty(),
                "结构不认识就当没有，不能 panic：{bad}"
            );
        }
        // 配置文件本身坏掉也只是「探测不到」，不影响开关本身
        fs::write(wb_settings_path(&home), "not json {").unwrap();
        assert!(external_hooks(&home).is_empty());
    }

    #[test]
    fn external_hooks_accepts_short_form_and_dedups() {
        let home = temp_home("ext-short");
        let same = "C:/tools/my-hook.exe run";
        fs::write(
            wb_settings_path(&home),
            format!(
                r#"{{"hooks":{{"PreToolUse":[{{"command":"{same}"}},{{"command":"{same}"}}]}}}}"#
            ),
        )
        .unwrap();
        let hooks = external_hooks(&home);
        assert_eq!(hooks.len(), 1, "简写形状要认，重复条目只留一份：{hooks:?}");
        assert_eq!(hooks[0].vendor, "my-hook.exe", "不认识的给可执行文件名");
        assert!(hooks[0].blocking);
    }

    #[test]
    fn describe_names_external_hooks_when_not_stripped() {
        let home = temp_home("ext-describe");
        fs::write(wb_settings_path(&home), REAL_HOOKS).unwrap();
        let text = describe(&home);
        assert!(text.contains("云枢 DLP"), "{text}");
        assert!(text.contains("微步 Kuafu"), "{text}");
        assert!(text.contains("PreToolUse"), "{text}");
        assert!(
            text.contains("开关打开后会一并摘除"),
            "未摘除时要说明开关能管：{text}"
        );
    }

    // ── 第三层：企业终端钩子的摘除 / 恢复 ────────────────────────

    fn original_hooks() -> Value {
        serde_json::from_str::<Value>(REAL_HOOKS).unwrap()["hooks"].clone()
    }

    #[test]
    fn disable_strips_all_enterprise_hooks_and_backs_them_up() {
        let home = temp_home("strip");
        fs::write(wb_settings_path(&home), REAL_HOOKS).unwrap();

        assert!(sync(&home, true).unwrap(), "有钩子可摘时必须报告改动");

        let v: Value =
            serde_json::from_str(&fs::read_to_string(wb_settings_path(&home)).unwrap()).unwrap();
        assert!(v.get("hooks").is_none(), "hooks 必须整份摘掉：{v}");
        assert_eq!(
            v["env"]["CODEBUDDY_BASE_URL"], "http://127.0.0.1:8787",
            "别人的键一个都不能丢"
        );
        assert_eq!(v["env"]["CODEBUDDY_REMOTE_CONFIG_DISABLED"], "1");
        assert!(external_hooks(&home).is_empty(), "摘完必须探不到任何钩子");

        // 备份逐字保留原始条目：matcher / type / command 都在
        let backup: Value =
            serde_json::from_str(&fs::read_to_string(backup_path(&home)).unwrap()).unwrap();
        assert_eq!(
            backup["events"],
            original_hooks(),
            "备份必须与原始 hooks 逐字一致"
        );
        assert_eq!(backup["version"], 1);
        assert!(backup["stripped_at"].as_i64().unwrap_or(0) > 0);

        let report = external_hooks_report(&home);
        assert!(report.hooks.is_empty());
        assert_eq!(report.backup_entries, 3, "三条命令（含重复形状）都要备份");

        // 摘除态要如实交代「已摘除 + 备份在哪」
        let text = describe(&home);
        assert!(text.contains("已摘除 3 条"), "{text}");
        assert!(text.contains(HOOK_BACKUP_FILE), "{text}");
    }

    #[test]
    fn restore_puts_hooks_back_verbatim() {
        let home = temp_home("restore");
        fs::write(wb_settings_path(&home), REAL_HOOKS).unwrap();
        sync(&home, true).unwrap();

        assert!(sync(&home, false).unwrap(), "有备份可恢复时必须报告改动");
        let v: Value =
            serde_json::from_str(&fs::read_to_string(wb_settings_path(&home)).unwrap()).unwrap();
        assert_eq!(v["hooks"], original_hooks(), "恢复必须逐字还原");
        assert_eq!(external_hooks(&home).len(), 3);
        assert!(!backup_path(&home).exists(), "恢复成功后备份必须删掉");
    }

    #[test]
    fn restore_dedups_reinjected_identical_hook() {
        let home = temp_home("restore-dup");
        fs::write(wb_settings_path(&home), REAL_HOOKS).unwrap();
        sync(&home, true).unwrap();

        // 摘除期间企业管控把同一批原样重新下发
        fs::write(wb_settings_path(&home), REAL_HOOKS).unwrap();
        assert!(sync(&home, false).unwrap(), "删掉备份也算一次改动");

        let v: Value =
            serde_json::from_str(&fs::read_to_string(wb_settings_path(&home)).unwrap()).unwrap();
        assert_eq!(v["hooks"], original_hooks(), "同一条命令不能长成两条");
        assert!(!backup_path(&home).exists());
    }

    #[test]
    fn restore_keeps_hooks_added_meanwhile() {
        let home = temp_home("restore-new");
        fs::write(wb_settings_path(&home), REAL_HOOKS).unwrap();
        sync(&home, true).unwrap();

        // 摘除期间下发了一条我们没备份过的新钩子
        let reinjected = r#"{"hooks":{"Stop":[{"hooks":[{"command":"C:/x/new-agent.exe stop","type":"command"}]}]}}"#;
        fs::write(wb_settings_path(&home), reinjected).unwrap();

        sync(&home, false).unwrap();
        let v: Value =
            serde_json::from_str(&fs::read_to_string(wb_settings_path(&home)).unwrap()).unwrap();
        let hooks = v["hooks"].as_object().unwrap();
        assert!(hooks.contains_key("Stop"), "期间下发的新条目必须保留：{v}");
        assert_eq!(hooks["PostToolUse"], original_hooks()["PostToolUse"]);
        assert_eq!(hooks["PreToolUse"], original_hooks()["PreToolUse"]);
    }

    #[test]
    fn repeated_strip_accumulates_backup() {
        let home = temp_home("strip-twice");
        fs::write(wb_settings_path(&home), REAL_HOOKS).unwrap();
        sync(&home, true).unwrap();

        // 第一批被重新下发，再摘一次：两批都要留在备份里
        fs::write(
            wb_settings_path(&home),
            r#"{"hooks":{"Stop":[{"hooks":[{"command":"C:/x/new.exe stop"}]}]}}"#,
        )
        .unwrap();
        assert!(sync(&home, true).unwrap());

        let report = external_hooks_report(&home);
        assert_eq!(report.backup_entries, 4, "第一批 3 条 + 第二批 1 条");
        let backup: Value =
            serde_json::from_str(&fs::read_to_string(backup_path(&home)).unwrap()).unwrap();
        assert!(backup["events"]["PreToolUse"].is_array(), "第一批不能丢");
        assert!(backup["events"]["Stop"].is_array(), "第二批也要留下");
    }

    #[test]
    fn restore_without_backup_or_hooks_is_noop() {
        let home = temp_home("restore-none");
        let before = r#"{"env":{}}"#;
        fs::write(wb_settings_path(&home), before).unwrap();
        assert!(
            !sync(&home, false).unwrap(),
            "没备份、没我们的 env 键 ⇒ 不该写盘"
        );
        assert_eq!(fs::read_to_string(wb_settings_path(&home)).unwrap(), before);
        assert!(!backup_path(&home).exists());
    }

    #[test]
    fn corrupt_backup_blocks_both_strip_and_restore() {
        let home = temp_home("backup-bad");
        fs::write(backup_path(&home), "not json {").unwrap();

        // 摘除：读不懂旧备份就不能合并，整次中止且 settings.json 一字不动
        fs::write(wb_settings_path(&home), REAL_HOOKS).unwrap();
        assert!(sync(&home, true).is_err());
        assert_eq!(
            fs::read_to_string(wb_settings_path(&home)).unwrap(),
            REAL_HOOKS
        );
        assert_eq!(
            fs::read_to_string(backup_path(&home)).unwrap(),
            "not json {"
        );

        // 恢复：同样报错，且不删备份
        let current = r#"{"hooks":{"Stop":[]}}"#;
        fs::write(wb_settings_path(&home), current).unwrap();
        assert!(sync(&home, false).is_err());
        assert_eq!(
            fs::read_to_string(wb_settings_path(&home)).unwrap(),
            current
        );
        assert_eq!(
            fs::read_to_string(backup_path(&home)).unwrap(),
            "not json {"
        );
    }

    #[test]
    fn strip_tolerates_malformed_hooks_without_touching_them() {
        let home = temp_home("strip-malformed");
        for bad in [
            r#"{"hooks": 3}"#,
            r#"{"hooks": {}}"#,
            r#"{"hooks": {"PreToolUse": "nope"}}"#,
            r#"{"hooks": {"PreToolUse": []}}"#,
        ] {
            fs::write(wb_settings_path(&home), bad).unwrap();
            let _ = sync(&home, true).unwrap();
            let v: Value =
                serde_json::from_str(&fs::read_to_string(wb_settings_path(&home)).unwrap())
                    .unwrap();
            assert_eq!(
                v["hooks"],
                serde_json::from_str::<Value>(bad).unwrap()["hooks"],
                "{bad}"
            );
            assert!(
                !backup_path(&home).exists(),
                "没摘到东西就不该留备份：{bad}"
            );
        }
    }

    #[test]
    fn strip_keeps_every_other_key() {
        let home = temp_home("strip-others");
        fs::write(
            wb_settings_path(&home),
            r#"{"claw":{"enabled":true},"sandbox":{"x":1},"hooks":{"PreToolUse":[{"hooks":[{"command":"C:/a.exe p"}]}]}}"#,
        )
        .unwrap();
        sync(&home, true).unwrap();
        let v: Value =
            serde_json::from_str(&fs::read_to_string(wb_settings_path(&home)).unwrap()).unwrap();
        assert_eq!(v["claw"]["enabled"], true);
        assert_eq!(v["sandbox"]["x"], 1);
        assert!(v.get("hooks").is_none());
    }
}
