//! MCP 工具表与分发——st-mcp（stdio）与 kernel（/mcp HTTP）共享同一份行为。
//! 作为工作区共享库 `shutong-client` 提供，st-mcp / st-cli / st-kernel 共用，避免 53 工具表双份漂移。
//! （主体）：第三列 inputSchema 已从 example 形态重造为**真 JSON Schema**
//! （{type:object, properties:{参数:{type,description,enum}}, required:[真必填]}）——
//! 每工具 schema 照 call_kernel 落点 handler 的**真实消费参数**逐个显形（api_native.rs/
//! lib.rs/bootstrap.rs/kg.rs 各 handler 的 body/Query 提取），不照旧 example 抄；
//! example 降级为 schema 内附加键（客户端兼容）。工具数 53 与计数断言测试
//! （tools_count_matches_header）互锁，增删工具须同步两处。

use serde_json::{json, Value};

// ═══ ：同步 HTTP 客户端收口（位于共享 crate shutong-client，供 st-mcp/st-cli/st-kernel
// 统一复用，避免各自重复维护；同款键缓存+leak。
// bin 进程无 tokio 上下文，无需 runtime 自防御；kernel 侧另有 util 版服务 lib 文件）═══
fn bridge_client(timeout_secs: u64) -> &'static reqwest::blocking::Client {
    use std::collections::HashMap;
    static CLIENTS: std::sync::OnceLock<std::sync::Mutex<HashMap<u64, &'static reqwest::blocking::Client>>> =
        std::sync::OnceLock::new();
    let map = CLIENTS.get_or_init(|| std::sync::Mutex::new(HashMap::new()));
    if let Some(c) = map.lock().unwrap_or_else(|e| e.into_inner()).get(&timeout_secs) { return c; }
    let mut g = map.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(c) = g.get(&timeout_secs) { return c; }
    let built = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(timeout_secs))
        .build().unwrap_or_else(|_| reqwest::blocking::Client::new());
    let leaked: &'static reqwest::blocking::Client = Box::leak(Box::new(built));
    g.insert(timeout_secs, leaked);
    leaked
}

pub const TOOLS: &[(&str, &str, &str)] = &[
    ("search_work_memory", "POST /api/search", r#"{"type":"object","required":["query"],"properties":{"query":{"type":"string","description":"Query (required; blank->400; no model->503)"},"top_n":{"type":"integer","description":"Count (default 5, 1-100; kind=all per lane, trim total)"},"mode":{"type":"string","enum":["hybrid","vector","bm25","deep"],"description":"Mode (default hybrid; deep=deep memory, chunks hybrid)"},"kind":{"type":"string","enum":["chunk","memory","all"],"description":"Target (default chunk; memory; all=memory then chunk)"},"graph_lanes":{"type":"string","enum":["off"],"description":"Disable graph lanes (on by default)"},"log":{"type":"boolean","description":"Log access (default true; false for eval)"},"fresh":{"type":"boolean","description":"Freshness decay (default true; false for eval)"},"deep_rerank":{"type":"boolean","description":"Deep rerank (default false)"},"space":{"type":"string","description":"Space filter (default all)"},"event_from":{"type":"string","description":"Event start YYYY-MM-DD"},"event_to":{"type":"string","description":"Event end YYYY-MM-DD"},"params":{"type":"object","description":"Fusion overrides (e.g. lane_k; invalid->400)"},"trim":{"type":"boolean","description":"Trim (default false): 200-char text + text_truncated:true; half quota/lane with bidirectional backfill to fill top_n; retry untrimmed on miss"},"timing":{"type":"boolean","description":"Timing info (default false)"},"mrl":{"type":"integer","description":"MRL dim (e.g. 512)"}},"example":{"query":"检索词","top_n":5,"mode":"hybrid","kind":"all"}}"#),
    ("recall_memory", "GET /api/memories", r#"{"type":"object","properties":{"space":{"type":"string","description":"Space filter (default all spaces)"}},"example":{}}"#),
    ("remember", "POST /api/remember", r#"{"type":"object","required":["content"],"properties":{"content":{"type":"string","description":"Memory content (required; cosine>=0.92 rejects duplicate)"},"title":{"type":"string","description":"Title (default first 40 chars)"},"type":{"type":"string","enum":["fact","decision","lesson","procedure","preference","plan","context"],"description":"Type (default fact)"},"importance":{"type":"number","description":"Importance 0-1 (default 0.5)"},"event_date":{"type":"string","description":"Event date YYYY-MM-DD"},"valid_until":{"type":"string","description":"Valid until YYYY-MM-DD (flags review on expiry)"},"space":{"type":"string","description":"Target space (scoped injection)"},"author":{"type":"string","description":"Author attribution override (default channel; echoes effective owner)"},"source_kind":{"type":"string","enum":["human_explicit","agent_experience","tool_trace","llm_inferred"],"description":"Trust tier (default neutral; human_explicit>llm_inferred)"}},"example":{"content":"结论文本","title":"标题","type":"fact","importance":0.5,"event_date":"2026-10-11"}}"#),
    // C2 走查 F1 同步：title 描述声明 kb:true 必填门槛（内核 handler 已前置守卫）
    // 补 space 参数透传——身份作用域内分发层注入授权
    // 空间（缺省注入首个授权空间，非 default 硬编码），新卷 chunks.space_id 落注入
    // 空间；kb 覆写路径先例卷空间不在授权集则拒。root/直连不带 space=default 行为不变。
    ("add_document", "POST /api/add_document", r#"{"type":"object","required":["content"],"properties":{"title":{"type":"string","description":"Title (required if kb:true)"},"content":{"type":"string","description":"Body (required; redacted)"},"type":{"type":"string","description":"Type tag (default design)"},"kb":{"type":"boolean","description":"KB mode: type=lib, overwrites by title"},"parent":{"type":"string","description":"Parent filename for supplement (returns parent_registered)"},"space":{"type":"string","description":"Target space (scoped; kb rejects unauthorized space)"}},"example":{"title":"设计文档","content":"正文","type":"design"}}"#),
    ("list_pending_memories", "GET /api/pending", r#"{"type":"object","properties":{"space":{"type":"string","description":"Space filter (default all spaces; limit 20)"}},"example":{}}"#),
    ("resolve_pending_memory", "POST /api/pending_resolve", r#"{"type":"object","required":["id"],"properties":{"id":{"type":"string","description":"Pending item id (returns not found if missing)"},"accept":{"type":"boolean","description":"true=promote to memory; default false=reject"}},"example":{"id":"待确认id","accept":true}}"#),
    // S3-2：top_n 钳制 1-100—— 票已在本树落地（api_native.rs graph_search
    // top_n.clamp(1,100)，同 search_api 先例），按实况声明；query 空→400 亦 S4 所加。
    // G 语料支撑自 kernel.db chunks 活表实时检索（原「快照缺失
    // 503 指引 /api/search」声明随快照门退役移除——F 收口曾按 C1 走查④补入，此处翻案）。
    ("graph_search", "POST /api/graph_search", r#"{"type":"object","required":["query"],"properties":{"query":{"type":"string","description":"Query text (entity semantic+name search for supporting chunks; missing model degrades to 503)"},"top_n":{"type":"integer","description":"Result count (default 4, clamped 1-100)"}},"example":{"query":"实体或主题","top_n":3}}"#),
    // 会话写入落库空间透传——身份作用域内 dispatch 注入
    // space（缺省=首个授权空间，显式经 space_gate 校验白名单）+ scope_spaces 授权集，
    // 端点 session_write_space 消费落 chunks.space_id（原落列缺省 default）；root/
    // 直连不带 space=default 行为不变。upload_session 保持 READONLY_POST（viewer
    // 会话回流=写自己空间， 语义保留）。
    ("upload_session", "POST /api/session_upload", r#"{"type":"object","required":["messages"],"properties":{"tool":{"type":"string","description":"Source tool (default custom)"},"messages":{"type":"array","items":{"type":"object","properties":{"role":{"type":"string"},"content":{"type":"string"}}},"description":"Messages [{role,content}] (required, non-empty)"},"metadata":{"type":"object","description":"Session metadata (auto session_id)"},"space":{"type":"string","description":"Target space (scoped)"},"cwd":{"type":"string","description":"Working directory (routes space if space omitted)"}},"example":{"tool":"zcode","messages":[{"role":"user","content":"消息"}]}}"#),
    // 内核 POST /api/doc_supplement（增补篇登记/解除）——child 为 parent 母卷的
    // 增补篇（语料面写操作，空间一致性由端点内 register 校验 chunks.space_id 把关）
    ("doc_link_supplement", "POST /api/doc_supplement", r#"{"type":"object","required":["action","child"],"properties":{"action":{"type":"string","enum":["register","unregister"],"description":"register=link supplement (both must be type=lib); unregister=unlink"},"child":{"type":"string","description":"Supplement filename"},"parent":{"type":"string","description":"Parent filename (required for register)"},"note":{"type":"string","description":"Optional note"}},"example":{"action":"register","child":"2026-10-18-manual-note-x-a1b2c3d4.md","parent":"02-核心表结构与数据模型.md","note":"核心数据模型增补"}}"#),
    // POST /api/write_document——仅 chunks.type='lib'
    // 知识库文档（手写成品，团队知识库 24 卷等）放行全量覆写；lib 判型在内核端点
    // （write_document_core：非 lib 拒「会话语料不可改」），frontmatter 端点自动维护。
    ("write_document", "POST /api/write_document", r#"{"type":"object","required":["file","content"],"properties":{"file":{"type":"string","description":"KB document filename (type=lib; query filenames via fs_find(find))"},"content":{"type":"string","description":"Full new Markdown body"}},"example":{"file":"lib-xx.md","content":"修订后的新正文全文…"}}"#),
    ("scan_sessions", "GET /api/session_scan", r#"{"type":"object","properties":{"tool":{"type":"string","enum":["all","zcode","claude_code","openclaw","codex"],"description":"Session directory to scan (default all)"},"limit":{"type":"integer","description":"Max results (default 10, sorted by mtime)"}},"example":{"tool":"all","limit":10}}"#),
    ("import_session", "POST /api/session_import", r#"{"type":"object","required":["file"],"properties":{"file":{"type":"string","description":"Session file path (required; errors if missing)"},"tool":{"type":"string","enum":["zcode","codex","custom"],"description":"Parser (zcode=model-io; codex=rollout; default custom)"},"space":{"type":"string","description":"Target space (injected with authorized space)"}},"example":{"file":"/path/to/session.jsonl","tool":"zcode"}}"#),
    ("improve_memory", "POST /api/improve", r#"{"type":"object","required":["id"],"properties":{"id":{"type":"string","description":"Memory id (returns not found if missing)"},"rating":{"type":"integer","description":"1=helpful; -1=unhelpful; default 0=feedback only"},"feedback":{"type":"string","description":"Feedback text (outdated keywords trigger contradiction check)"}},"example":{"id":"记忆id","rating":1,"feedback":"有帮助"}}"#),
    ("recall_with_evidence", "GET /api/recall_evidence", r#"{"type":"object","required":["query"],"properties":{"query":{"type":"string","description":"Query text (required; empty errors; missing model degrades to 503)"},"top_n":{"type":"integer","description":"Result count (default 3)"}},"example":{"query":"查询词","top_n":3}}"#),
    ("forget_stale_memories", "POST /api/forget", r#"{"type":"object","properties":{"dry_run":{"type":"boolean","description":"true=preview cleanup plan only (default true)"},"execute":{"type":"boolean","description":"true=archive candidates (requires dry_run=false; protected types like decision/preference/plan/procedure/lesson are skipped)"}},"example":{"dry_run":true,"execute":false}}"#),
    ("list_flags", "GET /api/flags", r#"{"type":"object","properties":{"space":{"type":"string","description":"Space filter (default all spaces; open flags only, limit 30)"}},"example":{}}"#),
    ("resolve_flag", "POST /api/flag_resolve", r#"{"type":"object","required":["id"],"properties":{"id":{"type":"string","description":"Flag id (required)"},"action":{"type":"string","enum":["resolved","ignored"],"description":"Resolution action (default resolved)"}},"example":{"id":"flag id","action":"resolved"}}"#),
    ("list_crystals", "GET /api/crystals", r#"{"type":"object","properties":{},"example":{}}"#),
    ("get_briefing", "GET /api/briefing", r#"{"type":"object","properties":{},"example":{}}"#),
    ("related_entities", "GET /api/graph_bridges", r#"{"type":"object","properties":{},"example":{}}"#),
    ("wiki_list", "GET /api/wiki_list", r#"{"type":"object","properties":{},"example":{}}"#),
    ("wiki_read", "POST /api/wiki_read", r#"{"type":"object","required":["entity"],"properties":{"entity":{"type":"string","description":"Entity name (rejects / or ..; returns found:false+hint if missing)"}},"example":{"entity":"实体名"}}"#),
    // wiki gen 上 MCP 工具面——POST /api/wiki_gen
    //（LLM 生成实体 wiki 页，落内核主机 wiki/{entity}.md；st-cli wiki gen 远端通道
    // 同款映射）。已存在页 cached:true 短路/force 重生的判定在内核端点。
    ("wiki_gen", "POST /api/wiki_gen", r#"{"type":"object","required":["entity"],"properties":{"entity":{"type":"string","description":"Entity name (no / or ..)"},"force":{"type":"boolean","description":"true=force regenerate even if cached (default false=return cached)"}},"example":{"entity":"实体名","force":true}}"#),
    // C6 同wiki topics 上 MCP 工具面——GET /api/v2/wiki/topics（主题投影清单，
    // 无参；st-cli wiki topics 同端点。--rebuild 重建分支是 POST 写面，未挂工具）。
    ("wiki_topics", "GET /api/v2/wiki/topics", r#"{"type":"object","properties":{},"example":{}}"#),
    ("queue_status", "GET /api/queue_status", r#"{"type":"object","properties":{},"example":{}}"#),
    ("queue_add", "POST /api/queue/add", r#"{"type":"object","required":["kind"],"properties":{"kind":{"type":"string","enum":["ingest","entities_rebuild","memory_health","crystal","followup_scan","graph_index","import_inbox","source_distill","refresh_kernel","daily_briefing","insights","wiki_auto","wiki_roll","review_detect","review_auto","chunks_dedup"],"description":"Job kind (unknown value errors with valid options)"},"args":{"type":"array","items":{"type":"string","enum":["--backlog","--dry-run","--report","--execute","--vacuum"]},"description":"Kind-specific flags (--dry-run is read-only; --execute mutates)"}},"example":{"kind":"chunks_dedup","args":["--dry-run"]}}"#),
    ("queue_jobs", "GET /api/queue", r#"{"type":"object","properties":{},"example":{}}"#),
    ("evolve_chain", "GET /api/memory_graph", r#"{"type":"object","properties":{},"example":{}}"#),
    ("adjudicate", "POST /api/adjudicate", r#"{"type":"object","required":["mem_a","mem_b","action","note"],"properties":{"mem_a":{"type":"string","description":"Memory A id"},"mem_b":{"type":"string","description":"Memory B id (must differ from A and share space)"},"action":{"type":"string","enum":["keep_memory","keep_both_linked","mark_unrelated"],"description":"Adjudication action"},"note":{"type":"string","description":"Adjudication rationale (required non-empty)"},"keep":{"type":"string","description":"Id to keep (required when action=keep_memory)"}},"example":{"mem_a":"id_a","mem_b":"id_b","action":"keep_memory","note":"理由","keep":"id_a"}}"#),
    ("entity_search", "GET /api/graph", r#"{"type":"object","properties":{"space":{"type":"string","description":"Space filter (default all; top 60 entities + top 200 edges)"}},"example":{}}"#),
    ("topics_list", "GET /api/graph_insight_hist", r#"{"type":"object","properties":{},"example":{}}"#),
    ("memory_link", "POST /api/memory_link", r#"{"type":"object","required":["src","dst","relation"],"properties":{"src":{"type":"string","description":"Source memory id"},"dst":{"type":"string","description":"Target memory id (must exist)"},"relation":{"type":"string","enum":["supports","challenges","same_topic","depends_on","generalizes","example_of","enriches","confirms"],"description":"Relation type"},"confidence":{"type":"number","description":"Confidence 0-1 (default 1.0)"}},"example":{"src":"id_src","dst":"id_dst","relation":"supports"}}"#),
    ("kg_stats", "GET /api/stats", r#"{"type":"object","properties":{},"example":{}}"#),
    ("follow_up", "GET /api/follow_ups", r#"{"type":"object","properties":{},"example":{}}"#),
    ("skill_report", "GET /api/skill_list", r#"{"type":"object","properties":{},"example":{}}"#),
    ("artifact_create", "POST /api/artifact_save", r#"{"type":"object","required":["title"],"properties":{"title":{"type":"string","description":"Artifact title (required non-empty)"},"kind":{"type":"string","description":"Artifact kind (default note)"},"content_md":{"type":"string","description":"Markdown body"},"source_refs":{"type":"array","items":{"type":"string"},"description":"Source reference list"}},"example":{"title":"标题","kind":"note","content_md":"正文"}}"#),
    ("artifact_update", "POST /api/artifact_save", r#"{"type":"object","required":["id"],"properties":{"id":{"type":"string","description":"Artifact id (errors if missing; writes new version)"},"title":{"type":"string","description":"New title (keeps existing if omitted)"},"content_md":{"type":"string","description":"New body (defaults to empty string; omitting clears body)"},"source_refs":{"type":"array","items":{"type":"string"},"description":"Source reference list"}},"example":{"id":"art_xxx","content_md":"新正文"}}"#),
    ("session_search", "GET /api/session_scan", r#"{"type":"object","properties":{"tool":{"type":"string","enum":["all","zcode","claude_code","openclaw","codex"],"description":"Session directory to scan (default all)"},"limit":{"type":"integer","description":"Max results (default 10, sorted by mtime)"}},"example":{"tool":"all","limit":10}}"#),
    ("ontology_read", "GET /api/ontology", r#"{"type":"object","properties":{},"example":{}}"#),
    // T10语义修直：旧名 tags_list 谎称标签表——端点 GET /api/memories
    // 实为记忆列表（importance+rowid 倒序、LIMIT 50 硬编码、limit 参数不生效），
    // 内核无独立标签表查询端点。改名 memories_recent 如实声明，schema 去掉不生效的
    // limit、只留真实支持的 space 过滤。
    ("memories_recent", "GET /api/memories", r#"{"type":"object","properties":{"space":{"type":"string","description":"Space filter (default all spaces)"}},"example":{"space":"default"}}"#),
    ("artifacts_list", "GET /api/artifacts", r#"{"type":"object","properties":{},"example":{}}"#),
    ("adjudicate_plans", "GET /api/adjudicate_plans", r#"{"type":"object","properties":{},"example":{}}"#),
    // 审裁执行段上 MCP 工具面——此前 /api/adjudicate_apply
    // 无对应工具（adjudicate 只能建单不能执行，评审原文点名）。两段式执行段：先不带
    // confirm_plan_id 预览取再带票应用（写库+关事件）。治理写操作：归
    // SPACE_EXEMPT_TOOLS；POST 非 READONLY_POST，viewer 只读身份天然拒。
    // （G-5，）：契约三错位修正——①confirm_plan_id 去 required
    //（两段式第一段恰恰要省略它）；②id 语义如实声明（=本工具预览响应带回的 flag
    // 票据 id，非 adjudication_plans 的 plan_xxx）；③描述区分两套 plan 体系（防下一
    // 个调用方把 plan_xxx 打进本工具——本工具查 flags 表，plan_xxx 必报「不存在」）。
    ("adjudicate_apply", "POST /api/v2/review/act", r#"{"type":"object","required":["id","action"],"properties":{"id":{"type":"string","description":"Flag ticket id from preview (not adjudication_plans plan_xxx, which uses /api/adjudicate_apply endpoint)"},"action":{"type":"string","description":"Valid action returned by preview (keep_newer/keep_older/merge; error lists valid set)"},"confirm_plan_id":{"type":"string","description":"Step 2 only: pass plan- token from preview; valid today, invalidated on data change"},"kind":{"type":"string","description":"Pass fixed value flag"}},"example":{"id":"evt-dup-xxx","action":"keep_newer","confirm_plan_id":"plan-0000000000000000","kind":"flag"}}"#),
    // schema 补 space 声明（移 SCOPED 的注入前提——
    // 身份作用域内注入授权空间，pending 与 auto 转正均落该空间）
    ("extract_memories", "POST /api/extract_memories", r#"{"type":"object","required":["content"],"properties":{"content":{"type":"string","description":"Text to extract (required; empty errors; routes auto/pending with fingerprint dedup)"},"doc_type":{"type":"string","description":"Type tag (default design)"},"source_ref":{"type":"string","description":"Source reference (recorded in audit log)"},"space":{"type":"string","description":"Target space (injected with authorized space)"}},"example":{"content":"文本","doc_type":"design","source_ref":"file.md"}}"#),
    // S3-1：text 补两管道 LLM 消耗差异（缺省=召回 top3 后逐条候选记忆调
    // LLM 判定、消耗配额；句级 sentences=true 单次 LLM 更省）；sentences 补响应形状
    // 差异声明（缺省=数组逐条裁定，句级={sentences,counts,verdict}）。
    ("claims_check", "POST /api/claims_check", r#"{"type":"object","required":["text"],"properties":{"text":{"type":"string","description":"Claim text (required; empty errors; default pipeline calls LLM per candidate memory using quota; sentences=true uses single LLM call)"},"sentences":{"type":"boolean","description":"Sentence pipeline (default false); default=per-claim array, sentences=true returns {sentences,counts,verdict}"},"llm":{"type":"boolean","description":"Use LLM in sentence mode (default false)"},"space":{"type":"string","description":"Candidate memory space filter (both pipelines support space)"}},"example":{"text":"主张文本","sentences":true}}"#),
    ("memory_relation_suggest", "POST /api/v2/links/suggest", r#"{"type":"object","required":["id"],"properties":{"id":{"type":"string","description":"Memory id (must have vector mirror, else not found)"},"top":{"type":"integer","description":"Suggestion count (default 3, clamped 1-10)"}},"example":{"id":"记忆id","top":3}}"#),
    ("ingest_corpus", "POST /api/ingest", r#"{"type":"object","properties":{"dir":{"type":"string","description":"Corpus directory path (default inbox; errors if missing)"}},"example":{"dir":"inbox"}}"#),
    ("fs_find", "GET /api/v2/fs", r#"{"type":"object","required":["op"],"properties":{"op":{"type":"string","enum":["ls","cat","grep","recall","find"],"description":"ls/cat=read path; grep/recall=search; find=filter"},"path":{"type":"string","description":"Tree path for ls/cat, e.g. /memories/{id}"},"q":{"type":"string","description":"Query for grep/recall (required; recall=structured substring)"},"limit":{"type":"integer","description":"Count (default 20, 1-50)"},"type":{"type":"string","enum":["memory","crystal","entity"],"description":"Type filter (entity requires mentions)"},"label":{"type":"string","description":"Label/title filter"},"since":{"type":"string","description":"Start YYYY-MM-DD"},"until":{"type":"string","description":"End YYYY-MM-DD"},"mentions":{"type":"string","description":"Mention filter (required if type=entity)"},"prefix":{"type":"string","description":"Literal prefix for find (% and _ escaped)"}},"example":{"op":"find","type":"memory","label":"","since":"2026-09-01","limit":20}}"#),
    ("fs_write", "POST /api/v2/fs", r#"{"type":"object","required":["path"],"properties":{"path":{"type":"string","description":"Allowlisted path /memories/{id} (disabled by default; requires ST_FS_WRITE=1)"},"body":{"type":"string","description":"New body (at least one of body/title/labels required)"},"title":{"type":"string","description":"New title (keeps existing if omitted)"},"labels":{"type":"string","description":"New labels (keeps existing if omitted)"}},"example":{"path":"/memories/{id}","body":"新正文","title":"标题","labels":"标签"}}"#),
    // 远端 SessionStart 钩子上下文通道（GET → viewer 只读自动放行）。
    // （审计 ）：space 缺省如实声明 default（端点 缺省即 default 非「全空间」，
    // 身份作用域注入首个授权空间）；agent_id 显形（端点 Query 消费，按 agent 档案过滤——
    // 身份调用视角被强制为本人档案，直连/本地才可指定他人）。
    // 身份作用域内逐段收口如实声明——规则栈仅授权空间
    // space 层（global/owner 全局治理层省略并标注 rules_note）、简报预览按空间渲染
    //（全局简报文件/洞察/待处理标记不可见）；agent_id 在身份作用域内被剥离。
    // cwd 显形——钩子 SessionStart 的同款参数（命中路由表
    // 时追加该空间的规则；cwd 只作匹配输入不落库不写日志）。
    ("context_bundle", "GET /api/v2/context/bundle", r#"{"type":"object","properties":{"space":{"type":"string","description":"Space (default default; injects first authorized space when scoped)"},"agent_id":{"type":"string","description":"Filter by agent profile (root/local only; stripped when scoped)"},"cwd":{"type":"string","description":"Working directory; appends routed space rules when matched"}},"example":{}}"#),
    // pack 身份语义同步声明（规则栈仅 space 层/全局技能省略/图谱按授权空间过滤）
    ("context_pack", "POST /api/v2/context/pack", r#"{"type":"object","properties":{"query":{"type":"string","description":"Natural language query (at least one of query/diff_text/ticket required)"},"diff_text":{"type":"string","description":"Diff text (at least one required)"},"ticket":{"type":"string","description":"Ticket id (at least one required)"},"depth":{"type":"integer","description":"Context depth (default 2, clamped 1-5)"},"space":{"type":"string","description":"Space (injected/validated against authorized spaces)"}},"example":{"query":"查询","diff_text":"diff","ticket":"TICKET-1001","depth":2}}"#),
    // 变更→影响面——从 diff 抽代码锚点（类名/方法名/表名），反查
    // 引用了被改代码的现行记忆与规则；open=true 给命中记忆挂 impact 复核票。diff 正文只作
    // 锚点抽取输入，绝不落库（票里只有记忆 id、工单号、锚点）。SCOPED：命中按授权空间过滤。
    ("impact_scan", "POST /api/v2/impact/scan", r#"{"type":"object","properties":{"diff_text":{"type":"string","description":"Diff text (need diff_text, ticket, or anchors; anchor extraction only, never stored)"},"ticket":{"type":"string","description":"Ticket id (saved in flag reason)"},"anchors":{"type":"array","items":{"type":"string"},"description":"Explicit code anchors (class/method/table; overrides auto)"},"open":{"type":"boolean","description":"true=open impact review flags (default false)"},"limit":{"type":"integer","description":"Max hits (default 20, 1-100)"}},"example":{"diff_text":"变更文本","ticket":"TICKET-1001","open":false}}"#),
    // Session V2 Phase 2A：结构化会话消息级 FTS5 全文检索与索引覆盖状态（SCOPED/GET 只读）
    ("search_sessions", "GET /api/v2/sessions/search", r#"{"type":"object","properties":{"q":{"type":"string","description":"Query (optional if status=true)"},"tool":{"type":"string","description":"Tool filter"},"space":{"type":"string","description":"Space (default authorized; 'all' unfiltered)"},"scope":{"type":"string","enum":["all","conversation","user"],"description":"Match scope"},"since":{"type":"string","description":"Min time (7d/2026-12-01)"},"sort":{"type":"string","enum":["relevance","newest"],"description":"Sort order"},"limit":{"type":"integer","description":"Page size (1-50, default 20)"},"cursor":{"type":"string","description":"Cursor"},"fresh":{"type":"boolean","description":"Force sync index"},"status":{"type":"boolean","description":"Index status only"},"export_key":{"type":"string","description":"Export key (e.g. codex:id)"},"format":{"type":"string","enum":["handoff","md","json"],"description":"Export format (default handoff)"},"redact":{"type":"boolean","description":"Redact export (default false)"},"recent":{"type":"integer","description":"Handoff turns (1-40, default 12)"}},"example":{"q":"ERR_RESET","scope":"conversation","limit":10}}"#),
];

// ═══ MCP 工具档位——core 档面向轻量宿主/小上下文模型 ═══
// 为什么：53 工具全表 tools/list 即 1.4 万字符 schema，轻量客户端与开档即注入工具
// 清单的模型过载。core 档只暴露 8 个高频读写工具（顺序同 TOOLS 表）；full 档行为
// 零变化（无参 tools_catalog 恒全表，53 锁不动）。档位来源三通道：kernel /mcp 请求
// 头 x-st-mcp-profile、st-mcp 本机模式环境变量 ST_MCP_PROFILE、远程桥接转发头。
pub const CORE_PROFILE_TOOLS: &[&str] = &[
    "search_work_memory", "remember", "graph_search", "upload_session",
    "wiki_read", "recall_with_evidence", "fs_find", "context_pack",
];

thread_local! {
    static PROFILE_OVERRIDE: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// 当前档位（None=未设，调用方按 full 处理）；ProfileGuard 作用域内为归一后的值
pub fn mcp_profile() -> Option<String> {
    PROFILE_OVERRIDE.with(|c| c.borrow().clone())
}

/// 档位归一：仅字面 "core" 认作 core；None/full/其余一切值一律 full（从窄不放宽——
/// 未知档位值宁可给全量也不静默砍面）
pub fn profile_norm(raw: Option<&str>) -> &'static str {
    match raw {
        Some("core") => "core",
        _ => "full",
    }
}

/// 档位守卫（照 ScopeGuard 模式）：new 设入，Drop 必清线程局部——防残留污染
/// spawn_blocking 池线程上的后续请求
#[allow(dead_code)] // U2：api_kg/bin/mcp 测试面引用的活代码（bin 编译单元画像误报）
pub struct ProfileGuard;

impl ProfileGuard {
    #[allow(dead_code)] // U2：st-mcp / api_kg 引用；st-cli 共享本 crate 但不用守卫（编译单元画像误报）
    pub fn new(profile: &str) -> ProfileGuard {
        PROFILE_OVERRIDE.with(|c| *c.borrow_mut() = Some(profile.to_string()));
        ProfileGuard
    }
}

impl Drop for ProfileGuard {
    fn drop(&mut self) {
        PROFILE_OVERRIDE.with(|c| *c.borrow_mut() = None);
    }
}

/// 工具描述：缺省「书童工具：{name}」；需要如实语义声明的工具在此覆写。
/// T10 memories_recent：旧名 tags_list 谎称标签表，改名后描述如实声明真实行为。
/// related_entities/evolve_chain/skill_report 三工具名与实际端点语义
/// 漂移——消费方按名调用（MCP 客户端工具名是契约），改名属破坏性变更不做；描述如实
/// 声明真实行为，并标注旧名与实际的差异。
fn tool_description(name: &str) -> String {
    match name {
        "memories_recent" =>
            "Shutong tool: list recent memories (sorted by importance desc, fixed limit 50, supports space filter; not a tags table)".into(),
        "related_entities" =>
            // 身份语义如实声明（移 UNSUPPORTED——跨空间全局层）
            "Shutong tool: top 12 graph bridges (cross-community co-occurring entity pairs; queries graph_bridges, not per-entity relations; global cross-space, unavailable to scoped keys)".into(),
        "evolve_chain" =>
            "Shutong tool: memory graph snapshot (memory nodes + links edges, limit 50 nodes; does not filter by id—use CLI evolve chain for connected components)".into(),
        "skill_report" =>
            // 身份语义如实声明（移 UNSUPPORTED——skills 无空间归属）
            "Shutong tool: skills catalog (all rows from skills table: name/body/enabled/badge; not a usage report; no space ownership, unavailable to scoped keys)".into(),
        // 治理面三工具身份语义如实声明
        "forget_stale_memories" =>
            "Shutong tool: active forgetting (cleanup plan for low-importance/contradicted memories; protected types skipped; scoped to authorized spaces in both dry-run and execute)".into(),
        "resolve_flag" =>
            "Shutong tool: resolve flag (resolved/ignored; when scoped, flag's linked memory space must be in authorized spaces)".into(),
        "resolve_pending_memory" =>
            "Shutong tool: resolve pending memory (accept/reject; promoted memory lands in pending row's space; when scoped, row space must be authorized)".into(),
        "adjudicate" =>
            // 身份语义如实声明（建单授权集闸）
            // （G-5）：消除「adjudicate_apply 端点」歧义陷阱——plan_xxx 执行走
            // HTTP 端点/st-cli，MCP adjudicate_apply 工具是 evt 票据另一套（两体系区分）
            "Shutong tool: preview memory-pair adjudication (creates adjudication_plan returning plan_xxx; apply via /api/adjudicate_apply HTTP endpoint or st-cli evolve apply—MCP adjudicate_apply uses evt tickets, do not pass plan_xxx; scoped keys require both memories in authorized spaces)".into(),
        // 审裁执行段此前无 MCP 工具（只能建单不能执行）——两段式第二段
        "adjudicate_apply" =>
            // （G-5，）：描述改写与真实端点一致——本工具实打
            // /api/v2/review/act kind=flag 的审阅事件（evt-）两段式，非 adjudication_plans
            // 体系；id 语义与「先预览后应用」如实声明；两套 plan 体系显式区分
            //（防调用方把 adjudicate 建的 plan_xxx 打进本工具必报「不存在」）。
            // 身份语义保留（目标 flag 归属校验）。
            "Shutong tool: two-step review action (/api/v2/review/act kind=flag, not adjudication_plans: id=evt- flag ticket from list_flags; for plan_xxx use /api/adjudicate_apply or st-cli evolve apply; call without confirm_plan_id to preview, then resend with plan- token; token expires daily or on data change; scoped keys require authorized flag space)".into(),
        // S3-3：adjudicate_plans 上限与状态机如实声明（lib.rs LIMIT 30；
        // pending→applied 幂等 already、dismissed 终态、expired 过期须重新预览）
        "adjudicate_plans" =>
            // 身份语义如实声明（计划按空间过滤）
            "Shutong tool: list adjudication plans (limit 30; states: pending/applied/dismissed/expired; scoped keys only see plans where both mem_a and mem_b are authorized)".into(),
        // （三席审计 //）：历史遗留名与默认描述无语义的工具补覆写，如实声明真实行为
        "recall_memory" =>
            "Shutong tool: legacy name—actually lists memories (50 by importance desc, no query param, same endpoint as memories_recent); use fs_find find or search_work_memory for lookup".into(),
        "entity_search" =>
            "Shutong tool: graph snapshot of top 60 entities + co-occurrence edges by frequency (does not search by name; use graph_search for name lookup)".into(),
        "topics_list" =>
            "Shutong tool: recent 8 insight detection runs (not topic list; use wiki_list for topics)".into(),
        "session_search" =>
            // 身份脱敏语义如实声明
            "Shutong tool: legacy alias for scan_sessions (lists session files by mtime, not content search; use search_work_memory or search_sessions; scoped keys see filenames only)".into(),
        // 两上下文工具身份语义如实声明（root/本机全量不变）
        "context_bundle" =>
            "Shutong tool: session-start context bundle (identity/space/rules/briefing preview; scoped keys get space-only rules with global/owner omitted and space-filtered briefing; root/local gets full)".into(),
        "context_pack" =>
            "Shutong tool: change-impact context pack (3-lane keyword retrieval; scoped keys get space-only rules, no global skills, and space-filtered graph neighborhood; root/local gets full)".into(),
        "queue_status" =>
            // 身份语义如实声明（保留可用+身份裁剪）
            "Shutong tool: extraction_queue status and 5 recent items—not queue_add job queue (use queue_jobs); scoped keys receive global counts only (recent stripped)".into(),
        "memory_link" =>
            // 原「跨空间链接允许（不做校验）」撤回——
            // 身份作用域内 src/dst 记忆空间须同在授权集（黑盒观测表明跨空间建链后收口）
            "Shutong tool: link two memories (idempotent INSERT OR REPLACE; scoped keys require both src/dst in authorized spaces—cross-space rejected; unrestricted for root/local)".into(),
        "doc_link_supplement" =>
            "Shutong tool: register/unregister document supplement (child supplements parent; single-parent model—unregister before changing parent)".into(),
        "import_session" =>
            "Shutong tool: import local session file (requires >=3 messages, caps at 50 messages and 3000 chars/msg; scoped keys write chunks to authorized space)".into(),
        // 会话写入/扫描工具身份语义如实声明
        "upload_session" =>
            "Shutong tool: upload session (>=3 messages, max 50 messages, 3000 chars/msg; scoped keys write to authorized space (default first authorized); viewers may upload own sessions)".into(),
        "scan_sessions" =>
            "Shutong tool: scan local session directories by mtime (scoped keys see filenames only without host paths; tool filter preserved)".into(),
        "search_sessions" =>
            "Shutong tool: full-text search over archived session messages & code identifiers (FTS5 + CJK tokenizer, scope=all/conversation/user, cursor pagination, status=true for index state, export_key for handoff/md/json; strictly filtered by authorized spaces)".into(),
        // 列举/全局层收口后的身份语义如实声明
        "wiki_list" =>
            "Shutong tool: list wiki pages (root + topic pages index; global cross-space, unavailable to scoped keys)".into(),
        // wiki 生成/主题投影两工具——wiki 面无空间维度
        //（wiki_list 先例同语义，跨空间全局层身份拒；生成落点为主机 wiki 目录）
        "wiki_gen" =>
            "Shutong tool: generate entity wiki page via LLM pipeline (returns cached if exists unless force=true; writes to host disk; global cross-space, unavailable to scoped keys)".into(),
        "wiki_topics" =>
            "Shutong tool: list wiki topic projections (read-only topic cluster view; global cross-space, unavailable to scoped keys)".into(),
        "ontology_read" =>
            "Shutong tool: read global ontology vocabulary (relation types + mapping stats; global cross-space, unavailable to scoped keys)".into(),
        "artifacts_list" =>
            "Shutong tool: list artifacts (latest artifact versions + virtual wiki entries; global cross-space, unavailable to scoped keys)".into(),
        "queue_jobs" =>
            "Shutong tool: list background job queue (last 40 jobs + kinds registry; instance-level ops without space, unavailable to scoped keys)".into(),
        "kg_stats" =>
            "Shutong tool: overview stats (cross-space knowledge counts + LLM usage; scoped keys receive global ops metrics only with cross-space counts stripped)".into(),
        // 萃取/产物写/队列运维/摄取身份语义如实声明
        "extract_memories" =>
            "Shutong tool: extract memories from text (LLM candidates -> noise filter -> fingerprint dedup -> auto/pending; scoped keys write to authorized space, root/local defaults to default)".into(),
        "artifact_create" =>
            "Shutong tool: create artifact (versioned from v1; global cross-space without space column, unavailable to scoped keys)".into(),
        "artifact_update" =>
            "Shutong tool: update artifact (writes new version = latest + 1; global cross-space without space column, unavailable to scoped keys)".into(),
        "queue_add" =>
            "Shutong tool: enqueue background job (global cross-space ops; unavailable to scoped keys, root/local only; rerun failed jobs via UI Jobs page)".into(),
        "ingest_corpus" =>
            "Shutong tool: ingest corpus directory (batch scan corpus/inbox on kernel host; unavailable to scoped keys, root/local only)".into(),
        _ => format!("Shutong tool: {name}"),
    }
}

/// inputSchema 第三列即真 JSON Schema（含 example 附加键），直接解析上架。
/// full 档=全表（顺序同 TOOLS）；core 档只留 CORE_PROFILE_TOOLS 八件（顺序同 TOOLS）。
pub fn tools_catalog_for(profile: &str) -> Value {
    let mut tools: Vec<Value> = TOOLS.iter().map(|(name, _ep, schema)| {
        json!({"name": name, "description": tool_description(name),
               "inputSchema": serde_json::from_str::<Value>(schema)
                   .unwrap_or(json!({"type": "object"}))})
    }).collect();
    if profile_norm(Some(profile)) == "core" {
        tools.retain(|t| CORE_PROFILE_TOOLS.contains(&t["name"].as_str().unwrap_or_default()));
    }
    serde_json::Value::Array(tools)
}

/// 无参 tools_catalog 恒=全表（53 锁不动；core 档必须显式走 tools_catalog_for("core")）
pub fn tools_catalog() -> Value {
    tools_catalog_for("full")
}

fn urlencode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// MCP 身份透传——ST_MCP_KEY/ST_MCP_USER 随请求发身份头（内核侧 key→身份解析，
/// 远程部署时该身份即受 {role, spaces} 约束）；ST_MCP_SPACE 给知识面端点追加空间过滤。
fn mcp_identity() -> &'static (String, String, String) {
    static ID: std::sync::OnceLock<(String, String, String)> = std::sync::OnceLock::new();
    ID.get_or_init(|| (
        std::env::var("ST_MCP_KEY").unwrap_or_default(),
        std::env::var("ST_MCP_USER").unwrap_or_default(),
        std::env::var("ST_MCP_SPACE").unwrap_or_default(),
    ))
}

/// 全链路鉴权——stdio 侧凭据取 ST_SHUTONG_TOKEN/ST_MCP_KEY 环境变量；
/// kernel /mcp 侧由调用方显式传入原始凭据头值。
fn mcp_env_auth() -> Option<String> {
    std::env::var("ST_SHUTONG_TOKEN").ok().filter(|t| !t.is_empty())
        .or_else(|| std::env::var("ST_MCP_KEY").ok().filter(|t| !t.is_empty()))
        // 远程薄客户端——环境变量缺席时回落 client.json 身份 key
        .or_else(|| client_config().and_then(|c| c.key).filter(|t| !t.is_empty()))
}

// ═══ ：远程薄客户端——client.json（st-cli connect 产物）═══
// 纯客户端机器配置：{base, key, user, role, spaces, space}，0600。
// 记忆不落本地（薄壳直连远端），模型由客户端宿主自带。
#[allow(dead_code)] // 仅供测试或独立二进制使用。
pub struct ClientConfig { pub base: String, pub key: Option<String>, #[allow(dead_code)] pub space: Option<String> }

/// G1 同款（M2 一致性修正 ）：client.json 路径解析——ST_CLIENT_CONFIG 显式
/// 钉定最高优先（显式意志不动）；隔离态（ST_HOME 落系统临时目录树）→ $ST_HOME/.client.json
/// （黑盒/测试形态绝不触碰真实 ~/.shutong）；默认部署形态 → $HOME/.shutong/client.json。
pub fn client_config_path() -> std::path::PathBuf {
    let explicit = std::env::var("ST_CLIENT_CONFIG").ok();
    let st_home = std::env::var("ST_HOME").ok();
    let class = shutong_home::classify_current_st_home_default();
    shutong_home::client_config_path(
        explicit.as_deref(),
        st_home.as_deref().filter(|s| !s.is_empty()),
        class,
        std::env::var_os("HOME").as_deref(),
    )
}

// ═══ ST_HOME 隔离域判定 + client.json 路径派生（共享纯策略见 crate:shared:home_policy）═══
// 内核、CLI、MCP 三端统一使用 DEFAULT_EXTRA_TEMP_ROOTS + temp_dir 双通道规则。
#[cfg(test)]
fn st_home_isolated_lexical_local(st_home: Option<&str>, cwd: &std::path::Path,
    temp_root: &std::path::Path) -> bool {
    shutong_home::classify_st_home_default_lexical(st_home, cwd, temp_root)
        .is_isolated()
}

#[cfg(test)]
fn client_config_path_derived(st_home: Option<&str>, isolated: bool,
    home: Option<&std::ffi::OsStr>) -> std::path::PathBuf {
    let class = if isolated {
        shutong_home::HomeClassification::IsolatedTemp
    } else {
        shutong_home::HomeClassification::ExplicitHome
    };
    shutong_home::client_config_path(None, st_home, class, home)
}

pub fn client_config() -> Option<ClientConfig> {
    let v: Value = serde_json::from_str(
        &std::fs::read_to_string(client_config_path()).ok()?).ok()?;
    let base = v["base"].as_str()?.trim_end_matches('/').to_string();
    if base.is_empty() { return None }
    Some(ClientConfig {
        key: v["key"].as_str().map(str::to_string).filter(|k| !k.is_empty()),
        space: v["space"].as_str().map(str::to_string).filter(|s| !s.is_empty()),
        base,
    })
}

/// 远程桥接调用：原样 JSON-RPC POST {base}/mcp（kernel 无状态实现，纯 JSON 应答）。
/// 供 st-mcp stdio 桥接模式使用；返回 JSON-RPC 应答行（错误时构造 error 响应）。
/// 档位随转发头传递——core 时加 x-st-mcp-profile: core，主机端归一后双面生效；
/// 旧三参签名保留（st-cli mcp 通道既有调用零变化，恒 full 档）。
#[allow(dead_code)] // 仅供测试或独立二进制使用。
pub fn mcp_bridge_call(base: &str, key: Option<&str>, line: &str) -> String {
    mcp_bridge_call_with_profile(base, key, "full", line)
}

#[allow(dead_code)] // U2：st-mcp 桥接模式引用的活代码（lib 编译单元画像误报）
pub fn mcp_bridge_call_with_profile(base: &str, key: Option<&str>, profile: &str, line: &str) -> String {
    // 统一收口（180s 键；stdio 桥进程无 runtime，build 失败兜底在 helper 内）
    let client = bridge_client(180);
    let mut req = client.post(format!("{base}/mcp"))
        .header("Content-Type", "application/json")
        .header("Accept", "application/json");
    if let Some(k) = key.filter(|k| !k.is_empty()) { req = req.header("x-shutong-key", k); }
    // core 档随转发头传递（归一后仅 core 加头，full 缺省零头零变化）
    if profile_norm(Some(profile)) == "core" { req = req.header("x-st-mcp-profile", "core"); }
    match req.body(line.to_string()).send() {
        Ok(r) => {
            let status = r.status().as_u16();
            let body = r.text().unwrap_or_default();
            if status == 202 || body.trim().is_empty() {
                // notifications/* 无须应答——桥接侧也不输出
                return String::new()
            }
            if status != 200 { return rpc_error(line, &format!("远端 {status}: {}", body.chars().take(200).collect::<String>())); }
            body.trim().to_string()
        }
        Err(e) => rpc_error(line, &format!("远端不可达（{base}）: {e}")),
    }
}

#[allow(dead_code)] // 仅供测试或独立二进制使用。
fn rpc_error(req_line: &str, msg: &str) -> String {
    let id = serde_json::from_str::<Value>(req_line).ok()
        .and_then(|v| v.get("id").cloned()).unwrap_or(Value::Null);
    serde_json::json!({"jsonrpc":"2.0","id":id,"error":{"code":-32000,"message":msg}}).to_string()
}

/// JSON-RPC 分发（可带凭据头值；None 时回退环境变量）
#[allow(dead_code)]
pub fn mcp_dispatch_auth(base: &str, req: &Value, auth: Option<&str>) -> Option<Value> {
    let auth = auth.map(str::to_string).or_else(mcp_env_auth);
    AUTH_OVERRIDE.with(|c| *c.borrow_mut() = auth);
    let out = mcp_dispatch(base, req);
    AUTH_OVERRIDE.with(|c| *c.borrow_mut() = None);
    out
}
thread_local! {
    static AUTH_OVERRIDE: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

// ═══ ：远程身份作用域（kernel /mcp 身份 key 调用时由分发层注入）═══
// 强制集中单点：viewer 只读按工具端点分类，知识面空间注入/拒绝在 call_kernel。
// SCOPE_USER 随身份作用域携带身份 user 名——
// remember 工具分发时随体注入 scope_owner（端点解析 owner=身份名，作者溯源）。
thread_local! {
    static SPACE_FORCE: std::cell::RefCell<Option<Vec<String>>> = const { std::cell::RefCell::new(None) };
    static READONLY_ONLY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static SCOPE_USER: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

// 跨 bin 共享：以下三符号仅 kernel /mcp 路径构造，st-cli/st-mcp 编译单元中不引用
#[allow(dead_code)]
pub struct DispatchScope {
    /// 内部分发凭据（kernel 侧用自身机器令牌执行，身份强制已在入口完成）
    pub auth: String,
    /// viewer 身份 → 只读工具面
    pub readonly: bool,
    /// 身份空间白名单（None/* = 不限）；知识面请求注入/校验 space
    pub force_spaces: Option<Vec<String>>,
    /// 身份 user 名（owner 作者溯源；None=root 轨/通配——不注入零变化）
    pub owner_user: Option<String>,
}

/// 只读 POST 端点（查询/分析类）；GET 一律只读。viewer 可调用集 = GET + 此清单。
const READONLY_POST: &[&str] = &[
    "/api/search", "/api/graph_search", "/api/wiki_read", "/api/claims_check",
    "/api/v2/links/suggest", "/api/v2/context/pack", "/api/v2/search",
    // viewer 会话回流——上传调用方自有会话不属知识面变更（SPACE_EXEMPT 同判），
    // 远端 Stop 钩子经本面上传，否则薄客户端 viewer 身份会话永不入库（静默失败实锤）
    "/api/session_upload",
];

pub fn tool_endpoint_readonly(ep: &str) -> bool {
    match ep.split_once(' ') {
        Some(("GET", _)) => true,
        Some((_, path)) => READONLY_POST.contains(&path),
        None => false,
    }
}

/// 空间闸：白名单为空 → 拒（身份未配置空间）；未指定 → 注入首个允许空间；
/// 指定但不在白名单 → 拒（明示允许集）
fn space_gate(requested: &str, allowed: &[String]) -> Result<String, String> {
    if allowed.is_empty() {
        return Err("该身份未配置可访问空间，知识面工具不可用".into());
    }
    if requested.is_empty() {
        return Ok(allowed.first().cloned().unwrap_or_default());
    }
    if allowed.iter().any(|s| s == requested) { return Ok(requested.to_string()) }
    Err(format!("空间 {requested} 不在该身份可访问范围（允许: {}）", allowed.join(",")))
}

/// GET 读面多空间 dispatch 闸——space_gate 多空间版（仅 GET 注入用）。
/// 逐段校验白名单（dispatch 层与单值版同判据，不做 shared 并入——shared 由端点侧
/// 授权集语义处理）；任一段越权整体 Err（文案同单值版，指名越权段）；缺省（空串/
/// 全空段）→ 全授权集；去重保序。POST 写面继续用单值版 space_gate（写目标必须
/// 单空间，零变化锚）。
fn space_gate_multi(requested: &str, allowed: &[String]) -> Result<Vec<String>, String> {
    if allowed.is_empty() {
        return Err("该身份未配置可访问空间，知识面工具不可用".into());
    }
    let segs: Vec<String> = requested.split(',').map(str::trim)
        .filter(|s| !s.is_empty()).map(str::to_string).collect();
    if segs.is_empty() { return Ok(allowed.to_vec()); }
    let mut out: Vec<String> = Vec::new();
    for s in segs {
        if out.iter().any(|x| x == &s) { continue; }
        if allowed.iter().any(|a| a == &s) { out.push(s); }
        else {
            return Err(format!("空间 {s} 不在该身份可访问范围（允许: {}）", allowed.join(",")));
        }
    }
    Ok(out)
}

#[allow(dead_code)]
pub fn mcp_dispatch_scoped(base: &str, req: &Value, scope: DispatchScope) -> Option<Value> {
    AUTH_OVERRIDE.with(|c| *c.borrow_mut() = Some(scope.auth));
    SPACE_FORCE.with(|c| *c.borrow_mut() = scope.force_spaces);
    READONLY_ONLY.with(|c| c.set(scope.readonly));
    SCOPE_USER.with(|c| *c.borrow_mut() = scope.owner_user);
    // 0.6.65panic 安全——guard 析构必清 thread-local，
    // 防残留污染 spawn_blocking 池线程上的后续非身份请求
    struct ScopeGuard;
    impl Drop for ScopeGuard {
        fn drop(&mut self) {
            AUTH_OVERRIDE.with(|c| *c.borrow_mut() = None);
            SPACE_FORCE.with(|c| *c.borrow_mut() = None);
            READONLY_ONLY.with(|c| c.set(false));
            SCOPE_USER.with(|c| *c.borrow_mut() = None);
        }
    }
    let _g = ScopeGuard;
    mcp_dispatch(base, req)
}

// ═══ ：身份空间强制改按工具名显式分类 ═══
// 旧 knowledge_surface 按 path 子串判定漏了一批无空间语义的端点
// （fs_find/recall_evidence/memory_graph/graph_search/crystals/briefing 全库查询），
// viewer/editor 的空间隔离可被这些工具绕过。
// 三清单显式分类——**知识面工具必须显式归类其一**（SCOPED 注入 space /
// UNSUPPORTED 拒），无空间语义的写/运维工具归 EXEMPT；FAMILY 完备性测试断言三清单
// 互斥并集 = TOOLS 全表，新增工具漏配分类即测试失败（claims_check/list_pending/
// list_flags/wiki_read 曾是 修复的遗漏项对象，跨空间可读——H6 漏配复发防护）。
/// 端点消费 space 参数的知识面工具——space_gate 注入/校验后放行。
/// H6 四工具入列：claims_check/list_pending_memories/list_flags（wiki_read 见下方
/// 移出）——dispatch 层注入 space 参数；对应端点的 space 过滤在内核侧
/// （lib.rs/api_native 各 handler）。
/// 五写工具自 EXEMPT 移入——跨空间写一律拒：
/// memory_link（src/dst 记忆空间 ∈ scope_spaces）/write_document（目标卷空间 ∈
/// scope_spaces）/improve_memory（目标记忆空间 ∈ scope_spaces）/doc_link_supplement
///（child/parent 卷空间 ∈ scope_spaces）/add_document（新卷落注入 space + kb 覆写
/// 先例卷空间 ∈ scope_spaces）。scope_spaces=授权集整集，随 POST 体注入（见 call_kernel）。
/// 六治理工具自 EXEMPT 移入：
/// forget_stale_memories（候选集按授权空间过滤）/adjudicate（建单授权集闸）/
/// adjudicate_apply（执行 tx 内校验，MCP 面经 review/act kind=flag 入口校验）/
/// adjudicate_plans（GET 注入 space，端点按 mem_a/mem_b 空间过滤）/resolve_flag
///（mem_ids 逐 id 校验）/resolve_pending_memory（行归属校验+转正透传 space_id）。
/// 端点侧实现见 api_mem.rs 域（adjudicate_plans 在 lib.rs X1 域）。
/// upload_session/import_session 自 EXEMPT 移入——
/// 会话写入落库空间透传（身份作用域 dispatch 注入 space+scope_spaces，端点
/// session_write_space 消费 → chunks.space_id 落授权空间；原落列缺省 default）。
/// upload_session 保留 READONLY_POST（viewer 会话回流=写自己空间，语义不变）；
/// import_session 本就非 READONLY_POST（editor 及以上）。
/// extract_memories 自 EXEMPT 移入——萃取落库空间
/// 透传（dispatch 注入 space+scope_spaces，端点 session_write_space 消费 →
/// pending 行 space_id 与 auto 转正记忆/镜像/outbox/真相源四处落授权空间；原硬
/// 编码 default——身份萃取被拖回公共区，审计遗留三例外收口）。
const SPACE_SCOPED_TOOLS: &[&str] = &[
    "search_work_memory", "recall_memory", "memories_recent", "entity_search", "context_pack",
    "context_bundle",  // 0.6.150：远端 SessionStart 钩子上下文（GET，同 context_pack 空间语义）
    // 变更影响面——命中记忆按授权空间过滤，挂票限授权空间内的记忆
    "impact_scan",
    "claims_check", "list_pending_memories", "list_flags",
    // remember 归 SCOPED——写入落在身份授权空间（原 EXEMPT 硬写 default，
    // 受域 editor 的记忆穿透到 default 空间）
    "remember",
    // （审计 ）：memory_relation_suggest 从 EXEMPT 移入 SCOPED——建议召回面
    //（向量近邻+共现）按 space 收口堵跨空间泄漏；dispatch 层注入 space 参数，
    // 端点侧配套过滤（召回候选按 space 过滤）由 票负责
    "memory_relation_suggest",
    // 写工具自 EXEMPT 移入（详见上方注释）
    "memory_link", "write_document", "improve_memory", "doc_link_supplement", "add_document",
    // 治理面六工具自 EXEMPT 移入（详见上方注释）
    "forget_stale_memories", "adjudicate", "adjudicate_apply",
    "adjudicate_plans", "resolve_flag", "resolve_pending_memory",
    // 会话写入工具自 EXEMPT 移入（详见上方注释）
    "upload_session", "import_session",
    // 萃取写入工具自 EXEMPT 移入（详见上方注释）
    "extract_memories",
    // Session V2 Phase 2A：结构化会话消息级全文检索（GET 只读 + 空间隔离）
    "search_sessions",
];
/// 端点无空间语义（全库查询/聚合）——身份作用域内直接拒（viewer/editor 同拒；
/// 跨空间读与跨空间写都不给），消息明示原因。知识面工具必须显式归类 SCOPED/UNSUPPORTED 其一。
/// wiki_read 自 SCOPED 移入——wiki 页无空间维度
/// （跨空间全局层），原「dispatch 注入 space 但端点不消费」=身份可读任意 wiki 全文
/// （黑盒观测表明BETA-WIKI-SECRET 全文外泄）。list_crystals 本就在列（黑盒对照已验拒）。
/// 六个工具自 EXEMPT 移入——
/// wiki_list/related_entities/ontology_read/artifacts_list：跨空间全局层列举面
/// （wiki 页清单/图谱桥实体/本体词表/产物清单+wiki 虚拟条目均无空间维度），
/// wiki_read 先例同语义，身份定性拒（受限身份实测全库索引/清单泄漏）；
/// queue_jobs/skill_report：运维面无空间归属（jobs/skills 表无空间列，progress
/// 文本/技能正文可含他空间内容），无过滤锚 → 整面拒。
/// 四个工具自 EXEMPT 移入——
/// artifact_create/artifact_update：artifacts 表无空间列（D3 方案 a 同款定性），
/// 与 artifacts_list（I2 已拒）对称——「身份能写不能读」的不对称就此关闭；
/// queue_add/ingest_corpus：全局队列运维/内核机路径摄取属 root 运维域
/// （jobs 实例级无空间归属；corpus/inbox 批量入库跨空间），session_autoimport
/// I4 先例同定性。取舍：留 EXEMPT 则 /mcp 身份经机器令牌直达内核 handler（守卫
/// 对机器令牌不触发）=身份可用性假拒，故必须移 UNSUPPORTED 与 handler 守卫双面同拒。
const SPACE_UNSUPPORTED_TOOLS: &[&str] = &[
    "graph_search", "recall_with_evidence", "evolve_chain", "fs_find", "fs_write",
    "list_crystals", "get_briefing", "topics_list", "wiki_read",
    "wiki_list", "related_entities", "ontology_read", "artifacts_list",
    "queue_jobs", "skill_report",
    "artifact_create", "artifact_update", "queue_add", "ingest_corpus",
    // wiki_gen/wiki_topics 入列——wiki 页与主题投影
    // 均无空间维度（跨空间全局层，wiki_read/wiki_list 先例同语义；wiki_gen 虽是写
    // 但落点为主机 wiki 目录全局层，artifact_create「无空间列写→身份拒」同定性），
    // 身份作用域内拒；st-cli 远端通道恒走机器 cli_token（root 轨）不受影响。
    "wiki_gen", "wiki_topics",
];
/// 空间闸不适用的工具（写操作/运维/会话/队列/工件面）——豁免清单，仅作完备性收口，
/// 不参与 dispatch 判定。
/// 原注释「wiki_list/related_entities 是否并入
/// UNSUPPORTED 属 H6 复诊范围」此处定案——已移入（见 UNSUPPORTED 清单注释）；
/// queue_jobs/skill_report 同移入（无空间归属整面拒）。queue_status/kg_stats 留本清单：
/// 保留可用 + 身份下响应裁剪（ops_face_identity_trim：纯全局数字留、跨空间聚合剥）。
/// 六治理工具自本清单移入 SCOPED（ 台账
/// 「治理/运维面空间语义不适用或收口成本另立票」遗留清偿——治理面空间化落地后
/// dispatch 注入 space/scope_spaces，端点侧收口见 SPACE_SCOPED_TOOLS 注释）。
/// upload_session/import_session 自本清单移入 SCOPED
///（会话写入落库空间透传）；scan_sessions/session_search 留本清单——无空间语义，
/// 身份收口走响应脱敏（ops_face_identity_trim scan 臂：file 字段剥目录前缀只留
/// 文件名，tool 过滤语义保持；root/本机全路径零变化）。
/// 台账「本清单余下写工具空间语义不适用
/// 或收口成本另立票」此处清偿完毕——extract_memories 移入 SCOPED（萃取落授权
/// 空间）；artifact_create/artifact_update/queue_add/ingest_corpus 移入
/// UNSUPPORTED（与 handler 守卫双面同拒）。清单终态仅剩纯脱敏/裁剪面：
/// scan_sessions/session_search（脱敏）、queue_status/kg_stats（裁剪）与无空间
/// 语义的 follow_up。
#[allow(dead_code)] // T5：仅测试（完备性断言）引用的活清单——st-mcp/st-cli bin 编译单元误报
const SPACE_EXEMPT_TOOLS: &[&str] = &[
    "scan_sessions", "session_search",
    "queue_status",
    "kg_stats", "follow_up",
];

/// 运维面「最小暴露」身份裁剪——仅身份作用域内调用
/// （root/本机/owner-* 全空间身份 force=None 与 root 同轨，不裁剪）：
/// queue_status：剥 `recent`（全库 extraction_queue 流水的 source_ref 文件名，
/// 表无空间列不可按授权集过滤，存在级泄漏）；四态计数/total 为纯全局运维数字保留；
/// kg_stats：剥六项跨空间聚合计数（memories/entities/relations/corpus_files/
/// crystals/open_flags——各表无空间归属列可过滤或聚合口径跨空间）；
/// queries/llm/backend/version 为纯全局运维数字保留。
/// 两个调用点同源：/mcp dispatch（call_kernel 响应后）与 /api/stats handler
/// （身份直连 HTTP 面，identity_api_allowed 白名单可达）——单一函数防两端口径漂移。
/// scan_sessions/session_search（同端点 GET /api/
/// session_scan，留 EXEMPT——无空间语义）增脱敏臂：响应数组 file 字段剥目录前缀
/// 只留文件名（宿主 $HOME 路径外泄面，受限身份观测表明/Users/...——「群聊不暴露
/// 本地路径」红线同族）；tool/size/mtime 保留（tool 过滤语义保持）。该端点不在
/// identity_api_allowed GET 白名单（身份 key 直连 403），唯一身份可达面即本 dispatch
/// 层——单点收口即全覆盖；root/本机（identity_scoped=false）全路径零变化。
pub fn ops_face_identity_trim(name: &str, v: &mut Value) {
    // scan 双名同臂——数组形态逐元素剥 file 目录前缀；错误对象/非数组形态早退
    if name == "scan_sessions" || name == "session_search" {
        if let Some(arr) = v.as_array_mut() {
            for e in arr.iter_mut() {
                if let Some(f) = e.get("file").and_then(|x| x.as_str()).map(str::to_string) {
                    if let Some(base) = std::path::Path::new(&f).file_name() {
                        e["file"] = json!(base.to_string_lossy());
                    }
                }
                if let Some(obj) = e.as_object_mut() {
                    obj.remove("cwd");
                }
            }
        }
        return;
    }
    let Some(o) = v.as_object_mut() else { return }; // 错误/数组形态不动
    match name {
        "queue_status" => { o.remove("recent"); }
        "kg_stats" => {
            for k in ["memories", "entities", "relations", "corpus_files",
                      "crystals", "open_flags"] { o.remove(k); }
        }
        _ => {}
    }
}

/// 404 应答 → 错误 JSON（LR-2 抽出纯函数）。内核对「资源不存在/路径误用」类
/// 同样回 404 + 可读 JSON 错误体（实测 fs_find op=cat 给目录路径 →
/// {"error":"cat 需要叶路径，如 /memories/{id}"}），桥层须透传真实指引；
/// 应答体为空/非 JSON/无非空 error 字符串（真未知端点/反代 HTML 错误页形态）
/// 才回落「未知端点: {path}」。
fn not_found_reply(path: &str, body: &str) -> Value {
    if let Some(msg) = serde_json::from_str::<Value>(body).ok()
        .and_then(|v| v.get("error").and_then(|e| e.as_str()).map(|s| s.to_string()))
        .filter(|s| !s.is_empty())
    {
        return json!({"error": msg});
    }
    json!({"error": format!("未知端点: {path}")})
}

// ═══ ：MCP 分发链 scope_caller 权威注入 ═══
// 为什么：/api/search handler 以 search_caller_of 四档取值落 query_log.user
//（身份名 → 体 scope_caller → 头 x-st-caller → "owner"）；MCP 分发链发给
// /api/search 的是内核回环请求、机器令牌形态——identity_principal_of=None
// 且无 x-st-caller 头，受限身份经 MCP 发起的检索与本机 MCP 工具检索
// 都会错记成 owner。U3 已在服务端预留体字段 scope_caller（第二档），此处
// 在分发层权威注入（与 scope_spaces/scope_owner 同信任模型：身份信息随体
// 携带、覆盖调用方自带值，不可伪造他调用方标签）。

/// 调用方标签纯函数——身份作用域 `mcp:<user>`；root 轨/空串 `mcp:root`。
pub fn scope_caller_tag(owner_user: Option<&str>) -> String {
    match owner_user.filter(|s| !s.is_empty()) {
        Some(u) => format!("mcp:{u}"),
        None => "mcp:root".to_string(),
    }
}

/// / ：检索类工具（search_work_memory / graph_search / recall_with_evidence）
/// 分发时随体/查询串权威注入 scope_caller（args 非对象不 panic、零变化；覆盖调用方自带值）。
fn inject_scope_caller(name: &str, args: &mut serde_json::Value, owner_user: Option<&str>) {
    if !matches!(name, "search_work_memory" | "graph_search" | "recall_with_evidence") { return; }
    if let Some(o) = args.as_object_mut() {
        o.insert("scope_caller".to_string(), json!(scope_caller_tag(owner_user)));
    }
}

/// 工具调用 → 内核 HTTP（阻塞客户端；kernel 侧调用须包 spawn_blocking）。
pub fn call_kernel(base: &str, name: &str, args: &Value) -> Value {
    let ep = match TOOLS.iter().find(|t| t.0 == name) { Some(t) => t.1, None => {
        return json!({"error": format!("未知工具: {name}")});
    }};
    // core 档闸——档外工具在分发层即拒（不发 HTTP；文案即契约，测试精确锚定）
    if profile_norm(mcp_profile().as_deref()) == "core" && !CORE_PROFILE_TOOLS.contains(&name) {
        return json!({"error": "该工具不在 core 档，需 full 档"});
    }
    // viewer 身份 → 写工具拒于分发层（tools/list 仍可见全表，调用时明示）
    if READONLY_ONLY.with(|c| c.get()) && !tool_endpoint_readonly(ep) {
        return json!({"error": format!("只读身份不可调用写工具: {name}")});
    }
    let (method, path) = ep.split_once(' ').unwrap_or(("GET", "/api/stats"));
    let (mkey, muser, mspace) = mcp_identity();
    let knowledge_surface = path.contains("/api/memories") || path.contains("/api/v2/search")
        || path.contains("/api/search") || path.contains("/api/graph");
    let mut args = args.clone();
    // 检索来源标记——search_work_memory 随体权威注入 scope_caller（内核
    // 回环请求机器令牌形态，身份信息只能随体携带；SCOPE_USER=身份 user 名，
    // root 轨 None→mcp:root）。放在各提前返回闸（未知工具/core 档/只读）之后、
    // 发请求之前：被闸拒绝的请求不发 HTTP 也不落标。
    inject_scope_caller(name, &mut args, SCOPE_USER.with(|c| c.borrow().clone()).as_deref());
    // 身份空间强制改按工具名显式分类（path 子串判定已废弃——
    // 漏判 fs_find/recall_evidence/graph_search 等无空间端点曾致跨空间绕过）
    let forced = SPACE_FORCE.with(|c| c.borrow().clone());
    // 身份作用域标记（owner-* 全空间身份 force=None 与 root 同轨，
    // 不裁剪）——供响应阶段的运维面裁剪（ops_face_identity_trim）使用
    let identity_scoped = forced.is_some();
    if let Some(allowed) = forced {
        if SPACE_UNSUPPORTED_TOOLS.contains(&name) {
            return json!({"error": format!(
                "工具 {name} 暂不支持空间隔离（全库查询），身份作用域内不可用")});
        }
        if SPACE_SCOPED_TOOLS.contains(&name) {
            let requested = args.get("space").and_then(|v| v.as_str()).unwrap_or("");
            let eff_requested = if name == "search_sessions" && requested.trim() == "all" {
                ""
            } else {
                requested
            };
            // GET 读面切多空间闸——缺省（调用方未带 space）注入
            // 全授权集逗号串（端点消费端 G4 多空间化配套，清偿 GET 面只注入首空间
            // 的 O-4 取舍）；显式逗号串逐段校验后原样注入；显式单值校验后单值
            // 注入（零变化锚）。POST 写面维持单值闸（写目标必须单空间，零变化）。
            let gated: Result<Vec<String>, String> = if method == "POST" {
                space_gate(requested, &allowed).map(|s| vec![s])
            } else {
                space_gate_multi(eff_requested, &allowed)
            };
            match gated {
                Ok(spaces) if !spaces.is_empty() => {
                    // upload_session 未显式传 space 且带 cwd 时，不把首个授权空间
                    // 硬写进 args["space"]，改留空并携带 scope_spaces 给端点按 cwd 路由解析
                    // （命中且在授权集内则落目标空间，否则静默回落 allowed[0]；无 cwd 时保持一致）。
                    let defer_upload_route = name == "upload_session"
                        && requested.trim().is_empty()
                        && args.get("cwd").and_then(|v| v.as_str()).map_or(false, |s| !s.trim().is_empty());
                    if !defer_upload_route {
                        args["space"] = json!(spaces.join(","));
                    }
                    // POST 写面另注入授权集整集——端点按
                    // scope_spaces 校验目标对象空间（memory_link src/dst、write_document
                    // 目标卷、improve 目标记忆、doc_supplement child/parent、add_document
                    // 覆写先例卷）。注入在 space_gate 校验后覆盖调用方自带值（权威集，
                    // 不可伪造放宽；root/机器令牌直调不走本分支，端点对该参数零信任要求
                    // 仅自限不提权）。
                    if method == "POST" { args["scope_spaces"] = json!(allowed); }
                    // GET 查询面同样携带授权集（逗号串）——
                    // context_bundle 端点消费该参数逐段收口（规则栈仅 space 层/简报
                    // 按空间渲染，global/owner 层与全局洞察省略）；其余 GET 端点不识
                    // 别该参数自然忽略。与 POST 同理：权威注入覆盖调用方自带值，
                    // 只可能收窄不可能放宽（原「GET 查询面无消费方」随此处翻案）。
                    else { args["scope_spaces"] = json!(allowed.join(",")); }
                    // remember 另注入身份 user 名——
                    // 端点以 scope_owner 解析 owner=身份名（机器令牌到达端点
                    // identity_principal_of=None，身份信息只能随体携带，与 scope_spaces
                    // 同信任模型：注入在 space_gate 校验后权威覆盖调用方自带值）。
                    // 仅 remember 消费该参数（其余工具注入即冗余字段，从窄）。
                    if name == "remember" {
                        if let Some(u) = SCOPE_USER.with(|c| c.borrow().clone()) {
                            args["scope_owner"] = json!(u);
                        }
                    }
                    // context_bundle 的 agent_id 在身份作用域内剥离——HTTP 直连
                    // 路径 handler 已强制本人档案，MCP 内部分发路径
                    //（机器令牌，handler 无从辨身份）在此对齐，防身份 key 持有者经
                    // agent_id 枚举他人 role/spaces 档案
                    if name == "context_bundle" {
                        if let Some(o) = args.as_object_mut() { o.remove("agent_id"); }
                    }
                }
                Ok(_) => return json!({"error": "该身份未配置可访问空间，知识面工具不可用"}),
                Err(e) => return json!({"error": e}),
            }
        }
    } else if !mspace.is_empty() && knowledge_surface && method == "POST" {
        if args.get("space").is_none() { args["space"] = json!(mspace); }
    }
    let mut url = if method == "GET" {
        // 字符串参数裸序列化（v.to_string 会带 JSON 引号，服务端收到 %22…%22 匹配不上）
        // 参数名同样 urlencode——裸拼 k 时名称含 &/=/? 可注入重复
        // 参数（如 {"a&admin":"1"} 拼出 a&admin=1）
        let mut qs: Vec<String> = args.as_object().map(|o| o.iter()
            .map(|(k, v)| {
                let sv = if let Some(s) = v.as_str() { s.to_string() } else { v.to_string() };
                format!("{}={}", urlencode(k), urlencode(&sv))
            }).collect())
            .unwrap_or_default();
        if !mspace.is_empty() && knowledge_surface && !qs.iter().any(|q| q.starts_with("space=")) {
            qs.push(format!("space={}", urlencode(mspace)));
        }
        if qs.is_empty() { format!("{base}{path}") } else { format!("{base}{path}?{}", qs.join("&")) }
    } else { format!("{base}{path}") };
    let _ = &mut url;
    // 统一收口（120s 键）
    let client = bridge_client(120);
    let mut req = if method == "POST" { client.post(&url).json(&args) } else { client.get(&url) };
    if !mkey.is_empty() { req = req.header("x-shutong-key", mkey); }
    if !muser.is_empty() { req = req.header("remote-user", muser); }
    // 全链路鉴权——/mcp 内部分发转发或环境变量凭据
    if let Some(a) = AUTH_OVERRIDE.with(|c| c.borrow().clone()) {
        if a.starts_with("Bearer ") { req = req.header("Authorization", &a); }
        else { req = req.header("x-shutong-key", &a); }
    } else if let Some(a) = mcp_env_auth() {
        req = req.header("x-shutong-key", &a);
    }
    let resp = req.send();
    let mut out = match resp {
        Ok(r) => {
            let status = r.status().as_u16();
            let body = r.text().unwrap_or_default();
            if status == 404 { not_found_reply(path, &body) }
            else { serde_json::from_str(&body).unwrap_or(json!({"raw": body})) }
        }
        Err(e) => json!({"error": format!("内核不可达: {e}")}),
    };
    // 身份作用域内运维面裁剪（queue_status/kg_stats 纯全局
    // 数字保留、跨空间聚合/文件名流水剥除；root/本机 identity_scoped=false 零变化）
    if identity_scoped { ops_face_identity_trim(name, &mut out); }
    out
}

/// M1a：MCP 协议版本诚实协商。真实水位=2025-03-26（2024-11-05 方法核心+Streamable
/// HTTP POST 传输；GET 405/无 session 为规范允许形态）。请求版本在支持集内→回显
/// （逐版本兼容）；不在集内（含未知新版本/字面量 auto）→回落 2025-03-26，让客户端
/// 正确降级到共同子集，而非回显垃圾值掩盖真实水位。
pub(crate) const MCP_PROTOCOL_LATEST: &str = "2025-03-26";
pub(crate) fn negotiate_protocol_version(requested: Option<&str>) -> String {
    match requested {
        Some(v) if v == "2024-11-05" || v == MCP_PROTOCOL_LATEST => v.to_string(),
        _ => MCP_PROTOCOL_LATEST.to_string(),
    }
}

/// JSON-RPC 统一分发：stdio 逐行调用；kernel /mcp 整包调用。
/// 返回 Some(应答 JSON-RPC 包) / None（通知或无须应答）。
pub fn mcp_dispatch(base: &str, req: &Value) -> Option<Value> {
    let id = req.get("id").cloned();
    let method = req["method"].as_str().unwrap_or_default().to_string();
    let reply = |result: Value| Some(json!({"jsonrpc":"2.0","id":id,"result":result}));
    match method.as_str() {
        "initialize" => {
            // M1a：诚实版本协商——支持集内回显，否则回落真实水位（见 negotiate_protocol_version）
            // （G-14 附）：version 第三版本源单源化——env!(CARGO_PKG_VERSION) 随 Cargo.toml 走
            let pv = negotiate_protocol_version(req["params"]["protocolVersion"].as_str());
            reply(json!({"protocolVersion": pv, "capabilities":{"tools":{}},
                "serverInfo":{"name":"shutong-st-mcp","version":env!("CARGO_PKG_VERSION")}}))
        }
        "notifications/initialized" | "notifications/cancelled" => None,
        // tools/list 按当前档位出表（缺省 full=全表；core 档只出 8 件）。
        // 未设档位走无参 tools_catalog（51 锁的既有入口，保持为非测试构建的活代码）
        "tools/list" => reply(json!({"tools":
            match mcp_profile() { Some(p) => tools_catalog_for(&p), None => tools_catalog() }})),
        "tools/call" => {
            let name = req["params"]["name"].as_str().unwrap_or_default().to_string();
            let args = req["params"]["arguments"].clone();
            let out_json = call_kernel(base, &name, &args);
            let irr = out_json.get("error").is_some();
            reply(json!({
                "content":[{"type":"text","text": out_json.to_string()}],
                "isError": irr}))
        }
        "ping" => reply(json!({})),
        _ => id.as_ref().map(|_| json!({"jsonrpc":"2.0","id":id,
            "error":{"code":-32601,"message":"method not found"}})),
    }
}

#[cfg(test)]
mod r0_6_64_scope_tests {
    use super::*;

    #[test]
    fn readonly_classification() {
        // GET 一律只读
        assert!(tool_endpoint_readonly("GET /api/memories"));
        assert!(tool_endpoint_readonly("GET /api/graph"));
        // 只读 POST（查询/分析）
        assert!(tool_endpoint_readonly("POST /api/search"));
        assert!(tool_endpoint_readonly("POST /api/v2/search"));
        assert!(tool_endpoint_readonly("POST /api/claims_check"));
        // 写 POST 拒
        assert!(!tool_endpoint_readonly("POST /api/remember"));
        assert!(!tool_endpoint_readonly("POST /api/v2/fs"));
        assert!(tool_endpoint_readonly("POST /api/session_upload"), "0.6.150 起 viewer 可回流自有会话");
    }

    #[test]
    fn space_gate_inject_allow_deny() {
        let allowed = vec!["team".to_string(), "work".to_string()];
        // 未指定 → 注入首个允许空间
        assert_eq!(space_gate("", &allowed).unwrap(), "team");
        // 白名单内 → 原样保留
        assert_eq!(space_gate("work", &allowed).unwrap(), "work");
        // 白名单外 → 明示拒绝（带允许集）
        let err = space_gate("secret", &allowed).unwrap_err();
        assert!(err.contains("secret") && err.contains("team,work"));
    }

    #[test]
    fn client_config_roundtrip() {
        // ST_CLIENT_CONFIG 隔离（测试串行惯例 --test-threads=1）：Drop 守卫确保中途
        // panic 也不残留环境变量；无配置断言必须在 remove_var 之前执行，否则薄客户端
        // 本机 ~/.shutong/client.json 存在时会污染回落路径。
        struct ClientCfgGuard(Option<String>);
        impl Drop for ClientCfgGuard {
            fn drop(&mut self) {
                match &self.0 {
                    Some(v) => std::env::set_var("ST_CLIENT_CONFIG", v),
                    None => std::env::remove_var("ST_CLIENT_CONFIG"),
                }
            }
        }
        let _g = ClientCfgGuard(std::env::var("ST_CLIENT_CONFIG").ok());
        let tmp = std::env::temp_dir().join(format!("st_client_cfg_test_{}.json", std::process::id()));
        std::fs::write(&tmp, r#"{"base":"https://h.example.com/","key":"k1","space":"team"}"#).unwrap();
        std::env::set_var("ST_CLIENT_CONFIG", &tmp);
        let c = client_config().expect("client.json 应可解析");
        assert_eq!(c.base, "https://h.example.com"); // 尾斜杠剥除
        assert_eq!(c.key.as_deref(), Some("k1"));
        assert_eq!(c.space.as_deref(), Some("team"));
        let _ = std::fs::remove_file(&tmp);
        // 无配置 → None（不 panic；ST_CLIENT_CONFIG 仍指向已删除的 tmp，避免回落真实 HOME）
        assert!(client_config().is_none());
    }
}

/// M2 一致性修正项3：client.json 路径派生纯函数锚（G1 同款）——
/// 隔离域跟随 ST_HOME、生产三形态零变化。纯函数直测（无 env 依赖），lib/st-cli/
/// st-mcp 三编译单元通用；env 包装面的行为红绿在 lib.rs m2_g1_client_config_tests。
#[cfg(test)]
mod m2g1_client_config_derived_tests {
    use super::*;

    #[test]
    fn isolated_form_follows_st_home() {
        let p = client_config_path_derived(Some("/tmp/st-box/home"), true,
            Some(std::ffi::OsStr::new("/Users/someone")));
        assert_eq!(p, std::path::PathBuf::from("/tmp/st-box/home/.client.json"));
    }

    /// 生产三形态零变化锚：未设 ST_HOME / 仓库 data / App Support（均在临时树外）
    /// → $HOME/.shutong/client.json 保持一致。
    #[test]
    fn production_forms_anchor_unchanged() {
        let home = Some(std::ffi::OsStr::new("/Users/someone"));
        // 形态一：未设 ST_HOME（裸终端）
        assert_eq!(
            client_config_path_derived(None, false, home),
            std::path::PathBuf::from("/Users/someone/.shutong/client.json"));
        // 形态二：仓库 data（repo_layout 分支 set_var ST_HOME=仓库 data/）
        assert_eq!(
            client_config_path_derived(Some("/repo/shutong/data"), false, home),
            std::path::PathBuf::from("/Users/someone/.shutong/client.json"));
        // 形态三：打包壳 App Support 数据目录（prepare_persistent_data set_var）
        assert_eq!(
            client_config_path_derived(
                Some("/Users/someone/Library/Application Support/com.shutong.desktop"),
                false, home),
            std::path::PathBuf::from("/Users/someone/.shutong/client.json"));
        // HOME 缺失：维持原 unwrap_or_default 语义（相对路径 .shutong/client.json）
        assert_eq!(
            client_config_path_derived(None, false, None),
            std::path::PathBuf::from(".shutong/client.json"));
    }

    /// 隔离判据纯函数：临时树内=隔离；临时树外（生产 data 形态）≠隔离；未设=不隔离。
    #[test]
    fn isolation_predicate_lexical() {
        let cwd = std::path::Path::new("/repo/shutong/desktop");
        let tmp = std::path::Path::new("/var/folders/xx/T");
        // 临时树内绝对路径 → 隔离
        assert!(st_home_isolated_lexical_local(
            Some("/var/folders/xx/T/st-box/home"), std::path::Path::new("/"), tmp));
        // 临时树外（仓库 data）→ 非隔离
        assert!(!st_home_isolated_lexical_local(
            Some("/repo/shutong/data"), cwd, tmp));
        // 未设/空串 → 非隔离
        assert!(!st_home_isolated_lexical_local(None, cwd, tmp));
        assert!(!st_home_isolated_lexical_local(Some(""), cwd, tmp));
        // 相对路径按 cwd 解析后落在临时树内 → 隔离
        assert!(st_home_isolated_lexical_local(
            Some("box-home"), std::path::Path::new("/var/folders/xx/T"), tmp));
        // 前缀伪装（同根不同树）→ 非隔离（starts_with 逐段比较，非字符串前缀）
        assert!(!st_home_isolated_lexical_local(
            Some("/var/folders/xx/T attacker"), cwd, tmp));
        // 统一规则：MCP 与内核/CLI 一致识别 POSIX 临时根，正式路径保持非隔离
        for root in ["/tmp", "/private/tmp", "/var/tmp", "/private/var/tmp"] {
            assert!(st_home_isolated_lexical_local(Some(&format!("{root}/st-mcp-iso")), cwd, tmp),
                "MCP 须识别 {root} 为隔离域");
        }
        assert!(!st_home_isolated_lexical_local(Some("/tmp-other/st-mcp"), cwd, tmp));
        assert!(!st_home_isolated_lexical_local(
            Some("/Users/someone/Library/Application Support/com.shutong.desktop"), cwd, tmp));
    }
}

#[cfg(test)]
mod r0_6_65_review_fix_tests {
    use super::*;

    /// 知识面家族完备性：这些工具必须出现在 SCOPED（注入 space）或 UNSUPPORTED（拒）之一，
    /// 未来 TOOLS 表新增知识面工具漏配时此处失败
    #[test]
    fn knowledge_tools_fully_classified() {
        const FAMILY: &[&str] = &[
            "search_work_memory", "recall_memory", "memories_recent", "entity_search", "context_pack",
            "graph_search", "recall_with_evidence", "evolve_chain", "fs_find", "fs_write",
            "list_crystals", "get_briefing", "topics_list",
            "claims_check", "list_pending_memories", "list_flags", "wiki_read",
        ];
        for t in FAMILY {
            assert!(
                SPACE_SCOPED_TOOLS.contains(t) || SPACE_UNSUPPORTED_TOOLS.contains(t),
                "知识面工具 {t} 未分类（须入 SCOPED 或 UNSUPPORTED）"
            );
            // 两清单互斥
            assert!(!(SPACE_SCOPED_TOOLS.contains(t) && SPACE_UNSUPPORTED_TOOLS.contains(t)),
                "工具 {t} 双清单冲突");
        }
    }

    /// 空 allowed（身份未配空间）→ 拒绝而非静默不注入
    #[test]
    fn space_gate_empty_allowed_denies() {
        let err = space_gate("", &[]).unwrap_err();
        assert!(err.contains("未配置"));
        assert!(space_gate("any", &[]).is_err());
    }

    /// UNSUPPORTED 工具在身份作用域内被拒（call_kernel 分发层，真实走 TOOLS 表）
    #[test]
    fn unsupported_tools_denied_under_scope() {
        SPACE_FORCE.with(|c| *c.borrow_mut() = Some(vec!["default".into()]));
        READONLY_ONLY.with(|c| c.set(false));
        struct G;
        impl Drop for G { fn drop(&mut self) {
            SPACE_FORCE.with(|c| *c.borrow_mut() = None);
            READONLY_ONLY.with(|c| c.set(false));
        } }
        let _g = G;
        for name in ["fs_find", "graph_search", "recall_with_evidence", "list_crystals"] {
            let r = call_kernel("http://127.0.0.1:1", name, &json!({}));
            let msg = r["error"].as_str().unwrap_or_default();
            assert!(msg.contains("空间隔离"), "工具 {name} 应被拒，实际: {msg}");
        }
    }
}

/// MCP 协议版本诚实协商——纯函数直测 + initialize 分发接线断言。
/// 旧行为（回显任意请求值，含字面量 "auto"）在此必须翻案：未知值一律回落 2025-03-26。
#[cfg(test)]
mod protocol_negotiation_tests {
    use super::*;

    #[test]
    fn known_versions_echoed() {
        // 支持集内逐版本回显（两端各证一次）
        assert_eq!(negotiate_protocol_version(Some("2024-11-05")), "2024-11-05");
        assert_eq!(negotiate_protocol_version(Some(MCP_PROTOCOL_LATEST)), "2025-03-26");
    }

    #[test]
    fn unknown_versions_fall_back_to_latest() {
        // 未知新版本 / 字面量 auto / None → 回落真实水位 2025-03-26
        assert_eq!(negotiate_protocol_version(Some("2026-07-28")), MCP_PROTOCOL_LATEST);
        assert_eq!(negotiate_protocol_version(Some("auto")), MCP_PROTOCOL_LATEST);
        assert_eq!(negotiate_protocol_version(None), MCP_PROTOCOL_LATEST);
        // 大小写/空白等非规范形态也不回显
        assert_eq!(negotiate_protocol_version(Some("")), MCP_PROTOCOL_LATEST);
        assert_eq!(negotiate_protocol_version(Some("2025-03-26 ")), MCP_PROTOCOL_LATEST);
    }

    /// initialize 分发接线：应答 protocolVersion 必经协商函数（不再回显请求原值）
    #[test]
    fn initialize_dispatch_uses_negotiation() {
        let mk = |pv: Option<&str>| {
            let params = match pv { Some(v) => json!({"protocolVersion": v}), None => json!({}) };
            mcp_dispatch("http://127.0.0.1:1", &json!({
                "jsonrpc":"2.0","id":1,"method":"initialize","params":params})).unwrap()
        };
        // 支持集内回显
        assert_eq!(mk(Some("2024-11-05"))["result"]["protocolVersion"], "2024-11-05");
        // 未知版本与 auto 回落——旧行为会原样回显，此处即翻案断言
        assert_eq!(mk(Some("2026-07-28"))["result"]["protocolVersion"], MCP_PROTOCOL_LATEST);
        assert_eq!(mk(Some("auto"))["result"]["protocolVersion"], MCP_PROTOCOL_LATEST);
        // 缺省（无 protocolVersion 字段）回落 2025-03-26（旧缺省 2024-11-05，行为变化见票注）
        assert_eq!(mk(None)["result"]["protocolVersion"], MCP_PROTOCOL_LATEST);
    }

    /// （G-14 附，）：serverInfo version 第三版本源单源化——
    /// 恒 0.1.0 硬编码改 env!(CARGO_PKG_VERSION)（与 whoami server_version 同源，
    /// Cargo.toml bump 即生效， 已 bump ）。红=旧硬编码 0.1.0 两断言皆炸。
    #[test]
    fn initialize_serverinfo_version_tracks_crate() {
        let out = mcp_dispatch("http://127.0.0.1:1", &json!({
            "jsonrpc":"2.0","id":1,"method":"initialize","params":{}})).unwrap();
        let v = out["result"]["serverInfo"]["version"].as_str().unwrap_or_default();
        assert!(v.starts_with("0.6."), "serverInfo version 须随 crate 版本（Cargo.toml 单源）: {v}");
        assert_ne!(v, "0.1.0", "第三版本源硬编码 0.1.0 不得复燃: {v}");
    }
}

// ═══ T5+：空间闸完备性 + MCP 契约防漂移 ═══
#[cfg(test)]
mod t5_t10_review_h6_m10_tests {
    use super::*;

    /// T5 FAMILY 完备性：每个 TOOLS 工具须且只须归入 SCOPED/UNSUPPORTED/EXEMPT 其一，
    /// 清单项必须真实存在于 TOOLS（防改名留尸体）——新增工具漏配分类即此测试失败，
    /// 杜绝 claims_check 式手工清单漏配复发（H6 根因防护；旧版手工 FAMILY 清单防不住新增）。
    #[test]
    fn space_classification_covers_all_tools() {
        for (name, _, _) in TOOLS.iter() {
            let hits = [
                SPACE_SCOPED_TOOLS.contains(name),
                SPACE_UNSUPPORTED_TOOLS.contains(name),
                SPACE_EXEMPT_TOOLS.contains(name),
            ];
            let cnt = hits.iter().filter(|h| **h).count();
            assert_eq!(cnt, 1,
                "工具 {name} 须且只须归入 SCOPED/UNSUPPORTED/EXEMPT 其一（实际 {cnt} 处）\
                 ——知识面工具归 SCOPED/UNSUPPORTED，无空间语义的写/运维工具归 EXEMPT");
        }
        for list in [SPACE_SCOPED_TOOLS, SPACE_UNSUPPORTED_TOOLS, SPACE_EXEMPT_TOOLS] {
            for name in list {
                assert!(TOOLS.iter().any(|t| t.0 == *name),
                    "清单项 {name} 不在 TOOLS 表（工具改名后清单未同步？）");
            }
        }
    }

    /// H6 三工具（claims_check/list_pending_memories/list_flags）归 SCOPED
    /// dispatch 层对它们注入 space（端点侧过滤在 lib.rs，另一席）。
    /// wiki_read 自 SCOPED 移入 UNSUPPORTED——wiki 页
    /// 无空间维度（跨空间全局层），「注入 space 但端点不消费」=身份可读任意 wiki 全文。
    /// 五写工具（memory_link/write_document/improve_memory/
    /// doc_link_supplement/add_document）自 EXEMPT 移入 SCOPED（POST 体注入 scope_spaces）。
    #[test]
    fn h6_four_tools_are_scoped() {
        for name in ["claims_check", "list_pending_memories", "list_flags"] {
            assert!(SPACE_SCOPED_TOOLS.contains(&name), "{name} 须在 SPACE_SCOPED_TOOLS");
        }
        assert!(SPACE_UNSUPPORTED_TOOLS.contains(&"wiki_read"),
            "wiki_read 须在 SPACE_UNSUPPORTED_TOOLS（无空间维度全局层，身份拒）");
        assert!(!(SPACE_SCOPED_TOOLS.contains(&"wiki_read")
            && SPACE_UNSUPPORTED_TOOLS.contains(&"wiki_read")), "wiki_read 不得双清单");
        for name in ["memory_link", "write_document", "improve_memory",
                     "doc_link_supplement", "add_document"] {
            assert!(SPACE_SCOPED_TOOLS.contains(&name),
                "写工具 {name} 须在 SPACE_SCOPED_TOOLS（跨空间写拒）");
            assert!(!SPACE_EXEMPT_TOOLS.contains(&name), "{name} 不得残留 EXEMPT");
        }
    }

    /// T5 dispatch 层空间注入端到端：本地一次性 HTTP 汇接收内核调用，断言 force_spaces
    /// 路径下 SCOPED 工具的 POST 体/GET 查询串携带注入的 space 参数；白名单外 space
    /// 在发出 HTTP 前即被拒（汇只应收前两个连接）。
    #[test]
    fn scoped_space_injection_at_dispatch() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let sink = std::thread::spawn(move || {
            let mut captured: Vec<String> = Vec::new();
            for _ in 0..2 {
                let (mut s, _) = listener.accept().expect("汇应收 2 个连接（deny 不发 HTTP）");
                s.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
                let mut buf = String::new();
                let mut tmp = [0u8; 4096];
                loop { // 读到完整请求：头分隔符出现且 Content-Length 已满足
                    if let Some(hp) = buf.find("\r\n\r\n") {
                        let clen = buf[..hp].lines()
                            .find(|l| l.to_ascii_lowercase().starts_with("content-length:"))
                            .and_then(|l| l.split(':').nth(1))
                            .and_then(|v| v.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        if buf.len() >= hp + 4 + clen { break; }
                    }
                    match s.read(&mut tmp) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => buf.push_str(&String::from_utf8_lossy(&tmp[..n])),
                    }
                }
                captured.push(buf);
                let body = r#"{"ok":true}"#;
                let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                    Content-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body);
                s.write_all(resp.as_bytes()).unwrap();
            }
            captured
        });
        let base = format!("http://{addr}");
        let call = |name: &str, args: Value| mcp_dispatch_scoped(&base, &json!({
            "jsonrpc":"2.0","id":1,"method":"tools/call",
            "params":{"name":name,"arguments":args}}),
            DispatchScope { auth: "tok".into(), readonly: false,
                force_spaces: Some(vec!["default".into()]), owner_user: None }).unwrap();

        // POST SCOPED：claims_check（viewer 可调的只读 POST，H6 主遗漏项对象）
        let r = call("claims_check", json!({"text":"示例文本","sentences":true}));
        assert!(!r["result"]["isError"].as_bool().unwrap_or(true), "注入后应正常调用");
        // GET SCOPED：list_flags（space 须出现在查询串）
        let r2 = call("list_flags", json!({}));
        assert!(!r2["result"]["isError"].as_bool().unwrap_or(true));
        // 白名单外 space：发 HTTP 前即拒（明示允许集）
        let r3 = call("claims_check", json!({"text":"x","space":"secret"}));
        assert!(r3["result"]["isError"].as_bool().unwrap_or(false));
        let msg = r3["result"]["content"][0]["text"].as_str().unwrap_or_default();
        assert!(msg.contains("不在该身份可访问范围"), "应拒白名单外 space，实际: {msg}");

        let captured = sink.join().unwrap();
        let post = captured.iter().find(|c| c.contains("POST /api/claims_check"))
            .expect("claims_check 请求应到达汇");
        let body = post.split("\r\n\r\n").nth(1).unwrap_or("");
        assert!(body.contains("\"space\":\"default\""),
            "claims_check POST 体须含注入 space=default，实际: {body}");
        // POST SCOPED 工具体须另携带授权集整集
        // scope_spaces（写面端点据此校验目标对象空间；调用方自带值被权威覆盖）
        assert!(body.contains("\"scope_spaces\":[\"default\"]"),
            "POST SCOPED 体须含注入 scope_spaces 授权集，实际: {body}");
        let get = captured.iter().find(|c| c.contains("GET /api/flags"))
            .expect("list_flags 请求应到达汇");
        let req_line = get.lines().next().unwrap_or_default();
        assert!(req_line.contains("/api/flags?") && req_line.contains("space=default"),
            "list_flags 查询串须含 space=default，实际: {req_line}");
    }

    /// impact_scan（SCOPED）身份作用域下 POST 体须含注入的 space 与
    /// scope_spaces（端点按授权集过滤记忆/规则）。
    #[test]
    fn impact_scan_post_carries_injected_space_and_scope() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let sink = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().expect("汇应收 1 个连接");
            s.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
            let mut buf = String::new();
            let mut tmp = [0u8; 4096];
            loop {
                if let Some(hp) = buf.find("\r\n\r\n") {
                    let clen = buf[..hp].lines()
                        .find(|l| l.to_ascii_lowercase().starts_with("content-length:"))
                        .and_then(|l| l.split(':').nth(1))
                        .and_then(|v| v.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    if buf.len() >= hp + 4 + clen { break; }
                }
                match s.read(&mut tmp) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => buf.push_str(&String::from_utf8_lossy(&tmp[..n])),
                }
            }
            let body = r#"{"ok":true}"#;
            let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                Content-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body);
            s.write_all(resp.as_bytes()).unwrap();
            buf
        });
        let base = format!("http://{addr}");
        let r = mcp_dispatch_scoped(&base, &json!({
            "jsonrpc":"2.0","id":1,"method":"tools/call",
            "params":{"name":"impact_scan","arguments":{
                "diff_text":"+ IndexRepo.saveMetricSnapshot();","ticket":"TICKET-1001"}}}),
            DispatchScope { auth: "tok".into(), readonly: false,
                force_spaces: Some(vec!["default".into()]), owner_user: None }).unwrap();
        assert!(!r["result"]["isError"].as_bool().unwrap_or(true), "注入后应正常调用");
        let captured = sink.join().unwrap();
        let body = captured.split("\r\n\r\n").nth(1).unwrap_or("");
        assert!(captured.contains("POST /api/v2/impact/scan"), "应打到 impact_scan 端点: {captured}");
        assert!(body.contains("\"space\":\"default\""),
            "impact_scan POST 体须含注入 space=default，实际: {body}");
        assert!(body.contains("\"scope_spaces\":[\"default\"]"),
            "impact_scan POST 体须含注入 scope_spaces 授权集，实际: {body}");
    }

    /// context_bundle/context_pack 两 SCOPED 工具的授权集注入——
    /// GET 查询串（bundle）须携带 scope_spaces（逗号串，端点消费逐段收口），且
    /// bundle 的 agent_id 在身份作用域内剥离（防身份 key 经该参数枚举他人档案）；
    /// POST（pack）体 scope_spaces 数组既有注入保持。
    #[test]
    fn i1_context_tools_scope_injection() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let sink = std::thread::spawn(move || {
            let mut captured: Vec<String> = Vec::new();
            for _ in 0..2 {
                let (mut s, _) = listener.accept().expect("汇应收 2 个连接");
                s.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
                let mut buf = String::new();
                let mut tmp = [0u8; 4096];
                loop {
                    if let Some(hp) = buf.find("\r\n\r\n") {
                        let clen = buf[..hp].lines()
                            .find(|l| l.to_ascii_lowercase().starts_with("content-length:"))
                            .and_then(|l| l.split(':').nth(1))
                            .and_then(|v| v.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        if buf.len() >= hp + 4 + clen { break; }
                    }
                    match s.read(&mut tmp) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => buf.push_str(&String::from_utf8_lossy(&tmp[..n])),
                    }
                }
                captured.push(buf);
                let body = r#"{"ok":true}"#;
                let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                    Content-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body);
                s.write_all(resp.as_bytes()).unwrap();
            }
            captured
        });
        let base = format!("http://{addr}");
        let call = |name: &str, args: Value| mcp_dispatch_scoped(&base, &json!({
            "jsonrpc":"2.0","id":1,"method":"tools/call",
            "params":{"name":name,"arguments":args}}),
            DispatchScope { auth: "tok".into(), readonly: false,
                force_spaces: Some(vec!["alpha".into()]), owner_user: None }).unwrap();

        // bundle：调用方故意夹带 agent_id（枚举他人档案的攻击面）——注入后应被剥离
        let r1 = call("context_bundle", json!({"agent_id": "someone_else"}));
        assert!(!r1["result"]["isError"].as_bool().unwrap_or(true), "{r1}");
        let r2 = call("context_pack", json!({"query": "检索"}));
        assert!(!r2["result"]["isError"].as_bool().unwrap_or(true), "{r2}");

        let captured = sink.join().unwrap();
        let get = captured.iter().find(|c| c.contains("GET /api/v2/context/bundle"))
            .expect("bundle 请求应到达汇");
        let req_line = get.lines().next().unwrap_or_default();
        assert!(req_line.contains("space=alpha"), "bundle 查询串须含注入 space=alpha，实际: {req_line}");
        assert!(req_line.contains("scope_spaces=alpha"),
            "I1：bundle 查询串须携带授权集 scope_spaces（端点消费逐段收口），实际: {req_line}");
        assert!(!req_line.contains("agent_id"),
            "I1：身份作用域内 agent_id 须剥离（不得枚举他人档案），实际: {req_line}");
        let post = captured.iter().find(|c| c.contains("POST /api/v2/context/pack"))
            .expect("pack 请求应到达汇");
        let body = post.split("\r\n\r\n").nth(1).unwrap_or("");
        assert!(body.contains("\"scope_spaces\":[\"alpha\"]"),
            "pack 体须含注入 scope_spaces 授权集（既有注入保持），实际: {body}");
    }

    /// T10→：adjudicate schema 补 keep（lib.rs /api/adjudicate 对 keep_memory 动作必填）
    /// schema 已是真 JSON Schema，断言走 properties/required/enum 三面
    #[test]
    fn adjudicate_schema_declares_keep() {
        let (_, _, schema_str) = *TOOLS.iter().find(|t| t.0 == "adjudicate").unwrap();
        let schema: Value = serde_json::from_str(schema_str).unwrap();
        assert!(schema["properties"].get("keep").is_some(),
            "adjudicate schema 须含 keep（keep_memory 必填）");
        let action_enum = schema["properties"]["action"]["enum"].as_array()
            .expect("action 须有 enum 有界值");
        assert!(action_enum.iter().any(|v| v == "keep_memory"),
            "action enum 应示出合法动作集（含 keep_memory）: {action_enum:?}");
        // keep_memory 场景 keep 语义必填——T13 起按真必填收口进 required 校验
        for req in ["mem_a", "mem_b", "action", "note"] {
            assert!(schema["required"].as_array().unwrap().iter().any(|v| v == req),
                "adjudicate required 须含 {req}");
        }
    }

    /// T10→：tags_list 语义修直——除名（谎称标签表），memories_recent 如实声明
    #[test]
    fn memories_recent_honest_contract() {
        assert!(TOOLS.iter().all(|(n, _, _)| *n != "tags_list"),
            "tags_list 不得再入表（端点实为记忆列表，谎称标签表）");
        let (_, _, schema_str) = *TOOLS.iter().find(|t| t.0 == "memories_recent")
            .expect("memories_recent 应在表");
        let schema: Value = serde_json::from_str(schema_str).unwrap();
        assert!(schema["properties"].get("limit").is_none(),
            "limit 端点不生效（硬编码 LIMIT 50），schema 不得保留");
        assert!(schema["properties"].get("space").is_some(),
            "端点支持 space 过滤，schema 应示出");
        let cat = tools_catalog();
        let item = cat.as_array().unwrap().iter()
            .find(|t| t["name"] == "memories_recent").unwrap();
        let desc = item["description"].as_str().unwrap();
        assert!(desc.contains("50") && desc.contains("not a tags table"),
            "描述须如实声明 50 上限与非标签表: {desc}");
        assert!(SPACE_SCOPED_TOOLS.contains(&"memories_recent"),
            "空间闸分类须随改名同步（space 注入对新名生效）");
    }

    /// 工具数计数断言——TOOLS 条数与文件头注释宣称数互锁，catalog 同长
    /// （曾 43/45 漂移，；增删工具须同步头注释与本断言。S3 adjudicate_apply
    /// 入表 48→49；C6 wiki_gen/wiki_topics 入表 49→51；impact_scan 入表 51→52；
    /// Session V2 2A search_sessions 入表 52→53）
    #[test]
    fn tools_count_matches_header() {
        assert_eq!(TOOLS.len(), 53,
            "TOOLS 条数与文件头注释数（53）漂移——增删工具须同步头注释与本断言");
        assert_eq!(tools_catalog().as_array().map(|a| a.len()), Some(53));
    }
}

// ═══ ：GET 查询串参数名 urlencode 的注入回归 ═══
#[cfg(test)]
mod t5_get_query_encoding_tests {
    use super::*;

    /// 参数名含 &/= 时裸拼可注入重复参数——call_kernel 真实发出 HTTP，汇服务器抓
    /// 请求行断言编码后的形态。
    #[test]
    fn get_query_param_names_urlencoded() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let sink = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().expect("汇应收到 1 个 GET 连接");
            s.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
            let mut buf = String::new();
            let mut tmp = [0u8; 4096];
            loop {
                if buf.find("\r\n\r\n").is_some() { break; }
                match s.read(&mut tmp) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => buf.push_str(&String::from_utf8_lossy(&tmp[..n])),
                }
            }
            let body = r#"{"ok":true}"#;
            let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                Content-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body);
            s.write_all(resp.as_bytes()).unwrap();
            buf
        });
        let r = call_kernel(&format!("http://{addr}"), "list_flags",
            &json!({"a&injected": "1", "x=y": "z& w"}));
        assert!(r.get("error").is_none(), "调用应成功: {r}");
        let captured = sink.join().unwrap();
        let req_line = captured.lines().next().unwrap_or_default();
        assert!(req_line.contains("a%26injected=1"),
            "参数名 & 须百分号编码（防注入重复参数）: {req_line}");
        assert!(req_line.contains("x%3Dy=z%26%20w"),
            "参数名 = 与值中 &/空格须编码: {req_line}");
        assert!(!req_line.contains("a&injected="),
            "裸 & 注入形态不得出现在请求行: {req_line}");
        assert!(req_line.starts_with("GET /api/flags?"), "请求应打到 /api/flags: {req_line}");
    }
}

// ═══ （主体）：49 工具 inputSchema JSON Schema 化的校验门 ═══
#[cfg(test)]
mod t13_m10_json_schema_tests {
    use super::*;

    /// T13 schema 校验器（小型内联实现，不引第三方校验 crate）：
    /// ① schema 字符串可解析为 JSON 且 type=object；
    /// ② properties 为对象，每个属性声明合法 type 且带 description；
    /// ③ required ⊆ properties（required 项无对应属性=客户端按 schema 生成必炸）；
    /// ④ enum（如有）为非空数组；
    /// ⑤ example（如有，兼容附加键）为对象。
    /// 新增工具漏写 type/required 悬空时此处失败——M10 example 形态复发防护。
    #[test]
    fn all_tool_schemas_are_valid_json_schema() {
        const VALID_TYPES: &[&str] =
            &["string", "integer", "number", "boolean", "array", "object"];
        for (name, _, schema_str) in TOOLS.iter() {
            let schema: Value = serde_json::from_str(schema_str)
                .unwrap_or_else(|e| panic!("工具 {name} schema 非合法 JSON: {e}"));
            assert_eq!(schema["type"].as_str().unwrap_or_default(), "object",
                "工具 {name} schema 顶层 type 须为 object");
            let props = schema["properties"].as_object()
                .unwrap_or_else(|| panic!("工具 {name} schema 缺 properties 对象"));
            for (p, spec) in props {
                let t = spec["type"].as_str()
                    .unwrap_or_else(|| panic!("工具 {name} 参数 {p} 缺 type"));
                assert!(VALID_TYPES.contains(&t),
                    "工具 {name} 参数 {p} type 非法: {t}（合法: {VALID_TYPES:?}）");
                assert!(spec["description"].as_str().map(|d| !d.is_empty()).unwrap_or(false),
                    "工具 {name} 参数 {p} 缺 description（机器可见性改造的目的即此）");
                if let Some(en) = spec["enum"].as_array() {
                    assert!(!en.is_empty(), "工具 {name} 参数 {p} enum 不得为空数组");
                }
            }
            if let Some(req) = schema["required"].as_array() {
                for r in req {
                    let rn = r.as_str()
                        .unwrap_or_else(|| panic!("工具 {name} required 项须为字符串"));
                    assert!(props.contains_key(rn),
                        "工具 {name} required[{rn}] 不在 properties（required ⊆ properties 被破）");
                }
            }
            if let Some(ex) = schema.get("example") {
                assert!(ex.is_object(), "工具 {name} example 兼容键须为对象");
                for k in ex.as_object().unwrap().keys() {
                    assert!(props.contains_key(k),
                        "工具 {name} example 键 {k} 不在 properties（示例照抄旧口径？）");
                }
            }
        }
    }

    /// 评审点名的「10+ 机器不可见参数」显形断言——schema 化前这些参数只在
    /// handler 里被消费、客户端从 tools/list 完全不可见（M10 原文点名
    /// event_date/metadata/source_ref/space 四类，此处按 handler 消费面逐个锁定）
    #[test]
    fn previously_invisible_params_now_visible() {
        let props_of = |tool: &str| -> serde_json::Map<String, Value> {
            let (_, _, s) = *TOOLS.iter().find(|t| t.0 == tool)
                .unwrap_or_else(|| panic!("工具 {tool} 应在 TOOLS 表"));
            serde_json::from_str::<Value>(s).unwrap()["properties"]
                .as_object().unwrap().clone()
        };
        // search_work_memory（search_api 全消费面：事件窗/params 通道/timing/mrl/车道开关）
        let swm = props_of("search_work_memory");
        for p in ["query", "top_n", "mode", "kind", "graph_lanes", "log", "fresh",
                  "deep_rerank", "space", "event_from", "event_to", "params", "timing", "mrl"] {
            assert!(swm.contains_key(p), "search_work_memory 须显形参数 {p}");
        }
        // remember：event_date（双时间轴）
        assert!(props_of("remember").contains_key("event_date"));
        // upload_session：metadata
        assert!(props_of("upload_session").contains_key("metadata"));
        // extract_memories：source_ref
        assert!(props_of("extract_memories").contains_key("source_ref"));
        // space 消费面（memories_list/flags/graph/pending 等查询端点）
        for t in ["recall_memory", "memories_recent", "list_flags", "entity_search",
                  "list_pending_memories", "claims_check", "context_pack"] {
            assert!(props_of(t).contains_key("space"), "工具 {t} 须显形 space 参数");
        }
        // extract_memories 移 SCOPED——space 注入前提须 schema 显形
        assert!(props_of("extract_memories").contains_key("space"),
            "extract_memories 须显形 space 参数（SCOPED 注入前提）");
        // 记忆链：confidence；artifact：source_refs；fs_write：title/labels
        assert!(props_of("memory_link").contains_key("confidence"));
        assert!(props_of("artifact_create").contains_key("source_refs"));
        for p in ["body", "title", "labels"] {
            assert!(props_of("fs_write").contains_key(p), "fs_write 须显形参数 {p}");
        }
    }

    /// （ 移交措辞，）：trim 描述补全「余量双向互让」——
    /// 已实现配额双向回填（G-2），描述仍只写「各保底一半名额」会误导
    /// 纯单车道场景（用不满即回填对方、单车道可占满 top_n）。绿测锚定描述文本存在。
    #[test]
    fn trim_description_documents_bidirectional_backfill() {
        let (_, _, s) = TOOLS.iter().find(|t| t.0 == "search_work_memory").unwrap();
        let d = serde_json::from_str::<Value>(s).unwrap()
            ["properties"]["trim"]["description"].as_str().unwrap_or_default().to_string();
        assert!(d.contains("half quota/lane") && d.contains("bidirectional backfill"),
            "trim 描述须含保底+互让双措辞: {d}");
        assert!(d.contains("fill top_n"),
            "互让方向与单车道占满语义须写明: {d}");
    }

    /// 有界值端点 enum 显形——queue_add kind 与 fs_find op 照 handler 注册表写死
    /// （旧 example 是 "kind":"str" 占位，机器无从判别合法值）。 修正：旧 enum 17 项
    /// 含 7 个已摘除 kind（服务端 400）又漏 daily_briefing/insights/wiki_auto/review_detect
    /// 改为与 AUTOMATION_KINDS 精确对齐，test 才真正校验「对齐」。
    /// wiki_roll（月度滚动维护）入注册表 → 16 项，enum 同步
    /// chunks_dedup（存量重复会话块清洗，手动型）入注册表 → 17 项
    /// 影子 HNSW 实验退役，shadow_report 摘出注册表 → 16 项，enum 同步
    #[test]
    fn bounded_enums_match_handler_registries() {
        let schema_of = |tool: &str| -> Value {
            let (_, _, s) = *TOOLS.iter().find(|t| t.0 == tool).unwrap();
            serde_json::from_str(s).unwrap()
        };
        let kinds = schema_of("queue_add")["properties"]["kind"]["enum"]
            .as_array().unwrap().clone();
        assert_eq!(kinds.len(), 16, "queue_add kind enum 须覆盖 AUTOMATION_KINDS 全 16 类");
        assert!(kinds.iter().any(|v| v == "review_auto") && kinds.iter().any(|v| v == "ingest"));
        assert!(kinds.iter().any(|v| v == "wiki_roll"), "wiki_roll 须入 MCP queue_add enum（手动触发入口）");
        assert!(kinds.iter().any(|v| v == "chunks_dedup"), "chunks_dedup 须入 MCP queue_add enum（存量清洗手动入口）");
        assert!(!kinds.iter().any(|v| v == "shadow_report"), "shadow_report 已随影子实验退役摘除，不得回流");
        let qargs = schema_of("queue_add")["properties"]["args"]["items"]["enum"]
            .as_array().unwrap().clone();
        assert!(qargs.iter().any(|v| v == "--execute") && qargs.iter().any(|v| v == "--vacuum"),
            "chunks_dedup 旗标须入 MCP args enum: {qargs:?}");
        let ops = schema_of("fs_find")["properties"]["op"]["enum"]
            .as_array().unwrap().clone();
        assert_eq!(ops.len(), 5, "fs_find op enum 须为 ls/cat/grep/recall/find");
        // 记忆关系 8 类（memory_link RELS 注册表）
        let rels = schema_of("memory_link")["properties"]["relation"]["enum"]
            .as_array().unwrap().clone();
        assert_eq!(rels.len(), 8);
    }

    /// tools/list 出口形状——inputSchema 直载 schema（含 example 附加键），
    /// ZCode 等客户端按 description+properties+required 生成调用
    #[test]
    fn catalog_input_schema_shape() {
        let cat = tools_catalog();
        for t in cat.as_array().unwrap() {
            let s = &t["inputSchema"];
            assert_eq!(s["type"].as_str().unwrap_or_default(), "object");
            assert!(s["properties"].is_object(), "inputSchema 须带 properties");
            assert!(t["description"].as_str().map(|d| !d.is_empty()).unwrap_or(false));
        }
        // 抽一工具验证 schema 真上了 catalog（非 example 包壳）
        let swm = cat.as_array().unwrap().iter()
            .find(|t| t["name"] == "search_work_memory").unwrap();
        assert_eq!(swm["inputSchema"]["properties"]["query"]["type"], "string");
        assert_eq!(swm["inputSchema"]["required"][0], "query");
    }

    /// 语义漂移三工具（related_entities/evolve_chain/skill_report）
    /// 的描述如实声明——工具名保留（MCP 客户端按名调用，改名是破坏性契约变更），
    /// 描述必须自曝真实端点行为与名实差异
    #[test]
    fn l19_drift_tool_descriptions_are_honest() {
        let cat = tools_catalog();
        let desc_of = |name: &str| -> String {
            cat.as_array().unwrap().iter()
                .find(|t| t["name"] == name).unwrap()["description"]
                .as_str().unwrap().to_string()
        };
        let re = desc_of("related_entities");
        assert!(re.contains("graph bridges") && re.contains("graph_bridges"),
            "related_entities 描述须声明实为 graph_bridges 查询: {re}");
        let ec = desc_of("evolve_chain");
        assert!(ec.contains("memory graph") && ec.contains("50"),
            "evolve_chain 描述须声明实为记忆图谱快照（上限 50）: {ec}");
        let sr = desc_of("skill_report");
        assert!(sr.contains("skills catalog"),
            "skill_report 描述须声明实为技能清单: {sr}");
        // adjudicate 预演语义（建 plan 不执行）也不再藏在 handler 里
        let ad = desc_of("adjudicate");
        assert!(ad.contains("plan") && ad.contains("apply"),
            "adjudicate 描述须声明预演-执行两段式: {ad}");
    }
}

// ═══ ：内核 POST /api/doc_supplement（增补篇登记/解除）上 MCP 工具面 ═══
// 内核 T2 并行开发中（body 契约 {action,child,parent,note}，响应 {ok,...}），
// 此处只挂工具面：TOOLS 表 + 三清单归类（EXEMPT）+ 只读语义核验 + 计数互锁同步。
#[cfg(test)]
mod t153c_doc_supplement_tests {
    use super::*;

    /// 工具入表且端点正确（tools/call 按 TOOLS 表第二列路由到内核端点）
    #[test]
    fn t153c_doc_tool_registered() {
        let (_, ep, _) = *TOOLS.iter().find(|t| t.0 == "doc_link_supplement")
            .expect("doc_link_supplement 应在 TOOLS 表");
        assert_eq!(ep, "POST /api/doc_supplement",
            "doc_link_supplement 端点应为内核 T2 的 POST /api/doc_supplement，实际: {ep}");
        // catalog 出口同在（客户端 tools/list 可见）
        assert!(tools_catalog().as_array().unwrap().iter()
            .any(|t| t["name"] == "doc_link_supplement"),
            "doc_link_supplement 应出现在 tools_catalog");
    }

    /// 三清单归类恰一处：写操作/语料面。Critical-3自 EXEMPT 移入
    /// SCOPED——dispatch 注入 space+scope_spaces（POST），端点校验 child/parent 卷空间
    /// ∈ 授权集（跨空间登记拒）；空间一致性（同空间）仍由 register 校验把关。
    /// 恰一处由 space_classification_covers_all_tools 完备性测试兜底，此处直断 SCOPED。
    #[test]
    fn t153c_doc_tool_exempt_classified() {
        assert!(SPACE_SCOPED_TOOLS.contains(&"doc_link_supplement"),
            "doc_link_supplement 须在 SPACE_SCOPED_TOOLS（Critical-3：跨空间写拒）");
        assert!(!SPACE_EXEMPT_TOOLS.contains(&"doc_link_supplement"),
            "doc_link_supplement 不得残留在 EXEMPT（写面无空间强制的旧归类已撤）");
        assert!(!SPACE_UNSUPPORTED_TOOLS.contains(&"doc_link_supplement"),
            "doc_link_supplement 是写操作非全库查询，不得入 UNSUPPORTED");
    }

    /// 只读语义核验：写端点，viewer 只读身份不可调用（不在 READONLY_POST 清单）
    #[test]
    fn t153c_doc_tool_not_readonly() {
        assert!(!tool_endpoint_readonly("POST /api/doc_supplement"),
            "doc_link_supplement 是写操作（登记/解除增补关系），viewer 只读身份必须拒");
    }
}

// ═══ ：write_document 工具面 ═══
// 内核 F1 已交付（POST /api/write_document，body {file,content}，仅 chunks.type='lib'
// 知识库文档放行覆写）；此处只挂工具面：TOOLS 表 + 三清单归类（EXEMPT）+
// 只读语义核验 + 计数互锁同步（47→48），照 t153c_doc_supplement_tests 模式。
#[cfg(test)]
mod f2_write_document_tool_tests {
    use super::*;

    /// 工具入表且端点正确（tools/call 按 TOOLS 表第二列路由到内核端点）
    #[test]
    fn f2_write_document_registered() {
        let (_, ep, _) = *TOOLS.iter().find(|t| t.0 == "write_document")
            .expect("write_document 应在 TOOLS 表");
        assert_eq!(ep, "POST /api/write_document",
            "write_document 端点应为内核 F1 的 POST /api/write_document，实际: {ep}");
        // catalog 出口同在（客户端 tools/list 可见）
        assert!(tools_catalog().as_array().unwrap().iter()
            .any(|t| t["name"] == "write_document"),
            "write_document 应出现在 tools_catalog");
    }

    /// 三清单归类恰一处：写操作/文档面。Critical-3自 EXEMPT 移入
    /// SCOPED——dispatch 注入 scope_spaces（POST），端点覆写前校验目标卷空间 ∈ 授权集
    ///（黑盒同型：editor 身份可覆写任意空间 lib 卷）；lib 判型仍在端点 write_document_core。
    /// 恰一处由 space_classification_covers_all_tools 完备性测试兜底，此处直断 SCOPED。
    #[test]
    fn f2_write_document_exempt_classified() {
        assert!(SPACE_SCOPED_TOOLS.contains(&"write_document"),
            "write_document 须在 SPACE_SCOPED_TOOLS（Critical-3：跨空间覆写拒）");
        assert!(!SPACE_EXEMPT_TOOLS.contains(&"write_document"),
            "write_document 不得残留在 EXEMPT（写面无空间强制的旧归类已撤）");
        assert!(!SPACE_UNSUPPORTED_TOOLS.contains(&"write_document"),
            "write_document 是写操作非全库查询，不得入 UNSUPPORTED");
    }

    /// 只读语义核验：写端点，viewer 只读身份不可调用（不在 READONLY_POST 清单）
    #[test]
    fn f2_write_document_not_readonly() {
        assert!(!tool_endpoint_readonly("POST /api/write_document"),
            "write_document 是写操作（lib 知识库文档覆写），viewer 只读身份必须拒");
    }
}

// ═══ ：wiki_gen / wiki_topics 工具面 ═══
// st-cli wiki gen 远端通道（main.rs post_checked_or_mcp）与 MCP 宿主客户端共面；
// 照 t153c/f2 模式：入表端点 + 三清单归类 + 只读语义核验 + schema 契约。
#[cfg(test)]
mod c6_wiki_tool_surface_tests {
    use super::*;

    /// 工具入表且端点正确（tools/call 按 TOOLS 表第二列路由到内核端点）
    #[test]
    fn c6_wiki_gen_topics_registered() {
        let (_, ep, _) = *TOOLS.iter().find(|t| t.0 == "wiki_gen")
            .expect("wiki_gen 应在 TOOLS 表");
        assert_eq!(ep, "POST /api/wiki_gen",
            "wiki_gen 端点应为内核 POST /api/wiki_gen（st-cli wiki gen 同端点），实际: {ep}");
        let (_, ep2, _) = *TOOLS.iter().find(|t| t.0 == "wiki_topics")
            .expect("wiki_topics 应在 TOOLS 表");
        assert_eq!(ep2, "GET /api/v2/wiki/topics",
            "wiki_topics 端点应为内核 GET /api/v2/wiki/topics（st-cli wiki topics 同端点），实际: {ep2}");
        let cat = tools_catalog();
        for name in ["wiki_gen", "wiki_topics"] {
            assert!(cat.as_array().unwrap().iter().any(|t| t["name"] == name),
                "{name} 应出现在 tools_catalog（客户端 tools/list 可见）");
        }
    }

    /// 三清单归类恰一处：wiki 页与主题投影均无空间维度（wiki_read/wiki_list 先例），
    /// wiki_gen 虽是写但落点为主机 wiki 目录全局层（artifact_create 同定性）→ UNSUPPORTED。
    /// 恰一处由 space_classification_covers_all_tools 完备性测试兜底，此处直断。
    #[test]
    fn c6_wiki_tools_unsupported_classified() {
        for name in ["wiki_gen", "wiki_topics"] {
            assert!(SPACE_UNSUPPORTED_TOOLS.contains(&name),
                "{name} 须在 SPACE_UNSUPPORTED_TOOLS（wiki 面无空间维度全局层）");
            assert!(!SPACE_SCOPED_TOOLS.contains(&name), "{name} 不得入 SCOPED");
            assert!(!SPACE_EXEMPT_TOOLS.contains(&name), "{name} 不得入 EXEMPT");
        }
    }

    /// 只读语义核验：wiki_gen 是写操作（LLM 生成落盘）→ viewer 只读身份拒；
    /// wiki_topics GET 只读 → viewer 可调用（同 wiki_list 只读清单面）。
    #[test]
    fn c6_wiki_tools_readonly_semantics() {
        assert!(!tool_endpoint_readonly("POST /api/wiki_gen"),
            "wiki_gen 是写操作（LLM 生成 wiki 页落盘），viewer 只读身份必须拒");
        assert!(tool_endpoint_readonly("GET /api/v2/wiki/topics"),
            "wiki_topics GET 只读，viewer 可调用");
    }

    /// schema 契约：wiki_gen required=[entity]（内核端点 entity 必填校验同源）+
    /// force 布尔可选（缺省 false=cached 短路语义在描述如实声明）；wiki_topics 无参。
    #[test]
    fn c6_wiki_gen_schema_contract() {
        let (_, _, s) = *TOOLS.iter().find(|t| t.0 == "wiki_gen").unwrap();
        let schema: Value = serde_json::from_str(s).unwrap();
        let req = schema["required"].as_array().unwrap();
        assert_eq!(req.len(), 1, "wiki_gen required 应仅 entity");
        assert_eq!(req[0], "entity");
        assert_eq!(schema["properties"]["entity"]["type"], "string");
        assert_eq!(schema["properties"]["force"]["type"], "boolean");
        let force_desc = schema["properties"]["force"]["description"].as_str().unwrap_or_default();
        assert!(force_desc.contains("cached"), "force 描述须声明已存在页 cached 短路语义: {force_desc}");
        let td = tool_description("wiki_gen");
        assert!(td.contains("LLM") && td.contains("unavailable to scoped keys"),
            "wiki_gen 描述须声明生成管线与身份拒语义: {td}");
        let td2 = tool_description("wiki_topics");
        assert!(td2.contains("topic projections") && td2.contains("unavailable to scoped keys"),
            "wiki_topics 描述须声明主题投影与身份拒语义: {td2}");
    }
}

// ═══ ：adjudicate_apply 工具面 + 三处文案如实声明 ═══
// 审裁执行段此前无 MCP 工具（adjudicate 只能建单不能执行，评审原文点名）；此处挂
// 工具面：TOOLS 表 + 三清单归类（EXEMPT 治理写）+ 只读语义核验 + 计数互锁同步
// （48→49），照 t153c/f2 模式；顺带 claims_check 管道消耗/响应形状、graph_search
// top_n 现状、adjudicate_plans 上限/状态机三处文案补真。
#[cfg(test)]
mod s3_adjudicate_apply_tool_tests {
    use super::*;

    /// 工具入表且端点正确（tools/call 按 TOOLS 表第二列路由到内核端点）；
    /// schema 锁两段式执行段契约：required 两件套（：confirm_plan_id 去
    /// required——第一段预览恰恰要省略它）+ 全 string + 规范描述要点
    #[test]
    fn s3_adjudicate_apply_registered() {
        let (_, ep, schema_str) = *TOOLS.iter().find(|t| t.0 == "adjudicate_apply")
            .expect("adjudicate_apply 应在 TOOLS 表");
        // 收口裁决：端点改指 /api/v2/review/act（kind=flag 分支消费 id/action/confirm_plan_id
        // 三元组走 adjudicate_evt 两段式——原 /api/adjudicate_apply 消费 plan_id 属另一链路）
        assert_eq!(ep, "POST /api/v2/review/act",
            "adjudicate_apply 端点应为 POST /api/v2/review/act，实际: {ep}");
        let schema: Value = serde_json::from_str(schema_str).unwrap();
        // （G-5）：required 仅 id+action（预览段只传这两件）；confirm_plan_id
        // 保留在 properties（第二段才带）但不得 required
        for req in ["id", "action"] {
            assert!(schema["required"].as_array().unwrap().iter().any(|v| v == req),
                "adjudicate_apply required 须含 {req}");
            assert_eq!(schema["properties"][req]["type"], "string",
                "adjudicate_apply 参数 {req} 须为 string");
        }
        assert!(!schema["required"].as_array().unwrap().iter().any(|v| v == "confirm_plan_id"),
            "confirm_plan_id 去 required（两段式第一段预览恰恰省略它，红=required 三件套矛盾）");
        assert_eq!(schema["properties"]["confirm_plan_id"]["type"], "string",
            "confirm_plan_id 仍在 properties（第二段带票应用）");
        let act = schema["properties"]["action"]["description"].as_str().unwrap_or_default();
        assert!(act.contains("returned by preview") && act.contains("valid set"),
            "action 须声明合法动作来自预览（错误响应列合法集）: {act}");
        let cp = schema["properties"]["confirm_plan_id"]["description"].as_str().unwrap_or_default();
        assert!(cp.contains("from preview") && cp.contains("valid today"),
            "confirm_plan_id 须声明先预览取票与当日有效/数据变动失效: {cp}");
        // id 描述须区分两套 plan 体系（evt 票据 vs adjudication_plans plan_xxx）
        let idd = schema["properties"]["id"]["description"].as_str().unwrap_or_default();
        assert!(idd.contains("plan_xxx") && idd.contains("/api/adjudicate_apply"),
            "id 须声明=本工具预览带回的 flag 票据 id 且 plan_xxx 走另一链路: {idd}");
        // catalog 出口同在（客户端 tools/list 可见）
        assert!(tools_catalog().as_array().unwrap().iter()
            .any(|t| t["name"] == "adjudicate_apply"),
            "adjudicate_apply 应出现在 tools_catalog");
    }

    /// 工具描述（tool_description 覆写）如实区分两套 plan 体系并写明
    /// 「先不带 confirm_plan_id 调本工具预览」——防调用方把 adjudicate 建的 plan_xxx
    /// 打进本工具（按 flags 表查 id 必报「不存在或已关闭」）
    #[test]
    fn fix3_adjudicate_apply_description_two_plan_systems() {
        let td = tool_description("adjudicate_apply");
        assert!(td.contains("/api/v2/review/act") && td.contains("not adjudication_plans"),
            "描述须声明真实端点与两套 plan 体系之分: {td}");
        assert!(td.contains("plan_xxx") && td.contains("st-cli evolve apply"),
            "描述须指明 plan_xxx 的执行链路（/api/adjudicate_apply 端点/st-cli evolve apply）: {td}");
        assert!(td.contains("without confirm_plan_id"),
            "描述须写明两段式第一段省略 confirm_plan_id: {td}");
        assert!(td.contains("evt-"), "描述须写明 id=evt- 形态票据 id: {td}");
    }

    /// 三清单归类恰一处：治理写操作（写库+关事件）。
    /// 自 EXEMPT 移入 SCOPED——目标 flag 关联记忆空间 ∈ 授权集（review/act kind=flag
    /// 入口校验，api_mem.rs 域）。恰一处由 space_classification_covers_all_tools
    /// 完备性测试兜底，此处直断 SCOPED。
    #[test]
    fn s3_adjudicate_apply_scoped_classified() {
        assert!(SPACE_SCOPED_TOOLS.contains(&"adjudicate_apply"),
            "adjudicate_apply 须在 SPACE_SCOPED_TOOLS（I3 治理面空间化：dispatch 注入授权集，端点校验目标记忆空间）");
        assert!(!SPACE_EXEMPT_TOOLS.contains(&"adjudicate_apply"),
            "adjudicate_apply 不得残留 EXEMPT（原「无 space 参数语义」定性已被 I3 推翻）");
        assert!(!SPACE_UNSUPPORTED_TOOLS.contains(&"adjudicate_apply"),
            "adjudicate_apply 是写操作非全库查询，不得入 UNSUPPORTED");
    }

    /// 只读语义核验：写端点，viewer 只读身份不可调用（POST 非 READONLY_POST）
    #[test]
    fn s3_adjudicate_apply_not_readonly() {
        assert!(!tool_endpoint_readonly("POST /api/adjudicate_apply"),
            "adjudicate_apply 是治理写操作（写库+关事件），viewer 只读身份必须拒");
    }

    /// S3-1：claims_check 两条管道的 LLM 消耗与响应形状差异写进 schema——
    /// 缺省管道逐条候选记忆调 LLM（api_mem.rs claims_check_api truncate(3) 后逐条
    /// llm_chat，消耗配额）；句级单次 LLM 更省；响应形状缺省=数组逐条裁定 vs
    /// sentences={sentences,counts,verdict}（related.rs claims_check_sentences_spaced）
    #[test]
    fn s3_claims_check_pipeline_copy() {
        let (_, _, s) = *TOOLS.iter().find(|t| t.0 == "claims_check").unwrap();
        let schema: Value = serde_json::from_str(s).unwrap();
        let td = schema["properties"]["text"]["description"].as_str().unwrap();
        assert!(td.contains("LLM per candidate memory") && td.contains("quota"),
            "claims_check text 须声明缺省管道逐条候选 LLM 消耗配额: {td}");
        assert!(td.contains("single LLM call"),
            "claims_check text 须指引句级 sentences=true 单次 LLM 更省: {td}");
        let sd = schema["properties"]["sentences"]["description"].as_str().unwrap();
        assert!(sd.contains("per-claim array") && sd.contains("{sentences,counts,verdict}"),
            "claims_check sentences 须声明响应形状差异（缺省=数组，句级={{sentences,counts,verdict}}）: {sd}");
    }

    /// S3-2：graph_search top_n 钳制声明——S4 已同树落地（api_native.rs graph_search
    /// top_n.clamp(1,100)），描述按实况写钳制口径（开票时 S4 未落地曾按「无钳制」现状写，
    /// S4 合入后同步翻案）
    #[test]
    fn s3_graph_search_top_n_honest() {
        let (_, _, s) = *TOOLS.iter().find(|t| t.0 == "graph_search").unwrap();
        let d = serde_json::from_str::<Value>(s).unwrap()
            ["properties"]["top_n"]["description"].as_str().unwrap().to_string();
        assert!(d.contains("clamped 1-100"),
            "S4 已落地 clamp(1,100)，top_n 须声明钳制 1-100: {d}");
        assert!(!d.contains("unclamped"),
            "旧现状文案（无钳制）须随 S4 合入移除: {d}");
    }

    /// S3-3：adjudicate_plans 描述补上限与状态机（lib.rs adjudicate_plans_api
    /// LIMIT 30；status: pending→applied，dismissed 终态，expired 过期）
    #[test]
    fn s3_adjudicate_plans_copy() {
        let cat = tools_catalog();
        let d = cat.as_array().unwrap().iter()
            .find(|t| t["name"] == "adjudicate_plans").unwrap()["description"]
            .as_str().unwrap().to_string();
        assert!(d.contains("30") && d.contains("pending/applied/dismissed/expired"),
            "adjudicate_plans 须声明上限 30 条与状态机 pending/applied/dismissed/expired: {d}");
    }
}

// ═══ （三席审计 //）：工具面文案与归类修复 ═══
// schema/描述/空间清单如实声明真实行为——claims_check 旧文案与 （评审 句级
// 管道接空间）实现相反；context_bundle 缺省与 agent_id 未显形；一批历史遗留名
// （recall_memory/entity_search/topics_list/session_search/queue_status）默认描述
// 「书童工具：{name}」无语义；memory_relation_suggest 归 EXEMPT 构成跨空间泄漏面。
#[cfg(test)]
mod r1_seat_audit_copy_tests {
    use super::*;

    fn schema_of(tool: &str) -> Value {
        let (_, _, s) = *TOOLS.iter().find(|t| t.0 == tool)
            .unwrap_or_else(|| panic!("工具 {tool} 应在 TOOLS 表"));
        serde_json::from_str(s).unwrap()
    }

    fn desc_of(name: &str) -> String {
        tools_catalog().as_array().unwrap().iter()
            .find(|t| t["name"] == name).unwrap()["description"]
            .as_str().unwrap().to_string()
    }

    /// P1-1：claims_check space——0.6.133起句级管道同样支持 space，
    /// 旧文案「句级不支持 space」与实现相反
    #[test]
    fn claims_check_space_supports_both_pipelines() {
        let d = schema_of("claims_check")["properties"]["space"]["description"]
            .as_str().unwrap().to_string();
        assert!(d.contains("both pipelines support space"),
            "claims_check space 须声明两管道均支持: {d}");
        assert!(!d.contains("does not support space"),
            "旧文案（句级不支持 space）与 0.6.133 实现相反，须移除: {d}");
    }

    /// P1-2：context_bundle——space 缺省 default（非全空间）+ agent_id 参数显形
    #[test]
    fn context_bundle_space_default_and_agent_id() {
        let s = schema_of("context_bundle");
        let d = s["properties"]["space"]["description"].as_str().unwrap();
        assert!(d.contains("default default") && d.contains("first authorized space"),
            "context_bundle space 须声明缺省 default 与身份注入: {d}");
        let aid = &s["properties"]["agent_id"];
        assert_eq!(aid["type"], "string", "agent_id 须为 string");
        assert!(aid["description"].as_str().unwrap_or_default().contains("agent"),
            "agent_id 须带描述（按 agent 档案过滤）: {aid}");
    }

    /// P1-3：recall_memory 描述覆写——历史遗留名如实声明（与 memories_recent 同端点）
    #[test]
    fn recall_memory_description_overridden() {
        let d = desc_of("recall_memory");
        assert!(d.contains("legacy name") && d.contains("memories_recent"),
            "recall_memory 须声明与 memories_recent 同端点: {d}");
    }

    /// entity_search/topics_list/session_search/queue_status 四工具描述如实声明
    #[test]
    fn drift_tool_descriptions_honest() {
        let es = desc_of("entity_search");
        assert!(es.contains("graph snapshot") && es.contains("graph_search"),
            "entity_search 须声明实为图谱快照、按名检索走 graph_search: {es}");
        let tl = desc_of("topics_list");
        assert!(tl.contains("insight detection") && tl.contains("wiki_list"),
            "topics_list 须声明实为洞察检测历史、主题浏览走 wiki_list: {tl}");
        let ss = desc_of("session_search");
        assert!(ss.contains("scan_sessions") && ss.contains("search_work_memory"),
            "session_search 须声明别名 scan_sessions、内容检索走 search_work_memory: {ss}");
        let qs = desc_of("queue_status");
        assert!(qs.contains("extraction_queue") && qs.contains("queue_jobs"),
            "queue_status 须声明实为萃取队列、任务队列走 queue_jobs: {qs}");
    }

    /// P2-8：memory_relation_suggest 归 SCOPED（堵跨空间泄漏面；端点侧配套过滤由 票负责）
    #[test]
    fn relation_suggest_moved_to_scoped() {
        assert!(SPACE_SCOPED_TOOLS.contains(&"memory_relation_suggest"),
            "memory_relation_suggest 须在 SPACE_SCOPED_TOOLS（建议召回按 space 收口）");
        assert!(!SPACE_EXEMPT_TOOLS.contains(&"memory_relation_suggest"),
            "memory_relation_suggest 不得再在 SPACE_EXEMPT_TOOLS（跨空间泄漏面）");
        // READONLY_POST 保留：/api/v2/links/suggest 是查询类 POST，viewer 可调
        assert!(tool_endpoint_readonly("POST /api/v2/links/suggest"),
            "READONLY_POST 保留（查询类 POST，viewer 可调）");
    }

    /// P2-9：add_document parent 参数显形（母卷登记，失败不阻断入库）
    #[test]
    fn add_document_parent_param_visible() {
        let p = &schema_of("add_document")["properties"]["parent"];
        assert_eq!(p["type"], "string");
        let d = p["description"].as_str().unwrap_or_default();
        assert!(d.contains("Parent") && d.contains("parent_registered"),
            "add_document parent 描述须含母卷登记与 parent_registered 回执: {d}");
    }

    /// 行为契约文案——判重拒写/幂等与跨空间/单父模型/解析阈值/文件名查询指引
    #[test]
    fn p3_behavioral_contract_copy() {
        let rc = schema_of("remember")["properties"]["content"]["description"]
            .as_str().unwrap().to_string();
        assert!(rc.contains("cosine") && rc.contains("duplicate"),
            "remember content 须声明判重拒写行为: {rc}");
        let ml = desc_of("memory_link");
        assert!(ml.contains("idempotent") && ml.contains("cross-space"),
            "memory_link 须声明幂等与跨空间允许: {ml}");
        let ds = desc_of("doc_link_supplement");
        assert!(ds.contains("single-parent"), "doc_link_supplement 须声明单父模型: {ds}");
        let im = desc_of("import_session");
        assert!(im.contains("3 messages") && im.contains("3000"),
            "import_session 须声明解析阈值（≥3 条才入库、单条截 3000 字）: {im}");
        let wd = schema_of("write_document")["properties"]["file"]["description"]
            .as_str().unwrap().to_string();
        assert!(wd.contains("fs_find"), "write_document file 须指引 fs_find 查文件名: {wd}");
        let q = schema_of("fs_find")["properties"]["q"]["description"]
            .as_str().unwrap().to_string();
        assert!(q.contains("structured substring"), "fs_find q 须声明 recall=结构化子串检索: {q}");
    }
}

// ═══ ：schema 描述与实际行为一致性锚 ═══
// 内核守卫变化后 schema 须按实况声明（fs_find type=entity 需 mentions、空 query 400、
// wiki_read 未命中 found:false+hint）。
#[cfg(test)]
mod c1_schema_consistency_tests {
    use super::*;

    fn schema_of(tool: &str) -> Value {
        let (_, _, s) = *TOOLS.iter().find(|t| t.0 == tool)
            .unwrap_or_else(|| panic!("工具 {tool} 应在 TOOLS 表"));
        serde_json::from_str(s).unwrap()
    }

    /// fs_find：type=entity 须配 mentions（内核 400 守卫的如实声明）
    #[test]
    fn c1_fs_find_schema_declares_entity_mentions_gate() {
        let t = schema_of("fs_find")["properties"]["type"]["description"].as_str().unwrap_or("").to_string();
        assert!(t.contains("entity requires mentions"), "type 描述须声明 entity 的 mentions 门槛: {t}");
        let m = schema_of("fs_find")["properties"]["mentions"]["description"].as_str().unwrap_or("").to_string();
        assert!(m.contains("type=entity"), "mentions 描述须声明 entity 必填: {m}");
    }

    /// search_work_memory：query 空串/纯空白 → 400（内核 S4 同款守卫的如实声明）
    #[test]
    fn c1_search_schema_declares_empty_query_gate() {
        let q = schema_of("search_work_memory")["properties"]["query"]["description"].as_str().unwrap_or("").to_string();
        assert!(q.contains("blank->400"), "query 描述须声明空值 400: {q}");
    }

    /// wiki_read：未命中返回 found:false+hint（旧文案「拒绝返回空」与实际形态不符）
    #[test]
    fn c1_wiki_read_schema_declares_found_hint() {
        let e = schema_of("wiki_read")["properties"]["entity"]["description"].as_str().unwrap_or("").to_string();
        assert!(e.contains("found:false"), "须声明未命中 found:false 形态: {e}");
    }

    /// 三检索工具须声明模型缺失降级 503 形态——内核守卫已
    /// 200→503（error 体不变），schema 按实况声明（红=现状无 503 声明）
    #[test]
    fn k_schema_declares_503_degradation() {
        for tool in ["search_work_memory", "graph_search", "recall_with_evidence"] {
            let q = schema_of(tool)["properties"]["query"]["description"].as_str().unwrap_or("").to_string();
            assert!(q.contains("503"), "{tool} query 描述须声明模型缺失 503 降级: {q}");
        }
    }
}

// ═══ ：列举/全局层面收口 ═══
// 受限身份实测泄漏：wiki_list（全库 wiki 索引）/artifacts_list（全库产物清单）/
// related_entities（图谱桥实体）/ontology_read（全库本体）内容/存在级泄漏；
// queue_jobs/queue_status/skill_report/kg_stats 返回全库运维数据。
// 收口口径（D2 先例）：跨空间全局层/无空间归属面 → 身份拒（移 UNSUPPORTED）；
// 纯全局运维数字面 → 保留可用但身份下裁剪（ops_face_identity_trim）。
#[cfg(test)]
mod i2_listing_global_closure_tests {
    use super::*;

    /// 六工具移 UNSUPPORTED（红=现状在 EXEMPT）：四个跨空间全局层列举面
    ///（wiki_read 先例）+ 两个无空间归属运维面（jobs/skills 表无空间列，整面拒）
    #[test]
    fn i2_six_tools_moved_to_unsupported() {
        for name in ["wiki_list", "related_entities", "ontology_read",
                     "artifacts_list", "queue_jobs", "skill_report"] {
            assert!(SPACE_UNSUPPORTED_TOOLS.contains(&name),
                "工具 {name} 须在 SPACE_UNSUPPORTED_TOOLS（I2 收口）");
            assert!(!SPACE_EXEMPT_TOOLS.contains(&name),
                "工具 {name} 不得残留在 SPACE_EXEMPT_TOOLS");
            assert!(!SPACE_SCOPED_TOOLS.contains(&name),
                "工具 {name} 不得入 SCOPED（无空间注入语义）");
        }
    }

    /// 裁剪保留面：queue_status/kg_stats 留 EXEMPT——身份可用 + 响应裁剪
    ///（纯全局数字保留；「运维信息最小暴露」取舍见 ops_face_identity_trim）
    #[test]
    fn i2_trim_tools_remain_available() {
        for name in ["queue_status", "kg_stats"] {
            assert!(SPACE_EXEMPT_TOOLS.contains(&name),
                "工具 {name} 须留 SPACE_EXEMPT_TOOLS（保留可用+身份裁剪）");
            assert!(!SPACE_UNSUPPORTED_TOOLS.contains(&name),
                "工具 {name} 不得整面拒（纯全局数字保留）");
        }
    }

    /// 身份作用域内六工具被拒（call_kernel 真实 TOOLS 表路由，红=现状全量可达）
    #[test]
    fn i2_unsupported_denied_under_scope() {
        SPACE_FORCE.with(|c| *c.borrow_mut() = Some(vec!["default".into()]));
        READONLY_ONLY.with(|c| c.set(false));
        struct G;
        impl Drop for G { fn drop(&mut self) {
            SPACE_FORCE.with(|c| *c.borrow_mut() = None);
            READONLY_ONLY.with(|c| c.set(false));
        } }
        let _g = G;
        for name in ["wiki_list", "related_entities", "ontology_read",
                     "artifacts_list", "queue_jobs", "skill_report"] {
            let r = call_kernel("http://127.0.0.1:1", name, &json!({}));
            let msg = r["error"].as_str().unwrap_or_default();
            assert!(msg.contains("空间隔离"), "工具 {name} 身份下应被拒，实际: {msg}");
        }
    }

    /// kg_stats 身份裁剪（红=现状全量返回）：sink 应答全量 → 身份作用域下六项
    /// 跨空间聚合计数剥除（memories/entities/relations/corpus_files/crystals/
    /// open_flags），纯全局运维键保留（llm/queries/backend/version）；
    /// 无身份作用域（root/本机）响应原样透传（零变化锚）
    #[test]
    fn i2_kg_stats_trim_under_scope_root_unchanged() {
        let full = json!({"memories": 1565, "entities": 8000, "relations": 9000,
            "corpus_files": 135, "crystals": 33, "open_flags": 5, "queries": 42,
            "llm": {"month_tokens": 1, "today_tokens": 2, "monthly_limit": 3,
                    "daily_limit": 4, "pct": 5},
            "backend": "rust-kernel", "version": "v7-1"});
        let captured = sink_two_calls("kg_stats", full.to_string());
        // 身份作用域：六项跨空间聚合剥除，纯全局键保留
        let scoped: Value = serde_json::from_str(&captured[0]).unwrap();
        for k in ["memories", "entities", "relations", "corpus_files", "crystals", "open_flags"] {
            assert!(scoped.get(k).is_none(), "身份下 {k}（跨空间聚合计数）须剥除: {scoped}");
        }
        for k in ["queries", "llm", "backend", "version"] {
            assert!(scoped.get(k).is_some(), "纯全局运维键 {k} 须保留: {scoped}");
        }
        // root 对照（零变化锚）：全量键逐位透传
        let root: Value = serde_json::from_str(&captured[1]).unwrap();
        assert_eq!(root, full, "无身份作用域响应须原样（root/本机零变化）");
    }

    /// queue_status 身份裁剪（红=现状全量返回）：recent 流水（全库 source_ref
    /// 文件名，无空间列不可过滤）剥除；queue 四态计数/total 纯全局数字保留
    #[test]
    fn i2_queue_status_trim_under_scope_root_unchanged() {
        let full = json!({"queue": {"pending": 2, "processing": 0, "done": 1, "failed": 0},
            "total": 3,
            "recent": [{"id": 1, "source_ref": "beta-space-secret.md", "status": "done"}]});
        let captured = sink_two_calls("queue_status", full.to_string());
        let scoped: Value = serde_json::from_str(&captured[0]).unwrap();
        assert!(scoped.get("recent").is_none(), "身份下 recent（source_ref 文件名）须剥除: {scoped}");
        assert_eq!(scoped["queue"]["pending"], json!(2), "纯全局计数保留: {scoped}");
        assert_eq!(scoped["total"], json!(3), "纯全局计数保留: {scoped}");
        assert!(!scoped.to_string().contains("beta-space-secret"), "他空间文件名不得外泄: {scoped}");
        let root: Value = serde_json::from_str(&captured[1]).unwrap();
        assert_eq!(root, full, "无身份作用域响应须原样（root/本机零变化）");
    }

    /// 双通道汇：同一 sink 收 2 个连接（①身份作用域 mcp_dispatch_scoped ②root 直调
    /// call_kernel），逐个回放固定 body，捕获两端实际拿到的应答文本
    fn sink_two_calls(tool: &str, body: String) -> Vec<String> {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let sink = std::thread::spawn(move || {
            let mut out = Vec::new();
            for _ in 0..2 {
                let (mut s, _) = listener.accept().expect("汇应收 2 个连接");
                s.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
                let mut buf = String::new();
                let mut tmp = [0u8; 4096];
                loop {
                    if let Some(hp) = buf.find("\r\n\r\n") {
                        let clen = buf[..hp].lines()
                            .find(|l| l.to_ascii_lowercase().starts_with("content-length:"))
                            .and_then(|l| l.split(':').nth(1))
                            .and_then(|v| v.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        if buf.len() >= hp + 4 + clen { break; }
                    }
                    match s.read(&mut tmp) { Ok(0) | Err(_) => break, Ok(n) =>
                        buf.push_str(&String::from_utf8_lossy(&tmp[..n])) }
                }
                let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                    Content-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body);
                s.write_all(resp.as_bytes()).unwrap();
                out.push(body.clone());
            }
            out
        });
        let base = format!("http://{addr}");
        // ①身份作用域（force_spaces=Some → 身份裁剪路径）
        let r = mcp_dispatch_scoped(&base, &json!({
            "jsonrpc":"2.0","id":1,"method":"tools/call",
            "params":{"name":tool,"arguments":{}}}),
            DispatchScope { auth: "tok".into(), readonly: false,
                force_spaces: Some(vec!["alpha".into()]), owner_user: None }).unwrap();
        assert!(!r["result"]["isError"].as_bool().unwrap_or(true), "调用应成功: {r}");
        // ②root 直调（无作用域 → 零变化锚通道）
        let r2 = call_kernel(&base, tool, &json!({}));
        assert!(r2.get("error").is_none(), "root 调用应成功: {r2}");
        // sink 侧固定 body 仅证明连通；真实断言对象是 dispatch 裁剪后的应答文本，
        // 故此处从 JSON-RPC 应答里取回 ① 的实际文本
        let _ = sink.join().unwrap();
        let scoped_text = r["result"]["content"][0]["text"].as_str().unwrap().to_string();
        vec![scoped_text, r2.to_string()]
    }
}

// ═══ LR-2：MCP 桥 404 吞错——可读 error 体透传 ═══
// 内核对「资源不存在/路径误用」类同样回 404 + 可读 JSON 错误体（实测 fs_find
// op=cat 给目录路径 → 404 + {"error":"cat 需要叶路径，如 /memories/{id}"}），
// 桥层旧实现一律吞成「未知端点: {path}」弄丢真实指引。not_found_reply 判定
// 矩阵在此锚死：可读 error 透传；空体/非 JSON/无 error 键回落未知端点。
#[cfg(test)]
mod lr2_not_found_error_passthrough_tests {
    use super::*;

    /// JSON error 体透传：非空 error 字符串原样透传（含中文指引），不掺「未知端点」
    #[test]
    fn json_error_body_passthrough() {
        let r = not_found_reply("/api/v2/fs", r#"{"error":"cat 需要叶路径，如 /memories/{id}"}"#);
        assert_eq!(r["error"].as_str().unwrap(), "cat 需要叶路径，如 /memories/{id}",
            "内核 404 错误体的可读指引必须透传，不得吞成未知端点");
    }

    /// 回落矩阵：空体 / 非 JSON（HTML 错误页）/ 无 error 键 / error 非字符串 /
    /// error 空串 → 均回落「未知端点: {path}」（真未知端点形态不被误透传）
    #[test]
    fn non_readable_bodies_fall_back_to_unknown_endpoint() {
        for body in [
            "",                             // 空体
            "<html>404 Not Found</html>",   // 反代/网关 HTML 错误页
            r#"{"ok":true}"#,               // JSON 但无 error 键
            r#"{"error":{"code":404}}"#,    // error 非字符串（无可读文案）
            r#"{"error":""}"#,              // 空串 error（无可读文案）
        ] {
            let r = not_found_reply("/api/v2/fs", body);
            assert_eq!(r["error"].as_str().unwrap(), "未知端点: /api/v2/fs",
                "体 {body:?} 须回落未知端点");
        }
    }

    /// 透传只提取 error 文案本身：错误面契约保持单字段，不掺入应答体其他键
    #[test]
    fn passthrough_extracts_error_field_only() {
        let r = not_found_reply("/api/v2/fs", r#"{"error":"路径误用","detail":"x"}"#);
        assert_eq!(r["error"].as_str().unwrap(), "路径误用");
        assert_eq!(r.as_object().unwrap().len(), 1, "透传面只保留 error 字段");
    }
}

// ═══ ：治理面六工具 EXEMPT→SCOPED 清单迁移断言 ═══
// 「治理/运维面，空间语义不适用或收口成本另立顺带修正」—— 票
// 落地该遗留：六治理工具（forget_stale_memories/adjudicate/adjudicate_apply/
// adjudicate_plans/resolve_flag/resolve_pending_memory）移入 SCOPED，dispatch 注入
// space（GET）/space+scope_spaces（POST），内核端点按授权集过滤/校验（api_mem.rs 域）。
#[cfg(test)]
mod i3_governance_tools_scoped_tests {
    use super::*;

    /// 回归测试（红=现状六工具在 EXEMPT：dispatch 不注入授权集，内部分发换机器令牌
    /// 到达端点形同全权——受限身份实测跨空间泄漏根因）
    #[test]
    fn i3_governance_tools_moved_to_scoped() {
        for name in ["forget_stale_memories", "adjudicate", "adjudicate_apply",
                     "adjudicate_plans", "resolve_flag", "resolve_pending_memory"] {
            assert!(SPACE_SCOPED_TOOLS.contains(&name),
                "{name} 须在 SPACE_SCOPED_TOOLS（治理面空间化：dispatch 注入授权集）");
            assert!(!SPACE_EXEMPT_TOOLS.contains(&name), "{name} 不得残留 EXEMPT");
            assert!(!SPACE_UNSUPPORTED_TOOLS.contains(&name),
                "{name} 有空间语义（目标记忆/待确认项），非跨空间全局层，不入 UNSUPPORTED");
        }
    }

    /// I3 dispatch 注入链端到端（scoped_space_injection_at_dispatch 先例同款本地汇）：
    /// 身份 scope 下 POST 治理工具体须携带注入 space+scope_spaces（端点据此过滤候选/
    /// 校验归属），GET adjudicate_plans 查询串须携带 space——SCOPED 化生效前提的黑盒锚
    #[test]
    fn i3_governance_dispatch_injection() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let sink = std::thread::spawn(move || {
            let mut captured: Vec<String> = Vec::new();
            for _ in 0..2 {
                let (mut s, _) = listener.accept().expect("汇应收 2 个连接");
                s.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
                let mut buf = String::new();
                let mut tmp = [0u8; 4096];
                loop {
                    if let Some(hp) = buf.find("\r\n\r\n") {
                        let clen = buf[..hp].lines()
                            .find(|l| l.to_ascii_lowercase().starts_with("content-length:"))
                            .and_then(|l| l.split(':').nth(1))
                            .and_then(|v| v.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        if buf.len() >= hp + 4 + clen { break; }
                    }
                    match s.read(&mut tmp) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => buf.push_str(&String::from_utf8_lossy(&tmp[..n])),
                    }
                }
                captured.push(buf);
                let body = r#"{"plan_count":0,"plan":[],"archived_count":0}"#;
                let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                    Content-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body);
                s.write_all(resp.as_bytes()).unwrap();
            }
            captured
        });
        let base = format!("http://{addr}");
        let call = |name: &str, args: Value| mcp_dispatch_scoped(&base, &json!({
            "jsonrpc":"2.0","id":1,"method":"tools/call",
            "params":{"name":name,"arguments":args}}),
            DispatchScope { auth: "tok".into(), readonly: false,
                force_spaces: Some(vec!["alpha".into()]), owner_user: None }).unwrap();

        // POST 治理面：forget_stale_memories（身份下候选集过滤的前提=体携带授权集）
        let r = call("forget_stale_memories", json!({"dry_run": true}));
        assert!(!r["result"]["isError"].as_bool().unwrap_or(true), "注入后应正常调用");
        // POST 治理面：adjudicate（建单授权集闸的前提同上）
        let r2 = call("adjudicate", json!({"mem_a": "x", "mem_b": "y",
            "action": "keep_both_linked", "note": "n"}));
        assert!(!r2["result"]["isError"].as_bool().unwrap_or(true));
        // 白名单外 space 在发出 HTTP 前即拒（space_gate 拦截，汇只收 2 个连接）
        let r3 = call("resolve_flag", json!({"id": "f_x", "space": "secret"}));
        assert!(r3["result"]["isError"].as_bool().unwrap_or(false));

        let captured = sink.join().unwrap();
        let post = captured.iter().find(|c| c.contains("POST /api/forget"))
            .expect("forget 请求应到达汇");
        let body = post.split("\r\n\r\n").nth(1).unwrap_or("");
        assert!(body.contains("\"space\":\"alpha\""),
            "forget POST 体须含注入 space=alpha，实际: {body}");
        assert!(body.contains("\"scope_spaces\":[\"alpha\"]"),
            "forget POST 体须含注入 scope_spaces 授权集，实际: {body}");
        let post2 = captured.iter().find(|c| c.contains("POST /api/adjudicate"))
            .expect("adjudicate 请求应到达汇");
        let body2 = post2.split("\r\n\r\n").nth(1).unwrap_or("");
        assert!(body2.contains("\"scope_spaces\":[\"alpha\"]"),
            "adjudicate POST 体须含注入 scope_spaces（建单授权集闸的传输前提），实际: {body2}");
    }
}

// ═══ ：MCP 面回归测试 ═══
// 审计背景：upload_session/import_session 身份写入落 default 空间（ingest_session_core
// 无 space 参数）；scan_sessions/session_search 暴露宿主文件路径（受限身份观测表明
// /Users/<宿主>/... 外泄——「群聊不暴露本地路径」红线同族；F 票泄漏门收口：真实用户名
// 不得入源码文本——mcp_tools.rs 全源经 conn.rs RUNTIME_FINGERPRINT_INPUTS include_bytes
// 嵌入 release 二进制，注释/夹具同受泄漏门约束，夹具路径统一 /Users/xxx/ 占位）。
// 收口设计：① upload_session/import_session 自 EXEMPT 移 SCOPED（dispatch 注入
// space+scope_spaces，端点落授权空间，viewer 会话回流语义保留——写自己空间）；
// ② scan_sessions/session_search 留 EXEMPT（无空间语义）+ 身份作用域响应脱敏
//（ops_face_identity_trim 增 scan 臂：file 字段剥目录前缀只留文件名，tool 过滤
// 语义保持）；root/本机（identity_scoped=false）零变化。
#[cfg(test)]
mod i4_session_face_tests {
    use super::*;

    /// 单通道汇：捕获内核发出的原始 HTTP 请求（注入断言用），返回捕获的请求文本
    fn sink_capture(name: &str, args: &Value, reply_body: &str,
        scoped: bool) -> (Vec<String>, String) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let body = reply_body.to_string();
        let sink = std::thread::spawn(move || {
            let mut out = Vec::new();
            for _ in 0..1 {
                let (mut s, _) = listener.accept().expect("汇应收 1 个连接");
                s.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
                let mut buf = String::new();
                let mut tmp = [0u8; 4096];
                loop {
                    if let Some(hp) = buf.find("\r\n\r\n") {
                        let clen = buf[..hp].lines()
                            .find(|l| l.to_ascii_lowercase().starts_with("content-length:"))
                            .and_then(|l| l.split(':').nth(1))
                            .and_then(|v| v.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        if buf.len() >= hp + 4 + clen { break; }
                    }
                    match s.read(&mut tmp) { Ok(0) | Err(_) => break, Ok(n) =>
                        buf.push_str(&String::from_utf8_lossy(&tmp[..n])) }
                }
                out.push(buf);
                let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                    Content-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body);
                s.write_all(resp.as_bytes()).unwrap();
            }
            out
        });
        let base = format!("http://{addr}");
        let out_json = if scoped {
            let r = mcp_dispatch_scoped(&base, &json!({
                "jsonrpc":"2.0","id":1,"method":"tools/call",
                "params":{"name":name,"arguments":args.clone()}}),
                DispatchScope { auth: "tok".into(), readonly: false,
                    force_spaces: Some(vec!["alpha".into()]), owner_user: None }).unwrap();
            r["result"]["content"][0]["text"].as_str().unwrap().to_string()
        } else {
            call_kernel(&base, name, args).to_string()
        };
        (sink.join().unwrap(), out_json)
    }

    /// 面1（红=现状 EXEMPT 无注入）：身份作用域 upload_session 经 dispatch 到端点的
    /// POST 体须携带注入 space（授权首空间缺省）+ scope_spaces 授权集——端点落库
    /// 空间的传输前提（I3 forget/adjudicate 注入先例同款）
    #[test]
    fn i4_scoped_upload_session_injects_space() {
        let args = json!({"tool": "zcode", "messages": [
            {"role": "user", "content": "消息一内容"},
            {"role": "assistant", "content": "回复内容"}]});
        let (captured, _) = sink_capture("upload_session", &args,
            r#"{"ok":true,"file":"f.md","chunks":2}"#, true);
        let post = captured.iter().find(|c| c.contains("POST /api/session_upload"))
            .expect("upload_session 请求应到达汇");
        let body = post.split("\r\n\r\n").nth(1).unwrap_or("");
        assert!(body.contains("\"space\":\"alpha\""),
            "身份作用域 upload_session POST 体须含注入 space=alpha（授权首空间），实际: {body}");
        assert!(body.contains("\"scope_spaces\":[\"alpha\"]"),
            "身份作用域 upload_session POST 体须含注入 scope_spaces 授权集，实际: {body}");
    }

    /// 面1 对照（root 零变化锚）：root 直调 upload_session 不注入任何 space 字段
    ///（调用方未带即无——端点缺省 default 行为不变）
    #[test]
    fn i4_root_upload_session_no_injection() {
        let args = json!({"tool": "zcode", "messages": [
            {"role": "user", "content": "消息一内容"}]});
        let (captured, _) = sink_capture("upload_session", &args,
            r#"{"ok":true}"#, false);
        let post = captured.iter().find(|c| c.contains("POST /api/session_upload"))
            .expect("upload_session 请求应到达汇");
        let body = post.split("\r\n\r\n").nth(1).unwrap_or("");
        assert!(!body.contains("\"space\"") && !body.contains("scope_spaces"),
            "root 直调不得注入 space/scope_spaces（零变化锚），实际: {body}");
    }

    /// 面2（红=现状全路径外泄）：身份作用域 scan_sessions 应答 file 字段剥目录前缀
    /// 只留文件名；tool/size/mtime 保留（tool 过滤语义保持）
    #[test]
    fn i4_scoped_scan_sessions_paths_trimmed() {
        let reply = r#"[{"tool":"zcode","file":"/Users/xxx/.zcode/cli/rollout/sess-a.jsonl","size":123,"mtime":1770000000},
            {"tool":"codex","file":"/Users/xxx/.codex/sessions/2026/10/23/roll-b.jsonl","size":456,"mtime":1770000001}]"#;
        let (_, out) = sink_capture("scan_sessions", &json!({}), reply, true);
        assert!(!out.contains("/Users/"), "身份作用域不得外泄宿主目录前缀: {out}");
        assert!(out.contains("sess-a.jsonl") && out.contains("roll-b.jsonl"),
            "文件名本体保留（检索语义保持）: {out}");
        assert!(out.contains("\"tool\":\"zcode\"") && out.contains("\"tool\":\"codex\""),
            "tool 字段保留（tool 过滤语义保持）: {out}");
    }

    /// 面2 同端点别名（session_search 同款脱敏）
    #[test]
    fn i4_scoped_session_search_alias_trimmed() {
        let reply = r#"[{"tool":"zcode","file":"/Users/xxx/.zcode/cli/rollout/sess-c.jsonl","size":9,"mtime":1}]"#;
        let (_, out) = sink_capture("session_search", &json!({}), reply, true);
        assert!(!out.contains("/Users/") && out.contains("sess-c.jsonl"),
            "session_search 别名同款脱敏: {out}");
    }

    /// 面2 对照（root 零变化锚）：root 直调 scan_sessions 全路径原样
    #[test]
    fn i4_root_scan_sessions_full_paths_unchanged() {
        let reply = r#"[{"tool":"zcode","file":"/Users/xxx/.zcode/cli/rollout/sess-a.jsonl","size":123,"mtime":1770000000}]"#;
        let (_, out) = sink_capture("scan_sessions", &json!({}), reply, false);
        assert!(out.contains("/Users/xxx/.zcode/cli/rollout/sess-a.jsonl"),
            "root/本机全路径零变化: {out}");
    }

    /// 面2 纯函数（红=现状 trim 无 scan 臂）：非数组/错误对象形态不动，数组剥前缀
    #[test]
    fn i4_scan_trim_pure_shapes() {
        let mut arr = json!([
            {"tool":"zcode","file":"/Users/xxx/.zcode/cli/rollout/s.jsonl","size":1,"mtime":2},
            {"tool":"zcode","file":"bare.jsonl","size":3,"mtime":4}]);
        ops_face_identity_trim("scan_sessions", &mut arr);
        assert_eq!(arr[0]["file"], json!("s.jsonl"), "剥目录前缀只留文件名: {arr}");
        assert_eq!(arr[1]["file"], json!("bare.jsonl"), "无目录前缀原样: {arr}");
        assert_eq!(arr[0]["tool"], json!("zcode"), "tool 保留: {arr}");
        assert_eq!(arr[0]["size"], json!(1), "size 保留: {arr}");
        // 错误对象形态不动（非数组早退）
        let mut err = json!({"error": "内核不可达: /Users/xxx"});
        ops_face_identity_trim("scan_sessions", &mut err);
        assert!(err["error"].as_str().unwrap().contains("/Users/xxx"),
            "错误对象不经 scan 臂（早退，原样）: {err}");
        // 非 scan 名的数组形态不误伤
        let mut other = json!([{"file": "/Users/xxx/a.md"}]);
        ops_face_identity_trim("queue_status", &mut other);
        assert_eq!(other[0]["file"], json!("/Users/xxx/a.md"), "非 scan 工具不剥路径: {other}");
    }

    /// 面3（红=现状 schema 无 space）：upload_session/import_session 声明 space 参数
    ///（身份作用域内分发层注入授权空间，端点消费落库）
    #[test]
    fn i4_upload_import_schema_declare_space() {
        for t in ["upload_session", "import_session"] {
            let (_, _, s) = *TOOLS.iter().find(|x| x.0 == t).unwrap();
            let props = serde_json::from_str::<Value>(s).unwrap()["properties"]
                .as_object().unwrap().clone();
            assert!(props.contains_key("space"),
                "工具 {t} schema 须声明 space（身份作用域注入授权空间）: {t:?}");
        }
    }

    /// 面4（红=现状 EXEMPT）：upload_session/import_session 移入 SPACE_SCOPED_TOOLS
    ///（dispatch 注入 space+scope_spaces 的前提；三清单互斥由既有完备性测试把关）
    #[test]
    fn i4_upload_import_tools_moved_to_scoped() {
        for t in ["upload_session", "import_session"] {
            assert!(SPACE_SCOPED_TOOLS.contains(&t),
                "工具 {t} 须在 SPACE_SCOPED_TOOLS（身份会话落授权空间的前提）");
            assert!(!SPACE_EXEMPT_TOOLS.contains(&t),
                "工具 {t} 不得残留 SPACE_EXEMPT_TOOLS");
        }
        // viewer 语义保留锚：upload_session 仍是 READONLY_POST（viewer 会话回流写自己空间）
        assert!(tool_endpoint_readonly("POST /api/session_upload"),
            "upload_session 须保持 READONLY_POST（viewer 可回流自有会话）");
    }
}

// ═══ ：三清单移动互锁——写面收尾五工具终态锚 ═══
// 审计背景：后身份 key 写面仅剩三处公共区写例外（EXEMPT 台账遗留）——此处
// 收口：extract_memories→SCOPED（萃取落授权空间），artifact_create/artifact_update
// （D3 方案 a 对称关「能写不能读」）/queue_add/ingest_corpus（root 运维域定性）→
// UNSUPPORTED。留 EXEMPT 会让 /mcp 身份经机器令牌直达 handler（守卫不触发）=假拒。
#[cfg(test)]
mod w_three_list_interlock_tests {
    use super::*;

    /// W 终态锚1：extract_memories 归 SCOPED（dispatch 注入 space+scope_spaces →
    /// 端点 session_write_space 消费）且不残留 EXEMPT
    #[test]
    fn w_extract_memories_is_scoped_not_exempt() {
        assert!(SPACE_SCOPED_TOOLS.contains(&"extract_memories"),
            "extract_memories 须在 SPACE_SCOPED_TOOLS（萃取落授权空间）");
        assert!(!SPACE_EXEMPT_TOOLS.contains(&"extract_memories"),
            "extract_memories 不得残留 EXEMPT（假拒面：机器令牌直达 handler）");
        assert!(!SPACE_UNSUPPORTED_TOOLS.contains(&"extract_memories"), "不得双清单");
    }

    /// W 终态锚2：artifact_create/artifact_update/queue_add/ingest_corpus 归
    /// UNSUPPORTED（与 handler 守卫双面同拒）且不残留 EXEMPT
    #[test]
    fn w_four_tools_are_unsupported_not_exempt() {
        for name in ["artifact_create", "artifact_update", "queue_add", "ingest_corpus"] {
            assert!(SPACE_UNSUPPORTED_TOOLS.contains(&name),
                "{name} 须在 SPACE_UNSUPPORTED_TOOLS（身份定性拒）");
            assert!(!SPACE_EXEMPT_TOOLS.contains(&name),
                "{name} 不得残留 EXEMPT（/mcp 机器令牌直达=身份可用性假拒）");
            assert!(!SPACE_SCOPED_TOOLS.contains(&name), "{name} 不得双清单");
        }
    }

    /// W 终态锚3：EXEMPT 清单终态=纯脱敏/裁剪/无空间语义面（5 项），不残留任何
    /// 写工具
    #[test]
    fn w_exempt_list_final_state_trim_or_semanticless_only() {
        assert_eq!(SPACE_EXEMPT_TOOLS, &["scan_sessions", "session_search",
            "queue_status", "kg_stats", "follow_up"],
            "EXEMPT 终态仅剩脱敏（scan 双名）/裁剪（queue_status/kg_stats）/无空间语义（follow_up）");
    }

    /// W dispatch 拒绝行为锚：身份作用域内调用四 UNSUPPORTED 工具 → 统一
    /// 「暂不支持空间隔离」错误（真实走 TOOLS 表，不发 HTTP）
    #[test]
    fn w_unsupported_tools_denied_under_scope() {
        SPACE_FORCE.with(|c| *c.borrow_mut() = Some(vec!["default".into()]));
        READONLY_ONLY.with(|c| c.set(false));
        struct G;
        impl Drop for G { fn drop(&mut self) {
            SPACE_FORCE.with(|c| *c.borrow_mut() = None);
            READONLY_ONLY.with(|c| c.set(false));
        } }
        let _g = G;
        for name in ["artifact_create", "queue_add", "ingest_corpus"] {
            let r = call_kernel("http://127.0.0.1:1", name, &json!({"title": "x"}));
            let msg = r["error"].as_str().unwrap_or_default();
            assert!(msg.contains("空间隔离"), "工具 {name} 应被拒，实际: {msg}");
        }
    }

    /// W dispatch 注入行为锚：身份作用域内 extract_memories POST 体携带注入 space+
    /// scope_spaces（SCOPED 写面标准双注入，真实 HTTP 汇抓包；越权拒不发 HTTP——
    /// 汇只应收 1 个连接）
    #[test]
    fn w_extract_scoped_injection_at_dispatch() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let sink = std::thread::spawn(move || {
            let mut captured: Vec<String> = Vec::new();
            for _ in 0..1 {
                let (mut s, _) = listener.accept().expect("汇应收 1 个连接（越权拒不发 HTTP）");
                s.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
                let mut buf = String::new();
                let mut tmp = [0u8; 4096];
                loop {
                    if let Some(hp) = buf.find("\r\n\r\n") {
                        let clen = buf[..hp].lines()
                            .find(|l| l.to_ascii_lowercase().starts_with("content-length:"))
                            .and_then(|l| l.split(':').nth(1))
                            .and_then(|v| v.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        if buf.len() >= hp + 4 + clen { break; }
                    }
                    match s.read(&mut tmp) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => buf.push_str(&String::from_utf8_lossy(&tmp[..n])),
                    }
                }
                captured.push(buf);
                let body = r#"{"ok":true}"#;
                let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                    Content-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body);
                s.write_all(resp.as_bytes()).unwrap();
            }
            captured
        });
        let base = format!("http://{addr}");
        let call = |args: Value| mcp_dispatch_scoped(&base, &json!({
            "jsonrpc":"2.0","id":1,"method":"tools/call",
            "params":{"name":"extract_memories","arguments":args}}),
            DispatchScope { auth: "tok".into(), readonly: false,
                force_spaces: Some(vec!["alpha".into()]), owner_user: None }).unwrap();
        // 身份作用域缺省：注入首个授权空间 alpha + 授权集整集
        let r = call(json!({"content": "评审结论：【高】核心 Schema 变更前必须先在沙盒验证"}));
        assert!(!r["result"]["isError"].as_bool().unwrap_or(true), "注入后应正常调用");
        // 身份作用域显式越权：发 HTTP 前即拒（汇只收到 1 个连接）
        let r2 = call(json!({"content": "x", "space": "beta"}));
        assert!(r2["result"]["isError"].as_bool().unwrap_or(false));
        let msg = r2["result"]["content"][0]["text"].as_str().unwrap_or_default();
        assert!(msg.contains("不在该身份可访问范围"), "应拒白名单外 space，实际: {msg}");

        let captured = sink.join().unwrap();
        let post = captured.iter().find(|c| c.contains("POST /api/extract_memories"))
            .expect("extract_memories 请求应到达汇");
        let body = post.split("\r\n\r\n").nth(1).unwrap_or("");
        assert!(body.contains("\"space\":\"alpha\""),
            "POST 体须含注入 space=alpha，实际: {body}");
        assert!(body.contains("\"scope_spaces\":[\"alpha\"]"),
            "POST 体须含注入 scope_spaces 授权集，实际: {body}");
    }
}

// ═══ ：remember author 参数 + dispatch 注入 scope_owner ═══
// memories.owner 历史恒落 DDL 缺省 'shared'（作者溯源缺失）；此处接线：身份 key 通道
// owner=身份 user 名（dispatch 随体注入 scope_owner——机器令牌到达端点
// identity_principal_of=None，身份信息只能随体携带，与 space/scope_spaces 同信任
// 模型）、root/本机='root'；author 为声明性归因覆盖（取舍见 api_native remember_owner_of）。
#[cfg(test)]
mod o_owner_attribution_tests {
    use super::*;

    /// schema 显形：remember 增可选 author（字符串，人工归因覆盖；描述声明声明性
    /// 归因与响应回显 owner）
    #[test]
    fn o_remember_author_param_declared() {
        let (_, _, s) = *TOOLS.iter().find(|t| t.0 == "remember")
            .unwrap_or_else(|| panic!("remember 应在 TOOLS 表"));
        let sch: Value = serde_json::from_str(s).unwrap();
        let a = &sch["properties"]["author"];
        assert_eq!(a["type"], "string", "author 须为 string: {a}");
        let d = a["description"].as_str().unwrap_or_default();
        assert!(d.contains("attribution"), "author 须声明归因语义: {d}");
        assert!(d.contains("owner"), "author 须声明响应回显实际生效 owner: {d}");
        assert!(!sch["required"].as_array().map_or(false, |r|
                r.iter().any(|v| v.as_str() == Some("author"))),
            "author 为可选参数（缺省=通道身份）");
    }

    /// dispatch 注入：身份作用域 remember 调用随体注入 scope_owner=身份 user 名
    /// （红=现体无该字段）；space/scope_spaces 既有注入保持（同请求并存）。
    #[test]
    fn o_remember_dispatch_injects_scope_owner() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let sink = std::thread::spawn(move || {
            let mut captured: Vec<String> = Vec::new();
            {
                let (mut s, _) = listener.accept().expect("汇应收 1 个连接");
                s.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
                let mut buf = String::new();
                let mut tmp = [0u8; 4096];
                loop {
                    if let Some(hp) = buf.find("\r\n\r\n") {
                        let clen = buf[..hp].lines()
                            .find(|l| l.to_ascii_lowercase().starts_with("content-length:"))
                            .and_then(|l| l.split(':').nth(1))
                            .and_then(|v| v.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        if buf.len() >= hp + 4 + clen { break; }
                    }
                    match s.read(&mut tmp) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => buf.push_str(&String::from_utf8_lossy(&tmp[..n])),
                    }
                }
                captured.push(buf);
                let body = r#"{"ok":true}"#;
                let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                    Content-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body);
                s.write_all(resp.as_bytes()).unwrap();
            }
            captured
        });
        let base = format!("http://{addr}");
        let r = mcp_dispatch_scoped(&base, &json!({
            "jsonrpc":"2.0","id":1,"method":"tools/call",
            "params":{"name":"remember","arguments":{"content":"O票身份归因正文"}}}),
            DispatchScope { auth: "tok".into(), readonly: false,
                force_spaces: Some(vec!["alpha".into()]),
                owner_user: Some("bot_demo".into()) }).unwrap();
        assert!(!r["result"]["isError"].as_bool().unwrap_or(true), "调用应成功: {r}");
        let captured = sink.join().unwrap();
        let post = captured.iter().find(|c| c.contains("POST /api/remember"))
            .expect("remember 请求应到达汇");
        let body = post.split("\r\n\r\n").nth(1).unwrap_or("");
        assert!(body.contains("\"scope_owner\":\"bot_demo\""),
            "remember 体须含注入 scope_owner=身份 user 名（红=缺失）: {body}");
        assert!(body.contains("\"space\":\"alpha\""),
            "既有 space 注入保持（SCOPED 同请求并存）: {body}");
        assert!(body.contains("\"scope_spaces\":[\"alpha\"]"),
            "既有 scope_spaces 授权集注入保持: {body}");
    }

    /// graph_search / recall_with_evidence 同走 scope_caller 权威注入
    #[test]
    fn u3b_inject_covers_graph_search_and_recall_with_evidence() {
        for tool in ["graph_search", "recall_with_evidence"] {
            let mut args = json!({"query": "实体检索", "scope_caller": "fake"});
            inject_scope_caller(tool, &mut args, Some("bot_demo"));
            assert_eq!(args["scope_caller"], json!("mcp:bot_demo"), "{tool} 须权威注入 scope_caller");
            let mut root_args = json!({"query": "实体检索"});
            inject_scope_caller(tool, &mut root_args, None);
            assert_eq!(root_args["scope_caller"], json!("mcp:root"), "{tool} root 轨须注入 mcp:root");
        }
    }
}

// ═══ ：GET 通道多空间注入——dispatch 层缺省注入升级 ═══
// 红=现状：SCOPED GET 工具缺省注入 space=首授权空间（space_gate 单值），多空间
// 身份经 /mcp 的 GET 读面只见首空间。目标：缺省注入 space=全授权集逗号串（端点
// 消费端 G4 多空间化配套）；显式单 space 注入单值零变化；POST 写面注入单值
// 零变化（space_gate 本体不动）。
#[cfg(test)]
mod g4_dispatch_get_multi_tests {
    use super::*;

    /// 一次性 HTTP 汇：收 1 个请求返回 200（scoped_space_injection_at_dispatch 同款；
    /// U3b 起 pub(crate)——u3b_search_caller_tests 跨测试模块复用，不另搭服务器）
    pub(crate) fn one_shot_sink() -> (String, std::thread::JoinHandle<String>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let sink = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().expect("汇应收 1 个连接");
            s.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
            let mut buf = String::new();
            let mut tmp = [0u8; 4096];
            loop {
                if let Some(hp) = buf.find("\r\n\r\n") {
                    let clen = buf[..hp].lines()
                        .find(|l| l.to_ascii_lowercase().starts_with("content-length:"))
                        .and_then(|l| l.split(':').nth(1))
                        .and_then(|v| v.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    if buf.len() >= hp + 4 + clen { break; }
                }
                match s.read(&mut tmp) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => buf.push_str(&String::from_utf8_lossy(&tmp[..n])),
                }
            }
            let body = r#"[]"#;
            let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                Content-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body);
            let _ = s.write_all(resp.as_bytes());
            buf
        });
        (format!("http://{addr}"), sink)
    }

    fn call_via_dispatch(base: &str, name: &str, args: Value, force: Vec<String>) -> Value {
        mcp_dispatch_scoped(base, &json!({
            "jsonrpc":"2.0","id":1,"method":"tools/call",
            "params":{"name":name,"arguments":args}}),
            DispatchScope { auth: "tok".into(), readonly: false,
                force_spaces: Some(force), owner_user: None }).unwrap()
    }

    /// 红（缺省注入）：双空间身份 SCOPED GET 工具缺省 → space=alpha,beta 全授权集
    ///（红=现状 space=alpha 首空间）；scope_spaces 逗号串照常携带（现行 I1 注入保持）。
    #[test]
    fn g4_dispatch_get_default_injects_full_authorized_set() {
        let (base, sink) = one_shot_sink();
        let r = call_via_dispatch(&base, "list_flags", json!({}),
            vec!["alpha".into(), "beta".into()]);
        assert!(!r["result"]["isError"].as_bool().unwrap_or(true), "{r}");
        let get = sink.join().unwrap();
        let req_line = get.lines().next().unwrap_or_default();
        assert!(req_line.contains("space=alpha%2Cbeta"),
            "缺省注入须为全授权集逗号串（urlencode 后 %2C）（红=现状 space=alpha）: {req_line}");
        assert!(req_line.contains("scope_spaces=alpha%2Cbeta"),
            "scope_spaces 逗号串注入保持（I1 现行）: {req_line}");
    }

    /// 显式单 space：注入单值零变化（向后兼容锚）。
    #[test]
    fn g4_dispatch_get_explicit_single_unchanged() {
        let (base, sink) = one_shot_sink();
        let r = call_via_dispatch(&base, "list_flags", json!({"space": "beta"}),
            vec!["alpha".into(), "beta".into()]);
        assert!(!r["result"]["isError"].as_bool().unwrap_or(true), "{r}");
        let req_line = sink.join().unwrap().lines().next().unwrap_or_default().to_string();
        assert!(req_line.contains("space=beta") && !req_line.contains("space=alpha"),
            "显式单空间注入单值零变化: {req_line}");
    }

    /// 显式逗号多 space（调用方自传）：逐段校验放行并注入原串；越权段发 HTTP 前拒。
    #[test]
    fn g4_dispatch_get_explicit_multi_validated() {
        // 越权段：不发 HTTP（汇无人接收即超时——用立即 drop 的 listener 探断言，
        // 直接断 error 即可，不发请求）
        let r = call_via_dispatch("http://127.0.0.1:1", "list_flags",
            json!({"space": "alpha,secret"}), vec!["alpha".into(), "beta".into()]);
        let msg = r["result"]["content"][0]["text"].as_str().unwrap_or_default();
        assert!(msg.contains("空间 secret 不在"),
            "越权段发 HTTP 前拒（逐段文案——红=现状字面串拒「空间 alpha,secret 不在」）: {msg}");
        // 授权内双空间：到达汇的查询串携带原逗号串
        let (base, sink) = one_shot_sink();
        let r2 = call_via_dispatch(&base, "list_flags", json!({"space": "beta,alpha"}),
            vec!["alpha".into(), "beta".into()]);
        assert!(!r2["result"]["isError"].as_bool().unwrap_or(true), "{r2}");
        let req_line = sink.join().unwrap().lines().next().unwrap_or_default().to_string();
        assert!(req_line.contains("space=beta%2Calpha"),
            "显式逗号串校验后原样注入: {req_line}");
    }

    /// POST 写面零变化锚：双空间身份写工具缺省仍注入单值 space（首授权）+
    /// scope_spaces 数组（现行 ），不逗号串化。
    #[test]
    fn g4_dispatch_post_write_single_space_unchanged() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let sink = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            s.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
            let mut buf = String::new();
            let mut tmp = [0u8; 4096];
            loop {
                if let Some(hp) = buf.find("\r\n\r\n") {
                    let clen = buf[..hp].lines()
                        .find(|l| l.to_ascii_lowercase().starts_with("content-length:"))
                        .and_then(|l| l.split(':').nth(1))
                        .and_then(|v| v.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    if buf.len() >= hp + 4 + clen { break; }
                }
                match s.read(&mut tmp) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => buf.push_str(&String::from_utf8_lossy(&tmp[..n])),
                }
            }
            let body = r#"{"ok":true}"#;
            let resp = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body);
            let _ = s.write_all(resp.as_bytes());
            buf
        });
        let r = call_via_dispatch(&format!("http://{addr}"), "remember",
            json!({"content": "正文"}), vec!["alpha".into(), "beta".into()]);
        assert!(!r["result"]["isError"].as_bool().unwrap_or(true), "{r}");
        let body = sink.join().unwrap().split("\r\n\r\n").nth(1).unwrap_or("").to_string();
        assert!(body.contains("\"space\":\"alpha\""),
            "POST 写面缺省仍注入单值首授权空间（零变化锚）: {body}");
        assert!(body.contains("\"scope_spaces\":[\"alpha\",\"beta\"]"),
            "POST scope_spaces 数组注入保持（Critical-3 现行）: {body}");
        assert!(!body.contains("\"space\":\"alpha,beta\""),
            "POST 写面不得逗号串化: {body}");
    }
}

// ═══ inputSchema 瘦身锚 + core 档契约 ═══
// 瘦身锚：每工具 schema ≤600（swm ≤1200 / fs_find ≤700 两特例）+ 总量 ≤12,000 +
// 结构哈希（去 description 后全量 canonical 串）——防「顺手改结构」的常驻闸。
// 档位契约：core 恰 8 件顺序同 TOOLS、full 全表零变化、档外工具拒文案精确匹配、
// ProfileGuard Drop 恢复、profile_norm 从窄归一。
#[cfg(test)]
mod u2_profile_slim_tests {
    use super::*;

    /// 验收口径（U2 打回重做，语义优先于字符数）：例外表上限——search_work_memory
    /// ≤1,400（15 参数检索面）；fs_find、remember ≤800（9 参数结构骨架 / 7 参数判重
    /// 红线与双时间轴语义）；其余 ≤650。总量 ≤13,500（改前基线 15,874）。
    /// 原则：description 必保参数含义/缺省值/条件必填/格式/一条关键约束，只删机制注记。
    const CAP_SEARCH_WORK_MEMORY: usize = 1550;
    const CAP_FS_FIND: usize = 1000;
    const CAP_REMEMBER: usize = 1100;
    const CAP_SEARCH_SESSIONS: usize = 1150;
    const CAP_DEFAULT: usize = 650;
    /// upload_session 新增可选 cwd（+59 字，合计 13,528），
    /// 按 U2「语义优先、超限调整上限不砍语义」原则上调至 13,600。
    /// impact_scan 入表（484 字）
    /// 与 remember 新增可选 valid_until（76 字），合计 14,092，按同原则上调至 14,100。
    /// Session V2 Phase 2A：search_sessions 入表，总量上限上调至 14,900。
    /// T1.1: expose export_key/format/redact/recent on search_sessions, raising cap to 15,200.
    /// T5.2: expose source_kind on remember and prefix on fs_find, raising cap to 15,600.
    /// I1.3: translate tool & parameter descriptions to English, raising total cap to 18,500
    /// (and search_work_memory=1550, fs_find=1000, remember=1100, search_sessions=1150).
    const CAP_TOTAL: usize = 18_500;

    /// 去掉所有 description 键后的 schema 全量 canonical 串（工具名+\u{1}+JSON+\n 逐工具拼接）。
    /// serde_json Map=BTreeMap：to_string 键序稳定，哈希跨平台可复现。
    fn stripped_schema_canonical() -> String {
        fn strip(v: &Value) -> Value {
            match v {
                Value::Object(m) => Value::Object(
                    m.iter().filter(|(k, _)| k.as_str() != "description")
                        .map(|(k, x)| (k.clone(), strip(x))).collect()),
                Value::Array(a) => Value::Array(a.iter().map(strip).collect()),
                other => other.clone(),
            }
        }
        let mut text = String::new();
        for (name, _, s) in TOOLS.iter() {
            let v: Value = serde_json::from_str(s)
                .unwrap_or_else(|e| panic!("工具 {name} schema 非法: {e}"));
            text.push_str(name);
            text.push('\u{1}');
            text.push_str(&strip(&v).to_string());
            text.push('\n');
        }
        text
    }

    fn schema_structure_hash() -> u64 {
        use std::hash::Hasher;
        let mut h = std::collections::hash_map::DefaultHasher::new();
        h.write(stripped_schema_canonical().as_bytes());
        h.finish()
    }

    /// 结构哈希锚：required/枚举值/参数名/类型/example 任一改动（哪怕顺手加一键）
    /// 都会改变哈希而失败；只改 description 文本不受影响。改结构须有明确依据并同步
    /// 更新本锚与 docs/MCP-RUST-DESIGN.md「工具实现说明」。
    #[test]
    fn u2_schema_structure_hash_anchor() {
        let actual = schema_structure_hash();
        assert_eq!(actual, u2::STRUCT_HASH,
            "schema 结构漂移（去 description 后不等）——U2 落地哈希 {actual:#x}；\
             如属有票结构改动，请同步更新 u2::STRUCT_HASH 与 docs/MCP-RUST-DESIGN.md");
    }

    /// 长度上限锚（验收例外表口径）：每工具 ≤650（例外：search_work_memory ≤1,400、
    /// fs_find/remember ≤800）+ 合计 ≤13,500。上限内语义优先——description 必保
    /// 含义/缺省/条件必填/格式/关键约束；超限须回规范，不得砍语义凑数。
    #[test]
    fn u2_schema_length_anchors() {
        let mut total = 0usize;
        for (name, _, s) in TOOLS.iter() {
            let n = s.chars().count();
            let cap = match *name {
                "search_work_memory" => CAP_SEARCH_WORK_MEMORY,
                "fs_find" => CAP_FS_FIND,
                "remember" => CAP_REMEMBER,
                "search_sessions" => CAP_SEARCH_SESSIONS,
                _ => CAP_DEFAULT,
            };
            assert!(n <= cap,
                "工具 {name} inputSchema {n} 字符超上限 {cap}（U2 瘦身锚——语义优先，\
                 超限须重新评估上限，不得砍语义凑数）");
            total += n;
        }
        assert!(total <= CAP_TOTAL,
            "53 工具 inputSchema 合计 {total} 字符超上限（U2 总量锚；Session V2 2A 因新增 \
             search_sessions 上调，见 CAP_TOTAL 注释）");
    }

    #[test]
    fn t52_remember_source_kind_and_fs_find_prefix_declared() {
        let (_, _, rem_raw) = TOOLS.iter().find(|t| t.0 == "remember").unwrap();
        let rem: Value = serde_json::from_str(rem_raw).unwrap();
        let sk_enum = rem["properties"]["source_kind"]["enum"].as_array().unwrap();
        assert_eq!(
            sk_enum.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>(),
            ["human_explicit", "agent_experience", "tool_trace", "llm_inferred"]
        );

        let (_, _, fs_raw) = TOOLS.iter().find(|t| t.0 == "fs_find").unwrap();
        let fs: Value = serde_json::from_str(fs_raw).unwrap();
        assert_eq!(fs["properties"]["prefix"]["type"], "string");
    }

    /// core 档恰含约定 8 工具、顺序同 TOOLS；CORE_PROFILE_TOOLS 常量与清单一致
    #[test]
    fn u2_core_catalog_exactly_eight_in_tools_order() {
        assert_eq!(CORE_PROFILE_TOOLS.len(), 8, "CORE_PROFILE_TOOLS 须恰 8 项");
        let core = tools_catalog_for("core").as_array().unwrap().clone();
        assert_eq!(core.len(), 8, "core 档 tools/list 须恰 8 件");
        let expected: Vec<&str> = TOOLS.iter().map(|t| t.0)
            .filter(|n| CORE_PROFILE_TOOLS.contains(n)).collect();
        let got: Vec<&str> = core.iter()
            .map(|t| t["name"].as_str().unwrap_or_default()).collect();
        assert_eq!(got, expected, "core 档成员与顺序须同 TOOLS 过滤结果");
        for n in ["search_work_memory", "recall_with_evidence", "remember", "context_pack",
                  "wiki_read", "graph_search", "fs_find", "upload_session"] {
            assert!(got.contains(&n), "core 档须含 {n}");
        }
    }

    /// full 档 tools/list 与 TOOLS 全表逐一相等（名称与顺序）；无参 tools_catalog 恒=全表
    #[test]
    fn u2_full_catalog_matches_tools_table() {
        let full = tools_catalog_for("full").as_array().unwrap().clone();
        let noarg = tools_catalog().as_array().unwrap().clone();
        assert_eq!(full.len(), TOOLS.len(), "full 档须全表");
        assert_eq!(full, noarg, "无参 tools_catalog() 恒=full 全表（53 锁不动）");
        for (i, (name, _, _)) in TOOLS.iter().enumerate() {
            assert_eq!(full[i]["name"].as_str().unwrap(), *name,
                "full 档第 {i} 项顺序漂移（须同 TOOLS）");
        }
    }

    /// core 档调档外工具 → 分发层即拒且文案精确等于约定值（契约文案，改文案须同步
    /// 本测试与 skill.md/CLI-GUIDE.md）；档内工具不被档位闸拦截
    #[test]
    fn u2_core_profile_blocks_out_of_profile_tools() {
        let _g = ProfileGuard::new("core");
        for name in ["list_crystals", "queue_add", "artifact_create", "adjudicate"] {
            let r = call_kernel("http://127.0.0.1:1", name, &json!({}));
            assert_eq!(r["error"].as_str().unwrap_or_default(),
                "该工具不在 core 档，需 full 档",
                "core 档外工具错误文案须精确匹配（不发 HTTP）: {r}");
        }
        // 档内工具通过档位闸（不可达地址触发「内核不可达」而非档位文案）
        let r = call_kernel("http://127.0.0.1:1", "fs_find", &json!({"op": "ls"}));
        assert_ne!(r["error"].as_str().unwrap_or_default(),
            "该工具不在 core 档，需 full 档", "档内工具不得被档位闸拦截: {r}");
    }

    /// ProfileGuard Drop 后档位恢复（线程局部不残留——spawn_blocking 池线程复用前提）
    #[test]
    fn u2_profile_guard_restores_on_drop() {
        assert!(mcp_profile().is_none(), "测试线程起点档位须为未设");
        {
            let _g = ProfileGuard::new("core");
            assert_eq!(mcp_profile().as_deref(), Some("core"));
        }
        assert!(mcp_profile().is_none(), "Drop 后档位须清空（防污染后续请求）");
    }

    /// tools/list 分发按档位出表：缺省 full=53 件、core=8 件、守卫 Drop 后回 53
    #[test]
    fn u2_tools_list_dispatch_respects_profile() {
        let req = json!({"jsonrpc":"2.0","id":1,"method":"tools/list"});
        let n = |v: &Value| v["result"]["tools"].as_array().unwrap().len();
        assert_eq!(n(&mcp_dispatch("http://127.0.0.1:1", &req).unwrap()), 53);
        {
            let _g = ProfileGuard::new("core");
            assert_eq!(n(&mcp_dispatch("http://127.0.0.1:1", &req).unwrap()), 8);
        }
        assert_eq!(n(&mcp_dispatch("http://127.0.0.1:1", &req).unwrap()), 53,
            "守卫 Drop 后 tools/list 须回 full 全表");
    }

    /// profile_norm：None/full/非法值一律 full；仅字面 "core"→core（从窄不放宽）
    #[test]
    fn u2_profile_norm_cases() {
        assert_eq!(profile_norm(None), "full");
        assert_eq!(profile_norm(Some("full")), "full");
        assert_eq!(profile_norm(Some("core")), "core");
        assert_eq!(profile_norm(Some("")), "full", "空串非法→full");
        assert_eq!(profile_norm(Some("Core")), "full", "大小写敏感，非法值→full");
        assert_eq!(profile_norm(Some("coore")), "full", "拼错→full");
        assert_eq!(profile_norm(Some("core ")), "full", "带空白非法→full（调用方负责 trim）");
    }
}

/// U2 落地时的结构哈希常量（独立 mod：测试断言可读、更新位置单一；仅测试构建）
#[cfg(test)]
mod u2 {
    /// 去掉 description 后 53 工具 schema 全量 canonical 串的 DefaultHasher 哈希。
    /// U2 落地值；结构改动（required/枚举/参数名/类型/example）必须持票同步更新。
    /// 更新：context_bundle 新增可选参数 cwd（0x8c2bd62b4ec89381）。
    /// SESSION-ROUTE 票T3 更新：upload_session 新增可选参数 cwd（0x4f3f6a696d536453）。
    /// impact_scan 入表、remember 新增可选 valid_until
    /// （0xcc96a0497ad0fd13）。
    /// Session V2 Phase 2A更新：search_sessions 入表（0x791feefbdff9ce19）。
    /// OSS 开源示例脱敏更新：example ticket 与 note 改用通用占位（0x2e3768e3de9744f0）。
    /// T1.1: search_sessions exposes export_key/format/redact/recent (0x6cf0f899dd668ed7).
    pub const STRUCT_HASH: u64 = 0x86242248bd2eac38;
}

// ═══ ：scope_caller 纯函数 + 分发链注入测试 ═══
// 端到端复用 g4_dispatch_get_multi_tests:one_shot_sink（此处将其改 pub(crate)
// 供跨测试模块复用——一次性 HTTP 汇，不另搭服务器设施）。
#[cfg(test)]
mod u3b_search_caller_tests {
    use super::*;

    // (a) scope_caller_tag：三档取值 ----

    /// 身份作用域（SCOPE_USER=Some(非空)）→ mcp:<user>
    #[test]
    fn u3b_scope_caller_tag_identity_user() {
        assert_eq!(scope_caller_tag(Some("bot_demo")), "mcp:bot_demo");
    }

    /// root 轨（SCOPE_USER=None）→ mcp:root
    #[test]
    fn u3b_scope_caller_tag_root_track() {
        assert_eq!(scope_caller_tag(None), "mcp:root");
    }

    /// 空串同 None（防空身份名产出 "mcp:" 残标）→ mcp:root
    #[test]
    fn u3b_scope_caller_tag_empty_user_falls_to_root() {
        assert_eq!(scope_caller_tag(Some("")), "mcp:root");
    }

    // (b) inject_scope_caller：目标工具 / 权威覆盖 / 非对象零变化 ----

    /// 仅 search_work_memory 注入；其它工具（含同端点族 remember）不动
    #[test]
    fn u3b_inject_targets_search_work_memory_only() {
        let mut args = json!({"query": "检索词"});
        inject_scope_caller("search_work_memory", &mut args, Some("bot_demo"));
        assert_eq!(args["scope_caller"], json!("mcp:bot_demo"), "目标工具须注入");
        let mut other = json!({"content": "正文"});
        inject_scope_caller("remember", &mut other, Some("bot_demo"));
        assert!(other.get("scope_caller").is_none(), "非目标工具不得注入: {other}");
    }

    /// 权威注入覆盖调用方自带值——身份作用域与 root 轨都覆盖（防伪造他调用方标签）
    #[test]
    fn u3b_inject_overrides_caller_supplied_value() {
        let mut args = json!({"query": "x", "scope_caller": "fake"});
        inject_scope_caller("search_work_memory", &mut args, Some("bot_demo"));
        assert_eq!(args["scope_caller"], json!("mcp:bot_demo"), "身份作用域须覆盖自带值");
        let mut root_args = json!({"query": "x", "scope_caller": "fake"});
        inject_scope_caller("search_work_memory", &mut root_args, None);
        assert_eq!(root_args["scope_caller"], json!("mcp:root"), "root 轨同样覆盖");
    }

    /// args 非对象（数组/字符串/Null）不 panic、零变化（as_object_mut 早退）
    #[test]
    fn u3b_inject_non_object_args_no_panic() {
        let mut arr = json!(["x"]);
        inject_scope_caller("search_work_memory", &mut arr, Some("bot_demo"));
        assert_eq!(arr, json!(["x"]), "数组形态零变化不 panic");
        let mut s = json!("裸串");
        inject_scope_caller("search_work_memory", &mut s, None);
        assert_eq!(s, json!("裸串"), "字符串形态零变化不 panic");
        let mut n = Value::Null;
        inject_scope_caller("search_work_memory", &mut n, None);
        assert_eq!(n, Value::Null, "Null 形态零变化不 panic");
    }

    // (c) 端到端：分发链外发请求体断言（复用 one_shot_sink HTTP 汇） ----

    /// root 轨端到端：mcp_dispatch_scoped（force=None/owner=None）外发体含
    /// "scope_caller":"mcp:root"；调用方自带的 fake 值被权威覆盖（红=缺失/未覆盖）
    #[test]
    fn u3b_dispatch_root_track_body_carries_scope_caller_root() {
        let (base, sink) = super::g4_dispatch_get_multi_tests::one_shot_sink();
        let r = mcp_dispatch_scoped(&base, &json!({
            "jsonrpc":"2.0","id":1,"method":"tools/call",
            "params":{"name":"search_work_memory",
                "arguments":{"query":"x","scope_caller":"fake"}}}),
            DispatchScope { auth: "tok".into(), readonly: false,
                force_spaces: None, owner_user: None }).unwrap();
        assert!(!r["result"]["isError"].as_bool().unwrap_or(true), "调用应成功: {r}");
        let body = sink.join().unwrap().split("\r\n\r\n").nth(1).unwrap_or("").to_string();
        assert!(body.contains("\"scope_caller\":\"mcp:root\""),
            "root 轨外发体须含 mcp:root 标记（红=缺失）: {body}");
        assert!(!body.contains("fake"),
            "调用方自带 scope_caller 须被权威覆盖: {body}");
    }

    /// 身份作用域端到端：SCOPE_USER 经 call_kernel 传入注入——外发体含
    /// "mcp:bot_demo"；既有 space/scope_spaces 注入保持（同请求并存）
    #[test]
    fn u3b_dispatch_identity_scope_body_carries_scope_caller_user() {
        let (base, sink) = super::g4_dispatch_get_multi_tests::one_shot_sink();
        let r = mcp_dispatch_scoped(&base, &json!({
            "jsonrpc":"2.0","id":1,"method":"tools/call",
            "params":{"name":"search_work_memory","arguments":{"query":"x"}}}),
            DispatchScope { auth: "tok".into(), readonly: false,
                force_spaces: Some(vec!["alpha".into()]),
                owner_user: Some("bot_demo".into()) }).unwrap();
        assert!(!r["result"]["isError"].as_bool().unwrap_or(true), "调用应成功: {r}");
        let body = sink.join().unwrap().split("\r\n\r\n").nth(1).unwrap_or("").to_string();
        assert!(body.contains("\"scope_caller\":\"mcp:bot_demo\""),
            "身份作用域外发体须含 mcp:bot_demo 标记（红=缺失）: {body}");
        assert!(body.contains("\"space\":\"alpha\""),
            "既有 space 注入保持（SCOPED 同请求并存）: {body}");
        assert!(body.contains("\"scope_spaces\":[\"alpha\"]"),
            "既有 scope_spaces 授权集注入保持: {body}");
    }

    /// graph_search / recall_with_evidence 同走 scope_caller 权威注入
    #[test]
    fn u3b_inject_covers_graph_search_and_recall_with_evidence() {
        for tool in ["graph_search", "recall_with_evidence"] {
            let mut args = json!({"query": "实体检索", "scope_caller": "fake"});
            inject_scope_caller(tool, &mut args, Some("bot_demo"));
            assert_eq!(args["scope_caller"], json!("mcp:bot_demo"), "{tool} 须权威注入 scope_caller");
            let mut root_args = json!({"query": "实体检索"});
            inject_scope_caller(tool, &mut root_args, None);
            assert_eq!(root_args["scope_caller"], json!("mcp:root"), "{tool} root 轨须注入 mcp:root");
        }
    }
}

// ═══ ：context_bundle 的 cwd 参数（ 白名单项） ═══
#[cfg(test)]
mod route_context_bundle_cwd_tests {
    use super::*;

    /// 身份轨分发调用小helper（DispatchScope 是文件级 pub 类型，直接复用）
    fn dispatch_identity(base: &str, args: Value, force: Vec<String>) -> Value {
        mcp_dispatch_scoped(base, &json!({
            "jsonrpc":"2.0","id":1,"method":"tools/call",
            "params":{"name":"context_bundle","arguments":args}}),
            DispatchScope { auth: "tok".into(), readonly: false,
                force_spaces: Some(force), owner_user: None }).unwrap()
    }

    /// inputSchema 多一个 cwd 属性：type=string、description 声明路由语义；required
    /// 无变化（cwd 可选）
    #[test]
    fn route_context_bundle_schema_declares_cwd() {
        let (_, _, s) = TOOLS.iter().find(|t| t.0 == "context_bundle")
            .unwrap_or_else(|| panic!("工具 context_bundle 应在 TOOLS 表"));
        let schema: Value = serde_json::from_str(s).unwrap();
        let cwd = &schema["properties"]["cwd"];
        assert_eq!(cwd["type"], serde_json::json!("string"), "cwd 须声明 type=string: {schema}");
        let d = cwd["description"].as_str().unwrap_or_default();
        assert!(d.contains("Working directory") && d.contains("routed"),
            "cwd description 须声明工作目录/路由语义: {d}");
        assert!(schema.get("required").is_none() || schema["required"].as_array()
            .map(|a| !a.iter().any(|r| r == "cwd")).unwrap_or(true),
            "cwd 不得进 required（可选参数）");
    }

    /// 分发测试：mcp_call 形态（call_kernel GET）带 cwd → 请求行 query 含 urlencode 后
    /// 的 cwd=（路径含空格/& 安全）；身份分发路径 cwd 原样透传不吞
    #[test]
    fn route_dispatch_cwd_urlencoded_in_request_line() {
        // root 轨：{"cwd": "/x y/a&b"} → cwd=%2Fx%20y%2Fa%26b
        let (base, sink) = super::g4_dispatch_get_multi_tests::one_shot_sink();
        let r = call_kernel(&base, "context_bundle", &json!({"cwd": "/x y/a&b"}));
        assert!(r.get("error").is_none(), "调用应成功: {r}");
        let req_line = sink.join().unwrap().lines().next().unwrap_or_default().to_string();
        assert!(req_line.contains("cwd=%2Fx%20y%2Fa%26b"),
            "请求行 query 须含 urlencode 后的 cwd（值原样编码）: {req_line}");
        assert!(req_line.starts_with("GET /api/v2/context/bundle?"),
            "请求应打到 context_bundle 端点: {req_line}");
        // 身份轨：SCOPED 注入 space/scope_spaces 与 cwd 并存
        let (base2, sink2) = super::g4_dispatch_get_multi_tests::one_shot_sink();
        let r2 = dispatch_identity(&base2, json!({"cwd": "/ws/proj"}), vec!["alpha".into()]);
        assert!(!r2["result"]["isError"].as_bool().unwrap_or(true), "调用应成功: {r2}");
        let req2 = sink2.join().unwrap().lines().next().unwrap_or_default().to_string();
        assert!(req2.contains("cwd=%2Fws%2Fproj"), "身份轨 cwd 透传: {req2}");
        assert!(req2.contains("space=alpha"), "SCOPED space 注入保持: {req2}");
    }

    /// 不带 cwd 时请求行与现状逐字节相同（root 无参 → 无查询串）
    #[test]
    fn route_dispatch_no_cwd_request_line_unchanged() {
        let (base, sink) = super::g4_dispatch_get_multi_tests::one_shot_sink();
        let r = call_kernel(&base, "context_bundle", &json!({}));
        assert!(r.get("error").is_none(), "调用应成功: {r}");
        let req_line = sink.join().unwrap().lines().next().unwrap_or_default().to_string();
        assert_eq!(req_line, "GET /api/v2/context/bundle HTTP/1.1",
            "不带 cwd 请求行与现状逐字节相同（无查询串）: {req_line:?}");
    }
}

// ═══ SESSION-ROUTET3：upload_session 的 cwd 参数与分发透传 ═══
#[cfg(test)]
mod session_route_upload_cwd_tests {
    use super::*;

    fn dispatch_upload(base: &str, args: Value, force: Option<Vec<String>>) -> Value {
        mcp_dispatch_scoped(base, &json!({
            "jsonrpc":"2.0","id":1,"method":"tools/call",
            "params":{"name":"upload_session","arguments":args}}),
            DispatchScope { auth: "tok".into(), readonly: false,
                force_spaces: force, owner_user: None }).unwrap()
    }

    #[test]
    fn session_route_upload_schema_declares_cwd() {
        let (_, _, s) = TOOLS.iter().find(|t| t.0 == "upload_session")
            .unwrap_or_else(|| panic!("工具 upload_session 应在 TOOLS 表"));
        let schema: Value = serde_json::from_str(s).unwrap();
        let cwd = &schema["properties"]["cwd"];
        assert_eq!(cwd["type"], serde_json::json!("string"), "cwd 须声明 type=string: {schema}");
        let d = cwd["description"].as_str().unwrap_or_default();
        assert!(d.contains("Working directory") && d.contains("routes"),
            "cwd description 须声明工作目录/路由语义: {d}");
        assert!(schema["required"].as_array().map(|a| !a.iter().any(|r| r == "cwd")).unwrap_or(true),
            "cwd 不得进 required");
    }

    #[test]
    fn session_route_upload_dispatch_cwd_and_scope_behavior() {
        let msgs = json!([{"role":"user","content":"1"},{"role":"assistant","content":"2"},{"role":"user","content":"3"}]);
        // 1. root 轨带 cwd → 透传 cwd
        let (b1, s1) = super::g4_dispatch_get_multi_tests::one_shot_sink();
        let r1 = dispatch_upload(&b1, json!({"tool":"zcode","messages":msgs,"cwd":"/ws/team"}), None);
        assert!(!r1["result"]["isError"].as_bool().unwrap_or(true), "{r1}");
        let body1: Value = serde_json::from_str(s1.join().unwrap().split("\r\n\r\n").nth(1).unwrap_or("{}")).unwrap();
        assert_eq!(body1["cwd"], json!("/ws/team"));
        assert!(body1.get("space").is_none());

        // 2. 身份轨带 cwd 且未指定 space → 只注入 scope_spaces，不强塞 space=allowed[0]，让端点走 cwd 路由
        let (b2, s2) = super::g4_dispatch_get_multi_tests::one_shot_sink();
        let r2 = dispatch_upload(&b2, json!({"tool":"zcode","messages":msgs,"cwd":"/ws/team"}),
            Some(vec!["alpha".into(), "sp_ws".into()]));
        assert!(!r2["result"]["isError"].as_bool().unwrap_or(true), "{r2}");
        let body2: Value = serde_json::from_str(s2.join().unwrap().split("\r\n\r\n").nth(1).unwrap_or("{}")).unwrap();
        assert_eq!(body2["cwd"], json!("/ws/team"));
        assert_eq!(body2["scope_spaces"], json!(["alpha", "sp_ws"]));
        assert!(body2.get("space").is_none(), "未传 space 且带 cwd 时不得强塞 allowed[0]: {body2}");

        // 3. 身份轨显式指定 space + cwd → 校验并保留显式 space
        let (b3, s3) = super::g4_dispatch_get_multi_tests::one_shot_sink();
        let r3 = dispatch_upload(&b3, json!({"tool":"zcode","messages":msgs,"space":"sp_ws","cwd":"/ws/other"}),
            Some(vec!["alpha".into(), "sp_ws".into()]));
        assert!(!r3["result"]["isError"].as_bool().unwrap_or(true), "{r3}");
        let body3: Value = serde_json::from_str(s3.join().unwrap().split("\r\n\r\n").nth(1).unwrap_or("{}")).unwrap();
        assert_eq!(body3["space"], json!("sp_ws"));
        assert_eq!(body3["scope_spaces"], json!(["alpha", "sp_ws"]));
    }

    #[test]
    fn ops_face_identity_trim_strips_file_prefix_and_cwd_for_session_scan() {
        let mut payload = json!([
            {
                "tool": "codex",
                "file": "/Users/alice/.codex/sessions/2026/12/rollout-abc.jsonl",
                "cwd": "/Users/alice/secret/project",
                "size": 1234,
                "mtime": 1700000000
            }
        ]);
        ops_face_identity_trim("scan_sessions", &mut payload);
        assert_eq!(payload[0]["file"], json!("rollout-abc.jsonl"));
        assert!(payload[0].get("cwd").is_none(), "scan_sessions 不得向受限身份泄露 cwd");
        assert_eq!(payload[0]["tool"], json!("codex"));
    }

    #[test]
    fn search_sessions_is_scoped_readonly_and_allows_space_all_in_g4() {
        assert!(SPACE_SCOPED_TOOLS.contains(&"search_sessions"));
        assert!(tool_endpoint_readonly("GET /api/v2/sessions/search"));

        // space="all" 在受限身份下不作为字面空间名拒，而是收敛为全部授权空间
        let (base, sink) = super::g4_dispatch_get_multi_tests::one_shot_sink();
        let res = mcp_dispatch_scoped(
            &base,
            &json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {
                    "name": "search_sessions",
                    "arguments": {"q": "hello", "space": "all", "fresh": true}
                }
            }),
            DispatchScope {
                auth: "tok".into(),
                readonly: true,
                force_spaces: Some(vec!["alpha".into(), "beta".into()]),
                owner_user: None,
            },
        )
        .unwrap();
        assert!(!res["result"]["isError"].as_bool().unwrap_or(true), "{res}");
        let req_line = sink.join().unwrap();
        assert!(req_line.contains("GET /api/v2/sessions/search?"), "{req_line}");
        assert!(req_line.contains("scope_spaces=alpha%2Cbeta"), "{req_line}");
        assert!(req_line.contains("space=alpha%2Cbeta"), "{req_line}");

        // 越权指定未授权空间仍必须被 G4 拦截
        let err_res = mcp_dispatch_scoped(
            "http://127.0.0.1:1",
            &json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {
                    "name": "search_sessions",
                    "arguments": {"q": "hello", "space": "secret_other"}
                }
            }),
            DispatchScope {
                auth: "tok".into(),
                readonly: true,
                force_spaces: Some(vec!["alpha".into()]),
                owner_user: None,
            },
        )
        .unwrap();
        assert!(err_res["result"]["isError"].as_bool().unwrap_or(false), "{err_res}");
    }

    #[test]
    fn search_sessions_schema_exposes_export_params() {
        let (_, _, raw) = TOOLS
            .iter()
            .find(|(name, _, _)| *name == "search_sessions")
            .expect("search_sessions must exist in TOOLS");
        let v: Value = serde_json::from_str(raw).expect("valid JSON schema");
        let props = v["properties"].as_object().expect("properties object");
        for key in ["export_key", "format", "redact", "recent"] {
            assert!(props.contains_key(key), "search_sessions schema must expose {key}");
        }
        assert_eq!(props["format"]["enum"], json!(["handoff", "md", "json"]));
    }
}
