import { useCallback, useEffect, useState } from "react";
import * as api from "../api";
import type { Account, DebugResult, GatewayInfo, ModelInfo, QoderState, Settings } from "../types";

export function ApiPage({
  settings,
  gateway,
  models,
  accounts,
  onSave,
  onRotate,
  toast,
}: {
  settings: Settings;
  gateway: GatewayInfo | null;
  models: ModelInfo[];
  accounts: Account[];
  onSave: (patch: Partial<Settings>) => void;
  onRotate: () => void;
  toast: (msg: string) => void;
}) {
  const [port, setPort] = useState(String(settings.gateway_port));
  const [accountId, setAccountId] = useState("");
  const [model, setModel] = useState(settings.default_model);
  const [prompt, setPrompt] = useState("你好，用一句话介绍你自己。");
  const [testing, setTesting] = useState(false);
  const [result, setResult] = useState<DebugResult | null>(null);

  const [qoder, setQoder] = useState<QoderState | null>(null);
  const [qoderBusy, setQoderBusy] = useState(false);
  const [pickedIds, setPickedIds] = useState<string[]>([]);
  const [qoderDefault, setQoderDefault] = useState("");

  const refreshQoder = useCallback(async () => {
    try {
      setQoder(await api.qoderStatus());
    } catch {
      setQoder(null);
    }
  }, []);

  useEffect(() => {
    void refreshQoder();
  }, [refreshQoder, settings.gateway_port, settings.gateway_api_key, settings.gateway_enabled]);

  useEffect(() => {
    if (!models.length) return;
    setPickedIds((prev) => {
      const kept = prev.filter((id) => models.some((m) => m.id === id));
      return kept.length ? kept : models.map((m) => m.id);
    });
  }, [models]);

  useEffect(() => {
    if (!pickedIds.length) return;
    if (!pickedIds.includes(qoderDefault)) {
      setQoderDefault(
        pickedIds.includes(settings.default_model) ? settings.default_model : pickedIds[0]
      );
    }
  }, [pickedIds, settings.default_model, qoderDefault]);

  const togglePick = (id: string) => {
    setPickedIds((prev) =>
      prev.includes(id) ? prev.filter((x) => x !== id) : [...prev, id]
    );
  };

  const connectQoder = async () => {
    setQoderBusy(true);
    try {
      const q = await api.qoderConnect(pickedIds, qoderDefault);
      setQoder(q);
      toast("Qoder 已接入；Qoder 正在运行的话重启后生效");
    } catch (e) {
      toast(String(e));
    } finally {
      setQoderBusy(false);
    }
  };

  const disconnectQoder = async () => {
    setQoderBusy(true);
    try {
      setQoder(await api.qoderDisconnect());
      toast("已从 Qoder 移除 Doubao2API");
    } catch (e) {
      toast(String(e));
    } finally {
      setQoderBusy(false);
    }
  };

  useEffect(() => {
    setPort(String(settings.gateway_port));
  }, [settings.gateway_port]);

  useEffect(() => {
    setModel(settings.default_model);
  }, [settings.default_model]);

  const running = gateway?.running ?? false;
  const baseUrl = `http://127.0.0.1:${gateway?.port || settings.gateway_port}/v1`;

  const copy = async (text: string, label: string) => {
    try {
      await navigator.clipboard.writeText(text);
      toast(`${label}已复制`);
    } catch {
      toast("复制失败，请手动选中");
    }
  };

  const runTest = async () => {
    setTesting(true);
    setResult(null);
    try {
      const r = await api.debugSend(accountId || null, prompt, model);
      setResult(r);
    } catch (e) {
      toast(String(e));
    } finally {
      setTesting(false);
    }
  };

  return (
    <section className="page">
      <div className="page-head">
        <div>
          <h1>API 接入</h1>
          <p className="muted">OpenAI 兼容网关。默认只监听本机，每个请求都必须带 Key。</p>
        </div>
        <button
          className={`btn ${settings.gateway_enabled ? "danger" : "primary"}`}
          onClick={() => onSave({ gateway_enabled: !settings.gateway_enabled })}
        >
          {settings.gateway_enabled ? "关闭网关" : "开启网关"}
        </button>
      </div>

      <div className="panel">
        <div className="panel-title">
          状态
          <span className={`chip ${running ? "ready" : "needs_login"}`}>
            {running ? "运行中" : settings.gateway_enabled ? "启动中" : "已停止"}
          </span>
        </div>
        {gateway?.last_error ? (
          <p className="error-text">{gateway.last_error}</p>
        ) : null}
        <div className="kv">
          <span>Base URL</span>
          <code>{baseUrl}</code>
          <button className="btn ghost" onClick={() => copy(baseUrl, "Base URL")}>
            复制
          </button>
        </div>
        <div className="kv">
          <span>API Key</span>
          <code className="key">{settings.gateway_api_key}</code>
          <button className="btn ghost" onClick={() => copy(settings.gateway_api_key, "API Key")}>
            复制
          </button>
          <button className="btn ghost" onClick={onRotate}>
            重新生成
          </button>
        </div>
        <div className="kv">
          <span>监听端口</span>
          <input
            className="input narrow"
            value={port}
            disabled={running}
            onChange={(e) => setPort(e.target.value)}
          />
          <button
            className="btn ghost"
            disabled={running}
            onClick={() => onSave({ gateway_port: Number(port) || 8791 })}
          >
            保存
          </button>
          {running && <span className="muted small">先关闭网关再改端口</span>}
        </div>
        <div className="kv">
          <span>允许局域网访问</span>
          <label className="check">
            <input
              type="checkbox"
              checked={settings.bind_all}
              onChange={(e) => onSave({ bind_all: e.target.checked })}
            />
            绑定 0.0.0.0（默认仅 127.0.0.1）
          </label>
        </div>
      </div>

      <div className="panel">
        <div className="panel-title">模型</div>
        <div className="model-list">
          {models.map((m) => (
            <div className="model-row" key={m.id}>
              <code>{m.id}</code>
              <span className="muted small">{m.label}</span>
            </div>
          ))}
        </div>
      </div>

      <div className="panel">
        <div className="panel-title">
          一键接入 Qoder
          <span className={`chip ${qoder?.connected ? "ready" : "needs_login"}`}>
            {!qoder?.detected
              ? "未检测到 Qoder"
              : qoder.connected
                ? "已接入"
                : qoder.stale
                  ? "需重新接入"
                  : "未接入"}
          </span>
        </div>
        <p className="muted small">
          写入 Qoder 的自定义模型（openai-compatible）。接入后在 Qoder 的模型选择里选
          「Doubao2API」；Qoder 正在运行的话重启后生效。
        </p>
        {qoder?.paths.length ? (
          <p className="muted small">配置文件：{qoder.paths.join("、")}</p>
        ) : null}
        {qoder?.detected ? (
          <>
            <details>
              <summary className="muted small">
                选择要暴露的模型（{pickedIds.length}/{models.length}）
              </summary>
              <div className="row gap">
                <button
                  className="btn ghost"
                  onClick={() => setPickedIds(models.map((m) => m.id))}
                >
                  全选
                </button>
                <button className="btn ghost" onClick={() => setPickedIds([])}>
                  清空
                </button>
              </div>
              <div className="model-list">
                {models.map((m) => (
                  <label className="model-row check" key={m.id}>
                    <input
                      type="checkbox"
                      checked={pickedIds.includes(m.id)}
                      onChange={() => togglePick(m.id)}
                    />
                    <code>{m.id}</code>
                    <span className="muted small">{m.label}</span>
                  </label>
                ))}
              </div>
            </details>
            <div className="kv">
              <span>默认模型</span>
              <select
                className="input narrow"
                value={qoderDefault}
                onChange={(e) => setQoderDefault(e.target.value)}
              >
                {models
                  .filter((m) => pickedIds.includes(m.id))
                  .map((m) => (
                    <option key={m.id} value={m.id}>
                      {m.id}（{m.label}）
                    </option>
                  ))}
              </select>
            </div>
            <div className="row gap">
              <button
                className="btn primary"
                disabled={qoderBusy || !settings.gateway_enabled || !pickedIds.length}
                onClick={connectQoder}
              >
                {qoder?.connected ? "更新接入" : "一键接入"}
              </button>
              <button
                className="btn ghost"
                disabled={qoderBusy || (!qoder?.connected && !qoder?.stale)}
                onClick={disconnectQoder}
              >
                断开
              </button>
              {!settings.gateway_enabled && (
                <span className="muted small">先开启网关</span>
              )}
            </div>
          </>
        ) : null}
      </div>

      <div className="panel">
        <div className="panel-title">连通性测试</div>
        <p className="muted small">
          直接用网关同一条链路发一条消息。探针校准请求体时也用它。
        </p>
        <div className="row gap">
          <select
            className="input narrow"
            value={accountId}
            onChange={(e) => setAccountId(e.target.value)}
          >
            <option value="">自动选择账号</option>
            {accounts.map((a) => (
              <option key={a.id} value={a.id}>
                {a.name}
              </option>
            ))}
          </select>
          <select className="input narrow" value={model} onChange={(e) => setModel(e.target.value)}>
            {models.map((m) => (
              <option key={m.id} value={m.id}>
                {m.id}
              </option>
            ))}
          </select>
        </div>
        <textarea
          className="input"
          rows={3}
          value={prompt}
          onChange={(e) => setPrompt(e.target.value)}
        />
        <div className="row gap">
          <button className="btn primary" disabled={testing} onClick={runTest}>
            {testing ? "请求中…" : "发送测试"}
          </button>
          {result && <span className="muted small">耗时 {result.ms}ms</span>}
        </div>
        {result && (
          <div className="result">
            {result.error ? <p className="error-text">{result.error}</p> : null}
            {result.think ? (
              <details open>
                <summary>思考过程</summary>
                <pre>{result.think}</pre>
              </details>
            ) : null}
            {result.text ? (
              <div>
                <div className="muted small">回答</div>
                <pre>{result.text}</pre>
              </div>
            ) : null}
            {!result.error && !result.text ? (
              <p className="muted small">没有拿到内容，可能上游没有返回。</p>
            ) : null}
          </div>
        )}
      </div>
    </section>
  );
}
