//! 客户端安装位置发现（通用版）：启动器 `WorkBuddy.exe` 与「含 `versions` 子目录的安装根」。
//!
//! 两个消费方：[`crate::commands`] 重启客户端、[`crate::client_patch`] 地址解析层。
//! 2026-12-08 起两层共用这里 —— 此前各自硬编码 `%LOCALAPPDATA%\Programs\WorkBuddy`，
//! 在客户端装到非常规位置的机器上各坏一处（启动器找不到 → 重启失败；
//! 安装根找不到 → 地址解析层**静默空转**，接管动态全绿但对话不走反代）。
//!
//! 发现优先级（两级一致）：
//! ① 运行中 `WorkBuddy-app.exe` 进程的真实 exe 路径（quit 前抓取，见 [`capture_running_exe`]）；
//! ② 注册表 Uninstall（HKCU / HKLM / WOW6432Node）DisplayName 含 WorkBuddy 的条目；
//! ③ 文件系统兜底（标准位置 + Program Files 下名字含 workbuddy 的一级子目录）。
//!
//! 安装根另有缓存与失败退避：监督线程心跳每 5s 调一次 [`install_root`]，
//! 注册表查询要拉起 PowerShell，不能每轮都跑 —— 成功永久缓存，失败 60s 内不再重试。
#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const LAUNCHER: &str = "WorkBuddy.exe";
const VERSIONS: &str = "versions";
/// 安装根解析失败后的重试间隔
const RETRY_AFTER_FAIL: Duration = Duration::from_secs(60);

/// 最后一次「进程还活着时」抓到的 WorkBuddy-app.exe 真实路径。
/// 抓取时机在 quit 之前 —— 进程死后 Get-Process 就查不到了。
static RUNNING_APP_EXE: Mutex<Option<PathBuf>> = Mutex::new(None);
/// 已解析出的安装根（永久缓存；客户端中途换安装位置的场景忽略不计）
static RESOLVED_ROOT: Mutex<Option<PathBuf>> = Mutex::new(None);
/// 上次解析失败的时刻（60s 退避）
static LAST_ROOT_FAIL: Mutex<Option<Instant>> = Mutex::new(None);

// ---------------------------------------------------------------------------
// 基础件
// ---------------------------------------------------------------------------

/// 多行输出里的第一条非空行（trim 过）。
pub fn first_nonempty_line(s: &str) -> Option<String> {
    s.lines().map(str::trim).find(|l| !l.is_empty()).map(str::to_string)
}

/// 祖先目录链：从 exe 所在目录起往上，最多 `depth` 级，去重。
pub fn ancestor_dirs(app_exe: &Path, depth: usize) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    let mut dir = app_exe.parent();
    for _ in 0..depth {
        let Some(d) = dir else { break };
        // 裸文件名（无目录）的 parent() 是 Some("")：空串目录没有意义，跳过并终止
        if d.as_os_str().is_empty() {
            break;
        }
        if !out.iter().any(|p| p.as_path() == d) {
            out.push(d.to_path_buf());
        }
        dir = d.parent();
    }
    out
}

/// 合法的安装根 = 目录存在且下面真有 `versions` 子目录。
pub fn valid_root(p: &Path) -> bool {
    p.join(VERSIONS).is_dir()
}

/// 从安装根下钻到版本目录的父目录：`...\WorkBuddy` → `...\WorkBuddy\versions`。
///
/// `install_root()` 返回的是「含 versions 子目录的那层」，而 `list_versions` 期望
/// 的是「直接装着各版本号子目录的那层」——差这一层时补丁永远找不到落点
/// （2026-12-14 dev 版接管 15s 超时实锤）。所有要列版本的调用方都走这里。
pub fn versions_root_of(root: &Path) -> PathBuf {
    root.join(VERSIONS)
}

/// 「找不到客户端」时的统一提示：列出搜过的层级，并给出可执行的出路。
pub const NOT_FOUND_HINT: &str =
    "已尝试：运行中进程的真实路径、注册表 Uninstall、\
     %LOCALAPPDATA%\\Programs 与 Program Files 下名字含 WorkBuddy 的目录（均要求含 versions 子目录）；\
     若客户端安装在非常规位置，请先启动一次 WorkBuddy 再重试。";

// ---------------------------------------------------------------------------
// 运行中进程抓取（Windows）
// ---------------------------------------------------------------------------

/// 最后一次「进程还活着时」抓到的真实 exe 路径（仅 Windows 有探测实现）。
pub fn running_app_exe() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        RUNNING_APP_EXE.lock().ok()?.clone()
    }
    #[cfg(not(target_os = "windows"))]
    {
        None
    }
}

/// 在 WorkBuddy-app.exe 还在跑时记录它的 exe 路径。失败静默（后面还有注册表 /
/// 文件系统两级兜底）；查不到时不清掉旧值 —— 旧值总比没有强。
/// 客户端只有 Windows 版，其余平台为空操作。
pub fn capture_running_exe() {
    #[cfg(target_os = "windows")]
    {
        // Get-Process 的 Path 属性就是主模块完整路径（Chromium 子进程与主进程同 exe）
        let script = "Get-Process -Name WorkBuddy-app -ErrorAction SilentlyContinue | Select-Object -First 1 -ExpandProperty Path";
        let Ok(out) = crate::commands::hidden("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", script])
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
        else {
            return;
        };
        if let Some(path) = first_nonempty_line(&String::from_utf8_lossy(&out.stdout)) {
            if let Ok(mut g) = RUNNING_APP_EXE.lock() {
                *g = Some(PathBuf::from(path));
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 纯函数：候选推导（单测覆盖）
// ---------------------------------------------------------------------------

/// 从「WorkBuddy-app.exe 的真实路径」推导启动器候选：沿祖先链往上最多 3 级
/// 逐个拼 `WorkBuddy.exe`（进程可能住在 `WorkBuddy\versions\<ver>\` 深处，
/// 启动器通常在它自己旁边、上一级或上两级）。
pub fn launcher_candidates_from_process(app_exe: &Path) -> Vec<PathBuf> {
    ancestor_dirs(app_exe, 3)
        .into_iter()
        .map(|d| d.join(LAUNCHER))
        .collect()
}

/// 注册表查询输出行（InstallLocation 目录、或已剥掉 `,N` 尾巴的 DisplayIcon）
/// → 启动器候选：exe 行**必须恰好叫 WorkBuddy.exe**（`*WorkBuddy*` 会把
/// WorkBuddyAssistant / WorkBuddy2Api 这些自家条目也捞进来，它们的 DisplayIcon
/// 指向助手自己，绝不能当成客户端拉起）；其余按目录拼 `WorkBuddy.exe`
/// （拼出来不存在的候选由 [`pick_first_existing`] 的存在性过滤兜住）。
pub fn launcher_candidates_from_registry_lines(lines: &[&str]) -> Vec<PathBuf> {
    lines
        .iter()
        .map(|l| l.trim().trim_matches('"'))
        .filter(|l| !l.is_empty())
        .filter_map(|l| {
            let p = Path::new(l);
            if p.extension().is_some_and(|e| e.eq_ignore_ascii_case("exe")) {
                (p.file_name().is_some_and(|n| n.eq_ignore_ascii_case(LAUNCHER)))
                    .then(|| p.to_path_buf())
            } else {
                Some(p.join(LAUNCHER))
            }
        })
        .collect()
}

/// 注册表行 → 安装根候选：目录行取自身，恰好叫 WorkBuddy.exe 的 exe 行取其父目录，
/// 其它 exe 行（自家产品条目的 DisplayIcon）整行拒绝 —— 它们的父目录是
/// WorkBuddyAssistant 之类，不是客户端安装根。
pub fn root_candidates_from_registry_lines(lines: &[&str]) -> Vec<PathBuf> {
    lines
        .iter()
        .map(|l| l.trim().trim_matches('"'))
        .filter(|l| !l.is_empty())
        .filter_map(|l| {
            let p = Path::new(l);
            if p.extension().is_some_and(|e| e.eq_ignore_ascii_case("exe")) {
                let parent_ok = p.file_name().is_some_and(|n| n.eq_ignore_ascii_case(LAUNCHER));
                parent_ok.then(|| p.parent().map(Path::to_path_buf)).flatten()
            } else {
                Some(p.to_path_buf())
            }
        })
        .collect()
}

/// 按给定顺序取第一个真实存在的候选（调用方负责优先级排序）。
pub fn pick_first_existing(candidates: Vec<PathBuf>) -> Option<PathBuf> {
    candidates.into_iter().find(|p| p.is_file())
}

// ---------------------------------------------------------------------------
// 注册表 / 文件系统（Windows）
// ---------------------------------------------------------------------------

/// 注册表 Uninstall 表里找 WorkBuddy：HKCU / HKLM / WOW6432Node 三处都翻。
/// 只输出文本行，解析交给 `*_from_registry_lines`。
#[cfg(target_os = "windows")]
fn registry_lines() -> Vec<String> {
    let script = "$roots = 'HKCU:\\Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall','HKLM:\\Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall','HKLM:\\Software\\WOW6432Node\\Microsoft\\Windows\\CurrentVersion\\Uninstall'; Get-ChildItem $roots -ErrorAction SilentlyContinue | ForEach-Object { $p = Get-ItemProperty $_.PSPath -ErrorAction SilentlyContinue; if ($p.DisplayName -like '*WorkBuddy*') { if ($p.InstallLocation) { $p.InstallLocation }; if ($p.DisplayIcon) { $p.DisplayIcon -replace ',\\d*$','' } } }";
    match crate::commands::hidden("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
    {
        Ok(out) => String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::to_string)
            .collect(),
        Err(_) => Vec::new(),
    }
}

/// 常见安装根的父目录集合：`%LOCALAPPDATA%\Programs` 与两个 Program Files。
fn search_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(d) = dirs::data_local_dir() {
        roots.push(d.join("Programs"));
    }
    for var in ["ProgramFiles", "ProgramFiles(x86)"] {
        if let Ok(v) = std::env::var(var) {
            roots.push(PathBuf::from(v));
        }
    }
    roots
}

/// 文件系统兜底（安装根候选，浅层、不递归）：标准位置 + 任意名字含
/// workbuddy 的一级子目录。是否真有 `versions` 由 [`valid_root`] 再验。
fn fs_root_candidates() -> Vec<PathBuf> {
    let mut out = Vec::new();
    for root in search_roots() {
        out.push(root.join("WorkBuddy"));
        if let Ok(rd) = std::fs::read_dir(&root) {
            for e in rd.flatten() {
                if e.file_name().to_string_lossy().to_lowercase().contains("workbuddy") {
                    out.push(e.path());
                }
            }
        }
    }
    out
}

/// 文件系统兜底（启动器候选）：安装根候选拼 `WorkBuddy.exe`。
fn fs_launcher_candidates() -> Vec<PathBuf> {
    let mut out = Vec::new();
    for root in search_roots() {
        out.push(root.join("WorkBuddy").join(LAUNCHER));
        if let Ok(rd) = std::fs::read_dir(&root) {
            for e in rd.flatten() {
                if e.file_name().to_string_lossy().to_lowercase().contains("workbuddy") {
                    out.push(e.path().join(LAUNCHER));
                }
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// 安装根（带缓存与退避）
// ---------------------------------------------------------------------------

/// 现场解析一轮安装根：运行进程路径 > 文件系统 > 注册表。
fn discover_root() -> Option<PathBuf> {
    if let Some(exe) = running_app_exe() {
        // 进程可能住在 `WorkBuddy\versions\<ver>\` 深处：沿祖先链找第一个
        // 真有 versions 子目录的目录，那就是安装根
        if let Some(root) = ancestor_dirs(&exe, 4).into_iter().find(|d| valid_root(d)) {
            return Some(root);
        }
    }
    if let Some(root) = fs_root_candidates().into_iter().find(|d| valid_root(d)) {
        return Some(root);
    }
    #[cfg(target_os = "windows")]
    {
        let lines = registry_lines();
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        if let Some(root) = root_candidates_from_registry_lines(&refs)
            .into_iter()
            .find(|d| valid_root(d))
        {
            return Some(root);
        }
    }
    None
}

/// 客户端安装根（含 `versions` 子目录的目录）。成功永久缓存；失败 60s 内
/// 不重试（心跳 5s 一轮，注册表查询要拉 PowerShell）。
pub fn install_root() -> Option<PathBuf> {
    if let Some(r) = RESOLVED_ROOT.lock().ok().and_then(|g| g.clone()) {
        return Some(r);
    }
    if LAST_ROOT_FAIL
        .lock()
        .ok()
        .and_then(|g| *g)
        .is_some_and(|t| t.elapsed() < RETRY_AFTER_FAIL)
    {
        return None;
    }
    let found = discover_root();
    if let Ok(mut g) = RESOLVED_ROOT.lock() {
        *g = found.clone();
    }
    if found.is_none() {
        if let Ok(mut g) = LAST_ROOT_FAIL.lock() {
            *g = Some(Instant::now());
        }
    } else if let Ok(mut g) = LAST_ROOT_FAIL.lock() {
        *g = None;
    }
    found
}

/// 测试钩子：清掉安装根缓存与退避时间戳。
#[cfg(test)]
pub fn reset_root_cache() {
    if let Ok(mut g) = RESOLVED_ROOT.lock() {
        *g = None;
    }
    if let Ok(mut g) = LAST_ROOT_FAIL.lock() {
        *g = None;
    }
}

// ---------------------------------------------------------------------------
// 启动器
// ---------------------------------------------------------------------------

/// 通用版启动器发现：运行进程抓到的路径 > 安装根 > 注册表 Uninstall > 文件系统兜底。
/// 全部落空才报错，报错里写清搜过哪些层级，方便定位「别人机器上为什么不行」。
#[cfg(target_os = "windows")]
pub fn find_launcher() -> Result<PathBuf, String> {
    let mut candidates = Vec::new();
    if let Some(exe) = running_app_exe() {
        candidates.extend(launcher_candidates_from_process(&exe));
    }
    if let Some(root) = install_root() {
        candidates.push(root.join(LAUNCHER));
    }
    let lines = registry_lines();
    let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
    candidates.extend(launcher_candidates_from_registry_lines(&refs));
    candidates.extend(fs_launcher_candidates());
    pick_first_existing(candidates).ok_or_else(|| format!("未找到 WorkBuddy 启动器（{NOT_FOUND_HINT}）"))
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---------------- 启动器通用发现（2026-12-08：别人机器接管失败修复） ----------------

    /// 进程 exe → 启动器候选：沿祖先链 3 级，覆盖「app exe 在自己旁边 /
    /// versions 下 / WorkBuddy 根下」三种真实布局。
    #[test]
    fn launcher_candidates_from_process_walks_up_three_levels() {
        let exe = Path::new(
            r"C:\Users\17554\AppData\Local\Programs\WorkBuddy\versions\5.12.3\WorkBuddy-app.exe",
        );
        let c = launcher_candidates_from_process(exe);
        assert_eq!(
            c[0],
            PathBuf::from(
                r"C:\Users\17554\AppData\Local\Programs\WorkBuddy\versions\5.12.3\WorkBuddy.exe"
            ),
            "第一候选是同目录（stub 与 app exe 同位安装的形态）"
        );
        assert!(c.contains(&PathBuf::from(
            r"C:\Users\17554\AppData\Local\Programs\WorkBuddy\versions\WorkBuddy.exe"
        )));
        assert!(c.contains(&PathBuf::from(
            r"C:\Users\17554\AppData\Local\Programs\WorkBuddy\WorkBuddy.exe"
        )));
        assert_eq!(c.len(), 3, "最多上溯 3 级，避免拼出 Programs\\WorkBuddy.exe 这类垃圾");
    }

    /// 祖先目录链：上限 depth、去重、exe 无父目录时为空。
    #[test]
    fn ancestor_dirs_caps_depth_and_dedups() {
        let exe = Path::new(r"C:\WB\versions\5.12.3\WorkBuddy-app.exe");
        let d = ancestor_dirs(exe, 10);
        assert_eq!(d.len(), 4, r"C:\ 根之上没有更多祖先");
        assert_eq!(
            d[0],
            PathBuf::from(r"C:\WB\versions\5.12.3"),
            "第一项是 exe 所在目录本身"
        );
        assert!(ancestor_dirs(Path::new("WorkBuddy-app.exe"), 3).is_empty());
    }

    /// Get-Process 输出解析：取第一条非空行；空输出（没在跑）给 None。
    #[test]
    fn first_nonempty_line_skips_blank_lines() {
        assert_eq!(
            first_nonempty_line("C:\\Apps\\WorkBuddy\\WorkBuddy.exe\r\n"),
            Some("C:\\Apps\\WorkBuddy\\WorkBuddy.exe".to_string())
        );
        assert_eq!(first_nonempty_line("\r\n  \n"), None);
        assert_eq!(first_nonempty_line(""), None);
    }

    /// 注册表行 → 启动器候选：exe 行原样、目录行拼 WorkBuddy.exe、空行/垃圾行
    /// 拼出不存在的路径留给存在性过滤，绝不 panic。
    /// 名字不是恰好 WorkBuddy.exe 的 exe 行（WorkBuddyAssistant 的 DisplayIcon
    /// 指向助手自己）必须被拒——否则会把助手当客户端拉起。
    #[test]
    fn registry_lines_become_candidates_without_panicking() {
        let lines = [
            r"C:\WB\Install\",
            r"C:\Program Files\WorkBuddy",
            r"D:\Apps\WB\WorkBuddy.exe",
            // 自家产品条目的 DisplayIcon：名字不匹配，拒绝
            r"C:\Users\x\AppData\Local\WorkBuddyAssistant\workbuddy-assistant.exe",
            r"C:\Users\x\AppData\Local\WorkBuddy2Api\workbuddy2api.exe",
            "",
            "   ",
        ];
        let c = launcher_candidates_from_registry_lines(&lines);
        assert!(c.contains(&PathBuf::from(r"C:\WB\Install\WorkBuddy.exe")));
        assert!(c.contains(&PathBuf::from(r"C:\Program Files\WorkBuddy\WorkBuddy.exe")));
        assert!(c.contains(&PathBuf::from(r"D:\Apps\WB\WorkBuddy.exe")));
        assert_eq!(c.len(), 3, "非 WorkBuddy.exe 的 exe 行必须被过滤掉");
        assert!(
            !c.iter().any(|p| p
                .file_name()
                .is_some_and(|n| !n.eq_ignore_ascii_case("WorkBuddy.exe"))),
            "所有候选都恰好叫 WorkBuddy.exe"
        );
    }

    /// 注册表行 → 安装根候选：目录行取自身；恰好叫 WorkBuddy.exe 的 exe 行取父目录；
    /// 自家产品条目的 exe 行整行拒绝（父目录不是客户端安装根）。
    #[test]
    fn registry_lines_become_root_candidates() {
        let lines = [
            r"C:\WB\Install\",                                        // 目录行
            r"C:\Users\x\AppData\Local\Programs\WorkBuddy\WorkBuddy.exe", // 启动器行 → 父目录
            r"C:\Users\x\AppData\Local\WorkBuddyAssistant\workbuddy-assistant.exe", // 拒绝
            "",
        ];
        let c = root_candidates_from_registry_lines(&lines);
        assert_eq!(
            c,
            vec![
                PathBuf::from(r"C:\WB\Install"),
                PathBuf::from(r"C:\Users\x\AppData\Local\Programs\WorkBuddy")
            ]
        );
    }

    /// 安装根 → 版本父目录：差这一层就是 2026-12-14 接管超时的根因。
    #[test]
    fn versions_root_of_descends_one_level() {
        let root = std::path::Path::new(r"C:\Apps\WorkBuddy");
        assert_eq!(
            versions_root_of(root),
            PathBuf::from(r"C:\Apps\WorkBuddy\versions")
        );
    }

    /// 安装根有效性：必须真的含 versions 子目录。
    #[test]
    fn valid_root_requires_versions_subdir() {
        let base = std::env::temp_dir().join(format!("wb-root-test-{}", std::process::id()));
        let root = base.join("WorkBuddy");
        std::fs::create_dir_all(root.join("versions")).unwrap();
        std::fs::create_dir_all(base.join("NotWB")).unwrap();
        assert!(valid_root(&root));
        assert!(!valid_root(&base.join("NotWB")));
        assert!(!valid_root(&base.join("ghost")));
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// 挑选规则：按调用方给的优先级顺序，取第一个真实存在的；
    /// 全不存在 → None（上层据此报错）。
    #[test]
    fn pick_first_existing_takes_first_in_order() {
        let dir = std::env::temp_dir().join(format!("wb-launcher-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let real = dir.join("WorkBuddy.exe");
        std::fs::write(&real, b"MZ").unwrap();
        let missing = dir.join("nope").join("WorkBuddy.exe");

        assert_eq!(
            pick_first_existing(vec![missing.clone(), real.clone()]).as_deref(),
            Some(real.as_path()),
            "前面的候选不存在时继续往后找"
        );
        assert_eq!(
            pick_first_existing(vec![real.clone(), missing]).as_deref(),
            Some(real.as_path()),
            "优先级顺序不被存在性倒挂打乱"
        );
        assert_eq!(pick_first_existing(vec![dir.join("ghost.exe")]), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
