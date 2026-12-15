//! 前端命令。只接受主窗口调用；账号凭据不出后端。

use serde::Serialize;
use serde_json::{json, Value};
use std::sync::Arc;
use tauri::{AppHandle, State, WebviewWindow};
use tauri_plugin_autostart::ManagerExt;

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

/// 发送一条测试通知，返回推送服务的原始响应（便于用户自查配置）。
#[tauri::command]
pub async fn test_notify(window: WebviewWindow, webhook: String) -> Result<String, String> {
    require_main(&window)?;
    crate::notify::send(&webhook, "【测试】通知配置正常").await
}

/// 是否已注册开机自启动（以操作系统状态为准，不写进 settings.json）。
#[tauri::command]
pub fn get_autostart(app: AppHandle) -> Result<bool, String> {
    app.autolaunch()
        .is_enabled()
        .map_err(|e| format!("读取开机自启动状态失败：{e}"))
}

/// 开启/关闭开机自启动，返回落定后的真实状态。
#[tauri::command]
pub fn set_autostart(app: AppHandle, enabled: bool) -> Result<bool, String> {
    let autolaunch = app.autolaunch();
    let res = if enabled {
        autolaunch.enable()
    } else {
        autolaunch.disable()
    };
    res.map_err(|e| format!("设置开机自启动失败：{e}"))?;
    autolaunch
        .is_enabled()
        .map_err(|e| format!("读取开机自启动状态失败：{e}"))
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
pub async fn checkin_one(
    window: WebviewWindow,
    state: State<'_, Arc<doubao::State>>,
    id: String,
) -> Result<AccountView, String> {
    require_main(&window)?;
    let st = state.inner().clone();
    let acc = tauri::async_runtime::spawn_blocking(move || {
        doubao::checkin::checkin_one(&st, &id, "手动签到")
    })
    .await
    .map_err(|e| e.to_string())??;
    Ok(AccountView::from(&acc))
}

#[tauri::command]
pub async fn checkin_all(
    window: WebviewWindow,
    state: State<'_, Arc<doubao::State>>,
) -> Result<Vec<AccountView>, String> {
    require_main(&window)?;
    let st = state.inner().clone();
    let list = tauri::async_runtime::spawn_blocking(move || {
        doubao::checkin::checkin_all(&st, "全部签到", false)
    })
    .await
    .map_err(|e| e.to_string())??;
    Ok(list.iter().map(AccountView::from).collect())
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
    // 关网关时 Qoder / Codex 还指着本网关的话，顺手断开，避免它们继续打一个关掉的端口。
    if was_enabled && !next.gateway_enabled {
        let _ = qoder::disconnect(&st);
        let _ = crate::codex::disconnect(&st.dir);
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
pub fn codex_status(window: WebviewWindow) -> Result<crate::codex::CodexState, String> {
    require_main(&window)?;
    Ok(crate::codex::state())
}

#[tauri::command]
pub fn codex_connect(
    window: WebviewWindow,
    state: State<'_, Arc<doubao::State>>,
    models: Vec<String>,
    default_model: String,
) -> Result<crate::codex::CodexState, String> {
    require_main(&window)?;
    let st = state.inner().clone();
    let settings = st.settings.lock().unwrap().clone();
    if !settings.gateway_enabled {
        return Err("网关未开启，先开启网关再接入".into());
    }
    // 用实际监听端口，而不是设置里的期望端口：改了端口但还没重启监听时，
    // 写进 Codex 的地址会指向一个没人监的端口。
    let port = {
        let g = st.gateway.lock().unwrap().clone();
        if g.running { g.port } else { settings.gateway_port }
    };
    let all = crate::doubao::catalog::models();
    let picked = crate::codex::pick_models(&all, &models)?;
    if !picked.iter().any(|(id, _)| *id == default_model.trim()) {
        return Err(format!("默认模型 {default_model} 不在所选模型里"));
    }
    let st_out = crate::codex::connect(
        port,
        &settings.gateway_api_key,
        default_model.trim(),
        &picked,
        &st.dir,
    )?;
    logs::push(
        &st.dir,
        logs::CAT_SYSTEM,
        "",
        &format!("Codex 接入完成：{} 个模型", picked.len()),
        true,
    );
    Ok(st_out)
}

#[tauri::command]
pub fn codex_disconnect(
    window: WebviewWindow,
    state: State<'_, Arc<doubao::State>>,
) -> Result<crate::codex::CodexState, String> {
    require_main(&window)?;
    let st = state.inner().clone();
    let out = crate::codex::disconnect(&st.dir)?;
    logs::push(&st.dir, logs::CAT_SYSTEM, "", "Codex 接入已断开", true);
    Ok(out)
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
