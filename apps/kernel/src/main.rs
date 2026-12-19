//! 书童 Spike：Rust 只读验证现有数据层
//!
//! 子命令（在仓库任意目录运行，支持 ST_HOME / ST_KERNEL_DB 覆盖）：
//! spike mem —— 读 data/memory.db：表清单 + 记忆数 + 样例
//! spike chunks —— 读 data/chunks_snapshot.parquet：行数 + 向量维度 + 样例
//! （Parquet 快照由旧导出脚本产出；lancedb 直读见 README 注意事项）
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

/// gguf 嵌入查询 → 与 Parquet 快照向量余弦 top-5（Spike 核心验收）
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

    // 读快照全部向量算余弦（top-5）
    let (files, vectors) = load_snapshot_vectors();
    let mut scored: Vec<(usize, f32)> = vectors
        .iter()
        .map(|v| v.iter().zip(q.iter()).map(|(a, b)| a * b).sum::<f32>())
        .enumerate()
        .collect();
    scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap());
    println!("== Rust 检索 top-5（查询: {query}）==");
    for (i, (idx, score)) in scored.iter().take(5).enumerate() {
        println!("{}. {:.4}  {}", i + 1, score, files[*idx]);
    }
}

fn load_snapshot_vectors() -> (Vec<String>, Vec<Vec<f32>>) {
    use arrow_array::Array;
    use arrow_array::cast;
    use arrow_array::types::Float32Type;
    use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
    let path = resolved_paths()
        .data_root
        .join("chunks_snapshot.parquet")
        .to_string_lossy()
        .into_owned();
    let file = std::fs::File::open(&path).expect("打开快照");
    let builder = ParquetRecordBatchReaderBuilder::try_new(file).expect("元数据");
    let reader = builder.build().expect("reader");
    let mut files = Vec::new();
    let mut vectors = Vec::new();
    for batch in reader.into_iter().flatten() {
        let f = cast::as_string_array(batch.column_by_name("file").unwrap().as_ref());
        let v = cast::as_fixed_size_list_array(
            batch.column_by_name("vector").unwrap().as_ref(),
        );
        for i in 0..f.len() {
            files.push(f.value(i).to_string());
            let inner = v.value(i);
            let fa = cast::as_primitive_array::<Float32Type>(inner.as_ref());
            vectors.push(fa.values().to_vec());
        }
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
    use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
    let path = resolved_paths()
        .data_root
        .join("chunks_snapshot.parquet")
        .to_string_lossy()
        .into_owned();
    assert!(std::path::Path::new(&path).exists(), "找不到 {path}（先在仓库根执行导出，见 README）");
    let file = std::fs::File::open(&path).expect("打开快照");
    let builder = ParquetRecordBatchReaderBuilder::try_new(file).expect("读 parquet 元数据");
    let total = builder.metadata().file_metadata().num_rows();
    println!("✅ chunks_snapshot.parquet：{total} 行（zstd）");
    let reader = builder.build().expect("构建 reader");
    let first = reader.into_iter().next().expect("空文件").expect("读取首批");
    let fields: Vec<String> = first.schema().fields.iter().map(|f| f.name().clone()).collect();
    println!("   字段：{fields:?}");
    if let Some(files) = first.column_by_name("file") {
        let s = arrow_array::cast::as_string_array(files);
        println!("   file[0]: {}", s.value(0));
    }
    if let Some(texts) = first.column_by_name("text") {
        let s = arrow_array::cast::as_string_array(texts);
        let t: String = s.value(0).chars().take(50).collect();
        println!("   text[0]: {t}…");
    }
    if let Some(vectors) = first.column_by_name("vector") {
        let list = arrow_array::cast::as_fixed_size_list_array(vectors);
        println!("   向量维度：{}", list.value_length());
    }
}
