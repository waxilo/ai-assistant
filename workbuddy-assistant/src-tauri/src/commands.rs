use crate::accounts::{self, Account, Settings};
use crate::auth_file::{self, LocalAccount};
use crate::briefing;
use crate::broker;
use crate::checkin;
use crate::ledger;
use crate::logs;
use crate::notify;
use crate::oauth;
use crate::refresh;
use std::path::{Path, PathBuf};
use tauri::AppHandle;
use tauri::Emitter;
use tauri::Manager;
use tauri_plugin_autostart::ManagerExt;

/// 应用数据目录。取不到时返回 Err（而不是 panic）——后台调度线程也走这里，
/// 一旦 panic 在 release（`panic = "abort"`）下会直接把整个应用带崩。
pub(crate) fn try_data_dir(app: &AppHandle) -> Result<PathBuf, String> {
    app.path()
        .app_data_dir()
        .map_err(|e| format!("无法获取应用数据目录（请检查系统权限）：{e}"))
}

fn data_dir(app: &AppHandle) -> PathBuf {
    try_data_dir(app).expect("无法获取应用数据目录（请检查系统权限）")
}

/// 一条「积分事实」：某个账号此刻还剩多少、什么时候读到的。
///
/// 带上 `id` 才能随事件广播给界面 —— 前端持有的是「账号 id → 事实」的一张表
/// （见 `src/credits.ts`），收到推送就地合并，不必再回头请求一次。
///
/// 事实本体直接复用 [`ledger::CreditFact`]：「资源包快照」只有一种形状，
/// 各处不再各写一份会漂移的字段表（`#[serde(flatten)]` 保证发出去的 JSON 仍是扁平的）。
#[derive(serde::Serialize, Clone, Debug)]
pub struct CreditRow {
    pub id: String,
    #[serde(flatten)]
    pub fact: ledger::CreditFact,
}

/// 积分事实更新事件。**所有采集路径结束时都会发**（每小时采样 / 手动刷新 / 签到 /
/// 开启简报 / 接管路由补拉），前端据此更新那份唯一的内存对象。
///
/// 触发点是 [`ledger::Store`] 的写入口本身，而不是这里的调用点：见 [`ledger::on_change`]。
pub const CREDITS_EVENT: &str = "credits-updated";

/// 全部账号的积分事实 —— 事件广播的载荷。
fn credit_rows(dir: &Path) -> Vec<CreditRow> {
    let accounts = accounts::load_accounts(dir);
    let store = ledger::store(dir);
    store.read(|led| {
        accounts
            .iter()
            .filter_map(|a| {
                ledger::fact(led, &a.id).map(|fact| CreditRow {
                    id: a.id.clone(),
                    fact,
                })
            })
            .collect()
    })
}

/// 把最新积分事实广播给界面。
///
/// 界面持有一份「积分内存对象」（`src/credits.ts`）：账号页的「剩余积分 / 总积分」与
/// 简报页的「当前剩余」读的都是它。于是**采集一次、两个页面同时更新** ——
/// 不会再出现「一个页面是新数、另一个还是旧数」这种要用户自己刷新才能对齐的状态。
pub(crate) fn emit_credits(app: &AppHandle) {
    let rows = credit_rows(&data_dir(app));
    let _ = app.emit(CREDITS_EVENT, rows);
}

#[tauri::command]
pub fn list_accounts(app: AppHandle) -> Result<Vec<accounts::AccountView>, String> {
    // 后台单飞补查缺失 / 过期的 token 绑定设备（不阻塞列表返回；查完发事件推给界面）
    crate::device::refresh_stale(&app);
    // 积分读数从**唯一的内存台账**（`ledger::Store`）配上：账户管理与简报同源
    Ok(accounts::load_account_views(&data_dir(&app)))
}

/// 账号所属域：优先 token 的 iss，退回国内容官方域。
/// 续签接口是 `/v2/plugin/...`，必须打到账号自己的域，不能打到自定义 base_url。
pub(crate) fn account_host(account: &Account) -> String {
    let iss = checkin::issuer_host(&account.token);
    oauth::normalize_host(iss.as_deref())
}

/// 单个账号的自动续签结果（供调度线程写日志 / 发事件）
#[derive(serde::Serialize, Clone, Debug)]
pub struct AutoRefreshReport {
    /// 实际完成续签的账号名
    pub refreshed: Vec<String>,
    /// 需要续签但失败的（账号名 + 原因）
    pub failed: Vec<String>,
    /// 试过了、但服务端明确说这张票没了的（账号名 + 原因）：**重试不会变好，只有重登会**。
    ///
    /// 它和 `failed` 必须分开：调度线程对「有失败」是要报异常、进冷却的，
    /// 而一条早就死透的链反复触发冷却，会把整池里那些**本来还能救**的账号一起拖到过期。
    #[serde(default)]
    pub dead: Vec<String>,
}

/// 毫秒时间戳 → 「2026-09-28 10:20」（本地时区）；越界写成「未知」。
fn fmt_expiry(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .map(|t| {
            chrono::DateTime::<chrono::Local>::from(t)
                .format("%Y-%m-%d %H:%M")
                .to_string()
        })
        .unwrap_or_else(|| "未知".to_string())
}

/// 就地做一次本地续签（拿 refresh token 换新的一对 token）。
///
/// **它不含「该不该续」的判断**，那是调用方的事：单机路径由 [`ensure_fresh_token`] 判，
/// 整池路径由 [`crate::broker::sync`] 判。判断有两处，动作只有这一份 ——
/// 反过来（各处自己写一遍续签）就会出现「同一个接口几套行为」，那正是最难受的错法。
///
/// 两个 token 的过期时间**都要收下来**：refresh token 那条是「这条续签链还能活多久」
/// 的判据，而只有它能换来新的 access token —— 漏掉它，界面上的「剩余有效期」就只剩
/// 一个看起来还很新、实际已经换不出东西的数字。
///
/// 返回 [`refresh::RefreshError`]：`dead` 那一种（服务端明确拒了这张票 / 我们明知这张票
/// 过期了）重试多少次都是同一结论，整池同步要靠它把「一个坏账号」和「一次网络抖动」分开。
pub(crate) async fn refresh_account_in_place(
    account: &mut Account,
) -> Result<(), refresh::RefreshError> {
    let rt = account
        .refresh_token
        .clone()
        .ok_or_else(|| refresh::RefreshError::transient("没有 refresh token，无法续签"))?;
    // 已知这条链过期，就别去打那一下：白要一次服务端答复，还会让整池多一轮失败。
    // 死链退避**随账号落盘**（调用方保存）：不落盘的话应用一重启就失忆，
    // 死链每轮都去打一个必然被拒的接口。
    let now = chrono::Utc::now().timestamp_millis();
    if refresh::rt_is_expired(account.refresh_token.as_deref(), account.rt_expires_at, now) {
        account.renew_blocked_until = Some(now + refresh::DEAD_RENEW_BLOCK_MS);
        let expired_at = refresh::rt_expiry_ms(
            account.refresh_token.as_deref(),
            account.rt_expires_at,
        )
        .unwrap_or(0);
        return Err(refresh::RefreshError::dead(format!(
            "refresh token 已于 {} 过期，这个账号需要重新登录",
            fmt_expiry(expired_at)
        )));
    }
    let host = account_host(account);
    let r = match refresh::refresh(&host, &account.token, &rt).await {
        Ok(r) => r,
        Err(e) => {
            // 死链退避（随账号落盘）；临时失败交给整池同步设短退避，不在此冷 6 小时。
            if e.dead {
                let now_ms = chrono::Utc::now().timestamp_millis();
                account.renew_blocked_until = Some(now_ms + refresh::DEAD_RENEW_BLOCK_MS);
                // 官方亲口判了这条 refresh 链死刑（invalid_grant / revoked）：
                // 会话已在服务端吊销，把本地死标一并打上，避免反代继续选中这张票。
                if account.invalidated_at.is_none() {
                    account.invalidated_at = Some(now_ms);
                }
            }
            return Err(e);
        }
    };
    account.token = r.token;
    if let Some(next_rt) = r.refresh_token {
        account.refresh_token = Some(next_rt);
    }
    account.expires_at = r.expires_at.or(account.expires_at);
    // 响应没给 RT 有效期时，从新 RT 票面自带的 `exp` 补上 —— 旧链的过期时间不能
    // 留在新链上（比票面早的旧值会把活链提前判死）。
    account.rt_expires_at = r.rt_expires_at.or_else(|| {
        account
            .refresh_token
            .as_deref()
            .and_then(refresh::rt_token_expiry_ms)
    });
    // 新票在手：活性/冷却标记自然失效（这张票刚被官方亲自签发，必然活着）
    account.invalidated_at = None;
    account.renew_blocked_until = None;
    Ok(())
}

/// 阈值内自动续签。返回值 `Ok(true)` = **账号字段有更新，调用方需要落盘**。
///
/// 绑了凭证池且**这条账号已在池里托管**时恒为「没动」：池内账号统一由池的续签设备
/// 在 `broker::sync` 里续签。但**本机独有的账号**（不在池里的）不能跟着陪葬 ——
/// 否则非续签设备上的本机独有账号会永远没人续、悄悄到期。
pub(crate) async fn ensure_fresh_token(account: &mut Account) -> Result<bool, refresh::RefreshError> {
    if crate::broker::bound() && crate::broker::is_pool_managed(account) {
        return Ok(false);
    }
    if account.refresh_token.is_none() {
        return Ok(false);
    }
    let now = chrono::Utc::now().timestamp_millis();
    // 「该续」= 进了续签窗口（[`refresh::refresh_due`]），**或已被上游判死**
    // （吊销票的到期时间还在未来，按窗口判断它永远轮不到续）；冷却中的账号直接放行不做
    // （退避已随账号落盘，重启也不会失忆）。
    if !refresh::refresh_due(account.expires_at, &account.token, now)
        && account.invalidated_at.is_none()
    {
        return Ok(false);
    }
    if refresh::renew_blocked(account, now) {
        return Ok(false);
    }
    refresh_account_in_place(account).await?;
    Ok(true)
}

/// 绑定凭证池时先整池同步一轮再让调用方去读账号。
///
/// ⚠️ **必须在 `load_accounts` 之前调用**：它会把云端那一份并进 `accounts.json`，
/// 而闸带回来的才是最新凭证（本地那份可能早被别的机器换掉了）。
/// 先读后同步 = 整轮都在用已作废的 token，症状是「绑定之后签到反而全失败」。
///
/// 未绑定、距上次同步不到两分钟、闸在别的机器手里，都是**常态**，静默返回；
/// 真出错也只写进 `broker::status().error`。它挂在签到 / 刷新 / 接管路由这些主流程上，
/// 不该因为管家不可达就把主流程拦住 —— 本地凭证本来就还能用。
pub(crate) async fn sync_pool_if_bound(dir: &Path) {
    if !crate::broker::bound() {
        return;
    }
    // 绑池时整池续签**只有这一条路**（本地逐账号续签在绑池分岔里是被取消的）。
    // 旧写法把结果整个吞掉：这一跳失败等于「本机几十小时没人续签」，而那种沉默刚付过代价。
    if let Err(e) = crate::broker::sync(dir, false).await {
        crate::logs::push(
            dir,
            crate::logs::CAT_SYSTEM,
            "系统",
            false,
            format!("凭证池整池同步失败：{e}"),
        );
        crate::alerts::notify(
            dir,
            "pool-sync",
            crate::alerts::COOLDOWN_MS,
            &format!(
                "凭证池同步失败：{e}\n后果：绑池期间本机这一轮没有续签，池里的票可能静默过期。\
                 请检查凭证管家是否可达、这台机器的绑定是否还在。"
            ),
        );
    }
}

/// 这个账号接下来会真的发出**官方续签请求**吗？
///
/// 判定条件与本地路径开头的守卫一致，并且共用同一个 `refresh::should_refresh`，
/// 所以阈值只有一处定义、不会各写一套。之所以要提前问一次，是为了让批量循环**只为真正
/// 会发生的请求**留间隔——续签本就是少数事件，若「全都不需要续签」的空转也被逐个账号拖住，
/// 一次后台自检就要凭空多花十几秒。
fn will_refresh(account: &Account) -> bool {
    account.refresh_token.is_some()
        && refresh::refresh_due(
            account.expires_at,
            &account.token,
            chrono::Utc::now().timestamp_millis(),
        )
}

/// 自动续签全部账号（调度线程 / 启动自检调用）。
///
/// 只在确实有账号被续签时才落盘；单个账号失败不中断其它账号，也不让整体返回 Err
/// （续签失败是常态化的旁路事件，不该被当成「签到异常」）。
pub async fn auto_refresh_all(app: &AppHandle) -> Result<AutoRefreshReport, String> {
    let dir = data_dir(app);
    // 先整池同步（绑了池才有动作）—— 必须在 load_accounts 之前，见它的注释
    sync_pool_if_bound(&dir).await;

    let mut accounts = accounts::load_accounts(&dir);
    let mut refreshed = Vec::new();
    let mut failed = Vec::new();
    let mut dead = Vec::new();
    let mut changed = false;
    // 上一个账号是否真的产生过出站请求：用来决定本账号前要不要让一拍。
    // 两个条件同时成立才等（上次发过 + 这次也要发），缺一个等待就纯属拖延
    let mut sent = false;
    for acct in accounts.iter_mut() {
        let due = will_refresh(acct);
        if sent && due {
            // 自动续签是后台静默循环，用户完全看不见它连发——这条路径反而更该有节奏
            crate::http::account_gap().await;
        }
        match ensure_fresh_token(acct).await {
            Ok(true) => {
                sent = true;
                refreshed.push(acct.name.clone());
                changed = true;
            }
            Ok(false) => {}
            Err(e) => {
                // 走到这里说明请求已经发出去了（只是失败），流量一样算数；
                // 死链已就地打 `invalidated_at` 与退避，也要落盘持久化。
                sent = true;
                changed = true;
                let line = format!("{}：{}", acct.name, e.text);
                if e.dead {
                    dead.push(line);
                } else {
                    failed.push(line);
                }
            }
        }
    }
    if changed {
        accounts::save_accounts(&dir, &accounts).map_err(|e| e.to_string())?;
    }
    Ok(AutoRefreshReport {
        refreshed,
        failed,
        dead,
    })
}

/// 一条导入项：来自「导入本机账号」或「登录新账号」。
#[derive(serde::Deserialize)]
pub struct ImportItem {
    pub token: String,
    #[serde(default)]
    pub host: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub phone: Option<String>,
    #[serde(default)]
    pub refresh_token: Option<String>,
    #[serde(default)]
    pub expires_at: Option<i64>,
    /// refresh token 过期时间（毫秒时间戳）；本地登录文件与授权响应都可能有
    #[serde(default)]
    pub rt_expires_at: Option<i64>,
}

/// 导入结果：新增 / 更新各多少个（前端据此提示）
#[derive(serde::Serialize)]
pub struct ImportReport {
    pub added: usize,
    pub updated: usize,
}

/// 批量导入账号：已存在的账号**合并补全**而不是跳过。
///
/// 识别规则：手机号相同或 token 相同即视为同一账号（token 会轮换，手机号更稳定）。
/// 合并时以新来源为准：token、refresh token 以及**两个 token 各自的过期时间**都用新值覆盖
/// （本机登录文件 / 授权响应是权威来源），没给的字段则保留本地那份；昵称仅在原名为空时补。
/// 这样早期导入、缺续签字段的账号重新导入一次即可获得自动续签能力，也不会产生重复条目。
///
/// 绑了凭证池时会把新增/更新的账号并入云端池（见下方 `broker::sync` 那段），
/// 但**绝不复活云端「已删除」里的墓碑、也绝不撤云端弹窗的待删除** —— 那是云端页的专属权力。
#[tauri::command]
pub async fn import_accounts(
    app: AppHandle,
    items: Vec<ImportItem>,
) -> Result<ImportReport, String> {
    let dir = data_dir(&app);
    let imported_tokens: Vec<String> = items
        .iter()
        .map(|it| it.token.trim().to_string())
        .filter(|t| !t.is_empty())
        .collect();
    let mut accounts = accounts::load_accounts(&dir);
    let report = merge_import(&mut accounts, items);
    accounts::save_accounts(&dir, &accounts).map_err(|e| e.to_string())?;

    // 绑了池：新增 / 更新的可用账号并入云端池（保留「主列表新增自动上传」），不等下一次签到。
    // 这里 `force` 绕过两分钟节流；撞云端墓碑的条目会被 `lease_tomb_blocked` 拦住回传，
    // 且本函数**不碰 `reviving_ids` / `deleted_keys`** —— 主列表导入绝不复活云端墓碑或撤回云端待删。
    if broker::bound() {
        let _ = broker::sync(&dir, true).await;
    }

    // 本机显式登录 / 重新登录的会话补一次官方设备上报（OAuth 浏览器授权本身不做设备上报），
    // 同步完成后再返回，前端紧接着 `load()` 即可直接拿到「本地登录」徽标，无需等后台轮询。
    crate::device::report_local_sessions(&app, &dir, &imported_tokens).await;

    Ok(report)
}

/// 合并逻辑本体（纯函数，便于单测）：见 `import_accounts`。
pub(crate) fn merge_import(accounts: &mut Vec<Account>, items: Vec<ImportItem>) -> ImportReport {
    let mut added = 0;
    let mut updated = 0;
    for it in items {
        let token = it.token.trim().to_string();
        if token.is_empty() {
            continue;
        }
        let phone = it
            .phone
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        // 国际版已不再支持：导入时直接丢掉 *.ai 的 host，避免落到账号配置里
        let host = it.host.filter(|h| !crate::oauth::is_foreign_host(h));
        // 第三个判据是 JWT 的 `sub`：客户端会把手机号打码（`138****0000`），
        // 而库里那条存的可能是完整号码 —— 只比手机号会把同一个账号导成两条。
        let incoming_iat = crate::checkin::token_issued_at(&token);
        let found = accounts.iter_mut().find(|a| {
            a.token == token
                || phone.is_some() && a.phone.as_deref() == phone.as_deref()
                || crate::checkin::token_subject(&a.token)
                    .zip(crate::checkin::token_subject(&token))
                    .is_some_and(|(x, y)| x == y)
        });
        match found {
            Some(a) => {
                // 只在「来源这张票更新」时才换票。导入的可能是历史快照（手机上被打码时
                // 尤其容易挑错文件），拿旧快照覆盖活票等于把好账号弄死。
                let existing_iat = crate::checkin::token_issued_at(&a.token);
                let keep_existing = match (incoming_iat, existing_iat) {
                    (Some(i), Some(e)) => i < e,
                    _ => false,
                };
                if !keep_existing {
                    a.token = token;
                    if let Some(rt) = it.refresh_token.filter(|s| !s.trim().is_empty()) {
                        // 新 RT 的票面 `exp` 才是权威；新票没带有效期时也**不能**留着
                        // 旧链的过期时间（旧值比票面早，会把这条活链提前判死）。
                        a.rt_expires_at =
                            refresh::rt_token_expiry_ms(&rt).or(it.rt_expires_at);
                        a.refresh_token = Some(rt);
                    } else if it.rt_expires_at.is_some() {
                        // 没换 RT 只补有效期（新来源给了才覆盖，没给就保留本地那份）。
                        a.rt_expires_at = it.rt_expires_at;
                    }
                    if it.expires_at.is_some() {
                        a.expires_at = it.expires_at;
                    }
                }
                if phone.is_some() {
                    a.phone = phone;
                }
                if a.name.trim().is_empty() {
                    if let Some(n) = it.name.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                        a.name = n.to_string();
                    }
                }
                if a.base_url.is_none() {
                    a.base_url = host.clone().filter(|s| !s.trim().is_empty());
                }
                // 导入 = 重新同步：丢弃本地缓存的签到结果，避免陈旧的「今天失败」记录
                // 在状态列直接显示「签到失败」（真实状态由导入后的 refreshAll 以服务端为准重写）
                a.last = None;
                // 只在本机对齐打码手机号/昵称（用同身份墓碑的全号补全），不触发云端墓碑复活。
                if incoming_iat.is_some() {
                    broker::align_local_identity_with_tombstone(a);
                }
                updated += 1;
            }
            None => {
                let name = it
                    .name
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| {
                        format!("账号-{}", &token.chars().take(6).collect::<String>())
                    });
                let refresh_token = it.refresh_token.filter(|s| !s.trim().is_empty());
                let rt_expires_at = refresh_token
                    .as_deref()
                    .and_then(refresh::rt_token_expiry_ms)
                    .or(it.rt_expires_at);
                let mut fresh = Account {
                    id: uuid::Uuid::new_v4().to_string(),
                    name,
                    phone,
                    token,
                    refresh_token,
                    expires_at: it.expires_at,
                    rt_expires_at,
                    base_url: host.filter(|s| !s.trim().is_empty()),
                    created_at: chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string(),
                    last: None,
                    checked_today: None,
                    invalidated_at: None,
                    renew_blocked_until: None,
                };
                // 只在本机对齐打码手机号（不复活云端墓碑）
                broker::align_local_identity_with_tombstone(&mut fresh);
                accounts.push(fresh);
                added += 1;
            }
        }
    }
    ImportReport {
        added,
        updated,
    }
}

// ── 账号导入的补全规则 ──────────────────────────────────────────────────────



#[cfg(test)]
mod import_tests {
    use super::*;

    fn acct(name: &str, phone: Option<&str>, token: &str) -> Account {
        Account {
            id: uuid::Uuid::new_v4().to_string(),
            name: name.into(),
            phone: phone.map(str::to_string),
            token: token.into(),
            refresh_token: None,
            expires_at: None,
            rt_expires_at: None,
            base_url: None,
            created_at: String::new(),
            checked_today: None,
            invalidated_at: None,
            renew_blocked_until: None,
            last: None,
        }
    }

    fn item(token: &str, phone: Option<&str>) -> ImportItem {
        ImportItem {
            token: token.into(),
            host: None,
            name: None,
            phone: phone.map(str::to_string),
            refresh_token: Some("rt-new".into()),
            expires_at: Some(123456),
            rt_expires_at: Some(234567),
        }
    }

    #[test]
    fn merges_existing_account_by_phone_and_fills_credentials() {
        let mut accs = vec![acct("demo-user", Some("13800000000"), "old-token")];
        let r = merge_import(&mut accs, vec![item("new-token", Some("13800000000"))]);
        assert_eq!((r.added, r.updated), (0, 1), "同手机号应识别为同一账号");
        assert_eq!(accs.len(), 1, "不应产生重复条目");
        let a = &accs[0];
        assert_eq!(a.token, "new-token");
        assert_eq!(a.refresh_token.as_deref(), Some("rt-new"));
        assert_eq!(a.expires_at, Some(123456));
        assert_eq!(a.rt_expires_at, Some(234567), "refresh token 的有效期也要落库");
        assert_eq!(a.name, "demo-user", "已有名字不应被覆盖");
    }

    /// 造一张只带 `sub` / `iat` 的 JWT（本地不验签，只用来判身份与新旧）。
    fn jwt_claims(sub: &str, iat: i64) -> String {
        use base64::Engine;
        let payload = format!(r#"{{"sub":"{sub}","iat":{iat}}}"#);
        let enc = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(payload.as_bytes());
        format!("h.{enc}.s")
    }

    #[test]
    fn masked_phone_merges_by_subject_instead_of_adding_a_duplicate() {
        // 实测场景：客户端把手机号打码成 `138****0000`，库里那条是完整号码 `13800000000`，
        // 再点一次本机导入就多出一条重复账号（一条活票、一条死票）。
        let fresh = jwt_claims("aaaaaaaa-0000", 1_700);
        let stale = jwt_claims("aaaaaaaa-0000", 900);
        let mut accs = vec![acct("demo-user", Some("138****0000"), &fresh)];

        let r = merge_import(&mut accs, vec![item(&stale, Some("13800000000"))]);

        assert_eq!((r.added, r.updated), (0, 1), "同一个 sub 必须识别成同一账号");
        assert_eq!(accs.len(), 1, "不许出现两条");
        assert_eq!(accs[0].token, fresh, "旧快照不许把活票覆盖掉");
    }

    fn jwt_with_exp_seconds(exp: i64) -> String {
        use base64::Engine;
        let payload = format!(r#"{{"exp":{exp}}}"#);
        let enc = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(payload.as_bytes());
        format!("h.{enc}.s")
    }

    #[test]
    fn import_keeps_local_expiries_only_for_the_same_refresh_token() {
        // 新来源只说了一半的事实（给了 access token、没带新 RT）：本地那条链没换，
        // 已知的有效期不该被抹成 None —— 界面会立刻把账号显示成「已失效」。
        let mut accs = vec![acct("a", Some("111"), "t1")];
        accs[0].expires_at = Some(999);
        accs[0].rt_expires_at = Some(888);
        let mut partial = item("t2", Some("111"));
        partial.expires_at = None;
        partial.rt_expires_at = None;
        partial.refresh_token = None;
        merge_import(&mut accs, vec![partial]);
        assert_eq!(accs[0].expires_at, Some(999));
        assert_eq!(accs[0].rt_expires_at, Some(888));

        // 换了新 RT 就不一样：旧链的过期时间绝不能粘在新链上（比票面早会把活链判死）
        let mut partial = item("t3", Some("111"));
        partial.rt_expires_at = None;
        partial.refresh_token = Some("rt-opaque-new".into());
        merge_import(&mut accs, vec![partial]);
        assert_eq!(accs[0].rt_expires_at, None, "新 RT 没带有效期时不许沿用旧值");

        // 新 RT 是 JWT：直接按票面 exp 落库，不看旧字段、也不信调用方给的陈旧值
        let mut partial = item("t4", Some("111"));
        partial.rt_expires_at = Some(1);
        partial.refresh_token = Some(jwt_with_exp_seconds(2_000_000_000));
        merge_import(&mut accs, vec![partial]);
        assert_eq!(accs[0].rt_expires_at, Some(2_000_000_000_000));
    }

    #[test]
    fn adds_new_account_when_phone_and_token_unknown() {
        let mut accs = vec![acct("a", Some("111"), "t1")];
        let r = merge_import(&mut accs, vec![item("t2", Some("222"))]);
        assert_eq!((r.added, r.updated), (1, 0));
        assert_eq!(accs.len(), 2);
        assert_eq!(accs[1].name, "账号-t2", "无名导入项用默认名");
    }

    #[test]
    fn empty_tokens_are_ignored() {
        let mut accs = vec![acct("a", Some("111"), "t1")];
        let r = merge_import(&mut accs, vec![item("  ", Some("111"))]);
        assert_eq!((r.added, r.updated), (0, 0));
        assert_eq!(accs.len(), 1);
    }

    #[test]
    fn drops_foreign_host_when_importing() {
        let mut accs = vec![];
        let mut it = item("t1", None);
        it.host = Some("https://www.workbuddy.ai".into());
        merge_import(&mut accs, vec![it]);
        assert_eq!(accs.len(), 1);
        assert!(accs[0].base_url.is_none(), "国际版域不应落进账号配置");
    }
}

#[tauri::command]
pub fn remove_account(app: AppHandle, id: String) -> Result<(), String> {
    let dir = data_dir(&app);
    let mut accounts = accounts::load_accounts(&dir);
    let Some(victim) = accounts.iter().find(|a| a.id == id).cloned() else {
        return Err("账号不存在".into());
    };
    // 主列表删除无论来源（本地登录 / 云端副本）都只移除本机这一份，绝不写云端待删除
    // （`deleted_keys`）。记一笔纯本机黑名单防止下一轮同步从池里拉回主列表；
    // 云端池的删除只允许走「云端账号」弹窗 `broker_delete_cloud_account`。
    accounts.retain(|a| a.id != id);
    accounts::save_accounts(&dir, &accounts).map_err(|e| e.to_string())?;
    broker::note_local_removed(&victim);
    Ok(())
}

/// 「云端账号」弹窗的数据源：**直接读云端那一池**（缓存 60 秒，`force` 强制刷新）。
///
/// 与主表的「云端副本」无关：后者是同步投影，云端池在别处刚发生的增删要等下一轮
/// 同步才会反映到主表里，而这里打开弹窗就能看见。
#[tauri::command]
pub async fn broker_cloud_snapshot(force: bool) -> Result<broker::CloudSnapshot, String> {
    broker::cloud_snapshot(force).await
}

/// 从云端池删除一条（按 key）：本机有副本就一起移除，并把 key 记进待删除，
/// 下一轮同步提交时服务端记墓碑。**不要求本机存在这条账号**。
#[tauri::command]
pub fn broker_delete_cloud_account(
    app: AppHandle,
    key: String,
) -> Result<Option<broker::CloudSnapshot>, String> {
    let key = key.trim().to_string();
    if key.is_empty() {
        return Err("缺少账号标识".into());
    }
    if !broker::bound() {
        return Err("本机未绑定凭证池".into());
    }
    if !broker::status().is_renewer {
        return Err("云端账号只允许当前续签设备在「云端账号」弹窗中删除".into());
    }
    let dir = data_dir(&app);
    let mut accounts = accounts::load_accounts(&dir);
    let before = accounts.len();
    accounts.retain(|a| !broker::matches_cloud_key(a, &key));
    if accounts.len() != before {
        accounts::save_accounts(&dir, &accounts).map_err(|e| e.to_string())?;
    }
    broker::note_deleted_key(&key);
    // 就地更新缓存：界面立刻看到它进了「已删除」，不必再打一趟云端
    broker::cache_mark_deleted(&key);
    Ok(broker::cached_snapshot())
}

/// 从「已删除」里恢复一条：优先用**云端刚读到的**墓碑重建本机账号，
/// 等下一轮同步随整池 PUT 复活。
#[tauri::command]
pub fn broker_restore_account(
    app: AppHandle,
    key: String,
) -> Result<Option<broker::CloudSnapshot>, String> {
    if !broker::status().is_renewer {
        return Err("云端账号只允许当前续签设备在「云端账号」弹窗中恢复".into());
    }
    let Some(tomb) = broker::find_cloud_tombstone(&key) else {
        return Err("这条已删除记录不在了（可能已被别的机器恢复）".into());
    };
    let dir = data_dir(&app);
    let mut accounts = accounts::load_accounts(&dir);
    if let Some(existing) = accounts
        .iter()
        .find(|a| broker::item_key_of(a).trim() == key.trim())
    {
        // 本机已经有这条（典型：账号在云端被删后，本机又登录 / 导入了同一个它）：
        // 不再报「已经在列表里」了事 —— 服务端墓碑不点名不复活，必须留一笔 revive，
        // 下一次同步才翻得开。
        let existing_id = existing.id.clone();
        broker::note_reviving(&existing_id);
        broker::cancel_pending_deletion(&key);
        broker::take_tombstone(&key);
        broker::cache_mark_revived(&key);
        return Ok(broker::cached_snapshot());
    }
    let acct = broker::account_from_item(&tomb);
    let new_id = acct.id.clone();
    accounts.push(acct);
    accounts::save_accounts(&dir, &accounts).map_err(|e| e.to_string())?;
    // 线上它还是墓碑：先登记成云端来源 + 恢复保护，再移出「已删除」。
    // 顺序不能反：保护没落盘就丢了墓碑，下一轮同步会把它当成「云端已删」再剪一次。
    broker::mark_cloud_member(&new_id);
    broker::note_reviving(&new_id);
    // 刚删又恢复：撤掉待删除，否则本轮提交照样漏掉它
    broker::cancel_pending_deletion(&key);
    broker::take_tombstone(&key);
    broker::cache_mark_revived(&key);
    Ok(broker::cached_snapshot())
}

/// 本次真的签到过的账号里，那些带回了余额读数的记录 → `(账号 id, 余额, 读数时刻)`。
///
/// 抽成纯函数是为了把「**只认本次签到的账号**」这条规则钉在单测里 —— 它是本函数
/// 唯一容易写错、且写错了不会报错的地方（见 [`record_checkin_credits`]）。
fn checkin_credit_readings(
    accounts: &[Account],
    checked: &[String],
) -> Vec<(String, f64, String)> {
    accounts
        .iter()
        .filter(|a| checked.iter().any(|id| id == &a.id))
        .filter_map(|a| {
            let rec = a.last.as_ref()?;
            // `at` 为空说明这条记录没带时刻，写进台账只会让读数无法归到某一小时
            if rec.at.is_empty() {
                return None;
            }
            let b = rec.balance?;
            Some((a.id.clone(), b, rec.at.clone()))
        })
        .collect()
}

/// 把签到顺手读到的余额写进**积分台账**（唯一来源）。
///
/// 单个签到与批量签到共用这一份 —— 否则「余额」又会多出一条各写各的路径，
/// 而那正是这次重构要消掉的东西。返回值由调用方用 [`accounts::AccountView::of`]
/// 组装：这里只管写台账，不管「发给界面长什么样」，两件事不混在一个函数里。
///
/// ⚠️ **`checked` 必须传「本次真的签到过」的账号 id**，不能图省事传全部：
/// `last` 里那条记录的时刻是**签到时刻**，而列表里其它账号的 `last` 可能很旧，
/// 把它们一起写进台账，等于拿一个旧时刻去覆盖台账里更新、更准的读数
/// （曾经就是这样：某账号 9 点签到、10 点刷新、11 点给别的账号签到时被一起重写，
/// 于是「10 点的余额」被盖上 9 点的时刻 —— 而积分简报的余额列只认「读数时刻
/// 与被固化小时同小时」的读数，那一刻钟的余额就错了）。
///
/// 签到这条路径没有逐包明细，所以只更新读数：不产生小时桶、也不碰最早过期时间
/// （它不知道包的过期时间，顺手清掉只会让接管路由的排序依据丢一次）。
fn record_checkin_credits(dir: &Path, accounts: &[Account], checked: &[String]) {
    let readings = checkin_credit_readings(accounts, checked);
    if !readings.is_empty() {
        // 落盘失败不影响签到结果：下一次任意拉取都会再写一遍
        let _ = ledger::store(dir).apply_credits(&readings);
    }
}

#[tauri::command]
pub async fn checkin_one(app: AppHandle, id: String) -> Result<accounts::AccountView, String> {
    let dir = data_dir(&app);
    sync_pool_if_bound(&dir).await;
    let mut accounts = accounts::load_accounts(&dir);
    let idx = accounts
        .iter()
        .position(|a| a.id == id)
        .ok_or("账号不存在")?;
    let settings = accounts::load_settings(&dir);
    // 临期先续签。
    // 失败不阻断：仍用旧 token 试一次，由签到结果给出明确提示
    let renewed = ensure_fresh_token(&mut accounts[idx]).await;
    if let Ok(true) = renewed {
        logs::push(
            &dir,
            logs::CAT_RENEW,
            &accounts[idx].name,
            true,
            "续签：临期自动续签完成",
        );
    }
    if let Err(e) = &renewed {
        logs::push(
            &dir,
            logs::CAT_RENEW,
            &accounts[idx].name,
            false,
            format!("续签失败：{e}"),
        );
    }
    let rec = checkin::do_checkin(&accounts[idx], &settings.default_base_url).await;
    if checkin::checkin_auth_rejected(&rec) {
        let tok = accounts[idx].token.clone();
        crate::broker::apply_token_rejections(&dir, &mut accounts, &[tok]).await;
    }
    accounts[idx].last = Some(rec.clone());
    logs::push(
        &dir,
        logs::CAT_CHECKIN,
        &accounts[idx].name,
        rec.success,
        format!("签到：{}", rec.message),
    );
    // 刚读到的余额也写进台账（与批量签到同一条路径、同一份数据来源）。
    // 只报这一个账号：其余账号的 `last` 是它们各自上一次签到留下的，此刻没有新读数
    record_checkin_credits(&dir, &accounts, std::slice::from_ref(&id));
    // 视图必须在台账写完**之后**取：签到顺手读到的余额正是从台账投影出去的
    let view = accounts::AccountView::of(accounts[idx].clone(), &dir);
    accounts::save_accounts(&dir, &accounts).map_err(|e| e.to_string())?;
    Ok(view)
}

#[tauri::command]
pub async fn checkin_all(app: AppHandle) -> Result<Vec<accounts::AccountView>, String> {
    let dir = data_dir(&app);
    let settings = accounts::load_settings(&dir);
    // 手动「全部签到」走短间隔档（manual_stagger_*）：同样打散顺序与节奏，只是等待短得多
    let results = checkin_all_inner(&app, false).await?;
    // 手动批量签到是否推送由设置决定（默认关）；且同样只在有失败时告警
    if settings.notify_enabled && settings.notify_on_manual {
        if let Some(alert) = notify::alert_message(&results) {
            let _ = notify::send(&settings.notify_webhook, &alert).await;
        }
    }
    Ok(results)
}

/// 一键刷新全部账号：**拉一次 `get-user-resource`，把结果写进唯一的数据来源（积分台账）**。
///
/// 1. **积分事实**：剩余积分 + 最早过期时间 + 逐包明细 → 全部交给台账（见 [`crate::ledger`]）。
///    账户列表的「剩余积分」列、智能接管路由、积分简报因此读的都是同一份数；
/// 2. **签到状态**：只读查询「今日是否已签到」（不打签到接口、零副作用），写入 `checked_today`。
///
/// **刻意不碰 `last`**：`last` 是「上一次真实签到」的记录，刷新不是签到，往里面写余额
/// 等于给一条旧时刻的记录塞一个新读数 —— 而那个读数本该只以台账里的时刻存在。
/// 账户列表的积分一律读台账投影（`attach_credits`），`last.balance` 只作为
/// 「签到那一刻读到多少」留给签到时间线，所以刷新这条路径不再产生第二个写点。
///
/// 不打签到接口——已签到的账号再打只会拿到 400「已签到」，看最新状态没必要绕这一圈。
/// 逐账号查询、单个失败不改原值（界面保留旧数），最后整体保存一次。
#[tauri::command]
pub async fn refresh_all(app: AppHandle) -> Result<Vec<accounts::AccountView>, String> {
    let dir = data_dir(&app);
    sync_pool_if_bound(&dir).await;
    let mut accounts = accounts::load_accounts(&dir);
    if accounts.is_empty() {
        return Ok(Vec::new());
    }
    let settings = accounts::load_settings(&dir);
    // 走统一的账号接口客户端：这条路径过去是裸 `reqwest::Client::new()`，
    // 于是同一个 `get-user-resource` 接口在「刷新」里不带 UA / x-client-platform、
    // 在「签到」里带——同一个程序对同一个接口发出两套头，比固定身份更显眼
    let client = crate::http::api_client();
    let now = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
    // 采集与记账分开：先把读数攒齐（网络在锁外），最后一次性并入内存台账。
    // 这样既不会跨 `await` 持锁，也不会出现「改到一半被别的路径那份旧副本覆盖」。
    let mut readings = Vec::with_capacity(accounts.len());
    let mut rejected_tokens: Vec<String> = Vec::new();
    for i in 0..accounts.len() {
        // 账号之间留抖动：每账号三四个请求，N 个账号零间隔打出去就是脚本形态。
        // 首个账号不等（它前面本就没有请求，也让首条结果尽快回到界面）
        if i > 0 {
            crate::http::account_gap().await;
        }
        // 凭证临期的先续签，避免拿着过期 token 把「没积分」误判成「查不到」。
        let _ = ensure_fresh_token(&mut accounts[i]).await;
        let host = account_host(&accounts[i]);
        // 1) 资源视图：剩余积分 + 最早过期时间 + 逐包明细 —— 一次拉取，全部进台账。
        //    读到积分会清除本机死标（`apply_liveness`）；401 先收集，循环后统一跟云端票
        //    核对一致才标死，避免旧票 401 误杀账号。
        let view = checkin::fetch_resource_view(&client, &host, &accounts[i].token).await;
        checkin::apply_liveness(&mut accounts[i], &view);
        if view.auth_rejected {
            rejected_tokens.push(accounts[i].token.clone());
        }
        readings.push(ledger::Reading {
            id: accounts[i].id.clone(),
            packages: view.packages,
            credits: view.credits,
            expiry_ms: view.earliest_expiry_ms,
        });
        // 2) 签到状态：只读查询今日是否已签（持久化 checked_today）
        let checked = checkin::query_checked_today(&accounts[i], &settings.default_base_url).await;
        accounts[i].checked_today = checked;
    }
    // 台账落盘失败不影响刷新结果（它只是统计，丢了下次采样会重新累积）
    if let Err(e) = ledger::store(&dir).apply(&readings, &now, ledger::Mode::Normal) {
        crate::logs::push(
            &dir,
            crate::logs::CAT_SYSTEM,
            "系统",
            false,
            format!("积分台账落盘失败：{e}"),
        );
    }
    // 401 判死统一先与云端票对比：一致才写进本地死亡标志（并上报云端），随下面统一落盘
    crate::broker::apply_token_rejections(&dir, &mut accounts, &rejected_tokens).await;
    // 积分读数从刚写好的台账配上账号一起返回（界面口径与台账同源）；
    // 落盘只写账号本身 —— 积分是台账的投影，不进 accounts.json
    let views = accounts::view_accounts(accounts.clone(), &dir);
    accounts::save_accounts(&dir, &accounts).map_err(|e| e.to_string())?;
    Ok(views)
}

/// 刷新**单个账号**的积分读数：拉一次 `get-user-resource`，结果进台账并返回该账号视图。
///
/// 专门为「资源包列表」弹窗的刷新按钮准备：弹窗只关心这一个账号的逐包明细，
/// 走 [`refresh_all`] 会把全部账号挨个打一遍接口（还带账号间抖动等待），
/// 为一个账号等一轮既慢又把风控面摊宽。口径与 `refresh_all` 完全一致：
/// 读数交台账（唯一数据来源）、返回值是台账投影，界面 `seedCredits` 并进去即可。
#[tauri::command]
pub async fn refresh_account_credits(
    app: AppHandle,
    id: String,
) -> Result<accounts::AccountView, String> {
    let dir = data_dir(&app);
    sync_pool_if_bound(&dir).await;
    let mut accounts = accounts::load_accounts(&dir);
    let i = accounts
        .iter()
        .position(|a| a.id == id)
        .ok_or_else(|| format!("账号 {id} 不存在"))?;
    // 临期先续签，避免拿着过期 token 把「没积分」误判成「查不到」
    let _ = ensure_fresh_token(&mut accounts[i]).await;
    let client = crate::http::api_client();
    let host = account_host(&accounts[i]);
    let view = checkin::fetch_resource_view(&client, &host, &accounts[i].token).await;
    // 读到积分 → 清除死标；401 → 先与云端票核对一致再标死（只改内存，随下面统一落盘）
    let rejected_tokens = if view.auth_rejected {
        vec![accounts[i].token.clone()]
    } else {
        Vec::new()
    };
    checkin::apply_liveness(&mut accounts[i], &view);
    crate::broker::apply_token_rejections(&dir, &mut accounts, &rejected_tokens).await;
    let now = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let reading = ledger::Reading {
        id: accounts[i].id.clone(),
        packages: view.packages,
        credits: view.credits,
        expiry_ms: view.earliest_expiry_ms,
    };
    // 台账落盘失败不影响返回值（它只是统计，丢了下次采样会重新累积）
    if let Err(e) = ledger::store(&dir).apply(std::slice::from_ref(&reading), &now, ledger::Mode::Normal) {
        crate::logs::push(
            &dir,
            crate::logs::CAT_SYSTEM,
            "系统",
            false,
            format!("积分台账落盘失败：{e}"),
        );
    }
    let views = accounts::view_accounts(vec![accounts[i].clone()], &dir);
    accounts::save_accounts(&dir, &accounts).map_err(|e| e.to_string())?;
    Ok(views.into_iter().next().expect("one account in, one view out"))
}

/// 「全部签到」的实际实现：逐账号签到、逐条落库，最后整体保存。
///
/// 抽成独立函数是因为定时调度（`scheduler`）与手动命令共用同一套逻辑——
/// 后台线程走不了 Tauri 的 invoke，只能直接调它。
///
/// `scheduled` 决定用哪一档「风控节奏」（见 [`gap_seconds`]）：
/// - `true`：定时/自动触发，两次请求之间随机歇 `stagger_max_seconds` 以内（默认 45s 档）；
/// - `false`：用户主动点（含启动即签到），走 `manual_stagger_max_seconds`（默认 8s 档）——
///   一样要等，只是等得短，避免手动路径成为全程唯一的瞬时连发入口。
///
/// 访问顺序由 [`visit_order`] 决定：默认打乱。**落盘与返回值仍按原顺序**，
/// 所以列表不会因为打乱而跳来跳去。
pub(crate) async fn checkin_all_inner(
    app: &AppHandle,
    scheduled: bool,
) -> Result<Vec<accounts::AccountView>, String> {
    let dir = data_dir(app);
    sync_pool_if_bound(&dir).await;
    let mut accounts = accounts::load_accounts(&dir);
    if accounts.is_empty() {
        return Ok(Vec::new());
    }
    let settings = accounts::load_settings(&dir);
    let order = visit_order(accounts.len(), settings.shuffle_checkin_order);
    let mut rejected_tokens: Vec<String> = Vec::new();
    for (step, &i) in order.iter().enumerate() {
        if let Some(secs) = gap_seconds(&settings, scheduled, step) {
            tokio::time::sleep(std::time::Duration::from_secs(secs as u64)).await;
        }
        // 临期先续签：失败了也不阻断，仍用旧 token 试一次，由签到结果给出明确提示
        let renewed = ensure_fresh_token(&mut accounts[i]).await;
        if let Ok(true) = renewed {
            logs::push(
                &dir,
                logs::CAT_RENEW,
                &accounts[i].name,
                true,
                "续签：临期自动续签完成",
            );
        }
        if let Err(e) = &renewed {
            logs::push(
                &dir,
                logs::CAT_RENEW,
                &accounts[i].name,
                false,
                format!("续签失败：{e}"),
            );
        }
        let rec = checkin::do_checkin(&accounts[i], &settings.default_base_url).await;
        if checkin::checkin_auth_rejected(&rec) {
            rejected_tokens.push(accounts[i].token.clone());
        }
        accounts[i].last = Some(rec.clone());
        logs::push(
            &dir,
            logs::CAT_CHECKIN,
            &accounts[i].name,
            rec.success,
            format!("签到：{}", rec.message),
        );
    }
    // 签到顺手把刚读到的余额写进台账 —— 那是「积分事实」的唯一来源，
    // 账户管理与积分简报都读它，所以这里不用、也不许另存一份。
    // 本次每个账号都真的签到过（`visit_order` 是 `0..n` 的一个排列），所以整批都算新读数。
    let checked: Vec<String> = accounts.iter().map(|a| a.id.clone()).collect();
    record_checkin_credits(&dir, &accounts, &checked);
    // 签到遇 401 的票统一走「本地票与云端票核对一致才标死」，随下面一起落盘
    crate::broker::apply_token_rejections(&dir, &mut accounts, &rejected_tokens).await;
    // 视图在台账写完**之后**取，才能带上刚读到的余额；落盘仍只写账号本身
    let views = accounts::view_accounts(accounts.clone(), &dir);
    accounts::save_accounts(&dir, &accounts).map_err(|e| e.to_string())?;
    Ok(views)
}

// ── 凭证管家：四个命令都是**池级**的，都不带账号 id ────────────────────────
//
// 一池一个 uuid，闸也按池给 —— 所以这里的动作作用范围是「整台机器」，
// 而不是「某个账号」。界面上也因此没有逐个账号的开关。

/// 把本机这一批账号整体上传：管家颁发一串 uuid 并当场绑定。
///
/// 返回的 uuid 是**唯一要展示给用户复制**的东西（另一台机器靠它接上同一池）。
#[tauri::command]
pub async fn broker_upload(app: AppHandle) -> Result<broker::PoolOp, String> {
    broker::upload(&data_dir(&app)).await
}

/// 绑定别处复制过来的 uuid。绑定后立刻整池同步一轮，把本地独有的账号也推上去。
#[tauri::command]
pub async fn broker_link(app: AppHandle, uuid: String) -> Result<broker::PoolOp, String> {
    broker::link(&data_dir(&app), &uuid).await
}

/// 解绑：摘掉本地 uuid，**云端那一池保留**；本机移除与云端重复的凭证，只留本机独有的。
/// 拿不到云端那一池时返回 Err 且保留本地绑定 —— 见 `broker::unbind` 的注释。
#[tauri::command]
pub async fn broker_unbind() -> Result<broker::BrokerStatus, String> {
    broker::unbind().await
}

/// 只读状态：绑没绑、uuid、云端版本、上次同步时刻、上次错误、本机是不是续签设备。
/// 无副作用。
#[tauri::command]
pub fn broker_state() -> broker::BrokerStatus {
    broker::status()
}

/// 把本机设为这一池的续签设备（云端账号只由它续签）。
#[tauri::command]
pub async fn broker_claim_renewer() -> Result<broker::BrokerStatus, String> {
    broker::claim_renewer().await
}

/// 取消本机续签设备身份。10 秒内没有新设备认领，本机自动恢复（见 `broker::release_renewer`）。
#[tauri::command]
pub async fn broker_release_renewer() -> Result<broker::BrokerStatus, String> {
    broker::release_renewer().await
}

/// 手动跑一轮**双向**整池同步：云端新票 / 新账号拉到本机，本机新票 / 新账号回写云端
/// （`broker::sync` 的 `force = true` 通道，绕过两分钟节流）。
///
/// 为什么要这个按钮：自动那轮只在**抢到闸**时跑，而闸可能长时间在别的机器手里
/// —— 本机刚重新登录拿到新票却推不上去，别的机器就一直领过期票，反之亦然。
/// 未绑定直接报错：用户点了就是想知道为什么没动，这里没有「静默跳过」的余地。
#[tauri::command]
pub async fn broker_sync_now(app: AppHandle) -> Result<broker::SyncReport, String> {
    let dir = data_dir(&app);
    if !broker::bound() {
        return Err("本机未绑定云端凭证池 —— 先「上传本机账号」或「绑定云端凭证池」".into());
    }
    let report = broker::sync(&dir, true).await?;
    crate::logs::push(
        &dir,
        crate::logs::CAT_SYSTEM,
        "系统",
        report.failed == 0,
        format!("手动整池同步：{}", report.message),
    );
    Ok(report)
}

/// 首选通道：直接读本机 WorkBuddy 写在磁盘上的登录信息文件（auth/*.info）。
///
/// 不需要应用处于运行状态、不需要调试端口，且一次就能拿到 token + 昵称 + 手机号。
///
/// 新版客户端把这些字段加密了（`$wbEncrypted`，算法与密钥来源见 [`crate::atrest`]）。
/// 密钥来自客户端**正在运行的进程**，所以客户端没起来、或版本换了密钥而我们没扫到时，
/// 这里会明确报出来 —— 否则用户只会看到「本机没有账号」，然后以为是自己没登录。
#[tauri::command]
pub fn discover_local_accounts() -> Result<Vec<LocalAccount>, String> {
    let scan = auth_file::scan_local_accounts();
    if scan.accounts.is_empty() && !scan.locked.is_empty() {
        return Err(format!(
            "本机登录信息已被 WorkBuddy 客户端加密（{} 个文件），当前取不到解密密钥。\
             请先启动一次 WorkBuddy 桌面端再试，或改用「登录新账号」。",
            scan.locked.len()
        ));
    }
    // 当前登录文件在盘上却没用上：能导的只有历史快照，而那些票早已失效。
    // 必须在这里拦住 —— 否则用户会看到「导入成功」，然后对着死票反复签到失败。
    if scan.stale_only {
        return Err(
            "只能找到 WorkBuddy 的历史登录快照，当前登录的凭证这次没能读取。\
             快照里的 token 已失效，导入也无法签到。请确认 WorkBuddy 桌面端处于已登录状态\
             后重试，或改用「登录新账号」。"
                .to_string(),
        );
    }
    Ok(scan.accounts)
}

/// 「无感登录」第一步：申请 state + 授权链接（不重启应用、不打断当前 WorkBuddy）。
///
/// `host` 省略时默认国内版 `https://www.workbuddy.cn`；国际版已不再支持。
#[tauri::command]
pub async fn oauth_start(host: Option<String>) -> Result<oauth::OAuthStart, String> {
    oauth::start(host).await
}

/// 「无感登录」第二步：轮询一次授权结果。
///
/// 返回 `done=false` 表示用户还没完成授权（继续轮询即可，**不是错误**）；
/// `done=true` 且带 `token` 表示授权完成，`nickname` / `phone` / `uid` 一并带回。
#[tauri::command]
pub async fn oauth_poll(login_id: String) -> Result<oauth::OAuthPoll, String> {
    oauth::poll(&login_id).await
}

/// 在系统默认浏览器打开链接（用于打开无感登录的授权页）
#[tauri::command]
pub fn open_external(url: String) -> Result<(), String> {
    oauth::open_in_browser(&url)
}

/// 接管前预检 macOS「App 管理」写权限（无损探测，不写不改客户端文件；非 macOS 恒放行）。
#[tauri::command]
pub fn check_takeover_permission() -> crate::client_patch::AppPermissionStatus {
    crate::client_patch::app_permission_status()
}

/// 直达 macOS「App 管理」授权面板（深链写死，不经过 `open_external` 白名单放宽）。
/// 写 `WorkBuddy.app` 内的 harness 产物受该权限管辖，被拒时前端可直接引导用户打开。
#[tauri::command]
pub fn open_app_management() -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        const PANE: &str = "x-apple.systempreferences:com.apple.settings.PrivacySecurity.extension?Privacy_AppBundles";
        let status = std::process::Command::new("open")
            .arg(PANE)
            .status()
            .map_err(|e| format!("打开 App 管理设置失败：{e}"))?;
        if status.success() {
            Ok(())
        } else {
            Err(format!("打开 App 管理设置失败（状态 {status}）"))
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        Err("「App 管理」是 macOS 专有的授权项，当前系统不需要这一步。".to_string())
    }
}

#[tauri::command]
pub fn get_settings(app: AppHandle) -> Result<Settings, String> {
    Ok(accounts::load_settings(&data_dir(&app)))
}

/// Windows 上 WorkBuddy 的进程映像名（主进程与 Chromium 子进程同名）
#[cfg(target_os = "windows")]
const WORKBUDDY_IMAGE: &str = "WorkBuddy-app.exe";

#[cfg(not(target_os = "windows"))]
const WORKBUDDY_MAIN_PATTERN: &str = "^/Applications/WorkBuddy.app/Contents/MacOS/Electron$";
#[cfg(not(target_os = "windows"))]
const WORKBUDDY_CORE_PATTERN: &str = "^/Applications/WorkBuddy.app/Contents/MacOS/Electron($| )";

/// 长驻 CLI host（对话真正跑在它里面）：argv 里带着 WorkBuddy 内置 CLI 的路径。
///
/// # 为什么必须单独杀它
///
/// 它是 Electron 桌面端 spawn 的独立 node 进程，**桌面端退出后会被孤儿化并继续存活**，
/// 而它进程环境里的 `CODEBUDDY_BASE_URL` 是 spawn 那一刻定死的：
/// - 接管开启期间启动的 host，在关闭接管后仍把请求发向已死的本地端口 →「服务异常」；
/// - 接管关闭期间启动的 host，在开启接管并重启桌面端后依然直连上游 →「感觉没走代理」。
/// 两者都只有把 host 进程杀掉、让桌面端重新 spawn 才能纠正。
#[cfg(not(target_os = "windows"))]
const WORKBUDDY_CLI_HOST_PATTERN: &str =
    "/Applications/WorkBuddy\\.app/Contents/Resources/app\\.asar\\.unpacked/cli/";

/// Windows 上 tasklist / taskkill / powershell 都是控制台程序，GUI 进程直接 spawn
/// 会闪黑框 —— 辅助进程一律从这里构造。安装位置发现（`install.rs`）也用它。
#[cfg(target_os = "windows")]
pub(crate) fn hidden(program: impl AsRef<std::ffi::OsStr>) -> std::process::Command {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut c = std::process::Command::new(program);
    c.creation_flags(CREATE_NO_WINDOW);
    c
}

#[cfg(not(target_os = "windows"))]
fn process_pids(pattern: &str) -> Vec<u32> {
    let me = std::process::id();
    std::process::Command::new("pgrep")
        .args(["-f", pattern])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .filter_map(|l| l.trim().parse().ok())
                .filter(|pid| *pid != me)
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(not(target_os = "windows"))]
fn process_matches(pattern: &str) -> bool {
    !process_pids(pattern).is_empty()
}

/// 客户端在不在跑。两个平台的判据都只认「主进程」这一层：
/// Windows 按映像名（Chromium 子进程同名，一并算进「在跑」），macOS 按 bundle 路径。
#[cfg(target_os = "windows")]
fn workbuddy_running() -> bool {
    hidden("tasklist")
        .args(["/FI", "IMAGENAME eq WorkBuddy-app.exe", "/NH", "/FO", "CSV"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).contains(WORKBUDDY_IMAGE))
        .unwrap_or(false)
}

#[cfg(not(target_os = "windows"))]
fn workbuddy_running() -> bool {
    process_matches(WORKBUDDY_MAIN_PATTERN)
}

/// 等到给定多组 pattern 的匹配进程全部消失；超时返回 false
#[cfg(not(target_os = "windows"))]
fn wait_processes_gone(patterns: &[&str], deadline: std::time::Instant) -> bool {
    loop {
        let left: usize = patterns.iter().map(|p| process_pids(p).len()).sum();
        if left == 0 {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// 向匹配进程发送信号（`sig` 为空串表示默认 SIGTERM）；已自行退出的进程报错忽略。
#[cfg(not(target_os = "windows"))]
fn signal_processes(patterns: &[&str], sig: &str) {
    let mut pids: Vec<u32> = patterns.iter().flat_map(|p| process_pids(p)).collect();
    pids.sort_unstable();
    pids.dedup();
    if pids.is_empty() {
        return;
    }
    let mut cmd = std::process::Command::new("kill");
    if !sig.is_empty() {
        cmd.arg(sig);
    }
    let args: Vec<String> = pids.iter().map(|p| p.to_string()).collect();
    let _ = cmd
        .args(&args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

#[cfg(target_os = "windows")]
fn quit_workbuddy_and_wait() -> Result<usize, String> {
    // 退出前先把「真实 exe 装在哪」抓下来 —— 重开时不再依赖写死的安装路径
    // （别人的机器上客户端可能不在 %LOCALAPPDATA%\Programs\WorkBuddy）。
    crate::install::capture_running_exe();
    // 长驻 CLI host 扫描（PowerShell CIM，约 1s）与结束主进程互不依赖：并行跑，
    // 把这段耗时重叠掉，不必等主进程退完才开始扫。
    let cli_scan = std::thread::spawn(kill_wb_cli_hosts);
    // **不加 /t**（与 trae 的实测定论一致）：Chromium 的 helper 收不到关闭消息，
    // /t 会让 taskkill 卡在「一个或多个子进程仍在运行」上，反而一个都退不掉。
    let out = hidden("taskkill")
        .args(["/F", "/IM", WORKBUDDY_IMAGE])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .output()
        .map_err(|e| format!("调用 taskkill 失败：{e}"))?;
    // 退出码非 0 也可能是「本来就没在跑」：以进程表为准再判一次
    if !out.status.success() && workbuddy_running() {
        return Err(format!(
            "系统拒绝了结束 WorkBuddy 的请求（taskkill 退出码 {:?}）",
            out.status.code()
        ));
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while workbuddy_running() {
        if std::time::Instant::now() >= deadline {
            return Err("等待 WorkBuddy 退出超时；接管状态未改变。".into());
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    // 桌面端已退出，但长驻 CLI host（旧版客户端）会被孤儿化继续存活——必须显式收割，
    // 否则它带着旧的环境变量继续服务对话，接管开关对它永远不生效。
    Ok(cli_scan.join().unwrap_or(0))
}

/// 杀掉命令行里带客户端安装根 `cli/` 的 node 进程（旧版的长驻 CLI host）。
/// 只认 node.exe 且排除 `resources\extensions\`（那些是常驻扩展服务，不是对话 host）。
#[cfg(target_os = "windows")]
fn kill_wb_cli_hosts() -> usize {
    // 先花几十毫秒问一次 tasklist：没有 node.exe 就完全不必启动 PowerShell
    let has_node = hidden("tasklist")
        .args(["/FI", "IMAGENAME eq node.exe", "/NH", "/FO", "CSV"])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).to_ascii_lowercase().contains("node.exe"))
        .unwrap_or(true);
    if !has_node {
        return 0;
    }
    let script = "Get-CimInstance Win32_Process | Where-Object { $_.Name -eq 'node.exe' -and $_.CommandLine -like '*app.asar.unpacked*cli*' -and $_.CommandLine -notlike '*\\\\resources\\\\extensions\\\\*' } | ForEach-Object { $_.ProcessId }";
    let Ok(out) = hidden("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
    else {
        return 0;
    };
    let pids: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .filter(|s| s.chars().all(|c| c.is_ascii_digit()))
        .map(str::to_string)
        .collect();
    if pids.is_empty() {
        return 0;
    }
    let mut cmd = hidden("taskkill");
    cmd.arg("/F");
    for pid in &pids {
        cmd.args(["/PID", pid]);
    }
    let _ = cmd
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output();
    pids.len()
}

/// macOS 重启客户端必须走信号而非 AppleScript 优雅退出（2026-12-30 实测定型）：
///
/// 旧实现 `osascript -e 'tell application "WorkBuddy" to quit'` 在本机实测稳定 15s 超时：
/// - WorkBuddy 的 `onBeforeQuit` 会 `e.preventDefault()`，并依次弹「活动任务退出确认」
///   （`promptActiveTasksQuitConfirmation`）与「文档预览退出确认」弹窗，用户不点确认
///   进程一步不退；SIGTERM 虽也会触发 `before-quit`，但 3 秒宽限后会被 SIGKILL 兜住。
/// - `osascript` 用 `.output()` 同步等回复，一旦撞上 TCC「自动化控制」授权弹窗或上游
///   卡死，最坏阻塞到 AppleEvent 默认超时（60s），超过外层 15s 等待窗口。
/// - 桌面端退出后 daemon / sidecar 未必同步退出，单独留 15s 干等也会误报超时。
///
/// 用户在前端确认框里已同意「重启会关闭客户端、请先保存未提交输入」。这里统一对
/// 主进程/sidecar/daemon（`WORKBUDDY_CORE_PATTERN`）与长驻 CLI host 一起**直接 SIGKILL**：
/// 桌面端的 `before-quit` 会 `preventDefault()`，SIGTERM 的 3 秒宽限必然等满
/// （2026-12-31 实测），与 trae「一律强杀」口径对齐，省掉这 3 秒。
/// 再等 5 秒确认消失（`pgrep` 自动排除僵尸）。
/// 返回值仍是「终止的长驻 CLI host 数」，供接管日志原样引用。
#[cfg(not(target_os = "windows"))]
fn quit_workbuddy_and_wait() -> Result<usize, String> {
    const PATTERNS: &[&str] = &[WORKBUDDY_CORE_PATTERN, WORKBUDDY_CLI_HOST_PATTERN];
    let hosts_killed = process_pids(WORKBUDDY_CLI_HOST_PATTERN).len();

    signal_processes(PATTERNS, "-9");
    if wait_processes_gone(PATTERNS, std::time::Instant::now() + std::time::Duration::from_secs(5)) {
        return Ok(hosts_killed);
    }

    let mut remaining: Vec<u32> = PATTERNS.iter().flat_map(|p| process_pids(p)).collect();
    remaining.sort_unstable();
    remaining.dedup();
    let ids: Vec<String> = remaining.iter().map(u32::to_string).collect();
    Err(format!(
        "强制结束后 WorkBuddy 仍有进程未退出（PID {}），接管状态未改变。",
        ids.join(", ")
    ))
}

/// 客户端启动器与安装根的发现已统一收进 [`crate::install`] —— 重启客户端
/// （这里）与客户端地址解析层（`client_patch.rs`）共用同一套探测，避免两个
/// 消费方各自硬编码、在非常规安装位置的机器上各坏一处（2026-12-08 实测）。
#[cfg(target_os = "windows")]
fn open_workbuddy() -> Result<(), String> {
    let launcher = crate::install::find_launcher()?;
    // 只 spawn 不 wait：wait 会阻塞到客户端自己退出
    hidden(launcher)
        .spawn()
        .map_err(|e| format!("启动 WorkBuddy 失败：{e}"))?;
    Ok(())
}

#[cfg(not(target_os = "windows"))]
fn open_workbuddy() -> Result<(), String> {
    // 优先按显式 bundle 路径拉起，避免机器上有同名副本时 `open -a` 拉错；
    // 非默认安装位置再退回 LaunchServices 按 bundle id 解析。
    let bundle = std::path::Path::new("/Applications/WorkBuddy.app");
    let mut cmd = std::process::Command::new("open");
    if bundle.is_dir() {
        cmd.arg(bundle.as_os_str());
    } else {
        cmd.args(["-b", "com.tencent.workbuddy.mac"]);
    }
    let status = cmd.status().map_err(|e| format!("启动 WorkBuddy 失败：{e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("启动 WorkBuddy 失败（状态 {status}）"))
    }
}

fn normalize_settings(mut settings: Settings) -> Result<Settings, String> {
    settings.schedule_time = accounts::normalize_time(&settings.schedule_time)
        .ok_or_else(|| "定时签到时刻格式应为 HH:MM（例如 09:07）".to_string())?;
    settings.notify_webhook = settings.notify_webhook.trim().to_string();
    // 风控间隔上限：钳制到合理区间，防手滑填 0（退化成无间隔）或填超大值
    settings.stagger_max_seconds = settings.stagger_max_seconds.clamp(2, 600);
    settings.manual_stagger_max_seconds = settings.manual_stagger_max_seconds.clamp(2, 600);
    // 定时签到的随机窗口：0 = 关闭随机，上限 12 小时（再宽就会把签到推到半夜）
    settings.schedule_window_minutes = settings.schedule_window_minutes.min(720);
    // 扣费备选账号：去空格、去空项、去重，保持原有顺序（多选池；空 = 全部可用）
    let mut seen = std::collections::HashSet::new();
    settings.billing_account_ids = settings
        .billing_account_ids
        .iter()
        .map(|id| id.trim().to_string())
        .filter(|id| !id.is_empty() && seen.insert(id.clone()))
        .collect();
    if settings.notify_enabled && settings.notify_webhook.is_empty() {
        return Err("已开启签到通知，请填写 webhook 地址".into());
    }
    if settings.proxy_enabled && settings.proxy_port == 0 {
        return Err("反代端口不能为 0".into());
    }
    Ok(settings)
}

/// 回滚写盘的结果 → 追加在错误文案后面的一句话（成功时为空串）。
///
/// 为什么单列：两处「开启/切换接管失败」的报错都承诺了「已回滚」，而回滚本身
/// 也可能写不进去（磁盘满、权限、正被另一处保存占用）。吞掉它（旧写法 `let _ =`）
/// 就等于对用户说了一件没发生的事 —— 留下的状态正是这个项目最怕的那种：
/// 开关显示已开启、磁盘上却没有端点，之后每次保存都要跟这个假象搏斗。
fn rollback_note(result: std::io::Result<()>) -> String {
    match result {
        Ok(()) => String::new(),
        Err(e) => format!(
            "（注意：设置并没有真的回滚成功，开关可能与磁盘不一致，请重试一次。原因：{e}）"
        ),
    }
}

/// 客户端地址解析层（`client_patch`）是否已按目标端口落定。
///
/// Windows 与 macOS 都会跑 `ClientPatcher::sync`：只有目标 chunk 真的确认处于
/// 目标端口的补丁态（`Patched` 或已是补丁态的 `Already`）才会 `mark_applied(port)`；
/// 打不上（版本不兼容 / macOS 缺「App 管理」权限）就不就绪，`wait_for_takeover`
/// 如实超时回滚 —— 不再靠「开关全绿但流量不走代理」的假成功。
fn client_patch_ready(port: u16) -> bool {
    crate::client_patch::applied_port() == port
}

fn wait_for_takeover(home: &std::path::Path, dir: &std::path::Path, port: u16) -> bool {
    // 客户端层已提到最前面（见 proxy::spawn），正常 1 秒内就绪；留 15 秒只兜
    // 企业杀软/DLP 把一次文件读写拖到数秒的机器。超时才回滚。
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    loop {
        let status = crate::stealth::status(home, dir);
        // 端点写入比客户端补丁早：只等前者时，换端口后重启的客户端可能读到上一个
        // 端口的地址。两条都就绪才算接管可用。
        if status.installed
            && status.alive
            && status.port == port
            && client_patch_ready(port)
        {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// 拓扑变更（开启/关闭/换端口）全局串行锁：前端开关、托盘、`net_restore`、退出清理
/// 都可能调用 `apply_settings_inner`，并发进入会互相覆盖 settings、交错重启 WorkBuddy。
static TOPOLOGY_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub(crate) fn apply_settings_inner(app: &AppHandle, settings: Settings) -> Result<Settings, String> {
    let _topo_guard = TOPOLOGY_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let dir = data_dir(app);
    let home = dirs::home_dir().ok_or_else(|| "无法定位家目录".to_string())?;
    let old = accounts::load_settings(&dir);
    let next = normalize_settings(settings)?;
    let topology_changed = old.proxy_enabled != next.proxy_enabled
        || (old.proxy_enabled && next.proxy_enabled && old.proxy_port != next.proxy_port);
    if !topology_changed {
        accounts::save_settings(&dir, &next).map_err(|e| e.to_string())?;
        return Ok(next);
    }

    let was_running = workbuddy_running();
    match (old.proxy_enabled, next.proxy_enabled) {
        (false, true) => {
            // 事前硬拦截：无「App 管理」权限时不写设置、不装补丁、不重启 WorkBuddy，
            // 直接返回带稳定前缀的错误让前端弹引导弹窗（托盘等非界面入口同样受约束）。
            let perm = crate::client_patch::app_permission_status();
            if perm.required && !perm.granted {
                return Err(crate::client_patch::permission_denied_error(&perm.detail));
            }
            accounts::save_settings(&dir, &next).map_err(|e| e.to_string())?;
            // 退出客户端 与 「等反代/端点/客户端补丁就绪」互不依赖：并行执行，
            // 把退出等待（Windows 约 0.5s、macOS 强杀约 0.3s）与就绪等待重叠掉。
            let quit = was_running.then(|| std::thread::spawn(quit_workbuddy_and_wait));
            let ready = wait_for_takeover(&home, &dir, next.proxy_port);
            let quit_res = quit.map(|h| {
                h.join()
                    .unwrap_or_else(|_| Err("退出 WorkBuddy 的线程异常终止".to_string()))
            });
            if !ready {
                // ⚠️ 回滚是一条要报告的路径（修 4）：下面那句「已回滚」是**承诺**，
                // 回滚写盘失败时磁盘上留着的还是「已开启」那一版 —— 开关与事实长期相反，
                // 而用户以为已经退回原样。所以这句文案必须跟着事实变。
                let rb = rollback_note(accounts::save_settings(&dir, &old));
                let _ = crate::stealth::uninstall(&home, &dir);
                // 端口没真正接管成功，客户端也不能留在「指向反代」的形态
                crate::proxy::restore_client_patch(&dir);
                // 并行退出可能已经把客户端关掉了：失败回滚后要把它拉回来
                if was_running {
                    let _ = open_workbuddy();
                }
                return Err(format!(
                    "接管未能在限定时间内就绪（监听 127.0.0.1:{} / 端点写入 / 客户端补丁任一层未完成），\
                     请检查端口是否被占用或被安全软件拦截。{rb}",
                    next.proxy_port
                ));
            }
            let hosts_killed = match quit_res {
                Some(Ok(n)) => n,
                Some(Err(e)) => {
                    // 客户端没退干净：接管状态回滚，避免开关与事实相反
                    let rb = rollback_note(accounts::save_settings(&dir, &old));
                    let _ = crate::stealth::uninstall(&home, &dir);
                    crate::proxy::restore_client_patch(&dir);
                    return Err(format!("{e}{rb}"));
                }
                None => 0,
            };
            if was_running {
                open_workbuddy()?;
                crate::stealth::journal_append(
                    &dir,
                    "restart_workbuddy",
                    &format!(
                        "WorkBuddy 已重启；长驻 CLI host 终止 {hosts_killed} 个（重生后按当前接管状态取端点）"
                    ),
                );
            }
        }
        (true, false) => {
            // 顺序是不变量（2026-12-30「关了接管/接管后无网络」事故）：
            // 1) 先把 `proxy_enabled=false` 落盘 —— watcher 每次事件都读它，监督线程
            //    每 500ms 轮询它，落盘后它们才会停止把配置/补丁写回反代地址。
            // 2) 等监督线程跑完它那一轮 disabled 清理并 `mark_cleared()`（APPLIED_PORT
            //    在 false 期间单向归零，绝不会再被置非 0），杜绝 restore 与 sync 交错
            //    （事故现场曾出现 3ms 内「已还原 → 已接管 → 已还原」）。
            // 3) 兜底清理全部配置层后，退出并重启 WorkBuddy。绝不在补丁未还原、
            //    8787 监听正在撤除的窗口里拉起 WorkBuddy —— 否则客户端缓存了回环地址，
            //    反代一停，发消息全部打到死端口（报「无网络」）。
            accounts::save_settings(&dir, &next).map_err(|e| e.to_string())?;
            crate::stealth::uninstall(&home, &dir)?;
            let settle_deadline = std::time::Instant::now() + std::time::Duration::from_secs(6);
            while crate::client_patch::applied_port() != 0
                && std::time::Instant::now() < settle_deadline
            {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            crate::proxy::restore_client_patch(&dir);
            if was_running {
                if let Err(e) = quit_workbuddy_and_wait() {
                    let rb = rollback_note(accounts::save_settings(&dir, &old));
                    let _ = crate::stealth::install(&home, &dir, old.proxy_port);
                    let _ = open_workbuddy();
                    let _ = wait_for_takeover(&home, &dir, old.proxy_port);
                    return Err(format!("{e}（已尝试回滚原接管状态）{rb}"));
                }
                open_workbuddy()?;
                crate::stealth::journal_append(
                    &dir,
                    "restart_workbuddy",
                    "WorkBuddy 已重启；关闭后对话恢复直连（端点与地址补丁均已还原落定）",
                );
            }
        }
        (true, true) => {
            let note = was_running.then_some("已重启 WorkBuddy 切换端口并清除长驻 CLI host 环境");
            crate::stealth::uninstall_with_note(&home, &dir, note)?;
            if was_running {
                if let Err(e) = quit_workbuddy_and_wait() {
                    let _ = crate::stealth::install(&home, &dir, old.proxy_port);
                    return Err(e);
                }
            }
            accounts::save_settings(&dir, &next).map_err(|e| e.to_string())?;
            if !wait_for_takeover(&home, &dir, next.proxy_port) {
                let rb = rollback_note(accounts::save_settings(&dir, &old));
                let _ = wait_for_takeover(&home, &dir, old.proxy_port);
                if was_running {
                    let _ = open_workbuddy();
                }
                return Err(format!(
                    "无法切换到端口 {}，已回滚原端口。{rb}",
                    next.proxy_port
                ));
            }
            if was_running {
                open_workbuddy()?;
            }
        }
        (false, false) => unreachable!(),
    }
    Ok(next)
}

/// 同步命令会占住主线程（期间界面冻结）：改 async 在后台线程跑，
/// 重启 WorkBuddy 期间界面仍能刷新并显示「正在重启…」。
#[tauri::command(async)]
pub fn apply_settings(app: AppHandle, settings: Settings) -> Result<Settings, String> {
    apply_settings_inner(&app, settings)
}

#[tauri::command]
pub fn save_settings(app: AppHandle, settings: Settings) -> Result<Settings, String> {
    let dir = data_dir(&app);
    let current = accounts::load_settings(&dir);
    let settings = normalize_settings(settings)?;
    if current.proxy_enabled != settings.proxy_enabled
        || (current.proxy_enabled && current.proxy_port != settings.proxy_port)
    {
        return Err("接管启停或换端口必须使用安全切换流程。".into());
    }
    accounts::save_settings(&dir, &settings).map_err(|e| e.to_string())?;
    Ok(settings)
}

/// 「关闭 WorkBuddy 安全钩子」的安全切换流程。
///
/// 顺序与接管开关同理但更严：**先退出客户端，再动它的配置文件**。客户端握着
/// settings.json 的内存副本会随时整份写回，运行中写等于白写（和进程外的
/// credit_ledger.json 被盖回是同一类竞争）；而新 env 只有重启后的 daemon / CLI host
/// 才能拿到——退出 + 改 + 重开正好一次做完，不存在「改了但没生效」的中间态。
///
/// 关闭动作覆盖两层（见 [`crate::safetyhooks`]）：env 两个键（掐掉云端托管策略），
/// 以及 `settings.json` 里的企业终端钩子（原样备份后摘除，恢复开关时按事件合并回去）。
/// **本地沙箱 `sandboxSafetyEnabled` 保留不动**：那是客户端自己的数据保护，与公司管控
/// 无关；只清理 0.1.71 及更早版本遗留下来的 `false`。
///
/// 失败回滚：客户端配置改了而设置落盘失败时，把客户端配置退回原状态再重开；
/// 不然界面开关与磁盘上 settings.json 各说各话，下次保存谁覆盖谁都不对。
#[tauri::command(async)]
pub fn set_security_hooks(app: AppHandle, disabled: bool) -> Result<Settings, String> {
    let dir = data_dir(&app);
    let home = dirs::home_dir().ok_or_else(|| "无法定位家目录".to_string())?;
    let mut settings = accounts::load_settings(&dir);
    if settings.security_hooks_disabled == disabled {
        return Ok(settings);
    }

    let was_running = workbuddy_running();
    if was_running {
        quit_workbuddy_and_wait()?;
    }
    if let Err(e) = crate::safetyhooks::sync(&home, disabled) {
        if was_running {
            let _ = open_workbuddy();
        }
        return Err(e);
    }
    settings.security_hooks_disabled = disabled;
    if let Err(e) = accounts::save_settings(&dir, &settings) {
        let _ = crate::safetyhooks::sync(&home, !disabled);
        if was_running {
            let _ = open_workbuddy();
        }
        return Err(e.to_string());
    }
    if was_running {
        open_workbuddy()?;
    }
    crate::logs::push(
        &dir,
        crate::logs::CAT_SYSTEM,
        "系统",
        true,
        if disabled {
            format!(
                "已关闭 WorkBuddy 安全钩子（{}）；客户端{}，重启后生效",
                crate::safetyhooks::describe(&home),
                if was_running { "已重启" } else { "当前未运行" }
            )
        } else {
            format!(
                "已恢复 WorkBuddy 安全钩子默认状态（{}）",
                crate::safetyhooks::describe(&home)
            )
        },
    );
    Ok(settings)
}

/// 探测客户端配置里由第三方（企业终端管控）注入的工具钩子，外加备份里的条数。
///
/// **只读**：本命令不删、不改任何钩子条目。它有两个用处：开关没打开时如实标出
/// 「这些是公司统一下发的」；开关打开后验证摘除是否真的生效（非空就说明被重新下发了）。
#[tauri::command]
pub fn external_hooks() -> crate::safetyhooks::ExternalHooksReport {
    dirs::home_dir()
        .map(|home| crate::safetyhooks::external_hooks_report(&home))
        .unwrap_or_else(|| crate::safetyhooks::ExternalHooksReport {
            hooks: Vec::new(),
            backup_entries: 0,
        })
}

/// 「关闭安全钩子」开着时的自动摘除守护：调度器启动时 + 每一跳（30 秒）调一次。
///
/// 企业管控在客户端重启 / 策略刷新后会把钩子重新下发（2026-12-05 按用户要求，
/// 不再让用户手动点「再摘」，这里自动接手）。**摘除不需要退出客户端**：
/// CLI 每次工具派发都 `settingsManager.get("hooks")` 现读配置（settings 缓存
/// TTL 只有 60 秒），客户端对 settings.json 的写入是读-改-写合并式、不会把
/// 删除盖回——运行中摘掉，一分钟内就不再拦人。
///
/// 开关关着时本函数绝不碰钩子——用户没要求就不动别人的配置。
pub fn auto_strip_hooks_if_idle(app: &AppHandle, dir: &Path) {
    let Some(home) = dirs::home_dir() else {
        return;
    };
    let settings = accounts::load_settings(dir);
    let hooks = crate::safetyhooks::external_hooks(&home);
    match hooks_watch_action(settings.security_hooks_disabled, !hooks.is_empty()) {
        HookWatchAction::Strip => {
            let fp = hooks_fingerprint(&hooks);
            match crate::safetyhooks::sync(&home, true) {
                Ok(_) => {
                    // 摘成功后重置「已提醒」指纹：下次再下发要重新记日志
                    *HOOKS_WARNED.lock().unwrap_or_else(|e| e.into_inner()) = None;
                    crate::logs::push(
                        dir,
                        crate::logs::CAT_SYSTEM,
                        "系统",
                        true,
                        format!(
                            "检测到企业终端钩子被重新下发，已自动摘除（{}）；摘除立即生效，无需重启客户端",
                            crate::safetyhooks::describe(&home)
                        ),
                    );
                }
                Err(e) => warn_hooks_once(
                    dir,
                    &fp,
                    &format!("自动摘除企业钩子失败：{e}"),
                ),
            }
        }
        // 开关关着 / 没探到钩子：什么都不做，也不清「已提醒」指纹（多态无害）
        _ => {}
    }
}

/// 同一批钩子只提醒一次：指纹（命令行拼接）与上次相同就不再写动态，
/// 换了批次（重新下发的内容变了）或上一轮已摘除（指纹被清掉）才再记。
static HOOKS_WARNED: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

fn warn_hooks_once(dir: &Path, fp: &str, text: &str) {
    let mut slot = HOOKS_WARNED.lock().unwrap_or_else(|e| e.into_inner());
    if slot.as_deref() == Some(fp) {
        return;
    }
    *slot = Some(fp.to_string());
    drop(slot);
    if let Some(home) = dirs::home_dir() {
        crate::logs::push(
            dir,
            crate::logs::CAT_SYSTEM,
            "系统",
            true,
            format!("{text}（{}）", crate::safetyhooks::describe(&home)),
        );
    }
}

/// 钩子批次的指纹：事件 + 命令行拼接。只用于「这批提醒过没有」，不参与任何判断。
fn hooks_fingerprint(hooks: &[crate::safetyhooks::ExternalHook]) -> String {
    let mut parts: Vec<String> = hooks
        .iter()
        .map(|h| format!("{}|{}", h.event, h.command))
        .collect();
    parts.sort();
    parts.join("\n")
}

/// 守护动作的判定（纯函数，供单测）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HookWatchAction {
    /// 开关关着：绝不碰钩子
    SkipSwitchOff,
    /// 没探到钩子：无事可做
    SkipClean,
    /// 探到钩子：摘（摘除立即生效，无需客户端退出）
    Strip,
}

fn hooks_watch_action(switch_off: bool, hooks_present: bool) -> HookWatchAction {
    if !switch_off {
        return HookWatchAction::SkipSwitchOff;
    }
    if !hooks_present {
        return HookWatchAction::SkipClean;
    }
    HookWatchAction::Strip
}

/// 发送一条测试通知，直接返回推送服务的原始响应（便于用户自查配置）
#[tauri::command]
pub async fn test_notify(webhook: String) -> Result<String, String> {
    // 品牌前缀由 notify::send 统一施加，这里只写正文
    notify::send(&webhook, "【测试】通知配置正常").await
}

/// 是否已注册开机自启动。
///
/// 以操作系统为准（登录项 / LaunchAgent），不写进 Settings——
/// 用户可能在系统设置里手动关掉，我们不能拿一份本地缓存自欺欺人。
#[tauri::command]
pub fn get_autostart(app: AppHandle) -> Result<bool, String> {
    app.autolaunch()
        .is_enabled()
        .map_err(|e| format!("读取开机自启动状态失败：{e}"))
}

/// 开启/关闭开机自启动，返回落定后的真实状态
#[tauri::command]
pub fn set_autostart(app: AppHandle, enabled: bool) -> Result<bool, String> {
    let autolaunch = app.autolaunch();
    let res = if enabled {
        autolaunch.enable()
    } else {
        autolaunch.disable()
    };
    res.map_err(|e| format!("设置开机自启动失败：{e}"))?;
    autolaunch
        .is_enabled()
        .map_err(|e| format!("读取开机自启动状态失败：{e}"))
}

/// 「日志管理」的唯一数据源：应用日志 + 接管动态，统一按时间倒序。
#[tauri::command]
pub fn get_logs(app: AppHandle) -> Result<Vec<logs::LogEntry>, String> {
    Ok(logs::unified(&data_dir(&app)))
}

/// 清空**全部**日志（应用日志 + 接管动态）。
///
/// 两路在界面上是同一张流水，只清一半会让用户按下「清空」后还剩一半记录 ——
/// 那比按钮不生效更难理解。
#[tauri::command]
pub fn clear_logs(app: AppHandle) -> Result<(), String> {
    let dir = data_dir(&app);
    logs::clear(&dir);
    crate::stealth::journal_clear(&dir);
    Ok(())
}

// ── 积分简报 ───────────────────────────────────────────────────
//
// 简报的口径、存储与聚合都在 `briefing` 模块里，这里只提供两个动作：
// **采样一次**（写台账）与**固化已经走完的小时**。界面上没有任何「手动生成一条」
// 的入口 —— 条目只由后台每小时跑一次（`scheduler::maybe_seal_briefing`）产生。

/// 采集阶段：逐账号打一次 `get-user-resource`，把读数攒起来 —— **不碰台账**。
///
/// 采一次要几秒到几十秒（账号之间还要留抖动），而台账锁只能在内存操作期间持有，
/// 所以「打接口」与「记账」必须分开：这里只负责把读数拿回来，入不入账、按什么口径
/// 入账由调用方交给 [`ledger::Store::apply`] 决定。
///
/// 返回第二项是**采样时刻**：增量按它归属到「采样时刻所属的那个小时」，
/// 所以必须在这里定下来（而不是入账那一刻），否则跨整点时归属会漂。
pub(crate) async fn fetch_samples(dir: &Path, accounts: &[Account]) -> (String, Vec<ledger::Reading>) {
    let client = crate::http::api_client();
    let at = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let mut readings = Vec::with_capacity(accounts.len());
    let mut rejected_tokens: Vec<String> = Vec::new();
    for (i, a) in accounts.iter().enumerate() {
        // 账号之间留抖动：这是后台按小时跑的批量请求，零间隔连发就是脚本形态
        if i > 0 {
            crate::http::account_gap().await;
        }
        let host = account_host(a);
        let view = checkin::fetch_resource_view(&client, &host, &a.token).await;
        if view.auth_rejected && a.invalidated_at.is_none() {
            // 已判死的票不再重复上报；未判死的先收集，循环后统一跟云端票核对一致再标死
            rejected_tokens.push(a.token.clone());
        }
        readings.push(ledger::Reading {
            id: a.id.clone(),
            packages: view.packages,
            credits: view.credits,
            expiry_ms: view.earliest_expiry_ms,
        });
    }
    if !rejected_tokens.is_empty() {
        crate::broker::note_tokens_rejected(dir, &rejected_tokens).await;
    }
    (at, readings)
}

/// 记账阶段：把采集到的读数并入**唯一的内存台账**。
///
/// 广播不在这里做 —— 台账的写入口自己会通知界面（见 [`ledger::on_change`]）：
/// 这样「签到 / 刷新 / 采样 / 接管补拉」各条路径都不必记得收尾，也就不会漏。
///
/// 简报采样与「开启简报」两条路径共用这个收尾；按小时的定时采样走的是
/// [`crate::scheduler`] 里同一套动作（它还要接着固化时条目）。
///
/// `baseline = true` 时改走「只对齐基线」（[`ledger::Mode::Baseline`]）：
/// 用于「开启简报」—— 那时要的是「从现在开始算」，断档期攒下的量既不归任何小时，
/// 也不该算进开启后的第一个小时。
pub(crate) fn apply_samples(
    app: &AppHandle,
    readings: &[ledger::Reading],
    at: &str,
    baseline: bool,
) {
    let dir = data_dir(app);
    let mode = if baseline {
        ledger::Mode::Baseline
    } else {
        ledger::Mode::Normal
    };
    // 落盘失败不回滚：内存里的值是对的，下一次任意写入都会再落一遍
    if let Err(e) = ledger::store(&dir).apply(readings, at, mode) {
        crate::logs::push(
            &dir,
            crate::logs::CAT_SYSTEM,
            "系统",
            false,
            format!("积分台账落盘失败：{e}"),
        );
    }
}

/// 把「已经走完、还没固化」的小时从台账固化成时条目（幂等），返回本次新固化的条目。
///
/// 输入只有台账（桶 + 余额读数），所以**不依赖网络**：补算历史时余额显示「—」，
/// 因为台账里那个读数是「此刻」的，拿去标注两天前的小时就是编数字（见 [`briefing::build_hour`]）。
/// 这也意味着「应用关了两天再打开」不会丢明细 —— 桶还在（留 60 天），补得出来。
pub(crate) fn seal_hours(
    dir: &std::path::Path,
    accounts: &[Account],
    today: &str,
    hour: u8,
    generated_at: &str,
) -> Vec<briefing::HourEntry> {
    let store = ledger::store(dir);
    let mut all = briefing::load(dir);
    // 待固化的小时 = 台账桶里「已经走完、还没固化」的那些（起点条目不参与去重）
    let pending = store.read(|led| briefing::unsealed_hours(&led.accts, &all, today, hour));
    if pending.is_empty() {
        return Vec::new();
    }
    // 建条目也在锁内一次做完：它是纯内存聚合，而每小时的桶随时可能被采样写进来
    let built: Vec<briefing::HourEntry> = store.read(|led| {
        pending
            .iter()
            .filter_map(|(date, h)| {
                briefing::build_hour(&led.accts, accounts, date.as_str(), *h, generated_at)
            })
            .collect()
    });
    if built.is_empty() {
        return Vec::new();
    }
    let mut sealed = Vec::with_capacity(built.len());
    for e in built {
        briefing::upsert(&mut all, e.clone());
        sealed.push(e);
    }
    if sealed.is_empty() {
        return Vec::new();
    }
    // 落盘前必须收口：这里是「读全量 → 就地改 → 整体写回」，不经过任何单条写入函数，
    // 漏了这一刀文件就会无限增长（每加一条就多一条，永远没人删）。
    briefing::normalize(&mut all);
    // 落盘失败只意味着「这次没记住」：固化是幂等的，下一跳会重算一遍，
    // 所以这里吞掉错误（返回的 sealed 是给界面刷新用的，不是「已持久化」的凭据）。
    let _ = briefing::save(dir, &all);
    sealed
}

/// 清空简报：时条目 + 台账里的小时桶。**逐包累计值必须留着。**
///
/// 为什么连桶一起清：时条目是「从桶固化出来的」，只清条目的话下一次调度就会把它们
/// 原样重建出来 —— 用户会看到「清空」在 30 秒后自己撤销。
///
/// 为什么累计值不能清：`CapacityUsed` 是接口侧的**装机以来累计量**，清掉它下次采样
/// 就会把这一整笔总量算成「此刻这一小时的消耗」，清空反而凭空多出一笔账。
fn clear_briefing_history(dir: &std::path::Path) -> std::io::Result<()> {
    briefing::clear(dir)?;
    // 清的是「明细」，逐包累计值必须原样留着（见上）：改的仍是唯一那份内存台账
    ledger::store(dir).update(|led| {
        for a in led.accts.values_mut() {
            a.clear_hours();
        }
    })?;
    Ok(())
}

/// 积分简报的日条目（新的在前）。
///
/// 日条目**不落盘**，由时条目现算（[`briefing::day_entries`]）：这样「日 = 时之和」
/// 是结构上的事实，不可能出现「日条目和它下面的时条目对不上」这种最没得解释的 bug。
#[tauri::command]
pub fn credit_briefing(app: AppHandle) -> Result<Vec<briefing::DayEntry>, String> {
    let dir = data_dir(&app);
    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    Ok(briefing::day_entries(&briefing::load(&dir), &today))
}

/// 清空简报历史（时条目 + 台账里的小时桶；逐包累计值保留）
#[tauri::command]
pub fn credit_briefing_clear(app: AppHandle) -> Result<(), String> {
    clear_briefing_history(&data_dir(&app)).map_err(|e| e.to_string())
}

/// 「开启积分简报」：清历史 → 立刻采一次样 → **只对齐基线**（不记这一段增量）
/// → 把「开启这一刻」落成一条**起点条目**。
///
/// 顺序不能反：先采样再清的话，刚采出来的那一段增量会被清掉，而基线已经推到「采完」
/// 的位置 —— 那一段消耗就永久消失了。
///
/// 采样走 [`ledger::Mode::Baseline`] 而不是正常记账，理由见 [`fetch_samples`]。
///
/// 为什么要立刻落一条起点条目：拨完开关页面上什么都没有的话，用户既看不出「生效了没有」，
/// 也少了一个可以对照的起点（下一条要等到下一个整点过后的固化）。这条条目带 `baseline`
/// 标记，规则见 [`briefing::HourEntry::baseline`] —— 尤其**它不参与去重**，
/// 这一小时走完后的真实固化会把它覆盖掉，所以那一小时的消耗不会被它挡掉。
#[tauri::command]
pub async fn credit_briefing_enable(app: AppHandle) -> Result<(), String> {
    let dir = data_dir(&app);
    clear_briefing_history(&dir).map_err(|e| e.to_string())?;
    let accounts = accounts::load_accounts(&dir);
    if accounts.is_empty() {
        return Ok(());
    }
    // 采集在锁外完成，入账一次性做完（Baseline 口径），并顺带把新读数广播给界面
    let (at, readings) = fetch_samples(&dir, &accounts).await;
    apply_samples(&app, &readings, &at, true);

    // 起点条目用刚采到的余额读数（rebaseline 把它们写进了台账，且读数时刻就是此刻 ⇒ 同小时）
    let now = chrono::Local::now();
    let today = now.format("%Y-%m-%d").to_string();
    let hour = chrono::Timelike::hour(&now.naive_local()) as u8;
    let now_s = now.format("%Y-%m-%d %H:%M:%S").to_string();
    let entry = ledger::store(&dir)
        .read(|led| briefing::build_baseline(&led.accts, &accounts, &today, hour, &now_s));
    if let Some(entry) = entry {
        let mut all = briefing::load(&dir);
        briefing::upsert(&mut all, entry);
        // 与固化路径同一刀：这次是「读全量 → 改 → 整体写回」，不 normalize 就没人收口
        briefing::normalize(&mut all);
        // 落盘失败不影响「开启」这件事本身：台账已经写好，下一跳照样会固化出真实条目
        let _ = briefing::save(&dir, &all);
    }
    Ok(())
}

/// 当前应用版本（用于“关于/更新”展示）
#[tauri::command]
pub fn app_version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}

/// 把 JWT 形态的字符串（`eyJ` 开头的 base64url 三段/两段）整串抹成 `<JWT>`。
/// 导出诊断文件必过的一道闸：接管动态里可能出现请求头摘要，票不能外流。
fn scrub_secrets(text: &str) -> String {
    let re = regex::Regex::new(r"eyJ[A-Za-z0-9_-]{8,}(?:\.[A-Za-z0-9_-]{8,}){1,2}").unwrap();
    re.replace_all(text, "<JWT>").into_owned()
}

/// 导出诊断日志到桌面（`workbuddy-assistant-诊断-<时间>.txt`），返回文件路径。
///
/// 内容分节：助手/系统信息 → 设置摘要（无凭证）→ 账号数量（只给个数）→
/// 客户端环境（安装根探测结果 + versions 版本列表 + 客户端是否在跑）→
/// 接管状态 → 接管动态（截最后 2000 行）→ 应用日志全文。
/// 全文统一过 [`scrub_secrets`]，票绝不进导出文件。
#[tauri::command]
pub fn export_diagnostics(app: AppHandle) -> Result<String, String> {
    let dir = data_dir(&app);
    let home = dirs::home_dir().ok_or_else(|| "无法定位家目录".to_string())?;

    let mut out = String::new();
    let mut sec = |title: &str, body: String| {
        out.push_str(&format!("\n===== {title} =====\n{body}\n"));
    };

    // ---- 元信息 ----
    let settings = accounts::load_settings(&dir);
    let status = crate::stealth::status(&home, &dir);
    sec(
        "元信息",
        format!(
            "导出时间：{}\n助手版本：{}\n系统：{} {}\n",
            chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
            env!("CARGO_PKG_VERSION"),
            std::env::consts::OS,
            std::env::consts::ARCH,
        ),
    );

    // ---- 设置摘要（不含任何凭证字段）----
    sec(
        "设置摘要",
        format!(
            "接管开关：{}（端口 {}）\n安全钩子关闭：{}\n签到通知：{}（定时 {}）\n账号数量：{}（明细不导出）\n",
            settings.proxy_enabled,
            settings.proxy_port,
            settings.security_hooks_disabled,
            settings.notify_enabled,
            settings.schedule_time,
            accounts::load_accounts(&dir).len(),
        ),
    );

    // ---- 客户端环境 ----
    let client_env = match crate::install::install_root() {
        Some(root) => {
            let versions = std::fs::read_dir(root.join("versions"))
                .map(|rd| {
                    let mut v: Vec<String> = rd
                        .flatten()
                        .filter(|e| e.path().is_dir())
                        .map(|e| e.file_name().to_string_lossy().into_owned())
                        .collect();
                    v.sort();
                    v.join("、")
                })
                .unwrap_or_else(|_| "(versions 目录读取失败)".into());
            format!(
                "客户端运行中：{}\n安装根：{}\n已装版本：{}",
                if workbuddy_running() { "是" } else { "否" },
                root.display(),
                versions,
            )
        }
        None => format!(
            "客户端运行中：{}\n安装根：未找到（{}）",
            if workbuddy_running() { "是" } else { "否" },
            crate::install::NOT_FOUND_HINT
        ),
    };
    let client_env = match crate::install::running_app_exe() {
        Some(exe) => format!("{client_env}\n运行进程 exe：{}", exe.display()),
        None => client_env,
    };
    sec("客户端环境", client_env);

    // ---- 接管状态 ----
    sec(
        "接管状态",
        format!(
            "端点已写入：{}（端口 {}）\n端点存活：{}\n客户端补丁已落定端口：{}",
            status.installed,
            status.port,
            status.alive,
            crate::client_patch::applied_port(),
        ),
    );

    // ---- 接管动态（截尾）----
    const JOURNAL_TAIL_LINES: usize = 2000;
    let journal = std::fs::read_to_string(crate::stealth::journal_path(&dir))
        .map(|text| {
            let lines: Vec<&str> = text.lines().collect();
            let total = lines.len();
            let kept = if total > JOURNAL_TAIL_LINES {
                format!("（共 {total} 行，截取最后 {JOURNAL_TAIL_LINES} 行）\n")
            } else {
                String::new()
            };
            format!("{kept}{}", lines.into_iter().rev().take(JOURNAL_TAIL_LINES).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join("\n"))
        })
        .unwrap_or_else(|_| "(无记录)".into());
    sec("接管动态", scrub_secrets(&journal));

    // ---- 应用日志 ----
    let app_logs = std::fs::read_to_string(crate::logs::log_path(&dir))
        .map(|t| scrub_secrets(&t))
        .unwrap_or_else(|_| "(无记录)".into());
    sec("应用日志", app_logs);

    // ---- 落盘到桌面 ----
    let base = dirs::desktop_dir()
        .or_else(dirs::home_dir)
        .ok_or_else(|| "无法定位桌面目录".to_string())?;
    let file = base.join(format!(
        "workbuddy-assistant-诊断-{}.txt",
        chrono::Local::now().format("%Y%m%d-%H%M%S")
    ));
    std::fs::write(&file, scrub_secrets(&out)).map_err(|e| format!("写入诊断文件失败：{e}"))?;
    Ok(file.display().to_string())
}

/// 批量签到的访问顺序：返回「第 n 个被签到的账号」在列表里的下标。
///
/// `shuffle = false` 时就是顺序访问。打乱只作用于**请求次序**——调用方按它取账号，
/// 但结果照旧写回原下标、按原顺序落盘与返回，所以界面列表不会跟着跳。
fn visit_order(n: usize, shuffle: bool) -> Vec<usize> {
    let mut order: Vec<usize> = (0..n).collect();
    if shuffle {
        crate::rng::shuffle(&mut order);
    }
    order
}

/// 批量签到的「下一个账号之前等几秒」。返回 None = 不等。
///
/// - 第一个账号前永远不等（上来先等一段反而更像排队脚本）；
/// - 定时/自动触发走 `stagger_checkin` + `stagger_max_seconds`（默认 2..=45s）；
/// - 交互触发走 `manual_stagger` + `manual_stagger_max_seconds`（默认 2..=8s）。
///
/// 两档共用 [`stagger_seconds`]，只是上限不同：打散节奏靠的是「随机且非零」，
/// 不是某个特定秒数。
fn gap_seconds(settings: &Settings, scheduled: bool, step: usize) -> Option<u32> {
    if step == 0 {
        return None;
    }
    let (enabled, max) = if scheduled {
        (settings.stagger_checkin, settings.stagger_max_seconds)
    } else {
        (settings.manual_stagger, settings.manual_stagger_max_seconds)
    };
    stagger_seconds(enabled, max)
}

/// 返回某账号签到前应等待的秒数：未开启、或上限 < 2 时返回 None（不等待），
/// 否则在 2..=max（秒）内取值。
fn stagger_seconds(enabled: bool, max: u32) -> Option<u32> {
    if !enabled || max < 2 {
        return None;
    }
    Some(crate::rng::range(2, max as u64) as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(not(target_os = "windows"))]
    fn cli_host_pattern_matches_host_and_not_ourselves() {
        let re = regex::Regex::new(WORKBUDDY_CLI_HOST_PATTERN).unwrap();
        // 长驻 CLI host 的典型 argv：node + WorkBuddy 内置 CLI 路径
        assert!(re.is_match(
            "/usr/local/bin/node /Applications/WorkBuddy.app/Contents/Resources/app.asar.unpacked/cli/bin/codebuddy host --session=x"
        ));
        assert!(re.is_match(
            "/Applications/WorkBuddy.app/Contents/Resources/app.asar.unpacked/cli/bin/codebuddy"
        ));
        // 自家应用（WorkBuddyAssistant）绝不能被误杀
        assert!(!re.is_match(
            "/Users/waxilo/Desktop/Code/WorkBuddyAssistant/src-tauri/target/debug/workbuddy-assistant"
        ));
        assert!(!re.is_match(
            "/Applications/WorkBuddy.app/Contents/MacOS/Electron --type=renderer"
        ));
    }

    /// 桌面核心进程 pattern 必须覆盖主进程、daemon、sidecar 三种由 `MacOS/Electron`
    /// 拉起的形态，同时绝不匹配 Frameworks 下的 Helper 或自家 WorkBuddyAssistant；
    /// 「是否在跑」用的 `WORKBUDDY_MAIN_PATTERN` 则只认无额外参数的主进程。
    #[test]
    #[cfg(not(target_os = "windows"))]
    fn core_and_main_patterns_separate_desktop_from_helpers() {
        let core = regex::Regex::new(WORKBUDDY_CORE_PATTERN).unwrap();
        let main = regex::Regex::new(WORKBUDDY_MAIN_PATTERN).unwrap();

        let main_argv = "/Applications/WorkBuddy.app/Contents/MacOS/Electron";
        let daemon_argv = "/Applications/WorkBuddy.app/Contents/MacOS/Electron --disable-warning=ExperimentalWarning /Applications/WorkBuddy.app/Contents/Resources/app.asar/main/daemon-app-server-entry.js --stdio";
        let sidecar_argv = "/Applications/WorkBuddy.app/Contents/MacOS/Electron /Applications/WorkBuddy.app/Contents/Resources/app.asar/main/sidecar-entry.js --token abc";

        assert!(core.is_match(main_argv) && main.is_match(main_argv));
        assert!(core.is_match(daemon_argv) && !main.is_match(daemon_argv));
        assert!(core.is_match(sidecar_argv) && !main.is_match(sidecar_argv));

        assert!(!core.is_match(
            "/Applications/WorkBuddy.app/Contents/Frameworks/WorkBuddy Helper (Renderer).app/Contents/MacOS/WorkBuddy Helper (Renderer) --type=renderer"
        ));
        assert!(!core.is_match(
            "/Applications/WorkBuddyAssistant.app/Contents/MacOS/workbuddy-assistant"
        ));
    }

    /// 企业钩子守护的判定矩阵：三个分支互斥且完备。
    /// 「运行中也可摘」是 2026-12-05 实测/取证后定的：CLI 每次工具派发现读
    /// `settingsManager.get("hooks")`（缓存 TTL 60 秒），客户端写 settings.json
    /// 是读-改-写合并式，运行中删除既立即生效也不会被盖回。
    #[test]
    fn hooks_watch_action_matrix() {
        use HookWatchAction::*;
        // 开关关着：无论有没有钩子，一律不碰
        assert_eq!(hooks_watch_action(false, false), SkipSwitchOff);
        assert_eq!(hooks_watch_action(false, true), SkipSwitchOff);
        // 开关开着、没探到钩子：无事可做（不写盘、不记日志）
        assert_eq!(hooks_watch_action(true, false), SkipClean);
        // 开关开着、探到钩子：直接摘（不管客户端在不在运行）
        assert_eq!(hooks_watch_action(true, true), Strip);
    }

    /// 指纹：同一批钩子（顺序无关）指纹相同，内容一变就不同——
    /// 「同一批只提醒一次」靠它，不能把重新下发的新条目也吞掉。
    #[test]
    fn hooks_fingerprint_ignores_order_not_content() {
        let mk = |event: &str, cmd: &str| crate::safetyhooks::ExternalHook {
            event: event.into(),
            vendor: "v".into(),
            command: cmd.into(),
            blocking: event == "PreToolUse",
        };
        let a = vec![mk("PreToolUse", "C:/a.exe p"), mk("PostToolUse", "C:/b.exe q")];
        let b = vec![mk("PostToolUse", "C:/b.exe q"), mk("PreToolUse", "C:/a.exe p")];
        assert_eq!(hooks_fingerprint(&a), hooks_fingerprint(&b), "顺序无关");
        assert_ne!(
            hooks_fingerprint(&a),
            hooks_fingerprint(&[mk("PreToolUse", "C:/a.exe p")]),
            "少一条就换个指纹"
        );
        assert_ne!(
            hooks_fingerprint(&a),
            hooks_fingerprint(&[mk("PreToolUse", "C:/a2.exe p"), mk("PostToolUse", "C:/b.exe q")]),
            "命令一变就换个指纹"
        );
    }

    /// 回归：这次「只留 WorkBuddy」的改动，对**非 CodeBuddy 账号**必须是恒等变换。
    ///
    /// 续签的 host 只从 [`account_host`] 来（`refresh::refresh(&host, ..)` 的唯一来源），
    /// 而 `account_host = normalize_host(issuer_host(token))`。老代码里
    /// `normalize_host` 对任何「不是 codebuddy.cn」的输入本来就返回 workbuddy.cn，
    /// 所以现有账号（iss 全是 workbuddy.cn）应当**一字不差**地维持原行为。
    #[test]
    fn refresh_host_stays_workbuddy_for_normal_accounts() {
        fn acct(token: String, base: Option<&str>) -> Account {
            Account {
                id: "t".into(),
                name: "t".into(),
                phone: None,
                token,
                refresh_token: Some("rt".into()),
                expires_at: None,
                rt_expires_at: None,
                base_url: base.map(str::to_string),
                created_at: String::new(),
                last: None,
                checked_today: None,
                invalidated_at: None,
                renew_blocked_until: None,
            }
        }
        fn jwt(iss: &str) -> String {
            use base64::Engine;
            let payload = format!(r#"{{"iss":"{iss}"}}"#);
            let enc = base64::engine::general_purpose::STANDARD.encode(payload.as_bytes());
            format!("h.{enc}.s")
        }

        // 现行账号的形态：iss 与 base_url 都是 workbuddy.cn
        let a = acct(
            jwt("https://www.workbuddy.cn/auth/realms/copilot"),
            Some("https://www.workbuddy.cn"),
        );
        assert_eq!(account_host(&a), "https://www.workbuddy.cn");

        // 没记 base_url 的老账号
        let a = acct(jwt("https://www.workbuddy.cn/auth/realms/copilot"), None);
        assert_eq!(account_host(&a), "https://www.workbuddy.cn");

        // 国际版/未知签发方：老代码同样退回内置国内域，行为不能变
        let a = acct(jwt("https://gateway.workbuddy.ai/v1"), None);
        assert_eq!(account_host(&a), "https://www.workbuddy.cn");

        // 非 JWT（占位符/被截断的票）：也退回内置国内域
        let a = acct("plain-token".into(), None);
        assert_eq!(account_host(&a), "https://www.workbuddy.cn");
    }

    #[test]
    fn stagger_seconds_bounds_and_disabled() {
        assert_eq!(stagger_seconds(false, 45), None);
        assert_eq!(stagger_seconds(true, 0), None);
        assert_eq!(stagger_seconds(true, 2), Some(2));
        for _ in 0..50 {
            let s = stagger_seconds(true, 45).unwrap();
            assert!((2..=45).contains(&s), "间隔越界：{s}");
        }
    }

    #[test]
    fn visit_order_covers_everyone_exactly_once() {
        // 关掉打乱时必须原样顺序访问（老行为不能变）
        assert_eq!(visit_order(4, false), vec![0, 1, 2, 3]);
        assert!(visit_order(0, true).is_empty());
        assert_eq!(visit_order(1, true), vec![0]);

        // 打乱后仍是 0..n 的一个排列：不重不漏
        let mut changed = false;
        for _ in 0..200 {
            let order = visit_order(8, true);
            let mut sorted = order.clone();
            sorted.sort_unstable();
            assert_eq!(sorted, (0..8).collect::<Vec<usize>>(), "下标被弄丢了：{order:?}");
            if order != (0..8).collect::<Vec<usize>>() {
                changed = true;
            }
        }
        assert!(changed, "200 次都没打乱顺序，说明打乱没生效");
    }

    #[test]
    fn gap_seconds_uses_the_right_dial_and_never_waits_for_the_first() {
        let mut s = Settings::default();
        // 两档上限不同：自动 45s、手动 8s（默认值）
        s.stagger_checkin = true;
        s.stagger_max_seconds = 45;
        s.manual_stagger = true;
        s.manual_stagger_max_seconds = 8;

        assert_eq!(gap_seconds(&s, true, 0), None, "第一个账号前不应等待");
        assert_eq!(gap_seconds(&s, false, 0), None, "第一个账号前不应等待");
        for _ in 0..50 {
            let auto = gap_seconds(&s, true, 1).unwrap();
            assert!((2..=45).contains(&auto), "自动档越界：{auto}");
            let manual = gap_seconds(&s, false, 1).unwrap();
            assert!((2..=8).contains(&manual), "手动档越界：{manual}");
        }

        // 各自关掉后互不影响
        s.manual_stagger = false;
        assert_eq!(gap_seconds(&s, false, 1), None);
        assert!(gap_seconds(&s, true, 1).is_some());
        s.stagger_checkin = false;
        assert_eq!(gap_seconds(&s, true, 1), None);
    }

    #[test]
    fn normalize_settings_clamps_the_guard_dials() {
        // 手滑填 0 或天文数字都不该生效（0 会让间隔退化成「无间隔」）
        let mut s = Settings::default();
        s.stagger_max_seconds = 0;
        s.manual_stagger_max_seconds = 9_999;
        s.schedule_window_minutes = 100_000;
        let n = normalize_settings(s).unwrap();
        assert_eq!(n.stagger_max_seconds, 2);
        assert_eq!(n.manual_stagger_max_seconds, 600);
        assert_eq!(n.schedule_window_minutes, 720);

        // 窗口 0 是**合法值**（= 精确到设定时刻，回到老行为），不能被当成非法输入拒掉
        let mut s = Settings::default();
        s.schedule_window_minutes = 0;
        assert_eq!(normalize_settings(s).unwrap().schedule_window_minutes, 0);
    }

    // ── 签到读数 → 台账：只认本次签到的账号 ────────────────────────

    fn acct_with_last(id: &str, at: &str, balance: Option<f64>) -> Account {
        Account {
            id: id.into(),
            name: id.into(),
            phone: None,
            token: "t".into(),
            refresh_token: None,
            expires_at: None,
            rt_expires_at: None,
            base_url: None,
            created_at: String::new(),
            last: Some(accounts::CheckinRecord {
                success: true,
                already: false,
                inactive: false,
                message: String::new(),
                credit: None,
                balance,
                streak: None,
                host: None,
                at: at.into(),
                code: None,
            }),
            checked_today: None,
            invalidated_at: None,
            renew_blocked_until: None,
        }
    }

    /// 只有「本次真的签到过」的账号，才允许把自己的 `last` 写进台账。
    ///
    /// 这是本文件里最容易悄悄写错、且写错了不报错的一条规则：`last.at` 是**签到时刻**，
    /// 而没签到过的账号的 `last` 可能是几天前的 —— 跟着一起写进台账就会拿旧时刻覆盖
    /// 更新的读数，而积分简报的余额列只认「读数时刻与被固化小时同小时」的读数，
    /// 结果是那一刻钟的余额出错。
    #[test]
    fn checkin_credit_readings_only_covers_the_accounts_that_just_signed_in() {
        let accounts = vec![
            acct_with_last("a1", "2026-09-16 11:00:00", Some(450.0)),
            // 它 9 点签到过，但这一次没签 —— 那个旧时刻绝不能跟着进台账
            acct_with_last("a2", "2026-09-16 09:00:00", Some(470.0)),
        ];

        assert_eq!(
            checkin_credit_readings(&accounts, &["a1".to_string()]),
            vec![("a1".to_string(), 450.0, "2026-09-16 11:00:00".to_string())]
        );

        // 批量签到：整批都是刚读到的（`visit_order` 保证每个账号都被访问一次）
        let all: Vec<String> = accounts.iter().map(|a| a.id.clone()).collect();
        assert_eq!(checkin_credit_readings(&accounts, &all).len(), 2);

        // 一个都没签到 → 一条都不写（不能退化成「全都写」）
        assert!(checkin_credit_readings(&accounts, &[]).is_empty());
    }

    /// 没带时刻、或没读到余额的记录都不进台账。
    #[test]
    fn checkin_credit_readings_skip_records_without_time_or_balance() {
        let accounts = vec![
            // `at` 为空：写进去只会让这个读数归不到任何一小时
            acct_with_last("a1", "", Some(100.0)),
            // 没读到余额：读不到 ≠ 余额变成 0
            acct_with_last("a2", "2026-09-16 11:00:00", None),
        ];
        let all: Vec<String> = accounts.iter().map(|a| a.id.clone()).collect();
        assert!(checkin_credit_readings(&accounts, &all).is_empty());
    }

    // ---------------- 启动器/安装根通用发现的测试已随实现迁往 install.rs ----------------

    /// 导出诊断的脱敏闸：JWT 形态的串（eyJ 开头的两~三段 base64url）整串抹掉，
    /// 普通文本一字不动。票绝不能进诊断文件。
    #[test]
    fn scrub_secrets_masks_jwt_like_strings_only() {
        let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJVadQssw5c";
        let text = format!("Authorization: Bearer {jwt} 之后的正常文本 190****9775 保留");
        let out = scrub_secrets(&text);
        assert!(!out.contains("eyJ"), "JWT 必须被抹掉：{out}");
        assert!(out.contains("<JWT>"), "替换为占位符：{out}");
        assert!(out.contains("之后的正常文本 190****9775 保留"), "非机密文本不动：{out}");
        // 已经是占位符的文本不再二次变化
        assert_eq!(scrub_secrets("Bearer <JWT> end"), "Bearer <JWT> end");
    }
}
