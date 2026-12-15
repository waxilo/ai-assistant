//! 一键接入 Codex：改写 `~/.codex/config.toml` + 生成模型目录。
//!
//! 与 workbuddy2api 同款做法：用 `toml_edit` 做**保留格式**的定点修改
//! （只碰 `model_provider` / `model_catalog_json` / `model` 三个顶层键、
//! `[model_providers.doubao2api]` 一张表，以及 `[features]` / `[analytics]` 里
//! 几个受管开关），其余注释、键序、字面量原样保留。
//!
//! 差异：模型目录来自豆包网页下发的模型清单（`catalog::models()`），
//! provider 指向本网关的 `/v1`，`wire_api = "responses"`。
//!
//! 注意：豆包上游是纯文本对话，没有 tools / function_call，Codex 的工具调用
//! 无法真正执行 —— 这条限制在 README 与界面上都写明。

use crate::doubao::catalog;
use serde::Serialize;
use std::path::{Path, PathBuf};
use toml_edit::{DocumentMut, Item, Table};

/// 写进 `config.toml` 的 provider id
pub const PROVIDER_ID: &str = "doubao2api";
/// 模型目录文件名（相对 `~/.codex`）
pub const CATALOG_FILE: &str = "doubao2api-model-catalog.json";
/// 备份文件名（相对应用数据目录）
pub const BACKUP_FILE: &str = "codex-config.bak.toml";

/// 接入时必须关掉的 feature 开关（`(键, 值)`，写进 `[features]`）。
///
/// 这些开关背后都要 ChatGPT 账号、都要打 `chatgpt.com`；本网关给的是本地
/// provider，这些请求注定失败，经企业代理时表现为「一直正在思考」。
pub const DISABLED_FEATURES: [(&str, &str); 3] = [
    ("apps", "false"),
    ("tool_suggest", "false"),
    ("remote_plugin", "false"),
];

/// 同样受管、但要写进独立表的开关（`(表名, 键, 值)`）。
pub const DISABLED_TABLES: [(&str, &str, &str); 1] = [("analytics", "enabled", "false")];

/// catalog 里声明的上下文窗口（上游不公开，128k 是保守估计）。
const CONTEXT_WINDOW: u32 = 128_000;

/// 每条模型的系统提示（刻意最短，避免与 Codex 自带 agent 提示打架）。
const BASE_INSTRUCTIONS: &str =
    "You are Codex, a coding agent. You and the user share the same workspace and collaborate to achieve the user's goals.";

#[derive(Clone, Default, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexState {
    /// `~/.codex` 目录是否存在（没装 Codex 就没得接）
    pub found: bool,
    pub config_path: String,
    /// `model_provider` 是否已指向本网关
    pub connected: bool,
    /// provider 段里声明的 base_url
    pub base_url: String,
    /// 当前 `model` 顶层键
    pub model: String,
    /// 我们写进 `model_catalog_json` 的模型 slug
    pub catalog_models: Vec<String>,
}

/// Codex 的配置目录。支持官方的 `CODEX_HOME` 覆盖。
fn codex_home() -> Option<PathBuf> {
    if let Ok(v) = std::env::var("CODEX_HOME") {
        if !v.trim().is_empty() {
            return Some(PathBuf::from(v));
        }
    }
    home_dir().map(|h| h.join(".codex"))
}

/// 用户主目录（Windows 下 `USERPROFILE` 优先）。
fn home_dir() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
}

/// 读当前接入状态（不写任何东西）
pub fn state() -> CodexState {
    match codex_home() {
        Some(home) => state_at(&home),
        None => CodexState::default(),
    }
}

fn state_at(home: &Path) -> CodexState {
    let config = home.join("config.toml");
    let mut st = CodexState {
        found: home.is_dir(),
        config_path: config.display().to_string(),
        ..Default::default()
    };
    if !st.found {
        return st;
    }
    let text = std::fs::read_to_string(&config).unwrap_or_default();
    if let Ok(doc) = parse_config(&text) {
        st.connected = top_level_str(&doc, "model_provider").as_deref() == Some(PROVIDER_ID);
        st.base_url = provider_base_url(&doc).unwrap_or_default();
        st.model = top_level_str(&doc, "model").unwrap_or_default();
    }
    st.catalog_models = catalog_slugs(
        &std::fs::read_to_string(home.join(CATALOG_FILE)).unwrap_or_default(),
    );
    st
}

fn catalog_slugs(json: &str) -> Vec<String> {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(json) else {
        return Vec::new();
    };
    v.get("models")
        .and_then(|m| m.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|m| m.get("slug").and_then(|s| s.as_str()))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// 接入：改 provider 段 + 三个顶层键 + 写模型目录。
pub fn connect(
    port: u16,
    key: &str,
    model: &str,
    models: &[(String, String)],
    backup_dir: &Path,
) -> Result<CodexState, String> {
    let home = codex_home().ok_or("找不到用户主目录，无法定位 Codex 配置")?;
    connect_in(&home, port, key, model, models, backup_dir)
}

fn connect_in(
    home: &Path,
    port: u16,
    key: &str,
    model: &str,
    models: &[(String, String)],
    backup_dir: &Path,
) -> Result<CodexState, String> {
    if !home.is_dir() {
        return Err(format!(
            "没有找到 Codex 配置目录（{}）。请先安装并运行一次 Codex。",
            home.display()
        ));
    }
    if models.is_empty() {
        return Err("至少要勾选一个模型：模型目录是空的，Codex 里就一个模型都选不出来".into());
    }
    let model = model.trim();
    if !model.is_empty() && !models.iter().any(|(s, _)| s == model) {
        return Err(format!(
            "模型 `{model}` 不在已勾选的模型里（模型清单可能刚变过），请刷新模型列表后重选"
        ));
    }
    let config = home.join("config.toml");
    let original = std::fs::read_to_string(&config).unwrap_or_default();
    let mut doc = parse_config(&original)?;

    // 只在首次接入时备份：重复接入会把「原件」覆盖成「改过的」，断开就恢复不回去
    let backup = backup_dir.join(BACKUP_FILE);
    if !backup.exists() {
        if let Some(p) = backup.parent() {
            let _ = std::fs::create_dir_all(p);
        }
        std::fs::write(&backup, &original).map_err(|e| format!("备份 Codex 配置失败：{e}"))?;
    }

    let catalog = build_catalog(models, model);
    std::fs::write(home.join(CATALOG_FILE), catalog)
        .map_err(|e| format!("写模型目录失败：{e}"))?;

    apply_disabled_features(&mut doc)?;
    upsert_provider(&mut doc, port, key)?;
    set_top_level(&mut doc, "model_provider", PROVIDER_ID);
    set_top_level(&mut doc, "model_catalog_json", CATALOG_FILE);
    if !model.is_empty() {
        set_top_level(&mut doc, "model", model);
    }
    std::fs::write(&config, doc.to_string()).map_err(|e| format!("写 Codex 配置失败：{e}"))?;

    let st = state_at(home);
    if !st.connected {
        return Err("写入完成但回读发现未生效，请检查 config.toml 是否可写".into());
    }
    Ok(st)
}

/// 断开：删 provider 段，三个顶层键与受管开关按备份恢复原值。
pub fn disconnect(backup_dir: &Path) -> Result<CodexState, String> {
    let home = codex_home().ok_or("找不到用户主目录，无法定位 Codex 配置")?;
    disconnect_in(&home, backup_dir)
}

fn disconnect_in(home: &Path, backup_dir: &Path) -> Result<CodexState, String> {
    if !home.is_dir() {
        return Err(format!("没有找到 Codex 配置目录（{}）", home.display()));
    }
    let config = home.join("config.toml");
    let text = std::fs::read_to_string(&config).unwrap_or_default();
    let mut doc = parse_config(&text)?;
    remove_provider(&mut doc);

    let backup = backup_dir.join(BACKUP_FILE);
    let orig_text = std::fs::read_to_string(&backup).unwrap_or_default();
    let orig = parse_config(&orig_text).unwrap_or_default();
    for key in ["model_provider", "model_catalog_json", "model"] {
        match orig.get(key) {
            Some(item) => {
                doc.insert(key, item.clone());
            }
            None => {
                doc.remove(key);
            }
        }
    }
    restore_disabled_features(&mut doc, &orig)?;
    std::fs::write(&config, doc.to_string()).map_err(|e| format!("写 Codex 配置失败：{e}"))?;
    let _ = std::fs::remove_file(home.join(CATALOG_FILE));
    Ok(state_at(home))
}

/// 按用户勾选过滤豆包模型清单，得到要写进模型目录的子集。
///
/// 顺序沿用上游清单：勾选顺序是「点了几下」的产物，拿它排目录会让 Codex 的
/// `/model` 列表按点击先后乱跳。勾了清单里没有的模型 → 报错，不静默丢弃。
pub fn pick_models(all: &[crate::doubao::protocol::ModelInfo], picked: &[String]) -> Result<Vec<(String, String)>, String> {
    if picked.is_empty() {
        return Err("至少要勾选一个模型".into());
    }
    let unknown: Vec<&str> = picked
        .iter()
        .map(String::as_str)
        .filter(|p| !all.iter().any(|m| m.id == *p))
        .collect();
    if !unknown.is_empty() {
        return Err(format!(
            "这些模型不在清单里了：{}（点「刷新模型」重新拉一次）",
            unknown.join("、")
        ));
    }
    Ok(all
        .iter()
        .filter(|m| picked.iter().any(|p| *p == m.id))
        .map(|m| (m.id.clone(), m.label.clone()))
        .collect())
}

fn provider_table(port: u16, key: &str) -> Table {
    let mut table = Table::new();
    // 用 127.0.0.1 而不是 localhost：Windows 上 localhost 可能先解析到 ::1
    table.insert("name", toml_edit::value("Doubao2API"));
    table.insert(
        "base_url",
        toml_edit::value(format!("http://127.0.0.1:{port}/v1")),
    );
    table.insert("wire_api", toml_edit::value("responses"));
    table.insert("experimental_bearer_token", toml_edit::value(key));
    table
}

/// 生成 Codex 的 `model_catalog_json`。
pub fn build_catalog(models: &[(String, String)], default_model: &str) -> String {
    let items: Vec<serde_json::Value> = models
        .iter()
        .enumerate()
        .map(|(i, (slug, name))| {
            let priority = if slug == default_model { 0 } else { 1000 + i as i64 };
            serde_json::json!({
                "slug": slug,
                "display_name": if name.trim().is_empty() { slug } else { name },
                "description": format!("Doubao2API 本地网关 · {slug}"),
                "base_instructions": BASE_INSTRUCTIONS,
                "context_window": CONTEXT_WINDOW,
                "max_context_window": CONTEXT_WINDOW,
                "effective_context_window_percent": 95,
                "truncation_policy": { "mode": "tokens", "limit": CONTEXT_WINDOW },
                "priority": priority,
                "visibility": "list",
                "supported_in_api": true,
                // 豆包网页协议这里只走文本，不发图片
                "input_modalities": ["text"],
                "supports_parallel_tool_calls": false,
                "supports_reasoning_summaries": false,
                "supports_search_tool": false,
                "supports_image_detail_original": false,
                "support_verbosity": false,
                "default_verbosity": serde_json::Value::Null,
                "default_reasoning_level": serde_json::Value::Null,
                "supported_reasoning_levels": [],
                "apply_patch_tool_type": serde_json::Value::Null,
                "shell_type": "shell_command",
                "experimental_supported_tools": [],
                "additional_speed_tiers": [],
                "service_tiers": [],
                "availability_nux": serde_json::Value::Null,
                "upgrade": serde_json::Value::Null,
            })
        })
        .collect();
    serde_json::json!({ "models": items }).to_string()
}

// ---------------------------------------------------------------------------
// TOML 编辑（纯函数，全部可测）
// ---------------------------------------------------------------------------

fn parse_config(text: &str) -> Result<DocumentMut, String> {
    text.parse::<DocumentMut>()
        .map_err(|e| format!("Codex 配置不是有效的 TOML：{e}"))
}

fn top_level_str(doc: &DocumentMut, key: &str) -> Option<String> {
    doc.get(key).and_then(Item::as_str).map(str::to_string)
}

fn provider_base_url(doc: &DocumentMut) -> Option<String> {
    doc.get("model_providers")
        .and_then(Item::as_table)
        .and_then(|t| t.get(PROVIDER_ID))
        .and_then(Item::as_table)
        .and_then(|t| t.get("base_url"))
        .and_then(Item::as_str)
        .map(str::to_string)
}

fn set_top_level(doc: &mut DocumentMut, key: &str, val: &str) {
    doc.insert(key, toml_edit::value(val));
}

/// 整段替换 `[model_providers.doubao2api]`；别的 provider 原样保留。
fn upsert_provider(doc: &mut DocumentMut, port: u16, key: &str) -> Result<(), String> {
    let providers = doc
        .entry("model_providers")
        .or_insert(Item::Table(Table::new()))
        .as_table_mut()
        .ok_or("Codex 配置里的 model_providers 不是表，无法写入网关 provider")?;
    providers.insert(PROVIDER_ID, Item::Table(provider_table(port, key)));
    Ok(())
}

fn remove_provider(doc: &mut DocumentMut) {
    let empty = {
        let Some(providers) = doc.get_mut("model_providers").and_then(Item::as_table_mut) else {
            return;
        };
        providers.remove(PROVIDER_ID);
        providers.is_empty()
    };
    if empty {
        doc.remove("model_providers");
    }
}

fn set_table_key(doc: &mut DocumentMut, table: &str, key: &str, val: Item) -> Result<(), String> {
    let t = doc
        .entry(table)
        .or_insert(Item::Table(Table::new()))
        .as_table_mut()
        .ok_or_else(|| format!("Codex 配置里的 [{table}] 不是表"))?;
    t.insert(key, val);
    Ok(())
}

fn drop_table_key(doc: &mut DocumentMut, table: &str, key: &str) {
    let empty = {
        let Some(t) = doc.get_mut(table).and_then(Item::as_table_mut) else {
            return;
        };
        t.remove(key);
        t.is_empty()
    };
    if empty {
        doc.remove(table);
    }
}

fn apply_disabled_features(doc: &mut DocumentMut) -> Result<(), String> {
    for &(key, val) in DISABLED_FEATURES.iter() {
        set_table_key(doc, "features", key, toml_edit::value(val == "true"))?;
    }
    for &(table, key, val) in DISABLED_TABLES.iter() {
        set_table_key(doc, table, key, toml_edit::value(val == "true"))?;
    }
    Ok(())
}

fn restore_table_key(
    doc: &mut DocumentMut,
    orig: &DocumentMut,
    table: &str,
    key: &str,
) -> Result<(), String> {
    let original = orig
        .get(table)
        .and_then(Item::as_table)
        .and_then(|t| t.get(key))
        .cloned();
    match original {
        Some(item) => set_table_key(doc, table, key, item),
        None => {
            drop_table_key(doc, table, key);
            Ok(())
        }
    }
}

fn restore_disabled_features(doc: &mut DocumentMut, orig: &DocumentMut) -> Result<(), String> {
    for &(key, _) in DISABLED_FEATURES.iter() {
        restore_table_key(doc, orig, "features", key)?;
    }
    for &(table, key, _) in DISABLED_TABLES.iter() {
        restore_table_key(doc, orig, table, key)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn real_config() -> String {
        r#"model_reasoning_effort = "high"
model_provider = "kiro2api"
model_catalog_json = "kiro2api-model-catalog.json"
model = "gpt-5.6-luna"
notify = [ "C:\\Users\\someone\\codex-computer-use.exe", "turn-ended" ]

[model_providers.custom]
name = "My Codex"
base_url = "https://example.com/v1"
wire_api = "responses"
requires_openai_auth = true

[model_providers.kiro2api]
name = "kiro2api"
base_url = "http://127.0.0.1:5680/openai/v1"
wire_api = "responses"
experimental_bearer_token = "k2a-xxx"

[windows]
sandbox = "elevated"

[plugins."browser@openai-bundled"]
enabled = true
"#
        .to_string()
    }

    fn parse(text: &str) -> DocumentMut {
        parse_config(text).expect("测试配置必须是有效 TOML")
    }

    #[test]
    fn state_reads_top_level_and_provider_table() {
        let doc = parse(
            "model = \"outer\"\nmodel_provider = \"doubao2api\"\n\
             [model_providers.doubao2api]\nbase_url = \"http://127.0.0.1:8790/v1\"\n",
        );
        assert_eq!(top_level_str(&doc, "model").as_deref(), Some("outer"));
        assert_eq!(
            top_level_str(&doc, "model_provider").as_deref(),
            Some(PROVIDER_ID)
        );
        assert_eq!(
            provider_base_url(&doc).as_deref(),
            Some("http://127.0.0.1:8790/v1")
        );
    }

    #[test]
    fn upsert_provider_replaces_only_that_table() {
        let mut doc = parse(&real_config());
        upsert_provider(&mut doc, 8790, "sk-doubao-test").unwrap();
        let out = doc.to_string();
        assert!(out.contains("[model_providers.doubao2api]"));
        assert!(out.contains("base_url = \"http://127.0.0.1:8790/v1\""));
        assert!(out.contains("experimental_bearer_token = \"sk-doubao-test\""));
        assert!(out.contains("[model_providers.custom]"));
        assert!(out.contains("[model_providers.kiro2api]"));
        assert!(out.contains("[plugins.\"browser@openai-bundled\"]"));
    }

    #[test]
    fn provider_table_pins_ipv4_loopback_and_responses_wire_api() {
        let b = provider_table(8790, "sk-doubao").to_string();
        assert!(b.contains("http://127.0.0.1:8790/v1"));
        assert!(!b.contains("localhost"));
        assert!(b.contains("wire_api = \"responses\""));
    }

    #[test]
    fn catalog_has_one_entry_per_model_with_default_first() {
        let models = vec![
            ("doubao".to_string(), "Doubao".to_string()),
            ("kimi-k3-1-pro".to_string(), "Kimi".to_string()),
        ];
        let v: serde_json::Value =
            serde_json::from_str(&build_catalog(&models, "kimi-k3-1-pro")).unwrap();
        let arr = v["models"].as_array().unwrap();
        assert_eq!(arr.len(), 2);
        let kimi = arr.iter().find(|m| m["slug"] == "kimi-k3-1-pro").unwrap();
        let db = arr.iter().find(|m| m["slug"] == "doubao").unwrap();
        assert!(kimi["priority"].as_i64().unwrap() < db["priority"].as_i64().unwrap());
        assert_eq!(db["display_name"], "Doubao");
    }

    #[test]
    fn apply_and_restore_disabled_features_is_symmetric() {
        let orig = parse("[features]\napps = true\nmulti_agent = true\n");
        let mut doc = parse("[features]\napps = true\nmulti_agent = true\n");
        apply_disabled_features(&mut doc).unwrap();
        let out = doc.to_string();
        assert!(out.contains("apps = false"));
        assert!(out.contains("tool_suggest = false"));
        assert!(out.contains("remote_plugin = false"));
        assert!(out.contains("[analytics]"));
        assert!(out.contains("multi_agent = true"));
        restore_disabled_features(&mut doc, &orig).unwrap();
        let back = doc.to_string();
        assert!(back.contains("apps = true"));
        assert!(!back.contains("apps = false"));
    }

    #[test]
    fn file_round_trip_restores_the_original_config() {
        let base = std::env::temp_dir().join(format!(
            "doubao2api_codex_roundtrip-{}",
            uuid::Uuid::new_v4()
        ));
        let home = base.join("codex");
        let data = base.join("appdata");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        let orig = real_config();
        std::fs::write(home.join("config.toml"), &orig).unwrap();

        let models = vec![
            ("doubao".to_string(), "Doubao".to_string()),
            ("kimi-k3-1-pro".to_string(), "Kimi".to_string()),
        ];
        assert!(!state_at(&home).connected);
        let st = connect_in(&home, 8790, "sk-doubao", "doubao", &models, &data).expect("接入失败");
        assert!(st.connected);
        assert_eq!(st.base_url, "http://127.0.0.1:8790/v1");
        assert_eq!(st.catalog_models.len(), 2);

        // 重复接入不能覆盖最初那份备份
        connect_in(&home, 8791, "sk-doubao2", "kimi-k3-1-pro", &models, &data).unwrap();
        let backup = std::fs::read_to_string(data.join(BACKUP_FILE)).unwrap();
        assert_eq!(backup, orig, "备份被覆盖成改过的版本，断开就恢复不回去了");

        let st = disconnect_in(&home, &data).expect("断开失败");
        assert!(!st.connected);
        let back = std::fs::read_to_string(home.join("config.toml")).unwrap();
        assert!(!back.contains("doubao2api"), "断开后不该留痕迹：\n{back}");
        assert!(back.contains("model_provider = \"kiro2api\""));
        assert!(back.contains("model = \"gpt-5.6-luna\""));
        assert!(!back.contains("[features]"), "原文件没有 [features]，断开后不该多出一张空表");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn connect_writes_a_codex_runnable_config_on_an_empty_home() {
        let base = std::env::temp_dir().join(format!(
            "doubao2api_codex_fresh-{}",
            uuid::Uuid::new_v4()
        ));
        let home = base.join("codex");
        std::fs::create_dir_all(&home).unwrap();
        let models = vec![("doubao".to_string(), "Doubao".to_string())];

        let st = connect_in(&home, 8791, "sk-doubao-fresh", "doubao", &models, &base)
            .expect("空目录也应能接入");
        assert!(st.found && st.connected);
        assert_eq!(st.model, "doubao");
        assert_eq!(st.catalog_models, vec!["doubao".to_string()]);

        let doc = parse(&std::fs::read_to_string(home.join("config.toml")).unwrap());
        assert_eq!(top_level_str(&doc, "model_provider").as_deref(), Some(PROVIDER_ID));
        assert_eq!(top_level_str(&doc, "model_catalog_json").as_deref(), Some(CATALOG_FILE));
        assert_eq!(top_level_str(&doc, "model").as_deref(), Some("doubao"));
        let provider = doc["model_providers"][PROVIDER_ID].as_table().unwrap();
        assert_eq!(provider["wire_api"].as_str(), Some("responses"));
        assert_eq!(provider["base_url"].as_str(), Some("http://127.0.0.1:8791/v1"));
        assert_eq!(provider["experimental_bearer_token"].as_str(), Some("sk-doubao-fresh"));
        let features = doc["features"].as_table().unwrap();
        assert_eq!(features["apps"].as_bool(), Some(false));
        assert_eq!(features["tool_suggest"].as_bool(), Some(false));
        assert_eq!(features["remote_plugin"].as_bool(), Some(false));
        assert_eq!(doc["analytics"]["enabled"].as_bool(), Some(false));
        assert!(home.join(CATALOG_FILE).is_file());

        let st = disconnect_in(&home, &base).unwrap();
        assert!(!st.connected);
        let back = std::fs::read_to_string(home.join("config.toml")).unwrap();
        assert!(!back.contains("doubao2api"), "断开后不该留痕迹：\n{back}");
        assert!(!home.join(CATALOG_FILE).exists());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn rejecting_a_model_outside_the_catalog_writes_nothing() {
        let base = std::env::temp_dir().join(format!(
            "doubao2api_codex_bad_model-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&base).unwrap();
        std::fs::write(base.join("config.toml"), "model = \"old\"\n").unwrap();
        let models = vec![("a".to_string(), "A".to_string())];
        let err = connect_in(&base, 8790, "k", "not-in-list", &models, &base).unwrap_err();
        assert!(err.contains("不在已勾选的模型里"), "{err}");
        let after = std::fs::read_to_string(base.join("config.toml")).unwrap();
        assert_eq!(after, "model = \"old\"\n");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn missing_codex_dir_is_a_clear_error() {
        let base = std::env::temp_dir().join(format!(
            "doubao2api_codex_missing-{}",
            uuid::Uuid::new_v4()
        ));
        let err = connect_in(&base, 8790, "k", "m", &[], &base).unwrap_err();
        assert!(err.contains("没有找到 Codex 配置目录"), "{err}");
    }

    #[test]
    fn state_serializes_camel_case_keys() {
        let st = CodexState {
            found: true,
            config_path: "~/.codex".into(),
            connected: true,
            base_url: "http://127.0.0.1:8790/v1".into(),
            model: "doubao".into(),
            catalog_models: vec!["doubao".into()],
        };
        let v = serde_json::to_value(&st).unwrap();
        assert_eq!(v["catalogModels"][0], "doubao");
        assert_eq!(v["configPath"], "~/.codex");
        assert_eq!(v["baseUrl"], "http://127.0.0.1:8790/v1");
        assert!(v.get("catalog_models").is_none());
    }
}
