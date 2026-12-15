export type CheckinRecord = {
  success: boolean;
  already: boolean;
  no_task: boolean;
  message: string;
  credit: number | null;
  continuous_days: number | null;
  total_amount: number | null;
  at: string;
  day: string;
};

export type Account = {
  id: string;
  name: string;
  user_id: string;
  sec_id: string;
  avatar: string;
  profile: string;
  membership: string;
  credits: number | null;
  credits_error: string;
  plan: string;
  plan_active: boolean;
  quota: number | null;
  checkin: CheckinRecord | null;
  checkin_today: boolean;
  created_at: string;
  last_ok_at: string | null;
  status: string;
  cooldown_until: number;
};

export type ImportReport = {
  added: number;
  updated: number;
  total: number;
  source: string;
};

export type Settings = {
  gateway_enabled: boolean;
  gateway_port: number;
  gateway_api_key: string;
  bind_all: boolean;
  default_model: string;
  auto_update_enabled: boolean;
  auto_update_time: string;
  auto_checkin_on_start: boolean;
  schedule_enabled: boolean;
  schedule_time: string;
  schedule_window_minutes: number;
  stagger_checkin: boolean;
  stagger_max_seconds: number;
  shuffle_checkin_order: boolean;
  manual_stagger: boolean;
  manual_stagger_max_seconds: number;
  notify_enabled: boolean;
  notify_webhook: string;
  notify_on_schedule: boolean;
  notify_on_manual: boolean;
};

export type GatewayInfo = {
  enabled: boolean;
  running: boolean;
  port: number;
  last_error: string;
  api_key: string;
  bind_all: boolean;
};

export type ModelInfo = {
  id: string;
  label: string;
  kind: string;
};

export type QoderState = {
  detected: boolean;
  connected: boolean;
  stale: boolean;
  paths: string[];
  provider_id: string;
  base_url: string;
  model_count: number;
};

export type LogEntry = {
  at: string;
  at_ms: number;
  category: string;
  account: string;
  message: string;
  success: boolean;
};

export type DebugResult = {
  text: string;
  think: string;
  error: string;
  ms: number;
};

export type CodexState = {
  found: boolean;
  configPath: string;
  connected: boolean;
  baseUrl: string;
  model: string;
  catalogModels: string[];
};
