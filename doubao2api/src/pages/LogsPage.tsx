import { useMemo, useState } from "react";
import * as api from "../api";
import type { LogEntry } from "../types";

const CATEGORY_LABEL: Record<string, string> = {
  system: "系统",
  api: "接口",
  checkin: "签到",
  notify: "通知",
};

function catLabel(c: string) {
  return CATEGORY_LABEL[c] ?? c;
}

export function LogsPage({
  logs,
  onRefresh,
  toast,
}: {
  logs: LogEntry[];
  onRefresh: () => void;
  toast: (msg: string) => void;
}) {
  const [q, setQ] = useState("");
  const [filter, setFilter] = useState("all");

  const counts = useMemo(() => {
    const c: Record<string, number> = { all: logs.length, error: 0 };
    for (const l of logs) {
      if (!l.success) c.error += 1;
      c[l.category] = (c[l.category] ?? 0) + 1;
    }
    return c;
  }, [logs]);

  const shown = useMemo(() => {
    const k = q.trim().toLowerCase();
    return logs.filter((l) => {
      if (filter === "error" && l.success) return false;
      if (filter !== "all" && filter !== "error" && l.category !== filter)
        return false;
      if (!k) return true;
      return (
        l.account.toLowerCase().includes(k) ||
        l.message.toLowerCase().includes(k) ||
        catLabel(l.category).includes(k)
      );
    });
  }, [logs, q, filter]);

  const clear = async () => {
    try {
      await api.clearLogs();
      onRefresh();
      toast("日志已清空");
    } catch (e) {
      toast(String(e));
    }
  };

  return (
    <section className="page">
      <div className="page-head">
        <div>
          <h1>日志</h1>
          <p className="muted">网关请求与系统事件，最多保留 500 条。</p>
        </div>
        <button className="btn ghost" onClick={clear}>
          清空
        </button>
      </div>

      <div className="logs-toolbar">
        <div className="logs-toolbar-row">
          <label className="search-box">
            <input
              value={q}
              onChange={(e) => setQ(e.target.value)}
              placeholder="搜索账号、类别或内容"
            />
          </label>
          <span className="muted small">
            {q || filter !== "all"
              ? `匹配 ${shown.length} / ${logs.length} 条`
              : `共 ${logs.length} 条`}
          </span>
        </div>
        <div className="log-filters">
          {[
            { key: "all", label: "全部" },
            { key: "error", label: "报错" },
            { key: "checkin", label: "签到" },
            { key: "notify", label: "通知" },
            { key: "api", label: "接口" },
            { key: "system", label: "系统" },
          ].map((f) => (
            <button
              key={f.key}
              className={`chip ${filter === f.key ? "on" : ""}`}
              onClick={() => setFilter(f.key)}
            >
              {f.label}
              <span className="n">{counts[f.key] ?? 0}</span>
            </button>
          ))}
        </div>
      </div>

      {shown.length === 0 ? (
        <div className="empty">
          <p className="muted">没有匹配的日志。</p>
        </div>
      ) : (
        <div className="log-list">
          {shown.map((l, i) => (
            <div className="log-row" key={`${l.at_ms}-${i}`}>
              <span className="muted small mono">{l.at}</span>
              <span className={`dot ${l.success ? "ok" : "bad"}`} />
              <span className="small">{catLabel(l.category)}</span>
              <span className="log-account small">{l.account || "-"}</span>
              <span className="log-msg small">{l.message}</span>
            </div>
          ))}
        </div>
      )}
    </section>
  );
}
