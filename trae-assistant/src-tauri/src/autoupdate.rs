//! 静默自动更新：每天在设定时刻自动检查 → 加速下载 → 验签 → 安装。
//!
//! ## 为什么放在后端而不是复用设置页那条 JS 链路
//!
//! 本助手是**托盘常驻**形态，用户可能连着几天不打开窗口；而「凌晨 5 点」这个时刻
//! 本身就意味着没人看着。把更新挂在 webview 上，等于让它依赖「窗口恰好活着」。
//! 后端跑还顺带把结论写进日志页 —— 用户第二天能查到「昨晚有没有自动更新」。
//!
//! 两条路径共用同一套下载/校验/安装实现（[`crate::accel::accelerated_install`]），
//! 区别只在**谁触发**：手动那个由按钮触发并实时画进度条，这个由时钟触发、
//! 只发一条事件让侧边栏挂个「正在自动更新」。
//!
//! ## 触发语义：后台立即静默更新，前台等到设定时刻
//!
//! - **应用在后台**（主窗口隐藏到托盘或最小化）：运行满 `MIN_UPTIME` 后直接检查并静默更新，
//!   **不等 `auto_update_time`**。配合「完全静默安装（NSIS `/S`）+ 重启后保持后台标记」，
//!   用户全程看不到窗口弹出，安装完也收在后台。
//! - **窗口在前台开着**（可见且未最小化）：仍等到预设时刻 `HH:MM`（不早于该时刻即补做）
//!   再自动更新，避免用户正用着界面时被突然重启。
//! - **不按天封顶，统一 1 小时冷却**：任何一次尝试（装完新版 / 已是最新 / 失败）都在尝试前落盘
//!   `last_auto_update_attempt_ms`，之后 1 小时内不再触发。后台每小时自动巡检一次，
//!   发新版后最多 1 小时内被发现；也杜绝 30 秒一跳的请求或下载风暴。
//!
//! ## 两道保险
//!
//! - **应用运行满 [`MIN_UPTIME`] 才动**：否则「下午三点开机 → 发现今天还没更新 →
//!   开机 30 秒后应用自己重启」会把用户吓一跳。等 5 分钟，至少界面先站住。
//! - **尝试过就先记账**：先落盘再跑（Windows 安装器会 `exit(0)`），重启不会立刻重下一遍。

use crate::accel::{self, AccelEvent};
use crate::accounts::Settings;
use crate::logs;
use serde::Serialize;
use std::path::Path;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter};
use tauri_plugin_updater::UpdaterExt;

/// 前端据此在侧边栏挂「正在自动更新」。**不弹 toast、不弹确认框** —— 静默的字面意思。
pub const EVENT: &str = "auto-update";

/// 应用启动后多久之内不执行静默更新。
///
/// 5 分钟：既躲开「刚双击打开就看到它自己重启」，又不至于把补做拖到用户已经忘了这回事。
/// 真正在凌晨 5 点窗口里跑时，应用早就运行了几小时，这个门槛不构成延迟。
const MIN_UPTIME: Duration = Duration::from_secs(300);

/// 进度事件的最小间隔。
///
/// accel 每收到一块数据就回调一次（10MB 包能到几百次），每次都过一趟 IPC 是没必要的开销；
/// 500ms 一跳在侧边栏那条细进度条上完全够顺。
const PROGRESS_THROTTLE: Duration = Duration::from_millis(500);

/// 发给前端的阶段事件。字段名都用单词，`camelCase` 只影响 tag 值（`available` 等）。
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
    /// 已是最新，什么都没做（**不写日志**：每天一条「无更新」会把日志页刷成流水账）
    NoUpdate,
    /// 装上了新版本。
    ///
    /// Windows 上基本走不到这里 —— 插件 `install` 会 `ShellExecute` 拉起安装器后
    /// 直接 `exit(0)`，由安装器的 `/R` 负责重启。留着是为了 macOS / Linux 与非
    /// Windows 平台的日志。
    Installed { to: String },
    /// 失败（网络 / 验签 / 安装）。进入 1 小时冷却，不记当天完成。
    Failed(String),
}

/// 当前时刻是否已过设定时刻（纯时刻比较，是否允许重复由 [`should_attempt`] 的冷却判断决定）。
pub(crate) fn due(now: chrono::NaiveDateTime, time: &str) -> bool {
    let Some(t) = parse_clock(time) else {
        return false; // 时刻写坏了宁可不跑，也别猜一个点出来
    };
    now.time() >= t
}

/// 解析 `HH:MM`。宽容形态（`9:7` / 首尾空格）照收，非法返回 None。
///
/// traework 这边的 `accounts` 没有共用的 `normalize_time`（qoder / workbuddy 有），
/// 而「时刻写坏时宁可不跑」这条判定必须一模一样，所以解析放在本模块里，
/// 不跨模块借一个不存在的函数。
fn parse_clock(s: &str) -> Option<chrono::NaiveTime> {
    let t = s.trim();
    let (h, m) = t.split_once(':')?;
    // 只允许纯数字，排除 `9:7:0`、`09am` 之类
    if h.is_empty()
        || m.is_empty()
        || !h.chars().all(|c| c.is_ascii_digit())
        || !m.chars().all(|c| c.is_ascii_digit())
    {
        return None;
    }
    let (h, m) = (h.parse::<u32>().ok()?, m.parse::<u32>().ok()?);
    chrono::NaiveTime::from_hms_opt(h, m, 0)
}

/// 跑一次静默更新（阻塞直到有结论）。
///
/// 调用方（`scheduler`）负责「该不该跑」的判定与当天记账；这里只管跑和写日志。
/// **会阻塞几十秒**（下载 + 安装）—— 凌晨 5 点的调度线程上，这个代价可以接受。
pub fn run(app: &AppHandle, dir: &Path) -> Outcome {
    match tauri::async_runtime::block_on(install_if_available(app, dir)) {
        Ok(None) => Outcome::NoUpdate,
        Ok(Some(to)) => {
            logs::push(
                dir,
                logs::CAT_SYSTEM,
                "系统",
                true,
                format!("静默更新完成：已安装 v{to}"),
            );
            Outcome::Installed { to }
        }
        Err(e) => {
            // 失败必须留痕：静默更新最坏的形态是「一直没更新，而界面上没有任何痕迹」。
            emit(app, Evt::Failed { message: e.clone() });
            logs::push(
                dir,
                logs::CAT_SYSTEM,
                "系统",
                false,
                format!("静默更新失败（冷却 1 小时后或预设时刻再试）：{e}"),
            );
            Outcome::Failed(e)
        }
    }
}

/// 查 → 下 → 验 → 装。`Ok(None)` = 已是最新。
///
/// Windows 上装成功时进程会在这里退出，不会返回 —— 所以「装之前」该写的日志
/// 全部落在 `before_install` 里。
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

    // 先点亮前端的「有新版本」再动手：真到安装那一刻，用户可能正好在看屏幕，
    // 侧边栏那条进度至少能解释「它为什么自己重启了」。
    emit(
        app,
        Evt::Available {
            version: to.clone(),
        },
    );
    logs::push(
        dir,
        logs::CAT_SYSTEM,
        "系统",
        true,
        format!("静默更新：发现新版本 v{to}，开始下载"),
    );

    let mut downloaded: u64 = 0;
    let mut total: u64 = 0;
    let mut last_emit: Option<Instant> = None;
    let mut emit_progress = |e: AccelEvent| {
        match e {
            // 换源重下会再发一次 Started：累计量必须归零，否则侧边栏会显示
            // 「已下载 18 MB / 9.6 MB」。口径与前端 `updater.ts` 完全一致。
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
            // Finished 的语义是「这个源下完了」，后面还有验签与安装两步，
            // 进度阶段不在这里结束（安装阶段由 `before_install` 播报）。
            AccelEvent::Finished => {}
        }
    };

    let before_install = || {
        // ⚠️ 这是 Windows 上**最后一次**能写盘的机会（install → exit(0)）。
        // 记下更新前主窗口是否在后台：重启后若原在托盘后台则不再弹窗打扰。
        crate::tray::note_restart_window_state(app);
        logs::push(
            dir,
            logs::CAT_SYSTEM,
            "系统",
            true,
            format!("静默更新：v{to} 下载完成、签名校验通过，正在安装并重启"),
        );
        emit(
            app,
            Evt::Installing {
                version: to.clone(),
            },
        );
    };

    accel::accelerated_install(&update, &mut emit_progress, before_install).await?;

    // Windows 到不了这里（安装器已接管进程）。macOS / Linux 由这里重启到新版本。
    #[cfg(not(windows))]
    {
        app.restart();
    }
    #[cfg(windows)]
    {
        Ok(Some(to))
    }
}

/// 发事件给前端。失败**不算错误**：窗口可能根本没开（托盘常驻），
/// 这件事本身不影响更新，别让它把一条正常的更新路径判成失败。
fn emit(app: &AppHandle, e: Evt) {
    let _ = app.emit(EVENT, e);
}

/// 尝试冷却窗口：1 小时。无论上一次是装完、已是最新还是失败，统一间隔 1 小时再查，
/// 既杜绝 30 秒一跳的请求/下载风暴，也让后台能按小时巡检到新发布的版本。
pub(crate) const ATTEMPT_COOLDOWN_MS: i64 = 60 * 60 * 1000;

/// 本轮是否该执行静默更新（纯函数，覆盖后台/前台/冷却所有边界）。
///
/// - 距上次任意尝试不足 [`ATTEMPT_COOLDOWN_MS`] → 冷却中不跑；
/// - `in_background == true`（窗口隐藏或最小化）→ 冷却一过**直接跑，不等 `time`**；
/// - `in_background == false`（窗口在前台开着）→ 仍等 `due`（不早于 `time`）。
pub(crate) fn should_attempt(
    now: chrono::NaiveDateTime,
    now_ms: i64,
    time: &str,
    last_attempt_ms: Option<i64>,
    in_background: bool,
) -> bool {
    if let Some(last) = last_attempt_ms {
        let age = now_ms - last;
        if age >= -60_000 && age < ATTEMPT_COOLDOWN_MS {
            return false;
        }
    }
    if in_background {
        return true;
    }
    due(now, time)
}

/// 供调度线程每跳调用：判定该不该跑，尝试前先记下本次尝试时刻再执行。
///
/// traework 没有 `schedule_state.json` 这类落盘状态，`last_attempt_ms` 只在内存里：
/// 重启会清空冷却（重启后仍受 `MIN_UPTIME` 约束，不会一开机就更新）。
/// 记账在 `run` 之前完成 —— Windows 上安装器接管进程会 `exit(0)`，`run` 可能永不返回。
pub fn maybe_run(
    app: &AppHandle,
    dir: &Path,
    settings: &Settings,
    last_attempt_ms: &mut Option<i64>,
    started: Instant,
) {
    if !settings.auto_update_enabled || started.elapsed() < MIN_UPTIME {
        return;
    }
    let now_dt = chrono::Local::now().naive_local();
    let now_ms = chrono::Utc::now().timestamp_millis();
    let in_background = crate::tray::is_main_in_background(app);
    if !should_attempt(
        now_dt,
        now_ms,
        &settings.auto_update_time,
        *last_attempt_ms,
        in_background,
    ) {
        return;
    }

    *last_attempt_ms = Some(now_ms);
    let _ = run(app, dir);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &str) -> chrono::NaiveDateTime {
        chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M").unwrap()
    }

    #[test]
    fn fires_after_the_configured_time() {
        // 到点前后各一秒：判定是「不早于」，所以 04:59 不跑、05:00 跑
        assert!(!due(at("2026-10-24 04:59"), "05:00"));
        assert!(due(at("2026-10-24 05:00"), "05:00"));
        assert!(due(at("2026-10-24 23:59"), "05:00"));
    }

    #[test]
    fn night_off_scenarios_catch_up_the_same_day() {
        // 默认凌晨 5 点，而机器整夜关着 —— 09:30 开机、09:35 补跑；
        // 但「还没到点」的晚上不会提前跑
        assert!(due(at("2026-10-24 09:35"), "05:00"));
        assert!(due(at("2026-10-23 23:00"), "05:00"));
        assert!(!due(at("2026-10-24 04:59"), "05:00"));
    }

    #[test]
    fn bad_clock_setting_never_fires() {
        // 时刻写坏（空串 / 越界 / 非数字）时宁可不跑，也别猜一个点。
        for bad in ["", "  ", "25:00", "05:60", "abc", "5:0:0"] {
            assert!(!due(at("2026-10-24 12:00"), bad), "非法时刻 {bad:?} 不该触发");
        }
        // 宽容形态照常识别：`9:7` 与 `09:07` 等价（normalize_time 负责归一）
        assert!(due(at("2026-10-24 12:00"), "9:7"));
    }

    #[test]
    fn background_checks_every_hour_even_after_success_same_day() {
        let t0 = 1_800_000_000_000i64;
        let now = at("2026-10-24 10:15");
        // 后台：不预设时刻门槛，无历史尝试 → 直接跑
        assert!(should_attempt(now, t0, "22:00", None, true));
        // 当天已经查过一次（无更新或已安装）不再按天封顶：冷却满 1 小时后台再查
        let hour_ago = t0 - ATTEMPT_COOLDOWN_MS;
        assert!(should_attempt(now, t0, "22:00", Some(hour_ago), true));
        // 前台：22:00 还没到 → 不跑；过了 22:00 且冷却已满 → 跑
        assert!(!should_attempt(now, t0, "22:00", None, false));
        assert!(should_attempt(at("2026-10-24 22:00"), t0, "22:00", None, false));
        assert!(should_attempt(at("2026-10-24 22:00"), t0, "22:00", Some(hour_ago), false));
    }

    #[test]
    fn every_attempt_enters_one_hour_cooldown_regardless_of_outcome() {
        let t0 = 1_800_000_000_000i64;
        let now = at("2026-10-24 22:15"); // 已过前台预设时刻 05:00
        let in_cooldown = t0 - ATTEMPT_COOLDOWN_MS + 1; // 还差 1ms 满一小时
        assert!(!should_attempt(now, t0, "05:00", Some(in_cooldown), true), "冷却未满后台不跑");
        assert!(!should_attempt(now, t0, "05:00", Some(in_cooldown), false), "冷却未满前台到点也不跑");
        // 时钟大幅回拨（尝试时间在未来 >1 分钟）不锁死更新（防异常未来时间戳永久静默）；
        // 仅小幅偏差（未来 1 分钟内）按「刚尝试过」处理而拦截
        assert!(should_attempt(now, t0, "05:00", Some(t0 + 120_000), true));
        assert!(!should_attempt(now, t0, "05:00", Some(t0 + 30_000), true));
    }
}
