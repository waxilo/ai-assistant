//! 一键接入 Qoder：写 `~/.qoder-cn/settings.json` / `~/.qoder/settings.json`
//! 的自定义 provider（type = openai-compatible，protocol = openai）。
//!
//! Qoder 的自定义模型是 BYOK：`providers` 里存 providerId → 端点 / Key / 模型清单，
//! 请求路径为 `<baseUrl>/chat/completions`，所以 baseUrl 用 `http://127.0.0.1:<port>/v1`。
//! 只新增/删除自己那一条，其余键原样保留；写之前把原文件备份到应用数据目录。

use crate::doubao::{accounts, catalog, State};
use crate::logs;
use serde::Serialize;
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;

const PROVIDER_NAME: &str = "Doubao2API";
const STATE_FILE: &str = "qoder.json";
const MAX_OUTPUT_TOKENS: u32 = 8192;
const DEFAULT_CONTEXT: u32 = 128_000;

#[derive(Serialize, Clone, Debug, Default)]
pub struct QoderState {
    pub detected: bool,
    pub connected: bool,
    /// 已接入但网关地址 / Key 变了，需要重新接一次
    pub stale: bool,
    pub paths: Vec<String>,
    pub provider_id: String,
    pub base_url: String,
    pub model_count: usize,
}

fn home() -> Result<PathBuf, String> {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .ok_or_else(|| "找不到用户目录".to_string())
}

/// Qoder 两个客户端的设置文件（只返回目录已存在的）。
fn settings_paths() -> Vec<PathBuf> {
    let Ok(home) = home() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for dir in [".qoder-cn", ".qoder"] {
        let base = home.join(dir);
        if base.is_dir() {
            out.push(base.join("settings.json"));
        }
    }
    out
}

fn load_state(dir: &Path) -> Value {
    std::fs::read(dir.join(STATE_FILE))
        .ok()
        .and_then(|raw| serde_json::from_slice::<Value>(&raw).ok())
        .unwrap_or_else(|| json!({}))
}

fn save_state(dir: &Path, state: &Value) {
    if let Ok(raw) = serde_json::to_vec_pretty(state) {
        let _ = std::fs::write(dir.join(STATE_FILE), raw);
    }
}

fn provider_id(state: &Arc<State>) -> String {
    let mut v = load_state(&state.dir);
    if let Some(id) = v.get("provider_id").and_then(|x| x.as_str()) {
        if !id.is_empty() {
            return id.to_string();
        }
    }
    let id = format!("qoder-custom-{}", uuid::Uuid::new_v4());
    v["provider_id"] = json!(id);
    save_state(&state.dir, &v);
    id
}

pub fn base_url(port: u16) -> String {
    format!("http://127.0.0.1:{port}/v1")
}

fn read_json(path: &Path) -> Result<Value, String> {
    match std::fs::read(path) {
        Ok(raw) => serde_json::from_slice(&raw).map_err(|e| format!("解析 {} 失败：{e}", path.display())),
        Err(_) => Ok(json!({})),
    }
}

fn entry_of(v: &Value, id: &str) -> Option<Value> {
    v.get("providers")?.get(id).cloned()
}

pub fn status(state: &Arc<State>) -> QoderState {
    let paths = settings_paths();
    let id = provider_id(state);
    let settings = state.settings.lock().unwrap().clone();
    let expected = base_url(settings.gateway_port);
    let mut out = QoderState {
        detected: !paths.is_empty(),
        provider_id: id.clone(),
        base_url: expected.clone(),
        paths: paths.iter().map(|p| p.display().to_string()).collect(),
        ..Default::default()
    };
    for p in &paths {
        let Ok(v) = read_json(p) else {
            continue;
        };
        if let Some(e) = entry_of(&v, &id) {
            let same_key = e.get("apiKey").and_then(|x| x.as_str()) == Some(&settings.gateway_api_key);
            let same_url = e.get("baseUrl").and_then(|x| x.as_str()) == Some(&expected);
            out.model_count = e
                .get("models")
                .and_then(|x| x.as_array())
                .map(|a| a.len())
                .unwrap_or(0);
            out.connected = same_key && same_url && out.model_count > 0;
            out.stale = !out.connected;
            return out;
        }
    }
    out
}

/// 写入 provider。`ids` 为空时使用整个目录；`default_model` 必须是 `ids` 之一。
pub fn connect(
    state: &Arc<State>,
    ids: Vec<String>,
    default_model: &str,
) -> Result<QoderState, String> {
    let settings = state.settings.lock().unwrap().clone();
    if !settings.gateway_enabled {
        return Err("网关未开启，先开启网关再接入".into());
    }
    let paths = settings_paths();
    if paths.is_empty() {
        return Err("未检测到 Qoder（~/.qoder-cn 或 ~/.qoder）".into());
    }
    let all = catalog::models();
    let picked: Vec<_> = if ids.is_empty() {
        all
    } else {
        all.into_iter().filter(|m| ids.iter().any(|id| id == &m.id)).collect()
    };
    if picked.is_empty() {
        return Err("至少选择一个模型".into());
    }
    if !picked.iter().any(|m| m.id == default_model) {
        return Err(format!("默认模型 {default_model} 不在所选模型里"));
    }

    let id = provider_id(state);
    let url = base_url(settings.gateway_port);
    let models: Vec<Value> = picked
        .iter()
        .map(|m| {
            let window = m
                .model_extra_params
                .get("total_window_size")
                .and_then(|x| x.as_str())
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or(DEFAULT_CONTEXT);
            json!({
                "model": m.id,
                "displayName": m.label,
                "contextWindow": window,
                "maxOutputTokens": MAX_OUTPUT_TOKENS,
                "capabilities": {
                    "thinking": {"modes": [], "supportedEffortLevels": [], "supportsEffort": false},
                    "vision": false
                }
            })
        })
        .collect();

    let provider = json!({
        "apiKey": settings.gateway_api_key,
        "authType": "bearer",
        "baseUrl": url,
        "displayName": PROVIDER_NAME,
        "model": default_model,
        "models": models,
        "protocol": "openai",
        "type": "openai-compatible"
    });

    let mut wrote = 0;
    for path in &paths {
        let mut v = read_json(path)?;
        if !v.is_object() {
            return Err(format!("{} 不是 JSON 对象，已跳过", path.display()));
        }
        backup_once(state, path);
        let root = v.as_object_mut().unwrap();
        let providers = root
            .entry("providers")
            .or_insert_with(|| Value::Object(Map::new()));
        if !providers.is_object() {
            *providers = Value::Object(Map::new());
        }
        providers
            .as_object_mut()
            .unwrap()
            .insert(id.clone(), provider.clone());
        let text = serde_json::to_string_pretty(&v).map_err(|e| e.to_string())?;
        accounts::write_atomic(path, &text).map_err(|e| format!("写入 {} 失败：{e}", path.display()))?;
        wrote += 1;
    }
    if wrote == 0 {
        return Err("没有可写入的 Qoder 设置文件".into());
    }

    logs::push(
        &state.dir,
        logs::CAT_SYSTEM,
        "",
        &format!("Qoder 接入完成：{} 个模型", picked.len()),
        true,
    );
    Ok(status(state))
}

/// 只删除自己写入的 provider，其他配置原样保留。
pub fn disconnect(state: &Arc<State>) -> Result<QoderState, String> {
    let id = provider_id(state);
    for path in settings_paths() {
        let Ok(mut v) = read_json(&path) else {
            continue;
        };
        let Some(root) = v.as_object_mut() else {
            continue;
        };
        let mut changed = false;
        if let Some(providers) = root.get_mut("providers").and_then(|x| x.as_object_mut()) {
            if providers.remove(&id).is_some() {
                changed = true;
            }
            // 兜底：id 文件丢了时，按显示名清掉本应用的条目。
            let fallback: Vec<String> = providers
                .iter()
                .filter(|(_, e)| e.get("displayName").and_then(|x| x.as_str()) == Some(PROVIDER_NAME))
                .map(|(k, _)| k.clone())
                .collect();
            for k in fallback {
                providers.remove(&k);
                changed = true;
            }
            if changed && providers.is_empty() {
                root.remove("providers");
            }
        }
        if changed {
            let text = serde_json::to_string_pretty(&v).map_err(|e| e.to_string())?;
            accounts::write_atomic(&path, &text)
                .map_err(|e| format!("写入 {} 失败：{e}", path.display()))?;
        }
    }
    logs::push(&state.dir, logs::CAT_SYSTEM, "", "Qoder 接入已断开", true);
    Ok(status(state))
}

fn backup_once(state: &Arc<State>, path: &Path) {
    let slug = path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|s| s.to_str())
        .unwrap_or("qoder")
        .trim_start_matches('.');
    let name = format!("{slug}-settings.bak.json");
    let dest = state.dir.join(name);
    if dest.exists() {
        return;
    }
    if let Ok(raw) = std::fs::read(path) {
        let _ = std::fs::write(dest, raw);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_entry_shape() {
        let v = json!({
            "apiKey": "sk",
            "authType": "bearer",
            "baseUrl": "http://127.0.0.1:8791/v1",
            "displayName": PROVIDER_NAME,
            "model": "doubao",
            "models": [{"model": "doubao"}],
            "protocol": "openai",
            "type": "openai-compatible"
        });
        assert_eq!(v["protocol"], "openai");
        assert_eq!(v["type"], "openai-compatible");
        assert_eq!(v["baseUrl"], "http://127.0.0.1:8791/v1");
    }

    #[test]
    fn removes_only_managed_entry() {
        let id = "qoder-custom-test";
        let mut providers = Map::new();
        providers.insert(id.into(), json!({"displayName": PROVIDER_NAME}));
        providers.insert("keep-me".into(), json!({"displayName": "别的"}));
        let mut v = Value::Object(Map::new());
        v.as_object_mut()
            .unwrap()
            .insert("providers".into(), Value::Object(providers));
        let providers = v["providers"].as_object_mut().unwrap();
        providers.remove(id);
        assert!(v["providers"].get(id).is_none());
        assert!(v["providers"].get("keep-me").is_some());
    }
}
