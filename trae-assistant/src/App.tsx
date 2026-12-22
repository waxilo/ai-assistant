import { useCallback, useEffect, useState, type ReactNode } from "react";
import { getVersion } from "@tauri-apps/api/app";
import { listen } from "@tauri-apps/api/event";
import brandIcon from "../src-tauri/icons/icon-source.svg";
import {
  listAccounts,
  checkinStatus,
  refreshAccountStatus,
  checkinAll,
  checkinOne,
  removeAccount,
  getSettings,
  saveSettings,
  refreshAccountProfiles,
  brokerState,
  brokerUpload,
  brokerLink,
  brokerUnbind,
  brokerSyncNow,
  brokerClaimRenewer,
  brokerReleaseRenewer,
  brokerDeleteCloudAccount,
  BRIEFING_SEALED_EVENT,
} from "./api";
import type {
  AcctStatus,
  Account,
  BrokerStatus,
  CloudSnapshot,
  Page,
  Settings,
} from "./types";
import { accountKey, accountLabel, type ConfirmReq, type Toast } from "./common";
import { ConfirmDialog } from "./components/ConfirmDialog";
import { TitleBar } from "./components/TitleBar";
import { BrokerBindModal, PoolIssuedModal } from "./components/BrokerModals";
import {
  IconUsers,
  IconSwap,
  IconList,
  IconGear,
  IconUserPlus,
  IconRefresh,
  IconActivity,
  IconDownload,
  IconCircleCheck,
  IconAlertTriangle,
  IconInfo,
} from "./components/Icons";
import AccountsPage from "./pages/AccountsPage";
import TakeoverPage from "./pages/TakeoverPage";
import BriefingPage from "./pages/BriefingPage";
import LogsPage from "./pages/LogsPage";
import SettingsPage from "./pages/SettingsPage";
import AddAccountModal from "./pages/AddAccountModal";
import {
  autoUpdateProgress,
  checkAndInstall,
  downloadProgress,
  formatBytes,
  probeUpdate,
  type AutoUpdateEvent,
  type UpdateProgress,
} from "./updater";

/**
 * 应用外壳：左侧悬浮导航卡 + 固定页头 + 独立滚动的内容区。
 *
 * ## 为什么「切 tab 卡」——以及这里怎么解决
 *
 * 早期实现把 4 个页面**全部常驻挂载**、只用 CSS 切可见性。那有四个叠加的代价：
 * 1. 每次点导航都会 `setPage` → `App` 重渲染 → **4 个页面全部重渲染**（表格、日志列表
 *    逐行 reconcile，哪怕它们是 `display:none`）；
 * 2. 隐藏页面里的定时器仍在跑（接管页轮询一次 IPC）；
 * 3. `display:none → block` 会让浏览器重新 layout 整棵子树；
 * 4. 页面切换动画用了 `transform`，给一个很大的子树建了合成层。
 *
 * 现在：**只渲染当前页**（其余页面根本不在 DOM 里，没有 reconcile、没有轮询、
 * 没有 layout），并把**跨页共享的数据上提到这里**（`accounts` / `statuses` /
 * `brokerStatus`）—— 这样重新挂载一个页面时不会重新拉数据，「切回来」是零成本的。
 * 页面组件都用 `React.memo` 包了：toast 之类的外层状态变化不会再带着整页一起重渲染。
 *
 * ⚠️ 前端只能解决「重渲染 / 布局」这一半。真正把窗口卡住的是**后端**那条同步命令：
 * 切到接管页会调 `takeover_status`，而它跑在主线程上、内部还会 spawn `tasklist`
 * （见 `src-tauri/src/commands.rs` 与 `proc.rs` 的说明）。这一半在 Rust 侧修掉了。
 *
 * ## 页头为什么提到 App
 *
 * 页头承载「这一页是什么 + 这一页现在什么状态 + 这一页能做什么」。它与页面内容是
 * **同一层语义**，但页面主体是「列表/表单」，页头是「工具条」—— 放在页面内部会让
 * 每个页面各写一套标题样式与按钮排布（旧版就是这样：账号页把四个按钮塞进卡片标题行，
 * 接管页又没有标题）。所以动作的实现留在 App，页面只负责渲染主体。
 */
const NAV: { key: Page; label: string; Icon: (p: { size?: number }) => ReactNode }[] = [
  { key: "accounts", label: "账号与签到", Icon: IconUsers },
  { key: "takeover", label: "智能接管", Icon: IconSwap },
  { key: "briefing", label: "积分简报", Icon: IconActivity },
  { key: "logs", label: "日志管理", Icon: IconList },
  { key: "settings", label: "设置", Icon: IconGear },
];

const PAGE_TITLES: Record<Page, string> = {
  accounts: "账号与签到",
  takeover: "智能接管",
  briefing: "积分简报",
  logs: "日志管理",
  settings: "设置",
};

/** 页头图标与侧栏图标同源 —— 两处各写一份必然分叉 */
const PAGE_ICON: Record<Page, (p: { size?: number }) => ReactNode> = {
  accounts: IconUsers,
  takeover: IconSwap,
  briefing: IconActivity,
  logs: IconList,
  settings: IconGear,
};

// 后台轮询新版本：首次延迟 3s 让首屏先渲染完，之后每 5 分钟问一次
//（GitHub 未认证接口限额 60 次/小时，这个频率远在限额内）。
const UPDATE_FIRST_DELAY_MS = 3_000;
const UPDATE_INTERVAL_MS = 5 * 60 * 1000;

export default function App() {
  const [page, setPage] = useState<Page>("accounts");
  const [settings, setSettings] = useState<Settings | null>(null);
  const [version, setVersion] = useState("");
  /** 后台轮询发现的新版本（侧边栏「设置」上的黄点常驻，直到更新完成） */
  const [updateVersion, setUpdateVersion] = useState<string | null>(null);
  /**
   * 应用更新：**全局任务状态**。持在 App 而非设置页 —— 下载是整机动作，切页不能丢；
   * 侧边栏底部常驻一条进行中的进度条（见 .sidebar-update），error / no-update 走 toast。
   */
  const [updateStatus, setUpdateStatus] = useState<UpdateProgress | null>(null);
  const [updateBusy, setUpdateBusy] = useState(false);
  const [toast, setToast] = useState<Toast>(null);
  const [confirmReq, setConfirmReq] = useState<ConfirmReq | null>(null);
  const [adding, setAdding] = useState(false);
  /**
   * 凭证池的绑定状态（只读）。
   *
   * 真相在后端进程里（`broker::status()` 读的是内存中的运行时状态），前端只负责展示与
   * 触发动作。放在 App 而不是账号页：那一栏在「账号为空」时也要画得出来，
   * 而空态是在页面自己那里提前 return 的。
   */
  const [brokerStatus, setBrokerStatus] = useState<BrokerStatus | null>(null);
  /** 上传 / 绑定 / 解绑都在打网络，三者互斥：一个开关统一禁用 */
  const [brokerBusy, setBrokerBusy] = useState(false);
  const [brokerModal, setBrokerModal] = useState<
    | null
    | { type: "brokerLink" }
    | { type: "poolIssued"; uuid: string; message: string }
  >(null);

  // ↓ 跨页共享数据（上提到这里，页面重新挂载时不重新拉取）
  const [accounts, setAccounts] = useState<Account[]>([]);
  const [statuses, setStatuses] = useState<Record<string, AcctStatus>>({});
  /** 正在签到的账号 id；"all" 表示批量签到在跑 */
  const [busy, setBusy] = useState<{ ids: Set<string>; all: boolean; refresh: boolean }>({
    ids: new Set(),
    all: false,
    refresh: false,
  });

  const showToast = useCallback((t: Toast) => {
    setToast(t);
    if (t) window.setTimeout(() => setToast(null), 3200);
  }, []);

  /**
   * 自研确认框：不使用 window.confirm —— Tauri 的 WebView 未实现原生 confirm 面板，
   * 调用会静默返回 false，导致删除/清空这类操作永远不执行。
   */
  const askConfirm = useCallback(
    (opts: Omit<ConfirmReq, "resolve">) =>
      new Promise<boolean>((resolve) => setConfirmReq({ ...opts, resolve })),
    []
  );
  const resolveConfirm = useCallback(
    (ok: boolean) => {
      confirmReq?.resolve(ok);
      setConfirmReq(null);
    },
    [confirmReq]
  );

  /** 重拉凭证池绑定状态（上传 / 绑定 / 解绑 / 同步后都调用，让那一栏跟上后端） */
  const refreshBroker = useCallback(async () => {
    try {
      setBrokerStatus(await brokerState());
    } catch {
      /* 状态拉取失败不打扰用户：下一次动作会再拉 */
    }
  }, []);

  /**
   * 拉取每个账号的签到状态与积分（每个账号一次请求，属于重活，故只在必要时调用）。
   *
   * 后端这一趟会顺带做「整池同步 + 按需续签」（见 `commands::checkin_status`），
   * 所以结束时要重拉凭证池状态 —— 否则「上次同步 / 出错」那行横幅停在旧值上，
   * 用户点了刷新却看不到它到底去没去云端。
   */
  const refreshStatus = useCallback(async (): Promise<string | null> => {
    let err: string | null = null;
    try {
      const st = await checkinStatus();
      setStatuses(Object.fromEntries(st.map((s) => [s.id, s])));
    } catch (e) {
      err = String(e);
    }
    void refreshBroker();
    return err;
  }, [refreshBroker]);

  const reloadAccounts = useCallback(async () => setAccounts(await listAccounts()), []);

  /**
   * 只刷**一个账号**的状态与额度（资源包弹窗的刷新按钮用）。
   *
   * 后端走的是与 `refreshStatus` 完全同一套采集（见 `commands::account_status_entry`），
   * 只是范围收敛到一个账号 —— 弹窗只关心这一个账号的资源包，
   * 为它跑一遍全量会把每个账号都挨个打一遍接口。成功就把新状态并进表里，
   * 失败返回错误文本，由弹窗就地展示。
   */
  const refreshOneStatus = useCallback(async (id: string): Promise<string | null> => {
    try {
      const st = await refreshAccountStatus(id);
      setStatuses((prev) => ({ ...prev, [st.id]: st }));
      return null;
    } catch (e) {
      return String(e);
    }
  }, []);

  useEffect(() => {
    getSettings().then(setSettings).catch(() => {});
    getVersion().then(setVersion).catch(() => {});
    listAccounts().then(setAccounts).catch(() => {});
    brokerState().then(setBrokerStatus).catch(() => {});
    // 账号资料补全：真昵称（GetUserInfo.ScreenName）与脱敏手机号（NonPlainTextMobile）都只能
    // 从服务端查，所以启动后按需回源一次 —— 把「浏览器登录账号」/手机号当名字这类占位值换成
    // 真名，并给缺手机号的账号补上。不阻塞首屏：先渲染本地列表，拿到结果再覆盖
    //（后端只对资料不全的账号发请求，离线时静默返回原列表）。
    refreshAccountProfiles().then(setAccounts).catch(() => {});
    void refreshStatus();
    // 简报每小时固化时后端会顺手把采样回写进 accounts.json（见 `commands::fetch_samples`），
    // 这里跟着重拉一遍账号列表：简报页的「当前剩余」与账号页的积分快照都读
    // `credit_snapshot`，不刷新就会停在进入应用时的旧值上。
    const un = listen(BRIEFING_SEALED_EVENT, () => {
      listAccounts().then(setAccounts).catch(() => {});
    });
    return () => {
      void un.then((f) => f());
    };
  }, [refreshStatus]);

  // 后台定时检查新版本。窗口被隐藏时 webview 仍在跑（点红按钮只是 hide、不销毁窗口），
  // 所以常驻期间定时器一直有效。查到新版本就点亮黄点，查询失败则保留上一次结果。
  useEffect(() => {
    let alive = true;
    const run = async () => {
      try {
        const v = await probeUpdate();
        if (alive) setUpdateVersion(v);
      } catch (e) {
        // 轮询失败一律静默：网络抖动、代理不通都是常态，不该弹提示打扰用户。
        // 想看明确报错就到设置页手动点「检查更新」。
        console.warn("后台检查更新失败：", e);
      }
    };
    const first = window.setTimeout(run, UPDATE_FIRST_DELAY_MS);
    const timer = window.setInterval(run, UPDATE_INTERVAL_MS);
    return () => {
      alive = false;
      window.clearTimeout(first);
      window.clearInterval(timer);
    };
  }, []);

  /**
   * 触发检查并安装 —— 实现与状态都在这一层，下载是整机动作，切页既不会中断也不会丢进度。
   * 黄点只在「确认没有新版本」或「更新完成」时熄灭；更新失败保留，提醒用户还可以再试。
   */
  const runUpdate = useCallback(async () => {
    if (updateBusy) return;
    setUpdateBusy(true);
    setUpdateStatus({ status: "checking", message: "正在检查更新…" });
    await checkAndInstall((p) => {
      setUpdateStatus(p);
      if (p.status === "error") showToast({ kind: "err", text: p.message });
      if (p.status === "no-update") showToast({ kind: "info", text: p.message });
      if (p.status === "available") setUpdateVersion(p.version ?? null);
      else if (p.status === "no-update" || p.status === "updated")
        setUpdateVersion(null);
    });
    setUpdateBusy(false);
  }, [showToast, updateBusy]);

  /**
   * 后端静默更新（设定时刻自动跑，见 src-tauri/src/autoupdate.rs）。
   *
   * 它把每个阶段播报过来，这里只把结论并进同一条 `updateStatus`：
   * 深夜没人在看时，这一条是给「第二天打开窗口」的人留的解释 —— 为什么应用昨晚
   * 自己重启过一次。**不弹 toast、不弹确认框**，静默就是字面意思。
   */
  useEffect(() => {
    const un = listen<AutoUpdateEvent>("auto-update", (e) => {
      const p = e.payload;
      setUpdateStatus(autoUpdateProgress(p));
      if (p.stage === "available") {
        // 整条链路已经开跑：占住「立即更新」按钮，别让用户叠一次安装
        setUpdateBusy(true);
        setUpdateVersion(p.version);
      } else if (p.stage === "failed") {
        // 失败必须放开按钮，否则界面卡在「检查中…」上再也点不动
        setUpdateBusy(false);
      }
      // installing 之后 Windows 上进程直接退出（安装器接管），不必复位
    });
    return () => {
      void un.then((f) => f());
    };
  }, []);

  /** 设置改动：乐观写内存 + 落盘，失败弹 toast（设置页不弹成功提示，避免每次改动都刷屏） */
  const update = useCallback(
    (patch: Partial<Settings>) => {
      setSettings((prev) => {
        const next = { ...(prev ?? ({} as Settings)), ...patch };
        saveSettings(next).then(setSettings).catch((e) => showToast({ kind: "err", text: "保存失败：" + e }));
        return next;
      });
    },
    [showToast]
  );

  const runCheckinAll = useCallback(async () => {
    setBusy((s) => ({ ...s, all: true }));
    try {
      const res = await checkinAll();
      await reloadAccounts();
      const ok = res.filter((r) => r.success && !r.already).length;
      const already = res.filter((r) => r.already).length;
      // 「活动未开」既不是成功也不是失败，单独一框 —— 上一版它被算进「失败」，与推送口径相反
      const inactive = res.filter((r) => !r.success && !r.already && r.inactive).length;
      const fail = res.filter((r) => !r.success && !r.already && !r.inactive).length;
      showToast({
        // 「活动未开」不是失败但也没签上：toast 用提示色，别报成一片绿
        kind: fail > 0 ? "err" : inactive > 0 ? "info" : "ok",
        text: `全部完成：成功 ${ok} / 已签 ${already} / 活动未开 ${inactive} / 失败 ${fail}`,
      });
    } catch (e) {
      showToast({ kind: "err", text: "批量签到失败：" + e });
    } finally {
      setBusy((s) => ({ ...s, all: false }));
      void refreshStatus();
    }
  }, [reloadAccounts, refreshStatus, showToast]);

  const runCheckinOne = useCallback(
    async (id: string) => {
      setBusy((s) => ({ ...s, ids: new Set(s.ids).add(id) }));
      try {
        const r = await checkinOne(id);
        await reloadAccounts();
        const kind = r.already || r.success ? "ok" : "err";
        const tag = r.already ? "已签" : r.success ? "成功" : "失败";
        showToast({ kind, text: `[${tag}] ${r.message}` });
      } catch (e) {
        showToast({ kind: "err", text: "签到失败：" + e });
      } finally {
        setBusy((s) => {
          const ids = new Set(s.ids);
          ids.delete(id);
          return { ...s, ids };
        });
        void refreshStatus();
      }
    },
    [reloadAccounts, refreshStatus, showToast]
  );

  const runRefresh = useCallback(async () => {
    setBusy((s) => ({ ...s, refresh: true }));
    const err = await refreshStatus();
    await reloadAccounts().catch(() => {});
    setBusy((s) => ({ ...s, refresh: false }));
    if (err) showToast({ kind: "err", text: "刷新失败：" + err });
  }, [refreshStatus, reloadAccounts, showToast]);

  const removeOne = useCallback(
    async (a: Account) => {
      const body =
        a.origin === "cloud"
          ? `确认删除本机副本「${accountLabel(a.name, a.phone)}」？云端池不受影响；下一轮同步可能又把它拉回来。`
          : brokerStatus?.bound
          ? `确认删除「${accountLabel(a.name, a.phone)}」？绑定期间会随下一轮同步变成云端墓碑，之后可在「云端账号 → 已删除」里恢复。`
          : `确认删除「${accountLabel(a.name, a.phone)}」？`;
      const ok = await askConfirm({
        title: "删除账号",
        body,
        okText: "删除",
        danger: true,
      });
      if (!ok) return;
      try {
        setAccounts(await removeAccount(a.id));
        showToast({ kind: "ok", text: `已删除 ${accountLabel(a.name, a.phone)}` });
      } catch (e) {
        showToast({ kind: "err", text: "删除失败：" + e });
      }
    },
    [askConfirm, brokerStatus?.bound, showToast]
  );

  /**
   * 「云端账号」弹窗里的删除：删的是**云端池那一条**（按 key），本机有副本就一起移除。
   *
   * 返回值是后端更新后的云端读数（`null` = 用户取消 / 失败 / 还没读到云端）：
   * 弹窗拿它就地换列表，不必再打一趟云端（服务端要到下一轮同步才记墓碑）。
   */
  const removeCloudOne = useCallback(
    async (key: string, label: string): Promise<CloudSnapshot | null> => {
      const ok = await askConfirm({
        title: "从云端池删除",
        body: `确认从云端池删除「${label}」？下一轮同步会把它变成墓碑，之后可在「已删除」里恢复。`,
        okText: "删除",
        danger: true,
      });
      if (!ok) return null;
      try {
        const snap = await brokerDeleteCloudAccount(key);
        setAccounts((l) => l.filter((x) => accountKey(x) !== key));
        showToast({ kind: "ok", text: `已从云端池删除 ${label}` });
        return snap;
      } catch (e) {
        showToast({ kind: "err", text: "删除失败：" + String(e) });
        return null;
      }
    },
    [askConfirm, showToast]
  );

  const onImported = useCallback(
    (list: Account[]) => {
      setAccounts(list);
      void refreshStatus();
    },
    [refreshStatus]
  );

  /**
   * 把本机这一批账号整体上传到凭证管家：管家颁发一串 uuid 并当场绑定。
   *
   * 这是**整台机器**的动作，不是「某个账号」的 —— 所以它不收账号参数，也不去改任何一条
   * 账号。绑定后本地与云端是并集，账号本身若因合并而有变化，交给 `reloadAccounts` 整体刷新。
   *
   * ⚠️ **只在未绑定时可点**：已绑定时界面把按钮禁掉，后端也会拒绝（`broker::upload_guard`）。
   * 服务端建池只会新建、不会覆盖，放行一次就会在云端留下第二池、让两台机器各持一把闸。
   */
  const runBrokerUpload = useCallback(async () => {
    setBrokerBusy(true);
    try {
      const op = await brokerUpload();
      // 用弹窗而不是 toast：uuid 是唯一需要被**搬到别的机器**上去的东西，
      // 一条 3 秒就消失的提示等于没给（详见 PoolIssuedModal 的注释）
      setBrokerModal({ type: "poolIssued", uuid: op.uuid, message: op.message });
      await reloadAccounts();
      await refreshBroker();
    } catch (e) {
      showToast({ kind: "err", text: "上传失败：" + String(e) });
    } finally {
      setBrokerBusy(false);
    }
  }, [reloadAccounts, refreshBroker, showToast]);

  /**
   * 绑定别处复制过来的 uuid。
   *
   * **失败要往上抛**，由弹窗就地显示原因 —— 这一步最常见的错法是把 uuid 抄漏了几位，
   * 把弹窗关掉再让用户自己回忆哪里错了，等于把错误藏起来。
   */
  const submitBrokerLink = useCallback(
    async (uuid: string) => {
      setBrokerBusy(true);
      try {
        const op = await brokerLink(uuid);
        showToast({ kind: "ok", text: op.message });
        await reloadAccounts();
        await refreshBroker();
      } finally {
        setBrokerBusy(false);
      }
    },
    [reloadAccounts, refreshBroker, showToast]
  );

  /**
   * 解绑：摘掉本机 uuid，**云端那一池保留**（可能还绑着别的机器），
   * 本机「与云端一致」的账号从本地删除，token 在本机停用。
   *
   * 不可逆：删掉的本地账号不会自己回来（重新绑定同一 uuid 可拉回云端那批）。
   * 所以必须走一次确认，并且把后果原话说明。
   */
  const runBrokerUnbind = useCallback(async () => {
    const ok = await askConfirm({
      title: "解除绑定？",
      body: `解绑后本机回到单机运行：与云端那一池（${
        brokerStatus?.uuid?.slice(0, 8) ?? ""
      }…）重复的凭证会从本机移除，本机独有的账号保留；云端那一池保留，其他机器不受影响。`,
      okText: "解除绑定",
      danger: true,
    });
    if (!ok) return;
    setBrokerBusy(true);
    try {
      setBrokerStatus(await brokerUnbind());
      await reloadAccounts();
      showToast({ kind: "ok", text: "已解绑，本机与云端重复的凭证已移除" });
    } catch (e) {
      // 拿不到云端那一池时后端会拒绝，并保留本地绑定 —— 照实说，别让用户以为已经解绑了
      showToast({ kind: "err", text: String(e) });
    } finally {
      setBrokerBusy(false);
    }
  }, [askConfirm, brokerStatus?.uuid, reloadAccounts, showToast]);

  /**
   * 手动双向同步一轮：云端更新的票/账号拉到本机，本机更新的票/账号回写云端。
   *
   * 为什么要有这个按钮：自动那轮只在**抢到闸**时跑，而闸可能长时间在别的机器手里，
   * 加上两分钟节流 —— 本机刚重新登录拿到新票却推不上去，别的机器就一直领过期票，
   * 反过来也一样。点一下就是「现在就把两侧对齐」，结果原话 toast 出来。
   */
  const runBrokerSync = useCallback(async () => {
    setBrokerBusy(true);
    try {
      const rep = await brokerSyncNow();
      showToast({
        // 被跳过（闸在别的机器手里 / 池在冷静期）不是错，但也不能报成同步好了
        kind: rep.failed > 0 ? "err" : rep.deferred ? "info" : "ok",
        text: rep.message,
      });
      await reloadAccounts();
      await refreshBroker();
    } catch (e) {
      showToast({ kind: "err", text: "同步失败：" + String(e) });
    } finally {
      setBrokerBusy(false);
    }
  }, [reloadAccounts, refreshBroker, showToast]);

  /**
   * 把本机设为这一池的续签设备。
   *
   * 云端一个池只认一个组合 id：成功之后，云端同步账号才由本机续签。
   * 池上已有别的设备时后端拒绝并说明「先在旧设备取消」，这里照实转达。
   */
  const runBrokerClaimRenewer = useCallback(async () => {
    setBrokerBusy(true);
    try {
      setBrokerStatus(await brokerClaimRenewer());
      showToast({ kind: "ok", text: "本机已设为续签设备" });
    } catch (e) {
      showToast({ kind: "err", text: String(e) });
    } finally {
      setBrokerBusy(false);
    }
  }, [showToast]);

  /**
   * 取消本机的续签设备身份。10 秒内没有新设备接手，后端会自动写回去
   * （界面按 `grace_until` 显示倒计时并轮询状态）。
   */
  const runBrokerReleaseRenewer = useCallback(async () => {
    const ok = await askConfirm({
      title: "取消本机续签？",
      body: "云端会把这一池的续签设备清空：在你到新设备上点「设为本机续签」之前，云端同步账号不会续签。10 秒内没有新设备接手，本机会自动恢复为续签设备。",
      okText: "取消续签",
    });
    if (!ok) return;
    setBrokerBusy(true);
    try {
      setBrokerStatus(await brokerReleaseRenewer());
      showToast({
        kind: "info",
        text: "已取消本机续签，10 秒内没有新设备接手会自动恢复",
      });
    } catch (e) {
      showToast({ kind: "err", text: String(e) });
    } finally {
      setBrokerBusy(false);
    }
  }, [askConfirm, showToast]);

  /** 页头右侧只放当前页的动作，状态一律交给页面内容表达 */
  const pagebarRight = () => {
    if (page !== "accounts") return null;
    return (
      <div className="action-group">
        <button className="btn ghost" onClick={() => setAdding(true)}>
          <IconUserPlus size={15} />
          添加账号
        </button>
        <button
          className="btn ghost"
          disabled={busy.refresh || accounts.length === 0}
          onClick={() => void runRefresh()}
        >
          <IconRefresh size={15} className={busy.refresh ? "spin" : undefined} />
          刷新状态
        </button>
        <button
          className="btn primary"
          disabled={busy.all || accounts.length === 0}
          onClick={() => void runCheckinAll()}
        >
          {busy.all ? "签到中…" : "全部签到"}
        </button>
      </div>
    );
  };

  return (
    <div className="app">
      <TitleBar />
      <div className="app-body">
      <aside className="sidebar">
        <div className="brand">
          <span className="logo">
            <img src={brandIcon} alt="" aria-hidden="true" />
          </span>
          <div className="brand-text">
            <span className="brand-name">Trae Assistant</span>
            <span className="brand-ver">v{version || "…"}</span>
          </div>
        </div>

        <nav className="nav">
          {NAV.map(({ key, label, Icon }) => (
            <button
              key={key}
              className={"nav-item" + (page === key ? " active" : "")}
              onClick={() => setPage(key)}
              title={label}
            >
              <span className="nav-icon">
                <Icon />
              </span>
              <span className="nav-label">{label}</span>
              {key === "takeover" && settings?.takeover_enabled && (
                <span className="nav-dot" title="接管生效中" />
              )}
              {key === "settings" && updateVersion !== null && (
                <span
                  className="nav-dot warn"
                  title={`有新版本 v${updateVersion} 可更新`}
                />
              )}
            </button>
          ))}
        </nav>

        {/* 全局更新状态：离开设置页后仍在侧边栏底部常驻，切页不丢进度。
            停留在设置页时进度就在第一张卡片里，这里不再重复。
            error / no-update 已由 runUpdate 弹 toast，不在这里占位。 */}
        {updateStatus &&
          page !== "settings" &&
          (updateStatus.status === "checking" ||
            updateStatus.status === "downloading" ||
            updateStatus.status === "installing" ||
            updateStatus.status === "updated") && (
            <div className="sidebar-update">
              <div className="sidebar-update-title">
                <IconDownload size={13} />
                应用更新
              </div>
              <div className="upd-status">{updateStatus.message}</div>
              {(() => {
                const dl = downloadProgress(updateStatus);
                if (!dl) return null;
                return (
                  <div className="upd-row">
                    {dl.percent !== null && (
                      <div className="upd-progress-wrap">
                        <div
                          className="upd-progress-bar"
                          style={{ width: `${dl.percent}%` }}
                        />
                      </div>
                    )}
                    <div className="upd-progress-text">
                      {dl.percent === null
                        ? `已下载 ${formatBytes(dl.downloaded)}`
                        : `${formatBytes(dl.downloaded)} / ${formatBytes(dl.total)} · ${dl.percent}%`}
                    </div>
                  </div>
                );
              })()}
            </div>
          )}
      </aside>

      <div className="main">
        <header className="pagebar">
          <div className="pagebar-left">
            <span className="pagebar-icon">
              {(() => {
                const I = PAGE_ICON[page];
                return <I size={18} />;
              })()}
            </span>
            <div className="pagebar-titles">
              <h2>{PAGE_TITLES[page]}</h2>
            </div>
          </div>
          <div className="pagebar-right">{pagebarRight()}</div>
        </header>

        <main className="content">
          {/* 只渲染当前页；`key` 让重新进入该页时重播一次入场动画 */}
          <div className="panel-page" key={page}>
            {page === "accounts" && (
              <AccountsPage
                accounts={accounts}
                statuses={statuses}
                busyIds={busy.ids}
                onCheckinOne={(id) => void runCheckinOne(id)}
                onRemove={(a) => void removeOne(a)}
                onRefreshAccountStatus={refreshOneStatus}
                brokerStatus={brokerStatus}
                brokerBusy={brokerBusy}
                onBrokerUpload={() => void runBrokerUpload()}
                onBrokerLink={() => setBrokerModal({ type: "brokerLink" })}
                onBrokerUnbind={() => void runBrokerUnbind()}
                onBrokerSync={() => void runBrokerSync()}
                onBrokerClaim={() => void runBrokerClaimRenewer()}
                onBrokerRelease={() => void runBrokerReleaseRenewer()}
                onRefreshBroker={refreshBroker}
                onRemoveCloud={removeCloudOne}
                reload={reloadAccounts}
              />
            )}
            {page === "takeover" && (
              <TakeoverPage
                settings={settings}
                update={update}
                notify={showToast}
                accounts={accounts}
              />
            )}
            {page === "briefing" && settings && (
              <BriefingPage
                accounts={accounts}
                settings={settings}
                askConfirm={askConfirm}
                onSettings={setSettings}
                onToast={showToast}
              />
            )}
            {page === "logs" && (
              <LogsPage askConfirm={askConfirm} onToast={showToast} />
            )}
            {page === "settings" && (
              <SettingsPage
                settings={settings}
                update={update}
                version={version}
                updateStatus={updateStatus}
                updateBusy={updateBusy}
                onRunUpdate={() => void runUpdate()}
                updateVersion={updateVersion}
              />
            )}
          </div>
        </main>
      </div>
      </div>

      {toast && (
        <div className={`toast toast-${toast.kind}`} role="status">
          <span className="toast-icon">
            {toast.kind === "ok" ? (
              <IconCircleCheck size={15} />
            ) : toast.kind === "err" ? (
              <IconAlertTriangle size={15} />
            ) : (
              <IconInfo size={15} />
            )}
          </span>
          {toast.text}
        </div>
      )}

      {adding && (
        <AddAccountModal
          onClose={() => setAdding(false)}
          onImported={onImported}
          notify={showToast}
        />
      )}
      {brokerModal?.type === "brokerLink" && (
        <BrokerBindModal
          onBind={submitBrokerLink}
          onClose={() => setBrokerModal(null)}
        />
      )}
      {brokerModal?.type === "poolIssued" && (
        <PoolIssuedModal
          uuid={brokerModal.uuid}
          message={brokerModal.message}
          onClose={() => setBrokerModal(null)}
          onToast={showToast}
        />
      )}
      {confirmReq && <ConfirmDialog req={confirmReq} onDone={resolveConfirm} />}
    </div>
  );
}
