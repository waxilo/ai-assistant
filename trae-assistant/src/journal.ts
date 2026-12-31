/**
 * 接管动态的展示层聚合 —— 纯函数，与页面解耦（便于直接用真实日志回放验证）。
 *
 * 输入是后端 `takeover_events` 的返回值（**新的在前**）。
 * 聚合不改变一行的长相：时间、标签、正文一律取代表事件（这一组里最新的那条），
 * 只在标签旁多一个 `×N`，并把时间显示为「组尾 - 组首」的区间。
 */

import type { JournalEvent } from "./types";

/** 「开始使用账号」事件：`{范围标签} 开始使用账号「账号」` */
const ROUTE_START = /^(.+?)\s*开始使用账号「([^」]*)」/;

export interface RouteStart {
  /** 范围标签：`会话 <id>` 或 `「/api/agent/v3/」这条链路` */
  scope: string;
  /** 被扣费的账号名 */
  account: string;
}

/**
 * 拆「{范围标签} 开始使用账号「X」（积分/到期，备选 N 个）」。
 * 只认前缀与账号：括号里的积分、到期、备选数会随扣费变化，不参与归并键。
 * 对不上就返回 null —— 安装层退化为原样一行、不聚合，宁可不合并也不丢内容。
 */
export function parseRouteStart(detail: string): RouteStart | null {
  const m = ROUTE_START.exec(detail.trim());
  if (!m) return null;
  return { scope: m[1].trim(), account: m[2] };
}

/** 接管动态的一行（可能是多条事件的聚合） */
export interface JournalRow {
  /** 代表事件：这一组里最新的一条（列表新的在前），位置取它 */
  e: JournalEvent;
  /** 这一组里最旧的一条（组尾），只用于时间列的区间起点 */
  oldest: JournalEvent;
  /** 这一行代表的事件条数，>1 时界面在标签旁显示 ×N、时间显示区间 */
  count: number;
  /** 「开始使用账号」聚合行对应的账号名（悬停提示用） */
  account?: string;
}

/**
 * 一行的归并键：**只有相邻且同键的事件才进同一行**。
 *
 * - `route_start`：按「范围 + 账号」判定，忽略积分/备选数 —— 同账号同范围的连续请求
 *   合成一行；换账号或换会话即断开（各自的框位不动，顺序与原始日志完全一致）。
 * - 其余事件：必须类型与正文逐字相同，避免把报错、开关这类隔着上下文才有意义的事件打乱。
 */
function rowKey(e: JournalEvent): string {
  if (e.event === "route_start") {
    const rs = parseRouteStart(e.detail);
    if (rs) return `route\0${rs.scope}\0${rs.account}`;
  }
  return `raw\0${e.event}\0${e.detail}`;
}

/**
 * 接管动态的展示层聚合。事件流**新的在前**：
 * 只合并**相邻**的同键事件；一行的位置就是这组第一条（最新那条）的位置，
 * 时间取「组尾 → 组首」的区间，标签旁记 ×N。
 */
export function groupJournal(events: JournalEvent[]): JournalRow[] {
  const out: JournalRow[] = [];
  let prevKey: string | null = null;
  for (const e of events) {
    const key = rowKey(e);
    const last = out[out.length - 1];
    if (last && key === prevKey) {
      last.count += 1;
      last.oldest = e;
      continue;
    }
    const rs = e.event === "route_start" ? parseRouteStart(e.detail) : null;
    out.push({ e, oldest: e, count: 1, account: rs?.account });
    prevKey = key;
  }
  return out;
}

/** 时间拆成「日期前缀（非今天才有）」与「时分秒」两段 */
function timeParts(e: JournalEvent, nowMs: number): { day: string; hms: string } {
  const hms = e.at.length >= 19 ? e.at.slice(11, 19) : e.at;
  const isToday = new Date(e.at_ms).toDateString() === new Date(nowMs).toDateString();
  return { day: isToday || e.at.length < 19 ? "" : e.at.slice(5, 10), hms };
}

/**
 * 时间列只保留**必要的精度**：今天的事件给 `HH:MM:SS`，跨天的才带上 `MM-DD`。
 */
export function shortTime(e: JournalEvent, nowMs: number = Date.now()): string {
  const { day, hms } = timeParts(e, nowMs);
  return day ? `${day} ${hms.slice(0, 5)}` : hms;
}

/**
 * 聚合行的时间区间：`组尾 - 组首`（都是今天时精确到秒，跨天退化到分钟并带日期）。
 */
export function spanTime(
  oldest: JournalEvent,
  newest: JournalEvent,
  nowMs: number = Date.now()
): string {
  const a = timeParts(oldest, nowMs);
  const b = timeParts(newest, nowMs);
  if (!a.day && !b.day) return `${a.hms} - ${b.hms}`;
  const start = `${a.day ? `${a.day} ` : ""}${a.hms.slice(0, 5)}`;
  const end = `${b.day ? `${b.day} ` : ""}${b.hms.slice(0, 5)}`;
  return `${start} - ${end}`;
}
