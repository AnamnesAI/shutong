// ═══ 结构重构 自 kernel 单体按横幅分区搬移（保持原有行为）═══
// 模块：api_native
// 去 `use crate:*;` 过渡 glob，显式导入真实引用项（依赖：根 + obs/retrieval/
// agent/auth/queue/ingest/sync/conn/util/kg 十模块；本文件全为路由处理器，axum 导入是
// 活的——保留真实用到的 Json/Html，遗留的 any/delete/get/post 预导入已死，清退）
use crate::{Connection, MemObjectKind, Path, ensure_pending, gguf_path, parse_mem_uri};
use crate::agent::{
    bench_verdict, enqueue_outbox, event_win_from, list_pending, list_pending_scoped,
    skill_outcome_record, skill_proposal_apply, skill_proposal_stage,
    skill_proposals_ensure, wiki_list,
};
use crate::util::now_utc;
use crate::auth::{
    api_space_gate, api_space_gate_multi, audit, identity_principal_of, intelligence_all,
    intelligence_set, llm_budget_cap, llm_day_calls, parse_content_language, parse_ui_locale,
    read_config, write_config,
};
use crate::bootstrap::{model_status, start_model_download};
use crate::conn::{MODEL_MIN_GGUF_BYTES, atomic_write_sync, data_file, kernel_db, unique_tmp_name};
use crate::ingest::{
    chunk_markdown, embed_input_with_breadcrumb, extract_occurred_from_doc, ingest_anomaly_record,
    ingest_zero_stage, occ_opt, redact_for_ingest,
};
use crate::kg::entity_detail;
use crate::llm::{CD_SECS, CD_THRESHOLD, llm_cfg, llm_proto, provider_cooldown, llm_chat_as};
use crate::log::{
    CLIENT_LOG_LAST, client_log_rate_allow, kernel_log_tail, log_event, log_file_path,
};
use crate::obs::{
    blob_to_vec, shared_embedder, shared_embedder_ensure, uuid_v4, vec_to_blob,
};
use crate::queue::{
    MemAsOfRow, asof_instant, edges_asof_buckets, gov_daily_limit, kg_conn, mem_asof_replay,
    queue_conn,
};
use crate::retrieval::{
    HybridParams, MRL_DIM, RequestParamsGuard, RESIDENT_FLAT, RESIDENT_OBS, RetrievalIndex,
    RetrievalTiming, do_hybrid_timed, do_kg, do_memory_hybrid_hits_timed, do_search,
    embed_query_stats, hit_ids, hit_ids_chunks, log_search_hits, resident_mark_reload,
    resident_notify_file, shadow_hnsw_enabled, touch_memory_hits,
    vec_to_i8_blob, vec_to_i8_blob_prefix, with_adjacent_related,
};
use crate::sync::{resolve_mem_object, space_sharing};
use crate::util::{
    PROBE_NAMES, PROBE_RESIDENT_FLAT, mem_db, mem_db_raw, probe_lock,
    probe_read, probe_thread_name, qr_noise, row_ok,
};
use axum::Json;

/// kernel.db 打不开时 API 面禁止 panic 断连——本文件取连
/// helper（api_kg:kconn_or_err 同款范式；memories_list/stats_api 原裸 unwrap 收敛点）。
fn kconn_or_err() -> Result<Connection, String> {
    Connection::open(&kernel_db()).map_err(|e| {
        log_event("warn", "api", &format!("kernel.db 打开失败: {e}"));
        e.to_string()
    })
}



// ── E1a迁出（保持原有行为）──
pub(crate) async fn llm_health_api() -> Json<serde_json::Value> {
    let now = std::time::Instant::now();
    // 锁毒化容忍——裸 unwrap 任一次 panic 毒化后全部请求持续 panic
    let cd = provider_cooldown().lock().unwrap_or_else(|e| e.into_inner());
    let mut providers = serde_json::Map::new();
    for (id, st) in cd.iter() {
        providers.insert(id.clone(), serde_json::json!({
            "failures": st.failures, "in_cooldown": st.in_cooldown(now),
            "cooldown_remaining_secs": st.remaining_secs(now),
        }));
    }
    Json(serde_json::json!({"providers": providers,
        "threshold": CD_THRESHOLD, "cooldown_secs": CD_SECS,
        // 最近一次模型调用失败（启动后尚无失败为 null）——T4 巡检快信号消费面
        "last_failure": crate::llm::llm_last_failure(),
        // T1 补：最近一次成功调用时刻（启动后尚无成功为 null）——巡检据「末次失败 vs 末次
        // 成功」判是否仍故障，不读库（WAL 快照读看不到未落盘的最新行）
        "last_success": crate::llm::llm_last_success()}))
}
// ── E1a迁出（保持原有行为）──
// ═══ ：/models 元数据保留——厂商实时能力字段解析 + 静态目录合并展示 ═══
// 单条 data[] 条目的能力字段解析（多厂商口径按存在性择优）：
// ctx_window 候选优先级：context_length（OpenRouter/Together 显式上下文）
// > max_model_len（vLLM/llama.cpp 服务器口径）
// > top_provider.context_length（OpenRouter 嵌套的实际服务上限）
// > max_tokens（末位兜底——/models 列表语境下多指上下文上限而非输出上限，
// 语义最含糊故排末位；实测各厂商 /models 从不把它当输出上限报）；
// max_output 候选：max_completion_tokens（OpenAI/Azure 明确的输出上限口径）。
// 数值容错：as_u64 只收非负整数，负数/浮点/字符串一律视同缺省。
pub(crate) fn parse_model_meta_fields(entry: &serde_json::Value) -> (Option<u64>, Option<u64>) {
    let ctx = entry["context_length"].as_u64()
        .or_else(|| entry["max_model_len"].as_u64())
        .or_else(|| entry["top_provider"]["context_length"].as_u64())
        .or_else(|| entry["max_tokens"].as_u64());
    let out = entry["max_completion_tokens"].as_u64();
    (ctx, out)
}

/// /models data[] 条目 → {id, meta?} 展示条目。厂商实时值优先、缺字段逐项回落
/// 静态目录（merge_vendor_meta）；merged 视图仅用于响应展示，禁止落盘——llm.json 的
/// meta 持久化是用户显式行为（model_slots_save 通道），本自动通道一律不写任何文件。
/// meta 形状 {ctx_window, max_output?}：只放拿得到的字段（0=未知不展示）；
/// 全无线索（厂商无字段 + 目录不认识）→ 条目保持裸 {id}，与旧行为观感一致。
pub(crate) fn models_entries_with_meta(data: &[serde_json::Value]) -> Vec<serde_json::Value> {
    data.iter().filter_map(|m| {
        let id = m["id"].as_str()?.trim().to_string();
        if id.is_empty() { return None; }
        let mut meta = serde_json::Map::new();
        let (vctx, vout) = parse_model_meta_fields(m);
        if let Some(mm) = crate::model_catalog::merge_vendor_meta(&id, vctx, vout) {
            if mm.ctx_window > 0 { meta.insert("ctx_window".into(), serde_json::json!(mm.ctx_window)); }
            if mm.max_output > 0 { meta.insert("max_output".into(), serde_json::json!(mm.max_output)); }
        }
        let mut e = serde_json::Map::new();
        e.insert("id".into(), serde_json::json!(id));
        if !meta.is_empty() { e.insert("meta".into(), serde_json::Value::Object(meta)); }
        Some(serde_json::Value::Object(e))
    }).collect()
}

pub(crate) async fn llm_models_api(axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String,String>>)
    -> axum::response::Response {
    use axum::response::IntoResponse;
    let provider = q.get("provider").map(|s| s.trim()).unwrap_or_default().to_string();
    let refresh = q.get("refresh").map(|v| v == "1").unwrap_or(false);
    if provider.is_empty() {
        return (axum::http::StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "provider 必填"}))).into_response();
    }
    let v: serde_json::Value = std::fs::read_to_string(data_file("llm.json")).ok()
        .and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
    let Some(p) = v["providers"].get(&provider) else {
        return (axum::http::StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": format!("provider {provider} 不存在")}))).into_response();
    };
    if llm_proto(p["base_url"].as_str().unwrap_or_default(), p["format"].as_str()) {
        return (axum::http::StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "anthropic 协议无公开模型清单，手动填写模型名"}))).into_response();
    }
    // 缓存条目从裸 id 升级为 {id, meta?} 展示条目（merged 视图，600s 窗口内静态目录
    // 值不变，缓存合并结果与现算等价）；其余缓存语义零变化
    static CACHE: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, (std::time::Instant, Vec<serde_json::Value>)>>> =
        std::sync::OnceLock::new();
    let cache = CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    if !refresh {
        if let Some((at, models)) = cache.lock().unwrap_or_else(|e| e.into_inner()).get(&provider) {
            if at.elapsed() < std::time::Duration::from_secs(600) {
                return Json(serde_json::json!({"ok": true, "cached": true,
                    "models": models})).into_response();
            }
        }
    }
    let base = p["base_url"].as_str().unwrap_or_default().trim_end_matches('/').to_string();
    let key = p["api_key"].as_str().unwrap_or_default().to_string();
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(20)).build().map_err(|e| e.to_string());
    let resp = match client {
        Ok(c) => c.get(format!("{base}/models")).bearer_auth(&key).send().await,
        Err(e) => return (axum::http::StatusCode::BAD_GATEWAY,
            Json(serde_json::json!({"error": e}))).into_response(),
    };
    // data[] 逐条解析元数据并与静态目录合并；解析失败/无 data → 空表
    //（与旧行为同容错口径，不因响应形状怪异而 5xx）
    let models: Vec<serde_json::Value> = match resp {
        Ok(r) if r.status().is_success() => r.json::<serde_json::Value>().await.ok()
            .and_then(|v| v["data"].as_array().map(|a| models_entries_with_meta(a)))
            .unwrap_or_default(),
        Ok(r) => return (axum::http::StatusCode::BAD_GATEWAY,
            Json(serde_json::json!({"error": format!("provider /models HTTP {}", r.status())}))).into_response(),
        Err(e) => return (axum::http::StatusCode::BAD_GATEWAY,
            Json(serde_json::json!({"error": format!("provider 不可达: {e}")}))).into_response(),
    };
    cache.lock().unwrap_or_else(|e| e.into_inner())
        .insert(provider.clone(), (std::time::Instant::now(), models.clone()));
    Json(serde_json::json!({"ok": true, "cached": false, "count": models.len(),
        "models": models})).into_response()
}
// ── E1a迁出（保持原有行为）──
pub(crate) async fn llm_config_get() -> Json<serde_json::Value> {
    // 永不回传 key。llm_cfg 返回 (base, key, model)——第二位是 key，
    // 曾被解构成 (base, model, _) 导致 key 当 model 回传（审计 ）
    match llm_cfg() {
        Some((base, _key, model)) => Json(serde_json::json!({
            "configured": true, "base_url": base, "model": model})),
        None => Json(serde_json::json!({"configured": false})),
    }
}
// ── E1a迁出（保持原有行为）──
pub(crate) async fn model_status_api() -> Json<serde_json::Value> {
    Json(model_status())
}
// ── E1a迁出（保持原有行为）──
pub(crate) async fn model_download_api() -> Json<serde_json::Value> {
    Json(start_model_download())
}
// ── E1a迁出（保持原有行为）──
pub(crate) async fn local_llm_status_api() -> Json<serde_json::Value> {
    let mut state = std::fs::read_to_string(data_file("local_llm_download.json")).ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .unwrap_or(serde_json::json!({"status":"not_installed"}));
    // 目录验真：下载存档说 done 但模型目录已不在（用户清理/卸载）→ 如实报未安装
    if state["status"] == "done"
        && !Path::new(&data_file("models/qwen3-4b/model.gguf")).exists() {
        state = serde_json::json!({"status":"not_installed",
            "note":"模型目录已不存在（曾被删除）；需要时可重新下载"});
    }
    if state["status"] == "running" {
        // 线程下载器无 pid，心跳 300s 无更新判失败
        let hb = state["hb"].as_i64().unwrap_or(0);
        if chrono::Utc::now().timestamp() - hb > 300 {
            state = serde_json::json!({"status":"failed","error":"上次下载异常中断，可手动重试"});
        }
    }
    Json(state)
}
// ── E1a迁出（保持原有行为）──
pub(crate) async fn local_llm_download_api() -> Json<serde_json::Value> {
    use std::sync::atomic::Ordering;
    // 下载器 Rust 化（reqwest 流式直拉 GGUF+tokenizer）
    // 进程内原子裁决先行——state 文件读-判窗口内的双触发防不住
    if LOCAL_LLM_DOWNLOADING.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst).is_err() {
        return Json(serde_json::json!({"ok": false, "error": "模型下载已在运行"}));
    }
    let state_path = data_file("local_llm_download.json");
    // state 文件仅作重启恢复：上次运行态心跳 300s 内仍视为在跑（跨进程重启的兜底）
    let current = std::fs::read_to_string(&state_path).ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok());
    if current.as_ref().and_then(|v| v["status"].as_str()) == Some("running") {
        let hb = current.as_ref().and_then(|v| v["hb"].as_i64()).unwrap_or(0);
        if chrono::Utc::now().timestamp() - hb < 300 {
            LOCAL_LLM_DOWNLOADING.store(false, Ordering::SeqCst);
            return Json(serde_json::json!({"ok": false, "error": "模型下载已在运行"}));
        }
    }
    let dir = data_file("models/qwen3-4b");
    let _ = std::fs::create_dir_all(&dir);
    // spawn 失败如实报错（旧代码 .ok 吞掉后假 ok:"starting"，
    // 用户面对的永远是不会发生的下载）
    match std::thread::Builder::new().name("local-llm-download".into())
        .spawn(move || local_llm_download_thread(&state_path, &dir)) {
        Ok(_) => Json(serde_json::json!({"ok": true, "status": "starting"})),
        Err(e) => {
            LOCAL_LLM_DOWNLOADING.store(false, Ordering::SeqCst);
            Json(serde_json::json!({"ok": false, "error": format!("下载线程启动失败: {e}")}))
        }
    }
}
// ── E1a迁出（保持原有行为）──
pub(crate) async fn llm_config_post(Json(body): Json<serde_json::Value>) -> Json<serde_json::Value> {
    let base = body["base_url"].as_str().unwrap_or("").trim().to_string();
    let model = body["model"].as_str().unwrap_or("").trim().to_string();
    let key = body["api_key"].as_str().unwrap_or("").trim().to_string();
    if base.is_empty() || key.is_empty() {
        return Json(serde_json::json!({"ok": false, "error": "base_url/api_key 必填"}));
    }
    // 文件读写+审计入 spawn_blocking。
    // 事务边界：无 DB 事务——llm.json 原子落盘（tmp+sync_all+rename 单文件原子）+
    // 单行 audit INSERT（memory.db 自动提交）；闭包内纯同步无 await。
    let v = tokio::task::spawn_blocking(move || -> serde_json::Value {
        // 保留旧 provider 字段；缺省补齐
        let old = std::fs::read_to_string(data_file("llm.json")).ok()
            .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
            .unwrap_or(serde_json::json!({}));
        let provider = old["provider"].as_str().unwrap_or("custom").to_string();
        let model = if model.is_empty() { "glm-5.3".to_string() } else { model };
        let v = serde_json::json!({"provider": provider, "base_url": base,
            "model": model, "api_key": key});
        // 设置类文件原子落盘（ tmp+sync_all+rename；原裸 fs:write 崩溃留半截 llm.json）
        match atomic_write_sync(&data_file("llm.json"),
                serde_json::to_string_pretty(&v).unwrap_or_default().as_bytes()) {
            Ok(_) => {
                // L2 操作审计：LLM 配置保存（不记 api_key）
                audit("config.llm", &model, &serde_json::json!({"provider": provider}).to_string());
                serde_json::json!({"ok": true, "model": model})
            }
            Err(e) => serde_json::json!({"ok": false, "error": e.to_string()}),
        }
    }).await
    .unwrap_or_else(|e| serde_json::json!({"ok": false, "error": format!("配置保存工作线程异常: {e}")}));
    Json(v)
}
// ── E1a迁出（保持原有行为）──
pub(crate) async fn retrieval_engine_post(Json(body): Json<serde_json::Value>) -> Json<serde_json::Value> {
    let engine = body["engine"].as_str().unwrap_or("").trim().to_string();
    if !["flat", "hnsw"].contains(&engine.as_str()) {
        return Json(serde_json::json!({"ok": false, "error": "engine 须为 flat|hnsw"}));
    }
    // config 读写+审计入 spawn_blocking。
    // 事务边界：无 DB 事务——config.json 单文件写+单行 audit INSERT；闭包内纯同步。
    let v = tokio::task::spawn_blocking(move || -> serde_json::Value {
        let mut cfg = read_config();
        cfg["retrieval"]["engine"] = engine.clone().into();
        write_config(&cfg);
        // L2 操作审计：检索引擎切换
        audit("config.retrieval_engine", &engine, &serde_json::json!({}).to_string());
        serde_json::json!({"ok": true, "engine": engine,
            "note": "hnsw 失败自动回落 flat；评测守护仍以 50 题口径为准"})
    }).await
    .unwrap_or_else(|e| serde_json::json!({"ok": false, "error": format!("引擎切换工作线程异常: {e}")}));
    Json(v)
}
// ── E1a迁出（local_llm_download_api 的伴生符号）──
pub(crate) static LOCAL_LLM_DOWNLOADING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
pub(crate) fn local_llm_download_thread(state_path: &str, dir: &str) {
    let _guard = LocalLlmDownloadGuard; // D1-捎带：任何退出路径复位进程内运行标志
    let write_state = |v: serde_json::Value| {
        // tmp 唯一名——下载心跳与完成态同路径高频覆写，固定名撞并发写会互踩
        let tmp = unique_tmp_name(state_path);
        if std::fs::write(&tmp, v.to_string()).is_ok() {
            let _ = std::fs::rename(&tmp, state_path);
        }
    };
    write_state(serde_json::json!({"status": "running", "repo": "Qwen/Qwen3-4B-GGUF",
        "started_at": chrono::Utc::now().to_rfc3339(), "hb": chrono::Utc::now().timestamp()}));
    let hf_base = std::env::var("HF_ENDPOINT")
        .ok()
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .filter(|s| s.starts_with("https://") || s.starts_with("http://"));
    let hf_candidates = |path: &str| -> Vec<String> {
        let mut urls = Vec::new();
        if let Some(ref b) = hf_base {
            urls.push(format!("{b}/{path}"));
        }
        let upstream = format!("https://huggingface.co/{path}");
        if !urls.contains(&upstream) {
            urls.push(upstream);
        }
        let mirror = format!("https://hf-mirror.com/{path}");
        if !urls.contains(&mirror) {
            urls.push(mirror);
        }
        urls
    };
    let files: Vec<(&str, Vec<String>)> = vec![
        ("model.gguf", hf_candidates("Qwen/Qwen3-4B-GGUF/resolve/main/Qwen3-4B-Q4_K_M.gguf")),
        ("tokenizer.json", hf_candidates("Qwen/Qwen3-4B/resolve/main/tokenizer.json")),
    ];
    for (name, urls) in &files {
        let dest = format!("{dir}/{name}");
        // 已就位文件跳过（重触发不重下 2.4GB）；：gguf 主文件与
        // installed_at 同口径 >1GB 才算就位——截断件不跳过，重触发即可修复
        if let Ok(md) = std::fs::metadata(&dest) {
            let placed = if *name == "model.gguf" { md.len() > MODEL_MIN_GGUF_BYTES } else { md.len() > 0 };
            if placed { eprintln!("[local-llm] {name} 已存在（{}B），跳过", md.len()); continue; }
        }
        let mut last_err = String::new();
        for url in urls {
            match local_llm_download_one(url, &dest, state_path, name) {
                Ok(sz) => { eprintln!("[local-llm] {name} 下载完成（{sz}B）"); last_err.clear(); break; }
                Err(e) => { log_event("warn", "llm", &format!("{name} ← {url} 下载失败: {e}")); last_err = e; }
            }
        }
        if !last_err.is_empty() {
            let _ = std::fs::remove_file(format!("{dest}.part"));
            write_state(serde_json::json!({"status": "failed", "repo": "Qwen/Qwen3-4B-GGUF",
                "error": format!("{name}: {last_err}").chars().take(500).collect::<String>(),
                "finished_at": chrono::Utc::now().to_rfc3339()}));
            return;
        }
    }
    write_state(serde_json::json!({"status": "done", "repo": "Qwen/Qwen3-4B-GGUF",
        "path": dir, "finished_at": chrono::Utc::now().to_rfc3339()}));
}
// ── E1a迁出（local_llm 伴生符号）──
pub(crate) struct LocalLlmDownloadGuard;
impl Drop for LocalLlmDownloadGuard {
    fn drop(&mut self) {
        LOCAL_LLM_DOWNLOADING.store(false, std::sync::atomic::Ordering::SeqCst);
    }
}
// ── E1a迁出（local_llm 伴生符号）──
pub(crate) fn local_llm_download_one(url: &str, dest: &str, state_path: &str, label: &str) -> Result<u64, String> {
    use std::io::{Read, Write};
    // 统一收口（3600s 键——大文件下载专用，与短超时键互不串台）
    let client = crate::util::sync_http_client(60 * 60, None);
    let mut resp = client.get(url).send().map_err(|e| e.to_string())?;
    if !resp.status().is_success() { return Err(format!("HTTP {}", resp.status())); }
    let total: u64 = resp.headers().get(reqwest::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok()).and_then(|v| v.parse().ok()).unwrap_or(0);
    let part = format!("{dest}.part");
    let mut out = std::fs::File::create(&part).map_err(|e| e.to_string())?;
    let mut buf = [0u8; 1024 * 256];
    let mut done: u64 = 0;
    let mut hb_at = std::time::Instant::now();
    loop {
        let n = resp.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 { break; }
        out.write_all(&buf[..n]).map_err(|e| e.to_string())?;
        done += n as u64;
        if hb_at.elapsed().as_secs() >= 3 {
            hb_at = std::time::Instant::now();
            let pct = if total > 0 { (done * 100 / total) as u64 } else { 0 };
            let _ = std::fs::write(state_path, serde_json::json!({
                "status": "running", "file": label, "pct": pct,
                "downloaded": done, "total": total,
                "hb": chrono::Utc::now().timestamp()}).to_string());
        }
    }
    out.flush().map_err(|e| e.to_string())?;
    // 落位前 Content-Length 对账——服务端报了长度而流提前收尽
    // （连接截断）时删 .part 报错，绝不把半截件 rename 成正式件（防「已就位」假象）
    if total > 0 && done != total {
        let _ = std::fs::remove_file(&part);
        return Err(format!("下载不完整：收 {done}B / 应 {total}B"));
    }
    std::fs::rename(&part, dest).map_err(|e| e.to_string())?;
    Ok(done)
}
// 影子 HNSW 实验退役存根：URL 保留
// （不 404，避免外部书签/巡检脚本断链），live 影子探针段随影子状态删除，daily 历史行
// 只读回放（shadow_daily.jsonl 数据文件不删），obs 只剩 resident_reload 段（RESIDENT_OBS），
// 并回显已失效的 retrieval.shadow_hnsw 配置值供运维检查。──
pub(crate) async fn shadow_report_api() -> Json<serde_json::Value> {
    // 日报文件读（shadow_daily.jsonl）+常驻探针段入
    // spawn_blocking——文件读不占
    // tokio worker；探针锁为内存原子表无阻塞。
    let v = tokio::task::spawn_blocking(|| -> serde_json::Value {
        let hist = std::fs::read_to_string(data_file("shadow_daily.jsonl")).unwrap_or_default();
        let daily: Vec<serde_json::Value> = hist.lines().rev().take(14)
            .filter(|l| !l.trim().is_empty())
            .filter_map(|l| serde_json::from_str(l).ok()).collect();
        // 常驻 Flat 内存口径（未初始化时不强占——首轮检索后可见）
        // G1-fix-C：槽=Arc 快照+生效戳；memory_report 只读快照本体
        let flat_report = RESIDENT_FLAT.get().map(|cell| {
            let g = probe_lock(cell, PROBE_RESIDENT_FLAT);
            let mut r = g.snap.memory_report();
            r["resident"] = true.into(); // 此处报告的就是常驻实例本体
            r
        });
        // F4遗留观测面：常驻重装计数快照（影子 skip 五桶已随
        // 影子退役删除，见 RESIDENT_OBS）。
        serde_json::json!({
            "ok": true,
            "retired": true,
            "note": "影子 HNSW 实验已退役，保留本端点用于历史只读与常驻索引状态观测",
            "switch": {"retrieval.shadow_hnsw": shadow_hnsw_enabled(),
                "effective": false, "rollback": "disable_shadow_hnsw"},
            "daily": daily, "flat": flat_report,
            "obs": RESIDENT_OBS.snapshot_json()
        })
    }).await
    .unwrap_or_else(|e| serde_json::json!({"error": format!("影子对账工作线程异常: {e}")}));
    Json(v)
}
// ── I1-probe：关键锁持有者登记查询（admin 权限面，只读无锁原子表；楔死复发诊断降为查表）──
// json：锁名/held/线程 id/held_ms/线程名（查不到 name 前端回落 id）。鉴权走全局
// remote_auth_mw（/api 面管理级，admin_reprocess 同权限面）；无 DB/无阻塞。
pub(crate) async fn lock_probes_api() -> Json<serde_json::Value> {
    let probes: Vec<serde_json::Value> = PROBE_NAMES.iter().enumerate().map(|(idx, name)| {
        let (tid, held_ms) = probe_read(idx);
        if tid == 0 {
            serde_json::json!({"lock": name, "held": false})
        } else {
            serde_json::json!({"lock": name, "held": true, "thread_id": tid,
                "thread_name": probe_thread_name(tid), "held_ms": held_ms})
        }
    }).collect();
    Json(serde_json::json!({"ok": true, "probes": probes}))
}
// ── E1a迁出（保持原有行为）──
pub(crate) async fn i8_backfill_api(Json(body): Json<serde_json::Value>) -> Json<serde_json::Value> {
    let batch = body["batch"].as_u64().unwrap_or(500).clamp(50, 2000) as usize;
    // T2.2：dim=512 时重写已有 i8 blob 为前缀维度（幂等：长度已=4+dim 的行跳过）
    let dim = body["dim"].as_u64().map(|v| v as usize);
    // 批量 blob 回填循环（重 IO/重计算长任务）整体入
    // spawn_blocking。事务边界：无显式事务——ALTER/CREATE INDEX/
    // 逐行 UPDATE 各自自动提交（幂等可重跑口径不变）；闭包内纯同步无 await。
    let v = tokio::task::spawn_blocking(move || -> serde_json::Value {
        let conn = match Connection::open(&kernel_db()) { Ok(c) => c, Err(e) =>
            return serde_json::json!({"ok": false, "error": e.to_string()}) };
        let _ = conn.execute("ALTER TABLE chunks ADD COLUMN vector_i8 BLOB", []);
        // 相邻块联想按 file 查 chunks——无索引时 fuse 段随 i8 列膨胀全表扫（38ms→0.8ms 实测）
        let _ = conn.execute("CREATE INDEX IF NOT EXISTS idx_chunks_file ON chunks(file)", []);
        resident_mark_reload(); // T2.3：blob 重写后常驻须整体重装
        let total_before: i64 = conn.query_row(
            "SELECT COUNT(*) FROM chunks WHERE vector_i8 IS NULL", [], |r| r.get(0))
            .unwrap_or(-1);
        let mut filled = 0i64;
        loop {
            let need_rewrite = dim.is_some();
        let sql_pick = if need_rewrite {
            "SELECT id, vector FROM chunks WHERE vector_i8 IS NULL OR length(vector_i8)!=?2 LIMIT ?1"
        } else {
            "SELECT id, vector FROM chunks WHERE vector_i8 IS NULL LIMIT ?1"
        };
        let rows: Vec<(i64, Vec<u8>)> = conn.prepare(sql_pick)
                .and_then(|mut st| st.query_map(rusqlite::params![batch, 4 + dim.unwrap_or(0) as i64], |r| {
                    Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?))
                }).map(|it| it.filter_map(row_ok).collect()))
                .unwrap_or_default();
            if rows.is_empty() { break; }
            for (id, blob) in &rows {
                let v = blob_to_vec(blob);
                let q = match dim { Some(d) => vec_to_i8_blob_prefix(&v, d), None => vec_to_i8_blob(&v) };
                let _ = conn.execute("UPDATE chunks SET vector_i8=?1 WHERE id=?2",
                    rusqlite::params![q, id]);
            }
            filled += rows.len() as i64;
        }
        let left: i64 = match dim {
            Some(d) => conn.query_row("SELECT COUNT(*) FROM chunks WHERE vector_i8 IS NULL OR length(vector_i8)!=?1",
                [4 + d as i64], |r| r.get(0)).unwrap_or(-1),
            None => conn.query_row("SELECT COUNT(*) FROM chunks WHERE vector_i8 IS NULL", [], |r| r.get(0))
                .unwrap_or(-1),
        };
        serde_json::json!({"ok": true, "filled": filled, "total_before": total_before, "left": left})
    }).await
    .unwrap_or_else(|e| serde_json::json!({"ok": false, "error": format!("回填工作线程异常: {e}")}));
    Json(v)
}
/// FIX-1可测内核：/api/search 检索作用域双通道解析——
/// 写面 write_scope_spaces 同型（ 两通道先例），I1 context_bundle/context_pack
/// 「内部分发绕身份注入链」同族收口。
/// ① 第一通道（既有， 评审）：身份 key 直连（identity_principal_of）→
/// api_space_gate 校验/注入 space，授权集随返回值交 handler 压检索空间栈
/// （SEARCH_SPACE_SCOPE → related/adjacent 联想面谓词）；越权 Err 原样上抛
/// （handler 先行返回 {"error"}，响应形状与迁出前逐字一致）。两来源并存（身份直连
/// 且自带 body.scope_spaces）以身份链为准，body 值忽略——与 write_scope_spaces/
/// api_rules scope_spaces_parse「principal 优先」同判据。
/// ② 第二通道（此处新增，）：/mcp 身份经机器令牌内部分发（api_kg mcp_http_api →
/// mcp_tools call_kernel）到达端点时 identity_principal_of=None（机器令牌非身份
/// key），dispatch 对 SCOPED 工具权威注入 body.scope_spaces（call_kernel 在
/// space_gate 之后覆盖调用方自带值）——此前该参数在检索面无消费点，联想面
/// （related.rs spaces_pred 读 SEARCH_SPACE_SCOPE）空栈不收口：ida（仅授权 alpha）
/// 经 /mcp 命中 alpha 记忆时 related 带出 beta 秘密记忆标题+uri（直连同参
/// related=[]，两通道行为分叉， 黑盒观测表明）。本通道消费该参数交 handler 压栈；
/// space 主道过滤不在本通道加闸（/mcp 分发层已先行 space_gate 注入 space；root/
/// 机器令牌直调自带该字段=自限不提权，写面同信任模型）。
/// ③ 无身份且无该字段（root/本机/会话）→ (body.space 原样, None)：零变化兼容锚。
pub(crate) fn search_scope_resolve(headers: &axum::http::HeaderMap, uri: &axum::http::Uri,
    body: &serde_json::Value) -> Result<(Option<String>, Option<Vec<String>>), String> {
    let space = body["space"].as_str().map(str::to_string);
    if let Some(p) = identity_principal_of(headers, uri) {
        // 身份授权空间压入检索空间栈——related/adjacent 联想面挂谓词
        // （root/会话/loopback 全权形态 identity_principal_of 为 None，走第二通道）
        return match api_space_gate(space.as_deref().unwrap_or(""), &p.spaces) {
            Ok(s) => Ok((Some(s), Some(p.spaces.clone()))),
            Err(e) => Err(e),
        };
    }
    // 第二通道：消费 /mcp 分发权威注入的 body.scope_spaces（数组形态，写面
    // write_scope_spaces 第二通道同型单源），交 handler 压 SEARCH_SPACE_SCOPE 收口
    // 联想面（红=本通道缺失时 scope=None、related 带出他空间标题——fix1 回归测试观测表明）。
    Ok((space, dispatch_scope_spaces(body)))
}

// ── ：trim 瘦身变换迁出为纯函数（可测内核，
// search_scope_resolve 同款迁出先例）──三段语义：
// ① 车道配额：trim=top_n 总数上限（非 trim 不进
// 此函数，分层语义保持——检索评测依赖）；车道保底配额——拼接序为记忆在前，朴素
// truncate 会砍光语料车道，时近性抬高的弱相关记忆挤掉真正切题的卷宗块（
// 用户样本观测表明最切题 lib 卷宗块排第 9 位被截，agent 误判"无相关知识"）。记忆优先
// 保底 (cap/2).min(mem_len)，语料分得其余（记忆未用名额让给语料）；G-2 补齐反向：
// 语料未用完的余量回填记忆（上限 min(cap, mem_len)）——兑现「不足名额让给对方」，
// 总输出 ≤cap 且尽量填满（红证：纯记忆 7 条 top_n=1/2/5 曾出 0/1/2）。两车道分数
// 归一口径不同，不跨道重排，全程按原序保留。
// ② 剥联想/归因字段。
// ③ 正文截断：chars.count>200 才截 200 + text_truncated:true（与 chunk 车道同契约；
// G-3 修复后记忆车道 related.rs 出全文，trim:true 的截断+标记在此统一兑现）。
pub(crate) fn trim_slim_hits(out: Vec<serde_json::Value>, cap: usize) -> Vec<serde_json::Value> {
    let mem_len = out.iter().filter(|h| h["kind"] == "memory").count();
    let chunk_len = out.len() - mem_len;
    let quota_mem_base = (cap / 2).min(mem_len);        // 记忆保底（记忆未用名额已让给语料）
    let quota_chunk_base = cap - quota_mem_base;        // 语料分得其余
    // G-2 双向回填：语料车道用不满的名额让回记忆（上限 min(cap, mem_len)）
    let quota_mem = (quota_mem_base + quota_chunk_base.saturating_sub(chunk_len))
        .min(mem_len).min(cap);
    let quota_chunk = cap - quota_mem;
    let mut kept_mem = 0usize;
    let mut kept_chunk = 0usize;
    let mut kept: Vec<serde_json::Value> = vec![];
    for h in out.into_iter() {
        if h["kind"] == "memory" {
            if kept_mem < quota_mem { kept_mem += 1; kept.push(h); }
        } else if kept_chunk < quota_chunk { kept_chunk += 1; kept.push(h); }
    }
    for h in kept.iter_mut() {
        // 剥除集是黑名单口径——出处字段 uri/chunk_id 与 file/section/type/date/
        // id/kind/score 同在保留面（trim 只剥联想/归因，服务器权威出处必须幸存，
        // 两车道一体适用；新增剥除字段时不得把出处字段划入）。combo=精排组合分实验
        // 票的逐行诊断块（归因面，与 breakdown 同类）——trim 剥除（非出处）。
        for k in ["related", "breakdown", "lane", "lanes", "rrf", "relevance_reason",
              "hyde_used", "reranked", "mode", "time_window", "event_date", "combo"] {
            h.as_object_mut().map(|o| o.remove(k));
        }
        if let Some(t) = h.get("text").and_then(|v| v.as_str()) {
            let full_len = t.chars().count();
            if full_len > 200 {
                let cut: String = t.chars().take(200).collect();
                let o = h.as_object_mut().unwrap();
                o.insert("text".into(), serde_json::Value::String(cut));
                o.insert("text_truncated".into(), serde_json::Value::Bool(true));
            }
        }
    }
    kept
}

// 按身份归属查询日志，区分本地、代理与受限用户。
pub(crate) fn caller_sanitize(s: &str) -> String {
    let t = s.trim();
    let mut out = String::with_capacity(t.len());
    for c in t.chars() {
        // 控制字符（\n/\t/\u{0}-\u{1f} 等）：换行会拆 SQL/统计行，统一压成 '_'
        if c.is_control() { out.push('_'); } else { out.push(c); }
    }
    out.chars().take(64).collect()
}

/// 归因取值：四档顺序见上方模块注；每档净化后为空即跳下一档。
pub(crate) fn search_caller_of(principal_user: Option<&str>, body: &serde_json::Value,
    header_val: Option<&str>) -> String {
    let cands = [principal_user, body["scope_caller"].as_str(), header_val];
    for c in cands.into_iter().flatten() {
        let s = caller_sanitize(c);
        if !s.is_empty() { return s; }
    }
    "owner".to_string()
}

// ── E1a迁出（保持原有行为）──
pub(crate) async fn search_api(headers: axum::http::HeaderMap, uri: axum::http::Uri, Json(body): Json<serde_json::Value>) -> axum::response::Response {
    use axum::response::IntoResponse;
    if !Path::new(&gguf_path()).exists() {
        // 模型缺失=服务降级态，200→503（error 体与兼容形状
        // results:[] 逐字保持）；消费方 UI api.ts !r.ok / CLI post ≥400 die /
        // MCP call_kernel 非 404 状态解析 JSON 体均有可读降级路径
        return (axum::http::StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({"error": crate::MODEL_NOT_INSTALLED, "results": []}))).into_response();
    }
    let q = body["query"].as_str().unwrap_or("").to_string();
    // query 空（缺字段/空串/纯空白）→ 400——原静默以空串跑
    // 全链检索，RRF 并列分把全库条目按 ~0.016 并列返回（走查实测「看似有效的垃圾
    // 结果」）。守卫次序照 graph_search S4 先例：模型守卫在前。
    if q.trim().is_empty() {
        return (axum::http::StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "query 必填"}))).into_response();
    }
    // top_n 钳制 [1,100]（对照 remote_search clamp(1,20)）——超大 top_n 会
    // 拉浅 take(top_n*2) 候选池（usize 溢出 wrap），过小/0 使响应为空无诊断价值。
    let top_n = body["top_n"].as_u64().unwrap_or(5).clamp(1, 100) as usize;
    let mode = body["mode"].as_str().map(|s| s.to_string());
    // V7-3a：默认 hybrid，可用 mode 切单路
    // kind=chunk（缺省，向后兼容）|memory（记忆混合检索+联想四源）|all（记忆在前语料在后）
    // graph_lanes=off 可关扩展路（A/B 与回归用，默认开）
    let kind = body["kind"].as_str().unwrap_or("chunk").to_string();
    // kind 白名单——原非法值静默回落 chunk 车道（agent 打错参数拿到单车道
    // 结果无从察觉；mode 白名单 D-低8 同款收口，文案同款）
    if !["chunk", "memory", "all"].contains(&kind.as_str()) {
        return (axum::http::StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": format!("kind 只接受 chunk|memory|all（收到 {kind}）")})))
            .into_response();
    }
    let graph_lanes = body["graph_lanes"].as_str() != Some("off");
    // log=false/fresh=false 供评测确定性（静态排序门禁），生产缺省双开
    let do_log = body["log"].as_bool().unwrap_or(true);
    let do_fresh = body["fresh"].as_bool().unwrap_or(true);
    // mode=deep 只作用于记忆管道（时间窗+HyDE+实体加权+可选重排）；chunks 把 deep 当 hybrid
    // 闭包移入需所有权——chunk_mode 由 Option<&str> 转 Option<String>（语义不变）
    let deep = mode.as_deref() == Some("deep");
    let do_rerank = body["deep_rerank"].as_bool().unwrap_or(false);
    let chunk_mode: Option<String> = if deep { Some("hybrid".to_string()) }
        else { mode.clone() };
    // D-低8：mode 白名单——原非法 mode 静默返回空结果（无法区分无结果与打错参数）
    if let Some(m) = chunk_mode.as_deref() {
        if !["hybrid", "vector", "bm25"].contains(&m) {
            return (axum::http::StatusCode::BAD_REQUEST, Json(serde_json::json!({"error": format!("mode 只接受 hybrid|vector|bm25（收到 {m}）")}))).into_response();
        }
    }
    // C1-①（P0 笔记二跳查询扩展）：two_hop 三态开关——true=强制开/false=强制关/
    // 缺省=auto（chunk hybrid 弱命中+记忆标题词面一致双轴触发，论证见 retrieval.rs
    // TWO_HOP_COV_MIN 节注）。eval 与后续调参的控制面；kind=chunk 路径消费，
    // vector/bm25 诊断单路与 memory/all 车道不接（回归面红线）。
    let two_hop = match body.get("two_hop") {
        None | Some(serde_json::Value::Null) => crate::retrieval::TwoHopMode::Auto,
        Some(serde_json::Value::Bool(true)) => crate::retrieval::TwoHopMode::On,
        Some(serde_json::Value::Bool(false)) => crate::retrieval::TwoHopMode::Off,
        Some(other) => return (axum::http::StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": format!("two_hop 只接受 true|false（缺省 auto=弱命中触发，收到 {other}）")})))
            .into_response(),
    };
    // 身份 key 检索按授权空间收口（root/会话全空间；空间注入/校验同 /mcp space_gate）
    // 检索主链整体入 spawn_blocking
    // 授权空间栈 SEARCH_SPACE_SCOPE 与请求级融合参数 REQ_HYBRID_PARAMS 均为 thread_local
    // 不跨线程：两者在此捕获，闭包内重压同款守卫（search_spaces_enter/RequestParamsGuard），
    // 空间收口与 params 覆盖语义与迁移前逐字等价（闭包外无任何检索读点）。
    // 作用域双通道解析迁出为可测内核 search_scope_resolve
    // （行为锚与两通道语义见该函数注）；身份越权 Err 先行返回，响应形状与迁出前一致。
    let (space, scope_spaces) = match search_scope_resolve(&headers, &uri, &body) {
        Ok(pair) => pair,
        Err(e) => return Json(serde_json::json!({"error": e})).into_response(),
    };
    // 事件时间窗（event_from/event_to，YYYY-MM-DD）
    let event_win = event_win_from(&body);
    // A4：请求级融合参数（cli eval --params 透传；白名单校验，坏参 400 不静默白跑）。
    // 仅本请求检索段生效（guard 作用域），并发请求互不串扰；无 params 字段=零路径变化。
    // 校验留在闭包外（400 先行），生效值随闭包进 blocking 线程重压栈。
    let req_params = if body["params"].is_null() { None } else {
        match HybridParams::from_json(&body["params"]) {
            Ok(p) => Some(p),
            Err(e) => return (axum::http::StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": format!("params 无效: {e}")}))).into_response(),
        }
    };
    // T0.1：timing=true → 响应 {ok,results,timing}（五段耗时 ms）；缺省仍裸数组，存量消费方零影响
    let want_timing = body["timing"].as_bool().unwrap_or(false);
    // trim 瘦身模式（agent/MCP 消费面）——剥联想与归因字段、正文截 200 字，
    // 实测 7KB/5条 → ~2.5KB；缺省 false 存量消费方零影响
    let want_trim = body["trim"].as_bool().unwrap_or(false);
    // T2.2：MRL 截断实验维度（如 512）——仅影响向量路粗筛，精排/评测口径见任务书
    // D-低9：mrl 钳制 ≥1——Some(0) 会落 i8 粗扫维度不符全 0 分，20 条任意序行
    // 仍以 w_vector=0.4 进 RRF 污染融合
    let mrl = body["mrl"].as_u64().map(|v| (v.max(1)) as usize);
    // （查询调用方归因）：spawn_blocking 前算好调用方标签（身份/分发层注入/钩子头/
    // owner 四档，search_caller_of），随闭包传入三处 log_search_hits 落 query_log.user
    let principal_user = identity_principal_of(&headers, &uri).map(|p| p.user)
        .filter(|u| !u.is_empty());
    let caller = search_caller_of(principal_user.as_deref(), &body,
        headers.get("x-st-caller").and_then(|v| v.to_str().ok()));
    let r = tokio::task::spawn_blocking(move || -> axum::response::Response {
        let space = space.as_deref();
        let _space_scope = scope_spaces.as_deref()
            .map(|spaces| crate::retrieval::search_spaces_enter(Some(spaces)));
        let _params_guard = req_params.map(RequestParamsGuard::arm);
        let reply = |mut out: Vec<serde_json::Value>, tm: RetrievalTiming| {
            // 卷宗增补关系富化（kind=="chunk" 命中项附 supplement_of/has_supplements
            // 提示；doc_supplements 表缺失/库不可开静默空映射，零开销路径不建表）
            if let Ok(kc) = Connection::open(kernel_db()) { crate::docsupp::enrich_hits(&kc, &mut out); }
            if want_trim {
                let cap = (body["top_n"].as_u64().unwrap_or(5) as usize).max(1);
                out = trim_slim_hits(out, cap);
            }
            Json(if want_timing {
                serde_json::json!({"ok": true, "results": out, "timing": tm.to_json()})
            } else { serde_json::Value::Array(out) })
        };
        // 请求路径不允许 panic 断连——kernel.db 打不开（锁死/损坏/盘故障）
        // 一律降级 500 JSON（先例 i8_backfill_api 范式），客户端可重试而非连接被杀。
        let kernel_open = || -> Result<Connection, String> {
            Connection::open(&kernel_db()).map_err(|e| {
                log_event("warn", "search", &format!("kernel.db 打开失败，检索降级 500: {e}"));
                e.to_string()
            })
        };
        match kind.as_str() {
            "memory" => {
                let kconn = match kernel_open() {
                    Ok(c) => c,
                    Err(e) => return (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                        Json(serde_json::json!({"error": format!("kernel.db 打开失败: {e}")}))).into_response(),
                };
                let mconn = mem_db();
                let (out, tm) = do_memory_hybrid_hits_timed(&kconn, &mconn, &q, top_n, space, graph_lanes,
                                                do_fresh, deep, do_rerank, event_win);
                if do_log { log_search_hits("memory", &q, &hit_ids(&out, "memory"), &hit_ids_chunks(&out), &caller); }
                touch_memory_hits(&mconn, &out); // 命中写回使用信号（静默失败不阻塞）
                reply(out, tm).into_response()
            }
            "all" => {
                let kconn = match kernel_open() {
                    Ok(c) => c,
                    Err(e) => return (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                        Json(serde_json::json!({"error": format!("kernel.db 打开失败: {e}")}))).into_response(),
                };
                let mconn = mem_db();
                let (mut out, tm) = do_memory_hybrid_hits_timed(&kconn, &mconn, &q, top_n, space, graph_lanes,
                                                    do_fresh, deep, do_rerank, event_win);
                let (chunks, tc) = do_hybrid_timed(&q, top_n, chunk_mode.as_deref(), space, graph_lanes, do_fresh, mrl);
                let ta = std::time::Instant::now();
                out.extend(with_adjacent_related(&kconn, &chunks));
                let mut tm = tm.merge(tc);
                tm.fuse_ms += RetrievalTiming::ms(ta);
                if do_log { log_search_hits("all", &q, &hit_ids(&out, "memory"), &hit_ids_chunks(&out), &caller); }
                touch_memory_hits(&mconn, &out); // 命中写回使用信号（静默失败不阻塞）
                reply(out, tm).into_response()
            }
            _ => {
                let kconn = match kernel_open() {
                    Ok(c) => c,
                    Err(e) => return (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                        Json(serde_json::json!({"error": format!("kernel.db 打开失败: {e}")}))).into_response(),
                };
                // C1-①：二跳包装入口（替代直调 do_hybrid_timed）——Off/未触发路径逐字节
                // 等价直调；命中行新增 two_hop/expanded 出处留痕字段，trim 黑名单剥除集
                // 不含（B1 出处保留面先例），trim 后必须幸存
                let (chunks, mut tc) = crate::retrieval::do_hybrid_two_hop(&q, top_n, chunk_mode.as_deref(),
                    space, graph_lanes, do_fresh, mrl, two_hop);
                let ta = std::time::Instant::now();
                let out = with_adjacent_related(&kconn, &chunks);
                tc.fuse_ms += RetrievalTiming::ms(ta);
                if do_log { log_search_hits("chunk", &q, &[], &hit_ids_chunks(&out), &caller); }
                reply(out, tc).into_response()
            }
        }
    }).await;
    // JoinError（闭包 panic）：旧形态 panic 直接断连；统一降级 500 JSON 可诊断可重试
    r.unwrap_or_else(|e| {
        log_event("error", "search", &format!("检索工作线程 panic 或异常退出: {e}"));
        (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": format!("检索工作线程异常: {e}")}))).into_response()
    })
}
// ── E1a迁出（保持原有行为）──
// owner 解析链见 remember_owner_of——响应回显
// 实际生效 owner（成功响应由 remember_event_persist 落列并回显；早退/闭包错误路径
// 由 handler 兜底补 owner 字段，加字段不破坏既有消费者）。
pub(crate) async fn remember_api(headers: axum::http::HeaderMap, uri: axum::http::Uri,
    Json(body): Json<serde_json::Value>) -> Json<serde_json::Value> {
    let owner = remember_owner_of(&headers, &uri, &body);
    // 可选 valid_until 前置校验——坏日期在模型检查/写入之前就拒
    let valid_norm = match remember_valid_until_param(&body) {
        Some(v) => v,
        None => return Json(serde_json::json!({"ok": false,
            "error": "valid_until 须为 YYYY-MM-DD 或 RFC3339", "owner": owner})),
    };
    if !Path::new(&gguf_path()).exists() {
        return Json(serde_json::json!({"ok": false, "error": "请先下载本地检索模型", "owner": owner}));
    }
    let content = body["content"].as_str().unwrap_or("").trim().to_string();
    if content.is_empty() {
        return Json(serde_json::json!({"ok": false, "error": "content 必填", "owner": owner}));
    }
    let title = body["title"].as_str().filter(|s| !s.trim().is_empty())
        .map(|s| s.to_string()).unwrap_or_else(|| content.chars().take(40).collect());
    let mtype = body["type"].as_str().unwrap_or("fact").to_string();
    let importance = body["importance"].as_f64().unwrap_or(0.5);
    let event_date = body["event_date"].as_str().unwrap_or("").to_string();
    // 空间归属透传——/mcp 身份经 SCOPED 注入 body.space（
    // remember 归 SCOPED），受域 editor 的写入落在自己空间；直连不带 space 保持 default
    let space = body["space"].as_str().map(str::trim).filter(|s| !s.is_empty()).unwrap_or("default").to_string();
    // 同步写段整体入 spawn_blocking。嵌入装载/
    // 加锁与 remember_core_event_spaced → remember_event_persist 的事务
    // （kernel memories INSERT + outbox INSERT 同事务开/提交，）及 L2 审计
    // 全部纯同步——事务整体在闭包内，无 await 穿插（事务不跨 await 红线）。
    let owner_in_task = owner.clone(); // 闭包 move 捕获；await 后兜底回显仍用外层 owner
    let had_valid_until = valid_norm.is_some();
    let valid_norm_in = valid_norm.clone();
    let scope_norm = crate::adjudicate::normalize_scope(body["scope"].as_str().unwrap_or(""));
    let source_kind = match crate::memory::write::validate_source_kind(body["source_kind"].as_str().unwrap_or("")) {
        Ok(k) => k.to_string(),
        Err(e) => return Json(serde_json::json!({"ok": false, "error": e, "owner": owner})),
    };
    let source_ref = body["source_ref"].as_str().unwrap_or("").trim().to_string();
    let supersedes = match body.get("supersedes") {
        None | Some(serde_json::Value::Null) => String::new(),
        Some(serde_json::Value::String(s)) => s.trim().to_string(),
        Some(_) => {
            return Json(serde_json::json!({
                "ok": false,
                "error": "supersedes must be a string",
                "owner": owner
            }));
        }
    };
    // valid_until_applied 必须由闭包返回值带出——
    // bool 是 Copy，move 闭包按值捕获后改的是闭包内的副本，外层变量恒为初值 false
    let (mut v, applied_validity) = tokio::task::spawn_blocking(move || -> (serde_json::Value, bool) {
        if !supersedes.is_empty() {
            match crate::util::mem_db_raw() {
                Ok(mconn) => {
                    let has_space_col = mconn.prepare("SELECT space_id FROM memories WHERE 1=0").is_ok();
                    let row_res: Result<(String, String), rusqlite::Error> = if has_space_col {
                        mconn.query_row(
                            "SELECT COALESCE(status, 'active'), COALESCE(space_id, 'default') FROM memories WHERE id = ?1",
                            [&supersedes],
                            |r| Ok((r.get(0)?, r.get(1)?)),
                        )
                    } else {
                        mconn.query_row(
                            "SELECT COALESCE(status, 'active'), 'default' FROM memories WHERE id = ?1",
                            [&supersedes],
                            |r| Ok((r.get(0)?, r.get(1)?)),
                        )
                    };
                    match row_res {
                        Ok((status, target_space)) => {
                            if status.trim() != "active" {
                                return (serde_json::json!({"ok": false, "error": "supersedes target is not active"}), false);
                            }
                            let norm_target = if target_space.trim().is_empty() { "default" } else { target_space.trim() };
                            if norm_target != space {
                                return (serde_json::json!({"ok": false, "error": "supersedes target does not belong to current space"}), false);
                            }
                        }
                        Err(rusqlite::Error::QueryReturnedNoRows) => {
                            return (serde_json::json!({"ok": false, "error": "supersedes target not found"}), false);
                        }
                        Err(e) => {
                            log_event("warn", "db-read", &format!("remember_api supersedes precheck failed: {e}"));
                            return (serde_json::json!({"ok": false, "error": "memory database unavailable"}), false);
                        }
                    }
                }
                Err(e) => {
                    log_event("warn", "db-read", &format!("remember_api memory.db open failed: {e}"));
                    return (serde_json::json!({"ok": false, "error": "memory database unavailable"}), false);
                }
            }
        }
        // 锁毒化容忍 + 装载移出锁外（obs.rs embed_query_shared 双检装载范式）——
        // Embedder:load 秒级装载持锁会让并发请求全体陪等；装载完回填一次，先写者为准
        // 装载 Result 化（shared_embedder_ensure 统一入口）——坏 gguf
        //（存在但损坏）直接 ok:false 可读错误，原 load panic 断连
        if let Err(e) = shared_embedder_ensure() {
            return (serde_json::json!({"ok": false, "error": e}), false);
        }
        let se = shared_embedder();
        let mut guard = se.lock().unwrap_or_else(|e| e.into_inner());
        // ensure 成功后必 Some（OnceLock 装载后无人清空）；防御性 None 降级不 panic
        let Some(emb) = guard.as_mut() else {
            return (serde_json::json!({"ok": false, "error": "嵌入器不可用，请重试"}), false);
        };
        let sup_opt = if supersedes.is_empty() { None } else { Some(supersedes.as_str()) };
        let mut out = crate::memory::write::remember_core_event_spaced_superseding(emb, &content, &title, &mtype, importance, 1.0, "", &event_date, &space, &owner_in_task, sup_opt);
        // L2 操作审计：remember 成功（只记 id+标题，不存正文）
        if out["ok"].as_bool() == Some(true) {
            let t60: String = title.chars().take(60).collect();
            audit("memory.remember", out["id"].as_str().unwrap_or(""),
                  &serde_json::json!({"title": t60, "type": mtype}).to_string());
            if out["superseded_applied"].as_bool() == Some(true) {
                audit("memory.supersede", out["id"].as_str().unwrap_or(""),
                      &serde_json::json!({"supersedes": supersedes}).to_string());
            }
        }
        // 写入成功后按需落 valid_until / scope / source_ref(+受限来源信任上限)
        let mut applied_validity = false;
        let need_post = valid_norm_in.is_some()
            || !scope_norm.is_empty()
            || !source_ref.is_empty()
            || !source_kind.is_empty();
        if need_post && out["ok"].as_bool() == Some(true) {
            let mid = out["id"].as_str().unwrap_or("").to_string();
            match crate::util::mem_db_raw() {
                Ok(conn) => {
                    if let Some(vt) = valid_norm_in.as_deref() {
                        applied_validity = validity_set_on(&conn, &mid, vt);
                    }
                    if !scope_norm.is_empty() && conn.prepare("SELECT scope FROM memories WHERE 1=0").is_ok() {
                        if conn.execute("UPDATE memories SET scope=? WHERE id=?", rusqlite::params![&scope_norm, &mid]).is_ok() {
                            out["scope"] = serde_json::json!(scope_norm);
                        }
                    }
                    if !source_kind.is_empty() && conn.prepare("SELECT source_kind FROM memories WHERE 1=0").is_ok() {
                        if conn.execute("UPDATE memories SET source_kind=? WHERE id=?", rusqlite::params![&source_kind, &mid]).is_ok() {
                            out["source_kind"] = serde_json::json!(source_kind);
                            out["source_trust_rank"] = serde_json::json!(crate::memory::write::source_kind_trust_rank(&source_kind));
                        }
                    }
                    if !source_ref.is_empty() {
                        if conn.execute("UPDATE memories SET source_ref=? WHERE id=?", rusqlite::params![&source_ref, &mid]).is_ok() {
                            if crate::adjudicate::is_restricted_source(&source_ref) {
                                let _ = conn.execute("UPDATE memories SET claim_status='unverified' WHERE id=?", [&mid]);
                                out["claim_status"] = serde_json::json!("unverified");
                                out["source_trust"] = serde_json::json!("restricted");
                            }
                        }
                    }
                }
                Err(e) => log_event("warn", "db-write", &format!("remember_post: memory.db 不可达: {e}")),
            }
            if valid_norm_in.is_some() && !applied_validity {
                log_event("warn", "db-write", "validity: valid_to 未落到 memories 行");
            }
        }
        (out, applied_validity)
    }).await
    .unwrap_or_else(|e| (serde_json::json!({"ok": false, "error": format!("写入工作线程异常: {e}")}), false));
    // owner 兜底回显——成功响应 persist 已带 owner（不覆盖）；判重拒/嵌入器
    // 降级等错误形态由此补齐，调用方任意响应形态均可读实际生效归因
    if v.get("owner").is_none() { v["owner"] = serde_json::json!(owner); }
    // 带了 valid_until 才追加该键（不带时响应形态零变化）
    if had_valid_until && v["ok"].as_bool() == Some(true) {
        v["valid_until_applied"] = serde_json::json!(applied_validity);
    }
    Json(v)
}

// ═══ 记忆有效期 valid_until 管理 ═══
/// valid_until 归一：`YYYY-MM-DD` → 该日结束 `YYYY-MM-DDT23:59:59Z`；合法 RFC3339 → UTC
/// RFC3339（秒精度）；其余 None（空串亦 None）。
pub(crate) fn normalize_valid_until(s: &str) -> Option<String> {
    let t = s.trim();
    if t.is_empty() { return None; }
    if t.len() == 10 {
        if let Ok(d) = chrono::NaiveDate::parse_from_str(t, "%Y-%m-%d") {
            return Some(format!("{}T23:59:59Z", d.format("%Y-%m-%d")));
        }
    }
    chrono::DateTime::parse_from_rfc3339(t).ok()
        .map(|v| v.with_timezone(&chrono::Utc).to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
}

/// remember 入参解析：None = 非法（拒写）；Some(None) = 未带（或 null）；
/// Some(Some(归一值)) = 设；Some(Some("")) = 空串（不设有效期，合法）。
fn remember_valid_until_param(body: &serde_json::Value) -> Option<Option<String>> {
    match body.get("valid_until") {
        None | Some(serde_json::Value::Null) => Some(None),
        Some(serde_json::Value::String(s)) if s.trim().is_empty() => Some(Some(String::new())),
        Some(serde_json::Value::String(s)) => normalize_valid_until(s).map(|v| Some(v)),
        Some(_) => None,
    }
}

/// 把 valid_to 落到 memories 行；返回是否更新到行。空串即清除。
pub(crate) fn validity_set_on(conn: &Connection, id: &str, valid_to: &str) -> bool {
    conn.execute("UPDATE memories SET valid_to=?1 WHERE id=?2", rusqlite::params![valid_to, id])
        .unwrap_or(0) > 0
}

/// 设/清记忆有效期的可测内核：不存在 → Err("not found")；空间不在授权集 → Err；
/// 坏日期 → Err 且不写库；`valid_until=None` 或空串 = 清除。
pub(crate) fn memory_validity_core(conn: &Connection, scope: Option<&[String]>, id: &str,
    valid_until: Option<&str>) -> Result<serde_json::Value, String> {
    let space = match conn.query_row(
        "SELECT COALESCE(space_id,'default') FROM memories WHERE id=?1", [id], |r| r.get::<_, String>(0)) {
        Ok(s) => s,
        Err(rusqlite::Error::QueryReturnedNoRows) => return Err("not found".to_string()),
        Err(e) => return Err(format!("读取记忆失败: {e}")),
    };
    write_scope_check(scope, "记忆", &space)?;
    let raw = valid_until.unwrap_or("").trim();
    let write = if raw.is_empty() { String::new() } else {
        normalize_valid_until(raw).ok_or("valid_until 须为 YYYY-MM-DD 或 RFC3339")?
    };
    if !validity_set_on(conn, id, &write) {
        // 并发下行刚被删/改：按不存在处理，不谎报成功
        return Err("not found".to_string());
    }
    Ok(serde_json::json!({"ok": true, "id": id, "valid_to": write}))
}

/// `/api/v2/memories/validity`（维护者）：`id` 必填；`valid_until` 缺省/空串 = 清除。
pub(crate) async fn memory_validity_api(headers: axum::http::HeaderMap, uri: axum::http::Uri,
    Json(p): Json<serde_json::Value>) -> Json<serde_json::Value> {
    let id = p["id"].as_str().map(str::trim).unwrap_or("").to_string();
    if id.is_empty() {
        return Json(serde_json::json!({"ok": false, "error": "id 必填"}));
    }
    let scope = write_scope_spaces(&headers, &uri, &p);
    let valid_until = match remember_valid_until_param(&p) {
        Some(v) => v,
        None => return Json(serde_json::json!({"ok": false, "error": "valid_until 须为 YYYY-MM-DD 或 RFC3339"})),
    };
    let id_in = id.clone();
    let valid_in = valid_until.clone();
    let r = tokio::task::spawn_blocking(move || {
        let conn = mem_db();
        memory_validity_core(&conn, scope.as_deref(), &id_in, valid_in.as_deref())
    }).await
    .unwrap_or_else(|e| Err(format!("有效期写入工作线程异常: {e}")));
    match r {
        Ok(v) => {
            audit("memory.validity", &id, &serde_json::json!({"valid_to": v["valid_to"]}).to_string());
            Json(v)
        }
        Err(e) => Json(serde_json::json!({"ok": false, "error": e})),
    }
}

/// /api/remember 落库 owner 解析链——
/// ① body.author：声明性归因覆盖（人工归因允许写他人名——归因是声明性的非授权，
/// 响应回显实际生效值供调用方核对；身份模式下同样允许覆盖，取舍见设计报告）；
/// ② 身份 key 直连（identity_principal_of）：owner=身份 user 名——middleware
/// identity_api_allowed 现不放行本 POST 端点，此臂为纵深防御+白名单未来演进时
/// 两面一致（add_document write_scope_spaces 第一通道同型）；
/// ③ body.scope_owner：/mcp 身份分发注入（机器令牌到达端点 identity_principal_of=None，
/// 身份信息只能随体携带——与 scope_spaces 同信任模型：注入值权威，分发层覆盖
/// 调用方自带值；root/机器令牌直调自带该字段=声明性自归因，与 author 同级不提权）；
/// ④ 兜底 "root"（root/本机通道）。
fn remember_owner_of(headers: &axum::http::HeaderMap, uri: &axum::http::Uri,
    body: &serde_json::Value) -> String {
    if let Some(a) = body["author"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
        return a.to_string();
    }
    if let Some(pr) = identity_principal_of(headers, uri) {
        return pr.user;
    }
    if let Some(u) = body["scope_owner"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
        return u.to_string();
    }
    "root".to_string()
}
// ── E1a迁出（保持原有行为）──
// ═══ ：写面空间归属校验 ═══
// 黑盒观测表明editor 身份经 /mcp memory_link 跨空间建链成功（EXEMPT 无空间强制，
// 内部分发换机器令牌 → 端点 identity_principal_of=None 形同全权）。授权集到达端点的
// 通道有二：/api 直连身份 key（identity_principal_of）/ /mcp 身份（dispatch 层对
// SCOPED 写工具注入 body.scope_spaces，见 mcp_tools.rs call_kernel）。
/// 写作用域解析：身份 key 直连 → principal.spaces；否则读 dispatch 注入的
/// body.scope_spaces（/mcp 面）。None = root/本机全权（写面保持原有行为的兼容锚）。
/// 信任边界：身份 key 无法直达这些 POST 端点（middleware identity_api_allowed 只放
/// 只读白名单），scope_spaces 仅 root/机器令牌调用方可自带——自带的语义是自限，
/// 不构成提权面；/mcp 身份路径该字段由分发层权威覆盖（调用方传值无效）。
/// （迭代）：第二通道含通配 "*" = 全空间授权 → 归一 None（root 轨，与
/// identity_principal_of 通配短路同语义）。旧形态 Some(["*"]) 会被 api_space_gate
/// 注入 space="*"（写进幻影空间）或 write_scope_check 全拒（"*" 不等任何真实空间）
/// 同为「"*" 查无数据」家族，统一按 root 全权处理。
pub(crate) fn write_scope_spaces(headers: &axum::http::HeaderMap, uri: &axum::http::Uri,
    body: &serde_json::Value) -> Option<Vec<String>> {
    if let Some(pr) = identity_principal_of(headers, uri) {
        return Some(pr.spaces);
    }
    dispatch_scope_spaces(body)
}

/// body.scope_spaces 解析（写面/检索面第二通道单源）——
/// 原 write_scope_spaces 尾段抽出共用（防写/读两面口径漂移），数组形态（/mcp dispatch
/// 对 POST 工具的注入形态）。None=root/本机全权（无字段/空集，保持原有行为兼容锚）；
/// 含通配 "*" 归一 None（G2 root 轨语义，与第一通道 identity_principal_of 通配短路同判）。
pub(crate) fn dispatch_scope_spaces(body: &serde_json::Value) -> Option<Vec<String>> {
    body["scope_spaces"].as_array().map(|a| a.iter()
        .filter_map(|v| v.as_str().map(String::from)).collect::<Vec<String>>())
        .filter(|v| !v.is_empty())
        .filter(|v| !crate::auth::spaces_wildcard(v))
}

/// 写作用域守卫的可测内核：目标对象空间 ∈ 授权集（Some 才校验；None 全权直过）。
/// 返回 Err(可读中文错误) 即拒。写面按设计从严：shared 是「全员可读」例外，
/// 不赋予写权——跨空间写一律拒，不套用读面的 space_sharing 放行。
pub(crate) fn write_scope_check(scope: Option<&[String]>, what: &str, space: &str)
    -> Result<(), String> {
    if let Some(allowed) = scope {
        if !allowed.iter().any(|s| s == space) {
            return Err(format!("跨空间写越权：{what} 属空间 {space}，不在你的可访问空间（{}）",
                allowed.join(",")));
        }
    }
    Ok(())
}

pub(crate) async fn add_document_api(headers: axum::http::HeaderMap, uri: axum::http::Uri,
    Json(body): Json<serde_json::Value>) -> axum::response::Response {
    use axum::response::IntoResponse;
    // C2 走查 ：kb:true 且 title 字段缺失/非字符串 → 与显式空串同款
    // 「必填」错误。旧实现 handler 层 unwrap_or("未命名文档") 兜底先于 core 的空串
    // 守卫——agent 漏传 title 会静默创建「未命名文档」桶卷，且所有无标题 kb 卷经跨天
    // 模糊匹配落进同一文件互相覆写（数据陷阱；kb=false 不受影响：非 kb 文件名带内容
    // sha8，不同内容不同文件，无互覆风险，缺省「未命名文档」保持）。守卫置于模型
    // 检查前：纯参数校验先于环境检查，且免模型可测。
    if body["kb"].as_bool().unwrap_or(false) && body["title"].as_str().is_none() {
        return Json(serde_json::json!({"ok": false, "error":
            "kb 模式 title 必填：title 是稳定文件名的锚点，缺失会使所有无标题卷落进同一「未命名文档」文件互相覆写"})).into_response();
    }
    if !Path::new(&gguf_path()).exists() {
        return Json(serde_json::json!({"ok": false, "error": "请先下载本地检索模型"})).into_response();
    }
    let title = body["title"].as_str().unwrap_or("未命名文档").trim().to_string();
    let content = body["content"].as_str().unwrap_or("").trim().to_string();
    let dtype = body["type"].as_str().unwrap_or("design").to_string();
    if content.is_empty() {
        return Json(serde_json::json!({"ok": false, "error": "content 必填"})).into_response();
    }
    // kb 手写知识库模式（bool 缺省 false=旧路径，响应形状不变）。
    // 开库上移 handler 层（core 需 &Connection 做 kb 同名判定；旧路径原为嵌入后开库，
    // 差异仅剩「开库失败时 inbox 已先落盘」的兜底时序，响应字节与状态码不变）
    let kb = body["kb"].as_bool().unwrap_or(false);
    let parent = body["parent"].as_str().map(String::from);
    // Critical-3②：落库空间双通道——/api 直连身份 key 经
    // api_space_gate（未指定=注入首个授权空间，非 default 硬编码）；/mcp 身份经
    // SCOPED 分发注入 body.space + body.scope_spaces（机器令牌到达端点，
    // identity_principal_of=None）；root/直连不带 space=default（既有保持原有行为）。
    // scope 同时约束 kb 覆写路径：先例卷空间不在授权集 → 拒（core 内把关）。
    let (space, scope) = match write_scope_spaces(&headers, &uri, &body) {
        Some(allowed) => {
            let req = body["space"].as_str().map(str::trim).unwrap_or("");
            match api_space_gate(req, &allowed) {
                Ok(s) => (s, Some(allowed)),
                Err(e) => return Json(serde_json::json!({"ok": false, "error": e})).into_response(),
            }
        }
        None => (body["space"].as_str().map(str::trim).filter(|s| !s.is_empty())
            .unwrap_or("default").to_string(), None),
    };
    // 同步写段整体入 spawn_blocking。开库→
    // 嵌入装载→add_document_core（kb=true 覆写管道走 write_document_core 的
    // unchecked_transaction；W3 起 kb=false 写块段同为 unchecked_transaction——事务
    // 开/提交在 core 内纯同步执行，闭包内无 await 穿插）→500/200 分形全部保留。
    // 写库类失败（旧块清理/chunks 写入）保持旧 handler 的 500 口径；其余 ok:false 走 200
    let (r, server_error) = tokio::task::spawn_blocking(move || -> (serde_json::Value, bool) {
        // 请求路径不允许 panic 断连——开库失败降级 500 JSON + warn 留痕。
        let conn = match Connection::open(kernel_db()) {
            Ok(c) => c,
            Err(e) => {
                log_event("warn", "db-write", &format!("add_document kernel.db 打开失败: {e}"));
                return (serde_json::json!({"ok": false, "error": format!("kernel.db 打开失败: {e}")}), true);
            }
        };
        // 嵌入真件接线（write_document_api 同款闭包；core 注入接缝，测试注假向量免模型）：
        // 锁毒化容忍 + 装载移出锁外（obs.rs embed_query_shared 双检装载范式）
        // 嵌入闭包签名返回 Vec 不可携 Err——装载前置到 handler 闭包，
        // 坏 gguf 直接 ok:false（OnceLock 装载后不清空，闭包内必得 Some）
        if let Err(e) = shared_embedder_ensure() {
            return (serde_json::json!({"ok": false, "error": e}), false);
        }
        let embed = |texts: &[String]| -> Vec<Vec<f32>> {
            let se = shared_embedder();
            let mut guard = se.lock().unwrap_or_else(|e| e.into_inner());
            guard.as_mut().map(|e| e.embed(texts)).unwrap_or_default()
        };
        add_document_core(&conn, &title, &content, &dtype, kb,
            parent.as_deref(), &space, scope.as_deref(), embed)
    }).await
    .unwrap_or_else(|e| (serde_json::json!({"ok": false, "error": format!("写入工作线程异常: {e}")}), true));
    if server_error {
        (axum::http::StatusCode::INTERNAL_SERVER_ERROR, Json(r)).into_response()
    } else {
        Json(r).into_response()
    }
}

/// 纯核心（可测，write_document_core 同款接缝）：add_document 入库管道 + G1 kb 分流。
/// 返回 (响应 JSON, 是否 500)——kb=false 路径自旧 handler 逐字节搬移（回归零变化）。
/// kb=true（手写知识库模式，CLI doc-new / MCP add_document kb:true 入口）：
/// dtype 强制 'lib'（chunks.type=lib：不参与提炼、write_document 可覆写）
/// 文件名不带 sha8：{date}-lib-manual-{safe_title}.md（title 安全化：路径分隔符/
/// 空白→连字符、截 60 字符）——稳定文件名=同一篇文档；title 空 → ok:false
/// 同名文件已存在（chunks 有行）→ 不新建平行文件，改走 write_document_core 覆写
/// 管道（天然幂等更新：同一篇文档反复 add=演进），响应=write_document 响应+mode:updated
/// 不存在 → 正常新建入库（kb 文件名、type=lib），响应加 mode:created
/// Critical-3新增两参：
/// space：新卷落库空间（root/直连缺省 default；身份作用域=注入的授权空间——
/// 原 INSERT 不带 space_id 列，身份写入一律落 default 硬编码）
/// scope：写作用域（Some=身份/分发注入的授权集）——kb 覆写路径先例卷空间
/// 不在授权集 → 拒（跨空间写一律拒）；None = root/本机全权（保持原有行为）
pub(crate) fn add_document_core<F>(
    kconn: &Connection,
    title: &str,
    content: &str,
    dtype: &str,
    kb: bool,
    parent: Option<&str>,
    space: &str,
    scope: Option<&[String]>,
    embed: F,
) -> (serde_json::Value, bool)
where F: FnOnce(&[String]) -> Vec<Vec<f32>> {
    let date = chrono::Local::now().format("%Y-%m-%d").to_string();
    let (file, dtype) = if kb {
        // title 必填——kb 稳定文件名以 title 为锚点，空标题无文件名可生成
        let t = title.trim();
        if t.is_empty() {
            return (serde_json::json!({"ok": false, "error": "kb 模式 title 必填"}), false);
        }
        // 文件名安全化：路径分隔符（正反斜杠）/空白→连字符，截 60 字符（chars 计，CJK 安全）
        let safe: String = t.chars()
            .map(|c| if c.is_whitespace() || c == '/' || c == '\\' { '-' } else { c })
            .take(60).collect();
        let file = format!("{date}-lib-manual-{safe}.md");
        // 同名判定（write_document_core 存在性同口径）→ R3-②（P2 跨天平行文件）改模糊
        // 匹配：旧实现 file=?1 精确等值依赖「当天」日期前缀——跨天再提交同题文档时精确
        // 等值不命中 → 新建今天前缀的平行文件，同一篇文档裂成两份。改查
        // LIKE '%-lib-manual-{safe}.md'（剥日期前缀比对），命中即对已有文件走覆写；
        // 新文件命名格式不变。LIKE 通配符转义：safe 可含 %/_（安全化只处理空白与
        // 斜杠），不转义会把 %_ 当通配符误配邻近文件名。ORDER BY file 保命中确定
        // （理论上唯一；异常多行时取字典序最小，可复现）。
        let esc = safe.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_");
        let prior: Option<String> = kconn.query_row(
            "SELECT file FROM chunks WHERE file LIKE ?1 ESCAPE '\\' ORDER BY file LIMIT 1",
            [format!("%-lib-manual-{esc}.md")], |r| r.get(0)).ok();
        if let Some(existing) = prior {
            // kb 覆写守卫——先例卷空间不在授权集即拒（身份经 /mcp 提交
            // 同名标题即可覆写他空间定稿卷，黑盒同型面）。卷存在故 space_id 必可读。
            let prior_space: String = kconn.query_row(
                "SELECT COALESCE(space_id,'default') FROM chunks WHERE file=?1 LIMIT 1",
                [&existing], |r| r.get(0)).unwrap_or_else(|_| "default".to_string());
            if let Err(e) = write_scope_check(scope, "目标卷（kb 同名覆写）", &prior_space) {
                return (serde_json::json!({"ok": false, "error": e}), false);
            }
            // H5 同口径：覆写前脱敏（与新建管道一致，防 kb 更新路径裸入未脱敏原文）
            let content = redact_for_ingest(content, &existing);
            let mut r = write_document_core(kconn, &existing, &content, embed);
            if r["ok"] == serde_json::json!(true) { r["mode"] = serde_json::json!("updated"); }
            return (r, false);
        }
        (file, "lib".to_string())
    } else {
        let slug: String = title.chars().filter(|c| c.is_alphanumeric() || *c == '-' || *c == '_')
            .take(40).collect();
        // 文件名加 8 位 sha(content) 后缀（api_kg url-ingest sha8 先例）
        // 同日同名同类型不再静默覆盖 inbox 原文（旧 chunks 成僵尸）；同内容重提交幂等
        // 落同名文件（sha 确定性），不同内容必得新文件名
        use sha2::{Digest, Sha256};
        let sha8 = &format!("{:x}", Sha256::digest(content.as_bytes()))[..8];
        (format!("{date}-manual-{dtype}-{}-{sha8}.md",
            if slug.is_empty() { "document" } else { &slug }), dtype.to_string())
    };
    // H5 入库脱敏：inbox md 是原文存储，落盘前对 content 脱敏（chunks 侧由
    // chunk_markdown 挂点统一收口；已脱敏文本不含特征前缀，快速路径直通不重复核计）
    let content = redact_for_ingest(content, &file);
    // P3① 遗漏项点：源文件落**真 inbox**（corpus_inbox_dir=data 根兄弟目录，
    // 与 ingest_inbox_native/reprocess/会话路径 lib.rs 同口径）——旧实现写 data_file
    // ("inbox")=$ST_HOME/inbox 为无读者孤儿目录：sources 视图判 orphan、reprocess 对
    // manual 文档必报「原文未在 corpus/inbox 找到」（修复通道断）、不参与重扫与存储统计。
    // data/inbox 现为空，无需搬移。
    let inbox = crate::queue::corpus_inbox_dir();
    if let Err(e) = std::fs::create_dir_all(&inbox) {
        return (serde_json::json!({"ok": false, "error": e.to_string()}), false);
    }
    let source = format!("---\nsource: manual\ntype: {dtype}\ndate: {date}\nconfidential: internal\norigin: desktop\n---\n\n# {title}\n\n{content}\n");
    if let Err(e) = std::fs::write(inbox.join(&file), source) {
        return (serde_json::json!({"ok": false, "error": e.to_string()}), false);
    }
    let pieces = chunk_markdown(&format!("# {title}\n\n{content}"), &file, &dtype);
    // 嵌入输入带面包屑前缀（W1 口径补齐 kb 定稿卷接缝；text 列仍存
    // 下方 INSERT 的原文本，显示/原文检索不受污染）
    let texts = embed_input_with_breadcrumb(&file, &pieces);
    let vectors = embed(&texts);
    // H6 双时间轴：文档级有效时间提取一次（redact 后取数；frontmatter date > 正文落款；
    // 全 chunk 继承同一对 occurred——提取不到留 NULL，宁可空不可错）
    let mut h6_meta = std::collections::HashMap::new();
    h6_meta.insert("date".to_string(), date.clone());
    let (h6_os, h6_oe) = extract_occurred_from_doc(&h6_meta, &content);
    // 写块段单事务（write_document_core 同纪律先例）——DELETE 旧块+
    // INSERT 新块同事务提交，任一步失败整体回滚（旧块保留可检索，关闭「清理成功
    // 后写块失败」的半灌窗口）；unchecked_transaction 支持借用 &Connection。
    // 失败提前 return 时 tx drop 自动回滚（rusqlite Transaction Drop 语义）
    let tx = match kconn.unchecked_transaction() {
        Ok(t) => t,
        Err(e) => return (serde_json::json!({"ok": false, "error": format!("开事务失败: {e}")}), true),
    };
    // 写块前先清同名旧 chunks（ingest.rs:660 事务先删语义）——同内容重提交（sha 后缀
    // 同名）不再叠加残留旧块；清理失败如实 500，不带着旧块半灌新块
    if let Err(e) = tx.execute("DELETE FROM chunks WHERE file=?", [&file])
        .inspect_err(|e| log_event("warn", "db-write", &format!("add_document 旧块清理失败 file={file}: {e}"))) {
        return (serde_json::json!({"ok": false, "error": format!("旧块清理失败: {e}")}), true);
    }
    for ((section, text), vector) in pieces.iter().zip(vectors.iter()) {
        if let Err(e) = tx.execute(
            // space_id 显式落列——身份作用域内新卷落注入的授权空间
            //（root/直连 space=default 与列缺省等值，行为不变）
            "INSERT INTO chunks(file,section,type,date,occurred_start,occurred_end,text,vector,vector_i8,origin,space_id) VALUES(?,?,?,?,?,?,?,?,?, 'desktop', ?)",
            rusqlite::params![file, section, dtype, date, occ_opt(&h6_os), occ_opt(&h6_oe),
                text, vec_to_blob(vector), vec_to_i8_blob_prefix(vector, MRL_DIM), space],
        ).inspect_err(|e| log_event("warn", "db-write", &format!("add_document chunks 写入失败 file={file}: {e}"))) {
            return (serde_json::json!({"ok": false, "error": format!("chunks 写入失败: {e}")}), true);
        }
    }
    if let Err(e) = tx.commit() {
        log_event("warn", "db-write", &format!("add_document 事务提交失败 file={file}: {e}"));
        return (serde_json::json!({"ok": false, "error": format!("事务提交失败: {e}")}), true);
    }
    // 零产出断言——content 非空（入口守卫）却分块为零=分块环节吞文，告警+审计。
    // P3① 遗漏项点：ingest_zero_stage 对「可见正文非空」恒返回 Some（chunk/write
    // 分阶是 inbox 调用方 n==0 守卫下的语义），此处必须先守 pieces 为空再调——与会话路径
    // lib.rs 同款（P3① 修复的遗漏项点）；旧实现裸调导致每次成功 add_document 必落
    // 「原文 X 字节但分块产出 0」假异常+warn+简报计数，并引导操作员误 reprocess。
    if pieces.is_empty() {
        if let Some(stage) = ingest_zero_stage(content.len() as u64, &content, 0) {
            ingest_anomaly_record(kconn, "desktop", &file,
                &format!("原文 {} 字节但分块产出 0", content.len()), stage);
        }
    }
    kb_ledger_discipline(kconn, &inbox.join(&file)); // C2 走查 F2：写通道账本纪律
    resident_notify_file(kconn, &file); // T2.3/F2：常驻快照后台重装通知（置脏+信号，立即返回）
    // T153b：可选 parent 自动登记增补关系（chunks 入库提交后、构造响应前；conn 仍在
    // 生命周期内直接复用）。文档本身成功优先——登记失败不 500，parent_registered:false
    // + parent_error 如实回传；无 parent 时 merge 空对象，响应形状零变化。
    let parent_reg = maybe_register_parent(kconn, &file, parent);
    let mut resp = serde_json::json!({"ok": true, "file": file, "chunks": pieces.len()});
    if kb { resp["mode"] = serde_json::json!("created"); } // G1：新建口径
    if let Some(obj) = parent_reg.as_object() {
        for (k, v) in obj { resp[k] = v.clone(); }
    }
    (resp, false)
}

// ═══ T153b：卷宗增补登记 API 面（core+thin 两层，本文件既有模式）═══
// （docsupp.rs）提供纯核心六函数；本层补 HTTP 面：POST /api/doc_supplement 的
// action 分发（register/unregister）+ add_document 可选 parent 自动登记。
// 审计走 memory.db audit_log（与 /api/audit_log 同源同表）；audit 写失败仅 warn
// 不阻断主流程（增补登记本身在 kernel.db 已事务落定）。

/// 纯核心（可测）：POST /api/doc_supplement 的 action 分发。
/// action 缺省/非法 → {"ok":false,"error":"action 须为 register/unregister"}
/// register：child/parent 任一为空 → {"ok":false,"error":"child/parent 不能为空"}；
/// ensure_table(kconn) 失败 → ok:false；docsupp:register 成功 → {"ok":true,…原 json
/// 展开,"already":…}；Err(e) → {"ok":false,"error":e}（中文错误原样传播）
/// unregister：child 空 → 同款错误；成功 → {"ok":true,"removed":n}
/// register/unregister 成功后向 memory.db audit_log 写审计行（user='docsupplement'，
/// action='register'/'unregister'，target_id=child，details=json{parent,by,note}）——
/// audit 写失败仅 log_event warn 不阻断主流程（登记本身已在 kernel.db 事务落定）。
pub(crate) fn doc_supplement_core(kconn: &Connection, body: &serde_json::Value) -> serde_json::Value {
    match body["action"].as_str().unwrap_or("") {
        "register" => {
            let child = body["child"].as_str().unwrap_or("").trim();
            let parent = body["parent"].as_str().unwrap_or("").trim();
            if child.is_empty() || parent.is_empty() {
                return serde_json::json!({"ok": false, "error": "child/parent 不能为空"});
            }
            if let Err(e) = crate::docsupp::ensure_table(kconn) {
                return serde_json::json!({"ok": false, "error": format!("doc_supplements 建表失败: {e}")});
            }
            let by = body["by"].as_str().unwrap_or("api");
            let note = body["note"].as_str().unwrap_or("");
            match crate::docsupp::register(kconn, child, parent, by, note) {
                Ok(v) => {
                    docsupp_audit("register", child,
                        &serde_json::json!({"parent": parent, "by": by, "note": note}));
                    // 原 json（{"ok":true,"already":bool}）展开进响应——docsupp 后续加字段零改动
                    let mut out = serde_json::Map::new();
                    if let Some(obj) = v.as_object() {
                        for (k, val) in obj { out.insert(k.clone(), val.clone()); }
                    }
                    serde_json::Value::Object(out)
                }
                Err(e) => serde_json::json!({"ok": false, "error": e}),
            }
        }
        "unregister" => {
            let child = body["child"].as_str().unwrap_or("").trim();
            if child.is_empty() {
                return serde_json::json!({"ok": false, "error": "child/parent 不能为空"});
            }
            if let Err(e) = crate::docsupp::ensure_table(kconn) {
                return serde_json::json!({"ok": false, "error": format!("doc_supplements 建表失败: {e}")});
            }
            // 先留 parent 快照供审计（解除后无从查起）
            let parent_before = crate::docsupp::parent_of(kconn, child)
                .map(|(p, _)| p).unwrap_or_default();
            match crate::docsupp::unregister(kconn, child) {
                Ok(n) => {
                    // 仅实际删除（n>0）才审计：幂等空解除不是状态变化，不产生审计噪音
                    if n > 0 {
                        docsupp_audit("unregister", child, &serde_json::json!({"parent": parent_before}));
                    }
                    serde_json::json!({"ok": true, "removed": n})
                }
                Err(e) => serde_json::json!({"ok": false, "error": e}),
            }
        }
        _ => serde_json::json!({"ok": false, "error": "action 须为 register/unregister"}),
    }
}

/// doc_supplement 审计行落 memory.db（与 /api/audit_log 同源同表，五列口径参考
/// memhealth.rs 建表语句）。表缺失自建（CREATE IF NOT EXISTS）；任何失败仅
/// log_event warn，绝不影响主流程返回值。
fn docsupp_audit(action: &str, child: &str, details: &serde_json::Value) {
    let r: Result<(), String> = (|| {
        let conn = Connection::open(data_file("memory.db")).map_err(|e| e.to_string())?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS audit_log(ts TEXT,user TEXT,action TEXT,target_id TEXT,details TEXT);")
            .map_err(|e| e.to_string())?;
        conn.execute("INSERT INTO audit_log(ts,user,action,target_id,details) VALUES(?,?,?,?,?)",
            rusqlite::params![now_utc(), "docsupplement", action, child, details.to_string()])
            .map(|_| ()).map_err(|e| e.to_string())
    })();
    if let Err(e) = r {
        log_event("warn", "docsupp", &format!("doc_supplement 审计写入失败 action={action}: {e}"));
    }
}

/// thin async handler：开 kernel.db + busy_timeout 8000（adjudicate.rs
/// review_detect_native 同口径）调 core。错误按本文件惯例 200+ok:false（不 400）。
/// register 校验 child/parent 卷空间 ∈ 授权集（docsupp
/// register_inner 另有「同空间」一致性校验——这里是身份归属校验，双闸互补，防身份对
/// 他空间卷对登记增补）；unregister 校验 child。身份 key 直连经 identity_principal_of，
/// /mcp 身份经 dispatch 注入 body.scope_spaces；root/本机（None）不变。
pub(crate) async fn doc_supplement_api(headers: axum::http::HeaderMap, uri: axum::http::Uri,
    Json(body): Json<serde_json::Value>) -> axum::response::Response {
    use axum::response::IntoResponse;
    let scope = write_scope_spaces(&headers, &uri, &body);
    // 开库+busy_timeout+core 整体入 spawn_blocking。
    // 事务边界：docsupp register/unregister 各自 BEGIN IMMEDIATE…COMMIT/ROLLBACK（同连接
    // 纯同步）；T4 先例：kernel.db 打开失败降级 200+ok:false，不 panic 断连——形状保留。
    let v = tokio::task::spawn_blocking(move || -> serde_json::Value {
        let conn = match Connection::open(kernel_db()) {
            Ok(c) => c,
            Err(e) => {
                log_event("warn", "api", &format!("doc_supplement kernel.db 打开失败: {e}"));
                return serde_json::json!({"ok": false, "error": format!("kernel.db 打开失败: {e}")});
            }
        };
        if let Err(e) = conn.execute_batch("PRAGMA busy_timeout=8000;") {
            return serde_json::json!({"ok": false, "error": format!("busy_timeout 设置失败: {e}")});
        }
        // 空间归属校验——行存在才判（不存在留给 core/register 的「语料库不
        // 存在」文案）；register 查 child+parent，unregister 查 child
        let is_register = body["action"].as_str() == Some("register");
        let mut targets: Vec<(&str, String)> = vec![("增补篇",
            body["child"].as_str().unwrap_or("").trim().to_string())];
        if is_register {
            targets.push(("母卷", body["parent"].as_str().unwrap_or("").trim().to_string()));
        }
        for (what, f) in &targets {
            if f.is_empty() { continue }
            if let Ok(fs) = conn.query_row(
                "SELECT COALESCE(space_id,'default') FROM chunks WHERE file=?1 LIMIT 1", [f],
                |r| r.get::<_, String>(0)) {
                if let Err(e) = write_scope_check(scope.as_deref(), what, &fs) {
                    return serde_json::json!({"ok": false, "error": e});
                }
            }
        }
        doc_supplement_core(&conn, &body)
    }).await
    .unwrap_or_else(|e| serde_json::json!({"ok": false, "error": format!("增补登记工作线程异常: {e}")}));
    Json(v).into_response()
}

/// add_document 可选 parent 自动登记（纯核心可测）：
/// parent None/空白 → 空对象（无操作——merge 进响应零字段，不谎报成功）
/// ensure_table 失败 / register Err → {"parent_registered":false,"parent_error":…}
/// （文档本身仍成功，登记失败不 500，错误如实回传）
/// register Ok（含 already 幂等）→ {"parent_registered":true}
/// by 固定 "add_document"、note 空（设计）；不写审计（add_document 自有响应字段留痕）。
pub(crate) fn maybe_register_parent(kconn: &Connection, file: &str, parent: Option<&str>) -> serde_json::Value {
    let Some(parent) = parent.map(str::trim).filter(|s| !s.is_empty()) else {
        return serde_json::json!({});
    };
    if let Err(e) = crate::docsupp::ensure_table(kconn) {
        return serde_json::json!({"parent_registered": false, "parent_error": e});
    }
    match crate::docsupp::register(kconn, file, parent, "add_document", "") {
        Ok(_) => serde_json::json!({"parent_registered": true}),
        Err(e) => serde_json::json!({"parent_registered": false, "parent_error": e}),
    }
}

// ═══ ：lib 知识库文档全量覆写写通道（core+thin 两层，t153b 模式）═══
// nmem 迁移定案：chunks.type='lib' 的 Library 文档（团队知识库 24 卷）是手写知识库
// 正文（成品），为其开全量覆写写通道（nmem 手写体验）；其余语料（会话等）只读。

/// C2 走查 ：KB/手写写通道的账本纪律（ingest.rs 入库管道同款，
/// ingest.rs:736/752 先例）：成功写块后 upsert ingest_ledger（ 新口径内容指纹
/// c:sha16）+ 清 ingest_errors 残行。旧实现写通道不落账 → sources 列表/详情对刚写入
/// 的手写卷永远报 stale，reason 还误导为「Python 注册表链导入的旧文件属正常」。
/// 建表 IF NOT EXISTS 兜底（测试内存库/未初始化库无表）；指纹读不出（None）跳过
/// 不落空账；任何失败仅 warn 不阻断主流程（文档本身已成功，账本缺失退化为旧行为）。
fn kb_ledger_discipline(kconn: &Connection, path: &std::path::Path) {
    let r: Result<(), String> = (|| {
        kconn.execute_batch(
            "CREATE TABLE IF NOT EXISTS ingest_ledger(file TEXT PRIMARY KEY, sig TEXT, updated_at TEXT);
             CREATE TABLE IF NOT EXISTS ingest_errors(file TEXT PRIMARY KEY, error TEXT NOT NULL, ts TEXT NOT NULL);")
            .map_err(|e| e.to_string())?;
        let Some(sig) = crate::memhealth::file_content_sig(path) else { return Ok(()); };
        let file = path.file_name().unwrap_or_default().to_string_lossy().to_string();
        kconn.execute("INSERT OR REPLACE INTO ingest_ledger VALUES(?,?,datetime('now'))",
            rusqlite::params![file, sig]).map_err(|e| e.to_string())?;
        kconn.execute("DELETE FROM ingest_errors WHERE file=?", [&file]).map_err(|e| e.to_string())?;
        Ok(())
    })();
    if let Err(e) = r {
        log_event("warn", "db-write", &format!(
            "写通道账本落账失败 file={}: {e}", path.display()));
    }
}

/// 纯核心：仅知识库文档（chunks.type='lib'）放行全量覆写。
/// 管道：校验→覆写 corpus/inbox/<file> 原文（frontmatter 保留/更新 updated_at）→
/// 删旧 chunks→复用 add_document 的分块嵌入管道重灌（同名单事务）→audit。
/// 嵌入注入（FnOnce &[String]->Vec<Vec<f32>>，ingest_session_core 同款接缝）：
/// 生产传真件（shared_embedder），测试注假向量免模型依赖。
pub(crate) fn write_document_core<F>(kconn: &Connection, file: &str, content: &str, embed: F)
    -> serde_json::Value
where F: FnOnce(&[String]) -> Vec<Vec<f32>> {
    let file = file.trim();
    if file.is_empty() { return serde_json::json!({"ok": false, "error": "file 必填"}); }
    // 存在性+类型守卫：任一行非 lib 即拒——C2 走查 F3改「LIMIT 1 取任意
    // 行判型」为全量判定：混合类型文件（直插/迁移病态：同名 lib+session 行）行序决定
    // 放行与否，lib 首行会放行覆写毁掉会话块。COALESCE 口径：NULL type 视为非 lib。
    let total: i64 = kconn.query_row(
        "SELECT COUNT(*) FROM chunks WHERE file=?1", [file],
        |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
    if total == 0 {
        // R3-⑥（P3 文案）：补操作指引——裸「文档不存在」让调用方无从下手
        return serde_json::json!({"ok": false, "error":
            "文档不存在：用 fs_find(find) 查文件名，或 add_document kb:true 新建后再覆写"});
    }
    let non_lib: i64 = kconn.query_row(
        "SELECT COUNT(*) FROM chunks WHERE file=?1 AND COALESCE(type,'')!='lib'", [file],
        |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
    if non_lib > 0 {
        return serde_json::json!({"ok": false, "error": "仅知识库文档（type=lib）支持覆写：会话语料不可改"});
    }
    // 覆写保空间——DELETE+INSERT 原实现不带 space_id，
    // 非 default 卷覆写后被静默拖回 default（空间漂移，授权/检索面随之撕裂）。此处
    // 读旧块空间并在重灌 INSERT 中原样保留（total>0 已保证行存在；Err 降级 default
    // 与列缺省等值，不 panic）。
    let keep_space: String = kconn.query_row(
        "SELECT COALESCE(space_id,'default') FROM chunks WHERE file=?1 LIMIT 1", [file],
        |r| r.get(0)).inspect_err(qr_noise).unwrap_or_else(|_| "default".to_string());
    let content = content.trim();
    if content.is_empty() { return serde_json::json!({"ok": false, "error": "content 必填"}); }
    let updated_at = now_utc();
    // inbox 原文覆写（T4 曾修「同日同名覆盖 inbox 原文」——本通道即显式全量覆写语义）：
    // 读原 frontmatter（---…--- 首块）保留其余键、去旧 updated_at 换新值；无 frontmatter
    //（含原文缺失）生成一块（title=文件名去扩展、type: lib、updated_at）。正文用传入 content。
    let inbox = crate::queue::corpus_inbox_dir();
    let orig = std::fs::read_to_string(inbox.join(file)).unwrap_or_default();
    let fm = if orig.starts_with("---\n") && orig[4..].find("\n---").is_some() {
        let end = orig[4..].find("\n---").unwrap() + 4; // frontmatter 键值区 [4, end)
        orig[4..end].lines()
            .filter(|l| !l.trim_start().starts_with("updated_at:"))
            .collect::<Vec<_>>().join("\n")
    } else {
        format!("type: lib\ntitle: {}", file.strip_suffix(".md").unwrap_or(file))
    };
    let full = format!("---\n{fm}\nupdated_at: {updated_at}\n---\n\n{content}\n");
    if let Err(e) = std::fs::create_dir_all(&inbox)
        .and_then(|_| std::fs::write(inbox.join(file), &full)) {
        return serde_json::json!({"ok": false, "error": format!("inbox 原文覆写失败: {e}")});
    }
    // 分块嵌入管道（add_document 同款）：frontmatter meta 供 H6 有效时间/date，正文=content
    let (meta, _body) = crate::related::parse_frontmatter(&full);
    let date = meta.get("date").cloned()
        .unwrap_or_else(|| chrono::Local::now().format("%Y-%m-%d").to_string());
    let (h6_os, h6_oe) = extract_occurred_from_doc(&meta, content);
    let pieces = chunk_markdown(content, file, "lib");
    // 嵌入输入带面包屑前缀（W1 口径补齐 kb 覆写卷接缝；text 列仍存
    // 下方 INSERT 的原文本 seg）
    let texts = embed_input_with_breadcrumb(file, &pieces);
    let vectors = embed(&texts);
    // T4 单事务替换式落库（session_chunks_rewrite 同纪律；unchecked_transaction 支持借用连接）
    let tx = match kconn.unchecked_transaction() {
        Ok(t) => t,
        Err(e) => return serde_json::json!({"ok": false, "error": format!("开事务失败: {e}")}),
    };
    if let Err(e) = tx.execute("DELETE FROM chunks WHERE file=?", [file]) {
        return serde_json::json!({"ok": false, "error": format!("旧块清理失败: {e}")});
    }
    let mut written = 0usize;
    for ((section, seg), v) in pieces.iter().zip(vectors.iter()) {
        if let Err(e) = tx.execute(
            // space_id 原样保留（keep_space）——覆写不漂移空间归属
            "INSERT INTO chunks(file,section,type,date,occurred_start,occurred_end,text,vector,vector_i8,origin,space_id) VALUES(?,?,?,?,?,?,?,?,?, 'desktop', ?)",
            rusqlite::params![file, section, "lib", date, occ_opt(&h6_os), occ_opt(&h6_oe),
                seg, vec_to_blob(v), vec_to_i8_blob_prefix(v, MRL_DIM), keep_space],
        ) {
            return serde_json::json!({"ok": false, "error": format!("chunks 写入失败: {e}")});
        }
        written += 1;
    }
    if let Err(e) = tx.commit() {
        return serde_json::json!({"ok": false, "error": format!("事务提交失败: {e}")});
    }
    kb_ledger_discipline(kconn, &inbox.join(file)); // C2 走查 F2：写通道账本纪律（提交后落账）
    // H4 零产出断言（add_document 同款）：content 非空（入口守卫）却分块为零=分块吞文
    if pieces.is_empty() {
        if let Some(stage) = ingest_zero_stage(content.len() as u64, content, 0) {
            ingest_anomaly_record(kconn, "desktop", file,
                &format!("原文 {} 字节但分块产出 0", content.len()), stage);
        }
    }
    resident_notify_file(kconn, file); // T2.3/F2：常驻快照后台重装通知（置脏+信号，立即返回）
    docwrite_audit(file, written);
    serde_json::json!({"ok": true, "file": file, "chunks": written, "updated_at": updated_at})
}

/// write_document 审计行落 memory.db（docsupp_audit 同款五列口径）：user='docwrite'
/// action='write_document' target_id=file details={"chunks":n}。表缺失自建；任何失败仅
/// log_event warn，绝不影响主流程返回值。
fn docwrite_audit(file: &str, chunks: usize) {
    let r: Result<(), String> = (|| {
        let conn = Connection::open(data_file("memory.db")).map_err(|e| e.to_string())?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS audit_log(ts TEXT,user TEXT,action TEXT,target_id TEXT,details TEXT);")
            .map_err(|e| e.to_string())?;
        conn.execute("INSERT INTO audit_log(ts,user,action,target_id,details) VALUES(?,?,?,?,?)",
            rusqlite::params![now_utc(), "docwrite", "write_document", file,
                serde_json::json!({"chunks": chunks}).to_string()])
            .map(|_| ()).map_err(|e| e.to_string())
    })();
    if let Err(e) = r {
        log_event("warn", "docwrite", &format!("write_document 审计写入失败 file={file}: {e}"));
    }
}

/// thin async handler（doc_supplement_api 同风格）：kernel 连接+busy_timeout；错误
/// 200+ok:false（不 400）。嵌入真件：shared_embedder 双检装载（装载移出锁外，
/// remember_api/add_document 范式）。路由接线由收口人在 lib.rs 完成。
/// 覆写前校验目标卷空间 ∈ 授权集——身份 key 直连经
/// identity_principal_of，/mcp 身份经 dispatch 注入 body.scope_spaces（机器令牌到达）；
/// root/本机（None）全权不变（黑盒同型：editor 身份可覆写任意空间 lib 卷）。
pub(crate) async fn write_document_api(headers: axum::http::HeaderMap, uri: axum::http::Uri,
    Json(body): Json<serde_json::Value>) -> axum::response::Response {
    use axum::response::IntoResponse;
    let file = body["file"].as_str().unwrap_or_default().to_string();
    let content = body["content"].as_str().unwrap_or_default().to_string();
    let scope = write_scope_spaces(&headers, &uri, &body);
    // 目标卷空间校验置于模型检查前——授权判定先于环境判定（越权请求
    // 不该先撞「请先下载模型」的无关指引）；行存在才判（不存在留给 core 的
    // 「文档不存在」文案，不抢答越权）。kernel.db 打不开时不在此拦（留给闭包内
    // 统一 500 口径）；scope None（root/本机）零开销直过（兼容锚）。
    if scope.is_some() {
        if let Ok(conn) = Connection::open(kernel_db()) {
            if let Ok(fs) = conn.query_row(
                "SELECT COALESCE(space_id,'default') FROM chunks WHERE file=?1 LIMIT 1", [&file],
                |r| r.get::<_, String>(0)) {
                if let Err(e) = write_scope_check(scope.as_deref(), "目标卷", &fs) {
                    return Json(serde_json::json!({"ok": false, "error": e})).into_response();
                }
            }
        }
    }
    if !Path::new(&gguf_path()).exists() {
        return Json(serde_json::json!({"ok": false, "error": "请先下载本地检索模型"})).into_response();
    }
    // 开库+嵌入+core 整体入 spawn_blocking。
    // 事务边界：write_document_core 写块段 unchecked_transaction（DELETE 旧块+INSERT
    // 新块同事务开/提交，T4 单事务替换式落库）——纯同步在闭包内，无 await 穿插。
    // 嵌入闭包签名返回 Vec 不可携 Err——装载在闭包内前置，坏 gguf
    // 直接 ok:false（add_document_api 同款）；闭包内 OnceLock 已装载必得 Some
    let v = tokio::task::spawn_blocking(move || -> serde_json::Value {
        let conn = match Connection::open(kernel_db()) {
            Ok(c) => c,
            Err(e) => {
                log_event("warn", "api", &format!("write_document kernel.db 打开失败: {e}"));
                return serde_json::json!({"ok": false, "error": format!("kernel.db 打开失败: {e}")});
            }
        };
        if let Err(e) = conn.execute_batch("PRAGMA busy_timeout=8000;") {
            return serde_json::json!({"ok": false, "error": format!("busy_timeout 设置失败: {e}")});
        }
        if let Err(e) = shared_embedder_ensure() {
            return serde_json::json!({"ok": false, "error": e});
        }
        let embed = |texts: &[String]| -> Vec<Vec<f32>> {
            let se = shared_embedder();
            let mut guard = se.lock().unwrap_or_else(|e| e.into_inner());
            guard.as_mut().map(|e| e.embed(texts)).unwrap_or_default()
        };
        write_document_core(&conn, &file, &content, embed)
    }).await
    .unwrap_or_else(|e| serde_json::json!({"ok": false, "error": format!("覆写工作线程异常: {e}")}));
    Json(v).into_response()
}

// ═══ T153b 测试：doc_supplement core + maybe_register_parent ═══
// ST_HOME 钉定模式照抄 adjudicate.rs t148_review_auto_tests（fx+lock）：
// audit 走 data_file("memory.db") 真文件，内存库模拟不可行，必须钉临时目录。
#[cfg(test)]
mod t153b_docsupp_api_tests {
    use super::*;

    /// 钉 ST_HOME 临时目录 + memory.db 建五列 audit_log（调用方先持 lock 全程锁）
    fn fx() -> Connection {
        let dir = std::env::temp_dir().join(format!("st_t153b_{}", &crate::uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        let c = Connection::open(dir.join("memory.db")).unwrap();
        c.execute_batch(
            "CREATE TABLE audit_log(ts TEXT, user TEXT, action TEXT, target_id TEXT, details TEXT);").unwrap();
        c
    }
    fn lock() -> std::sync::MutexGuard<'static, ()> {
        crate::rules_api::ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }
    /// kernel 侧最小夹具：chunks 三列 + ensure_table（docsupp.rs t153 夹具同款）
    fn fx_kernel() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE chunks(file TEXT, space_id TEXT NOT NULL DEFAULT 'default', date TEXT);").unwrap();
        crate::docsupp::ensure_table(&c).unwrap();
        c
    }
    fn add_chunk(c: &Connection, file: &str, space: &str) {
        c.execute("INSERT INTO chunks(file, space_id) VALUES(?,?)",
            rusqlite::params![file, space]).unwrap();
    }
    fn audit_count(m: &Connection, action: &str) -> i64 {
        m.query_row("SELECT COUNT(*) FROM audit_log WHERE user='docsupplement' AND action=?",
            [action], |r| r.get(0)).unwrap()
    }

    /// 1. action 非法/缺省 → ok:false
    #[test]
    fn t153b_action_invalid() {
        let k = fx_kernel();
        let r = doc_supplement_core(&k, &serde_json::json!({
            "action": "bogus", "child": "a.md", "parent": "b.md"}));
        assert_eq!(r["ok"], serde_json::json!(false));
        assert_eq!(r["error"], serde_json::json!("action 须为 register/unregister"));
        let r2 = doc_supplement_core(&k, &serde_json::json!({"child": "a.md", "parent": "b.md"}));
        assert_eq!(r2["ok"], serde_json::json!(false), "action 缺省同非法");
    }

    /// 2. register child/parent 空 → ok:false；合法 → ok:true + audit 新增一行（details 含 parent）
    #[test]
    fn t153b_register_empty_then_success_with_audit() {
        let _g = lock();
        let m = fx();
        let k = fx_kernel();
        let r = doc_supplement_core(&k, &serde_json::json!({
            "action": "register", "child": "", "parent": "p.md"}));
        assert_eq!(r["ok"], serde_json::json!(false));
        assert_eq!(r["error"], serde_json::json!("child/parent 不能为空"));
        let r = doc_supplement_core(&k, &serde_json::json!({
            "action": "register", "child": "c.md", "parent": "  "}));
        assert_eq!(r["error"], serde_json::json!("child/parent 不能为空"), "空白 parent 同空");
        add_chunk(&k, "2026-01-10-parent.md", "default");
        add_chunk(&k, "2026-02-15-child.md", "default");
        let r = doc_supplement_core(&k, &serde_json::json!({
            "action": "register", "child": "2026-02-15-child.md", "parent": "2026-01-10-parent.md"}));
        assert_eq!(r["ok"], serde_json::json!(true));
        assert_eq!(r["already"], serde_json::json!(false));
        assert_eq!(audit_count(&m, "register"), 1);
        let (tid, details): (String, String) = m.query_row(
            "SELECT target_id, details FROM audit_log WHERE user='docsupplement' AND action='register'",
            [], |x| Ok((x.get(0)?, x.get(1)?))).unwrap();
        assert_eq!(tid, "2026-02-15-child.md");
        let d: serde_json::Value = serde_json::from_str(&details).unwrap();
        assert_eq!(d["parent"], serde_json::json!("2026-01-10-parent.md"));
        assert_eq!(d["by"], serde_json::json!("api"), "by 缺省 api");
        // 重复 register → 幂等 already:true
        let r2 = doc_supplement_core(&k, &serde_json::json!({
            "action": "register", "child": "2026-02-15-child.md", "parent": "2026-01-10-parent.md"}));
        assert_eq!(r2["already"], serde_json::json!(true));
    }

    /// 3. register Err 传播（child 不存在）→ ok:false 含"不存在"
    #[test]
    fn t153b_register_err_propagates() {
        let k = fx_kernel();
        add_chunk(&k, "2026-01-10-parent.md", "default");
        let r = doc_supplement_core(&k, &serde_json::json!({
            "action": "register", "child": "2026-02-15-ghost.md", "parent": "2026-01-10-parent.md"}));
        assert_eq!(r["ok"], serde_json::json!(false));
        assert!(r["error"].as_str().unwrap().contains("不存在"), "实际错误：{}", r["error"]);
    }

    /// 4. unregister：child 空 → 同款错误；成功 removed:n；重复 removed:0（不再审计）
    #[test]
    fn t153b_unregister_success() {
        let _g = lock();
        let m = fx();
        let k = fx_kernel();
        let r = doc_supplement_core(&k, &serde_json::json!({"action": "unregister", "child": ""}));
        assert_eq!(r["ok"], serde_json::json!(false));
        assert_eq!(r["error"], serde_json::json!("child/parent 不能为空"));
        add_chunk(&k, "2026-01-10-parent.md", "default");
        add_chunk(&k, "2026-02-15-child.md", "default");
        doc_supplement_core(&k, &serde_json::json!({
            "action": "register", "child": "2026-02-15-child.md", "parent": "2026-01-10-parent.md"}));
        let r = doc_supplement_core(&k, &serde_json::json!({
            "action": "unregister", "child": "2026-02-15-child.md"}));
        assert_eq!(r["ok"], serde_json::json!(true));
        assert_eq!(r["removed"], serde_json::json!(1));
        assert_eq!(audit_count(&m, "unregister"), 1);
        assert!(crate::docsupp::parent_of(&k, "2026-02-15-child.md").is_none());
        let r2 = doc_supplement_core(&k, &serde_json::json!({
            "action": "unregister", "child": "2026-02-15-child.md"}));
        assert_eq!(r2["removed"], serde_json::json!(0), "重复解除为 0");
        assert_eq!(audit_count(&m, "unregister"), 1, "无状态变化不再审计");
    }

    /// 5. maybe_register_parent：None → 空对象（无操作形状钉死）；合法 → true；
    /// 不存在 parent → false + parent_error；建表失败（只读）→ false
    #[test]
    fn t153b_maybe_register_parent_shapes() {
        let k = fx_kernel();
        assert_eq!(maybe_register_parent(&k, "2026-02-15-new.md", None),
            serde_json::json!({}), "无 parent=无操作，响应零字段");
        assert_eq!(maybe_register_parent(&k, "2026-02-15-new.md", Some("   ")),
            serde_json::json!({}), "空白 parent 同无操作");
        add_chunk(&k, "2026-01-10-parent.md", "default");
        add_chunk(&k, "2026-02-15-child.md", "default");
        assert_eq!(maybe_register_parent(&k, "2026-02-15-child.md", Some("2026-01-10-parent.md")),
            serde_json::json!({"parent_registered": true}));
        let (p, _) = crate::docsupp::parent_of(&k, "2026-02-15-child.md").unwrap();
        assert_eq!(p, "2026-01-10-parent.md");
        // by 固定 add_document（设计）
        let by: String = k.query_row(
            "SELECT created_by FROM doc_supplements WHERE child_file='2026-02-15-child.md'",
            [], |x| x.get(0)).unwrap();
        assert_eq!(by, "add_document");
        // parent 不存在 → false + parent_error
        add_chunk(&k, "2026-02-16-other.md", "default");
        let r = maybe_register_parent(&k, "2026-02-16-other.md", Some("2026-02-15-ghost.md"));
        assert_eq!(r["parent_registered"], serde_json::json!(false));
        assert!(r["parent_error"].as_str().unwrap().contains("不存在"));
        // ensure_table 失败（query_only 只读）→ false + parent_error
        k.execute_batch("PRAGMA query_only=ON;").unwrap();
        let r2 = maybe_register_parent(&k, "2026-02-16-other.md", Some("2026-01-10-parent.md"));
        assert_eq!(r2["parent_registered"], serde_json::json!(false));
        assert!(r2["parent_error"].is_string());
    }

    /// 6. audit 表缺失（ST_HOME 下无 memory.db）→ register 仍 ok:true（audit 静默自建不阻断）
    #[test]
    fn t153b_register_ok_when_memory_db_missing() {
        let _g = lock();
        let dir = std::env::temp_dir().join(format!("st_t153b_{}", &crate::uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        let k = fx_kernel();
        add_chunk(&k, "2026-01-10-parent.md", "default");
        add_chunk(&k, "2026-02-15-child.md", "default");
        let r = doc_supplement_core(&k, &serde_json::json!({
            "action": "register", "child": "2026-02-15-child.md", "parent": "2026-01-10-parent.md"}));
        assert_eq!(r["ok"], serde_json::json!(true), "audit 缺表不阻断主流程");
        // audit 侧自建 memory.db + audit_log（CREATE IF NOT EXISTS 路径）后成功落行
        let m = Connection::open(dir.join("memory.db")).unwrap();
        let n: i64 = m.query_row("SELECT COUNT(*) FROM audit_log WHERE user='docsupplement'",
            [], |x| x.get(0)).unwrap();
        assert_eq!(n, 1, "audit 静默自建表后应落一行");
    }

    /// 补充：audit 完全不可写（memory.db 被目录占位）→ register 仍 ok:true 仅 warn；
    /// kernel 侧建表失败（只读）→ register/unregister 均 ok:false
    #[test]
    fn t153b_audit_unwritable_and_ensure_table_fail() {
        let _g = lock();
        let dir = std::env::temp_dir().join(format!("st_t153b_{}", &crate::uuid_v4()[..8]));
        std::fs::create_dir_all(dir.join("memory.db")).unwrap(); // 目录占位 → open 失败
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        let k = fx_kernel();
        add_chunk(&k, "2026-01-10-parent.md", "default");
        add_chunk(&k, "2026-02-15-child.md", "default");
        let r = doc_supplement_core(&k, &serde_json::json!({
            "action": "register", "child": "2026-02-15-child.md", "parent": "2026-01-10-parent.md"}));
        assert_eq!(r["ok"], serde_json::json!(true), "audit 写失败仅 warn 不阻断");
        // ensure_table 失败分支：无 doc_supplements 表的只读库 → CREATE 真要写才失败
        //（表已存在时 IF NOT EXISTS 是零写 no-op，query_only 拦不住——须真空表触发）
        let k2 = Connection::open_in_memory().unwrap();
        k2.execute_batch(
            "CREATE TABLE chunks(file TEXT, space_id TEXT NOT NULL DEFAULT 'default', date TEXT);
             PRAGMA query_only=ON;").unwrap();
        let r2 = doc_supplement_core(&k2, &serde_json::json!({
            "action": "register", "child": "2026-02-15-child.md", "parent": "2026-01-10-parent.md"}));
        assert_eq!(r2["ok"], serde_json::json!(false));
        assert!(r2["error"].as_str().unwrap().contains("建表"), "实际错误：{}", r2["error"]);
        let r3 = doc_supplement_core(&k2, &serde_json::json!({
            "action": "unregister", "child": "2026-02-15-child.md"}));
        assert_eq!(r3["ok"], serde_json::json!(false), "unregister 建表失败同款 ok:false");
    }

    /// G-16（ 修复票）：非 lib child 经 API 面 register → ok:false + 中文判型文案
    /// 原样传播（docsupp:register Err → {"ok":false,"error":e} 形状不变）；
    /// 带 type 列夹具（生产 schema 同款）构造 session 语料 child。
    /// （lock+fx 自足环境：判型闸若失效，本测应以断言失败呈现而非误触 audit 数据根护栏）
    #[test]
    fn t153b_g16_register_non_lib_err_propagates() {
        let _g = lock();
        let _m = fx();
        let k = Connection::open_in_memory().unwrap();
        k.execute_batch(
            "CREATE TABLE chunks(file TEXT, type TEXT, space_id TEXT NOT NULL DEFAULT 'default', date TEXT);")
            .unwrap();
        crate::docsupp::ensure_table(&k).unwrap();
        k.execute("INSERT INTO chunks(file, type, space_id) VALUES('2026-01-10-parent.md','lib','default')", []).unwrap();
        k.execute("INSERT INTO chunks(file, type, space_id) VALUES('2026-02-15-session-child.md','session','default')", []).unwrap();
        let r = doc_supplement_core(&k, &serde_json::json!({
            "action": "register", "child": "2026-02-15-session-child.md",
            "parent": "2026-01-10-parent.md"}));
        assert_eq!(r["ok"], serde_json::json!(false));
        let e = r["error"].as_str().unwrap();
        assert!(e.contains("仅知识库卷（type=lib）支持增补登记"), "API 面文案：{e}");
        assert!(e.contains("add_document kb:true"), "API 面须指路 kb 定稿：{e}");
    }
}

// ═══ T155：lib 知识库文档全量覆写写通道（nmem 手写体验）═══
// core 可测嵌入注入（FnOnce 假向量，生产传真件）；ST_HOME 钉定模式照 t153b（fx+lock）
// audit 走 data_file("memory.db") 真文件、原文覆写走 corpus_inbox_dir（ST_HOME 兄弟目录）。
#[cfg(test)]
mod t155_write_document_tests {
    use super::*;

    /// 钉 ST_HOME 临时目录 + memory.db 五列 audit_log（调用方先持 lock 全程锁）+ 返回 dir
    fn fx() -> (std::sync::MutexGuard<'static, ()>, std::path::PathBuf) {
        let lock = crate::rules_api::ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_t155w_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        let m = Connection::open(dir.join("memory.db")).unwrap();
        m.execute_batch(
            "CREATE TABLE audit_log(ts TEXT, user TEXT, action TEXT, target_id TEXT, details TEXT);").unwrap();
        (lock, dir)
    }
    /// kernel 侧最小夹具：chunks 生产全列集（occurred 双列含）——core 的 DELETE+INSERT 逐列对齐
    /// 补 space_id 列（conn.rs v4→v5 迁移同款缺省 default）——
    /// add_document/write_document INSERT 已显式带 space_id（空间透传/覆写保空间）
    fn fx_kernel() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE chunks(
               id INTEGER PRIMARY KEY, file TEXT, section TEXT, type TEXT, date TEXT,
               text TEXT, vector BLOB, vector_i8 BLOB, origin TEXT NOT NULL DEFAULT 'python',
               alias_tokens TEXT NOT NULL DEFAULT '',
               occurred_start TEXT, occurred_end TEXT,
               space_id TEXT NOT NULL DEFAULT 'default');").unwrap();
        c
    }
    /// inbox 原文夹具：写 corpus/inbox/<file>（ST_HOME 兄弟目录，corpus_inbox_dir 同口径）
    fn write_inbox(dir: &std::path::Path, file: &str, text: &str) {
        let inbox = dir.parent().unwrap().join("corpus/inbox");
        std::fs::create_dir_all(&inbox).unwrap();
        std::fs::write(inbox.join(file), text).unwrap();
    }
    fn read_inbox(dir: &std::path::Path, file: &str) -> String {
        std::fs::read_to_string(dir.parent().unwrap().join("corpus/inbox").join(file)).unwrap()
    }
    /// 假嵌入（注入）：每文本一条 4 维常向量
    fn fake_embed(texts: &[String]) -> Vec<Vec<f32>> {
        vec![vec![0.25f32, 0.5, 0.75, 1.0]; texts.len()]
    }
    fn chunk_rows(c: &Connection, file: &str) -> i64 {
        c.query_row("SELECT COUNT(*) FROM chunks WHERE file=?", [file], |r| r.get(0)).unwrap()
    }

    /// 1. 校验面：file 空 / content 空 / 文档不存在 / 非 lib 文档 → ok:false 中文错误
    #[test]
    fn t155_write_document_validation_errors() {
        let (_g, _dir) = fx();
        let k = fx_kernel();
        let r = write_document_core(&k, "  ", "正文", fake_embed);
        assert_eq!(r["ok"], serde_json::json!(false));
        assert_eq!(r["error"], serde_json::json!("file 必填"));
        // 文档不存在（chunks 无行）——R3-⑥ 后文案带指引，改包含断言
        let r = write_document_core(&k, "ghost.md", "正文", fake_embed);
        assert_eq!(r["ok"], serde_json::json!(false));
        assert!(r["error"].as_str().unwrap_or("").contains("文档不存在"), "{}", r["error"]);
        // 非 lib 文档（会话语料）拒绝覆写
        k.execute("INSERT INTO chunks(file,section,type,date,text) VALUES('2026-10-01-session-x.md','s','session','2026-10-01','会话原文')", []).unwrap();
        let r = write_document_core(&k, "2026-10-01-session-x.md", "新正文", fake_embed);
        assert_eq!(r["ok"], serde_json::json!(false));
        let e = r["error"].as_str().unwrap();
        assert!(e.contains("仅知识库文档（type=lib）支持覆写"), "实际错误：{e}");
        assert!(e.contains("会话语料不可改"), "实际错误：{e}");
        assert_eq!(chunk_rows(&k, "2026-10-01-session-x.md"), 1, "拒绝路径不动既有块");
        // 合法 lib 文档 + content 空 → 拒
        k.execute("INSERT INTO chunks(file,section,type,date,text) VALUES('lib-ok.md','s','lib','2026-10-01','旧正文')", []).unwrap();
        let r = write_document_core(&k, "lib-ok.md", "   ", fake_embed);
        assert_eq!(r["ok"], serde_json::json!(false));
        assert_eq!(r["error"], serde_json::json!("content 必填"));
        assert_eq!(chunk_rows(&k, "lib-ok.md"), 1, "拒绝路径不动既有块");
    }

    /// 2. 合法 lib 文档覆写：ok:true、chunks 重灌无重复、向量非空、type=lib、date 保留
    #[test]
    fn t155_write_document_lib_overwrite_rechunk() {
        let (_g, dir) = fx();
        let k = fx_kernel();
        for i in 0..3 {
            k.execute("INSERT INTO chunks(file,section,type,date,text) VALUES('2026-10-01-lib-vol.md',?1,'lib','2026-10-01',?2)",
                rusqlite::params![format!("old{i}"), format!("旧正文第{i}块")]).unwrap();
        }
        write_inbox(&dir, "2026-10-01-lib-vol.md",
            "---\nsource: nmem-library\ntype: lib\ndate: 2026-10-01\ntitle: 团队知识库第一卷\n---\n\n旧正文");
        let new_body = "# 新章节\n\n新版知识库正文：覆写后应重切重嵌。";
        let r = write_document_core(&k, "2026-10-01-lib-vol.md", new_body, fake_embed);
        assert_eq!(r["ok"], serde_json::json!(true), "{r}");
        let n = r["chunks"].as_i64().unwrap();
        assert!(n >= 1, "至少 1 块: {r}");
        assert!(r["updated_at"].as_str().is_some_and(|s| !s.is_empty()), "响应带 updated_at: {r}");
        assert_eq!(r["file"], serde_json::json!("2026-10-01-lib-vol.md"));
        // 旧块清除（无重复）：行数 == 新块数，正文无旧文本，type 全 lib，date 保留
        assert_eq!(chunk_rows(&k, "2026-10-01-lib-vol.md"), n, "旧 chunks 清除后恰 n 行");
        let (old_left, non_lib, dates): (i64, i64, i64) = k.query_row(
            "SELECT SUM(CASE WHEN text LIKE '%旧正文%' THEN 1 ELSE 0 END),
                    SUM(CASE WHEN type!='lib' THEN 1 ELSE 0 END),
                    SUM(CASE WHEN date!='2026-10-01' THEN 1 ELSE 0 END)
             FROM chunks WHERE file='2026-10-01-lib-vol.md'", [],
            |x| Ok((x.get(0)?, x.get(1)?, x.get(2)?))).unwrap();
        assert_eq!((old_left, non_lib, dates), (0, 0, 0), "无旧文本残留/全 lib/date 保留");
        let has_vec: i64 = k.query_row(
            "SELECT COUNT(*) FROM chunks WHERE file='2026-10-01-lib-vol.md' AND vector IS NOT NULL AND length(vector)>0",
            [], |x| x.get(0)).unwrap();
        assert_eq!(has_vec, n, "假向量逐块写入（向量非空）");
        let new_hit: i64 = k.query_row(
            "SELECT COUNT(*) FROM chunks WHERE file='2026-10-01-lib-vol.md' AND text LIKE '%新版知识库正文%'",
            [], |x| x.get(0)).unwrap();
        assert!(new_hit >= 1, "新正文入块");
        // origin=desktop（本通道写入标记）
        let orig: String = k.query_row(
            "SELECT origin FROM chunks WHERE file='2026-10-01-lib-vol.md' LIMIT 1", [], |x| x.get(0)).unwrap();
        assert_eq!(orig, "desktop");
    }

    /// 3. 覆写后 inbox 原文：含新正文 + updated_at；frontmatter 其余键保留（title/type/date）
    #[test]
    fn t155_write_document_inbox_frontmatter_preserved() {
        let (_g, dir) = fx();
        let k = fx_kernel();
        k.execute("INSERT INTO chunks(file,section,type,date,text) VALUES('2026-09-08-lib-team.md','s','lib','2026-09-08','旧')", []).unwrap();
        write_inbox(&dir, "2026-09-08-lib-team.md",
            "---\nsource: nmem-library\ntype: lib\ndate: 2026-09-08\ntitle: 团队模块规范卷\nupdated_at: 2026-10-01T00:00:00+00:00\n---\n\n旧正文");
        let r = write_document_core(&k, "2026-09-08-lib-team.md", "全新正文内容", fake_embed);
        assert_eq!(r["ok"], serde_json::json!(true), "{r}");
        let on_disk = read_inbox(&dir, "2026-09-08-lib-team.md");
        assert!(on_disk.contains("全新正文内容"), "inbox 原文含新正文: {on_disk}");
        assert!(on_disk.contains("title: 团队模块规范卷"), "frontmatter 原键保留: {on_disk}");
        assert!(on_disk.contains("type: lib"), "type 保留: {on_disk}");
        assert!(on_disk.contains("date: 2026-09-08"), "date 保留: {on_disk}");
        let updated_at = r["updated_at"].as_str().unwrap();
        assert!(on_disk.contains(&format!("updated_at: {updated_at}")),
            "updated_at 更新为响应值: {on_disk}");
        assert!(!on_disk.contains("updated_at: 2026-10-01T00:00:00+00:00"), "旧 updated_at 不残留");
        assert_eq!(on_disk.matches("updated_at:").count(), 1, "updated_at 恰一处");
    }

    /// 4. 无 frontmatter（原文缺失）→ 生成一块：title=文件名去扩展、type: lib、updated_at
    #[test]
    fn t155_write_document_generates_frontmatter_when_missing() {
        let (_g, dir) = fx();
        let k = fx_kernel();
        k.execute("INSERT INTO chunks(file,section,type,date,text) VALUES('2026-08-08-lib-ghost.md','s','lib','2026-08-08','块在文件亡')", []).unwrap();
        let r = write_document_core(&k, "2026-08-08-lib-ghost.md", "生成式 frontmatter 正文", fake_embed);
        assert_eq!(r["ok"], serde_json::json!(true), "{r}");
        let on_disk = read_inbox(&dir, "2026-08-08-lib-ghost.md");
        assert!(on_disk.starts_with("---\n"), "生成 frontmatter 首块: {on_disk}");
        assert!(on_disk.contains("title: 2026-08-08-lib-ghost"), "title 取文件名去扩展: {on_disk}");
        assert!(on_disk.contains("type: lib"), "type: lib: {on_disk}");
        assert!(on_disk.contains("updated_at: "), "含 updated_at: {on_disk}");
        assert!(on_disk.contains("生成式 frontmatter 正文"), "正文在位: {on_disk}");
    }

    /// 5. audit 行写入：user='docwrite' action='write_document' target_id=file details 含 chunks
    #[test]
    fn t155_write_document_audit_row() {
        let (_g, dir) = fx();
        let k = fx_kernel();
        k.execute("INSERT INTO chunks(file,section,type,date,text) VALUES('2026-07-07-lib-a.md','s','lib','2026-07-07','旧')", []).unwrap();
        let r = write_document_core(&k, "2026-07-07-lib-a.md", "审计正文", fake_embed);
        assert_eq!(r["ok"], serde_json::json!(true), "{r}");
        let m = Connection::open(dir.join("memory.db")).unwrap();
        let (user, action, tid, details): (String, String, String, String) = m.query_row(
            "SELECT user,action,target_id,details FROM audit_log WHERE action='write_document'",
            [], |x| Ok((x.get(0)?, x.get(1)?, x.get(2)?, x.get(3)?))).unwrap();
        assert_eq!((user.as_str(), action.as_str(), tid.as_str()),
            ("docwrite", "write_document", "2026-07-07-lib-a.md"));
        let d: serde_json::Value = serde_json::from_str(&details).unwrap();
        assert_eq!(d["chunks"], r["chunks"], "details 记块数: {d}");
    }
}

// ═══ T156：add_document kb 手写知识库模式（core+thin 两层，t153b/t155 夹具）═══
// core 自 add_document_api 迁出（&Connection + 嵌入注入接缝，write_document_core 同款）；
// ST_HOME 钉定照 t155：audit 走 data_file("memory.db") 真文件、inbox 原文走
// corpus_inbox_dir（ST_HOME 兄弟目录）；kernel 侧传内存库（不落盘不污染）。
#[cfg(test)]
mod t156_add_document_kb_tests {
    use super::*;

    /// 钉 ST_HOME 临时目录 + memory.db 五列 audit_log（调用方先持 lock 全程锁）+ 返回 dir
    fn fx() -> (std::sync::MutexGuard<'static, ()>, std::path::PathBuf) {
        let lock = crate::rules_api::ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_t156_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        let m = Connection::open(dir.join("memory.db")).unwrap();
        m.execute_batch(
            "CREATE TABLE audit_log(ts TEXT, user TEXT, action TEXT, target_id TEXT, details TEXT);").unwrap();
        (lock, dir)
    }
    /// kernel 侧最小夹具：chunks 生产全列集（t155 同款）——core 的 DELETE+INSERT 逐列对齐
    fn fx_kernel() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE chunks(
               id INTEGER PRIMARY KEY, file TEXT, section TEXT, type TEXT, date TEXT,
               text TEXT, vector BLOB, vector_i8 BLOB, origin TEXT NOT NULL DEFAULT 'python',
               alias_tokens TEXT NOT NULL DEFAULT '',
               occurred_start TEXT, occurred_end TEXT,
               space_id TEXT NOT NULL DEFAULT 'default');").unwrap();
        c
    }
    /// 假嵌入（注入）：每文本一条 4 维常向量
    fn fake_embed(texts: &[String]) -> Vec<Vec<f32>> {
        vec![vec![0.25f32, 0.5, 0.75, 1.0]; texts.len()]
    }
    fn chunk_rows(c: &Connection, file: &str) -> i64 {
        c.query_row("SELECT COUNT(*) FROM chunks WHERE file=?", [file], |r| r.get(0)).unwrap()
    }
    fn today() -> String { chrono::Local::now().format("%Y-%m-%d").to_string() }
    fn inbox_of(dir: &std::path::Path, file: &str) -> std::path::PathBuf {
        dir.parent().unwrap().join("corpus/inbox").join(file)
    }

    /// 1. kb=true 新建：文件名无 sha8（-lib-manual- 形态、dtype 强制 lib）、
    /// chunks type='lib'、mode=created；title 空白/路径分隔符→连字符
    #[test]
    fn t156_kb_create_stable_filename() {
        let (_g, dir) = fx();
        let k = fx_kernel();
        let (r, is500) = add_document_core(&k, "内核API 接入/手册",
            "第一版正文：模块对接要点与字段口径。", "note", true, None, "default", None, fake_embed);
        assert!(!is500, "新建成功非 500: {r}");
        assert_eq!(r["ok"], serde_json::json!(true), "{r}");
        assert_eq!(r["mode"], serde_json::json!("created"));
        let file = r["file"].as_str().unwrap().to_string();
        assert_eq!(file, format!("{}-lib-manual-内核API-接入-手册.md", today()),
            "稳定文件名（无 sha8、title 安全化）: {file}");
        let n = r["chunks"].as_i64().unwrap();
        assert!(n >= 1, "至少 1 块: {r}");
        assert_eq!(chunk_rows(&k, &file), n);
        let non_lib: i64 = k.query_row(
            "SELECT COUNT(*) FROM chunks WHERE file=? AND type!='lib'", [&file], |x| x.get(0)).unwrap();
        assert_eq!(non_lib, 0, "dtype=note 被 kb 强制为 lib");
        // inbox 原文落真 corpus/inbox（ST_HOME 兄弟目录），frontmatter type: lib
        let on_disk = std::fs::read_to_string(inbox_of(&dir, &file)).unwrap();
        assert!(on_disk.contains("type: lib"), "frontmatter type:lib: {on_disk}");
        assert!(on_disk.contains("# 内核API 接入/手册"), "标题原文进 md: {on_disk}");
    }

    /// 2. kb=true 同名再提交（内容不同）→ mode=updated、无平行新文件、旧块清除
    #[test]
    fn t156_kb_resubmit_overwrites_same_file() {
        let (_g, dir) = fx();
        let k = fx_kernel();
        let (r1, _) = add_document_core(&k, "评审手册", "旧版正文 AAAA 第一段。", "design", true, None, "default", None, fake_embed);
        assert_eq!(r1["mode"], serde_json::json!("created"));
        let file1 = r1["file"].as_str().unwrap().to_string();
        let (r2, is500) = add_document_core(&k, "评审手册",
            "新版正文 BBBB 完全重写的内容，应当替换旧块。", "design", true, None, "default", None, fake_embed);
        assert!(!is500, "{r2}");
        assert_eq!(r2["ok"], serde_json::json!(true), "{r2}");
        assert_eq!(r2["mode"], serde_json::json!("updated"), "同名再提交走覆写: {r2}");
        assert_eq!(r2["file"].as_str().unwrap(), file1, "不换文件");
        assert!(r2["updated_at"].as_str().is_some(), "write_document 响应字段在位: {r2}");
        // 无平行新文件：全库只此一份文件
        let files: i64 = k.query_row("SELECT COUNT(DISTINCT file) FROM chunks", [], |x| x.get(0)).unwrap();
        assert_eq!(files, 1, "无第二个文件");
        // 旧块清除：行数=新块数（不翻倍）、旧正文无残留、新正文在位
        let n2 = r2["chunks"].as_i64().unwrap();
        assert_eq!(chunk_rows(&k, &file1), n2, "行数不翻倍");
        let (old_left, new_hit): (i64, i64) = k.query_row(
            "SELECT SUM(CASE WHEN text LIKE '%AAAA%' THEN 1 ELSE 0 END),
                    SUM(CASE WHEN text LIKE '%BBBB%' THEN 1 ELSE 0 END)
             FROM chunks WHERE file=?", [&file1], |x| Ok((x.get(0)?, x.get(1)?))).unwrap();
        assert_eq!(old_left, 0, "旧块清除");
        assert!(new_hit >= 1, "新正文入块");
        // 覆写管道真跑通：docwrite 审计行落 memory.db
        let m = Connection::open(dir.join("memory.db")).unwrap();
        let audit_n: i64 = m.query_row(
            "SELECT COUNT(*) FROM audit_log WHERE user='docwrite' AND action='write_document' AND target_id=?",
            [&file1], |x| x.get(0)).unwrap();
        assert_eq!(audit_n, 1);
        // inbox 原文被覆写：含新正文、不含旧正文
        let on_disk = std::fs::read_to_string(inbox_of(&dir, &file1)).unwrap();
        assert!(on_disk.contains("BBBB"), "inbox 含新正文: {on_disk}");
        assert!(!on_disk.contains("AAAA"), "inbox 旧正文清除: {on_disk}");
    }

    /// 3. kb=true title 空 → ok:false（200 类校验错，非 500）、不落任何文件/块
    #[test]
    fn t156_kb_empty_title_rejected() {
        let (_g, _dir) = fx();
        let k = fx_kernel();
        let (r, is500) = add_document_core(&k, "   ", "正文内容", "note", true, None, "default", None, fake_embed);
        assert!(!is500);
        assert_eq!(r["ok"], serde_json::json!(false));
        assert!(r["error"].as_str().unwrap().contains("title"), "实际错误：{}", r["error"]);
        let n: i64 = k.query_row("SELECT COUNT(*) FROM chunks", [], |x| x.get(0)).unwrap();
        assert_eq!(n, 0, "拒绝路径零写入");
    }

    /// 4. kb 缺省：文件名仍带 sha8（回归锚）、type 非 lib、无 mode 字段
    #[test]
    fn t156_default_path_unchanged() {
        let (_g, _dir) = fx();
        let k = fx_kernel();
        let (r, is500) = add_document_core(&k, "设计文档", "常规正文内容。", "design", false, None, "default", None, fake_embed);
        assert!(!is500);
        assert_eq!(r["ok"], serde_json::json!(true), "{r}");
        assert!(r.get("mode").is_none(), "非 kb 无 mode 字段: {r}");
        use sha2::{Digest, Sha256};
        let sha8 = &format!("{:x}", Sha256::digest("常规正文内容。".as_bytes()))[..8];
        let expect = format!("{}-manual-design-设计文档-{sha8}.md", today());
        assert_eq!(r["file"].as_str().unwrap(), expect, "sha8 后缀口径不变");
        let file = r["file"].as_str().unwrap().to_string();
        let wrong_type: i64 = k.query_row(
            "SELECT COUNT(*) FROM chunks WHERE file=? AND type!='design'", [&file], |x| x.get(0)).unwrap();
        assert_eq!(wrong_type, 0, "type 保持传入 dtype（非 lib）");
    }

    /// 5. kb=true 新建后 write_document 可覆写（lib 语义贯通）
    #[test]
    fn t156_kb_doc_writable_by_write_document() {
        let (_g, _dir) = fx();
        let k = fx_kernel();
        let (r, _) = add_document_core(&k, "知识库卷一", "初版正文。", "note", true, None, "default", None, fake_embed);
        assert_eq!(r["mode"], serde_json::json!("created"));
        let file = r["file"].as_str().unwrap().to_string();
        let w = write_document_core(&k, &file, "覆写后的新版正文。", fake_embed);
        assert_eq!(w["ok"], serde_json::json!(true), "{w}");
        let hit: i64 = k.query_row(
            "SELECT COUNT(*) FROM chunks WHERE file=? AND text LIKE '%覆写后的新版正文%'",
            [&file], |x| x.get(0)).unwrap();
        assert!(hit >= 1, "覆写正文入块");
        let non_lib: i64 = k.query_row(
            "SELECT COUNT(*) FROM chunks WHERE file=? AND type!='lib'", [&file], |x| x.get(0)).unwrap();
        assert_eq!(non_lib, 0, "覆写后仍全 lib");
    }

    /// 6. 文件名安全化细则：空白/路径分隔符（正反斜杠）→连字符、截 60 字符
    #[test]
    fn t156_kb_filename_sanitize_rules() {
        let (_g, _dir) = fx();
        let k = fx_kernel();
        let long: String = "字".repeat(100);
        let (r, _) = add_document_core(&k, &long, "长标题正文。", "note", true, None, "default", None, fake_embed);
        let file = r["file"].as_str().unwrap().to_string();
        let expect: String = "字".repeat(60);
        assert_eq!(file, format!("{}-lib-manual-{expect}.md", today()), "截 60 字符: {file}");
        let (r2, _) = add_document_core(&k, "a b\\c/d", "混合分隔符正文。", "note", true, None, "default", None, fake_embed);
        assert_eq!(r2["file"].as_str().unwrap(), format!("{}-lib-manual-a-b-c-d.md", today()),
            "空白与正反斜杠→连字符");
    }
}

// ═══ 审计修复单测 ═══
// 覆盖：kb 跨天模糊匹配覆写（LIKE 通配符转义）/ wiki_read found+hint 可区分 /
// write_document 未命中指引 / 模型未安装文案统一 / memories_list 真值注入。
// 夹具纪律同 t156：ST_HOME_TEST_LOCK 全程锁 + ST_HOME 钉临时目录。
#[cfg(test)]
mod r3_audit_fix_tests {
    use super::*;

    fn fx() -> (std::sync::MutexGuard<'static, ()>, std::path::PathBuf) {
        let lock = crate::rules_api::ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_r3_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        (lock, dir)
    }
    /// kernel 侧最小夹具：chunks 生产全列集（t155/t156 同款）
    fn fx_kernel() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE chunks(
               id INTEGER PRIMARY KEY, file TEXT, section TEXT, type TEXT, date TEXT,
               text TEXT, vector BLOB, vector_i8 BLOB, origin TEXT NOT NULL DEFAULT 'python',
               alias_tokens TEXT NOT NULL DEFAULT '',
               occurred_start TEXT, occurred_end TEXT,
               space_id TEXT NOT NULL DEFAULT 'default');").unwrap();
        c
    }
    fn fake_embed(texts: &[String]) -> Vec<Vec<f32>> {
        vec![vec![0.25f32, 0.5, 0.75, 1.0]; texts.len()]
    }
    fn today() -> String { chrono::Local::now().format("%Y-%m-%d").to_string() }

    // ── R3-② kb 跨天平行文件：模糊匹配覆写 ──

    /// 跨天同题：旧日期前缀的 kb 文档须被命中覆写，不得新建当天前缀平行文件
    #[test]
    fn r3_kb_cross_day_same_title_overwrites_prior_file() {
        let (_g, _dir) = fx();
        let k = fx_kernel();
        // 预置「昨天」的 kb 文档（旧日期前缀 + lib 类型）
        k.execute("INSERT INTO chunks(file,section,type,date,text) \
            VALUES('2020-01-01-lib-manual-跨天手册.md','s','lib','2020-01-01','旧正文残留')", []).unwrap();
        let (r, is500) = add_document_core(&k, "跨天手册",
            "跨天提交的新版正文，应当覆写昨天那份。", "note", true, None, "default", None, fake_embed);
        assert!(!is500, "{r}");
        assert_eq!(r["ok"], serde_json::json!(true), "{r}");
        assert_eq!(r["mode"], serde_json::json!("updated"),
            "剥日期前缀比对须命中旧文件走覆写（不依赖当天日期精确相等）: {r}");
        assert_eq!(r["file"].as_str().unwrap(), "2020-01-01-lib-manual-跨天手册.md",
            "覆写旧日期文件: {r}");
        let files: i64 = k.query_row("SELECT COUNT(DISTINCT file) FROM chunks", [], |x| x.get(0)).unwrap();
        assert_eq!(files, 1, "无平行新文件");
        let today_file = format!("{}-lib-manual-跨天手册.md", today());
        let today_rows: i64 = k.query_row("SELECT COUNT(*) FROM chunks WHERE file=?",
            [&today_file], |x| x.get(0)).unwrap();
        assert_eq!(today_rows, 0, "当天前缀新文件不得出现: {today_file}");
        let old_left: i64 = k.query_row(
            "SELECT COUNT(*) FROM chunks WHERE text LIKE '%旧正文残留%'", [], |x| x.get(0)).unwrap();
        assert_eq!(old_left, 0, "旧块清除");
    }

    /// LIKE 通配符转义：title 含 %/_ 时不得把通配符当字面误配邻近文件名；
    /// 确切后缀（含 % 字面）仍可正常命中覆写。
    #[test]
    fn r3_kb_like_wildcard_escaped_not_mispaired() {
        let (_g, _dir) = fx();
        let k = fx_kernel();
        // 若 % 未转义，模式 '%-lib-manual-100%完成.md' 会误配这个文件（% 吞掉 X）
        k.execute("INSERT INTO chunks(file,section,type,date,text) \
            VALUES('2020-01-01-lib-manual-100X完成.md','s','lib','2020-01-01','邻文不该被动')", []).unwrap();
        let (r, _) = add_document_core(&k, "100%完成", "百分比标题正文。", "note", true, None, "default", None, fake_embed);
        assert_eq!(r["mode"], serde_json::json!("created"),
            "% 不得当通配符误配邻近文件: {r}");
        assert_ne!(r["file"].as_str().unwrap(), "2020-01-01-lib-manual-100X完成.md");
        // 确切后缀（% 作字面字符）仍命中覆写
        k.execute("INSERT INTO chunks(file,section,type,date,text) \
            VALUES('2020-01-02-lib-manual-100%完成.md','s','lib','2020-01-02','旧版百分比')", []).unwrap();
        let (r2, _) = add_document_core(&k, "100%完成", "新版百分比正文。", "note", true, None, "default", None, fake_embed);
        assert_eq!(r2["mode"], serde_json::json!("updated"), "字面 % 精确后缀命中须覆写: {r2}");
        assert_eq!(r2["file"].as_str().unwrap(), "2020-01-02-lib-manual-100%完成.md", "{r2}");
    }

    // ── R3-⑥ write_document 未命中文案补指引 ──

    #[test]
    fn r3_write_document_missing_hint() {
        let (_g, _dir) = fx();
        let k = fx_kernel();
        let r = write_document_core(&k, "ghost.md", "正文内容", fake_embed);
        assert_eq!(r["ok"], serde_json::json!(false), "{r}");
        let e = r["error"].as_str().unwrap_or("");
        assert!(e.contains("文档不存在"), "保留原语义: {e}");
        assert!(e.contains("fs_find"), "补 fs_find 查文件名指引: {e}");
        assert!(e.contains("add_document kb:true"), "补新建后覆写指引: {e}");
    }

    // ── R3-⑤ wiki_read found/hint 可区分 ──
    // wiki_read_api 签名加 headers/uri（身份守卫）、返回体改
    // Response——测试取体改经 to_bytes（r3_model_not_installed 同款）。root 视角
    // （空 HeaderMap）行为不变，本组即兼容锚。
    async fn wiki_read_raw(entity: &str) -> serde_json::Value {
        let r = wiki_read_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            Json(serde_json::json!({"entity": entity}))).await;
        serde_json::from_slice(
            &axum::body::to_bytes(r.into_body(), usize::MAX).await.unwrap()).unwrap()
    }

    #[tokio::test]
    async fn r3_wiki_read_found_and_hint() {
        let (_g, dir) = fx();
        // 未命中：found:false + hint（与空页/直读失败可区分；老消费方读 content 不受影响）
        let v = wiki_read_raw("无此页实体").await;
        assert_eq!(v["found"], serde_json::json!(false), "{v}");
        assert_eq!(v["content"], serde_json::json!(""), "{v}");
        assert!(v["hint"].as_str().unwrap_or("").contains("wiki_list"), "补 wiki_list 指引: {v}");
        // 直接命中 wiki/<entity>.md
        std::fs::create_dir_all(dir.join("wiki")).unwrap();
        std::fs::write(dir.join("wiki/直连页.md"), "# 直连页\n正文").unwrap();
        let v2 = wiki_read_raw("直连页").await;
        assert_eq!(v2["found"], serde_json::json!(true), "{v2}");
        assert!(v2["content"].as_str().unwrap_or("").contains("直连页"), "{v2}");
        // topics 主干匹配命中
        std::fs::create_dir_all(dir.join("wiki/topics")).unwrap();
        std::fs::write(dir.join("wiki/topics/xx-主题页.md"), "主题正文内容").unwrap();
        let v3 = wiki_read_raw("主题页").await;
        assert_eq!(v3["found"], serde_json::json!(true), "{v3}");
        assert!(v3["content"].as_str().unwrap_or("").contains("主题正文"), "{v3}");
        // 路径穿越守卫路径同样可区分（found:false 而非裸空 content）
        let v4 = wiki_read_raw("../etc").await;
        assert_eq!(v4["found"], serde_json::json!(false), "{v4}");
    }

    // ── R3-④ 模型未安装文案统一 ──

    /// ST_HOME 钉临时目录 → gguf 必缺失：走守卫分支即可断言文案（不触模型/库）
    /// graph_search 返回类型 Json→Response（承载 400），本测改经 to_bytes 取体
    /// 补 503 状态码断言（error 体锚不变）
    #[tokio::test]
    async fn r3_model_not_installed_unified_message() {
        let (_g, _dir) = fx();
        let r = graph_search(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            Json(serde_json::json!({"query": "任意"}))).await;
        let st = r.status();
        let v: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(r.into_body(), usize::MAX).await.unwrap()).unwrap();
        assert_eq!(st, axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "模型缺失=服务降级态 503（K 票契约）: {v}");
        assert_eq!(v["error"].as_str().unwrap_or(""),
            crate::MODEL_NOT_INSTALLED, "裸 model_not_installed 须换中文指引: {v}");
        assert_eq!(v["results"], serde_json::json!([]), "results 兼容形状保留: {v}");
    }

    /// 静态检查（ 防回退检查）：此处改面（lib.rs + api_native.rs）不得再出现
    /// 旧 JSON 错误载荷形态（"error": 裸英文代号）。针头运行期拼装防自匹配；
    /// 历史注释里的裸词说明不构成载荷，不误伤。
    #[test]
    fn r3_model_not_installed_literal_eradicated() {
        let src = concat!(
            include_str!("lib.rs"),
            include_str!("api_native.rs"),
            include_str!("http/sessions.rs"),
            include_str!("http/model_test.rs"),
            include_str!("http/wiki_gen.rs"),
        );
        let old_payload = format!("\"error\": \"model_{}\"", "not_installed");
        assert!(!src.contains(&old_payload),
            "lib.rs/api_native.rs 不得残留旧载荷形态（须走 MODEL_NOT_INSTALLED 中文文案）");
    }

    // ── R3-⑦ memories_list 三处假值 ──

    #[tokio::test]
    async fn r3_memories_list_truth_injection() {
        let (_g, dir) = fx();
        // kernel.db 镜像（无 created_at 列——生产口径）
        let k = Connection::open(dir.join("kernel.db")).unwrap();
        k.execute_batch("CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, type TEXT, \
            importance REAL, labels TEXT, status TEXT, content TEXT, space_id TEXT)").unwrap();
        k.execute("INSERT INTO memories VALUES('m1','甲','fact',0.9,'l','active','正文甲','default')", []).unwrap();
        k.execute("INSERT INTO memories VALUES('m2','乙','fact',0.8,'l','active','正文乙','default')", []).unwrap();
        // memory.db 真相源（owner 注入同款）
        let m = Connection::open(dir.join("memory.db")).unwrap();
        m.execute_batch("CREATE TABLE memories(id TEXT PRIMARY KEY, created_at TEXT, \
            owner TEXT, claim_status TEXT)").unwrap();
        m.execute("INSERT INTO memories VALUES('m1','2026-10-01T08:00:00+00:00','alice','verified')", []).unwrap();
        m.execute("INSERT INTO memories VALUES('m2',NULL,NULL,NULL)", []).unwrap();
        let v = memories_list(axum::extract::Query(std::collections::HashMap::new())).await.0;
        let empty: Vec<serde_json::Value> = vec![];
        let arr = v.as_array().unwrap_or(&empty);
        assert_eq!(arr.len(), 2);
        let m1 = arr.iter().find(|r| r["id"] == serde_json::json!("m1")).unwrap();
        assert_eq!(m1["created_at"], serde_json::json!("2026-10-01T08:00:00+00:00"),
            "created_at 须从真相源真读（旧硬编码空串）: {m1}");
        assert_eq!(m1["claim_status"], serde_json::json!("verified"),
            "claim_status 须从 memory.db 直读（旧硬编码 asserted）: {m1}");
        assert_eq!(m1["owner"], serde_json::json!("alice"), "owner 注入范式保持");
        let m2 = arr.iter().find(|r| r["id"] == serde_json::json!("m2")).unwrap();
        assert_ne!(m2["claim_status"], serde_json::json!("asserted"),
            "真相源无值不得谎报 asserted: {m2}");
        for r in arr {
            assert!(r.get("links").is_none(), "links:0 假值字段须删除（真值贵，不谎报）: {r}");
        }
    }
}

// ═══ 知识库卷宗全生命周期端到端走查的修复单测 ═══
// 三项发现：
// F1 kb:true 且 title 字段缺失/非字符串 → 旧实现静默落「未命名文档」桶卷（与显式空串
// 报错不一致；所有无标题 kb 卷跨天模糊匹配互相覆写）→ handler 层前置守卫
// F2 KB/手写写通道不落 ingest_ledger、不清 ingest_errors → sources 列表对刚写入的
// 手写卷永远报 stale（reason 还误导为「Python 注册表链导入的旧文件」）→ 写通道
// 补账本纪律（ingest.rs 入库管道同款）
// F3 write_document 判型 LIMIT 1 行序依赖 → 混合类型文件（病态数据）lib 首行会放行
// 覆写毁掉会话块 → 改「任一行非 lib 即拒」
// 夹具纪律同 t156：ST_HOME_TEST_LOCK 全程锁 + ST_HOME 钉临时目录（Drop 前摘 env 由
// 各测试收尾统一 rm 临时目录；锁保证不与并行测试互踩）。
#[cfg(test)]
mod c2_kb_walkthrough_tests {
    use super::*;

    /// RAII 守卫（票 H · kg.rs R4Env/X2Env 粘性口径）：持锁全程 + Drop 清整个
    /// uuid 临时目录。Drop 不摘 ST_HOME——env 是进程级粘性，Drop 内摘 ST_HOME
    /// 会开「未钉窗口」，并行无锁测试经 log_event→data_root 撞 G6 守卫 panic
    /// （queue:queue_timeout_tests 观测表明x2_load_result_tests 同注）；下一夹具
    /// 自会重钉。布局沿 memhealth t13 先例：ST_HOME 钉 uuid 目录下 data/ 子目录
    /// → corpus/inbox 解析为其兄弟目录（本测试独占），Drop 一并清掉——原 t156
    /// 布局（ST_HOME=uuid 目录本身）inbox 落共享 $TMPDIR/corpus/inbox 污染并行
    /// 邻居（conn.rs m4 观测表明同款问题）。
    struct Fx {
        _g: std::sync::MutexGuard<'static, ()>,
        /// ST_HOME 钉定值（<uuid>/data）；inbox_of 以其兄弟目录解析，同 corpus_inbox_dir
        dir: std::path::PathBuf,
    }
    impl Drop for Fx {
        fn drop(&mut self) {
            // 粘性口径：只清 <uuid> 整目录（含 data/ 与 corpus/ 兄弟目录），不摘 ST_HOME
            let _ = std::fs::remove_dir_all(self.dir.parent().unwrap());
        }
    }
    fn fx() -> Fx {
        let lock = crate::rules_api::ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_c2kb_{}", &uuid_v4()[..8])).join("data");
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        let m = Connection::open(dir.join("memory.db")).unwrap();
        m.execute_batch(
            "CREATE TABLE audit_log(ts TEXT, user TEXT, action TEXT, target_id TEXT, details TEXT);").unwrap();
        Fx { _g: lock, dir }
    }
    /// kernel 侧最小夹具：chunks 生产全列集（t155/t156 同款）——此处不建 ingest_ledger/
    /// ingest_errors（ 修复的守卫负责自建，顺带覆盖缺表库）
    fn fx_kernel() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE chunks(
               id INTEGER PRIMARY KEY, file TEXT, section TEXT, type TEXT, date TEXT,
               text TEXT, vector BLOB, vector_i8 BLOB, origin TEXT NOT NULL DEFAULT 'python',
               alias_tokens TEXT NOT NULL DEFAULT '',
               occurred_start TEXT, occurred_end TEXT,
               space_id TEXT NOT NULL DEFAULT 'default');").unwrap();
        c
    }
    fn fake_embed(texts: &[String]) -> Vec<Vec<f32>> {
        vec![vec![0.25f32, 0.5, 0.75, 1.0]; texts.len()]
    }
    fn inbox_of(dir: &std::path::Path, file: &str) -> std::path::PathBuf {
        dir.parent().unwrap().join("corpus/inbox").join(file)
    }
    async fn body_of(r: axum::response::Response) -> (axum::http::StatusCode, serde_json::Value) {
        let status = r.status();
        let v = serde_json::from_slice(
            &axum::body::to_bytes(r.into_body(), usize::MAX).await.unwrap()).unwrap();
        (status, v)
    }

    // ── ：kb:true 缺 title 字段（handler 层守卫，置于模型检查前）──

    /// kb:true 不带 title 字段 → ok:false「kb 模式 title 必填」（原静默建「未命名文档」）；
    /// title 非字符串同拒；kb:false 缺 title 不受影响（锚：报模型缺失而非 title 错）
    #[tokio::test]
    async fn c2_kb_missing_title_field_rejected() {
        let _e = fx(); // ST_HOME 钉临时目录 → gguf 缺失；守卫须先于模型检查
        let r = add_document_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            Json(serde_json::json!({"content": "正文", "kb": true}))).await;
        let (st, v) = body_of(r).await;
        assert_eq!(st, axum::http::StatusCode::OK, "校验错走 200+ok:false（本文件惯例）: {v}");
        assert_eq!(v["ok"], serde_json::json!(false), "缺 title 字段不得静默建「未命名文档」: {v}");
        assert!(v["error"].as_str().unwrap_or("").contains("kb 模式 title 必填"), "实际：{v}");
        // title 非字符串（如数字）同拒：as_str 为 None 与缺失同型
        let r2 = add_document_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            Json(serde_json::json!({"content": "正文", "kb": true, "title": 123}))).await;
        let (_, v2) = body_of(r2).await;
        assert_eq!(v2["ok"], serde_json::json!(false), "非字符串 title 同拒: {v2}");
        assert!(v2["error"].as_str().unwrap_or("").contains("kb 模式 title 必填"), "实际：{v2}");
        // kb:false 缺 title：不受新守卫影响（报模型缺失——证明守卫 kb 限定）
        let r3 = add_document_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            Json(serde_json::json!({"content": "正文"}))).await;
        let (_, v3) = body_of(r3).await;
        assert!(v3["error"].as_str().unwrap_or("").contains("请先下载本地检索模型"),
            "kb:false 缺 title 保持旧路径（模型缺失先报）: {v3}");
    }

    // ── ：写通道账本纪律（add_document 新建 + write_document 覆写均落账）──

    /// kb 新建后 ingest_ledger 落行（c: 新口径内容指纹）且状态推导= indexed（原永久 stale）
    #[test]
    fn c2_kb_create_writes_ingest_ledger_indexed() {
        let e = fx();
        let k = fx_kernel();
        let (r, _) = add_document_core(&k, "账本纪律卷", "新建正文内容。", "note", true, None, "default", None, fake_embed);
        assert_eq!(r["ok"], serde_json::json!(true), "{r}");
        let file = r["file"].as_str().unwrap().to_string();
        let sig: String = k.query_row(
            "SELECT sig FROM ingest_ledger WHERE file=?", [&file], |x| x.get(0)).unwrap();
        assert!(sig.starts_with("c:"), "账本走新口径内容指纹: {sig}");
        let path = inbox_of(&e.dir, &file);
        assert_eq!(crate::memhealth::ledger_sig_state(&path, &sig), Some(true),
            "账实一致判定须命中（否则 sources 仍报 stale）");
        let n: i64 = k.query_row("SELECT COUNT(*) FROM chunks WHERE file=?", [&file], |x| x.get(0)).unwrap();
        let (status, _) = crate::sync::source_status(n, &sig, Some(true));
        assert_eq!(status, "indexed", "手写卷建后应为 indexed（原永久 stale）: {status}");
    }

    /// write_document 覆写：旧 stale 账行升新指纹、ingest_errors 残行清除
    ///（ingest.rs 入库成功同款纪律——error 态不残留挡住后续状态判定）
    #[test]
    fn c2_write_document_ledger_and_error_clear() {
        let e = fx();
        let k = fx_kernel();
        k.execute("INSERT INTO chunks(file,section,type,date,text) VALUES('2026-10-01-lib-账卷.md','s','lib','2026-10-01','旧')", []).unwrap();
        std::fs::create_dir_all(inbox_of(&e.dir, "2026-10-01-lib-账卷.md").parent().unwrap()).unwrap();
        std::fs::write(inbox_of(&e.dir, "2026-10-01-lib-账卷.md"), "旧正文").unwrap();
        // 预置病态：stale 旧账 + 残留 error 行（上次入库失败假象）
        k.execute("CREATE TABLE ingest_ledger(file TEXT PRIMARY KEY, sig TEXT, updated_at TEXT)", []).unwrap();
        k.execute("CREATE TABLE ingest_errors(file TEXT PRIMARY KEY, error TEXT NOT NULL, ts TEXT NOT NULL)", []).unwrap();
        k.execute("INSERT INTO ingest_ledger VALUES('2026-10-01-lib-账卷.md','stale-old','2020-01-01')", []).unwrap();
        k.execute("INSERT INTO ingest_errors VALUES('2026-10-01-lib-账卷.md','上次失败残留','2020-01-01')", []).unwrap();
        let r = write_document_core(&k, "2026-10-01-lib-账卷.md", "覆写后的新正文。", fake_embed);
        assert_eq!(r["ok"], serde_json::json!(true), "{r}");
        let sig: String = k.query_row(
            "SELECT sig FROM ingest_ledger WHERE file='2026-10-01-lib-账卷.md'", [], |x| x.get(0)).unwrap();
        assert!(sig.starts_with("c:"), "旧账升级为新口径指纹: {sig}");
        let errs: i64 = k.query_row(
            "SELECT COUNT(*) FROM ingest_errors WHERE file='2026-10-01-lib-账卷.md'", [], |x| x.get(0)).unwrap();
        assert_eq!(errs, 0, "error 残行须清除（否则 sources 恒报 error 态）");
        let path = inbox_of(&e.dir, "2026-10-01-lib-账卷.md");
        assert_eq!(crate::memhealth::ledger_sig_state(&path, &sig), Some(true));
    }

    // ── ：write_document 判型行序无关 ──

    /// 混合类型文件（lib+session 同名，病态数据）：无论行序如何均拒绝覆写，
    /// 会话块不被 lib 首行放行毁掉；纯 lib 文件不受影响（放行锚）
    #[test]
    fn c2_write_document_mixed_type_row_order_rejected() {
        let _e = fx();
        let k = fx_kernel();
        // lib 行先插（rowid 靠前）——旧 LIMIT 1 判型取到此行会放行
        k.execute("INSERT INTO chunks(file,section,type,date,text) VALUES('mixed.md','s1','lib','2026-10-01','lib块')", []).unwrap();
        k.execute("INSERT INTO chunks(file,section,type,date,text) VALUES('mixed.md','s2','session','2026-10-01','会话块')", []).unwrap();
        let r = write_document_core(&k, "mixed.md", "覆写尝试", fake_embed);
        assert_eq!(r["ok"], serde_json::json!(false), "lib 首行不得放行混合文件: {r}");
        assert!(r["error"].as_str().unwrap_or("").contains("仅知识库文档"), "实际：{r}");
        let n: i64 = k.query_row("SELECT COUNT(*) FROM chunks WHERE file='mixed.md'", [], |x| x.get(0)).unwrap();
        assert_eq!(n, 2, "拒绝路径两行块均不动");
        // 反向行序（session 在前）同拒
        let k2 = fx_kernel();
        k2.execute("INSERT INTO chunks(file,section,type,date,text) VALUES('mixed2.md','s1','session','2026-10-01','会话块')", []).unwrap();
        k2.execute("INSERT INTO chunks(file,section,type,date,text) VALUES('mixed2.md','s2','lib','2026-10-01','lib块')", []).unwrap();
        let r2 = write_document_core(&k2, "mixed2.md", "覆写尝试", fake_embed);
        assert_eq!(r2["ok"], serde_json::json!(false), "session 首行同拒: {r2}");
        // 放行锚：纯 lib 文件照常覆写（判型收紧不误伤正常卷）
        let k3 = fx_kernel();
        k3.execute("INSERT INTO chunks(file,section,type,date,text) VALUES('pure-lib.md','s','lib','2026-10-01','旧')", []).unwrap();
        let r3 = write_document_core(&k3, "pure-lib.md", "纯 lib 卷新正文", fake_embed);
        assert_eq!(r3["ok"], serde_json::json!(true), "纯 lib 文件不受影响: {r3}");
    }
}

// ═══ ：graph_search 参数收口（query 空→400；top_n 钳制 1-100）═══
// 原空 query 静默返回空结果（调用方无法区分「无结果」与「打错参数」）；top_n
// 原样透传。400 分支在模型守卫之后（recall_evidence_api 次序先例），测试用空
// gguf 文件过 exists 检查（api_mem.rs r4 同款夹具技巧，不触真实模型加载）。
#[cfg(test)]
mod s4_graph_search_validation_tests {
    use super::*;

    fn fx() -> (std::sync::MutexGuard<'static, ()>, std::path::PathBuf) {
        let lock = crate::rules_api::ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_s4gs_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        (lock, dir)
    }

    async fn body_of(r: axum::response::Response) -> (axum::http::StatusCode, serde_json::Value) {
        let status = r.status();
        let v = serde_json::from_slice(
            &axum::body::to_bytes(r.into_body(), usize::MAX).await.unwrap()).unwrap();
        (status, v)
    }

    /// 空 gguf 占位（只骗过 exists 守卫；query 空时在模型加载前即返回 400）
    fn touch_gguf() {
        let path = gguf_path();
        let p = std::path::Path::new(&path);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, b"").unwrap();
    }

    /// query 空（缺字段/空串/纯空白）→ 400 + 中文错误（原静默空结果）
    #[tokio::test]
    async fn s4_empty_query_returns_400() {
        let (_g, _dir) = fx();
        touch_gguf();
        for body in [serde_json::json!({}), serde_json::json!({"query": ""}),
                     serde_json::json!({"query": "   "})] {
            let (status, v) = body_of(graph_search(axum::http::HeaderMap::new(),
                axum::http::Uri::default(), Json(body)).await).await;
            assert_eq!(status, axum::http::StatusCode::BAD_REQUEST, "{v}");
            assert_eq!(v["error"].as_str().unwrap_or(""), "query 必填", "{v}");
        }
    }

    /// 防拆线锚（ 同型）：graph_search 函数体内 top_n 钳制不得回退——
    /// clamp 生效值须经完整检索管线方可观测（测试环境无真实模型），故锚源码
    #[test]
    fn s4_topn_clamp_anchored() {
        let src = include_str!("api_native.rs");
        let seg = src.split("pub(crate) async fn graph_search").nth(1).unwrap();
        let body = &seg[..seg.find("\n}").expect("graph_search 函数体可定位")];
        assert!(body.contains(".clamp(1, 100)"),
            "top_n 钳制 [1,100]（search_api B-I5 先例）不得被移除");
    }
}

// ═══ ：agent 检索场景端到端走查——负例收口测试 ═══
// 本组为走查发现的「静默误导」负例：
// search_api 空 query / 非法 kind 静默跑检索、graph_search 快照缺失伪装空结果、
// resolve 404 英文文案、crystal 行 NULL mem_ids 被误报不存在。
#[cfg(test)]
mod c1_walkthrough_tests {
    use super::*;

    /// 异步并发约束：ST_HOME 夹具持锁全程 + Drop 清临时目录（票 H 改粘性口径：不摘 env）
    struct C1Env {
        _g: std::sync::MutexGuard<'static, ()>,
        dir: std::path::PathBuf,
    }
    fn fx(tag: &str) -> C1Env {
        let lock = crate::rules_api::ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_c1w_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        C1Env { _g: lock, dir }
    }
    impl Drop for C1Env {
        fn drop(&mut self) {
            // 票 H · X2 教训：Drop 内摘 ST_HOME 开「未钉窗口」，并行无锁测试经
            // log_event→data_root 撞 G6 守卫 panic（queue_timeout_tests 与本批
            // rules_api t3 两代观测表明）；下一夹具自会重钉（R4Env 粘性口径）
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
    async fn body_of(r: axum::response::Response) -> (axum::http::StatusCode, serde_json::Value) {
        let status = r.status();
        let v = serde_json::from_slice(
            &axum::body::to_bytes(r.into_body(), usize::MAX).await.unwrap()).unwrap();
        (status, v)
    }
    /// 空 gguf 占位（只骗过 exists 守卫；本组负例均在模型加载前返回，s4 同款技巧）
    fn touch_gguf() {
        let path = gguf_path();
        let p = std::path::Path::new(&path);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, b"").unwrap();
    }

    /// 走查①负例：query 空（缺字段/空串/纯空白）→ 400（原静默以空串跑全链检索，
    /// RRF 并列分返回「看似有效的垃圾结果」——示例全库条目按 ~0.016 并列返回）
    #[tokio::test]
    async fn c1_search_empty_query_returns_400() {
        let _e = fx("sq");
        touch_gguf();
        for body in [serde_json::json!({}), serde_json::json!({"query": ""}),
                     serde_json::json!({"query": "   "})] {
            let (st, v) = body_of(search_api(axum::http::HeaderMap::new(),
                axum::http::Uri::default(), Json(body)).await).await;
            assert_eq!(st, axum::http::StatusCode::BAD_REQUEST, "{v}");
            assert_eq!(v["error"].as_str().unwrap_or(""), "query 必填", "{v}");
        }
    }

    /// 走查①负例：kind 非法值 → 400（原静默回落 chunk 车道——agent 打错参数拿到
    /// 单车道结果无从察觉；mode 白名单 D-低8 同款收口）
    #[tokio::test]
    async fn c1_search_invalid_kind_returns_400() {
        let _e = fx("sk");
        touch_gguf();
        let (st, v) = body_of(search_api(axum::http::HeaderMap::new(),
            axum::http::Uri::default(),
            Json(serde_json::json!({"query": "内核API", "kind": "memories"}))).await).await;
        assert_eq!(st, axum::http::StatusCode::BAD_REQUEST, "{v}");
        assert!(v["error"].as_str().unwrap_or("").contains("kind 只接受"), "{v}");
        // 白名单三值本身不拒（chunk 为缺省值等价；memory/all 各有车道——此处只验守卫放行，
        // 车道形状已由 x1/r17 既有测试钉锚）
        let (st2, _v2) = body_of(search_api(axum::http::HeaderMap::new(),
            axum::http::Uri::default(),
            Json(serde_json::json!({"query": "内核API", "kind": "all"}))).await).await;
        assert_eq!(st2, axum::http::StatusCode::OK);
    }

    /// 走查④翻案（G 票 ）：语料快照缺失（export/v7/chunks_snapshot.parquet
    /// 不在）不再 503——do_search 已重接 kernel.db chunks 活表（实时语料）。空库形态=
    /// 诚实空结果（200+[]，无 error 键），与 /api/search 同语义；原 503 指引门是快照
    /// 冻结语料时代的临时收口。活表真实命中行为由 retrieval:g_live_table_tests 锚定。
    #[tokio::test]
    async fn c1_graph_search_snapshot_missing_returns_live_empty() {
        let _e = fx("gs");
        touch_gguf(); // 模型守卫在前（r3_model_not_installed_unified_message 次序锚）
        let (st, v) = body_of(graph_search(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            Json(serde_json::json!({"query": "任意"}))).await).await;
        assert_eq!(st, axum::http::StatusCode::OK,
            "活表重接后快照缺失不再是 503（空库=诚实空结果）: {v}");
        assert_eq!(v, serde_json::json!([]), "空库须返回裸空数组（无 error 键）: {v}");
    }

    /// 走查②负例：已删除/不存在对象 404 文案中文化（原英文 "object not found" 与
    /// 全 API 面中文文案不一致；uri 字段保留—— 排障要求）
    #[tokio::test]
    async fn c1_resolve_404_message_is_chinese_with_uri() {
        let _e = fx("rs");
        let q: std::collections::HashMap<String, String> =
            [("uri".to_string(), "mem://memory/mem_deleted_x".to_string())]
                .into_iter().collect();
        let (st, v) = body_of(object_resolve_api(axum::http::HeaderMap::new(),
            axum::http::Uri::default(), axum::extract::Query(q)).await).await;
        assert_eq!(st, axum::http::StatusCode::NOT_FOUND, "{v}");
        let err = v["error"].as_str().unwrap_or("");
        assert!(err.contains("对象不存在或已删除"), "404 须中文可指导文案: {v}");
        assert!(!err.contains("object not found"), "不得残留英文旧文案: {v}");
        assert_eq!(v["uri"].as_str().unwrap_or(""), "mem://memory/mem_deleted_x", "{v}");
    }

    /// 外部同步可能写入 NULL，读取时使用缺省值。
    #[tokio::test]
    async fn c1_crystal_null_mem_ids_still_resolves() {
        let e = fx("cn");
        let m = Connection::open(e.dir.join("memory.db")).unwrap();
        m.execute_batch("CREATE TABLE crystals(id TEXT PRIMARY KEY, title TEXT, content TEXT,
            mem_ids TEXT, score REAL DEFAULT 0, updated_at TEXT DEFAULT '',
            archived INTEGER NOT NULL DEFAULT 0);").unwrap();
        m.execute("INSERT INTO crystals(id,title,content,mem_ids,score) VALUES('cx','标题','正文',NULL,0.5)",
            []).unwrap();
        let uri = crate::parse_mem_uri("mem://crystal/cx").unwrap();
        let out = crate::sync::resolve_mem_object(&uri).unwrap();
        let obj = out.expect("NULL mem_ids 的结晶不得 404");
        assert_eq!(obj["object"]["title"].as_str().unwrap_or(""), "标题");
        assert_eq!(obj["detail"]["mem_ids"].as_str().unwrap_or(""), "", "NULL 归一为空串");
    }
}

// ═══ ：异步 handler 同步 SQLite 迁移——形状锚 + 包裹锚 ═══
// 规范验收（TDD 变体）：保持原有行为无法直接红绿，改为双锚——
// 1) 形状锚：对每个迁移 handler 的响应字段/取值钉锚（迁移前书写且全绿，迁移后必须仍绿，
// spawn_blocking 包裹不得改变响应字节形状）；
// 2) 包裹锚（s4_topn_clamp_anchored 同型静态检查）：迁移 handler 函数体内须含 spawn_blocking
// （迁移前红 = 迁移缺口观测表明迁移后绿 = 防回退）。
#[cfg(test)]
mod x1_spawn_blocking_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    /// 异步并发约束：持锁全程 + Drop 清临时目录（票 H 改粘性口径：ST_KERNEL_DB 照摘、
    /// ST_HOME 不摘——摘了开「未钉窗口」毒化并行，见 Drop 注）
    struct X1Env {
        _g: std::sync::MutexGuard<'static, ()>,
        dir: std::path::PathBuf,
    }
    impl Drop for X1Env {
        fn drop(&mut self) {
            // ST_KERNEL_DB 须摘（坏路径是毒值）；ST_HOME 保持钉定（粘性）——Drop 内摘
            // ST_HOME 开「未钉窗口」，并行无锁测试撞 G6 守卫 panic（X2 教训，rules_api
            // t3 观测表明）；下一夹具自会重钉
            std::env::remove_var("ST_KERNEL_DB");
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
    fn fx(tag: &str) -> X1Env {
        let g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_x1n_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        X1Env { _g: g, dir }
    }
    fn home_of(e: &X1Env) -> String { e.dir.to_str().unwrap().to_string() }
    fn qmap(pairs: &[(&str, &str)]) -> std::collections::HashMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }
    async fn body_of(r: axum::response::Response) -> (axum::http::StatusCode, serde_json::Value) {
        let status = r.status();
        let v = serde_json::from_slice(
            &axum::body::to_bytes(r.into_body(), usize::MAX).await.unwrap()).unwrap();
        (status, v)
    }
    fn mem_at(e: &X1Env) -> Connection {
        Connection::open(format!("{}/memory.db", home_of(e))).unwrap()
    }
    fn kernel_at(e: &X1Env) -> Connection {
        Connection::open(format!("{}/kernel.db", home_of(e))).unwrap()
    }
    /// 空 gguf 占位（只骗过 exists 守卫；s4 测试同款技巧，不触真实模型加载）
    fn touch_gguf() {
        let path = gguf_path();
        let p = std::path::Path::new(&path);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, b"").unwrap();
    }

    // ── search_api：守卫分支形状 + 参数校验分支形状（均在 spawn 外，形状不得变）──

    #[tokio::test]
    async fn x1_search_api_guard_shape() {
        let _e = fx("sg");
        let (st, v) = body_of(search_api(axum::http::HeaderMap::new(),
            axum::http::Uri::default(), Json(serde_json::json!({"query": "任意"}))).await).await;
        // 模型缺失守卫 200→503（形状锚随契约翻案，error 体不变）
        assert_eq!(st, axum::http::StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(v["error"].as_str().unwrap_or(""), crate::MODEL_NOT_INSTALLED, "{v}");
        assert_eq!(v["results"], serde_json::json!([]), "results 兼容形状保留: {v}");
    }

    #[tokio::test]
    async fn x1_search_api_mode_and_params_rejected() {
        let _e = fx("sr");
        touch_gguf();
        let (st, v) = body_of(search_api(axum::http::HeaderMap::new(),
            axum::http::Uri::default(), Json(serde_json::json!({"query": "x", "mode": "wrong"}))).await).await;
        assert_eq!(st, axum::http::StatusCode::BAD_REQUEST, "{v}");
        assert!(v["error"].as_str().unwrap_or("").contains("mode 只接受"), "{v}");
        let (st2, v2) = body_of(search_api(axum::http::HeaderMap::new(),
            axum::http::Uri::default(), Json(serde_json::json!({"query": "x", "params": "非对象"}))).await).await;
        assert_eq!(st2, axum::http::StatusCode::BAD_REQUEST, "{v2}");
        assert!(v2["error"].as_str().unwrap_or("").contains("params 无效"), "{v2}");
    }

    /// C1-①：two_hop 参数校验——非布尔 400（缺省缺席=auto 不 400，布尔双值放行到检索段）
    #[tokio::test]
    async fn c1_two_hop_param_rejects_non_bool() {
        let _e = fx("twh");
        touch_gguf();
        let (st, v) = body_of(search_api(axum::http::HeaderMap::new(),
            axum::http::Uri::default(), Json(serde_json::json!({"query": "x", "two_hop": "yes"}))).await).await;
        assert_eq!(st, axum::http::StatusCode::BAD_REQUEST, "{v}");
        assert!(v["error"].as_str().unwrap_or("").contains("two_hop 只接受"), "{v}");
        // 布尔值放行（后续走到检索段；空库/守卫路径不再 400）
        for b in [true, false] {
            let (st2, _v2) = body_of(search_api(axum::http::HeaderMap::new(),
                axum::http::Uri::default(), Json(serde_json::json!({"query": "x", "two_hop": b}))).await).await;
            assert_ne!(st2, axum::http::StatusCode::BAD_REQUEST, "布尔 two_hop={b} 不得 400");
        }
        let (st3, _v3) = body_of(search_api(axum::http::HeaderMap::new(),
            axum::http::Uri::default(), Json(serde_json::json!({"query": "x"}))).await).await;
        assert_ne!(st3, axum::http::StatusCode::BAD_REQUEST, "缺席 two_hop=auto 不得 400");
    }

    /// 中-2 收口 + C1-③：two_hop 双轴阈值与 alias 查询扩展 params 校验——非法值 400
    /// （白名单单点 HybridParams:from_json，api_native 与 retrieval 定义处同源）；
    /// 合法值（含边界 0）放行到检索段。
    #[tokio::test]
    async fn mid2_c1p3_new_params_invalid_400() {
        let _e = fx("mid2p");
        touch_gguf();
        for (bad, word) in [
            (serde_json::json!({"two_hop_cov_min": 1.5}), "two_hop_cov_min"),
            (serde_json::json!({"two_hop_cov_min": -0.1}), "two_hop_cov_min"),
            (serde_json::json!({"two_hop_top1_max": -0.5}), "two_hop_top1_max"),
            (serde_json::json!({"alias_query_expand_docs": 0}), "alias_query_expand_docs"),
            (serde_json::json!({"alias_query_expand_terms": 0}), "alias_query_expand_terms"),
            (serde_json::json!({"alias_query_expand": "on"}), "alias_query_expand"),
        ] {
            let (st, v) = body_of(search_api(axum::http::HeaderMap::new(),
                axum::http::Uri::default(), Json(serde_json::json!({"query": "x", "params": bad}))).await).await;
            assert_eq!(st, axum::http::StatusCode::BAD_REQUEST, "非法 params 须 400: {bad} → {v}");
            assert!(v["error"].as_str().unwrap_or("").contains(word), "报错须点名参数: {v}");
        }
        for ok in [serde_json::json!({"two_hop_cov_min": 0.7}),
                   serde_json::json!({"two_hop_cov_min": 0}),
                   serde_json::json!({"two_hop_top1_max": 0.02}),
                   serde_json::json!({"alias_query_expand": true}),
                   serde_json::json!({"alias_query_expand_docs": 3, "alias_query_expand_terms": 4})] {
            let (st2, _v2) = body_of(search_api(axum::http::HeaderMap::new(),
                axum::http::Uri::default(), Json(serde_json::json!({"query": "x", "params": ok}))).await).await;
            assert_ne!(st2, axum::http::StatusCode::BAD_REQUEST, "合法 params 不得 400: {ok}");
        }
    }

    // ── memories_asof：回放形状（造 1 条 2026-09 生效记忆，at=2026-10 应现行）──

    #[tokio::test]
    async fn x1_memories_asof_shape() {
        let e = fx("asof");
        mem_at(&e).execute_batch(
            "CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT, created_at TEXT, \
             valid_from TEXT DEFAULT '', valid_to TEXT DEFAULT '', supersedes TEXT DEFAULT '', \
             labels TEXT DEFAULT '', space_id TEXT DEFAULT 'default', status TEXT DEFAULT 'active', \
             is_latest INTEGER DEFAULT 1);
             INSERT INTO memories(id,title,content,created_at) \
             VALUES('m1','标题甲','内容含 关键词X','2026-09-01T00:00:00+00:00');").unwrap();
        let headers = axum::http::HeaderMap::new();
        let uri = axum::http::Uri::default();
        // （G-8③）：handler Response 化后形状锚走 body_of（状态码本测试不涉，仍 200 形状=root 对照锚）
        let (_, v) = body_of(memories_asof_api(headers.clone(), uri.clone(),
            axum::extract::Query(qmap(&[("at", "2026-10-01")]))).await).await;
        assert_eq!(v["count"], serde_json::json!(1), "{v}");
        assert_eq!(v["memories"][0]["id"], serde_json::json!("m1"), "{v}");
        assert!(v["memories"][0]["later"].is_null(), "无后续替代版: {v}");
        assert_eq!(v["q"], serde_json::json!(""), "缺省 q 空串: {v}");
        // 缺 at → 固定错误文案
        let (_, e) = body_of(memories_asof_api(headers, uri, axum::extract::Query(qmap(&[]))).await).await;
        assert_eq!(e["error"].as_str().unwrap_or(""), "at 必填（YYYY-MM-DD 或 RFC3339）", "{e}");
    }

    /// （G-8③，）：身份越权 asof → 403（红=200+error 体伪成功，文案不变）。
    /// oneshot 过 Router 层取真实状态码——handler 返回类型 Json→Response 改造前后
    /// 本测试零改动（ sources/pending 同型；UI 消费方 已核证走 apiGet
    /// 通用分支同读 JSON error 字段零适配）。root/本机对照（无身份头）不进身份
    /// 分支，200 既有形状由 x1_memories_asof_shape 兼任锚。
    #[tokio::test]
    async fn g8_identity_asof_space_cross_403() {
        let e = fx("asof403");
        std::fs::write(format!("{}/remote_access.json", home_of(&e)),
            r#"{"enabled":true,"users":{"kbed":{"key":"k_asof_ed","role":"editor","spaces":["alpha"],"enabled":true}}}"#).unwrap();
        use tower::ServiceExt;
        let app = axum::Router::new().route("/api/v2/memories/asof",
            axum::routing::get(memories_asof_api));
        let resp = app.oneshot(axum::http::Request::builder()
            .method("GET").uri("/api/v2/memories/asof?at=2026-10-01&space=beta")
            .header("x-shutong-key", "k_asof_ed")
            .body(axum::body::Body::empty()).unwrap()).await.unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::FORBIDDEN,
            "身份越权空间 asof 须 403（红=200+error 体）");
        let v: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap()).unwrap();
        assert_eq!(v["error"].as_str().unwrap_or(""), "空间 beta 不在该身份可访问范围",
            "403 拒绝体文案不变: {v}");
        drop(e);
    }

    // ── asof_joint：联合回放七键形状 ──

    #[tokio::test]
    async fn x1_asof_joint_shape() {
        let e = fx("joint");
        mem_at(&e).execute_batch(
            "CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT, created_at TEXT, \
             valid_from TEXT DEFAULT '', valid_to TEXT DEFAULT '', supersedes TEXT DEFAULT '', \
             labels TEXT DEFAULT '', space_id TEXT DEFAULT 'default', status TEXT DEFAULT 'active', \
             is_latest INTEGER DEFAULT 1);
             INSERT INTO memories(id,title,content,created_at) \
             VALUES('m1','标题乙','联合 关键词Y 正文','2026-09-01T00:00:00+00:00');").unwrap();
        let Json(v) = asof_joint_api(axum::extract::Query(qmap(&[
            ("at", "2026-10-01"), ("q", "关键词Y")]))).await;
        for k in ["at", "q", "memories", "edges_valid_at", "edges_invalidated_after",
                  "entities_scanned", "summary"] {
            assert!(v.get(k).is_some(), "联合回放缺键 {k}: {v}");
        }
        assert_eq!(v["memories"].as_array().map(Vec::len), Some(1), "{v}");
        assert_eq!(v["summary"]["memories_current"], serde_json::json!(1), "{v}");
        assert_eq!(v["summary"]["changed_since"], serde_json::json!(0), "{v}");
    }

    // ── stats_api：真值计数形状（kernel.db 三表 + memory.db 两表各造数）──

    #[tokio::test]
    async fn x1_stats_api_shape() {
        let e = fx("stats");
        kernel_at(&e).execute_batch(
            "CREATE TABLE memories(id TEXT); CREATE TABLE kg_entities(id TEXT); \
             CREATE TABLE kg_relations(id TEXT); CREATE TABLE chunks(file TEXT, date TEXT); \
             INSERT INTO memories VALUES('a'),('b'); \
             INSERT INTO kg_entities VALUES('1'),('2'),('3'); \
             INSERT INTO kg_relations VALUES('1'); \
             INSERT INTO chunks VALUES('f1.md','2026-10-01');").unwrap();
        mem_at(&e).execute_batch(
            "CREATE TABLE crystals(id TEXT); CREATE TABLE flags(id TEXT, status TEXT); \
             INSERT INTO crystals VALUES('c'); \
             INSERT INTO flags VALUES('f1','open'),('f2','resolved');").unwrap();
        // stats_api 签名加身份参数（root 形态锚——无身份头=全量形状）
        let Json(v) = stats_api(axum::http::HeaderMap::new(), axum::http::Uri::default()).await;
        assert_eq!(v["memories"], serde_json::json!(2), "{v}");
        assert_eq!(v["entities"], serde_json::json!(3), "{v}");
        assert_eq!(v["relations"], serde_json::json!(1), "{v}");
        assert_eq!(v["corpus_files"], serde_json::json!(1), "{v}");
        assert_eq!(v["crystals"], serde_json::json!(1), "{v}");
        assert_eq!(v["open_flags"], serde_json::json!(1), "{v}");
        assert_eq!(v["backend"], serde_json::json!("rust-kernel"), "{v}");
        assert!(v["llm"].is_object(), "llm 预算块形状保留: {v}");
    }

    // ── stats 系列：热力图/台账/治理三端点形状（空库全零降级不失形）──

    #[tokio::test]
    async fn x1_stats_series_shapes() {
        let _e = fx("series");
        let Json(a) = stats_activity_api().await;
        let days = a["days"].as_array().cloned().unwrap_or_default();
        assert_eq!(days.len(), 92, "近 91 天含今日共 92 槽: {a}");
        for d in &days {
            for k in ["date", "queries", "memories", "ingested"] {
                assert!(d.get(k).is_some(), "热力图日槽缺键 {k}: {d}");
            }
        }
        assert!(a["recent_insights"].is_array(), "{a}");
        let Json(l) = stats_ledger_api().await;
        for k in ["total", "added30", "per_day", "double_days", "classes"] {
            assert!(l.get(k).is_some(), "台账缺键 {k}: {l}");
        }
        assert_eq!(l["classes"].as_array().map(Vec::len), Some(7), "七分类: {l}");
        assert_eq!(l["total"], serde_json::json!(0), "{l}");
        let Json(g) = stats_governance_api().await;
        for k in ["backlog", "flags_open", "pending", "daily_limit", "days_to_clear",
                  "capacity_margin", "growth_pressure", "days_to_double", "llm_budget",
                  "degraded_jobs_7d"] {
            assert!(g.get(k).is_some(), "治理缺键 {k}: {g}");
        }
        assert_eq!(g["backlog"], serde_json::json!(0), "{g}");
    }

    // ── stats_jobs：预算块 + 运行行形状（queue_conn 自动建表后插入一行）──

    #[tokio::test]
    async fn x1_stats_jobs_shape() {
        let e = fx("jobs");
        // 先触发建表（handler 本身也会建；此处先建以注入样例行）
        let k = kernel_at(&e);
        // 日期用相对昨日（stats_jobs_api 滚动窗 day>=今-14d）——硬编码日期会在 14 天后
        // 滑出窗口炸测试
        let yesterday = (chrono::Utc::now() - chrono::Duration::days(1))
            .format("%Y-%m-%d").to_string();
        k.execute_batch(&format!(
            "CREATE TABLE IF NOT EXISTS job_runs(id INTEGER PRIMARY KEY AUTOINCREMENT, \
             job_id INTEGER, kind TEXT, day TEXT, llm_calls INTEGER, tokens INTEGER, gate TEXT, \
             gate_ok INTEGER, started_at TEXT, finished_at TEXT, models TEXT);
             INSERT INTO job_runs(job_id,kind,day,llm_calls,tokens,gate,gate_ok,started_at,finished_at,models) \
             VALUES(7,'ingest','{yesterday}',2,300,'manual',1,'t0','t1','qwen');")).unwrap();
        drop(k);
        let Json(v) = stats_jobs_api().await;
        let runs = v["runs"].as_array().cloned().unwrap_or_default();
        assert_eq!(runs.len(), 1, "{v}");
        assert_eq!(runs[0]["job_id"], serde_json::json!(7), "{v}");
        assert_eq!(runs[0]["models"], serde_json::json!("qwen"), "{v}");
        assert!(v["budget"]["cap"].is_i64(), "预算 cap 形状: {v}");
        assert!(v["budget"]["used"].is_i64(), "预算 used 形状: {v}");
    }

    // ── audit_log：过滤行形状 ──

    #[tokio::test]
    async fn x1_audit_log_shape() {
        let e = fx("audit");
        mem_at(&e).execute_batch(
            "CREATE TABLE audit_log(id INTEGER PRIMARY KEY AUTOINCREMENT, ts TEXT, user TEXT, \
             action TEXT, target_id TEXT, details TEXT);
             INSERT INTO audit_log(ts,user,action,target_id,details) \
             VALUES('t1','alice','remember','m1','{}');
             INSERT INTO audit_log(ts,user,action,target_id,details) \
             VALUES('t2','bob','forget','m2','{}');").unwrap();
        let Json(v) = audit_log_api(axum::extract::Query(qmap(&[("user", "alice")]))).await;
        let rows = v.as_array().cloned().unwrap_or_default();
        assert_eq!(rows.len(), 1, "user 过滤生效: {v}");
        assert_eq!(rows[0]["user"], serde_json::json!("alice"), "{v}");
        let r0 = &rows[0];
        for k in ["ts", "user", "action", "target_id", "details"] {
            assert!(r0.get(k).is_some(), "审计行缺键 {k}: {r0}");
        }
    }

    // ── queue_status：四态计数 + recent 形状 ──

    #[tokio::test]
    async fn x1_queue_status_shape() {
        let e = fx("qst");
        mem_at(&e).execute_batch(
            "CREATE TABLE extraction_queue(id INTEGER PRIMARY KEY AUTOINCREMENT, source_ref TEXT, \
             status TEXT, created_at TEXT, processed_at TEXT);
             INSERT INTO extraction_queue(source_ref,status,created_at,processed_at) VALUES('a.md','pending','t','');
             INSERT INTO extraction_queue(source_ref,status,created_at,processed_at) VALUES('b.md','pending','t','');
             INSERT INTO extraction_queue(source_ref,status,created_at,processed_at) VALUES('c.md','done','t','t2');").unwrap();
        let Json(v) = queue_status_api().await;
        assert_eq!(v["queue"]["pending"], serde_json::json!(2), "{v}");
        assert_eq!(v["queue"]["done"], serde_json::json!(1), "{v}");
        assert_eq!(v["total"], serde_json::json!(3), "{v}");
        assert_eq!(v["recent"].as_array().map(Vec::len), Some(3), "{v}");
        assert_eq!(v["recent"][0]["source_ref"], serde_json::json!("c.md"), "新→旧: {v}");
    }

    // ── queue_log：log/models 双值形状 ──

    #[tokio::test]
    async fn x1_queue_log_shape() {
        let e = fx("qlog");
        kernel_at(&e).execute_batch(
            "CREATE TABLE jobs(id INTEGER PRIMARY KEY, log TEXT);
             CREATE TABLE IF NOT EXISTS job_runs(id INTEGER PRIMARY KEY AUTOINCREMENT, \
             job_id INTEGER, models TEXT);
             INSERT INTO jobs(id,log) VALUES(7,'前半日志|后半日志');
             INSERT INTO job_runs(job_id,models) VALUES(7,'glm');").unwrap();
        let Json(v) = queue_log_api(axum::extract::Query(qmap(&[("id", "7")]))).await;
        assert_eq!(v["log"], serde_json::json!("前半日志|后半日志"), "{v}");
        assert_eq!(v["models"], serde_json::json!("glm"), "{v}");
    }

    // ── graph_insight_hist：洞察历史行形状 ──

    #[tokio::test]
    async fn x1_graph_insight_hist_shape() {
        let e = fx("gih");
        mem_at(&e).execute_batch(
            "CREATE TABLE graph_insights(id INTEGER PRIMARY KEY AUTOINCREMENT, title TEXT, \
             insight TEXT, entities TEXT, created_at TEXT);
             INSERT INTO graph_insights(title,insight,entities,created_at) \
             VALUES('跨域洞察','A 与 B 同源','A,B','t');").unwrap();
        let Json(v) = graph_insight_hist_api().await;
        let rows = v.as_array().cloned().unwrap_or_default();
        assert_eq!(rows.len(), 1, "{v}");
        let r0 = &rows[0];
        for k in ["id", "title", "insight", "entities", "created_at"] {
            assert!(r0.get(k).is_some(), "洞察行缺键 {k}: {r0}");
        }
    }

    // ── 包裹锚：此处迁移的 handler 函数体内必须含 spawn_blocking ──
    /// 迁移前本测红（同步直跑缺口观测表明）；迁移后绿且防回退（s4_topn_clamp_anchored 同型）。
    /// memories_list/graph_search 不在本锚清单——二者分别由 r3_memories_list_truth_injection
    /// 与 r3_model_not_installed/s4 两族测试直调覆盖，包裹后仍经 await 路径执行。
    #[test]
    fn x1_blocking_wrap_anchored() {
        let src = include_str!("api_native.rs");
        for fn_name in ["search_api", "graph_search", "memories_list", "memories_asof_api",
            "asof_joint_api", "stats_api", "stats_activity_api", "stats_ledger_api",
            "stats_jobs_api", "stats_governance_api", "audit_log_api", "queue_status_api",
            "queue_log_api", "graph_insight_hist_api"] {
            // 行首 \n 前缀定位定义点：s4 测试源码里的 .split("pub(crate) async fn graph_search")
            // 字符串字面量不是定义，不得抢先匹配
            let seg = src.split(&format!("\npub(crate) async fn {fn_name}")).nth(1)
                .unwrap_or_else(|| panic!("{fn_name} 定义可定位"));
            let body = &seg[..seg.find("\n}").unwrap_or(seg.len())];
            assert!(body.contains("spawn_blocking"),
                "{fn_name} 同步 SQLite 段须在 spawn_blocking 内执行（X1 批一迁移不得回退）");
        }
    }
}
// ── E1a迁出（保持原有行为）──
pub(crate) async fn graph_search(headers: axum::http::HeaderMap, uri: axum::http::Uri,
    Json(body): Json<serde_json::Value>) -> axum::response::Response {
    use axum::response::IntoResponse;
    if !Path::new(&gguf_path()).exists() {
        // 模型缺失=服务降级态，200→503（error 体与兼容形状
        // results:[] 逐字保持，同 search_api 口径）
        return (axum::http::StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({"error": crate::MODEL_NOT_INSTALLED, "results": []})))
            .into_response();
    }
    let q = body["query"].as_str().unwrap_or("").to_string();
    // query 空（缺字段/空串/纯空白）→ 400（原静默空结果，调用方无法区分
    // 「无结果」与「打错参数」）；守卫次序照 recall_evidence_api 先例：模型守卫在前
    if q.trim().is_empty() {
        return (axum::http::StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "query 必填"}))).into_response();
    }
    // top_n 钳制 [1,100]（search_api 先例同款）——超大/过小值原样透传
    // do_kg/do_search 无诊断价值；返回类型改 Response 以承载 400 状态码
    let top_n = body["top_n"].as_u64().unwrap_or(4).clamp(1, 100) as usize;
    // 补齐 query_log 调用方归因（与 search_api 四档同源：身份/scope_caller/x-st-caller/owner）
    let principal_user = identity_principal_of(&headers, &uri).map(|p| p.user)
        .filter(|u| !u.is_empty());
    let caller = search_caller_of(principal_user.as_deref(), &body,
        headers.get("x-st-caller").and_then(|v| v.to_str().ok()));
    let do_log = body["log"].as_bool().unwrap_or(true);
    // G 快照存在性 503 门退役——do_search 已重接 kernel.db chunks
    // 活表（实时语料），export/v7/chunks_snapshot.parquet 缺失不再是不可用条件；空库
    // 形态=诚实空结果（200+[]），与 /api/search 同语义（原 503 指引门为 C1 走查④临时
    // 收口）。
    // 检索段入 spawn_blocking
    let r = tokio::task::spawn_blocking(move || -> axum::response::Response {
        // 简化版：实体语义 top 命中名拼检索（完整移植留 V7-3）
        let ents = do_kg(&q, top_n);
        let names: Vec<String> = ents.iter().map(|e| e["entity"].as_str().unwrap_or("").to_string()).collect();
        let results = do_search(&names.join(" "), top_n);
        if do_log { crate::related::log_search_hits("graph", &q, &[], &[], &caller); }
        Json(serde_json::Value::Array(results)).into_response()
    }).await;
    // JoinError（闭包 panic）：旧形态 panic 直接断连；降级可读 JSON（results 兼容形状保留）
    r.unwrap_or_else(|e| {
        log_event("error", "graph_search", &format!("图谱检索工作线程 panic 或异常退出: {e}"));
        Json(serde_json::json!({"error": format!("图谱检索工作线程异常: {e}"), "results": []}))
            .into_response()
    })
}
/// /T1 残留：as-of 记忆行装载（memories_asof / asof_joint 共用）。
/// supersedes 方向按 T1 定案对齐——写路径两处（queue.rs evt_apply / lib.rs adjudicate_apply）
/// 均为「被弃行.supersedes=保留行」（old→new），装载侧据此把**带指针的被弃行**
/// （status='superseded' 或 is_latest=0，与 retrieval:load_latest_map 正向边同口径：
/// 载体身份以被弃标志为准、不以 created_at 新旧判定——keep_older 留旧弃新同样折叠）
/// 沿指针折叠到保留行：SQL 直接排除，不再以「并行现行」形态进入回放——回放该时点
/// 应见保留行版本（保留行按自身 created_at/valid 窗口出场，与现行检索的 latest
/// 折叠口径一致）。互指对同此折叠（链不蒸发：保留行照常出场）；保留行的存量
/// new→old 指针仍由 mem_asof_replay 的 supersedes_forwards created_at 校验兜底，
/// 该读法与 created_at 校验语义原样保留。无指针的被弃行无从沿指针折叠，维持装载
/// （其替代关系由现行行的存量指针编码，回放读法不变）。防幽灵复活语义不变：
/// 指向不在装载集的行同样被折叠（保留行缺失时该知识不出场，而非被弃行复活）。
/// 类型暗差守卫：存量 memory.db 的 is_latest 列为 TEXT 亲和性（值存 '0'/'1' 文本），
/// COALESCE 函数结果无列亲和性、与整数字面量按存储类比较恒假（会被 status 分支
/// 短路掩盖）——须 CAST INTEGER 再比（纯整数列同值兼容；retrieval:load_latest_map
/// 走 rusqlite 类型化读取本就免疫，本处为 SQL 内比较的等效口径）。
pub(crate) fn asof_mem_rows(conn: &Connection) -> Vec<MemAsOfRow> {
    conn.prepare(
        "SELECT id,title,content,COALESCE(created_at,''),COALESCE(valid_from,''),COALESCE(valid_to,''),COALESCE(supersedes,''),COALESCE(labels,''),COALESCE(space_id,'') \
         FROM memories WHERE status IN ('active','superseded') \
           AND NOT (COALESCE(supersedes,'')<>'' AND (status='superseded' OR CAST(COALESCE(is_latest,1) AS INTEGER)=0))")
        .and_then(|mut st| st.query_map([], |r| Ok(MemAsOfRow {
            id: r.get(0)?, title: r.get(1)?, content: r.get(2)?,
            created_at: r.get(3)?, valid_from: r.get(4)?, valid_to: r.get(5)?,
            supersedes: r.get(6)?, labels: r.get(7)?, space_id: r.get(8)?,
        })).map(|it| it.filter_map(row_ok).collect()))
        .unwrap_or_default()
}

// ── E1a迁出（保持原有行为）──
pub(crate) async fn memories_asof_api(headers: axum::http::HeaderMap, uri: axum::http::Uri,
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String,String>>)
    -> axum::response::Response {
    use axum::response::IntoResponse;
    let at_s = q.get("at").map(|s| s.trim()).unwrap_or_default().to_string();
    let at = match asof_instant(&at_s) {
        Some(a) => a,
        None => return Json(serde_json::json!({"error": "at 必填（YYYY-MM-DD 或 RFC3339）"})).into_response(),
    };
    // 身份 key 按 q.space 收口（授权+shared；root 全空间）
    let scope = identity_principal_of(&headers, &uri);
    let scope_spaces: Option<Vec<String>> = scope.as_ref().map(|p| p.spaces.clone());
    if let Some(allowed) = &scope_spaces {
        // 多空间闸——显式 ?space= 逗号串逐段校验（单值路径同结果
        // 零变化）；缺省校验放行（行过滤本就按授权集整集，现行已对）。Ok 值不消费
        // 与现行一致（校验性闸，过滤在行谓词）。
        if let Err(e) = api_space_gate_multi(q.get("space").map(|s| s.trim()).unwrap_or(""), allowed) {
            // （G-8③，）：越权 200+error 体伪成功改 403——与
            // sources/pending 同族状态码口径（文案不变）。消费方核证：UI 走 apiGet
            // 通用分支同读 JSON error 字段（ 已核证零适配）；st-cli/MCP 零破坏。
            return (axum::http::StatusCode::FORBIDDEN, Json(serde_json::json!({"error": e}))).into_response();
        }
    }
    let needle = q.get("q").map(|s| s.trim()).unwrap_or_default().to_lowercase();
    // 回放装载段入 spawn_blocking
    let r = tokio::task::spawn_blocking(move || -> Result<serde_json::Value, String> {
        let conn = mem_db_raw().map_err(|e| e.to_string())?;
        let rows: Vec<MemAsOfRow> = asof_mem_rows(&conn);
        let picked = mem_asof_replay(&rows, at);
        let out: Vec<serde_json::Value> = picked.iter()
            .filter(|(r, _)| (needle.is_empty()
                || r.title.to_lowercase().contains(&needle)
                || r.content.to_lowercase().contains(&needle)
                || r.labels.to_lowercase().contains(&needle))
                // 身份空间过滤——非授权空间的记忆不出现在回放结果（root scope_spaces=None 全量）
                && scope_spaces.as_ref().map(|allowed|
                    allowed.iter().any(|s| s == &r.space_id) || space_sharing(&conn, &r.space_id) == "shared")
                    .unwrap_or(true))
            .map(|(r, later)| serde_json::json!({
                "id": r.id, "title": r.title, "content": r.content,
                "created_at": r.created_at, "valid_from": r.valid_from, "valid_to": r.valid_to,
                "labels": r.labels,
                "later": later.as_ref().map(|(id, t)| serde_json::json!({"id": id, "title": t})),
            }))
            .collect();
        Ok(serde_json::json!({"at": at.to_rfc3339(), "q": needle, "count": out.len(), "memories": out}))
    }).await;
    match r {
        Ok(Ok(v)) => Json(v).into_response(),
        // Err(String)：memory.db 打开失败（原 {"error": ...} 形状保留）
        Ok(Err(e)) => Json(serde_json::json!({"error": e})).into_response(),
        Err(e) => Json(serde_json::json!({"error": format!("回放工作线程异常: {e}")})).into_response(),
    }
}
// ── E1a迁出（保持原有行为）──
pub(crate) async fn asof_joint_api(axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String,String>>)
    -> Json<serde_json::Value> {
    let at_s = q.get("at").map(|s| s.trim()).unwrap_or_default().to_string();
    let at = match asof_instant(&at_s) {
        Some(a) => a,
        None => return Json(serde_json::json!({"error": "at 必填（YYYY-MM-DD 或 RFC3339）"})),
    };
    let needle = q.get("q").map(|s| s.trim().to_string()).unwrap_or_default();
    if needle.is_empty() {
        return Json(serde_json::json!({"error": "q 必填（实体名或关键词）"}));
    }
    // 联合回放段入 spawn_blocking
    let r = tokio::task::spawn_blocking(move || -> Result<serde_json::Value, String> {
        // 记忆侧：复用 supersedes 链回放（与 memories_asof 同管线），过滤提及 q
        let conn = mem_db_raw().map_err(|e| e.to_string())?;
        let rows: Vec<MemAsOfRow> = asof_mem_rows(&conn);
        let picked = mem_asof_replay(&rows, at);
        let nl = needle.to_lowercase();
        let at_s2 = at.to_rfc3339();
        // 二批：软关系 later 感知——无 supersedes 链的知识对（confirms/challenges 软连接）
        // 在 as-of 回放里两边都「现行」；若存在 created_at>at 的活跃关联版，须标注否则误导
        let soft_later: std::collections::HashMap<String, String> = conn.prepare(
                "SELECT l.src, m.id || '|' || COALESCE(m.title,'') FROM links l \
                 JOIN memories m ON m.id=l.dst AND m.status='active' \
                 WHERE l.relation IN ('confirms','challenges','enriches') AND COALESCE(m.created_at,'') > ?1 \
                 UNION \
                 SELECT l.dst, m.id || '|' || COALESCE(m.title,'') FROM links l \
                 JOIN memories m ON m.id=l.src AND m.status='active' \
                 WHERE l.relation IN ('confirms','challenges','enriches') AND COALESCE(m.created_at,'') > ?1")
            .and_then(|mut st| st.query_map([&at_s2], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            }).map(|it| it.filter_map(row_ok).collect::<Vec<(String, String)>>()))
            .unwrap_or_default()
            .into_iter()
            .filter_map(|(src, v)| v.split_once('|').map(|(id, t)| (src, format!("{id}|{t}"))))
            .fold(std::collections::HashMap::new(), |mut acc, (k, v)| {
                acc.entry(k).or_insert(v); acc
            });
        let memories: Vec<serde_json::Value> = picked.iter()
            .filter(|(r, _)| r.title.to_lowercase().contains(&nl)
                || r.content.to_lowercase().contains(&nl)
                || r.labels.to_lowercase().contains(&nl))
            .map(|(r, later)| {
                let later_v = later.as_ref()
                    .map(|(id, t)| serde_json::json!({"id": id, "title": t, "via": "supersedes"}))
                    .or_else(|| soft_later.get(&r.id).and_then(|v| v.split_once('|'))
                        .map(|(id, t)| serde_json::json!({"id": id, "title": t, "via": "soft_link"})));
                serde_json::json!({
                    "id": r.id, "title": r.title,
                    "content": r.content.chars().take(160).collect::<String>(),
                    "created_at": r.created_at, "valid_to": r.valid_to,
                    "later": later_v,
                })
            })
            .collect();
        // 边侧：真相源 entities.db 三分桶（q 作实体名；顺带实体别名/子串匹配）
        let mut mem_hits: Vec<serde_json::Value> = vec![];
        let mut later_invalidated: Vec<serde_json::Value> = vec![];
        let superseded_count = memories.iter().filter(|m| m["later"].is_object()).count();
        let mut entities_scanned: Vec<String> = vec![];
        if let Ok(econn) = kg_conn() {
            let ents: Vec<String> = econn.prepare(
                    "SELECT name FROM kg_entities WHERE name LIKE ?1 ORDER BY LENGTH(name) LIMIT 5")
                .and_then(|mut st| st.query_map([format!("%{needle}%")], |r| r.get::<_, String>(0))
                    .map(|it| it.filter_map(row_ok).collect()))
                .unwrap_or_default();
            for ent in &ents {
                let mut rows: Vec<(String, String, String, String)> = vec![];
                if let Ok(mut st) = econn.prepare(
                    "SELECT a, b, type, COALESCE(invalid_at,'') FROM kg_relations WHERE a=?1 OR b=?1") {
                    rows = st.query_map([ent], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?, r.get::<_, String>(3)?))
                    }).map(|it| it.filter_map(row_ok).collect())
                    .unwrap_or_default();
                }
                let (valid, later_inv) = edges_asof_buckets(&rows, at);
                entities_scanned.push(ent.clone());
                for (a, b, t, _) in &valid {
                    mem_hits.push(serde_json::json!({"a": a, "type": t, "b": b, "entity": ent}));
                }
                for (a, b, t, inv) in &later_inv {
                    later_invalidated.push(serde_json::json!({"a": a, "type": t, "b": b,
                        "entity": ent, "invalidated_at": inv}));
                }
            }
        }
        let changed = superseded_count + later_invalidated.len();
        Ok(serde_json::json!({
            "at": at.to_rfc3339(), "q": needle,
            "memories": memories,
            "edges_valid_at": mem_hits,
            "edges_invalidated_after": later_invalidated,
            "entities_scanned": entities_scanned,
            "summary": {
                "memories_current": memories.len(),
                "memories_superseded_after": superseded_count,
                "edges_valid_at": mem_hits.len(),
                "edges_invalidated_after": later_invalidated.len(),
                "changed_since": changed,
                "note": if changed > 0 { "时点之后知识有变化——现行视图请用不带 at 的检索" } else { "时点与现状一致" },
            },
        }))
    }).await;
    match r {
        Ok(Ok(v)) => Json(v),
        // Err(String)：memory.db 打开失败（原 {"error": ...} 形状保留）
        Ok(Err(e)) => Json(serde_json::json!({"error": e})),
        Err(e) => Json(serde_json::json!({"error": format!("联合回放工作线程异常: {e}")})),
    }
}
// ── E1a迁出（保持原有行为）──
pub(crate) async fn memories_list(axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String,String>>) -> Json<serde_json::Value> {
    // 双库装载段入 spawn_blocking
    let r = tokio::task::spawn_blocking(move || -> serde_json::Value {
        // kernel.db 打开失败降级错误 JSON（原 unwrap panic 断连）
        let Ok(conn) = kconn_or_err() else {
            return serde_json::json!({"error": "kernel.db 不可用"});
        };
        // 可选 space 过滤（缺省=不过滤，兼容旧调用）
        // ?space= 逗号多空间 IN 展开（单值 IN(?1) 与等值谓词同
        // 结果零变化；多值=recall_memory/memories_recent 经 /mcp dispatch 全授权集
        // 注入的消费端）
        let (sql, params): (String, Vec<String>) = match q.get("space")
            .map(|s| s.trim()).filter(|s| !s.is_empty()) {
            Some(sp) => {
                let spaces: Vec<String> = sp.split(',').map(str::trim)
                    .filter(|x| !x.is_empty()).map(str::to_string).collect();
                let ph = (0..spaces.len()).map(|i| format!("?{}", i + 1))
                    .collect::<Vec<_>>().join(",");
                (format!("SELECT id,title,type,importance,labels,status,content FROM memories WHERE space_id IN ({ph}) ORDER BY importance DESC, rowid DESC LIMIT 50"), spaces)
            }
            None => (String::from("SELECT id,title,type,importance,labels,status,content FROM memories ORDER BY importance DESC, rowid DESC LIMIT 50"), vec![]),
        };
        let mut stmt = conn
            .prepare(&sql)
            .unwrap();
        let mut rows: Vec<serde_json::Value> = stmt
            .query_map(rusqlite::params_from_iter(params.iter()), |r| {
                Ok(serde_json::json!({
                    "id": r.get::<_, String>(0)?,
                    "title": r.get::<_, String>(1)?,
                    "type": r.get::<_, String>(2)?,
                    "importance": r.get::<_, f64>(3)?,
                    "labels": r.get::<_, String>(4)?,
                    // R3-⑦（P2 三处假值）：created_at/claim_status 真值从真相源 memory.db
                    // 直读注入（下行 owner 注入同范式；kernel.db 镜像无此二列）；真相源
                    // 无值时留空不猜。links:0 硬编码假值删除——真值须跨库数 links 表，
                    // 成本高且无消费方依赖，删字段不谎报。
                    "created_at": "",
                    "status": r.get::<_, String>(5)?,
                    "content": r.get::<_, String>(6)?,
                    "claim_status": "", "owner": "local", "scope": "",
                }))
            })
            .unwrap()
            .flatten()
            .collect();
        // 二批·作者溯源 + R3-⑦ 真值注入：kernel.db 镜像无 owner/created_at/
        // claim_status/scope 列——从真相源 memory.db 直读（旧实现 owner 硬编码 local，
        // created_at 硬编码空串、claim_status 硬编码 asserted 均为假值）。
        // 降级序：5 列（含 scope）→ 4 列（缺 scope 夹具）→ owner-only（最精简夹具），
        // memory.db 不可开时空映射（字段留占位值，不谎报）。
        let mem_conn_opt = mem_db_raw().ok();
        let truth: std::collections::HashMap<String, (String, String, String, String)> = mem_conn_opt.as_ref()
            .and_then(|m| {
                m.prepare("SELECT id,COALESCE(created_at,''),COALESCE(owner,''),COALESCE(claim_status,''),COALESCE(scope,'') FROM memories").ok()
                    .or_else(|| m.prepare("SELECT id,COALESCE(created_at,''),COALESCE(owner,''),COALESCE(claim_status,''),'' FROM memories").ok())
                    .or_else(|| m.prepare("SELECT id,'',COALESCE(owner,''),'','' FROM memories").ok())
                    .and_then(|mut st| st.query_map([], |r| Ok((
                        r.get::<_, String>(0)?, r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?, r.get::<_, String>(3)?, r.get::<_, String>(4)?)))
                        .map(|it| it.filter_map(row_ok)
                            .map(|(id, c, o, cl, sc)| (id, (c, o, cl, sc))).collect::<std::collections::HashMap<_, _>>()).ok())
            })
            .unwrap_or_default();
        let source_kinds_opt: Option<std::collections::HashMap<String, String>> = mem_conn_opt.as_ref()
            .filter(|m| m.prepare("SELECT source_kind FROM memories WHERE 1=0").is_ok())
            .and_then(|m| {
                m.prepare("SELECT id, COALESCE(source_kind,'') FROM memories WHERE COALESCE(source_kind,'')!=''").ok()
                    .and_then(|mut st| st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                        .map(|it| it.filter_map(row_ok).collect::<std::collections::HashMap<_, _>>()).ok())
            });
        for r in rows.iter_mut() {
            if let Some(id) = r.get("id").and_then(|v| v.as_str()).map(String::from) {
                if let Some((created, owner, claim, scope)) = truth.get(&id) {
                    if !created.is_empty() { r["created_at"] = serde_json::json!(created); }
                    r["owner"] = serde_json::json!(owner); // owner 注入语义与旧实现一致（含空串覆盖）
                    if !claim.is_empty() { r["claim_status"] = serde_json::json!(claim); }
                    if !scope.is_empty() { r["scope"] = serde_json::json!(scope); }
                }
                if let Some(ref sk_map) = source_kinds_opt {
                    let sk = sk_map.get(&id).map(String::as_str).unwrap_or("");
                    r["source_kind"] = serde_json::json!(sk);
                    r["source_trust_rank"] = serde_json::json!(crate::memory::write::source_kind_trust_rank(sk));
                }
            }
        }
        serde_json::Value::Array(rows)
    }).await;
    Json(r.unwrap_or_else(|e| serde_json::json!({"error": format!("memories 列表工作线程异常: {e}")})))
}
// ── E1a迁出（保持原有行为）──
pub(crate) async fn stats_activity_api() -> Json<serde_json::Value> {
    // 聚合查询段入 spawn_blocking
    let v = tokio::task::spawn_blocking(|| -> serde_json::Value {
        let since = (chrono::Local::now() - chrono::Duration::days(91))
            .format("%Y-%m-%d").to_string();
        let mut days: std::collections::BTreeMap<String, [i64; 3]> = (0..=91)
            .filter_map(|i| chrono::Local::now().date_naive().checked_sub_days(chrono::Days::new(i)))
            .map(|d| (d.format("%Y-%m-%d").to_string(), [0, 0, 0]))
            .collect();
        // 检索次数（usage.db query_log，ts 即本地时间）
        if let Ok(uc) = Connection::open(kernel_db()) {
            if let Ok(mut st) = uc.prepare(
                "SELECT substr(ts,1,10) AS d, COUNT(*) FROM query_log WHERE ts>=?1 GROUP BY d") {
                if let Ok(it) = st.query_map([&since], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
                }) {
                    for (d, n) in it.flatten() {
                        if let Some(slot) = days.get_mut(&d) { slot[0] += n; }
                    }
                }
            }
        }
        let m = mem_db();
        // 新增记忆（created_at 为 UTC RFC3339，转本地日聚合）
        if let Ok(mut st) = m.prepare(
            "SELECT date(created_at,'localtime') AS d, COUNT(*) FROM memories \
             WHERE created_at>=?1 GROUP BY d") {
            if let Ok(it) = st.query_map([&since], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
            }) {
                for (d, n) in it.flatten() {
                    if let Some(slot) = days.get_mut(&d) { slot[1] += n; }
                }
            }
        }
        // Recent 3 distinct insights (content is JSON {kind,insight})
        let mut recent: Vec<serde_json::Value> = vec![];
        if let Ok(mut st) = m.prepare(
            "SELECT content FROM insights ORDER BY id DESC LIMIT 15") {
            if let Ok(it) = st.query_map([], |r| r.get::<_, String>(0)) {
                let raws: Vec<String> = it.flatten().collect();
                for v in crate::auth::select_distinct_insights(raws, 3) {
                    let Some(text) = v["insight"].as_str() else { continue };
                    recent.push(serde_json::json!({
                        "kind": v["kind"].as_str().unwrap_or("洞察"),
                        "text": text,
                    }));
                }
            }
        }
        // 入库语料（kernel.db chunks.date 本地日期，按文件去重）
        if let Ok(kc) = Connection::open(&kernel_db()) {
            if let Ok(mut st) = kc.prepare(
                "SELECT date, COUNT(DISTINCT file) FROM chunks WHERE date>=?1 GROUP BY date") {
                if let Ok(it) = st.query_map([&since], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
                }) {
                    for (d, n) in it.flatten() {
                        if let Some(slot) = days.get_mut(&d) { slot[2] += n; }
                    }
                }
            }
        }
        let series: Vec<serde_json::Value> = days.into_iter().map(|(d, c)| serde_json::json!({
            "date": d, "queries": c[0], "memories": c[1], "ingested": c[2]
        })).collect();
        serde_json::json!({"days": series, "recent_insights": recent})
    }).await
    .unwrap_or_else(|e| serde_json::json!({"error": format!("活动统计工作线程异常: {e}")}));
    Json(v)
}
// ── E1a迁出（保持原有行为）──
pub(crate) async fn stats_ledger_api() -> Json<serde_json::Value> {
    // 台账查询段入 spawn_blocking
    let v = tokio::task::spawn_blocking(|| -> serde_json::Value {
        let m = mem_db();
        let since30 = (chrono::Utc::now() - chrono::Duration::days(30))
            .format("%Y-%m-%dT%H:%M:%S").to_string();
        let total: i64 = m.query_row(
            "SELECT COUNT(*) FROM memories WHERE status='active'", [], |r| r.get(0)).unwrap_or(0);
        let added30: i64 = m.query_row(
            "SELECT COUNT(*) FROM memories WHERE status='active' AND created_at>=?1",
            [&since30], |r| r.get(0)).unwrap_or(0);
        let per_day = if added30 > 0 { added30 as f64 / 30.0 } else { 0.0 };
        // 按当前增速，现行集翻倍所需天数（增长率 g=per_day/total）
        let double_days = if added30 > 0 && total > 0 {
            let g = per_day / total as f64;
            if g > 0.0 { ((2.0f64).ln() / (1.0 + g).ln()).ceil() as i64 } else { 0 }
        } else { 0 };
        let (c_archived, c_unverified, c_corroborated, c_asserted, c_superseded): (i64, i64, i64, i64, i64) = (
            m.query_row("SELECT COUNT(*) FROM memories WHERE status='archived'", [], |r| r.get(0)).unwrap_or(0),
            m.query_row("SELECT COUNT(*) FROM memories WHERE status='active' AND claim_status='unverified'", [], |r| r.get(0)).unwrap_or(0),
            m.query_row("SELECT COUNT(*) FROM memories WHERE status='active' AND claim_status='corroborated'", [], |r| r.get(0)).unwrap_or(0),
            m.query_row("SELECT COUNT(*) FROM memories WHERE status='active' AND claim_status='asserted'", [], |r| r.get(0)).unwrap_or(0),
            m.query_row("SELECT COUNT(*) FROM memories WHERE status='superseded'", [], |r| r.get(0)).unwrap_or(0),
        );
        let (c_flags, c_followup): (i64, i64) = (
            m.query_row("SELECT COUNT(*) FROM flags WHERE status='open'", [], |r| r.get(0)).unwrap_or(0),
            m.query_row("SELECT COUNT(*) FROM memories WHERE status='active' AND follow_up_at!=''", [], |r| r.get(0)).unwrap_or(0),
        );
        let c_pending: i64 = m.query_row("SELECT COUNT(*) FROM pending", [], |r| r.get(0)).unwrap_or(0);
        let classes = serde_json::json!([
            {"key": "asserted", "label": "已断言", "count": c_asserted},
            {"key": "unverified", "label": "待验证声明", "count": c_unverified},
            {"key": "flags", "label": "待处理标记", "count": c_flags},
            {"key": "pending", "label": "提炼候选", "count": c_pending},
            {"key": "followup", "label": "跟进中", "count": c_followup},
            {"key": "archived", "label": "已归档", "count": c_archived},
            {"key": "superseded", "label": "已被取代", "count": c_superseded},
        ]);
        serde_json::json!({
            "total": total, "added30": added30,
            "per_day": (per_day * 100.0).round() / 100.0,
            "double_days": double_days,
            "corroborated": c_corroborated,
            "classes": classes,
        })
    }).await
    .unwrap_or_else(|e| serde_json::json!({"error": format!("台账工作线程异常: {e}")}));
    Json(v)
}
// ── E1a迁出（保持原有行为）──
pub(crate) async fn stats_jobs_api() -> Json<serde_json::Value> {
    // 任务台账查询段入 spawn_blocking
    let v = tokio::task::spawn_blocking(|| -> serde_json::Value {
        let Some(q) = queue_conn() else {
            return serde_json::json!({"runs": [], "budget": {"cap": llm_budget_cap(), "used": 0}});
        };
        let since14 = (chrono::Utc::now() - chrono::Duration::days(14))
            .format("%Y-%m-%d").to_string();
        let runs: Vec<serde_json::Value> = q.prepare(
                "SELECT job_id, kind, day, llm_calls, tokens, gate, gate_ok, started_at, finished_at, models \
                 FROM job_runs WHERE day>=?1 ORDER BY id DESC LIMIT 200")
            .and_then(|mut st| st.query_map([&since14], |r| {
                Ok(serde_json::json!({
                    "job_id": r.get::<_, i64>(0)?, "kind": r.get::<_, String>(1)?,
                    "day": r.get::<_, String>(2)?, "llm_calls": r.get::<_, i64>(3)?,
                    "tokens": r.get::<_, i64>(4)?, "gate": r.get::<_, String>(5)?,
                    "gate_ok": r.get::<_, i64>(6)?, "started_at": r.get::<_, String>(7)?,
                    "finished_at": r.get::<_, String>(8)?, "models": r.get::<_, String>(9)?,
                }))
            }).map(|it| it.filter_map(row_ok).collect()))
            .unwrap_or_default();
        serde_json::json!({
            "runs": runs,
            "budget": {"cap": llm_budget_cap(), "used": llm_day_calls()},
        })
    }).await
    .unwrap_or_else(|e| serde_json::json!({"error": format!("任务台账工作线程异常: {e}")}));
    Json(v)
}
// ── E1a迁出（保持原有行为）──
pub(crate) async fn stats_governance_api() -> Json<serde_json::Value> {
    // 治理聚合查询段入 spawn_blocking
    let v = tokio::task::spawn_blocking(|| -> serde_json::Value {
        let m = mem_db();
        let backlog_flags: i64 = m.query_row(
            "SELECT COUNT(*) FROM flags WHERE status='open'", [], |r| r.get(0)).unwrap_or(0);
        // pending 真相源是 kernel.db（memory.db 无表恒 0，与同页 health_metrics 打架）
        let pending_n: i64 = Connection::open(kernel_db()).ok()
            .map(|k| { ensure_pending(&k);
                k.query_row("SELECT COUNT(*) FROM pending", [], |r| r.get::<_, i64>(0)).unwrap_or(0) })
            .unwrap_or(0);
        let by_kind = |k: &str| m.query_row(
            "SELECT COUNT(*) FROM flags WHERE status='open' AND kind=?", [k], |r| r.get(0)).unwrap_or(0);
        let (c_contra, c_stale, c_prov): (i64, i64, i64) =
            (by_kind("contradiction"), by_kind("stale"), by_kind("provenance"));
        let backlog = backlog_flags + pending_n;
        let since30 = (chrono::Utc::now() - chrono::Duration::days(30))
            .format("%Y-%m-%dT%H:%M:%S").to_string();
        let since7 = (chrono::Utc::now() - chrono::Duration::days(7))
            .format("%Y-%m-%dT%H:%M:%S").to_string();
        let active_total: i64 = m.query_row(
            "SELECT COUNT(*) FROM memories WHERE status='active'", [], |r| r.get(0)).unwrap_or(0);
        let new30: i64 = m.query_row(
            "SELECT COUNT(*) FROM memories WHERE status='active' AND created_at>=?1", [&since30], |r| r.get(0)).unwrap_or(0);
        let new7: i64 = m.query_row(
            "SELECT COUNT(*) FROM memories WHERE status='active' AND created_at>=?1", [&since7], |r| r.get(0)).unwrap_or(0);
        let per_day30 = new30 as f64 / 30.0;
        let per_day7 = new7 as f64 / 7.0;
        // 限额公式（注释即规格）：日限额 = ⌈积压/30天清零 + 增速×0.5⌉，钳位 [36, 216]
        let daily_limit = gov_daily_limit(backlog, per_day30);
        let days_to_clear = if daily_limit > 0 {
            (backlog as f64 / daily_limit as f64).ceil() as i64 } else { 0 };
        let capacity_margin = daily_limit - per_day30.ceil() as i64;
        let growth_pressure = if per_day30 > 0.0 && per_day7 > per_day30 * 1.5 { "accelerating" }
            else if per_day30 > 0.0 { "keeping_up" } else { "flat" };
        let double_days = if new30 > 0 && active_total > 0 {
            let g = per_day30 / active_total as f64;
            if g > 0.0 { ((2.0f64).ln() / (1.0 + g).ln()).ceil() as i64 } else { 0 }
        } else { 0 };
        let (used, cap) = (llm_day_calls(), llm_budget_cap());
        let since7d = (chrono::Utc::now() - chrono::Duration::days(7)).format("%Y-%m-%d").to_string();
        let degraded7: i64 = queue_conn().and_then(|q| q.query_row(
            "SELECT COUNT(*) FROM job_runs WHERE gate_ok=0 AND day>=?1", [&since7d], |r| r.get::<_, i64>(0)).ok()
        ).unwrap_or(0);
        serde_json::json!({
            "backlog": backlog, "flags_open": backlog_flags, "pending": pending_n,
            "contradiction": c_contra, "stale": c_stale, "provenance": c_prov,
            "per_day_new": (per_day30 * 100.0).round() / 100.0,
            "daily_limit": daily_limit, "days_to_clear": days_to_clear,
            "capacity_margin": capacity_margin, "growth_pressure": growth_pressure,
            "days_to_double": double_days,
            "llm_budget": {"cap": cap, "used": used},
            "degraded_jobs_7d": degraded7,
        })
    }).await
    .unwrap_or_else(|e| serde_json::json!({"error": format!("治理统计工作线程异常: {e}")}));
    Json(v)
}
// ── E1a迁出（保持原有行为）──
pub(crate) async fn stats_embed_cache_api() -> Json<serde_json::Value> {
    let s = embed_query_stats().lock().unwrap_or_else(|e| e.into_inner()).to_json();
    Json(s)
}
// ── E1a迁出（保持原有行为）──
// /api/stats 在 identity_api_allowed GET 白名单内（GUI 客户端
// 模式身份 key 可达）——与 /mcp kg_stats 工具同口径：身份下剥除六项跨空间聚合计数
// （memories/entities/relations/corpus_files/crystals/open_flags，聚合口径跨空间且
// 无空间归属列可过滤），保留 queries/llm/backend/version 纯全局运维数字（GUI 仪表
// 盘 LLM 预算面照常）。裁剪键清单与 mcp_tools:ops_face_identity_trim 单源同函数，
// 防两端口径漂移；root/本机（identity_principal_of=None）响应零变化（兼容锚）。
pub(crate) async fn stats_api(headers: axum::http::HeaderMap, uri: axum::http::Uri)
    -> Json<serde_json::Value> {
    // 三库计数段入 spawn_blocking
    let v = tokio::task::spawn_blocking(|| -> serde_json::Value {
        // kernel.db 打开失败降级错误 JSON（原 unwrap panic 断连）
        let Ok(conn) = kconn_or_err() else {
            return serde_json::json!({"error": "kernel.db 不可用"});
        };
        let m: i64 = conn.query_row("SELECT COUNT(*) FROM memories", [], |r| r.get(0)).unwrap();
        let e: i64 = conn.query_row("SELECT COUNT(*) FROM kg_entities", [], |r| r.get(0)).unwrap();        let rel: i64 = conn.query_row("SELECT COUNT(*) FROM kg_relations", [], |r| r.get(0)).unwrap();
        // 假值卡片修复：补齐前端消费的计数器（口径对齐旧 API）
        let corpus_files: i64 = conn.query_row(
            "SELECT COUNT(DISTINCT file) FROM chunks", [], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
        let detail = mem_db();
        let crystals: i64 = detail.query_row(
            "SELECT COUNT(*) FROM crystals", [], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
        let open_flags: i64 = detail.query_row(
            "SELECT COUNT(*) FROM flags WHERE status='open'", [], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
        // usage.db 为生产线权威库，只读
        let (queries, month_tokens, today_tokens) = Connection::open(kernel_db())
            .map(|uc| {
                let since30 = (chrono::Local::now() - chrono::Duration::days(30))
                    .format("%Y-%m-%dT%H:%M:%S").to_string();
                let month = chrono::Local::now().format("%Y-%m-01T00:00:00").to_string();
                let today = chrono::Local::now().format("%Y-%m-%dT00:00:00").to_string();
                let q: i64 = uc.query_row(
                    "SELECT COUNT(*) FROM query_log WHERE ts>=?", [&since30], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
                let sum_since = |since: &str| -> i64 { uc.query_row(
                    "SELECT COALESCE(SUM(tokens_in+tokens_out),0) FROM llm_usage WHERE ts>=?",
                    [since], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0) };
                (q, sum_since(&month), sum_since(&today))
            }).unwrap_or((0, 0, 0));
        let lim = read_config();
        let monthly_limit = lim.get("monthly_token_limit").and_then(|v| v.as_i64()).unwrap_or(20_000_000);
        let daily_limit = lim.get("daily_token_limit").and_then(|v| v.as_i64()).unwrap_or(0);
        let pct = if monthly_limit > 0 { month_tokens * 100 / monthly_limit } else { 0 };
        serde_json::json!({"memories": m, "entities": e, "relations": rel,
            "corpus_files": corpus_files, "crystals": crystals, "open_flags": open_flags,
            "queries": queries,
            "llm": {"month_tokens": month_tokens, "today_tokens": today_tokens,
                    "monthly_limit": monthly_limit, "daily_limit": daily_limit, "pct": pct},
            "backend": "rust-kernel", "version": "v7-1"})
    }).await
    .unwrap_or_else(|e| serde_json::json!({"error": format!("总览统计工作线程异常: {e}")}));
    // 身份下运维面裁剪（与 /mcp kg_stats 同口径单源函数）
    let mut v = v;
    if identity_principal_of(&headers, &uri).is_some() {
        crate::mcp_tools::ops_face_identity_trim("kg_stats", &mut v);
    }
    Json(v)
}
// ── E1a迁出（保持原有行为）──
pub(crate) async fn entity_detail_api(
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Json<serde_json::Value> {
    let name = q.get("name").cloned().unwrap_or_default();
    // 实体详情段（kernel.db 开库+派生表+共现/wiki 读）入
    // spawn_blocking。被调 entity_detail 同步函数本体不动。
    let v = tokio::task::spawn_blocking(move || entity_detail(&name)).await
        .unwrap_or_else(|e| serde_json::json!({"error": format!("实体详情工作线程异常: {e}")}));
    Json(v)
}
// ── E1a迁出（保持原有行为）──
pub(crate) async fn object_resolve_api(
    headers: axum::http::HeaderMap,
    req_uri: axum::http::Uri,
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let raw = q.get("uri").map(String::as_str).unwrap_or("");
    let uri = match parse_mem_uri(raw) {
        Ok(uri) => uri,
        Err(error) => return (
            axum::http::StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": error, "uri": raw})),
        ).into_response(),
    };
    // 身份 key 的对象解析收口——
    // Memory 按授权空间校验（space_id）；Entity 为全局结构（auth.rs 已知边界同口径）放行；
    // Wiki/Crystal 自放行清单移除——两者为跨空间全局层
    // （wiki 页文件/crystals 表均无空间维度，正文聚合全库记忆），身份 key 定性拒
    // （黑盒观测表明resolve Wiki kind 全文外泄）；与 wiki_read/crystal_detail 端点守卫、
    // MCP 面 wiki_read 移入 UNSUPPORTED 同语义。
    // Artifact/Skill/Thread/Source 拒（Artifact 无空间维度同语料定性；Thread/Source
    // 是语料正文—— 已定性身份不可见；Skill 是管理面内容）
    // P Plan（演化计划）入支持面——agent_plans 源身份拒（agent
    // 自动化运维面，与 queue 族同语义），403 文案与 Wiki/Crystal 同款可读口径。
    // Plan 第二源 adjudication_plans 有空间语义（挂靠
    // mem_a/mem_b 双记忆），入白名单走行级校验（闭包内按 detail.source 分源：agent 源
    // 维持身份拒；adjudication 源与 I3 adjudicate_plans 列表同口径——双侧记忆空间 ∈
    // 授权集放行，查无行按不可见 403 治理面）；Pending 同为第三形态（行 space_id ∈
    // 授权集，I3 pending_resolve 同口径）。行级校验须查库，故置于下方闭包内。
    // 身份守卫留闭包外（纯读身份）；多库解析+空间校验段入
    // spawn_blocking。被调 resolve_mem_object 同步函数本体不动。
    let scope = identity_principal_of(&headers, &req_uri);
    if let Some(_p) = &scope {
        let allowed_kinds = matches!(uri.kind,
            MemObjectKind::Memory | MemObjectKind::Entity
            | MemObjectKind::Pending | MemObjectKind::Plan);
        if !allowed_kinds {
            return (axum::http::StatusCode::FORBIDDEN,
                Json(serde_json::json!({"error":
                    "该身份密钥无权解析此类对象（语料/产物/技能/wiki/结晶为跨空间全局层）"}))).into_response();
        }
    }
    let raw = raw.to_string();
    let raw_for_closure = raw.clone();
    let r = tokio::task::spawn_blocking(move || -> axum::response::Response {
        let raw = &raw_for_closure;
        match resolve_mem_object(&uri) {
            Ok(Some(value)) => {
                if let (Some(p), MemObjectKind::Memory) = (&scope, uri.kind) {
                    let sid = value["object"]["space_id"].as_str().unwrap_or("default");
                    let conn = mem_db();
                    if !p.spaces.iter().any(|s| s == sid) && space_sharing(&conn, sid) != "shared" {
                        return (axum::http::StatusCode::FORBIDDEN,
                            Json(serde_json::json!({"error": "该记忆不在你的可访问空间"}))).into_response();
                    }
                }
                // Pending/Plan 行级身份校验（须查行/分源，
                // 故在闭包内；root/本机 scope=None 直过）
                if let Some(p) = &scope {
                    match uri.kind {
                        // Pending 第三形态：行 space_id ∈ 授权集（I3 pending_resolve
                        // 同口径从严——不套用读面 shared 例外，与 list_pending_scoped
                        // IN 过滤一致）；越权 403，拒绝体只带文案不带行内容
                        MemObjectKind::Pending => {
                            let sid = value["object"]["space_id"].as_str().unwrap_or("default");
                            if !p.spaces.iter().any(|s| s == sid) {
                                return (axum::http::StatusCode::FORBIDDEN,
                                    Json(serde_json::json!({"error":
                                        "该待确认条目不在你的可访问空间（治理面）"}))).into_response();
                            }
                        }
                        // Plan 分源判别（detail.source 由 resolve_mem_object 标记）：
                        // agent 源=运维面身份拒（P 票文案原样保持）；adjudication 源=
                        // mem_a/mem_b 双侧空间 ∈ 授权集（I3 列表同口径），查无行
                        // （mem_*_space=null，无法证明归属）按不可见同拒——与列表
                        // 「隐藏整行」对齐取 403 治理面统一文案
                        MemObjectKind::Plan => {
                            if value["detail"]["source"].as_str() == Some("agent") {
                                return (axum::http::StatusCode::FORBIDDEN,
                                    Json(serde_json::json!({"error":
                                        "演化计划为 agent 自动化运维面，身份 key 不可用，请用本机/root 形态"}))).into_response();
                            }
                            let sa = value["detail"]["mem_a_space"].as_str();
                            let sb = value["detail"]["mem_b_space"].as_str();
                            let reachable = match (sa, sb) {
                                (Some(sa), Some(sb)) => {
                                    p.spaces.iter().any(|s| s == sa)
                                        && p.spaces.iter().any(|s| s == sb)
                                }
                                _ => false,
                            };
                            if !reachable {
                                return (axum::http::StatusCode::FORBIDDEN,
                                    Json(serde_json::json!({"error":
                                        "该审裁计划涉及的记忆不在你的可访问空间（治理面）"}))).into_response();
                            }
                        }
                        _ => {}
                    }
                }
                Json(value).into_response()
            }
            Ok(None) => {
                // 404 留 uri 现场——访问日志只记路径不记 query，排障无从定位是
                // 哪个引用悬挂。
                // 文案中文化（原英文 "object not found" 与全 API 面中文口径
                // 不一致；历史引用悬挂属正常数据态，文案明示「已删除」语义）
                log_event("warn", "resolve", &format!("对象不存在或已删除（引用悬挂）: {raw}"));
                (
                    axum::http::StatusCode::NOT_FOUND,
                    Json(serde_json::json!({"error": format!("对象不存在或已删除（引用悬挂）：{raw}"), "uri": raw})),
                ).into_response()
            }
            Err(error) => (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": error, "uri": raw})),
            ).into_response(),
        }
    }).await;
    // JoinError（闭包 panic）：旧形态 panic 直接断连；降级 500 JSON 可诊断可重试（X1 先例）
    r.unwrap_or_else(|e| {
        log_event("error", "resolve", &format!("对象解析工作线程异常: {e}"));
        (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": format!("对象解析工作线程异常: {e}"), "uri": raw})))
            .into_response()
    })
}
// ── E1a迁出（保持原有行为）──
// wiki 页清单为跨空间全局层（与 wiki_read 修2 同语义）——
// 身份 key 定性拒。/mcp 面由 wiki_list 移入 SPACE_UNSUPPORTED_TOOLS 拒；本守卫为
// HTTP 直连纵深防御（identity_api_allowed 白名单本就不含 /api/wiki_list，防未来
// 白名单误放行）。root/本机（identity_principal_of=None）保持原有行为（兼容锚）。
pub(crate) async fn wiki_list_api(headers: axum::http::HeaderMap, uri: axum::http::Uri)
    -> axum::response::Response {
    use axum::response::IntoResponse;
    if identity_principal_of(&headers, &uri).is_some() {
        return (axum::http::StatusCode::FORBIDDEN,
            Json(serde_json::json!({"error":
                "wiki 清单为跨空间全局层，身份 key 不可用，请用本机/root 形态"}))).into_response();
    }
    // wiki 目录扫描（双目录文件 IO+metadata）入 spawn_blocking
    // 。被调 wiki_list 同步函数本体不动。
    let rows = tokio::task::spawn_blocking(wiki_list).await
        .unwrap_or_else(|e| vec![serde_json::json!({"error": format!("wiki 清单工作线程异常: {e}")})]);
    Json(serde_json::Value::Array(rows)).into_response()
}
// ── E1a迁出（保持原有行为）──
// （，评审 ）：空间收口双通道——身份 key 直连经 api_space_gate
// 校验/注入（claims_check_api 同款）；/mcp 身份经 SPACE_SCOPED_TOOLS 注入 space
// 查询参数（mcp space_gate 已校验白名单）；root/本地不带 space=全库（兼容旧调用）。
pub(crate) async fn pending_api(
    headers: axum::http::HeaderMap, uri: axum::http::Uri,
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Json<serde_json::Value> {
    let req_space = q.get("space").map(|s| s.trim()).unwrap_or("").to_string();
    // 身份解析/空间闸留闭包外（纯读身份配置，X1 memories_asof 先例）；（
    // ）：kernel.db pending 查询段（list_pending*/ensure_pending）入 spawn_blocking
    // 。被调同步函数本体不动；空间值随闭包传参（无 thread_local 依赖）。
    match identity_principal_of(&headers, &uri) {
        Some(pr) => {
            // 多空间闸——缺省=授权集整集（同现行）；显式经
            // api_space_gate_multi 逐段校验（单值路径同结果零变化，逗号多空间新入口）
            let spaces: Vec<String> = match api_space_gate_multi(&req_space, &pr.spaces) {
                Ok(v) => v,
                Err(e) => return Json(serde_json::json!({"error": e})),
            };
            let v = tokio::task::spawn_blocking(move || {
                serde_json::Value::Array(list_pending_scoped(20, &spaces))
            }).await
            .unwrap_or_else(|e| serde_json::json!({"error": format!("待确认清单工作线程异常: {e}")}));
            Json(v)
        }
        None => {
            // /mcp 身份调用的内部分发用机器令牌（Cli 凭据）→ 此分支
            // identity_principal_of 为 None——原实现直接全库 list_pending(20)，把 dispatch 层
            // 注入的 space 参数丢弃。与 flags_api 的
            // None 回落口径对齐：显式 space 参数仍收口。
            // space 逗号拆段收口（dispatch G4 起注入全授权集逗号串；root 单值
            // 零变化，多值为自限新入口；缺省全库零变化锚）。
            let req_spaces: Vec<String> = req_space.split(',').map(str::trim)
                .filter(|s| !s.is_empty()).map(str::to_string).collect();
            let v = tokio::task::spawn_blocking(move || {
                if req_spaces.is_empty() {
                    serde_json::Value::Array(list_pending(20))
                } else {
                    serde_json::Value::Array(list_pending_scoped(20, &req_spaces))
                }
            }).await
            .unwrap_or_else(|e| serde_json::json!({"error": format!("待确认清单工作线程异常: {e}")}));
            Json(v)
        }
    }
}
// ── E1a迁出（保持原有行为）──
pub(crate) async fn intelligence_api(
    axum::extract::Query(_q): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Json<serde_json::Value> {
    Json(intelligence_all())
}
// ── E1a迁出（保持原有行为）──
pub(crate) async fn intelligence_post(Json(body): Json<serde_json::Value>) -> Json<serde_json::Value> {
    // config 写+审计入 spawn_blocking。
    // 事务边界：无 DB 事务——config.json 单文件写+单行 audit INSERT；闭包内纯同步。
    let v = tokio::task::spawn_blocking(move || -> serde_json::Value {
        let out = intelligence_set(&body);
        // L2 操作审计：后台智能开关保存（只记键名，不记值）
        let keys: Vec<String> = body.as_object().map(|o| o.keys().cloned().collect()).unwrap_or_default();
        audit("config.intelligence", "config.json", &serde_json::json!({"keys": keys}).to_string());
        out
    }).await
    .unwrap_or_else(|e| serde_json::json!({"ok": false, "error": format!("智能开关保存工作线程异常: {e}")}));
    Json(v)
}
// ── E1a迁出（保持原有行为）──
pub(crate) async fn config_api() -> Json<serde_json::Value> {
    let mut cfg = read_config();
    if let Some(obj) = cfg.as_object_mut() {
        if obj.get("ui_locale").map(|v| v.is_null()).unwrap_or(true) {
            obj.insert("ui_locale".into(), serde_json::json!("auto"));
        }
        if obj.get("content_language").map(|v| v.is_null()).unwrap_or(true) {
            obj.insert("content_language".into(), serde_json::json!("auto"));
        }
    }
    Json(cfg)
}
// ── E1a迁出（保持原有行为）──
pub(crate) async fn config_post(Json(mut body): Json<serde_json::Value>) -> Json<serde_json::Value> {
    // 空对象拒绝写入（防误清生产配置）
    if body.as_object().map(|o| o.is_empty()).unwrap_or(true) {
        return Json(crate::api_err::err_json("EMPTY_CONFIG", "config is empty, write rejected"));
    }
    if let Some(obj) = body.as_object_mut() {
        obj.remove("_quota");
        if let Some(v) = obj.get("ui_locale") {
            let valid = v.as_str().and_then(parse_ui_locale).is_some();
            if !valid {
                return Json(crate::api_err::err_json("INVALID_LOCALE", "invalid ui_locale"));
            }
        }
        if let Some(v) = obj.get("content_language") {
            let valid = v.as_str().and_then(parse_content_language).is_some();
            if !valid {
                return Json(crate::api_err::err_json("INVALID_CONTENT_LANGUAGE", "invalid content_language"));
            }
        }
    }
    // config 写+审计+llm.json 限颔回写入 spawn_blocking。
    // 事务边界：无 DB 事务——config.json/llm.json 两文件原子写+单行 audit INSERT；闭包内纯同步。
    let v = tokio::task::spawn_blocking(move || -> serde_json::Value {
        let mut cfg = read_config();
        let keys: Vec<String> = body.as_object().map(|o| o.keys().cloned().collect()).unwrap_or_default();
        if let (Some(dst), Some(src)) = (cfg.as_object_mut(), body.as_object()) {
            for (k, v) in src {
                dst.insert(k.clone(), v.clone());
            }
            write_config(&cfg);
        } else {
            write_config(&body);
        }
        // L2 操作审计：设置保存（只记键名清单，不记值——值可能含敏感配置）
        audit("config.save", "config.json", &serde_json::json!({"keys": keys}).to_string());
        // LLM 限额同步写回 llm.json（沿旧联动）
        if let Some(limit) = body["monthly_token_limit"].as_i64() {
            if let Ok(t) = std::fs::read_to_string(data_file("llm.json")) {
                if let Ok(mut v) = serde_json::from_str::<serde_json::Value>(&t) {
                    v["monthly_token_limit"] = limit.into();
                    // 原子落盘（同 llm_config_post；失败留痕不静默）
                    let _ = atomic_write_sync(&data_file("llm.json"),
                        serde_json::to_string_pretty(&v).unwrap_or_default().as_bytes())
                        .inspect_err(|e| log_event("warn", "config", &format!("llm.json 限颔回写失败: {e}")));
                }
            }
        }
        serde_json::json!({"ok": true})
    }).await
    .unwrap_or_else(|e| crate::api_err::err_json("SAVE_FAILED", format!("failed to save config: {e}")));
    Json(v)
}
// ── E1a迁出（保持原有行为）──
pub(crate) async fn runtime_log_api(axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String,String>>) -> Json<serde_json::Value> {
    let lines: usize = q.get("lines").and_then(|v| v.parse().ok()).unwrap_or(500).clamp(50, 5000);
    let level = q.get("level").cloned().unwrap_or_default();
    let scope = q.get("scope").cloned().unwrap_or_default().to_lowercase();
    // kernel.log 全文读+过滤入 spawn_blocking
    // 日志文件可达 10MB 轮转上限，全文读不占 tokio worker。响应形状逐字保留。
    let v = tokio::task::spawn_blocking(move || -> serde_json::Value {
        let raw = std::fs::read_to_string(log_file_path()).unwrap_or_default();
        let mut out: Vec<serde_json::Value> = vec![];
        for line in raw.lines().rev().take(lines * 3) {
            let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else { continue };
            if !level.is_empty() && v["level"].as_str() != Some(level.as_str()) { continue }
            if !scope.is_empty() && !v["scope"].as_str().unwrap_or("").to_lowercase().contains(&scope) { continue }
            out.push(v);
            if out.len() >= lines { break }
        }
        serde_json::json!({"lines": out, "total_file_lines": raw.lines().count()})
    }).await
    .unwrap_or_else(|e| serde_json::json!({"error": format!("运行日志工作线程异常: {e}")}));
    Json(v)
}
// ── E1a迁出（保持原有行为）──
pub(crate) async fn audit_log_api(axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String,String>>) -> Json<serde_json::Value> {
    let limit: i64 = q.get("limit").and_then(|v| v.parse().ok()).unwrap_or(50);
    // 审计查询段入 spawn_blocking
    let v = tokio::task::spawn_blocking(move || -> serde_json::Value {
        let conn = mem_db();
        let mut sql = String::from(
            "SELECT ts,user,action,target_id,details FROM audit_log");
        let mut conds: Vec<String> = vec![];
        if q.contains_key("user") { conds.push(format!("user='{}'", q["user"].replace('\'', "''"))); }
        if q.contains_key("action") { conds.push(format!("action='{}'", q["action"].replace('\'', "''"))); }
        if !conds.is_empty() { sql.push_str(&format!(" WHERE {}", conds.join(" AND "))); }
        sql.push_str(&format!(" ORDER BY id DESC LIMIT {limit}"));
        let mut stmt = match conn.prepare(&sql) { Ok(s) => s, Err(_) =>
            return serde_json::json!([]) };
        let rows: Vec<serde_json::Value> = stmt.query_map([], |r| {
            Ok(serde_json::json!({"ts": r.get::<_,String>(0)?, "user": r.get::<_,String>(1)?,
                "action": r.get::<_,String>(2)?, "target_id": r.get::<_,String>(3)?,
                "details": r.get::<_,String>(4)?}))
        }).unwrap().flatten().collect();
        serde_json::Value::Array(rows)
    }).await
    .unwrap_or_else(|e| serde_json::json!({"error": format!("审计日志工作线程异常: {e}")}));
    Json(v)
}
// ── E1a迁出（保持原有行为）──
pub(crate) async fn kernel_log_api(axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String,String>>) -> Json<serde_json::Value> {
    let level = q.get("level").map(|s| s.trim()).unwrap_or("").to_string();
    let kw = q.get("q").map(|s| s.trim()).unwrap_or("").to_string();
    let tail: usize = q.get("tail").and_then(|v| v.parse().ok()).unwrap_or(200).min(5000);
    // kernel.log 双代文件尾读入 spawn_blocking。
    // 被调 kernel_log_tail 同步函数本体不动。
    let v = tokio::task::spawn_blocking(move || {
        serde_json::json!(kernel_log_tail(&log_file_path(), &level, &kw, tail))
    }).await
    .unwrap_or_else(|e| serde_json::json!({"error": format!("内核日志工作线程异常: {e}")}));
    Json(v)
}
// ── E1a迁出（保持原有行为）──
pub(crate) async fn client_log_api(axum::extract::ConnectInfo(addr): axum::extract::ConnectInfo<std::net::SocketAddr>,
                        headers: axum::http::HeaderMap,
                        Json(body): Json<serde_json::Value>) -> Json<serde_json::Value> {
    let now_ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64).unwrap_or(0);
    // 键=远端 ip（不含 port：同源重连端口会变，限频语义按源地址分桶）
    // 反代/隧道形态下 ConnectInfo 全是代理 IP（分桶塌缩回全局单桶）——
    // 有 X-Forwarded-For 取首跳为源键，无 XFF（本地直连/默认 bind）回落连接 IP。
    let key = headers.get("x-forwarded-for").and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(',').next()).map(|s| s.trim().to_string())
        .unwrap_or_else(|| addr.ip().to_string());
    let allow = {
        let mut map = CLIENT_LOG_LAST.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
            .lock().unwrap_or_else(|e| e.into_inner());
        client_log_rate_allow(&mut map, &key, now_ms)
    };
    if !allow {
        return Json(serde_json::json!({"ok": true, "skipped": true}));
    }
    let msg: String = body["msg"].as_str().unwrap_or_default().chars().take(2000).collect();
    let scope = body["scope"].as_str().unwrap_or("client").trim().to_string();
    // 日志落盘段入 spawn_blocking（ 模式；限频内存判定
    // 留闭包外——锁内只许内存操作）。事务边界：无 DB 事务——kernel.log 文件追加。
    let v = tokio::task::spawn_blocking(move || -> serde_json::Value {
        log_event("client", &scope, &msg);
        serde_json::json!({"ok": true})
    }).await
    .unwrap_or_else(|e| serde_json::json!({"ok": false, "error": format!("日志落盘工作线程异常: {e}")}));
    Json(v)
}
// ── E1a迁出（保持原有行为）──
pub(crate) async fn graph_insight_hist_api() -> Json<serde_json::Value> {
    // 洞察历史查询段入 spawn_blocking
    let v = tokio::task::spawn_blocking(|| -> serde_json::Value {
        let conn = mem_db();
        let Ok(mut stmt) = conn.prepare(
            "SELECT id,title,insight,entities,created_at FROM graph_insights ORDER BY id DESC LIMIT 8")
        else { return serde_json::json!([]) };
        let rows: Vec<serde_json::Value> = stmt.query_map([], |r| {
            Ok(serde_json::json!({"id": r.get::<_,i64>(0)?, "title": r.get::<_,String>(1)?,
                "insight": r.get::<_,String>(2)?, "entities": r.get::<_,String>(3)?,
                "created_at": r.get::<_,String>(4)?}))
        }).unwrap().flatten().collect();
        serde_json::Value::Array(rows)
    }).await
    .unwrap_or_else(|e| serde_json::json!({"error": format!("洞察历史工作线程异常: {e}")}));
    Json(v)
}
// ── E1a迁出（保持原有行为）──
pub(crate) async fn bg_features_api() -> Json<serde_json::Value> {
    // 开关默认值与文案对齐 旧版实现；当前值读 config.json 的 intelligence 段
    const DEFAULTS: &[(&str, bool, &str, &str)] = &[
        ("background_intelligence", true, "后台智能", "总开关，关闭后所有后台任务停止"),
        ("daily_briefing", true, "每日简报", "每天定时生成工作记忆简报"),
        ("kg_extraction", true, "实体关系抽取", "从记忆中提取实体和关系构建图谱"),
        ("community_detection", true, "社区检测", "定期发现知识主题簇"),
        ("evolves_detection", true, "演化检测", "检测记忆间的取代/增补/矛盾关系"),
        ("crystallization", true, "知识结晶", "相关记忆自动综合为知识文章"),
        ("insight_detection", true, "洞察检测", "发现跨域关联/重复决策/知识空白"),
        ("thread_summaries", true, "会话摘要", "上传会话后自动生成轻量摘要"),
        ("working_memory_refresh", true, "工作记忆刷新", "简报内容随新知识更新"),
        ("community_ai_summaries", false, "社区AI摘要", "为每个主题簇生成AI摘要（耗LLM配额）"),
        ("decay_score_refresh", false, "衰减分刷新", "定期重算所有记忆的重要性衰减"),
        ("memory_health_review", true, "记忆健康审查", "过期/矛盾记忆进待处理队列"),
        ("memory_compaction", false, "记忆压缩", "合并相似旧记忆，释放存储空间"),
    ];
    let intel = read_config()["intelligence"].as_object().cloned()
        .unwrap_or_default();
    let mut out = serde_json::Map::new();
    for (k, def, label, desc) in DEFAULTS {
        let value = intel.get(*k).and_then(|v| v.as_bool()).unwrap_or(*def);
        out.insert(k.to_string(), serde_json::json!(
            {"value": value, "label": label, "description": desc}));
    }
    Json(serde_json::Value::Object(out))
}
// ── E1a迁出（保持原有行为）──
pub(crate) async fn queue_status_api() -> Json<serde_json::Value> {
    // 萃取队列查询段入 spawn_blocking
    let v = tokio::task::spawn_blocking(|| -> serde_json::Value {
        // extraction_queue 在 memory.db（与 async_infra 同库）；表缺失按全零降级
        let conn = mem_db();
        let mut stats = serde_json::Map::new();
        let mut total: i64 = 0;
        for st in ["pending", "processing", "done", "failed"] {
            let n: i64 = conn.query_row(
                &format!("SELECT count(*) FROM extraction_queue WHERE status='{st}'"),
                [], |r| r.get(0)).unwrap_or(0);
            total += n;
            stats.insert(st.to_string(), n.into());
        }
        let mut recent = serde_json::Value::Array(vec![]);
        if let Ok(mut stmt) = conn.prepare(
            "SELECT id, source_ref, status, created_at, processed_at FROM extraction_queue              ORDER BY id DESC LIMIT 5") {
            let rows: Vec<serde_json::Value> = stmt.query_map([], |r| {
                Ok(serde_json::json!({"id": r.get::<_,i64>(0)?,
                    "source_ref": r.get::<_,String>(1)?, "status": r.get::<_,String>(2)?,
                    "created_at": r.get::<_,String>(3)?, "processed_at": r.get::<_,String>(4)?}))
            }).unwrap().flatten().collect();
            recent = serde_json::Value::Array(rows);
        }
        serde_json::json!({"queue": stats, "total": total, "recent": recent})
    }).await
    .unwrap_or_else(|e| serde_json::json!({"error": format!("队列状态工作线程异常: {e}")}));
    Json(v)
}
// ── E1a迁出（保持原有行为）──
pub(crate) async fn queue_log_api(axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String,String>>) -> Json<serde_json::Value> {
    let jid: i64 = q.get("id").and_then(|v| v.parse().ok()).unwrap_or(0);
    // 任务日志查询段入 spawn_blocking
    let v = tokio::task::spawn_blocking(move || -> serde_json::Value {
        let conn = match Connection::open(kernel_db()) { Ok(c) => c, Err(_) =>
            return serde_json::json!({"log": ""}) };
        let log: String = conn.query_row(
            "SELECT log FROM jobs WHERE id=?", [jid], |r| r.get(0)).unwrap_or_default();
        // 任务详情响应带出模型归因串（守卫式：旧库缺 job_runs 表/列时降级为空）
        let models: String = conn.query_row(
            "SELECT models FROM job_runs WHERE job_id=? ORDER BY id DESC LIMIT 1",
            [jid], |r| r.get(0)).unwrap_or_default();
        // 取末尾 ≈12000 字符（沿旧口径）
        let total_chars = log.chars().count();
        let out: String = if total_chars > 12000 {
            match log.char_indices().nth_back(total_chars - 12000) {
                Some((i, _)) => log[i..].to_string(),
                None => log,
            }
        } else { log };
        serde_json::json!({"log": out, "models": models})
    }).await
    .unwrap_or_else(|e| serde_json::json!({"error": format!("任务日志工作线程异常: {e}")}));
    Json(v)
}
// ── E1a迁出（保持原有行为）──
pub(crate) async fn sleep_stats_api() -> Json<serde_json::Value> {
    // 旧版返回进程内瞬时计数器（8439 重启即清零），无持久真源；按空 dict 形状兼容
    Json(serde_json::json!({}))
}
// ── E1a迁出（保持原有行为）──
// wiki 页为跨空间全局层（无空间维度），身份 key 定性
// 拒。原依赖 SCOPED 注入 space 但端点从不消费 space → /mcp 身份可读任意 wiki 全文
// （黑盒观测表明BETA-WIKI-SECRET 全文外泄）；本端点守卫为纵深防御（/api 直连身份已被
// middleware POST 白名单拦截；/mcp 面由 wiki_read 移入 SPACE_UNSUPPORTED_TOOLS 拒）。
// root/本机（identity_principal_of=None）保持原有行为（兼容锚）。
pub(crate) async fn wiki_read_api(headers: axum::http::HeaderMap, uri: axum::http::Uri,
    Json(body): Json<serde_json::Value>) -> axum::response::Response {
    use axum::response::IntoResponse;
    if identity_principal_of(&headers, &uri).is_some() {
        return (axum::http::StatusCode::FORBIDDEN,
            Json(serde_json::json!({"error":
                "wiki/结晶为跨空间全局层，身份 key 不可用，请用本机/root 形态"}))).into_response();
    }
    // 形状对齐 wiki.read：wiki/<entity>.md 优先，其次 wiki/topics/*.md 主干匹配
    let entity = body["entity"].as_str().unwrap_or_default().to_string();
    // R3-⑤（P2 未命中可区分）：无此页返回 found:false + hint——旧实现未命中/守卫
    // 拒绝/读失败一律 {"content":""}，调用方无从区分「空页」与「不存在」；命中加
    // found:true。老消费方只读 content，形状兼容零影响。
    fn miss() -> serde_json::Value {
        serde_json::json!({"content": "", "found": false,
            "hint": "无此 wiki 页，可先 wiki_list 查清单"})
    }
    if entity.contains("..") || entity.contains('/') {
        return Json(miss()).into_response();
    }
    let do_log = body["log"].as_bool().unwrap_or(true);
    let caller = search_caller_of(
        None,
        &body,
        headers.get("x-st-caller").and_then(|v| v.to_str().ok()),
    );
    let entity_for_log = entity.clone();
    // wiki 页文件读+topics 目录扫描入 spawn_blocking（
    // 模式）——路径穿越守卫留闭包外（纯 CPU 判定），文件 IO 段进 blocking 线程。
    let v = tokio::task::spawn_blocking(move || -> serde_json::Value {
        let base = data_file("wiki");
        let direct = std::path::Path::new(&base).join(format!("{entity}.md"));
        if let Ok(t) = std::fs::read_to_string(&direct) {
            return serde_json::json!({"content": t, "found": true});
        }
        if let Ok(rd) = std::fs::read_dir(std::path::Path::new(&base).join("topics")) {
            let mut hits: Vec<String> = rd.flatten()
                .filter(|e| e.path().extension().map(|x| x == "md").unwrap_or(false))
                .filter(|e| {
                    let stem = e.path().file_stem().unwrap_or_default().to_string_lossy().to_string();
                    stem == entity || stem.ends_with(&format!("-{entity}"))
                })
                .map(|e| e.path().to_string_lossy().to_string())
                .collect();
            hits.sort();
            if let Some(h) = hits.first() {
                if let Ok(t) = std::fs::read_to_string(h) {
                    return serde_json::json!({"content": t, "found": true});
                }
            }
        }
        miss()
    }).await
    .unwrap_or_else(|e| serde_json::json!({"error": format!("wiki 读取工作线程异常: {e}")}));
    if do_log && v["found"].as_bool() == Some(true) {
        log_search_hits("wiki_read", &entity_for_log, &[], &[], &caller);
    }
    Json(v).into_response()
}
// ── E1a迁出（保持原有行为）──
pub(crate) async fn skill_add_api(Json(body): Json<serde_json::Value>) -> Json<serde_json::Value> {
    // 形状对齐 skills.add；AGENTS.md 托管区块同步（sync）留在旧生产线侧（D19 环境胶水豁免）
    let name = body["name"].as_str().unwrap_or_default().trim().to_string();
    let text = body["body"].as_str().unwrap_or_default().trim().to_string();
    if name.is_empty() || text.is_empty() {
        return Json(serde_json::json!({"ok": false, "error": "name/body 必填"}));
    }
    // 双库写入段入 spawn_blocking。
    // 事务边界：无跨库事务——skills INSERT（memory.db）与 outbox enqueue（kernel.db）
    // 两库两连接（ 跨库窗口声明沿用：enqueue 前中断事件丢失，待下次变更重入队）；
    // 各自自动提交；闭包内纯同步无 await。
    let v = tokio::task::spawn_blocking(move || -> serde_json::Value {
        let sid = format!("skill_{}", &uuid_v4()[..8]);
        let created = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S+00:00").to_string();
        let name_trunc: String = name.chars().take(40).collect();
        let conn = mem_db();
        let n = conn.execute(
            "INSERT INTO skills(id,name,body,enabled,created_at) VALUES(?,?,?,1,?)",
            rusqlite::params![sid, name_trunc, text, created]).unwrap();
        if n == 0 { return serde_json::json!({"ok": false, "error": "写入失败"}); }
        // 对象扩展：技能写入入 outbox（space=default——skills 表未空间化，能力声明已注明）
        let kconn = Connection::open(&kernel_db()).unwrap();
        enqueue_outbox(&kconn, "default", "skill", &sid, "upsert", 0, 1,
                       &serde_json::json!({"name": name_trunc, "body": text, "enabled": 1}));
        serde_json::json!({"ok": true, "id": sid})
    }).await
    .unwrap_or_else(|e| serde_json::json!({"ok": false, "error": format!("技能写入工作线程异常: {e}")}));
    Json(v)
}
// ── E1a迁出（保持原有行为）──
pub(crate) async fn skill_drop_api(Json(body): Json<serde_json::Value>) -> Json<serde_json::Value> {
    let sid = body["id"].as_str().unwrap_or_default().to_string();
    if sid.is_empty() {
        return Json(serde_json::json!({"ok": false, "error": "缺 id"}));
    }
    // 双库写入段入 spawn_blocking。
    // 事务边界：无跨库事务——skills DELETE（memory.db）与 outbox delete 事件（kernel.db）
    // 两库两连接（ 跨库窗口声明沿用）；各自自动提交；闭包内纯同步无 await。
    let v = tokio::task::spawn_blocking(move || -> serde_json::Value {
        let conn = mem_db();
        let n = conn.execute("DELETE FROM skills WHERE id=?",
                             rusqlite::params![sid]).unwrap();
        if n > 0 {
            let kconn = Connection::open(&kernel_db()).unwrap();
            enqueue_outbox(&kconn, "default", "skill", &sid, "delete", 0, 0,
                           &serde_json::json!({}));
        }
        serde_json::json!({"ok": n > 0})
    }).await
    .unwrap_or_else(|e| serde_json::json!({"ok": false, "error": format!("技能删除工作线程异常: {e}")}));
    Json(v)
}
// ── E1a迁出（保持原有行为）──
pub(crate) async fn skill_proposals_api() -> Json<serde_json::Value> {
    // 提案清单查询段（memory.db ensure+联表读）入 spawn_blocking
    // 。被调 skill_proposals_ensure 同步函数本体不动；响应形状逐字保留。
    let v = tokio::task::spawn_blocking(|| -> serde_json::Value {
        let mc = mem_db();
        skill_proposals_ensure(&mc);
        let mut out = vec![];
        if let Ok(mut st) = mc.prepare(
            "SELECT p.id,p.skill_id,p.what,p.status,p.bench_json,p.prev_body,p.created_at,p.applied_at,s.name
             FROM skill_proposals p LEFT JOIN skills s ON s.id=p.skill_id ORDER BY p.rowid DESC LIMIT 100") {
            for r in st.query_map([], |r| Ok(serde_json::json!({
                "id": r.get::<_,String>(0)?, "skill_id": r.get::<_,String>(1)?, "what": r.get::<_,String>(2)?,
                "status": r.get::<_,String>(3)?,
                "bench": serde_json::from_str::<serde_json::Value>(&r.get::<_,String>(4)?).unwrap_or(serde_json::json!({})),
                "prev_body": r.get::<_,String>(5)?, "created_at": r.get::<_,String>(6)?,
                "applied_at": r.get::<_,String>(7)?, "skill_name": r.get::<_,String>(8)?,
            }))).unwrap().flatten() { out.push(r); }
        }
        serde_json::json!({"proposals": out})
    }).await
    .unwrap_or_else(|e| serde_json::json!({"error": format!("技能提案清单工作线程异常: {e}")}));
    Json(v)
}
// ── E1a迁出（保持原有行为）──
pub(crate) async fn skill_propose_api(Json(body): Json<serde_json::Value>) -> axum::response::Response {
    use axum::response::IntoResponse;
    // 提案落库段入 spawn_blocking。
    // 事务边界：无显式事务——skill_proposal_stage 的 INSERT（memory.db）自动提交；
    // ensure 建表幂等；闭包内纯同步无 await。400/200 分形经 (StatusCode, Value) 承接。
    let (code, v) = tokio::task::spawn_blocking(move || -> (axum::http::StatusCode, serde_json::Value) {
        let mc = mem_db();
        skill_proposals_ensure(&mc);
        let skill_id = body["skill_id"].as_str().unwrap_or_default();
        let what = body["what"].as_str().unwrap_or_default();
        let variant = body["variant_body"].as_str().unwrap_or_default();
        match skill_proposal_stage(&mc, skill_id, what, variant) {
            Ok(pid) => (axum::http::StatusCode::OK, serde_json::json!({"ok": true, "id": pid})),
            Err(e) => (axum::http::StatusCode::BAD_REQUEST, serde_json::json!({"error": e})),
        }
    }).await
    .unwrap_or_else(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
        serde_json::json!({"ok": false, "error": format!("提案落库工作线程异常: {e}")})));
    (code, Json(v)).into_response()
}
// ── E1a迁出（保持原有行为）──
pub(crate) async fn skill_bench_api(Json(body): Json<serde_json::Value>) -> axum::response::Response {
    use axum::response::IntoResponse;
    let pid = body["proposal_id"].as_str().unwrap_or_default().to_string();
    let cases = body["cases"].as_array().cloned().unwrap_or_default();
    if pid.is_empty() || cases.is_empty() || cases.len() > 10 {
        return (axum::http::StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "proposal_id + cases（1-10 条）必填"}))).into_response();
    }
    let mc = mem_db();
    skill_proposals_ensure(&mc);
    let row: Option<(String, String, String, String)> = mc.query_row(
        "SELECT skill_id,variant_body,status,body FROM skill_proposals p JOIN skills s ON s.id=p.skill_id WHERE p.id=?",
        [&pid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).inspect_err(qr_noise).ok();
    let Some((_skill_id, variant, status, base_body)) = row else {
        return (axum::http::StatusCode::NOT_FOUND, Json(serde_json::json!({"error": "提案或技能不存在"}))).into_response();
    };
    if status != "staged" {
        return (axum::http::StatusCode::CONFLICT, Json(serde_json::json!({"error": format!("提案已 {status}，bench 仅对 staged")}))).into_response();
    }
    let has_variant = !variant.is_empty();
    let mut results = vec![];
    let (mut base_pass, mut var_pass) = (0usize, 0usize);
    for c in &cases {
        let task = c["task"].as_str().unwrap_or_default().trim().to_string();
        let must = c["must_include"].as_str().unwrap_or_default().trim().to_string();
        if task.is_empty() || must.is_empty() { continue; }
        // A/B 对拍：技能正文当系统说明，用例当任务，must_include 命中判过
        let run = |sys_body: &str| -> Option<String> {
            llm_chat_as(&format!("严格按以下技能步骤执行任务，直接给结果：\n{sys_body}"), &task, 800, "skill_bench")
        };
        let b_out = run(&base_body);
        let b_ok = b_out.as_deref().map(|o| o.to_lowercase().contains(&must.to_lowercase())).unwrap_or(false);
        if b_ok { base_pass += 1; }
        let (v_ok, v_out) = if has_variant {
            let o = run(&variant);
            let ok = o.as_deref().map(|x| x.to_lowercase().contains(&must.to_lowercase())).unwrap_or(false);
            if ok { var_pass += 1; }
            (Some(ok), o)
        } else { (None, None) };
        results.push(serde_json::json!({"task": task, "must_include": must,
            "base_pass": b_ok, "var_pass": v_ok,
            "base_head": b_out.unwrap_or_default().chars().take(120).collect::<String>(),
            "var_head": v_out.unwrap_or_default().chars().take(120).collect::<String>()}));
    }
    let total = results.len();
    let verdict = if !has_variant {
        if base_pass == total { "baseline_clean" } else { "baseline_fails" }
    } else { bench_verdict(base_pass, var_pass, total) };
    let bench = serde_json::json!({"verdict": verdict, "base_pass": base_pass,
        "var_pass": var_pass, "total": total, "cases": results, "ran_at": now_utc()});
    mc.execute("UPDATE skill_proposals SET bench_json=? WHERE id=?",
        rusqlite::params![bench.to_string(), pid]).inspect_err(|e| log_event("warn", "db-write", &e.to_string())).ok();
    (axum::http::StatusCode::OK, Json(serde_json::json!({"ok": true, "proposal_id": pid, "bench": bench}))).into_response()
}
// ── E1a迁出（保持原有行为）──
pub(crate) async fn skill_apply_api(Json(body): Json<serde_json::Value>) -> axum::response::Response {
    use axum::response::IntoResponse;
    let pid = body["proposal_id"].as_str().unwrap_or_default().to_string();
    let force = body["force"].as_bool().unwrap_or(false);
    // 应用+outbox 镜像段入 spawn_blocking。
    // 事务边界：skill_proposal_apply 的 memory.db 写与 kernel outbox 两库两连接无法
    // 单事务（ 跨库窗口声明沿用：enqueue 前中断事件丢失，待下次 apply 重入队）；
    // 闭包内纯同步无 await。200/409 分形经 (StatusCode, Value) 承接。
    let (code, v) = tokio::task::spawn_blocking(move || -> (axum::http::StatusCode, serde_json::Value) {
        let mc = mem_db();
        skill_proposals_ensure(&mc);
        match skill_proposal_apply(&mc, &pid, force) {
            Ok(v) => {
                // 生效后同步 outbox 镜像（与 skill_add/drop 同口径）
                if let Ok(kc) = Connection::open(&kernel_db()) {
                    if let (Some(sid), Some(nb)) = (v["skill_id"].as_str(), v["new_body"].as_str()) {
                        enqueue_outbox(&kc, "default", "skill", sid, "upsert", 0, 1,
                            &serde_json::json!({"name": "", "body": nb, "enabled": 1}));
                    }
                }
                (axum::http::StatusCode::OK, v)
            }
            Err(e) => (axum::http::StatusCode::CONFLICT, serde_json::json!({"error": e})),
        }
    }).await
    .unwrap_or_else(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
        serde_json::json!({"ok": false, "error": format!("技能应用工作线程异常: {e}")})));
    (code, Json(v)).into_response()
}
// ── E1a迁出（保持原有行为）──
pub(crate) async fn skill_outcome_api(Json(body): Json<serde_json::Value>) -> axum::response::Response {
    use axum::response::IntoResponse;
    let sid = body["skill_id"].as_str().unwrap_or_default().to_string();
    let outcome = body["outcome"].as_str().unwrap_or_default().to_string();
    let note = body["note"].as_str().unwrap_or_default().to_string();
    // 效果记录写段入 spawn_blocking。
    // 事务边界：无显式事务——skill_outcome_record 的 INSERT（memory.db）自动提交；
    // 闭包内纯同步无 await。200/400 分形经 (StatusCode, Value) 承接。
    let (code, v) = tokio::task::spawn_blocking(move || -> (axum::http::StatusCode, serde_json::Value) {
        let mc = mem_db();
        match skill_outcome_record(&mc, &sid, &outcome, &note) {
            Ok(n) => (axum::http::StatusCode::OK, serde_json::json!({"ok": true, "rows": n})),
            Err(e) => (axum::http::StatusCode::BAD_REQUEST, serde_json::json!({"error": e})),
        }
    }).await
    .unwrap_or_else(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
        serde_json::json!({"ok": false, "error": format!("效果记录工作线程异常: {e}")})));
    (code, Json(v)).into_response()
}

// ═══ ：Embedder:load Result 化——坏 gguf 端点行为回归 ═══
// env 纪律：ST_HOME_TEST_LOCK 全程锁 + ST_HOME 钉临时目录 + Drop 守卫清场
// （R4Env 口径：保 ST_HOME 粘性防并行未钉窗口，见 Drop 注），坏 gguf=垃圾字节占位。
#[cfg(test)]
mod x2_load_result_tests {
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
    fn x2_bad_gguf_env(tag: &str) -> X2Env {
        let g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_x2nat_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(dir.join("models")).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        std::fs::write(dir.join("models/Qwen3-Embedding-0.6B-Q4_K_M-imat.gguf"),
            b"x2 corrupt gguf placeholder: not a real model file").unwrap();
        X2Env { _g: g, dir }
    }

    /// /api/remember：坏 gguf → ok:false 可读错误（原 shared 懒装载 Embedder:load
    /// panic 断连——存在性守卫只挡缺失，损坏照样 panic）
    #[tokio::test]
    async fn x2_remember_api_bad_gguf_ok_false_readable() {
        let _env = x2_bad_gguf_env("remember");
        let Json(r) = remember_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            Json(serde_json::json!(
            {"content": "X2 坏模型回归正文"}))).await;
        assert_eq!(r["ok"], serde_json::json!(false), "坏 gguf 须 ok:false: {r}");
        let e = r["error"].as_str().unwrap_or_default();
        assert!(e.contains("gguf") && (e.contains("加载失败") || e.contains("装载失败")),
            "错误须可读且指出模型装载失败: {e}");
    }
}

// ═══ K：契约清理——降级 503 化 TDD 红/绿 ═══
// 背景：MODEL_NOT_INSTALLED 等降级原以 HTTP 200+{error,...} 返回（x1 形状锚已钉），
// 语义应为 503（服务降级态，非成功）。此处改三端点（search_api/graph_search/
// recall_evidence）模型缺失守卫 200→503——状态码变、error 体逐字保持（兼容形状
// results:[] 不动）。消费方（UI api.ts !r.ok 分支 / CLI post ≥400 die / MCP
// call_kernel 非 404 状态解析 JSON 体）对非 2xx 均有可读降级路径（R 评审已验证，
// 此处三消费面实测回归留证见票 K 报告）。
#[cfg(test)]
mod k_contract_tests {
    use super::*;

    /// 异步并发约束：ST_HOME 夹具持锁全程 + Drop 清临时目录（票 H 粘性口径：不摘 env）
    struct KEnv {
        _g: std::sync::MutexGuard<'static, ()>,
        dir: std::path::PathBuf,
    }
    fn fx(tag: &str) -> KEnv {
        let lock = crate::rules_api::ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_k_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        KEnv { _g: lock, dir }
    }
    impl Drop for KEnv {
        fn drop(&mut self) {
            // X2 教训粘性口径：Drop 内摘 ST_HOME 开「未钉窗口」毒化并行；下一夹具自会重钉
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
    async fn body_of(r: axum::response::Response) -> (axum::http::StatusCode, serde_json::Value) {
        let status = r.status();
        let v = serde_json::from_slice(
            &axum::body::to_bytes(r.into_body(), usize::MAX).await.unwrap()).unwrap();
        (status, v)
    }

    /// 模型缺失（临时 ST_HOME 无 gguf）→ 503 + 中文 error + results:[] 兼容形状
    /// （红=现状 200；绿=503）。error 体与降级前逐字一致（契约变更仅状态码）。
    #[tokio::test]
    async fn k_search_api_model_missing_returns_503() {
        let _e = fx("sg");
        let (st, v) = body_of(search_api(axum::http::HeaderMap::new(),
            axum::http::Uri::default(), Json(serde_json::json!({"query": "任意"}))).await).await;
        assert_eq!(st, axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "模型缺失属服务降级态，不得以 200 伪装成功: {v}");
        assert_eq!(v["error"].as_str().unwrap_or(""), crate::MODEL_NOT_INSTALLED, "{v}");
        assert_eq!(v["results"], serde_json::json!([]), "results 兼容形状保留: {v}");
    }

    /// graph_search 同款：模型缺失 → 503（红=现状 200）
    #[tokio::test]
    async fn k_graph_search_model_missing_returns_503() {
        let _e = fx("gs");
        let (st, v) = body_of(graph_search(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            Json(serde_json::json!({"query": "任意"}))).await).await;
        assert_eq!(st, axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "graph_search 模型缺失同为降级态 503: {v}");
        assert_eq!(v["error"].as_str().unwrap_or(""), crate::MODEL_NOT_INSTALLED, "{v}");
        assert_eq!(v["results"], serde_json::json!([]), "results 兼容形状保留: {v}");
    }

    /// 防拆线锚（ 同型）：三端点降级分支源码须为 503 元组形态，防回退 200
    #[test]
    fn k_degradation_503_anchored() {
        let src = include_str!("api_native.rs");
        for fn_name in ["search_api", "graph_search"] {
            let seg = src.split(&format!("\npub(crate) async fn {fn_name}")).nth(1)
                .unwrap_or_else(|| panic!("{fn_name} 定义可定位"));
            let body = &seg[..seg.find("\n}").unwrap_or(seg.len())];
            assert!(body.contains("SERVICE_UNAVAILABLE") && body.contains("MODEL_NOT_INSTALLED"),
                "{fn_name} 模型缺失守卫须 503（K 票契约，不得回退 200+error）");
        }
    }
}

// ═══ ：KB 写链收尾——add/write core 嵌入面包屑 + add 写块事务化 ═══
// 三件之二在此文件：①add_document_core/write_document_core 嵌入输入换
// embed_input_with_breadcrumb（W1 口径延伸：向量输入带「文件名 > 章节」面包屑，
// text 列纯净；memhealth ingest_inbox_native_jid 同型接缝因 Embedder:load 硬依赖
// 真模型不可注入，由本两接缝 + ingest.rs w1_breadcrumb_tests 测试族覆盖同口径）
// ②add_document_core 写块段（DELETE 旧块+INSERT 新块）包 unchecked_transaction，
// 对齐 write_document_core 先例——中途失败整体回滚，旧块保留（半灌窗口关闭）。
// env 纪律：ST_HOME_TEST_LOCK 全程锁 + ST_HOME=dir/home 临时目录，Drop 清目录不摘
// env（票 H 粘性口径，X2 教训），禁止裸 remove_var。
#[cfg(test)]
mod w3_kb_write_chain_tests {
    use super::*;

    /// W3 夹具守卫：持锁全程 + Drop 清临时目录（不摘 ST_HOME——摘了开「未钉窗口」
    /// 毒化并行，w1_env/c1 fx 同款）
    struct W3Env {
        _g: std::sync::MutexGuard<'static, ()>,
        dir: std::path::PathBuf,
    }
    fn fx(tag: &str) -> W3Env {
        let g = crate::rules_api::ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_w3kb_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(dir.join("home")).unwrap();
        std::fs::create_dir_all(dir.join("corpus/inbox")).unwrap();
        std::env::set_var("ST_HOME", dir.join("home").to_str().unwrap());
        W3Env { _g: g, dir }
    }
    impl Drop for W3Env {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// kernel 侧最小夹具：chunks 生产全列集（t155 fx_kernel 同款）
    fn fx_kernel() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE chunks(
               id INTEGER PRIMARY KEY, file TEXT, section TEXT, type TEXT, date TEXT,
               text TEXT, vector BLOB, vector_i8 BLOB, origin TEXT NOT NULL DEFAULT 'python',
               alias_tokens TEXT NOT NULL DEFAULT '',
               occurred_start TEXT, occurred_end TEXT,
               space_id TEXT NOT NULL DEFAULT 'default');").unwrap();
        c
    }

    fn chunk_texts(c: &Connection, file: &str) -> Vec<String> {
        c.prepare("SELECT text FROM chunks WHERE file=?1")
            .and_then(|mut st| st.query_map(rusqlite::params![file], |r| r.get::<_, String>(0))
                .map(|it| it.filter_map(row_ok).collect()))
            .unwrap()
    }

    /// W3-①（红=现状嵌入输入为裸正文无面包屑）：kb 新建卷（add_document_core kb=true）
    /// 新分块向量输入首行=「文件名去.md > section 末段」面包屑，入库 text 列保持原文本纯净
    #[test]
    fn w3_add_kb_new_chunks_embed_input_breadcrumb_text_pure() {
        let _e = fx("bcadd");
        let k = fx_kernel();
        let mut captured: Vec<String> = Vec::new();
        let (r, srv) = add_document_core(&k, "W3面包屑卷",
            "## 路由规则\n\n面包屑验证正文：同名概念需要文件与章节语境才能消歧。\n",
            "design", true, None, "default", None, |texts: &[String]| {
                captured = texts.to_vec();
                texts.iter().map(|_| vec![0.25f32, 0.5, 0.75, 1.0]).collect()
            });
        assert_eq!(r["ok"], serde_json::json!(true), "{r}");
        assert!(!srv, "成功路径非 500");
        let n = r["chunks"].as_i64().unwrap();
        assert!(n >= 1, "须有块入库: {r}");
        assert_eq!(r["mode"], serde_json::json!("created"), "kb 新建口径: {r}");
        assert_eq!(captured.len(), n as usize, "嵌入输入条数=入库块数");
        let file = r["file"].as_str().unwrap().to_string();
        let stem = file.strip_suffix(".md").unwrap_or(&file).to_string();
        for t in &captured {
            let first = t.lines().next().unwrap_or_default();
            assert_eq!(first, format!("{stem} > 路由规则"),
                "嵌入输入首行须为「文件名去.md > section 末段」面包屑: {t:?}");
            assert!(t.contains('\n'), "面包屑与正文以换行分隔: {t:?}");
        }
        // text 列纯净：不含面包屑（文件名前缀不出现在任何入库正文里）
        let rows = chunk_texts(&k, &file);
        assert_eq!(rows.len(), n as usize, "入库块数与申报一致");
        for t in &rows {
            assert!(!t.contains(&format!("{stem} > ")), "text 列不得混入面包屑: {t:?}");
            assert!(!t.starts_with(&stem), "text 列不得带文件名前缀: {t:?}");
            assert!(t.contains("面包屑验证正文"), "正文原样入库: {t:?}");
        }
    }

    /// W3-①（红=同上）：kb 覆写卷（write_document_core）同款面包屑口径 + text 纯净
    #[test]
    fn w3_write_document_embed_input_breadcrumb_text_pure() {
        let _e = fx("bcwr");
        let k = fx_kernel();
        k.execute("INSERT INTO chunks(file,section,type,date,text) \
            VALUES('2026-10-01-lib-vol.md','旧节','lib','2026-10-01','旧正文')", []).unwrap();
        let mut captured: Vec<String> = Vec::new();
        let r = write_document_core(&k, "2026-10-01-lib-vol.md",
            "# 新章节\n\n覆写面包屑验证正文：write 路径向量输入同样带文件与章节语境。\n",
            |texts: &[String]| {
                captured = texts.to_vec();
                texts.iter().map(|_| vec![0.5f32, 1.0]).collect()
            });
        assert_eq!(r["ok"], serde_json::json!(true), "{r}");
        let n = r["chunks"].as_i64().unwrap();
        assert!(n >= 1, "须有块入库: {r}");
        assert_eq!(captured.len(), n as usize, "嵌入输入条数=入库块数");
        for t in &captured {
            let first = t.lines().next().unwrap_or_default();
            assert_eq!(first, "2026-10-01-lib-vol > 新章节",
                "覆写路径嵌入输入首行须为面包屑: {t:?}");
        }
        let rows = chunk_texts(&k, "2026-10-01-lib-vol.md");
        assert_eq!(rows.len(), n as usize, "入库块数与申报一致");
        for t in &rows {
            assert!(!t.contains("2026-10-01-lib-vol > "), "text 列不得混入面包屑: {t:?}");
            assert!(!t.starts_with("2026-10-01-lib-vol"), "text 列不得带文件名前缀: {t:?}");
            assert!(t.contains("覆写面包屑验证正文"), "正文原样入库: {t:?}");
        }
    }

    /// W3-②（红=现状无事务，DELETE 已生效旧块丢失）：add_document_core 写块中途失败
    ///（窄表缺 occurred 双列 → INSERT 失败）须整体回滚——旧块保留，绝不半灌。
    /// kb=false 幂等文件名（sha8 内容锚）预置同名旧块，模拟既有索引块被换血。
    #[test]
    fn w3_add_mid_failure_rolls_back_old_chunks() {
        let _e = fx("rb");
        // 窄表（缺 occurred_start/occurred_end）：DELETE 可行、INSERT 必失败——精确模拟
        // 「旧块清理成功后新块写入失败」的半灌窗口
        let k = Connection::open_in_memory().unwrap();
        k.execute_batch(
            "CREATE TABLE chunks(
               id INTEGER PRIMARY KEY, file TEXT, section TEXT, type TEXT, date TEXT,
               text TEXT, vector BLOB, vector_i8 BLOB, origin TEXT NOT NULL DEFAULT 'python');").unwrap();
        let content = "W3 事务回滚验证正文：DELETE 后 INSERT 失败须整体回滚，旧块保留。";
        use sha2::{Digest, Sha256};
        let sha8 = &format!("{:x}", Sha256::digest(content.as_bytes()))[..8];
        let date = chrono::Local::now().format("%Y-%m-%d").to_string();
        let file = format!("{date}-manual-design-W3回滚-{sha8}.md");
        k.execute(
            "INSERT INTO chunks(file,section,type,date,text) VALUES(?1,'旧节','design',?2,'旧块正文必须保留')",
            rusqlite::params![file, date]).unwrap();
        let (r, srv) = add_document_core(&k, "W3回滚", content, "design", false, None, "default", None,
            |texts: &[String]| vec![vec![0.5f32, 1.0]; texts.len()]);
        assert_eq!(r["ok"], serde_json::json!(false), "{r}");
        assert!(srv, "写库类失败保持 500 口径");
        assert!(r["error"].as_str().unwrap_or("").contains("chunks 写入失败"),
            "错误须如实透出: {r}");
        // 半灌窗口关闭：DELETE 已执行但未提交 → 回滚后旧块原样保留
        let left: i64 = k.query_row("SELECT COUNT(*) FROM chunks WHERE file=?1",
            rusqlite::params![file], |x| x.get(0)).unwrap();
        assert_eq!(left, 1, "INSERT 失败整体回滚，旧块保留: {r}");
        let text: String = k.query_row("SELECT text FROM chunks WHERE file=?1",
            rusqlite::params![file], |x| x.get(0)).unwrap();
        assert!(text.contains("旧块正文必须保留"), "保留的是旧块原文: {text}");
    }
}

// ═══ ：异步读路径迁移二批——形状锚 + 包裹锚（X1 双锚先例）═══
// 迁移对象：shadow_report/object_resolve/entity_detail/wiki_list/pending/runtime_log/
// kernel_log/wiki_read/skill_proposals 九读 handler（api_native 域）。形状锚迁移前
// 书写且全绿（钉响应字段/取值），迁移后必须仍绿（spawn_blocking 包裹不改变响应
// 字节形状）；包裹锚迁移前红（缺口观测表明）迁移后绿（防回退）。
// 既有覆盖（本文件域，作形状锚不再重复）：wiki_read=r3_wiki_read_found_and_hint；
// object_resolve 404 分支=c1_resolve_404_message_is_chinese_with_uri。
#[cfg(test)]
mod x3_spawn_blocking_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    /// X1Env 同款粘性口径：ST_KERNEL_DB 照摘（毒值）、ST_HOME 保持钉定（摘了开
    /// 「未钉窗口」毒化并行，X2 教训）；Drop 清 uuid 临时目录
    struct X3Env {
        _g: std::sync::MutexGuard<'static, ()>,
        dir: std::path::PathBuf,
    }
    impl Drop for X3Env {
        fn drop(&mut self) {
            std::env::remove_var("ST_KERNEL_DB");
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
    fn fx(tag: &str) -> X3Env {
        let g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_x3n_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        X3Env { _g: g, dir }
    }
    fn kernel_at(e: &X3Env) -> Connection {
        Connection::open(e.dir.join("kernel.db")).unwrap()
    }
    fn mem_at(e: &X3Env) -> Connection {
        Connection::open(e.dir.join("memory.db")).unwrap()
    }
    fn qmap(pairs: &[(&str, &str)]) -> std::collections::HashMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }
    async fn body_of(r: axum::response::Response) -> (axum::http::StatusCode, serde_json::Value) {
        let status = r.status();
        let v = serde_json::from_slice(
            &axum::body::to_bytes(r.into_body(), usize::MAX).await.unwrap()).unwrap();
        (status, v)
    }
    /// 写 kernel.log（log_file_path = ST_HOME/logs/kernel.log）；行带独占 scope/msg
    /// 标记防异步日志冲刷串台
    fn write_log(e: &X3Env, lines: &[serde_json::Value]) {
        let dir = e.dir.join("logs");
        std::fs::create_dir_all(&dir).unwrap();
        let text: String = lines.iter().map(|v| format!("{v}\n")).collect();
        std::fs::write(dir.join("kernel.log"), text).unwrap();
    }

    /// shadow_report：空库形态——ok:true + retired:true +
    /// daily:[] 只读 + obs.resident_reload 段；live 影子探针段随影子状态删除不再存在
    #[tokio::test]
    async fn x3_shadow_report_shape() {
        let _e = fx("sr");
        let Json(v) = shadow_report_api().await;
        assert_eq!(v["ok"], serde_json::json!(true), "{v}");
        assert_eq!(v["retired"], serde_json::json!(true), "已退役形态: {v}");
        assert_eq!(v["daily"], serde_json::json!([]), "无 shadow_daily.jsonl → 空列表: {v}");
        assert!(v["switch"]["retrieval.shadow_hnsw"].is_boolean(), "开关回显形状: {v}");
        assert!(v["obs"]["resident_reload"]["ok"].is_u64(), "obs.resident_reload 形状: {v}");
        assert!(v.get("live").is_none(), "live 影子探针段已随退役删除: {v}");
    }

    /// object_resolve：Entity 命中形态（kernel.db kg_entities 造一行）——200 + 信封
    /// object.kind/title + detail.name/count（kg-only 实体计 0）
    #[tokio::test]
    async fn x3_object_resolve_entity_shape() {
        let e = fx("rs");
        let k = kernel_at(&e);
        k.execute_batch(
            "CREATE TABLE kg_entities(name TEXT PRIMARY KEY);
             INSERT INTO kg_entities(name) VALUES('模块甲');").unwrap();
        drop(k);
        let r = object_resolve_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            axum::extract::Query(qmap(&[("uri", "mem://entity/模块甲")]))).await;
        let (st, v) = body_of(r).await;
        assert_eq!(st, axum::http::StatusCode::OK, "{v}");
        assert_eq!(v["object"]["kind"], serde_json::json!("entity"), "{v}");
        assert_eq!(v["object"]["title"], serde_json::json!("模块甲"), "{v}");
        assert_eq!(v["detail"]["name"], serde_json::json!("模块甲"), "{v}");
        assert_eq!(v["detail"]["count"], serde_json::json!(0), "kg-only 实体计 0: {v}");
    }

    /// entity_detail：kg-only 实体四键形态 + 未知实体空对象
    #[tokio::test]
    async fn x3_entity_detail_shape() {
        let e = fx("ed");
        let k = kernel_at(&e);
        k.execute_batch(
            "CREATE TABLE kg_entities(name TEXT PRIMARY KEY);
             INSERT INTO kg_entities(name) VALUES('模块甲');").unwrap();
        drop(k);
        let Json(v) = entity_detail_api(axum::extract::Query(qmap(&[("name", "模块甲")]))).await;
        assert_eq!(v["name"], serde_json::json!("模块甲"), "{v}");
        assert_eq!(v["count"], serde_json::json!(0), "kg-only 实体计 0: {v}");
        assert!(v["related"].as_array().is_some(), "related 键形状: {v}");
        assert!(v["wiki"].is_null(), "无 wiki 页 → null: {v}");
        let Json(v2) = entity_detail_api(axum::extract::Query(qmap(&[("name", "ghost")]))).await;
        assert_eq!(v2, serde_json::json!({}), "未知实体空对象: {v2}");
    }

    /// wiki_list：根页无前缀 + topics 前缀「📚 」、entity=裸 stem、size 字节数
    /// 签名加身份参数（root 形态锚——无身份头照常 200 全量）
    #[tokio::test]
    async fn x3_wiki_list_shape() {
        let e = fx("wl");
        std::fs::create_dir_all(e.dir.join("wiki/topics")).unwrap();
        std::fs::write(e.dir.join("wiki/根页.md"), "# 根页正文").unwrap();
        std::fs::write(e.dir.join("wiki/topics/xx-主题页.md"), "主题正文").unwrap();
        let (st, v) = body_of(wiki_list_api(axum::http::HeaderMap::new(),
            axum::http::Uri::default()).await).await;
        assert_eq!(st, axum::http::StatusCode::OK, "root 照常可读: {v}");
        let arr = v.as_array().cloned().unwrap_or_default();
        assert_eq!(arr.len(), 2, "{v}");
        let root = arr.iter().find(|r| r["entity"] == serde_json::json!("根页"))
            .unwrap_or_else(|| panic!("根页在列: {v}"));
        assert_eq!(root["display"], serde_json::json!("根页"), "根页 display 无前缀: {root}");
        assert!(root["size"].as_u64().unwrap_or(0) > 0, "size 字节数: {root}");
        let topic = arr.iter().find(|r| r["entity"] == serde_json::json!("xx-主题页"))
            .unwrap_or_else(|| panic!("主题页在列: {v}"));
        assert_eq!(topic["display"], serde_json::json!("📚 xx-主题页"), "topics 前缀: {topic}");
    }

    /// pending：root 形态（无身份）——kernel.db pending 一行 → 裸数组行形状（created_at/
    /// confidence 均在）
    #[tokio::test]
    async fn x3_pending_shape() {
        let e = fx("pd");
        let k = kernel_at(&e);
        ensure_pending(&k);
        k.execute(
            "INSERT INTO pending(id,title,content,type,importance,confidence,source_ref,created_at,space_id) \
             VALUES('p1','待确认标题','正文','fact',0.5,0.9,'s.md','2026-10-20T00:00:00+00:00','default')",
            []).unwrap();
        drop(k);
        let Json(v) = pending_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            axum::extract::Query(qmap(&[]))).await;
        let arr = v.as_array().cloned().unwrap_or_default();
        assert_eq!(arr.len(), 1, "{v}");
        assert_eq!(arr[0]["id"], serde_json::json!("p1"), "{v}");
        assert_eq!(arr[0]["title"], serde_json::json!("待确认标题"), "{v}");
        assert_eq!(arr[0]["created_at"], serde_json::json!("2026-10-20T00:00:00+00:00"), "{v}");
        assert_eq!(arr[0]["confidence"], serde_json::json!(0.9), "{v}");
    }

    /// runtime_log：scope 过滤 + 新→旧 + total_file_lines
    #[tokio::test]
    async fn x3_runtime_log_shape() {
        let e = fx("rl");
        let mk = |msg: &str| serde_json::json!({"level":"info","scope":"x3rt","msg":msg});
        write_log(&e, &[mk("第一行"), mk("第二行"), mk("第三行")]);
        let Json(v) = runtime_log_api(axum::extract::Query(qmap(&[
            ("lines", "500"), ("scope", "x3rt")]))).await;
        let lines = v["lines"].as_array().cloned().unwrap_or_default();
        assert_eq!(lines.len(), 3, "scope 过滤恰 3 条: {v}");
        assert_eq!(v["lines"][0]["msg"], serde_json::json!("第三行"), "新→旧: {v}");
        assert!(v["total_file_lines"].as_i64().unwrap_or(0) >= 3, "{v}");
    }

    /// kernel_log：q 子串过滤（msg/scope）+ 最新在前；裸数组形态
    #[tokio::test]
    async fn x3_kernel_log_shape() {
        let e = fx("kl");
        let mk = |msg: &str| serde_json::json!({"level":"warn","scope":"api","msg":msg});
        write_log(&e, &[mk("x3kt-甲"), mk("x3kt-乙"), mk("其他消息")]);
        let Json(v) = kernel_log_api(axum::extract::Query(qmap(&[
            ("q", "x3kt"), ("tail", "200")]))).await;
        let arr = v.as_array().cloned().unwrap_or_default();
        assert_eq!(arr.len(), 2, "q 子串过滤恰 2 条: {v}");
        assert_eq!(arr[0]["msg"], serde_json::json!("x3kt-乙"), "最新在前: {v}");
    }

    /// skill_proposals：ensure 后空清单 → 插一行 staged 提案 → 行形状（bench 解析为对象、
    /// skill_name 联表名）
    #[tokio::test]
    async fn x3_skill_proposals_shape() {
        let e = fx("sp");
        let m = mem_at(&e);
        m.execute_batch(
            "CREATE TABLE skills(id TEXT PRIMARY KEY, name TEXT, body TEXT, enabled INTEGER, created_at TEXT);
             INSERT INTO skills VALUES('sk1','月报技能','正文',1,'2026-10-01');").unwrap();
        drop(m);
        let Json(v) = skill_proposals_api().await;
        assert_eq!(v["proposals"].as_array().map(Vec::len), Some(0), "ensure 后空清单: {v}");
        let m = mem_at(&e);
        m.execute(
            "INSERT INTO skill_proposals(id,skill_id,what,variant_body,status,bench_json,prev_body,created_at,applied_at) \
             VALUES('p1','sk1','精简步骤','新正文','staged','','旧正文','2026-10-02','')", []).unwrap();
        drop(m);
        let Json(v2) = skill_proposals_api().await;
        let arr = v2["proposals"].as_array().cloned().unwrap_or_default();
        assert_eq!(arr.len(), 1, "{v2}");
        assert_eq!(arr[0]["id"], serde_json::json!("p1"), "{v2}");
        assert_eq!(arr[0]["skill_name"], serde_json::json!("月报技能"), "LEFT JOIN 联表名: {v2}");
        assert_eq!(arr[0]["status"], serde_json::json!("staged"), "{v2}");
        assert!(arr[0]["bench"].is_object(), "bench 解析为对象: {}", arr[0]);
        assert_eq!(arr[0]["prev_body"], serde_json::json!("旧正文"), "{v2}");
    }

    /// 包裹锚：此处迁移的 handler 函数体内须含 spawn_blocking。
    /// 迁移前红=缺口观测表明；迁移后绿且防回退（X1 x1_blocking_wrap_anchored 同型）。
    #[test]
    fn x3_blocking_wrap_anchored() {
        let src = include_str!("api_native.rs");
        for fn_name in ["shadow_report_api", "object_resolve_api", "entity_detail_api",
            "wiki_list_api", "pending_api", "runtime_log_api", "kernel_log_api",
            "wiki_read_api", "skill_proposals_api"] {
            let seg = src.split(&format!("\npub(crate) async fn {fn_name}")).nth(1)
                .unwrap_or_else(|| panic!("{fn_name} 定义可定位"));
            let body = &seg[..seg.find("\n}").unwrap_or(seg.len())];
            assert!(body.contains("spawn_blocking"),
                "{fn_name} 同步段须在 spawn_blocking 内执行（X3 批二迁移不得回退）");
        }
    }
}

// ═══ ：写路径 handler spawn_blocking 专项（事务整体进闭包）═══
// 双锚纪律同 /：行为锚（响应字节形状零变化，既有直调测试回归）+ 包裹锚（静态检查：
// 迁移写 handler 函数体内须含 spawn_blocking——迁移前红=同步直跑缺口观测表明迁移后绿=
// 防回退）。另设事务安全约束测试（事务开启→提交段无 .await 静态守卫）与并发写不丢回归锚、
// 事务失败整体回滚行为锚（W3 w3_add_mid_failure_rolls_back_old_chunks 窄表同型）。
#[cfg(test)]
mod x4_write_blocking_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    /// 异步并发约束：持锁全程 + Drop 清临时目录（R4Env 粘性口径：ST_KERNEL_DB 摘除、
    /// ST_HOME 不摘——摘了开「未钉窗口」毒化并行，X2 教训）
    struct X4Env {
        _g: std::sync::MutexGuard<'static, ()>,
        dir: std::path::PathBuf,
    }
    impl Drop for X4Env {
        fn drop(&mut self) {
            std::env::remove_var("ST_KERNEL_DB");
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
    fn fx(tag: &str) -> X4Env {
        let g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_x4w_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        X4Env { _g: g, dir }
    }
    fn mem_at(e: &X4Env) -> Connection {
        Connection::open(format!("{}/memory.db", e.dir.to_str().unwrap())).unwrap()
    }
    fn kernel_at(e: &X4Env) -> Connection {
        Connection::open(format!("{}/kernel.db", e.dir.to_str().unwrap())).unwrap()
    }

    /// 包裹锚 1/3：api_native.rs 写 handler 同步写段（含事务开/提交）须在 spawn_blocking 内
    #[test]
    fn x4_native_write_wrap_anchored() {
        let src = include_str!("api_native.rs");
        for fn_name in ["remember_api", "add_document_api", "write_document_api",
            "doc_supplement_api", "skill_add_api", "skill_drop_api", "skill_propose_api",
            "skill_apply_api", "skill_outcome_api", "i8_backfill_api", "llm_config_post",
            "retrieval_engine_post", "config_post", "intelligence_post", "client_log_api"] {
            let seg = src.split(&format!("\npub(crate) async fn {fn_name}")).nth(1)
                .unwrap_or_else(|| panic!("{fn_name} 定义可定位"));
            let body = &seg[..seg.find("\n}").unwrap_or(seg.len())];
            assert!(body.contains("spawn_blocking"),
                "{fn_name} 同步写段须在 spawn_blocking 内执行（X4 写事务专项不得回退）");
        }
    }

    /// 包裹锚 2/3：api_mem.rs 写 handler
    #[test]
    fn x4_mem_write_wrap_anchored() {
        let src = include_str!("api_mem.rs");
        for fn_name in ["adjudicate_preview_api", "adjudicate_apply_api",
            "entity_merge_preview_api", "entity_merge_apply_api", "entity_merge_restore_api",
            "claim_review_api", "memory_link_api", "links_normalize_api", "pending_resolve_api",
            "memories_restore_api", "entities_delete_api", "crystals_run_api", "forget_stale_api",
            "flag_resolve_api", "review_act_api", "artifact_append_api", "artifact_save_api",
            "follow_up_api", "improve_api"] {
            let seg = src.split(&format!("\npub(crate) async fn {fn_name}")).nth(1)
                .unwrap_or_else(|| panic!("{fn_name} 定义可定位"));
            let body = &seg[..seg.find("\n}").unwrap_or(seg.len())];
            assert!(body.contains("spawn_blocking"),
                "{fn_name} 同步写段须在 spawn_blocking 内执行（X4 写事务专项不得回退）");
        }
    }

    /// 包裹锚 3/3：lib.rs 写 handler（serve 内嵌 async fn，四空格缩进定位）
    /// queue_add_api 迁出升至 crate 级
    /// （I4 session_autoimport_api 同款搬移），锚随定义位置更新——嵌套清单移除，
    /// crate 级签名单独定位（spawn_blocking 断言语义不变）。
    #[test]
    fn x4_lib_write_wrap_anchored() {
        let src = include_str!("lib.rs");
        for fn_name in ["cognitive_tag_api", "queue_cancel_api",
            "queue_retry_api", "automation_run_retry_api", "model_slots_save_api",
            "skill_discover_api",
            "spaces_rename_api", "spaces_archive_api", "spaces_delete_api",
            "spaces_create_api", "spaces_sharing_api"] {
            let seg = src.split(&format!("\n    async fn {fn_name}")).nth(1)
                .unwrap_or_else(|| panic!("{fn_name} 定义可定位（serve 内嵌四空格缩进）"));
            let body = &seg[..seg.find("\n    }").unwrap_or(seg.len())];
            assert!(body.contains("spawn_blocking"),
                "{fn_name} 同步写段须在 spawn_blocking 内执行（X4 写事务专项不得回退）");
        }
        // 已迁出至 apps/kernel/src/http/wiki_gen.rs 的顶层 handler 真实源码校验
        let wiki_src = include_str!("http/wiki_gen.rs");
        let seg = wiki_src.split("\npub(crate) async fn wiki_gen_api").nth(1)
            .unwrap_or_else(|| panic!("wiki_gen_api 定义可定位（http/wiki_gen.rs）"));
        let body = &seg[..seg.find("\n}").unwrap_or(seg.len())];
        assert!(body.contains("spawn_blocking"),
            "wiki_gen_api 同步写段须在 spawn_blocking 内执行（X4 写事务专项不得回退）");
        // queue_add_api crate 级定义（迁出）
        let seg = src.split("\npub(crate) async fn queue_add_api").nth(1)
            .unwrap_or_else(|| panic!("queue_add_api 定义可定位（W 票 crate 级出壳）"));
        let body = &seg[..seg.find("\n}").unwrap_or(seg.len())];
        assert!(body.contains("spawn_blocking"),
            "queue_add_api 同步写段须在 spawn_blocking 内执行（X4 写事务专项不得回退）");
    }

    /// 事务安全约束测试：三大显式事务 handler（adjudicate_apply/entity_merge_apply/
    /// entity_merge_restore）事务开启点→提交点之间不得出现 .await（「事务禁止跨 await」
    /// 异步并发约束 的静态守卫；迁移后事务整体在闭包内=文本序上 commit 先于 join .await）
    #[test]
    fn x4_tx_handlers_no_await_between_begin_and_commit() {
        let src = include_str!("api_mem.rs");
        for fn_name in ["adjudicate_apply_api", "entity_merge_apply_api", "entity_merge_restore_api"] {
            let seg = src.split(&format!("\npub(crate) async fn {fn_name}")).nth(1)
                .unwrap_or_else(|| panic!("{fn_name} 定义可定位"));
            let body = &seg[..seg.find("\n}").unwrap_or(seg.len())];
            let (b, c) = (body.find("transaction_with_behavior"), body.find("commit"));
            assert!(b.is_some() && c.is_some(), "{fn_name} 须含事务开/提交点");
            let (b, c) = (b.unwrap(), c.unwrap());
            assert!(b < c, "{fn_name} 事务开启点须先于提交点");
            assert!(!body[b..c].contains(".await"),
                "{fn_name} 事务开启→提交段出现 .await：事务跨 await 违红线（X4）");
        }
    }

    /// 并发写不丢（回归锚）：两并发 skill_add 经迁移后的 spawn_blocking 双双落库
    ///（memory.db skills 真相源 + kernel.db outbox 双库对账——迁移不得丢并发请求）
    #[tokio::test]
    async fn x4_concurrent_skill_adds_both_landed() {
        let e = fx("cca");
        mem_at(&e).execute_batch(
            "CREATE TABLE skills(id TEXT PRIMARY KEY, name TEXT, body TEXT,
             enabled INTEGER, created_at TEXT);").unwrap();
        kernel_at(&e).execute_batch(
            "CREATE TABLE outbox(event_id TEXT PRIMARY KEY, space_id TEXT, object_type TEXT,
             object_id TEXT, op TEXT, base_revision INTEGER, revision INTEGER,
             payload TEXT, created_at TEXT);").unwrap();
        let (Json(r1), Json(r2)) = tokio::join!(
            skill_add_api(Json(serde_json::json!({"name": "并发技能甲", "body": "步骤一"}))),
            skill_add_api(Json(serde_json::json!({"name": "并发技能乙", "body": "步骤二"}))));
        assert_eq!(r1["ok"], serde_json::json!(true), "{r1}");
        assert_eq!(r2["ok"], serde_json::json!(true), "{r2}");
        let n: i64 = mem_at(&e).query_row("SELECT COUNT(*) FROM skills", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 2, "两并发写均须落库（spawn_blocking 迁移不得丢请求）");
        let o: i64 = kernel_at(&e).query_row(
            "SELECT COUNT(*) FROM outbox WHERE object_type='skill'", [], |r| r.get(0)).unwrap();
        assert_eq!(o, 2, "outbox 双事件同生");
    }

    /// 事务失败整体回滚断言（行为锚；W3 w3_add_mid_failure_rolls_back_old_chunks 窄表
    /// 同型）：adjudicate_apply 的 keep_memory 链第 3 步 UPDATE kernel_mirror.memories
    /// 在窄表 kernel.db（ATTACH 目标无 memories 表）上失败 → Immediate 事务整体回滚
    /// memory.db 侧已执行的两条 UPDATE/links/flags/plan 状态全部无半成品落地。
    /// 迁移前已绿（事务逻辑本体不动）；迁移后仍绿=闭包搬移未破坏事务完整性。
    #[tokio::test]
    async fn x4_adjudicate_apply_mid_failure_rolls_back_all() {
        let e = fx("rbk");
        mem_at(&e).execute_batch(
            "CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT,
             status TEXT, is_latest INTEGER DEFAULT 1, supersedes TEXT DEFAULT '',
             relation TEXT DEFAULT '', space_id TEXT DEFAULT 'default',
             claim_status TEXT DEFAULT '', source_grounding TEXT DEFAULT '');
             CREATE TABLE links(src TEXT, dst TEXT, relation TEXT, created_at TEXT,
             status TEXT, confidence REAL);
             CREATE TABLE flags(id TEXT PRIMARY KEY, kind TEXT, mem_ids TEXT, reason TEXT,
             status TEXT, created_at TEXT, expires_at TEXT);
             CREATE TABLE adjudication_plans(plan_id TEXT PRIMARY KEY, mem_a TEXT, mem_b TEXT,
             action TEXT, note TEXT, created_at TEXT, status TEXT, ver_a TEXT, ver_b TEXT,
             expires_at TEXT, applied_result TEXT);
             CREATE TABLE adjudication_audit(plan_id TEXT, event TEXT, detail TEXT, ts TEXT);
             INSERT INTO memories(id,title,content,status) VALUES('ma','甲','内容甲','active');
             INSERT INTO memories(id,title,content,status) VALUES('mb','乙','内容乙','active');").unwrap();
        let (va, vb) = (crate::api_mem::obj_version(&mem_at(&e), "ma").unwrap_or_default(),
                        crate::api_mem::obj_version(&mem_at(&e), "mb").unwrap_or_default());
        mem_at(&e).execute(
            "INSERT INTO adjudication_plans(plan_id,mem_a,mem_b,action,note,created_at,status,ver_a,ver_b,expires_at,applied_result)
             VALUES('p1','ma','mb','keep_memory:ma','合并理由','2026-10-22T00:00:00+00:00','pending',?,?, '2099-01-01T00:00:00+00:00','')",
            rusqlite::params![va, vb]).unwrap();
        // kernel.db 故意不建（ATTACH 得空库无 memories 表）→ 事务中途失败点
        // 签名加身份参数（root 形态锚）
        let Json(r) = crate::api_mem::adjudicate_apply_api(axum::http::HeaderMap::new(),
            axum::http::Uri::default(), Json(serde_json::json!(
            {"plan_id": "p1"}))).await;
        assert_eq!(r["ok"], serde_json::json!(false), "窄表失败须如实报错: {r}");
        assert!(r["error"].as_str().unwrap_or_default().contains("执行回滚"),
            "错误须为执行回滚形态: {r}");
        // 整体回滚对账：四类写全部无落地
        let (mb_st, ma_latest): (String, i64) = mem_at(&e).query_row(
            "SELECT (SELECT status FROM memories WHERE id='mb'), (SELECT is_latest FROM memories WHERE id='ma')",
            [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(mb_st, "active", "中途失败后 mb 不得残留 superseded（整体回滚）");
        assert_eq!(ma_latest, 1, "ma is_latest 保持初始值（UPDATE 已回滚）");
        let links: i64 = mem_at(&e).query_row("SELECT COUNT(*) FROM links", [], |r| r.get(0)).unwrap();
        assert_eq!(links, 0, "links 无半成品");
        let plan_st: String = mem_at(&e).query_row(
            "SELECT status FROM adjudication_plans WHERE plan_id='p1'", [], |r| r.get(0)).unwrap();
        assert_eq!(plan_st, "pending", "plan 状态不得被标 applied（回滚）");
        let applies: i64 = mem_at(&e).query_row(
            "SELECT COUNT(*) FROM adjudication_audit WHERE event='apply'", [], |r| r.get(0)).unwrap();
        assert_eq!(applies, 0, "apply 审计行不得落库（回滚）");
    }
}

// ═══ /3：wiki/resolve 身份拒 + 写面空间归属 ═══
// 隔离域串扰 实锤：①/mcp wiki_read 工具返回 BETA-WIKI-SECRET 全文（dispatch 注入 space
// 但端点不消费）；②身份经 /mcp memory_link 跨空间建链 ok:true；③write_document/
// add_document 写面无空间归属。本组测试锁修复语义 + root 兼容锚。
#[cfg(test)]
mod crit23_native_scope_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    /// 钉 ST_HOME + 身份 key（ed1/editor/[alpha]）+ wiki 页 + memory.db（crystals）
    fn fx(tag: &str) -> (std::sync::MutexGuard<'static, ()>, std::path::PathBuf) {
        let lock = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_c23n_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(dir.join("wiki")).unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        Connection::open(dir.join("kernel.db")).unwrap()
            .execute_batch("PRAGMA journal_mode=WAL;").unwrap();
        Connection::open(dir.join("memory.db")).unwrap().execute_batch(
            "CREATE TABLE crystals(id TEXT PRIMARY KEY, title TEXT, content TEXT,
               mem_ids TEXT, score REAL, updated_at TEXT, archived INTEGER DEFAULT 0);").unwrap();
        std::fs::write(dir.join("wiki/BETA-WIKI-SECRET.md"), "SECRET-BETA-WIKI-FULLTEXT\n").unwrap();
        std::fs::write(dir.join("remote_access.json"),
            r#"{"enabled":true,"users":{"ed1":{"key":"k_c23n_ed","role":"editor","spaces":["alpha"],"enabled":true}}}"#
        ).unwrap();
        (lock, dir)
    }

    fn id_headers() -> axum::http::HeaderMap {
        let mut h = axum::http::HeaderMap::new();
        h.insert("x-shutong-key", axum::http::HeaderValue::from_static("k_c23n_ed"));
        h
    }

    async fn body_of(r: axum::response::Response) -> (axum::http::StatusCode, serde_json::Value) {
        let st = r.status();
        let v = serde_json::from_slice(
            &axum::body::to_bytes(r.into_body(), usize::MAX).await.unwrap()).unwrap();
        (st, v)
    }

    /// 修2 回归测试（红=修复前 200 全文）：身份 key wiki_read → 403；
    /// 同夹具 root（无身份）照常 200（兼容锚，同函数内对照）
    #[tokio::test]
    async fn crit2_wiki_read_denied_for_identity_root_unchanged() {
        let (_g, _dir) = fx("wiki");
        let (st, v) = body_of(wiki_read_api(id_headers(), axum::http::Uri::default(),
            Json(serde_json::json!({"entity": "BETA-WIKI-SECRET"}))).await).await;
        assert_eq!(st, axum::http::StatusCode::FORBIDDEN, "身份 key 须 403: {v}");
        assert!(v["error"].as_str().unwrap_or("").contains("跨空间全局层"), "可读文案: {v}");
        assert!(!v.to_string().contains("SECRET-BETA-WIKI"), "拒绝体不得携带正文: {v}");
        // root 对照（兼容锚）
        let (st2, v2) = body_of(wiki_read_api(axum::http::HeaderMap::new(),
            axum::http::Uri::default(),
            Json(serde_json::json!({"entity": "BETA-WIKI-SECRET"}))).await).await;
        assert_eq!(st2, axum::http::StatusCode::OK, "root 照常可读: {v2}");
        assert_eq!(v2["found"], serde_json::json!(true), "{v2}");
    }

    /// 修2 回归测试（红=修复前 resolve Wiki/Crystal kind 200 全文）：身份 key resolve
    /// wiki/crystal 两 kind → 403；root resolve wiki → 200（兼容锚）
    #[tokio::test]
    async fn crit2_resolve_wiki_crystal_denied_for_identity() {
        let (_g, dir) = fx("resolve");
        Connection::open(dir.join("memory.db")).unwrap().execute(
            "INSERT INTO crystals(id,title,content,mem_ids,score) VALUES\
             ('c1','标题','正文内容','[]',0.9)", []).unwrap();
        let call = |h: axum::http::HeaderMap, uri: &str| {
            let mut q = std::collections::HashMap::new();
            q.insert("uri".to_string(), uri.to_string());
            object_resolve_api(h, axum::http::Uri::default(), axum::extract::Query(q))
        };
        for uri in ["mem://wiki/BETA-WIKI-SECRET", "mem://crystal/c1"] {
            let (st, v) = body_of(call(id_headers(), uri).await).await;
            assert_eq!(st, axum::http::StatusCode::FORBIDDEN, "{uri} 身份 key 须 403: {v}");
            assert!(v["error"].as_str().unwrap_or("").contains("跨空间全局层"),
                "{uri} 可读文案: {v}");
        }
        // root 对照（兼容锚）：wiki 全文照常解析
        let (st2, v2) = body_of(call(axum::http::HeaderMap::new(),
            "mem://wiki/BETA-WIKI-SECRET").await).await;
        assert_eq!(st2, axum::http::StatusCode::OK, "root resolve wiki 照常: {v2}");
        assert!(v2["detail"]["content"].as_str().unwrap_or("").contains("SECRET-BETA-WIKI"), "{v2}");
    }

    // ── P mem://plan/<id> 身份可达性 ──
    // Plan 归入身份拒（agent 自动化运维面，与 queue 族同语义；Wiki/Crystal
    // 移出放行同款处置）。红=现状 parse 400「未知 mem:// 对象类型」；绿=403 可读文案，
    // root 照常 200。

    /// 身份 key resolve 演化计划 → 403（行在库也拒——拒的是身份可达性，非缺行）
    #[tokio::test]
    async fn plan_resolve_denied_for_identity() {
        let (_g, dir) = fx("plandenied");
        // 造真实 agent_plans 行：证明 403 出自身份闸而非行缺失
        let k = Connection::open(dir.join("kernel.db")).unwrap();
        crate::init_agent_schema(&k);
        k.execute(
            "INSERT INTO agent_tasks(id,title,goal,created_at,updated_at) \
             VALUES('task_pd','巡检任务','目标','2026-10-20','2026-10-20')", []).unwrap();
        k.execute(
            "INSERT INTO agent_plans(id,task_id,version,schedule,status,created_at) \
             VALUES('plan_pd01','task_pd',1,'0 9 * * *','ready','2026-10-20T09:00:00+00:00')",
            []).unwrap();
        let call = |h: axum::http::HeaderMap, uri: &str| {
            let mut q = std::collections::HashMap::new();
            q.insert("uri".to_string(), uri.to_string());
            object_resolve_api(h, axum::http::Uri::default(), axum::extract::Query(q))
        };
        let (st, v) = body_of(call(id_headers(), "mem://plan/plan_pd01").await).await;
        assert_eq!(st, axum::http::StatusCode::FORBIDDEN,
            "身份 key resolve 演化计划须 403（红=现状 400 未知类型）: {v}");
        assert!(v["error"].as_str().unwrap_or("").contains("身份 key 不可用"),
            "403 文案与 Wiki/Crystal 同款可读口径: {v}");
        assert!(!v.to_string().contains("巡检任务"), "拒绝体不得携带计划/任务内容: {v}");
    }

    /// root（本机/无身份）resolve 演化计划 → 200 信封锚（新增面只对 root 开放）。
    #[tokio::test]
    async fn plan_resolve_ok_for_root() {
        let (_g, dir) = fx("planroot");
        let k = Connection::open(dir.join("kernel.db")).unwrap();
        crate::init_agent_schema(&k);
        k.execute(
            "INSERT INTO agent_tasks(id,title,goal,created_at,updated_at) \
             VALUES('task_pr','每日巡检任务','目标','2026-10-20','2026-10-20')", []).unwrap();
        k.execute(
            "INSERT INTO agent_plans(id,task_id,version,schedule,status,next_run_at,created_at) \
             VALUES('plan_0000000001','task_pr',1,'0 9 * * *','ready',\
             '2026-10-21T01:00:00+00:00','2026-10-20T09:00:00+00:00')", []).unwrap();
        let mut q = std::collections::HashMap::new();
        q.insert("uri".to_string(), "mem://plan/plan_0000000001".to_string());
        let (st, v) = body_of(object_resolve_api(axum::http::HeaderMap::new(),
            axum::http::Uri::default(), axum::extract::Query(q)).await).await;
        assert_eq!(st, axum::http::StatusCode::OK, "root resolve 演化计划须 200: {v}");
        assert_eq!(v["object"]["kind"], serde_json::json!("plan"), "{v}");
        assert_eq!(v["object"]["title"], serde_json::json!("每日巡检任务"), "{v}");
        assert_eq!(v["detail"]["task_id"], serde_json::json!("task_pr"), "{v}");
    }

    /// 修3：write_document 覆写守卫（dispatch 注入 scope_spaces 形态）——目标卷 @beta、
    /// 授权集 [alpha] → 越权拒（守卫在模型检查前，无模型亦可判）；root 对照走模型缺失
    /// 文案（零回归锚：root 不受新前置守卫影响）
    #[tokio::test]
    async fn crit3_write_document_scope_guard_via_injected_scope() {
        let (_g, dir) = fx("wd");
        Connection::open(dir.join("kernel.db")).unwrap().execute_batch(
            "CREATE TABLE chunks(id INTEGER PRIMARY KEY, file TEXT, section TEXT, type TEXT,
               date TEXT, text TEXT, vector BLOB, vector_i8 BLOB,
               origin TEXT NOT NULL DEFAULT 'python', alias_tokens TEXT NOT NULL DEFAULT '',
               occurred_start TEXT, occurred_end TEXT,
               space_id TEXT NOT NULL DEFAULT 'default');
             INSERT INTO chunks(file,section,type,date,text,space_id) \
               VALUES('beta-lib.md','s','lib','2026-10-23','beta 卷正文','beta');").unwrap();
        // 身份作用域形态（/mcp dispatch 注入 scope_spaces）：越权拒
        let (st, v) = body_of(write_document_api(axum::http::HeaderMap::new(),
            axum::http::Uri::default(), Json(serde_json::json!(
                {"file": "beta-lib.md", "content": "新正文",
                 "scope_spaces": ["alpha"]}))).await).await;
        assert_eq!(st, axum::http::StatusCode::OK, "校验错走 200+ok:false: {v}");
        assert_eq!(v["ok"], serde_json::json!(false), "跨空间覆写须拒: {v}");
        assert!(v["error"].as_str().unwrap_or("").contains("跨空间写越权"), "可读越权错误: {v}");
        // root 对照（无 scope_spaces）：走模型缺失文案（守卫前置不改变 root 路径首错）
        let (_, v2) = body_of(write_document_api(axum::http::HeaderMap::new(),
            axum::http::Uri::default(), Json(serde_json::json!(
                {"file": "beta-lib.md", "content": "新正文"}))).await).await;
        assert!(v2["error"].as_str().unwrap_or("").contains("请先下载本地检索模型"),
            "root 无作用域不受新守卫影响（模型缺失先报）: {v2}");
    }

    /// 修3 回归测试（红=修复前覆写后 space_id 漂移 default）：write_document_core 覆写
    /// beta 空间卷（root 全权）→ chunks 空间原样保留
    #[test]
    fn crit3_write_document_core_preserves_space() {
        // ST_HOME 钉定须持全局锁（与本 mod 异步测试及其他 mod 串行——裸 set_var 会撕裂
        // 并行测试的 ST_HOME 视图，批跑闪断观测表明）
        let _lock = crate::rules_api::ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_c23n_wdc_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        let k = Connection::open_in_memory().unwrap();
        k.execute_batch(
            "CREATE TABLE chunks(id INTEGER PRIMARY KEY, file TEXT, section TEXT, type TEXT,
               date TEXT, text TEXT, vector BLOB, vector_i8 BLOB,
               origin TEXT NOT NULL DEFAULT 'python', alias_tokens TEXT NOT NULL DEFAULT '',
               occurred_start TEXT, occurred_end TEXT,
               space_id TEXT NOT NULL DEFAULT 'default');
             INSERT INTO chunks(file,section,type,date,text,space_id) \
               VALUES('beta-lib.md','s','lib','2026-10-23','旧正文','beta');").unwrap();
        // inbox 原文（corpus_inbox_dir=ST_HOME 兄弟目录形态，core 只读写文件名）
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        let inbox = dir.parent().unwrap().join("corpus/inbox");
        std::fs::create_dir_all(&inbox).unwrap();
        std::fs::write(inbox.join("beta-lib.md"), "---\ntype: lib\n---\n旧正文").unwrap();
        let r = write_document_core(&k, "beta-lib.md", "全新覆写正文", fake_embed);
        assert_eq!(r["ok"], serde_json::json!(true), "{r}");
        let sp: String = k.query_row(
            "SELECT space_id FROM chunks WHERE file='beta-lib.md' LIMIT 1", [],
            |x| x.get(0)).unwrap();
        assert_eq!(sp, "beta", "覆写后空间归属须保留（原实现漂移 default）: {sp}");
        // 只清自家 ST_HOME；/tmp/corpus 为并行测试共享 inbox（t156 inbox_of 同惯例，不删）
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 修3：add_document 落库空间透传（core 级）——space=alpha 新卷 chunks.space_id=alpha
    ///（红=修复前 INSERT 无 space_id 列恒 default）；root 缺省 default 行为不变
    #[test]
    fn crit3_add_document_core_lands_injected_space() {
        // ST_HOME 钉定须持全局锁（与本 mod 异步测试及其他 mod 串行——裸 set_var 会撕裂
        // 并行测试的 ST_HOME 视图，批跑闪断观测表明）
        let _lock = crate::rules_api::ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_c23n_add_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        let k = Connection::open_in_memory().unwrap();
        k.execute_batch(
            "CREATE TABLE chunks(id INTEGER PRIMARY KEY, file TEXT, section TEXT, type TEXT,
               date TEXT, text TEXT, vector BLOB, vector_i8 BLOB,
               origin TEXT NOT NULL DEFAULT 'python', alias_tokens TEXT NOT NULL DEFAULT '',
               occurred_start TEXT, occurred_end TEXT,
               space_id TEXT NOT NULL DEFAULT 'default');").unwrap();
        let (r, is500) = add_document_core(&k, "身份空间卷", "正文内容。", "note", false, None,
            "alpha", None, fake_embed);
        assert!(!is500 && r["ok"] == serde_json::json!(true), "{r}");
        let f = r["file"].as_str().unwrap().to_string();
        let sp: String = k.query_row("SELECT space_id FROM chunks WHERE file=? LIMIT 1", [&f],
            |x| x.get(0)).unwrap();
        assert_eq!(sp, "alpha", "身份作用域新卷落注入空间（原实现恒 default）: {sp}");
        // root 缺省（default）行为锚
        let (r2, _) = add_document_core(&k, "缺省空间卷", "正文。", "note", false, None,
            "default", None, fake_embed);
        assert_eq!(r2["ok"], serde_json::json!(true), "{r2}");
        let f2 = r2["file"].as_str().unwrap().to_string();
        let sp2: String = k.query_row("SELECT space_id FROM chunks WHERE file=? LIMIT 1", [&f2],
            |x| x.get(0)).unwrap();
        assert_eq!(sp2, "default", "root 缺省 default 不变: {sp2}");
        // 只清自家 ST_HOME；/tmp/corpus 为并行测试共享 inbox（t156 inbox_of 同惯例，不删）
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 修3：add_document kb 同名覆写守卫（core 级）——先例卷 @beta、授权集 [alpha] → 拒；
    /// 授权集含 beta → mode:updated 正常覆写（正当路径锚）
    #[test]
    fn crit3_add_document_kb_overwrite_scope_guard() {
        // ST_HOME 钉定须持全局锁（与本 mod 异步测试及其他 mod 串行——裸 set_var 会撕裂
        // 并行测试的 ST_HOME 视图，批跑闪断观测表明）
        let _lock = crate::rules_api::ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_c23n_kbs_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        let k = Connection::open_in_memory().unwrap();
        k.execute_batch(
            "CREATE TABLE chunks(id INTEGER PRIMARY KEY, file TEXT, section TEXT, type TEXT,
               date TEXT, text TEXT, vector BLOB, vector_i8 BLOB,
               origin TEXT NOT NULL DEFAULT 'python', alias_tokens TEXT NOT NULL DEFAULT '',
               occurred_start TEXT, occurred_end TEXT,
               space_id TEXT NOT NULL DEFAULT 'default');
             INSERT INTO chunks(file,section,type,date,text,space_id) \
               VALUES('2026-10-01-lib-manual-先例卷.md','s','lib','2026-10-01','旧正文','beta');").unwrap();
        let inbox = dir.parent().unwrap().join("corpus/inbox");
        std::fs::create_dir_all(&inbox).unwrap();
        std::fs::write(inbox.join("2026-10-01-lib-manual-先例卷.md"),
            "---\ntype: lib\n---\n旧正文").unwrap();
        let scope_alpha: Vec<String> = vec!["alpha".to_string()];
        let (r, is500) = add_document_core(&k, "先例卷", "新版正文。", "note", true, None,
            "alpha", Some(&scope_alpha), fake_embed);
        assert!(!is500, "{r}");
        assert_eq!(r["ok"], serde_json::json!(false), "先例卷 @beta 越权覆写须拒: {r}");
        assert!(r["error"].as_str().unwrap_or("").contains("跨空间写越权"), "可读错误: {r}");
        // 授权集含 beta：正常覆写（正当路径锚）——覆写后空间保留 beta
        let scope_ab: Vec<String> = vec!["alpha".to_string(), "beta".to_string()];
        let (r2, _) = add_document_core(&k, "先例卷", "新版正文二。", "note", true, None,
            "alpha", Some(&scope_ab), fake_embed);
        assert_eq!(r2["ok"], serde_json::json!(true), "授权集内覆写须成功: {r2}");
        assert_eq!(r2["mode"], serde_json::json!("updated"), "{r2}");
        let sp: String = k.query_row(
            "SELECT space_id FROM chunks WHERE file='2026-10-01-lib-manual-先例卷.md' LIMIT 1",
            [], |x| x.get(0)).unwrap();
        assert_eq!(sp, "beta", "覆写保留先例卷空间: {sp}");
        // 只清自家 ST_HOME；/tmp/corpus 为并行测试共享 inbox（t156 inbox_of 同惯例，不删）
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 修3：doc_supplement 登记守卫（dispatch 注入 scope_spaces 形态）——child @beta、
    /// 授权集 [alpha] → 越权拒（无模型依赖：本端点不查 gguf）
    #[tokio::test]
    async fn crit3_doc_supplement_scope_guard_via_injected_scope() {
        let (_g, dir) = fx("ds");
        Connection::open(dir.join("kernel.db")).unwrap().execute_batch(
            "CREATE TABLE chunks(file TEXT, space_id TEXT NOT NULL DEFAULT 'default');
             INSERT INTO chunks(file,space_id) VALUES('child.md','beta'),('parent.md','alpha');").unwrap();
        let (st, v) = body_of(doc_supplement_api(axum::http::HeaderMap::new(),
            axum::http::Uri::default(), Json(serde_json::json!(
                {"action": "register", "child": "child.md", "parent": "parent.md",
                 "scope_spaces": ["alpha"]}))).await).await;
        assert_eq!(st, axum::http::StatusCode::OK, "校验错走 200+ok:false: {v}");
        assert_eq!(v["ok"], serde_json::json!(false), "child @beta 越权登记须拒: {v}");
        assert!(v["error"].as_str().unwrap_or("").contains("跨空间写越权"), "可读错误: {v}");
    }

    // ── Plan 第二源（adjudication_plans）身份可达性 ──
    // 与 I3 adjudicate_plans 列表同口径：mem_a/mem_b 双侧空间 ∈ 授权集才可见；查无行
    // 按不可见（与列表「隐藏整行」对齐）。红=P 票一刀切 403（agent 运维面文案）；
    // 绿=授权内 200 / 越权·缺行 403 治理面文案。agent_plans 源维持身份拒（P 票零回归锚）。

    /// crit23 fx 只建 crystals——补 memories + adjudication_plans（生产同型最小超集）
    fn gov_tables(dir: &std::path::Path) {
        Connection::open(dir.join("memory.db")).unwrap().execute_batch(
            "CREATE TABLE IF NOT EXISTS memories(id TEXT PRIMARY KEY, title TEXT, content TEXT,
               type TEXT, status TEXT DEFAULT 'active', created_at TEXT DEFAULT '',
               space_id TEXT DEFAULT 'default');
             CREATE TABLE IF NOT EXISTS adjudication_plans(plan_id TEXT PRIMARY KEY,
               mem_a TEXT, mem_b TEXT, action TEXT, note TEXT, created_at TEXT, status TEXT,
               ver_a TEXT DEFAULT '', ver_b TEXT DEFAULT '',
               expires_at TEXT NOT NULL DEFAULT '', applied_result TEXT DEFAULT '');").unwrap();
    }
    fn ins_gov_mem(dir: &std::path::Path, id: &str, space: &str) {
        Connection::open(dir.join("memory.db")).unwrap().execute(
            "INSERT INTO memories(id,title,content,type,created_at,space_id) \
             VALUES(?,?,?,'fact','2026-10-20T00:00:00+00:00',?)",
            rusqlite::params![id, format!("t_{id}"), format!("c_{id}"), space]).unwrap();
    }
    fn ins_gov_plan(dir: &std::path::Path, id: &str, a: &str, b: &str, note: &str) {
        // 报障链路同型：plan_+10hex（api_mem.rs adjudicate 建单形态）
        Connection::open(dir.join("memory.db")).unwrap().execute(
            "INSERT INTO adjudication_plans(plan_id,mem_a,mem_b,action,note,created_at,status,\
             ver_a,ver_b,expires_at,applied_result) VALUES(?,?,?,?,?,?,\
             'pending','va','vb','2099-01-01T00:00:00+00:00','')",
            rusqlite::params![id, a, b, "keep_memory", note, "2026-10-21T09:00:00+00:00"]).unwrap();
    }

    /// 身份 [alpha] + 审裁计划双 mem 同属 alpha → 200 信封（红=P 票一刀切 403）
    #[tokio::test]
    async fn p2_plan_adjudication_identity_in_scope_ok() {
        let (_g, dir) = fx("p2adja");
        gov_tables(&dir);
        ins_gov_mem(&dir, "mem_a1", "alpha");
        ins_gov_mem(&dir, "mem_b1", "alpha");
        ins_gov_plan(&dir, "plan_inscope01", "mem_a1", "mem_b1", "ALPHA-PLAN-NOTE");
        let call = |h: axum::http::HeaderMap, uri: &str| {
            let mut q = std::collections::HashMap::new();
            q.insert("uri".to_string(), uri.to_string());
            object_resolve_api(h, axum::http::Uri::default(), axum::extract::Query(q))
        };
        let (st, v) = body_of(call(id_headers(), "mem://plan/plan_inscope01").await).await;
        assert_eq!(st, axum::http::StatusCode::OK,
            "授权空间内审裁计划身份 key 须 200（红=P 票一刀切 403）: {v}");
        assert_eq!(v["object"]["kind"], serde_json::json!("plan"), "{v}");
        assert!(v["object"]["title"].as_str().unwrap_or("").starts_with("审裁计划："),
            "title=审裁计划：{{action 中文}}: {v}");
        assert_eq!(v["object"]["space_id"], serde_json::json!("alpha"), "{v}");
        assert_eq!(v["detail"]["mem_a"], serde_json::json!("mem_a1"), "{v}");
    }

    /// 身份 [alpha] + 计划记忆落 beta → 403 治理面文案（红=403 但文案是 agent 运维面——
    /// 断言「治理面」抓语义错误）；note SECRET 不得入拒绝体
    #[tokio::test]
    async fn p2_plan_adjudication_identity_out_of_scope_403() {
        let (_g, dir) = fx("p2adja2");
        gov_tables(&dir);
        ins_gov_mem(&dir, "mem_b2", "beta");
        ins_gov_mem(&dir, "mem_b3", "beta");
        ins_gov_plan(&dir, "plan_beta00001", "mem_b2", "mem_b3", "SECRET-BETA-PLAN-NOTE");
        let call = |h: axum::http::HeaderMap, uri: &str| {
            let mut q = std::collections::HashMap::new();
            q.insert("uri".to_string(), uri.to_string());
            object_resolve_api(h, axum::http::Uri::default(), axum::extract::Query(q))
        };
        let (st, v) = body_of(call(id_headers(), "mem://plan/plan_beta00001").await).await;
        assert_eq!(st, axum::http::StatusCode::FORBIDDEN, "越权审裁计划须 403: {v}");
        assert!(v["error"].as_str().unwrap_or("").contains("治理面"),
            "文案统一治理面口径（红=P 票 agent 运维面文案）: {v}");
        assert!(!v.to_string().contains("SECRET-BETA-PLAN-NOTE"), "拒绝体不得携带 note: {v}");
    }

    /// 计划行在但 mem_a/mem_b 记忆已删（查无行）→ 403 治理面（I3 列表「隐藏整行」
    /// 同口径：无法证明归属宁拒不放；root 对照照常 200 兼容锚）
    #[tokio::test]
    async fn p2_plan_adjudication_missing_mem_rows_denied_root_unchanged() {
        let (_g, dir) = fx("p2adja3");
        gov_tables(&dir);
        // 不造 memories 行（孤儿计划形态）
        ins_gov_plan(&dir, "plan_orphan012", "mem_gone1", "mem_gone2", "注");
        let call = |h: axum::http::HeaderMap, uri: &str| {
            let mut q = std::collections::HashMap::new();
            q.insert("uri".to_string(), uri.to_string());
            object_resolve_api(h, axum::http::Uri::default(), axum::extract::Query(q))
        };
        let (st, v) = body_of(call(id_headers(), "mem://plan/plan_orphan012").await).await;
        assert_eq!(st, axum::http::StatusCode::FORBIDDEN,
            "查无行按不可见（列表隐藏整行对齐）: {v}");
        assert!(v["error"].as_str().unwrap_or("").contains("治理面"), "治理面文案: {v}");
        // root 对照（兼容锚）：root/本机不受身份闸约束，行在即 200
        let (st2, v2) = body_of(call(axum::http::HeaderMap::new(), "mem://plan/plan_orphan012").await).await;
        assert_eq!(st2, axum::http::StatusCode::OK, "root 照常 200: {v2}");
    }

    // ── mem://pending/<id> 身份可达性（行空间 ∈ 授权集，I3 pending_resolve 同口径）──

    /// root（本机）→ 200 信封（红=现状 parse 400「未知 mem:// 对象类型」）
    #[tokio::test]
    async fn p2_pending_resolve_ok_for_root() {
        let (_g, dir) = fx("p2pend");
        let k = Connection::open(dir.join("kernel.db")).unwrap();
        crate::ensure_pending(&k);
        k.execute(
            "INSERT INTO pending(id,title,content,type,importance,confidence,source_ref,created_at,space_id) \
             VALUES('pendroot0001','待确认标题','PENDING-ROOT-BODY','fact',0.5,0.9,'s.md',\
             '2026-10-21T08:00:00+00:00','default')", []).unwrap();
        let mut q = std::collections::HashMap::new();
        q.insert("uri".to_string(), "mem://pending/pendroot0001".to_string());
        let (st, v) = body_of(object_resolve_api(axum::http::HeaderMap::new(),
            axum::http::Uri::default(), axum::extract::Query(q)).await).await;
        assert_eq!(st, axum::http::StatusCode::OK, "root resolve 待确认条目须 200: {v}");
        assert_eq!(v["object"]["kind"], serde_json::json!("pending"), "{v}");
        assert_eq!(v["object"]["title"], serde_json::json!("待确认标题"), "{v}");
        assert_eq!(v["detail"]["content"], serde_json::json!("PENDING-ROOT-BODY"), "{v}");
    }

    /// 身份 [alpha] + 行空间 alpha → 200（红=现状 400）；行空间 beta → 403（红=现状 400）
    #[tokio::test]
    async fn p2_pending_resolve_identity_space_gate() {
        let (_g, dir) = fx("p2pend2");
        let k = Connection::open(dir.join("kernel.db")).unwrap();
        crate::ensure_pending(&k);
        k.execute(
            "INSERT INTO pending(id,title,content,type,created_at,space_id) VALUES\
             ('pendalpha001','α待确认','ALPHA-PENDING-BODY','fact','2026-10-21T08:00:00+00:00','alpha')",
            []).unwrap();
        k.execute(
            "INSERT INTO pending(id,title,content,type,created_at,space_id) VALUES\
             ('pendbeta0001','β待确认','SECRET-BETA-PENDING','fact','2026-10-21T08:00:00+00:00','beta')",
            []).unwrap();
        let call = |h: axum::http::HeaderMap, uri: &str| {
            let mut q = std::collections::HashMap::new();
            q.insert("uri".to_string(), uri.to_string());
            object_resolve_api(h, axum::http::Uri::default(), axum::extract::Query(q))
        };
        let (st, v) = body_of(call(id_headers(), "mem://pending/pendalpha001").await).await;
        assert_eq!(st, axum::http::StatusCode::OK,
            "授权空间内待确认条目身份 key 须 200（红=现状 parse 400）: {v}");
        assert_eq!(v["object"]["space_id"], serde_json::json!("alpha"), "{v}");
        let (st2, v2) = body_of(call(id_headers(), "mem://pending/pendbeta0001").await).await;
        assert_eq!(st2, axum::http::StatusCode::FORBIDDEN,
            "他空间待确认条目须 403（红=现状 parse 400）: {v2}");
        assert!(v2["error"].as_str().unwrap_or("").contains("可访问空间"),
            "可读文案（I3 pending_resolve 同口径）: {v2}");
        assert!(!v2.to_string().contains("SECRET-BETA-PENDING"), "拒绝体不得携带正文: {v2}");
    }

    fn fake_embed(texts: &[String]) -> Vec<Vec<f32>> {
        vec![vec![0.25f32, 0.5, 0.75, 1.0]; texts.len()]
    }
}

// ═══ ：wiki_list/stats 身份分支（api_native 域）═══
// 回归测试：wiki_list 身份 403（红=修复前 200 全库索引）；stats 身份裁剪（红=修复前
// 全量六项跨空间计数）；root 对照锚（无身份头形状逐字不变）。
#[cfg(test)]
mod i2_native_global_guard_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    /// 钉 ST_HOME + 身份 key（edi2/editor/[alpha]）+ kernel.db/memory.db 最小表
    fn fx(tag: &str) -> (std::sync::MutexGuard<'static, ()>, std::path::PathBuf) {
        let lock = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_i2n_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(dir.join("wiki")).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        Connection::open(dir.join("kernel.db")).unwrap().execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE memories(id TEXT); CREATE TABLE kg_entities(id TEXT);
             CREATE TABLE kg_relations(id TEXT); CREATE TABLE chunks(file TEXT, date TEXT);
             INSERT INTO memories VALUES('m1'),('m2');
             INSERT INTO kg_entities VALUES('e1');
             CREATE TABLE cooccur(a TEXT, b TEXT, n INTEGER);
             CREATE TABLE query_log(ts TEXT); CREATE TABLE llm_usage(ts TEXT, tokens_in INTEGER, tokens_out INTEGER);").unwrap();
        Connection::open(dir.join("memory.db")).unwrap().execute_batch(
            "CREATE TABLE crystals(id TEXT); CREATE TABLE flags(id TEXT, status TEXT);
             INSERT INTO flags VALUES('f1','open');").unwrap();
        std::fs::write(dir.join("wiki/BETA-I2-WIKI.md"), "I2-WIKI-SECRET").unwrap();
        std::fs::write(dir.join("remote_access.json"),
            r#"{"enabled":true,"users":{"edi2":{"key":"k_i2_ed","role":"editor","spaces":["alpha"],"enabled":true}}}"#
        ).unwrap();
        (lock, dir)
    }

    fn id_headers() -> axum::http::HeaderMap {
        let mut h = axum::http::HeaderMap::new();
        h.insert("x-shutong-key", axum::http::HeaderValue::from_static("k_i2_ed"));
        h
    }

    async fn body_of(r: axum::response::Response) -> (axum::http::StatusCode, serde_json::Value) {
        let st = r.status();
        let v = serde_json::from_slice(
            &axum::body::to_bytes(r.into_body(), usize::MAX).await.unwrap()).unwrap();
        (st, v)
    }

    /// wiki_list：身份 403（红=修复前 200 全库索引）；root 对照 200 含页名（兼容锚）
    #[tokio::test]
    async fn i2_wiki_list_denied_for_identity_root_unchanged() {
        let (_g, _dir) = fx("wl");
        let (st, v) = body_of(wiki_list_api(id_headers(), axum::http::Uri::default()).await).await;
        assert_eq!(st, axum::http::StatusCode::FORBIDDEN, "身份 key 须 403: {v}");
        assert!(v["error"].as_str().unwrap_or("").contains("跨空间全局层"), "可读文案: {v}");
        assert!(!v.to_string().contains("BETA-I2-WIKI"), "拒绝体不得携带清单: {v}");
        // root 对照（兼容锚）
        let (st2, v2) = body_of(wiki_list_api(axum::http::HeaderMap::new(),
            axum::http::Uri::default()).await).await;
        assert_eq!(st2, axum::http::StatusCode::OK, "root 照常可读: {v2}");
        assert!(v2.to_string().contains("BETA-I2-WIKI"), "root 全量清单: {v2}");
    }

    /// stats：身份裁剪（红=修复前六项跨空间计数全量）——六键剥除、纯全局键保留；
    /// root 对照全量形状（兼容锚，x1_stats_api_shape 同口径另证）
    #[tokio::test]
    async fn i2_stats_trim_for_identity_root_full() {
        let (_g, _dir) = fx("st");
        let Json(v) = stats_api(id_headers(), axum::http::Uri::default()).await;
        for k in ["memories", "entities", "relations", "corpus_files", "crystals", "open_flags"] {
            assert!(v.get(k).is_none(), "身份下跨空间聚合计数 {k} 须剥除: {v}");
        }
        for k in ["queries", "llm", "backend", "version"] {
            assert!(v.get(k).is_some(), "纯全局运维键 {k} 须保留: {v}");
        }
        // root 对照（兼容锚）：六项计数照常
        let Json(v2) = stats_api(axum::http::HeaderMap::new(), axum::http::Uri::default()).await;
        assert_eq!(v2["memories"], serde_json::json!(2), "{v2}");
        assert_eq!(v2["entities"], serde_json::json!(1), "{v2}");
        assert_eq!(v2["open_flags"], serde_json::json!(1), "{v2}");
    }
}

// ═══ ：MCP 通道检索联想面跨空间标题泄漏 ═══
// 根因链：search_api 仅在身份 key 直连（identity_principal_of）时压 SEARCH_SPACE_SCOPE；
// /mcp 身份经机器令牌内部分发（api_kg mcp_http_api → mcp_tools call_kernel）到端点
// identity_principal_of=None，dispatch 权威注入的 body.scope_spaces 此前无消费点 →
// related 联想面（related.rs spaces_pred 读 SEARCH_SPACE_SCOPE）空栈不收口：idb（双授权）
// 合法建 alpha↔beta same_topic link 后，ida（仅授权 alpha）经 /mcp search_work_memory
// 命中 alpha 记忆时 related 带出 beta 秘密记忆标题+uri（直连同参 related=[]，两通道分叉，
// 黑盒观测表明；trim=true 不受影响——related 被剥）。修复=search_scope_resolve 第二通道
// 消费 body.scope_spaces（写面 write_scope_spaces 同型，I1 context_bundle/context_pack
// 内部分发先例）。回归测试：红=分发形态 scope=None 联想带出 beta；绿=授权集压栈无 beta。
#[cfg(test)]
mod fix1_search_scope_tests {
    use super::*;
    use crate::related::{related_for_memory_with, search_spaces_enter};
    use crate::rules_api::ST_HOME_TEST_LOCK;

    /// 夹具：钉 ST_HOME + 身份 key（edf1/editor/[alpha]）+ memory.db 双空间 泄漏场景
    ///（alpha 命中记忆 + beta 秘密记忆 + same_topic active link 双向）+ spaces 表
    fn fx(tag: &str) -> (std::sync::MutexGuard<'static, ()>, std::path::PathBuf) {
        let lock = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_f1s_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        Connection::open(dir.join("memory.db")).unwrap().execute_batch(
            "CREATE TABLE spaces(id TEXT PRIMARY KEY, name TEXT DEFAULT '',
               sharing TEXT DEFAULT 'strict', archived INTEGER DEFAULT 0);
             INSERT INTO spaces(id,name) VALUES('alpha','甲空间'),('beta','乙空间');
             CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT,
               type TEXT DEFAULT 'fact', importance REAL DEFAULT 0.5, labels TEXT DEFAULT '',
               created_at TEXT DEFAULT '', status TEXT DEFAULT 'active', supersedes TEXT DEFAULT '',
               is_latest INTEGER DEFAULT 1, space_id TEXT DEFAULT 'default');
             CREATE TABLE links(src TEXT, dst TEXT, relation TEXT, title TEXT DEFAULT '',
               created_at TEXT, confidence REAL DEFAULT 1.0, status TEXT DEFAULT 'active',
               PRIMARY KEY(src, dst, relation));
             CREATE TABLE crystals(id TEXT PRIMARY KEY, title TEXT, content TEXT,
               mem_ids TEXT, score REAL DEFAULT 0, updated_at TEXT DEFAULT '');
             INSERT INTO memories(id,title,content,space_id) VALUES
               ('m_a','ALPHA-HIT-MEM','alpha 正文','alpha'),
               ('m_b','BETA-SECRET-MEM','beta 秘密正文','beta');
             INSERT INTO links(src,dst,relation,status) VALUES
               ('m_a','m_b','same_topic','active'),('m_b','m_a','same_topic','active');").unwrap();
        std::fs::write(dir.join("remote_access.json"),
            r#"{"enabled":true,"users":{"edf1":{"key":"k_f1_ed","role":"editor","spaces":["alpha"],"enabled":true}}}"#
        ).unwrap();
        (lock, dir)
    }

    fn id_headers() -> axum::http::HeaderMap {
        let mut h = axum::http::HeaderMap::new();
        h.insert("x-shutong-key", axum::http::HeaderValue::from_static("k_f1_ed"));
        h
    }

    /// 泄漏形状自证（ 机制锚）：空栈（全权）下 related_for_memory_with 带出 beta——
    /// 证明夹具确为泄漏形态，下方收口断言的「无 beta」不是空夹具假绿
    #[test]
    fn fix1_fixture_leak_shape_anchor() {
        let (_g, dir) = fx("leakshape");
        let m = Connection::open(dir.join("memory.db")).unwrap();
        let k = Connection::open_in_memory().unwrap();
        let rel = related_for_memory_with(&m, &k, "m_a", false, false);
        assert_eq!(rel.len(), 1, "same_topic active link 入联想: {rel:?}");
        assert_eq!(rel[0]["title"], serde_json::json!("BETA-SECRET-MEM"), "空栈=现状泄漏形态: {rel:?}");
        assert_eq!(rel[0]["uri"], serde_json::json!("mem://memory/m_b"), "{rel:?}");
    }

    /// 红（现状泄漏形态）：/mcp 内部分发形态——无身份头（机器令牌），body 携 dispatch
    /// 权威注入的 scope_spaces=["alpha"]：解析须出授权集；按 search_api 闭包同款压栈后
    /// related 不得带出 beta（红=修复前 scope=None → related 含 BETA-SECRET-MEM）
    #[test]
    fn fix1_dispatch_scope_spaces_pressed_no_beta_related() {
        let (_g, dir) = fx("disp");
        let body = serde_json::json!(
            {"query": "alpha", "space": "alpha", "scope_spaces": ["alpha"]});
        let (space, scope) = search_scope_resolve(&axum::http::HeaderMap::new(),
            &axum::http::Uri::default(), &body).expect("分发注入形态须解析成功");
        assert_eq!(space.as_deref(), Some("alpha"), "space 原样透传（主道过滤不在本通道加闸）");
        assert_eq!(scope.as_deref(), Some(&["alpha".to_string()][..]),
            "红=修复前 None（dispatch 注入的 scope_spaces 无消费点）");
        // search_api 闭包同款压栈（：spawn_blocking 内 search_spaces_enter 守卫语义）
        let m = Connection::open(dir.join("memory.db")).unwrap();
        let k = Connection::open_in_memory().unwrap();
        let rel = { let _g = search_spaces_enter(scope.as_deref());
            related_for_memory_with(&m, &k, "m_a", false, false) };
        assert!(rel.iter().all(|r| r["title"] != serde_json::json!("BETA-SECRET-MEM")
            && r["uri"] != serde_json::json!("mem://memory/m_b")),
            "联想面不得带出他空间（beta）标题/uri: {rel:?}");
    }

    /// 第一通道不变锚：身份 key 直连（无 body.scope_spaces）→ space 闸校验/注入 +
    /// 授权集照常出
    #[test]
    fn fix1_identity_direct_channel_unchanged() {
        let (_g, _dir) = fx("iddirect");
        // 未指定 space → gate 注入首个授权空间；授权集随行
        let body = serde_json::json!({"query": "alpha"});
        let (space, scope) = search_scope_resolve(&id_headers(), &axum::http::Uri::default(), &body)
            .expect("授权空间内解析成功");
        assert_eq!(space.as_deref(), Some("alpha"), "gate 注入首个授权空间（既有锚）");
        assert_eq!(scope.as_deref(), Some(&["alpha".to_string()][..]), "第一通道授权集照常");
        // 显式越权 space → Err 原样上抛（handler 先行返回 {"error"} 形状不变）
        let bad = serde_json::json!({"query": "x", "space": "beta"});
        let err = search_scope_resolve(&id_headers(), &axum::http::Uri::default(), &bad)
            .expect_err("越权须 Err");
        assert!(err.contains("不在该身份可访问范围"), "可读文案不变: {err}");
    }

    /// 两来源并存以身份链为准：身份直连且自带伪造 scope_spaces=["beta"] → 授权集取
    /// principal.spaces（["alpha"]），body 值忽略（write_scope_spaces「principal 优先」
    /// 同判据——自带字段只可能收窄不可能放宽）
    #[test]
    fn fix1_identity_channel_wins_over_body() {
        let (_g, _dir) = fx("idwins");
        let body = serde_json::json!({"query": "x", "scope_spaces": ["beta"]});
        let (space, scope) = search_scope_resolve(&id_headers(), &axum::http::Uri::default(), &body)
            .expect("身份直连解析成功");
        assert_eq!(space.as_deref(), Some("alpha"), "space 走第一通道 gate 注入");
        assert_eq!(scope.as_deref(), Some(&["alpha".to_string()][..]),
            "并存时以身份链为准（body 值忽略，防自带放宽）");
    }

    /// 零变化兼容锚：root/本机（无身份头、无该字段）→ space 原样、scope=None（全权不收口）
    #[test]
    fn fix1_root_no_field_zero_change() {
        let (_g, _dir) = fx("root");
        let h = axum::http::HeaderMap::new();
        let u = axum::http::Uri::default();
        let (space, scope) = search_scope_resolve(&h, &u, &serde_json::json!({"query": "x"}))
            .expect("root 解析成功");
        assert!(space.is_none() && scope.is_none(), "无 space 无 scope=全权原样: ({space:?},{scope:?})");
        let (space2, scope2) = search_scope_resolve(&h, &u, &serde_json::json!({"query": "x", "space": "beta"}))
            .expect("root 解析成功");
        assert_eq!(space2.as_deref(), Some("beta"), "root 显式 space 原样透传");
        assert!(scope2.is_none(), "root 不收口（联想行为零变化）");
    }

    /// 第二通道通配归一：body.scope_spaces=["*"]（root/机器令牌自限自带或未来注入形态）
    /// → None（G2 root 轨语义，防「"*" 查无数据」家族经检索面复燃）；空集同 None
    #[test]
    fn fix1_wildcard_and_empty_body_normalized_none() {
        let (_g, _dir) = fx("wc");
        let h = axum::http::HeaderMap::new();
        let u = axum::http::Uri::default();
        let (space, scope) = search_scope_resolve(&h, &u,
            &serde_json::json!({"query": "x", "scope_spaces": ["*"]})).expect("解析成功");
        assert!(scope.is_none(), "通配归一 None（root 轨）: {scope:?}");
        assert!(space.is_none(), "space 不受通配字段影响");
        let (_, scope2) = search_scope_resolve(&h, &u,
            &serde_json::json!({"query": "x", "scope_spaces": []})).expect("解析成功");
        assert!(scope2.is_none(), "空集=None（全权，与写面同判）");
        // 字符串形态非 POST 注入通道（dispatch POST 只注数组）→ None（数组形态单源判据）
        let (_, scope3) = search_scope_resolve(&h, &u,
            &serde_json::json!({"query": "x", "scope_spaces": "alpha"})).expect("解析成功");
        assert!(scope3.is_none(), "非数组形态不消费（写面 write_scope_spaces 同判）");
    }

    /// write_scope_spaces 拆单源后行为不变锚（既有 G2 用例在 auth.rs 另证，此处钉
    /// 检索面同源：dispatch_scope_spaces 与 write_scope_spaces 第二通道同值）
    #[test]
    fn fix1_dispatch_helper_same_shape_as_write_face() {
        let (_g, _dir) = fx("helper");
        let h = axum::http::HeaderMap::new();
        let u = axum::http::Uri::default();
        for b in [serde_json::json!({"scope_spaces": ["alpha"]}),
                  serde_json::json!({"scope_spaces": ["*"]}),
                  serde_json::json!({}),
                  serde_json::json!({"scope_spaces": [1, null]})] {
            assert_eq!(dispatch_scope_spaces(&b), write_scope_spaces(&h, &u, &b),
                "第二通道单源：写面/检索面同参同值（body={b}）");
        }
        assert_eq!(dispatch_scope_spaces(&serde_json::json!({"scope_spaces": ["alpha"]})),
            Some(vec!["alpha".to_string()]), "数组形态照常解析");
    }
}

// ═══ ：/api/remember owner 解析链 ═══
// memories.owner 历史恒落 DDL 缺省 'shared'（多身份后作者溯源缺失）。此处接线：
// 身份 key 通道 owner=身份 user 名；root/本机='root'；author=声明性归因覆盖；
// /mcp 身份分发注入 body.scope_owner（机器令牌到达端点）。响应回显实际生效 owner。
#[cfg(test)]
mod o_remember_owner_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    /// 钉 ST_HOME + 身份 key bot_demo/editor/[alpha]（钉定环境无 gguf → handler
    /// 早退分支携带 owner 回显，行为断言免模型）
    fn fx(tag: &str) -> (std::sync::MutexGuard<'static, ()>, std::path::PathBuf) {
        let lock = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_oown_{tag}_{}", &crate::obs::uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        std::fs::write(dir.join("remote_access.json"),
            r#"{"enabled":true,"users":{"bot_demo":{"key":"k_o_bot_demo","role":"editor","spaces":["alpha"],"enabled":true}}}"#
        ).unwrap();
        (lock, dir)
    }

    fn id_headers() -> axum::http::HeaderMap {
        let mut h = axum::http::HeaderMap::new();
        h.insert("x-shutong-key", axum::http::HeaderValue::from_static("k_o_bot_demo"));
        h
    }

    /// root/本机缺省锚：响应回显 owner="root"（红=现状响应无 owner 字段）
    #[tokio::test]
    async fn o_remember_api_root_defaults_to_root() {
        let (_g, _dir) = fx("root");
        let Json(r) = remember_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            Json(serde_json::json!({"content": "O票 root 归因正文"}))).await;
        assert_eq!(r["ok"], serde_json::json!(false), "无模型环境早退: {r}");
        assert_eq!(r["owner"], serde_json::json!("root"),
            "root/本机通道 owner=root: {r}");
    }

    /// 身份 key 直连臂（纵深防御——middleware 白名单现不放行本端点，handler 同口径
    /// 先行，白名单未来演进时两面一致）：owner=身份 user 名
    #[tokio::test]
    async fn o_remember_api_identity_key_owner() {
        let (_g, _dir) = fx("ident");
        let Json(r) = remember_api(id_headers(), axum::http::Uri::default(),
            Json(serde_json::json!({"content": "O票身份归因正文"}))).await;
        assert_eq!(r["owner"], serde_json::json!("bot_demo"),
            "身份通道 owner=身份 user 名: {r}");
    }

    /// author 声明性覆盖：人工归因优先于通道身份（允许归因他人名——归因是声明性的
    /// 非授权，响应回显实际生效值供调用方核对）
    #[tokio::test]
    async fn o_remember_api_author_overrides_identity() {
        let (_g, _dir) = fx("author");
        let Json(r) = remember_api(id_headers(), axum::http::Uri::default(),
            Json(serde_json::json!({"content": "O票正文", "author": "alice"}))).await;
        assert_eq!(r["owner"], serde_json::json!("alice"),
            "author 覆盖优先于身份通道: {r}");
    }

    /// /mcp 分发注入臂：机器令牌形态 body.scope_owner（无身份头）→ owner=注入值；
    /// 调用方自带 scope_owner 与 author 并存时 author 仍优先（声明性最高）
    #[tokio::test]
    async fn o_remember_api_dispatch_scope_owner() {
        let (_g, _dir) = fx("scope");
        let Json(r) = remember_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            Json(serde_json::json!({"content": "O票正文", "scope_owner": "bot_demo"}))).await;
        assert_eq!(r["owner"], serde_json::json!("bot_demo"),
            "分发注入 scope_owner 生效（机器令牌通道）: {r}");
        let Json(r2) = remember_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            Json(serde_json::json!({"content": "O票正文", "scope_owner": "bot_demo", "author": "alice"}))).await;
        assert_eq!(r2["owner"], serde_json::json!("alice"),
            "author 优先级高于注入 scope_owner: {r2}");
    }
}

// ═══ ：trim 车道配额双向回填 + 记忆车道截断契约 ═══
// G-2：trim 配额单向回填——记忆未用名额让给语料已实现（quota_mem 已 .min(mem_len)），
// 语料未用名额不回填记忆：纯记忆场景（7 记忆 0 chunk）top_n=1/2/5 实测 0/1/2 条，与
// 注释「不足名额让给对方」及 MCP 描述「trim:true 时为总数上限」矛盾。修复=
// 双向回填：语料余量回填记忆（上限 min(cap, mem_len)），总输出 ≤cap 且尽量填满。
// G-3：related.rs 记忆车道恒 chars.take(200) 且无标记——trim:false 全文契约不存在
//（「换关键词或去 trim 全量确认」路径对记忆不成立）、trim:true 的 text_truncated 标记
// 被上游截断吞掉（268 字正文实测恒 200 无标记）。修复=记忆车道与 chunk 同契约：
// related.rs 出全文，trim:true 在 trim_slim_hits 统一截 200+标记。
#[cfg(test)]
mod fix2_trim_contract_tests {
    use super::*;
    use crate::related::do_memory_hybrid_hits;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    fn mem_hit(id: &str, text: &str) -> serde_json::Value {
        serde_json::json!({"kind": "memory", "id": id, "text": text})
    }
    fn chunk_hit(id: &str, text: &str) -> serde_json::Value {
        serde_json::json!({"kind": "chunk", "id": id, "text": text})
    }
    fn lane_of(h: &serde_json::Value) -> &str { h["kind"].as_str().unwrap_or("?") }
    fn lane_count(v: &[serde_json::Value], kind: &str) -> usize {
        v.iter().filter(|h| lane_of(h) == kind).count()
    }

    // ── G-2：配额双向回填（纯函数，无夹具）──

    /// G-2 红测（修复前 0/1/2）：纯记忆场景 7 记忆 0 chunk，cap∈{1,2,5} → 恰好
    /// {1,2,5} 条全记忆（语料未用名额回填记忆，上限 min(cap, mem_len)）
    #[test]
    fn fix2_pure_memory_backfill_fills_quota() {
        for (cap, want) in [(1usize, 1usize), (2usize, 2usize), (5usize, 5usize)] {
            let hits: Vec<_> = (0..7).map(|i| mem_hit(&format!("m{i}"), "正文")).collect();
            let kept = trim_slim_hits(hits, cap);
            assert_eq!(kept.len(), want, "cap={cap} 纯记忆 7 条须回填至 {want} 条: {kept:?}");
            assert_eq!(lane_count(&kept, "memory"), want, "回填条目全为记忆: {kept:?}");
        }
    }

    /// 精排组合分实验combo 诊断块=归因面（与 breakdown 同类，非出处）——trim 剥除；
    /// 正文/出处保留面不受影响（B1 黑名单口径：新增剥除字段不得划入出处）
    #[test]
    fn rerank_combo_diag_stripped_by_trim() {
        let hits = vec![serde_json::json!({"kind": "chunk", "id": 1, "file": "f.md",
            "text": "正文文本", "combo": {"nb": 1.0, "src": 1.0}})];
        let kept = trim_slim_hits(hits, 1);
        assert!(kept[0].get("combo").is_none(), "combo 归因面 trim 剥除: {kept:?}");
        assert_eq!(kept[0]["file"], "f.md", "出处保留面幸存");
        assert!(kept[0].get("text").is_some(), "正文保留");
    }

    /// G-2 对照锚（既有车道保底语义不回退）：3 记忆 3 chunk cap=4 → 2 记忆 + 2 chunk
    /// （两车道各保底 cap/2，语料用满自身名额无回填），总输出 =cap
    #[test]
    fn fix2_mixed_lanes_guarantee_unchanged() {
        let hits = vec![mem_hit("m0", "a"), mem_hit("m1", "b"), mem_hit("m2", "c"),
                        chunk_hit("c0", "d"), chunk_hit("c1", "e"), chunk_hit("c2", "f")];
        let kept = trim_slim_hits(hits, 4);
        assert_eq!(kept.len(), 4, "cap=4 总数上限: {kept:?}");
        assert_eq!(lane_count(&kept, "memory"), 2, "记忆保底 2: {kept:?}");
        assert_eq!(lane_count(&kept, "chunk"), 2, "语料保底 2: {kept:?}");
    }

    /// G-2 回填混合臂：3 记忆 1 chunk cap=4 → 语料 1 条用不满 2 名额，余 1 回填记忆
    /// → 3 记忆 + 1 chunk（总输出填满至 min(cap, 库存)）
    #[test]
    fn fix2_mixed_backfill_chunk_remainder_to_memory() {
        let hits = vec![mem_hit("m0", "a"), mem_hit("m1", "b"), mem_hit("m2", "c"),
                        chunk_hit("c0", "d")];
        let kept = trim_slim_hits(hits, 4);
        assert_eq!(kept.len(), 4, "尽量填满: {kept:?}");
        assert_eq!(lane_count(&kept, "memory"), 3, "语料余量回填记忆: {kept:?}");
        assert_eq!(lane_count(&kept, "chunk"), 1, "语料自身名额不受回填挤占: {kept:?}");
    }

    /// G-2 既有方向锚（记忆未用名额让语料， 原语义零变化）：1 记忆 7 chunk
    /// cap=4 → 1 记忆 + 3 chunk（反向回填不存在——语料名额只多不少）
    #[test]
    fn fix2_memory_shortfall_goes_to_chunk_unchanged() {
        let hits: Vec<_> = std::iter::once(mem_hit("m0", "a"))
            .chain((0..7).map(|i| chunk_hit(&format!("c{i}"), "x"))).collect();
        let kept = trim_slim_hits(hits, 4);
        assert_eq!(kept.len(), 4);
        assert_eq!(lane_count(&kept, "memory"), 1);
        assert_eq!(lane_count(&kept, "chunk"), 3);
    }

    /// G-2 富余锚：2 记忆 1 chunk cap=5（cap>库存）→ 全部 3 条出（≤cap 且尽量填满）
    #[test]
    fn fix2_cap_exceeds_stock_returns_all() {
        let hits = vec![mem_hit("m0", "a"), mem_hit("m1", "b"), chunk_hit("c0", "d")];
        let kept = trim_slim_hits(hits, 5);
        assert_eq!(kept.len(), 3, "库存 3 < cap=5 须全出: {kept:?}");
    }

    /// ③ 剥字段+截断形状锚：268 字文本截 200 带
    /// text_truncated:true；短文本无标记；联想/归因字段剥除
    #[test]
    fn fix2_trim_shape_anchors() {
        let long = "甲".repeat(268);
        let hits = vec![
            serde_json::json!({"kind": "chunk", "id": "c0", "text": long, "related": [], "breakdown": {}}),
            mem_hit("m0", "短文"),
        ];
        let kept = trim_slim_hits(hits, 5);
        assert_eq!(kept.len(), 2, "cap=5 库存 2 全出: {kept:?}");
        let c0 = kept.iter().find(|h| h["id"] == "c0").unwrap();
        assert_eq!(c0["text"].as_str().unwrap().chars().count(), 200, "超长截 200");
        assert_eq!(c0["text_truncated"], serde_json::json!(true), "超长条带标记");
        assert!(c0.get("related").is_none() && c0.get("breakdown").is_none(), "剥联想/归因字段");
        let m0 = kept.iter().find(|h| h["id"] == "m0").unwrap();
        assert_eq!(m0["text"], serde_json::json!("短文"));
        assert!(m0.get("text_truncated").is_none(), "短文无标记");
    }

    // ── G-3：记忆车道截断契约（kernel.db/memory.db 夹具）──

    /// 夹具：钉 ST_HOME + kernel.db（检索镜像：268 字长记忆 + 短记忆）+ memory.db
    ///（真相源：日期/关联查询面）。无模型环境 embed 降级空向量，bm25/vector 全行
    /// RRF 兜底必出（断言免模型）。
    fn fx_mem(tag: &str) -> (std::sync::MutexGuard<'static, ()>, std::path::PathBuf) {
        let lock = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_f2mem_{tag}_{}", &crate::obs::uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        let long: String = "截断契约验证用正文甲乙丙丁".chars().cycle().take(268).collect();
        Connection::open(dir.join("kernel.db")).unwrap().execute_batch(&format!(
            "CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT,
               type TEXT DEFAULT 'fact', importance REAL DEFAULT 0.5, labels TEXT DEFAULT '',
               status TEXT DEFAULT 'active', space_id TEXT DEFAULT 'default', vector BLOB DEFAULT x'');
             INSERT INTO memories(id,title,content) VALUES
               ('m_long','长记忆','{long}'),
               ('m_short','短记忆','短正文');")).unwrap();
        Connection::open(dir.join("memory.db")).unwrap().execute_batch(
            "CREATE TABLE spaces(id TEXT PRIMARY KEY, name TEXT DEFAULT '');
             CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT,
               type TEXT DEFAULT 'fact', importance REAL DEFAULT 0.5, labels TEXT DEFAULT '',
               created_at TEXT DEFAULT '', event_date TEXT DEFAULT '',
               status TEXT DEFAULT 'active', supersedes TEXT DEFAULT '',
               is_latest INTEGER DEFAULT 1, space_id TEXT DEFAULT 'default');
             CREATE TABLE links(src TEXT, dst TEXT, relation TEXT, title TEXT DEFAULT '',
               created_at TEXT, confidence REAL DEFAULT 1.0, status TEXT DEFAULT 'active',
               PRIMARY KEY(src, dst, relation));
             CREATE TABLE crystals(id TEXT PRIMARY KEY, title TEXT, content TEXT,
               mem_ids TEXT, score REAL DEFAULT 0, updated_at TEXT DEFAULT '');
             INSERT INTO memories(id,title,content) VALUES
               ('m_long','长记忆','长'), ('m_short','短记忆','短');").unwrap();
        (lock, dir)
    }

    fn mem_lane_hits(dir: &std::path::Path) -> Vec<serde_json::Value> {
        let k = Connection::open(dir.join("kernel.db")).unwrap();
        let m = Connection::open(dir.join("memory.db")).unwrap();
        do_memory_hybrid_hits(&k, &m, "截断契约", 3, None, false, false, false, false, None)
    }

    /// G-3 红测 1（trim:false 全文契约）：268 字记忆出 268 全文、无 text_truncated
    ///（红=现状恒 200 无标记——「换关键词或去 trim 全量确认」路径对记忆不存在）
    #[test]
    fn fix2_memory_lane_full_text_when_not_trim() {
        let (_g, dir) = fx_mem("full");
        let hits = mem_lane_hits(&dir);
        assert!(hits.iter().any(|h| h["id"] == "m_long"), "长记忆必出: {hits:?}");
        let long = hits.iter().find(|h| h["id"] == "m_long").unwrap();
        let text = long["text"].as_str().unwrap();
        assert_eq!(text.chars().count(), 268,
            "trim:false 记忆车道全文（红=现状 200）: {text}");
        assert!(long.get("text_truncated").is_none(), "非 trim 无标记");
        assert_eq!(long["uri"], serde_json::json!("mem://memory/m_long"),
            "B1：记忆命中带服务器权威出处 uri: {long:?}");
    }

    /// G-3 红测 2（trim:true 标记契约）：268 字记忆过 trim_slim_hits → 恰 200 字 +
    /// text_truncated:true（红=现状上游已截 200，>200 判定不成立、标记被吞）
    #[test]
    fn fix2_memory_lane_trim_marks_truncation() {
        let (_g, dir) = fx_mem("trim");
        let hits = mem_lane_hits(&dir);
        let kept = trim_slim_hits(hits, 5);
        let long = kept.iter().find(|h| h["id"] == "m_long")
            .expect("trim 后长记忆仍在（cap=5 ≥ 库存）");
        assert_eq!(long["text"].as_str().unwrap().chars().count(), 200,
            "trim:true 截 200");
        assert_eq!(long["text_truncated"], serde_json::json!(true),
            "红=现状无标记（上游恒截致 >200 判定不成立）");
    }

    /// G-3 锚（短记忆零变化）：短记忆 trim:false 全文、trim 链无标记不截
    #[test]
    fn fix2_memory_lane_short_text_unchanged() {
        let (_g, dir) = fx_mem("short");
        let hits = mem_lane_hits(&dir);
        let short = hits.iter().find(|h| h["id"] == "m_short").unwrap();
        assert_eq!(short["text"], serde_json::json!("短正文"), "trim 链前全文");
        let kept = trim_slim_hits(hits, 5);
        let short = kept.iter().find(|h| h["id"] == "m_short").unwrap();
        assert_eq!(short["text"], serde_json::json!("短正文"), "trim 链后不截");
        assert!(short.get("text_truncated").is_none(), "短文无标记");
    }

    /// chunk 车道零变化锚：268 字 chunk trim:true 截 200+标记、短 chunk 无标记
    ///（既有契约不被记忆车道修复波及）
    #[test]
    fn fix2_chunk_lane_contract_unchanged() {
        let long = "乙".repeat(268);
        let hits = vec![chunk_hit("c0", &long), chunk_hit("c1", "短块")];
        let kept = trim_slim_hits(hits, 2);
        assert_eq!(kept.len(), 2);
        assert_eq!(kept[0]["text"].as_str().unwrap().chars().count(), 200);
        assert_eq!(kept[0]["text_truncated"], serde_json::json!(true));
        assert_eq!(kept[1]["text"], serde_json::json!("短块"));
        assert!(kept[1].get("text_truncated").is_none());
    }

    /// B1 出处幸存锚：uri/chunk_id 在 trim 后幸存（剥除集是黑名单口径，不含出处
    /// 字段——出处与 file/section/type/date/id/kind/score 同在保留面），两车道一体
    /// 适用；且既有剥除行为零回退（related/breakdown/lane 照旧剥）。
    #[test]
    fn b1_trim_keeps_uri_and_chunk_id() {
        let hits = vec![
            serde_json::json!({"kind": "chunk", "id": 7, "chunk_id": 7,
                "uri": "mem://source/f.md", "file": "f.md",
                "text": "短块", "related": [], "breakdown": {}, "lane": "vector"}),
            serde_json::json!({"kind": "memory", "id": "m0",
                "uri": "mem://memory/m0", "text": "短文",
                "related": [], "breakdown": {}}),
        ];
        let kept = trim_slim_hits(hits, 5);
        assert_eq!(kept.len(), 2, "cap=5 库存 2 全出: {kept:?}");
        let c = kept.iter().find(|h| h["kind"] == "chunk").unwrap();
        assert_eq!(c["uri"], serde_json::json!("mem://source/f.md"), "chunk 出处 uri 幸存: {c:?}");
        assert_eq!(c["chunk_id"], serde_json::json!(7), "chunk_id 幸存: {c:?}");
        assert!(c.get("related").is_none() && c.get("breakdown").is_none()
            && c.get("lane").is_none(), "既有剥除行为零回退: {c:?}");
        let m = kept.iter().find(|h| h["kind"] == "memory").unwrap();
        assert_eq!(m["uri"], serde_json::json!("mem://memory/m0"), "memory 出处 uri 幸存: {m:?}");
    }
}

// ═══ ：GET 通道多空间注入——M2 留档⑤历史欠账清偿 ═══
// 现状（红=现状）：身份 key 直连 GET 通道 api_space_gate 单值注入——多空间身份
// （idb=alpha+beta）缺省只见首授权空间（ 走查 O-4 已知取舍）；显式 ?space=a,b
// 无入口（逗号串按字面校验必拒）。目标：?space= 逗号分隔多空间逐段校验（任一
// 越权整体 403 同现行文案风格）；缺省注入升级为全部授权空间（对齐 MCP dispatch
// POST 面 scope_spaces 缺省语义）；显式单 space 零变化（向后兼容锚）；root 零变化。
// 消费端谓词多空间化（list_pending_scoped 已 IN 展开；memories_list 单值 =? 改 IN）。
#[cfg(test)]
mod g4_get_multi_space_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    struct G4Env { _g: std::sync::MutexGuard<'static, ()>, dir: std::path::PathBuf }
    fn fx(tag: &str) -> G4Env {
        let g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_g4n_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        // 双身份：ida 单空间（alpha）、idb 双空间（alpha+beta）
        std::fs::write(dir.join("remote_access.json"),
            r#"{"enabled":true,"users":{
                 "ida":{"key":"k_g4_a","role":"editor","spaces":["alpha"],"enabled":true},
                 "idb":{"key":"k_g4_ab","role":"editor","spaces":["alpha","beta"],"enabled":true}}}"#
        ).unwrap();
        G4Env { _g: g, dir }
    }
    fn home_of(e: &G4Env) -> String { e.dir.to_str().unwrap().to_string() }
    fn qmap(pairs: &[(&str, &str)]) -> std::collections::HashMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }
    async fn body_of(r: axum::response::Response) -> (axum::http::StatusCode, serde_json::Value) {
        let status = r.status();
        let v = serde_json::from_slice(
            &axum::body::to_bytes(r.into_body(), usize::MAX).await.unwrap()).unwrap();
        (status, v)
    }
    fn ida() -> axum::http::HeaderMap { key_headers("k_g4_a") }
    fn idb() -> axum::http::HeaderMap { key_headers("k_g4_ab") }
    fn key_headers(k: &str) -> axum::http::HeaderMap {
        let mut h = axum::http::HeaderMap::new();
        h.insert("x-shutong-key", axum::http::HeaderValue::from_str(k).unwrap());
        h
    }
    fn mem_at(e: &G4Env) -> Connection {
        Connection::open(format!("{}/memory.db", home_of(e))).unwrap()
    }
    fn kernel_at(e: &G4Env) -> Connection {
        Connection::open(format!("{}/kernel.db", home_of(e))).unwrap()
    }
    /// memories 生产超集（asof 需要 valid 双列+supersedes+is_latest）
    fn mem_schema(c: &Connection) {
        c.execute_batch(
            "CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT, created_at TEXT, \
             valid_from TEXT DEFAULT '', valid_to TEXT DEFAULT '', supersedes TEXT DEFAULT '', \
             labels TEXT DEFAULT '', space_id TEXT DEFAULT 'default', status TEXT DEFAULT 'active', \
             is_latest INTEGER DEFAULT 1);").unwrap();
    }
    /// pending 默认部署形态（ensure_pending 同款）
    fn pend_schema(c: &Connection) {
        c.execute_batch(
            "CREATE TABLE pending(id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
               importance REAL, confidence REAL, source_ref TEXT, created_at TEXT,
               space_id TEXT NOT NULL DEFAULT 'default');").unwrap();
    }

    // ── asof：显式双空间放行（红=gate 字面拒）+ 双空间身份缺省全授权可见（锚：现行已对）──

    #[tokio::test]
    async fn g4_asof_explicit_multi_space_authorized_ok() {
        let e = fx("asof2");
        mem_schema(&mem_at(&e));
        mem_at(&e).execute_batch(
            "INSERT INTO memories(id,title,content,created_at,space_id) VALUES
             ('m_a','alpha 现行','含 关键词X','2026-09-01T00:00:00+00:00','alpha'),
             ('m_b','beta 现行','含 关键词X','2026-09-01T00:00:00+00:00','beta');").unwrap();
        let (st, v) = body_of(memories_asof_api(idb(), axum::http::Uri::default(),
            axum::extract::Query(qmap(&[("at", "2026-10-01"), ("space", "alpha,beta")]))).await).await;
        assert_eq!(st, axum::http::StatusCode::OK,
            "显式双空间均授权 → 放行（红=gate 字面拒 403）: ({st}, {v})");
        assert_eq!(v["count"], serde_json::json!(2), "双空间记忆均可见: {v}");
    }

    #[tokio::test]
    async fn g4_asof_explicit_multi_overreach_403() {
        let e = fx("asof3");
        mem_schema(&mem_at(&e));
        mem_at(&e).execute(
            "INSERT INTO memories(id,title,content,created_at,space_id) VALUES
             ('m_a','a','x','2026-09-01T00:00:00+00:00','alpha')", []).unwrap();
        let (st, v) = body_of(memories_asof_api(idb(), axum::http::Uri::default(),
            axum::extract::Query(qmap(&[("at", "2026-10-01"), ("space", "alpha,secret")]))).await).await;
        assert_eq!(st, axum::http::StatusCode::FORBIDDEN,
            "任一段越权 → 整体 403: ({st}, {v})");
        assert_eq!(v["error"].as_str().unwrap_or(""), "空间 secret 不在该身份可访问范围",
            "逐段校验文案（同现行单空间风格）: {v}");
    }

    #[tokio::test]
    async fn g4_asof_dual_identity_default_all_authorized_anchor() {
        let e = fx("asof4");
        mem_schema(&mem_at(&e));
        mem_at(&e).execute_batch(
            "INSERT INTO memories(id,title,content,created_at,space_id) VALUES
             ('m_a','alpha 现行','x','2026-09-01T00:00:00+00:00','alpha'),
             ('m_b','beta 现行','x','2026-09-01T00:00:00+00:00','beta');").unwrap();
        // idb 缺省：行过滤按授权集整集（现行已对——本测试为锚，防回归）
        let (st, v) = body_of(memories_asof_api(idb(), axum::http::Uri::default(),
            axum::extract::Query(qmap(&[("at", "2026-10-01")]))).await).await;
        assert_eq!(st, axum::http::StatusCode::OK, "{v}");
        assert_eq!(v["count"], serde_json::json!(2), "双空间身份缺省全授权可见（现行锚）: {v}");
        // ida 单空间身份缺省零变化：只见 alpha
        let (_, v2) = body_of(memories_asof_api(ida(), axum::http::Uri::default(),
            axum::extract::Query(qmap(&[("at", "2026-10-01")]))).await).await;
        assert_eq!(v2["count"], serde_json::json!(1), "单空间身份缺省零变化: {v2}");
        assert_eq!(v2["memories"][0]["id"], serde_json::json!("m_a"), "{v2}");
    }

    // ── pending：None 分支（/mcp dispatch 注入通道+root 直连）显式双空间（红=字面串零命中）──

    #[tokio::test]
    async fn g4_pending_dispatch_channel_explicit_multi() {
        let e = fx("pend2");
        pend_schema(&kernel_at(&e));
        kernel_at(&e).execute_batch(
            "INSERT INTO pending(id,title,content,type,importance,confidence,source_ref,created_at,space_id) VALUES
             ('p_a','alpha 待确认','x','fact',0.5,0.8,'r','2026-10-20','alpha'),
             ('p_b','beta 待确认','x','fact',0.5,0.8,'r','2026-10-21','beta');").unwrap();
        // /mcp dispatch 形态：机器令牌无身份头 + ?space=alpha,beta（G4 起 dispatch 注入全授权集）
        let Json(v) = pending_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            axum::extract::Query(qmap(&[("space", "alpha,beta")]))).await;
        let ids: Vec<&str> = v.as_array().unwrap().iter()
            .filter_map(|r| r["id"].as_str()).collect();
        assert!(ids.contains(&"p_a") && ids.contains(&"p_b"),
            "逗号双空间两车道均命中（红=字面串零命中）: {ids:?}");
        // root 缺省（无 space）零变化：全库
        let Json(v2) = pending_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            axum::extract::Query(qmap(&[]))).await;
        assert_eq!(v2.as_array().unwrap().len(), 2, "root 缺省全库零变化: {v2}");
    }

    #[tokio::test]
    async fn g4_pending_identity_explicit_multi_and_default() {
        let e = fx("pend3");
        pend_schema(&kernel_at(&e));
        kernel_at(&e).execute_batch(
            "INSERT INTO pending(id,title,content,type,importance,confidence,source_ref,created_at,space_id) VALUES
             ('p_a','alpha 待确认','x','fact',0.5,0.8,'r','2026-10-20','alpha'),
             ('p_b','beta 待确认','x','fact',0.5,0.8,'r','2026-10-21','beta');").unwrap();
        // idb 显式双空间 → 两车道（红=gate 字面拒 {"error"}）
        let Json(v) = pending_api(idb(), axum::http::Uri::default(),
            axum::extract::Query(qmap(&[("space", "alpha,beta")]))).await;
        assert!(v.get("error").is_none(), "显式双空间授权内须放行（红=字面拒）: {v}");
        let ids: Vec<&str> = v.as_array().unwrap().iter()
            .filter_map(|r| r["id"].as_str()).collect();
        assert!(ids.contains(&"p_a") && ids.contains(&"p_b"), "{ids:?}");
        // idb 越权段 → 整体拒（现行文案风格）
        let Json(v2) = pending_api(idb(), axum::http::Uri::default(),
            axum::extract::Query(qmap(&[("space", "alpha,secret")]))).await;
        assert_eq!(v2["error"].as_str().unwrap_or_default(),
            "空间 secret 不在该身份可访问范围", "{v2}");
        // idb 缺省=授权集整集（现行已对，锚）
        let Json(v3) = pending_api(idb(), axum::http::Uri::default(),
            axum::extract::Query(qmap(&[]))).await;
        assert_eq!(v3.as_array().unwrap().len(), 2, "双空间身份缺省全授权（现行锚）: {v3}");
        // ida 单空间身份缺省零变化
        let Json(v4) = pending_api(ida(), axum::http::Uri::default(),
            axum::extract::Query(qmap(&[]))).await;
        let ids4: Vec<&str> = v4.as_array().unwrap().iter()
            .filter_map(|r| r["id"].as_str()).collect();
        assert_eq!(ids4, vec!["p_a"], "单空间身份缺省零变化: {ids4:?}");
    }

    // ── memories_list（/api/memories：recall_memory/memories_recent 消费端）：显式双空间 IN ──

    #[tokio::test]
    async fn g4_memories_list_explicit_multi_space_in() {
        let e = fx("mlist");
        kernel_at(&e).execute_batch(
            "CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, type TEXT, importance REAL,
               labels TEXT, status TEXT, content TEXT, space_id TEXT DEFAULT 'default');
             UPDATE memories SET space_id='default';
             INSERT INTO memories(id,title,type,importance,labels,status,content,space_id) VALUES
             ('m_a','alpha 记忆','fact',0.9,'','active','x','alpha'),
             ('m_b','beta 记忆','fact',0.9,'','active','x','beta'),
             ('m_c','gamma 记忆','fact',0.9,'','active','x','gamma');
             CREATE TABLE chunks(id INTEGER PRIMARY KEY);").unwrap();
        let Json(v) = memories_list(axum::extract::Query(qmap(&[("space", "alpha,beta")]))).await;
        let ids: Vec<&str> = v.as_array().map(|a| a.iter()
            .filter_map(|r| r["id"].as_str()).collect()).unwrap_or_default();
        assert!(ids.contains(&"m_a") && ids.contains(&"m_b") && !ids.contains(&"m_c"),
            "逗号双空间 IN 命中、第三空间不泄（红=字面串零命中）: {ids:?}");
        // 单空间零变化锚
        let Json(v2) = memories_list(axum::extract::Query(qmap(&[("space", "alpha")]))).await;
        let ids2: Vec<&str> = v2.as_array().map(|a| a.iter()
            .filter_map(|r| r["id"].as_str()).collect()).unwrap_or_default();
        assert_eq!(ids2, vec!["m_a"], "显式单空间零变化: {ids2:?}");
        // 缺省零变化锚：全库
        let Json(v3) = memories_list(axum::extract::Query(std::collections::HashMap::new())).await;
        assert_eq!(v3.as_array().unwrap().len(), 3, "缺省全库零变化: {v3}");
    }
}

// ═══ ：/models 元数据解析归一 + 静态目录合并（纯函数零网络）═══
// 夹具四型：context_length 型（OpenRouter/Together）/ max_model_len 型（vLLM）/
// top_provider 嵌套型（OpenRouter 实际服务上限）/ 全无元数据型——归一与 catalog merge 双断言。
#[cfg(test)]
mod b13_models_meta_tests {
    use super::*;

    #[test]
    fn fixture_four_shapes_normalize_and_merge() {
        // 规范夹具：四型混排一次过（gpt-4o 命中目录；私有模型目录不认识）
        let data = serde_json::json!([
            {"id": "vendor-ctx-model", "context_length": 131072},
            {"id": "vllm-style-model", "max_model_len": 32768},
            {"id": "openrouter-nested", "top_provider": {"context_length": 65536}},
            {"id": "bare-model"}
        ]);
        let got = models_entries_with_meta(data.as_array().unwrap());
        assert_eq!(got.len(), 4, "四条全保留（裸 id 条目不丢）: {got:?}");
        assert_eq!(got[0]["id"], "vendor-ctx-model");
        assert_eq!(got[0]["meta"]["ctx_window"], 131072, "context_length 型归一为 ctx_window");
        assert_eq!(got[1]["meta"]["ctx_window"], 32768, "max_model_len 型归一为 ctx_window");
        assert_eq!(got[2]["meta"]["ctx_window"], 65536, "top_provider 嵌套型归一为 ctx_window");
        assert!(got[3].get("meta").is_none(), "全无元数据型 + 目录不认识 → 保持裸 id: {got:?}");
    }

    #[test]
    fn field_priority_order_when_multiple_present() {
        // 同条多字段并存：context_length > max_model_len > top_provider > max_tokens
        let all = serde_json::json!({"id": "m", "context_length": 128,
            "max_model_len": 64, "top_provider": {"context_length": 32}, "max_tokens": 16});
        assert_eq!(parse_model_meta_fields(&all).0, Some(128), "context_length 最优先");
        let no_ctx = serde_json::json!({"id": "m", "max_model_len": 64,
            "top_provider": {"context_length": 32}, "max_tokens": 16});
        assert_eq!(parse_model_meta_fields(&no_ctx).0, Some(64), "次优 max_model_len");
        let nested_only = serde_json::json!({"id": "m",
            "top_provider": {"context_length": 32}, "max_tokens": 16});
        assert_eq!(parse_model_meta_fields(&nested_only).0, Some(32), "再次 top_provider 嵌套");
        let fallback = serde_json::json!({"id": "m", "max_tokens": 16});
        assert_eq!(parse_model_meta_fields(&fallback).0, Some(16), "max_tokens 末位兜底");
    }

    #[test]
    fn max_completion_tokens_maps_to_max_output() {
        // OpenAI/Azure 输出上限口径：max_completion_tokens → max_output（不进 ctx）
        let e = serde_json::json!({"id": "m", "max_completion_tokens": 8192});
        let (ctx, out) = parse_model_meta_fields(&e);
        assert_eq!((ctx, out), (None, Some(8192)), "输出上限字段不得误当上下文");
        // 厂商给输出上限 + 目录不认识 → 条目只带 max_output（无 ctx_window 键）
        let got = models_entries_with_meta(&[serde_json::json!(
            {"id": "my-private-model", "max_completion_tokens": 8192})]);
        assert_eq!(got[0]["meta"]["max_output"], 8192);
        assert!(got[0]["meta"].get("ctx_window").is_none(), "未知字段不展示（0=未知不放）");
    }

    #[test]
    fn vendor_overrides_catalog_and_missing_falls_back() {
        // 目录认识的模型：厂商实时值优先、缺字段回落 catalog_meta（gpt-4o 静态 128k/16384）
        let got = models_entries_with_meta(&[serde_json::json!(
            {"id": "gpt-4o", "context_length": 64000, "max_completion_tokens": 4096})]);
        assert_eq!(got[0]["meta"]["ctx_window"], 64000, "厂商实时 ctx 压过静态值");
        assert_eq!(got[0]["meta"]["max_output"], 4096, "厂商输出上限压过静态值");
        // 厂商只给 ctx：max_output 回落静态目录 16384
        let got2 = models_entries_with_meta(&[serde_json::json!(
            {"id": "gpt-4o", "context_length": 64000})]);
        assert_eq!(got2[0]["meta"]["max_output"], 16384, "缺字段回落 catalog_meta");
        // 厂商全无线索但目录认识：纯静态值透出（glm-5.3 → glm-5 前缀 131072/16384）
        let got3 = models_entries_with_meta(&[serde_json::json!({"id": "GLM-5.3"})]);
        assert_eq!(got3[0]["meta"]["ctx_window"], 131072, "目录回落（大小写归一）");
        assert_eq!(got3[0]["meta"]["max_output"], 16384);
    }

    #[test]
    fn bad_values_and_blank_ids_tolerated() {
        // 数值怪形（负数/浮点/字符串）一律视同缺省；空 id/无 id 条目不产出
        let weird = serde_json::json!({"id": "m", "context_length": -1,
            "max_model_len": 1.5, "max_tokens": "big"});
        assert_eq!(parse_model_meta_fields(&weird), (None, None), "错型容错视同缺省");
        let got = models_entries_with_meta(&[
            serde_json::json!({"id": "  ", "context_length": 4096}),
            serde_json::json!({"context_length": 4096}),
            serde_json::json!({"id": "ok-model", "context_length": 4096})]);
        assert_eq!(got.len(), 1, "空白/缺失 id 条目不产出");
        assert_eq!(got[0]["id"], "ok-model");
        // id 首尾空白归一
        let padded = models_entries_with_meta(&[serde_json::json!({"id": "  padded-model  "})]);
        assert_eq!(padded[0]["id"], "padded-model", "id trim 归一");
    }
}

// ═══ （查询调用方归因）：search_caller_of 四档 + caller_sanitize 净化（纯函数红绿）═══
#[cfg(test)]
mod u3_search_caller_tests {
    use super::*;

    /// (a) 四档取值 + 身份优先于体/头 + 空身份名跳到下一档 + 空串「没给」继续走档
    #[test]
    fn u3_search_caller_four_tiers() {
        // ① 身份名最高档：体/头同时在场也被身份压住（不采信客户端自报）
        assert_eq!(search_caller_of(Some("ida"), &serde_json::json!({"scope_caller": "mcp:x"}),
            Some("hook:UserPromptSubmit:zcode")), "ida", "身份优先于体/头");
        // ② 无身份 → body.scope_caller（/mcp 分发层权威注入，）
        assert_eq!(search_caller_of(None, &serde_json::json!({"scope_caller": "mcp:bot_demo"}),
            Some("hook:UserPromptSubmit:zcode")), "mcp:bot_demo", "体注入第二档");
        assert_eq!(search_caller_of(None, &serde_json::json!({"scope_caller": "mcp:bot_demo"}),
            None), "mcp:bot_demo", "体注入不受头影响");
        // ③ 无身份无体 → 头 x-st-caller（本机钩子盖 hook:*）
        assert_eq!(search_caller_of(None, &serde_json::json!({}),
            Some("hook:UserPromptSubmit:zcode")), "hook:UserPromptSubmit:zcode", "头第三档");
        // ④ 全空 → owner
        assert_eq!(search_caller_of(None, &serde_json::json!({}), None), "owner", "缺省 owner");
        // 空身份名（空串/纯空白）跳到下一档——call site 的 filter 语义在函数内兜底复证
        assert_eq!(search_caller_of(Some(""), &serde_json::json!({"scope_caller": "mcp:x"}), None),
            "mcp:x", "空身份名跳到体档");
        assert_eq!(search_caller_of(Some("   "), &serde_json::json!({}),
            Some("hook:h")), "hook:h", "纯空白身份名跳到头档");
        // 体字段为空串/非字符串/头为空串 → 各自跳档（空串视为「没给」）
        assert_eq!(search_caller_of(None, &serde_json::json!({"scope_caller": ""}),
            Some("hook:h")), "hook:h", "体空串跳到头档");
        assert_eq!(search_caller_of(None, &serde_json::json!({"scope_caller": 42}), None),
            "owner", "体非字符串不采信");
        // 末档空值净化后为空 → 仍落 owner
        assert_eq!(search_caller_of(None, &serde_json::json!({}), Some("   ")), "owner",
            "头纯空白视为没给，落 owner");
    }

    /// (b) caller_sanitize：trim、换行（控制字符）换 _、按字符截 64、全空白回空串
    #[test]
    fn u3_caller_sanitize() {
        assert_eq!(caller_sanitize("  bob  "), "bob", "首尾 trim");
        assert_eq!(caller_sanitize("hook\nUser"), "hook_User", "换行控制字符换 _");
        assert_eq!(caller_sanitize("a\u{0}b\tc"), "a_b_c", "NUL/TAB 同为控制字符");
        // 内部空白保留（trim 只去首尾），超长按字符截 64
        let long = format!("u{}", "字".repeat(80));
        let cut = caller_sanitize(&long);
        assert_eq!(cut.chars().count(), 64, "按字符截 64（汉字一字一符）");
        assert_eq!(cut.chars().next().unwrap(), 'u');
        assert_eq!(caller_sanitize("a b c"), "a b c", "内部空格保留");
        assert_eq!(caller_sanitize("   \n\t  "), "", "全空白回空串（视为没给）");
        assert_eq!(caller_sanitize(""), "", "空串原样");
    }

    #[tokio::test]
    async fn u3_graph_search_logs_query_log_and_respects_log_false() {
        let _g = crate::rules_api::ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_u3gs_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        let gpath = gguf_path();
        std::fs::create_dir_all(std::path::Path::new(&gpath).parent().unwrap()).unwrap();
        std::fs::write(&gpath, b"").unwrap();
        Connection::open(dir.join("kernel.db")).unwrap().execute_batch(
            "CREATE TABLE query_log(
               id INTEGER PRIMARY KEY AUTOINCREMENT, ts TEXT, query TEXT DEFAULT '',
               user TEXT DEFAULT '', top1_file TEXT DEFAULT '', top1_type TEXT DEFAULT '',
               top_ids TEXT DEFAULT '', kind TEXT DEFAULT '', query_id TEXT DEFAULT '');
             CREATE TABLE chunks(id INTEGER PRIMARY KEY, file TEXT, text TEXT, type TEXT,
               date TEXT, section TEXT, vector BLOB, space_id TEXT DEFAULT 'default');
             CREATE TABLE kg_entities(name TEXT PRIMARY KEY, type TEXT, vector BLOB);").unwrap();

        let r1 = graph_search(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            Json(serde_json::json!({"query": "图谱测试1", "scope_caller": "mcp:root"}))).await;
        assert_eq!(r1.status(), axum::http::StatusCode::OK);
        let r2 = graph_search(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            Json(serde_json::json!({"query": "不记录", "log": false}))).await;
        assert_eq!(r2.status(), axum::http::StatusCode::OK);

        let mut rows: Vec<(String, String, String)> = vec![];
        for _ in 0..200 {
            let c = Connection::open(kernel_db()).unwrap();
            rows = c.prepare("SELECT kind, user, query FROM query_log ORDER BY id")
                .and_then(|mut st| st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                    .map(|it| it.filter_map(Result::ok).collect()))
                .unwrap_or_default();
            if !rows.is_empty() { break; }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        std::thread::sleep(std::time::Duration::from_millis(60));
        let c = Connection::open(kernel_db()).unwrap();
        rows = c.prepare("SELECT kind, user, query FROM query_log ORDER BY id")
            .and_then(|mut st| st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .map(|it| it.filter_map(Result::ok).collect()))
            .unwrap_or_default();
        assert_eq!(rows, vec![("graph".to_string(), "mcp:root".to_string(), "图谱测试1".to_string())]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

// ═══ 记忆有效期——归一 / 设清核心 / remember 入参前置校验 ═══
#[cfg(test)]
mod validity_tests {
    use super::*;
    use rusqlite::Connection;

    /// 内存库最小 DDL：memories 带 space_id / valid_to（is_latest 文本形态照运行库）
    fn fx() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
               status TEXT DEFAULT 'active', space_id TEXT, valid_to TEXT,
               is_latest TEXT DEFAULT '1');").unwrap();
        c
    }

    fn seed(c: &Connection, id: &str, space: Option<&str>) {
        c.execute("INSERT INTO memories(id,title,content,space_id) VALUES(?,?,?,?)",
            rusqlite::params![id, format!("标题{id}"), "正文", space]).unwrap();
    }

    fn vt(c: &Connection, id: &str) -> String {
        c.query_row("SELECT COALESCE(valid_to,'') FROM memories WHERE id=?", [id], |r| r.get(0)).unwrap()
    }

    fn f(c: &Connection, valid_until: Option<&str>, scope: Option<&[String]>, id: &str)
        -> Result<serde_json::Value, String> {
        memory_validity_core(c, scope, id, valid_until)
    }

    #[test]
    fn validity_normalize_date_is_end_of_day() {
        assert_eq!(normalize_valid_until("2026-11-02").as_deref(), Some("2026-11-02T23:59:59Z"));
        assert_eq!(normalize_valid_until(" 2026-11-02 ").as_deref(), Some("2026-11-02T23:59:59Z"));
    }

    #[test]
    fn validity_normalize_rfc3339_to_utc() {
        assert_eq!(normalize_valid_until("2026-11-02T15:04:05Z").as_deref(), Some("2026-11-02T15:04:05Z"));
        // +08:00 偏移归一到 UTC
        assert_eq!(normalize_valid_until("2026-11-03T07:00:00+08:00").as_deref(), Some("2026-11-02T23:00:00Z"));
    }

    #[test]
    fn validity_normalize_bad_inputs_none() {
        for bad in ["2026/11/02", "abc", "", "   ", "2026-13-45", "2026-1-2", "2026-11-02T99:00:00Z", "0"] {
            assert!(normalize_valid_until(bad).is_none(), "{bad:?} 应判非法");
        }
    }

    #[test]
    fn validity_core_sets_and_clears() {
        let c = fx();
        seed(&c, "m1", None);
        let r = f(&c, Some("2026-11-02"), None, "m1").unwrap();
        assert_eq!(r, serde_json::json!({"ok": true, "id": "m1", "valid_to": "2026-11-02T23:59:59Z"}));
        assert_eq!(vt(&c, "m1"), "2026-11-02T23:59:59Z");
        f(&c, Some("2026-12-31T00:00:00Z"), None, "m1").unwrap();
        assert_eq!(vt(&c, "m1"), "2026-12-31T00:00:00Z", "可改期");
        let r = f(&c, None, None, "m1").unwrap();
        assert_eq!(r["valid_to"], serde_json::json!(""));
        assert_eq!(vt(&c, "m1"), "", "缺省=清除");
        f(&c, Some(""), None, "m1").unwrap();
        assert_eq!(vt(&c, "m1"), "", "空串=清除");
    }

    #[test]
    fn validity_core_scope_guards_other_space() {
        let c = fx();
        seed(&c, "d1", None);
        seed(&c, "a1", Some("alpha"));
        let allowed = vec!["default".to_string()];
        let e = f(&c, Some("2026-11-02"), Some(&allowed), "a1").unwrap_err();
        assert!(e.contains("越权"), "跨空间设有效期应拒: {e}");
        assert_eq!(vt(&c, "a1"), "", "拒绝后不得写库");
        // 清除同样过授权
        assert!(f(&c, None, Some(&allowed), "a1").is_err());
        // 本空间可写；None（root）不限
        f(&c, Some("2026-11-02"), Some(&allowed), "d1").unwrap();
        assert_eq!(vt(&c, "d1"), "2026-11-02T23:59:59Z");
        f(&c, Some("2026-11-02"), None, "a1").unwrap();
        assert_eq!(vt(&c, "a1"), "2026-11-02T23:59:59Z");
    }

    #[test]
    fn validity_core_not_found() {
        let c = fx();
        assert_eq!(f(&c, Some("2026-11-02"), None, "nope").unwrap_err(), "not found");
        assert_eq!(f(&c, None, None, "").unwrap_err(), "not found");
        assert_eq!(f(&c, None, None, "nope").unwrap_err(), "not found");
    }

    #[test]
    fn validity_core_bad_date_no_write() {
        let c = fx();
        seed(&c, "m1", None);
        let e = f(&c, Some("2026/11/02"), None, "m1").unwrap_err();
        assert_eq!(e, "valid_until 须为 YYYY-MM-DD 或 RFC3339");
        assert_eq!(vt(&c, "m1"), "", "坏日期不得写库");
        assert!(f(&c, Some("abc"), None, "m1").is_err());
        assert_eq!(vt(&c, "m1"), "");
    }

    #[test]
    fn validity_set_on_reports_row_hit() {
        let c = fx();
        seed(&c, "m1", None);
        assert!(!validity_set_on(&c, "ghost", "2026-11-02T23:59:59Z"));
        assert!(validity_set_on(&c, "m1", "2026-11-02T23:59:59Z"));
        assert_eq!(vt(&c, "m1"), "2026-11-02T23:59:59Z");
        assert!(validity_set_on(&c, "m1", ""));
        assert_eq!(vt(&c, "m1"), "");
    }

    /// handler 层：坏 valid_until 在任何写入/模型检查之前被拒，并回显 owner。
    /// 空头 + 无 query → 身份解析不读盘；坏日期早退不触达模型/数据目录。
    #[tokio::test]
    async fn validity_remember_api_bad_valid_until_rejected() {
        for bad in ["2026/11/02", "abc"] {
            let Json(r) = remember_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
                Json(serde_json::json!({"content": "有效期测试正文", "valid_until": bad, "author": "alice"}))).await;
            assert_eq!(r["ok"], serde_json::json!(false), "{bad:?}: {r}");
            assert_eq!(r["error"], serde_json::json!("valid_until 须为 YYYY-MM-DD 或 RFC3339"), "{bad:?}: {r}");
            assert_eq!(r["owner"], serde_json::json!("alice"), "{bad:?}: {r}");
            assert!(r.get("id").is_none(), "坏日期不得写入记忆: {r}");
        }
    }

    #[test]
    fn validity_remember_param_parsing() {
        let j = |v: serde_json::Value| remember_valid_until_param(&serde_json::json!({"valid_until": v}));
        assert_eq!(j(serde_json::json!("2026-11-02")).unwrap().as_deref(), Some("2026-11-02T23:59:59Z"));
        assert_eq!(j(serde_json::json!(null)), Some(None), "null=未带");
        assert_eq!(j(serde_json::json!("")).unwrap(), Some("".to_string()), "空串=清除，不报错");
        assert!(j(serde_json::json!("2026/11/02")).is_none());
        assert!(j(serde_json::json!(20261102)).is_none(), "非字符串判非法");
        assert_eq!(remember_valid_until_param(&serde_json::json!({})), Some(None), "未带参数");
    }

    struct TestHomeGuard {
        _lock: std::sync::MutexGuard<'static, ()>,
        old_home: Option<std::ffi::OsString>,
        dir: std::path::PathBuf,
    }
    impl TestHomeGuard {
        fn new(tag: &str) -> Self {
            let _lock = crate::rules_api::ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let old_home = std::env::var_os("ST_HOME");
            let dir = std::env::temp_dir().join(format!("st-api-{tag}-{}", crate::uuid_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            std::env::set_var("ST_HOME", &dir);
            Self { _lock, old_home, dir }
        }
    }
    impl Drop for TestHomeGuard {
        fn drop(&mut self) {
            match &self.old_home {
                Some(v) => std::env::set_var("ST_HOME", v),
                None => std::env::remove_var("ST_HOME"),
            }
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn memories_list_emits_source_kind_and_trust_rank_for_legacy_rows() {
        let _home = TestHomeGuard::new("mem_list_sk");
        let kc = Connection::open(&kernel_db()).unwrap();
        kc.execute_batch(
            "CREATE TABLE IF NOT EXISTS memories(id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT, importance REAL, labels TEXT, status TEXT, space_id TEXT DEFAULT 'default');
             INSERT INTO memories(id, title, content, type, importance, labels, status, space_id) VALUES
             ('m_leg', 'Legacy', 'legacy body', 'fact', 0.6, '', 'active', 'default'),
             ('m_hum', 'Human', 'human body', 'decision', 0.8, '', 'active', 'default'),
             ('m_inf', 'Inferred', 'inferred body', 'fact', 0.5, '', 'active', 'default');",
        ).unwrap();
        drop(kc);

        let mc = crate::util::mem_db_raw().unwrap();
        mc.execute_batch(
            "CREATE TABLE IF NOT EXISTS memories(id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT, importance REAL, status TEXT, created_at TEXT DEFAULT '', owner TEXT DEFAULT '', claim_status TEXT DEFAULT '', scope TEXT DEFAULT '', source_kind TEXT DEFAULT '', space_id TEXT DEFAULT 'default');",
        ).unwrap();
        let _ = mc.execute("ALTER TABLE memories ADD COLUMN source_kind TEXT DEFAULT ''", []);
        mc.execute_batch(
            "INSERT INTO memories(id, title, content, type, importance, status, source_kind, space_id) VALUES
             ('m_leg', 'Legacy', 'legacy body', 'fact', 0.6, 'active', '', 'default'),
             ('m_hum', 'Human', 'human body', 'decision', 0.8, 'active', 'human_explicit', 'default'),
             ('m_inf', 'Inferred', 'inferred body', 'fact', 0.5, 'active', 'llm_inferred', 'default');",
        ).unwrap();
        drop(mc);

        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let Json(res) = rt.block_on(memories_list(axum::extract::Query(std::collections::HashMap::new())));
        let arr = res.as_array().unwrap();
        let find = |id: &str| arr.iter().find(|r| r["id"] == id).unwrap();
        assert_eq!(find("m_leg")["source_kind"], "");
        assert_eq!(find("m_leg")["source_trust_rank"], 2);
        assert_eq!(find("m_hum")["source_kind"], "human_explicit");
        assert_eq!(find("m_hum")["source_trust_rank"], 3);
        assert_eq!(find("m_inf")["source_kind"], "llm_inferred");
        assert_eq!(find("m_inf")["source_trust_rank"], 1);
    }

    #[test]
    fn remember_api_supersedes_rejects_invalid_type_inactive_missing_and_cross_space_targets() {
        let _home = TestHomeGuard::new("sup_guards");
        let gp = std::path::PathBuf::from(gguf_path());
        if let Some(p) = gp.parent() { let _ = std::fs::create_dir_all(p); }
        let _ = std::fs::write(&gp, b"dummy");
        let mc = crate::util::mem_db_raw().unwrap();
        mc.execute_batch(
            "CREATE TABLE IF NOT EXISTS memories(id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT, importance REAL, status TEXT, space_id TEXT DEFAULT 'default');
             INSERT INTO memories(id, title, content, type, importance, status, space_id) VALUES
             ('m_sp_a', 'Old A', 'old content', 'fact', 0.6, 'active', 'space_a'),
             ('m_old', 'Superseded', 'already old', 'fact', 0.6, 'superseded', 'default');",
        ).unwrap();
        drop(mc);

        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let Json(bad_type) = rt.block_on(remember_api(
            axum::http::HeaderMap::new(),
            axum::http::Uri::default(),
            Json(serde_json::json!({"content": "new content", "supersedes": 123})),
        ));
        assert_eq!(bad_type["ok"], false);
        assert_eq!(bad_type["error"], "supersedes must be a string");

        let Json(miss) = rt.block_on(remember_api(
            axum::http::HeaderMap::new(),
            axum::http::Uri::default(),
            Json(serde_json::json!({"content": "new content", "supersedes": "m_missing"})),
        ));
        assert_eq!(miss["ok"], false);
        assert_eq!(miss["error"], "supersedes target not found");

        let Json(inactive) = rt.block_on(remember_api(
            axum::http::HeaderMap::new(),
            axum::http::Uri::default(),
            Json(serde_json::json!({"content": "new content", "supersedes": "m_old"})),
        ));
        assert_eq!(inactive["ok"], false);
        assert_eq!(inactive["error"], "supersedes target is not active");

        let Json(cross) = rt.block_on(remember_api(
            axum::http::HeaderMap::new(),
            axum::http::Uri::default(),
            Json(serde_json::json!({"content": "new content", "space": "default", "supersedes": "m_sp_a"})),
        ));
        assert_eq!(cross["ok"], false);
        assert_eq!(cross["error"], "supersedes target does not belong to current space");
    }
}
