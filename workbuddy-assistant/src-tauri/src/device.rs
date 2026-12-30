//! 账号 token 绑定的设备 ID —— **只给「本地登录 / 云端」徽标用的投影事实**。
//!
//! # 为什么不复用 `broker::origin_of`
//!
//! `origin` 回答的是「这个账号条目是不是从云端池收养来的」（存在 `cloud_ids` 里），
//! 它决定续签与删除归属，但回答不了「这张 token 到底是在哪台设备上登录的」——
//! 于是会出现「本机正在登录的账号在 `cloud_ids` 里被标成云端」之类的错标。
//!
//! 服务端真实的绑定关系是：WorkBuddy 登录后调 `/v2/plugin/auth/sessions/report` 把
//! **session（token JWT 的 `sid`）↔ 设备 ID** 上报绑定；`GET /v2/plugin/auth/sessions`
//! 返回 `current_device_id`（当前 token session 绑定的设备 ID，未绑定为 null）以及
//! `known_devices[].sessions[].session_id`（已绑定 session 到设备的映射）。
//!
//! # 边界（2026-12-30 与用户确认）
//!
//! - 本模块**只投影给界面打标签**，不改 `origin`、不碰续签 / 删除归属。
//! - 只有查到**非空**绑定设备 ID 才下发 `bound_device_id = Some(id)`；未绑定（null）、
//!   还没查到、查询失败一律下发 `None` —— 前端收到 `None` 回退原 `origin` 标签，绝不误标。
//! - 缓存按 **token `jti`** 校验：账号一换新 token（`jti` 变化），旧缓存自动作废，
//!   不会拿上一张票的绑定结果贴新票。
//! - 网络请求放后台单飞任务，绝不在 `list_accounts` 里同步阻塞界面。

use crate::accounts::Account;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;
use tauri::{AppHandle, Emitter};

/// 绑定设备信息更新事件（空载荷；界面收到后重拉 `list_accounts` 投影即可）。
pub const DEVICE_EVENT: &str = "account-device-updated";

/// 已查到结果的缓存有效期（毫秒）；过期只触发后台重查，期间仍展示旧结果。
const CACHE_TTL_MS: i64 = 10 * 60 * 1000;
/// 查询失败后的重试退避（毫秒），避免断网 / 死票每次刷列表都重打接口。
const FAIL_BACKOFF_MS: i64 = 3 * 60 * 1000;
/// 单次请求超时（秒）：挂在后台，10 秒拿不到就按失败退避处理。
const REQ_TIMEOUT_SECS: u64 = 10;

const CACHE_FILE: &str = "bound-device-cache.json";

#[derive(Serialize, Deserialize, Clone, Debug)]
struct CacheEntry {
    /// 查询时那张 token 的 JWT `jti`；换票后必须重查
    token_jti: Option<String>,
    /// 服务端返回的非空绑定设备 ID；`None` 表示明确查到「未绑定设备」
    bound: Option<String>,
    fetched_at_ms: i64,
}

#[derive(Default)]
struct CacheState {
    /// 按账号 id 存
    entries: HashMap<String, CacheEntry>,
    /// 失败退避：key = `account_id:jti` → 下次允许重试的时刻（仅内存，不落盘）
    fail_until: HashMap<String, i64>,
    loaded_dir: Option<PathBuf>,
}

static CACHE: OnceLock<Mutex<CacheState>> = OnceLock::new();
static LOCAL_DEVICE_ID: OnceLock<String> = OnceLock::new();
static IN_FLIGHT: AtomicBool = AtomicBool::new(false);

fn cache_lock() -> &'static Mutex<CacheState> {
    CACHE.get_or_init(|| Mutex::new(CacheState::default()))
}

fn cache_path(dir: &Path) -> PathBuf {
    dir.join(CACHE_FILE)
}

/// 确保落盘缓存已读入内存（只读一次）。
fn ensure_loaded(state: &mut CacheState, dir: &Path) {
    if state.loaded_dir.as_deref() == Some(dir) {
        return;
    }
    state.entries.clear();
    state.fail_until.clear();
    if let Ok(text) = std::fs::read_to_string(cache_path(dir)) {
        if let Ok(map) = serde_json::from_str::<BTreeMap<String, CacheEntry>>(&text) {
            for (k, v) in map {
                state.entries.insert(k, v);
            }
        }
    }
    state.loaded_dir = Some(dir.to_path_buf());
}

/// 原子落盘（先写临时文件再改名）。
fn save_disk(dir: &Path, state: &CacheState) {
    let map: BTreeMap<&String, &CacheEntry> = state.entries.iter().collect();
    if let Ok(text) = serde_json::to_string(&map) {
        let target = cache_path(dir);
        let tmp = target.with_extension("json.tmp");
        if std::fs::write(&tmp, text).is_ok() {
            let _ = std::fs::rename(&tmp, &target);
        }
    }
}

/// 本机设备 ID：WorkBuddy `getStableDeviceId()` 落盘的 `~/.workbuddy/device-id`。
/// 跨平台同路径（桌面端配置目录恒为 `~/.workbuddy`）。只缓存非空值，首次读不到允许重试。
pub fn local_device_id() -> Option<String> {
    if let Some(s) = LOCAL_DEVICE_ID.get() {
        return Some(s.clone());
    }
    let path = dirs::home_dir()?.join(".workbuddy").join("device-id");
    let raw = std::fs::read_to_string(path).ok()?;
    let id = raw.trim().to_string();
    if id.is_empty() {
        return None;
    }
    let _ = LOCAL_DEVICE_ID.set(id.clone());
    Some(id)
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn jwt_claim_str(token: &str, key: &str) -> Option<String> {
    use base64::Engine;
    let part = token.split('.').nth(1)?;
    // JWT 的 base64url 不带 padding，补齐后再解
    let mut padded = part.replace('-', "+").replace('_', "/");
    while padded.len() % 4 != 0 {
        padded.push('=');
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(padded)
        .ok()?;
    let v: Value = serde_json::from_slice(&bytes).ok()?;
    v.get(key)?.as_str().map(str::to_string)
}

fn token_jti(token: &str) -> Option<String> {
    jwt_claim_str(token, "jti")
}

fn token_sid(token: &str) -> Option<String> {
    jwt_claim_str(token, "sid").or_else(|| jwt_claim_str(token, "session_state"))
}

fn non_empty_str(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// 从 `/v2/plugin/auth/sessions` 响应里提取当前 token 绑定的设备 ID。
///
/// 优先用服务端算好的 `current_device_id`；它是 null 时退回用 token 的 `sid`
/// 去 `known_devices[].sessions[]` 里匹配（与服务端绑定表同一映射）。
pub(crate) fn parse_bound_device(body: &Value, token: &str) -> Option<String> {
    if let Some(id) = non_empty_str(body.get("current_device_id")) {
        return Some(id);
    }
    let sid = token_sid(token)?;
    for dev in body.get("known_devices")?.as_array()? {
        let Some(device_id) = non_empty_str(dev.get("device_id")) else {
            continue;
        };
        let matched = dev
            .get("sessions")
            .and_then(Value::as_array)
            .map(|list| {
                list.iter()
                    .any(|s| s.get("session_id").and_then(Value::as_str) == Some(sid.as_str()))
            })
            .unwrap_or(false);
        if matched {
            return Some(device_id);
        }
    }
    None
}

/// 查询一张 token 绑定的设备 ID。
///
/// 返回 `Ok(None)` = 请求成功、服务端明确告知未绑定设备；
/// `Err(_)` = 网络失败 / 非 2xx / 非 JSON（调用方据此退避，且不污染已有缓存）。
async fn fetch_bound_device(
    client: &reqwest::Client,
    account: &Account,
) -> Result<Option<String>, String> {
    let host = crate::commands::account_host(account);
    let url = format!("{}/v2/plugin/auth/sessions", host.trim_end_matches('/'));
    let domain = reqwest::Url::parse(&url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string));

    let mut req = client
        .get(&url)
        .bearer_auth(&account.token)
        .timeout(Duration::from_secs(REQ_TIMEOUT_SECS));
    if let Some(d) = domain {
        req = req.header("X-Domain", d);
    }
    let resp = req
        .send()
        .await
        .map_err(|e| format!("请求 sessions 接口失败：{e}"))?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(format!("HTTP {}", status.as_u16()));
    }
    let body: Value = serde_json::from_str(&text)
        .map_err(|_| format!("sessions 接口返回非 JSON（HTTP {}）", status.as_u16()))?;
    Ok(parse_bound_device(&body, &account.token))
}

/// 读缓存里「与当前 token 匹配」的非空绑定设备 ID（供 `AccountView` 投影）。
/// 不校验 TTL —— 旧结果比闪回成 fallback 稳定，TTL 只控制后台何时补查。
pub fn bound_for(dir: &Path, account: &Account) -> Option<String> {
    let jti = token_jti(&account.token);
    let mut state = cache_lock().lock().ok()?;
    ensure_loaded(&mut state, dir);
    state
        .entries
        .get(&account.id)
        .filter(|e| e.token_jti == jti)
        .and_then(|e| e.bound.clone())
}

/// 触发一轮后台补查（单飞、不阻塞调用方）。没有过期项时立即返回、不发请求。
pub fn refresh_stale(app: &AppHandle) {
    let Ok(dir) = crate::commands::try_data_dir(app) else {
        return;
    };
    let now = now_ms();
    let stale: Vec<Account> = {
        let mut state = cache_lock().lock().unwrap_or_else(|e| e.into_inner());
        ensure_loaded(&mut state, &dir);
        crate::accounts::load_accounts(&dir)
            .into_iter()
            .filter(|a| is_stale(&state, a, now))
            .collect()
    };
    if stale.is_empty() {
        return;
    }
    if IN_FLIGHT.swap(true, Ordering::SeqCst) {
        return;
    }

    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        run_refresh(app.clone(), dir, stale).await;
        IN_FLIGHT.store(false, Ordering::SeqCst);
    });
}

fn is_stale(state: &CacheState, account: &Account, now: i64) -> bool {
    let jti = token_jti(&account.token);
    let fail_key = format!("{}:{}", account.id, jti.as_deref().unwrap_or(""));
    if state.fail_until.get(&fail_key).copied().unwrap_or(0) > now {
        return false;
    }
    match state.entries.get(&account.id) {
        Some(e) => e.token_jti != jti || now - e.fetched_at_ms >= CACHE_TTL_MS,
        None => true,
    }
}

async fn run_refresh(app: AppHandle, dir: PathBuf, stale: Vec<Account>) {
    // 与 `/v2/plugin/auth/*` 同族身份：不带 `x-client-platform`（见 `http::client_headers` 注释）。
    let client = match reqwest::Client::builder()
        .timeout(crate::http::TIMEOUT)
        .user_agent(crate::http::UA)
        .default_headers(crate::http::client_headers())
        .build()
    {
        Ok(c) => c,
        Err(_) => return,
    };

    let mut changed = false;
    for (i, account) in stale.iter().enumerate() {
        // 批量请求保持间隔，避免一条 IP 上零间隔连发（与签到 / 积分拉取同规范）。
        if i > 0 {
            crate::http::account_gap().await;
        }
        match fetch_bound_device(&client, account).await {
            Ok(bound) => {
                let entry = CacheEntry {
                    token_jti: token_jti(&account.token),
                    bound,
                    fetched_at_ms: now_ms(),
                };
                let mut state = cache_lock().lock().unwrap_or_else(|e| e.into_inner());
                state.entries.insert(account.id.clone(), entry);
                changed = true;
            }
            Err(_) => {
                // 失败只写内存退避、不覆盖已有结果，界面继续用旧值或原标签。
                let mut state = cache_lock().lock().unwrap_or_else(|e| e.into_inner());
                let key = format!(
                    "{}:{}",
                    account.id,
                    token_jti(&account.token).as_deref().unwrap_or("")
                );
                state.fail_until.insert(key, now_ms() + FAIL_BACKOFF_MS);
            }
        }
    }

    if let Ok(state) = cache_lock().lock() {
        save_disk(&dir, &state);
    }
    if changed {
        let _ = app.emit(DEVICE_EVENT, ());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn fake_jwt(jti: &str, sid: &str) -> String {
        use base64::Engine;
        let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        format!(
            "{}.{}.sig",
            b64.encode(b"{\"alg\":\"none\"}"),
            b64.encode(format!("{{\"jti\":\"{jti}\",\"sid\":\"{sid}\"}}"))
        )
    }

    #[test]
    fn current_device_id_wins_and_null_falls_back_to_sid_matching() {
        let tok = fake_jwt("j1", "sid-a");
        // current_device_id 非空时直接采信
        assert_eq!(
            parse_bound_device(&json!({ "current_device_id": "dev-self" }), &tok),
            Some("dev-self".into())
        );
        // current_device_id 为 null 但 sid 在设备 sessions 列表里 → 匹配出该设备
        let body = json!({
            "current_device_id": null,
            "known_devices": [
                { "device_id": "dev-other", "sessions": [{ "session_id": "sid-b" }] },
                { "device_id": "dev-match", "sessions": [{ "session_id": "sid-a" }] }
            ]
        });
        assert_eq!(parse_bound_device(&body, &tok), Some("dev-match".into()));
    }

    #[test]
    fn unbound_or_malformed_yields_none() {
        let tok = fake_jwt("j1", "sid-a");
        assert_eq!(
            parse_bound_device(&json!({ "current_device_id": null, "known_devices": [], "unknown_device_count": 2 }), &tok),
            None
        );
        assert_eq!(parse_bound_device(&json!({}), &tok), None);
        assert_eq!(parse_bound_device(&json!({ "current_device_id": "" }), &tok), None);
    }
}
