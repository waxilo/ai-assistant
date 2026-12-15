import * as api from "../api";
import type { LogEntry } from "../types";

export function LogsPage({
  logs,
  onRefresh,
  toast,
}: {
  logs: LogEntry[];
  onRefresh: () => void;
  toast: (msg: string) => void;
}) {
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

      {logs.length === 0 ? (
        <div className="empty">
          <p className="muted">还没有日志。</p>
        </div>
      ) : (
        <div className="log-list">
          {logs.map((l, i) => (
            <div className="log-row" key={`${l.at_ms}-${i}`}>
              <span className="muted small mono">{l.at}</span>
              <span className={`dot ${l.success ? "ok" : "bad"}`} />
              <span className="small">{l.category}</span>
              <span className="log-account small">{l.account || "-"}</span>
              <span className="log-msg small">{l.message}</span>
            </div>
          ))}
        </div>
      )}
    </section>
  );
}
