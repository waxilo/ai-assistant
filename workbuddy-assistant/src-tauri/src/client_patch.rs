//! 客户端 harness 的地址解析补丁 —— 对话接管的**确定性**入口。
//!
//! # 为什么需要改客户端文件
//!
//! 5.12.3 的对话由客户端内置的 `@genie/agent-harness` 直接发 HTTP。它的基址解析
//! （`cli/dist-server/<chunk>.cjs::resolveModelBaseURL`）优先级是：
//!
//! ```js
//! modelConfigUrl（models[].url） > product.endpoint > env CODEBUDDY_BASE_URL > `${endpoint}/v2`
//! ```
//!
//! 前四条都是「读一份磁盘上的配置」。而桌面端每次启动都会把
//! `~/.workbuddy/cache/acc-product-config-v3-<pid>-*.json` 连写数次，agent 进程在
//! 其中任意一次写入后**立刻读取并缓存**（`waitConfiguration()` 只解析一次）。我们
//! 的 watcher 是事件驱动、毫秒级，但「同一进程里写完立刻读」这条时序根本抢不过
//! ——2026-12-07 实测：patch 早于 `acc-read-input` 完成，请求仍打去
//! `https://www.workbuddy.cn/v2/chat/completions`。**配置层是概率，不是保证。**
//!
//! 改函数返回值则是保证：不管配置里写的是什么、不管读取时序如何，官方 host 一律
//! 在发请求前被换成反代地址。实测（2026-12-07 19:03）改完后首批请求即变成
//! `http://127.0.0.1:8787/v2/chat/completions`，反代 `route_start` 正常选号。
//!
//! # 改什么、不改什么
//!
//! - 只在 `resolveModelBaseURL` 的函数体窗口内做两处包裹：
//!   ① `if(x?.trim())return x;` → `return __wbLocalProxyHost(x);`
//!   ② `let a=this.productManager.getEndpoint()||o;` → 外层包一层；
//! - 只改写**官方主机**（`www.workbuddy.cn` / `copilot.tencent.com` / …）的地址，
//!   路径原样保留；用户自建模型（如 `http://127.0.0.1:5680/openai/v1`）不含官方
//!   host，天然不受影响；
//! - 两处锚点各自必须**恰好命中一次**，否则一个字都不写（版本不兼容就如实报错，
//!   绝不猜着改）。
//!
//! # 生命周期
//!
//! 客户端升级会整目录替换 `versions/<ver>/`，补丁必然失效 ⇒ 监督线程每轮心跳按
//! 「版本目录 + 目标文件 mtime/size」检查，出现新版本或文件被换掉就自动重打。
//! 备份写在目标同目录（`<file>.wb-orig`），升级时随目录一起消失，不留过期备份；
//! 关闭接管时用它逐字还原。

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::OnceLock;
use std::time::SystemTime;

/// 补丁标记：文件里出现它就认为已打过补丁（幂等判据）。
pub const MARKER: &str = "__wbLocalProxyHost";

/// 反代基址变量名：端口可改，所以地址以变量形式烘进 helper，端口变化时只换这个值。
const BASE_VAR: &str = "__wbProxyBase";

/// 目标函数的定义锚点
const DEF_ANCHOR: &str = "resolveModelBaseURL(";

/// 在定义点之后多大的窗口里做改写（实测函数体 ~860 字节，留一倍余量）。
const WINDOW: usize = 2000;

/// 原件备份后缀：与目标同目录
const BAK_SUFFIX: &str = ".wb-orig";

/// 单次处理的结论
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// 本次写入（首次打补丁，或端口变化/文件被换后重建）
    Patched,
    /// 已是当前端口的补丁态，未动文件
    Already,
    /// 版本锚点不匹配 —— **未动文件**，只报原因
    Incompatible(String),
    /// 版本目录在、但 dist-server 里没有可改的产物 —— **未动文件**，带明细。
    /// 2026-12-09 别人机器实锤：这个形态以前是静默 continue，「补丁从未落盘、
    /// 诊断却全绿」就是它。必须浮出水面。
    NoArtifact(String),
}

impl Outcome {
    /// 需要写进事件流的那一类（Already 是稳态，不刷屏）
    pub fn is_notable(&self) -> bool {
        !matches!(self, Outcome::Already)
    }
}

// ---------------------------------------------------------------------------
// 源码改写（纯函数，全部可单测）
// ---------------------------------------------------------------------------

fn re_trim_return() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| {
        regex::Regex::new(r"if\(([A-Za-z0-9_$]+)\?\.trim\(\)\)return ([A-Za-z0-9_$]+);").unwrap()
    })
}

fn re_endpoint() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| {
        regex::Regex::new(r"let ([A-Za-z0-9_$]+)=this\.productManager\.getEndpoint\(\)\|\|([A-Za-z0-9_$]+);")
            .unwrap()
    })
}

fn re_base_var() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(r#"var __wbProxyBase="[^"]*";"#).unwrap())
}

/// 追加到文件末尾的纯函数。只认官方主机，其余原样返回。
fn helper(base: &str) -> String {
    format!(
        r#"

// ---- workbuddy-assistant: 对话流量接管（本地反代） ----
// 只把官方主机的 baseURL 换成反代地址，路径原样保留；用户自建模型地址不受影响。
var {BASE_VAR}="{base}";
function {MARKER}(u){{
  try{{
    if(typeof u!=="string"||!u)return u;
    var p="https:"+"//";
    if(u.indexOf(p)!==0)return u;
    var rest=u.slice(p.length),k=rest.indexOf("/");
    var host=(k<0?rest:rest.slice(0,k)).toLowerCase();
    var path=(k<0?"":rest.slice(k));
    var hosts=["www.workbuddy.cn","workbuddy.cn","www.codebuddy.cn","copilot.tencent.com","staging.workbuddy.cn"];
    if(hosts.indexOf(host)>=0)return {BASE_VAR}+path;
    return u;
  }}catch(e){{return u}}
}}
"#
    )
}

/// 改写后的源码：`Err` = 版本不兼容（调用方一个字都不许写）。
///
/// `Ok(None)` = 已是当前端口的补丁态；`Ok(Some(..))` = 需要写盘的新内容。
pub fn patch_source(src: &str, base: &str) -> Result<Option<String>, String> {
    if src.contains(MARKER) {
        return match re_base_var().find(src) {
            // 端口没变：稳态
            Some(m) if m.as_str() == format!(r#"var {BASE_VAR}="{base}";"#) => Ok(None),
            // 端口变了（或换了入口）：只换烘进去的地址，函数体不用重打
            Some(_) => Ok(Some(re_base_var().replace(src, format!(r#"var {BASE_VAR}="{base}";"#).as_str()).into_owned())),
            // 认不出的旧补丁形态：交给调用方「有原件就先还原再重打」
            None => Err(format!("已有 {MARKER} 但没有 {BASE_VAR}，无法就地改端口")),
        };
    }

    let def = src
        .find(DEF_ANCHOR)
        .ok_or_else(|| format!("未找到 {DEF_ANCHOR}，该版本不是预期结构"))?;
    let mut end = (def + WINDOW).min(src.len());
    while end < src.len() && !src.is_char_boundary(end) {
        end += 1;
    }
    let window = &src[def..end];

    // ① `if(x?.trim())return x;` —— 变量名必须自洽（同一个标识符），且窗口内只许一处
    let trims: Vec<(usize, usize, String)> = re_trim_return()
        .captures_iter(window)
        .filter(|c| c[1] == c[2])
        .map(|c| (c.get(0).unwrap().start(), c.get(0).unwrap().end(), c[1].to_string()))
        .collect();
    if trims.len() != 1 {
        return Err(format!("锚点① `if(?..trim())return` 命中 {} 次（期望 1 次）", trims.len()));
    }
    // ② `let a=this.productManager.getEndpoint()||o;`
    let eps: Vec<(usize, usize, String, String)> = re_endpoint()
        .captures_iter(window)
        .map(|c| {
            let m = c.get(0).unwrap();
            (m.start(), m.end(), c[1].to_string(), c[2].to_string())
        })
        .collect();
    if eps.len() != 1 {
        return Err(format!("锚点② `getEndpoint()||` 命中 {} 次（期望 1 次）", eps.len()));
    }

    // 从后往前替换，前面的偏移才不会失效
    let mut body = window.to_string();
    let (es, ee, lhs, rhs) = eps[0].clone();
    body.replace_range(
        es..ee,
        &format!("let {lhs}={MARKER}(this.productManager.getEndpoint()||{rhs});"),
    );
    let (ts, te, var) = trims[0].clone();
    body.replace_range(ts..te, &format!("if({var}?.trim())return {MARKER}({var});"));

    Ok(Some(format!("{}{}{}{}", &src[..def], body, &src[end..], helper(base))))
}

// ---------------------------------------------------------------------------
// 落盘 / 还原
// ---------------------------------------------------------------------------

pub fn backup_of(file: &Path) -> PathBuf {
    let mut name = file.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    name.push_str(BAK_SUFFIX);
    file.with_file_name(name)
}

/// 给一个目标文件打补丁（幂等）。
///
/// 原件备份只在**第一次**建（已存在绝不覆盖 —— 换端口重建时还原要用的就是最初那份原件）。
pub fn patch_target(file: &Path, base: &str) -> Outcome {
    // 读失败不许静默（Missing 在调用方语境里会被当稳态吞掉）：目录占位、
    // 权限、被杀软锁住都得有个说法，且随文件变化（mtime/size）可重试。
    let src = match fs::read_to_string(file) {
        Ok(s) => s,
        Err(e) => {
            return Outcome::Incompatible(format!("无法读取目标文件（{}）：{e}", file.display()))
        }
    };
    let bak = backup_of(file);

    match patch_source(&src, base) {
        Ok(None) => Outcome::Already,
        Ok(Some(next)) => {
            let _ = ensure_backup(file, &src);
            write(file, &next)
        }
        // 认不出的旧补丁：有原件就先还原成原件，再按当前端口重打一次
        Err(e) if src.contains(MARKER) => {
            if !bak.exists() {
                return Outcome::Incompatible(format!("{e}，且没有原件备份，不敢动"));
            }
            let Ok(orig) = fs::read_to_string(&bak) else {
                return Outcome::Incompatible(format!("{e}，原件备份不可读"));
            };
            match patch_source(&orig, base) {
                Ok(Some(next)) => write(file, &next),
                Ok(None) => Outcome::Already,
                Err(e2) => Outcome::Incompatible(e2),
            }
        }
        Err(e) => Outcome::Incompatible(e),
    }
}

fn ensure_backup(file: &Path, src: &str) -> bool {
    let bak = backup_of(file);
    if bak.exists() {
        return true;
    }
    fs::write(&bak, src).is_ok()
}

fn write(file: &Path, content: &str) -> Outcome {
    match web_write_atomic(file, content) {
        Ok(()) => Outcome::Patched,
        Err(e) => {
            let mut msg = format!("写入失败：{e}");
            // macOS「App 管理」(TCC) 拦截对其它已签名应用包的修改时只回 EPERM，
            // 不给系统弹窗 —— 必须把授权路径说清楚，否则用户只看到「开关弹回去了」。
            #[cfg(target_os = "macos")]
            if e.kind() == std::io::ErrorKind::PermissionDenied {
                msg.push_str(&format!("；{}", app_management_hint()));
            }
            Outcome::Incompatible(msg)
        }
    }
}

/// macOS「App 管理」授权指引（纯函数，便于单测；不往消息里塞用户目录路径以免泄漏）。
#[cfg(any(target_os = "macos", test))]
pub fn app_management_hint() -> String {
    "macOS 拦截了对其它应用包的修改（App 管理权限）。\
     请到「系统设置 → 隐私与安全性 → App 管理」打开「WorkBuddyAssistant」的开关\
     （该服务不会弹授权框，需手动开；列表没有就点「+」从 /Applications 添加；\
     若开关已开仍报此错，先点「−」删掉旧条目再「+」重加以匹配当前签名，然后重启本应用）"
        .to_string()
}

/// `apply_settings` 预检拦截错误前缀：前端凭此前缀弹引导弹窗，不靠模糊匹配日志。
pub const APP_MANAGEMENT_DENIED: &str = "APP_MANAGEMENT_DENIED:";

pub fn permission_denied_error(detail: &str) -> String {
    format!("{APP_MANAGEMENT_DENIED}{detail}")
}

/// macOS「App 管理」权限预检结果（非 macOS 平台 `required=false, granted=true`）。
#[derive(Debug, Clone, serde::Serialize)]
pub struct AppPermissionStatus {
    pub required: bool,
    pub granted: bool,
    pub adhoc_signed: bool,
    pub target: String,
    pub detail: String,
}

/// 把探测结果归纳为预检结论（纯函数）：
/// 只有 `PermissionDenied` 才算 App 管理拦截；NotFound 等非权限 IO 错误与空目标都不冒充权限问题。
#[cfg(any(target_os = "macos", test))]
pub fn summarize_probe(
    app_bundle: Option<PathBuf>,
    probes: &[(PathBuf, Option<std::io::ErrorKind>)],
    adhoc_signed: bool,
) -> AppPermissionStatus {
    if probes.is_empty() {
        return AppPermissionStatus {
            required: true,
            granted: true,
            adhoc_signed,
            target: app_bundle.map(|p| p.display().to_string()).unwrap_or_default(),
            detail: "未找到具体补丁文件，开启时将执行实际补丁检查".to_string(),
        };
    }
    if let Some((path, _)) = probes
        .iter()
        .find(|(_, e)| *e == Some(std::io::ErrorKind::PermissionDenied))
    {
        let mut detail = app_management_hint();
        if adhoc_signed {
            detail.push_str(
                "。另注：当前 WorkBuddyAssistant 是 ad-hoc 签名包（系统按文件哈希授权），\
                 以后每次升级或更换二进制后哈希都会变，届时需先关闭再打开一次 App 管理开关",
            );
        }
        return AppPermissionStatus {
            required: true,
            granted: false,
            adhoc_signed,
            target: path.display().to_string(),
            detail,
        };
    }
    AppPermissionStatus {
        required: true,
        granted: true,
        adhoc_signed,
        target: probes[0].0.display().to_string(),
        detail: "App 管理权限已具备，可以直接开启接管".to_string(),
    }
}

/// 当前助手 `.app` 是否 ad-hoc 签名（只读 `codesign -dv` 的 stderr，不修改任何文件）。
#[cfg(target_os = "macos")]
fn self_is_adhoc_signed() -> bool {
    // 签名属性在进程生命周期内不变：缓存一次，避免每次权限预检都 spawn 一次 codesign
    static CACHE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *CACHE.get_or_init(|| {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let Some(app) = exe
        .ancestors()
        .find(|p| p.extension().is_some_and(|e| e == "app"))
    else {
        // `tauri dev` 裸二进制未固定签名，按 ad-hoc 提示
        return true;
    };
    std::process::Command::new("/usr/bin/codesign")
        .arg("-dv")
        .arg(app)
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stderr).contains("adhoc"))
        .unwrap_or(false)
    })
}

/// 对目录做写权限探测：创建一个空探针文件并立即删除（不留痕）。
#[cfg(target_os = "macos")]
fn probe_dir_write(dir: &Path) -> Option<std::io::ErrorKind> {
    let probe = dir.join(format!(".wb-perm-probe-{}", std::process::id()));
    match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
    {
        Ok(f) => {
            drop(f);
            let _ = fs::remove_file(&probe);
            None
        }
        Err(e) => Some(e.kind()),
    }
}

/// 接管前预检 macOS「App 管理」权限（非 macOS 恒放行）。
///
/// 无损原理：TCC 对应用包写入的拦截发生在 `open(O_WRONLY)` 阶段（EPERM），
/// 因此对真实补丁目标 chunk 只 `OpenOptions::write(true).open()` 后**立即关闭、不写一字节**
/// （不 truncate、不改 mtime、不破签名）；找不到 chunk 时退化为在对应目录「建即删」空探针文件。
pub fn app_permission_status() -> AppPermissionStatus {
    #[cfg(not(target_os = "macos"))]
    {
        AppPermissionStatus {
            required: false,
            granted: true,
            adhoc_signed: false,
            target: String::new(),
            detail: String::new(),
        }
    }
    #[cfg(target_os = "macos")]
    {
        let adhoc = self_is_adhoc_signed();
        let mut probes: Vec<(PathBuf, Option<std::io::ErrorKind>)> = Vec::new();
        for (_, dir) in platform_targets().unwrap_or_default() {
            if let Some(f) = find_harness(&dir) {
                let r = fs::OpenOptions::new()
                    .write(true)
                    .open(&f)
                    .map(drop)
                    .map_err(|e| e.kind());
                probes.push((f, r.err()));
            } else {
                probes.push((dir.clone(), probe_dir_write(&dir)));
            }
        }
        if probes.is_empty() {
            if let Some(app) = macos_app_candidates()
                .into_iter()
                .find(|p| p.join("Contents").is_dir())
            {
                let contents = app.join("Contents");
                probes.push((contents.clone(), probe_dir_write(&contents)));
            }
        }
        summarize_probe(None, &probes, adhoc)
    }
}

fn web_write_atomic(file: &Path, content: &str) -> std::io::Result<()> {
    crate::netfix::write_atomic(file, content)
}

/// 还原：当前文件仍是补丁态才用备份盖回去；官方升级已换掉文件的话只清理备份。
/// 返回是否真的还原了文件。
pub fn restore_file(file: &Path) -> bool {
    let bak = backup_of(file);
    if !bak.exists() {
        return false;
    }
    let patched_now = fs::read_to_string(file).map(|t| t.contains(MARKER)).unwrap_or(false);
    let done = if patched_now {
        match fs::read_to_string(&bak) {
            Ok(orig) => web_write_atomic(file, &orig).is_ok(),
            Err(_) => false,
        }
    } else {
        false
    };
    let _ = fs::remove_file(&bak);
    done
}

// ---------------------------------------------------------------------------
// 版本发现与守护
// ---------------------------------------------------------------------------
//
// 安装根的发现已统一收进 [`crate::install`]（运行进程路径 > 文件系统 > 注册表）。
// 此前这里写死 `%LOCALAPPDATA%\Programs\WorkBuddy\versions`：客户端装在别的机器
// 位置时 `list_versions` 读不到目录、静默返回空 —— 地址解析层空转、接管动态却
// 全绿，「对话不走反代」没有任何线索（2026-12-08 别人机器实测）。缺失现在会写
// 接管动态事件。

/// 从 `resources` 目录到 harness `dist-server` 的子路径（两平台完全一致的尾段）。
fn dist_server_under(resources: &Path) -> PathBuf {
    resources
        .join("app.asar.unpacked")
        .join("node_modules")
        .join("@genie")
        .join("agent-harness")
        .join("cli")
        .join("dist-server")
}

/// Windows 布局：`versions/<ver>/resources/app.asar.unpacked/...`
fn harness_dir(version_dir: &Path) -> PathBuf {
    dist_server_under(&version_dir.join("resources"))
}

/// macOS 布局：`WorkBuddy.app/Contents/Resources/app.asar.unpacked/...`
#[cfg(any(target_os = "macos", test))]
fn macos_harness_dir(app_bundle: &Path) -> PathBuf {
    dist_server_under(&app_bundle.join("Contents").join("Resources"))
}

/// macOS 客户端 `.app` 候选位置（与 `commands::open_workbuddy` 的查找范围一致）。
#[cfg(any(target_os = "macos", test))]
fn macos_app_candidates() -> Vec<PathBuf> {
    let mut v = vec![PathBuf::from("/Applications/WorkBuddy.app")];
    if let Some(home) = dirs::home_dir() {
        v.push(home.join("Applications").join("WorkBuddy.app"));
    }
    v
}

/// 一个待处理 harness 目录：(事件与基线用的标签, dist-server 目录)
type HarnessTarget = (String, PathBuf);

/// 当前平台的全部 harness 目标。
/// `Err(hint)` = 连客户端安装位置都没找到（用于写一次性的「未找到」事件，不刷屏）。
fn platform_targets() -> Result<Vec<HarnessTarget>, String> {
    #[cfg(target_os = "windows")]
    {
        match crate::install::install_root() {
            Some(root) => Ok(list_versions(&crate::install::versions_root_of(&root))
                .into_iter()
                .map(|(ver, dir)| (ver, harness_dir(&dir)))
                .collect()),
            None => Err(crate::install::NOT_FOUND_HINT.to_string()),
        }
    }
    #[cfg(target_os = "macos")]
    {
        let found: Vec<HarnessTarget> = macos_app_candidates()
            .into_iter()
            .filter(|app| app.join("Contents").join("Resources").is_dir())
            .map(|app| ("macOS".to_string(), macos_harness_dir(&app)))
            .collect();
        if found.is_empty() {
            Err("未找到 /Applications/WorkBuddy.app（或 ~/Applications/WorkBuddy.app），请先启动一次 WorkBuddy".to_string())
        } else {
            Ok(found)
        }
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        Err("当前平台未启用客户端地址解析补丁".to_string())
    }
}

/// 在 dist-server 里找带目标函数的那份 chunk。分块流式读，命中即停（目录 25MB）。
fn find_harness(dir: &Path) -> Option<PathBuf> {
    let mut cands: Vec<PathBuf> = fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "cjs"))
        .collect();
    // 大的更可能是主体包，先读大的能更早命中
    cands.sort_by_key(|p| std::cmp::Reverse(fs::metadata(p).map(|m| m.len()).unwrap_or(0)));
    cands.into_iter().find(|p| contains_anchor(p))
}

fn contains_anchor(path: &Path) -> bool {
    use std::io::Read;
    let Ok(mut f) = fs::File::open(path) else { return false };
    let mut buf = vec![0u8; 256 * 1024];
    let mut carry: Vec<u8> = Vec::new();
    loop {
        let Ok(n) = f.read(&mut buf) else { return false };
        if n == 0 {
            return false;
        }
        let mut chunk = std::mem::take(&mut carry);
        chunk.extend_from_slice(&buf[..n]);
        if chunk.windows(DEF_ANCHOR.len()).any(|w| w == DEF_ANCHOR.as_bytes()) {
            return true;
        }
        // 留一小段防跨块漏命中
        let keep = DEF_ANCHOR.len() - 1;
        carry = chunk[chunk.len().saturating_sub(keep)..].to_vec();
    }
}

/// 是不是版本号目录名：点分、每段都是纯数字（`5.13.1`）。
///
/// 非版本号目录不能混进来：`versions` 下的 `.5.13.1.stub`（升级占位）、`backup`
/// 若被当成版本，会被误报 NoArtifact「补丁没有落点」，与真实故障无法区分。
fn is_version_dir(name: &str) -> bool {
    !name.is_empty() && name.split('.').all(|seg| !seg.is_empty() && seg.bytes().all(|b| b.is_ascii_digit()))
}

/// 版本目录 → (版本号, 目录)，按版本号降序（新版本优先处理，事件流里也先看到它）
fn list_versions(root: &Path) -> Vec<(String, PathBuf)> {
    let mut out: Vec<(String, PathBuf)> = fs::read_dir(root)
        .map(|rd| {
            rd.flatten()
                .filter(|e| e.path().is_dir())
                .map(|e| (e.file_name().to_string_lossy().into_owned(), e.path()))
                .filter(|(name, _)| is_version_dir(name))
                .collect()
        })
        .unwrap_or_default();
    out.sort_by(|a, b| cmp_version(&b.0, &a.0));
    out
}

/// 数字分段比较（`5.12.3` > `5.9.0`；非数字段退化为字典序）
fn cmp_version(a: &str, b: &str) -> std::cmp::Ordering {
    let parse = |s: &str| -> Vec<u64> { s.split('.').map(|x| x.parse::<u64>().unwrap_or(0)).collect() };
    let (pa, pb) = (parse(a), parse(b));
    for i in 0..pa.len().max(pb.len()) {
        let (x, y) = (*pa.get(i).unwrap_or(&0), *pb.get(i).unwrap_or(&0));
        match x.cmp(&y) {
            std::cmp::Ordering::Equal => {}
            o => return o,
        }
    }
    a.cmp(b)
}

fn file_stamp(file: &Path) -> Option<(SystemTime, u64)> {
    fs::metadata(file)
        .ok()
        .map(|m| (m.modified().unwrap_or(SystemTime::UNIX_EPOCH), m.len()))
}

/// 「客户端层本轮已按哪个端口落定」—— 监督线程写、`wait_for_takeover` 读。
///
/// `stealth::status` 在端点写入那一刻就报 installed，而客户端补丁在同一轮里稍后才
/// 写完；只等前者的调用方可能在补丁就位前重启客户端，客户端读到的是**上一个端口**的
/// 地址（换端口场景）。这个信号把「客户端层也算就绪」并入等待条件。
///
/// 0 = 未接管（关闭接管 / 尚未跑过一轮），端口 0 本身非法，可作哨兵。
static APPLIED_PORT: AtomicU32 = AtomicU32::new(0);

pub fn mark_applied(port: u16) {
    APPLIED_PORT.store(port as u32, Ordering::SeqCst);
}

pub fn mark_cleared() {
    APPLIED_PORT.store(0, Ordering::SeqCst);
}

pub fn applied_port() -> u16 {
    APPLIED_PORT.load(Ordering::SeqCst) as u16
}

/// 守护器：监督线程持有，按「版本 + 目标文件 mtime/size」决定要不要重打。
///
/// 稳态心跳只做目录列举 + 一次 stat，不做文件读取；只有出现新版本、或文件被换掉
/// （重装同版本、客户端自修复）才重新读盘。
pub struct ClientPatcher {
    /// 版本号 → (目标文件, 上次处理时的时间戳, 上次烘焙的 base)
    ///
    /// base 也进基线：只看 mtime/size 的话，换端口会被稳态跳过，harness 里
    /// 烘焙的还是旧端口（旧版实测存在的洞）；base 变了必须重跑 `patch_target`。
    seen: HashMap<String, (PathBuf, (SystemTime, u64), String)>,
    /// 版本号 → 最近一次确认补丁态的 base。只有 `Patched`/`Already` 才记录，
    /// 产物消失 / 不兼容即撤销 —— `any_confirmed_at` 是「客户端层就绪」的唯一真相。
    confirmed: HashMap<String, String>,
    /// 已报过「无产物」事件的版本号（心跳 5s 一轮不能刷屏；产物恢复即复位，
    /// 再次消失会重报 —— 别把新故障当旧稳态吞了）
    artifact_missing: HashSet<String>,
    /// 「安装根缺失」事件是否已写过（心跳 5s 一轮，不能刷屏；forget 时复位）
    root_missing_logged: bool,
}

impl Default for ClientPatcher {
    fn default() -> Self {
        Self::new()
    }
}

impl ClientPatcher {
    pub fn new() -> Self {
        Self {
            seen: HashMap::new(),
            confirmed: HashMap::new(),
            artifact_missing: HashSet::new(),
            root_missing_logged: false,
        }
    }

    /// 是否有至少一个版本确认处于该 base 的补丁态。
    ///
    /// 监督线程拿它决定 `mark_applied`/`mark_cleared` —— 「客户端补丁已落定端口」
    /// 这个诊断信号从此只说真话：文件真的被打上了才算数。
    pub fn any_confirmed_at(&self, base: &str) -> bool {
        self.confirmed.values().any(|b| b == base)
    }

    /// 按当前平台的 harness 目标跑一轮（Windows 列 `versions/<ver>`，macOS 列 `.app`）。
    /// 找不到安装位置时写一条接管动态事件（只写一次，直到 [`Self::forget`] 复位），
    /// 绝不静默跳过 ——「接管全绿但对话不走反代」就是静默空转造成的（2026-12-08 起反复出现）。
    pub fn sync(&mut self, base: &str, dir: &Path) -> Vec<(String, Outcome)> {
        let targets = match platform_targets() {
            Ok(t) => {
                self.root_missing_logged = false;
                t
            }
            Err(hint) => {
                if !self.root_missing_logged {
                    self.root_missing_logged = true;
                    crate::stealth::journal_append(
                        dir,
                        "patch",
                        &format!(
                            "客户端地址解析层：未找到客户端安装位置（{hint}）\
                             —— 对话不会走反代，请先启动一次 WorkBuddy 客户端再开关一次接管。"
                        ),
                    );
                }
                return Vec::new();
            }
        };
        self.sync_targets(targets, base)
    }

    /// 统一处理一批目标目录，返回本轮「值得写事件流」的结论（Patched / Incompatible / NoArtifact）。
    pub fn sync_targets(&mut self, targets: Vec<HarnessTarget>, base: &str) -> Vec<(String, Outcome)> {
        let mut out = Vec::new();
        for (version, harness) in targets {
            if let Some((file, stamp, last_base)) = self.seen.get(&version) {
                // 稳态 = 文件没被换过 **且** base 没变（换端口/换入口必须重烘焙）
                if file_stamp(file) == Some(*stamp) && last_base == base {
                    continue;
                }
            }
            let Some(file) = find_harness(&harness) else {
                // 目录在、可改的产物不在（未解包完 / 结构变了）。每目标报一次，心跳不刷屏。
                if self.artifact_missing.insert(version.clone()) {
                    out.push((version.clone(), Outcome::NoArtifact(missing_reason(&harness))));
                }
                self.confirmed.remove(&version);
                continue;
            };
            self.artifact_missing.remove(&version);
            let stamp = file_stamp(&file);
            let outcome = patch_target(&file, base);
            match &outcome {
                Outcome::Patched | Outcome::Already => {
                    self.confirmed.insert(version.clone(), base.to_string());
                }
                _ => {
                    self.confirmed.remove(&version);
                }
            }
            if let Some(s) = stamp {
                self.seen
                    .insert(version.clone(), (file.clone(), s, base.to_string()));
            }
            if outcome.is_notable() {
                out.push((version, outcome));
            }
        }
        out
    }

    /// 按 Windows `versions/<ver>` 布局同步（保留给单测验证目录下钻）。
    #[cfg(test)]
    pub fn sync_root(&mut self, root: &Path, base: &str) -> Vec<(String, Outcome)> {
        let targets = list_versions(root)
            .into_iter()
            .map(|(ver, dir)| (ver, harness_dir(&dir)))
            .collect();
        self.sync_targets(targets, base)
    }

    #[cfg(test)]
    fn sync_from_install_root(&mut self, root: &Path, base: &str) -> Vec<(String, Outcome)> {
        self.sync_root(&crate::install::versions_root_of(root), base)
    }

    /// 把已经处理过的目标清单清空（换端口/关接管后用不到，留着防误判）
    pub fn forget(&mut self) {
        self.seen.clear();
        self.confirmed.clear();
        self.artifact_missing.clear();
        self.root_missing_logged = false;
    }
}

/// 「找不到可改产物」的明细：目录不存在 / 没有 .cjs / 有 .cjs 但都不含锚点。
/// 三种成因的处置完全不同，写进事件里远程才能定位。
fn missing_reason(dir: &Path) -> String {
    let entries = match fs::read_dir(dir) {
        Ok(rd) => rd.flatten().collect::<Vec<_>>(),
        Err(_) => return format!("产物目录不存在：{}", dir.display()),
    };
    let cjs = entries
        .iter()
        .filter(|e| e.path().extension().is_some_and(|x| x == "cjs"))
        .count();
    if cjs == 0 {
        format!("产物目录里没有 .cjs 文件：{}", dir.display())
    } else {
        format!("{cjs} 个 .cjs 均不含 {DEF_ANCHOR} 锚点：{}", dir.display())
    }
}

/// 卸载时还原所有目标里的补丁（只动仍是补丁态的文件）。
///
/// 以**备份文件**为入口而不是重新扫 chunk：没有补丁的目录一次 read_dir 就结束，
/// 不必为找锚点去流式读整份 25MB 的产物。关闭接管、客户端不存在时都是这条路径。
pub fn restore_all() -> usize {
    match platform_targets() {
        Ok(targets) => restore_dirs(targets.into_iter().map(|(_, harness)| harness)),
        Err(_) => 0,
    }
}

/// 从「安装根」（含 versions 子目录那层）整机还原，同样下钻 versions。
#[cfg(test)]
fn restore_all_from_install_root(root: &Path) -> usize {
    restore_all_in(&crate::install::versions_root_of(root))
}

#[cfg(test)]
fn restore_all_in(root: &Path) -> usize {
    restore_dirs(list_versions(root).into_iter().map(|(_, dir)| harness_dir(&dir)))
}

fn restore_dirs(dirs: impl Iterator<Item = PathBuf>) -> usize {
    let mut n = 0;
    for harness in dirs {
        let Ok(rd) = fs::read_dir(&harness) else { continue };
        for e in rd.flatten() {
            let path = e.path();
            let Some(name) = path.file_name().and_then(|f| f.to_str()) else { continue };
            let Some(orig) = name.strip_suffix(BAK_SUFFIX) else { continue };
            if restore_file(&harness.join(orig)) {
                n += 1;
            }
        }
    }
    n
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// 与 5.12.3 实测一致的函数形态（压缩后）
    const SRC: &str = r#"class M{constructor(t){this.productManager=t}resolveModelBaseURL(e){let{envBaseURL:t,modelConfigUrl:r,productEndpoint:o,modelId:n,modelConfig:i,customEndpoint:s}=e;if(r?.trim())return r;let a=this.productManager.getEndpoint()||o;if(s&&(!a||a===s))return`${s}/v2`;if(t)return t;if(!a)throw new Error("no endpoint");return this.warn(a),`${a}/v2`}warn(e){return e}other(){return"https://www.workbuddy.cn"}}"#;

    const URL_8787: &str = "http://127.0.0.1:8787";
    const URL_8899: &str = "http://127.0.0.1:8899";

    fn sandbox() -> PathBuf {
        static N: AtomicU32 = AtomicU32::new(0);
        let base = std::env::temp_dir().join(format!(
            "wb-client-patch-test-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&base).unwrap();
        base
    }

    /// 造一个假的客户端版本目录，返回 (dist-server 目录, chunk 文件)
    fn fake_version(root: &Path, ver: &str) -> (PathBuf, PathBuf) {
        let dir = harness_dir(&root.join(ver));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("9835.cjs");
        fs::write(&file, SRC).unwrap();
        (dir, file)
    }

    // ---- 场景 1：两处锚点都被包裹，helper 落在末尾，其它字节不动 ----
    #[test]
    fn patch_source_wraps_both_anchors_and_keeps_other_bytes() {
        let out = patch_source(SRC, URL_8787).unwrap().expect("首轮应产出新内容");
        assert!(out.contains(r#"if(r?.trim())return __wbLocalProxyHost(r);"#));
        assert!(out.contains(r#"let a=__wbLocalProxyHost(this.productManager.getEndpoint()||o);"#));
        assert!(out.contains(r#"var __wbProxyBase="http://127.0.0.1:8787";"#));
        // 原样保留：前缀（类定义到函数前）与函数尾、以及函数外的官方地址字面量
        let def = SRC.find(DEF_ANCHOR).unwrap();
        assert!(out.starts_with(&SRC[..def]), "定义点之前的字节必须完全一致");
        assert!(out.contains(r#"other(){return"https://www.workbuddy.cn"}"#), "函数外的东西不许碰");
        assert!(!out.contains("if(r?.trim())return r;"), "旧写法应已消失");
    }

    // ---- 场景 2：幂等（同端口再跑一次不产出）----
    #[test]
    fn patch_source_is_idempotent_for_same_port() {
        let once = patch_source(SRC, URL_8787).unwrap().unwrap();
        assert_eq!(patch_source(&once, URL_8787).unwrap(), None, "同端口不应再产出内容");
    }

    // ---- 场景 3：端口变化只换烘进去的地址 ----
    #[test]
    fn patch_source_rebakes_base_when_port_changes() {
        let once = patch_source(SRC, URL_8787).unwrap().unwrap();
        let twice = patch_source(&once, URL_8899).unwrap().expect("换端口应产出新内容");
        assert!(twice.contains(r#"var __wbProxyBase="http://127.0.0.1:8899";"#));
        assert!(!twice.contains("127.0.0.1:8787"));
        // 函数体不重复包裹
        assert_eq!(twice.matches("__wbLocalProxyHost(this.productManager").count(), 1);
    }

    // ---- 场景 4：锚点次数不对 ⇒ 拒绝改写 ----
    #[test]
    fn patch_source_rejects_ambiguous_or_missing_anchors() {
        // ① 两次 trim-return（不同变量名也算两处）
        let dup = SRC.replace("if(r?.trim())return r;", "if(r?.trim())return r;if(n?.trim())return n;");
        let e = patch_source(&dup, URL_8787).unwrap_err();
        assert!(e.contains("锚点①"), "{e}");

        // ② 没有定义点
        let e = patch_source("var x=1;", URL_8787).unwrap_err();
        assert!(e.contains("resolveModelBaseURL"), "{e}");

        // ③ 有定义点但没有 getEndpoint 锚点
        let e = patch_source("function resolveModelBaseURL(e){return e}", URL_8787).unwrap_err();
        assert!(e.contains("锚点②") || e.contains("锚点①"), "{e}");
    }

    // ---- 场景 5：落盘时建原件备份；已有备份绝不覆盖 ----
    #[test]
    fn patch_target_backs_up_once_and_never_overwrites() {
        let root = sandbox();
        let (_, file) = fake_version(&root, "5.12.3");

        assert_eq!(patch_target(&file, URL_8787), Outcome::Patched);
        assert_eq!(fs::read_to_string(backup_of(&file)).unwrap(), SRC, "备份必须是原件");

        // 再次打补丁（端口没变）= Already，文件内容不动
        let before = fs::read_to_string(&file).unwrap();
        assert_eq!(patch_target(&file, URL_8787), Outcome::Already);
        assert_eq!(fs::read_to_string(&file).unwrap(), before);

        // 端口变化：重建内容但备份仍是原件
        assert_eq!(patch_target(&file, URL_8899), Outcome::Patched);
        assert_eq!(fs::read_to_string(backup_of(&file)).unwrap(), SRC, "备份不能被我们的补丁覆盖");
        assert!(fs::read_to_string(&file).unwrap().contains("127.0.0.1:8899"));

        let _ = fs::remove_dir_all(&root);
    }

    // ---- 场景 6：还原回原件并清掉备份 ----
    #[test]
    fn restore_file_puts_original_back() {
        let root = sandbox();
        let (_, file) = fake_version(&root, "5.12.3");
        patch_target(&file, URL_8787);
        assert!(restore_file(&file));
        assert_eq!(fs::read_to_string(&file).unwrap(), SRC, "必须逐字回到原件");
        assert!(!backup_of(&file).exists(), "备份要一并清掉");
        assert!(!restore_file(&file), "没有备份时再还原无事可做");

        let _ = fs::remove_dir_all(&root);
    }

    // ---- 场景 7：官方升级已换掉文件 ⇒ 不覆盖，只清理备份 ----
    #[test]
    fn restore_file_leaves_officially_replaced_file_alone() {
        let root = sandbox();
        let (_, file) = fake_version(&root, "5.12.3");
        patch_target(&file, URL_8787);
        let newer = SRC.replace("warn(e){return e}", "warn(e){return e}//new-build");
        fs::write(&file, &newer).unwrap();

        assert!(!restore_file(&file), "新版本文件不能被旧备份盖掉");
        assert_eq!(fs::read_to_string(&file).unwrap(), newer);
        assert!(!backup_of(&file).exists());

        let _ = fs::remove_dir_all(&root);
    }

    // ---- 场景 8：认不出的旧补丁 + 有原件 ⇒ 先还原再按当前端口重打 ----
    #[test]
    fn unknown_marker_with_backup_is_rebuilt_from_original() {
        let root = sandbox();
        let (_, file) = fake_version(&root, "5.12.3");
        // 造一份「带标记但没有 base 变量」的旧形态（2026-12-07 手工补丁就是这样）
        fs::write(backup_of(&file), SRC).unwrap();
        let old = SRC.replace(
            "if(r?.trim())return r;",
            "if(r?.trim())return __wbLocalProxyHost(r);",
        );
        fs::write(&file, &old).unwrap();

        assert_eq!(patch_target(&file, URL_8899), Outcome::Patched);
        let now = fs::read_to_string(&file).unwrap();
        assert!(now.contains(r#"var __wbProxyBase="http://127.0.0.1:8899";"#));
        assert_eq!(fs::read_to_string(backup_of(&file)).unwrap(), SRC, "原件备份不许被覆盖");

        let _ = fs::remove_dir_all(&root);
    }

    // ---- 场景 9：守护器只在新版本/文件被换时动手 ----
    #[test]
    fn sync_patches_new_version_once_and_skips_steady_state() {
        let root = sandbox();
        let (_, f1) = fake_version(&root, "5.12.3");
        let mut p = ClientPatcher::new();

        let first = p.sync_root(&root, URL_8787);
        assert_eq!(first.len(), 1, "首轮应报一次 Patched");
        assert_eq!(first[0].0, "5.12.3");
        assert_eq!(first[0].1, Outcome::Patched);
        assert!(fs::read_to_string(&f1).unwrap().contains(MARKER));

        // 稳态：什么都不报
        assert!(p.sync_root(&root, URL_8787).is_empty(), "稳态不应重复报事件");

        // 出现新版本目录 ⇒ 自动给新版本打（旧版本不动）
        let (_, f2) = fake_version(&root, "5.13.0");
        let third = p.sync_root(&root, URL_8787);
        assert_eq!(third.len(), 1);
        assert_eq!(third[0].0, "5.13.0");
        assert!(fs::read_to_string(&f2).unwrap().contains(MARKER));

        let _ = fs::remove_dir_all(&root);
    }

    // ---- 场景 10：版本号按数字比较（5.9.0 < 5.12.3）----
    #[test]
    fn version_compare_is_numeric() {
        assert_eq!(cmp_version("5.12.3", "5.9.0"), std::cmp::Ordering::Greater);
        assert_eq!(cmp_version("5.12.3", "5.12.3"), std::cmp::Ordering::Equal);
        assert_eq!(cmp_version("5.12.10", "5.12.3"), std::cmp::Ordering::Greater);
    }

    // ---- 场景 11：目录里没有可改产物 ⇒ 报一次 NoArtifact（不再静默空转）----
    // 2026-12-09 朋友机器实锤：这层静默 continue 时，「补丁从未落盘」在日志里
    // 一条线索都没有，诊断却报「补丁已落定端口」—— 全绿假象就是这么来的。
    #[test]
    fn sync_reports_version_without_harness_once() {
        let root = sandbox();
        let dir = harness_dir(&root.join("5.12.3"));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("x.cjs"), "var a=1;").unwrap();
        let mut p = ClientPatcher::new();

        let first = p.sync_root(&root, URL_8787);
        assert_eq!(first.len(), 1, "首轮必须报 NoArtifact，不许静默");
        assert_eq!(first[0].0, "5.12.3");
        let Outcome::NoArtifact(why) = &first[0].1 else {
            panic!("应为 NoArtifact，实为 {:?}", first[0].1);
        };
        assert!(why.contains("锚点"), "明细要说明是锚点没找到：{why}");

        // 稳态：同一版本不再刷屏
        assert!(p.sync_root(&root, URL_8787).is_empty(), "第二轮起不重复报");

        // 没确认过任何版本处于补丁态
        assert!(!p.any_confirmed_at(URL_8787));

        let _ = fs::remove_dir_all(&root);
    }

    // ---- 场景 14：报过 NoArtifact 后产物补回来 ⇒ 正常打补丁，去重可复位 ----
    #[test]
    fn no_artifact_resets_once_artifact_appears() {
        let root = sandbox();
        let dir = harness_dir(&root.join("5.12.3"));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("x.cjs"), "var a=1;").unwrap();
        let mut p = ClientPatcher::new();
        assert!(matches!(p.sync_root(&root, URL_8787)[0].1, Outcome::NoArtifact(_)));

        // 产物出现（例如官方解包完成）：正常打上，事件恢复
        let file = dir.join("9835.cjs");
        fs::write(&file, SRC).unwrap();
        let second = p.sync_root(&root, URL_8787);
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].1, Outcome::Patched);
        assert!(p.any_confirmed_at(URL_8787), "打上后必须确认");

        // 产物又消失：去重集已复位，要再报一次（别把新故障当旧稳态吞了）
        fs::remove_file(&file).unwrap();
        fs::remove_file(backup_of(&file)).unwrap_or_default();
        let third = p.sync_root(&root, URL_8787);
        assert_eq!(third.len(), 1);
        assert!(matches!(third[0].1, Outcome::NoArtifact(_)));
        assert!(!p.any_confirmed_at(URL_8787), "产物没了确认必须撤掉");

        let _ = fs::remove_dir_all(&root);
    }

    // ---- 场景 15：确认信号 —— Patched 后真、Incompatible 后假 ----
    #[test]
    fn confirmed_tracks_patched_state_only() {
        let root = sandbox();
        let (_, file) = fake_version(&root, "5.12.3");
        let mut p = ClientPatcher::new();

        p.sync_root(&root, URL_8787);
        assert!(p.any_confirmed_at(URL_8787));
        assert!(!p.any_confirmed_at(URL_8899), "别的端口不算确认");

        // 文件被换成锚点不兼容的版本 ⇒ 确认撤掉，事件照报
        let dup = SRC.replace(
            "if(r?.trim())return r;",
            "if(r?.trim())return r;if(n?.trim())return n;",
        );
        fs::write(&file, &dup).unwrap();
        let again = p.sync_root(&root, URL_8787);
        assert_eq!(again.len(), 1, "文件变了要重处理并报 Incompatible");
        assert!(matches!(again[0].1, Outcome::Incompatible(_)));
        assert!(!p.any_confirmed_at(URL_8787), "补丁态失效必须撤确认");

        let _ = fs::remove_dir_all(&root);
    }

    // ---- 场景 16：稳态下换端口 ⇒ 重新烘焙，确认跟到新端口 ----
    // 旧代码 seen 只看 mtime/size：换端口被稳态跳过，harness 里烘焙的还是旧端口。
    #[test]
    fn sync_rebakes_base_when_port_changes_in_steady_state() {
        let root = sandbox();
        let (_, file) = fake_version(&root, "5.12.3");
        let mut p = ClientPatcher::new();

        p.sync_root(&root, URL_8787);
        assert!(p.sync_root(&root, URL_8787).is_empty(), "同端口稳态不报");

        // 换端口：必须重跑（文件内容会变），确认跟到新端口、旧端口失效
        let rebaked = p.sync_root(&root, URL_8899);
        assert_eq!(rebaked.len(), 1, "换端口必须重新烘焙");
        assert_eq!(rebaked[0].1, Outcome::Patched);
        assert!(fs::read_to_string(&file).unwrap().contains("127.0.0.1:8899"));
        assert!(p.any_confirmed_at(URL_8899));
        assert!(!p.any_confirmed_at(URL_8787), "旧端口确认要撤掉");

        let _ = fs::remove_dir_all(&root);
    }

    // ---- 场景 17：目标文件读不到（目录占位/权限） ⇒ Incompatible，不许静默 Missing ----
    #[test]
    fn unreadable_target_is_incompatible_not_missing() {
        let root = sandbox();
        let dir = harness_dir(&root.join("5.12.3"));
        fs::create_dir_all(dir.join("9835.cjs")).unwrap(); // 用同名目录占位

        let outcome = patch_target(&dir.join("9835.cjs"), URL_8787);
        assert!(
            matches!(outcome, Outcome::Incompatible(_)),
            "读失败必须以 Incompatible 浮出水面，实为 {outcome:?}"
        );

        let _ = fs::remove_dir_all(&root);
    }

    // ---- 场景 12：整机还原按备份驱动，两个版本都回原件、备份清干净 ----
    #[test]
    fn restore_all_puts_every_version_back() {
        let root = sandbox();
        let (_, f1) = fake_version(&root, "5.12.3");
        let (_, f2) = fake_version(&root, "5.13.0");
        patch_target(&f1, URL_8787);
        patch_target(&f2, URL_8899);
        // 没有补丁的版本（无产物）：不参与、不报错
        fs::create_dir_all(root.join("5.14.0")).unwrap();

        assert_eq!(restore_all_in(&root), 2);
        for f in [&f1, &f2] {
            assert_eq!(fs::read_to_string(f).unwrap(), SRC, "必须逐字回到原件");
            assert!(!backup_of(f).exists(), "备份要一并清掉");
        }
        // 再跑一次无事可做
        assert_eq!(restore_all_in(&root), 0);

        let _ = fs::remove_dir_all(&root);
    }

    // ---- 场景 18（本次根因）：从「安装根」同步必须在 versions/<ver> 下找到产物 ----
    // 2026-12-14 dev 版接管 15s 超时：sync 把含 versions 那层的安装根直接喂给
    // sync_root，结果列出 versions/share-target/Assets 当版本，补丁从未落盘。
    #[test]
    fn sync_from_install_root_confirms_real_version_under_versions_dir() {
        let install = sandbox();
        let versions = install.join("versions");
        let (_, file) = fake_version(&versions, "5.13.1");
        let mut p = ClientPatcher::new();

        let out = p.sync_from_install_root(&install, URL_8787);
        assert!(
            out.iter().any(|(_, o)| *o == Outcome::Patched),
            "应给 versions/5.13.1 打补丁，实得：{out:?}"
        );
        assert!(
            p.any_confirmed_at(URL_8787),
            "真实版本必须确认落定，否则 wait_for_takeover 15s 超时回滚"
        );
        assert!(fs::read_to_string(&file).unwrap().contains(MARKER));

        let _ = fs::remove_dir_all(&install);
    }

    // ---- 场景 19：安装根直属目录不是版本，不许当成产物缺失来报 ----
    #[test]
    fn sync_from_install_root_ignores_non_version_dirs_at_install_root() {
        let install = sandbox();
        for d in ["share-target", "Assets"] {
            let h = harness_dir(&install.join(d));
            fs::create_dir_all(&h).unwrap();
            fs::write(h.join("x.cjs"), "var a=1;").unwrap();
        }
        let mut p = ClientPatcher::new();

        let out = p.sync_from_install_root(&install, URL_8787);
        assert!(
            out.is_empty(),
            "安装根直属子目录不是版本，不该报 NoArtifact：{out:?}"
        );
        assert!(!p.any_confirmed_at(URL_8787));

        let _ = fs::remove_dir_all(&install);
    }

    // ---- 场景 20：versions 下只认版本号目录，.stub 不能当成待打版本刷事件 ----
    #[test]
    fn list_versions_skips_stub_and_non_numeric_dirs() {
        let root = sandbox();
        let versions = root.join("versions");
        for d in ["5.13.1", ".5.13.1.stub", "backup", "5.12.3"] {
            fs::create_dir_all(versions.join(d)).unwrap();
        }

        let got: Vec<String> = list_versions(&versions)
            .into_iter()
            .map(|(v, _)| v)
            .collect();
        assert_eq!(
            got,
            vec!["5.13.1", "5.12.3"],
            "只认数字版本号目录，stub/backup 不该混进来：{got:?}"
        );

        let _ = fs::remove_dir_all(&root);
    }

    // ---- 场景 21（本次根因）：从安装根整机还原也要下钻 versions ----
    #[test]
    fn restore_all_from_install_root_restores_under_versions_dir() {
        let install = sandbox();
        let versions = install.join("versions");
        let (_, file) = fake_version(&versions, "5.13.1");
        assert_eq!(patch_target(&file, URL_8787), Outcome::Patched);

        assert_eq!(restore_all_from_install_root(&install), 1);
        assert_eq!(fs::read_to_string(&file).unwrap(), SRC);

        let _ = fs::remove_dir_all(&install);
    }

    // ---- 场景 22：macOS `.app` 布局下钻正确，与 Windows 只在上层路径不同 ----
    #[test]
    fn macos_harness_dir_uses_contents_resources_layout() {
        let app = PathBuf::from("/Applications/WorkBuddy.app");
        let dir = macos_harness_dir(&app);
        assert_eq!(
            dir,
            PathBuf::from("/Applications/WorkBuddy.app/Contents/Resources/app.asar.unpacked/node_modules/@genie/agent-harness/cli/dist-server")
        );
        assert!(app_management_hint().contains("App 管理"));
        assert!(app_management_hint().contains("不会弹授权框"));
    }

    // ---- 场景 23：macOS 目标列表走同一套 sync_targets / 还原逻辑（5.13.2 真实函数体）----
    #[test]
    fn sync_targets_patches_and_restores_macos_bundle() {
        const SRC_5132: &str = r#"resolveModelBaseURL(e){let{envBaseURL:t,modelConfigUrl:r,productEndpoint:o,modelId:n,modelConfig:i,customEndpoint:s}=e;if(r?.trim())return r;let a=this.productManager.getEndpoint()||o;if(s&&(!a||a===s))return`${s}/v2`;if(t&&!(0,ee.GO)()?.overridesEndpoint)return t;throw new w.uJ("none");return this.warnIfEnvEndpointMismatch(a),`${a}/v2`}"#;
        let root = sandbox();
        let app = root.join("WorkBuddy.app");
        let harness = macos_harness_dir(&app);
        fs::create_dir_all(&harness).unwrap();
        let file = harness.join("9835.cjs");
        fs::write(&file, SRC_5132).unwrap();

        let mut p = ClientPatcher::new();
        let targets = vec![("macOS".to_string(), harness.clone())];
        let first = p.sync_targets(targets.clone(), URL_8787);
        assert_eq!(first, vec![("macOS".to_string(), Outcome::Patched)]);
        assert!(p.any_confirmed_at(URL_8787));
        // 已在补丁态的文件再次走 sync_targets（Already）也确认就绪，不要求写盘权限
        let second = p.sync_targets(vec![("macOS".to_string(), harness.clone())], URL_8787);
        assert!(second.is_empty(), "稳态不重复报事件");
        assert!(p.any_confirmed_at(URL_8787));

        assert_eq!(restore_dirs(vec![harness].into_iter()), 1);
        assert_eq!(fs::read_to_string(&file).unwrap(), SRC_5132);

        let _ = fs::remove_dir_all(&root);
    }

    // ---- 接管前 App 管理权限预检：结论归纳纯函数 ----
    #[test]
    fn precheck_all_ok_grants_permission() {
        let f = PathBuf::from("/Applications/WorkBuddy.app/Contents/x.cjs");
        let st = summarize_probe(Some(PathBuf::from("/Applications/WorkBuddy.app")), &[(f, None)], false);
        assert!(st.required && st.granted);
        assert!(!st.adhoc_signed);
        assert!(st.detail.contains("已具备"));
    }

    #[test]
    fn precheck_permission_denied_blocks_with_hint_and_adhoc_note() {
        let f1 = PathBuf::from("/Applications/WorkBuddy.app/Contents/a.cjs");
        let f2 = PathBuf::from("/Applications/WorkBuddy.app/Contents/b.cjs");
        let probes = vec![
            (f1.clone(), None),
            (f2.clone(), Some(std::io::ErrorKind::PermissionDenied)),
        ];
        let st = summarize_probe(None, &probes, true);
        assert!(st.required && !st.granted);
        assert!(st.detail.contains("App 管理"));
        assert!(st.detail.contains("ad-hoc"));
        assert!(st.target.contains("b.cjs"), "target 应指向首个被拒的文件");

        let plain = summarize_probe(None, &probes, false);
        assert!(plain.required && !plain.granted);
        assert!(!plain.detail.contains("ad-hoc"), "非 ad-hoc 签名不应加 ad-hoc 提示");
    }

    #[test]
    fn precheck_non_permission_errors_and_empty_probes_do_not_block() {
        let f = PathBuf::from("/Applications/WorkBuddy.app/Contents/missing.cjs");
        let st = summarize_probe(
            None,
            &[(f, Some(std::io::ErrorKind::NotFound))],
            false,
        );
        assert!(st.granted, "非权限错误（如文件刚好被升级换掉）不冒充权限拦截，交给补丁层报真实原因");

        let empty = summarize_probe(None, &[], false);
        assert!(empty.granted, "无可探测目标时不阻塞开启流程");
    }

    #[test]
    fn permission_denied_error_carries_stable_prefix() {
        let e = permission_denied_error("详情文案");
        assert!(e.starts_with(APP_MANAGEMENT_DENIED));
        assert!(e.contains("详情文案"));
    }
}
