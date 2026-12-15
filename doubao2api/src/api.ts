import { invoke } from "@tauri-apps/api/core";
import type {
  Account,
  CodexState,
  DebugResult,
  GatewayInfo,
  ImportReport,
  LogEntry,
  ModelInfo,
  QoderState,
  Settings,
} from "./types";

export const appVersion = () => invoke<string>("app_version");

export const getAccounts = () => invoke<Account[]>("get_accounts");
export const importLocalAccounts = () =>
  invoke<ImportReport>("import_local_accounts");
export const refreshCredits = () => invoke<Account[]>("refresh_credits");
export const checkinOne = (id: string) =>
  invoke<Account>("checkin_one", { id });
export const checkinAll = () => invoke<Account[]>("checkin_all");
export const removeAccount = (id: string) => invoke<void>("remove_account", { id });
export const testAccount = (id: string) =>
  invoke<DebugResult>("test_account", { id });

export const getSettings = () => invoke<Settings>("get_settings");
export const saveSettings = (settings: Settings) =>
  invoke<Settings>("save_settings", { settings });
export const gatewayStatus = () => invoke<GatewayInfo>("gateway_status");
export const gatewayKeyRotate = () => invoke<string>("gateway_key_rotate");
export const chatModels = () => invoke<ModelInfo[]>("chat_models");
export const qoderStatus = () => invoke<QoderState>("qoder_status");
export const qoderConnect = (ids: string[], defaultModel: string) =>
  invoke<QoderState>("qoder_connect", { ids, defaultModel });
export const qoderDisconnect = () => invoke<QoderState>("qoder_disconnect");
export const debugSend = (accountId: string | null, prompt: string, model: string) =>
  invoke<DebugResult>("debug_send", { accountId, prompt, model });

export const getLogs = () => invoke<LogEntry[]>("get_logs");
export const clearLogs = () => invoke<void>("clear_logs");

export const testNotify = (webhook: string) =>
  invoke<string>("test_notify", { webhook });
export const getAutostart = () => invoke<boolean>("get_autostart");
export const setAutostart = (enabled: boolean) =>
  invoke<boolean>("set_autostart", { enabled });

export const codexStatus = () => invoke<CodexState>("codex_status");
export const codexConnect = (models: string[], defaultModel: string) =>
  invoke<CodexState>("codex_connect", { models, defaultModel });
export const codexDisconnect = () => invoke<CodexState>("codex_disconnect");
