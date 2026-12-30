/**
 * cred-broker —— 跨机器共用同一批账号凭证的「池 + 闸」。
 *
 * ## 为什么要有它
 *
 * 官方续签是**单链轮换**：续签会返回一个新的 refresh token，服务端按账号只认最新那一条。
 * 多台机器各持同一份 RT 的副本时，谁先续签谁赢，其余副本连旧 AT 一起被踢；而「已用过的
 * refresh token 再次出现」还会被判成凭证泄露，把整条链作废。
 *
 * 所以问题不是「怎么同步凭证」，而是**怎么保证同一时刻只有一台机器在续签**。
 * 这里提供的就是那把闸，加上「一整池凭证」的存放处。
 *
 * ## 粒度是「一整池」，不是「一个账号」
 *
 * 服务端颁发一个 uuid 代表一池；复制到别的机器绑定，那一池账号就全部并进本地。
 * ⚠️ 按账号分粒度是错的：两台机器可以各自拿着不同账号的闸、同时提交同一批账号，
 * 于是出现「一半新一半旧」这种**谁也没签错**的错状态。一池一把闸就堵死了这条路。
 *
 * ## 三步握手（缺一步就退化成「两边同时续签」）
 *
 *   GET  /v1/pool/:uuid         取件 —— 拿到这一池的最新凭证
 *   POST /v1/pool/:uuid/lease   抢闸 —— 抢到的人**同时拿到那一刻的池内容**（别自己再 GET）
 *   PUT  /v1/pool/:uuid         提交 —— CAS 整池写回，版本 +1
 *   POST /v1/pool/:uuid/abort   失败 —— 释放闸 + 记一段冷却
 *
 * 抢到闸时响应里带着 `items`，**客户端必须用它去签**：本地那份 refresh token 可能早就被
 * 别的机器换掉了，再自己 GET 一次读到的是同一份，只会多一次往返、多一个出错的机会。
 *
 * ## 闸之上再加一道「续签设备」
 *
 * 闸只保证同一时刻**只有一台机器在写**，不保证「每台机器都别去碰云端账号」。多台机器
 * 各自挑不同时间抢闸续签，仍然会轮换同一条链，只是把冲突从并发变成了串行 —— 一样会
 * 把上一台机器手里的 refresh token 作废。所以一池再记**一个** `renewer`（客户端类型 +
 * 机器唯一标识的组合 id）：只有它续签云端账号，其余机器只同步不续签。
 *
 *   GET  /v1/pool/:uuid/renewer          读当前续签设备
 *   PUT  /v1/pool/:uuid/renewer          认领（空着或本来就是自己才成功）
 *   POST /v1/pool/:uuid/renewer/release  旧设备主动清空（只有它本人能清）
 *
 * 换设备必须走「旧设备先清空 → 新设备再认领」两步：服务端不做自动接管，否则一台
 * 忘关的旧机器会在新机器续签后悄悄把身份抢回去，又变回两台同时续签。
 * 旧设备清空后的 10 秒宽限与回落是客户端的事（见 broker.rs），服务端只存状态。
 *
 * ## 没有任何鉴权，uuid 就是凭据
 *
 * 知道 uuid 等于有全部权限（能读整池的 token）。这是刻意的：加一层 key 只会制造
 * 「探活显示连接正常、到续签那一刻才 403」这种延迟暴露的坑，而它挡不住真拿到 uuid 的人。
 *
 * ## 原子性靠 SQL，不靠「先查再写」
 *
 * 准入判据只有 `UPDATE … WHERE lease_until <= ? AND retry_after <= ?` 的 `changes === 1`；
 * 提交是 `version = version + 1 WHERE version = ? AND lease_owner = ?`。
 * **不许写成「先 SELECT 判断、再 UPDATE」** —— 那中间就是双死窗口。
 */

export const DEFAULT_LEASE_MS = 180_000;
export const DEFAULT_FAIL_COOLDOWN_MS = 300_000;
/** 一池最多塞多少条账号：既是防呆，也是防「一次请求写进太多行」 */
export const MAX_ITEMS = 200;
/** 条目 key 的长度上限，与 `pool_items.item_key VARCHAR(512)` 一致。
 *  超长在这里就被拒（400），不留给 MySQL 在提交那一刻报 1406 —— 那会是一条 500，
 *  而客户端会把 5xx 当成「管家不可达」，看起来像网络问题。 */
export const MAX_KEY_LEN = 512;
/** uuid 形态校验：只用于挡住明显不是 uuid 的路径，不解释它从哪来 */
export const UUID_RE =
  /^[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}$/;

// ── 小工具 ────────────────────────────────────────────────────────────────

export function json(data, status = 200) {
  return new Response(JSON.stringify(data), {
    status,
    headers: { "content-type": "application/json; charset=utf-8" },
  });
}

export function asInt(v, fallback) {
  const n = Number(v);
  return Number.isFinite(n) && n > 0 ? Math.trunc(n) : fallback;
}

/** 取干净的字符串（空串与纯空白一律归零） */
function str(v) {
  return typeof v === "string" ? v.trim() : "";
}

/** 取毫秒时间戳；非有限数一律 null（**不写 0**：0 会被读成 1970 年，是比 null 更坏的数据） */
function ms(v) {
  const n = Number(v);
  return Number.isFinite(n) && n > 0 ? Math.trunc(n) : null;
}

/** 续签设备标识的长度上限。与 `pools.renewer VARCHAR(255)` 一致。 */
export const MAX_RENEWER_LEN = 255;

/**
 * 规范化「续签设备」标识。
 *
 * 服务端**不解释**它（客户端类型 + 机器标识怎么拼是客户端的事），只保证：
 * 空串 / 非字符串 → null（= 没有设备认领）；超长 → 抛错（**不截断** ——
 * 截断会让两台机器的 id 在库里撞成同一个，而界面上看不出来）。
 */
export function normalizeRenewer(v) {
  if (v === null || v === undefined) return null;
  if (typeof v !== "string") throw new TypeError("renewer must be a string");
  const s = v.trim();
  if (!s) return null;
  if (s.length > MAX_RENEWER_LEN) throw new RangeError(`renewer too long (max ${MAX_RENEWER_LEN})`);
  return s;
}

function renewerOfBody(body) {
  try {
    return { ok: true, value: normalizeRenewer(body?.renewer) };
  } catch {
    return { ok: false };
  }
}

/** 条目 key 超长直接 400：让它在这里红，而不是在 INSERT 那一刻变成 500（见 MAX_KEY_LEN）。 */
function keysFit(items) {
  return items.every((i) => i.key.length <= MAX_KEY_LEN);
}

/** 条件更新上报的匹配行数：只有它等于 1 才算「这一条语句真的改到了那一行」。
 *  D1 给的是 `meta.changes`；MySQL 侧由 src/db.js 开 FOUND_ROWS 保持同一形态。 */
function changes(res) {
  return Number(res?.meta?.changes ?? res?.changes ?? 0);
}

async function readJson(request) {
  try {
    const body = await request.json();
    return body && typeof body === "object" ? body : null;
  } catch {
    return null;
  }
}

/** 谁在操作：机器标识只是审计用，不参与任何判断 */
function actorOf(request, body) {
  const h = request.headers.get("x-cred-actor");
  return str(h) || str(body?.actor) || "unknown";
}

// ── 条目 ──────────────────────────────────────────────────────────────────

/** 两套部署的落盘标识。**就是持久化格式，不能改名**（改名 = 老条目全变「区域未知」） */
const REGIONS = new Set(["global", "cn"]);

/**
 * 这一条属于哪套部署。
 *
 * 顺序 = 显式 `region` 字段 → **key 的 `xx:` 前缀** → 国际版。
 * 前缀优先于字段，是因为字段有过一段「服务端根本没存」的历史（见下面的注记）：
 * 那时写进池里的 `region` 早已丢失，唯一还活着的区域信息就只剩 key 前缀。
 * 两个都没有（两套部署出现之前的裸 key）只能是国际版 —— 那时也只有国际版。
 */
export function regionOf(raw, key) {
  const explicit = str(raw?.region).toLowerCase();
  if (REGIONS.has(explicit)) return explicit;
  const prefix = str(key).split(":", 1)[0].toLowerCase();
  return REGIONS.has(prefix) ? prefix : "global";
}

/**
 * 规范化一条账号凭证。
 *
 * **两个 token 都为空时整条丢弃**：一个只剩昵称、没有凭证的条目搬过去毫无意义，
 * 却会让「这一池有多少条」这个数字失真。
 *
 * `key` 是跨机身份锚点，选取顺序 = 显式 key → 手机号 → 昵称 → 本地 id。
 * 客户端的合并是**并集**，全靠这个 key 认人；本地独有的账号一条都不会被删。
 *
 * ⚠️ **`region` 必须原样往返回去**（2026-09-19 修）。这一条函数曾经把它丢掉，
 * 于是云端从不存区域，客户端拿回任何条目都落成「国际版」—— 同一条国内版凭证
 * 只要在池里被当成新账号收养一次，就会在界面上凭空多出一个「国际版」的重复账号，
 * 且因为区域不同，之后再怎么导入都不会与真身合并。区域与 key 是**两个独立字段**：
 * key 里的前缀只是历史包袱，不能当作区域本身（老条目靠它回填）。
 *
 * `email` 同理**必须透传**，但它和 `region` 的地位不同：它是**展示用的身份标识**
 * （国际版首选邮箱、国内版首选手机号），**不进 key、不参与认人**。客户端把它一路带着，
 * 别的机器收养这条账号时就不必再打一次 `/api/v1/userinfo` 才显示得出来邮箱。
 * 老条目没有这个字段 → 空串，客户端按「缺这个字段」处理。
 */
export function normalizeItem(raw) {
  if (!raw || typeof raw !== "object") return null;
  const access = str(raw.access_token);
  const refresh = str(raw.refresh_token);
  if (!access && !refresh) return null;
  const phone = str(raw.phone);
  const email = str(raw.email);
  const name = str(raw.name);
  const localId = str(raw.local_id);
  const key = str(raw.key) || phone || name || localId;
  if (!key) return null;
  const privateKey = str(raw.private_key_pem);
  // 设备密钥包：没有私钥时四个字段一起清空，避免出现「钥匙配错 device_id」的半截组合。
  const hasDeviceKey = privateKey !== "";
  return {
    region: regionOf(raw, key),
    key,
    name,
    phone,
    email,
    access_token: access,
    refresh_token: refresh,
    expires_at: ms(raw.expires_at),
    rt_expires_at: ms(raw.rt_expires_at),
    updated_at: ms(raw.updated_at),
    // 云端 token 被任一客户端用出 401 后的判死时刻。老条目 / 正常条目为 null。
    invalidated_at: ms(raw.invalidated_at),
    device_id: hasDeviceKey ? str(raw.device_id) : "",
    machine_id: hasDeviceKey ? str(raw.machine_id) : "",
    public_key_pem: hasDeviceKey ? str(raw.public_key_pem) : "",
    private_key_pem: privateKey,
  };
}

/** 整池规范化：按 key 去重（后到的覆盖先到的），并截断到 MAX_ITEMS */
export function normalizeItems(list) {
  if (!Array.isArray(list)) return [];
  const byKey = new Map();
  for (const raw of list) {
    const item = normalizeItem(raw);
    if (item) byKey.set(item.key, item);
  }
  return [...byKey.values()].slice(0, MAX_ITEMS);
}

/**
 * 显式复活列表（`PUT` 的 `revive` 字段）：只有这里点名的 key 才允许翻开墓碑。
 *
 * 2026-11-27 之前，提交里出现的 key 一律复活 —— 于是任何一台**还留着旧副本**的机器
 * （未升级、或同机另一个 app）每轮同步都把别处删掉的账号重新带回池里，删除等于没发生。
 * 现在墓碑是粘的：不点名就不复活；客户端只在「用户点了恢复 / 重新登录」时点名。
 *
 * 非数组 = 没带这个字段（老客户端）→ 空；超长 key 抛错，路由层转 400。
 */
export function normalizeRevive(list) {
  if (!Array.isArray(list)) return [];
  const out = new Set();
  for (const raw of list) {
    const key = str(raw);
    if (!key) continue;
    if (key.length > MAX_KEY_LEN) throw new RangeError(`revive key too long (max ${MAX_KEY_LEN})`);
    out.add(key);
  }
  return [...out];
}

/**
 * 池条目的列清单（读写共用一份，避免两处字段顺序漂移）。
 *
 * `deleted_at` **在出口带上**：墓碑要发给客户端，客户端据此移除本地那份云端账号。
 * 入口（提交）**不看**它 —— 客户端不传墓碑，删除用「本轮没出现」表达。
 */
const ITEM_COLUMNS =
  "item_key, region, name, phone, email, access_token, refresh_token, expires_at, rt_expires_at, updated_at, invalidated_at, device_id, machine_id, public_key_pem, private_key_pem, deleted_at";

/** 库行 → 接口条目（字段名与 normalizeItem 的输出一致，客户端一套结构吃两种来源） */
function itemFromRow(row) {
  const num = (v) => (v === null || v === undefined ? null : Number(v));
  return {
    region: row.region,
    key: row.item_key,
    name: row.name ?? "",
    phone: row.phone ?? "",
    email: row.email ?? "",
    access_token: row.access_token ?? "",
    refresh_token: row.refresh_token ?? "",
    expires_at: num(row.expires_at),
    rt_expires_at: num(row.rt_expires_at),
    updated_at: num(row.updated_at),
    invalidated_at: num(row.invalidated_at),
    device_id: row.device_id ?? "",
    machine_id: row.machine_id ?? "",
    public_key_pem: row.public_key_pem ?? "",
    private_key_pem: row.private_key_pem ?? "",
    deleted_at: num(row.deleted_at),
  };
}

/**
 * 读一池的全部条目，并按 `deleted_at` 分成两组：
 *   * `items` —— 活条目（deleted_at IS NULL），就是这一池现在的账号；
 *   * `deleted` —— 墓碑（deleted_at 非 NULL），**也要发给客户端**：
 *     别的机器拿它去移除本地那份「云端已删」的账号。条目内容（含 token）保留原样，
 *     客户端靠它与本机账号做匹配（key / JWT sub / RT）。
 *
 * 按 key 排序只是让输出稳定（同一个池两次读的顺序一致，便于排障）；
 * 客户端按 key 认人，不依赖顺序。
 */
async function readPoolItems(db, uuid) {
  const { results } = await db
    .prepare(`SELECT ${ITEM_COLUMNS} FROM pool_items WHERE pool_uuid = ? ORDER BY item_key`)
    .bind(uuid)
    .all();
  const items = [];
  const deleted = [];
  for (const row of results) {
    const item = itemFromRow(row);
    (item.deleted_at === null ? items : deleted).push(item);
  }
  return { items, deleted };
}

/**
 * 把条目写进 pool_items（多行一条 INSERT，冲突时按 key 更新并**复活**）。
 *
 * `revive = false` 只给老 payload 迁移用：迁移是「把旧 JSON 摊成行」，不能拿旧 JSON
 * 覆盖可能已经写进来的新行，所以用 INSERT IGNORE。
 *
 * `deleted_at = NULL` 是复活语义。**能否走到这里由 `commitPool` 决定**：墓碑的 key
 * 只有出现在本轮 `revive` 里才会被传进来（见 [`normalizeRevive`]）。
 */
export async function insertItems(db, uuid, items, { revive = true } = {}) {
  if (!items.length) return;
  const tuples = items.map(() => "(?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)").join(", ");
  const params = [];
  for (const it of items) {
    params.push(
      uuid,
      it.key,
      it.region,
      it.name,
      it.phone,
      it.email,
      it.access_token,
      it.refresh_token,
      it.expires_at,
      it.rt_expires_at,
      it.updated_at,
      it.invalidated_at ?? null,
      it.device_id || null,
      it.machine_id || null,
      it.public_key_pem || null,
      it.private_key_pem || null,
      null // deleted_at：新写的行一律是活的
    );
  }
  if (!revive) {
    await db
      .prepare(`INSERT IGNORE INTO pool_items (pool_uuid, ${ITEM_COLUMNS}) VALUES ${tuples}`)
      .bind(...params)
      .run();
    return;
  }
  await db
    .prepare(
      `INSERT INTO pool_items (pool_uuid, ${ITEM_COLUMNS}) VALUES ${tuples} AS new ` +
        "ON DUPLICATE KEY UPDATE region = new.region, name = new.name, phone = new.phone, " +
        "email = new.email, access_token = new.access_token, refresh_token = new.refresh_token, " +
        "expires_at = new.expires_at, rt_expires_at = new.rt_expires_at, updated_at = new.updated_at, " +
        "invalidated_at = new.invalidated_at, device_id = new.device_id, " +
        "machine_id = new.machine_id, public_key_pem = new.public_key_pem, " +
        "private_key_pem = new.private_key_pem, deleted_at = NULL"
    )
    .bind(...params)
    .run();
}

/** 审计事件：纯旁路，**不参与任何判断**。写不进去也不该让请求失败 */
async function logEvent(db, uuid, kind, actor, note, at) {
  try {
    await db
      .prepare(
        "INSERT INTO pool_events (uuid, at, kind, actor, note) VALUES (?, ?, ?, ?, ?)"
      )
      .bind(uuid, at, kind, actor ?? null, note ?? null)
      .run();
  } catch {
    /* 审计失败不影响主流程 */
  }
}

// ── 业务 ──────────────────────────────────────────────────────────────────

/**
 * 新建一池：uuid 由服务端颁发（客户端不自己推导，否则两台机器会各造一个）。
 *
 * `renewer` 是建池那台机器的组合 id —— 上传者天然就是第一个续签设备。
 * 老客户端不带它 → NULL（谁都不续签云端账号，直到有人在界面上认领）。
 */
export async function createPool(db, rawItems, renewer, actor, at) {
  const items = normalizeItems(rawItems);
  const uuid = crypto.randomUUID();
  // 池行与条目行必须一起落：只写进池行的池会是一个「永远空着」的池，
  // 而客户端那边看起来就是「刚上传的账号全丢了」。
  await db.transaction(async (tx) => {
    await tx
      .prepare(
        "INSERT INTO pools (uuid, renewer, version, lease_owner, lease_until, retry_after, created_at, updated_at) " +
          "VALUES (?, ?, 0, NULL, 0, 0, ?, ?)"
      )
      .bind(uuid, renewer, at, at)
      .run();
    await insertItems(tx, uuid, items);
  });
  await logEvent(
    db,
    uuid,
    "created",
    actor,
    `${items.length} 项${renewer ? `｜续签设备 ${renewer}` : ""}`,
    at
  );
  return { uuid, version: 0, count: items.length, renewer: renewer ?? null };
}

/** 取件：只读，不动闸。条目**含墓碑**（deleted_at 非 NULL），由客户端负责剪枝。 */
export async function fetchPool(db, uuid, actor, at) {
  const row = await db
    .prepare("SELECT version, renewer FROM pools WHERE uuid = ?")
    .bind(uuid)
    .first();
  if (!row) return { kind: "gone" };
  const parts = await readPoolItems(db, uuid);
  await logEvent(db, uuid, "fetched", actor, null, at);
  return {
    kind: "ok",
    items: parts.items,
    deleted: parts.deleted,
    version: Number(row.version),
    renewer: row.renewer ?? null,
  };
}

/**
 * 抢闸：**唯一入口是那条带 WHERE 的 UPDATE**。
 *
 * 抢到的人同时拿到这一池的内容 —— 这是刻意的，见文件头「三步握手」。
 */
export async function leasePool(db, uuid, actor, at, leaseMs) {
  const until = at + leaseMs;
  const res = await db
    .prepare(
      "UPDATE pools SET lease_owner = ?, lease_until = ?, updated_at = ? " +
        "WHERE uuid = ? AND lease_until <= ? AND retry_after <= ?"
    )
    .bind(actor, until, at, uuid, at, at)
    .run();

  const row = await db
    .prepare(
      "SELECT version, renewer, lease_owner, lease_until, retry_after FROM pools WHERE uuid = ?"
    )
    .bind(uuid)
    .first();
  if (!row) return { kind: "gone" };

  if (changes(res) !== 1) {
    const retryAfter = Number(row.retry_after) || 0;
    await logEvent(
      db,
      uuid,
      "lease_denied",
      actor,
      retryAfter > at
        ? `冷却中，${Math.ceil((retryAfter - at) / 1000)}s 后可再试`
        : `闸在 ${row.lease_owner ?? "?"} 手里`,
      at
    );
    return {
      kind: "denied",
      retry_after: retryAfter,
      lease_owner: row.lease_owner ?? null,
      lease_until: Number(row.lease_until) || 0,
      // 被拒也要带上：客户端要靠它判断「本机该不该续云端账号」，与有没有抢到闸无关
      renewer: row.renewer ?? null,
    };
  }

  const parts = await readPoolItems(db, uuid);
  await logEvent(db, uuid, "leased", actor, `闸保持到 ${until}`, at);
  return {
    kind: "granted",
    items: parts.items,
    deleted: parts.deleted,
    version: Number(row.version),
    lease_until: until,
    renewer: row.renewer ?? null,
  };
}

// ── 续签设备 ──────────────────────────────────────────────────────────────

/** 读当前续签设备（不记审计：客户端的 10 秒回落会轮询它，记了会淹掉事件表） */
export async function fetchRenewer(db, uuid) {
  const row = await db.prepare("SELECT renewer FROM pools WHERE uuid = ?").bind(uuid).first();
  if (!row) return { kind: "gone" };
  return { kind: "ok", renewer: row.renewer ?? null };
}

/**
 * 认领续签设备 = **一条带条件的 UPDATE**。
 *
 * 条件 `renewer IS NULL OR renewer = ?` 是换设备的全部保护：
 * 旧设备没清空时，新设备认领不上（409）；这也是为什么服务端不提供「强制覆盖」。
 * 重复认领（本来就是自己）成功且幂等 —— 10 秒回落与手工点按都会重放这一步。
 */
export async function claimRenewer(db, uuid, renewer, actor, at) {
  const res = await db
    .prepare(
      "UPDATE pools SET renewer = ?, updated_at = ? " +
        "WHERE uuid = ? AND (renewer IS NULL OR renewer = ?)"
    )
    .bind(renewer, at, uuid, renewer)
    .run();

  const row = await db.prepare("SELECT renewer FROM pools WHERE uuid = ?").bind(uuid).first();
  if (!row) return { kind: "gone" };

  if (changes(res) === 1) {
    await logEvent(db, uuid, "renewer_claimed", actor, renewer, at);
    return { kind: "ok", renewer };
  }
  await logEvent(
    db,
    uuid,
    "renewer_denied",
    actor,
    `已被 ${row.renewer ?? "?"} 占用，认领 ${renewer} 被拒`,
    at
  );
  return { kind: "taken", renewer: row.renewer ?? null };
}

/**
 * 清空续签设备。**只有当前那台能清**（`AND renewer = ?`）。
 *
 * 清空后池里没有任何续签设备：云端账号暂停续签，客户端 10 秒内没有新设备认领就
 * 自动把自己写回去。重复清空（已经是 NULL）成功，让重试是安全的。
 */
export async function releaseRenewer(db, uuid, renewer, actor, at) {
  const res = await db
    .prepare(
      "UPDATE pools SET renewer = NULL, updated_at = ? WHERE uuid = ? AND renewer = ?"
    )
    .bind(at, uuid, renewer)
    .run();

  const row = await db.prepare("SELECT renewer FROM pools WHERE uuid = ?").bind(uuid).first();
  if (!row) return { kind: "gone" };
  const current = row.renewer ?? null;

  if (changes(res) === 1 || current === null) {
    await logEvent(db, uuid, "renewer_released", actor, renewer, at);
    return { kind: "ok", renewer: null };
  }
  await logEvent(
    db,
    uuid,
    "renewer_release_denied",
    actor,
    `当前是 ${current ?? "?"}，${renewer} 无权清空`,
    at
  );
  return { kind: "not_renewer", renewer: current };
}

/**
 * 手机号同身份：完全相等，或一边是**打码**号码（`176****5984`）、另一边是完整号码
 * 且所有非星号位一致。客户端会把手机号打码（展示层产物），同一个账号在 A 机器上是
 * 完整号码、在 B 机器上是打码 —— 只按字符串比会把同一人拆成两个 key。
 * 两个都是完整号码时必须严格相等：数字不同就是不同账号，不做任何模糊。
 */
export function samePhoneIdentity(x, y) {
  const a = str(x);
  const b = str(y);
  if (!a || !b) return false;
  if (a === b) return true;
  if (a.length !== b.length) return false;
  if (!a.includes("*") && !b.includes("*")) return false;
  for (let i = 0; i < a.length; i++) {
    if (a[i] !== b[i] && a[i] !== "*" && b[i] !== "*") return false;
  }
  return true;
}

/**
 * 同身份聚合（2026-11-27）：把「key 不同、手机号同身份」的提交**并进对应墓碑的 key**。
 *
 * 背景：「删掉后重新登录」的那台机器往往只有**打码**手机号 —— 提交的 key 是
 * `176****5984`，而墓碑的 key 是完整号码 `17674785984`。不聚合的话，池里会多出一条
 * 打码 key 的活行、原墓碑还留在已删除里，同一个账号在「有效账号」和「已删除」里
 * 同时出现。聚合后提交挂到墓碑的 key 上（一并复活），完整号码 / 昵称不被打码的盖掉。
 *
 * key 已经是墓碑 key 的条目不经过这里：它们由 revive 点名走原路。两个条目聚到同一块
 * 墓碑时先到的赢（normalizeItems 已按 key 去重，这种情况只出现在同一提交里带了
 * 两个不同 key 的同身份条目）。
 */
function aggregateOntoTombs(keep, tombs) {
  const taken = new Set();
  const seen = new Set();
  const out = [];
  for (const item of keep) {
    if (seen.has(item.key)) continue;
    const tomb =
      item.phone &&
      tombs.find(
        (t) => t.key !== item.key && !taken.has(t.key) && samePhoneIdentity(item.phone, t.phone)
      );
    if (tomb) {
      taken.add(tomb.key);
      const merged = { ...item, key: tomb.key };
      if (item.phone.includes("*") && !tomb.phone.includes("*")) merged.phone = tomb.phone;
      if (item.name.includes("*") && !tomb.name.includes("*")) merged.name = tomb.name;
      out.push(merged);
    } else {
      out.push(item);
    }
    seen.add(out[out.length - 1].key);
  }
  return out;
}

/**
 * 聚合遗留墓碑：与**活条目**同身份的墓碑已失去存在意义 —— 账号活着，恢复它只会
 * 造出重复账号。硬删并记审计。同 key 不可能同时是活条目和墓碑（主键约束），
 * 所以这里命中的全是「换了 key 的同一账号」。
 */
async function aggregateStaleTombs(db, uuid, actor, at) {
  const live = await db
    .prepare("SELECT item_key, phone FROM pool_items WHERE pool_uuid = ? AND deleted_at IS NULL")
    .bind(uuid)
    .all();
  if (!live.results.length) return 0;
  const tombs = await db
    .prepare("SELECT item_key, phone FROM pool_items WHERE pool_uuid = ? AND deleted_at IS NOT NULL")
    .bind(uuid)
    .all();
  const victims = tombs.results
    .filter((t) =>
      live.results.some((l) => l.item_key !== t.item_key && samePhoneIdentity(l.phone, t.phone))
    )
    .map((t) => t.item_key);
  if (!victims.length) return 0;
  await db
    .prepare(
      `DELETE FROM pool_items WHERE pool_uuid = ? AND item_key IN (${victims.map(() => "?").join(", ")})`
    )
    .bind(uuid, ...victims)
    .run();
  await logEvent(db, uuid, "aggregated", actor, `墓碑与活条目同身份，移除：${victims.join("、")}`, at);
  return victims.length;
}

/** 这张条目的凭证身份：access_token 优先，空时退回 refresh_token。 */
function credentialId(item) {
  const at = str(item.access_token);
  if (at) return `at:${at}`;
  const rt = str(item.refresh_token);
  return rt ? `rt:${rt}` : "";
}

/**
 * 提交前与库里旧行对账判死标记（`invalidated_at`）。旧行包含墓碑，按 key 对齐。
 *
 * 客户端看到 401 后会把 token 标死并上报；这里保证整池提交不会把结论弄丢，也允许
 * 重新登录后的新票救场：
 * 1. 旧行已判死 + 提交的是**同一张票** ⇒ 保留原判死时间（写 null 也不能洗白）；
 * 2. 旧行已判死 + 提交的是**不同的票** ⇒ 允许覆盖整条，以提交的标记为准（活票为 null）；
 * 3. 旧行是活票 + 提交的是一张死票且凭证不同 ⇒ 拒绝用死票顶掉活票，保留旧活行。
 */
function reconcileInvalidation(items, existingByKey) {
  return items.map((item) => {
    const old = existingByKey.get(item.key);
    if (!old) return item;
    const oldId = credentialId(old);
    const same = oldId !== "" && oldId === credentialId(item);
    if (old.invalidated_at != null) {
      return same ? { ...item, invalidated_at: old.invalidated_at } : item;
    }
    if (old.deleted_at === null && !same && item.invalidated_at != null) {
      return { ...old, deleted_at: null };
    }
    return item;
  });
}

/** 读 JWT 载荷（非 JWT / 解析失败一律 null，不影响其它客户端类型）。 */
function jwtPayload(token) {
  const part = str(token).split(".")[1];
  if (!part) return null;
  try {
    return JSON.parse(Buffer.from(part, "base64url").toString("utf8"));
  } catch {
    return null;
  }
}

function tokenIat(token) {
  const v = Number(jwtPayload(token)?.iat);
  return Number.isFinite(v) && v > 0 ? v : null;
}

function tokenSub(token) {
  const s = jwtPayload(token)?.sub;
  return typeof s === "string" && s.trim() ? s.trim() : "";
}

/**
 * 同身份归并到已有活行的 key（2026-12-30）：
 * 客户端的 key 可能是打码手机号（`173****6803`），库里活行是完整手机号（`17382176803`），
 * 或者反过来。不归并的话同一账号会在池里留下两个 key、互相漏项标删，墓碑/聚合反复抖动。
 * 判据：JWT `sub` 相同（精确锚点），或手机号同身份且至少一侧带 `*`（打码兜底）。
 * 两个完整手机号不同绝不归并（可能是改号，各自独立）。
 */
function sameLiveIdentity(item, old) {
  if (item.key === old.key) return true;
  const si = tokenSub(item.access_token);
  const so = tokenSub(old.access_token);
  if (si && so) return si === so;
  const pi = str(item.phone);
  const po = str(old.phone);
  return (
    Boolean(pi && po && (pi.includes("*") || po.includes("*"))) &&
    samePhoneIdentity(pi, po)
  );
}

/** 把提交条目归并到同身份的已有活行上（保留活行 key，手机号/昵称取更完整的那份），并按 key 去重。 */
export function aggregateOntoLive(items, liveRows) {
  const byKey = new Map();
  for (const raw of items) {
    let item = raw;
    const old = liveRows.find((row) => row.key !== raw.key && sameLiveIdentity(raw, row));
    // 完整 key 不往打码 key 上并：保留完整 key，打码旧行作为漏项墓碑由 aggregateStaleTombs 收走。
    const adoptOldKey = old && (raw.key.includes("*") || !old.key.includes("*"));
    if (old) {
      const merged = { ...item, key: adoptOldKey ? old.key : raw.key };
      if (str(merged.phone).includes("*") && str(old.phone) && !str(old.phone).includes("*")) {
        merged.phone = str(old.phone);
      }
      if (str(merged.name).includes("*") && str(old.name) && !str(old.name).includes("*")) {
        merged.name = str(old.name);
      }
      item = merged;
    }
    byKey.set(item.key, item);
  }
  return [...byKey.values()];
}

/**
 * 活票 token 只前进、不回滚（2026-12-30）：
 * 池里活行未被 401 判死时，提交另一张 `iat` **更早**的旧票一律拒绝覆盖它的
 * `access_token / refresh_token / expires_at / rt_expires_at`（元数据字段照常合并）。
 *
 * 为什么放在服务端：旧客户端（或没升级的机器）曾按「本地登录优先」无条件把自己的旧票
 * PUT 回池里，把别的机器刚续出来的新链盖掉；被顶掉的旧 AT 在官方网关立刻 401、旧 RT 再签
 * 还会触发凭证重放保护吊销整条会话。在服务端按 JWT `iat` 单向收敛后，任何版本的客户端
 * 都不能把一条活着的链倒退回去。
 * 判死行的救场不在此限制（交给 `reconcileInvalidation`：不同 token 的活票可覆盖死行）。
 */
export function reconcileTokenFreshness(items, existingByKey, liveRows) {
  return items.map((item) => {
    const oldByKey = existingByKey.get(item.key);
    const old =
      oldByKey && oldByKey.deleted_at === null
        ? oldByKey
        : liveRows.find((row) => row.key !== item.key && sameLiveIdentity(item, row));
    if (!old || old.deleted_at !== null || old.invalidated_at != null) return item;
    if (str(item.access_token) === str(old.access_token)) return item;
    const itemIat = tokenIat(item.access_token);
    const oldIat = tokenIat(old.access_token);
    if (itemIat !== null && oldIat !== null && itemIat < oldIat) {
      return {
        ...item,
        access_token: old.access_token,
        refresh_token: old.refresh_token,
        expires_at: old.expires_at,
        rt_expires_at: old.rt_expires_at,
        invalidated_at: old.invalidated_at,
      };
    }
    return item;
  });
}

/**
 * 设备私钥对账：**提交没带私钥时，继承库里该 key 已有的非空私钥**。
 *
 * 为什么必须有这一步：老版本客户端（或只回写 token 的流程）提交整池时根本不传私钥字段，
 * 若直接整行覆盖，它们每半小时同步一次就会把别处刚上传的私钥洗成空。而同一链的续签轮换
 * 只换 token、不换设备密钥，所以「没带私钥」的正确语义是「沿用上次的」，而不是「清空」。
 */
export function reconcileDeviceKeys(items, existingByKey) {
  return items.map((item) => {
    if (item.private_key_pem) return item;
    const old = existingByKey.get(item.key);
    if (!old || !old.private_key_pem) return item;
    return {
      ...item,
      device_id: old.device_id,
      machine_id: old.machine_id,
      public_key_pem: old.public_key_pem,
      private_key_pem: old.private_key_pem,
    };
  });
}

/**
 * 提交整池（CAS）：版本 +1、归还闸、用本轮条目重写池内容。
 *
 * 三条语句一个事务：
 *   1. CAS 改 pools（`version = ? AND lease_owner = ?`）—— 判据仍然是 `changes === 1`
 *   2. 把**还活着的**条目整片标删（deleted_at = now）
 *   3. 把本轮带来的条目 upsert 进来并复活（deleted_at = NULL）
 *
 * 第 2 步就是「逻辑删除」的全部入口：提交是整池替换，本轮没出现的 key 就是被删掉的。
 * 不删除墓碑行 —— 墓碑要随 GET / lease 发给客户端，让别的机器移除本地那份云端账号。
 *
 * ⚠️ **墓碑是粘的**（2026-11-27）：提交前已经是墓碑的 key，只有出现在 `revive` 里
 * 才会被第 3 步复活；否则整条被跳过，墓碑与它的令牌原样保留。改之前的行为是「出现即
 * 复活」，任何一台还持有旧副本的机器都能把别处删掉的账号带回来（跨设备复活事故）。
 * 跳过多少条会如实报给客户端（`ignored`）并记进审计。
 *
 * ⚠️ **同身份聚合**（2026-11-27）：key 不同但手机号同身份（打码 ↔ 完整）的提交
 * 并进对应墓碑复活，不另起新行（[`aggregateOntoTombs`]）；提交完成后与活条目同身份的
 * 遗留墓碑直接移除（[`aggregateStaleTombs`]）—— 同一个账号不允许同时在「有效」和
 * 「已删除」里出现。
 */
export async function commitPool(db, uuid, actor, version, rawItems, revive, at) {
  const items = normalizeItems(rawItems);
  const reviveSet = new Set(revive ?? []);
  const result = await db.transaction(async (tx) => {
    const res = await tx
      .prepare(
        "UPDATE pools SET version = version + 1, lease_owner = NULL, lease_until = 0, updated_at = ? " +
          "WHERE uuid = ? AND version = ? AND lease_owner = ?"
      )
      .bind(at, uuid, version, actor)
      .run();
    if (changes(res) !== 1) return null; // 事务里什么都没写，commit / rollback 等价

    // 读全部旧行（含墓碑）：同一事务内、CAS 已拿到池行锁，结论不会被并发提交打穿。
    // 提交前已是墓碑的条目必须在标删活条目之前确定，否则本轮没出现的活条目会被误算成墓碑。
    const { results: allRows } = await tx
      .prepare(`SELECT ${ITEM_COLUMNS} FROM pool_items WHERE pool_uuid = ?`)
      .bind(uuid)
      .all();
    const existing = allRows.map(itemFromRow);
    const tombs = existing.filter((i) => i.deleted_at !== null);
    const liveRows = existing.filter((i) => i.deleted_at === null);
    const existingByKey = new Map(existing.map((i) => [i.key, i]));
    const tombstoned = new Set(tombs.map((t) => t.key));
    // 墓碑粘性分两层：
    // 1) key 与墓碑相同：未在 revive 点名墓碑 key 一律不复活（原有铁律）；
    // 2) key 与墓碑不同但同身份（JWT sub 相同 / 手机号同身份）：
    //    - revive 点名墓碑 key 或本条 key → 放行（客户端本地新票覆盖墓碑）；
    //    - 两边 JWT iat 都可读且提交 iat <= 墓碑 iat → 旧副本旧票，拦截，防跨 key 绕过墓碑；
    //    - iat 更新（重新登录的新票）或 iat 读不出（非 JWT 客户端）→ 放行给 aggregateOntoTombs 归并覆盖。
    const sameTombIdentity = (i, t) => {
      if (t.key === i.key) return true;
      const subI = tokenSub(i.access_token);
      const subT = tokenSub(t.access_token);
      if (subI && subT) return subI === subT;
      return samePhoneIdentity(i.phone, t.phone);
    };
    const tombAllowed = (i) => {
      if (tombstoned.has(i.key)) return reviveSet.has(i.key);
      const hit = tombs.filter((t) => sameTombIdentity(i, t));
      if (!hit.length || reviveSet.has(i.key) || hit.some((t) => reviveSet.has(t.key))) return true;
      const iIat = tokenIat(i.access_token);
      if (iIat === null) return true;
      return !hit.some((t) => {
        const tIat = tokenIat(t.access_token);
        return tIat !== null && iIat <= tIat;
      });
    };
    // 先处理「墓碑点名复活」，再把同身份的不同 key 归并到已有活行 key 上，
    // 避免打码/完整手机号在同一池里各留一行互相顶。
    const keep = aggregateOntoLive(
      aggregateOntoTombs(items.filter(tombAllowed), tombs),
      liveRows
    );
    // 三道对账（顺序不能乱）：先拦活票回滚，再对账判死标记，最后继承未携带的设备私钥。
    const fresh = reconcileTokenFreshness(keep, existingByKey, liveRows);
    const prepared = reconcileDeviceKeys(reconcileInvalidation(fresh, existingByKey), existingByKey);

    await tx
      .prepare("UPDATE pool_items SET deleted_at = ? WHERE pool_uuid = ? AND deleted_at IS NULL")
      .bind(at, uuid)
      .run();
    await insertItems(tx, uuid, prepared);
    return { count: prepared.length, ignored: items.length - keep.length };
  });

  if (result) {
    const aggregated = await aggregateStaleTombs(db, uuid, actor, at);
    const skipped = result.ignored > 0 ? `（忽略 ${result.ignored} 个墓碑，未点名复活）` : "";
    const merged = aggregated > 0 ? `（聚合移除同身份墓碑 ${aggregated} 条）` : "";
    await logEvent(
      db,
      uuid,
      "committed",
      actor,
      `v${version} → v${version + 1}，${result.count} 项${skipped}${merged}`,
      at
    );
    return { kind: "ok", version: version + 1, count: result.count, ignored: result.ignored };
  }

  // CAS 没成但闸还在自己手里（典型：租约期间别的机器改了池版本）——当场把自己这把
  // 废闸放掉，否则提交失败后这把没人再用的锁还会空占租约期（默认 180 秒），卡死整池同步。
  await db
    .prepare(
      "UPDATE pools SET lease_owner = NULL, lease_until = 0, updated_at = ? " +
        "WHERE uuid = ? AND lease_owner = ?"
    )
    .bind(at, uuid, actor)
    .run();
  const row = await db
    .prepare("SELECT version, lease_owner FROM pools WHERE uuid = ?")
    .bind(uuid)
    .first();
  if (!row) return { kind: "gone" };
  await logEvent(
    db,
    uuid,
    "commit_rejected",
    actor,
    `声称 v${version}，实际 v${Number(row.version)}（闸在 ${row.lease_owner ?? "?"} 手里）`,
    at
  );
  return { kind: "stale", version: Number(row.version), lease_owner: row.lease_owner ?? null };
}

/**
 * 放弃 + 释放闸。`cooldownMs > 0` 时记全池冷却（凭证真死需要所有人都停手）；
 * `cooldownMs = 0` 时**只释放租约、不动 `retry_after`**（给 CAS 冲突 / 正常提前结束用，
 * 不把别人的冷却抹掉，也不无缘无故让全池停 5 分钟）。
 */
export async function abortPool(db, uuid, note, at, cooldownMs) {
  const res = await db
    .prepare(
      cooldownMs > 0
        ? "UPDATE pools SET lease_owner = NULL, lease_until = 0, retry_after = ?, updated_at = ? WHERE uuid = ?"
        : "UPDATE pools SET lease_owner = NULL, lease_until = 0, updated_at = ? WHERE uuid = ?"
    )
    .bind(...(cooldownMs > 0 ? [at + cooldownMs, at, uuid] : [at, uuid]))
    .run();
  if (changes(res) !== 1) return { kind: "gone" };
  const retryAfter = cooldownMs > 0 ? at + cooldownMs : 0;
  await logEvent(
    db,
    uuid,
    cooldownMs > 0 ? "aborted" : "released",
    null,
    note ?? (cooldownMs > 0 ? `冷却到 ${retryAfter}` : "释放租约（无冷却）"),
    at
  );
  return { kind: "ok", retry_after: retryAfter };
}

/** 删池 = 解绑（连同池里的条目行一起硬删）。绑过同一 uuid 的其他机器之后会拿到 gone，需要重新上传或重新绑定 */
export async function deletePool(db, uuid, actor, at) {
  const removed = await db.transaction(async (tx) => {
    const res = await tx.prepare("DELETE FROM pools WHERE uuid = ?").bind(uuid).run();
    if (changes(res) !== 1) return false;
    await tx.prepare("DELETE FROM pool_items WHERE pool_uuid = ?").bind(uuid).run();
    return true;
  });
  if (!removed) return { kind: "gone" };
  await logEvent(db, uuid, "deleted", actor, null, at);
  return { kind: "ok" };
}

/**
 * 任一客户端拿某张云端 token 收到 HTTP 401 后上报：把池里**当前仍是这张 token** 的条目
 * 标成不可用（`invalidated_at = at`），并锁池行与 `commitPool` 串行化。
 *
 * - 按 **access_token 精确匹配**，不按 key：key 会因手机号补齐 / 改名漂移，出 401 的就是这张票本身；
 * - 若池里早换成了别的 token（`matched === 0`）=> 什么都不改（不能误伤新票）；
 * - 幂等：重复上报同一张已判死的票 `marked === 0`，不再写判死时间；
 * - **不推进 `pools.version`**（2026-12-30 改）：判死保护与版本号无关 —— `commitPool` 在事务内
 *   会对照最新 `invalidated_at`（同票洗不白），顶版本号只会让正持闸的机器 CAS 失败、白白卡死租约期。
 */
export async function invalidateToken(db, uuid, token, actor, at) {
  const res = await db.transaction(async (tx) => {
    // 先锁池行：与 commitPool 的 CAS（也是先 UPDATE pools）同一加锁顺序，避免死锁。
    const pool = await tx
      .prepare("SELECT version FROM pools WHERE uuid = ? FOR UPDATE")
      .bind(uuid)
      .first();
    if (!pool) return { kind: "gone" };
    const matchedRow = await tx
      .prepare("SELECT COUNT(*) AS n FROM pool_items WHERE pool_uuid = ? AND access_token = ?")
      .bind(uuid, token)
      .first();
    const matched = Number(matchedRow?.n ?? 0);
    if (!matched) return { kind: "ok", matched: 0, marked: 0, version: Number(pool.version) };
    const upd = await tx
      .prepare(
        "UPDATE pool_items SET invalidated_at = ? " +
          "WHERE pool_uuid = ? AND access_token = ? AND invalidated_at IS NULL"
      )
      .bind(at, uuid, token)
      .run();
    const marked = changes(upd);
    const version = Number(pool.version);
    return { kind: "ok", matched, marked, version };
  });
  if (res.kind === "gone") return res;
  if (res.marked > 0) {
    await logEvent(db, uuid, "invalidated", actor, `云端 token 判死：${res.marked} 条`, at);
  }
  return res;
}

// ── 路由 ──────────────────────────────────────────────────────────────────

export async function handle(request, env) {
  const at = Date.now();
  const method = request.method.toUpperCase();
  const seg = new URL(request.url).pathname.split("/").filter(Boolean);
  const db = env.DB;
  const leaseMs = asInt(env.LEASE_MS, DEFAULT_LEASE_MS);
  const cooldownMs = asInt(env.FAIL_COOLDOWN_MS, DEFAULT_FAIL_COOLDOWN_MS);

  if (seg[0] !== "v1") return json({ error: "not_found" }, 404);

  if (seg[1] === "health") {
    if (method !== "GET") return json({ error: "method_not_allowed" }, 405);
    return json({ ok: true, now: at, lease_ms: leaseMs, fail_cooldown_ms: cooldownMs });
  }

  if (seg[1] !== "pool") return json({ error: "not_found" }, 404);

  // POST /v1/pool —— 新建一池
  if (seg.length === 2) {
    if (method !== "POST") return json({ error: "method_not_allowed" }, 405);
    const body = await readJson(request);
    if (!body) return json({ error: "bad_json" }, 400);
    const renewer = renewerOfBody(body);
    if (!renewer.ok) return json({ error: "bad_renewer" }, 400);
    if (!keysFit(normalizeItems(body.items))) return json({ error: "bad_item_key" }, 400);
    const created = await createPool(
      db,
      body.items,
      renewer.value,
      actorOf(request, body),
      at
    );
    return json({ ...created, now: at }, 201);
  }

  const uuid = seg[2];
  if (!UUID_RE.test(uuid)) return json({ error: "bad_uuid" }, 400);
  const tail = seg[3] ?? "";

  // /v1/pool/:uuid
  if (!tail && seg.length === 3) {
    const body = method === "GET" || method === "DELETE" ? null : await readJson(request);
    const actor = actorOf(request, body);

    if (method === "GET") {
      const r = await fetchPool(db, uuid, actor, at);
      if (r.kind === "gone") return json({ error: "gone", now: at }, 404);
      return json({
        items: r.items,
        deleted: r.deleted,
        version: r.version,
        renewer: r.renewer,
        now: at,
      });
    }

    if (method === "PUT") {
      if (!body) return json({ error: "bad_json" }, 400);
      // **要求真的是数字**：`Number("1")` 也能过，把字符串版本号放进来等于默许两边对
      // 「版本」的理解不一致（客户端若把版本号当字符串存过一版，就会一直提交不上却看不出原因）
      const version = body.version;
      if (typeof version !== "number" || !Number.isInteger(version) || version < 0) {
        return json({ error: "bad_version" }, 400);
      }
      if (!keysFit(normalizeItems(body.items))) return json({ error: "bad_item_key" }, 400);
      // 没带这个字段 = 老客户端，按「不复活任何墓碑」处理；带了就必须是数组
      if (body.revive !== undefined && !Array.isArray(body.revive)) {
        return json({ error: "bad_revive" }, 400);
      }
      let revive;
      try {
        revive = normalizeRevive(body.revive);
      } catch {
        return json({ error: "bad_revive" }, 400);
      }
      const r = await commitPool(db, uuid, actor, version, body.items, revive, at);
      if (r.kind === "gone") return json({ error: "gone", now: at }, 404);
      if (r.kind === "stale") {
        return json({ error: "stale", version: r.version, lease_owner: r.lease_owner, now: at }, 409);
      }
      return json({ ok: true, version: r.version, count: r.count, ignored: r.ignored, now: at });
    }

    if (method === "DELETE") {
      const r = await deletePool(db, uuid, actor, at);
      if (r.kind === "gone") return json({ error: "gone", now: at }, 404);
      return json({ ok: true, now: at });
    }

    return json({ error: "method_not_allowed" }, 405);
  }

  // POST /v1/pool/:uuid/invalidate —— 任一客户端拿云端 token 触发 401 后上报判死
  if (tail === "invalidate" && seg.length === 4) {
    if (method !== "POST") return json({ error: "method_not_allowed" }, 405);
    const body = await readJson(request);
    if (!body) return json({ error: "bad_json" }, 400);
    const token = str(body.access_token) || str(body.token);
    if (!token) return json({ error: "bad_token" }, 400);
    const r = await invalidateToken(db, uuid, token, actorOf(request, body), at);
    if (r.kind === "gone") return json({ error: "gone", now: at }, 404);
    return json({ ok: true, matched: r.matched, marked: r.marked, version: r.version, now: at });
  }

  // /v1/pool/:uuid/renewer 与 /v1/pool/:uuid/renewer/release
  if (tail === "renewer" && (seg.length === 4 || seg.length === 5)) {
    const isRelease = seg.length === 5;
    if (isRelease && seg[4] !== "release") return json({ error: "not_found" }, 404);

    if (!isRelease && method === "GET") {
      const r = await fetchRenewer(db, uuid);
      if (r.kind === "gone") return json({ error: "gone", now: at }, 404);
      return json({ renewer: r.renewer, now: at });
    }

    const expected = isRelease ? "POST" : "PUT";
    if (method !== expected) return json({ error: "method_not_allowed" }, 405);
    const body = await readJson(request);
    if (!body) return json({ error: "bad_json" }, 400);
    const renewer = renewerOfBody(body);
    if (!renewer.ok || !renewer.value) return json({ error: "bad_renewer" }, 400);

    const r = isRelease
      ? await releaseRenewer(db, uuid, renewer.value, actorOf(request, body), at)
      : await claimRenewer(db, uuid, renewer.value, actorOf(request, body), at);
    if (r.kind === "gone") return json({ error: "gone", now: at }, 404);
    if (r.kind === "taken") {
      return json({ error: "renewer_taken", renewer: r.renewer, now: at }, 409);
    }
    if (r.kind === "not_renewer") {
      return json({ error: "not_renewer", renewer: r.renewer, now: at }, 409);
    }
    return json({ ok: true, renewer: r.renewer, now: at });
  }

  // POST /v1/pool/:uuid/lease
  if (tail === "lease" && seg.length === 4) {
    if (method !== "POST") return json({ error: "method_not_allowed" }, 405);
    const body = (await readJson(request)) ?? {};
    const r = await leasePool(db, uuid, actorOf(request, body), at, leaseMs);
    if (r.kind === "gone") return json({ error: "gone", now: at }, 404);
    if (r.kind === "denied") {
      return json({
        granted: false,
        retry_after: r.retry_after,
        lease_owner: r.lease_owner,
        lease_until: r.lease_until,
        renewer: r.renewer,
        now: at,
      });
    }
    return json({
      granted: true,
      items: r.items,
      deleted: r.deleted,
      version: r.version,
      lease_until: r.lease_until,
      renewer: r.renewer,
      now: at,
    });
  }

  // POST /v1/pool/:uuid/abort  body.cooldown === false → 只放闸不记冷却（兼容老客户端不带此字段）
  if (tail === "abort" && seg.length === 4) {
    if (method !== "POST") return json({ error: "method_not_allowed" }, 405);
    const body = (await readJson(request)) ?? {};
    const msCooldown = body.cooldown === false ? 0 : cooldownMs;
    const r = await abortPool(db, uuid, str(body.note) || null, at, msCooldown);
    if (r.kind === "gone") return json({ error: "gone", now: at }, 404);
    return json({ ok: true, retry_after: r.retry_after, now: at });
  }

  return json({ error: "not_found" }, 404);
}
