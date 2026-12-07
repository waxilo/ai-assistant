# WorkBuddy 5.12.3 对话流量接管：两轮实测结论

> 日期：2026-12-07
> 环境：WorkBuddy 客户端 5.12.3（`%LOCALAPPDATA%\Programs\WorkBuddy\versions\5.12.3`）、
> workbuddy-assistant dev 版 0.1.77（含未发版改动）、反代 `127.0.0.1:8787`
> 结论一句话：**配置层（文件 / 环境变量 / 特性开关）全部无效，对话链路的基址不从这里取。**

---

## 1. 试过什么、结果如何

| # | 手段 | 落地证据 | 对话是否走 8787 |
| --- | --- | --- | --- |
| 1 | env `CODEBUDDY_BASE_URL=…8787` | journal `install` 事件写入 | 否 |
| 2 | patch 官方 product 配置的 `endpoint` | watcher 毫秒级接管，journal `patch` 点名文件 | 否 |
| 3 | 镜像 + `ACC_PRODUCT_CONFIG_PATH` / `ACC_PRODUCT_CONFIG_V3` | daemon 确实读了镜像：`acc-read-path outcome=ok models=64`（18:08，pid 98284） | 否 |
| 4 | 四层入口全钉（`endpoint` / `officialEndpoints` / `stagingEndpoint` / 两个引擎开关） | 491 个文件全部改写，文件内容实测全为 8787 + `false` | 否 |
| 5 | 关 `ConversationEngine` / `ProjectLocalConversationEngine` 逼回旧引擎 | `perf-metrics-cli-pids.json` = `{"pids":[]}`，没有拉起任何 CLI 进程 | 否 |

第 4 轮是条件最干净的一次：客户端 18:39 重启，watcher 抢在 daemon 读取**之前**完成改写
（journal patch `104576` @18:39:41，`acc-read-input` @18:39:42.530），
daemon 读到的确实是全钉后的配置 —— 结果仍是 0 条 `route_start`、8787 零对话入站。

---

## 2. 三条机制性证据

### 2.1 对话请求不经过任何可观测层

- `~/.workbuddy/logs/daemon.log` 全量搜索无 `chat/completions`、`streamGenerate`、`/v1/messages`
  （只有 `skills-fetch` 走 `https://www.workbuddy.cn`）。
- `~/.workbuddy/logs/network-failover.jsonl` 只有 `config.fetch`、`login.account.poll` 这类操作，
  **没有 `chat.stream`**。
- 结论：对话由客户端内置 agent-sdk 在主进程内直接发 HTTP，绕开 daemon 的桥接层与
  network-failover 的 core-api 路由层。

### 2.2 SDK 向宿主要配置，宿主没有这个 handler

```
[WB-SDK] invoke error on "getProductConfiguration": No handler for "getProductConfiguration"
```

全天 **341 次**，每次对话交互必现。sdk 通过 RPC 取 product config 失败后退回内置默认基址，
文件级配置（endpoint / officialEndpoints / productFeatures）与用户级 env 都在它视野之外。

### 2.3 引擎开关是远程特性，本地压不过

`app.asar` 中的实际实现：

```js
function applyConversationEngineRemoteFeatures(t, n) {
  let i = { ...t };
  for (let k of ['ConversationEngine', 'ProjectLocalConversationEngine'])
    if (typeof n?.[k] === 'boolean') Object.assign(i, { [k]: n[k] });
  return i;
}
function isProjectLocalConversationEngineEnabled(t) {
  return t.ConversationEngine !== false && t.ProjectLocalConversationEngine !== false;
}
```

服务端下发 `true` 时会覆盖本地写法，所以这两个键只是空开关 —— 改了不报错、也不起作用。

---

## 3. 基址到底跟谁走

daemon 启动日志：

```
[FirstScreen] [DaemonBackgroundServices] deferred initial warm start
  ownerKey=bf8a3f24-6415-4ec6-95a7-9e1e788c1976|copilot.tencent.com|
```

`ownerKey` 的组成是 `用户 id | 认证域 | 会话/工作区`。对话基址跟着**登录态的认证域**走，
而认证域来自 token 的 `iss`，与 product config 无关。

旁证：`~/.workbuddy/failover.json` 的 `trustedOrigins` 只能收窄不能扩展
（`filter(e => a.includes(e))`，多出来的打 `untrusted_remote_origin_rejected`），
所以 `127.0.0.1` 永远进不了那个白名单。

---

## 4. 还剩什么路

只剩网络层：**hosts 劫持 + 本地 TLS 终结**。门槛与待验证项：

| 项 | 说明 |
| --- | --- |
| 管理员权限 | 改 `C:\Windows\System32\drivers\etc\hosts`、装自签 CA 到「受信任的根证书颁发机构」 |
| 端口 | hosts 不支持端口，必须在本机 `<域名>:443` 起监听 |
| 证书 | 自签 CA 签发 `www.workbuddy.cn` / `copilot.tencent.com` 等域名的叶子证书 |
| **待验证** | 客户端是否做证书 pinning（若做了，MITM 直接失败） |
| **待验证** | 对话是否连 IP 而非域名（曾有 `-> 14.17.83.246:443`、证书 `CN=*.ias.tencent-cloud.net` 的观察；若 SDK 直连 IP，hosts 无效） |
| 工作量 | 助手新增 HTTPS 监听 + 证书管理 + SSE 透传；验收要覆盖流式对话 |

**在动 B 之前必须先做一件事**：抓一次发消息瞬间的新建连接，把真实出站域名/IP 锁死。
否则 hosts 写了错域名，白忙一轮。

---

## 5. 代码现状

### 5.1 配置层（`src-tauri/src/product_patch.rs`）

- `patch_file` 升级为**四层入口全钉**：`endpoint`、`officialEndpoints`（收成单元素）、
  `stagingEndpoint`、`productFeatures` 两个引擎键。
- 备份升级为逐字段快照 `BackupEntry`（`endpoint` / `official_endpoints` /
  `staging_endpoint` / `engine`），旧格式备份兼容读入。
- 回滚规则：`restore` 逐字段判断，只还「当前值仍是我的痕迹」的字段；
  某字段原值不可知（当前只剩回环地址且无备份记录）时**宁可不钉**。
- 官方 config.fetch 刷新后，备份原值跟进到最新官方值（卸载还原的是官方现状，不是失效老地址）。
- 镜像 env 层：`ACC_PRODUCT_CONFIG_PATH` + `ACC_PRODUCT_CONFIG_V3` 成对安装 / 成对清除。

### 5.2 客户端层（`src-tauri/src/client_patch.rs`，确定性命中）

- 只改 `resolveModelBaseURL` 函数体两处锚点，把官方主机的 baseURL 换成反代地址；
  两处锚点各自必须恰好命中一次，否则一字不写（不兼容如实报错）。
- 原件备份落在目标同目录（`<chunk>.wb-orig`），官方升级换目录时随目录一起消失。
- **生命周期（原先缺的那一块，本次补齐）**：
  - 心跳（5s）按「版本目录 + 文件 mtime/size」检查，客户端升级 / 自修复换掉文件后自动重打；
  - 关闭接管、监听失败、网络急救、进程退出都会**还原 chunk**（备份驱动，未打补丁的版本
    一次 read_dir 就结束）；
  - `wait_for_takeover` 同时等「端点就绪」和「客户端层按本端口落定」，换端口时不会
    在补丁就位前重启客户端；
  - **顺序约束**：监督线程里客户端层排在配置层扫描 / 镜像 `setx` 之前。后两者实测
    要 8 秒上下（1300+ 缓存文件 + 两次 `setx`），排前面会把开关的等待窗口吃满，
    表现为「日志显示已接管、界面却报失败并回滚」（2026-12-07 19:32 实测）；
  - 事件流新增 `patch` 条目：接管了哪个版本、或版本不兼容的原因。

### 5.3 Windows 进程控制（本次补齐）

`commands.rs` 的退出 / 重开 WorkBuddy 原先只有 macOS 实现（`pgrep` / `kill` /
`osascript` / `open`），Windows 上 `was_running` 恒为 `false` —— 关闭接管时客户端
不会被重启，**已加载的补丁继续在内存里生效**，表现为「关了开关还一直连接失败」。
现补：

- 探活：`tasklist` 按映像名 `WorkBuddy-app.exe`；
- 退出：`taskkill /F /IM`（不加 `/t`，Chromium helper 收不到关闭消息会卡超时，
  与 trae 的实测定论一致），并收割命令行带 `app.asar.unpacked\cli\` 的 `node.exe`；
- 重开：`%LOCALAPPDATA%\Programs\WorkBuddy\WorkBuddy.exe`，只 spawn 不 wait；
- 辅助进程一律 `CREATE_NO_WINDOW`，不闪黑框。

### 5.4 状态

版本号 **0.1.78**（随客户端层一起发布）。`cargo test --offline --lib` → **346 passed / 0 failed**
（含 client_patch 12 条）。配置层接管对「对话走反代」无效（见第 1 节），保留它是
为了让 `endpoint` 类企业配置与官方意图一致；真正让对话进 8787 的是客户端层。

