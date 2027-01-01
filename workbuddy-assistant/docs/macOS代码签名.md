# macOS 代码签名（WorkBuddyAssistant）

## 为什么必须有固定签名身份

「智能接管」要修改 **WorkBuddy.app** 的包，受 macOS「App 管理」（TCC）管辖。
TCC 把授权记在**代码身份**上（designated requirement, DR），而不是应用名：

| 签名状态 | DR | 自动更新 / 重新构建后 |
|---|---|---|
| 未签名 / ad-hoc | `cdhash H"…"`（只认这份二进制） | **失配** → 授权作废，界面回到「未授权」 |
| 固定证书 | `identifier "…" and certificate root/leaf = H"…"` | **仍然匹配** → 授权保持 |

**症状**：在系统设置里明明开过「App 管理」开关，某次自动更新之后又变回没授权
（2027-01-01 踩到：0.1.94 的 CI 产物没签名，覆盖了本机手工签好的包）。

## 当前配置（本机已配好）

- 签名身份：`WorkBuddyAssistant Self-Signed`
- 签发 CA：**TraeWorkAssistant Local CA**（与 TraeAssistant 共用；TCC 的 DR 锚点
  是 `certificate root = H"F6EED361…"`，`identifier` 不同所以两个应用在 TCC 里各记各的）
- 凭据目录：`~/.workbuddy-signing/`（700，勿提交 git；`leaf.key` / `leaf.crt` / `leaf.p12`，
  CI 用的 `ci-cert-p12.b64` / `ci-cert-password.txt`）
- 本机导入：`security find-identity -v -p codesigning | grep WorkBuddyAssistant` 应能看到身份

`tauri.conf.json` 已写死身份，构建自动签：

```json
"bundle": {
  "macOS": {
    "signingIdentity": "WorkBuddyAssistant Self-Signed",
    "hardenedRuntime": false
  }
}
```

CI 侧：`release-workbuddy.yml` 的「导入 macOS 签名证书」步骤读
`MACOS_CERT_P12_WORKBUDDY` / `MACOS_CERT_PASSWORD_WORKBUDDY` 两个 secret，缺了直接失败。

## 验证

```bash
codesign -d -r- /Applications/WorkBuddyAssistant.app   # designated => identifier … and certificate …
codesign -dvv /Applications/WorkBuddyAssistant.app | grep Authority   # leaf + CA 两条
```

## 注意

- **不要重新生成 CA 或重签 leaf**：换证书 = 换身份 = 已授的「App 管理」权限全部作废，
  用户要重新授权一次。拷贝凭据目录即可跨机迁移（`~/.traework-signing/` 的 CA 是锚点）。
- 从未签名版本（0.1.94 及之前）升级到首个签名版本时，身份从 cdhash 变成证书
  → **需要重新授权一次**；之后自动更新不再丢授权。
- 应急：临时重签当前包可用 `~/.workbuddy-signing/resign-app.sh <新二进制>`（手工兜底，
  正常流程应走构建/CI，产物自带签名）。
