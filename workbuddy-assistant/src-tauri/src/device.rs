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
//! - 查询走后台单飞任务，绝不在 `list_accounts` 里同步阻塞界面。
//!
//! # 主动上报设备绑定（`sessions/report`）
//!
//! 助手的 OAuth 登录是在系统浏览器里完成授权，**不会**像官方桌面客户端那样调
//! `POST /v2/plugin/auth/sessions/report` 把 session 绑到本机设备。结果在服务端
//! `sessions` 里这条会话落在 `unknown_device_count`、`bound` 查出来是 `None`，
//! 徽标一旦回退到 `origin`（池收养账号为 `cloud`）就错显成「云端」。
//!
//! 因此用户在本机显式导入 / 重新登录（`import_accounts`）后，由 [`report_local_sessions`]
//! 对**本次写入且仍为当前**的 token 补做一次官方上报，并立即刷新缓存。只处理本机显式
//! 导入的票，绝不拿池里收养来、已绑定到其它设备的会话强绑本机。

use crate::accounts::Account;
use reqwest::header::{HeaderMap, HeaderValue, USER_AGENT};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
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
    // 与官方 `readTrimmed` 一致转小写（本机 `device-id` 与硬件 UUID 同值）
    let id = raw.trim().to_lowercase();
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

/// `/v2/plugin/auth/*` 身份请求客户端：不带 `x-client-platform`（见 `http::client_headers` 注释）。
fn auth_http_client() -> Result<reqwest::Client, reqwest::Error> {
    reqwest::Client::builder()
        .timeout(crate::http::TIMEOUT)
        .user_agent(crate::http::UA)
        .default_headers(crate::http::client_headers())
        .build()
}

/// 写入一条已查到的绑定结果，并清掉该 token 的失败退避（成功后不该继续被旧退避拦住）。
fn record_bound(state: &mut CacheState, account: &Account, bound: Option<String>) {
    let jti = token_jti(&account.token);
    state.fail_until.remove(&format!(
        "{}:{}",
        account.id,
        jti.as_deref().unwrap_or("")
    ));
    state.entries.insert(
        account.id.clone(),
        CacheEntry {
            token_jti: jti,
            bound,
            fetched_at_ms: now_ms(),
        },
    );
}

async fn run_refresh(app: AppHandle, dir: PathBuf, stale: Vec<Account>) {
    let client = match auth_http_client() {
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
                let mut state = cache_lock().lock().unwrap_or_else(|e| e.into_inner());
                record_bound(&mut state, account, bound);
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

// ── 设备绑定上报（对齐官方 SessionPresenceService） ─────────────────────────────

const REPORT_PATH: &str = "/v2/plugin/auth/sessions/report";
/// 官方 `SessionPresenceService` 单次 report 超时为 15s。
const REPORT_TIMEOUT_SECS: u64 = 15;
/// 官方桌面客户端走 axios 时的 UA；设备条目里 `user_agent` 也展示它。
const OFFICIAL_DESKTOP_UA: &str = "axios/1.16.1";
/// 读不到本机 WorkBuddy.app 版本时的兜底版本。
const FALLBACK_DESKTOP_VERSION: &str = "5.13.2";

/// JS `encodeURIComponent` 等价编码：UTF-8 字节百分号编码，仅保留 `A-Za-z0-9-_.!~*'()`。
fn encode_uri_component(input: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(input.len());
    for b in input.as_bytes() {
        let keep = b.is_ascii_alphanumeric()
            || matches!(*b, b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')');
        if keep {
            out.push(*b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
    out
}

/// 官方 `encodeDeviceNameHeader`：trim 后按 Unicode 码点截前 64 个，再 URI 编码。
fn device_name_header(device_name: &str) -> Option<String> {
    let trimmed = device_name.trim();
    if trimmed.is_empty() {
        return None;
    }
    let clipped: String = trimmed.chars().take(64).collect();
    Some(encode_uri_component(&clipped))
}

/// 官方 `X-Client-Platform` 取值（`toWorkbuddyClientPlatform`）。
fn client_platform_name() -> &'static str {
    if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(target_os = "windows") {
        "windows"
    } else {
        "linux"
    }
}

/// 构造 `sessions/report` 所需的设备与客户端身份头（纯函数，便于单测断言）。
///
/// 实测验证过：只带 `X-Device-Id` 三件套、不带 `X-Client-*` 时，服务端返回 200 `{}`
/// 但**不会绑定设备**；补齐 `X-Client-Version / X-Client-Platform / X-Client-Product`
/// 后同一 token 立即绑定成功。因此这组头不是装饰，而是后端识别桌面会话的依据。
fn report_identity_headers(
    local_id: &str,
    device_name: &str,
    client_version: &str,
) -> HeaderMap {
    let mut h = HeaderMap::new();
    let insert = |k: &'static str, v: &str, h: &mut HeaderMap| {
        if let Ok(val) = HeaderValue::from_str(v) {
            h.insert(k, val);
        }
    };
    insert("X-Device-Id", local_id, &mut h);
    insert("X-Channel-Device-Id", local_id, &mut h);
    if let Some(name) = device_name_header(device_name) {
        insert("X-Device-Name", &name, &mut h);
    }
    insert("X-Client-Version", client_version, &mut h);
    insert("X-Client-Platform", client_platform_name(), &mut h);
    insert("X-Client-Product", "WorkBuddy", &mut h);
    if let Ok(ua) = HeaderValue::from_str(OFFICIAL_DESKTOP_UA) {
        h.insert(USER_AGENT, ua);
    }
    h
}

/// 官方 `reportAccepted`：非对象或无 `code` 字段都算接受；有 `code` 时必须严格等于数字 `0`。
fn report_accepted(body: Option<&Value>) -> bool {
    match body.and_then(Value::as_object) {
        Some(map) => match map.get("code") {
            None => true,
            Some(code) => code.as_i64() == Some(0),
        },
        None => true,
    }
}

/// 从 `Info.plist` XML 中提取 `CFBundleShortVersionString`。
fn parse_plist_version(xml: &str) -> Option<String> {
    let key_idx = xml.find("<key>CFBundleShortVersionString</key>")?;
    let rest = &xml[key_idx..];
    let open = rest.find("<string>")? + "<string>".len();
    let close = rest[open..].find("</string>")? + open;
    let v = rest[open..close].trim();
    (!v.is_empty()).then(|| v.to_string())
}

fn desktop_client_version() -> &'static str {
    static VERSION: OnceLock<String> = OnceLock::new();
    VERSION.get_or_init(|| {
        std::fs::read_to_string("/Applications/WorkBuddy.app/Contents/Info.plist")
            .ok()
            .and_then(|xml| parse_plist_version(&xml))
            .unwrap_or_else(|| FALLBACK_DESKTOP_VERSION.to_string())
    })
}

/// 与官方 `getFriendlyDeviceName()` 一致：macOS 取 `scutil --get ComputerName`，去掉 `.local`。
fn friendly_device_name() -> String {
    let raw = std::process::Command::new("scutil")
        .args(["--get", "ComputerName"])
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .unwrap_or_default();
    let trimmed = raw.trim().trim_end_matches(".local");
    if trimmed.is_empty() {
        "unknown-device".to_string()
    } else {
        trimmed.to_string()
    }
}

/// 调官方 `POST /v2/plugin/auth/sessions/report`：空 body，设备信息全靠请求头传递。
async fn post_session_report(
    client: &reqwest::Client,
    account: &Account,
    local_id: &str,
) -> Result<(), String> {
    let host = crate::commands::account_host(account);
    let base = host.trim_end_matches('/');
    let url = format!("{base}{REPORT_PATH}");
    let domain = reqwest::Url::parse(&url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string));
    let mut headers =
        report_identity_headers(local_id, &friendly_device_name(), desktop_client_version());
    if let Some(d) = domain {
        if let Ok(v) = HeaderValue::from_str(&d) {
            headers.insert("X-Domain", v);
        }
    }

    let resp = client
        .post(&url)
        .bearer_auth(&account.token)
        .headers(headers)
        .body("")
        .timeout(Duration::from_secs(REPORT_TIMEOUT_SECS))
        .send()
        .await
        .map_err(|e| format!("设备上报请求失败：{e}"))?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(format!("设备上报 HTTP {}", status.as_u16()));
    }
    let body: Option<Value> = serde_json::from_str(&text).ok();
    if report_accepted(body.as_ref()) {
        Ok(())
    } else {
        Err("服务端未接受设备上报（code 非 0）".to_string())
    }
}

/// 用户在本机显式导入 / 重新登录后，为本次写入且当前仍生效的 token 上报本机设备绑定。
///
/// - 只处理 `imported_tokens` 里的 token，防止把池里其它机器登录的会话强绑到本机；
/// - 上报成功后立即复查 `sessions` 并写入缓存，保证 `import_accounts` 返回后前端
///   `list_accounts` 一次就能拿到 `bound_device_id = 本机`（无需等下一轮后台补查）；
/// - 返回成功上报的账号数，单个失败不影响导入结果本身。
pub async fn report_local_sessions(
    app: &AppHandle,
    dir: &Path,
    imported_tokens: &[String],
) -> usize {
    if imported_tokens.is_empty() {
        return 0;
    }
    let Some(local_id) = local_device_id() else {
        return 0;
    };
    let wanted: HashSet<&str> = imported_tokens.iter().map(String::as_str).collect();
    let mut seen_ids = HashSet::new();
    let targets: Vec<Account> = crate::accounts::load_accounts(dir)
        .into_iter()
        .filter(|a| wanted.contains(a.token.as_str()) && seen_ids.insert(a.id.clone()))
        .collect();
    if targets.is_empty() {
        return 0;
    }
    let Ok(client) = auth_http_client() else {
        return 0;
    };

    let mut ok_count = 0;
    let mut changed = false;
    for (i, account) in targets.iter().enumerate() {
        if i > 0 {
            crate::http::account_gap().await;
        }
        if post_session_report(&client, account, &local_id).await.is_err() {
            continue;
        }
        ok_count += 1;
        // 服务端刚写完可能偶发读延迟：查询失败或未返回时，以上报已成功的本机绑定为准。
        let bound = match fetch_bound_device(&client, account).await {
            Ok(Some(b)) => b,
            _ => local_id.clone(),
        };
        let mut state = cache_lock().lock().unwrap_or_else(|e| e.into_inner());
        record_bound(&mut state, account, Some(bound));
        changed = true;
    }

    if changed {
        if let Ok(state) = cache_lock().lock() {
            save_disk(dir, &state);
        }
        let _ = app.emit(DEVICE_EVENT, ());
    }
    ok_count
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

    #[test]
    fn device_name_header_matches_encode_uri_component_and_64_chars() {
        assert_eq!(
            device_name_header("  waxilo's Mac mini  "),
            Some("waxilo's%20Mac%20mini".to_string())
        );
        assert_eq!(device_name_header("   "), None);
        assert_eq!(
            device_name_header("小木 & 电脑"),
            Some("%E5%B0%8F%E6%9C%A8%20%26%20%E7%94%B5%E8%84%91".to_string())
        );
        // 64 个码点截断（中文按 1 个码点计，不是按字节）
        let long = "汉".repeat(70);
        let encoded = device_name_header(&long).unwrap();
        assert_eq!(encoded.matches("%E6%B1%89").count(), 64);
    }

    #[test]
    fn report_identity_headers_carry_device_and_client_identity() {
        let h = report_identity_headers("dev-123", "My Mac", "5.13.2");
        assert_eq!(h.get("X-Device-Id").unwrap(), "dev-123");
        assert_eq!(h.get("X-Channel-Device-Id").unwrap(), "dev-123");
        assert_eq!(h.get("X-Device-Name").unwrap(), "My%20Mac");
        assert_eq!(h.get("X-Client-Version").unwrap(), "5.13.2");
        assert_eq!(h.get("X-Client-Product").unwrap(), "WorkBuddy");
        assert_eq!(
            h.get("X-Client-Platform").unwrap(),
            client_platform_name(),
            "平台头随构建平台变化（Windows 上是 windows，不是写死的 macos）"
        );
        // 这里只出现桌面平台声明，不携带计费接口的 `web` 值
        assert_ne!(h.get("x-client-platform").unwrap(), "web");
    }

    #[test]
    fn report_accepted_matches_official_rule() {
        assert!(report_accepted(None));
        assert!(report_accepted(Some(&json!({}))));
        assert!(report_accepted(Some(&json!({ "code": 0 }))));
        assert!(!report_accepted(Some(&json!({ "code": 1 }))));
        assert!(!report_accepted(Some(&json!({ "code": "0" }))));
        assert!(report_accepted(Some(&json!("plain string"))));
    }

    #[test]
    fn parses_desktop_version_from_info_plist() {
        let xml = r#"<plist><dict><key>CFBundleName</key><string>WorkBuddy</string><key>CFBundleShortVersionString</key><string>5.13.2</string></dict></plist>"#;
        assert_eq!(parse_plist_version(xml), Some("5.13.2".to_string()));
        assert_eq!(parse_plist_version("<dict/>"), None);
    }
}
