import { invoke } from "@tauri-apps/api/core";
import type {
  Account,
  NewAccount,
  Settings,
  CheckinResult,
  LogEntry,
  JournalEvent,
  AcctStatus,
  OAuthStart,
  OAuthPoll,
  TakeoverStatus,
  TakeoverRules,
  BrokerStatus,
  CloudSnapshot,
  PoolOp,
  SyncReport,
  DayEntry,
} from "./types";

export const listAccounts = () => invoke<Account[]>("list_accounts");
/** 按需回源补全账号资料（占位名/缺失手机号 → 服务端真实昵称与脱敏手机号），返回更新后的列表 */
export const refreshAccountProfiles = () => invoke<Account[]>("refresh_account_profiles");
/** 导入账号：`id` / `created_at` 交给后端补（见 `NewAccount`） */
export const importAccounts = (accounts: NewAccount[]) =>
  invoke<Account[]>("import_accounts", { accounts });
export const removeAccount = (id: string) =>
  invoke<Account[]>("remove_account", { id });
export const discoverLocal = () => invoke<Account[]>("discover_local");
export const checkinOne = (id: string) => invoke<CheckinResult>("checkin_one", { id });
export const checkinAll = () => invoke<CheckinResult[]>("checkin_all");
/** 每个账号的签到状态 + **账号已有积分**（后端直接返回结构化数据，前端不再自行解析 JSON） */
export const checkinStatus = () => invoke<AcctStatus[]>("checkin_status");
/** 刷新**单个账号**的状态与额度用量（资源包弹窗的刷新按钮用），口径与 `checkin_status` 完全一致 */
export const refreshAccountStatus = (id: string) =>
  invoke<AcctStatus>("refresh_account_status", { id });
export const getSettings = () => invoke<Settings>("get_settings");
export const saveSettings = (settings: Settings) =>
  invoke<Settings>("save_settings", { settings });
/** 统一日志流（签到 / 续签 / 通知 / 系统 + 接管动态），最新在前 */
export const getLogs = () => invoke<LogEntry[]>("get_logs");
/** 清空**全部**日志：应用日志与接管动态一起清（界面上是同一张流水） */
export const clearLogs = () => invoke<void>("clear_logs");

/** 上传：创建 / 复用本机凭证池，返回 uuid —— 唯一要展示给用户复制的东西 */
export const brokerUpload = () => invoke<PoolOp>("broker_upload");
/** 绑定别处复制过来的 uuid（成功后立刻整池同步一轮，把本地独有的账号也推上去） */
export const brokerLink = (uuid: string) => invoke<PoolOp>("broker_link", { uuid });
/** 解绑：摘掉本地 uuid，本机移除与云端重复的凭证（云端那一池保留） */
export const brokerUnbind = () => invoke<BrokerStatus>("broker_unbind");
/** 只读状态（绑没绑 / uuid / 版本 / 上次同步 / 续签设备）。无副作用，可随时轮询 */
export const brokerState = () => invoke<BrokerStatus>("broker_state");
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
/**
 * 直接读云端那一池（缓存 60 秒，`force = true` 强制刷新）。
 * 打不通云端时后端回落到旧缓存，返回值里 `stale = true`、`error` 说明原因。
 */
export const brokerCloudSnapshot = (force = false) =>
  invoke<CloudSnapshot>("broker_cloud_snapshot", { force });
/** 从云端池删除一条（按 key，不要求本机有副本）；返回更新后的缓存视图 */
export const brokerDeleteCloudAccount = (key: string) =>
  invoke<CloudSnapshot | null>("broker_delete_cloud_account", { key });
/** 从「已删除」恢复一条：重建本机账号，下一轮同步随整池 PUT 复活；返回更新后的缓存视图 */
export const brokerRestoreAccount = (key: string) =>
  invoke<CloudSnapshot | null>("broker_restore_account", { key });
/**
 * 手动跑一轮**双向**整池同步（绕过两分钟节流）：
 * 云端新票 / 新账号 → 本机，本机新票 / 新账号 → 云端。
 * 未绑定时后端直接报错，不会静默跳过。
 */
export const brokerSyncNow = () => invoke<SyncReport>("broker_sync_now");
export const oauthStart = () => invoke<OAuthStart>("oauth_start");
export const oauthPoll = (loginId: string) =>
  invoke<OAuthPoll>("oauth_poll", { loginId });
export const openExternal = (url: string) => invoke<void>("open_external", { url });

export const getTakeoverStatus = () => invoke<TakeoverStatus>("takeover_status");
export const enableTakeover = () => invoke<TakeoverStatus>("takeover_enable");
export const disableTakeover = () => invoke<TakeoverStatus>("takeover_disable");
/** 接管动态（最新在前）：谁用了哪个账号、有没有限流换号、代理是否报错 */
export const takeoverEvents = () => invoke<JournalEvent[]>("takeover_events");
export const clearTakeoverEvents = () => invoke<void>("clear_takeover_events");
// 「打 / 还原 Trae CN 补丁」这两个动作**没有独立命令**：补丁的生命周期已经并进
// `takeover_enable` / `takeover_disable`（开接管自动打、关接管自动还原），
// 界面因此不需要、也不应该再单独碰它 —— 见 `src-tauri/src/commands.rs` 的补丁小节。
/** 当前接管规则（`proxy-rules.json`）。写入后**立即生效**（读侧只有 1 秒缓存）。 */
export const getTakeoverRules = () => invoke<TakeoverRules>("takeover_rules");
export const saveTakeoverRules = (rules: TakeoverRules) =>
  invoke<TakeoverRules>("takeover_save_rules", { rules });

// ── 积分简报 ─────────────────────────────────────────────────

/**
 * 读积分简报的**日条目**（后端现算：当天时条目之和，不落盘），新的在前。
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

/** macOS：开启接管前无损预检「App 管理」写权限（只 open 不写，不改客户端任何文件） */
export const checkTakeoverPermission = () =>
  invoke<import("./types").AppPermissionStatus>("check_takeover_permission");

/** 打开 macOS「App 管理」授权面板（深链，仅 macOS 可用） */
export const openAppManagement = () => invoke<void>("open_app_management");
