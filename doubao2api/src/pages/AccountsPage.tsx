import { useEffect, useRef, useState } from "react";
import * as api from "../api";
import type { Account, CheckinRecord } from "../types";

function statusLabel(status: string) {
  if (status === "ready") return "可用";
  if (status === "needs_login") return "登录已失效";
  if (status === "captcha") return "需验证";
  return status;
}

function checkinTone(r: CheckinRecord) {
  if (r.success) return r.already ? "already" : "ok";
  if (r.no_task) return "no_task";
  return "fail";
}

function checkinLabel(r: CheckinRecord) {
  if (r.success) {
    if (r.already) return "今日已签";
    return r.credit ? `已签 +${r.credit}` : "今日已签";
  }
  if (r.no_task) return "无签到活动";
  return "签到失败";
}

export function AccountsPage({
  accounts,
  onRefresh,
  toast,
}: {
  accounts: Account[];
  onRefresh: () => void;
  toast: (msg: string) => void;
}) {
  const [importing, setImporting] = useState(false);
  const [refreshing, setRefreshing] = useState(false);
  const [testing, setTesting] = useState<string | null>(null);
  const [checking, setChecking] = useState<string | null>(null);
  const [checkingAll, setCheckingAll] = useState(false);
  const mounted = useRef(false);

  const refresh = async (notify: boolean) => {
    setRefreshing(true);
    try {
      await api.refreshCredits();
      onRefresh();
      if (notify) toast("积分已刷新");
    } catch (e) {
      if (notify) toast(String(e));
    } finally {
      setRefreshing(false);
    }
  };

  useEffect(() => {
    if (mounted.current) return;
    mounted.current = true;
    void refresh(false);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  const importLocal = async () => {
    setImporting(true);
    try {
      const r = await api.importLocalAccounts();
      await api.refreshCredits();
      onRefresh();
      toast(
        r.added + r.updated === 0
          ? `本机没有读到新账号（共 ${r.total}）`
          : `已同步：新增 ${r.added}，更新 ${r.updated}`
      );
    } catch (e) {
      toast(String(e));
    } finally {
      setImporting(false);
    }
  };

  const remove = async (acc: Account) => {
    if (!window.confirm(`删除账号「${acc.name}」？不会影响本机豆包客户端。`)) return;
    try {
      await api.removeAccount(acc.id);
      onRefresh();
      toast("已删除");
    } catch (e) {
      toast(String(e));
    }
  };

  const test = async (acc: Account) => {
    setTesting(acc.id);
    try {
      const r = await api.testAccount(acc.id);
      if (r.error) {
        toast(`失败：${r.error.slice(0, 60)}`);
      } else {
        const reply = r.text.replace(/\s+/g, " ").slice(0, 40);
        toast(`${r.ms}ms · ${reply || "（空回复）"}`);
      }
      onRefresh();
    } catch (e) {
      toast(String(e));
    } finally {
      setTesting(null);
    }
  };

  const checkin = async (acc: Account) => {
    setChecking(acc.id);
    try {
      const updated = await api.checkinOne(acc.id);
      const rec = updated.checkin;
      if (rec?.success) {
        toast(
          rec.already
            ? `${acc.name} 今天已签到`
            : `${acc.name} 签到成功${rec.credit ? ` +${rec.credit} 额度` : ""}`
        );
      } else if (rec?.no_task) {
        toast(`${acc.name} 无签到活动`);
      } else {
        toast(`签到失败：${rec?.message || "未知错误"}`);
      }
      onRefresh();
    } catch (e) {
      toast(String(e));
    } finally {
      setChecking(null);
    }
  };

  const checkinAll = async () => {
    setCheckingAll(true);
    try {
      const list = await api.checkinAll();
      if (list.length === 0) {
        toast("还没有账号");
        return;
      }
      const recs = list
        .map((a) => a.checkin)
        .filter((r): r is CheckinRecord => Boolean(r));
      const signed = recs.filter((r) => r.success && !r.already).length;
      const already = recs.filter((r) => r.success && r.already).length;
      const noTask = recs.filter((r) => r.no_task).length;
      const failed = recs.filter((r) => !r.success && !r.no_task).length;
      toast(
        `签到完成：成功 ${signed} / 已签 ${already} / 无活动 ${noTask} / 失败 ${failed}`
      );
      onRefresh();
    } catch (e) {
      toast(String(e));
    } finally {
      setCheckingAll(false);
    }
  };

  return (
    <section className="page">
      <div className="page-head">
        <div>
          <h1>账号</h1>
          <p className="muted">
            复用本机豆包登录态（Local State 的 sessionid），无需扫码或开窗口。
          </p>
        </div>
        <div className="head-actions">
          <button className="btn ghost" disabled={refreshing} onClick={() => refresh(true)}>
            {refreshing ? "刷新中…" : "刷新积分"}
          </button>
          <button
            className="btn ghost"
            disabled={checkingAll || checking !== null || accounts.length === 0}
            onClick={checkinAll}
          >
            {checkingAll ? "签到中…" : "全部签到"}
          </button>
          <button className="btn primary" disabled={importing} onClick={importLocal}>
            {importing ? "读取中…" : "从本机豆包导入"}
          </button>
        </div>
      </div>

      {accounts.length === 0 ? (
        <div className="empty">
          <p>还没有账号。</p>
          <p className="muted">
            先在豆包客户端里登录（客户端会维护多个账号），再点右上角「从本机豆包导入」。
          </p>
        </div>
      ) : (
        <div className="cards">
          {accounts.map((acc) => (
            <div className="card" key={acc.id}>
              <div className="account-head">
                <div className="avatar">
                  {acc.avatar ? (
                    <img src={acc.avatar} referrerPolicy="no-referrer" alt="" />
                  ) : (
                    <span>{acc.name.slice(0, 1)}</span>
                  )}
                </div>
                <div>
                  <div className="card-title">{acc.name}</div>
                  <div className="muted small">
                    UID {acc.user_id}
                    {acc.profile && acc.profile !== acc.name && acc.profile !== acc.user_id
                      ? ` · ${acc.profile}`
                      : ""}
                  </div>
                </div>
              </div>
              <div className="row gap">
                {acc.credits !== null ? (
                  <span className="chip credits">积分 {acc.credits}</span>
                ) : acc.plan_active && acc.quota !== null ? (
                  <span
                    className="chip credits"
                    title={`${acc.plan} · 订阅可用额度`}
                  >
                    额度 {acc.quota.toLocaleString("zh-CN")}
                  </span>
                ) : acc.plan_active ? (
                  <span
                    className="chip plan"
                    title={`${acc.plan} · 订阅额度，不按积分计费`}
                  >
                    订阅额度
                  </span>
                ) : (
                  <span className="chip credits dim" title={acc.credits_error || "积分余额"}>
                    积分 —
                  </span>
                )}
                {acc.membership && <span className="chip member">{acc.membership}</span>}
                {acc.checkin_today && acc.checkin && (
                  <span
                    className={`chip checkin ${checkinTone(acc.checkin)}`}
                    title={acc.checkin.message}
                  >
                    {checkinLabel(acc.checkin)}
                  </span>
                )}
                <span className={`chip ${acc.status}`}>{statusLabel(acc.status)}</span>
              </div>
              <div className="muted small">
                导入于 {acc.created_at.slice(0, 10)}
                {acc.last_ok_at
                  ? ` · 最近成功 ${acc.last_ok_at.slice(5, 16).replace("T", " ")}`
                  : ""}
              </div>
              <div className="row gap">
                <button
                  className="btn ghost"
                  disabled={checking !== null || checkingAll}
                  onClick={() => checkin(acc)}
                >
                  {checking === acc.id ? "签到中…" : "签到"}
                </button>
                <button className="btn ghost" disabled={testing === acc.id} onClick={() => test(acc)}>
                  {testing === acc.id ? "对话中…" : "测试对话"}
                </button>
                <button className="btn danger" onClick={() => remove(acc)}>
                  删除
                </button>
              </div>
            </div>
          ))}
        </div>
      )}
    </section>
  );
}
