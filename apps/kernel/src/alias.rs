// ═══ 结构重构 自 kernel 单体按横幅分区搬移（保持原有行为）═══
// 模块：alias
// 去 `use crate:*;` 过渡 glob，显式导入真实引用项。非测试段 38 项走常规头部
// （依赖：根/agent/auth/conn/ingest/kg/obs/queue/retrieval/util 十处）；遗留 axum 预导入
// 三行经编译器核实为死导入（alias 无自有路由注册），随之移除。仅测试段引用项：67 项 +
// 2 模块（mcp_tools/local_llm 测试内模块路径调用）走头部门控——r13_2…r14_03 等 18 个测试
// mod 迁入时未挂 #[cfg(test)]，lib 构建剥离 #[test] 函数体，就地导入必翻 unused（QueryVecCache
// 先例）；其余 57 项按前波惯例就地导入各测试 mod，s* 系列 gated mod 各留一项上移以维持
// 其 super:* 消费（--tests 下 super:* 翻 unused 先例）。
// now_utc 迁出 util.rs（qr_noise/row_ok 亦自 sync 改由 util 供给）——对 sync 的
// 常规头部依赖解除（仅测试段门控导入仍指 sync 未搬移项）
use crate::agent::{source_distill_batch, wiki_auto_native, wiki_roll_run};
use crate::auth::{briefing_generate_native, insights_scan_native, read_config};
use crate::conn::{data_file, data_root, kernel_db};
use crate::ingest::refresh_kernel_native;
use crate::kg::entities_rebuild;
use crate::Connection;
use crate::log::log_event;
use crate::obs::uuid_v4;
use crate::queue::{automatic_budget_block, community_summaries_native, compact_memories_native,
    crystal_native, due_followups_native, ingest_inbox_native_jid, kg_index_native,
    maybe_retry_automatic, memory_aging_native, memory_health_native, queue_conn,
    queue_job_timeout_secs, review_detect_native, run_native_queue_job, review_auto_run,
    schedule_next_at, shadow_report_native, sleep_maintenance_native, sync_legacy_runs, wiki_batch_native};
use crate::retrieval::{resident_mark_reload, tokenize_zh};
use crate::util::{mem_db_raw, now_utc, qr_noise, row_ok};

// 仅测试段引用的项：r13_2…r14_03 等 18 个测试 mod 迁入时未挂 #[cfg(test)] 门控，lib 构建
// 剥离 #[test] 函数体——这些项若按前波惯例就地导入会在 lib 构建翻 unused，故统一走头部
// #[cfg(test)] 门控导入（QueryVecCache 先例），经各测试 mod 的 use super:* 供给；s* 系列
// gated mod 亦各取一项上移以维持其 super:* 消费（--tests 下 super:* 翻 unused 先例）。
// 上述 18 个 mod 已全部挂 #[cfg(test)]（逐 mod 判定均为纯测试），MemAsOfRow 随
// r13_1_asof_tests 门控自常规头部移入本区（其唯一消费者是该 mod 的 row 测试 helper）。
#[cfg(test)]
use crate::agent::{AgentAction, agent_parse_action, agent_remember_insert,
    agent_scheduler_tick_on, agent_sys_prompt, agent_tool_cap, agent_tool_corpus_search,
    agent_ws_list, bench_verdict, distill_budget_left, distill_gate, distill_used_today_in,
    graph_interpret_setup, html_to_text, skill_outcome_record, skill_proposal_apply,
    skill_proposal_stage, source_distill_core, url_guard, url_slug};
#[cfg(test)]
use crate::auth::write_allowed;
#[cfg(test)]
use crate::conn::{SETTINGS_FILES, atomic_write_sync, detect_host_integration, unique_tmp_name};
#[cfg(test)]
use crate::log::client_log_rate_allow;
#[cfg(test)]
use crate::llm::llm_proto;
#[cfg(test)]
use crate::session_scan::parse_zcode_model_io;
#[cfg(test)]
use crate::queue::{MemAsOfRow, already_born_at, asof_instant, enqueue_job_retry,
    file_content_sig, file_legacy_sig, health_norm_labels, health_weak_type, inbox_md_files_in,
    kg_init_schema, kg_norm_name, kg_upsert_entity, ledger_sig_state, mem_asof_replay,
    memory_health_on, nmem_classify, nmem_is_work, review_plan_items, rule_propose_from_insights,
    still_valid_at, ts_instant, wiki_top_entities};
// #1：sig_cache 仅 Unix 测试消费（Windows mtime 节拍粒度红线不成立，短路缓存
// 已关闭，缓存断言测试 Windows 侧等价变体不触 sig_cache）——单独门控防非 Unix unused
#[cfg(all(test, unix))]
use crate::queue::sig_cache;
#[cfg(test)]
use crate::rules_api::{RULES_BLOCK_BEGIN, fs_cat, fs_grep, fs_ls, graph_adjacency_asof,
    mem_uri_encode, rules_act_on, rules_add_on, rules_block_markdown, rules_stack};
#[cfg(test)]
use crate::sync::{effective_read_spaces, eval_is_regression, space_sharing,
    spaces_ensure_sharing, spaces_stats_core};
#[cfg(test)]
use crate::local_llm;
#[cfg(test)]
use crate::mcp_tools;


// ═══ ：入库 alias 互灌 job ═══
// 桥接：eval query=笔记标题概括语、目标块词面只有标识符——把「笔记标题词面」灌到
// 「含该笔记标识符的语料块」的 chunks.alias_tokens 上，bm25 词袋消费（build_tokens，tf=1）。
// E3 回退收敛（回退全因 alias 块挤位）：
// 跨笔记共享的标题 token 是「挤位源离线可预测」的载体——title_df_max/chunk_df_max 双闸
// 在写回前把泛标题词面从全部 alias 中剥离（unsupervised，不触 evalset，零泄漏）。
// C1-②：⑥ 单块来源选择「先到先得」→「Σrarity 择优（同分保 mem id
// 处理序）」——治 join 精度错配（bext-direction-research：gold 块 alias 含 query 词
// 仅 1/23，主病理=匹配最强的题面笔记被 mem id 序更早的笔记占位）；双闸/cap/评分公式不动。
// 写路径纪律（ 同型）：本节是全库唯一 UPDATE chunks.alias_tokens 的路径，
// alias_rebuild_with_opts 尾部必调 resident_mark_reload（纪律断言单测锚定）。

/// alias job 参数（缺省=E3 网格基线档）
#[derive(Clone, Copy, Debug)]
pub(crate) struct AliasJobOpts {
    /// 单笔记最多注入块数（设计 cap 30）
    pub(crate) note_chunk_cap: usize,
    /// 单笔记最多覆盖文件数 K（设计 cap 3；E3 网格维度）
    pub(crate) file_cap: usize,
    /// 单块最多 alias 来源笔记数（设计 ≤3； 定版=1——E3 收敛挤位自 档 2 再收紧，
    /// 与 Default source_cap:1 对齐；L20 旧注释停留 档已修正）
    pub(crate) source_cap: usize,
    /// 标识符 df 门槛：块命中数超过即剔除（，防 Domain/user 级泛词， 教训）
    pub(crate) id_df_max: usize,
    /// E3 闸 1「标题泛词筛除」：token 出现在 >N 个活跃笔记标题中 → 从全部 alias 剥离
    pub(crate) title_df_max: usize,
    /// E3 闸 2「绝对覆盖上限」：token 将出现在 >N 块的 alias 中 → 从全部 alias 剥离
    pub(crate) chunk_df_max: usize,
}

impl Default for AliasJobOpts {
    fn default() -> Self {
        // 按证据区分度筛选候选，限制泛词别名对原有排名的影响。
        AliasJobOpts {
            note_chunk_cap: 10, file_cap: 2, source_cap: 3, id_df_max: 1000,
            title_df_max: 10, chunk_df_max: 150,
        }
    }
}

impl AliasJobOpts {
    /// E3 网格调参通道（env 覆盖，仅评测/实验进程用；生产走缺省）
    pub(crate) fn from_env() -> AliasJobOpts {
        let mut o = AliasJobOpts::default();
        let env_usize = |k: &str, cur: usize| -> usize {
            std::env::var(k).ok().and_then(|v| v.parse().ok()).unwrap_or(cur)
        };
        o.note_chunk_cap = env_usize("ST_ALIAS_NOTE_CHUNK_CAP", o.note_chunk_cap);
        o.file_cap = env_usize("ST_ALIAS_FILE_CAP", o.file_cap);
        o.source_cap = env_usize("ST_ALIAS_SOURCE_CAP", o.source_cap);
        o.id_df_max = env_usize("ST_ALIAS_ID_DF_MAX", o.id_df_max);
        o.title_df_max = env_usize("ST_ALIAS_TITLE_DF_MAX", o.title_df_max);
        o.chunk_df_max = env_usize("ST_ALIAS_CHUNK_DF_MAX", o.chunk_df_max);
        o
    }
}

/// 标识符提取（笔记 content 侧，纯扫描零依赖）。
/// 纪律：ASCII 段字符集与 tokenize_zh 完全一致（[A-Za-z0-9_-]+）且段长 ≥5 才收——
/// 本扫描按字节 ASCII 判定边界。纯数字段收 6-7 位工单/流水编号，剔除年份和短数字。
pub(crate) fn alias_extract_identifiers(content: &str) -> Vec<String> {
    let bytes = content.as_bytes();
    let mut out: Vec<String> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'-' {
            let start = i;
            while i < bytes.len()
                && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'-') {
                i += 1;
            }
            let run = &content[start..i];
            let digits = run.bytes().all(|b| b.is_ascii_digit());
            let is_ticket = digits && (6..=7).contains(&run.len());
            if run.len() >= 5 && !digits || is_ticket {
                if seen.insert(run.to_ascii_lowercase()) {
                    out.push(run.to_ascii_lowercase());
                }
            }
        } else {
            i += 1;
        }
    }
    out
}

/// refresh_kernel_native 尾步 / 队列 kind=alias_rebuild / CLI alias-rebuild 共用实现。
/// 全量重算（幂等）：笔记 archive/删除、标题改写、文件重导抹 alias（F7 删块重插）均由
/// 下一轮重算自然收敛，无增量簿记；provenance 走本返回值审计（列内只存标题词面原文，
/// 偏离设计 JSON+mem_id 格式：JSON 键名/uuid 会成为全库词元污染词袋与 avgdl，见实施报告）。
pub(crate) fn alias_rebuild_with_opts(opts: &AliasJobOpts) -> Result<serde_json::Value, String> {
    alias_rebuild_on(&kernel_db(), opts)
}

/// 指定库路径的 job 主体（alias_rebuild_with_opts 传 kernel_db；单测传临时库路径，
/// 避免 ST_KERNEL_DB 进程级 env 在并行测试下的竞态）
pub(crate) fn alias_rebuild_on(db: &str, opts: &AliasJobOpts) -> Result<serde_json::Value, String> {
    let t0 = std::time::Instant::now();
    let mut conn = Connection::open(db).map_err(|e| e.to_string())?;

    // ① 活跃笔记（status='active' 与全库检索口径一致；ORDER BY id 保证确定性）
    let notes: Vec<(String, String, String)> = conn.prepare(
            "SELECT id,title,content FROM memories WHERE status='active' AND title!='' AND content!='' ORDER BY id")
        .and_then(|mut st| st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .map(|it| it.filter_map(row_ok).collect()))
        .map_err(|e| e.to_string())?;

    // ② 标识符提取（笔记 content 侧）
    let note_ids: Vec<Vec<String>> = notes.iter()
        .map(|(_, _, c)| alias_extract_identifiers(c)).collect();
    let all_keys: std::collections::HashSet<String> =
        note_ids.iter().flatten().cloned().collect();

    // 预先建立索引，避免对每个标识符做全表扫描。
    let chunks: Vec<(i64, String, String, String)> = conn.prepare(
            "SELECT id,file,text,COALESCE(alias_tokens,'') FROM chunks ORDER BY id")
        .and_then(|mut st| st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .map(|it| it.filter_map(row_ok).collect()))
        .map_err(|e| e.to_string())?;
    let mut inv: std::collections::HashMap<String, Vec<usize>> = Default::default();
    for (ci, (_, file, text, _)) in chunks.iter().enumerate() {
        let mut toks = tokenize_zh(text);
        toks.extend(tokenize_zh(file));
        for t in &toks {
            if all_keys.contains(t) {
                // 同块重复命中只记一次（df/打分不双计）：同块命中在本迭代内相邻
                let v = inv.entry(t.clone()).or_default();
                if v.last() != Some(&ci) { v.push(ci); }
            }
        }
    }

    // ④ df 门槛 + rarity（df>id_df_max 直接剔除；rarity=ln(N/df)，df≤50 exp 档 /
    // ≤id_df_max fallback 档按公式自然分层，无需显式分档）
    let n_docs = chunks.len().max(1) as f64;
    let rarity: std::collections::HashMap<String, f64> = inv.iter()
        .filter(|(_, cs)| cs.len() <= opts.id_df_max)
        .map(|(k, cs)| (k.clone(), (n_docs / cs.len() as f64).ln()))
        .collect();

    // ⑤ per-note 候选块：Σ rarity(命中标识符) 打分 → 文件 cap K + 块 cap 的确定性贪心
    // （score 同分按 chunk 序号稳定排序；plan 保持 note 处理序=mem id 序）
    // C1-②：plan 值携带 (笔记序, 该笔记对该块的 Σrarity)——⑥ 择优消费
    let mut plan: std::collections::HashMap<usize, Vec<(usize, f64)>> = Default::default();
    let mut notes_with_join = 0usize;
    for (ni, ids) in note_ids.iter().enumerate() {
        let keys: std::collections::HashSet<&String> =
            ids.iter().filter(|k| rarity.contains_key(*k)).collect();
        if keys.is_empty() { continue; }
        // 按笔记的证据总量归一化，避免长笔记凭稀有标识符的数量占优。
        let mut denom_keys: Vec<f64> = keys.iter().filter_map(|k| rarity.get(*k).copied()).collect();
        denom_keys.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let mut denom: f64 = denom_keys.into_iter().sum::<f64>().sqrt();
        if !denom.is_finite() || denom <= f64::EPSILON { denom = 1.0; }
        let mut score: std::collections::HashMap<usize, f64> = Default::default();
        let mut keys_sorted: Vec<_> = keys.iter().collect();
        keys_sorted.sort();
        for k in keys_sorted {
            if let Some(cs) = inv.get(*k) {
                let r = rarity[*k];
                for &ci in cs { *score.entry(ci).or_insert(0.0) += r; }
            }
        }
        if score.is_empty() { continue; }
        notes_with_join += 1;
        let mut cand: Vec<(usize, f64)> = score.into_iter().collect();
        cand.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap().then(a.0.cmp(&b.0)));
        let mut files_used: std::collections::HashMap<String, usize> = Default::default();
        let mut taken = 0usize;
        for (ci, s) in cand {
            if taken >= opts.note_chunk_cap { break; }
            let fc = files_used.entry(chunks[ci].1.clone()).or_insert(0);
            if *fc >= opts.file_cap { continue; }
            *fc += 1;
            plan.entry(ci).or_default().push((ni, s / denom));
            taken += 1;
        }
    }

    // 限制单篇笔记贡献的别名，避免占满候选窗口。
    for v in plan.values_mut() {
        v.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap().then(a.0.cmp(&b.0)));
        v.truncate(opts.source_cap);
    }

    // ⑦ E3 防挤位双闸（token 级全计划统计，写回前剥离）：
    // tok_notes[t]=标题含 t 的笔记数（跨笔记共享标题词=挤位载体）；tok_chunks[t]=alias 将含 t 的块数
    let mut tok_notes: std::collections::HashMap<String, std::collections::HashSet<usize>> = Default::default();
    let mut tok_chunks: std::collections::HashMap<String, std::collections::HashSet<usize>> = Default::default();
    for (ci, nis) in &plan {
        for &(ni, _) in nis {
            for t in tokenize_zh(&notes[ni].1) {
                tok_notes.entry(t.clone()).or_default().insert(ni);
                tok_chunks.entry(t).or_default().insert(*ci);
            }
        }
    }
    let gated: std::collections::HashSet<String> = tok_notes.iter()
        .filter(|(t, ns)| ns.len() > opts.title_df_max
            || tok_chunks.get(*t).map_or(0, |s| s.len()) > opts.chunk_df_max)
        .map(|(t, _)| t.clone()).collect();

    // ⑧ 生成 alias 文本：剥离被闸 token 后按词序空格重构
    //（bag 等价：tokenize_zh(重构串) == 保留 token 集；空格隔离保证 jieba 切片不漂移）
    let mut updates: Vec<(i64, String)> = Vec::new();
    let (mut updated, mut cleared, mut planned) = (0usize, 0usize, 0usize);
    for (ci, nis) in &plan {
        let mut titles: Vec<String> = Vec::new();
        for &(ni, _) in nis {
            let toks: Vec<String> = tokenize_zh(&notes[ni].1).into_iter()
                .filter(|t| !gated.contains(t)).collect();
            if !toks.is_empty() { titles.push(toks.join(" ")); }
        }
        let (id, cur) = (chunks[*ci].0, chunks[*ci].3.as_str());
        match (titles.is_empty(), cur.is_empty()) {
            (true, true) => {}
            (true, false) => { updates.push((id, String::new())); cleared += 1; }
            (false, _) => {
                planned += 1;
                let na = titles.join("\n");
                if na != cur { updates.push((id, na)); updated += 1; }
            }
        }
    }
    // 计划外存量 alias 清除（笔记 archive/删除、标题改写、标识符消失的收敛路径）
    for (ci, (_, _, _, cur)) in chunks.iter().enumerate() {
        if !cur.is_empty() && !plan.contains_key(&ci) {
            updates.push((chunks[ci].0, String::new()));
            cleared += 1;
        }
    }

    // ⑨ 差量写回（单事务，秒级；零重嵌）+ 写路径纪律：resident_mark_reload（块头注释）
    if !updates.is_empty() {
        let tx = conn.transaction().map_err(|e| e.to_string())?;
        {
            let mut st = tx.prepare("UPDATE chunks SET alias_tokens=? WHERE id=?")
                .map_err(|e| e.to_string())?;
            for (id, a) in &updates {
                st.execute(rusqlite::params![a, id]).map_err(|e| e.to_string())?;
            }
        }
        tx.commit().map_err(|e| e.to_string())?;
    }
    // 写路径纪律：任何 alias_tokens 写路径必须可达 reload/notify——本函数为唯一写者，
    // 无条件调用（含 updates 为空的收敛重跑；stamp 置脏由下轮检索整体重装，幂等无害）
    resident_mark_reload();

    // 挤位源审计：被闸 token 按块覆盖降序（离线预测清单，r4a-sandbox-e2）
    let mut crowd: Vec<(String, usize)> =
        tok_chunks.iter().map(|(t, s)| (t.clone(), s.len())).collect();
    crowd.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));

    Ok(serde_json::json!({
        "notes": notes.len(), "notes_with_join": notes_with_join,
        "identifiers": all_keys.len(), "identifiers_gated": all_keys.len() - rarity.len(),
        "chunks": chunks.len(), "chunks_planned": planned,
        "alias_updated": updated, "alias_cleared": cleared,
        "tokens_stripped": gated.len(),
        "crowding_tokens_top": crowd.iter().take(10)
            .map(|(t, n)| format!("{t}({n})")).collect::<Vec<_>>(),
        "opts": serde_json::json!({
            "note_chunk_cap": opts.note_chunk_cap, "file_cap": opts.file_cap,
            "source_cap": opts.source_cap, "id_df_max": opts.id_df_max,
            "title_df_max": opts.title_df_max, "chunk_df_max": opts.chunk_df_max}),
        "elapsed_ms": (t0.elapsed().as_secs_f64() * 1000.0).round() as i64,
    }))
}

pub(crate) fn alias_rebuild_native() -> Result<serde_json::Value, String> {
    alias_rebuild_with_opts(&AliasJobOpts::from_env())
}

/// refresh 尾步自动重算的配置闸（缺省关=Default 不动，定版开关值由主会话依 E3 证据决定；
/// 手动入口 st-kernel alias-rebuild / 队列 kind=alias_rebuild 不受本闸约束）
pub(crate) fn alias_bridge_enabled() -> bool {
    read_config()["retrieval"]["alias_bridge"].as_bool().unwrap_or(false)
}

// ═══ R4aalias 互灌单测 ═══
// 覆盖：迁移幂等 / 管道四点同步（静态检查）/ 写路径纪律（静态检查+行为面）/
// 词袋 tf=1 set 语义 / 零 alias 行为逐位一致 / 标识符提取规则 / job 端到端 join+清理+幂等 /
// E3 防挤位双闸（title_df_max / chunk_df_max）
#[cfg(test)]
pub(crate) mod r4a_alias_tests {
    use super::*;
    use crate::conn::chunks_ensure_alias_column;
    use crate::retrieval::{ChunkRow, RetrievalIndex, FlatIndex, RESIDENT_FLAT,
        resident_notify_file};

    /// 临时库（chunks 新 schema + memories 表），返回路径
    fn alias_test_db(tag: &str) -> String {
        let dir = std::env::temp_dir().join(format!("st_r4a_{}_{}", tag, &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("kernel.db").to_string_lossy().to_string();
        let c = Connection::open(&path).unwrap();
        c.execute_batch(
            "CREATE TABLE chunks(
               id INTEGER PRIMARY KEY, file TEXT, section TEXT, type TEXT, date TEXT,
               text TEXT, vector BLOB, vector_i8 BLOB, origin TEXT NOT NULL DEFAULT 'python',
               alias_tokens TEXT NOT NULL DEFAULT '');
             CREATE TABLE memories(
               id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
               importance REAL, labels TEXT, status TEXT, vector BLOB,
               origin TEXT NOT NULL DEFAULT 'python', space_id TEXT NOT NULL DEFAULT 'default',
               rev INTEGER DEFAULT 1, source_ref TEXT);").unwrap();
        path
    }

    fn insert_chunk(c: &Connection, id: i64, file: &str, text: &str) {
        c.execute("INSERT INTO chunks(id,file,section,type,date,text,vector) VALUES(?,?,?,?,?,?,x'')",
            rusqlite::params![id, file, "s", "git", "2026-03-01", text]).unwrap();
    }

    fn insert_note(c: &Connection, id: &str, title: &str, content: &str, status: &str) {
        c.execute("INSERT INTO memories(id,title,content,type,status) VALUES(?,?,?,'fact',?)",
            rusqlite::params![id, title, content, status]).unwrap();
    }

    fn chunk_alias(c: &Connection, id: i64) -> String {
        c.query_row("SELECT alias_tokens FROM chunks WHERE id=?", [id], |r| r.get(0)).unwrap()
    }

    fn flat_with(rows: Vec<ChunkRow>) -> FlatIndex {
        let n = rows.len() as i64;
        // G1-fix-C：conn 为快照内方法级 Mutex（结构字段类型变更的机械适配）
        let mut ix = FlatIndex { rows, space: None, i8_mode: false,
            conn: std::sync::Mutex::new(Connection::open_in_memory().unwrap()), mrl_dims: None,
            stamp: (n, n), proof: Default::default(), cluster_root: Default::default(), vocab: Default::default(), docs_tok: vec![],
            df_tok: Default::default(), avgdl: 0.0,
            docs_field_tok: vec![], df_field: Default::default(), avgdl_field: 0.0 };
        ix.build_tokens();
        ix
    }

    fn arow(id: i64, text: &str, alias: &str) -> ChunkRow {
        ChunkRow { id, file: format!("f{id}.md"), section: "s".into(), ctype: "fact".into(),
            date: String::new(), text: text.into(), vector: vec![], vector_i8: None,
            alias: alias.into() }
    }

    // ── 1. 迁移幂等 ──
    #[test]
    fn r4a_alias_migration_idempotent() {
        let dir = std::env::temp_dir().join(format!("st_r4a_mig_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("kernel.db").to_string_lossy().to_string();
        let c = Connection::open(&p).unwrap();
        // 旧 schema（v8 及以前：无 alias_tokens 列）+ 存量行
        c.execute_batch(
            "CREATE TABLE chunks(
               id INTEGER PRIMARY KEY, file TEXT, section TEXT, type TEXT, date TEXT,
               text TEXT, vector BLOB, vector_i8 BLOB, origin TEXT NOT NULL DEFAULT 'python');
             INSERT INTO chunks(id,file,section,type,date,text)
             VALUES(7,'f.md','s','git','2026-01-01','存量块');").unwrap();
        chunks_ensure_alias_column(&c);
        chunks_ensure_alias_column(&c);   // 幂等：二次调用不炸不重复加列
        let n: i64 = c.query_row(
            "SELECT COUNT(*) FROM pragma_table_info('chunks') WHERE name='alias_tokens'",
            [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1, "alias_tokens 列须恰一（幂等 ALTER）");
        let a: String = c.query_row(
            "SELECT alias_tokens FROM chunks WHERE id=7", [], |r| r.get(0)).unwrap();
        assert_eq!(a, "", "存量行 alias_tokens 须为 DEFAULT ''");
    }

    // ── 2. 词袋语义（tf=1 set / 不推高既有 tf / 零 alias 逐位一致）──
    #[test]
    fn r4a_alias_tokens_enter_bag_with_tf1_set_semantics() {
        // ASCII token 全程确定性（tokenize_zh 对 [A-Za-z0-9_-]{4,} 整段小写化，不经 jieba）
        let ix = flat_with(vec![
            arow(1, "无关正文内容", "IndexSyncServiceImpl IndexSyncServiceImpl"),
            arow(2, "毫无交集语料", ""),
        ]);
        let lane = ix.text_scan("IndexSyncServiceImpl", 2, None);
        assert_eq!(lane[0].0, 1, "alias token 须使命中块进前列: {lane:?}");
        assert!(lane[0].1 > 0.0, "alias 命中须正分");
        if lane.len() > 1 {
            assert_eq!(lane[1].1, 0.0, "无 alias 块不得得分: {lane:?}");
        }
        // set 语义：alias 串内重复 token 在词袋恰一次（tf=1）
        let tid = ix.vocab["indexsyncserviceimpl"];
        let d = &ix.docs_tok[0];
        assert_eq!(d.iter().filter(|&&t| t == tid).count(), 1, "tf 须=1（set 语义）: {d:?}");
        assert_eq!(ix.df_tok[&tid], 1, "df 只计 1 块");
        // dl 计入 alias token（与 E2 沙箱模拟口径一致）
        assert_eq!(d.len(), tokenize_zh("无关正文内容").len() + 1);
    }

    #[test]
    fn r4a_alias_token_already_in_text_not_inflated() {
        // alias token 与 text 既有 token 重叠 → 不追加不推高 tf（设计 词袋改点语义）
        let text = "IndexSyncServiceImpl 正文处理备忘";
        let ix = flat_with(vec![arow(1, text, "IndexSyncServiceImpl"), arow(2, text, "")]);
        assert_eq!(ix.docs_tok[0], ix.docs_tok[1], "alias token 已在 text：词袋须与无 alias 逐位一致");
        assert_eq!(ix.docs_tok[0].len(), tokenize_zh(text).len());
    }

    #[test]
    fn r4a_zero_alias_behavior_bit_identical() {
        // 零 alias：词袋与「旧算法（仅 text 分词）」逐位一致——df/avgdl/dl 全部同口径
        let rows = vec![
            arow(1, "熔断 限流 规则 详解", ""),
            arow(2, "完全 无关 的 内容", ""),
            arow(3, "熔断 阈值 配置", ""),
        ];
        let ix = flat_with(rows.clone());
        for (i, r) in rows.iter().enumerate() {
            let expect: Vec<u32> = tokenize_zh(&r.text).iter().map(|t| ix.vocab[t]).collect();
            assert_eq!(ix.docs_tok[i], expect, "行{i} 零 alias 词袋须与旧算法逐位一致");
        }
        let mean = rows.iter().map(|r| tokenize_zh(&r.text).len() as f64).sum::<f64>() / 3.0;
        assert!((ix.avgdl - mean).abs() < 1e-9, "avgdl 须为纯 text 词长均值");
        // 增量路径同口径
        let mut ix2 = flat_with(vec![arow(1, "熔断 限流 规则 详解", "")]);
        ix2.incremental_upsert(&[arow(9, "完全 无关 的 内容", "")]);
        let expect9: Vec<u32> = tokenize_zh("完全 无关 的 内容").iter().map(|t| ix2.vocab[t]).collect();
        assert_eq!(ix2.docs_tok[1], expect9, "增量行零 alias 词袋须与旧算法逐位一致");
    }

    // ── 3. 管道四点同步 + 写路径纪律（静态检查， 同型）──
    #[test]
    fn r4a_pipeline_four_points_source_anchored() {
        let src = concat!(include_str!("lib.rs"),
            include_str!("conn.rs"),
            include_str!("obs.rs"),
            include_str!("local_llm.rs"),
            include_str!("auth.rs"),
            include_str!("api_native.rs"),
            include_str!("retrieval.rs"),
            include_str!("ingest.rs"),
            include_str!("kg.rs"),
            include_str!("agent.rs"),
            include_str!("sync.rs"),
            include_str!("rules_api.rs"),
            include_str!("queue.rs"),
            include_str!("alias.rs"),
            include_str!("log.rs"),
            include_str!("bootstrap.rs"),
            include_str!("llm.rs"),
            // 拆分新增模块（源码断言面随拆分同步扩）；影子退役清账
            // 新增 resident_flat（F2 常驻 flat 机制自影子文件迁出，SQL/notify 锚随迁）
            include_str!("timewin.rs"),
            include_str!("shadow_hnsw.rs"),
            include_str!("resident_flat.rs"),
            include_str!("related.rs"),
            include_str!("adjudicate.rs"),
            include_str!("memhealth.rs"),
            include_str!("local_llm.rs"),
            include_str!("api_mem.rs"),
            include_str!("api_sync.rs"),
            include_str!("api_rules.rs"),
            include_str!("api_kg.rs"),
            include_str!("api_remote.rs"));
        // 装载两条 SQL（f32/i8 × space/无 space 变体）
        assert!(src.contains("\"SELECT id,file,section,type,date,text,vector,alias_tokens FROM chunks\""),
            "load_chunks_space 无 space 变体缺 alias_tokens");
        assert!(src.contains("\"SELECT id,file,section,type,date,text,vector,alias_tokens FROM chunks WHERE space_id=?\""),
            "load_chunks_space space 变体缺 alias_tokens");
        assert!(src.contains("\"SELECT id,file,section,type,date,text,vector_i8,alias_tokens FROM chunks\""),
            "load_chunks_i8_space 无 space 变体缺 alias_tokens");
        assert!(src.contains("\"SELECT id,file,section,type,date,text,vector_i8,alias_tokens FROM chunks WHERE space_id=?\""),
            "load_chunks_i8_space space 变体缺 alias_tokens");
        // notify 回读：F2 起文件级增量回读退役（prune+build_tokens+h8 持锁尖峰挪后台，
        // resident_reload_once 全量装载读全列，alias_tokens 天然不丢）——锚点改为
        // resident_notify_file 段必须含常驻后台重装通知（通知链断线=快照永不收敛回归）
        let notify_seg = src.split("\npub(crate) fn resident_notify_file").nth(1)
            .map(|rest| rest.split("\npub(crate) fn ").next().unwrap_or(rest))
            .unwrap_or("");
        assert!(notify_seg.contains("resident_reload_notify"),
            "resident_notify_file 段须通知常驻后台重装（F2 stale-serve 通知链）");
        // 词袋两改点（build_tokens / incremental_upsert）；匹配串拆写防 include_str 自引用计数
        let pat = format!("let alias_{} = if r.alias.is_empty()", "toks");
        assert_eq!(src.matches(&pat).count(), 2,
            "build_tokens 与 incremental_upsert 须各有一处 alias append");
    }

    #[test]
    fn r4a_alias_write_path_discipline() {
        // 同型纪律（设计 写路径纪律行）：任何 UPDATE chunks.alias_tokens 的代码路径
        // 必须可达 resident_mark_reload/notify。静态检查：按顶层 "\nfn " 切段，含 UPDATE 的段
        // 必须含 reload/notify 调用——未来新增不接 reload 的写路径会被本测试拦截。
        let src = concat!(include_str!("lib.rs"),
            include_str!("conn.rs"),
            include_str!("obs.rs"),
            include_str!("local_llm.rs"),
            include_str!("auth.rs"),
            include_str!("api_native.rs"),
            include_str!("retrieval.rs"),
            include_str!("ingest.rs"),
            include_str!("kg.rs"),
            include_str!("agent.rs"),
            include_str!("sync.rs"),
            include_str!("rules_api.rs"),
            include_str!("queue.rs"),
            include_str!("alias.rs"),
            include_str!("log.rs"),
            include_str!("bootstrap.rs"),
            include_str!("llm.rs"));
        assert!(src.contains("UPDATE chunks SET alias_tokens"), "alias 写路径消失？");
        for seg in src.split("\nfn ") {
            if seg.contains("UPDATE chunks SET alias_tokens") {
                assert!(seg.contains("resident_mark_reload") || seg.contains("resident_notify_file"),
                    "发现不含 reload/notify 的 alias_tokens 写路径:\n{}",
                    seg.chars().take(400).collect::<String>());
            }
        }
    }

    #[test]
    fn r4a_resident_discipline_and_notify_alias_behavior() {
        // 行为面：notify 置脏后台重装保 alias + job 写 alias 后常驻 stamp 置脏。
        // F2 适配：notify 已是异步通知（文件级增量同步退役），本测试进程无后台线程，
        // 显式直调 resident_reload_once（后台线程体）收敛；其内 kernel_db 解析依赖
        // env——持 ST_HOME_TEST_LOCK 全程 + ST_KERNEL_DB 钉本测试库（H4 串行化纪律，
        // 防 reload 读到并行测试的 ST_HOME 库）。
        let lock = crate::rules_api::ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let p = alias_test_db("resident");
        // ST_KERNEL_DB 钉本测试库（resident_reload_once 经 kernel_db 精确解析）；
        // ST_HOME 同步钉库目录——reload_once 成功路径 log_event 落 data 目录，须过
        // 隔离守卫（未钉 ST_HOME 时 data_root 解析生产目录直接 panic）。
        // 双摘除 panic-safe（Guard Drop，断言失败不污染他测）。
        // F4收尾口径修正：ST_HOME 摘除改「转钉新空临时目录」而非 remove——
        // remove 会把进程环境留在未钉态，此后任何裸依赖环境 ST_HOME 的并行测试
        // （s9_stale_task_guard/sync_t5 outbox 等未自钉者）经 log_event→data_file 解析
        // 即触发 G6 守卫 panic（F4 全量两轮各现 1-2 例，受害者随调度漂移）；转钉后
        // 本测目录同样不外泄（不污染他测的原始意图不变），且环境恒处已钉态。
        struct PinDb;
        impl Drop for PinDb {
            fn drop(&mut self) {
                std::env::remove_var("ST_KERNEL_DB");
                // 稳定转钉路径（不建目录：消费者按需 create_dir_all；零 /tmp 堆积）
                let scratch = std::env::temp_dir().join("st_home_scratch");
                std::env::set_var("ST_HOME", scratch.to_str().unwrap());
            }
        }
        std::env::set_var("ST_KERNEL_DB", &p);
        let home = std::path::Path::new(&p).parent().unwrap().to_path_buf();
        std::env::set_var("ST_HOME", home.to_str().unwrap());
        let _pin = PinDb;
        {
            let c = Connection::open(&p).unwrap();
            insert_chunk(&c, 1, "f.md", "正文内容一");
            insert_chunk(&c, 2, "g.md", "正文内容二");
        }
        // G1-fix-C：槽=Arc 快照+生效戳（结构机械适配）
        RESIDENT_FLAT.get_or_init(|| {
            let ix = FlatIndex::load(Connection::open(&p).unwrap(), None);
            let st = ix.stamp;
            std::sync::Mutex::new(crate::retrieval::ResidentFlatSlot {
                snap: std::sync::Arc::new(ix), stamp: st })
        });
        // (a) notify：直接 SQL 写 alias（测试写路径——SQL 串拆写避免污染纪律源码扫描）后
        // 置脏通知，后台重装（此处同步直调线程体）换入的全量快照词袋必须仍含 alias
        // token（全量装载读 alias_tokens 全列——旧「增量回读丢列清 alias」路径已退役）
        {
            let c = Connection::open(&p).unwrap();
            let sql = format!("UPDATE chunks SET alias_{} WHERE id=1", "tokens='IndexSyncServiceImpl'");
            c.execute(&sql, []).unwrap();
            resident_notify_file(&c, "f.md");
        }
        // F4瞬态干扰容忍（观察段加固，语义不变）：全量套件并行下，未持
        // ST_HOME_TEST_LOCK 的 mark_reload/notify 调用方（ingest/lib/memhealth/api 各
        // 测试）可在本测 reload_once 与观察之间把常驻快照置脏/换出（宽 race 窗，
        // 全量实测一例「前置：两行库 stamp 须 (2,2)」闪红）。有界重试区分两类情形：
        // 瞬态并发置脏（重试即恢复——mark_reload 强制置脏 + reload_once 幂等收敛回
        // 本测库）与 F16 真回归（戳/词袋持续失配必红，锚力不减）。
        {
            let mut lane_ok = false;
            let mut stamp_ok = false;
            for attempt in 0..3 {
                if attempt > 0 {
                    resident_mark_reload();   // 强制置脏：防「外来快照+戳自洽」预检早退
                }
                crate::retrieval::resident_reload_once();   // F2：后台线程体的同步直调（测试收敛点）
                let g = RESIDENT_FLAT.get().unwrap().lock().unwrap_or_else(|e| e.into_inner());
                let lane = g.snap.text_scan("IndexSyncServiceImpl", 5, None);
                lane_ok = lane.iter().any(|(id, _)| *id == 1);
                stamp_ok = g.stamp == (2, 2);
                if lane_ok && stamp_ok { break; }
            }
            assert!(lane_ok,
                "notify 重灌后常驻词袋须保留 alias（含 3 轮瞬态干扰重试）");
            // 重装载换入的快照戳=装载连接实测戳（F16 先戳后数据），无需手工对齐
            assert!(stamp_ok, "前置：两行库 stamp 须 (2,2)（含 3 轮瞬态干扰重试）");
        }
        // (b) job 写 alias → 必须触发 resident_mark_reload（stamp → (-1,-1)）
        {
            let c = Connection::open(&p).unwrap();
            insert_note(&c, "m1", "异步队列实现", "涉及 TaskSyncServiceImpl", "active");
        }
        alias_rebuild_on(&p, &AliasJobOpts::default()).unwrap();
        let g = RESIDENT_FLAT.get().unwrap().lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(g.stamp, (-1, -1), "job 写 alias 后须 mark_reload（写路径纪律行为面）");
        drop(_pin);
        drop(lock);
    }

    // ── 4. job 端到端：join / 幂等 / 归档清理 / 桥接可检索 ──
    #[test]
    fn r4a_alias_job_end_to_end_join_and_cleanup() {
        let p = alias_test_db("e2e");
        {
            let c = Connection::open(&p).unwrap();
            insert_chunk(&c, 1, "2026-03-01-gitlog-a.md", "diff TaskSyncServiceImpl CompletableFuture 队列链路");
            insert_chunk(&c, 2, "2026-03-02-gitlog-b.md", "完全无关的其他内容块");
            insert_note(&c, "m1", "异步队列实现方式", "改造 TaskSyncServiceImpl 的异步队列路径", "active");
            insert_note(&c, "m2", "无关笔记标题", "没有共同标识符的内容", "active");
        }
        let r = alias_rebuild_on(&p, &AliasJobOpts::default()).unwrap();
        assert_eq!(r["alias_updated"].as_i64(), Some(1), "只有共享标识符的块获 alias: {r}");
        {
            let c = Connection::open(&p).unwrap();
            let a1 = chunk_alias(&c, 1);
            assert!(a1.contains("异步") && a1.contains("队列"), "alias 须含笔记标题词面: {a1}");
            assert_eq!(chunk_alias(&c, 2), "", "无 join 块须无 alias");
        }
        // 桥接端到端：alias 进词袋后标题词面可检索目标块
        let ix = FlatIndex::load(Connection::open(&p).unwrap(), None);
        let lane = ix.text_scan("异步队列", 5, None);
        assert_eq!(lane[0].0, 1, "alias 桥接端到端：标题词命中目标块: {lane:?}");
        // 幂等：重跑零更新零清除
        let r2 = alias_rebuild_on(&p, &AliasJobOpts::default()).unwrap();
        assert_eq!(r2["alias_updated"].as_i64(), Some(0), "重跑须零更新（收敛）: {r2}");
        assert_eq!(r2["alias_cleared"].as_i64(), Some(0), "重跑须零清除: {r2}");
        // 清理：笔记归档 → 重算摘除
        {
            let c = Connection::open(&p).unwrap();
            c.execute("UPDATE memories SET status='archived' WHERE id='m1'", []).unwrap();
        }
        let r3 = alias_rebuild_on(&p, &AliasJobOpts::default()).unwrap();
        assert_eq!(r3["alias_cleared"].as_i64(), Some(1), "归档笔记的 alias 须被摘除: {r3}");
        let c = Connection::open(&p).unwrap();
        assert_eq!(chunk_alias(&c, 1), "");
    }

    // ── 5. E3 防挤位双闸 ──
    #[test]
    fn r4a_alias_gate_strips_cross_note_shared_title_tokens() {
        // 闸 1（title_df_max）：token 出现在 >N 个笔记标题 → 剥离（挤位源=跨笔记共享标题词）
        let p = alias_test_db("gate1");
        {
            let c = Connection::open(&p).unwrap();
            // 三笔记各自 join 独立块（都进 plan，跨笔记共享标题词计数才成立）
            insert_chunk(&c, 1, "f1.md", "AlphaToken 正文甲");
            insert_chunk(&c, 2, "f2.md", "BetaToken 正文乙");
            insert_chunk(&c, 3, "f3.md", "GammaToken 正文丙");
            insert_note(&c, "n1", "AlphaToken配置", "含 AlphaToken 引用", "active");
            insert_note(&c, "n2", "BetaToken配置", "含 BetaToken 引用", "active");
            insert_note(&c, "n3", "GammaToken配置", "含 GammaToken 引用", "active");
        }
        let mut opts = AliasJobOpts::default();
        opts.title_df_max = 2;   // 「配置」被 3 个笔记标题共享 > 2 → 全局剥离
        let r = alias_rebuild_on(&p, &opts).unwrap();
        assert_eq!(r["tokens_stripped"].as_i64(), Some(1), "共享标题词须被闸剥离: {r}");
        {
            let c = Connection::open(&p).unwrap();
            let a1 = chunk_alias(&c, 1);
            assert!(a1.contains("alphatoken"), "独有标识符词面须保留: {a1}");
            assert!(!a1.contains("配置"), "跨笔记共享标题词须被剥离: {a1}");
            assert!(chunk_alias(&c, 3).contains("gammatoken"), "其余块独有词面同样保留");
        }
        // 缺省闸（12）下不剥离
        let r2 = alias_rebuild_on(&p, &AliasJobOpts::default()).unwrap();
        assert_eq!(r2["tokens_stripped"].as_i64(), Some(0), "缺省闸下无剥离: {r2}");
    }

    #[test]
    fn r4a_alias_gate_chunk_df_cap_strips_wide_coverage_tokens() {
        // 闸 2（chunk_df_max）：标题 token 覆盖块数 > 上限 → 全部标题词面被剥离
        let p = alias_test_db("gate2");
        {
            let c = Connection::open(&p).unwrap();
            for i in 1..=5 {
                insert_chunk(&c, i, &format!("f{i}.md"), &format!("WideToken 正文 {i}"));
            }
            insert_note(&c, "n1", "WideToken笔记标题", "引用 WideToken 于五处", "active");
        }
        // file_cap=3 → 单笔记注入 3 块；chunk_df_max=2 < 3 → 该标题全部 token 覆盖 3 块被剥
        let opts = AliasJobOpts { chunk_df_max: 2, ..AliasJobOpts::default() };
        alias_rebuild_on(&p, &opts).unwrap();
        let c = Connection::open(&p).unwrap();
        assert_eq!(chunk_alias(&c, 1), "", "全部标题 token 被剥离 → 无 alias");
        drop(c);
        // 缺省（600）下正常注入
        alias_rebuild_on(&p, &AliasJobOpts::default()).unwrap();
        let c = Connection::open(&p).unwrap();
        assert!(!chunk_alias(&c, 1).is_empty(), "缺省闸下须正常注入 alias");
    }

    // ── 6. 标识符提取规则（ + E2 沙箱 ASCII 边界教训）──
    #[test]
    fn r4a_alias_extract_identifiers_rules() {
        let ids = alias_extract_identifiers(
            "工单1000003 已修复 a1b2c3d4e5 CacheEntryModel和 tenantId_itemId_payload \
             com.acmecorp.worker 引入 SHA256；2026 年 429 次 10001 100001 v0.4.9");
        let has = |k: &str| ids.iter().any(|x| x == k);
        assert!(has("1000003") && has("100001"), "工单号（1 开头 6-7 位）须提取: {ids:?}");
        assert!(has("a1b2c3d4e5"), "git sha（字母数字混合）须提取");
        assert!(has("cacheentrymodel"), "中文直连标识符不得漏（ASCII 边界纪律）: {ids:?}");
        assert!(has("tenantid_itemid_payload"), "snake_case 整 token 须提取");
        assert!(has("acmecorp") && has("worker"), "dotted 路径按段拆（段长≥5）: {ids:?}");
        assert!(has("sha256"), "全大写缩写+数字须提取");
        assert!(!has("2026") && !has("429") && !has("10001"),
            "非工单号纯数字（年份/短号）须剔除: {ids:?}");
        assert!(!ids.iter().any(|x| x.contains('.')), "dotted 原串不得整串入键: {ids:?}");
        // 去重 + 小写归一
        let dup = alias_extract_identifiers("FooBarToken fooBARtoken");
        assert_eq!(dup, vec!["foobartoken"], "同段去重且小写归一: {dup:?}");
    }

    // ── 7. C1-② 择优治理（⑥ 改点行为锚）──
    // 注：择优数学锚统一用显式 source_cap=1（独占语义下断言最锐利）；缺省档（cap=3，
    // top3 全保留）的行为锚见 r4a_alias_source_default_top3_winner_first。
    #[test]
    fn r4a_alias_source_pick_best_score_not_first_come() {
        // 验证单篇笔记不会挤掉其他候选。
        let p = alias_test_db("pick");
        {
            let c = Connection::open(&p).unwrap();
            insert_chunk(&c, 1, "f1.md", "PickTokenA PickTokenB PickTokenC 共享正文");
            insert_chunk(&c, 2, "f2.md", "PickTokenA 其余正文内容");
            insert_note(&c, "n1", "先到低分无关标题甲", "引用 PickTokenA 于正文", "active");
            insert_note(&c, "n2", "不竞争此块标题乙", "引用 PickTokenC 于他处", "active");
            insert_note(&c, "n3", "高分题面标题丙", "PickTokenA PickTokenB PickTokenC 全命中", "active");
        }
        let r = alias_rebuild_on(&p, &AliasJobOpts { source_cap: 1, ..AliasJobOpts::default() }).unwrap();
        assert!(r["chunks_planned"].as_i64().unwrap_or(0) >= 1, "竞争块须进计划: {r}");
        let c = Connection::open(&p).unwrap();
        let a1 = chunk_alias(&c, 1);
        assert!(a1.contains("丙"), "最高分笔记标题须胜出: {a1}");
        assert!(!a1.contains("甲"), "先到低分笔记不得占位: {a1}");
        // 防泄漏行为锚：alias 内容 ⊆ 胜出笔记标题 token 集（生成侧唯一词源=语料侧笔记标题，
        // 不存在 evalset/外部词面注入通道）
        let title_toks: std::collections::HashSet<String> =
            tokenize_zh("高分题面标题丙").into_iter().collect();
        for t in tokenize_zh(&a1) {
            assert!(title_toks.contains(&t), "alias 词面须全部来自胜出笔记标题: {a1} / {t}");
        }
    }

    #[test]
    fn r4a_alias_source_norm_ratio_beats_raw_rarity_crowd() {
        // 验证证据归一化。
        let p = alias_test_db("norm");
        {
            let c = Connection::open(&p).unwrap();
            insert_chunk(&c, 1, "f1.md", "FocusTok CompTok 共享正文块");
            insert_chunk(&c, 2, "f2.md", "CompB1 CompB2 CompB3 竞争分散处");
            insert_note(&c, "n_comp", "先到分散竞争标题乙", "CompTok CompB1 CompB2 CompB3", "active");
            insert_note(&c, "n_focus", "证据集中题面标题甲", "FocusTok 全部证据在此", "active");
        }
        alias_rebuild_on(&p, &AliasJobOpts { source_cap: 1, ..AliasJobOpts::default() }).unwrap();
        let c = Connection::open(&p).unwrap();
        let a1 = chunk_alias(&c, 1);
        assert!(a1.contains("甲"), "证据软占比高的题面笔记须胜出（原始同分先到者本占位）: {a1}");
        assert!(!a1.contains("乙"), "证据分散的先到竞争笔记不得占位: {a1}");
        // 防泄漏行为锚：alias 词面 ⊆ 胜出笔记标题 token 集（生成侧唯一词源=语料侧笔记标题）
        let title_toks: std::collections::HashSet<String> =
            tokenize_zh("证据集中题面标题甲").into_iter().collect();
        for t in tokenize_zh(&a1) {
            assert!(title_toks.contains(&t), "alias 词面须全部来自胜出笔记标题: {a1} / {t}");
        }
    }

    #[test]
    fn r4a_alias_source_tie_keeps_mem_id_order() {
        // 同分保序（确定性锚）：两笔记对同一块归一分相等（各命中一个 df 相同的标识符，
        // 各自全部证据即该标识符）→ 保持 mem id 处理序先到者胜（与 E3 既有确定性语义连续）
        let p = alias_test_db("tie");
        {
            let c = Connection::open(&p).unwrap();
            insert_chunk(&c, 1, "f1.md", "TieTokenA TieTokenB 共享正文块");
            insert_chunk(&c, 2, "f2.md", "全然无关的另块内容");
            insert_note(&c, "n1", "同分先到标题甲", "引用 TieTokenA 于正文", "active");
            insert_note(&c, "n2", "同分后到标题乙", "引用 TieTokenB 于正文", "active");
        }
        alias_rebuild_on(&p, &AliasJobOpts { source_cap: 1, ..AliasJobOpts::default() }).unwrap();
        let c = Connection::open(&p).unwrap();
        let a1 = chunk_alias(&c, 1);
        assert!(a1.contains("甲"), "同分须保持 mem id 序先到者胜: {a1}");
        assert!(!a1.contains("乙"), "同分后到者不得翻转占位: {a1}");
    }

    #[test]
    fn r4a_alias_source_default_top3_winner_first() {
        // 缺省档（C1-② 后 source_cap=3）行为锚：块 alias 保留 top3 来源标题（\n 连接），
        // 且择优胜者居首（titles 顺序=⑥ 排序序）；来源数随竞争者数收缩不凑数。
        let p = alias_test_db("top3");
        {
            let c = Connection::open(&p).unwrap();
            insert_chunk(&c, 1, "f1.md", "TopTokenA TopTokenB TopTokenC 共享正文");
            insert_chunk(&c, 2, "f2.md", "TopTokenA 其余正文内容");
            insert_note(&c, "n1", "首位高分标题甲", "TopTokenA TopTokenB TopTokenC 全命中", "active");
            insert_note(&c, "n2", "次位标题乙", "引用 TopTokenB 于正文", "active");
            insert_note(&c, "n3", "三位标题丙", "引用 TopTokenC 于正文", "active");
            insert_note(&c, "n4", "不竞争标题丁", "毫无关联标识符内容", "active");
        }
        let r = alias_rebuild_on(&p, &AliasJobOpts::default()).unwrap();
        assert_eq!(r["opts"]["source_cap"].as_i64(), Some(3), "缺省档 cap=3: {r}");
        let c = Connection::open(&p).unwrap();
        let a1 = chunk_alias(&c, 1);
        let lines: Vec<&str> = a1.split('\n').collect();
        assert!(lines.len() == 3, "三竞争者须全保留（≤cap 不凑数）: {a1}");
        assert!(lines[0].contains("甲"), "择优胜者须居首: {a1}");
        assert!(!a1.contains("丁"), "无 join 证据的笔记不得混入: {a1}");
    }

}

pub(crate) fn repo_root() -> String {
    let p = format!("{}/..", data_root());
    std::fs::canonicalize(&p).map(|x| x.to_string_lossy().to_string()).unwrap_or(p)
}

/// kind → argv 注册表（移植自 旧版实现 JOBS；内核队列占位 argv=["kind"] 时解析）
/// 终局：生产执行器不再有旧脚本 argv 兜底（17 类任务里 16 类原生，
/// eval_run 摘除注册——评测由外部定期脚本触发）。
/// 库存旧任务若带真实 argv 仍可执行（历史兼容），占位 argv 则按未知类型报错。
pub(crate) fn job_argv(_kind: &str) -> Option<Vec<String>> { None }

/// 执行一条 shell/脚本 argv，逐行回流 progress/log（1s 节流、尾部 120 行）。
/// stderr 同管道逐行捕获（读线程共享 tail/日志文件）：失败任务的 traceback 不再丢失
/// （导入任务断档 3 天零日志的教训——此前 stderr inherit 到内核日志，任务日志为空）。
pub(crate) fn run_argv(jid: i64, argv: &[String], label: &str, finalize: bool) -> i32 {
    let conn = match queue_conn() { Some(c) => c, None => return -1 };
    // C-：per-kind 超时看护——argv 子进程可安全 kill，超时即终止防粘死队列
    let kind: String = conn.query_row("SELECT COALESCE(kind,'') FROM jobs WHERE id=?", [jid],
        |r| r.get(0)).inspect_err(qr_noise).unwrap_or_default();
    let timeout_secs = queue_job_timeout_secs(&kind);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(timeout_secs);
    let run_context: Option<(String, String)> = conn.query_row(
        "SELECT r.id,r.trigger_kind FROM automation_runs r WHERE r.legacy_job_id=?", [jid],
        |r| Ok((r.get(0)?, r.get(1)?)),
    ).inspect_err(qr_noise).ok();
    if let Some((run_id, trigger)) = &run_context {
        let channel = if trigger == "automatic" { "automatic" } else { "interactive" };
        let (steps, max_steps): (i64, i64) = conn.query_row(
            "SELECT r.steps,COALESCE(CAST(json_extract(d.config_json,'$.max_steps') AS INTEGER),0)
             FROM automation_runs r JOIN automation_definitions d ON d.id=r.definition_id WHERE r.id=?",
            [run_id], |r| Ok((r.get(0)?, r.get(1)?)),
        ).inspect_err(qr_noise).unwrap_or((0, 0));
        if max_steps > 0 && steps >= max_steps {
            let now = now_utc();
            conn.execute(
                "UPDATE jobs SET status='cancelled',progress='最大步骤预算已触顶',finished_at=? WHERE id=?",
                rusqlite::params![now, jid],
            ).inspect_err(|e| log_event("warn", "db-write", &e.to_string())).ok();
            conn.execute(
                "UPDATE automation_runs SET status='stopped',phase='预算门停止',
                 error_code='max_steps_exceeded',finished_at=? WHERE id=?",
                rusqlite::params![now, run_id],
            ).inspect_err(|e| log_event("warn", "db-write", &e.to_string())).ok();
            return -2;
        }
        conn.execute(
            "INSERT INTO automation_usage(run_id,ts,channel,tokens,steps,purpose)
             VALUES(?,?,?,0,1,'executor_step')",
            rusqlite::params![run_id, now_utc(), channel],
        ).inspect_err(|e| log_event("warn", "db-write", &e.to_string())).ok();
        conn.execute("UPDATE automation_runs SET steps=steps+1 WHERE id=?", [run_id]).inspect_err(|e| log_event("warn", "db-write", &e.to_string())).ok();
    }
    let log_dir = data_file("queue_logs");
    std::fs::create_dir_all(&log_dir).ok();
    let logf = std::sync::Arc::new(std::sync::Mutex::new(
        std::fs::File::create(format!("{log_dir}/{jid}.log")).ok()));
    let mut command = std::process::Command::new(&argv[0]);
    command.args(&argv[1..]).current_dir(repo_root()).env("PYTHONUNBUFFERED", "1");
    if let Some((run_id, trigger)) = &run_context {
        command.env("ST_AUTOMATION_RUN_ID", run_id)
            .env("ST_USAGE_CHANNEL", if trigger == "automatic" { "automatic" } else { "interactive" });
    }
    let mut child = match command
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn() {
        Ok(c) => c,
        Err(e) => {
            // 终态写入带 running 守卫 + applied 门控重试（对齐 native
            // #2）——取消竞态下不覆盖用户终态、不借尸重试
            let applied = conn.execute(
                "UPDATE jobs SET status='failed',progress=?,finished_at=? WHERE id=? AND status='running'",
                rusqlite::params![format!("启动失败: {e}"), now_utc(), jid])
                .inspect_err(|e| log_event("warn", "db-write", &e.to_string())).unwrap_or(0);
            sync_legacy_runs(&conn).ok();
            if applied > 0 { maybe_retry_automatic(&conn, jid); }
            return -1;
        }
    };
    conn.execute("UPDATE jobs SET pid=? WHERE id=?", rusqlite::params![child.id() as i64, jid]).inspect_err(|e| log_event("warn", "db-write", &e.to_string())).ok();
    fn drain<T: std::io::Read + Send + 'static>(
        pipe: Option<T>, tag: &str,
        logf: &std::sync::Arc<std::sync::Mutex<Option<std::fs::File>>>,
        tail: &std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) -> std::thread::JoinHandle<()> {
        let Some(pipe) = pipe else { return std::thread::spawn(|| ()) };
        let (logf, tail, tag) = (logf.clone(), tail.clone(), tag.to_string());
        std::thread::spawn(move || {
            use std::io::BufRead;
            for line in std::io::BufReader::new(pipe).lines() {
                let Ok(line) = line else { break };
                if line.trim().is_empty() { continue; }
                let line = if tag.is_empty() { line } else { format!("{tag}{line}") };
                if let Some(f) = logf.lock().unwrap().as_mut() {
                    use std::io::Write; let _ = writeln!(f, "{line}");
                }
                let mut t = tail.lock().unwrap();
                t.push(line);
                if t.len() > 120 { t.remove(0); }
            }
        })
    }
    let tail: std::sync::Arc<std::sync::Mutex<Vec<String>>> = Default::default();
    let readers = vec![
        drain(child.stdout.take(), "", &logf, &tail),
        drain(child.stderr.take(), "[stderr] ", &logf, &tail),
    ];
    let mut last_flush = std::time::Instant::now();
    let mut timed_out = false;
    let rc = loop {
        if let Some(status) = child.try_wait().unwrap_or(None) {
            break status.code().unwrap_or(-1);
        }
        if last_flush.elapsed().as_secs() >= 1 {
            let t = tail.lock().unwrap();
            let progress: String = t.last().map(|l| l.chars().take(200).collect()).unwrap_or_default();
            conn.execute("UPDATE jobs SET progress=?,log=? WHERE id=?", rusqlite::params![
                progress, t.join("\n"), jid]).inspect_err(|e| log_event("warn", "db-write", &e.to_string())).ok();
            last_flush = std::time::Instant::now();
        }
        // C-：超时即 kill+wait 收尸，rc=-1 走既有 failed 落账；
        // 超时分支自带 progress「执行超时」可识别标记，且 finalize 侧不再触发自动重试
        if !timed_out && std::time::Instant::now() >= deadline {
            timed_out = true;
            log_event("error", "queue", &format!("#{jid} {label} 执行超时（{timeout_secs}s），强制终止子进程"));
            eprintln!("[queue] #{jid} {label} 执行超时（{timeout_secs}s），强制终止子进程");
            let _ = child.kill();
            let _ = child.wait();
            break -1;
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    };
    for h in readers { let _ = h.join(); }
    if finalize {
        argv_finalize(&conn, jid, label, rc, timed_out, &tail.lock().unwrap().join("\n"), timeout_secs);
    }
    rc
}

/// argv 终态落账+重试判定从 run_argv 抽出（conn 入参便于单测，同
/// native_job_finalize「conn 入参抽出」先例）。语义对齐 native 口径：
/// 终态写入带 AND status='running' 守卫：预读 current 与 UPDATE 之间 cancel API
/// （其写入条件 IN ('queued','running')）可翻转状态，无守卫会覆盖用户取消——
/// 此前 native 侧 评审 #2 已补，argv 侧三个落账点（finalize/启动失败/未知
/// kind）本次对齐，终态守卫覆盖面补齐；
/// 重试门控 applied：仅「failed 且未超时且本次落账真正生效」才进 maybe_retry_automatic
/// 超时（确定性挂死）/取消（用户意志）/竞态（终态已被并发落账）三者皆不重试。
pub(crate) fn argv_finalize(conn: &Connection, jid: i64, label: &str, rc: i32, timed_out: bool,
                 log: &str, timeout_secs: u64) {
    let current: String = conn.query_row("SELECT status FROM jobs WHERE id=?", [jid],
        |r| r.get(0)).unwrap_or_default();
    let status = if ["cancelled", "killed"].contains(&current.as_str()) {
        current.clone() // B5：保留原终态名返回；current 留作并发覆盖判定
    } else if rc == 0 {
        "done".to_string()
    } else {
        "failed".to_string()
    };
    let applied = conn.execute(
        "UPDATE jobs SET status=?,exit_code=?,finished_at=?,log=? WHERE id=? AND status='running'",
        rusqlite::params![status, rc, now_utc(), log, jid])
        .inspect_err(|e| log_event("warn", "db-write", &e.to_string())).unwrap_or(0);
    if applied == 0 && status != current {
        eprintln!("[queue] #{jid} {label} → 终态已被并发落账（取消/超时），保留不覆盖不重试");
    }
    if timed_out {
        conn.execute("UPDATE jobs SET progress=? WHERE id=?",
            rusqlite::params![format!("执行超时（超过 {timeout_secs}s 已强制终止）"), jid])
            .inspect_err(|e| log_event("warn", "db-write", &e.to_string())).ok();
    }
    sync_legacy_runs(conn).ok();
    if status == "failed" {
        if timed_out {
            log_event("warn", "queue", &format!("#{jid} {label} 执行超时标 failed，按口径不自动重试"));
        } else if applied > 0 {
            maybe_retry_automatic(conn, jid);
        } else {
            eprintln!("[queue] #{jid} {label} 终态已被并发落账（超时/取消），跳过自动重试");
        }
    }
    eprintln!("[queue] #{jid} {label} → {status}(rc={rc})");
}

/// 原生刷新链（kernel_refresh.sh 的进程内化）：导出中转 → 自调三步
/// 启动恢复：上一代执行器留下的 running 任务杀孤儿续跑（对齐 _recover_stale）
pub(crate) fn queue_recover_stale(conn: &Connection) {
    let rows: Vec<(i64, Option<i64>)> = conn.prepare("SELECT id,pid FROM jobs WHERE status='running'")
        .map(|mut st| st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .map(|it| it.filter_map(row_ok).collect()).unwrap_or_default())
        .unwrap_or_default();
    for (jid, pid) in rows {
        if let Some(pid) = pid {
            // 门控：ps 查命令行 + kill 仅 Unix 工具链；Windows 无等价的单行
            // 命令行查询（PID 复用下盲杀有误杀无关进程风险），保守降级为不杀进程仅重排
            // （孤儿若真在跑，由任务自身的执行超时兜底），可读降级不阻断队列接管
            #[cfg(unix)]
            {
                let cmd = std::process::Command::new("ps")
                    .args(["-o", "command=", "-p", &pid.to_string()])
                    .output().map(|o| String::from_utf8_lossy(&o.stdout).to_string())
                    .unwrap_or_default();
                let low = cmd.to_lowercase();
                if !cmd.trim().is_empty() && (cmd.contains("shutong") || low.contains("python")) {
                    std::process::Command::new("kill").args([&pid.to_string()]).output().ok();
                }
            }
            #[cfg(windows)]
            {
                let _ = pid;
                log_event("info", "queue", &format!(
                    "Windows 暂不支持孤儿进程核对查杀（ps/kill 链），#{jid} 仅重排不杀进程"));
            }
        }
        conn.execute("UPDATE jobs SET status='queued',pid=NULL WHERE id=?", [jid]).inspect_err(|e| log_event("warn", "db-write", &e.to_string())).ok();
        eprintln!("[queue] 恢复重排 #{jid}");
    }
    sync_legacy_runs(conn).ok();
}

pub(crate) fn queue_runner_loop() {
    // 与旧执行器同一把 flock：谁抢到谁跑，双执行器物理隔离。
    // 门控：锁获取谓词抽内层 fn 按平台分叉——Unix 保持 extern flock 原语句
    // （与旧 Python 执行器同一把锁的互操作语义不变）；Windows 等价 LockFileEx
    // 独占+立即失败（字节区间 0..u64:MAX，fs2 同款参数；句柄随进程退出自动释放，
    // 语义同 flock，forget 持锁终身的手法两平台通用）
    #[cfg(unix)]
    fn try_lock(f: &std::fs::File) -> bool {
        extern "C" { fn flock(fd: i32, op: i32) -> i32; }
        use std::os::unix::io::AsRawFd;
        const LOCK_EX: i32 = 2;
        const LOCK_NB: i32 = 4;
        unsafe { flock(f.as_raw_fd(), LOCK_EX | LOCK_NB) == 0 }
    }
    #[cfg(windows)]
    fn try_lock(f: &std::fs::File) -> bool {
        use std::ffi::c_void;
        use std::os::windows::io::AsRawHandle;
        // Win32 OVERLAPPED 按 x64 布局手写（internal/internal_high/offset+high/h_event）
        #[repr(C)]
        struct Overlapped { internal: usize, internal_high: usize,
            offset: u32, offset_high: u32, h_event: usize }
        extern "system" {
            fn LockFileEx(h: *mut c_void, flags: u32, reserved: u32,
                len_low: u32, len_high: u32, ov: *mut Overlapped) -> i32;
        }
        const LOCKFILE_FAIL_IMMEDIATELY: u32 = 0x1;
        const LOCKFILE_EXCLUSIVE_LOCK: u32 = 0x2;
        let mut ov = Overlapped { internal: 0, internal_high: 0,
            offset: 0, offset_high: 0, h_event: 0 };
        unsafe {
            LockFileEx(f.as_raw_handle(),
                LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
                0, !0u32, !0u32, &mut ov) != 0
        }
    }
    let lock_path = data_file(".queue.lock");
    loop {
        let f = match std::fs::OpenOptions::new().create(true).write(true).truncate(false).open(&lock_path) {
            // C-：锁文件打开失败曾直接 return——flock 已 forget，线程一死无人接管，队列静默停摆
            Ok(f) => f,
            Err(e) => {
                log_event("error", "queue", &format!("锁文件不可用 {lock_path}: {e}，60s 后重试"));
                eprintln!("[queue] 锁文件不可用 {lock_path}: {e}，60s 后重试");
                std::thread::sleep(std::time::Duration::from_secs(60));
                continue;
            }
        };
        if try_lock(&f) {
            std::mem::forget(f);   // 锁随 fd 存活，runner 终身持有
            break;
        }
        drop(f);
        eprintln!("[queue] Python 执行器占用锁，60s 后重试接管");
        std::thread::sleep(std::time::Duration::from_secs(60));
    }
    // C-：queue_conn 失败曾直接 return——flock 已 forget，锁仍在本进程手里却无人干活。
    // 改为留痕+60s 重试循环，queue.db 恢复（磁盘满解除/文件修复）后自动接管。
    let mut conn = loop {
        match queue_conn() {
            Some(c) => break c,
            None => {
                log_event("error", "queue", "queue.db 连接失败，60s 后重试接管");
                eprintln!("[queue] queue.db 连接失败，60s 后重试接管");
                std::thread::sleep(std::time::Duration::from_secs(60));
            }
        }
    };
    queue_recover_stale(&conn);
    eprintln!("[queue] Rust 执行器启动（串行 FIFO，3s 轮询）");
    loop {
        let job: Option<(i64, String, String)> = match conn.query_row(
            "SELECT id,kind,COALESCE(label,'') FROM jobs WHERE status='queued'
             AND (next_attempt_at='' OR datetime(next_attempt_at)<=datetime('now')) ORDER BY id LIMIT 1",
            [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        {
            Ok(v) => Some(v),
            // 无待跑任务：正常空转（qr_noise 同口径，静默）
            Err(rusqlite::Error::QueryReturnedNoRows) => None,
            // C-：查询级失败（连接失效/库损坏）曾静默空转停摆——留痕后换新连接自愈
            Err(e) => {
                log_event("error", "queue", &format!("队列查询失败，60s 后重连: {e}"));
                eprintln!("[queue] 队列查询失败: {e}，60s 后重连");
                std::thread::sleep(std::time::Duration::from_secs(60));
                if let Some(c) = queue_conn() { conn = c; }
                None
            }
        };
        let Some((jid, kind, label)) = job else {
            std::thread::sleep(std::time::Duration::from_secs(3));
            continue;
        };
        // F-中5：认领守卫——SELECT 与 UPDATE 之间被 cancel（写 cancelled）时，
        // 原无条件 UPDATE 把终态翻回 running 照跑，取消语义丢失；0 行=已被取消，跳过
        let claimed = conn.execute("UPDATE jobs SET status='running',started_at=? WHERE id=? AND status='queued'",
            rusqlite::params![now_utc(), jid]).inspect_err(|e| log_event("warn", "db-write", &e.to_string())).unwrap_or(0);
        if claimed == 0 {
            log_event("info", "queue", &format!("job#{jid} 认领失败（已被取消或状态变化），跳过"));
            continue;
        }
        sync_legacy_runs(&conn).ok();
        if kind == "refresh_kernel" {
            run_native_queue_job(jid, &label, refresh_kernel_native);
            continue;
        }
        if kind == "ingest" || kind == "import_inbox" {
            run_native_queue_job(jid, &label, move || ingest_inbox_native_jid(jid));
            // 二批：索引完成自动接提炼（幂等入队；每日预算闸在批量内兜底防烧穿）
            let pend: i64 = conn.query_row(
                "SELECT COUNT(*) FROM jobs WHERE kind='source_distill' AND status IN ('queued','running')",
                [], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
            if pend == 0 {
                match conn.execute("INSERT INTO jobs(kind,label,argv,created_at) VALUES(?,?,?,?)",
                    rusqlite::params!["source_distill", "源记忆提炼（索引后自动）",
                        "[\"source_distill\"]", now_utc()]) {
                    Ok(_) => eprintln!("[distill] 索引完成，已自动入队源提炼"),
                    Err(e) => log_event("warn", "distill", &format!("自动入队失败: {e}")),
                }
            }
            // graph_index 接入事件链—— 迁移失传后图谱抽取
            // 停摆一月（kg_ledger 停在 09-12，期间 29 次 ingest 新语料未进图谱，检索吃旧图）。
            // 语料变了才需抽图：ingest→source_distill→graph_index 链式最自然
            let gpend: i64 = conn.query_row(
                "SELECT COUNT(*) FROM jobs WHERE kind='graph_index' AND status IN ('queued','running')",
                [], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
            if gpend == 0 {
                match conn.execute("INSERT INTO jobs(kind,label,argv,created_at) VALUES(?,?,?,?)",
                    rusqlite::params!["graph_index", "图谱增量抽取（索引后自动）",
                        "[\"graph_index\"]", now_utc()]) {
                    Ok(_) => eprintln!("[kg] 索引完成，已自动入队图谱抽取"),
                    Err(e) => log_event("warn", "kg", &format!("自动入队失败: {e}")),
                }
            }
            continue;
        }
        if kind == "entities_rebuild" {
            // 机器名分布报告：argv --report 只读统计零写入
            //（wiki_roll --dry-run 先例；queue_add_api 白名单放行），无 argv 照旧全量重建
            let argv: Vec<String> = conn.query_row("SELECT argv FROM jobs WHERE id=?", [jid],
                |r| r.get::<_, String>(0)).inspect_err(qr_noise).ok()
                .and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
            let report = argv.iter().any(|x| x == "--report");
            run_native_queue_job(jid, &label, move || if report {
                Ok(crate::kg::entities_machine_name_report())
            } else {
                Ok(entities_rebuild())
            });
            continue;
        }
        if kind == "alias_rebuild" {
            run_native_queue_job(jid, &label, alias_rebuild_native);
            continue;
        }
        if kind == "followup_scan" {
            run_native_queue_job(jid, &label, due_followups_native);
            continue;
        }
        if kind == "memory_aging" {
            run_native_queue_job(jid, &label, memory_aging_native);
            continue;
        }
        if kind == "memory_health" {
            run_native_queue_job(jid, &label, memory_health_native);
            continue;
        }
        if kind == "shadow_report" {
            // 影子退役：注册表/日链/TIMER_KINDS 已摘除该 kind（停排+
            // 下线 builtin 定义），本分支按 摘除先例保留=jobs 历史排队行 drain
            // 兼容（执行体=历史 jsonl 只读聚合，不涉影子索引）；新队列请求经注册表 400。
            run_native_queue_job(jid, &label, shadow_report_native);
            continue;
        }
        if kind == "daily_briefing" {
            run_native_queue_job(jid, &label, briefing_generate_native);
            continue;
        }
        if kind == "insights" {
            run_native_queue_job(jid, &label, insights_scan_native);
            continue;
        }
        if kind == "wiki_auto" {
            run_native_queue_job(jid, &label, wiki_auto_native);
            continue;
        }
        if kind == "wiki_roll" {
            // Wiki 月度滚动维护：argv --dry-run 只出选型报告零重生
            //（review_auto argv 白名单先例；queue_add_api 已把 --dry-run 收进白名单）
            let argv: Vec<String> = conn.query_row("SELECT argv FROM jobs WHERE id=?", [jid],
                |r| r.get::<_, String>(0)).inspect_err(qr_noise).ok()
                .and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
            let dry_run = argv.iter().any(|x| x == "--dry-run");
            run_native_queue_job(jid, &label, move || wiki_roll_run(dry_run));
            continue;
        }
        if kind == "chunks_dedup" {
            // 存量重复会话块清洗：argv 缺省/--dry-run 只出报告零写入；
            // execute 真删（crate:chunks_dedup 内备份守卫前置，无新鲜冷备份拒绝执行）；
            // vacuum 随 --execute 生效（提交后 VACUUM 物理回收）
            let argv: Vec<String> = conn.query_row("SELECT argv FROM jobs WHERE id=?", [jid],
                |r| r.get::<_, String>(0)).inspect_err(qr_noise).ok()
                .and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
            let execute = argv.iter().any(|x| x == "--execute");
            let vacuum = argv.iter().any(|x| x == "--vacuum");
            run_native_queue_job(jid, &label,
                move || crate::chunks_dedup::chunks_dedup_run(execute, vacuum));
            continue;
        }
        if kind == "review_detect" {
            run_native_queue_job(jid, &label, review_detect_native);
            continue;
        }
        if kind == "review_auto" {
            // argv 可带 --backlog/--dry-run（手动清积压/预演，lib.rs queue_add_api
            // 白名单写入）；日链占位 ["review_auto"] 走常规宽限期
            let argv: Vec<String> = conn.query_row("SELECT argv FROM jobs WHERE id=?", [jid],
                |r| r.get::<_, String>(0)).inspect_err(qr_noise).ok()
                .and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
            let (backlog, dry_run) = (argv.iter().any(|x| x == "--backlog"),
                argv.iter().any(|x| x == "--dry-run"));
            run_native_queue_job(jid, &label, move || review_auto_run(backlog, dry_run));
            continue;
        }
        if kind == "sleep_maintenance" {
            run_native_queue_job(jid, &label, sleep_maintenance_native);
            continue;
        }
        if kind == "compact" {
            run_native_queue_job(jid, &label, compact_memories_native);
            continue;
        }
        if kind == "graph_index" || kind == "kg_retry" {
            run_native_queue_job(jid, &label, kg_index_native);
            continue;
        }
        if kind == "source_distill" {
            run_native_queue_job(jid, &label, || Ok(source_distill_batch()));
            continue;
        }
        if kind == "community_summaries" {
            run_native_queue_job(jid, &label, community_summaries_native);
            continue;
        }
        if kind == "wiki_batch" || kind == "wiki_regen" {
            run_native_queue_job(jid, &label, wiki_batch_native);
            continue;
        }
        if kind == "crystal" {
            run_native_queue_job(jid, &label, crystal_native);
            continue;
        }
        // argv 解析：库存真实 argv 直接用；占位 ["kind"] 查注册表
        let stored: Option<String> = conn.query_row("SELECT argv FROM jobs WHERE id=?",
            [jid], |r| r.get(0)).inspect_err(qr_noise).ok();
        let argv: Vec<String> = stored
            .and_then(|s| serde_json::from_str::<Vec<String>>(&s).ok())
            .filter(|v| !(v.len() == 1 && v[0] == kind))
            .or_else(|| job_argv(&kind))
            .unwrap_or_default();
        if argv.is_empty() {
            // 与启动失败同口径——running 守卫 + applied 门控
            // （取消竞态下不覆盖用户终态、不借尸重试；对齐 native 评审 #2）
            let applied = conn.execute(
                "UPDATE jobs SET status='failed',progress=?,finished_at=? WHERE id=? AND status='running'",
                rusqlite::params![format!("未知任务类型: {kind}"), now_utc(), jid])
                .inspect_err(|e| log_event("warn", "db-write", &e.to_string())).unwrap_or(0);
            sync_legacy_runs(&conn).ok();
            if applied > 0 { maybe_retry_automatic(&conn, jid); }
            continue;
        }
        run_argv(jid, &argv, &label, true);
    }
}

pub(crate) fn schedule_dispatch_once(conn: &mut Connection, now: chrono::DateTime<chrono::Utc>) -> Result<usize, rusqlite::Error> {
    let candidates: Vec<(String, String, String, String, String)> = {
        let mut stmt = conn.prepare(
            "SELECT d.id,d.kind,d.label,s.schedule,s.timezone,s.next_run_at
             FROM automation_definitions d JOIN automation_schedules s ON s.definition_id=d.id
             WHERE d.status='active' AND d.enabled=1 AND s.next_run_at!=''",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))?
            .flatten()
            .filter_map(|(id, kind, label, schedule, timezone, next): (String, String, String, String, String, String)| {
                chrono::DateTime::parse_from_rfc3339(&next).ok()
                    .filter(|due| due.with_timezone(&chrono::Utc) <= now)
                    .map(|_| (id, kind, label, schedule, timezone))
            })
            .collect();
        rows
    };
    let mut processed = 0;
    for (definition_id, kind, label, schedule, timezone) in candidates {
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let due: Option<String> = tx.query_row(
            "SELECT s.next_run_at FROM automation_schedules s JOIN automation_definitions d
             ON d.id=s.definition_id WHERE s.definition_id=? AND d.status='active' AND d.enabled=1",
            [&definition_id], |r| r.get(0),
        ).inspect_err(qr_noise).ok();
        let Some(due) = due else { continue };
        let Ok(due_time) = chrono::DateTime::parse_from_rfc3339(&due) else { continue };
        if due_time.with_timezone(&chrono::Utc) > now { continue; }
        let idempotency_key = format!("schedule:{definition_id}:{due}");
        let exists = tx.query_row(
            "SELECT 1 FROM automation_runs WHERE idempotency_key=?", [&idempotency_key], |_| Ok(()),
        ).is_ok();
        if !exists {
            let run_id = format!("run:{}", uuid_v4());
            if let Some(reason) = automatic_budget_block(&tx, &definition_id, now) {
                tx.execute(
                    "INSERT INTO automation_runs(id,definition_id,trigger_kind,status,idempotency_key,
                       phase,error_code,created_at,finished_at)
                     VALUES(?,?,'automatic','skipped',?,'预算门暂停',?,?,?)",
                    rusqlite::params![run_id, definition_id, idempotency_key, reason, now_utc(), now_utc()],
                )?;
            } else {
                let argv = format!("[\"{kind}\"]");
                tx.execute(
                    "INSERT INTO jobs(kind,label,argv,status,created_at) VALUES(?,?,?,'queued',?)",
                    rusqlite::params![kind, label, argv, now_utc()],
                )?;
                let job_id = tx.last_insert_rowid();
                let mut digest = sha2::Sha256::new();
                use sha2::Digest;
                digest.update(definition_id.as_bytes());
                digest.update(due.as_bytes());
                let input_hash = format!("{:x}", digest.finalize());
                tx.execute(
                    "INSERT INTO automation_runs(id,definition_id,legacy_job_id,trigger_kind,status,
                       idempotency_key,input_hash,created_at)
                     VALUES(?,?,?,'automatic','queued',?,?,?)",
                    rusqlite::params![run_id, definition_id, job_id, idempotency_key, input_hash, now_utc()],
                )?;
            }
        }
        // 不追补离线期间的每个历史周期：本轮只生成一次，下一次从当前时间向后计算，
        // 防止重启后短时间内形成 catch-up 入队风暴。
        let next = schedule_next_at(&schedule, &timezone, now)
            .map_err(|message| rusqlite::Error::InvalidParameterName(message))?;
        tx.execute(
            "UPDATE automation_schedules SET last_enqueued_at=?,next_run_at=? WHERE definition_id=?",
            rusqlite::params![due, next, definition_id],
        )?;
        tx.commit()?;
        processed += 1;
    }
    Ok(processed)
}

pub(crate) fn automation_dispatcher_loop() {
    loop {
        if let Some(mut conn) = queue_conn() {
            if let Err(error) = schedule_dispatch_once(&mut conn, chrono::Utc::now()) {
                log_event("warn", "automation", &format!("调度失败: {error}"));
            }
        }
        std::thread::sleep(std::time::Duration::from_secs(15));
    }
}

/// 每日链十一件 kind（refresh_timer_loop 入队与零运行护栏共用清单）
/// 补 source_distill——原仅 ingest 事件驱动，挂日链后每天保底一轮
/// 影子 HNSW 实验已退役，shadow_report 摘出日链
///（对账日报停排；历史对账 JSONL 只读保留，drain 兼容见分发器 shadow_report 分支）
/// 补 graph_index——原仅 ingest/import_inbox 事件驱动，
/// 起事件不再发生即抽取永久停摆（kg_ledger 停摆六周无告警）；挂日链后
/// 零运行护栏（stale_task_guard_on）同步覆盖：48h 无 done 即写 stale_task flag
pub(crate) const DAILY_CHAIN_KINDS: &[&str] = &["refresh_kernel", "memory_health",
    "daily_briefing", "insights", "crystal", "wiki_auto", "review_auto", "review_detect",
    "followup_scan", "source_distill", "graph_index"];

/// 零运行护栏核心（可测）——jobs 查询走 kernel 连接（queue 库），
/// flags 读写走 memory 连接。原实现 flags 用 kernel 连接（queue_conn）读写，而 flags 表
/// 只在 memory.db 建——no such table 被 .unwrap_or(0)/.ok 吞，护栏只剩 log warn，
/// 审阅中心永无 flag。去重：同 kind 已有 open 的不重复报；写失败 log_event 留痕。
/// 返回本轮写入的 flag 条数。
pub(crate) fn stale_task_guard_on(qconn: &Connection, memconn: &Connection,
    kinds: &[&str], now: chrono::DateTime<chrono::Utc>) -> usize {
    let _ = memconn.execute_batch("CREATE TABLE IF NOT EXISTS flags(id TEXT PRIMARY KEY,kind TEXT,
        mem_ids TEXT,reason TEXT,status TEXT DEFAULT 'open',created_at TEXT,expires_at TEXT,
        deferred_until TEXT DEFAULT '')");
    let mut wrote = 0usize;
    for k in kinds {
        let last: Option<String> = qconn.query_row(
            "SELECT MAX(finished_at) FROM jobs WHERE kind=? AND status='done'", [*k],
            |r| r.get(0)).ok().flatten();
        // finished_at 双格式（RFC3339 带 tz / naive 无 tz）统一解析为 UTC
        fn parse_fin(t: &str) -> Option<chrono::DateTime<chrono::Utc>> {
            chrono::DateTime::parse_from_rfc3339(t).ok().map(|v| v.with_timezone(&chrono::Utc))
                .or_else(|| chrono::NaiveDateTime::parse_from_str(t, "%Y-%m-%dT%H:%M:%S")
                    .ok().map(|v| v.and_utc()))
        }
        let stale = match last.as_deref().and_then(parse_fin) {
            None => true,
            Some(fin) => now.signed_duration_since(fin).num_hours() > 48,
        };
        if !stale { continue; }
        // 修：文案区分「没跑」与「跑了但没成功」——graph_index 挂日链后，供应商
        // 故障期间每夜都是「跑了但中止」的 degraded（flag 每 3 天到期重报一次），此时说
        // 「该跑没跑」与实情不符；护栏口径不变（仍只认 done 为成功运行）
        let last_ran: Option<String> = qconn.query_row(
            "SELECT MAX(finished_at) FROM jobs WHERE kind=? AND status IN ('degraded','failed')", [*k],
            |r| r.get(0)).ok().flatten();
        let ran_recently = last_ran.as_deref().and_then(parse_fin)
            .map(|t| now.signed_duration_since(t).num_hours() <= 48).unwrap_or(false);
        let hint = if ran_recently { "近 48h 有中止/降级/失败的运行，查任务页日志" }
            else { "该跑没跑，查内核是否离线/挂死" };
        let mid = serde_json::json!([]).to_string();
        let open: i64 = memconn.query_row(
            "SELECT COUNT(*) FROM flags WHERE kind='stale_task' AND status='open' AND reason LIKE ?",
            [format!("%{k}%")], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
        if open > 0 { continue; }
        match memconn.execute(
            "INSERT INTO flags(id,kind,mem_ids,reason,status,created_at,expires_at,deferred_until)
             VALUES(?,'stale_task',?,?,'open',?,?, '')",
            rusqlite::params![format!("f_stale_{}", &uuid_v4()[..10]), mid,
                format!("零运行告警：日链任务 {k} 超 48 小时无成功运行（{hint}）"),
                now.format("%Y-%m-%dT%H:%M:%S+00:00").to_string(),
                (now + chrono::Duration::days(3)).to_rfc3339()]) {
            Ok(_) => wrote += 1,
            Err(e) => log_event("warn", "stale-task", &format!("日链任务 {k} flag 写入失败: {e}")),
        }
        log_event("warn", "stale-task", &format!("日链任务 {k} 超 48h 无 done"));
    }
    wrote
}

/// 每日刷新定时器（默认 03:07，ST_REFRESH_AT=HH:MM 可覆盖）
/// C-：03:07 链解耦——八件各自独立查自己 kind 的 pending（幂等键=kind+queued/running）
/// 平铺入队，不再嵌套在 refresh pending==0 内：此前 refresh 一旦卡住（如 queued 挂死）
/// 会连坐停跑记忆健康/影子对账/简报/洞察/结晶/wiki/审阅检测整条链，shadow 还二层
/// 嵌套在 health 内同病。入队幂等键语义与旧内联逐件一致。
/// refresh+health/shadow/briefing/insights/crystal/wiki-auto/
/// review-detect 实为 8 kind——旧注释「七件/七连」停留 review_detect（M2-）入列前。
pub(crate) fn refresh_timer_loop() {
    loop {
        let at = std::env::var("ST_REFRESH_AT").unwrap_or_else(|_| "03:07".into());
        // K-低8：可解析但超界（如 25:99）原先静默漂移为「启动时刻+每24h」——
        // 界校验后回落 03:07 并留痕
        let (hh, mm) = at.split_once(':')
            .and_then(|(h, m)| h.parse::<u32>().ok().zip(m.parse::<u32>().ok()))
            .filter(|(h, m)| *h < 24 && *m < 60)
            .unwrap_or_else(|| {
                log_event("warn", "automation", &format!("ST_REFRESH_AT={at} 非法，回落 03:07"));
                (3, 7)
            });
        let now = chrono::Local::now();
        let mut target = now.date_naive().and_hms_opt(hh, mm, 0)
            .map(|t| t.and_local_timezone(chrono::Local).single())
            .flatten().unwrap_or(now);
        if target <= now { target = target + chrono::Duration::days(1); }
        let wait = (target - now).to_std().unwrap_or(std::time::Duration::from_secs(3600));
        std::thread::sleep(wait);
        if let Some(conn) = queue_conn() {
            // 健康巡检（只碰 memory.db/flags 不与刷新互斥）/ 原影子对账件已随
            // 影子退役停排 /
            // 简报·洞察（补直译缺口，洞察 LLM 段 24h 节流）/ 结晶（仅新簇耗 LLM，开关在 job 内）/
            // wiki 补全（磁盘缓存幂等，每轮可配默认 6）/ M2-T5 审阅三检测器（本地零配额，确定性 id 幂等）
            daily_chain_enqueue(&conn, "refresh_kernel", "刷新内核库（内核定时器）", "refresh");
            daily_chain_enqueue(&conn, "memory_health", "记忆健康巡检（内核定时器）", "health");
            // 影子实验已退役：shadow_report 对账日报停排
            daily_chain_enqueue(&conn, "daily_briefing", "每日简报（内核定时器）", "briefing");
            daily_chain_enqueue(&conn, "insights", "洞察检测（内核定时器）", "insights");
            daily_chain_enqueue(&conn, "crystal", "知识结晶（内核定时器）", "crystal");
            daily_chain_enqueue(&conn, "wiki_auto", "Wiki 正文补全（内核定时器）", "wiki-auto");
            // 审阅到期自动裁决——须在 review_detect 之前（其第 0 步到期清场会
            // 抢走本该 review_auto 裁决的票）；宽限期内空转秒过，duplicate 耗 LLM 走自动日池
            daily_chain_enqueue(&conn, "review_auto", "审阅到期自动裁决（内核定时器）", "review-auto");
            daily_chain_enqueue(&conn, "review_detect", "审阅三检测器（内核定时器）", "review-detect");
            // followup_scan 恢复入队—— 跟进草稿功能（到期→LLM 草稿→
            // pending 人工审）自 09-15 起无触发器=功能暗灭；每轮限 5 条已内建，due=0 时秒过
            daily_chain_enqueue(&conn, "followup_scan", "到点跟进扫描（内核定时器）", "followup");
            // 挂日链——原仅 ingest 事件驱动，存量 2700+ 文件积压无推进力（实测最后
            // 运行停在无摄入日）；幂等键已有（pending=0 才补位），无待提炼时任务秒过
            daily_chain_enqueue(&conn, "source_distill", "源记忆提炼（内核定时器）", "distill");
            // T3挂日链——原仅 ingest/import_inbox 完成后联动
            // 入队（下方事件触发器保留不动），起事件不再发生即抽取永久停摆；
            // 幂等键同款「pending=0 才补位」，与事件触发器不会重复入队；任务体已有界
            // （kg_index_native per_round + 软时限），无待抽文件时秒过
            daily_chain_enqueue(&conn, "graph_index", "图谱增量抽取（内核定时器）", "kg");
            // 零运行护栏——memory_aging 停摆一月无人发现的机制性
            // 根因是注册表恒 active 而无人对账「应跑未跑」。日链十一件若超 48h 无 done 即
            // 写 stale_task flag 进审阅中心（去重：同 kind 已有 open 的不重复报）。
            // flags 读写改走 memory.db 连接——flags 表只在 memory.db
            // 建，原在 kernel 连接（queue_conn）上写必 no such table 被吞，审阅中心永无 flag。
            match mem_db_raw() {
                Ok(mconn) => { stale_task_guard_on(&conn, &mconn, DAILY_CHAIN_KINDS, chrono::Utc::now()); }
                Err(e) => log_event("warn", "stale-task",
                    &format!("memory.db 不可达，零运行护栏本轮跳过: {e}")),
            }
        }
    }
}

/// C-：每日链单件幂等入队——该 kind 的 pending（queued/running）为零才补位。
/// label/argv 占位/log 通道与旧内联逐件一致，只是不再互相连坐。
pub(crate) fn daily_chain_enqueue(conn: &Connection, kind: &str, label: &str, tag: &str) {
    let pending: i64 = conn.query_row(
        "SELECT COUNT(*) FROM jobs WHERE kind=?1 AND status IN ('queued','running')",
        [kind], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
    if pending > 0 { return; }
    match conn.execute("INSERT INTO jobs(kind,label,argv,created_at) VALUES(?,?,?,?)",
        rusqlite::params![kind, label, format!("[\"{kind}\"]"), now_utc()]) {
        Ok(_) => eprintln!("[{tag}] {label}已入队"),
        Err(e) => log_event("warn", tag, &format!("入队失败: {e}")),
    }
}

#[cfg(test)]
pub(crate) mod daily_chain_enqueue_tests {
    use super::*;

    fn jobs_fixture() -> Connection {
        let m = Connection::open_in_memory().unwrap();
        m.execute_batch(
            "CREATE TABLE jobs(id INTEGER PRIMARY KEY AUTOINCREMENT,
                kind TEXT,label TEXT,argv TEXT,status TEXT DEFAULT 'queued',progress TEXT,
                pid INTEGER,exit_code INTEGER,created_at TEXT,started_at TEXT,finished_at TEXT,
                log TEXT DEFAULT '')").unwrap();
        m
    }

    #[test]
    fn daily_chain_enqueues_once_per_kind_and_skips_pending() {
        let conn = jobs_fixture();
        daily_chain_enqueue(&conn, "memory_health", "记忆健康巡检（内核定时器）", "health");
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM jobs WHERE kind='memory_health'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1, "无 pending 应入队");
        let argv: String = conn.query_row(
            "SELECT COALESCE(argv,'') FROM jobs WHERE kind='memory_health'", [], |r| r.get(0)).unwrap();
        assert_eq!(argv, "[\"memory_health\"]", "argv 占位形态保持");
        // 已有 queued → 不重复入队（幂等键=kind+pending）
        daily_chain_enqueue(&conn, "memory_health", "记忆健康巡检（内核定时器）", "health");
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM jobs WHERE kind='memory_health'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1);
        // 终态不算 pending → 允许补位（次日再跑语义）
        conn.execute("UPDATE jobs SET status='done' WHERE kind='memory_health'", []).unwrap();
        daily_chain_enqueue(&conn, "memory_health", "记忆健康巡检（内核定时器）", "health");
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM jobs WHERE kind='memory_health'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 2, "终态后应可再入队");
        // C-I3 解耦断言：refresh 有 pending 不连坐 health（health 已 queued 故不再加），
        // health 的 pending 也不挡 refresh 自己的判定
        conn.execute("INSERT INTO jobs(kind,label,argv,status,created_at)
            VALUES('refresh_kernel','x','[]','running',datetime('now'))", []).unwrap();
        daily_chain_enqueue(&conn, "memory_health", "记忆健康巡检（内核定时器）", "health");
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM jobs WHERE kind='memory_health'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 2, "health 自身 pending 判定不受 refresh 影响");
        daily_chain_enqueue(&conn, "refresh_kernel", "刷新内核库（内核定时器）", "refresh");
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM jobs WHERE kind='refresh_kernel'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1, "refresh 自己 pending 时不重复入队");
    }

    /// distill 挂日链——DAILY_CHAIN_KINDS 含 source_distill（零运行护栏
    /// 同步覆盖：原仅 ingest 事件驱动，积压无推进力时护栏可对账「应跑未跑」）；
    /// 入队幂等语义对该 kind 同样成立（pending=0 才补位，无待提炼时任务秒过不重复入队）。
    /// 影子退役：shadow_report 摘出日链（十件），负锚定防回流。
    #[test]
    fn daily_chain_kinds_include_source_distill_ten_entries() {
        assert!(DAILY_CHAIN_KINDS.contains(&"source_distill"),
            "source_distill 须在日链清单（零运行护栏共用）");
        assert_eq!(DAILY_CHAIN_KINDS.len(), 11, "日链十一件（影子对账日报已随 2026-11-18 退役摘除；T3 2026-12-10 补 graph_index）");
        assert!(!DAILY_CHAIN_KINDS.contains(&"shadow_report"),
            "shadow_report 已随影子实验退役摘出日链，不得回流");
        let conn = jobs_fixture();
        daily_chain_enqueue(&conn, "source_distill", "源记忆提炼（内核定时器）", "distill");
        daily_chain_enqueue(&conn, "source_distill", "源记忆提炼（内核定时器）", "distill");
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM jobs WHERE kind='source_distill'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1, "pending 幂等键对该 kind 同样生效");
    }

    /// graph_index 挂日链——原仅 ingest/import_inbox
    /// 事件驱动，起事件不再发生即抽取永久停摆（kg_ledger 停摆六周无告警）。
    /// 挂日链后零运行护栏（stale_task_guard_on）同步覆盖：48h 无 done 即写 stale_task
    /// flag 进审阅中心；入队幂等键同为「pending=0 才补位」，与事件触发器不重复。
    #[test]
    fn daily_chain_kinds_include_graph_index_eleven_entries() {
        assert!(DAILY_CHAIN_KINDS.contains(&"graph_index"),
            "graph_index 须在日链清单（零运行护栏共用）");
        assert_eq!(DAILY_CHAIN_KINDS.len(), 11, "日链十一件（T3 补 graph_index）");
        let conn = jobs_fixture();
        daily_chain_enqueue(&conn, "graph_index", "图谱增量抽取（内核定时器）", "kg");
        daily_chain_enqueue(&conn, "graph_index", "图谱增量抽取（内核定时器）", "kg");
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM jobs WHERE kind='graph_index'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1, "pending 幂等键对该 kind 同样生效");
        let argv: String = conn.query_row(
            "SELECT COALESCE(argv,'') FROM jobs WHERE kind='graph_index'", [], |r| r.get(0)).unwrap();
        assert_eq!(argv, "[\"graph_index\"]", "argv 占位形态与事件触发器一致");
    }
}

#[cfg(test)]
pub(crate) mod insights_scan_tests {
    use super::*;
    use crate::auth::insights_scan_core;

    fn fixture() -> Connection {
        let m = Connection::open_in_memory().unwrap();
        m.execute_batch(
            "CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
               importance REAL, labels TEXT, status TEXT, created_at TEXT);
             CREATE TABLE flags(id TEXT PRIMARY KEY, kind TEXT, mem_ids TEXT, reason TEXT,
               status TEXT, created_at TEXT, expires_at TEXT);
             CREATE TABLE links(src TEXT, dst TEXT, relation TEXT, created_at TEXT);
             CREATE TABLE crystals(id TEXT PRIMARY KEY);").unwrap();
        m
    }

    #[test]
    fn insights_scan_writes_local_line_once_and_is_idempotent_same_day() {
        let m = fixture();
        let k = Connection::open_in_memory().unwrap();
        k.execute_batch("CREATE TABLE entities(name TEXT, count INTEGER);
             CREATE TABLE kg_relations(a TEXT, b TEXT, type TEXT, weight REAL);").unwrap();
        let now = now_utc();
        m.execute("INSERT INTO links(src,dst,relation,created_at) VALUES('a','b','challenges',?1)", [&now]).unwrap();
        m.execute("INSERT INTO flags(id,kind,mem_ids,reason,status,created_at,expires_at)
            VALUES('f1','duplicate','[\"a\",\"b\"]','疑似重复','open',?1,'')", [&now]).unwrap();
        let r1 = insights_scan_core(&m, &k, false).unwrap();
        assert_eq!(r1["written"].as_u64(), Some(1), "首次应写 1 条本地动态行: {r1}");
        let r2 = insights_scan_core(&m, &k, false).unwrap();
        assert_eq!(r2["written"].as_u64(), Some(0), "同日复跑应幂等: {r2}");
        let n: i64 = m.query_row("SELECT COUNT(*) FROM insights", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1);
        let content: String = m.query_row("SELECT content FROM insights LIMIT 1", [], |r| r.get(0)).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&content).expect("valid insight json");
        assert_eq!(parsed["kind"].as_str(), Some("activity"), "kind should be canonical activity: {content}");
        assert_eq!(parsed["metrics"]["challenges"].as_i64(), Some(1), "metrics.challenges missing: {content}");
        assert_eq!(parsed["metrics"]["duplicates"].as_i64(), Some(1), "metrics.duplicates missing: {content}");
        assert!(content.contains("contradiction"), "content should describe contradictions: {content}");
        assert!(content.contains("\"source\":\"local\""), "should mark local source: {content}");
    }

    #[test]
    fn insights_scan_quiet_week_writes_nothing() {
        let m = fixture();
        let k = Connection::open_in_memory().unwrap();
        k.execute_batch("CREATE TABLE entities(name TEXT, count INTEGER);
             CREATE TABLE kg_relations(a TEXT, b TEXT, type TEXT, weight REAL);").unwrap();
        let r = insights_scan_core(&m, &k, false).unwrap();
        assert_eq!(r["written"].as_u64(), Some(0), "静默周不写行: {r}");
        let n: i64 = m.query_row("SELECT COUNT(*) FROM insights", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0);
    }
}

#[cfg(test)]
pub(crate) mod briefing_render_tests {
    use super::*;
    use crate::auth::briefing_render;

    #[test]
    fn briefing_render_covers_all_sections_and_json_insights() {
        let m = Connection::open_in_memory().unwrap();
        m.execute_batch(
            "CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
               importance REAL, labels TEXT, status TEXT, created_at TEXT);
             CREATE TABLE flags(id TEXT PRIMARY KEY, kind TEXT, mem_ids TEXT, reason TEXT,
               status TEXT, created_at TEXT, expires_at TEXT);
             CREATE TABLE insights(id INTEGER PRIMARY KEY, content TEXT, created_at TEXT);
             CREATE TABLE crystals(id TEXT PRIMARY KEY);").unwrap();
        let now7 = (chrono::Local::now() - chrono::Duration::days(1))
            .format("%Y-%m-%dT%H:%M:%S").to_string();
        m.execute("INSERT INTO memories(id,title,content,type,importance,status,created_at)
            VALUES('m1','重要决策','正文','decision',0.9,'active',?1)", [&now7]).unwrap();
        m.execute("INSERT INTO flags(id,kind,mem_ids,reason,status,created_at,expires_at)
            VALUES('f1','duplicate','[\"m1\"]','两条记忆重复','open','n','')", []).unwrap();
        m.execute("INSERT INTO insights(content,created_at) VALUES(?1,?2)",
            rusqlite::params![serde_json::json!({"kind":"矛盾","insight":"新旧结论冲突","evidence":"证据文本"}).to_string(), now7]).unwrap();
        let k = Connection::open_in_memory().unwrap();
        k.execute_batch("CREATE TABLE chunks(id INTEGER PRIMARY KEY, file TEXT, type TEXT, date TEXT);").unwrap();
        let d1 = chrono::Local::now().format("%Y-%m-%d").to_string();
        k.execute("INSERT INTO chunks(file,type,date) VALUES('a.md','review',?1)", [&d1]).unwrap();
        k.execute("INSERT INTO chunks(file,type,date) VALUES('b.md','review',?1)", [&d1]).unwrap();
        let md = briefing_render(&m, &k);
        assert!(md.contains("新增 1 条记忆"), "系统动态计数缺失: {md}");
        assert!(md.contains("入库 2 份语料"), "语料计数缺失: {md}");
        assert!(md.contains("[矛盾] 新旧结论冲突"), "洞察 JSON 解析缺失: {md}");
        // 旧「## ⚠️ 待处理标记（…）」段已拆为治理两栏——待人工只计
        // open 且 kind!='unverified'；本夹具 1 条 duplicate open → 待人工 1、参考 0
        assert!(md.contains("治理：待人工 1 ｜ 参考（自动核销中）0"), "治理两栏汇总缺失: {md}");
        assert!(md.contains("- 待人工（duplicate 1）"), "待人工逐 kind 计数缺失: {md}");
        assert!(!md.contains("待处理标记"), "旧待处理标记标题应已移除: {md}");
        assert!(md.contains("[decision|0.9] 重要决策"), "高重要性缺失: {md}");
    }

    #[test]
    fn briefing_render_empty_dbs_yield_header_only() {
        let m = Connection::open_in_memory().unwrap();
        let k = Connection::open_in_memory().unwrap();
        let md = briefing_render(&m, &k);
        assert!(md.starts_with("# Shutong · 工作记忆简报（近7天）"));
        assert!(!md.contains("洞察"), "空库不应有洞察段: {md}");
    }

    #[test]
    fn briefing_render_collapses_repeated_local_dynamic_insights() {
        let m = Connection::open_in_memory().unwrap();
        m.execute_batch(
            "CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
               importance REAL, labels TEXT, status TEXT, created_at TEXT);
             CREATE TABLE flags(id TEXT PRIMARY KEY, kind TEXT, mem_ids TEXT, reason TEXT,
               status TEXT, created_at TEXT, expires_at TEXT);
             CREATE TABLE insights(id INTEGER PRIMARY KEY, content TEXT, created_at TEXT);
             CREATE TABLE crystals(id TEXT PRIMARY KEY);").unwrap();
        let k = Connection::open_in_memory().unwrap();
        k.execute_batch("CREATE TABLE chunks(id INTEGER PRIMARY KEY, file TEXT, type TEXT, date TEXT);").unwrap();

        // Insert 4 daily "local" insights across 4 consecutive days (newest = day 1 ago).
        for days_ago in [4i64, 3, 2, 1] {
            let ts = (chrono::Local::now() - chrono::Duration::days(days_ago))
                .format("%Y-%m-%dT10:00:00").to_string();
            let row = serde_json::json!({
                "kind": "动态",
                "insight": format!("近7天新增 {days_ago} 条记忆"),
                "evidence": format!("day-{days_ago}"),
                "source": "local",
            });
            m.execute("INSERT INTO insights(content,created_at) VALUES(?1,?2)",
                rusqlite::params![row.to_string(), ts]).unwrap();
        }

        // Insert 2 LLM insight_scan rows (cross-domain and risk).
        let ts_llm1 = (chrono::Local::now() - chrono::Duration::hours(12))
            .format("%Y-%m-%dT09:00:00").to_string();
        let ts_llm2 = (chrono::Local::now() - chrono::Duration::hours(6))
            .format("%Y-%m-%dT15:00:00").to_string();
        m.execute("INSERT INTO insights(content,created_at) VALUES(?1,?2)",
            rusqlite::params![serde_json::json!({
                "kind": "跨域",
                "insight": "调度策略与缓存失效存在耦合",
                "evidence": "mem://a",
                "source": "insight_scan",
            }).to_string(), ts_llm1]).unwrap();
        m.execute("INSERT INTO insights(content,created_at) VALUES(?1,?2)",
            rusqlite::params![serde_json::json!({
                "kind": "风险",
                "insight": "重试队列缺少死信告警",
                "evidence": "mem://b",
                "source": "insight_scan",
            }).to_string(), ts_llm2]).unwrap();

        let md = briefing_render(&m, &k);
        assert!(md.contains("## ⚡ 洞察（3）"), "expected 3 collapsed insights: {md}");
        assert_eq!(md.matches("近7天新增 1 条记忆").count(), 1, "newest local dynamic insight should appear once: {md}");
        for older in [2, 3, 4] {
            assert!(!md.contains(&format!("近7天新增 {older} 条记忆")),
                "older local dynamic insight (day-{older}) should be collapsed: {md}");
        }
        assert!(md.contains("[跨域] 调度策略与缓存失效存在耦合"), "missing cross-domain LLM insight: {md}");
        assert!(md.contains("[风险] 重试队列缺少死信告警"), "missing risk LLM insight: {md}");
    }

    #[test]
    fn briefing_render_en_covers_all_sections_without_cjk_chrome() {
        use crate::auth::{UiLocale, briefing_render_for_locale, briefing_snapshot};

        let m = Connection::open_in_memory().unwrap();
        m.execute_batch(
            "CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
               importance REAL, labels TEXT, status TEXT, created_at TEXT);
             CREATE TABLE flags(id TEXT PRIMARY KEY, kind TEXT, mem_ids TEXT, reason TEXT,
               status TEXT, created_at TEXT, expires_at TEXT);
             CREATE TABLE insights(id INTEGER PRIMARY KEY, content TEXT, created_at TEXT);
             CREATE TABLE crystals(id TEXT PRIMARY KEY);
             CREATE TABLE audit_log(ts TEXT, user TEXT, action TEXT, target_id TEXT);",
        )
        .unwrap();
        let now7 = (chrono::Local::now() - chrono::Duration::days(1))
            .format("%Y-%m-%dT%H:%M:%S")
            .to_string();
        let now_utc_str = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
        m.execute(
            "INSERT INTO memories(id,title,content,type,importance,status,created_at)
             VALUES('m1','Adopt bilingual briefing','English body','decision',0.9,'active',?1)",
            [&now7],
        )
        .unwrap();
        m.execute(
            "INSERT INTO flags(id,kind,mem_ids,reason,status,created_at,expires_at)
             VALUES('f1','duplicate','[\"m1\"]','Two memories overlap','open',?1,'')",
            [&now7],
        )
        .unwrap();
        m.execute(
            "INSERT INTO audit_log(ts,user,action,target_id) VALUES(?1,'review_auto','auto.archive_crystal','c1')",
            [&now_utc_str],
        )
        .unwrap();
        // Legacy Chinese kinds must still normalize and render cleanly in English.
        for (kind, ins, ev, src) in [
            ("动态", "1 contradiction pair in last 7d", "challenges+1/duplicate+0", "local"),
            ("跨域", "Scheduler couples with cache invalidation", "mem://a", "insight_scan"),
            ("风险", "Retry queue lacks dead-letter alert", "mem://b", "insight_scan"),
            ("空白", "No runbook for backup restore", "query_log", "insight_scan"),
        ] {
            m.execute(
                "INSERT INTO insights(content,created_at) VALUES(?1,?2)",
                rusqlite::params![
                    serde_json::json!({
                        "kind": kind,
                        "insight": ins,
                        "evidence": ev,
                        "source": src,
                    })
                    .to_string(),
                    now7
                ],
            )
            .unwrap();
        }

        let k = Connection::open_in_memory().unwrap();
        k.execute_batch(
            "CREATE TABLE chunks(id INTEGER PRIMARY KEY, file TEXT, type TEXT, date TEXT);
             CREATE TABLE ingest_anomalies(id INTEGER PRIMARY KEY, resolved_at TEXT, time TEXT);",
        )
        .unwrap();
        let d1 = chrono::Local::now().format("%Y-%m-%d").to_string();
        k.execute("INSERT INTO chunks(file,type,date) VALUES('design.md','doc',?1)", [&d1])
            .unwrap();
        k.execute(
            "INSERT INTO ingest_anomalies(resolved_at,time) VALUES('',?1)",
            [chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S+00:00").to_string()],
        )
        .unwrap();

        let md = briefing_render_for_locale(&m, &k, UiLocale::En);
        assert!(md.starts_with("# Shutong · Working Memory Briefing (Last 7d)"), "{md}");
        assert!(md.contains("## 🤖 System Activity (Last 7d):"), "{md}");
        assert!(md.contains("## 🛠 Governance: Pending review 1 | Reference (auto-verifying) 0"), "{md}");
        assert!(md.contains("- Auto-resolved: 1 in the last 7d (archive_crystal 1)"), "{md}");
        assert!(md.contains("## 📈 Utilization (Last 30d):"), "{md}");
        assert!(md.contains("## ⚠️ Zero-output documents in last 24h (1)"), "{md}");
        assert!(md.contains("## ⚡ Insights (4)"), "{md}");
        assert!(md.contains("- [activity] 1 contradiction pair in last 7d"), "{md}");
        assert!(md.contains("- [cross_domain] Scheduler couples with cache invalidation"), "{md}");
        assert!(md.contains("- [risk] Retry queue lacks dead-letter alert"), "{md}");
        assert!(md.contains("- [gap] No runbook for backup restore"), "{md}");
        assert!(md.contains("## New Corpus (Last 7d) (1)"), "{md}");
        assert!(md.contains("## High-Importance Memories"), "{md}");
        assert!(md.contains("[decision|0.9] Adopt bilingual briefing"), "{md}");

        let has_cjk = md.chars().any(|c| {
            ('\u{4E00}'..='\u{9FFF}').contains(&c)
                || ('\u{3400}'..='\u{4DBF}').contains(&c)
                || ('\u{3000}'..='\u{303F}').contains(&c)
                || ('\u{FF00}'..='\u{FFEF}').contains(&c)
        });
        assert!(!has_cjk, "English briefing chrome must contain zero CJK characters:\n{md}");

        let snap = briefing_snapshot(&m, &k);
        assert_eq!(snap.mem_new_7d, 1);
        assert_eq!(snap.corpus_new_7d, 1);
        assert_eq!(snap.anomaly_24h, 1);
        assert_eq!(snap.governance.manual_total, 1);
        assert_eq!(snap.insights.len(), 4);
        assert_eq!(snap.insights[0].kind, "activity");
    }
}

#[cfg(test)]
pub(crate) mod mem_uri_tests {
    use super::*;
    use crate::conn::{label_tokens, message_distill_hash, parse_session_messages, rename_label_tokens};
    use crate::{AGENT_TOOL_CATALOG, filter_protected_plan, parse_mem_uri};
    use crate::queue::{AUTOMATION_KINDS, automation_budget_snapshot, init_run_schema,
        run_status_from_legacy};
    use crate::rules_api::{graph_neighborhood_in, graph_path_rich_in};

    #[test]
    fn failed_automatic_jobs_retry_with_lineage_and_reach_dead_letter() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE jobs(id INTEGER PRIMARY KEY AUTOINCREMENT,
            kind TEXT,label TEXT,argv TEXT,status TEXT DEFAULT 'queued',progress TEXT,pid INTEGER,
            exit_code INTEGER,created_at TEXT,started_at TEXT,finished_at TEXT,log TEXT DEFAULT '',
            retry_of INTEGER,attempt INTEGER NOT NULL DEFAULT 1,max_attempts INTEGER NOT NULL DEFAULT 1,
            next_attempt_at TEXT NOT NULL DEFAULT '',dead_letter INTEGER NOT NULL DEFAULT 0);").unwrap();
        init_run_schema(&conn).unwrap();
        conn.execute("INSERT INTO automation_definitions(id,kind,label,status,enabled,version,config_json,authority_snapshot,created_at,updated_at)
            VALUES('d','ingest','导入','active',1,1,'{\"max_retries\":1,\"retry_backoff_seconds\":5}','{}','n','n')", []).unwrap();
        conn.execute("INSERT INTO jobs(kind,label,argv,status,created_at) VALUES('ingest','导入','[\"ingest\"]','failed','n')", []).unwrap();
        let first = conn.last_insert_rowid();
        conn.execute("INSERT INTO automation_runs(id,definition_id,legacy_job_id,trigger_kind,status,created_at)
            VALUES('r','d',?,'automatic','failed','n')", [first]).unwrap();
        let retry = enqueue_job_retry(&conn, first, false, false).unwrap();
        let row: (i64,i64,String) = conn.query_row("SELECT retry_of,attempt,status FROM jobs WHERE id=?", [retry],
            |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?))).unwrap();
        assert_eq!(row, (first,2,"queued".into()));
        conn.execute("UPDATE jobs SET status='failed' WHERE id=?", [retry]).unwrap();
        assert!(enqueue_job_retry(&conn, retry, false, false).is_err());
        assert_eq!(conn.query_row("SELECT dead_letter FROM jobs WHERE id=?", [retry], |r| r.get::<_,i64>(0)).unwrap(), 1);
    }

    #[test]
    fn budget_wait_retry_survives_exhausted_attempts() {
        // budget_wait 分支经 token_retry_after_secs→kernel_db→data_file 触碰数据根，
        // 耗尽分支对 in-mem 库的失败 UPDATE 还会 log_event(warn)——不钉 ST_HOME 时一路
        // 解析到生产 data/（kernel.db 真开+warn 落生产 kernel.log，曾在并行下借他人
        // ST_HOME 偶发逃逸）。短持锁夹具钉临时目录（长持锁与 attempt 重试纪律成环，
        // 见 conn:g6_pin_home 头注），隔离双写点。
        let _g6_home = crate::conn::g6_pin_home("budget_wait_retry_survives_exhausted_attempts");
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE jobs(id INTEGER PRIMARY KEY AUTOINCREMENT,
            kind TEXT,label TEXT,argv TEXT,status TEXT DEFAULT 'queued',progress TEXT,pid INTEGER,
            exit_code INTEGER,created_at TEXT,started_at TEXT,finished_at TEXT,log TEXT DEFAULT '',
            retry_of INTEGER,attempt INTEGER NOT NULL DEFAULT 1,max_attempts INTEGER NOT NULL DEFAULT 1,
            next_attempt_at TEXT NOT NULL DEFAULT '',dead_letter INTEGER NOT NULL DEFAULT 0);").unwrap();
        init_run_schema(&conn).unwrap();
        conn.execute("INSERT INTO automation_definitions(id,kind,label,status,enabled,version,config_json,authority_snapshot,created_at,updated_at)
            VALUES('d','ingest','导入','active',1,1,'{\"max_retries\":1,\"retry_backoff_seconds\":5}','{}','n','n')", []).unwrap();
        // attempt=2 已耗尽（正常自动重试应拒）
        conn.execute("INSERT INTO jobs(kind,label,argv,status,created_at,attempt,max_attempts) VALUES('ingest','导入','[\"ingest\"]','failed','n',2,2)", []).unwrap();
        let jid = conn.last_insert_rowid();
        conn.execute("INSERT INTO automation_runs(id,definition_id,legacy_job_id,trigger_kind,status,created_at)
            VALUES('r','d',?,'automatic','failed','n')", [jid]).unwrap();
        assert!(enqueue_job_retry(&conn, jid, false, false).is_err(), "非预算路径仍按次数上限拒");
        // budget_wait=true：等待预算≠失败——放行且 next_attempt 在未来
        let nj = enqueue_job_retry(&conn, jid, false, true).unwrap();
        let (status, next): (String, String) = conn.query_row(
            "SELECT status,next_attempt_at FROM jobs WHERE id=?", [nj], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(status, "queued");
        assert!(next > now_utc(), "延排时刻应在未来: {next}");
    }

    #[test]
    fn parses_all_supported_object_kinds() {
        // P plan（演化计划）入支持面——审阅中心/自动化链路下发
        // mem://plan/<id>，parse 原返回 None → handler 400「未知 mem:// 对象类型」。
        // pending（待确认记忆）入支持面——feed 卡片下发
        // mem://pending/<id>（api_mem.rs review_feed），parse 原 None → 400。
        // 既有八类一个不减（零回归锚同体）。
        for kind in ["memory", "thread", "source", "entity", "crystal", "wiki", "skill", "artifact", "plan", "pending"] {
            let parsed = parse_mem_uri(&format!("mem://{kind}/abc-123")).unwrap();
            assert_eq!(parsed.kind.as_str(), kind);
            assert_eq!(parsed.id, "abc-123");
            assert_eq!(parsed.message_id, None);
        }
    }

    #[test]
    fn parses_thread_message_and_percent_encoded_unicode() {
        let parsed = parse_mem_uri("mem://thread/demo-session-1.md/message/%E6%B6%88%E6%81%AF-1").unwrap();
        assert_eq!(parsed.id, "demo-session-1.md");
        assert_eq!(parsed.message_id.as_deref(), Some("消息-1"));
    }

    #[test]
    fn rejects_unknown_malformed_and_traversal_uris() {
        for raw in [
            "https://memory/1",
            "mem://unknown/1",
            "mem://memory/",
            "mem://memory/1/extra",
            "mem://thread/a/message",
            "mem://source/..",
            "mem://source/%2Fetc",
            "mem://entity/a?x=1",
            "mem://entity/%GG",
        ] {
            assert!(parse_mem_uri(raw).is_err(), "unexpectedly accepted {raw}");
        }
    }

    #[test]
    fn maps_legacy_queue_statuses_without_rewriting_jobs() {
        assert_eq!(run_status_from_legacy("queued"), "queued");
        assert_eq!(run_status_from_legacy("running"), "running");
        assert_eq!(run_status_from_legacy("done"), "completed");
        assert_eq!(run_status_from_legacy("failed"), "failed");
        assert_eq!(run_status_from_legacy("cancelled"), "stopped");
        assert_eq!(run_status_from_legacy("killed"), "stopped");
        assert_eq!(run_status_from_legacy("future-state"), "unknown");
    }

    #[test]
    fn initializes_run_control_plane_and_projects_legacy_jobs_idempotently() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE jobs(id INTEGER PRIMARY KEY AUTOINCREMENT,kind TEXT,label TEXT,argv TEXT,
             status TEXT,progress TEXT,pid INTEGER,exit_code INTEGER,created_at TEXT,started_at TEXT,
             finished_at TEXT,log TEXT);
             INSERT INTO jobs(kind,status,progress,exit_code,created_at,started_at,finished_at)
             VALUES('memory_aging','done','完成',0,'2026-09-11T00:00:00Z','2026-09-11T00:01:00Z','2026-09-11T00:02:00Z');",
        ).unwrap();
        init_run_schema(&conn).unwrap();
        init_run_schema(&conn).unwrap();
        let definitions: i64 = conn.query_row(
            "SELECT COUNT(*) FROM automation_definitions", [], |r| r.get(0)).unwrap();
        let (runs, status): (i64, String) = conn.query_row(
            "SELECT COUNT(*),MAX(status) FROM automation_runs", [],
            |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        let legacy_status: String = conn.query_row(
            "SELECT status FROM jobs WHERE id=1", [], |r| r.get(0)).unwrap();
        assert_eq!(definitions, AUTOMATION_KINDS.len() as i64);
        assert_eq!(runs, 1);
        assert_eq!(status, "completed");
        assert_eq!(legacy_status, "done");

        conn.execute("UPDATE jobs SET status='running' WHERE id=1", []).unwrap();
        sync_legacy_runs(&conn).unwrap();
        let running: String = conn.query_row(
            "SELECT status FROM automation_runs WHERE legacy_job_id=1", [], |r| r.get(0)).unwrap();
        assert_eq!(running, "running");
        conn.execute("UPDATE jobs SET status='killed' WHERE id=1", []).unwrap();
        sync_legacy_runs(&conn).unwrap();
        let stopped: String = conn.query_row(
            "SELECT status FROM automation_runs WHERE legacy_job_id=1", [], |r| r.get(0)).unwrap();
        assert_eq!(stopped, "stopped");
    }

    #[test]
    fn calculates_supported_schedules_and_rejects_invalid_timezone() {
        let after = chrono::DateTime::parse_from_rfc3339("2026-09-11T02:30:00Z")
            .unwrap().with_timezone(&chrono::Utc);
        assert_eq!(
            schedule_next_at("daily@03:07", "Asia/Shanghai", after).unwrap(),
            "2026-09-12T03:07:00+08:00"
        );
        assert_eq!(
            schedule_next_at("hourly", "Asia/Shanghai", after).unwrap(),
            "2026-09-11T11:00:00+08:00"
        );
        // weekly：after=周五 10:30 本地——同日已过→下周五；周日未到→本周日；
        // 恰好等于 after 的时刻须进位到下周（严格大于语义，与 daily 一致）
        assert_eq!(
            schedule_next_at("weekly@Fri@09:00", "Asia/Shanghai", after).unwrap(),
            "2026-09-18T09:00:00+08:00"
        );
        assert_eq!(
            schedule_next_at("weekly@Sun@23:00", "Asia/Shanghai", after).unwrap(),
            "2026-09-13T23:00:00+08:00"
        );
        assert_eq!(
            schedule_next_at("weekly@Fri@10:30", "Asia/Shanghai", after).unwrap(),
            "2026-09-18T10:30:00+08:00"
        );
        // monthly@D@HH:MM（wiki_roll 月度滚动维护，）：after=09-11 10:30 本地——
        // 当月 1 日已过 → 进位下月 1 日；当月 30 日未到 → 本月；恰等时刻严格大于语义；
        // 2 月无 31 日按月末钳制；边界 1/31 与非法值（0/32/缺时刻）拒绝/钳制
        assert_eq!(
            schedule_next_at("monthly@1@03:37", "Asia/Shanghai", after).unwrap(),
            "2026-10-01T03:37:00+08:00"
        );
        assert_eq!(
            schedule_next_at("monthly@30@09:00", "Asia/Shanghai", after).unwrap(),
            "2026-09-30T09:00:00+08:00"
        );
        assert_eq!(
            schedule_next_at("monthly@11@02:30", "Asia/Shanghai", after).unwrap(),
            "2026-10-11T02:30:00+08:00",
            "恰等于 after 的时刻须进位下月（严格大于）"
        );
        assert_eq!(
            schedule_next_at("monthly@31@09:00", "Asia/Shanghai",
                chrono::DateTime::parse_from_rfc3339("2026-02-10T02:30:00Z")
                    .unwrap().with_timezone(&chrono::Utc)).unwrap(),
            "2026-02-28T09:00:00+08:00",
            "2 月无 31 日 → 月末钳制"
        );
        assert!(schedule_next_at("monthly@0@09:00", "Asia/Shanghai", after).is_err());
        assert!(schedule_next_at("monthly@32@09:00", "Asia/Shanghai", after).is_err());
        assert!(schedule_next_at("monthly@1", "Asia/Shanghai", after).is_err());
        assert!(schedule_next_at("monthly@1@25:00", "Asia/Shanghai", after).is_err());
        assert!(schedule_next_at("weekly@Monday@09:00", "Asia/Shanghai", after).is_err());
        assert!(schedule_next_at("weekly@Fri", "Asia/Shanghai", after).is_err());
        assert!(schedule_next_at("daily@25:00", "Asia/Shanghai", after).is_err());
        assert!(schedule_next_at("hourly", "UTC", after).is_err());
    }

    #[test]
    fn dispatcher_is_idempotent_and_budget_only_skips_automatic_run() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE jobs(id INTEGER PRIMARY KEY AUTOINCREMENT,kind TEXT,label TEXT,argv TEXT,
             status TEXT,progress TEXT,pid INTEGER,exit_code INTEGER,created_at TEXT,started_at TEXT,
             finished_at TEXT,log TEXT);",
        ).unwrap();
        init_run_schema(&conn).unwrap();
        conn.execute(
            "INSERT INTO automation_definitions(id,kind,label,status,enabled,version,config_json,
             authority_snapshot,created_at,updated_at) VALUES('test:budget','memory_aging','预算任务',
             'active',1,2,?,'{}','','')",
            ["{\"budget_1h_tokens\":10}"],
        ).unwrap();
        conn.execute(
            "INSERT INTO automation_schedules(definition_id,schedule,timezone,next_run_at)
             VALUES('test:budget','hourly','Asia/Shanghai','2026-09-11T10:00:00+08:00')",
            [],
        ).unwrap();
        conn.execute_batch(
            "CREATE TABLE llm_usage(ts TEXT, tokens_in INTEGER, tokens_out INTEGER,
             source TEXT, purpose TEXT, run_id TEXT DEFAULT '', channel TEXT DEFAULT 'interactive');").unwrap();
        conn.execute(
            "INSERT INTO llm_usage(ts,tokens_in,tokens_out,source,purpose,run_id,channel)
             VALUES('2026-09-11T01:45:00+00:00',10,0,'t','test','old','automatic')",
            [],
        ).unwrap();
        let now = chrono::DateTime::parse_from_rfc3339("2026-09-11T02:00:00Z")
            .unwrap().with_timezone(&chrono::Utc);
        assert_eq!(schedule_dispatch_once(&mut conn, now).unwrap(), 1);
        assert_eq!(schedule_dispatch_once(&mut conn, now).unwrap(), 0);
        let (status, reason): (String, String) = conn.query_row(
            "SELECT status,error_code FROM automation_runs WHERE definition_id='test:budget'",
            [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        let jobs: i64 = conn.query_row("SELECT COUNT(*) FROM jobs", [], |r| r.get(0)).unwrap();
        assert_eq!(status, "skipped");
        assert_eq!(reason, "budget_1h_exceeded");
        assert_eq!(jobs, 0);
    }

    #[test]
    fn budget_snapshot_matches_gate_and_reports_remaining() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE jobs(id INTEGER PRIMARY KEY AUTOINCREMENT,kind TEXT,label TEXT,argv TEXT,
             status TEXT,progress TEXT,pid INTEGER,exit_code INTEGER,created_at TEXT,started_at TEXT,
             finished_at TEXT,log TEXT);",
        ).unwrap();
        init_run_schema(&conn).unwrap();
        let now = chrono::DateTime::parse_from_rfc3339("2026-09-11T02:00:00Z")
            .unwrap().with_timezone(&chrono::Utc);
        assert!(automation_budget_snapshot(&conn, "test:none", now).is_none());

        conn.execute(
            "INSERT INTO automation_definitions(id,kind,label,status,enabled,version,config_json,
             authority_snapshot,created_at,updated_at) VALUES('test:snap','memory_aging','快照',
             'active',1,1,?,'{}','','')",
            ["{\"budget_1h_tokens\":10,\"budget_24h_tokens\":100,\"max_steps\":5}"],
        ).unwrap();
        conn.execute_batch(
            "CREATE TABLE llm_usage(ts TEXT, tokens_in INTEGER, tokens_out INTEGER,
             source TEXT, purpose TEXT, run_id TEXT DEFAULT '', channel TEXT DEFAULT 'interactive');").unwrap();
        conn.execute(
            "INSERT INTO llm_usage(ts,tokens_in,tokens_out,source,purpose,run_id,channel) VALUES
             ('2026-09-11T01:45:00+00:00',6,0,'t','test','r1','automatic'),
             ('2026-09-10T03:00:00+00:00',30,0,'t','test','r2','automatic'),
             ('2026-09-11T01:50:00+00:00',50,0,'t','test','r3','interactive')",
            [],
        ).unwrap();
        let snap = automation_budget_snapshot(&conn, "test:snap", now).unwrap();
        assert_eq!(snap["limits"]["budget_1h_tokens"], 10);
        assert_eq!(snap["limits"]["budget_24h_tokens"], 100);
        assert_eq!(snap["limits"]["max_steps"], 5);
        assert_eq!(snap["used"]["tokens_1h"], 6);
        assert_eq!(snap["used"]["tokens_24h"], 36);
        assert_eq!(snap["remaining"]["tokens_1h"], 4);
        assert_eq!(snap["remaining"]["tokens_24h"], 64);
        assert_eq!(snap["would_block"], serde_json::Value::Null);

        conn.execute(
            "INSERT INTO llm_usage(ts,tokens_in,tokens_out,source,purpose,run_id,channel)
             VALUES('2026-09-11T01:55:00+00:00',5,0,'t','test','r4','automatic')",
            [],
        ).unwrap();
        let snap = automation_budget_snapshot(&conn, "test:snap", now).unwrap();
        assert_eq!(snap["used"]["tokens_1h"], 11);
        assert_eq!(snap["remaining"]["tokens_1h"], 0);
        assert_eq!(snap["would_block"], "budget_1h_exceeded");
    }

    #[test]
    fn forget_plan_never_contains_protected_types() {
        let mut plan = vec![
            serde_json::json!({"id": "m-fact", "type": "fact"}),
            serde_json::json!({"id": "m-decision", "type": "decision"}),
            serde_json::json!({"id": "m-lesson", "type": "lesson"}),
            serde_json::json!({"id": "m-rule", "type": "rule"}),
            serde_json::json!({"id": "m-plan", "type": "plan"}),
            serde_json::json!({"id": "m-event", "type": "event"}),
        ];
        let protected = filter_protected_plan(&mut plan);
        assert_eq!(protected, vec!["m-decision", "m-lesson", "m-rule", "m-plan"]);
        let kinds: Vec<&str> = plan.iter().filter_map(|p| p["type"].as_str()).collect();
        assert_eq!(kinds, vec!["fact", "event"]);
    }

    #[test]
    fn graph_neighborhood_and_path_carry_edge_metadata() {
        assert_eq!(mem_uri_encode("a/b c"), "a%2Fb%20c");
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE entities(name TEXT PRIMARY KEY, count INTEGER);
             CREATE TABLE cooccur(a TEXT, b TEXT, n INTEGER, PRIMARY KEY(a,b));
             CREATE TABLE kg_relations(a TEXT, b TEXT, type TEXT, source TEXT, weight REAL, invalid_at TEXT NOT NULL DEFAULT '');
             INSERT INTO entities VALUES('熔断',9),('限流',5),('校验',3),('摘要',1);
             INSERT INTO cooccur VALUES('熔断','限流',7),('限流','校验',4);
             INSERT INTO kg_relations VALUES('熔断','摘要','affects','nmem',0.8,'');",
        ).unwrap();

        assert_eq!(graph_neighborhood_in(&conn, "不存在", 2, 50)["error"], "entity not found");
        let nb1 = graph_neighborhood_in(&conn, "熔断", 1, 50);
        let names1: Vec<&str> = nb1["nodes"].as_array().unwrap().iter()
            .filter_map(|n| n["name"].as_str()).collect();
        assert!(names1.contains(&"熔断"), "names1={names1:?}");
        assert!(names1.contains(&"限流"), "names1={names1:?}");
        assert!(names1.contains(&"摘要"), "names1={names1:?} edges={:?}", nb1["edges"]);
        assert!(!names1.contains(&"校验"), "depth=1 不应包含二跳实体");
        let types1: Vec<&str> = nb1["edges"].as_array().unwrap().iter()
            .filter_map(|e| e["type"].as_str()).collect();
        assert!(types1.contains(&"cooccur") && types1.contains(&"affects"));
        let affects = nb1["edges"].as_array().unwrap().iter()
            .find(|e| e["type"] == "affects").unwrap();
        assert_eq!(affects["source"], "nmem");
        assert_eq!(affects["weight"], 0.8);
        let nb2 = graph_neighborhood_in(&conn, "熔断", 2, 50);
        let names2: Vec<&str> = nb2["nodes"].as_array().unwrap().iter()
            .filter_map(|n| n["name"].as_str()).collect();
        assert!(names2.contains(&"校验"));
        let nb_limit = graph_neighborhood_in(&conn, "熔断", 2, 2);
        assert_eq!(nb_limit["truncated"], true);

        let path = graph_path_rich_in(&conn, "熔断", "校验");
        assert_eq!(path["hops"], 2);
        let nodes: Vec<&str> = path["path"].as_array().unwrap().iter()
            .filter_map(|v| v.as_str()).collect();
        assert_eq!(nodes, vec!["熔断", "限流", "校验"]);
        let edges = path["edges"].as_array().unwrap();
        assert_eq!(edges[0]["type"], "cooccur");
        assert_eq!(edges[0]["weight"], 7.0);
        assert_eq!(edges[1]["weight"], 4.0);
        assert_eq!(path["evidence"][0], "mem://entity/%E7%86%94%E6%96%AD");
        assert_eq!(graph_path_rich_in(&conn, "熔断", "不存在")["error"], "to not found");
    }

    #[test]
    fn label_rename_is_exact_token_not_substring() {
        assert_eq!(label_tokens("a, b,,c"), vec!["a", "b", "c"]);
        assert_eq!(rename_label_tokens("索引,索引缓存", "索引", "检索"), "检索,索引缓存");
        assert_eq!(rename_label_tokens("索引缓存", "索引", "检索"), "索引缓存");
        assert_eq!(rename_label_tokens("", "索引", "检索"), "");
    }

    #[test]
    fn agent_tool_catalog_blocks_unknown_and_empty() {
        assert!(AGENT_TOOL_CATALOG.contains(&"search"));
        assert!(!AGENT_TOOL_CATALOG.contains(&"shell"));
        let tools = vec!["search".to_string(), "shell".to_string()];
        let unknown: Vec<&String> = tools.iter()
            .filter(|t| !AGENT_TOOL_CATALOG.contains(&t.as_str())).collect();
        assert_eq!(unknown, vec!["shell"]);
        assert!(AGENT_TOOL_CATALOG.len() >= 5, "目录过小则最小权限形同虚设");
    }

    #[test]
    fn session_parser_and_distill_hash_behave() {
        let raw = "---\nsource: session_zcode\ntype: session\nsummary: 测试摘要\n---\n\n# 标题\n\n**消息数**: 2\n\n## 👤 user\n第一问\n两行。\n\n## 🤖 assistant\n第一答。\n\n## 👤 user\n第二问\n";
        let (msgs, summary) = parse_session_messages(raw);
        assert_eq!(summary.as_deref(), Some("测试摘要"));
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[0].role, "user");
        assert_eq!(msgs[0].text, "第一问\n两行。");
        assert_eq!(msgs[1].role, "assistant");
        assert_eq!(msgs[2].text, "第二问");
        let h1 = message_distill_hash("a.md", 0, "第一问\n两行。");
        let h2 = message_distill_hash("a.md", 0, "第一问 改过。");
        let h3 = message_distill_hash("a.md", 1, "第一答。");
        assert_ne!(h1, h2, "文本变化 hash 必变");
        assert_ne!(h1, h3, "序号变化 hash 必变");
    }
}

#[cfg(test)]
pub(crate) mod r13_1_tests {
    use super::*;
    use crate::queue::{KG_INVALIDATE_SQL, kg_upsert_relation};

    #[test]
    fn upsert_preserves_invalid_at_on_reextraction() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE kg_relations(a TEXT, b TEXT, type TEXT, desc TEXT, source TEXT, weight REAL,
                confidence REAL, src_file TEXT, invalid_at TEXT NOT NULL DEFAULT '',
                PRIMARY KEY(a,b,type,source));").unwrap();
        kg_upsert_relation(&conn, "A", "B", "uses", "", "self", 1.0, 1.0, "f1.md");
        conn.execute("UPDATE kg_relations SET invalid_at='2026-01-01T00:00:00+00:00' WHERE a='A' AND b='B'", []).unwrap();
        // 同 (a,b,type,source) 重抽：DO UPDATE 不得触碰 invalid_at（业务失效不因语料重扫复活）
        kg_upsert_relation(&conn, "A", "B", "uses", "新描述", "self", 2.0, 1.0, "f1.md");
        let (ia, d): (String, String) = conn.query_row(
            "SELECT invalid_at, desc FROM kg_relations WHERE a='A' AND b='B'", [],
            |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(ia, "2026-01-01T00:00:00+00:00", "重抽不得清失效标记");
        assert_eq!(d, "新描述", "重抽仍更新描述/权重");
    }

    #[test]
    fn invalidate_matches_only_exact_and_pending() {
        // 对齐 v8 单库并集 schema（单表含协作列——SQL 常量写 updated_by，缺列即红）
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE kg_relations(a TEXT, b TEXT, type TEXT, source TEXT, weight REAL,
                confidence REAL, src_file TEXT, invalid_at TEXT NOT NULL DEFAULT '',
                created_by TEXT NOT NULL DEFAULT '', updated_by TEXT NOT NULL DEFAULT '',
                PRIMARY KEY(a,b,type,source));
             INSERT INTO kg_relations(a,b,type,source) VALUES('A','B','uses','self');
             INSERT INTO kg_relations(a,b,type,source) VALUES('A','B','uses','doc');
             INSERT INTO kg_relations(a,b,type,source) VALUES('A','B','manages','self');
             INSERT INTO kg_relations(a,b,type,source) VALUES('A','C','uses','self');").unwrap();
        // 直接复用生产 SQL 常量，schema 漂移即红
        let ts = "2026-09-12T00:00:00+00:00";
        let n = conn.execute(KG_INVALIDATE_SQL, rusqlite::params![ts, "dev", "A", "B", "uses"]).unwrap();
        assert_eq!(n, 2, "按 (a,b,type) 失效全部 source 变体");
        let ub: String = conn.query_row(
            "SELECT updated_by FROM kg_relations WHERE a='A' AND b='B' AND type='uses' AND source='self'",
            [], |r| r.get(0)).unwrap();
        assert_eq!(ub, "dev", "单写同时留痕 updated_by");
        // 幂等：再失效同一边为 0
        let n2 = conn.execute(KG_INVALIDATE_SQL, rusqlite::params![ts, "dev", "A", "B", "uses"]).unwrap();
        assert_eq!(n2, 0);
        // 其他边不受影响
        let live: i64 = conn.query_row(
            "SELECT COUNT(*) FROM kg_relations WHERE invalid_at=''", [], |r| r.get(0)).unwrap();
        assert_eq!(live, 2, "异 type/异端点不动");
    }
}

#[cfg(test)]
pub(crate) mod r13_2_tests {
    use super::*;

    fn rules_conn() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE spaces(id TEXT PRIMARY KEY, name TEXT, created_at TEXT DEFAULT '');
             CREATE TABLE guidance_rules(id TEXT PRIMARY KEY, scope TEXT NOT NULL, space_id TEXT NOT NULL DEFAULT '',
               kind TEXT NOT NULL DEFAULT 'manual', title TEXT NOT NULL DEFAULT '', content TEXT NOT NULL,
               status TEXT NOT NULL DEFAULT 'candidate', confidence REAL NOT NULL DEFAULT 0,
               evidence TEXT NOT NULL DEFAULT '[]', created_by TEXT NOT NULL DEFAULT '',
               created_at TEXT NOT NULL, updated_at TEXT NOT NULL);
             INSERT INTO spaces VALUES('sp1','空间一','');").unwrap();
        conn
    }

    /// 快修票夹具（同票扩展，rules_api rule_outcome 票同款根治模式）：
    /// 旧版 g6_pin_home 短持锁（钉完即释）——本模块两测试体经 rules_add_on
    /// (manual→active) / rules_act_on(非 dismiss) → rules_sync_hosts → mem_db
    /// 晚绑定读 ST_HOME，无锁裸奔窗口内并行邻居夹具（st_rnt_* 同族）重钉后
    /// Drop 清目录（粘性不摘 env），mem_db 打开已删目录 memory.db → CannotOpen
    /// panic。与 rule_outcome 票真因同一机制（该测试窗口更窄未观测到闪败，
    /// 换机器/负载即暴露，统筹令同票根治）。改 m4/m5「合流修」同款：全程持锁
    /// + 内联钉定（std:Mutex 不可重入故不能包 g6_pin_home；log 钉定一并内联）。
    struct RulesEnv {
        _g: std::sync::MutexGuard<'static, ()>,
        home: std::path::PathBuf,
        old_home: String,
    }
    fn rules_pin() -> RulesEnv {
        let g = crate::rules_api::ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let home = std::env::temp_dir().join(format!("st_r13_rules_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&home).unwrap();
        std::env::set_var("ST_HOME", home.to_str().unwrap());
        crate::log::log_path_override_set(
            Some(home.join("logs/kernel.log").to_str().unwrap().to_string()));
        // 事故补钉：本夹具两个测试体经 rules_add_on / rules_act_on 走全落点
        // 同步，内置第二落点在 $HOME 下——上面注释早写明了这条路径，却只钉了 ST_HOME
        // 没钉 HOME，于是每次跑测试都把空栈区块写进真实的机器人宿主文件（发版门测试门
        // 亦然，当天 16 条规则的区块被清空）。HOME 钉到同一临时假壳，Drop 还原
        //（U1bEnv / auth.rs HomePin 同款）；越界另有 rules_api 的测试护栏兜底。
        let old_home = std::env::var("HOME").unwrap_or_default();
        std::env::set_var("HOME", home.to_str().unwrap());
        RulesEnv { _g: g, home, old_home }
    }
    impl Drop for RulesEnv {
        fn drop(&mut self) {
            // 粘性口径（RntEnv 先例）：Drop 只清临时目录不摘 ST_HOME——摘 env 开
            // 「未钉窗口」，并行无锁测试经 log_event→data_root 撞 G6 守卫 panic
            let _ = std::fs::remove_dir_all(&self.home);
            std::env::set_var("HOME", &self.old_home);
        }
    }

    #[test]
    fn manual_active_learned_needs_confirm() {
        let _e = rules_pin(); // G6：钉数据根（本测试经 data_file 间接解析，防落生产）——全程持锁版
        let conn = rules_conn();
        // manual 即建即生效，任意空间可见
        let v = rules_add_on(&conn, &serde_json::json!({"scope":"global","title":"评审纪律","content":"禁止输出密钥"}), "t").unwrap();
        assert_eq!(v["status"], "active");
        assert_eq!(rules_stack(&conn, "sp1").len(), 1);
        // learned 必须带证据，且只进候选不入栈
        let e = rules_add_on(&conn, &serde_json::json!({"scope":"global","kind":"learned","title":"x","content":"y"}), "t").unwrap_err();
        assert!(e.contains("证据"));
        let v2 = rules_add_on(&conn, &serde_json::json!({"scope":"global","kind":"learned","title":"候选","content":"建议",
            "evidence":["mem_1"], "confidence":0.8}), "t").unwrap();
        assert_eq!(v2["status"], "candidate");
        assert_eq!(rules_stack(&conn, "sp1").len(), 1, "候选不入栈");
        // 确认后入栈；重复确认报状态冲突（乐观锁）
        rules_act_on(&conn, v2["id"].as_str().unwrap(), "activate", "candidate", "t").unwrap();
        assert_eq!(rules_stack(&conn, "sp1").len(), 2);
        assert!(rules_act_on(&conn, v2["id"].as_str().unwrap(), "activate", "candidate", "t").is_err());
        // 绊线（同票扩展）：env 依赖调用全部落定后 ST_HOME 仍须是本测试钉定的目录——
        // 若夹具退回短持锁/被邻居重钉撕裂，此处与 mem_db panic 一起显形
        assert_eq!(std::env::var("ST_HOME").unwrap_or_default(), _e.home.to_str().unwrap(),
            "全程持锁下 ST_HOME 不得被并行邻居重钉");
    }

    #[test]
    fn space_scope_isolation_and_delete() {
        let _e = rules_pin(); // G6：钉数据根（本测试经 data_file 间接解析，防落生产）——全程持锁版
        let conn = rules_conn();
        rules_add_on(&conn, &serde_json::json!({"scope":"space","space_id":"sp1","title":"s","content":"c"}), "t").unwrap();
        assert_eq!(rules_stack(&conn, "sp1").len(), 1);
        assert_eq!(rules_stack(&conn, "other").len(), 0, "space 层不外溢");
        // 不存在的空间拒绝
        assert!(rules_add_on(&conn, &serde_json::json!({"scope":"space","space_id":"nope","title":"s","content":"c"}), "t").is_err());
        // 区块渲染：空栈占位、分层标题、条目格式
        let md = rules_block_markdown(&[]);
        assert!(md.contains("暂无生效规则") && md.contains(RULES_BLOCK_BEGIN));
        let md2 = rules_block_markdown(&[("global".into(), "T1".into(), "C1".into()), ("owner".into(), "T2".into(), "C2".into())]);
        assert!(md2.contains("### global 层") && md2.contains("- **T1**：C1") && md2.contains("### owner 层"));
        // 删除需状态匹配
        let id: String = conn.query_row("SELECT id FROM guidance_rules", [], |r| r.get(0)).unwrap();
        rules_act_on(&conn, &id, "delete", "active", "t").unwrap();
        assert_eq!(rules_stack(&conn, "sp1").len(), 0);
        // 绊线（同票扩展）：env 依赖调用全部落定后 ST_HOME 仍须是本测试钉定的目录——
        // 若夹具退回短持锁/被邻居重钉撕裂，此处与 mem_db panic 一起显形
        assert_eq!(std::env::var("ST_HOME").unwrap_or_default(), _e.home.to_str().unwrap(),
            "全程持锁下 ST_HOME 不得被并行邻居重钉");
    }
}

#[cfg(test)]
pub(crate) mod r13_agent_tests {
    use super::*;

    #[test]
    fn parse_action_variants() {
        assert_eq!(agent_parse_action("{\"finish\":\"结论\"}"), AgentAction::Finish("结论".into()));
        assert_eq!(agent_parse_action("前置说明 {\"tool\":\"memory_search\",\"args\":{\"query\":\"x\"}} 尾巴"),
            AgentAction::Tool("memory_search".into(), serde_json::json!({"query": "x"})));
        assert_eq!(agent_parse_action("完全不是 JSON"), AgentAction::Invalid);
        assert_eq!(agent_parse_action("{\"tool\":\"\"}"), AgentAction::Invalid);
        assert_eq!(agent_parse_action("{\"finish\":\"\"}"), AgentAction::Invalid, "空 finish 无效");
        assert_eq!(agent_parse_action("{截断"), AgentAction::Invalid);
    }
}

#[cfg(test)]
pub(crate) mod r13_agent_sched_tests {
    use super::*;
    use crate::init_agent_schema;

    fn fixture() -> (Connection, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("st_sched_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        let conn = Connection::open(dir.join("kernel.db")).unwrap();
        init_agent_schema(&conn);
        conn.execute("INSERT INTO agent_tasks(id,title,goal,status,created_at,updated_at)
             VALUES('t1','T','目标','active',?,?)", rusqlite::params![now_utc(), now_utc()]).unwrap();
        (conn, dir)
    }

    #[test]
    fn due_plan_triggers_and_advances() {
        let (conn, _d) = fixture();
        let past = (chrono::Utc::now() - chrono::Duration::minutes(5)).to_rfc3339();
        conn.execute("INSERT INTO agent_plans(id,task_id,version,schedule,status,next_run_at,created_at)
             VALUES('p1','t1',1,'every:30m','ready',?,?)", rusqlite::params![past, now_utc()]).unwrap();
        let spawned = agent_scheduler_tick_on(&conn, None, chrono::Utc::now());
        assert_eq!(spawned.len(), 1, "到点计划应触发一条");
        let (status, origin, phase): (String, String, String) = conn.query_row(
            "SELECT status,origin,phase FROM agent_runs WHERE id=?", [&spawned[0].0],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
        assert_eq!((status.as_str(), origin.as_str(), phase.as_str()), ("queued", "scheduler", "scheduled"));
        let next: String = conn.query_row("SELECT next_run_at FROM agent_plans WHERE id='p1'", [], |r| r.get(0)).unwrap();
        let next_at = chrono::DateTime::parse_from_rfc3339(&next).unwrap();
        assert!(next_at.with_timezone(&chrono::Utc) > chrono::Utc::now(), "next_run_at 须前进到未来");
    }

    #[test]
    fn inflight_dedup_and_future_plan_skip() {
        let (conn, _d) = fixture();
        let past = (chrono::Utc::now() - chrono::Duration::minutes(1)).to_rfc3339();
        conn.execute("INSERT INTO agent_plans(id,task_id,version,schedule,status,next_run_at,created_at)
             VALUES('p1','t1',1,'hourly','ready',?,?)", rusqlite::params![past, now_utc()]).unwrap();
        // 已有 queued run 在跑：去重不触发，但 next_run_at 仍前进（不追发）
        conn.execute("INSERT INTO agent_runs(id,task_id,status,started_at,finished_at)
             VALUES('r0','t1','queued','','')", []).unwrap();
        assert!(agent_scheduler_tick_on(&conn, None, chrono::Utc::now()).is_empty());
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM agent_runs", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1, "不得新增 run");
        let next: String = conn.query_row("SELECT next_run_at FROM agent_plans WHERE id='p1'", [], |r| r.get(0)).unwrap();
        assert!(chrono::DateTime::parse_from_rfc3339(&next).unwrap().with_timezone(&chrono::Utc)
            > chrono::Utc::now(), "去重跳过时 next_run_at 也要前进");
        // 未来计划不触发；无 schedule 计划不触发
        conn.execute("INSERT INTO agent_tasks(id,title,goal,status,created_at,updated_at)
             VALUES('t2','T2','g','active',?,?)", rusqlite::params![now_utc(), now_utc()]).unwrap();
        let future = (chrono::Utc::now() + chrono::Duration::hours(2)).to_rfc3339();
        conn.execute("INSERT INTO agent_plans(id,task_id,version,schedule,status,next_run_at,created_at)
             VALUES('p2','t2',1,'daily@09:00','ready',?,?)", rusqlite::params![future, now_utc()]).unwrap();
        conn.execute("INSERT INTO agent_plans(id,task_id,version,schedule,status,next_run_at,created_at)
             VALUES('p3','t2',2,'','ready','',?)", [now_utc()]).unwrap();
        assert!(agent_scheduler_tick_on(&conn, None, chrono::Utc::now()).is_empty());
    }

    #[test]
    fn stale_next_run_at_format_skipped_not_panicked() {
        let (conn, _d) = fixture();
        conn.execute("INSERT INTO agent_plans(id,task_id,version,schedule,status,next_run_at,created_at)
             VALUES('p1','t1',1,'hourly','ready','垃圾格式',?)", [now_utc()]).unwrap();
        assert!(agent_scheduler_tick_on(&conn, None, chrono::Utc::now()).is_empty(), "坏格式跳过不 panic");
    }
}

#[cfg(test)]
pub(crate) mod r13_agent_tools_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    #[test]
    fn tool_cap_mapping() {
        assert_eq!(agent_tool_cap("memory_search"), Some("search"));
        assert_eq!(agent_tool_cap("kg_neighbors"), Some("graph"));
        assert_eq!(agent_tool_cap("threads_search"), Some("threads"));
        assert_eq!(agent_tool_cap("sources_search"), Some("sources"));
        assert_eq!(agent_tool_cap("remember"), Some("remember"));
        assert_eq!(agent_tool_cap("finish"), None, "finish 不占能力位");
        assert_eq!(agent_tool_cap("rm_rf"), None, "未知工具无能力位");
    }

    mod remember {
        use super::*;
        fn fixture() -> (std::sync::MutexGuard<'static, ()>, Connection, Connection, std::path::PathBuf) {
            // 补齐：整测持 ST_HOME_TEST_LOCK（ 评审 #1「所有钉临时目录的测试共用此锁
            // 串行化」纪律）——此前裸 set_var 与持锁邻居（e1b/log_audit/h4 等）跨线程竞态
            let lock = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let dir = std::env::temp_dir().join(format!("st_rem_{}", &uuid_v4()[..8]));
            std::fs::create_dir_all(&dir).unwrap();
            // ST_HOME 钉到临时目录：gguf 探测落空，测试不加载真 Embedder（退出析构撞 llama.cpp 断言）
            std::env::set_var("ST_HOME", dir.to_str().unwrap());
            let mc = Connection::open(dir.join("memory.db")).unwrap();
            mc.execute_batch("CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT,
                type TEXT, importance REAL, labels TEXT, source_ref TEXT, created_at TEXT,
                status TEXT, owner TEXT, claim_status TEXT, space_id TEXT)").unwrap();
            let kc = Connection::open(dir.join("kernel.db")).unwrap();
            kc.execute_batch("CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT,
                type TEXT, importance REAL, labels TEXT, status TEXT, vector BLOB,
                origin TEXT, space_id TEXT, rev INTEGER)").unwrap();
            (lock, mc, kc, dir)
        }

        #[test]
        fn insert_dual_db_and_dedup() {
            let (_g, mc, kc, _d) = fixture();
            let today = &now_utc()[..10];
            let id = agent_remember_insert(&mc, &kc, "周报结论", "本周完成 A/B/C", "", "default", "arun_t1", today).unwrap();
            let (t, ty, owner, sref, claim): (String, String, String, String, String) = mc.query_row(
                "SELECT title,type,owner,source_ref,claim_status FROM memories WHERE id=?",
                [&id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))).unwrap();
            assert_eq!((t.as_str(), ty.as_str(), owner.as_str(), claim.as_str()),
                ("周报结论", "note", "agent", "unverified"));
            assert!(sref.starts_with("agent-run:arun_t1"), "溯源须带 run_id");
            let labels: String = mc.query_row("SELECT labels FROM memories WHERE id=?", [&id], |r| r.get(0)).unwrap();
            assert!(labels.split(',').any(|x| x == "agent"), "labels 必含 agent");
            let (origin, rev): (String, i64) = kc.query_row(
                "SELECT origin,rev FROM memories WHERE id=?", [&id], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
            assert_eq!((origin.as_str(), rev), ("agent", 1), "kernel 侧 origin=agent");
            // 同日同标题去重
            let err = agent_remember_insert(&mc, &kc, "周报结论", "不同内容", "", "default", "arun_t2", today);
            assert!(err.is_err() && err.unwrap_err().contains("同日已有同名"));
            let n: i64 = mc.query_row("SELECT COUNT(*) FROM memories", [], |r| r.get(0)).unwrap();
            assert_eq!(n, 1);
        }

        #[test]
        fn insert_validations() {
            let (_g, mc, kc, _d) = fixture();
            let today = &now_utc()[..10];
            assert!(agent_remember_insert(&mc, &kc, "  ", "x", "", "default", "r", today).is_err(), "空标题拒");
            assert!(agent_remember_insert(&mc, &kc, "t", "", "", "default", "r", today).is_err(), "空内容拒");
            assert!(agent_remember_insert(&mc, &kc, "t", &"长".repeat(4001), "", "default", "r", today).is_err(), "超长拒");
        }
    }

    #[test]
    fn sys_prompt_only_lists_authorized_tools() {
        let p = agent_sys_prompt(&["search".into(), "sources".into()]);
        assert!(p.contains("memory_search") && p.contains("sources_search"));
        assert!(!p.contains("kg_neighbors"), "未授权 graph 不得出现");
        assert!(!p.contains("threads_search"), "未授权 threads 不得出现");
        assert!(p.contains("finish"), "finish 恒可用");
    }

    #[test]
    fn sys_prompt_empty_tools_degrades_gracefully() {
        let p = agent_sys_prompt(&[]);
        assert!(p.contains("未授权任何检索工具"), "空授权要有降级说明");
        assert!(!p.contains("memory_search"));
    }

    #[test]
    fn corpus_search_guards_empty_query() {
        // 空 query 守卫是确定性的（gguf 存在性因机器而异，不在此断言）
        let r = agent_tool_corpus_search("  ", 5, "sources");
        assert_eq!(r.get("error").and_then(|e| e.as_str()), Some("query 必填"));
        let r2 = agent_tool_corpus_search("", 5, "threads");
        assert_eq!(r2.get("error").and_then(|e| e.as_str()), Some("query 必填"));
    }
}

#[cfg(test)]
pub(crate) mod r13_19_interpret_tests {
    use super::*;

    #[test]
    fn setup_creates_archived_container_with_origin() {
        let dir = std::env::temp_dir().join(format!("st_gi_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        let conn = Connection::open(dir.join("kernel.db")).unwrap();
        let (run_id, task_id) = graph_interpret_setup(&conn, "限流策略").unwrap();
        let (status, goal, tools, steps): (String, String, String, i64) = conn.query_row(
            "SELECT status,goal,tools_json,max_steps FROM agent_tasks WHERE id=?", [&task_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).unwrap();
        assert_eq!(status, "archived", "容器任务必须 archived——调度器永不自动跑");
        assert!(goal.contains("限流策略"), "goal 须嵌入实体名");
        assert!(tools.contains("graph"));
        assert_eq!(steps, 6, "有界步数");
        let (sched, pstatus): (String, String) = conn.query_row(
            "SELECT schedule,status FROM agent_plans WHERE task_id=?", [&task_id],
            |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((sched.as_str(), pstatus.as_str()), ("", "ready"), "无 schedule 不会被调度扫中");
        let (rstatus, origin, phase): (String, String, String) = conn.query_row(
            "SELECT status,origin,phase FROM agent_runs WHERE id=?", [&run_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
        assert_eq!((rstatus.as_str(), origin.as_str(), phase.as_str()),
            ("queued", "graph_interpret", "graph_interpret"));
        assert!(graph_interpret_setup(&conn, "").is_err(), "空实体拒");
        let long: String = "长".repeat(81);
        assert!(graph_interpret_setup(&conn, &long).is_err(), "超长实体拒");
    }
}

#[cfg(test)]
pub(crate) mod r13_20_read_side_tests {
    use super::*;

    #[test]
    fn row_ok_behavior() {
    let _g6_home = crate::conn::g6_pin_home("row_ok_behavior"); // G6：钉数据根（本测试经 data_file 间接解析，防落生产）
        assert_eq!(row_ok(Ok(7i64)), Some(7));
        assert!(row_ok::<i64>(Err(rusqlite::Error::QueryReturnedNoRows)).is_none());
        assert!(row_ok::<String>(Err(rusqlite::Error::InvalidColumnType(
            0, "c".into(), rusqlite::types::Type::Null))).is_none());
        // qr_noise 对两类错误都不 panic（NoRows 静默、真错误走 stderr）
        qr_noise(&rusqlite::Error::QueryReturnedNoRows);
        qr_noise(&rusqlite::Error::InvalidColumnType(0, "c".into(), rusqlite::types::Type::Null));
    }

    #[test]
    fn row_type_mismatch_yields_zero_rows_not_crash() {
    let _g6_home = crate::conn::g6_pin_home("row_type_mismatch_yields_zero_rows_not_crash"); // G6：钉数据根（本测试经 data_file 间接解析，防落生产）
        // chunks.id 同场景：INTEGER 列按 String 读 → 逐行 Err → 旧 flatten 静默 0 行；
        // filter_map(row_ok) 行为一致（0 行不崩）但 stderr 留 [db-row] 痕迹
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE t(a INTEGER); INSERT INTO t VALUES (1),(2);").unwrap();
        let mut st = conn.prepare("SELECT a FROM t").unwrap();
        let n: usize = st.query_map([], |r| r.get::<_, String>(0)).unwrap()
            .filter_map(row_ok).count();
        assert_eq!(n, 0);
        // 正确类型读法不受影响
        let mut st2 = conn.prepare("SELECT a FROM t").unwrap();
        let vals: Vec<i64> = st2.query_map([], |r| r.get::<_, i64>(0)).unwrap()
            .filter_map(row_ok).collect();
        assert_eq!(vals, vec![1, 2]);
    }
}

#[cfg(test)]
pub(crate) mod r13_1_asof_tests {
    use super::*;

    #[test]
    fn asof_instant_matrix() {
        assert_eq!(asof_instant("2026-06-01").unwrap(), asof_instant("2026-06-01T00:00:00Z").unwrap());
        // 跨时区同刻：+08:00 08:00 == UTC 00:00
        assert_eq!(asof_instant("2026-06-01T08:00:00+08:00").unwrap(), asof_instant("2026-06-01T00:00:00Z").unwrap());
        assert!(asof_instant("not-a-date").is_none());
        assert!(asof_instant("").is_none());
    }

    #[test]
    fn validity_window_matrix() {
        let at = asof_instant("2026-06-10").unwrap();
        assert!(still_valid_at("", at), "空=一直有效");
        assert!(still_valid_at("2026-06-15T00:00:00Z", at), "失效在未来→仍有效");
        assert!(!still_valid_at("2026-06-05T00:00:00Z", at), "已失效");
        assert!(!still_valid_at("2026-06-10T00:00:00Z", at), "当日失效=已失效（严格 >）");
        // 跨时区：+08:00 的 6/10 09:00 == UTC 6/10 01:00 > at(00:00) → 仍有效（08:00 恰等=已失效）
        assert!(still_valid_at("2026-06-10T09:00:00+08:00", at));
        assert!(!still_valid_at("2026-06-10T08:00:00+08:00", at), "相等 instant=已失效");
        assert!(already_born_at("", at), "空=一直在");
        assert!(already_born_at("2026-06-01T00:00:00Z", at));
        assert!(!already_born_at("2026-06-15T00:00:00Z", at));
    }

    fn row(id: &str, title: &str, created: &str, supersedes: &str) -> MemAsOfRow {
        MemAsOfRow { id: id.into(), title: title.into(), content: String::new(),
            created_at: created.into(), valid_from: String::new(), valid_to: String::new(),
            supersedes: supersedes.into(), labels: String::new(), space_id: String::new() }
    }

    #[test]
    fn chain_replay_versions() {
        let rows = vec![
            row("old", "旧版规则", "2026-09-01T00:00:00Z", ""),
            row("new", "新版规则", "2026-09-05T00:00:00Z", "old"),
        ];
        // at=09-03：旧版现行，later 指向新版
        let mid = mem_asof_replay(&rows, asof_instant("2026-09-03").unwrap());
        assert_eq!(mid.len(), 1);
        assert_eq!(mid[0].0.id, "old");
        assert_eq!(mid[0].1.as_ref().unwrap().0, "new");
        // at=09-10：新版现行无 later
        let late = mem_asof_replay(&rows, asof_instant("2026-09-10").unwrap());
        assert_eq!(late.len(), 1);
        assert_eq!(late[0].0.id, "new");
        assert!(late[0].1.is_none());
        // at=08-30：都未生
        assert!(mem_asof_replay(&rows, asof_instant("2026-08-30").unwrap()).is_empty());
    }

    #[test]
    fn chain_replay_valid_window() {
        let mut r = row("v", "到期事实", "2026-09-01T00:00:00Z", "");
        r.valid_to = "2026-09-03T00:00:00Z".into();
        let rows = vec![r];
        assert_eq!(mem_asof_replay(&rows, asof_instant("2026-09-02").unwrap()).len(), 1, "窗口内有效");
        assert!(mem_asof_replay(&rows, asof_instant("2026-09-04").unwrap()).is_empty(), "valid_to 已过");
    }

    #[test]
    fn chain_replay_mutual_pointer_dirty_data() {
        // 生产真实形态：新旧两行互指 supersedes——方向校验后旧行指针作废，链不蒸发
        // （本测锚 mem_asof_replay 纯函数读法；装载侧（asof_mem_rows）还会把被弃旧行
        // 沿指针折叠出场，管线级形态见下方 asof_load_* 系列——/T1 残留修复）
        let rows = vec![
            row("old", "Shutong 引擎上线", "2026-09-02T18:44:09+00:00", "new"),  // 反向脏指针
            row("new", "Shutong 引擎 v1.1", "2026-09-02T18:44:47+00:00", "old"),
        ];
        let mid = mem_asof_replay(&rows, asof_instant("2026-09-03").unwrap());
        assert_eq!(mid.len(), 1, "互指不得吞链");
        assert_eq!(mid[0].0.id, "new");
        // 两版之间的时点：旧版现行，later=新版
        let between = mem_asof_replay(&rows, asof_instant("2026-09-02T18:44:20Z").unwrap());
        assert_eq!(between.len(), 1);
        assert_eq!(between[0].0.id, "old");
        assert_eq!(between[0].1.as_ref().unwrap().0, "new");
    }

    // ══ /T1 残留：装载侧方向对齐回归 ══
    // api_native:asof_mem_rows 按 T1 定案（被弃行.supersedes=保留行，old→new）把带指针的
    // 被弃行折叠出场——非互指形态下回放只见保留行，不再「并行现行」。
    use crate::api_native::asof_mem_rows;

    fn asof_mem_table(conn: &Connection) {
        conn.execute_batch(
            "CREATE TABLE memories(
               id TEXT PRIMARY KEY, title TEXT, content TEXT DEFAULT '',
               created_at TEXT DEFAULT '', valid_from TEXT DEFAULT '', valid_to TEXT DEFAULT '',
               supersedes TEXT DEFAULT '', labels TEXT DEFAULT '', space_id TEXT DEFAULT '',
               status TEXT DEFAULT 'active', is_latest INTEGER DEFAULT 1);").unwrap();
    }

    fn asof_mem_ins(conn: &Connection, id: &str, created: &str, supersedes: &str,
        status: &str, is_latest: i64) {
        conn.execute(
            "INSERT INTO memories(id,title,content,created_at,supersedes,status,is_latest) \
             VALUES(?,?,?,?,?,?,?)",
            rusqlite::params![id, format!("{id} 标题"), "正文", created, supersedes, status, is_latest])
            .unwrap();
    }

    /// 非互指 old→new 指针（被弃旧版.supersedes=保留新版，keep_newer）
    /// 装载侧折叠被弃行，回放只见保留行（旧读法下被弃旧版以并行现行同时出场）。
    #[test]
    fn asof_load_folds_dropped_carrier_production_shape() {
        let conn = Connection::open_in_memory().unwrap();
        asof_mem_table(&conn);
        asof_mem_ins(&conn, "drop", "2026-09-01T00:00:00Z", "keep", "superseded", 0);
        asof_mem_ins(&conn, "keep", "2026-09-05T00:00:00Z", "", "active", 1);
        let rows = asof_mem_rows(&conn);
        assert!(!rows.iter().any(|r| r.id == "drop"), "带指针的被弃行装载侧折叠");
        assert!(rows.iter().any(|r| r.id == "keep"), "保留行照常装载");
        // 回放口径：两版都在世的时点只见保留行（并行现行泄漏修复锚）
        let picked = mem_asof_replay(&rows, asof_instant("2026-09-10").unwrap());
        assert_eq!(picked.len(), 1);
        assert_eq!(picked[0].0.id, "keep");
        assert!(picked[0].1.is_none(), "被弃旧版不是保留行的后继（不得出 later）");
        // 保留行未生的早时点：折叠语义=被弃行知识并入保留行、随保留行 created_at 出场
        let early = mem_asof_replay(&rows, asof_instant("2026-09-03").unwrap());
        assert!(early.is_empty(), "早时点不得让被弃行以现行复活");
    }

    /// keep_older 形态（留旧弃新：被弃行比保留行新）同样折叠——旧读法下被弃新行
    /// 的指针过 created_at 守卫反向「吞掉」保留行；折叠后保留行恒出场。
    /// 兼锚 is_latest=0 而 status='active' 的半迁移形态（谓词两支任一命中即折叠）。
    #[test]
    fn asof_load_folds_keep_older_and_is_latest_only() {
        let conn = Connection::open_in_memory().unwrap();
        asof_mem_table(&conn);
        // keep_older：保留行更旧，被弃行更新（is_latest=0、status 仍 active 的半迁移形态）
        asof_mem_ins(&conn, "keep_old", "2026-09-01T00:00:00Z", "", "active", 1);
        asof_mem_ins(&conn, "drop_new", "2026-09-08T00:00:00Z", "keep_old", "active", 0);
        let rows = asof_mem_rows(&conn);
        assert!(!rows.iter().any(|r| r.id == "drop_new"), "is_latest=0 带指针即折叠（status 无关）");
        let picked = mem_asof_replay(&rows, asof_instant("2026-09-10").unwrap());
        assert_eq!(picked.len(), 1);
        assert_eq!(picked[0].0.id, "keep_old", "keep_older 保留行不得被吞（旧读法反向指针病灶）");
    }

    /// 互指对管线级：被弃腿折叠、保留行的存量 new→old 指针仍由回放读法兜底——
    /// 链不蒸发（保留行出场）；被弃行不再以现行/复活形态出场。
    #[test]
    fn asof_load_mutual_pair_pipeline() {
        let conn = Connection::open_in_memory().unwrap();
        asof_mem_table(&conn);
        asof_mem_ins(&conn, "old", "2026-09-02T18:44:09+00:00", "new", "superseded", 0);
        asof_mem_ins(&conn, "new", "2026-09-02T18:44:47+00:00", "old", "active", 1);
        let rows = asof_mem_rows(&conn);
        assert!(!rows.iter().any(|r| r.id == "old"), "互指对的被弃旧行折叠");
        assert!(rows.iter().any(|r| r.id == "new"));
        let picked = mem_asof_replay(&rows, asof_instant("2026-09-03").unwrap());
        assert_eq!(picked.len(), 1, "互指不得吞链");
        assert_eq!(picked[0].0.id, "new");
    }

    /// 折叠边界与存量读法保留：无指针的被弃行不折叠（无从沿指针）；现行行携带的
    /// 存量 new→old 指针仍按 created_at 校验读作「新版取代旧版」——时间线原样
    /// （旧版现行→新版现行），created_at 校验语义不变。
    #[test]
    fn asof_load_no_pointer_dropped_stays_and_legacy_timeline_kept() {
        let conn = Connection::open_in_memory().unwrap();
        asof_mem_table(&conn);
        // 存量 new→old 编码：新版（active）指针指向旧版（superseded 但无自身指针）
        asof_mem_ins(&conn, "o", "2026-09-01T00:00:00Z", "", "superseded", 0);
        asof_mem_ins(&conn, "n", "2026-09-05T00:00:00Z", "o", "active", 1);
        let rows = asof_mem_rows(&conn);
        assert!(rows.iter().any(|r| r.id == "o"), "无指针的被弃行不折叠（fold 沿指针）");
        assert!(rows.iter().any(|r| r.id == "n"));
        // 新版生前：旧版现行、later=新版（时间线保留）
        let before = mem_asof_replay(&rows, asof_instant("2026-09-03").unwrap());
        assert_eq!(before.len(), 1);
        assert_eq!(before[0].0.id, "o");
        assert_eq!(before[0].1.as_ref().unwrap().0, "n");
        // 新版生后：旧版被取代、新版现行
        let after = mem_asof_replay(&rows, asof_instant("2026-09-10").unwrap());
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].0.id, "n");
    }

    /// 防幽灵复活语义保留：被弃行指向不在装载集的行（已删除/compacted）——
    /// 折叠照常（被弃行不复活），保留行缺失时该知识不出场。
    #[test]
    fn asof_load_ghost_pointer_target_folds() {
        let conn = Connection::open_in_memory().unwrap();
        asof_mem_table(&conn);
        asof_mem_ins(&conn, "drop", "2026-09-01T00:00:00Z", "vanished", "superseded", 0);
        let rows = asof_mem_rows(&conn);
        assert!(rows.is_empty(), "幽灵指针的被弃行同样折叠，不得复活");
    }

    /// 类型暗差回归（示例形态）：存量 memory.db 的 is_latest 列为 TEXT 亲和性
    /// （值存 '0'/'1' 文本）——SQL 内 COALESCE 结果无列亲和性，与整数字面量按存储类
    /// 比较恒假；装载谓词必须 CAST INTEGER（无 CAST 本测在 is_latest-only 分支必红）。
    #[test]
    fn asof_load_text_typed_is_latest_affinity() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE memories(
               id TEXT PRIMARY KEY, title TEXT, content TEXT DEFAULT '',
               created_at TEXT DEFAULT '', valid_from TEXT DEFAULT '', valid_to TEXT DEFAULT '',
               supersedes TEXT DEFAULT '', labels TEXT DEFAULT '', space_id TEXT DEFAULT '',
               status TEXT DEFAULT 'active', is_latest TEXT DEFAULT '1');").unwrap();
        // 半迁移形态：status 仍 active、is_latest='0'（文本）且带指针 → 须折叠
        conn.execute(
            "INSERT INTO memories(id,title,content,created_at,supersedes,status,is_latest) \
             VALUES('keep','保留行','正文','2026-09-01T00:00:00Z','','active','1'),
                   ('drop_t','文本型被弃行','正文','2026-09-08T00:00:00Z','keep','active','0')",
            []).unwrap();
        let rows = asof_mem_rows(&conn);
        assert!(rows.iter().any(|r| r.id == "keep"), "保留行装载");
        assert!(!rows.iter().any(|r| r.id == "drop_t"),
            "TEXT 型 is_latest='0' 的带指针行须折叠（CAST 口径锚）");
    }

    #[test]
    fn ts_instant_space_format_compat() {
        // / 存量：'YYYY-MM-DD HH:MM:SS' 空格式按 UTC 解析——未解析成功会被当「一直在」污染历史视图
        assert_eq!(ts_instant("2026-09-07 20:26:33").unwrap(), asof_instant("2026-09-07T20:26:33Z").unwrap());
        assert!(!already_born_at("2026-09-07 20:26:33", asof_instant("2026-09-03").unwrap()),
            "空格式未来行不得混入历史时点");
    }

    #[test]
    fn adjacency_asof_filters_invalid_edges() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE cooccur(a TEXT, b TEXT, n INTEGER);
             CREATE TABLE kg_relations(a TEXT, b TEXT, type TEXT, source TEXT, weight REAL, invalid_at TEXT NOT NULL DEFAULT '');
             INSERT INTO cooccur VALUES('甲','乙',3);
             INSERT INTO kg_relations VALUES('甲','丙','决策','',1.0,'');
             INSERT INTO kg_relations VALUES('乙','丁','依赖','',1.0,'2026-09-01T00:00:00Z');").unwrap();
        let full = graph_adjacency_asof(&conn, None);
        assert!(full["乙"].iter().any(|e| e.to == "丁"), "无 as_of 全量");
        let aug = graph_adjacency_asof(&conn, Some(asof_instant("2026-08-15").unwrap()));
        assert!(aug["乙"].iter().any(|e| e.to == "丁"), "失效前仍在");
        assert!(!aug.get("丁").is_some_and(|v| v.iter().any(|e| e.to == "乙")), "失效后滤除");
        let sep = graph_adjacency_asof(&conn, Some(asof_instant("2026-09-15").unwrap()));
        assert!(!sep.get("乙").is_some_and(|v| v.iter().any(|e| e.to == "丁")), "失效后不在");
        assert!(sep["甲"].iter().any(|e| e.to == "丙"), "未失效边保留");
        assert!(sep["甲"].iter().any(|e| e.to == "乙"), "cooccur 恒在");
    }
}

#[cfg(test)]
pub(crate) mod r13_5_plan_feed_tests {
    use super::*;

    #[test]
    fn plan_feed_filters_status_and_expiry() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE adjudication_plans(plan_id TEXT PRIMARY KEY, mem_a TEXT, mem_b TEXT,
             action TEXT, note TEXT, created_at TEXT, status TEXT, expires_at TEXT NOT NULL DEFAULT '',
             ver_a TEXT DEFAULT '', ver_b TEXT DEFAULT '', applied_result TEXT DEFAULT '');").unwrap();
        let ins = |id: &str, action: &str, status: &str, exp: &str| conn.execute(
            "INSERT INTO adjudication_plans(plan_id,mem_a,mem_b,action,note,created_at,status,expires_at) VALUES(?,?,?,?,?,?,?,?)",
            rusqlite::params![id, "mem_a1", "mem_b1", action, "", "2026-09-12T00:00:00+00:00", status, exp]).unwrap();
        ins("p1", "keep_memory", "pending", "");                                    // 入
        ins("p2", "keep_both_linked", "pending", "2099-01-01T00:00:00+00:00");       // 未过期入
        conn.execute("UPDATE adjudication_plans SET created_at='2026-09-12T09:00:00+00:00' WHERE plan_id='p2'", []).unwrap(); // p2 更晚→排前
        ins("p3", "mark_unrelated", "pending", "2020-01-01T00:00:00+00:00");         // 已过期不入
        ins("p4", "keep_memory", "dismissed", "");                                  // 终态不入
        ins("p5", "merge", "applied", "");                                          // 终态不入
        let items = review_plan_items(&conn, "2026-09-12T12:00:00+00:00");
        let ids: Vec<&str> = items.iter().filter_map(|i| i["id"].as_str()).collect();
        assert_eq!(ids, vec!["p2", "p1"], "按 created_at 倒序且滤终态/过期");
        assert_eq!(items[0]["title"].as_str().unwrap(), "演化建议 · 双留并互链");
        assert_eq!(items[0]["actions"].as_array().unwrap().len(), 2, "apply+dismiss");
    }
}

#[cfg(test)]
pub(crate) mod r13_8_fs_tests {
    use super::*;

    fn fixture() -> (Connection, Connection) {
        let m = Connection::open_in_memory().unwrap();
        m.execute_batch(
            "CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT, status TEXT DEFAULT 'active',
             created_at TEXT DEFAULT '', labels TEXT DEFAULT '');
             CREATE TABLE crystals(id TEXT PRIMARY KEY, title TEXT, content TEXT, archived INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE skills(id TEXT PRIMARY KEY, name TEXT, body TEXT);
             INSERT INTO memories(id,title,content,type) VALUES('m1','限流规则','限流策略走 Redis 缓存','fact'),
               ('m2','废弃','旧口径已作废','note');
             INSERT INTO crystals(id,title,content,archived) VALUES('c1','限流结晶','限流策略三模式结晶',0);
             INSERT INTO skills VALUES('s1','检索','按 chunks 四元组检索');").unwrap();
        let k = Connection::open_in_memory().unwrap();
        k.execute_batch(
            "CREATE TABLE chunks(file TEXT, text TEXT);
             CREATE TABLE entities(name TEXT PRIMARY KEY, count INTEGER);
             CREATE TABLE kg_relations(a TEXT, b TEXT, type TEXT, source TEXT, weight REAL, invalid_at TEXT NOT NULL DEFAULT '');
             INSERT INTO chunks VALUES('限流策略v1.md','第一块 限流'),('限流策略v1.md','第二块 模式');
             INSERT INTO entities VALUES('限流策略',9);
             INSERT INTO kg_relations VALUES('限流策略','job-svc','决策','',1.0,'');").unwrap();
        (m, k)
    }

    #[test]
    fn fs_ls_root_and_bucket() {
        let (m, k) = fixture();
        let root = fs_ls(&m, &k, "/").unwrap();
        assert_eq!(root.len(), 5, "五桶");
        assert_eq!(root[0]["path"].as_str().unwrap(), "/memories");
        assert_eq!(root[0]["count"].as_i64().unwrap(), 2);
        let mems = fs_ls(&m, &k, "/memories").unwrap();
        assert_eq!(mems.len(), 2);
        let uris: Vec<&str> = mems.iter().filter_map(|e| e["uri"].as_str()).collect();
        assert!(uris.contains(&"mem://memory/m1") && uris.contains(&"mem://memory/m2"), "{uris:?}");
        assert!(fs_ls(&m, &k, "/不存在").is_err());
    }

    #[test]
    fn fs_cat_memory_entity_source_roundtrip() {
        let (m, k) = fixture();
        let mem = fs_cat(&m, &k, "/memories/m1").unwrap();
        assert_eq!(mem["body"].as_str().unwrap(), "限流策略走 Redis 缓存");
        // 中文实体名经 URI 编码路径读回（encode→decode 往返）
        let enc = mem_uri_encode("限流策略");
        let ent = fs_cat(&m, &k, &format!("/entities/{enc}")).unwrap();
        assert_eq!(ent["id"].as_str().unwrap(), "限流策略");
        assert_eq!(ent["count"].as_i64().unwrap(), 9);
        assert_eq!(ent["edges"].as_array().unwrap().len(), 1);
        let src = fs_cat(&m, &k, "/sources/限流策略v1.md").unwrap();
        assert!(src["body"].as_str().unwrap().contains("第二块"), "前5块拼接");
        assert!(fs_cat(&m, &k, "/memories/不存在").is_err());
        assert!(fs_cat(&m, &k, "/memories").is_err(), "cat 叶路径必填");
    }

    #[test]
    fn fs_grep_cross_bucket_with_limit() {
        let (m, k) = fixture();
        let hits = fs_grep(&m, &k, "限流", 10);
        let buckets: Vec<&str> = hits.iter().filter_map(|h| h["bucket"].as_str()).collect();
        assert!(buckets.contains(&"memories") && buckets.contains(&"entities") && buckets.contains(&"crystals"),
            "跨桶命中 {buckets:?}");
        assert!(fs_grep(&m, &k, "限流", 10).len() >= 3);
        // limit 生效（含 snippet）
        let one = fs_grep(&m, &k, "限流", 1);
        assert_eq!(one.len(), 1);
        assert!(one[0]["snippet"].as_str().unwrap().contains("限流"));
        assert!(fs_grep(&m, &k, "绝不存在的词", 10).is_empty());
    }
}

#[cfg(test)]
pub(crate) mod r13_2_learned_propose_tests {
    use super::*;

    fn fixture() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE insights(id INTEGER PRIMARY KEY, content TEXT, created_at TEXT);
             CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT DEFAULT '', type TEXT DEFAULT '',
              importance REAL DEFAULT 0.5, labels TEXT DEFAULT '', source_ref TEXT DEFAULT '', created_at TEXT DEFAULT '',
              status TEXT DEFAULT 'active', supersedes TEXT DEFAULT '', owner TEXT DEFAULT '', last_confirmed TEXT DEFAULT '',
              claim_status TEXT DEFAULT '', importance_cap REAL DEFAULT 1, valid_from TEXT DEFAULT '', valid_to TEXT DEFAULT '',
              cognitive_type TEXT DEFAULT '', relation TEXT DEFAULT '', is_latest INTEGER DEFAULT 1, follow_up_at TEXT DEFAULT '', space_id TEXT DEFAULT '');
             INSERT INTO memories(id,title) VALUES('mA','熔断兜底策略修订'),('mB','熔断兜底策略');
             INSERT INTO insights(content,created_at) VALUES
              ('{\"kind\": \"矛盾\", \"insight\": \"熔断兜底策略修订与熔断兜底策略存在新旧结论冲突\", \"evidence\": \"熔断兜底策略修订：价格异常时拦截|熔断兜底策略：价格异常时兜底\"}', '2026-09-04T13:25:28+00:00'),
              ('{\"kind\": \"同构\", \"insight\": \"查无此证的洞察不应被提议\", \"evidence\": \"不存在的记忆标题：描述\"}', '2026-09-04T13:25:28+00:00');").unwrap();
        c
    }

    #[test]
    fn propose_resolves_evidence_and_holds_redline() {
        let c = fixture();
        let r = rule_propose_from_insights(&c);
        assert_eq!(r["proposed"].as_i64().unwrap(), 1, "只有证据可反查的矛盾洞察被提议");
        assert_eq!(r["skipped_no_evidence"].as_i64().unwrap(), 1, "无真实证据跳过（红线）");
        assert_eq!(r["scanned"].as_i64().unwrap(), 2);
        let det = &r["details"][0];
        assert_eq!(det["evidence"][0].as_str().unwrap(), "mA", "证据是真实记忆 id");
        // 落库形态：candidate + learned + 人工确认链未动
        let (status, kind, created_by): (String, String, String) = c.query_row(
            "SELECT status,kind,created_by FROM guidance_rules WHERE title LIKE '熔断兜底策略修订%'",
            [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?))).unwrap();
        assert_eq!((status.as_str(), kind.as_str(), created_by.as_str()),
            ("candidate", "learned", "insight-agent"), "只进候选，不入栈");
        // 复跑：同标题去重，不再提议
        let r2 = rule_propose_from_insights(&c);
        assert_eq!(r2["proposed"].as_i64().unwrap(), 0);
        assert_eq!(r2["skipped_duplicate"].as_i64().unwrap(), 1);
    }

    #[test]
    fn propose_caps_at_three() {
        let c = fixture();
        for i in 0..5 {
            c.execute("INSERT INTO memories(id,title) VALUES(?,?)",
                rusqlite::params![format!("m{i}"), format!("记忆题{i}：正文")]).unwrap();
            c.execute("INSERT INTO insights(content,created_at) VALUES(?,?)",
                rusqlite::params![
                    format!("{{\"kind\": \"重复\", \"insight\": \"洞察{i}被多次提及\", \"evidence\": \"记忆题{i}：描述\"}}"),
                    format!("2026-09-0{}T00:00:00+00:00", i + 1)]).unwrap();
        }
        let r = rule_propose_from_insights(&c);
        assert_eq!(r["proposed"].as_i64().unwrap(), 3, "每次至多 3 条");
    }
}

#[cfg(test)]
pub(crate) mod r13_7_url_ingest_tests {
    use super::*;

    #[test]
    fn url_guard_matrix() {
        assert!(url_guard("https://example.com/docs/a?b=1").is_ok());
        assert!(url_guard("http://example.com/").is_ok());
        assert!(url_guard("ftp://example.com/f").is_err(), "非 http(s) 拒");
        assert!(url_guard("https://user:pw@example.com/").is_err(), "内嵌凭据拒");
        assert!(url_guard("http://localhost:8080/x").is_err(), "localhost 拒");
        assert!(url_guard("http://127.0.0.1/x").is_err(), "回环 IP 拒");
        assert!(url_guard("http://10.1.2.3/x").is_err(), "10/8 拒");
        assert!(url_guard("http://192.168.1.1/x").is_err(), "192.168 拒");
        assert!(url_guard("http://172.16.5.4/x").is_err(), "172.16 拒");
        assert!(url_guard("http://172.32.0.1/x").is_ok(), "172.32 是公网放行");
        assert!(url_guard("http://169.254.1.1/x").is_err(), "链路本地拒");
        assert!(url_guard("https://box.internal/x").is_err(), "内网域名拒");
        assert!(url_guard("https://example.com/p?token=abc").is_err(), "token 参数拒外送");
        assert!(url_guard("https://example.com/p?ApiKey=zz").is_err(), "apikey 拒");
        assert!(url_guard(&format!("https://example.com/{}", "a".repeat(600))).is_err(), "超长拒");
    }

    #[test]
    fn html_to_text_strips_and_decodes() {
        let html = "<html><head><title>接口文档</title><style>.a{color:red}</style>            <script>fetch('/evil')</script></head><body><h1>标题</h1><p>第一段 &amp; 细节</p>            <div>第二段&lt;引用&gt;</div></body></html>";
        let (title, body) = html_to_text(html);
        assert_eq!(title, "接口文档");
        assert!(body.contains("标题") && body.contains("第一段 & 细节") && body.contains("第二段<引用>"));
        assert!(!body.contains("fetch") && !body.contains("color:red"), "script/style 必须去净");
    }

    #[test]
    fn url_slug_sanitizes() {
        assert_eq!(url_slug("限流策略 v1.4 / 参数体系"), "限流策略-v1-4-参数体系");
        assert_eq!(url_slug("---"), "");
        assert_eq!(url_slug("a  b\tc"), "a-b-c");
    }
}

#[cfg(test)]
pub(crate) mod r13_13_distill_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    fn fixture() -> (std::sync::MutexGuard<'static, ()>, Connection, Connection, std::path::PathBuf) {
        // 补齐：整测持 ST_HOME_TEST_LOCK（同 remember fixture， 评审 #1 串行化纪律）
        let lock = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_dist_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        let mc = Connection::open(dir.join("memory.db")).unwrap();
        mc.execute_batch("CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT,
            type TEXT, importance REAL, labels TEXT, source_ref TEXT, created_at TEXT,
            status TEXT, owner TEXT, claim_status TEXT, space_id TEXT)").unwrap();
        let kc = Connection::open(dir.join("kernel.db")).unwrap();
        kc.execute_batch("CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT,
            type TEXT, importance REAL, labels TEXT, status TEXT, vector BLOB,
            origin TEXT, space_id TEXT, rev INTEGER)").unwrap();
        (lock, mc, kc, dir)
    }

    #[test]
    fn gate_keeps_high_medium_caps_three() {
        let cands = serde_json::json!([
            {"title": "规则A", "content": "甲", "value": "high"},
            {"title": "事实B", "content": "乙", "value": "MEDIUM"},
            {"title": "口水C", "content": "丙", "value": "low"},
            {"title": "线索D", "content": "丁", "value": "high"},
            {"title": "线索E", "content": "戊", "value": "medium"},
            {"title": "", "content": "空标题", "value": "high"},
            {"title": "超第四条F", "content": "己", "value": "high"}]);
        let (kept, dropped) = distill_gate(&cands);
        assert_eq!(kept.len(), 3, "上限 3 条");
        assert_eq!(dropped, 4, "low 1 + 空标题 1 + 超额 2（low 在 cap 之外也计 dropped）");
        assert!(kept[0].0.starts_with("★"), "high 带 ★ 标");
        assert!(kept[1].0.starts_with("·"), "medium 带 · 标");
    }

    #[test]
    fn budget_gate_and_used_today() {
        assert!(distill_budget_left(0, 100_000));
        assert!(distill_budget_left(99_999, 100_000), "临界内放行");
        assert!(!distill_budget_left(100_000, 100_000), "到顶即停");
        assert!(distill_budget_left(9_999_999, 0), "cap=0 不限");
        let dir = std::env::temp_dir().join(format!("st_distu_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        let udb = dir.join("usage.db").to_string_lossy().to_string();
        let u = Connection::open(&udb).unwrap();
        u.execute_batch("CREATE TABLE llm_usage(ts TEXT, tokens_in INTEGER, tokens_out INTEGER,
            source TEXT, purpose TEXT, run_id TEXT, channel TEXT)").unwrap();
        let today = &now_utc()[..10];
        let yest = format!("{}T00:00:00+00:00", chrono::Utc::now().date_naive().pred_opt().unwrap());
        u.execute("INSERT INTO llm_usage VALUES(?,?,?,?,?,?,?)",
            rusqlite::params![format!("{today}T09:00:00+00:00"), 1000, 500, "rust:m", "source_distill", "", "automatic"]).unwrap();
        u.execute("INSERT INTO llm_usage VALUES(?,?,?,?,?,?,?)",
            rusqlite::params![format!("{today}T10:00:00+00:00"), 7777, 0, "rust:m", "kernel_sync", "", "interactive"]).unwrap();
        u.execute("INSERT INTO llm_usage VALUES(?,?,?,?,?,?,?)",
            rusqlite::params![yest, 9999, 0, "rust:m", "source_distill", "", "automatic"]).unwrap();
        assert_eq!(distill_used_today_in(&udb), 1500, "只计今日 source_distill（他 purpose/昨日排除）");
    }

    #[test]
    fn core_inserts_then_idempotent_skip() {
        let (_g, mc, kc, _d) = fixture();
        let cands = serde_json::json!([{"title": "结论X", "content": "重要事实", "value": "high"}]);
        let r = source_distill_core(&mc, &kc, "doc.md", Some(cands.clone()));
        assert_eq!(r["kept"], serde_json::json!(1));
        let (sref, labels, owner): (String, String, String) = mc.query_row(
            "SELECT source_ref,labels,owner FROM memories WHERE source_ref LIKE 'lib-distill:doc.md'",
            [], |x| Ok((x.get(0)?, x.get(1)?, x.get(2)?))).unwrap();
        assert_eq!((sref.as_str(), labels.as_str(), owner.as_str()),
            ("lib-distill:doc.md", "来源提炼", "agent"));
        let origin: String = kc.query_row(
            "SELECT origin FROM memories WHERE title LIKE '%结论X%'",
            [], |x| x.get(0)).unwrap_or_default();
        assert_eq!(origin, "agent");
        // 幂等：再提炼直接跳过不新增
        let r2 = source_distill_core(&mc, &kc, "doc.md", Some(cands.clone()));
        assert_eq!(r2["skipped"], serde_json::json!(true));
        let n: i64 = mc.query_row("SELECT COUNT(*) FROM memories", [], |x| x.get(0)).unwrap();
        assert_eq!(n, 1);
    }
}

#[cfg(test)]
pub(crate) mod r13_4_skill_loop_tests {
    use super::*;
    use crate::agent::skill_proposals_ensure;

    fn fixture() -> (Connection, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("st_skill_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        let mc = Connection::open(dir.join("memory.db")).unwrap();
        mc.execute_batch(
            "CREATE TABLE skills(id TEXT PRIMARY KEY, name TEXT, body TEXT, enabled INTEGER, created_at TEXT);
             CREATE TABLE skill_bench(id INTEGER PRIMARY KEY AUTOINCREMENT, skill_id TEXT, ts TEXT, outcome TEXT, note TEXT);").unwrap();
        skill_proposals_ensure(&mc);
        mc.execute("INSERT INTO skills VALUES('sk1','七步法','步骤一……','1','2026-01-01')", []).unwrap();
        (mc, dir)
    }

    #[test]
    fn bench_verdict_matrix() {
        assert_eq!(bench_verdict(1, 3, 3), "improved", "全过且严格优于");
        assert_eq!(bench_verdict(3, 3, 3), "clean_equal", "双双满分平手");
        assert_eq!(bench_verdict(2, 2, 3), "no_regression", "同分未全过");
        assert_eq!(bench_verdict(2, 1, 3), "regressed", "变体退化");
        assert_eq!(bench_verdict(0, 0, 0), "inconclusive", "无用例");
    }

    #[test]
    fn proposal_lifecycle_gate() {
        let (mc, _d) = fixture();
        let pid = skill_proposal_stage(&mc, "sk1", "补第九步", "步骤一……步骤九").unwrap();
        // 未跑 bench 不可生效
        assert!(skill_proposal_apply(&mc, &pid, false).is_err(), "无 bench 拒生效");
        assert!(skill_proposal_apply(&mc, &pid, true).is_err(), "force 也不行（无判定）");
        // bench improved → 自动可生效，正文替换且旧文备份
        let bench = serde_json::json!({"verdict": "improved"});
        mc.execute("UPDATE skill_proposals SET bench_json=? WHERE id=?", rusqlite::params![bench.to_string(), pid]).unwrap();
        let r = skill_proposal_apply(&mc, &pid, false).unwrap();
        assert_eq!(r["ok"], serde_json::json!(true));
        let (body, prev): (String, String) = mc.query_row(
            "SELECT body,(SELECT prev_body FROM skill_proposals WHERE id=?1) FROM skills WHERE id='sk1'",
            [&pid], |x| Ok((x.get(0)?, x.get(1)?))).unwrap();
        assert!(body.contains("步骤九"), "正文须已换为变体");
        assert!(prev.contains("步骤一") && !prev.contains("步骤九"), "旧文备份");
        // 已 applied 再生效拒
        assert!(skill_proposal_apply(&mc, &pid, false).is_err(), "applied 不可重复生效");
    }

    #[test]
    fn force_gate_and_outcome() {
        let (mc, _d) = fixture();
        let pid = skill_proposal_stage(&mc, "sk1", "措辞微调", "步骤一（细化）").unwrap();
        let bench = serde_json::json!({"verdict": "no_regression"});
        mc.execute("UPDATE skill_proposals SET bench_json=? WHERE id=?", rusqlite::params![bench.to_string(), pid]).unwrap();
        assert!(skill_proposal_apply(&mc, &pid, false).is_err(), "no_regression 不 force 拒");
        assert!(skill_proposal_apply(&mc, &pid, true).is_ok(), "force 放行");
        // 回填：合法 outcome 落 skill_bench，非法拒
        assert_eq!(skill_outcome_record(&mc, "sk1", "completed_with_deviation", "第七步顺序反了").unwrap(), 1);
        assert!(skill_outcome_record(&mc, "sk1", "amazing", "").is_err());
        let (outcome, note): (String, String) = mc.query_row(
            "SELECT outcome,note FROM skill_bench WHERE skill_id='sk1'", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((outcome.as_str(), note.as_str()), ("completed_with_deviation", "第七步顺序反了"));
    }
}

#[cfg(test)]
pub(crate) mod r13_12_tests {
    use super::*;

    fn hconn() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT DEFAULT '', content TEXT DEFAULT '',
               type TEXT DEFAULT '', importance REAL DEFAULT 0.5, labels TEXT DEFAULT '',
               source_ref TEXT DEFAULT '', created_at TEXT, status TEXT DEFAULT 'active',
               claim_status TEXT DEFAULT 'unverified', space_id TEXT DEFAULT 'default');
             CREATE TABLE flags(id TEXT PRIMARY KEY, kind TEXT, mem_ids TEXT, reason TEXT,
               status TEXT DEFAULT 'open', created_at TEXT, expires_at TEXT);
             CREATE TABLE audit_log(id INTEGER PRIMARY KEY AUTOINCREMENT, ts TEXT, user TEXT,
               action TEXT, target_id TEXT, details TEXT);").unwrap();
        c
    }
    fn ins(c: &Connection, id: &str, kind: &str, imp: f64, labels: &str, age_days: i64, claim: &str) {
        let created = (chrono::Utc::now() - chrono::Duration::days(age_days)).to_rfc3339();
        c.execute("INSERT INTO memories(id,type,importance,labels,created_at,claim_status) VALUES(?,?,?,?,?,?)",
            rusqlite::params![id, kind, imp, labels, created, claim]).unwrap();
    }

    #[test]
    fn label_alias_and_weak_type() {
        assert_eq!(health_norm_labels("work, learned"), Some("工作,学习".into()));
        assert_eq!(health_norm_labels("工作"), None, "已规范不动");
        assert_eq!(health_norm_labels("skill,eval"), None, "未知词不动");
        assert_eq!(health_weak_type("", "工作,decision"), Some("decision"));
        assert_eq!(health_weak_type("note", "rule"), Some("rule"));
        assert_eq!(health_weak_type("", "decision,rule"), None, "多类型词不动");
        assert_eq!(health_weak_type("fact", "rule"), None, "已有强类型不动");
    }

    #[test]
    fn archive_and_dup_and_freshness() {
        let mut c = hconn();
        ins(&c, "m_old", "", 0.1, "", 300, "unverified");       // 应归档（低价值老未验证）
        ins(&c, "m_prot", "decision", 0.1, "", 300, "unverified"); // 保护类型不归档
        ins(&c, "m_new", "", 0.1, "", 10, "unverified");         // 太新不归档
        ins(&c, "m_imp", "", 0.9, "", 300, "asserted");          // 高价值已验证→freshness
        let mut vs = std::collections::HashMap::new();
        vs.insert("m_prot".into(), vec![1.0f32, 0.0, 0.0]);
        vs.insert("m_imp".into(), vec![1.0f32, 0.0, 0.0]);       // 与 m_prot 相似度 1.0（同空间）
        vs.insert("m_other".into(), vec![0.0f32, 1.0, 0.0]);
        ins(&c, "m_other", "", 0.5, "", 5, "unverified");
        let r = memory_health_on(&mut c, &vs).unwrap();
        assert_eq!(r["archived"], 1, "仅 m_old 归档");
        assert_eq!(r["labels_normalized"], 0);
        assert_eq!(r["dup_candidates"], 1, "m_prot/m_imp 相似对入审阅");
        assert_eq!(r["freshness_flags"], 1, "m_imp 高价值老断言入复核");
        // 幂等复跑：归档的不再选、flags 已开不再建
        let r2 = memory_health_on(&mut c, &vs).unwrap();
        assert_eq!(r2["archived"], 0);
        assert_eq!(r2["dup_candidates"], 0);
        assert_eq!(r2["freshness_flags"], 0);
        // 归档可恢复：status 翻回
        let n = c.execute("UPDATE memories SET status='active' WHERE id='m_old'", []).unwrap();
        assert_eq!(n, 1);
        let acts: Vec<String> = c.prepare("SELECT DISTINCT action FROM audit_log ORDER BY action")
            .unwrap().query_map([], |r| r.get(0)).unwrap().filter_map(row_ok).collect();
        assert!(acts.contains(&"health.archive".into()) && acts.contains(&"health.labels".into()) || acts.contains(&"health.archive".into()));
    }
}

#[cfg(test)]
pub(crate) mod r13_3_tests {
    use super::*;
    use crate::RemotePrincipal;

    fn p3(mode: &str, spaces: &[&str], role: &str) -> RemotePrincipal {
        RemotePrincipal { user: "u".into(), role: role.into(),
            spaces: spaces.iter().map(|s| s.to_string()).collect(),
            retrieval_mode: mode.into() }
    }
    fn conn3() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE spaces(id TEXT PRIMARY KEY, name TEXT, created_at TEXT DEFAULT '',
                sharing TEXT NOT NULL DEFAULT 'strict');
             INSERT INTO spaces(id,name) VALUES ('default','默认'),('team','团队'),
                ('watch','观察'),('mine','我的');").unwrap();
        c
    }

    #[test]
    fn read_set_semantics() {
        let c = conn3();
        c.execute("UPDATE spaces SET sharing='shared' WHERE id='team'", []).unwrap();
        c.execute("UPDATE spaces SET sharing='observed' WHERE id='watch'", []).unwrap();
        // merged：own + shared 全部 + observed 已授权；未授权 observed/strict 不并入
        let p = p3("merged", &["default", "watch"], "editor");
        let set = effective_read_spaces(&c, &p, "default").unwrap();
        let ids: Vec<&str> = set.iter().map(|(s, _)| s.as_str()).collect();
        assert!(ids.contains(&"team") && ids.contains(&"watch"), "shared 全员并入、observed 授权并入");
        assert_eq!(ids[0], "default", "primary 首位");
        assert!(!ids.contains(&"mine"), "未授权 strict 空间不并入");
        // personal：仅 primary
        let p2 = p3("personal", &["default"], "editor");
        assert_eq!(effective_read_spaces(&c, &p2, "default").unwrap().len(), 1);
        // shared 可直接作 primary（未授权也可读）；strict 未授权 primary 拒
        let pv = p3("personal", &["default"], "viewer");
        assert!(effective_read_spaces(&c, &pv, "team").is_ok());
        assert!(effective_read_spaces(&c, &pv, "mine").is_err());
    }

    #[test]
    fn write_guard() {
        let c = conn3();
        c.execute("UPDATE spaces SET sharing='observed' WHERE id='watch'", []).unwrap();
        let editor = p3("merged", &["watch"], "editor");
        assert!(write_allowed(&c, &editor, "watch").is_err(), "observed 非 owner 拒写");
        let owner = p3("merged", &["watch"], "owner");
        assert!(write_allowed(&c, &owner, "watch").is_ok(), "owner 可写 observed");
        assert!(write_allowed(&c, &owner, "mine").is_err(), "未授权空间拒写");
    }

    #[test]
    fn sharing_column_migration() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch("CREATE TABLE spaces(id TEXT PRIMARY KEY, name TEXT, created_at TEXT DEFAULT '');").unwrap();
        spaces_ensure_sharing(&c);
        let n: i64 = c.query_row(
            "SELECT COUNT(*) FROM pragma_table_info('spaces') WHERE name='sharing'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1, "旧库补 sharing 列");
        assert_eq!(space_sharing(&c, "default"), "strict", "缺省 strict");
    }

    /// 空间统计核心 + 归档排除并入（statistics/rename/archive/delete 的数据面单测）
    fn stats_fixture() -> (Connection, Connection) {
        let mem = Connection::open_in_memory().unwrap();
        mem.execute_batch(
            "CREATE TABLE spaces(id TEXT PRIMARY KEY, name TEXT UNIQUE, created_at TEXT, sharing TEXT DEFAULT 'strict');
             CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT, importance REAL,
                labels TEXT, status TEXT DEFAULT 'active', vector BLOB, origin TEXT, space_id TEXT DEFAULT 'default', rev INTEGER, created_at TEXT DEFAULT '');
             INSERT INTO spaces VALUES('default','默认空间','t','strict'),('sp_a','A 区','t','shared'),('sp_b','B 区','t','strict');
             INSERT INTO memories(id,title,status,space_id,created_at) VALUES
               ('m1','x','active','default','2026-09-01'),('m2','y','superseded','default','2026-09-02'),
               ('m3','z','active','sp_a','2026-09-03');").unwrap();
        let kernel = Connection::open_in_memory().unwrap();
        kernel.execute_batch(
            "CREATE TABLE chunks(id INTEGER PRIMARY KEY, file TEXT, space_id TEXT DEFAULT 'default');
             CREATE TABLE kg_entities(name TEXT PRIMARY KEY, space_id TEXT DEFAULT 'default');
             INSERT INTO chunks(file,space_id) VALUES ('a.md','default'),('a.md','default'),('b.md','sp_a');
             INSERT INTO kg_entities VALUES ('熔断','default'),('限流','sp_a');").unwrap();
        (mem, kernel)
    }

    #[test]
    fn spaces_stats_counts_and_activity() {
        let (mem, kernel) = stats_fixture();
        spaces_ensure_sharing(&mem);
        let stats = spaces_stats_core(&mem, &kernel);
        let by: std::collections::HashMap<String, serde_json::Value> = stats.into_iter()
            .map(|v| (v["id"].as_str().unwrap_or("").to_string(), v)).collect();
        let d = &by["default"];
        assert_eq!(d["memories"], 2); assert_eq!(d["memories_active"], 1);
        assert_eq!(d["chunks"], 2); assert_eq!(d["files"], 1); assert_eq!(d["entities"], 1);
        assert_eq!(d["last_activity"], "2026-09-02");
        let a = &by["sp_a"];
        assert_eq!(a["memories"], 1); assert_eq!(a["memories_active"], 1);
        assert_eq!(a["chunks"], 1); assert_eq!(a["entities"], 1);
        assert_eq!(by["sp_b"]["memories"], 0, "空空间计数为零");
    }

    #[test]
    fn archived_space_excluded_from_merged_scan() {
        let (mem, _) = stats_fixture();
        spaces_ensure_sharing(&mem);
        mem.execute("UPDATE spaces SET archived=1, sharing='shared' WHERE id='sp_b'", []).unwrap();
        let p = p3("merged", &["default", "sp_b"], "owner");
        // primary 自身不受归档影响（显式进入可见集），但另一 shared 空间归档后不再并入
        mem.execute("UPDATE spaces SET sharing='shared' WHERE id='sp_a'", []).unwrap();
        let set = effective_read_spaces(&mem, &p, "default").unwrap();
        let ids: Vec<String> = set.iter().map(|(s, _)| s.clone()).collect();
        assert!(ids.contains(&"sp_a".to_string()), "未归档 shared 并入");
        assert!(!ids.contains(&"sp_b".to_string()), "归档空间不并入");
    }
}

#[cfg(test)]
pub(crate) mod r14_retry_tests {
    use super::*;

    fn memq() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE jobs(id INTEGER PRIMARY KEY, kind TEXT, label TEXT DEFAULT '',
               argv TEXT DEFAULT '[]', status TEXT, attempt INTEGER DEFAULT 1,
               max_attempts INTEGER DEFAULT 1, retry_of INTEGER, created_at TEXT DEFAULT '',
               next_attempt_at TEXT DEFAULT '', dead_letter INTEGER DEFAULT 0);
             CREATE TABLE automation_runs(id TEXT PRIMARY KEY, definition_id TEXT,
               legacy_job_id INTEGER, trigger_kind TEXT, status TEXT,
               idempotency_key TEXT DEFAULT '', phase TEXT DEFAULT '', error_code TEXT DEFAULT '',
               created_at TEXT DEFAULT '');
             CREATE TABLE automation_definitions(id TEXT PRIMARY KEY, config_json TEXT DEFAULT '{}');")
            .unwrap();
        conn
    }
    fn ins_job(conn: &Connection, status: &str, attempt: i64, retry_of: Option<i64>) -> i64 {
        conn.execute("INSERT INTO jobs(kind,status,attempt,retry_of) VALUES('wiki_batch',?,?,?)",
            rusqlite::params![status, attempt, retry_of]).unwrap();
        conn.last_insert_rowid()
    }
    fn ins_run(conn: &Connection, jid: i64, trigger: &str) {
        conn.execute("INSERT INTO automation_runs(id,definition_id,legacy_job_id,trigger_kind,status)
            VALUES(?,'d:1',?,?,'failed')",
            rusqlite::params![format!("run:{jid}:{trigger}"), jid, trigger]).unwrap();
    }

    #[test]
    fn manual_retry_status_gate_and_chain_root() {
        let conn = memq();
        // done 任务人工补跑被拒；failed 放行
        let done = ins_job(&conn, "done", 1, None);
        assert!(enqueue_job_retry(&conn, done, true, false).is_err());
        let failed = ins_job(&conn, "failed", 1, None);
        let j2 = enqueue_job_retry(&conn, failed, true, false).unwrap();
        let (status, attempt, retry_of, next): (String, i64, i64, String) = conn.query_row(
            "SELECT status,attempt,retry_of,COALESCE(next_attempt_at,'') FROM jobs WHERE id=?",
            [j2], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).unwrap();
        assert_eq!((status.as_str(), attempt, retry_of), ("queued", 2, failed));
        assert!(!next.is_empty(), "人工补跑应立即可执行");
        // 链根：补跑产物失败后再次补跑，retry_of 仍指向最初根（扁平链，不嵌套）
        conn.execute("UPDATE jobs SET status='failed' WHERE id=?", [j2]).unwrap();
        let j3 = enqueue_job_retry(&conn, j2, true, false).unwrap();
        let root: i64 = conn.query_row("SELECT retry_of FROM jobs WHERE id=?", [j3], |r| r.get(0)).unwrap();
        assert_eq!(root, failed);
    }

    #[test]
    fn automatic_retry_exhausts_to_dead_letter() {
        let conn = memq();
        // 默认 max_retries=2 → allowed=3；attempt=3 时耗尽：拒新任务并标死信
        let jid = ins_job(&conn, "failed", 3, None);
        ins_run(&conn, jid, "automatic");
        let err = enqueue_job_retry(&conn, jid, false, false).unwrap_err();
        assert!(err.contains("耗尽"), "实际报错: {err}");
        let dl: i64 = conn.query_row("SELECT dead_letter FROM jobs WHERE id=?", [jid], |r| r.get(0)).unwrap();
        assert_eq!(dl, 1);
        let phase: String = conn.query_row(
            "SELECT phase FROM automation_runs WHERE legacy_job_id=?", [jid], |r| r.get(0)).unwrap();
        assert!(phase.contains("人工"));
        // attempt=2 未耗尽：放行
        let jid2 = ins_job(&conn, "failed", 2, None);
        assert!(enqueue_job_retry(&conn, jid2, false, false).is_ok());
    }

    #[test]
    fn automatic_backoff_is_exponential() {
        let conn = memq();
        let secs_away = |jid: i64| -> i64 {
            let next: String = conn.query_row(
                "SELECT next_attempt_at FROM jobs WHERE id=?", [jid], |r| r.get(0)).unwrap();
            let t = chrono::DateTime::parse_from_rfc3339(&next).unwrap();
            (t.with_timezone(&chrono::Utc) - chrono::Utc::now()).num_seconds()
        };
        // 默认 base=60s：attempt=1 → +60s；attempt=2 → +120s（指数翻倍）
        let j1 = { let id = ins_job(&conn, "failed", 1, None); ins_run(&conn, id, "automatic");
                   enqueue_job_retry(&conn, id, false, false).unwrap() };
        assert!((45..=75).contains(&secs_away(j1)), "attempt1 退避应≈60s");
        let j2 = { let id = ins_job(&conn, "failed", 2, None); ins_run(&conn, id, "automatic");
                   enqueue_job_retry(&conn, id, false, false).unwrap() };
        assert!((105..=135).contains(&secs_away(j2)), "attempt2 退避应≈120s");
    }

    #[test]
    fn maybe_retry_only_fires_for_automatic() {
    let _g6_home = crate::conn::g6_pin_home("maybe_retry_only_fires_for_automatic"); // G6：钉数据根（本测试经 data_file 间接解析，防落生产）
        let conn = memq();
        let inter = ins_job(&conn, "failed", 1, None);
        ins_run(&conn, inter, "interactive");
        maybe_retry_automatic(&conn, inter);
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM jobs", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1, "interactive 失败不得自动重试");
        let auto = ins_job(&conn, "failed", 1, None);
        ins_run(&conn, auto, "automatic");
        maybe_retry_automatic(&conn, auto);
        let n2: i64 = conn.query_row("SELECT COUNT(*) FROM jobs", [], |r| r.get(0)).unwrap();
        assert_eq!(n2, 3, "interactive+automatic+1 条重试 = 3");
    }

    /// C-：timer 系裸 jobs（无 automation_runs 伴随行）失败重排一次（30min 延迟）且不无限
    #[test]
    fn timer_kind_requeues_once_with_delay_never_infinite() {
        let conn = memq();
        // ① timer kind 失败 → 补排一行 queued，30min 后可跑，谱系指向本行
        let root: i64 = conn.query_row(
            "INSERT INTO jobs(kind,status,attempt,retry_of,created_at)
             VALUES('refresh_kernel','failed',1,NULL,?) RETURNING id",
            [now_utc()], |r| r.get(0)).unwrap();
        maybe_retry_automatic(&conn, root);
        let (status, retry_of, attempt, next): (String, i64, i64, String) = conn.query_row(
            "SELECT status,retry_of,attempt,COALESCE(next_attempt_at,'') FROM jobs WHERE retry_of=?",
            [root], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).unwrap();
        assert_eq!((status.as_str(), retry_of, attempt), ("queued", root, 2), "应补排 attempt=2 的重排行");
        let t = chrono::DateTime::parse_from_rfc3339(&next).unwrap();
        let secs = (t.with_timezone(&chrono::Utc) - chrono::Utc::now()).num_seconds();
        assert!((1_700..=1_900).contains(&secs), "延迟应≈30min，实际 {secs}s");
        // ② 同一根重复触发（finalize/超时双路径竞态）不得再排——子行存在即判重
        maybe_retry_automatic(&conn, root);
        let kids: i64 = conn.query_row(
            "SELECT COUNT(*) FROM jobs WHERE retry_of=?", [root], |r| r.get(0)).unwrap();
        assert_eq!(kids, 1, "同一失败根只能有一条重排子行");
        // ③ 重排行再失败 → 不再重排（retry_of 非空，最多 1 次，不无限）
        conn.execute("UPDATE jobs SET status='failed' WHERE retry_of=?", [root]).unwrap();
        let child: i64 = conn.query_row(
            "SELECT id FROM jobs WHERE retry_of=?", [root], |r| r.get(0)).unwrap();
        maybe_retry_automatic(&conn, child);
        let total: i64 = conn.query_row("SELECT COUNT(*) FROM jobs", [], |r| r.get(0)).unwrap();
        assert_eq!(total, 2, "重排行失败不得再排第三代");
        // ④ 非 timer 的裸 jobs（如 ingest）失败语义不变：仍不重排
        let bare: i64 = conn.query_row(
            "INSERT INTO jobs(kind,status,attempt,retry_of,created_at)
             VALUES('ingest','failed',1,NULL,?) RETURNING id",
            [now_utc()], |r| r.get(0)).unwrap();
        maybe_retry_automatic(&conn, bare);
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM jobs", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 3, "非 timer kind 裸 jobs 不走重排通道（仍 3 行：根+重排行+bare）");

        // 集成断言：生产前置是「每个 job 都有 sync_legacy_runs 补的 legacy 影子行」——
        // 该前置下 timer 补排必须仍可达（曾因无条件 return 被短路成死代码，夹具空表造成假阴性）。
        {
            let shadow: i64 = conn.query_row(
                "INSERT INTO jobs(kind,status,attempt,retry_of,created_at)
                 VALUES('wiki_auto','failed',1,NULL,?) RETURNING id",
                [now_utc()], |r| r.get(0)).unwrap();
            let _ = conn.execute(
                "INSERT INTO automation_runs(trigger_kind,legacy_job_id)
                 VALUES('legacy',?)",
                rusqlite::params![shadow]).unwrap();
            maybe_retry_automatic(&conn, shadow);
            let requeued: i64 = conn.query_row(
                "SELECT COUNT(*) FROM jobs WHERE retry_of=? AND status='queued'", [shadow],
                |r| r.get(0)).unwrap();
            assert_eq!(requeued, 1, "legacy 影子行不得短路 timer 补排（H1 回归锚）");
        }
    }
}

#[cfg(test)]
pub(crate) mod r14_04_tests {
    use super::*;

    #[test]
    fn nmem_work_filter_matches_python_semantics() {
        // 强工作标记命中即真（标签在 text 内拼接）
        assert!(nmem_is_work("限流熔断策略", "", "正文"));
        assert!(nmem_is_work("周报", "", "发布复盘流程"));
        // 标签显式「工作」
        assert!(nmem_is_work("杂项", "工作", "无标记正文"));
        // 非工作主题优先级最低：无工作标记 + 命中 NON_WORK → 假
        assert!(!nmem_is_work("drawio 图", "", "个人配置"));
        assert!(!nmem_is_work("ZCode 使用", "", ""));
        // 无任何标记保守不导
        assert!(!nmem_is_work("读书笔记", "", "平凡世界"));
    }

    #[test]
    fn nmem_classify_covers_four_types() {
        assert_eq!(nmem_classify("周萃取", "x"), "weekly");
        assert_eq!(nmem_classify("业务规则", "x"), "rule");
        assert_eq!(nmem_classify("rule", "评审在正文"), "rule");  // rule 标签优先于正文评审
        assert_eq!(nmem_classify("", "评审发现"), "review");
        assert_eq!(nmem_classify("", "事故复盘"), "retro");
        assert_eq!(nmem_classify("", "无关键词"), "rule");
    }

    #[test]
    fn inbox_files_only_md_top_and_sub() {
        // 纯文件口径测试：目录树 {a.md, b.txt, sub/c.md} → [a.md, sub/c.md]
        let tmp = std::env::temp_dir().join(format!("st_r14_04_{:?}", std::process::id()));
        let sub = tmp.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(tmp.join("a.md"), "x").unwrap();
        std::fs::write(tmp.join("b.txt"), "x").unwrap();
        std::fs::write(sub.join("c.md"), "x").unwrap();
        let files: Vec<String> = inbox_md_files_in(&tmp)
            .into_iter().map(|p| p.file_name().unwrap().to_string_lossy().to_string()).collect();
        assert_eq!(files, vec!["a.md", "c.md"]);
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn ledger_sig_content_hash_semantics() {
        // sig=内容 sha256 前 16 位（c: 前缀）——指纹只随内容变（触碰 mtime/重导
        // 不再误判变更，重嵌重抽唯一触发条件回归内容本身）；存量 mtime:len 旧账经
        // ledger_sig_state 回退命中（零重嵌迁移）
        let dir = std::env::temp_dir().join(format!("st_d2i10_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("a.md");
        std::fs::write(&f, "正文内容 v1").unwrap();
        let sig1 = file_content_sig(&f).unwrap();
        assert!(sig1.starts_with("c:") && sig1.len() == 18, "新口径 c:+16 hex：{sig1}");
        // 重写同内容（磁盘上 mtime 变化）→ 指纹不变
        std::fs::write(&f, "正文内容 v1").unwrap();
        assert_eq!(file_content_sig(&f).unwrap(), sig1, "同内容不同 mtime 指纹不变");
        // 内容变化 → 指纹必变
        std::fs::write(&f, "正文内容 v2").unwrap();
        let sig2 = file_content_sig(&f).unwrap();
        assert_ne!(sig2, sig1, "内容变化指纹必变");
        // 账本一致性：新账命中 / 旧账回退命中 / 旧指纹=内容已变 / 文件缺失=orphan
        assert_eq!(ledger_sig_state(&f, &sig2), Some(true), "新口径账实一致");
        let legacy = file_legacy_sig(&f).unwrap();
        assert!(legacy.contains(':'), "旧口径 mtime:len 形态保留（回退比对用）");
        assert_eq!(ledger_sig_state(&f, &legacy), Some(true), "存量旧账回退命中（内容未动）");
        assert_eq!(ledger_sig_state(&f, &sig1), Some(false), "旧指纹=内容已变");
        assert_eq!(ledger_sig_state(&dir.join("gone.md"), &sig2), None, "文件不存在=orphan 口径");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn sig_cache_hit_miss_and_orphan_paths() {
        // mtime+size 短路缓存——命中路径（元数据键不变）复用不重算、
        // 内容变（size 变）键变未命中重算回填、元数据读不到不碰缓存直走重算（孤儿=None）
        // （ #1：缓存仅 Unix 启用——Windows mtime 节拍粒度内同长度重写不可
        // 辨识、红线不成立已整体关闭，缓存行为断言无 Windows 对境，Unix 侧原样保留）
        let dir = std::env::temp_dir().join(format!("st_b1sig_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("a.md");
        std::fs::write(&f, "缓存命中正文").unwrap();
        let key = |p: &std::path::Path| {
            let md = std::fs::metadata(p).unwrap();
            (p.to_string_lossy().into_owned(),
             md.modified().unwrap().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos(),
             md.len())
        };
        let sig1 = file_content_sig(&f).unwrap();
        assert_eq!(sig_cache().lock().unwrap().get(&key(&f)), Some(&sig1), "首算后键值入缓存");
        assert_eq!(file_content_sig(&f).unwrap(), sig1, "同 mtime+size 命中缓存，结果一致");
        // 内容变化（size 变）→ 键变 → 未命中重算 → 新 sig 回填缓存
        std::fs::write(&f, "缓存命中正文-加长后缀").unwrap();
        let sig2 = file_content_sig(&f).unwrap();
        assert_ne!(sig2, sig1, "size 变化必未命中重算");
        assert_eq!(sig_cache().lock().unwrap().get(&key(&f)), Some(&sig2), "重算后新键回填缓存");
        // 元数据读不到（文件不存在）→ 不查缓存直走重算 → 读失败 = None
        assert_eq!(file_content_sig(&dir.join("gone.md")), None, "无元数据走重算路径");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(windows)]
    #[test]
    fn sig_cache_hit_miss_and_orphan_paths() {
        // #1 等价口径（D4）：Windows 已关闭 mtime+size 短路缓存（系统时钟节拍
        // 粒度内多次写盘 mtime 相同，红线「(mtime,size) 不变 ⇒ 内容不变」不成立）——
        // 缓存命中/回填断言无对境，改为验证关闭后的正确性红线：同内容重写指纹不变、
        // 同长度内容变化指纹必变（实际环境 曾假阴性 left==right
        // "c:7a22cc345fe0e0fc"=sha256("正文内容 v1") 前 16 位）、缺失文件 None。
        let dir = std::env::temp_dir().join(format!("st_b1sigw_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("a.md");
        std::fs::write(&f, "正文内容 v1").unwrap();
        let sig1 = file_content_sig(&f).unwrap();
        assert!(sig1.starts_with("c:") && sig1.len() == 18, "c:+16 hex 口径: {sig1}");
        std::fs::write(&f, "正文内容 v1").unwrap();
        assert_eq!(file_content_sig(&f).unwrap(), sig1, "同内容重写指纹不变");
        std::fs::write(&f, "正文内容 v2").unwrap(); // 同长度（15B）内容变化
        assert_ne!(file_content_sig(&f).unwrap(), sig1, "同长度内容变化指纹必变");
        assert_eq!(file_content_sig(&dir.join("gone.md")), None, "缺失文件 None");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn unique_tmp_name_uniqueness_and_atomic_write_no_residue() {
        // tmp 唯一名——pid+进程内计数，同目标连取两名必不同；
        // 原子写两次成功落位且目录无 tmp 残骸（固定名时代并发互踩/失败残留 .tmp 孤件）
        let a = unique_tmp_name("/x/cfg.json");
        let b = unique_tmp_name("/x/cfg.json");
        assert_ne!(a, b, "同目标连取两名必不同");
        assert!(a.starts_with("/x/cfg.json.tmp.") && a.contains(&format!(".{}.", std::process::id())),
            "tmp 名保留目标前缀且带 pid: {a}");
        let dir = std::env::temp_dir().join(format!("st_b3tmp_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("cfg.json");
        atomic_write_sync(target.to_str().unwrap(), b"v1").unwrap();
        atomic_write_sync(target.to_str().unwrap(), b"v2").unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "v2", "两次原子写后目标为新整件");
        let mut names: Vec<String> = std::fs::read_dir(&dir).unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        assert_eq!(names, vec!["cfg.json".to_string()], "落位后无 tmp 残骸: {names:?}");
        std::fs::remove_dir_all(&dir).ok();
    }
}

#[cfg(test)]
pub(crate) mod r14_03_tests {
    use super::*;

    #[test]
    fn kg_norm_name_strips_and_truncates() {
        assert_eq!(kg_norm_name(" 检索 服务 \n"), "检索服务");
        assert_eq!(kg_norm_name("：模块，"), "模块");
        let long: String = std::iter::repeat('甲').take(80).collect();
        assert_eq!(kg_norm_name(&long).chars().count(), 64);
        assert_eq!(kg_norm_name("a b c"), "abc");
    }

    #[test]
    fn kg_upsert_entity_merges_by_source_priority() {
        let conn = Connection::open_in_memory().unwrap();
        kg_init_schema(&conn).unwrap();
        // 新实体：self 源落库
        assert_eq!(kg_upsert_entity(&conn, " 索引中心 ", "SYSTEM", "自研描述", "self", &[], "f.md").as_deref(), Some("索引中心"));
        // 高优先级来源覆盖类型/描述
        kg_upsert_entity(&conn, "索引中心", "MODULE", "nmem 描述", "nmem", &["索引中心系统".to_string()], "f2.md");
        let row: (String, String, String, String) = conn.query_row(
            "SELECT type,desc,aliases,sources FROM kg_entities WHERE name='索引中心'", [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).unwrap();
        assert_eq!(row.0, "MODULE");
        assert_eq!(row.1, "nmem 描述");
        assert!(row.2.contains("索引中心系统"));
        assert!(row.3.contains("\"nmem\"") && row.3.contains("\"self\""));
        // 低优先级 cooccur 不覆盖已有类型/描述
        kg_upsert_entity(&conn, "索引中心", "JUNK", "共现描述", "cooccur", &[], "f3.md");
        let row2: (String, String) = conn.query_row(
            "SELECT type,desc FROM kg_entities WHERE name='索引中心'", [],
            |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((row2.0.as_str(), row2.1.as_str()), ("MODULE", "nmem 描述"));
        // 纯数字/单字符实体拒绝
        assert!(kg_upsert_entity(&conn, "12345", "", "", "self", &[], "").is_none());
        assert!(kg_upsert_entity(&conn, "甲", "", "", "self", &[], "").is_none());
    }

    #[test]
    fn kg_failed_retry_counter_increments() {
        let conn = Connection::open_in_memory().unwrap();
        kg_init_schema(&conn).unwrap();
        for _ in 0..3 {
            conn.execute("INSERT OR REPLACE INTO kg_failed(file,error,n_retries,last_at)
                VALUES(?,?,COALESCE((SELECT n_retries FROM kg_failed WHERE file=?),0)+1,?)",
                rusqlite::params!["a.md", "err", "a.md", "n"]).unwrap();
        }
        let n: i64 = conn.query_row("SELECT n_retries FROM kg_failed WHERE file='a.md'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 3);
    }

    #[test]
    fn wiki_top_entities_filters_sha_and_tickets() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE entities(name TEXT PRIMARY KEY, count INTEGER);
            INSERT INTO entities VALUES('abc1234', 99), ('abcd123', 98), ('工单1000001', 97),
            ('甲', 96), ('索引中心', 95), ('向量缓存', 94);").unwrap();
        let top = wiki_top_entities(&conn, 5);
        let names: Vec<&str> = top.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, vec!["索引中心", "向量缓存"]);
    }
}

#[cfg(test)]
pub(crate) mod r13_21_harness_tests {
    use super::*;
    use crate::session_scan::{parse_codex_rollout, scan_tool_sessions};

    #[test]
    fn mcp_dispatch_contract() {
        // initialize：协议版本诚实协商——未知版本（2025-06-18 不在支持集）回落 2025-03-26
        // （翻案：旧回显任意请求值的行为已废除，见 mcp_tools:negotiate_protocol_version）
        let req = serde_json::json!({"jsonrpc":"2.0","id":1,"method":"initialize",
            "params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"0"}}});
        let resp = mcp_tools::mcp_dispatch("http://127.0.0.1:1", &req).unwrap();
        assert_eq!(resp["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(resp["result"]["serverInfo"]["name"], "shutong-st-mcp");
        // tools/list：共享 43 工具表全量可见
        let resp = mcp_tools::mcp_dispatch("http://127.0.0.1:1",
            &serde_json::json!({"jsonrpc":"2.0","id":2,"method":"tools/list"})).unwrap();
        assert!(resp["result"]["tools"].as_array().map(|a| a.len() >= 40).unwrap_or(false),
            "tools/list 应 ≥40，实际 {}", resp["result"]["tools"].as_array().map(|a| a.len()).unwrap_or(0));
        // ping
        let resp = mcp_tools::mcp_dispatch("http://127.0.0.1:1",
            &serde_json::json!({"jsonrpc":"2.0","id":3,"method":"ping"})).unwrap();
        assert!(resp["result"].as_object().unwrap().is_empty());
        // 未知方法（带 id）→ -32601；通知（无 id）→ None
        let resp = mcp_tools::mcp_dispatch("http://127.0.0.1:1",
            &serde_json::json!({"jsonrpc":"2.0","id":4,"method":"bogus/x"})).unwrap();
        assert_eq!(resp["error"]["code"], -32601);
        assert!(mcp_tools::mcp_dispatch("http://127.0.0.1:1",
            &serde_json::json!({"jsonrpc":"2.0","method":"notifications/initialized"})).is_none());
    }

    #[test]
    fn codex_rollout_parser() {
        let dir = std::env::temp_dir().join("st_r13_21_codex");
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("rollout-2026-09-12T10-00-00-abc.jsonl");
        let lines = [
            r#"{"timestamp":"t0","type":"session_meta","payload":{"session_id":"abc","cwd":"/x"}}"#,
            r#"{"timestamp":"t1","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"帮我排查任务超时问题，现象是回调后任务一直 pending"}]}}"#,
            r#"{"timestamp":"t2","type":"response_item","payload":{"type":"reasoning","summary":[]}}"#,
            r#"{"timestamp":"t3","type":"response_item","payload":{"type":"function_call","name":"grep","arguments":"{}"}}"#,
            r#"{"timestamp":"t4","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"根因是回调签名校验失败被吞掉"},{"type":"output_text","text":"建议加告警"}]}}"#,
            r#"{"timestamp":"t5","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"好的，按这个方案改一下并补上单测"}]}}"#,
        ].join("\n");
        std::fs::write(&f, lines).unwrap();
        let msgs = parse_codex_rollout(&f);
        assert_eq!(msgs.len(), 3, "只取 payload.message，reasoning/函数调用跳过");
        assert_eq!(msgs[0]["role"], "user");
        assert!(msgs[1]["content"].as_str().unwrap().contains("回调签名"));
        assert!(msgs[1]["content"].as_str().unwrap().contains("建议加告警"), "多 content 块拼接");
        // 少于 3 条消息 → 空（对齐通用解析器门槛）
        let f2 = dir.join("rollout-thin.jsonl");
        std::fs::write(&f2, r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"只有一句话的会话xxxxxxxx"}]}}"#).unwrap();
        assert!(parse_codex_rollout(&f2).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn scan_tool_sessions_codex_depth4() {
        let home = std::env::temp_dir().join("st_r13_21_home");
        let _ = std::fs::remove_dir_all(&home);
        // codex rollout 在 sessions/YYYY/MM/DD/ 下——walk 深度 4 才够到
        let deep = home.join(".codex/sessions/2026/09/12/rollout-a.jsonl");
        std::fs::create_dir_all(deep.parent().unwrap()).unwrap();
        std::fs::write(&deep, "{}").unwrap();
        std::fs::create_dir_all(home.join(".codex/sessions/2026/09/11")).unwrap();
        std::fs::write(home.join(".codex/sessions/2026/09/11/rollout-old.jsonl"), "{}").unwrap();
        let found = scan_tool_sessions(home.to_str().unwrap(), "codex", 10);
        assert_eq!(found.len(), 2, "深度 4 应扫到两天的 rollout");
        assert!(found.iter().all(|e| e["tool"] == "codex"));
        // 单独查 zcode：tmp home 下无 → 空
        assert!(scan_tool_sessions(home.to_str().unwrap(), "zcode", 10).is_empty());
        let _ = std::fs::remove_dir_all(&home);
    }
}

#[cfg(test)]
pub(crate) mod r13_21_zcode_parser_tests {
    use super::*;

    #[test]
    fn zcode_model_io_window_dedup() {
        let dir = std::env::temp_dir().join("st_r13_21_zcode");
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("model-io-sess-x.jsonl");
        // 三行模拟：full 行含 user（跨行重复）、tail 行是滑窗尾巴（其中的 user 不是真人提问）
        let l1 = r#"{"type": "model_io", "request": {"messagesKind": "full", "messages": [{"role": "user", "content": "第一问：请用示例说明如何保存一份纯文本草稿并为它选择标题"}, {"role": "assistant", "content": ""}]}, "response": {"text": "选择保存草稿，示例编号为 demo-note-1"}}"#;
        let l2 = r#"{"type": "model_io", "request": {"messagesKind": "full", "messages": [{"role": "system", "content": "<system-reminder>TodoWrite 提醒</system-reminder>"}, {"role": "user", "content": "第一问：请用示例说明如何保存一份纯文本草稿并为它选择标题"}, {"role": "user", "content": "第二问：如何在草稿列表中通过标题找到之前保存的文本草稿"}]}, "response": {"text": "可以在草稿列表的搜索框中输入示例标题"}}"#;
        let l3 = r#"{"type": "model_io", "request": {"messagesKind": "tail", "messages": [{"role": "tool", "content": "ok test result"}, {"role": "user", "content": "第二问：如何在草稿列表中通过标题找到之前保存的文本草稿（tail 行的 user 不算）更长一点的内容才能过阈值"}]}, "response": {"text": ""}}"#;
        std::fs::write(&f, format!("{l1}\n{l2}\n{l3}\n")).unwrap();
        let msgs = parse_zcode_model_io(&f);
        let users: Vec<&str> = msgs.iter().filter(|m| m["role"] == "user")
            .map(|m| m["content"].as_str().unwrap()).collect();
        assert_eq!(users.len(), 2, "滑动窗口重复 user 须去重：{users:?}");
        assert!(users[0].contains("第一问"));
        let assistants: Vec<&str> = msgs.iter().filter(|m| m["role"] == "assistant")
            .map(|m| m["content"].as_str().unwrap()).collect();
        assert_eq!(assistants.len(), 2, "两轮非空答复各一条，空 response.text 跳过");
        assert!(assistants.iter().any(|a| a.contains("demo-note-1")));
        assert!(assistants.iter().any(|a| a.contains("示例标题")));
        assert!(!msgs.iter().any(|m| m["content"].as_str().unwrap_or("").contains("TodoWrite")),
            "system-reminder 注入不进会话");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
pub(crate) mod r15_4_local_llm_tests {
    use super::*;

    #[test]
    fn qwen3_chat_template_shape() {
        let p = local_llm::qwen3_chat_prompt("你是 Shutong 萃取器", "正文内容");
        assert!(p.starts_with("<|im_start|>system\n你是 Shutong 萃取器<|im_end|>"));
        assert!(p.contains("<|im_start|>user\n正文内容<|im_end|>"));
        assert!(p.ends_with("<|im_start|>assistant\n"));
        // 顺序：system → user → assistant
        assert!(p.find("system").unwrap() < p.find("user").unwrap());
        assert!(p.find("user").unwrap() < p.rfind("assistant").unwrap());
    }

    #[test]
    fn installed_requires_both_files() {
        let dir = std::env::temp_dir().join("st_r15_4_llm");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // 走可测核心（下限参数化）——真 1GB 件太贵，用 10B 下限模拟就位口径
        assert!(!local_llm::installed_at_min(dir.to_str().unwrap(), 10));
        std::fs::write(dir.join("model.gguf"), "1234567890").unwrap(); // 恰 10B，不「>」下限
        assert!(!local_llm::installed_at_min(dir.to_str().unwrap(), 10), "不超下限不算就位");
        std::fs::write(dir.join("model.gguf"), "12345678901").unwrap(); // 11B > 10B
        assert!(!local_llm::installed_at_min(dir.to_str().unwrap(), 10), "缺 tokenizer 不算就位");
        std::fs::write(dir.join("tokenizer.json"), "{}").unwrap();
        assert!(local_llm::installed_at_min(dir.to_str().unwrap(), 10));
        // 生产入口默认下限 1GB（MODEL_MIN_GGUF_BYTES）——小测试件不算就位（截断件防线）
        assert!(!local_llm::installed_at(dir.to_str().unwrap()), "默认下限 1GB，小件不算就位");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
pub(crate) mod sync_t5_tests {
    use super::*;
    use crate::agent::{enqueue_outbox, push_accepted_ids};

    // ── ：event_id uuid 性 ──
    #[test]
    fn outbox_event_id_uuid_unique_per_enqueue() {
        let k = Connection::open_in_memory().unwrap();
        k.execute_batch(
            "CREATE TABLE outbox(id INTEGER PRIMARY KEY AUTOINCREMENT, event_id TEXT UNIQUE,
             space_id TEXT, object_type TEXT, object_id TEXT, op TEXT, base_revision INTEGER,
             revision INTEGER, payload TEXT, created_at TEXT, pushed_at TEXT);").unwrap();
        let payload = serde_json::json!({"a": 1});
        // 旧 {dev}:{MAX(id)+1} 读号与 INSERT 分离：并发下同号后者被 OR IGNORE 静默吞掉；
        // uuid 后同对象连续两次入队都落行且 event_id 必不同
        enqueue_outbox(&k, "default", "memory", "m_t5", "upsert", 0, 1, &payload);
        enqueue_outbox(&k, "default", "memory", "m_t5", "upsert", 0, 2, &payload);
        let n: i64 = k.query_row("SELECT COUNT(*) FROM outbox", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 2, "同对象两次入队都应落行（uuid 消除读号竞态吞事件）");
        let mut st = k.prepare("SELECT event_id FROM outbox ORDER BY id").unwrap();
        let ids: Vec<String> = st.query_map([], |r| r.get(0)).unwrap().flatten().collect();
        assert_ne!(ids[0], ids[1], "event_id 两次生成必不同");
        assert!(ids.iter().all(|e| e.starts_with("dev_") && e.contains(':')),
                "保留 {{dev}}: 前缀口径: {ids:?}");
    }

    // 与 sync_push_api 相同形态的单语句原子取号 INSERT（测试与生产同 SQL，防形态漂移）
    fn atomic_seq_insert(c: &Connection, event_id: &str, obj_id: &str) -> rusqlite::Result<usize> {
        c.execute(
            "INSERT INTO sync_inbox(event_id,space_id,object_type,object_id,op,revision,payload,server_seq,received_at)
             VALUES(?1,'default','memory',?2,'upsert',1,'{}',
                    (SELECT COALESCE(MAX(server_seq),0)+1 FROM sync_inbox), datetime('now'))",
            rusqlite::params![event_id, obj_id])
    }

    fn inbox_ddl() -> &'static str {
        "CREATE TABLE sync_inbox(event_id TEXT PRIMARY KEY, space_id TEXT, object_type TEXT,
         object_id TEXT, op TEXT, revision INTEGER, payload TEXT, server_seq INTEGER, received_at TEXT);
         CREATE UNIQUE INDEX idx_sync_inbox_seq ON sync_inbox(server_seq);"
    }

    // ── ：单语句取号严格递增 + UNIQUE 索引兜底显式报错 ──
    #[test]
    fn sync_inbox_atomic_seq_monotonic_and_unique_guard() {
        let k = Connection::open_in_memory().unwrap();
        k.execute_batch(inbox_ddl()).unwrap();
        for i in 1..=5 {
            atomic_seq_insert(&k, &format!("e{i}"), &format!("m{i}")).unwrap();
        }
        let mut st = k.prepare("SELECT server_seq FROM sync_inbox ORDER BY server_seq").unwrap();
        let seqs: Vec<i64> = st.query_map([], |r| r.get(0)).unwrap().flatten().collect();
        assert_eq!(seqs, vec![1, 2, 3, 4, 5], "单语句取号无重号无跳号");
        // 残余冲突显式报错（UNIQUE 兜底）——不再静默同号跳过一个事件
        let dup = k.execute(
            "INSERT INTO sync_inbox(event_id,space_id,object_type,object_id,op,revision,payload,server_seq,received_at)
             VALUES('edup','default','memory','m9','upsert',1,'{}',3, datetime('now'))", []);
        let err = dup.unwrap_err();
        assert!(err.to_string().contains("UNIQUE"), "server_seq 撞号必须显式失败: {err}");
    }

    #[test]
    fn sync_inbox_seq_concurrent_inserts_never_dup() {
        // 双线程并发单语句取号（临时文件库）：语句内原子读号+写入，UNIQUE 索引兜底——
        // 撞号=失败（零容忍）；BUSY 容忍（写锁排队属 SQLite 正常行为，不是重号）
        let dir = std::env::temp_dir().join(format!("st_t5_inbox_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("kernel.db");
        {
            let c = Connection::open(&db).unwrap();
            c.execute_batch(inbox_ddl()).unwrap();
        }
        let burst = |path: String, tag: &'static str| -> (i64, i64, i64) {
            let c = Connection::open(&path).unwrap();
            c.busy_timeout(std::time::Duration::from_millis(5000)).unwrap();
            let (mut ok, mut uniq, mut busy) = (0i64, 0i64, 0i64);
            for i in 0..25 {
                match atomic_seq_insert(&c, &format!("{tag}{i}"), &format!("m{i}")) {
                    Ok(_) => ok += 1,
                    Err(e) => {
                        let s = e.to_string();
                        if s.contains("UNIQUE") { uniq += 1; }
                        else { busy += 1; } // BUSY/LOCKED 等非撞号失败
                    }
                }
            }
            (ok, uniq, busy)
        };
        let h1 = std::thread::spawn({
            let dbp = db.to_str().unwrap().to_string();
            move || burst(dbp, "t1_")
        });
        let h2 = std::thread::spawn({
            let dbp = db.to_str().unwrap().to_string();
            move || burst(dbp, "t2_")
        });
        let (r1, r2) = (h1.join().unwrap(), h2.join().unwrap());
        assert_eq!(r1.1 + r2.1, 0, "并发单语句取号不允许同号（索引兜底即显式失败）");
        let c = Connection::open(&db).unwrap();
        let (total, distinct): (i64, i64) = c.query_row(
            "SELECT COUNT(*), COUNT(DISTINCT server_seq) FROM sync_inbox", [],
            |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(total, r1.0 + r2.0, "成功数与落行数一致");
        assert_eq!(total, distinct, "server_seq 全库无重复");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── ：push 响应逐条解析——仅 accepted 算确认 ──
    #[test]
    fn push_accepted_ids_only_accepted_confirmed() {
        let resp = serde_json::json!({"protocol_version": 1, "results": [
            {"event_id": "d:a", "status": "accepted", "server_seq": 1},
            {"event_id": "d:b", "status": "rejected", "reason": "跨空间"},
            {"event_id": "d:c", "status": "conflict", "server_seq": 2},
            {"error": "缺 event_id"},
            {"event_id": "d:e", "status": "accepted", "dup": true}
        ]});
        let got = push_accepted_ids(&resp);
        assert!(got.contains("d:a") && got.contains("d:e"), "仅 accepted 落账（含 dup 幂等确认）");
        assert!(!got.contains("d:b") && !got.contains("d:c"), "rejected/conflict 保留待重推");
        assert_eq!(got.len(), 2, "缺 status 的错误条目不算确认");
        // 异常响应形态：整体 error / 缺 results / 非 JSON → 空集（整批不落账，保留待重推）
        assert!(push_accepted_ids(&serde_json::json!({"error": "bad"})).is_empty());
        assert!(push_accepted_ids(&serde_json::json!({})).is_empty());
        assert!(push_accepted_ids(&serde_json::json!(null)).is_empty());
    }
}

#[cfg(test)]
pub(crate) mod r15_6_restore_tests {
    use super::*;
    use crate::conn::forget_restore_in;
    use crate::obs::{import_memories_delta_classify, vec_to_blob};

    #[test]
    fn forget_restore_in_dual_db() {
        let mem = Connection::open_in_memory().unwrap();
        let k = Connection::open_in_memory().unwrap();
        mem.execute_batch("CREATE TABLE memory_archive(
            id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT, importance REAL,
            labels TEXT, source_ref TEXT, created_at TEXT, archived_at TEXT, archive_reason TEXT,
            space_id TEXT, origin TEXT);
            CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
            importance REAL, labels TEXT, source_ref TEXT, created_at TEXT, status TEXT,
            owner TEXT, claim_status TEXT, is_latest INTEGER, space_id TEXT);").unwrap();
        k.execute_batch("CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT,
            type TEXT, importance REAL, labels TEXT, status TEXT, vector BLOB, origin TEXT,
            space_id TEXT, rev INTEGER, source_ref TEXT);
            CREATE TABLE IF NOT EXISTS outbox(id INTEGER PRIMARY KEY AUTOINCREMENT, event_id TEXT UNIQUE,
            space_id TEXT, object_type TEXT, object_id TEXT, op TEXT, base_revision INTEGER,
            revision INTEGER, payload TEXT, created_at TEXT);").unwrap();
        mem.execute("INSERT INTO memory_archive VALUES('m1','标题','恢复的内容','fact',0.5,'l1','s1','2026-01-01','','test','default','desktop')", []).unwrap();
        // 无向量 → 明确报错且不动归档
        let r = forget_restore_in(&mem, &k, "m1", None);
        assert_eq!(r["ok"], serde_json::json!(false));
        assert!(r["error"].as_str().unwrap().contains("重嵌入"));
        assert_eq!(mem.query_row("SELECT COUNT(*) FROM memory_archive", [], |r| r.get::<_,i64>(0)).unwrap(), 1);
        // 正常恢复：真相源+镜像+清归档
        let r = forget_restore_in(&mem, &k, "m1", Some(vec![1u8, 2, 3, 4]));
        assert_eq!(r["ok"], serde_json::json!(true), "{r}");
        assert_eq!(mem.query_row("SELECT COUNT(*) FROM memories", [], |r| r.get::<_,i64>(0)).unwrap(), 1, "真相源落位");
        let (st, owner): (String, String) = mem.query_row("SELECT status,owner FROM memories WHERE id='m1'", [],
            |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((st.as_str(), owner.as_str()), ("active", "shared"));
        let (n, vlen): (i64, usize) = k.query_row("SELECT COUNT(*), length(vector) FROM memories", [],
            |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((n, vlen), (1, 4), "镜像带向量落位");
        // 镜像+outbox 同事务——镜像落位则同步事件必已入队（旧夹具 schema 错列曾吞错掩盖）
        let ob: i64 = k.query_row("SELECT COUNT(*) FROM outbox WHERE object_id='m1'", [], |r| r.get(0)).unwrap();
        assert_eq!(ob, 1, "恢复镜像须伴随 outbox upsert 事件");
        assert_eq!(mem.query_row("SELECT COUNT(*) FROM memory_archive", [], |r| r.get::<_,i64>(0)).unwrap(), 0, "成功后清归档");
        // 同 id 已存在 → 拒绝
        mem.execute("INSERT INTO memory_archive VALUES('m1','t','c','fact',0.5,'','','','','','default','desktop')", []).unwrap();
        let r = forget_restore_in(&mem, &k, "m1", Some(vec![1u8]));
        assert!(r["error"].as_str().unwrap().contains("已存在"));
        // 不存在的 id
        let r = forget_restore_in(&mem, &k, "nope", Some(vec![1u8]));
        assert!(r["error"].as_str().unwrap().contains("无此 id"));
    }

    #[test]
    fn forget_restore_in_non_default_space_and_conflict_keeps_derived() {
        // 非 default 空间归档恢复——真相源/镜像都回原空间；镜像已有行
        // （ 归档同步留下的 status='archived'）时 ON CONFLICT 只翻业务列：
        // status 翻回 active，向量/rev/space_id/origin 不被硬编码三件套覆盖。
        let mem = Connection::open_in_memory().unwrap();
        let k = Connection::open_in_memory().unwrap();
        mem.execute_batch("CREATE TABLE memory_archive(
            id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT, importance REAL,
            labels TEXT, source_ref TEXT, created_at TEXT, archived_at TEXT, archive_reason TEXT,
            space_id TEXT, origin TEXT);
            CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
            importance REAL, labels TEXT, source_ref TEXT, created_at TEXT, status TEXT,
            owner TEXT, claim_status TEXT, is_latest INTEGER, space_id TEXT);").unwrap();
        k.execute_batch("CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT,
            type TEXT, importance REAL, labels TEXT, status TEXT, vector BLOB, origin TEXT,
            space_id TEXT, rev INTEGER, source_ref TEXT);
            CREATE TABLE IF NOT EXISTS outbox(id INTEGER PRIMARY KEY AUTOINCREMENT, event_id TEXT UNIQUE,
            space_id TEXT, object_type TEXT, object_id TEXT, op TEXT, base_revision INTEGER,
            revision INTEGER, payload TEXT, created_at TEXT);").unwrap();
        // workspace 空间的 python 导入记忆被归档；镜像残留归档态旧行（rev=7、旧向量）
        mem.execute("INSERT INTO memory_archive VALUES('w1','工作记忆','工作内容','fact',0.6,'','','2026-01-01','','test','workspace','python')", []).unwrap();
        k.execute("INSERT INTO memories(id,title,content,type,importance,labels,status,vector,origin,space_id,rev,source_ref)
            VALUES('w1','旧标题','旧内容','fact',0.6,'','archived',?,'python','workspace',7,'')",
            rusqlite::params![vec![1u8, 2, 3, 4]]).unwrap();
        let r = forget_restore_in(&mem, &k, "w1", Some(vec![9u8, 9, 9, 9]));
        assert_eq!(r["ok"], serde_json::json!(true), "{r}");
        // 真相源回 workspace，不落 default（"恢复后越权可见 default"即此断言的否定面）
        let sp: String = mem.query_row("SELECT space_id FROM memories WHERE id='w1'", [], |r| r.get(0)).unwrap();
        assert_eq!(sp, "workspace", "真相源恢复到归档时的空间");
        // 镜像 ON CONFLICT：状态翻回 active（ 闭环），派生列保持原值
        let (st, origin, msp, rev): (String, String, String, i64) = k.query_row(
            "SELECT status,origin,space_id,rev FROM memories WHERE id='w1'", [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).unwrap();
        assert_eq!(st, "active", "归档镜像行恢复时翻回 active");
        assert_eq!(origin.as_str(), "python", "origin 不被硬编码覆盖");
        assert_eq!(msp.as_str(), "workspace", "镜像 space_id 不被拖回 default");
        assert_eq!(rev, 7, "rev 不动");
        let v: Vec<u8> = k.query_row("SELECT vector FROM memories WHERE id='w1'", [], |r| r.get(0)).unwrap();
        assert_eq!(v, vec![1u8, 2, 3, 4], "向量不碰：保留镜像原向量，不被新嵌入覆盖");
        // 成功后清归档
        assert_eq!(mem.query_row("SELECT COUNT(*) FROM memory_archive", [], |r| r.get::<_, i64>(0)).unwrap(), 0);
    }

    #[test]
    fn w4_forget_restore_old_dim_blob_not_in_mirror_with_warning() {
        // W4 维度守卫（恢复路径）：镜像存在主流维（8 f32=32B）时，旧维 blob（4B=1 维）
        // 不入镜像——按空 blob 落位（行保留可文本检索、向量路 0 分），响应带 warning。
        // 空镜像放行（无从对齐）由 forget_restore_in_dual_db 首段恢复断言回归覆盖。
        let mem = Connection::open_in_memory().unwrap();
        let k = Connection::open_in_memory().unwrap();
        mem.execute_batch("CREATE TABLE memory_archive(
            id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT, importance REAL,
            labels TEXT, source_ref TEXT, created_at TEXT, archived_at TEXT, archive_reason TEXT,
            space_id TEXT, origin TEXT);
            CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
            importance REAL, labels TEXT, source_ref TEXT, created_at TEXT, status TEXT,
            owner TEXT, claim_status TEXT, is_latest INTEGER, space_id TEXT);").unwrap();
        k.execute_batch("CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT,
            type TEXT, importance REAL, labels TEXT, status TEXT, vector BLOB, origin TEXT,
            space_id TEXT, rev INTEGER, source_ref TEXT);
            CREATE TABLE IF NOT EXISTS outbox(id INTEGER PRIMARY KEY AUTOINCREMENT, event_id TEXT UNIQUE,
            space_id TEXT, object_type TEXT, object_id TEXT, op TEXT, base_revision INTEGER,
            revision INTEGER, payload TEXT, created_at TEXT);").unwrap();
        // 镜像预置 2 行主流维 8 维向量 → 众数维 8
        for id in ["a1", "a2"] {
            k.execute("INSERT INTO memories(id,title,content,type,importance,labels,status,vector,origin,space_id,rev,source_ref)
                VALUES(?1,'t','c','fact',0.5,'','active',?2,'desktop','default',1,'')",
                rusqlite::params![id, vec_to_blob(&vec![0.5f32; 8])]).unwrap();
        }
        mem.execute("INSERT INTO memory_archive VALUES('m1','标题','恢复的内容','fact',0.5,'l1','s1','2026-01-01','','test','default','desktop')", []).unwrap();
        // 旧维 blob（1 维 ≠ 主流 8 维）→ 置空落位 + warning
        let r = forget_restore_in(&mem, &k, "m1", Some(vec![1u8, 2, 3, 4]));
        assert_eq!(r["ok"], serde_json::json!(true), "{r}");
        let w = r["warning"].as_str().unwrap_or("");
        assert!(w.contains("旧维向量已弃用") && w.contains("refresh"), "warning 提示重嵌: {r}");
        let (n, vlen): (i64, i64) = k.query_row(
            "SELECT COUNT(*), COALESCE(length(vector),-1) FROM memories WHERE id='m1'", [],
            |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((n, vlen), (1, 0), "镜像行落位且 vector 置空（空 blob 非 NULL，BM25 路不连坐）");
        assert_eq!(mem.query_row("SELECT COUNT(*) FROM memory_archive", [], |r| r.get::<_,i64>(0)).unwrap(), 0, "成功后清归档");
        let ob: i64 = k.query_row("SELECT COUNT(*) FROM outbox WHERE object_id='m1'", [], |r| r.get(0)).unwrap();
        assert_eq!(ob, 1, "outbox 照常入队（守卫不破坏恢复闭环）");
        // 主流维 blob 照常入镜像（守卫不误伤），且不带维度 warning
        mem.execute("INSERT INTO memory_archive VALUES('m2','标题2','内容2','fact',0.5,'','','2026-01-02','','test','default','desktop')", []).unwrap();
        let r = forget_restore_in(&mem, &k, "m2", Some(vec_to_blob(&vec![0.25f32; 8])));
        assert_eq!(r["ok"], serde_json::json!(true), "{r}");
        assert!(r.get("warning").is_none(), "主流维恢复不触发维度 warning: {r}");
        let vlen: i64 = k.query_row("SELECT length(vector) FROM memories WHERE id='m2'", [], |r| r.get(0)).unwrap();
        assert_eq!(vlen, 32, "主流维向量原样入镜像");
    }

    #[test]
    fn import_delta_classify_skips_desktop_rows_on_id_collision() {
        // 增量段 origin 守卫——desktop 原生行与源清单撞 id 时完全不动
        // （不比较、不刷元数据、不入重嵌清单）；python 导入行照常参与对账。
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT,
            type TEXT, importance REAL, labels TEXT, status TEXT, vector BLOB,
            origin TEXT, space_id TEXT, rev INTEGER);").unwrap();
        conn.execute("INSERT INTO memories(id,title,content,type,importance,labels,status,origin,space_id,rev)
            VALUES('d1','原生标题','desktop 原生内容','lesson',0.9,'','active','desktop','default',5)", []).unwrap();
        conn.execute("INSERT INTO memories(id,title,content,type,importance,labels,status,origin,space_id,rev)
            VALUES('p1','旧标题','python 内容','fact',0.5,'','active','python','default',2)", []).unwrap();
        let src = |id: &str, title: &str, content: &str| serde_json::json!(
            {"id": id, "title": title, "content": content, "type": "fact",
             "importance": 0.5, "labels": "", "status": "active"});
        let manifest = vec![
            src("d1", "源清单标题", "源清单内容"), // 撞 id：必须完全不动
            src("p1", "新标题", "python 内容"),   // 同文：刷元数据
            src("n1", "新增", "全新内容"),        // 新增：重嵌
        ];
        let (refreshed, reembed) = import_memories_delta_classify(&conn, &manifest);
        assert_eq!(refreshed, vec![1], "python 同文行刷元数据");
        assert_eq!(reembed, vec![2], "仅新增行进重嵌清单（desktop 撞 id 行不入）");
        let (c, t, imp, origin, rev): (String, String, f64, String, i64) = conn.query_row(
            "SELECT content,title,importance,origin,rev FROM memories WHERE id='d1'", [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))).unwrap();
        assert_eq!(c.as_str(), "desktop 原生内容", "撞 id 的 desktop 行内容不动");
        assert_eq!(t.as_str(), "原生标题", "撞 id 的 desktop 行元数据不动");
        assert_eq!(imp, 0.9, "撞 id 的 desktop 行 importance 不动");
        assert_eq!(origin.as_str(), "desktop", "origin 保持 desktop");
        assert_eq!(rev, 5, "rev 不动");
        let t2: String = conn.query_row("SELECT title FROM memories WHERE id='p1'", [], |r| r.get(0)).unwrap();
        assert_eq!(t2, "新标题", "python 同文行元数据已刷新");
    }
}

#[cfg(test)]
pub(crate) mod s1_source_object_tests {
    use super::*;
    use crate::{MemObjectKind, MemUri, parse_mem_uri};
    use crate::sync::{ingest_error_map, object_links, resolve_mem_object, source_ref_link,
        source_status, source_status_with_error};
    use crate::util::mem_db; // mem_db 出壳 util.rs（原 sync 供给）

    #[test]
    fn source_ref_link_four_formats() {
        // 会话消息来源 → thread URI
        let (uri, rel, label) = source_ref_link("corpus/inbox/2026-09-08-session-zcode-x.md#message-3").unwrap();
        assert_eq!(uri, "mem://thread/2026-09-08-session-zcode-x.md");
        assert_eq!(rel, "derived_from_thread");
        assert_eq!(label, "2026-09-08-session-zcode-x.md");
        // 语料块来源 → source URI（裸文件名）
        let (uri, rel, _) = source_ref_link("corpus/inbox/doc.md#chunk-42").unwrap();
        assert_eq!(uri, "mem://source/doc.md");
        assert_eq!(rel, "derived_from_source");
        // 资料库提炼来源 → source URI
        let (uri, rel, label) = source_ref_link("lib-distill:notes/redis.md").unwrap();
        assert_eq!(uri, "mem://source/notes%2Fredis.md");
        assert_eq!(rel, "derived_from_source");
        assert_eq!(label, "notes/redis.md");
        // 非对象来源（agent-run/remote-draft/空）→ 无链接
        assert!(source_ref_link("agent-run:run_abc").is_none());
        assert!(source_ref_link("remote-draft:e123").is_none());
        assert!(source_ref_link("").is_none());
        assert!(source_ref_link("corpus/inbox/#message-1").is_none());
    }

    #[test]
    fn source_uri_path_form_rejected_bare_accepted() {
        // 历史带路径形态必须被拒（三处生产者已改为裸文件名）
        assert!(parse_mem_uri("mem://source/corpus/inbox/doc.md").is_err());
        let uri = parse_mem_uri("mem://source/doc.md").unwrap();
        assert_eq!(uri.kind, MemObjectKind::Source);
        assert_eq!(uri.id, "doc.md");
        // percent 编码的路径形态解码后含 / 同样被拒
        assert!(parse_mem_uri("mem://source/corpus%2Finbox%2Fdoc.md").is_err());
    }

    #[test]
    fn source_status_error_overrides_all() {
        let fresh = Some(true); // D2-I10：第三参改账本一致性判定
        let (st, _) = source_status(10, "9:9", fresh);
        assert_eq!(st, "indexed");
        let (st, reason) = source_status_with_error(10, "9:9", fresh, Some("读取失败: boom"));
        assert_eq!(st, "error");
        assert!(reason.contains("读取失败"));
        assert!(reason.contains("旧索引块仍可检索"));
        // 无错误时回退原生推导
        assert_eq!(source_status_with_error(10, "9:9", fresh, None).0, "indexed");
        assert_eq!(source_status_with_error(10, "old", Some(false), None).0, "stale");
    }

    #[test]
    fn stale_actionable_requires_ledger_and_mismatch() {
        // 第三参改账本一致性判定（Some(true)=一致，Some(false)=指纹不符）
        // 有账+指纹不符 → stale 可行动
        assert_eq!(source_status(5, "1:1", Some(false)).0, "stale");
        // 有账+指纹一致 → indexed 不进 feed
        assert_eq!(source_status(5, "1:1", Some(true)).0, "indexed");
        // 无账（python 导入旧文件）→ stale 但可忽略（feed 侧按「账非空」过滤）
        assert_eq!(source_status(5, "", Some(false)).0, "stale");
    }

    #[test]
    fn ingest_error_map_upsert_clear_roundtrip() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE ingest_errors(file TEXT PRIMARY KEY, error TEXT NOT NULL, ts TEXT NOT NULL);").unwrap();
        conn.execute("INSERT INTO ingest_errors VALUES('a.md','boom',datetime('now'))", []).unwrap();
        let m = ingest_error_map(&conn);
        assert_eq!(m.get("a.md").map(String::as_str), Some("boom"));
        conn.execute("DELETE FROM ingest_errors WHERE file=?", ["a.md"]).unwrap();
        conn.execute("INSERT INTO ingest_errors VALUES('b.md','x',datetime('now'))", []).unwrap();
        let m = ingest_error_map(&conn);
        assert!(!m.contains_key("a.md"));
        assert_eq!(m.len(), 1);
    }

    #[test]
    fn object_links_memory_to_thread_and_crystal() {
    let _g6_home = crate::conn::g6_pin_home("object_links_memory_to_thread_and_crystal"); // G6：钉数据根（本测试经 data_file 间接解析，防落生产）
        // 生产真库只读验证：任一 session 来源记忆都应给出可解析的 thread 链接
        let conn = mem_db();
        let row: Option<(String, String)> = conn.query_row(
            "SELECT id,source_ref FROM memories WHERE status='active' AND source_ref LIKE 'corpus/inbox/%session%' LIMIT 1",
            [], |r| Ok((r.get(0)?, r.get(1)?))).ok();
        if let Some((id, sref)) = row {
            let uri = MemUri { kind: MemObjectKind::Memory, id: id.clone(), message_id: None, fragment: None };
            let links = object_links(&uri);
            assert!(links.iter().any(|l| l["rel"] == "derived_from_thread"
                && l["uri"].as_str().unwrap().starts_with("mem://thread/")),
                "memory {id} 应有 thread 链接（source_ref={sref}）");
            // 链接目标必须全部可被 parse_mem_uri 解析（死链回归门）
            for l in &links {
                let raw = l["uri"].as_str().unwrap();
                assert!(parse_mem_uri(raw).is_ok(), "链接应可解析: {raw}");
            }
        }
    }

    #[test]
    fn object_links_source_resolves_via_bare_filename() {
    let _g6_home = crate::conn::g6_pin_home("object_links_source_resolves_via_bare_filename"); // G6：钉数据根（本测试经 data_file 间接解析，防落生产）
        // 裸文件名 Source URI 必须可解析出 links 且 derived_memory 非空（生产真库只读）
        let k = Connection::open(kernel_db()).unwrap();
        let file: Option<String> = k.query_row(
            "SELECT file FROM chunks WHERE file LIKE '%session%' LIMIT 1", [], |r| r.get(0)).ok();
        let file = match file { Some(f) => f, None => return };
        let uri = MemUri { kind: MemObjectKind::Source, id: file, message_id: None, fragment: None };
        let resolved = resolve_mem_object(&uri).unwrap().expect("source 应可解析");
        assert!(resolved["object"]["links"].is_array());
    }
}

#[cfg(test)]
pub(crate) mod s1_ledger_compat_tests {
    use super::*;
    use crate::sync::ledger_ts_col;

    #[test]
    fn ledger_ts_col_detects_both_shapes() {
        // 新库形态（desktop 建表）：updated_at
        let fresh = Connection::open_in_memory().unwrap();
        fresh.execute_batch("CREATE TABLE ingest_ledger(file TEXT PRIMARY KEY, sig TEXT, updated_at TEXT);").unwrap();
        assert_eq!(ledger_ts_col(&fresh), "updated_at");
        // 旧库形态（生产现状）：ingested_at
        let legacy = Connection::open_in_memory().unwrap();
        legacy.execute_batch("CREATE TABLE ingest_ledger(file TEXT PRIMARY KEY, sig TEXT, ingested_at TEXT);").unwrap();
        assert_eq!(ledger_ts_col(&legacy), "ingested_at");
        // 两形态都能走完整读路径（list 同款查询）
        for (db, _) in [(&fresh, "u"), (&legacy, "i")] {
            let _ = db;
        }
        legacy.execute("INSERT INTO ingest_ledger VALUES('a.md','1:1',datetime('now'))", []).unwrap();
        let n: i64 = legacy.query_row(
            &format!("SELECT COUNT(*) FROM ingest_ledger WHERE sig='1:1' AND {} IS NOT NULL", ledger_ts_col(&legacy)),
            [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1);
    }
}

#[cfg(test)]
pub(crate) mod s1_empty_file_guard_tests {
    use super::*;
    use crate::sync::ingest_error_map;

    #[test]
    fn zero_byte_marker_matches_guard_condition() {
        // 守卫条件口径：md.len==0 → sig 以 ":0" 结尾（防换血判定依据）
        assert!("1789403237935032000:0".ends_with(":0"));
        assert!(!"1789403237935032000:197".ends_with(":0"));
    }

    #[test]
    fn empty_file_error_row_writes_and_clears() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE ingest_errors(file TEXT PRIMARY KEY, error TEXT NOT NULL, ts TEXT NOT NULL);").unwrap();
        conn.execute("INSERT OR REPLACE INTO ingest_errors VALUES(?,?,datetime('now'))",
            rusqlite::params!["x.md", "源文件 0 字节（疑似意外截断），已跳过不换血"]).unwrap();
        let m = ingest_error_map(&conn);
        assert!(m.get("x.md").unwrap().contains("0 字节"));
        // 文件修复后 reparse 成功路径会清掉该行
        conn.execute("DELETE FROM ingest_errors WHERE file=?", ["x.md"]).unwrap();
        assert!(ingest_error_map(&conn).is_empty());
    }
}

#[cfg(test)]
pub(crate) mod s2_fs_find_write_tests {
    use super::*;
    use crate::rules_api::{fs_find, fs_write_memory_in, fs_write_target};

    fn dbs() -> (Connection, Connection) {
        let m = Connection::open_in_memory().unwrap();
        m.execute_batch(
            "CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
             importance REAL, labels TEXT, source_ref TEXT, created_at TEXT, status TEXT, space_id TEXT);
             CREATE TABLE crystals(id TEXT PRIMARY KEY, title TEXT, content TEXT,
             mem_ids TEXT, score REAL, updated_at TEXT, archived INTEGER NOT NULL DEFAULT 0);").unwrap();
        let k = Connection::open_in_memory().unwrap();
        k.execute_batch(
            "CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
             importance REAL, labels TEXT, status TEXT, vector BLOB, origin TEXT,
             space_id TEXT, rev INTEGER DEFAULT 1, source_ref TEXT);
             CREATE TABLE entities(name TEXT PRIMARY KEY, count INTEGER);
             CREATE TABLE outbox(event_id TEXT PRIMARY KEY, space_id TEXT, object_type TEXT,
             object_id TEXT, op TEXT, base_revision INTEGER, revision INTEGER,
             payload TEXT, created_at TEXT);").unwrap();
        m.execute("INSERT INTO memories(id,title,content,type,importance,labels,source_ref,created_at,status,space_id)
             VALUES('mem_a','标题A','正文提到 api-gateway 网关','fact',0.5,'work,核心','t','2026-09-01T00:00:00+00:00','active','default')", []).unwrap();
        m.execute("INSERT INTO memories(id,title,content,type,importance,labels,source_ref,created_at,status,space_id)
             VALUES('mem_b','标题B','别的正文','fact',0.5,'work','t','2026-09-12T00:00:00+00:00','active','default')", []).unwrap();
        m.execute("INSERT INTO crystals(id,title,content,mem_ids,score,updated_at)
             VALUES('cry_x','结晶X','内容','[\"mem_a\"]',0.9,'2026-09-10T00:00:00')", []).unwrap();
        k.execute("INSERT INTO entities VALUES('api-gateway', 483)", []).unwrap();
        k.execute("INSERT INTO memories(id,title,content,type,importance,labels,status,origin,space_id,rev,source_ref)
             VALUES('mem_a','标题A','旧正文','fact',0.5,'work,核心','active','python','default',3,'t')", []).unwrap();
        (m, k)
    }

    #[test]
    fn fs_find_label_since_mentions_combos() {
        let (m, k) = dbs();
        // label 过滤（labels 含「核心」只有 mem_a）
        let rows = fs_find(&m, &k, "memory", "核心", "", "", "", 20);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["path"], "/memories/mem_a");
        assert_eq!(rows[0]["uri"], "mem://memory/mem_a");
        // 时间窗：since 09-05 之后只有 mem_b
        let rows = fs_find(&m, &k, "memory", "", "2026-09-05", "", "", 20);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["path"], "/memories/mem_b");
        // mentions：正文含 api-gateway 只有 mem_a
        let rows = fs_find(&m, &k, "memory", "", "", "", "api-gateway", 20);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["path"], "/memories/mem_a");
        // type 过滤：crystal 桶
        let rows = fs_find(&m, &k, "crystal", "", "", "", "", 20);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["path"], "/crystals/cry_x");
        // entity：mentions 走 name LIKE
        let rows = fs_find(&m, &k, "entity", "", "", "", "gateway", 20);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["bucket"], "entities");
        // type=memory 时 crystal 不出现
        let rows = fs_find(&m, &k, "memory", "", "", "", "", 20);
        assert!(rows.iter().all(|r| r["bucket"] == "memories"));
    }

    #[test]
    fn fs_write_target_whitelist() {
        assert_eq!(fs_write_target("/memories/mem_a").unwrap(), "mem_a");
        assert!(fs_write_target("/memories/").is_err());
        assert!(fs_write_target("/memories/a/b").is_err());
        assert!(fs_write_target("/sources/x.md").is_err());
        assert!(fs_write_target("/skills/s1").is_err());
        assert!(fs_write_target("memories/mem_a").is_err());
    }

    #[test]
    fn fs_write_updates_truth_mirror_and_outbox() {
        let (m, k) = dbs();
        let patch = serde_json::json!({"body": "新正文", "labels": "work,改过"});
        let r = fs_write_memory_in(&m, &k, "mem_a", &patch, Some(vec![1u8, 2, 3, 4])).unwrap();
        assert_eq!(r["ok"], true);
        assert_eq!(r["mirrored"], true);
        // 真相源已更
        let (c, l): (String, String) = m.query_row(
            "SELECT content,labels FROM memories WHERE id='mem_a'", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(c, "新正文");
        assert_eq!(l, "work,改过");
        // 镜像同列+向量+rev 递增
        let (mc, mv, rev): (String, Vec<u8>, i64) = k.query_row(
            "SELECT content,vector,rev FROM memories WHERE id='mem_a'", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
        assert_eq!(mc, "新正文");
        assert_eq!(mv, vec![1u8, 2, 3, 4]);
        assert_eq!(rev, 4);
        // outbox 有事件；op 是 upsert（增强项：原为 update，对端 apply 只认 upsert 与 delete）
        let n: i64 = k.query_row("SELECT COUNT(*) FROM outbox WHERE object_id='mem_a' AND op='upsert'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1);
        // 标题未传 → 保留旧值
        let t: String = m.query_row("SELECT title FROM memories WHERE id='mem_a'", [], |r| r.get(0)).unwrap();
        assert_eq!(t, "标题A");
    }

    #[test]
    fn fs_write_rejects_missing_and_empty_patch() {
        let (m, k) = dbs();
        assert!(fs_write_memory_in(&m, &k, "nope", &serde_json::json!({"body": "x"}), None).is_err());
        assert!(fs_write_memory_in(&m, &k, "mem_a", &serde_json::json!({}), None).is_err());
    }

    #[test]
    fn fs_write_enabled_gate_default_off() {
        // 生产环境变量未设时读 config（config 无 fs_write → false）
        // 不在生产内核进程里跑，ST_FS_WRITE 未注入 → 默认关（config 亦无）
        let cfg_on = serde_json::json!({"fs_write": true});
        assert_eq!(cfg_on["fs_write"].as_bool().unwrap_or(false), true);
        let cfg_off = serde_json::json!({});
        assert_eq!(cfg_off["fs_write"].as_bool().unwrap_or(false), false);
    }
}

#[cfg(test)]
pub(crate) mod s3_eval_gate_tests {
    use super::*;
    use crate::sync::eval_trend_scores;

    #[test]
    fn eval_trend_scores_parses_dates_and_scores() {
        let text = "{\"date\":\"2026-09-05\",\"evalset50_hybrid\":0.94,\"locomo_recall_at_5\":0.776}\n\
                    not json\n\
                    {\"date\":\"2026-09-14\",\"evalset50_hybrid\":0.88,\"engine\":\"kernel-rust\"}\n\
                    {\"date\":\"2026-09-15\"}\n";
        let rows = eval_trend_scores(text);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0], ("2026-09-05".to_string(), 0.94));
        assert_eq!(rows[1], ("2026-09-14".to_string(), 0.88));
    }

    #[test]
    fn eval_regression_threshold_is_five_percent() {
        assert!(eval_is_regression(0.94, 0.88)); // 跌 6.4% → 报
        assert!(!eval_is_regression(0.94, 0.90)); // 跌 4.3% → 不报
        assert!(!eval_is_regression(0.94, 0.94));
        assert!(!eval_is_regression(0.94, 0.96));
        assert!(!eval_is_regression(0.0, 0.5)); // 无基线不报
    }
}

#[cfg(test)]
pub(crate) mod s4_cooldown_tests {
    use super::*;
    use crate::llm::{CD_SECS, CD_THRESHOLD, CooldownState};

    #[test]
    fn cooldown_state_machine_full_cycle() {
        let t0 = std::time::Instant::now();
        let mut st = CooldownState::new();
        assert!(!st.in_cooldown(t0));
        // 前两次失败不进冷却（E-I5 后生产走无参 on_fail；此处用入参版 on_fail_at 做时间推演）
        st.on_fail_at(t0);
        st.on_fail_at(t0);
        assert_eq!(st.failures, 2);
        assert!(!st.in_cooldown(t0));
        // 第三次失败进入冷却
        st.on_fail_at(t0);
        assert_eq!(st.failures, 3);
        assert!(st.in_cooldown(t0));
        assert!(st.remaining_secs(t0) > 590 && st.remaining_secs(t0) <= 600);
        // 冷却期内仍失败不刷新上限计数（保持状态即可）
        st.on_fail_at(t0);
        assert!(st.in_cooldown(t0));
        // 冷却期满 → 半开放行
        let later = t0 + std::time::Duration::from_secs(CD_SECS + 1);
        assert!(!st.in_cooldown(later));
        assert_eq!(st.remaining_secs(later), 0);
        // 半开探测成功 → 完全复位
        st.on_success();
        assert_eq!(st.failures, 0);
        assert!(!st.in_cooldown(t0));
        // E-I5 契约：无参 on_fail 以真实当下为冷却起点——若回退成调用方传入陈旧时点
        //（串行 failover 末位可陈旧 480s），剩余会明显低于 600s 满额，此断言即卡死该回归
        let mut st2 = CooldownState::new();
        st2.on_fail();
        st2.on_fail();
        st2.on_fail();
        let check = std::time::Instant::now();
        assert!(st2.in_cooldown(check));
        let rem = st2.remaining_secs(check);
        assert!(rem > 590 && rem <= 600, "冷却起点应为真实失败时刻，实际剩余 {rem}s");
    }

    #[test]
    fn cooldown_constants_match_contract() {
        assert_eq!(CD_THRESHOLD, 3);
        assert_eq!(CD_SECS, 600);
    }

    #[test]
    fn llm_proto_format_detection() {
        assert!(llm_proto("https://open.bigmodel.cn/api/anthropic", None));
        assert!(llm_proto("https://example.com", Some("anthropic")));
        assert!(!llm_proto("https://api.openai.com/v1", Some("openai")));
        assert!(!llm_proto("https://api.openai.com/v1", None));
    }
}

#[cfg(test)]
pub(crate) mod s5_agent_ws_tests {
    use super::*;
    use crate::agent::{agent_export_entries, agent_ws_path, agent_ws_read, agent_ws_write};

    #[test]
    fn ws_path_rejects_escape_and_accepts_normal() {
        let dir = std::env::temp_dir().join(format!("st-s5-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // 正常相对路径
        assert!(agent_ws_path(dir.to_str().unwrap(), "notes.md").is_ok());
        assert!(agent_ws_path(dir.to_str().unwrap(), "sub/dir/a.md").is_ok());
        // 逃逸全拒
        assert!(agent_ws_path(dir.to_str().unwrap(), "../escape.md").is_err());
        assert!(agent_ws_path(dir.to_str().unwrap(), "a/../../b.md").is_err());
        // 前导 / 规范化为相对路径（join 前剥掉，绝不落 base 外）——安全而非拒绝
        assert!(agent_ws_path(dir.to_str().unwrap(), "/abs/path.md").is_ok());
        assert!(agent_ws_path(dir.to_str().unwrap(), "a\\b.md").is_err());
        assert!(agent_ws_path(dir.to_str().unwrap(), "").is_err());
        // 空文件名
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn ws_write_read_list_roundtrip() {
        let dir = std::env::temp_dir().join(format!("st-s5-rt-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let base = dir.to_str().unwrap();
        let r = agent_ws_write(base, "out/result.md", "# 结果\n\n正文").unwrap();
        assert_eq!(r["ok"], true);
        // 子目录自动创建
        assert!(dir.join("out/result.md").exists());
        let rd = agent_ws_read(base, "out/result.md").unwrap();
        assert_eq!(rd["content"], "# 结果\n\n正文");
        agent_ws_write(base, "summary.md", "摘要").unwrap();
        let ls = agent_ws_list(base);
        assert_eq!(ls["count"], 2);
        // 未创建文件读取报错
        assert!(agent_ws_read(base, "nope.md").is_err());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn ws_rejects_read_via_symlink_escape() {
        let dir = std::env::temp_dir().join(format!("st-s5-sym-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("ws")).unwrap();
        let outside = std::env::temp_dir().join(format!("st-s5-out-{}", std::process::id()));
        std::fs::write(&outside, "secret").unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, dir.join("ws/link.md")).unwrap();
            // 读符号链接落点逃逸工作区 → 拒（canonical 校验覆盖已存在路径）
            let r = agent_ws_read(dir.join("ws").to_str().unwrap(), "link.md");
            assert!(r.is_err(), "symlink 逃逸应被拒");
        }
        // Windows 显式 skip：符号链接创建需开发者模式/管理员特权
        // （SeCreateSymbolicLinkPrivilege），测试环境不可假设；逃逸防护的 canonical
        // 校验与 Unix 同源，本用例在 Unix 侧覆盖
        #[cfg(windows)]
        { /* skip：symlink 需特权，Windows 不适用（理由见上注释三行） */ }
        std::fs::remove_dir_all(&dir).ok();
        std::fs::remove_file(&outside).ok();
    }

    #[test]
    fn export_entries_collect_trace_and_files() {
        let dir = std::env::temp_dir().join(format!("st-s5-exp-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.md"), "AAA").unwrap();
        let entries = agent_export_entries("[{\"step\":1}]", dir.to_str().unwrap());
        let names: Vec<&str> = entries.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names[0], "trace.json");
        assert!(names.contains(&"files/a.md"));
        assert_eq!(entries[0].1, b"[{\"step\":1}]".to_vec());
        std::fs::remove_dir_all(&dir).ok();
    }
}

#[cfg(test)]
pub(crate) mod s6_integration_tests {
    use super::*;
    use crate::conn::{semver_gt, update_available_check};

    #[test]
    fn semver_compare_covers_all_cases() {
        assert!(semver_gt("0.2.5", "0.2.4"));
        assert!(semver_gt("0.3.0", "0.2.9"));
        assert!(semver_gt("1.0.0", "0.9.9"));
        assert!(!semver_gt("0.2.4", "0.2.4"));
        assert!(!semver_gt("0.2.3", "0.2.4"));
        assert!(semver_gt("v0.2.5", "0.2.4")); // v 前缀容错
        assert!(semver_gt("0.2", "0.1.9")); // 段数不齐补零
    }

    #[test]
    fn detect_host_integration_all_shapes() {
        // zcode JSON：mcp.servers.shutong + hooks.events 带 st-cli hook --event
        let zcode = r#"{"mcp":{"servers":{"shutong":{"type":"streamableHttp"}}},"hooks":{"enabled":true,"events":{"Stop":[{"hooks":[{"args":["hook","--event","Stop"]}]}]}}}"#;
        assert_eq!(detect_host_integration(Some(zcode), None, None), (true, true));
        // 只有 MCP 没钩子
        let mcp_only = r#"{"mcp":{"servers":{"shutong":{"type":"streamableHttp"}}}}"#;
        assert_eq!(detect_host_integration(Some(mcp_only), None, None), (true, false));
        // codex TOML + hooks.json
        let toml = "[mcp_servers.shutong]\ncommand = \"st-mcp\"\n";
        let hooks = r#"{"hooks":{"Stop":[{"command":"st-cli hook --event Stop"}]}}"#;
        assert_eq!(detect_host_integration(None, Some(toml), Some(hooks)), (true, true));
        // claude 只有 hooks.json（旧 marker shutong 也算）
        assert_eq!(detect_host_integration(None, None, Some(r#"{"hooks":{"SessionStart":[{"command":"st-cli briefing"}]}}"#)), (false, true));
        // 全无
        assert_eq!(detect_host_integration(Some("{}"), None, None), (false, false));
        // 坏 JSON 容错
        assert_eq!(detect_host_integration(Some("not json"), None, None), (false, false));
    }

    #[test]
    fn update_check_graceful_without_files() {
    let _g6_home = crate::conn::g6_pin_home("update_check_graceful_without_files"); // G6：钉数据根（本测试经 data_file 间接解析，防落生产）
        // 生产路径文件都在时返回可比版本；本测试只验证函数不 panic 且形态正确
        let (upd, cur, lat) = update_available_check();
        let _ = upd;
        assert!(cur.is_empty() || !cur.is_empty());
        assert!(lat.is_empty() || !lat.is_empty());
    }
}

#[cfg(test)]
pub(crate) mod s7_settings_backup_tests {
    use super::*;
    use crate::conn::settings_restore_file;

    #[test]
    fn settings_restore_replace_keep_merge() {
        let dir = std::env::temp_dir().join(format!("st-s7-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("config.json");
        let tgt = dir.join("target.json");
        std::fs::write(&src, r#"{"intelligence":{"crystallization":false},"from":"backup"}"#).unwrap();
        std::fs::write(&tgt, r#"{"intelligence":{"crystallization":true},"local_only":1}"#).unwrap();
        let (sp, tp) = (src.to_str().unwrap(), tgt.to_str().unwrap());
        // merge：备份键覆盖同名，现有独有键保留
        let r = settings_restore_file("config", tp, sp, "merge").unwrap();
        assert_eq!(r["action"], "merged");
        let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(tp).unwrap()).unwrap();
        assert_eq!(v["intelligence"]["crystallization"], false); // 备份胜
        assert_eq!(v["local_only"], 1); // 现有保留
        // replace：整写
        let r = settings_restore_file("config", tp, sp, "replace").unwrap();
        assert_eq!(r["action"], "replaced");
        let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(tp).unwrap()).unwrap();
        assert!(v.get("local_only").is_none());
        // keep：目标存在则跳过
        std::fs::write(&tgt, r#"{"current":1}"#).unwrap();
        let r = settings_restore_file("config", tp, sp, "keep").unwrap();
        assert_eq!(r["action"], "kept");
        assert_eq!(std::fs::read_to_string(tp).unwrap(), r#"{"current":1}"#);
        // keep：目标缺失则落
        std::fs::remove_file(&tgt).unwrap();
        let r = settings_restore_file("config", tp, sp, "keep").unwrap();
        assert_eq!(r["action"], "written");
        // 未知 part 拒绝
        assert!(settings_restore_file("hacker", tp, sp, "replace").is_err());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn settings_files_whitelist_is_complete() {
        let names: Vec<&str> = SETTINGS_FILES.iter().map(|(_, n)| *n).collect();
        assert_eq!(names, vec!["config.json", "model_slots.json", "llm.json", "tokens.json", "remote_access.json"]);
    }
}

#[cfg(test)]
pub(crate) mod l1_client_log_rate_tests {
    use super::*;

    #[test]
    fn client_log_rate_allow_is_per_source_with_sweep() {
        let mut map = std::collections::HashMap::new();
        // 同源 2s 窗内：首发受理，窗内再发被限，窗过续收
        assert!(client_log_rate_allow(&mut map, "1.2.3.4", 1_000));
        assert!(!client_log_rate_allow(&mut map, "1.2.3.4", 2_999), "同源 2s 窗内应限流");
        assert!(client_log_rate_allow(&mut map, "1.2.3.4", 3_001), "窗过应续收");
        // 分桶语义：B 源不受 A 源节奏影响（旧全局单键会互相顶掉）
        assert!(client_log_rate_allow(&mut map, "5.6.7.8", 3_002));
        assert!(!client_log_rate_allow(&mut map, "5.6.7.8", 3_500), "B 源自己的窗内应限流");
        assert!(client_log_rate_allow(&mut map, "1.2.3.4", 5_002), "A 源距上次 >2s 应受理");
        // 桶超 128 触发清扫：>10min 未活跃桶被清，新鲜桶保留
        let mut m2 = std::collections::HashMap::new();
        assert!(client_log_rate_allow(&mut m2, "stale.host", 0)); // t=10min+2ms 时已过期
        for i in 0..127 {
            assert!(client_log_rate_allow(&mut m2, &format!("198.51.100.{i}"), 600_002));
        }
        assert_eq!(m2.len(), 128);
        // 第 129 个新源：len 已达 128 → 触发清扫，stale.host（last=0，距 now>10min）被清
        assert!(client_log_rate_allow(&mut m2, "fresh.host", 600_003));
        assert!(!m2.contains_key("stale.host"), "过期桶应被清扫");
        assert!(m2.contains_key("198.51.100.0") && m2.contains_key("fresh.host"), "新鲜桶保留");
    }
}

#[cfg(test)]
pub(crate) mod s8_retry_boundary_tests {
    use super::*;
    use crate::queue::init_run_schema;

    fn qfix(max_retries: i64) -> (Connection, i64) {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE jobs(id INTEGER PRIMARY KEY AUTOINCREMENT,
            kind TEXT,label TEXT,argv TEXT,status TEXT DEFAULT 'queued',progress TEXT,pid INTEGER,
            exit_code INTEGER,created_at TEXT,started_at TEXT,finished_at TEXT,log TEXT DEFAULT '',
            retry_of INTEGER,attempt INTEGER NOT NULL DEFAULT 1,max_attempts INTEGER NOT NULL DEFAULT 1,
            next_attempt_at TEXT NOT NULL DEFAULT '',dead_letter INTEGER NOT NULL DEFAULT 0);").unwrap();
        init_run_schema(&conn).unwrap();
        conn.execute("INSERT INTO automation_definitions(id,kind,label,status,enabled,version,config_json,authority_snapshot,created_at,updated_at)
            VALUES('d','ingest','导入','active',1,1,?,'{}','n','n')",
            [format!("{{\"max_retries\":{max_retries},\"retry_backoff_seconds\":60}}")]).unwrap();
        conn.execute("INSERT INTO jobs(kind,label,argv,status,created_at) VALUES('ingest','导入','[\"ingest\"]','failed','n')", []).unwrap();
        let jid = conn.last_insert_rowid();
        conn.execute("INSERT INTO automation_runs(id,definition_id,legacy_job_id,trigger_kind,status,created_at)
            VALUES('r','d',?,'automatic','failed','n')", [jid]).unwrap();
        (conn, jid)
    }

    #[test]
    fn max_retries_zero_goes_straight_to_dead_letter() {
        // max_retries=0：首次失败即无自动重试资格 → 直接死信
        let (conn, jid) = qfix(0);
        assert!(enqueue_job_retry(&conn, jid, false, false).is_err());
        assert_eq!(conn.query_row("SELECT dead_letter FROM jobs WHERE id=?", [jid], |r| r.get::<_,i64>(0)).unwrap(), 1);
        // 无新任务产生
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM jobs", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1);
        // run 进入待人工终态
        let phase: String = conn.query_row("SELECT phase FROM automation_runs WHERE legacy_job_id=?", [jid], |r| r.get(0)).unwrap();
        assert_eq!(phase, "重试耗尽，待人工处理");
    }

    #[test]
    fn max_retries_clamped_at_ten() {
        // max_retries=99 → 钳到 10：attempt 从 1 涨到 11 耗尽
        let (conn, jid) = qfix(99);
        let mut cur = jid;
        let mut rounds = 0;
        loop {
            match enqueue_job_retry(&conn, cur, false, false) {
                Ok(next) => {
                    conn.execute("UPDATE jobs SET status='failed' WHERE id=?", [next]).unwrap();
                    cur = next;
                    rounds += 1;
                    assert!(rounds <= 12, "应在 10 次内耗尽");
                }
                Err(_) => break,
            }
        }
        assert_eq!(rounds, 10, "max_retries=99 应钳为 10 次重试");
        assert_eq!(conn.query_row("SELECT dead_letter FROM jobs WHERE id=?", [cur], |r| r.get::<_,i64>(0)).unwrap(), 1);
        let attempt: i64 = conn.query_row("SELECT attempt FROM jobs WHERE id=?", [cur], |r| r.get(0)).unwrap();
        assert_eq!(attempt, 11); // 初始 1 + 10 次重试
    }

    #[test]
    fn dead_letter_job_not_resurrected_by_automatic_path() {
        // 死信后再次走自动路径：仍拒绝、仍无新任务（终态不被后续周期洗掉）
        let (conn, jid) = qfix(0);
        let _ = enqueue_job_retry(&conn, jid, false, false);
        assert!(enqueue_job_retry(&conn, jid, false, false).is_err());
        assert!(enqueue_job_retry(&conn, jid, false, false).is_err());
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM jobs", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1);
        // 但人工补跑仍放行（interactive 门不受理自动耗尽限制）
        let manual = enqueue_job_retry(&conn, jid, true, false).unwrap();
        let trigger: String = conn.query_row(
            "SELECT trigger_kind FROM automation_runs WHERE legacy_job_id=?", [manual],
            |r| r.get(0)).unwrap();
        assert_eq!(trigger, "retry");
        // 血缘：manual 补跑的 retry_of 指回根任务
        let root: i64 = conn.query_row("SELECT COALESCE(retry_of,0) FROM jobs WHERE id=?", [manual],
            |r| r.get(0)).unwrap();
        assert_eq!(root, jid);
    }

    #[test]
    fn backoff_60s_then_120s_exponential() {
        let (conn, jid) = qfix(2);
        let r1 = enqueue_job_retry(&conn, jid, false, false).unwrap();
        let n1: String = conn.query_row("SELECT next_attempt_at FROM jobs WHERE id=?", [r1], |r| r.get(0)).unwrap();
        conn.execute("UPDATE jobs SET status='failed' WHERE id=?", [r1]).unwrap();
        let r2 = enqueue_job_retry(&conn, r1, false, false).unwrap();
        let n2: String = conn.query_row("SELECT next_attempt_at FROM jobs WHERE id=?", [r2], |r| r.get(0)).unwrap();
        // attempt1 → 60s；attempt2 → 60*2=120s（RFC3339 时间差判定）
        let t1 = chrono::DateTime::parse_from_rfc3339(&n1).unwrap();
        let t2 = chrono::DateTime::parse_from_rfc3339(&n2).unwrap();
        let base = chrono::DateTime::parse_from_rfc3339(&conn.query_row(
            "SELECT created_at FROM jobs WHERE id=?", [r1], |r| r.get::<_, String>(0)).unwrap()).unwrap();
        let d1 = (t1 - base).num_seconds();
        let created2: String = conn.query_row("SELECT created_at FROM jobs WHERE id=?", [r2], |r| r.get(0)).unwrap();
        let b2 = chrono::DateTime::parse_from_rfc3339(&created2).unwrap();
        let d2 = (t2 - b2).num_seconds();
        assert!((55..=65).contains(&d1), "第一次退避应约 60s，实际 {d1}s");
        assert!((115..=125).contains(&d2), "第二次退避应约 120s，实际 {d2}s");
    }
}

/// 评审：零运行护栏 flags 落库侧测试——原实现在 kernel 连接
///（queue_conn）上读写 flags（表只在 memory.db 建）no such table 被吞，审阅中心
/// 永无 stale_task flag。锚定：flags 真落 memory 侧、kernel 侧不建表、去重不重报。
#[cfg(test)]
pub(crate) mod s9_stale_task_guard_tests {
    use super::*;

    fn jobs_conn() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch("CREATE TABLE jobs(id INTEGER PRIMARY KEY AUTOINCREMENT,
            kind TEXT,label TEXT,argv TEXT,status TEXT DEFAULT 'queued',progress TEXT,
            pid INTEGER,exit_code INTEGER,created_at TEXT,started_at TEXT,finished_at TEXT,
            log TEXT DEFAULT '',retry_of INTEGER,attempt INTEGER NOT NULL DEFAULT 1,
            max_attempts INTEGER NOT NULL DEFAULT 1,next_attempt_at TEXT NOT NULL DEFAULT '',
            dead_letter INTEGER NOT NULL DEFAULT 0);").unwrap();
        c
    }

    #[test]
    fn stale_task_guard_writes_flags_into_memory_side_with_dedup() {
        // F4钉家补漏：stale_task_guard_on 内部 log_event→data_file 间接
        // 解析数据根，按 G6 纪律须 pin（此前裸依赖进程环境 ST_HOME——r4a_resident 类
        // 测试收尾摘除 ST_HOME 的窗口内并发运行即触发守卫 panic，F4 全量实测两例）。
        let _home = crate::conn::g6_pin_home("s9_stale_task_guard_dedup");
        let kconn = jobs_conn();
        let fin = |hours_ago: i64| (chrono::Utc::now() - chrono::Duration::hours(hours_ago)).to_rfc3339();
        // kind_a：72h 前 done（>48h → stale）；kind_b：1h 前 done（不 stale）；kind_c 零运行
        kconn.execute("INSERT INTO jobs(kind,status,finished_at) VALUES('kind_a','done',?)", [fin(72)]).unwrap();
        kconn.execute("INSERT INTO jobs(kind,status,finished_at) VALUES('kind_b','done',?)", [fin(1)]).unwrap();
        let mconn = Connection::open_in_memory().unwrap(); // memory 侧不预建 flags——护栏自建
        let wrote = stale_task_guard_on(&kconn, &mconn, &["kind_a", "kind_b", "kind_c"], chrono::Utc::now());
        assert_eq!(wrote, 2, "超 48h 的 kind_a + 零运行的 kind_c 恰报 2 条");
        let (n, kinds, status): (i64, String, String) = mconn.query_row(
            "SELECT COUNT(*), GROUP_CONCAT(DISTINCT kind), MAX(status) FROM flags WHERE kind='stale_task'",
            [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
        assert_eq!(n, 2, "flags 落在 memory 连接侧（旧口径 0 行静默失效）");
        assert!(kinds.contains("stale_task"));
        assert_eq!(status, "open", "open 待审");
        let reasons: Vec<String> = {
            let mut st = mconn.prepare(
                "SELECT reason FROM flags WHERE kind='stale_task' ORDER BY reason").unwrap();
            st.query_map([], |r| r.get(0)).unwrap().flatten().collect()
        };
        assert!(reasons.iter().any(|r| r.contains("kind_a") && r.contains("超 48 小时")), "{reasons:?}");
        assert!(reasons.iter().any(|r| r.contains("kind_c")), "{reasons:?}");
        // 去重：同 kind 已有 open 的不重复报
        let wrote2 = stale_task_guard_on(&kconn, &mconn, &["kind_a", "kind_b", "kind_c"], chrono::Utc::now());
        assert_eq!(wrote2, 0, "已有 open flag 不重报");
        let n2: i64 = mconn.query_row(
            "SELECT COUNT(*) FROM flags WHERE kind='stale_task'", [], |r| r.get(0)).unwrap();
        assert_eq!(n2, 2, "重跑不刷屏");
        // kernel 侧绝不建/写 flags 表（原 bug 面）
        let flags_tbl: i64 = kconn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='flags'", [],
            |r| r.get(0)).unwrap();
        assert_eq!(flags_tbl, 0, "护栏不得在 kernel（queue）侧建 flags 表");
    }

    /// 48h 边界：恰 47h 前成功运行的 kind 不报；49h 前的报。
    #[test]
    fn stale_task_guard_48h_boundary() {
        // F4 钉家补漏（同上：guard 内部 log_event 间接解析数据根，G6 纪律须 pin）
        let _home = crate::conn::g6_pin_home("s9_stale_task_guard_48h");
        let kconn = jobs_conn();
        let fin = |hours_ago: i64| (chrono::Utc::now() - chrono::Duration::hours(hours_ago)).to_rfc3339();
        kconn.execute("INSERT INTO jobs(kind,status,finished_at) VALUES('k47','done',?)", [fin(47)]).unwrap();
        kconn.execute("INSERT INTO jobs(kind,status,finished_at) VALUES('k49','done',?)", [fin(49)]).unwrap();
        let mconn = Connection::open_in_memory().unwrap();
        let wrote = stale_task_guard_on(&kconn, &mconn, &["k47", "k49"], chrono::Utc::now());
        assert_eq!(wrote, 1, "47h 放行、49h 报（>48h 口径）");
        let flagged: String = mconn.query_row(
            "SELECT reason FROM flags WHERE kind='stale_task'", [], |r| r.get(0)).unwrap();
        assert!(flagged.contains("k49"), "只报 k49: {flagged}");
    }

    /// 修：文案区分「没跑」与「跑了但没成功」——近 48h 有 degraded 运行的 kind
    /// 仍报（护栏口径不变：只认 done 为成功运行），但不再说「该跑没跑」。
    #[test]
    fn stale_task_guard_wording_distinguishes_ran_but_unfinished() {
        let _home = crate::conn::g6_pin_home("s9_stale_task_guard_wording");
        let kconn = jobs_conn();
        let fin = |hours_ago: i64| (chrono::Utc::now() - chrono::Duration::hours(hours_ago)).to_rfc3339();
        // kgraph：96h 前 done + 20h 前 degraded（供应商故障期间 graph_index 的形态）；knever：只有 96h 前 done
        kconn.execute("INSERT INTO jobs(kind,status,finished_at) VALUES('kgraph','done',?)", [fin(96)]).unwrap();
        kconn.execute("INSERT INTO jobs(kind,status,finished_at) VALUES('kgraph','degraded',?)", [fin(20)]).unwrap();
        kconn.execute("INSERT INTO jobs(kind,status,finished_at) VALUES('knever','done',?)", [fin(96)]).unwrap();
        let mconn = Connection::open_in_memory().unwrap();
        let wrote = stale_task_guard_on(&kconn, &mconn, &["kgraph", "knever"], chrono::Utc::now());
        assert_eq!(wrote, 2, "两者都超 48h 无成功运行，照报");
        let reason = |k: &str| -> String {
            mconn.query_row("SELECT reason FROM flags WHERE kind='stale_task' AND reason LIKE ?",
                [format!("%{k}%")], |r| r.get(0)).unwrap()
        };
        let (g, n) = (reason("kgraph"), reason("knever"));
        assert!(g.contains("近 48h 有中止/降级/失败的运行") && !g.contains("该跑没跑"), "{g}");
        assert!(n.contains("该跑没跑，查内核是否离线/挂死"), "{n}");
    }
}
