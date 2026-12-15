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
