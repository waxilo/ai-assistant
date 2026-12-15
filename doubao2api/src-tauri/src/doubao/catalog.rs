//! 模型目录：网页可下发 21 个模型，启动时刷新，落盘缓存，失败用内置兜底。

use crate::doubao::protocol::{self, ModelInfo};
use crate::doubao::{client, pick_account, State};
use crate::logs;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};

const CACHE: &str = "models.json";

fn slot() -> &'static Mutex<Vec<ModelInfo>> {
    static LIST: OnceLock<Mutex<Vec<ModelInfo>>> = OnceLock::new();
    LIST.get_or_init(|| Mutex::new(Vec::new()))
}

/// 当前目录（动态优先，未刷新时用内置 21 个）。
pub fn models() -> Vec<ModelInfo> {
    let guard = slot().lock().unwrap();
    if guard.is_empty() {
        protocol::static_models()
    } else {
        guard.clone()
    }
}

pub fn find(id: &str) -> ModelInfo {
    let list = models();
    list.iter()
        .find(|m| m.id == id)
        .cloned()
        .unwrap_or_else(|| {
            list.into_iter()
                .next()
                .unwrap_or_else(|| protocol::static_models()[0].clone())
        })
}

fn set(list: Vec<ModelInfo>) {
    if list.is_empty() {
        return;
    }
    *slot().lock().unwrap() = list;
}

pub fn load(dir: &Path) {
    let path = dir.join(CACHE);
    let Ok(raw) = std::fs::read(&path) else {
        return;
    };
    if let Ok(list) = serde_json::from_slice::<Vec<ModelInfo>>(&raw) {
        set(list);
    }
}

fn save(dir: &Path, list: &[ModelInfo]) {
    if let Ok(raw) = serde_json::to_vec_pretty(list) {
        let _ = std::fs::write(dir.join(CACHE), raw);
    }
}

/// 用一个可用账号拉取网页目录；成功则替换内存与磁盘缓存。
pub fn refresh(state: &Arc<State>) -> Result<usize, String> {
    let account = pick_account(state).ok_or("没有可用账号")?;
    let menu = client::fetch_catalog(&account.session_id)?;
    let list = protocol::parse_catalog(&menu);
    if list.is_empty() {
        return Err("目录为空".into());
    }
    let n = list.len();
    save(&state.dir, &list);
    set(list);
    logs::push(
        &state.dir,
        logs::CAT_SYSTEM,
        &account.id,
        &format!("模型目录已更新：{n} 个模型"),
        true,
    );
    Ok(n)
}

/// 后台刷新：启动先读缓存，再尝试联网更新；之后每 6 小时一次。
pub fn spawn_refresh(state: Arc<State>) {
    std::thread::spawn(move || loop {
        if let Err(e) = refresh(&state) {
            logs::push(
                &state.dir,
                logs::CAT_SYSTEM,
                "",
                &format!("模型目录刷新失败：{e}"),
                false,
            );
        }
        std::thread::sleep(std::time::Duration::from_secs(6 * 3600));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_to_static() {
        assert_eq!(protocol::static_models().len(), 21);
        assert_eq!(find("kimi-k3-1-pro").label, "Kimi K3.1 Pro");
        assert_eq!(find("unknown-model").id, "doubao");
    }

    #[test]
    fn cache_roundtrip() {
        let dir = std::env::temp_dir().join(format!(
            "doubao2api-catalog-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let mut list = protocol::static_models();
        list.truncate(3);
        save(&dir, &list);
        set(Vec::new());
        load(&dir);
        assert_eq!(models().len(), 3);
        let _ = std::fs::remove_dir_all(&dir);
        set(protocol::static_models());
    }
}
