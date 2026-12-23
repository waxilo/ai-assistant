//! 本地反代（默认 `127.0.0.1:8789`）：**Qoder 专用**的智能接管通道。
//!
//! 开关只有一个：开启 = 监听本机端口 + 把 Qoder 的端点指向这里；
//! 关闭 = 停止监听 + 摘掉端点。装卸与安全由 `stealth` 模块负责。
//!
//! 因为只服务本机的 Qoder（监听 `127.0.0.1`，来源只可能是本机进程），
//! **没有鉴权 Key**——被接管的 Qoder 也不会带任何额外请求头。
//!
//! 路由逻辑：
//!
//! 1. **选账号（会话级绑定）**：新会话第一次走代理时，在扣费备选里按**剩余积分从多到少**
//!    选一个账号，然后**整段会话都用它**——哪怕别的账号积分更多也不换。只有绑定账号
//!    **积分用完**（或它被删除 / 从扣费备选里取消勾选）时，才按当时的积分重新选一次。
//!    积分未知（还没读到过）的账号排在已知有余量的账号之后；积分为 0 的账号直接跳过
//!    （除非全员为 0）。
//!    会话标识优先取请求头 `X-Session-ID`（当前 Qoder 的模型请求必带），再退到
//!    `X-Qoder-Session-Id` / `X-Conversation-Id`，最后从请求体
//!    `metadata.context.session_id` 兜底。没有会话标识的请求（模型清单、遥测等）
//!    不属于任何对话，按单次请求的积分排序选号。
//! 2. **限流无感切换**：免费模型（清单与免费判定见 [`crate::models`] —— 三层来源：
//!    Qoder 官方目录 / 落盘快照 / 本机痕迹，**绝不退回写死的模型名**）触发限流时，把
//!    **「该账号 × 该模型」**冷却到上游给出的重置时刻，换下一个账号重发同一请求
//!    （上限 2 次切换）。付费模型原样透传。限流有两种到达方式：HTTP 429，以及 Qoder
//!    对话网关更常见的 **HTTP 200 + SSE 错误帧**（`{"statusCodeValue":…,"body":"{…code…}"}`，
//!    今日额度用完的内层码是 110）。两种都在写响应头之前识别，识别不到内层错误就会
//!    表现为「客户端弹限流、代理却当成功透传」——这正是 2026-10-20 的故障。冷却的粒度与
//!    时间节点见 `RateKey` / `limit_until_ms`；额度码没给时刻时冷却到次日零点。这种切换
//!    只是**同一请求内的临时绕行**：会话绑定仍是原账号，下一轮请求照旧先回到它——「一个
//!    会话只选一个」不因限流而改变。
//! 3. **续签兜底**：选中的账号若凭证临近过期（<48h）会先自动续签。
//! 4. **转发**：路径与查询串原样保留，替换 `Authorization` 为选中账号的 token，
//!    去掉逐跳头（Host / Content-Length 等）后透传其余请求头。
//!
//! **响应一律用 chunked 流式下发。** 对话是 SSE（`text/event-stream`），实测若缓冲成
//! 一次性 body，CLI 会报 `Empty stream` 并拿不到任何输出。
//!
//! **accept 出来的连接必须显式复位成阻塞模式**：监听 socket 为了轮询配置开关必须
//! 非阻塞，而 Windows 会把这个非阻塞状态**传染**给 accept 出来的连接（Linux 不会）。
//! 不复位时，只要请求字节还没到齐就被判成「请求非法」→ 400 bad request。详见 `configure_conn`。
//!
//! 实现：`std::net::TcpListener` 手写 HTTP/1.1 解析（本机自用足够），
//! 上游请求用现有 async reqwest + `block_on`。监督线程每 150ms 轮询一次设置，
//! 关闭开关或改端口即自动解绑/重绑，无需重启应用。

use crate::accounts;
use crate::certs;
use crate::checkin::fetch_resource_view;
use crate::commands;
use crate::cosy;
use crate::ledger;
use crate::stealth;
use chrono;
use regex::Regex;
use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

/// Qoder 模型请求带的会话标识头，按优先级探测。
///
/// 当前版本 agent SDK 的 HTTP 推理通道固定带 `X-Session-ID`（与正文
/// `metadata.context.session_id` 同源，见 `session_id_of` 的说明）；其余名字是
/// 不同版本/入口的兜底。实测旧版客户端（2026-09-21）一个都不带，所以正文兜底不能省。
const SESSION_HEADERS: [&str; 4] = [
    "X-Session-ID",
    "X-Qoder-Session-Id",
    "X-Conversation-Id",
    "x-internal-session-id",
];
/// 积分快照缓存时长：路由决策不必每次都打资源接口
const SNAPSHOT_TTL: Duration = Duration::from_secs(600);
/// 会话绑定多久没新请求就释放（只做内存清理）。
///
/// 给足一周：Qoder 的对话可以隔天接着聊，绑定不该因为「昨晚没说话」就悄悄换人。
/// 真正的新会话本来就不会命中旧 id，这个窗口只影响「同一会话停很久后恢复」。
const SESSION_TTL: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// accept 空轮询间隔（非阻塞监听）：它直接等于「请求到达 → 被 accept」的额外延迟
const ACCEPT_POLL: Duration = Duration::from_millis(20);
/// 配置（接管开关 / 端口）轮询间隔。比 accept 轮询慢得多：每轮 accept 都去读一次
/// settings.json 纯属磁盘浪费，而开关变更晚 0.5s 生效完全无感
const CONFIG_POLL: Duration = Duration::from_millis(500);
/// 客户端请求头读取时限（读空闲）：连上了却迟迟不发完整请求就放弃。
/// 注意它只在**阻塞** socket 上生效（`SO_RCVTIMEO` 对非阻塞 socket 无效）——见 `configure_conn`
const HEAD_READ_TIMEOUT: Duration = Duration::from_secs(15);
/// 下游写超时：SSE 长对话可能持续数分钟，写超时要给得足够宽
const CLIENT_WRITE_TIMEOUT: Duration = Duration::from_secs(600);
/// 上游连接超时（建连阶段）
const UPSTREAM_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// 上游单次读空闲超时：SSE 长对话会持续数分钟，**不能用总超时**——
/// reqwest 的 `timeout()` 覆盖整个响应体读取，会掐断活着的流；
/// `read_timeout()` 只管「多久没收到新数据」，才是流的正确保护方式
const UPSTREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(120);
/// 请求头 / 请求体上限
const MAX_HEAD: usize = 64 * 1024;
const MAX_BODY: usize = 16 * 1024 * 1024;

/// 端点**安装失败**后的重试间隔。
///
/// 失败几乎只有一种原因：还没拿到 macOS 的「App 管理」授权（见 [`crate::patch`]）。
/// 它在用户手动打开开关之前**不会自己好**，而每次失败的尝试都会让 sandboxd 往系统日志里
/// 丢一条 `System Policy: … deny file-write-create`，重试太快只会刷屏（实测 2s 一次能刷满一屏）
/// 且毫无收益。30s 足够让用户在系统设置里开完开关之后自愈，也不会把日志淹掉。
const INSTALL_RETRY_BACKOFF: Duration = Duration::from_secs(30);

static CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .connect_timeout(UPSTREAM_CONNECT_TIMEOUT)
        .read_timeout(UPSTREAM_IDLE_TIMEOUT)
        // 跟随重定向会把「路由拼错」的 302 变成一页 HTML（CLI 端只见空流，无从诊断）。
        // 不跟：错误的 302 原样回到 CLI 和路由日志，一眼可见。
        .redirect(reqwest::redirect::Policy::none())
        // 官方域直连可达；若继承 shell 的 HTTP_PROXY 会把上游请求发去无关代理
        .no_proxy()
        // 转发用的 UA 与账号接口一致：**不给上游注入额外身份头**（那些头由 CLI 自己带），
        // 只保证「同一个应用发出的请求，UA 不因路径不同而变」
        .user_agent(crate::http::UA)
        .build()
        .expect("构建 HTTP 客户端失败")
});

// 本模块**不持有**「主动查询」客户端：模型清单连同免费判定都归 [`crate::models`]
// （用 [`crate::http::api_client_direct`]），本模块只透传 —— 透传一律走 [`CLIENT`]，
// 它只统一 UA、**绝不向请求注入身份头**（CLI 自己带的头必须原样过去）。
// 原先这里那个 `API_CLIENT` 是给「自己拉模型清单」用的，随那段逻辑一起搬走后就没了使用者。

/// 会话绑定：会话 id → (最后活跃时刻, 账号 id)。
///
/// 这是**真正的路由状态**，不再是只服务日志的记录：同一会话的所有请求都从这张表
/// 拿绑定账号，只有积分用完 / 账号不可用时才改绑（见 [`pick_for_session`] 与
/// [`should_rebind`]）。键**不含模型**——用户要的是「一个会话只选一个账号」，
/// 辅助小模型与主模型也必须扣在同一个账号上。
///
/// 时刻用 `SystemTime` 而不是 `Instant`：Windows 的 `Instant` 以开机时长为基准，
/// 「now 减 7 天」在刚开机几小时的机器上会直接溢出（单测就踩过）。TTL 是 7 天量级，
/// 系统时钟被校准几分钟对结果没有影响。
fn session_bindings() -> &'static Mutex<HashMap<String, (SystemTime, String)>> {
    static BINDINGS: OnceLock<Mutex<HashMap<String, (SystemTime, String)>>> = OnceLock::new();
    BINDINGS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 取会话绑定的账号，并顺手刷新活跃时刻（滑动续期）。过期 / 没绑过返回 `None`。
fn session_bound_account(session: &str) -> Option<String> {
    let mut map = session_bindings().lock().ok()?;
    let expired = map.get(session).map_or(true, |(at, _)| {
        at.elapsed().map_or(false, |elapsed| elapsed >= SESSION_TTL)
    });
    if expired {
        map.remove(session);
        return None;
    }
    map.get_mut(session).map(|(at, id)| {
        *at = SystemTime::now();
        id.clone()
    })
}

/// 绑定会话，返回**旧绑定**（`None` = 新会话或旧绑定已过期）。
///
/// 写入时顺手清掉过期项 —— 这张表随会话数增长，但只有真实请求过的会话才会进来，
/// 一周窗口足够小。
fn bind_session(session: &str, account_id: &str) -> Option<String> {
    let Ok(mut map) = session_bindings().lock() else {
        return None;
    };
    map.retain(|_, (at, _)| at.elapsed().map_or(true, |elapsed| elapsed < SESSION_TTL));
    map.insert(
        session.to_string(),
        (SystemTime::now(), account_id.to_string()),
    )
    .map(|(_, id)| id)
}

/// 同一次客户端请求里，最多换几个账号重试（首次 + 2 次切换）
const FAILOVER_MAX_TRIES: usize = 3;

/// 上游 429 没给重置时刻时的兜底冷却时长。
/// 实测网关总会给（见 `limit_until_ms`），这条只防上游改文案格式。
const RATE_LIMIT_FALLBACK: Duration = Duration::from_secs(10 * 60);
/// 冷却时长下限：解析出的时刻若已过去（时钟偏差、文案写的是历史时间）也要真冷却一小会儿，
/// 否则下一个请求立刻撞回同一个 429
const RATE_LIMIT_MIN: Duration = Duration::from_secs(30);
/// 冷却时长上限：解析结果再离谱也不能把账号锁死超过一天
const RATE_LIMIT_MAX: Duration = Duration::from_secs(24 * 60 * 60);

/// SSE 错误帧预读：最多缓存这么多字节去找一个完整的错误帧。
/// 实测错误帧只有几百字节；正常首帧也不会到这个量级，超了就直接原样透传。
const SSE_PEEK_MAX: usize = 64 * 1024;
/// SSE 错误帧预读的等待上限。今日额度错误在响应头之后立刻到达；
/// 等不到就说明这是正常流，不能再扣着不转发。
const SSE_PEEK_TIMEOUT: Duration = Duration::from_secs(20);

/// 限流冷却的存储键：**账号 × 模型**。
///
/// 键必须带模型。实测（2026-09-14，**WorkBuddy 时代**的抓包，模型名是那套网关的）：
/// 同一账号 `hy3` 吃 429 的同一时刻，主模型
/// `deepseek-v4.1-flash` 依然 200，上游文案也明说「您也可以切换其他模型继续使用」——
/// 限流本来就是按「账号 × 模型」算的。按账号整体冷却会把它本来还能服务的模型一起赶走，
/// 白白浪费一个额度充足的账号。
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
struct RateKey {
    account_id: String,
    model: String,
}

/// 时间节点的来源：决定日志怎么写、要不要提示「上游没给」
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum LimitSource {
    /// 响应体文案里的「将在 … 重置」（实测网关走这条）
    Body,
    /// `Retry-After` 响应头
    RetryAfter,
    /// `X-RateLimit-Reset` 一类响应头
    ResetHeader,
    /// 额度类错误没给时刻 → 按「次日零点」推算（今日额度用完就等明天）
    DailyReset,
    /// 上游没给 → 兜底时长
    Fallback,
}

impl LimitSource {
    /// 这个时刻是不是上游真给的（否则是本地推算/兜底，日志要说明）
    fn from_upstream(self) -> bool {
        matches!(
            self,
            LimitSource::Body | LimitSource::RetryAfter | LimitSource::ResetHeader
        )
    }
}

/// 一条冷却记录
#[derive(Clone, Copy, Debug)]
struct CooldownEntry {
    /// 解禁时刻（unix 毫秒）
    until_ms: i64,
    /// 该时刻的来源
    source: LimitSource,
}

/// 限流冷却表：(账号 × 模型) → 解禁时刻
fn cooldown() -> &'static Mutex<HashMap<RateKey, CooldownEntry>> {
    static COOLDOWN: OnceLock<Mutex<HashMap<RateKey, CooldownEntry>>> = OnceLock::new();
    COOLDOWN.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 当前墙钟毫秒。冷却用**墙钟**而非 `Instant`：上游给的是绝对时刻，
/// 只有存绝对时刻才能把「几点解禁 / 还剩多久」原样展示出来。
fn now_ms() -> i64 {
    chrono::Local::now().timestamp_millis()
}

/// 「账号 × 模型」是否仍在限流窗口内。顺手清掉已过期的记录，免得长年常驻攒垃圾。
///
/// 模型未知（非对话请求）时无从匹配，一律按「未冷却」——限流本来就是按模型算的。
fn cooling(account_id: &str, model: Option<&str>) -> bool {
    let Some(model) = model else { return false };
    let Ok(mut m) = cooldown().lock() else {
        return false;
    };
    let now = now_ms();
    m.retain(|_, e| e.until_ms > now);
    m.contains_key(&RateKey {
        account_id: account_id.to_string(),
        model: model.to_string(),
    })
}

/// 记一条冷却。解禁时刻先夹到 `[now+MIN, now+MAX]`：时钟偏差与离谱文案既不会把
/// 账号锁死一天以上，也不会让冷却等于没锁。
fn set_cooldown(
    account_id: &str,
    model: &str,
    until_ms: i64,
    source: LimitSource,
) -> CooldownEntry {
    let now = now_ms();
    let entry = CooldownEntry {
        until_ms: until_ms.clamp(
            now + RATE_LIMIT_MIN.as_millis() as i64,
            now + RATE_LIMIT_MAX.as_millis() as i64,
        ),
        source,
    };
    if let Ok(mut m) = cooldown().lock() {
        m.insert(
            RateKey {
                account_id: account_id.to_string(),
                model: model.to_string(),
            },
            entry,
        );
    }
    entry
}

/// 日志里那半句「冷却 …」：带解禁时刻与来源的可读说明
fn cooldown_note(entry: CooldownEntry) -> String {
    let mins = ((entry.until_ms - now_ms()).max(0) as f64 / 60_000.0).ceil() as i64;
    match entry.source {
        LimitSource::DailyReset => {
            format!(
                "至 {}（今日额度已用尽，按次日重置）",
                until_text(entry.until_ms)
            )
        }
        s if s.from_upstream() => format!("至 {}（约 {mins} 分钟）", until_text(entry.until_ms)),
        _ => format!("（上游未给重置时刻，按兜底 {mins} 分钟）"),
    }
}

/// 解禁时刻的展示串：当天只给 `HH:MM`，跨天才补日期
fn until_text(until_ms: i64) -> String {
    let Some(t) = chrono::DateTime::from_timestamp_millis(until_ms) else {
        return "未知".into();
    };
    let local = t.with_timezone(&chrono::Local);
    if local.date_naive() == chrono::Local::now().date_naive() {
        local.format("%H:%M").to_string()
    } else {
        local.format("%m-%d %H:%M").to_string()
    }
}

/// 「今日额度已用尽」类错误（内层码 110 / 114…）没给重置时刻时的冷却终点：本机次日零点。
///
/// 这类额度按自然日恢复，用 10 分钟兜底只会让同一账号在当天被反复选中、反复撞墙。
fn next_local_midnight_ms(now: i64) -> Option<i64> {
    let today = chrono::DateTime::from_timestamp_millis(now)?
        .with_timezone(&chrono::Local)
        .date_naive();
    today
        .succ_opt()?
        .and_hms_opt(0, 0, 0)?
        .and_local_timezone(chrono::Local)
        .earliest()
        .map(|d| d.timestamp_millis())
}

/// 解析 429 里的「重置时刻」，返回 (unix 毫秒, 来源)。
///
/// # 上游实测长什么样（2026-09-14，`Server: APISIX/3.9.1`）
///
/// 429 **不带任何 `Retry-After` 头**，时间节点只写在响应体的中文文案里：
///
/// ```text
/// {"code":6004,"msg":"您的使用量已超出频率限制，将在 2026-09-14 19:35:25 UTC+8 重置，
///  您也可以切换其他模型继续使用。","requestId":"…"}
/// ```
///
/// 同一分钟内连发两次探测，返回的重置时刻**逐字相同**——是个绝对时刻，不是
/// 「now + N 秒」的滚动值，所以可以直接当封禁到期时间去比对。解析顺序：
///
/// 1. `Retry-After`（秒数或 HTTP-date）
/// 2. `X-RateLimit-Reset-After` / `X-RateLimit-Reset`（秒差 / unix 秒 / unix 毫秒）
/// 3. 响应体文案里的 `YYYY-MM-DD HH:MM:SS`（可带 `UTC+8` / `+08:00` 偏移，缺省按本机时区）
///
/// 都读不到返回 `None`，由调用方落到兜底时长（日志会写明「上游未给」）。
fn limit_until_ms(
    headers: &[(String, String)],
    body: &[u8],
    now: i64,
) -> Option<(i64, LimitSource)> {
    let header = |name: &str| {
        headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.trim())
    };
    if let Some(ms) = header("retry-after").and_then(|v| parse_retry_after(v, now)) {
        return Some((ms, LimitSource::RetryAfter));
    }
    for name in ["x-ratelimit-reset-after", "x-ratelimit-reset"] {
        if let Some(ms) = header(name).and_then(|v| parse_reset_header(v, now)) {
            return Some((ms, LimitSource::ResetHeader));
        }
    }
    parse_reset_text(&String::from_utf8_lossy(body)).map(|ms| (ms, LimitSource::Body))
}

/// `Retry-After`：RFC 允许「秒数」或「HTTP-date」两种写法
fn parse_retry_after(v: &str, now: i64) -> Option<i64> {
    if let Ok(secs) = v.parse::<i64>() {
        return (secs >= 0).then(|| now + secs * 1000);
    }
    chrono::DateTime::parse_from_rfc2822(v)
        .ok()
        .map(|d| d.timestamp_millis())
}

/// `X-RateLimit-Reset` 系：各网关语义不统一（秒差 / unix 秒 / unix 毫秒），
/// 按数量级判——> 1e12 当毫秒、> 1e9 当 unix 秒、否则当「还剩多少秒」。
fn parse_reset_header(v: &str, now: i64) -> Option<i64> {
    let n: f64 = v.trim().parse().ok()?;
    if !(n > 0.0) {
        return None;
    }
    Some(if n > 1e12 {
        n as i64
    } else if n > 1e9 {
        (n * 1000.0) as i64
    } else {
        now + (n * 1000.0) as i64
    })
}

/// 文案里的时间戳本体 `YYYY-MM-DD HH:MM:SS`
static RESET_AT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(\d{4})-(\d{2})-(\d{2})[ T](\d{2}):(\d{2}):(\d{2})").unwrap()
});
/// 紧跟在时间戳之后的时区偏移：`UTC+8` / `GMT-05:00` / `+08:00`。
/// 匹配不上就按本机时区解释（网关文案给的是 `UTC+8`，与国内机器一致）。
static RESET_TZ_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*(?:UTC|GMT)?\s*([+-])(\d{1,2})(?::?(\d{2}))?").unwrap());

/// 解析响应体文案里的重置时刻
fn parse_reset_text(text: &str) -> Option<i64> {
    let caps = RESET_AT_RE.captures(text)?;
    let num = |i: usize| caps.get(i).and_then(|m| m.as_str().parse::<u32>().ok());
    let naive = chrono::NaiveDate::from_ymd_opt(num(1)? as i32, num(2)?, num(3)?)?
        .and_hms_opt(num(4)?, num(5)?, num(6)?)?;
    // 时间戳后面紧跟的偏移量（`UTC+8`），没写就是本机时区
    let offset_secs = caps
        .get(0)
        .and_then(|m| RESET_TZ_RE.captures(&text[m.end()..]))
        .and_then(|tz| {
            let sign = if &tz[1] == "-" { -1 } else { 1 };
            let h: i64 = tz[2].parse().ok()?;
            let m: i64 = tz.get(3).map_or(Some(0), |x| x.as_str().parse().ok())?;
            Some(sign * (h * 3600 + m * 60))
        });
    match offset_secs {
        // 文案自带偏移：先按 UTC 解释，再减掉偏移得到绝对时刻
        Some(off) => Some(naive.and_utc().timestamp_millis() - off * 1000),
        None => naive
            .and_local_timezone(chrono::Local)
            .single()
            .map(|d| d.timestamp_millis()),
    }
}

/// 路由排序键：**剩余积分多者优先** —— 哪个账号积分多用哪个。
///
/// 未知积分（`None`）用 `-∞` 参与比较：不知道余量的账号不该抢在「确定更充足」的
/// 账号前面，但也不像 0 积分那样被跳过（它可能还有额度）。同一分数保持列表原顺序，
/// 结果稳定可复现。
///
/// 入参直接用台账的 [`ledger::CreditFact`]：路由的排序依据与账户展示的
/// 「剩余 / 过期时间」是**同一个类型、同一份来源**，不再各立一份画像结构。
fn score(info: &ledger::CreditFact) -> f64 {
    info.credits.unwrap_or(f64::NEG_INFINITY)
}

/// 积分是否确定已经用完。`None`（没读到过）不算用完了 —— 不能凭「不知道」换号。
fn is_exhausted(info: &ledger::CreditFact) -> bool {
    info.credits.is_some_and(|c| c <= 0.0)
}

/// 从候选里选出积分最多的账号下标。`infos` 与 `ids` 一一对应。
fn pick_index(ids: &[String], infos: &[ledger::CreditFact]) -> Option<usize> {
    let mut best: Option<usize> = None;
    let mut best_score = f64::NEG_INFINITY;
    for (i, info) in infos.iter().enumerate() {
        // 积分确定用完的账号直接跳过（除非全员为 0 / 全未知）
        if is_exhausted(info) {
            continue;
        }
        let s = score(info);
        // 并列时保持列表原顺序：先到先得，结果也稳定可复现
        if best.is_none() || s > best_score {
            best_score = s;
            best = Some(i);
        }
    }
    // 全员为 0 时退化为取第一个（让上游自己报错，比代理直接 503 更有信息量）
    best.or(if ids.is_empty() { None } else { Some(0) })
}

/// 从候选里决定本轮用哪个账号（纯函数，便于单测）：返回 `accounts` 里的下标。
///
/// - 会话已绑定、且绑定账号**仍在候选中、积分没确定用完** → 无条件用它，
///   不看别的账号积分多少，也不因它对本模型冷却而预先绕行（用户要的是
///   「一个会话只选一个」；真的 429 了，由该路径既有的重试逻辑处理，且不改变绑定）；
/// - 否则（新会话 / 绑定账号积分用完 / 绑定账号已被 ban / 删除 / 取消勾选）→
///   在**未冷却**的账号里按积分从多到少选；全员冷却则全员参与。
///
/// 是否要**改绑**由 [`should_rebind`] 单独判断 —— 被 ban 的临时绕行不改绑。
fn pick_for_session(
    ids: &[String],
    infos: &[ledger::CreditFact],
    cold: &[bool],
    bound: Option<&str>,
) -> Option<usize> {
    if let Some(b) = bound {
        if let Some(i) = ids.iter().position(|id| id == b) {
            if !is_exhausted(&infos[i]) {
                return Some(i);
            }
        }
    }
    let pool: Vec<usize> = (0..ids.len()).filter(|&i| !cold[i]).collect();
    let pool = if pool.is_empty() {
        (0..ids.len()).collect()
    } else {
        pool
    };
    let pool_ids: Vec<String> = pool.iter().map(|&i| ids[i].clone()).collect();
    let pool_infos: Vec<ledger::CreditFact> = pool.iter().map(|&i| infos[i].clone()).collect();
    let best = pick_index(&pool_ids, &pool_infos)?;
    Some(pool[best])
}

/// 本轮要不要把会话改绑到选中的账号（纯函数，便于单测）。
///
/// - 新会话 → 绑；
/// - 绑定账号因**本轮请求**的 ban 被排除（429 重试）→ **不绑**，本轮只是临时绕行；
/// - 绑定账号仍在候选里 → 积分确定用完才改绑；
/// - 绑定账号已不在候选里（删除 / 取消勾选）→ 改绑。
///
/// 「被 ban 且同时耗尽」这一种重叠不在这里区分：本轮先按绕行处理，下一轮请求
/// 的 `ban` 清空后会看到 0 积分并改绑。
fn should_rebind(
    bound: Option<&str>,
    ids: &[String],
    infos: &[ledger::CreditFact],
    bound_banned: bool,
) -> bool {
    let Some(b) = bound else {
        return true;
    };
    if bound_banned {
        return false;
    }
    match ids.iter().position(|id| id == b) {
        Some(i) => is_exhausted(&infos[i]),
        None => true,
    }
}

/// 监督线程：按设置启停 / 换端口重绑，并负责接管端点的装卸与心跳。
///
/// 必须先成功监听，再安装端点。否则端口被占时会把 Qoder 指向无人监听的地址。
pub fn spawn(app: tauri::AppHandle) {
    std::thread::spawn(move || {
        if let Ok(dir) = commands::try_data_dir(&app) {
            stealth::sweep(&dir);
        }

        // 当前装着端点的**端口**。开启态下端口变了就退出去重绑。
        let mut installed: Option<u16> = None;
        let mut disabled_cleaned = false;
        loop {
            let Ok(dir) = commands::try_data_dir(&app) else {
                std::thread::sleep(Duration::from_secs(2));
                continue;
            };
            let settings = accounts::load_settings(&dir);
            if !settings.proxy_enabled {
                crate::tray::set_takeover_active(&app, false, settings.proxy_port);
                if !disabled_cleaned || installed.take().is_some() {
                    if let Err(e) = stealth::uninstall(&dir) {
                        eprintln!("[proxy] 摘除接管端点失败：{e}");
                    }
                    disabled_cleaned = true;
                }
                std::thread::sleep(Duration::from_millis(500));
                continue;
            }

            disabled_cleaned = false;
            let port = settings.proxy_port;

            // TLS 材料必须在**监听之前**就绪：端点键只接受 https，客户端一连上来
            // 就是 TLS 握手。证书没准备好就把端点装上去，只会把对话打断 —— 比空转更糟。
            let (ca_pem, tls_cfg) = match certs::ensure(&dir).and_then(|c| {
                let ca = c.ca_pem()?;
                let cfg = certs::server_config(&c)?;
                Ok((ca, cfg))
            }) {
                Ok(v) => v,
                Err(e) => {
                    crate::tray::set_takeover_active(&app, false, port);
                    eprintln!("[proxy] 准备 TLS 材料失败，暂不接管：{e}");
                    std::thread::sleep(Duration::from_secs(2));
                    continue;
                }
            };

            match TcpListener::bind(("127.0.0.1", port)) {
                Ok(listener) => {
                    if let Err(e) = stealth::install(&dir, port, &ca_pem) {
                        crate::tray::set_takeover_active(&app, false, port);
                        eprintln!("[proxy] 安装接管端点失败：{e}");
                        std::thread::sleep(INSTALL_RETRY_BACKOFF);
                        continue;
                    }
                    installed = Some(port);
                    crate::tray::set_takeover_active(&app, true, port);
                    // 监听必须非阻塞，才能在 accept 之余顺带轮询配置；
                    // 但 accept 出来的连接会被 Windows 传染非阻塞，必须逐连接复位——见 configure_conn
                    let _ = listener.set_nonblocking(true);
                    let mut last_beat = Instant::now();
                    let mut last_cfg = Instant::now();
                    loop {
                        if last_cfg.elapsed() >= CONFIG_POLL {
                            let current = accounts::load_settings(&dir);
                            if !current.proxy_enabled || current.proxy_port != port {
                                break;
                            }
                            last_cfg = Instant::now();
                        }
                        if last_beat.elapsed() >= stealth::HEARTBEAT_INTERVAL {
                            stealth::heartbeat(&dir, port);
                            last_beat = Instant::now();
                        }
                        match listener.accept() {
                            Ok((stream, _)) => {
                                let app2 = app.clone();
                                let cfg = tls_cfg.clone();
                                std::thread::spawn(move || serve(stream, cfg, app2));
                            }
                            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                                std::thread::sleep(ACCEPT_POLL);
                            }
                            Err(_) => std::thread::sleep(ACCEPT_POLL),
                        }
                    }
                }
                Err(e) => {
                    crate::tray::set_takeover_active(&app, false, port);
                    if installed.take().is_some() {
                        let _ = stealth::uninstall(&dir);
                    }
                    eprintln!("[proxy] 无法监听 127.0.0.1:{port}：{e}");
                    std::thread::sleep(Duration::from_secs(2));
                }
            }
        }
    });
}

/// 一条连接的分流：TLS 还是明文。
///
/// 端点覆盖只把 `https://…` 交给客户端，所以正常流量一定以 TLS 握手开头
/// （首个记录字节 `0x16` = handshake）。保留明文分支是因为：本地 curl 调试、
/// 以及用户手里还没刷新的旧端点值仍然走 http。
///
/// `configure_conn` 必须在**包装成 TLS 之前**调用 —— `StreamOwned` 上没有
/// `set_read_timeout` / `set_nonblocking`（见其文档）。
fn serve(stream: TcpStream, tls: Arc<rustls::ServerConfig>, app: tauri::AppHandle) {
    if let Err(e) = configure_conn(&stream) {
        eprintln!("[proxy] 连接参数设置失败：{e}");
        return;
    }
    if !looks_like_tls(&stream) {
        handle_conn(stream, app);
        return;
    }
    match handshake(stream, tls) {
        Ok(stream) => handle_conn(stream, app),
        Err(e) => eprintln!("[proxy] {e}"),
    }
}

/// 完成 TLS 握手。抽成独立函数：`serve` 要一个 `AppHandle`，单测造不出来；
/// 且握手失败必须在这里就返回，不能带着一个「半开」的连接进 [`handle_conn`] 去读请求。
fn handshake(
    stream: TcpStream,
    tls: Arc<rustls::ServerConfig>,
) -> Result<rustls::StreamOwned<rustls::ServerConnection, TcpStream>, String> {
    let conn = rustls::ServerConnection::new(tls).map_err(|e| format!("TLS 会话建立失败：{e}"))?;
    let mut stream = rustls::StreamOwned::new(conn, stream);
    // 客户端连上就走、或中间有防火墙 —— 够不上「故障」，但得留个脚印
    stream
        .conn
        .complete_io(&mut stream.sock)
        .map_err(|e| format!("TLS 握手未完成：{e}"))?;
    Ok(stream)
}

/// 探测首字节是不是 TLS 握手（`0x16` = handshake record）。
///
/// 用 `peek` 而不是 `read`：探测不能吃掉字节 —— 一旦读走，rustls 拿到的
/// ClientHello 就残缺了，握手会以一个与「证书」毫不相干的错误失败。
fn looks_like_tls(stream: &TcpStream) -> bool {
    let mut b = [0u8; 1];
    matches!(stream.peek(&mut b), Ok(1) if b[0] == 0x16)
}

// ---------------------------------------------------------------------------
// HTTP 解析（纯函数，便于单测）
// ---------------------------------------------------------------------------

/// 解析出的请求头部分
#[derive(Debug, PartialEq)]
struct Request {
    method: String,
    /// 含查询串的路径，如 `/v2/xxx?a=1`
    target: String,
    /// 全部请求头（名字保留原样，值 trim 过）
    headers: Vec<(String, String)>,
    /// 正文字节数（按 `Content-Length`；分块传输时这里恒为 0，
    /// 真实长度要等 [`dechunk`] 把正文解出来才知道）
    body_len: usize,
    /// 正文是不是用 `Transfer-Encoding: chunked` 传的。
    ///
    /// ⚠️ 判据只此一处，且**绝不能**省略：没有 `Content-Length` 不等于「没有正文」。
    /// 忽略它就是把正文整段丢掉（见 [`dechunk`] 的事故说明）。
    chunked: bool,
    /// 请求头（含 `\r\n\r\n`）之后的起始偏移
    head_end: usize,
}

/// 从缓冲里解析请求行 + 请求头。返回 None 表示数据不完整或非法。
fn parse_request(buf: &[u8]) -> Option<Request> {
    let end = find_subslice(buf, b"\r\n\r\n")?;
    if end + 4 > MAX_HEAD + 4 {
        return None;
    }
    let head = std::str::from_utf8(&buf[..end]).ok()?;
    let mut lines = head.split("\r\n");
    let request_line = lines.next()?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_ascii_uppercase();
    let target = parts.next()?.to_string();
    if parts.next().is_none() {
        return None;
    }

    let mut headers = Vec::new();
    let mut body_len = 0usize;
    let mut chunked = false;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim().to_string();
        if name.eq_ignore_ascii_case("content-length") {
            body_len = value.parse().unwrap_or(0);
        }
        if name.eq_ignore_ascii_case("transfer-encoding") {
            // 这个头可以是列表（`gzip, chunked`），只关心「有没有 chunked」；
            // 其余编码原样透传，交给上游自己解。
            chunked = value
                .split(',')
                .any(|t| t.trim().eq_ignore_ascii_case("chunked"));
        }
        headers.push((name.trim().to_string(), value));
    }
    Some(Request {
        method,
        target,
        headers,
        body_len,
        chunked,
        head_end: end + 4,
    })
}

/// 把 HTTP/1.1 分块正文解开：返回 `(消耗字节数, 正文)`；还没收全返回 `None`。
///
/// # 为什么必须有这条（2026-09-19 实测事故）
///
/// 正文长度原来**只**从 `Content-Length` 读。分块传输没有这个头 ⇒ `body_len = 0`
/// ⇒ 反代把一个**空体**转发给上游。失败形态是最难查的那种「静默」：
/// 上游回 400，接管动态里只有一行「上游返回 400」—— 从任何角度看都像上游的毛病，
/// 看不出是本地把正文吃掉了。Qoder 的 OTLP 遥测（`/otel/v1/*`，80 KB 级）正是分块上传，
/// 于是每次心跳都在时间线上刷一行 400，用户因此以为「接管又失败了」。
///
/// 对照实测（同一份 89 KB 正文打到反代）：带 `Content-Length` → 上游 200；
/// 改成 `Transfer-Encoding: chunked` → 上游 400。判据就此锁定。
fn dechunk(buf: &[u8], start: usize) -> Option<(usize, Vec<u8>)> {
    let mut pos = start;
    let mut out = Vec::new();
    loop {
        let nl = pos + find_subslice(buf.get(pos..)?, b"\r\n")?;
        // 分块头允许带扩展（`1a;name=value`），取分号前那一段当长度。
        let size_text = std::str::from_utf8(&buf[pos..nl]).ok()?;
        let size = usize::from_str_radix(size_text.split(';').next()?.trim(), 16).ok()?;
        let data_start = nl + 2;
        if size == 0 {
            // 结束块。`0\r\n` 之后可能有 trailer，再接一个空行 —— 从**块尾那个 CRLF**
            // 起找 `\r\n\r\n`，一次覆盖两种情况：无 trailer 时它们紧挨着，
            // 有 trailer 时则是「最后一行 trailer 的 CRLF + 空行」。
            // （若从 `data_start` 起找，有 trailer 时就只会吃掉 trailer 自己那一行。）
            let end = find_subslice(buf.get(nl..)?, b"\r\n\r\n")?;
            return Some((nl + end + 4 - start, out));
        }
        let data_end = data_start + size;
        if buf.len() < data_end + 2 {
            return None; // 这一块还没收全，等着继续读
        }
        out.extend_from_slice(&buf[data_start..data_end]);
        pos = data_end + 2;
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|w| w == needle)
}

fn header_value<'a>(req: &'a Request, name: &str) -> Option<&'a str> {
    req.headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

/// 取这次请求的会话标识（头优先，正文兜底）。
///
/// 当前 Qoder 的 HTTP 推理请求由 agent SDK 构造，固定带 `X-Session-ID`，正文里也有
/// 同一份 `metadata.context.session_id`（见 `zxn()`）。两处都取是为了扛住版本差异：
/// 2026-09-21 抓到的旧版客户端一个会话头都没带，那时只能从正文认会话。
fn session_id_of(req: &Request, body: &[u8]) -> Option<String> {
    for name in SESSION_HEADERS {
        if let Some(v) = header_value(req, name)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(v.to_string());
        }
    }
    body_session(body)
}

/// 从请求体 `metadata.context.session_id` 取会话标识（纯函数，便于单测）。
fn body_session(body: &[u8]) -> Option<String> {
    serde_json::from_slice::<serde_json::Value>(body)
        .ok()?
        .get("metadata")?
        .get("context")?
        .get("session_id")?
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// 不该透传给上游的请求头
fn hop_by_hop(name: &str) -> bool {
    [
        "host",
        "authorization",
        "content-length",
        "transfer-encoding",
        "connection",
        "keep-alive",
        "accept-encoding",
    ]
    .iter()
    .any(|h| name.eq_ignore_ascii_case(h))
}

/// 转发循环的落点：请求头 `name` 该不该照抄给上游？
///
/// `credentials_replaced` = 本轮凭据**被我们换过**（重签 COSY / 换成裸 token）：
/// - **换过** ⇒ 客户端原来的 `Cosy-*` 必须挡掉。重签时新四件套已显式写过，不挡
///   就成了两个同名头（上游取先到的旧值 = 没换）；换成裸 token 时它们是孤儿头。
/// - **没换**（原样透传）⇒ 一个都不许挡。COSY 是「Authorization + Cosy-User /
///   Cosy-Key / Cosy-Date」**一套四件**，少任何一个上游都回
///   `{"code":"101","message":"Signature invalid"}`（客户端弹「请求验证失败」卡片）。
///   2026-09-29 实测事故：这里曾无条件挡掉 `Cosy-*`，而 Keep 路径只补回了
///   Authorization —— 一次本可安全原样透传的对话被打成 101。
fn forwarded_header(name: &str, credentials_replaced: bool) -> bool {
    !hop_by_hop(name) && !(credentials_replaced && cosy::is_cosy_header(name))
}

/// 客户端的 `Authorization` 是不是**账号凭证**（`Bearer <token>`）？
///
/// 不是 ⇒ 当作**不可改写的凭证**原样透传。判据写死在这里、只此一处：
///
/// | 形态 | 谁在用 | 反代该做什么 |
/// |---|---|---|
/// | `Bearer COSY.…` | **Qoder 客户端的全部业务接口**（对话、模型清单、data policy…） | 由 [`crate::cosy::rebuild`] **重签**；本判据管不到、也不该管 |
/// | `Bearer dt-…` | 推理 `/model/v1/chat/completions`（OpenAI 风格）、`/api/v1/userinfo` | **换成选中扣费账号的 token** —— 这就是接管 |
/// | `Signature <hmac>` | 客户端的上传 / feedback 模块（解出来密钥是 `cosy`） | **原样透传**，一个字都不能改 |
///
/// ## 这里走过的弯路（写下来免得再走）
///
/// 曾经判成「`/algo/*` 带的是 `Signature <hmac>` 请求签名」，于是定了「只要不是 Bearer
/// 就透传」—— 而它带的**恰好是 `Bearer COSY.…`**，判据整个落空。更早一版还无条件
/// `.bearer_auth()`，把 COSY 覆盖成账号 token，上游回
/// `{"code":"101","message":"Signature invalid"}` → 客户端 catalog 拉不到模型清单 →
/// `no_models_available` 起不来（2026-09-19 实测事故）。
///
/// 现在这个形态有了正规出口：[`crate::cosy`] 就是为「按同一算法重签 COSY」写的，
/// 换号在那里完成；本函数只负责它管得到的那一小撮。
///
/// （`/otel/v1/*` 在这条判据里**不作数**：实测带 Bearer / 不带 / 带假 Signature 它都回 200，
/// 压根不看身份。它那批 400 是另一条 bug —— 分块正文被吃掉，见 [`dechunk`]。）
///
/// 取不到前 7 个字节（太短 / 切在多字节中间）就当**不是**凭证：这种值不可能是合法 scheme，
/// 一律按不可改写处理。失败方向是刻意选的 ——
/// 覆盖错的表现是「客户端整个起不来」，透传错的表现只是「这个请求没换号」，后者轻得多。
fn is_bearer_credential(value: &str) -> bool {
    value
        .trim_start()
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("bearer "))
}

/// 接管对客户端 `Authorization` 的处置方式。
#[derive(Debug, PartialEq)]
enum AuthPlan {
    /// 换成选中扣费账号的凭证 —— 这就是「接管」本身
    Swap,
    /// 原样带走客户端的凭证（一个字都不能动）
    Keep,
}

/// 这条请求的 `Authorization` 该不该换成扣费账号的凭证？
///
/// # 规则（两类凭证、两种路径，别混）
///
/// ⚠️ **没签成的 COSY 也会走进来**：`Bearer COSY.…` 先由调用方用
/// [`crate::cosy::rebuild`] 重签，但重签会失败（取不到 uid、body 非 UTF-8…），
/// 那些请求就落到这里。它们的答案是 **`Keep`** —— 宁可原样透传，也不能发一个
/// 半改的请求出去。这条只能由本函数自己守住：`is_bearer_credential` 只看
/// `bearer ` 前缀，**认不出 COSY 与 `dt-` 的区别**，会把它当成可换的 Bearer
/// 走到 `Swap` —— 把客户端封好的凭据覆盖成裸 token，2026-09-19 实测的下场是
/// 上游回 101、客户端连模型清单都拉不到、整个起不来。
///
/// 剩下的两类：
/// - **推理路径**（`/model/v1/chat/completions`，OpenAI 风格）：客户端带该账号的
///   `Bearer dt-…` ⇒ 换号，扣费才落到选中的账号上。
/// - 任何路径上的 `Signature …` 等非 Bearer 凭证：一律原样透传（它们覆盖
///   method/path/body，我们只搬运不改写，所以照样成立）。
/// - 客户端没带凭证：补扣费账号的 —— 上游不认匿名请求（`/api/v1/userinfo` 这类也靠它）。
///
/// 判据是**两个条件的合取**：`is_inference` 与「是不是 Bearer」。
fn auth_plan(is_inference: bool, authorization: Option<&str>) -> AuthPlan {
    // COSY 形态永不换：重签失败时它只能原样透传（见上面那段）。判据本体在
    // [`crate::cosy::is_cosy_authorization`]，与重签路径同一个口径。
    if authorization.is_some_and(cosy::is_cosy_authorization) {
        return AuthPlan::Keep;
    }
    match authorization {
        // 非推理路径：无论 Bearer 还是 Signature，都不碰
        Some(_) if !is_inference => AuthPlan::Keep,
        // 推理路径但凭证不是 Bearer ⇒ 签名类，同样不碰
        Some(v) if !is_bearer_credential(v) => AuthPlan::Keep,
        // 推理路径 + Bearer（或没带）⇒ 换号
        _ => AuthPlan::Swap,
    }
}

// ---------------------------------------------------------------------------
// 连接处理
// ---------------------------------------------------------------------------

/// 把 accept 出来的连接复位成「阻塞 + 超时」模式。
///
/// # 为什么必须显式复位（不是洁癖，是线上事故）
///
/// 监听 socket 为了能在 accept 之余轮询配置开关，必须是**非阻塞**的；而
/// **Windows 上 `accept()` 返回的 socket 会继承监听 socket 的非阻塞状态**
/// （Linux 不继承，所以这个坑在 Linux 上永远测不出来）。于是每个连接天生非阻塞：
///
/// - 只要第一次 `read()` 时请求字节还没到齐，就立刻返回 `WouldBlock`（raw os error 10035），
///   被读循环当成「请求非法」→ 回 400 bad request。触发完全取决于客户端**先连后发**的时序：
///   连上就发 = 正常；隔 200ms 再发 = 稳定 400。Node/undici 把请求头与请求体分两次 write、
///   长 body 分多个 TCP 段到达，都正好落在这个窗口里。
/// - 顺带 `SO_RCVTIMEO` 对非阻塞 socket 无效，`set_read_timeout` 形同虚设 ——
///   slow-header 熔断实际并不存在。
///
/// 复位成阻塞后，`read()` 会老实等到数据到达或读超时，两个问题一起消失。
fn configure_conn(stream: &TcpStream) -> std::io::Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(HEAD_READ_TIMEOUT))?;
    stream.set_write_timeout(Some(CLIENT_WRITE_TIMEOUT))
}

/// 读请求的三种结局。
///
/// 必须分开：「收到 0 字节」「请求语法错」「连接一直没发数据」是完全不同的病，
/// 混成一个 `None` 正是这次 400 事故查不出原因的直接原因。
enum HeadRead {
    /// 完整拿到一个请求（连带原始缓冲，供后续切出 body）
    Ready(Request, Vec<u8>),
    /// 请求读完之前对端就断开 / 读失败
    Broken(Vec<u8>),
    /// 读空闲超时；或 socket 仍是非阻塞（一读就 `WouldBlock`）
    Stalled(Vec<u8>, std::io::ErrorKind),
}

/// 读请求头 + 正文，返回已收到的字节供调用方落盘诊断。
///
/// 只依赖 `Read`：调用方可能是明文 `TcpStream`，也可能是 rustls 包装后的流
/// （端点覆盖强制 https，见 [`crate::certs`]），两者对这个函数没有区别。
fn read_head(stream: &mut impl Read) -> HeadRead {
    let mut buf = Vec::with_capacity(8 * 1024);
    let mut tmp = [0u8; 8192];
    loop {
        match stream.read(&mut tmp) {
            Ok(0) => return HeadRead::Broken(buf), // 对端关闭
            Ok(n) => {
                buf.extend_from_slice(&tmp[..n]);
                if let Some(req) = parse_request(&buf) {
                    // 分块传输没有 Content-Length，只能等结束块到了才算读完（见 `dechunk`）。
                    let complete = if req.chunked {
                        dechunk(&buf, req.head_end()).is_some()
                    } else {
                        buf.len() >= req.head_end() + req.body_len
                    };
                    if complete {
                        return HeadRead::Ready(req, buf);
                    }
                }
                if buf.len() > MAX_HEAD + MAX_BODY {
                    return HeadRead::Broken(buf);
                }
            }
            // 阻塞模式下的读超时：Windows 报 `TimedOut`，Linux 报 `WouldBlock`（EAGAIN）。
            // 两者语义相同（这个读窗口内没有新数据），合并处理，免得平台差异再引出误判。
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                return HeadRead::Stalled(buf, e.kind())
            }
            Err(_) => return HeadRead::Broken(buf),
        }
    }
}

/// 诊断用：把已收到的字节截成可读前缀（最多 512 字节）
fn head_prefix(buf: &[u8]) -> String {
    String::from_utf8_lossy(&buf[..buf.len().min(512)]).to_string()
}

/// 鉴权头的**形态**（不记原文）：够分辨「客户端这次用的是 COSY 还是裸 token」，
/// 又不至于把凭据本身写进日志文件。
fn auth_shape(v: Option<&str>) -> String {
    let Some(v) = v else {
        return "无".to_string();
    };
    let (scheme, rest) = v.split_once(' ').unwrap_or((v, ""));
    if rest.is_empty() {
        return scheme.to_string();
    }
    let head: String = rest.chars().take(8).collect();
    format!("{scheme} {head}…（{}B）", rest.len())
}

/// 请求头的可读快照（写进调试日志）。
///
/// ⚠️ 它会**落盘成明文文件**，所以凭据类头只留字节数：`authorization` / `cookie` /
/// `cosy-*` 一律不写值。其余头原样记 —— 「客户端到底带了什么」是排查「某个字段为什么
/// 拿不到」时唯一不必再猜的东西（本轮就在它上面吃过亏：会话 id 头一条都没有）。
fn header_dump(req: &Request) -> String {
    const SENSITIVE: &[&str] = &[
        "authorization",
        "proxy-authorization",
        "cookie",
        "set-cookie",
        "cosy-key",
        "cosy-user",
        "cosy-date",
        "x-api-key",
    ];
    if req.headers.is_empty() {
        return "（无）".to_string();
    }
    req.headers
        .iter()
        .map(|(k, v)| {
            if SENSITIVE.contains(&k.to_ascii_lowercase().as_str()) {
                format!("{k}=<{}B>", v.len())
            } else {
                format!("{k}={}", clip(v, 120))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// 按**字符**截断（不是字节）—— 中文头值按字节切会切出乱码
fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let head: String = s.chars().take(max).collect();
    format!("{head}…")
}

// 转发目标恒为 [`crate::qoder_api::GATEWAY_BASE`]：接管注入把客户端的端点整个指向本机
// 反代（`QODERCN_SERVER_ENDPOINT`），反代收到什么路径就原样发到网关的同一条路径上。
// 国际版「按握手 SNI 在网关族里选举换域」的那套上游选择（`upstream_host` / 421 分支 /
// `note_upstream_once`）已随国际版一起移除 —— 现在上游只有一个，写死即可。

/// 处理一条已建立的连接。
///
/// 泛型化（而不是写死 `TcpStream`）是为了同时容纳两种承载：端点覆盖强制 https，
/// 客户端连过来的是 TLS 流；而明文分支要留着 —— 旧配置、本地 curl 调试、
/// 以及「TLS 材料还没准备好」时的降级都靠它。
///
/// 套接字层面的设置（阻塞模式 / 读写超时）必须在**包装成 TLS 之前**做完：
/// `StreamOwned` 上没有 `set_read_timeout`，见 `configure_conn` 的文档。
fn handle_conn(mut stream: impl Read + Write, app: tauri::AppHandle) {
    // 数据目录：选账号 / 写接管日志都要用；取不到直接 500，不再读请求
    let Ok(dir) = commands::try_data_dir(&app) else {
        respond(&mut stream, 500, "text/plain", b"internal error", &[]);
        return;
    };

    // 1. 读完请求头（+ body）
    let (req, buf) = match read_head(&mut stream) {
        HeadRead::Ready(req, buf) => (req, buf),
        HeadRead::Broken(buf) if buf.is_empty() => {
            // 连上后又一个字节都没发就断开 —— **这是常态，不是故障**：客户端连接池的
            // 预热/清理每次会话收尾都会来一条（2026-09-19 实测：每轮对话结束时都跟着一条）。
            // 所以这里**什么都不回**：对方已经关了，回 400 只会留下一条看着像故障的记录
            // （它曾经真的把界面刷成红字「代理错误」）。只在调试日志里留个脚印。
            stealth::debug_append(
                &dir,
                "proxy_conn_closed",
                "客户端连上后未发数据即断开（连接池预热/清理，正常现象）",
            );
            return;
        }
        HeadRead::Broken(buf) => {
            // 真读了半截才断：请求确实不完整，回 400 是对的。字节数与头部前缀是排查
            // 「客户端到底想发什么」的唯一线索，进调试日志。
            let _ = stealth::debug_append(
                &dir,
                "proxy_bad_request",
                &format!(
                    "请求读取中断，回 400（已收 {} 字节）：{}",
                    buf.len(),
                    head_prefix(&buf)
                ),
            );
            respond(&mut stream, 400, "text/plain", b"bad request", &[]);
            return;
        }
        HeadRead::Stalled(buf, kind) => {
            // 连上了但一直没把请求发完。与 400 严格分开：400 = 请求语法错，408 = 没等到请求。
            // 若这里出现 `WouldBlock` 而字节数为 0，说明连接没被复位成阻塞——就是本文件最上面那个坑。
            let _ = stealth::debug_append(
                &dir,
                "proxy_head_stalled",
                &format!(
                    "读请求卡住（{kind:?}），回 408（已收 {} 字节）：{}",
                    buf.len(),
                    head_prefix(&buf)
                ),
            );
            respond(&mut stream, 408, "text/plain", b"request timeout", &[]);
            return;
        }
    };

    // 2. 选账号：同一会话粘住同一个账号，新会话才按积分重新选
    //
    // 无鉴权：监听 127.0.0.1，来源只可能是本机进程（Qoder 或调试用的 curl）。
    let body_start = req.head_end;
    // ⚠️ 分块分支不能省 —— 省掉就是「长度取不到 ⇒ 当 0 字节 ⇒ 把正文丢掉」，
    // 而那正是 2026-09-19 那次「遥测一路 400」的真正原因（见 `dechunk` 的对照实测）。
    let dechunked = if req.chunked {
        dechunk(&buf, body_start).map(|(_, b)| b)
    } else {
        None
    };
    let body: &[u8] = match &dechunked {
        Some(b) => b.as_slice(),
        None => buf.get(body_start..body_start + req.body_len).unwrap_or(&[]),
    };
    let session = session_id_of(&req, body);
    let settings = accounts::load_settings(&dir);
    // 转发目标恒为国内版模型网关（见上面那段说明）。
    let host = crate::qoder_api::GATEWAY_BASE;
    let bare = normalize_target(&req.target);
    let path = bare;
    let is_chat = is_inference_path(bare);
    // Qoder 自家的对话入口同样是模型请求：限流换号、模型冷却、会话通知都必须覆盖它。
    // 之前只有 `is_chat`，于是 `agent_chat_generation` 的模型永远「未知」、限流切换整个失效。
    let is_model_req = is_chat || is_chat_generation(&bare);
    let model = if is_model_req {
        request_model(&req, body)
    } else {
        None
    };
    let url = upstream_url(&host, path);

    // 3. 选账号并透传；0 积分免费模型限流（429）发生在流式输出开始前，响应头还没写给
    //    下游，正好有重试窗口：把「该账号 × 该模型」冷却到上游给出的重置时刻，换下一个
    //    账号重发同一请求，对 CLI 完全无感。付费模型的 429 与积分余额相关，原样透传不重试。
    //    重试次数有上限，用尽后 429 原样透传。
    //    设置里关掉「限流时切换备用账号」后，这条路径整个不生效：429 直接透传，
    //    该会话自始至终只用一个账号（见下面的 rate_limited 分支）。
    let mut ban: Vec<String> = Vec::new();
    loop {
        let Some(account) = tauri::async_runtime::block_on(choose_account(
            &dir,
            session.as_deref(),
            &ban,
            model.as_deref(),
        )) else {
            respond(&mut stream, 503, "text/plain", b"no account available", &[]);
            return;
        };

        // 鉴权头形态要**先拿出来**：下面的「这个账号接不接得下这单」判据用它
        // （只有 `Bearer COSY.…` 才需要重签，而重签要签名身份）。
        let auth_in = header_value(&req, "authorization")
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string);

        // COSY 签名身份（uid + 名字 + 该账号的 dt- token）。**在闭包外先取一次**：
        // 下面两处都要用 —— 重签发往上的请求、以及拉「免费模型集」。
        // 它只在账号第一次被路由到时才联网（拿 uid 并落盘），平时是纯本地的一次字段读。
        // uid 查询与转发同域（国内版网关上两条路径都有，见 `cosy` 模块）。
        let cosy_id = tauri::async_runtime::block_on(accounts::cosy_identity(
            &dir,
            &account,
            &CLIENT,
            crate::qoder_api::GATEWAY_BASE,
        ));

        // 选中的账号**接不接得下这单**：聊天类 COSY 请求必须重签才谈得上换号，
        // 而重签要先拿到签名身份；拿不到（uid 没缓存、现问也问不到 = 登录态已死
        // 或网络不通）⇒ 这个账号签不出请求，本轮扣费落不到它头上。
        // 有备选就换人 —— 没有这一步，表现是「接管开着、扣费却静默没生效」。
        // 没有备选就**留在原位**原样透传（见下面 Keep 的注释）——绝不能把它 ban 掉：
        // 下一轮 `choose_account` 会因候选为空返回 `None`，反代只能给客户端回 503，
        // 对话直接起不来 —— 比「这次不换号」糟得多。
        let resign_needed = is_model_req
            && auth_in.as_deref().is_some_and(cosy::is_cosy_authorization);
        let can_resign = cosy_id.is_some();
        if resign_needed && !can_resign {
            let mut tried = ban.clone();
            tried.push(account.id.clone());
            let can_switch = ban.len() + 1 < FAILOVER_MAX_TRIES
                && has_spare_candidate(
                    &accounts::load_accounts(&dir),
                    &settings.billing_account_ids,
                    &tried,
                );
            if can_switch {
                ban = tried;
                stealth::debug_append(
                    &dir,
                    "proxy_skip",
                    &format!(
                        "账号「{}」签不出请求（取不到签名身份 uid），本轮换下一个候选",
                        account.name
                    ),
                );
                continue;
            }
            // 试尽：这轮只能原样透传（扣的是客户端自己登录的账号）。对客说一句实话，
            // 同时它也是界面上**没有**出现「本次对话由账号 X 提供」那一条的解释。
            stealth::journal_append(
                &dir,
                "failover",
                &format!(
                    "账号「{}」签不出请求（登录态已失效，或取身份时网络不通），已无更多候选：本轮未换号、原样透传",
                    account.name
                ),
            );
        }

        // 走到这里 = 这一轮**确定要发给上游**。对客通知「这轮对话扣的是哪个账号」
        // 必须是可当场核验的事实：签不出请求的那一轮上面已经换人或已如实说明，
        // 这里报出的名字才是真正服务这次请求的账号。
        if is_model_req {
            if !(resign_needed && !can_resign)
                && should_announce_session(&account, model.as_deref())
            {
                stealth::journal_append(
                    &dir,
                    "session_start",
                    &format!(
                        "本次对话由账号「{}」提供（模型：{}）",
                        account.name,
                        model.as_deref().unwrap_or("未知")
                    ),
                );
            }
            // 内部证据：证明「反代确实收到过模型请求」。界面不显示，但网络救急与排查
            // 都靠它 —— 它必须一条不漏地留在调试日志里。
            stealth::debug_append(
                &dir,
                "proxy_request",
                &format!(
                    "收到模型请求：账号「{}」 模型 {}",
                    account.name,
                    model.as_deref().unwrap_or("未知")
                ),
            );
        }

        // 透传
        // 本轮凭据是否被我们换过（重签 COSY / 换成裸 token）：async 块内赋值，
        // 返回后给「上游 401 = 扣费账号的票被判死」的判定用。
        let mut credentials_replaced = false;
        let upstream = tauri::async_runtime::block_on(async {
            let mut r = CLIENT.request(
                reqwest::Method::from_bytes(req.method.as_bytes())
                    .unwrap_or(reqwest::Method::GET),
                &url,
            );
            // ⚠️ 这段是接管的**全部落点**，判据一个字都不能含糊。
            //
            // 客户端在同一台机上并行用**两套凭证**，且它们分属不同路径：
            //
            // | 路径 | 客户端发什么 | 我们该做什么 |
            // |---|---|---|
            // | 推理 `/model/v1/chat/completions` | `Bearer COSY.…`（或旧的 `Bearer <access token>`） | **换成选中扣费账号的凭证**（这就是接管） |
            // | 目录/策略 `/algo/*`（模型清单、data policy…） | 实测同样是 `Bearer COSY.…`（与对话一套凭据） | **同样重签**（cosy.rs 就是为这类业务接口写的）；「一个字不能动」只对 `Signature …` 那类请求签名成立 |
            //
            // 曾经这里是「只要不是 Bearer 就透传」—— 于是 `/algo/*` 的 Bearer 也被换成
            // 扣费账号的 token。后果不是「换号没生效」，是客户端**整个起不来**：网关回
            // `{"code":"101","message":"Signature invalid"}` → 模型清单拉不到 →
            // `no_models_available` → 会话初始化失败、进程退出（2026-09-19 实测）。
            //
            // 所以判据必须**同时**看两件事：是不是 Bearer、是不是推理路径。
            // 规则本体在 [`auth_plan`]（纯函数，有回归测试）；下面只负责执行与留痕。
            // `auth_in` 在循环体开头已取出（「接不接得下这单」的判据也要用它）。

            // ⓪ Qoder 的**真实**认证形态：`Bearer COSY.…`。
            //
            // 它和「Bearer 账号 token」形似而神不同：凭据被加密封在 payload 里，
            // 由内嵌 RSA 公钥保护的对称密钥解开（见 [`crate::cosy`]）。**原样透传**
            // ⇒ 上游永远看到客户端登录的那个账号 —— 这正是「接管开着、额度却扣第一个
            // 账号」的成因（2026-09-19 定位）。想换号只能按同一算法**重签**。
            //
            // 重签失败（不是 COSY / 取不到 uid / body 非 UTF-8）一律回落到下面的
            // `auth_plan`：宁可原样透传，也绝不发一个半改的请求。
            //
            // ⚠️ **这里曾记着一条「待办」**：`/algo/*` 的 COSY 也会被重签，而当时实测
            // `modelCatalogFetch` 有 6×403，怀疑该按路径收敛（「给 filter 加 `is_chat &&`」）。
            // **那个方向是错的，别再走**：对话入口 `agent_chat_generation` 就在 `/algo` 下
            // 且 `is_chat == false`，加上它 = 对话永不换号、接管整个失效。重签不是 403 的
            // 成因 —— 同一形态的 403（`/business/finish`）在 2026-09-29 被证明是 Keep
            // 路径丢 `Cosy-*` 所致（见下面转发循环）。若再见到 `/algo` 403，先看
            // `proxy_auth` 那一行是不是「原样透传」。
            let cosy_rebuilt = match auth_in
                .as_deref()
                .filter(|v| cosy::is_cosy_authorization(v))
            {
                None => None,
                Some(v) => {
                    // 身份来自上面那一份（含「uid 缺就联网补一次并落盘」的惰性策略，
                    // 与拉模型目录共用 [`accounts::cosy_identity`]）。
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs() as i64)
                        .unwrap_or(0);
                    cosy_id
                        .as_ref()
                        .and_then(|id| cosy::rebuild(v, id, &bare, body, now))
                }
            };

            // 凭据是否**被我们换过**（重签 / 换成裸 token 都算）。决定下面拷贝循环里
            // `Cosy-*` 的处置 —— 换过要挡掉旧的那套，没换（原样透传）一个都不许挡。
            let (auth_action, replaced) = match cosy_rebuilt {
                Some(reb) => {
                    // 四个头必须**同时**替换：只换 Authorization，上游仍会拿旧的
                    // Cosy-Key/Cosy-Date 去校验，等于没换。
                    r = r
                        .header("authorization", reb.authorization.as_str())
                        .header("cosy-user", reb.user.as_str())
                        .header("cosy-key", reb.key.as_str())
                        .header("cosy-date", reb.date.as_str());
                    ("已重签 COSY（换成扣费账号）", true)
                }
                None => match auth_plan(is_chat, auth_in.as_deref()) {
                    AuthPlan::Swap => {
                        r = r.bearer_auth(&account.token);
                        ("已换成扣费账号", true)
                    }
                    AuthPlan::Keep => {
                        r = r.header("authorization", auth_in.as_deref().unwrap_or_default());
                        if is_chat {
                            ("原样透传（签名类凭证）", false)
                        } else {
                            ("原样透传（非推理路径）", false)
                        }
                    }
                },
            };
            credentials_replaced = replaced;
            // 诊断留痕：只在「目录/策略」与「推理」这两类**接管真正关心**的请求上写一行。
            // 它把「客户端发了什么」与「我们怎么处理」钉在同一个时间点上 —— 上一轮在
            // 「客户端到底带没带签名」上只能靠反推，代价是一整轮排障。
            //
            // ⚠️ 这是**调试**事件，不进界面：它曾经往「接管动态」里发，于是整屏都是
            // 「反代收到 POST /algo/…（鉴权：Bearer COSY.eyJ…）」，而用户要看的那条
            // 「这轮对话扣的是哪个账号」反倒被淹掉了。
            if is_chat || bare.starts_with("/algo/") {
                let ts = if header_value(&req, "x-client-timestamp").is_some() {
                    "有"
                } else {
                    "无"
                };
                // 请求头一并记下：客户端到底带了哪些头（有没有会话 id、有没有时间戳）
                // 一向只能靠反推，代价是一整轮排障。敏感头只记长度。
                stealth::debug_append(
                    &dir,
                    "proxy_auth",
                    &format!(
                        "收到 {} {} | 鉴权 {} | X-Client-Timestamp {ts} → {auth_action} | 头: {}",
                        req.method,
                        bare.split('?').next().unwrap_or(bare),
                        auth_shape(auth_in.as_deref()),
                        header_dump(&req),
                    ),
                );
            }
            for (k, v) in &req.headers {
                // 该不该照抄由 [`forwarded_header`] 说了算（纯函数，有回归测试）。
                // 要命的那个别名在它身上：**原样透传时 `Cosy-*` 一个都不能丢** ——
                // 2026-09-29 实测事故就是这里曾无条件滤掉它们、而 Keep 路径只补回了
                // Authorization，上游拿到「一半 COSY」直接回 101（客户端弹
                // 「请求验证失败」）。
                if forwarded_header(k, replaced) {
                    r = r.header(k.as_str(), v.as_str());
                }
            }
            if !body.is_empty() {
                r = r.body(body.to_vec());
            }
            r.send().await
        });

        // 免费模型集：与接管页同一份（[`crate::models`] 的三层来源 + 1h 内存缓存）。
        // 三层都拿不到就是**空集** ⇒ 只有流程里那些「上游 429 也原样透传」的模型不再自动换号；
        // 这里不会退回任何写死的模型名。
        // 拿不到签名身份（没有账号 / uid 取不到）时**只是不走网络那层**，
        // 缓存与本机痕迹照给 —— 热路径上不该因为一次网络失败就没有清单。
        let free_set = if is_model_req {
            ensure_free_models(&dir, cosy_id.as_ref())
        } else {
            HashSet::new()
        };

        match upstream {
            Ok(mut resp) => {
                // 是不是「该走限流无感切换」的响应：模型请求 + 命中启用切换的模型 + 上游 429。
                // 先算一次，下面两条路径共用——防御优先那条也得先认出这是限流。
                let rate_limited = is_model_req
                    && resp.status() == 429
                    && is_rate_limited_model(
                        model.as_deref(),
                        &free_set,
                        &settings.rate_limit_models,
                    );

                // 防御优先（`failover_on_rate_limit = false`）：429 原样透传，并且**连冷却都不记**。
                // 记了冷却就等于放行「本会话的下一个请求换到别的账号」——那正是要避免的
                // 「同一个会话出现两个凭证」。代价是这个会话要等上游自己解除限流。
                if rate_limited && !settings.failover_on_rate_limit {
                    let limited = tauri::async_runtime::block_on(read_rate_limited(resp));
                    stealth::journal_append(
                        &dir,
                        "failover",
                        &format!(
                            "账号「{}」的模型「{}」触发限流（429）：已按「会话内不换号」原样透传，该会话不会被切到其它账号",
                            account.name,
                            model.as_deref().unwrap_or("未知")
                        ),
                    );
                    forward_rate_limited(&mut stream, &limited, &account, &host);
                    return;
                }

                if rate_limited {
                    // 重置时刻只写在响应体的文案里（网关不给 Retry-After），所以必须把体整个
                    // 读下来。代价是这段响应没法再流式透传：没有备用账号那条路径要自己把字节写回下游。
                    let limited = tauri::async_runtime::block_on(read_rate_limited(resp));
                    let (until_ms, source) = limit_until_ms(&limited.headers, &limited.body, now_ms())
                        .unwrap_or((
                            now_ms() + RATE_LIMIT_FALLBACK.as_millis() as i64,
                            LimitSource::Fallback,
                        ));
                    let model_name = model.as_deref().unwrap_or("未知");
                    // 封禁粒度 = 账号 × 模型：上游就是这么算的，这个账号的**其它模型**照用
                    let note = cooldown_note(set_cooldown(&account.id, model_name, until_ms, source));
                    // 会话绑定不必解绑：本次换号只是同一请求内的临时绕行——
                    // `choose_account` 因 ban 暂时避开它，绑定仍是原账号，下一轮就回去。
                    // 「还有没有下一个」必须**先问清楚**：把候选 ban 空后，下一轮
                    // `choose_account` 只会返回 None，反代就得给客户端回 503 ——
                    // 宁可这轮把 429 原样透传（下面那条路），也不能让对话起不来。
                    let mut tried = ban.clone();
                    tried.push(account.id.clone());
                    if ban.len() + 1 < FAILOVER_MAX_TRIES
                        && has_spare_candidate(
                            &accounts::load_accounts(&dir),
                            &settings.billing_account_ids,
                            &tried,
                        )
                    {
                        ban = tried;
                        stealth::journal_append(
                            &dir,
                            "failover",
                            &format!(
                                "账号「{}」的模型「{model_name}」触发限流（429），该账号 × 该模型冷却{note}，已无感切换备用账号继续服务",
                                account.name
                            ),
                        );
                        continue;
                    }
                    stealth::journal_append(
                        &dir,
                        "failover",
                        &format!(
                            "账号「{}」的模型「{model_name}」触发限流（429），该账号 × 该模型冷却{note}，已无更多备用账号，限流响应原样透传",
                            account.name
                        ),
                    );
                    forward_rate_limited(&mut stream, &limited, &account, &host);
                    return;
                }

                // ── Qoder 对话网关的限流不在状态行上 ──
                //
                // `agent_chat_generation` 先回 200 + `text/event-stream`，再把错误封进一帧
                // `{"statusCodeValue":429,"body":"{\"code\":110,…}"}`（SDK 的 `V_` 就是在这里
                // 抛「Qoder API error」）。只看 `resp.status()` 会把它当成功流原样放过，
                // 客户端弹「今日对话次数已达上限」而代理毫不知情——2026-10-20 的故障。
                //
                // 预读只发生在**写响应头之前**：认出错误就复用上面的冷却/换号逻辑；
                // 认不出就把预读的字节原样接回流式转发，正常响应一个字都不改。
                let mut prefix: Vec<u8> = Vec::new();
                if is_model_req
                    && resp.status().as_u16() == 200
                    && is_event_stream(&resp)
                    && !is_content_encoded(&resp)
                    && is_rate_limited_model(
                        model.as_deref(),
                        &free_set,
                        &settings.rate_limit_models,
                    )
                {
                    let (peeked, limit) = tauri::async_runtime::block_on(peek_sse_limit(&mut resp));
                    prefix = peeked;
                    if let Some(limit) = limit {
                        let detail = sse_limit_detail(&limit);
                        let model_name = model.as_deref().unwrap_or("未知");
                        stealth::debug_append(
                            &dir,
                            "proxy_upstream_status",
                            &format!(
                                "上游用 SSE 错误帧返回{}（{detail}，模型 {model_name}）：{host}{path}",
                                limit.kind.label()
                            ),
                        );

                        if !settings.failover_on_rate_limit {
                            stealth::journal_append(
                                &dir,
                                "failover",
                                &format!(
                                    "账号「{}」的模型「{model_name}」触发{}（{detail}）：已按「会话内不换号」原样透传，该会话不会被切到其它账号",
                                    account.name,
                                    limit.kind.label()
                                ),
                            );
                            stream_response(
                                &mut stream,
                                &prefix,
                                resp,
                                &dir,
                                &account,
                                &host,
                                &path,
                            );
                            return;
                        }

                        // 重置时刻只可能写在错误帧的内层 body 文案里；额度类错误没写时刻时，
                        // 按自然日冷却到次日零点（用 10 分钟兜底只会当天反复撞墙）。
                        let (until_ms, source) = limit_until_ms(&[], &limit.body, now_ms())
                            .unwrap_or_else(|| {
                                let now = now_ms();
                                match limit.kind {
                                    LimitKind::Quota => (
                                        next_local_midnight_ms(now).unwrap_or(
                                            now + RATE_LIMIT_FALLBACK.as_millis() as i64,
                                        ),
                                        LimitSource::DailyReset,
                                    ),
                                    LimitKind::Rate => (
                                        now + RATE_LIMIT_FALLBACK.as_millis() as i64,
                                        LimitSource::Fallback,
                                    ),
                                }
                            });
                        let note =
                            cooldown_note(set_cooldown(&account.id, model_name, until_ms, source));
                        let mut tried = ban.clone();
                        tried.push(account.id.clone());
                        if ban.len() + 1 < FAILOVER_MAX_TRIES
                            && has_spare_candidate(
                                &accounts::load_accounts(&dir),
                                &settings.billing_account_ids,
                                &tried,
                            )
                        {
                            ban = tried;
                            stealth::journal_append(
                                &dir,
                                "failover",
                                &format!(
                                    "账号「{}」的模型「{model_name}」触发{}（{detail}），该账号 × 该模型冷却{note}，已无感切换备用账号继续服务",
                                    account.name,
                                    limit.kind.label()
                                ),
                            );
                            continue;
                        }
                        stealth::journal_append(
                            &dir,
                            "failover",
                            &format!(
                                "账号「{}」的模型「{model_name}」触发{}（{detail}），该账号 × 该模型冷却{note}，已无更多备用账号，限流响应原样透传",
                                account.name,
                                limit.kind.label()
                            ),
                        );
                        stream_response(&mut stream, &prefix, resp, &dir, &account, &host, &path);
                        return;
                    }
                }

                // 凭据被我们换成了扣费账号、上游仍回 401：这张票已被吊销 —— 本机标死并上报云端。
                // 原样透传（`credentials_replaced == false`）的 401 是客户端自己的凭据问题，不归账号池。
                if credentials_replaced && resp.status().as_u16() == 401 {
                    crate::broker::note_token_rejected(&dir, &account.token);
                    stealth::journal_append(
                        &dir,
                        "proxy_auth_rejected",
                        &format!(
                            "上游返回 401：账号「{}」的凭证已判死（后续不再选它）",
                            account.name
                        ),
                    );
                }
                stream_response(&mut stream, &prefix, resp, &dir, &account, &host, &path);
                return;
            }
            Err(e) => {
                let msg = format!("upstream error: {e}");
                // 这是**真故障**（压根没连上上游）→ 对客说一句人能懂的话，
                // 地址与错误原文留在调试日志里。
                stealth::journal_append(
                    &dir,
                    "proxy_upstream_error",
                    &format!(
                        "无法连接 Qoder 服务（账号「{}」）：请检查本机网络或代理设置",
                        account.name
                    ),
                );
                stealth::debug_append(
                    &dir,
                    "proxy_upstream_detail",
                    &format!("{host}{path} → {msg}"),
                );
                respond(&mut stream, 502, "text/plain", msg.as_bytes(), &[]);
                return;
            }
        }
    }
}

fn upstream_url(host: &str, path: &str) -> String {
    format!("{}{}", host.trim_end_matches('/'), path)
}

/// 请求目标可能是相对路径 `/chat/completions`，也可能是代理风格的绝对 URL。
/// 这个请求是不是**模型推理请求**？
///
/// 判据是**路径末段的动作**（`completions` / `messages`），而不是某一层前缀：
/// 客户端发的是 `/model/v1/chat/completions`（`QODER_MODEL_SERVER_HOST` 里把路径写死成
/// 这一条，端点覆盖模式下 baseUrl 被整个换掉、路径仍然留在 `/model/v1/` 下），
/// 而 CodeBuddy 时代是裸的 `/chat/completions`。两者末段都是 `completions`。
///
/// ⚠️ 不能用 `starts_with("/model/v1/")` 代替：同一前缀下还有 `/model/v1/models`
/// 这类**列举**接口，把它当成推理请求会去解析它的 body 取 `model`。
///
/// 认错的后果**不是路由错**（选号与转发对所有路径一视同仁），而是「反代收到模型请求」
/// 这条**时间线事件在真实路径上缺席** —— 那是用户唯一能当场核验「接管到底有没有生效」
/// 的证据，不能在 Qoder 的路径上偏偏没有。
fn is_inference_path(bare: &str) -> bool {
    let p = bare.split('?').next().unwrap_or(bare);
    matches!(p.rsplit('/').next().unwrap_or(""), "completions" | "messages")
}

/// 是不是「对话生成」端点 —— Qoder 自家的流式推理入口。
///
/// 与 [`is_inference_path`] **不是**一回事，别合并：
/// - `is_inference_path` 认的是 OpenAI 风格的 `/…/completions`。
/// - 对话生成走 `/algo/api/v2/service/pro/sse/agent_chat_generation`（**SSE 包裹**），
///   路径形态完全不同，2026-09-19 实测。
///
/// 两者都是模型请求（扣费账号、模型冷却、限流换号都要覆盖）。区别只在**限流的到达方式**：
/// OpenAI 路径通常是 HTTP 429，而对话生成把错误封在 HTTP 200 的 SSE 帧里
/// （`{"statusCodeValue":…,"body":"{…}"}`，见 [`peek_sse_limit`]）。
fn is_chat_generation(bare: &str) -> bool {
    let p = bare.split('?').next().unwrap_or(bare);
    p.ends_with("/agent_chat_generation")
}

/// 上游只认相对路径，这里统一剥掉协议与主机部分。
fn normalize_target(target: &str) -> &str {
    match target.find("://") {
        Some(i) => {
            let rest = &target[i + 3..];
            match rest.find('/') {
                Some(p) => &rest[p..],
                None => "/",
            }
        }
        None => target,
    }
}

// 这里曾有 `upstream_path()`，作用是给裸 `/chat/completions` 补上 `/v2` 前缀
// （CodeBuddy 时代的 APISIX 网关不吃裸路径，会 302 到官网、CLI 报 `Empty stream`）。
//
// 在 Qoder 上这条改写**已被证伪，必须去掉**（2026-09-19 未鉴权探测当时的国际版网关
// `api2-v2.qoder.sh`，401 = 路由存在、404 = 不存在。该域如今只剩旧的
// `/model/v1/chat/completions`，现役网关是 `api2/api3.qoder.sh` 那一族）：
//
//   POST /model/v1/chat/completions  → 401   ← 客户端真正在用的路径
//   POST /v2/chat/completions        → 404   ← 旧改写指向的地方，**根本不存在**
//   POST /chat/completions           → 404
//
// 所以「补 /v2」在 Qoder 上是把请求改到一个确实不存在的路由上。而且它本来也不会触发：
// 客户端发的是 `/model/v1/chat/completions`，前缀对不上。**透传代理不该替网关发明路径** ——
// 没有正面证据要求改写时，原样转发才是与「客户端自己直连」等价的那条路。

/// 从对话请求体里取 `model` 字段（解析失败返回 None，不阻断转发）。
fn body_model(body: &[u8]) -> Option<String> {
    serde_json::from_slice::<serde_json::Value>(body)
        .ok()
        .and_then(|v| v.get("model").and_then(|m| m.as_str().map(str::to_string)))
}

/// 本次请求用的模型：正文 `model` 优先，其次请求头 `X-Model-Key`。
///
/// Qoder 的对话入口 `agent_chat_generation` **正文里没有 model 字段**，模型只写在
/// `X-Model-Key` 头里（实测 `dfmodel`，正好是模型清单里的 id）。只读正文的后果是模型
/// 永远「未知」→ 限流冷却按模型匹配不上 → 限流切换整个不生效。
fn request_model(req: &Request, body: &[u8]) -> Option<String> {
    body_model(body)
        .or_else(|| header_value(req, "x-model-key").map(str::to_string))
        .map(|m| m.trim().to_string())
        .filter(|m| !m.is_empty())
}

/// 免费模型集，供路由判定限流切换。
///
/// 清单来自 [`crate::models`] —— **与接管页看到的是同一份**（三层来源：Qoder 官方目录 /
/// 落盘快照 / 本机痕迹）。这里只把「免费的那些 id」挑出来，**不再自己维护一份缓存**：
/// 两个消费方各存一份就一定会漂移，而「界面显示免费、路由却不切换」是最难查的那种错。
///
/// 这段原本打的是 CodeBuddy 的 `{base}/v2/enterprises/personal/models`，兜底写死腾讯的
/// `hy3` —— 在 Qoder 上那条路径恒 404，于是永远退回兜底，把一个 Qoder 根本不认识的
/// 模型名当成了免费模型。接口与兜底都已作废，理由见 [`crate::models`] 的模块说明。
fn ensure_free_models(
    dir: &Path,
    identity: Option<&crate::cosy::Identity>,
) -> HashSet<String> {
    let report = tauri::async_runtime::block_on(crate::models::load(dir, identity, false));
    crate::models::free_ids(&report.models)
}

/// 免费判定：精确匹配动态集合
fn is_free_model(model: Option<&str>, free: &HashSet<String>) -> bool {
    model.is_some_and(|m| free.contains(m))
}

/// 限流无感切换是否对该模型生效：免费模型（动态集合）恒生效，外加用户在设置里
/// 勾选的付费模型。`rate_limit_models` 来自 `Settings`，0 积分模型无需勾选即自动覆盖。
fn is_rate_limited_model(
    model: Option<&str>,
    free: &HashSet<String>,
    enabled: &[String],
) -> bool {
    is_free_model(model, free) || model.is_some_and(|m| enabled.iter().any(|e| e == m))
}

/// 限流 / 额度用完两类错误的区别，决定日志措辞与「没给重置时刻」时的冷却终点。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum LimitKind {
    /// 频率/用量限制，过一段时间自然恢复
    Rate,
    /// 额度（积分/每日次数）用完，通常按自然日恢复
    Quota,
}

impl LimitKind {
    fn label(self) -> &'static str {
        match self {
            LimitKind::Rate => "限流",
            LimitKind::Quota => "额度用完",
        }
    }
}

/// SSE 错误帧里识别出的限流。
struct SseLimit {
    kind: LimitKind,
    /// 内层业务码（110 / 113 / 114 …）；解析不到为 None
    code: Option<u32>,
    /// 外层 `statusCodeValue`
    status: u16,
    /// 内层 `body` 文本，用于解析重置时刻
    body: Vec<u8>,
}

fn sse_limit_detail(limit: &SseLimit) -> String {
    match limit.code {
        Some(code) => format!("SSE 错误帧 code={code}"),
        None => format!("SSE 错误帧 statusCodeValue={}", limit.status),
    }
}

/// 响应是不是 SSE 流（`text/event-stream`，可能带 charset）
fn is_event_stream(resp: &reqwest::Response) -> bool {
    resp.headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.trim_start()
                .to_ascii_lowercase()
                .starts_with("text/event-stream")
        })
}

/// 上游是否压缩了响应体。压缩后的字节没法按 SSE 解析，预读会白等到超时——
/// 这种情况直接跳过预读，按原样流转发（客户端自己带的 `Accept-Encoding` 我们需要原样透传）。
fn is_content_encoded(resp: &reqwest::Response) -> bool {
    resp.headers()
        .get("content-encoding")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            let v = v.trim();
            !v.is_empty() && !v.eq_ignore_ascii_case("identity")
        })
}

/// 预读 SSE 首部，找「HTTP 200 里夹带的错误帧」。
///
/// Qoder 对话网关的限流不是 429：先回 200 + `text/event-stream`，再把错误封成一帧
/// `{"statusCodeValue":<非200>,"statusCode":…,"body":"{\"code\":110,…}"}`。客户端 SDK
/// 的 `V_` 正是在这里抛「Qoder API error」，而只看状态行的代理会把它当成功流放过。
///
/// 返回 `(已读字节, 识别出的限流)`。**已读字节必须原样转发**——它们可能包含控制帧或
/// 错误帧本身；限流识别只做旁路判断，绝不改写正常流。SKIP 控制帧（`[DONE]`、
/// `[NOT_EXCEED_QUOTA]` 等）继续往后找；遇到第一个正常内容帧就停，避免扣住流。
async fn peek_sse_limit(resp: &mut reqwest::Response) -> (Vec<u8>, Option<SseLimit>) {
    let mut buf: Vec<u8> = Vec::new();
    let mut scanned = 0usize;
    let deadline = tokio::time::Instant::now() + SSE_PEEK_TIMEOUT;
    loop {
        while let Some((end, next)) = sse_event_end(buf.get(scanned..).unwrap_or_default()) {
            match classify_sse_event(&buf[scanned..scanned + end]) {
                SseEvent::Limit(limit) => return (buf, Some(limit)),
                SseEvent::Control => scanned += next,
                SseEvent::Content => return (buf, None),
            }
        }
        if buf.len() >= SSE_PEEK_MAX {
            return (buf, None);
        }
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        if left.is_zero() {
            return (buf, None);
        }
        match tokio::time::timeout(left, resp.chunk()).await {
            Ok(Ok(Some(chunk))) => buf.extend_from_slice(&chunk),
            // 流直接结束：末帧可能少一个空行，仍按一帧解析，别漏掉“说完就断”的错误。
            Ok(Ok(None)) => {
                if scanned < buf.len() {
                    if let SseEvent::Limit(limit) = classify_sse_event(&buf[scanned..]) {
                        return (buf, Some(limit));
                    }
                }
                return (buf, None);
            }
            _ => return (buf, None),
        }
    }
}

/// 下一个完整 SSE 事件块的 `(块长度, 下一块起点)`。支持 LF 与 CRLF 两种分隔。
fn sse_event_end(buf: &[u8]) -> Option<(usize, usize)> {
    let lf = find_subslice(buf, b"\n\n").map(|i| (i, i + 2));
    let crlf = find_subslice(buf, b"\r\n\r\n").map(|i| (i, i + 4));
    match (lf, crlf) {
        (Some(a), Some(b)) => Some(if a.0 <= b.0 { a } else { b }),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

enum SseEvent {
    Limit(SseLimit),
    /// 没有数据或 SDK 会忽略的控制帧，可继续往后看
    Control,
    /// 正常内容，停止预读
    Content,
}

fn classify_sse_event(block: &[u8]) -> SseEvent {
    let text = String::from_utf8_lossy(block)
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    let mut event = "message";
    let mut data: Vec<&str> = Vec::new();
    for line in text.split('\n') {
        if line.is_empty() || line.starts_with(':') {
            continue;
        }
        let Some((field, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.strip_prefix(' ').unwrap_or(value);
        match field {
            "event" => event = value,
            "data" => data.push(value),
            _ => {}
        }
    }
    let data = data.join("\n");
    if data.trim().is_empty() || is_sse_control(&data) {
        return SseEvent::Control;
    }
    // SDK 对 `finish` 事件不抛错，哪怕它的 statusCodeValue 不是 200。
    if event == "finish" {
        return SseEvent::Content;
    }
    match embedded_sse_limit(&data) {
        Some(limit) => SseEvent::Limit(limit),
        None => SseEvent::Content,
    }
}

/// 从一帧 SSE data 里认出 SDK 的错误通道。非限流类错误（500、鉴权…）返回 None：
/// 代理没有能力替它们换号，原样透传才是对的。
fn embedded_sse_limit(data: &str) -> Option<SseLimit> {
    let v: serde_json::Value = serde_json::from_str(data).ok()?;
    let obj = v.as_object()?;
    let status = obj.get("statusCodeValue").and_then(|v| match v {
        serde_json::Value::Number(n) => n.as_u64(),
        serde_json::Value::String(s) => s.trim().parse().ok(),
        _ => None,
    })?;
    if status == 200 || status > u16::MAX as u64 {
        return None;
    }
    let status = status as u16;
    let body = match obj.get("body")? {
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    let code = inner_error_code(&body);
    let kind = if code.is_some_and(is_quota_code) {
        LimitKind::Quota
    } else if status == 429 || matches!(code, Some(113 | 429)) {
        LimitKind::Rate
    } else {
        return None;
    };
    Some(SseLimit {
        kind,
        code,
        status,
        body: body.into_bytes(),
    })
}

/// 内层错误码。网关把码放在 `code`，偶尔多包一层 `error` / `data` / `body`。
fn inner_error_code(body: &str) -> Option<u32> {
    fn as_code(v: &serde_json::Value) -> Option<u32> {
        match v {
            serde_json::Value::Number(n) => n.as_u64().and_then(|n| u32::try_from(n).ok()),
            serde_json::Value::String(s) => s.trim().parse().ok(),
            _ => None,
        }
    }
    fn walk(v: &serde_json::Value) -> Option<u32> {
        let obj = v.as_object()?;
        if let Some(code) = obj.get("code").and_then(as_code) {
            return Some(code);
        }
        ["error", "data", "body"]
            .iter()
            .filter_map(|k| obj.get(*k))
            .find_map(walk)
    }
    serde_json::from_str::<serde_json::Value>(body.trim())
        .ok()
        .as_ref()
        .and_then(walk)
}

/// 额度用完类业务码（取自 Qoder SDK 的 quota 集合）：110 今日次数用完、114 免费试用、
/// 115 免费额度、116/117/118/122 各类积分、119 免费模型额度。112 是旧版「个人积分用完」。
fn is_quota_code(code: u32) -> bool {
    matches!(code, 110 | 112 | 114 | 115 | 116 | 117 | 118 | 119 | 122)
}

/// SDK 会忽略的控制帧（`V_` 里的 `grA`）
fn is_sse_control(data: &str) -> bool {
    let t = data.trim();
    t == "[DONE]"
        || t == "[NOT_EXCEED_QUOTA]"
        || t.starts_with("[EXCEED_QUOTA]")
        || t.starts_with("[NOTIFICATIONS]")
}

// 模型清单的类型、解析与三层来源都搬去了 [`crate::models`]（那边有完整说明）。
// 这里原先还留着 `ModelInfo` / `FreeModelsReport` / `fetch_models_value` /
// `fetch_free_models` / `model_info_from_value` 与两份进程内缓存 —— 它们打的是
// CodeBuddy 的 `{base}/v2/enterprises/personal/models`、兜底是腾讯的 `hy3`，
// 已随那条作废的接口一起删除。**不要再在这里重新长出第二份清单缓存**：
// 界面与路由各存一份就一定会漂移。

/// 「限流切换」模型清单：接管页展示 + 手动刷新。
///
/// 清单与免费判定都交给 [`crate::models`] —— 那边有内存缓存 / 落盘快照 / 本机痕迹三层，
/// 且**与路由侧同源**（见 `ensure_free_models`）。
///
/// # 这个命令**不要求有账号**
///
/// 三层来源里两层是纯本地的，「没账号」只该让第 1 层缺席，不该让整件事失败
/// （`note` 里会写明原因，界面照常显示清单）。详见 [`crate::models`]。
///
/// # 不做续签
///
/// 绑了池先整池同步一轮（本地那份 token 可能早被别的机器换掉了）—— 这条留着。
/// 但**不调 `ensure_fresh_token`**：`free_models` 不落盘，而续签会轮换 refresh token，
/// 「看一眼清单」可能把轮换出来的新凭证直接丢掉。真过期了会怎样？第 1 层拿不到身份，
/// 自动退到缓存与本机痕迹两层 —— 界面不空、也不赔上凭证。净亏，不做。
#[tauri::command]
pub async fn free_models(
    app: tauri::AppHandle,
    refresh: Option<bool>,
) -> Result<crate::models::ModelReport, String> {
    let dir = crate::commands::try_data_dir(&app)?;
    crate::commands::sync_pool_if_bound(&dir).await;
    // 找得到账号就组出签名身份，试一次第 1 层；找不到（或 uid 取不到）给 `None`，
    // 让 [`crate::models::load`] 直接走本地两层 —— 那不是错误。
    let account = accounts::load_accounts(&dir)
        .into_iter()
        .find(|a| !a.token.is_empty());
    let identity = match &account {
        Some(a) => {
            accounts::cosy_identity(
                &dir,
                a,
                &crate::http::api_client_direct(),
                crate::qoder_api::GATEWAY_BASE,
            )
            .await
        }
        None => None,
    };
    Ok(crate::models::load(&dir, identity.as_ref(), refresh.unwrap_or(false)).await)
}

/// 不该回给客户端的响应头：逐跳头、reqwest 已代劳解压后失效的，
/// 以及**由 `write_head` 用同一份值显式写出的** `content-type`——
/// 放行它只会在下游多出一个重复头。
fn response_hop_by_hop(name: &str) -> bool {
    [
        "connection",
        "content-length",
        "transfer-encoding",
        "content-encoding",
        "content-type",
    ]
    .iter()
    .any(|h| name.eq_ignore_ascii_case(h))
}

/// 状态行里的原因短语。只列本代理会发出的状态码，其余兜底 OK
/// （客户端的判断依据是数字，短语纯粹给人看的）。
fn reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        302 => "Found",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        408 => "Request Timeout",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "OK",
    }
}

/// 写响应头。**一律用 chunked** —— 下游（CLI / 桌面端）按 SSE 解析，
/// 缓冲成一次性 body 会让它报 `Empty stream` 并丢掉全部输出。
fn write_head(
    stream: &mut impl Write,
    status: u16,
    ctype: &str,
    headers: &[(String, String)],
) -> std::io::Result<()> {
    let reason = reason_phrase(status);
    let mut head = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Content-Type: {ctype}\r\n\
         Transfer-Encoding: chunked\r\n\
         Cache-Control: no-cache\r\n\
         Connection: close\r\n"
    );
    for (k, v) in headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    stream.flush()
}

/// 写一个 chunk 并**立刻 flush**：SSE 的实时性全靠这个
fn write_chunk(stream: &mut impl Write, data: &[u8]) -> std::io::Result<()> {
    if data.is_empty() {
        return Ok(());
    }
    stream.write_all(format!("{:X}\r\n", data.len()).as_bytes())?;
    stream.write_all(data)?;
    stream.write_all(b"\r\n")?;
    stream.flush()
}

/// 终止 chunked 流
fn write_chunk_end(stream: &mut impl Write) -> std::io::Result<()> {
    stream.write_all(b"0\r\n\r\n")?;
    stream.flush()
}

/// 边收边转：上游出一个 chunk 就往下游写一个。
///
/// `prefix` 是限流预读时已经从上游读走的字节（正常流通常为空）。必须先原样写出，
/// 否则会丢掉流首的控制帧/内容帧。
///
/// 中途出错只能断开 —— chunked 没有「出错补报」机制，但对端看到流被截断
/// 至少比拿到一个空响应要好。
fn stream_response(
    stream: &mut impl Write,
    prefix: &[u8],
    mut resp: reqwest::Response,
    dir: &std::path::Path,
    account: &accounts::Account,
    host: &str,
    path: &str,
) {
    let status = resp.status().as_u16();
    // 诊断用：上游返回 4xx/5xx 时落盘，便于区分「代理自己回的 400」与「上游 400 透传」。
    // **只进调试日志**：这类错误客户端自己会在对话界面里报出来，接管动态里再复述一遍
    // 就是纯噪音（而且失败请求一多就会把时间线冲掉）。
    if status >= 400 {
        let _ = stealth::debug_append(
            dir,
            "proxy_upstream_status",
            &format!("上游返回 {status}：{host}{path}"),
        );
    }
    let ctype = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/json")
        .to_string();

    let mut headers: Vec<(String, String)> = resp
        .headers()
        .iter()
        .filter(|(k, _)| !response_hop_by_hop(k.as_str()))
        .map(|(k, v)| (k.as_str().to_string(), v.to_str().unwrap_or_default().to_string()))
        .collect();
    // 只回 ASCII：账号名可能是中文，直接放进响应头会破坏报文
    headers.push(("X-Proxy-Account-Id".into(), account.id.clone()));
    headers.push(("X-Proxy-Host".into(), host.to_string()));

    if write_head(stream, status, &ctype, &headers).is_err() {
        return;
    }
    if !prefix.is_empty() && write_chunk(stream, prefix).is_err() {
        return;
    }

    let mut bytes = prefix.len();
    let mut read_error: Option<String> = None;
    tauri::async_runtime::block_on(async {
        loop {
            match resp.chunk().await {
                Ok(Some(chunk)) => {
                    if write_chunk(stream, &chunk).is_err() {
                        break; // 下游断了，不是上游的错
                    }
                    bytes += chunk.len();
                }
                Ok(None) => break,
                // 上游读失败绝不能静默：吞掉的话 CLI 只会看到一个「干净」的空流，
                // 报 Empty stream 却查不到原因。这里留痕到接管日志。
                Err(e) => {
                    read_error = Some(format!("上游读流失败（已转发 {bytes} 字节）：{e}"));
                    break;
                }
            }
        }
    });
    if let Some(msg) = read_error {
        // 流断了**用户能感知**（回答会中途停住）→ 说清是谁的问题、要不要管；
        // 路径与错误原文给调试日志。
        stealth::journal_append(
            dir,
            "proxy_stream_error",
            &format!(
                "对话响应中断（账号「{}」）：上游连接提前结束，重试即可；反复出现请看调试日志",
                account.name
            ),
        );
        stealth::debug_append(dir, "proxy_stream_detail", &format!("[{path}] {msg}"));
    }
    let _ = write_chunk_end(stream);
}

/// 读下来的上游 429：状态 / 内容类型 / 响应头 / 完整体。
///
/// 为什么非得整个读下来：重置时刻只写在 body 文案里（网关连 `Retry-After` 都不给）。
/// 而一旦读走，这段响应就无法再流式透传——转发路径要自己把字节写回下游，
/// 见 `forward_rate_limited`。
struct RateLimited {
    status: u16,
    ctype: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

/// 把上游 429 收全（体很小，网关只回一段错误 JSON）
async fn read_rate_limited(resp: reqwest::Response) -> RateLimited {
    let status = resp.status().as_u16();
    let ctype = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/json")
        .to_string();
    let headers: Vec<(String, String)> = resp
        .headers()
        .iter()
        .filter(|(k, _)| !response_hop_by_hop(k.as_str()))
        .map(|(k, v)| {
            (
                k.as_str().to_string(),
                v.to_str().unwrap_or_default().to_string(),
            )
        })
        .collect();
    let body = resp.bytes().await.map(|b| b.to_vec()).unwrap_or_default();
    RateLimited {
        status,
        ctype,
        headers,
        body,
    }
}

/// 把读下来的 429 原样写回下游（替代流式透传）。
///
/// 用 `Content-Length` 而不是 chunked，与网关自己发 429 的形态一致——
/// 一段错误 JSON 不必套成 SSE 帧，客户端也少一层解析。
fn forward_rate_limited(
    stream: &mut impl Write,
    rl: &RateLimited,
    account: &accounts::Account,
    host: &str,
) {
    let mut extra: Vec<(&str, &str)> = rl
        .headers
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    // 与 stream_response 保持一致：让客户端看得出这次是谁接的
    extra.push(("X-Proxy-Account-Id", &account.id));
    extra.push(("X-Proxy-Host", host));
    respond(stream, rl.status, &rl.ctype, &rl.body, &extra);
}

impl Request {
    /// 头结束（含 `\r\n\r\n`）之后的起始偏移
    fn head_end(&self) -> usize {
        self.head_end
    }
}

/// 「本次对话由账号 X 提供」这条**对客通知**的去重窗口。
///
/// 会话绑定已经保证「同一会话不会无故换号」，但一次对话里会有多个模型请求
/// （主模型 + 辅助小模型 + 重试），没有去重就会刷屏。这里用「同账号同模型
/// 5 分钟内只报一次」兜底；新会话绑到同一个账号时可能少报一条，但比每请求一条
/// 把时间线淹掉要好。
const SESSION_GAP: Duration = Duration::from_secs(5 * 60);

/// 上一次「本次对话由账号 X 提供」通知：(时刻, 账号 id, 模型)
static LAST_SESSION: LazyLock<Mutex<Option<(Instant, String, String)>>> =
    LazyLock::new(|| Mutex::new(None));

/// 这次模型请求要不要在界面上通知「本次对话由账号 X 提供」。
fn should_announce_session(account: &accounts::Account, model: Option<&str>) -> bool {
    let model = model.unwrap_or("").to_string();
    let Ok(mut slot) = LAST_SESSION.lock() else {
        // 锁被毒化时宁可漏报一条：多报会让用户以为账号在来回换，比少报更误导
        return false;
    };
    let repeated = slot
        .as_ref()
        .map(|(at, id, m)| id == &account.id && m == &model && at.elapsed() < SESSION_GAP)
        .unwrap_or(false);
    if repeated {
        return false;
    }
    *slot = Some((Instant::now(), account.id.clone(), model));
    true
}

/// 台账里的积分读数是否过期（决定新会话要不要重新打资源接口）。
///
/// 判据是读数时刻（`credits.at`）—— 读数本身存在积分台账里，与账户管理页显示的是同一个数。
fn snapshot_stale(at: Option<&str>) -> bool {
    let Some(at) = at else { return true };
    match chrono::NaiveDateTime::parse_from_str(at, "%Y-%m-%d %H:%M:%S")
        .ok()
        .and_then(|t| t.and_local_timezone(chrono::Local).single())
    {
        Some(t) => {
            chrono::Local::now().timestamp() - t.timestamp() >= SNAPSHOT_TTL.as_secs() as i64
        }
        None => true,
    }
}

/// 扣费候选集过滤（纯函数，便于单测）：设置里勾了谁，谁才有资格被扣费。
///
/// - 勾选列表为空 = 不限制，全部账号都可作为备选；
/// - 勾选的 id 在账号列表里一个都找不到（比如账号已删光）→ 退回全部，
///   宁可多扣也不能让接管直接瘫掉；用户在界面上能看到「备选为空」的提示。
fn billing_candidates(accounts: &[crate::accounts::Account], selected: &[String]) -> Vec<crate::accounts::Account> {
    if selected.is_empty() {
        return accounts.to_vec();
    }
    let picked: Vec<_> = accounts
        .iter()
        .filter(|a| selected.iter().any(|s| s == &a.id))
        .cloned()
        .collect();
    if picked.is_empty() {
        accounts.to_vec()
    } else {
        picked
    }
}

/// 除 `tried` 之外，还有没有可换的候选账号？（纯函数，便于单测）
///
/// 判据与 [`choose_account`] 的候选集**逐句对齐**：取勾选的扣费备选
/// （未勾选 = 全部）。入参是**已读好的**账号表 —— 它被调用在路由热路径上，
/// 不能顺手读盘，更不能有网络副作用（`choose_account` 会顺手补积分、续签、
/// 写会话绑定，绝不能拿它来「试算」）。
///
/// 为什么必须问这一句：把一个候选 ban 到空，下一轮 `choose_account` 会返回
/// `None`，反代只能给客户端回 503 —— 对话直接起不来；而**留在原位原样透传**，
/// 对话是通的。所以「换下一个」的前提永远是「真的有下一个」。
fn has_spare_candidate(
    all: &[crate::accounts::Account],
    selected: &[String],
    tried: &[String],
) -> bool {
    billing_candidates(all, selected)
        .iter()
        .any(|a| !tried.iter().any(|t| t == &a.id))
}

/// 选出一个该用的账号（会话级绑定）。
///
/// `model` 是本轮请求要用的模型：限流冷却按 **账号 × 模型** 记账，选号必须知道模型是谁。
///
/// 候选集 = 设置里勾选的扣费账号（未勾选的不允许扣费；全不勾 = 全部可用），
/// 再做两层过滤：
/// - **禁用（严格）**：`ban` 里的账号是本轮请求已试败的限流账号，直接剔除；剔完为空返回 None；
/// - **冷却（软）**：只影响新会话 / 改绑 / 临时绕行时的排序。已绑定的账号即使对本模型
///   正在冷却也照用——否则「一个会话只选一个」会被一次 429 打破；若该路径启用了
///   限流重试，换号也只是同一请求内的临时绕行，不改绑。
///
/// 新会话按积分从多到少选一次并绑定；同一会话后续请求都用绑定账号，只有积分确定
/// 用完、账号被删除 / 取消勾选时才改绑。选号规则见 [`pick_for_session`]，
/// 是否改绑见 [`should_rebind`]。
///
/// 单机模式下，选中的账号若触发了续签会就地保存账号列表；绑了池则不会 ——
/// 那一份凭证在上面的整池同步里已经落过盘了。
async fn choose_account(
    dir: &PathBuf,
    session: Option<&str>,
    ban: &[String],
    model: Option<&str>,
) -> Option<crate::accounts::Account> {
    let settings = accounts::load_settings(dir);
    // ⚠️ 整池同步必须在**读账号之前**：它会把云端那一份并进 accounts.json，
    // 而闸带回来的才是最新凭证。顺序颠倒 = 整轮请求都在用已作废的 token。
    // 它是热路径，但节流（`broker::SYNC_TTL_MS`）让绝大多数调用只是读一下内存。
    crate::commands::sync_pool_if_bound(dir).await;
    let all = accounts::load_accounts(dir);
    if all.is_empty() {
        return None;
    }
    // 这里**不给账号配积分读数**：路由排序直接用台账本身（见下方 `store.fact_of`），
    // 在这儿再配一份投影就是第二个会漂移的口径 —— 而漂移正是这次要消掉的东西。
    let candidates = billing_candidates(&all, &settings.billing_account_ids);
    // 限流重试时已试败的账号严格剔除：再试一次只会再吃一个 429；
    // 已被官方 401 判死的账号也不再参与选号（直到续签 / 同步换到新票把标记清掉）。
    let accounts: Vec<_> = candidates
        .into_iter()
        .filter(|a| a.invalidated_at.is_none() && !ban.iter().any(|b| b == &a.id))
        .collect();
    if accounts.is_empty() {
        return None;
    }

    // 1) 积分事实只看台账（账户管理页显示的就是它）。
    //    读数缺失/过期就用同一次拉取刷新 —— 拉回来的东西**写进台账**，
    //    不再往 accounts.json 里塞第二份会各自漂移的副本。
    //
    //    刷新范围是**全部未 ban 的候选**（含冷却中的账号）：绑定账号可能正在冷却，
    //    但本轮仍要用它，不能因为冷却就跳过它的读数、把「积分是否用完」判成未知。
    let ids: Vec<String> = accounts.iter().map(|a| a.id.clone()).collect();
    // 采集（打接口）在锁外，记账一次性完成 —— 理由见 `commands::fetch_samples`。
    // 这一步是「顺手补拉过期读数」：拉回来的东西写进唯一那本台账，
    // 不再往 accounts.json 里塞第二份会各自漂移的副本。
    let now = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
    // 快照（含资源包过期时间）**统一从全局台账读**：账户展示的「剩余 / 过期时间」、
    // 简报页的「当前剩余」、这里的路由排序，问的都是同一份。
    // 不再看 `Account` 上那份投影副本 —— 两份读数一旦各自演化，就会回到
    // 「按旧快照路由、界面显示新数」的老问题。
    let store = ledger::store(dir);
    let snaps: Vec<Option<ledger::CreditFact>> =
        accounts.iter().map(|a| store.fact_of(&a.id)).collect();
    let mut readings: Vec<ledger::Reading> = Vec::new();
    // 顺手拉积分时被官方 401 拒绝的 token：等账号落盘之后再标死/上报，
    // 避免与下面「选中账号续签成功 → 重新保存」互相覆盖。
    let mut rejected_tokens: Vec<String> = Vec::new();
    for (i, acct) in accounts.iter().enumerate() {
        // 快照还新鲜就不打这一趟接口（`None` = 从没读到过，同样要拉）
        if !snapshot_stale(snaps[i].as_ref().map(|f| f.at.as_str())) {
            continue;
        }
        let view = fetch_resource_view(&acct.token).await;
        if view.auth_rejected {
            rejected_tokens.push(acct.token.clone());
        }
        readings.push(ledger::Reading {
            id: acct.id.clone(),
            packages: view.packages,
            credits: view.credits,
            expiry_ms: view.earliest_expiry_ms,
        });
    }
    if !readings.is_empty() {
        // 落盘失败只意味着「下次新会话还得再拉一次」，不影响本次路由 ——
        // 内存里的值是对的，下一次任意写入都会再落一遍。
        if let Err(e) = store.apply(&readings, &now, ledger::Mode::Normal) {
            eprintln!("积分台账落盘失败：{e}");
        }
    }
    // 排序依据一律取自**唯一那本台账**（刚补拉过的账号已经是新值）；
    // 从没读到过的账号用 `CreditFact::default()`（两栏都是 `None`），排序时排在
    // 已知有余量的账号之后。顺序必须与 `ids` 严格一一对应，所以不能 `filter_map` 掉。
    let infos: Vec<ledger::CreditFact> = accounts
        .iter()
        .map(|a| store.fact_of(&a.id).unwrap_or_default())
        .collect();

    let bound = session.and_then(session_bound_account);
    let bound_name = bound
        .as_deref()
        .and_then(|b| all.iter().find(|a| a.id == b).map(|a| a.name.clone()));
    let bound_banned = bound.as_deref().is_some_and(|b| ban.iter().any(|x| x == b));
    let bound_exhausted = bound
        .as_deref()
        .and_then(|b| ids.iter().position(|id| id == b))
        .is_some_and(|i| is_exhausted(&infos[i]));
    let cold: Vec<bool> = accounts.iter().map(|a| cooling(&a.id, model)).collect();
    let idx = pick_for_session(&ids, &infos, &cold, bound.as_deref())?;
    let mut account = accounts[idx].clone();
    let rebind = should_rebind(bound.as_deref(), &ids, &infos, bound_banned);
    // 单机模式下选中的账号临期就先续签（绑了池的恒为「没动」：那一份在上面整池同步好了）。
    // 失败不阻断，仍用旧 token 试
    if commands::ensure_fresh_token(dir, &mut account).await.unwrap_or(false) {
        // 回填**全量**账号列表落盘：只存候选子集会把未勾选的账号从磁盘上删掉
        let mut merged = all;
        if let Some(a) = merged.iter_mut().find(|a| a.id == account.id) {
            *a = account.clone();
        }
        // ⚠️ **这里不许静默**（修 4）：refresh token 是**一次性**的，接口一返回新票，
        // 磁盘上那枚旧的就已经在服务端作废了。这次落盘失败不是「晚点再写」——
        // 应用一重启就会读回那枚死票，症状是过几天「这个账号要重新登录」，
        // 而原因藏在几周前的一次写盘失败里。走与调度日志同一个通道，便于对照时间线。
        if let Err(e) = accounts::save_accounts(dir, &merged) {
            crate::scheduler::log_event(
                dir.as_path(),
                &format!("反代续签结果落盘失败：{}（{e}）", account.name),
            );
            // 日志只有翻文件的人才看得见，而这里丢的是**一条不可逆的凭证轮换**：
            // 现在不吭声，过几天这个账号变成「需要重新登录」，没人会把它关联到这次写盘失败。
            crate::alerts::notify(
                dir.as_path(),
                &format!("renew-persist:{}", account.id),
                crate::alerts::CRITICAL_COOLDOWN_MS,
                &format!(
                    "账号 {}：反代上续签成功，但没能写进 accounts.json（{e}）。\n\
                     那枚旧 refresh token 已在服务端作废：本进程还在用新票，重启后读回来的是废票。\n\
                     现在能做的：确认磁盘没满、数据目录可写；绑了凭证池的话，下一轮整池同步会把新票传上去。",
                    account.name
                ),
            );
        }
    }
    if let Some(session) = session {
        let short = || session.chars().take(8).collect::<String>();
        if rebind {
            // 新会话 / 原绑定失效（积分用完、账号被删除或取消勾选）→ 绑定本次选中的账号。
            // `bind_session` 返回旧绑定：同一账号重复绑定不算变化，不刷屏。
            let prev = bind_session(session, &account.id);
            if prev.as_deref() != Some(account.id.as_str()) {
                let text = match (&bound, prev.as_deref()) {
                    (None, _) => format!(
                        "开始使用账号「{}」服务会话 {}（按剩余积分选出，当前扣费备选 {} 个）",
                        account.name,
                        short(),
                        accounts.len()
                    ),
                    (Some(_), _) => {
                        let reason = if bound_exhausted {
                            "积分已用完"
                        } else {
                            "已不在扣费备选（删除或取消勾选）"
                        };
                        format!(
                            "会话 {} 换用账号「{}」：原绑定账号「{}」{}",
                            short(),
                            account.name,
                            bound_name.as_deref().unwrap_or("未知"),
                            reason
                        )
                    }
                };
                stealth::journal_append(dir, "route_start", &text);
            }
        } else if bound_banned && bound.as_deref() != Some(account.id.as_str()) {
            // 绑定账号本轮 429 被 ban → 临时绕行。绑定保持不变，下一轮请求仍先回到它。
            stealth::debug_append(
                dir,
                "session_detour",
                &format!(
                    "会话 {} 的绑定账号「{}」本轮限流被排除，临时改用账号「{}」；会话绑定不变",
                    short(),
                    bound_name.as_deref().unwrap_or("未知"),
                    account.name
                ),
            );
        }
    }
    for token in &rejected_tokens {
        crate::broker::note_token_rejected(dir, token);
    }
    Some(account)
}

/// 写一个最简 HTTP 响应并关闭连接。
fn respond(
    stream: &mut impl Write,
    status: u16,
    ctype: &str,
    body: &[u8],
    extra: &[(&str, &str)],
) {
    let reason = reason_phrase(status);
    let mut head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (k, v) in extra {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_request_head_and_body_length() {
        let raw = b"POST /v2/billing/meter/daily-checkin?a=1 HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\nContent-Length: 2\r\nX-Request-Id: r1\r\n\r\n{}";
        let req = parse_request(raw).unwrap();
        assert_eq!(req.method, "POST");
        assert_eq!(req.target, "/v2/billing/meter/daily-checkin?a=1");
        assert_eq!(req.body_len, 2);
        assert_eq!(req.head_end, raw.len() - 2);
        assert_eq!(header_value(&req, "x-request-id"), Some("r1"));
        assert_eq!(header_value(&req, "X-REQUEST-ID"), Some("r1"));
    }

    #[test]
    fn detects_chunked_request_bodies() {
        let raw = b"POST /otel/v1/logs HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n";
        let req = parse_request(raw).unwrap();
        assert!(req.chunked);
        assert_eq!(req.body_len, 0, "分块传输本来就没有 Content-Length");
        // 取值的编码列表里含 chunked 也要认出来
        let raw = b"POST /x HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: gzip, chunked\r\n\r\n";
        assert!(parse_request(raw).unwrap().chunked);
        // 不带就是不带：Content-Length 那条路径不能被这条判据动摇
        assert!(!parse_request(b"GET /x HTTP/1.1\r\nHost: x\r\n\r\n")
            .unwrap()
            .chunked);
    }

    /// 分块正文必须**解出来**再转发。曾经的 bug：正文长度只认 `Content-Length`
    /// ⇒ 分块请求被当成「没有正文」转发空体 ⇒ 上游 400
    /// （2026-09-19 实测：Qoder 的 OTLP 遥测走分块上传，每次心跳在时间线上刷一行 400，
    /// 用户因此以为「接管又失败了」）。
    #[test]
    fn dechunks_a_request_body_instead_of_dropping_it() {
        // 两段正文 + 块扩展 + trailer：三样都要正确处理
        let body = b"4\r\nWiki\r\n5;n=v\r\npedia\r\n0\r\nX-Trailer: 1\r\n\r\n";
        let (consumed, out) = dechunk(body, 0).unwrap();
        assert_eq!(out, b"Wikipedia");
        assert_eq!(consumed, body.len(), "trailer 与最后那个空行都要吃掉");
        // 最简形态（无 trailer）
        let (consumed, out) = dechunk(b"2\r\nhi\r\n0\r\n\r\n", 0).unwrap();
        assert_eq!(out, b"hi");
        assert_eq!(consumed, 12);
        // 空正文
        let (_, out) = dechunk(b"0\r\n\r\n", 0).unwrap();
        assert!(out.is_empty());
        // start 之前的字节（真实 buf 里是请求头）不能算进正文
        let (_, out) = dechunk(b"HEAD\r\n3\r\nabc\r\n0\r\n\r\n", 6).unwrap();
        assert_eq!(out, b"abc");
        // 大写十六进制长度
        let (_, out) = dechunk(b"A\r\n0123456789\r\n0\r\n\r\n", 0).unwrap();
        assert_eq!(out, b"0123456789");
    }

    /// 没读完必须回 `None`（读循环要继续等），**不能**退化成「当空体转发」。
    #[test]
    fn dechunk_reports_incomplete_input_instead_of_guessing() {
        assert_eq!(dechunk(b"4\r\nWi", 0), None, "正文没到齐");
        assert_eq!(dechunk(b"4\r\nWiki", 0), None, "少了块尾 CRLF");
        assert_eq!(dechunk(b"4\r\nWiki\r\n", 0), None, "还没到结束块");
        assert_eq!(dechunk(b"zz\r\nabc\r\n", 0), None, "长度不是十六进制");
        assert_eq!(dechunk(b"", 0), None);
        assert_eq!(dechunk(b"4\r\nWiki\r\n0\r\n", 0), None, "结束块的空行没到");
    }

    #[test]
    fn rejects_incomplete_or_garbage_input() {
        assert_eq!(parse_request(b"GET /x HTTP/1.1\r\n"), None, "头未读完");
        assert_eq!(parse_request(b"garbage"), None);
        // 请求行必须有三段
        assert_eq!(parse_request(b"GET /x\r\n\r\n"), None);
    }

    #[test]
    fn hop_by_hop_filters_credentials_and_length() {
        assert!(hop_by_hop("Authorization"));
        assert!(hop_by_hop("content-length"));
        assert!(!hop_by_hop("Content-Type"));
        assert!(!hop_by_hop("Accept"));
    }

    /// 只有**账号凭证**才换号。`Signature …` 是请求签名（密钥绑机器），
    /// 覆盖掉 = 客户端 `no_models_available` 起不来 —— 2026-09-19 真实事故的回归测试。
    #[test]
    fn only_bearer_authorization_is_swapped_for_the_billing_account() {
        // 账号凭证：换号（接管的落点）
        assert!(is_bearer_credential("Bearer dt-abc"));
        assert!(is_bearer_credential("bearer dt-abc")); // scheme 大小写不敏感
        assert!(is_bearer_credential("  Bearer dt-abc")); // 容忍前导空白（比对前会 trim）
        // 请求签名：必须原样透传
        assert!(!is_bearer_credential("Signature 1a2b3c"));
        assert!(!is_bearer_credential("signature 1a2b3c"));
        // 空 / 短得不像 scheme：当「不是凭证」，宁可透传也不覆盖
        assert!(!is_bearer_credential(""));
        assert!(!is_bearer_credential("Basic"));
        // 多字节不能 panic：`.get(..7)` 切在字符中间 → None → false
        assert!(!is_bearer_credential("签名签名签名"));
    }

    /// 换号判据必须**同时**看「路径」与「凭证类型」。
    ///
    /// 最贵的两次跑偏都在这里：① 无条件换号 → `/algo/*` 的签名被覆盖；
    /// ② 只看「是不是 Bearer」→ `/algo/*` 的 Bearer 照样被换掉，上游回
    /// `403 Signature invalid`，客户端模型清单拿不到、会话起不来（2026-09-19 实测）。
    #[test]
    fn auth_plan_keeps_non_inference_credentials_untouched() {
        // 推理路径 + Bearer：换号（接管的落点）
        assert_eq!(auth_plan(true, Some("Bearer dt-abc")), AuthPlan::Swap);
        assert_eq!(auth_plan(true, Some("bearer dt-abc")), AuthPlan::Swap);
        // 推理路径 + 签名类凭证：原样透传
        assert_eq!(auth_plan(true, Some("Signature 1a2b3c")), AuthPlan::Keep);
        // 非推理路径：**无论什么凭证**都不碰 —— 这两条就是那次事故的回归测试
        assert_eq!(auth_plan(false, Some("Bearer dt-abc")), AuthPlan::Keep);
        assert_eq!(auth_plan(false, Some("Signature 1a2b3c")), AuthPlan::Keep);
        // 客户端没带凭证：补扣费账号的（上游不认匿名请求）
        assert_eq!(auth_plan(true, None), AuthPlan::Swap);
        assert_eq!(auth_plan(false, None), AuthPlan::Swap);
        // ⚠️ COSY 形态**任何路径**都不换：它是「重签没成」才进来的（能签成的在上面
        // 就被 cosy::rebuild 接走了），覆盖成裸 token 就是 2026-09-19 的 101 事故。
        // `is_bearer_credential` 认不出 COSY 与 dt-，所以这条必须在这里明写。
        assert_eq!(auth_plan(true, Some("Bearer COSY.eyJhIjoxfQ.deadbeef")), AuthPlan::Keep);
        assert_eq!(auth_plan(true, Some("bearer COSY.eyJhIjoxfQ.deadbeef")), AuthPlan::Keep);
        assert_eq!(auth_plan(false, Some("Bearer COSY.eyJhIjoxfQ.deadbeef")), AuthPlan::Keep);
    }

    /// 转发循环的头处置：**原样透传时 `Cosy-*` 一个都不能丢**。
    ///
    /// 2026-09-29 实测事故的回归测试：这里曾无条件滤掉 `Cosy-*`，而 Keep 路径
    /// 只补回了 Authorization —— 上游收到「一半 COSY」，SSE 首条事件就是
    /// `{"code":"101","message":"Signature invalid"}`，客户端弹「请求验证失败」。
    /// 反向也要守住：凭据被换过（重签/换裸 token）时旧的 `Cosy-*` 必须滤掉，
    /// 否则要么两个同名头、要么是配在别人凭据旁边的孤儿头。
    #[test]
    fn passthrough_keeps_cosy_headers_while_replaced_credentials_drop_them() {
        for h in ["Cosy-User", "cosy-key", "COSY-DATE"] {
            assert!(forwarded_header(h, false), "{h}：原样透传时必须照抄");
            assert!(!forwarded_header(h, true), "{h}：换过凭据时必须滤掉");
        }
        // 无关请求头两种情形都照抄；hop-by-hop 的（含 authorization）两种情形都不带
        assert!(forwarded_header("content-type", false));
        assert!(forwarded_header("content-type", true));
        assert!(forwarded_header("cosy-machineid", false), "机器标识不属于被换的凭据");
        assert!(!forwarded_header("authorization", false));
        assert!(!forwarded_header("authorization", true));
        assert!(!forwarded_header("host", true));
    }

    /// 「还有没有下一个」：判据必须与 `choose_account` 的候选集一致，
    /// 否则会出现「以为有备选 → ban 空 → choose_account 返回 None → 给客户端回 503」。
    #[test]
    fn spare_candidate_detection_mirrors_choose_account() {
        let mk = |id: &str| crate::accounts::Account {
            id: id.into(),
            name: id.into(),
            phone: None,
            email: None,
            token: "tok".into(),
            refresh_token: None,
            expires_at: None,
            rt_expires_at: None,
            created_at: String::new(),
            checked_today: None,
            cosy_uid: None,
            invalidated_at: None,
            renew_blocked_until: None,
            last: None,
        };
        let all = vec![mk("a"), mk("b"), mk("c")];
        let tried = |ids: &[&str]| -> Vec<String> { ids.iter().map(|s| s.to_string()).collect() };
        // 未勾选 = 全部可用：试过 a 还有 b、c
        assert!(has_spare_candidate(&all, &[], &tried(&["a"])));
        // 全都试过了 → 没有备选
        assert!(!has_spare_candidate(&all, &[], &tried(&["a", "b", "c"])));
        // 勾选只认勾了的那几个：勾了 a，试过 a = 没有备选（b、c 未勾选不参战）
        assert!(!has_spare_candidate(&all, &tried(&["a"]), &tried(&["a"])));
        // 勾选的 id 全不存在（账号删光）→ 与 choose_account 一样退回全部
        assert!(has_spare_candidate(&all, &tried(&["zzz"]), &tried(&["a"])));
    }

    #[test]
    fn model_requests_use_the_configured_gateway() {
        assert_eq!(
            upstream_url("https://copilot.tencent.com/", "/chat/completions"),
            "https://copilot.tencent.com/chat/completions"
        );
    }

    #[test]
    fn normalizes_absolute_and_relative_targets() {
        // Qoder 实测发的是相对路径
        assert_eq!(normalize_target("/chat/completions"), "/chat/completions");
        // 代理风格（绝对 URL）要把协议与主机剥掉，只留路径 + 查询串
        assert_eq!(
            normalize_target("http://copilot.tencent.com/v2/x?a=1"),
            "/v2/x?a=1"
        );
        assert_eq!(normalize_target("https://host"), "/");
    }

    /// 推理路径的判定必须同时认两种形状。
    ///
    /// 认错的后果不是路由错，而是**时间线里那条「反代收到模型请求」在真实路径上缺席** ——
    /// 参见 2026-09-19 的网关探测：客户端发的是 `/model/v1/chat/completions`（401 = 路由存在），
    /// 而 CodeBuddy 时代的裸 `/chat/completions` 与 `/v2/chat/completions` 在 Qoder 网关上
    /// 都是 404。
    #[test]
    fn inference_path_covers_both_the_old_bare_and_the_qoder_model_path() {
        assert!(is_inference_path("/model/v1/chat/completions"));
        assert!(is_inference_path("/model/v1/chat/completions?a=b"));
        assert!(is_inference_path("/chat/completions"));
        // 非推理路径不能误判成推理（否则会去解析它们的 body 取 model）
        assert!(!is_inference_path("/model/v1/models"));
        assert!(!is_inference_path("/sash/api/v1/me/campaigns"));
        assert!(!is_inference_path("/chat/completions-foo"));
    }

    #[test]
    fn billing_candidates_restricts_to_selected_accounts() {
        let mk = |id: &str| crate::accounts::Account {
            id: id.into(),
            name: id.into(),
            phone: None,
            email: None,
            token: "tok".into(),
            refresh_token: None,
            expires_at: None,
            rt_expires_at: None,
            created_at: String::new(),
            checked_today: None,
            cosy_uid: None,
            invalidated_at: None,
            renew_blocked_until: None,
            last: None,
        };
        let all = vec![mk("a"), mk("b"), mk("c")];
        // 未勾选 = 全部可用
        assert_eq!(billing_candidates(&all, &[]).len(), 3);
        // 勾了 b → 只有 b 有资格被扣费
        let picked = billing_candidates(&all, &["b".to_string()]);
        assert_eq!(picked.len(), 1);
        assert_eq!(picked[0].id, "b");
        // 勾选的账号全部不存在（如已被删除）→ 退回全部，接管不瘫
        assert_eq!(billing_candidates(&all, &["zzz".to_string()]).len(), 3);
    }

    #[test]
    fn failover_only_for_free_models() {
        // 请求体缺 model / 非法 JSON → 视为未知，不触发切换
        assert_eq!(body_model(b"{}"), None);
        assert_eq!(body_model(b"not json"), None);
        assert_eq!(
            body_model(br#"{"model":"qmodel_38max"}"#).as_deref(),
            Some("qmodel_38max")
        );

        // 免费集合怎么来的由 [`crate::models`] 负责（解析、倍率、三层来源都在那边测），
        // 这里只验**判定**：精确匹配，且模型未知一律不切换（限流冷却本就按模型算）。
        let set: HashSet<String> = ["qmodel_38max".to_string()].into_iter().collect();
        assert!(is_free_model(Some("qmodel_38max"), &set));
        assert!(!is_free_model(Some("qmodel_09pro"), &set));
        assert!(!is_free_model(None, &set));

        // 除免费模型外，用户在设置里勾选的付费模型同样生效
        let enabled = ["qmodel_09pro".to_string()];
        assert!(is_rate_limited_model(Some("qmodel_09pro"), &set, &enabled));
        assert!(is_rate_limited_model(Some("qmodel_38max"), &set, &enabled));
        assert!(!is_rate_limited_model(Some("qmodel_other"), &set, &enabled));
        assert!(!is_rate_limited_model(None, &set, &enabled));
    }

    /// 回归（2026-10-20）：Qoder 对话请求的模型只在 `X-Model-Key` 头里，正文没有。
    /// 只读正文 ⇒ 模型永远「未知」⇒ 限流冷却按模型匹配不上，切换整个失效。
    #[test]
    fn model_is_read_from_x_model_key_when_body_has_none() {
        let raw = b"POST /algo/api/v2/service/pro/sse/agent_chat_generation HTTP/1.1\r\n\
                    Host: x\r\nX-Model-Key: dfmodel\r\nContent-Type: application/json\r\n\
                    Content-Length: 2\r\n\r\n{}";
        let req = parse_request(raw).unwrap();
        assert_eq!(request_model(&req, b"{}").as_deref(), Some("dfmodel"));
        // 正文里有 model 时正文优先（OpenAI 风格路径）
        assert_eq!(
            request_model(&req, br#"{"model":"qmodel_38max"}"#).as_deref(),
            Some("qmodel_38max")
        );
        // 空头不算数
        let raw = b"POST /x HTTP/1.1\r\nHost: x\r\nX-Model-Key:   \r\n\r\n{}";
        assert_eq!(request_model(&parse_request(raw).unwrap(), b"{}"), None);

        // 对话路径本身必须被认成模型请求
        assert!(is_chat_generation(
            "/algo/api/v2/service/pro/sse/agent_chat_generation?requestId=1"
        ));
        assert!(!is_inference_path(
            "/algo/api/v2/service/pro/sse/agent_chat_generation"
        ));
    }

    /// SDK 的错误通道长这样：HTTP 200 的 SSE 里夹一帧
    /// `{"statusCodeValue":429,"body":"{\"code\":110,…}"}`。代理必须在写响应头前认出来。
    #[test]
    fn recognizes_rate_limiting_frames_tunneled_inside_sse() {
        let daily = r#"data: {"statusCodeValue":429,"statusCode":"TOO_MANY_REQUESTS","body":"{\"code\":110,\"msg\":\"Billing daily count exceeded\"}"}"#;
        match classify_sse_event(daily.as_bytes()) {
            SseEvent::Limit(limit) => {
                assert_eq!(limit.kind, LimitKind::Quota);
                assert_eq!(limit.code, Some(110));
                assert_eq!(limit.status, 429);
                assert!(
                    String::from_utf8_lossy(&limit.body).contains("code"),
                    "内层 body 要留给重置时刻解析"
                );
            }
            _ => panic!("今日额度错误帧没被识别"),
        }

        // CRLF + event 字段
        let crlf = format!("event: message\r\n{daily}");
        assert!(matches!(
            classify_sse_event(crlf.as_bytes()),
            SseEvent::Limit(SseLimit {
                kind: LimitKind::Quota,
                code: Some(110),
                ..
            })
        ));

        // 频率限制（113）与不带业务码的外层 429 都算限流
        let rate = r#"data: {"statusCodeValue":429,"body":"{\"code\":113,\"message\":\"rate limited\"}"}"#;
        assert!(matches!(
            classify_sse_event(rate.as_bytes()),
            SseEvent::Limit(SseLimit {
                kind: LimitKind::Rate,
                code: Some(113),
                ..
            })
        ));
        let bare429 = r#"data: {"statusCodeValue":429,"body":"busy"}"#;
        assert!(matches!(
            classify_sse_event(bare429.as_bytes()),
            SseEvent::Limit(SseLimit {
                kind: LimitKind::Rate,
                code: None,
                ..
            })
        ));

        // 非限流类错误不换号（代理没有能力替 500 / 鉴权错误换账号）
        let server_err = r#"data: {"statusCodeValue":500,"body":"{\"code\":10500}"}"#;
        assert!(matches!(classify_sse_event(server_err.as_bytes()), SseEvent::Content));

        // SDK 对 finish 事件不抛错；控制帧与正常内容也都不能被误判
        let finish = r#"event: finish
data: {"statusCodeValue":110,"body":"{\"code\":110}"}"#;
        assert!(matches!(classify_sse_event(finish.as_bytes()), SseEvent::Content));
        assert!(matches!(
            classify_sse_event(b"data: [NOT_EXCEED_QUOTA]"),
            SseEvent::Control
        ));
        assert!(matches!(classify_sse_event(b"data: [DONE]"), SseEvent::Control));
        assert!(matches!(
            classify_sse_event(br#"data: {"hello":1}"#),
            SseEvent::Content
        ));

        // 事件边界：LF / CRLF 都要认，半帧不能当成完整帧
        assert_eq!(sse_event_end(b"data: a\n\ndata: b\n\n"), Some((7, 9)));
        assert_eq!(sse_event_end(b"data: a\r\n\r\n"), Some((7, 11)));
        assert_eq!(sse_event_end(b"data: part"), None);
    }

    /// 额度错误没给重置时刻时，冷却到**次日零点**；给了时刻就按上游的来。
    #[test]
    fn quota_errors_cool_until_next_local_midnight() {
        use chrono::TimeZone;
        let now = chrono::Local
            .with_ymd_and_hms(2026, 10, 20, 23, 30, 0)
            .single()
            .unwrap()
            .timestamp_millis();
        let expected = chrono::Local
            .with_ymd_and_hms(2026, 10, 21, 0, 0, 0)
            .single()
            .unwrap()
            .timestamp_millis();
        assert_eq!(next_local_midnight_ms(now), Some(expected));

        let note = cooldown_note(CooldownEntry {
            until_ms: expected,
            source: LimitSource::DailyReset,
        });
        assert!(note.contains("次日重置"), "日志要说清是自然日恢复：{note}");

        // 内层 body 带文案时刻时优先于「次日零点」
        let body = r#"{"code":110,"msg":"今日额度已用尽，将在 2026-10-21 00:00:00 UTC+8 重置"}"#;
        let (ms, source) = limit_until_ms(&[], body.as_bytes(), now).unwrap();
        assert_eq!(source, LimitSource::Body);
        let east8 = chrono::FixedOffset::east_opt(8 * 3600).unwrap();
        assert_eq!(
            chrono::DateTime::from_timestamp_millis(ms)
                .unwrap()
                .with_timezone(&east8)
                .format("%Y-%m-%d %H:%M:%S")
                .to_string(),
            "2026-10-21 00:00:00"
        );
    }

    /// 端到端：mock 上游在 200 SSE 里先给控制帧、再给额度错误帧。
    /// `peek_sse_limit` 要跨过控制帧找到错误帧，且把读走的前缀一字不差转给下游。
    #[test]
    fn detects_and_forwards_a_tunneled_sse_limit_end_to_end() {
        let up = TcpListener::bind("127.0.0.1:0").unwrap();
        let up_port = up.local_addr().unwrap().port();
        std::thread::spawn(move || {
            if let Ok((mut s, _)) = up.accept() {
                let mut buf = [0u8; 4096];
                let _ = s.read(&mut buf); // 读掉请求头，读多少算多少
                let head = "HTTP/1.1 200 OK\r\n\
                            Content-Type: text/event-stream\r\n\
                            Transfer-Encoding: chunked\r\n\r\n";
                let _ = s.write_all(head.as_bytes());
                let frames = [
                    "data: [NOT_EXCEED_QUOTA]\n\n",
                    "data: {\"statusCodeValue\":429,\"statusCode\":\"TOO_MANY_REQUESTS\",\"body\":\"{\\\"code\\\":110,\\\"msg\\\":\\\"Billing daily count exceeded\\\"}\"}\n\n",
                ];
                for frame in frames {
                    let _ = s.write_all(format!("{:X}\r\n{frame}\r\n", frame.len()).as_bytes());
                }
                let _ = s.write_all(b"0\r\n\r\n");
                let _ = s.flush();
            }
        });

        let mut resp = tauri::async_runtime::block_on(async {
            CLIENT
                .post(format!("http://127.0.0.1:{up_port}/agent_chat_generation"))
                .send()
                .await
        })
        .expect("请求 mock 上游失败");
        assert_eq!(resp.status().as_u16(), 200);
        assert!(is_event_stream(&resp), "内容类型要认成 SSE");

        let (prefix, limit) = tauri::async_runtime::block_on(peek_sse_limit(&mut resp));
        let limit = limit.expect("HTTP 200 里的额度错误没被识别");
        assert_eq!(limit.kind, LimitKind::Quota);
        assert_eq!(limit.code, Some(110));
        let prefix_text = String::from_utf8_lossy(&prefix);
        assert!(prefix_text.contains("[NOT_EXCEED_QUOTA]"), "控制帧也要留在前缀里");
        assert!(
            prefix_text.contains(r#"\"code\":110"#),
            "错误帧要留在前缀里：{prefix_text}"
        );

        // 前缀必须原样转发：下游看到的 SSE 与上游一致，仍以终止帧收尾
        let down = TcpListener::bind("127.0.0.1:0").unwrap();
        let down_port = down.local_addr().unwrap().port();
        let mut client = TcpStream::connect(("127.0.0.1", down_port)).unwrap();
        let mut server = down.accept().unwrap().0;
        let acct = accounts::Account {
            id: "acct-sse".into(),
            name: "SSE".into(),
            phone: None,
            email: None,
            token: "t".into(),
            refresh_token: None,
            expires_at: None,
            rt_expires_at: None,
            created_at: String::new(),
            checked_today: None,
            cosy_uid: None,
            invalidated_at: None,
            renew_blocked_until: None,
            last: None,
        };
        stream_response(
            &mut server,
            &prefix,
            resp,
            std::path::Path::new("/tmp"),
            &acct,
            "mock.host",
            "/agent_chat_generation",
        );
        drop(server);

        let mut out = String::new();
        let _ = client.set_read_timeout(Some(Duration::from_secs(3)));
        let _ = client.read_to_string(&mut out);
        assert!(out.starts_with("HTTP/1.1 200 OK\r\n"), "状态行：{out:?}");
        assert!(out.contains("Content-Type: text/event-stream"));
        assert!(out.contains("[NOT_EXCEED_QUOTA]"), "前缀不能丢：{out:?}");
        assert!(
            out.contains(r#"\"code\":110"#),
            "错误帧必须原样到达客户端：{out:?}"
        );
        assert!(out.ends_with("0\r\n\r\n"), "必须以终止帧收尾：{out:?}");
    }

    /// 路径**原样透传**，代理不替网关发明路由。
    ///
    /// 这条替代了原来的 `rewrites_bare_chat_path_to_v2`：`/v2/chat/completions` 在 Qoder
    /// 网关上实测 404（见 `upstream_path` 原地那段注释），补 `/v2` 只会把请求改到不存在的路由。
    #[test]
    fn forwards_the_path_verbatim() {
        assert_eq!(normalize_target("/model/v1/chat/completions"), "/model/v1/chat/completions");
        assert_eq!(normalize_target("/v2/chat/completions"), "/v2/chat/completions");
        assert_eq!(normalize_target("/v1/models"), "/v1/models");
        assert_eq!(normalize_target("/"), "/");
        assert_eq!(
            normalize_target("/chat/completions-extra"),
            "/chat/completions-extra"
        );
    }

    #[test]
    fn strips_hop_and_decompressed_headers_from_responses() {
        assert!(response_hop_by_hop("Content-Length"));
        assert!(response_hop_by_hop("transfer-encoding"));
        // reqwest 已代劳解压，这个头留着会让对端以为内容还是 gzip
        assert!(response_hop_by_hop("content-encoding"));
        // 内容类型由 write_head 用同一个值显式写出，放行它下游会出现重复头
        assert!(response_hop_by_hop("Content-Type"));
        assert!(!response_hop_by_hop("X-Request-Id"));
    }

    #[test]
    fn session_binding_reports_previous_account() {
        let s = "test-session-bind";
        assert_eq!(bind_session(s, "acct-1"), None, "新会话没有旧绑定");
        assert_eq!(session_bound_account(s).as_deref(), Some("acct-1"));
        assert_eq!(
            bind_session(s, "acct-2").as_deref(),
            Some("acct-1"),
            "改绑要能拿到旧账号，供接管动态判变化"
        );
        assert_eq!(session_bound_account(s).as_deref(), Some("acct-2"));
    }

    #[test]
    fn session_bindings_are_independent() {
        // 键只有一个维度：会话。模型不参与（用户要的是「一个会话只选一个账号」）。
        let (a, b) = ("test-session-a", "test-session-b");
        bind_session(a, "acct-a");
        bind_session(b, "acct-b");
        assert_eq!(session_bound_account(a).as_deref(), Some("acct-a"));
        assert_eq!(session_bound_account(b).as_deref(), Some("acct-b"));
    }

    #[test]
    fn session_binding_prunes_expired_entries() {
        let s = "test-session-expire";
        bind_session(s, "acct-1");
        // 把活跃时刻拨回 TTL 之前
        if let Ok(mut map) = session_bindings().lock() {
            if let Some((at, _)) = map.get_mut(s) {
                *at = SystemTime::now() - SESSION_TTL - Duration::from_secs(1);
            }
        }
        assert!(
            session_bound_account(s).is_none(),
            "过期绑定视为未绑定：停了一周以上再回来，按新会话重新选"
        );
        assert_eq!(
            bind_session(s, "acct-2"),
            None,
            "过期项被清掉后，新绑定同样没有旧值"
        );
    }

    // ---- 限流冷却：重置时刻解析 + 「账号 × 模型」粒度 ----

    /// 线上真实抓到的 429 报文（2026-09-14 18:06，账号 waxiloao 触发，两个免费探测都打到它）。
    /// 网关 `Server: APISIX/3.9.1` **不给 `Retry-After` 头**，重置时刻只写在这段中文文案里。
    ///
    /// ⚠️ 样本取自 **WorkBuddy 时代**的网关（那时本项目还是 clone）。Qoder 的 429 至今没抓到，
    /// 文案格式**可能不同**，所以除了这条真实样本，另单独测了「无偏移文案」与三个响应头，
    /// 且认不出来的情况始终由兜底时长（`RATE_LIMIT_FALLBACK`）在链尾接住。
    const REAL_429_BODY: &str = r#"{"code":6004,"msg":"您的使用量已超出频率限制，将在 2026-09-14 19:35:25 UTC+8 重置，您也可以切换其他模型继续使用。","requestId":"64bfbf60-0dcc-4480-8a41-6441ebe672c5"}"#;

    #[test]
    fn reads_reset_instant_out_of_the_gateway_message() {
        let (ms, source) = limit_until_ms(&[], REAL_429_BODY.as_bytes(), 0).unwrap();
        assert_eq!(source, LimitSource::Body);
        // 用固定 +08:00 还原，断言与文案逐字一致（不依赖跑测试的机器时区）
        let east8 = chrono::FixedOffset::east_opt(8 * 3600).unwrap();
        let got = chrono::DateTime::from_timestamp_millis(ms)
            .unwrap()
            .with_timezone(&east8)
            .format("%Y-%m-%d %H:%M:%S")
            .to_string();
        assert_eq!(got, "2026-09-14 19:35:25");

        // 文案给的是**绝对时刻**而不是「now + N 秒」：换一个 now 必须解出同一个瞬间，
        // 这正是「按时间节点封禁」能成立的前提
        assert_eq!(
            limit_until_ms(&[], REAL_429_BODY.as_bytes(), 1_700_000_000_000).map(|x| x.0),
            Some(ms)
        );

        // 文案不带时区偏移 → 按本机时区解释
        let (local_ms, _) = limit_until_ms(&[], "将在 2026-09-14 19:35:25 重置".as_bytes(), 0)
            .expect("无偏移的文案也该能解析");
        let local = chrono::DateTime::from_timestamp_millis(local_ms)
            .unwrap()
            .with_timezone(&chrono::Local);
        assert_eq!(local.format("%H:%M:%S").to_string(), "19:35:25");
    }

    #[test]
    fn reset_instant_falls_back_to_headers_then_gives_up() {
        let h = |k: &str, v: &str| vec![(k.to_string(), v.to_string())];
        // Retry-After：秒数
        assert_eq!(
            limit_until_ms(&h("Retry-After", "42"), b"", 1000),
            Some((1000 + 42_000, LimitSource::RetryAfter))
        );
        // Retry-After：HTTP-date
        let (ms, src) =
            limit_until_ms(&h("retry-after", "Mon, 14 Sep 2026 11:35:25 GMT"), b"", 0).unwrap();
        assert_eq!(src, LimitSource::RetryAfter);
        assert_eq!(
            chrono::DateTime::from_timestamp_millis(ms).unwrap().timestamp(),
            1_789_385_725
        );
        // X-RateLimit-Reset：unix 秒 / unix 毫秒 / 秒差 三种数量级都要认
        assert_eq!(
            limit_until_ms(&h("X-RateLimit-Reset", "1789385725"), b"", 0),
            Some((1_789_385_725_000, LimitSource::ResetHeader))
        );
        assert_eq!(
            limit_until_ms(&h("X-RateLimit-Reset", "1789385725000"), b"", 0),
            Some((1_789_385_725_000, LimitSource::ResetHeader))
        );
        assert_eq!(
            limit_until_ms(&h("X-RateLimit-Reset-After", "30"), b"", 1000),
            Some((31_000, LimitSource::ResetHeader))
        );
        // 头读不出来就落到 body
        assert_eq!(
            limit_until_ms(&h("Retry-After", "soon"), REAL_429_BODY.as_bytes(), 0).map(|x| x.1),
            Some(LimitSource::Body)
        );
        // 都不行就是 None：调用方退到兜底时长，宁可保守也不能瞎猜一个时刻
        assert!(limit_until_ms(&h("Retry-After", "-1"), b"{}", 0).is_none());
        assert!(limit_until_ms(&[], b"<html>429 Too Many Requests</html>", 0).is_none());
    }

    /// 冷却测试用的两个模型名占位。旧值是 WorkBuddy 那套网关的抓包里的名字，
    /// 与 Qoder 无关；这里只要求「两个不同的模型」，名字取什么不影响结论。
    const MAIN: &str = "qmodel_main";
    /// 辅助小模型（0 积分那类）—— 限流粒度那一组的第二个维度
    const SIDE: &str = "qmodel_side";

    #[test]
    fn cooldown_is_scoped_to_account_times_model_and_clamped() {
        if let Ok(mut m) = cooldown().lock() {
            m.clear();
        }
        let now = now_ms();
        // 容差 2s：判定用的 now 一定不早于上面这个 now，夹取基准也会随之右移
        let max_allowed = now + RATE_LIMIT_MAX.as_millis() as i64 + 2000;
        let min_allowed = now + RATE_LIMIT_MIN.as_millis() as i64 - 2000;
        // 离谱地远（时钟偏差 / 文案写错）→ 夹到上限，不能把账号锁死
        assert!(
            set_cooldown("acct", SIDE, i64::MAX, LimitSource::Body).until_ms <= max_allowed
        );
        // 已经过去的时刻 → 至少保留下限，否则下一个请求立刻撞回同一个 429
        assert!(set_cooldown("acct2", SIDE, 0, LimitSource::Body).until_ms >= min_allowed);

        // 核心粒度：只封「这个账号 × 这个模型」
        set_cooldown("acct3", SIDE, now + 3_600_000, LimitSource::Body);
        assert!(cooling("acct3", Some(SIDE)));
        assert!(
            !cooling("acct3", Some(MAIN)),
            "同账号的其它模型不该被牵连——实测该模型吃 429 的同时，主模型依然 200"
        );
        assert!(!cooling("acct-other", Some(SIDE)), "别的账号不受影响");
        assert!(!cooling("acct3", None), "模型未知（非对话请求）不参与冷却判定");

        // 过期记录顺手清掉，常年常驻不会攒垃圾
        if let Ok(mut m) = cooldown().lock() {
            m.clear();
            m.insert(
                RateKey {
                    account_id: "stale".into(),
                    model: SIDE.into(),
                },
                CooldownEntry {
                    until_ms: now_ms() - 1,
                    source: LimitSource::Body,
                },
            );
        }
        assert!(!cooling("stale", Some(SIDE)));
        assert!(
            cooldown().lock().map(|m| m.is_empty()).unwrap_or(false),
            "过期条目应被顺手清理"
        );

        // 日志文案：上游给了要写解禁时刻，没给要写明是兜底
        let given = cooldown_note(set_cooldown("a", "m", now + 90 * 60_000, LimitSource::Body));
        assert!(given.contains("约 90 分钟"), "{given}");
        let fallback = cooldown_note(CooldownEntry {
            until_ms: now_ms() + RATE_LIMIT_FALLBACK.as_millis() as i64,
            source: LimitSource::Fallback,
        });
        assert!(fallback.contains("上游未给"), "{fallback}");
    }

    /// 回归：线上 400 事故的根因 —— 监听 socket 非阻塞时，**Windows 会把非阻塞状态
    /// 传染给 accept 出来的连接**（Linux 不会）。不复位的话，客户端「先连上、稍后再发」
    /// 就会被读循环判成非法请求（实测：连上就发 = 正常，隔 200/300ms 再发 = 稳定 400）。
    ///
    /// 这里用真实 socket 复现该时序：accept 后一个字都没收到，等 300ms 才发完整请求，
    /// 断言仍能正确解析。缺了 `configure_conn` 的复位，本用例在 Windows 上必失败。
    #[test]
    fn late_arriving_request_is_read_after_conn_setup() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        // 与代理的 accept 循环保持一致：监听必须非阻塞才能顺带轮询配置
        listener.set_nonblocking(true).unwrap();

        let server = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                match listener.accept() {
                    Ok((mut s, _)) => {
                        configure_conn(&s).expect("复位阻塞模式失败");
                        return read_head(&mut s);
                    }
                    Err(e) => {
                        assert!(Instant::now() < deadline, "等 accept 超时：{e}");
                        std::thread::sleep(Duration::from_millis(20));
                    }
                }
            }
        });

        let mut client = TcpStream::connect(("127.0.0.1", port)).unwrap();
        // 关键：连上之后先不发，把「数据晚于 accept 到达」这个时序做出来
        std::thread::sleep(Duration::from_millis(300));
        let raw =
            b"POST /v2/billing/meter/daily-checkin HTTP/1.1\r\nHost: x\r\nContent-Length: 2\r\n\r\n{}";
        client.write_all(raw).unwrap();
        client.flush().unwrap();

        match server.join().unwrap() {
            HeadRead::Ready(req, buf) => {
                assert_eq!(req.method, "POST");
                assert_eq!(req.target, "/v2/billing/meter/daily-checkin");
                assert_eq!(buf.len(), raw.len(), "整个请求都该收到");
            }
            HeadRead::Broken(buf) => panic!("请求被误判为断开（已收 {} 字节）", buf.len()),
            HeadRead::Stalled(buf, kind) => panic!(
                "请求被误判为卡住（{kind:?}，已收 {} 字节）——连接没复位成阻塞？",
                buf.len()
            ),
        }
    }

    /// 流式最容易写错的就是分块长度帧与终止帧，这里用一对真实 socket 端到端校验字节。
    #[test]
    fn chunked_encoding_frames_and_terminates_correctly() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut client = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let mut server = listener.accept().unwrap().0;

        write_head(
            &mut server,
            200,
            "text/event-stream",
            &[("X-Proxy-Account-Id".to_string(), "a1".to_string())],
        )
        .unwrap();
        // SSE 的一个事件帧，长度 13 → 十六进制 D
        write_chunk(&mut server, b"data: hello\n\n").unwrap();
        write_chunk(&mut server, b"data: [DONE]\n\n").unwrap();
        write_chunk_end(&mut server).unwrap();
        drop(server); // 关掉写端，让客户端 read 到 EOF

        let mut out = String::new();
        let _ = client.set_read_timeout(Some(Duration::from_secs(3)));
        let _ = client.read_to_string(&mut out);

        assert!(out.starts_with("HTTP/1.1 200 OK\r\n"), "状态行：{out:?}");
        assert!(out.contains("Transfer-Encoding: chunked"));
        assert!(out.contains("Content-Type: text/event-stream"));
        assert!(out.contains("X-Proxy-Account-Id: a1"), "自定义头要带上");
        // 长度必须是十六进制且不含前导 0x
        assert!(out.contains("\r\nD\r\ndata: hello\n\n\r\n"), "分块长度帧：{out:?}");
        assert!(out.ends_with("0\r\n\r\n"), "必须以终止帧收尾：{out:?}");
        // SSE 内容必须原样透传，不能被改写或缓冲
        assert!(out.contains("data: [DONE]"));
    }

    /// 端到端：起一个本地 SSE 上游 → 用真实 reqwest 请求 → 走 `stream_response` 写到下游。
    ///
    /// 这是「边收边转」那条胶水的唯一自动化覆盖点：上游分块、我们解块再重新分块，
    /// 哪一步写错都会在这里露出来。不碰任何全局配置，也不消耗真实配额。
    #[test]
    fn streams_an_sse_upstream_end_to_end() {
        // 1) 本地 mock 上游：一次性返回一个 SSE 流（chunked）
        let up = TcpListener::bind("127.0.0.1:0").unwrap();
        let up_port = up.local_addr().unwrap().port();
        std::thread::spawn(move || {
            if let Ok((mut s, _)) = up.accept() {
                let mut buf = [0u8; 4096];
                let _ = s.read(&mut buf); // 读掉请求头，读多少算多少
                let body = "data: {\"a\":1}\n\ndata: [DONE]\n\n";
                let head = "HTTP/1.1 200 OK\r\n\
                            Content-Type: text/event-stream\r\n\
                            Transfer-Encoding: chunked\r\n\r\n";
                let _ = s.write_all(head.as_bytes());
                let _ = s.write_all(format!("{:X}\r\n{body}\r\n", body.len()).as_bytes());
                let _ = s.write_all(b"0\r\n\r\n");
                let _ = s.flush();
            }
        });

        let resp = tauri::async_runtime::block_on(async {
            CLIENT
                .get(format!("http://127.0.0.1:{up_port}/chat/completions"))
                .send()
                .await
        })
        .expect("请求 mock 上游失败");

        // 2) 下游：一对真实 socket
        let down = TcpListener::bind("127.0.0.1:0").unwrap();
        let down_port = down.local_addr().unwrap().port();
        let mut client = TcpStream::connect(("127.0.0.1", down_port)).unwrap();
        let mut server = down.accept().unwrap().0;

        let acct = accounts::Account {
            id: "acct-e2e".into(),
            name: "端到端".into(),
            phone: None,
            email: None,
            token: "t".into(),
            refresh_token: None,
            expires_at: None,
            rt_expires_at: None,
            created_at: String::new(),
            checked_today: None,
            cosy_uid: None,
            invalidated_at: None,
            renew_blocked_until: None,
            last: None,
        };
        stream_response(
            &mut server,
            &[],
            resp,
            std::path::Path::new("/tmp"),
            &acct,
            "mock.host",
            "/chat/completions",
        );
        drop(server); // 关写端，让客户端读到 EOF

        let mut out = String::new();
        let _ = client.set_read_timeout(Some(Duration::from_secs(3)));
        let _ = client.read_to_string(&mut out);

        assert!(out.starts_with("HTTP/1.1 200 OK\r\n"), "状态行：{out:?}");
        assert!(out.contains("Transfer-Encoding: chunked"), "必须流式下发");
        assert!(
            out.contains("Content-Type: text/event-stream"),
            "内容类型要透传：{out:?}"
        );
        assert!(out.contains("X-Proxy-Account-Id: acct-e2e"), "要带上选中账号");
        // SSE 数据必须原样到达下游，不能被吞掉或改写成一次性 body
        assert!(out.contains("data: {\"a\":1}"), "SSE 帧要透传：{out:?}");
        assert!(out.contains("data: [DONE]"));
        assert!(out.ends_with("0\r\n\r\n"), "必须以终止帧收尾：{out:?}");
    }

    /// 端到端：mock 上游回一个**真实形态**的 429（APISIX 网关、时间节点只写在文案里），
    /// 走通「读全 429 → 解析重置时刻 → 原样写回下游」这条链路。
    ///
    /// 这是本次改动最容易写错的接缝：429 一旦读进内存就没法再流式透传，
    /// 回写必须自己把状态码、报文、代理头都写对，且字节要与上游一字不差。
    #[test]
    fn rate_limited_response_is_read_parsed_and_forwarded() {
        // 1) mock 上游：真实 429 报文
        let up = TcpListener::bind("127.0.0.1:0").unwrap();
        let up_port = up.local_addr().unwrap().port();
        std::thread::spawn(move || {
            if let Ok((mut s, _)) = up.accept() {
                let mut buf = [0u8; 4096];
                let _ = s.read(&mut buf); // 读掉请求头，读多少算多少
                let head = format!(
                    "HTTP/1.1 429 Too Many Requests\r\n\
                     Content-Type: application/json; charset=utf-8\r\n\
                     Server: APISIX/3.9.1\r\n\
                     Content-Length: {}\r\n\
                     Connection: close\r\n\r\n",
                    REAL_429_BODY.len()
                );
                let _ = s.write_all(head.as_bytes());
                let _ = s.write_all(REAL_429_BODY.as_bytes());
                let _ = s.flush();
            }
        });

        let resp = tauri::async_runtime::block_on(async {
            CLIENT
                .post(format!("http://127.0.0.1:{up_port}/v2/chat/completions"))
                .send()
                .await
        })
        .expect("请求 mock 上游失败");
        assert_eq!(resp.status().as_u16(), 429);

        // 2) 读全 → 解析
        let limited = tauri::async_runtime::block_on(read_rate_limited(resp));
        assert_eq!(limited.status, 429);
        assert!(
            limited.ctype.starts_with("application/json"),
            "内容类型要留住：{}",
            limited.ctype
        );
        assert!(
            !limited
                .headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("content-type")),
            "内容类型由 write_head 显式写出，透传会让下游出现重复头"
        );
        assert_eq!(
            limited.body,
            REAL_429_BODY.as_bytes(),
            "回写用的字节必须与上游一字不差"
        );
        assert_eq!(
            limit_until_ms(&limited.headers, &limited.body, now_ms()).map(|x| x.1),
            Some(LimitSource::Body)
        );

        // 3) 原样写回下游
        let down = TcpListener::bind("127.0.0.1:0").unwrap();
        let down_port = down.local_addr().unwrap().port();
        let mut client = TcpStream::connect(("127.0.0.1", down_port)).unwrap();
        let mut server = down.accept().unwrap().0;
        let acct = accounts::Account {
            id: "acct-e2e".into(),
            name: "端到端".into(),
            phone: None,
            email: None,
            token: "t".into(),
            refresh_token: None,
            expires_at: None,
            rt_expires_at: None,
            created_at: String::new(),
            checked_today: None,
            cosy_uid: None,
            invalidated_at: None,
            renew_blocked_until: None,
            last: None,
        };
        forward_rate_limited(&mut server, &limited, &acct, "mock.host");
        drop(server); // 关写端，让客户端读到 EOF

        let mut out = String::new();
        let _ = client.set_read_timeout(Some(Duration::from_secs(3)));
        let _ = client.read_to_string(&mut out);

        assert!(
            out.starts_with("HTTP/1.1 429 Too Many Requests\r\n"),
            "状态行要带上正确的原因短语：{out:?}"
        );
        assert!(
            out.contains(&format!("Content-Length: {}", REAL_429_BODY.len())),
            "用 Content-Length 而非 chunked，与网关自己的 429 同形：{out:?}"
        );
        assert!(out.contains("X-Proxy-Account-Id: acct-e2e"), "要带上选中账号");
        assert!(
            !out.to_ascii_lowercase().matches("content-type:").count().gt(&1),
            "内容类型只能出现一次：{out:?}"
        );
        // 面向用户的那半句（含重置时刻）必须完整到达客户端
        assert!(out.contains("19:35:25 UTC+8"), "重置文案要透传：{out:?}");
        assert!(out.contains("切换其他模型继续使用"), "{out:?}");
    }

    /// 测试用：只填「剩余积分」；到期时间与新的路由排序无关。
    fn credit_fact(credits: Option<f64>) -> ledger::CreditFact {
        ledger::CreditFact {
            credits,
            ..Default::default()
        }
    }

    fn id_list(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn new_session_picks_most_credits() {
        let ids = id_list(&["a", "b", "c", "d"]);
        let infos = [
            credit_fact(Some(100.0)),
            credit_fact(Some(9999.0)), // 积分最多 → 胜出
            credit_fact(Some(0.0)),    // 用完 → 跳过
            credit_fact(None),         // 未知 → 排在已知有余量的之后
        ];
        assert_eq!(pick_for_session(&ids, &infos, &[false; 4], None), Some(1));

        // 并列时保持列表原顺序，结果稳定可复现
        assert_eq!(
            pick_for_session(
                &id_list(&["a", "b"]),
                &[credit_fact(Some(900.0)), credit_fact(Some(900.0))],
                &[false, false],
                None
            ),
            Some(0)
        );
    }

    #[test]
    fn session_sticks_to_bound_account_even_if_others_have_more() {
        let ids = id_list(&["a", "b"]);
        let infos = [credit_fact(Some(100.0)), credit_fact(Some(9999.0))];
        assert_eq!(
            pick_for_session(&ids, &infos, &[false, false], Some("a")),
            Some(0),
            "同一会话只认绑定账号：别的账号积分再多也不换"
        );
        assert!(!should_rebind(Some("a"), &ids, &infos, false));
    }

    #[test]
    fn session_keeps_bound_when_credits_are_unknown() {
        let ids = id_list(&["a", "b"]);
        let infos = [credit_fact(None), credit_fact(Some(9999.0))];
        assert_eq!(
            pick_for_session(&ids, &infos, &[false, false], Some("a")),
            Some(0),
            "积分未知不等于用完，不能凭「不知道」换号"
        );
        assert!(!should_rebind(Some("a"), &ids, &infos, false));
    }

    #[test]
    fn session_rebinds_only_when_bound_is_exhausted() {
        let ids = id_list(&["a", "b"]);
        let infos = [credit_fact(Some(0.0)), credit_fact(Some(50.0))];
        assert_eq!(
            pick_for_session(&ids, &infos, &[false, false], Some("a")),
            Some(1),
            "绑定账号积分用完 → 按积分重新选"
        );
        assert!(should_rebind(Some("a"), &ids, &infos, false));
    }

    #[test]
    fn session_uses_bound_account_even_if_it_is_cooling() {
        // 冷却只影响「新会话/改绑」的排序；已绑定账号照用，否则一次 429 就会破坏
        // 「一个会话只选一个」。
        let ids = id_list(&["a", "b"]);
        let infos = [credit_fact(Some(100.0)), credit_fact(Some(9999.0))];
        assert_eq!(
            pick_for_session(&ids, &infos, &[true, false], Some("a")),
            Some(0)
        );
    }

    #[test]
    fn new_session_skips_cooling_accounts() {
        let ids = id_list(&["a", "b"]);
        let infos = [credit_fact(Some(9999.0)), credit_fact(Some(100.0))];
        // a 冷却中 → 在剩下的账号里选积分最多的 b
        assert_eq!(pick_for_session(&ids, &infos, &[true, false], None), Some(1));
        // 全员冷却 → 软过滤退回全部（让上游裁决也比代理直接 503 有信息量）
        assert_eq!(pick_for_session(&ids, &infos, &[true, true], None), Some(0));
    }

    #[test]
    fn banned_bound_is_temporary_detour_without_rebind() {
        // 429 重试：绑定账号已被 ban 剔除，只在剩余候选里按积分选一个临时绕行
        let ids = id_list(&["b", "c"]);
        let infos = [credit_fact(Some(100.0)), credit_fact(Some(200.0))];
        assert_eq!(
            pick_for_session(&ids, &infos, &[false, false], Some("a")),
            Some(1)
        );
        assert!(
            !should_rebind(Some("a"), &ids, &infos, true),
            "本轮限流绕行不改绑，下一轮仍先回原账号"
        );
        // 同一个「不在候选里」的场景，若不是本轮 ban（账号被删除/取消勾选）→ 改绑
        assert!(should_rebind(Some("a"), &ids, &infos, false));
    }

    #[test]
    fn routing_falls_back_to_first_when_everyone_is_empty() {
        // 未知积分（可能还有余量）应优先于已知为 0 的账号
        let ids = id_list(&["a", "b"]);
        let infos = [credit_fact(Some(0.0)), credit_fact(None)];
        assert_eq!(pick_index(&ids, &infos), Some(1));
        // 全员已知为 0 → 谁都不入选，退化为第一个（让上游报错，比代理 503 更有信息量）
        let infos2 = [credit_fact(Some(0.0)), credit_fact(Some(0.0))];
        assert_eq!(pick_index(&ids, &infos2), Some(0));
        assert_eq!(pick_index(&[], &[]), None, "没有账号就没有下标");
    }

    #[test]
    fn body_session_reads_metadata_context() {
        let body = br#"{"model":"x","metadata":{"context":{"request_id":"r","session_id":"sess-1"}}}"#;
        assert_eq!(body_session(body).as_deref(), Some("sess-1"));
        assert_eq!(body_session(br#"{"metadata":{"context":{}}}"#), None);
        assert_eq!(body_session(br#"{"metadata":{"context":{"session_id":"  "}}}"#), None);
        assert_eq!(body_session(b"not json"), None);
    }
}
