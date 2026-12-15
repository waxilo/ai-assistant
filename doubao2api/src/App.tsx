import { useCallback, useEffect, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import * as api from "./api";
import type { Account, GatewayInfo, LogEntry, ModelInfo, Settings } from "./types";
import { TitleBar } from "./components/TitleBar";
import { AccountsPage } from "./pages/AccountsPage";
import { ApiPage } from "./pages/ApiPage";
import { LogsPage } from "./pages/LogsPage";
import { SettingsPage } from "./pages/SettingsPage";
import {
  autoUpdateProgress,
  checkAndInstall,
  downloadProgress,
  formatBytes,
  nextUpdateNotice,
  probeUpdate,
  type AutoUpdateEvent,
  type UpdateNotice,
  type UpdateProgress,
} from "./updater";

type Tab = "accounts" | "api" | "logs" | "settings";

const UPDATE_FIRST_DELAY_MS = 1_000;
const UPDATE_INTERVAL_MS = 60 * 1000;
const UPDATE_REFOCUS_MIN_GAP_MS = 10_000;

const TABS: { id: Tab; label: string }[] = [
  { id: "accounts", label: "账号" },
  { id: "api", label: "API 接入" },
  { id: "logs", label: "日志" },
  { id: "settings", label: "设置" },
];

export default function App() {
  const [tab, setTab] = useState<Tab>("accounts");
  const [accounts, setAccounts] = useState<Account[]>([]);
  const [settings, setSettings] = useState<Settings | null>(null);
  const [gateway, setGateway] = useState<GatewayInfo | null>(null);
  const [models, setModels] = useState<ModelInfo[]>([]);
  const [logs, setLogs] = useState<LogEntry[]>([]);
  const [version, setVersion] = useState("");
  const [toast, setToast] = useState("");
  const [updateNotice, setUpdateNotice] = useState<UpdateNotice>(null);
  const [updateStatus, setUpdateStatus] = useState<UpdateProgress | null>(null);
  const [updateBusy, setUpdateBusy] = useState(false);

  const refresh = useCallback(async () => {
    try {
      const [accs, st, gw, md, lg] = await Promise.all([
        api.getAccounts(),
        api.getSettings(),
        api.gatewayStatus(),
        api.chatModels(),
        api.getLogs(),
      ]);
      setAccounts(accs);
      setSettings(st);
      setGateway(gw);
      setModels(md);
      setLogs(lg);
    } catch (e) {
      setToast(String(e));
    }
  }, []);

  useEffect(() => {
    refresh();
    api.appVersion().then(setVersion).catch(() => {});
    const timer = window.setInterval(refresh, 4000);
    return () => window.clearInterval(timer);
  }, [refresh]);

  useEffect(() => {
    if (!toast) return;
    const timer = window.setTimeout(() => setToast(""), 3200);
    return () => window.clearTimeout(timer);
  }, [toast]);

  // 后台定时检查新版本，只为点亮侧边栏「设置」上的黄点。
  useEffect(() => {
    let alive = true;
    let lastCheck = 0;
    const run = async () => {
      lastCheck = Date.now();
      try {
        const ver = await probeUpdate();
        if (!alive) return;
        setUpdateNotice((prev) => nextUpdateNotice(prev, ver));
      } catch (e) {
        console.warn("后台检查更新失败：", e);
      }
    };
    const first = window.setTimeout(run, UPDATE_FIRST_DELAY_MS);
    const timer = window.setInterval(run, UPDATE_INTERVAL_MS);
    const recheck = () => {
      if (
        document.visibilityState === "visible" &&
        Date.now() - lastCheck >= UPDATE_REFOCUS_MIN_GAP_MS
      ) {
        void run();
      }
    };
    document.addEventListener("visibilitychange", recheck);
    window.addEventListener("focus", recheck);
    return () => {
      alive = false;
      window.clearTimeout(first);
      window.clearInterval(timer);
      document.removeEventListener("visibilitychange", recheck);
      window.removeEventListener("focus", recheck);
    };
  }, []);

  const showUpdateDot = updateNotice !== null;

  const runUpdate = useCallback(async () => {
    if (updateBusy) return;
    setUpdateBusy(true);
    setUpdateStatus({ status: "checking", message: "正在检查更新…" });
    await checkAndInstall((p) => {
      setUpdateStatus(p);
      if (p.status === "available") setUpdateNotice({ version: p.version ?? "" });
      else if (p.status === "updated") setUpdateNotice(null);
    });
    setUpdateBusy(false);
  }, [updateBusy]);

  // 后端静默更新（autoupdate.rs）推来的阶段事件，并进同一条 updateStatus。
  useEffect(() => {
    const un = listen<AutoUpdateEvent>("auto-update", (e) => {
      const p = e.payload;
      setUpdateStatus(autoUpdateProgress(p));
      if (p.stage === "available") {
        setUpdateBusy(true);
        setUpdateNotice({ version: p.version });
      } else if (p.stage === "failed") {
        setUpdateBusy(false);
      }
    });
    return () => {
      void un.then((f) => f());
    };
  }, []);

  const updateSettings = useCallback(
    async (patch: Partial<Settings>) => {
      if (!settings) return;
      try {
        const saved = await api.saveSettings({ ...settings, ...patch });
        setSettings(saved);
        const gw = await api.gatewayStatus();
        setGateway(gw);
      } catch (e) {
        setToast(String(e));
      }
    },
    [settings]
  );

  const rotateKey = useCallback(async () => {
    try {
      await api.gatewayKeyRotate();
      const st = await api.getSettings();
      setSettings(st);
      setToast("API Key 已重新生成");
    } catch (e) {
      setToast(String(e));
    }
  }, []);

  return (
    <div className="app">
      <TitleBar />
      <div className="shell">
        <nav className="sidebar">
          {TABS.map((t) => (
            <button
              key={t.id}
              className={`nav-item ${tab === t.id ? "active" : ""}`}
              onClick={() => setTab(t.id)}
            >
              {t.label}
              {t.id === "settings" && showUpdateDot && (
                <span
                  className="nav-dot warn"
                  title={`有新版本 v${updateNotice?.version} 可更新`}
                />
              )}
            </button>
          ))}
          <div className="sidebar-bottom">
            {tab !== "settings" &&
              updateStatus &&
              (updateStatus.status === "checking" ||
                updateStatus.status === "downloading" ||
                updateStatus.status === "installing" ||
                updateStatus.status === "updated") && (
                <div className="sidebar-update">
                  <div className="sidebar-update-title">应用更新</div>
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
            <div className="sidebar-foot muted">v{version || "0.1.0"}</div>
          </div>
        </nav>
        <main className="main">
          {tab === "accounts" && (
            <AccountsPage accounts={accounts} onRefresh={refresh} toast={setToast} />
          )}
          {tab === "api" && settings && (
            <ApiPage
              settings={settings}
              gateway={gateway}
              models={models}
              accounts={accounts}
              onSave={updateSettings}
              onRotate={rotateKey}
              toast={setToast}
            />
          )}
          {tab === "logs" && (
            <LogsPage
              logs={logs}
              onRefresh={refresh}
              toast={setToast}
            />
          )}
          {tab === "settings" && settings && (
            <SettingsPage
              settings={settings}
              models={models}
              version={version}
              onSave={updateSettings}
              updateStatus={updateStatus}
              updateBusy={updateBusy}
              onRunUpdate={() => void runUpdate()}
              updateVersion={updateNotice?.version ?? null}
              toast={setToast}
            />
          )}
        </main>
      </div>
      {toast && <div className="toast">{toast}</div>}
    </div>
  );
}
