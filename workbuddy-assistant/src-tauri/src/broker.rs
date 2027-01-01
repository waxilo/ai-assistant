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
//! ## 一轮同步（读写分离：先只读拉取，按需才抢写闸）
//!
//! ```text
//! GET  /v1/pool/{uuid}  只读拉整池 → 合并进本地落盘（不抢闸、不顶版本号，所有机器随时能拉）
//!        ↓ 仅当存在待删/待恢复、本机独有或未同步的新票需回写、或本机有权续签的池账号到期
//! POST /lease           抢写闸（同时拿到租约快照，合并规则与 GET 路径一致）
//!        ↓ 只有池的 `renewer` 能续池内账号（本机登录的入池账号也一样）；本机独有账号本机续
//! PUT  /                提交整池（CAS，按身份槽位对齐，不顶回别人的新票）
//!        ↓ 任何未提交即退出的路径
//! POST /abort（cooldown=false）  只放自己的废闸、**不记全池冷却**；临时续签失败只退避单账号
//! ```
//!
//! 续签动作必须用**抢闸带回的池里那份票**：本地那份 refresh token 可能早就被别的机器换掉了。
//!
//! ## 落盘只有两样：绑定 + 来源标记
//!
//! 版本号、上次同步时刻、上次错误都是**运行时**才知道的东西，写进文件只会多一份可能与云端
//! 对不上的副本。`broker.json` 里只有 `pool_uuid`（有它就等于绑定了）和 `cloud_ids`
//! （本机哪几条账号是跟着这一池走的）。
//!
//! 来源标记不是云端状态的副本：池里一条对应哪个**本地 id**，只有本机自己知道。
//! 它决定「云端删掉一条时，本机要不要跟着删」—— 没有它，客户端只能做并集，
//! 池里删掉的账号会被任何一台还持有它的机器原样加回来。

use crate::accounts::{self, Account};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

/// 管家地址：cred-broker 的公网入口（共享网关 cloudflared → nginx → 容器:80）。
/// 容器**不在本机** —— 旧常量 `http://127.0.0.1:7003` 预设「容器与桌面端同机」，
/// 这个前提 2026-09-30 被实测推翻：没装 Docker 的机器永远打不通，症状是凭证池
/// 恒显「还没同步过」、过期票没人救。入口公开后 uuid 即一池凭证的完整权限，
/// 服务端只另有 `x-cred-actor` 审计，没有第二道鉴权 —— 别把它当秘密外发。
/// **编译期常量**，不是配置项：改地址 = 改代码 + 重新构建。
pub const BASE: &str = "https://cred-broker.sloan.dpdns.org";

/// 客户端类型：与机器唯一标识拼成「组合 id」，写进池的 `renewer`。
///
/// 为什么要带类型：同一台机器上可能同时跑助手与 2api，两者对同一个池有各自的续签
/// 判断；只有类型 + 机器标识都相同，才算「同一台续签设备」。
pub const CLIENT_TYPE: &str = "workbuddy-assistant";

/// 旧设备「取消续签」后的宽限期：这段时间内新设备没认领，旧设备自动把自己写回去。
///
/// 没有这一步，换设备时只要新设备没来得及操作，整池就会停在「没有续签设备」——
/// 云端账号不续签，直到有人想起来再点一次。
pub const RELEASE_GRACE_MS: i64 = 10_000;

/// 距上次同步超过这么久才会再问一次管家。
///
/// 太短只是白打接口（接管转发是热路径）；太长会让本地继续用别处已经轮换掉的凭证。
/// 注意它只挡「重复的整池同步」，不挡「续签」本身 —— 续签阈值是 48 小时，
/// 两分钟的窗口相对它完全可以忽略。
pub const SYNC_TTL_MS: i64 = 120_000;

/// 「云端账号」弹窗读数的缓存寿命。
///
/// 弹窗的数据源是 `GET /v1/pool/{uuid}` —— **云端那一份**，不是本机账号列表。
/// 缓存只用来挡「同一次浏览里反复打接口」：打开弹窗、手动同步后都会强制刷新。
pub const CLOUD_TTL_MS: i64 = 60_000;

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

// ── 状态 ──────────────────────────────────────────────────────────────────

/// 一条「主列表删除」的本机防拉回记录（[`BrokerConfig::local_removed`]）。
///
/// **为什么带时间**：旧版只记一串身份锚点（`Vec<String>`），一旦这个账号在别处被
/// **重新登录**（云端换了一张新票），老设备的黑名单仍无条件拦截 —— 表现成
/// 「云端有 6 个、这台设备永远只拉得到 5 个」。新版记下删除时刻，合并时只拦
/// 「删除那一刻就存在的那份凭据」：
/// - 云端票是**删除之后重新登录**得来的（`auth_time` 晚于 `removed_at`）⇒ 用户又要它了，
///   放行并清掉记录；
/// - 同一次登录的票哪怕已被续签轮换（`iat` / `updated_at` 变新，`auth_time` 不动）⇒ 继续拦；
/// - `removed_at: None` = 旧版遗留的无时间记录，无法判断 ⇒ 视为已失效放行一次（自愈）。
///
/// 判据收在 [`local_removal_verdict`] 一处，合并（[`merge_pool_items`]）与界面标记
/// （[`cloud_view`]）共用，不允许两边各写一套。
#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
pub struct LocalRemoval {
    /// 同一次删除记下的全部身份锚点（key / phone / `sub:<JWT sub>`）
    pub anchors: Vec<String>,
    /// 删除时刻（毫秒）；`None` = 旧版遗留（没有时间，无从判断是否已重新登录）
    pub removed_at: Option<i64>,
}

impl LocalRemoval {
    /// 记录里是否带这个锚点（按 key 精确或同身份手机号匹配）
    fn has_anchor(&self, key: &str) -> bool {
        let key = key.trim();
        !key.is_empty()
            && self
                .anchors
                .iter()
                .any(|a| a.trim() == key || phones_same_identity(a, key))
    }

    /// 给人看的标识：优先非 `sub:` 锚点（手机号 / key 更好认），没有才退回第一个
    fn label(&self) -> String {
        self.anchors
            .iter()
            .find(|a| !a.trim().starts_with("sub:"))
            .or_else(|| self.anchors.first())
            .map(|s| s.trim().to_string())
            .unwrap_or_default()
    }
}

/// 反序列化兼容旧版 `Vec<String>`（每条是一个无时间的锚点）与新结构两种形态。
impl<'de> Deserialize<'de> for LocalRemoval {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Wire {
            Legacy(String),
            Record {
                #[serde(default)]
                anchors: Vec<String>,
                #[serde(default)]
                removed_at: Option<i64>,
            },
        }
        Ok(match Wire::deserialize(d)? {
            Wire::Legacy(anchor) => LocalRemoval {
                anchors: vec![anchor],
                removed_at: None,
            },
            Wire::Record { anchors, removed_at } => LocalRemoval { anchors, removed_at },
        })
    }
}

/// 落盘配置：绑定 + 来源标记 —— 见模块头「落盘只有两样」。
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(default)]
pub struct BrokerConfig {
    pub pool_uuid: Option<String>,
    /// 本机唯一标识（首次启动生成一次，随配置落盘）。
    ///
    /// 与 [`CLIENT_TYPE`] 拼成组合 id 写进池的 `renewer`。用它而不是 hostname：
    /// hostname 会重名、会随网络改名，而「谁有权续签」不能靠一个会变的字符串。
    /// 清空数据目录等于换了一台设备 —— 此时旧 id 会留在池上，需要在旧设备上取消续签。
    pub machine_id: String,
    /// 本机账号里哪些是**跟着池走**的（按本机 id 记，见模块头）。
    ///
    /// - 只登记**从池里收养的**账号；本机登录后再上传的不算（它们始终由本机续签）；
    /// - 第一次同步（`origin_seeded == false`）把池里已有的全部登记一遍，兼容升级；
    /// - 之后池里那条消失 → 本机一并删掉；
    /// - 解绑 / 换池时整组作废：旧池的来源标记套到新池上没有意义。
    pub cloud_ids: Vec<String>,
    /// 来源标记是否已经做过第一次登记。
    ///
    /// 没有它的话，「本机没有任何云端账号」与「还没登记过」是同一个空集，
    /// 每次同步都会把刚上传的本机登录账号误登记成云端。
    pub origin_seeded: bool,
    /// 最近一次成功同步时云端池里**在线（非墓碑）**的条目 key 集合。
    ///
    /// 与 `cloud_ids`（来源：决定续签归属）分开：这份只回答「云端现在有没有这条」，
    /// 供界面给「本地登录 + 已上传云端」的账号显示双标签，不参与续签 / 合并判断。
    pub cloud_keys: Vec<String>,
    /// 本机是否已经见过「续签设备」这套机制（升级迁移用，只做一次）。
    ///
    /// 老池的 `renewer` 一开始是 NULL。第一次同步时若仍是 NULL，本机主动认领一次，
    /// 免得升级后云端账号无人续签（直到有人想起来点按钮时票可能已经过期）。
    /// 认领过（或池上已有别人）就把这一位落下；之后的换设备必须照旧
    /// 「旧设备取消 → 新设备手动认领」。
    pub renewer_seen: bool,
    /// 「云端账号」弹窗里删掉、还**没让云端知道**的账号 key（同步成功后清空）。
    ///
    /// **只有云端弹窗删除（`note_deleted_key`）能写这份**：同步时合并跳过它、提交
    /// 不带它（服务端把没出现的条目记成逻辑删除墓碑）。主列表删除绝不写这里。
    /// 绑定别的池时整组作废（key 是跟池走的东西）。
    pub deleted_keys: Vec<String>,
    /// 主列表删除的账号：**纯本机防拉回黑名单**，永不上传、永不删云端。
    ///
    /// 只用来挡住下一轮同步 `merge_into` 把云端池里的这条又加回本机主列表；
    /// 提交给云端的整池 `pool` 不读它（云端一条都不会少）。每条带删除时刻，
    /// 只挡「删除那一刻就存在的那份凭据」：该账号在别处**重新登录**后自动放行并清掉
    /// 记录；本机又主动加回同一账号同样放行（见 [`LocalRemoval`] / [`merge_pool_items`]）。
    ///
    /// 落盘键名沿用旧版的 `local_removed_keys`（读得了旧 `Vec<String>`，写回新结构）。
    #[serde(rename = "local_removed_keys")]
    pub local_removed: Vec<LocalRemoval>,
    /// 云端已逻辑删除的账号（墓碑快照，最近一次成功同步时带回）。
    ///
    /// 只留「没有活条目与之对应」的最近 [`MAX_TOMBSTONES`] 条。它是「已删除」列表的
    /// 数据源，也是恢复的唯一凭据（含 token）：恢复时把整条重新加进本机账号，再随
    /// 下一轮提交复活服务端那条墓碑。
    pub deleted_items: Vec<PoolItem>,
    /// 刚从墓碑恢复、还没提交的账号本机 id。
    ///
    /// 抢闸带回来的仍是「已删除」快照（提交前服务端还没复活它），若不跳过剪枝，
    /// 恢复的账号会在同一轮同步里又被删掉。提交成功后清空。
    pub reviving_ids: Vec<String>,
}

/// 「已删除」列表最多保留多少条墓碑：够看最近删的，又不会让 broker.json 无限长。
pub const MAX_TOMBSTONES: usize = 50;

/// 只存在于内存的运行时状态（进程重启就重来，不影响正确性）
#[derive(Default)]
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
    /// 池上当前的续签设备（最近一次抢闸 / 认领 / 释放得知）
    renewer: Option<String>,
    /// 是否已经问过续签设备。`false` = 还没同步过，界面显示「未知」而不是「没有」。
    renewer_known: bool,
    /// 取消续签后的宽限截止（毫秒）；宽限内没有新设备，本机自动写回。
    grace_until: Option<i64>,
    /// 最近一次**直接读云端池**的结果（云端账号弹窗 / 池栏计数，见 [`cloud_snapshot`]）。
    ///
    /// 用 `Arc` 是因为 [`status`] 每次都克隆一份运行时状态：整池条目含票，
    /// 深拷贝一遍只为了让界面显示一个数字并不划算。
    cloud: Option<Arc<CloudCache>>,
}

struct State {
    dir: PathBuf,
    cfg: BrokerConfig,
    rt: Runtime,
}

static STATE: OnceLock<Mutex<State>> = OnceLock::new();

/// 进程启动时加载一次。**只在 `lib.rs` 的 setup 里调**。
pub fn init(dir: &Path) {
    let mut cfg = load_config(dir);
    let generated = cfg.machine_id.trim().is_empty();
    if generated {
        cfg.machine_id = uuid::Uuid::new_v4().to_string();
    }
    let saved = if generated {
        save_config(dir, &cfg)
    } else {
        Ok(())
    };
    let _ = STATE.get_or_init(|| {
        Mutex::new(State {
            dir: dir.to_path_buf(),
            cfg,
            rt: Runtime::default(),
        })
    });
    if let Err(e) = saved {
        crate::logs::push(
            dir,
            crate::logs::CAT_SYSTEM,
            "凭证池",
            false,
            format!("设备标识落盘失败：{e}（重启后会自动再生成一个，池上的续签设备可能对不上）"),
        );
    }
}

fn load_config(dir: &Path) -> BrokerConfig {
    let path = dir.join(BROKER_FILE);
    std::fs::read_to_string(&path)
        .ok()
        .and_then(|t| serde_json::from_str::<BrokerConfig>(&t).ok())
        .unwrap_or_default()
}

/// 把绑定关系（uuid）落盘。
///
/// ⚠️ 两个决定都反直觉，改这块前先读完：
/// 1. **序列化失败要报错，不能写 `{}`**。旧的 `unwrap_or_else(|_| "{}")` 看着像兜底，
///    实际是把**已有的绑定**覆盖成空：下一轮 `load_config` 读回默认值，本机安静地退回
///    单机运行，而云端那一池还认为这台机器绑着 —— 两台机器各持一把闸。
/// 2. **原子写**（[`crate::accounts::write_atomic`]）：uuid 等于一池凭证的完整权限，
///    半截落盘等于这台机器「没绑过池」；权限在建临时文件时一并收到 0600。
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
        Ok(s) => (s.cfg.pool_uuid.clone(), clone_runtime(&s.rt)),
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

fn clone_runtime(rt: &Runtime) -> Runtime {
    Runtime {
        last_sync_ms: rt.last_sync_ms,
        last_ok_ms: rt.last_ok_ms,
        version: rt.version,
        error: rt.error.clone(),
        syncing: rt.syncing,
        renewer: rt.renewer.clone(),
        renewer_known: rt.renewer_known,
        grace_until: rt.grace_until,
        cloud: rt.cloud.clone(),
    }
}

fn mutate<R>(f: impl FnOnce(&mut State) -> R) -> Option<R> {
    let lock = STATE.get()?;
    match lock.lock() {
        Ok(mut s) => Some(f(&mut s)),
        Err(_) => None,
    }
}

/// 这台机器绑定到某一池了吗？**续签路径的分岔判据**（见 `commands::ensure_fresh_token`）。
pub fn bound() -> bool {
    snapshot().0.is_some()
}

/// 当前绑定的池 uuid
pub fn uuid() -> Option<String> {
    snapshot().0
}

/// 本机删掉、还没同步给云端的账号 key（见 [`BrokerConfig::deleted_keys`]）。
fn pending_deletions() -> HashSet<String> {
    mutate(|s| s.cfg.deleted_keys.iter().cloned().collect()).unwrap_or_default()
}

/// 主列表删除账号后调一次：把该账号的身份锚点与**删除时刻**记进本机防拉回记录
/// （[`BrokerConfig::local_removed`]），绝不碰 `deleted_keys`、不改 `reviving_ids`
/// —— 云端池成员与墓碑不受主列表删除影响。
///
/// 锚点同时记 key、phone、`sub:<JWT sub>` 三种，防止池里挂打码 key 而本机算出的全号 key
/// 字符串不等导致「删了又拉回主列表」。这份记录**只喂给 [`merge_pool_items`]（本机合并）**，
/// 提交给云端的 `union_pool` 完全不读它。若用户之后又主动把同一账号加回本机，自动放行。
/// 未绑定时不记：未绑池就没有云端投影，本地删了就是删了。
pub fn note_local_removed(account: &Account) {
    if !bound() {
        return;
    }
    let mut anchors: Vec<String> = Vec::new();
    let key = item_key_of(account);
    if !key.trim().is_empty() {
        anchors.push(key);
    }
    if let Some(p) = account.phone.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        anchors.push(p.to_string());
    }
    if let Some(sub) = crate::checkin::token_subject(&account.token) {
        anchors.push(format!("sub:{sub}"));
    }
    anchors.sort();
    anchors.dedup();
    if anchors.is_empty() {
        return;
    }
    let removed_at = chrono::Utc::now().timestamp_millis();
    mutate(|s| {
        // 同一身份只留最新一次删除：旧记录的时刻更早，留着只会先被判成「已重新登录」失效，
        // 真正该生效的是这次（`removed_at` 更大，拦得更久）。
        s.cfg
            .local_removed
            .retain(|r| !r.anchors.iter().any(|a| anchors.contains(a)));
        s.cfg.local_removed.push(LocalRemoval {
            anchors: anchors.clone(),
            removed_at: Some(removed_at),
        });
        if let Err(e) = save_config(&s.dir, &s.cfg) {
            crate::logs::push(
                &s.dir,
                crate::logs::CAT_SYSTEM,
                "凭证池",
                false,
                format!("本机删除标记没能落盘：{e}（下次同步可能把这条账号拉回主列表）"),
            );
        }
    });
}

/// 一条删除记录的锚点是否命中池里这条（key / phone / `sub:` / 同身份手机号）。
fn removal_hits_item(rec: &LocalRemoval, item: &PoolItem) -> bool {
    let key = item.key.trim();
    let phone = item.phone.trim();
    let sub = crate::checkin::token_subject(&item.access_token).map(|s| format!("sub:{s}"));
    rec.anchors.iter().any(|a| {
        let a = a.trim();
        !a.is_empty()
            && (a == key
                || (!phone.is_empty() && a == phone)
                || sub.as_deref() == Some(a)
                || (!key.is_empty() && phones_same_identity(a, key))
                || (!phone.is_empty() && phones_same_identity(a, phone)))
    })
}

/// 这条删除记录此刻还拦不拦这条池条目。
///
/// 判据是**云端那张票是不是删除之后重新登录得来的**：
/// - 记录没有 `removed_at`（旧版遗留）⇒ 无从判断，视为已失效（放行一次自愈）；
/// - 云端票带 `auth_time`（用户真正完成登录的时刻）⇒ 晚于删除才算重新登录；
///   续签只换 `iat` / `updated_at`、`auth_time` 不动 ⇒ 续签不会把删掉的号放回来；
/// - 票上读不出 `auth_time`（非 JWT 票）⇒ 退回比较 `updated_at`，不比删除晚就仍拦。
fn removal_blocks_item(rec: &LocalRemoval, item: &PoolItem) -> bool {
    let Some(removed_at) = rec.removed_at else {
        return false;
    };
    let login_sec = crate::checkin::token_auth_time(&item.access_token)
        .or_else(|| crate::checkin::token_auth_time(&item.refresh_token));
    match login_sec {
        // `auth_time` 精度只到秒：同秒内先删后重登会漏判一次，下次登录才放行 —— 可接受
        Some(sec) => sec.saturating_mul(1000) <= removed_at,
        None => item.updated_at.map_or(true, |t| t <= removed_at),
    }
}

/// 一条池条目面对本机删除记录的处置结果（[`local_removal_verdict`]）。
struct LocalRemovalVerdict {
    /// 这条能不能参与本机合并
    allowed: bool,
    /// 命中的记录里已失效的下标：调用方负责把它们从配置里清掉
    stale: Vec<usize>,
}

/// 一条池条目面对本机删除记录的裁决。合并（[`merge_pool_items`]）与界面标记
/// （[`cloud_view`]）共用这一处，免得两边各写一套判据。
///
/// 按顺序：
/// 1. 没命中任何记录 ⇒ 正常合并；
/// 2. 本机已有同身份账号（用户重新登录 / 导入过）⇒ 放行，命中的记录一并失效；
/// 3. 命中的记录里只要有一条还拦（[`removal_blocks_item`]）⇒ 拦住，只清掉不拦的那些；
/// 4. 命中的都不拦（旧版遗留 / 删除后重新登录过）⇒ 放行并清掉。
fn local_removal_verdict(
    item: &PoolItem,
    removals: &[LocalRemoval],
    accounts: &[Account],
) -> LocalRemovalVerdict {
    let hits: Vec<usize> = removals
        .iter()
        .enumerate()
        .filter(|(_, r)| removal_hits_item(r, item))
        .map(|(i, _)| i)
        .collect();
    if hits.is_empty() {
        return LocalRemovalVerdict {
            allowed: true,
            stale: Vec::new(),
        };
    }
    if accounts.iter().any(|a| corresponds(a, item)) {
        return LocalRemovalVerdict {
            allowed: true,
            stale: hits,
        };
    }
    let blocking = hits.iter().any(|&i| removal_blocks_item(&removals[i], item));
    let stale = hits
        .into_iter()
        .filter(|&i| !removal_blocks_item(&removals[i], item))
        .collect();
    LocalRemovalVerdict {
        allowed: !blocking,
        stale,
    }
}

/// 判断本机某条账号是不是「云端弹窗删除的那个 key」对应的副本（按 key 或同身份 `corresponds`）。
/// 供云端页删除时同步清理主列表里来自云端的副本（云 → 主跟随），不受打码/全号 key 差异影响。
pub fn matches_cloud_key(account: &Account, key: &str) -> bool {
    let key = key.trim();
    if key.is_empty() {
        return false;
    }
    if item_key_of(account) == key {
        return true;
    }
    let from_cache = cloud_cache()
        .and_then(|c| c.items.iter().find(|i| i.key.trim() == key).cloned());
    from_cache
        .or_else(|| find_tombstone(key))
        .is_some_and(|i| corresponds(account, &i))
}

/// 当前本机防拉回记录的只读快照（[`BrokerConfig::local_removed`]）。
fn local_removed_records() -> Vec<LocalRemoval> {
    mutate(|s| s.cfg.local_removed.clone()).unwrap_or_default()
}

/// 把已失效的删除记录从配置里清掉（按内容等值匹配，幂等）。
fn forget_local_removals(stale: &[LocalRemoval]) {
    if stale.is_empty() {
        return;
    }
    let written = mutate(|s| {
        let before = s.cfg.local_removed.len();
        s.cfg.local_removed.retain(|r| !stale.contains(r));
        if s.cfg.local_removed.len() == before {
            return Ok(());
        }
        save_config(&s.dir, &s.cfg)
    });
    if let Some(Err(e)) = written {
        let dir = data_dir().unwrap_or_default();
        crate::logs::push(
            &dir,
            crate::logs::CAT_SYSTEM,
            "凭证池",
            false,
            format!("清理失效的本机删除标记失败：{e}（下次同步会再试一遍）"),
        );
    }
}

/// 只知道 key 的云端删除（「云端账号」弹窗里那条可能没有本机副本）。
/// **唯一允许写 `deleted_keys` 的入口**：只有它能产生云端墓碑。
pub fn note_deleted_key(key: &str) {
    let key = key.trim();
    if key.is_empty() {
        return;
    }
    mutate(|s| {
        if s.cfg.pool_uuid.is_none() {
            return;
        }
        let had_pending = s.cfg.deleted_keys.iter().any(|k| k == key);
        let had_local = s.cfg.local_removed.iter().any(|r| r.has_anchor(key));
        if had_pending && !had_local {
            return;
        }
        if !had_pending {
            s.cfg.deleted_keys.push(key.to_string());
        }
        s.cfg.local_removed.retain(|r| !r.has_anchor(key));
        if let Err(e) = save_config(&s.dir, &s.cfg) {
            crate::logs::push(
                &s.dir,
                crate::logs::CAT_SYSTEM,
                "凭证池",
                false,
                format!("待删除账号的标记没能落盘：{e}（下次同步可能把这条账号又带回来）"),
            );
        }
    });
}

/// 撤回一条「刚删、还没提交」的账号：恢复时要先撤掉待删除（连同本机防拉回记录），
/// 否则下一轮提交照样漏掉它 / 合并跳过它，服务端或主列表仍看不到它。
pub fn cancel_pending_deletion(key: &str) {
    let written = mutate(|s| {
        let before_pending = s.cfg.deleted_keys.len();
        let before_local = s.cfg.local_removed.len();
        s.cfg.deleted_keys.retain(|k| k.trim() != key.trim());
        s.cfg.local_removed.retain(|r| !r.has_anchor(key));
        if s.cfg.deleted_keys.len() == before_pending
            && s.cfg.local_removed.len() == before_local
        {
            return Ok(());
        }
        save_config(&s.dir, &s.cfg)
    });
    if let Some(Err(e)) = written {
        let dir = data_dir().unwrap_or_default();
        crate::logs::push(
            &dir,
            crate::logs::CAT_SYSTEM,
            "凭证池",
            false,
            format!("撤回待删除标记失败：{e}（恢复的账号可能仍被云端判成已删）"),
        );
    }
}

/// 整池提交成功后清空本机待办：云端已经按「本轮没出现」记好墓碑、也收到恢复。
fn clear_pending_changes() {
    mutate(|s| {
        if s.cfg.deleted_keys.is_empty() && s.cfg.reviving_ids.is_empty() {
            return;
        }
        s.cfg.deleted_keys.clear();
        s.cfg.reviving_ids.clear();
        let _ = save_config(&s.dir, &s.cfg);
    });
}

fn pending_revives() -> HashSet<String> {
    mutate(|s| s.cfg.reviving_ids.iter().cloned().collect()).unwrap_or_default()
}

/// 恢复时记一笔：提交前跳过这条账号的剪枝（服务端此刻还认为它是墓碑）。
pub fn note_reviving(id: &str) {
    if !bound() {
        return;
    }
    let written = mutate(|s| {
        if s.cfg.reviving_ids.iter().any(|x| x == id) {
            return Ok(());
        }
        s.cfg.reviving_ids.push(id.to_string());
        save_config(&s.dir, &s.cfg)
    });
    if let Some(Err(e)) = written {
        let dir = data_dir().unwrap_or_default();
        crate::logs::push(
            &dir,
            crate::logs::CAT_SYSTEM,
            "凭证池",
            false,
            format!("恢复账号的标记没能落盘：{e}（本轮同步可能又把它删掉）"),
        );
    }
}

/// 云端池里的一条（发给界面）：**不带令牌** —— 界面只需要认出账号、看到有效期。
#[derive(Serialize, Clone, Debug)]
pub struct CloudAccount {
    /// 跨机身份锚点（手机号 → 昵称 → 本地 id），删除 / 恢复都用它
    pub key: String,
    pub name: String,
    pub phone: String,
    /// 访问票到期：字段缺失时从票里折算（见 [`item_expiry`]）
    pub expires_at: Option<i64>,
    pub rt_expires_at: Option<i64>,
    pub updated_at: Option<i64>,
    /// 凭证被官方判死（上游 401）的时刻；非空 = 失效
    pub invalidated_at: Option<i64>,
    /// 只在「已删除」里出现
    pub deleted_at: Option<i64>,
    /// `true` = 本机主列表删过它且删除记录仍生效：**同步拉取会跳过**这一条。
    /// 该账号在别处重新登录（或本机重新加回）后自动解除，见 [`LocalRemoval`]。
    pub local_removed: bool,
}

/// `broker_cloud_snapshot` 的返回：一次读取云端池的结果（可能来自缓存）。
///
/// 这是**云端那一份**：主表里的「云端副本」是它的本地投影，两者不共享来源。
#[derive(Serialize, Clone, Debug)]
pub struct CloudSnapshot {
    pub uuid: String,
    pub accounts: Vec<CloudAccount>,
    pub deleted: Vec<CloudAccount>,
    pub version: Option<i64>,
    /// 这份读数入缓存的时刻（毫秒）
    pub fetched_at: i64,
    /// `true` = 这次没打通云端，返回的是旧缓存（原因在 `error`）
    pub stale: bool,
    pub error: Option<String>,
}

/// 最近一次直接读取的云端池：完整条目（含恢复所需的票），只在内存里。
#[derive(Clone, Debug)]
struct CloudCache {
    uuid: String,
    items: Vec<PoolItem>,
    deleted: Vec<PoolItem>,
    version: Option<i64>,
    at_ms: i64,
}

fn cloud_account(item: &PoolItem) -> CloudAccount {
    CloudAccount {
        key: item.key.clone(),
        name: if item.name.trim().is_empty() {
            item.key.clone()
        } else {
            item.name.clone()
        },
        phone: item.phone.clone(),
        expires_at: item_expiry(item),
        rt_expires_at: item.rt_expires_at,
        updated_at: item.updated_at,
        invalidated_at: item.invalidated_at,
        deleted_at: item.deleted_at,
        // 由 cloud_view 按本机删除记录填：单条转换默认不算被本机删过
        local_removed: false,
    }
}

/// 缓存 → 界面视图。
///
/// - 「本机已请求删除、还没提交」的条目先从在线列表里挡掉：不挡的话，刚点完删除
///   再打开弹窗，它又出现在云端列表里（服务端要等下一轮整池提交才记墓碑）。
/// - 在线列表每条按 [`local_removal_verdict`] 标出 `local_removed` —— 与同步合并
///   **同一套判据**，界面才能解释「云端 6 个、主列表只有 5 个」。
fn cloud_view(
    cache: &CloudCache,
    pending: &HashSet<String>,
    local_removed: &[LocalRemoval],
    local_accounts: &[Account],
    stale: bool,
    error: Option<String>,
) -> CloudSnapshot {
    let pending: HashSet<String> = pending.iter().map(|k| k.trim().to_string()).collect();
    let accounts: Vec<CloudAccount> = cache
        .items
        .iter()
        .filter(|i| i.deleted_at.is_none() && !pending.contains(i.key.trim()))
        .map(|i| {
            let mut acc = cloud_account(i);
            acc.local_removed = !local_removal_verdict(i, local_removed, local_accounts).allowed;
            acc
        })
        .collect();
    let mut deleted: Vec<CloudAccount> = cache.deleted.iter().map(cloud_account).collect();
    deleted.sort_by(|a, b| b.deleted_at.unwrap_or(0).cmp(&a.deleted_at.unwrap_or(0)));
    CloudSnapshot {
        uuid: cache.uuid.clone(),
        accounts,
        deleted,
        version: cache.version,
        fetched_at: cache.at_ms,
        stale,
        error,
    }
}

fn cloud_cache() -> Option<Arc<CloudCache>> {
    snapshot().1.cloud
}

/// 本机视角的「删除记录 + 本机账号」：给云端视图判断「这条会不会被同步跳过」，
/// 喂给 [`local_removal_verdict`] 的判据与同步合并一字不差。
fn local_view_state() -> (Vec<LocalRemoval>, Vec<Account>) {
    let removals = local_removed_records();
    let accounts = data_dir()
        .map(|d| accounts::load_accounts(&d))
        .unwrap_or_default();
    (removals, accounts)
}

/// 当前缓存对应的视图（不打网络）。没读过、或池已换绑时返回 `None`。
pub fn cached_snapshot() -> Option<CloudSnapshot> {
    let uuid = snapshot().0;
    let cache = cloud_cache()?;
    if uuid.as_deref() != Some(cache.uuid.as_str()) {
        return None;
    }
    let (local_removed, local_accounts) = local_view_state();
    Some(cloud_view(
        &cache,
        &pending_deletions(),
        &local_removed,
        &local_accounts,
        false,
        None,
    ))
}

/// 云端池的读取结果（`GET /v1/pool/{uuid}`）。
#[derive(Deserialize, Debug)]
struct PoolResp {
    #[serde(default)]
    items: Vec<PoolItem>,
    #[serde(default)]
    deleted: Vec<PoolItem>,
    #[serde(default)]
    version: i64,
    #[serde(default)]
    renewer: Option<String>,
}

/// 直接读云端那一池，**不经过本地账号列表**。
///
/// 缓存 [`CLOUD_TTL_MS`]：`force` 时照样先取网络（打开弹窗、手动同步）；
/// 打不通就回落到旧缓存（`stale = true`），连缓存都没有才报错。
pub async fn cloud_snapshot(force: bool) -> Result<CloudSnapshot, String> {
    let Some(uuid) = uuid() else {
        return Err("本机未绑定凭证池".to_string());
    };
    let cached = cloud_cache().filter(|c| c.uuid == uuid);
    let now = chrono::Utc::now().timestamp_millis();
    let (local_removed, local_accounts) = local_view_state();
    if !force {
        if let Some(c) = cached.as_ref() {
            if now - c.at_ms < CLOUD_TTL_MS {
                return Ok(cloud_view(
                    c,
                    &pending_deletions(),
                    &local_removed,
                    &local_accounts,
                    false,
                    None,
                ));
            }
        }
    }
    match request(reqwest::Method::GET, &format!("/v1/pool/{uuid}"), None).await {
        Ok(raw) => {
            let renewer_present = raw.get("renewer").is_some();
            let resp: PoolResp = serde_json::from_value(raw)
                .map_err(|e| format!("凭证管家的池内容看不懂：{e}"))?;
            let cache = Arc::new(CloudCache {
                uuid: uuid.clone(),
                items: resp.items.clone(),
                deleted: resp.deleted.clone(),
                version: Some(resp.version),
                at_ms: now,
            });
            mutate(|s| {
                s.rt.version = Some(resp.version);
                if renewer_present {
                    s.rt.renewer = resp.renewer.clone();
                    s.rt.renewer_known = true;
                }
                s.rt.cloud = Some(cache.clone());
            });
            // 墓碑快照照旧落盘：离线时换绑前的「已删除」还能恢复
            store_tombstones(resp.deleted, &resp.items);
            Ok(cloud_view(
                &cache,
                &pending_deletions(),
                &local_removed,
                &local_accounts,
                false,
                None,
            ))
        }
        Err((kind, m)) => match cached {
            Some(c) => Ok(cloud_view(
                &c,
                &pending_deletions(),
                &local_removed,
                &local_accounts,
                true,
                Some(m),
            )),
            None => Err(on_failure(kind, m)),
        },
    }
}

/// 删除成功后把缓存里那条挪进「已删除」：界面不用干等下一轮同步。
pub fn cache_mark_deleted(key: &str) {
    let key = key.trim();
    let now = chrono::Utc::now().timestamp_millis();
    mutate(|s| {
        let Some(arc) = s.rt.cloud.as_mut() else {
            return;
        };
        let cache = Arc::make_mut(arc);
        let Some(pos) = cache.items.iter().position(|i| i.key.trim() == key) else {
            return;
        };
        let mut item = cache.items.remove(pos);
        item.deleted_at = Some(now);
        cache.deleted.retain(|i| i.key.trim() != key);
        cache.deleted.insert(0, item);
    });
}

/// 恢复成功后把缓存里那条挪回「在线」：服务端要到下一轮提交才真正复活。
pub fn cache_mark_revived(key: &str) {
    let key = key.trim();
    mutate(|s| {
        let Some(arc) = s.rt.cloud.as_mut() else {
            return;
        };
        let cache = Arc::make_mut(arc);
        let Some(pos) = cache.deleted.iter().position(|i| i.key.trim() == key) else {
            return;
        };
        let mut item = cache.deleted.remove(pos);
        item.deleted_at = None;
        cache.items.retain(|i| i.key.trim() != key);
        cache.items.push(item);
    });
}

/// 取一条墓碑并把账本交给调用方（**不落盘**：账号先写成功，调用方再 [`take_tombstone`]）。
pub fn find_tombstone(key: &str) -> Option<PoolItem> {
    let lock = STATE.get()?;
    let s = lock.lock().ok()?;
    s.cfg
        .deleted_items
        .iter()
        .find(|i| i.key == key)
        .cloned()
}

/// 恢复用的墓碑：优先最近一次**直接从云端读到**的「已删除」，没有再看同步落盘的快照。
pub fn find_cloud_tombstone(key: &str) -> Option<PoolItem> {
    let key = key.trim();
    if let Some(cache) = cloud_cache() {
        if let Some(i) = cache.deleted.iter().find(|i| i.key.trim() == key) {
            return Some(i.clone());
        }
    }
    find_tombstone(key)
}

/// 按**身份**找墓碑：key 不同也可能是同一个账号（本机手机号被打码 / 换过昵称），
/// 所以除了 key 相等还认 [`tombstone_is_same`]（`sub` 优先，打码手机号兜底）。
/// 来源与 [`find_cloud_tombstone`] 一致：云端缓存优先，落盘快照兜底。
pub fn find_matching_tombstone(account: &Account) -> Option<PoolItem> {
    if let Some(cache) = cloud_cache() {
        if let Some(i) = cache.deleted.iter().find(|i| tombstone_is_same(account, i)) {
            return Some(i.clone());
        }
    }
    let lock = STATE.get()?;
    let s = lock.lock().ok()?;
    s.cfg
        .deleted_items
        .iter()
        .find(|i| tombstone_is_same(account, i))
        .cloned()
}

/// 「重新登录撞上墓碑」的身份对齐（纯函数本体，便于单测）：
/// 墓碑带着**更完整**的手机号 / 昵称时采回账号（key 跟着回到完整号码），
/// 返回应该点名的 revive key —— 是墓碑的 key，而不是本机打码手机号拼出来的 key。
/// 点错了 key 云端只会另起一行，墓碑还留在已删除里，同一个账号两边都看得见。
/// 本机手机号是**完整号码**且与墓碑不同 = 改号（换了手机号），不是打码漂移：
/// 不认领旧 key，revive 点本机 key（旧 key 的墓碑由服务端按手机号聚合收走）。
fn align_with_tombstone(account: &mut Account, tomb: &PoolItem) -> String {
    let key = tomb.key.trim();
    if key.is_empty() {
        return item_key_of(account);
    }
    let full = |s: &str| !s.trim().is_empty() && !s.contains('*');
    let account_phone = account.phone.as_deref().unwrap_or("").trim();
    if full(account_phone) && account_phone != tomb.phone.trim() {
        return item_key_of(account);
    }
    if !full(account_phone) && full(&tomb.phone) {
        account.phone = Some(tomb.phone.clone());
    }
    if !full(&account.name) && full(&tomb.name) {
        account.name = tomb.name.clone();
    }
    key.to_string()
}

/// 本地手机号 / 昵称若撞上同身份墓碑且更完整，采回墓碑的全号（纯本机字段归一）。
///
/// **不触碰任何云端状态**：不点名 revive、不撤待删除 —— 主列表导入/登录绝不复活云端墓碑。
pub fn align_local_identity_with_tombstone(account: &mut Account) {
    if let Some(tomb) = find_matching_tombstone(account) {
        align_with_tombstone(account, &tomb);
    }
}

/// 从「已删除」里移除一条（恢复成功后调）。
pub fn take_tombstone(key: &str) {
    let written = mutate(|s| {
        let before = s.cfg.deleted_items.len();
        s.cfg.deleted_items.retain(|i| i.key != key);
        if s.cfg.deleted_items.len() == before {
            return Ok(());
        }
        save_config(&s.dir, &s.cfg)
    });
    if let Some(Err(e)) = written {
        let dir = data_dir().unwrap_or_default();
        crate::logs::push(
            &dir,
            crate::logs::CAT_SYSTEM,
            "凭证池",
            false,
            format!("已删除列表落盘失败：{e}（这条可能还会出现在列表里）"),
        );
    }
}

/// 恢复后把账号登记成云端来源（否则下一轮同步会把它当成本机登录账号）。
pub fn mark_cloud_member(id: &str) {
    let written = mutate(|s| {
        if !s.cfg.cloud_ids.iter().any(|x| x == id) {
            s.cfg.cloud_ids.push(id.to_string());
        }
        s.cfg.origin_seeded = true;
        save_config(&s.dir, &s.cfg)
    });
    if let Some(Err(e)) = written {
        let dir = data_dir().unwrap_or_default();
        crate::logs::push(
            &dir,
            crate::logs::CAT_SYSTEM,
            "凭证池",
            false,
            format!("云端来源标记落盘失败：{e}（下次同步会重新判断）"),
        );
    }
}

/// 两条池条目是不是同一个账号（用于「已删除」快照去重）。
///
/// 除了 key 与 JWT `sub`，还要认**同一张票 / 同一条续签链**：手机号 / 昵称改了 key 就变了，
/// 而不透明的票读不出 `sub` —— 只比 key 会把「刚改名的那条」当成删除，列出一个重复账号。
fn same_entry(a: &PoolItem, b: &PoolItem) -> bool {
    a.key.trim() == b.key.trim()
        || (!a.access_token.trim().is_empty() && a.access_token == b.access_token)
        || (!a.refresh_token.trim().is_empty() && a.refresh_token == b.refresh_token)
        || same_subject(&a.access_token, &b.access_token)
}

/// 用本轮提交后的整池内容刷新墓碑快照。
///
/// 只留「当前没有活条目对应」的墓碑：手机号改了之后旧 key 也会成为墓碑，
/// 但它和活条目指向同一个账号，列出来只会诱导用户恢复出一个重复账号。
fn merge_tombstones(mut tombs: Vec<PoolItem>, live: &[PoolItem]) -> Vec<PoolItem> {
    tombs.retain(|t| !live.iter().any(|p| same_entry(p, t)));
    tombs.sort_by(|a, b| b.deleted_at.unwrap_or(0).cmp(&a.deleted_at.unwrap_or(0)));
    let mut seen = HashSet::new();
    tombs.retain(|t| seen.insert(t.key.clone()));
    tombs.truncate(MAX_TOMBSTONES);
    tombs
}

/// 提交成功后应落库的墓碑：服务端已有的 + 本轮从池里消失的条目。
///
/// 「本轮消失」要补进来，是因为服务端要等下一次 GET/lease 才会把它们列进 `deleted`；
/// 不补的话用户刚删就打开「已删除」会看到空列表。与 `live`（提交后的整池）有对应关系的
/// 一律不收 —— 那是手机号 / 昵称漂移留下的旧 key，不是删除。
fn tombstones_after_commit(
    server: &[PoolItem],
    sent: &[PoolItem],
    live: &[PoolItem],
    now: i64,
) -> Vec<PoolItem> {
    let mut tombs = server.to_vec();
    for item in sent {
        let still_live = live.iter().any(|p| same_entry(p, item));
        if !still_live {
            let mut t = item.clone();
            if t.deleted_at.is_none() {
                t.deleted_at = Some(now);
            }
            tombs.push(t);
        }
    }
    tombs
}

fn same_tombstones(a: &[PoolItem], b: &[PoolItem]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).all(|(x, y)| {
            x.key == y.key
                && x.name == y.name
                && x.phone == y.phone
                && x.access_token == y.access_token
                && x.deleted_at == y.deleted_at
        })
}

fn store_tombstones(tombs: Vec<PoolItem>, live: &[PoolItem]) {
    let tombs = merge_tombstones(tombs, live);
    let written = mutate(|s| {
        // 每两分钟同步一次，快照没变就别白写一次盘
        if same_tombstones(&s.cfg.deleted_items, &tombs) {
            return Ok(());
        }
        s.cfg.deleted_items = tombs;
        save_config(&s.dir, &s.cfg)
    });
    if let Some(Err(e)) = written {
        let dir = data_dir().unwrap_or_default();
        crate::logs::push(
            &dir,
            crate::logs::CAT_SYSTEM,
            "凭证池",
            false,
            format!("已删除列表落盘失败：{e}（本轮删除的账号可能暂时看不到）"),
        );
    }
}

/// 本机唯一标识（见 [`BrokerConfig::machine_id`]）。
fn machine_id() -> String {
    let Some(lock) = STATE.get() else {
        return String::new();
    };
    match lock.lock() {
        Ok(s) => s.cfg.machine_id.clone(),
        Err(_) => String::new(),
    }
}

/// 组合 id：客户端类型 + 机器唯一标识。池的 `renewer` 存的就是它。
pub fn self_id() -> String {
    format!("{CLIENT_TYPE}:{}", machine_id())
}

/// 组合 id 的短显示（界面/提示用）：保留类型，机器标识只露前 8 位。
pub fn short_self_id(id: &str) -> String {
    match id.split_once(':') {
        Some((kind, machine)) => {
            let short: String = machine.chars().take(8).collect();
            format!("{kind}:{short}")
        }
        None => id.chars().take(16).collect(),
    }
}

/// 本机「跟着池走」的账号 id 集合（来源标记，见 [`BrokerConfig::cloud_ids`]）。
fn cloud_ids() -> Vec<String> {
    let Some(lock) = STATE.get() else {
        return Vec::new();
    };
    match lock.lock() {
        Ok(s) => s.cfg.cloud_ids.clone(),
        Err(_) => Vec::new(),
    }
}

fn origin_seeded() -> bool {
    let Some(lock) = STATE.get() else {
        return false;
    };
    match lock.lock() {
        Ok(s) => s.cfg.origin_seeded,
        Err(_) => false,
    }
}

/// 本机是否已经见过「续签设备」这套机制（见 [`BrokerConfig::renewer_seen`]）。
fn renewer_seen() -> bool {
    let Some(lock) = STATE.get() else {
        return true;
    };
    match lock.lock() {
        Ok(s) => s.cfg.renewer_seen,
        Err(_) => true,
    }
}

/// 落下「已见过续签设备」这一位。落盘失败只影响下一次要不要再迁一次，不影响正确性。
fn set_renewer_seen(seen: bool) {
    let written = mutate(|s| {
        if s.cfg.renewer_seen == seen {
            return Ok(());
        }
        s.cfg.renewer_seen = seen;
        save_config(&s.dir, &s.cfg)
    });
    if let Some(Err(e)) = written {
        let dir = data_dir().unwrap_or_default();
        crate::logs::push(
            &dir,
            crate::logs::CAT_SYSTEM,
            "凭证池",
            false,
            format!("续签设备迁移标记落盘失败：{e}（下次同步会重新判断一次）"),
        );
    }
}

/// 账号来源（发给界面 / 决定续签规则）：`cloud` / `local`。
///
/// 与 [`BrokerConfig::cloud_ids`] 同源：池里收养来的才算云端。本机登录后再上传的
/// 仍是 `local` —— 否则「本地登录账号无条件续签」在绑池后就会悄悄失效。
pub fn origin_of(account: &Account) -> &'static str {
    if cloud_ids().iter().any(|id| id == &account.id) {
        "cloud"
    } else {
        "local"
    }
}

/// 这个账号在云端池里也有一条吗？（给「本地登录 + 云端」双标签用）
///
/// 判据：最近一次成功同步落下的云端活跃 key 集合（[`BrokerConfig::cloud_keys`]），
/// 且没有正等待同步给云端的删除。解绑 / 改池 / 删云端后不再为真。
/// 只影响展示，不参与续签归属（那是 `cloud_ids` 的事）。
/// 账号的 key 是否出现在云端活跃清单里、且没有待同步的删除。
fn cloud_key_listed(keys: &[String], deleted_keys: &[String], key: &str) -> bool {
    let key = key.trim();
    !key.is_empty()
        && !deleted_keys.iter().any(|d| d.trim() == key)
        && keys.iter().any(|k| k.trim() == key)
}

pub fn on_cloud(account: &Account) -> bool {
    let key = item_key_of(account);
    mutate(|s| cloud_key_listed(&s.cfg.cloud_keys, &s.cfg.deleted_keys, &key)).unwrap_or(false)
}

/// 这条账号是否已由云端池托管（池内账号只能由池的 `renewer` 续签）？
///
/// 判据同时看「收养来源 `cloud_ids`」与「云端活跃 key `cloud_keys`」：本机登录后推上池的
/// 账号 `cloud_ids` 里没有、但 `cloud_keys` 里有，照样算池托管 —— 不能只靠 `cloud_ids`
/// 把本机上传过的账号永远当成本地私有链去续签。
pub fn is_pool_managed(account: &Account) -> bool {
    if !bound() {
        return false;
    }
    let in_ids = mutate(|s| s.cfg.cloud_ids.iter().any(|id| id == &account.id)).unwrap_or(false);
    in_ids || on_cloud(account)
}

/// 记录「最近一次成功提交后云端活跃条目」的 key 集合（落盘失败下次同步会重记）。
fn set_cloud_keys(keys: Vec<String>) {
    let mut keys: Vec<String> = keys
        .into_iter()
        .map(|k| k.trim().to_string())
        .filter(|k| !k.is_empty())
        .collect();
    keys.sort();
    keys.dedup();
    let written = mutate(|s| {
        if s.cfg.cloud_keys == keys {
            return Ok(());
        }
        s.cfg.cloud_keys = keys;
        save_config(&s.dir, &s.cfg)
    });
    if let Some(Err(e)) = written {
        let dir = data_dir().unwrap_or_default();
        crate::logs::push(
            &dir,
            crate::logs::CAT_SYSTEM,
            "凭证池",
            false,
            format!("云端条目清单落盘失败：{e}（界面的云端标签可能滞后，下次同步会重新记录）"),
        );
    }
}

/// 写回来源标记 + 第一次登记的完成标志。
///
/// 落盘失败退化成「这一轮不删、下一轮再试」 —— 不拿它否掉整轮同步。
fn set_origin_state(ids: Vec<String>, seeded: bool) {
    let written = mutate(|s| {
        if s.cfg.cloud_ids == ids && s.cfg.origin_seeded == seeded {
            return Ok(());
        }
        s.cfg.cloud_ids = ids;
        s.cfg.origin_seeded = seeded;
        save_config(&s.dir, &s.cfg)
    });
    if let Some(Err(e)) = written {
        let dir = data_dir().unwrap_or_default();
        crate::logs::push(
            &dir,
            crate::logs::CAT_SYSTEM,
            "凭证池",
            false,
            format!("云端来源标记落盘失败：{e}（本机下次同步会重新登记）"),
        );
    }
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
        s.cfg.pool_uuid = uuid;
        // 来源标记只对「当前这一池」有意义：解绑 / 换池后旧的 id 集合必须作废，
        // 否则再绑回来时会把一批本来只是本机独有的账号误判成「云端已删」。
        // 下一轮同步会按新池重新登记（`origin_seeded` 一并归零）。
        s.cfg.cloud_ids.clear();
        s.cfg.origin_seeded = false;
        s.cfg.renewer_seen = false;
        // 「云端现在有哪些 key」是跟着某一池的读数：解绑 / 换池后不能留着旧池的
        s.cfg.cloud_keys.clear();
        // 「待删除 / 待恢复」和墓碑都是相对某一池的：
        // 换池后旧 key 与旧账号 id 没有意义，也不该在新池上生效
        s.cfg.deleted_keys.clear();
        s.cfg.local_removed.clear();
        s.cfg.reviving_ids.clear();
        s.cfg.deleted_items.clear();
        // 云端读数缓存跟着这一池走：换池 / 解绑后旧的「云端账号」不能再显示
        s.rt.cloud = None;
        save_config(&s.dir, &s.cfg)
    });
    match written {
        Some(Ok(())) => Ok(()),
        Some(Err(e)) => Err(format!(
            "绑定状态已在本机生效，但没能写入 {}：{e}（重启后会退回改动前的状态）",
            BROKER_FILE
        )),
        None => Err(format!("凭证池状态不可用，{} 没有改动", BROKER_FILE)),
    }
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
    /// 本机的组合 id（客户端类型 + 机器标识）
    pub self_id: String,
    /// 池上当前的续签设备；`null` 且 `renewer_known` = 确实没有设备认领
    pub renewer: Option<String>,
    /// 是否已经问过池：`false` 时界面显示「同步后可知」，不要把 null 当成「没有」
    pub renewer_known: bool,
    /// 本机是不是续签设备（只有它续签云端账号）
    pub is_renewer: bool,
    /// 取消续签的宽限截止；宽限内没有新设备，本机会自动写回去
    pub grace_until: Option<i64>,
}

pub fn status() -> BrokerStatus {
    let (uuid, rt) = snapshot();
    let self_id = self_id();
    BrokerStatus {
        bound: uuid.is_some(),
        uuid,
        version: rt.version,
        last_sync_ms: (rt.last_sync_ms > 0).then_some(rt.last_sync_ms),
        last_ok_ms: (rt.last_ok_ms > 0).then_some(rt.last_ok_ms),
        error: rt.error,
        syncing: rt.syncing,
        is_renewer: rt.renewer_known && rt.renewer.as_deref() == Some(self_id.as_str()),
        self_id,
        renewer: rt.renewer,
        renewer_known: rt.renewer_known,
        grace_until: rt.grace_until,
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
    /// 本机**签不动**的条数（票已失效，重试也是同一结论）。它不算 `failed`，
    /// 因为它不该让整池进冷却 —— 见 `sync` 里那条分支。
    #[serde(default)]
    pub blocked: usize,
    /// 因「云端已删」而从本机移除的条数（见 [`prune_cloud_gone`]）。
    #[serde(default)]
    pub pruned: usize,
    /// 本机**故意没续**的云端账号数：本机不是续签设备（或池上还没指定）。
    /// 它不算失败，也不触发冷却 —— 本来就不该由这台机器去轮换那条链。
    #[serde(default)]
    pub deferred_cloud: usize,
    pub version: Option<i64>,
    pub message: String,
}

// ── 条目 ──────────────────────────────────────────────────────────────────

/// 池里的一条账号凭证。字段名与 `Account` **故意不同**（`access_token` vs `token`）：
/// 这一层是跨机器的数据契约，不该随本地落盘模型改名而变。
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(default)]
pub struct PoolItem {
    /// 跨机身份锚点（手机号 → 昵称 → 本地 id）
    pub key: String,
    pub name: String,
    pub phone: String,
    pub access_token: String,
    pub refresh_token: String,
    pub expires_at: Option<i64>,
    pub rt_expires_at: Option<i64>,
    pub updated_at: Option<i64>,
    /// 这张云端 token 被任一客户端用出 HTTP 401 的时刻（毫秒）。非空 = 不可用：
    /// 本机不再采纳它；同一张票的提交不能洗白标记，token 不同的新凭证可以覆盖。
    pub invalidated_at: Option<i64>,
    /// 逻辑删除时间（服务端墓碑）。`items` 里不会出现；只在响应顶层的 `deleted` 里出现。
    pub deleted_at: Option<i64>,
}

fn is_full_phone(s: &str) -> bool {
    let s = s.trim();
    s.len() >= 6 && !s.contains('*') && s.bytes().all(|b| b.is_ascii_digit())
}

/// 池条目的 `phone` 字段：优先用票里 JWT `preferred_username` 给出的完整手机号，
/// 不让打码手机号污染池里的身份字段。
fn pool_phone_of(account: &Account) -> String {
    if let Some(p) = crate::checkin::token_full_phone(&account.token) {
        return p;
    }
    account.phone.clone().unwrap_or_default().trim().to_string()
}

/// 跨机认人的锚点：**JWT 完整手机号 → 非打码手机号 → 昵称 → 打码手机号 → 本地 id**。
///
/// 手机号最稳（token 会轮换、昵称会改、本地 id 每台机器都不一样），所以排第一。
/// OAuth/接口的 `phone` 可能是打码号（`173****6803`），而 JWT `preferred_username`
/// 恒为完整手机号 —— 优先取它，池 key 就永远不会在打码与全号之间来回横跳。
pub fn item_key_of(account: &Account) -> String {
    if let Some(p) = crate::checkin::token_full_phone(&account.token) {
        return p;
    }
    if let Some(p) = account.phone.as_deref().map(str::trim).filter(|s| is_full_phone(s)) {
        return p.to_string();
    }
    if !account.name.trim().is_empty() {
        return account.name.trim().to_string();
    }
    if let Some(p) = account.phone.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        return p.to_string();
    }
    account.id.clone()
}

/// 替换池里已有槽位时用的 key：绝不把已有的完整手机号 key 降级成打码 key / 昵称 key。
fn merged_item_key(existing_key: &str, account: &Account) -> String {
    let old = existing_key.trim();
    let next = item_key_of(account);
    if is_full_phone(old) && !is_full_phone(&next) {
        return old.to_string();
    }
    next
}

pub fn to_item(account: &Account) -> PoolItem {
    PoolItem {
        key: item_key_of(account),
        name: account.name.clone(),
        phone: pool_phone_of(account),
        access_token: account.token.clone(),
        refresh_token: account.refresh_token.clone().unwrap_or_default(),
        // 上传**推得出的**到期，而不是本地那个可能为空白的字段：`expires_at: null`
        // 到了别的机器上就是「永不续签」，而真实寿命一直写在这张票里。
        expires_at: acct_expiry(account),
        rt_expires_at: account.rt_expires_at,
        updated_at: Some(chrono::Utc::now().timestamp_millis()),
        invalidated_at: account.invalidated_at,
        deleted_at: None,
    }
}

/// 本账号的到期时间：字段优先，空了就从票里的 JWT `exp` 折算（见 `refresh::expiry_ms`）。
fn acct_expiry(account: &Account) -> Option<i64> {
    crate::refresh::expiry_ms(account.expires_at, &account.token)
}

/// 池里那一条的到期时间，判据同 [`acct_expiry`]。
///
/// 别的机器（或更早版本的我们）上传的条目可能是 `"expires_at": null`，
/// 而票是完整的 —— 那种 null 不是「永不过期」，也不是「已过期」，只是**没带上**。
fn item_expiry(item: &PoolItem) -> Option<i64> {
    crate::refresh::expiry_ms(item.expires_at, &item.access_token)
}

/// 池里的一条 → 本机新账号（本地还没有这个 key 时用）
pub fn account_from_item(item: &PoolItem) -> Account {
    let name = if item.name.trim().is_empty() {
        format!(
            "账号-{}",
            &item.key.chars().take(6).collect::<String>()
        )
    } else {
        item.name.clone()
    };
    Account {
        id: uuid::Uuid::new_v4().to_string(),
        name,
        phone: Some(item.phone.clone()).filter(|s| !s.trim().is_empty()),
        token: item.access_token.clone(),
        refresh_token: Some(item.refresh_token.clone()).filter(|s| !s.trim().is_empty()),
        expires_at: item.expires_at,
        rt_expires_at: item.rt_expires_at,
        base_url: None,
        created_at: chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string(),
        last: None,
        checked_today: None,
        invalidated_at: item.invalidated_at,
        renew_blocked_until: None,
    }
}

/// 池里那一条是否**严格新于**本机这一条 —— [`adopt`] 用的判据（云端 → 本地方向）。
///
/// 两个方向必须共用同一套新序判据（这里是对称的两条：[`cloud_is_newer`] / [`local_is_newer`]）：
/// 各写一套就会出现「A 看 B 更新、B 看 A 也更新」，两台机器每轮同步都改一次整池版本、永不收敛。
///
/// 「读不出到期」不等于「更旧」：一侧读得出、另一侧读不出时，读得出的算新；
/// 两侧都读不出（不透明票又没带到期字段）就**谁也不许盖谁**，来历不明的不算更新。
/// 两张票是不是同一个账号签出来的（JWT `sub` 相同）。
///
/// 手机号是池条目的 key，但客户端会把手机号打码（`138****0000`），而池里那条仍是
/// 完整号码 —— 只比 key 会把同一个账号拆成「本机一条 + 池里一条」，
/// 表现为**点一次导入出现两条，一真一假**。`sub` 是唯一能穿透打码的身份锚点。
fn same_subject(a: &str, b: &str) -> bool {
    match (
        crate::checkin::token_subject(a),
        crate::checkin::token_subject(b),
    ) {
        (Some(x), Some(y)) => x == y,
        _ => false,
    }
}

/// 手机号同身份：完全相等，或一边是**打码**号码（`176****5984`）、另一边是完整号码
/// 且所有非星号位一致。打码是展示层产物，同一账号在两台机器上可能一个带完整号码、
/// 一个带打码 —— 只按字符串比会把同一人拆成两个 key（`item_key_of` 的 key 就会分叉）。
/// 两个都是完整号码时必须严格相等：数字不同就是不同账号，不做任何模糊。
fn phones_same_identity(a: &str, b: &str) -> bool {
    let (x, y) = (a.trim(), b.trim());
    if x.is_empty() || y.is_empty() {
        return false;
    }
    if x == y {
        return true;
    }
    if x.len() != y.len() || (!x.contains('*') && !y.contains('*')) {
        return false;
    }
    x.bytes()
        .zip(y.bytes())
        .all(|(p, q)| p == q || p == b'*' || q == b'*')
}

/// 这条墓碑和本机账号是同一个账号吗？`sub` 都读得出时以 `sub` 为准（唯一精确锚点）；
/// 有一侧读不出（不透明票 / 空票）才退回手机号同身份 —— 打码号码有碰撞空间，不单独定身份。
fn tombstone_is_same(account: &Account, tomb: &PoolItem) -> bool {
    match (
        crate::checkin::token_subject(&account.token),
        crate::checkin::token_subject(&tomb.access_token),
    ) {
        (Some(x), Some(y)) => x == y,
        _ => phones_same_identity(
            account.phone.as_deref().unwrap_or(""),
            &tomb.phone,
        ),
    }
}

fn cloud_is_newer(item: &PoolItem, account: &Account) -> bool {
    // 先用 `iat`（签发时间）判：同一账号换票时它单调递增，而 `exp` 会骗人 ——
    // 已被顶掉的死票常把 `exp` 写得更晚（09-28 那张 exp 11-22 比 10-24 新票的 11-21 还晚），
    // 按 exp 判就会拿死票盖掉活票。
    match (
        crate::checkin::token_issued_at(&item.access_token),
        crate::checkin::token_issued_at(&account.token),
    ) {
        (Some(p), Some(l)) if p != l => return p > l,
        _ => {}
    }
    match (item_expiry(item), acct_expiry(account)) {
        (Some(p), Some(l)) => p > l,
        (Some(_), None) => true,
        _ => false,
    }
}

/// 本机这一条是否**严格新于**池里那一份 —— [`cloud_is_newer`] 的反方向，供本地 → 云端回写用。
fn local_is_newer(account: &Account, item: &PoolItem) -> bool {
    match (
        crate::checkin::token_issued_at(&account.token),
        crate::checkin::token_issued_at(&item.access_token),
    ) {
        (Some(l), Some(p)) if l != p => return l > p,
        _ => {}
    }
    match (acct_expiry(account), item_expiry(item)) {
        (Some(l), Some(p)) => l > p,
        (Some(_), None) => true,
        _ => false,
    }
}

/// 本机这一条现在还能用吗？
///
/// 不可用 = 已经救不回来：被官方判死（`invalidated_at`），或者有续签链但链本身过期，
/// 或者没有续签链、access token 又已经过期。**「不知道」不算不可用** ——
/// 到期时间读不出来时宁可当它还有效，也别拿一句猜测把它换掉。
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
        return !crate::refresh::rt_is_expired(
            account.refresh_token.as_deref(),
            account.rt_expires_at,
            now,
        );
    }
    acct_expiry(account).map(|exp| exp > now).unwrap_or(true)
}

/// 池里那一条现在还能用吗？判据与 [`account_usable`] 对称（含 `invalidated_at` 判死标记）。
fn item_usable(item: &PoolItem, now: i64) -> bool {
    if item.access_token.trim().is_empty() || item.invalidated_at.is_some() {
        return false;
    }
    if !item.refresh_token.trim().is_empty() {
        return !crate::refresh::rt_is_expired(
            Some(item.refresh_token.as_str()),
            item.rt_expires_at,
            now,
        );
    }
    item_expiry(item).map(|exp| exp > now).unwrap_or(true)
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

/// 打码 → 完整：票里 JWT `preferred_username` 有完整手机号时优先用它纠正本机打码号；
/// 其次池条目带**同一身份**的完整手机号时采回。完整号码之间不互改（改号除外）。
fn converge_phone(account: &mut Account, item: &PoolItem) -> bool {
    let cur = account.phone.as_deref().unwrap_or("").trim().to_string();
    if let Some(jwt_full) = crate::checkin::token_full_phone(&item.access_token) {
        if jwt_full != cur {
            account.phone = Some(jwt_full);
            return true;
        }
        return false;
    }
    let item_phone = item.phone.trim();
    if item_phone.is_empty()
        || item_phone.contains('*')
        || item_phone == cur
        || !phones_same_identity(item_phone, &cur)
    {
        return false;
    }
    account.phone = Some(item.phone.clone());
    true
}

/// 把池里那一条采纳到本地账号上。返回是否真的改动了。
///
/// **单链轮换的铁律**：官方每换一次票，旧 AT 立刻被踢下线（哪怕它的 `exp` 还有二十多天）。
/// 所以池里那份**更新**（`iat` 更晚）时，本机无论当初是本地登录还是云端收养，都必须换血
/// 拿池里的新票 —— 过去「本地登录可用就拒绝云端覆盖」会让本机抱着已被顶死的旧 AT 用到天荒地老，
/// 还会把它当成本地权威再盖回池里。
///
/// 其余两条不变：
/// - 池里那份不可用（判死 / RT 过期 / 无链又已过期）：整个跳过，不换血也不补票；
/// - 本机不可用、池里可用：无条件换血救场；不满足覆盖时只补缺失字段并纠正打码手机号。
fn adopt(account: &mut Account, item: &PoolItem, now: i64) -> bool {
    let has_token = !item.access_token.trim().is_empty() || !item.refresh_token.trim().is_empty();
    if !has_token {
        // 空 / 纯空白 token 一律忽略：采纳它等于把账号弄成登录不上
        return false;
    }
    let differs = item.access_token.trim() != account.token
        || (!item.refresh_token.trim().is_empty()
            && item.refresh_token.trim() != account.refresh_token.as_deref().unwrap_or("").trim());
    if !item_usable(item, now) {
        return false;
    }
    let account_ok = account_usable(account, now);
    let overwrite = !account_ok || cloud_is_newer(item, account);
    if !(overwrite && differs) {
        let mut touched = false;
        if account.refresh_token.is_none() && !item.refresh_token.trim().is_empty() {
            account.refresh_token = Some(item.refresh_token.clone());
            if account.rt_expires_at.is_none() {
                account.rt_expires_at =
                    crate::refresh::rt_token_expiry_ms(item.refresh_token.trim())
                        .or(item.rt_expires_at);
            }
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
        if converge_phone(account, item) {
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
    account.expires_at = item
        .expires_at
        .or_else(|| item_expiry(item))
        .or(account.expires_at);
    // RT 换血时过期时间跟着换：以票面 `exp` 为准，没有才用池里那条的字段 ——
    // 不能把本机旧链的过期时间无条件留在新链上。
    account.rt_expires_at = crate::refresh::rt_token_expiry_ms(item.refresh_token.trim())
        .or(item.rt_expires_at)
        .or(account.rt_expires_at);
    // 新票在手：本机的活性/冷却标记一并清掉 —— 换血本身就是对死锁的解除
    account.invalidated_at = None;
    account.renew_blocked_until = None;
    if account.phone.is_none() && !item.phone.trim().is_empty() {
        account.phone = Some(item.phone.clone());
    }
    converge_phone(account, item);
    if account.name.trim().is_empty() && !item.name.trim().is_empty() {
        account.name = item.name.clone();
    }
    true
}

/// 本机这一条对得上池里的某一条吗？认人规则与 [`merge_into`] 一致（key 相等，或 JWT `sub`
/// 相同），另加一条 refresh token 相同 —— 它只在「票刚在本机轮换过、手机号又漂移了」这种
/// 两边都认不出的窄缝里兜底。剪枝方向宁可多留：多留一条下一轮还能再判，误删一条就没了。
fn corresponds(account: &Account, item: &PoolItem) -> bool {
    let key = item_key_of(account);
    let rt = account.refresh_token.as_deref().unwrap_or("").trim();
    (!item.key.trim().is_empty() && key == item.key.trim())
        || same_subject(&account.token, &item.access_token)
        || (!rt.is_empty() && rt == item.refresh_token.trim())
        || phones_same_identity(account.phone.as_deref().unwrap_or(""), &item.phone)
}

/// 云端已删 → 本机跟着删。返回被删账号的名字（给日志用）。
///
/// **只对来源标记是「云端」的账号生效**，本地独有的一条都不碰；也**只在抢到闸之后调用** ——
/// 那时手里的 `items` 才是整池的权威快照。抢闸被拒 / 打不通时一律不删：没有快照就删人
/// 等于瞎删。
///
/// 「池里还在」的判据与 [`merge_into`] 完全一致：宁可多留一条（下一轮再判），
/// 也不能把一条还在池里的账号误删。
fn prune_cloud_gone(
    accounts: &mut Vec<Account>,
    cloud_ids: &HashSet<String>,
    items: &[PoolItem],
    protected: &HashSet<String>,
) -> Vec<String> {
    // **空快照一律不剪**：池子合法为空只会发生在「本机已经把账号删光」之后，
    // 而服务端读出口对坏 JSON / 坏条目是静默当空池（见 cred-broker README）——
    // 那种「空」不能拿来当删除全部本机账号的依据。
    if items.is_empty() {
        return Vec::new();
    }
    let mut removed = Vec::new();
    accounts.retain(|a| {
        // 刚从墓碑恢复、还没提交的账号：服务端此刻的快照里当然没有它，不能据此删
        if protected.contains(&a.id) || !cloud_ids.contains(&a.id) {
            return true;
        }
        let present = items.iter().any(|i| corresponds(a, i));
        if !present {
            removed.push(a.name.clone());
        }
        present
    });
    removed
}

/// 云端墓碑 → 本机跟着删。返回被删账号的名字（给日志用）。
///
/// 服务端的逻辑删除会在响应顶层的 `deleted` 里带上墓碑；**不能靠「live 快照里没有」来剪**
/// 唯一一个池被删到一条不剩的情形 —— 那时 live 是空集，而 `prune_cloud_gone` 出于
/// 「空快照不剪」的安全阀（防坏 JSON 被读成空池）什么都不会删，于是本机那些账号
/// 会被下一轮并集又传回云端，删除等于没发生。墓碑是**明确的删除证据**，所以照剪。
///
/// 判据与合并一致（key / JWT sub / RT），且**只动来源标记是「云端」的账号**。
fn prune_cloud_deleted(
    accounts: &mut Vec<Account>,
    cloud_ids: &HashSet<String>,
    deleted: &[PoolItem],
    live: &[PoolItem],
    protected: &HashSet<String>,
) -> Vec<String> {
    if deleted.is_empty() {
        return Vec::new();
    }
    let mut removed = Vec::new();
    accounts.retain(|a| {
        // 恢复中、或本机来源的账号，一律不跟着墓碑删
        if protected.contains(&a.id) || !cloud_ids.contains(&a.id) {
            return true;
        }
        // 同一账号还有活条目（手机号 / 昵称漂移后旧 key 留下的墓碑、或别的机器刚恢复），
        // 不是「被删了」，不能连坐
        let gone = deleted.iter().any(|i| corresponds(a, i))
            && !live.iter().any(|i| corresponds(a, i));
        if gone {
            removed.push(a.name.clone());
        }
        !gone
    });
    removed
}

/// 把「这一轮池快照里确实有的本机账号」登记为云端来源（按本机 id）。
///
/// 这是老版本账号的**迁移入口**：升级前没有来源标记，第一次同步时池里有什么就登记什么，
/// 只加不减 —— 池里没有的本机账号保持「本地」，永远不会被这条规则删掉。
fn note_cloud_members(
    accounts: &[Account],
    items: &[PoolItem],
    cloud_ids: &mut HashSet<String>,
) {
    for a in accounts {
        if items.iter().any(|i| corresponds(a, i)) {
            cloud_ids.insert(a.id.clone());
        }
    }
}

/// 合并之后：**本轮才出现的账号**才算「从池里收养的」，登记成云端来源。
///
/// 不能拿「池里有这个 key」当判据：本机登录后上传的账号也在池里，那样它会在下一次
/// 同步丢掉本地身份，绑池后就不再无条件续签了。`before` 是合并前的本机 id 集合。
fn note_adopted(accounts: &[Account], before: &HashSet<String>, cloud_ids: &mut HashSet<String>) {
    for a in accounts {
        if !before.contains(&a.id) {
            cloud_ids.insert(a.id.clone());
        }
    }
}

/// 本轮**只用于本地合并**的池快照：在完整活条目上滤掉主列表删掉的账号（按同身份删除记录），
/// 防止同步把它们拉回本机主列表。返回 `(可合并条目, 失效记录下标)`。
///
/// **主 → 云隔离铁律**：这份过滤结果只喂给 [`merge_into`]；提交给云端的 `union_pool`
/// 用的是**未过滤 `local_removed` 的 `live_items`**，因此主列表删掉的账号在池里原样保留。
/// 放行 / 拦截判据收在 [`local_removal_verdict`]：本机已有同身份账号、或该账号删除后
/// 在别处重新登录过，都不再拦截 —— 命中的记录同时失效（下标随第二个返回值带出，
/// 由调用方从配置里清掉）。
fn merge_pool_items(
    live_items: &[PoolItem],
    local_removed: &[LocalRemoval],
    accounts: &[Account],
) -> (Vec<PoolItem>, Vec<usize>) {
    let mut items = Vec::new();
    let mut stale: HashSet<usize> = HashSet::new();
    for item in live_items {
        let v = local_removal_verdict(item, local_removed, accounts);
        if v.allowed {
            items.push(item.clone());
        }
        stale.extend(v.stale);
    }
    let mut stale: Vec<usize> = stale.into_iter().collect();
    stale.sort_unstable();
    (items, stale)
}

/// 把池里那份并进本机账号：**并集** —— 本地独有的账号一个都不删。
/// 池里已失效的条目自动跳过（既不为它建新账号，也不拿它补字段）。返回改动的条目数。
fn merge_into(accounts: &mut Vec<Account>, items: &[PoolItem], now: i64) -> usize {
    let mut changed = 0;
    for item in items {
        if item.key.trim().is_empty() {
            continue;
        }
        // 墓碑不是账号。正常路径上服务端把它们放在 `deleted` 里、不会进 `items`，
        // 这里再挡一次：哪怕调用方传错了列表，也不能让一条已删账号被「收养」回来。
        if item.deleted_at.is_some() {
            continue;
        }
        // 云端已判死：**所有**持有同一张票的本地账号一并标死（本地若有重复副本不能漏标）；
        // 不同 token 的活票不标，留给回写方向覆盖云端那条。
        if item.invalidated_at.is_some() {
            for a in accounts.iter_mut().filter(|a| same_pool_token(a, item)) {
                if a.invalidated_at.is_none() {
                    a.invalidated_at = item.invalidated_at;
                    changed += 1;
                }
            }
            continue;
        }
        // 失效条目连「建新账号」都不做：否则本机凭空多出一条签不动的账号，
        // 界面上看着像有、续签时才发现是死的。
        if !item_usable(item, now) {
            continue;
        }
        match accounts
            .iter_mut()
            .find(|a| item_key_of(a) == item.key.trim() || corresponds(a, item))
        {
            Some(a) => {
                if adopt(a, item, now) {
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

/// 这张本地票**允许回写**云端吗（sync ④ 的守卫）。
///
/// 已被官方接口判死（`invalidated_at` 有值）的票绝不进池：`expires_at` 比较分不清
/// 「更新的轮换」和「到期时间声明得更晚、但已被吊销的死票」，放行会把死票盖在活票上、
/// 污染所有绑池机器（2026-10-08 事故里最危险的一半）。
fn write_back_allowed(account: &Account) -> bool {
    account.invalidated_at.is_none()
}

/// 本地 → 云端：本机这份该不该盖掉池里那条？
///
/// 与 [`adopt`] 同一套对称规则，彻底废除「本地登录无条件覆盖云端」的旧特权：
/// - 本机死标 / 不可用：绝不回写（死票一旦进池污染所有绑池机器）；
/// - 云端已被判死：只有**不同 token** 的可用本地票能覆盖（同一张票洗不白死标）；
/// - 云端不可用而本机可用：允许救场覆盖；
/// - 两边都可用：只有 `local_is_newer`（`iat` 严格更新，比如刚续签 / 刚 OAuth 登录）才回写。
///   旧副本绝不能把别的机器刚续出来的新链盖回去。
fn should_upload(account: &Account, item: &PoolItem, now: i64) -> bool {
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

/// 池里找与某本机账号对应的槽位（与合并/认人同一套判据，**不只用精确 key**）。
/// 过去续签后回写和墓碑拦截只按 `key` 字符串找，打码/全号不一致就会漏掉原槽位另插一行。
fn pool_slot_of(pool: &[PoolItem], acct: &Account) -> Option<usize> {
    pool.iter().position(|i| corresponds(acct, i))
}

/// 提交给管家的整池内容 = **云端那份 ∪ 本机账号**，返回 `(整池, 替换覆盖的条数)`。
///
/// 不能只拿云端那份起步：`PUT` 是**整池替换**，漏掉「本机有、池里没有」的账号，就等于
/// 把并集悄悄缩回云端那一份。所有回写都按身份槽位对齐，一个账号在池里只留一行。
fn union_pool(cloud: &[PoolItem], local: &[Account], now: i64) -> (Vec<PoolItem>, usize) {
    // 墓碑一律不带回云端：`PUT` 是整池替换，把墓碑原样传回去等于复活它。
    let mut pool: Vec<PoolItem> = cloud
        .iter()
        .filter(|i| i.deleted_at.is_none())
        .cloned()
        .collect();
    let mut replaced = 0usize;
    for acct in local {
        let key = item_key_of(acct);
        if key.trim().is_empty() {
            continue;
        }
        match pool_slot_of(&pool, acct) {
            Some(idx) => {
                // 注意：绝不把本机主列表上的 `invalidated_at` 死标借 PUT 写进池里 ——
                // 云端判死只走「本地票与云端票实时比对一致 → /invalidate」通道，
                // 本机视角的旧死标/误判不允许污染云端账号。
                if should_upload(acct, &pool[idx], now) {
                    let merged_key = merged_item_key(&pool[idx].key, acct);
                    pool[idx] = to_item(acct);
                    pool[idx].key = merged_key;
                    replaced += 1;
                } else {
                    // 不换票也顺手把池里打码的 phone 字段补全（不动 token / updated_at）。
                    let full = pool_phone_of(acct);
                    if is_full_phone(&full) && pool[idx].phone.trim().contains('*') {
                        pool[idx].phone = full;
                    }
                }
            }
            // 死票不进池：本机不可用的账号不新增云端条目。
            None => {
                if account_usable(acct, now) {
                    pool.push(to_item(acct));
                }
            }
        }
    }
    (pool, replaced)
}

/// 本轮**不能回传**的 key：云端墓碑里有、又不是这次显式恢复的。
///
/// 服务端从 2026-11-27 起把墓碑粘住：`PUT` 里出现墓碑 key 不再自动复活，必须列进
/// `revive`。把这类 key 从提交正文里剔掉有两层作用 —— 一是不去撞服务端的闸，二是
/// 本机「已删除」快照不会因为正文里带着它就误以为已经复活（[`merge_tombstones`]
/// 只按活条目清墓碑）。
fn blocked_uploads(deleted: &[PoolItem], revive_keys: &HashSet<String>) -> HashSet<String> {
    deleted
        .iter()
        .map(|i| i.key.trim().to_string())
        .filter(|k| !k.is_empty() && !revive_keys.contains(k))
        .collect()
}

/// 本地账号是否应当用新票直接覆盖同身份云端墓碑：
/// - 本机账号当前可用（未判死、票未过期）；
/// - 本地票的 `iat` **严格新于**墓碑里那张票（刚 OAuth 登录 / 新导入的新票）；
///   `iat` 读不出（非 JWT 票）时要求 token 字符串本身不同（确实换了票）。
///
/// 反过来，本机**残留的同一张或更旧的票**不算覆盖 —— 否则别处刚在云端删掉的账号，
/// 会被另一台没删干净旧副本的机器在下一次自动同步里悄悄复活（跨设备复活事故）。
fn local_overrides_tomb(account: &Account, tomb: &PoolItem, now: i64) -> bool {
    if !account_usable(account, now) {
        return false;
    }
    let key = item_key_of(account);
    let hit = tomb.key.trim() == key.trim() || tombstone_is_same(account, tomb);
    if !hit {
        return false;
    }
    match (
        crate::checkin::token_issued_at(&account.token),
        crate::checkin::token_issued_at(&tomb.access_token),
    ) {
        (Some(l), Some(t)) => l > t,
        _ => !account.token.trim().is_empty() && account.token.trim() != tomb.access_token.trim(),
    }
}

/// 本轮要显式复活的墓碑 key（传给服务端 `revive` 字段）：
/// 1. **云端页点了恢复**的账号（`reviving_ids`）—— 无条件复活对应同身份墓碑；
/// 2. **本地新增/新登录账号同步**时，本机票比同身份墓碑票更新（[`local_overrides_tomb`]）——
///    用新票直接覆盖云端墓碑。
///
/// 除本机 `item_key_of` 外同时带上同身份墓碑自身的 `t.key`，防全号/打码 key 不同漏点。
/// 排序去重只是为了让提交正文稳定、日志好对；服务端按集合用。
fn revive_keys_of(accounts: &[Account], reviving: &HashSet<String>, tombs: &[PoolItem], now: i64) -> Vec<String> {
    let mut keys: Vec<String> = Vec::new();
    for a in accounts {
        let manual = reviving.contains(&a.id);
        for t in tombs {
            let tk = t.key.trim();
            if manual && (tombstone_is_same(a, t) || tk == item_key_of(a).trim()) {
                if !tk.is_empty() {
                    keys.push(tk.to_string());
                }
            }
            if local_overrides_tomb(a, t, now) {
                if !tk.is_empty() {
                    keys.push(tk.to_string());
                }
                let k = item_key_of(a).trim().to_string();
                if !k.is_empty() {
                    keys.push(k);
                }
            }
        }
        if manual {
            let k = item_key_of(a).trim().to_string();
            if !k.is_empty() {
                keys.push(k);
            }
        }
    }
    keys.sort();
    keys.dedup();
    keys
}

/// 本轮点名复活的条目，提交前把 `pool` 里对应行的 key 对齐到墓碑原 key：
/// 服务端 `insertItems` 按主键写活行（`deleted_at = NULL`），key 相同才能**原位覆盖墓碑那一行**，
/// 不另起新行、也不依赖手机号聚合兜底（`item.phone` 仍保留本机全号手机号，号码信息不丢）。
fn align_pool_keys_to_revive_tombs(pool: &mut [PoolItem], tombs: &[PoolItem], revive_set: &HashSet<String>) {
    for t in tombs {
        let tk = t.key.trim();
        if tk.is_empty() || !revive_set.contains(tk) {
            continue;
        }
        if pool.iter().any(|p| p.key.trim() == tk) {
            continue;
        }
        if let Some(dst) = pool.iter_mut().find(|p| {
            (!p.phone.trim().is_empty() && phones_same_identity(&p.phone, &t.phone))
                || (!t.phone.trim().is_empty() && p.key.trim() == tk)
        }) {
            dst.key = tk.to_string();
        }
    }
}

/// 单链唯一续签者规则：池内账号只能由池的 `renewer` 续签；本机独有（不在池里）的账号本机自己续。
/// 与账号来源无关 —— 本机登录但已入池的账号同样服从池 `renewer`，不再享「本地登录特权」。
fn can_renew_locally(in_pool: bool, may_renew_cloud: bool) -> bool {
    !in_pool || may_renew_cloud
}

/// 在池快照里找对应活条目（按身份 `corresponds`，不只看 key 字符串）。
fn pool_item_for_account<'a>(items: &'a [PoolItem], acct: &Account) -> Option<&'a PoolItem> {
    items.iter().find(|i| i.deleted_at.is_none() && corresponds(acct, i))
}

/// 本机这条账号是否被云端墓碑拦住回传（任一匹配的同身份墓碑没被点名复活，或主 key 在 `blocked_uploads` 里）。
/// 按 key 相等或墓碑同身份判定；本机这条明确在恢复名单里时不拦。
fn lease_tomb_blocked(tombs: &[PoolItem], acct: &Account, revive_set: &HashSet<String>) -> bool {
    let key = item_key_of(acct);
    tombs.iter().any(|t| {
        let hit = t.key.trim() == key.trim() || tombstone_is_same(acct, t);
        hit && !revive_set.contains(t.key.trim()) && !revive_set.contains(key.trim())
    })
}

/// 把一份云端快照（`items` 活条目、`deleted` 墓碑）合并进本机 `accounts`：
/// 剪枝（只动 `cloud_ids` 里标记为云端的账号）→ 并集合并 → 维护 `cloud_ids` 来源标记。
/// GET 只读拉取与抢闸后拿到租约快照都调用它，保证两条路径的本地合并规则一字不差。
fn apply_pool_snapshot(
    dir: &Path,
    accounts: &mut Vec<Account>,
    items: &[PoolItem],
    deleted: &[PoolItem],
    pending: &HashSet<String>,
    local_removed: &[LocalRemoval],
    reviving: &HashSet<String>,
    cloud: &mut HashSet<String>,
    already_seeded: bool,
    now: i64,
) -> (usize, usize) {
    let live_items: Vec<PoolItem> = items
        .iter()
        .filter(|i| i.deleted_at.is_none() && !pending.contains(i.key.trim()))
        .cloned()
        .collect();
    let (merge_items, stale_removals) = merge_pool_items(&live_items, local_removed, accounts);
    if !stale_removals.is_empty() {
        // 失效的删除记录（旧版遗留 / 删除后别处重新登录 / 本机已加回）清掉：
        // 留着只会让下一条对不上的记录继续误导判断；清掉后同步与界面标记看到的是同一份状态。
        let gone: Vec<LocalRemoval> = stale_removals
            .iter()
            .filter_map(|&i| local_removed.get(i).cloned())
            .collect();
        let labels: Vec<String> = gone
            .iter()
            .map(LocalRemoval::label)
            .filter(|s| !s.is_empty())
            .collect();
        forget_local_removals(&gone);
        crate::logs::push(
            dir,
            crate::logs::CAT_SYSTEM,
            "凭证池",
            true,
            format!(
                "解除本机删除标记（账号删除后在别处重新登录过，或本机已重新加回）：{}",
                labels.join("、")
            ),
        );
    }
    let mut pruned_names = prune_cloud_deleted(accounts, cloud, deleted, &live_items, reviving);
    pruned_names.extend(prune_cloud_gone(accounts, cloud, &live_items, reviving));
    let before_merge: HashSet<String> = accounts.iter().map(|a| a.id.clone()).collect();
    let merged = merge_into(accounts, &merge_items, now);
    if already_seeded {
        note_adopted(accounts, &before_merge, cloud);
    } else {
        note_cloud_members(accounts, &live_items, cloud);
    }
    cloud.retain(|id| accounts.iter().any(|a| &a.id == id));
    if !pruned_names.is_empty() {
        crate::logs::push(
            dir,
            crate::logs::CAT_SYSTEM,
            "凭证池",
            true,
            format!(
                "云端凭证池里已经没有这些账号，本机按来源标记一并删除：{}",
                pruned_names.join("、")
            ),
        );
    }
    (merged, pruned_names.len())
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
            if let Ok(o) = std::process::Command::new("hostname").output() {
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

/// 向管家上报这张云端 token 判死（**私有出口**：只由下面的统一判死流程在
/// 「本地票与云端票一致」确认后调用，其它代码一律不许裸调上报）。
///
/// 尽力而为：打不通只落一条系统日志，不影响本机。按 `access_token` 精确匹配 ——
/// 池里这张票的 key 可能因手机号补齐 / 改号漂移，不能拿 key 当锚点；云端已换成新票时
/// 服务端匹配 0 条、不动任何东西。
async fn report_invalid_token(token: &str) {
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
            crate::logs::push(
                &dir,
                crate::logs::CAT_SYSTEM,
                "凭证池",
                false,
                format!("上报云端 token 判死失败（本机已标死，下轮整池同步会把标记带上去）：{msg}"),
            );
        }
    }
}

/// 判死对比时的云端票据来源（三态必须分开，不能混成一个 `Option`）：
/// - `Unbound`：未绑池（纯单机），没有云端票可比，本地 401 照常本地判死、不上云；
/// - `Snapshot`：实时拉到了云端池快照，可以逐账号核对本地票与云端票；
/// - `Unavailable`：已绑池但实时快照拉不到 —— **无法确认票一致，一律不写死亡标志**。
#[derive(Debug)]
enum CloudTickets {
    Unbound,
    Snapshot(Vec<PoolItem>),
    Unavailable,
}

/// 401 判死的唯一判定核心（纯函数，只改内存 `accounts`）。
///
/// **写本地死亡标志前，先对比本地票与云端池里该账号的票，一致才写入**：
/// - 未绑池：直接写本地 `invalidated_at`，不上报云端；
/// - 云端快照拉不到：不写、不上报（宁可下轮再判，也不误标）；
/// - 池里没有此账号（本地独有）：写本地 `invalidated_at`，不上报（云端本来没这张票）；
/// - 池里有此账号：仅当 [`same_pool_token`]（access_token 精确一致）才写本地 `invalidated_at`；
///   云端票与本地不同说明云端已换新票，本机旧票的 401 不写死标、也不上报全池。
///
/// 返回 `(本地是否有改动, 需上报云端的 token 列表, 被拦下未标死的账号数)`。
/// 只对**本次新标死**且云端尚未标死的票产出上报 token：已标死的票不再重复刷 `/invalidate`
/// （万一此前上报没发出去，下轮整池同步的 `union_pool` 会把本地 `dead_at` 带给同 token 的云端条目）。
fn apply_rejections_with_cloud(
    accounts: &mut [Account],
    rejected: &std::collections::BTreeSet<String>,
    cloud: &CloudTickets,
    now: i64,
) -> (bool, Vec<String>, usize) {
    let mut changed = false;
    let mut to_report = std::collections::BTreeSet::new();
    let mut skipped = 0;
    for a in accounts.iter_mut() {
        let tok = a.token.trim();
        if tok.is_empty() || !rejected.contains(tok) || a.invalidated_at.is_some() {
            continue;
        }
        let allow_report = match cloud {
            CloudTickets::Unbound => Some(false),
            CloudTickets::Unavailable => {
                skipped += 1;
                None
            }
            CloudTickets::Snapshot(items) => {
                match items.iter().find(|i| i.deleted_at.is_none() && corresponds(a, i)) {
                    Some(item) if same_pool_token(a, item) => Some(item.invalidated_at.is_none()),
                    Some(_) => {
                        skipped += 1;
                        None
                    }
                    None => Some(false),
                }
            }
        };
        if let Some(report_cloud) = allow_report {
            a.invalidated_at = Some(now);
            changed = true;
            if report_cloud {
                to_report.insert(tok.to_string());
            }
        }
    }
    (changed, to_report.into_iter().collect(), skipped)
}

/// 把内存里已判死的 `marked` 死标合并到刚重读的最新列表 `latest`：只认同 `token` 的行。
/// 返回新贴死标的行数（`latest` 已有死标的行不重复计数）。
fn apply_dead_marks_to_latest(latest: &mut [Account], marked: &[Account]) -> usize {
    let mut n = 0;
    for m in marked.iter().filter(|m| m.invalidated_at.is_some()) {
        if let Some(dst) = latest
            .iter_mut()
            .find(|a| a.token.trim() == m.token.trim() && !m.token.trim().is_empty())
        {
            if dst.invalidated_at.is_none() {
                dst.invalidated_at = m.invalidated_at;
                n += 1;
            }
        }
    }
    n
}

/// 判死公共流程：拉实时云端票（不读本地缓存）→ 核心对比 → 按需落盘 → 按需上报云端。
/// 返回 `tokens` 中当前在本地已处于判死状态的那部分。
async fn run_token_rejections(
    dir: &Path,
    accounts: &mut [Account],
    tokens: &[String],
    persist: bool,
) -> Vec<String> {
    let rejected: std::collections::BTreeSet<String> = tokens
        .iter()
        .map(|t| t.trim())
        .filter(|t| !t.is_empty())
        .map(str::to_string)
        .collect();
    if rejected.is_empty() {
        return Vec::new();
    }
    let cloud = match uuid() {
        None => CloudTickets::Unbound,
        Some(uuid) => match request(reqwest::Method::GET, &format!("/v1/pool/{uuid}"), None).await {
            Ok(raw) => match serde_json::from_value::<PoolResp>(raw) {
                Ok(resp) => CloudTickets::Snapshot(resp.items),
                Err(_) => CloudTickets::Unavailable,
            },
            Err(_) => CloudTickets::Unavailable,
        },
    };
    let now = chrono::Utc::now().timestamp_millis();
    let (changed, to_report, skipped) =
        apply_rejections_with_cloud(accounts, &rejected, &cloud, now);
    let mut persisted_view: Option<Vec<Account>> = None;
    if changed && persist {
        // 拉云端快照是网络请求（几百毫秒）：这期间别的任务可能已续签换票或更新账号。
        // 落盘前重读磁盘最新列表，只把死标贴给「token 仍是刚才那张被拒票」的行 ——
        // 既不拿旧内存盖掉别人的续签结果，也不会把刚换来的新票误标死。
        let mut latest = crate::accounts::load_accounts(dir);
        let patched = apply_dead_marks_to_latest(&mut latest, accounts);
        if patched > 0 {
            if let Err(e) = crate::accounts::save_accounts(dir, &latest) {
                crate::logs::push(
                    dir,
                    crate::logs::CAT_SYSTEM,
                    "凭证池",
                    false,
                    format!("token 判死落盘失败（下轮 401 会重判）：{e}"),
                );
            }
        }
        persisted_view = Some(latest);
    }
    if skipped > 0 {
        let reason = if matches!(cloud, CloudTickets::Unavailable) {
            "拉不到云端票快照，无法确认与本地票一致"
        } else {
            "本地票与云端池里的票不一致（云端已换票或本地是旧票）"
        };
        crate::logs::push(
            dir,
            crate::logs::CAT_SYSTEM,
            "凭证池",
            true,
            format!("{skipped} 个账号收到 401，未写入死亡标志：{reason}"),
        );
    }
    for token in &to_report {
        report_invalid_token(token).await;
    }
    let view: &[Account] = persisted_view.as_deref().unwrap_or(accounts);
    view.iter()
        .filter(|a| a.invalidated_at.is_some() && rejected.contains(a.token.trim()))
        .map(|a| a.token.trim().to_string())
        .collect()
}

/// 官方接口对这批 token 返回 401（调用方**不持有**后续要落盘的内存账号列表时用：反代 / 简报采样）。
/// 自带读盘落盘，统一走「本地票与云端票一致才标死」。返回这批 token 里已判死的部分。
pub async fn note_tokens_rejected(dir: &Path, tokens: &[String]) -> Vec<String> {
    let mut accounts = crate::accounts::load_accounts(dir);
    run_token_rejections(dir, &mut accounts, tokens, true).await
}

/// 反代收到上游 401 后对这张票的判死（**不等云端快照比对**）。
///
/// 与 [`note_tokens_rejected`] 的区别：反代刚刚亲手用这张票打了官方接口并被 401 拒绝，
/// 不必再拉云端快照确认。先异步调 `/invalidate` 标死云端这张票（服务端按
/// `access_token` 精确匹配，云端已换新票时匹配 0 条、无副作用），再写本地
/// `invalidated_at`（后续选号不再选它；下轮整池同步若发现云端已换新票，会按
/// 「本机判死 + 池里票不同 → 换血」把死标清掉）。返回本地是否新写了死标。
pub async fn note_token_dead_direct(dir: &Path, token: &str) -> bool {
    let token = token.trim();
    if token.is_empty() {
        return false;
    }
    report_invalid_token(token).await;
    mark_local_token_dead(dir, token, chrono::Utc::now().timestamp_millis())
}

/// 把本地 `accounts.json` 里 token 精确匹配且尚未判死的账号写上 `invalidated_at` 并落盘。
/// 返回是否新写了死标。
fn mark_local_token_dead(dir: &Path, token: &str, now: i64) -> bool {
    let token = token.trim();
    if token.is_empty() {
        return false;
    }
    let mut latest = crate::accounts::load_accounts(dir);
    let mut changed = false;
    for a in latest.iter_mut() {
        if a.token.trim() == token && a.invalidated_at.is_none() {
            a.invalidated_at = Some(now);
            changed = true;
        }
    }
    if changed {
        if let Err(e) = crate::accounts::save_accounts(dir, &latest) {
            crate::logs::push(
                dir,
                crate::logs::CAT_SYSTEM,
                "凭证池",
                false,
                format!("token 判死落盘失败（下轮 401 会重判）：{e}"),
            );
            return false;
        }
    }
    changed
}

/// 同 [`note_tokens_rejected`] 的判死规则，但**只改调用方手里的内存列表、不落盘**。
/// 给「循环前 load、循环后统一 save」的刷新积分路径用，避免外部落盘被其末尾的旧内存覆盖。
pub async fn apply_token_rejections(dir: &Path, accounts: &mut [Account], tokens: &[String]) {
    let _ = run_token_rejections(dir, accounts, tokens, false).await;
}

#[derive(Deserialize, Debug)]
struct LeaseResp {
    #[serde(default)]
    granted: bool,
    #[serde(default)]
    items: Vec<PoolItem>,
    /// 云端已逻辑删除的账号（墓碑）。老服务端没有这个字段 → 空。
    #[serde(default)]
    deleted: Vec<PoolItem>,
    #[serde(default)]
    version: i64,
    #[serde(default)]
    retry_after: i64,
    #[serde(default)]
    lease_owner: Option<String>,
    /// 池上唯一的续签设备（老服务端没有这个字段 → null）
    #[serde(default)]
    renewer: Option<String>,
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
            "本机已经绑定了云端凭证池。要重新上传，请先解绑（解绑只摘本机绑定，云端那一池保留）。"
                .to_string(),
        );
    }
    Ok(())
}

/// 把本机这一批账号整体上传：管家颁发一串 uuid 并当场绑定。
///
/// 这是**整台机器**的动作，不是「某个账号」的 —— 所以不收账号参数。
///
/// ⚠️ **已绑定时直接拒绝**（见 [`upload_guard`]）：服务端建池永远是新建、不会覆盖，
/// 放行一次就会在云端留下第二池，让两台机器各持一把闸。
pub async fn upload(dir: &Path) -> Result<PoolOp, String> {
    upload_guard(bound())?;
    let accounts = accounts::load_accounts(dir);
    if accounts.is_empty() {
        return Err("本机还没有账号，先「导入本机账号」或「登录新账号」".to_string());
    }
    let items: Vec<PoolItem> = accounts.iter().map(to_item).collect();
    let me = self_id();
    let v = request(
        reqwest::Method::POST,
        "/v1/pool",
        Some(serde_json::json!({ "items": items, "renewer": me.clone() })),
    )
    .await
    .map_err(|(k, m)| on_failure(k, m))?;
    let created: CreateResp = serde_json::from_value(v)
        .map_err(|e| format!("凭证管家返回的建池结果看不懂：{e}"))?;

    // 建池已经成功、绑定也写进内存了，所以这里**不失败**（失败就把云端那池退回未绑定？
    // 更糟：云端有池、本机不知道）。但必须把「这份绑定不一定留得住」写进提示 ——
    // 见 [`set_uuid`]：没落盘成功的话，重启后本机安静地退回单机，而云端那把闸还占着。
    let bind_note = set_uuid(Some(created.uuid.clone())).err().unwrap_or_default();
    mutate(|s| {
        s.rt.version = Some(created.version);
        s.rt.error = None;
        // 建池时上传者就是第一个续签设备，服务端已经写进去了
        s.rt.renewer = Some(me);
        s.rt.renewer_known = true;
        s.rt.grace_until = None;
    });
    note_ok(Some(created.version));
    // 建池请求已把 items 全部放上云端：记下云端活跃 key 清单，界面立刻能显示
    // 「本地登录 + 云端」双标签（不必等下一轮 sync）。
    set_cloud_keys(items.iter().map(|i| i.key.clone()).collect());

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
    let renewer_field = v.get("renewer").cloned();
    let renewer = renewer_field
        .as_ref()
        .and_then(|x| x.as_str())
        .map(str::to_string);
    let renewer_known = renewer_field.is_some();

    // 同 `upload`：本次运行确实绑上了，不该谎报失败；但「能不能留住」必须说清楚。
    let bind_note = set_uuid(Some(uuid.to_string())).err().unwrap_or_default();
    mutate(|s| {
        s.rt.version = version;
        s.rt.error = None;
        s.rt.last_sync_ms = 0; // 下一次调用立刻做一轮完整同步
        s.rt.renewer = renewer;
        s.rt.renewer_known = renewer_known;
        s.rt.grace_until = None;
    });

    // 绑定成功时云端已有的活跃条目就是这一份：先记下（紧接着的 sync 若失败也不至于
    // 丢掉「云端有这条」的展示；sync 成功会用并集后的整池再覆盖一次）。
    set_cloud_keys(items.iter().map(|i| i.key.clone()).collect());

    let mut accounts = accounts::load_accounts(dir);
    // 刚清掉来源标记：本机已有的账号都按「本地」对待 —— 池里那份不许盖掉它们，
    // 只补缺失字段。真正的对齐交给下面那一轮同步（本地优先回写）。
    let merged = merge_into(
        &mut accounts,
        &items,
        chrono::Utc::now().timestamp_millis(),
    );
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

/// 老池升级迁移：池上还没有续签设备时，本机主动认领一次。
///
/// 老版本没有「一池一个续签设备」这个概念，池的 `renewer` 一开始就是 NULL。放着不管的话，
/// 升级后云端账号会**谁都不续**——直到有人想起来去点按钮，而那时可能已经有一批票过期了。
/// 只在本机第一次同步（`renewer_seen == false`）时做；之后换设备照旧「旧设备取消 →
/// 新设备手动认领」，不会因为这里而出现两台同时续签。
///
/// 另一台机器同时迁移也没关系：认领是 CAS，输的那一方把赢家的 id 取回来，
/// 界面照样显示「续签设备：其他机器」而不是「未指定」。
async fn claim_orphan_renewer(dir: &Path, current: Option<String>) -> Option<String> {
    if current.is_some() {
        return current;
    }
    let Some(pool) = uuid() else {
        return current;
    };
    let path = format!("/v1/pool/{pool}/renewer");
    let me = self_id();
    match request(
        reqwest::Method::PUT,
        &path,
        Some(serde_json::json!({ "renewer": me })),
    )
    .await
    {
        Ok(v) => {
            let now = v.get("renewer").and_then(|x| x.as_str()).map(str::to_string);
            if now.is_some() {
                crate::logs::push(
                    dir,
                    crate::logs::CAT_SYSTEM,
                    "凭证池",
                    true,
                    "这一池还没有续签设备，本机已自动认领（老池升级迁移，只做一次）".to_string(),
                );
            }
            now
        }
        Err((_, m)) if m.contains("renewer_taken") => {
            match request(reqwest::Method::GET, &path, None).await {
                Ok(v) => v.get("renewer").and_then(|x| x.as_str()).map(str::to_string),
                Err(_) => None,
            }
        }
        // 网络问题：不落标记，下一轮同步再试
        Err(_) => None,
    }
}

/// 认领 / 取消续签设备时的错误人话。
///
/// 服务端的 409 只会回 `renewer_taken` / `not_renewer` 两个错误码，客户端把它翻成
/// 「该去哪台机器上操作」—— 否则用户只会看到一句 HTTP 409。
fn renewer_error(kind: FailKind, message: String, action: &str) -> String {
    if kind == FailKind::Gone {
        return on_failure(kind, message);
    }
    if message.contains("renewer_taken") {
        return "这一池已经有续签设备了。要换设备，先在旧设备上点「取消本机续签」，再在这里设置。"
            .to_string();
    }
    if message.contains("not_renewer") {
        return "当前续签设备不是这台机器，取消请求被拒绝。请在显示为「续签设备」的那台机器上操作。"
            .to_string();
    }
    format!("{action}续签设备失败：{message}")
}

/// 把本机设为这一池的续签设备。
///
/// 服务端只在「空着或本来就是自己」时放行；别的设备占着就 409 —— 不提供强制覆盖，
/// 否则换设备可以绕过「旧设备先退位」这一步，又回到两台同时续签。
pub async fn claim_renewer() -> Result<BrokerStatus, String> {
    let uuid = uuid().ok_or_else(|| "本机未绑定凭证池".to_string())?;
    let me = self_id();
    let v = request(
        reqwest::Method::PUT,
        &format!("/v1/pool/{uuid}/renewer"),
        Some(serde_json::json!({ "renewer": me.clone() })),
    )
    .await
    .map_err(|(kind, m)| renewer_error(kind, m, "设置"))?;
    let current = v.get("renewer").and_then(|x| x.as_str()).map(str::to_string);
    mutate(|s| {
        s.rt.renewer = current;
        s.rt.renewer_known = true;
        s.rt.grace_until = None;
        s.rt.error = None;
    });
    Ok(status())
}

/// 取消本机续签设备身份，并启动 **10 秒回落**。
///
/// 为什么需要回落：换设备的标准动作是「旧设备清空 → 新设备认领」，中间那段池上没有
/// 任何续签设备。新设备没来得及操作（人走开了 / 网络断了）时，整池就停在「云端账号
/// 谁都不续签」—— 看起来一切正常，直到某张票过期。10 秒后若仍空着，本机把自己写回去；
/// 如果新设备已经认领，这次 PUT 会撞 409，什么都不做。
pub async fn release_renewer() -> Result<BrokerStatus, String> {
    let pool = uuid().ok_or_else(|| "本机未绑定凭证池".to_string())?;
    let me = self_id();
    request(
        reqwest::Method::POST,
        &format!("/v1/pool/{pool}/renewer/release"),
        Some(serde_json::json!({ "renewer": me.clone() })),
    )
    .await
    .map_err(|(kind, m)| renewer_error(kind, m, "取消"))?;

    let grace_until = chrono::Utc::now().timestamp_millis() + RELEASE_GRACE_MS;
    mutate(|s| {
        s.rt.renewer = None;
        s.rt.renewer_known = true;
        s.rt.grace_until = Some(grace_until);
        s.rt.error = None;
    });

    let dir = data_dir();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(RELEASE_GRACE_MS as u64)).await;
        // 宽限期间解绑 / 换池了：旧池的身份不关新池的事
        if uuid() != Some(pool.clone()) {
            return;
        }
        let path = format!("/v1/pool/{pool}/renewer");
        match request(
            reqwest::Method::PUT,
            &path,
            Some(serde_json::json!({ "renewer": me.clone() })),
        )
        .await
        {
            Ok(v) => {
                let current = v.get("renewer").and_then(|x| x.as_str()).map(str::to_string);
                mutate(|s| {
                    s.rt.renewer = current;
                    s.rt.renewer_known = true;
                    s.rt.grace_until = None;
                });
                if let Some(dir) = dir.as_deref() {
                    crate::logs::push(
                        dir,
                        crate::logs::CAT_SYSTEM,
                        "凭证池",
                        true,
                        "取消续签后 10 秒内没有新设备接手，本机已自动恢复为续签设备".to_string(),
                    );
                }
            }
            Err((FailKind::Denied, m)) if m.contains("renewer_taken") => {
                // 新设备在宽限内接走了：把缓存刷新成它，界面不再显示「没有续签设备」
                if let Ok(v) = request(reqwest::Method::GET, &path, None).await {
                    let current = v.get("renewer").and_then(|x| x.as_str()).map(str::to_string);
                    mutate(|s| {
                        s.rt.renewer = current;
                        s.rt.renewer_known = true;
                        s.rt.grace_until = None;
                    });
                }
            }
            _ => {
                // 网络问题：保持「不知道」，下一轮同步会再问；不要在这里谎报已恢复
                mutate(|s| s.rt.grace_until = None);
            }
        }
    });

    Ok(status())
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

    let cloud_keys: HashSet<String> = cloud
        .iter()
        .map(|i| i.key.trim().to_string())
        .filter(|k| !k.is_empty())
        .collect();
    let mut accounts = accounts::load_accounts(&dir);
    let before = accounts.len();
    accounts.retain(|a| !cloud_keys.contains(item_key_of(a).trim()));
    if accounts.len() != before {
        // 落盘失败就整体拒绝：摘了 uuid 但账号没删掉，等于静默失败，让用户以为已经解绑了
        accounts::save_accounts(&dir, &accounts).map_err(|e| e.to_string())?;
    }

    // 解绑这个动作**只有在落盘之后才算完成**：内存里摘掉 uuid 只影响本次运行，
    // 磁盘上仍留着它的话，重启会重新绑上同一池，并把刚删掉的云端副本再收养回来 ——
    // 用户看到的症状是「解绑没生效」，而界面上那一刻确实显示了解绑。
    set_uuid(None).map_err(|e| {
        crate::logs::push(
            &dir,
            crate::logs::CAT_SYSTEM,
            "系统",
            false,
            format!("凭证池解绑落盘失败：{e}"),
        );
        e
    })?;
    mutate(|s| {
        s.rt = Runtime::default();
    });
    Ok(status())
}

fn deferred_report(version: Option<i64>, deferred: bool, message: String) -> SyncReport {
    SyncReport {
        changed: false,
        deferred,
        merged: 0,
        refreshed: 0,
        failed: 0,
        blocked: 0,
        pruned: 0,
        deferred_cloud: 0,
        version,
        message,
    }
}

/// 释放自己持有的写闸但**不记全池冷却**（用于提交失败 / 中途异常收摊）。
async fn release_lease_best_effort(uuid: &str, note: &str) {
    let _ = request(
        reqwest::Method::POST,
        &format!("/v1/pool/{uuid}/abort"),
        Some(serde_json::json!({ "note": note, "cooldown": false })),
    )
    .await;
}

/// 一轮同步 = **先只读拉取（所有机器都能拉），按需才走写闸（lease → 续签 → PUT）**。
///
/// 为什么拆开（2026-12-30 重构）：
/// - 旧版每次同步都 `lease + PUT` 整池：非续签设备也跟着每两分钟抢闸写一遍池，版本号空涨、
///   墓碑翻动；而且闸被别人占着或全池冷却时**连拉取都不拉**，别的机器刚续的新票拿不到。
/// - 新版先用 `GET` 把云端最新票拉下来并进本地；只有「有本机独有账号/待删/待恢复要回写」
///   或「本机是续签设备且有池内账号到期」或「本机有独有账号到期」时才去抢写闸。
/// - 拿到写闸后的任何非提交退出路径都会放闸（不记冷却），不让废锁空占租约期。
pub async fn sync(dir: &Path, force: bool) -> Result<SyncReport, String> {
    let Some(uuid) = uuid() else {
        return Ok(deferred_report(None, true, "本机未绑定凭证池".to_string()));
    };

    let now = chrono::Utc::now().timestamp_millis();
    let (_, rt) = snapshot();
    if !force && now - rt.last_sync_ms < SYNC_TTL_MS {
        return Ok(deferred_report(
            rt.version,
            true,
            "距上次同步不到两分钟，这次跳过".to_string(),
        ));
    }

    // 单飞闸放在节流**之后**：自动路径抢不到就跳过；手动路径（force）排队等结果。
    let _gate = if force {
        SYNC_GATE.lock().await
    } else {
        match SYNC_GATE.try_lock() {
            Ok(g) => g,
            Err(_) => {
                return Ok(deferred_report(
                    rt.version,
                    true,
                    "另一轮整池同步正在进行，本次跳过".to_string(),
                ));
            }
        }
    };

    note_start();

    // ── ① 只读拉取：GET 整池（含最新 token）→ 合并进本机并落盘 ──
    let raw = match request(reqwest::Method::GET, &format!("/v1/pool/{uuid}"), None).await {
        Ok(v) => v,
        Err((kind, m)) => {
            let msg = on_failure(kind, m);
            note_error(msg.clone());
            return Err(msg);
        }
    };
    let renewer_present = raw.get("renewer").is_some();
    let resp: PoolResp = serde_json::from_value(raw)
        .map_err(|e| format!("凭证管家的池内容看不懂：{e}"))?;
    let mut renewer_now = resp.renewer.clone();
    if renewer_present && !renewer_seen() {
        renewer_now = claim_orphan_renewer(dir, renewer_now).await;
        if renewer_now.is_some() {
            set_renewer_seen(true);
        }
    }
    if renewer_present {
        let current = renewer_now.clone();
        mutate(|s| {
            s.rt.renewer = current;
            s.rt.renewer_known = true;
        });
    }
    store_tombstones(resp.deleted.clone(), &resp.items);

    let mut accounts = accounts::load_accounts(dir);
    let current_cloud = cloud_ids();
    let already_seeded = origin_seeded();
    let mut cloud: HashSet<String> = current_cloud.iter().cloned().collect();
    let pending = pending_deletions();
    let local_removed = local_removed_records();
    let reviving = pending_revives();

    let (merged, pruned) = apply_pool_snapshot(
        dir,
        &mut accounts,
        &resp.items,
        &resp.deleted,
        &pending,
        &local_removed,
        &reviving,
        &mut cloud,
        already_seeded,
        now,
    );
    {
        let mut cloud_list: Vec<String> = cloud.iter().cloned().collect();
        cloud_list.sort();
        let mut current = current_cloud.clone();
        current.sort();
        if cloud_list != current || !already_seeded {
            set_origin_state(cloud_list, true);
        }
    }

    let me = self_id();
    let may_renew_get = renewer_now.as_deref() == Some(me.as_str());
    let live_get: Vec<PoolItem> = resp.items.iter().filter(|i| i.deleted_at.is_none()).cloned().collect();
    let due_renew = |a: &Account| {
        a.refresh_token.as_deref().is_some_and(|s| !s.trim().is_empty())
            && (crate::refresh::refresh_due(a.expires_at, &a.token, now)
                || a.invalidated_at.is_some())
            && !crate::refresh::renew_blocked(a, now)
    };
    let revive_keys_get = revive_keys_of(&accounts, &reviving, &resp.deleted, now);
    let revive_set_get: HashSet<String> = revive_keys_get.iter().cloned().collect();
    let need_local_upload = accounts.iter().any(|a| {
        if lease_tomb_blocked(&resp.deleted, a, &revive_set_get) {
            return false;
        }
        match pool_item_for_account(&live_get, a) {
            None => account_usable(a, now),
            Some(item) => should_upload(a, item, now),
        }
    });
    let need_renew = accounts.iter().any(|a| {
        if !due_renew(a) {
            return false;
        }
        let in_pool = pool_item_for_account(&live_get, a).is_some();
        can_renew_locally(in_pool, may_renew_get)
    });
    let need_write = !pending.is_empty() || !reviving.is_empty() || need_local_upload || need_renew;

    if !need_write {
        accounts::save_accounts(dir, &accounts).map_err(|e| e.to_string())?;
        note_ok(Some(resp.version));
        let deferred_cloud = accounts
            .iter()
            .filter(|a| {
                pool_item_for_account(&live_get, a).is_some()
                    && a.invalidated_at.is_none()
                    && crate::refresh::refresh_due(a.expires_at, &a.token, now)
            })
            .count();
        return Ok(SyncReport {
            changed: merged > 0 || pruned > 0,
            deferred: false,
            merged,
            refreshed: 0,
            failed: 0,
            blocked: 0,
            pruned,
            deferred_cloud,
            version: Some(resp.version),
            message: if merged > 0 || pruned > 0 || deferred_cloud > 0 {
                format!(
                    "已拉取云端最新票（并入 {merged} 个{pruned_note}{cloud_note}；本轮无需写回）",
                    pruned_note = if pruned > 0 { format!("，移除 {pruned} 个云端已删账号") } else { String::new() },
                    cloud_note = if deferred_cloud > 0 { format!("，{deferred_cloud} 个待续云端账号由续签设备处理") } else { String::new() },
                )
            } else {
                "云端池已是最新（只读拉取，无需写回）".to_string()
            },
        });
    }

    // ── ② 写路径：抢写闸（只有需要续签 / 有东西要写回才走到这里） ──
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
    let lease_renewer_present = lease_value.get("renewer").is_some();
    let lease: LeaseResp = serde_json::from_value(lease_value)
        .map_err(|e| format!("凭证管家的抢闸结果看不懂：{e}"))?;
    if lease_renewer_present {
        renewer_now = lease.renewer.clone();
        let current = renewer_now.clone();
        mutate(|s| {
            s.rt.renewer = current;
            s.rt.renewer_known = true;
        });
    }

    if !lease.granted {
        // 抢不到写闸 ≠ 拉不到票：① 的 GET 快照已经合并进 `accounts` 了，先落盘再用。
        let _ = accounts::save_accounts(dir, &accounts);
        note_touched();
        let cooldown_s = (lease.retry_after - chrono::Utc::now().timestamp_millis()) / 1000;
        let owner_note = if cooldown_s > 0 {
            format!("整池在冷静期（还有 {cooldown_s}s）")
        } else {
            let owner = lease.lease_owner.unwrap_or_else(|| "另一台机器".to_string());
            format!("{owner} 正在写池")
        };
        return Ok(SyncReport {
            changed: merged > 0 || pruned > 0,
            deferred: true,
            merged,
            refreshed: 0,
            failed: 0,
            blocked: 0,
            pruned,
            deferred_cloud: 0,
            version: rt.version,
            message: format!("已拉取云端最新票；{owner_note}，回写本轮跳过"),
        });
    }

    let version = lease.version;
    let me = self_id();
    let may_renew_cloud = lease.renewer.as_deref() == Some(me.as_str());
    let lease_live: Vec<PoolItem> = lease
        .items
        .iter()
        .filter(|i| i.deleted_at.is_none())
        .cloned()
        .collect();

    // 用租约带回的最新快照再合一次（① 与 ② 之间云端可能被别的机器改过，幂等）。
    let _ = apply_pool_snapshot(
        dir,
        &mut accounts,
        &lease_live,
        &lease.deleted,
        &pending,
        &local_removed,
        &reviving,
        &mut cloud,
        already_seeded,
        now,
    );
    let live_items: Vec<PoolItem> = lease_live
        .iter()
        .filter(|i| !pending.contains(i.key.trim()))
        .cloned()
        .collect();

    // ── ②.5 续签：池内账号只有池的 `renewer` 能续；本机独有账号本机自己续 ──
    let revive_keys = revive_keys_of(&accounts, &reviving, &lease.deleted, now);
    let revive_set: HashSet<String> = revive_keys.iter().cloned().collect();
    let held = blocked_uploads(&lease.deleted, &revive_set);

    let mut refreshed = 0usize;
    let mut failed = 0usize;
    let mut blocked = 0usize;
    let mut deferred_cloud = 0usize;
    let mut dead_lines: Vec<String> = Vec::new();
    let mut fail_lines: Vec<String> = Vec::new();
    let mut dead_cloud_tokens: Vec<String> = Vec::new();

    for acct in accounts.iter_mut() {
        if acct.refresh_token.is_none()
            || (!crate::refresh::refresh_due(acct.expires_at, &acct.token, now)
                && acct.invalidated_at.is_none())
        {
            continue;
        }
        let in_pool = pool_item_for_account(&lease_live, acct).is_some();
        // 池内账号一律服从池的 `renewer`（不管它当初是本机登录还是云端收养）；
        // 本机独有（不在池里）的账号本机自己续。
        if !can_renew_locally(in_pool, may_renew_cloud) {
            deferred_cloud += 1;
            continue;
        }
        if crate::refresh::renew_blocked(acct, now) {
            blocked += 1;
            continue;
        }
        match crate::commands::refresh_account_in_place(acct).await {
            Ok(()) => {
                refreshed += 1;
            }
            Err(e) if e.dead => {
                // `refresh_account_in_place` 已给本机 `acct` 标上 `invalidated_at` 与死链退避；
                // 池内账号同时上报云端判死，让别的机器也别再拿这条死链去签。
                blocked += 1;
                if in_pool && !acct.token.trim().is_empty() {
                    dead_cloud_tokens.push(acct.token.clone());
                }
                dead_lines.push(format!("{}（{e}）", acct.name));
                crate::logs::push(
                    dir,
                    crate::logs::CAT_RENEW,
                    &acct.name,
                    false,
                    format!("这条链已死，跳过它（不拖停整池）：{e}"),
                );
            }
            Err(e) => {
                // 临时失败（超时/网络）：只给这一条账号设 10 分钟短退避，**不 abort 整池、
                // 不让全池其它好账号跟着冷却 5 分钟**，本轮其余结果照常提交。
                failed += 1;
                acct.renew_blocked_until =
                    Some(now + crate::refresh::TRANSIENT_RENEW_BLOCK_MS);
                fail_lines.push(format!("{}（{e}）", acct.name));
                crate::logs::push(
                    dir,
                    crate::logs::CAT_RENEW,
                    &acct.name,
                    false,
                    format!("整池续签失败（本条账号退避 10 分钟，不影响其它账号）：{e}"),
                );
            }
        }
    }
    for token in &dead_cloud_tokens {
        report_invalid_token(token).await;
    }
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
                &format!("整池续签：{} 个账号本轮没续上（已单独退避，不影响其它账号）", fail_lines.len()),
                &fail_lines,
                "这些账号 10 分钟后会自动重试，其余账号与池子已正常同步。",
            ),
        );
    }

    if let Err(e) = accounts::save_accounts(dir, &accounts) {
        release_lease_best_effort(&uuid, "本地账号落盘失败，放弃本轮写回").await;
        return Err(format!("续签结果落盘失败：{e}（已释放写闸）"));
    }

    // 本地 → 云端合并回写（云端 ∪ 本机）：续签刚换的新票 `iat` 更新，自然通过 `should_upload` 进池。
    let uploadable: Vec<Account> = accounts
        .iter()
        .filter(|a| {
            !lease_tomb_blocked(&lease.deleted, a, &revive_set)
                && !held.contains(item_key_of(a).trim())
        })
        .cloned()
        .collect();
    let held_count = accounts.len() - uploadable.len();
    let (mut pool, uploaded) = union_pool(&live_items, &uploadable, now);
    align_pool_keys_to_revive_tombs(&mut pool, &lease.deleted, &revive_set);

    let pruned_note = if pruned > 0 {
        format!("，移除 {pruned} 个云端已删账号")
    } else {
        String::new()
    };
    let held_note = if held_count > 0 {
        format!("；{held_count} 个账号云端已删除，本机保留、未回传")
    } else {
        String::new()
    };
    let cloud_note = if deferred_cloud == 0 {
        String::new()
    } else if let Some(current) = renewer_now.as_deref() {
        format!("；{deferred_cloud} 个云端账号由 {} 续签", short_self_id(current))
    } else {
        format!("；{deferred_cloud} 个云端账号本轮没续（本池还没指定续签设备）")
    };
    let tail_notes = format!("{pruned_note}{cloud_note}{held_note}");

    // ③ 提交整池（CAS 在服务端做，提交成功自动归还租约）
    let next_version = match request(
        reqwest::Method::PUT,
        &format!("/v1/pool/{uuid}"),
        Some(serde_json::json!({ "version": version, "items": pool, "revive": revive_keys })),
    )
    .await
    {
        Ok(v) => serde_json::from_value::<VersionResp>(v)
            .ok()
            .map(|r| r.version)
            .or(Some(version + 1)),
        Err((FailKind::Gone, _)) => {
            release_lease_best_effort(&uuid, "池已不存在").await;
            return Err(on_failure(FailKind::Gone, String::new()));
        }
        Err((kind, m)) => {
            // CAS 冲突（版本被别人推进）或网络失败：主动放掉自己这把租约（不冷却），
            // 本机续出的新票已落盘，下轮按 `iat` 新序自然能推上去。
            release_lease_best_effort(&uuid, "整池提交失败，释放租约").await;
            note_error(format!("整池提交失败：{m}"));
            return Err(match kind {
                FailKind::Unreachable => format!("整池提交失败（本机凭证已更新，已释放写闸）：{m}"),
                _ => m,
            });
        }
    };

    note_ok(next_version);
    set_cloud_keys(pool.iter().map(|i| i.key.clone()).collect());
    store_tombstones(
        tombstones_after_commit(&lease.deleted, &lease_live, &pool, now),
        &pool,
    );
    clear_pending_changes();

    let upload_note = if uploaded > 0 {
        format!("，回写 {uploaded} 个更新的本地票")
    } else {
        String::new()
    };
    let fail_note = if failed > 0 {
        format!("，{failed} 个临时失败已退避（不拖停整池）")
    } else {
        String::new()
    };
    Ok(SyncReport {
        changed: merged > 0 || refreshed > 0 || uploaded > 0 || pruned > 0,
        deferred: false,
        merged,
        refreshed,
        failed,
        blocked,
        pruned,
        deferred_cloud,
        version: next_version,
        message: if blocked > 0 {
            format!("整池已同步（并入 {merged} 个，续签 {refreshed} 个{upload_note}{fail_note}{tail_notes}；{blocked} 个已判死/冷却）")
        } else {
            format!("整池已同步（并入 {merged} 个，续签 {refreshed} 个{upload_note}{fail_note}{tail_notes}）")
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
            token: token.into(),
            refresh_token: None,
            expires_at: None,
            rt_expires_at: None,
            base_url: None,
            created_at: String::new(),
            last: None,
            checked_today: None,
            invalidated_at: None,
            renew_blocked_until: None,
        }
    }

    fn item(key: &str, token: &str, expires: Option<i64>) -> PoolItem {
        PoolItem {
            key: key.into(),
            name: key.into(),
            phone: key.into(),
            access_token: token.into(),
            refresh_token: format!("rt-{token}"),
            expires_at: expires,
            rt_expires_at: expires.map(|e| e + 1),
            updated_at: Some(1),
            invalidated_at: None,
            deleted_at: None,
        }
    }

    /// 删除记录的测试时刻（毫秒，约 2026-09-21）；「删除前登录 / 删除后重新登录」以它分界
    const REMOVED_AT: i64 = 1_790_000_000_000;
    /// 删除**之前**那次登录的 `auth_time`（秒）
    const LOGIN_BEFORE: i64 = 1_789_999_000;
    /// 删除**之后**重新登录的 `auth_time`（秒）
    const LOGIN_AFTER: i64 = 1_790_000_100;

    fn removal(anchors: &[&str], removed_at: i64) -> LocalRemoval {
        LocalRemoval {
            anchors: anchors.iter().map(|s| s.to_string()).collect(),
            removed_at: Some(removed_at),
        }
    }

    // ── 判死前本地票 vs 云端票对比 ──────────────────────────────────────

    #[test]
    fn reject_marks_dead_and_reports_when_local_matches_cloud() {
        let mut accounts = vec![acct("100", Some("100"), "t1")];
        let cloud = CloudTickets::Snapshot(vec![item("100", "t1", Some(999_999))]);
        let rejected = ["t1".to_string()].into_iter().collect();
        let (changed, to_report, skipped) = apply_rejections_with_cloud(&mut accounts, &rejected, &cloud, 777);
        assert!(changed && skipped == 0);
        assert_eq!(accounts[0].invalidated_at, Some(777));
        assert_eq!(to_report, vec!["t1".to_string()]);
    }

    #[test]
    fn reject_does_not_mark_or_report_when_cloud_token_differs() {
        // 云端已换成新票：本地旧票 401 不能把账号写死，更不能把 401 上报全池
        let mut accounts = vec![acct("100", Some("100"), "t1-old")];
        let cloud = CloudTickets::Snapshot(vec![item("100", "t2-new", Some(999_999))]);
        let rejected = ["t1-old".to_string()].into_iter().collect();
        let (changed, to_report, skipped) = apply_rejections_with_cloud(&mut accounts, &rejected, &cloud, 777);
        assert!(!changed && to_report.is_empty() && skipped == 1);
        assert_eq!(accounts[0].invalidated_at, None);
    }

    #[test]
    fn reject_skips_when_bound_but_cloud_snapshot_unavailable() {
        let mut accounts = vec![acct("100", Some("100"), "t1")];
        let rejected = ["t1".to_string()].into_iter().collect();
        let (changed, to_report, skipped) =
            apply_rejections_with_cloud(&mut accounts, &rejected, &CloudTickets::Unavailable, 777);
        assert!(!changed && to_report.is_empty() && skipped == 1);
        assert_eq!(accounts[0].invalidated_at, None);
    }

    #[test]
    fn reject_unbound_or_local_only_marks_local_without_cloud_report() {
        // 未绑池：写本地死标、不上云
        let mut accounts = vec![acct("100", Some("100"), "t1")];
        let rejected = ["t1".to_string()].into_iter().collect();
        let (changed, to_report, skipped) =
            apply_rejections_with_cloud(&mut accounts, &rejected, &CloudTickets::Unbound, 777);
        assert!(changed && skipped == 0 && to_report.is_empty());
        assert_eq!(accounts[0].invalidated_at, Some(777));

        // 已绑池但池里无此账号（本地独有）：写本地死标、不上报云端
        let mut local_only = vec![acct("local", Some("local"), "t-local")];
        let cloud = CloudTickets::Snapshot(vec![item("200", "t-other", Some(999_999))]);
        let rejected2 = ["t-local".to_string()].into_iter().collect();
        let (changed2, to_report2, skipped2) =
            apply_rejections_with_cloud(&mut local_only, &rejected2, &cloud, 888);
        assert!(changed2 && skipped2 == 0 && to_report2.is_empty());
        assert_eq!(local_only[0].invalidated_at, Some(888));
    }

    #[test]
    fn direct_death_mark_only_marks_matching_token() {
        let dir = std::env::temp_dir().join(format!("wba-broker-direct-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        accounts::save_accounts(&dir, &[acct("a", Some("1"), "t1"), acct("b", Some("2"), "t2")])
            .expect("写测试账号");

        assert!(mark_local_token_dead(&dir, "t1", 777), "匹配的票应写死标");
        let after = accounts::load_accounts(&dir);
        assert_eq!(after[0].invalidated_at, Some(777));
        assert_eq!(after[1].invalidated_at, None, "其它账号不受影响");
        assert!(!mark_local_token_dead(&dir, "t1", 888), "已判死的不重复写");
        assert!(!mark_local_token_dead(&dir, "nope", 888), "没匹配的票不改任何行");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reject_does_not_re_report_already_dead_tokens_or_match_cloud_tombs() {
        // 本机已判死：重复 401 不重复产出上报
        let mut accounts = vec![acct("100", Some("100"), "t1")];
        accounts[0].invalidated_at = Some(100);
        let cloud = CloudTickets::Snapshot(vec![item("100", "t1", Some(999_999))]);
        let rejected = ["t1".to_string()].into_iter().collect();
        let (changed, to_report, skipped) = apply_rejections_with_cloud(&mut accounts, &rejected, &cloud, 777);
        assert!(!changed && to_report.is_empty() && skipped == 0);
        assert_eq!(accounts[0].invalidated_at, Some(100));

        // 云端尚未标死、本机新标死才上报；若云端已标死同样不重复上报
        let mut fresh = vec![acct("100", Some("100"), "t1")];
        let mut cloud_item = item("100", "t1", Some(999_999));
        cloud_item.invalidated_at = Some(200);
        let cloud2 = CloudTickets::Snapshot(vec![cloud_item]);
        let (_, to_report2, _) = apply_rejections_with_cloud(&mut fresh, &rejected, &cloud2, 777);
        assert!(to_report2.is_empty() && fresh[0].invalidated_at == Some(777));

        // 墓碑不当云端对比对象：池里只有墓碑时按「池里无此账号」本地标死、不上云
        let mut tomb_acc = vec![acct("100", Some("100"), "t1")];
        let mut tomb = item("100", "t1", Some(999_999));
        tomb.deleted_at = Some(50);
        let (_, to_report3, _) =
            apply_rejections_with_cloud(&mut tomb_acc, &rejected, &CloudTickets::Snapshot(vec![tomb]), 777);
        assert_eq!(tomb_acc[0].invalidated_at, Some(777));
        assert!(to_report3.is_empty());
    }

    // ── 身份锚点 ────────────────────────────────────────────────────────

    #[test]
    fn cloud_key_listed_only_for_live_active_keys() {
        let keys = vec!["138".to_string()];
        let none: Vec<String> = vec![];
        assert!(cloud_key_listed(&keys, &none, "138"));
        assert!(!cloud_key_listed(&keys, &none, "139"), "云端没有这条");
        assert!(!cloud_key_listed(&keys, &none, " "), "空 key 永远不算");
        let del = vec!["138".to_string()];
        assert!(!cloud_key_listed(&keys, &del, "138"), "等待同步删除的不算还在云端");
    }

    #[test]
    fn key_prefers_full_phone_then_name_then_masked_phone_then_local_id() {
        assert_eq!(item_key_of(&acct("n", Some("13800000000"), "t")), "13800000000");
        assert_eq!(item_key_of(&acct("n", Some("138"), "t")), "n", "非全号长度的 phone 不当身份锚");
        assert_eq!(item_key_of(&acct("", Some("173****6803"), "t")), "173****6803");
        assert_eq!(item_key_of(&acct("n", None, "t")), "n");
        assert_eq!(item_key_of(&acct("", None, "t")), "id-");
    }

    /// JWT `preferred_username` 是完整手机号时，身份锚点永远用它 —— 哪怕本机 `phone` 是打码号。
    #[test]
    fn item_key_uses_jwt_full_phone_over_masked_phone_and_name() {
        use base64::Engine as _;
        let payload = r#"{"sub":"u-1","iat":1000,"preferred_username":"19152062883"}"#;
        let enc = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(payload.as_bytes());
        let tok = format!("h.{enc}.s");
        let mut a = acct("昵称", Some("191****2883"), &tok);
        assert_eq!(item_key_of(&a), "19152062883");
        assert_eq!(pool_phone_of(&a), "19152062883");
        a.phone = Some("173****6803".into());
        assert_eq!(item_key_of(&a), "19152062883");
        // 合并回写时绝不把池里已有的全号 key 降级成打码号或昵称
        assert_eq!(merged_item_key("19152062883", &acct("昵称", Some("191****2883"), "opaque")), "19152062883");
        assert_eq!(merged_item_key("173****6803", &a), "19152062883");
    }

    #[test]
    fn blank_phone_falls_through_to_name() {
        assert_eq!(item_key_of(&acct("n", Some("   "), "t")), "n");
    }

    // ── 打码手机号同身份 ────────────────────────────────────────────────

    /// 打码 ↔ 完整是同一号码；两个完整号码必须严格相等，不做模糊。
    #[test]
    fn masked_and_full_phones_are_same_identity() {
        assert!(phones_same_identity("17674785984", "176****5984"));
        assert!(phones_same_identity("176****5984", "17674785984"));
        assert!(phones_same_identity("176****5984", "176****5984"));
        assert!(!phones_same_identity("17674785984", "19908449648"));
        assert!(!phones_same_identity("17674785984", "176****9648"), "后四位不同不算同一号码");
        assert!(!phones_same_identity("13812345678", "13856781234"), "两个完整号码必须严格相等");
        assert!(!phones_same_identity("", "176****5984"));
        assert!(!phones_same_identity("176****5984", "  "));
    }

    /// 本机被打码、池里是完整号码：采纳时把完整号码拉回来，本机 key 不再与池分叉。
    #[test]
    fn adopt_pulls_the_fuller_phone_back_over_the_masked_key() {
        let mut a = acct("176****5984", Some("176****5984"), "t-same");
        let pool_item = item("17674785984", "t-same", None);
        assert!(adopt(&mut a, &pool_item, 0));
        assert_eq!(a.phone.as_deref(), Some("17674785984"));
        assert_eq!(item_key_of(&a), "17674785984", "key 回到完整号码，回写不再另起一行");
    }

    /// 完整号码之间不互改：那可能是改号，两个 key 各自成立。
    #[test]
    fn adopt_never_rewrites_one_full_phone_with_another() {
        let mut a = acct("n", Some("19900000000"), "t-same");
        let pool_item = item("19911111111", "t-same", None);
        adopt(&mut a, &pool_item, 0);
        assert_eq!(a.phone.as_deref(), Some("19900000000"));
    }

    // ── 重新登录撞墓碑：身份对齐 ────────────────────────────────────────

    /// 打码账号撞上完整号码墓碑（同 sub）：采回完整号码，revive 点**墓碑的 key**。
    #[test]
    fn relogin_onto_a_tombstone_adopts_its_identity_and_revives_by_its_key() {
        let old = jwt_claims("cccccccc-0000", 1_700);
        let new = jwt_claims("cccccccc-0000", 1_800);
        let mut tomb = item("17674785984", &old, None);
        tomb.deleted_at = Some(100);
        let mut a = acct("176****5984", Some("176****5984"), &new);
        assert!(tombstone_is_same(&a, &tomb), "同一个 sub，就是同一个账号");
        assert_eq!(align_with_tombstone(&mut a, &tomb), "17674785984");
        assert_eq!(a.phone.as_deref(), Some("17674785984"));
        assert_eq!(a.name, "17674785984", "打码昵称一并换回完整号码");
        assert_eq!(item_key_of(&a), "17674785984");
    }

    /// 票读不出 sub（不透明票）时退回手机号同身份：打码 ↔ 完整。
    #[test]
    fn opaque_tickets_fall_back_to_phone_identity() {
        let tomb = item("17674785984", "opaque-old", None);
        let mut a = acct("176****5984", Some("176****5984"), "opaque-new");
        assert!(tombstone_is_same(&a, &tomb));
        assert_eq!(align_with_tombstone(&mut a, &tomb), "17674785984");
    }

    /// 读得出 sub 但不一致 = 别人的账号：手机号再像也不认（打码有碰撞空间）。
    #[test]
    fn different_subjects_never_match_even_with_similar_phones() {
        let old = jwt_claims("dddddddd-0000", 1_700);
        let new = jwt_claims("eeeeeeee-0000", 1_800);
        let tomb = item("17674785984", &old, None);
        let a = acct("176****5984", Some("176****5984"), &new);
        assert!(!tombstone_is_same(&a, &tomb));
    }

    /// 改号：本机是完整号码且与墓碑不同 —— 不认领旧 key，也不动本机号码。
    #[test]
    fn a_renamed_phone_does_not_claim_the_old_key() {
        let old = jwt_claims("cccccccc-0000", 1_700);
        let new = jwt_claims("cccccccc-0000", 1_800);
        let tomb = item("17674785984", &old, None);
        let mut a = acct("19900000000", Some("19900000000"), &new);
        assert_eq!(align_with_tombstone(&mut a, &tomb), "19900000000");
        assert_eq!(a.phone.as_deref(), Some("19900000000"));
    }

    // ── 采纳规则 ────────────────────────────────────────────────────────

    #[test]
    fn adopts_the_newer_rotation() {
        let mut a = acct("n", Some("138"), "old");
        a.expires_at = Some(1_000);
        assert!(adopt(&mut a, &item("138", "new", Some(2_000)), 0));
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
        let it = item("138", "pool-live", Some(1_000));
        assert!(
            adopt(&mut a, &it, 0),
            "失效抢救不受 expires_at 判据约束"
        );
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
        assert!(!adopt(&mut a, &item("138", "dead-local", Some(1_000)), 0));
        assert_eq!(a.invalidated_at, Some(5_000), "没换血就不清标记");
    }

    /// 已被判死的本地票**永不回写云端**（sync ④ 的守卫 [`write_back_allowed`]）：
    /// expires_at 更晚的死票一旦回写，会把活票盖掉、污染所有绑池机器。
    #[test]
    fn local_is_newer_refuses_to_overwrite_the_pool_with_a_dead_token() {
        let mut a = acct("n", Some("138"), "dead-local");
        a.invalidated_at = Some(5_000);
        a.expires_at = Some(2_000);
        let it = item("138", "pool-live", Some(1_000));
        // 没有守卫时，expires_at 更晚的死票会被判成「本地更新」——守卫是必需的
        assert!(local_is_newer(&a, &it));
        assert!(!write_back_allowed(&a), "判死的票不许参与本地→云端回写");
        a.invalidated_at = None;
        assert!(write_back_allowed(&a));
    }

    /// 云端 token 被判死（任一客户端 401 上报）：同 token 的本机账号一并标死、不采纳死条目。
    #[test]
    fn a_cloud_invalidated_token_marks_the_same_local_token_dead() {
        let mut accs = vec![acct("n", Some("138"), "same-token")];
        let mut dead = item("138", "same-token", Some(2_000));
        dead.invalidated_at = Some(5_000);
        assert_eq!(merge_into(&mut accs, &[dead], 0), 1);
        assert_eq!(accs[0].token, "same-token");
        assert_eq!(accs[0].invalidated_at, Some(5_000));
    }

    /// 云端那条已判死、但本机持的是**另一张**活票：不跟着标死，回写方向可以覆盖它。
    #[test]
    fn a_different_local_token_is_not_marked_by_a_dead_cloud_row() {
        let mut accs = vec![acct("n", Some("138"), "fresh-local")];
        let mut dead = item("138", "dead-cloud", Some(2_000));
        dead.invalidated_at = Some(5_000);
        assert_eq!(merge_into(&mut accs, &[dead.clone()], 0), 0);
        assert_eq!(accs[0].invalidated_at, None);
        assert!(
            should_upload(&accs[0], &dead, 0),
            "不同票可以覆盖已判死的云端条目"
        );
        let pool = (union_pool(&[dead.clone()], &accs, 0)).0;
        assert_eq!(pool.len(), 1);
        assert_eq!(pool[0].access_token, "fresh-local", "覆盖后云端换成活票");
        assert_eq!(pool[0].invalidated_at, None);
    }

    /// 同一张已判死的票不能洗白云端标记：即使本机对象上还没落标记，也不许回写。
    #[test]
    fn the_same_dead_token_cannot_whitewash_the_cloud_mark() {
        let a = acct("n", Some("138"), "dead-token");
        let mut dead = item("138", "dead-token", Some(2_000));
        dead.invalidated_at = Some(5_000);
        assert!(!should_upload(&a, &dead, 0));
        assert!(!should_upload(&a, &dead, 0));
    }

    /// 主列表上的本地死标绝不借整池 PUT 带进云端池；云端判死只走实时比对后的 `/invalidate`。
    #[test]
    fn union_never_lifts_local_dead_marks_onto_the_pool() {
        let mut a = acct("n", Some("138"), "same-token");
        a.invalidated_at = Some(5_000);
        let cloud = item("138", "same-token", Some(2_000));
        let pool = (union_pool(&[cloud], &[a], 0)).0;
        assert_eq!(pool.len(), 1);
        assert_eq!(pool[0].invalidated_at, None);
    }

    /// 主 → 云隔离铁律：主列表删掉的账号（进了 `local_removed_keys`）只在本机合并时被挡回，
    /// 构造提交给云端的 `union_pool` 时云端池原条目一条不少、key 与墓碑完全不变。
    #[test]
    fn local_removal_never_removes_or_alters_the_cloud_pool_row() {
        let pool_item = item("13800000000", "cloud-at", Some(2_000));
        // 本机 `accounts` 已删（空列表），删除记录里留着本机 key + 打码别名锚点
        let local_removed = vec![removal(&["13800000000", "138****0000"], REMOVED_AT)];
        let (merge_items, stale) = merge_pool_items(&[pool_item.clone()], &local_removed, &[]);
        assert!(merge_items.is_empty(), "本机合并不再拉回主列表");
        assert!(stale.is_empty(), "删除记录还要留着继续拦");

        let (submitted, _) = union_pool(&[pool_item.clone()], &[], 0);
        assert_eq!(submitted.len(), 1, "提交给云端的池里这条原样保留");
        assert_eq!(submitted[0].access_token, "cloud-at");
        assert_eq!(submitted[0].deleted_at, None);
        assert_eq!(submitted[0].invalidated_at, None);

        // 即便本机后来又登录了一个「更新票」的同身份账号要回写，池里那行也只是换票、绝不变成墓碑
        let newer_local = vec![acct("n", Some("13800000000"), &jwt_claims("u1", 999))];
        let mut cloud_jwt = pool_item.clone();
        cloud_jwt.access_token = jwt_claims("u1", 100);
        let (submitted2, _) = union_pool(&[cloud_jwt], &newer_local, 0);
        assert_eq!(submitted2.len(), 1);
        assert_eq!(submitted2[0].deleted_at, None);
    }

    /// 同身份删除记录跨 key 形态（打码 ↔ 全号）拦拉回；本机重新加回后自动放行并清掉记录。
    #[test]
    fn local_removed_matches_masked_identity_and_allows_explicit_readd() {
        let mut cloud = item(
            "17674785984",
            &jwt_with_auth("u9", LOGIN_BEFORE, LOGIN_BEFORE),
            Some(9_999_999_999),
        );
        cloud.updated_at = Some(LOGIN_BEFORE * 1000);
        let blocked = vec![removal(&["176****5984"], REMOVED_AT)];
        let (items, stale) = merge_pool_items(&[cloud.clone()], &blocked, &[]);
        assert!(items.is_empty(), "打码删除记录拦住全号池条目");
        assert!(stale.is_empty(), "同一次登录的票仍要被拦");

        let mut readded = acct("n", Some("176****5984"), &jwt_claims("u9", 200));
        readded.id = "readd-1".into();
        let (items, stale) = merge_pool_items(&[cloud], &blocked, &[readded]);
        assert_eq!(items.len(), 1, "本机重新加回同身份账号后放行");
        assert_eq!(stale, vec![0], "命中的删除记录随放行失效、待清理");
    }

    /// 回归（2026-01-01）：旧版遗留的无时间删除记录让账号永远拉不回来 ——
    /// 「云端 6 个、这台设备只能拉到 5 个」。没有 `removed_at` 就无从判断是否重新登录过 ⇒
    /// 放行一次并清掉记录（自愈）。
    #[test]
    fn legacy_removal_records_without_a_timestamp_heal_and_stop_blocking() {
        let cloud = item(
            "19152062883",
            &jwt_with_auth("u9", LOGIN_AFTER, LOGIN_AFTER),
            Some(9_999_999_999),
        );
        // 旧版落盘形态就是扁平字符串
        let legacy: LocalRemoval = serde_json::from_str(r#""19152062883""#).unwrap();
        assert_eq!(legacy.removed_at, None);
        let (items, stale) = merge_pool_items(&[cloud], &[legacy], &[]);
        assert_eq!(items.len(), 1, "旧版遗留记录不再永久拦截");
        assert_eq!(stale, vec![0], "记录放行后清掉，不再反复参与判断");
    }

    /// 删除后**别处重新登录**（`auth_time` 晚于删除时刻）⇒ 用户又要它了：放行并清记录。
    #[test]
    fn reauthentication_after_removal_unblocks_and_heals() {
        let cloud = item(
            "19152062883",
            &jwt_with_auth("u9", LOGIN_AFTER, LOGIN_AFTER),
            Some(9_999_999_999),
        );
        let blocked = vec![removal(&["19152062883"], REMOVED_AT)];
        let (items, stale) = merge_pool_items(&[cloud], &blocked, &[]);
        assert_eq!(items.len(), 1);
        assert_eq!(stale, vec![0]);
    }

    /// 关键反例：**续签轮换 ≠ 重新登录**。同一 `auth_time` 的票被续签刷新后
    /// （`iat` / `updated_at` 都晚于删除时刻），删除记录必须继续拦 ——
    /// 否则本机删掉的号会被续签「复活」，主 → 云隔离就形同虚设。
    #[test]
    fn a_refreshed_token_does_not_lift_the_local_removal() {
        let mut cloud = item(
            "19152062883",
            &jwt_with_auth("u9", LOGIN_AFTER, LOGIN_BEFORE),
            Some(9_999_999_999),
        );
        cloud.updated_at = Some(REMOVED_AT + 60_000); // 续签后回写，上传时间晚于删除
        let blocked = vec![removal(&["19152062883"], REMOVED_AT)];
        let (items, stale) = merge_pool_items(&[cloud], &blocked, &[]);
        assert!(items.is_empty(), "只是续签过的票仍拦");
        assert!(stale.is_empty(), "记录保留");
    }

    /// 票上读不出 `auth_time`（非 JWT 票）时退回 `updated_at`：不比删除晚就仍拦，
    /// 比删除晚说明上游确实重新发过票 ⇒ 放行。
    #[test]
    fn without_auth_time_falls_back_to_updated_at() {
        let mut old = item("13800000000", "opaque-token", Some(1));
        old.updated_at = Some(REMOVED_AT - 1);
        let blocked = vec![removal(&["13800000000"], REMOVED_AT)];
        let (items, stale) = merge_pool_items(&[old.clone()], &blocked, &[]);
        assert!(items.is_empty(), "上传时间早于删除 ⇒ 仍拦");
        assert!(stale.is_empty());

        let mut newer = old;
        newer.updated_at = Some(REMOVED_AT + 1);
        let (items, stale) = merge_pool_items(&[newer], &blocked, &[]);
        assert_eq!(items.len(), 1, "上传时间晚于删除 ⇒ 放行");
        assert_eq!(stale, vec![0]);
    }

    /// 死票不进池：本机独有且已判死的账号不会新增云端条目。
    #[test]
    fn a_dead_local_only_account_is_not_added_to_the_pool() {
        let mut a = acct("n", Some("138"), "dead-only");
        a.invalidated_at = Some(5_000);
        let pool = (union_pool(&[], &[a], 0)).0;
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
        let stale = item("138", "stale", Some(1_000));
        assert!(!adopt(&mut a, &stale, 0));
        assert_eq!(a.token, "fresh", "更旧的那次轮换绝不能覆盖");
        assert_eq!(a.refresh_token.as_deref(), Some("rt-fresh"));
        assert_eq!(a.expires_at, Some(9_000));
        assert_eq!(a.rt_expires_at, Some(9_001));
    }

    /// 同源之间（云端账号 ↔ 池里那份）：「本地读不出到期」仍按「更旧」处理，
    /// 于是池里那份读得出到期的票算新 —— 不这么判，另一台机器换到的新链永远收不进来。
    #[test]
    fn unknown_local_expiry_is_treated_as_older_within_the_cloud_class() {
        let mut a = acct("n", Some("138"), "local");
        assert!(adopt(&mut a, &item("138", "cloud", Some(1)), 0));
        assert_eq!(a.token, "cloud");
    }

    #[test]
    fn copies_only_the_gaps_when_not_newer() {
        let mut a = acct("n", None, "local");
        a.expires_at = Some(9_000);
        assert!(
            adopt(&mut a, &item("138", "older", Some(1_000)), 0),
            "补空字段也算改动"
        );
        assert_eq!(a.token, "local", "凭证不动");
        assert_eq!(a.phone.as_deref(), Some("138"), "本地缺的手机号补上");
        assert_eq!(a.refresh_token.as_deref(), Some("rt-older"), "本地没有 RT 时补上");
        assert_eq!(a.rt_expires_at, Some(1_001));
    }

    // ── 同账号合并优先级：本地 > 云端 > 导入（assistant 没有导入类）────────

    /// 池里那一条签发得更晚（`iat` 更大）⇒ 单链轮换已把本机旧 AT 顶掉，本机无论来源都必须换血。
    #[test]
    fn a_newer_pool_rotation_overwrites_a_usable_local_account_even_if_local_login() {
        let local = jwt_claims("s", 100);
        let cloud = jwt_claims("s", 900); // 池里那张更「新」
        let mut a = acct("n", Some("138"), &local);
        a.refresh_token = Some("rt-local".into());
        a.expires_at = Some(2_000_000);
        a.rt_expires_at = Some(3_000_000);
        a.invalidated_at = Some(50);
        let it = item("138", &cloud, Some(4_000_000));
        assert!(adopt(&mut a, &it, 0), "池里票更新 ⇒ 换血，旧 AT 已被轮换踢下线");
        assert_eq!(a.token, cloud);
        assert_eq!(a.refresh_token.as_deref(), Some(format!("rt-{cloud}").as_str()));
        assert_eq!(a.invalidated_at, None, "换血顺带清掉本机死标与退避");
    }

    /// 本机票比池里那份**更新**（刚在本机续出来）时，采纳只补缺失字段、不拿旧票盖新票。
    #[test]
    fn adopt_does_not_overwrite_a_newer_local_ticket_but_fills_missing_fields() {
        let mut a = acct("n", Some("173****6803"), &jwt_claims("sub-1", 900));
        a.refresh_token = None;
        let mut it = item("1736803", &jwt_claims("sub-1", 100), Some(4_000_000));
        it.phone = "173****6803".into();
        assert!(adopt(&mut a, &it, 0), "补空 RT 与过期时间算改动");
        assert_eq!(a.token, jwt_claims("sub-1", 900), "新票不被旧票盖回");
        assert_eq!(a.refresh_token.as_deref(), Some(format!("rt-{}", jwt_claims("sub-1", 100)).as_str()));
    }

    /// 本地这份**不可用**（续签链已过期）⇒ 来源优先级让位，可用就无条件换血。
    #[test]
    fn an_unusable_local_ticket_is_overwritten_by_any_usable_copy() {
        let mut a = acct("n", Some("138"), "dead-local");
        a.refresh_token = Some("rt-dead".into());
        a.expires_at = Some(1_000);
        a.rt_expires_at = Some(1_000); // 1e6 ms，早已过期
        // 池里那份同样很旧，但按现在的时钟仍然可用 —— 不可用的本机票没资格挑三拣四
        let it = item("138", "pool-live", Some(9_000));
        assert!(adopt(&mut a, &it, 2_000_000));
        assert_eq!(a.token, "pool-live");
        assert_eq!(a.refresh_token.as_deref(), Some("rt-pool-live"));
    }

    /// 反过来也成立：池里那份自己不可用时，绝不能拿它盖掉一条可用的本地票。
    #[test]
    fn an_unusable_pool_copy_never_replaces_a_usable_local_account() {
        let mut a = acct("n", Some("138"), "live-local");
        a.refresh_token = Some("rt-live".into());
        a.expires_at = Some(9_000);
        a.rt_expires_at = Some(9_000);
        let dead = item("138", "pool-dead", Some(1_000)); // rt 1e6 ms，已过期
        assert!(!adopt(&mut a, &dead, 2_000_000));
        assert_eq!(a.token, "live-local");
    }


    /// 失效条目**不接管**：池里那份已过期 / 续签链已过期时，连建新账号都跳过。
    #[test]
    fn a_dead_pool_item_is_never_taken_over_as_a_new_account() {
        let mut accs: Vec<Account> = Vec::new();
        let dead = item("138", "pool-dead", Some(1)); // rt 2e3 ms，早已过期
        assert_eq!(merge_into(&mut accs, &[dead], 2_000_000), 0);
        assert!(accs.is_empty(), "接进来只会多一条签不动的账号");
    }

    /// 本机没有匹配账号时，失效条目也不许「补」任何字段（手机号、到期时间、RT 都不行）。
    #[test]
    fn nothing_is_filled_in_from_a_dead_pool_copy() {
        let mut a = acct("n", None, "live");
        a.refresh_token = Some("rt-live".into());
        a.expires_at = Some(9_000);
        a.rt_expires_at = Some(9_000);
        let dead = item("138", "pool-dead", Some(1));
        assert!(!adopt(&mut a, &dead, 2_000_000));
        assert_eq!(a.phone, None, "失效条目不许补手机号");
        assert_eq!(a.token, "live");
        assert_eq!(a.refresh_token.as_deref(), Some("rt-live"));
    }

    #[test]
    fn blank_tokens_are_ignored_entirely() {
        let mut a = acct("n", Some("138"), "keep");
        let mut empty = item("138", "   ", Some(99_999));
        empty.refresh_token = String::new();
        assert!(!adopt(&mut a, &empty, 0));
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
        let blank = item("138", "older", None);
        assert!(!adopt(&mut a, &blank, 0));
        assert_eq!(a.token, "keep");
        assert_eq!(a.refresh_token.as_deref(), Some("rt-keep"));
    }

    /// 两侧字段都是 null、票却读得出到期时，**必须**比出个新旧。
    ///
    /// 以前云端那条 `expires_at: null` 一律判成「不更新」，本机就永远收养不到别的机器
    /// 换到的新链；而上传的那一份又带着 null 下去，下一台机器同样读不出到期。
    #[test]
    fn null_expiry_rows_are_still_compared_by_the_ticket() {
        let jwt = signed_jwt_with_exp(1_800_000_000);
        let mut a = acct("n", Some("138"), &jwt);
        a.refresh_token = Some("rt-local".into());
        let mut cloud = item("138", &signed_jwt_with_exp(1_800_003_600), None);
        cloud.expires_at = None;
        assert!(
            adopt(&mut a, &cloud, 0),
            "两边字段都空，也要按票里的 exp 判新旧"
        );
        assert!(a.token.starts_with("eyJ"), "采纳的是云端那张票");
        // 采纳之后本地必须有一个**能拿来判下次续签**的到期时间，不能还是 null
        assert_eq!(a.expires_at, Some(1_800_003_600_000));
        // 上传时同理：票读得出到期就不该交 null 上去
        let mut blank = acct("m", Some("139"), &signed_jwt_with_exp(1_800_007_200));
        blank.expires_at = None;
        assert_eq!(to_item(&blank).expires_at, Some(1_800_007_200_000));
    }

    /// 拼一张本项目真实形态的票（三段式 JWT，载荷里 `exp` 是**秒**）。
    fn signed_jwt_with_exp(exp: i64) -> String {
        use base64::engine::general_purpose::STANDARD;
        use base64::Engine as _;
        let payload = format!(r#"{{"iss":"https://www.workbuddy.cn","exp":{exp}}}"#);
        let b64 = STANDARD
            .encode(payload)
            .replace('+', "-")
            .replace('/', "_")
            .trim_end_matches('=')
            .to_string();
        format!("eyJhbGciOiJSUzI1NiJ9.{b64}.sig")
    }

    // ── 并集 ────────────────────────────────────────────────────────────

    #[test]
    fn merge_is_a_union_and_a_stale_pool_copy_never_overwrites_a_newer_local_ticket() {
        let local_tok = jwt_claims("u-111", 900);
        let mut a0 = acct("本地登录", Some("13800000111"), &local_tok);
        a0.expires_at = Some(5_000);
        a0.rt_expires_at = Some(6_000);
        let mut accs = vec![a0];
        let pool_at = jwt_claims("u-111", 100);
        let expected_rt = format!("rt-{pool_at}");
        let pool_old = item("13800000111", &pool_at, Some(2_000));
        let mut pool_new = item("222", "t2", Some(1));
        pool_new.phone = "222".into();
        let changed = merge_into(&mut accs, &[pool_old, pool_new], 0);
        assert_eq!(accs.len(), 2, "本地独有的一个都不许删");
        assert_eq!(changed, 2, "补空字段 + 新增一个");
        assert_eq!(accs[0].token, local_tok, "本机票 iat 更新，不被池里旧票盖回");
        assert_eq!(accs[0].refresh_token.as_deref(), Some(expected_rt.as_str()), "缺的 RT 照补");
        assert_eq!(accs[1].phone.as_deref(), Some("222"));
    }

    #[test]
    fn merge_skips_items_without_a_key() {
        let mut accs = vec![acct("a", Some("111"), "t1")];
        let mut keyless = item("", "t", Some(5));
        keyless.key = String::new();
        assert_eq!(merge_into(&mut accs, &[keyless], 0), 0);
        assert_eq!(accs.len(), 1);
    }

    #[test]
    fn merge_round_trips_through_item_and_back() {
        let original = {
            let mut a = acct("demo-user", Some("13800000000"), "at");
            a.expires_at = Some(1_760_000_000_000);
            a.rt_expires_at = Some(1_770_000_000_000);
            a.refresh_token = Some("rt".into());
            a
        };
        let as_item = to_item(&original);
        assert_eq!(as_item.key, "13800000000");
        assert_eq!(as_item.access_token, "at");

        // 另一台机器收到这一条：本地没有 → 建一个新账号，字段逐项相等
        let born = account_from_item(&as_item);
        assert_eq!(born.token, "at");
        assert_eq!(born.refresh_token.as_deref(), Some("rt"));
        assert_eq!(born.expires_at, Some(1_760_000_000_000));
        assert_eq!(born.rt_expires_at, Some(1_770_000_000_000));
        assert_eq!(item_key_of(&born), "13800000000", "两机认的是同一个 key");
        assert_eq!(born.name, "demo-user");
    }

    #[test]
    fn account_from_item_falls_back_to_a_generated_name() {
        let mut nameless = item("13800000000", "t", Some(1));
        nameless.name = String::new();
        assert_eq!(account_from_item(&nameless).name, "账号-138000");
    }

    /// 造一张只带 `sub` / `iat` 的 JWT（本地不验签，只用来判身份与新旧）。
    fn jwt_claims(sub: &str, iat: i64) -> String {
        use base64::Engine as _;
        let payload = format!(r#"{{"sub":"{sub}","iat":{iat}}}"#);
        let enc = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(payload.as_bytes());
        format!("h.{enc}.s")
    }

    /// 带 `auth_time` 的 JWT：`iat` 可被续签刷新，`auth_time` 只在重新登录时才变
    fn jwt_with_auth(sub: &str, iat: i64, auth_time: i64) -> String {
        use base64::Engine as _;
        let payload = format!(r#"{{"sub":"{sub}","iat":{iat},"auth_time":{auth_time}}}"#);
        let enc = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(payload.as_bytes());
        format!("h.{enc}.s")
    }

    /// 回归（2026-10-24 实测）：本机那条手机号被打码 `138****0000`，池里那条是完整号码
    /// `13800000000` —— 只比 key 就并不到一起，一次导入出现**两条同名账号，一真一假**。
    /// 而且池里那张是 09-28 的死票，`exp` 反而更晚，不能被它盖掉。
    #[test]
    fn masked_phone_merges_by_subject_and_never_downgrades_the_token() {
        let fresh = jwt_claims("aaaaaaaa-0000", 1_700);
        let stale = jwt_claims("aaaaaaaa-0000", 900);
        let mut accs = vec![{
            let mut a = acct("demo-user", Some("138****0000"), &fresh);
            a.expires_at = Some(500_000);
            a
        }];
        let mut pool_item = item("13800000000", &stale, Some(900_000));
        pool_item.name = "demo-user".into();

        merge_into(&mut accs, &[pool_item], 0);

        assert_eq!(accs.len(), 1, "同一个 sub 不该变成两条");
        assert_eq!(accs[0].token, fresh, "死票的 exp 更晚也不许盖掉活票");
    }

    #[test]
    fn local_removed_blocks_local_merge_but_keeps_cloud_submission() {
        let live = vec![
            item("13800000000", "t138", Some(500_000)),
            item("13900000000", "t139", Some(500_000)),
        ];
        let local_removed = vec![removal(&["13800000000"], REMOVED_AT)];

        // 本地合并快照：滤掉主列表删的 138；但提交给云端的 live_items 里 138 仍在
        let (merge_items, stale) = merge_pool_items(&live, &local_removed, &[]);
        assert_eq!(merge_items.len(), 1);
        assert_eq!(merge_items[0].key, "13900000000");
        assert!(stale.is_empty(), "删除记录继续生效");
        assert_eq!(live.len(), 2, "提交用的云端活条目绝不能被本机黑名单过滤");

        // 用户又主动把该号加回本地 accounts：删除记录自动失效，合并照常
        let readded = vec![acct("back", Some("13800000000"), "t138")];
        let (merge_after_readd, stale) = merge_pool_items(&live, &local_removed, &readded);
        assert_eq!(merge_after_readd.len(), 2, "本地已有同 key 账号时黑名单不再拦截");
        assert_eq!(stale, vec![0], "命中的记录随之失效");
    }

    #[test]
    fn newer_iat_wins_even_when_its_expiry_is_earlier() {
        let mut a = acct("n", Some("138"), &jwt_claims("s", 100));
        a.expires_at = Some(900_000);
        let mut it = item("138", &jwt_claims("s", 300), Some(500_000));
        it.refresh_token = "rt-new".into();

        assert!(adopt(&mut a, &it, 0));
        assert_eq!(a.token, jwt_claims("s", 300), "签发时间更晚 ⇒ 采用");
        assert_eq!(a.refresh_token.as_deref(), Some("rt-new"));
    }

    #[test]
    fn union_pool_replaces_a_stale_cloud_entry_for_the_same_account() {
        let fresh = jwt_claims("s1", 1_700);
        let stale = jwt_claims("s1", 900);
        let cloud = vec![item("13800000000", &stale, Some(900_000))];
        let local = vec![{
            let mut a = acct("demo-user", Some("138****0000"), &fresh);
            a.expires_at = Some(500_000);
            a
        }];

        let pool = (union_pool(&cloud, &local, 0)).0;

        assert_eq!(pool.len(), 1, "同一账号不许在池里留两份");
        assert_eq!(pool[0].access_token, fresh, "用本机的新票替换云端的死票");
    }

    #[test]
    fn account_from_item_without_phone_leaves_it_empty_instead_of_blank_string() {
        let mut no_phone = item("x", "t", Some(1));
        no_phone.phone = String::new();
        assert_eq!(account_from_item(&no_phone).phone, None);
    }

    // ── 提交正文必须带全本机账号 ────────────────────────────────────────
    //
    // 「绑定后新增的账号会自动上云」这条承诺就落在这里：`PUT` 是整池替换，
    // 正文里少一个 key，云端那一池就少一个账号。

    #[test]
    fn union_pool_carries_local_only_accounts_into_the_body() {
        let cloud = vec![item("13800000111", "cloud", Some(10))];
        let local = vec![
            acct("交集", Some("13800000111"), "local-a"),
            acct("本机新增", Some("13800000222"), "local-b"),
        ];
        let pool = (union_pool(&cloud, &local, 0)).0;
        assert_eq!(pool.len(), 2, "本机新增的账号必须进正文");
        assert_eq!(pool[1].key, "13800000222");
        assert_eq!(pool[1].access_token, "local-b");
    }

    #[test]
    fn union_pool_keeps_the_leased_copy_for_a_cloud_account_that_is_not_newer() {
        // 云端来源的账号、本机这份又不更新 ⇒ 保留**闸带回来的**那一条：
        // 闸里那份是云端的最新轮换，本机那份可能在别处已经被换掉了。
        // 所有来源一视同仁：本机票不更新就保留租约快照那份。
        let cloud = vec![item("111", "leased", Some(10))];
        let local = vec![acct("交集", Some("111"), "stale-local")];
        let pool = (union_pool(&cloud, &local, 0)).0;
        assert_eq!(pool.len(), 1, "同一个 key 不许出现两条");
        assert_eq!(pool[0].access_token, "leased");
    }

    // ── 墓碑粘住：只有显式恢复的 key 才回传 ─────────────────────────────

    /// 云端墓碑里的 key 默认不回传（否则服务端会忽略它，本机快照还以为已复活）。
    #[test]
    fn tombstoned_keys_are_held_back_unless_explicitly_revived() {
        let deleted = vec![item("138", "at-1", Some(1)), item("139", "at-2", Some(2))];
        let revive: HashSet<String> = ["139".to_string()].into_iter().collect();
        let held = blocked_uploads(&deleted, &revive);
        assert!(held.contains("138"));
        assert!(!held.contains("139"), "显式恢复的 key 不受墓碑阻挡");
        assert_eq!(held.len(), 1);
    }

    /// `revive` 只来自云端页「点了恢复」的账号，按 key 排序去重，并带上同身份墓碑原始 key。
    #[test]
    fn revive_keys_follow_the_accounts_being_restored() {
        let restored = acct("恢复的", Some("13900000000"), "t1");
        let other = acct("别的", Some("13800000000"), "t2");
        let reviving: HashSet<String> = [restored.id.clone()].into_iter().collect();
        assert_eq!(
            revive_keys_of(&[other, restored.clone()], &reviving, &[], 0),
            vec!["13900000000".to_string()],
            "票不比墓碑新的账号不因自动同步进 revive"
        );

        // 墓碑存的是打码 key：云端页手动恢复照样点名，并带上墓碑原始 key
        let mut tomb = item("139****0000", &jwt_claims("u139", 500), None);
        tomb.deleted_at = Some(1_700_000_000_000);
        tomb.phone = "139****0000".into();
        let mut restored_full = acct("恢复的", Some("139****0000"), &jwt_claims("u139", 100));
        restored_full.id = restored.id.clone();
        let got = revive_keys_of(&[restored_full.clone()], &reviving, &[tomb.clone()], 0);
        assert!(got.contains(&"139****0000".to_string()), "云端页恢复必须带上同身份墓碑原始 key");

        // 本机残留旧票（iat 更小）→ 不自动复活，lease_tomb_blocked 仍拦截
        assert!(lease_tomb_blocked(&[tomb.clone()], &restored_full, &HashSet::new()));
        assert!(revive_keys_of(&[restored_full], &HashSet::new(), &[tomb], 0).is_empty());
    }

    #[test]
    fn union_pool_of_an_empty_cloud_is_just_the_local_accounts() {
        let local = vec![acct("a", Some("1"), "t1"), acct("b", Some("2"), "t2")];
        assert_eq!((union_pool(&[], &local, 0)).0.len(), 2);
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
    fn config_file_carries_the_binding_and_the_cloud_set() {
        let cfg = BrokerConfig {
            pool_uuid: Some("abc".into()),
            machine_id: "m-1".into(),
            cloud_ids: vec!["id-1".into()],
            origin_seeded: true,
            cloud_keys: vec!["138".into()],
            renewer_seen: true,
            deleted_keys: vec![],
            local_removed: vec![removal(&["139"], REMOVED_AT)],
            deleted_items: vec![],
            reviving_ids: vec![],
        };
        let json = serde_json::to_string(&cfg).unwrap();
        assert!(json.contains("pool_uuid"));
        assert!(json.contains("machine_id"));
        assert!(json.contains("cloud_ids"));
        assert!(json.contains("origin_seeded"));
        assert!(json.contains("renewer_seen"));
        assert!(json.contains("deleted_keys"));
        assert!(json.contains("local_removed_keys"), "落盘键名沿用旧版，升级前后同一份配置");
        assert!(!json.contains("version"), "版本号是运行时状态，不该落盘");

        // 旧版 `local_removed_keys: ["139"]`（扁平字符串数组）必须能读成无时间记录，不丢标记
        let legacy: BrokerConfig =
            serde_json::from_str(r#"{"pool_uuid":"abc","local_removed_keys":["139","sub:x"]}"#)
                .unwrap();
        assert_eq!(legacy.local_removed.len(), 2);
        assert!(legacy.local_removed.iter().all(|r| r.removed_at.is_none()));
        assert!(legacy.local_removed[0].has_anchor("139"));

        // 新版写回的结构能原样读回
        let roundtrip: BrokerConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(roundtrip.local_removed, cfg.local_removed);

        // 旧版本残留的未知字段要能读进来而不是整份报废；
        // 老文件缺各项必须能读成默认值（升级那一刻不能删任何账号，也不能认错续签设备）
        let restored: BrokerConfig =
            serde_json::from_str(r#"{"pool_uuid":"abc","enabled":true,"url":"x"}"#).unwrap();
        assert_eq!(restored.pool_uuid.as_deref(), Some("abc"));
        assert!(restored.cloud_ids.is_empty());
        assert!(restored.machine_id.is_empty());
        assert!(!restored.origin_seeded);
        assert!(!restored.renewer_seen);
    }

    #[test]
    fn self_id_combines_client_type_and_machine() {
        let id = format!("{}:machine-1234", CLIENT_TYPE);
        assert_eq!(short_self_id(&id), format!("{}:machine-", CLIENT_TYPE));
        assert_eq!(short_self_id("no-colon-here"), "no-colon-here");
    }

    #[test]
    fn dead_marks_only_apply_to_unchanged_tokens_on_fresh_disk_state() {
        let mut marked = vec![
            acct("a", None, "at-dead"),
            acct("b", None, "at-rotated-old"),
        ];
        marked[0].invalidated_at = Some(100);
        marked[1].invalidated_at = Some(100);
        let mut latest = vec![
            acct("a", None, "at-dead"),
            acct("b", None, "at-rotated-NEW"),
        ];
        assert_eq!(apply_dead_marks_to_latest(&mut latest, &marked), 1);
        assert_eq!(latest[0].invalidated_at, Some(100), "token 没变 ⇒ 贴死标");
        assert_eq!(latest[1].invalidated_at, None, "并发窗口里已换新票 ⇒ 不贴旧票死标");
    }

    #[test]
    fn pool_accounts_obey_the_renewer_and_local_only_accounts_self_renew() {
        assert!(!can_renew_locally(true, false), "池内账号在非续签设备上不续（不论当初是不是本机登录）");
        assert!(can_renew_locally(true, true), "池内账号在池 renewer 设备上续");
        assert!(can_renew_locally(false, false), "本机独有（不在池里）的账号由本机自己续");
        assert!(can_renew_locally(false, true), "本机独有账号在 renewer 本机同样可续");
    }

    /// 合并后只登记**新出现**的账号；本机登录后上传的老账号不能被改判成云端。
    #[test]
    fn adopted_accounts_are_registered_but_local_uploads_stay_local() {
        let local = acct("local", Some("111"), "t-local");
        let adopted = acct("adopted", Some("222"), "t-adopted");
        let before: HashSet<String> = [local.id.clone()].into_iter().collect();
        let mut cloud = HashSet::new();
        note_adopted(&[local, adopted], &before, &mut cloud);
        assert!(!cloud.contains("id-local"), "本机登录后上传的账号仍是本地");
        assert!(cloud.contains("id-adopted"), "合并时才出现的账号才是云端");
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
    }

    #[test]
    fn cloud_view_hides_pending_deletions_and_sorts_tombstones() {
        let cache = CloudCache {
            uuid: "u".into(),
            items: vec![
                item("138", "alive", Some(1)),
                item("139", "pending", Some(1)),
            ],
            deleted: vec![
                PoolItem {
                    key: "old".into(),
                    name: "旧".into(),
                    deleted_at: Some(10),
                    ..PoolItem::default()
                },
                PoolItem {
                    key: "older".into(),
                    name: "更旧".into(),
                    deleted_at: Some(20),
                    ..PoolItem::default()
                },
            ],
            version: Some(7),
            at_ms: 123,
        };
        let pending: HashSet<String> = ["139".to_string()].into_iter().collect();
        let view = cloud_view(&cache, &pending, &[], &[], false, None);
        let keys: Vec<&str> = view.accounts.iter().map(|a| a.key.as_str()).collect();
        assert_eq!(keys, vec!["138"], "已请求删除、还没提交的不该出现在在线列表");
        let tomb: Vec<&str> = view.deleted.iter().map(|a| a.key.as_str()).collect();
        assert_eq!(tomb, vec!["older", "old"], "墓碑按删除时间倒序");
        assert_eq!(view.version, Some(7));
    }

    /// 云端弹窗要能解释「云端 6 个、主列表只有 5 个」：被本机删除记录挡下的那条标 `local_removed`；
    /// 删除后重新登录过的（记录已失效）不标 —— 判据与同步合并同一套。
    #[test]
    fn cloud_view_marks_accounts_skipped_by_local_removal() {
        let mut blocked_item = item("13800000000", "opaque-old", Some(1));
        blocked_item.updated_at = Some(REMOVED_AT - 1);
        let reauthed = item(
            "13900000000",
            &jwt_with_auth("u9", LOGIN_AFTER, LOGIN_AFTER),
            Some(2),
        );
        let cache = CloudCache {
            uuid: "u".into(),
            items: vec![blocked_item, reauthed],
            deleted: Vec::new(),
            version: Some(1),
            at_ms: 1,
        };
        let removals = vec![
            removal(&["13800000000"], REMOVED_AT),
            removal(&["13900000000"], REMOVED_AT),
        ];
        let view = cloud_view(&cache, &HashSet::new(), &removals, &[], false, None);
        assert!(view.accounts[0].local_removed, "被删除记录拦住的条目要标出来");
        assert!(
            !view.accounts[1].local_removed,
            "删除后重新登录过的不再标（合并时会放行并清记录）"
        );

        // 本机已有同身份账号（重新加回）⇒ 同步不会跳过，界面也不该标
        let readded = vec![acct("back", Some("13800000000"), "opaque-old")];
        let view = cloud_view(&cache, &HashSet::new(), &removals, &readded, false, None);
        assert!(!view.accounts[0].local_removed);
    }

    #[test]
    fn cloud_snapshot_never_carries_tokens() {
        // 弹窗只需要认人 + 看有效期：整条序列化出去时不能带票
        let view = cloud_view(
            &CloudCache {
                uuid: "u".into(),
                items: vec![item("138", "a", Some(1))],
                deleted: Vec::new(),
                version: Some(1),
                at_ms: 1,
            },
            &HashSet::new(),
            &[],
            &[],
            false,
            None,
        );
        let json = serde_json::to_string(&view).unwrap();
        assert!(!json.contains("access_token"));
        assert!(!json.contains("refresh_token"));
        assert!(json.contains("\"accounts\""));
    }

    #[test]
    fn cloud_view_projects_invalidated_at_for_grey_out() {
        // 云端弹窗要按 invalidated_at 把失效条目整行置灰，字段必须透传出去
        let mut dead = item("138", "dead", Some(1));
        dead.invalidated_at = Some(777);
        let view = cloud_view(
            &CloudCache {
                uuid: "u".into(),
                items: vec![dead, item("139", "alive", Some(1))],
                deleted: Vec::new(),
                version: Some(1),
                at_ms: 1,
            },
            &HashSet::new(),
            &[],
            &[],
            false,
            None,
        );
        let dead_row = view.accounts.iter().find(|a| a.key == "138").unwrap();
        assert_eq!(dead_row.invalidated_at, Some(777));
        let alive_row = view.accounts.iter().find(|a| a.key == "139").unwrap();
        assert_eq!(alive_row.invalidated_at, None);
    }

    // ── 本地 → 云端方向（[`should_upload`]）────────────────────────────
    //
    // 与 [`adopt`] 同一套来源优先级：本地登录（Local）可用就保留本机这份并覆盖云端
    // （本机无条件自动续签）；云端来源（Cloud）只在严格更新时回写；死票（判死 /
    // 链过期）任何情况下都不进池。

    /// 本机票比池里旧（哪怕当初是本机登录）⇒ 绝不回写旧票顶掉池里的新链；
    /// 只有本机票严格更新（刚续签 / 刚 OAuth 登录）才回写。
    #[test]
    fn local_upload_follows_iat_freshness_not_login_origin() {
        let older_local = acct("n", Some("138"), &jwt_claims("sub-138", 1_000));
        let cloud = item("138", &jwt_claims("sub-138", 2_000), None);
        assert!(!should_upload(&older_local, &cloud, 0), "旧本地票不能顶掉池里新票");
        let pool = (union_pool(&[cloud.clone()], &[older_local], 0)).0;
        assert_eq!(pool.len(), 1);
        assert_eq!(pool[0].access_token, jwt_claims("sub-138", 2_000));

        let newer_local = acct("n", Some("138"), &jwt_claims("sub-138", 3_000));
        assert!(should_upload(&newer_local, &cloud, 0), "本机刚续出的新票可以回写");
        let pool2 = (union_pool(&[cloud.clone()], &[newer_local], 0)).0;
        assert_eq!(pool2[0].access_token, jwt_claims("sub-138", 3_000));
    }

    /// 云端同步来的副本（Cloud）：池里那份可用且严格更新时本机旧副本不回写，
    /// 等本机续签追过去 —— 否则两台机器的副本来回互盖，同步永不收敛。
    #[test]
    fn a_stale_cloud_copy_never_overwrites_a_newer_pool_token() {
        let a = acct("n", Some("138"), &jwt_claims("sub-138", 1_000));
        assert!(!should_upload(&a, &item("138", &jwt_claims("sub-138", 2_000), None), 0));
    }

    /// 池里那份已经不可用（续签链过期）：本机可用就压回去 —— 救场方向不设新旧闸。
    #[test]
    fn a_local_token_still_beats_a_dead_pool_row() {
        let a = acct("n", Some("138"), &jwt_claims("sub-138", 1_000));
        let mut it = item("138", &jwt_claims("sub-138", 2_000), None);
        it.rt_expires_at = Some(0);
        assert!(should_upload(&a, &it, 0));
    }

    #[test]
    fn a_cloud_account_only_uploads_when_it_is_strictly_newer() {
        let mut a = acct("n", Some("138"), "local");
        a.expires_at = Some(1_000);
        let pool = item("138", "pool", Some(2_000));
        assert!(!should_upload(&a, &pool, 0));
        a.expires_at = Some(3_000);
        assert!(should_upload(&a, &pool, 0));
    }

    /// 同一账号本机挂打码手机号 key、池里挂全号 key：回写落在原槽位，绝不另插一行。
    #[test]
    fn union_pool_merges_masked_local_into_full_key_slot_without_duplicating() {
        let mut pool_item = item("17674785984", &jwt_claims("u-9", 200), None);
        pool_item.phone = "176****5984".into();
        let mut local = acct("用户甲", Some("176****5984"), &jwt_claims("u-9", 300));
        local.id = "local-uuid-1".into();
        local.expires_at = Some(9_999_999_999);
        let (pool, replaced) = union_pool(&[pool_item], &[local], 0);
        assert_eq!(pool.len(), 1, "同一身份只占一个池槽位");
        assert_eq!(pool[0].key, "17674785984", "保留全号 key 不降级");
        assert_eq!(replaced, 1, "本机票 iat 更新，覆盖槽位里的旧票");
        assert_eq!(pool[0].access_token, jwt_claims("u-9", 300));
    }

    /// 本地新增/新登录的账号（`iat` 比墓碑票新）同步时直接覆盖同身份墓碑：
    /// 进 revive 名单、不被 lease_tomb_blocked 拦截、提交行 key 对齐墓碑 key 原位覆盖。
    #[test]
    fn newer_local_login_overrides_same_identity_tombstone() {
        let mut tomb = item("173****6803", &jwt_claims("u-173", 1_000), None);
        tomb.deleted_at = Some(1_700_000_000_000);
        tomb.phone = "173****6803".into();
        use base64::Engine as _;
        let payload = r#"{"sub":"u-173","iat":2000,"preferred_username":"17300006803"}"#;
        let enc = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(payload.as_bytes());
        let full_jwt = format!("h.{enc}.s");
        let mut fresh = acct("用户", Some("173****6803"), &full_jwt);
        fresh.id = "fresh-local-id".into();
        fresh.expires_at = Some(9_999_999_999_999);
        fresh.refresh_token = Some("rt-new".into());

        let keys = revive_keys_of(&[fresh.clone()], &HashSet::new(), &[tomb.clone()], 0);
        let rset: HashSet<String> = keys.iter().cloned().collect();
        assert!(rset.contains("173****6803"), "墓碑原始 key 必须进 revive");
        assert!(!lease_tomb_blocked(&[tomb.clone()], &fresh, &rset), "新票覆盖墓碑不再被拦");
        assert!(account_usable(&fresh, 0));

        let (mut pool, _) = union_pool(&[], &[fresh], 0);
        align_pool_keys_to_revive_tombs(&mut pool, &[tomb], &rset);
        assert_eq!(pool.len(), 1);
        assert_eq!(pool[0].key, "173****6803", "提交 key 对齐墓碑 key，服务端原位覆盖");
        assert_eq!(pool[0].phone, "17300006803", "手机号字段仍写全号不丢信息");
        assert_eq!(pool[0].deleted_at, None);
        assert_eq!(pool[0].invalidated_at, None);
    }

    /// 判死或已过期的本地账号即使 `iat` 看起来新，也不自动覆盖墓碑。
    #[test]
    fn unusable_local_account_never_overrides_tombstone() {
        let mut tomb = item("t", &jwt_claims("u-1", 10), None);
        tomb.deleted_at = Some(100);
        tomb.phone = "138****0000".into();
        let mut dead_local = acct("n", Some("13800000000"), &jwt_claims("u-1", 99));
        dead_local.expires_at = Some(9_999_999_999_999);
        dead_local.invalidated_at = Some(50);
        assert!(!local_overrides_tomb(&dead_local, &tomb, 0), "本机死标账号不自动覆盖墓碑");
        let fresh_local = acct("n", Some("13800000000"), &jwt_claims("u-1", 99));
        assert!(local_overrides_tomb(&fresh_local, &tomb, 0), "可用且 iat 更新的本地账号覆盖墓碑");
    }

    /// 云端墓碑 key 与本机 key 因打码/昵称不同而字符串不等、但属同一身份时，照样拦住回传。
    #[test]
    fn lease_tomb_blocked_matches_same_identity_across_different_keys() {
        let mut tomb = item("173****6803", "at-old", None);
        tomb.deleted_at = Some(1_700_000_000_000);
        tomb.phone = "173****6803".into();
        let mut local = acct("173****6803", Some("173****6803"), "at-new");
        local.id = "dev-1".into();
        assert!(lease_tomb_blocked(&[tomb.clone()], &local, &HashSet::new()));
        // 显式恢复名单里点名墓碑 key 时不拦
        let revive: HashSet<String> = ["173****6803".to_string()].into_iter().collect();
        assert!(!lease_tomb_blocked(&[tomb], &local, &revive));
    }

    #[test]
    fn dead_or_unusable_local_tickets_are_never_uploaded() {
        // 被判死：无论池里那条如何都不回写
        let mut dead = acct("n", Some("138"), "dead");
        dead.invalidated_at = Some(1);
        assert!(!should_upload(&dead, &item("138", "pool", Some(1)), 0));

        // 续签链过期 = 不可用：同样不许回写（那会把死票污染进池）
        let mut expired = acct("m", Some("139"), "expired");
        expired.refresh_token = Some("rt-expired".into());
        expired.rt_expires_at = Some(1_000);
        assert!(!should_upload(&expired, &item("139", "pool", Some(1)), 2_000_000));
    }



    #[test]
    fn uploads_only_a_strictly_newer_local_ticket() {
        let mut a = acct("n", Some("138"), "new");
        a.expires_at = Some(2_000);
        assert!(local_is_newer(&a, &item("138", "old", Some(1_000))));

        // 反向：本机更旧绝不能盖云端 —— 那等于把别的机器刚续好的凭证作废，
        // 两台机器来回盖就是同步永不收敛。
        a.expires_at = Some(1_000);
        assert!(!local_is_newer(&a, &item("138", "cloud", Some(2_000))));
        // 同一到期时间也不算更新（严格大于）
        a.expires_at = Some(2_000);
        assert!(!local_is_newer(&a, &item("138", "cloud", Some(2_000))));
    }

    /// 单侧读不出到期：读得出的算新（与云端 → 本地方向同一条规则的方向版本）。
    #[test]
    fn a_readable_local_expiry_beats_a_pool_entry_with_no_expiry() {
        let mut a = acct("n", Some("138"), "local");
        a.expires_at = Some(1_000);
        assert!(local_is_newer(&a, &item("138", "cloud", None)));
        // 反过来「不知道」不等于「更旧」：本机读不出到期就不许盖云端
        a.expires_at = None;
        assert!(!local_is_newer(&a, &item("138", "cloud", None)));
    }

    /// 两个方向必须**互斥**：同一对凭证不能既「该采纳云端」又「该回写云端」，
    /// 否则两台机器每轮同步都会改一次整池版本，永远收敛不了。
    /// （用两条方向判据本身，不用 `adopt` 的返回值 —— 它还会因为「补上空字段」返回 true，
    /// 那不是覆盖，不构成收敛问题。）
    #[test]
    fn the_two_directions_never_both_claim_to_be_newer() {
        let cases: [(Account, PoolItem); 4] = [
            (acct("a", Some("1"), "opaque"), item("1", "other", None)),
            ({
                let mut a = acct("b", Some("2"), "x");
                a.expires_at = Some(1_000);
                a
            }, item("2", "y", Some(2_000))),
            ({
                let mut a = acct("c", Some("3"), "x");
                a.expires_at = Some(2_000);
                a
            }, item("3", "y", Some(1_000))),
            ({
                let mut a = acct("d", Some("4"), "x");
                a.expires_at = Some(1_000);
                a
            }, item("4", "y", Some(1_000))),
        ];
        for (a, cloud) in &cases {
            assert!(
                !(cloud_is_newer(cloud, a) && local_is_newer(a, cloud)),
                "「{}」两侧同时认定对方该被覆盖，同步会永不收敛",
                a.name
            );
        }
    }

    // ── 来源标记与「云端已删」────────────────────────────────────────

    /// 云端删掉的那条 → 本机跟着删；本地来源 / 池里还在的都不许动。
    #[test]
    fn pruning_only_removes_cloud_accounts_missing_from_the_snapshot() {
        let local = acct("local", Some("111"), "t-local");
        let still = acct("still", Some("222"), "t-still");
        let gone = acct("gone", Some("333"), "t-gone");
        let mut accounts = vec![local, still, gone.clone()];
        let cloud: HashSet<String> = ["id-still".to_string(), "id-gone".to_string()]
            .into_iter()
            .collect();

        let removed = prune_cloud_gone(
            &mut accounts,
            &cloud,
            &[item("111", "t-local", None), item("222", "t-still", None)],
            &HashSet::new(),
        );

        assert_eq!(removed, vec!["gone"]);
        assert_eq!(
            accounts.iter().map(|a| a.id.as_str()).collect::<Vec<_>>(),
            vec!["id-local", "id-still"],
            "本地来源的一条都不许动"
        );
    }

    /// 本机手机号被打码、池里是完整号码（key 对不上）时，靠 JWT `sub` 仍要认出「池里还在」，
    /// 绝不能因为 key 不等就把一条活账号剪掉。
    #[test]
    fn pruning_matches_by_subject_when_the_phone_is_masked() {
        let tok = jwt_claims("bbbbbbbb-0000", 1_700);
        let masked = acct("demo", Some("138****0000"), &tok);
        let cloud: HashSet<String> = [masked.id.clone()].into_iter().collect();
        let mut accounts = vec![masked];
        let removed = prune_cloud_gone(
            &mut accounts,
            &cloud,
            &[item("13800000000", &tok, None)],
            &HashSet::new(),
        );
        assert!(removed.is_empty());
        assert_eq!(accounts.len(), 1);
    }

    /// 空快照不剪：服务端坏数据 / 坏 JSON 会被静默读成空池，不能据此删光本机账号。
    #[test]
    fn an_empty_snapshot_never_prunes() {
        let mut accounts = vec![acct("a", Some("111"), "t")];
        let cloud: HashSet<String> = ["id-a".to_string()].into_iter().collect();
        assert!(prune_cloud_gone(&mut accounts, &cloud, &[], &HashSet::new()).is_empty());
        assert_eq!(accounts.len(), 1);
    }

    /// 墓碑是**明确的删除证据**：整池 live 已经一条不剩时也要照剪
    /// （`prune_cloud_gone` 的空快照安全阀在这里不适用）。
    #[test]
    fn tombstones_prune_even_when_no_live_items_remain() {
        let gone = acct("gone", Some("333"), "t-gone");
        let local = acct("local", Some("111"), "t-local");
        let mut accounts = vec![gone, local];
        let cloud: HashSet<String> = ["id-gone".to_string()].into_iter().collect();
        let mut tomb = item("333", "t-gone", None);
        tomb.deleted_at = Some(1);

        let removed = prune_cloud_deleted(&mut accounts, &cloud, &[tomb], &[], &HashSet::new());

        assert_eq!(removed, vec!["gone"]);
        assert_eq!(
            accounts.iter().map(|a| a.id.as_str()).collect::<Vec<_>>(),
            vec!["id-local"],
            "本地来源的一条都不许动"
        );
    }

    /// 墓碑就算被错传进合并 / 并集，也不能变成账号、更不能被回传云端。
    #[test]
    fn tombstones_never_become_accounts_or_get_reuploaded() {
        let mut tomb = item("333", "t-gone", None);
        tomb.deleted_at = Some(66);
        let mut accounts = vec![];
        assert_eq!(
            merge_into(&mut accounts, &[tomb.clone()], 0),
            0
        );
        assert!(accounts.is_empty(), "墓碑不是账号");
        assert!(
            (union_pool(&[tomb], &[], 0)).0.is_empty(),
            "墓碑不能出现在提交正文里（整池替换等于复活它）"
        );
    }

    // ── 逻辑删除 / 恢复 ────────────────────────────────────────────────

    /// 手机号漂移后旧 key 也会留下墓碑，但它和活条目指向同一个账号 ——
    /// 列出来只会诱导用户再恢复出第二条；必须过滤掉。
    #[test]
    fn tombstones_of_renamed_keys_are_dropped_when_a_live_item_matches() {
        let tok = jwt_claims("cccccccc-0000", 1_700);
        let mut old = item("111", &tok, None);
        old.deleted_at = Some(100);
        let live = item("222", &tok, None);

        let kept = merge_tombstones(vec![old.clone()], &[live.clone()]);
        assert!(kept.is_empty(), "同一个账号还有活条目，不算删除");

        // 没有活条目的墓碑照留
        assert_eq!(merge_tombstones(vec![old], &[]).len(), 1);
        assert_eq!(merge_tombstones(vec![], &[live]).len(), 0);

        // 不透明的票读不出 sub：靠「同一张票」也要认出来
        let opaque_old = item("111", "opaque-token", None);
        let opaque_live = item("222", "opaque-token", None);
        assert!(
            merge_tombstones(vec![opaque_old], &[opaque_live]).is_empty(),
            "改 key 但票没换，仍是同一个账号"
        );
    }

    /// 恢复中的账号要同时躲过两种剪枝：服务端的墓碑（`prune_cloud_deleted`）
    /// 和「本轮 lease 里没有它」（`prune_cloud_gone`）。
    #[test]
    fn reviving_accounts_survive_both_prunes() {
        let tok = jwt_claims("dddddddd-0000", 1_700);
        let restored = acct("restored", Some("333"), &tok);
        let cloud: HashSet<String> = [restored.id.clone()].into_iter().collect();
        let protected: HashSet<String> = [restored.id.clone()].into_iter().collect();
        let mut tomb = item("333", &tok, None);
        tomb.deleted_at = Some(9);
        let mut accounts = vec![restored];

        assert!(prune_cloud_deleted(&mut accounts, &cloud, &[tomb], &[], &protected).is_empty());
        assert!(prune_cloud_gone(&mut accounts, &cloud, &[], &protected).is_empty());
        assert_eq!(accounts.len(), 1);

        // 去掉保护后，同一份数据确实会被剪掉 —— 证明上面不是「规则失效」
        // （快照不能是空的：空快照有防误删安全阀，见 `an_empty_snapshot_never_prunes`）
        let other = item("999", "t-other", None);
        let mut accounts = vec![acct("restored", Some("333"), &tok)];
        assert_eq!(
            prune_cloud_gone(&mut accounts, &cloud, &[other], &HashSet::new()),
            vec!["restored"]
        );
    }

    /// 墓碑快照要按删除时间倒序、按 key 去重、并截断上限。
    #[test]
    fn tombstone_snapshot_is_sorted_deduped_and_capped() {
        let mk = |key: &str, at: i64| {
            let mut t = item(key, "t", None);
            t.deleted_at = Some(at);
            t
        };
        let mut tombs = vec![mk("a", 1), mk("b", 3), mk("a", 2)];
        let over = MAX_TOMBSTONES + 5;
        for i in 0..over {
            tombs.push(mk(&format!("x{i}"), 10 + i as i64));
        }

        let kept = merge_tombstones(tombs, &[]);

        assert_eq!(kept.len(), MAX_TOMBSTONES);
        assert_eq!(kept[0].deleted_at, Some(10 + over as i64 - 1), "最新的排最前");
        let mut keys: Vec<&str> = kept.iter().map(|t| t.key.as_str()).collect();
        keys.sort();
        keys.dedup();
        assert_eq!(keys.len(), kept.len(), "同一个 key 只留一条");
        assert!(!kept.iter().any(|t| t.key == "b"), "最旧的被截掉");
    }

    /// 提交后的墓碑快照：服务端已有的留着；本轮消失的补进来；
    /// 和活条目指向同一账号的旧 key（手机号 / 昵称漂移）不算删除。
    #[test]
    fn commit_snapshot_keeps_server_tombstones_and_adds_disappeared_items() {
        let tok = jwt_claims("ffffffff-0000", 1_700);
        let mut srv = item("gone-old", "t-old", None);
        srv.deleted_at = Some(5);
        let gone = item("gone", "t-gone", None);
        let renamed = item("old-key", &tok, None);
        let live = item("new-key", &tok, None);

        let kept = tombstones_after_commit(
            &[srv.clone()],
            &[gone.clone(), renamed, live.clone()],
            &[live],
            99,
        );

        assert_eq!(kept.len(), 2, "只收服务端墓碑与本轮消失的那条");
        assert_eq!(kept[0].key, "gone-old");
        assert_eq!(kept[0].deleted_at, Some(5), "服务端的删除时间原样保留");
        assert_eq!(kept[1].key, "gone");
        assert_eq!(kept[1].deleted_at, Some(99), "新墓碑记本轮时间");
    }

    /// 迁移：第一次同步只把「池里确实有」的登记为云端来源（只加不减）。
    #[test]
    fn the_first_sync_registers_pool_members_without_pruning() {
        let in_pool = acct("in", Some("111"), "t-in");
        let local_only = acct("out", Some("222"), "t-out");
        let mut cloud = HashSet::new();
        note_cloud_members(
            &[in_pool, local_only],
            &[item("111", "t-in", None)],
            &mut cloud,
        );
        assert!(cloud.contains("id-in"));
        assert!(!cloud.contains("id-out"), "池里没有的账号不能登记成云端");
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
