//! 豆包 provider：账号池、本机账号导入、网关状态。

pub mod accounts;
pub mod catalog;
pub mod checkin;
pub mod client;
pub mod local;
pub mod protocol;
pub mod qoder;
pub mod settings;
pub mod sse;

use serde::Serialize;
use std::path::PathBuf;
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex};

#[derive(Default, Debug, Clone, serde::Serialize)]
pub struct GatewayState {
    pub running: bool,
    pub port: u16,
    pub last_error: String,
}

#[derive(Serialize, Clone, Debug)]
pub struct ImportReport {
    pub added: usize,
    pub updated: usize,
    pub total: usize,
    pub source: String,
}

/// 进程内唯一状态。网关线程与命令共享同一份 `Arc<State>`。
pub struct State {
    pub dir: PathBuf,
    pub settings: Mutex<settings::Settings>,
    pub accounts: Mutex<Vec<accounts::Account>>,
    pub gateway: Mutex<GatewayState>,
    pub rr: AtomicUsize,
    /// 同一时刻只跑一轮签到（定时 / 启动 / 手动互斥）
    pub checkin_lock: Mutex<()>,
}

impl State {
    pub fn load(dir: PathBuf) -> Self {
        catalog::load(&dir);
        let mut settings = settings::load(&dir);
        if settings.gateway_api_key.is_empty() {
            settings.gateway_api_key = settings::new_key();
            let _ = settings::save(&dir, &settings);
        }
        let mut list = accounts::load(&dir);
        for a in &mut list {
            if a.user_id.is_empty() {
                a.user_id = a.id.clone();
            }
            if a.session_id.is_empty() && a.status != "needs_login" {
                a.status = "needs_login".into();
            }
        }
        Self {
            dir,
            settings: Mutex::new(settings),
            accounts: Mutex::new(list),
            gateway: Mutex::new(GatewayState::default()),
            rr: AtomicUsize::new(0),
            checkin_lock: Mutex::new(()),
        }
    }

    /// 从本机豆包客户端重新读取全部账号并合并。
    pub fn import_local(&self) -> Result<ImportReport, String> {
        let dir = local::user_data_dir()?;
        let imported = local::scan_dir(&dir)?;
        let report = self.merge(imported)?;
        Ok(ImportReport {
            source: dir.display().to_string(),
            ..report
        })
    }

    fn merge(&self, imported: Vec<local::ImportedAccount>) -> Result<ImportReport, String> {
        let mut added = 0usize;
        let mut updated = 0usize;
        let total;
        {
            let mut accs = self.accounts.lock().unwrap();
            for it in imported {
                if let Some(a) = accs.iter_mut().find(|a| a.id == it.user_id) {
                    let session_changed = a.session_id != it.session_id;
                    a.session_id = it.session_id;
                    a.user_id = it.user_id;
                    if !it.nickname.is_empty() {
                        a.name = it.nickname;
                    }
                    if !it.avatar.is_empty() {
                        a.avatar = it.avatar;
                    }
                    if !it.sec_id.is_empty() {
                        a.sec_id = it.sec_id;
                    }
                    if !it.profile.is_empty() {
                        a.profile = it.profile;
                    }
                    if !it.membership.is_empty() {
                        a.membership = it.membership;
                    }
                    if session_changed {
                        a.status = "ready".into();
                        a.cooldown_until = 0;
                        a.credits_error.clear();
                    }
                    updated += 1;
                } else {
                    accs.push(accounts::Account {
                        id: it.user_id.clone(),
                        name: it.nickname,
                        user_id: it.user_id,
                        sec_id: it.sec_id,
                        avatar: it.avatar,
                        profile: it.profile,
                        membership: it.membership,
                        session_id: it.session_id,
                        credits: None,
                        credits_at: None,
                        credits_error: String::new(),
                        plan: String::new(),
                        plan_active: false,
                        quota: None,
                        checkin: None,
                        created_at: chrono::Local::now().to_rfc3339(),
                        last_ok_at: None,
                        status: "ready".into(),
                        cooldown_until: 0,
                    });
                    added += 1;
                }
            }
            total = accs.len();
            accounts::save(&self.dir, &accs).map_err(|e| format!("保存账号失败：{e}"))?;
        }
        Ok(ImportReport { added, updated, total, source: String::new() })
    }
}

/// 从可用账号里轮询挑一个。返回 None 表示整池不可用。
pub fn pick_account(state: &Arc<State>) -> Option<accounts::Account> {
    pick_account_excluding(state, &[])
}

/// 同上，但跳过本次请求已经试过的账号（静默切号用）。
pub fn pick_account_excluding(state: &Arc<State>, exclude: &[String]) -> Option<accounts::Account> {
    let accounts = state.accounts.lock().unwrap();
    let now = chrono::Utc::now().timestamp();
    let ready: Vec<_> = accounts
        .iter()
        .filter(|a| {
            a.status == "ready"
                && a.cooldown_until <= now
                && !a.session_id.is_empty()
                && !exclude.iter().any(|id| id == &a.id)
        })
        .cloned()
        .collect();
    if ready.is_empty() {
        return None;
    }
    let i = state
        .rr
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        % ready.len();
    Some(ready[i].clone())
}

pub fn note_success(state: &Arc<State>, id: &str) {
    let snapshot = {
        let mut accs = state.accounts.lock().unwrap();
        let Some(a) = accs.iter_mut().find(|a| a.id == id) else {
            return;
        };
        a.status = "ready".into();
        a.last_ok_at = Some(chrono::Local::now().to_rfc3339());
        a.cooldown_until = 0;
        accs.clone()
    };
    let _ = accounts::save(&state.dir, &snapshot);
}

fn is_login_expired_error(msg: &str) -> bool {
    msg.contains("710012001")
        || msg.contains("登录已过期")
        || msg.contains("login invalid")
        || msg.contains("session_expired")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenewOutcome {
    Alive,
    Expired,
    Error,
}

/// 用当前 sessionid 调豆包 token heartbeat 自动续签；服务端轮换凭证时写回。
pub fn renew_account(state: &Arc<State>, id: &str) -> RenewOutcome {
    let account = {
        let accs = state.accounts.lock().unwrap();
        accs.iter().find(|a| a.id == id).cloned()
    };
    let Some(account) = account else {
        return RenewOutcome::Error;
    };
    if account.session_id.is_empty() {
        return RenewOutcome::Expired;
    }
    match client::token_beat(&account.session_id) {
        Ok(beat) => {
            let mut rotated = false;
            let snapshot = {
                let mut accs = state.accounts.lock().unwrap();
                let Some(a) = accs.iter_mut().find(|a| a.id == id) else {
                    return RenewOutcome::Error;
                };
                let mut changed = false;
                if let Some(sid) = beat.session_id {
                    if a.session_id != sid {
                        a.session_id = sid;
                        rotated = true;
                        changed = true;
                    }
                }
                if a.status == "needs_login" {
                    a.status = "ready".into();
                    a.cooldown_until = 0;
                    changed = true;
                }
                changed.then(|| accs.clone())
            };
            if let Some(snap) = snapshot {
                let _ = accounts::save(&state.dir, &snap);
            }
            if rotated {
                crate::logs::push(
                    &state.dir,
                    crate::logs::CAT_SYSTEM,
                    &account.id,
                    "自动续签：会话凭证已更新",
                    true,
                );
            }
            RenewOutcome::Alive
        }
        Err(client::BeatError::Expired(msg)) => {
            let snapshot = {
                let mut accs = state.accounts.lock().unwrap();
                let Some(a) = accs.iter_mut().find(|a| a.id == id) else {
                    return RenewOutcome::Expired;
                };
                let was = a.status.clone();
                a.status = "needs_login".into();
                (was != "needs_login").then(|| accs.clone())
            };
            if let Some(snap) = snapshot {
                let _ = accounts::save(&state.dir, &snap);
                crate::logs::push(
                    &state.dir,
                    crate::logs::CAT_SYSTEM,
                    &account.id,
                    &format!("自动续签失败：{msg}，请重新登录豆包客户端"),
                    false,
                );
            }
            RenewOutcome::Expired
        }
        Err(client::BeatError::Failed(_)) => RenewOutcome::Error,
    }
}

/// 续签全部账号，返回 (有效, 已失效, 网络异常)。
pub fn renew_all_sessions(state: &Arc<State>) -> (usize, usize, usize) {
    let items: Vec<(String, String)> = state
        .accounts
        .lock()
        .unwrap()
        .iter()
        .map(|a| (a.id.clone(), a.name.clone()))
        .collect();
    let (mut alive, mut expired_acc, mut error_acc) = (0, Vec::new(), Vec::new());
    for (id, name) in items {
        match renew_account(state, &id) {
            RenewOutcome::Alive => alive += 1,
            RenewOutcome::Expired => expired_acc.push((id, name)),
            RenewOutcome::Error => error_acc.push((id, name)),
        }
    }
    if !expired_acc.is_empty() || !error_acc.is_empty() {
        crate::alerts::notify_renew_failures(state, &expired_acc, &error_acc);
    }
    (alive, expired_acc.len(), error_acc.len())
}

/// 后台自动续签：每 30 分钟同步一次本机豆包登录态并给全部账号续期。
pub fn spawn_auto_renew(state: Arc<State>) {
    std::thread::spawn(move || loop {
        std::thread::sleep(std::time::Duration::from_secs(30 * 60));
        // 用户可能在豆包客户端里重新登录或刷新了登录态，先同步再续签。
        let _ = state.import_local();
        renew_all_sessions(&state);
    });
}

/// 刷新单个账号的积分。返回 Ok(true) 表示查到了积分或订阅套餐。
pub fn refresh_credit(state: &Arc<State>, id: &str) -> Result<bool, String> {
    let account = {
        let accs = state.accounts.lock().unwrap();
        accs.iter().find(|a| a.id == id).cloned()
    };
    let Some(account) = account else {
        return Err("账号不存在".into());
    };
    let result = client::credits(&account.session_id);
    let plan = if result.is_err() {
        client::subscription_plan(&account.session_id).unwrap_or(None)
    } else {
        None
    };
    let mut fetched = false;
    let snapshot = {
        let mut accs = state.accounts.lock().unwrap();
        let Some(a) = accs.iter_mut().find(|a| a.id == id) else {
            return Ok(false);
        };
        match result {
            Ok(n) => {
                a.credits = Some(n);
                a.credits_error.clear();
                a.plan.clear();
                a.plan_active = false;
                a.quota = None;
                if a.status == "needs_login" {
                    a.status = "ready".into();
                    a.cooldown_until = 0;
                }
                fetched = true;
            }
            Err(e) => {
                a.credits = None;
                if is_login_expired_error(&e) {
                    a.status = "needs_login".into();
                }
                a.credits_error = e;
                match plan {
                    Some(name) => {
                        a.plan = name;
                        a.plan_active = true;
                        fetched = true;
                    }
                    None => {
                        a.plan.clear();
                        a.plan_active = false;
                    }
                }
            }
        }
        a.credits_at = Some(chrono::Local::now().to_rfc3339());
        accs.clone()
    };
    let _ = accounts::save(&state.dir, &snapshot);
    Ok(fetched)
}

/// 刷新全部账号积分，返回 (查到积分/套餐的账号数, 总数)。
pub fn refresh_all_credits(state: &Arc<State>) -> (usize, usize) {
    let ids: Vec<String> = state
        .accounts
        .lock()
        .unwrap()
        .iter()
        .map(|a| a.id.clone())
        .collect();
    let total = ids.len();
    let mut ok = 0;
    for id in ids {
        if matches!(refresh_credit(state, &id), Ok(true)) {
            ok += 1;
        }
    }
    (ok, total)
}

/// 订阅套餐账号的剩余额度，逐号纯 HTTP 读取。
pub fn refresh_quota_pages(state: &Arc<State>) {
    let targets: Vec<accounts::Account> = state
        .accounts
        .lock()
        .unwrap()
        .iter()
        .filter(|a| a.plan_active && !a.session_id.is_empty())
        .cloned()
        .collect();
    for account in targets {
        match client::read_subscription_quota(&account.session_id) {
            Ok(n) => {
                {
                    let mut accs = state.accounts.lock().unwrap();
                    if let Some(a) = accs.iter_mut().find(|a| a.id == account.id) {
                        a.quota = Some(n);
                        a.credits_at = Some(chrono::Local::now().to_rfc3339());
                    }
                    let _ = accounts::save(&state.dir, &accs);
                }
                crate::logs::push(
                    &state.dir,
                    crate::logs::CAT_SYSTEM,
                    &account.id,
                    &format!("读取订阅额度：{n}"),
                    true,
                );
            }
            Err(e) => crate::logs::push(
                &state.dir,
                crate::logs::CAT_SYSTEM,
                &account.id,
                &format!("读取订阅额度失败：{e}"),
                false,
            ),
        }
    }
}

pub fn note_failure(state: &Arc<State>, id: &str, code: i64, message: &str) {
    // 请求本身的问题（参数/格式），不是账号的错，不冷却。
    if matches!(code, 400 | 413 | 422 | 710020202) {
        return;
    }
    let snapshot = {
        let mut accs = state.accounts.lock().unwrap();
        let Some(a) = accs.iter_mut().find(|a| a.id == id) else {
            return;
        };
        let now = chrono::Utc::now().timestamp();
        if code == 710022004 || message.contains("710022004") {
            a.status = "captcha".into();
            a.cooldown_until = now + 1800;
        } else if code == 401 || code == 403 || message.contains("登录") || message.contains("session") {
            a.status = "needs_login".into();
        } else if code == 710022002 || code == 429 {
            a.cooldown_until = now + 60;
        } else {
            a.cooldown_until = now + 10;
        }
        accs.clone()
    };
    let _ = accounts::save(&state.dir, &snapshot);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_state() -> Arc<State> {
        let dir = std::env::temp_dir().join(format!(
            "doubao2api-test-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        Arc::new(State::load(dir))
    }

    fn imported(uid: &str, sid: &str) -> local::ImportedAccount {
        local::ImportedAccount {
            user_id: uid.into(),
            session_id: sid.into(),
            nickname: format!("账号{uid}"),
            avatar: String::new(),
            sec_id: String::new(),
            profile: "Default".into(),
            membership: String::new(),
        }
    }

    #[test]
    fn merge_adds_then_updates() {
        let st = temp_state();
        let r1 = st.merge(vec![imported("1", "a"), imported("2", "b")]).unwrap();
        assert_eq!((r1.added, r1.updated, r1.total), (2, 0, 2));
        let r2 = st.merge(vec![imported("1", "a2")]).unwrap();
        assert_eq!((r2.added, r2.updated, r2.total), (0, 1, 2));
        let accs = st.accounts.lock().unwrap();
        assert_eq!(accs[0].session_id, "a2");
        let _ = std::fs::remove_dir_all(&st.dir);
    }

    #[test]
    fn pick_skips_empty_session_and_cooldown() {
        let st = temp_state();
        st.merge(vec![imported("1", "a")]).unwrap();
        assert!(pick_account(&st).is_some());
        {
            let mut accs = st.accounts.lock().unwrap();
            accs[0].cooldown_until = chrono::Utc::now().timestamp() + 60;
        }
        assert!(pick_account(&st).is_none());
        let _ = std::fs::remove_dir_all(&st.dir);
    }

    #[test]
    fn merge_keeps_needs_login_when_session_is_unchanged() {
        let st = temp_state();
        st.merge(vec![imported("1", "a")]).unwrap();
        {
            let mut accs = st.accounts.lock().unwrap();
            accs[0].status = "needs_login".into();
        }
        st.merge(vec![imported("1", "a")]).unwrap();
        assert_eq!(st.accounts.lock().unwrap()[0].status, "needs_login");
        st.merge(vec![imported("1", "a2")]).unwrap();
        assert_eq!(st.accounts.lock().unwrap()[0].status, "ready");
        let _ = std::fs::remove_dir_all(&st.dir);
    }
}
