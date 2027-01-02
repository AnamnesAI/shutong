// ═══ 结构重构 自 kernel 单体按横幅分区搬移（保持原有行为）═══
// 模块：retrieval
// 去 `use crate:*;` 过渡 glob，显式导入真实引用项（依赖：根/agent/
// auth/conn/ingest/kg/obs/queue/util 九处，共 60 项）。本模块无路由注册，遗留
// axum 预导入四行经编译器核实为死导入，随之移除。仅测试段引用的 31 项避免 lib 构建
// unused：30 项按前波惯例就地导入各测试 mod（头部的 kg 组因此整体移入 related_tests），
// QueryVecCache 曾走头部门控，C4 警告清理已随使用点迁出（query_vec_cache_tests 现居 obs.rs）删除。
use crate::{Connection, RemotePrincipal};
use crate::auth::{load_remote_access, remote_key_from_headers, remote_principal_by_key};
use crate::conn::{chunk_overrides_lookup, chunk_text_hash, data_file, kernel_db};
use crate::ingest::{chunk_effective_date, occurred_dates_map};
use crate::log::log_event;
use crate::obs::{blob_to_vec, cosine, embed_query_shared};
use crate::util::row_ok;
// QueryVecCache 头部门控导入删除——挪移查询缓存使用点后
// query_vec_cache_tests 已不在本文件，此行测试段零引用，触发 unused import 警告。
// M1告警清理：uuid_v4 仅测试段 g_fx 引用，同上门控；llm_chat_json/
// now_utc/INTEL/read_config/fmt_date/monday/month_shift/head_chars/kg_conn/ts_instant/
// PROBE_*/mem_db/probe_lock 共 15 名经核实零引用（含测试段）径直删除。
#[cfg(test)]
use crate::obs::uuid_v4;


// ═══ W1a：查询嵌入重复率统计（进程级轻量埋点） ═══
// 目标：量化「同一 query 二次提交」频率 = 嵌入缓存的价值上限（重复率 1-去重数/总数，
// 即容量∞缓存的理论命中天花板）。key=query 文本 SipHash64（DefaultHasher:new 固定种子，
// 跨重启可对账），绝不存原文防隐私泄露。容量 4096 超限聚合（Space-Saving 门卫式）：
// 表满后新哈希驱逐表内最小计数项（并列取哈希小，确定性）——高频项驻留保证 top 代表性，
// unique=表内数+驱逐数为估计（被驱逐哈希重入会轻微高估 → dup_rate 只会低估，对缓存
// 容量决策是保守方向；驱逐=0 时精确）。典型日规模（distinct≪4096）全程精确。
// 收口说明：检索/联想/裁决全链查询侧嵌入唯一入口 embed_query_shared（16 调用点）；
// CLI 单发命令（recall/kg/embeddbg）走 embed_query 不经缓存，单发场景无重复率意义，不入统计。
pub(crate) struct EmbedQueryStats {
    pub(crate) cap: usize,
    pub(crate) started: std::time::Instant,
    pub(crate) total: u64,
    /// QueryVecCache 早退命中数（total-cache_hits=真实推理次数）
    pub(crate) cache_hits: u64,
    /// 门卫驱逐次数（≈长尾让位 distinct 数；被驱逐哈希重入会轻微高估 unique）
    pub(crate) evictions: u64,
    pub(crate) map: std::collections::HashMap<u64, (u64, std::time::Instant)>, // 哈希→(次数, 首见)
}

impl EmbedQueryStats {
    pub(crate) fn new(cap: usize) -> Self {
        EmbedQueryStats { cap, started: std::time::Instant::now(), total: 0, cache_hits: 0,
            evictions: 0, map: std::collections::HashMap::new() }
    }
    pub(crate) fn record(&mut self, hash: u64, cache_hit: bool) {
        if cache_hit { self.cache_hits += 1; }
        self.total += 1;
        if let Some(e) = self.map.get_mut(&hash) { e.0 += 1; return; }
        // 新哈希：有空位直入；表满走门卫——驱逐最小计数项（并列取哈希小，确定性）让位，
        // 高频项永不出局 → top-N 由真实高频 query 代表（Space-Saving 流数聚合思想）
        if self.map.len() >= self.cap {
            let mut victim = (u64::MAX, u64::MAX); // (count, hash) 小者先出
            for (&hk, &(cnt, _)) in &self.map {
                if cnt < victim.0 || (cnt == victim.0 && hk < victim.1) { victim = (cnt, hk); }
            }
            self.map.remove(&victim.1);
            self.evictions += 1;
        }
        self.map.insert(hash, (1, std::time::Instant::now()));
    }
    /// distinct 哈希总数（表内 + 驱逐估计；驱逐=0 时精确）——重复率的去重数
    pub(crate) fn unique(&self) -> u64 { self.map.len() as u64 + self.evictions }
    /// 重复提交率 = 1 - 去重数/总数（容量∞缓存的理论命中上限）
    pub(crate) fn dup_rate(&self) -> f64 {
        if self.total == 0 { 0.0 } else { 1.0 - self.unique() as f64 / self.total as f64 }
    }
    pub(crate) fn top(&self, n: usize) -> Vec<(u64, u64)> {
        let mut v: Vec<(u64, u64)> = self.map.iter().map(|(&h, &(c, _))| (h, c)).collect();
        v.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        v.truncate(n);
        v
    }
    pub(crate) fn to_json(&self) -> serde_json::Value {
        let r2 = |x: f64| (x * 100.0).round() / 100.0;
        // 未驻留提交数=总提交-表内计数和（被驱逐/无空位时被聚合吸收的长尾流量）
        let tracked: u64 = self.map.values().map(|(c, _)| *c).sum();
        let top: Vec<serde_json::Value> = self.top(10).into_iter().map(|(h, c)| {
            let first_seen = self.map.get(&h).map(|(_, t)| t.elapsed().as_secs()).unwrap_or(0);
            serde_json::json!({ "hash": format!("{h:016x}"), "count": c, "first_seen_secs_ago": first_seen })
        }).collect();
        serde_json::json!({
            "window_secs": self.started.elapsed().as_secs(),
            "total": self.total,
            "unique": self.unique(),
            "dup_rate": r2(self.dup_rate()),
            "capacity": self.cap,
            "overflow": {"evictions": self.evictions, "calls": self.total.saturating_sub(tracked)},
            "cache_hits": self.cache_hits,
            "embed_calls": self.total - self.cache_hits,
            "top": top,
        })
    }
}

/// 固定种子 SipHash64（DefaultHasher:new）——进程内/跨重启同文本同哈希，只做计数对账用
pub(crate) fn query_dup_hash(q: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    q.hash(&mut h);
    h.finish()
}

pub(crate) static EMBED_QUERY_STATS: std::sync::OnceLock<std::sync::Mutex<EmbedQueryStats>> = std::sync::OnceLock::new();

pub(crate) fn embed_query_stats() -> &'static std::sync::Mutex<EmbedQueryStats> {
    EMBED_QUERY_STATS.get_or_init(|| std::sync::Mutex::new(EmbedQueryStats::new(4096)))
}

/// 热路径埋点入口：毒化容忍（全库范式），统计失败绝不影响检索
pub(crate) fn record_query_dup(hash: u64, cache_hit: bool) {
    embed_query_stats().lock().unwrap_or_else(|e| e.into_inner()).record(hash, cache_hit);
}

/// 远程身份双通道（L1 注释修直，评审：旧头注「仅信任代理头」系 前口径）：
/// ① key 直认优先——每身份一把 key、主 key=owner 全权，真实密钥自证身份，
/// 无须可信代理（见下方 remote_key_from_headers 分支）；
/// ② 旧通道=loopback 反向代理注入的 Remote-User 头——须显式 ST_TRUST_REMOTE_AUTH=1
/// 才启用，默认关闭，避免直接访问 8431 时伪造 Remote-User 获得权限。
pub(crate) fn remote_auth(headers: &axum::http::HeaderMap) -> Result<RemotePrincipal, (axum::http::StatusCode, String)> {
    // 优先 key 直认（每身份一把 key；主 key=owner 全权）——真实密钥自证身份，无须可信代理
    let key = remote_key_from_headers(headers);
    if !key.is_empty() {
        let cfg = load_remote_access().unwrap_or_else(|| serde_json::json!({}));
        return match remote_principal_by_key(&cfg, &key) {
            Some(p) => Ok(p),
            None => Err((axum::http::StatusCode::UNAUTHORIZED, "invalid key".into())),
        };
    }
    // 旧通道：可信代理注入 remote-user 头（ST_TRUST_REMOTE_AUTH=1 时可用）
    if std::env::var("ST_TRUST_REMOTE_AUTH").as_deref() != Ok("1") {
        return Err((axum::http::StatusCode::NOT_FOUND, "remote api disabled".into()));
    }
    let user = headers.get("remote-user")
        .and_then(|v| v.to_str().ok()).map(str::trim).unwrap_or_default();
    if user.is_empty() || user.len() > 128 || user.chars().any(|c| c.is_control()) {
        return Err((axum::http::StatusCode::UNAUTHORIZED, "missing remote identity".into()));
    }
    // 逐请求读盘：停用、改角色与撤销空间权限即时生效。
    let raw = std::fs::read_to_string(data_file("remote_access.json")).unwrap_or_default();
    let cfg: serde_json::Value = serde_json::from_str(&raw).unwrap_or_else(|_| serde_json::json!({}));
    let ent = &cfg["users"][user];
    if !ent.is_object() || ent["enabled"].as_bool() == Some(false) {
        return Err((axum::http::StatusCode::UNAUTHORIZED, "identity not allowed".into()));
    }
    let role = ent["role"].as_str().unwrap_or("");
    if !["owner", "editor", "viewer"].contains(&role) {
        return Err((axum::http::StatusCode::FORBIDDEN, "invalid remote role".into()));
    }
    let spaces = ent["spaces"].as_array().map(|xs| xs.iter()
        .filter_map(|v| v.as_str()).map(str::to_string).collect()).unwrap_or_default();
    let retrieval_mode = if ent["retrieval_mode"].as_str() == Some("personal") { "personal" } else { "merged" };
    Ok(RemotePrincipal { user: user.to_string(), role: role.to_string(), spaces,
        retrieval_mode: retrieval_mode.into() })
}

/// G graph_search 支撑语料重接 kernel.db chunks 活表。
/// 旧路径读 export/v7/chunks_snapshot.parquet（旧 Python 导出管线冻结语料，生产缺失，
/// graph_search 对全查询 503=功能不可用）；现直查活表（实时语料）。
/// 语义契约变更（检索）：评分随语料入库/删除即时变化，不再冻结于旧快照。
/// 选型（vs 复用 do_hybrid chunks 常驻车道）：①graph_search 属 SPACE_UNSUPPORTED
/// 全库工具（mcp_tools.rs T5 三清单），无空间过滤语义可继承；②输出形状/评分口径
/// （cosine f32 → score）与旧路径逐字段一致，契约半径最小；③不经 RESIDENT_FLAT/
/// HybridParams——/api/search 冻结评测链零接触，且 FlatIndex 常驻无 db_path 校验
/// （对比 KgEntityIndex 有），测试态 ST_KERNEL_DB 切换有跨库串数据风险；④graph_search
/// 低频诊断面，每次全量装载与旧 parquet 全量解码同成本口径（常驻化留有需要时再做）。
/// 两段式行为保持：do_kg 实体语义命中名 → 本函数取语料块支撑。
pub(crate) fn do_search(q: &str, top_n: usize) -> Vec<serde_json::Value> {
    let qv = embed_query_shared(q);
    let rows = load_chunks_live();
    let mut scored: Vec<(usize, f32)> = rows.iter().enumerate()
        .filter_map(|(i, (_, _, _, _, _, v))| {
            // W4 维度守卫（rescore_f32_conn 同口径）：旧维向量不参与打分（待 refresh
            // 重嵌）；空查询向量（嵌入器降级）维持旧路径全体 0 分行为（cosine zip=0）
            if !qv.is_empty() && !v.is_empty() && v.len() != qv.len() { return None; }
            Some((i, cosine(&qv, v)))
        }).collect();
    scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap());
    scored.iter().take(top_n).map(|(i, s)| {
        let (f, t, ty, d, se, _) = &rows[*i];
        serde_json::json!({"file": f, "text": t, "type": ty,
            "date": d, "section": se, "score": s})
    }).collect()
}

pub(crate) fn do_kg(q: &str, top_n: usize) -> Vec<serde_json::Value> {
    let qv = embed_query_shared(q);
    kg_top_entities(&qv, top_n).into_iter().map(|(n, t)| {
        serde_json::json!({"entity": n, "type": t})
    }).collect()
}

// ═══ ：kg_entities 实体向量常驻——entity 车道反序列化消除 ═══
// 缓存解码后的实体向量，每次查询校验版本戳，写入后触发重载。
//
// ═══ W5 语义红线（验收线，勿破坏）═══
// 打分逐位一致：常驻缓存的是 blob_to_vec 解码后的 f32 向量（与旧路径同一确定性
// 解码），cosine(qv, v) 与旧实现同函数/同入参/同遍历顺序；sort_by 稳定排序的
// 并列分按行序决策，行序=SELECT 返回序（rowid 序），而 INSERT/DELETE/INSERT OR
// REPLACE（REPLACE=删旧插新换 rowid）都会改 kg_stamp 触发重灌、重灌重放同一
// SELECT——故行序恒与「当场查库」一致，top-n 序列逐位不变。
// 保留 f32 精度，逐行解码以控制峰值内存。

/// W5 常驻实体索引（kg_top_entities 专用，entity 车道/do_kg/related/community 共用）
pub(crate) struct KgEntityIndex {
    /// 装载时的库路径——ST_KERNEL_DB 切换（测试/多环境）即整体重灌，防跨库串数据
    pub(crate) db_path: String,
    /// 戳校验专用连接（只读；写路径全部走各自的连接，见 kg_stamp 注）
    pub(crate) conn: Connection,
    pub(crate) stamp: (i64, i64),
    /// SELECT name,type,vector 的行序原样保留（稳定排序并列分决策依赖行序）
    pub(crate) rows: Vec<(String, String, Vec<f32>)>,
}

pub(crate) static RESIDENT_KG: std::sync::OnceLock<std::sync::Mutex<KgEntityIndex>> = std::sync::OnceLock::new();

/// W5 数据戳：行数+最大 rowid——INSERT/DELETE/INSERT OR REPLACE（REPLACE=删旧
/// 插新换 rowid）都会改变。盲区与 chunks_stamp 同款（ 注先例）：就地 UPDATE
/// 不改戳——影响 type/vector 的就地更新路径必须接 kg_resident_mark_reload
/// （kg_upsert_entity 更新分支、refresh_kernel kg 回填已接）；
/// pagerank/merged_into/archived 列不在 SELECT 结果内，无须接；
/// import --delta 的就地 UPDATE type 仅发生在 CLI 进程（serve 常驻不受其控），
/// 残留窗口只影响 do_kg 展示字段（检索车道只用 name），待下一条改戳写自然收敛。
pub(crate) fn kg_stamp(conn: &Connection) -> (i64, i64) {
    conn.query_row("SELECT COUNT(*), COALESCE(MAX(rowid),0) FROM kg_entities", [], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
    }).unwrap_or((-1, -1))
}

/// 写路径钩子——kg 就地 UPDATE（type/vector）后强制下轮整体重灌
pub(crate) fn kg_resident_mark_reload() {
    if let Some(cell) = RESIDENT_KG.get() {
        cell.lock().unwrap_or_else(|e| e.into_inner()).stamp = (-1, -1);
    }
}

/// W5 装载：全表 SELECT name,type,vector，行序=rowid 序原样保留；NULL 向量/
/// 非 UTF-8 行经 row_ok 过滤——与旧每查询路径同一行集合。打开/查询失败降级
/// 空索引不再 panic 断连。
pub(crate) fn kg_index_load() -> KgEntityIndex {
    let db_path = kernel_db();
    let conn = match Connection::open(&db_path) {
        Ok(c) => c,
        Err(e) => {
            log_event("warn", "index",
                &format!("failed to open kg_entities for resident load, entity lane degraded to empty: {e}"));
            return KgEntityIndex { db_path, stamp: (-1, -1), rows: vec![],
                conn: Connection::open_in_memory()
                    .or_else(|_| Connection::open(":memory:"))
                    .or_else(|_| {
                        let p = std::env::temp_dir()
                            .join(format!("st-empty-kg-{}.db", std::process::id()));
                        let c = Connection::open(&p);
                        let _ = std::fs::remove_file(&p);   // unix 即时 unlink（连接仍持句柄）；失败无害
                        c
                    })
                    .expect("空 kg 索引兜底连接创建失败（三重机制全败=进程级资源耗尽）"),
            };
        }
    };
    let rows: Vec<(String, String, Vec<f32>)> = match conn.prepare("SELECT name,type,vector FROM kg_entities") {
        Ok(mut stmt) => stmt.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, Vec<u8>>(2)?))
        }).map(|it| it.filter_map(row_ok)
            .map(|(n, t, v)| (n, t, blob_to_vec(&v))).collect())
            .unwrap_or_default(),
        Err(e) => {
            // 表缺失（fresh 库/迁移前）→ 空索引；下轮按表状态自愈（行数>0 即重灌）
            log_event("warn", "index",
                &format!("kg_entities query failed, entity lane degraded to empty: {e}"));
            vec![]
        }
    };
    // 读侧归一接缝——装载期 variant→canonical 映射展开
    // （向量车道唯一可行接缝；真相源 kg_entities 原名一字不改）。
    // 词典缺/空 → canon_apply 透传 → 行名逐位不变（W5 打分红线不受染：行序/向量/
    // cosine/稳定排序全不动，仅名字段折叠）。词典写路径（canon populate）挂
    // kg_resident_mark_reload 置脏，下轮查询整体重灌。
    let canon = crate::canon::canon_map_load(&conn);
    let rows = rows.into_iter()
        .map(|(n, t, v)| (crate::canon::canon_apply(&canon, &n), t, v)).collect();
    KgEntityIndex { db_path, stamp: kg_stamp(&conn), conn, rows }
}

/// kg 实体语义 top（ 抽出：qv 由调用方传入复用，避免同查询二次嵌入）
/// 首查装载常驻，其后每查询仅付一次戳查询；打分段与旧实现逐位一致
/// （同 f32 cosine、同稳定排序、同行序并列决策），证据见上方红线注。
pub(crate) fn kg_top_entities(qv: &[f32], top_n: usize) -> Vec<(String, String)> {
    let cell = RESIDENT_KG.get_or_init(|| std::sync::Mutex::new(kg_index_load()));
    let mut g = cell.lock().unwrap_or_else(|e| e.into_inner());
    let stamp_now = kg_stamp(&g.conn);
    if g.db_path != kernel_db() || g.stamp != stamp_now || (g.rows.is_empty() && stamp_now.0 > 0) {
        *g = kg_index_load();
    }
    let mut scored: Vec<(f32, usize)> = g.rows.iter().enumerate()
        .map(|(i, (_, _, v))| (cosine(qv, v), i)).collect();
    scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap());
    // 呈现层同名去重——canon 展开后多个变体行可折叠为同名（向量仍各自参与
    // 召回打分，取最高分代表）。词典空时无重名，walk 与 take(top_n) 逐位一致。
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut out: Vec<(String, String)> = vec![];
    for (_, i) in &scored {
        if out.len() >= top_n { break; }
        if seen.insert(g.rows[*i].0.clone()) {
            out.push((g.rows[*i].0.clone(), g.rows[*i].1.clone()));
        }
    }
    out
}

/// G graph_search 支撑语料装载——kernel.db chunks 活表全量
/// 直查（graph_search 低频诊断面，与旧 parquet 全量装载同成本口径；常驻化留有
/// 需要时再做）。历史： M3 曾为快照读取加降级外壳（快照缺失/损坏不 panic，
/// 降级空+warn）；G 票快照路整体退役后本函数沿用同一降级口径（ 零 panic）：
/// 打开/prepare/查询失败降级空集+warn——do_search 自然返回空结果=API 层诚实空响应
/// （空库≠错误，与 /api/search 同语义）。
pub(crate) fn load_chunks_live() -> Vec<(String, String, String, String, String, Vec<f32>)> {
    let conn = match Connection::open(kernel_db()) {
        Ok(c) => c,
        Err(e) => {
            log_event("warn", "graph_search",
                &format!("failed to open kernel.db, supporting corpus degraded to empty: {e}"));
            return vec![];
        }
    };
    let rows = conn.prepare("SELECT file,text,type,date,section,vector FROM chunks")
        .and_then(|mut st| st.query_map([], |r| Ok((
            r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?,
            r.get::<_, String>(3)?, r.get::<_, String>(4)?, blob_to_vec(&r.get::<_, Vec<u8>>(5)?),
        ))).map(|it| it.filter_map(row_ok).collect::<Vec<_>>()));
    match rows {
        Ok(v) => v,
        Err(e) => {
            log_event("warn", "graph_search",
                &format!("failed to load active chunks table, supporting corpus degraded to empty: {e}"));
            vec![]
        }
    }
}

// V7-3a：chunks 自包含（kernel.db）+ BM25 + 加权 RRF 混合检索 ----------

/// store.tokenize 的 Rust 直译：ASCII 标识符整 token（≥4，保护 SHA/类名/工单号），
/// 其余段落 jieba 分词，过滤空白。
pub(crate) fn tokenize_zh(text: &str) -> Vec<String> {
    use jieba_rs::Jieba;
    static JIEBA: std::sync::OnceLock<Jieba> = std::sync::OnceLock::new();
    let jieba = JIEBA.get_or_init(Jieba::new);
    let mut out = Vec::new();
    let mut rest = String::new();
    let mut last = 0usize;
    let bytes = text.as_bytes();
    let mut i = 0usize;
    // Scan ASCII identifier segments including internal dots flanked by alphanumerics
    // (preserves versions like 0.6.54, IPs like 192.0.2.10, and filenames like Cargo.toml).
    while i < bytes.len() {
        if bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'-' {
            let start = i;
            while i < bytes.len()
                && (bytes[i].is_ascii_alphanumeric()
                    || bytes[i] == b'_'
                    || bytes[i] == b'-'
                    || (bytes[i] == b'.'
                        && i > start
                        && i + 1 < bytes.len()
                        && bytes[i - 1].is_ascii_alphanumeric()
                        && bytes[i + 1].is_ascii_alphanumeric()))
            {
                i += 1;
            }
            if i - start >= 4 {
                if text[start..i].bytes().any(|b| b.is_ascii_alphanumeric()) {
                    let low = text[start..i].to_lowercase();
                    if low.contains('.') {
                        out.push(low.clone());
                        for seg in low.split('.') {
                            if seg.len() >= 4
                                && seg != low
                                && seg.bytes().any(|b| b.is_ascii_alphanumeric())
                            {
                                out.push(seg.to_string());
                            }
                        }
                    } else {
                        out.push(low);
                    }
                }
                rest.push_str(&text[last..start]);
                last = i;
            }
        } else {
            i += 1;
        }
    }
    rest.push_str(&text[last..]);
    for tok in jieba.cut(&rest, true) {
        if tok.chars().any(|c| c.is_alphanumeric()) {
            out.push(tok.to_string());
        }
    }
    out
}

/// file/section 字段词袋分词——两串以空格拼接后走 tokenize_zh（同口径：
/// ASCII 标识符整 token ≥4 + jieba）。空格保证 file/section 边界不跨串成词。
/// 驻留索引（build_tokens/incremental_upsert）与独立 bm25_top 共用本入口，杜绝两处口径漂移。
/// 例：file="-gitlog-工单1000003.md" → 含 "1000003" 整 token（工单号文件名承载场景）。
pub(crate) fn tokenize_field_bag(file: &str, section: &str) -> Vec<String> {
    let mut s = String::with_capacity(file.len() + section.len() + 1);
    s.push_str(file);
    s.push(' ');
    s.push_str(section);
    let mut out = tokenize_zh(&s);
    let mut seen: std::collections::HashSet<String> = out.iter().cloned().collect();
    let stem = file.strip_suffix(".md").unwrap_or(file);
    if stem.len() >= 10 && stem.is_char_boundary(10) {
        let prefix = &stem[..10];
        let pb = prefix.as_bytes();
        let is_ymd = pb[0].is_ascii_digit() && pb[1].is_ascii_digit()
            && pb[2].is_ascii_digit() && pb[3].is_ascii_digit()
            && pb[4] == b'-'
            && pb[5].is_ascii_digit() && pb[6].is_ascii_digit()
            && pb[7] == b'-'
            && pb[8].is_ascii_digit() && pb[9].is_ascii_digit()
            && (stem.len() == 10 || stem.as_bytes()[10] == b'-');
        if is_ymd && seen.insert(prefix.to_string()) {
            out.push(prefix.to_string());
        }
    }
    for seg in stem.split(['-', '_', '.']) {
        if seg.len() >= 4 && seg.bytes().any(|b| b.is_ascii_alphanumeric()) {
            let low = seg.to_lowercase();
            if seen.insert(low.clone()) {
                out.push(low);
            }
        }
    }
    out
}

/// Tight syntactic-only stopwords stripped on the BM25 query side so question boilerplate
/// does not drown out rare domain identifiers.
pub(crate) fn is_bm25_query_stopword(tok: &str) -> bool {
    let low = if tok.is_ascii() {
        std::borrow::Cow::Owned(tok.to_ascii_lowercase())
    } else {
        std::borrow::Cow::Borrowed(tok)
    };
    matches!(
        low.as_ref(),
        "的" | "得" | "地" | "了" | "着" | "过" | "是" | "在" | "有"
            | "吗" | "呢" | "啊" | "吧" | "嘛" | "呀"
            | "什么" | "哪些" | "哪个" | "哪" | "如何" | "怎么" | "怎样" | "为什么" | "为何" | "请问"
            | "关于" | "有关" | "针对" | "以及" | "或者" | "和" | "与" | "或" | "对" | "把" | "被" | "为"
            | "从" | "中" | "里" | "这" | "那" | "这个" | "那个" | "这项" | "这些" | "那些"
            | "之" | "其" | "于"
            | "the" | "is" | "are" | "was" | "were" | "been" | "have" | "has" | "had"
            | "does" | "did" | "can" | "could" | "would" | "should"
            | "of" | "to" | "in" | "for" | "on" | "with" | "from" | "about"
            | "into" | "over" | "under" | "between"
            | "what" | "how" | "why" | "when" | "where" | "who" | "which"
            | "that" | "this" | "there" | "their" | "your" | "our"
            | "and" | "or"
    )
}

/// Query-side BM25 tokenization with stopword filtering and empty-result fallback.
pub(crate) fn bm25_query_tokens(query: &str) -> Vec<String> {
    let raw = tokenize_zh(query);
    let filtered: Vec<String> = raw.iter().filter(|t| !is_bm25_query_stopword(t)).cloned().collect();
    if filtered.is_empty() { raw } else { filtered }
}

/// T0.1 检索耗时打点：五段计时（ms）——embed 查询向量 / load 全量载入 / scan 双路扫描 /
/// rerank 深度重排（仅记忆 deep 管道，chunk 路恒 0）/ fuse 融合排序+联想装配。
/// timing:true 时进 /api/search 响应，是后续所有索引优化的证据基础。
#[derive(Default, Clone, Copy)]
pub(crate) struct RetrievalTiming {
    pub(crate) embed_ms: f64, pub(crate) load_ms: f64, pub(crate) scan_ms: f64, pub(crate) rerank_ms: f64, pub(crate) fuse_ms: f64,
    // W2a：scan_ms 车道细分（向量路/bm25 路/entity 路，子和=scan_ms）——
    // do_hybrid_timed 主路有值；related 等其它计时链不分车道（恒 0，总耗时仍看 scan_ms）。
    // W2a 剖析证据前置：生产 timing 里把「向量扫描」从混合 scan_ms 中剥出来。
    pub(crate) vec_scan_ms: f64, pub(crate) bm25_scan_ms: f64, pub(crate) entity_scan_ms: f64,
    /// T2.1：本次向量路是否走 i8 量化+重打分（证据用，f32=false）
    pub(crate) i8_scan: bool,
    /// T2.3：是否命中常驻索引（load_ms≈戳查询耗时）
    pub(crate) resident: bool,
    /// T3.1：向量路是否走 HNSW 主路（影子退役后恒 false，字段与 "engine"
    /// 键保留=timing 形状零变化；回退锚=git ）
    pub(crate) engine_hnsw: bool,
    /// L2b③：影子 HNSW 双跑耗时（影子退役后恒 0，字段保留=timing/评测趋势
    /// 形状零变化）。历史叙述：shadow_compare 曾在 vec_scan_ms 计时截取之后执行，惰性
    /// 构建 ~1.6-1.9s 完全落在五段之外=「五段和 vs 墙钟」盲区，F1 起单独留痕并入
    /// total_ms 求和（构建更早在 F1 摘除，见影子存根 shadow_hnsw.rs）。
    pub(crate) shadow_ms: f64,
}

impl RetrievalTiming {
    pub(crate) fn ms(t0: std::time::Instant) -> f64 { t0.elapsed().as_secs_f64() * 1000.0 }
    pub(crate) fn merge(mut self, o: RetrievalTiming) -> RetrievalTiming {
        self.embed_ms += o.embed_ms; self.load_ms += o.load_ms; self.scan_ms += o.scan_ms;
        self.rerank_ms += o.rerank_ms; self.fuse_ms += o.fuse_ms;
        self.vec_scan_ms += o.vec_scan_ms; self.bm25_scan_ms += o.bm25_scan_ms;
        self.entity_scan_ms += o.entity_scan_ms;
        self.shadow_ms += o.shadow_ms;
        self.resident = self.resident || o.resident;
        self.engine_hnsw = self.engine_hnsw || o.engine_hnsw; self
    }
    pub(crate) fn to_json(self) -> serde_json::Value {
        let r = |x: f64| (x * 10.0).round() / 10.0;
        serde_json::json!({
            "embed_ms": r(self.embed_ms), "load_ms": r(self.load_ms), "scan_ms": r(self.scan_ms),
            "vec_scan_ms": r(self.vec_scan_ms), "bm25_scan_ms": r(self.bm25_scan_ms),
            "entity_scan_ms": r(self.entity_scan_ms),
            "rerank_ms": r(self.rerank_ms), "fuse_ms": r(self.fuse_ms),
            "shadow_ms": r(self.shadow_ms),
            "total_ms": r(self.embed_ms + self.load_ms + self.scan_ms + self.rerank_ms + self.fuse_ms + self.shadow_ms),
            "scan": if self.i8_scan { "i8" } else { "f32" },
            "resident": self.resident,
            "engine": if self.engine_hnsw { "hnsw" } else { "flat" },
        })
    }
}

/// BM25（Okapi k1=1.5 b=0.75，对齐 rank_bm25 默认）+ 加权 RRF 混合。
/// 权重与常量（vector 0.4 / bm25 0.6，每路 20，RRF_K=60）。
pub(crate) fn hybrid_search(query: String) {
    let results = do_hybrid(&query, 6, None, None, false, false);
    println!("== st-kernel hybrid（{query}）==");
    for (i, r) in results.iter().enumerate() {
        let snippet: String = r["text"].as_str().unwrap_or("").chars().take(50).collect();
        println!("{}. [{}] {:.4} {} | {snippet}…", i + 1,
                 r["lane"].as_str().unwrap_or(""), r["rrf"].as_f64().unwrap_or(0.0),
                 r["file"].as_str().unwrap_or(""));
    }
}

#[derive(Clone)]
pub(crate) struct ChunkRow {
    pub(crate) id: i64, pub(crate) file: String, pub(crate) section: String, pub(crate) ctype: String, pub(crate) date: String,
    pub(crate) text: String, pub(crate) vector: Vec<f32>,
    /// T2.1：int8 量化向量（对称量化，blob 头 4B LE f32 scale + dim×i8；None=f32 路旧行）
    pub(crate) vector_i8: Option<Vec<u8>>,
    /// alias 源文本（chunks.alias_tokens 列，笔记标题词面按 '\n' 连接，''=无）。
    /// 仅进 bm25 词袋（build_tokens/incremental_upsert，tf=1 set 语义）；不进 text/判定 blob/向量路。
    pub(crate) alias: String,
}

/// T2.1：f32 向量 → int8 blob（scale = max|v|/127 对称量化，头部自带 scale 免加列）
pub(crate) fn vec_to_i8_blob(v: &[f32]) -> Vec<u8> {
    let max_abs = v.iter().fold(0.0f32, |m, x| m.max(x.abs()));
    let scale = if max_abs > 0.0 { max_abs / 127.0 } else { 1.0 };
    let mut out = Vec::with_capacity(4 + v.len());
    out.extend_from_slice(&scale.to_le_bytes());
    for x in v {
        out.push((x / scale).round().clamp(-127.0, 127.0) as i8 as u8);
    }
    out
}

/// 候选 id 批量回查 f32 全维向量精排（FlatIndex i8 路与 T2.4 影子共用的同口径重打分）
/// W4 维度守卫：维度不符候选不参与精排（汇总 warn 每轮一条）。重嵌衔接（既有机制，
/// 未新造通道）：语料重导入按 sha256 sig 变更重嵌、i8_backfill 自 f32 重写量化 blob、
/// refresh_kernel memories 步异文重嵌——旧维行待上述通道补新维向量。
pub(crate) fn rescore_f32_conn(conn: &Connection, qv: &[f32], cands: Vec<(i64, f64)>, top_n: usize) -> Vec<(i64, f64)> {
    let ids: Vec<i64> = cands.iter().map(|(id, _)| *id).collect();
    if ids.is_empty() { return vec![]; }
    let ph = vec!["?"; ids.len()].join(",");
    let mut vmap: std::collections::HashMap<i64, Vec<f32>> = std::collections::HashMap::new();
    // 回查失败旧实现静默空 vmap=全部候选弃权、向量车道无声空结果
    // 无任何观测——补一条 info 级失败日志（失败才记，稳态零噪声；Lane 空结果可观测）。
    match conn.prepare(&format!("SELECT id, vector FROM chunks WHERE id IN ({ph})")) {
        Ok(mut st) => match st.query_map(rusqlite::params_from_iter(ids.iter()), |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?))
        }) {
            Ok(it) => { for (id, blob) in it.filter_map(row_ok) { vmap.insert(id, blob_to_vec(&blob)); } }
            Err(e) => log_event("info", "index",
                &format!("rescore lookup failed, vector/shadow lanes degraded to empty for this round ({} candidates dropped): {e}", ids.len())),
        },
        Err(e) => log_event("info", "index",
            &format!("rescore lookup prepare failed, vector/shadow lanes degraded to empty for this round ({} candidates dropped): {e}", ids.len())),
    }
    let mut stale = 0usize;
    let mut precise: Vec<(i64, f64)> = cands.into_iter()
        .filter_map(|(id, _)| match vmap.get(&id) {
            // W4 维度守卫：f32 全维向量维≠查询维的候选弃权——cosine zip 截断会静默
            // 部分余弦（有界失真，留档见 cosine 处），i8 粗扫 0 分混进池的旧维行在此拦下。
            // 空向量行维持既有 0 分行为（i8 模式行 f32 列本就为空，不误伤）。
            Some(v) if !v.is_empty() && v.len() != qv.len() => { stale += 1; None }
            Some(v) => Some((id, cosine(qv, v) as f64)),
            None => None,
        })
        .collect();
    if stale > 0 {
        // 每轮（每次精排调用）最多一条汇总，防刷屏；重嵌衔接见函数头注
        log_event("warn", "index", &format!(
            "0.6.86 W4 dimension guard: rescore dropped {stale} stale-dim candidates (query dim {}), awaiting refresh re-embed", qv.len()));
    }
    precise.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap());
    precise.into_iter().take(top_n).collect()
}

/// T2.2：MRL 截断路——查询取前 dims 维重归一化，doc 取 i8 前缀并除前缀范数（前缀非单位向量）。
/// 返回正确余弦近似；粗扫后仍走 f32 全维重打分（实验口径：512 粗筛+1024 精排）。
pub(crate) fn cosine_i8_prefix(q: &[f32], blob: &[u8], dims: usize) -> f64 {
    if blob.len() < 4 + dims || q.len() < dims { return 0.0; }
    let scale = f32::from_le_bytes([blob[0], blob[1], blob[2], blob[3]]);
    let mut dot = 0.0f32;
    let mut ssq = 0.0f32;
    for i in 0..dims {
        let d = (blob[4 + i] as i8) as f32;
        dot += q[i] * d;
        ssq += d * d;
    }
    let norm = (ssq.sqrt() * scale) as f64;
    if norm <= 0.0 { 0.0 } else { ((dot * scale) as f64) / norm }
}

/// T2.2 采纳：512 维前缀量化（scale 按前缀幅值计算——存储减半，粗筛数学与运行时截断一致）
pub(crate) fn vec_to_i8_blob_prefix(v: &[f32], dims: usize) -> Vec<u8> {
    let d = dims.min(v.len());
    vec_to_i8_blob(&v[..d])
}

/// 量化向量与已归一化 f32 查询的点积（= dot(q, dequant(d))；scale 逐行参与排序）
pub(crate) fn dot_i8(q: &[f32], blob: &[u8]) -> f64 {
    if blob.len() < 5 || blob.len() != 4 + q.len() { return 0.0; } // 维度不符/空防御
    let scale = f32::from_le_bytes([blob[0], blob[1], blob[2], blob[3]]);
    let mut s = 0.0f32;
    for (i, qv) in q.iter().enumerate() {
        s += *qv * (blob[4 + i] as i8 as f32);
    }
    (s * scale) as f64
}

/// T1.1：检索索引层可插拔 trait——阶段二 Flat 常驻/int8/HNSW 影子的接缝。
/// scan 返回 (chunk_id, 原始分)，RRF 融合仍由 do_hybrid 统一执行（融合逻辑不动）。
/// space 在构造期过滤（FlatIndex 按 space 装载行），scan 的 space 参数留作多空间视图索引用。
/// incremental_upsert/rebuild_if_needed 供常驻索引与 HNSW 图退化对冲；无状态 Flat 为 no-op。
pub(crate) trait RetrievalIndex {
    /// 向量路：余弦扫描 top_n。G1-fix-C：签名 &mut→&self——扫描函数体纯只读（&mut 是
    /// 历史遗留），Arc 快照下并发检索共享 &self；每请求 MRL 截断维消费实例内 mrl_dims
    /// （生产常驻路经 vector_scan_mrl 参数直传，见 do_hybrid_timed）。
    /// 同款 lib 画像豁免：生产常驻路已改走 vector_scan_mrl，本 trait 面 API
    /// 仅测试消费（related 词袋语义锚）。
    #[allow(dead_code)]
    fn vector_scan(&self, query_vec: &[f32], top_n: usize, space: Option<&str>) -> Vec<(i64, f64)>;
    /// 文本路：BM25 扫描 top_n（G1-fix-C 同上 &mut→&self，函数体零改动）
    fn text_scan(&self, query: &str, top_n: usize, space: Option<&str>) -> Vec<(i64, f64)>;
    /// 增量写入（常驻索引消化 ingest/裁决产生的新块）
    /// F2 起无生产调用方（resident_notify_file 的文件级增量同步退役——重装归后台
    /// resident_reload_once 全量装载，不做增量分词）；保留为 trait 面 API+测试消费
    /// （related/alias 词袋语义锚），同款 lib 画像豁免。
    #[allow(dead_code)]
    fn incremental_upsert(&mut self, rows: &[ChunkRow]);
    /// 变更阈值触发全量重建（HNSW 增量删除产生不可达点的对冲）
    #[allow(dead_code)] // trait 面 API 暂无调用方（FlatIndex 实现在位）
    fn rebuild_if_needed(&mut self) -> bool;
    /// 内存/条目自检报告（对账与治理面板用）
    fn memory_report(&self) -> serde_json::Value;
}

/// -泛名：泛文件名判定——readme/index/config 等通用名的 file token 无区分度，
/// 字段加权须乘抑制（席E 网格 W≥0.8 的 -5/-6 反噬源）。纯小写基名匹配 O(1) 表。
pub(crate) fn generic_filename_damp(file: &str) -> f64 {
    let base = file.rsplit(['/']).next().unwrap_or(file);
    let stem = base.split('.').next().unwrap_or(base).to_lowercase();
    const GENERIC: &[&str] = &[
        "readme", "index", "main", "config", "settings", "test", "tests", "spec",
        "schema", "dump", "export", "backup", "notes", "draft", "template",
        "sample", "example", "changelog", "todo", "tmp", "temp", "log", "data",
    ];
    if GENERIC.contains(&stem.as_str()) { 0.25 } else { 1.0 }
}

/// W5-次级：向量路并行分块打分——行级独立，
/// std:thread:scope 共享只读引用零拷贝零新依赖；块序拼接保行序 → 下游排序结果
/// 与串行逐位一致（语义零变化）。小库（<4096 行）不值得线程开销走串行。
pub(crate) fn par_score_rows(rows: &[ChunkRow], f: impl Fn(&ChunkRow) -> Option<(i64, f64)> + Sync + Send)
    -> (Vec<(i64, f64)>, usize) {
    let nt = std::thread::available_parallelism().map(|n| n.get().min(8)).unwrap_or(1);
    if rows.len() < 4096 || nt <= 1 {
        let mut out = Vec::with_capacity(rows.len());
        let mut skipped = 0usize;
        for r in rows { match f(r) { Some(v) => out.push(v), None => skipped += 1 } }
        return (out, skipped);
    }
    let chunk = rows.len().div_ceil(nt);
    let mut out = Vec::with_capacity(rows.len());
    let mut skipped = 0usize;
    std::thread::scope(|s| {
        let hs: Vec<_> = rows.chunks(chunk).map(|c| {
            let f = &f;   // 借用共享，move 进 spawn 的是引用（f: Sync 成立即可跨线程）
            s.spawn(move || {
                let mut v = Vec::with_capacity(c.len());
                let mut sk = 0usize;
                for r in c { match f(r) { Some(x) => v.push(x), None => sk += 1 } }
                (v, sk)
            })
        }).collect();
        for h in hs {
            if let Ok((v, sk)) = h.join() { out.extend(v); skipped += sk; }
        }
    });
    (out, skipped)
}

/// T1.2/T2.1：FlatIndex——线性扫 trait 实现。i8 就绪（列存在且回填完）自动切量化扫描
/// + top 候选 f32 重打分；否则 f32 全量路（过渡期保持原有行为）。查询即弃（常驻留 T2.3）。
pub(crate) struct FlatIndex {
    pub(crate) rows: Vec<ChunkRow>,
    pub(crate) space: Option<String>,
    pub(crate) i8_mode: bool,
    /// G1-fix-C：重打分按候选 id 回查 f32 用连接。Arc 快照化后并发检索共享同一实例，
    /// rusqlite Connection !Sync（语句缓存等内部状态查询时变异，并发共用同一句柄=数据
    /// 竞争）——方法级 Mutex 串行化（规范许可简化：细粒度、方法级、绝不跨嵌入/await；
    /// 持锁窗=单次 SQL 毫秒级）。除本字段外快照其余字段构造后纯只读。
    pub(crate) conn: std::sync::Mutex<Connection>,
    /// T2.2 实验：MRL 截断维度（None=全维；查询截断+重归一化，doc 取 i8 前缀余弦）。
    /// G1-fix-C 起：Arc 快照对检索严格只读，常驻路每请求 mrl 经 vector_scan_mrl 参数
    /// 直传（不再 set_mrl 改共享快照）；本字段仅 trait 兼容面（Owned 即弃实例/测试）消费
    /// 同款 lib 画像豁免（trait vector_scan 测试面消费，lib 构建判 dead）。
    #[allow(dead_code)]
    pub(crate) mrl_dims: Option<usize>,
    /// T2.3：数据戳（常驻失效判定；即弃实例不维护）
    pub(crate) stamp: (i64, i64),
    /// T2.3b：驻留分词——词表 intern（String→u32）+ 每块 u32 序列 + df/avgdl 预计算。
    /// 物化一次 ~33MB，换掉每检索 ~200MB 分词瞬时分配（RSS 滞留元凶）与 325ms 扫描大头。
    pub(crate) vocab: std::collections::HashMap<String, u32>,
    pub(crate) docs_tok: Vec<Vec<u32>>,
    pub(crate) df_tok: std::collections::HashMap<u32, u32>,
    pub(crate) avgdl: f64,
    /// 字段词袋驻留物化（file+section，与 docs_tok 平行同序）——
    /// 打分期零重复分词（T2.3b 既有纪律：查询期逐块 tokenize 正是当年 RSS/耗时元凶）。
    /// df_field/avgdl_field 在字段词料上独立统计（语义见 HybridParams.bm25_field_weight 公式）。
    /// 内存增量 ~每块 2-8 个 u32（file/section 短串），对 33MB 主词袋可忽略；
    /// 装载增量=每块多一次短串 tokenize_field_bag（jieba OnceLock 复用，远小于正文分词成本）。
    pub(crate) docs_field_tok: Vec<Vec<u32>>,
    pub(crate) df_field: std::collections::HashMap<u32, u32>,
    pub(crate) avgdl_field: f64,
    /// 语义近重复簇大小表（chunk id → 簇大小，含自身；无向量行=1）。随索引重建
    /// （FlatIndex:load / resident_notify_file 增量尾全量重算，不持久化——重建成本
    /// 亚秒级、远小于 build_tokens 全量分词；规范许可「随索引重建」口径）。
    pub(crate) proof: std::collections::HashMap<i64, u32>,
    /// bm25-trap 修复H8 簇代表表（chunk id → 簇代表 chunk id，簇内最小行下标=确定性；
    /// 无向量行=自身）。与 proof 同次归簇产出（零额外扫描），供 bm25 单路「同簇取最新」
    /// （bm25_dup_latest）判同簇——版本孪生对天然同簇，簇表是既有资产、bm25 路可达化。
    pub(crate) cluster_root: std::collections::HashMap<i64, i64>,
}

/// i8 粗扫后取 f32 精排的候选池倍数（top_n×4，至少 32——量化近似排序的召回安全垫）
pub(crate) const I8_RESCORE_FACTOR: usize = 4;
pub(crate) const I8_RESCORE_MIN: usize = 32;
/// T2.2 采纳的 MRL 截断维（评测 0 损失；写入侧同步截断存储减半）
pub(crate) const MRL_DIM: usize = 512;

/// W4 维度守卫（装配面）：装载时统计向量 blob 维度分布，非众数（库内主流维）行
/// 由扫描路跳过（vector_scan f32 路维度比对 / rescore_f32_conn 精排过滤 / i8 粗扫既有
/// dot_i8·cosine_i8_prefix 0 分防御），本函数只做一条汇总 warn 防刷屏。触发场景：
/// 嵌入模型升级（维度变化）后 forget_restore 恢复归档旧行 / 历史迁移行残留。
/// 重嵌衔接（既有机制，未新造通道）：语料重导入按 sha256 sig 变更重嵌、
/// i8_backfill 自 f32 重写量化 blob（不改维度语义）、refresh_kernel memories 步异文重嵌。
pub(crate) fn warn_dim_minority(rows: &[ChunkRow], i8_mode: bool) {
    let mut dist: std::collections::HashMap<usize, usize> = Default::default();
    for r in rows {
        // 有向量的行才计维：i8 路 blob 头 4B scale + dim×i8（len<5 视为无有效量化向量）；
        // f32 路 vector.len==0（NULL/空 blob 行）不计入——其 0 分行为与守卫无关
        let d = if i8_mode {
            r.vector_i8.as_ref().filter(|b| b.len() >= 5).map(|b| b.len() - 4)
        } else {
            (!r.vector.is_empty()).then_some(r.vector.len())
        };
        if let Some(d) = d { *dist.entry(d).or_insert(0) += 1; }
    }
    // 众数（并列取大维，确定性）；无任何有效向量行→直接返回不告警
    let mut entries: Vec<(usize, usize)> = dist.into_iter().collect();
    if entries.is_empty() { return; }
    entries.sort_by_key(|&(d, c)| (std::cmp::Reverse(c), std::cmp::Reverse(d)));
    let (major, major_cnt) = entries[0];
    let total: usize = entries.iter().map(|&(_, c)| c).sum();
    let minor = total - major_cnt;
    if minor > 0 {
        log_event("warn", "index", &format!(
            "0.6.86 W4 dimension guard: majority dim {major}, {minor} stale-dim vector rows excluded from vector scoring (awaiting refresh re-embed)"));
    }
}

impl FlatIndex {
    /// 装载链 fallible 内核——f32 路 prepare/查询失败收敛为
    /// Err(conn, 描述) 上抛（旧实现经 load_chunks_space 两处 expect panic，是 E2
    /// 「检索路径自此零 panic」承诺的残留缺口）。生产检索路径一律经 flat_for_search
    /// 消费 Err（do_hybrid_timed 降级空结果+warn）；FlatIndex:load 兼容入口降级空索引。
    /// 戳先于数据读——旧序（先 SELECT 行后 COUNT 戳）在两读之间
    /// 的跨进程写入会产生「戳含新写、数据无新写」的毫秒窗，窗内 g.stamp 与下轮实测相等，
    /// 常驻静默滞留旧数据不收敛；先读戳后读数据则窗内写入只引发一轮冗余重装（自然收敛）。
    pub(crate) fn try_load(conn: Connection, space: Option<&str>) -> Result<FlatIndex, (Connection, String)> {
        let stamp = chunks_stamp(&conn);
        let i8_mode = i8_ready(&conn, space);
        let rows = if i8_mode { load_chunks_i8_space(&conn, space) } else {
            match load_chunks_space(&conn, space) {
                Ok(r) => r,
                Err(e) => return Err((conn, e)),
            }
        };
        warn_dim_minority(&rows, i8_mode); // 0.6.86 W4：装载面维度分布巡检（一条汇总 warn）
        // 簇表随索引装配全量重算（策略/复杂度/挂点见 h8_build_proof 段首注释；
        // 随索引重建为规范许可口径——重建成本可接受：无向量行 O(1)，有向量行走
        // 恒等归并+LSH 分桶+精确核验，22k 行亚秒级）
        let (proof, cluster_root) = h8_build_clusters(&rows, i8_mode);
        let mut ix = FlatIndex { rows, space: space.map(String::from), i8_mode,
                    conn: std::sync::Mutex::new(conn), mrl_dims: None, stamp,
                    proof, cluster_root,
                    vocab: Default::default(), docs_tok: vec![], df_tok: Default::default(), avgdl: 0.0,
                    docs_field_tok: vec![], df_field: Default::default(), avgdl_field: 0.0 };
        ix.build_tokens();
        Ok(ix)
    }

    /// 兼容入口（alias.rs 测试/诊断消费方）：签名不变、零 panic——装载失败降级
    /// 空索引+脏戳+warn（空结果可观察，行为与 kg_index_load 装载失败降级同口径）。
    /// 生产检索路径已改走 try_load（flat_for_search 消费 Err）——本入口仅测试/诊断
    /// 引用（同款 lib 画像豁免）。
    #[allow(dead_code)] // 测试（alias.rs/本文件）引用的活代码，lib 构建无生产调用方
    pub(crate) fn load(conn: Connection, space: Option<&str>) -> FlatIndex {
        match FlatIndex::try_load(conn, space) {
            Ok(ix) => ix,
            Err((conn, e)) => {
                log_event("warn", "index", &format!("FlatIndex load failed, degraded to empty index (dirty stamp will force reload on next round): {e}"));
                FlatIndex::empty(conn)
            }
        }
    }

    /// 空 FlatIndex 兜底（首载占位/兼容入口降级共用）——空行集+脏戳 (-1,-1)
    ///（flat_for_search 的强制重装分支据此下轮自愈）。conn 仅作结构持有：空行集无
    /// 候选，重打分/精排回查不会被触达。
    pub(crate) fn empty(conn: Connection) -> FlatIndex {
        FlatIndex { rows: vec![], space: None, i8_mode: false, conn: std::sync::Mutex::new(conn),
            mrl_dims: None, stamp: (-1, -1),
            proof: Default::default(), cluster_root: Default::default(),
            vocab: Default::default(), docs_tok: vec![], df_tok: Default::default(), avgdl: 0.0,
            docs_field_tok: vec![], df_field: Default::default(), avgdl_field: 0.0 }
    }
    /// T2.3b：全量分词物化（逐块 tokenize→intern→drop，每块瞬时 ~10KB 分配器复用——不产生全量滞留）
    pub(crate) fn build_tokens(&mut self) {
        let mut df_tok: std::collections::HashMap<u32, u32> = std::collections::HashMap::new();
        self.docs_tok = Vec::with_capacity(self.rows.len());
        for r in &self.rows {
            let toks = tokenize_zh(&r.text);
            // alias 词袋 append——笔记标题词面 → 块（桥接「标题概括语 query ↔
            // 标识符块」）。set 语义 tf=1：alias token 若已在
            // text 词袋或本 alias 串内已追加则不再追加（不推高既有 tf）；空 alias 零成本跳过。
            // alias token 计入 dl/df/avgdl（与 E2 沙箱模拟「alias 前置入 text」词料口径一致，
            // 证据）。打分公式（text_scan）零改动。
            let alias_toks = if r.alias.is_empty() { Vec::new() } else { tokenize_zh(&r.alias) };
            let mut ids: Vec<u32> = Vec::with_capacity(toks.len() + alias_toks.len());
            let mut seen: std::collections::HashSet<u32> = std::collections::HashSet::new();
            for t in toks {
                let next = self.vocab.len() as u32 + 1;
                let id = *self.vocab.entry(t).or_insert(next);
                ids.push(id);
                if seen.insert(id) { *df_tok.entry(id).or_insert(0) += 1; }
            }
            for t in alias_toks {
                let next = self.vocab.len() as u32 + 1;
                let id = *self.vocab.entry(t).or_insert(next);
                if seen.insert(id) { ids.push(id); *df_tok.entry(id).or_insert(0) += 1; }
            }
            self.docs_tok.push(ids);
        }
        let n = self.docs_tok.len().max(1) as f64;
        self.avgdl = self.docs_tok.iter().map(|d| d.len() as f64).sum::<f64>() / n;
        self.df_tok = df_tok;
        // 字段词袋（file+section）同步物化——共享 vocab intern，df/avgdl 字段语料独立统计。
        // 与 docs_tok 平行同序（zip 截断防御语义不变）。
        let mut df_field: std::collections::HashMap<u32, u32> = std::collections::HashMap::new();
        self.docs_field_tok = Vec::with_capacity(self.rows.len());
        for r in &self.rows {
            let toks = tokenize_field_bag(&r.file, &r.section);
            let mut ids: Vec<u32> = Vec::with_capacity(toks.len());
            let mut seen: std::collections::HashSet<u32> = std::collections::HashSet::new();
            for t in toks {
                let next = self.vocab.len() as u32 + 1;
                let id = *self.vocab.entry(t).or_insert(next);
                ids.push(id);
                if seen.insert(id) { *df_field.entry(id).or_insert(0) += 1; }
            }
            self.docs_field_tok.push(ids);
        }
        let nf = self.docs_field_tok.len().max(1) as f64;
        self.avgdl_field = self.docs_field_tok.iter().map(|d| d.len() as f64).sum::<f64>() / nf;
        self.df_field = df_field;
    }
    /// Shared i8/f32 vector scorer supporting both full parallel scans (`indices = None`)
    /// and bounded subset scans (`indices = Some(...)`, e.g. temporal or provenance lanes).
    fn vector_score_subset(
        &self,
        qv: &[f32],
        mrl_dims: Option<usize>,
        indices: Option<&[usize]>,
        top_n: usize,
        positive_only: bool,
    ) -> Vec<(i64, f64)> {
        if top_n == 0 || qv.is_empty() {
            return vec![];
        }
        if self.i8_mode {
            let scorer: Box<dyn Fn(&[u8]) -> f64 + Sync> = match mrl_dims {
                Some(d) if d > 0 && d < qv.len() => {
                    let mut prefix = qv[..d].to_vec();
                    let n = prefix.iter().map(|x| x * x).sum::<f32>().sqrt();
                    if n > 0.0 { for x in &mut prefix { *x /= n; } }
                    let qc = std::sync::Arc::new(prefix);
                    Box::new(move |b: &[u8]| cosine_i8_prefix(&qc, b, d))
                }
                _ => Box::new(|b: &[u8]| dot_i8(qv, b)),
            };
            let mut lane = match indices {
                None => {
                    let (v, _sk) = par_score_rows(self.rows.as_slice(), |r| {
                        Some((r.id, match &r.vector_i8 { Some(b) => scorer(b), None => 0.0 }))
                    });
                    v
                }
                Some(idxs) => idxs
                    .iter()
                    .filter(|&&i| i < self.rows.len())
                    .filter_map(|&i| {
                        let r = &self.rows[i];
                        let s = r.vector_i8.as_ref().map(|b| scorer(b)).unwrap_or(0.0);
                        if !positive_only || s > 0.0 { Some((r.id, s)) } else { None }
                    })
                    .collect(),
            };
            let pool = (top_n * I8_RESCORE_FACTOR).max(I8_RESCORE_MIN).min(lane.len());
            if pool < lane.len() {
                lane.select_nth_unstable_by(pool, |a, b| {
                    b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal)
                });
                lane.truncate(pool);
            }
            lane.sort_by(|a, b| {
                b.1.partial_cmp(&a.1)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| a.0.cmp(&b.0))
            });
            let rescored = self.rescore_f32(qv, lane, top_n);
            return if positive_only {
                rescored.into_iter().filter(|(_, s)| *s > 0.0).collect()
            } else {
                rescored
            };
        }
        let (mut lane, stale) = match indices {
            None => par_score_rows(self.rows.as_slice(), |r| {
                if !r.vector.is_empty() && r.vector.len() != qv.len() { return None; }
                Some((r.id, cosine(qv, &r.vector) as f64))
            }),
            Some(idxs) => {
                let mut v = Vec::with_capacity(idxs.len());
                let mut skipped = 0usize;
                for &i in idxs {
                    if i >= self.rows.len() { continue; }
                    let r = &self.rows[i];
                    if !r.vector.is_empty() && r.vector.len() != qv.len() {
                        skipped += 1;
                        continue;
                    }
                    let s = cosine(qv, &r.vector) as f64;
                    if !positive_only || s > 0.0 {
                        v.push((r.id, s));
                    }
                }
                (v, skipped)
            }
        };
        if stale > 0 && indices.is_none() {
            log_event("warn", "index", &format!(
                "0.6.86 W4 dimension guard: {} vector rows dim != query dim {}, skipping vector lane this round (awaiting refresh re-embed)",
                stale, qv.len()));
        }
        lane.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.0.cmp(&b.0))
        });
        lane.truncate(top_n);
        lane
    }

    /// G1-fix-C：每请求 MRL 截断维直传入口（Arc 快照只读纪律——原 set_mrl+读字段的
    /// 写读对消亡；trait vector_scan 委托本入口时读 self.mrl_dims 兼容旧 3 参调用面）。
    pub(crate) fn vector_scan_mrl(&self, qv: &[f32], top_n: usize, _space: Option<&str>,
                                  mrl_dims: Option<usize>) -> Vec<(i64, f64)> {
        self.vector_score_subset(qv, mrl_dims, None, top_n, false)
    }
    /// 融合/装配阶段的行数据访问（entity 路/freshness 回落/结果构建）
    pub(crate) fn rows(&self) -> &[ChunkRow] { &self.rows }
    /// i8 重打分：候选 id 批量回查 f32 向量精排（量化近似兜底，配重打分召回 94-99%）。
    /// G1-fix-C：conn 为快照内方法级 Mutex——消费点（rescore/戳查询）锁窗=单次 SQL
    /// 毫秒级（历史例外注记：影子 shadow_compare 调用点曾锁覆盖函数全程，
    /// 影子退役后该宽锁窗形态不复存在，收窄留池的声明随之失效）。
    /// 绝不跨嵌入/await（锁纪律见 conn 字段注）。
    pub(crate) fn rescore_f32(&self, qv: &[f32], cands: Vec<(i64, f64)>, top_n: usize) -> Vec<(i64, f64)> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        rescore_f32_conn(&conn, qv, cands, top_n)
    }
}

impl RetrievalIndex for FlatIndex {
    fn vector_scan(&self, qv: &[f32], top_n: usize, space: Option<&str>) -> Vec<(i64, f64)> {
        // G1-fix-C：委托固有入口（读实例 mrl_dims，兼容旧 3 参调用面零变化）
        self.vector_scan_mrl(qv, top_n, space, self.mrl_dims)
    }

    fn text_scan(&self, query: &str, top_n: usize, _space: Option<&str>) -> Vec<(i64, f64)> {
        // BM25（对齐 rank_bm25 Okapi 默认 k1=1.5 b=0.75 ε=0.25）——T2.3b 起消费驻留分词。
        // T3c：k1/b/会话降权改读 HybridParams（缺省=旧常量，零行为漂移）；
        // "-session-" 块（每日会话聚合日志）词覆盖天然占优压制蒸馏笔记，乘降权系数让位。
        // W=bm25_field_weight>0 时加 file/section 字段子得分
        // score = bm25_text + W × bm25_field（公式见 HybridParams.bm25_field_weight 注释）；
        // W=0 整段跳过——与 行为逐位一致（字段词袋只物化不打分，主分路径零改动）。
        // C1-③：打分核抽出为 bm25_score_all（逐字搬移）——off 单遍调用=
        // 原路径逐位一致；on 走 PRF 两遍（见 alias_expand_query 注）。
        let hp = hybrid_params();
        let mut q: Vec<u32> = bm25_query_tokens(query).iter()
            .filter_map(|t| self.vocab.get(t).copied()).collect();
        let mut scored = self.bm25_score_all(&q, &hp);
        // C1-③：alias 查询侧扩展（实验通道，缺省 off=零额外工作）。on 且有可用供给时
        // 才有第二遍：第一遍原始词袋窗口供给 alias token → 拼入查询词袋 → 第二遍以扩展
        // 词袋为终排。picked 无论 Some/None 都写线程留痕（防上一查询残留串场）。
        let mut picked: Option<Vec<String>> = None;
        if hp.alias_query_expand {
            if let Some((q2, toks)) = self.alias_expand_query(&q, &scored,
                    hp.alias_query_expand_docs, hp.alias_query_expand_terms) {
                // 留痕走响应字段（LAST_ALIAS_EXPAND → 命中行 alias_expand），不 log_event
                // 检索热路径不引 data_root 依赖（ 隔离守卫/单测口径），two_hop 的
                // log 在包装层同理不进 text_scan。
                q = q2;
                picked = Some(toks);
                scored = self.bm25_score_all(&q, &hp);
            }
        }
        LAST_ALIAS_EXPAND.with(|c| *c.borrow_mut() = picked);
        scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap());
        scored.into_iter().take(top_n).map(|(i, s)| (self.rows[i].id, s)).collect()
    }

    fn incremental_upsert(&mut self, rows: &[ChunkRow]) {
        // T2.3：常驻追加（新 ingest 块，分词同步入驻留表）；删除/改写由文件级 prune+戳校验兜底
        for r in rows {
            let toks = tokenize_zh(&r.text);
            // alias 词袋 append（与 build_tokens 同口径，set 语义 tf=1；dl 含 alias token）
            let alias_toks = if r.alias.is_empty() { Vec::new() } else { tokenize_zh(&r.alias) };
            let mut ids: Vec<u32> = Vec::with_capacity(toks.len() + alias_toks.len());
            let mut seen: std::collections::HashSet<u32> = std::collections::HashSet::new();
            for t in toks {
                let next = self.vocab.len() as u32 + 1;
                let id = *self.vocab.entry(t).or_insert(next);
                ids.push(id);
                if seen.insert(id) { *self.df_tok.entry(id).or_insert(0) += 1; }
            }
            for t in alias_toks {
                let next = self.vocab.len() as u32 + 1;
                let id = *self.vocab.entry(t).or_insert(next);
                if seen.insert(id) { ids.push(id); *self.df_tok.entry(id).or_insert(0) += 1; }
            }
            let dl = ids.len() as f64;
            // L10 修：增量均值首条失真——原 max(1) 钳位把空表当 1 条，
            // 首文档 avgdl=dl/2 且偏差永久带入（直到全量重建）。n=0 时 (0+dl)/1=dl 才是真均值。
            let n = self.docs_tok.len() as f64;
            self.avgdl = (self.avgdl * n + dl) / (n + 1.0);
            self.docs_tok.push(ids);
            // 字段词袋同步入驻留表（与 build_tokens 同口径，经 tokenize_field_bag 共享入口）
            let ftoks = tokenize_field_bag(&r.file, &r.section);
            let mut fids: Vec<u32> = Vec::with_capacity(ftoks.len());
            let mut fseen: std::collections::HashSet<u32> = std::collections::HashSet::new();
            for t in ftoks {
                let next = self.vocab.len() as u32 + 1;
                let id = *self.vocab.entry(t).or_insert(next);
                fids.push(id);
                if fseen.insert(id) { *self.df_field.entry(id).or_insert(0) += 1; }
            }
            let fdl = fids.len() as f64;
            // L10 同款（field 侧）：空表首条 fdl/2 失真，n=0 时真均值=fdl。
            let fn_ = self.docs_field_tok.len() as f64;
            self.avgdl_field = (self.avgdl_field * fn_ + fdl) / (fn_ + 1.0);
            self.docs_field_tok.push(fids);
            self.rows.push(r.clone());
        }
    }
    fn rebuild_if_needed(&mut self) -> bool { false }       // 无图结构：无需重建

    fn memory_report(&self) -> serde_json::Value {
        let vec_bytes: usize = self.rows.iter()
            .map(|r| r.vector_i8.as_ref().map_or(r.vector.len() * 4, |b| b.len())).sum();
        let text_bytes: usize = self.rows.iter().map(|r| r.text.len() + r.file.len()).sum();
        serde_json::json!({"kind": "flat", "chunks": self.rows.len(),
            "scan": if self.i8_mode { "i8+rescore" } else { "f32" },
            "vec_mb": (vec_bytes as f64 / 1048576.0 * 10.0).round() / 10.0,
            "text_mb": (text_bytes as f64 / 1048576.0 * 10.0).round() / 10.0,
            "resident": false, "space": self.space.clone().unwrap_or_default()})
    }
}

// ═══ C1-③：alias 查询侧供给前移实验通道（bext-direction-research 票表）═══
// 研究问题：alias 词进 bm25 查询侧扩展（叠加现块侧 tf=1 灌袋）是否优于现状。oracle 上限
// b2（query+gold 块 alias 注入）P1 治理后 23/31；生产可实现的供给器取 PRF 式——第一遍
// bm25 窗口内 top-K 正分文档的 chunks.alias_tokens（语料侧笔记标题词面，alias.rs 闸过滤）
// 聚合采纳 M 个拼入查询词袋重放。缺省 off=零行为变化（单遍打分原路径）；「替代」块侧
// 灌袋不做（会改缺省行为且块侧袋同时服务关闭态查询，实验证伪时可整体下线本通道）。

thread_local! {
    /// 最近一次 text_scan 的 alias 扩展留痕（Some=已扩展词表；每次调用先写后读、
    /// 同线程顺序语义）。do_hybrid_timed 装配段 take 消费，附到命中行 alias_expand
    /// 字段——two_hop/expanded 同类出处留痕（trim_slim_hits 黑名单不含，trim 后幸存）。
    static LAST_ALIAS_EXPAND: std::cell::RefCell<Option<Vec<String>>> =
        const { std::cell::RefCell::new(None) };
}

/// 取走最近一次 text_scan 的扩展留痕（同线程消费一次即清，防跨查询残留）
fn take_alias_expand() -> Option<Vec<String>> {
    LAST_ALIAS_EXPAND.with(|c| c.borrow_mut().take())
}

/// C1-③ 泛词闸：候选扩展 token 排除条件=语料 df 占比 >1% 且绝对 df ≥32（合取）。
/// 测试/日志/工单类泛词不进查询面（ 驼峰拆分类负收益前科的噪声防线）；大库（66k
/// chunks）看占比（1%≈df>660），小空间索引看绝对量（32）——纯相对闸会把小语料全量
/// 误杀、令通道在小空间永久失活，故取合取。alias 生成闸（title_df_max=10）管标题侧，
/// 本闸管 chunk 语料侧，双闸独立。
const ALIAS_EXPAND_DF_FRAC_MAX: f64 = 0.01;
/// C1-③ 泛词闸绝对下限（见上注）
const ALIAS_EXPAND_DF_ABS_MIN: u32 = 32;

impl FlatIndex {
    /// Single-row Okapi BM25 + optional field score used by both global scan and temporal window scan.
    fn bm25_score_row(&self, i: usize, q: &[u32], hp: &HybridParams) -> f64 {
        let n_docs = self.docs_tok.len() as f64;
        let avgdl = self.avgdl;
        let avgdl_field = self.avgdl_field;
        let d = &self.docs_tok[i];
        let row = &self.rows[i];
        let mut s = 0.0;
        for &qt in q {
            let df_t = *self.df_tok.get(&qt).unwrap_or(&0) as f64;
            if df_t == 0.0 { continue; }
            let idf = ((n_docs - df_t + 0.5) / (df_t + 0.5) + 1.0).ln();
            let tf = d.iter().filter(|&&t| t == qt).count() as f64;
            s += idf * tf * (hp.bm25_k1 + 1.0)
                / (tf + hp.bm25_k1 * (1.0 - hp.bm25_b + hp.bm25_b * d.len() as f64 / avgdl));
        }
        if hp.bm25_field_weight != 0.0 {
            if let Some(dfield) = self.docs_field_tok.get(i) {
                let mut f = 0.0;
                for &qt in q {
                    let df_f = *self.df_field.get(&qt).unwrap_or(&0) as f64;
                    if df_f == 0.0 { continue; }
                    let tf = dfield.iter().filter(|&&t| t == qt).count() as f64;
                    if tf == 0.0 { continue; }
                    let idf = ((n_docs - df_f + 0.5) / (df_f + 0.5) + 1.0).ln();
                    f += idf * tf * (hp.bm25_k1 + 1.0)
                        / (tf + hp.bm25_k1
                            * (1.0 - hp.bm25_b + hp.bm25_b * dfield.len() as f64 / avgdl_field));
                }
                let damp = if hp.field_generic_penalty != 1.0 {
                    hp.field_generic_penalty
                        + (1.0 - hp.field_generic_penalty) * generic_filename_damp(&row.file)
                } else { 1.0 };
                s += hp.bm25_field_weight * f * damp;
            }
        }
        if hp.session_dump_penalty != 1.0 && row.file.contains("-session-") {
            s *= hp.session_dump_penalty;
        }
        s
    }

    /// C1-③：text_scan 打分核（原 text_scan 内循环逐字搬移，单一出处供 off 单遍/on
    /// 双遍复用）。返回未排序 (docs_tok 下标, 得分)；zip 防御语义与原实现一致。
    fn bm25_score_all(&self, q: &[u32], hp: &HybridParams) -> Vec<(usize, f64)> {
        let len = self.docs_tok.len().min(self.rows.len());
        (0..len).map(|i| (i, self.bm25_score_row(i, q, hp))).collect()
    }

    /// Subset-scoped hybrid (BM25 + vector RRF) recall over a restricted set of row indices
    /// (shared by the H7 temporal window lane and the L1-to-L0 provenance file lane).
    pub(crate) fn hybrid_subset_scan(
        &self,
        bm25_query: &str,
        qv: Option<&[f32]>,
        mrl_dims: Option<usize>,
        subset_indices: &[usize],
        top_n: usize,
        hp: &HybridParams,
    ) -> Vec<(i64, f64)> {
        if subset_indices.is_empty() || top_n == 0 {
            return vec![];
        }
        let q: Vec<u32> = bm25_query_tokens(bm25_query)
            .iter()
            .filter_map(|t| self.vocab.get(t).copied())
            .collect();
        let mut bm25_hits: Vec<(i64, f64)> = if q.is_empty() {
            vec![]
        } else {
            let mut v: Vec<(i64, f64)> = subset_indices
                .iter()
                .filter(|&&i| i < self.docs_tok.len() && i < self.rows.len())
                .filter_map(|&i| {
                    let s = self.bm25_score_row(i, &q, hp);
                    if s > 0.0 { Some((self.rows[i].id, s)) } else { None }
                })
                .collect();
            v.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.0.cmp(&b.0)));
            v.truncate(top_n);
            v
        };

        let mut vec_hits: Vec<(i64, f64)> = match qv {
            Some(qv) if !qv.is_empty() => {
                self.vector_score_subset(qv, mrl_dims, Some(subset_indices), top_n, true)
            }
            _ => vec![],
        };

        let mut fused: std::collections::HashMap<i64, f64> = std::collections::HashMap::new();
        for (rank, (id, _)) in bm25_hits.drain(..).enumerate() {
            *fused.entry(id).or_insert(0.0) += hp.w_bm25 / (hp.rrf_k + rank as f64 + 1.0);
        }
        for (rank, (id, _)) in vec_hits.drain(..).enumerate() {
            *fused.entry(id).or_insert(0.0) += hp.w_vector / (hp.rrf_k + rank as f64 + 1.0);
        }
        let mut out: Vec<(i64, f64)> = fused.into_iter().collect();
        out.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.0.cmp(&b.0)));
        out.truncate(top_n);
        out
    }

    /// C1-③：PRF 式 alias 供给——第一遍窗口（scored 未排序）内取 top-K 正分文档，
    /// 聚合其 alias token（排除已在查询词袋/df 零/泛词闸外者），按（得分质量 Σ 降序、
    /// 词面升序 tie）取前 M。全确定性：窗口名次=稳定排序、得分按窗口名次序累加、
    /// tie 按词面字节序。无正分窗口/无可用 token → None（调用方跳过第二遍，
    /// 与关闭态返回值等价）。
    fn alias_expand_query(&self, q: &[u32], scored: &[(usize, f64)],
                          k_docs: u32, m_terms: u32) -> Option<(Vec<u32>, Vec<String>)> {
        if q.is_empty() { return None; }
        let mut ranked: Vec<(usize, f64)> = scored.to_vec();
        ranked.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap());
        let qset: std::collections::HashSet<u32> = q.iter().copied().collect();
        let n_docs = self.docs_tok.len() as f64;
        // token → (得分质量 Σ——按窗口名次序累加保 float 确定性, 供给文档数)
        let mut weight: std::collections::HashMap<String, f64> = Default::default();
        for &(di, s) in ranked.iter().take(k_docs as usize) {
            if !(s > 0.0) { break; }   // 降序窗口：零分档及之后无供给价值
            let Some(r) = self.rows.get(di) else { continue };  // zip 失配防御同 bm25_score_all
            for t in tokenize_zh(&r.alias) {
                let Some(&id) = self.vocab.get(&t) else { continue };
                if qset.contains(&id) { continue; }
                let df = *self.df_tok.get(&id).unwrap_or(&0) as f64;
                if df == 0.0 { continue; }
                // 泛词双闸（合取，见常量注）：占比与绝对量双高才排除
                if df / n_docs > ALIAS_EXPAND_DF_FRAC_MAX
                    && df as u32 >= ALIAS_EXPAND_DF_ABS_MIN { continue; }
                *weight.entry(t).or_insert(0.0) += s;
            }
        }
        if weight.is_empty() { return None; }
        let mut cands: Vec<(String, f64)> = weight.into_iter().collect();
        cands.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap().then_with(|| a.0.cmp(&b.0)));
        let picked: Vec<String> = cands.into_iter().take(m_terms as usize).map(|(t, _)| t).collect();
        if picked.is_empty() { return None; }
        let mut q2 = q.to_vec();
        for t in &picked {
            if let Some(&id) = self.vocab.get(t) { q2.push(id); }
        }
        Some((q2, picked))
    }
}

// ═══ ：语义近重复簇 → proof_count 第五乘法信号═══
// 「多份独立文档指向同一结论」是质量信号：索引期对全量行做近重复归簇（嵌入余弦 ≥0.97 互证），
// 每行 proof_count=所在簇大小（含自身，单例=1）；检索最终分组成区在新鲜度加权之后乘
// proof boost = 1 + α×(clamp(0.5 + ln(pc)/10, 0, 1) − 0.5)（hindsight 公式原样照抄，
// +5% 封顶在 pc≈e^5≈148——以代码口径为准， 已修正第一轮报告的「15 封顶」）。
// α=HybridParams.proof_alpha，缺省 0.0=关闭：定版与否由消融网格（0/0.1/0.2 × 50/150 题）
// 证据决定，纪律与 负结果参数同款——缺省零行为漂移，证据过双题集门槛才定版。
//
// 【归簇策略与复杂度】（H8 实施记录；O(n²) 朴素对撞在 2.2 万行上不可接受——三层策略）
// ① 恒等预归并 O(n)：量化 payload（或 f32 向量）逐位相同的行直接并簇——确定性嵌入
// 模型下同文本同向量，跨文件同文重复块是最大宗形态，零概率损失；
// ② simhash 符号 LSH 粗排：16 bit × 8 表、每超平面 8 个非零 ±1 维（splitmix64 固定
// 种子——同语料同结果，eval 可复现）。cos=0.97 的对每表同签概率
// (1−arccos(0.97)/π)^16≈0.267，8 表至少一表命中 ≈92%；哈希成本 O(n·128×8) 次累加
// （22k 行 ≈ 2.3e7 次，毫秒级）；
// ③ 精确核验：候选对全维量化余弦 ≥0.97 才并簇（h8_cos_i8：blob 头 scale 相消，
// cos=ia·ib/(|ia||ib|)，与 cosine_i8_prefix/dot_i8 同族数学）——无误并；
// 漏召（~8%/对）只使簇分裂、proof_count 偏小、boost 偏小（方向保守），且簇内
// 传递性由 union-find 补偿大部分单边漏召。候选对量 C 由基线相似度分布决定
// （本语料量级 1e6~1e7 对，核验 O(C·d) 亚秒级）；语料大面积互近的最坏情形退化为
// 局部稠密比对，同簇先跳过（恒等大簇防 O(k²) 重复核验）兜底。
// 挂点：FlatIndex:load（随索引重建——规范许可口径）+ resident_notify_file（i8 模式
// 增量后戳已对齐、不会触发整体重装，须在增量尾重算，否则新行 proof 恒 1）；space
// 检索即弃实例同经 load 重算。
//
// 【hindsight 教训注记——融合策略按用途分叉】hindsight 的凝练去重召回曾因 RRF 共识偏向把
// 「只在语义臂 #1 的近重复观察」平均出候选池而漏检（误建重复项），专门加了 interleave
// 轮询融合（旧版实现 L112-176，reranking="interleave" 仅挂去重召回）。书童未来若做簇内
// 去重展示：面向用户的召回与面向去重/比对的内部召回应分叉考虑融合策略，勿共用单一 RRF 口径。

/// 近重复互证阈值（嵌入余弦 ≥0.97，hindsight 去重阈值；在 i8 量化距离上近似度量）
pub(crate) const H8_NEAR_DUP_COS: f64 = 0.97;
/// LSH 位宽/表数/每超平面非零维（选择依据见段首策略注释；b=16×L=8：近重复对
/// 至少一表同签 ≈92%，无关对每行期望候选数百级——精度/成本平衡点）
pub(crate) const H8_LSH_BITS: usize = 16;
pub(crate) const H8_LSH_TABLES: usize = 8;
pub(crate) const H8_LSH_SPARSE: usize = 8;

/// 确定性 PRNG（splitmix64）——LSH 超平面随机源；固定常数保证跨进程/跨平台一致
/// （不引外部 rng 依赖，与全文件「手写 Value 手工解析不新增 serde」同款纪律）
pub(crate) fn h8_splitmix64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// 两条 i8 量化 payload 的余弦——blob 头 4B scale 相消：dequant(a)·dequant(b)/(|a||b|)
/// = ia·ib/(|ia||ib|)（scale>0 可除净），与 cosine_i8_prefix 同族数学。维数不同/零范数=0
/// （W4 维度守卫同口径：旧维行不互证，待 refresh 重嵌）
pub(crate) fn h8_cos_i8(a: &[u8], b: &[u8]) -> f64 {
    if a.is_empty() || a.len() != b.len() { return 0.0; }
    let (mut dot, mut na, mut nb) = (0i64, 0i64, 0i64);
    for i in 0..a.len() {
        let x = a[i] as i8 as i64;
        let y = b[i] as i8 as i64;
        dot += x * y;
        na += x * x;
        nb += y * y;
    }
    let denom = (na as f64).sqrt() * (nb as f64).sqrt();
    if denom <= 0.0 { 0.0 } else { dot as f64 / denom }
}

/// 参与归簇的行向量视图。i8 模式=量化 payload（去 4B scale 头）；f32 模式=原向量
/// （已 L2 归一化契约，见 cosine——f32 路点积即余弦）。无对应向量的行不入簇（设计）。
pub(crate) enum H8Vec<'a> {
    I8(&'a [u8]),
    F32(&'a [f32]),
}

impl<'a> H8Vec<'a> {
    pub(crate) fn dim(&self) -> usize {
        match self { H8Vec::I8(p) => p.len(), H8Vec::F32(v) => v.len() }
    }
    /// 全维余弦（维数不同/空=0；i8=量化近似——规范「用现有 i8 量化距离近似」口径，
    /// 量化噪声使 0.97 阈值边界有 ±~0.5% 抖动；f32=归一化点积契约）
    pub(crate) fn cosine_with(&self, other: &Self) -> f64 {
        match (self, other) {
            (H8Vec::I8(a), H8Vec::I8(b)) => h8_cos_i8(a, b),
            (H8Vec::F32(a), H8Vec::F32(b)) => {
                if a.len() != b.len() || a.is_empty() { return 0.0; }
                cosine(a, b) as f64
            }
            _ => 0.0, // i8/f32 混模不互证（同一索引实例只会出现一种模式，防御口径）
        }
    }
}

/// 恒等预归并键（借用视图免拷贝）。f32 以 to_bits 相等为准（−0.0/0.0 与 NaN 位型
/// 差异=不同键，落入 LSH+核验兜底，不影响 0.97 精确核验）
pub(crate) enum H8Key<'a> {
    I8(&'a [u8]),
    F32(&'a [f32]),
}
impl<'a> PartialEq for H8Key<'a> {
    fn eq(&self, o: &Self) -> bool {
        match (self, o) {
            (H8Key::I8(a), H8Key::I8(b)) => a == b,
            (H8Key::F32(a), H8Key::F32(b)) => {
                a.len() == b.len()
                    && a.iter().zip(b.iter()).all(|(x, y)| x.to_bits() == y.to_bits())
            }
            _ => false,
        }
    }
}
impl<'a> Eq for H8Key<'a> {}
impl<'a> std::hash::Hash for H8Key<'a> {
    fn hash<H: std::hash::Hasher>(&self, st: &mut H) {
        match self {
            H8Key::I8(a) => { 0u8.hash(st); a.hash(st); }
            H8Key::F32(a) => {
                1u8.hash(st);
                for x in *a { x.to_bits().hash(st); }
            }
        }
    }
}

/// union-find find（路径减半）。连通分量与并查顺序无关（簇大小=边集分量大小）——确定性。
pub(crate) fn h8_find(p: &mut [usize], mut x: usize) -> usize {
    while p[x] != x { p[x] = p[p[x]]; x = p[x]; }
    x
}

/// union-find 合并（按大小挂树，防链退化）
pub(crate) fn h8_union(p: &mut [usize], sz: &mut [u32], a: usize, b: usize) {
    let (ra, rb) = (h8_find(p, a), h8_find(p, b));
    if ra == rb { return; }
    if sz[ra] < sz[rb] { p[ra] = rb; sz[rb] += sz[ra]; } else { p[rb] = ra; sz[ra] += sz[rb]; }
}

/// 一行在 8 张 LSH 表的签名。超平面 (t,bit) 复用预生成随机数——同维行共享同一
/// 超平面函数（签名可比性成立）；不同维行各自 %d 解释维下标，核验层兜底不误并。
/// 第 r 个随机数：低 1 位=权重符号，高位 %d=维下标。
pub(crate) fn h8_sigs_of(v: &H8Vec, rands: &[[u64; H8_LSH_SPARSE]; H8_LSH_TABLES * H8_LSH_BITS])
    -> [u64; H8_LSH_TABLES] {
    let d = v.dim().max(1);
    let mut sigs = [0u64; H8_LSH_TABLES];
    for t in 0..H8_LSH_TABLES {
        let mut sig = 0u64;
        for bit in 0..H8_LSH_BITS {
            let plane = &rands[t * H8_LSH_BITS + bit];
            let pos = match v {
                H8Vec::I8(p) => {
                    let mut a: i64 = 0;
                    for r in plane {
                        let w = p[(*r as usize) % d] as i8 as i64;
                        a += if *r & 1 == 1 { w } else { -w };
                    }
                    a >= 0
                }
                H8Vec::F32(w) => {
                    let mut a: f32 = 0.0;
                    for r in plane {
                        let wv = w[(*r as usize) % d];
                        a += if *r & 1 == 1 { wv } else { -wv };
                    }
                    a >= 0.0
                }
            };
            if pos { sig |= 1u64 << bit; }
        }
        sigs[t] = sig;
    }
    sigs
}

/// 全量行近重复归簇 → {chunk id → 簇大小}（含自身；无向量行不入簇恒 1）。
/// 策略/复杂度/挂点见段首注释。proof_count 赋予簇内全部成员（书童无凝练层、无「簇代表行」，
/// 任一成员被检出都由 n 份互证背书——与 hindsight 单行 proof_count 的语义对齐点）。
#[allow(dead_code)] // 仅供测试或独立二进制使用。
pub(crate) fn h8_build_proof(rows: &[ChunkRow], i8_mode: bool) -> std::collections::HashMap<i64, u32> {
    h8_build_clusters(rows, i8_mode).0
}

/// bm25-trap 修复归簇核心——一次 union-find 同产 (id→簇大小, id→簇代表)。
/// 簇代表=簇内最小行下标的块（行序=装载序，确定性），供 bm25 单路「同簇取最新」
/// （bm25_dup_latest）判同簇；簇大小语义与 h8_build_proof 完全一致（薄包装零漂移）。
pub(crate) fn h8_build_clusters(rows: &[ChunkRow], i8_mode: bool)
    -> (std::collections::HashMap<i64, u32>, std::collections::HashMap<i64, i64>) {
    let mut out: std::collections::HashMap<i64, u32> =
        std::collections::HashMap::with_capacity(rows.len());
    // 行视图（None=无向量不入簇）；parent/sz 以行下标为节点
    let mut views: Vec<Option<H8Vec>> = Vec::with_capacity(rows.len());
    for r in rows {
        views.push(if i8_mode {
            r.vector_i8.as_ref().filter(|b| b.len() >= 5).map(|b| H8Vec::I8(&b[4..]))
        } else {
            (!r.vector.is_empty()).then(|| H8Vec::F32(&r.vector[..]))
        });
    }
    let mut parent: Vec<usize> = (0..rows.len()).collect();
    let mut sz: Vec<u32> = vec![1; rows.len()];
    if !views.iter().any(|v| v.is_some()) {
        let mut roots: std::collections::HashMap<i64, i64> =
            std::collections::HashMap::with_capacity(rows.len());
        for r in rows { out.insert(r.id, 1); roots.insert(r.id, r.id); }
        return (out, roots);
    }
    // ① 恒等预归并：同 payload/同向量直接并簇（同文本同向量的跨文件重复，O(n) 完整无概率损失）
    {
        let mut seen: std::collections::HashMap<H8Key, usize> = std::collections::HashMap::new();
        for (i, v) in views.iter().enumerate() {
            let Some(v) = v else { continue };
            let key = match v {
                H8Vec::I8(p) => H8Key::I8(p),
                H8Vec::F32(w) => H8Key::F32(w),
            };
            match seen.get(&key) {
                Some(&j) => h8_union(&mut parent, &mut sz, i, j),
                None => { seen.insert(key, i); }
            }
        }
    }
    // ② simhash LSH 分桶：预生成全部超平面原始随机数（固定种子，同语料同结果）
    let mut rands = [[0u64; H8_LSH_SPARSE]; H8_LSH_TABLES * H8_LSH_BITS];
    let mut seed: u64 = 0x4838_5EED_C0FF_EE00;
    for slot in rands.iter_mut() {
        for x in slot.iter_mut() { *x = h8_splitmix64(&mut seed); }
    }
    let mut buckets: std::collections::HashMap<(usize, u64), Vec<usize>> =
        std::collections::HashMap::new();
    for (i, v) in views.iter().enumerate() {
        let Some(v) = v else { continue };
        let sigs = h8_sigs_of(v, &rands);
        for t in 0..H8_LSH_TABLES {
            buckets.entry((t, sigs[t])).or_default().push(i);
        }
    }
    // ③ 桶内两两精确核验（同簇先跳过——恒等大簇防 O(k²) 重复核验；阈值精确无误并）
    for blist in buckets.into_values() {
        if blist.len() < 2 { continue; }
        for x in 0..blist.len() {
            for y in (x + 1)..blist.len() {
                let (i, j) = (blist[x], blist[y]);
                if h8_find(&mut parent, i) == h8_find(&mut parent, j) { continue; }
                let vi = views[i].as_ref().unwrap();
                let vj = views[j].as_ref().unwrap();
                if vi.cosine_with(vj) >= H8_NEAR_DUP_COS {
                    h8_union(&mut parent, &mut sz, i, j);
                }
            }
        }
    }
    // 簇大小写回 + 簇代表抽取：每行 proof_count=所在簇大小（含自身；无向量行=1）；
    // 代表=簇内最小行下标的块（行序=装载序，确定性），roots 供 bm25 单路判同簇
    let root_row: Vec<usize> = (0..rows.len()).map(|i| h8_find(&mut parent, i)).collect();
    let mut rep_row: std::collections::HashMap<usize, usize> = std::collections::HashMap::new();
    for (i, &rt) in root_row.iter().enumerate() {
        rep_row.entry(rt).and_modify(|e| { if i < *e { *e = i; } }).or_insert(i);
    }
    let mut roots: std::collections::HashMap<i64, i64> =
        std::collections::HashMap::with_capacity(rows.len());
    for (i, r) in rows.iter().enumerate() {
        out.insert(r.id, sz[root_row[i]]);
        roots.insert(r.id, rows[rep_row[&root_row[i]]].id);
    }
    (out, roots)
}

/// proof boost——hindsight 公式原样照抄：boost = 1 + α×(clamp(0.5+ln(pc)/10,0,1) − 0.5)。
/// pc=1 恰 1.0（单例零效应）；+5% 封顶在 pc≥e^5≈148.4（整数 pc 自 149 起触顶—— 修正
/// 口径，以代码为准非文档的 15）。α=0 恒等 1.0；检索挂点另有 alpha!=0 快速路径门控
/// （缺省逐位不变红线，见 do_hybrid_timed H8 注）。
pub(crate) fn h8_proof_boost(pc: u32, alpha: f64) -> f64 {
    let norm = (0.5 + (pc as f64).ln() / 10.0).clamp(0.0, 1.0);
    1.0 + alpha * (norm - 0.5)
}

#[cfg(test)]
pub(crate) mod h8_cluster_tests {
    use super::*;

    /// 测试行构造：f32 向量量化入库（i8 模式），文本互异（簇只由向量决定）
    pub(crate) fn h8_row(id: i64, v: &[f32]) -> ChunkRow {
        ChunkRow {
            id, file: format!("h8-{id}.md"), section: "s".into(), ctype: "doc".into(),
            date: String::new(), text: format!("h8 测试块 {id} 语料"), vector: vec![],
            vector_i8: Some(vec_to_i8_blob(v)), alias: String::new(),
        }
    }

    /// 测试行构造：f32 模式（i8_mode=false 路径），向量直接进 vector 列
    pub(crate) fn h8_row_f32(id: i64, v: &[f32]) -> ChunkRow {
        ChunkRow {
            id, file: format!("h8-{id}.md"), section: "s".into(), ctype: "doc".into(),
            date: String::new(), text: format!("h8 测试块 {id} 语料"), vector: v.to_vec(),
            vector_i8: None, alias: String::new(),
        }
    }

    /// 归一化（存库向量契约，见 cosine——点积即余弦）
    pub(crate) fn h8_norm(v: &[f32]) -> Vec<f32> {
        let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
        v.iter().map(|x| x / n).collect()
    }

    /// 确定性 n 维基向量（线性同余，不用外部 rng）
    pub(crate) fn h8_base_vec(n: usize, seed: u64) -> Vec<f32> {
        let mut s: u64 = seed;
        (0..n).map(|_| {
            s = s.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            ((s >> 33) % 2000) as f32 / 1000.0 - 1.0
        }).collect()
    }

    /// 近重复扰动：相邻 3 维各 +0.075 后归一化（入参为已归一化单位向量，64 维单维分量
    /// ~0.125 量级）。与基向量及相邻扰动的真余弦 ≈0.985-0.995，量化后仍 ≥0.97 且
    /// payload 必有变化（LSH 路径被真实覆盖，非恒等路径）
    pub(crate) fn h8_perturb3(v: &[f32], k: usize) -> Vec<f32> {
        let mut w = v.to_vec();
        for d in [k % w.len(), (k + 1) % w.len(), (k + 2) % w.len()] {
            w[d] += 0.075;
        }
        h8_norm(&w)
    }

    pub(crate) fn h8_payload(r: &ChunkRow) -> Vec<u8> {
        r.vector_i8.as_ref().unwrap()[4..].to_vec()
    }

    /// H8 核心：三行互相 ≥0.97 → 单簇 size=3；远行/无向量行=1（单例）
    #[test]
    pub(crate) fn h8_three_near_rows_form_one_cluster() {
        let base = h8_norm(&h8_base_vec(64, 0x4838));
        let far = h8_norm(&h8_base_vec(64, 0xBEEF));
        let rows = vec![
            h8_row(1, &base),
            h8_row(2, &h8_perturb3(&base, 0)),
            h8_row(3, &h8_perturb3(&base, 1)),
            h8_row(4, &far),
            ChunkRow {
                id: 5, file: "h8-5.md".into(), section: "s".into(), ctype: "doc".into(),
                date: String::new(), text: "无向量行".into(), vector: vec![],
                vector_i8: None, alias: String::new(),
            },
        ];
        // 构造前提自检（阈值边界上下的量化余弦实测）
        let (p1, p2, p3, p4) = (
            h8_payload(&rows[0]), h8_payload(&rows[1]),
            h8_payload(&rows[2]), h8_payload(&rows[3]),
        );
        assert!(h8_cos_i8(&p1, &p2) >= 0.97 && h8_cos_i8(&p1, &p3) >= 0.97
            && h8_cos_i8(&p2, &p3) >= 0.97, "测试构造前提：三行量化余弦须 ≥0.97");
        assert!(h8_cos_i8(&p1, &p4) < 0.97, "远行构造前提：量化余弦须 <0.97");
        let proof = h8_build_proof(&rows, true);
        assert_eq!(proof[&1], 3, "近重复三行须同簇");
        assert_eq!(proof[&2], 3);
        assert_eq!(proof[&3], 3);
        assert_eq!(proof[&4], 1, "无关远行须单例");
        assert_eq!(proof[&5], 1, "无向量行不入簇");
    }

    /// f32 模式（i8 未就绪库）同口径成簇——两条近重复 + 远行
    #[test]
    pub(crate) fn h8_f32_mode_clusters() {
        let base = h8_norm(&h8_base_vec(64, 0x4838));
        let far = h8_norm(&h8_base_vec(64, 0xBEEF));
        let rows = vec![
            h8_row_f32(11, &base),
            h8_row_f32(12, &h8_perturb3(&base, 0)),
            h8_row_f32(13, &far),
        ];
        let proof = h8_build_proof(&rows, false);
        assert_eq!(proof[&11], 2);
        assert_eq!(proof[&12], 2);
        assert_eq!(proof[&13], 1, "远行须单例");
    }

    /// 恒等预归并——同 payload 行必同簇且完整（非概率路径；同文本跨文件重复的
    /// 最大宗形态，5 行同向量 → 全簇 size=5）
    #[test]
    pub(crate) fn h8_identical_payloads_always_cluster() {
        let base = h8_norm(&h8_base_vec(64, 0x4838));
        let rows: Vec<ChunkRow> = (1..=5).map(|i| h8_row(i, &base)).collect();
        let proof = h8_build_proof(&rows, true);
        for i in 1..=5 {
            assert_eq!(proof[&i], 5, "同 payload 行必须同簇（恒等路径无概率损失）");
        }
    }

    /// 分桶策略机制——同向量 8 表签名全同（确定性）；近重复对至少一表同签
    ///（同签=入同桶=必被核验，「分桶不漏同桶近邻」的机制保证）
    #[test]
    pub(crate) fn h8_lsh_buckets_catch_near_pair() {
        let base = h8_norm(&h8_base_vec(64, 0x4838));
        let near = h8_perturb3(&base, 0);
        let mut rands = [[0u64; H8_LSH_SPARSE]; H8_LSH_TABLES * H8_LSH_BITS];
        let mut seed: u64 = 0x4838_5EED_C0FF_EE00;
        for slot in rands.iter_mut() {
            for x in slot.iter_mut() { *x = h8_splitmix64(&mut seed); }
        }
        let blob_a = vec_to_i8_blob(&base);
        let blob_b = vec_to_i8_blob(&near);
        let sa = h8_sigs_of(&H8Vec::I8(&blob_a[4..]), &rands);
        let sa2 = h8_sigs_of(&H8Vec::I8(&blob_a[4..]), &rands);
        assert_eq!(sa, sa2, "同一 payload 重算签名须全同（确定性锚）");
        let sb = h8_sigs_of(&H8Vec::I8(&blob_b[4..]), &rands);
        let shared = sa.iter().zip(sb.iter()).filter(|(a, b)| a == b).count();
        assert!(shared >= 1,
            "近重复对至少一表同签（否则该对不会被核验）——实测共享 {shared}/8 表");
    }

    /// i8 量化距离换算锚——blob 头 scale 相消（同 payload 不同 scale 头 → 余弦恰 1）；
    /// 维数不同不互证（W4 守卫同口径，旧维行待 refresh 重嵌）
    #[test]
    pub(crate) fn h8_i8_scale_cancellation_and_dim_guard() {
        let v = h8_norm(&h8_base_vec(64, 0x4838));
        let b1 = vec_to_i8_blob(&v);
        let mut b3 = b1.clone();
        let s3 = f32::from_le_bytes([b1[0], b1[1], b1[2], b1[3]]) * 3.0;
        b3[..4].copy_from_slice(&s3.to_le_bytes());
        assert_ne!(b1[..4], b3[..4], "3 倍幅值的 scale 头须不同");
        assert_eq!(h8_cos_i8(&b1[4..], &b3[4..]), 1.0,
            "scale 相消：payload 相同则余弦恰 1（换算口径照 cosine_i8_prefix 族）");
        assert_eq!(h8_cos_i8(&b1[4..], &b1[..32]), 0.0, "维数不同=0（维度守卫）");
        // 同向前缀但维数不同：部分相似也不并入（0.0 < 0.97）
        let a48 = h8_norm(&v[..48]);
        let b48 = vec_to_i8_blob(&a48);
        assert_eq!(h8_cos_i8(&b1[4..], &b48[4..]), 0.0);
    }

    /// boost 公式数值锚（hindsight 照抄口径；pc=1 中性、pc=149 触顶）
    #[test]
    pub(crate) fn h8_proof_boost_formula_anchors() {
        let b = h8_proof_boost;
        assert_eq!(b(1, 0.1), 1.0, "pc=1 → ln1=0 → 中性恰 1.0");
        assert!((b(10, 0.1) - 1.0230258509299405).abs() < 1e-12, "pc=10 → 0.5+ln10/10");
        assert!((b(148, 0.1) - 1.0499721227376412).abs() < 1e-12, "pc=148 → 0.5+ln148/10（未触顶）");
        assert!((b(149, 0.1) - 1.05).abs() < 1e-12, "pc=149 → clamp 触顶（e^5≈148.4）");
        assert!((b(1_000_000, 0.1) - 1.05).abs() < 1e-12, "大 pc 恒 1.05 封顶");
        // α=0 恒等 1.0（逐位；检索挂点另有快速路径不进乘法）
        for pc in [1u32, 2, 10, 148, 149, 1_000_000] {
            assert_eq!(b(pc, 0.0), 1.0, "proof_alpha=0 须恒等 1.0（逐位不变红线）pc={pc}");
        }
        assert_eq!(b(10, 0.0).to_bits(), 1.0f64.to_bits(), "bitwise 锚：α=0 逐位 1.0");
    }

    /// proof_alpha 参数通道——白名单解析 + 缺省 0.0（关闭）+ 拼写拦截
    #[test]
    pub(crate) fn h8_proof_alpha_param_parse() {
        assert_eq!(HybridParams::default().proof_alpha, 0.0, "缺省 0.0=关闭（消融定版前红线）");
        let v: serde_json::Value = serde_json::from_str(r#"{"proof_alpha":0.1}"#).unwrap();
        assert_eq!(HybridParams::from_json(&v).unwrap().proof_alpha, 0.1);
        let bad: serde_json::Value = serde_json::from_str(r#"{"proof_alphas":0.1}"#).unwrap();
        assert!(HybridParams::from_json(&bad).is_err(), "拼写变体必须被白名单拦截");
    }

    /// 空索引/全无向量 → 全 1，不 panic
    #[test]
    pub(crate) fn h8_empty_and_vectorless() {
        assert!(h8_build_proof(&[], true).is_empty());
        let rows: Vec<ChunkRow> = (1..=3).map(|i| ChunkRow {
            id: i, file: format!("h8-{i}.md"), section: "s".into(), ctype: "doc".into(),
            date: String::new(), text: format!("无向量 {i}"), vector: vec![],
            vector_i8: None, alias: String::new(),
        }).collect();
        let proof = h8_build_proof(&rows, true);
        for i in 1..=3 { assert_eq!(proof[&i], 1, "无向量行不入簇恒 1"); }
        let proof_f = h8_build_proof(&rows, false);
        for i in 1..=3 { assert_eq!(proof_f[&i], 1, "f32 模式无向量行同口径"); }
    }
}

// ═══ T2.3：FlatIndex 常驻模式（i8+512 后约 20MB 常驻；戳校验兜底，写路径 best-effort 增量） ═══
// 锁语义演进——RESIDENT_FLAT 临界区自此处起只含「戳查询
// +失配判定+（兜底态）同步重装」，常驻重装常态化走后台线程 resident_reload_once 锁外
// 装载+短锁原子换入（stale-serve：失配请求先服务旧快照）； Resident 守卫贯穿
// do_hybrid_timed 维持不变（检索间串行=单用户既有接受口径，嵌入器全局锁本已串行）。
// G1-fix-C【终态】（，故障排查
// 长期项）：Resident 守卫贯穿形态退役——RESIDENT_FLAT 改存 Arc 快照槽（ResidentFlatSlot，
// 见 resident_flat.rs），flat_for_search 短锁克隆 Arc 即放锁返回，检索全程零持锁。
// 三障碍解法：①conn 包方法级 Mutex（Connection !Sync，并发检索共享快照的唯一变异面，
// 锁窗=单次 SQL 毫秒级、绝不跨嵌入）；②trait vector_scan/text_scan 改 &self（函数体
// 纯只读）；③每请求 mrl 经 vector_scan_mrl 参数直传（mrl_dims 是每请求状态，改原子量
// 会引入跨请求互踩，弃 F2 原案）。生效戳（置脏/预计算覆盖）随槽位承载，经
// IdxHandle:Resident 元组第二位交付检索消费面，口径与旧守卫 g.stamp 逐位一致。
// lock-probe held_ms 语义对齐：RESIDENT_FLAT 槽（PROBE_RESIDENT_FLAT）临界区自此=「戳
// 查询+失配判定+Arc 克隆/换入」微秒级短锁，probe 观测面不再出现秒级 held_ms——
// 「同 #tid 连续多条 held_ms 递增」的冻结指纹在新形态下理论不可
// 再现，watchdog/端点观测到的长持锁即真回归信号。

/// G1-fix-C【终态】：常驻槽——Arc 快照 + 生效戳。RESIDENT_FLAT 锁的临界区自此只含
/// 「戳查询 + 失配判定 + Arc 克隆/换入/置脏」微秒级短锁；检索面短锁克隆 Arc 即放锁，
/// 全程零持锁（设计见本文件 RESIDENT_FLAT 段头注与 resident_flat.rs flat_for_search 注）。
/// stamp 独立承载生效戳：置脏 (-1,-1)（notify/mark_reload）与 F15 预计算覆盖写槽位，
/// 不 mutate Arc 共享快照（快照本体 stamp 恒为装载实测戳）。
pub(crate) struct ResidentFlatSlot {
    pub(crate) snap: std::sync::Arc<FlatIndex>,
    pub(crate) stamp: (i64, i64),
}

pub(crate) static RESIDENT_FLAT: std::sync::OnceLock<std::sync::Mutex<ResidentFlatSlot>> = std::sync::OnceLock::new();

/// 数据戳：行数+最大 id——任何 INSERT/DELETE/重灌都会改变（UPDATE 向量列除外，属维护操作）
///
/// ═══ 硬约束（验收线，勿删）═══
/// 禁止 UPDATE chunks.text——本 stamp 只看 COUNT(*)/MAX(id)，文本就地改写 stamp 不动，
/// 常驻索引（RESIDENT_FLAT）仍持旧词条，检索结果与库内容静默漂移。
/// 任何需要修改 chunks 文本的路径必须改走 resident_mark_reload（整表重灌换新戳）；
/// 新增修改 chunks 的代码路径时，此断言即验收线：就地 UPDATE text 视为违例。
pub(crate) fn chunks_stamp(conn: &Connection) -> (i64, i64) {
    conn.query_row("SELECT COUNT(*), COALESCE(MAX(id),0) FROM chunks", [], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
    }).unwrap_or((-1, -1))
}

pub(crate) enum IdxHandle {
    /// G1-fix-C【终态】：常驻 Arc 快照 + 槽位生效戳。flat_for_search 短锁克隆 Arc 即放锁
    /// 返回——检索全程（嵌入等待/实体道/shadow lanes/override lookup）零持 RESIDENT_FLAT，
    /// 「守卫存续期引入阻塞点拖死全库」从结构上不可能（异常场景根治）。
    /// 元组第二位=槽位生效戳（置脏 (-1,-1)/F15 预计算覆盖语义承载位，消费口径与旧
    /// 守卫 g.stamp 逐位一致；快照本体 stamp 恒为装载实测戳，不再被置脏改写）。
    /// Arc 天然保证并发换入下检索要么全旧要么全新（无撕裂）。
    Resident(std::sync::Arc<FlatIndex>, (i64, i64)),
    /// space 检索即弃实例（保持原有行为：可变、不经常驻锁）
    #[allow(dead_code)]
    Owned(FlatIndex),
}
impl IdxHandle {
    /// 生效戳：Resident=槽位生效戳（置脏/预计算覆盖语义），Owned=实例装载戳
    pub(crate) fn eff_stamp(&self) -> (i64, i64) {
        match self { IdxHandle::Resident(_, st) => *st, IdxHandle::Owned(o) => o.stamp }
    }
    /// 常驻判定（原 matches!(idx, IdxHandle:Resident(_)) 语义）
    pub(crate) fn is_resident(&self) -> bool {
        matches!(self, IdxHandle::Resident(..))
    }
}
impl std::ops::Deref for IdxHandle {
    type Target = FlatIndex;
    fn deref(&self) -> &FlatIndex {
        match self { IdxHandle::Resident(s, _) => s, IdxHandle::Owned(o) => o }
    }
}
// G1-fix-C：DerefMut 移除——Arc 快照对检索严格只读（每请求 mrl 改走 vector_scan_mrl
// 参数直传，set_mrl 写面消亡），编译期禁止经守卫面改共享快照。

// ═══ A2（T3b 调参闭环）：do_hybrid_timed 融合链运行时参数 ═══
// 铁律：Default 逐字段 = 及以前的硬编码值；无覆盖时 hybrid_params == Default，
// 计算结构/顺序/缺省值零变化（验收红线：不带 --params 的 eval 与基线逐位一致）。

/// 融合链可调参数（A1 盘点收编：rrf_k/lane_k/车道权重/entity_top/freshness 三件/精排窗/mrl 缺省）
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct HybridParams {
    /// i8 MRL 截断维缺省（显式 mrl 请求参数优先；≤MRL_DIM 钳制—— 审计 B-）
    pub mrl_default: usize,
    /// RRF 融合常数 k：pts = w / (k + rank + 1)（v7-3a 定 60，RRF 文献惯例）
    pub rrf_k: f64,
    /// 各车道取深（text_scan/vector_scan/entity 截断共用；v7-3a 定 20；原 hnsw_lane
    /// 车道 影子退役删除）
    pub lane_k: usize,
    /// 车道权重（RRF pts 的 w）：vector 0.4 / bm25 0.6 / entity 0.3（ 期定盘）
    pub w_vector: f64,
    pub w_bm25: f64,
    pub w_entity: f64,
    /// Temporal-scoped hybrid recall lane RRF weight (0.0 disables the lane).
    pub w_temporal: f64,
    /// L1-to-L0 provenance bridge lane RRF weight (0.0 disables the lane).
    pub w_provenance: f64,
    /// entity 车道 top 实体数（kg_top_entities； 定 5）
    pub entity_top: usize,
    /// freshness 精排：fin = rrf × (fresh_base + fresh_span × fresh)（ 定 0.7/0.3）。
    /// eval 口径 fresh=false → fresh≡1.0 → 二者只构成全体常数缩放，不影响排序
    pub fresh_base: f64,
    pub fresh_span: f64,
    /// freshness 半衰期天数（ 定 30.0）
    pub fresh_halflife_days: f64,
    /// 融合后精排候选窗倍数：take(top_n × mult)（v7-3c 截断、 定型为 2）
    pub rerank_window_mult: usize,
    /// BM25 Okapi k1（rank_bm25 默认 1.5）。T3c：车道内长度归一调参入口
    pub bm25_k1: f64,
    /// BM25 Okapi b（rank_bm25 默认 0.75）。b→1 全长度归一，b→0 关闭
    pub bm25_b: f64,
    /// T3c 会话聚合降权：file 含 "-session-" 的块（每日会话厨房水槽日志，词覆盖天然占优）
    /// bm25 得分乘此系数；1.0=零变化。 T3c 定版 0.85（Default 块冻结网格证据）
    pub session_dump_penalty: f64,
    /// -泛名：泛文件名（readme/index/config…）字段子得分抑制系数；
    /// 1.0=零变化。缺省 1.0——正结果过双题集门槛才定版
    pub field_generic_penalty: f64,
    /// R2bcrowding 同文件限位：最终输出 top_n 内同 file 最多 file_cap 条，
    /// 超限候选让位后续不同文件块（按精排终分降序贪心，见 file_cap_select）。
    /// 0=关闭； 定版 2（Default 块冻结快照网格证据）；调优须过双题集门槛
    /// （150 训练区选优 + 50 锚区逐位零回退）
    pub file_cap: usize,
    /// 检索期同工单折叠：top_n 内同工单键最多 ticket_cap 条（0=关闭，缺省 3）。
    /// 让位语义/调参门槛同 file_cap
    pub ticket_cap: usize,
    /// R4bbm25 file/section 字段加权——文件名承载型题（C5 类，如问「工单 1000003」
    /// 而 file 名含 1000003、正文无该词）在 text 打分拿不到分，全靠 file 兜不住。
    /// 0.0=关闭。 定版 0.6（Default 块冻结网格证据）。W>0 时块得分为 text 主分 + 字段独立子得分相加：
    /// ```text
    /// score(i) = bm25_text(i) + W × bm25_field(i)
    /// bm25_field(i) = Σ_{qt∈Q∩Field(i)} idf_f(qt)·tf_f(qt,i)·(k1+1)
    /// / (tf_f(qt,i) + k1·(1−b+b·dl_f(i)/avgdl_f))
    /// ```
    /// Field(i)=tokenize_zh(file_i) 与 tokenize_zh(section_i) 拼接词袋（见 tokenize_field_bag）；
    /// idf_f/df_f/avgdl_f 在字段词料上独立统计（与 text 主分的 df_tok/avgdl 互不污染——
    /// 若共用主分 df，file-only token 会因 text df=0 被跳过，恰好废掉本参数要救的 C5 场景）。
    /// session_dump_penalty 作用于合并后总分；W=0 时整段跳过，与现行公式逐位一致。
    /// 调优须过双题集门槛（150 训练区选优 + 50 锚区 37/47/48 任一模式不低于基线）。
    pub bm25_field_weight: f64,
    /// proof boost 系数 α——语义近重复簇计数的第五乘法信号（新鲜度加权之后）：
    /// fin = fin × (1 + α×(clamp(0.5 + ln(pc)/10, 0, 1) − 0.5))，pc=所在簇大小（h8_build_proof）。
    /// 对数增益（+5% 封顶在 pc≈e^5≈148——代码口径）。
    /// 0.0=关闭（缺省，零行为漂移——消融网格 {0,0.1,0.2}×{50,150} 定版前红线，
    /// 与 负结果参数同款纪律）；eval --params '{"proof_alpha":0.1}' 直接透传做网格。
    pub proof_alpha: f64,
    /// 中文时间窗车道加成（第六乘法信号，hindsight）——查询解析出 [start,end]
    /// （parse_chinese_time_window，六大类规则）后，occurred 区间与窗口重叠的行
    /// fin ×= (1 + temporal_boost)（重叠谓词 h7_window_overlap，区间相交语义）。
    /// 只加成不硬过滤——occurred 覆盖率未满时硬过滤会吞掉无日期文档。
    /// 0.0=关闭。定版 0.1（≤+10% 量级档，见 Default 块注）；无窗口/occurred 空
    /// 映射整段静默。eval --params '{"temporal_boost":0.1}' 直接透传消融。
    pub temporal_boost: f64,
    /// 绝对锚定·距离梯度窗外惩罚——绝对日期锚窗口（规则5 的 年月日/裸月日/年月/
    /// 年 形）下，occurred 存在且与窗不重叠的行 fin ×= (1−p0)·(1−p1·min(dist/D,1))
    /// （dist=occurred 到窗近端天数，h7_window_distance）。occurred 缺失豁免不罚（无日期
    /// 块不因时间锚被压）；相对锚（滚动/偏移/固定日词/日历期/周月区间）只加成不惩罚
    /// 锚区 50 题结构性零触发。
    /// p0=p1=0（缺省）=完全关闭，与现行行为逐位一致（proof_alpha 同款红线）；
    /// 非零定版须冻结网格双门槛证据（锚区逐题零回退 + temporal trap 严格改善）。
    /// eval --params '{"temporal_penalty_base":0.1,"temporal_penalty_grad":0.2,
    /// "temporal_penalty_span":30}' 直接透传消融。
    pub temporal_penalty_base: f64,
    /// 梯度分量 p1（平抖 p0 管「近距孪生」，梯度 p1 管「远距规则块/当日 dump」，
    /// 两者作用面实测互补——纯平抖救不了 PG、纯梯度救不了 ，设计）。缺省 0=关。
    pub temporal_penalty_grad: f64,
    /// 梯度满档跨度 D（天）——dist≥D 后梯度分量封顶（远距不再加深）。缺省 30。
    pub temporal_penalty_span: u32,
    /// 强分豁免 k——预通道分（H7 车道前）前 k 行不受窗外惩罚（相关性已证强，
    /// 不因时期被压）。打地鼠护栏：梯度压碎强分远距行腾位会让下一层诱饵上浮（/
    /// 观测表明None→#2）。缺省 0=无豁免
    /// （纯 ）；只跳惩罚分支，窗内加成照常。非零定版须冻结网格双门槛证据。
    pub temporal_penalty_exempt_k: u32,
    /// bm25-trap 修复bm25 单路有效时间新鲜度精排——复用 H6 chunk_effective_date
    /// （COALESCE(occurred_start, date, occurred_end)）与 既有公式
    /// fin = rrf × (fresh_base + fresh_span × fresh)，量级克制同 hybrid。
    /// 与 hybrid fresh 的关键差异：只认静态元数据、绝不读 access_log（eval 传
    /// log=false/fresh=false 的确定性口径不被破坏，无自污染回路）。
    /// false=关闭；只挂 bm25 诊断路，hybrid 主路逐位零改动。
    pub bm25_fresh_eff: bool,
    /// 对近重复结果优先保留最新版本。
    pub bm25_dup_latest: bool,
    /// 使用有效时间区分日期相同的版本。
    pub agg_note_penalty: f64,
    /// C1-①二跳 auto 触发双轴阈值·覆盖率下限（P0 收口：编译常量入运行时参数面，
    /// 与 lane_k/temporal_boost 同一 params 覆盖通道）。缺省=TWO_HOP_COV_MIN 编译常量，
    /// 不传完全等价；只调阈值不调三态模式（On/Off/Auto 语义不受影响）。
    pub two_hop_cov_min: f64,
    /// C1-①二跳 auto 触发双轴阈值·第一跳 top1 rrf 上限（弱命中判定）。缺省=
    /// TWO_HOP_TOP1_MAX 编译常量；论证与余量考古见 TWO_HOP_COV_MIN 节注。
    pub two_hop_top1_max: f64,
    /// C1-③查询侧供给前移实验（ 票表 C1-③）：
    /// bm25 查询侧 alias 扩展——PRF 式两遍打分：第一遍原始 query 打分取 top-K
    /// （K=alias_query_expand_docs）正分文档 → 聚合其 chunks.alias_tokens（语料侧笔记
    /// 标题词面，alias.rs 闸过滤后）→ 按权重取 M 个（M=alias_query_expand_terms，强度档）
    /// 拼入查询词袋重放一遍 bm25，以扩展后词袋为终排。false=关闭（缺省，零行为变化：
    /// 不进分支、无第二遍、无留痕字段—— 块侧 tf=1 灌袋照旧，产线默认不改）。
    /// 供给面防泄漏口径同 P1 §四：词源唯一=语料侧笔记标题经闸过滤，无 evalset 判定词
    /// 注入通道；泛词闸=语料 df 占比 >1% 的 token 不采纳（camel 拆分类噪声不进查询面）。
    pub alias_query_expand: bool,
    /// C1-③：PRF 反馈窗 K（第一遍 top-K 正分文档供给 alias；缺省 5）
    pub alias_query_expand_docs: u32,
    /// C1-③：扩展词采纳上限 M（强度档；权重降序、词面升序 tie；缺省 6）
    pub alias_query_expand_terms: u32,
    /// 单趟贪心同步检查文件和工单上限，避免串行过滤导致窗口不足。
    pub cap_cascade_fix: bool,
    /// /cap 族·变体 a（近失豁免换席，设计）：cap 拦下/未入窗的池内候选若
    /// fin ≥ 窗口地板×(1−δ) 且其 file 或 ticket 家族已在窗，可与该家族最低席换位
    /// （换席后两族帽不变式逐族校验，违反即放弃——守卫不弱化；见 cap_refine_select）。
    /// 允许 fin 逆换（近失噪声带内家族内重分配）；false=关闭（缺省）。
    pub cap_nearmiss_swap: bool,
    /// 变体 a 的近失带宽 δ（分数比例，0<δ≤1；缺省 0.03=规范 3% 档；仅
    /// cap_nearmiss_swap=true 时生效）
    pub cap_nearmiss_delta: f64,
    /// /cap 族·变体 b（cap 内择优·严格档）：同族（file/ticket）多块竞争时，
    /// 被另一族帽拦下的更高 fin 候选可顶替同族在窗最低 fin 席（只允许严格升 fin 换，
    /// 零 fin 损耗；单趟贪心的「前缀性」使本变体只在 file×ticket 交叉拦截场景触发）。
    /// false=关闭（缺省）。
    pub cap_swap_better: bool,
    /// /cap 族·变体 c（覆盖择优）：被拦候选的查询词面覆盖数（tokenize_zh(query)
    /// 去重词在 file+text 的 contains 计数）严格大于同族在窗某席时换位（无 fin 近失
    /// 门槛——覆盖差就是接受条件；针对 freshness/temporal 抬分挤掉同族覆盖块的形态）。
    /// false=关闭（缺省）。
    pub cap_cov_swap: bool,
    /// WeKnora P1 吸收实验精排组合分——
    /// 终分 = rerank_w×norm(精排分) + basesrc_w×norm(基础检索分) + source_w×来源分，
    /// 替代「整体替换式精排」（精排挂了/缺席不应把检索序全丢——降级回落基础分序）。
    /// norm=rank-based（窗内名次线性铺 [0,1]，取舍论证见报告 §norm；RRF 缓降分布下
    /// score-based 归一会把基础分压缩在窄带内，来源分失去可调度）。
    /// 生效面：chunk 车道（do_hybrid_timed 精排窗重排 + 可选 MMR + 来源分层）与记忆
    /// deep 车道（deep_rerank 组合分模式替代整体替换）。false=关闭（缺省，逐字节现状）；
    /// 触发面零变化——--rerank 语义不变，本通道只在 params 显式开启时生效。
    pub rerank_combo: bool,
    /// 组合分·精排分权重（WeKnora 0.6；仅当精排信号存在时非零生效——chunk 车道无
    /// 精排模型，该项恒 0=降级常态；记忆 deep+deep_rerank 车道消费 LLM 0-10 分÷10）
    pub rerank_w: f64,
    /// 组合分·基础检索分权重（WeKnora 0.3）——norm(base)=窗内 fin 名次归一
    pub basesrc_w: f64,
    /// 组合分·来源分权重（WeKnora 0.1）——source=chunks.type/memories.type 分层
    /// （书童口径缺省档见 chunk_source_score/memory_source_score，source_scores 可逐键覆写）
    pub source_w: f64,
    /// 组合分·MMR 多样性重排（WeKnora mmr.go 同构：mmr=λ·combo−(1−λ)·maxJaccard，
    /// token 词袋=chunk 车道 docs_tok 驻留分词/记忆车道 title+content tokenize_zh）。
    /// 只在 rerank_combo=true 时生效（打分基础=组合分；单独开启=显式 no-op，测试锚锁定）。
    /// false=关闭（缺省）。
    pub rerank_mmr: bool,
    /// MMR λ（WeKnora 缺省 0.7）：1.0=纯组合分序、0.0=纯多样性序；值域 [0,1] 越界 400
    pub mmr_lambda: f64,
    /// 来源分逐键覆写表（键=chunks.type/memories.type 词表，值∈[0,1]；未列键回落
    /// 内建缺省档，两车道共用一张表——键空间不重叠，显式覆写优先）。None=全用内建档。
    pub source_scores: Option<std::collections::BTreeMap<String, f64>>,
}

impl Default for HybridParams {
    /// 缺省=现硬编码值——改任何字段值=改版行为，须走 A4 定版流程
    fn default() -> Self {
        Self {
            mrl_default: 512, rrf_k: 60.0, lane_k: 20,
            w_vector: 0.4, w_bm25: 0.6, w_entity: 0.3, w_temporal: 0.6, w_provenance: 0.7, entity_top: 5,
            fresh_base: FRESH_BASE, fresh_span: FRESH_SPAN, fresh_halflife_days: 30.0,
            rerank_window_mult: 2,
            // 定版（冻结语料网格证据）：k1 1.5→1.2——150 训练区 105→106(+1)，
            // 50 锚区逐位零回退；机制=进一步削弱长聚合文档词频饱和优势（与 penalty 同向）。
            // b 维 0.75 已最优（b→1 单调劣化）。k1=1.0 网格外探针同分且锚区 bm25 +1，但用验收集
            // 破平局=泄漏验收集，纪律不取（报告留档）。
            bm25_k1: 1.2, bm25_b: 0.75, field_generic_penalty: 1.0,
            // T3c 定版：0.85=唯一过门槛档——
            // 训练区 150 hybrid 99→105(+6)；锚区 50 逐位零回退（47/48）。
            // 0.8 锚区掉2题、0.7 掉3题（答案住在会话日志的题被误伤）、0.3 反伤训练区。
            session_dump_penalty: 0.85,
            // 定版：
            // cap=2 双门槛过——150 训练区 v72→74(+2)/hyb118→119(+1)/bm25 -1（净+2）；
            // 50 锚区 36/49/49 逐位零回退+temporal trap=2 持平。cap=1 锚区 v-1 出局；cap=3 过而弱。
            file_cap: 2,
            ticket_cap: 3,
            // 定版（冻结语料网格，双题集全正零回退档）：W 0.0→0.6——
            // 150 训练区 hybrid 106→108(+2)，50 锚区 37/49/49（bm25+2、hybrid+1，严格更优）。
            // W=1.0 饱和无益（106/106）；泛文件名反噬留后续惩罚票。证据
            bm25_field_weight: 0.6,
            // proof boost 缺省 0.0=关闭——「多份独立文档指向同一结论」质量信号待消融
            // 定版（网格 0/0.1/0.2 × 50/150 题）；定版前缺省行为与 逐位一致
            proof_alpha: 0.0,
            // 中文时间窗车道定版 0.1（≤+10% 量级档，2026-10 定版，字段注释见上）；
            // boost=0 才与关闭态逐位一致（无解析、无 occurred 额外装载、无乘法）
            temporal_boost: 0.1,
            // H7a 落地锚：绝对锚定·距离梯度窗外惩罚三参缺省 0/0/30——p0=p1=0=完全关闭
            // （逐位零行为变化红线，proof_alpha 同款）；非零定版须冻结网格双门槛证据
            // （锚区 50 逐题零回退 + temporal trap 严格改善且 150 不降）
            temporal_penalty_base: 0.0,
            temporal_penalty_grad: 0.0,
            temporal_penalty_span: 30,
            temporal_penalty_exempt_k: 0,
            // bm25-trap 修复bm25 单路排他精排缺省双关——
            // 消融矩阵（150 trap 4→0 + 三模式分数不回退 + 50 锚区）过门槛后定版缺省
            bm25_fresh_eff: false,
            bm25_dup_latest: false,
            agg_note_penalty: 1.0,
            // 中-2 收口：二跳双轴阈值缺省=编译常量——
            // 不传 params 时与编译常量路径完全等价
            two_hop_cov_min: TWO_HOP_COV_MIN,
            two_hop_top1_max: TWO_HOP_TOP1_MAX,
            // C1-③：查询侧 alias 扩展缺省三关（实验通道，评测基线确认前不得改缺省）
            alias_query_expand: false,
            alias_query_expand_docs: 5,
            alias_query_expand_terms: 6,
            // /cap 族：级联修复默认开启，三变体仍默认关闭
            // （cov_swap / nearmiss / swap_better 等默认关闭，file_cap=0 关闭整级回退）
            cap_cascade_fix: true,
            cap_nearmiss_swap: false,
            cap_nearmiss_delta: 0.03,
            cap_swap_better: false,
            cap_cov_swap: false,
            // WeKnora P1 吸收实验精排组合分缺省全关（逐字节现状红线）——三权重
            // 0.6/0.3/0.1=WeKnora 同款缺省档（仅在 rerank_combo=true 时被消费）；
            // MMR 关、λ 0.7=WeKnora 缺省；来源分覆写表 None=全用内建分层档
            rerank_combo: false,
            rerank_w: 0.6,
            basesrc_w: 0.3,
            source_w: 0.1,
            rerank_mmr: false,
            mmr_lambda: 0.7,
            source_scores: None,
        }
    }
}

impl HybridParams {
    /// serde_json:Value → 参数：缺省字段走 Default、未知字段报错（防拼写错误白跑整轮）。
    /// 手写而非 serde derive——kernel.rs 全文件惯例是 Value 手工解析，不为此新增 serde 依赖。
    pub(crate) fn from_json(v: &serde_json::Value) -> Result<HybridParams, String> {
        const KNOWN: &[&str] = &["mrl_default", "rrf_k", "lane_k", "w_vector", "w_bm25", "w_entity",
            "w_temporal", "w_provenance", "entity_top", "fresh_base", "fresh_span", "fresh_halflife_days", "rerank_window_mult",
            "bm25_k1", "bm25_b", "session_dump_penalty", "file_cap", "ticket_cap", "bm25_field_weight",
            "field_generic_penalty", "proof_alpha", "temporal_boost",
            "temporal_penalty_base", "temporal_penalty_grad", "temporal_penalty_span",
            "temporal_penalty_exempt_k",
            "bm25_fresh_eff", "bm25_dup_latest", "agg_note_penalty",
            "two_hop_cov_min", "two_hop_top1_max",
            "alias_query_expand", "alias_query_expand_docs", "alias_query_expand_terms",
            "cap_cascade_fix", "cap_nearmiss_swap", "cap_nearmiss_delta", "cap_swap_better",
            "cap_cov_swap",
            "rerank_combo", "rerank_w", "basesrc_w", "source_w", "rerank_mmr", "mmr_lambda",
            "source_scores"];
        let Some(obj) = v.as_object() else { return Err("params 必须是 JSON 对象".into()); };
        for k in obj.keys() {
            if !KNOWN.contains(&k.as_str()) {
                return Err(format!("未知参数字段: {k}（可用: {}）", KNOWN.join(",")));
            }
        }
        let get_f = |k: &str| -> Result<Option<f64>, String> {
            match obj.get(k) {
                None | Some(serde_json::Value::Null) => Ok(None),
                Some(x) => x.as_f64().map(Some).ok_or_else(|| format!("{k} 须为数值")),
            }
        };
        let get_u = |k: &str| -> Result<Option<usize>, String> {
            match obj.get(k) {
                None | Some(serde_json::Value::Null) => Ok(None),
                Some(x) => x.as_u64().map(|n| n as usize).map(Some)
                    .ok_or_else(|| format!("{k} 须为非负整数")),
            }
        };
        // span 是 u32（天数，语义上远小于 u32 上限；负数/浮点/超界一律报错）
        let get_u32 = |k: &str| -> Result<Option<u32>, String> {
            match obj.get(k) {
                None | Some(serde_json::Value::Null) => Ok(None),
                Some(x) => x.as_u64().and_then(|n| u32::try_from(n).ok()).map(Some)
                    .ok_or_else(|| format!("{k} 须为非负整数")),
            }
        };
        let get_b = |k: &str| -> Result<Option<bool>, String> {
            match obj.get(k) {
                None | Some(serde_json::Value::Null) => Ok(None),
                Some(x) => x.as_bool().map(Some).ok_or_else(|| format!("{k} 须为布尔")),
            }
        };
        let mut p = HybridParams::default();
        if let Some(x) = get_u("mrl_default")? { p.mrl_default = x; }
        if let Some(x) = get_f("rrf_k")? { p.rrf_k = x; }
        if let Some(x) = get_u("lane_k")? { p.lane_k = x; }
        if let Some(x) = get_f("w_vector")? { p.w_vector = x; }
        if let Some(x) = get_f("w_bm25")? { p.w_bm25 = x; }
        if let Some(x) = get_f("w_entity")? { p.w_entity = x; }
        if let Some(x) = get_f("w_temporal")? { p.w_temporal = x; }
        if let Some(x) = get_f("w_provenance")? { p.w_provenance = x; }
        if let Some(x) = get_u("entity_top")? { p.entity_top = x; }
        if let Some(x) = get_f("fresh_base")? { p.fresh_base = x; }
        if let Some(x) = get_f("fresh_span")? { p.fresh_span = x; }
        if let Some(x) = get_f("fresh_halflife_days")? { p.fresh_halflife_days = x; }
        if let Some(x) = get_u("rerank_window_mult")? { p.rerank_window_mult = x; }
        if let Some(x) = get_f("bm25_k1")? { p.bm25_k1 = x; }
        if let Some(x) = get_f("bm25_b")? { p.bm25_b = x; }
        if let Some(x) = get_f("session_dump_penalty")? { p.session_dump_penalty = x; }
        if let Some(x) = get_f("field_generic_penalty")? { p.field_generic_penalty = x; }
        if let Some(x) = get_u("file_cap")? { p.file_cap = x; }
        if let Some(x) = get_u("ticket_cap")? { p.ticket_cap = x; }
        if let Some(x) = get_f("bm25_field_weight")? { p.bm25_field_weight = x; }
        if let Some(x) = get_f("proof_alpha")? { p.proof_alpha = x; }
        if let Some(x) = get_f("temporal_boost")? { p.temporal_boost = x; }
        if let Some(x) = get_f("temporal_penalty_base")? { p.temporal_penalty_base = x; }
        if let Some(x) = get_f("temporal_penalty_grad")? { p.temporal_penalty_grad = x; }
        if let Some(x) = get_u32("temporal_penalty_span")? { p.temporal_penalty_span = x; }
        if let Some(x) = get_u32("temporal_penalty_exempt_k")? { p.temporal_penalty_exempt_k = x; }
        if let Some(x) = get_b("bm25_fresh_eff")? { p.bm25_fresh_eff = x; }
        if let Some(x) = get_b("bm25_dup_latest")? { p.bm25_dup_latest = x; }
        if let Some(x) = get_f("agg_note_penalty")? { p.agg_note_penalty = x; }
        if let Some(x) = get_f("two_hop_cov_min")? { p.two_hop_cov_min = x; }
        if let Some(x) = get_f("two_hop_top1_max")? { p.two_hop_top1_max = x; }
        if let Some(x) = get_b("alias_query_expand")? { p.alias_query_expand = x; }
        if let Some(x) = get_u32("alias_query_expand_docs")? { p.alias_query_expand_docs = x; }
        if let Some(x) = get_u32("alias_query_expand_terms")? { p.alias_query_expand_terms = x; }
        if let Some(x) = get_b("cap_cascade_fix")? { p.cap_cascade_fix = x; }
        if let Some(x) = get_b("cap_nearmiss_swap")? { p.cap_nearmiss_swap = x; }
        if let Some(x) = get_f("cap_nearmiss_delta")? { p.cap_nearmiss_delta = x; }
        if let Some(x) = get_b("cap_swap_better")? { p.cap_swap_better = x; }
        if let Some(x) = get_b("cap_cov_swap")? { p.cap_cov_swap = x; }
        // 精排组合分实验布尔/权重/λ/来源覆写表
        if let Some(x) = get_b("rerank_combo")? { p.rerank_combo = x; }
        if let Some(x) = get_f("rerank_w")? { p.rerank_w = x; }
        if let Some(x) = get_f("basesrc_w")? { p.basesrc_w = x; }
        if let Some(x) = get_f("source_w")? { p.source_w = x; }
        if let Some(x) = get_b("rerank_mmr")? { p.rerank_mmr = x; }
        if let Some(x) = get_f("mmr_lambda")? { p.mmr_lambda = x; }
        if let Some(x) = obj.get("source_scores") {
            if x.is_null() { p.source_scores = None; } else {
                let Some(m) = x.as_object() else {
                    return Err("source_scores 须为 JSON 对象（键=type 词表，值∈[0,1]）".into());
                };
                let mut map = std::collections::BTreeMap::new();
                for (k, val) in m {
                    let s = val.as_f64()
                        .ok_or_else(|| format!("source_scores.{k} 须为数值"))?;
                    if !(0.0..=1.0).contains(&s) {
                        return Err(format!("source_scores.{k} 须在 [0,1]，收到 {s}"));
                    }
                    map.insert(k.clone(), s);
                }
                p.source_scores = Some(map);
            }
        }
        // 参数值域校验——rrf_k≤0 会让 RRF 分母在 rank=0 处归零
        //（w/(rrf_k+0+1)：w>0 得 inf、w=0 得 0/0=NaN，do_hybrid_timed 融合排序
        // partial_cmp.unwrap 即 panic）；负权重反转车道贡献；lane_k/entity_top/
        // rerank_window_mult 为 0 = 静默空窗/空输出。与未知字段（拼写变体）拦截同口径：
        // 非法值即 Err，防坏参白跑整轮后才在热路径炸。
        if p.rrf_k <= 0.0 {
            return Err(format!("rrf_k 须为正数（RRF 分母 rrf_k+rank+1 在 rank=0 处须 >0），收到 {}", p.rrf_k));
        }
        if p.w_vector < 0.0 || p.w_bm25 < 0.0 || p.w_entity < 0.0 {
            return Err(format!("车道权重 w_vector/w_bm25/w_entity 须 ≥0，收到 {}/{}/{}",
                p.w_vector, p.w_bm25, p.w_entity));
        }
        if p.lane_k == 0 || p.entity_top == 0 || p.rerank_window_mult == 0 {
            return Err(format!("lane_k/entity_top/rerank_window_mult 须为正整数（0=静默空窗），收到 {}/{}/{}",
                p.lane_k, p.entity_top, p.rerank_window_mult));
        }
        // 中-2 收口/C1-③：新参数值域校验（与上同口径：非法值即 Err→HTTP 400，防实验
        // 参数拼错白跑整轮或静默改语义）。cov 是覆盖率比例须落在 [0,1]；top1_max 是
        // rrf 上限须非负（负值=永不触发静默 no-op，拼错档位比报错更危险）；K/M 为 0
        // =扩展开着却零供给（第二遍白跑），一律拒绝。
        if !(0.0..=1.0).contains(&p.two_hop_cov_min) {
            return Err(format!("two_hop_cov_min 须为 [0,1] 内的覆盖率比例，收到 {}", p.two_hop_cov_min));
        }
        if p.two_hop_top1_max < 0.0 {
            return Err(format!("two_hop_top1_max 须 ≥0（负值=静默永不触发，疑拼错），收到 {}", p.two_hop_top1_max));
        }
        if p.alias_query_expand_docs == 0 || p.alias_query_expand_terms == 0 {
            return Err(format!("alias_query_expand_docs/alias_query_expand_terms 须 ≥1（0=开而零供给），收到 {}/{}",
                p.alias_query_expand_docs, p.alias_query_expand_terms));
        }
        // /cap 族：δ 是分数比例带宽，须落在 (0,1]（0=近失永不触发=开而无效疑拼错，
        // >1=全池近失语义失真；负值同拒）
        if p.cap_nearmiss_delta <= 0.0 || p.cap_nearmiss_delta > 1.0 {
            return Err(format!("cap_nearmiss_delta 须为 (0,1] 内的分数比例带宽，收到 {}", p.cap_nearmiss_delta));
        }
        // 精排组合分实验三权重非负（负值反转贡献方向，疑拼错）；λ∈[0,1]
        //（0=纯多样性序、1=纯组合分序，越界语义失真）。source_scores 值域已在解析段拦截。
        if p.rerank_w < 0.0 || p.basesrc_w < 0.0 || p.source_w < 0.0 {
            return Err(format!("组合分权重 rerank_w/basesrc_w/source_w 须 ≥0，收到 {}/{}/{}",
                p.rerank_w, p.basesrc_w, p.source_w));
        }
        if !(0.0..=1.0).contains(&p.mmr_lambda) {
            return Err(format!("mmr_lambda 须为 [0,1]（λ 融合权重），收到 {}", p.mmr_lambda));
        }
        Ok(p)
    }
}

/// 进程级覆盖：eval/调参进程设置，生产进程不设=走缺省零变化。
/// 一次性写入（set 后拒绝再覆盖）——评测确定性优先，换参数=重启内核进程。
pub(crate) static HYBRID_PARAMS_OVERRIDE: std::sync::OnceLock<HybridParams> = std::sync::OnceLock::new();

/// 注入覆盖（进程内一次性；已被占用返回 false）。
/// 本函数仅为进程内调用方/单测预留——生产注入通道是 hybrid_params 的 env 引导（见下）。
#[allow(dead_code)]
pub(crate) fn set_hybrid_params(p: HybridParams) -> bool {
    HYBRID_PARAMS_OVERRIDE.set(p).is_ok()
}

// 生效参数：显式覆盖 > ST_HYBRID_PARAMS env（跨进程通道——cli 与内核是两个进程，
// 专用 eval 内核启动时以环境变量注入 JSON；解析失败告警后走缺省）> Default。
// 首读时解析并记忆化，检索热路径零额外开销。
thread_local! {
    static REQ_HYBRID_PARAMS: std::cell::RefCell<Option<HybridParams>> =
        const { std::cell::RefCell::new(None) };
}

/// A4：/api/search 请求级参数通道——请求体 params 在本请求检索期间生效，
/// guard Drop 即清。仅覆盖同步检索段（match kind 块无 await），不跨任务泄漏。
pub(crate) struct RequestParamsGuard;
impl RequestParamsGuard {
    pub(crate) fn arm(p: HybridParams) -> Self {
        REQ_HYBRID_PARAMS.with(|c| *c.borrow_mut() = Some(p));
        RequestParamsGuard
    }
}
impl Drop for RequestParamsGuard {
    fn drop(&mut self) { REQ_HYBRID_PARAMS.with(|c| *c.borrow_mut() = None); }
}

/// 生效优先级（A4 后）：请求参数 > 进程覆盖（OnceLock/测试） > env 引导 > Default
pub(crate) fn hybrid_params() -> HybridParams {
    if let Some(p) = REQ_HYBRID_PARAMS.with(|c| c.borrow().clone()) { return p; }
    if let Some(p) = HYBRID_PARAMS_OVERRIDE.get() { return p.clone(); }
    static ENV_BOOT: std::sync::OnceLock<Option<HybridParams>> = std::sync::OnceLock::new();
    ENV_BOOT.get_or_init(|| match std::env::var("ST_HYBRID_PARAMS") {
        Ok(s) if !s.trim().is_empty() => match serde_json::from_str::<serde_json::Value>(&s)
                .map_err(|e| e.to_string()).and_then(|v| HybridParams::from_json(&v)) {
            Ok(p) => Some(p),
            Err(e) => {
                log_event("warn", "search",
                    &format!("0.6.84 A2: failed to parse ST_HYBRID_PARAMS, using default search params: {e}"));
                None
            }
        },
        _ => None,
    }).clone().unwrap_or_default()
}

// ═══ 精排组合分实验通道（WeKnora P1 吸收）═══
// 四件套书童版：①组合分纯函数（w_r·norm(rerank)+w_b·norm(base)+w_s·source，替代整体
// 替换式精排）②MMR token-Jaccard 多样性重排（mmr.go 同构，词袋零新增依赖）③降级不
// 失败（精排信号缺席→rerank 项 0，基础分序保留，绝不整体替换丢序）④砍量记账+逐行
// 诊断（combo 块）。全部纯函数可测；缺省全关=逐字节现状（触发面零变化红线）。

/// rank-based 名次归一（组合分 norm 方案，此处选定）：窗内第 i 名（0 起）→ (n-1-i)/(n-1)，
/// n≤1 → 1.0（单候选满档）。取舍：RRF 终分缓降分布（r2b 观测表明rank1→15 仅衰减 ~1.5x）下
/// score-based 归一（fin/max）会把基础分压在 ~[0.67,1] 窄带——来源分失去可调度、三权重
/// 语义随查询漂移；rank-based 全窗均匀铺 [0,1]，权重语义跨查询稳定。代价=丢幅度信息
/// （断层 top1 与贴身 top2 同按 1 名次差计），实验通道可接受，报告 §norm 留档论证。
pub(crate) fn rank_norm(i: usize, n: usize) -> f64 {
    if n <= 1 { return 1.0; }
    (n - 1 - i) as f64 / (n - 1) as f64
}

/// 组合分纯函数（WeKnora 精排组合分书童版）：终分 = w_r·norm(精排分) + w_b·norm(基础分)
/// + w_s·来源分。精排信号缺席（None）→ 该项贡献 0——降级纪律「精排挂了/缺席回落基础
/// 分序」的纯函数形态：序由基础分+来源分决定，绝不整体替换、绝不失败。
pub(crate) fn combo_score(rerank_norm: Option<f64>, base_norm: f64, source: f64,
                          w_rerank: f64, w_base: f64, w_source: f64) -> f64 {
    w_rerank * rerank_norm.unwrap_or(0.0) + w_base * base_norm + w_source * source
}

/// 按来源类型分组，避免单一来源占满结果。
pub(crate) fn chunk_source_score(ctype: &str,
                                 ovr: Option<&std::collections::BTreeMap<String, f64>>) -> f64 {
    if let Some(m) = ovr {
        if let Some(v) = m.get(ctype) { return *v; }
    }
    match ctype {
        "lib" => 1.0,
        "rule" | "manual-review" => 0.9,
        "fact" => 0.8,
        "design" | "review" | "retro" => 0.7,
        "context" => 0.6,
        "git" => 0.4,
        "session" => 0.3,
        _ => 0.5,
    }
}

/// memories.type 来源分层（书童 7 型记忆体系 + 实测扩展词表 note/learning/event/
/// followup，生产只读查询）：procedure/decision/rule（可复用方法/已承诺
/// 决策/正式规则）> fact/lesson（稳定事实/可复用教训）> preference/note/context >
/// plan/learning/event/followup（意图性/过渡性条目，易过时）；未知键中性 0.5。
/// source_scores 参数逐键覆写（与 chunk 车道共用一张覆写表，键空间不重叠）。
pub(crate) fn memory_source_score(mtype: &str,
                                  ovr: Option<&std::collections::BTreeMap<String, f64>>) -> f64 {
    if let Some(m) = ovr {
        if let Some(v) = m.get(mtype) { return *v; }
    }
    match mtype {
        "procedure" | "decision" | "rule" => 0.9,
        "fact" | "lesson" => 0.8,
        "preference" | "note" | "context" => 0.6,
        "plan" | "learning" | "event" | "followup" => 0.5,
        _ => 0.5,
    }
}

/// token Jaccard（MMR 冗余度量；双方词袋皆空 → 0.0=无冗余信号，不判满冗余）。
pub(crate) fn token_jaccard<T: std::hash::Hash + Eq>(a: &std::collections::HashSet<T>,
                                                     b: &std::collections::HashSet<T>) -> f64 {
    let inter = a.intersection(b).count();
    let union = a.len() + b.len() - inter;
    if union == 0 { return 0.0; }
    inter as f64 / union as f64
}

/// MMR token-Jaccard 贪心多样性重排（WeKnora mmr.go 同构：mmr = λ·score − (1−λ)·
/// maxRedundancy）。cands 任意序（函数只按 mmr 贪心，不依赖入序）；tok_of=候选→词袋
/// （每候选调用一次并缓存，k=1 语义=直接取最高分候选）。稳定性：并列 mmr 按入序先见
/// 优先（严格更大才换）。返回 (候选键, 选取时对已选集的最大 Jaccard) 按选取顺序——
/// 第二元供逐行诊断消费（砍量/多样性证据）。
pub(crate) fn mmr_select<T, F>(cands: &[(i64, f64)], lambda: f64, tok_of: F) -> Vec<(i64, f64)>
where T: std::hash::Hash + Eq + Clone, F: Fn(i64) -> Vec<T> {
    let sets: std::collections::HashMap<i64, std::collections::HashSet<T>> =
        cands.iter().map(|(id, _)| (*id, tok_of(*id).into_iter().collect())).collect();
    let mut remaining: Vec<(i64, f64)> = cands.to_vec();
    let mut chosen: Vec<i64> = vec![];
    let mut out: Vec<(i64, f64)> = vec![];
    while !remaining.is_empty() {
        let (mut best_i, mut best_mmr, mut best_jac) = (0usize, f64::NEG_INFINITY, 0.0f64);
        for (i, (id, sc)) in remaining.iter().enumerate() {
            let bag = sets.get(id);
            let red = chosen.iter()
                .filter_map(|c| sets.get(c))
                .map(|s| bag.map(|b| token_jaccard(b, s)).unwrap_or(0.0))
                .fold(0.0f64, f64::max);
            let mmr = lambda * sc - (1.0 - lambda) * red;
            if mmr > best_mmr { best_mmr = mmr; best_i = i; best_jac = red; }
        }
        let (id, _) = remaining.remove(best_i);
        chosen.push(id);
        out.push((id, best_jac));
    }
    out
}

#[cfg(test)]
pub(crate) mod hybrid_params_tests {
    use super::*;
    use crate::agent::bm25_top; // 仅测试引用，就地导入避免 lib 构建 unused

    /// T3c：bm25 k1/b/会话降权——缺省中性（=旧常量公式），降权仅让位 "-session-" 块
    #[test]
    pub(crate) fn t3c_bm25_params_and_session_penalty() {
        let mk = |file: &str| ChunkRow {
            id: 0, file: file.into(), section: "s".into(), ctype: "doc".into(),
            date: String::new(), text: "异步队列 超时 缩短".into(), vector: vec![],
            vector_i8: None, alias: String::new(),
        };
        let rows = vec![mk("2026-09-27-session-zcode-model-io-ses.md"), mk("2026-03-04-gitlog-工单1000003.md")];
        // penalty=1.0 中性档（显式入参）：两块文本相同 → 同分同序，与旧公式逐位一致
        {
            let _g = RequestParamsGuard::arm(HybridParams { session_dump_penalty: 1.0, ..Default::default() });
            let top = bm25_top(&rows, "异步队列 超时", 2);
            assert_eq!(top.len(), 2);
            assert_eq!(top[0].file, rows[0].file, "中性档同文本下顺序须稳定");
        }
        // 缺省档：session 块须让位同文本源文档
        {
            let top = bm25_top(&rows, "异步队列 超时", 2);
            assert_eq!(top[0].file, "2026-03-04-gitlog-工单1000003.md", "缺省档 session 须让位");
        }
        // 降权 0.5：session 块须让位非 session 块
        {
            let _g = RequestParamsGuard::arm(HybridParams { session_dump_penalty: 0.5, ..Default::default() });
            let top = bm25_top(&rows, "异步队列 超时", 2);
            assert_eq!(top[0].file, "2026-03-04-gitlog-工单1000003.md", "session 降权后须让位源文档");
        }
        // 白名单扩展可解析
        let v: serde_json::Value = serde_json::from_str(
            r#"{"bm25_k1":1.2,"bm25_b":0.9,"session_dump_penalty":0.7}"#).unwrap();
        let pp = HybridParams::from_json(&v).unwrap();
        assert_eq!((pp.bm25_k1, pp.bm25_b, pp.session_dump_penalty), (1.2, 0.9, 0.7));
    }

    /// bm25_field_weight 白名单解析 + 缺省 0.0（关闭）+ 拼写拦截
    #[test]
    pub(crate) fn t3c_r4b_field_weight_param_parse() {
        assert_eq!(HybridParams::default().bm25_field_weight, 0.6, "缺省 0.6=R4b 定版（0.6.87，证据见 Default 注释）");
        let v: serde_json::Value = serde_json::from_str(r#"{"bm25_field_weight":0.6}"#).unwrap();
        let pp = HybridParams::from_json(&v).unwrap();
        assert_eq!(pp.bm25_field_weight, 0.6);
        let bad: serde_json::Value = serde_json::from_str(r#"{"bm25_field_weights":0.6}"#).unwrap();
        assert!(HybridParams::from_json(&bad).is_err(), "拼写变体必须被白名单拦截");
    }

    /// A4：请求级参数优先于进程覆盖与缺省，guard Drop 后回落（防跨请求泄漏）
    #[test]
    pub(crate) fn request_params_priority_and_clear() {
        let before = hybrid_params();
        {
            let _g = RequestParamsGuard::arm(HybridParams { rrf_k: 99.0, ..Default::default() });
            assert_eq!(hybrid_params().rrf_k, 99.0, "请求参数须最高优先");
        }
        assert_eq!(hybrid_params(), before, "guard Drop 后须回落原值");
    }

    /// A2 验收：Default 必须逐字段等于原硬编码值——
    /// 任何人不改本测试只改缺省值，基线红线即失守。
    #[test]
    pub(crate) fn hybrid_params_default_matches_hardcoded() {
        assert_eq!(HybridParams::default(), HybridParams {
            mrl_default: 512, rrf_k: 60.0, lane_k: 20,
            w_vector: 0.4, w_bm25: 0.6, w_entity: 0.3, w_temporal: 0.6, w_provenance: 0.7, entity_top: 5,
            fresh_base: 0.7, fresh_span: 0.3, fresh_halflife_days: 30.0,
            rerank_window_mult: 2,
            // T3c 补锚：bm25 旧公式常量 k1=1.5 b=0.75；会话降权缺省中性 1.0
            // bm25 旧公式常量 k1=1.5 b=0.75；会话降权 0.85=T3c 定版（证据见 Default 注释）
            bm25_k1: 1.2, bm25_b: 0.75, session_dump_penalty: 0.85,   // k1=1.2=R2a 定版（0.6.86）
            // R2b补锚：crowding 同文件限位缺省关闭（0=off），零行为漂移
            file_cap: 2,   // 0.6.105 R2b 定版（冻结网格双门槛过，证据同 Default 注）
            ticket_cap: 3,  // 0.6.142 缺省 3（0=关闭）
            // R4b补锚：字段加权缺省 0.0=关闭（file/section 仅透传不参与打分）
            bm25_field_weight: 0.6,   // R4b 定版（0.6.87）
            // H5 顺带补锚（预先存在编译破损：检索侧给 HybridParams 加了 field_generic_penalty
            // 但未同步本逐字段锚测试，cargo test 整体编译失败）——缺省 1.0=中性关闭，
            // 与 Default 硬编码一致，零行为变化；锚值归属检索侧票最终确认
            field_generic_penalty: 1.0,
            // 补锚：proof boost 缺省 0.0=关闭（第五乘法信号，消融定版前零行为漂移红线）
            proof_alpha: 0.0,
            // 补锚：中文时间窗车道缺省 0.0=关闭（第六乘法信号，消融定版前零行为漂移红线）
            temporal_boost: 0.1,   // 0.6.95 定版（五题鉴别力矩阵严格更优+锚区零回退）
            // 补锚：绝对锚定·距离梯度窗外惩罚三参缺省 0/0/30——p0=p1=0=完全关闭
            // （逐位零行为变化红线，proof_alpha 同款）；非零定版须冻结网格双门槛证据
            temporal_penalty_base: 0.0,
            temporal_penalty_grad: 0.0,
            temporal_penalty_span: 30,
            temporal_penalty_exempt_k: 0,
            // bm25-trap 修复票补锚：bm25 单路排他精排缺省双关
            bm25_fresh_eff: false,
            bm25_dup_latest: false,
            agg_note_penalty: 1.0,
            // 中-2 收口补锚：二跳双轴阈值缺省=编译常量
            two_hop_cov_min: TWO_HOP_COV_MIN,
            two_hop_top1_max: TWO_HOP_TOP1_MAX,
            // C1-③ 补锚：alias 查询侧扩展缺省三关（实验通道，产线默认不改）
            alias_query_expand: false,
            alias_query_expand_docs: 5,
            alias_query_expand_terms: 6,
            // /cap 族补锚：级联修复 缺省开（owner 定盘），三变体仍全关
            cap_cascade_fix: true,
            cap_nearmiss_swap: false,
            cap_nearmiss_delta: 0.03,
            cap_swap_better: false,
            cap_cov_swap: false,
            // 精排组合分实验票补锚：缺省全关（逐字节现状红线），三权重 0.6/0.3/0.1=
            // WeKnora 同款缺省档（仅 rerank_combo=true 时被消费）、MMR 关、λ 0.7
            rerank_combo: false,
            rerank_w: 0.6,
            basesrc_w: 0.3,
            source_w: 0.1,
            rerank_mmr: false,
            mmr_lambda: 0.7,
            source_scores: None,
        });
        let p = HybridParams::default();
        assert_eq!(p.mrl_default, 512);
        assert_eq!(p.rrf_k, 60.0);
        assert_eq!(p.lane_k, 20);
        assert_eq!(p.w_vector, 0.4);
        assert_eq!(p.w_bm25, 0.6);
        assert_eq!(p.w_entity, 0.3);
        assert_eq!(p.entity_top, 5);
        assert_eq!(p.fresh_base, FRESH_BASE);
        assert_eq!(p.fresh_span, FRESH_SPAN);
        assert_eq!(p.fresh_halflife_days, 30.0);
        assert_eq!(p.rerank_window_mult, 2);
        assert_eq!(p.file_cap, 2, "R2b 定版（0.6.105）：crowding 缺省 2（冻结网格双门槛过）");
        assert_eq!(p.ticket_cap, 3, "0.6.142：工单折叠缺省 3");
        assert_eq!(p.bm25_field_weight, 0.6, "R4b 定版（0.6.87）：双题集全正零回退档");
        assert_eq!(p.proof_alpha, 0.0, "H8 补锚：proof boost 缺省 0.0=关闭（消融定版前红线）");
        assert_eq!(p.temporal_boost, 0.1, "H7 定版（0.6.95）：席7 五题鉴别力矩阵 2/5→5/5 严格更优+锚区零回退");
        assert_eq!((p.temporal_penalty_base, p.temporal_penalty_grad, p.temporal_penalty_span),
            (0.0, 0.0, 30),
            "H7a 落地锚：窗外惩罚缺省 0/0/30=完全关闭（非零定版须冻结网格双门槛证据）");
    }

    /// crowding 同文件限位——file_cap_select 三口径选择序列。
    /// 场景：精排终分降序候选 = 同文件三块(A1,A2,A3) + 异文件两块。
    /// cap=0 必须与原 take(top_n) 行为逐位一致（验收红线）。
    #[test]
    pub(crate) fn t3c_file_cap_selection_sequences() {
        let ids = [101, 102, 103, 201, 301]; // 降序：A1,A2,A3（docs-a）/ B1（docs-b）/ C1（docs-c）
        let file_of = |id: i64| match id {
            101..=103 => Some("docs-a.md".to_string()),
            201 => Some("docs-b.md".to_string()),
            301 => Some("docs-c.md".to_string()),
            _ => None,
        };
        // cap=1：同文件只留 1 块，其余让位不同文件块
        assert_eq!(file_cap_select(&ids, file_of, 1, 3), vec![101, 201, 301]);
        // cap=2：同文件最多 2 块，第 3 块让位
        assert_eq!(file_cap_select(&ids, file_of, 2, 3), vec![101, 102, 201]);
        // cap=0=关闭：与原 take(top_n) 逐位一致
        assert_eq!(file_cap_select(&ids, file_of, 0, 3), vec![101, 102, 103]);
        // ── ticket_cap_select 三口径 ──
        let tfiles: Vec<String> = (0..6).map(|i| format!("2026-0{}-gitlog-abc{}-工单1000001-{}.md", i + 1, i, i)).collect();
        let t_of = |id: i64| Some(tfiles[(id - 1) as usize].clone());
        let tids = vec![1i64, 2, 3, 4, 5, 6];
        assert_eq!(ticket_cap_select(&tids, |id| t_of(id), 3, 5, None), vec![1, 2, 3],
            "全同键场景：至多 cap 条（top_n 无法凑满，让位无候选可补）");
        // 更正场景：同键 4 条 + 无键 2 条混排，cap=3
        let mixed = vec![1i64, 2, 3, 4, 7, 8];  // 1-4 同工单，7/8 无键
        let mix_of = |id: i64| if id <= 4 { t_of(id) } else { Some("2026-10-01-lib-notes.md".into()) };
        assert_eq!(ticket_cap_select(&mixed, mix_of, 3, 6, None), vec![1, 2, 3, 7, 8],
            "同键第 4 条让位，无键候选补位");
        assert_eq!(ticket_cap_select(&mixed, mix_of, 0, 6, None), vec![1, 2, 3, 4, 7, 8], "cap=0 关闭");
        assert_eq!(ticket_of_file("2026-05-07-gitlog-09b4-工单1000005-认证.md").as_deref(), Some("1000005"));
        assert_eq!(ticket_of_file("2026-08-05-nmem-rule-6eff.md"), None, "无工单号→None");
        assert_eq!(ticket_of_file("提及工单12四位的.md"), None, "四位数字不匹配（严格 5-8 位）");
        assert_eq!(ticket_cap_select(&mixed, mix_of, 3, 6, Some("1000001")), vec![1, 2, 3, 4, 7, 8],
            "查询点名的工单豁免：同键全选不受 cap");
        assert_eq!(file_cap_select(&ids, file_of, 0, 10), vec![101, 102, 103, 201, 301],
            "cap=0 取额超候选数=全量 take 语义");
        // cap 大于任何单文件块数 → 退化为 cap=0 同序
        assert_eq!(file_cap_select(&ids, file_of, 5, 3), vec![101, 102, 103]);
        // 候选耗尽（cap=1、取额 10）→ 仅 3 条可出，不凑数
        assert_eq!(file_cap_select(&ids, file_of, 1, 10), vec![101, 201, 301]);
        // cap=1 取额 2：A1 后 A2/A3 被跳过，取
        assert_eq!(file_cap_select(&ids, file_of, 1, 2), vec![101, 201]);
        // file 未知候选跳过（do_hybrid_timed 输出装配段本会过滤掉）
        assert_eq!(file_cap_select(&[401, 101], file_of, 1, 2), vec![101]);
        // from_json 白名单扩展：file_cap 可解析；未知字段仍报错（防拼写白跑整轮）
        let v: serde_json::Value = serde_json::from_str(r#"{"file_cap":2}"#).unwrap();
        let pp = HybridParams::from_json(&v).unwrap();
        assert_eq!(pp.file_cap, 2);
        let bad: serde_json::Value = serde_json::from_str(r#"{"file_caps":2}"#).unwrap();
        assert!(HybridParams::from_json(&bad).is_err(), "拼写变体必须被白名单拦截");
    }

    /// 覆盖注入往返：set 后 hybrid_params 返回覆盖值；二次 set 拒绝（评测确定性）。
    /// 进程级单例——本测试只注入 Default 等价值，防污染同进程其他测试。
    #[test]
    pub(crate) fn hybrid_params_override_roundtrip() {
        assert!(set_hybrid_params(HybridParams::default()), "首次注入应成功");
        assert!(!set_hybrid_params(HybridParams::default()), "二次注入应被拒绝");
        assert_eq!(hybrid_params(), HybridParams::default());
        // JSON 往返：部分字段覆盖 + 未覆盖字段走缺省 + 未知字段报错（from_json 白名单）
        let partial = HybridParams::from_json(&serde_json::json!({"rrf_k": 61.0})).unwrap();
        assert_eq!(partial.rrf_k, 61.0);
        assert_eq!(partial.lane_k, 20, "未覆盖字段必须保持缺省");
        assert!(HybridParams::from_json(&serde_json::json!({"no_such_field": 1})).is_err(),
            "未知字段必须解析失败（防跑批整轮白跑的拼写错误）");
    }

    /// 参数值域校验——rrf_k≤0（RRF 分母 rank=0 处归零，w=0 时
    /// 0/0=NaN→融合排序 unwrap panic）/负权重（反转车道贡献）/零窗参数（静默空窗）
    /// 必须在 from_json 拦截（与拼写变体拦截同口径）；合法边界不误伤。
    #[test]
    pub(crate) fn f7_param_domain_validation() {
        // rrf_k 坏值：-1（分母恰归零）与 0 皆拦
        for bad in [-1.0f64, 0.0] {
            let v = serde_json::json!({"rrf_k": bad});
            let err = HybridParams::from_json(&v).err()
                .unwrap_or_else(|| panic!("rrf_k={bad} 须被值域拦截"));
            assert!(err.contains("rrf_k"), "报错须指明字段: {err}");
        }
        // 负权重：任一车道负值皆拦
        for k in ["w_vector", "w_bm25", "w_entity"] {
            let v = serde_json::json!({k: -0.1});
            assert!(HybridParams::from_json(&v).is_err(), "{k}<0 须被拦截");
        }
        // 零窗参数：top_n 类参数为 0 = 静默空车道/空输出
        for k in ["lane_k", "entity_top", "rerank_window_mult"] {
            let v = serde_json::json!({k: 0});
            assert!(HybridParams::from_json(&v).is_err(), "{k}=0 须被拦截");
        }
        // 合法边界不误伤：rrf_k 小正值、权重 0（合法关车道档）、file_cap=0（合法关闭档）、lane_k=1
        let ok = HybridParams::from_json(&serde_json::json!(
            {"rrf_k": 0.5, "w_entity": 0.0, "file_cap": 0, "lane_k": 1})).unwrap();
        assert_eq!((ok.rrf_k, ok.w_entity, ok.file_cap, ok.lane_k), (0.5, 0.0, 0, 1));
        // 空对象=全缺省，Default 本身须过值域（缺省即合法的回归锚）
        assert!(HybridParams::from_json(&serde_json::json!({})).is_ok());
    }
}

/// 查询嵌入有界车道——裸线程消化 Embedder panic/卡死，超时返回 None 降级。
/// hybrid/vector 两模式共用（bm25 道不受影响）。
pub(crate) fn embed_query_bounded(query: &str, wait: std::time::Duration) -> Option<Vec<f32>> {
    let (tx, rx) = std::sync::mpsc::channel();
    let q = query.to_string();
    std::thread::spawn(move || { let _ = tx.send(embed_query_shared(&q)); });
    rx.recv_timeout(wait).ok()
}

pub(crate) fn do_hybrid(query: &str, top_n: usize, mode: Option<&str>, space: Option<&str>,
             graph_lanes: bool, do_fresh: bool) -> Vec<serde_json::Value> {
    do_hybrid_timed(query, top_n, mode, space, graph_lanes, do_fresh, None).0
}

/// R2bcrowding 同文件限位——贪心选择（可测纯函数版）。
/// 输入 `ids` 须为最终精排降序的候选 id 序列；`file_of` 为 id→file 查找。
/// 语义：cap>0 时自高至低扫描，某 file 已选条数达 cap 即跳过该候选（让位后续不同文件块），
/// 直至取满 top_n 或候选耗尽；file 未知的候选跳过（输出装配段本就会过滤掉）。
/// cap=0 恒等 take(top_n)（关闭，零行为漂移）。
pub(crate) fn file_cap_select<F>(ids: &[i64], file_of: F, cap: usize, top_n: usize) -> Vec<i64>
where F: Fn(i64) -> Option<String> {
    if cap == 0 {
        return ids.iter().take(top_n).copied().collect();
    }
    let mut per_file: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut sel: Vec<i64> = Vec::with_capacity(top_n);
    for id in ids {
        if sel.len() >= top_n { break; }
        let Some(f) = file_of(*id) else { continue; };
        let c = per_file.entry(f).or_insert(0);
        if *c >= cap { continue; }
        *c += 1;
        sel.push(*id);
    }
    sel
}

/// 按文件名中的工单号限制同组候选，零表示不限制，无工单号时不分组。
pub(crate) fn ticket_of_file(file: &str) -> Option<String> {
    static RE: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"工单(\d{5,8})").unwrap());
    RE.captures(file).map(|c| c[1].to_string())
}

pub(crate) fn ticket_cap_select<F>(ids: &[i64], file_of: F, cap: usize, top_n: usize, exempt: Option<&str>) -> Vec<i64>
where F: Fn(i64) -> Option<String> {
    if cap == 0 {
        return ids.iter().take(top_n).copied().collect();
    }
    let mut per_ticket: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut sel: Vec<i64> = Vec::with_capacity(top_n);
    for id in ids {
        if sel.len() >= top_n { break; }
        let Some(t) = file_of(*id).and_then(|f| ticket_of_file(&f)) else {
            sel.push(*id);   // 无工单键：不受限照选
            continue;
        };
        if Some(t.as_str()) == exempt { sel.push(*id); continue; }   // 查询点名豁免
        let c = per_ticket.entry(t).or_insert(0);
        if *c >= cap { continue; }
        *c += 1;
        sel.push(*id);
    }
    sel
}

// 只有通过两种限制的候选才同时消耗两个分组的名额。

/// 单趟双条件贪心（级联席位损耗修复核）：一次扫描同时维护 file/ticket 两族计数，
/// 被一族拦下不消耗另一族席位，窗口回填至 top_n。语义与两段串行逐族同款：
/// `file_cap>0` 且 file 未知 → 跳过（与 file_cap_select 口径一致）；ticket 未知/查询
/// 点名豁免键 → 不受限照选（与 ticket_cap_select 口径一致）；**file_cap=0 → 整级关停
/// 直通 top_n（legacy 口径，不允许任何开关在本角落静默引入工单折叠）**；
/// ticket_cap=0 仅关本维。
/// 契约：ticket_of 须为 file_of 的函数（生产接线 tkt_of=ticket_of_file∘
/// file_of）——该前提下被 ticket 拦的候选留下的 file 浪费计数无害（同 file 后续候选
/// 必被同一 ticket 拦）；若允许独立 ticket 键，浪费计数理论上可致窗口缩水。
/// 守卫不变式（对抗专测锁定）：输出内每 file ≤ file_cap、每 ticket ≤ ticket_cap。
pub(crate) fn cap_select_single_pass<F, G>(ids: &[i64], file_of: F, ticket_of: G,
    file_cap: usize, ticket_cap: usize, top_n: usize, exempt: Option<&str>) -> Vec<i64>
where F: Fn(i64) -> Option<String>, G: Fn(i64) -> Option<String> {
    let mut per_file: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut per_ticket: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut sel: Vec<i64> = Vec::with_capacity(top_n);
    if file_cap == 0 {
        // 整级关停（legacy file_cap_select cap==0 先例同款；）
        return ids.iter().take(top_n).copied().collect();
    }
    for id in ids {
        if sel.len() >= top_n { break; }
        // file 维（cap=0 关闭；键缺失跳过=file_cap_select 口径）
        if file_cap > 0 {
            match file_of(*id) {
                Some(f) => {
                    let c = per_file.entry(f).or_insert(0);
                    if *c >= file_cap { continue; }
                    *c += 1;
                }
                None => continue,
            }
        }
        // ticket 维（cap=0 关闭；键缺失/查询点名豁免不受限=ticket_cap_select 口径）
        if ticket_cap > 0 {
            match ticket_of(*id) {
                Some(t) if Some(t.as_str()) != exempt => {
                    let c = per_ticket.entry(t).or_insert(0);
                    if *c >= ticket_cap { continue; }   // 注意：上方 file 计数已 +1（浪费计数）——
                    // 无害性由「ticket 键=file 键的函数」契约保证；级联损耗真正的根除点=
                    // 单趟扫描+纯尾席回填（见函数 doc 契约，）
                    *c += 1;
                }
                _ => {}
            }
        }
        sel.push(*id);
    }
    sel
}

/// cap 换席精排（纯函数；三变体共用框架）：`sel`=当选择窗（fin 降序已保证），
/// `pool_rest`=未选池（fin 降序），对每个未选候选按族（file/ticket）找换席目标。
/// 换席谓词（开关独立、可组合，任一成立即对目标席准换）：
/// better（变体 b 严格档）：候选 fin > 目标 fin（零 fin 损耗）；
/// nearmiss（变体 a 近失档）：候选 fin ≥ 窗口地板×(1−δ)（噪声带内家族重分配，
/// 允许 fin 逆换）；
/// cov（变体 c 覆盖档）：候选查询词面覆盖数 > 目标覆盖数（fin 无门槛）。
/// 目标席=同族在窗席位中按谓词+帽不变式筛选后的最低 fin 席；换席前后
/// 每 file ≤ file_cap、每 ticket ≤ ticket_cap 逐族校验（违反即放弃——守卫不弱化）。
/// floor 随换席重算；pool_rest 每候选只考察一次（换出席不回池——有界确定性）。
/// 全关（三开关 false）=恒等返回（逐位现状）。
pub(crate) fn cap_refine_select<F1, F2, G, C>(
    sel: &[i64], pool_rest: &[i64],
    fin_of: F1, file_of: F2, ticket_of: G, cov_of: C,
    file_cap: usize, ticket_cap: usize,
    nearmiss: bool, delta: f64, better: bool, covswap: bool) -> Vec<i64>
where F1: Fn(i64) -> f64, F2: Fn(i64) -> Option<String>,
      G: Fn(i64) -> Option<String>, C: Fn(i64) -> usize {
    if !nearmiss && !better && !covswap { return sel.to_vec(); }
    let mut cur: Vec<i64> = sel.to_vec();
    let mut file_cnt: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut tkt_cnt: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for id in &cur {
        if let Some(f) = file_of(*id) { *file_cnt.entry(f).or_insert(0) += 1; }
        if let Some(t) = ticket_of(*id) { *tkt_cnt.entry(t).or_insert(0) += 1; }
    }
    let families_of = |id: i64| -> (Option<String>, Option<String>) {
        (file_of(id), ticket_of(id))
    };
    for c in pool_rest {
        if cur.len() == 0 { break; }
        let (cf, ct) = families_of(*c);
        if cf.is_none() && ct.is_none() { continue; }   // 无族候选无从换席
        let cfin = fin_of(*c);
        let ccov = cov_of(*c);
        // floor=当前窗最低 fin（每次换席后重算）
        let floor = cur.iter().map(|id| fin_of(*id)).fold(f64::INFINITY, f64::min);
        // 换席资格（候选侧）：nearmiss 带宽 / better 无候选侧门槛（对目标侧比）/ cov 无门槛
        let nearmiss_ok = nearmiss && cfin >= floor * (1.0 - delta);
        if !nearmiss_ok && !better && !covswap { continue; }
        // 目标席扫描：同族在窗、目标侧谓词可换、换后帽不变式成立；取最低 fin 合格席
        let mut target: Option<(usize, f64)> = None;   // (cur 下标, fin)
        for (i, sid) in cur.iter().enumerate() {
            let (sf, st) = families_of(*sid);
            let same_family = match (&cf, &sf) {
                (Some(a), Some(b)) if a == b => true,
                _ => match (&ct, &st) { (Some(a), Some(b)) if a == b => true, _ => false },
            };
            if !same_family { continue; }
            let sfin = fin_of(*sid);
            // 目标侧谓词：better 须严格升 fin；cov 须覆盖严格大；nearmiss 无目标侧门槛
            let pred = (nearmiss && nearmiss_ok)
                || (better && cfin > sfin)
                || (covswap && ccov > cov_of(*sid));
            if !pred { continue; }
            // 帽不变式试算：c 进（其族 +1）、s 出（其族 −1），逐族校验
            let mut ok = true;
            if let Some(f) = &cf {
                let mut n = file_cnt.get(f).copied().unwrap_or(0);
                if sf.as_ref() == Some(f) { n -= 1; }
                n += 1;
                if file_cap > 0 && n > file_cap { ok = false; }
            }
            if ok { if let Some(t) = &ct {
                let mut n = tkt_cnt.get(t).copied().unwrap_or(0);
                if st.as_ref() == Some(t) { n -= 1; }
                n += 1;
                if ticket_cap > 0 && n > ticket_cap { ok = false; }
            } }
            if ok {
                let better_target = match target { Some((_, tf)) => sfin < tf, None => true };
                if better_target { target = Some((i, sfin)); }
            }
        }
        if let Some((i, _)) = target {
            let out_id = cur[i];
            let (of, ot) = families_of(out_id);
            // 计数落账：出席 −1、候选 +1（键缺失不计=无族席不占帽）
            if let Some(f) = of {
                let e = file_cnt.get_mut(&f).unwrap();
                *e = e.saturating_sub(1);
            }
            if let Some(t) = ot {
                let e = tkt_cnt.get_mut(&t).unwrap();
                *e = e.saturating_sub(1);
            }
            if let Some(f) = &cf { *file_cnt.entry(f.clone()).or_insert(0) += 1; }
            if let Some(t) = &ct { *tkt_cnt.entry(t.clone()).or_insert(0) += 1; }
            cur[i] = *c;
        }
    }
    cur
}

/// /cap 族语义治理单测：级联修复 + 三变体（近失/严格/覆盖）+ 参数通道 +
/// 对抗性防霸窗专测（单文件 20 块 / 同工单 10 块——守卫不弱化锁定面）。
#[cfg(test)]
pub(crate) mod r2bc_cap_semantics_tests {
    use super::*;

    /// file_cap=0=整级关停（legacy 口径）——ticket 维同时失效直通 top_n，
    /// 不因单趟分支按维独立判 cap 而静默引入工单折叠
    #[test]
    pub(crate) fn r2bc_file_cap_zero_shuts_down_whole_cap_level() {
        // fA×3（103 触发 file_cap=2）+ fB×2（202 触发 ticket 1000003≥3）+ fT2 候选
        let ids = vec![101, 102, 103, 201, 202, 301, 601];
        // file_cap=0：整级关停，即便 ticket_cap=3 也不折叠——直通前 4 席（含 103）
        let out = cap_select_single_pass(&ids, test_file_of, tkt, 0, 3, 4, None);
        assert_eq!(out, vec![101, 102, 103, 201], "file_cap=0 整级关停：直通前 4 席");
        // 对照：file_cap=2 时双维折叠生效（103 让位→201 入，202/301 被工单 1000003 拦→601 入）
        let capped = cap_select_single_pass(&ids, test_file_of, tkt, 2, 3, 4, None);
        assert_eq!(capped, vec![101, 102, 201, 601], "file_cap>0 时折叠生效（防退化断言）");
    }

    /// 工单键提取辅助：测试文件名 "fA-工单1000003" → Some("1000003")
    fn tkt(id: i64) -> Option<String> {
        // 测试约定：file_of 返回的字符串即文件名，直接走真实 ticket_of_file 正则
        test_file_of(id).and_then(|f| ticket_of_file(&f))
    }
    /// 测试族表：id → 文件名（file 键与工单键同源，ticket_of_file 从文件名正则提取）
    fn test_file_of(id: i64) -> Option<String> {
        let f = match id {
            // 同族竞争场景：同工单 1000003 五个文件 + 异工单 t2/t3
            101..=104 => format!("fA-工单1000003"),
            201..=203 => format!("fB-工单1000003"),
            301..=303 => format!("fC-工单1000003"),
            401..=403 => format!("fD-工单1000003"),
            501..=503 => format!("fE-工单1000003"),
            601..=603 => format!("fT2-工单1000006"),
            701..=703 => format!("fT3-工单1000007"),
            801..=803 => format!("fNone"),            // 无工单键
            902 => format!("fB-工单1000003"),         // better 测试：fB 逆位席（近失/覆盖换入形态）
            _ => format!("f{id}"),
        };
        Some(f)
    }

    /// 参数通道：缺省四参全关 + delta 缺省 0.03 + from_json 解析 + 拼写/值域拦截
    #[test]
    pub(crate) fn r2bc_param_channel_defaults_and_whitelist() {
        let d = HybridParams::default();
        assert!(d.cap_cascade_fix, "级联修复 0.6.183 起缺省开（owner 定盘；回滚=params 显式 false 或 ST_HYBRID_PARAMS）");
        assert!(!d.cap_nearmiss_swap && !d.cap_swap_better && !d.cap_cov_swap,
            "三变体缺省全关（网格定盘前红线）");
        assert_eq!(d.cap_nearmiss_delta, 0.03, "δ 缺省=3%");
        let v: serde_json::Value = serde_json::from_str(
            r#"{"cap_cascade_fix":true,"cap_nearmiss_swap":true,"cap_nearmiss_delta":0.05,
                "cap_swap_better":true,"cap_cov_swap":true}"#).unwrap();
        let p = HybridParams::from_json(&v).unwrap();
        assert!(p.cap_cascade_fix && p.cap_nearmiss_swap && p.cap_swap_better && p.cap_cov_swap);
        assert_eq!(p.cap_nearmiss_delta, 0.05);
        // 拼写拦截（防白跑整轮）
        let bad: serde_json::Value = serde_json::from_str(r#"{"cap_cascade":"on"}"#).unwrap();
        assert!(HybridParams::from_json(&bad).is_err(), "拼写变体必须被白名单拦截");
        // δ 值域：(0,1]，0/负/超 1 一律拒
        for bad_d in [0.0, -0.1, 1.5] {
            let v: serde_json::Value =
                serde_json::from_str(&format!(r#"{{"cap_nearmiss_delta":{bad_d}}}"#)).unwrap();
            assert!(HybridParams::from_json(&v).is_err(), "δ={bad_d} 必须被值域校验拒绝");
        }
        let ok: serde_json::Value = serde_json::from_str(r#"{"cap_nearmiss_delta":1.0}"#).unwrap();
        assert_eq!(HybridParams::from_json(&ok).unwrap().cap_nearmiss_delta, 1.0);
    }

    /// 级联席位损耗复现锚：串行两段在 同族竞争场景（同工单 4 席竞争 + 异工单回填不足）
    /// 下窗口缩水，单趟双条件修复且守卫不变式逐族成立
    #[test]
    pub(crate) fn r2bc_cascade_loss_serial_vs_single_pass() {
        // 候选（fin 降序）：id 越小 fin 越高（测试约定）
        // 工单 1000003 家族占 r1..r5（5 个不同文件、每文件 1 块）→ file_cap=2 全放行，
        // ticket_cap=3 在第二段拦下第 4、5 席 → 串行输出 3/5（缩水 2 席）
        let ids: Vec<i64> = vec![101, 201, 301, 401, 501, 601, 701, 801];
        let top_n = 5;
        let serial = ticket_cap_select(
            &file_cap_select(&ids, test_file_of, 2, top_n), test_file_of, 3, top_n, None);
        assert_eq!(serial.len(), 3, "串行两段缩水复现：5 席预算只出 3 席（病理锚）");
        assert_eq!(serial, vec![101, 201, 301], "被拦的第 4/5 席让同工单家族白耗名额");
        let single = cap_select_single_pass(&ids, test_file_of, tkt, 2, 3, top_n, None);
        assert_eq!(single.len(), 5, "单趟双条件：被 ticket 拦不消耗 file 席，回填至 5 席");
        assert_eq!(single, vec![101, 201, 301, 601, 701],
            "回填的是异工单/无键块（601=工单1000006、701=工单1000007）");
        // 守卫不变式：输出内每 ticket ≤3
        let mut cnt: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
        for id in &single {
            if let Some(t) = tkt(*id) { *cnt.entry(t).or_insert(0) += 1; }
        }
        assert!(cnt.values().all(|&c| c <= 3), "ticket_cap=3 不变式保持: {cnt:?}");
        // 交互自由场景等价性：无级联损耗时单趟=串行（逐族同款语义）
        let ids2: Vec<i64> = vec![801, 802, 803, 101, 201, 301];
        let s_legacy = ticket_cap_select(
            &file_cap_select(&ids2, test_file_of, 2, 5), test_file_of, 3, 5, None);
        let s_single = cap_select_single_pass(&ids2, test_file_of, tkt, 2, 3, 5, None);
        assert_eq!(s_legacy, s_single, "无交叉拦截时两形态逐位等价（缺陷 #6 成立域）");
    }

    /// 变体 b（严格择优）可达面测试：fin 降序单趟扫描的「前缀性」使原始窗上
    /// 被拦候选 fin 恒 ≤ 同族全部在窗席——better 单独开启=恒等（解析性零触发锚）；
    /// 只有近失/覆盖换席制造 fin 逆位后，better 才作为二次严格修复面触发。
    #[test]
    pub(crate) fn r2bc_refine_better_swap() {
        // 1) 原始窗 + 被拦候选 fin 低于同族全部在窗席（唯一可达形态）→ 不换
        let sel = vec![101, 601, 201, 301, 602];
        let rest = vec![501];   // 501 fin .00882 < 家族最低席 301 fin .00938
        let same = cap_refine_select(&sel, &rest, fin_of_test, test_file_of, tkt, |_| 0, 2, 3,
            false, 0.03, true, false);
        assert_eq!(same, sel, "better 单独开启=恒等（前缀性：被拦候选 fin ≤ 同族在窗席）");
        // 2) fin 逆位窗（模拟近失/覆盖换席后 y=902 fin .0095 占 fB/t1 席）：
        // 201(fin .00952) 被拦在池 → 严格升 fin 修复：201 换入 902 席（同族 fB/t1）
        let inv = vec![101, 902];               // 101(fA/t1 .00984) + 902(fB/t1 .0095 逆位)
        let repaired = cap_refine_select(&inv, &[201], fin_of_test, test_file_of, tkt, |_| 0, 2, 3,
            false, 0.03, true, false);
        assert_eq!(repaired, vec![101, 201], "严格升 fin 修复逆位（.00952 > .0095）");
        let mut cnt: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
        for id in &repaired { if let Some(t) = tkt(*id) { *cnt.entry(t).or_insert(0) += 1; } }
        assert!(cnt.values().all(|&c| c <= 3), "修复后 ticket 帽不变式保持: {cnt:?}");
        // 3) 逆位席但候选 fin 更低（202 fin .0070 < 902 fin .0095，同族 fB/t1）
        // → better 拒绝（只允许严格升 fin）
        let rejected = cap_refine_select(&inv, &[202], fin_of_test, test_file_of, tkt, |_| 0, 2, 3,
            false, 0.03, true, false);
        assert_eq!(rejected, inv, "候选 fin 不高于逆位席——严格升 fin 不满足不换");
    }

    /// 变体 a（近失豁免）：窗口为 5 的测试 形态——同工单家族满帽、近失块（δ 带内）逆 fin 换入
    /// 家族最低席；δ 带外不换；家族不在窗不换
    #[test]
    pub(crate) fn r2bc_refine_nearmiss_swap() {
        // 窗=[101(.00984) 601(.00968) 201(.00952) 301(.00938) 602(.00896)]（地板 .00896）
        // 池外：501(.00882, 工单1000003 第 4 文件、file fE 无在窗席)——δ=3% 带内
        // （.00882 ≥ .00896×0.97=.00869）；家族 1000003 在窗 3 席（101/201/301）
        let sel = vec![101, 601, 201, 301, 602];
        let rest = vec![501];
        let fin = |id: i64| fin_of_test(id);
        let swapped = cap_refine_select(&sel, &rest, fin, test_file_of, tkt, |_| 0, 2, 3,
            true, 0.03, false, false);
        assert_eq!(swapped, vec![101, 601, 201, 501, 602],
            "501 近失换入家族最低席 301（fin 逆换允许）；file/ticket 计数不变");
        let mut cnt: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
        for id in &swapped { if let Some(t) = tkt(*id) { *cnt.entry(t).or_insert(0) += 1; } }
        assert_eq!(cnt.get("1000003"), Some(&3), "换席后 ticket_cap=3 不变式保持");
        // δ 带外（501 fin 压到地板 −10%）：不换
        let fin_far = |id: i64| if id == 501 { 0.008_06 } else { fin_of_test(id) };
        let not_swapped = cap_refine_select(&sel, &rest, fin_far, test_file_of, tkt, |_| 0, 2, 3,
            true, 0.03, false, false);
        assert_eq!(not_swapped, sel, "带外近失候选不触发换席");
        // 家族不在窗：501 换成全新工单家族（无在窗席）→ 不换
        let rest_alien = vec![703];
        let alien = cap_refine_select(&sel, &rest_alien, fin, test_file_of, tkt, |_| 0, 2, 3,
            true, 0.03, false, false);
        assert_eq!(alien, sel, "家族不在窗的近失候选不换席");
    }

    /// 变体 c（覆盖择优）：fresh 抬分挤掉同族覆盖块——候选覆盖数严格大于家族在窗
    /// 最低覆盖席时换入（无 fin 门槛）；覆盖相等/更低不换
    #[test]
    pub(crate) fn r2bc_refine_cov_swap() {
        // 窗=[801(.010, cov0) 101(.009, cov1) 802(.008, cov0)]，池外 201(.005, cov2)
        // 201 与 101 同工单家族（1000003）→ 覆盖 2>1 换入 101；file 维 fB 计数不变
        let sel = vec![801, 101, 802];
        let rest = vec![201];
        let cov = |id: i64| if id == 201 { 2 } else if id == 101 { 1 } else { 0 };
        let swapped = cap_refine_select(&sel, &rest, fin_of_test, test_file_of, tkt, cov, 2, 3,
            false, 0.03, false, true);
        assert_eq!(swapped, vec![801, 201, 802], "覆盖 2>1：201 换入 101 席（fin 逆换允许）");
        // 覆盖相等：不换
        let cov_eq = |id: i64| if id == 201 { 1 } else if id == 101 { 1 } else { 0 };
        let same = cap_refine_select(&sel, &rest, fin_of_test, test_file_of, tkt, cov_eq, 2, 3,
            false, 0.03, false, true);
        assert_eq!(same, sel, "覆盖不严格大于目标席不换");
        // 全关恒等：三开关 false 原样返回
        let off = cap_refine_select(&sel, &rest, fin_of_test, test_file_of, tkt, cov, 2, 3,
            false, 0.03, false, false);
        assert_eq!(off, sel);
    }

    /// 对抗专测（红线：防霸窗守卫不弱化）——单文件 20 块：任何变体组合下输出内
    /// 每 file ≤ file_cap=2，窗口长度不因换席膨胀
    #[test]
    pub(crate) fn r2bc_adversarial_single_file_20_blocks() {
        // fX 同文件 20 块（fin 最高）+ 30 个异文件块（fin 低）→ top_n=10
        let mut ids: Vec<i64> = (1001..1021).collect();      // 20 块同文件 fX（无工单键→避开 ticket 维干扰）
        let mut others: Vec<i64> = (2001..2031).collect();  // 30 块各异文件
        ids.append(&mut others);
        let file_of = |id: i64| Some(format!("fX" )).map(|s| if (1001..1021).contains(&id) { s } else { format!("fO{id}") });
        let no_tkt = |_: i64| -> Option<String> { None };
        let combos = [
            (true, false, false, false), (false, true, false, false), (false, false, true, false),
            (false, false, false, true), (true, true, true, true),
        ];
        for (fix, nm, bt, cv) in combos {
            let single = cap_select_single_pass(&ids, file_of, no_tkt, 2, 3, 10, None);
            let rest: Vec<i64> = ids.iter().copied()
                .filter(|id| !single.contains(id)).collect();
            let out = cap_refine_select(&single, &rest, |id| fin_of_adv(id), file_of, no_tkt,
                |id| if (1001..1021).contains(&id) { 9 } else { 1 }, 2, 3, nm, 0.03, bt, cv);
            assert_eq!(out.len(), 10, "combo fix={fix} nm={nm} bt={bt} cv={cv}: 窗口长度保持");
            let mut per_file: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
            for id in &out { *per_file.entry(file_of(*id).unwrap()).or_insert(0) += 1; }
            assert!(per_file.values().all(|&c| c <= 2),
                "combo fix={fix} nm={nm} bt={bt} cv={cv}: file_cap=2 防霸窗不弱化: {per_file:?}");
            assert_eq!(per_file.get("fX"), Some(&2), "同文件 20 块场景 fX 恰 2 席");
        }
    }

    /// 对抗专测（红线）——同工单 10 块（跨 10 文件）：任何变体组合下输出内
    /// 每 ticket ≤ ticket_cap=3；查询点名豁免语义与 legacy 一致（该键全选不受限）
    #[test]
    pub(crate) fn r2bc_adversarial_same_ticket_10_blocks() {
        // 同工单 1000003 × 10 文件各 1 块（fin 最高）+ 40 个无键异文件块
        let mut ids: Vec<i64> = (1001..1011).collect();
        let mut others: Vec<i64> = (2001..2041).collect();
        ids.append(&mut others);
        let file_of = |id: i64| Some(if (1001..1011).contains(&id) {
            format!("fT{id}-工单1000003")
        } else {
            format!("fO{id}")
        });
        let tkt_of = |id: i64| file_of(id).and_then(|f| ticket_of_file(&f));
        let combos = [
            (true, false, false, false), (false, true, false, false), (false, false, true, false),
            (false, false, false, true), (true, true, true, true),
        ];
        for (fix, nm, bt, cv) in combos {
            let single = cap_select_single_pass(&ids, file_of, tkt_of, 2, 3, 10, None);
            let rest: Vec<i64> = ids.iter().copied()
                .filter(|id| !single.contains(id)).collect();
            let out = cap_refine_select(&single, &rest, |id| fin_of_adv(id), file_of, tkt_of,
                |id| if (1001..1011).contains(&id) { 9 } else { 1 }, 2, 3, nm, 0.03, bt, cv);
            let mut per_tkt: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
            for id in &out {
                if let Some(t) = tkt_of(*id) { *per_tkt.entry(t).or_insert(0) += 1; }
            }
            assert!(per_tkt.values().all(|&c| c <= 3),
                "combo fix={fix} nm={nm} bt={bt} cv={cv}: ticket_cap=3 防霸窗不弱化: {per_tkt:?}");
            assert_eq!(per_tkt.get("1000003"), Some(&3), "同工单 10 块场景恰 3 席");
            // 单趟基线（不经换席）也不超帽——修复路径自身守卫
            let mut per_tkt_sp: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
            for id in &single {
                if let Some(t) = tkt_of(*id) { *per_tkt_sp.entry(t).or_insert(0) += 1; }
            }
            assert!(per_tkt_sp.values().all(|&c| c <= 3), "单趟路径 ticket_cap 不变式");
        }
        // 查询点名豁免：query="工单1000003" → 该键不受限（与 legacy ticket_cap_select 一致）
        let single = cap_select_single_pass(&ids, file_of, tkt_of, 2, 3, 10, Some("1000003"));
        let t_cnt = single.iter().filter(|id| (1001..1011).contains(*id)).count();
        assert!(t_cnt > 3, "豁免键超 cap 照选（实测 {t_cnt} 席）");
    }

    /// OFF 等价锚（单测层）：变体全关时 cap_refine_select 恒等；cap_cascade_fix 显式
    /// false 不进入新分支由管线分支条件保证（cap_new_on 短路；缺省开）——
    /// 运行时完全等价由沙盒
    /// 双二进制对照面取证（ 锚）。
    #[test]
    pub(crate) fn r2bc_off_identity_and_default_anchor() {
        let sel = vec![101, 601, 201];
        let rest = vec![301, 501];
        let out = cap_refine_select(&sel, &rest, fin_of_test, test_file_of, tkt, |_| 0, 2, 3,
            false, 0.03, false, false);
        assert_eq!(out, sel, "三开关全关=恒等（OFF 锚）");
        // 单趟 vs legacy 在「file 维先拦」场景等价：同文件 3 块 file_cap=2 全拦第 3 块
        let ids = vec![101, 102, 103, 801];
        let legacy = ticket_cap_select(&file_cap_select(&ids, test_file_of, 2, 3), test_file_of, 3, 3, None);
        let single = cap_select_single_pass(&ids, test_file_of, tkt, 2, 3, 3, None);
        assert_eq!(legacy, single);
    }

    /// 测试 fin 表：id 序即 fin 序（10 系 < 9 系 < … 递减），501/601/602 特例供近失档
    fn fin_of_test(id: i64) -> f64 {
        match id {
            901 => 0.0100, 902 => 0.0095, 903 => 0.0090,
            101 => 0.00984, 601 => 0.00968, 201 => 0.00952, 301 => 0.00938, 602 => 0.00896,
            501 => 0.00882,
            801 => 0.0100, 802 => 0.0080,
            102 => 0.0090, 103 => 0.0085,
            _ => 0.0070,
        }
    }
    /// 对抗专测 fin 表：id 越小 fin 越高（1001 系最高、2000 系递减）
    fn fin_of_adv(id: i64) -> f64 { -(id as f64) / 1_000_000.0 }
}

// ═══ 精排组合分实验票单测（WeKnora P1 吸收）═══
// 参数通道锚（r2b 先例：白名单+拼写拦截+逐字段缺省锚）/组合分纯函数/来源分层/MMR
// token-Jaccard/降级纪律（rerank 缺席项 0）/MMR×combo 组合语义（单独开启=no-op 锚）。
#[cfg(test)]
pub(crate) mod rerank_combo_tests {
    use super::*;

    /// 参数通道锚：7 新字段白名单解析 + 缺省全关（逐字节现状红线）+ 拼写变体拦截
    #[test]
    pub(crate) fn rerank_combo_param_parse_and_defaults() {
        let d = HybridParams::default();
        assert!(!d.rerank_combo, "rerank_combo 缺省 false=逐字节现状红线");
        assert!(!d.rerank_mmr, "rerank_mmr 缺省 false");
        assert_eq!((d.rerank_w, d.basesrc_w, d.source_w), (0.6, 0.3, 0.1), "三权重缺省=WeKnora 同款档");
        assert_eq!(d.mmr_lambda, 0.7, "λ 缺省 0.7=WeKnora 同款档");
        assert!(d.source_scores.is_none(), "来源覆写表缺省 None=全内建档");
        // 全字段显式解析往返
        let v: serde_json::Value = serde_json::from_str(
            r#"{"rerank_combo":true,"rerank_w":0.5,"basesrc_w":0.4,"source_w":0.1,
                "rerank_mmr":true,"mmr_lambda":0.9,"source_scores":{"session":0.5,"lib":0.8}}"#)
            .unwrap();
        let p = HybridParams::from_json(&v).unwrap();
        assert!(p.rerank_combo && p.rerank_mmr);
        assert_eq!((p.rerank_w, p.basesrc_w, p.source_w, p.mmr_lambda), (0.5, 0.4, 0.1, 0.9));
        let m = p.source_scores.as_ref().unwrap();
        assert_eq!((m["session"], m["lib"]), (0.5, 0.8));
        // 空对象=全缺省
        let e = HybridParams::from_json(&serde_json::json!({})).unwrap();
        assert!(!e.rerank_combo && e.source_scores.is_none());
        // 拼写变体拦截（r2b 先例：拼错白跑整轮防不住的教训）
        for bad in ["rerank_combos", "rerank_combo_weight", "basesrc", "source_weights",
                    "mmr_lamda", "mmr_lambdas", "source_score", "rerank_mmrs"] {
            let b: serde_json::Value = serde_json::from_str(&format!(r#"{{"{bad}":1}}"#)).unwrap();
            assert!(HybridParams::from_json(&b).is_err(), "拼写变体 {bad} 必须被白名单拦截");
        }
    }

    /// 参数值域锚：负权重/λ 越界/source_scores 非法值与非对象形态一律 400（不静默）
    #[test]
    pub(crate) fn rerank_combo_param_domain_validation() {
        // 负权重三字段逐一拦截
        for k in ["rerank_w", "basesrc_w", "source_w"] {
            let v = serde_json::json!({k: -0.1});
            let err = HybridParams::from_json(&v).err().unwrap_or_else(|| panic!("{k}<0 须拦截"));
            assert!(err.contains(k), "报错须指明字段: {err}");
        }
        // λ 越界双端拦截；边界 0.0/1.0 合法（0=纯多样性序、1=纯组合分序）
        for bad in [-0.01, 1.01] {
            let v = serde_json::json!({"mmr_lambda": bad});
            assert!(HybridParams::from_json(&v).is_err(), "λ={bad} 越界须拦截");
        }
        assert!(HybridParams::from_json(&serde_json::json!({"mmr_lambda": 0.0})).is_ok());
        assert!(HybridParams::from_json(&serde_json::json!({"mmr_lambda": 1.0})).is_ok());
        // source_scores：值越界/非数值/整体非对象形态拦截；空对象与边界值合法
        assert!(HybridParams::from_json(&serde_json::json!({"source_scores": {"session": 1.5}})).is_err());
        assert!(HybridParams::from_json(&serde_json::json!({"source_scores": {"session": -0.1}})).is_err());
        assert!(HybridParams::from_json(&serde_json::json!({"source_scores": {"session": "x"}})).is_err());
        assert!(HybridParams::from_json(&serde_json::json!({"source_scores": [1, 2]})).is_err());
        assert!(HybridParams::from_json(&serde_json::json!({"source_scores": {}})).is_ok());
        assert!(HybridParams::from_json(&serde_json::json!({"source_scores": {"session": 0.0, "lib": 1.0}})).is_ok());
    }

    /// rank-based 归一：端点/单调/单候选满档（norm 方案取舍见函数注与报告 §norm）
    #[test]
    pub(crate) fn rank_norm_basics() {
        assert_eq!(rank_norm(0, 1), 1.0, "单候选满档");
        assert_eq!(rank_norm(3, 1), 1.0, "n<=1 恒满档（防除零）");
        assert!((rank_norm(0, 5) - 1.0).abs() < 1e-12);
        assert!((rank_norm(4, 5) - 0.0).abs() < 1e-12);
        assert!((rank_norm(2, 5) - 0.5).abs() < 1e-12, "中位=0.5");
        for i in 0..4 {
            assert!(rank_norm(i, 5) > rank_norm(i + 1, 5), "名次靠前分须严格更高");
        }
    }

    /// 组合分纯函数：rerank 缺席（None）→ 项贡献 0=基础+来源决定序（降级纪律纯函数形态）；
    /// Some(r) 时三权重线性合成
    #[test]
    pub(crate) fn combo_score_absent_rerank_is_base_plus_source() {
        // 全 None 降级：0.6×0 + 0.3×1.0 + 0.1×0.5 = 0.35
        assert!((combo_score(None, 1.0, 0.5, 0.6, 0.3, 0.1) - 0.35).abs() < 1e-12);
        // 精排项参与：0.6×0.8 + 0.3×1.0 + 0.1×0.5 = 0.83
        assert!((combo_score(Some(0.8), 1.0, 0.5, 0.6, 0.3, 0.1) - 0.83).abs() < 1e-12);
        // 权重 0 档=对应项关闭
        assert!((combo_score(Some(1.0), 0.0, 1.0, 0.0, 0.5, 0.5) - 0.5).abs() < 1e-12);
    }

    /// chunks.type 来源分层：内建档逐键锚 + 未知键中性 + source_scores 覆写（未列键回落内建）
    #[test]
    pub(crate) fn chunk_source_tier_and_override() {
        assert_eq!(chunk_source_score("lib", None), 1.0, "lib=手写知识库文档最高档");
        assert_eq!(chunk_source_score("rule", None), 0.9);
        assert_eq!(chunk_source_score("manual-review", None), 0.9);
        assert_eq!(chunk_source_score("fact", None), 0.8);
        assert_eq!(chunk_source_score("design", None), 0.7);
        assert_eq!(chunk_source_score("review", None), 0.7);
        assert_eq!(chunk_source_score("retro", None), 0.7);
        assert_eq!(chunk_source_score("context", None), 0.6);
        assert_eq!(chunk_source_score("git", None), 0.4);
        assert_eq!(chunk_source_score("session", None), 0.3, "session=会话 dump 最低档（与 session_dump_penalty 同向）");
        assert_eq!(chunk_source_score("", None), 0.5, "未知/空键中性");
        assert_eq!(chunk_source_score("no-such-type", None), 0.5);
        // 覆写：显式键优先；未列键回落内建档
        let ovr = std::collections::BTreeMap::from([
            ("session".to_string(), 0.5), ("lib".to_string(), 0.0)]);
        assert_eq!(chunk_source_score("session", Some(&ovr)), 0.5, "覆写键优先");
        assert_eq!(chunk_source_score("lib", Some(&ovr)), 0.0, "覆写可为 0（该来源压平）");
        assert_eq!(chunk_source_score("git", Some(&ovr)), 0.4, "未列键回落内建档");
    }

    /// memories.type 来源分层：7 型体系 + 实测扩展词表锚 + 覆写
    #[test]
    pub(crate) fn memory_source_tier_and_override() {
        assert_eq!(memory_source_score("procedure", None), 0.9);
        assert_eq!(memory_source_score("decision", None), 0.9);
        assert_eq!(memory_source_score("fact", None), 0.8);
        assert_eq!(memory_source_score("lesson", None), 0.8);
        assert_eq!(memory_source_score("preference", None), 0.6);
        assert_eq!(memory_source_score("note", None), 0.6);
        assert_eq!(memory_source_score("context", None), 0.6);
        assert_eq!(memory_source_score("plan", None), 0.5, "意图性条目易过时=中性档");
        assert_eq!(memory_source_score("learning", None), 0.5);
        assert_eq!(memory_source_score("event", None), 0.5);
        assert_eq!(memory_source_score("unknown-x", None), 0.5);
        let ovr = std::collections::BTreeMap::from([("plan".to_string(), 1.0)]);
        assert_eq!(memory_source_score("plan", Some(&ovr)), 1.0, "覆写键优先");
    }

    /// token Jaccard：交集/并集口径；双方皆空 → 0.0（无冗余信号，不判满冗余）
    #[test]
    pub(crate) fn token_jaccard_basics() {
        let a: std::collections::HashSet<u32> = [1u32, 2, 3].into_iter().collect();
        let b: std::collections::HashSet<u32> = [2u32, 3, 4].into_iter().collect();
        assert!((token_jaccard(&a, &b) - 2.0 / 4.0).abs() < 1e-12, "∩2/∪4");
        let e: std::collections::HashSet<u32> = Default::default();
        assert_eq!(token_jaccard(&e, &e), 0.0, "双空=无信号");
        assert_eq!(token_jaccard(&a, &e), 0.0);
        let full: std::collections::HashSet<u32> = a.clone();
        assert!((token_jaccard(&a, &full) - 1.0).abs() < 1e-12, "同袋=满冗余");
    }

    /// MMR λ=1.0：纯组合分序（多样性项 0 权重）——分数降序原样 + 逐项 jac 留痕
    #[test]
    pub(crate) fn mmr_lambda_one_preserves_score_order() {
        let cands = vec![(1i64, 0.9), (2, 0.8), (3, 0.7)];
        let out = mmr_select(&cands, 1.0, |id| vec![id as u32]); // 各袋互异
        let ids: Vec<i64> = out.iter().map(|(id, _)| *id).collect();
        assert_eq!(ids, vec![1, 2, 3], "λ=1 须与分数降序逐位一致");
        assert!(out.iter().all(|(_, j)| *j >= 0.0), "jac 诊断非负");
        assert!((out[0].1 - 0.0).abs() < 1e-12, "首选取时已选集为空 jac=0");
    }

    /// MMR λ=0.7 冗余抑制：近重复词袋对在分数贴身时被多样候选越过（mmr=λ·s−(1−λ)·jac）
    #[test]
    pub(crate) fn mmr_suppresses_near_duplicates() {
        // 1 与 2 词袋相同（满冗余）、3 词袋互异；分数 0.9/0.89/0.5 贴身
        let cands = vec![(1i64, 0.9), (2, 0.89), (3, 0.5)];
        let out = mmr_select(&cands, 0.7, |id| match id {
            1 | 2 => vec![7u32, 8, 9],   // 1、2 近重复
            _ => vec![4u32, 5, 6],       // 3 互异
        });
        let ids: Vec<i64> = out.iter().map(|(id, _)| *id).collect();
        // 首选 1（0.9）；2 的 mmr=0.7×0.89−0.3×1.0=0.323 < 3 的 0.7×0.5−0=0.35 → 3 越过 2
        assert_eq!(ids, vec![1, 3, 2], "近重复对被多样候选越过");
        assert!((out[1].1 - 0.0).abs() < 1e-12, "3 与已选词袋互异 jac=0");
        assert!((out[2].1 - 1.0).abs() < 1e-12, "2 与已选 1 满冗余 jac=1");
    }

    /// MMR 空词袋/单候选：空袋无冗余信号（序=分数序）；单候选直接取最高分（k=1 语义）
    #[test]
    pub(crate) fn mmr_empty_bags_and_single_candidate() {
        let cands = vec![(1i64, 0.9), (2, 0.5)];
        let out = mmr_select(&cands, 0.3, |_| -> Vec<u32> { vec![] }); // 全空袋：冗余恒 0
        let ids: Vec<i64> = out.iter().map(|(id, _)| *id).collect();
        assert_eq!(ids, vec![1, 2], "空词袋=无多样性信号，序=分数序");
        let single = mmr_select(&[(42i64, 0.1)], 0.7, |_| vec![1u32]);
        assert_eq!(single, vec![(42, 0.0)], "单候选直接取最高分（k=1 跳过分词语义）");
    }

    /// MMR×combo 组合语义：rerank_mmr 单独开启（combo 关）=显式 no-op——接线面只在
    /// rerank_combo=true 时进入重排段（本锚锁定 from_json 不拦该组合但行为面无副作用）
    #[test]
    pub(crate) fn mmr_without_combo_is_documented_noop_param_combination() {
        let p = HybridParams::from_json(&serde_json::json!({"rerank_mmr": true})).unwrap();
        assert!(p.rerank_mmr && !p.rerank_combo, "参数可单独开（无跨字段 400）");
        // 行为面：do_hybrid_timed 的 combo 段 guard=hp.rerank_combo && len>1——combo 关
        // 即整段跳过（MMR 无打分基础不单独生效）；此处锁定语义常量本身
        assert!(hp_combo_guard_closed(&p), "combo 关=组合分+MMR 整段不进");
    }
    fn hp_combo_guard_closed(p: &HybridParams) -> bool { !p.rerank_combo }

    /// chunk 车道组合分合成池锚：RRF 缓降带上 session 高位块被 lib 低位块越过——
    /// rank-norm 均匀铺开使 w_s=0.1 的来源差可在数名次内完成合法越位（公式级集成锚）
    #[test]
    pub(crate) fn combo_rescore_session_vs_lib_flip_formula_anchor() {
        // 池：session@rank0..3 与 lib@rank4..5（fin 降序假想池）；n=6
        let n = 6usize;
        let score = |i: usize, src: f64| combo_score(None, rank_norm(i, n), src, 0.6, 0.3, 0.1);
        // 相邻越位：lib(1.0)@4 = 0.3×(2/5)+0.1×1.0=0.22 > session(0.3)@3 = 0.3×(3/5)+0.1×0.3=0.39？
        // 实算：0.12+0.1=0.22 vs 0.18+0.03=0.21 → lib@4 恰越过 session@3（1 名次内）
        assert!(score(4, 1.0) > score(3, 0.3), "lib@4=0.22 须越过 session@3=0.21（来源合法越位）");
        // 远位不可越：lib@5=0.06+0.1=0.16 < session@3=0.21（越位受 rank-norm 梯度约束）
        assert!(score(5, 1.0) < score(3, 0.3), "隔 2 名次以上来源不可越位（梯度护栏）");
    }
}


// BM25 诊断路径可选择按近重复簇和时间重排，不改变混合检索。

/// bm25 单路同簇取最新：lane（text_scan 降序）内同簇（cluster_root 同代表）只保留
/// 有效时间最新一条；有效时间并列/缺失（''）保留先见者（=BM25 高分，确定性）。
/// 无向量行自成一簇（root=自身 id）恒保留。输出保持原 lane 相对序（RRF rank 序语义不变）。
pub(crate) fn bm25_dedup_keep_latest(lane: &[(i64, f64)],
                          cluster_root: &std::collections::HashMap<i64, i64>,
                          eff_of: impl Fn(i64) -> String) -> Vec<(i64, f64)> {
    // root → (当前最优有效时间, lane 下标)；''=无有效时间视同最旧
    let mut best: std::collections::HashMap<i64, (String, usize)> =
        std::collections::HashMap::with_capacity(lane.len());
    for (i, (id, _)) in lane.iter().enumerate() {
        let root = cluster_root.get(id).copied().unwrap_or(*id);
        let eff = eff_of(*id);
        match best.get(&root) {
            None => { best.insert(root, (eff, i)); }
            Some((cur, _)) if eff.as_str() > cur.as_str() => { best.insert(root, (eff, i)); }
            _ => {}
        }
    }
    let keep: std::collections::HashSet<usize> = best.values().map(|(_, i)| *i).collect();
    lane.iter().enumerate().filter(|(i, _)| keep.contains(i))
        .map(|(_, v)| *v).collect()
}

/// bm25 单路有效时间天数：chunk_effective_date（H6 COALESCE(occurred_start, date,
/// occurred_end)）→ days_since。纯静态元数据、绝不读 access_log——区别于 hybrid
/// fresh 的「access 优先、有效时间回落」语义（eval log=false 确定性口径不被破坏）。
pub(crate) fn bm25_eff_days(occurred: Option<&(String, String)>, date: &str) -> Option<f64> {
    chunk_effective_date(occurred, date).and_then(days_since)
}

/// bm25-trap 修复票单测：同簇取最新 + 有效时间新鲜度 + 参数通道（见各测试 why 注）
/// M1告警清理：补 #[cfg(test)] 门（兄弟 mod 同款）——恒编译形态下
/// 其 super:* 导入在 lib 构建判 unused。
#[cfg(test)]
pub(crate) mod h8b_bm25_trap_fix_tests {
    use super::*;

    /// 参数通道：缺省双关+ from_json 解析 + 拼写拦截
    #[test]
    pub(crate) fn h8b_param_channel_defaults_and_whitelist() {
        let d = HybridParams::default();
        assert!(!d.bm25_fresh_eff, "缺省关闭=0.6.92 行为锚（消融定版前红线）");
        assert!(!d.bm25_dup_latest, "缺省关闭=0.6.92 行为锚（消融定版前红线）");
        let v: serde_json::Value = serde_json::from_str(
            r#"{"bm25_fresh_eff":true,"bm25_dup_latest":true}"#).unwrap();
        let p = HybridParams::from_json(&v).unwrap();
        assert!(p.bm25_fresh_eff && p.bm25_dup_latest);
        let bad: serde_json::Value = serde_json::from_str(r#"{"bm25_fresh":"on"}"#).unwrap();
        assert!(HybridParams::from_json(&bad).is_err(), "拼写变体必须被白名单拦截");
        let bad2: serde_json::Value = serde_json::from_str(r#"{"bm25_dup_latest":"yes"}"#).unwrap();
        assert!(HybridParams::from_json(&bad2).is_err(), "非布尔必须报错");
    }

    /// 同簇取最新：同簇（同根）新旧孪生对只留有效时间最新一条，被淘汰旧版出窗；
    /// 独立块不受牵连；输出保持原 lane 相对序
    #[test]
    pub(crate) fn h8b_dedup_keeps_latest_in_cluster() {
        let roots: std::collections::HashMap<i64, i64> = [
            (11i64, 11i64), (12, 11), // 11/12 同簇（代表=11，行序最小）
            (21, 21),                 // 独立块自成一簇
        ].into_iter().collect();
        // eff：11→（旧 decoy）、12→（新 gold）、21→
        let eff = |id: i64| match id {
            11 => "2026-02-25".to_string(),
            12 => "2026-03-12".to_string(),
            21 => "2026-06-15".to_string(),
            _ => String::new(),
        };
        // lane 序=BM25 分序：旧 decoy 反而排前（字面同分场景）
        let lane = vec![(11i64, 9.8), (21, 9.5), (12, 9.3)];
        let out = bm25_dedup_keep_latest(&lane, &roots, eff);
        let ids: Vec<i64> = out.iter().map(|(id, _)| *id).collect();
        assert_eq!(ids, vec![21, 12], "同簇旧版(11)被淘汰，新块(12)保留且原相对序不变");
    }

    /// 同簇并列（同有效时间）：保留先见者（=BM25 高分）——确定性，不因 HashMap 迭代序抖动
    #[test]
    pub(crate) fn h8b_dedup_tie_keeps_first() {
        let roots: std::collections::HashMap<i64, i64> =
            [(1i64, 1i64), (2, 1)].into_iter().collect();
        let eff = |_id: i64| "2026-03-27".to_string();
        let lane = vec![(1, 9.9), (2, 9.8)];
        let out = bm25_dedup_keep_latest(&lane, &roots, eff);
        let ids: Vec<i64> = out.iter().map(|(id, _)| *id).collect();
        assert_eq!(ids, vec![1], "并列保先见（高分），HashMap 序不进判定");
    }

    /// 有效时间缺失（''）恒让位同簇有值块；全缺失时保先见
    #[test]
    pub(crate) fn h8b_dedup_missing_eff_yields() {
        let roots: std::collections::HashMap<i64, i64> =
            [(1i64, 1i64), (2, 1)].into_iter().collect();
        let eff = |id: i64| if id == 2 { "2026-01-01".to_string() } else { String::new() };
        let lane = vec![(1, 9.9), (2, 9.8)];
        let out = bm25_dedup_keep_latest(&lane, &roots, eff);
        assert_eq!(out.iter().map(|(id, _)| *id).collect::<Vec<_>>(), vec![2],
            "'' 视同最旧：同簇有有效时间的块胜出");
        // 全缺失=并列 '' → 先见者胜
        let eff_all = |_id: i64| String::new();
        let out2 = bm25_dedup_keep_latest(&lane, &roots, eff_all);
        assert_eq!(out2.iter().map(|(id, _)| *id).collect::<Vec<_>>(), vec![1]);
    }

    /// 无簇行（无向量/未入簇，root=自身）恒保留——簇表只淘汰真孪生，不误伤
    #[test]
    pub(crate) fn h8b_dedup_clusterless_untouched() {
        let roots: std::collections::HashMap<i64, i64> = std::collections::HashMap::new();
        let eff = |_id: i64| "2026-01-01".to_string();
        let lane = vec![(7, 9.0), (8, 8.9), (9, 8.8)];
        let out = bm25_dedup_keep_latest(&lane, &roots, eff);
        assert_eq!(out.len(), 3, "空簇表=零过滤（关闭语义等价）");
    }

    /// 有效时间天数：H6 COALESCE 既有口径锚（occurred_start > date > occurred_end > None）
    #[test]
    pub(crate) fn h8b_eff_days_coalesce_anchor() {
        // 夹具相对今日动态生成：原固定日期 对照真实时钟，
        // 30-40 天断言窗口随日历推进到期误红（10-11 实测 40.05 触雷）。第二参是
        // date 回落位非 now——故意给远期回落值，结果≈34 才证 occurred_start 优先。
        let start = (chrono::Utc::now() - chrono::Duration::days(34)).format("%Y-%m-%d").to_string();
        let full = (start, "2020-01-01".to_string());
        let d = bm25_eff_days(Some(&full), "2020-01-01").unwrap();
        assert!(d > 30.0 && d < 40.0, "occurred_start 优先：≈34 天，实际 {d}");
        assert!(bm25_eff_days(None, "2026-10-05").is_some(), "无 occurred 回落 date 列");
        assert!(bm25_eff_days(None, "").is_none(), "全空=无有效时间");
    }

    /// 簇表可达性：同 payload 两行必同根且代表=首行（行序确定性）——bm25 路消费前提
    #[test]
    pub(crate) fn h8b_cluster_roots_reachable() {
        let v: Vec<f32> = (0..64).map(|i| (i as f32 * 0.25).sin()).collect();
        let row = |id: i64| ChunkRow {
            id, file: format!("t{id}.md"), section: "s".into(), ctype: "doc".into(),
            date: String::new(), text: format!("文本 {id}"), vector: vec![],
            vector_i8: Some(vec_to_i8_blob(&v)), alias: String::new(),
        };
        let rows = vec![row(101), row(202)];
        let (proof, roots) = h8_build_clusters(&rows, true);
        assert_eq!(proof[&101], 2, "恒等 payload 同簇，簇大小=2");
        assert_eq!(roots[&101], 101, "代表=簇内最小行下标（首行）");
        assert_eq!(roots[&202], 101, "孪生块指向同一代表");
    }
}

pub(crate) fn do_hybrid_timed(query: &str, top_n: usize, mode: Option<&str>, space: Option<&str>,
                   graph_lanes: bool, do_fresh: bool, mrl: Option<usize>)
                   -> (Vec<serde_json::Value>, RetrievalTiming) {
    let mut t = RetrievalTiming::default();
    let t0 = std::time::Instant::now();
    // T2.3：space=None 走常驻索引（load_ms→戳查询级）；RRF 融合与装配逻辑不动
    // E2：开库/装载失败 → Err 上抛在此降级空结果（/B6 口径不变：空 picks+warn）
    // G1-fix-C【终态】：idx 持有的是 Arc 快照（Resident）——此处起检索全程零持
    // RESIDENT_FLAT（短锁取快照在 flat_for_search 内已完成），嵌入等待/实体道/shadow
    // lanes/override lookup 全部锁外执行，异常场景（守卫贯穿+锁内阻塞点）结构性不可能。
    let idx = match flat_for_search(space) {
        Ok(i) => i,
        Err(e) => {
            log_event("warn", "search", &format!("index acquisition failed, search degraded to empty: {e}"));
            return (vec![], t);
        }
    };
    t.load_ms = RetrievalTiming::ms(t0);
    t.i8_scan = idx.i8_mode;
    // 生效戳经 IdxHandle 槽位承载（置脏 (-1,-1) 语义同旧守卫：resident=false + 影子/HNSW
    // 车道 stamp 无效跳过），消费口径逐位一致
    t.resident = idx.is_resident() && idx.eff_stamp().0 >= 0;
    // A2：融合链可调量改读运行时参数（缺省=原硬编码值，零行为漂移）
    let hp = hybrid_params();
    // T2.2 采纳结论：512 截断评测 0 损失 → i8 路缺省 512（显式 mrl:1024 可回全维）
    // 审计 B-：i8 存储前缀固定 MRL_DIM=512 维，mrl>512 时旧守卫会放行
    // 前缀函数对 516 字节 blob 越界读判 0 分（全零分静默降级）——统一钳到 MRL_DIM。
    // G1-fix-C：mrl 是每请求状态——不再 set_mrl 写共享快照，向量扫描时经
    // vector_scan_mrl 参数直传（同值同扫描路径，结果逐位一致）。
    let mrl = mrl.or(Some(hp.mrl_default)).map(|d| d.min(MRL_DIM));
    if idx.rows().is_empty() {
        return (vec![], t);
    }
    // H7 中文时间窗车道（查询预处理）：解析 [start,end] + 锚型（hindsight，六大类
    // 规则；H7a 第 3 元锚型决定窗外惩罚资格）。boost 与 penalty 全 0 时整段跳过
    // 解析=零开销（定版缺省 boost=0.1 非零，正常走解析）；解析失败 None=车道静默关闭。
    let h7_penalty_on = hp.temporal_penalty_base != 0.0 || hp.temporal_penalty_grad != 0.0;
    let h7_parsed = if hp.temporal_boost != 0.0 || h7_penalty_on {
        parse_chinese_time_window_span(query, chrono::Local::now().date_naive())
    } else {
        None
    };
    let (h7_win, bm25_q_owned) = match h7_parsed {
        Some(span) => {
            let residual = if !bm25_query_tokens(&span.residual).is_empty() {
                Some(span.residual)
            } else {
                None
            };
            (Some((span.start, span.end, span.absolute)), residual)
        }
        None => (None, None),
    };
    let bm25_query: &str = bm25_q_owned.as_deref().unwrap_or(query);
    let mode = mode.unwrap_or("hybrid");
    // ── bm25-trap 修复精排元数据装载前移 ──
    // freshness re-rank（仅 hybrid 默认模式——vector/bm25 是诊断单路，保持纯净）。
    // usage/apply_fresh/h7_needed/occurred 自 freshness 段等价前移（同连接同查询值恒等，
    // hybrid 行为零漂移）；bm25 排他精排开启时共用本次装载（纯静态列，无 access_log）。
    let usage = Connection::open(kernel_db()).ok();
    if usage.is_none() {
        // occurred/新鲜度元数据连接打开失败旧实现静默空映射
        //（freshness/H7 时间窗车道无声降级、零观测）——补一条 info 级失败日志
        //（失败才记，稳态零噪声；主检索路不受影响，正文扫描走常驻索引）。
        log_event("info", "search", "failed to open kernel.db metadata connection, freshness/H7 time-window lane degraded to empty map this round");
    }
    let apply_fresh = mode == "hybrid" && do_fresh;
    // bm25 单路排他开关：hybrid/vector 恒 false（语义见 HybridParams 注释）——
    // 修复只挂 bm25 诊断路，hybrid 主路逐位零漂移（锚区红线）
    let bm25_fresh_on = mode == "bm25" && hp.bm25_fresh_eff;
    let bm25_dup_on = mode == "bm25" && hp.bm25_dup_latest;
    // H6 双时间轴：occurred 有效时间映射（apply_fresh 或 H7 时间窗车道任一需要时才装载；
    // 存量回填前全 NULL → 空映射 → 有效时间纯回落 date 列，与旧公式逐位一致=零漂移锚区）
    let h7_needed = (hp.temporal_boost != 0.0 || h7_penalty_on) && h7_win.is_some();
    let occurred: std::collections::HashMap<i64, (String, String)> =
        if apply_fresh || h7_needed || bm25_fresh_on || bm25_dup_on {
        usage.as_ref().map(occurred_dates_map).unwrap_or_default()
    } else {
        std::collections::HashMap::new()
    };
    let mut fused: std::collections::HashMap<i64, (f64, Vec<(&'static str, f64)>)> =
        std::collections::HashMap::new();
    let mut qv_cache: Option<Vec<f32>> = None;
    // bm25 并行车道结果（hybrid 时在 embed 窗口内算完，bm25 装配段消费）
    let mut bm25_lane: Option<Vec<(i64, f64)>> = None;
    // C1-③：alias 查询侧扩展留痕（text_scan 内写、车道调用点取走、装配段附字段；
    // off 恒 None=零字节变化）
    let mut alias_expanded: Option<Vec<String>> = None;
    let mut bm25_ms = 0.0f64;
    let mut hit = |id: i64, w: f64, rank: usize, name: &'static str| {
        let pts = w / (hp.rrf_k + rank as f64 + 1.0);
        let e = fused.entry(id).or_insert((0.0, vec![]));
        e.0 += pts;
        match e.1.iter_mut().find(|(n, _)| *n == name) {
            Some((_, p)) => *p += pts,
            None => e.1.push((name, pts)),
        }
    };

    let mut skip_vector_lane = false;
    if mode == "vector" || mode == "hybrid" {
        // 车道并行（T0 实测驱动：稳态 p50 embed 79.5ms vs bm25+entity 扫描约数十 ms）：
        // hybrid 下 embed 放工作线程（只碰 query &str 与全局 embedder，无 idx 共享问题），
        // 主线程并行跑 bm25 text_scan——两独立车道重叠，省 min(两路)≈15% P50。
        // entity 车道依赖 qv（kg_top_entities），qv 就绪后照旧串行；车道装配与 RRF 顺序不变。
        // bm25 单路诊断模式无 embed 可重叠、vector 单路无 bm25——均不值得开线程，走原串行。
        if mode == "hybrid" {
            let te = std::time::Instant::now();
            // P0 同步层加固：scope.join 换通道+3s 超时——嵌入车道线程一旦因任何
            // 底层机制卡死（第三次死锁观测表明std 全局机制对撞），无界 join 会把持锁方一起
            // 拖僵（当时形态：Resident 守卫贯穿，嵌入卡死即 RESIDENT_FLAT 被秒级持有）。
            // G1-fix-C 起检索不持任何常驻锁，超时语义保留为纯降级兜底（车道线程泄漏自跑，
            // 向量结果缓存照写无害），本轮向量/实体道降级跳过、bm25 道照常——检索降级不僵死。
            let (etx, erx) = std::sync::mpsc::channel();
            let q_owned = query.to_string();
            std::thread::spawn(move || { let _ = etx.send(embed_query_shared(&q_owned)); });
            let ts = std::time::Instant::now();
            let lane = idx.text_scan(bm25_query, hp.lane_k, space);
            alias_expanded = take_alias_expand();
            bm25_ms = RetrievalTiming::ms(ts);
            bm25_lane = Some(lane);
            match erx.recv_timeout(std::time::Duration::from_secs(3)) {
                Ok(v) => qv_cache = Some(v),
                Err(_) => log_event("warn", "search", "embed lane timed out after 3s, degrading vector/entity lanes this round (bm25 unaffected)"),
            }
            t.embed_ms += RetrievalTiming::ms(te);
        } else if qv_cache.is_none() {
            let te = std::time::Instant::now();
            // vector 单路也走有界车道——Embedder 装载/decode 的
            // panic（gguf 损坏等）在裸线程内消化为降级，不在 async worker 上 panic
            // （「检索路径零 panic」承诺收口；hybrid 道 已同款）
            qv_cache = embed_query_bounded(query, std::time::Duration::from_secs(3));
            if qv_cache.is_none() {
                skip_vector_lane = true;
                log_event("warn", "search", "vector single-lane embed timed out after 3s or thread failed, degrading vector lane this round");
            }
            t.embed_ms += RetrievalTiming::ms(te);
        }
        // 嵌入车道超时降级后 qv 缺席——向量/实体道整段跳过（bm25 道照常），
        // 不再 expect panic（检索降级不殉职，与索引装载失败同口径）
        let qv = match qv_cache.as_ref() {
            Some(v) => v,
            None => { skip_vector_lane = true; &Vec::new() }
        };
        if !skip_vector_lane {
        let ts = std::time::Instant::now();
        // 影子 HNSW 实验已退役，向量路恒走 flat 索引；timing 形状保留（engine="flat", shadow_ms=0）。
        let lane = idx.vector_scan_mrl(qv, hp.lane_k, space, mrl);
        let vec_scan_ms = RetrievalTiming::ms(ts);
        t.scan_ms += vec_scan_ms;
        t.vec_scan_ms += vec_scan_ms; // 0.6.87 W2a：向量车道单独留痕
        for (rank, (id, _)) in lane.iter().enumerate() {
            hit(*id, hp.w_vector, rank, "vector");
        }
    }
    }
    if mode == "bm25" {
        let ts = std::time::Instant::now();
        let mut lane = idx.text_scan(bm25_query, hp.lane_k, space);
        alias_expanded = take_alias_expand();
        // bm25-trap 修复同簇取最新——text_scan 窗口内同 H8 簇只留有效时间最新一条
        //（版本孪生旧版靠 RRF 位差挤占 top-5 的根治；hybrid 车道不经过此段，零改动）
        if bm25_dup_on || hp.agg_note_penalty != 1.0 {
            let rows_b: &[ChunkRow] = idx.rows();
            if bm25_dup_on {
                lane = bm25_dedup_keep_latest(&lane, &idx.cluster_root, |id| {
                    match rows_b.iter().find(|r| r.id == id) {
                        Some(r) => chunk_effective_date(occurred.get(&id), &r.date)
                            .unwrap_or("").to_string(),
                        None => String::new(),
                    }
                });
            }
            // bm25-trap 修复聚合蒸馏块降权（排他段内乘原始分后重排——RRF 只消费
            // rank，须在 hit 装配前改序；窗口内稳定排序，并列保原 BM25 序）
            if hp.agg_note_penalty != 1.0 {
                for (id, s) in lane.iter_mut() {
                    if rows_b.iter().find(|r| r.id == *id)
                        .map_or(false, |r| r.file.contains("-nmem-rule-")) {
                        *s *= hp.agg_note_penalty;
                    }
                }
                lane.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap());
            }
        }
        for (rank, (id, _)) in lane.iter().enumerate() {
            hit(*id, hp.w_bm25, rank, "bm25");
        }
        let bm25_only_ms = RetrievalTiming::ms(ts);
        t.scan_ms += bm25_only_ms;
        t.bm25_scan_ms += bm25_only_ms; // 0.6.87 W2a：bm25 车道单独留痕
    } else if mode == "hybrid" {
        // bm25 已在 embed 工作线程窗口内并行算完（见上方 scope），此处只装配
        let lane = bm25_lane.take().expect("hybrid 的 bm25 车道已在并行段就位");
        for (rank, (id, _)) in lane.iter().enumerate() {
            hit(*id, hp.w_bm25, rank, "bm25");
        }
        t.scan_ms += bm25_ms;
        t.bm25_scan_ms += bm25_ms; // 0.6.87 W2a：bm25 车道单独留痕
    }
    // 融合/装配阶段的行数据（entity 路/freshness 回落/结果构建——非 trait 扫描职责）
    let rows: &[ChunkRow] = idx.rows();
    // entity 路（0.3）：查询语义命中实体 → chunk 正文提及计数
    // （仅 hybrid 默认模式掺入——vector/bm25 是诊断单路模式，保持纯净）
    if graph_lanes && mode == "hybrid" && intel_on("kg_extraction") {
        // 实体道查询向量获取有界化。旧实现
        // qv_cache.get_or_insert_with(|| embed_query_shared(query)) 在缓存缺席时
        //（hybrid 嵌入车道 3s 未归等）直调 embed_query_shared——无界等 EMBEDDER 锁，
        // 检索全程持 RESIDENT_FLAT 守卫，锁被秒级楔住即 G1 硬冻结复发（故障排查
        //）。对齐向量道既有 3s 有界
        // 先例（embed_query_bounded，/ 同款）：缓存 miss 才走 3s 有界
        // 重试；超时 None 只降级跳过本轮实体道（检索其余车道照常，不 Err 不 panic），
        // 且 None 不入 qv_cache——缓存只存成功向量，下次检索自然重试。
        let te = std::time::Instant::now();
        if qv_cache.is_none() {
            match embed_query_bounded(query, std::time::Duration::from_secs(3)) {
                Some(v) => qv_cache = Some(v),
                None => log_event("warn", "search",
                    "entity lane embed timed out after 3s (EMBEDDER lock held or thread failed), skipping entity lane this round; other lanes unaffected"),
            }
        }
        t.embed_ms += RetrievalTiming::ms(te);
        if let Some(qv) = qv_cache.as_ref() {
            let ts = std::time::Instant::now();
            let names: Vec<String> = kg_top_entities(qv, hp.entity_top).into_iter().map(|(n, _)| n).collect();
            if !names.is_empty() {
                let mut scores: Vec<(usize, f64)> = rows.iter().enumerate()
                    .map(|(i, r)| (i, names.iter().filter(|n| r.text.contains(n.as_str())).count() as f64))
                    .collect();
                if scores.iter().any(|(_, s)| *s > 0.0) {
                    scores.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap());
                    for (rank, (i, _)) in scores.iter().take(hp.lane_k).enumerate() {
                        hit(rows[*i].id, hp.w_entity, rank, "entity");
                    }
                }
            }
            let entity_ms = RetrievalTiming::ms(ts);
            t.scan_ms += entity_ms;
            t.entity_scan_ms += entity_ms; // 0.6.87 W2a：entity 车道单独留痕
        }
    }
    let temporal_on = h7_lane_active(hp.temporal_boost, h7_penalty_on, &h7_win, occurred.len());
    if mode == "hybrid" && hp.w_temporal > 0.0 && temporal_on {
        if let Some((ws, we, true)) = h7_win.as_ref() {
            let ts = std::time::Instant::now();
            let in_win_indices: Vec<usize> = rows.iter().enumerate()
                .filter(|(_, r)| h7_window_overlap(occurred.get(&r.id), ws, we))
                .map(|(i, _)| i)
                .collect();
            const TEMPORAL_WINDOW_MAX_ROWS: usize = 25_000;
            if !in_win_indices.is_empty() && in_win_indices.len() <= TEMPORAL_WINDOW_MAX_ROWS {
                let lane = idx.hybrid_subset_scan(
                    bm25_query, qv_cache.as_deref(), mrl, &in_win_indices, hp.lane_k, &hp,
                );
                for (rank, (id, _)) in lane.iter().enumerate() {
                    hit(*id, hp.w_temporal, rank, "temporal");
                }
            }
            t.scan_ms += RetrievalTiming::ms(ts);
        }
    }
    if mode == "hybrid" && hp.w_provenance > 0.0 {
        let ts = std::time::Instant::now();
        let abs_win = if temporal_on {
            match h7_win.as_ref() {
                Some((ws, we, true)) => Some((ws.as_str(), we.as_str())),
                _ => None,
            }
        } else {
            None
        };
        if let Ok(mconn) = crate::util::mem_db_ro() {
            let provs = l1_provenance_candidates(&mconn, query, space);
            for cand in provs {
                let file_indices: Vec<usize> = rows
                    .iter()
                    .enumerate()
                    .filter(|(_, r)| {
                        r.file == cand.source_file
                            && abs_win.map_or(true, |(ws, we)| {
                                h7_window_overlap(occurred.get(&r.id), ws, we)
                            })
                    })
                    .map(|(i, _)| i)
                    .collect();
                if !file_indices.is_empty() {
                    let prov_query = format!("{bm25_query} {}", cand.excerpt);
                    let lane = idx.hybrid_subset_scan(
                        &prov_query,
                        qv_cache.as_deref(),
                        mrl,
                        &file_indices,
                        hp.file_cap.max(2),
                        &hp,
                    );
                    for (rank, (id, _)) in lane.iter().enumerate() {
                        hit(*id, hp.w_provenance, rank, "provenance");
                    }
                }
            }
        }
        t.scan_ms += RetrievalTiming::ms(ts);
    }
    let tf = std::time::Instant::now();
    let mut picks: Vec<(i64, f64, Vec<(&'static str, f64)>)> =
        fused.into_iter().map(|(id, (s, pts))| (id, s, pts)).collect();
    picks.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap());
    let by_id: std::collections::HashMap<i64, &ChunkRow> = rows.iter().map(|r| (r.id, r)).collect();
    // 文本级去重保最高分——同文本多块命中（同文件冗余块/跨文件会话模板）
    // 只出最高分一条，防稀释 top_n（大量重复块把检索挤占）
    // 去重必须先于 take(top_n*2)——高重复语料下 2n 窗口可能被同文本
    // 重复块挤满，截断后才去重会欠额返回（<top_n）；改为对全量排序结果先去重再取窗口。
    // 「保最高分」语义不变：picks 已按融合分降序，HashSet 首见即该文本最高分；
    // freshness 精排只在其后重排，不影响同文本组的去重归属。
    {
        let mut seen_text: std::collections::HashSet<&str> = std::collections::HashSet::new();
        picks.retain(|(id, ..)| by_id.get(id)
            .map(|r| seen_text.insert(r.text.as_str())).unwrap_or(true));
    }
    // freshness 元数据装载已等价前移至模式分支前（bm25-trap 修复票共用，见函数头段）
    // /：时间窗车道开关——(boost≠0 或 penalty 非零) 且解析出窗口且 occurred 非空
    // （空映射=整段跳过）
    if temporal_on {
        if let Some((ws, we, abs)) = h7_win.as_ref() {
            log_event("info", "search",
                &format!("H7 time-window lane active: window [{ws} ~ {we}] boost={} penalty=(p0={},p1={},D={},exempt_k={}) anchor={}",
                    hp.temporal_boost, hp.temporal_penalty_base, hp.temporal_penalty_grad,
                    hp.temporal_penalty_span, hp.temporal_penalty_exempt_k, if *abs { "abs" } else { "rel" }));
        }
    }
    // proof boost——新鲜度加权之后的第五乘法信号（机制与公式见 h8_proof_boost /
    // h8_build_proof 段首注释；hindsight 口径）。proof_alpha=0（缺省）走快速路径，
    // 整段跳过簇表查询与乘法，与现行行为逐位一致（消融定版红线；eval 的 --params
    // 通道可直接透传 {"proof_alpha":0.1} 做网格）。
    let (proof_alpha, proof_on) = (hp.proof_alpha, hp.proof_alpha != 0.0);
    let proof_map = &idx.proof;
    let mut scored: Vec<(i64, f64, Vec<(&'static str, f64)>, f64, f64)> = picks.into_iter()
        .take(top_n * hp.rerank_window_mult).map(|(id, s, pts)| {
            let days = if apply_fresh {
                usage.as_ref().and_then(|u| last_access_days_chunk(u, id))
                    .or_else(|| rows.iter().find(|r| r.id == id)
                        // 有效时间 COALESCE(occurred_start, date, occurred_end)
                        .and_then(|r| chunk_effective_date(occurred.get(&id), &r.date))
                        .and_then(|eff| days_since(eff)))
                    .unwrap_or(0.0)
            } else if bm25_fresh_on {
                // bm25-trap 修复bm25 单路新鲜度只认静态有效时间（不读 access_log，
                // eval log=false 确定性口径）——同日孪生题靠窗口内新块上浮挤位
                rows.iter().find(|r| r.id == id)
                    .and_then(|r| bm25_eff_days(occurred.get(&id), &r.date))
                    .unwrap_or(0.0)
            } else { 0.0 };
            let fresh = freshness_hl(days, hp.fresh_halflife_days);
            let mut fin = s * (hp.fresh_base + hp.fresh_span * fresh);
            // pc=所在簇大小（无向量/未入簇行缺省 1 → boost 恰 1.0 零效应）
            if proof_on {
                fin *= h8_proof_boost(proof_map.get(&id).copied().unwrap_or(1), proof_alpha);
            }
            // 时间窗命中加成（第六乘法信号）——occurred 区间与查询窗重叠（区间相交
            // 谓词 h7_window_overlap）→ fin ×= (1 + temporal_boost)，温和乘法 ≤+10%。
            // 只加成不硬过滤（occurred 覆盖率未满，硬过滤会吞掉无日期文档）；
            // temporal_on=false（缺省）整段跳过，与现行行为逐位一致。
            // H7a else-if：绝对锚·距离梯度窗外惩罚——绝对锚且 occurred 存在且不重叠 →
            // fin ×= (1−p0)(1−p1·min(dist/D,1))（dist=occurred 到窗近端天数）；occurred
            // 缺失 → h7_window_distance None → 豁免不罚（候选③护栏：无日期块多为 session
            // dump，不因时间锚被压）；相对锚只加成不惩罚（锚区结构性零触发）。
            // p0=p1=0（缺省）h7_penalty_on=false → else-if 整段跳过=逐位现状。
            // 本 map 先产 pre（freshness+proof 后、H7 车道前），boost/惩罚/强分豁免
            // 在 collect 后的二段循环施加——豁免需要全池 pre 排名（单行内拿不到）。
            (id, s, pts, fresh, fin)
        }).collect::<Vec<_>>();
    // 强分豁免——预通道分前 k 行不受罚（相关性已证强，不因时期被压）。打地鼠
    // 护栏：梯度压碎强分远距行（S8 的 196-242 天 dump）腾位会让下一层诱饵上浮（/
    // 观测表明None→#2）——豁免强分行使它们留在原位。k=0（缺省）或罚关=无豁免（纯 ）；
    // 阈值=pre 第 k 大（并列 ≥ 阈值都豁免）；豁免只跳惩罚分支，窗内加成照常。
    let exempt_thr = h7_exempt_threshold(&scored, hp.temporal_penalty_exempt_k, h7_penalty_on);
    if temporal_on {
        let (ws, we, h7_abs) = h7_win.as_ref()
            .map(|(a, b, abs)| (a.as_str(), b.as_str(), *abs))
            .unwrap_or(("", "", false));
        for row in scored.iter_mut() {
            if h7_window_overlap(occurred.get(&row.0), ws, we) {
                row.4 *= 1.0 + hp.temporal_boost;
            } else if h7_abs && h7_penalty_on
                && exempt_thr.map_or(true, |t| row.4 < t) {
                if let Some(dist) = h7_window_distance(occurred.get(&row.0), ws, we) {
                    row.4 *= h7_penalty_factor(hp.temporal_penalty_base, hp.temporal_penalty_grad,
                        hp.temporal_penalty_span, dist);
                }
            }
        }
    }
    scored.sort_by(|a, b| b.4.partial_cmp(&a.4).unwrap());
    // ── 精排组合分实验通道（WeKnora P1 吸收）──
    // rerank_combo=true 才进（缺省全关=逐字节现状，触发面零变化红线），且只挂 hybrid
    // 主路——vector/bm25 是诊断单路，保持纯净（bm25_fresh_eff/bm25_dup_latest 同款
    // 红线先例：精排实验不得脏化诊断车道）。chunk 车道无精排模型信号（rerank 仅记忆
    // deep 管道存在，见 RetrievalTiming.rerank_ms 注）→ rerank 项恒 0=降级纪律「精排
    // 缺席回落基础分序」的常态形态；组合分重排精排窗（pool=scored 窗，与输出解耦），
    // 序变后 cap 族照常消费（输入序=优先级语义不变）。
    // 生效面：score 字段变组合分 + 逐行 combo 诊断块 + 砍量记账（pool→输出 cut 进日志）。
    let mut combo_diag: std::collections::HashMap<i64, serde_json::Value> = Default::default();
    if hp.rerank_combo && mode == "hybrid" && scored.len() > 1 {
        let n = scored.len();
        // ①组合分重排：rank-norm(base) + 来源分层（rerank 项 0）；nb/src 先记账再排序
        //（诊断须带 pre-combo 基础名次）
        for (i, row) in scored.iter_mut().enumerate() {
            let nb = rank_norm(i, n);
            let src = by_id.get(&row.0).map(|r| chunk_source_score(&r.ctype, hp.source_scores.as_ref()))
                .unwrap_or(0.5);
            row.4 = combo_score(None, nb, src, hp.rerank_w, hp.basesrc_w, hp.source_w);
            combo_diag.insert(row.0, serde_json::json!({"nb": nb, "src": src}));
        }
        scored.sort_by(|a, b| b.4.partial_cmp(&a.4).unwrap());
        // ②MMR token-Jaccard（可选）：λ·combo − (1−λ)·maxJaccard，词袋=docs_tok 驻留分词
        //（rows 与 docs_tok 平行同序不变式，T2.3b）；重排后 combo_diag 原样跟随 id。
        if hp.rerank_mmr {
            let id2row: std::collections::HashMap<i64, usize> =
                idx.rows().iter().enumerate().map(|(i, r)| (r.id, i)).collect();
            let ids: Vec<(i64, f64)> = scored.iter().map(|c| (c.0, c.4)).collect();
            let order = mmr_select(&ids, hp.mmr_lambda, |id| {
                id2row.get(&id).map(|&ri| idx.docs_tok[ri].clone()).unwrap_or_default()
            });
            let by: std::collections::HashMap<i64, (i64, f64, Vec<(&'static str, f64)>, f64, f64)> =
                scored.drain(..).map(|c| (c.0, c)).collect();
            scored.extend(order.into_iter().filter_map(|(id, jac)| {
                by.get(&id).cloned().map(|c| {
                    if let Some(d) = combo_diag.get_mut(&id) {
                        d["jac"] = serde_json::json!(jac);
                    }
                    c
                })
            }));
        }
        // ④砍量记账：精排窗 pool → 输出 top_n 的被砍候选数显式进日志（WeKnora
        // RecordRetrievalCut 口径；pool 与输出解耦=take(top_n×rerank_window_mult) 既有面）
        log_event("info", "search", &format!(
            "rerank_combo(chunk): pool={n} -> top{top_n} cut={} mmr={} lambda={} w=({}/{}/{})",
            n.saturating_sub(top_n), hp.rerank_mmr, hp.mmr_lambda,
            hp.rerank_w, hp.basesrc_w, hp.source_w));
    }
    // /cap 族实验通道：缺省
    // cap_cascade_fix=true → 走单趟双条件贪心（级联席位损耗修复）+ 可选换席精排
    // （近失/严格/覆盖三变体缺省全关）；四参显式全关才走 legacy 分支= 行为锚。
    let cap_new_on = hp.cap_cascade_fix || hp.cap_nearmiss_swap || hp.cap_swap_better || hp.cap_cov_swap;
    let chosen: Vec<&(i64, f64, Vec<(&'static str, f64)>, f64, f64)> = if hp.file_cap == 0 {
        // file_cap=0=整级关停口径（legacy 先例）——任何 cap 开关不改变
        // 「不折叠」语义；单趟分支若按维独立判 cap，本角落会静默引入工单折叠，
        // 故本判断前置于 cap_new_on（连带跳过换席精排段）。
        scored.iter().take(top_n).collect()
    } else if cap_new_on {
        // 豁免键=查询点名工单（ticket_of_file(query)，与 legacy ticket_cap_select 同款）：
        // 在 ticket_of 闭包层滤为无键=「不受限不计数」语义对单趟与换席两段同时生效。
        let exempt_t = ticket_of_file(query);
        let file_of = |id: i64| by_id.get(&id).map(|r| r.file.clone());
        let tkt_of = |id: i64| by_id.get(&id).map(|r| r.file.clone())
            .and_then(|f| ticket_of_file(&f))
            .filter(|t| Some(t.as_str()) != exempt_t.as_deref());
        let ids: Vec<i64> = scored.iter().map(|c| c.0).collect();
        let sel = cap_select_single_pass(&ids, &file_of, &tkt_of, hp.file_cap, hp.ticket_cap,
            top_n, None);
        let sel_set: std::collections::HashSet<i64> = sel.iter().copied().collect();
        let pool_rest: Vec<i64> = ids.iter().copied()
            .filter(|id| !sel_set.contains(id)).collect();
        // 换席精排：fin 查表（scored fin 降序已定）+ 覆盖=查询词面（tokenize_zh 去重、
        // 单字 token 不计——与 bm25 ASCII≥4 整 token 保护口径不冲突，中文字面 2 字起算）
        let fin_map: std::collections::HashMap<i64, f64> =
            scored.iter().map(|c| (c.0, c.4)).collect();
        let qtoks: std::collections::BTreeSet<String> = tokenize_zh(query).into_iter()
            .filter(|t| t.chars().count() >= 2).collect();
        let cov_of = |id: i64| -> usize {
            let Some(r) = by_id.get(&id) else { return 0; };
            let blob = format!("{}{}", r.file, r.text);
            qtoks.iter().filter(|t| blob.contains(t.as_str())).count()
        };
        let sel = cap_refine_select(&sel, &pool_rest,
            |id| fin_map.get(&id).copied().unwrap_or(0.0), &file_of, &tkt_of, cov_of,
            hp.file_cap, hp.ticket_cap,
            hp.cap_nearmiss_swap, hp.cap_nearmiss_delta, hp.cap_swap_better, hp.cap_cov_swap);
        scored.iter().filter(|c| sel.contains(&c.0)).collect()
    } else {
        let ids: Vec<i64> = scored.iter().map(|c| c.0).collect();
        let sel = file_cap_select(&ids, |id| by_id.get(&id).map(|r| r.file.clone()), hp.file_cap, top_n);
        // 同工单第二段贪心（串行两段=单趟双条件贪心，见设计文档缺陷 #6）；
        // 无工单号文件在第一段已按 file 维让位，本段键空照选
        // （注：/cap 票观测表明该等价在窗口长度上不成立——级联席位损耗，
        // 单趟路径修复且 为缺省；本 legacy 分支仅四参显式全关可达=行为锚保留）
        let sel = ticket_cap_select(&sel, |id| by_id.get(&id).map(|r| r.file.clone()), hp.ticket_cap, top_n,
            ticket_of_file(query).as_deref());
        scored.iter().filter(|c| sel.contains(&c.0)).collect()
    };
    // 覆写叠加预备——本轮命中块 (file,hash(text)) 批量查覆写（一次 IN 查询，
    // ≤top_n 条）。复用上方 freshness 元数据连接（usage，同连接同查询值恒等口径），
    // 开库失败=无覆写叠加、检索主路照常（降级不殉职口径）。键含 hash：重灌同文自动
    // 挂回新块、改文自然失活。
    let ovr_map: std::collections::HashMap<(String, String), (String, i64)> = usage.as_ref()
        .map(|c| chunk_overrides_lookup(c, &chosen.iter().filter_map(|(id, ..)| {
            by_id.get(id).map(|r| (r.file.clone(), chunk_text_hash(&r.text)))
        }).collect::<Vec<_>>()))
        .unwrap_or_default();
    let out: Vec<serde_json::Value> = chosen.iter().copied().filter_map(|(id, s, pts, fresh, fin)| {
        by_id.get(id).map(|r| {
            let mut bd = serde_json::Map::new();
            for (name, p) in pts { bd.insert(name.to_string(), serde_json::json!(p)); }
            bd.insert("recency".to_string(), serde_json::json!(fresh));
            let lane = pts.first().map(|(n, _)| *n).unwrap_or("vector");
            let lanes: Vec<&str> = pts.iter().map(|(n, _)| *n).collect();
            let reason = relevance_reason(&bd);
            // 服务器权威出处 uri——UI/agent 不再各自拼。mem://source/{basename} 经
            // parse_mem_uri（标识段百分号解码）→ resolve_mem_object Source 分支可解析
            //（sync.rs 兼容剥 corpus/inbox 前缀）；文件名过 mem_uri_encode 与 rules_api
            // fs 树叶 uri 同口径（含 % 等保留字符的文件名裸拼会在解码段报错）。
            // id 即 chunks.rowid（INTEGER PRIMARY KEY），语义=chunk_id，不另造重复字段。
            let mut v = serde_json::json!({
                "id": r.id,
                "uri": format!("mem://source/{}", crate::rules_api::mem_uri_encode(&r.file)),
                "file": r.file, "section": r.section, "type": r.ctype, "date": r.date,
                "text": r.text, "rrf": s, "score": fin, "lane": lane, "lanes": lanes,
                "breakdown": serde_json::Value::Object(bd),
                "relevance_reason": reason,
            });
            // C1-③：alias 查询侧扩展留痕（query 级出处，同 two_hop/expanded 类；
            // 仅实验开档时存在，缺省 None 不写字段=响应保持一致）
            if let Some(toks) = &alias_expanded {
                v["alias_expand"] = serde_json::json!(toks);
            }
            // 精排组合分实验逐行诊断块（nb=基础分名次归一/src=来源分/jac=MMR 选取时
            // 最大 Jaccard；仅 rerank_combo 开档时存在=响应保持一致红线）。score 字段
            // 在 combo 生效时已是组合分终分（降级纪律：rerank 缺席项 0，序=基础+来源）。
            if let Some(d) = combo_diag.get(id) {
                v["combo"] = d.clone();
            }
            // 覆写命中 → text 换 override_text + overridden/override_revision 标记；
            // 原块 chunks.text 原封不动（禁 UPDATE chunks.text 红线不受影响）。两标记与
            // uri 同属出处保留面——trim_slim_hits 黑名单剥除集不含（api_native.rs B1 注
            // 「新增剥除字段时不得把出处字段划入」钉死），trim 后必须幸存。
            if let Some((otext, rev)) =
                ovr_map.get(&(r.file.clone(), chunk_text_hash(&r.text))) {
                v["text"] = serde_json::json!(otext);
                v["overridden"] = serde_json::json!(true);
                v["override_revision"] = serde_json::json!(rev);
            }
            v
        })
    }).collect();
    t.fuse_ms += RetrievalTiming::ms(tf);
    (out, t)
}

// 在块命中较弱且笔记标题覆盖率较高时，从笔记提取标识符扩展查询。
// 将扩展词拼接到原查询，重放检索并标注二跳出处。
//
// 【回归红线】two_hop=false 或未触发（阈值未达/无扩展词）路径返回值与 do_hybrid_timed
// 直调逐字节一致；two_hop/expanded 为新增出处留痕字段，trim_slim_hits 黑名单剥除集
// 不含（B1 先例：出处保留面，trim 后必须幸存）。mode=vector/bm25 诊断单路不接（评测
// 三车道口径中 vector/bm25 保持纯净）；kind=memory|all 不接（all 记忆在前，二跳收益
// 重叠且回归面翻倍，此处不接）。

/// 触发阈值：记忆 top1/2 标题被 query 覆盖率（char bigram）下限——论证见节首注
pub(crate) const TWO_HOP_COV_MIN: f64 = 0.6;
/// 触发阈值：chunk 第一跳 top1 rrf 上限（弱命中判定）——论证见节首注
pub(crate) const TWO_HOP_TOP1_MAX: f64 = 0.013;
/// 扩展词上限（防噪声；长度降序截断）
pub(crate) const TWO_HOP_MAX_TERMS: usize = 6;
/// 记忆车道第一跳取深（top-2：top1 是源笔记主供给，top2 兜底短笔记/空正文）
pub(crate) const TWO_HOP_MEM_TOPK: usize = 2;
/// 源笔记正文抽取窗（字符数；与验证模拟逐字节对齐：两笔记 join 后截断）
pub(crate) const TWO_HOP_BODY_CHARS: usize = 2000;

/// two_hop 请求参数三态：Off=false 强制关（逐字节旁路）/ On=true 强制开（跳过弱命中
/// 阈值，仍需扩展词非空）/ Auto=缺省（双轴阈值触发）
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum TwoHopMode {
    Off,
    Auto,
    On,
}

/// C1-①：标题词面覆盖率——title 的 char bigram 集合中被 query bigram 集合覆盖的比例
/// （与验证模拟 Python 版逐式对齐：两侧都先剥全部空白、bigram 去重集合、|A∩B|/|A|）。
/// title 空/单字 → 0.0（单字 bigram 永不被 2 元集合命中，与模拟 return {s} 行为等效）。
pub(crate) fn two_hop_title_cov(title: &str, query: &str) -> f64 {
    let squeeze = |s: &str| -> Vec<char> { s.chars().filter(|c| !c.is_whitespace()).collect() };
    let t = squeeze(title);
    if t.len() < 2 { return 0.0; }
    let q = squeeze(query);
    let mut qb: std::collections::HashSet<[char; 2]> = std::collections::HashSet::new();
    if q.len() >= 2 {
        for w in q.windows(2) { qb.insert([w[0], w[1]]); }
    }
    let mut tb: std::collections::HashSet<[char; 2]> = std::collections::HashSet::new();
    for w in t.windows(2) { tb.insert([w[0], w[1]]); }
    if tb.is_empty() { return 0.0; }
    let hit = tb.iter().filter(|b| qb.contains(*b)).count();
    hit as f64 / tb.len() as f64
}

/// C1-①：规则抽取扩展词（零 LLM）。四类正则与验证模拟逐式对齐：
/// ① 工单号（ticket_of_file 同族 5-8 位口径）；② 十六进制串 ≥8 位（短哈希/长数字标识）；
/// ③ ASCII 标识符 ≥6 且（含下划线或第 2 字符起含大写）=驼峰/下划线类名——纯小写词
/// （general/timeout/worker/backlog）排除：泛词噪声供给效率为负（b2 教训），
/// N042 backlog 类留给 P1 alias join 治理；
/// ④ CJK 引号短语（「『“ 2-40 字且含中文字符）——ASCII 串已被 ③ 覆盖，引号规则只补中文短语桥（正交不重叠）。
/// 去重：与 query 大小写不敏感包含关系去重 + 词间小写去重；收集序=①→④ 各类内正文序
/// （与模拟 stable sort 前序一致）；长度（字符数）降序、稳定排序、截 TWO_HOP_MAX_TERMS。
pub(crate) fn two_hop_extract_terms(body: &str, query: &str, limit: usize) -> Vec<String> {
    static RE_TICKET: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"工单\d{5,8}").unwrap()
    });
    static RE_HEX: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"\b[0-9A-Fa-f]{8,}\b").unwrap()
    });
    static RE_IDENT: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"\b[A-Za-z][A-Za-z0-9_]{5,}\b").unwrap()
    });
    static RE_QUOTED: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r#"[「『“]([^「『”』]{2,40})[」』”]"#).unwrap()
    });
    let body: String = body.chars().take(TWO_HOP_BODY_CHARS).collect();
    let ident_ok = |t: &str| t.contains('_') || t.chars().skip(1).any(|c| c.is_uppercase());
    let has_cjk = |s: &str| s.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c));
    let mut collected: Vec<String> = Vec::new();
    for m in RE_TICKET.find_iter(&body) { collected.push(m.as_str().to_string()); }
    for m in RE_HEX.find_iter(&body) { collected.push(m.as_str().to_string()); }
    for m in RE_IDENT.find_iter(&body) {
        if ident_ok(m.as_str()) { collected.push(m.as_str().to_string()); }
    }
    for c in RE_QUOTED.captures_iter(&body) {
        if let Some(g) = c.get(1) {
            if has_cjk(g.as_str()) { collected.push(g.as_str().to_string()); }
        }
    }
    let ql = query.to_lowercase();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut out: Vec<String> = Vec::new();
    for t in collected {
        let k = t.to_lowercase();
        if seen.contains(&k) || ql.contains(&k) { continue; }
        seen.insert(k);
        out.push(t);
    }
    // 长度（字符数）降序、稳定排序（并列保收集序，与模拟 sort(key=len, reverse=True) 一致）
    out.sort_by(|a, b| b.chars().count().cmp(&a.chars().count()));
    out.truncate(limit);
    out
}

/// C1-①：触发判定（双轴联合，auto 用；On 强制跳过）——阈值论证见节首注。
/// 中-2 收口：阈值经参传入（调用方读 HybridParams，缺省=编译常量完全等价），
/// 纯函数不再直读常量，参数面/编译面单一出处。
pub(crate) fn two_hop_triggered(cov: f64, top1_rrf: f64, forced: bool, cov_min: f64, top1_max: f64) -> bool {
    if forced { return true; }
    cov >= cov_min && top1_rrf < top1_max
}

/// C1-①：二跳包装入口——search_api chunk 路径消费（替代直调 do_hybrid_timed）。
/// 第一跳正常执行；two_hop=Off 或 mode 非 hybrid 逐字节透传第一跳；弱命中（Auto 双轴
/// 阈值 / On 强制）且记忆车道 top 标题词面一致且抽得扩展词时，拼接重放一次并以
/// two_hop/expanded 标记第二跳结果整体替换（留痕可观测、可关）。任何一步不满足即
/// 原样返回第一跳——不触发路径与 do_hybrid_timed 直调逐字节一致（回归红线）。
pub(crate) fn do_hybrid_two_hop(query: &str, top_n: usize, mode: Option<&str>, space: Option<&str>,
                     graph_lanes: bool, do_fresh: bool, mrl: Option<usize>, th: TwoHopMode)
                     -> (Vec<serde_json::Value>, RetrievalTiming) {
    let (out, mut t) = do_hybrid_timed(query, top_n, mode, space, graph_lanes, do_fresh, mrl);
    let mode = mode.unwrap_or("hybrid");
    if th == TwoHopMode::Off || mode != "hybrid" { return (out, t); }
    // 中-2 收口：双轴阈值读 HybridParams（请求级 params/进程覆盖/env/Default 四级，
    // 缺省=编译常量）——只调阈值，三态 th 语义不变
    let hp = hybrid_params();
    // 第一跳：记忆车道（复用既有入口 do_memory_hybrid_hits_timed，最小侵入不复制实现；
    // deep/rerank/event_win 均关——只取 top-2 源笔记；fresh 透传保持 eval 确定性口径）
    let kconn = match Connection::open(kernel_db()) {
        Ok(c) => c,
        Err(e) => {
            log_event("info", "search", &format!("two-hop first-hop kernel.db open failed, passing through first-hop results: {e}"));
            return (out, t);
        }
    };
    // mem_db 是 expect 面（记忆库损坏会 panic）——请求路径零 panic 口径改用 raw+降级
    // 短路前置：top1 rrf 强命中（≥TWO_HOP_TOP1_MAX）时 cov 再高也必不触发
    // （双轴合取），原实现却先跑记忆车道第一跳才判——强命中查询（生产大多数）白付一次
    // 记忆检索。前置短路后输出保持一致（未触发路径 out 原样返回），仅省成本；
    // two_hop=On 显式模式不走短路（用户显式要求强制作二跳）。
    let top1_rrf = out.first().and_then(|r| r["rrf"].as_f64()).unwrap_or(0.0);
    if th == TwoHopMode::Auto && top1_rrf >= hp.two_hop_top1_max { return (out, t); }
    let mconn = match crate::util::mem_db_raw() {
        Ok(c) => c,
        Err(e) => {
            log_event("info", "search", &format!("two-hop first-hop memory.db open failed, passing through first-hop results: {e}"));
            return (out, t);
        }
    };
    let (mhits, tm) = do_memory_hybrid_hits_timed(&kconn, &mconn, query, TWO_HOP_MEM_TOPK, space,
                                                   graph_lanes, do_fresh, false, false, None);
    t = t.merge(tm);
    // 双轴触发判定（max 覆盖率取自 top1/2 标题；top1_rrf 已前置算得）
    let cov = mhits.iter()
        .map(|m| two_hop_title_cov(m["title"].as_str().unwrap_or(""), query))
        .fold(0.0f64, f64::max);
    if !two_hop_triggered(cov, top1_rrf, th == TwoHopMode::On, hp.two_hop_cov_min, hp.two_hop_top1_max) {
        return (out, t);
    }
    // 规则抽取（与验证模拟逐字节对齐：两笔记正文 join 后截 TWO_HOP_BODY_CHARS）
    let body = mhits.iter()
        .map(|m| m["text"].as_str().unwrap_or("").chars().take(TWO_HOP_BODY_CHARS).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n");
    let expanded = two_hop_extract_terms(&body, query, TWO_HOP_MAX_TERMS);
    if expanded.is_empty() { return (out, t); }
    // 第二跳：拼接重放（原 query 保权重在前），非破坏性合并保留第一跳 top-2
    let q2 = format!("{query} {}", expanded.join(" "));
    let (mut out2, t2) = do_hybrid_timed(&q2, top_n, Some(mode), space, graph_lanes, do_fresh, mrl);
    for r in out2.iter_mut() {
        r["two_hop"] = serde_json::json!(true);
        r["expanded"] = serde_json::json!(expanded);
    }
    let merged = two_hop_merge_hits(out2, &out, top_n);
    log_event("info", "search",
        &format!("P0 two-hop triggered: cov={cov:.2} top1_rrf={top1_rrf:.6} expanded={expanded:?}"));
    (merged, t.merge(t2))
}

/// Strip decorative bullet/star prefixes from L1 memory titles before title coverage matching.
pub(crate) fn strip_memory_title_prefix(title: &str) -> &str {
    let mut s = title.trim_start();
    loop {
        let next = s
            .strip_prefix('★')
            .or_else(|| s.strip_prefix('·'))
            .or_else(|| s.strip_prefix('•'))
            .or_else(|| s.strip_prefix('-'))
            .or_else(|| s.strip_prefix('*'));
        match next {
            Some(rest) => s = rest.trim_start(),
            None => break,
        }
    }
    s
}

/// Extract a local source filename from `memories.source_ref`, rejecting empty or URL refs.
pub(crate) fn extract_source_filename(source_ref: &str) -> Option<&str> {
    let s = source_ref.trim();
    if s.is_empty() || s.contains("://") {
        return None;
    }
    let stripped = s
        .strip_prefix("lib-distill:")
        .or_else(|| s.strip_prefix("session:"))
        .or_else(|| s.strip_prefix("inbox:"))
        .or_else(|| s.strip_prefix("corpus:"))
        .unwrap_or(s)
        .trim();
    if stripped.is_empty() { None } else { Some(stripped) }
}

/// Minimum title bigram coverage for L1-to-L0 provenance bridge matching.
const PROVENANCE_TITLE_COV_MIN: f64 = 0.85;

/// Provenance bridge candidate linking a matched active L1 memory to its L0 source document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProvenanceCandidate {
    pub(crate) source_file: String,
    pub(crate) excerpt: String,
}

/// Find up to 2 `ProvenanceCandidate` entries whose active L1 memory title has >= 0.85
/// bigram coverage of `query`, strictly respecting `space` when specified.
pub(crate) fn l1_provenance_candidates(
    mconn: &Connection,
    query: &str,
    space: Option<&str>,
) -> Vec<ProvenanceCandidate> {
    struct ScoredProvenance {
        cov: f64,
        title_len: usize,
        id: String,
        source_file: String,
        excerpt: String,
    }

    const SQL: &str = "SELECT id, COALESCE(title,''), COALESCE(content,''), COALESCE(source_ref,'') \
                       FROM memories \
                       WHERE status='active' AND source_ref IS NOT NULL AND source_ref != '' \
                         AND (?1 IS NULL OR space_id = ?1)";
    let rows: Vec<(String, String, String, String)> = mconn
        .prepare(SQL)
        .and_then(|mut st| {
            st.query_map(rusqlite::params![space], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })
            .map(|it| it.filter_map(row_ok).collect())
        })
        .unwrap_or_default();
    let mut scored: Vec<ScoredProvenance> = rows
        .into_iter()
        .filter_map(|(id, title, content, source_ref)| {
            let clean = strip_memory_title_prefix(&title);
            let title_len = clean.chars().count();
            if title_len < 5 {
                return None;
            }
            let cov = two_hop_title_cov(clean, query);
            if cov < PROVENANCE_TITLE_COV_MIN {
                return None;
            }
            let sf = extract_source_filename(&source_ref)?;
            let excerpt: String = content.chars().take(500).collect();
            Some(ScoredProvenance {
                cov,
                title_len,
                id,
                source_file: sf.to_string(),
                excerpt,
            })
        })
        .collect();
    scored.sort_by(|a, b| {
        b.cov
            .partial_cmp(&a.cov)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.title_len.cmp(&a.title_len))
            .then_with(|| a.id.cmp(&b.id))
    });
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for item in scored {
        if seen.insert(item.source_file.clone()) {
            out.push(ProvenanceCandidate {
                source_file: item.source_file,
                excerpt: item.excerpt,
            });
            if out.len() >= 2 {
                break;
            }
        }
    }
    out
}

/// Non-destructively merge Hop 2 hits (`out2`) with Hop 1's top-2 hits (`hop1`) so strong
/// Hop 1 matches are never evicted by query expansion while keeping `out2[0]` at index 0.
pub(crate) fn two_hop_merge_hits(
    mut out2: Vec<serde_json::Value>,
    hop1: &[serde_json::Value],
    top_n: usize,
) -> Vec<serde_json::Value> {
    if top_n == 0 {
        return vec![];
    }
    out2.truncate(top_n);
    let mut missing: Vec<serde_json::Value> = Vec::new();
    for item in hop1.iter().take(2) {
        let id = &item["id"];
        let exists = out2.iter().any(|r| r["id"] == *id);
        if !exists {
            missing.push(item.clone());
        }
    }
    for item in missing {
        if out2.len() < top_n {
            out2.push(item);
        } else if top_n >= 2 {
            let protect = 1usize;
            let target = (protect..top_n)
                .rev()
                .find(|&i| !hop1.iter().take(2).any(|h| h["id"] == out2[i]["id"]));
            if let Some(pos) = target {
                out2[pos] = item;
            }
        }
    }
    out2
}

// ═══ C1-① 单测：抽取正则各型 / 覆盖率 / 触发双轴（包装器行为锚见 g_live_table_tests 尾部）═══
#[cfg(test)]
pub(crate) mod two_hop_tests {
    use super::*;

    /// 抽取规则①：工单号（5-8 位整段捕获）；四位不匹配（ticket_of_file 同口径）
    #[test]
    fn two_hop_extract_ticket() {
        let body = "模块A 超时问题见 工单1000004，关联 工单1000003 的实现。四位 工单123 不算。";
        let t = two_hop_extract_terms(body, "沙盒测试模式开关", 6);
        assert!(t.contains(&"工单1000004".to_string()), "{t:?}");
        assert!(t.contains(&"工单1000003".to_string()), "{t:?}");
        assert!(!t.iter().any(|x| x == "工单123"), "四位工单不得整段捕获: {t:?}");
    }

    /// 抽取规则②：十六进制 ≥8 位（短哈希/长数字标识）；7 位不收
    #[test]
    fn two_hop_extract_hex() {
        let body = "提交 a1b2c3d4e5 与 11223344aabb，短哈希 123456a 不收，纯词 abcdef01 收。";
        let t = two_hop_extract_terms(body, "无关查询词", 6);
        assert!(t.contains(&"a1b2c3d4e5".to_string()), "{t:?}");
        assert!(t.contains(&"11223344aabb".to_string()), "{t:?}");
        assert!(t.contains(&"abcdef01".to_string()), "{t:?}");
        assert!(!t.iter().any(|x| x == "123456a"), "7 位短哈希不收: {t:?}");
    }

    /// 抽取规则③：驼峰/下划线标识符收，纯小写词排除；6 位下限（5 位排除）
    #[test]
    fn two_hop_extract_ident_camel_underscore() {
        let body = "类 RpcTaskManagerImpl 与 taskQueryExecutor、常量 APP_PASSword_123；\
                    泛词 general timeout backlog 不收；5 位 Ident 与 4 位 Idx 不收。";
        let t = two_hop_extract_terms(body, "线程池重命名", 10);
        assert!(t.contains(&"RpcTaskManagerImpl".to_string()), "{t:?}");
        assert!(t.contains(&"taskQueryExecutor".to_string()), "{t:?}");
        assert!(t.contains(&"APP_PASSword_123".to_string()), "{t:?}");
        for w in ["general", "timeout", "backlog", "Ident", "Idx"] {
            assert!(!t.iter().any(|x| x == w), "纯小写/过短标识符须排除 {w}: {t:?}");
        }
    }

    /// 抽取规则④：CJK 引号短语收（含中文）；纯小写 ASCII 引号串不走引号规则
    ///（驼峰 ASCII 串如 "GeneralSwitch" 会由规则③以标识符身份捕获——正交不重叠的既定口径）
    #[test]
    fn two_hop_extract_cjk_quoted() {
        let body = "定案：「测试沙盒」与『异步队列缓存』，纯小写 \"generalswitch\" 不走引号规则。";
        let t = two_hop_extract_terms(body, "开关位置", 10);
        assert!(t.contains(&"测试沙盒".to_string()), "{t:?}");
        assert!(t.contains(&"异步队列缓存".to_string()), "{t:?}");
        assert!(!t.contains(&"generalswitch".to_string()), "纯小写引号串（非驼峰非下划线）须排除: {t:?}");
    }

    /// 去重与上限：query 已含（大小写不敏感）不加；词间小写去重保先见；长度降序（稳定）截 6
    #[test]
    fn two_hop_extract_dedup_cap_order() {
        // 收集序：TaskQueryExecutor(query 已含,弃) → AbcDefGhij → ABCDEFGHIJ(同小写,弃)
    // → KlmNoPqrst → 工单1000004 → 长长长长长长中文短语
        let body = "TaskQueryExecutor AbcDefGhij ABCDEFGHIJ KlmNoPqrst 工单1000004 「长长长长长长中文短语」";
        let q = "重命名 taskqueryexecutor";
        let t = two_hop_extract_terms(body, q, 6);
        assert!(!t.iter().any(|x| x.eq_ignore_ascii_case("TaskQueryExecutor")),
            "query 已含（大小写不敏感包含）须弃: {t:?}");
        assert_eq!(t.iter().filter(|x| x.eq_ignore_ascii_case("abcdefghij")).count(), 1,
            "词间同小写去重保先见: {t:?}");
        assert_eq!(t.len(), 4, "{t:?}");
        assert!(t.contains(&"工单1000004".to_string()) && t.contains(&"KlmNoPqrst".to_string()), "{t:?}");
        let lens: Vec<usize> = t.iter().map(|x| x.chars().count()).collect();
        let mut sorted = lens.clone();
        sorted.sort_by(|a, b| b.cmp(a));
        assert_eq!(lens, sorted, "长度降序: {t:?}");
    }

    /// 上限截断：超供时只留长度降序前 limit 个（并列长度稳定保收集序）
    #[test]
    fn two_hop_extract_cap_truncates() {
        let body = "AaBbCcDdEe BbCcDdEeFf CcDdEeFfGgHh";
        let t = two_hop_extract_terms(body, "", 2);
        assert_eq!(t, vec!["CcDdEeFfGgHh".to_string(), "AaBbCcDdEe".to_string()],
            "长度降序截 2（10 字并列保收集序 AaBb 在前）: {t:?}");
    }

    /// 覆盖率：全等 1.0、无关 0.0、空白剥除、空/单字标题 0.0、部分覆盖比例
    #[test]
    fn two_hop_title_cov_cases() {
        assert_eq!(two_hop_title_cov("异步队列缓存优化", "「异步队列缓存优化」的关键事实有哪些？"), 1.0);
        assert_eq!(two_hop_title_cov("索引构建通知", "向量维度取值原则是什么"), 0.0);
        assert_eq!(two_hop_title_cov("", "任何查询"), 0.0, "空标题");
        assert_eq!(two_hop_title_cov("长", "任何查询"), 0.0, "单字标题");
        // 空白剥除：标题内部空格不产生跨空 bigram（与验证模拟 squeeze 一致）
        assert_eq!(two_hop_title_cov("异步 队列", "异步队列"), 1.0);
        // 部分覆盖：开区间（4 bigram 中命中子集）
        let c = two_hop_title_cov("线程池重命名方案", "线程池");
        assert!(c > 0.0 && c < 1.0, "部分覆盖须在开区间: {c}");
    }

    /// 触发双轴：auto 需双条件同时成立；On 强制——两侧阈值边界各配一枚实测锚区穿越案例。
    /// 中-2 收口后阈值显式传参（编译常量=缺省档），断言语义与 逐条不变。
    #[test]
    fn two_hop_triggered_dual_axis() {
        let (cv, tm) = (TWO_HOP_COV_MIN, TWO_HOP_TOP1_MAX);
        assert!(!two_hop_triggered(0.923, 0.014_754, false, cv, tm), "F9 型：cov 高、top1 超限 → 不触发");
        assert!(!two_hop_triggered(0.029, 0.009_375, false, cv, tm), "D1 型：top1 低、cov 不足 → 不触发");
        assert!(!two_hop_triggered(0.556, 0.009_836, false, cv, tm), "F1 型：双轴贴边不足（cov 0.556<0.6）→ 不触发");
        assert!(two_hop_triggered(1.0, 0.009_836, false, cv, tm), "B-ext 主型：双轴全过 → 触发");
        assert!(!two_hop_triggered(0.6, 0.013, false, cv, tm), "边界：top1=0.013 须严格小于才触发");
        assert!(two_hop_triggered(0.6, 0.012_999, false, cv, tm), "边界：贴线内触发");
        assert!(two_hop_triggered(0.0, 0.9, true, cv, tm), "On 强制跳过双轴");
    }

    // ═══ 中-2 收口：双轴阈值入 HybridParams 运行时参数面═══

    /// 缺省等价：不传 params → Default 两阈值=编译常量（行为保持一致锚）；
    /// 空 params 对象/hybrid_params 无覆盖态同样等价。
    #[test]
    fn two_hop_threshold_params_default_equals_compile_consts() {
        let d = HybridParams::default();
        assert_eq!(d.two_hop_cov_min, TWO_HOP_COV_MIN, "缺省=编译常量（逐字节等价红线）");
        assert_eq!(d.two_hop_top1_max, TWO_HOP_TOP1_MAX, "缺省=编译常量（逐字节等价红线）");
        let empty: serde_json::Value = serde_json::from_str("{}").unwrap();
        let p = HybridParams::from_json(&empty).unwrap();
        assert_eq!(p, d, "空 params 对象 → Default 全等");
        // 无覆盖态（测试线程无 guard/env/OnceLock）生效值同样=常量
        assert_eq!(hybrid_params().two_hop_cov_min, TWO_HOP_COV_MIN);
        assert_eq!(hybrid_params().two_hop_top1_max, TWO_HOP_TOP1_MAX);
    }

    /// 传参：params 白名单解析两阈值生效，且改变触发决策（cov 0.8 在缺省 0.6 档本已过、
    /// top1 0.02 在缺省 0.013 档被拦——放宽 top1_max 至 0.05 后同值触发）；拼写变体仍拦截。
    #[test]
    fn two_hop_threshold_params_pass_through_and_take_effect() {
        let v: serde_json::Value = serde_json::from_str(
            r#"{"two_hop_cov_min":0.8,"two_hop_top1_max":0.05}"#).unwrap();
        let p = HybridParams::from_json(&v).unwrap();
        assert_eq!(p.two_hop_cov_min, 0.8);
        assert_eq!(p.two_hop_top1_max, 0.05);
        // 生效面：同一 (cov, top1) 在两档下触发决策不同
        assert!(!two_hop_triggered(0.8, 0.02, false, TWO_HOP_COV_MIN, TWO_HOP_TOP1_MAX),
            "缺省档：top1 0.02 ≥ 0.013 被拦");
        assert!(two_hop_triggered(0.8, 0.02, false, p.two_hop_cov_min, p.two_hop_top1_max),
            "放宽档：同值触发（参数面生效）");
        // 拼写变体照旧白名单拦截
        let typo: serde_json::Value = serde_json::from_str(r#"{"two_hop_cov_min_":0.8}"#).unwrap();
        assert!(HybridParams::from_json(&typo).is_err(), "拼写变体必须被白名单拦截");
        let typo2: serde_json::Value = serde_json::from_str(r#"{"twohop_top1_max":0.05}"#).unwrap();
        assert!(HybridParams::from_json(&typo2).is_err(), "拼写变体必须被白名单拦截");
    }

    /// 非法值：cov 越界（>1/负）、top1_max 负、非数值类型一律 Err（HTTP 层映射 400）。
    #[test]
    fn two_hop_threshold_params_invalid_rejected() {
        for bad in [r#"{"two_hop_cov_min":1.5}"#, r#"{"two_hop_cov_min":-0.1}"#,
                    r#"{"two_hop_top1_max":-1}"#, r#"{"two_hop_cov_min":"高"}"#,
                    r#"{"two_hop_top1_max":true}"#] {
            let v: serde_json::Value = serde_json::from_str(bad).unwrap();
            assert!(HybridParams::from_json(&v).is_err(), "非法值须拒绝: {bad}");
        }
        // 边界合法值放行（cov=0/1、top1_max=0）
        for ok in [r#"{"two_hop_cov_min":0}"#, r#"{"two_hop_cov_min":1}"#,
                   r#"{"two_hop_top1_max":0}"#] {
            let v: serde_json::Value = serde_json::from_str(ok).unwrap();
            assert!(HybridParams::from_json(&v).is_ok(), "边界合法值须放行: {ok}");
        }
    }
}

// ═══ C1-③ 单测：参数面/缺省零变化/供给机制/泛词闸/确定性（全链留痕锚见 g_live_table_tests 尾部）═══
#[cfg(test)]
pub(crate) mod c1p3_alias_expand_tests {
    use super::*;

    fn arow(id: i64, file: &str, text: &str, alias: &str) -> ChunkRow {
        ChunkRow { id, file: file.into(), section: "s".into(), ctype: "doc".into(),
            date: String::new(), text: text.into(), vector: vec![], vector_i8: None,
            alias: alias.into() }
    }

    fn mk_ix(rows: Vec<ChunkRow>) -> FlatIndex {
        let stamp = (rows.len() as i64, rows.iter().map(|r| r.id).max().unwrap_or(0));
        let mut ix = FlatIndex { rows, space: None, i8_mode: false,
            conn: std::sync::Mutex::new(Connection::open_in_memory().unwrap()), mrl_dims: None,
            stamp, proof: Default::default(), cluster_root: Default::default(),
            vocab: Default::default(), docs_tok: vec![], df_tok: Default::default(), avgdl: 0.0,
            docs_field_tok: vec![], df_field: Default::default(), avgdl_field: 0.0 };
        ix.build_tokens();
        ix
    }

    /// 参数面：缺省三关（off=零行为变化红线）+ 白名单解析 + 拼写拦截 + 非法值拒绝
    #[test]
    fn c1p3_alias_expand_param_default_off_and_parse() {
        let d = HybridParams::default();
        assert!(!d.alias_query_expand, "缺省 off（产线默认不改红线）");
        assert_eq!(d.alias_query_expand_docs, 5);
        assert_eq!(d.alias_query_expand_terms, 6);
        let v: serde_json::Value = serde_json::from_str(
            r#"{"alias_query_expand":true,"alias_query_expand_docs":3,"alias_query_expand_terms":8}"#)
            .unwrap();
        let p = HybridParams::from_json(&v).unwrap();
        assert!(p.alias_query_expand);
        assert_eq!(p.alias_query_expand_docs, 3);
        assert_eq!(p.alias_query_expand_terms, 8);
        let typo: serde_json::Value = serde_json::from_str(r#"{"alias_query_expands":true}"#).unwrap();
        assert!(HybridParams::from_json(&typo).is_err(), "拼写变体必须被白名单拦截");
        for bad in [r#"{"alias_query_expand_docs":0}"#, r#"{"alias_query_expand_terms":0}"#,
                    r#"{"alias_query_expand":"on"}"#, r#"{"alias_query_expand_docs":-1}"#] {
            let b: serde_json::Value = serde_json::from_str(bad).unwrap();
            assert!(HybridParams::from_json(&b).is_err(), "非法值须拒绝: {bad}");
        }
    }

    /// off 档零行为变化：alias-only 块零分垫底、扩展留痕恒 None（无第二遍、无字段）
    #[test]
    fn c1p3_alias_expand_off_gated() {
        let ix = mk_ix(vec![
            arow(1, "a.md", "查询锚词 异步队列", "GoldSupplyIdent7777"),
            arow(2, "b.md", "GoldSupplyIdent7777 只在此块正文", ""),
        ]);
        let lane = ix.text_scan("异步队列", 2, None);
        assert_eq!(lane[0].0, 1, "含查询词块居首: {lane:?}");
        assert_eq!(lane.iter().find(|&&(id, _)| id == 2).unwrap().1, 0.0,
            "off 档：alias token 不进查询面，alias-only 块零分");
        assert!(take_alias_expand().is_none(), "off 档不得留扩展痕");
    }

    /// on 档供给主链：第一遍窗口文档的 alias token 拼入查询面重放 → alias-only 块获正分；
    /// 两次运行逐位一致（确定性锚）；采纳词仅来自 alias 词源。
    #[test]
    fn c1p3_alias_expand_on_supplies_and_deterministic() {
        let ix = mk_ix(vec![
            arow(1, "a.md", "查询锚词 异步队列", "GoldSupplyIdent7777"),
            arow(2, "b.md", "GoldSupplyIdent7777 只在此块正文", ""),
            arow(3, "c.md", "完全无关噪音块", ""),
        ]);
        let _g = RequestParamsGuard::arm(HybridParams { alias_query_expand: true, ..Default::default() });
        let on1 = ix.text_scan("异步队列", 3, None);
        let picked = take_alias_expand();
        let on2 = ix.text_scan("异步队列", 3, None);
        assert_eq!(on1, on2, "同索引同查询两次运行逐位一致（确定性红线）: {on1:?} vs {on2:?}");
        let s2 = on1.iter().find(|&&(id, _)| id == 2).unwrap().1;
        assert!(s2 > 0.0, "on 档：alias token 供给查询面 → alias-only 块获正分: {on1:?}");
        let picked = picked.expect("on 档有供给必留痕");
        assert_eq!(picked, vec!["goldsupplyident7777".to_string()],
            "采纳词=alias token（tokenize 小写口径）且不含查询已含词: {picked:?}");
        assert_eq!(take_alias_expand().expect("第二次扫描同样留痕"), picked,
            "两次扫描采纳词一致");
        drop(_g);
        assert!(take_alias_expand().is_none(), "take 消费一次即清");
    }

    /// 泛词双闸：df 占比与绝对量双高才排除——小语料（3 块全含词）df 占比 100% 但绝对量
    /// <32 不误杀（小空间索引通道不失活）；≥32 块全含词则排除。
    #[test]
    fn c1p3_alias_expand_df_gate_conjective() {
        // 小语料侧：3 块全含 WideTokenHere（占比 1.0>1% 但 df=3<32）→ 照常采纳
        let small = mk_ix(vec![
            arow(1, "a.md", "查询锚词 异步队列 WideTokenHere", "WideTokenHere RareSupplyIdent"),
            arow(2, "b.md", "RareSupplyIdent 在此块 WideTokenHere", ""),
            arow(3, "c.md", "无关噪音 WideTokenHere", ""),
        ]);
        let _g = RequestParamsGuard::arm(HybridParams { alias_query_expand: true, ..Default::default() });
        let _ = small.text_scan("异步队列", 3, None);
        let picked = take_alias_expand().expect("小语料不误杀");
        assert!(picked.contains(&"widetokenhere".to_string()),
            "占比超限但绝对量不足 → 不排除: {picked:?}");
        assert!(picked.contains(&"raresupplyident".to_string()), "{picked:?}");
        // 大语料侧：33 块全含 wideOnlyToken（df=33≥32 且占比 1.0>1%）→ 排除；
        // 稀有词照常采纳。wideOnlyToken 无供给对象（他块不含）不影响其余供给。
        let mut rows = vec![arow(1, "a.md", "查询锚词 异步队列 wideOnlyToken",
            "wideOnlyToken RareGateIdent")];
        for i in 2..=33 {
            rows.push(arow(i, &format!("f{i}.md"), "无关填充 wideOnlyToken", ""));
        }
        rows.push(arow(34, "rare.md", "RareGateIdent 稀有块", ""));
        let big = mk_ix(rows);
        let _ = big.text_scan("异步队列", 5, None);
        let picked = take_alias_expand().expect("稀有词仍供给");
        assert!(!picked.contains(&"wideonlytoken".to_string()),
            "双高泛词须被排除: {picked:?}");
        assert!(picked.contains(&"raregateident".to_string()), "{picked:?}");
        drop(_g);
    }

    /// 强度档：terms 截断按（得分质量降序、词面升序 tie）取前 M；查询已含词不重复采纳
    #[test]
    fn c1p3_alias_expand_terms_cap_and_order() {
        // 两窗口块：aasupplytoken 质量权重=两块得分之和 > ccsupplytoken（仅第二块供给）
        // → M=1 时质量降序取 aasupplytoken（词面升序 tie 路径另见 df_gate 测试）
        let ix = mk_ix(vec![
            arow(1, "a.md", "查询锚词 异步队列 AaSupplyToken", "AaSupplyToken BbSupplyToken"),
            arow(2, "b.md", "查询锚词 异步队列补充 AaSupplyToken", "CcSupplyToken"),
            arow(3, "c.md", "AaSupplyToken 落地记录", ""),
        ]);
        let _g = RequestParamsGuard::arm(HybridParams { alias_query_expand: true,
            alias_query_expand_terms: 1, ..Default::default() });
        let _ = ix.text_scan("异步队列", 3, None);
        let picked = take_alias_expand().expect("有供给");
        assert_eq!(picked.len(), 1, "强度档 M=1 截断: {picked:?}");
        assert_eq!(picked[0], "aasupplytoken", "质量最高者入选: {picked:?}");
        drop(_g);
    }

    /// 零供给退化：查询无任何正分窗口 → 无第二遍、留痕 None（与关闭态返回值等价）
    #[test]
    fn c1p3_alias_expand_no_positive_window_noop() {
        // 语料纯 ASCII、查询纯 CJK 且分词无交集（jieba 切「完全/不同/词汇」类，
        // 不与 filler 词面相撞）——第一遍全零分
        let ix = mk_ix(vec![
            arow(1, "a.md", "zzzqqq filler content", "GoldSupplyIdent7777"),
            arow(2, "b.md", "another zzzwww filler", ""),
        ]);
        let _g = RequestParamsGuard::arm(HybridParams { alias_query_expand: true, ..Default::default() });
        let lane = ix.text_scan("完全不同词汇", 2, None);
        drop(_g);
        assert!(lane.iter().all(|&(_, s)| s == 0.0), "零正分窗口: {lane:?}");
        assert!(take_alias_expand().is_none(), "无供给不留痕");
    }
}

// 拆分桥接：timewin/shadow_hnsw/related 自本文件迁出后，历史 `crate:retrieval:X`
// 显式引用与根部供给链保持不变（经 re-export 转发）；影子退役清账新增
// resident_flat 桥（F2 常驻 flat 机制自影子文件迁出驻此，历史 crate:retrieval: 路径不断）
pub(crate) use crate::timewin::*;
pub(crate) use crate::shadow_hnsw::*;
pub(crate) use crate::resident_flat::*;
pub(crate) use crate::related::*;

// ═══ G graph_search 支撑语料重接 chunks 活表——TDD 行为锚 ═══
// 语义契约变更：do_search 数据源自 export/v7/chunks_snapshot.parquet（旧 Python 导出
// 管线冻结语料，生产缺失， graph_search 对全查询 503）重接 kernel.db chunks
// 活表（实时语料）。两段式行为保持：do_kg 实体语义命中名 → do_search 语料块支撑。
#[cfg(test)]
pub(crate) mod g_live_table_tests {
    use super::*;
    use crate::obs::vec_to_blob;

    /// 异步并发约束：ST_HOME 夹具持 ST_HOME_TEST_LOCK 全程 + Drop 摘 env + 清临时目录
    /// （C1Env 同款）；Drop 追加 kg 实体常驻置脏（W5Env 先例——db_path 校验亦会自愈，
    /// 双保险防本库行残留给后续测试）。
    struct GEnv {
        _g: std::sync::MutexGuard<'static, ()>,
        dir: std::path::PathBuf,
    }
    fn g_fx(tag: &str) -> GEnv {
        let lock = crate::rules_api::ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_glive_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        GEnv { _g: lock, dir }
    }
    impl Drop for GEnv {
        fn drop(&mut self) {
            kg_resident_mark_reload();
            // B1 起：本组 do_hybrid 直查测试会灌 chunks 常驻索引（RESIDENT_FLAT）——
            // Drop 置脏防本库行残留给后续测试（上行 kg 同款双保险）
            resident_mark_reload();
            // R4Env 粘性口径（异步并发约束）：ST_KERNEL_DB 摘除（恢复 kernel_db 按
            // ST_HOME 解析），ST_HOME 不摘——摘除会造出「未钉窗口」，并行未钉测试经
            // data_root 触 隔离守卫 panic（X2 教训同源：摘 ST_HOME 曾撞
            // queue_timeout_tests；g6 注：env 粘性钉定全程有效，并行邻居容忍重钉）。
            std::env::remove_var("ST_KERNEL_DB");
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// 查询向量注入：embed_query_shared 首查即查 query_vec_cache——预置入即确定性
    /// 向量源（无真实嵌入模型可跑），机制同 query_vec_cache_tests；查询串带票前缀
    /// 保证跨测试唯一，缓存残留互不串。
    fn g_qvec(q: &str, v: &[f32]) {
        crate::obs::query_vec_cache().lock().unwrap_or_else(|e| e.into_inner())
            .put(q.to_string(), v.to_vec());
    }

    /// 空 gguf 占位（只骗过 handler 模型存在性守卫；嵌入走缓存注入不触达模型，
    /// c1_walkthrough_tests 同款技巧）
    fn g_touch_gguf() {
        let path = crate::gguf_path();
        let p = std::path::Path::new(&path);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, b"").unwrap();
    }

    /// 活表种子：chunks 两行 + kg_entities 一行。向量设计兼作两段式判别器——
    /// 查询向量 [1,0,0] 语义命中实体「G票实体甲」（[1,0,0]）；实体名的第二段查询
    /// 向量 [0,1,0] 对齐块 A、与块 C（[1,0,0]，恰与原查询对齐）正交。若两段式退化成
    /// 「拿原查询直检索料」，C 会反超 A，锚即红。无 parquet（export/v7 不存在）——
    /// 即「快照缺失环境」。
    fn g_seed(home: &std::path::Path) {
        // ST_HOME 即数据根（conn:data_root）：kernel.db 在 $ST_HOME/kernel.db
        let c = Connection::open(home.join("kernel.db")).unwrap();
        c.execute_batch(
            "CREATE TABLE chunks(id INTEGER PRIMARY KEY, file TEXT, section TEXT, type TEXT,
               date TEXT, text TEXT, vector BLOB, vector_i8 BLOB,
               origin TEXT NOT NULL DEFAULT 'python', alias_tokens TEXT NOT NULL DEFAULT '');
             CREATE TABLE kg_entities(name TEXT PRIMARY KEY, type TEXT, desc TEXT, vector BLOB);").unwrap();
        c.execute("INSERT INTO chunks(id,file,section,type,date,text,vector) \
                   VALUES(1,'g-live-a.md','s','doc','2026-10-01','G票实体甲 的工单处理记录',?)",
            rusqlite::params![vec_to_blob(&[0.0f32, 1.0, 0.0])]).unwrap();
        c.execute("INSERT INTO chunks(id,file,section,type,date,text,vector) \
                   VALUES(2,'g-live-c.md','s','doc','2026-10-01','G票图谱活表字面块',?)",
            rusqlite::params![vec_to_blob(&[1.0f32, 0.0, 0.0])]).unwrap();
        c.execute("INSERT INTO kg_entities(name,type,desc,vector) VALUES('G票实体甲','E','',?)",
            rusqlite::params![vec_to_blob(&[1.0f32, 0.0, 0.0])]).unwrap();
    }

    /// 规范核心验收：快照缺失环境（临时 ST_HOME 无 parquet）graph_search 返回真实
    /// 命中（红=现状 503，绿=活表命中）——经 handler 全链（模型守卫→spawn_blocking→
    /// do_kg 两段式→do_search 活表）。
    #[tokio::test]
    async fn g_live_graph_search_hits_without_snapshot() {
        let e = g_fx("handler");
        g_seed(&e.dir);
        g_touch_gguf();
        g_qvec("G票图谱活表测试q", &[1.0, 0.0, 0.0]); // 阶段一：查询→实体（[1,0,0] 命中 G票实体甲）
        g_qvec("G票实体甲", &[0.0, 1.0, 0.0]);        // 阶段二：实体名→语料（[0,1,0] 对齐块 A）
        let r = crate::api_native::graph_search(
            axum::http::HeaderMap::new(), axum::http::Uri::default(),
            axum::Json(serde_json::json!({"query": "G票图谱活表测试q"}))).await;
        let st = r.status();
        let v: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(r.into_body(), usize::MAX).await.unwrap()).unwrap();
        assert_eq!(st, axum::http::StatusCode::OK, "快照缺失环境须活表命中，不得 503: {v}");
        let arr = match v.as_array() {
            Some(a) => a.clone(),
            None => panic!("graph_search 须返回结果数组: {v}"),
        };
        assert!(!arr.is_empty(), "活表有语料须返回真实命中（恒空=503 时代病灶）: {v}");
        assert_eq!(arr[0]["file"].as_str().unwrap_or(""), "g-live-a.md",
            "两段式：阶段二按实体名嵌入取支撑，对齐块 A 居首（C 与实体名正交）: {v}");
        assert!(arr[0]["score"].as_f64().unwrap_or(0.0) > 0.99, "对齐块余弦≈1: {v}");
    }

    /// do_search 活表直查锚（红=旧 parquet 路径在无快照环境降级空结果）+ 输出六字段
    /// 形状锚（file/text/type/date/section/score 与旧路径逐字段一致——MCP 契约面零漂移）
    #[test]
    fn g_do_search_live_table_hit_and_shape() {
        let e = g_fx("unit");
        g_seed(&e.dir);
        g_qvec("g单查甲q", &[0.0, 1.0, 0.0]);
        let out = do_search("g单查甲q", 2);
        assert_eq!(out.len(), 2, "活表两行须全量可见: {out:?}");
        assert_eq!(out[0]["file"].as_str().unwrap(), "g-live-a.md", "对齐块居首: {out:?}");
        assert!(out[0]["score"].as_f64().unwrap() > 0.99, "对齐块余弦≈1: {out:?}");
        assert!(out[1]["score"].as_f64().unwrap() < 0.01, "正交块 0 分居后: {out:?}");
        for k in ["file", "text", "type", "date", "section", "score"] {
            assert!(out[0].get(k).is_some(), "形状锚：{k} 不得缺席: {out:?}");
        }
        assert_eq!(out[0]["type"].as_str().unwrap(), "doc");
        assert_eq!(out[0]["date"].as_str().unwrap(), "2026-10-01");
    }

    /// B1 形状锚：do_hybrid chunk 命中带服务器权威出处 uri + rowid id——/api/search
    /// chunk 车道与 all 车道语料项同源此装配点（graph_search 支撑路 do_search 是独立
    /// 最小契约面，不在此处改面）。uri 形态 mem://source/{basename}，可被 parse_mem_uri
    /// → resolve_mem_object Source 分支解析；id=chunks.rowid（g_seed 显式 id=1 钉锚）。
    #[test]
    fn b1_do_hybrid_chunk_hit_has_uri_and_rowid_id() {
        let e = g_fx("b1uri");
        g_seed(&e.dir);
        resident_mark_reload(); // 本组首触 chunks 常驻索引：强制重灌防他测残留戳撞同形库
        g_qvec("g单查甲q", &[0.0, 1.0, 0.0]);
        let out = do_hybrid("g单查甲q", 2, None, None, false, false);
        assert!(!out.is_empty(), "向量路须命中种子块: {out:?}");
        assert_eq!(out[0]["file"].as_str().unwrap(), "g-live-a.md", "对齐块居首: {out:?}");
        assert_eq!(out[0]["id"], serde_json::json!(1), "id=chunks.rowid 整数: {out:?}");
        assert_eq!(out[0]["uri"], serde_json::json!("mem://source/g-live-a.md"),
            "uri=mem://source/文件basename（ASCII 名编码恒等）: {out:?}");
    }

    /// 覆写种子：夹具 chunks 表之外另建覆写表（旧夹具形态——表缺时批查降级空映射，
    /// 故本组测试自建）并插一行覆写；返回 (file, hash) 供断言复用
    fn b16_seed_override(file: &str, chunk_text: &str, otext: &str, rev: i64) -> (String, String) {
        let h = chunk_text_hash(chunk_text);
        let c = Connection::open(kernel_db()).unwrap();
        c.execute_batch(
            "CREATE TABLE IF NOT EXISTS chunk_overrides(
               id INTEGER PRIMARY KEY, file TEXT NOT NULL, section TEXT,
               text_hash TEXT NOT NULL, override_text TEXT NOT NULL,
               revision INTEGER NOT NULL DEFAULT 1, source TEXT,
               created_at TEXT, updated_at TEXT, UNIQUE(file, text_hash));").unwrap();
        c.execute(
            "INSERT INTO chunk_overrides(file,section,text_hash,override_text,revision,source) \
             VALUES(?,?,?,?,?, 'test')",
            rusqlite::params![file, "s", h, otext, rev]).unwrap();
        (file.to_string(), h)
    }

    /// 覆写核心测试：检索命中块带覆写 → text 换 override_text + overridden/override_revision
    /// 标记；原块 chunks.text 不动（覆写只进新表）
    #[test]
    fn b16_do_hybrid_applies_override_with_markers() {
        let e = g_fx("b16ovr");
        g_seed(&e.dir);
        let _ = b16_seed_override("g-live-a.md", "G票实体甲 的工单处理记录",
            "B16 覆写后的工单处理记录（人工修正）", 2);
        resident_mark_reload();
        g_qvec("g单查甲q", &[0.0, 1.0, 0.0]);
        let out = do_hybrid("g单查甲q", 2, None, None, false, false);
        assert!(!out.is_empty(), "向量路须命中种子块: {out:?}");
        assert_eq!(out[0]["file"].as_str().unwrap(), "g-live-a.md");
        assert_eq!(out[0]["text"], serde_json::json!("B16 覆写后的工单处理记录（人工修正）"),
            "覆写命中 → text 换 override_text: {out:?}");
        assert_eq!(out[0]["overridden"], serde_json::json!(true), "标记: {out:?}");
        assert_eq!(out[0]["override_revision"], serde_json::json!(2), "revision 透传: {out:?}");
        // 原块原封不动（禁 UPDATE chunks.text 安全约束测试）
        let raw: String = Connection::open(kernel_db()).unwrap().query_row(
            "SELECT text FROM chunks WHERE id=1", [], |r| r.get(0)).unwrap();
        assert_eq!(raw, "G票实体甲 的工单处理记录", "chunks.text 必须原封不动");
    }

    /// 覆写失活测试：覆写行 hash 与当前块文不匹配（文本已改）→ 不应用，检索回原文、无标记
    #[test]
    fn b16_override_hash_mismatch_stays_original() {
        let e = g_fx("b16miss");
        g_seed(&e.dir);
        b16_seed_override("g-live-a.md", "已被改掉的旧文本", "不该生效的覆写", 1);
        resident_mark_reload();
        g_qvec("g单查甲q", &[0.0, 1.0, 0.0]);
        let out = do_hybrid("g单查甲q", 2, None, None, false, false);
        assert!(!out.is_empty(), "命中照常: {out:?}");
        assert_eq!(out[0]["text"], serde_json::json!("G票实体甲 的工单处理记录"),
            "hash 不匹配 → 覆写失活，检索回原文: {out:?}");
        assert!(out[0].get("overridden").is_none(), "无覆写不得带标记: {out:?}");
    }

    /// 重灌哈希重挂测试：write_document 重灌后 rowid 变（id=1 → id=77），但同文 hash
    /// 不变 → 覆写自动挂回新块（无需 ingest 侧改动）
    #[test]
    fn b16_override_reattaches_after_reingest_same_text() {
        let e = g_fx("b16re");
        g_seed(&e.dir);
        b16_seed_override("g-live-a.md", "G票实体甲 的工单处理记录", "重灌后仍挂回的覆写", 1);
        // 模拟重灌：旧行删除、同文新 rowid 重插（ingest 链路行为的最小仿真）
        let c = Connection::open(kernel_db()).unwrap();
        c.execute("DELETE FROM chunks WHERE id=1", []).unwrap();
        c.execute("INSERT INTO chunks(id,file,section,type,date,text,vector) \
                   VALUES(77,'g-live-a.md','s','doc','2026-10-01','G票实体甲 的工单处理记录',?)",
            rusqlite::params![vec_to_blob(&[0.0f32, 1.0, 0.0])]).unwrap();
        drop(c);
        resident_mark_reload();
        g_qvec("g单查甲q", &[0.0, 1.0, 0.0]);
        let out = do_hybrid("g单查甲q", 2, None, None, false, false);
        assert!(!out.is_empty(), "重灌后命中照常: {out:?}");
        assert_eq!(out[0]["id"], serde_json::json!(77), "新 rowid: {out:?}");
        assert_eq!(out[0]["text"], serde_json::json!("重灌后仍挂回的覆写"),
            "同文 hash 不变 → 覆写自动挂回新块: {out:?}");
        assert_eq!(out[0]["override_revision"], serde_json::json!(1), "标记随行: {out:?}");
    }

    /// 两段式行为锚：阶段一 do_kg 实体语义命中（查询词不出现在任何语料正文，
    /// 纯语义向量命中）；阶段二 do_search 以实体名拼接为查询（非原查询）——块 A 居首。
    #[test]
    fn g_two_stage_entity_names_drive_corpus() {
        let e = g_fx("twostage");
        g_seed(&e.dir);
        g_qvec("G票两段式锚q", &[1.0, 0.0, 0.0]);
        g_qvec("G票实体甲", &[0.0, 1.0, 0.0]);
        let ents = do_kg("G票两段式锚q", 4);
        assert_eq!(ents[0]["entity"].as_str().unwrap(), "G票实体甲",
            "阶段一：查询语义命中实体（与语料字面无关）: {ents:?}");
        let names: Vec<String> = ents.iter()
            .map(|x| x["entity"].as_str().unwrap_or("").to_string()).collect();
        let out = do_search(&names.join(" "), 2);
        assert!(!out.is_empty(), "阶段二：实体名须取得语料支撑: {out:?}");
        assert_eq!(out[0]["file"].as_str().unwrap(), "g-live-a.md",
            "阶段二按实体名嵌入取支撑（块 C 与实体名正交不得反超）: {out:?}");
    }

    // ═══ C1-③ alias 查询侧扩展：do_hybrid_timed 装配留痕全链锚 ═══

    /// off 档（缺省）：命中行不带 alias_expand 字段（响应保持一致红线）。
    /// on 档：第一遍窗口块的 alias_tokens 供给查询面 → 金标块（alias-only 词面）
    /// 入窗且命中行带 alias_expand 留痕（two_hop/expanded 同类出处字段）。
    #[test]
    fn c1p3_do_hybrid_alias_expand_field_on_off() {
        let e = g_fx("c1p3");
        g_seed(&e.dir);
        g_touch_gguf();
        let c = Connection::open(kernel_db()).unwrap();
        // 供给块：正文含查询词面（第一遍窗口），alias_tokens=金标标识符（供给源，列原文）
        c.execute("INSERT INTO chunks(id,file,section,type,date,text,vector,alias_tokens) \
                   VALUES(11,'c1p3-worker.md','s','doc','2026-10-01','c1p3锚词 异步队列记录',?, 'C1p3GoldIdent9999')",
            rusqlite::params![vec_to_blob(&[1.0f32, 0.0, 0.0])]).unwrap();
        // 金标块：正文只含标识符（查询词面不可达——off 档零分）
        c.execute("INSERT INTO chunks(id,file,section,type,date,text,vector) \
                   VALUES(12,'c1p3-gold.md','s','doc','2026-10-01','C1p3GoldIdent9999 落地细节',?)",
            rusqlite::params![vec_to_blob(&[0.0f32, 0.0, 1.0])]).unwrap();
        drop(c);
        resident_mark_reload();
        let q = "异步队列记录";
        g_qvec(q, &[1.0f32, 0.0, 0.0]); // 向量道对齐供给块（确定性；金标正交）
        // off（缺省）：无 alias_expand 字段
        let (off, _) = do_hybrid_timed(q, 4, None, None, false, false, None);
        assert!(!off.is_empty(), "种子库须有命中");
        assert!(off.iter().all(|r| r.get("alias_expand").is_none()),
            "off 档响应不得带留痕字段: {:?}", off[0]);
        // on：金标标识符入查询面 → 金标块获分入窗 + 留痕
        let _g = RequestParamsGuard::arm(HybridParams { alias_query_expand: true, ..Default::default() });
        let (on, _) = do_hybrid_timed(q, 4, None, None, false, false, None);
        drop(_g);
        assert!(!on.is_empty(), "on 档须有命中");
        let marked: Vec<&serde_json::Value> = on.iter()
            .filter(|r| r.get("alias_expand").is_some()).collect();
        assert!(!marked.is_empty(), "on 档命中行须带 alias_expand 留痕: {on:?}");
        let toks: Vec<String> = serde_json::from_value(marked[0]["alias_expand"].clone()).unwrap();
        assert_eq!(toks, vec!["c1p3goldident9999".to_string()],
            "留痕=alias 词源 token（tokenize 小写口径）: {toks:?}");
        assert!(on.iter().any(|r| r["file"] == serde_json::json!("c1p3-gold.md")
                && r["score"].as_f64().unwrap_or(0.0) > 0.0),
            "金标块（alias-only 词面）须获正分入窗: {on:?}");
        drop(e);
    }

    /// 活表装载失败降级锚（/ 口径）：kernel.db 不可开 → 空结果不 panic
    /// （graph_search 自然诚实空响应；ST_KERNEL_DB 优先级高于 ST_HOME，指到不存在目录）
    #[test]
    fn g_do_search_kernel_open_failure_degrades_empty() {
        let e = g_fx("degrade");
        std::env::set_var("ST_KERNEL_DB",
            e.dir.join("nodir").join("kernel.db").to_str().unwrap());
        g_qvec("g降级锚q", &[1.0, 0.0, 0.0]);
        let out = do_search("g降级锚q", 3);
        assert!(out.is_empty(), "kernel.db 不可开须降级空结果（不 panic）: {out:?}");
    }

    // ═══ 实体道嵌入有界化行为锚 ═══
 // 故障排查 ：检索持 RESIDENT_FLAT
    // 守卫贯穿 do_hybrid_timed，实体道 qv_cache.get_or_insert_with 直调
    // embed_query_shared 无界等 EMBEDDER 锁=冻结复发路径。修复：改走
    // embed_query_bounded(3s)（向量道 / 同款），超时 None 降级跳过。

    /// 正常路径锚：qv_cache 命中（g_qvec 预置=hybrid 嵌入车道确定性成功）时实体道
    /// 与改前逐位一致——缓存向量复用（零二次嵌入、零等锁）、实体语义命中掺入
    /// entity 车道并把正文提及块顶到首位（对齐块 C 余弦 1.0 仍让位=entity 车道
    /// 真实参与 RRF 融合）。
    #[test]
    fn g1_fix_a_entity_lane_normal_path_uses_cached_qvec() {
        let e = g_fx("g1norm");
        g_seed(&e.dir);
        resident_mark_reload();
        g_qvec("G1正常路径锚q", &[1.0, 0.0, 0.0]); // 语义命中实体「G票实体甲」
        let (out, t) = do_hybrid_timed("G1正常路径锚q", 4, None, None, true, false, None);
        assert_eq!(out[0]["file"], serde_json::json!("g-live-a.md"),
            "entity 车道加权后正文提及块 A 须居首（块 C 与查询余弦 1.0 亦让位）: {out:?}");
        assert!(out[0]["lanes"].as_array().map_or(false,
                |l| l.iter().any(|x| x == "entity")),
            "块 A 须带 entity 车道（实体道照常掺入，与改前一致）: {:?}", out[0]);
        assert!(out[0]["breakdown"]["entity"].as_f64().unwrap_or(0.0) > 0.0,
            "entity 车道须有正贡献: {:?}", out[0]);
        assert!(t.entity_scan_ms > 0.0, "entity 车道扫描须留痕（entity_scan_ms）");
    }

    /// 核心锚：EMBEDDER 锁被楔住（10s，>嵌入车道 3s + 实体道重试 3s 两段窗口）时
    /// graph_lanes 开启的 hybrid 检索必须 ~6.2s 有界返回、无死锁无 panic——
    /// 旧实现实体道直调 embed_query_shared 会无界等锁到楔子放锁（~10.2s，本断言
    /// 必红）。断言四件套：①耗时 <8s；②bm25 道照常有正分结果且 lanes 纯 bm25
    /// （向量/实体道双双降级不掺入）；③实体道降级 warn 落盘（含「实体道」「3s」
    /// 监测锚词，对齐故障排查监测规则可 grep 性）；④t.embed_ms ≈ 两段 3s 窗口
    /// （实体道确实走了有界重试而非静默跳过）、entity_scan_ms=0。
    #[test]
    fn g1_fix_a_entity_lane_degrades_bounded_when_embedder_lock_wedged() {
        let e = g_fx("g1wedge");
        g_seed(&e.dir);
        // bm25 正分锚块：ASCII token 整词（tokenize_zh ≥4 保留），查询含同 token
        let c = Connection::open(kernel_db()).unwrap();
        c.execute("INSERT INTO chunks(id,file,section,type,date,text,vector) \
                   VALUES(9,'g1-wedge.md','s','doc','2026-10-01','g1wedge token anchor 工单记录',?)",
            rusqlite::params![vec_to_blob(&[0.0f32, 0.0, 1.0])]).unwrap();
        drop(c);
        resident_mark_reload();
        // 楔子线程：占住全局 EMBEDDER 锁 10s（放锁后自灭，不 join）。查询不预置
        // qvec 缓存——embed_query_shared 缓存命中不触锁，必须走锁路才构成楔住。
        // 先等楔子确实占到锁再开检索（否则嵌入车道线程可能抢先拿锁装载，楔不住）。
        let (wx, wrx) = std::sync::mpsc::channel();
        let wedge = std::thread::spawn(move || {
            let g = crate::obs::shared_embedder().lock().unwrap_or_else(|e| e.into_inner());
            let _ = wx.send(());
            std::thread::sleep(std::time::Duration::from_secs(10));
            drop(g);
        });
        wrx.recv_timeout(std::time::Duration::from_secs(5))
            .expect("楔子 5s 内未占到 EMBEDDER 锁（环境异常）");
        let q = "g1wedge G1楔子降级锚";
        let t0 = std::time::Instant::now();
        let (out, t) = do_hybrid_timed(q, 4, None, None, true, false, None);
        let elapsed = t0.elapsed().as_secs_f64();
        assert!(elapsed < 8.0, "楔住 EMBEDDER 时检索须 ~6.2s 有界返回（两段 3s 窗口），实测 {elapsed:.2}s；无界等锁=旧病灶复活");
        assert_eq!(out[0]["file"], serde_json::json!("g1-wedge.md"),
            "bm25 道照常：唯一 token 命中块居首: {out:?}");
        assert!(out[0]["rrf"].as_f64().unwrap_or(0.0) > 0.0, "bm25 正分: {:?}", out[0]);
        for o in &out {
            assert_eq!(o["lanes"], serde_json::json!(["bm25"]),
                "向量/实体道降级后 lanes 须纯 bm25（降级不掺分）: {o}");
        }
        assert!(t.embed_ms > 5500.0, "embed_ms 须≈两段 3s 窗口（实体道确实走了有界重试），实测 {}ms", t.embed_ms);
        assert_eq!(t.entity_scan_ms, 0.0, "实体道降级跳过=零扫描留痕");
        // 降级日志落盘锚（本线程 log_event → ST_HOME 下 kernel.log；冲刷后读）
        crate::log::log_flush_wait(5000);
        let log = std::fs::read_to_string(crate::log::log_path_override_get()).unwrap_or_default();
        assert!(log.contains("entity lane embed timed out after 3s"),
            "entity lane degraded warn must be logged:\n{log}");
        assert!(log.contains("embed lane timed out after 3s"),
            "hybrid embed lane degraded warn must also be logged:\n{log}");
        drop(wedge); // 仅消 unused 警告语义：线程自灭，绝不 join（join 会白等楔子满 10s）
    }

    // ═══ C1-① 二跳包装行为锚（复用本 mod 夹具：ST_HOME 隔离 + qvec 注入 + gguf 占位）═══

    /// 包装红线（回归硬线）：two_hop=Off 与 do_hybrid_timed 直调逐字节一致；
    /// Auto 在记忆镜像为空（g_seed 无 memories 表）时即使 top1 落在弱命中带也原样透传。
    #[test]
    fn two_hop_wrapper_off_and_no_mem_passthrough_identical() {
        let e = g_fx("twh_off");
        g_seed(&e.dir);
        resident_mark_reload();
        g_qvec("二跳透传锚q", &[0.0, 1.0, 0.0]);
        let (direct, t_direct) = do_hybrid_timed("二跳透传锚q", 3, None, None, false, false, None);
        assert!(!direct.is_empty(), "种子库须有命中");
        let (off, t_off) = do_hybrid_two_hop("二跳透传锚q", 3, None, None, false, false, None, TwoHopMode::Off);
        assert_eq!(serde_json::to_string(&direct).unwrap(), serde_json::to_string(&off).unwrap(),
            "Off 须逐字节透传");
        // 计时值不做等值断言（首调冷启动噪声，非行为面）；结构留痕即可
        let _ = (t_direct, t_off);
        // Auto：无 memories 表（load_mem_rows 降级空）→ cov=0 不触发 → 逐字节透传
        let (auto, _ta) = do_hybrid_two_hop("二跳透传锚q", 3, None, None, false, false, None, TwoHopMode::Auto);
        assert_eq!(serde_json::to_string(&direct).unwrap(), serde_json::to_string(&auto).unwrap(),
            "无记忆行走 Auto 须逐字节透传: {auto:?}");
        drop(e);
    }

    /// 包装主链（On 强制）：记忆 top1 标题=query 本体（cov=1.0）、正文含金标标识符
    /// TwpGoldIdent7777（原 query 词面不可达，唯二跳供给）→ 第二跳金标居首且带
    /// two_hop/expanded 留痕。金标居首稳定性：q2 向量经 g_qvec 预置对齐金标块（嵌入
    /// 缓存按串命中），避免空 gguf 退化向量走行序并列的不确定名次。
    #[test]
    fn two_hop_wrapper_on_reruns_and_marks() {
        let e = g_fx("twh_on");
        g_seed(&e.dir);
        g_touch_gguf();
        // 金标块：正文含标识符（tokenize_zh ASCII ≥4 整 token，与抽取词同口径可达）
        let c = Connection::open(kernel_db()).unwrap();
        c.execute("INSERT INTO chunks(id,file,section,type,date,text,vector) \
                   VALUES(5,'twp-gold.md','s','doc','2026-10-01','TwpGoldIdent7777 落地细节记录',?)",
            rusqlite::params![vec_to_blob(&[0.0f32, 0.0, 1.0])]).unwrap();
        // 记忆镜像（12 列 schema；vector 非空防 load_mem_rows row_ok 过滤丢行）：
        // 标题=query 本体 → 覆盖率 1.0；正文含金标标识符 → 规则抽取供给
        c.execute_batch(
            "CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
               importance REAL, labels TEXT, status TEXT, vector BLOB, origin TEXT,
               space_id TEXT, rev INTEGER, source_ref TEXT);").unwrap();
        c.execute("INSERT INTO memories(id,title,content,type,importance,labels,status,vector,space_id,rev) \
                   VALUES('mem_twp1','二跳包装主链锚问句','工单记录见 TwpGoldIdent7777','fact',0.5,'','active',?,'default',1)",
            rusqlite::params![vec_to_blob(&[0.5f32; 16])]).unwrap();
        drop(c);
        resident_mark_reload();
        let q = "二跳包装主链锚问句";
        g_qvec(q, &[0.0f32, 1.0, 0.0]); // 第一跳：对齐 g-live-a（噪声），金标正交
        g_qvec("二跳包装主链锚问句 TwpGoldIdent7777", &[0.0f32, 0.0, 1.0]); // 第二跳：金标居首
        let (out, t) = do_hybrid_two_hop(q, 3, None, None, false, false, None, TwoHopMode::On);
        assert!(!out.is_empty(), "二跳须有结果");
        assert_eq!(out[0]["file"], serde_json::json!("twp-gold.md"),
            "二跳金标须居首（第一跳该块词面不可达）: {out:?}");
        assert_eq!(out[0]["two_hop"], serde_json::json!(true), "留痕标记: {:?}", out[0]);
        let expanded: Vec<String> = serde_json::from_value(out[0]["expanded"].clone()).unwrap();
        assert!(expanded.contains(&"TwpGoldIdent7777".to_string()),
            "expanded 须含抽取标识符: {expanded:?}");
        assert!(t.embed_ms > 0.0, "两跳计时须合并留痕");
        drop(e);
    }

    /// Auto 双轴触发主链：top1 落在弱命中带（单车道 0.009836<0.013）+ 记忆标题覆盖
    /// 1.0 → 自动触发，行为与 On 主链一致（金标居首+留痕）——auto 是缺省生产路径。
    #[test]
    fn two_hop_wrapper_auto_triggers_on_weak_hit() {
        let e = g_fx("twh_auto");
        g_seed(&e.dir);
        g_touch_gguf();
        let c = Connection::open(kernel_db()).unwrap();
        // 金标块正文不含原 query 词面：第一跳 bm25 无正分 → 全零分稳定行序下金标块
        // （rowid 最大）bm25 垫底；top1 rrf=0.0066+0.0098=0.0164？——否：无 qvec 时向量
        // 车道空向量降级跳过，top1=纯 bm25 地板 0.009836<0.013=弱命中带（真实 B-ext 形态）
        c.execute("INSERT INTO chunks(id,file,section,type,date,text,vector) \
                   VALUES(6,'twp-auto-gold.md','s','doc','2026-10-01','TwpAutoGoldIdent8888 落地细节',?)",
            rusqlite::params![vec_to_blob(&[0.0f32, 0.0, 1.0])]).unwrap();
        c.execute_batch(
            "CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
               importance REAL, labels TEXT, status TEXT, vector BLOB, origin TEXT,
               space_id TEXT, rev INTEGER, source_ref TEXT);").unwrap();
        c.execute("INSERT INTO memories(id,title,content,type,importance,labels,status,vector,space_id,rev) \
                   VALUES('mem_twp2','二跳自动触发弱命中锚','工单记录见 TwpAutoGoldIdent8888','fact',0.5,'','active',?,'default',1)",
            rusqlite::params![vec_to_blob(&[0.5f32; 16])]).unwrap();
        drop(c);
        resident_mark_reload();
        let q = "二跳自动触发弱命中锚";
        // 原查询不预置 qvec：嵌入走空 gguf 降级=向量道跳过，top1 恒单车道地板（弱命中）
        g_qvec("二跳自动触发弱命中锚 TwpAutoGoldIdent8888", &[0.0f32, 0.0, 1.0]);
        let (out, _t) = do_hybrid_two_hop(q, 3, None, None, false, false, None, TwoHopMode::Auto);
        assert!(!out.is_empty(), "二跳须有结果: {out:?}");
        assert_eq!(out[0]["file"], serde_json::json!("twp-auto-gold.md"),
            "auto 弱命中须二跳拉回金标居首: {out:?}");
        assert_eq!(out[0]["two_hop"], serde_json::json!(true), "auto 亦留痕: {:?}", out[0]);
        drop(e);
    }

    #[test]
    fn tokenize_zh_strips_punctuation_and_preserves_identifiers() {
        let toks = tokenize_zh("12月9日关于「demo-project hotel_supply_rate_config ★·」---- 1001445？");
        assert!(!toks.iter().any(|t| matches!(t.as_str(), "「" | "」" | "？" | "★" | "·" | "----")));
        assert!(toks.contains(&"demo-project".to_string()));
        assert!(toks.contains(&"hotel_supply_rate_config".to_string()));
        assert!(toks.contains(&"1001445".to_string()));
    }

    #[test]
    fn tokenize_field_bag_splits_hyphenated_filename_segments() {
        let toks = tokenize_field_bag("2026-12-13-codereview-review-dev-abc123def4.md", "dev 分支代码评审");
        for expected in ["2026-12-13", "codereview", "review", "abc123def4"] {
            assert!(toks.contains(&expected.to_string()), "missing {expected} in {toks:?}");
        }
        let mut uniq = std::collections::HashSet::new();
        for t in &toks {
            assert!(uniq.insert(t.clone()), "duplicate token {t} in {toks:?}");
        }
    }

    #[test]
    fn bm25_query_tokens_filters_stopwords_with_fallback() {
        let toks = bm25_query_tokens("关于「hotel_supply_rate_config」的review记录要点是什么？");
        assert!(!toks.iter().any(|t| matches!(t.as_str(), "关于" | "的" | "是" | "什么")));
        assert!(toks.contains(&"hotel_supply_rate_config".to_string()));
        let only_stop = bm25_query_tokens("关于的是什么");
        assert!(!only_stop.is_empty(), "stopword-only query should fall back to raw tokens");
    }

    #[test]
    fn bm25_query_tokens_filters_english_stopwords_and_preserves_identifiers() {
        let toks = bm25_query_tokens(
            "What does FlatIndex do with Cargo.toml and hotel_supply between your nodes?",
        );
        for stop in ["what", "does", "with", "and", "between", "your"] {
            assert!(!toks.iter().any(|t| t == stop), "stopword {stop} should be stripped: {toks:?}");
        }
        for ident in ["flatindex", "cargo.toml", "hotel_supply", "nodes"] {
            assert!(toks.contains(&ident.to_string()), "missing identifier {ident} in {toks:?}");
        }
        let only_en_stop = bm25_query_tokens("What could have been there for your");
        assert!(!only_en_stop.is_empty(), "English stopword-only query should fall back to raw tokens");
        assert!(only_en_stop.contains(&"what".to_string()));
    }

    #[test]
    fn hybrid_subset_scan_rescues_subset_chunk_buried_by_global_duplicates() {
        let mut rows = Vec::new();
        for i in 1..=25i64 {
            rows.push(ChunkRow {
                id: i,
                file: format!("2026-12-06-codereview-review-dev-{i:04}.md"),
                section: "review".into(),
                ctype: "doc".into(),
                date: "2026-12-06".into(),
                text: "VendorAlpha 异步报价开关调整与超时排查".into(),
                vector: vec![1.0, 0.0],
                vector_i8: None,
                alias: String::new(),
            });
        }
        rows.push(ChunkRow {
            id: 99,
            file: "2026-12-05-codereview-review-dev-target.md".into(),
            section: "review".into(),
            ctype: "doc".into(),
            date: "2026-12-05".into(),
            text: "VendorAlpha 报价缓存回溯".into(),
            vector: vec![1.0, 0.0],
            vector_i8: None,
            alias: String::new(),
        });
        let mut ix = FlatIndex::empty(Connection::open_in_memory().unwrap());
        ix.rows = rows;
        ix.build_tokens();
        let hp = HybridParams::default();
        let qv = [1.0f32, 0.0f32];
        let in_win = vec![25usize];
        let hits = ix.hybrid_subset_scan("VendorAlpha", Some(&qv), None, &in_win, 10, &hp);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].0, 99, "in-window target chunk must be returned at rank #1");
    }

    #[test]
    fn tokenize_zh_preserves_dotted_versions_ips_and_filenames() {
        let toks = tokenize_zh("v0.6.54 and 192.0.2.10 with range 0.61-0.65, Cargo.toml, ExampleServiceImpl.java done.");
        for expected in [
            "v0.6.54",
            "192.0.2.10",
            "0.61-0.65",
            "cargo.toml",
            "cargo",
            "toml",
            "exampleserviceimpl.java",
            "exampleserviceimpl",
            "java",
            "done",
        ] {
            assert!(toks.contains(&expected.to_string()), "missing {expected} in {toks:?}");
        }
        assert!(!toks.contains(&"done.".to_string()), "trailing period must not be glued: {toks:?}");
    }

    #[test]
    fn l1_provenance_candidates_matches_titles_and_respects_space() {
        let mconn = Connection::open_in_memory().unwrap();
        mconn
            .execute_batch(
                "CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT, \
                 status TEXT, source_ref TEXT, space_id TEXT);",
            )
            .unwrap();
        mconn
            .execute(
                "INSERT INTO memories VALUES('m1','★ 缓存层失效策略复盘','关键结论：双写改异步失效','active','lib-distill:2026-12-01-cache-review.md','default')",
                [],
            )
            .unwrap();
        mconn
            .execute(
                "INSERT INTO memories VALUES('m2','· 缓存层失效策略复盘','异空间内容','active','lib-distill:2026-12-02-other-space.md','sp_other')",
                [],
            )
            .unwrap();
        mconn
            .execute(
                "INSERT INTO memories VALUES('m3','★ 缓存层失效策略复盘','已归档','archived','lib-distill:2026-12-03-archived.md','default')",
                [],
            )
            .unwrap();
        mconn
            .execute(
                "INSERT INTO memories VALUES('m4','· 缓存层失效策略复盘','外链跳过','active','https://example.invalid/doc','default')",
                [],
            )
            .unwrap();
        mconn
            .execute(
                "INSERT INTO memories VALUES('m5','★ 缓存层失效策略说明','部分重叠低于0.85','active','lib-distill:2026-12-04-partial.md','default')",
                [],
            )
            .unwrap();

        let def_hits = l1_provenance_candidates(&mconn, "关于「缓存层失效策略复盘」的结论是什么？", Some("default"));
        assert_eq!(def_hits.len(), 1, "{def_hits:?}");
        assert_eq!(def_hits[0].source_file, "2026-12-01-cache-review.md");

        let other_hits = l1_provenance_candidates(&mconn, "关于「缓存层失效策略复盘」的结论是什么？", Some("sp_other"));
        assert_eq!(other_hits.len(), 1, "{other_hits:?}");
        assert_eq!(other_hits[0].source_file, "2026-12-02-other-space.md");

        let all_hits = l1_provenance_candidates(&mconn, "关于「缓存层失效策略复盘」的结论是什么？", None);
        assert_eq!(all_hits.len(), 2, "{all_hits:?}");
        assert_eq!(all_hits[0].source_file, "2026-12-01-cache-review.md");
        assert_eq!(all_hits[1].source_file, "2026-12-02-other-space.md");
    }

    #[test]
    fn two_hop_merge_preserves_hop1_top_hit() {
        let hop1 = vec![
            serde_json::json!({"id": 10, "file": "hop1-gold.md"}),
            serde_json::json!({"id": 11, "file": "hop1-second.md"}),
        ];
        let out2 = vec![
            serde_json::json!({"id": 20, "file": "hop2-top.md", "two_hop": true}),
            serde_json::json!({"id": 21, "file": "hop2-second.md", "two_hop": true}),
            serde_json::json!({"id": 22, "file": "hop2-third.md", "two_hop": true}),
        ];
        let merged = two_hop_merge_hits(out2, &hop1, 3);
        assert_eq!(merged.len(), 3);
        assert_eq!(merged[0]["id"], serde_json::json!(20), "out2[0] must remain at rank #1");
        assert!(
            merged.iter().any(|r| r["id"] == serde_json::json!(10)),
            "hop1 #1 must be preserved in merged top_n: {merged:?}"
        );
        assert!(
            merged.iter().any(|r| r["id"] == serde_json::json!(11)),
            "hop1 #2 must be preserved in merged top_n: {merged:?}"
        );
    }
}
