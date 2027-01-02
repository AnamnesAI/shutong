// ═══ 结构重构 自 kernel 单体按横幅分区搬移（保持原有行为）═══
// 模块：kg
// 去 `use crate:*;` 过渡 glob，显式导入真实引用项（依赖：根/conn/obs/
// rules_api/agent/llm/util 七处）；自 serve 搬入 ontology 家族三个路由
// 处理器（/api/ontology*），axum:Json 导入随之恢复
use crate::Connection;
use crate::agent::wiki_read;
use crate::conn::{data_file, kernel_db};
use crate::conn::unique_tmp_name;
use crate::local_llm;
use crate::obs::head_chars;
use crate::util::fnv1a64;
use crate::rules_api::mem_uri_encode;
use crate::llm::record_rust_llm_usage;
use crate::llm::{llm_cfg, llm_is_anthropic};
use crate::util::{qr_noise, row_ok};
use crate::queue::{asof_instant, still_valid_at, kg_invalidate};
// graph 族迁出补 use——共享辅助留原模块，域内显式引用
use crate::auth::{insight_cache, insight_cache_key, insight_cache_lookup, insight_cache_store};
use crate::llm::{llm_chat, extract_json};
use crate::log::log_event;
// （审计 同族收口）：kernel.db 打开失败降级 JSON 的统一取连 helper 复用
use crate::api_kg::kconn_or_err;
use crate::auth::identity_principal_of;
use crate::queue::kg_conn;
use crate::rules_api::{graph_bridges, graph_shortest_path, subgraph_pagerank};
use crate::util::mem_db;
use axum::Json;


// ════ V7-3c：实体共现（旧版实现 直译）+ 社区（规则版标签传播）+ wiki + 云 LLM extraction ════

pub(crate) const DOMAIN_WORDS: &[&str] = &[
    "webhook", "状态机", "熔断", "并发控制", "统计口径", "schema对齐",
    "租户隔离", "缓存时序", "防重", "限流", "慢SQL", "守卫", "配置漂移", "一致性校验",
    "消息推送", "幂等",
];
// 编程泛型词过滤（P2.4：Impl/Bean/Service 等无业务语义）
pub(crate) const STOP_ALL: &[&str] = &[
    "OpenClaw", "ZCode", "RAGFlow", "LightRAG", "LanceDB",
    "Impl", "Bean", "Service", "Controller", "Mapper", "Entity", "DTO",
    "VO", "BO", "PO", "Util", "Utils", "Config", "Factory", "Handler",
    "Builder", "Adapter", "Proxy", "Wrapper", "Client", "Server",
    "Manager", "Helper", "Base", "Abstract", "Test", "Tests", "Enum",
    "Constants", "Exception", "Listener", "Filter", "Interceptor",
    "Repository", "Dao", "Api", "Common", "Core", "Model", "Param",
];

pub(crate) fn domain_words() -> Vec<String> {
    // 基础词表 + config.json ontology_extra_words（设置页可视化维护）。
    // mtime 缓存：kg_rebuild 逐 chunk 调用，避免每行重读+重解析 config.json；
    // 设置页改词表会改写文件 mtime，缓存自动失效。
    use std::sync::Mutex;
    static CACHE: std::sync::LazyLock<Mutex<(Option<std::time::SystemTime>, Vec<String>)>> =
        std::sync::LazyLock::new(|| Mutex::new((None, Vec::new())));
    let cfg = data_file("config.json");
    let mtime = std::fs::metadata(&cfg).and_then(|m| m.modified()).ok();
    let mut guard = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let (Some(cur), Some(cached)) = (mtime, guard.0) {
        if cur == cached { return guard.1.clone(); }
    }
    let mut w: Vec<String> = DOMAIN_WORDS.iter().map(|s| s.to_string()).collect();
    if let Ok(txt) = std::fs::read_to_string(&cfg) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&txt) {
            if let Some(arr) = v["ontology_extra_words"].as_array() {
                for x in arr {
                    if let Some(s) = x.as_str() {
                        if !s.is_empty() { w.push(s.to_string()); }
                    }
                }
            }
        }
    }
    *guard = (mtime, w.clone());
    w
}

/// 旧实现直译。关键语义：源正则是重复捕获组，findall 只取
/// **最后一轮**（SyncStateMachine→Machine、V7Test→Test）；这里整 token 匹配后
/// 取最后一个大写字母起的一段（实测 ['Machine','Service','Test']）。
pub(crate) fn extract_entities(text: &str) -> Vec<String> {
    use std::collections::BTreeSet;
    use std::sync::LazyLock;
    static RE_MOD: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"\b[a-z][a-z0-9]+-(?:svc|api|worker|consumer|server|client|gateway|job|sync)\b")
            .unwrap()
    });
    static RE_CLS: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"\b[A-Z][a-z0-9]+(?:[A-Z][a-z0-9]+){1,}\b").unwrap());
    static RE_SHA: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"\b[0-9a-f]{7,8}\b").unwrap());
    static RE_TKT: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"【(\d{6,8})】").unwrap());
    let mut found: BTreeSet<String> = BTreeSet::new();
    for c in RE_MOD.captures_iter(text) {
        found.insert(c[0].to_string());
    }
    for c in RE_CLS.captures_iter(text) {
        let tok = c.get(0).unwrap().as_str();
        // group(1) 等价段：最后一个非首位置的大写字母起
        let mut last_up: Option<usize> = None;
        for (i, ch) in tok.char_indices().skip(1) {
            if ch.is_ascii_uppercase() { last_up = Some(i); }
        }
        let seg = match last_up {
            Some(i) => &tok[i..],
            None => continue, // 单段不满足 {2,}，正则也不会匹配，防御
        };
        if STOP_ALL.contains(&seg) || seg.chars().count() >= 40 { continue; }
        found.insert(seg.to_string());
    }
    // SHA：旧实现尾缀 (?![0-9a-f]) 与 \b 冗余（hex 均为词字符），去掉后语义一致
    for c in RE_SHA.captures_iter(text) {
        found.insert(c[0].to_string());
    }
    for c in RE_TKT.captures_iter(text) {
        found.insert(format!("工单{}", &c[1]));
    }
    for w in domain_words() {
        if text.contains(&w) { found.insert(w); }
    }
    found.into_iter().collect()
}

/// 日期形态实体名判定。
/// 三类拒绝：①YYYY-MM-DD ②YYYYMMDD（两类均须为合法日历日期——月 01-12 日 01-31
/// 用 chrono NaiveDate 观测表明而非正则硬判，非法组合如 20261332 不误伤，按裸数字放行）
/// ③纯四位年份。**只拒日期**：纯 hex（git SHA a1b2c3d/哈希前缀 0011aabb）与裸数字
/// （工单 1000001、ID 4000000001）有检索锚点价值，明确放行不禁。
/// 存量不清理（分布报告面 entities_machine_name_report 只读盘点，显式确认）。
pub(crate) fn entity_name_is_date(name: &str) -> bool {
    let b = name.as_bytes();
    // YYYY-MM-DD：形状（10 位、4/7 位连字符、余位全数字）对上后才验日历
    if b.len() == 10 && b[4] == b'-' && b[7] == b'-'
        && b.iter().enumerate().all(|(i, c)| i == 4 || i == 7 || c.is_ascii_digit()) {
        return chrono::NaiveDate::parse_from_str(name, "%Y-%m-%d").is_ok();
    }
    // YYYYMMDD：形状满足后仍须合法日历（20261332 → 月 13 非法 → 不判日期）
    if b.len() == 8 && b.iter().all(|c| c.is_ascii_digit()) {
        return chrono::NaiveDate::parse_from_str(name, "%Y%m%d").is_ok();
    }
    // 纯四位年份（0000-9999 均按年份样式拒）
    b.len() == 4 && b.iter().all(|c| c.is_ascii_digit())
}

/// 机器名分布报告分类（只读运维面）：date（entity_name_is_date 三类日期形态）/
/// hex（纯 hex ≥6，与 entity_label_readable 同口径）/digits（其余裸数字）。
/// 空串返回不可分类（不进任何机器名类）。判定顺序 date→digits→hex：8 位日期是
/// 纯数字的子集（先分走）；纯 hex 含字母不入纯数字。
pub(crate) fn machine_name_class(name: &str) -> &'static str {
    if name.is_empty() { return ""; }
    if entity_name_is_date(name) { return "date"; }
    let b = name.as_bytes();
    if b.iter().all(|c| c.is_ascii_digit()) { return "digits"; }
    if name.len() >= 6 && b.iter().all(|c| c.is_ascii_hexdigit()) { return "hex"; }
    ""
}

/// 只读统计机器生成的实体名称，不自动归档。
pub(crate) fn entities_machine_name_report() -> serde_json::Value {
    let Ok(conn) = kconn_or_err() else {
        return serde_json::json!({"error": "kernel.db 不可用"});
    };
    entities_machine_name_report_in(&conn)
}

/// entities_machine_name_report 的连接入参版（免 ST_HOME/ST_KERNEL_DB 环境竞态，可测）
pub(crate) fn entities_machine_name_report_in(conn: &Connection) -> serde_json::Value {
    let rows: Vec<(String, i64)> = match conn.prepare("SELECT name, COALESCE(count,0) FROM entities") {
        Err(e) => return serde_json::json!({"error": format!("entities 不可读: {e}")}),
        Ok(mut st) => match st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))) {
            Err(e) => return serde_json::json!({"error": format!("entities 扫描失败: {e}")}),
            Ok(it) => it.flatten().collect(),
        },
    };
    // 只归集机器名三类（date/hex/digits），可读名不入报告
    let mut classes: std::collections::HashMap<&'static str, Vec<(String, i64)>> =
        std::collections::HashMap::new();
    let total = rows.len();
    for (name, cnt) in rows {
        match machine_name_class(&name) {
            "" => {}
            cls => classes.entry(cls).or_default().push((name, cnt)),
        }
    }
    let class_json = |items: &Vec<(String, i64)>| {
        let mut sorted = items.clone();
        sorted.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        let mentions: i64 = items.iter().map(|(_, c)| c).sum();
        serde_json::json!({
            "entities": items.len(),
            "mentions": mentions,
            "top10": sorted.iter().take(10)
                .map(|(n, c)| serde_json::json!({"name": n, "count": c}))
                .collect::<Vec<_>>(),
        })
    };
    serde_json::json!({
        "total": total,
        "machine": classes.values().map(|v| v.len()).sum::<usize>(),
        "date": class_json(classes.get("date").unwrap_or(&vec![])),
        "hex": class_json(classes.get("hex").unwrap_or(&vec![])),
        "digits": class_json(classes.get("digits").unwrap_or(&vec![])),
    })
}

/// M14/：space 集合序列化——字典序逗号连接。单空间退化为原值（与既有
/// default 行同形，查询侧等值/成员判定兼容）；空间 id 由 spaces_create_api 铸造
/// （sp_+uuid 前 8 位 / default / pub），不含逗号，定界无歧义。
fn spaces_csv(s: Option<&std::collections::BTreeSet<String>>) -> String {
    let joined = s.map(|set| set.iter().map(|x| x.as_str())
        .collect::<Vec<_>>().join(",")).unwrap_or_default();
    if joined.is_empty() { "default".into() } else { joined }
}

/// 从 L0 chunks 全量重建实体表与共现边（幂等）。pairs 取 count 前 20000，
/// 返回值 pairs=截断后实际落库数（与 SELECT COUNT(*) FROM cooccur 对得上；
/// 消费方 CLI stdout/refresh 结果/队列任务结果均为展示口径——L17 修前返回
/// 截断前总数，>20000 时与表内容不符）。
/// M14/：space_id 传播兑现 conn.rs 尾项「随 chunks 重建保持空间归属」——
/// entity/edge 归属 = 出现它的 chunk 的 space 集合；派生表为单列（conn.rs 迁移
/// 定形 space_id TEXT NOT NULL DEFAULT 'default'），集合按字典序逗号序列化，
/// 查询侧 graph_nodes_edges 以定界子串判成员（非整列等值）。
pub(crate) fn entities_rebuild() -> serde_json::Value {
    // （ 同族）：kernel.db 打不开降级错误 JSON（队列任务/CLI/摄取调用面，
    // 原 expect panic 杀任务线程）；键形态保持 entities/pairs 展示口径不缺位
    let Ok(mut conn) = kconn_or_err() else {
        return serde_json::json!({"entities": 0, "pairs": 0, "error": "kernel.db 不可用"});
    };
    entities_rebuild_in(&mut conn)
}

/// entities_rebuild 的连接入参版（同 kg_merge_entities_into_kernel 惯例：
/// 免 ST_HOME/ST_KERNEL_DB 环境竞态，可测）。
pub(crate) fn entities_rebuild_in(conn: &mut Connection) -> serde_json::Value {
    // （兼容行为收口）：体内 execute_batch/prepare/query/commit unwrap 族降级——
    // chunks 表缺/busy 超时原 panic 杀调用线程（队列任务/CLI/摄取调用面），现统一
    // 降级 {"entities":0,"pairs":0,"error"} + log_event warn（ Connection:open
    // 五处同范式；错误形状与 entities_rebuild 开库失败口径一致）
    match entities_rebuild_core(conn) {
        Ok(v) => v,
        Err(e) => {
            log_event("warn", "kg", &format!("entities_rebuild 降级: {e}"));
            serde_json::json!({"entities": 0, "pairs": 0, "error": e})
        }
    }
}

/// entities_rebuild_in 的降级核心（原函数体逐句平移，unwrap 全数转 map_err）
fn entities_rebuild_core(conn: &mut Connection) -> Result<serde_json::Value, String> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS entities(name TEXT PRIMARY KEY, count INTEGER);
         CREATE TABLE IF NOT EXISTS cooccur(a TEXT, b TEXT, n INTEGER, PRIMARY KEY(a,b));",
    ).map_err(|e| format!("派生表建立失败: {e}"))?;
    // M14：派生表 space_id 幂等补列（conn.rs 尾项迁移同式——覆盖本函数自建
    // 新表与旧库/测试夹具 2 列存量表两种形态）
    for t in ["entities", "cooccur"] {
        let has: i64 = conn.query_row(
            &format!("SELECT COUNT(*) FROM pragma_table_info('{t}') WHERE name='space_id'"),
            [], |r| r.get(0)).unwrap_or(0);
        if has == 0 {
            conn.execute_batch(&format!(
                "ALTER TABLE {t} ADD COLUMN space_id TEXT NOT NULL DEFAULT 'default';"))
                .map_err(|e| format!("space_id 补列失败（{t}）: {e}"))?;
        }
    }
    // chunks.space_id 由 conn.rs v5 迁移保障；旁路自举库可能缺列——缺列时整库按
    // 'default' 读（只读降级，kg.rs 侧不替 conn.rs 做建表迁移）
    let has_cspace: i64 = conn.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('chunks') WHERE name='space_id'",
        [], |r| r.get(0)).unwrap_or(0);
    let rows_sql = if has_cspace > 0 {
        "SELECT text, section, COALESCE(space_id,'default') FROM chunks"
    } else {
        "SELECT text, section, 'default' FROM chunks"
    };
    // chunks 表缺失（fresh 库未建表/异形库）在此降级（原 prepare.unwrap panic）
    let rows: Vec<(String, String, String)> = conn.prepare(rows_sql)
        .map_err(|e| format!("chunks 不可读: {e}"))?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .map_err(|e| format!("chunks 扫描失败: {e}"))?
        .filter_map(row_ok).collect();
    let mut ent_count: std::collections::HashMap<String, i64> = std::collections::HashMap::new();
    let mut ent_spaces: std::collections::HashMap<String, std::collections::BTreeSet<String>> =
        std::collections::HashMap::new();
    let mut pair_count: std::collections::HashMap<(String, String), i64> = std::collections::HashMap::new();
    let mut pair_spaces: std::collections::HashMap<(String, String), std::collections::BTreeSet<String>> =
        std::collections::HashMap::new();
    // 写侧归一接缝——抽取后经 entity_canon 映射归一再计数。
    // 词典为唯一事实源：表缺/空 → canon_apply 透传 → 与零归一
    // 行为逐位一致（旧库/测试夹具零漂移）；映射后经 BTreeSet 重组 = chunk 级提及
    // 去重先于计数（工单对 379+380 双计在合并后不虚翻倍，）+ 恢复字典序
    // （extract_entities 本就 BTreeSet 序，pair 键序不变）。
    let canon = crate::canon::canon_map_load(conn);
    for (text, section, space) in &rows {
        let ents: std::collections::BTreeSet<String> =
            extract_entities(&format!("{text} {section}")).into_iter()
                .map(|e| crate::canon::canon_apply(&canon, &e))
                // 日期形态准入拒绝：canon 归一后
                // 仍为日期才拒——「20261013→10月13日收口」类词典映射先行生效。
                // 拦面说明：本函数是唯一**从内容注册新实体**的生产写点（ingest 联动/
                // queue entities_rebuild/CLI entities/adjudicate merge 后入队全汇于此），
                // 在此拦=新名登记路径全覆盖。三个辅助写面不注册新名故不拦：
                // governance merge/restore（仅操作已存在名，人工以存量日期名为目标
                // 可复活日期行，与「存量不清理」口径一致）、entities_delete（只删）、
                // kg_merge_entities_into_kernel v8 存量迁移（搬运不铸新）。未来按
                // 「单写点」假设加守卫时勿漏 governance 面。
                .filter(|e| !entity_name_is_date(e))
                .collect();
        let ents: Vec<String> = ents.into_iter().collect();
        for e in &ents {
            *ent_count.entry(e.clone()).or_insert(0) += 1;
            ent_spaces.entry(e.clone()).or_default().insert(space.clone());
        }
        for i in 0..ents.len() {
            for j in i + 1..ents.len() {
                let pair = (ents[i].clone(), ents[j].clone());
                *pair_count.entry(pair.clone()).or_insert(0) += 1;
                pair_spaces.entry(pair).or_default().insert(space.clone());
            }
        }
    }
    let tx = conn.transaction().map_err(|e| format!("事务开启失败: {e}"))?;
    tx.execute("DELETE FROM entities", []).map_err(|e| format!("entities 清空失败: {e}"))?;
    tx.execute("DELETE FROM cooccur", []).map_err(|e| format!("cooccur 清空失败: {e}"))?;
    for (e, n) in &ent_count {
        tx.execute("INSERT OR REPLACE INTO entities(name,count,space_id) VALUES(?,?,?)",
            rusqlite::params![e, n, spaces_csv(ent_spaces.get(e))])
            .map_err(|e| format!("entities 写入失败: {e}"))?;
    }
    let mut pairs: Vec<(&(String, String), &i64)> = pair_count.iter().collect();
    // 旧实现按 count 降序（并列为插入序）；Rust 并列按名字序，20000 边界并列差异可忽略
    pairs.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
    pairs.truncate(20000);
    let pairs_kept = pairs.len(); // L17：截断后落库数
    for ((a, b), n) in pairs {
        tx.execute("INSERT OR REPLACE INTO cooccur(a,b,n,space_id) VALUES(?,?,?,?)",
            rusqlite::params![a, b, n, spaces_csv(pair_spaces.get(&(a.clone(), b.clone())))])
            .map_err(|e| format!("cooccur 写入失败: {e}"))?;
    }
    tx.commit().map_err(|e| format!("事务提交失败: {e}"))?;
    Ok(serde_json::json!({"entities": ent_count.len(), "pairs": pairs_kept}))
}

/// related（P1-1 语义）：kg 类型化关系优先（type 非空在前、weight 降序），共现补位
pub(crate) fn related_entities(conn: &Connection, entity: &str, top_n: usize) -> Vec<serde_json::Value> {
    // （N1 遗留次要项收口）：入参兼容层——variant 名先经词典映射到 canonical 再查询
    //（词典缺/空 → canon_apply 透传 → 与旧行为逐位一致）。kg_relations 端点存原名
    //（真相源口径），变体映射后其自身关系边会丢——双名并查（canonical+原 variant）
    // 兜住两侧，口径与 N1 装载层展开一致。
    let canon_map = crate::canon::canon_map_load(conn);
    let canonical = crate::canon::canon_apply(&canon_map, entity);
    let (original, is_variant) = (entity, canonical != entity);
    let entity: &str = &canonical;
    // 双名并查参数：映射发生时 ?2=原 variant（否则 ?2=?1 无害重复）
    let rel_other: &str = if is_variant { original } else { entity };
    let known = conn.query_row("SELECT count FROM entities WHERE name=?", [entity], |r| {
        r.get::<_, i64>(0)
    }).ok().or_else(|| {
        conn.query_row("SELECT 1 FROM kg_entities WHERE name=?", [entity], |_| Ok(0)).inspect_err(qr_noise).ok()
    });
    if known.is_none() { return vec![]; }
    let mut out: Vec<serde_json::Value> = vec![];
    // （兼容行为收口）：kg_relations/cooccur 表缺或 busy 原直接 panic（调用面
    // entity_detail/graph_tool_exec 均为 API 读路径）——车道级独立守卫降级跳过 +
    // log_event warn，单车道失败不拖垮另一车道
    match conn.prepare(
        "SELECT a,b,type,source FROM kg_relations WHERE a=?1 OR b=?1 OR a=?2 OR b=?2 \
         ORDER BY (type='') ASC, weight DESC LIMIT ?") {
        Ok(mut stmt) => match stmt.query_map(rusqlite::params![entity, rel_other, top_n as i64], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?,
                r.get::<_, String>(2)?, r.get::<_, String>(3)?))
        }) {
            Ok(it) => { for r in it.flatten() {
                let other = if r.0 == entity || r.0 == rel_other { r.1 } else { r.0 };
                out.push(serde_json::json!({"entity": other, "relation": r.2, "source": r.3}));
            } }
            Err(e) => log_event("warn", "kg", &format!("related_entities 关系查询失败: {e}")),
        },
        Err(e) => log_event("warn", "kg", &format!("related_entities kg_relations 不可读: {e}")),
    }
    if out.len() < top_n {
        let mut have: std::collections::HashSet<String> = out.iter()
            .map(|o| o["entity"].as_str().unwrap_or("").to_string()).collect();
        have.insert(entity.to_string());
        have.insert(rel_other.to_string());
        match conn.prepare(
            "SELECT a,b,n FROM cooccur WHERE a=?1 OR b=?1 OR a=?2 OR b=?2 ORDER BY n DESC LIMIT ?") {
            Ok(mut stmt) => match stmt.query_map(rusqlite::params![entity, rel_other, (top_n * 2) as i64], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?))
            }) {
                Ok(it) => { for r in it.flatten() {
                    let other = if r.0 == entity || r.0 == rel_other { r.1 } else { r.0 };
                    if have.insert(other.clone()) {
                        out.push(serde_json::json!({"entity": other, "cooccur": r.2}));
                        if out.len() >= top_n { break; }
                    }
                } }
                Err(e) => log_event("warn", "kg", &format!("related_entities 共现查询失败: {e}")),
            },
            Err(e) => log_event("warn", "kg", &format!("related_entities cooccur 不可读: {e}")),
        }
    }
    out
}

/// M4-：产物追加核心——同 id 追加版本、新 id 建 v1；source_refs 存 JSON
pub(crate) fn artifact_append(conn: &Connection, id: &str, title: &str, kind: &str,
                   content_md: &str, source_refs: &serde_json::Value) -> Result<i64, String> {
    if id.trim().is_empty() || title.trim().is_empty() {
        return Err("id/title 必填".into());
    }
    let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    conn.execute_batch("BEGIN IMMEDIATE").map_err(|e| format!("事务开启失败: {e}"))?;
    let top: Option<i64> = conn.query_row("SELECT MAX(version) FROM artifacts WHERE id=?",
        [id], |r| r.get(0)).inspect_err(qr_noise).ok();
    // 显式列名（硬惯例①）：schema 加列不得错位
    const COLS: &str = "INSERT INTO artifacts(id,version,title,kind,content_md,source_refs,created_at,updated_at) VALUES(?,?,?,?,?,?,?,?)";
    let r = (|| -> Result<i64, String> {
        match top {
            Some(v) => {
                let created: String = conn.query_row(
                    "SELECT created_at FROM artifacts WHERE id=? AND version=1", [id],
                    |r| r.get(0)).unwrap_or_else(|_| now.clone());
                conn.execute(COLS,
                    rusqlite::params![id, v + 1, title, kind, content_md,
                        source_refs.to_string(), created, now])
                    .map_err(|e| e.to_string())?;
                Ok(v + 1)
            }
            None => {
                conn.execute(COLS,
                    rusqlite::params![id, 1, title, kind, content_md,
                        source_refs.to_string(), now, now])
                    .map_err(|e| e.to_string())?;
                Ok(1)
            }
        }
    })();
    match r {
        Ok(v) => {
            conn.execute_batch("COMMIT").map_err(|e| format!("事务提交失败: {e}"))?;
            Ok(v)
        }
        Err(e) => { let _ = conn.execute_batch("ROLLBACK"); return Err(e); }
    }
}

/// M4-：源→报告核心——语料块聚合（确定性）+ LLM 整理（闭包注入可测）+ 产物挂源
pub(crate) fn source_report_core(kconn: &Connection, mconn: &Connection, file: &str,
                      llm: &mut dyn FnMut(&str, &str) -> Option<serde_json::Value>)
    -> Result<serde_json::Value, String> {
    let file = file.trim();
    if file.is_empty() { return Err("file 必填".into()); }
    let blocks: Vec<(String, String)> = kconn.prepare(
            "SELECT COALESCE(section,''), text FROM chunks WHERE file=?1 ORDER BY id")
        .map_err(|e| format!("chunks 不可读: {e}"))?
        .query_map([file], |r| Ok((r.get(0)?, r.get(1)?)))
        .map(|it| it.filter_map(row_ok).collect())
        .map_err(|e| format!("chunks 查询失败: {e}"))?;
    if blocks.is_empty() { return Err(format!("该语料源无索引块：{file}")); }
    let mut listing = String::new();
    for (sec, text) in &blocks {
        let piece = format!("【{}】{}\n\n", sec, text.chars().take(600).collect::<String>());
        if listing.chars().count() + piece.chars().count() > 6000 { break; }
        listing.push_str(&piece);
    }
    let system = "你是资料库分析器。把给定语料块整理成一份结构化中文报告（markdown）：         开头一段执行摘要，然后按主题分小节（## 小节名），每节列要点；         信息不足或矛盾处明确标注「不确定」。只输出 JSON：{\"report\":\"markdown 正文\"}。";
    let user = format!("语料源：{file}\n\n{listing}");
    let Some(jv) = llm(system, &user) else {
        return Err("LLM 不可用（预算或配置问题）".into());
    };
    let report = jv["report"].as_str().map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| jv.as_str().map(|s| s.to_string()))
        .filter(|s| !s.trim().is_empty())
        .ok_or("模型未返回报告正文")?;
    let title = format!("报告：{}", head_chars(file, 50));
    let refs = serde_json::json!([format!("mem://source/{}",
        mem_uri_encode(file))]);
    let fid = format!("report-{:016x}", fnv1a64(file));
    let mut conn_ok = true;
    let version = artifact_append(mconn, &fid, &title, "source-report", &report, &refs)
        .inspect_err(|_| conn_ok = false).unwrap_or(0);
    if !conn_ok { return Err("产物写入失败".into()); }
    Ok(serde_json::json!({"ok": true, "id": fid, "version": version,
        "blocks": blocks.len(), "uri": format!("mem://artifact/{fid}")}))
}

/// M4-：对象浏览器——按 kind 分组的统一入口（只列可解析跳转的类型）
pub(crate) fn objects_browse(kconn: &Connection, mconn: &Connection) -> serde_json::Value {
    let mut groups: Vec<serde_json::Value> = vec![];
    let mut push = |kind: &str, label: &str, count: i64, items: Vec<serde_json::Value>| {
        if count > 0 { groups.push(serde_json::json!({
            "kind": kind, "label": label, "count": count, "items": items})); }
    };
    // 记忆（现行版）
    let mem_total: i64 = mconn.query_row(
        "SELECT COUNT(*) FROM memories WHERE status='active' AND is_latest=1", [], |r| r.get(0)).unwrap_or(0);
    let mut mems: Vec<serde_json::Value> = vec![];
    if let Ok(mut st) = mconn.prepare(
        "SELECT id, COALESCE(title,''), COALESCE(type,'') FROM memories \
         WHERE status='active' AND is_latest=1 ORDER BY created_at DESC LIMIT 30") {
        for (id, t, ty) in st.query_map([], |r| Ok((r.get::<_,String>(0)?, r.get::<_,String>(1)?, r.get::<_,String>(2)?)))
            .map(|it| it.filter_map(row_ok).collect::<Vec<_>>()).unwrap_or_default() {
            mems.push(serde_json::json!({"uri": format!("mem://memory/{id}"),
                "title": t, "sub": ty}));
        }
    }
    push("memory", "记忆", mem_total, mems);
    // 结晶
    let cry_total: i64 = mconn.query_row(
        "SELECT COUNT(*) FROM crystals WHERE COALESCE(archived,0)=0", [], |r| r.get(0)).unwrap_or(0);
    let mut crys: Vec<serde_json::Value> = vec![];
    if let Ok(mut st) = mconn.prepare(
        "SELECT id, title FROM crystals WHERE COALESCE(archived,0)=0 ORDER BY updated_at DESC LIMIT 20") {
        for (id, t) in st.query_map([], |r| Ok((r.get::<_,String>(0)?, r.get::<_,String>(1)?)))
            .map(|it| it.filter_map(row_ok).collect::<Vec<_>>()).unwrap_or_default() {
            crys.push(serde_json::json!({"uri": format!("mem://crystal/{id}"), "title": t}));
        }
    }
    push("crystal", "结晶", cry_total, crys);
    // 实体
    let ent_total: i64 = kconn.query_row("SELECT COUNT(*) FROM entities", [], |r| r.get(0)).unwrap_or(0);
    let mut ents: Vec<serde_json::Value> = vec![];
    if let Ok(mut st) = kconn.prepare(
        "SELECT name, count FROM entities ORDER BY count DESC LIMIT 30") {
        for (n, c) in st.query_map([], |r| Ok((r.get::<_,String>(0)?, r.get::<_,i64>(1)?)))
            .map(|it| it.filter_map(row_ok).collect::<Vec<_>>()).unwrap_or_default() {
            ents.push(serde_json::json!({"uri": format!("mem://entity/{}",
                mem_uri_encode(&n)), "title": n, "sub": format!("提及 {c}")}));
        }
    }
    push("entity", "实体", ent_total, ents);
    // 语料源（chunks 去重文件）
    let src_total: i64 = kconn.query_row(
        "SELECT COUNT(DISTINCT file) FROM chunks", [], |r| r.get(0)).unwrap_or(0);
    let mut srcs: Vec<serde_json::Value> = vec![];
    if let Ok(mut st) = kconn.prepare(
        "SELECT file, COUNT(*) FROM chunks GROUP BY file ORDER BY MAX(id) DESC LIMIT 30") {
        for (f, n) in st.query_map([], |r| Ok((r.get::<_,String>(0)?, r.get::<_,i64>(1)?)))
            .map(|it| it.filter_map(row_ok).collect::<Vec<_>>()).unwrap_or_default() {
            srcs.push(serde_json::json!({"uri": format!("mem://source/{}",
                mem_uri_encode(&f)), "title": f, "sub": format!("{n} 块")}));
        }
    }
    push("source", "语料源", src_total, srcs);
    // 技能
    let sk_total: i64 = mconn.query_row("SELECT COUNT(*) FROM skills", [], |r| r.get(0)).unwrap_or(0);
    let mut sks: Vec<serde_json::Value> = vec![];
    if let Ok(mut st) = mconn.prepare(
        "SELECT id, name FROM skills ORDER BY created_at DESC LIMIT 20") {
        for (id, n) in st.query_map([], |r| Ok((r.get::<_,String>(0)?, r.get::<_,String>(1)?)))
            .map(|it| it.filter_map(row_ok).collect::<Vec<_>>()).unwrap_or_default() {
            sks.push(serde_json::json!({"uri": format!("mem://skill/{id}"), "title": n}));
        }
    }
    push("skill", "技能", sk_total, sks);
    // 产物
    let art_total: i64 = mconn.query_row(
        "SELECT COUNT(*) FROM (SELECT DISTINCT id FROM artifacts)", [], |r| r.get(0)).unwrap_or(0);
    let mut arts: Vec<serde_json::Value> = vec![];
    if let Ok(mut st) = mconn.prepare(
        "SELECT a.id, a.title, a.kind FROM artifacts a \
         JOIN (SELECT id, MAX(version) v FROM artifacts GROUP BY id) b \
         ON a.id=b.id AND a.version=b.v ORDER BY a.updated_at DESC LIMIT 20") {
        for (id, t, k) in st.query_map([], |r| Ok((r.get::<_,String>(0)?, r.get::<_,String>(1)?, r.get::<_,String>(2)?)))
            .map(|it| it.filter_map(row_ok).collect::<Vec<_>>()).unwrap_or_default() {
            arts.push(serde_json::json!({"uri": format!("mem://artifact/{id}"),
                "title": t, "sub": k}));
        }
    }
    push("artifact", "产物", art_total, arts);
    serde_json::json!({"groups": groups})
}

pub(crate) fn entity_detail(name: &str) -> serde_json::Value {
    // （ 同族）：kernel.db 打不开降级 JSON（/api/entity_detail HTTP 面与 sync
    // 复用，原 expect panic 断连——axum 无 CatchPanic）
    let Ok(conn) = kconn_or_err() else {
        return serde_json::json!({"error": "kernel.db 不可用"});
    };
    // （兼容行为收口）：建表 unwrap 降级——busy 超时/异形存量表原 panic 断连，
    // 现降级错误 JSON + log_event warn（形状与开库失败口径一致）
    if let Err(e) = conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS entities(name TEXT PRIMARY KEY, count INTEGER);
         CREATE TABLE IF NOT EXISTS cooccur(a TEXT, b TEXT, n INTEGER, PRIMARY KEY(a,b));") {
        log_event("warn", "kg", &format!("entity_detail 建表失败: {e}"));
        return serde_json::json!({"error": format!("派生表建立失败: {e}")});
    }
    // （N1 遗留次要项收口）：入参兼容层——variant 名先经词典映射到 canonical（词典
    // 缺/空 → canon_apply 透传 → 与旧行为逐位一致；related_entities 同口径）。entities
    // 派生表归一后只存 canonical 行（count 在 canonical）；kg_entities 真相源存原名——
    // 存在性双名并查（canonical+原 variant）兜住 kg-only 变体（canonical 无 entities 行）。
    let canon_map = crate::canon::canon_map_load(&conn);
    let canonical = crate::canon::canon_apply(&canon_map, name);
    let count: Option<i64> = conn.query_row(
        "SELECT count FROM entities WHERE name=?", [&canonical], |r| r.get(0)).inspect_err(qr_noise).ok();
    let count = match count {
        Some(c) => c,
        None => {
            // v6-P1-1：kg-only 实体（历史导入未经共现统计）也可查，计 0。
            // 双名并查：canonical（kg 侧合并呈现）或原 variant（kg-only 变体原名在真相源）
            let known = if canonical != name {
                conn.query_row("SELECT 1 FROM kg_entities WHERE name=?1 OR name=?2",
                    rusqlite::params![&canonical, name], |_| Ok(())).is_ok()
            } else {
                conn.query_row("SELECT 1 FROM kg_entities WHERE name=?", [name], |_| Ok(())).is_ok()
            };
            if !known { return serde_json::json!({}); }
            0
        }
    };
    serde_json::json!({"name": canonical, "count": count,
        "related": related_entities(&conn, &canonical, 12), "wiki": wiki_read(&canonical)})
}

// ═══ M3-：图谱问答——选区冻结上下文 → 可测工具循环 → 推理步骤链 ═══

/// 冻结上下文：种子实体的类型/描述/共现邻居/真相关系 + 记忆检索命中（一次快照，循环内不变）。
/// mem_hits 由调用方预取（生产=记忆混合检索 top3；测试=空），保持纯函数可测。
pub(crate) fn graph_freeze_core(kconn: &Connection, econn: Option<&Connection>, seeds: &[String], question: &str,
                     mem_hits: &[serde_json::Value]) -> serde_json::Value {
    let mut entities: Vec<serde_json::Value> = vec![];
    let mut neighbors: Vec<serde_json::Value> = vec![];
    let mut relations: Vec<serde_json::Value> = vec![];
    let mut rel_seen = std::collections::HashSet::new();
    for seed in seeds {
        let (t, d): (String, String) = kconn.query_row(
            "SELECT COALESCE(type,''), COALESCE(desc,'') FROM kg_entities WHERE name=?",
            [seed], |r| Ok((r.get(0)?, r.get(1)?))).unwrap_or_default();
        let count: i64 = kconn.query_row(
            "SELECT COALESCE(count,0) FROM entities WHERE name=?", [seed], |r| r.get(0))
            .unwrap_or(0);
        entities.push(serde_json::json!({"name": seed, "type": t,
            "desc": d.chars().take(60).collect::<String>(), "count": count}));
        let mut seen = std::collections::HashSet::new();
        if let Ok(mut st) = kconn.prepare(
            "SELECT CASE WHEN a=?1 THEN b ELSE a END AS nb, n FROM cooccur \
             WHERE a=?1 OR b=?1 ORDER BY n DESC LIMIT 6") {
            if let Ok(it) = st.query_map([seed], |r|
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))) {
                for (nb, n) in it.flatten() {
                    if seen.insert(nb.clone()) {
                        neighbors.push(serde_json::json!({"from": seed, "to": nb, "cooccur": n}));
                    }
                }
            }
        }
        // 真相关系走真相源（entities.db，可过滤 invalid_at）；镜像回退时同 SQL（镜像无 invalid_at 列则由调用方传真相源）
        let rel_src: Option<&Connection> = econn.or(Some(kconn));
        if let Some(rc) = rel_src {
            if let Ok(mut st) = rc.prepare(
                "SELECT a,b,COALESCE(type,''),COALESCE(weight,0) FROM kg_relations \
                 WHERE (a=?1 OR b=?1) AND COALESCE(invalid_at,'')='' \
                 ORDER BY weight DESC LIMIT 10") {
                if let Ok(it) = st.query_map(rusqlite::params![seed], |r| Ok((
                    r.get::<_, String>(0)?, r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?, r.get::<_, f64>(3)?))) {
                    for (a, b, ty, w) in it.flatten() {
                        if relations.len() >= 20 { break; }  // 全局 cap20 严格生效
                        if rel_seen.insert(format!("{a}|{b}|{ty}")) {
                            relations.push(serde_json::json!({"a": a, "b": b, "type": ty, "weight": w}));
                        }
                    }
                }
            }
        }
    }
    let ctx = serde_json::json!({
        "question": question, "seeds": seeds,
        "entities": entities, "neighbors": neighbors, "relations": relations,
        "memories": mem_hits.iter().take(3).cloned().collect::<Vec<_>>(),
    });
    let raw = ctx.to_string();
    serde_json::json!({"context": ctx, "fingerprint": format!("{:016x}", fnv1a64(&raw)),
        "chars": raw.chars().count()})
}

/// 图谱问答工具（确定性查询；mem_search 注入以便测试）
pub(crate) fn graph_tool_exec(kconn: &Connection, tool: &str, args: &serde_json::Value,
                   mem_search: &dyn Fn(&str, usize) -> Vec<serde_json::Value>) -> serde_json::Value {
    match tool {
        "entity" => {
            let name = args["name"].as_str().unwrap_or("").trim();
            if name.is_empty() { return serde_json::json!({"error": "name 必填"}); }
            let (t, d): (String, String) = kconn.query_row(
                "SELECT COALESCE(type,''), COALESCE(desc,'') FROM kg_entities WHERE name=?",
                [name], |r| Ok((r.get(0)?, r.get(1)?))).unwrap_or_default();
            let count: i64 = kconn.query_row(
                "SELECT COALESCE(count,0) FROM entities WHERE name=?", [name], |r| r.get(0)).unwrap_or(0);
            let rel = related_entities(kconn, name, 8);
            serde_json::json!({"name": name, "type": t, "count": count,
                "desc": d.chars().take(120).collect::<String>(), "related": rel})
        }
        "neighbors" => {
            let name = args["name"].as_str().unwrap_or("").trim();
            if name.is_empty() { return serde_json::json!({"error": "name 必填"}); }
            let nbs: Vec<serde_json::Value> = kconn.prepare(
                    "SELECT CASE WHEN a=?1 THEN b ELSE a END AS nb, n FROM cooccur \
                     WHERE a=?1 OR b=?1 ORDER BY n DESC LIMIT 8")
                .and_then(|mut st| st.query_map([name], |r|
                    Ok(serde_json::json!({"name": r.get::<_,String>(0)?, "cooccur": r.get::<_,i64>(1)?})))
                    .map(|it| it.filter_map(row_ok).collect()))
                .unwrap_or_default();
            serde_json::json!({"name": name, "neighbors": nbs})
        }
        "search" => {
            let q = args["query"].as_str().unwrap_or("").trim();
            if q.is_empty() { return serde_json::json!({"error": "query 必填"}); }
            serde_json::json!({"query": q, "hits": mem_search(q, 3)})
        }
        _ => serde_json::json!({"error": format!("未知工具 {tool}（可用：entity/neighbors/search）")}),
    }
}

/// M3-：图谱问答核心——冻结上下文 + 最多 3 轮工具循环；llm 注入（测试用假模型）。
/// 每轮 LLM 输出 {"answer":...} 或 {"tools":[{"tool":"entity","args":{"name":"X"}}]}；
/// 步骤链 steps 记录每轮工具调用与结果摘要，随答案一并返回供 UI 渲染。
pub(crate) fn graph_ask_core(kconn: &Connection, econn: Option<&Connection>, question: &str, seeds: &[String],
                  mem_search: &dyn Fn(&str, usize) -> Vec<serde_json::Value>,
                  llm: &mut dyn FnMut(&str, &str) -> Option<serde_json::Value>,
                  mem_hits: &[serde_json::Value]) -> Result<serde_json::Value, String> {
    if seeds.is_empty() {
        return Err("未定位到相关实体——换几个关键词，或在图谱上先选中实体再提问".into());
    }
    let frozen = graph_freeze_core(kconn, econn, seeds, question, mem_hits);
    let fingerprint = frozen["fingerprint"].as_str().unwrap_or("").to_string();
    let ctx_json = frozen["context"].to_string();
    const SYSTEM: &str = "你是知识图谱问答助手。基于给定的冻结上下文回答用户问题；上下文不足时可调用工具补查。\
         只输出 JSON：需要补查时输出 {\"answer\":null,\"tools\":[{\"tool\":\"entity|neighbors|search\",\"args\":{...}}]}（每轮最多 3 个）；\
         能回答时输出 {\"answer\":\"基于上下文的中文回答，注明依据实体\",\"tools\":[]}。禁止编造上下文中不存在的实体或关系。";
    let mut observations = String::new();
    let mut steps: Vec<serde_json::Value> = vec![];
    let mut last_raw: String;
    for round in 1..=3 {
        let force = if round == 3 { "（最后一轮：必须直接给出 answer，不能再调用工具）" } else { "" };
        let user = format!("问题：{question}\n\n【冻结上下文】\n{ctx_json}\n\n【工具观察记录】\n{observations}{force}");
        let Some(jv) = llm(SYSTEM, &user) else {
            return Err("LLM 不可用（预算或配置问题）——问答未消耗任何写入".into());
        };
        last_raw = jv.to_string().chars().take(300).collect();
        let tools_req: Vec<serde_json::Value> = jv["tools"].as_array().cloned().unwrap_or_default();
        // 语义约定：round1 工具优先（answer 视为草稿）；round2 起 answer 优先——
        // 防模型持续附带工具请求导致 3 轮耗尽死锁（e2e 观测表明过）
        if let Some(ans) = jv["answer"].as_str().filter(|s| !s.trim().is_empty()) {
            if tools_req.is_empty() || round >= 2 {
                return Ok(serde_json::json!({"ok": true, "answer": ans.trim(), "steps": steps,
                    "rounds": round, "seeds": seeds, "fingerprint": fingerprint,
                    "context_chars": frozen["chars"]}));
            }
        }
        if round == 3 {
            let last = steps.last().map(|s| s["calls"].as_array()
                .map(|a| a.iter().filter_map(|c| c["tool"].as_str())
                    .collect::<Vec<_>>().join(",")).unwrap_or_default())
                .unwrap_or_default();
            return Err(format!("模型未在 3 轮内给出答案（原始响应：{last_raw}；末轮调用：{last}）——请缩小问题范围后重试"));
        }
        let mut round_calls: Vec<serde_json::Value> = vec![];
        for tc in tools_req.iter().take(3) {
            let tool = tc["tool"].as_str().unwrap_or("");
            let args = tc["args"].clone();
            let out = graph_tool_exec(kconn, tool, &args, mem_search);
            let summary = out.to_string().chars().take(400).collect::<String>();
            round_calls.push(serde_json::json!({"tool": tool, "args": args, "summary": summary}));
            observations.push_str(&format!("- {}({}) → {}\n", tool,
                args.to_string().chars().take(80).collect::<String>(), summary));
        }
        steps.push(serde_json::json!({"round": round, "calls": round_calls}));
    }
    unreachable!("循环内必在 round=3 返回")
}

/// 排除机器名，避免无语义标签参与社区划分。
pub(crate) fn detect_communities() -> Vec<serde_json::Value> {
    // E5（kg-merge 暂缓票转正）：GET /api/graph_bridges 是读路径——原在此联动
    // refresh_pagerank（写真相源 kg_entities.pagerank），每次图谱页 GET 都触发写+全量
    // 重算，读带写异味。pagerank 新鲜度移交代刷新链 kg 段（03:07/手动 refresh），本函数纯读。
    // （ 同族）：kernel.db 打不开降级空结果（/B6 flat_for_search 打开失败
    // 降级先例），原 expect panic
    match kconn_or_err() { Ok(c) => detect_communities_in(&c), Err(_) => vec![] }
}

/// 社区检测参数化——graph 任务跑 entities.db（生产线 kg 真相源），
/// C 端图谱仍跑 kernel.db（同步副本）；两处共现图同构，算法同标签传播。
/// 机器名节点不入图（detect_communities_edges 构图过滤）：labels/groups 只在
/// 可读节点诱导子图上运行，members/hubs 天然无机器名。
pub(crate) fn detect_communities_in(conn: &Connection) -> Vec<serde_json::Value> {
    // （兼容行为收口）：execute_batch/prepare/query unwrap 族降级——异形存量
    // cooccur（缺 n 列）/busy 超时原 panic（/api/graph_bridges 等读路径），现降级
    // 空结果 + log_event warn（detect_communities 开库失败降级空结果同口径）
    let Some(edges) = detect_communities_edges(conn) else { return vec![] };
    if edges.is_empty() { return vec![]; }
    let mut adj: std::collections::HashMap<String, Vec<(String, i64)>> = std::collections::HashMap::new();
    for (a, b, n) in &edges {
        adj.entry(a.clone()).or_default().push((b.clone(), *n));
        adj.entry(b.clone()).or_default().push((a.clone(), *n));
    }
    let mut nodes: Vec<String> = adj.keys().cloned().collect();
    nodes.sort();
    let mut labels: std::collections::HashMap<String, String> =
        nodes.iter().cloned().map(|n| (n.clone(), n)).collect();
    for _round in 0..20 {
        let mut changed = false;
        for node in &nodes {
            let mut votes: std::collections::HashMap<&str, i64> = std::collections::HashMap::new();
            for (nb, w) in &adj[node] {
                *votes.entry(labels[nb].as_str()).or_insert(0) += w;
            }
            if votes.is_empty() { continue; }
            let mut best: Option<(&str, i64)> = None;
            for (l, w) in &votes {
                let take = match best {
                    None => true,
                    Some((bl, bw)) => *w > bw || (*w == bw && *l < bl),
                };
                if take { best = Some((l, *w)); }
            }
            let (bl, _) = best.unwrap();
            if labels[node].as_str() != bl {
                labels.insert(node.clone(), bl.to_string());
                changed = true;
            }
        }
        if !changed { break; }
    }
    let mut groups: std::collections::HashMap<String, Vec<String>> = std::collections::HashMap::new();
    for n in &nodes {
        groups.entry(labels[n].clone()).or_default().push(n.clone());
    }
    let mut out: Vec<serde_json::Value> = vec![];
    for members in groups.values() {
        if members.len() < 3 { continue; }
        let set: std::collections::HashSet<&String> = members.iter().collect();
        let mut degs: Vec<(&String, usize)> = members.iter().map(|m| {
            (m, adj[m].iter().filter(|(nb, _)| set.contains(nb)).count())
        }).collect();
        degs.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
        let hubs: Vec<&String> = degs.iter().take(5).map(|(n, _)| *n).collect();
        let mut sorted_members = members.clone();
        sorted_members.sort();
        let shown: Vec<&String> = sorted_members.iter().take(20).collect();
        out.push(serde_json::json!({"size": members.len(),
            "hubs": hubs, "members": shown}));
    }
    out.sort_by(|a, b| b["size"].as_u64().cmp(&a["size"].as_u64()));
    out
}

/// 社区构图节点排除判定（topics 迭代，已确认：机器名节点
/// 不参与社区划分）。排除对象=机器名三类（machine_name_class 非空）：纯 hex ≥6
/// 与纯数字（即 entity_label_readable 同口径的机器名形态——该函数驻
/// conn.rs 且其不可读集另含路径分隔符/纯符号等非机器名形态，不属此处排除对象，
/// 故不复用全量不可读判定而取 kg 本地 machine_name_class，零跨模块改动面）；
/// date 类防御性同排除（准入面 entity_name_is_date 已拦新日期实体，存量理论
/// 不出现，多拦无害）。实体本体/检索面零变化：entities/cooccur 与工单号/
/// git SHA 检索锚点原样保留，仅社区 members/hubs 不再出现机器名节点。
pub(crate) fn community_node_excluded(name: &str) -> bool {
    machine_name_class(name) != ""
}

/// cooccur 边装载（None=降级：建表/prepare/查询失败均已 log_event warn；
/// S4 自 detect_communities_in 原体内 unwrap 段抽出）。
/// 装载后按 community_node_excluded 过滤——端点任一
/// 为机器名即弃边，效果=可读节点诱导子图（可读-可读边全保留，机器名节点连同
/// 其边不入邻接表），后续标签传播/groups 只在可读节点上运行。
fn detect_communities_edges(conn: &Connection) -> Option<Vec<(String, String, i64)>> {
    if let Err(e) = conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS entities(name TEXT PRIMARY KEY, count INTEGER);
         CREATE TABLE IF NOT EXISTS cooccur(a TEXT, b TEXT, n INTEGER, PRIMARY KEY(a,b));") {
        log_event("warn", "kg", &format!("detect_communities 建表失败: {e}"));
        return None;
    }
    let rows: Vec<(String, String, i64)> = match conn.prepare("SELECT a, b, n FROM cooccur WHERE n >= 2") {
        Err(e) => { log_event("warn", "kg", &format!("detect_communities cooccur 不可读: {e}")); return None; }
        Ok(mut st) => match st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))) {
            Err(e) => { log_event("warn", "kg", &format!("detect_communities 查询失败: {e}")); return None; }
            Ok(it) => it.flatten().collect(),
        },
    };
    // 构图排除机器名节点：任一端点机器名即弃边（诱导子图口径）
    Some(rows.into_iter()
        .filter(|(a, b, _)| !community_node_excluded(a) && !community_node_excluded(b))
        .collect())
}

// 云 LLM（旧版实现 直译：OpenAI 兼容 /chat/completions，data/llm.json）----------
// 路由由用户显式选择；云端可按配置的顺序故障转移，但绝不自动切到本地。

pub(crate) fn local_llm_once(system: &str, user: &str, max_tokens: i64) -> Result<String, String> {
    crate::obs::Embedder::ggml_env_safe(); // 0.6.151：rsets 断言防护（须先于 llama_backend）
    // candle Qwen3 GGUF 原生推理
    local_llm::chat(system, user, max_tokens)
}

pub(crate) fn llm_provider_info() -> String {
    match llm_cfg() {
        // 密钥绝不外印；只报 provider/model。llm_cfg 第二位是 key，
        // 曾被 (_, m, _) 解构错位致 key 拼进 brain 外发并落库（审计 E2）
        Some((_, _, m)) => {
            let p = std::fs::read_to_string(data_file("llm.json")).ok()
                .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
                .and_then(|v| v["provider"].as_str().map(|s| s.to_string()))
                .unwrap_or_else(|| "cloud".into());
            format!("cloud:{m}@{p}")
        }
        None => "none（未配置 data/llm.json）".into(),
    }
}

/// 诊断：探云链路（密钥只报有无，绝不外印）
pub(crate) fn llmdbg() {
    match llm_cfg() {
        None => println!("cfg: 未配置/缺 api_key"),
        // llm_cfg = (base, key, model)。曾两处解构错位：key 当 model 打印进
        // stdout、model 当 Bearer 发出、key 以 model 字段进供应商日志（审计 E4）
        Some((base, key, model)) => {
            println!("cfg: base={base} model={model} key=***configured***");
            // 统一收口（30s 键）
            let client = crate::util::sync_http_client(30, None);
            let anthropic = llm_is_anthropic(&base, None);
            let (mut url, mut body) = (format!("{}/v1/messages", base.trim_end_matches('/')),
                serde_json::json!({"model": model, "max_tokens": 64,
                    "messages": [{"role": "user", "content": "回复两个字：正常"}]}));
            if !anthropic {
                url.clone_from(&format!("{}/chat/completions", base.trim_end_matches('/')));
                body = serde_json::json!({"model": model,
                    "messages": [{"role": "user", "content": "回复两个字：正常"}],
                    "max_tokens": 8});
            }
            let mut req = client.post(&url).bearer_auth(&key).json(&body);
            if anthropic { req = req.header("x-api-key", &key)
                .header("anthropic-version", "2023-06-01"); }
            match req.send() {
                Ok(r) => {
                    let status = r.status();
                    let body = r.text().unwrap_or_default();
                    if let Ok(value) = serde_json::from_str::<serde_json::Value>(&body) {
                        record_rust_llm_usage(&value, &format!("rust:{model}"), "llm_debug");
                    }
                    println!("HTTP {status}  body[:300]: {}", body.chars().take(300).collect::<String>());
                }
                Err(e) => println!("请求失败: {e}"),
            }
        }
    }
}

// ═══ ontology 版本化：词表 + 校验 + 待映射标记 ═══
// 自 serve 内嵌迁出（纯结构搬移零行为变化；路由注册名不变）
pub(crate) fn load_ontology() -> serde_json::Value {
    const DEFAULT: &str = r#"{
 "version": 1,
 "entity_types": ["SERVICE","CONFIG","RULE","MODULE","CIRCUIT_BREAKER",
   "CONCEPT","TICKET","COMPONENT","PERSON","INCIDENT","DATA","TOOL"],
 "relations": {
  "DEPENDS_ON":        {"zh":"依赖","direction":"directed","allow":["SERVICE","COMPONENT","CONFIG","TOOL","DATA"],
                         "aliases":["uses","use","requires","require","depends on","dependson","depends","needed_by","needs"]},
  "CONFIGURED_AS":     {"zh":"配置为","direction":"directed","allow":["SERVICE","COMPONENT","CONFIG"],
                         "aliases":["configured","config","configured_to"]},
  "GUARDS":            {"zh":"守卫","direction":"directed","allow":["RULE","SERVICE","CONFIG"]},
  "CAUSES":            {"zh":"导致/归因","direction":"directed","allow":["INCIDENT","RULE","CONFIG","SERVICE"],
                         "aliases":["cause","caused","caused_by","leads_to","leads to"]},
  "BELONGS_TO":        {"zh":"属于","direction":"directed","allow":["*"],
                         "aliases":["belongs","part_of","part of","member_of"]},
  "AFFECTS":           {"zh":"影响","direction":"directed","allow":["SERVICE","DATA","MODULE"],
                         "aliases":["affect","impacts","impact","influences"]},
  "CACHES_FOR":        {"zh":"缓存","direction":"directed","allow":["SERVICE","DATA"],
                         "aliases":["caches","cached_by"]},
  "ALTERNATIVE_TO":    {"zh":"替代","direction":"undirected","allow":["SERVICE","COMPONENT","TOOL"],
                         "aliases":["alternative","replaces","replace","substitute"]},
  "ASSOCIATED_WITH":   {"zh":"关联","direction":"undirected","allow":["*"],
                         "aliases":["related_to","related","relates_to","relates","associated","associated with","correlates_with","关联","相关"]},
  "CONNECTED_TO":      {"zh":"连通","direction":"undirected","allow":["*"],
                         "aliases":["connected","connects","connect","linked_to","link"]},
  "ATTRIBUTED_TO":     {"zh":"工单归因","direction":"directed","allow":["TICKET","INCIDENT","*"]},
  "CONTAINS":          {"zh":"包含","direction":"directed","allow":["*"],
                         "aliases":["contains","contain","include","includes","包含","has","has_component"]},
  "USED_FOR":          {"zh":"用于","direction":"directed","allow":["*"],
                         "aliases":["used_for","used for","serves","serves_as","用于"]},
  "COOCCURS_WITH":     {"zh":"共现","direction":"undirected","allow":["*"],
                         "aliases":["cooccur","co_occurs_with","cooccurs","co-occurs"]}
 }
}"#;
    let path = data_file("ontology.json");
    if let Ok(t) = std::fs::read_to_string(&path) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&t) { return v; }
    }
    let v: serde_json::Value = serde_json::from_str(DEFAULT).expect("内置 ontology");
    let _ = std::fs::write(&path, serde_json::to_string_pretty(&v).unwrap_or_default());
    v
}

/// 关系校验（导入与人工编辑同一入口）：类型是否在词表（未命中→warn 待映射）+
/// a/b/type 非空（error）。allow 实体类型约束因实体未分型暂不强制（info 如实
/// 提示）；不校验方向语义（词表 direction 仅元数据，a/b 顺序无约束）——L16：
/// 原注「方向语义」为谎注，核对实现后删除。
/// Normalize relation type against `ontology.json` keys and aliases; falls back to trimmed input.
pub(crate) fn canonicalize_relation_type(onto: &serde_json::Value, raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let norm = trimmed.to_lowercase();
    if let Some(rels) = onto["relations"].as_object() {
        if let Some((canonical, _)) = rels.iter().find(|(k, v)| {
            k.to_lowercase() == norm
                || v["aliases"]
                    .as_array()
                    .map(|al| al.iter().any(|x| x.as_str() == Some(norm.as_str())))
                    .unwrap_or(false)
        }) {
            return canonical.clone();
        }
    }
    trimmed.to_string()
}

pub(crate) fn validate_relation(onto: &serde_json::Value, ty: &str, a: &str, b: &str)
    -> Vec<serde_json::Value> {
    validate_relation_typed(onto, ty, a, "", b, "")
}

/// Typed relation validator enforcing `ontology.json` `relations.<ty>.allow` pairs
/// whenever both endpoint entity types are known.
pub(crate) fn validate_relation_typed(
    onto: &serde_json::Value,
    ty: &str,
    a: &str,
    a_type: &str,
    b: &str,
    b_type: &str,
) -> Vec<serde_json::Value> {
    let mut issues = vec![];
    let canon = canonicalize_relation_type(onto, ty);
    let rel_meta = onto["relations"]
        .as_object()
        .and_then(|r| r.get(&canon));
    let known = !canon.is_empty() && rel_meta.is_some();
    if !known {
        issues.push(serde_json::json!({"level":"warn","code":"unmapped",
            "msg": format!("关系类型 {ty} 不在 ontology 词表，标记待映射")}));
    } else if !a_type.trim().is_empty() && !b_type.trim().is_empty() {
        let at = a_type.trim().to_lowercase();
        let bt = b_type.trim().to_lowercase();
        if let Some(allow_arr) = rel_meta.and_then(|m| m["allow"].as_array()) {
            if !allow_arr.is_empty() {
                let matched = allow_arr.iter().any(|pair| {
                    let Some(p) = pair.as_array() else { return false; };
                    if p.len() != 2 { return false; }
                    let s = p[0].as_str().unwrap_or("").trim().to_lowercase();
                    let d = p[1].as_str().unwrap_or("").trim().to_lowercase();
                    (s == "*" || s == "any" || s == at) && (d == "*" || d == "any" || d == bt)
                });
                if !matched {
                    issues.push(serde_json::json!({
                        "level": "warn",
                        "code": "allow-mismatch",
                        "msg": format!("relation '{canon}' does not allow ({at} -> {bt})"),
                    }));
                }
            }
        }
    } else {
        issues.push(serde_json::json!({"level":"info","code":"untyped-entities",
            "msg": "实体尚未分型，allow 约束暂不强制"}));
    }
    if a.is_empty() || b.is_empty() || ty.is_empty() {
        issues.push(serde_json::json!({"level":"error","code":"empty",
            "msg":"a/b/type 均必填"}));
    }
    issues
}

/// Normalize an entity name for conservative separator/case-folding duplicate grouping.
fn slim_norm_key(name: &str) -> String {
    name.trim()
        .to_lowercase()
        .chars()
        .filter(|c| !matches!(c, '_' | '-' | ' ' | '.' | '\t'))
        .collect()
}

/// Build a bounded, strictly same-space batch entity slimming plan (`from -> to`),
/// returning `(truncated_plan, total_candidate_pairs)`.
pub(crate) fn kg_entity_slim_plan_counted(
    kconn: &Connection,
    space: Option<&str>,
    limit: usize,
) -> (Vec<serde_json::Value>, usize) {
    let cap = limit.clamp(1, 200);
    let cols: std::collections::HashSet<String> = kconn
        .prepare("PRAGMA table_info(kg_entities)")
        .and_then(|mut st| {
            st.query_map([], |r| r.get::<_, String>(1))
                .map(|it| it.filter_map(row_ok).collect())
        })
        .unwrap_or_default();
    if !cols.contains("name") || !cols.contains("space_id") {
        return (vec![], 0);
    }
    let pr_expr = if cols.contains("pagerank") { "COALESCE(pagerank,0.0)" } else { "0.0" };
    let fs_expr = if cols.contains("first_seen") { "COALESCE(first_seen,'')" } else { "''" };
    let mut where_parts = vec!["1=1".to_string()];
    if cols.contains("archived") {
        where_parts.push("COALESCE(archived,0)=0".to_string());
    }
    if cols.contains("merged_into") {
        where_parts.push("COALESCE(merged_into,'')=''".to_string());
    }
    let mut params: Vec<String> = vec![];
    if let Some(sp) = space.map(str::trim).filter(|s| !s.is_empty()) {
        where_parts.push("COALESCE(space_id,'default')=?1".to_string());
        params.push(sp.to_string());
    }
    let sql = format!(
        "SELECT name, COALESCE(space_id,'default'), {pr_expr}, {fs_expr} \
         FROM kg_entities WHERE {}",
        where_parts.join(" AND ")
    );
    let rows: Vec<(String, String, f64, String)> = kconn
        .prepare(&sql)
        .and_then(|mut st| {
            let refs: Vec<&dyn rusqlite::ToSql> = params.iter().map(|s| s as &dyn rusqlite::ToSql).collect();
            st.query_map(refs.as_slice(), |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
                .map(|it| it.filter_map(row_ok).collect())
        })
        .unwrap_or_default();

    let mut groups: std::collections::BTreeMap<(String, String), Vec<(String, f64, String)>> =
        std::collections::BTreeMap::new();
    for (name, sp, pr, fs) in rows {
        let key = slim_norm_key(&name);
        if key.chars().count() < 2 {
            continue;
        }
        groups.entry((sp, key)).or_default().push((name, pr, fs));
    }

    let mut out = Vec::new();
    let mut total_candidates = 0usize;
    for ((sp, _), mut items) in groups {
        if items.len() < 2 {
            continue;
        }
        items.sort_by(|a, b| {
            b.1.total_cmp(&a.1)
                .then_with(|| a.2.cmp(&b.2))
                .then_with(|| a.0.len().cmp(&b.0.len()))
                .then_with(|| a.0.cmp(&b.0))
        });
        let target = items[0].0.clone();
        for (from, _, _) in items.into_iter().skip(1) {
            total_candidates += 1;
            if out.len() < cap {
                out.push(serde_json::json!({
                    "from": from,
                    "to": target,
                    "space_id": sp,
                    "reason": "casefold_sep_dup",
                }));
            }
        }
    }
    (out, total_candidates)
}

/// Build a bounded, strictly same-space batch entity slimming plan (`from -> to`).
#[cfg(test)]
pub(crate) fn kg_entity_slim_plan(
    kconn: &Connection,
    space: Option<&str>,
    limit: usize,
) -> Vec<serde_json::Value> {
    kg_entity_slim_plan_counted(kconn, space, limit).0
}

/// Apply same-space entity merges transactionally, preserving history edges without physical deletes.
pub(crate) fn kg_entity_slim_apply(
    kconn: &mut Connection,
    mconn: &Connection,
    candidates: &[(String, String, String)],
    actor: &str,
) -> Result<serde_json::Value, String> {
    let mut merged = 0usize;
    let mut skipped = 0usize;
    let mut applied = Vec::new();
    for (from, to, space_id) in candidates {
        if from == to || from.is_empty() || to.is_empty() {
            skipped += 1;
            continue;
        }
        let tx = kconn.transaction().map_err(|e| format!("kg slim tx begin failed: {e}"))?;
        let pair_ok: bool = tx
            .query_row(
                "SELECT COUNT(*) FROM kg_entities WHERE name IN (?1,?2) AND COALESCE(space_id,'default')=?3 AND COALESCE(archived,0)=0 AND COALESCE(merged_into,'')=''",
                rusqlite::params![from, to, space_id],
                |r| r.get::<_, i64>(0),
            )
            .unwrap_or(0)
            == 2;
        if !pair_ok {
            skipped += 1;
            continue;
        }
        // Preserve all historical relations via OR IGNORE rewrite; stamp remaining colliding
        // active edges on archived `from` so they never stay active on a merged-away node.
        for (sql, tag) in [
            ("UPDATE OR IGNORE kg_relations SET a=?1 WHERE a=?2 AND b!=?1", "kg_relations.a"),
            ("UPDATE OR IGNORE kg_relations SET b=?1 WHERE b=?2 AND a!=?1", "kg_relations.b"),
            ("UPDATE OR IGNORE cooccur SET a=?1 WHERE a=?2 AND b!=?1", "cooccur.a"),
            ("UPDATE OR IGNORE cooccur SET b=?1 WHERE b=?2 AND a!=?1", "cooccur.b"),
        ] {
            if let Err(e) = tx.execute(sql, rusqlite::params![to, from]) {
                log_event("warn", "kg-slim", &format!("{tag} rewrite warning ({from}->{to}): {e}"));
            }
        }
        let has_inv: bool = tx
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('kg_relations') WHERE name='invalid_at'",
                [],
                |r| r.get::<_, i64>(0),
            )
            .unwrap_or(0)
            > 0;
        if has_inv {
            let has_ib: bool = tx
                .query_row(
                    "SELECT COUNT(*) FROM pragma_table_info('kg_relations') WHERE name='invalidated_by'",
                    [],
                    |r| r.get::<_, i64>(0),
                )
                .unwrap_or(0)
                > 0;
            let inv_sql = if has_ib {
                "UPDATE kg_relations SET invalid_at=?1, invalidated_by=?2 WHERE (a=?3 OR b=?3) AND COALESCE(invalid_at,'')=''"
            } else {
                "UPDATE kg_relations SET invalid_at=?1 WHERE (a=?3 OR b=?3) AND COALESCE(invalid_at,'')=''"
            };
            let inv_res = if has_ib {
                tx.execute(inv_sql, rusqlite::params![crate::now_utc(), format!("merged_into:{to}"), from])
            } else {
                tx.execute(inv_sql, rusqlite::params![crate::now_utc(), from])
            };
            if let Err(e) = inv_res {
                log_event("warn", "kg-slim", &format!("invalidate colliding edges failed ({from}->{to}): {e}"));
            }
        }
        tx.execute(
            "UPDATE kg_entities SET archived=1, merged_into=?1 WHERE name=?2 AND COALESCE(space_id,'default')=?3",
            rusqlite::params![to, from, space_id],
        )
        .map_err(|e| format!("archive merged entity failed: {e}"))?;
        tx.commit().map_err(|e| format!("kg slim tx commit failed: {e}"))?;
        if let Err(e) = mconn.execute(
            "INSERT INTO audit_log(ts,user,action,target_id,details) VALUES(datetime('now'),?,'kg.entity_slim',?,?)",
            rusqlite::params![
                actor,
                format!("{from}->{to}"),
                serde_json::json!({"space_id": space_id, "from": from, "to": to}).to_string()
            ],
        ) {
            log_event("warn", "kg-slim", &format!("audit_log write failed ({from}->{to}): {e}"));
        }
        merged += 1;
        applied.push(serde_json::json!({"from": from, "to": to, "space_id": space_id}));
    }
    if merged > 0 {
        let _ = kconn.execute(
            "INSERT OR REPLACE INTO kg_meta(key,value) VALUES('graph_version',?)",
            [crate::obs::uuid_v4()],
        );
    }
    Ok(serde_json::json!({
        "ok": true,
        "dry_run": false,
        "merged": merged,
        "skipped": skipped,
        "applied": applied,
    }))
}

/// Owner/root-only two-phase KG entity slimming endpoint (`POST /api/v2/kg/slim`).
pub(crate) async fn kg_entity_slim_api(
    headers: axum::http::HeaderMap,
    uri: axum::http::Uri,
    Json(body): Json<serde_json::Value>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    if identity_principal_of(&headers, &uri).is_some() {
        return (
            axum::http::StatusCode::FORBIDDEN,
            Json(serde_json::json!({"ok": false, "error": "KG entity slimming requires owner/root privileges"})),
        )
            .into_response();
    }
    let dry_run = body["dry_run"].as_bool().unwrap_or(true);
    let confirm = body["confirm"].as_bool().unwrap_or(false);
    let space = body["space"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(String::from);
    let limit = body["limit"].as_u64().unwrap_or(50).clamp(1, 200) as usize;
    let res = tokio::task::spawn_blocking(move || -> (axum::http::StatusCode, serde_json::Value) {
        let mut kconn = match Connection::open(&kernel_db()) {
            Ok(c) => c,
            Err(e) => {
                return (
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    serde_json::json!({"ok": false, "error": format!("kernel.db unavailable: {e}")}),
                )
            }
        };
        let _ = kconn.busy_timeout(std::time::Duration::from_millis(5000));
        let (plan, total_candidates) = kg_entity_slim_plan_counted(&kconn, space.as_deref(), limit);
        if dry_run || !confirm {
            return (
                axum::http::StatusCode::OK,
                serde_json::json!({
                    "ok": true,
                    "dry_run": true,
                    "requires_confirm": !dry_run && !confirm,
                    "count": plan.len(),
                    "total_candidates": total_candidates,
                    "candidates": plan,
                }),
            );
        }
        let pairs: Vec<(String, String, String)> = plan
            .iter()
            .filter_map(|v| {
                Some((
                    v["from"].as_str()?.to_string(),
                    v["to"].as_str()?.to_string(),
                    v["space_id"].as_str()?.to_string(),
                ))
            })
            .collect();
        let mconn = match crate::mem_db_raw() {
            Ok(c) => c,
            Err(e) => {
                return (
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    serde_json::json!({"ok": false, "error": format!("memory.db unavailable: {e}")}),
                )
            }
        };
        match kg_entity_slim_apply(&mut kconn, &mconn, &pairs, "owner") {
            Ok(mut v) => {
                if let Some(obj) = v.as_object_mut() {
                    obj.insert("total_candidates".to_string(), serde_json::json!(total_candidates));
                }
                (axum::http::StatusCode::OK, v)
            }
            Err(e) => (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                serde_json::json!({"ok": false, "error": e}),
            ),
        }
    })
    .await
    .unwrap_or_else(|e| {
        (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            serde_json::json!({"ok": false, "error": format!("kg slim worker failed: {e}")}),
        )
    });
    (res.0, Json(res.1)).into_response()
}

// 本体词表为跨空间全局层（关系类型词表+全库映射统计）——身份
// key 定性拒（受限身份实测 ontology_read 全库本体泄漏；/mcp 面由 ontology_read 移入
// SPACE_UNSUPPORTED_TOOLS 拒）。/api/ontology 原在 identity_api_allowed GET 白名单内
// （GUI 客户端模式可达）——此处同步摘白名单，本守卫为双保险（防未来误放行）。
// root/本机（identity_principal_of=None）保持原有行为（兼容锚）。
pub(crate) async fn ontology_api(headers: axum::http::HeaderMap, uri: axum::http::Uri)
    -> axum::response::Response {
    use axum::response::IntoResponse;
    if identity_principal_of(&headers, &uri).is_some() {
        return (axum::http::StatusCode::FORBIDDEN,
            Json(serde_json::json!({"error":
                "本体词表为跨空间全局层，身份 key 不可用，请用本机/root 形态"}))).into_response();
    }
    let onto = load_ontology();
    // R4-（审计）：open/prepare/query 三连 unwrap 降级——kernel.db 打不开（锁死/
    // 损坏/盘故障）返回错误 JSON（kconn_or_err 范式）；kg_relations 表缺失（fresh 库
    // 未跑图谱抽取）统计降级 0，词表本体（文件源）照常返回——原任一 unwrap 都 panic 断连
    let Ok(conn) = kconn_or_err() else {
        return Json(serde_json::json!({"error": "kernel.db 不可用"})).into_response();
    };
    let all: Vec<(String, i64)> = conn.prepare(
        "SELECT type, COUNT(*) AS n FROM kg_relations GROUP BY type ORDER BY n DESC")
        .and_then(|mut st| st.query_map([], |r| {
            Ok((r.get::<_,String>(0)?, r.get::<_,i64>(1)?))
        }).map(|it| it.filter_map(row_ok).collect()))
        .unwrap_or_default();
    let is_known = |t: &str| -> bool {
        let norm = t.trim().to_lowercase();
        onto["relations"].as_object().map(|o| o.iter().any(|(k, v)| {
            k.to_lowercase() == norm
                || v["aliases"].as_array().map(|al| al.iter()
                    .any(|x| x.as_str() == Some(norm.as_str()))).unwrap_or(false)
        })).unwrap_or(false)
    };
    let unmapped: Vec<serde_json::Value> = all.iter()
        .filter(|(t, _)| !is_known(t))
        .take(50)
        .map(|(t, n)| serde_json::json!({"type": t, "count": n}))
        .collect();
    let mapped: i64 = all.iter().filter(|(t, _)| is_known(t)).map(|(_, n)| n).sum();
    let unmapped_total: i64 = all.iter().filter(|(t, _)| !is_known(t)).map(|(_, n)| n).sum();
    Json(serde_json::json!({"ontology": onto,
        "relation_rows": {"mapped": mapped, "unmapped": unmapped_total},
        "unmapped_top": unmapped})).into_response()
}

pub(crate) async fn ontology_save_api(Json(body): Json<serde_json::Value>) -> Json<serde_json::Value> {
    // 原实现持全局锁做文件 IO（load/save 词表）且跑在 async
    // worker 上——log_event 死锁同族（锁内 IO+阻塞 async）。整体移入 spawn_blocking，
    // 锁随闭包进 blocking 池，worker 立即释放
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let result = tokio::task::spawn_blocking(move || {
    let _guard=LOCK.lock().unwrap_or_else(|e| e.into_inner());
    (|| -> Result<serde_json::Value,String> {
        let old=load_ontology();
        if body["base_version"]!=old["version"] {return Err("词表已变化，请刷新后编辑".into())}
        let mut next=body["ontology"].clone();
        let types=next["entity_types"].as_array().ok_or("实体类型必须是列表")?;
        if types.is_empty() || types.iter().any(|v| v.as_str().map(|s|s.is_empty() || !s.chars().all(|c|c.is_ascii_uppercase() || c=='_' || c.is_ascii_digit())).unwrap_or(true)) {return Err("实体类型须为非空大写标识符".into())}
        let rels=next["relations"].as_object().ok_or("relations 必须是对象")?;
        let mut tokens=std::collections::HashMap::<String,String>::new();
        for (key,spec) in rels {
            if key.is_empty() || !key.chars().all(|c|c.is_ascii_uppercase() || c=='_' || c.is_ascii_digit()) {return Err("关系键须为大写标识符".into())}
            if spec["zh"].as_str().unwrap_or("").trim().is_empty() || !["directed","undirected"].contains(&spec["direction"].as_str().unwrap_or("")) {return Err(format!("{key} 名称或方向无效"))}
            let allow=spec["allow"].as_array().ok_or("allow 必须是实体类型列表")?;
            if allow.is_empty() || allow.iter().any(|t| t!= "*" && !types.contains(t)) {return Err(format!("{key} 引用了未知实体类型"))}
            let mut aliases=vec![key.to_lowercase()];
            if let Some(a)=spec.get("aliases") {
                for v in a.as_array().ok_or("aliases 必须是列表")? {aliases.push(v.as_str().ok_or("别名须为字符串")?.trim().to_lowercase());}
            }
            for alias in aliases {
                if alias.is_empty() {return Err("别名不可为空".into())}
                if let Some(owner)=tokens.insert(alias.clone(),key.clone()) {if owner!=*key {return Err(format!("别名 {alias} 同时属于 {owner} 和 {key}"))}}
            }
        }
        for (key,spec) in old["relations"].as_object().ok_or("旧词表损坏")? {
            if !rels.contains_key(key) || rels[key]["direction"]!=spec["direction"] {return Err(format!("已有关系 {key} 不可删除或反转方向"))}
        }
        for t in old["entity_types"].as_array().ok_or("旧词表损坏")? {if !types.contains(t) {return Err("已有实体类型不可删除".into())}}
        next["version"]=serde_json::json!(old["version"].as_u64().unwrap_or(0)+1);
        let history=data_file("ontology-history");
        std::fs::create_dir_all(&history).map_err(|e|e.to_string())?;
        std::fs::write(format!("{history}/v{}.json",old["version"]),serde_json::to_vec_pretty(&old).unwrap()).map_err(|e|e.to_string())?;
        // tmp 唯一名——词表落盘原子化防并发互踩（原固定 ontology.json.tmp）
        let final_path=data_file("ontology.json");
        let tmp=unique_tmp_name(&final_path);
        std::fs::write(&tmp,serde_json::to_vec_pretty(&next).unwrap()).map_err(|e|e.to_string())?;
        std::fs::rename(&tmp,&final_path).map_err(|e|e.to_string())?;
        Ok(next)
    })()
    }).await.unwrap_or_else(|e| Err(format!("词表保存线程 panic: {e}")));
    match result {Ok(ontology)=>Json(serde_json::json!({"ok":true,"ontology":ontology})),Err(error)=>Json(serde_json::json!({"ok":false,"error":error}))}
}

pub(crate) async fn ontology_validate_api(Json(body): Json<serde_json::Value>) -> Json<serde_json::Value> {
    let onto = load_ontology();
    let ty = body["type"].as_str().unwrap_or_default();
    let a = body["a"].as_str().unwrap_or_default();
    let b = body["b"].as_str().unwrap_or_default();
    let issues = validate_relation(&onto, ty, a, b);
    let ok = !issues.iter().any(|i| i["level"] == "error");
    Json(serde_json::json!({"ok": ok, "issues": issues}))
}

// ═══ ：自 lib.rs serve 域迁出（路由表留根）═══
// 实体的事实边（kg_relations 镜像；失效边带 invalid_at 供 UI 置灰划线）
pub(crate) fn query_kg_edges(conn: &Connection, entity: &str, as_of: Option<&str>) -> Vec<serde_json::Value> {
    let has_col = |col: &str| -> bool {
        conn.query_row(
            "SELECT COUNT(*) FROM pragma_table_info('kg_relations') WHERE name=?1",
            [col], |r| r.get::<_, i64>(0),
        ).inspect_err(qr_noise).unwrap_or(0) > 0
    };
    let has_invalid_at = has_col("invalid_at");
    let invalid_at_expr = if has_invalid_at { "COALESCE(invalid_at,'')" } else { "''" };
    let order_invalid_at = if has_invalid_at { "invalid_at!='', " } else { "" };
    let desc_expr = if has_col("desc") { "COALESCE(desc,'')" } else { "''" };
    let valid_from_expr = if has_col("valid_from") { "COALESCE(valid_from,'')" } else { "''" };
    let invalidated_by_expr = if has_col("invalidated_by") { "COALESCE(invalidated_by,'')" } else { "''" };
    let sql = format!(
        "SELECT a,b,type,COALESCE(source,''),{invalid_at_expr},{desc_expr},{valid_from_expr},{invalidated_by_expr} \
         FROM kg_relations WHERE a=? OR b=? ORDER BY {order_invalid_at}weight DESC LIMIT 120"
    );
    let mut out = vec![];
    if let Ok(mut st) = conn.prepare(&sql) {
        out = st.query_map([entity, entity], |r| Ok(serde_json::json!({
            "a": r.get::<_,String>(0)?, "b": r.get::<_,String>(1)?,
            "type": r.get::<_,String>(2)?, "source": r.get::<_,String>(3)?,
            "invalid_at": r.get::<_,String>(4)?, "desc": r.get::<_,String>(5)?,
            "valid_from": r.get::<_,String>(6)?, "invalidated_by": r.get::<_,String>(7)?,
        }))).map(|it| it.filter_map(row_ok).collect()).unwrap_or_default();
    }
    // Filter edges active at the requested point in time: valid_from <= as_of and (invalid_at empty or > as_of).
    if let Some(at) = as_of.map(str::trim).filter(|v| !v.is_empty()).and_then(asof_instant) {
        out.retain(|e| {
            let valid_from = e.get("valid_from").and_then(|v| v.as_str()).unwrap_or("");
            let invalid_at = e.get("invalid_at").and_then(|v| v.as_str()).unwrap_or("");
            (valid_from.is_empty() || crate::memhealth::already_born_at(valid_from, at))
                && still_valid_at(invalid_at, at)
        });
    }
    out
}

pub(crate) async fn kg_edges_api(axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String,String>>)
    -> Json<serde_json::Value> {
    let entity = q.get("entity").map(|s| s.trim()).unwrap_or_default().to_string();
    if entity.is_empty() {
        return Json(crate::api_err::err_json("ENTITY_REQUIRED", "entity is required"));
    }
    let as_of = q.get("as_of").map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
    let res = tokio::task::spawn_blocking(move || {
        let flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = match Connection::open_with_flags(kernel_db(), flags) {
            Ok(c) => c,
            Err(e) => {
                log_event("warn", "kg_edges", &format!("failed to open kernel.db read-only: {e}"));
                return crate::api_err::err_json("DB_OPEN_FAILED", "failed to open kernel database");
            }
        };
        conn.execute_batch("PRAGMA busy_timeout=5000;").ok();
        serde_json::Value::Array(query_kg_edges(&conn, &entity, as_of.as_deref()))
    })
    .await
    .unwrap_or_else(|e| {
        log_event("warn", "kg_edges", &format!("kg_edges task failed: {e}"));
        crate::api_err::err_json("TASK_FAILED", "failed to query kg edges")
    });
    Json(res)
}

// 失效事实边（写操作——UI 须两段式确认后调用）
pub(crate) async fn kg_invalidate_api(axum::extract::Json(body): axum::extract::Json<serde_json::Value>)
    -> Json<serde_json::Value> {
    let (a, b, t) = (body["a"].as_str().unwrap_or("").trim().to_string(),
        body["b"].as_str().unwrap_or("").trim().to_string(),
        body["type"].as_str().unwrap_or("").trim().to_string());
    let reason = body["reason"].as_str().unwrap_or("").trim().to_string();
    if a.is_empty() || b.is_empty() || t.is_empty() {
        return Json(crate::api_err::err_json("INVALID_EDGE_KEY", "a, b, and type are required"));
    }
    let confirm = body["confirm"].as_bool().unwrap_or(false);
    if !confirm {
        let mut resp = crate::api_err::err_json("CONFIRM_REQUIRED", "confirmation required (confirm=true)");
        resp["preview"] = serde_json::json!(format!("{a} -{t}- {b} will be marked invalid (not deleted)"));
        return Json(resp);
    }
    Json(kg_invalidate(&a, &b, &t, &reason, "ui"))
}

// ═══ ：自 lib.rs serve 域迁出（路由表留根）═══
// 本批 /api/graph 族 5 处理器（graph/graph_bridges/graph_path/graph_rank/graph_insight）；
// graph_search 与 graph_insight_hist_api 先前已在 api_native.rs，不在本批。
// do_graph_insight 为 graph_insight_api 独占辅助——随行（保持私有）。
// 跨域共享辅助留原地：insight_cache_*(auth.rs)、graph_bridges/graph_shortest_path/
// subgraph_pagerank(rules_api.rs)、kg_conn(queue.rs)——经模块头 use 引用。
// ═══ -LLM：graph_insight 原生化（10min 节流缓存；社区检测降级为高频实体，随 后续补）═══
// 缓存升级——键=请求参数集内容哈希 + Mutex<HashMap> 容量上限
// （替代原单槽 OnceLock<Option<..>>），判定提炼为文件级纯函数 insight_cache_*（附单测）；
// 命中标注 cached:true；RUNNING 并发去重保留（miss 只放一个进云 LLM）。
pub(crate) async fn graph_insight_api(axum::extract::RawQuery(query): axum::extract::RawQuery) -> axum::response::Response {
    use axum::response::IntoResponse;
    static RUNNING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let key = insight_cache_key(&query.unwrap_or_default());
    // 锁 unwrap 转 poison-immune（既有锁纪律同款；中毒本身源自先前 panic，
    // 此处不再连锁 panic 断连）
    if let Some(v) = insight_cache_lookup(&mut insight_cache().lock().unwrap_or_else(|e| e.into_inner()), key, std::time::Instant::now()) {
        return (axum::http::StatusCode::OK,
                axum::Json(serde_json::json!({"cached": true, "insights": v}))).into_response();
    }
    if RUNNING.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return (axum::http::StatusCode::OK,
                axum::Json(serde_json::json!({"status": "running"}))).into_response();
    }
    let out = do_graph_insight().await;
    RUNNING.store(false, std::sync::atomic::Ordering::SeqCst);
    match &out {
        Ok(v) => insight_cache_store(&mut insight_cache().lock().unwrap_or_else(|e| e.into_inner()), key, v.clone(), std::time::Instant::now()),
        Err(_) => {}
    }
    match out {
        Ok(v) => (axum::http::StatusCode::OK, axum::Json(serde_json::json!({"insights": v}))).into_response(),
        Err(e) => (axum::http::StatusCode::OK,
                   axum::Json(serde_json::json!({"error": e}))).into_response(),
    }
}

async fn do_graph_insight() -> Result<serde_json::Value, String> {
    let kconn = Connection::open(&kernel_db()).map_err(|e| e.to_string())?;
    let mut ctx = String::new();
    // （兼容行为收口）：entities/kg_relations prepare+query unwrap 族降级——
    // fresh 库表缺原 panic（graph_insight 异步任务面）；表缺/busy 降级跳过该素材
    // 段 + log_event warn（ctx 空→自然返回空洞察，不空耗云 LLM）
    {
        let hubs: Vec<String> = kconn.prepare(
            "SELECT name, count FROM entities WHERE count > 2 ORDER BY count DESC LIMIT 15")
            .and_then(|mut st| st.query_map([], |r| {
                Ok(format!("{}({})", r.get::<_,String>(0)?, r.get::<_,i64>(1)?))
            }).map(|it| it.filter_map(row_ok).collect()))
            .unwrap_or_else(|e| { log_event("warn", "kg", &format!("graph_insight 实体查询失败: {e}")); vec![] });
        if !hubs.is_empty() { ctx.push_str(&format!("高频实体: {}\n", hubs.join(", "))); }
    }
    {
        let rels: Vec<String> = kconn.prepare(
            "SELECT a,b,type,weight FROM kg_relations ORDER BY weight DESC LIMIT 20")
            .and_then(|mut st| st.query_map([], |r| {
                Ok(format!("{} -{}-> {}({})", r.get::<_,String>(0)?, r.get::<_,String>(2)?,
                           r.get::<_,String>(1)?, r.get::<_,i64>(3)?))
            }).map(|it| it.filter_map(row_ok).collect()))
            .unwrap_or_else(|e| { log_event("warn", "kg", &format!("graph_insight 关系查询失败: {e}")); vec![] });
        ctx.push_str(&format!("强关系: {}\n", rels.join("; ")));
    }
    if ctx.trim().is_empty() { return Ok(serde_json::json!([])); }
    let sys = crate::prompts::prompt_for_space(crate::prompts::GRAPH_INSIGHT_SYS, None, None);
    let content = llm_chat(
        &sys,
        &format!("图谱结构：\n{}", head_chars(&ctx, 3000)), 1600).await?;
    let parsed = extract_json(&content).ok_or_else(|| format!("LLM 输出非 JSON: {}", head_chars(&content, 80)))?;
    let arr = parsed.as_array().cloned().unwrap_or_default();
    let mconn = mem_db();
    let now = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S+00:00").to_string();
    let mut out = vec![];
    for item in arr.iter().take(3) {
        let Some(ins) = item["insight"].as_str() else { continue };
        let title = item["title"].as_str().unwrap_or("洞察").chars().take(60).collect::<String>();
        let ents = item["entities"].as_array().map(|a| a.iter()
            .filter_map(|e| e.as_str().map(|s| s.trim().to_string()))
            .take(6).collect::<Vec<_>>()).unwrap_or_default();
        let entities_s = serde_json::to_string(&ents).unwrap_or_default();
        mconn.execute("INSERT INTO graph_insights(title,insight,entities,created_at) VALUES(?,?,?,?)",
            rusqlite::params![title, ins, entities_s, now]).inspect_err(|e| log_event("warn", "db-write", &e.to_string())).ok();
        out.push(serde_json::json!({"title": title, "insight": ins, "entities": ents}));
    }
    Ok(serde_json::Value::Array(out))
}

/// graph_api 的节点/边选取（连接入参版，可测）。M14：space 过滤按「成员归属」
/// 匹配——派生表 space_id 存出现实体的 chunk 空间集合（单空间=原值，多空间=
/// 逗号并集），instr 定界子串判成员而非整列等值（并集行在其每个空间均可见；
/// 空间 id 不含逗号，见 spaces_csv 头注）。
/// 多空间版——space 支持多空间切片（逐空间 instr 定界成员判据
/// OR 并集；单空间切片与原单值逐字同 SQL 结果；name 为 entities 主键，OR 命中天然
/// 去重不重复行）。None=全库（root/缺省零变化锚）。
/// 节点集定稿后批量装配 wiki topic 稳定标签——节点 JSON 加可选
/// `"topic"` 字段（graph_topic_labels 单条 JOIN+IN 取全），跨刷新稳定的社区显示名。
pub(crate) fn graph_nodes_edges(conn: &Connection, space: Option<&[String]>)
    -> (Vec<serde_json::Value>, Vec<serde_json::Value>) {
    // 成员判据片段：逐空间 instr(',') OR 拼接（空间 id 不含逗号——spaces_csv 头注）。
    // 返回裸 OR 组（无 WHERE/AND 前缀）——entities 无前置条件补 WHERE，cooccur 挂
    // WHERE n>=2 之后补 AND。
    let member_pred = |col: &str, spaces: &[String]| -> String {
        (0..spaces.len())
            .map(|i| format!("instr(',' || {col} || ',', ',' || ?{} || ',') > 0", i + 1))
            .collect::<Vec<_>>().join(" OR ")
    };
    let bind: fn(&[String]) -> Vec<&dyn rusqlite::ToSql> = |spaces| {
        spaces.iter().map(|s| s as &dyn rusqlite::ToSql).collect()
    };
    // （兼容行为收口）：entities/cooccur prepare+query unwrap 族降级——fresh 库
    // 派生表未重建时原直达 graph_api panic 断连，现降级空集 + log_event warn
    // （/B6 flat_for_search 打开失败降级空先例）
    let mut nodes: Vec<serde_json::Value> = match space {
        Some(spaces) if !spaces.is_empty() => conn.prepare(&format!(
            "SELECT name,count FROM entities WHERE {} ORDER BY count DESC LIMIT 60",
            member_pred("space_id", spaces)))
            .and_then(|mut st| st.query_map(bind(spaces).as_slice(), |r| Ok(serde_json::json!({"name": r.get::<_,String>(0)?,
                "count": r.get::<_,i64>(1)?}))).map(|it| it.filter_map(row_ok).collect()))
            .unwrap_or_else(|e| { log_event("warn", "kg", &format!("graph 实体查询失败: {e}")); vec![] }),
        Some(_) | None => conn.prepare(
            "SELECT name,count FROM entities ORDER BY count DESC LIMIT 60")
            .and_then(|mut st| st.query_map([], |r| Ok(serde_json::json!({"name": r.get::<_,String>(0)?,
                "count": r.get::<_,i64>(1)?}))).map(|it| it.filter_map(row_ok).collect()))
            .unwrap_or_else(|e| { log_event("warn", "kg", &format!("graph 实体查询失败: {e}")); vec![] }),
    };
    let names: std::collections::HashSet<String> = nodes.iter()
        .filter_map(|n| n["name"].as_str().map(|s| s.to_string())).collect();
    let mut edges = vec![];
    let edges_src = match space {
        Some(spaces) if !spaces.is_empty() => conn.prepare(&format!(
            "SELECT a,b,n FROM cooccur WHERE n>=2 AND ({}) ORDER BY n DESC LIMIT 200",
            member_pred("space_id", spaces)))
            .and_then(|mut st| st.query_map(bind(spaces).as_slice(), |r| Ok((r.get::<_,String>(0)?, r.get::<_,String>(1)?,
                r.get::<_,i64>(2)?))).map(|it| it.filter_map(row_ok).collect()))
            .unwrap_or_else(|e| { log_event("warn", "kg", &format!("graph 共现边查询失败: {e}")); vec![] }),
        Some(_) | None => conn.prepare(
            "SELECT a,b,n FROM cooccur WHERE n>=2 ORDER BY n DESC LIMIT 200")
            .and_then(|mut st| st.query_map([], |r| Ok((r.get::<_,String>(0)?, r.get::<_,String>(1)?,
                r.get::<_,i64>(2)?))).map(|it| it.filter_map(row_ok).collect()))
            .unwrap_or_else(|e| { log_event("warn", "kg", &format!("graph 共现边查询失败: {e}")); vec![] }),
    };
    for r in edges_src {
        if names.contains(&r.0) && names.contains(&r.1) {
            edges.push(serde_json::json!({"a": r.0, "b": r.1, "w": r.2}));
        }
    }
    nodes.truncate(60);
    // 节点集定稿后装配 wiki topic 稳定标签——wiki_topics 双表无空间列（跨空间
    // 全局层，conn.rs wiki_topics_rebuild 与 R 批注定性），按实体名 join，不参与
    // space 过滤（无空间归属可泄漏之说）；无 membership 的节点不加字段
    let name_list: Vec<String> = nodes.iter()
        .filter_map(|n| n["name"].as_str().map(|s| s.to_string())).collect();
    let topics = graph_topic_labels(conn, &name_list);
    for (n, name) in nodes.iter_mut().zip(name_list.iter()) {
        if let Some(label) = topics.get(name) {
            n["topic"] = serde_json::json!(label);
        }
    }
    (nodes, edges)
}

/// 节点集的 wiki topic 稳定标签批量解析（连接入参版，可测）。单条 SQL JOIN+IN
/// 一次取全（节点集 ≤60，禁逐节点查询）；实体属多 topic 取 size 最小（最具体），
/// 同 size 按 topic_id 字典序定稳（确定性）；wiki 双表未建（fresh 库未跑 rebuild）
/// 降级空表 + warn，图谱不阻断（/W5 同款降级口径）。
fn graph_topic_labels(conn: &Connection, names: &[String])
    -> std::collections::HashMap<String, String> {
    if names.is_empty() { return std::collections::HashMap::new(); }
    let placeholders = (1..=names.len()).map(|i| format!("?{i}")).collect::<Vec<_>>().join(",");
    let sql = format!(
        "SELECT m.entity_name, t.label, t.size, t.id FROM wiki_topic_members m \
         JOIN wiki_topics t ON t.id = m.topic_id WHERE m.entity_name IN ({placeholders})");
    let params: Vec<&dyn rusqlite::ToSql> = names.iter().map(|s| s as &dyn rusqlite::ToSql).collect();
    let rows: Vec<(String, String, i64, String)> = conn.prepare(&sql).and_then(|mut st| st
        .query_map(params.as_slice(), |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?,
            r.get::<_, i64>(2)?, r.get::<_, String>(3)?)))
        .map(|it| it.filter_map(row_ok).collect()))
        .unwrap_or_else(|e| {
            log_event("warn", "kg", &format!("wiki topics 查询降级（双表未重建即无标签）: {e}"));
            vec![]
        });
    // 多 topic 归属取 size 最小（最具体）；同 size 按 topic_id 字典序取首（确定性）。
    // 哨兵初值（i64:MAX）+ 恒比较覆写：首行必胜出，免 clone 免双移动
    let mut best: std::collections::HashMap<String, (i64, String, String)> =
        std::collections::HashMap::with_capacity(rows.len());
    for (name, label, size, id) in rows {
        let e = best.entry(name).or_insert((i64::MAX, String::new(), String::new()));
        if size < e.0 || (size == e.0 && id < e.1) { *e = (size, id, label); }
    }
    best.into_iter().map(|(k, (_, _, v))| (k, v)).collect()
}

pub(crate) async fn graph_api(axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String,String>>) -> Json<serde_json::Value> {
    // R4-（审计 ）：kernel.db 打不开（锁死/损坏/盘故障，30s sync pump 写并发
    // 可 BUSY）降级 JSON——返回类型 Json<..> 即 200 + {"error": …}（S4 注释口径
    // 修正：原注写「降级 500」与实现不符，实现从未回 500）——原 Connection:open
    // .expect panic 断连，前端只见网络错（kconn_or_err 统一范式，api_kg.rs T4 推广同款）
    let Ok(conn) = kconn_or_err() else {
        return Json(serde_json::json!({"error": "kernel.db 不可用"}));
    };
    // 尾项：可选 space 过滤（缺省=全库，兼容旧调用）；M14 后按成员归属匹配
    // ?space= 逗号多空间并集（单值零变化；entity_search 经 /mcp dispatch 全
    // 授权集注入的消费端）
    let g4_spaces: Vec<String> = q.get("space").map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| s.split(',').map(str::trim).filter(|x| !x.is_empty())
            .map(str::to_string).collect())
        .unwrap_or_default();
    let (mut nodes, edges) = graph_nodes_edges(&conn,
        if g4_spaces.is_empty() { None } else { Some(&g4_spaces[..]) });
    // v0.3.4（沿用旧版图例）：从 entities.db 补注实体类型，前端按类型着色
    if let Ok(econn) = kg_conn() {
        for n in nodes.iter_mut() {
            let Some(name) = n["name"].as_str().map(|x| x.to_string()) else { continue };
            if let Ok(mut st) = econn.prepare("SELECT type FROM kg_entities WHERE name=?1") {
                if let Ok(t) = st.query_row([&name], |r| r.get::<_, String>(0)) {
                    n["type"] = serde_json::json!(t);
                }
            }
        }
    }
    Json(serde_json::json!({"nodes": nodes, "edges": edges}))
}

// 图谱桥为跨空间全局层（全库共现社区跨接实体对）——身份 key
// 定性拒（受限身份实测 related_entities 泄漏；/mcp 面由工具移入 SPACE_UNSUPPORTED_
// TOOLS 拒；/api/graph_bridges 不在 identity_api_allowed 白名单，本守卫为纵深防御）。
// root/本机保持原有行为（兼容锚）。
pub(crate) async fn graph_bridges_api(headers: axum::http::HeaderMap, uri: axum::http::Uri)
    -> axum::response::Response {
    use axum::response::IntoResponse;
    if identity_principal_of(&headers, &uri).is_some() {
        return (axum::http::StatusCode::FORBIDDEN,
            Json(serde_json::json!({"error":
                "图谱桥为跨空间全局层，身份 key 不可用，请用本机/root 形态"}))).into_response();
    }
    Json(serde_json::Value::Array(graph_bridges(12))).into_response()
}
pub(crate) async fn graph_path_api(
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Json<serde_json::Value> {
    Json(graph_shortest_path(q.get("a").map(|s| s.as_str()).unwrap_or(""),
                             q.get("b").map(|s| s.as_str()).unwrap_or("")))
}
pub(crate) async fn graph_rank_api(Json(body): Json<serde_json::Value>) -> Json<serde_json::Value> {
    let es: Vec<String> = body["entities"].as_array().map(|a| a.iter()
        .filter_map(|v| v.as_str()).map(|s| s.to_string()).collect())
        .unwrap_or_default();
    Json(subgraph_pagerank(&es))
}

// ═══ （+ 测试盲区）：kg 抽取启发式锚测 + 重建幂等/计数/space 传播 ═══
// 重建/图选取走连接入参版（entities_rebuild_in/graph_nodes_edges，免 ST_HOME/
// ST_KERNEL_DB 环境竞态）；extract_entities 经 domain_words 读 config.json，须
// g6 钉 home（未钉时 G6 守卫拦 prod 解析；钉后无 config.json=纯 DOMAIN_WORDS，断言确定）。
#[cfg(test)]
mod t13_kg_tests {
    use super::*;

    fn names(v: &[serde_json::Value]) -> Vec<String> {
        v.iter().filter_map(|n| n["name"].as_str().map(|s| s.to_string())).collect()
    }

    /// extract_entities 启发式锚测（盲区补测：先读实现再锚形态）
    #[test]
    fn extract_entities_anchor_rules() {
        let _g6 = crate::conn::g6_pin_home("kg_extract_anchor");
        // ① 服务模块 token 整词
        let v = extract_entities("index-svc 与 user-api 交互");
        assert!(v.contains(&"index-svc".to_string()) && v.contains(&"user-api".to_string()), "{v:?}");
        // ② CamelCase 取末个大写段（SyncStateMachine→Machine）；STOP_ALL 泛型词过滤（V7Test→Test 被滤）
        let v = extract_entities("SyncStateMachine 由 V7Test 覆盖");
        assert!(v.contains(&"Machine".to_string()), "{v:?}");
        assert!(!v.contains(&"Test".to_string()), "{v:?}");
        // ③ SHA 短哈希 7-8 位 hex
        let v = extract_entities("修复落在 a1b2c3d 与 abcdef01 两提交");
        assert!(v.contains(&"a1b2c3d".to_string()) && v.contains(&"abcdef01".to_string()), "{v:?}");
        // ④ 工单号【N】→ 工单N（裸数字段同时命中 ③ 的 hex 族——7 位全 [0-9a-f]，锚真实形态）
        let v = extract_entities("工单【1000001】已关");
        assert!(v.contains(&"工单1000001".to_string()) && v.contains(&"1000001".to_string()), "{v:?}");
        // ⑤ 领域词表中文词（BTreeSet 字节序：熔 U+7194 < 防 U+9632）
        let v = extract_entities("服务链路熔断与防重");
        assert_eq!(v, vec!["熔断".to_string(), "防重".to_string()]);
        // ⑥ 单段驼峰不满足 {2,}；hex <7 位不抽——空集
        let v = extract_entities("Worker abc123");
        assert!(v.is_empty(), "{v:?}");
    }

    /// 迭代：日期形态实体名准入判定矩阵（三类拒绝 + 锚点放行不误伤）
    #[test]
    fn entity_name_is_date_matrix() {
        // ① YYYY-MM-DD（合法日历）
        for s in ["2026-10-18", "2024-02-29", "0001-01-01"] {
            assert!(entity_name_is_date(s), "合法日期形态判日期: {s}");
        }
        // 形状对上但日历非法 → 不判日期（放行）
        assert!(!entity_name_is_date("2026-13-32"), "月13日32 非法日期放行");
        assert!(!entity_name_is_date("2026-00-10"), "月 00 非法放行");
        assert!(!entity_name_is_date("2026-10-5"), "非零填充形状不匹配放行");
        // ② YYYYMMDD（合法日历）
        for s in ["20261013", "20261015", "20241231", "20260228"] {
            assert!(entity_name_is_date(s), "8 位合法日期判日期: {s}");
        }
        // 非法组合不误伤（非法日历 8 位 20263299 月 32 非法 → 放行）
        assert!(!entity_name_is_date("20261332"), "月13日32 非法放行");
        assert!(!entity_name_is_date("20263299"), "非法日历 8 位 20263299 → 放行");
        // ③ 纯四位年份
        for s in ["2026", "1999", "0000"] {
            assert!(entity_name_is_date(s), "纯四位年份判日期: {s}");
        }
        // 锚点放行：工单/长数字 ID/git SHA/短数字/长度不合/含非数字字符
        for s in ["1000001", "4000000001", "cafe1001", "beef123", "202610",
                  "12345", "202610131", "", "2026年10月", "v2026", "2026-10-181"] {
            assert!(!entity_name_is_date(s), "非日期形态放行: {s}");
        }
    }

    /// 机器名分布报告分类矩阵（date 优先于 digits/hex；空串不可分类）
    #[test]
    fn machine_name_class_matrix() {
        assert_eq!(machine_name_class("20261013"), "date");
        assert_eq!(machine_name_class("2026-10-18"), "date");
        assert_eq!(machine_name_class("2026"), "date");
        assert_eq!(machine_name_class("20263299"), "digits", "非法日历 8 位归裸数字");
        assert_eq!(machine_name_class("1000001"), "digits", "工单号归裸数字");
        assert_eq!(machine_name_class("4000000001"), "digits", "长数字 ID 归裸数字");
        assert_eq!(machine_name_class("cafe1001"), "hex", "8 位纯 hex 归 hex");
        assert_eq!(machine_name_class("beef123"), "hex", "7 位纯 hex 归 hex");
        assert_eq!(machine_name_class("abcdef"), "hex", "恰好 6 位纯 hex 归 hex");
        assert_eq!(machine_name_class("abcde"), "", "5 位短 hex 不按机器名分类（可读短词口径）");
        assert_eq!(machine_name_class("熔断"), "");
        assert_eq!(machine_name_class("index-worker-node"), "");
        assert_eq!(machine_name_class(""), "", "空串不可分类");
    }

    /// 迭代：entities_rebuild 准入面——日期形态实体拒绝入库（源头止血），
    /// hex/工单锚点照常放行；共现边无日期端点；重跑幂等
    #[test]
    fn entities_rebuild_date_admission_rejects_dates_keeps_anchors() {
        let _home = crate::conn::g6_pin_home("kg_date_admission");
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE chunks(id INTEGER PRIMARY KEY, file TEXT, section TEXT, \
             text TEXT, space_id TEXT NOT NULL DEFAULT 'default');").unwrap();
        let ins = "INSERT INTO chunks(file,section,text,space_id) VALUES(?,?,?,?)";
        // 20261013（8 位合法日期，RE_SHA 实抽形态）入 chunk；工单/hex 锚照常
        conn.execute(ins, rusqlite::params!["a.md", "", "20261013 提交 熔断 防重", "sp_a"]).unwrap();
        conn.execute(ins, rusqlite::params!["b.md", "", "工单【1000001】修复 a1b2c3d", "sp_a"]).unwrap();
        let r = entities_rebuild_in(&mut conn);
        let names: Vec<String> = {
            let mut st = conn.prepare("SELECT name FROM entities ORDER BY name").unwrap();
            st.query_map([], |r_| r_.get::<_, String>(0)).unwrap().flatten().collect()
        };
        // 日期拒绝：20261013 不入实体表、不入共现端点（源头止血=计数/共现同步断）
        assert!(!names.contains(&"20261013".to_string()), "日期实体拒入库: {names:?}");
        let hit: i64 = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM cooccur WHERE a='20261013' OR b='20261013')",
            [], |r_| r_.get(0)).unwrap();
        assert_eq!(hit, 0, "共现边无日期端点");
        // 锚点放行：工单号裸数字（hex 族实抽）/工单N 前缀/git SHA/CJK 词全在
        for anchor in ["1000001", "工单1000001", "a1b2c3d", "熔断", "防重"] {
            assert!(names.iter().any(|n| n == anchor), "锚点照常入库 {anchor}: {names:?}");
        }
        assert_eq!(r["entities"], serde_json::json!(5), "准入过滤后计数: {r}");
        // 幂等：重跑无漂移（日期不复活）
        let r2 = entities_rebuild_in(&mut conn);
        assert_eq!(r, r2, "重跑结果一致");
    }

    /// 机器名分布报告：三类计数 + top 排序（count 降序并列名字典序）+ 只读零写入
    /// （报告前后 entities 表逐行一致）
    #[test]
    fn entities_machine_name_report_counts_top_and_readonly() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE entities(name TEXT PRIMARY KEY, count INTEGER, \
             space_id TEXT NOT NULL DEFAULT 'default');").unwrap();
        let ins = "INSERT INTO entities(name,count) VALUES(?,?)";
        // 夹具 12 行：date 4 / hex 3 / digits 3 / 可读 2（典型机器名形态）
        for (n, c) in [("20261013", 392), ("20261015", 166), ("2026-10-18", 5), ("2026", 3),
                       ("cafe1001", 351), ("beef123", 20), ("abcdef", 20),
                       ("20263299", 224), ("1000001", 97), ("4000000001", 50),
                       ("熔断", 9), ("order-svc", 7)] {
            conn.execute(ins, rusqlite::params![n, c]).unwrap();
        }
        let snapshot = |conn: &Connection| -> Vec<(String, i64)> {
            let mut st = conn.prepare(
                "SELECT name, count FROM entities ORDER BY name").unwrap();
            st.query_map([], |r_| Ok((r_.get::<_, String>(0)?, r_.get::<_, i64>(1)?)))
                .unwrap().flatten().collect()
        };
        let before = snapshot(&conn);
        let v = entities_machine_name_report_in(&conn);
        assert_eq!(v["total"], serde_json::json!(12), "{v}");
        assert_eq!(v["machine"], serde_json::json!(10), "机器名 10 行（4+3+3）: {v}");
        // date 类：4 行，top 序 392>166>5>3；mentions=566
        assert_eq!(v["date"]["entities"], serde_json::json!(4), "{v}");
        assert_eq!(v["date"]["mentions"], serde_json::json!(566), "{v}");
        assert_eq!(v["date"]["top10"][0]["name"], serde_json::json!("20261013"));
        assert_eq!(v["date"]["top10"][1]["name"], serde_json::json!("20261015"));
        assert_eq!(v["date"]["top10"][3]["name"], serde_json::json!("2026"));
        assert_eq!(v["date"]["top10"].as_array().unwrap().len(), 4, "不足 10 全量出");
        // hex 类：351 居首；并列 20 按名字典序 abcdef < beef123
        assert_eq!(v["hex"]["top10"][0]["name"], serde_json::json!("cafe1001"), "{v}");
        let hex_names: Vec<&str> = v["hex"]["top10"].as_array().unwrap().iter()
            .map(|x| x["name"].as_str().unwrap()).collect();
        assert!(hex_names.iter().position(|n| *n == "abcdef")
            < hex_names.iter().position(|n| *n == "beef123"), "并列名字典序: {hex_names:?}");
        // digits 类：20263299（224）> 1000001（97）> 4000000001（50）
        assert_eq!(v["digits"]["top10"][0]["name"], serde_json::json!("20263299"), "{v}");
        assert_eq!(v["digits"]["top10"][1]["name"], serde_json::json!("1000001"), "{v}");
        // 只读零写入：报告两跑后表内容与报告前逐行一致
        let _ = entities_machine_name_report_in(&conn);
        assert_eq!(snapshot(&conn), before, "报告零写入（表内容零漂移）");
    }

    /// 报告降级：entities 表缺失 → error JSON（不 panic，entities_rebuild 同口径）
    #[test]
    fn entities_machine_name_report_missing_table_degrades() {
        let conn = Connection::open_in_memory().unwrap();
        let v = entities_machine_name_report_in(&conn);
        assert!(v["error"].as_str().unwrap_or_default().contains("entities 不可读"), "{v}");
    }

    /// M14：重建 space 传播（entity/edge 归属=出现它的 chunk 空间集合）+ 计数 + 幂等
    #[test]
    fn entities_rebuild_space_propagation_counts_idempotent() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE chunks(id INTEGER PRIMARY KEY, file TEXT, section TEXT, \
             text TEXT, space_id TEXT NOT NULL DEFAULT 'default');").unwrap();
        let ins = "INSERT INTO chunks(file,section,text,space_id) VALUES(?,?,?,?)";
        // sp_a 两块（熔断/防重 共现两次→n=2），sp_b 一块（熔断/幂等）
        conn.execute(ins, rusqlite::params!["a.md", "", "熔断 防重", "sp_a"]).unwrap();
        conn.execute(ins, rusqlite::params!["a.md", "", "熔断 防重 限流", "sp_a"]).unwrap();
        conn.execute(ins, rusqlite::params!["b.md", "", "熔断 幂等", "sp_b"]).unwrap();
        let r1 = entities_rebuild_in(&mut conn);
        // 计数：4 实体；pairs=截断后落库数（此处 4 对全量落库）
        assert_eq!(r1["entities"], serde_json::json!(4), "{r1}");
        assert_eq!(r1["pairs"], serde_json::json!(4), "{r1}");
        // M14 核心：熔断 count=3、空间并集 sp_a,sp_b；防重 count=2 仅 sp_a
        let (c, sp): (i64, String) = conn.query_row(
            "SELECT count, space_id FROM entities WHERE name='熔断'", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((c, sp.as_str()), (3, "sp_a,sp_b"), "跨空间实体=空间集合并集");
        let (c, sp): (i64, String) = conn.query_row(
            "SELECT count, space_id FROM entities WHERE name='防重'", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((c, sp.as_str()), (2, "sp_a"), "单空间实体=原值形态");
        // 共现边：sp_a 内 (熔断,防重) n=2；sp_b 的 (熔断,幂等) n=1 空间随块
        let (n, sp): (i64, String) = conn.query_row(
            "SELECT n, space_id FROM cooccur WHERE a='熔断' AND b='防重'", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((n, sp.as_str()), (2, "sp_a"));
        // 注：pair 键序=BTreeSet 字节序，查询取序无关形态
        let (n, sp): (i64, String) = conn.query_row(
            "SELECT n, space_id FROM cooccur WHERE (a='熔断' AND b='幂等') OR (a='幂等' AND b='熔断')",
            [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((n, sp.as_str()), (1, "sp_b"));
        // M14 端到端：graph ?space= 对非默认空间非空；并集行两个空间均可见
        let (nodes_a, edges_a) = graph_nodes_edges(&conn, Some(&["sp_a".to_string()][..]));
        let na = names(&nodes_a);
        assert!(na.contains(&"熔断".to_string()) && na.contains(&"防重".to_string())
            && na.contains(&"限流".to_string()) && !na.contains(&"幂等".to_string()), "{na:?}");
        assert_eq!(edges_a.len(), 1, "n>=2 边仅 (熔断,防重)：{edges_a:?}");
        let (nodes_b, _) = graph_nodes_edges(&conn, Some(&["sp_b".to_string()][..]));
        let nb = names(&nodes_b);
        assert!(nb.contains(&"熔断".to_string()) && nb.contains(&"幂等".to_string())
            && !nb.contains(&"防重".to_string()), "并集实体在 sp_b 侧可见：{nb:?}");
        let (nodes_all, _) = graph_nodes_edges(&conn, None);
        assert_eq!(names(&nodes_all).len(), 4, "缺省=全库");
        // 幂等：二跑结果与表内容完全一致
        let r2 = entities_rebuild_in(&mut conn);
        assert_eq!(r1, r2, "重跑结果一致");
        let (c, sp): (i64, String) = conn.query_row(
            "SELECT count, space_id FROM entities WHERE name='熔断'", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((c, sp.as_str()), (3, "sp_a,sp_b"), "重跑无重复/无漂移");
        let rows: i64 = conn.query_row("SELECT COUNT(*) FROM cooccur", [], |r| r.get(0)).unwrap();
        assert_eq!(rows, 4, "重跑不叠行");
    }

    /// M14 兼容：旧形态 3 列派生表直写 + chunks 缺 space_id 列旁路自举库整库按 default
    #[test]
    fn entities_rebuild_legacy_shapes() {
        let mut conn = Connection::open_in_memory().unwrap();
        // 生产定形：conn.rs 迁移后的 3 列派生表（无 ALTER 路径）
        conn.execute_batch(
            "CREATE TABLE entities(name TEXT PRIMARY KEY, count INTEGER, \
             space_id TEXT NOT NULL DEFAULT 'default');
             CREATE TABLE cooccur(a TEXT, b TEXT, n INTEGER, \
             space_id TEXT NOT NULL DEFAULT 'default', PRIMARY KEY(a,b));
             CREATE TABLE chunks(id INTEGER PRIMARY KEY, file TEXT, section TEXT, text TEXT);").unwrap();
        conn.execute("INSERT INTO chunks(file,section,text) VALUES('a.md','','熔断 防重')", []).unwrap();
        let r = entities_rebuild_in(&mut conn);
        assert_eq!(r["entities"], serde_json::json!(2), "{r}");
        let sp: String = conn.query_row(
            "SELECT space_id FROM entities WHERE name='熔断'", [], |r| r.get(0)).unwrap();
        assert_eq!(sp, "default", "chunks 无 space_id 列→整库 default");
        // 旧 2 列存量表（迁移前形态）→ 幂等补列后正常写
        let mut old = Connection::open_in_memory().unwrap();
        old.execute_batch(
            "CREATE TABLE entities(name TEXT PRIMARY KEY, count INTEGER);
             CREATE TABLE cooccur(a TEXT, b TEXT, n INTEGER, PRIMARY KEY(a,b));
             CREATE TABLE chunks(id INTEGER PRIMARY KEY, file TEXT, section TEXT, \
             text TEXT, space_id TEXT NOT NULL DEFAULT 'default');").unwrap();
        old.execute("INSERT INTO chunks(file,section,text,space_id) VALUES('a.md','','熔断','sp_old')", []).unwrap();
        let r = entities_rebuild_in(&mut old);
        assert_eq!(r["entities"], serde_json::json!(1), "{r}");
        let sp: String = old.query_row(
            "SELECT space_id FROM entities WHERE name='熔断'", [], |r| r.get(0)).unwrap();
        assert_eq!(sp, "sp_old", "2 列旧表补列后 space 传播生效");
    }

    /// L17：pairs 返回截断后落库数——201 实体单块 → C(201,2)=20100 对 > 20000 截断
    #[test]
    fn entities_rebuild_pairs_count_is_persisted_not_pretruncate() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE chunks(id INTEGER PRIMARY KEY, file TEXT, section TEXT, text TEXT);").unwrap();
        // [a-z]{2}-svc 双字母组合 201 个（26²=676 取前 201）：C(201,2)=20100 对
        let toks: Vec<String> = (0..201).map(|i| {
            format!("{}{}-svc", (b'a' + (i / 26) as u8) as char, (b'a' + (i % 26)) as u8 as char)
        }).collect();
        conn.execute("INSERT INTO chunks(file,section,text) VALUES('big.md','',?)",
            [&toks.join(" ")]).unwrap();
        let r = entities_rebuild_in(&mut conn);
        assert_eq!(r["entities"], serde_json::json!(201), "{r}");
        assert_eq!(r["pairs"], serde_json::json!(20000),
            "L17：返回截断后落库数（20100 对截断为 20000）：{r}");
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM cooccur", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 20000, "表内容与返回口径一致");
    }

    /// 图谱节点 wiki topic 稳定标签——多 topic 归属取 size 最小（最具体）、
    /// 同 size 按 topic_id 字典序定稳、无 membership 不加字段、space 过滤节点集
    /// 不跨空间泄漏、wiki 双表缺失（fresh 库未重建）降级不阻断
    #[test]
    fn graph_topic_labels_smallest_tie_and_space_isolation() {
        // 降级路径 log_event 解析 data_root，须钉临时 home（防生产目录触碰 +
        // 免同进程他测 pin 的环境竞态，隔离单跑确定性）
        let _g6 = crate::conn::g6_pin_home("kg_graph_topic_labels");
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE entities(name TEXT PRIMARY KEY, count INTEGER, \
             space_id TEXT NOT NULL DEFAULT 'default');
             CREATE TABLE cooccur(a TEXT, b TEXT, n INTEGER, \
             space_id TEXT NOT NULL DEFAULT 'default', PRIMARY KEY(a,b));
             CREATE TABLE wiki_topics(id TEXT PRIMARY KEY, label TEXT NOT NULL, \
             size INTEGER NOT NULL, rebuilt_at TEXT NOT NULL);
             CREATE TABLE wiki_topic_members(topic_id TEXT NOT NULL, entity_name TEXT NOT NULL, \
             PRIMARY KEY(topic_id, entity_name));").unwrap();
        // 实体：熔断 跨空间并集；防重/限流/孤儿 仅 sp_a；重试 仅 sp_b
        let ins_e = "INSERT INTO entities(name,count,space_id) VALUES(?,?,?)";
        conn.execute(ins_e, rusqlite::params!["熔断", 3, "sp_a,sp_b"]).unwrap();
        conn.execute(ins_e, rusqlite::params!["防重", 2, "sp_a"]).unwrap();
        conn.execute(ins_e, rusqlite::params!["限流", 1, "sp_a"]).unwrap();
        conn.execute(ins_e, rusqlite::params!["孤儿", 1, "sp_a"]).unwrap();
        conn.execute(ins_e, rusqlite::params!["重试", 1, "sp_b"]).unwrap();
        // 主题夹具（口径同 conn.rs wiki_topics_rebuild：label=成员内中心实体，size=成员数）：
        // 防重/限流 双属 t_big(4)+t_small(2) 取小；熔断/重试 局 t1/t2 同 size3 按 id 字典序；
        // 孤儿 无 membership
        let ins_t = "INSERT INTO wiki_topics(id,label,size,rebuilt_at) VALUES(?,?,?,datetime('now'))";
        conn.execute(ins_t, rusqlite::params!["t_big", "熔断", 4]).unwrap();
        conn.execute(ins_t, rusqlite::params!["t_small", "防重", 2]).unwrap();
        conn.execute(ins_t, rusqlite::params!["t1", "重试", 3]).unwrap();
        conn.execute(ins_t, rusqlite::params!["t2", "限流", 3]).unwrap();
        let ins_m = "INSERT INTO wiki_topic_members(topic_id,entity_name) VALUES(?,?)";
        for (t, e) in [("t_big", "熔断"), ("t_big", "防重"), ("t_big", "限流"), ("t_big", "重试"),
                       ("t_small", "防重"), ("t_small", "限流"),
                       ("t1", "熔断"), ("t1", "重试"), ("t2", "熔断"), ("t2", "重试")] {
            conn.execute(ins_m, rusqlite::params![t, e]).unwrap();
        }
        let topic_of = |nodes: &[serde_json::Value], name: &str| -> Option<String> {
            nodes.iter().find(|n| n["name"].as_str() == Some(name))
                .and_then(|n| n["topic"].as_str().map(String::from))
        };
        // 全库视图：双属取最小 topic、同 size 并局按 topic_id 字典序、无 membership 无字段
        let (nodes, _) = graph_nodes_edges(&conn, None);
        assert_eq!(topic_of(&nodes, "防重").as_deref(), Some("防重"), "双属取 size 最小（最具体）");
        assert_eq!(topic_of(&nodes, "限流").as_deref(), Some("防重"), "t_small(2) 压过 t_big(4)/t2(3)");
        assert_eq!(topic_of(&nodes, "熔断").as_deref(), Some("重试"), "同 size 并局按 topic_id 字典序取 t1");
        assert_eq!(topic_of(&nodes, "重试").as_deref(), Some("重试"), "同 size 并局按 topic_id 字典序取 t1");
        assert!(topic_of(&nodes, "孤儿").is_none(), "无 membership 不加 topic 字段");
        // sp_a 视图：sp_b 专属实体（重试）及其标签不泄漏进节点集
        let (nodes_a, _) = graph_nodes_edges(&conn, Some(&["sp_a".to_string()][..]));
        let na = names(&nodes_a);
        assert!(!na.contains(&"重试".to_string()), "space 过滤不含 sp_b 专属实体：{na:?}");
        assert_eq!(topic_of(&nodes_a, "防重").as_deref(), Some("防重"));
        assert!(topic_of(&nodes_a, "孤儿").is_none());
        // sp_b 视图：仅 熔断/重试 在席（wiki topics 为跨空间全局层，按实体名 join 照常带标签）
        let (nodes_b, _) = graph_nodes_edges(&conn, Some(&["sp_b".to_string()][..]));
        let nb = names(&nodes_b);
        assert!(nb.contains(&"熔断".to_string()) && nb.contains(&"重试".to_string()), "{nb:?}");
        assert!(!nb.contains(&"防重".to_string()), "sp_a 专属实体不泄漏：{nb:?}");
        assert_eq!(topic_of(&nodes_b, "熔断").as_deref(), Some("重试"));
        // wiki 双表缺失（fresh 库未跑 rebuild）→ 降级无 topic 字段，图谱不阻断
        let bare = Connection::open_in_memory().unwrap();
        bare.execute_batch(
            "CREATE TABLE entities(name TEXT PRIMARY KEY, count INTEGER, \
             space_id TEXT NOT NULL DEFAULT 'default');
             INSERT INTO entities(name,count) VALUES('熔断',1);").unwrap();
        let (nodes_bare, _) = graph_nodes_edges(&bare, None);
        assert!(nodes_bare.iter().all(|n| n["topic"].is_null()), "双表缺失降级无 topic 字段");
    }
}

// ═══ （审计 /， 范式推广）：kg 域 panic 面降级回归 ═══
// kernel.db 打不开（锁死/损坏/盘故障）时 graph_api/ontology_api/entity_detail/
// entities_rebuild/detect_communities 原以 expect/unwrap panic 断连（axum 无
// CatchPanic，前端只见网络错）——现统一降级 JSON/空结果。env 纪律：全程持
// ST_HOME_TEST_LOCK（log_event 经 data_root 解析需钉 ST_HOME 防 G6 守卫）+
// ST_KERNEL_DB 指不可创建路径触发 open 失败。
#[cfg(test)]
pub(crate) mod r4_panic_surface_tests {
    use super::*;
    use crate::uuid_v4;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    /// RAII 守卫（W5Env Drop 清场纪律）：持锁全程 + Drop 时摘 ST_KERNEL_DB——
    /// env 是进程级粘性，assert 中途 panic 也不得把坏路径漏给后续测试
    /// （首轮实测：摘除遗漏导致 api_mem 侧夹具 Connection:open 解析到坏路径）。
    /// S4 测试卫生：pub(crate) 化供跨模块复用（related.rs r4 claims 句级管道
    /// 开库失败测试改用本守卫，替内联 set_var/remove_var——被测函数中途 panic
    /// 也不漏 env）；api_mem.rs r4 links 同款改造属 S2 并行域，由对应模块负责
    pub(crate) struct R4Env {
        _g: std::sync::MutexGuard<'static, ()>,
        dir: std::path::PathBuf,
    }
    impl Drop for R4Env {
        fn drop(&mut self) {
            std::env::remove_var("ST_KERNEL_DB");
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// 钉 ST_HOME + ST_KERNEL_DB 指向不可创建路径（父目录不存在 → open 必败）
    pub(crate) fn pin_broken_kernel(tag: &str) -> R4Env {
        let g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_r4kg_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        std::env::set_var("ST_KERNEL_DB", dir.join("nodir").join("kernel.db").to_str().unwrap());
        R4Env { _g: g, dir }
    }

    /// 钉 ST_HOME + ST_KERNEL_DB 指向已有空库（缺表降级场景用）
    pub(crate) fn pin_kernel_at(tag: &str, sub: &str) -> R4Env {
        let g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_r4kg_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        std::env::set_var("ST_KERNEL_DB", dir.join(sub).to_str().unwrap());
        R4Env { _g: g, dir }
    }

    /// ontology_api 返回 Response 化后的取体助手（body_of 同型）
    async fn onto_body(r: axum::response::Response) -> (axum::http::StatusCode, serde_json::Value) {
        let status = r.status();
        let v = serde_json::from_slice(
            &axum::body::to_bytes(r.into_body(), usize::MAX).await.unwrap()).unwrap();
        (status, v)
    }

    #[tokio::test]
    async fn r4_graph_api_open_failure_returns_error_json() {
        let _env = pin_broken_kernel("graph");
        let q = std::collections::HashMap::<String, String>::new();
        let Json(v) = graph_api(axum::extract::Query(q)).await;
        assert_eq!(v["error"].as_str().unwrap_or_default(), "kernel.db 不可用",
            "graph_api 开库失败须降级 JSON（原 expect panic 断连）: {v}");
    }

    #[tokio::test]
    async fn r4_ontology_api_open_failure_returns_error_json() {
        let _env = pin_broken_kernel("onto");
        // 签名加身份参数（root 形态锚——无身份头）
        let (st, v) = onto_body(ontology_api(axum::http::HeaderMap::new(),
            axum::http::Uri::default()).await).await;
        assert_eq!(st, axum::http::StatusCode::OK, "降级 JSON 走 200 形状: {v}");
        assert_eq!(v["error"].as_str().unwrap_or_default(), "kernel.db 不可用",
            "ontology_api 开库失败须降级 JSON（原 unwrap panic 断连）: {v}");
    }

    /// fresh 库无 kg_relations 表：统计降级 0，词表本体（文件源）照常返回
    #[tokio::test]
    async fn r4_ontology_api_missing_table_degrades_stats_keeps_ontology() {
        let env = pin_kernel_at("tbl", "kernel.db");
        Connection::open(env.dir.join("kernel.db")).unwrap()
            .execute_batch("CREATE TABLE other(x);").unwrap();
        let (_, v) = onto_body(ontology_api(axum::http::HeaderMap::new(),
            axum::http::Uri::default()).await).await;
        assert!(v.get("error").is_none(), "表缺失属降级非错误: {v}");
        assert!(v["ontology"]["relations"].as_object().is_some(),
            "词表本体须照常返回: {v}");
        assert_eq!(v["relation_rows"]["mapped"], serde_json::json!(0), "{v}");
        assert_eq!(v["relation_rows"]["unmapped"], serde_json::json!(0), "{v}");
    }

    #[test]
    fn r4_entity_detail_open_failure_returns_error_json() {
        let _env = pin_broken_kernel("detail");
        let v = entity_detail("任意实体");
        assert_eq!(v["error"].as_str().unwrap_or_default(), "kernel.db 不可用",
            "entity_detail（/api/entity_detail 面）开库失败须降级 JSON: {v}");
    }

    #[test]
    fn r4_entities_rebuild_open_failure_degrades_to_error_json() {
        let _env = pin_broken_kernel("rebuild");
        let v = entities_rebuild();
        assert_eq!(v["error"].as_str().unwrap_or_default(), "kernel.db 不可用",
            "entities_rebuild（队列任务/CLI 面）开库失败须降级 JSON: {v}");
        assert_eq!(v["entities"], serde_json::json!(0), "展示口径键不缺位: {v}");
        assert_eq!(v["pairs"], serde_json::json!(0), "{v}");
    }

    #[test]
    fn r4_detect_communities_open_failure_degrades_to_empty() {
        let _env = pin_broken_kernel("comm");
        assert!(detect_communities().is_empty(),
            "detect_communities 开库失败须降级空结果（W5/B6 先例，原 expect panic）");
    }

    // ═══ （兼容行为）：体内 prepare/execute unwrap 族收口——缺表/异形表场景 ═══
    // 已收口 Connection:open 五处；本批补体内 SQL 面（fresh 库未建派生表/
    // chunks 缺失/异形存量表原 panic，现降级 JSON/空结果 + log_event warn）

    /// fresh 库缺 chunks 表：entities_rebuild 降级错误 JSON（原 prepare.unwrap
    /// panic 杀队列任务/CLI 线程），错误指向缺失环节可诊断、展示口径键不缺位
    #[test]
    fn s4_entities_rebuild_missing_chunks_table_degrades_to_error_json() {
        let env = pin_kernel_at("notbl", "kernel.db");
        Connection::open(env.dir.join("kernel.db")).unwrap()
            .execute_batch("CREATE TABLE other(x);").unwrap();
        let v = entities_rebuild();
        assert!(v["error"].as_str().unwrap_or_default().contains("chunks"),
            "错误须指向缺失环节（可诊断）: {v}");
        assert_eq!(v["entities"], serde_json::json!(0), "展示口径键不缺位: {v}");
        assert_eq!(v["pairs"], serde_json::json!(0), "{v}");
    }

    /// graph_api：fresh 库缺 entities/cooccur 派生表——降级空集不 panic（原
    /// graph_nodes_edges prepare.unwrap 直达 HTTP 面 panic 断连）
    #[tokio::test]
    async fn s4_graph_api_missing_derived_tables_degrades_to_empty() {
        let env = pin_kernel_at("graph2", "kernel.db");
        Connection::open(env.dir.join("kernel.db")).unwrap()
            .execute_batch("CREATE TABLE other(x);").unwrap();
        let q = std::collections::HashMap::<String, String>::new();
        let Json(v) = graph_api(axum::extract::Query(q)).await;
        assert_eq!(v["nodes"], serde_json::json!([]), "缺表降级空集: {v}");
        assert_eq!(v["edges"], serde_json::json!([]), "{v}");
    }

    /// detect_communities：异形存量 cooccur 缺 n 列（建表 IF NOT EXISTS 不修形）——
    /// 降级空结果不 panic（原 prepare.unwrap）
    #[test]
    fn s4_detect_communities_malformed_cooccur_degrades_to_empty() {
        let env = pin_kernel_at("comm2", "kernel.db");
        Connection::open(env.dir.join("kernel.db")).unwrap()
            .execute_batch(
                "CREATE TABLE entities(name TEXT PRIMARY KEY, count INTEGER);
                 CREATE TABLE cooccur(a TEXT, b TEXT);").unwrap();
        assert!(detect_communities().is_empty(), "缺列降级空结果不 panic");
    }

    /// entity_detail：kg-only 形态（kg_entities 有行、kg_relations 缺表）——
    /// related_entities 车道级降级不 panic（原 prepare.unwrap），实体本体照常返回
    #[test]
    fn s4_entity_detail_missing_kg_relations_no_panic() {
        let env = pin_kernel_at("detail2", "kernel.db");
        let c = Connection::open(env.dir.join("kernel.db")).unwrap();
        c.execute_batch(
            "CREATE TABLE kg_entities(name TEXT PRIMARY KEY, type TEXT, desc TEXT);").unwrap();
        c.execute("INSERT INTO kg_entities(name) VALUES('甲')", []).unwrap();
        drop(c);
        let v = entity_detail("甲");
        assert!(v.get("error").is_none(), "缺表属车道降级非错误: {v}");
        assert_eq!(v["count"], serde_json::json!(0), "kg-only 实体计 0（P1-1 口径）: {v}");
        assert_eq!(v["related"], serde_json::json!([]), "关系车道降级空: {v}");
    }
}

// ═══ ：ontology/graph_bridges 身份分支（kg 域）═══
// 回归测试：身份 403（红=修复前 200 全库词表/图谱桥）；root 对照锚（形状不变）。
#[cfg(test)]
mod i2_kg_global_guard_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;
    use crate::uuid_v4;

    /// 钉 ST_HOME + 身份 key（edi2/editor/[alpha]）+ 最小库（ontology 统计降级路径）
    fn fx(tag: &str) -> (std::sync::MutexGuard<'static, ()>, std::path::PathBuf) {
        let lock = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_i2kg_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        Connection::open(dir.join("kernel.db")).unwrap().execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE cooccur(a TEXT, b TEXT, n INTEGER);").unwrap();
        std::fs::write(dir.join("remote_access.json"),
            r#"{"enabled":true,"users":{"edi2":{"key":"k_i2_kg","role":"editor","spaces":["alpha"],"enabled":true}}}"#
        ).unwrap();
        (lock, dir)
    }

    fn id_headers() -> axum::http::HeaderMap {
        let mut h = axum::http::HeaderMap::new();
        h.insert("x-shutong-key", axum::http::HeaderValue::from_static("k_i2_kg"));
        h
    }

    async fn body_of(r: axum::response::Response) -> (axum::http::StatusCode, serde_json::Value) {
        let st = r.status();
        let v = serde_json::from_slice(
            &axum::body::to_bytes(r.into_body(), usize::MAX).await.unwrap()).unwrap();
        (st, v)
    }

    /// ontology：身份 403（红=修复前白名单可达 200 全库词表）；root 对照 200 词表
    #[tokio::test]
    async fn i2_ontology_denied_for_identity_root_unchanged() {
        let (_g, _dir) = fx("onto");
        let (st, v) = body_of(ontology_api(id_headers(), axum::http::Uri::default()).await).await;
        assert_eq!(st, axum::http::StatusCode::FORBIDDEN, "身份 key 须 403: {v}");
        assert!(v["error"].as_str().unwrap_or("").contains("跨空间全局层"), "可读文案: {v}");
        // root 对照（兼容锚）
        let (st2, v2) = body_of(ontology_api(axum::http::HeaderMap::new(),
            axum::http::Uri::default()).await).await;
        assert_eq!(st2, axum::http::StatusCode::OK, "root 照常可读: {v2}");
        assert!(v2["ontology"]["relations"].as_object().is_some(), "词表本体保留: {v2}");
    }

    #[test]
    fn t32_canonicalize_relation_type_maps_aliases() {
        let onto = load_ontology();
        assert_eq!(canonicalize_relation_type(&onto, "depends on"), "DEPENDS_ON");
        assert_eq!(canonicalize_relation_type(&onto, "caused_by"), "CAUSES");
        assert_eq!(canonicalize_relation_type(&onto, "custom_rel"), "custom_rel");
    }

    /// graph_bridges：身份 403（红=修复前 200 图谱桥实体）；root 对照 200 空桥数组
    #[tokio::test]
    async fn i2_graph_bridges_denied_for_identity_root_unchanged() {
        let (_g, _dir) = fx("gb");
        let (st, v) = body_of(graph_bridges_api(id_headers(),
            axum::http::Uri::default()).await).await;
        assert_eq!(st, axum::http::StatusCode::FORBIDDEN, "身份 key 须 403: {v}");
        assert!(v["error"].as_str().unwrap_or("").contains("跨空间全局层"), "可读文案: {v}");
        // root 对照（兼容锚）：空 cooccur → 空桥数组 200
        let (st2, v2) = body_of(graph_bridges_api(axum::http::HeaderMap::new(),
            axum::http::Uri::default()).await).await;
        assert_eq!(st2, axum::http::StatusCode::OK, "root 照常可读: {v2}");
        assert_eq!(v2.as_array().map(Vec::len), Some(0), "空桥数组形状: {v2}");
    }
}

// ═══ ：GET 通道多空间注入——/api/graph（entity_search 消费端）═══
// 红=现状：?space=alpha,beta 按字面单值 instr 匹配零命中；/mcp dispatch GET 注入
// 首授权空间。目标：逗号多空间逐空间 instr OR 并集；单空间/缺省全库零变化。
#[cfg(test)]
mod g4_graph_multi_space_tests {
    use super::*;
    use crate::uuid_v4;

    struct G4KEnv { _g: std::sync::MutexGuard<'static, ()>, dir: std::path::PathBuf }
    impl Drop for G4KEnv {
        fn drop(&mut self) {
            // ST_KERNEL_DB 优先于 ST_HOME（conn.rs kernel_db）——不摘则泄漏给后续
            // 只设 ST_HOME 的夹具（lib.rs X1Env Drop 同款纪律）
            std::env::remove_var("ST_KERNEL_DB");
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
    fn fx(tag: &str) -> G4KEnv {
        let g = crate::rules_api::ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_g4k_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        std::env::set_var("ST_KERNEL_DB", dir.join("kernel.db").to_str().unwrap());
        G4KEnv { _g: g, dir }
    }
    fn qmap(pairs: &[(&str, &str)]) -> std::collections::HashMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    /// 显式双空间：两空间实体均命中（红=字面串零命中空集）；单空间/缺省零变化锚。
    #[tokio::test]
    async fn g4_graph_explicit_multi_space_union() {
        let fx = fx("gm");
        let dir = fx.dir.clone();
        Connection::open(dir.join("kernel.db")).unwrap().execute_batch(
            "CREATE TABLE entities(name TEXT PRIMARY KEY, count INTEGER DEFAULT 0,
               space_id TEXT NOT NULL DEFAULT 'default');
             CREATE TABLE cooccur(a TEXT, b TEXT, n INTEGER DEFAULT 2);
             INSERT INTO entities(name,count,space_id) VALUES
               ('alpha实体',9,'alpha'),('beta实体',7,'beta'),('gamma实体',5,'gamma');").unwrap();
        // 双空间并集
        let Json(v) = graph_api(axum::extract::Query(qmap(&[("space", "alpha,beta")]))).await;
        let names: Vec<&str> = v["nodes"].as_array().map(|a| a.iter()
            .filter_map(|n| n["name"].as_str()).collect()).unwrap_or_default();
        assert!(names.contains(&"alpha实体") && names.contains(&"beta实体") && !names.contains(&"gamma实体"),
            "逗号双空间实体并集、第三空间不泄（红=字面串零命中）: {names:?}");
        // 单空间零变化锚
        let Json(v2) = graph_api(axum::extract::Query(qmap(&[("space", "alpha")]))).await;
        let names2: Vec<&str> = v2["nodes"].as_array().map(|a| a.iter()
            .filter_map(|n| n["name"].as_str()).collect()).unwrap_or_default();
        assert_eq!(names2, vec!["alpha实体"], "显式单空间零变化: {names2:?}");
        // 缺省零变化锚：全库
        let Json(v3) = graph_api(axum::extract::Query(qmap(&[]))).await;
        assert_eq!(v3["nodes"].as_array().unwrap().len(), 3, "缺省全库零变化: {v3}");
    }

    /// 多空间归属实体（space_id 逗号集合形态，M14 后成员归属匹配）在多空间查询下
    /// 不重复出现（IN/OR 并集去重锚）。
    #[tokio::test]
    async fn g4_graph_multi_home_entity_dedup() {
        let fx = fx("gd");
        let dir = fx.dir.clone();
        Connection::open(dir.join("kernel.db")).unwrap().execute_batch(
            "CREATE TABLE entities(name TEXT PRIMARY KEY, count INTEGER DEFAULT 0,
               space_id TEXT NOT NULL DEFAULT 'default');
             CREATE TABLE cooccur(a TEXT, b TEXT, n INTEGER DEFAULT 2);
             INSERT INTO entities(name,count,space_id) VALUES
               ('跨空间实体',9,'alpha,beta'),('alpha实体',7,'alpha');").unwrap();
        let Json(v) = graph_api(axum::extract::Query(qmap(&[("space", "alpha,beta")]))).await;
        let names: Vec<&str> = v["nodes"].as_array().map(|a| a.iter()
            .filter_map(|n| n["name"].as_str()).collect()).unwrap_or_default();
        assert_eq!(names.iter().filter(|n| **n == "跨空间实体").count(), 1,
            "多归属实体不重复（红=OR 拼接不去重）: {names:?}");
        assert!(names.contains(&"alpha实体"), "{names:?}");
    }
}

// ═══ topics 迭代（已确认， 机器名治理）：═══
// 社区构图排除机器名实体节点——纯 hex≥6/纯数字/防御性 date 不参与社区划分
// （community_node_excluded），实体本体/检索面零变化。夹具全走
// detect_communities_in 内存连接（零 env 面，免 ST_HOME 竞态；edges 装载失败
// 降级路径已由 r4/s4 域覆盖）。注意：size 并列社区的输出序由 groups HashMap
// 迭代序派生（改前既有行为，同进程两实例种子不同），断言一律按成员集定位。
#[cfg(test)]
mod community_machine_exclusion_tests {
    use super::*;

    /// 内存共现图夹具：detect_communities_edges 自建表，直接插边
    fn comm_conn(edges: &[(&str, &str, i64)]) -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE entities(name TEXT PRIMARY KEY, count INTEGER);
             CREATE TABLE cooccur(a TEXT, b TEXT, n INTEGER, PRIMARY KEY(a,b));").unwrap();
        let ins = "INSERT INTO cooccur(a,b,n) VALUES(?,?,?)";
        for (a, b, n) in edges {
            conn.execute(ins, rusqlite::params![a, b, n]).unwrap();
        }
        conn
    }

    /// 全社区 members+hubs 平铺（排除断言用）
    fn all_names(comms: &[serde_json::Value]) -> Vec<String> {
        let mut out = vec![];
        for c in comms {
            for key in ["hubs", "members"] {
                if let Some(arr) = c[key].as_array() {
                    out.extend(arr.iter().filter_map(|v| v.as_str().map(String::from)));
                }
            }
        }
        out
    }

    /// 规范形（size 并列社区输出序不定——按成员集定位）：排序后「成员集|hubs JSON」串
    fn canon(comms: &[serde_json::Value]) -> Vec<String> {
        let mut keys: Vec<String> = comms.iter().map(|c| {
            let mut ms: Vec<&str> = c["members"].as_array().unwrap().iter()
                .filter_map(|v| v.as_str()).collect();
            ms.sort();
            format!("{}|{}", ms.join(","), serde_json::to_string(&c["hubs"]).unwrap())
        }).collect();
        keys.sort();
        keys
    }

    /// 仅由机器名组成的三角形不应形成主题。
    #[test]
    fn machine_nodes_excluded_from_members_and_hubs() {
        let conn = comm_conn(&[
            // 可读三角 A
            ("熔断", "防重", 5), ("熔断", "限流", 5), ("防重", "限流", 5),
            // 可读三角 B
            ("校验", "归档", 4), ("校验", "分片", 4), ("归档", "分片", 4),
            // 机器名桥：hex 连 A、数字连 B（改前形态会粘簇并占 hubs）
            ("cafe1001", "熔断", 9), ("cafe1001", "校验", 9),
            ("1000001", "防重", 4), ("1000001", "归档", 4),
            // 纯机器名三角
            ("cafe2002", "beef3003", 3), ("cafe2002", "face4004", 3), ("beef3003", "face4004", 3),
        ]);
        let comms = detect_communities_in(&conn);
        assert_eq!(comms.len(), 2, "机器名端点边全弃：恰剩两个可读三角社区: {comms:?}");
        let names = all_names(&comms);
        for m in ["cafe1001", "1000001", "cafe2002", "beef3003", "face4004"] {
            assert!(!names.contains(&m.to_string()), "机器名 {m} 不入 members/hubs: {names:?}");
        }
        for r in ["熔断", "防重", "限流", "校验", "归档", "分片"] {
            assert!(names.contains(&r.to_string()), "可读实体 {r} 照常在社区: {names:?}");
        }
        let mut sizes: Vec<u64> = comms.iter().map(|c| c["size"].as_u64().unwrap()).collect();
        sizes.sort();
        assert_eq!(sizes, vec![3, 3], "两可读三角 size=3（孤立可读小社区自然浮现）: {sizes:?}");
    }

    /// 零回归锚：纯可读图（无机器名节点）划分与排除前一致——过滤为零操作，
    /// 标签传播/hubs 度序/确定性全不变（三角 hubs 度并列名字典序、星形中心度 3
    /// hubs 首、同图重跑规范形一致）
    #[test]
    fn readable_only_graph_partition_unchanged() {
        let conn = comm_conn(&[
            // 三角：全度 2 → hubs=成员名字典序（熔 U+7194 < 防 U+9632 < 限 U+9650）
            ("熔断", "防重", 5), ("熔断", "限流", 5), ("防重", "限流", 5),
            // 星形：中心校验度 3 hubs 首；叶度 1 名字典序（分 U+5206 < 归 U+5F52 < 快 U+5FEB）
            ("校验", "归档", 4), ("校验", "分片", 4), ("校验", "快照", 4),
        ]);
        let comms = detect_communities_in(&conn);
        assert_eq!(comms.len(), 2, "两连通分量两社区: {comms:?}");
        let tri = comms.iter().find(|c| c["members"].as_array().unwrap().iter()
            .any(|m| m.as_str() == Some("熔断"))).expect("三角社区在");
        assert_eq!(tri["hubs"], serde_json::json!(["熔断", "防重", "限流"]),
            "三角 hubs 度并列按名字典序（零回归锚）: {tri:?}");
        let star = comms.iter().find(|c| c["members"].as_array().unwrap().iter()
            .any(|m| m.as_str() == Some("校验"))).expect("星形社区在");
        assert_eq!(star["hubs"], serde_json::json!(["校验", "分片", "归档", "快照"]),
            "星形 hubs 度降序+名字典序（零回归锚）: {star:?}");
        let again = detect_communities_in(&conn);
        assert_eq!(canon(&comms), canon(&again), "同图重跑规范形一致（确定性）");
    }

    /// 桥接形态行为说明锚（预期内行为变化）：改前 hex 桥以高权重边把两个可读三角
    /// 粘成单社区；排除后桥边弃用，两三角各自独立。
    #[test]
    fn machine_bridge_split_is_expected_behavior_change() {
        let conn = comm_conn(&[
            ("熔断", "防重", 5), ("熔断", "限流", 5), ("防重", "限流", 5),
            ("校验", "归档", 5), ("校验", "分片", 5), ("归档", "分片", 5),
            // 高权重机器名桥（改前足以粘合两三角为单社区）
            ("cafe1001", "熔断", 9), ("cafe1001", "校验", 9),
        ]);
        let comms = detect_communities_in(&conn);
        assert_eq!(comms.len(), 2, "桥边弃用后两三角各自独立成社区（改前=单合并社区）: {comms:?}");
        let names = all_names(&comms);
        assert!(!names.contains(&"cafe1001".to_string()), "hex 桥不入社区: {names:?}");
        assert_eq!(canon(&comms), vec![
            "分片,归档,校验|[\"分片\",\"归档\",\"校验\"]".to_string(),
            "熔断,防重,限流|[\"熔断\",\"防重\",\"限流\"]".to_string(),
        ], "两三角社区形态锁死: {comms:?}");
    }

    /// 全机器名图 → 边全弃 → 空结果（不产生机器名社区）；date/四位年份端点
    /// 防御性排除锚（准入面 entity_name_is_date 拦新，此处证存量/直插防御）
    #[test]
    fn all_machine_graph_yields_empty_and_date_defensive() {
        let conn = comm_conn(&[
            ("cafe2002", "beef3003", 3), ("cafe2002", "face4004", 3), ("beef3003", "face4004", 3),
            ("1000001", "4000000001", 2),
        ]);
        assert!(detect_communities_in(&conn).is_empty(), "全机器名图零社区（构图排除后无可见节点）");
        let conn2 = comm_conn(&[
            ("熔断", "防重", 5), ("熔断", "限流", 5), ("防重", "限流", 5),
            ("20261018", "熔断", 9), ("2026", "防重", 9),
        ]);
        let comms = detect_communities_in(&conn2);
        assert_eq!(comms.len(), 1, "date/年份端点边弃用，可读三角照常成社区: {comms:?}");
        let names = all_names(&comms);
        assert!(!names.contains(&"20261018".to_string()) && !names.contains(&"2026".to_string()),
            "date/四位年份防御性不入社区: {names:?}");
    }

    /// 排除对象边界锚：此处排除集=机器名三类（hex≥6/纯数字/date）——
    /// entity_label_readable 的其余不可读形态（路径分隔符/纯符号）不属机器名，
    /// 不排除、仍可参与社区划分（设计排除对象口径；可读判定全量语义由 conn.rs
    /// 纯函数矩阵覆盖）
    #[test]
    fn exclusion_scope_is_machine_names_only() {
        assert!(community_node_excluded("cafe1001") && community_node_excluded("1000001")
            && community_node_excluded("20261018") && community_node_excluded("2026"),
            "机器名三类在排除集");
        assert!(!community_node_excluded("abcde") && !community_node_excluded("熔断")
            && !community_node_excluded("index-svc") && !community_node_excluded(""),
            "可读名/5 位短 hex/空串不在排除集");
        assert!(!community_node_excluded("a/b") && !community_node_excluded("___"),
            "路径分隔符/纯符号形态不可读但不属机器名——不在机器名排除集");
    }

    #[test]
    fn t61_validate_relation_typed_and_entity_slim_respect_space() {
        let onto = serde_json::json!({
            "relations": {
                "depends_on": {"allow": [["service", "service"], ["service", "db"]]}
            }
        });
        let ok = validate_relation_typed(&onto, "depends_on", "api", "service", "pg", "db");
        assert!(ok.is_empty(), "valid typed relation should have no issues: {ok:?}");
        let bad = validate_relation_typed(&onto, "depends_on", "api", "service", "bob", "person");
        assert!(bad.iter().any(|i| i["code"] == "allow-mismatch"), "{bad:?}");
        let untyped = validate_relation_typed(&onto, "depends_on", "api", "", "pg", "");
        assert!(untyped.iter().any(|i| i["code"] == "untyped-entities"), "{untyped:?}");

        let mut k = Connection::open_in_memory().unwrap();
        let m = Connection::open_in_memory().unwrap();
        k.execute_batch(
            "CREATE TABLE kg_entities(name TEXT PRIMARY KEY, space_id TEXT, pagerank REAL DEFAULT 0, first_seen TEXT DEFAULT '', archived INTEGER DEFAULT 0, merged_into TEXT DEFAULT '');
             CREATE TABLE kg_relations(a TEXT, b TEXT, type TEXT, source TEXT, weight REAL, invalid_at TEXT DEFAULT '', valid_from TEXT DEFAULT '', invalidated_by TEXT DEFAULT '', PRIMARY KEY(a,b,type,source));
             CREATE TABLE cooccur(a TEXT, b TEXT, n INTEGER, PRIMARY KEY(a,b));
             CREATE TABLE kg_meta(key TEXT PRIMARY KEY, value TEXT);
             INSERT INTO kg_entities VALUES ('AuthService', 'work', 0.9, '2026-01-01', 0, '');
             INSERT INTO kg_entities VALUES ('auth_service', 'work', 0.2, '2026-01-02', 0, '');
             INSERT INTO kg_entities VALUES ('auth-service', 'personal', 0.5, '2026-01-02', 0, '');
             INSERT INTO kg_relations VALUES ('auth_service', 'pg', 'depends_on', 'self', 1.0, '', '', '');"
        ).unwrap();
        m.execute_batch(
            "CREATE TABLE audit_log(id INTEGER PRIMARY KEY AUTOINCREMENT, ts TEXT, user TEXT, action TEXT, target_id TEXT, details TEXT);"
        ).unwrap();

        let plan = kg_entity_slim_plan(&k, None, 20);
        assert_eq!(plan.len(), 1, "must only merge within same space: {plan:?}");
        assert_eq!(plan[0]["from"], "auth_service");
        assert_eq!(plan[0]["to"], "AuthService");

        let pairs = vec![("auth_service".into(), "AuthService".into(), "work".into())];
        let res = kg_entity_slim_apply(&mut k, &m, &pairs, "owner").unwrap();
        assert_eq!(res["merged"], 1);
        let rel_a: String = k.query_row("SELECT a FROM kg_relations", [], |r| r.get(0)).unwrap();
        assert_eq!(rel_a, "AuthService");
        let arch: i64 = k.query_row("SELECT archived FROM kg_entities WHERE name='auth_service'", [], |r| r.get(0)).unwrap();
        assert_eq!(arch, 1);
    }

    #[test]
    fn kg_entity_slim_plan_counted_reports_full_total_when_truncated() {
        let k = Connection::open_in_memory().unwrap();
        k.execute_batch(
            "CREATE TABLE kg_entities(name TEXT PRIMARY KEY, space_id TEXT, pagerank REAL DEFAULT 0, first_seen TEXT DEFAULT '', archived INTEGER DEFAULT 0, merged_into TEXT DEFAULT '');
             INSERT INTO kg_entities VALUES ('AuthService', 'work', 0.9, '2026-01-01', 0, '');
             INSERT INTO kg_entities VALUES ('auth_service', 'work', 0.2, '2026-01-02', 0, '');
             INSERT INTO kg_entities VALUES ('OrderApi', 'work', 0.9, '2026-01-01', 0, '');
             INSERT INTO kg_entities VALUES ('order-api', 'work', 0.2, '2026-01-02', 0, '');
             INSERT INTO kg_entities VALUES ('UserStore', 'work', 0.9, '2026-01-01', 0, '');
             INSERT INTO kg_entities VALUES ('user_store', 'work', 0.2, '2026-01-02', 0, '');"
        ).unwrap();
        let (plan, total_candidates) = kg_entity_slim_plan_counted(&k, Some("work"), 1);
        assert_eq!(plan.len(), 1);
        assert_eq!(total_candidates, 3);
        assert!(total_candidates > plan.len());
    }

    #[test]
    fn query_kg_edges_bitemporal_and_legacy_schema() {
        // Full bi-temporal schema with valid_from / invalid_at / desc / invalidated_by.
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE kg_relations(
                a TEXT, b TEXT, type TEXT, source TEXT, weight REAL,
                invalid_at TEXT NOT NULL DEFAULT '',
                desc TEXT NOT NULL DEFAULT '',
                valid_from TEXT NOT NULL DEFAULT '',
                invalidated_by TEXT NOT NULL DEFAULT ''
            );
            INSERT INTO kg_relations VALUES
                ('AuthService', 'Postgres', 'depends_on', 's1', 2.0, '', 'primary db', '2025-06-01T00:00:00Z', ''),
                ('AuthService', 'Redis', 'caches_in', 's2', 1.5, '2026-02-01T00:00:00Z', 'retired cache', '2025-01-01T00:00:00Z', 'mem-9'),
                ('Gateway', 'AuthService', 'routes_to', 's3', 1.0, '', 'future edge', '2026-06-01T00:00:00Z', '');"
        ).unwrap();

        let all = query_kg_edges(&conn, "AuthService", None);
        assert_eq!(all.len(), 3);
        // Active edges (empty invalid_at) sort before invalidated edges, then by weight DESC.
        assert_eq!(all[0]["b"], "Postgres");
        assert_eq!(all[1]["a"], "Gateway");
        assert_eq!(all[2]["b"], "Redis");
        assert_eq!(all[2]["invalidated_by"], "mem-9");

        // At 2026-01-01, Redis is still valid (invalidated 2026-02-01) and Gateway is not yet born (2026-06-01).
        let as_of_jan = query_kg_edges(&conn, "AuthService", Some("2026-01-01T00:00:00Z"));
        assert_eq!(as_of_jan.len(), 2);
        let targets: Vec<&str> = as_of_jan.iter().map(|e| e["b"].as_str().unwrap()).collect();
        assert_eq!(targets, vec!["Postgres", "Redis"]);

        // At 2026-03-01, Redis has been invalidated and Gateway is still not born.
        let as_of_mar = query_kg_edges(&conn, "AuthService", Some("2026-03-01T00:00:00Z"));
        assert_eq!(as_of_mar.len(), 1);
        assert_eq!(as_of_mar[0]["b"], "Postgres");

        // Legacy schema without invalid_at, valid_from, desc, or invalidated_by columns.
        let legacy = Connection::open_in_memory().unwrap();
        legacy.execute_batch(
            "CREATE TABLE kg_relations(a TEXT, b TEXT, type TEXT, source TEXT, weight REAL);
             INSERT INTO kg_relations VALUES
                ('AuthService', 'Postgres', 'depends_on', 's1', 3.0),
                ('Gateway', 'AuthService', 'routes_to', 's2', 1.0);"
        ).unwrap();

        let legacy_edges = query_kg_edges(&legacy, "AuthService", None);
        assert_eq!(legacy_edges.len(), 2);
        assert_eq!(legacy_edges[0]["b"], "Postgres");
        assert_eq!(legacy_edges[0]["invalid_at"], "");
        assert_eq!(legacy_edges[0]["valid_from"], "");
        assert_eq!(legacy_edges[0]["desc"], "");
        assert_eq!(legacy_edges[0]["invalidated_by"], "");

        let legacy_as_of = query_kg_edges(&legacy, "AuthService", Some("2026-01-01T00:00:00Z"));
        assert_eq!(legacy_as_of.len(), 2);
    }
}
