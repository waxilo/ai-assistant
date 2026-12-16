//! 豆包上游 HTTP 客户端（纯 HTTP，不依赖浏览器）。
//!
//! 反代只需要一个有效的 `sessionid`，用它在网页端会话上发一条消息，
//! 流回 SSE。账号里的 `session_id` 来自本机豆包客户端的 Local State。

use crate::doubao::accounts::Account;
use crate::doubao::catalog;
use crate::doubao::local::{self, DeviceInfo};
use crate::doubao::protocol;
use crate::doubao::sse::Delta;
use serde_json::Value;
use std::io::Read;
use std::sync::OnceLock;
use std::time::Duration;

const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/148.0.0.0 Safari/537.36";

const CREDIT_URL: &str =
    "https://www.doubao.com/commerce/benefit_supply/credit/get_credit_num_optional_tasks";
const SUBSCRIPTION_URL: &str = "https://www.doubao.com/alice/commerce/sale/subscription/list/";
const TOKEN_BEAT_URL: &str = "https://accounts.doubao.com/passport/token/beat/web/";
const CHECKIN_DETAIL_URL: &str = "https://www.doubao.com/alice/ug/campaign/v3/detail/";
const CHECKIN_CLAIM_URL: &str = "https://www.doubao.com/alice/ug/campaign/landing/checkin";
const CHECKIN_CAMPAIGN_GROUP: &str = "pc_incentive_task_mvp_v3";
const LOGIN_INVALID_CODE: i64 = 710012001;
/// 豆包通用「系统错误」，积分/套餐/活动接口都会用它表示被拒（如缺签名、触发风控），
/// 不代表账号没有签到活动。
const GENERIC_SYSTEM_ERROR_CODE: i64 = 710010702;
const CHECKIN_WEB_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) DoubaoDesktop/2.32.6 Chrome/147.0.7727.149 Safari/537.36";
const CHECKIN_DESKTOP_UA_PREFIX: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/147.0.7727.149 Safari/537.36 SamanthaDoubao/";

fn client() -> &'static reqwest::blocking::Client {
    static CLIENT: OnceLock<reqwest::blocking::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::blocking::Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_secs(20))
            .timeout(Duration::from_secs(600))
            .build()
            .expect("build http client")
    })
}

pub fn chat_account(
    account: &Account,
    model: &str,
    messages: &[Value],
    on_delta: &mut dyn FnMut(Delta),
) -> Result<(), String> {
    chat(&account.session_id, model, messages, on_delta)
}

/// 发起一次对话，把每个增量回调出去。网络层错误返回 Err；上游业务错误通过
/// `Delta::Error` 回调（便于网关统一转成 OpenAI 错误帧）。
pub fn chat(
    session_id: &str,
    model: &str,
    messages: &[Value],
    on_delta: &mut dyn FnMut(Delta),
) -> Result<(), String> {
    let spec = catalog::find(model);
    let body = protocol::chat_payload(messages, &spec)?;
    let resp = client()
        .post(protocol::chat_url())
        .header("content-type", "application/json")
        .header("accept", "text/event-stream")
        .header("origin", "https://www.doubao.com")
        .header("referer", "https://www.doubao.com/chat/")
        .header("user-agent", UA)
        .header("agw-js-conv", "str")
        .header("cookie", format!("sessionid={session_id}"))
        .json(&body)
        .send()
        .map_err(|e| format!("请求豆包失败：{e}"))?;

    let status = resp.status();
    let is_sse = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.contains("event-stream"))
        .unwrap_or(false);
    if !status.is_success() || !is_sse {
        let text = resp.text().unwrap_or_default();
        let code = http_error_code(status.as_u16(), &text);
        on_delta(Delta::Error {
            code,
            message: if is_sse {
                format!("HTTP {}：{}", status.as_u16(), brief(&text))
            } else {
                json_error_message(&text).unwrap_or_else(|| brief(&text))
            },
        });
        return Ok(());
    }

    let mut resp = resp;
    let mut buf = [0u8; 8192];
    let mut pending: Vec<u8> = Vec::new();
    let mut saw_end = false;
    loop {
        let n = resp
            .read(&mut buf)
            .map_err(|e| format!("读取豆包流失败：{e}"))?;
        if n == 0 {
            break;
        }
        pending.extend(buf[..n].iter().copied().filter(|b| *b != b'\r'));
        while let Some(pos) = find_blank_line(&pending) {
            let frame: Vec<u8> = pending.drain(..pos + 2).collect();
            if process_frame(&frame[..pos], on_delta) {
                saw_end = true;
            }
        }
    }
    if !pending.is_empty() {
        saw_end |= process_frame(&pending, on_delta);
    }
    if !saw_end {
        on_delta(Delta::End);
    }
    Ok(())
}

/// 拉取模型目录（`/alice/user/config/pull` object 1004）并取出 `menu_conf_v2`。
/// 目录接口除 `sessionid` 外还要求首页下发的 `ttwid`，所以先访问一次首页收集 cookie。
pub fn fetch_catalog(session_id: &str) -> Result<Value, String> {
    let cookie = home_cookies(session_id);
    let raw_client = reqwest::blocking::Client::builder()
        .no_proxy()
        .connect_timeout(Duration::from_secs(20))
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|e| e.to_string())?;
    let resp = raw_client
        .post(protocol::config_url())
        .header("content-type", "application/json")
        .header("accept", "application/json, text/plain, */*")
        .header("origin", "https://www.doubao.com")
        .header("referer", "https://www.doubao.com/chat/")
        .header("user-agent", UA)
        .header("cookie", cookie)
        .json(&serde_json::json!({"objects": [1004], "reason": 1}))
        .send()
        .map_err(|e| format!("拉取模型目录失败：{e}"))?;
    let status = resp.status();
    let text = resp.text().map_err(|e| format!("读取模型目录失败：{e}"))?;
    if !status.is_success() {
        return Err(format!("HTTP {}", status.as_u16()));
    }
    let v: Value =
        serde_json::from_str(&text).map_err(|e| format!("模型目录不是 JSON：{e}"))?;
    let code = v.get("code").and_then(|x| x.as_i64()).unwrap_or(0);
    if code != 0 {
        let msg = v
            .get("msg")
            .or_else(|| v.get("message"))
            .and_then(|x| x.as_str())
            .unwrap_or("模型目录查询失败");
        return Err(format!("{msg}（{code}）"));
    }
    let raw = v
        .pointer("/data/configs/0/value")
        .and_then(|x| x.as_str())
        .ok_or("模型目录响应缺少 configs[0].value")?;
    let cfg: Value = serde_json::from_str(raw).map_err(|e| format!("解析目录配置失败：{e}"))?;
    cfg.get("menu_conf_v2")
        .cloned()
        .ok_or_else(|| "目录配置缺少 menu_conf_v2".to_string())
}

/// 访问一次豆包首页，收集 `ttwid` 等 Set-Cookie（手动跟随跳转）。
fn home_cookies(session_id: &str) -> String {
    let Ok(c) = reqwest::blocking::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(20))
        .timeout(Duration::from_secs(20))
        .build()
    else {
        return format!("sessionid={session_id}");
    };
    let mut jar = vec![("sessionid".to_string(), session_id.to_string())];
    let mut url = "https://www.doubao.com/chat/".to_string();
    for _ in 0..4 {
        let Ok(resp) = c
            .get(&url)
            .header("user-agent", UA)
            .header("accept", "text/html,application/xhtml+xml")
            .header(
                "cookie",
                jar.iter()
                    .map(|(k, v)| format!("{k}={v}"))
                    .collect::<Vec<_>>()
                    .join("; "),
            )
            .send()
        else {
            break;
        };
        collect_cookies(resp.headers(), &mut jar);
        let status = resp.status();
        if status.is_redirection() {
            let Some(loc) = resp.headers().get("location").and_then(|v| v.to_str().ok()) else {
                break;
            };
            url = if loc.starts_with("http") {
                loc.to_string()
            } else {
                format!("https://www.doubao.com{loc}")
            };
            continue;
        }
        break;
    }
    jar.iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("; ")
}

fn collect_cookies(headers: &reqwest::header::HeaderMap, jar: &mut Vec<(String, String)>) {
    for value in headers.get_all("set-cookie") {
        let Ok(line) = value.to_str() else {
            continue;
        };
        let first = line.split(';').next().unwrap_or("");
        let Some((k, v)) = first.split_once('=') else {
            continue;
        };
        let k = k.trim();
        let v = v.trim();
        if k.is_empty() {
            continue;
        }
        if let Some(slot) = jar.iter_mut().find(|(name, _)| name == k) {
            slot.1 = v.to_string();
        } else {
            jar.push((k.to_string(), v.to_string()));
        }
    }
}

/// 一次性对话：收集正文与思考，供「测试账号」使用。
#[derive(Debug, Default)]
pub struct ChatResult {
    pub text: String,
    pub think: String,
    pub error: String,
}

pub fn chat_once(session_id: &str, model: &str, messages: &[Value]) -> Result<ChatResult, String> {
    let mut out = ChatResult::default();
    chat(session_id, model, messages, &mut |d| match d {
        Delta::Text(t) => out.text.push_str(&t),
        Delta::Think(t) => out.think.push_str(&t),
        Delta::Error { message, .. } => out.error = message,
        Delta::End => {}
    })?;
    Ok(out)
}

pub fn chat_once_account(
    account: &Account,
    model: &str,
    messages: &[Value],
) -> Result<ChatResult, String> {
    let mut out = ChatResult::default();
    chat_account(account, model, messages, &mut |d| match d {
        Delta::Text(t) => out.text.push_str(&t),
        Delta::Think(t) => out.think.push_str(&t),
        Delta::Error { message, .. } => out.error = message,
        Delta::End => {}
    })?;
    Ok(out)
}

/// 续签失败的两类：会话已被服务端判定过期，或网络/响应异常。
#[derive(Debug, PartialEq)]
pub enum BeatError {
    Expired(String),
    Failed(String),
}

#[derive(Debug, Default)]
pub struct BeatResult {
    /// 服务端轮换了 sessionid 时带回新值。
    pub session_id: Option<String>,
}

fn is_session_expired_code(code: i64, name: &str) -> bool {
    code == 401 || name == "session_expired"
}

fn parse_beat(v: &Value) -> Result<(), BeatError> {
    let code = v
        .pointer("/data/error_code")
        .and_then(|x| x.as_i64())
        .unwrap_or(0);
    let name = v
        .pointer("/data/error_name")
        .and_then(|x| x.as_str())
        .unwrap_or("");
    if code == 0 && !is_session_expired_code(code, name) {
        return Ok(());
    }
    let desc = v
        .pointer("/data/description")
        .and_then(|x| x.as_str())
        .unwrap_or("");
    let msg = if desc.is_empty() {
        format!("续签失败（{code}）")
    } else {
        format!("{desc}（{code}）")
    };
    if is_session_expired_code(code, name) {
        Err(BeatError::Expired(msg))
    } else {
        Err(BeatError::Failed(msg))
    }
}

fn cookie_from_set_cookie(lines: &[String], name: &str) -> Option<String> {
    for line in lines {
        let first = line.split(';').next().unwrap_or("");
        let Some((k, v)) = first.split_once('=') else {
            continue;
        };
        if k.trim() == name {
            let val = v.trim().trim_matches('"');
            if !val.is_empty() {
                return Some(val.to_string());
            }
        }
    }
    None
}

/// 会话心跳/自动续签：调 passport token beat，刷新 cookie 有效期；
/// 若服务端轮换了 sessionid 就返回新值。
pub fn token_beat(session_id: &str) -> Result<BeatResult, BeatError> {
    let ts = chrono::Utc::now().timestamp();
    let url = format!(
        "{TOKEN_BEAT_URL}?passport_jssdk_version=3.1.6&passport_jssdk_type=normal\
         &is_from_ttaccountsdk=1&aid=582478&language=zh&account_app_language=zh-CN\
         &ts={ts}&scene=boot&account_sdk_source=web"
    );
    let resp = client()
        .get(&url)
        .header("accept", "application/json, text/plain, */*")
        .header("origin", "https://www.doubao.com")
        .header("referer", "https://www.doubao.com/")
        .header("user-agent", UA)
        .header("cookie", format!("sessionid={session_id}"))
        .send()
        .map_err(|e| BeatError::Failed(format!("续签请求失败：{e}")))?;
    let status = resp.status();
    let cookies: Vec<String> = resp
        .headers()
        .get_all("set-cookie")
        .iter()
        .filter_map(|v| v.to_str().ok().map(String::from))
        .collect();
    let text = resp
        .text()
        .map_err(|e| BeatError::Failed(format!("读取续签响应失败：{e}")))?;
    if !status.is_success() {
        return Err(BeatError::Failed(format!("HTTP {}", status.as_u16())));
    }
    let v: Value =
        serde_json::from_str(&text).map_err(|e| BeatError::Failed(format!("续签响应不是 JSON：{e}")))?;
    parse_beat(&v)?;
    let rotated = cookie_from_set_cookie(&cookies, "sessionid").filter(|s| s != session_id);
    Ok(BeatResult { session_id: rotated })
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut h = 0xcbf29ce484222325u64;
    for b in bytes {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// 每个账号派生的稳定网页标识（纯数字，账号之间不同）。
fn device_ids_for(seed: &str) -> (String, String) {
    let a = fnv1a64(format!("doubao-dev:{seed}:a").as_bytes()).to_be_bytes();
    let b = fnv1a64(format!("doubao-dev:{seed}:b").as_bytes()).to_be_bytes();
    let mut bytes = [0u8; 16];
    bytes[..8].copy_from_slice(&a);
    bytes[8..].copy_from_slice(&b);
    let web_id = format!(
        "76{}",
        bytes[..8]
            .iter()
            .map(|b| (b % 10).to_string())
            .collect::<String>()
    );
    let digits: String = bytes[8..].iter().map(|b| (b % 10).to_string()).collect();
    let tea_uuid = format!("{digits:7<16}");
    (web_id, tea_uuid)
}

fn checkin_url(base: &str, account: &Account, device: &DeviceInfo) -> String {
    let seed = if account.user_id.trim().is_empty() {
        account.id.as_str()
    } else {
        account.user_id.as_str()
    };
    let (web_id, tea_uuid) = device_ids_for(seed);
    let mut params: Vec<(&str, String)> = Vec::new();
    if !device.device_id.is_empty() {
        let pc_version = if device.pc_version.is_empty() {
            local::DEFAULT_PC_VERSION
        } else {
            device.pc_version.as_str()
        };
        let fp = format!("verify_{}", device.device_id);
        let pairs = [
            ("version_code", "20800"),
            ("language", "zh"),
            ("device_platform", "web"),
            ("doubao_device_platform", "desktop"),
            ("aid", "582478"),
            ("os", "windows"),
            ("real_aid", "582478"),
            ("pkg_type", "release_version"),
            ("device_id", device.device_id.as_str()),
            ("pc_version", pc_version),
            ("doubao_pc_version", pc_version),
            ("web_id", web_id.as_str()),
            ("tea_uuid", device.device_id.as_str()),
            ("region", "CN"),
            ("sys_region", "CN"),
            ("samantha_web", "1"),
            ("web_platform", "desktop"),
            ("use-olympus-account", "1"),
            ("runtime", "web"),
            ("runtime_version", "3.47.0"),
            ("client_platform", "pc_client"),
            ("channel", "win"),
            ("fp", fp.as_str()),
        ];
        for (k, v) in pairs {
            params.push((k, v.to_string()));
        }
        if !device.install_id.is_empty() {
            params.push(("iid", device.install_id.clone()));
        }
    } else {
        let pairs = [
            ("version_code", "20800"),
            ("language", "zh"),
            ("device_platform", "web"),
            ("doubao_device_platform", "web"),
            ("aid", "497858"),
            ("real_aid", "497858"),
            ("pkg_type", "release_version"),
            ("pc_version", "2.32.6"),
            ("doubao_pc_version", "5.72.66"),
            ("samantha_web", "1"),
            ("web_platform", "desktop"),
            ("use-olympus-account", "1"),
            ("web_tab_id", "0"),
            ("web_id", web_id.as_str()),
            ("tea_uuid", tea_uuid.as_str()),
            ("device_id", ""),
            ("region", ""),
            ("sys_region", ""),
        ];
        for (k, v) in pairs {
            params.push((k, v.to_string()));
        }
    }
    let mut url = reqwest::Url::parse(base).expect("valid checkin url");
    {
        let mut q = url.query_pairs_mut();
        for (k, v) in params {
            q.append_pair(k, &v);
        }
    }
    url.to_string()
}

fn post_checkin_json(
    base: &str,
    session_id: &str,
    account: &Account,
    body: Value,
) -> Result<Value, String> {
    let device = local::device_info();
    let url = checkin_url(base, account, &device);
    let ua = if device.device_id.is_empty() {
        CHECKIN_WEB_UA.to_string()
    } else {
        let pc_version = if device.pc_version.is_empty() {
            local::DEFAULT_PC_VERSION
        } else {
            device.pc_version.as_str()
        };
        format!("{CHECKIN_DESKTOP_UA_PREFIX}{pc_version}")
    };
    let resp = client()
        .post(&url)
        .header("content-type", "application/json")
        .header("accept", "application/json, text/plain, */*")
        .header("origin", "https://www.doubao.com")
        .header("referer", "https://www.doubao.com/pc/agent-explore")
        .header("user-agent", ua)
        .header("agw-js-conv", "str")
        .header("cookie", format!("sessionid={session_id}"))
        .json(&body)
        .send()
        .map_err(|e| format!("请求签到接口失败：{e}"))?;
    let status = resp.status();
    let text = resp.text().map_err(|e| format!("读取签到响应失败：{e}"))?;
    match serde_json::from_str::<Value>(&text) {
        Ok(v) => Ok(v),
        Err(e) => {
            if !status.is_success() {
                Err(format!("HTTP {}", status.as_u16()))
            } else {
                Err(format!("签到响应不是 JSON：{e}"))
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckinError {
    LoginInvalid(String),
    NoTask(String),
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckinStatus {
    pub checked_in_today: bool,
    pub continuous_days: i64,
    pub reward_amount: i64,
    pub total_amount: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClaimOutcome {
    Signed {
        reward_amount: Option<i64>,
        continuous_days: Option<i64>,
    },
    Already,
}

fn response_message(v: &Value, code: i64) -> String {
    let msg = v
        .get("msg")
        .or_else(|| v.get("message"))
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .trim();
    if msg.is_empty() {
        format!("code {code}")
    } else {
        format!("{msg}（{code}）")
    }
}

fn parse_checkin_detail(v: &Value) -> Result<CheckinStatus, CheckinError> {
    let code = v.get("code").and_then(as_i64).unwrap_or(0);
    if code == LOGIN_INVALID_CODE {
        return Err(CheckinError::LoginInvalid(response_message(v, code)));
    }
    if code == GENERIC_SYSTEM_ERROR_CODE {
        return Err(CheckinError::Failed(format!(
            "任务面板被拒绝：{}",
            response_message(v, code)
        )));
    }
    if code != 0 {
        return Err(CheckinError::Failed(format!(
            "任务面板返回异常：{}",
            response_message(v, code)
        )));
    }
    let tasks = v
        .pointer("/data/tasks")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let daily = |t: &Value| {
        t.get("task_kind").and_then(Value::as_str) == Some("daily_signin")
            || t.get("taskId").and_then(Value::as_str) == Some("daily_signin")
            || t.get("campaignCode").and_then(Value::as_str) == Some("daily_signin")
    };
    let Some(task) = tasks.iter().find(|t| daily(t)) else {
        let kinds: Vec<String> = tasks
            .iter()
            .filter_map(|t| {
                t.get("task_kind")
                    .or_else(|| t.get("taskId"))
                    .and_then(Value::as_str)
                    .map(String::from)
            })
            .collect();
        let extra = if kinds.is_empty() {
            String::new()
        } else {
            format!("（现有任务：{}）", kinds.join("/"))
        };
        return Err(CheckinError::NoTask(format!(
            "当前账号没有「每日签到」任务{extra}"
        )));
    };
    let c = task.get("daily_checkin").cloned().unwrap_or(Value::Null);
    Ok(CheckinStatus {
        checked_in_today: c
            .get("checked_in_today")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        continuous_days: c.get("continuous_days").and_then(as_i64).unwrap_or(0),
        reward_amount: c
            .pointer("/reward/reward_amount")
            .and_then(as_i64)
            .unwrap_or(0),
        total_amount: v
            .pointer("/data/progress/total_amount")
            .and_then(as_i64)
            .unwrap_or(0),
    })
}

fn parse_checkin_claim(v: &Value) -> Result<ClaimOutcome, CheckinError> {
    let code = v.get("code").and_then(as_i64).unwrap_or(0);
    if code == LOGIN_INVALID_CODE {
        return Err(CheckinError::LoginInvalid(response_message(v, code)));
    }
    if code == GENERIC_SYSTEM_ERROR_CODE {
        return Err(CheckinError::Failed(format!(
            "签到请求被豆包拒绝：{}",
            response_message(v, code)
        )));
    }
    if code != 0 {
        return Err(CheckinError::Failed(format!(
            "签到失败：{}",
            response_message(v, code)
        )));
    }
    let d = v.get("data").cloned().unwrap_or(Value::Null);
    let idempotent = d.get("idempotent").and_then(Value::as_bool) == Some(true);
    if let Some(biz) = d.get("biz_error").filter(|x| !x.is_null()) {
        let bcode = biz
            .get("code")
            .map(|c| match c {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            })
            .unwrap_or_default();
        if bcode == "4" || idempotent {
            return Ok(ClaimOutcome::Already);
        }
        if bcode != "0" && bcode != "6" {
            let msg = biz
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("领取未成功");
            return Err(CheckinError::Failed(format!("{msg}（code {bcode}）")));
        }
    }
    if idempotent {
        return Ok(ClaimOutcome::Already);
    }
    if d.get("checked_in").and_then(Value::as_bool) == Some(false) {
        return Err(CheckinError::Failed(
            "豆包未确认签到完成，请稍后重试".to_string(),
        ));
    }
    Ok(ClaimOutcome::Signed {
        reward_amount: d.get("reward_amount").and_then(as_i64),
        continuous_days: d.get("continuous_days").and_then(as_i64),
    })
}

/// 查询「每日签到」状态（含今天是否已签、连续天数、奖励额度）。
pub fn fetch_checkin_status(
    session_id: &str,
    account: &Account,
) -> Result<CheckinStatus, CheckinError> {
    let v = post_checkin_json(
        CHECKIN_DETAIL_URL,
        session_id,
        account,
        serde_json::json!({"campaign_group_code": CHECKIN_CAMPAIGN_GROUP}),
    )
    .map_err(CheckinError::Failed)?;
    parse_checkin_detail(&v)
}

/// 领取今日签到奖励（服务端幂等；已签过返回 `Already`）。
pub fn claim_checkin(session_id: &str, account: &Account) -> Result<ClaimOutcome, CheckinError> {
    let v = post_checkin_json(
        CHECKIN_CLAIM_URL,
        session_id,
        account,
        serde_json::json!({"scene": CHECKIN_CAMPAIGN_GROUP}),
    )
    .map_err(CheckinError::Failed)?;
    parse_checkin_claim(&v)
}

/// 查询账号积分余额（只带 sessionid）。
pub fn credits(session_id: &str) -> Result<i64, String> {
    let resp = client()
        .post(CREDIT_URL)
        .header("content-type", "application/json")
        .header("accept", "application/json, text/plain, */*")
        .header("origin", "https://www.doubao.com")
        .header("referer", "https://www.doubao.com/chat/")
        .header("user-agent", UA)
        .header("agw-js-conv", "str")
        .header("cookie", format!("sessionid={session_id}"))
        .json(&serde_json::json!({"need_tasks": false}))
        .send()
        .map_err(|e| format!("查询积分失败：{e}"))?;
    let status = resp.status();
    let text = resp.text().map_err(|e| format!("读取积分响应失败：{e}"))?;
    if !status.is_success() {
        return Err(format!("HTTP {}", status.as_u16()));
    }
    let v: Value = serde_json::from_str(&text).map_err(|e| format!("积分响应不是 JSON：{e}"))?;
    parse_credit(&v)
}

fn parse_credit(v: &Value) -> Result<i64, String> {
    let code = v.get("code").and_then(|x| x.as_i64()).unwrap_or(0);
    if code != 0 {
        let msg = v
            .get("msg")
            .or_else(|| v.get("message"))
            .and_then(|x| x.as_str())
            .unwrap_or("积分查询失败");
        return Err(format!("{msg}（{code}）"));
    }
    v.pointer("/data/credit_info/total_credit_num")
        .and_then(|x| {
            x.as_i64()
                .or_else(|| x.as_f64().map(|f| f as i64))
                .or_else(|| x.as_str().and_then(|s| s.parse().ok()))
        })
        .ok_or_else(|| "积分响应缺少 total_credit_num".to_string())
}

/// 订阅套餐账号没有积分余额，查一下当前生效的套餐名用于展示。
pub fn subscription_plan(session_id: &str) -> Result<Option<String>, String> {
    let resp = client()
        .post(SUBSCRIPTION_URL)
        .header("content-type", "application/json")
        .header("accept", "application/json, text/plain, */*")
        .header("origin", "https://www.doubao.com")
        .header("referer", "https://www.doubao.com/chat/")
        .header("user-agent", UA)
        .header("agw-js-conv", "str")
        .header("cookie", format!("sessionid={session_id}"))
        .json(&serde_json::json!({"product_lines": []}))
        .send()
        .map_err(|e| format!("查询订阅失败：{e}"))?;
    let status = resp.status();
    let text = resp.text().map_err(|e| format!("读取订阅响应失败：{e}"))?;
    if !status.is_success() {
        return Err(format!("HTTP {}", status.as_u16()));
    }
    let v: Value = serde_json::from_str(&text).map_err(|e| format!("订阅响应不是 JSON：{e}"))?;
    Ok(parse_plan(&v))
}

fn parse_plan(v: &Value) -> Option<String> {
    let now = chrono::Utc::now().timestamp_millis();
    let groups = v.pointer("/data/groups")?.as_array()?;
    for g in groups {
        let Some(records) = g.get("records").and_then(|x| x.as_array()) else {
            continue;
        };
        for r in records {
            let end = r.get("end_time").and_then(|x| x.as_i64()).unwrap_or(0);
            let status = r.get("status").and_then(|x| x.as_i64()).unwrap_or(0);
            if end <= now && !(end == 0 && status == 3) {
                continue;
            }
            let name = r
                .pointer("/display/product_name")
                .or_else(|| r.pointer("/display/short_name"))
                .and_then(|x| x.as_str())
                .unwrap_or("");
            if !name.is_empty() {
                return Some(name.to_string());
            }
        }
    }
    None
}

/// 读取订阅账号的剩余额度（会员页 overview，纯 HTTP 即可，不需要签名）。
pub fn read_subscription_quota(session_id: &str) -> Result<i64, String> {
    let resp = client()
        .post(protocol::overview_url())
        .header("content-type", "application/json")
        .header("accept", "application/json, text/plain, */*")
        .header("origin", "https://www.doubao.com")
        .header("referer", "https://www.doubao.com/member/quota-management")
        .header("user-agent", UA)
        .header("agw-js-conv", "str")
        .header("cookie", format!("sessionid={session_id}"))
        .json(&serde_json::json!({"product_line": "membership"}))
        .send()
        .map_err(|e| format!("查询订阅额度失败：{e}"))?;
    let status = resp.status();
    let text = resp.text().map_err(|e| format!("读取订阅额度失败：{e}"))?;
    if !status.is_success() {
        return Err(format!("HTTP {}", status.as_u16()));
    }
    let v: Value = serde_json::from_str(&text).map_err(|e| format!("订阅额度响应不是 JSON：{e}"))?;
    let code = v.get("code").and_then(|x| x.as_i64()).unwrap_or(0);
    if code != 0 {
        let msg = v
            .get("msg")
            .or_else(|| v.get("message"))
            .and_then(|x| x.as_str())
            .unwrap_or("订阅额度查询失败");
        return Err(format!("{msg}（{code}）"));
    }
    parse_quota_overview(&v).ok_or_else(|| "订阅额度响应缺少 quota_balance_overview".to_string())
}

fn parse_quota_overview(v: &Value) -> Option<i64> {
    let d = v.pointer("/data/quota_balance_overview")?;
    if let Some(n) = d.get("total_remaining_amount").and_then(as_i64) {
        return Some(n);
    }
    let arr = d.get("summaries").and_then(|x| x.as_array())?;
    let mut sum = 0i64;
    let mut any = false;
    for item in arr {
        if let Some(n) = item.get("remaining_amount").and_then(as_i64) {
            sum += n;
            any = true;
        }
    }
    any.then_some(sum)
}

fn as_i64(v: &Value) -> Option<i64> {
    v.as_i64()
        .or_else(|| v.as_f64().map(|f| f as i64))
        .or_else(|| v.as_str().and_then(|s| s.replace(',', "").parse().ok()))
}

fn find_blank_line(buf: &[u8]) -> Option<usize> {    buf.windows(2).position(|w| w == b"\n\n")
}

/// 解析 v2 SSE 帧（`event: STREAM_CHUNK` / `STREAM_MSG_NOTIFY` / `STREAM_ERROR`）。
/// 返回该帧是否结束流。
fn process_frame(frame: &[u8], on_delta: &mut dyn FnMut(Delta)) -> bool {
    let text = String::from_utf8_lossy(frame);
    let mut event = "";
    let mut data = Vec::new();
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("event:") {
            event = rest.trim();
        } else if let Some(rest) = line.strip_prefix("data:") {
            data.push(rest.trim_start());
        }
    }
    if data.is_empty() {
        return false;
    }
    let Ok(v) = serde_json::from_str::<Value>(&data.join("\n")) else {
        return false;
    };
    match event {
        "STREAM_ERROR" => {
            let code = v
                .get("error_code")
                .and_then(|x| x.as_i64())
                .unwrap_or_default();
            let msg = v
                .get("error_msg")
                .and_then(|x| x.as_str())
                .unwrap_or("上游返回错误");
            on_delta(Delta::Error {
                code,
                message: msg.to_string(),
            });
            true
        }
        "SSE_REPLY_END" => {
            on_delta(Delta::End);
            true
        }
        "STREAM_MSG_NOTIFY" => {
            if let Some(blocks) = v.pointer("/content/content_block").and_then(|x| x.as_array()) {
                emit_blocks(blocks, on_delta);
            }
            false
        }
        "STREAM_CHUNK" => {
            if let Some(ops) = v.get("patch_op").and_then(|x| x.as_array()) {
                for op in ops {
                    if op.get("patch_object").and_then(|x| x.as_i64()) != Some(1) {
                        continue;
                    }
                    if let Some(blocks) = op
                        .pointer("/patch_value/content_block")
                        .and_then(|x| x.as_array())
                    {
                        emit_blocks(blocks, on_delta);
                    }
                }
            }
            false
        }
        "CHUNK_DELTA" => {
            if let Some(t) = v.get("text").and_then(|x| x.as_str()) {
                if !t.is_empty() {
                    on_delta(Delta::Text(t.to_string()));
                }
            }
            false
        }
        _ => false,
    }
}

fn emit_blocks(blocks: &[Value], on_delta: &mut dyn FnMut(Delta)) {
    for b in blocks {
        // 带 parent_id 的块是思考过程（CoT）的子块，不混进正文。
        if b.get("parent_id").and_then(|x| x.as_str()).map(|s| !s.is_empty()).unwrap_or(false) {
            continue;
        }
        let Some(t) = b.pointer("/content/text_block/text").and_then(|x| x.as_str()) else {
            continue;
        };
        if t.is_empty() {
            continue;
        }
        on_delta(Delta::Text(t.to_string()));
    }
}

fn json_error_message(body: &str) -> Option<String> {
    let v: Value = serde_json::from_str(body).ok()?;
    let msg = v
        .get("error")
        .and_then(|x| x.get("message"))
        .or_else(|| v.get("msg"))
        .or_else(|| v.get("message"))
        .and_then(|x| x.as_str())?;
    let code = v
        .get("error")
        .and_then(|x| x.get("code"))
        .or_else(|| v.get("code"))
        .and_then(|x| x.as_i64())
        .unwrap_or_default();
    Some(if code == 0 {
        msg.to_string()
    } else {
        format!("{msg}（{code}）")
    })
}

fn http_error_code(status: u16, body: &str) -> i64 {
    if let Ok(v) = serde_json::from_str::<Value>(body) {
        if let Some(c) = v
            .get("error_code")
            .and_then(|x| x.as_i64().or_else(|| x.as_u64().map(|n| n as i64)))
        {
            return c;
        }
    }
    status as i64
}

fn brief(s: &str) -> String {
    let s = s.trim();
    if s.chars().count() <= 300 {
        return s.to_string();
    }
    s.chars().take(300).collect::<String>() + "…"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_frames() {
        assert_eq!(find_blank_line(b"data: x\n\n"), Some(7));
        assert_eq!(find_blank_line(b"data: x\n"), None);
        assert_eq!(find_blank_line(b"data: x\n\ndata: y\n\n"), Some(7));
    }

    #[test]
    fn frame_without_data_is_ignored() {
        let mut got = Vec::new();
        let ended = process_frame(b"event: ping", &mut |d| got.push(d));
        assert!(!ended);
        assert!(got.is_empty());
    }

    #[test]
    fn frame_with_data_parses() {
        let mut got = Vec::new();
        let frame = br#"event: SSE_REPLY_END
data: {}"#;
        let ended = process_frame(frame, &mut |d| got.push(d));
        assert!(ended);
        assert_eq!(got, vec![Delta::End]);
    }

    #[test]
    fn chunk_emits_text() {
        let mut got = Vec::new();
        let frame = r#"event: STREAM_CHUNK
data: {"patch_op":[{"patch_object":1,"patch_type":1,"patch_value":{"content_block":[{"block_type":10000,"content":{"text_block":{"text":"你好"}}}]}},{"patch_object":111,"patch_value":{"tts_content":"你好"}}]}"#
            .as_bytes();
        let ended = process_frame(frame, &mut |d| got.push(d));
        assert!(!ended);
        assert_eq!(got, vec![Delta::Text("你好".into())]);
    }

    #[test]
    fn stream_error_ends() {
        let mut got = Vec::new();
        let frame = br#"event: STREAM_ERROR
data: {"error_code":710012000,"error_msg":"user invalid"}"#;
        let ended = process_frame(frame, &mut |d| got.push(d));
        assert!(ended);
        assert!(matches!(got[0], Delta::Error { code: 710012000, .. }));
    }

    #[test]
    fn json_error_is_readable() {
        let msg = json_error_message(
            r#"{"code":710012001,"msg":"登录已过期，请重新登录","message":"login invalid"}"#,
        )
        .unwrap();
        assert!(msg.contains("登录已过期"));
        assert!(msg.contains("710012001"));
    }

    #[test]
    fn brief_truncates() {
        let s = "a".repeat(400);
        assert_eq!(brief(&s).chars().count(), 301);
    }

    #[test]
    fn parses_credit() {
        let ok = serde_json::json!({"code":0,"data":{"credit_info":{"total_credit_num":12}}});
        assert_eq!(parse_credit(&ok).unwrap(), 12);
        let zero = serde_json::json!({"code":0,"data":{"credit_info":{"total_credit_num":0}}});
        assert_eq!(parse_credit(&zero).unwrap(), 0);
        let err = serde_json::json!({"code":710010702,"msg":"系统错误","data":null});
        assert!(parse_credit(&err).unwrap_err().contains("710010702"));
    }

    #[test]
    fn parses_active_plan() {
        let now = chrono::Utc::now().timestamp_millis();
        let v = serde_json::json!({"code":0,"data":{"groups":[{"records":[
            {"status":0,"end_time":0,"display":{"product_name":"过期套餐"}},
            {"status":3,"end_time":now+86400000,"display":{"product_name":"豆包工作体验套餐"}}
        ]}]}});
        assert_eq!(parse_plan(&v).as_deref(), Some("豆包工作体验套餐"));
        let empty = serde_json::json!({"code":0,"data":{"groups":[]}});
        assert!(parse_plan(&empty).is_none());
    }

    #[test]
    fn parses_beat_success_and_expired() {
        let ok = serde_json::json!({"data":{"error_code":0,"error_name":"success","description":""},"message":"success"});
        assert_eq!(parse_beat(&ok), Ok(()));
        let expired = serde_json::json!({"data":{"error_code":401,"error_name":"session_expired","description":"会话过期，请重新登录"},"message":"error"});
        match parse_beat(&expired) {
            Err(BeatError::Expired(msg)) => assert!(msg.contains("会话过期")),
            other => panic!("unexpected {other:?}"),
        }
        let other = serde_json::json!({"data":{"error_code":500,"error_name":"internal","description":"异常"}});
        assert!(matches!(parse_beat(&other), Err(BeatError::Failed(_))));
    }

    #[test]
    fn reads_rotated_session_cookie() {
        let lines = vec![
            "uid_tt=abc; Path=/; Domain=doubao.com".to_string(),
            "sessionid=new-sid; Path=/; Domain=doubao.com; HttpOnly".to_string(),
            "sessionid_ss=other; Path=/; Secure".to_string(),
        ];
        assert_eq!(
            cookie_from_set_cookie(&lines, "sessionid").as_deref(),
            Some("new-sid")
        );
    }

    #[test]
    #[ignore = "真实调用豆包上游"]
    fn real_token_beat_roundtrip() {
        let dir = crate::doubao::local::user_data_dir().expect("豆包客户端目录");
        let accs = crate::doubao::local::scan_dir(&dir).expect("解析账号");
        let mut alive = 0;
        for a in &accs {
            match token_beat(&a.session_id) {
                Ok(_) => {
                    alive += 1;
                    eprintln!("uid={} beat=ok", a.user_id);
                }
                Err(BeatError::Expired(e)) => eprintln!("uid={} beat=expired {e}", a.user_id),
                Err(BeatError::Failed(e)) => eprintln!("uid={} beat=failed {e}", a.user_id),
            }
        }
        assert!(alive > 0, "至少一个账号应续签成功");
    }

    #[test]
    #[ignore = "真实调用豆包上游"]
    fn real_credit_roundtrip() {
        let dir = crate::doubao::local::user_data_dir().expect("豆包客户端目录");
        let accs = crate::doubao::local::scan_dir(&dir).expect("解析账号");
        let mut ok = 0;
        let mut plans = 0;
        for a in &accs {
            match credits(&a.session_id) {
                Ok(n) => {
                    ok += 1;
                    eprintln!("uid={} credits={n}", a.user_id);
                }
                Err(e) => {
                    let p = subscription_plan(&a.session_id).unwrap_or(None);
                    eprintln!("uid={} err={e} plan={p:?}", a.user_id);
                    if p.is_some() {
                        plans += 1;
                    }
                }
            }
        }
        assert!(ok > 0, "至少一个账号应查到积分");
        assert!(
            plans > 0 || ok == accs.len(),
            "积分查询失败的账号应能识别出订阅套餐"
        );
    }

    #[test]
    #[ignore = "真实调用豆包上游"]
    fn real_chat_roundtrip() {
        let dir = crate::doubao::local::user_data_dir().expect("豆包客户端目录");
        let accs = crate::doubao::local::scan_dir(&dir).expect("解析账号");
        let mut last_err = String::new();
        for a in &accs {
            let r = chat_once(
                &a.session_id,
                "doubao",
                &[serde_json::json!({"role":"user","content":"你好，只回复两个字：正常"})],
            )
            .expect("请求");
            eprintln!("uid={} err={} text={}", a.user_id, r.error, r.text);
            if r.error.is_empty() && !r.text.is_empty() {
                return;
            }
            last_err = r.error;
        }
        panic!("没有可用账号：{last_err}");
    }

    #[test]
    fn chunk_delta_emits_text() {
        let frame = br#"event: CHUNK_DELTA
data: {"text":"\u4f60\u597d"}"#;
        let mut out = Vec::new();
        process_frame(frame, &mut |d| out.push(match d {
            Delta::Text(t) => format!("T:{t}"),
            Delta::Think(t) => format!("K:{t}"),
            Delta::Error { message, .. } => format!("E:{message}"),
            Delta::End => "END".to_string(),
        }));
        assert_eq!(out, vec!["T:你好"]);
    }

    #[test]
    fn thinking_subblock_not_emitted_as_text() {
        let frame = br#"event: STREAM_CHUNK
data: {"patch_op":[{"patch_object":1,"patch_value":{"content_block":[{"block_type":10000,"parent_id":"p1","content":{"text_block":{"text":"cot"}}},{"block_type":10000,"content":{"text_block":{"text":"answer"}}}]}}]}"#;
        let mut out = Vec::new();
        process_frame(frame, &mut |d| {
            if let Delta::Text(t) = d {
                out.push(t);
            }
        });
        assert_eq!(out, vec!["answer"]);
    }

    #[test]
    fn parses_quota_overview() {
        let v: Value = serde_json::from_str(
            r#"{"code":0,"data":{"quota_balance_overview":{"total_remaining_amount":"2,542"}}}"#,
        )
        .unwrap();
        assert_eq!(parse_quota_overview(&v), Some(2542));
        let v: Value = serde_json::from_str(
            r#"{"data":{"quota_balance_overview":{"summaries":[{"remaining_amount":2000},{"remaining_amount":542}]}}}"#,
        )
        .unwrap();
        assert_eq!(parse_quota_overview(&v), Some(2542));
        let v: Value = serde_json::from_str(r#"{"data":{}}"#).unwrap();
        assert_eq!(parse_quota_overview(&v), None);
    }

    #[test]
    fn parses_checkin_detail_states() {
        let signed = serde_json::json!({
            "code": 0,
            "data": {
                "tasks": [
                    {"task_kind": "chat_activity"},
                    {"task_kind": "daily_signin", "daily_checkin": {
                        "checked_in_today": true,
                        "continuous_days": 3,
                        "reward": {"reward_amount": 200}
                    }}
                ],
                "progress": {"total_amount": 600}
            }
        });
        let st = parse_checkin_detail(&signed).unwrap();
        assert!(st.checked_in_today);
        assert_eq!(st.continuous_days, 3);
        assert_eq!(st.reward_amount, 200);
        assert_eq!(st.total_amount, 600);

        let pending = serde_json::json!({
            "code": 0,
            "data": {"tasks": [{"task_kind": "daily_signin", "daily_checkin": {}}]}
        });
        assert!(!parse_checkin_detail(&pending).unwrap().checked_in_today);

        let no_task = serde_json::json!({
            "code": 0,
            "data": {"tasks": [{"task_kind": "chat_activity"}]}
        });
        match parse_checkin_detail(&no_task) {
            Err(CheckinError::NoTask(msg)) => assert!(msg.contains("chat_activity")),
            other => panic!("unexpected {other:?}"),
        }
        let login = serde_json::json!({
            "code": 710012001,
            "msg": "登录已过期，请重新登录"
        });
        assert!(matches!(
            parse_checkin_detail(&login),
            Err(CheckinError::LoginInvalid(_))
        ));
        let system_error = serde_json::json!({"code": 710010702, "msg": "系统错误", "data": null});
        match parse_checkin_detail(&system_error) {
            Err(CheckinError::Failed(msg)) => assert!(msg.contains("710010702")),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn parses_checkin_claim_states() {
        let ok = serde_json::json!({
            "code": 0,
            "data": {"reward_amount": 200, "continuous_days": 4, "checked_in": true}
        });
        assert_eq!(
            parse_checkin_claim(&ok),
            Ok(ClaimOutcome::Signed {
                reward_amount: Some(200),
                continuous_days: Some(4)
            })
        );
        let idem = serde_json::json!({"code": 0, "data": {"idempotent": true}});
        assert_eq!(parse_checkin_claim(&idem), Ok(ClaimOutcome::Already));
        let biz_already = serde_json::json!({
            "code": 0,
            "data": {"biz_error": {"code": 4, "message": "已领取"}}
        });
        assert_eq!(parse_checkin_claim(&biz_already), Ok(ClaimOutcome::Already));
        let biz_fail = serde_json::json!({
            "code": 0,
            "data": {"biz_error": {"code": 3, "message": "领取结果确认中"}}
        });
        match parse_checkin_claim(&biz_fail) {
            Err(CheckinError::Failed(msg)) => assert!(msg.contains("领取结果确认中")),
            other => panic!("unexpected {other:?}"),
        }
        let unconfirmed = serde_json::json!({
            "code": 0,
            "data": {"checked_in": false}
        });
        assert!(matches!(
            parse_checkin_claim(&unconfirmed),
            Err(CheckinError::Failed(_))
        ));
        let login = serde_json::json!({"code": 710012001, "msg": "登录已过期"});
        assert!(matches!(
            parse_checkin_claim(&login),
            Err(CheckinError::LoginInvalid(_))
        ));
        let system_error = serde_json::json!({"code": 710010702, "msg": "系统错误", "data": null});
        match parse_checkin_claim(&system_error) {
            Err(CheckinError::Failed(msg)) => assert!(msg.contains("710010702")),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn checkin_url_uses_desktop_fingerprint_when_available() {
        let account = Account {
            id: "1001".into(),
            name: "甲".into(),
            user_id: "1001".into(),
            sec_id: String::new(),
            avatar: String::new(),
            profile: String::new(),
            membership: String::new(),
            session_id: "sid".into(),
            credits: None,
            credits_at: None,
            credits_error: String::new(),
            plan: String::new(),
            plan_active: false,
            quota: None,
            checkin: None,
            created_at: String::new(),
            last_ok_at: None,
            status: "ready".into(),
            cooldown_until: 0,
        };
        let (web_a, tea_a) = device_ids_for("1001");
        let (web_b, tea_b) = device_ids_for("1001");
        assert_eq!((web_a.as_str(), tea_a.as_str()), (web_b.as_str(), tea_b.as_str()));
        assert_eq!(web_a.len(), 10);
        assert_eq!(tea_a.len(), 16);
        assert!(web_a.chars().all(|c| c.is_ascii_digit()));
        assert!(tea_a.chars().all(|c| c.is_ascii_digit()));
        assert_ne!(web_a, device_ids_for("2002").0);

        let desktop = DeviceInfo {
            device_id: "did".into(),
            install_id: "iid".into(),
            pc_version: "2.40.1".into(),
        };
        let url = checkin_url("https://www.doubao.com/alice/ug/campaign/v3/detail/", &account, &desktop);
        assert!(url.contains("aid=582478"));
        assert!(url.contains("client_platform=pc_client"));
        assert!(url.contains("device_id=did"));
        assert!(url.contains("fp=verify_did"));
        assert!(url.contains("pc_version=2.40.1"));
        assert!(url.contains("iid=iid"));
        assert!(url.contains(&format!("web_id={web_a}")));

        let web = DeviceInfo::default();
        let web_url = checkin_url("https://www.doubao.com/alice/ug/campaign/v3/detail/", &account, &web);
        assert!(web_url.contains("aid=497858"));
        assert!(!web_url.contains("client_platform="));
    }

    #[test]
    #[ignore = "真实调用豆包上游（只读查询签到状态，不领取）"]
    fn real_checkin_detail_roundtrip() {
        let dir = local::user_data_dir().expect("豆包客户端目录");
        let accs = local::scan_dir(&dir).expect("解析账号");
        let device = local::device_info();
        eprintln!(
            "device_id={} install_id={} pc_version={}",
            !device.device_id.is_empty(),
            !device.install_id.is_empty(),
            device.pc_version
        );
        let mut classified = 0;
        for a in &accs {
            let account = Account {
                id: a.user_id.clone(),
                name: a.nickname.clone(),
                user_id: a.user_id.clone(),
                sec_id: a.sec_id.clone(),
                avatar: a.avatar.clone(),
                profile: a.profile.clone(),
                membership: a.membership.clone(),
                session_id: a.session_id.clone(),
                credits: None,
                credits_at: None,
                credits_error: String::new(),
                plan: String::new(),
                plan_active: false,
                quota: None,
                checkin: None,
                created_at: String::new(),
                last_ok_at: None,
                status: "ready".into(),
                cooldown_until: 0,
            };
            match fetch_checkin_status(&a.session_id, &account) {
                Ok(st) => {
                    classified += 1;
                    eprintln!(
                        "uid={} checked_in_today={} days={} reward={} total={}",
                        a.user_id, st.checked_in_today, st.continuous_days, st.reward_amount, st.total_amount
                    );
                }
                Err(CheckinError::LoginInvalid(e)) => {
                    classified += 1;
                    eprintln!("uid={} login_invalid={e}", a.user_id);
                }
                Err(CheckinError::NoTask(e)) => {
                    classified += 1;
                    eprintln!("uid={} no_task={e}", a.user_id);
                }
                Err(CheckinError::Failed(e)) => {
                    eprintln!("uid={} failed={e}", a.user_id);
                }
            }
        }
        assert!(classified >= 1, "至少一个账号应能明确分类");
    }

    #[test]
    #[ignore = "真实调用豆包上游"]
    fn real_catalog_roundtrip() {
        let dir = crate::doubao::local::user_data_dir().expect("豆包客户端目录");
        let accs = crate::doubao::local::scan_dir(&dir).expect("解析账号");
        let a = accs.first().expect("至少一个账号");
        let menu = fetch_catalog(&a.session_id).expect("拉取目录");
        let list = protocol::parse_catalog(&menu);
        eprintln!("models={}", list.len());
        assert!(list.len() >= 10, "目录条目过少：{}", list.len());
        assert!(list.iter().any(|m| m.id == "doubao"));
        assert!(list.iter().any(|m| m.mode_id == "3"));
    }
}
