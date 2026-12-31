/**
 * 接管动态的展示层聚合 —— 纯函数，与页面解耦（便于直接用真实日志回放验证）。
 *
 * 输入是后端 `takeover_events` 的返回值：**已按对客事件白名单过滤（不含配置刷新/补丁等内部细节）、且新的在前**。
 *
 * 聚合**不改变一行的长相**：时间、标签、正文一律取代表事件（这一组里最新的那条），
 * 只在标签旁多一个 `×N` 与时间列起点 —— 与「逐字相同的事件连续出现」共用同一个徽标、同一套长相。
 */

import type { JournalEvent } from "./types";

/** 正文里的「服务会话 <id>」片段（老版后端会写，新版已去掉），展示时一律抹掉 */
const CONV_IN_DETAIL = /\s*服务会话\s*[0-9A-Za-z]+/;

/** 「开始使用账号」事件的开头，只认前缀 */
const ROUTE_START = /^开始使用账号「([^」]*)」/;

/** 前缀之后的可选模型段：`（模型 xxx，当前扣费备选 N 个）` */
const ROUTE_MODEL = /（模型\s*([^，）]+)/;

/** 「开始使用账号」事件拆出来的账号名与模型 */
export interface RouteStart {
  /** 被扣费的账号名（手机号或用户名） */
  account: string;
  /** 模型 id；老日志或没带模型时为空（此时只按账号判定同一组） */
  model?: string;
}

/**
 * 拆「开始使用账号「X」（模型 M，当前扣费备选 N 个）」，只认前缀。
 *
 * 不锚定行尾：后端在这句后面追加信息（例如备选数变化）不该让聚合失效。
 * 前缀对不上就返回 null —— 展示层据此退化成「原样一行、不聚合」：
 * 宁可少聚合一次，也不能因为文案改了就把事件显示成空白。
 */
export function parseRouteStart(detail: string): RouteStart | null {
  const s = detail.trim();
  const m = ROUTE_START.exec(s);
  if (!m) return null;
  const mm = ROUTE_MODEL.exec(s.slice(m[0].length));
  const model = mm?.[1].trim();
  return model ? { account: m[1], model } : { account: m[1] };
}

/**
 * 展示文案：抹掉「服务会话 <id>」。
 *
 * 会话号是给日志比对用的内部标识，界面上没人看得懂；更要紧的是它**每条都不同**，
 * 留着会让同一个账号的多次「开始使用」看起来像 N 件不同的事。
 * 新版后端已不再写入，这里顺手兜住历史记录（旧日志文件里还有）。
 */
export function displayDetail(e: JournalEvent): string {
  return e.detail.replace(CONV_IN_DETAIL, "");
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
 * - `route_start`：按「账号 + 模型」判定，忽略备选数与会话号 —— 同号同模型的连续请求
 *   合成一行；换账号或换模型即断开（各自的框位不动，顺序与原始日志完全一致）。
 * - 其余事件：必须类型与正文逐字相同，避免把报错、开关这类隔着上下文才有意义的事件打乱。
 */
function rowKey(e: JournalEvent): string {
  if (e.event === "route_start") {
    const rs = parseRouteStart(e.detail);
    if (rs) return `route\0${rs.account}\0${rs.model ?? ""}`;
  }
  return `raw\0${e.event}\0${e.detail}`;
}

/**
 * 接管动态的展示层聚合。事件流**新的在前**：
 *
 * 只合并**相邻**的同键事件（见 [`rowKey`]）：一行的位置就是这组第一条（最新那条）的位置，
 * 时间取「组尾 → 组首」的区间，标签旁记 ×N。这样整页的先后顺序与日志逐条对应，
 * 不会因为中间隔了别的账号就把前后两段并成一条、让后一段凭空消失。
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
 * （后端 `at` 已是本地时间串，`at_ms` 用来判断是不是今天。）
 */
export function shortTime(e: JournalEvent, nowMs: number = Date.now()): string {
  const { day, hms } = timeParts(e, nowMs);
  return day ? `${day} ${hms.slice(0, 5)}` : hms;
}

/**
 * 聚合行的时间区间：`组尾 - 组首`（都是今天时精确到秒，跨天退化到分钟并带日期）。
 * 写法与用户看到的日志一致：「16:07:34 - 16:08:34」。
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
