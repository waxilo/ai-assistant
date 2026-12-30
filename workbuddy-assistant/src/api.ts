import { invoke } from "@tauri-apps/api/core";
import type {
  Account,
  Settings,
  LocalAccount,
  OAuthStart,
  OAuthPoll,
  LogEntry,
  DayEntry,
  ImportItem,
  ImportReport,
  BrokerStatus,
  CloudSnapshot,
  PoolOp,
  SyncReport,
  NetReport,
  NetRestoreReport,
  StealthStatus,
  JournalEvent,
  FreeModelsReport,
  ExternalHooksReport,
} from "./types";

export const listAccounts = () => invoke<Account[]>("list_accounts");

/** 后端 token 绑定设备查询完成后发出的事件（空载荷，收到后重拉 listAccounts） */
export const DEVICE_UPDATED_EVENT = "account-device-updated";

/**
 * 批量导入账号（「添加账号」的本机读取与浏览器登录共用）。
 * 已存在的账号（手机号或 token 相同）会被合并补全凭证，不会产生重复条目。
 */
export const importAccounts = (items: ImportItem[]) =>
  invoke<ImportReport>("import_accounts", { items });

/**
 * 从主表删除账号：只移除本机这一份，不动云端池。
 *
 * 云端池的删除在「云端账号」弹窗里，按 key 直接删云端（见 `brokerDeleteCloudAccount`），
 * 与本机有没有副本无关 —— 两条路所以不共用这个命令。
 */
export const removeAccount = (id: string) => invoke<void>("remove_account", { id });

/**
 * 云端池的读数：**直接读云端**（缓存 60 秒），不是主表「云端副本」的投影。
 *
 * `force = true` 会跳过缓存（打开弹窗 / 手动同步后用）；打不通云端时后端回落到
 * 旧缓存，返回值里 `stale = true`、`error` 说明原因。
 */
export const brokerCloudSnapshot = (force = false) =>
  invoke<CloudSnapshot>("broker_cloud_snapshot", { force });

/** 从云端池删除一条（按 key，不要求本机有副本）；返回更新后的缓存视图 */
export const brokerDeleteCloudAccount = (key: string) =>
  invoke<CloudSnapshot | null>("broker_delete_cloud_account", { key });

/** 从「已删除」恢复一条：重建本机账号，下一轮同步随整池 PUT 复活；返回更新后的缓存视图 */
export const brokerRestoreAccount = (key: string) =>
  invoke<CloudSnapshot | null>("broker_restore_account", { key });

export const checkinOne = (id: string) =>
  invoke<Account>("checkin_one", { id });

export const checkinAll = () => invoke<Account[]>("checkin_all");

/** 一键刷新：不打签到接口，重拉并持久化全部账号的积分快照 / 签到状态 / 积分余量 */
export const refreshAll = () => invoke<Account[]>("refresh_all");

/**
 * 刷新**单个账号**的积分读数（资源包弹窗的刷新按钮用）：
 * 后端拉一次 `get-user-resource` 进台账，返回该账号的台账投影。
 */
export const refreshAccountCredits = (id: string) =>
  invoke<Account>("refresh_account_credits", { id });

/** 首选通道：读本机 WorkBuddy 登录文件（auth/*.info），含昵称与手机号 */
export const discoverLocalAccounts = () =>
  invoke<LocalAccount[]>("discover_local_accounts");

/** 「无感登录」第一步：申请 state + 授权链接（host 省略则国内版） */
export const oauthStart = (host?: string | null) =>
  invoke<OAuthStart>("oauth_start", { host: host ?? null });

/** 「无感登录」第二步：轮询授权结果；done=false 表示仍需继续轮询 */
export const oauthPoll = (loginId: string) =>
  invoke<OAuthPoll>("oauth_poll", { loginId });

/** 在系统默认浏览器打开链接（授权页） */
export const openExternal = (url: string) =>
  invoke<void>("open_external", { url });

/** macOS：直达「系统设置 → 隐私与安全性 → App 管理」（写入客户端 harness 补丁被拒时用） */
export const openAppManagement = () =>
  invoke<void>("open_app_management");

// ── 凭证池：四个命令都是**池级**的，都不带账号 id ──────────────────────────
//
// 一池一个 uuid、池内一把闸，所以这里的动作作用范围是「整台机器」。
// 续签仍在本机执行：管家只负责存取与发闸（见 src-tauri/src/broker.rs）。

/** 把本机这一批账号整体上传，管家颁发 uuid 并当场绑定 */
export const brokerUpload = () => invoke<PoolOp>("broker_upload");

/** 绑定别处复制过来的 uuid（成功后立刻整池同步一轮，把本地独有的账号也推上去） */
export const brokerLink = (uuid: string) => invoke<PoolOp>("broker_link", { uuid });

/** 解绑：摘掉本地 uuid（云端那一池保留），并移除本机与云端重复的凭证 */
export const brokerUnbind = () => invoke<BrokerStatus>("broker_unbind");

/** 只读状态（绑没绑 / uuid / 版本 / 上次同步）。无副作用，可随时轮询 */
export const brokerState = () => invoke<BrokerStatus>("broker_state");

/**
 * 手动跑一轮**双向**整池同步（绕过两分钟节流）：
 * 云端新票 / 新账号 → 本机，本机新票 / 新账号 → 云端。未绑定时后端直接报错。
 */
export const brokerSyncNow = () => invoke<SyncReport>("broker_sync_now");

/**
 * 把本机设为这一池的续签设备（云端写入本机组合 id）。
 * 池上已有别的设备时后端返回 409 并说明「先去旧设备取消」。
 */
export const brokerClaimRenewer = () => invoke<BrokerStatus>("broker_claim_renewer");

/**
 * 取消本机的续签设备身份（云端组合 id 置空）。
 * 10 秒内没有新设备接手，本机会自动把自己写回去 —— 防止换设备时整池没人续签。
 */
export const brokerReleaseRenewer = () =>
  invoke<BrokerStatus>("broker_release_renewer");

export const getSettings = () => invoke<Settings>("get_settings");

export const saveSettings = (settings: Settings) =>
  invoke<Settings>("save_settings", { settings });

/** 原子应用设置；接管启停或换端口时会安全重启 WorkBuddy 与长驻 CLI host */
export const applySettings = (settings: Settings) =>
  invoke<Settings>("apply_settings", { settings });

/**
 * 切换「关闭 WorkBuddy 安全钩子」。
 *
 * 顺序是退出 WorkBuddy → 改客户端配置（settings.json 的 env 与企业钩子）→ 落盘 →
 * 重开客户端——退出重开是为了让 **env 两个键**生效（daemon 按 process.env 判定，
 * 进程环境在 spawn 时定死；钩子条目本身现读配置、不需要重启，但开关切换一次把
 * 两件事一起做完）。**本地沙箱不动**（`sandboxSafetyEnabled` 不写，只清理旧版的
 * false）。
 */
export const setSecurityHooks = (disabled: boolean) =>
  invoke<Settings>("set_security_hooks", { disabled });

/**
 * 探测客户端配置里第三方（企业终端管控）注入的工具钩子，以及备份条数。
 *
 * 开关打开后这里应当为空；**非空就说明被重新下发了**（助手自动摘除，
 * CLI 现读配置、摘除立即生效，无需手动操作）。
 */
export const externalHooks = () =>
  invoke<ExternalHooksReport>("external_hooks");

/** 发一条测试通知，返回推送服务的原始响应 */
export const testNotify = (webhook: string) =>
  invoke<string>("test_notify", { webhook });

/** 是否已注册开机自启动（以操作系统为准） */
export const getAutostart = () => invoke<boolean>("get_autostart");

/** 开启/关闭开机自启动，返回落定后的真实状态 */
export const setAutostart = (enabled: boolean) =>
  invoke<boolean>("set_autostart", { enabled });

export const appVersion = () => invoke<string>("app_version");

/**
 * 导出诊断日志到桌面（返回文件绝对路径）。
 * 含：助手/系统信息、设置摘要（无凭证）、账号数量（只给个数）、
 * 客户端安装根探测结果与已装版本、接管状态、接管动态（截最后 2000 行）、应用日志。
 * 全文已抹掉 JWT 形态的字符串。
 */
export const exportDiagnostics = () => invoke<string>("export_diagnostics");

export const getLogs = () => invoke<LogEntry[]>("get_logs");

/** 清空全部日志（应用日志 + 接管动态），不可恢复 */
export const clearLogs = () => invoke<void>("clear_logs");

/**
 * 诊断 WorkBuddy 的全局网络配置（**只读**，不会改动任何文件）。
 * 扫的是：`~/.workbuddy/settings.json` 里的 `endpoint` 与 `env.CODEBUDDY_*`
 * （`CODEBUDDY_*` 是客户端内置 CLI 真正读取的键名，不是另一个产品的配置）、
 * launchd 全局环境变量、shell 启动脚本、本应用反代开关。
 */
export const netDiagnose = () => invoke<NetReport>("net_diagnose");

/**
 * 一键恢复：备份 → 清除调试残留键 → 取消 launchd 全局变量 → 关闭本地反代 → 复检。
 * 只碰「明确是调试写进去」的键，不认识的一律原样保留。
 */
export const netRestore = () => invoke<NetRestoreReport>("net_restore");

/** 在系统文件管理器里定位某个文件（用于查看备份） */
export const revealPath = (path: string) => invoke<void>("reveal_path", { path });

/** 查询智能接管状态（只读） */
export const stealthStatus = () => invoke<StealthStatus>("stealth_status");

/** 接管事件流（新的在前）：开启 / 关闭 / 开始使用账号 / 重启 / 错误 */
export const takeoverEvents = () => invoke<JournalEvent[]>("takeover_events");
/** 清空接管动态（不可恢复） */
export const clearTakeoverEvents = () => invoke<void>("takeover_events_clear");

/**
 * 「限流切换」支持的免费模型列表（积分倍率 x0.00，从网关动态拉取，缓存 1 小时）。
 * refresh=true 时忽略缓存强制重拉。
 */
export const freeModels = (refresh: boolean) =>
  invoke<FreeModelsReport>("free_models", { refresh });

/**
 * 积分简报的**日条目**（新的在前）。
 *
 * 日条目是当天时条目之和、由后端现算（不落盘），所以读到的永远和展开看到的一致。
 * 条目只由后台每小时结算产生，**没有任何手动生成的入口**。
 */
export const creditBriefing = () => invoke<DayEntry[]>("credit_briefing");

/** 清空简报历史（时条目 + 台账里的小时桶；逐包累计值保留） */
export const clearCreditBriefing = () =>
  invoke<void>("credit_briefing_clear");

/**
 * **开启积分简报**：清历史 → 立刻采一次样 → 只对齐基线（不记这一段增量）。
 *
 * 断档期（应用没开着的那几天）攒下的增量既归不到具体的小时、又不该算进开启后的
 * 第一个小时，所以开启时宁可不记，也不让用户一开启就看到一笔巨额消耗。
 */
export const enableCreditBriefing = () =>
  invoke<void>("credit_briefing_enable");

/** 后台每小时固化出新的时条目时后端发的通知（payload: { hours: number }） */
export const BRIEFING_SEALED_EVENT = "credit-briefing-sealed";

/**
 * 采集到新积分事实时后端发的广播（payload: `CreditRow[]`）。
 *
 * **所有采集路径都会发**：每小时采样 / 手动刷新 / 签到 / 开启简报 / 接管路由补拉。
 * 前端在 `src/credits.ts` 里统一接上，并进那份全局内存对象 ——
 * 账号页与简报页读的是它，所以一次采集会让两个页面同时更新。
 */
export const CREDITS_UPDATED_EVENT = "credits-updated";

/** macOS：开启接管前无损预检「App 管理」写权限（只 open 不写，不改客户端任何文件） */
export const checkTakeoverPermission = () =>
  invoke<import("./types").AppPermissionStatus>("check_takeover_permission");
