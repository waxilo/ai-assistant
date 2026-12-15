import type { ModelInfo, Settings } from "../types";
import {
  downloadProgress,
  formatBytes,
  type UpdateProgress,
} from "../updater";

export function SettingsPage({
  settings,
  models,
  version,
  onSave,
  updateStatus,
  updateBusy,
  onRunUpdate,
  updateVersion,
}: {
  settings: Settings;
  models: ModelInfo[];
  version: string;
  onSave: (patch: Partial<Settings>) => void;
  updateStatus: UpdateProgress | null;
  updateBusy: boolean;
  onRunUpdate: () => void;
  updateVersion: string | null;
}) {
  const dl = downloadProgress(updateStatus);
  const updMsg = updateStatus?.message ?? "";
  const updTone =
    updateStatus?.status === "error"
      ? " err"
      : updateStatus?.status === "updated" ||
          updateStatus?.status === "no-update"
        ? " ok"
        : "";

  return (
    <section className="page">
      <div className="page-head">
        <div>
          <h1>设置</h1>
          <p className="muted">本机配置。账号登录态只存在本机，不上传任何云端。</p>
        </div>
      </div>

      <div className="panel">
        <div className="panel-title">默认模型</div>
        <select
          className="input narrow"
          value={settings.default_model}
          onChange={(e) => onSave({ default_model: e.target.value })}
        >
          {models.map((m) => (
            <option key={m.id} value={m.id}>
              {m.id}（{m.label}）
            </option>
          ))}
        </select>
        <p className="muted small">客户端没传 model 时用它。</p>
      </div>

      <div className="panel">
        <div className="panel-title">应用更新</div>
        <div className="kv">
          <span>版本</span>
          <code>
            {updateVersion
              ? `v${version || "0.1.0"} → v${updateVersion}`
              : `v${version || "0.1.0"}`}
          </code>
          <button
            className={`btn ${updateVersion ? "primary" : "ghost"}`}
            disabled={updateBusy}
            onClick={onRunUpdate}
          >
            {updateBusy ? "检查中…" : updateVersion ? "立即更新" : "检查更新"}
          </button>
        </div>
        <div className="kv">
          <span>静默自动更新</span>
          <label className="check">
            <input
              type="checkbox"
              checked={settings.auto_update_enabled}
              onChange={(e) =>
                onSave({ auto_update_enabled: e.target.checked })
              }
            />
            到点自动下载安装并重启
          </label>
        </div>
        <div className="kv">
          <span>更新时刻</span>
          <input
            type="time"
            className="input narrow"
            value={settings.auto_update_time}
            disabled={!settings.auto_update_enabled}
            onChange={(e) => {
              const v = e.target.value;
              if (!v) return;
              onSave({ auto_update_time: v });
            }}
          />
          <span className="muted small">
            应用保持运行时生效；该时刻关机则在当天首次启动后补做。
          </span>
        </div>
        <div className="upd-line" aria-live="polite">
          <span className={`upd-status${updTone}`} title={updMsg || undefined}>
            {updMsg}
          </span>
          {dl && (
            <>
              {dl.percent !== null && (
                <div className="upd-progress-wrap">
                  <div
                    className="upd-progress-bar"
                    style={{ width: `${dl.percent}%` }}
                  />
                </div>
              )}
              {(dl.percent !== null || dl.downloaded > 0) && (
                <span className="upd-progress-text">
                  {dl.percent === null
                    ? `已下载 ${formatBytes(dl.downloaded)}`
                    : `${formatBytes(dl.downloaded)} / ${formatBytes(dl.total)} · ${dl.percent}%`}
                </span>
              )}
            </>
          )}
        </div>
      </div>

      <div className="panel">
        <div className="panel-title">关于</div>
        <p className="muted small">
          豆包网页端协议会变，发现请求失败时先在「账号」页导出探针，再按真实请求校准。
        </p>
      </div>
    </section>
  );
}
