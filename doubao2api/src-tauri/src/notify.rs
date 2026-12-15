//! 失败告警通知：只在有账号签到/续签失败时推送到用户自配的 webhook。
//!
//! 推送协议对齐同门助手：`GET {webhook}?message=<URL 编码正文>`，带普通浏览器 UA
//! （部分通知网关的 Cloudflare 会拦截脚本 UA），失败重试 3 次（1.5s / 3s 退避）。
//! 通知永远只是尽力而为：失败只写日志，不影响签到 / 续签主流程。

use crate::doubao::accounts::AccountView;
use std::path::Path;
use std::time::Duration;

/// 通知品牌前缀。三款助手可能共用一个 webhook，必须一眼看出是谁发的。
pub const BRAND: &str = "【豆包助手】";

const BROWSER_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) \
                          AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const MAX_ATTEMPTS: u32 = 3;

fn excerpt(s: &str) -> String {
    let t = s.trim();
    let cut: String = t.chars().take(200).collect();
    if t.chars().count() > 200 {
        format!("{cut}…")
    } else {
        cut
    }
}

/// 给通知正文盖上品牌前缀（幂等；空消息不加）。
pub fn branded(message: &str) -> String {
    let m = message.trim_start();
    if m.is_empty() || m.starts_with(BRAND) {
        m.to_string()
    } else {
        format!("{BRAND}{m}")
    }
}

/// 把消息拼进 webhook 的 query（`?message=…`），保留已有 query，仅支持 http(s)。
pub fn build_url(webhook: &str, message: &str) -> Result<String, String> {
    let raw = webhook.trim();
    if raw.is_empty() {
        return Err("未配置通知 webhook".to_string());
    }
    let mut url = reqwest::Url::parse(raw).map_err(|e| format!("webhook 地址无效：{e}"))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err("webhook 仅支持 http(s) 地址".to_string());
    }
    url.query_pairs_mut().append_pair("message", message);
    Ok(url.to_string())
}

/// 发送一条通知（自动带品牌前缀），返回可读的成功描述或最终失败原因。
pub async fn send(webhook: &str, message: &str) -> Result<String, String> {
    let url = build_url(webhook, &branded(message))?;
    let client = reqwest::Client::builder()
        .user_agent(BROWSER_UA)
        .timeout(Duration::from_secs(20))
        .build()
        .map_err(|e| format!("初始化 HTTP 客户端失败：{e}"))?;

    let mut last_err = String::new();
    for attempt in 1..=MAX_ATTEMPTS {
        match client.get(&url).send().await {
            Ok(resp) => {
                let status = resp.status();
                let body = resp.text().await.unwrap_or_default();
                if status.is_success() {
                    let b = excerpt(&body);
                    return Ok(if b.is_empty() {
                        format!("HTTP {}", status.as_u16())
                    } else {
                        format!("HTTP {} {}", status.as_u16(), b)
                    });
                }
                last_err = format!("HTTP {} {}", status.as_u16(), excerpt(&body));
            }
            Err(e) => last_err = e.to_string(),
        }
        if attempt < MAX_ATTEMPTS {
            tokio::time::sleep(Duration::from_millis(1500 * attempt as u64)).await;
        }
    }
    Err(format!("已重试 {MAX_ATTEMPTS} 次仍失败：{last_err}"))
}

/// 异步发送并记入日志（不阻塞调用方）。
pub fn fire(dir: &Path, webhook: &str, message: &str, channel: &str) {
    let webhook = webhook.trim().to_string();
    if webhook.is_empty() || message.trim().is_empty() {
        return;
    }
    let dir = dir.to_path_buf();
    let body = message.to_string();
    let channel = channel.to_string();
    tauri::async_runtime::spawn(async move {
        match send(&webhook, &body).await {
            Ok(resp) => crate::logs::push(
                &dir,
                crate::logs::CAT_NOTIFY,
                &channel,
                &format!("通知已发送：{resp}"),
                true,
            ),
            Err(e) => crate::logs::push(
                &dir,
                crate::logs::CAT_NOTIFY,
                &channel,
                &format!("通知发送失败（{e}）｜正文：{body}"),
                false,
            ),
        }
    });
}

/// 定时签到触发时刻说明：随机窗口 / 补签时把设定、随机与实际时刻都写出来。
pub fn trigger_line(actual: &str, plan: &str, base: &str) -> String {
    let (actual, plan, base) = (actual.trim(), plan.trim(), base.trim());
    if plan == base {
        return format!("触发时刻 {actual}");
    }
    if plan == actual {
        return format!("触发时刻 {actual}（设定 {base} 起随机挑定）");
    }
    format!("触发时刻 {actual}（今日随机 {plan}，设定 {base}）")
}

/// 视图里的签到记录是否算失败（没记录 / 失败且不是「无活动」）。
fn failed_account(a: &AccountView) -> bool {
    match &a.checkin {
        Some(r) => !r.success && !r.no_task,
        None => true,
    }
}

/// 一批账号的失败告警正文（品牌前缀由 [`send`] 施加）；没有失败返回 `None`。
///
/// 全部成功 / 已签 / 无签到活动都不发 —— 只有需要人处理的失败才值得推送。
pub fn alert_message(views: &[AccountView]) -> Option<String> {
    let failed: Vec<&AccountView> = views.iter().filter(|a| failed_account(a)).collect();
    if failed.is_empty() {
        return None;
    }
    let total = views.len();
    let already = views
        .iter()
        .filter(|a| matches!(&a.checkin, Some(r) if r.success && r.already))
        .count();
    let ok = views
        .iter()
        .filter(|a| matches!(&a.checkin, Some(r) if r.success && !r.already))
        .count();
    let no_task = views
        .iter()
        .filter(|a| matches!(&a.checkin, Some(r) if r.no_task))
        .count();

    let mut s = format!(
        "签到失败 {} 个：成功 {ok} / 已签 {already} / 无活动 {no_task}（共 {total} 个账号）",
        failed.len()
    );
    s.push_str("\n失败明细：");
    for a in failed.iter().take(5) {
        let why = a
            .checkin
            .as_ref()
            .map(|r| r.message.clone())
            .filter(|m| !m.trim().is_empty())
            .unwrap_or_else(|| "未执行".to_string());
        s.push_str(&format!("\n· {}：{why}", a.name));
    }
    if failed.len() > 5 {
        s.push_str(&format!("\n…另有 {} 个失败账号", failed.len() - 5));
    }
    Some(s)
}

/// 单个账号失败告警（手动单个签到时用）。
pub fn single_alert(view: &AccountView) -> Option<String> {
    if !failed_account(view) {
        return None;
    }
    let why = view
        .checkin
        .as_ref()
        .map(|r| r.message.clone())
        .filter(|m| !m.trim().is_empty())
        .unwrap_or_else(|| "未执行".to_string());
    Some(format!("签到失败：{}：{why}", view.name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::doubao::accounts::{Account, CheckinRecord};

    fn acct(name: &str, rec: Option<CheckinRecord>) -> AccountView {
        let a = Account {
            id: name.to_string(),
            name: name.to_string(),
            user_id: String::new(),
            sec_id: String::new(),
            avatar: String::new(),
            profile: String::new(),
            membership: String::new(),
            session_id: "s".into(),
            credits: None,
            credits_at: None,
            credits_error: String::new(),
            plan: String::new(),
            plan_active: false,
            quota: None,
            checkin: rec,
            created_at: String::new(),
            last_ok_at: None,
            status: "ready".into(),
            cooldown_until: 0,
        };
        AccountView::from(&a)
    }

    fn rec(success: bool, already: bool, no_task: bool, msg: &str) -> CheckinRecord {
        CheckinRecord {
            success,
            already,
            no_task,
            message: msg.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn builds_query_with_message_param_only() {
        let u = build_url("https://hub.example/hook/abc", "签到成功").unwrap();
        assert!(u.contains("message="), "{u}");
        assert!(!u.contains("title="), "{u}");
        assert!(!u.contains("body="), "{u}");
    }

    #[test]
    fn percent_encodes_and_keeps_existing_params() {
        let u = build_url("https://h/x?k=v", "失败 1&2 #tag").unwrap();
        let parsed = reqwest::Url::parse(&u).unwrap();
        let pairs: Vec<_> = parsed.query_pairs().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        assert_eq!(pairs[0], ("k".into(), "v".into()));
        assert_eq!(pairs[1], ("message".into(), "失败 1&2 #tag".into()));
    }

    #[test]
    fn rejects_empty_and_non_http() {
        assert!(build_url("", "m").unwrap_err().contains("未配置"));
        assert!(build_url("ftp://h/x", "m").unwrap_err().contains("http"));
        assert!(build_url("not a url", "m").unwrap_err().contains("无效"));
    }

    #[test]
    fn brands_exactly_once() {
        assert_eq!(branded("签到失败"), "【豆包助手】签到失败");
        assert_eq!(branded("【豆包助手】签到失败"), "【豆包助手】签到失败");
        assert_eq!(branded("   "), "");
    }

    #[test]
    fn no_failure_means_no_notification() {
        let views = vec![
            acct("a", Some(rec(true, false, false, "签到成功"))),
            acct("b", Some(rec(true, true, false, "今日已签"))),
            acct("c", Some(rec(false, false, true, "无签到活动"))),
        ];
        assert!(alert_message(&views).is_none());
        assert!(alert_message(&[]).is_none());
    }

    #[test]
    fn alert_lists_failures_and_counts_are_exclusive() {
        let views = vec![
            acct("主号", Some(rec(true, true, false, "今日已签"))),
            acct("小号", Some(rec(false, false, false, "登录已失效"))),
            acct("无记录", None),
        ];
        let m = alert_message(&views).unwrap();
        assert!(m.contains("签到失败 2 个：成功 0 / 已签 1 / 无活动 0（共 3 个账号）"), "{m}");
        assert!(m.contains("小号：登录已失效"), "{m}");
        assert!(m.contains("无记录：未执行"), "{m}");
    }

    #[test]
    fn no_task_is_context_not_failure_detail() {
        let views = vec![
            acct("主号", Some(rec(true, false, false, "已领取 100 额度"))),
            acct("工作号", Some(rec(false, false, true, "无签到活动"))),
            acct("三号", Some(rec(false, false, false, "HTTP 500"))),
        ];
        let m = alert_message(&views).unwrap();
        assert!(m.contains("签到失败 1 个：成功 1 / 已签 0 / 无活动 1（共 3 个账号）"), "{m}");
        assert!(!m.contains("工作号"), "无活动不该出现在失败明细：{m}");
        assert!(m.contains("三号：HTTP 500"), "{m}");
    }

    #[test]
    fn trigger_line_spells_out_random_time() {
        assert_eq!(trigger_line("09:42", "09:42", "08:00"), "触发时刻 09:42（设定 08:00 起随机挑定）");
        let line = trigger_line("10:05", "09:42", "08:00");
        assert!(line.contains("触发时刻 10:05"), "{line}");
        assert!(line.contains("今日随机 09:42"), "{line}");
        assert_eq!(trigger_line("08:00", "08:00", "08:00"), "触发时刻 08:00");
    }
}
