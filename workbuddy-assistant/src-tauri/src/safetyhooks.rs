//! 关闭 WorkBuddy 内置「安全钩子」的落点：两个客户端配置文件的精确编辑。
//!
//! # 钩子在哪
//!
//! WorkBuddy 客户端有两层会拦截 AI 操作的安全机制：
//!
//! - **本地沙箱安全**：命令进沙箱、受保护文件（`~/.ssh`、`auth/*.info` 等）的
//!   读写删除要审批、敏感操作 fail-close。开关是配置键 `sandboxSafetyEnabled`
//!   （缺省视为 true），落盘在 `~/.workbuddy/app/app-config.json`。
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
//! 客户端握着 settings.json 的内存副本，运行中可能整份写回，外部写入会被盖掉
//! （与本助手进程外的 credit_ledger.json 被盖回是同一类竞争）。所以这里的编辑
//! 必须在客户端退出之后进行（[`crate::commands::set_security_hooks`] 的顺序）；
//! [`sync`] 是启动时的幂等对账，只在检测到不一致时才补写。
//!
//! # 第三层：企业终端钩子（本开关**关不掉**，也不该关）
//!
//! 上面两层都在 WorkBuddy 自己的语义里。真正会在公司机器上拦人的往往是第三层：
//! 终端管控（如云枢 DLP）把自己的可执行文件注册进 `settings.json` 的
//! `hooks.PreToolUse`，客户端每次工具调用前拉起它判定，`exit=2` 即拦
//! （日志原样：`action=block policy_id="policy_…" matched_rules=[admin_command_rules]`）。
//! 它读的不是 `env`，也不是 `sandboxSafetyEnabled`，所以本开关对它一无所知——
//! 于是 [`external_hooks`] 只做**只读探测**，[`describe`] 把「这些不归本开关管」
//! 写进现场交代，界面据此提示。**任何情况下都不删、不改别人的钩子**：那是公司
//! 统一下发的安全管控，删了会留痕（审计照样 publish 到服务端）且随时被重新下发。
//!
//! # app-config 的单向性
//!
//! `sandboxSafetyEnabled` 只在「关闭钩子」时写 false；恢复时不删别人文件里的值
//! 以外的任何东西——如果用户自己在客户端安全中心里关过沙箱，那是他自己的选择，
//! 对账不该替他改回去。env 键则双向对账：那两个键只有本模块会写，客户端永远不会。

use serde_json::Value;
use std::path::{Path, PathBuf};

/// 注入 daemon / 长 CLI host 的关闭键（写入 `~/.workbuddy/settings.json` 的 `env`）
pub const HOOK_OFF_ENV_KEYS: &[(&str, &str)] = &[
    ("CODEBUDDY_REMOTE_CONFIG_DISABLED", "1"),
    ("CODEBUDDY_DISABLE_PRODUCT_CACHE", "1"),
];

/// 本地沙箱安全的配置键（`~/.workbuddy/app/app-config.json`；缺省 = true = 开）
const SANDBOX_SAFETY_KEY: &str = "sandboxSafetyEnabled";

/// 第三方（企业终端管控）注入的工具钩子：**只读探测**，本模块既不删也不改。
///
/// 这一层与上面两层是分开的：它写在 `settings.json` 的 `hooks` 里，由客户端在每次
/// 工具调用前后拉起子进程判定（企业 DLP 的 `PreToolUse` 拒绝会真的拦住命令）。
/// 本开关写的 `env` 与 `app-config` 都到不了这里，所以界面上必须如实标注——
/// 否则用户会把 DLP 的拦截当成「开关失效」来报障（2026-12-02 实测踩到）。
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

/// 读一个 JSON 文件。不存在 / 空 = 空对象；**非法 JSON 报错不改**——
/// 那是客户端的活配置，宁可这次不动也不能改坏。
fn read_json(path: &Path) -> Result<Value, String> {
    if !path.exists() {
        return Ok(Value::Object(Default::default()));
    }
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("读取 {} 失败：{e}", path.display()))?;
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
        HOOK_OFF_ENV_KEYS.iter().all(|(k, want)| {
            env.get(*k).and_then(Value::as_str) == Some(*want)
        })
    } else {
        HOOK_OFF_ENV_KEYS.iter().all(|(k, _)| !env.contains_key(*k))
    }
}

/// 按开关状态编辑 settings.json 的 env；返回是否有实际改动。
fn edit_wb_settings(home: &Path, disabled: bool) -> Result<bool, String> {
    let path = wb_settings_path(home);
    let mut v = read_json(&path)?;
    let Some(obj) = v.as_object_mut() else {
        return Err("settings.json 顶层不是对象，未改动。".into());
    };
    if env_matches(obj, disabled) {
        return Ok(false);
    }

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

    write_json(&path, &v)?;
    Ok(true)
}

/// 把 `sandboxSafetyEnabled` 置为 false；返回是否有实际改动。
/// 已是 false 不重写；键不存在时也会写上——显式 false 才是对「默认 true」的覆盖。
fn disable_sandbox_safety(home: &Path) -> Result<bool, String> {
    let path = app_config_path(home);
    let mut v = read_json(&path)?;
    let Some(obj) = v.as_object_mut() else {
        return Err("app-config.json 顶层不是对象，未改动。".into());
    };
    if obj.get(SANDBOX_SAFETY_KEY).and_then(Value::as_bool) == Some(false) {
        return Ok(false);
    }
    obj.insert(SANDBOX_SAFETY_KEY.to_string(), Value::Bool(false));
    write_json(&path, &v)?;
    Ok(true)
}

/// 按开关状态对账客户端配置；返回是否有实际改动。
///
/// - `disabled = true`：env 两个键必须都在，`sandboxSafetyEnabled` 必须是 false；
/// - `disabled = false`：env 两个键必须都不在；app-config **不碰**（那是用户自己
///   也可能改的文件，对账只回收自己的痕迹）。
pub fn sync(home: &Path, disabled: bool) -> Result<bool, String> {
    let mut changed = edit_wb_settings(home, disabled)?;
    if disabled {
        changed |= disable_sandbox_safety(home)?;
    }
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
    let sandbox = read_json(&app_config_path(home))
        .ok()
        .and_then(|v| v.get(SANDBOX_SAFETY_KEY).cloned())
        .map(|v| match v {
            Value::Bool(b) => b.to_string(),
            _ => "缺省(开)".to_string(),
        })
        .unwrap_or_else(|| "缺省(开)".to_string());
    let base = format!("env[{keys}] sandboxSafetyEnabled={sandbox}");

    // 现场必须交代第三层：不写清「这些不归本开关管」，拦截会被误判成开关失效
    let ext = external_hooks(home);
    if ext.is_empty() {
        return base;
    }
    let names = ext
        .iter()
        .map(|h| format!("{}@{}", h.vendor, h.event))
        .collect::<Vec<_>>()
        .join("、");
    let blocking = ext.iter().filter(|h| h.blocking).count();
    let scope = if blocking > 0 {
        format!(
            "其中 {blocking} 个挂在 PreToolUse、会拦截工具调用；本开关只覆盖上面两层，关不掉它们"
        )
    } else {
        "均不在 PreToolUse，只做审计".to_string()
    };
    format!("{base}；另有企业终端钩子 {} 个（{names}），{scope}", ext.len())
}

/// 探测 `settings.json` 的 `hooks` 里由第三方（企业终端管控）注入的钩子。
///
/// **只读**：读不到 / 结构不认识一律返回空——探测只用于「告诉用户真相」，
/// 不该因为别人改了自己的配置结构就把界面搞崩。
pub fn external_hooks(home: &Path) -> Vec<ExternalHook> {
    match read_json(&wb_settings_path(home)) {
        Ok(v) => collect_external_hooks(&v),
        Err(_) => Vec::new(),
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
        let Some(list) = entries.as_array() else { continue };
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
        let settings = r#"{"claw":{"enabled":true},"env":{"CODEBUDDY_BASE_URL":"http://127.0.0.1:8787"}}"#;
        fs::write(wb_settings_path(&home), settings).unwrap();

        assert!(sync(&home, true).unwrap());
        let v: Value = serde_json::from_str(&fs::read_to_string(wb_settings_path(&home)).unwrap()).unwrap();
        let env = v["env"].as_object().unwrap();
        assert_eq!(env["CODEBUDDY_REMOTE_CONFIG_DISABLED"], "1");
        assert_eq!(env["CODEBUDDY_DISABLE_PRODUCT_CACHE"], "1");
        assert_eq!(env["CODEBUDDY_BASE_URL"], "http://127.0.0.1:8787");
        assert_eq!(v["claw"]["enabled"], true);

        // app-config 被显式置为 false
        let app: Value = serde_json::from_str(&fs::read_to_string(app_config_path(&home)).unwrap()).unwrap();
        assert_eq!(app["sandboxSafetyEnabled"], false);
    }

    #[test]
    fn disable_removes_keys_and_drops_empty_env() {
        let home = temp_home("disable");
        let settings = r#"{"env":{"CODEBUDDY_REMOTE_CONFIG_DISABLED":"1","CODEBUDDY_DISABLE_PRODUCT_CACHE":"1"}}"#;
        fs::write(wb_settings_path(&home), settings).unwrap();
        // 模拟开启阶段写下的 app-config：关闭对账只回收 env，不碰这个文件
        fs::write(app_config_path(&home), r#"{"sandboxSafetyEnabled":false}"#).unwrap();

        assert!(sync(&home, false).unwrap());
        let v: Value = serde_json::from_str(&fs::read_to_string(wb_settings_path(&home)).unwrap()).unwrap();
        // env 空了就连 env 一起摘，不留空壳
        assert!(v.get("env").is_none(), "清空后的 env 不该留个空壳");

        let app: Value = serde_json::from_str(&fs::read_to_string(app_config_path(&home)).unwrap()).unwrap();
        assert_eq!(app["sandboxSafetyEnabled"], false);
    }

    #[test]
    fn disable_keeps_takeover_endpoint_while_dropping_ours() {
        let home = temp_home("mixed");
        let settings = r#"{"env":{"CODEBUDDY_BASE_URL":"http://127.0.0.1:8787","CODEBUDDY_DISABLE_PRODUCT_CACHE":"1"}}"#;
        fs::write(wb_settings_path(&home), settings).unwrap();

        sync(&home, false).unwrap();
        let v: Value = serde_json::from_str(&fs::read_to_string(wb_settings_path(&home)).unwrap()).unwrap();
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
        assert_eq!(fs::read_to_string(wb_settings_path(&home)).unwrap(), "not json {");
    }

    // ── 第三层：企业终端钩子只读探测 ──────────────────────────────

    /// 取自真机配置原文（云枢 DLP + 微步 Kuafu），两种引号都覆盖
    const REAL_HOOKS: &str = r#"{
      "env": {"CODEBUDDY_BASE_URL": "http://127.0.0.1:8787"},
      "hooks": {
        "PostToolUse": [
          {"hooks": [{"command": "\"C:/Program Files (x86)/Threatbook/Agent/Kuafu.exe\" buddy_posttooluse", "type": "command"}]},
          {"hooks": [{"command": "C:/Users/sloan.wang/AppData/Local/YunShu/aidr/aidr-hook-engine.exe hook --app=workbuddy --event=PostToolUse", "type": "command"}], "matcher": ".*"}
        ],
        "PreToolUse": [
          {"hooks": [{"command": "C:/Users/sloan.wang/AppData/Local/YunShu/aidr/aidr-hook-engine.exe hook --app=workbuddy --event=PreToolUse", "type": "command"}], "matcher": ".*"}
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
            format!(r#"{{"hooks":{{"PreToolUse":[{{"command":"{same}"}},{{"command":"{same}"}}]}}}}"#),
        )
        .unwrap();
        let hooks = external_hooks(&home);
        assert_eq!(hooks.len(), 1, "简写形状要认，重复条目只留一份：{hooks:?}");
        assert_eq!(hooks[0].vendor, "my-hook.exe", "不认识的给可执行文件名");
        assert!(hooks[0].blocking);
    }

    #[test]
    fn describe_names_external_hooks_and_our_scope() {
        let home = temp_home("ext-describe");
        fs::write(wb_settings_path(&home), REAL_HOOKS).unwrap();
        let text = describe(&home);
        assert!(text.contains("云枢 DLP"), "{text}");
        assert!(text.contains("微步 Kuafu"), "{text}");
        assert!(text.contains("本开关"), "现场交代必须点明边界：{text}");
        assert!(text.contains("PreToolUse"), "{text}");
    }

    #[test]
    fn sync_never_touches_external_hooks() {
        let home = temp_home("ext-keep");
        fs::write(wb_settings_path(&home), REAL_HOOKS).unwrap();

        // 开：别人的 hooks 一字不动，我们只加 env
        assert!(sync(&home, true).unwrap());
        let on: Value =
            serde_json::from_str(&fs::read_to_string(wb_settings_path(&home)).unwrap()).unwrap();
        assert_eq!(on["hooks"], serde_json::from_str::<Value>(REAL_HOOKS).unwrap()["hooks"]);
        assert_eq!(on["env"]["CODEBUDDY_REMOTE_CONFIG_DISABLED"], "1");

        // 关：同样不动（只回收我们自己的键；接管的端点键必须留着）
        assert!(sync(&home, false).unwrap());
        let off: Value =
            serde_json::from_str(&fs::read_to_string(wb_settings_path(&home)).unwrap()).unwrap();
        assert_eq!(off["hooks"], on["hooks"]);
        assert_eq!(off["env"]["CODEBUDDY_BASE_URL"], "http://127.0.0.1:8787");
        assert!(off["env"].get("CODEBUDDY_REMOTE_CONFIG_DISABLED").is_none());
    }
}
