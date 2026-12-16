# Doubao2API（Tauri 桌面端）

把**本机豆包客户端的账号池**变成 OpenAI 兼容 API：本机起网关，给 Key，任何能填自定义 Base URL 的客户端都能直接接上。

> 关键结论（实测）：豆包网页端的**模型目录**由 `POST /alice/user/config/pull`
> （object 1004）下发，`menu_conf_v2` 里有 21 个模型：对话模式（快速 / 专家）与
> 工作模式（自动 + DeepSeek / 豆包 / GLM / Qwen / Kimi / MiniMax / Step / MiMo 等）。
> 该接口只带 `sessionid`（并依赖页面下发的 `ttwid`）即可读取，模型目录随网页更新自动刷新。
>
> 对话走网页真实的 `POST /chat/completion`（v2 请求体），纯 HTTP 只带 `sessionid`
> 就能通（实测不带 `a_bogus` / `msToken` 也正常返回，无需 WebView 或浏览器环境）。
> 正文增量在 `CHUNK_DELTA`（`{"text":...}`）与 `STREAM_CHUNK` 的文本块里交错到达，
> 两者都要按顺序拼接；带 `parent_id` 的思考子块不混进正文。

## 当前状态

- [x] Tauri 骨架、单实例、托盘
- [x] 应用内更新（参考 workbuddy2api）：侧栏有新版本提示 + 手动「立即更新」（多镜像加速下载 + minisign 验签）
      + 静默自动更新（默认每天 05:00，可在「设置」改时刻或关闭）；发布通道 `doubao2api-latest`
- [x] 本机账号导入：启动自动同步 + 手动「从本机豆包导入」
- [x] 多账号池：轮询选号、失败冷却、验证码/登录失效分类
- [x] 自动续签：启动与运行中每 30 分钟调豆包 `passport/token/beat/web` 续期 sessionid，并同步本机登录态；已失效的账号需在豆包客户端重新登录
- [x] 自动签到：账号页单个 / 全部签到；设置页可开「启动时签到」「每天定时签到」（时刻 + 随机时间窗，30 分钟内补签）
- [x] 静默切号：同一请求最多试 3 个账号，首字节前失败自动换号重发
- [x] 账号积分：卡片显示余额；订阅套餐账号显示实际可用额度（如 2,542）
- [x] 网关：`/v1/models`、`/v1/chat/completions`（流式 + 非流式）、Key 鉴权
- [x] 完整模型目录：21 个模型（快速 / 专家 / 自动 / DeepSeek / 豆包 / GLM / Qwen / Kimi / MiniMax / Step / MiMo），
      启动时从网页刷新，失败用内置目录兜底
- [x] 模型选择：OpenAI `model` 字段映射到豆包 `model_item_key` / 模式 / 推理档位
- [x] 一键接入 Qoder：写入 `~/.qoder-cn/settings.json`（及 `~/.qoder`）的自定义 provider
- [x] 一键接入 Codex：写入 `~/.codex/config.toml` 的自定义 provider（`wire_api = "responses"`）+ 模型目录
- [x] 失败通知：签到 / 续签失败推送到自配 webhook（`GET ?message=…`）
- [x] 开机自启动：随系统启动运行
- [x] 日志筛选：按类别（系统 / 接口 / 签到 / 通知）与关键字搜索
- [x] 真机探针：导入、对话、网关流式/非流式端到端
- [ ] 图片 / 视频 / 音乐生成的真实端点与额度

## 快速开始

1. 安装并登录**豆包 PC 客户端**（客户端里登录几个账号，这里就能读到几个）。
2. `npm install && npm run tauri dev`
3. 「账号」页会自动出现本机账号；若没有，点「从本机豆包导入」。
4. 「设置」里打开网关（默认端口 `8791`），复制 API Key。
5. 调用：

```bash
curl http://127.0.0.1:8791/v1/models -H "Authorization: Bearer sk-db-..."

curl http://127.0.0.1:8791/v1/chat/completions \
  -H "Authorization: Bearer sk-db-..." \
  -H "Content-Type: application/json" \
  -d '{"model":"deepseek-v4-1-flash","messages":[{"role":"user","content":"你好"}]}'
```

`model` 用 `/v1/models` 返回的 id（如 `doubao`、`doubao-expert`、`doubao-auto`、
`deepseek-v4-1-flash`、`kimi-k3-1-pro`、`glm-5-4`、`qwen4-max` 等）。
`stream: true` 时返回标准 OpenAI SSE。

## 静默切号

与 workbuddy2api 同一套策略：**同一个请求最多试 3 个账号**，每次失败先把账号落冷却，再换下一个。

- 流式请求在「首个正文/思考增量」到达前不给客户端写任何字节，因此失败可完全静默地换号；
  一旦开始输出，中途失败就按正常流错误结束（不再重发，避免半截回答拼接）。
- 非流式请求在拿到内容前失败同样换号；已有内容后失败直接回错。
- 参数/格式类错误（`710020202`、400/413/422）不换号、也不冷却账号。
- 登录失效、验证码、限流、5xx/网络错误都会换号；对应账号分别标为 `needs_login` / `captcha` / 冷却。

## 自动签到

「天天领额度」每日签到，与 workbuddy2api 同一套节奏策略：

- 状态：`POST /alice/ug/campaign/v3/detail/`（body `{"campaign_group_code":"pc_incentive_task_mvp_v3"}`），
  在 `data.tasks[]` 里找 `task_kind == "daily_signin"` 的 `daily_checkin`（`checked_in_today` / `continuous_days` / `reward.reward_amount`）。
- 领取：`POST /alice/ug/campaign/landing/checkin`（body `{"scene":"pc_incentive_task_mvp_v3"}`）；
  服务端幂等，重复领取返回 `idempotent: true`，按「今日已签」处理。
- 请求带本机客户端设备指纹（Local State 的 `aha.device.device_id` / `install_id`、`aid=582478`、
  `client_platform=pc_client`、`fp=verify_<device_id>`），与豆包桌面端签到请求一致；读不到设备信息时退回网页参数。
- 任务面板返回 `code 0` 但 `data.tasks[]` 里没有 `daily_signin` 任务，才记为「无签到活动」，不当失败、不冷却账号；
  登录失效返回 `710012001`，账号标记为 `needs_login`。
- `710010702 系统错误` 是豆包通用拒绝码（缺前端请求签名 / 风控 / 服务异常都会返回，积分、套餐接口同样会用它），
  **不代表账号没有签到活动**，按失败记录并显示上游原因。
- 账号页每张卡有「签到」，右上角有「全部签到」；设置页可打开「启动时签到」和「每天定时签到」，
  支持随机时间窗（错过后 30 分钟内补签）、批量账号随机间隔与顺序打乱。

## 一键接入 Qoder

「API 接入」页底部有「一键接入 Qoder」：开启网关后勾选要暴露的模型、选默认模型，点「一键接入」，
即可在 Qoder 的模型选择里看到「Doubao2API」。

写入的是 Qoder 的 BYOK 自定义 provider（`type: openai-compatible`、`protocol: openai`，
请求路径为 `<baseUrl>/chat/completions`，所以 `baseUrl` 用 `http://127.0.0.1:<port>/v1`）：

- 目标文件：`~/.qoder-cn/settings.json` 与 `~/.qoder/settings.json`（目录存在才写）。
- 键名：`qoder-custom-<uuid>`，uuid 落在应用数据目录的 `qoder.json`，重启后不变。
- 只增删自己那一条，其余 provider / 顶层键原样保留（保留原键序）；首次写入前把原文件备份为
  `<app-data>/qoder-cn-settings.bak.json` / `qoder-settings.bak.json`。
- 网关端口或 Key 变了，页面会提示「需重新接入」，再点一次即可；关闭网关会自动把条目摘掉。
- 无需重启：Qoder 的模型选择器从 settings.json 热读取 provider（最长约 1 分钟自动刷新）；
  但 Qoder 0.6.2 的「设置 → 模型」页会把 profile 清单缓存在主进程内存里，外部改写该文件不会即时刷新这个页面。

## `/v1/responses` 与一键接入 Codex

网关除了 `/v1/chat/completions`，还提供 OpenAI **Responses** 接口 `/v1/responses`
（流式与非流式都有），用来喂 Codex 这类只认 `wire_api = "responses"` 的客户端。

- 请求转换：`instructions` → system 消息；`input` 字符串 → user 消息；
  `input` 数组里的 `message` / `function_call` / `function_call_output` 依次转成
  system / assistant / user 文本；`reasoning` 与 `tools` 声明被丢弃。
- 响应事件序列（`sequence_number` 从 0 连续递增）：
  `response.created` → `response.in_progress` → `response.output_item.added` →
  `response.content_part.added` → `response.output_text.delta`×N →
  `response.output_text.done` → `response.content_part.done` →
  `response.output_item.done` → `response.completed`；失败时终态是 `response.failed`。
- 切号语义与 `/v1/chat/completions` 一致：首个内容增量前失败静默换号，已开始输出后失败走终态错误事件。

「API 接入」页的「一键接入 Codex」：开启网关后勾选模型、选默认模型，点「一键接入」，
即写入 `~/.codex/config.toml`（目录不存在时会提示未检测到 Codex）：

- 写入 `[model_providers.doubao2api]`（`base_url = http://127.0.0.1:<port>/v1`、
  `wire_api = "responses"`、`experimental_bearer_token` 写入网关 Key），
  以及顶层 `model_provider` / `model_catalog_json` / `model`；
- 模型目录写到 `~/.codex/doubao2api-model-catalog.json`（`model_catalog_json` 指向它）；
- 同时把 `apps` / `tool_suggest` / `remote_plugin` 特性与 analytics 表置为关闭，
  避免 Codex 自己去调没有工具能力的豆包上游；
- 只增删自己那几处，其余配置原样保留；首次写入前把原文件备份为
  `<app-data>/codex-config.bak.toml`，「断开」时按备份还原。

**已知限制**：豆包网页端只返回文本，没有工具调用能力。Codex 里的命令执行 / 文件编辑
等工具不会生效，只能当对话模型使用；历史里的 `function_call` 会被降级成普通文本。

## 失败通知

「设置」页的「失败通知」：填自配 webhook（`GET {webhook}?message=<URL 编码正文>`，
带普通浏览器 UA，失败重试 3 次），只在**有需要人处理的失败**时推送：

- 定时 / 启动自动签到失败 → 一条汇总（成功 / 已签 / 无活动计数 + 前 5 个失败明细）；
- 手动签到失败 → 单账号一条；
- 续签失效（登录态被服务端吊销、无法自动恢复）→ 汇总告警，按 key 冷却去重，
  记账落盘 `alert_state.json`，跨重启有效。

通知永远只是尽力而为：推送失败只写日志，不影响签到 / 续签主流程。

## 积分

积分接口：`POST /commerce/benefit_supply/credit/get_credit_num_optional_tasks`
（body `{"need_tasks":false}`），余额在 `data.credit_info.total_credit_num`，同样只带 `sessionid`。

**订阅套餐账号不按积分计费**：这类账号调积分接口会返回 `710010702 系统错误`
（例如「豆包工作体验套餐」，`hasActiveSubscription: true`）。此时改用
`POST /alice/commerce/sale/subscription/list/` 查到套餐名，卡片显示「订阅额度」，
悬停可见套餐名；没有订阅又查不到积分的账号才显示「积分 —」。

订阅账号的**可用额度**（如 2,542 = 套餐 2,142 + 赠送 400）来自会员页
`POST /alice/commerce/sale/subscription/overview/`（body `{"product_line":"membership"}`），
同样纯 HTTP 只带 `sessionid` 即可（不带 `a_bogus` 实测也返回完整数据）。
取 `data.quota_balance_overview.total_remaining_amount`，没有该字段时把 `summaries[].remaining_amount`
相加。卡片显示「额度 2,542」；额度读取失败时退回「订阅额度」。

## 模型目录

`POST /alice/user/config/pull`（object 1004）返回的 `menu_conf_v2` 同时给出模式与模型：

- 对话模式（mode 1，agent_mode 2）：快速（`0`）、专家（`3`）
- 工作模式（mode 3，agent_mode 1）：自动（`9`）+ 18 个模型（DeepSeek V4.1 Flash / V4 Pro、
  豆包 2.2 Preview / 2.1 Lite / 2.1 Pro、GLM 5.4 / 5.3 / 5.3 Flash、Qwen 4 Max / 3.8 Max / 3.8 Flash、
  Kimi K3.1 Pro / 高速 / K3、MiniMax M4、Step 5、MiMo V2.6 Pro / Flash）

每个模型带 `model_item_key`、默认推理档位（`reasoning_effort_config.default_level`）、
`model_extra_params`（窗口大小 / memory_profile）和优惠标签。后端启动时刷新并写入
`models.json`，刷新失败就用 `protocol::static_models()` 内置目录兜底；前端「设置 → 默认模型」
和 `/v1/models` 共用这份目录。

## 对话链路（纯 HTTP）

`/chat/completion` 的请求体需要 `option.conversation_init_ext` / `model_config` /
`aggregate_params` 三处同时带上模型 key、模式与档位。直接用 Rust `reqwest` POST，
请求头带 `sessionid` cookie、`Origin/Referer/User-Agent/Agw-Js-Conv`，解析返回的 SSE：

- `CHUNK_DELTA`：`{"text":"..."}`，正文增量（主要来源）；
- `STREAM_CHUNK`：`patch_object == 1` 的 `content_block[].content.text_block.text`，与正文交错；
- `STREAM_MSG_NOTIFY`：补充文本块；
- `STREAM_ERROR` / `SSE_REPLY_END`：错误与结束。

整个应用不创建任何隐藏 WebView / 后台窗口；切换账号只是换 cookie。

## 本地开发

```bash
npm install
CARGO_NET_OFFLINE=true npm run tauri dev
```

> 本机 `crates.io` 走代理会 502，`cargo` 必须离线；`Cargo.lock` 沿用工作区同源版本。

单测与真机探针：

```bash
cd src-tauri
cargo test --offline --lib
cargo test --offline --lib -- --ignored --nocapture   # 读真实 Local State + 真实模型目录 + 真实对话/网关端到端
```

## 目录

```
src-tauri/src/
  gateway/        # 对外 OpenAI 兼容网关（httpsrv + auth + 选号/冷却）
    responses.rs  # /v1/responses 请求解析 + SSE 事件翻译
  codex.rs        # 一键接入 Codex：写/摘 config.toml + 模型目录
  notify.rs       # 失败告警：webhook 拼装、推送、告警正文
  alerts.rs       # 续签失效告警：按 key 冷却去重
  doubao/
    local.rs      # 读本机 Local State → 多账号 sessionid + 昵称/头像/会员
    client.rs     # 纯 HTTP：对话 SSE、积分/订阅额度、自动续签、签到、目录拉取
    protocol.rs   # v2 请求体 / 安全参数 / 内置 21 模型目录 / 目录解析
    catalog.rs    # 动态模型目录：刷新、落盘缓存、兜底
    checkin.rs    # 每日签到：单号/批量、随机间隔、定时调度与补签
    qoder.rs      # 一键接入 Qoder：写入/摘除自定义 provider
    sse.rs        # 增量类型（文本 / 思考 / 结束 / 错误）
    accounts.rs   # 账号持久化（sessionid 仅在本地，不下发前端）
    settings.rs   # 网关开关 / 端口 / Key
  commands.rs     # 前端命令（仅主窗口可调用）
```

## 安全边界

- `sessionid` 属于凭证：只存本机数据目录的 `accounts.json`，不通过 `AccountView` 暴露给前端，也不写日志。
- 网关默认只监听 `127.0.0.1`，**每个请求都必须带 Key**（无本机豁免）。
- 上游请求只发往 `www.doubao.com`，不做通用代理。
