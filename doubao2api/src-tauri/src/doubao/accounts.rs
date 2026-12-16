//! 账号模型与持久化。
//!
//! 账号身份 = 豆包 `user_id`，凭据 = `session_id`（来自本机客户端 Local State）。
//! `session_id` 属于凭证，只在后端使用，不通过 `AccountView` 暴露给前端。

use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

const ACCOUNTS_FILE: &str = "accounts.json";

/// 最近一次签到结果（用于前端展示与落盘）。
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct CheckinRecord {
    #[serde(default)]
    pub success: bool,
    #[serde(default)]
    pub already: bool,
    /// 任务面板里没有「每日签到」任务（不是失败，也不冷却账号）
    #[serde(default)]
    pub no_task: bool,
    #[serde(default)]
    pub message: String,
    /// 本次签到获得的额度
    #[serde(default)]
    pub credit: Option<i64>,
    #[serde(default)]
    pub continuous_days: Option<i64>,
    /// 活动内累计获得额度
    #[serde(default)]
    pub total_amount: Option<i64>,
    /// 本机时间 `YYYY-MM-DD HH:MM:SS`
    #[serde(default)]
    pub at: String,
    /// 归属日期（本机 `YYYY-MM-DD`），用于判断「今天签没签」
    #[serde(default)]
    pub day: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Account {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub user_id: String,
    #[serde(default)]
    pub sec_id: String,
    #[serde(default)]
    pub avatar: String,
    #[serde(default)]
    pub profile: String,
    #[serde(default)]
    pub membership: String,
    #[serde(default)]
    pub session_id: String,
    /// 积分余额；None 表示未查询或查询失败
    #[serde(default)]
    pub credits: Option<i64>,
    #[serde(default)]
    pub credits_at: Option<String>,
    #[serde(default)]
    pub credits_error: String,
    /// 订阅套餐账号的套餐名（积分接口不适用）
    #[serde(default)]
    pub plan: String,
    #[serde(default)]
    pub plan_active: bool,
    /// 订阅额度总量（会员页「可用额度」，不按积分计费）
    #[serde(default)]
    pub quota: Option<i64>,
    #[serde(default)]
    pub checkin: Option<CheckinRecord>,
    pub created_at: String,
    pub last_ok_at: Option<String>,
    /// ready / needs_login / captcha
    pub status: String,
    /// unix 秒；早于当前时间才可用
    pub cooldown_until: i64,
}

/// 前端可见的账号信息（不含 session_id）。
#[derive(Serialize, Clone, Debug)]
pub struct AccountView {
    pub id: String,
    pub name: String,
    pub user_id: String,
    pub sec_id: String,
    pub avatar: String,
    pub profile: String,
    pub membership: String,
    pub credits: Option<i64>,
    pub credits_error: String,
    pub plan: String,
    pub plan_active: bool,
    pub quota: Option<i64>,
    pub checkin: Option<CheckinRecord>,
    /// 最近一次签到记录是否属于今天（本机时间）
    pub checkin_today: bool,
    pub created_at: String,
    pub last_ok_at: Option<String>,
    pub status: String,
    pub cooldown_until: i64,
}

impl From<&Account> for AccountView {
    fn from(a: &Account) -> Self {
        let today = chrono::Local::now().format("%Y-%m-%d").to_string();
        let checkin_today = a
            .checkin
            .as_ref()
            .map(|r| r.day == today)
            .unwrap_or(false);
        Self {
            id: a.id.clone(),
            name: a.name.clone(),
            user_id: a.user_id.clone(),
            sec_id: a.sec_id.clone(),
            avatar: a.avatar.clone(),
            profile: a.profile.clone(),
            membership: a.membership.clone(),
            credits: a.credits,
            credits_error: a.credits_error.clone(),
            plan: a.plan.clone(),
            plan_active: a.plan_active,
            quota: a.quota,
            checkin: a.checkin.clone(),
            checkin_today,
            created_at: a.created_at.clone(),
            last_ok_at: a.last_ok_at.clone(),
            status: a.status.clone(),
            cooldown_until: a.cooldown_until,
        }
    }
}

fn accounts_file(dir: &Path) -> PathBuf {
    dir.join(ACCOUNTS_FILE)
}

pub fn load(dir: &Path) -> Vec<Account> {
    let path = accounts_file(dir);
    let Ok(text) = fs::read_to_string(path) else {
        return Vec::new();
    };
    serde_json::from_str(&text).unwrap_or_default()
}

pub fn save(dir: &Path, accounts: &[Account]) -> std::io::Result<()> {
    fs::create_dir_all(dir)?;
    let path = accounts_file(dir);
    let text = serde_json::to_string_pretty(accounts).map_err(std::io::Error::other)?;
    write_atomic(&path, &text)?;
    set_private_permissions(&path);
    Ok(())
}

/// 写临时文件再 rename：进程中途被杀不会留下半个 JSON。
pub fn write_atomic(path: &Path, content: &str) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(content.as_bytes())?;
        f.sync_all()?;
    }
    fs::rename(tmp, path)
}

pub fn set_private_permissions(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = fs::metadata(path) {
            let mut perm = meta.permissions();
            perm.set_mode(0o600);
            let _ = fs::set_permissions(path, perm);
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}
