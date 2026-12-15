use serde_json::Value;
use std::path::{Path, PathBuf};

/// 从本机豆包客户端 Local State 里读到的账号。
#[derive(Debug, Clone)]
pub struct ImportedAccount {
    pub user_id: String,
    pub session_id: String,
    pub nickname: String,
    pub avatar: String,
    pub sec_id: String,
    pub profile: String,
    pub membership: String,
}

/// 豆包客户端的 User Data 目录。
pub fn user_data_dir() -> Result<PathBuf, String> {
    #[cfg(windows)]
    {
        let base = std::env::var("LOCALAPPDATA")
            .map_err(|_| "未找到 LOCALAPPDATA 环境变量".to_string())?;
        let dir = PathBuf::from(base).join("Doubao").join("User Data");
        if dir.is_dir() {
            return Ok(dir);
        }
        return Err(format!(
            "未找到豆包客户端数据目录：{}（请先安装并登录豆包客户端）",
            dir.display()
        ));
    }
    #[cfg(not(windows))]
    {
        Err("本机账号导入目前仅支持 Windows".to_string())
    }
}

/// 读取 Local State 并解析出全部已登录账号。
pub fn scan_dir(dir: &Path) -> Result<Vec<ImportedAccount>, String> {
    let path = dir.join("Local State");
    let raw = std::fs::read(&path)
        .map_err(|e| format!("读取 {} 失败：{e}", path.display()))?;
    let root: Value = serde_json::from_slice(&raw)
        .map_err(|e| format!("解析 Local State 失败：{e}"))?;
    parse_local_state(&root)
}

/// 从已解析的 Local State JSON 中提取账号。
pub fn parse_local_state(root: &Value) -> Result<Vec<ImportedAccount>, String> {
    let enterprise = root
        .get("saman")
        .and_then(|v| v.get("local_storage_app_for_web"))
        .and_then(|v| v.get("enterprise"))
        .and_then(|v| v.as_str())
        .ok_or_else(|| "Local State 里没有豆包本地存储（saman.local_storage_app_for_web.enterprise）".to_string())?;
    let store: Value = serde_json::from_str(enterprise)
        .map_err(|e| format!("解析豆包本地存储失败：{e}"))?;

    let sids = store
        .get("x-tt-multi-sids")
        .and_then(|v| v.as_str())
        .map(percent_decode)
        .unwrap_or_default();
    if sids.trim().is_empty() {
        return Err("豆包客户端里没有多账号会话（x-tt-multi-sids），请先在客户端登录".to_string());
    }

    let profiles = multi_user_profiles(&store);
    let profile_names = profile_names(root);

    let mut out: Vec<ImportedAccount> = Vec::new();
    for pair in sids.split('|') {
        let mut it = pair.splitn(2, ':');
        let uid = it.next().unwrap_or("").trim();
        let sid = it.next().unwrap_or("").trim();
        if uid.is_empty() || sid.is_empty() {
            continue;
        }
        if out.iter().any(|a| a.user_id == uid) {
            continue;
        }
        let meta = profiles.iter().find(|p| p.0 == uid);
        let profile = profile_names
            .iter()
            .find(|p| p.0 == uid)
            .map(|p| p.1.clone())
            .unwrap_or_default();
        let nickname = meta.map(|m| m.1.clone()).filter(|s| !s.is_empty());
        let avatar = meta.map(|m| m.2.clone()).unwrap_or_default();
        let sec_id = meta.map(|m| m.3.clone()).unwrap_or_default();
        let membership = meta.map(|m| m.4.clone()).unwrap_or_default();
        let name = nickname
            .filter(|s| !s.is_empty())
            .or_else(|| {
                if profile.is_empty() {
                    None
                } else {
                    Some(format!("豆包 · {profile}"))
                }
            })
            .unwrap_or_else(|| format!("豆包账号 {}", &uid[uid.len().saturating_sub(6)..]));
        out.push(ImportedAccount {
            user_id: uid.to_string(),
            session_id: sid.to_string(),
            nickname: name,
            avatar,
            sec_id,
            profile,
            membership,
        });
    }

    if out.is_empty() {
        return Err("豆包客户端里的会话为空，请先在客户端登录".to_string());
    }
    Ok(out)
}

/// (uid, nickname, avatar, sec_id, membership)
fn multi_user_profiles(store: &Value) -> Vec<(String, String, String, String, String)> {
    let mut out = Vec::new();
    let arr = store
        .get("samantha-web-multi-user-profile-store")
        .and_then(|v| v.get("multiUserProfiles"))
        .and_then(|v| v.as_array());
    let Some(arr) = arr else {
        return out;
    };
    for p in arr {
        let uid = p
            .get("entity_id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if uid.is_empty() {
            continue;
        }
        let nickname = p
            .get("nickname")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let avatar = p
            .get("image")
            .and_then(|v| v.get("origin_url"))
            .and_then(|v| v.as_str())
            .or_else(|| p.get("avatar_url").and_then(|v| v.as_str()))
            .unwrap_or("")
            .to_string();
        let sec_id = p
            .get("sec_id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let membership = p
            .get("membership_info")
            .and_then(|v| {
                v.get("membership_display_name")
                    .or_else(|| v.get("level_name"))
                    .or_else(|| v.get("membership_name"))
            })
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        out.push((uid, nickname, avatar, sec_id, membership));
    }
    out
}

/// Chromium 的 profile.info_cache：profile 目录名 -> 该 profile 登录的 uid。
fn profile_names(root: &Value) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let Some(cache) = root
        .get("profile")
        .and_then(|v| v.get("info_cache"))
        .and_then(|v| v.as_object())
    else {
        return out;
    };
    for (dir_name, info) in cache {
        let uid = info
            .get("saman")
            .and_then(|v| v.get("user_id"))
            .and_then(|v| v.as_str())
            .or_else(|| info.get("user_id").and_then(|v| v.as_str()))
            .unwrap_or("");
        if uid.is_empty() {
            continue;
        }
        let dir = info
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or(dir_name);
        out.push((uid.to_string(), dir.to_string()));
    }
    out
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push(h * 16 + l);
                i += 3;
                continue;
            }
        }
        if bytes[i] == b'+' {
            out.push(b' ');
        } else {
            out.push(bytes[i]);
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn state(enterprise: &str, profiles: Value) -> Value {
        json!({
            "saman": { "local_storage_app_for_web": { "enterprise": enterprise } },
            "profile": { "info_cache": profiles }
        })
    }

    #[test]
    fn parses_multi_sids_and_profiles() {
        let enterprise = json!({
            "x-tt-multi-sids": "1001%3Asid-one%7C2002%3Asid-two",
            "samantha-web-multi-user-profile-store": {
                "multiUserProfiles": [
                    { "entity_id": "1001", "nickname": "甲", "image": { "origin_url": "https://a/1.png" },
                      "sec_id": "s1", "membership_info": { "membership_display_name": "Pro" } },
                    { "entity_id": "2002", "nickname": "乙" }
                ]
            }
        })
        .to_string();
        let root = state(
            &enterprise,
            json!({
                "Default": { "name": "默认", "saman": { "user_id": "1001" } },
                "Profile 3": { "name": "工作", "saman": { "user_id": "2002" } }
            }),
        );
        let accs = parse_local_state(&root).unwrap();
        assert_eq!(accs.len(), 2);
        assert_eq!(accs[0].user_id, "1001");
        assert_eq!(accs[0].session_id, "sid-one");
        assert_eq!(accs[0].nickname, "甲");
        assert_eq!(accs[0].avatar, "https://a/1.png");
        assert_eq!(accs[0].membership, "Pro");
        assert_eq!(accs[0].profile, "默认");
        assert_eq!(accs[1].nickname, "乙");
        assert_eq!(accs[1].profile, "工作");
    }

    #[test]
    fn missing_sids_is_error() {
        let root = state(&json!({}).to_string(), json!({}));
        assert!(parse_local_state(&root).is_err());
    }

    #[test]
    fn decodes_percent() {
        assert_eq!(percent_decode("a%3Ab%7Cc"), "a:b|c");
    }

    #[test]
    #[ignore = "读取真实豆包客户端 Local State"]
    fn real_local_state_has_accounts() {
        let dir = user_data_dir().expect("豆包客户端目录");
        let accs = scan_dir(&dir).expect("解析账号");
        eprintln!("accounts={}", accs.len());
        for a in &accs {
            eprintln!("uid={} name={} profile={}", a.user_id, a.nickname, a.profile);
            assert!(!a.session_id.is_empty());
        }
        assert!(!accs.is_empty());
    }
}
