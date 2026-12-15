//! 一键接入 Qoder：写 `~/.qoder-cn/settings.json` / `~/.qoder/settings.json`
//! 的自定义 provider（type = openai-compatible，protocol = openai）。
//!
//! Qoder 的自定义模型是 BYOK：`providers` 里存 providerId → 端点 / Key / 模型清单，
//! 请求路径为 `<baseUrl>/chat/completions`，所以 baseUrl 用 `http://127.0.0.1:<port>/v1`。
//! `authType` 随协议而定：Qoder 对 `protocol = "openai"` 用 `bearer`，对 anthropic 才是
//! `api-key`（见 Qoder 客户端 bundle 里的 provider 组装逻辑）。
//!
//! 这是用户机器上**别人的**配置文件：只增删自己那一条 provider，其余顶层键与 provider
//! 原样保留（连同键序）；首次写入前把原文件备份到应用数据目录。写之前先解析，解析失败
//! 直接报错，绝不拿空对象覆盖用户配置。

use serde::Serialize;
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};

/// 写进 `providers` 的显示名（断开时找不到 id 文件也能按它兜底清理）
pub const PROVIDER_NAME: &str = "WorkBuddy2API";
/// 记录我们生成的 provider id 的状态文件（相对应用数据目录）
pub const STATE_FILE: &str = "qoder.json";
const MAX_OUTPUT_TOKENS: u32 = 8192;
/// 上游不公开模型的上下文窗口，给 128k 是保守估计（同 Codex 接入的口径）。
const DEFAULT_CONTEXT: u32 = 128_000;

#[derive(Clone, Debug, Default, Serialize)]
// 前端 `QoderState`（src/types.ts）按 camelCase 读，契约同 `codex.rs`。
#[serde(rename_all = "camelCase")]
pub struct QoderState {
    /// `~/.qoder-cn` 或 `~/.qoder` 是否存在（没装 Qoder 就没得接）
    pub detected: bool,
    /// provider 条目存在，且地址 / Key / 模型清单都对得上
    pub connected: bool,
    /// 已接入但网关地址或 Key 变了，需要重新接一次
    pub stale: bool,
    /// 实际读写的设置文件路径
    pub paths: Vec<String>,
    pub provider_id: String,
    pub base_url: String,
    /// provider 里当前声明的默认模型
    pub model: String,
    /// 写进 provider 的模型 slug（按文件里的顺序），页面按它回填勾选
    pub models: Vec<String>,
}

fn settings_paths() -> Vec<PathBuf> {
    let Some(home) = dirs::home_dir() else {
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

pub fn base_url(port: u16) -> String {
    // 与 Codex 接入一致：写死 IPv4 回环，Windows 上 localhost 可能先解析到 ::1
    format!("http://127.0.0.1:{port}/v1")
}

fn read_json(path: &Path) -> Result<Value, String> {
    match std::fs::read(path) {
        Ok(raw) => serde_json::from_slice(&raw)
            .map_err(|e| format!("解析 {} 失败：{e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Value::Object(Map::new())),
        Err(e) => Err(format!("读取 {} 失败：{e}", path.display())),
    }
}

fn existing_provider_id(data_dir: &Path) -> Option<String> {
    let raw = std::fs::read(data_dir.join(STATE_FILE)).ok()?;
    let v: Value = serde_json::from_slice(&raw).ok()?;
    v.get("provider_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn save_provider_id(data_dir: &Path, id: &str) -> Result<(), String> {
    if let Some(parent) = data_dir.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    std::fs::create_dir_all(data_dir).map_err(|e| format!("创建应用数据目录失败：{e}"))?;
    let body = serde_json::to_string_pretty(&json!({ "provider_id": id }))
        .map_err(|e| e.to_string())?;
    crate::accounts::write_atomic(&data_dir.join(STATE_FILE), &body)
        .map_err(|e| format!("写 Qoder 状态文件失败：{e}"))
}

/// 在 `providers` 里找到本应用的条目：优先按持久化的 id，其次按显示名兜底。
fn find_entry<'a>(v: &'a Value, id: Option<&str>) -> Option<(String, &'a Value)> {
    let providers = v.get("providers")?.as_object()?;
    if let Some(id) = id {
        if let Some(entry) = providers.get(id) {
            return Some((id.to_string(), entry));
        }
    }
    providers
        .iter()
        .find(|(_, e)| {
            e.get("displayName").and_then(Value::as_str) == Some(PROVIDER_NAME)
        })
        .map(|(k, e)| (k.clone(), e))
}

fn model_ids(entry: &Value) -> Vec<String> {
    entry
        .get("models")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|m| m.get("model").and_then(Value::as_str))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// 读当前接入状态（纯读，不写任何文件）。
pub fn state(port: u16, key: &str, data_dir: &Path) -> QoderState {
    state_in(&settings_paths(), port, key, data_dir)
}

fn state_in(paths: &[PathBuf], port: u16, key: &str, data_dir: &Path) -> QoderState {
    let expected_url = base_url(port);
    let stored_id = existing_provider_id(data_dir);
    let mut st = QoderState {
        detected: !paths.is_empty(),
        paths: paths.iter().map(|p| p.display().to_string()).collect(),
        provider_id: stored_id.clone().unwrap_or_default(),
        base_url: expected_url.clone(),
        ..Default::default()
    };
    for path in paths {
        let Ok(v) = read_json(path) else {
            continue;
        };
        let Some((id, entry)) = find_entry(&v, stored_id.as_deref()) else {
            continue;
        };
        st.provider_id = id;
        st.model = entry
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        st.models = model_ids(entry);
        let same_key = entry.get("apiKey").and_then(Value::as_str) == Some(key);
        let same_url = entry.get("baseUrl").and_then(Value::as_str) == Some(&expected_url);
        st.connected = same_key && same_url && !st.models.is_empty();
        st.stale = !st.connected;
        return st;
    }
    st
}

/// 写入 provider。`models` 是用户勾选后的 `(slug, display_name)`，按上游顺序排好；
/// `default_model` 必须是其中一个。
pub fn connect(
    port: u16,
    key: &str,
    default_model: &str,
    models: &[(String, String)],
    data_dir: &Path,
) -> Result<QoderState, String> {
    connect_in(&settings_paths(), port, key, default_model, models, data_dir)
}

fn connect_in(
    paths: &[PathBuf],
    port: u16,
    key: &str,
    default_model: &str,
    models: &[(String, String)],
    data_dir: &Path,
) -> Result<QoderState, String> {
    if paths.is_empty() {
        return Err("未检测到 Qoder（~/.qoder-cn 或 ~/.qoder）。请先安装并运行一次 Qoder。".into());
    }
    if key.trim().is_empty() {
        return Err("网关 API Key 为空 —— 先打开网关开关".into());
    }
    if models.is_empty() {
        return Err("至少要勾选一个模型".into());
    }
    let key = key.trim();
    let model = default_model.trim();
    if !models.iter().any(|(s, _)| s == model) {
        return Err(format!(
            "默认模型 `{model}` 不在已勾选的模型里，请重新选择"
        ));
    }

    // provider id 持久化在应用数据目录：重启不变；如果状态文件丢了但 Qoder 配置里
    // 还留着我们的条目，沿用那个键，避免多写一条出来。
    let id = match existing_provider_id(data_dir) {
        Some(id) => id,
        None => {
            let adopted = paths.iter().find_map(|p| {
                read_json(p)
                    .ok()
                    .and_then(|v| find_entry(&v, None).map(|(k, _)| k))
            });
            let id = adopted.unwrap_or_else(|| format!("qoder-custom-{}", uuid::Uuid::new_v4()));
            save_provider_id(data_dir, &id)?;
            id
        }
    };

    let entry = provider_entry(port, key, model, models);
    for path in paths {
        let mut v = read_json(path)?;
        let Some(root) = v.as_object_mut() else {
            return Err(format!("{} 不是 JSON 对象，已跳过", path.display()));
        };
        backup_once(data_dir, path);
        let providers = root
            .entry("providers")
            .or_insert_with(|| Value::Object(Map::new()));
        let Some(providers) = providers.as_object_mut() else {
            return Err(format!(
                "{} 里的 providers 不是对象，无法写入自定义 provider",
                path.display()
            ));
        };
        providers.insert(id.clone(), entry.clone());
        let text = serde_json::to_string_pretty(&v).map_err(|e| e.to_string())?;
        crate::accounts::write_atomic(path, &text)
            .map_err(|e| format!("写入 {} 失败：{e}", path.display()))?;
    }

    // 回读确认：写成功不代表写对了
    let st = state_in(paths, port, key, data_dir);
    if !st.connected {
        return Err("写入完成但回读发现未生效，请检查 Qoder 设置文件是否可写".into());
    }
    Ok(st)
}

fn provider_entry(
    port: u16,
    key: &str,
    default_model: &str,
    models: &[(String, String)],
) -> Value {
    let items: Vec<Value> = models
        .iter()
        .map(|(slug, name)| {
            let display = if name.trim().is_empty() { slug } else { name };
            json!({
                "model": slug,
                "displayName": display,
                "contextWindow": DEFAULT_CONTEXT,
                "maxOutputTokens": MAX_OUTPUT_TOKENS,
                "capabilities": {
                    // 上游多模态 / 思考能力未知：不声明，避免 Qoder 发来图片或 reasoning 参数
                    "thinking": {
                        "modes": [],
                        "supportedEffortLevels": [],
                        "supportsEffort": false
                    },
                    "vision": false
                }
            })
        })
        .collect();
    json!({
        "apiKey": key,
        "authType": "bearer",
        "baseUrl": base_url(port),
        "displayName": PROVIDER_NAME,
        "model": default_model,
        "models": items,
        "protocol": "openai",
        "type": "openai-compatible"
    })
}

/// 断开：只删除自己写入的 provider，其他配置原样保留。
pub fn disconnect(data_dir: &Path) -> Result<(), String> {
    disconnect_in(&settings_paths(), data_dir)
}

fn disconnect_in(paths: &[PathBuf], data_dir: &Path) -> Result<(), String> {
    let stored = existing_provider_id(data_dir);
    for path in paths {
        let Ok(mut v) = read_json(path) else {
            continue;
        };
        let Some(root) = v.as_object_mut() else {
            continue;
        };
        let mut changed = false;
        if let Some(providers) = root.get_mut("providers").and_then(Value::as_object_mut) {
            if let Some(id) = stored.as_deref() {
                if providers.remove(id).is_some() {
                    changed = true;
                }
            }
            // 兜底：id 文件丢了时，按显示名清掉本应用的条目。
            let fallback: Vec<String> = providers
                .iter()
                .filter(|(_, e)| {
                    e.get("displayName").and_then(Value::as_str) == Some(PROVIDER_NAME)
                })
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
            crate::accounts::write_atomic(path, &text)
                .map_err(|e| format!("写入 {} 失败：{e}", path.display()))?;
        }
    }
    Ok(())
}

/// 只在首次写入前备份：重复接入时原文件已经是改过的版本，
/// 再存一次就把「原件」覆盖成「改过的」。
fn backup_once(data_dir: &Path, path: &Path) {
    let slug = path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|s| s.to_str())
        .unwrap_or("qoder")
        .trim_start_matches('.');
    let name = format!("{slug}-settings.bak.json");
    let dest = data_dir.join(name);
    if dest.exists() {
        return;
    }
    let Ok(raw) = std::fs::read(path) else {
        return;
    };
    let _ = std::fs::create_dir_all(data_dir);
    let _ = std::fs::write(&dest, raw);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_base(tag: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!("wb2api_qoder_{tag}"));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        base
    }

    fn models() -> Vec<(String, String)> {
        vec![
            ("hy4flash-free".to_string(), "Hy4 flash".to_string()),
            ("deepseek-v4.1-flash".to_string(), "DeepSeek".to_string()),
        ]
    }

    fn other_settings() -> String {
        r#"{
  "enabledPlugins": ["x"],
  "hooks": {"h": 1},
  "providers": {
    "qoder-custom-existing": {
      "apiKey": "sk-user",
      "authType": "api-key",
      "baseUrl": "http://127.0.0.1:5050",
      "displayName": "Qoder Custom Existing",
      "model": "claude-sonnet-5.5",
      "models": [{"model": "claude-sonnet-5.5"}],
      "protocol": "anthropic",
      "type": "openai-compatible"
    }
  }
}"#
        .to_string()
    }

    fn setup(tag: &str) -> (PathBuf, PathBuf, PathBuf) {
        let base = temp_base(tag);
        let home = base.join(".qoder-cn");
        let data = base.join("appdata");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        let path = home.join("settings.json");
        std::fs::write(&path, other_settings()).unwrap();
        let path = base.join(".qoder-cn").join("settings.json");
        (base, path, data)
    }

    #[test]
    fn provider_entry_shape_matches_qoders_openai_provider() {
        let e = provider_entry(8790, "sk-wb-test", "hy4flash-free", &models());
        assert_eq!(e["apiKey"], "sk-wb-test");
        assert_eq!(e["authType"], "bearer");
        assert_eq!(e["baseUrl"], "http://127.0.0.1:8790/v1");
        assert_eq!(e["displayName"], PROVIDER_NAME);
        assert_eq!(e["model"], "hy4flash-free");
        assert_eq!(e["protocol"], "openai");
        assert_eq!(e["type"], "openai-compatible");
        let arr = e["models"].as_array().unwrap();
        assert_eq!(arr.len(), 2);
        assert_eq!(arr[0]["model"], "hy4flash-free");
        assert_eq!(arr[0]["displayName"], "Hy4 flash");
        assert_eq!(arr[0]["contextWindow"], 128_000);
        assert_eq!(arr[0]["maxOutputTokens"], 8192);
        assert_eq!(arr[0]["capabilities"]["vision"], false);
        assert_eq!(
            arr[0]["capabilities"]["thinking"]["modes"]
                .as_array()
                .unwrap()
                .len(),
            0
        );
    }

    #[test]
    fn connect_then_disconnect_round_trip_preserves_other_settings() {
        let (base, path, data) = setup("roundtrip");
        let paths = vec![path.clone()];
        let st = connect_in(
            &paths,
            8790,
            "sk-wb-1",
            "hy4flash-free",
            &models(),
            &data,
        )
        .unwrap();
        assert!(st.connected && st.detected && !st.stale);
        assert_eq!(st.model, "hy4flash-free");
        assert_eq!(st.models, vec!["hy4flash-free", "deepseek-v4.1-flash"]);
        assert!(st.provider_id.starts_with("qoder-custom-"));

        let written = std::fs::read_to_string(&path).unwrap();
        let v: Value = serde_json::from_str(&written).unwrap();
        // 别人的 provider 与顶层键原样保留
        assert!(v["providers"].get("qoder-custom-existing").is_some());
        assert_eq!(v["providers"]["qoder-custom-existing"]["apiKey"], "sk-user");
        assert_eq!(v["enabledPlugins"][0], "x");
        assert_eq!(v["hooks"]["h"], 1);
        // 首次写入前备份了原件
        let backup = std::fs::read_to_string(data.join("qoder-cn-settings.bak.json")).unwrap();
        assert_eq!(backup, other_settings());

        // 重复接入：换端口/Key，id 不变、不产生第二条、备份仍是原件
        let st2 = connect_in(&paths, 8791, "sk-wb-2", "deepseek-v4.1-flash", &models(), &data)
            .unwrap();
        assert_eq!(st2.provider_id, st.provider_id);
        assert_eq!(st2.model, "deepseek-v4.1-flash");
        assert_eq!(
            std::fs::read_to_string(data.join("qoder-cn-settings.bak.json")).unwrap(),
            other_settings()
        );
        let v2: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            v2["providers"]
                .as_object()
                .unwrap()
                .keys()
                .filter(|k| k.as_str() == st.provider_id)
                .count(),
            1
        );

        // 断开：只删自己的条目，其他配置完整保留
        disconnect_in(&paths, &data).unwrap();
        let st3 = state_in(&paths, 8791, "sk-wb-2", &data);
        assert!(!st3.connected && !st3.stale);
        let v3: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(v3["providers"].get(st.provider_id.as_str()).is_none());
        assert!(v3["providers"].get("qoder-custom-existing").is_some());
        assert_eq!(v3["enabledPlugins"][0], "x");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn disconnect_removes_providers_key_when_it_becomes_empty() {
        let base = temp_base("emptied");
        let dir = base.join(".qoder-cn");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("settings.json");
        std::fs::write(&path, r#"{"hooks":{"h":1}}"#).unwrap();
        let data = base.join("appdata");
        std::fs::create_dir_all(&data).unwrap();
        let paths = vec![path.clone()];

        connect_in(&paths, 8790, "k", "m1", &[("m1".into(), "M1".into())], &data).unwrap();
        disconnect_in(&paths, &data).unwrap();
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(v.get("providers").is_none(), "空 providers 表不该留下");
        assert_eq!(v["hooks"]["h"], 1);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn stale_when_key_or_port_changes() {
        let (base, path, data) = setup("stale");
        let paths = vec![path];
        connect_in(&paths, 8790, "sk-1", "hy4flash-free", &models(), &data).unwrap();
        let same = state_in(&paths, 8790, "sk-1", &data);
        assert!(same.connected && !same.stale);
        let key_changed = state_in(&paths, 8790, "sk-2", &data);
        assert!(!key_changed.connected && key_changed.stale);
        let port_changed = state_in(&paths, 8791, "sk-1", &data);
        assert!(!port_changed.connected && port_changed.stale);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn fallback_matches_by_display_name_when_state_file_is_lost() {
        let (base, path, data) = setup("fallback");
        let paths = vec![path.clone()];
        let st = connect_in(&paths, 8790, "sk-1", "hy4flash-free", &models(), &data).unwrap();
        std::fs::remove_file(data.join(STATE_FILE)).unwrap();

        let by_name = state_in(&paths, 8790, "sk-1", &data);
        assert!(by_name.connected, "按 displayName 兜底也要能认出已接入");
        assert_eq!(by_name.provider_id, st.provider_id);

        // 再接入时沿用已有条目的键，不新增补一条
        let again = connect_in(&paths, 8790, "sk-1", "hy4flash-free", &models(), &data).unwrap();
        assert_eq!(again.provider_id, st.provider_id);
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let matching = v["providers"]
            .as_object()
            .unwrap()
            .values()
            .filter(|e| e.get("displayName").and_then(Value::as_str) == Some(PROVIDER_NAME))
            .count();
        assert_eq!(matching, 1);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn rejects_bad_default_model_without_touching_files() {
        let (base, path, data) = setup("bad_model");
        let paths = vec![path.clone()];
        let orig = std::fs::read_to_string(&path).unwrap();
        let err =
            connect_in(&paths, 8790, "k", "not-in-list", &models(), &data).unwrap_err();
        assert!(err.contains("不在已勾选的模型里"), "{err}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), orig);
        assert!(!data.join(STATE_FILE).exists(), "拒绝时不该留下状态文件");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn invalid_settings_json_is_an_error_not_an_overwrite() {
        let base = temp_base("bad_json");
        let dir = base.join(".qoder-cn");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("settings.json");
        std::fs::write(&path, "{not json").unwrap();
        let data = base.join("appdata");
        std::fs::create_dir_all(&data).unwrap();
        let err = connect_in(
            &[path.clone()],
            8790,
            "k",
            "m1",
            &[("m1".into(), "M1".into())],
            &data,
        )
        .unwrap_err();
        assert!(err.contains("解析"), "{err}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{not json");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn non_object_providers_is_rejected_verbatim() {
        let base = temp_base("bad_providers");
        let dir = base.join(".qoder-cn");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("settings.json");
        std::fs::write(&path, r#"{"providers":"nope"}"#).unwrap();
        let data = base.join("appdata");
        std::fs::create_dir_all(&data).unwrap();
        let err = connect_in(
            &[path.clone()],
            8790,
            "k",
            "m1",
            &[("m1".into(), "M1".into())],
            &data,
        )
        .unwrap_err();
        assert!(err.contains("providers 不是对象"), "{err}");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            r#"{"providers":"nope"}"#
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn missing_qoder_dirs_are_reported_clearly() {
        let base = temp_base("missing");
        let data = base.join("appdata");
        std::fs::create_dir_all(&data).unwrap();
        let err = connect_in(&[], 8790, "k", "m1", &[("m1".into(), "M1".into())], &data)
            .unwrap_err();
        assert!(err.contains("未检测到 Qoder"), "{err}");
        let st = state_in(&[], 8790, "k", &data);
        assert!(!st.detected && !st.connected && !st.stale);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn writes_both_qoder_cn_and_qoder_settings() {
        let base = temp_base("both_dirs");
        let cn = base.join(".qoder-cn");
        let intl = base.join(".qoder");
        std::fs::create_dir_all(&cn).unwrap();
        std::fs::create_dir_all(&intl).unwrap();
        let p_cn = cn.join("settings.json");
        let p_intl = intl.join("settings.json");
        std::fs::write(&p_cn, other_settings()).unwrap();
        std::fs::write(&p_intl, "{}").unwrap();
        let data = base.join("appdata");
        std::fs::create_dir_all(&data).unwrap();
        let paths = vec![p_cn.clone(), p_intl.clone()];

        let st = connect_in(
            &paths,
            8790,
            "sk-1",
            "hy4flash-free",
            &models(),
            &data,
        )
        .unwrap();
        assert!(st.connected);
        for p in [&p_cn, &p_intl] {
            let v: Value = serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap();
            assert!(v["providers"].get(st.provider_id.as_str()).is_some());
        }
        assert!(data.join("qoder-cn-settings.bak.json").exists());
        assert!(data.join("qoder-settings.bak.json").exists());

        disconnect_in(&paths, &data).unwrap();
        for p in [&p_cn, &p_intl] {
            let v: Value = serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap();
            assert!(v.get("providers").and_then(|x| x.get(st.provider_id.as_str())).is_none());
        }
        let p_cn_v: Value =
            serde_json::from_str(&std::fs::read_to_string(&p_cn).unwrap()).unwrap();
        assert!(p_cn_v["providers"].get("qoder-custom-existing").is_some());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn state_serializes_camel_case_keys() {
        let st = QoderState {
            detected: true,
            connected: true,
            stale: false,
            paths: vec!["p".into()],
            provider_id: "qoder-custom-x".into(),
            base_url: "http://127.0.0.1:8790/v1".into(),
            model: "m".into(),
            models: vec!["m".into()],
        };
        let v = serde_json::to_value(&st).unwrap();
        assert_eq!(v["providerId"], "qoder-custom-x");
        assert_eq!(v["baseUrl"], "http://127.0.0.1:8790/v1");
        assert_eq!(v["models"][0], "m");
        assert!(v.get("provider_id").is_none());
    }
}
