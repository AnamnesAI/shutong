import { formatApiError, getLocale, t } from './i18n'
export { formatApiError } from './i18n'

// API 客户端——同源 /api/*，统一错误形态（未知端点 404 / 参数错 body.ok=false）
//
// 随处访问 401 密钥门（远程访问）：
// 本机请求永远不带挑战，行为与旧版完全一致；
// 外部流量 401 且响应头 WWW-Authenticate 含 ShutongKey 时视为「密钥挑战」：
//   1) 请求层自动附带已存密钥（x-shutong-key header，localStorage 'shutong_key'）；
//   2) 若发请求时没带密钥而期间 localStorage 里出现了（如用户刚在浮层保存），自动重试一次；
//   3) 仍 401 或无密钥 → 广播 REMOTE_KEY_REQUIRED 全局事件（App 弹密钥输入浮层）并抛错。
export const KEY_STORAGE = 'shutong_key'
export const REMOTE_KEY_REQUIRED = 'shutong:remote-key-required'

// ?key= 分享链接进入时立即转存 localStorage 并 replaceState 剥离 query——
// replaceState 替换当前历史条目，带密钥的 URL 不留在浏览器历史/云同步；
// 站内所有外发请求的 Referer 已由 index.html 的 no-referrer 兜底。
// 两种位置都收：search 内（标准 /ui?key=X#/route）与 hash 路由内（#/route?key=X，手拼常见——
// 浏览器不把 hash 回传服务端，只有 UI 能处理）。既有密钥会被显式打开的连接链接覆盖
// （分享新钥是主流程）；误点旧链接时 401 密钥门兜底重输。
;(function stripKeyFromUrl() {
  try {
    let key = '', dirty = false
    const q = new URLSearchParams(location.search)
    const k1 = q.get('key')
    if (k1 && k1.trim()) { key = k1.trim(); q.delete('key'); dirty = true }
    const search = q.toString()
    let hash = location.hash
    const qi = hash.indexOf('?')
    if (qi >= 0) {
      const hq = new URLSearchParams(hash.slice(qi + 1))
      const k2 = hq.get('key')
      if (k2 && k2.trim()) { key = k2.trim(); hq.delete('key'); dirty = true }
      const rest = hq.toString()
      hash = hash.slice(0, qi) + (rest ? '?' + rest : '')
    }
    if (key) localStorage.setItem(KEY_STORAGE, key)
    if (dirty) history.replaceState(null, '', location.pathname + (search ? '?' + search : '') + hash)
  } catch { /* 极端环境（如禁存储）忽略：401 密钥门流程仍可用 */ }
})()

// 一次性配对链接 ?pair= 进入时自动兑换真访问密钥（10 分钟/600 秒有效、单次使用、轮换即作废——
// TTL 60→600，owner 配对转发流程分钟级）——
// 与 ?key= 同款双位置处理（search 内与 hash 路由内 query），兑换/失败后一律 replaceState 剥离参数。
// 此请求发生在密钥就绪前：裸 fetch 单次尝试，不带鉴权头、不走 send 的 401 挑战重试链路，
// 失败只 console.warn（不弹窗打扰，用户按旧密钥门流程输入即可）。
;(async function redeemPairFromUrl() {
  try {
    let token = '', dirty = false
    const q = new URLSearchParams(location.search)
    const t1 = q.get('pair')
    if (t1 && t1.trim()) { token = t1.trim(); q.delete('pair'); dirty = true }
    const search = q.toString()
    let hash = location.hash
    const qi = hash.indexOf('?')
    if (qi >= 0) {
      const hq = new URLSearchParams(hash.slice(qi + 1))
      const t2 = hq.get('pair')
      if (t2 && t2.trim()) { token = t2.trim(); hq.delete('pair'); dirty = true }
      const rest = hq.toString()
      hash = hash.slice(0, qi) + (rest ? '?' + rest : '')
    }
    if (!token) return
    try {
      const r = await fetch('/api/v2/remote_pair/redeem?token=' + encodeURIComponent(token))
      const d = await r.json().catch(() => null)
      if (r.ok && d?.ok && d.key) {
        localStorage.setItem(KEY_STORAGE, d.key)
      } else {
        console.warn('[shutong] Invalid or expired pairing link', r.status, d?.error || '')
      }
    } catch (e) { console.warn('[shutong] Pairing link redeem request failed', e) }
    if (dirty) history.replaceState(null, '', location.pathname + (search ? '?' + search : '') + hash)
  } catch { /* 极端环境忽略 */ }
})()

// 挑战判定：401 + WWW-Authenticate 含 ShutongKey（大小写不敏感）
function isKeyChallenge(r: Response): boolean {
  return r.status === 401 && /shutongkey/i.test(r.headers.get('WWW-Authenticate') || '')
}

type ReqOpts = { keepOkFalse?: boolean; tolerateEmptyBody?: boolean }

async function send<T>(path: string, init: RequestInit, opts: ReqOpts = {}, retried = false): Promise<T> {
  const headers = new Headers(init.headers)
  headers.set('Accept-Language', getLocale())
  const sent = localStorage.getItem(KEY_STORAGE)
  if (sent) headers.set('x-shutong-key', sent)
  // 首进偶发 Failed to fetch（图谱页等重冷端点的连接建立竞态，重进即恢复）——
  // GET 幂等请求网络层失败（TypeError，非 HTTP 状态）静默重试一次，300ms 退避；
  // POST 不重试（写操作幂等性无保证）。与 st-cli C1 的网络重试同款语义。
  let r: Response
  try {
    r = await fetch(path, { ...init, headers })
  } catch (e) {
    if (!retried && (init.method || 'GET').toUpperCase() === 'GET') {
      await new Promise(res => setTimeout(res, 300))
      return send<T>(path, init, opts, true)
    }
    throw e
  }
  if (isKeyChallenge(r)) {
    const now = localStorage.getItem(KEY_STORAGE)
    // 在途期间新存了密钥（此前未带上）：按契约带 key 自动重试一次
    if (!retried && now && now !== sent) return send<T>(path, init, opts, true)
    dispatchEvent(new CustomEvent(REMOTE_KEY_REQUIRED))
    throw new Error(t('api.keyRequired'))
  }
  if (r.status === 404) {
    // 404 两义：路由不存在（未知端点） vs handler 报对象不存在——后端 404 均带 JSON error 时优先用之
    let detail = ''
    try { const b = await r.json(); if (b) detail = formatApiError(b) } catch { /* 空 404 体 */ }
    throw new Error(detail ? t('api.httpStatusError', { detail, status: 404 }) : t('api.unknownEndpoint', { path }))
  }
  if (r.status === 403) {
    // 身份 key 只读面（/ui 完整面）点写/管理按钮 → 后端 JSON error 明示原因，
    // 比「HTTP 403」可理解（身份密钥为只读权限：写操作与管理面请用 owner 账号…）
    let detail = ''
    try { const b = await r.json(); if (b) detail = formatApiError(b) } catch { /* 空体 */ }
    throw new Error(detail || `HTTP 403`)
  }
  if (!r.ok) {
    // 评审：409 等其余状态统一读后端 JSON error 体——「裁决票已失效，请重新
    // 预览」「该记忆已有待处理的失效建议」这类可操作原因不再被抹平成通用「HTTP 409」；
    // 尾带状态码便于调用方判型（原 404 特判的调用方依赖 `HTTP 404` 子串，此处同样保留）
    let detail = ''
    try { const b = await r.json(); if (b) detail = formatApiError(b) } catch { /* 空体 */ }
    throw new Error(detail ? t('api.httpStatusError', { detail, status: r.status }) : `HTTP ${r.status}`)
  }
  const data = opts.tolerateEmptyBody ? await r.json().catch(() => ({})) : await r.json()
  if (!opts.keepOkFalse && (data?.ok === false || data?.error)) throw new Error(formatApiError(data) || t('common.operationFailed'))
  return data as T
}

export async function apiGet<T = unknown>(path: string): Promise<T> {
  return send<T>(path, { method: 'GET' })
}

// keepOkFalse：响应 ok:false 且带 reason/duplicate 等结构化字段时由调用方自行处理（v0.4.9：apiPost 一律抛错曾令 duplicate 分支不可达）
export async function apiPost<T = unknown>(path: string, body: unknown, opts?: { keepOkFalse?: boolean }): Promise<T> {
  return send<T>(path, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(body ?? {}),
  }, opts ?? {})
}

// T4 视图删除用 DELETE；响应体可能为空（204/空串），json 解析失败按空对象处理
export async function apiDelete<T = unknown>(path: string): Promise<T> {
  return send<T>(path, { method: 'DELETE' }, { tolerateEmptyBody: true })
}

export interface Stats {
  memories: number
  entities: number
  relations: number
  corpus_files: number
  crystals: number
  open_flags: number
  queries: number
  llm: { month_tokens: number; monthly_limit: number; pct: number }
  backend: string
  version: string
}

export interface Ontology {
  ontology: {
    version: number
    relations: Record<string, { zh: string; direction: string; aliases?: string[] }>
    entity_types: string[]
  }
  relation_rows: { mapped: number; unmapped: number }
  unmapped_top: { type: string; count: number }[]
}
