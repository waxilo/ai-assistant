#!/usr/bin/env bash
#
# 为 WorkBuddyAssistant 签发固定代码签名身份（共用 TraeWorkAssistant 的本地 CA）。
#
# 为什么需要它：macOS TCC 把「App 管理」权限记在**代码身份**（DR）上。
# 未签名 / ad-hoc 的包只剩易变的 cdhash —— 每次自动更新后授权即失效
# （用户看到「明明授权了，又变回未授权」）。固定证书后 DR 变成
# identifier + certificate root/leaf，更新不再重新要授权。
#
# ⚠️ 本目录的身份与 TraeAssistant / QoderAssistant **共用同一个根 CA**
# （~/.traework-signing），因此导入后立即可用、不需要任何新的信任授权。
# ⚠️ 已有 leaf 时脚本会拒绝执行：重新生成 = 换身份 = 已授权限全部作废。
#     确需重来才加 FORCE=1。
#
# 用法：
#   bash scripts/make-signing-cert.sh
#   FORCE=1 bash scripts/make-signing-cert.sh      # 仅在确定要换身份时
#
# 产物（默认 ~/.workbuddy-signing，权限 700，**勿提交 git**）：
#   leaf.crt / leaf.key    代码签名叶证书
#   leaf.p12               叶证书 + 私钥 + 根 CA（CI / 换机导入用）
#   ci-cert-p12.b64        → GitHub Secret `MACOS_CERT_P12_WORKBUDDY`
#   ci-cert-password.txt   → GitHub Secret `MACOS_CERT_PASSWORD_WORKBUDDY`

set -euo pipefail

CN_LEAF="${CN_LEAF:-WorkBuddyAssistant Self-Signed}"
DAYS="${DAYS:-3650}"
CA_DIR="${CA_DIR:-${HOME}/.traework-signing}"
OUT_DIR="${OUT_DIR:-${HOME}/.workbuddy-signing}"
KEYCHAIN="${KEYCHAIN:-${HOME}/Library/Keychains/login.keychain-db}"
FORCE="${FORCE:-0}"
WORK="$(mktemp -d)"
trap 'rm -rf "${WORK}"' EXIT
cd "${WORK}"

if [ -f "${OUT_DIR}/leaf.crt" ] && [ "${FORCE}" != "1" ]; then
  echo "✗ ${OUT_DIR}/leaf.crt 已存在 —— 重新生成 = 换签名身份，已授权限会全部作废。"
  echo "  如确需重来：FORCE=1 bash $0"
  exit 1
fi
for f in ca.crt ca.key; do
  [ -f "${CA_DIR}/${f}" ] || { echo "✗ ${CA_DIR} 里缺 ${f}（共用 CA 锚点）"; exit 1; }
done
cp "${CA_DIR}/ca.crt" "${CA_DIR}/ca.key" .
CN_CA="$(openssl x509 -in ca.crt -noout -subject | sed 's/.*CN *= *//; s/,.*//')"

echo "==> 共用 CA：${CN_CA}（${CA_DIR}）"
echo "==> 签发叶证书：${CN_LEAF}"
openssl req -newkey rsa:2048 -nodes -sha256 \
  -keyout leaf.key -out leaf.csr \
  -subj "/CN=${CN_LEAF}/O=WorkBuddyAssistant"

cat > leaf.ext <<'EOF'
basicConstraints=critical,CA:FALSE
keyUsage=critical,digitalSignature
extendedKeyUsage=critical,codeSigning
EOF

openssl x509 -req -in leaf.csr -CA ca.crt -CAkey ca.key -CAcreateserial \
  -out leaf.crt -days "${DAYS}" -sha256 -extfile leaf.ext

echo "==> 导入登录钥匙串"
if security find-identity -p codesigning "${KEYCHAIN}" 2>/dev/null | grep -qF "${CN_LEAF}"; then
  echo "    清掉同名旧身份"
  security delete-identity -c "${CN_LEAF}" "${KEYCHAIN}" >/dev/null 2>&1 || true
fi
import_item() {
  local file="$1"; shift
  local out
  if out="$(security import "${file}" -k "${KEYCHAIN}" "$@" 2>&1)"; then
    return 0
  fi
  case "${out}" in
    *"already exists"*) echo "    已存在，跳过：$(basename "${file}")" ;;
    *) echo "✗ 导入 $(basename "${file}") 失败：${out}" >&2; return 1 ;;
  esac
}
import_item ca.crt -T /usr/bin/codesign -T /usr/bin/security
import_item leaf.key -T /usr/bin/codesign -T /usr/bin/security -A -P ''
import_item leaf.crt -T /usr/bin/codesign -T /usr/bin/security
# 共用 CA 时信任根沿用已有设置，无需重新授权。

echo "==> 导出 CI 凭据"
mkdir -p "${OUT_DIR}"
PASS="$(openssl rand -hex 20)"; PASS="${PASS:0:28}"
openssl pkcs12 -export -out leaf.p12 -inkey leaf.key -in leaf.crt \
  -certfile ca.crt -passout "pass:${PASS}"
cp leaf.crt leaf.key leaf.p12 "${OUT_DIR}/"
rm -f "${OUT_DIR}/ca.key"   # 锚点私钥只留在 CA_DIR，本目录不留副本
openssl base64 -A -in leaf.p12 > "${OUT_DIR}/ci-cert-p12.b64"
printf '%s' "${PASS}" > "${OUT_DIR}/ci-cert-password.txt"
chmod 700 "${OUT_DIR}"
chmod 600 "${OUT_DIR}"/*

echo
if security find-identity -v -p codesigning "${KEYCHAIN}" | grep -F "${CN_LEAF}"; then
  echo "✓ 签名身份已就绪：${CN_LEAF}"
else
  echo "✗ 身份不可用（多半是 CA 未被信任）—— 检查 CA_DIR 是否已信任"
  exit 1
fi
echo
echo "接下来："
echo "  1) GitHub Secrets："
echo "       MACOS_CERT_P12_WORKBUDDY      ← ${OUT_DIR}/ci-cert-p12.b64"
echo "       MACOS_CERT_PASSWORD_WORKBUDDY ← ${OUT_DIR}/ci-cert-password.txt"
echo "  2) tauri.conf.json 已写死 signingIdentity，构建自动签。"
echo
echo "换机器：把 ${OUT_DIR} 与 ${CA_DIR} 都拷过去重导，**不要**重新生成（换身份）。"
