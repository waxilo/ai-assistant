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
  GatewayState,
  ChatModel,
  CodexState,
  CodexRestartOutcome,
  QoderState,
} from "./types";

export const listAccounts = () => invoke<Account[]>("list_accounts");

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

/** 发一条测试通知，返回推送服务的原始响应 */
export const testNotify = (webhook: string) =>
  invoke<string>("test_notify", { webhook });

/** 是否已注册开机自启动（以操作系统为准） */
export const getAutostart = () => invoke<boolean>("get_autostart");

/** 开启/关闭开机自启动，返回落定后的真实状态 */
export const setAutostart = (enabled: boolean) =>
  invoke<boolean>("set_autostart", { enabled });

export const appVersion = () => invoke<string>("app_version");

export const getLogs = () => invoke<LogEntry[]>("get_logs");

/** 清空全部日志（应用日志 + 接管动态），不可恢复 */
export const clearLogs = () => invoke<void>("clear_logs");

/** 网关当前状态：是否真的在监听、端口、上次绑定失败的原因 */
export const gatewayStatus = () => invoke<GatewayState>("gateway_status");

/** 重新签发网关 API Key（只影响客户端配置，不碰账号凭证），返回新 Key */
export const gatewayKeyRotate = () => invoke<string>("gateway_key_rotate");

/**
 * 上游可用的对话模型清单（接入 Codex 弹窗的候选集，也是手动填客户端时照着抄的那份）。
 *
 * 已滤掉嵌入/重排/绘图这类非对话模型，并按「免费 → 倍率升序 → 未知垫底」排好。
 */
export const chatModels = () => invoke<ChatModel[]>("chat_models");

/**
 * Codex 接入状态 —— **只读**，不碰任何文件。
 *
 * ⚠️ 它与下面的 connect/disconnect 是配套的：本应用会改写
 * `~/.codex/config.toml`，所以必须能看见状态、也能原样撤回。
 */
export const codexStatus = () => invoke<CodexState>("codex_status");

/** Codex 桌面应用现在在不在跑（界面据此决定要不要提示「重启才生效」） */
export const codexAppRunning = () => invoke<boolean>("codex_app_running");

/**
 * 一键接入：把本网关写进 Codex 的 `config.toml` + 生成模型目录。
 *
 * `models` 是勾选的 slug 列表，`defaultModel` 必须在里面。后端会先查
 * 「网关在监听」与「Key 非空」——否则写进去的是一份连不上的配置。
 */
export const codexConnect = (models: string[], defaultModel: string) =>
  invoke<CodexState>("codex_connect", { models, defaultModel });

/** 断开：删 provider 段、把改过的键恢复成备份里的原值、清掉模型目录 */
export const codexDisconnect = () => invoke<CodexState>("codex_disconnect");

/** 重启 Codex 桌面应用（它只在启动时读一次配置，接入/断开后不重启不生效） */
export const codexRestart = () =>
  invoke<CodexRestartOutcome>("codex_restart");

/**
 * Qoder 接入状态 —— **只读**，不碰任何文件。
 *
 * 与 Codex 接入同构：会改写 `~/.qoder-cn/settings.json` / `~/.qoder/settings.json`
 * 的自定义 provider，所以必须能看见状态、也能原样撤回。
 */
export const qoderStatus = () => invoke<QoderState>("qoder_status");

/**
 * 一键接入 Qoder：把本网关写进 Qoder 的自定义 provider（openai-compatible）。
 *
 * `models` 是勾选的 slug 列表，`defaultModel` 必须在里面。后端会先查
 * 「网关在监听」与「Key 非空」。
 */
export const qoderConnect = (models: string[], defaultModel: string) =>
  invoke<QoderState>("qoder_connect", { models, defaultModel });

/** 断开：只删本网关写进 Qoder 的 provider 条目，其他配置原样保留 */
export const qoderDisconnect = () => invoke<QoderState>("qoder_disconnect");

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
