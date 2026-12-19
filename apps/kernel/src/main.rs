//! 书童 Spike：Rust 只读验证现有数据层
//!
//! 子命令（在仓库任意目录运行，支持 ST_HOME / ST_KERNEL_DB 覆盖）：
//! spike mem —— 读 data/memory.db：表清单 + 记忆数 + 样例
//! spike chunks —— 读 kernel.db：chunks 行数 + 向量维度 + 样例
//! spike entities —— 读 kernel.db：图谱实体/关系数（v8 单库化：entities.db 已并入主库并改名归档）
//!
//! 全部只读连接；任何写路径都不允许（Spike 红线）。
use rusqlite::Connection;

fn resolved_paths() -> shutong_home::ResolvedDataPaths {
    shutong_home::resolve_data_paths_current()
}

fn main() {
    let cmd = std::env::args().nth(1).unwrap_or_default();
    let arg = std::env::args().nth(2);
    match cmd.as_str() {
        "mem" => read_memory(),
        "chunks" => read_chunks(),
        "entities" => read_entities(),
        "search" => search(arg.expect("用法: spike search <查询词>")),
        _ => {
            eprintln!("用法: spike mem|chunks|entities|search <查询词>   (支持 ST_HOME / ST_KERNEL_DB)");
            std::process::exit(2);
        }
    }
}

/// gguf 嵌入查询 → 与 kernel.db chunks 向量余弦 top-5
fn search(query: String) {
    use llama_cpp_2::context::params::LlamaContextParams;
    use llama_cpp_2::llama_backend::LlamaBackend;
    use llama_cpp_2::llama_batch::LlamaBatch;
    use llama_cpp_2::model::{AddBos, LlamaModel, params::LlamaModelParams};

    let gguf = resolved_paths()
        .models_dir
        .join("Qwen3-Embedding-0.6B-Q4_K_M-imat.gguf")
        .to_string_lossy()
        .into_owned();
    assert!(std::path::Path::new(&gguf).exists(), "找不到 {gguf}");

    let backend = LlamaBackend::init().expect("llama 后端初始化");

    let t0 = std::time::Instant::now();
    let params = LlamaModelParams::default().with_n_gpu_layers(0); // CPU 起步（Spike 不抢 Metal）
    let model = LlamaModel::load_from_file(&backend, &gguf, &params)
        .expect("加载 gguf（mmap）");
    println!("模型加载 {}ms（含 mmap）", t0.elapsed().as_millis());

    // 嵌入查询：分词 → batch → decode → embeddings_ith → L2 归一化
    let tokens = model
        .str_to_token(&query, AddBos::Always)
        .expect("分词");
    let mut ctx = model
        .new_context(&backend, LlamaContextParams::default().with_embeddings(true))
        .expect("建上下文");
    let mut batch = LlamaBatch::new(tokens.len(), 0);
    for (i, tok) in tokens.iter().enumerate() {
        // llama.cpp 嵌入约定：末 token 开 logits，embd 才会填充
        let last = i + 1 == tokens.len();
        batch.add(*tok, i as i32, &[0], last).expect("入batch");
    }
    ctx.decode(&mut batch).expect("前向");
    // 池化模型（Qwen3-Embedding）按"序列"取池化向量——按 token 位置取只会拿到 0
    let emb = ctx.embeddings_seq_ith(0).expect("取池化嵌入");
    println!("emb[0..4] = {:?}", &emb[..4.min(emb.len())]);
    let norm: f32 = emb.iter().map(|v| v * v).sum::<f32>().sqrt();
    let q: Vec<f32> = emb.iter().map(|v| v / (norm + 1e-9)).collect();
    println!("查询向量 {} 维（已 L2 归一化）", q.len());

    // 读 kernel.db 活表向量算余弦（top-5）
    let (files, vectors) = load_live_chunk_vectors();
    let mut scored: Vec<(usize, f32)> = vectors
        .iter()
        .map(|v| v.iter().zip(q.iter()).map(|(a, b)| a * b).sum::<f32>())
        .enumerate()
        .collect();
    scored.sort_by(|a, b| b.1.total_cmp(&a.1));
    println!("== Rust 检索 top-5（查询: {query}）==");
    for (i, (idx, score)) in scored.iter().take(5).enumerate() {
        println!("{}. {:.4}  {}", i + 1, score, files[*idx]);
    }
}

fn blob_to_vec(b: &[u8]) -> Vec<f32> {
    b.chunks_exact(4)
        .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect()
}

fn load_live_chunk_vectors() -> (Vec<String>, Vec<Vec<f32>>) {
    let conn = open_ro(&resolved_paths().kernel_db.to_string_lossy());
    let mut stmt = conn
        .prepare("SELECT file, vector FROM chunks")
        .expect("查询 chunks");
    let mut files = Vec::new();
    let mut vectors = Vec::new();
    let rows = stmt
        .query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?))
        })
        .expect("读取 chunks");
    for row in rows.flatten() {
        files.push(row.0);
        vectors.push(blob_to_vec(&row.1));
    }
    (files, vectors)
}

fn open_ro(path: &str) -> Connection {
    assert!(
        std::path::Path::new(path).exists(),
        "找不到 {path}（请确认当前仓库目录或显式设置 ST_HOME / ST_KERNEL_DB）"
    );
    Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .unwrap_or_else(|e| panic!("打开 {path}: {e}"))
}

fn read_memory() {
    let conn = open_ro(&resolved_paths().memory_db.to_string_lossy());
    let mut stmt = conn
        .prepare("SELECT name FROM sqlite_master WHERE type='table' ORDER BY name")
        .unwrap();
    let tables: Vec<String> = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .unwrap()
        .filter_map(|r| r.ok())
        .collect();
    let n: i64 = conn
        .query_row("SELECT COUNT(*) FROM memories", [], |r| r.get(0))
        .unwrap();
    let (title, mtype, labels): (String, String, String) = conn
        .query_row(
            "SELECT title, type, labels FROM memories ORDER BY rowid DESC LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    println!("✅ memory.db：{} 张表 {tables:?}", tables.len());
    println!("   记忆 {n} 条；最新: [{mtype}] {title}  labels={labels}");
}

fn read_entities() {
    // v8 单库化：entities.db 已由内核启动迁移并入 kernel.db——只读统计改读主库 kg 表，语义不变
    let conn = open_ro(&resolved_paths().kernel_db.to_string_lossy());
    let n: i64 = conn
        .query_row("SELECT COUNT(*) FROM kg_entities", [], |r| r.get(0))
        .unwrap();
    let p: i64 = conn
        .query_row("SELECT COUNT(*) FROM kg_relations", [], |r| r.get(0))
        .unwrap();
    let mut stmt = conn
        .prepare("SELECT name, COALESCE(pagerank,0) FROM kg_entities ORDER BY pagerank DESC LIMIT 5")
        .unwrap();
    let top: Vec<(String, f64)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .filter_map(|r| r.ok())
        .collect();
    println!("✅ kernel.db：图谱实体 {n}，关系 {p}");
    for (name, pr) in top {
        println!("   {name} ×{pr}");
    }
}

fn read_chunks() {
    let conn = open_ro(&resolved_paths().kernel_db.to_string_lossy());
    let total: i64 = conn
        .query_row("SELECT COUNT(*) FROM chunks", [], |r| r.get(0))
        .unwrap();
    println!("✅ kernel.db chunks：{total} 行");
    let sample: Option<(String, String, Vec<u8>)> = conn
        .query_row(
            "SELECT file, text, vector FROM chunks LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .ok();
    if let Some((file, text, vec_blob)) = sample {
        let t: String = text.chars().take(50).collect();
        println!("   file[0]: {file}");
        println!("   text[0]: {t}…");
        println!("   向量维度：{}", vec_blob.len() / 4);
    }
}
