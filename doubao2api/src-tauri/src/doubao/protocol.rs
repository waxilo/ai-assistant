//! 豆包网页端请求构造与模型目录。
//!
//! 模型目录来自网页 `POST /alice/user/config/pull`（object 1004）下发的
//! `menu_conf_v2`：对话模式（快速 / 专家）与工作模式（自动 + 18 个模型）。
//! 对话请求用网页真实的 `POST /chat/completion` v2 请求体。

use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ModelInfo {
    pub id: String,
    pub label: String,
    /// 兼容前端字段：chat / think
    pub kind: String,
    /// 1 对话 / 3 工作
    pub mode_id: String,
    pub model_item_key: String,
    /// 2 对话 / 1 工作
    pub agent_mode: i64,
    /// 推理档位（reasoning_effort）
    pub reasoning_effort: i64,
    #[serde(default)]
    pub model_extra_params: Value,
    #[serde(default)]
    pub tag: String,
}

pub const DEFAULT_BOT_ID: &str = "7338286299411103781";

const DEVICE_ID: &str = "7719125242321634843";
const FP: &str = "verify_mxn7ksox_ROc806F3_hBZ6_4i5X_APPX_C15H8jKT0jY7";
const TEA_UUID: &str = "7719125244807611904";
const WEB_ID: &str = "7719125244807611904";

macro_rules! model {
    ($id:expr, $label:expr, $mode:expr, $key:expr, $agent:expr, $effort:expr, $extra:expr, $tag:expr) => {
        ModelInfo {
            id: $id.into(),
            label: $label.into(),
            kind: "chat".into(),
            mode_id: $mode.into(),
            model_item_key: $key.into(),
            agent_mode: $agent,
            reasoning_effort: $effort,
            model_extra_params: $extra,
            tag: $tag.into(),
        }
    };
}

/// 网页端随包下发的兜底目录（抓包 2026-12，21 个模型）。
/// 线上会用 `/alice/user/config/pull` 的动态结果覆盖。
pub fn static_models() -> Vec<ModelInfo> {
    vec![
        model!("doubao", "快速", "1", "0", 2, 3, serde_json::json!({}), ""),
        model!("doubao-expert", "专家", "1", "3", 2, 4, serde_json::json!({}), ""),
        model!("doubao-auto", "自动", "3", "9", 1, 8, serde_json::json!({"total_window_size":"256000"}), "小额免费"),
        model!("deepseek-v4-1-flash", "DeepSeek V4.1 Flash", "3", "person-deepseek-v4-1-flash-261017", 1, 5, serde_json::json!({"memory_profile":"300k_230","total_window_size":"300000"}), "限时优惠 0.01x"),
        model!("seed-2-2-preview", "豆包 2.2 Preview", "3", "seed-2-2-preview", 1, 5, serde_json::json!({"memory_profile":"256k","total_window_size":"256000"}), "限时优惠 0.05x"),
        model!("seed-lite-7b", "豆包 2.1 Lite", "3", "seed-lite-7b", 1, 8, serde_json::json!({"memory_profile":"256k","total_window_size":"256000"}), "限时优惠 0.01x"),
        model!("doubao-2-1-pro", "豆包 2.1 Pro", "3", "5", 1, 5, serde_json::json!({"total_window_size":"256000"}), "0.65x"),
        model!("glm-5-4", "GLM 5.4", "3", "person-glm-5-4", 1, 5, serde_json::json!({"memory_profile":"300k_230","total_window_size":"300000"}), "0.80x"),
        model!("qwen4-max", "Qwen 4 Max", "3", "person-qwen4-max", 1, 5, serde_json::json!({"total_window_size":"300000","memory_profile":"300k_230"}), "0.47x"),
        model!("kimi-k3-1-pro", "Kimi K3.1 Pro", "3", "person-kimi-k3-1-pro-261111", 1, 5, serde_json::json!({"total_window_size":"300000","memory_profile":"300k_230"}), "0.95x"),
        model!("kimi-k3-1-pro-highspeed", "Kimi K3.1 Pro 高速", "3", "person-kimi-k3-1-pro-highspeed-261111", 1, 5, serde_json::json!({"total_window_size":"300000","memory_profile":"300k_230"}), "1.44x"),
        model!("kimi-k3", "Kimi K3", "3", "person-kimi-k3-261111", 1, 5, serde_json::json!({"memory_profile":"300k_230","total_window_size":"300000"}), "1.48x"),
        model!("glm-5-3", "GLM 5.3", "3", "person-glm-5-3-261111", 1, 5, serde_json::json!({"memory_profile":"300k_230","total_window_size":"300000"}), "0.80x"),
        model!("glm-5-3-flash", "GLM 5.3 Flash", "3", "person-glm-5-3-flash-261111", 1, 5, serde_json::json!({"total_window_size":"300000","memory_profile":"300k_230"}), "0.08x"),
        model!("deepseek-v4-pro", "DeepSeek V4 Pro", "3", "person-deepseek-v4-pro-ga-260813", 1, 5, serde_json::json!({"memory_profile":"300k_230","total_window_size":"300000"}), "0.46x"),
        model!("qwen3-8-max", "Qwen 3.8 Max", "3", "person-qwen3-8-max", 1, 5, serde_json::json!({"memory_profile":"300k_230","total_window_size":"300000"}), "0.74x"),
        model!("qwen3-8-flash", "Qwen 3.8 Flash", "3", "person-qwen3-8-flash", 1, 5, serde_json::json!({"total_window_size":"300000","memory_profile":"300k_230"}), "0.05x"),
        model!("minimax-m4", "MiniMax M4", "3", "person-minimax-m4", 1, 5, serde_json::json!({"memory_profile":"300k_230","total_window_size":"300000"}), "0.38x"),
        model!("step-5", "Step 5", "3", "person-step-5", 1, 5, serde_json::json!({"memory_profile":"300k_230","total_window_size":"300000"}), "0.38x"),
        model!("mimo-v2-6-pro", "MiMo V2.6 Pro", "3", "person-mimo-v2-6-pro", 1, 5, serde_json::json!({"total_window_size":"300000","memory_profile":"300k_230"}), "0.07x"),
        model!("mimo-v2-6-flash", "MiMo V2.6 Flash", "3", "person-mimo-v2-6-flash", 1, 5, serde_json::json!({"memory_profile":"300k_230","total_window_size":"300000"}), "0.03x"),
    ]
}

/// 把 OpenAI 的 messages 压平成豆包网页端的单条 content。
///
/// 网页端一次只接受一条用户消息；多轮上下文用角色标记压进同一段文本。
pub fn flatten_messages(messages: &[Value]) -> Result<String, String> {
    let mut prompt = String::new();
    for m in messages {
        let role = m["role"].as_str().unwrap_or("user");
        let content = match &m["content"] {
            Value::String(s) => s.clone(),
            Value::Array(parts) => parts
                .iter()
                .filter_map(|p| p["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n"),
            _ => String::new(),
        };
        if content.trim().is_empty() {
            continue;
        }
        let tag = match role {
            "system" => "系统",
            "assistant" => "助手",
            _ => "用户",
        };
        prompt.push_str(&format!("【{tag}】\n{content}\n\n"));
    }
    if prompt.trim().is_empty() {
        return Err("messages 不能为空".into());
    }
    Ok(prompt)
}

/// `/chat/completion` 的完整 URL（网页端要求的全部参数）。
pub fn chat_url() -> String {
    let tab = uuid::Uuid::new_v4().to_string();
    let q = [
        ("aid", "497858"),
        ("device_id", DEVICE_ID),
        ("device_platform", "web"),
        ("doubao_device_platform", "web"),
        ("doubao_pc_version", "3.49.13"),
        ("fp", FP),
        ("language", "zh"),
        ("os", "windows"),
        ("pc_version", "3.49.13"),
        ("pkg_type", "release_version"),
        ("real_aid", "497858"),
        ("region", ""),
        ("samantha_web", "1"),
        ("sys_region", ""),
        ("tea_uuid", TEA_UUID),
        ("tz_name", "Asia/Shanghai"),
        ("use-olympus-account", "1"),
        ("version_code", "20800"),
        ("web_id", WEB_ID),
        ("web_platform", "browser"),
        ("web_tab_id", tab.as_str()),
    ];
    let query = q
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&");
    format!("https://www.doubao.com/chat/completion?{query}")
}

/// `/alice/user/config/pull` 的完整 URL（模型目录下发）。
pub fn config_url() -> String {
    let tab = uuid::Uuid::new_v4().to_string();
    let q = [
        ("version_code", "20800"),
        ("language", "zh"),
        ("device_platform", "web"),
        ("doubao_device_platform", "web"),
        ("aid", "497858"),
        ("os", "windows"),
        ("real_aid", "497858"),
        ("pkg_type", "release_version"),
        ("pc_version", "3.49.13"),
        ("doubao_pc_version", "3.49.13"),
        ("web_id", WEB_ID),
        ("tea_uuid", TEA_UUID),
        ("region", ""),
        ("sys_region", ""),
        ("samantha_web", "1"),
        ("web_platform", "browser"),
        ("use-olympus-account", "1"),
        ("web_tab_id", tab.as_str()),
    ];
    let query = q
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&");
    format!("https://www.doubao.com/alice/user/config/pull?{query}")
}

/// 订阅额度概览（会员页 `/alice/commerce/sale/subscription/overview/`）。
pub fn overview_url() -> String {
    let tab = uuid::Uuid::new_v4().to_string();
    let q = [
        ("version_code", "20800"),
        ("language", "zh"),
        ("device_platform", "web"),
        ("doubao_device_platform", "web"),
        ("aid", "497858"),
        ("os", "windows"),
        ("real_aid", "497858"),
        ("pkg_type", "release_version"),
        ("pc_version", "3.49.13"),
        ("doubao_pc_version", "3.49.13"),
        ("web_id", WEB_ID),
        ("tea_uuid", TEA_UUID),
        ("region", ""),
        ("sys_region", ""),
        ("samantha_web", "1"),
        ("web_platform", "browser"),
        ("use-olympus-account", "1"),
        ("web_tab_id", tab.as_str()),
    ];
    let query = q
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&");
    format!("https://www.doubao.com/alice/commerce/sale/subscription/overview/?{query}")
}

/// v2 对话请求体。`m` 决定模式（对话/工作）、模型 key 与推理档位。
pub fn chat_payload(messages: &[Value], m: &ModelInfo) -> Result<Value, String> {
    let prompt = flatten_messages(messages)?;
    let now = Utc::now().timestamp_millis();
    let conv = format!("local_{}", random_digits(16));
    let unique = uuid::Uuid::new_v4().to_string();
    let effort = m.reasoning_effort;
    let mode_num: i64 = m.mode_id.parse().unwrap_or(1);
    let sub_type = if m.mode_id == "1" { "1" } else { "3" };

    Ok(json!({
        "client_meta": {
            "local_conversation_id": conv,
            "conversation_id": "",
            "bot_id": DEFAULT_BOT_ID,
            "last_section_id": "",
            "last_message_index": null,
            "local_permissions": [
                {"permission_name": "ACCESS_COARSE_LOCATION", "status": 3},
                {"permission_name": "ACCESS_FINE_LOCATION", "status": 3},
                {"permission_name": "ACCESS_BACKGROUND_LOCATION", "status": 3}
            ]
        },
        "messages": [{
            "local_message_id": uuid::Uuid::new_v4().to_string(),
            "content_block": [{
                "block_type": 10000,
                "content": {
                    "text_block": {"text": prompt, "icon_url": "", "icon_url_dark": "", "summary": ""},
                    "pc_event_block": ""
                },
                "block_id": uuid::Uuid::new_v4().to_string(),
                "parent_id": "",
                "meta_info": [],
                "extra_info": {},
                "append_fields": []
            }],
            "message_status": 0
        }],
        "option": {
            "send_message_scene": "",
            "create_time_ms": now,
            "collect_id": "",
            "is_audio": false,
            "answer_with_suggest": false,
            "agent_mode": m.agent_mode,
            "tts_switch": false,
            "need_deep_think": 0,
            "click_clear_context": false,
            "from_suggest": false,
            "is_regen": false,
            "is_replace": false,
            "is_from_click_option": false,
            "is_from_click_softlink": false,
            "disable_sse_cache": false,
            "select_text_action": "",
            "is_select_text": false,
            "resend_for_regen": false,
            "scene_type": 0,
            "unique_key": unique,
            "start_seq": 0,
            "need_create_conversation": true,
            "conversation_init_option": {"need_ack_conversation": true},
            "conversation_init_ext": {
                "model_item_key": m.model_item_key,
                "reasoning_effort": effort.to_string(),
                "mode_id": m.mode_id
            },
            "regen_query_id": [],
            "edit_query_id": [],
            "regen_instruction": "",
            "no_replace_for_regen": false,
            "message_from": 0,
            "shared_app_name": "",
            "shared_app_id": "",
            "sse_recv_event_options": {"support_chunk_delta": true},
            "support_lazy_fetch_stream": true,
            "is_ai_playground": false,
            "is_old_user": true,
            "general_task_param": {"server_do_compare": true},
            "queue_client_state": {"queue_enabled": true, "queue_is_empty": true, "queue_submit_mode": 2},
            "recovery_option": {"is_recovery": false, "req_create_time_sec": now / 1000, "append_sse_event_scene": 0},
            "message_storage_type": 0,
            "related_deleted_message_ids": {},
            "connector_info_list": [],
            "model_config": {
                "model_item_key": m.model_item_key,
                "model_extra_params": m.model_extra_params,
                "reasoning_effort": effort
            },
            "aggregate_params": {
                "mention_skill_list": "[]",
                "mention_plugin_list": "[]",
                "mention_ext": "[{}]",
                "conversation_mode": m.mode_id,
                "mode_id": m.mode_id,
                "model_item_key": m.model_item_key,
                "agent_mode": m.agent_mode.to_string(),
                "reasoning_effort": effort.to_string(),
                "provider_id": ""
            },
            "conversation_mode": mode_num
        },
        "user_context": [],
        "ext": {
            "agent_mode": m.agent_mode.to_string(),
            "use_deep_think": "0",
            "sub_conv_firstmet_type": sub_type,
            "general_task_param": "{\"server_do_compare\":true}",
            "collection_id": "",
            "is_finish": "1",
            "conversation_init_option": "{\"need_ack_conversation\":true}",
            "commerce_credit_config_enable": "0"
        }
    }))
}

fn random_digits(n: usize) -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let mut x = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(1);
    x ^= std::process::id() as u64;
    let mut s = String::with_capacity(n);
    for _ in 0..n {
        x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        s.push(char::from(b'0' + (x >> 33) as u8 % 10));
    }
    s
}

/// 从 `menu_conf_v2` 解析模型目录：保留服务端顺序与每个模型的推理档位。
pub fn parse_catalog(menu: &Value) -> Vec<ModelInfo> {
    let meta: Vec<&Value> = menu
        .pointer("/model_list/item_list")
        .and_then(|x| x.as_array())
        .map(|a| a.iter().collect())
        .unwrap_or_default();
    let find_meta = |key: &str| meta.iter().find(|m| m["model_item_key"].as_str() == Some(key)).copied();

    let mut out: Vec<ModelInfo> = Vec::new();
    let modes = menu
        .pointer("/mode_list/item_list")
        .and_then(|x| x.as_array())
        .cloned()
        .unwrap_or_default();
    for mode in modes {
        let mode_id = mode["mode_id"].as_str().unwrap_or("1").to_string();
        if mode_id != "1" && mode_id != "3" {
            continue;
        }
        let agent_mode = mode["agent_mode"].as_i64().unwrap_or(if mode_id == "1" { 2 } else { 1 });
        let items = mode
            .pointer("/model_list/item_list")
            .and_then(|x| x.as_array())
            .cloned()
            .unwrap_or_default();
        for it in items {
            let key = it["model_item_key"].as_str().unwrap_or("");
            let name = it["name"].as_str().unwrap_or("");
            if key.is_empty() || key == "memory" || name.is_empty() {
                continue;
            }
            if out.iter().any(|m| m.model_item_key == key) {
                continue;
            }
            let m = find_meta(key);
            let effort = m
                .and_then(|x| x.pointer("/reasoning_effort_config/default_level"))
                .and_then(|x| x.as_i64())
                .unwrap_or(if mode_id == "1" { 3 } else { 5 });
            let extra = m
                .and_then(|x| x.get("model_extra_params"))
                .cloned()
                .unwrap_or_else(|| json!({}));
            let tag = m
                .and_then(|x| x.pointer("/tag_list/0/text"))
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            let id = slug_of(name, key);
            out.push(ModelInfo {
                id,
                label: name.to_string(),
                kind: "chat".to_string(),
                mode_id: mode_id.clone(),
                model_item_key: key.to_string(),
                agent_mode,
                reasoning_effort: effort,
                model_extra_params: extra,
                tag,
            });
        }
    }
    out
}

/// 稳定的 OpenAI 模型 id：去掉内部前缀与日期后缀。
pub fn slug_of(name: &str, key: &str) -> String {
    match key {
        "0" => return "doubao".into(),
        "3" => return "doubao-expert".into(),
        "9" => return "doubao-auto".into(),
        "5" => return "doubao-2-1-pro".into(),
        _ => {}
    }
    let mut s = key.to_string();
    if let Some(rest) = s.strip_prefix("person-") {
        s = rest.to_string();
    }
    if s.len() > 7 {
        if let Some((head, tail)) = s.rsplit_once('-') {
            if tail.len() == 6 && tail.chars().all(|c| c.is_ascii_digit()) {
                s = head.to_string();
            }
        }
    }
    if let Some(head) = s.strip_suffix("-ga") {
        s = head.to_string();
    }
    if s.is_empty() {
        name.to_lowercase().replace(' ', "-")
    } else {
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flattens_roles() {
        let msgs = vec![
            json!({"role":"system","content":"你是助手"}),
            json!({"role":"user","content":"你好"}),
        ];
        let text = flatten_messages(&msgs).unwrap();
        assert!(text.contains("【系统】"));
        assert!(text.contains("你是助手"));
        assert!(text.contains("【用户】"));
    }

    #[test]
    fn empty_messages_rejected() {
        assert!(flatten_messages(&[]).is_err());
    }

    #[test]
    fn payload_carries_work_model() {
        let m = static_models()
            .into_iter()
            .find(|m| m.id == "deepseek-v4-1-flash")
            .unwrap();
        let body = chat_payload(&[json!({"role":"user","content":"hi"})], &m).unwrap();
        assert_eq!(body["option"]["agent_mode"], 1);
        assert_eq!(body["option"]["conversation_mode"], 3);
        assert_eq!(
            body["option"]["conversation_init_ext"]["model_item_key"],
            "person-deepseek-v4-1-flash-261017"
        );
        assert_eq!(body["option"]["model_config"]["reasoning_effort"], 5);
        assert_eq!(body["ext"]["agent_mode"], "1");
        assert_eq!(
            body["client_meta"]["local_conversation_id"]
                .as_str()
                .unwrap()
                .len(),
            "local_".len() + 16
        );
    }

    #[test]
    fn payload_carries_quick_model() {
        let m = static_models().into_iter().find(|m| m.id == "doubao").unwrap();
        let body = chat_payload(&[json!({"role":"user","content":"hi"})], &m).unwrap();
        assert_eq!(body["option"]["agent_mode"], 2);
        assert_eq!(body["option"]["conversation_mode"], 1);
        assert_eq!(body["option"]["model_config"]["model_item_key"], "0");
    }

    #[test]
    fn url_is_chat_completion() {
        let url = chat_url();
        assert!(url.starts_with("https://www.doubao.com/chat/completion?"));
        assert!(url.contains("aid=497858"));
        assert!(url.contains("version_code=20800"));
        assert!(url.contains("web_tab_id="));
    }

    #[test]
    fn slugs_are_stable() {
        assert_eq!(slug_of("快速", "0"), "doubao");
        assert_eq!(slug_of("专家", "3"), "doubao-expert");
        assert_eq!(slug_of("自动", "9"), "doubao-auto");
        assert_eq!(slug_of("豆包 2.1 Pro", "5"), "doubao-2-1-pro");
        assert_eq!(
            slug_of("DeepSeek V4.1 Flash", "person-deepseek-v4-1-flash-261017"),
            "deepseek-v4-1-flash"
        );
        assert_eq!(
            slug_of("DeepSeek V4 Pro", "person-deepseek-v4-pro-ga-260813"),
            "deepseek-v4-pro"
        );
    }

    #[test]
    fn parses_menu_conf() {
        let menu = json!({
            "mode_list": {"item_list": [
                {"mode_id": "1", "agent_mode": 2, "model_list": {"item_list": [
                    {"name": "记忆上次", "model_item_key": "memory"},
                    {"name": "快速", "model_item_key": "0"}
                ]}},
                {"mode_id": "3", "agent_mode": 1, "model_list": {"item_list": [
                    {"name": "自动", "model_item_key": "9"},
                    {"name": "DeepSeek V4.1 Flash", "model_item_key": "person-deepseek-v4-1-flash-261017"}
                ]}}
            ]},
            "model_list": {"item_list": [
                {"model_item_key": "0", "reasoning_effort_config": {"default_level": 3}},
                {"model_item_key": "9", "reasoning_effort_config": {"default_level": 8},
                 "tag_list": [{"text": "小额免费"}]},
                {"model_item_key": "person-deepseek-v4-1-flash-261017",
                 "reasoning_effort_config": {"default_level": 5},
                 "model_extra_params": {"memory_profile": "300k_230"}}
            ]}
        });
        let list = parse_catalog(&menu);
        assert_eq!(list.len(), 3);
        assert_eq!(list[0].id, "doubao");
        assert_eq!(list[1].id, "doubao-auto");
        assert_eq!(list[1].reasoning_effort, 8);
        assert_eq!(list[1].tag, "小额免费");
        assert_eq!(list[2].model_item_key, "person-deepseek-v4-1-flash-261017");
        assert_eq!(list[2].mode_id, "3");
        assert_eq!(list[2].agent_mode, 1);
        assert_eq!(list[2].model_extra_params["memory_profile"], "300k_230");
    }
}
