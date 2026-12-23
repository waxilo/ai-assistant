//! 凭证池客户端：把**本机这一批账号**整池托管到 cred-broker，续签仍在本机执行。
//!
//! ## 为什么需要它
//!
//! 官方续签是**单链轮换**：续签返回一个新的 refresh token，服务端按账号只认最新那一条。
//! 几台机器各持同一份 RT 的副本时，谁先续签谁赢，其余副本连旧 AT 一起被踢；而「已用过的
//! refresh token 再次出现」还会被判成凭证泄露，把整条链作废。
//!
//! 所以这里做的事不是「同步凭证」，而是**保证同一时刻只有一台机器在续签**。
//!
//! ## 粒度是「一整池」
//!
//! 一池一个 uuid，闸也按池给。上传 = 新建一池并把本机账号放进去；绑定 = 把别处的 uuid
//! 抄过来。**解绑只摘本机绑定，云端那一池不动**，其他机器不受影响；本机与云端重复的
//! 凭证会从本机移除，只留本机独有的。
//!
//! 上传**只在未绑定时可用**：服务端建池永远是新建，不会覆盖，所以「已绑定再上传」会在
//! 云端留下第二池 —— 本机切到新池、旧池原地不删，两台机器于是各持一把闸，正是
//! 「一池一把闸」要消灭的局面。要重新上传，先解绑。
//! ⚠️ 不要改成「一个账号一份 uuid」：那样两台机器可以各自拿着不同账号的闸、同时提交同一批
//! 账号，于是出现「一半新一半旧」这种**谁也没签错**的错状态。
//!
//! ## 一轮同步（三步握手）
//!
//! ```text
//! POST /lease  抢闸（抢到的人**同时拿到那一刻的整池**，别自己再 GET 一次）
//!        ↓     把池并进本地 → 本机执行需要做的续签
//! PUT  /       提交整池（CAS，版本 +1，顺便归还闸）
//!        ↓ 失败
//! POST /abort  释放闸 + 记一段冷却，让所有机器都停手
//! ```
//!
//! 抢闸带回的池内容**必须**用它去签：本地那份 refresh token 可能早就被别的机器换掉了。
//!
//! ## 落盘只有「池 uuid」
//!
//! 版本号、上次同步时刻、上次错误都是**运行时**才知道的东西，写进文件只会多一份可能与云端
//! 对不上的副本。`broker.json` 里只有一串池 uuid —— 有它就等于绑定了。
//! 旧版的「区域 → uuid」表（`pools`）读进来只认国内版那条；国际版支持 2026-10-16 已整体
//! 移除，国际版那一池的 uuid、以及更早的单一 `pool_uuid`（那是国际版年代的）都直接丢弃。
//!
//! ## 池条目的 key 仍带 `cn:` 前缀
//!
//! 跨机身份锚点形如 `cn:138`。前缀是区域化年代引入的，移除国际版后它已经没有区分作用，
//! 但**不能摘**：云端存量条目全带着它，摘掉等于给每条账号换一个 key —— 所有机器会把
//! 同一份凭证当成新账号再存一份（2026-09-19 重复账号事故的翻版）。相反，**没有前缀的
//! 条目**（裸 key，国际版年代的形态）与 `global:` 前缀的条目一概不采纳、不回写：
//! 它们是另一套部署的凭证，收养了会在本机凭空长出打不通的账号（过滤在
//! [`merge_into`] / [`union_pool`] 两个边界上做）。

use crate::accounts::{self, Account};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

/// 管家地址：cred-broker 的公网入口（共享网关 cloudflared → nginx → 容器:80）。
/// 容器**不在本机** —— 旧常量 `http://127.0.0.1:7003` 预设「容器与桌面端同机」，
/// 这个前提 2026-09-30 被实测推翻：没装 Docker 的机器永远打不通，症状是凭证池
/// 恒显「还没同步过」、过期票没人救。入口公开后 uuid 即一池凭证的完整权限，
/// 服务端只另有 `x-cred-actor` 审计，没有第二道鉴权 —— 别把它当秘密外发。
/// **编译期常量**，不是配置项：改地址 = 改代码 + 重新构建。
pub const BASE: &str = "https://cred-broker.sloan.dpdns.org";

/// 距上次同步超过这么久才会再问一次管家。
///
/// 太短只是白打接口（接管转发是热路径）；太长会让本地继续用别处已经轮换掉的凭证。
/// 注意它只挡「重复的整池同步」，不挡「续签」本身 —— 续签阈值是 48 小时，
/// 两分钟的窗口相对它完全可以忽略。
pub const SYNC_TTL_MS: i64 = 120_000;

/// 本机的「整池同步单飞闸」。
///
/// 为什么光有 [`SYNC_TTL_MS`] 不够：那个节流的形状是「读一次 `last_sync_ms` → 比一下 →
/// 放行」，而判定与真正发出 `POST /lease` 之间隔着好几个 await。同一窗口内并发进来的
/// 调用会**全部通过判定**（读到的都是同一个旧时间戳），于是同一台机器同时打好几个
/// lease，再各自 `PUT` 整池 —— 服务端只认一个 owner，其余白打一趟，最坏还会互相踩 CAS。
/// 而它的调用点全在热路径上：反代每个请求、拉模型清单、签到、刷新。
///
/// 语义按调用方分开：
/// - 自动路径（`force = false`）：**抢不到就跳过**。它本来就是「顺手问一下」，
///   排队只会把反代请求一起拖住；
/// - 手动路径（`force = true`）：**排队等**。用户点了按钮就是要一轮确定的结果，
///   回一句「正在同步，本次跳过」等于骗人。
static SYNC_GATE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const BROKER_FILE: &str = "broker.json";

/// 跨机身份锚点的 key 前缀。见模块头「池条目的 key 仍带 `cn:` 前缀」。
const KEY_PREFIX: &str = "cn:";

// ── 状态 ──────────────────────────────────────────────────────────────────

/// 落盘配置。只有池 uuid 一项 —— 见模块头「落盘只有『池 uuid』」。
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(default)]
pub struct BrokerConfig {
    /// 绑定的池 uuid；缺席 = 未绑定。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pool: Option<String>,
    /// 旧版「区域 → uuid」表：只读不写，`normalized` 里只认国内版那条。
    #[serde(rename = "pools", skip_serializing)]
    legacy_pools: HashMap<String, String>,
    /// 旧版的单一 uuid（国际版年代）：只读不写，`normalized` 里直接丢。
    #[serde(rename = "pool_uuid", skip_serializing)]
    legacy_pool_uuid: Option<String>,
}

impl BrokerConfig {
    /// 旧格式收敛成新格式：国际版年代的单一 `pool_uuid` 直接丢；「区域 → uuid」表里
    /// 只继承国内版那条（国际版那一池随国际版支持一起废弃）。新格式已有值时以新格式为准。
    fn normalized(mut self) -> Self {
        self.legacy_pool_uuid = None;
        if self.pool.is_none() {
            self.pool = self.legacy_pools.remove("cn");
        }
        self.legacy_pools = HashMap::new();
        self
    }
}

/// 只存在于内存的运行时状态（进程重启就重来，不影响正确性）。
#[derive(Default, Clone)]
struct Runtime {
    /// 上次「真的问过管家」的时刻，用于节流
    last_sync_ms: i64,
    /// 上次成功同步的时刻（界面展示「上次同步」）
    last_ok_ms: i64,
    /// 云端那一池的版本号（抢闸 / 提交时得知）
    version: Option<i64>,
    /// 上次失败的原因，成功后清空
    error: Option<String>,
    /// 正在同步（避免界面在长请求里显示「从未同步」）
    syncing: bool,
}

struct State {
    dir: PathBuf,
    cfg: BrokerConfig,
    rt: Runtime,
}

static STATE: OnceLock<Mutex<State>> = OnceLock::new();

/// 进程启动时加载一次。**只在 `lib.rs` 的 setup 里调**。
pub fn init(dir: &Path) {
    let cfg = load_config(dir);
    let _ = STATE.get_or_init(|| {
        Mutex::new(State {
            dir: dir.to_path_buf(),
            cfg,
            rt: Runtime::default(),
        })
    });
}

fn load_config(dir: &Path) -> BrokerConfig {
    let path = dir.join(BROKER_FILE);
    std::fs::read_to_string(&path)
        .ok()
        .and_then(|t| serde_json::from_str::<BrokerConfig>(&t).ok())
        .unwrap_or_default()
        .normalized()
}

/// 把绑定关系（池 uuid）落盘。
///
/// ⚠️ 三个决定都反直觉，改动这块前请先读完：
/// 1. **序列化失败要报错，不能写 `{}`**。旧的 `unwrap_or_else(|_| "{}")` 看着像兜底，
///    实际是把**已有的绑定**覆盖成空：下一轮 `load_config` 读回默认值，本机安静地退回
///    单机运行，而云端那一池还认为这台机器绑着 —— 两台机器各持一把闸。
/// 2. **原子写**（[`crate::accounts::write_atomic`]）：uuid 等于一池凭证的完整权限，
///    半截落盘等于这台机器「没绑过池」。
/// 3. 权限在创建临时文件时就收到 0600，不等 rename 之后补。
fn save_config(dir: &Path, cfg: &BrokerConfig) -> std::io::Result<()> {
    let text = serde_json::to_string_pretty(cfg)
        .map_err(|e| std::io::Error::other(format!("凭证池配置序列化失败：{e}")))?;
    crate::accounts::write_atomic(&dir.join(BROKER_FILE), &text)
}

/// 读一份快照（uuid + 运行时状态），**不持锁跨 await**。
fn snapshot() -> (Option<String>, Runtime) {
    let Some(lock) = STATE.get() else {
        return (None, Runtime::default());
    };
    match lock.lock() {
        Ok(s) => (s.cfg.pool.clone(), s.rt.clone()),
        Err(_) => (None, Runtime::default()),
    }
}

/// 数据目录（`init` 时写入）。解绑要动本机账号，需要它。
fn data_dir() -> Option<PathBuf> {
    let lock = STATE.get()?;
    match lock.lock() {
        Ok(s) => Some(s.dir.clone()),
        Err(_) => None,
    }
}

fn mutate<R>(f: impl FnOnce(&mut State) -> R) -> Option<R> {
    let lock = STATE.get()?;
    match lock.lock() {
        Ok(mut s) => Some(f(&mut s)),
        Err(_) => None,
    }
}

/// 这台机器绑定到某一池了吗？续签路径按它分岔（见 `commands::ensure_fresh_token`）：
/// 绑了池就整池续签，没绑就各账号单机续签。
pub fn bound() -> bool {
    snapshot().0.is_some()
}

fn uuid() -> Option<String> {
    snapshot().0
}

/// 记录 / 清除绑定，并**当场落盘**，返回落盘结果。
///
/// 为什么返回值不能丢（修 4）：绑定只写进内存的话，本次运行看起来一切正常 ——
/// 续签走池、界面显示「已绑定」，可应用一重启 `load_config` 读回默认值，本机安静地
/// 退回单机运行。此时云端那把闸仍认为这台机器绑着，于是另一台机器永远签不动，
/// 而本机又开始单机轮换那些一次性 refresh token。旧写法 `let _ = save_config(..)`
/// 把这条链路唯一的通知机会吞掉了。调用方负责把它说给用户听。
fn set_uuid(uuid: Option<String>) -> Result<(), String> {
    let written = mutate(|s| {
        s.cfg.pool = uuid;
        save_config(&s.dir, &s.cfg)
    });
    match written {
        Some(Ok(())) => Ok(()),
        Some(Err(e)) => Err(format!(
            "绑定状态已在本机生效，但没能写入 {}：{e}（重启后会退回改动前的状态）",
            BROKER_FILE
        )),
        // 内部状态不可用（`init` 没跑或锁中毒）：连内存都改不了，必须报错
        None => Err(format!("凭证池状态不可用，{} 没有改动", BROKER_FILE)),
    }
}

fn note_start() {
    mutate(|s| s.rt.syncing = true);
}

fn note_ok(version: Option<i64>) {
    mutate(|s| {
        s.rt.syncing = false;
        s.rt.error = None;
        if let Some(v) = version {
            s.rt.version = Some(v);
        }
        let now = chrono::Utc::now().timestamp_millis();
        s.rt.last_sync_ms = now;
        s.rt.last_ok_ms = now;
    });
}

fn note_touched() {
    // 被闸拒 / 被节流：也算「问过了」，否则热路径会每一跳都再打一次接口
    mutate(|s| {
        s.rt.syncing = false;
        s.rt.last_sync_ms = chrono::Utc::now().timestamp_millis();
    });
}

fn note_error(message: impl Into<String>) {
    let msg = message.into();
    mutate(|s| {
        s.rt.syncing = false;
        s.rt.error = Some(msg);
        s.rt.last_sync_ms = chrono::Utc::now().timestamp_millis();
    });
}

// ── 发给前端的形状 ────────────────────────────────────────────────────────

/// `inline`：绑定状态。前端只读它，改配置一律走 upload / link / unbind 三个动作。
#[derive(Serialize, Clone, Debug)]
pub struct BrokerStatus {
    pub bound: bool,
    pub uuid: Option<String>,
    pub version: Option<i64>,
    pub last_sync_ms: Option<i64>,
    pub last_ok_ms: Option<i64>,
    pub error: Option<String>,
    pub syncing: bool,
}

pub fn status() -> BrokerStatus {
    let (uuid, rt) = snapshot();
    BrokerStatus {
        bound: uuid.is_some(),
        uuid,
        version: rt.version,
        last_sync_ms: (rt.last_sync_ms > 0).then_some(rt.last_sync_ms),
        last_ok_ms: (rt.last_ok_ms > 0).then_some(rt.last_ok_ms),
        error: rt.error,
        syncing: rt.syncing,
    }
}

/// 上传 / 绑定的结果：**uuid 是唯一要展示给用户复制的东西**
#[derive(Serialize, Clone, Debug)]
pub struct PoolOp {
    pub uuid: String,
    pub account_count: usize,
    pub merged: usize,
    pub message: String,
}

/// 一轮同步的结论（给界面提示用）
#[derive(Serialize, Clone, Debug)]
pub struct SyncReport {
    pub changed: bool,
    pub deferred: bool,
    pub merged: usize,
    pub refreshed: usize,
    pub failed: usize,
    /// 失败里**重试也没用**的个数（refresh token 已死，只能重新登录）。
    ///
    /// 单独计数是为了不把它们算进 [`failed`](SyncReport::failed)：`failed > 0` 会触发
    /// `/abort` 让**所有机器**一起冷却，一个已经换不出票的账号因此能把整池里
    /// 那些还能救的账号一起拖到过期。
    #[serde(default)]
    pub blocked: usize,
    pub version: Option<i64>,
    pub message: String,
}

// ── 条目 ──────────────────────────────────────────────────────────────────

/// 池里的一条账号凭证。字段名与 `Account` **故意不同**（`access_token` vs `token`）：
/// 这一层是跨机器的数据契约，不该随本地落盘模型改名而变。
///
/// 这里曾有 `region` 字段（条目属于哪套部署）：国际版移除后它失去意义，**从结构上删掉**。
/// 云端存量条目带着这个键，serde 读入时直接忽略；新条目不再写出它。
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(default)]
pub struct PoolItem {
    /// 跨机身份锚点（`cn:` 前缀 + 手机号 → 昵称 → 本地 id）
    pub key: String,
    pub name: String,
    pub phone: String,
    /// **展示用的身份标识**，纯携带：和 `phone` 一样**不进 key、不参与认人**
    /// （锚点见 [`item_key_of`]）。有了它，别的机器收养这条账号时当场就显示得出邮箱，
    /// 不必自己再打一次 `/api/v1/userinfo`。老云端数据没有这个字段 → 落成空串。
    pub email: String,
    pub access_token: String,
    pub refresh_token: String,
    pub expires_at: Option<i64>,
    pub rt_expires_at: Option<i64>,
    pub updated_at: Option<i64>,
    /// 这张云端 token 被任一客户端用出 HTTP 401 的时刻（毫秒）。非空 = 不可用：
    /// 本机不再采纳它；同一张票的提交不能洗白标记，token 不同的新凭证可以覆盖。
    pub invalidated_at: Option<i64>,
}

/// 跨机认人的锚点：**`cn:` 前缀 +（手机号 → 昵称 → 本地 id）**。
///
/// 身份那三段的选择理由：手机号最稳（token 会轮换、昵称会改、本地 id 每台机器
/// 都不一样），所以排第一。
pub fn item_key_of(account: &Account) -> String {
    format!("{KEY_PREFIX}{}", item_identity_of(account))
}

/// key 里「人」的那一段（不含前缀）。
fn item_identity_of(account: &Account) -> String {
    if let Some(p) = account.phone.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        return p.to_string();
    }
    if !account.name.trim().is_empty() {
        return account.name.trim().to_string();
    }
    account.id.clone()
}

/// 这条 key 是本应用认的形态吗（[`KEY_PREFIX`] 前缀）？
///
/// 裸 key（国际版年代）与 `global:` 前缀（国际版条目）都**不是** —— 采纳它们等于
/// 在本机凭空长出另一套部署的账号。merge_into / union_pool 两个边界都靠它过滤。
fn key_is_cn(key: &str) -> bool {
    key.trim().starts_with(KEY_PREFIX)
}

/// 去掉前缀，取回「人」那一段 —— 给「池里没带名字时用 key 生成账号名」用。
/// 直接用整条 key 会生成 `账号-cn:` 这种把前缀也当成人名的名字。
fn key_identity(key: &str) -> &str {
    let k = key.trim();
    k.strip_prefix(KEY_PREFIX).unwrap_or(k)
}

pub fn to_item(account: &Account) -> PoolItem {
    PoolItem {
        key: item_key_of(account),
        name: account.name.clone(),
        phone: account.phone.clone().unwrap_or_default(),
        email: account.email.clone().unwrap_or_default(),
        access_token: account.token.clone(),
        refresh_token: account.refresh_token.clone().unwrap_or_default(),
        expires_at: account.expires_at,
        rt_expires_at: account.rt_expires_at,
        updated_at: Some(chrono::Utc::now().timestamp_millis()),
        invalidated_at: account.invalidated_at,
    }
}

/// 池里的一条 → 本机新账号（本地还没有这个 key 时用）。
/// **只对 [`key_is_cn`] 成立的条目调用**：调用方（[`merge_into`]）已过滤。
pub fn account_from_item(item: &PoolItem) -> Account {
    let name = if item.name.trim().is_empty() {
        // 名字取自 key 的**身份段**（见 `key_identity`）：整条 key 带了前缀，
        // 直接截前 6 个字符会得到 `账号-cn:` 这种把前缀当人名的名字。
        format!("账号-{}", &key_identity(&item.key).chars().take(6).collect::<String>())
    } else {
        item.name.clone()
    };
    Account {
        id: uuid::Uuid::new_v4().to_string(),
        name,
        phone: Some(item.phone.clone()).filter(|s| !s.trim().is_empty()),
        // 池里带着就带上；老条目那条是空串 → `None`，留给刷新时的
        // `fill_identity_if_missing` 就地补回来。
        email: Some(item.email.clone()).filter(|s| !s.trim().is_empty()),
        token: item.access_token.clone(),
        refresh_token: Some(item.refresh_token.clone()).filter(|s| !s.trim().is_empty()),
        expires_at: item.expires_at,
        rt_expires_at: item.rt_expires_at,
        created_at: chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string(),
        last: None,
        checked_today: None,
        cosy_uid: None,
        invalidated_at: item.invalidated_at,
        renew_blocked_until: None,
    }
}

/// 池里那条是否**严格新于**本机这一条 —— [`adopt`] 用的判据（云端 → 本地方向）。
///
/// 两个方向必须共用同一套新序判据（这里是对称的两条：[`cloud_is_newer`] / [`local_is_newer`]）：
/// 各写一套就会出现「A 看 B 更新、B 看 A 也更新」，两台机器每轮同步都改一次整池版本、永不收敛。
///
/// 「读不出到期」不等于「更旧」：一侧读得出、另一侧读不出时，读得出的算新；
/// 两侧都读不出就**谁也不许盖谁**，来历不明的不算更新。
fn cloud_is_newer(item: &PoolItem, account: &Account) -> bool {
    match (item.expires_at, account.expires_at) {
        (Some(p), Some(l)) => p > l,
        (Some(_), None) => true,
        _ => false,
    }
}

/// 本机这一条是否**严格新于**池里那一份 —— [`cloud_is_newer`] 的反方向，供本地 → 云端回写用。
fn local_is_newer(account: &Account, item: &PoolItem) -> bool {
    match (account.expires_at, item.expires_at) {
        (Some(l), Some(p)) => l > p,
        (Some(_), None) => true,
        _ => false,
    }
}

/// 本机这一条现在还能用吗？不可用 = 判死、续签链已过期，或没有续签链又已过期。
/// 「不知道」不算不可用（到期读不出来时宁可当它有效）。
fn account_usable(account: &Account, now: i64) -> bool {
    if account.token.trim().is_empty() || account.invalidated_at.is_some() {
        return false;
    }
    let has_rt = account
        .refresh_token
        .as_deref()
        .map(str::trim)
        .is_some_and(|s| !s.is_empty());
    if has_rt {
        return !crate::refresh::rt_is_expired(account.rt_expires_at, now);
    }
    account.expires_at.map(|e| e > now).unwrap_or(true)
}

/// 池里那一条现在还能用吗？判据与 [`account_usable`] 对称（含 `invalidated_at` 判死标记）。
fn item_usable(item: &PoolItem, now: i64) -> bool {
    if item.access_token.trim().is_empty() || item.invalidated_at.is_some() {
        return false;
    }
    if !item.refresh_token.trim().is_empty() {
        return !crate::refresh::rt_is_expired(item.rt_expires_at, now);
    }
    item.expires_at.map(|e| e > now).unwrap_or(true)
}

/// 这张本地票**允许回写**云端吗（sync ④ 的守卫）。
///
/// 已被官方接口判死（`invalidated_at` 有值）的票绝不进池：`expires_at` 比较分不清
/// 「更新的轮换」和「到期时间声明得更晚、但已被吊销的死票」，放行会把死票盖在活票上、
/// 污染所有绑池机器（2026-10-08 事故里最危险的一半）。
fn write_back_allowed(account: &Account) -> bool {
    account.invalidated_at.is_none()
}

/// 本地 → 云端：本机这份该不该覆盖池里那条（sync ④ 的判据）？
///
/// - 本机不可用（判死 / 续签链过期等）⇒ 绝不回写（死票会把所有绑池机器一起污染）；
/// - 云端那条已被 401 判死：**只有不同 token 的可用本地票能覆盖它**（同一张票不能洗白）；
/// - 云端那条不可用（判死 / 续签链过期 / 无链又过期）而本地可用 ⇒ 直接覆盖（救场不设新旧闸）；
/// - 两边都可用 ⇒ 沿用 [`local_is_newer`]（只有严格更新才回写，防旧副本把新票盖回去）。
fn should_upload_pool_copy(account: &Account, item: &PoolItem, now: i64) -> bool {
    if !write_back_allowed(account) || !account_usable(account, now) {
        return false;
    }
    if item.invalidated_at.is_some() {
        return !same_pool_token(account, item);
    }
    if !item_usable(item, now) {
        return true;
    }
    local_is_newer(account, item)
}

/// 把池里那一条采纳到本地账号上。返回是否真的改动了。
///
/// 判据有两层：
///
/// 1. **失效抢救**（最高优先级）：本机这张票已被官方接口判死（`invalidated_at` 有值，
///    见 `checkin::apply_liveness`），而池里那份与本地不同 → **无条件换血**。
///    这是 2026-10-08「本地死票锁死」事故的主修：`expires_at` 比较分不清「更新的轮换」
///    和「到期时间声明得更晚、但已被吊销的死票」，死票会永远挡住池里的活票。
///    池里若是同一张死票，换血无意义，照旧走续签。
/// 2. 常规新序：**`expires_at` 更晚**。续签之后 access token 的有效期必然往后推，
///    所以「更晚」等价于「更新的一次轮换」。反过来（池里那条更旧）绝不能覆盖 ——
///    那正是「先到的旧副本把新凭证盖回去」的来源。
///
/// 不满足「更新」时仍会补本地缺的字段（老账号没有 refresh token、没有手机号），
/// 因为那是从「不知道」变成「知道」，不存在覆盖新值的风险。
pub fn adopt(account: &mut Account, item: &PoolItem) -> bool {
    // 云端这条已被 401 判死：不采纳、不补字段（同 token 的提交不能把它洗白；
    // 不同 token 的活票靠回写方向覆盖它）。本机同票账号的标死由 [`merge_into`] 同步。
    if item.invalidated_at.is_some() {
        return false;
    }
    let has_token = !item.access_token.trim().is_empty() || !item.refresh_token.trim().is_empty();
    if !has_token {
        // 空 / 纯空白 token 一律忽略：采纳它等于把账号弄成登录不上
        return false;
    }
    let differs = item.access_token.trim() != account.token
        || (!item.refresh_token.trim().is_empty()
            && item.refresh_token.trim() != account.refresh_token.as_deref().unwrap_or("").trim());
    let newer = (account.invalidated_at.is_some() && differs) || cloud_is_newer(item, account);
    if !newer {
        let mut touched = false;
        if account.refresh_token.is_none() && !item.refresh_token.trim().is_empty() {
            account.refresh_token = Some(item.refresh_token.clone());
            touched = true;
        }
        // 「补空字段」也算改动：从「不知道」变成「知道」是信息增加，不是覆盖。
        // 但两侧都是 `None` 时**不算** —— 那只是把 `None` 赋给 `None`，
        // 报成改动会让调用方平白多落一次盘，同步提示里也多报一个「并入 N 个」。
        if account.expires_at.is_none() && item.expires_at.is_some() {
            account.expires_at = item.expires_at;
            touched = true;
        }
        if account.rt_expires_at.is_none() && item.rt_expires_at.is_some() {
            account.rt_expires_at = item.rt_expires_at;
            touched = true;
        }
        if account.phone.is_none() && !item.phone.trim().is_empty() {
            account.phone = Some(item.phone.clone());
            touched = true;
        }
        if account.email.is_none() && !item.email.trim().is_empty() {
            account.email = Some(item.email.clone());
            touched = true;
        }
        return touched;
    }
    if !item.access_token.trim().is_empty() {
        account.token = item.access_token.clone();
    }
    if !item.refresh_token.trim().is_empty() {
        account.refresh_token = Some(item.refresh_token.clone());
    }
    account.expires_at = item.expires_at.or(account.expires_at);
    account.rt_expires_at = item.rt_expires_at.or(account.rt_expires_at);
    // 新票在手：本机的活性/冷却标记一并清掉 —— 换血本身就是对死锁的解除
    account.invalidated_at = None;
    account.renew_blocked_until = None;
    if account.phone.is_none() && !item.phone.trim().is_empty() {
        account.phone = Some(item.phone.clone());
    }
    if account.email.is_none() && !item.email.trim().is_empty() {
        account.email = Some(item.email.clone());
    }
    if account.name.trim().is_empty() && !item.name.trim().is_empty() {
        account.name = item.name.clone();
    }
    true
}

/// 这一条池条目与这个本机账号**是不是同一份凭证**？
///
/// 这是跨机认人的**兜底锚点**，也是唯一不会漂移的那个：key 由「前缀 + 人」拼成，
/// 而「人」的第一顺位是手机号 —— 手机号是**后来才补上**的（`fill_identity_if_missing`），
/// 昵称也可能被用户改掉，于是同一个账号的 key 会变；变的那一刻，池里按旧 key
/// 存着的那条就再也认不出本机账号了。token 不会：它就是这份凭证本身。
///
/// 判据是 access token 或 refresh token **任一相等**：续签只会轮换其中一对，
/// 而池里那条必然是「某台机器当时手里的那一对」，两对里总有一半对得上。
fn same_credential(item: &PoolItem, account: &Account) -> bool {
    let it_at = item.access_token.trim();
    let it_rt = item.refresh_token.trim();
    (!it_at.is_empty() && it_at == account.token.trim())
        || (!it_rt.is_empty() && account.refresh_token.as_deref().map(str::trim) == Some(it_rt))
}

/// 本机账号与池里那条是不是**同一张票**（access_token 优先，空时退回 refresh_token）。
///
/// 用于「已判死的云端 token 不能被同一张票洗白」与「不同 token 可以覆盖它」的判据；
/// 不能拿「同一个账号」当判据：同一账号换过票后 token 本身就变了。
fn same_pool_token(account: &Account, item: &PoolItem) -> bool {
    let at = item.access_token.trim();
    if !at.is_empty() {
        return at == account.token.trim();
    }
    let rt = item.refresh_token.trim();
    !rt.is_empty() && account.refresh_token.as_deref().map(str::trim) == Some(rt)
}

/// 本机这个账号「认领」这一条池条目吗？—— 合并与并集**共用同一条判据**。
///
/// 两级：① 同人（key 相等，续签后 token 变了也认得出）；② 同一份凭证
/// （token 相等，手机号后补导致 key 漂移时靠它兜住）。缺任一级都会漏，
/// 而漏掉的后果就是**凭空多出一个账号**（2026-09-19 的重复账号事故）。
fn claims(account: &Account, item: &PoolItem) -> bool {
    item_key_of(account) == item.key.trim() || same_credential(item, account)
}

/// 把池里那份并进本机账号：**并集** —— 本地独有的账号一个都不删。
/// 返回改动的条目数。
///
/// **只采纳 `cn:` 前缀的条目**（[`key_is_cn`]）：池是跨机的共享存储，里面可能还残留着
/// 国际版年代的条目（裸 key / `global:` 前缀），采纳它们会在本机凭空长出打不通的账号。
pub fn merge_into(accounts: &mut Vec<Account>, items: &[PoolItem]) -> usize {
    let mut changed = 0;
    for item in items {
        if item.key.trim().is_empty() || !key_is_cn(&item.key) {
            continue;
        }
        // 云端已判死：同 token 的本机账号一并标死（别继续拿死票打 401）；
        // 不同 token 的活票不标，留给回写方向覆盖云端那条；也不为死条目建新账号。
        if item.invalidated_at.is_some() {
            if let Some(a) = accounts.iter_mut().find(|a| claims(a, item)) {
                if same_pool_token(a, item) && a.invalidated_at.is_none() {
                    a.invalidated_at = item.invalidated_at;
                    changed += 1;
                }
            }
            continue;
        }
        let hit = accounts
            .iter()
            .position(|a| claims(a, item));
        match hit {
            Some(i) => {
                if adopt(&mut accounts[i], item) {
                    changed += 1;
                }
            }
            None => {
                accounts.push(account_from_item(item));
                changed += 1;
            }
        }
    }
    changed
}

/// 提交给管家的整池内容 = **云端那份 ∪ 本机独有的账号**，外加两条清洗：
/// **「同一份凭证、却挂着另一个 key」的副本要被丢掉**；非 `cn:` 前缀的条目也丢掉
/// （见 [`merge_into`]，两条清洗都会让云端池在几轮同步后自然干净）。
///
/// 上一版只有前半句，于是池里那些副本一条也掉不了：身份锚点漂移（手机号后补、昵称被改）
/// 会让同一个凭证在池里占上好几格，而每一格都会在别的机器上被当成**新账号收养**一次
/// —— 每同步一次就多一个重复账号（2026-09-19 的事故）。
///
/// 只丢「key 也对不上」的那种：同 key 的那条按既有契约**保留闸带回来的那份** ——
/// 闸里是云端的最新轮换，本机那份可能早在别处被换掉了，真正要覆盖时由续签循环写回。
/// 判据见 [`same_credential`]，与 [`merge_into`] 认人用的是同一套。
pub fn union_pool(cloud: &[PoolItem], local: &[Account]) -> Vec<PoolItem> {
    let mut pool: Vec<PoolItem> = cloud
        .iter()
        .filter(|i| key_is_cn(&i.key) && !is_drifted_duplicate(i, local))
        .cloned()
        .collect();
    for acct in local {
        let key = item_key_of(acct);
        if key.trim().is_empty() {
            continue;
        }
        // 同 key / 同一份凭证已经在池里：保留闸带回来的那一份，只把本机的判死标记带上去
        // （热路径上报失败时的兜底）；本机两个账号算出同一个 key 时也只提交一条。
        if let Some(slot) = pool.iter_mut().find(|i| claims(acct, i)) {
            if same_pool_token(acct, slot) && slot.invalidated_at.is_none() {
                if let Some(dead_at) = acct.invalidated_at {
                    slot.invalidated_at = Some(dead_at);
                }
            }
            continue;
        }
        // 死票不进池：本机不可用的账号不新增云端条目（同一张死票只能标记已有条目）。
        if write_back_allowed(acct) && !acct.token.trim().is_empty() {
            pool.push(to_item(acct));
        }
    }
    pool
}

/// 这条池条目是不是「同一份凭证、却挂着另一个 key」的副本？
///
/// 只有这种才从池里丢掉。它**永远不会**再被本机认出来（本机的 key 已经漂走了），
/// 留着就等着下一台机器把它收养成新账号。
fn is_drifted_duplicate(item: &PoolItem, local: &[Account]) -> bool {
    local
        .iter()
        .any(|a| item_key_of(a) != item.key.trim() && same_credential(item, a))
}

// ── HTTP ──────────────────────────────────────────────────────────────────

/// 失败的三态。**必须分开**，否则「池被删」会被当成「网络抖动」，
/// 而前者要求用户重新绑定、后者只要求保持本地凭证继续用。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailKind {
    /// 打不通 / 超时 / 5xx：保持本地凭证继续用，不打扰用户
    Unreachable,
    /// 池不存在（404 gone）：池在别处被解绑了，
    /// **必须清掉本地 uuid** 并让用户重新上传或绑定
    Gone,
    /// 请求被明确拒绝（其它 4xx）：多半是版本对不上，属于要修的错
    Denied,
}

fn classify(status: u16, body: &str) -> Option<FailKind> {
    if (200..300).contains(&status) {
        return None;
    }
    if status == 404 && body.contains("gone") {
        return Some(FailKind::Gone);
    }
    if status >= 500 {
        return Some(FailKind::Unreachable);
    }
    Some(FailKind::Denied)
}

/// 管家的出站客户端：**全进程复用一份**，并且强制直连。
///
/// - 复用：原来是每次 [`request`] 都新建一个，而调用点在热路径上（反代每个请求都可能
///   顺带同步一轮）。每次新建 = 新连接池 + 重新 TLS 握手 + 重跑一遍代理/DNS 判定，
///   而 `reqwest::Client` 内部就是 Arc，clone 出去比新建便宜得多。
/// - 直连：`reqwest` 默认跟随 `HTTP_PROXY` / `HTTPS_PROXY`，于是「管家到底走哪条路」
///   取决于进程启动时继承了什么环境变量 —— 同一个版本在两台机器上行为不同，而这种差别
///   在日志里看不出来。管家是自托管 + cloudflared 的公网入口，本来就不需要中间还有一棒，
///   所以与 [`crate::http::api_client_direct`] 一样明确直连。
///
///   ⚠️ **它治的不是 `530 / error code 1033`**：2026-10-21 实测同一个域名直连与走代理
///   返回完全相同的 530（`error code: 1033`），那是 cloudflared 隧道/源站那侧不可达。
///   这里只是把「出口」这个变量从排查里去掉，别指望改它能修好 530。
///   代价也要说清：如果哪天必须经代理访问管家，得改这一行 —— 环境变量在这里不生效。
fn client() -> Result<reqwest::Client, String> {
    static CLIENT: OnceLock<Result<reqwest::Client, String>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .timeout(crate::http::TIMEOUT)
                .user_agent(format!("{}-broker", crate::http::UA))
                .no_proxy()
                .build()
                .map_err(|e| format!("初始化 HTTP 客户端失败：{e}"))
        })
        .clone()
}

/// 这台机器的标识。**只进服务端的审计日志，不参与任何判断** ——
/// 所以它是什么名字都不影响正确性，拿不到就用 hostname 兜底。
fn actor() -> String {
    static ACTOR: OnceLock<String> = OnceLock::new();
    ACTOR
        .get_or_init(|| {
            for key in ["HOSTNAME", "COMPUTERNAME"] {
                if let Ok(v) = std::env::var(key) {
                    let v = v.trim();
                    if !v.is_empty() {
                        return v.to_string();
                    }
                }
            }
            if let Ok(o) = crate::proc::cmd("hostname").output() {
                let s = String::from_utf8_lossy(&o.stdout).trim().to_string();
                if !s.is_empty() {
                    return s;
                }
            }
            "unknown".to_string()
        })
        .clone()
}

async fn request(
    method: reqwest::Method,
    path: &str,
    body: Option<serde_json::Value>,
) -> Result<serde_json::Value, (FailKind, String)> {
    let c = client().map_err(|e| (FailKind::Unreachable, e))?;
    let url = format!("{BASE}{path}");
    let mut req = c.request(method, &url).header("x-cred-actor", actor());
    if let Some(b) = body {
        req = req.json(&b);
    }
    let resp = req
        .send()
        .await
        .map_err(|e| (FailKind::Unreachable, format!("连接凭证管家失败：{e}")))?;
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    if let Some(kind) = classify(status, &text) {
        let detail = serde_json::from_str::<serde_json::Value>(&text)
            .ok()
            .and_then(|v| {
                v.get("message")
                    .or_else(|| v.get("error"))
                    .and_then(|x| x.as_str())
                    .map(str::to_string)
            })
            .unwrap_or_else(|| text.chars().take(120).collect());
        return Err((kind, format!("凭证管家返回 HTTP {status}：{detail}")));
    }
    serde_json::from_str::<serde_json::Value>(&text)
        .map_err(|_| (FailKind::Denied, "凭证管家返回的不是 JSON".to_string()))
}

/// 任一客户端拿云端 token 打官方接口收到 HTTP 401 后，向管家上报这张票判死。
///
/// 尽力而为：未绑定 / 打不通都只落一条日志，**不影响调用方**（调用方已经看到 401）。
/// 按 `access_token` 精确匹配 —— 池里这张票的 key 可能因手机号补齐 / 改号漂移，
/// 不能拿 key 当锚点；云端已换成新票时服务端匹配 0 条、不动任何东西。
pub async fn report_invalid_token(token: &str) {
    let token = token.trim();
    if token.is_empty() {
        return;
    }
    let Some(uuid) = uuid() else {
        return;
    };
    if let Err((_, msg)) = request(
        reqwest::Method::POST,
        &format!("/v1/pool/{uuid}/invalidate"),
        Some(serde_json::json!({ "access_token": token })),
    )
    .await
    {
        if let Some(dir) = data_dir() {
            crate::scheduler::log_event(
                &dir,
                &format!("上报云端 token 判死失败（本机已标死，下轮整池同步会把标记带上去）：{msg}"),
            );
        }
    }
}

/// 异步上报判死（未绑定直接跳过，连任务都不起）。给同步上下文 / 热路径调用。
pub(crate) fn report_invalid_token_bg(token: &str) {
    let token = token.trim().to_string();
    if token.is_empty() || uuid().is_none() {
        return;
    }
    tauri::async_runtime::spawn(async move {
        report_invalid_token(&token).await;
    });
}

/// 官方接口用这张 token 收到 HTTP 401：
/// ① 本机所有持有这张票的账号立刻记 `invalidated_at` 并落盘（下次选号 / 续签不再用它）；
/// ② 异步上报云端（其它绑池机器下一轮同步就能看到判死标记）。
///
/// 反代等**没有在改本地账号列表**的 401 路径走这里；
/// 已经在改账号（如 `checkin::apply_liveness`）的路径只调 [`report_invalid_token_bg`]，
/// 避免在别人的读写窗口里再 load/save 一次账号文件。
pub fn note_token_rejected(dir: &Path, token: &str) {
    let token = token.trim();
    if token.is_empty() {
        return;
    }
    let mut accounts = crate::accounts::load_accounts(dir);
    let now = chrono::Utc::now().timestamp_millis();
    let mut changed = false;
    for a in accounts.iter_mut() {
        if a.token.trim() == token && a.invalidated_at.is_none() {
            a.invalidated_at = Some(now);
            changed = true;
        }
    }
    if changed {
        if let Err(e) = crate::accounts::save_accounts(dir, &accounts) {
            crate::scheduler::log_event(
                dir,
                &format!("token 判死落盘失败（本轮仍会按 401 标记，下轮同步会重判）：{e}"),
            );
        }
    }
    report_invalid_token_bg(token);
}

#[derive(Deserialize, Debug)]
struct LeaseResp {
    #[serde(default)]
    granted: bool,
    #[serde(default)]
    items: Vec<PoolItem>,
    #[serde(default)]
    version: i64,
    #[serde(default)]
    retry_after: i64,
    #[serde(default)]
    lease_owner: Option<String>,
}

#[derive(Deserialize, Debug)]
struct CreateResp {
    uuid: String,
    #[serde(default)]
    version: i64,
}

#[derive(Deserialize, Debug)]
struct VersionResp {
    #[serde(default)]
    version: i64,
}

/// 把 `(FailKind, msg)` 变成给用户看的一句话。`Gone` 额外清掉本地 uuid。
fn on_failure(kind: FailKind, message: String) -> String {
    match kind {
        FailKind::Gone => {
            // 这里连「摘干净」都不保证：落盘失败时磁盘上仍留着那串已经不存在的 uuid，
            // 重启后会再绑一次、再吃一次 Gone。不致命（自愈），但得让人看见。
            let note = set_uuid(None).err().unwrap_or_default();
            format!(
                "云端那一池已经不存在了（可能已被清理），本机已退回单机运行，请重新上传或绑定。{note}"
            )
        }
        FailKind::Unreachable => format!("{message}（本次继续用本机凭证）"),
        FailKind::Denied => message,
    }
}

// ── 动作 ──────────────────────────────────────────────────────────────────

/// 已绑定就不许再建新池。
///
/// 规则单独拎成纯函数，是为了能直接钉住它 —— 真实 `upload` 会打接口，
/// 而这条规则必须在**发出任何请求之前**生效。
fn upload_guard(already_bound: bool) -> Result<(), String> {
    if already_bound {
        return Err(
            "已经绑定了云端凭证池。要重新上传，请先解绑（解绑只摘本机绑定，云端那一池保留）。"
                .to_string(),
        );
    }
    Ok(())
}

/// 把本机的账号整体上传：管家颁发一串 uuid 并当场绑定。
///
/// ⚠️ **已绑定时直接拒绝**（见 [`upload_guard`]）：服务端建池永远是新建、不会覆盖，
/// 放行一次就会在云端留下第二池，让两台机器各持一把闸。
pub async fn upload(dir: &Path) -> Result<PoolOp, String> {
    upload_guard(bound())?;
    let items: Vec<PoolItem> = accounts::load_accounts(dir).iter().map(to_item).collect();
    if items.is_empty() {
        return Err("还没有账号，先「登录新账号」或「导入本机账号」".to_string());
    }
    let v = request(
        reqwest::Method::POST,
        "/v1/pool",
        Some(serde_json::json!({ "items": items })),
    )
    .await
    .map_err(|(k, m)| on_failure(k, m))?;
    let created: CreateResp = serde_json::from_value(v)
        .map_err(|e| format!("凭证管家返回的建池结果看不懂：{e}"))?;

    // 建池已经成功、绑定也写进内存了，所以这里**不失败**（失败就把云端那池退回未绑定？
    // 更糟：云端有池、本机不知道）。但必须把「这份绑定不一定留得住」写进提示 ——
    // 见 [`set_uuid`]：没落盘成功的话，重启后本机安静地退回单机，而云端那把闸还占着。
    let bind_note = set_uuid(Some(created.uuid.clone()))
        .err()
        .unwrap_or_default();
    mutate(|s| {
        s.rt.version = Some(created.version);
        s.rt.error = None;
    });
    note_ok(Some(created.version));

    Ok(PoolOp {
        uuid: created.uuid,
        account_count: items.len(),
        merged: 0,
        message: append_note(
            format!("已把本机的 {} 个账号放上云端", items.len()),
            bind_note,
        ),
    })
}

/// 绑定别处复制过来的 uuid：先验证这一池真的存在，再并进本地。
///
/// 先验证是必要的防呆：把一串打不通的 uuid 写进本地配置，之后每次同步都失败，
/// 而用户以为已经绑好了。
pub async fn link(dir: &Path, raw_uuid: &str) -> Result<PoolOp, String> {
    let uuid = raw_uuid.trim();
    if uuid.is_empty() {
        return Err("请先粘贴云端凭证池的 uuid".to_string());
    }
    // ⚠️ **不要复用 `on_failure`**：`Gone` 分支里有 `set_uuid(None)`，而这里本机可能
    // 正绑在**另一池**上（用户就是想换过去）。抄错几位 uuid 就把正在用的绑定清掉，
    // 等于把一次打错字升级成一次服务中断。绑定失败就原样失败，本地绑定一动不动。
    let v = match request(reqwest::Method::GET, &format!("/v1/pool/{uuid}"), None).await {
        Ok(v) => v,
        Err((FailKind::Gone, _)) => {
            return Err(
                "云端没有这一池：uuid 可能抄错了，或者它已不存在。\
                 本机的绑定没有变动。"
                    .to_string(),
            )
        }
        Err((_, m)) => return Err(format!("绑定失败，本机的绑定没有变动：{m}")),
    };
    let items: Vec<PoolItem> = v
        .get("items")
        .cloned()
        .and_then(|x| serde_json::from_value(x).ok())
        .unwrap_or_default();
    let version = v.get("version").and_then(|x| x.as_i64());

    // 同 `upload`：本次运行确实绑上了，不该谎报失败；但「能不能留住」必须说清楚。
    let bind_note = set_uuid(Some(uuid.to_string()))
        .err()
        .unwrap_or_default();
    mutate(|s| {
        s.rt.version = version;
        s.rt.error = None;
        s.rt.last_sync_ms = 0; // 下一次调用立刻做一轮完整同步
    });

    let mut accounts = accounts::load_accounts(dir);
    let merged = merge_into(&mut accounts, &items);
    accounts::save_accounts(dir, &accounts).map_err(|e| e.to_string())?;

    // 绑定后立刻整池同步一轮：把「本地独有的账号」也推上云（并集才是这一池的真相）。
    // 失败不影响绑定本身 —— 已经绑上了，下一跳还会再试。
    let sync_note = match sync(dir, true).await {
        Ok(r) => r.message,
        Err(e) => format!("已绑定，但首次同步未完成：{e}"),
    };

    Ok(PoolOp {
        uuid: uuid.to_string(),
        account_count: items.len(),
        merged,
        message: append_note(sync_note, bind_note),
    })
}

/// 把一条「本次操作没能持久化」这类补充说明拼到主提示后面；空串就原样返回。
///
/// 之所以要有这一小段：三处绑定动作（[`upload`] / [`link`] / [`unbind`]）都得在
/// **成功**的提示里带上落盘失败的风险，而「成功了，但……」这句话不能各写一遍口径。
fn append_note(main: String, note: String) -> String {
    if note.trim().is_empty() {
        return main;
    }
    format!("{main}｜{note}")
}

/// 解绑：**只摘掉本地 uuid，云端那一池不动**。
///
/// 同时把本机与云端重复的账号（token）从本地移除 —— 凭证已托管在云端，本机不再持有副本，
/// 免得解绑后本机单机续签把云端那条链轮换掉；本机独有的账号（云端没有的）原样保留。
///
/// 云端那一池还在时，必须先拿到池内容才知道哪些是重复的：拿不到（网络不可达 / 被拒绝）
/// 就返回 Err 且**保留本地绑定** —— 静默只摘 uuid，会让本机继续持有一批与云端相同的凭证，
/// 而用户以为自己已经解绑了。`gone`（池已不存在）例外：云端都没了，本机没有「与云端
/// 相同」的东西，全部保留、照常解绑。
pub async fn unbind() -> Result<BrokerStatus, String> {
    let Some(uuid) = uuid() else {
        return Ok(status());
    };
    let cloud: Vec<PoolItem> = match request(reqwest::Method::GET, &format!("/v1/pool/{uuid}"), None).await {
        Ok(v) => v
            .get("items")
            .cloned()
            .and_then(|x| serde_json::from_value(x).ok())
            .unwrap_or_default(),
        // 池早就不在了：本机没有「与云端相同」的凭证，全部保留、照常解绑
        Err((FailKind::Gone, _)) => Vec::new(),
        Err((_, m)) => {
            return Err(format!("没拿到云端那一池，本机绑定保持不变：{m}"));
        }
    };
    let dir = data_dir().ok_or_else(|| "凭证池状态未初始化".to_string())?;

    // 本机的 key 恒带 `cn:` 前缀，所以云端那些非 cn 条目天然匹配不上，不会被当成「重复」删掉
    let cloud_keys: HashSet<String> = cloud
        .iter()
        .map(|i| i.key.trim().to_string())
        .filter(|k| !k.is_empty())
        .collect();
    let mut accounts = accounts::load_accounts(&dir);
    let before = accounts.len();
    accounts.retain(|a| !cloud_keys.contains(&item_key_of(a)));
    if accounts.len() != before {
        // 落盘失败就整体拒绝：摘了 uuid 但账号没删掉，等于静默失败，让用户以为已经解绑了
        accounts::save_accounts(&dir, &accounts).map_err(|e| e.to_string())?;
    }

    // 解绑这个动作**只有在落盘之后才算完成**：内存里摘掉 uuid 只影响本次运行，
    // 磁盘上仍留着它的话，重启会重新绑上同一池，并把刚删掉的云端副本再收养回来 ——
    // 用户看到的症状是「解绑没生效」，而界面上那一刻确实显示了解绑。
    set_uuid(None).map_err(|e| {
        crate::scheduler::log_event(&dir, &format!("凭证池解绑落盘失败：{e}"));
        e
    })?;
    mutate(|s| {
        s.rt = Runtime::default();
    });
    Ok(status())
}

/// 一轮完整同步（三步握手）。
/// **未绑定、被节流、抢不到闸都是正常返回**，不是错误。
pub async fn sync(dir: &Path, force: bool) -> Result<SyncReport, String> {
    let Some(uuid) = uuid() else {
        return Ok(SyncReport {
            changed: false,
            deferred: true,
            merged: 0,
            refreshed: 0,
            failed: 0,
            blocked: 0,
            version: None,
            message: "未绑定凭证池".to_string(),
        });
    };

    let now = chrono::Utc::now().timestamp_millis();
    let (_, rt) = snapshot();
    if !force && now - rt.last_sync_ms < SYNC_TTL_MS {
        return Ok(SyncReport {
            changed: false,
            deferred: true,
            merged: 0,
            refreshed: 0,
            failed: 0,
            blocked: 0,
            version: rt.version,
            message: "距上次同步不到两分钟，这次跳过".to_string(),
        });
    }

    // 单飞闸放在节流**之后**：被节流挡掉的那次根本不该去抢锁。
    let _gate = if force {
        SYNC_GATE.lock().await
    } else {
        match SYNC_GATE.try_lock() {
            Ok(g) => g,
            // 另一轮正在跑：自动路径直接跳过（返回值仍是「正常跳过」，不是错误 ——
            // 它挂在签到 / 刷新的主流程上，不该因为「别人在同步」把主流程染红）。
            Err(_) => {
                return Ok(SyncReport {
                    changed: false,
                    deferred: true,
                    merged: 0,
                    refreshed: 0,
                    failed: 0,
                    blocked: 0,
                    version: rt.version,
                    message: "另一轮整池同步正在进行，本次跳过".to_string(),
                });
            }
        }
    };

    note_start();
    let lease_value = match request(
        reqwest::Method::POST,
        &format!("/v1/pool/{uuid}/lease"),
        Some(serde_json::json!({})),
    )
    .await
    {
        Ok(v) => v,
        Err((kind, m)) => {
            let msg = on_failure(kind, m);
            note_error(msg.clone());
            return Err(msg);
        }
    };
    let lease: LeaseResp = serde_json::from_value(lease_value)
        .map_err(|e| format!("凭证管家的抢闸结果看不懂：{e}"))?;

    if !lease.granted {
        // 别的机器正在签。**不更新本地凭证**，但记下「问过了」，
        // 否则热路径每一跳都会再打一次接口。
        note_touched();
        // 「冷却中」比「闸在别人手里」更需要说清楚：前者意味着整池都在等，
        // 后者下一秒可能就好了
        let cooldown_s = (lease.retry_after - chrono::Utc::now().timestamp_millis()) / 1000;
        let message = if cooldown_s > 0 {
            format!("整池在冷静期（还有 {cooldown_s}s），本次跳过")
        } else {
            let owner = lease.lease_owner.unwrap_or_else(|| "另一台机器".to_string());
            format!("{owner} 正在续签，本次跳过")
        };
        return Ok(SyncReport {
            changed: false,
            deferred: true,
            merged: 0,
            refreshed: 0,
            failed: 0,
            blocked: 0,
            version: rt.version,
            message,
        });
    }

    let version = lease.version;

    // ① 池并进本地（并集，本地独有的保留）。[`merge_into`] 只采纳 `cn:` 前缀的条目，
    //    池里残留的国际版年代条目不会长成本机账号。
    let mut accounts = accounts::load_accounts(dir);
    let merged = merge_into(&mut accounts, &lease.items);

    // ② 本机执行需要做的续签。**只用抢闸带回来的那一份**做判断：
    //    本地那份可能早就被别的机器换掉了。
    //
    //    提交的初值取「云端 ∪ 本机」：`PUT` 是**整池替换**，若从 `lease.items` 起步，
    //    本机独有的账号就永远进不了正文，等于每同步一次都把并集缩回云端那份。
    let mut pool = union_pool(&lease.items, &accounts);
    let mut refreshed = 0usize;
    let mut failed = 0usize;
    let mut blocked = 0usize;
    // 告警用的明细：界面上看不到的这一轮（绑池时整池由这里签）失败的人是谁、为什么
    let mut dead_lines: Vec<String> = Vec::new();
    let mut fail_lines: Vec<String> = Vec::new();
    for acct in accounts.iter_mut() {
        // 「该续」= 进了续签窗口，**或已被上游判死**（吊销票的 expires_at 还在未来，
        // 按窗口判断它永远轮不到续，而续签是它唯一的自救通道）。
        // 冷却中的账号直接算 blocked：退避已随账号落盘，重启也不会失忆。
        if acct.refresh_token.is_none() || !crate::refresh::refresh_due(acct, now) {
            continue;
        }
        if crate::refresh::renew_blocked(acct, now) {
            blocked += 1;
            continue;
        }
        match crate::commands::refresh_account_in_place(dir, acct).await {
            Ok(()) => {
                refreshed += 1;
                // 把新的凭证写回池里那一份（保持并集：池里别的条目原样带回去）
                if let Some(slot) = pool
                    .iter_mut()
                    .find(|i| i.key.trim() == item_key_of(acct))
                {
                    *slot = to_item(acct);
                } else {
                    pool.push(to_item(acct));
                }
            }
            Err(e) if e.dead => {
                // 死链单独一档：**不**算进 failed，因此不会触发 /abort。
                // 整池因为一个已经换不出票的账号进入冷却，等于让别的账号陪它一起过期 ——
                // 而它们本来还能续。这条链只能靠重新登录复活，跳过它是最不负责任也最负责的做法。
                blocked += 1;
                dead_lines.push(format!("{}（{e}）", acct.name));
                crate::scheduler::log_event(
                    dir,
                    &format!("这条链已死，跳过它（不拖停整池）：{}（{e}）", acct.name),
                );
            }
            Err(e) => {
                failed += 1;
                fail_lines.push(format!("{}（{e}）", acct.name));
                crate::scheduler::log_event(
                    dir,
                    &format!("整池续签失败：{}（{e}）", acct.name),
                );
            }
        }
    }
    // ── 绑池时的告警挂在**这里**：本地逐账号那条路在绑池分岔里是被取消的，
    // 池的续签只由这一轮做，于是「谁签不动」只有这里看得见。冷却 key 与非绑池路径共用
    // （"renew-dead" / "renew-fail"），两条路同时走到也不会推两遍。
    if !dead_lines.is_empty() {
        crate::alerts::notify(
            dir,
            "renew-dead",
            crate::alerts::DEAD_COOLDOWN_MS,
            &crate::alerts::batch_message(
                &format!(
                    "自动续签：{} 个账号的链已死，只有重新登录能救",
                    dead_lines.len()
                ),
                &dead_lines,
                "这些账号的票一到期，接管就会一路 401。重新登录对应账号即可恢复自动续签。",
            ),
        );
    }
    if !fail_lines.is_empty() {
        crate::alerts::notify(
            dir,
            "renew-fail",
            crate::alerts::COOLDOWN_MS,
            &crate::alerts::batch_message(
                &format!("整池续签失败：{} 个账号本轮没续上", fail_lines.len()),
                &fail_lines,
                "临时失败下一轮会再试；反复签不动会被判成死链并单独告警。",
            ),
        );
    }
    accounts::save_accounts(dir, &accounts).map_err(|e| e.to_string())?;

    // ③ 有**临时**失败才 abort（记冷却，让所有机器都停手），没有才提交。
    //    死链（`blocked`）不进这个条件：它们重试无用，冷却只会把还能救的账号一起拖过期。
    if failed > 0 {
        let note = format!("{failed} 个账号续签失败");
        let _ = request(
            reqwest::Method::POST,
            &format!("/v1/pool/{uuid}/abort"),
            Some(serde_json::json!({ "note": note })),
        )
        .await;
        note_error(format!("{note}，已让管家进入冷静期"));
        let tail = if blocked > 0 {
            format!("（另有 {blocked} 个是票已失效、重试没用的）")
        } else {
            String::new()
        };
        return Ok(SyncReport {
            changed: merged > 0 || refreshed > 0,
            deferred: false,
            merged,
            refreshed,
            failed,
            blocked,
            version: Some(version),
            message: format!(
                "{refreshed} 个账号续签成功、{failed} 个失败；已暂停整池续签一会儿{tail}"
            ),
        });
    }

    // ④ 本地 → 云端方向：把本机这份回写进池。上面只回写「本轮续出来的」，
    //    这一步兜住「早就换过新票、但从没被传上去」的 —— 最典型：绑池期间在本机重新登录了一次
    //    （accounts.json 里已是新票，云端还停在旧票，别的机器每轮拿到的都是过期票）。
    //    判据见 [`should_upload_pool_copy`]：云端不可用而本机可用就直接覆盖（救场不设新旧闸）；
    //    两边都可用时仍只认严格更新，防旧副本把新票盖回去。
    let mut uploaded = 0usize;
    for acct in accounts.iter() {
        // **已被上游判死的票绝不回写**（见 [`write_back_allowed`]）
        if !write_back_allowed(acct) {
            continue;
        }
        let key = item_key_of(acct);
        let newer = pool
            .iter()
            .find(|i| i.key.trim() == key)
            .is_some_and(|item| should_upload_pool_copy(acct, item, now));
        if newer {
            if let Some(slot) = pool
                .iter_mut()
                .find(|i| i.key.trim() == key)
            {
                *slot = to_item(acct);
            }
            uploaded += 1;
        }
    }

    // 提交整池：CAS 由服务端做（`version = ? AND lease_owner = ?`），新版本号就在响应里。
    // **不要再补一次 GET 去问版本** —— 那是热路径上白打的一趟接口。
    let next_version = match request(
        reqwest::Method::PUT,
        &format!("/v1/pool/{uuid}"),
        Some(serde_json::json!({ "version": version, "items": pool })),
    )
    .await
    {
        Ok(v) => serde_json::from_value::<VersionResp>(v)
            .ok()
            .map(|r| r.version)
            .or(Some(version + 1)),
        Err((FailKind::Gone, _)) => return Err(on_failure(FailKind::Gone, String::new())),
        Err((kind, m)) => {
            // 提交失败不改本地：本机的续签结果已经落盘了，下一次同步再推上去。
            // 服务端那份还是旧版本 → 下次抢闸拿到它，接着重走一遍。
            note_error(format!("整池提交失败：{m}"));
            return Err(match kind {
                FailKind::Unreachable => format!("整池提交失败（本机凭证已更新）：{m}"),
                _ => m,
            });
        }
    };
    note_ok(next_version);

    let upload_note = if uploaded > 0 {
        format!("，回写 {uploaded} 个更新的本地票")
    } else {
        String::new()
    };
    Ok(SyncReport {
        changed: merged > 0 || refreshed > 0 || uploaded > 0,
        deferred: false,
        merged,
        refreshed,
        failed: 0,
        blocked,
        version: next_version,
        message: if blocked > 0 {
            format!("整池已同步（并入 {merged} 个，续签 {refreshed} 个{upload_note}，{blocked} 个已死掉、需要重新登录）")
        } else {
            format!("整池已同步（并入 {merged} 个，续签 {refreshed} 个{upload_note}）")
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn acct(name: &str, phone: Option<&str>, token: &str) -> Account {
        Account {
            id: format!("id-{name}"),
            name: name.into(),
            phone: phone.map(str::to_string),
            email: None,
            token: token.into(),
            refresh_token: None,
            expires_at: None,
            rt_expires_at: None,
            created_at: String::new(),
            last: None,
            checked_today: None,
            cosy_uid: None,
            invalidated_at: None,
            renew_blocked_until: None,
        }
    }

    fn item(key: &str, token: &str, expires: Option<i64>) -> PoolItem {
        PoolItem {
            key: key.into(),
            name: key_identity(key).into(),
            phone: key_identity(key).into(),
            email: String::new(),
            access_token: token.into(),
            refresh_token: format!("rt-{token}"),
            expires_at: expires,
            rt_expires_at: expires.map(|e| e + 1),
            updated_at: Some(1),
            invalidated_at: None,
        }
    }

    // ── 身份锚点 ────────────────────────────────────────────────────────

    #[test]
    fn key_prefers_phone_then_name_then_local_id() {
        assert_eq!(item_key_of(&acct("n", Some("138"), "t")), "cn:138");
        assert_eq!(item_key_of(&acct("n", None, "t")), "cn:n");
        assert_eq!(item_key_of(&acct("", None, "t")), "cn:id-");
    }

    #[test]
    fn blank_phone_falls_through_to_name() {
        assert_eq!(item_key_of(&acct("n", Some("   "), "t")), "cn:n");
    }

    // ── 非 cn 条目一概不采纳、不回写（国际版清退的边界）──────────────────

    /// `global:` 前缀与裸 key（国际版年代的形态）都不是本应用的条目：
    /// 采纳它们等于凭空长出另一套部署的账号（国际版账号的 token 也救不了它们 ——
    /// 那套部署的接口已经不归本应用管）。
    #[test]
    fn non_cn_keys_are_never_adopted() {
        let mut local = vec![acct("n", Some("138"), "t")];
        let global = item("global:138", "t-global", Some(9_000));
        let bare = item("138", "t-bare", Some(9_000));
        assert_eq!(merge_into(&mut local, &[global, bare]), 0);
        assert_eq!(local.len(), 1, "非 cn 条目不许长成本机账号：{local:?}");
        assert_eq!(local[0].token, "t");
    }

    #[test]
    fn non_cn_keys_never_enter_the_submitted_body() {
        let cloud = vec![
            item("cn:138", "t-cn", Some(9_000)),
            item("global:138", "t-global", Some(9_000)),
            item("138", "t-bare", Some(9_000)),
        ];
        let pool = union_pool(&cloud, &[]);
        let keys: Vec<&str> = pool.iter().map(|i| i.key.as_str()).collect();
        assert_eq!(keys, vec!["cn:138"], "{keys:?}");
    }

    // ── 身份锚点漂移：池里同一份凭证挂了多个 key（2026-09-19 重复账号事故）─────

    fn pi(key: &str, name: &str, phone: &str, at: &str) -> PoolItem {
        PoolItem {
            key: key.into(),
            name: name.into(),
            phone: phone.into(),
            email: String::new(),
            access_token: at.into(),
            refresh_token: format!("rt-{at}"),
            expires_at: Some(1_000),
            rt_expires_at: Some(1_001),
            updated_at: Some(1),
            invalidated_at: None,
        }
    }

    /// 回归：账号在「还没补上手机号」时被推上云，之后手机号补齐 → 本机 key 从
    /// `cn:nick…` 变成 `cn:19174256652`，池里那条旧 key 的副本**不能**被收养成新账号。
    #[test]
    fn a_drifted_pool_key_does_not_become_a_second_account() {
        let stale = pi("cn:nick0494015252", "nick0494015252", "", "dt-same");
        let by_phone = pi("cn:19174256652", "nick0494015252", "19174256652", "dt-same");
        let mut local = vec![acct("nick0494015252", Some("19174256652"), "dt-same")];
        local[0].refresh_token = Some("rt-dt-same".into());

        merge_into(&mut local, &[stale, by_phone]);
        assert_eq!(local.len(), 1, "同一份凭证只该是一条账号");
    }

    /// 上一条的另一面：池里同凭证的副本要被**收敛掉**，而别的机器独有的条目原样保留。
    #[test]
    fn union_collapses_duplicates_and_keeps_other_machines_items() {
        let cloud = vec![
            pi("cn:19098779775", "nick4300340010", "19098779775", "dt-a"),
            pi("cn:nick0494015252", "nick0494015252", "", "dt-b"),
            pi("cn:19174256652", "nick0494015252", "19174256652", "dt-b"),
            pi("cn:13900000000", "别的机器", "13900000000", "dt-other"),
        ];
        let mut a = acct("nick4300340010", Some("19098779775"), "dt-a");
        a.refresh_token = Some("rt-dt-a".into());
        let mut b = acct("nick0494015252", Some("19174256652"), "dt-b");
        b.refresh_token = Some("rt-dt-b".into());

        let pool = union_pool(&cloud, &[a, b]);
        let keys: Vec<&str> = pool.iter().map(|i| i.key.as_str()).collect();
        assert_eq!(
            keys,
            vec!["cn:19098779775", "cn:19174256652", "cn:13900000000"],
            "同凭证的漂移副本要收敛掉，别的机器的条目一条不丢"
        );
        // 反复同步必须稳定（清洗是幂等的）
        let again = union_pool(&pool, &[acct("x", Some("19098779775"), "dt-a")]);
        assert_eq!(again.len(), pool.len(), "{again:?}");
    }

    // ── 采纳规则 ────────────────────────────────────────────────────────

    #[test]
    fn adopts_the_newer_rotation() {
        let mut a = acct("n", Some("138"), "old");
        a.expires_at = Some(1_000);
        assert!(adopt(&mut a, &item("cn:138", "new", Some(2_000))));
        assert_eq!(a.token, "new");
        assert_eq!(a.refresh_token.as_deref(), Some("rt-new"));
        assert_eq!(a.expires_at, Some(2_000));
    }

    // ── 失效抢救（2026-10-08「本地死票锁死」事故的主修）─────────────────

    /// 本机已被官方判死（invalidated_at）+ 池里那份与本地不同 → **无条件换血**，
    /// 不再比 expires_at：死票的到期时间声明得更晚时，常规判据会让它永远挡住池里的活票。
    #[test]
    fn a_marked_dead_local_token_is_rescued_from_the_pool() {
        let mut a = acct("n", Some("138"), "dead-local");
        a.invalidated_at = Some(5_000);
        // 池里那张 expires_at 更早（别处更早一轮的活票）—— exp 判据会拒绝，活性规则必须放行
        let it = item("cn:138", "pool-live", Some(1_000));
        assert!(adopt(&mut a, &it), "失效抢救不受 expires_at 判据约束");
        assert_eq!(a.token, "pool-live");
        // 换血成功后活性标记清除
        assert_eq!(a.invalidated_at, None);
        assert_eq!(a.renew_blocked_until, None);
    }

    /// 池里若是**同一张**死票（token 与 refresh token 都相同），换血无意义：
    /// 常规判据（expires_at 不更晚）也过不了 → 不采纳，照旧走续签自救。
    #[test]
    fn the_same_dead_token_in_the_pool_is_not_adopted() {
        let mut a = acct("n", Some("138"), "dead-local");
        a.invalidated_at = Some(5_000);
        a.refresh_token = Some("rt-dead-local".into());
        a.expires_at = Some(2_000);
        a.rt_expires_at = Some(2_001);
        assert!(!adopt(&mut a, &item("cn:138", "dead-local", Some(1_000))));
        assert_eq!(a.invalidated_at, Some(5_000), "没换血就不清标记");
    }

    /// 已被判死的本地票**永不回写云端**（sync ④ 的守卫 [`write_back_allowed`]）：
    /// expires_at 更晚的死票一旦回写，会把活票盖掉、污染所有绑池机器。
    #[test]
    fn local_is_newer_refuses_to_overwrite_the_pool_with_a_dead_token() {
        let mut a = acct("n", Some("138"), "dead-local");
        a.invalidated_at = Some(5_000);
        a.expires_at = Some(2_000);
        let it = item("cn:138", "pool-live", Some(1_000));
        // 没有守卫时，expires_at 更晚的死票会被判成「本地更新」——守卫是必需的
        assert!(local_is_newer(&a, &it));
        assert!(!write_back_allowed(&a), "判死的票不许参与本地→云端回写");
        a.invalidated_at = None;
        assert!(write_back_allowed(&a));
    }

    /// 云端 token 被判死（任一客户端 401 上报）：同 token 的本机账号一并标死。
    #[test]
    fn a_cloud_invalidated_token_marks_the_same_local_token_dead() {
        let mut accs = vec![acct("n", Some("138"), "same-token")];
        let mut dead = item("cn:138", "same-token", Some(2_000));
        dead.invalidated_at = Some(5_000);
        assert_eq!(merge_into(&mut accs, &[dead]), 1);
        assert_eq!(accs[0].token, "same-token");
        assert_eq!(accs[0].invalidated_at, Some(5_000));
    }

    /// 死条目不为它新建账号。
    #[test]
    fn a_dead_pool_item_never_becomes_a_new_account() {
        let mut accs: Vec<Account> = Vec::new();
        let mut dead = item("cn:138", "dead-cloud", Some(2_000));
        dead.invalidated_at = Some(5_000);
        assert_eq!(merge_into(&mut accs, &[dead]), 0);
        assert!(accs.is_empty());
    }

    /// 云端那条已判死、本机持另一张活票：不标死，且回写方向可覆盖它。
    #[test]
    fn a_different_local_token_can_overwrite_a_dead_cloud_row() {
        let mut accs = vec![acct("n", Some("138"), "fresh-local")];
        let mut dead = item("cn:138", "dead-cloud", Some(2_000));
        dead.invalidated_at = Some(5_000);
        assert_eq!(merge_into(&mut accs, &[dead.clone()]), 0);
        assert_eq!(accs[0].invalidated_at, None);
        assert!(
            should_upload_pool_copy(&accs[0], &dead, 0),
            "不同 token 可以覆盖已判死的云端条目"
        );
        // 同一张死票不能洗白标记
        let same = acct("n", Some("138"), "dead-cloud");
        assert!(!should_upload_pool_copy(&same, &dead, 0));
        // 回写永远不许用死凭证
        let mut local_dead = acct("n", Some("138"), "fresh-local");
        local_dead.invalidated_at = Some(1);
        let alive = item("cn:138", "dead-cloud", Some(2_000));
        assert!(!should_upload_pool_copy(&local_dead, &alive, 0));
    }

    /// 本地可用、云端不可用（续签链过期）⇒ 直接覆盖云端条目（救场不设新旧闸）。
    #[test]
    fn a_usable_local_token_overwrites_an_expired_cloud_row() {
        let a = acct("n", Some("138"), "live-local");
        let mut cloud = item("cn:138", "expired-cloud", Some(2_000));
        cloud.rt_expires_at = Some(1);
        let now = 1_000_000_000;
        assert!(!item_usable(&cloud, now), "云端那条已不可用");
        assert!(account_usable(&a, now), "本地这份可用");
        assert!(
            should_upload_pool_copy(&a, &cloud, now),
            "本地可用就覆盖不可用的云端条目"
        );
    }

    /// adopt 拒绝云端死条目（不覆盖、不补字段）。
    #[test]
    fn a_dead_pool_item_is_never_adopted() {
        let mut a = acct("n", Some("138"), "local");
        a.expires_at = Some(1_000);
        let mut dead = item("cn:138", "pool-dead", Some(9_000));
        dead.invalidated_at = Some(5_000);
        assert!(!adopt(&mut a, &dead));
        assert_eq!(a.token, "local");
    }

    /// 热路径上报失败兜底：本机已标死的同票账号，下次整池提交把标记带进池里。
    #[test]
    fn union_lifts_a_dead_local_token_mark_onto_the_same_cloud_row() {
        let mut a = acct("n", Some("138"), "same-token");
        a.invalidated_at = Some(5_000);
        let cloud = item("cn:138", "same-token", Some(2_000));
        let pool = union_pool(&[cloud], &[a]);
        assert_eq!(pool.len(), 1);
        assert_eq!(pool[0].invalidated_at, Some(5_000));
    }

    /// 死票不进池：本机独有且已判死的账号不会新增云端条目。
    #[test]
    fn a_dead_local_only_account_is_not_added_to_the_pool() {
        let mut a = acct("n", Some("138"), "dead-only");
        a.invalidated_at = Some(5_000);
        let pool = union_pool(&[], &[a]);
        assert!(pool.is_empty());
    }

    #[test]
    fn never_lets_an_older_copy_win() {
        // 这正是「点刷新积分反而退回去了」那一类症状在凭证上的翻版：
        // 库里那条是更旧的一次轮换，采纳它等于把刚换到的凭证作废。
        // 本地字段都齐（没有「空」可补），所以这一次必须原样返回 false。
        let mut a = acct("n", Some("138"), "fresh");
        a.expires_at = Some(9_000);
        a.rt_expires_at = Some(9_001);
        a.refresh_token = Some("rt-fresh".into());
        let stale = item("cn:138", "stale", Some(1_000));
        assert!(!adopt(&mut a, &stale));
        assert_eq!(a.token, "fresh", "更旧的那次轮换绝不能覆盖");
        assert_eq!(a.refresh_token.as_deref(), Some("rt-fresh"));
        assert_eq!(a.expires_at, Some(9_000));
        assert_eq!(a.rt_expires_at, Some(9_001));
    }

    #[test]
    fn unknown_local_expiry_is_treated_as_older() {
        // 本地「不知道」→ 库里「知道」，那是信息增加，不是覆盖新值
        let mut a = acct("n", Some("138"), "local");
        assert!(adopt(&mut a, &item("cn:138", "cloud", Some(1))));
        assert_eq!(a.token, "cloud");
    }

    #[test]
    fn copies_only_the_gaps_when_not_newer() {
        let mut a = acct("n", None, "local");
        a.expires_at = Some(9_000);
        assert!(adopt(&mut a, &item("cn:138", "older", Some(1_000))), "补空字段也算改动");
        assert_eq!(a.token, "local", "凭证不动");
        assert_eq!(a.phone.as_deref(), Some("138"), "本地缺的手机号补上");
        assert_eq!(a.refresh_token.as_deref(), Some("rt-older"), "本地没有 RT 时补上");
        assert_eq!(a.rt_expires_at, Some(1_001));
    }

    #[test]
    fn blank_tokens_are_ignored_entirely() {
        let mut a = acct("n", Some("138"), "keep");
        let mut empty = item("cn:138", "   ", Some(99_999));
        empty.refresh_token = String::new();
        assert!(!adopt(&mut a, &empty));
        assert_eq!(a.token, "keep");
    }

    #[test]
    fn two_unknown_expiries_do_not_count_as_a_change() {
        // 本地字段都齐、两侧过期时间又都「不知道」时，一个字段都不该动：
        // 把 `None` 赋成 `None` 报成改动，会让调用方平白多落一次盘、
        // 同步提示里也多报一个「并入 N 个」。
        let mut a = acct("n", Some("138"), "keep");
        a.refresh_token = Some("rt-keep".into());
        // item 的 `expires_at` 为 None 时，`rt_expires_at` 也是 None（见本模块的 `item`）
        let blank = item("cn:138", "older", None);
        assert!(!adopt(&mut a, &blank));
        assert_eq!(a.token, "keep");
        assert_eq!(a.refresh_token.as_deref(), Some("rt-keep"));
    }

    // ── 并集 ────────────────────────────────────────────────────────────

    #[test]
    fn merge_is_a_union_and_never_drops_local_only_accounts() {
        let mut accs = vec![acct("本地独有", Some("111"), "t1")];
        let changed = merge_into(
            &mut accs,
            &[item("cn:111", "t1-new", Some(2_000)), item("cn:222", "t2", Some(1))],
        );
        assert_eq!(accs.len(), 2, "本地独有的一个都不许删");
        assert_eq!(changed, 2, "补一个 + 新增一个");
        assert_eq!(accs[0].token, "t1-new");
        assert_eq!(accs[1].phone.as_deref(), Some("222"));
    }

    #[test]
    fn merge_skips_items_without_a_key() {
        let mut accs = vec![acct("a", Some("111"), "t1")];
        let mut keyless = item("cn:111", "t", Some(5));
        keyless.key = String::new();
        assert_eq!(merge_into(&mut accs, &[keyless]), 0);
        assert_eq!(accs.len(), 1);
    }

    #[test]
    fn merge_round_trips_through_item_and_back() {
        let original = {
            let mut a = acct("waxiloao", Some("19098779775"), "at");
            a.expires_at = Some(1_760_000_000_000);
            a.rt_expires_at = Some(1_770_000_000_000);
            a.refresh_token = Some("rt".into());
            a
        };
        let as_item = to_item(&original);
        assert_eq!(as_item.key, "cn:19098779775");
        assert_eq!(as_item.access_token, "at");

        // 另一台机器收到这一条：本地没有 → 建一个新账号，字段逐项相等
        let born = account_from_item(&as_item);
        assert_eq!(born.token, "at");
        assert_eq!(born.refresh_token.as_deref(), Some("rt"));
        assert_eq!(born.expires_at, Some(1_760_000_000_000));
        assert_eq!(born.rt_expires_at, Some(1_770_000_000_000));
        assert_eq!(item_key_of(&born), "cn:19098779775", "两机认的是同一个 key");
        assert_eq!(born.name, "waxiloao");
    }

    #[test]
    fn account_from_item_falls_back_to_a_generated_name() {
        let mut nameless = item("cn:13800000000", "t", Some(1));
        nameless.name = String::new();
        assert_eq!(account_from_item(&nameless).name, "账号-138000");
    }

    #[test]
    fn account_from_item_without_phone_leaves_it_empty_instead_of_blank_string() {
        let mut no_phone = item("cn:x", "t", Some(1));
        no_phone.phone = String::new();
        assert_eq!(account_from_item(&no_phone).phone, None);
    }

    // ── 邮箱是纯携带：随池走，但**不进锚点**（2026-09-21） ───────────────

    #[test]
    fn email_stays_out_of_the_cross_machine_key() {
        // 用户明确要的是「只携带、不改锚点」：邮箱进 key 会让老池的 key 漂一次，
        // 且「一台机器补过邮箱、另一台还没有」的两台机器会来回改写池里那条。
        let mut a = acct("n", None, "t");
        a.email = Some("a@b.c".into());
        assert_eq!(item_key_of(&a), "cn:n", "锚点仍是手机号 → 昵称 → 本地 id");
        assert_eq!(to_item(&a).key, "cn:n");
    }

    #[test]
    fn email_travels_with_the_pool_both_ways() {
        let mut a = acct("n", Some("138"), "at");
        a.email = Some("a@b.c".into());
        assert_eq!(to_item(&a).email, "a@b.c");

        // 另一台机器收养：邮箱跟着过来，不必等自己那次 `/api/v1/userinfo`
        assert_eq!(account_from_item(&to_item(&a)).email.as_deref(), Some("a@b.c"));

        // 老条目没有邮箱（空串）→ 落成 `None`，与「本机还没有」是同一种状态
        let mut no_email = item("cn:138", "t", Some(1));
        no_email.email = String::new();
        assert_eq!(account_from_item(&no_email).email, None);
    }

    #[test]
    fn adopt_fills_a_missing_email_and_keeps_a_present_one() {
        // 本机缺、池里有 → 补上（这条路径省掉一次刷新）
        let mut blank = acct("n", Some("138"), "at");
        let mut full = item("cn:138", "older", Some(1));
        full.email = "from-pool@b.c".into();
        assert!(adopt(&mut blank, &full), "补空字段算改动");
        assert_eq!(blank.email.as_deref(), Some("from-pool@b.c"));

        // 本机有 → 池里那条空的不许抹掉它（同理不许被池里另一个值顶掉）
        let mut mine = acct("n", Some("138"), "at");
        mine.email = Some("keep@x.y".into());
        let mut stale = item("cn:138", "older", Some(1));
        stale.email = "other@z.w".into();
        adopt(&mut mine, &stale);
        assert_eq!(mine.email.as_deref(), Some("keep@x.y"));
    }

    // ── 提交正文必须带全本机账号 ────────────────────────────────────────
    //
    // 「绑定后新增的账号会自动上云」这条承诺就落在这里：`PUT` 是整池替换，
    // 正文里少一个 key，云端那一池就少一个账号。

    #[test]
    fn union_pool_carries_local_only_accounts_into_the_body() {
        let cloud = vec![item("cn:111", "cloud", Some(10))];
        let local = vec![
            acct("交集", Some("111"), "local-a"),
            acct("本机新增", Some("222"), "local-b"),
        ];
        let pool = union_pool(&cloud, &local);
        assert_eq!(pool.len(), 2, "本机新增的账号必须进正文");
        assert_eq!(pool[1].key, "cn:222");
        assert_eq!(pool[1].access_token, "local-b");
    }

    #[test]
    fn union_pool_keeps_the_leased_copy_for_a_shared_key() {
        // 同名 key 保留**闸带回来的**那一条：闸里那份是云端的最新轮换，
        // 本机那份可能在别处已经被换掉了。真正需要覆盖时由续签循环写回。
        let cloud = vec![item("cn:111", "leased", Some(10))];
        let local = vec![acct("交集", Some("111"), "stale-local")];
        let pool = union_pool(&cloud, &local);
        assert_eq!(pool.len(), 1, "同一个 key 不许出现两条");
        assert_eq!(pool[0].access_token, "leased");
    }

    #[test]
    fn union_pool_of_an_empty_cloud_is_just_the_local_accounts() {
        let local = vec![acct("a", Some("1"), "t1"), acct("b", Some("2"), "t2")];
        assert_eq!(union_pool(&[], &local).len(), 2);
    }

    // ── 建池的唯一入口约束 ──────────────────────────────────────────────

    #[test]
    fn upload_is_refused_once_bound() {
        // 服务端建池只会新建、不会覆盖 ⇒ 放行一次就多一池、多一把闸，
        // 于是两台机器能同时续签。错误里必须说清出路（先解绑）。
        assert!(upload_guard(false).is_ok());
        let err = upload_guard(true).unwrap_err();
        assert!(err.contains("先解绑"), "错误文案要给出路：{err}");
    }

    // ── 失败分类 ────────────────────────────────────────────────────────

    #[test]
    fn classifies_the_three_failure_kinds() {
        assert_eq!(classify(200, "{}"), None);
        assert_eq!(classify(201, "{}"), None);
        assert_eq!(classify(404, r#"{"error":"gone"}"#), Some(FailKind::Gone));
        assert_eq!(classify(500, "boom"), Some(FailKind::Unreachable));
        assert_eq!(classify(502, "bad gateway"), Some(FailKind::Unreachable));
        assert_eq!(classify(400, r#"{"error":"bad_uuid"}"#), Some(FailKind::Denied));
        assert_eq!(classify(409, r#"{"error":"stale"}"#), Some(FailKind::Denied));
        // 404 但不是 gone（比如路径写错）不该被当成「池被删」
        assert_eq!(classify(404, r#"{"error":"not_found"}"#), Some(FailKind::Denied));
    }

    #[test]
    fn config_carries_one_uuid_and_adopts_the_cn_pool_from_the_legacy_map() {
        let cfg = BrokerConfig {
            pool: Some("p".to_string()),
            ..Default::default()
        };
        let json = serde_json::to_string(&cfg).unwrap();
        assert!(json.contains("pool"));
        assert!(!json.contains("version"), "版本号是运行时状态，不该落盘");
        assert!(!json.contains("legacy"), "旧字段只读不写");
        assert!(!json.contains("pools"), "旧格式只读不写：{json}");

        // 旧版「区域 → uuid」表：只认国内版那条；国际版那一池随国际版支持一起废弃
        let restored: BrokerConfig =
            serde_json::from_str(r#"{"pools":{"global":"g","cn":"c"}}"#).unwrap();
        let restored = restored.normalized();
        assert_eq!(restored.pool.as_deref(), Some("c"));

        // 已是新格式时以新格式为准，旧值直接丢掉
        let restored: BrokerConfig =
            serde_json::from_str(r#"{"pool":"new","pools":{"cn":"old"}}"#).unwrap();
        let restored = restored.normalized();
        assert_eq!(restored.pool.as_deref(), Some("new"));

        // 国际版年代的单一 pool_uuid：那是国际版的池，不继承
        let restored: BrokerConfig =
            serde_json::from_str(r#"{"pool_uuid":"legacy"}"#).unwrap();
        let restored = restored.normalized();
        assert_eq!(restored.pool, None, "国际版的池不继承");

        // 旧版本残留的未知字段要能读进来而不是整份报废
        let restored: BrokerConfig =
            serde_json::from_str(r#"{"pool":"c","enabled":true,"url":"x"}"#).unwrap();
        assert_eq!(restored.pool.as_deref(), Some("c"));
    }

    /// 真实接口冒烟：上传一池 → 整池同步 → 解绑（云端保留），跑完手动把测试池删干净。
    ///
    /// **这是唯一能验证「客户端与服务端的字段名、响应形状真的对得上」的手段** ——
    /// 两边各写一套类型，字段名写错时单测全绿、跑起来永远 deferred。
    /// token 用的是假的，所以不会碰到任何真实凭证，也不会去打官方续签接口。
    ///
    /// 运行：
    /// ```text
    /// cargo test --lib -- --ignored broker::tests::smoke --nocapture
    /// ```
    /// **不需要再设 `HTTPS_PROXY`**：`client()` 已经是 `no_proxy()`（理由见那里）。
    /// 若某天直连真的不通，先看返回体 —— `530 / error code 1033` 是 cloudflared 隧道
    /// 或源站那一侧的问题，换代理也救不回来。
    #[tokio::test]
    #[ignore]
    async fn smoke_real_broker_roundtrip() {
        let dir = std::env::temp_dir().join("cred-broker-smoke");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        std::fs::create_dir_all(dir.join("logs")).ok();

        // 有效期放到 60 天后：`should_refresh` 会判成「不用续」，于是这一趟只验证协议，
        // 不会真的拿假 token 去打官方接口（那必然失败并让整池进冷静期）
        let far_future = chrono::Utc::now().timestamp_millis() + 60 * 24 * 3600 * 1000;
        let mut fake = acct("冒烟测试", Some("13900000000"), "smoke-at");
        fake.refresh_token = Some("smoke-rt".into());
        fake.expires_at = Some(far_future);
        fake.rt_expires_at = Some(far_future);
        accounts::save_accounts(&dir, &[fake]).expect("写测试账号");

        init(&dir);
        assert!(!bound(), "测试开始前不该是绑定的");

        let op = upload(&dir).await.expect("上传失败");
        println!("[冒烟] 上传成功：uuid={} 条数={} 说明={}", op.uuid, op.account_count, op.message);
        assert!(bound());
        assert_eq!(op.account_count, 1);

        let rep = sync(&dir, true).await.expect("整池同步失败");
        println!("[冒烟] 同步：{}（deferred={}）", rep.message, rep.deferred);
        assert!(!rep.deferred, "强制同步不该被跳过");
        assert!(rep.version.is_some(), "同步后应拿到云端版本号");

        let st = status();
        println!(
            "[冒烟] 状态：version={:?} last_ok_ms={:?} error={:?}",
            st.version, st.last_ok_ms, st.error
        );
        assert!(st.last_ok_ms.is_some(), "成功同步后必须有 last_ok_ms");
        assert!(st.error.is_none(), "成功路径不该留下错误：{:?}", st.error);

        // 再同步一轮：这次会被节流挡下（两分钟窗口），是正常的
        let throttled = sync(&dir, false).await.expect("节流路径不该报错");
        assert!(throttled.deferred, "两分钟内第二次同步应被节流");

        unbind().await.expect("解绑失败");
        assert!(!bound());
        // 解绑只摘本机绑定、云端保留：本机与云端重复的账号（这里就是那 1 个）应从本机移除
        assert_eq!(
            accounts::load_accounts(&dir).len(),
            0,
            "解绑后本机应移除与云端相同的凭证"
        );
        println!("[冒烟] 已解绑，云端那一池保留");

        // 解绑不再删云端池，这里手动清理，不留孤儿测试池
        request(reqwest::Method::DELETE, &format!("/v1/pool/{}", op.uuid), None)
            .await
            .expect("清理测试池失败");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pool_item_parses_with_every_field_missing() {
        // 服务端将来加字段 / 客户端旧版本读新池，都不该整条失败
        let parsed: PoolItem = serde_json::from_str(r#"{"key":"k"}"#).unwrap();
        assert_eq!(parsed.key, "k");
        assert_eq!(parsed.access_token, "");
        assert_eq!(parsed.expires_at, None);
        assert_eq!(parsed.email, "", "老云端数据没有 email → 空串，不是解析失败");
    }

    // ── 本地 → 云端方向（[`local_is_newer`]，`cloud_is_newer` 的反方向）──

    #[test]
    fn uploads_only_a_strictly_newer_local_ticket() {
        let mut a = acct("n", Some("138"), "new");
        a.expires_at = Some(2_000);
        assert!(local_is_newer(&a, &item("cn:138", "old", Some(1_000))));

        // 反向：本机更旧绝不能盖云端 —— 那等于把别的机器刚续好的凭证作废，
        // 两台机器来回盖就是同步永不收敛。
        a.expires_at = Some(1_000);
        assert!(!local_is_newer(&a, &item("cn:138", "cloud", Some(2_000))));
        // 同一到期时间也不算更新（严格大于）
        a.expires_at = Some(2_000);
        assert!(!local_is_newer(&a, &item("cn:138", "cloud", Some(2_000))));
    }

    /// 单侧读不出到期：读得出的算新（与云端 → 本地方向同一条规则的方向版本）。
    #[test]
    fn a_readable_local_expiry_beats_a_pool_entry_with_no_expiry() {
        let mut a = acct("n", Some("138"), "local");
        a.expires_at = Some(1_000);
        assert!(local_is_newer(&a, &item("cn:138", "cloud", None)));
        // 反过来「不知道」不等于「更旧」：本机读不出到期就不许盖云端
        a.expires_at = None;
        assert!(!local_is_newer(&a, &item("cn:138", "cloud", None)));
    }

    /// 两个方向必须**互斥**：同一对凭证不能既「该采纳云端」又「该回写云端」，
    /// 否则两台机器每轮同步都会改一次整池版本，永远收敛不了。
    /// （用两条方向判据本身，不用 `adopt` 的返回值 —— 它还会因为「补上空字段」返回 true，
    /// 那不是覆盖，不构成收敛问题。）
    #[test]
    fn the_two_directions_never_both_claim_to_be_newer() {
        let cases: [(Account, PoolItem); 4] = [
            (acct("a", Some("1"), "opaque"), item("cn:1", "other", None)),
            ({
                let mut a = acct("b", Some("2"), "x");
                a.expires_at = Some(1_000);
                a
            }, item("cn:2", "y", Some(2_000))),
            ({
                let mut a = acct("c", Some("3"), "x");
                a.expires_at = Some(2_000);
                a
            }, item("cn:3", "y", Some(1_000))),
            ({
                let mut a = acct("d", Some("4"), "x");
                a.expires_at = Some(1_000);
                a
            }, item("cn:4", "y", Some(1_000))),
        ];
        for (a, cloud) in &cases {
            assert!(
                !(cloud_is_newer(cloud, a) && local_is_newer(a, cloud)),
                "「{}」两侧同时认定对方该被覆盖，同步会永不收敛",
                a.name
            );
        }
    }

    /// 单飞闸的两种取法必须保持这两个语义，否则 [`sync`] 的两个分支都会退化：
    /// 自动路径拿走 `lock().await` 会把反代请求排队等在前一轮同步后面；
    /// 手动路径退回 `try_lock` 则会在「刚好有人在同步」时回一句「本次跳过」。
    #[tokio::test]
    async fn sync_gate_is_single_flight_but_manual_can_queue() {
        let held = SYNC_GATE.lock().await;
        assert!(
            SYNC_GATE.try_lock().is_err(),
            "闸被占住时 try_lock 必须失败（自动路径靠这个跳过）"
        );
        drop(held);
        assert!(
            SYNC_GATE.try_lock().is_ok(),
            "闸放掉后必须能立刻拿到（否则并发窗口就永久卡住了）"
        );
    }
}
