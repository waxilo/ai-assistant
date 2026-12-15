//! 全局设置。

use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

const SETTINGS_FILE: &str = "settings.json";

fn default_port() -> u16 {
    8791
}

fn default_model() -> String {
    "doubao".into()
}

fn default_true() -> bool {
    true
}

fn default_auto_update_time() -> String {
    "05:00".into()
}

fn default_checkin_time() -> String {
    "09:07".into()
}

fn default_schedule_window() -> u32 {
    90
}

fn default_stagger_max() -> u32 {
    45
}

fn default_manual_stagger_max() -> u32 {
    8
}

/// 规范化时刻字符串：接受 `9:7` / `09:07` / 首尾空格，统一输出 `HH:MM`。
pub fn normalize_time(input: &str) -> Option<String> {
    let t = input.trim();
    let (h, m) = t.split_once(':')?;
    if h.is_empty()
        || m.is_empty()
        || !h.chars().all(|c| c.is_ascii_digit())
        || !m.chars().all(|c| c.is_ascii_digit())
    {
        return None;
    }
    let h: u32 = h.parse().ok()?;
    let m: u32 = m.parse().ok()?;
    if h > 23 || m > 59 {
        return None;
    }
    Some(format!("{h:02}:{m:02}"))
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Settings {
    #[serde(default)]
    pub gateway_enabled: bool,
    #[serde(default = "default_port")]
    pub gateway_port: u16,
    #[serde(default)]
    pub gateway_api_key: String,
    /// 是否监听 0.0.0.0（默认仅本机）
    #[serde(default)]
    pub bind_all: bool,
    #[serde(default = "default_model")]
    pub default_model: String,
    /// 静默自动更新：每天到设定时刻后自动检查、下载并安装，装完应用自行重启。
    #[serde(default = "default_true")]
    pub auto_update_enabled: bool,
    /// 静默更新的每日时刻，24 小时制 `HH:MM`，默认 05:00。
    #[serde(default = "default_auto_update_time")]
    pub auto_update_time: String,
    /// 启动应用时自动为全部账号签到一次
    #[serde(default)]
    pub auto_checkin_on_start: bool,
    /// 每天定时自动签到
    #[serde(default)]
    pub schedule_enabled: bool,
    /// 定时签到时刻，24 小时制 `HH:MM`（窗口起点）
    #[serde(default = "default_checkin_time")]
    pub schedule_time: String,
    /// 随机时间窗（分钟）：当天实际触发时刻 = `schedule_time` + `[0, 窗口]`；0 = 精确到分钟
    #[serde(default = "default_schedule_window")]
    pub schedule_window_minutes: u32,
    /// 批量签到：账号之间随机等待
    #[serde(default = "default_true")]
    pub stagger_checkin: bool,
    /// 自动签到随机间隔上限（秒，2..=600）
    #[serde(default = "default_stagger_max")]
    pub stagger_max_seconds: u32,
    /// 批量签到随机打乱账号顺序
    #[serde(default = "default_true")]
    pub shuffle_checkin_order: bool,
    /// 手动「全部签到」也加账号间隔
    #[serde(default = "default_true")]
    pub manual_stagger: bool,
    /// 手动「全部签到」随机间隔上限（秒，2..=600）
    #[serde(default = "default_manual_stagger_max")]
    pub manual_stagger_max_seconds: u32,
    /// 开启 webhook 通知（仅在签到/续签失败时推送）
    #[serde(default)]
    pub notify_enabled: bool,
    /// 通知 webhook 地址（GET ?message=…）
    #[serde(default)]
    pub notify_webhook: String,
    /// 定时（含启动自动）签到失败时推送
    #[serde(default = "default_true")]
    pub notify_on_schedule: bool,
    /// 手动签到失败时推送
    #[serde(default)]
    pub notify_on_manual: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            gateway_enabled: false,
            gateway_port: default_port(),
            gateway_api_key: String::new(),
            bind_all: false,
            default_model: default_model(),
            auto_update_enabled: true,
            auto_update_time: default_auto_update_time(),
            auto_checkin_on_start: false,
            schedule_enabled: false,
            schedule_time: default_checkin_time(),
            schedule_window_minutes: default_schedule_window(),
            stagger_checkin: true,
            stagger_max_seconds: default_stagger_max(),
            shuffle_checkin_order: true,
            manual_stagger: true,
            manual_stagger_max_seconds: default_manual_stagger_max(),
            notify_enabled: false,
            notify_webhook: String::new(),
            notify_on_schedule: true,
            notify_on_manual: false,
        }
    }
}

impl Settings {
    pub fn normalize(mut self) -> Self {
        if self.gateway_port == 0 {
            self.gateway_port = default_port();
        }
        if self.default_model.trim().is_empty() {
            self.default_model = default_model();
        }
        // 旧版本的两个兼容 id：文生图未实现，思考并入「专家」。
        if self.default_model == "doubao-image" {
            self.default_model = "doubao".into();
        }
        if self.default_model == "doubao-think" {
            self.default_model = "doubao-expert".into();
        }
        if self.auto_update_time.trim().is_empty() {
            self.auto_update_time = default_auto_update_time();
        }
        self.schedule_time = normalize_time(&self.schedule_time).unwrap_or_else(default_checkin_time);
        self.schedule_window_minutes = self.schedule_window_minutes.min(720);
        self.stagger_max_seconds = self.stagger_max_seconds.clamp(2, 600);
        self.manual_stagger_max_seconds = self.manual_stagger_max_seconds.clamp(2, 600);
        self.notify_webhook = self.notify_webhook.trim().to_string();
        self
    }
}

fn settings_file(dir: &Path) -> PathBuf {
    dir.join(SETTINGS_FILE)
}

pub fn load(dir: &Path) -> Settings {
    let Ok(text) = fs::read_to_string(settings_file(dir)) else {
        return Settings::default();
    };
    serde_json::from_str::<Settings>(&text)
        .unwrap_or_default()
        .normalize()
}

pub fn save(dir: &Path, settings: &Settings) -> std::io::Result<()> {
    fs::create_dir_all(dir)?;
    let path = settings_file(dir);
    let text = serde_json::to_string_pretty(settings).map_err(std::io::Error::other)?;
    super::accounts::write_atomic(&path, &text)?;
    super::accounts::set_private_permissions(&path);
    Ok(())
}

pub fn new_key() -> String {
    format!("sk-db-{}", uuid::Uuid::new_v4().simple())
}
