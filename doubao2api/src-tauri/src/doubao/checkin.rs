//! 每日签到（「天天领额度」）：单账号 / 批量 / 定时自动签到。
//!
//! 任务面板返回 `code 0` 但没有 `daily_signin` 任务才算「无签到活动」（`no_task`）。
//! 上游返回 `710010702 系统错误` 是通用拒绝（缺前端签名 / 风控 / 服务异常），
//! 记失败，不当成「无活动」。

use super::accounts::{self, Account, CheckinRecord};
use super::client;
use super::settings::Settings;
use super::State;
use crate::logs;
use chrono::{Local, NaiveDateTime, NaiveTime, Timelike};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

const TICK: Duration = Duration::from_secs(30);
const CATCH_UP_MINUTES: i64 = 30;
const SCHEDULE_FILE: &str = "checkin_state.json";

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct DayTarget {
    pub date: String,
    pub at: String,
}

#[derive(Serialize, Deserialize, Default)]
struct ScheduleState {
    #[serde(default)]
    last_run_date: Option<String>,
    #[serde(default)]
    today_target: Option<DayTarget>,
}

fn state_file(dir: &Path) -> PathBuf {
    dir.join(SCHEDULE_FILE)
}

fn load_state(dir: &Path) -> ScheduleState {
    fs::read_to_string(state_file(dir))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_state(dir: &Path, st: &ScheduleState) {
    if fs::create_dir_all(dir).is_err() {
        return;
    }
    let Ok(json) = serde_json::to_string_pretty(st) else {
        return;
    };
    if let Err(e) = accounts::write_atomic(&state_file(dir), &json) {
        logs::push(
            dir,
            logs::CAT_SYSTEM,
            "",
            &format!("签到调度状态保存失败：{e}"),
            false,
        );
    }
}

fn random_below(n: u64) -> u64 {
    if n == 0 {
        return 0;
    }
    let u = uuid::Uuid::new_v4();
    let v = u64::from_le_bytes(u.as_bytes()[..8].try_into().expect("uuid 16 bytes"));
    v % n
}

fn shuffle<T>(items: &mut [T]) {
    for i in (1..items.len()).rev() {
        let j = random_below((i + 1) as u64) as usize;
        items.swap(i, j);
    }
}

/// 今天该在几点几分触发（窗口截断在 23:59 内，不跨天）。
pub(crate) fn target_time(
    date: &str,
    base: &str,
    window_minutes: u32,
    existing: Option<&DayTarget>,
) -> DayTarget {
    if let Some(t) = existing.filter(|t| t.date == date && in_window(t, base, window_minutes)) {
        return t.clone();
    }
    let at = NaiveTime::parse_from_str(base.trim(), "%H:%M")
        .ok()
        .filter(|_| window_minutes > 0)
        .map(|t| {
            let base_min = t.hour() * 60 + t.minute();
            let span = window_minutes.min(24 * 60 - 1 - base_min);
            let total = base_min + random_below(span as u64 + 1) as u32;
            format!("{:02}:{:02}", total / 60, total % 60)
        })
        .unwrap_or_else(|| base.trim().to_string());
    DayTarget {
        date: date.to_string(),
        at,
    }
}

fn in_window(target: &DayTarget, base: &str, window_minutes: u32) -> bool {
    let (Ok(at), Ok(b)) = (
        NaiveTime::parse_from_str(target.at.trim(), "%H:%M"),
        NaiveTime::parse_from_str(base.trim(), "%H:%M"),
    ) else {
        return target.at.trim() == base.trim();
    };
    let mins = |t: NaiveTime| t.hour() as i64 * 60 + t.minute() as i64;
    let (at_m, base_m) = (mins(at), mins(b));
    at_m >= base_m && at_m <= base_m + window_minutes as i64
}

/// 设定时刻已过（但不超过补跑窗口），且今天还没跑过。
pub(crate) fn due_at(
    now: NaiveDateTime,
    time: &str,
    last_run_date: Option<&str>,
) -> bool {
    let Ok(t) = NaiveTime::parse_from_str(time.trim(), "%H:%M") else {
        return false;
    };
    let today = now.date();
    if let Some(d) = last_run_date {
        if d == today.format("%Y-%m-%d").to_string() {
            return false;
        }
    }
    let mins = (now - today.and_time(t)).num_minutes();
    (0..=CATCH_UP_MINUTES).contains(&mins)
}

#[allow(clippy::too_many_arguments)]
fn record(
    success: bool,
    already: bool,
    no_task: bool,
    message: String,
    credit: Option<i64>,
    continuous_days: Option<i64>,
    total_amount: Option<i64>,
    at: &str,
    day: &str,
) -> CheckinRecord {
    CheckinRecord {
        success,
        already,
        no_task,
        message,
        credit,
        continuous_days,
        total_amount,
        at: at.to_string(),
        day: day.to_string(),
    }
}

/// 返回 (签到记录, 是否登录失效)。
fn run_checkin_remote(account: &Account) -> (CheckinRecord, bool) {
    let now = Local::now();
    let at = now.format("%Y-%m-%d %H:%M:%S").to_string();
    let day = now.format("%Y-%m-%d").to_string();
    let st = match client::fetch_checkin_status(&account.session_id, account) {
        Ok(st) => st,
        Err(client::CheckinError::LoginInvalid(msg)) => {
            return (
                record(
                    false,
                    false,
                    false,
                    format!("登录已失效：{msg}"),
                    None,
                    None,
                    None,
                    &at,
                    &day,
                ),
                true,
            );
        }
        Err(client::CheckinError::NoTask(msg)) => {
            return (
                record(false, false, true, msg, None, None, None, &at, &day),
                false,
            );
        }
        Err(client::CheckinError::Failed(msg)) => {
            return (
                record(false, false, false, msg, None, None, None, &at, &day),
                false,
            );
        }
    };
    if st.checked_in_today {
        return (
            record(
                true,
                true,
                false,
                "今天已签到".into(),
                Some(st.reward_amount).filter(|n| *n > 0),
                Some(st.continuous_days).filter(|n| *n > 0),
                Some(st.total_amount),
                &at,
                &day,
            ),
            false,
        );
    }
    match client::claim_checkin(&account.session_id, account) {
        Ok(client::ClaimOutcome::Already) => (
            record(
                true,
                true,
                false,
                "今天已签到".into(),
                Some(st.reward_amount).filter(|n| *n > 0),
                Some(st.continuous_days).filter(|n| *n > 0),
                Some(st.total_amount),
                &at,
                &day,
            ),
            false,
        ),
        Ok(client::ClaimOutcome::Signed {
            reward_amount,
            continuous_days,
        }) => {
            let credit = reward_amount
                .filter(|n| *n > 0)
                .or_else(|| (st.reward_amount > 0).then_some(st.reward_amount))
                .unwrap_or(200);
            let days = continuous_days
                .filter(|n| *n > 0)
                .unwrap_or(st.continuous_days + 1);
            (
                record(
                    true,
                    false,
                    false,
                    format!("签到成功，+{credit} 额度（连续 {days} 天）"),
                    Some(credit),
                    Some(days),
                    Some(st.total_amount),
                    &at,
                    &day,
                ),
                false,
            )
        }
        Err(client::CheckinError::LoginInvalid(msg)) => (
            record(
                false,
                false,
                false,
                format!("登录已失效：{msg}"),
                None,
                None,
                None,
                &at,
                &day,
            ),
            true,
        ),
        Err(client::CheckinError::NoTask(msg)) => (
            record(false, false, true, msg, None, None, None, &at, &day),
            false,
        ),
        Err(client::CheckinError::Failed(msg)) => (
            record(false, false, false, msg, None, None, None, &at, &day),
            false,
        ),
    }
}

fn checkin_one_inner(state: &Arc<State>, id: &str, _trigger: &str) -> Result<Account, String> {
    let account = {
        let accs = state.accounts.lock().unwrap();
        accs.iter().find(|a| a.id == id).cloned()
    };
    let Some(account) = account else {
        return Err("账号不存在".into());
    };
    let (rec, needs_login) = if account.session_id.is_empty() {
        let now = Local::now();
        let at = now.format("%Y-%m-%d %H:%M:%S").to_string();
        let day = now.format("%Y-%m-%d").to_string();
        (
            record(
                false,
                false,
                false,
                "登录已失效：请重新登录豆包客户端".into(),
                None,
                None,
                None,
                &at,
                &day,
            ),
            true,
        )
    } else {
        run_checkin_remote(&account)
    };
    let snapshot = {
        let mut accs = state.accounts.lock().unwrap();
        let Some(a) = accs.iter_mut().find(|a| a.id == id) else {
            return Err("账号不存在".into());
        };
        if needs_login {
            a.status = "needs_login".into();
        }
        a.checkin = Some(rec.clone());
        accs.clone()
    };
    let _ = accounts::save(&state.dir, &snapshot);
    logs::push(
        &state.dir,
        logs::CAT_CHECKIN,
        &account.name,
        &format!("签到：{}", rec.message),
        rec.success || rec.no_task,
    );
    snapshot
        .into_iter()
        .find(|a| a.id == id)
        .ok_or_else(|| "账号不存在".into())
}

fn notify_single_failure(state: &Arc<State>, acc: &Account) {
    let settings = state.settings.lock().unwrap().clone();
    if !settings.notify_enabled
        || settings.notify_webhook.trim().is_empty()
        || !settings.notify_on_manual
    {
        return;
    }
    let view = accounts::AccountView::from(acc);
    if let Some(msg) = crate::notify::single_alert(&view) {
        crate::notify::fire(&state.dir, &settings.notify_webhook, &msg, "手动签到");
    }
}

/// 单个账号签到（手动）。
pub fn checkin_one(state: &Arc<State>, id: &str, trigger: &str) -> Result<Account, String> {
    let _guard = state.checkin_lock.lock().unwrap();
    let acc = checkin_one_inner(state, id, trigger)?;
    notify_single_failure(state, &acc);
    Ok(acc)
}

fn gap_seconds(settings: &Settings, scheduled: bool) -> Option<u64> {
    let (enabled, max) = if scheduled {
        (settings.stagger_checkin, settings.stagger_max_seconds)
    } else {
        (settings.manual_stagger, settings.manual_stagger_max_seconds)
    };
    if !enabled || max < 2 {
        return None;
    }
    Some(2 + random_below((max - 1) as u64))
}

fn checkin_all_inner(
    state: &Arc<State>,
    trigger: &str,
    scheduled: bool,
    note: Option<&str>,
) -> Result<Vec<Account>, String> {
    let ids: Vec<String> = {
        let accs = state.accounts.lock().unwrap();
        accs.iter().map(|a| a.id.clone()).collect()
    };
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let settings = state.settings.lock().unwrap().clone();
    let mut order: Vec<usize> = (0..ids.len()).collect();
    if settings.shuffle_checkin_order {
        shuffle(&mut order);
    }
    for (step, &i) in order.iter().enumerate() {
        if step > 0 {
            if let Some(secs) = gap_seconds(&settings, scheduled) {
                std::thread::sleep(Duration::from_secs(secs));
            }
        }
        let _ = checkin_one_inner(state, &ids[i], trigger);
    }
    let snapshot = state.accounts.lock().unwrap().clone();
    let today = Local::now().format("%Y-%m-%d").to_string();
    let recs: Vec<&CheckinRecord> = snapshot
        .iter()
        .filter_map(|a| a.checkin.as_ref().filter(|r| r.day == today))
        .collect();
    let signed = recs.iter().filter(|r| r.success && !r.already).count();
    let already = recs.iter().filter(|r| r.success && r.already).count();
    let no_task = recs.iter().filter(|r| r.no_task).count();
    let failed = recs.iter().filter(|r| !r.success && !r.no_task).count();
    logs::push(
        &state.dir,
        logs::CAT_CHECKIN,
        "",
        &format!(
            "{trigger}完成：成功 {signed} / 已签 {already} / 无活动 {no_task} / 失败 {failed}"
        ),
        failed == 0,
    );
    let allow_notify = if scheduled {
        settings.notify_on_schedule
    } else {
        settings.notify_on_manual
    };
    if failed > 0
        && allow_notify
        && settings.notify_enabled
        && !settings.notify_webhook.trim().is_empty()
    {
        let views: Vec<accounts::AccountView> =
            snapshot.iter().map(accounts::AccountView::from).collect();
        if let Some(mut msg) = crate::notify::alert_message(&views) {
            if let Some(n) = note {
                msg.push_str(&format!("
{n}"));
            }
            crate::notify::fire(&state.dir, &settings.notify_webhook, &msg, trigger);
        }
    }
    Ok(snapshot)
}

/// 全部账号签到。`scheduled = true` 走自动档随机间隔，否则走手动短间隔档。
pub fn checkin_all(
    state: &Arc<State>,
    trigger: &str,
    scheduled: bool,
) -> Result<Vec<Account>, String> {
    let _guard = state.checkin_lock.lock().unwrap();
    checkin_all_inner(state, trigger, scheduled, None)
}

/// 启动时自动签到（设置开启时）。
pub fn auto_checkin_on_start(state: &Arc<State>) {
    let enabled = state.settings.lock().unwrap().auto_checkin_on_start;
    if !enabled {
        return;
    }
    let _ = checkin_all(state, "启动自动签到", true);
}

fn tick(state: &Arc<State>) {
    let settings = state.settings.lock().unwrap().clone();
    if !settings.schedule_enabled {
        return;
    }
    if state.accounts.lock().unwrap().is_empty() {
        return;
    }
    let now = Local::now().naive_local();
    let today = now.date().format("%Y-%m-%d").to_string();
    let mut st = load_state(&state.dir);
    let target = target_time(
        &today,
        &settings.schedule_time,
        settings.schedule_window_minutes,
        st.today_target.as_ref(),
    );
    if st.today_target.as_ref() != Some(&target) {
        st.today_target = Some(target.clone());
        save_state(&state.dir, &st);
        logs::push(
            &state.dir,
            logs::CAT_CHECKIN,
            "",
            &format!(
                "今日签到目标已定：{}（设定 {}，随机时间窗 {} 分钟）",
                target.at, settings.schedule_time, settings.schedule_window_minutes
            ),
            true,
        );
    }
    if !due_at(now, &target.at, st.last_run_date.as_deref()) {
        return;
    }
    st.last_run_date = Some(today);
    save_state(&state.dir, &st);
    let actual = now.format("%H:%M").to_string();
    logs::push(
        &state.dir,
        logs::CAT_CHECKIN,
        "",
        &format!(
            "触发定时签到（设定 {}，今日随机目标 {}，实际 {}）",
            settings.schedule_time, target.at, actual
        ),
        true,
    );
    let note = crate::notify::trigger_line(&actual, &target.at, &settings.schedule_time);
    let _guard = state.checkin_lock.lock().unwrap();
    let _ = checkin_all_inner(state, "定时签到", true, Some(&note));
}

/// 后台定时签到线程：每 30s 一跳，每天到点执行一次，错过后 30 分钟内补签。
pub fn spawn_scheduler(state: Arc<State>) {
    std::thread::spawn(move || loop {
        std::thread::sleep(TICK);
        tick(&state);
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;

    fn at(h: u32, m: u32) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(2026, 12, 15)
            .unwrap()
            .and_hms_opt(h, m, 0)
            .unwrap()
    }

    #[test]
    fn fires_at_the_configured_minute() {
        assert!(due_at(at(9, 7), "09:07", None));
        assert!(due_at(
            NaiveDate::from_ymd_opt(2026, 12, 15)
                .unwrap()
                .and_hms_opt(9, 7, 45)
                .unwrap(),
            "09:07",
            None
        ));
    }

    #[test]
    fn catches_up_when_app_starts_late() {
        assert!(due_at(at(9, 30), "09:07", None));
        assert!(!due_at(at(9, 38), "09:07", None));
        assert!(!due_at(at(20, 0), "09:07", None));
    }

    #[test]
    fn does_not_fire_before_time_or_twice_a_day() {
        assert!(!due_at(at(9, 6), "09:07", None));
        assert!(!due_at(at(9, 20), "09:07", Some("2026-12-15")));
        assert!(due_at(at(9, 7), "09:07", Some("2026-12-14")));
    }

    #[test]
    fn tolerates_invalid_time() {
        for bad in ["", "9", "24:00", "aa:bb", "09:07:00"] {
            assert!(!due_at(at(9, 7), bad, None), "{bad:?}");
        }
    }

    #[test]
    fn target_time_lands_in_window_and_is_stable_for_the_day() {
        let first = target_time("2026-12-15", "08:00", 90, None);
        assert!(in_window(&first, "08:00", 90), "落在窗口外：{}", first.at);
        for _ in 0..50 {
            assert_eq!(
                target_time("2026-12-15", "08:00", 90, Some(&first)).at,
                first.at
            );
        }
        let next = target_time("2026-12-16", "08:00", 90, Some(&first));
        assert_eq!(next.date, "2026-12-16");
        assert!(in_window(&next, "08:00", 90));
    }

    #[test]
    fn target_time_without_window_stays_exact() {
        assert_eq!(target_time("2026-12-15", "09:07", 0, None).at, "09:07");
        assert_eq!(target_time("2026-12-15", "aa:bb", 90, None).at, "aa:bb");
    }

    #[test]
    fn target_time_never_crosses_midnight() {
        let hi = NaiveTime::from_hms_opt(23, 59, 0).unwrap();
        for _ in 0..100 {
            let t = target_time("2026-12-15", "23:30", 90, None);
            let parsed = NaiveTime::parse_from_str(&t.at, "%H:%M").unwrap();
            assert!(parsed <= hi, "{}", t.at);
        }
    }

    #[test]
    fn target_time_repicks_when_setting_moves_later() {
        let stale = DayTarget {
            date: "2026-12-15".into(),
            at: "09:40".into(),
        };
        let t = target_time("2026-12-15", "11:00", 90, Some(&stale));
        assert!(in_window(&t, "11:00", 90), "旧目标不该复用：{}", t.at);
    }

    #[test]
    fn state_round_trips_on_disk() {
        let dir = std::env::temp_dir().join(format!(
            "d2a-checkin-{}",
            uuid::Uuid::new_v4()
        ));
        save_state(
            &dir,
            &ScheduleState {
                last_run_date: Some("2026-12-15".into()),
                today_target: Some(DayTarget {
                    date: "2026-12-15".into(),
                    at: "10:12".into(),
                }),
            },
        );
        let loaded = load_state(&dir);
        assert_eq!(loaded.last_run_date.as_deref(), Some("2026-12-15"));
        assert_eq!(
            loaded.today_target.as_ref().map(|t| t.at.as_str()),
            Some("10:12")
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn gap_seconds_stays_in_range() {
        let mut s = Settings::default();
        s.stagger_checkin = true;
        s.stagger_max_seconds = 45;
        for _ in 0..30 {
            let v = gap_seconds(&s, true).unwrap();
            assert!((2..=45).contains(&v), "{v}");
        }
        s.stagger_checkin = false;
        assert!(gap_seconds(&s, true).is_none());
        let mut m = Settings::default();
        m.manual_stagger = true;
        m.manual_stagger_max_seconds = 8;
        for _ in 0..30 {
            let v = gap_seconds(&m, false).unwrap();
            assert!((2..=8).contains(&v), "{v}");
        }
    }

    #[test]
    fn empty_session_marks_needs_login_and_persists_record() {
        let dir = std::env::temp_dir().join(format!(
            "d2a-checkin-acc-{}",
            uuid::Uuid::new_v4()
        ));
        let st = Arc::new(State::load(dir.clone()));
        let acc = Account {
            id: "1".into(),
            name: "甲".into(),
            user_id: "1".into(),
            sec_id: String::new(),
            avatar: String::new(),
            profile: String::new(),
            membership: String::new(),
            session_id: String::new(),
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
        accounts::save(&dir, &[acc.clone()]).unwrap();
        *st.accounts.lock().unwrap() = vec![acc];

        let out = checkin_one(&st, "1", "test").unwrap();
        let rec = out.checkin.as_ref().unwrap();
        assert!(rec.message.contains("登录已失效"));
        assert!(!rec.success && !rec.no_task);
        assert_eq!(out.status, "needs_login");

        let reloaded = accounts::load(&dir);
        assert!(reloaded[0].checkin.is_some());
        let view = accounts::AccountView::from(&reloaded[0]);
        assert!(view.checkin_today);
        let _ = fs::remove_dir_all(&dir);
    }
}
