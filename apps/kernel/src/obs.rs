// ═══ 结构重构 自 kernel 单体按横幅分区搬移（保持原有行为）═══
// 模块：obs——gguf 嵌入器族（llama_backend/Embedder/查询向量缓存）+ CLI 命令族
// （import/search/recall/kg/stats/embeddbg/remember/queue/uuid_v4）
// 去 `use crate:*;` 过渡 glob，显式导入真实引用项（原九模块依赖随 收窄）
// 模型下载+会话扫描（model_status/start_model_download/walk/scan_tool_sessions/
// parse_*/session_scan_api）+real_main 已搬入 bootstrap.rs（启动引导域），本模块无反向引用
// 存储引导族（KERNEL_DB/kernel_db/merge_side_dbs_into_kernel/chunks_ensure_*/
// init_empty_storage）已搬入 conn.rs，本模块经 crate:conn:kernel_db 引用
use crate::{Connection, MODEL_NOT_INSTALLED, Path, ROOT, export_dir, gguf_path};
use crate::log::log_event;
use crate::agent::remember_core;
use crate::conn::kernel_db;
use crate::retrieval::{query_dup_hash, record_query_dup};
use crate::util::{qr_noise, row_ok};

// gguf 嵌入（Spike 验证路径原样抽出） ----------

/// Qwen3-Embedding 查询侧 Instruct 模板（逐字口径——
/// 查询带模板、文档裸文本，两侧管线错位会让排序对不上）
pub(crate) const QWEN_QUERY_TEMPLATE: &str = "Instruct: Given a work-knowledge search query, retrieve relevant passages that answer the query\nQuery: {q}";

/// llama 后端进程级单例：llama.cpp 全局只允许 init 一次（二次 init 返回
/// BackendAlreadyInitialized——09-13 曾在 remote drafts 内联 load 路径 panic 过丢任务）。
/// OnceLock 常驻永不 Drop，顺带规避 llama.cpp 退出析构断言。
pub(crate) fn llama_backend() -> &'static llama_cpp_2::llama_backend::LlamaBackend {
    static B: std::sync::OnceLock<llama_cpp_2::llama_backend::LlamaBackend> = std::sync::OnceLock::new();
    B.get_or_init(|| {
        // 后端初始化本身就会打引擎日志（设备探测），分流回调必须先装（engine_log.rs）
        crate::engine_log::install();
        llama_cpp_2::llama_backend::LlamaBackend::init().expect("llama 后端初始化")
    })
}

pub(crate) struct Embedder {
    pub(crate) model: llama_cpp_2::model::LlamaModel,
    /// 查询嵌入 memo（LRU）——检索词高度重复，命中免一整次 context 建拆
    memo: EmbedMemo,
}

// ═══ ：嵌入查询 memo（LRU）与 n_ctx 右置 ═══
/// 只缓存 ≤512 字的短文本（查询形态）：长文（语料分块）几乎不复现，进缓存只涨内存
/// （键+向量每条约 8KB，256 条 ≈ 2MB 上限）。
const EMBED_MEMO_CAP: usize = 256;
const EMBED_MEMO_MAX_CHARS: usize = 512;

struct EmbedMemo {
    map: std::collections::HashMap<String, (Vec<f32>, u64)>,
    tick: u64,
}
impl EmbedMemo {
    fn new() -> Self { Self { map: std::collections::HashMap::new(), tick: 0 } }
    fn get(&mut self, k: &str) -> Option<Vec<f32>> {
        self.tick += 1;
        let t = self.tick;
        let e = self.map.get_mut(k)?;
        e.1 = t; // LRU 触碰
        Some(e.0.clone())
    }
    fn put(&mut self, k: String, v: Vec<f32>) {
        if k.chars().count() > EMBED_MEMO_MAX_CHARS { return; }
        if self.map.len() >= EMBED_MEMO_CAP && !self.map.contains_key(&k) {
            // 容量满淘汰最久未用（256 条线性扫描可忽略）
            if let Some(oldest) = self.map.iter().min_by_key(|(_, e)| e.1).map(|(k, _)| k.clone()) {
                self.map.remove(&oldest);
            }
        }
        self.tick += 1;
        self.map.insert(k, (v, self.tick));
    }
}

/// n_ctx 右置：token 数 +8 余量向上取 256 倍数，钳 [256, 4096]
fn n_ctx_for(n_tokens: usize) -> usize {
    let need = n_tokens + 8;
    let stepped = (need + 255) / 256 * 256;
    stepped.clamp(256, 4096)
}
impl Embedder {
    /// 禁用 ggml Metal residency sets——llama-cpp-sys 0.1.156 的 rsets 释放路径
    /// GGML_ASSERT([rsets->data count]==0)（ggml-metal-device.m:657）在"资源未全量释放
    /// 即退出"时 abort（断言原文自述），我们的嵌入形态（每文本独立 context 高频建拆）
    /// 稳定触发，连环 abort 连带 GPU 复位→图形会话崩溃两次（崩溃报告 4 份
    /// 观测表明）。GGML_METAL_NO_RESIDENCY=1 使 use_residency_sets=false，走非 rsets 缓冲
    /// 路径（m:1557 分支），断言整条不再执行；Metal 性能保留。须在任何 llama_backend
    /// 之前设置（设备探测时读取一次）。
    pub(crate) fn ggml_env_safe() {
        if std::env::var_os("GGML_METAL_NO_RESIDENCY").is_none() {
            std::env::set_var("GGML_METAL_NO_RESIDENCY", "1");
        }
    }

    /// X2Result 化：原 `assert!(exists)`+`expect("加载 gguf")` panic——模型
    /// 缺失/损坏属合法场景（未装机器/下载中断残留半截文件），进程级崩溃不可接受
    ///
    /// Err 口径：缺失→MODEL_NOT_INSTALLED 语义（含路径），损坏→llama 错误原文。
    pub(crate) fn load() -> Result<Embedder, String> {
        use llama_cpp_2::model::{LlamaModel, params::LlamaModelParams};
        // 装载也在飞（gguf 装载+Metal 设备初始化，秒级）——同款在飞守卫单点
        // 收口（shared_embedder_ensure/warmup/api_remote/agent 内联装载全汇聚到此）。
        // 关停中拒绝开新装载：Err 走既有降级口径（ensure 转 Err / 内联 .ok→None）。
        let _inflight = match crate::shutdown::InflightGuard::acquire() {
            Some(g) => g,
            None => return Err("进程退出中，模型装载中止".into()),
        };
        Self::ggml_env_safe();
        let gguf = gguf_path();
        if !Path::new(&gguf).exists() {
            return Err(format!("{MODEL_NOT_INSTALLED}（{gguf}）"));
        }
        // Metal 全层（n_gpu_layers=-1，沿旧管线口径）。
        // CPU/Metal 数值差会让向量差 ~0.0016——检索分差簇只有 1-2%，足以洗牌排序。
        // 池化随模型默认（Qwen3-Embedding=LAST，crate 此版本无 setter）。
        // n_gpu_layers 门控——macOS 保持 99 原样；非 macOS（llama-cpp-sys 无
        // metal/cuda 后端）显式 0=纯 CPU，语义清晰不依赖"无 GPU 后端时忽略"的隐式行为
        #[cfg(target_os = "macos")]
        let params = LlamaModelParams::default().with_n_gpu_layers(99);
        #[cfg(not(target_os = "macos"))]
        let params = LlamaModelParams::default().with_n_gpu_layers(0);
        let model = LlamaModel::load_from_file(llama_backend(), &gguf, &params)
            .map_err(|e| format!("gguf 加载失败（文件损坏或下载中断，可删除后重新下载）: {e}"))?;
        Ok(Self { model, memo: EmbedMemo::new() })
    }

    /// 批量嵌入。llama.cpp 2025 KV 实测终案：每文本独立 context。
    /// （多序列共享 ctx 的所有形态都撞墙：seq 复用+pos 归零→拒；同 seq 续写→历史
    /// 污染嵌入；多 seq 大 batch→槽分配失败；n_seq_max>1 还会把 KV 池切小到 256。）
    /// Metal 下 ctx 创建 ~百毫秒级，7641 条全量 ~20 分钟，可接受。
    /// 本方法是 Metal 推理唯一收口（embed_query_shared/查询侧/
    /// warmup/全部直锁调用方都汇聚到这里）——入口登记在飞守卫：退出静默路径据此
    /// 等待在飞工作归零再 exit，根治 exit 时 C++ 静态析构释放 MTLDevice 与在飞
    /// Metal 工作的竞态 SIGSEGV。关停闸置位后 acquire 返 None → 按「每文本空向量」
    /// 降级（与 embed_query_shared 装载失败降级同口径：空向量在检索侧自然沉底；
    /// 保留逐文本位置形态，embed_query_text 的 .remove(0) 不 panic）。
    pub(crate) fn embed(&mut self, texts: &[String]) -> Vec<Vec<f32>> {
        let _inflight = match crate::shutdown::InflightGuard::acquire() {
            Some(g) => g,
            None => return vec![Vec::new(); texts.len()], // 关停中：降级不发起新 Metal 工作
        };
        use llama_cpp_2::context::params::LlamaContextParams;
        use llama_cpp_2::llama_batch::LlamaBatch;
        use llama_cpp_2::model::AddBos;
        // n_ctx 上限 4096（超长截断用）；n_batch 显式钉 512，decode 分批按它切
        const EMBED_N_CTX: usize = 4096;
        const EMBED_N_BATCH: usize = 512;
        let mut out: Vec<Vec<f32>> = Vec::with_capacity(texts.len());
        for (i, text) in texts.iter().enumerate() {
            // memo 命中直取（向量确定性：同文本同后端输出恒等）
            if let Some(v) = self.memo.get(text) {
                out.push(v);
                continue;
            }
            // 分词前置（模型级，无 context）再右置 n_ctx——原固定 4096
            // 的 KV 每次建 context 多余分配拖慢建拆；按 token 数取 256 倍数，钳
            // [256,4096]。n_ctx 只定 KV 容量，不影响输出向量（对拍口径不变）。
            let mut tokens = self
                .model
                .str_to_token(text, AddBos::Always)
                .expect("分词");
            // 超长文本截断（长会话全文嵌入会顶穿 KV），留 8 token 余量
            tokens.truncate(EMBED_N_CTX - 8);
            let total = tokens.len();
            let n_ctx = n_ctx_for(total);
            let mut ctx = self
                .model
                .new_context(
                    llama_backend(),
                    LlamaContextParams::default()
                        .with_embeddings(true)
                        .with_n_batch(EMBED_N_BATCH as u32)
                        .with_n_ctx(std::num::NonZeroU32::new(n_ctx as u32)),
                )
                .expect("建上下文");
            // 将长文本分批嵌入，避免超出模型上下文。
            for (ci, chunk) in tokens.chunks(EMBED_N_BATCH).enumerate() {
                let mut batch = LlamaBatch::new(chunk.len(), 1);
                for (j, tok) in chunk.iter().enumerate() {
                    let global = ci * EMBED_N_BATCH + j;
                    batch
                        .add(*tok, global as i32, &[0], global + 1 == total)
                        .expect("入batch");
                }
                ctx.decode(&mut batch).expect("前向");
            }
            let emb = ctx.embeddings_seq_ith(0).expect("取池化嵌入");
            let norm: f32 = emb.iter().map(|v| v * v).sum::<f32>().sqrt();
            let vec: Vec<f32> = emb.iter().map(|v| v / (norm + 1e-9)).collect();
            self.memo.put(text.clone(), vec.clone());
            out.push(vec);
            if (i + 1) % 200 == 0 {
                eprintln!("[embed] 进度 {}/{}", i + 1, texts.len());
            }
        }
        out
    }

    /// 查询侧嵌入：套 Instruct 模板
    pub(crate) fn embed_query_text(&mut self, q: &str) -> Vec<f32> {
        let filled = QWEN_QUERY_TEMPLATE.replace("{q}", q);
        self.embed(&[filled]).remove(0)
    }
}

// import：JSONL → kernel.db ----------

/// 增量段分类——源清单逐行判定（刷元数据 / 重嵌入 / 完全不动）。
/// 守卫与同函数 DELETE 段 对称：import 源对账只管辖 python 导入行
/// （origin IS NULL 视作 python，与 DELETE 守卫 SQL 的 COALESCE 口径一致）。
/// desktop 原生行与源清单撞 id 时完全不动：不比较、不刷元数据、不入重嵌清单——
/// 后续 ON CONFLICT 覆盖便不会发生，desktop 原生写入不被源清单冲掉。
/// 返回（元数据已刷新的行下标，需重嵌入的行下标）。
pub(crate) fn import_memories_delta_classify(conn: &Connection, memories: &[serde_json::Value])
    -> (Vec<usize>, Vec<usize>) {
    let mut refreshed: Vec<usize> = vec![];
    let mut reembed: Vec<usize> = vec![];
    for (i, m) in memories.iter().enumerate() {
        let id = m["id"].as_str().unwrap_or("");
        let content = m["content"].as_str().unwrap_or("");
        let existing: Option<(String, String)> = conn.query_row(
            "SELECT content, COALESCE(origin,'python') FROM memories WHERE id=?", [id],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))).inspect_err(qr_noise).ok();
        match existing {
            // 非 python 行撞 id——完全不动
            Some((_, origin)) if origin != "python" => {}
            Some((c, _)) if c == content => {
                // 元数据刷新同样带 origin 守卫（票据要求 SELECT 与 UPDATE 同守，双保险）
                conn.execute(
                    "UPDATE memories SET title=?,type=?,importance=?,labels=?,status=? WHERE id=? AND (origin IS NULL OR origin='python')",
                    rusqlite::params![
                        m["title"].as_str().unwrap_or(""), m["type"].as_str().unwrap_or(""),
                        m["importance"].as_f64().unwrap_or(0.5),
                        m["labels"].as_str().unwrap_or(""), m["status"].as_str().unwrap_or("active"), id],
                ).unwrap();
                refreshed.push(i);
            }
            // 现库无此 id（新增）或 python 行内容已变（重嵌覆盖）
            _ => reembed.push(i),
        }
    }
    (refreshed, reembed)
}

pub(crate) fn import(export_dir: String) {
    // delta：文本未变的行复用现库向量（刷新元数据），仅新增/变更行重嵌入；
    // 源侧已删除的行同步删除。日常刷新从全量 ~12 分钟降到秒级（V7-5 数据同步链路）。
    let delta = std::env::args().any(|a| a == "--delta");
    let dir = Path::new(&export_dir);
    // T13-L8：CLI 入口前置条件失败优雅退出（eprintln+exit(1)，对齐
    // bootstrap.rs 既有 CLI 错误惯例）——serve 路径（/api/v2/import/…）对同样
    // 缺前置条件返回 Err JSON，CLI 侧原 assert/expect 直接 panic 栈给用户。
    if !dir.exists() {
        eprintln!("Error: export 目录不存在: {export_dir}");
        std::process::exit(1);
    }

    let memories = read_jsonl(&dir.join("memories.jsonl"));
    let ents = read_jsonl(&dir.join("kg_entities.jsonl"));
    let rels = read_jsonl(&dir.join("kg_relations.jsonl"));
    println!(
        "迁移源：memories {} / kg_entities {} / kg_relations {}{}",
        memories.len(), ents.len(), rels.len(),
        if delta { "（增量模式）" } else { "" }
    );

    let conn = match Connection::open(&kernel_db()) {
        Ok(c) => c,
        Err(e) => { eprintln!("Error: 建 kernel.db 失败: {e}"); std::process::exit(1); }
    };
    if let Err(e) = conn.execute_batch(
        "PRAGMA journal_mode=WAL;
         CREATE TABLE IF NOT EXISTS memories(
           id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
           importance REAL, labels TEXT, status TEXT,
           vector BLOB, origin TEXT NOT NULL DEFAULT 'python');
         CREATE TABLE IF NOT EXISTS kg_entities(
           name TEXT PRIMARY KEY, type TEXT, desc TEXT, vector BLOB);
         CREATE TABLE IF NOT EXISTS kg_relations(
           a TEXT, b TEXT, type TEXT, source TEXT, weight REAL,
           PRIMARY KEY(a,b,type,source));",
    ) {
        eprintln!("Error: 建表失败: {e}");
        std::process::exit(1);
    }

    let t0 = std::time::Instant::now();
    // 懒加载：增量模式无变更行时完全不碰模型（省 400MB 内存与加载时间）
    let mut emb: Option<Embedder> = None;
    let need_embed = |n: usize, emb: &mut Option<Embedder>| {
        if n > 0 && emb.is_none() {
            println!("模型加载 {}ms，嵌入 {} 条…", t0.elapsed().as_millis(), n);
            // 装载失败 CLI 优雅退出（本函数头部 export 目录检查同款惯例，原 panic 栈）
            match Embedder::load() {
                Ok(e) => *emb = Some(e),
                Err(e) => { eprintln!("Error: {e}"); std::process::exit(1); }
            }
        }
    };

    // ── memories：嵌入文本 = content 全文 ──
    let mut mem_new: Vec<usize> = vec![];
    if delta {
        // 分类提取为可测函数（含 origin 守卫，desktop 撞 id 行完全不动）
        let (_refreshed, reembed) = import_memories_delta_classify(&conn, &memories);
        mem_new = reembed;
        need_embed(mem_new.len(), &mut emb);
        let texts: Vec<String> = mem_new.iter()
            .map(|&i| memories[i]["content"].as_str().unwrap_or("").to_string()).collect();
        if let Some(e) = emb.as_mut() {
            for (&i, v) in mem_new.iter().zip(e.embed(&texts).iter()) {
                let m = &memories[i];
                conn.execute(
                    "INSERT INTO memories(id,title,content,type,importance,labels,status,vector,origin,space_id)
                     VALUES(?,?,?,?,?,?,?,?,'python','default')
                     ON CONFLICT(id) DO UPDATE SET
                       title=excluded.title, content=excluded.content, type=excluded.type,
                       importance=excluded.importance, labels=excluded.labels,
                       status=excluded.status, vector=excluded.vector",
                    rusqlite::params![
                        m["id"].as_str().unwrap_or(""), m["title"].as_str().unwrap_or(""),
                        m["content"].as_str().unwrap_or(""), m["type"].as_str().unwrap_or(""),
                        m["importance"].as_f64().unwrap_or(0.5), m["labels"].as_str().unwrap_or(""),
                        m["status"].as_str().unwrap_or("active"), vec_to_blob(v)],
                ).unwrap();
            }
        }
        // 源侧删除同步（：只删 python 来源行，desktop 原生写入不参与源对账）
        conn.execute_batch(
            "CREATE TEMP TABLE src_ids(id TEXT PRIMARY KEY);").unwrap();
        for m in &memories {
            conn.execute("INSERT OR IGNORE INTO src_ids VALUES(?)",
                         [m["id"].as_str().unwrap_or("")]).unwrap();
        }
        let del: usize = conn.query_row(
            "SELECT COUNT(*) FROM memories WHERE id NOT IN (SELECT id FROM src_ids)
             AND (origin IS NULL OR origin='python')",
            [], |r| r.get(0)).unwrap();
        conn.execute(
            "DELETE FROM memories WHERE id NOT IN (SELECT id FROM src_ids)
             AND (origin IS NULL OR origin='python')", []).unwrap();
        conn.execute_batch("DROP TABLE src_ids;").unwrap();
        println!("✓ memories {} 条（新增/重嵌 {}，删除 {}，{}s）",
                 memories.len(), mem_new.len(), del, t0.elapsed().as_secs());
    } else {
        need_embed(memories.len(), &mut emb);
        let texts: Vec<String> = memories.iter()
            .map(|m| m["content"].as_str().unwrap_or("").to_string()).collect();
        if let Some(e) = emb.as_mut() {
            for (m, v) in memories.iter().zip(e.embed(&texts).iter()) {
                conn.execute(
                    "INSERT INTO memories(id,title,content,type,importance,labels,status,vector,origin,space_id)
                     VALUES(?,?,?,?,?,?,?,?,'python','default')
                     ON CONFLICT(id) DO UPDATE SET
                       title=excluded.title, content=excluded.content, type=excluded.type,
                       importance=excluded.importance, labels=excluded.labels,
                       status=excluded.status, vector=excluded.vector",
                    rusqlite::params![
                        m["id"].as_str().unwrap_or(""), m["title"].as_str().unwrap_or(""),
                        m["content"].as_str().unwrap_or(""), m["type"].as_str().unwrap_or(""),
                        m["importance"].as_f64().unwrap_or(0.5), m["labels"].as_str().unwrap_or(""),
                        m["status"].as_str().unwrap_or("active"), vec_to_blob(v)],
                ).expect("写 memories");
            }
        }
        println!("✓ memories {} 条（{}s）", memories.len(), t0.elapsed().as_secs());
    }

    // v8 单库起 kg 段退役：本段的 REPLACE/DELETE 重灌会抹掉并集表的富列（aliases/confidence 等）
    // 与不在源清单里的实体——图谱真相由抽取链（kg_extract）维护，import 不再触碰。
    let sver: i32 = conn.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap_or(0);
    if sver >= 8 {
        println!("✓ 跳过 kg 段（v8 已退役：图谱由抽取链维护，import 只迁 memories）");
        println!("完成 kernel.db（总耗时 {}s）", t0.elapsed().as_secs());
        return;
    }

    // ── kg 实体：嵌入文本 = f"{name} {desc[:100]}"（逐字口径）──
    let etext = |e: &serde_json::Value| {
        let desc: String = e["desc"].as_str().unwrap_or("").chars().take(100).collect();
        format!("{} {}", e["name"].as_str().unwrap_or(""), desc)
    };
    let mut ent_new: Vec<usize> = vec![];
    if delta {
        for (i, e) in ents.iter().enumerate() {
            let name = e["name"].as_str().unwrap_or("");
            let desc = e["desc"].as_str().unwrap_or("");
            let same = conn.query_row(
                "SELECT desc FROM kg_entities WHERE name=?", [name],
                |r| r.get::<_, String>(0)).inspect_err(qr_noise).ok();
            match same {
                Some(d) if d == desc => {
                    conn.execute("UPDATE kg_entities SET type=? WHERE name=?",
                                 rusqlite::params![e["type"].as_str().unwrap_or(""), name]).unwrap();
                }
                _ => ent_new.push(i),
            }
        }
        need_embed(ent_new.len(), &mut emb);
        let texts: Vec<String> = ent_new.iter().map(|&i| etext(&ents[i])).collect();
        if let Some(emb) = emb.as_mut() {
            for (&i, v) in ent_new.iter().zip(emb.embed(&texts).iter()) {
                let e = &ents[i];
                conn.execute(
                    "INSERT OR REPLACE INTO kg_entities(name,type,desc,vector) VALUES(?,?,?,?)",
                    rusqlite::params![
                        e["name"].as_str().unwrap_or(""), e["type"].as_str().unwrap_or(""),
                        e["desc"].as_str().unwrap_or(""), vec_to_blob(v)],
                ).unwrap();
            }
        }
        conn.execute_batch("CREATE TEMP TABLE src_names(name TEXT PRIMARY KEY);").unwrap();
        for e in &ents {
            conn.execute("INSERT OR IGNORE INTO src_names VALUES(?)",
                         [e["name"].as_str().unwrap_or("")]).unwrap();
        }
        let del: usize = conn.query_row(
            "SELECT COUNT(*) FROM kg_entities WHERE name NOT IN (SELECT name FROM src_names)",
            [], |r| r.get(0)).unwrap();
        conn.execute("DELETE FROM kg_entities WHERE name NOT IN (SELECT name FROM src_names)",
                     []).unwrap();
        conn.execute_batch("DROP TABLE src_names;").unwrap();
        println!("✓ kg_entities {} 条（新增/重嵌 {}，删除 {}，累计 {}s）",
                 ents.len(), ent_new.len(), del, t0.elapsed().as_secs());
    } else {
        need_embed(ents.len(), &mut emb);
        let texts: Vec<String> = ents.iter().map(&etext).collect();
        if let Some(emb) = emb.as_mut() {
            for (e, v) in ents.iter().zip(emb.embed(&texts).iter()) {
                conn.execute(
                    "INSERT OR REPLACE INTO kg_entities(name,type,desc,vector) VALUES(?,?,?,?)",
                    rusqlite::params![
                        e["name"].as_str().unwrap_or(""), e["type"].as_str().unwrap_or(""),
                        e["desc"].as_str().unwrap_or(""), vec_to_blob(v)],
                ).expect("写 kg_entities");
            }
        }
        println!("✓ kg_entities {} 条（累计 {}s）", ents.len(), t0.elapsed().as_secs());
    }

    // 关系无向量，全量重写（8892 条毫秒级）
    conn.execute("DELETE FROM kg_relations", []).unwrap();
    for r in &rels {
        conn.execute(
            "INSERT OR REPLACE INTO kg_relations(a,b,type,source,weight) VALUES(?,?,?,?,?)",
            rusqlite::params![
                r["a"].as_str().unwrap_or(""), r["b"].as_str().unwrap_or(""),
                r["type"].as_str().unwrap_or(""), r["source"].as_str().unwrap_or(""),
                r["weight"].as_f64().unwrap_or(1.0)],
        )
        .expect("写 kg_relations");
    }
    println!("✓ kg_relations {} 条", rels.len());
    println!("完成 kernel.db（总耗时 {}s）", t0.elapsed().as_secs());
}

/// 读 JSONL 文件（import CLI 源清单）。T13-L8：不可读/不可解析走优雅退出
/// （eprintln+exit(1)，含行号定位）——原 panic 栈只给用户一屏无关帧。
pub(crate) fn read_jsonl(path: &Path) -> Vec<serde_json::Value> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("Error: 读 {}: {e}", path.display());
            std::process::exit(1);
        }
    };
    let mut out = vec![];
    for (n, line) in text.lines().enumerate() {
        if line.trim().is_empty() { continue; }
        match serde_json::from_str(line) {
            Ok(v) => out.push(v),
            Err(e) => {
                eprintln!("Error: {} 第 {} 行 JSONL 解析失败: {e}", path.display(), n + 1);
                std::process::exit(1);
            }
        }
    }
    out
}

pub(crate) fn vec_to_blob(v: &[f32]) -> Vec<u8> {
    let mut b = Vec::with_capacity(v.len() * 4);
    for f in v {
        b.extend_from_slice(&f.to_le_bytes());
    }
    b
}

pub(crate) fn blob_to_vec(b: &[u8]) -> Vec<f32> {
    b.chunks_exact(4)
        .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect()
}

// 三条检索链 ----------

pub(crate) fn embed_query(q: &str) -> Vec<f32> {
    // CLI 检索命令（recall/kg/search）——装载失败优雅退出（原 load panic 栈给用户）
    let mut emb = match Embedder::load() {
        Ok(e) => e,
        Err(e) => { eprintln!("Error: {e}"); std::process::exit(1); }
    };
    emb.embed_query_text(q)
}

/// 字符安全截断（CJK 不允许按字节切——会切在 UTF-8 序列中间直接 panic）
pub(crate) fn head_chars(s: &str, n: usize) -> &str {
    match s.char_indices().nth(n) { Some((i, _)) => &s[..i], None => s }
}

pub(crate) fn cosine(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}   // 双方已 L2 归一化，点积即余弦
// W4 留档（现状口径，不改本体）：维度不匹配时 zip 截断=前 min(len) 维的部分余弦
// 不 panic、不跳过、有界失真（值域仍 [-1,1]，但语义为子空间投影）。守卫在上游：
// FlatIndex:vector_scan f32 路 / rescore_f32_conn 精排对维度不符行跳过（一条汇总 warn），
// forget_restore_in 拒旧维 blob 入镜像；见各处「 W4 维度守卫」注释与 w4_* 单测。
// 触发链路：嵌入模型升级（维度变化）后 forget_restore 恢复归档旧行 / 历史迁移行残留。

pub(crate) fn recall(query: String) {
    let q = embed_query(&query);
    let conn = Connection::open(&kernel_db()).expect("kernel.db（先跑 import）");
    let mut stmt = conn
        .prepare("SELECT id,title,importance,status,vector FROM memories")
        .unwrap();
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, f64>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, Vec<u8>>(4)?,
            ))
        })
        .unwrap();
    let mut scored: Vec<(f32, String, f64)> = Vec::new();
    for row in rows.filter_map(row_ok) {
        if row.3 == "superseded" {
            continue;
        }
        scored.push((cosine(&q, &blob_to_vec(&row.4)), row.1, row.2));
    }
    scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap());
    println!("== st-kernel recall（{query}）==");
    for (i, (s, title, imp)) in scored.iter().take(5).enumerate() {
        println!("{}. {:.4}  [{imp}] {title}", i + 1, s);
    }
}

pub(crate) fn kg(query: String) {
    let q = embed_query(&query);
    let conn = Connection::open(&kernel_db()).expect("kernel.db（先跑 import）");
    let mut stmt = conn
        .prepare("SELECT name,type,desc,vector FROM kg_entities")
        .unwrap();
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Vec<u8>>(3)?,
            ))
        })
        .unwrap();
    let mut scored: Vec<(f32, String, String)> = Vec::new();
    for row in rows.filter_map(row_ok) {
        scored.push((cosine(&q, &blob_to_vec(&row.3)), row.0, row.1));
    }
    scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap());
    println!("== st-kernel kg（{query}）==");
    let top: Vec<&(f32, String, String)> = scored.iter().take(5).collect();
    for (i, (s, name, etype)) in top.iter().enumerate() {
        println!("{}. {:.4}  [{etype}] {name}", i + 1, s);
        // 1 跳邻居（沿邻域扩展语义）
        let mut nb = conn
            .prepare("SELECT b,type FROM kg_relations WHERE a=? AND invalid_at='' UNION SELECT a,type FROM kg_relations WHERE b=? AND invalid_at=''")
            .unwrap();
        let nbs: Vec<(String, String)> = nb
            .query_map([name.as_str(), name.as_str()], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .flatten()
            .collect();
        let preview: Vec<String> = nbs
            .iter()
            .take(6)
            .map(|(n, t)| if t.is_empty() { n.clone() } else { format!("{t}→{n}") })
            .collect();
        if !preview.is_empty() {
            println!("   邻居({}): {}", nbs.len(), preview.join(" · "));
        }
    }
}

pub(crate) fn search(query: String) {
    // L0：Parquet 快照余弦（Spike search 原样迁移为内核链路）
    let q = embed_query(&query);
    let (files, texts, vectors) = load_snapshot();
    let mut scored: Vec<(usize, f32)> = vectors
        .iter()
        .map(|v| cosine(&q, v))
        .enumerate()
        .collect();
    scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap());
    println!("== st-kernel search（{query}）==");
    for (i, (idx, s)) in scored.iter().take(5).enumerate() {
        let snippet: String = texts[*idx].chars().take(60).collect();
        println!("{}. {:.4}  {} | {snippet}…", i + 1, s, files[*idx]);
    }
}

pub(crate) fn load_snapshot() -> (Vec<String>, Vec<String>, Vec<Vec<f32>>) {
    use arrow_array::Array;
    use arrow_array::cast;
    use arrow_array::types::Float32Type;
    use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
    let path = format!("{}/chunks_snapshot.parquet", export_dir());
    let file = std::fs::File::open(&path).unwrap_or_else(|e| panic!("打开 {path}: {e}"));
    let reader = ParquetRecordBatchReaderBuilder::try_new(file)
        .expect("parquet 元数据")
        .build()
        .expect("reader");
    let mut files = Vec::new();
    let mut texts = Vec::new();
    let mut vectors = Vec::new();
    for batch in reader.into_iter().flatten() {
        let f = cast::as_string_array(batch.column_by_name("file").unwrap().as_ref());
        let t = cast::as_string_array(batch.column_by_name("text").unwrap().as_ref());
        let v = cast::as_fixed_size_list_array(batch.column_by_name("vector").unwrap().as_ref());
        for i in 0..f.len() {
            files.push(f.value(i).to_string());
            texts.push(t.value(i).to_string());
            let inner = v.value(i);
            let fa = cast::as_primitive_array::<Float32Type>(inner.as_ref());
            vectors.push(fa.values().to_vec());
        }
    }
    (files, texts, vectors)
}

/// 诊断：打印文本的完整嵌入向量 JSON（对拍用）
pub(crate) fn embeddbg(text: String) {
    // 装载失败优雅退出（CLI 惯例，原 load panic）
    let mut emb = match Embedder::load() {
        Ok(e) => e,
        Err(e) => { eprintln!("Error: {e}"); std::process::exit(1); }
    };
    let v = emb.embed(&[text]).remove(0);
    println!("{}", serde_json::to_string(&v).unwrap());
}

// V7-1 写链路：remember / queue ----------

/// 写一条记忆到 kernel.db：gguf 嵌入 + 余弦查重（≥0.92 拒绝）
pub(crate) fn remember(content: String, title: Option<String>) {
    let t = title.unwrap_or_else(|| content.chars().take(40).collect());
    // 装载失败优雅退出（CLI 惯例，原 load panic）
    let mut emb = match Embedder::load() {
        Ok(e) => e,
        Err(e) => { eprintln!("Error: {e}"); std::process::exit(1); }
    };
    println!("{}", serde_json::to_string(
        &remember_core(&mut emb, &content, &t, "fact", 0.5, 1.0, "root")).unwrap());
}

pub(crate) fn uuid_v4() -> String {
    // 无 uuid crate：OS 随机源拼随机 hex（C 端单机足够）。：原裸读
    // /dev/urandom 改 getrandom 跨平台（Windows 无该设备；版本/变体位逻辑不变）
    let mut b = [0u8; 16];
    getrandom::fill(&mut b).expect("OS 随机源");
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// 最小任务队列（kernel.db 表，E4 v10 归一；T13-L4 如实标注，原注释误称 queue.db）：
/// add <kind> | list | run（FIFO 一条；run 仅出队置 done，不执行——见 run 分支注释）
pub(crate) fn queue(action: String, arg: Option<String>) {
    let conn = Connection::open(&kernel_db()).expect("kernel.db");
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS queue(
           id INTEGER PRIMARY KEY AUTOINCREMENT, kind TEXT, payload TEXT,
           status TEXT DEFAULT 'queued', created_at TEXT,
           finished_at TEXT DEFAULT '');",
    )
    .unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    match action.as_str() {
        "add" => {
            let kind = arg.expect("用法: queue add <kind>");
            conn.execute("INSERT INTO queue(kind,payload,created_at) VALUES(?,?,?)",
                rusqlite::params![kind, "", now]).unwrap();
            let id: i64 = conn.last_insert_rowid();
            println!("{{\"ok\":true,\"id\":{id}}}");
        }
        "list" => {
            let mut stmt = conn
                .prepare("SELECT id,kind,status FROM queue ORDER BY id DESC LIMIT 20")
                .unwrap();
            let rows: Vec<(i64, String, String)> = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .unwrap()
                .flatten()
                .collect();
            for (id, kind, status) in rows {
                println!("#{id} [{status}] {kind}");
            }
        }
        "run" => {
            // 串行消费一条（重活任务在 V7-3 接入具体执行器，此处先落状态机）
            // T13-L7：本分支只把队首置 done，**未执行任何
            // 任务**。原输出 {"ok":true,"ran":"{kind}"} 谎报已执行——改 ran 恒 null、
            // 实际出队项记入 dequeued 并注明执行器未接入。
            let row: Option<(i64, String)> = conn
                .query_row(
                    "SELECT id,kind FROM queue WHERE status='queued' ORDER BY id LIMIT 1",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .inspect_err(qr_noise).ok();
            match row {
                Some((id, kind)) => {
                    conn.execute("UPDATE queue SET status='done', finished_at=? WHERE id=?",
                        rusqlite::params![now, id]).unwrap();
                    println!("{{\"ok\":true,\"ran\":null,\"dequeued\":\"{kind}\",\"id\":{id},\"note\":\"执行器未接入（V7-3），仅出队置 done 未执行\"}}");
                }
                None => println!("{{\"ok\":true,\"ran\":null}}"),
            }
        }
        _ => eprintln!("用法: st-kernel queue add <kind>|list|run"),
    }
}

pub(crate) fn stats() {
    let conn = Connection::open(&kernel_db()).expect("kernel.db（先跑 import）");
    let m: i64 = conn.query_row("SELECT COUNT(*) FROM memories", [], |r| r.get(0)).unwrap();
    let e: i64 = conn.query_row("SELECT COUNT(*) FROM kg_entities", [], |r| r.get(0)).unwrap();
    let r: i64 = conn.query_row("SELECT COUNT(*) FROM kg_relations", [], |r| r.get(0)).unwrap();
    println!("kernel.db：memories {m} ｜ kg_entities {e} ｜ kg_relations {r}");
    let _ = ROOT; // 保留路径常量供后续 V7-2 直接复用
}

// V7-2：axum 本地服务（托管 v6 终态 webui 前端，127.0.0.1 单用户） ----------

pub(crate) static EMBEDDER: std::sync::OnceLock<std::sync::Mutex<Option<Embedder>>> = std::sync::OnceLock::new();

pub(crate) fn shared_embedder() -> &'static std::sync::Mutex<Option<Embedder>> {
    EMBEDDER.get_or_init(|| std::sync::Mutex::new(None))
}

/// 最近一次共享嵌入器装载失败信息存留——shared_embedder 保持 None
/// 期间（懒装载每次调用重试），日志与 /api 端点可读出根因（缺失指引或 llama 错误
/// 原文），供诊断「模型文件在位但检索全降级」类事故；装载成功即清空。
pub(crate) static EMBEDDER_LOAD_ERR: std::sync::OnceLock<std::sync::Mutex<Option<String>>> =
    std::sync::OnceLock::new();

/// 读取最近一次装载失败信息（无失败/已恢复 → None；诊断口）
// M1告警清理：仅 x2_embedder_load_tests（cfg(test)）引用——同门控
#[cfg(test)]
pub(crate) fn embedder_load_error() -> Option<String> {
    EMBEDDER_LOAD_ERR.get_or_init(|| std::sync::Mutex::new(None))
        .lock().unwrap_or_else(|e| e.into_inner()).clone()
}

fn embedder_load_err_set(e: &str) {
    *EMBEDDER_LOAD_ERR.get_or_init(|| std::sync::Mutex::new(None))
        .lock().unwrap_or_else(|e| e.into_inner()) = Some(e.to_string());
}

/// shared_embedder 懒装载统一入口（Result 化）。成功→锁内回填 Some（先写者
/// 为准）并清错误存留；失败→**保持 None**（None 语义不变，下次调用自然重试装载）
/// + 错误存留供诊断，Err 交调用方按场景转 ok:false JSON / 日志降级。
/// 装载移出 embedder 锁外（ P0 口径：装载秒级不持锁，并发首调竞态双装载
/// 以先写者为准）；锁毒化容忍（全库范式）。
pub(crate) fn shared_embedder_ensure() -> Result<(), String> {
    let m = shared_embedder();
    if m.lock().unwrap_or_else(|e| e.into_inner()).is_none() {
        match Embedder::load() {
            Ok(fresh) => {
                let mut g = m.lock().unwrap_or_else(|e| e.into_inner());
                if g.is_none() {
                    *g = Some(fresh);
                    EMBEDDER_LOAD_ERR.get_or_init(|| std::sync::Mutex::new(None))
                        .lock().unwrap_or_else(|e| e.into_inner()).take();
                }
            }
            Err(e) => {
                embedder_load_err_set(&e);
                return Err(e);
            }
        }
    }
    Ok(())
}

/// T0.2：查询向量 LRU 缓存——key=query 原文，容量 256，TTL 10min。
/// 嵌入是本地确定性模型（同文本向量恒同），命中跳过 embedder 全局锁+推理；
/// HyDE 答案/裁决句子等单文本嵌入同样受益。锁序：缓存锁绝不与 embedder 锁嵌套持有。
pub(crate) struct QueryVecCache {
    pub(crate) cap: usize,
    pub(crate) ttl: std::time::Duration,
    pub(crate) map: std::collections::HashMap<String, (std::time::Instant, Vec<f32>)>,
    pub(crate) order: std::collections::VecDeque<String>, // 尾部=最近使用
    pub(crate) hits: u64, pub(crate) misses: u64,
}

impl QueryVecCache {
    pub(crate) fn new(cap: usize, ttl: std::time::Duration) -> Self {
        QueryVecCache { cap, ttl, map: std::collections::HashMap::new(),
            order: std::collections::VecDeque::new(), hits: 0, misses: 0 }
    }
    pub(crate) fn evict(&mut self, k: &str) {
        self.map.remove(k);
        if let Some(pos) = self.order.iter().position(|x| x == k) { self.order.remove(pos); }
    }
    pub(crate) fn get(&mut self, k: &str) -> Option<Vec<f32>> {
        let expired = self.map.get(k).map_or(true, |(at, _)| at.elapsed() >= self.ttl);
        if expired {
            if self.map.contains_key(k) { self.evict(k); }
            self.misses += 1;
            return None;
        }
        if let Some(pos) = self.order.iter().position(|x| x == k) {
            let k = self.order.remove(pos).unwrap();
            self.order.push_back(k);
        }
        self.hits += 1;
        self.map.get(k).map(|(_, v)| v.clone())
    }
    pub(crate) fn put(&mut self, k: String, v: Vec<f32>) {
        if self.map.contains_key(&k) { return; }
        while self.order.len() >= self.cap {
            match self.order.pop_front() { Some(old) => self.map.remove(&old), None => break };
        }
        self.order.push_back(k.clone());
        self.map.insert(k, (std::time::Instant::now(), v));
    }
}

pub(crate) static QUERY_VEC_CACHE: std::sync::OnceLock<std::sync::Mutex<QueryVecCache>> = std::sync::OnceLock::new();

pub(crate) fn query_vec_cache() -> &'static std::sync::Mutex<QueryVecCache> {
    QUERY_VEC_CACHE.get_or_init(|| std::sync::Mutex::new(QueryVecCache::new(256, std::time::Duration::from_secs(600))))
}

pub(crate) fn embed_query_shared(q: &str) -> Vec<f32> {
    // W1a：查询重复率埋点（W1b 缓存容量决策的数据前置）——收口处一次哈希，
    // 命中/未命中分别计数（cache_hits 与 total 相除可观察现缓存 256/600s 的覆盖差）。
    // 开销：SipHash 一次（短串 ~百 ns）+ 统计锁一次，相对嵌入推理（~80ms）可忽略。
    let qhash = query_dup_hash(q);
    // 检索热路径锁一律容忍毒化（unwrap_or_else→into_inner，全库范式）——
    // 任何一次 panic 毒化后裸 unwrap 会让全部检索持续 panic（缓存/嵌入器同命）。
    if let Some(v) = query_vec_cache().lock().unwrap_or_else(|e| e.into_inner()).get(q) {
        record_query_dup(qhash, true);
        return v;
    }
    let m = shared_embedder();
    // 装载失败 → 降级空向量不 panic（16 处查询侧调用方零改动；
    // warmup 既有「空向量=预热异常」口径，检索向量道全零分自然沉底），错误存留
    // EMBEDDER_LOAD_ERR 供诊断，shared_embedder 保持 None 下次重试。
    if let Err(e) = shared_embedder_ensure() {
        log_event("warn", "embed", &format!("嵌入器装载失败，查询向量降级空: {e}"));
        return Vec::new();
    }
    let mut g = m.lock().unwrap_or_else(|e| e.into_inner());
    // ensure 后必 Some（OnceLock 装载后无人清空）；防御性 None 同降级不 panic
    let Some(emb) = g.as_mut() else { return Vec::new(); };
    let v = emb.embed_query_text(q);
    query_vec_cache().lock().unwrap_or_else(|e| e.into_inner()).put(q.to_string(), v.clone());
    record_query_dup(qhash, false);
    v
}

// ═══ F3 嵌入器读写分道：块嵌入批「取锁-嵌片-放锁-冷却」，查询嵌入优先 ═══
// 背景（C5 调查定案）：查询嵌入（embed_query_shared）与语料块嵌入共用 shared_embedder
// 单一 Mutex<Option<Embedder>>——session 导入期间 40+ 块逐块嵌入（~90ms/块）整批持锁，
// 查询嵌入排队等锁（C5 沙箱实测块嵌入期间查询 wall 57ms→168ms，2.9x）。不开第二个
// Embedder（内存代价 378MB×2 不可接受），改用「让出锁」：批侧每 N 块主动放锁 +
// 短暂冷却，给查询侧插队窗口；查询侧零改动（embed_query_shared 拿锁本来就快）。

/// 批量嵌入（会话导入/刷新回填等语料块批）每持锁连续嵌入的文本数：达到即放锁让查询侧插队。
/// 取值 4 的取舍：块嵌入 ~90ms/块——
/// 太小（1-2）：锁往返+冷却开销每 2-4 块付一次，批吞吐掉太多；
/// 太大（16+）：查询最坏等待逼近旧行为（整批持锁 40 块 ≈ 3.6s，即 C5 实测的 2.9x 恶化源）；
/// 4 块 ≈ 360ms 连续持锁 + 50ms 冷却：查询最坏等待压到 ~0.4s（可感知下限量级），
/// 40 块批的吞吐代价仅 +~0.5s（相对整批 3.6s 可忽略）。起点值，可按实测微调。
const EMBED_YIELD_EVERY: usize = 4;

/// 每次让出后的冷却时长（放锁后、重取锁前的无锁 sleep）。放锁瞬间若批侧立刻重取，
/// 等待中的查询线程可能因 futex 唤醒时序一直抢不过——50ms 冷却 ≫ 查询侧拿锁到开工
/// 的耗时（前向 50-60ms），保证插队窗口真实可用；代价 = 每让出一次批多 50ms
/// （40 块 = 9 次让出 ≈ +0.45s）。与 EMBED_YIELD_EVERY 配对取值，同上可微调。
const EMBED_YIELD_COOLDOWN_MS: u64 = 50;

/// F3 让出循环核心（注入式，可单测）：把 total 个文本按 EMBED_YIELD_EVERY 切片，
/// 逐片执行 run_slice(start,end)（取锁-嵌入-放锁由闭包内自理），片间（非最后片）
/// 打一行节流 debug 日志并冷却 EMBED_YIELD_COOLDOWN_MS（无锁窗口，查询嵌入在此插队）。
/// 返回各片结果按片序收集——切片只改「取锁粒度」，不改文本顺序与配对语义；
/// 文本块之间相互独立（无跨块中间态），放锁间隙无共享数据，逐片取放安全；
/// 已嵌向量在 Embedder:memo 内随实例走，放锁不丢任何已完成工作。
fn batch_yield_slices<T>(
    total: usize,
    mut run_slice: impl FnMut(usize, usize) -> T,
) -> Vec<T> {
    let mut out = Vec::new();
    let mut start = 0usize;
    while start < total {
        let end = (start + EMBED_YIELD_EVERY).min(total);
        out.push(run_slice(start, end));
        if end < total {
            // F4 观测面对齐：让出行为一行 debug 日志——片级天然节流（每
            // EMBED_YIELD_EVERY 块至多一行），不逐块刷屏
            log_event("debug", "embed-yield", &format!(
                "块嵌入让出锁：已嵌 {}/{}，冷却 {}ms 供查询嵌入插队",
                end, total, EMBED_YIELD_COOLDOWN_MS));
            std::thread::sleep(std::time::Duration::from_millis(EMBED_YIELD_COOLDOWN_MS));
        }
        start = end;
    }
    out
}

/// 块嵌入批处理生产入口（查询嵌入优先的让出版批量嵌入，与 embed_query_shared
/// 共用 shared_embedder 单例互斥）。把「整次持锁」改为「每 EMBED_YIELD_EVERY 块
/// 取锁-嵌-放锁 + 冷却」，查询侧（embed_query_shared 签名/保持原有行为）在冷却窗口
/// 必然可拿锁。返回向量与输入按下标严格对齐（分片不改序，pieces/vectors zip 配对
/// 语义不变）；重复文本经 Embedder:memo 去重不受片边界影响。
/// Err 口径：仅装载失败（shared_embedder_ensure 统一入口，坏 gguf → Err 原文上抛，
/// 与调用方既有 load-Err 行为对齐——session 导入三 handler 转 ok:false 不变）；
/// 防御性 None（装载后无人清空，理论不可达）按 embed_query_shared 同款降级该片
/// 空向量，保位置形态不 panic（检索侧空向量自然沉底）。
pub(crate) fn embed_batch_shared(texts: &[String]) -> Result<Vec<Vec<f32>>, String> {
    if texts.is_empty() { return Ok(Vec::new()); }
    shared_embedder_ensure()?;
    let m = shared_embedder();
    let mut out: Vec<Vec<f32>> = Vec::with_capacity(texts.len());
    for slice in batch_yield_slices(texts.len(), |s, e| {
        let mut g = m.lock().unwrap_or_else(|e| e.into_inner());
        match g.as_mut() {
            Some(emb) => emb.embed(&texts[s..e]),
            // 防御性 None：与 embed_query_shared 同口径降级（理论不可达，见头注）
            None => vec![Vec::new(); e - s],
        }
    }) {
        out.extend(slice);
    }
    Ok(out)
}

// ═══ ：memo LRU 与 n_ctx 右置纯函数测试 ═══
#[cfg(test)]
mod t152_embed_opt_tests {
    use super::*;

    #[test]
    fn t152_memo_hit_miss_and_lru_eviction() {
        let mut m = EmbedMemo::new();
        m.put("甲".into(), vec![1.0]);
        assert_eq!(m.get("甲"), Some(vec![1.0]), "命中返回缓存向量");
        assert_eq!(m.get("乙"), None, "未命中 None");
        // 容量淘汰：填满后再 put，最久未用（乙之外先放的"甲"更旧）被逐
        let mut m = EmbedMemo::new();
        for i in 0..EMBED_MEMO_CAP {
            m.put(format!("k{i}"), vec![i as f32]);
        }
        m.get("k0"); // 触碰 k0 → k1 变最旧
        m.put("new".into(), vec![9.9]);
        assert_eq!(m.get("k1"), None, "k1 未被触碰，被 LRU 淘汰");
        assert!(m.get("k0").is_some(), "k0 被触碰，保留");
        assert!(m.get("new").is_some(), "新条目在");
        assert!(m.map.len() <= EMBED_MEMO_CAP);
    }

    #[test]
    fn t152_memo_skips_long_texts() {
        let mut m = EmbedMemo::new();
        let long: String = "长".repeat(EMBED_MEMO_MAX_CHARS + 1);
        m.put(long.clone(), vec![0.5]);
        assert_eq!(m.get(&long), None, "超长文本不进缓存（键膨胀防护）");
    }

    #[test]
    fn t152_nctx_steps_and_clamps() {
        assert_eq!(n_ctx_for(10), 256, "短查询最小 256");
        assert_eq!(n_ctx_for(300), 512);
        assert_eq!(n_ctx_for(1000), 1024, "1000+8=1008→1024");
        assert_eq!(n_ctx_for(4088), 4096, "上限钳制（截断余量口径同旧值）");
    }
}

// ═══ ：Embedder:load Result 化回归 ═══
// env 纪律：ST_HOME_TEST_LOCK 全程锁 + ST_HOME 钉临时目录 + Drop 守卫清场
// （kg.rs R4Env 口径：保 ST_HOME 粘性防并行未钉窗口，见 Drop 注），坏 gguf=
// 垃圾字节占位（存在但装载必败）。
#[cfg(test)]
mod x2_embedder_load_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    struct X2Env {
        _g: std::sync::MutexGuard<'static, ()>,
        dir: std::path::PathBuf,
    }
    impl Drop for X2Env {
        fn drop(&mut self) {
            // R4Env 先例口径：只清临时目录，ST_HOME 保持钉定（粘性）——Drop 内摘
            // ST_HOME 会开「未钉窗口」，并行无锁测试经 log_event→data_root 撞
            // 守卫 panic（queue:queue_timeout_tests 观测表明）；下一夹具自会重钉
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
    /// 钉 ST_HOME；bad=true 时写坏 gguf 占位（models/ 下垃圾字节）
    fn x2_env(tag: &str, bad: bool) -> X2Env {
        let g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_x2obs_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(dir.join("models")).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        if bad {
            std::fs::write(dir.join("models/Qwen3-Embedding-0.6B-Q4_K_M-imat.gguf"),
                b"x2 corrupt gguf placeholder: not a real model file").unwrap();
        }
        X2Env { _g: g, dir }
    }

    /// 缺失 gguf → Err 含 MODEL_NOT_INSTALLED 语义（原 assert panic 收口）
    #[test]
    fn x2_load_missing_gguf_returns_not_installed_err() {
        let _env = x2_env("miss", false);
        let r = Embedder::load();
        let e = r.err().expect("缺 gguf 须 Err 不 panic");
        assert!(e.contains(crate::MODEL_NOT_INSTALLED), "Err 须含模型未安装语义: {e}");
        assert!(e.contains(".gguf"), "Err 须带模型路径供定位: {e}");
    }

    /// 坏 gguf（垃圾字节占位）→ Err 可读加载错误（llama 拒载原文），不 panic
    #[test]
    fn x2_load_corrupt_gguf_returns_readable_err() {
        let _env = x2_env("corrupt", true);
        let r = Embedder::load();
        let e = r.err().expect("坏 gguf 须 Err 不 panic");
        assert!(e.contains("gguf 加载失败"), "Err 须可读且指出加载失败: {e}");
    }

    /// shared 懒装载：坏 gguf → embed_query_shared 降级空向量（调用方零 panic）+
    /// 保持 None（下次可重试）+ 错误存留可诊断
    #[test]
    fn x2_shared_degrades_empty_keeps_none_and_error() {
        let _env = x2_env("shared", true);
        let v = embed_query_shared("X2 坏模型降级探针");
        assert!(v.is_empty(), "装载失败查询向量降级空: {v:?}");
        assert!(shared_embedder().lock().unwrap_or_else(|e| e.into_inner()).is_none(),
            "装载失败保持 None（None 语义供下次重试）");
        let err = embedder_load_error();
        assert!(err.as_deref().map_or(false, |e| e.contains("gguf 加载失败")),
            "错误信息须存留供诊断: {err:?}");
    }

    /// embed_batch_shared 批入口坏 gguf → Err 原文上抛（与调用方既有 load-Err
    /// 行为对齐：session 导入三 handler 转 ok:false 的口径不变，不静默降级空向量）
    #[test]
    fn x2_embed_batch_shared_bad_gguf_errs() {
        let _env = x2_env("f3batch", true);
        let texts: Vec<String> = (0..9).map(|i| format!("F3 批文本 {i}")).collect();
        let r = embed_batch_shared(&texts);
        let e = r.err().expect("坏 gguf 批嵌入须 Err 不 panic");
        assert!(e.contains("gguf 加载失败"), "Err 须可读且指出加载失败: {e}");
    }
}

// ═══ ：嵌入器读写分道——让出循环单测 ═══
// 纪律：机制验证全部注入假前向（耗时可控桩），不依赖真实 GGUF 跑时序；并发测试用
// 本地独立 Mutex 模拟 shared_embedder 互斥（真 Embedder 无法无模型构造，yield 语义
// 全部在 batch_yield_slices 注入式核心上验证，embed_batch_shared 仅是其薄组合）。
// 会触发 log_event（让出日志）的测试按 G6 纪律 pin_home（ST_HOME 钉临时目录，防
// 未钉状态解析生产目录触发守卫 panic）。
#[cfg(test)]
mod f3_embed_yield_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    /// 带截止时间的 try_lock 轮询（拿到返回等锁耗时；超时 None——机制失效时测试
    /// 显式失败而非永久阻塞测试进程）
    fn lock_with_deadline(lock: &std::sync::Mutex<u32>, d: Duration) -> Option<Duration> {
        let q0 = Instant::now();
        while q0.elapsed() < d {
            if lock.try_lock().is_ok() { return Some(q0.elapsed()); }
            std::thread::sleep(Duration::from_millis(1));
        }
        None
    }

    /// 切片数学与顺序（纯测）：total=10、每 4 块一片 → (0,4)(4,8)(8,10) 且结果按片序
    /// 收集；空输入零片（闭包不得执行）；total<EVERY 单片全覆盖（无让出）。
    #[test]
    fn f3_slice_math_order_and_boundaries() {
        let mut ranges = Vec::new();
        let got = batch_yield_slices(10, |s, e| { ranges.push((s, e)); format!("{s}-{e}") });
        assert_eq!(ranges, vec![(0, 4), (4, 8), (8, 10)], "切片按 EMBED_YIELD_EVERY 切");
        assert_eq!(got, vec!["0-4", "4-8", "8-10"], "结果按片序收集（配对语义不变）");
        let none: Vec<usize> =
            batch_yield_slices(0, |_s, _e| -> usize { unreachable!("空输入不得执行切片") });
        assert!(none.is_empty(), "空输入返回空");
        let mut single = Vec::new();
        let got1 = batch_yield_slices(3, |s, e| { single.push((s, e)); s + e });
        assert_eq!(single, vec![(0, 3)], "不足一片时单片全覆盖");
        assert_eq!(got1, vec![3]);
    }

    /// 让出窗口生效（C5 微型实验单测化，注入假前向）：批线程持本地互斥锁逐片嵌入
    /// （16 块 × 30ms/块假前向 = 4 片，单片持锁 ~120ms，整批 ~630ms）；查询线程等
    /// 批侧确认持锁（握手防「查询抢先拿锁」假阳性）后开始抢锁——让出生效时查询在
    /// 片 0 末尾（~120ms 量级）拿锁，远早于整批结束；无让出（回归为整批持锁）则要
    /// 等满 ~480ms，被相对界必炸。另断言片间冷却 sleep 真实发生（批总耗时下限）。
    #[test]
    fn f3_yield_window_lets_query_in_early() {
        let _home = crate::g6_pin_home("f3-yield"); // 让出日志经 log_event，按 G6 钉根
        let lock = Arc::new(std::sync::Mutex::new(0u32));
        let holding = Arc::new(AtomicBool::new(false)); // 握手：批侧已持锁
        let per_text = Duration::from_millis(30);
        let total = 16usize;
        let l2 = lock.clone();
        let h2 = holding.clone();
        let t0 = Instant::now();
        let batch = std::thread::spawn(move || {
            batch_yield_slices(total, |s, e| {
                let _g = l2.lock().unwrap();
                if s == 0 { h2.store(true, Ordering::SeqCst); }
                std::thread::sleep(per_text * (e - s) as u32);
                (s, e)
            })
        });
        while !holding.load(Ordering::SeqCst) { std::thread::sleep(Duration::from_millis(1)); }
        let query_wait = lock_with_deadline(&lock, Duration::from_secs(3))
            .expect("让出生效时查询须在批结束前拿到锁");
        let slices = batch.join().unwrap();
        let batch_total = t0.elapsed();
        assert_eq!(slices.len(), 4, "16 块按每片 4 块切 4 片");
        // 相对界（机制证明）：查询等锁 ≈ 单片持锁（120ms 量级）+ 轮询粒度，
        // 须显著小于整批时长；回归为整批持锁时 wait≈480ms > 630/2=315ms 必炸
        assert!(query_wait < batch_total / 2,
            "查询等锁须显著小于整批时长（让出生效）: query={query_wait:?} batch={batch_total:?}");
        // 让出冷却真实发生：3 次让出 × 50ms 冷却 → 批总耗时下限（sleep 保证至少）
        assert!(batch_total >= Duration::from_millis(3 * EMBED_YIELD_COOLDOWN_MS),
            "片间冷却 sleep 须真实发生: {batch_total:?}");
    }

    /// 批嵌入期间连续查询的每次等锁都有界（C5 churn 对照的单测化）：批侧 20 块 ×
    /// 25ms/块假前向（5 片，整批 ~700ms），查询侧整个批窗口内反复拿锁-即放——
    /// 断言单次等待 ≤ 单片持锁+冷却+余量（插队生效），且批结束前多次成功（不是等
    /// 批跑完才轮到查询）。无让出回归时单次等待 ≈ 整批 500ms 超界必炸。
    #[test]
    fn f3_query_waits_bounded_under_churn() {
        let _home = crate::g6_pin_home("f3-churn");
        let lock = Arc::new(std::sync::Mutex::new(0u32));
        let per_text = Duration::from_millis(25);
        let total = 20usize;
        let l2 = lock.clone();
        let batch = std::thread::spawn(move || {
            batch_yield_slices(total, |s, e| {
                let _g = l2.lock().unwrap();
                std::thread::sleep(per_text * (e - s) as u32);
                (s, e)
            })
        });
        let mut max_wait = Duration::ZERO;
        let mut n_in_batch = 0usize;
        while !batch.is_finished() && n_in_batch < 50 {
            let w = lock_with_deadline(&lock, Duration::from_secs(2))
                .expect("批窗口内查询拿锁不得超时（机制失效会在此显式失败）");
            max_wait = max_wait.max(w);
            n_in_batch += 1;
            std::thread::sleep(Duration::from_millis(30)); // 查询间隔（真实检索节奏形态）
        }
        batch.join().unwrap();
        assert!(n_in_batch >= 2, "批期间查询须多次插队成功: {n_in_batch}");
        // 单次等待有界：≈ 单片持锁(100ms)+冷却+轮询粒度，取 400ms 粗界（CI 慢机余量；
        // 整批持锁回归时 wait≈500ms 必炸）
        assert!(max_wait <= Duration::from_millis(400),
            "查询单次等锁须有界（单片+冷却量级）: {max_wait:?}");
    }

    /// 空批直接 Ok 空返回，不触碰嵌入器/装载（无模型环境零依赖）
    #[test]
    fn f3_embed_batch_shared_empty_input_no_model() {
        let out = embed_batch_shared(&[]).expect("空批直接 Ok");
        assert!(out.is_empty(), "空批返回空向量集");
    }
}
