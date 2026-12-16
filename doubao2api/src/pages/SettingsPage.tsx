import { useEffect, useState } from "react";
import type { ModelInfo, Settings } from "../types";
import * as api from "../api";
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
  toast,
}: {
  settings: Settings;
  models: ModelInfo[];
  version: string;
  onSave: (patch: Partial<Settings>) => void;
  updateStatus: UpdateProgress | null;
  updateBusy: boolean;
  onRunUpdate: () => void;
  updateVersion: string | null;
  toast: (msg: string) => void;
}) {
  const [autostart, setAutostart] = useState(false);
  const [webhookDraft, setWebhookDraft] = useState(settings.notify_webhook);
  const [notifyBusy, setNotifyBusy] = useState(false);

  useEffect(() => {
    api.getAutostart().then(setAutostart).catch(() => {});
  }, []);

  useEffect(() => {
    setWebhookDraft(settings.notify_webhook);
  }, [settings.notify_webhook]);

  const toggleAutostart = async (enabled: boolean) => {
    try {
      setAutostart(await api.setAutostart(enabled));
    } catch (e) {
      toast(String(e));
    }
  };

  const testNotify = async () => {
    const hook = webhookDraft.trim();
    if (!hook) {
      toast("先填写 webhook 地址");
      return;
    }
    setNotifyBusy(true);
    try {
      const resp = await api.testNotify(hook);
      toast(`测试通知已发送：${resp}`);
    } catch (e) {
      toast(String(e));
    } finally {
      setNotifyBusy(false);
    }
  };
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
        <div className="panel-title">自动签到</div>
        <div className="kv">
          <span>启动时签到</span>
          <label className="check">
            <input
              type="checkbox"
              checked={settings.auto_checkin_on_start}
              onChange={(e) =>
                onSave({ auto_checkin_on_start: e.target.checked })
              }
            />
            打开应用时为全部账号签到一次
          </label>
        </div>
        <div className="kv">
          <span>每天定时签到</span>
          <label className="check">
            <input
              type="checkbox"
              checked={settings.schedule_enabled}
              onChange={(e) => onSave({ schedule_enabled: e.target.checked })}
            />
            应用运行时到点自动签到
          </label>
        </div>
        <div className="kv">
          <span>签到时刻</span>
          <input
            type="time"
            className="input narrow"
            value={settings.schedule_time}
            disabled={!settings.schedule_enabled}
            onChange={(e) => {
              const v = e.target.value;
              if (!v) return;
              onSave({ schedule_time: v });
            }}
          />
          <span className="muted small">错过后 30 分钟内打开会补签</span>
        </div>
        <div className="kv">
          <span>随机时间窗</span>
          <input
            type="number"
            className="input tiny"
            min={0}
            max={720}
            value={settings.schedule_window_minutes}
            disabled={!settings.schedule_enabled}
            onChange={(e) =>
              onSave({
                schedule_window_minutes: Math.min(
                  720,
                  Math.max(0, Number(e.target.value) || 0)
                ),
              })
            }
          />
          <span className="muted small">分钟（之后随机一分钟触发，0 = 精确到设定时刻）</span>
        </div>
        <div className="kv">
          <span>随机间隔</span>
          <label className="check">
            <input
              type="checkbox"
              checked={settings.stagger_checkin}
              onChange={(e) => onSave({ stagger_checkin: e.target.checked })}
            />
            批量签到账号间等待
          </label>
          <input
            type="number"
            className="input tiny"
            min={2}
            max={600}
            value={settings.stagger_max_seconds}
            disabled={!settings.stagger_checkin}
            onChange={(e) =>
              onSave({
                stagger_max_seconds: Math.min(
                  600,
                  Math.max(2, Number(e.target.value) || 45)
                ),
              })
            }
          />
          <span className="muted small">秒内随机</span>
        </div>
        <div className="kv">
          <span>顺序与手动</span>
          <label className="check">
            <input
              type="checkbox"
              checked={settings.shuffle_checkin_order}
              onChange={(e) =>
                onSave({ shuffle_checkin_order: e.target.checked })
              }
            />
            打乱签到顺序
          </label>
          <label className="check">
            <input
              type="checkbox"
              checked={settings.manual_stagger}
              onChange={(e) => onSave({ manual_stagger: e.target.checked })}
            />
            手动「全部签到」也加间隔
          </label>
        </div>
        <p className="muted small">
          任务面板里没有「每日签到」任务的账号记为「无签到活动」；上游拒绝（如 `710010702 系统错误`）记为失败。
        </p>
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
        <div className="panel-title">失败通知</div>
        <div className="kv">
          <span>启用通知</span>
          <label className="check">
            <input
              type="checkbox"
              checked={settings.notify_enabled}
              onChange={(e) =>
                onSave({ notify_enabled: e.target.checked })
              }
            />
            签到 / 续签失败时推送到 webhook
          </label>
        </div>
        <div className="kv">
          <span>Webhook 地址</span>
          <input
            className="input"
            value={webhookDraft}
            placeholder="https://example.com/hook?key=..."
            onChange={(e) => setWebhookDraft(e.target.value)}
            onBlur={() => {
              if (webhookDraft.trim() !== settings.notify_webhook) {
                onSave({ notify_webhook: webhookDraft.trim() });
              }
            }}
          />
          <button
            className="btn ghost"
            disabled={notifyBusy}
            onClick={testNotify}
          >
            {notifyBusy ? "发送中…" : "发送测试"}
          </button>
        </div>
        <div className="kv">
          <span>推送时机</span>
          <label className="check">
            <input
              type="checkbox"
              checked={settings.notify_on_schedule}
              onChange={(e) =>
                onSave({ notify_on_schedule: e.target.checked })
              }
            />
            定时 / 启动自动签到失败
          </label>
          <label className="check">
            <input
              type="checkbox"
              checked={settings.notify_on_manual}
              onChange={(e) =>
                onSave({ notify_on_manual: e.target.checked })
              }
            />
            手动签到失败
          </label>
        </div>
        <p className="muted small">
          协议为 GET ?message=正文，仅在有需要处理的失败时推送，不会在全部成功时打扰你。
        </p>
      </div>

      <div className="panel">
        <div className="panel-title">开机自启动</div>
        <div className="kv">
          <span>随系统启动</span>
          <label className="check">
            <input
              type="checkbox"
              checked={autostart}
              onChange={(e) => void toggleAutostart(e.target.checked)}
            />
            开机后自动运行本应用
          </label>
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
