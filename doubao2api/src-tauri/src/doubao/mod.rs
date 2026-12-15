//! 豆包 provider：账号池、本机账号导入、网关状态。

pub mod accounts;
pub mod catalog;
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
                    if session_changed || a.status == "needs_login" {
                        a.status = "ready".into();
                        a.cooldown_until = 0;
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

/// 刷新单个账号的积分。返回 Ok 表示写入成功（积分可能仍为 None）。
pub fn refresh_credit(state: &Arc<State>, id: &str) -> Result<(), String> {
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
    let snapshot = {
        let mut accs = state.accounts.lock().unwrap();
        let Some(a) = accs.iter_mut().find(|a| a.id == id) else {
            return Ok(());
        };
        match result {
            Ok(n) => {
                a.credits = Some(n);
                a.credits_error.clear();
                a.plan.clear();
                a.plan_active = false;
                a.quota = None;
            }
            Err(e) => {
                a.credits = None;
                a.credits_error = e;
                match plan {
                    Some(name) => {
                        a.plan = name;
                        a.plan_active = true;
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
    Ok(())
}

/// 刷新全部账号积分，返回 (成功数, 总数)。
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
        if refresh_credit(state, &id).is_ok() {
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
}
