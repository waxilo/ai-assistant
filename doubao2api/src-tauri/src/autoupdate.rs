//! 静默自动更新：每天在设定时刻自动检查 → 加速下载 → 验签 → 安装。
//!
//! 与 workbuddy2api 同一套策略：
//! - 后台线程跑，不依赖窗口存活（托盘常驻形态）；
//! - 「不早于设定时刻、每天最多一次」，夜里关机的机器当天首次轮询补做；
//! - 应用运行满 [`MIN_UPTIME`] 才动，避免刚启动就自己重启；
//! - 尝试过先记账（写盘）再执行，失败不当天重试；
//! - 手动「立即更新」与静默更新共用 [`crate::accel::accelerated_install`]。

use crate::accel::{self, AccelEvent};
use crate::doubao::settings::{self, Settings};
use crate::doubao::State;
use crate::logs;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_updater::UpdaterExt;

/// 前端据此在侧边栏挂「正在自动更新」。不弹 toast、不弹确认框。
pub const EVENT: &str = "auto-update";

/// 应用启动后多久之内不执行静默更新。
const MIN_UPTIME: Duration = Duration::from_secs(300);

/// 进度事件的最小间隔。
const PROGRESS_THROTTLE: Duration = Duration::from_millis(500);

/// 后台轮询间隔。
const TICK: Duration = Duration::from_secs(30);

const STATE_FILE: &str = "update-state.json";

#[derive(Serialize, Deserialize, Default)]
struct UpdateState {
    #[serde(default)]
    last_auto_update_date: Option<String>,
}

fn state_path(dir: &Path) -> PathBuf {
    dir.join(STATE_FILE)
}

fn load_state(dir: &Path) -> UpdateState {
    std::fs::read(state_path(dir))
        .ok()
        .and_then(|raw| serde_json::from_slice::<UpdateState>(&raw).ok())
        .unwrap_or_default()
}

fn save_state(dir: &Path, state: &UpdateState) {
    if let Ok(raw) = serde_json::to_vec_pretty(state) {
        let _ = std::fs::write(state_path(dir), raw);
    }
}

/// 发给前端的阶段事件。
#[derive(Clone, Serialize)]
#[serde(tag = "stage", rename_all = "camelCase")]
enum Evt {
    Available { version: String },
    Downloading { downloaded: u64, total: u64 },
    Installing { version: String },
    Failed { message: String },
}

/// 一次静默更新的结局。
pub enum Outcome {
    NoUpdate,
    Installed { to: String },
    Failed(String),
}

/// 今天是否该跑静默更新：时刻合法、今天还没跑过、已经过了设定时刻。
pub(crate) fn due(now: chrono::NaiveDateTime, time: &str, last_date: Option<&str>) -> bool {
    let Some(t) = settings::normalize_time(time) else {
        return false;
    };
    let Ok(t) = chrono::NaiveTime::parse_from_str(&t, "%H:%M") else {
        return false;
    };
    let today = now.date().format("%Y-%m-%d").to_string();
    if last_date == Some(today.as_str()) {
        return false;
    }
    now.time() >= t
}

/// 跑一次静默更新（阻塞直到有结论）。
pub fn run(app: &AppHandle, dir: &Path) -> Outcome {
    match tauri::async_runtime::block_on(install_if_available(app, dir)) {
        Ok(None) => Outcome::NoUpdate,
        Ok(Some(to)) => {
            logs::push(
                dir,
                logs::CAT_SYSTEM,
                "",
                &format!("静默更新完成：已安装 v{to}"),
                true,
            );
            Outcome::Installed { to }
        }
        Err(e) => {
            emit(app, Evt::Failed { message: e.clone() });
            logs::push(
                dir,
                logs::CAT_SYSTEM,
                "",
                &format!("静默更新失败（明天再试）：{e}"),
                false,
            );
            Outcome::Failed(e)
        }
    }
}

/// 查 → 下 → 验 → 装。`Ok(None)` = 已是最新。
async fn install_if_available(app: &AppHandle, dir: &Path) -> Result<Option<String>, String> {
    let updater = app.updater().map_err(|e| format!("更新器不可用：{e}"))?;
    let update = updater
        .check()
        .await
        .map_err(|e| format!("检查更新失败：{e}"))?;
    let Some(update) = update else {
        return Ok(None);
    };
    let to = update.version.clone();

    emit(
        app,
        Evt::Available {
            version: to.clone(),
        },
    );
    logs::push(
        dir,
        logs::CAT_SYSTEM,
        "",
        &format!("静默更新：发现新版本 v{to}，开始下载"),
        true,
    );

    let mut downloaded: u64 = 0;
    let mut total: u64 = 0;
    let mut last_emit: Option<Instant> = None;
    let mut emit_progress = |e: AccelEvent| {
        match e {
            AccelEvent::Started { content_length } => {
                downloaded = 0;
                total = content_length.unwrap_or(0);
                last_emit = Some(Instant::now());
                emit(app, Evt::Downloading { downloaded, total });
            }
            AccelEvent::Progress { chunk_length } => {
                downloaded += chunk_length as u64;
                let should = last_emit.map_or(true, |t| t.elapsed() >= PROGRESS_THROTTLE);
                if should {
                    last_emit = Some(Instant::now());
                    emit(app, Evt::Downloading { downloaded, total });
                }
            }
            AccelEvent::Finished => {}
        }
    };

    let before_install = || {
        logs::push(
            dir,
            logs::CAT_SYSTEM,
            "",
            &format!("静默更新：v{to} 下载完成、签名校验通过，正在安装并重启"),
            true,
        );
        emit(
            app,
            Evt::Installing {
                version: to.clone(),
            },
        );
    };

    accel::accelerated_install(&update, &mut emit_progress, before_install).await?;

    #[cfg(not(windows))]
    {
        app.restart();
    }
    #[cfg(windows)]
    {
        Ok(Some(to))
    }
}

fn emit(app: &AppHandle, e: Evt) {
    let _ = app.emit(EVENT, e);
}

/// 启动静默更新后台线程（与进程同生命周期）。
pub fn spawn(app: AppHandle) {
    std::thread::spawn(move || {
        let started = Instant::now();
        loop {
            std::thread::sleep(TICK);
            let Some(state) = app.try_state::<Arc<State>>() else {
                continue;
            };
            let dir = state.dir.clone();
            let settings: Settings = state.settings.lock().unwrap().clone();
            if !settings.auto_update_enabled || started.elapsed() < MIN_UPTIME {
                continue;
            }
            let mut st = load_state(&dir);
            let now = chrono::Local::now().naive_local();
            if !due(now, &settings.auto_update_time, st.last_auto_update_date.as_deref()) {
                continue;
            }
            // 先记账再执行：Windows 上安装会 exit(0)，回头再写就来不及了；失败也算跑过。
            st.last_auto_update_date = Some(now.date().format("%Y-%m-%d").to_string());
            save_state(&dir, &st);
            run(&app, &dir);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &str) -> chrono::NaiveDateTime {
        chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M").unwrap()
    }

    #[test]
    fn fires_after_the_configured_time_once_per_day() {
        assert!(!due(at("2026-10-24 04:59"), "05:00", None));
        assert!(due(at("2026-10-24 05:00"), "05:00", None));
        assert!(!due(at("2026-10-24 23:59"), "05:00", Some("2026-10-24")));
        assert!(due(at("2026-10-24 05:00"), "05:00", Some("2026-10-23")));
    }

    #[test]
    fn night_off_scenarios_catch_up_the_same_day() {
        assert!(due(at("2026-10-24 09:35"), "05:00", None));
        assert!(!due(at("2026-10-23 23:00"), "05:00", Some("2026-10-23")));
        assert!(!due(at("2026-10-24 04:59"), "05:00", Some("2026-10-23")));
    }

    #[test]
    fn bad_clock_setting_never_fires() {
        for bad in ["", "  ", "25:00", "05:60", "abc", "5:0:0"] {
            assert!(!due(at("2026-10-24 12:00"), bad, None), "非法时刻 {bad:?} 不该触发");
        }
        assert!(due(at("2026-10-24 12:00"), "9:7", None));
    }
}
