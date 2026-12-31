import { Fragment, memo, useCallback, useEffect, useMemo, useRef, useState } from "react";
import type {
  Account,
  AcctStatus,
  BrokerStatus,
  CloudAccount,
  CloudSnapshot,
  CreditPackage,
} from "../types";
import {
  accountKey,
  accountLabel,
  AccountCell,
  EmptyState,
  StatusDot,
  copyText,
  daysUntil,
  formatCredits,
  maskToken,
  needsRelogin,
  isAccountDead,
  tokenCountdown,
} from "../common";
import { brokerCloudSnapshot, brokerRestoreAccount, brokerSyncNow } from "../api";
import { Dialog } from "../components/Dialog";
import {
  IconUsers,
  IconTrash,
  IconCloud,
  IconUpload,
  IconSwap,
  IconLink,
  IconUnlink,
  IconList,
  IconRefresh,
  IconClock,
  IconCircleCheck,
  IconBolt,
  IconChevron,
  IconPower,
  IconShield,
} from "../components/Icons";

/**
 * 账号与签到页。
 *
 * **数据全部由外层（`App`）持有**：这里只做展示与触发，不做「挂载即拉取」。
 * 原因见 `App.tsx` 顶部说明 —— 页面每次切 tab 都会重新挂载，若把列表状态放在页面内部，
 * 每切一次回来就要重打一遍 `checkin_status`（每个账号两次网络请求），切 tab 会明显发顿。
 *
 * ⚠️ **续签没有任何按钮，也永远不会有**：token 续签由后端后台线程全自动完成
 * （启动即巡、之后每 30 分钟一轮），每次签到之前还会顺手续一次。所以这一页只负责
 * **把续签的结果显示出来** —— 那一列倒计时变长了，就是它干的活。
 */
interface Props {
  accounts: Account[];
  statuses: Record<string, AcctStatus>;
  /** 正在签到的账号 id */
  busyIds: Set<string>;
  onCheckinOne: (id: string) => void;
  onRemove: (a: Account) => void;
  /** 刷新单个账号的状态与额度（资源包弹窗的刷新按钮）；返回错误文本，null = 成功 */
  onRefreshAccountStatus: (id: string) => Promise<string | null>;
  /** 凭证池状态；null = 还没读到（首屏那一瞬） */
  brokerStatus: BrokerStatus | null;
  /** 上传 / 绑定 / 解绑进行中：三个动作都会打网络，按钮要一起禁用 */
  brokerBusy: boolean;
  onBrokerUpload: () => void;
  onBrokerLink: () => void;
  onBrokerUnbind: () => void;
  /** 手动双向同步：本机新票/新账号推上去，云端新票/新账号拉下来 */
  onBrokerSync: () => void;
  /** 把本机设为这一池的续签设备 */
  onBrokerClaim: () => void;
  /** 取消本机续签身份（10 秒内没有新设备接手会自动恢复） */
  onBrokerRelease: () => void;
  /** 只刷新凭证池状态（宽限倒计时轮询用） */
  onRefreshBroker: () => void;
  /** 云端池删除（按 key）：确认 + 调后端，返回更新后的云端读数；null = 取消/失败 */
  onRemoveCloud: (key: string, label: string) => Promise<CloudSnapshot | null>;
  /** 重拉本机账号列表（恢复云端账号后调用） */
  reload: () => Promise<void>;
}

/** 毫秒时间戳 → 人话的「多久之前」。 */
function sinceMs(ms: number): string {
  const min = Math.floor((Date.now() - ms) / 60000);
  if (min < 1) return "刚刚";
  if (min < 60) return `${min} 分钟前`;
  const hr = Math.floor(min / 60);
  if (hr < 24) return `${hr} 小时前`;
  return `${Math.floor(hr / 24)} 天前`;
}

/**
 * 可点的 uuid 胶囊：点一下把**完整**那串复制走，标签就地变「已复制」。
 *
 * 标签只显示前 8 位（完整串在 `title` 里），但复制的是完整值 ——
 * 搬去另一台机器靠的就是这串，截断显示只是为了让这一栏不至于被 36 个字符撑爆。
 * 复制失败时标签会说「复制失败」而不是静默什么都不做（那比不复制更糟）。
 */
function CopyChip({ uuid }: { uuid: string }) {
  const [state, setState] = useState<"idle" | "ok" | "err">("idle");
  return (
    <button
      type="button"
      className={`pool-chip${state === "ok" ? " ok" : ""}`}
      title={`点一下复制完整 uuid：${uuid}`}
      onClick={async () => setState((await copyText(uuid)) ? "ok" : "err")}
    >
      {state === "ok" ? "已复制" : state === "err" ? "复制失败" : `${uuid.slice(0, 8)}…`}
    </button>
  );
}

/** 「上次同步」那句人话。同步是热路径上两分钟一跳的东西，说清时刻比说「同步中」有用 */
function syncNote(status: BrokerStatus | null): string {
  if (!status) return "";
  if (status.syncing) return "；正在同步…";
  if (!status.last_ok_ms) return "；还没同步过";
  return `；上次同步 ${sinceMs(status.last_ok_ms)}`;
}

/**
 * 账号页的「云端凭证池」一栏：本机这批账号有没有托管到云端、要不要接上别的机器。
 *
 * 为什么它是**一整栏**而不是表格里的一列：一池一个 uuid、池内一把闸，绑定只有
 * 「全都绑了」和「全都没绑」两种状态。画到每一行上，会让人以为能逐个账号决定 ——
 * 而按账号分粒度恰恰是错的（两台机器可以各自拿着不同账号的闸、同时提交同一批账号，
 * 于是出现「一半新一半旧」这种谁也没签错的错状态）。
 */
function PoolBar({
  status,
  accountCount,
  cloudCount,
  busy,
  onUpload,
  onLink,
  onUnbind,
  onSync,
  onClaim,
  onRelease,
  onRefreshBroker,
  onOpenCloud,
}: {
  status: BrokerStatus | null;
  /** 本机账号数（上传 / 简介都按这个数说） */
  accountCount: number;
  /** 云端池在线条数（直接读云端；null = 还没读到） */
  cloudCount: number | null;
  busy: boolean;
  onUpload: () => void;
  onLink: () => void;
  onUnbind: () => void;
  onSync: () => void;
  /** 把本机设为这一池的续签设备（云端写入本机组合 id） */
  onClaim: () => void;
  /** 取消本机续签身份；10 秒内没有新设备接手会自动写回 */
  onRelease: () => void;
  /** 只刷新凭证池状态（宽限倒计时轮询用） */
  onRefreshBroker: () => void;
  /** 打开「云端账号」弹窗（在线 / 已删除都在里面） */
  onOpenCloud: () => void;
}) {
  const uuid = status?.uuid ?? null;
  const bound = Boolean(status?.bound && uuid);
  const renewer = renewerInfo(status, bound);
  const graceLeft = useGraceCountdown(status?.grace_until ?? null, onRefreshBroker);

  const note = (() => {
    // 错误优先：出过错的绑定状态比「已绑定」更该被看见
    if (status?.error) return status.error;
    if (bound) {
      return `本机 ${accountCount} 个账号与云端共用${syncNote(status)}`;
    }
    if (accountCount === 0) {
      return "绑定别的机器上的池即可接入账号。";
    }
    return `上传本机 ${accountCount} 个账号，供其他机器绑定共用`;
  })();

  return (
    <div className="pool-bar card">
      <span className="pool-bar-title">
        <span className="pool-bar-icon">
          <IconCloud size={16} />
        </span>
        云端凭证池
      </span>
      <span className={`pool-bar-note${status?.error ? " err" : ""}`} title={note}>
        {note}
      </span>
      {renewer && (
        <span
          className={`pool-renewer ${renewer.tone}`}
          title={
            graceLeft != null
              ? `${renewer.title}；已取消续签，${graceLeft} 秒内没有新设备接手会自动恢复`
              : renewer.title
          }
        >
          {renewer.label}
          {graceLeft != null && (
            <em className="pool-renewer-grace">{graceLeft}s 后自动恢复</em>
          )}
        </span>
      )}
      <span className="pool-bar-actions">
        {bound && uuid ? (
          <>
            <CopyChip uuid={uuid} />
            <button
              className="btn small"
              disabled={busy}
              onClick={onSync}
              title="与云端双向同步"
            >
              <IconSwap size={13} />
              同步
            </button>
            {/* 云端列表的独立入口：在线与已删除都在弹窗里，和主表互不影响 */}
            <button
              className="btn small ghost"
              disabled={busy}
              onClick={onOpenCloud}
              title="查看 / 管理云端账号"
            >
              <IconCloud size={13} />
              云端账号{cloudCount == null ? "" : ` ${cloudCount}`}
            </button>
            {renewer?.tone === "self" ? (
              <button
                className="btn small ghost"
                disabled={busy}
                onClick={onRelease}
                title="云端清空续签设备；10 秒内没有新设备接手，本机自动恢复"
              >
                <IconPower size={13} />
                取消本机续签
              </button>
            ) : renewer ? (
              <button
                className="btn small ghost"
                disabled={busy}
                onClick={onClaim}
                title={
                  renewer.tone === "other"
                    ? "这一池的续签设备是另一台机器；要换过来，先在那台机器上取消续签"
                    : "把本机设为这一池的续签设备：云端同步账号将由本机续签"
                }
              >
                <IconShield size={13} />
                设为本机续签
              </button>
            ) : null}
            <button
              className="btn small danger"
              disabled={busy}
              onClick={onUnbind}
              title="摘掉本机绑定，云端那一池保留"
            >
              <IconUnlink size={13} />
              解绑
            </button>
          </>
        ) : (
          <>
            <button
              className="btn small"
              disabled={busy || accountCount === 0}
              onClick={onUpload}
              title={
                accountCount === 0
                  ? "本机还没有账号可上传"
                  : "新建一池并上传本机账号"
              }
            >
              <IconUpload size={13} />
              {accountCount === 0 ? "上传本机账号" : `上传本机 ${accountCount} 个账号`}
            </button>
            <button className="btn small ghost" disabled={busy} onClick={onLink}>
              <IconLink size={13} />
              绑定云端凭证池
            </button>
          </>
        )}
      </span>
    </div>
  );
}

/**
 * 续签设备的短标签：完整组合 id 在 `title` 里，界面上只给「本机 / 其他机器 / 未指定」。
 *
 * 一个池只认一个组合 id（客户端类型 + 机器标识），所以这一栏说的是**整池**的事：
 * 云端同步账号由谁续签。本机登录的账号不受它影响（自己登的自己续）。
 */
function renewerInfo(
  status: BrokerStatus | null,
  bound: boolean
): { label: string; title: string; tone: "self" | "other" | "none" | "unknown" } | null {
  if (!status || !bound) return null;
  if (!status.renewer_known) {
    return {
      label: "续签设备：同步后可知",
      title: "本机还没跟云端同步过，暂时不知道这一池谁在续签",
      tone: "unknown",
    };
  }
  if (status.is_renewer) {
    return {
      label: "续签设备：本机",
      title: `本机组合 id：${status.self_id}`,
      tone: "self",
    };
  }
  if (status.renewer) {
    return {
      label: "续签设备：其他机器",
      title: `池上的续签设备是 ${status.renewer}；云端同步账号由它续签`,
      tone: "other",
    };
  }
  return {
    label: "续签设备：未指定",
    title:
      "没有设备认领这一池：云端同步账号暂不续签（本机登录的账号不受影响）",
    tone: "none",
  };
}

/**
 * 取消续签后的 10 秒倒计时：返回剩余秒数（没有宽限期时 `null`），并在到期前后轮询状态。
 *
 * 为什么要在前端轮询：宽限结束会发生两种事（本机自动写回 / 新设备接走后 409），
 * 都由后端那支定时任务更新内存；界面不主动问就还停在「未指定」。
 */
function useGraceCountdown(
  graceUntil: number | null,
  onRefresh: () => void
): number | null {
  const [, tick] = useState(0);
  useEffect(() => {
    if (graceUntil == null) return;
    const timer = window.setInterval(() => tick((n) => n + 1), 500);
    return () => window.clearInterval(timer);
  }, [graceUntil]);
  useEffect(() => {
    if (graceUntil == null) return;
    let alive = true;
    const poll = async () => {
      // 宽限结束后再问两三跳：写回是 10 秒整才发出的，内存更新还要一个来回
      while (alive && Date.now() < graceUntil + 5000) {
        await new Promise((r) => window.setTimeout(r, 1500));
        if (!alive) return;
        onRefresh();
      }
    };
    void poll();
    return () => {
      alive = false;
    };
  }, [graceUntil, onRefresh]);
  if (graceUntil == null) return null;
  return Math.max(0, Math.ceil((graceUntil - Date.now()) / 1000));
}

/** 读 JWT 载荷里的 `exp`（秒）。不是 JWT / 解不出来 / 载荷里没有 → `null`。 */
function jwtExp(token: string): number | null {
  const seg = token.split(".")[1];
  if (!seg) return null;
  try {
    // base64url → base64（换字符表 + 补 padding），再按 UTF-8 解出 JSON
    const b64 = seg.replace(/-/g, "+").replace(/_/g, "/");
    const pad = "=".repeat((4 - (b64.length % 4)) % 4);
    const json = JSON.parse(atob(b64 + pad)) as { exp?: unknown };
    return typeof json.exp === "number" ? json.exp : null;
  } catch {
    return null;
  }
}

/**
 * token 到期时间（毫秒）。**必须与后端 `renew::expiry_ms` 完全同源**：
 * 先读 JWT 载荷里的 `exp`（秒），再退回账号上的 `expires_at`
 * （浏览器登录给毫秒、本机登录态给秒，统一按「小于 1e12 视为秒」归一化）。
 *
 * 两边不同源就会出现「界面说还有 20 小时、后台认为已经进窗口」这种错位；
 * 而这一列现在是「自动续签在不在干活」的**唯一反馈**，所以不容许存在两套算法。
 */
function tokenExpiry(a: Account): number | null {
  const raw = jwtExp(a.token) ?? a.expires_at;
  if (typeof raw !== "number" || raw <= 0) return null;
  return raw < 1_000_000_000_000 ? raw * 1000 : raw;
}

/** 自动续签在「到期前 24 小时」内动手，所以剩余不足 24 小时就算没续上，要提出来。 */
const RENEW_WINDOW_MS = 24 * 3600 * 1000;

type Credits = {
  value: number | null;
  unlimited: boolean;
  /** 实时值没取到，显示的是账号上存的上次已知值 */
  stale: boolean;
  at: string;
  /** 最早到期时间（毫秒）；未知为 null */
  expiry: number | null;
  /** 逐额度包明细（名称 / 剩余 / 到期），供「资源包列表」弹窗 */
  packages: CreditPackage[] | null;
};

/**
 * 账号**已有积分**（当前剩余可用额度）：实时状态优先，取不到时回落到账号上存的快照。
 *
 * 两个值同源（后端的 `ide_user_ent_usage` 额度用量接口）：后端每拉一轮状态、每走一次接管
 * 都会写回 `account.credit_snapshot`，所以限流 9074 或掉线时这里仍能算上这个账号，
 * 而不是把它当成 0 悄悄少算。
 *
 * ⚠️ 与「今日签到」无关 —— 签到接口返回的 `credits` 是**签到奖励**，不是已有积分。
 */
function creditsOf(a: Account, statuses: Record<string, AcctStatus>): Credits {
  const live = statuses[a.id];
  if (live && (typeof live.credits === "number" || live.unlimited)) {
    return {
      value: live.credits ?? null,
      unlimited: !!live.unlimited,
      stale: false,
      at: "",
      expiry: live.earliest_expiry_ms ?? a.credit_snapshot?.earliest_expiry_ms ?? null,
      packages: live.packages ?? a.credit_snapshot?.packages ?? null,
    };
  }
  const snap = a.credit_snapshot;
  if (snap && (typeof snap.credits === "number" || snap.unlimited)) {
    return {
      value: snap.credits ?? null,
      unlimited: !!snap.unlimited,
      stale: true,
      at: snap.fetched_at || "",
      expiry: snap.earliest_expiry_ms ?? null,
      packages: snap.packages ?? null,
    };
  }
  return {
    value: null,
    unlimited: false,
    stale: false,
    at: "",
    expiry: null,
    packages: null,
  };
}

/**
 * 最早到期的**未过期**资源包 —— 「N 天后过期 X」里那个天数与数量都取它，
 * 保证「几天后」和「多少积分」说的是同一个包。
 *
 * 已到期的旧包不参与：接口在包过期后仍会挂着正余量（服务端还没清），
 * 拿它当「最早到期」会把这列永远钉在「已过期」，把后面每一批积分的到期都挡住。
 * `expiry_ms` 为 0（旧快照缺字段）也跳过 —— 0 不是「到期最早」，是「不知道」。
 * 没有未过期的包 → `null`，调用方退回 `cr.expiry`（全过期时它会指向过去，正是「已过期」的场合）。
 */
function soonestPackage(packages: CreditPackage[] | null): CreditPackage | null {
  if (!packages || packages.length === 0) return null;
  const now = Date.now();
  let best: CreditPackage | null = null;
  for (const p of packages) {
    if (p.expiry_ms <= now) continue;
    if (best === null || p.expiry_ms < best.expiry_ms) best = p;
  }
  return best;
}

function AccountsPage({
  accounts,
  statuses,
  busyIds,
  onCheckinOne,
  onRemove,
  onRefreshAccountStatus,
  brokerStatus,
  brokerBusy,
  onBrokerUpload,
  onBrokerLink,
  onBrokerUnbind,
  onBrokerSync,
  onBrokerClaim,
  onBrokerRelease,
  onRefreshBroker,
  onRemoveCloud,
  reload,
}: Props) {
  // 资源包列表弹窗：单个账号（行内点击）或全部账号（总积分卡点击）
  const [pkgAccount, setPkgAccount] = useState<Account | null>(null);
  const [pkgAllOpen, setPkgAllOpen] = useState(false);
  // 「云端账号」弹窗是否打开（云端账号 / 已删除都在它里面）
  const [showCloud, setShowCloud] = useState(false);
  // 云端池的读数：**直接来自云端**（缓存 60 秒），不是主表「云端副本」的过滤结果
  const [cloudSnap, setCloudSnap] = useState<CloudSnapshot | null>(null);
  const [cloudErr, setCloudErr] = useState("");
  const [cloudBusy, setCloudBusy] = useState(false);

  const refreshCloud = useCallback(
    async (force: boolean) => {
      if (!brokerStatus?.bound) {
        setCloudSnap(null);
        setCloudErr("");
        return;
      }
      setCloudBusy(true);
      try {
        const snap = await brokerCloudSnapshot(force);
        setCloudSnap(snap);
        setCloudErr(
          snap.stale && snap.error
            ? `云端暂时没连上，显示的是 ${sinceMs(snap.fetched_at)}的缓存：${snap.error}`
            : ""
        );
      } catch (e) {
        // 读不到就保留上一次成功的列表，只把原因说出来
        setCloudErr(String(e));
      } finally {
        setCloudBusy(false);
      }
    },
    [brokerStatus?.bound]
  );

  // 绑定状态 / 同步版本变化时重读：版本变了说明刚同步过，强制绕过缓存
  const cloudVer = useRef<number | null | undefined>(undefined);
  useEffect(() => {
    const v = brokerStatus?.version ?? null;
    const changed = cloudVer.current !== undefined && cloudVer.current !== v;
    cloudVer.current = v;
    void refreshCloud(changed);
  }, [brokerStatus?.bound, brokerStatus?.version, refreshCloud]);

  const openCloud = () => {
    setShowCloud(true);
    void refreshCloud(true);
  };

  const deleteCloud = async (a: CloudAccount) => {
    const snap = await onRemoveCloud(a.key, accountLabel(a.name, a.phone));
    if (snap) {
      setCloudSnap(snap);
      setCloudErr("");
    }
  };

  const restoreCloud = async (key: string) => {
    const snap = await brokerRestoreAccount(key);
    if (snap) setCloudSnap(snap);
    await reload();
    // 提交复活 + 刷新：后台跑，成功后会带回新的池版本，上面的 effect 再强制读一次云端
    void brokerSyncNow()
      .then(() => {
        void onRefreshBroker();
        return reload();
      })
      .catch(() => {});
  };
  const stats = useMemo(() => {
    const total = accounts.length;
    const checked = accounts.filter((a) => statuses[a.id]?.checked_in).length;
    // 按**展示用的两位小数**累加，保证合计恰好等于列表里各行「积分」之和。
    let credits = 0;
    let known = 0;
    let unlimited = 0;
    for (const a of accounts) {
      const c = creditsOf(a, statuses);
      if (c.unlimited) unlimited += 1;
      else if (c.value !== null) {
        credits += Math.round(c.value * 100) / 100;
        known += 1;
      }
    }
    const unknown = total - known - unlimited;
    const hint = [
      `${total} 个账号：${known} 个已取到积分`,
      unlimited ? `${unlimited} 个不限量（未计入合计）` : "",
      unknown > 0 ? `${unknown} 个未取到` : "",
    ]
      .filter(Boolean)
      .join("，");
    // 「即将过期」取**最近一个到期日**：与行内「N 天后过期」同一条判据
    // （只看到期未过、且有余量的包），再把那一天所有包的剩余合起来。
    const now = Date.now();
    const allPacks = accounts.flatMap(
      (a) => creditsOf(a, statuses).packages ?? []
    );
    const soonest = soonestPackage(allPacks);
    const soonDays = soonest ? daysUntil(soonest.expiry_ms) : null;
    let expiringSoon = 0;
    if (soonDays !== null) {
      for (const p of allPacks) {
        if (p.expiry_ms > now && daysUntil(p.expiry_ms) === soonDays) {
          expiringSoon += p.remaining;
        }
      }
    }
    return {
      total,
      checked,
      credits: Math.round(credits * 100) / 100,
      expiringSoon: Math.round(expiringSoon * 100) / 100,
      soonDays,
      unlimited,
      hint,
    };
  }, [accounts, statuses]);

  // 凭证池那一栏在**两种空态下都要在**：一台全新的机器正是「先绑定、再拿账号」的
  // 典型场景 —— 把它藏在「先有账号」之后，等于逼用户在一台空机器上没法接上已有的池。
  const poolBar = (
    <PoolBar
      status={brokerStatus}
      accountCount={accounts.length}
      cloudCount={cloudSnap?.accounts.length ?? null}
      busy={brokerBusy}
      onUpload={onBrokerUpload}
      onLink={onBrokerLink}
      onUnbind={onBrokerUnbind}
      onSync={onBrokerSync}
      onClaim={onBrokerClaim}
      onRelease={onBrokerRelease}
      onRefreshBroker={onRefreshBroker}
      onOpenCloud={openCloud}
    />
  );

  // 云端弹窗在空态与正常态都要能打开：池栏入口指向它，全部账号删光之后
  // 也还能从中恢复墓碑
  const cloudDialog = showCloud ? (
    <CloudAccountsDialog
      status={brokerStatus}
      snapshot={cloudSnap}
      error={cloudErr}
      busy={cloudBusy}
      localAccounts={accounts}
      statuses={statuses}
      onClose={() => setShowCloud(false)}
      onRefresh={() => void refreshCloud(true)}
      onDelete={deleteCloud}
      onRestore={restoreCloud}
    />
  ) : null;

  return (
    <>
      {poolBar}
      {/* ── 概览：4 张汇总卡。总积分口径与表格里的「积分」列**共用同一个 creditsOf**，
             所以两处永远对得上（历史上各算一份，结果是合计与逐行之和对不上）。 ── */}
      <div className="summary">
        <div className="card sum-card">
          <span className="sum-icon">
            <IconUsers size={17} />
          </span>
          <div className="sum-label">账号总数</div>
          <div className="sum-num">{stats.total}</div>
        </div>
        <div className="card sum-card tone-ok">
          <span className="sum-icon">
            <IconCircleCheck size={17} />
          </span>
          <div className="sum-label">今日已签到</div>
          <div className="sum-num ok">{stats.checked}</div>
        </div>
        <div
          className="card sum-card tone-warn"
          title={
            stats.soonDays === null
              ? "没有尚未到期的资源包"
              : `最近一日到期的资源包剩余积分合计（${
                  stats.soonDays === 0 ? "今天" : `${stats.soonDays} 天后`
                }）`
          }
        >
          <span className="sum-icon">
            <IconClock size={17} />
          </span>
          <div className="sum-label">即将过期</div>
          <div className="sum-num warn">{formatCredits(stats.expiringSoon)}</div>
        </div>
        <div
          className="card sum-card feature hoverable"
          role="button"
          tabIndex={0}
          aria-haspopup="dialog"
          title={`${stats.hint} · 点击查看全部资源包`}
          onClick={() => setPkgAllOpen(true)}
          onKeyDown={(e) => {
            if (e.key === "Enter" || e.key === " ") {
              e.preventDefault();
              setPkgAllOpen(true);
            }
          }}
        >
          <span className="sum-icon">
            <IconBolt size={17} />
          </span>
          <div className="sum-label">总积分</div>
          <div className="sum-num">
            {formatCredits(stats.credits)}
            {stats.unlimited > 0 && <span className="sum-plus">+</span>}
          </div>
        </div>
      </div>

      {accounts.length === 0 ? (
        <div className="card">
          <EmptyState
            icon={<IconUsers size={26} />}
            title="还没有任何账号"
            hint="点右上角「添加账号」导入，或在上方绑定已有云端凭证池。"
          />
        </div>
      ) : (
        <div className="table-wrap card">
          <table className="data-table">
            <thead>
              <tr>
                <th>账号</th>
                <th className="num" title="该账号在 Trae CN 里的剩余可用积分（额度用量，非签到奖励）">
                  积分
                </th>
                <th>今日</th>
                <th title="token 到期前 24 小时会自动续签">
                  Token
                </th>
                <th className="col-actions">操作</th>
              </tr>
            </thead>
            <tbody>
              {accounts.map((a) => {
                const st = statuses[a.id];
                const cr = creditsOf(a, statuses);
                const soonPkg = soonestPackage(cr.packages);
                // 快到期提示先看未过期的包（天数与数量成对取自它）；全过期/没包数据时退回
                // `cr.expiry` —— 全过期时它指向过去，正是「已过期」该出场的时候
                const days = cr.unlimited
                  ? null
                  : soonPkg
                  ? daysUntil(soonPkg.expiry_ms)
                  : cr.expiry
                  ? daysUntil(cr.expiry)
                  : null;
                const texp = tokenExpiry(a);
                const texpCount = texp === null ? null : tokenCountdown(texp);
                // 剩余不足 24 小时 = 自动续签没能续上；**已过期**只能重新登录（红），
                // 还没过期但已进窗口是黄 —— 两者要能一眼分开
                const texpExpired = texpCount?.expired ?? false;
                const texpSoon = texp !== null && texp - Date.now() < RENEW_WINDOW_MS;
                const credCls = days === null ? "" : days < 0 ? " bad" : days <= 3 ? " warn" : "";
                const texpCls = texpExpired ? " bad" : texpSoon ? " warn" : "";
                // 积分数字与下方到期行都可点开资源包列表；悬停提示把「能点」说出来
                const cellTitle = [
                  cr.unlimited
                    ? "不限量"
                    : cr.stale
                    ? `本次未取到，显示上次已知值${cr.at ? `（${cr.at}）` : ""}`
                    : null,
                  "点击查看资源包列表",
                ]
                  .filter(Boolean)
                  .join(" · ");
                const busyOne = busyIds.has(a.id);
                const dead = isAccountDead(a);
                return (
                  <tr key={a.id} className={dead ? "row-dead" : undefined}>
                    <td>
                      <AccountCell
                        name={a.name}
                        phone={a.phone}
                        badge={
                          a.origin === "cloud" ? (
                            <span
                              className="badge badge-idle"
                              title="云端副本：这里的删除只移除本机这一份，云端池在「云端账号」里管理"
                            >
                              云端
                            </span>
                          ) : a.origin === "local" ? (
                            <>
                              <span
                                className="badge badge-ok"
                                title="本机登录：自动续签，无需设备授权"
                              >
                                本地登录
                              </span>
                              {a.on_cloud && (
                                <span
                                  className="badge badge-idle"
                                  title="已上传云端池：其他机器可同步使用"
                                >
                                  云端
                                </span>
                              )}
                            </>
                          ) : undefined
                        }
                      />
                    </td>
                    <td className="num" title={cellTitle}>
                      <span
                        className="ac-credits clickable"
                        onClick={() => setPkgAccount(a)}
                      >
                        {cr.unlimited ? "不限" : formatCredits(cr.value)}
                      </span>
                      {/* 积分与过期合在一列：过期时间就是「智能接管先扣谁」的第一排序键，所以直接显示。
                          有 `packages` 时整行可点击，点开逐资源包列表 */}
                    {days !== null ? (
                      <span
                        className={`sub clickable ${credCls}`}
                        title="智能接管优先使用到期最早的积分；点击查看资源包列表"
                        onClick={() => setPkgAccount(a)}
                      >
                        {days < 0
                          ? "已过期"
                          : `${days} 天后过期 ${soonPkg ? soonPkg.remaining : ""}`.trim()}
                      </span>
                    ) : (
                      <span
                        className="sub clickable"
                        title="没有到期的额度信息，可点击查看资源包列表"
                        onClick={() => setPkgAccount(a)}
                      >
                        查看资源包
                      </span>
                    )}
                    </td>
                    <td>
                      {st ? (
                        <StatusDot
                          tone={st.checked_in ? "done" : "pending"}
                          label={st.checked_in ? "已签" : "待签"}
                        />
                      ) : (
                        <span className="muted">—</span>
                      )}
                    </td>
                    <td>
                      <span className="ac-token">{maskToken(a.token)}</span>
                      {/* 自动续签的可见证据：到期时间被推远了就是续上了。没有按钮之后，
                          这一列就是唯一的反馈 —— 所以「未知」必须显式说出来，否则会有一个
                          「永远不续、界面上又看不出来」的沉默账号。 */}
                      {dead ? (
                        <span className="sub bad" title="凭证已失效（被官方判死或续签链已过期）">
                          凭证失效
                        </span>
                      ) : texpCount !== null ? (
                        <span
                          className={`sub${texpCls}`}
                          title={
                            texpExpired
                              ? `token 已于 ${texpCount.at} 过期，自动续签没成功，需要重新登录这个账号`
                              : texpSoon
                              ? `已进入续签窗口，后台会在 30 分钟内续一轮（${texpCount.at} 到期）`
                              : `${texpCount.at} 到期；自动续签会持续推远这个时间`
                          }
                        >
                          {texpCount.text}
                        </span>
                      ) : (
                        <span
                          className="sub warn"
                          title="无法判断到期时间，自动续签已跳过；重新登录一次即可恢复。"
                        >
                          到期未知
                        </span>
                      )}
                    </td>
                    <td className="col-actions">
                      <div className="ac-cell-actions">
                        <button
                          className="btn small"
                          disabled={busyOne || busyIds.size > 0}
                          onClick={() => onCheckinOne(a.id)}
                        >
                          {busyOne ? "签到中" : "签到"}
                        </button>
                        <button
                          className="btn small danger"
                          title={
                            a.origin === "cloud"
                              ? "删除本机副本（云端池不受影响）"
                              : "删除账号"
                          }
                          onClick={() => onRemove(a)}
                        >
                          <IconTrash size={14} />
                        </button>
                      </div>
                    </td>
                  </tr>
                );
              })}
            </tbody>
          </table>
        </div>
      )}

      {/* 逐资源包列表：从「积分/过期」那一列点开，看每个额度包的名称/剩余/到期 */}
      {pkgAccount && (
        <Dialog
          size="lg"
          icon={<IconList size={16} />}
          title={`${pkgAccount.name} 的资源包`}
          onClose={() => setPkgAccount(null)}
          footer={
            <button className="btn" onClick={() => setPkgAccount(null)}>
              关闭
            </button>
          }
        >
          <PkgListAccount account={pkgAccount} statuses={statuses} onRefresh={onRefreshAccountStatus} />
        </Dialog>
      )}

      {/* 全部资源包：总积分卡点开，按账号分组看每个包的剩余与到期 */}
      {pkgAllOpen && (
        <Dialog
          size="lg"
          icon={<IconList size={16} />}
          title="全部资源包"
          subtitle="点击账号展开；已隐藏过期的资源包。"
          onClose={() => setPkgAllOpen(false)}
          footer={
            <button className="btn" onClick={() => setPkgAllOpen(false)}>
              关闭
            </button>
          }
        >
          <PkgListAll accounts={accounts} statuses={statuses} onRefresh={onRefreshAccountStatus} />
        </Dialog>
      )}

      {cloudDialog}
    </>
  );
}

/**
 * 「云端账号」弹窗：**直接读云端池**的独立视图，不是主表「云端副本」的过滤结果。
 *
 * - 数据源 `GET /v1/pool/{uuid}`（后端缓存 60 秒，打开弹窗 / 同步后强制刷新）；
 *   云端正发生的增删不必等本机下一轮同步就能看见。
 * - 在线：查看；**续签设备**还能从云端池逻辑删除。
 * - 已删除：云端墓碑，**续签设备**可以恢复。
 *
 * 写操作（删除 / 恢复）只对续签设备开放：其他设备进来看，按钮一概没有。
 * 「积分」一列是本机副本的旁注（按 key 对照到本机副本才有），列表本身不依赖本机账号。
 */
function CloudAccountsDialog({
  status,
  snapshot,
  error,
  busy,
  localAccounts,
  statuses,
  onClose,
  onRefresh,
  onDelete,
  onRestore,
}: {
  status: BrokerStatus | null;
  snapshot: CloudSnapshot | null;
  error: string;
  busy: boolean;
  /** 只用于「积分」对照：按 key 找到本机副本才显示读数 */
  localAccounts: Account[];
  statuses: Record<string, AcctStatus>;
  onClose: () => void;
  onRefresh: () => void;
  onDelete: (a: CloudAccount) => Promise<void>;
  onRestore: (key: string) => Promise<void>;
}) {
  // 云端池的写操作（删除 / 恢复）只给续签设备；其他设备在这份列表里只能查看
  const canManage = status?.is_renewer ?? false;
  const [tab, setTab] = useState<"live" | "deleted">("live");
  const [err, setErr] = useState("");
  const [busyKey, setBusyKey] = useState<string | null>(null);

  const live = snapshot?.accounts ?? [];
  const deleted = snapshot?.deleted ?? [];

  const restore = async (key: string) => {
    setBusyKey(key);
    setErr("");
    try {
      await onRestore(key);
    } catch (e) {
      setErr(String(e));
    } finally {
      setBusyKey(null);
    }
  };

  const note = err || error;

  return (
    <Dialog
      size="lg"
      icon={<IconCloud size={16} />}
      title="云端账号"
      subtitle="直接读取云端凭证池（缓存 60 秒），与主表的本机副本无关。"
      onClose={onClose}
      footer={
        <button className="btn" onClick={onClose}>
          关闭
        </button>
      }
    >
      <div className="cloud-dialog-bar">
        <button
          className="btn small ghost"
          disabled={busy}
          onClick={onRefresh}
          title="重新读取云端池（跳过缓存）"
        >
          {busy ? "读取中…" : "刷新"}
        </button>
        <span className="pool-bar-actions">
          <button
            className={"btn small" + (tab === "live" ? " primary" : " ghost")}
            onClick={() => setTab("live")}
          >
            账号 {snapshot ? live.length : "…"}
          </button>
          <button
            className={"btn small" + (tab === "deleted" ? " primary" : " ghost")}
            onClick={() => setTab("deleted")}
          >
            已删除 {snapshot ? deleted.length : "…"}
          </button>
        </span>
      </div>

      {note && <p className="note danger">{note}</p>}

      <div className="cloud-list-body">
        {snapshot === null ? (
          <p className="note">加载中…</p>
        ) : tab === "live" ? (
          live.length === 0 ? (
            <p className="note">云端池里还没有账号。</p>
          ) : (
            <div className="table-wrap">
              <table className="data-table">
                <thead>
                  <tr>
                    <th>账号</th>
                    <th className="num">积分</th>
                    <th>Token 过期</th>
                    {canManage && <th className="col-actions">操作</th>}
                  </tr>
                </thead>
                <tbody>
                  {live.map((a) => {
                    // 只做展示对照：云端条目按 key 对到本机副本才有积分读数
                    const local = localAccounts.find((x) => accountKey(x) === a.key);
                    const cr = local ? creditsOf(local, statuses) : null;
                    const tok = tokenCountdown(a.expires_at);
                    const dead = isAccountDead(a);
                    return (
                      <tr key={a.key} className={dead ? "row-dead" : undefined}>
                        <td>
                          <AccountCell name={a.name} phone={a.phone} />
                        </td>
                        <td className="num">
                          {cr && cr.unlimited ? (
                            "不限"
                          ) : cr && cr.value != null ? (
                            formatCredits(cr.value)
                          ) : (
                            <span className="muted">—</span>
                          )}
                        </td>
                        <td>
                          {a.invalidated_at != null ? (
                            <span className="sub bad" title="凭证已被官方判死（上游 401）">
                              凭证失效
                            </span>
                          ) : needsRelogin(a.rt_expires_at) ? (
                            <span className="sub bad" title="登录已失效，需重新登录">
                              需重新登录
                            </span>
                          ) : tok.text === "—" ? (
                            <span className="muted">—</span>
                          ) : (
                            <span
                              className={"sub" + (tok.expired ? " bad" : "")}
                              title={tok.expired ? `已于 ${tok.at} 过期` : `${tok.at} 过期`}
                            >
                              {tok.text}
                            </span>
                          )}
                        </td>
                        {canManage && (
                          <td className="col-actions">
                            <div className="ac-cell-actions">
                              <button
                                className="icon-btn icon-danger"
                                title="从云端池删除（可在「已删除」里恢复）"
                                onClick={() => void onDelete(a)}
                              >
                                <IconTrash size={16} />
                              </button>
                            </div>
                          </td>
                        )}
                      </tr>
                    );
                  })}
                </tbody>
              </table>
            </div>
          )
        ) : deleted.length === 0 ? (
          <p className="note">没有已删除的账号。</p>
        ) : (
          <div className="table-wrap">
            <table className="data-table">
              <thead>
                <tr>
                  <th>账号</th>
                  <th>手机号</th>
                  <th>删除时间</th>
                  {canManage && <th className="col-actions">操作</th>}
                </tr>
              </thead>
              <tbody>
                {deleted.map((it) => (
                  <tr key={it.key}>
                    <td>{it.name || it.key}</td>
                    <td>{it.phone || <span className="muted">—</span>}</td>
                    <td className="num-muted">
                      {it.deleted_at ? sinceMs(it.deleted_at) : "未知"}
                    </td>
                    {canManage && (
                      <td className="col-actions">
                        <button
                          className="btn small"
                          disabled={busyKey !== null}
                          onClick={() => void restore(it.key)}
                        >
                          {busyKey === it.key ? "恢复中…" : "恢复"}
                        </button>
                      </td>
                    )}
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        )}
      </div>
    </Dialog>
  );
}

/**
 * 资源包列表弹窗内容：一个账号的逐额度包（名称 / 剩余积分 / 到期）。
 * `packages` 从实时状态（或快照兜底）取，缺失时给一条空态提示。
 *
 * **已过期的包不显示**：接口在包过期后仍会挂着正余量（服务端还没清），
 * 原样列出只会让人误以为那些分还能用 —— 与 [`soonestPackage`] 是同一条口径。
 * `expiry_ms <= 0`（旧快照缺字段）的包保留 —— 0 不是「已过期」，是「不知道」。
 *
 * 「刷新」就地重拉当前账号的最新状态与额度：走 [`Props.onRefreshAccountStatus`]，
 * 它与页面顶部的全量刷新是**同一套采集**，只是范围收敛到这一个账号。
 */
function PkgListAccount({
  account,
  statuses,
  onRefresh,
}: {
  account: Account;
  statuses: Record<string, AcctStatus>;
  onRefresh: (id: string) => Promise<string | null>;
}) {
  const [refreshing, setRefreshing] = useState(false);
  const [err, setErr] = useState("");
  const cr = creditsOf(account, statuses);
  const all = cr.packages ?? [];
  const now = Date.now();
  const packs = all.filter((p) => !(p.expiry_ms > 0 && p.expiry_ms <= now));
  const hidden = all.length - packs.length;

  const refresh = async () => {
    setRefreshing(true);
    setErr("");
    const e = await onRefresh(account.id);
    if (e !== null) setErr(e);
    setRefreshing(false);
  };

  const note = err
    ? `刷新失败：${err}`
    : hidden > 0
    ? `已隐藏 ${hidden} 个已过期的资源包`
    : "";

  return (
    <div className="pkg-list-body">
      <div className="pkg-dialog-bar">
        {note && (
          <span className={`note pkg-note${err ? " danger" : ""}`}>
            <span>{note}</span>
          </span>
        )}
        <button
          className="btn small"
          disabled={refreshing}
          onClick={() => void refresh()}
          title="拉取当前账号最新的资源包"
        >
          <IconRefresh size={13} className={refreshing ? "spin" : ""} />
          {refreshing ? "刷新中…" : "刷新"}
        </button>
      </div>
      {packs.length === 0 ? (
        <p className="note pkg-empty">
          这个账号暂时没有可用的额度包数据。
        </p>
      ) : (
        <div className="table-wrap">
          <table className="data-table">
            <thead>
              <tr>
                <th>资源包</th>
                <th className="num">剩余</th>
                <th className="num">到期</th>
              </tr>
            </thead>
            <tbody>
              {[...packs]
                .sort((a, b) => a.expiry_ms - b.expiry_ms)
                .map((p, i) => (
                  <tr key={i}>
                    <td>{p.name || "未命名额度包"}</td>
                    <td className="num">{formatCredits(p.remaining)}</td>
                    <td className="num num-muted">{mmddyyyy(p.expiry_ms)}</td>
                  </tr>
                ))}
            </tbody>
          </table>
        </div>
      )}
    </div>
  );
}

/**
 * 全部资源包：先列账号，点开某个账号才展开它的逐包明细（总积分卡点开）。
 *
 * 账号行默认折叠：账号一多，一次铺开所有包会变成一堵墙，也看不出哪一行对应谁。
 * 过期包与单账号弹窗同口径隐藏（`expiry_ms > 0 && <= now`）。
 * 「刷新全部」逐个账号拉取；某个账号失败只记个数，不挡住其余账号更新。
 */
function PkgListAll({
  accounts,
  statuses,
  onRefresh,
}: {
  accounts: Account[];
  statuses: Record<string, AcctStatus>;
  onRefresh: (id: string) => Promise<string | null>;
}) {
  const [refreshing, setRefreshing] = useState(false);
  const [err, setErr] = useState("");
  const [openIds, setOpenIds] = useState<Set<string>>(() => new Set());
  const now = Date.now();
  const groups = accounts.map((account) => {
    const cr = creditsOf(account, statuses);
    const all = cr.packages ?? [];
    const packs = all
      .filter((p) => !(p.expiry_ms > 0 && p.expiry_ms <= now))
      .sort((a, b) => a.expiry_ms - b.expiry_ms);
    return {
      account,
      cr,
      packs,
      hidden: all.length - packs.length,
      soon: soonestPackage(packs),
    };
  });
  const hidden = groups.reduce((n, g) => n + g.hidden, 0);

  const toggle = (id: string) =>
    setOpenIds((prev) => {
      const next = new Set(prev);
      if (next.has(id)) next.delete(id);
      else next.add(id);
      return next;
    });

  const refreshAll = async () => {
    setRefreshing(true);
    setErr("");
    let failed = 0;
    for (const a of accounts) {
      if ((await onRefresh(a.id)) !== null) failed += 1;
    }
    setRefreshing(false);
    if (failed > 0) setErr(`${failed} 个账号刷新失败，其余已更新`);
  };

  const note = err || (hidden > 0 ? `已隐藏 ${hidden} 个已过期的资源包` : "");

  return (
    <div className="pkg-list-body">
      <div className="pkg-dialog-bar">
        {note && (
          <span className={`note pkg-note${err ? " danger" : ""}`}>
            <span>{note}</span>
          </span>
        )}
        <button
          className="btn small"
          disabled={refreshing || accounts.length === 0}
          onClick={() => void refreshAll()}
          title="逐个拉取所有账号的最新资源包"
        >
          <IconRefresh size={13} className={refreshing ? "spin" : ""} />
          {refreshing ? "刷新中…" : "刷新全部"}
        </button>
      </div>
      {accounts.length === 0 ? (
        <p className="note pkg-empty">
          还没有账号。
        </p>
      ) : (
        <div className="table-wrap">
          <table className="data-table pkg-table">
            <thead>
              <tr>
                <th>账号</th>
                <th className="num">剩余</th>
                <th className="num">到期</th>
              </tr>
            </thead>
            <tbody>
              {groups.map(({ account, cr, packs, soon }) => {
                const open = openIds.has(account.id);
                return (
                  <Fragment key={account.id}>
                    <tr
                      className={`pkg-acct-row${open ? " open" : ""}`}
                      tabIndex={0}
                      aria-expanded={open}
                      title={open ? "收起资源包" : "展开资源包"}
                      onClick={() => toggle(account.id)}
                      onKeyDown={(e) => {
                        if (e.key === "Enter" || e.key === " ") {
                          e.preventDefault();
                          toggle(account.id);
                        }
                      }}
                    >
                      <td>
                        <div className="pkg-acct">
                          <IconChevron size={14} className="pkg-chevron" />
                          <AccountCell name={account.name} phone={account.phone} />
                          <span className="pkg-acct-count">
                            {packs.length} 个资源包
                          </span>
                        </div>
                      </td>
                      <td className="num">
                        {cr.unlimited ? "不限" : formatCredits(cr.value)}
                      </td>
                      <td
                        className="num num-muted"
                        title="该账号最早到期的资源包"
                      >
                        {soon ? mmddyyyy(soon.expiry_ms) : "—"}
                      </td>
                    </tr>
                    {open &&
                      (packs.length === 0 ? (
                        <tr className="pkg-detail-row">
                          <td colSpan={3} className="muted pkg-none">
                            暂无可用资源包数据
                          </td>
                        </tr>
                      ) : (
                        packs.map((p, i) => (
                          <tr key={i} className="pkg-detail-row">
                            <td className="pkg-detail-name">
                              {p.name || "未命名额度包"}
                            </td>
                            <td className="num">{formatCredits(p.remaining)}</td>
                            <td className="num num-muted">
                              {mmddyyyy(p.expiry_ms)}
                            </td>
                          </tr>
                        ))
                      ))}
                  </Fragment>
                );
              })}
            </tbody>
          </table>
        </div>
      )}
    </div>
  );
}

/** 毫秒 → `YYYY-MM-DD`，资源包到期的完整日期展示 */
function mmddyyyy(ms: number): string {
  const d = new Date(ms);
  const p = (n: number) => String(n).padStart(2, "0");
  return `${d.getFullYear()}-${p(d.getMonth() + 1)}-${p(d.getDate())}`;
}

export default memo(AccountsPage);
