//! 前端命令。只接受主窗口调用；账号凭据不出后端。

use serde::Serialize;
use serde_json::{json, Value};
use std::sync::Arc;
use tauri::{State, WebviewWindow};

use crate::doubao::accounts::{self, AccountView};
use crate::doubao::client;
use crate::doubao::protocol::ModelInfo;
use crate::doubao::qoder::QoderState;
use crate::doubao::settings::{self, Settings};
use crate::doubao::{self, catalog, qoder, ImportReport};
use crate::logs;

fn require_main(window: &WebviewWindow) -> Result<(), String> {
    if window.label() == "main" {
        Ok(())
    } else {
        Err("forbidden".into())
    }
}

#[tauri::command]
pub fn app_version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}

#[tauri::command]
pub fn get_accounts(
    window: WebviewWindow,
    state: State<'_, Arc<doubao::State>>,
) -> Result<Vec<AccountView>, String> {
    require_main(&window)?;
    let st = state.inner().clone();
    let accs = st.accounts.lock().unwrap().clone();
    Ok(accs.iter().map(AccountView::from).collect())
}

/// 从本机豆包客户端重新读取账号（Local State → x-tt-multi-sids）。
#[tauri::command]
pub fn import_local_accounts(
    window: WebviewWindow,
    state: State<'_, Arc<doubao::State>>,
) -> Result<ImportReport, String> {
    require_main(&window)?;
    let st = state.inner().clone();
    let report = st.import_local()?;
    logs::push(
        &st.dir,
        logs::CAT_SYSTEM,
        "",
        &format!(
            "从本机豆包导入完成：新增 {}，更新 {}，共 {}",
            report.added, report.updated, report.total
        ),
        true,
    );
    Ok(report)
}

#[tauri::command]
pub async fn refresh_credits(
    window: WebviewWindow,
    state: State<'_, Arc<doubao::State>>,
) -> Result<Vec<AccountView>, String> {
    require_main(&window)?;
    let st = state.inner().clone();
    let st2 = st.clone();
    tauri::async_runtime::spawn_blocking(move || {
        doubao::refresh_all_credits(&st2);
        doubao::refresh_quota_pages(&st2);
    })
    .await
    .map_err(|e| e.to_string())?;
    let accs = st.accounts.lock().unwrap().clone();
    Ok(accs.iter().map(AccountView::from).collect())
}

#[tauri::command]
pub fn remove_account(
    window: WebviewWindow,
    state: State<'_, Arc<doubao::State>>,
    id: String,
) -> Result<(), String> {
    require_main(&window)?;
    let st = state.inner().clone();
    let mut accs = st.accounts.lock().unwrap();
    accs.retain(|a| a.id != id);
    accounts::save(&st.dir, &accs).map_err(|e| e.to_string())?;
    Ok(())
}

/// 发一条真实消息测试账号，返回耗时与错误。
#[tauri::command]
pub async fn test_account(
    window: WebviewWindow,
    state: State<'_, Arc<doubao::State>>,
    id: String,
) -> Result<Value, String> {
    require_main(&window)?;
    let st = state.inner().clone();
    let account = st
        .accounts
        .lock()
        .unwrap()
        .iter()
        .find(|a| a.id == id)
        .cloned()
        .ok_or("账号不存在")?;
    let started = std::time::Instant::now();
    let acc = account.clone();
    let out = tauri::async_runtime::spawn_blocking(move || {
        client::chat_once_account(
            &acc,
            "doubao",
            &[json!({"role":"user","content":"你好，用一句话介绍你自己"})],
        )
    })
    .await
    .map_err(|e| e.to_string())?;
    let ms = started.elapsed().as_millis() as u64;
    match out {
        Ok(r) => {
            if r.error.is_empty() {
                doubao::note_success(&st, &account.id);
            } else {
                doubao::note_failure(&st, &account.id, 0, &r.error);
            }
            Ok(json!({"text": r.text, "think": r.think, "error": r.error, "ms": ms}))
        }
        Err(e) => {
            doubao::note_failure(&st, &account.id, 0, &e);
            Ok(json!({"text": "", "think": "", "error": e, "ms": ms}))
        }
    }
}

#[tauri::command]
pub fn get_settings(
    window: WebviewWindow,
    state: State<'_, Arc<doubao::State>>,
) -> Result<Settings, String> {
    require_main(&window)?;
    Ok(state.inner().settings.lock().unwrap().clone())
}

#[tauri::command]
pub fn save_settings(
    window: WebviewWindow,
    state: State<'_, Arc<doubao::State>>,
    settings: Settings,
) -> Result<Settings, String> {
    require_main(&window)?;
    let st = state.inner().clone();
    let was_enabled = st.settings.lock().unwrap().gateway_enabled;
    let mut next = settings.normalize();
    if next.gateway_api_key.is_empty() {
        next.gateway_api_key = settings::new_key();
    }
    settings::save(&st.dir, &next).map_err(|e| e.to_string())?;
    *st.settings.lock().unwrap() = next.clone();
    // 关网关时 Qoder 还指着本网关的话，顺手断开，避免它继续打一个关掉的端口。
    if was_enabled && !next.gateway_enabled {
        let _ = qoder::disconnect(&st);
    }
    Ok(next)
}

#[derive(Serialize)]
pub struct GatewayInfo {
    pub enabled: bool,
    pub running: bool,
    pub port: u16,
    pub last_error: String,
    pub api_key: String,
    pub bind_all: bool,
}

#[tauri::command]
pub fn gateway_status(
    window: WebviewWindow,
    state: State<'_, Arc<doubao::State>>,
) -> Result<GatewayInfo, String> {
    require_main(&window)?;
    let st = state.inner().clone();
    let settings = st.settings.lock().unwrap().clone();
    let g = st.gateway.lock().unwrap().clone();
    Ok(GatewayInfo {
        enabled: settings.gateway_enabled,
        running: g.running,
        port: g.port,
        last_error: g.last_error,
        api_key: settings.gateway_api_key,
        bind_all: settings.bind_all,
    })
}

#[tauri::command]
pub fn gateway_key_rotate(
    window: WebviewWindow,
    state: State<'_, Arc<doubao::State>>,
) -> Result<String, String> {
    require_main(&window)?;
    let st = state.inner().clone();
    let mut settings = st.settings.lock().unwrap().clone();
    settings.gateway_api_key = settings::new_key();
    settings::save(&st.dir, &settings).map_err(|e| e.to_string())?;
    *st.settings.lock().unwrap() = settings.clone();
    Ok(settings.gateway_api_key)
}

#[tauri::command]
pub fn chat_models(window: WebviewWindow) -> Result<Vec<ModelInfo>, String> {
    require_main(&window)?;
    Ok(catalog::models())
}

#[tauri::command]
pub fn qoder_status(
    window: WebviewWindow,
    state: State<'_, Arc<doubao::State>>,
) -> Result<QoderState, String> {
    require_main(&window)?;
    Ok(qoder::status(state.inner()))
}

#[tauri::command]
pub fn qoder_connect(
    window: WebviewWindow,
    state: State<'_, Arc<doubao::State>>,
    ids: Vec<String>,
    default_model: String,
) -> Result<QoderState, String> {
    require_main(&window)?;
    qoder::connect(state.inner(), ids, &default_model)
}

#[tauri::command]
pub fn qoder_disconnect(
    window: WebviewWindow,
    state: State<'_, Arc<doubao::State>>,
) -> Result<QoderState, String> {
    require_main(&window)?;
    qoder::disconnect(state.inner())
}

#[tauri::command]
pub async fn debug_send(
    window: WebviewWindow,
    state: State<'_, Arc<doubao::State>>,
    account_id: Option<String>,
    prompt: String,
    model: String,
) -> Result<Value, String> {
    require_main(&window)?;
    let st = state.inner().clone();
    let account = match account_id {
        Some(id) => st
            .accounts
            .lock()
            .unwrap()
            .iter()
            .find(|a| a.id == id)
            .cloned()
            .ok_or("账号不存在")?,
        None => doubao::pick_account(&st).ok_or("没有可用账号")?,
    };
    let started = std::time::Instant::now();
    let acc = account.clone();
    let msgs = vec![json!({"role":"user","content":prompt})];
    let model2 = if model.is_empty() {
        "doubao".to_string()
    } else {
        model
    };
    let out = tauri::async_runtime::spawn_blocking(move || {
        client::chat_once_account(&acc, &model2, &msgs)
    })
    .await
    .map_err(|e| e.to_string())?;
    let ms = started.elapsed().as_millis() as u64;
    match out {
        Ok(r) => {
            if r.error.is_empty() {
                doubao::note_success(&st, &account.id);
            } else {
                doubao::note_failure(&st, &account.id, 0, &r.error);
            }
            Ok(json!({"text": r.text, "think": r.think, "error": r.error, "ms": ms}))
        }
        Err(e) => {
            doubao::note_failure(&st, &account.id, 0, &e);
            Ok(json!({"text": "", "think": "", "error": e, "ms": ms}))
        }
    }
}

#[tauri::command]
pub fn get_logs(
    window: WebviewWindow,
    state: State<'_, Arc<doubao::State>>,
) -> Result<Vec<logs::LogEntry>, String> {
    require_main(&window)?;
    Ok(logs::entries(&state.inner().dir))
}

#[tauri::command]
pub fn clear_logs(
    window: WebviewWindow,
    state: State<'_, Arc<doubao::State>>,
) -> Result<(), String> {
    require_main(&window)?;
    logs::clear(&state.inner().dir);
    Ok(())
}
