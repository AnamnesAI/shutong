//! 结构拆分（大文件治理）：自 lib.rs serve 体内按域迁出——纯结构搬移零行为
//! 变化。
use crate::*;
use axum::Json;
use crate::{Connection, Path};

/// kernel.db 打不开（锁死/损坏/盘故障）时 API 面禁止 panic 断连
/// 统一取连 helper。开库失败 log 留痕，调用方
/// 按 handler 形态返回 500/错误 JSON（Json 返回体用 `{"error": "kernel.db 不可用"}`）。
pub(crate) fn kconn_or_err() -> Result<Connection, String> {
    Connection::open(&kernel_db()).map_err(|e| {
        log_event("warn", "api", &format!("kernel.db 打开失败: {e}"));
        e.to_string()
    })
}

/// 图谱问答——冻结上下文 + 3 轮工具循环（entity/neighbors/search），LLM 预算硬顶继承
pub(crate) async fn graph_ask_api(Json(body): Json<serde_json::Value>) -> Json<serde_json::Value> {
    let question = body["question"].as_str().unwrap_or("").trim().to_string();
    if question.is_empty() {
        return Json(serde_json::json!({"ok": false, "error": "question 必填"}));
    }
    let Ok(conn) = Connection::open(&kernel_db()) else {
        return Json(serde_json::json!({"ok": false, "error": "kernel.db 不可用"}));
    };
    let econn = kg_conn().ok();
    let seeds: Vec<String> = match body["seeds"].as_array() {
        Some(arr) if !arr.is_empty() => arr.iter()
            .filter_map(|v| v.as_str().map(String::from)).collect(),
        _ => {
            if !Path::new(&gguf_path()).exists() {
                return Json(serde_json::json!({"ok": false,
                    "error": "未选实体且本地模型未安装——请先在图谱上选中实体再提问，或下载检索模型"}));
            }
            let qv = embed_query_shared(&question);
            kg_top_entities(&qv, 4).into_iter().map(|(n, _)| n).collect()
        }
    };
    let mem_search = |q: &str, n: usize| -> Vec<serde_json::Value> {
        let mconn = mem_db();
        do_memory_hybrid_hits(&conn, &mconn, q, n, None, true, true, false, false, None)
    };
    let mem_hits = mem_search(&question, 3);
    let mut llm = |system: &str, user: &str| -> Option<serde_json::Value> {
        llm_chat_json_as(system, user, 1200, "graph_ask")
    };
    match graph_ask_core(&conn, econn.as_ref(), &question, &seeds, &mem_search, &mut llm, &mem_hits) {
        Ok(mut v) => {
            // 问答自动归档为产物（kind=graph-ask，source_refs=种子+指纹），失败不影响问答
            let steps_md: String = v["steps"].as_array().map(|arr| arr.iter()
                .flat_map(|s| s["calls"].as_array().cloned().unwrap_or_default())
                .enumerate()
                .map(|(i, c)| format!("- 步骤{}：`{}({})`",
                    i + 1, c["tool"].as_str().unwrap_or(""), c["args"].to_string().chars().take(60).collect::<String>()))
                .collect::<Vec<_>>().join("\n")).unwrap_or_default();
            let content = format!("> 图谱问答自动归档 · 指纹 `{}` · 种子 {}\n\n## 答案\n\n{}\n\n## 推理步骤\n\n{}\n",
                v["fingerprint"].as_str().unwrap_or(""), v["seeds"].as_array().map(|a|
                    a.iter().filter_map(|x| x.as_str()).collect::<Vec<_>>().join("、")).unwrap_or_default(),
                v["answer"].as_str().unwrap_or(""), steps_md);
            let refs = serde_json::json!({
                "seeds": v["seeds"], "fingerprint": v["fingerprint"],
                "memories": mem_hits.iter().filter_map(|h| h["id"].as_str()
                    .map(|id| format!("mem://memory/{id}"))).collect::<Vec<_>>()});
            let fid = format!("ask-{:016x}", fnv1a64(&question));
            let mconn = mem_db();
            match artifact_append(&mconn, &fid,
                &format!("问图谱：{}", head_chars(&question, 50)),
                "graph-ask", &content, &refs) {
                Ok(ver) => { v["artifact"] = serde_json::json!(format!("mem://artifact/{fid}"));
                    v["artifact_version"] = serde_json::json!(ver); }
                Err(e) => log_event("warn", "graph-ask", &format!("产物归档失败: {e}")),
            }
            Json(v)
        }
        Err(e) => Json(serde_json::json!({"ok": false, "error": e})),
    }
}

/// 源→报告（LLM 整理挂源，产物 id=report-{fnv(file)} 可重复生成升版本）
pub(crate) async fn source_report_api(Json(body): Json<serde_json::Value>) -> Json<serde_json::Value> {
    let file = body["file"].as_str().unwrap_or("").to_string();
    if file.is_empty() {
        return Json(serde_json::json!({"ok": false, "error": "file 必填"}));
    }
    let conn = Connection::open(&kernel_db());
    let Ok(kconn) = conn else {
        return Json(serde_json::json!({"ok": false, "error": "kernel.db 不可用"}));
    };
    let mconn = mem_db();
    let mut llm = |system: &str, user: &str| -> Option<serde_json::Value> {
        llm_chat_json_as(system, user, 2400, "source_report")
    };
    match source_report_core(&kconn, &mconn, &file, &mut llm) {
        Ok(v) => Json(v),
        Err(e) => Json(serde_json::json!({"ok": false, "error": e})),
    }
}

/// 对象浏览器数据（按 kind 分组）
pub(crate) async fn objects_browse_api() -> Json<serde_json::Value> {
    let kconn = Connection::open(&kernel_db()).unwrap_or_else(|_| Connection::open_in_memory().unwrap());
    Json(objects_browse(&kconn, &mem_db()))
}

/// 知识导出（obsidian=wikilink 目录 / okf=厂商中立 JSON 包）
pub(crate) async fn wiki_export_api(Json(body): Json<serde_json::Value>) -> Json<serde_json::Value> {
    let format = body["format"].as_str().unwrap_or("obsidian");
    match wiki_export(format) {
        Ok(v) => Json(v),
        Err(e) => Json(serde_json::json!({"ok": false, "error": e})),
    }
}

/// 旧版数据迁移导入（用户主动）：path=旧版 export 导出的目录或 .zip；
/// 成功后自动入队 ingest（幂等查重，把导入文件换血进检索索引）
pub(crate) async fn nmem_import_api(Json(body): Json<serde_json::Value>) -> Json<serde_json::Value> {
    let path = body["path"].as_str().unwrap_or("").trim().to_string();
    if path.is_empty() {
        return Json(serde_json::json!({"ok": false, "error": "path 必填（nmem 导出目录或 .zip）"}));
    }
    // include_personal——个人项（工作白名单外）写入但标 confidential:
    // personal；缺省 false 维持 09-26 白名单口径。rules 通道（settings/rules.json）
    // 随导入自动执行（幂等）。
    let opts = NmemImportOpts { include_personal: body["include_personal"].as_bool().unwrap_or(false) };
    // 导入段整体迁 spawn_blocking——nmem_import_path
    // 读目录/zip + 批量写库为重阻塞（千级记忆导入可达秒级，async handler 内同步直跑
    // 会占死 runtime worker）；成功后的 ingest 自动入队（queue_conn+查重+INSERT）同入
    // 闭包。path 必填校验留闭包外；响应形状（含 ingest_enqueued/ingest_note）零变化。
    let v = tokio::task::spawn_blocking(move || -> serde_json::Value {
        match nmem_import_path(&path, &opts) {
            Ok(mut v) => {
                let need = v["memories"]["written"].as_i64().unwrap_or(0)
                    + v["sources"]["written"].as_i64().unwrap_or(0) > 0;
                let (mut enqueued, mut ingest_note) = (false, String::new());
                if need {
                    match queue_conn() {
                        None => ingest_note = "queue.db 不可用——导入文件已落 inbox，请稍后在任务页入队语料入库".into(),
                        Some(q) => match q.query_row(
                            "SELECT COUNT(*) FROM jobs WHERE kind='ingest' AND status IN ('queued','running')",
                            [], |r| r.get::<_, i64>(0)) {
                            Err(e) => ingest_note = format!("入队前查重失败: {e}"),
                            Ok(0) => {
                                enqueued = q.execute("INSERT INTO jobs(kind,label,argv,created_at) VALUES(?,?,?,?)",
                                    rusqlite::params!["ingest", "nmem 导入后入库（自动）",
                                        "[\"ingest\"]", now_utc()]).is_ok();
                                if !enqueued { ingest_note = "ingest 入队写入失败".into(); }
                            }
                            Ok(_) => ingest_note = "已有待跑的语料入库任务，本次导入将由其接管".into(),
                        },
                    }
                }
                v["ingest_enqueued"] = serde_json::json!(enqueued);
                if !ingest_note.is_empty() { v["ingest_note"] = serde_json::json!(ingest_note); }
                v
            }
            Err(e) => serde_json::json!({"ok": false, "error": e}),
        }
    }).await
    .unwrap_or_else(|e| serde_json::json!({"ok": false, "error": format!("nmem 导入工作线程异常: {e}")}));
    Json(v)
}

// BE-GRAPH-01：按需邻域扩图（depth 1..=5，节点上限 1..=300）
pub(crate) async fn graph_neighborhood_api(
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let node = q.get("node").map(|s| s.trim()).unwrap_or("");
    if node.is_empty() {
        return (axum::http::StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "node is required"}))).into_response();
    }
    let depth = q.get("depth").and_then(|v| v.parse::<usize>().ok()).unwrap_or(2);
    let limit = q.get("limit").and_then(|v| v.parse::<usize>().ok()).unwrap_or(80);
    // 二批：as-of 时间旅行（YYYY-MM-DD 或 RFC3339；该时点已失效的 kg 边不进图）
    let at = q.get("as_of").map(|v| v.trim()).filter(|v| !v.is_empty()).and_then(asof_instant);
    if q.get("as_of").map(|v| !v.trim().is_empty()).unwrap_or(false) && at.is_none() {
        return (axum::http::StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "as_of 格式非法（YYYY-MM-DD 或 RFC3339）"}))).into_response();
    }
    // kernel.db 打开失败降级 500 JSON（kconn_or_err 统一范式，不再 expect panic 断连）
    let conn = match kconn_or_err() { Ok(c) => c,
        Err(e) => return (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": e}))).into_response() };
    let value = graph_neighborhood_asof(&conn, node, depth, limit, at);
    let status = if value.get("error").is_some() {
        axum::http::StatusCode::NOT_FOUND
    } else {
        axum::http::StatusCode::OK
    };
    (status, Json(value)).into_response()
}

// BE-GRAPH-01：最短路（带每跳边类型/来源/权重与 mem://entity 证据）
pub(crate) async fn graph_path_v2_api(
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let from = q.get("from").map(|s| s.trim()).unwrap_or("");
    let to = q.get("to").map(|s| s.trim()).unwrap_or("");
    if from.is_empty() || to.is_empty() {
        return (axum::http::StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "from and to are required"}))).into_response();
    }
    let value = graph_path_rich(from, to);
    let status = if value.get("error").is_some() {
        axum::http::StatusCode::NOT_FOUND
    } else {
        axum::http::StatusCode::OK
    };
    (status, Json(value)).into_response()
}

// 索引维护——只读状态（规模/计数/完整性/模型文件）
pub(crate) async fn index_status_api() -> Json<serde_json::Value> {
    let Ok(conn) = kconn_or_err() else {
        return Json(serde_json::json!({"error": "kernel.db 不可用"}));
    };
    let one_i64 = |sql: &str| -> i64 {
        conn.query_row(sql, [], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0)
    };
    let integrity: String = conn.query_row("PRAGMA quick_check", [], |r| r.get(0)).unwrap_or_default();
    let (model_present, model_bytes) = match std::fs::metadata(gguf_path()) {
        Ok(m) => (true, m.len() as i64),
        Err(_) => (false, 0),
    };
    Json(serde_json::json!({
        "db": {
            "kernel_bytes": one_i64("PRAGMA page_count") * one_i64("PRAGMA page_size"),
            "freelist_bytes": one_i64("PRAGMA freelist_count") * one_i64("PRAGMA page_size"),
        },
        "counts": {
            "chunks": one_i64("SELECT COUNT(*) FROM chunks"),
            "files": one_i64("SELECT COUNT(DISTINCT file) FROM chunks"),
            "entities": one_i64("SELECT COUNT(*) FROM entities"),
            "cooccur_edges": one_i64("SELECT COUNT(*) FROM cooccur"),
            "kg_relations": one_i64("SELECT COUNT(*) FROM kg_relations"),
            "ledger_files": one_i64("SELECT COUNT(*) FROM ingest_ledger"),
        },
        "integrity": integrity,
        "model": {"present": model_present, "bytes": model_bytes},
        "build_id": runtime_build_id(),
    }))
}

// 索引维护——PRAGMA optimize（轻量统计优化，无锁表重建）
pub(crate) async fn index_optimize_api(axum::Json(body): axum::Json<serde_json::Value>) -> Json<serde_json::Value> {
    let Ok(conn) = kconn_or_err() else {
        return Json(serde_json::json!({"ok": false, "error": "kernel.db 不可用"}));
    };
    // action=dedup——同文件同文本去重（每组保留最老 rowid，向量随行删）。
    // 只清「同文件冗余」（管道性质，确定安全）；跨文件同文本是不同来源证据，不动。
    if body["action"].as_str() == Some("dedup") {
        return match conn.execute(
            "DELETE FROM chunks WHERE rowid NOT IN (SELECT MIN(rowid) FROM chunks GROUP BY file, text)",
            []) {
            Ok(n) => Json(serde_json::json!({"ok": true, "action": "dedup", "removed": n})),
            Err(error) => Json(serde_json::json!({"ok": false, "action": "dedup", "error": error.to_string()})),
        };
    }
    match conn.execute_batch("PRAGMA optimize;") {
        Ok(()) => Json(serde_json::json!({"ok": true, "action": "optimize"})),
        Err(error) => Json(serde_json::json!({"ok": false, "error": error.to_string()})),
    }
}

// 会话体检——完全重复文本块跨文件/同文件检测（不修改数据）
// 口径分级：同文件重复=管道冗余（入库已防再生+optimize dedup 可清）；
// 跨文件重复=内容性质（会话模板文本，检索层已按文本合并，存储保留作来源证据）
pub(crate) async fn index_checkup_api() -> Json<serde_json::Value> {
    let Ok(conn) = kconn_or_err() else {
        return Json(serde_json::json!({"error": "kernel.db 不可用"}));
    };
    let dup_groups: i64 = conn.query_row(
        "SELECT COUNT(*) FROM (SELECT 1 FROM chunks GROUP BY text HAVING COUNT(*)>1)",
        [], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
    let dup_rows: i64 = conn.query_row(
        "SELECT COALESCE(SUM(c)-1,0) FROM (SELECT COUNT(*) c FROM chunks GROUP BY text HAVING COUNT(*)>1)",
        [], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
    let same_file_groups: i64 = conn.query_row(
        "SELECT COUNT(*) FROM (SELECT 1 FROM chunks GROUP BY file, text HAVING COUNT(*)>1)",
        [], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
    let same_file_rows: i64 = conn.query_row(
        "SELECT COALESCE(SUM(c-1),0) FROM (SELECT COUNT(*) c FROM chunks GROUP BY file, text HAVING COUNT(*)>1)",
        [], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
    let mut samples = vec![];
    if let Ok(mut stmt) = conn.prepare(
        "SELECT file, MAX(section) s, COUNT(*) c, MIN(LENGTH(text)) len FROM chunks
         GROUP BY text HAVING c>1 ORDER BY c DESC LIMIT 8") {
        for r in stmt.query_map([], |r| Ok(serde_json::json!({
            "file": r.get::<_, String>(0)?, "section": r.get::<_, String>(1)?,
            "duplicates": r.get::<_, i64>(2)?, "text_len": r.get::<_, i64>(3)?,
        }))).unwrap().flatten() { samples.push(r); }
    }
    let empty_files: i64 = conn.query_row(
        "SELECT COUNT(*) FROM ingest_ledger l WHERE NOT EXISTS(SELECT 1 FROM chunks c WHERE c.file=l.file)",
        [], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
    Json(serde_json::json!({
        "dup_text_groups": dup_groups, "dup_text_rows": dup_rows,
        "same_file_groups": same_file_groups, "same_file_rows": same_file_rows,
        "cross_file_groups": (dup_groups - same_file_groups).max(0),
        "samples": samples,
        "ledger_files_without_chunks": empty_files,
        "note": if same_file_rows == 0 {
            if dup_rows == 0 { "" } else { "剩余重复均为跨文件同文本（会话模板/引用），检索已按文本合并，存储保留作来源证据" }
        } else {
            "同文件重复块可用 POST /api/v2/index/optimize {\"action\":\"dedup\"} 收敛（入库已防再生）；跨文件同文本保留作来源证据"
        },
    }))
}

// ── BE-LIB-01：Source 生命周期 ──
/// 源文件当前指纹（：内容 sha256 前 16 位，与 ingest_ledger 新口径同源；
/// 存量旧账比对走 ledger_sig_state 回退，本函数只产新口径）
pub(crate) fn file_sig(p: &std::path::Path) -> Option<String> {
    file_content_sig(p)
}

// 本嵌套助手原为 corpus_inbox_dir 的逐字内联副本——改调
// 唯一真相源 crate:queue:corpus_inbox_dir（P3③ 同型温床清除），调用点不动。
pub(crate) fn corpus_inbox_dir() -> std::path::PathBuf {
    crate::queue::corpus_inbox_dir()
}


// KB 知识库卷浏览按空间开放给身份 key（auth.rs 白名单放行
// GET /api/v2/sources?lib=1 与 GET /api/v2/sources/{file}）。空间过滤口径（owner
// 已批）：卷归属 = 其全部 chunks 行的空间集合——清单侧仅「全行皆 lib 且行空间
// 集合 ⊆ 授权集」可见（W3「全行皆 lib」同款哲学）；语料原料（无 lib 参数或
// lib=0）维持 身份不可见定性，handler 层直接拒（可读文案）；无块孤儿卷
//（inbox 有文件无 chunks）无空间归属证据，保守口径身份不可见；病态同名跨空间
// 卷（空间集合 ⊄ 授权集）不可见。root/本机（无身份头）不进任何身份分支，
// 全量清单/lib=0 语义/孤儿卷可见可修复全部保持零变化。
pub(crate) async fn sources_list_api(
    headers: axum::http::HeaderMap,
    uri: axum::http::Uri,
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    // lib=1 服务端过滤知识库文档——库 2781 文件远超 limit 上限，客户端过滤会漏小块 lib 卷
    let lib_only = q.get("lib").map(|v| v == "1" || v == "true").unwrap_or(false);
    // KB 身份 key 必带 lib=1——语料原料面对身份定性不可见
    // （G-8①，）：身份拒 200+error 体伪成功改 403——状态码语义与
    // memory_detail 既有 403/404 化同族（文案不变）。消费方核证：UI api.ts 403 分支
    // 同读 JSON error 字段（workspace 语料 tab useApi 错误态同型），零适配。
    let identity = identity_principal_of(&headers, &uri);
    if identity.is_some() && !lib_only {
        return (axum::http::StatusCode::FORBIDDEN, Json(serde_json::json!({"error":
            "身份 key 仅可浏览知识库卷（lib=1）——语料原料对身份 key 不可见"}))).into_response();
    }
    let Ok(conn) = kconn_or_err() else {
        return (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": "kernel.db 不可用"}))).into_response();
    };
    let status_filter = q.get("status").cloned().unwrap_or_default();
    let qtext = q.get("q").cloned().unwrap_or_default().to_lowercase();
    let limit = q.get("limit").and_then(|v| v.parse::<usize>().ok()).unwrap_or(50).clamp(1, 200);
    let offset = q.get("offset").and_then(|v| v.parse::<usize>().ok()).unwrap_or(0);
    // KB 身份可见集预查（HAVING 全行皆 lib + 行空间集合 ⊆ 授权集）。实现取舍：
    // 不改主聚合 SQL 加空间 HAVING，而以独立预查 + 集合成员后过滤——①主 SQL 对
    // root/本机字节级零变化（零变化锚下沉到 SQL 层）；②旧库/测试夹具 chunks 可缺
    // space_id 列（W3 形态），主查询不引用该列则 root 面免受列存在性影响；③inbox
    // 孤儿卷行在主查询后追加，天然不在可见集（无 chunks 行=无空间归属证据）。
    // 空集守卫：授权集为空时 IN 为非法 SQL，且语义上应不可见——直接空集。
    let visible: Option<std::collections::HashSet<String>> = identity.as_ref().map(|pr| {
        if pr.spaces.is_empty() { return std::collections::HashSet::new(); }
        let placeholders = pr.spaces.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!(
            "SELECT file FROM chunks GROUP BY file \
             HAVING SUM(CASE WHEN COALESCE(type,'')!='lib' THEN 1 ELSE 0 END)=0 \
                AND SUM(CASE WHEN COALESCE(space_id,'') IN ({placeholders}) THEN 0 ELSE 1 END)=0");
        conn.prepare(&sql)
            .and_then(|mut s| s.query_map(rusqlite::params_from_iter(pr.spaces.iter()),
                |r| r.get::<_, String>(0))
                .map(|rs| rs.filter_map(row_ok).collect()))
            .unwrap_or_default()
    });
    // 账本：file → (sig, updated_at)
    let mut ledger: std::collections::HashMap<String, (String, String)> = std::collections::HashMap::new();
    if let Ok(mut st) = conn.prepare(&format!("SELECT file,sig,{} FROM ingest_ledger", ledger_ts_col(&conn))) {
        for r in st.query_map([], |r| Ok((r.get::<_,String>(0)?, r.get::<_,String>(1)?, r.get::<_,String>(2)?))).unwrap().filter_map(row_ok) {
            ledger.insert(r.0, (r.1, r.2));
        }
    }
    // 补 type 聚合；改「全行皆 lib 才算」——旧 MIN(type) 子查询任一
    // lib 行即算 lib 卷，与 C2 走查 判型口径（write_document_core 全行皆 lib
    // 才放行覆写）不对偶，病态混合文件（直插/迁移的同名 lib+session 行）会混入知识库
    // tab。NOT EXISTS 全行非 lib 检查（COALESCE NULL type 视为非 lib，F3 守卫同口径；
    // `IS` NULL 安全等值防 NULL file 组误判）；'' = 无 type 列旧库
    let mut rows: Vec<(String, i64, String, i64, String)> = conn.prepare(
        "SELECT file, COUNT(*) c, COALESCE(MAX(date),''), COALESCE(SUM(LENGTH(text)),0), \
         CASE WHEN NOT EXISTS(SELECT 1 FROM chunks c2 WHERE c2.file IS chunks.file \
              AND COALESCE(c2.type,'')!='lib') THEN 'lib' ELSE '' END \
         FROM chunks GROUP BY file")
        .and_then(|mut s| s.query_map([], |r| Ok((r.get::<_,String>(0)?, r.get::<_,i64>(1)?, r.get::<_,String>(2)?, r.get::<_,i64>(3)?, r.get::<_,String>(4)?)))
            .map(|rs| rs.filter_map(row_ok).collect())).unwrap_or_default();
    // inbox 中有源文件但无块的（detected）
    let inbox = corpus_inbox_dir();
    if let Ok(rd) = std::fs::read_dir(&inbox) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if name.ends_with(".md") && !rows.iter().any(|(f, ..)| f == &name) {
                rows.push((name, 0, String::new(), 0, String::new()));
            }
        }
    }
    let mut items: Vec<serde_json::Value> = vec![];
    let errors = ingest_error_map(&conn);
    for (file, chunks, last_date, text_bytes, is_lib) in rows {
        // KB 身份清单侧空间过滤——不在可见集的卷（含无块孤儿卷）整行跳过；
        // root/本机 visible=None 不进此分支（零变化锚）
        if let Some(vis) = &visible {
            if !vis.contains(&file) { continue; }
        }
        let path = inbox.join(&file);
        // 内容指纹账本一致性判定（存量旧账回退，未动文件不误报 stale）
        let fresh = ledger_sig_state(&path, ledger.get(&file).map(|(s, _)| s.as_str()).unwrap_or(""));
        let (ledger_sig, updated_at) = ledger.get(&file).cloned().unwrap_or_default();
        let (status, reason) = source_status_with_error(
            chunks, &ledger_sig, fresh, errors.get(&file).map(String::as_str));
        if lib_only && is_lib.is_empty() { continue; }
        if !status_filter.is_empty() && status != status_filter { continue; }
        if !qtext.is_empty() && !file.to_lowercase().contains(&qtext) { continue; }
        items.push(serde_json::json!({"file": file, "chunks": chunks, "last_date": last_date,
            "text_bytes": text_bytes, "status": status, "reason": reason,
            "ledger_updated_at": updated_at, "lib": !is_lib.is_empty()}));
    }
    items.sort_by(|a, b| b["text_bytes"].as_i64().unwrap_or(0).cmp(&a["text_bytes"].as_i64().unwrap_or(0)));
    let total = items.len();
    let page: Vec<serde_json::Value> = items.into_iter().skip(offset).take(limit).collect();
    Json(serde_json::json!({"total": total, "offset": offset, "limit": limit, "sources": page,
        "status_contract": ["indexed", "stale", "detected", "orphan", "error"]})).into_response()
}

// KB 卷全文对身份 key 开放（白名单放行单段 {file} GET），读前
// 归属校验——该 file 全部 chunks 行须「全行皆 lib 且空间集合 ⊆ 授权集」才放行；
// 无块（孤儿卷/未入库）身份不可见拒（保守口径，与清单侧天然排除对偶）。非全行
// lib / 跨空间混布 / 越权空间各给可读文案。root/本机（无身份头）零变化。
pub(crate) async fn source_detail_api(
    headers: axum::http::HeaderMap,
    uri: axum::http::Uri,
    axum::extract::Path(file): axum::extract::Path<String>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    if file.is_empty() || file.contains("..") || file.contains('/') {
        return (axum::http::StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "非法文件名"}))).into_response();
    }
    let conn = match kconn_or_err() { Ok(c) => c,
        Err(e) => return (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": e}))).into_response() };
    // KB 身份读前归属校验（root/本机 identity_principal_of=None 直过零变化）。
    // 单查询三态：无块（孤儿卷）/ 非全行 lib / 空间集合 ⊄ 授权集，各给可读文案。
    if let Some(pr) = identity_principal_of(&headers, &uri) {
        let verdict: Result<(), String> = if pr.spaces.is_empty() {
            Err("该身份未配置可访问空间".into())
        } else {
            let placeholders = pr.spaces.iter().map(|_| "?").collect::<Vec<_>>().join(",");
            let sql = format!(
                "SELECT COUNT(*), \
                        COALESCE(SUM(CASE WHEN COALESCE(type,'')!='lib' THEN 1 ELSE 0 END),0), \
                        COALESCE(SUM(CASE WHEN COALESCE(space_id,'') IN ({placeholders}) THEN 0 ELSE 1 END),0) \
                 FROM chunks WHERE file=?");
            // 绑定顺序按占位符在 SQL 文本中的出现序：IN({spaces}) 在 SELECT 子句、
            // file=? 在 WHERE——spaces 在前 file 在后（TDD 红：曾按 [file, spaces]
            // 绑定致参数错位恒查无行，误报「未入库」）
            let mut params: Vec<String> = pr.spaces.iter().cloned().collect();
            params.push(file.clone());
            conn.query_row(&sql, rusqlite::params_from_iter(params.iter()),
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?)))
                .map_err(|e| format!("归属校验查询失败: {e}"))
                .and_then(|(total, non_lib, out_scope)| {
                    if total == 0 {
                        Err("该卷未入库（无 chunks 块）——孤儿卷对身份 key 不可见".into())
                    } else if non_lib > 0 {
                        Err("该卷含非知识库内容（非全行 lib）——身份 key 仅可浏览知识库卷".into())
                    } else if out_scope > 0 {
                        Err("该卷空间不在你的授权范围（或跨空间混布）——身份 key 不可见".into())
                    } else { Ok(()) }
                })
        };
        if let Err(msg) = verdict {
            return (axum::http::StatusCode::FORBIDDEN,
                Json(serde_json::json!({"error": msg}))).into_response();
        }
    }
    let inbox = corpus_inbox_dir();
    let path = inbox.join(&file);
    let current = file_sig(&path);
    let (ledger_sig, ledger_at): (String, String) = conn.query_row(
        &format!("SELECT sig,{} FROM ingest_ledger WHERE file=?", ledger_ts_col(&conn)), [&file],
        |r| Ok((r.get(0)?, r.get(1)?))).unwrap_or_default();
    let chunks: i64 = conn.query_row("SELECT COUNT(*) FROM chunks WHERE file=?",
        [&file], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
    let last_error: Option<String> = conn.query_row(
        "SELECT error FROM ingest_errors WHERE file=?", [&file], |r| r.get(0)).ok();
    // 状态判定用账本一致性（存量旧账回退）；current_sig 仅展示新口径指纹
    let fresh = ledger_sig_state(&path, &ledger_sig);
    let (status, reason) = source_status_with_error(
        chunks, &ledger_sig, fresh, last_error.as_deref());
    let content = std::fs::read_to_string(&path).ok()
        .map(|t| t.chars().take(200_000).collect::<String>());
    // 块预览列表叠加覆写（编辑态可见）——选全文（hash 须算全文，preview 200 字
    // 截断改 Rust 侧 chars.take(200)，与 substr(text,1,200) 字符口径逐位同义）；
    // 批查 (file,hash) 覆写，命中者 preview 换覆写文 + overridden/override_revision 标记
    // + 全文 override_text（UI 编辑预填），chunks 表原封不动。
    let mut parse_rows: Vec<(i64, String, String, String, String)> = vec![];
    if let Ok(mut st) = conn.prepare(
        "SELECT id,section,type,date,text FROM chunks WHERE file=? ORDER BY rowid LIMIT 50") {
        for r in st.query_map([&file], |r| Ok((
            r.get::<_,i64>(0)?, r.get::<_,String>(1)?, r.get::<_,String>(2)?,
            r.get::<_,String>(3)?, r.get::<_,String>(4)?))).unwrap().flatten() {
            parse_rows.push(r);
        }
    }
    let ovr_map = chunk_overrides_lookup(&conn, &parse_rows.iter()
        .map(|(_, _, _, _, t)| (file.clone(), chunk_text_hash(t)))
        .collect::<Vec<_>>());
    let mut parse: Vec<serde_json::Value> = vec![];
    for (id, section, ctype, date, text) in parse_rows {
        let mut item = serde_json::json!({
            "rowid": id, "section": section, "type": ctype, "date": date,
            "preview": text.chars().take(200).collect::<String>(),
        });
        if let Some((otext, rev)) = ovr_map.get(&(file.clone(), chunk_text_hash(&text))) {
            item["preview"] = serde_json::json!(otext.chars().take(200).collect::<String>());
            item["overridden"] = serde_json::json!(true);
            item["override_revision"] = serde_json::json!(rev);
            item["override_text"] = serde_json::json!(otext);
        }
        parse.push(item);
    }
    let body = serde_json::json!({"file": file, "status": status, "reason": reason,
        "chunks": chunks, "ledger": {"sig": ledger_sig, "updated_at": ledger_at},
        "current_sig": current, "exists": current.is_some(),
        "content": content, "parse": parse});
    (axum::http::StatusCode::OK, Json(body)).into_response()
}

pub(crate) async fn source_reparse_api(
    axum::extract::Path(file): axum::extract::Path<String>,
) -> Json<serde_json::Value> {
    // 蓝图要求"入队而非同步重算"：ingest 任务为全目录增量，ledger 指纹跳过未变文件
    // expect 收敛 + 入队去重——已排队/运行中的 ingest 未消化完时
    // 连点只累加重复 job（全量任务），幂等去重后直接复用应答
    let Ok(conn) = Connection::open(kernel_db()) else {
        return Json(serde_json::json!({"ok": false, "error": "queue.db 不可用"}));
    };
    conn.execute_batch("CREATE TABLE IF NOT EXISTS jobs(id INTEGER PRIMARY KEY AUTOINCREMENT,
        kind TEXT,label TEXT,argv TEXT,status TEXT DEFAULT 'queued',progress TEXT,
        pid INTEGER,exit_code INTEGER,created_at TEXT,started_at TEXT,
        finished_at TEXT,log TEXT DEFAULT '');").ok();
    let pending: i64 = conn.query_row(
        "SELECT COUNT(*) FROM jobs WHERE kind='ingest' AND status IN ('queued','running')",
        [], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
    if pending > 0 {
        return Json(serde_json::json!({"ok": true, "kind": "ingest", "file": file,
            "note": format!("已有 {pending} 个 ingest 任务在队列中，无需重复入队")}));
    }
    let now = now_utc();
    conn.execute("INSERT INTO jobs(kind,label,argv,status,created_at) VALUES('ingest','语料入库','[\"ingest\"]','queued',?)",
        rusqlite::params![now]).inspect_err(|e| log_event("warn", "db-write", &e.to_string())).ok();
    Json(serde_json::json!({"ok": true, "kind": "ingest", "file": file,
        "note": "已入 ingest 队列（全目录增量；仅指纹变化的文件会重算）"}))
}

/// 零产出修复端点——取已存原文重跑 ingest（幂等重灌）。doc_id（chunk id）或
/// source（文件名）二选一；鉴权走全局 remote_auth_mw（/api 面非豁免路径须凭据，
/// 身份 key 只读白名单不含本端点——写操作与管理面同权限级，Session/Cli 放行）。
pub(crate) async fn admin_reprocess_api(Json(body): Json<serde_json::Value>) -> Json<serde_json::Value> {
    let doc_id = body["doc_id"].as_i64()
        .or_else(|| body["doc_id"].as_str().and_then(|v| v.parse().ok()));
    let source = body["source"].as_str().unwrap_or_default().to_string();
    if doc_id.is_none() && source.trim().is_empty() {
        return Json(serde_json::json!({"ok": false, "error": "doc_id 或 source 必填其一"}));
    }
    // 模型缺失时显式拒绝（不静默产零——那正是本端点要修的病）
    if !Path::new(&gguf_path()).exists() {
        return Json(serde_json::json!({"ok": false, "error": "请先下载本地检索模型"}));
    }
    // 装载入 blocking 线程并 Result 化——坏 gguf 返回可读错误（原闭包
    // 内 load panic 经 spawn_blocking 变 JoinError panic 串不可读）；reprocess 的
    // embed 闭包签名返回 Vec 不可携 Err，装载前置到闭包外（ensure 后闭包内必得 Some）
    // 批嵌入换 embed_batch_shared（F3 让锁通道）——原整次持锁与
    // ingest 主路径改前同构的争用形态；Err 兜底的空产出由 ingest.rs 空产出闸拒写兜底
    let r = tokio::task::spawn_blocking(move ||
        shared_embedder_ensure().and_then(|()|
            reprocess_file_with(doc_id, &source, |texts| {
                crate::obs::embed_batch_shared(texts).unwrap_or_default()
            }))).await;
    match r {
        Ok(Ok(v)) => Json(v),
        Ok(Err(e)) => Json(serde_json::json!({"ok": false, "error": e})),
        Err(e) => Json(serde_json::json!({"ok": false, "error": e.to_string()})),
    }
}

/// 双时间轴存量回填——对存量 chunk 补 occurred 有效时间（幂等：任一 occurred
/// 列已有值的行跳过；纯增量元数据，不动文本/向量不重嵌）。鉴权走全局 remote_auth_mw
/// （/api 面写操作与管理面同权限级，admin_reprocess 同款）。
pub(crate) async fn admin_backfill_occurred_api() -> Json<serde_json::Value> {
    let r = tokio::task::spawn_blocking(backfill_occurred_run).await;
    match r {
        Ok(v) => Json(v),
        Err(e) => Json(serde_json::json!({"ok": false, "error": e.to_string()})),
    }
}

/// 单源定点提炼（有界：代表性块+价值门控+≤3条+幂等跳过）
pub(crate) async fn source_distill_api(
    axum::extract::Path(file): axum::extract::Path<String>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let r = distill_run_file(&file);
    let ok = r.get("error").is_none();
    (if ok { axum::http::StatusCode::OK } else { axum::http::StatusCode::CONFLICT },
        Json(r)).into_response()
}

/// 合并批：URL 采集（默认关闭；敏感 URL 拒外送；落 inbox 自动接 ingest→提炼链）
pub(crate) async fn source_url_ingest_api(Json(body): Json<serde_json::Value>) -> axum::response::Response {
    use axum::response::IntoResponse;
    if !url_ingest_enabled() {
        return (axum::http::StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({"error": "URL 采集默认关闭（ST_URL_INGEST=1 开启）"}))).into_response();
    }
    let raw = body["url"].as_str().unwrap_or_default().trim().to_string();
    let u = match url_guard(&raw) {
        Ok(u) => u,
        Err(e) => return (axum::http::StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": e, "rejected": true}))).into_response(),
    };
    // 收口 sync_http_client（30s 键）+ UA 迁 request 级头（对端可见性等价）
    // + 抓取段包 spawn_blocking——async handler 里 30s 同步 GET 会占死一个 runtime
    // worker（与 P0 死锁同族的「blocking 侵入 runtime」问题，分级较轻）
    let u2 = u.clone();
    let fetched = tokio::task::spawn_blocking(move || -> Result<String, String> {
        let client = crate::util::sync_http_client(30, None);
        let resp = client.get(u2.clone())
            .header(reqwest::header::USER_AGENT, "shutong-kernel/0.2 (url-ingest)")
            .send().map_err(|e| format!("抓取失败: {e}"))?;
        if !resp.status().is_success() { return Err(format!("上游 {}", resp.status())); }
        resp.text().map_err(|e| format!("读取失败: {e}"))
    }).await.unwrap_or_else(|e| Err(format!("抓取线程异常: {e}")));
    let html = match fetched {
        Ok(t) => t,
        Err(e) => return (axum::http::StatusCode::BAD_GATEWAY,
            Json(serde_json::json!({"error": e}))).into_response(),
    };
    if html.len() > 2 * 1024 * 1024 {
        return (axum::http::StatusCode::PAYLOAD_TOO_LARGE,
            Json(serde_json::json!({"error": "页面超 2MB"}))).into_response();
    }
    // 抓取段 T3 已包 spawn_blocking；此处补齐尾段——
    // html_to_text（CPU 解析）+ inbox 落盘（阻塞 IO）+ kernel.db 开库入队 ingest 同入
    // 第二个 spawn_blocking 闭包，handler 内不再有裸同步段。闸门/URL 校验/抓取段
    // 原样；状态码与响应形状零变化。
    let (status, v) = tokio::task::spawn_blocking(move || -> (axum::http::StatusCode, serde_json::Value) {
        let (title, text) = html_to_text(&html);
        if text.chars().count() < 50 {
            return (axum::http::StatusCode::UNPROCESSABLE_ENTITY,
                serde_json::json!({"error": "解析后正文过短（<50 字），疑非文档页"}));
        }
        use sha2::{Digest, Sha256};
        let sha8 = &format!("{:x}", Sha256::digest(raw.as_bytes()))[..8];
        let today = &now_utc()[..10];
        let slug = if url_slug(&title).is_empty() { "untitled".into() } else { url_slug(&title) };
        let name = format!("{today}-lib-url_{sha8}-{slug}.md");
        let path = corpus_inbox_dir().join(&name);
        let md = format!("---\nsource: url\ntype: url\ndate: {today}\norigin: url:{raw}\ntitle: {title}\n---\n\n# {title}\n\n{text}\n");
        if let Err(e) = std::fs::create_dir_all(corpus_inbox_dir())
            .and_then(|_| std::fs::write(&path, md)) {
            return (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                serde_json::json!({"error": format!("写入 inbox 失败: {e}")}));
        }
        // 接既有链：入队 ingest → 入库成块 → 索引完成自动接提炼（ 二批链路）
        let q = Connection::open(kernel_db()).ok();
        q.map(|c| c.execute("INSERT INTO jobs(kind,label,argv,status,created_at) VALUES('ingest','语料入库（URL 采集触发）','[\"ingest\"]','queued',?)",
            rusqlite::params![now_utc()]).inspect_err(|e| log_event("warn", "db-write", &e.to_string())).ok());
        (axum::http::StatusCode::OK, serde_json::json!({
            "ok": true, "file": name, "title": title,
            "chars": text.chars().count(),
            "note": "已落 inbox 并入队 ingest；入库后自动接价值提炼"}))
    }).await.unwrap_or_else(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
        serde_json::json!({"error": format!("URL 采集落盘工作线程异常: {e}")})));
    (status, Json(v)).into_response()
}

/// AI 解读（POST 起跑，GET 轮询；轨迹与归因复用 agent_runs）
pub(crate) async fn graph_interpret_api(Json(body): Json<serde_json::Value>) -> axum::response::Response {
    use axum::response::IntoResponse;
    let entity = body["entity"].as_str().unwrap_or_default();
    let conn = match Connection::open(&kernel_db()) { Ok(c) => c,
        Err(e) => return (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": e.to_string()}))).into_response() };
    match graph_interpret_setup(&conn, entity) {
        Ok((run_id, task_id)) => {
            let rid = run_id.clone();
            std::thread::spawn(move || agent_execute_run_guarded(run_id, task_id));
            (axum::http::StatusCode::OK, Json(serde_json::json!({
                "run_id": rid, "origin": "graph_interpret",
                "note": "解读运行中，轮询 GET /api/v2/graph/interpret/{run_id}"}))).into_response()
        }
        Err(e) => (axum::http::StatusCode::BAD_REQUEST, Json(serde_json::json!({"error": e}))).into_response(),
    }
}

pub(crate) async fn graph_interpret_run_api(axum::extract::Path(run_id): axum::extract::Path<String>)
    -> axum::response::Response {
    use axum::response::IntoResponse;
    let conn = match Connection::open(&kernel_db()) { Ok(c) => c,
        Err(e) => return (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": e.to_string()}))).into_response() };
    let row: Option<(String, i64, i64, String, String)> = conn.query_row(
        "SELECT status,steps,tokens,tool_calls_json,COALESCE(stop_reason,'') FROM agent_runs
         WHERE id=? AND origin='graph_interpret'", [&run_id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))).inspect_err(qr_noise).ok();
    let Some((status, steps, tokens, calls_json, stop)) = row else {
        return (axum::http::StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": "解读运行不存在"}))).into_response();
    };
    let calls: serde_json::Value = serde_json::from_str(&calls_json).unwrap_or(serde_json::json!([]));
    let finish = calls.as_array().and_then(|a| a.iter().rev()
        .find(|c| c.get("finish").is_some())
        .map(|c| c["finish"].as_str().unwrap_or_default().to_string())).unwrap_or_default();
    (axum::http::StatusCode::OK, Json(serde_json::json!({
        "run_id": run_id, "status": status, "steps": steps, "tokens": tokens,
        "stop_reason": stop, "finish": finish, "calls": calls}))).into_response()
}

/// 候选提炼令牌：sha256(file|rowid|text)
pub(crate) fn chunk_extract_hash(file: &str, rowid: i64, text: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut d = Sha256::new();
    d.update(file.as_bytes()); d.update(b"|");
    d.update(rowid.to_string().as_bytes()); d.update(b"|"); d.update(text.as_bytes());
    format!("{:x}", d.finalize())
}

pub(crate) async fn source_extract_preview_api(
    axum::extract::Path(file): axum::extract::Path<String>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let conn = match kconn_or_err() { Ok(c) => c,
        Err(e) => return (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": e}))).into_response() };
    let mut cands = vec![];
    if let Ok(mut st) = conn.prepare(
        "SELECT rowid, section, text FROM chunks WHERE file=? ORDER BY rowid LIMIT 6") {
        for r in st.query_map([&file], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
        }).unwrap().flatten() {
            let (rowid, section, text) = r;
            let title: String = text.chars().take(40).collect();
            cands.push(serde_json::json!({"rowid": rowid, "section": section,
                "title": title, "chars": text.chars().count(),
                "token": chunk_extract_hash(&file, rowid, &text)}));
        }
    }
    if cands.is_empty() {
        return (axum::http::StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": "该源无索引块，请先重解析"}))).into_response();
    }
    (axum::http::StatusCode::OK, Json(serde_json::json!({"file": file, "candidates": cands}))).into_response()
}

pub(crate) async fn source_extract_apply_api(
    axum::extract::Path(file): axum::extract::Path<String>,
    Json(body): Json<serde_json::Value>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let rowid = body["rowid"].as_i64().unwrap_or(0);
    let token = body["token"].as_str().unwrap_or_default().to_string();
    if token.is_empty() {
        return (axum::http::StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "缺 preview token"}))).into_response();
    }
    let conn = match kconn_or_err() { Ok(c) => c,
        Err(e) => return (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": e}))).into_response() };
    let Ok((text, section)) = conn.query_row(
        "SELECT text,section FROM chunks WHERE file=? AND rowid=?",
        rusqlite::params![file, rowid], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))) else {
        return (axum::http::StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": "块不存在"}))).into_response();
    };
    if chunk_extract_hash(&file, rowid, &text) != token {
        return (axum::http::StatusCode::CONFLICT,
            Json(serde_json::json!({"error": "索引块已重建，候选已过期，请重新预览"}))).into_response();
    }
    let title: String = text.chars().take(40).collect();
    let source_ref = format!("corpus/inbox/{file}#chunk-{rowid}");
    // 原顺序先 lock+load 再查存在性——模型缺失时 load panic 先炸，
    // 存在性 409 分支不可达（conn.rs thread_inbox apply 的 同款旧病）。现
    // 存在性前置（缺失→409 指引不变）+ 装载 Result 化（坏 gguf→409 可读错误）
    if !Path::new(&gguf_path()).exists() {
        return (axum::http::StatusCode::CONFLICT,
            Json(serde_json::json!({"error": "请先下载本地检索模型"}))).into_response();
    }
    // 写段迁 spawn_blocking（ 模式，write_document_api
    // 同型）。模型装载前置（gguf 存在性 409）与块存在性/token 校验留闭包外（X2 的
    // 404→409 响应次序零变化）；闭包内=ensure 装载（OnceLock 幂等，X2 起闭包内前置
    // 先例）→ 锁内 remember_core_src（嵌入推理 + memory.db/kernel.db 同步写段——
    // MutexGuard !Send 不可跨闭包，锁获取与写段同入闭包）。状态码逐路径原样：
    // ensure/守护 None→409；remember 结果（含 ok:false duplicate/kernel 错误形态）
    // 原样 200 透传——不得按 "error" 键泛化映射（防 200→409 行为漂移）。
    let (status, v) = tokio::task::spawn_blocking(move || -> (axum::http::StatusCode, serde_json::Value) {
        if let Err(e) = shared_embedder_ensure() {
            return (axum::http::StatusCode::CONFLICT, serde_json::json!({"error": e}));
        }
        let mut guard = shared_embedder().lock().unwrap_or_else(|e| e.into_inner());
        // ensure 成功后必 Some；防御性 None 降级 409 不 panic
        let Some(emb) = guard.as_mut() else {
            return (axum::http::StatusCode::CONFLICT,
                serde_json::json!({"error": "嵌入器不可用，请重试"}));
        };
        (axum::http::StatusCode::OK,
            remember_core_src(emb, &text, &title, "fact", 0.5, 1.0, &source_ref, "agent"))
    }).await
    .unwrap_or_else(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
        serde_json::json!({"error": format!("候选入记忆工作线程异常: {e}")})));
    let _ = section;
    (status, Json(v)).into_response()
}

// ── /18 FE-TREE-01：全局搜索 + 知识树 ──
/// 跨类型快速建议（本地 LIKE，低延迟）；最近访问由前端 localStorage 合并
pub(crate) async fn search_suggest_api(
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Json<serde_json::Value> {
    let qs = q.get("q").map(|s| s.trim()).unwrap_or("");
    if qs.len() < 1 {
        return Json(serde_json::json!({"suggestions": []}));
    }
    let like = format!("%{qs}%");
    let mut out: Vec<serde_json::Value> = vec![];
    let m = mem_db();
    if let Ok(mut st) = m.prepare(
        "SELECT id,title,type FROM memories WHERE status='active' AND (title LIKE ?1 OR content LIKE ?1) ORDER BY rowid DESC LIMIT 4") {
        for r in st.query_map([&like], |r| Ok((r.get::<_,String>(0)?, r.get::<_,String>(1)?, r.get::<_,String>(2)?))).unwrap().filter_map(row_ok) {
            out.push(serde_json::json!({"kind": "memory", "id": r.0, "title": r.1,
                "uri": format!("mem://memory/{}", r.0)}));
            let _ = r.2;
        }
    }
    let Ok(k) = kconn_or_err() else {
        return Json(serde_json::json!({"error": "kernel.db 不可用"}));
    };
    if let Ok(mut st) = k.prepare(
        "SELECT name, count FROM entities WHERE name LIKE ?1 ORDER BY count DESC LIMIT 3") {
        for r in st.query_map([&like], |r| Ok((r.get::<_,String>(0)?, r.get::<_,i64>(1)?))).unwrap().filter_map(row_ok) {
            out.push(serde_json::json!({"kind": "entity", "id": r.0, "title": r.0,
                "count": r.1, "uri": format!("mem://entity/{}", mem_uri_encode(&r.0))}));
        }
    }
    if let Ok(mut st) = k.prepare(
        "SELECT DISTINCT file FROM chunks WHERE file LIKE ?1 ORDER BY file DESC LIMIT 3") {
        for r in st.query_map([&like], |r| r.get::<_, String>(0)).unwrap().filter_map(row_ok) {
            out.push(serde_json::json!({"kind": "source", "id": r.clone(), "title": r,
                "uri": format!("mem://source/{}", mem_uri_encode(&r))}));
        }
    }
    out.truncate(10);
    Json(serde_json::json!({"suggestions": out}))
}

/// 统一结构化搜索：kind/space/时间/状态筛选，结果统一 URI
// mem_fs 谓词面入口（ls/cat/grep/recall；recall 复用统一检索走混合排序）
pub(crate) async fn fs_api(axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>)
    -> axum::response::Response {
    use axum::response::IntoResponse;
    let op = q.get("op").map(|s| s.trim()).unwrap_or_default().to_string();
    let path = q.get("path").map(|s| s.trim()).unwrap_or_default().to_string();
    let qs = q.get("q").map(|s| s.trim()).unwrap_or_default().to_string();
    let limit = q.get("limit").and_then(|v| v.parse::<usize>().ok()).unwrap_or(20).clamp(1, 50);
    let m = mem_db();
    let k = match kconn_or_err() { Ok(c) => c,
        Err(e) => return (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": e}))).into_response() };
    match op.as_str() {
        "ls" => match fs_ls(&m, &k, &path) {
            Ok(entries) => (axum::http::StatusCode::OK,
                Json(serde_json::json!({"op": "ls", "path": path, "entries": entries}))).into_response(),
            Err(e) => (axum::http::StatusCode::NOT_FOUND,
                Json(serde_json::json!({"error": e}))).into_response(),
        },
        "cat" => match fs_cat(&m, &k, &path) {
            Ok(node) => (axum::http::StatusCode::OK,
                Json(serde_json::json!({"op": "cat", "path": path, "node": node}))).into_response(),
            Err(e) => (axum::http::StatusCode::NOT_FOUND,
                Json(serde_json::json!({"error": e}))).into_response(),
        },
        "grep" => {
            if qs.is_empty() { return (axum::http::StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": "grep 需要参数 q"}))).into_response(); }
            (axum::http::StatusCode::OK, Json(serde_json::json!({"op": "grep", "q": qs,
                "hits": fs_grep(&m, &k, &qs, limit)}))).into_response()
        }
        "recall" => {
            if qs.is_empty() { return (axum::http::StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": "recall 需要参数 q"}))).into_response(); }
            let Json(r) = search_v2_api(Json(serde_json::json!({"q": qs, "limit": 10}))).await;
            (axum::http::StatusCode::OK, Json(serde_json::json!({"op": "recall", "q": qs,
                "hits": r.get("results").cloned().unwrap_or_default()}))).into_response()
        }
        "find" => {
            let g = |name: &str| q.get(name).map(|s| s.trim()).unwrap_or_default().to_string();
            // find 负例收口——type 白名单外原静默空（want 闭包永不命中）；
            // type=entity 无 mentions 原静默空（实体分支按提及词匹配，缺词整支短路）。
            // 两类合法-looking 查询拿空结果均无诊断价值，改 400 可指导（mode 白名单同款）。
            let ftype = g("type");
            if !ftype.is_empty() && !["memory", "crystal", "entity"].contains(&ftype.as_str()) {
                return (axum::http::StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({"error": format!("type 只接受 memory|crystal|entity（收到 {ftype}）")})))
                    .into_response();
            }
            if ftype == "entity" && g("mentions").is_empty() {
                return (axum::http::StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({"error": "type=entity 需要参数 mentions（实体按提及词匹配）；浏览实体清单用 op=ls path=/entities"})))
                    .into_response();
            }
            let rows = fs_find_with_prefix(&m, &k, &ftype, &g("label"), &g("since"), &g("until"),
                &g("mentions"), &g("prefix"), limit);
            (axum::http::StatusCode::OK, Json(serde_json::json!({"op": "find",
                "count": rows.len(), "results": rows,
                "usage": "find?type=memory|crystal|entity&label=&since=&until=&mentions=&prefix=&limit="}))).into_response()
        }
        _ => (axum::http::StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "op 支持 ls/cat/grep/recall/find；write 走 POST（默认关，ST_FS_WRITE=1 或设置开启）"}))).into_response(),
    }
}

fn embed_text_for_revision(text: &str, tag: &str) -> Option<Vec<u8>> {
    if text.trim().is_empty() || !Path::new(&gguf_path()).exists() {
        return None;
    }
    match shared_embedder_ensure() {
        Ok(()) => {
            let mut g = shared_embedder().lock().unwrap_or_else(|e| e.into_inner());
            g.as_mut().map(|e| vec_to_blob(&e.embed(&[text.to_string()]).remove(0)))
        }
        Err(e) => {
            log_event("warn", tag, &format!("嵌入器装载失败，降级只更文本列: {e}"));
            None
        }
    }
}

// fs write 谓词——白名单 /memories/{id}，闸门默认关
pub(crate) async fn fs_write_api(Json(body): Json<serde_json::Value>) -> axum::response::Response {
    use axum::response::IntoResponse;
    if !fs_write_enabled() {
        return (axum::http::StatusCode::FORBIDDEN,
            Json(serde_json::json!({"ok": false,
                "error": "fs write 默认关闭（fs 只读安全口径）；ST_FS_WRITE=1 或 config.json fs_write=true 显式开启"}))).into_response();
    }
    let path = body["path"].as_str().unwrap_or_default().trim().to_string();
    let Ok(id) = fs_write_target(&path) else {
        return (axum::http::StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"ok": false, "error": "路径不在白名单：write 仅支持 /memories/{id}"}))).into_response();
    };
    let (status, v) = tokio::task::spawn_blocking(move || -> (axum::http::StatusCode, serde_json::Value) {
        let vec = body["body"].as_str().and_then(|t| embed_text_for_revision(t, "fs"));
        let m = mem_db();
        let k = match kconn_or_err() { Ok(c) => c,
            Err(e) => return (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                serde_json::json!({"error": e})) };
        match fs_write_memory_in(&m, &k, &id, &body, vec) {
            Ok(v) => (axum::http::StatusCode::OK, v),
            Err(e) => (axum::http::StatusCode::BAD_REQUEST,
                serde_json::json!({"ok": false, "error": e})),
        }
    }).await.unwrap_or_else(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
        serde_json::json!({"ok": false, "error": format!("fs 写入工作线程异常: {e}")})));
    (status, Json(v)).into_response()
}

/// Phase E2：显式编辑记忆正文/标题/标签（仅限本机/管理员；自动留存修订快照，绝不被夜间自动任务调用）。
pub(crate) async fn memory_edit_api(
    headers: axum::http::HeaderMap,
    uri: axum::http::Uri,
    Json(body): Json<serde_json::Value>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    if identity_principal_of(&headers, &uri).is_some() {
        return (axum::http::StatusCode::FORBIDDEN,
            Json(serde_json::json!({"ok": false, "error": "记忆显式编辑仅限本机/管理员"}))).into_response();
    }
    let id = body["id"].as_str().unwrap_or_default().trim().to_string();
    if id.is_empty() {
        return (axum::http::StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"ok": false, "error": "id 必填"}))).into_response();
    }
    if body["body"].as_str().is_none()
        && body["title"].as_str().is_none()
        && body["labels"].as_str().is_none()
        && body["scope"].as_str().is_none()
    {
        return (axum::http::StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"ok": false, "error": "至少提供 title / body / labels / scope 之一"}))).into_response();
    }
    let (status, v) = tokio::task::spawn_blocking(move || -> (axum::http::StatusCode, serde_json::Value) {
        let vec = body["body"].as_str().and_then(|t| embed_text_for_revision(t, "memory.edit"));
        let m = mem_db();
        let k = match kconn_or_err() { Ok(c) => c,
            Err(e) => return (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                serde_json::json!({"ok": false, "error": e})) };
        match fs_write_memory_in(&m, &k, &id, &body, vec) {
            Ok(v) => {
                if v["ok"].as_bool() == Some(true) && v["unchanged"].as_bool() != Some(true) {
                    audit("memory.edit", &id, &serde_json::json!({
                        "rev_num": v["rev_num"],
                        "reason": body["reason"].as_str().unwrap_or(""),
                    }).to_string());
                }
                (axum::http::StatusCode::OK, v)
            }
            Err(e) => (axum::http::StatusCode::BAD_REQUEST,
                serde_json::json!({"ok": false, "error": e})),
        }
    }).await.unwrap_or_else(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
        serde_json::json!({"ok": false, "error": format!("记忆编辑工作线程异常: {e}")})));
    (status, Json(v)).into_response()
}

/// Phase E2：安全回滚到指定历史快照（回滚即生成新版本，永不覆盖历史记录；仅限本机/管理员）。
pub(crate) async fn memory_rollback_api(
    headers: axum::http::HeaderMap,
    uri: axum::http::Uri,
    Json(body): Json<serde_json::Value>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    if identity_principal_of(&headers, &uri).is_some() {
        return (axum::http::StatusCode::FORBIDDEN,
            Json(serde_json::json!({"ok": false, "error": "记忆回滚仅限本机/管理员"}))).into_response();
    }
    let id = body["id"].as_str().unwrap_or_default().trim().to_string();
    let target_rev = body["target_rev"].as_i64().unwrap_or(0);
    let reason = body["reason"].as_str().unwrap_or_default().trim().to_string();
    if id.is_empty() || target_rev < 1 {
        return (axum::http::StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"ok": false, "error": "id 必填且 target_rev 须为 >= 1 的整数"}))).into_response();
    }
    let (status, v) = tokio::task::spawn_blocking(move || -> (axum::http::StatusCode, serde_json::Value) {
        let m = mem_db();
        let k = match kconn_or_err() { Ok(c) => c,
            Err(e) => return (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                serde_json::json!({"ok": false, "error": e})) };
        let target_content: String = m
            .query_row(
                "SELECT COALESCE(content,'') FROM memory_revisions WHERE memory_id=?1 AND rev_num=?2",
                rusqlite::params![&id, target_rev],
                |r| r.get(0),
            )
            .unwrap_or_default();
        let vec = if target_content.is_empty() {
            None
        } else {
            embed_text_for_revision(&target_content, "memory.rollback")
        };
        match crate::rules_api::rollback_memory_revision_in(&m, &k, &id, target_rev, "root", &reason, vec) {
            Ok(v) => {
                if v["ok"].as_bool() == Some(true) && v["unchanged"].as_bool() != Some(true) {
                    audit("memory.rollback", &id, &serde_json::json!({
                        "target_rev": target_rev,
                        "rev_num": v["rev_num"],
                        "reason": reason,
                    }).to_string());
                }
                (axum::http::StatusCode::OK, v)
            }
            Err(e) => (axum::http::StatusCode::BAD_REQUEST,
                serde_json::json!({"ok": false, "error": e})),
        }
    }).await.unwrap_or_else(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
        serde_json::json!({"ok": false, "error": format!("记忆回滚工作线程异常: {e}")})));
    (status, Json(v)).into_response()
}

// ═══ ：chunk_overrides 检索块覆写编辑层（写侧 + 预填读 + 写闸状态）═══
// 铁律：chunks.text 禁改（retrieval.rs chunks_stamp 段明令注释）——人工修正只进
// chunk_overrides 覆写表（键=(file, text_hash)，hash=sha256(原块全文)），检索/详情
// 读取时叠加展示，原块原封不动。重灌哈希重挂：重灌后 rowid 变但未变文本 hash 相同
// → 覆写自然挂回新块；文本变了 hash 不匹配 → 自然失活（行保留作历史，不应用），
// 无需 ingest 侧改动。写闸与 fs_write 同口径（rules_api:fs_write_enabled：env
// ST_FS_WRITE=1 或 config.json fs_write=true），关闸 403 文案同款风格。

/// 写闸判定复用结论：fs_write_enabled 为 pub(crate) 纯函数（rules_api.rs ），
/// 直接调用，不另抄判定逻辑。
fn chunk_override_gate_closed() -> bool { !fs_write_enabled() }

/// 请求参数解析（写/删/读三端点共用）：file 合法性守卫 +
/// chunk_id（数字或数字串双形态）。
fn chunk_override_parse(file: Option<&str>, chunk_id: &serde_json::Value)
    -> Result<(String, i64), (axum::http::StatusCode, serde_json::Value)> {
    let file = file.unwrap_or_default().trim().to_string();
    if file.is_empty() || file.contains("..") || file.contains('/') {
        return Err((axum::http::StatusCode::BAD_REQUEST,
            serde_json::json!({"ok": false, "error": "非法文件名"})));
    }
    let id = chunk_id.as_i64()
        .or_else(|| chunk_id.as_str().and_then(|v| v.parse().ok()))
        .unwrap_or(0);
    if id <= 0 {
        return Err((axum::http::StatusCode::BAD_REQUEST,
            serde_json::json!({"ok": false, "error": "chunk_id 必填（chunks.rowid 数字）"})));
    }
    Ok((file, id))
}

/// 块覆写 UPSERT：校验块存在（id+file 匹配）与 text 非空 → 算当前块全文 hash →
/// 同 (file,hash) 已存在则更新覆写文 revision+1+updated_at，否则插入 revision=1。
/// 响应 {ok, file, text_hash, revision}。
pub(crate) async fn chunk_override_api(Json(body): Json<serde_json::Value>) -> axum::response::Response {
    use axum::response::IntoResponse;
    if chunk_override_gate_closed() {
        return (axum::http::StatusCode::FORBIDDEN,
            Json(serde_json::json!({"ok": false,
                "error": "块覆写默认关闭（fs 只读安全口径）；ST_FS_WRITE=1 或 config.json fs_write=true 显式开启"}))).into_response();
    }
    let (file, chunk_id) = match chunk_override_parse(body["file"].as_str(), &body["chunk_id"]) {
        Ok(p) => p,
        Err((st, v)) => return (st, Json(v)).into_response(),
    };
    let Some(text) = body["text"].as_str().map(str::to_string) else {
        return (axum::http::StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"ok": false, "error": "text 必填（覆写正文，非空）"}))).into_response();
    };
    if text.trim().is_empty() {
        return (axum::http::StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"ok": false, "error": "text 必填（覆写正文，非空白）"}))).into_response();
    }
    let source = body["source"].as_str().unwrap_or("ui").to_string();
    let conn = match kconn_or_err() { Ok(c) => c,
        Err(e) => return (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": e}))).into_response() };
    // 懒建兜底（source_reparse jobs 表同款惯例；DDL 单一真相源=conn.rs 常量）
    conn.execute_batch(crate::conn::CHUNK_OVERRIDES_DDL)
        .map_err(|e| log_event("warn", "db-write", &format!("chunk_overrides 懒建失败: {e}"))).ok();
    let Ok((chunk_text, section)) = conn.query_row(
        "SELECT text, COALESCE(section,'') FROM chunks WHERE id=? AND file=?",
        rusqlite::params![chunk_id, file],
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))) else {
        return (axum::http::StatusCode::NOT_FOUND,
            Json(serde_json::json!({"ok": false, "error": "块不存在（chunk_id 与 file 不匹配）"}))).into_response();
    };
    let hash = chunk_text_hash(&chunk_text);
    // UPSERT：覆写只进本表（UNIQUE(file,text_hash) 冲突目标），chunks 表零写入
    if let Err(e) = conn.execute(
        "INSERT INTO chunk_overrides(file, section, text_hash, override_text, revision, source, created_at, updated_at)
         VALUES(?,?,?,?,1,?,datetime('now'),datetime('now'))
         ON CONFLICT(file, text_hash) DO UPDATE SET
           override_text=excluded.override_text, section=excluded.section,
           source=excluded.source, revision=chunk_overrides.revision+1,
           updated_at=excluded.updated_at",
        rusqlite::params![file, section, hash, text, source]) {
        return (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"ok": false, "error": format!("覆写写入失败: {e}")}))).into_response();
    }
    let revision: i64 = conn.query_row(
        "SELECT revision FROM chunk_overrides WHERE file=? AND text_hash=?",
        [&file, &hash], |r| r.get(0)).unwrap_or(1);
    Json(serde_json::json!({"ok": true, "file": file, "chunk_id": chunk_id,
        "text_hash": hash, "revision": revision})).into_response()
}

/// 块覆写撤销（DELETE 覆写行，检索/详情回原文展示）：按当前块全文 hash 定位；
/// 块不存在 404、无覆写行 404。chunks 表依旧零写入。
pub(crate) async fn chunk_override_delete_api(Json(body): Json<serde_json::Value>) -> axum::response::Response {
    use axum::response::IntoResponse;
    if chunk_override_gate_closed() {
        return (axum::http::StatusCode::FORBIDDEN,
            Json(serde_json::json!({"ok": false,
                "error": "块覆写默认关闭（fs 只读安全口径）；ST_FS_WRITE=1 或 config.json fs_write=true 显式开启"}))).into_response();
    }
    let (file, chunk_id) = match chunk_override_parse(body["file"].as_str(), &body["chunk_id"]) {
        Ok(p) => p,
        Err((st, v)) => return (st, Json(v)).into_response(),
    };
    let conn = match kconn_or_err() { Ok(c) => c,
        Err(e) => return (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": e}))).into_response() };
    let Ok((chunk_text,)) = conn.query_row(
        "SELECT text FROM chunks WHERE id=? AND file=?",
        rusqlite::params![chunk_id, file], |r| Ok((r.get::<_, String>(0)?,))) else {
        return (axum::http::StatusCode::NOT_FOUND,
            Json(serde_json::json!({"ok": false, "error": "块不存在（chunk_id 与 file 不匹配）"}))).into_response();
    };
    let hash = chunk_text_hash(&chunk_text);
    let n = conn.execute(
        "DELETE FROM chunk_overrides WHERE file=? AND text_hash=?",
        [&file, &hash]).unwrap_or(0);
    if n == 0 {
        return (axum::http::StatusCode::NOT_FOUND,
            Json(serde_json::json!({"ok": false, "error": "该块无覆写记录"}))).into_response();
    }
    Json(serde_json::json!({"ok": true, "file": file, "chunk_id": chunk_id,
        "text_hash": hash, "deleted": n, "note": "覆写已撤销，检索/详情恢复原文展示"})).into_response()
}

/// 块覆写预填读（只读无闸）：原块全文 + 当前覆写（无则 null）——UI 编辑预填一次取全
///（preview 截 200 字不能当编辑底稿，覆写长文被 200 字预填覆盖属数据损失）。
pub(crate) async fn chunk_override_get_api(
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let (file, chunk_id) = match chunk_override_parse(q.get("file").map(String::as_str),
        &serde_json::json!(q.get("chunk_id").cloned().unwrap_or_default())) {
        Ok(p) => p,
        Err((st, v)) => return (st, Json(v)).into_response(),
    };
    let conn = match kconn_or_err() { Ok(c) => c,
        Err(e) => return (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": e}))).into_response() };
    let Ok((chunk_text,)) = conn.query_row(
        "SELECT text FROM chunks WHERE id=? AND file=?",
        rusqlite::params![chunk_id, file], |r| Ok((r.get::<_, String>(0)?,))) else {
        return (axum::http::StatusCode::NOT_FOUND,
            Json(serde_json::json!({"ok": false, "error": "块不存在（chunk_id 与 file 不匹配）"}))).into_response();
    };
    let hash = chunk_text_hash(&chunk_text);
    let ovr: Option<(String, i64)> = conn.query_row(
        "SELECT override_text, revision FROM chunk_overrides WHERE file=? AND text_hash=?",
        [&file, &hash], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))).ok();
    Json(serde_json::json!({"ok": true, "file": file, "chunk_id": chunk_id,
        "text_hash": hash, "chunk_text": chunk_text,
        "overridden": ovr.is_some(),
        "override_text": ovr.as_ref().map(|(t, _)| t),
        "revision": ovr.as_ref().map(|(_, r)| r)})).into_response()
}

/// fs_write 写闸只读状态——UI 据此显隐块覆写编辑入口（真相源=rules_api:fs_write_enabled，
/// 与写侧两端点判定同一函数，杜绝状态面与闸面漂移）。
pub(crate) async fn fs_write_status_api() -> Json<serde_json::Value> {
    Json(serde_json::json!({"fs_write": fs_write_enabled()}))
}

pub(crate) async fn search_v2_api(
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    let qs = body["q"].as_str().unwrap_or_default().trim().to_string();
    let kind = body["kind"].as_str().unwrap_or_default().to_string();
    let space = body["space"].as_str().unwrap_or_default().to_string();
    let from = body["from"].as_str().unwrap_or_default().to_string();
    let to = body["to"].as_str().unwrap_or_default().to_string();
    let status = body["status"].as_str().unwrap_or("active").to_string();
    let limit = body["limit"].as_u64().unwrap_or(30).clamp(1, 100) as usize;
    // 空格分词 AND 匹配——每词都须命中（词配 title 或 content），多词查询不再整串当
    // 子串（旧口径「熔断 评审」恒 0、单词才有效，用户实测多词全零误判端点坏死）
    let terms: Vec<String> = qs.split_whitespace().map(|t| format!("%{t}%")).collect();
    let mut results: Vec<serde_json::Value> = vec![];
    let want = |k: &str| kind.is_empty() || kind == k;
    if qs.is_empty() {
        return Json(serde_json::json!({"results": [], "note": "空查询请用 /api/v2/tree 或 suggest"}));
    }
    if want("memory") {
        let m = mem_db();
        let mut sql = "SELECT id,title,type,created_at,substr(content,1,160) FROM memories WHERE status=?1".to_string();
        let mut params: Vec<Box<dyn rusqlite::ToSql>> = vec![Box::new(status.clone())];
        for t in &terms {
            let idx = params.len() + 1;
            sql.push_str(&format!(" AND (title LIKE ?{idx} OR content LIKE ?{idx})"));
            params.push(Box::new(t.clone()));
        }
        let mut idx = params.len() + 1;
        if !space.is_empty() { sql.push_str(&format!(" AND space_id=?{idx}")); params.push(Box::new(space.clone())); idx += 1; }
        if !from.is_empty() { sql.push_str(&format!(" AND datetime(created_at)>=datetime(?{idx})")); params.push(Box::new(from.clone())); idx += 1; }
        if !to.is_empty() { sql.push_str(&format!(" AND datetime(created_at)<=datetime(?{idx})")); params.push(Box::new(to.clone())); }
        sql.push_str(" ORDER BY rowid DESC LIMIT 40");
        if let Ok(mut st) = m.prepare(&sql) {
            let refs: Vec<&dyn rusqlite::ToSql> = params.iter().map(|b| b.as_ref()).collect();
            for r in st.query_map(refs.as_slice(), |r| Ok(serde_json::json!({
                "kind": "memory", "id": r.get::<_,String>(0)?, "title": r.get::<_,String>(1)?,
                "type": r.get::<_,String>(2)?, "date": r.get::<_,String>(3)?,
                "snippet": r.get::<_,String>(4)?,
                "uri": format!("mem://memory/{}", r.get::<_,String>(0)?),
            }))).unwrap().flatten() { results.push(r); }
        };
    }
    if want("entity") {
        let Ok(k) = kconn_or_err() else {
            return Json(serde_json::json!({"error": "kernel.db 不可用"}));
        };
        let mut esql = "SELECT name, count FROM entities WHERE 1=1".to_string();
        let mut eparams: Vec<Box<dyn rusqlite::ToSql>> = vec![];
        for t in &terms {
            let idx = eparams.len() + 1;
            esql.push_str(&format!(" AND name LIKE ?{idx}"));
            eparams.push(Box::new(t.clone()));
        }
        esql.push_str(" ORDER BY count DESC LIMIT 20");
        if let Ok(mut st) = k.prepare(&esql) {
            let refs: Vec<&dyn rusqlite::ToSql> = eparams.iter().map(|b| b.as_ref()).collect();
            for r in st.query_map(refs.as_slice(), |r| Ok((r.get::<_,String>(0)?, r.get::<_,i64>(1)?))).unwrap().filter_map(row_ok) {
                results.push(serde_json::json!({"kind": "entity", "id": r.0, "title": r.0,
                    "count": r.1, "uri": format!("mem://entity/{}", mem_uri_encode(&r.0))}));
            };
        };
    }
    if want("source") {
        let Ok(k) = kconn_or_err() else {
            return Json(serde_json::json!({"error": "kernel.db 不可用"}));
        };
        let mut ssql = "SELECT file, COUNT(*) c, COALESCE(MAX(date),'') d FROM chunks WHERE 1=1".to_string();
        let mut sparams: Vec<Box<dyn rusqlite::ToSql>> = vec![];
        for t in &terms {
            let idx = sparams.len() + 1;
            ssql.push_str(&format!(" AND file LIKE ?{idx}"));
            sparams.push(Box::new(t.clone()));
        }
        ssql.push_str(" GROUP BY file ORDER BY file DESC LIMIT 20");
        if let Ok(mut st) = k.prepare(&ssql) {
            let refs: Vec<&dyn rusqlite::ToSql> = sparams.iter().map(|b| b.as_ref()).collect();
            for r in st.query_map(refs.as_slice(), |r| Ok((r.get::<_,String>(0)?, r.get::<_,i64>(1)?, r.get::<_,String>(2)?))).unwrap().filter_map(row_ok) {
                results.push(serde_json::json!({"kind": "source", "id": r.0, "title": r.0,
                    "chunks": r.1, "date": r.2,
                    "uri": format!("mem://source/{}", mem_uri_encode(&r.0))}));
            };
        };
    }
    results.truncate(limit);
    Json(serde_json::json!({"results": results, "count": results.len()}))
}

/// 知识树延迟加载：根=类型桶；memories/sources 按月，entities 按首字母，其余直列
pub(crate) async fn tree_api(
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Json<serde_json::Value> {
    let kind = q.get("kind").cloned().unwrap_or_default();
    let parent = q.get("parent").cloned().unwrap_or_default();
    let m = mem_db();
    let Ok(k) = kconn_or_err() else {
        return Json(serde_json::json!({"error": "kernel.db 不可用"}));
    };
    if kind.is_empty() {
        let memories: i64 = m.query_row("SELECT COUNT(*) FROM memories WHERE status='active'", [], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
        let sources: i64 = k.query_row("SELECT COUNT(DISTINCT file) FROM chunks", [], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
        let entities: i64 = k.query_row("SELECT COUNT(*) FROM entities", [], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
        let crystals: i64 = m.query_row("SELECT COUNT(*) FROM crystals", [], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
        let skills: i64 = m.query_row("SELECT COUNT(*) FROM skills", [], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
        return Json(serde_json::json!({"children": [
            {"type": "bucket", "kind": "memories", "label": "记忆", "count": memories},
            {"type": "bucket", "kind": "sources", "label": "语料源", "count": sources},
            {"type": "bucket", "kind": "entities", "label": "实体", "count": entities},
            {"type": "bucket", "kind": "crystals", "label": "结晶", "count": crystals},
            {"type": "bucket", "kind": "skills", "label": "技能", "count": skills},
        ]}));
    }
    match kind.as_str() {
        "memories" => {
            if parent.is_empty() {
                let mut buckets = vec![];
                if let Ok(mut st) = m.prepare(
                    "SELECT substr(created_at,1,7) ym, COUNT(*) c FROM memories WHERE status='active'                          GROUP BY ym ORDER BY ym DESC") {
                    for r in st.query_map([], |r| Ok((r.get::<_,String>(0)?, r.get::<_,i64>(1)?))).unwrap().filter_map(row_ok) {
                        buckets.push(serde_json::json!({"type": "bucket", "kind": "memories",
                            "parent": r.0, "label": r.0, "count": r.1}));
                    }
                }
                return Json(serde_json::json!({"kind": "memories", "children": buckets}));
            }
            let mut children = vec![];
            if let Ok(mut st) = m.prepare(
                "SELECT id,title,type,substr(created_at,1,10) d FROM memories WHERE status='active'                      AND substr(created_at,1,7)=? ORDER BY rowid DESC LIMIT 200") {
                for r in st.query_map([&parent], |r| Ok((r.get::<_,String>(0)?, r.get::<_,String>(1)?, r.get::<_,String>(2)?, r.get::<_,String>(3)?))).unwrap().filter_map(row_ok) {
                    children.push(serde_json::json!({"type": "leaf", "kind": "memory", "id": r.0,
                        "label": r.1, "type_field": r.2, "date": r.3,
                        "uri": format!("mem://memory/{}", r.0)}));
                }
            }
            Json(serde_json::json!({"kind": "memories", "parent": parent, "children": children}))
        }
        "sources" => {
            if parent.is_empty() {
                let mut buckets = vec![];
                if let Ok(mut st) = k.prepare(
                    "SELECT DISTINCT substr(file,1,7) ym FROM chunks ORDER BY ym DESC") {
                    for r in st.query_map([], |r| r.get::<_, String>(0)).unwrap().filter_map(row_ok) {
                        buckets.push(serde_json::json!({"type": "bucket", "kind": "sources",
                            "parent": r.clone(), "label": r}));
                    }
                }
                return Json(serde_json::json!({"kind": "sources", "children": buckets}));
            }
            let mut children = vec![];
            if let Ok(mut st) = k.prepare(
                "SELECT file, COUNT(*) c, COALESCE(MAX(date),'') d FROM chunks WHERE substr(file,1,7)=?                      GROUP BY file ORDER BY file DESC LIMIT 200") {
                for r in st.query_map([&parent], |r| Ok((r.get::<_,String>(0)?, r.get::<_,i64>(1)?, r.get::<_,String>(2)?))).unwrap().filter_map(row_ok) {
                    children.push(serde_json::json!({"type": "leaf", "kind": "source", "id": r.0,
                        "label": r.0, "chunks": r.1, "date": r.2,
                        "uri": format!("mem://source/{}", mem_uri_encode(&r.0))}));
                }
            }
            Json(serde_json::json!({"kind": "sources", "parent": parent, "children": children}))
        }
        "entities" => {
            if parent.is_empty() {
                let mut buckets = vec![];
                if let Ok(mut st) = k.prepare(
                    "SELECT DISTINCT substr(name,1,1) ch FROM entities ORDER BY ch") {
                    for r in st.query_map([], |r| r.get::<_, String>(0)).unwrap().filter_map(row_ok) {
                        buckets.push(serde_json::json!({"type": "bucket", "kind": "entities",
                            "parent": r.clone(), "label": r}));
                    }
                }
                return Json(serde_json::json!({"kind": "entities", "children": buckets}));
            }
            let mut children = vec![];
            if let Ok(mut st) = k.prepare(
                "SELECT name, count FROM entities WHERE name LIKE ?1 ORDER BY count DESC LIMIT 200") {
                for r in st.query_map([format!("{parent}%")], |r| Ok((r.get::<_,String>(0)?, r.get::<_,i64>(1)?))).unwrap().flatten() {
                    children.push(serde_json::json!({"type": "leaf", "kind": "entity", "id": r.0,
                        "label": r.0, "count": r.1,
                        "uri": format!("mem://entity/{}", mem_uri_encode(&r.0))}));
                }
            }
            Json(serde_json::json!({"kind": "entities", "parent": parent, "children": children}))
        }
        "crystals" | "skills" => {
            let table = if kind == "crystals" { "crystals" } else { "skills" };
            let mut children = vec![];
            if let Ok(mut st) = m.prepare(&format!(
                "SELECT id, title FROM {table} ORDER BY rowid DESC LIMIT 200")) {
                for r in st.query_map([], |r| Ok((r.get::<_,String>(0)?, r.get::<_,String>(1)?))).unwrap().filter_map(row_ok) {
                    children.push(serde_json::json!({"type": "leaf", "kind": kind, "id": r.0,
                        "label": r.1, "uri": format!("mem://{}/{}", kind, mem_uri_encode(&r.0))}));
                }
            }
            Json(serde_json::json!({"kind": kind, "children": children}))
        }
        _ => Json(serde_json::json!({"error": "未知知识树类型"})),
    }
}

pub(crate) async fn memory_detail_api(
    headers: axum::http::HeaderMap,
    uri: axum::http::Uri,
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let id = q.get("id").cloned().unwrap_or_default();
    let conn = mem_db();
    // （G-10，）：补 owner 字段——recent 列表有 owner（ 直读注入）
    // 详情反而无；owner 列 COALESCE 空串与 recent 列表 NULL 语义一致（不缺字段不落 null）
    // 兼容精简测试夹具：按 PRAGMA table_info(memories) 动态回落新增演化列，避免缺列退化成 404
    let mem_cols: std::collections::HashSet<String> = conn
        .prepare("PRAGMA table_info(memories)")
        .ok()
        .and_then(|mut st| {
            st.query_map([], |r| r.get::<_, String>(1))
                .ok()
                .map(|rows| rows.flatten().collect())
        })
        .unwrap_or_default();
    let sel_str = |col: &str| -> String {
        if mem_cols.contains(col) {
            format!("COALESCE({col},'')")
        } else {
            format!("'' AS {col}")
        }
    };
    let sel_latest = if mem_cols.contains("is_latest") {
        "CAST(COALESCE(is_latest,1) AS INTEGER)"
    } else {
        "1 AS is_latest"
    };
    let detail_sql = format!(
        "SELECT id,title,content,type,importance,labels,status,created_at,follow_up_at,\
                COALESCE(source_grounding,''),COALESCE(space_id,''),COALESCE(owner,''),\
                {},{},{sel_latest},{},{},{},{},{} \
         FROM memories WHERE id=?",
        sel_str("source_ref"),
        sel_str("supersedes"),
        sel_str("valid_from"),
        sel_str("valid_to"),
        sel_str("relation"),
        sel_str("scope"),
        sel_str("source_kind"),
    );
    let row = conn.query_row(
        &detail_sql, [&id],
        |r| Ok(serde_json::json!({
            "id": r.get::<_,String>(0)?, "title": r.get::<_,String>(1)?,
            "content": r.get::<_,String>(2)?, "type": r.get::<_,String>(3)?,
            "importance": r.get::<_,f64>(4)?, "labels": r.get::<_,String>(5)?,
            "status": r.get::<_,String>(6)?, "created_at": r.get::<_,String>(7)?,
            "follow_up_at": r.get::<_,String>(8)?, "source_grounding": r.get::<_,String>(9)?,
            "space_id": r.get::<_,String>(10)?, "owner": r.get::<_,String>(11)?,
            "source_ref": r.get::<_,String>(12)?, "supersedes": r.get::<_,String>(13)?,
            "is_latest": r.get::<_,i64>(14)?, "valid_from": r.get::<_,String>(15)?,
            "valid_to": r.get::<_,String>(16)?, "relation": r.get::<_,String>(17)?,
            "scope": r.get::<_,String>(18)?, "source_kind": r.get::<_,String>(19)?
        }))).ok();
    // 记忆不存在改 404 + error（对齐 object_resolve 契约；原 200 {} 伪成功，
    // 前端 api.ts 对 error 体本就抛错、tree.tsx 两处消费均 try/catch 容错）
    let Some(mut m) = row else {
        return (axum::http::StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": "memory not found", "id": id}))).into_response();
    };
    let sref_for_trust = m["source_ref"].as_str().unwrap_or("");
    m["source_trust"] = serde_json::json!(
        if crate::adjudicate::is_restricted_source(sref_for_trust) { "restricted" } else { "standard" }
    );
    if let Some(sk) = m["source_kind"].as_str().filter(|s| !s.is_empty()) {
        m["source_trust_rank"] = serde_json::json!(crate::memory::write::source_kind_trust_rank(sk));
    }
    // 身份 key 详情按授权空间收口（shared 全员可读， 口径）
    let scope = identity_principal_of(&headers, &uri);
    // 身份授权空间压入检索空间栈——下方 related 联想四源
    // （related_for_memory）读 SEARCH_SPACE_SCOPE 挂 spaces_pred 谓词（search_api 的
    // search_spaces_enter 先例同款）。原实现仅主文与 linked 逐行过滤，联想四源不认
    // 授权集 → strict 他空间记忆标题/id 经 links/EVOLVES 源外泄（黑盒观测表明）。
    // root/本机（scope=None）不压栈，联想保持原有行为（兼容锚）。handler 全程同步单线程，
    // 守卫存活至函数尾（Drop 清栈，防线程池污染——SearchSpaceGuard 语义）。
    let _related_scope = scope.as_ref()
        .map(|p| search_spaces_enter(Some(&p.spaces)));
    if let Some(p) = &scope {
        let sid = m["space_id"].as_str().unwrap_or("");
        if !p.spaces.iter().any(|s| s == sid) && space_sharing(&conn, sid) != "shared" {
            return (axum::http::StatusCode::FORBIDDEN,
                Json(serde_json::json!({"error": "该记忆不在你的可访问空间"}))).into_response();
        }
    }
    // 1 跳关联（links 表；身份时关联行按空间过滤——他空间记忆标题不逐条枚举）
    let mut linked = vec![];
    if let Ok(mut stmt) = conn.prepare(
        "SELECT l.dst,m.title,COALESCE(m.space_id,'') FROM links l JOIN memories m ON m.id=l.dst WHERE l.src=? \
         UNION SELECT l.src,m.title,COALESCE(m.space_id,'') FROM links l JOIN memories m ON m.id=l.src WHERE l.dst=?") {
        for r in stmt.query_map([&id, &id], |r| {
            Ok(serde_json::json!({"id": r.get::<_,String>(0)?, "title": r.get::<_,String>(1)?,
                "_sp": r.get::<_,String>(2)?}))
        }).unwrap().flatten() {
            let ok = scope.as_ref().map(|p| {
                let sp = r["_sp"].as_str().unwrap_or("");
                p.spaces.iter().any(|s| s == sp) || space_sharing(&conn, sp) == "shared"
            }).unwrap_or(true);
            if ok { linked.push(r); }
        }
    }
    for l in &mut linked { if let Some(o) = l.as_object_mut() { o.remove("_sp"); } }
    // 牵涉 flags
    let mut flags = vec![];
    if let Ok(mut stmt) = conn.prepare(
        "SELECT id,kind,reason,status FROM flags WHERE mem_ids LIKE ? AND status='open'") {
        let pat = format!("%{id}%");
        for r in stmt.query_map([&pat], |r| {
            Ok(serde_json::json!({"id": r.get::<_,String>(0)?, "kind": r.get::<_,String>(1)?,
                "reason": r.get::<_,String>(2)?, "status": r.get::<_,String>(3)?}))
        }).unwrap().flatten() { flags.push(r); }
    }
    // 联想四源（links/EVOLVES/结晶/共现实体），UI 详情卡直接渲染
    let kconn = match kconn_or_err() { Ok(c) => c,
        Err(e) => return (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": e}))).into_response() };
    let chain = build_memory_evolution_chain(&conn, &id, scope.as_ref());
    let related = related_for_memory(&conn, &kconn, &id);
    let (evidence, _) = resolve_memory_evidence(
        &kconn,
        &conn,
        m["source_ref"].as_str().unwrap_or(""),
        m["title"].as_str().unwrap_or(""),
        3,
        scope.as_ref(),
        true,
    );
    let revisions = crate::rules_api::list_memory_revisions(&conn, &id);
    // Keep GET read paths write-free by default; callers opt into drilldown logging via ?log=true/1.
    let do_log = q
        .get("log")
        .map(|s| s == "true" || s == "1")
        .unwrap_or(false);
    if do_log {
        let caller = crate::api_native::search_caller_of(
            scope.as_ref().map(|pr| pr.user.as_str()),
            &serde_json::Value::Null,
            headers.get("x-st-caller").and_then(|v| v.to_str().ok()),
        );
        crate::related::log_search_hits("detail", &id, &[id.clone()], &[], &caller);
    }
    (axum::http::StatusCode::OK,
        Json(serde_json::json!({
            "memory": m,
            "chain": chain,
            "revisions": revisions,
            "linked": linked,
            "flags": flags,
            "related": related,
            "evidence": evidence
        }))).into_response()
}

pub(crate) fn memory_visible_to_scope(
    conn: &Connection,
    space_id: &str,
    scope: Option<&crate::RemotePrincipal>,
) -> bool {
    let Some(p) = scope else { return true };
    p.spaces.iter().any(|s| s == space_id) || space_sharing(conn, space_id) == "shared"
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedSourceAnchor {
    pub(crate) rel_path: String,
    pub(crate) bare_file: String,
    pub(crate) msg_index: Option<i64>,
    pub(crate) chunk_index: Option<i64>,
    pub(crate) is_session_file: bool,
}

fn parse_anchor_fragment(frag: &str) -> (Option<i64>, Option<i64>) {
    let f = frag.trim();
    if let Some(n) = f.strip_prefix("message-") {
        return (n.parse::<i64>().ok().filter(|&v| v >= 0), None);
    }
    if let Some(n) = f.strip_prefix("chunk-") {
        return (None, n.parse::<i64>().ok().filter(|&v| v >= 0));
    }
    (None, None)
}

/// Phase ：解析 `source_ref` 的精确文件与消息/块锚点（保留子路径 `rel_path` 并提供 `bare_file` 兼容）。
pub(crate) fn parse_source_ref_anchor(source_ref: &str) -> Option<ParsedSourceAnchor> {
    let s = source_ref.trim();
    let raw = s
        .strip_prefix("corpus/inbox/")
        .or_else(|| s.strip_prefix("lib-distill:"))
        .or_else(|| s.strip_prefix("file:"))?;
    let (file_raw, frag) = raw.split_once('#').unwrap_or((raw, ""));
    let rel_path = file_raw.trim().trim_start_matches('/').to_string();
    let bare_file = rel_path.rsplit('/').next().unwrap_or("").trim().to_string();
    if rel_path.is_empty() || bare_file.is_empty() || bare_file == "?" {
        return None;
    }
    let (msg_index, chunk_index) = parse_anchor_fragment(frag);
    let is_session_file =
        (bare_file.contains("-session-") && bare_file.ends_with(".md")) || msg_index.is_some();
    Some(ParsedSourceAnchor { rel_path, bare_file, msg_index, chunk_index, is_session_file })
}

fn trim_evidence_text(s: &str, max_chars: usize) -> String {
    let trimmed = s.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_string();
    }
    let head: String = trimmed.chars().take(max_chars).collect();
    format!("{head}…")
}

fn title_match_terms(title: &str) -> Vec<String> {
    let mut terms = Vec::new();
    for raw in title.split(|c: char| c.is_whitespace() || c.is_ascii_punctuation()) {
        let tok = raw.trim().to_lowercase();
        if tok.chars().count() < 2 {
            continue;
        }
        if !terms.contains(&tok) {
            terms.push(tok.clone());
        }
        if tok.chars().any(|c| c > '\u{7f}') && tok.chars().count() > 3 {
            let chars: Vec<char> = tok.chars().collect();
            for w in chars.windows(2).take(6) {
                let g: String = w.iter().collect();
                if !terms.contains(&g) {
                    terms.push(g);
                }
            }
        }
        if terms.len() >= 16 {
            break;
        }
    }
    terms
}

fn score_text_by_keywords(text: &str, kws: &[String]) -> usize {
    if kws.is_empty() || text.trim().is_empty() {
        return 0;
    }
    let low = text.to_lowercase();
    kws.iter().filter(|k| low.contains(k.as_str())).count()
}

pub(crate) fn chunk_file_visible_to_scope(
    kconn: &Connection,
    mconn: &Connection,
    file: &str,
    scope: Option<&crate::RemotePrincipal>,
) -> bool {
    if scope.is_none() {
        return true;
    }
    if let Ok(mut st) = kconn.prepare("SELECT COALESCE(space,'default') FROM session_index_parts WHERE file=?1 LIMIT 1") {
        if let Ok(sp) = st.query_row([file], |r| r.get::<_, String>(0)) {
            if !memory_visible_to_scope(mconn, &sp, scope) {
                return false;
            }
        }
    }
    if let Ok(mut st) = kconn.prepare("SELECT DISTINCT COALESCE(space_id,'default') FROM chunks WHERE file=?1") {
        if let Ok(rows) = st.query_map([file], |r| r.get::<_, String>(0)) {
            let spaces: Vec<String> = rows.flatten().collect();
            if !spaces.is_empty() && spaces.iter().all(|sp| !memory_visible_to_scope(mconn, sp, scope)) {
                return false;
            }
        }
    }
    true
}

fn resolve_session_turn_evidence(
    kconn: &Connection,
    source_ref: &str,
    session_key: &str,
    part_num: i64,
    date: &str,
    file: &str,
    target_idx: i64,
) -> Option<serde_json::Value> {
    let mut st = kconn.prepare(
        "SELECT file_index, COALESCE(role,'assistant'), substr(COALESCE(text,''), 1, 1500)
         FROM session_messages
         WHERE file = ?1 AND file_index BETWEEN ?2 AND ?3
         ORDER BY file_index ASC",
    ).ok()?;
    let lo = (target_idx - 1).max(0);
    let hi = target_idx + 1;
    let rows: Vec<(i64, String, String)> = st
        .query_map(rusqlite::params![file, lo, hi], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
        })
        .ok()?
        .flatten()
        .collect();
    let target = rows.iter().find(|(idx, _, _)| *idx == target_idx)?;
    let context: Vec<serde_json::Value> = rows
        .iter()
        .filter(|(idx, _, _)| *idx != target_idx)
        .map(|(idx, role, txt)| {
            serde_json::json!({
                "file_index": idx,
                "role": role,
                "position": if *idx < target_idx { "prev" } else { "next" },
                "snippet": trim_evidence_text(txt, 220),
            })
        })
        .collect();
    let uri = format!("mem://thread/{}/message/{}", mem_uri_encode(file), target.0);
    Some(serde_json::json!({
        "match_kind": "exact_source",
        "source_ref": source_ref,
        "uri": uri,
        "session_key": session_key,
        "file": file,
        "part_num": part_num,
        "file_index": target.0,
        "role": target.1,
        "date": date,
        "snippet": trim_evidence_text(&target.2, 400),
        "context": context,
    }))
}

/// Phase ：根据 `source_ref` 精确下钻原始会话/文档片段；无锚或不可达时按 `allow_title_fallback` 回退到标题 LIKE 检索。
/// 返回 `(evidence, scope_denied)`：当精确来源确认属于无权空间时 `scope_denied = true`，调用方禁止再走全库 LIKE 回退。
pub(crate) fn resolve_memory_evidence(
    kconn: &Connection,
    mconn: &Connection,
    source_ref: &str,
    title: &str,
    limit: usize,
    scope: Option<&crate::RemotePrincipal>,
    allow_title_fallback: bool,
) -> (Vec<serde_json::Value>, bool) {
    let lim = limit.clamp(1, 5);
    let kws = title_match_terms(title);
    let mut out: Vec<serde_json::Value> = Vec::new();
    let mut matched_session_key: Option<String> = None;

    if let Some(anchor) = parse_source_ref_anchor(source_ref) {
        let canonical_uri = source_ref_link(source_ref)
            .map(|(u, _, _)| u)
            .unwrap_or_else(|| {
                if anchor.is_session_file {
                    format!("mem://thread/{}", mem_uri_encode(&anchor.bare_file))
                } else {
                    format!("mem://source/{}", mem_uri_encode(&anchor.rel_path))
                }
            });

        // 1A) 会话文件精确下钻（session_index_parts + session_messages + ±1 上下文窗口）
        let part_meta = kconn
            .prepare(
                "SELECT file, session_key, part_num, COALESCE(space,'default'), COALESCE(date,'')
                 FROM session_index_parts WHERE file = ?1 OR file = ?2
                 ORDER BY CASE WHEN file = ?1 THEN 0 ELSE 1 END LIMIT 1",
            )
            .ok()
            .and_then(|mut st| {
                st.query_row(rusqlite::params![&anchor.rel_path, &anchor.bare_file], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                    ))
                })
                .ok()
            });

        if let Some((matched_file, session_key, part_num, space, date)) = part_meta {
            if !memory_visible_to_scope(mconn, &space, scope) {
                return (vec![], true);
            }
            matched_session_key = Some(session_key.clone());
            if let Some(msg_idx) = anchor.msg_index {
                if let Some(ev) = resolve_session_turn_evidence(
                    kconn,
                    source_ref,
                    &session_key,
                    part_num,
                    &date,
                    &matched_file,
                    msg_idx,
                ) {
                    out.push(ev);
                    return (out, false);
                }
            } else if anchor.is_session_file {
                if let Ok(mut st) = kconn.prepare(
                    "SELECT file_index, substr(COALESCE(text,''), 1, 1500) FROM session_messages
                     WHERE file = ?1 ORDER BY file_index ASC LIMIT 160",
                ) {
                    let candidates: Vec<(i64, String)> = st
                        .query_map([&matched_file], |r| {
                            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
                        })
                        .ok()
                        .into_iter()
                        .flatten()
                        .flatten()
                        .collect();
                    let best = candidates
                        .iter()
                        .filter(|(_, txt)| !txt.trim().is_empty())
                        .max_by_key(|(idx, txt)| {
                            (
                                score_text_by_keywords(txt, &kws),
                                usize::from(txt.chars().count() >= 8),
                                std::cmp::Reverse(*idx),
                            )
                        });
                    if let Some((best_idx, _)) = best {
                        if let Some(ev) = resolve_session_turn_evidence(
                            kconn,
                            source_ref,
                            &session_key,
                            part_num,
                            &date,
                            &matched_file,
                            *best_idx,
                        ) {
                            out.push(ev);
                            return (out, false);
                        }
                    }
                }
            }
        }

        // 1B) 精确文件 / #chunk-<id> 下钻（保留相对子路径并兼容裸文件名，限定 chunks.file 不扫全库）
        if let Some(cid) = anchor.chunk_index {
            if let Ok(mut st) = kconn.prepare(
                "SELECT file, COALESCE(section,''), substr(COALESCE(text,''), 1, 1500), COALESCE(type,''),
                        COALESCE(date,''), COALESCE(space_id,'default')
                 FROM chunks WHERE (file = ?1 OR file = ?2) AND id = ?3
                 ORDER BY CASE WHEN file = ?1 THEN 0 ELSE 1 END LIMIT 1",
            ) {
                if let Ok((f, sec, txt, ctype, date, sp)) =
                    st.query_row(rusqlite::params![&anchor.rel_path, &anchor.bare_file, cid], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, String>(3)?,
                            r.get::<_, String>(4)?,
                            r.get::<_, String>(5)?,
                        ))
                    })
                {
                    if !memory_visible_to_scope(mconn, &sp, scope) {
                        return (vec![], true);
                    }
                    let uri = if cid > 0 {
                        format!("mem://source/{}#c{cid}", mem_uri_encode(&f))
                    } else {
                        canonical_uri.clone()
                    };
                    let mut item = serde_json::json!({
                        "match_kind": "exact_source",
                        "source_ref": source_ref,
                        "uri": uri,
                        "file": f,
                        "section": sec,
                        "type": ctype,
                        "date": date,
                        "snippet": trim_evidence_text(&txt, 400),
                    });
                    if let Some(sk) = &matched_session_key {
                        item["session_key"] = serde_json::json!(sk);
                    }
                    out.push(item);
                    return (out, false);
                }
            }
        }

        if let Ok(mut st) = kconn.prepare(
            "SELECT id, file, COALESCE(section,''), substr(COALESCE(text,''), 1, 1500), COALESCE(type,''),
                    COALESCE(date,''), COALESCE(space_id,'default')
             FROM chunks WHERE file = ?1 OR file = ?2
             ORDER BY CASE WHEN file = ?1 THEN 0 ELSE 1 END, date DESC, id ASC LIMIT 80",
        ) {
            let mut seen_any = false;
            let mut visible: Vec<(usize, String, i64, String, String, String, String)> = Vec::new();
            if let Ok(rows) = st.query_map(rusqlite::params![&anchor.rel_path, &anchor.bare_file], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, String>(6)?,
                ))
            }) {
                for (cid, f, sec, txt, ctype, date, sp) in rows.flatten() {
                    seen_any = true;
                    if !memory_visible_to_scope(mconn, &sp, scope) {
                        continue;
                    }
                    let sc = score_text_by_keywords(&txt, &kws);
                    visible.push((sc, date, cid, f, sec, txt, ctype));
                }
            }
            if seen_any && visible.is_empty() {
                return (vec![], true);
            }
            visible.sort_by(|a, b| {
                b.0.cmp(&a.0)
                    .then_with(|| b.1.cmp(&a.1))
                    .then_with(|| a.2.cmp(&b.2))
            });
            for (_, date, cid, f, sec, txt, ctype) in visible.into_iter().take(lim) {
                let uri = if cid > 0 {
                    format!("mem://source/{}#c{cid}", mem_uri_encode(&f))
                } else {
                    canonical_uri.clone()
                };
                let mut item = serde_json::json!({
                    "match_kind": "exact_source",
                    "source_ref": source_ref,
                    "uri": uri,
                    "file": f,
                    "section": sec,
                    "type": ctype,
                    "date": date,
                    "snippet": trim_evidence_text(&txt, 400),
                });
                if let Some(sk) = &matched_session_key {
                    item["session_key"] = serde_json::json!(sk);
                }
                out.push(item);
            }
            if !out.is_empty() {
                return (out, false);
            }
        }
    }

    // 2) 回退路径：title LIKE（仅允许时执行；精确来源已拒绝空间则跳过）
    if allow_title_fallback {
        let sub: String = title.chars().take(20).collect();
        if !sub.is_empty() {
            if let Ok(mut st) = kconn.prepare(
                "SELECT id, file, COALESCE(section,''), substr(COALESCE(text,''), 1, 1500),
                        COALESCE(type,''), COALESCE(date,''), COALESCE(space_id,'default')
                 FROM chunks WHERE text LIKE ?1 AND file != '?' ORDER BY date DESC LIMIT 20",
            ) {
                let pat = format!("%{sub}%");
                if let Ok(rows) = st.query_map([&pat], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, String>(5)?,
                        r.get::<_, String>(6)?,
                    ))
                }) {
                    for (cid, f, sec, txt, ctype, date, sp) in rows.flatten() {
                        if !memory_visible_to_scope(mconn, &sp, scope) {
                            continue;
                        }
                        let uri = if cid > 0 {
                            format!("mem://source/{}#c{cid}", mem_uri_encode(&f))
                        } else {
                            format!("mem://source/{}", mem_uri_encode(&f))
                        };
                        out.push(serde_json::json!({
                            "match_kind": "title_fallback",
                            "source_ref": source_ref,
                            "uri": uri,
                            "file": f,
                            "section": sec,
                            "type": ctype,
                            "date": date,
                            "snippet": trim_evidence_text(&txt, 240),
                        }));
                        if out.len() >= lim {
                            break;
                        }
                    }
                }
            }
        }
    }
    (out, false)
}

fn normalize_supersedes_edge(
    id: &str,
    id_status: &str,
    sup: &str,
    sup_status: &str,
) -> (String, String) {
    // 兼容历史遗留反向指针（少数旧数据 active -> superseded）；其余统一 old(id) -> new(supersedes)
    if id_status == "active" && sup_status == "superseded" {
        (sup.to_string(), id.to_string())
    } else {
        (id.to_string(), sup.to_string())
    }
}

/// 沿 `memories.supersedes` 双向追溯单条记忆的完整演化链（按旧→新排序，带环检测与空间过滤）。
pub(crate) fn build_memory_evolution_chain(
    conn: &Connection,
    start_id: &str,
    scope: Option<&crate::RemotePrincipal>,
) -> Vec<serde_json::Value> {
    use std::collections::{HashMap, HashSet, VecDeque};
    const MAX_CHAIN_NODES: usize = 32;

    #[derive(Clone)]
    struct ChainRow {
        id: String,
        title: String,
        status: String,
        mtype: String,
        created_at: String,
        is_latest: i64,
        supersedes: String,
        space_id: String,
    }

    let fetch_row = |mid: &str| -> Option<ChainRow> {
        conn.query_row(
            "SELECT id, COALESCE(title,''), COALESCE(status,'active'), COALESCE(type,'fact'),
                    COALESCE(created_at,''), CAST(COALESCE(is_latest,1) AS INTEGER),
                    COALESCE(supersedes,''), COALESCE(space_id,'default')
             FROM memories WHERE id = ?1",
            [mid],
            |r| {
                Ok(ChainRow {
                    id: r.get(0)?,
                    title: r.get(1)?,
                    status: r.get(2)?,
                    mtype: r.get(3)?,
                    created_at: r.get(4)?,
                    is_latest: r.get(5)?,
                    supersedes: r.get(6)?,
                    space_id: r.get(7)?,
                })
            },
        )
        .ok()
    };

    let Some(root) = fetch_row(start_id) else {
        return vec![];
    };
    if !memory_visible_to_scope(conn, &root.space_id, scope) {
        return vec![];
    }

    let mut nodes: HashMap<String, ChainRow> = HashMap::new();
    let mut visited: HashSet<String> = HashSet::new();
    let mut queue: VecDeque<String> = VecDeque::new();
    visited.insert(root.id.clone());
    nodes.insert(root.id.clone(), root.clone());
    queue.push_back(root.id.clone());

    while let Some(cur_id) = queue.pop_front() {
        if nodes.len() >= MAX_CHAIN_NODES {
            break;
        }
        let mut neighbors: Vec<String> = vec![];
        if let Some(cur) = nodes.get(&cur_id) {
            if !cur.supersedes.is_empty() && cur.supersedes != cur_id {
                neighbors.push(cur.supersedes.clone());
            }
        }
        if let Ok(mut st) = conn.prepare("SELECT id FROM memories WHERE supersedes = ?1 LIMIT 16") {
            if let Ok(rows) = st.query_map([&cur_id], |r| r.get::<_, String>(0)) {
                for nid in rows.flatten() {
                    if !nid.is_empty() && nid != cur_id {
                        neighbors.push(nid);
                    }
                }
            }
        }
        for nid in neighbors {
            if nodes.len() >= MAX_CHAIN_NODES {
                break;
            }
            if !visited.insert(nid.clone()) {
                continue;
            }
            if let Some(nrow) = fetch_row(&nid) {
                if memory_visible_to_scope(conn, &nrow.space_id, scope) {
                    nodes.insert(nid.clone(), nrow);
                    queue.push_back(nid);
                }
            }
        }
    }

    if nodes.len() <= 1 {
        return vec![];
    }

    // 拓扑序排列（旧 → 新，环内退化按 created_at ASC, id ASC）
    let mut adj: HashMap<String, Vec<String>> = HashMap::new();
    let mut indeg: HashMap<String, usize> = nodes.keys().map(|k| (k.clone(), 0)).collect();
    for r in nodes.values() {
        if r.supersedes.is_empty() || r.supersedes == r.id {
            continue;
        }
        if let Some(target) = nodes.get(&r.supersedes) {
            let (src, dst) = normalize_supersedes_edge(&r.id, &r.status, &target.id, &target.status);
            let list = adj.entry(src).or_default();
            if !list.contains(&dst) {
                list.push(dst.clone());
                *indeg.entry(dst).or_insert(0) += 1;
            }
        }
    }

    let mut ready: Vec<String> = indeg
        .iter()
        .filter(|(_, &d)| d == 0)
        .map(|(k, _)| k.clone())
        .collect();
    let sort_keys = |list: &mut Vec<String>| {
        list.sort_by(|a, b| {
            let ra = &nodes[a];
            let rb = &nodes[b];
            ra.created_at.cmp(&rb.created_at).then_with(|| ra.id.cmp(&rb.id))
        });
    };
    sort_keys(&mut ready);

    let mut ordered: Vec<String> = Vec::with_capacity(nodes.len());
    let mut placed: HashSet<String> = HashSet::new();
    while !ready.is_empty() {
        let u = ready.remove(0);
        if !placed.insert(u.clone()) {
            continue;
        }
        ordered.push(u.clone());
        if let Some(nexts) = adj.get(&u) {
            for v in nexts {
                if let Some(d) = indeg.get_mut(v) {
                    *d = d.saturating_sub(1);
                    if *d == 0 {
                        ready.push(v.clone());
                    }
                }
            }
            sort_keys(&mut ready);
        }
    }
    if ordered.len() < nodes.len() {
        let mut rest: Vec<String> = nodes
            .keys()
            .filter(|k| !placed.contains(*k))
            .cloned()
            .collect();
        sort_keys(&mut rest);
        ordered.extend(rest);
    }

    ordered
        .into_iter()
        .enumerate()
        .map(|(idx, id)| {
            let r = &nodes[&id];
            serde_json::json!({
                "id": r.id,
                "title": r.title,
                "status": r.status,
                "type": r.mtype,
                "created_at": r.created_at,
                "is_latest": r.is_latest,
                "is_current": r.id == start_id,
                "step": idx + 1,
            })
        })
        .collect()
}

/// V2 血缘簇检索核心：从真实 `supersedes` 与语义 `links` 边反查节点，按连通分量聚簇返回（非随机截断前 50 节点）。
pub(crate) fn query_lineage_v2_on(
    conn: &Connection,
    scope: Option<&crate::RemotePrincipal>,
    mode: &str,
    q: &str,
    focus: &str,
    limit: usize,
    max_nodes: usize,
) -> serde_json::Value {
    use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

    let mode = match mode.trim() {
        "evolves" | "semantic" | "crystal" => mode.trim(),
        _ => "all",
    };
    let q_lc = q.trim().to_lowercase();
    let focus = focus.trim();
    let limit = limit.clamp(1, 120);
    let max_nodes = max_nodes.clamp(5, 80);

    #[derive(Clone)]
    struct NodeInfo {
        id: String,
        label: String,
        title: String,
        snippet: String,
        mtype: String,
        status: String,
        importance: f64,
        created_at: String,
        is_latest: i64,
        space_id: String,
        labels: String,
        kind: &'static str,
    }

    #[derive(Clone)]
    struct RawEdge {
        source: String,
        target: String,
        rel: String,
        raw_evolves: bool,
    }

    let mut raw_edges: Vec<RawEdge> = vec![];
    if matches!(mode, "all" | "evolves") {
        if let Ok(mut st) = conn.prepare(
            "SELECT id, supersedes FROM memories WHERE COALESCE(supersedes,'') != ''",
        ) {
            if let Ok(rows) = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))) {
                for (id, sup) in rows.flatten() {
                    if !id.is_empty() && !sup.is_empty() && id != sup {
                        raw_edges.push(RawEdge {
                            source: id,
                            target: sup,
                            rel: "evolves".to_string(),
                            raw_evolves: true,
                        });
                    }
                }
            }
        }
    }

    if matches!(mode, "all" | "semantic") {
        if let Ok(mut st) = conn.prepare(
            "SELECT src, dst, relation FROM links
             WHERE relation IN ('enriches','challenges','confirms','supports','depends_on','same_topic','generalizes','example_of','synthesized_from')
               AND COALESCE(status,'active') = 'active'",
        ) {
            if let Ok(rows) = st.query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
            }) {
                for (src, dst, rel) in rows.flatten() {
                    if !src.is_empty() && !dst.is_empty() && src != dst {
                        raw_edges.push(RawEdge {
                            source: src,
                            target: dst,
                            rel,
                            raw_evolves: false,
                        });
                    }
                }
            }
        }
    }

    let mut crystal_ids: Vec<String> = vec![];
    if mode == "crystal" {
        if let Ok(mut st) = conn.prepare(
            "SELECT id FROM crystals WHERE COALESCE(archived,0) = 0 ORDER BY score DESC, updated_at DESC LIMIT 30",
        ) {
            if let Ok(rows) = st.query_map([], |r| r.get::<_, String>(0)) {
                crystal_ids = rows.flatten().collect();
            }
        }
        for cid in &crystal_ids {
            if let Ok(mut st) = conn.prepare(
                "SELECT src, dst FROM links WHERE relation='crystallized_from' AND (src = ?1 OR dst = ?1) LIMIT 24",
            ) {
                if let Ok(rows) = st.query_map([cid], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))) {
                    for (src, dst) in rows.flatten() {
                        if src == dst { continue; }
                        // 统一方向为：来源记忆 → 结晶
                        let (m_id, c_id) = if &src == cid { (dst, src) } else { (src, dst) };
                        raw_edges.push(RawEdge {
                            source: m_id,
                            target: c_id,
                            rel: "crystal".to_string(),
                            raw_evolves: false,
                        });
                    }
                }
            }
        }
    }

    // 收集所有涉及节点并批量查库（过滤不存在与越权空间的节点）
    let mut ref_ids: HashSet<String> = HashSet::new();
    for e in &raw_edges {
        ref_ids.insert(e.source.clone());
        ref_ids.insert(e.target.clone());
    }
    if !focus.is_empty() {
        ref_ids.insert(focus.to_string());
    }

    let mut node_map: HashMap<String, NodeInfo> = HashMap::new();
    let ref_vec: Vec<String> = ref_ids.into_iter().collect();
    for chunk in ref_vec.chunks(400) {
        let placeholders = vec!["?"; chunk.len()].join(",");
        let sql = format!(
            "SELECT id, COALESCE(title,''), COALESCE(content,''), COALESCE(type,'fact'),
                    COALESCE(status,'active'), COALESCE(importance,0.5), COALESCE(created_at,''),
                    CAST(COALESCE(is_latest,1) AS INTEGER), COALESCE(space_id,'default'), COALESCE(labels,'')
             FROM memories WHERE id IN ({placeholders})"
        );
        if let Ok(mut st) = conn.prepare(&sql) {
            let params_vec: Vec<&dyn rusqlite::ToSql> =
                chunk.iter().map(|s| s as &dyn rusqlite::ToSql).collect();
            if let Ok(rows) = st.query_map(&*params_vec, |r| {
                let id: String = r.get(0)?;
                let title: String = r.get(1)?;
                let content: String = r.get(2)?;
                let mtype: String = r.get(3)?;
                let status: String = r.get(4)?;
                let importance: f64 = r.get(5)?;
                let created_at: String = r.get(6)?;
                let is_latest: i64 = r.get(7)?;
                let space_id: String = r.get(8)?;
                let labels: String = r.get(9)?;
                Ok((id, title, content, mtype, status, importance, created_at, is_latest, space_id, labels))
            }) {
                for (id, title, content, mtype, status, importance, created_at, is_latest, space_id, labels) in rows.flatten() {
                    if !memory_visible_to_scope(conn, &space_id, scope) {
                        continue;
                    }
                    let clean_title = if title.trim().is_empty() { id.clone() } else { title.trim().to_string() };
                    let label: String = clean_title.chars().take(28).collect();
                    let snippet: String = content
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ")
                        .chars()
                        .take(160)
                        .collect();
                    node_map.insert(
                        id.clone(),
                        NodeInfo {
                            id,
                            label,
                            title: clean_title,
                            snippet,
                            mtype,
                            status,
                            importance,
                            created_at,
                            is_latest,
                            space_id,
                            labels,
                            kind: "memory",
                        },
                    );
                }
            }
        }
    }

    if mode == "crystal" && !crystal_ids.is_empty() {
        let placeholders = vec!["?"; crystal_ids.len()].join(",");
        let sql = format!(
            "SELECT id, COALESCE(title,''), COALESCE(content,''), COALESCE(score,0.8), COALESCE(updated_at,'')
             FROM crystals WHERE id IN ({placeholders})"
        );
        if let Ok(mut st) = conn.prepare(&sql) {
            let params_vec: Vec<&dyn rusqlite::ToSql> =
                crystal_ids.iter().map(|s| s as &dyn rusqlite::ToSql).collect();
            if let Ok(rows) = st.query_map(&*params_vec, |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, f64>(3)?,
                    r.get::<_, String>(4)?,
                ))
            }) {
                for (id, title, content, score, updated_at) in rows.flatten() {
                    let clean_title = if title.trim().is_empty() { id.clone() } else { title.trim().to_string() };
                    let label: String = clean_title.chars().take(28).collect();
                    let snippet: String = content
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ")
                        .chars()
                        .take(160)
                        .collect();
                    node_map.insert(
                        id.clone(),
                        NodeInfo {
                            id,
                            label,
                            title: clean_title,
                            snippet,
                            mtype: "crystal".to_string(),
                            status: "active".to_string(),
                            importance: score,
                            created_at: updated_at,
                            is_latest: 1,
                            space_id: "default".to_string(),
                            labels: String::new(),
                            kind: "crystal",
                        },
                    );
                }
            }
        }
    }

    // 边归一化 + 去重（双端点均可见）
    let mut valid_edges: Vec<(String, String, String)> = vec![];
    let mut seen_edges: HashSet<(String, String, String)> = HashSet::new();
    for e in raw_edges {
        let (Some(ns), Some(nt)) = (node_map.get(&e.source), node_map.get(&e.target)) else {
            continue;
        };
        let (src, dst) = if e.raw_evolves {
            normalize_supersedes_edge(&ns.id, &ns.status, &nt.id, &nt.status)
        } else {
            (e.source, e.target)
        };
        if src != dst && seen_edges.insert((src.clone(), dst.clone(), e.rel.clone())) {
            valid_edges.push((src, dst, e.rel));
        }
    }

    // 按无向邻接聚合成连通分量（血缘簇）
    let mut adj: HashMap<String, Vec<String>> = HashMap::new();
    let mut active_ids: HashSet<String> = HashSet::new();
    for (s, t, _) in &valid_edges {
        active_ids.insert(s.clone());
        active_ids.insert(t.clone());
        adj.entry(s.clone()).or_default().push(t.clone());
        adj.entry(t.clone()).or_default().push(s.clone());
    }

    let mut comp_of: HashMap<String, usize> = HashMap::new();
    let mut comp_nodes: Vec<Vec<String>> = vec![];
    let mut sorted_ids: Vec<String> = active_ids.into_iter().collect();
    sorted_ids.sort();
    for start in sorted_ids {
        if comp_of.contains_key(&start) {
            continue;
        }
        let cid = comp_nodes.len();
        let mut qd = VecDeque::new();
        let mut group = vec![];
        comp_of.insert(start.clone(), cid);
        qd.push_back(start);
        while let Some(u) = qd.pop_front() {
            group.push(u.clone());
            if let Some(nbs) = adj.get(&u) {
                for v in nbs {
                    if !comp_of.contains_key(v) {
                        comp_of.insert(v.clone(), cid);
                        qd.push_back(v.clone());
                    }
                }
            }
        }
        comp_nodes.push(group);
    }

    let mut comp_edges: Vec<Vec<(String, String, String)>> = vec![vec![]; comp_nodes.len()];
    for e in valid_edges {
        if let Some(&cid) = comp_of.get(&e.0) {
            comp_edges[cid].push(e);
        }
    }

    struct BuiltCluster {
        id: String,
        title: String,
        kind: String,
        latest_at: String,
        has_focus: bool,
        has_evolves: bool,
        total_nodes: usize,
        total_edges: usize,
        truncated: bool,
        rel_counts: BTreeMap<String, usize>,
        nodes: Vec<serde_json::Value>,
        edges: Vec<serde_json::Value>,
    }

    let mut clusters: Vec<BuiltCluster> = vec![];
    let mut global_rel_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut total_valid_nodes = 0usize;
    let mut total_valid_edges = 0usize;

    for (cid, mut nids) in comp_nodes.into_iter().enumerate() {
        let edges = &comp_edges[cid];
        if nids.is_empty() || edges.is_empty() {
            continue;
        }
        if !q_lc.is_empty() {
            let hit = nids.iter().any(|nid| {
                let n = &node_map[nid];
                n.id.to_lowercase().contains(&q_lc)
                    || n.title.to_lowercase().contains(&q_lc)
                    || n.labels.to_lowercase().contains(&q_lc)
            });
            if !hit {
                continue;
            }
        }

        total_valid_nodes += nids.len();
        total_valid_edges += edges.len();

        let mut rel_counts: BTreeMap<String, usize> = BTreeMap::new();
        for (_, _, r) in edges {
            *rel_counts.entry(r.clone()).or_insert(0) += 1;
            *global_rel_counts.entry(r.clone()).or_insert(0) += 1;
        }

        let has_focus = !focus.is_empty() && nids.iter().any(|id| id == focus);
        let has_evolves = rel_counts.get("evolves").copied().unwrap_or(0) > 0;
        let has_crystal = rel_counts.get("crystal").copied().unwrap_or(0) > 0;
        let kind = if has_crystal {
            "crystal"
        } else if has_evolves && rel_counts.len() == 1 {
            "evolves"
        } else if !has_evolves {
            "semantic"
        } else {
            "mixed"
        }
        .to_string();

        // 代表节点（优先结晶节点 / 最新 active 节点 / 高重要度节点）
        nids.sort_by(|a, b| {
            let na = &node_map[a];
            let nb = &node_map[b];
            (nb.kind == "crystal")
                .cmp(&(na.kind == "crystal"))
                .then_with(|| (nb.status == "active").cmp(&(na.status == "active")))
                .then_with(|| nb.created_at.cmp(&na.created_at))
                .then_with(|| nb.importance.partial_cmp(&na.importance).unwrap_or(std::cmp::Ordering::Equal))
                .then_with(|| na.id.cmp(&nb.id))
        });

        let head_id = if has_focus {
            focus.to_string()
        } else {
            nids[0].clone()
        };
        let rep = &node_map[&nids[0]];
        let latest_at = nids
            .iter()
            .map(|id| node_map[id].created_at.as_str())
            .max()
            .unwrap_or("")
            .to_string();

        // 超大连通簇按以 focus/代表节点 为根的 BFS 截取连通核（保持有边，不砍成孤岛）
        let total_nodes = nids.len();
        let total_edges = edges.len();
        let (kept_ids, truncated) = if total_nodes > max_nodes {
            let mut kept: Vec<String> = vec![];
            let mut seen: HashSet<String> = HashSet::new();
            let mut qd = VecDeque::new();
            seen.insert(head_id.clone());
            qd.push_back(head_id.clone());
            while let Some(u) = qd.pop_front() {
                kept.push(u.clone());
                if kept.len() >= max_nodes {
                    break;
                }
                if let Some(nbs) = adj.get(&u) {
                    let mut sorted_nbs = nbs.clone();
                    sorted_nbs.sort_by(|a, b| node_map[b].created_at.cmp(&node_map[a].created_at));
                    for v in sorted_nbs {
                        if seen.insert(v.clone()) {
                            qd.push_back(v);
                        }
                    }
                }
            }
            (kept, true)
        } else {
            (nids, false)
        };

        let kept_set: HashSet<&str> = kept_ids.iter().map(String::as_str).collect();
        let mut nodes_json: Vec<serde_json::Value> = kept_ids
            .iter()
            .map(|id| {
                let n = &node_map[id];
                serde_json::json!({
                    "id": n.id,
                    "label": n.label,
                    "title": n.title,
                    "snippet": n.snippet,
                    "type": n.mtype,
                    "status": n.status,
                    "imp": n.importance,
                    "created_at": n.created_at,
                    "is_latest": n.is_latest,
                    "space_id": n.space_id,
                    "kind": n.kind,
                })
            })
            .collect();
        nodes_json.sort_by(|a, b| {
            a["created_at"]
                .as_str()
                .cmp(&b["created_at"].as_str())
                .then_with(|| a["id"].as_str().cmp(&b["id"].as_str()))
        });

        let edges_json: Vec<serde_json::Value> = edges
            .iter()
            .filter(|(s, t, _)| kept_set.contains(s.as_str()) && kept_set.contains(t.as_str()))
            .map(|(s, t, r)| serde_json::json!({"source": s, "target": t, "rel": r}))
            .collect();

        clusters.push(BuiltCluster {
            id: rep.id.clone(),
            title: rep.title.clone(),
            kind,
            latest_at,
            has_focus,
            has_evolves,
            total_nodes,
            total_edges,
            truncated,
            rel_counts,
            nodes: nodes_json,
            edges: edges_json,
        });
    }

    clusters.sort_by(|a, b| {
        b.has_focus
            .cmp(&a.has_focus)
            .then_with(|| b.has_evolves.cmp(&a.has_evolves))
            .then_with(|| b.total_edges.min(12).cmp(&a.total_edges.min(12)))
            .then_with(|| b.latest_at.cmp(&a.latest_at))
            .then_with(|| a.id.cmp(&b.id))
    });

    let total_clusters = clusters.len();
    clusters.truncate(limit);
    let returned_clusters = clusters.len();

    let clusters_json: Vec<serde_json::Value> = clusters
        .into_iter()
        .map(|c| {
            serde_json::json!({
                "id": c.id,
                "title": c.title,
                "kind": c.kind,
                "latest_at": c.latest_at,
                "has_focus": c.has_focus,
                "total_nodes": c.total_nodes,
                "total_edges": c.total_edges,
                "truncated": c.truncated,
                "rel_counts": c.rel_counts,
                "nodes": c.nodes,
                "edges": c.edges,
            })
        })
        .collect();

    serde_json::json!({
        "ok": true,
        "mode": mode,
        "summary": {
            "total_clusters": total_clusters,
            "returned_clusters": returned_clusters,
            "total_nodes": total_valid_nodes,
            "total_edges": total_valid_edges,
            "rel_counts": global_rel_counts,
        },
        "clusters": clusters_json,
    })
}

/// `GET /api/v2/lineage` — 分簇记忆血缘图谱（以真实演进/语义边反查节点、支持搜索与焦点的多空间隔离接口）。
pub(crate) async fn lineage_v2_api(
    headers: axum::http::HeaderMap,
    uri: axum::http::Uri,
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Json<serde_json::Value> {
    let scope = identity_principal_of(&headers, &uri);
    let mode = q.get("mode").map(String::as_str).unwrap_or("all");
    let query = q.get("q").map(String::as_str).unwrap_or("");
    let focus = q.get("focus").map(String::as_str).unwrap_or("");
    let limit = q.get("limit").and_then(|v| v.parse::<usize>().ok()).unwrap_or(40);
    let max_nodes = q.get("max_nodes").and_then(|v| v.parse::<usize>().ok()).unwrap_or(36);
    let conn = mem_db();
    Json(query_lineage_v2_on(&conn, scope.as_ref(), mode, query, focus, limit, max_nodes))
}

pub(crate) async fn memory_graph_api() -> Json<serde_json::Value> {
    let conn = mem_db();
    let mut nodes = vec![];
    // importance DESC, rowid DESC（memories_list 先例同款）——
    // 原无 ORDER BY（rowid 序=最旧 50 条先进图），「取哪些记忆进图」缺语义依据
    // 。重要记忆优先入图，同分以新优先，序确定。
    // evolve_chain（MCP 工具与 CLI evolve chain）同取数面（GET /api/memory_graph），
    // 演化链连通分量的节点池自动同口径。
    if let Ok(mut stmt) = conn.prepare(
        "SELECT id,title,type,cognitive_type,status,importance FROM memories \
         ORDER BY importance DESC, rowid DESC LIMIT 50") {
        for r in stmt.query_map([], |r| {
            let label: String = r.get::<_, String>(1)?.chars().take(20).collect();
            Ok(serde_json::json!({"id": r.get::<_,String>(0)?, "label": label,
                "type": r.get::<_,String>(2)?, "ctype": r.get::<_,Option<String>>(3)?
                    .unwrap_or_else(|| "semantic".into()),
                "status": r.get::<_,String>(4)?, "imp": r.get::<_,f64>(5)?, "kind": "memory"}))
        }).unwrap().flatten() { nodes.push(r); }
    }
    if let Ok(mut stmt) = conn.prepare("SELECT id,title,score FROM crystals WHERE COALESCE(archived,0)=0 LIMIT 10") {
        for r in stmt.query_map([], |r| {
            let label: String = r.get::<_, String>(1)?.chars().take(20).collect();
            Ok(serde_json::json!({"id": r.get::<_,String>(0)?, "label": label,
                "type": "crystal", "ctype": "semantic", "status": "active",
                "imp": r.get::<_,f64>(2)?, "kind": "crystal"}))
        }).unwrap().flatten() { nodes.push(r); }
    }
    let mut edges = vec![];
    // 方向对账（箭头 = source→target 主体→客体）：
    // evolves: 新记忆 supersedes 旧记忆（新→旧）；crystal: 结晶 crystallized_from 来源记忆（结晶→来源）；
    // enriches/challenges: 补充者/挑战者 → 被补充/被挑战（主体→客体）。前端图例与方向说明以此为准。
    for (sql, rel) in [
        ("SELECT id,supersedes FROM memories WHERE supersedes IS NOT NULL AND supersedes!=''", "evolves"),
        ("SELECT src,dst FROM links WHERE relation='crystallized_from'", "crystal"),
    ] {
        if let Ok(mut stmt) = conn.prepare(sql) {
            for r in stmt.query_map([], |row| {
                Ok((row.get::<_,String>(0)?, row.get::<_,String>(1)?))
            }).unwrap().flatten() {
                edges.push(serde_json::json!({"source": r.0, "target": r.1, "rel": rel}));
            }
        }
    }
    // enriches/challenges 带关系名
    if let Ok(mut stmt) = conn.prepare(
        "SELECT src,dst,relation FROM links WHERE relation IN ('enriches','challenges')") {
        for r in stmt.query_map([], |row| {
            Ok((row.get::<_,String>(0)?, row.get::<_,String>(1)?, row.get::<_,String>(2)?))
        }).unwrap().flatten() {
            edges.push(serde_json::json!({"source": r.0, "target": r.1, "rel": r.2}));
        }
    }
    // 边按节点集过滤——nodes 只取 LIMIT 50 记忆+10 结晶，但 links 全表边
    // 引用大量未返回节点（曾 60 节点配 4342 边，96% 端点缺失渲染静默丢、
    // 统计虚高、每帧空转四千次 null 判断拖垮动画）
    let ids: std::collections::HashSet<String> = nodes.iter()
        .filter_map(|n| n["id"].as_str().map(str::to_string)).collect();
    let before = edges.len();
    edges.retain(|e| {
        e["source"].as_str().map(|x| ids.contains(x)).unwrap_or(false)
            && e["target"].as_str().map(|x| ids.contains(x)).unwrap_or(false)
    });
    log_event("info", "graph", &format!("memory_graph 边过滤: {before} → {}", edges.len()));
    Json(serde_json::json!({"nodes": nodes, "edges": edges}))
}

pub(crate) async fn activity_api(axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String,String>>) -> Json<serde_json::Value> {
    let offset=q.get("offset").and_then(|v|v.parse::<usize>().ok()).unwrap_or(0).min(10000);
    let limit=q.get("limit").and_then(|v|v.parse::<usize>().ok()).unwrap_or(18).clamp(1,100);
    let take=offset+limit;
    let conn = mem_db();
    let mut items: Vec<serde_json::Value> = vec![];
    if let Ok(mut stmt) = conn.prepare(
        &format!("SELECT title,type,created_at FROM memories ORDER BY created_at DESC LIMIT {take}")) {
        for r in stmt.query_map([], |r| {
            Ok(serde_json::json!({"kind": "记忆", "color": "#3b82f6",
                "ts": r.get::<_,String>(2)?, "title": r.get::<_,String>(0)?,
                "text": format!("💾 {}｜{}", r.get::<_,String>(1)?, r.get::<_,String>(0)?)}))
        }).unwrap().flatten() { items.push(r); }
    }
    if let Ok(mut stmt) = conn.prepare(
        &format!("SELECT title,score,updated_at FROM crystals WHERE COALESCE(archived,0)=0 ORDER BY updated_at DESC LIMIT {take}")) {
        for r in stmt.query_map([], |r| {
            Ok(serde_json::json!({"kind": "结晶", "color": "#a855f7",
                "ts": r.get::<_,String>(2)?, "title": r.get::<_,String>(0)?,
                "text": format!("💎 [{}分] {}", r.get::<_,f64>(1)? as i64, r.get::<_,String>(0)?)}))
        }).unwrap().flatten() { items.push(r); }
    }
    if let Ok(mut stmt) = conn.prepare(
        &format!("SELECT content,created_at FROM insights ORDER BY created_at DESC LIMIT {take}")) {
        for r in stmt.query_map([], |r| {
            let c: String = r.get::<_, String>(0)?;
            let d: serde_json::Value = serde_json::from_str(&c).unwrap_or(serde_json::json!({}));
            let kind = d["kind"].as_str().unwrap_or("").to_string();
            let ins = d["insight"].as_str().unwrap_or("").to_string();
            Ok(serde_json::json!({"kind": "洞察", "color": "#f59e0b",
                "ts": r.get::<_, String>(1)?,
                "title": format!("[{}] {}", kind, &ins.chars().take(60).collect::<String>()),
                "text": format!("⚡ [{}] {}", kind, ins)}))
        }).unwrap().flatten() { items.push(r); }
    }
    if let Ok(mut stmt) = conn.prepare(
        &format!("SELECT kind,reason,created_at FROM flags WHERE status='open' ORDER BY created_at DESC LIMIT {take}")) {
        for r in stmt.query_map([], |r| {
            let reason_head: String = r.get::<_, String>(1).unwrap_or_default().chars().take(60).collect();
            Ok(serde_json::json!({"kind": "待处理", "color": "#ef4444",
                "ts": r.get::<_,String>(2)?,
                "title": format!("{}：{}", r.get::<_,String>(0)?, &reason_head),
                "text": format!("⚠️ {}：{}", r.get::<_,String>(0)?, r.get::<_,String>(1)?)}))
        }).unwrap().flatten() { items.push(r); }
    }
    items.sort_by(|a, b| b["ts"].as_str().unwrap_or("").cmp(a["ts"].as_str().unwrap_or("")));
    Json(serde_json::Value::Array(items.into_iter().skip(offset).take(limit).collect()))
}

// 任务队列为实例级运维面（jobs 表无空间归属列，progress 文本
// 可含他空间语料文件名）——身份 key 定性拒（受限身份实测 queue_jobs 全库运维数据
// 泄漏；/mcp 面由 queue_jobs 移入 SPACE_UNSUPPORTED_TOOLS 拒；/api/queue 不在
// identity_api_allowed 白名单，本守卫为纵深防御）。root/本机保持原有行为（兼容锚）。
pub(crate) async fn queue_api(headers: axum::http::HeaderMap, uri: axum::http::Uri)
    -> axum::response::Response {
    use axum::response::IntoResponse;
    if identity_principal_of(&headers, &uri).is_some() {
        return (axum::http::StatusCode::FORBIDDEN,
            Json(serde_json::json!({"error":
                "任务队列为实例级运维面（无空间归属），身份 key 不可用，请用本机/root 形态"}))).into_response();
    }
    // 摘除恒空 "stats":{} 死字段——grep ui/src+bin 确认无消费者（workspace.tsx
    // QueueData 类型仅声明未读，渲染只用 jobs/kinds；其余 stats 引用均属 /api/stats
    // 另一端点）；开库失败降级形状同步摘除
    let conn = match Connection::open(kernel_db()) {
        Ok(c) => c, Err(_) => return Json(serde_json::json!({"jobs": []})).into_response(),
    };
    let mut jobs = vec![];
    // 任务级模型归因——job_runs.models 旁路带出（守卫式查询：
    // 旧库缺 job_runs 表时 map 为空降级，不影响 jobs 主查询）
    let mut models_by_job: std::collections::HashMap<i64, String> = std::collections::HashMap::new();
    if let Ok(mut stmt) = conn.prepare("SELECT job_id, models FROM job_runs WHERE models!=''") {
        for (jid, models) in stmt.query_map([], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
        }).map(|it| it.filter_map(row_ok).collect::<Vec<_>>()).unwrap_or_default() {
            models_by_job.insert(jid, models);
        }
    }
    if let Ok(mut stmt) = conn.prepare(
        "SELECT id,kind,status,COALESCE(progress,''),created_at,COALESCE(finished_at,''),
                COALESCE(retry_of,0),attempt,max_attempts,next_attempt_at,dead_letter,COALESCE(log,'')
                ,COALESCE(label,'')
         FROM jobs ORDER BY id DESC LIMIT 40") {
        for r in stmt.query_map([], |r| {
            let jid: i64 = r.get(0)?;
            let status: String = r.get(2)?;
            let progress: String = r.get(3)?;
            let log: String = r.get(11)?;
            // error 派生字段——失败/超时行出原因（progress 超时原因
            // 或日志末行摘要），成功/停止态为空；查询层纯派生不改表结构
            Ok(serde_json::json!({"id": jid, "kind": r.get::<_,String>(1)?,
                "status": status, "progress": progress,
                "created_at": r.get::<_,String>(4)?, "finished_at": r.get::<_,String>(5)?,
                "retry_of": r.get::<_,i64>(6)?, "attempt": r.get::<_,i64>(7)?,
                "max_attempts": r.get::<_,i64>(8)?, "next_attempt_at": r.get::<_,String>(9)?,
                "dead_letter": r.get::<_,i64>(10)? != 0,
                // A2 补：label 触发来源（内核定时器入队时带「…（内核定时器）」等字样，
                // 前端守卫分支「有 label 且≠kind 注册表中文名」即渲染——运行历史并入
                // 唯一台帐后队列页的触发列数据源）
                "label": r.get::<_,String>(12)?,
                "error": derive_job_error(&status, &progress, &log),
                "models": models_by_job.get(&jid).cloned().unwrap_or_default()}))
        }).unwrap().flatten() { jobs.push(r); }
    }
    // 任务台下拉喂真实注册表（ 曾发现此处硬编码空数组——UI「手动入队」
    // 退化成手填框；现与 AUTOMATION_KINDS 同源，摘除的 kind 不会回流）
    let kinds: Vec<serde_json::Value> = AUTOMATION_KINDS.iter()
        .map(|(k, l)| serde_json::json!({"kind": k, "label": l})).collect();
    Json(serde_json::json!({"jobs": jobs, "kinds": kinds})).into_response()
}

// ═══ ：queue v2 重跑/日志端点（留痕可见+失败可重跑）═══
// 与 queue_api 同一守卫口径：任务队列为实例级运维面（jobs 表无空间归属列），身份 key
// 定性拒（identity_api_allowed GET/POST 白名单均不含本两端点，handler 守卫为纵深防御）；
// root/本机全量开放。旧 /api/queue/retry、/api/queue_log 保持不动（兼容锚）。

/// POST /api/v2/queue/retry {id}——人工重跑：按原 job kind+argv 建新执行行
///（retry_of=谱系根、attempt 递进）。404=任务不存在；409=running「任务仍在执行」/
/// queued「任务已排队，等待执行」（同防重复叠加口径）；400=kind 不在注册表；
/// 幂等语义=每次点都新建一次执行（人工重跑允许连点）。
pub(crate) async fn queue_retry_v2_api(headers: axum::http::HeaderMap, uri: axum::http::Uri,
    Json(body): Json<serde_json::Value>) -> axum::response::Response {
    use axum::response::IntoResponse;
    if identity_principal_of(&headers, &uri).is_some() {
        return (axum::http::StatusCode::FORBIDDEN,
            Json(serde_json::json!({"error":
                "任务队列为实例级运维面（无空间归属），身份 key 不可用，请用本机/root 形态"}))).into_response();
    }
    let jid = body["id"].as_str().and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(body["id"].as_i64().unwrap_or(0));
    if jid <= 0 {
        return (axum::http::StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"ok": false, "error": "id 必填（任务行 id）"}))).into_response();
    }
    // X4 同型：重跑写段（queue_conn 开库+DDL+读改写）入 spawn_blocking；无显式跨语句
    // 事务——INSERT 各自自动提交（与 enqueue_job_retry 同口径），闭包内纯同步无 await。
    let (st, v) = tokio::task::spawn_blocking(move || -> (axum::http::StatusCode, serde_json::Value) {
        let Some(conn) = queue_conn() else {
            return (axum::http::StatusCode::SERVICE_UNAVAILABLE,
                serde_json::json!({"ok": false, "error": "queue.db unavailable"}));
        };
        match queue_manual_retry(&conn, jid) {
            Ok((new_id, retry_of, attempt)) => (axum::http::StatusCode::OK,
                serde_json::json!({"ok": true, "id": new_id, "retry_of": retry_of, "attempt": attempt})),
            Err(ManualRetryError::NotFound) => (axum::http::StatusCode::NOT_FOUND,
                serde_json::json!({"ok": false, "error": format!("任务 {jid} 不存在")})),
            Err(ManualRetryError::Busy(msg)) => (axum::http::StatusCode::CONFLICT,
                serde_json::json!({"ok": false, "error": msg})),
            Err(ManualRetryError::BadKind(kind)) => (axum::http::StatusCode::BAD_REQUEST,
                serde_json::json!({"ok": false,
                    "error": format!("未知任务类型 {kind}（不在任务注册表，不可重跑）")})),
            Err(ManualRetryError::Db(e)) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                serde_json::json!({"ok": false, "error": e})),
        }
    }).await.unwrap_or_else(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
        serde_json::json!({"ok": false, "error": format!("重跑工作线程异常: {e}")})));
    (st, Json(v)).into_response()
}

/// GET /api/v2/queue/log/{id}?tail=N——任务执行日志尾读（缺省 200 行，钳 1..=1000）。
/// 文件日志 queue_logs/{id}.log 优先（argv 任务，此前无任何 API 可达——留痕可见性缺口），
/// jobs.log 列兜底（native 任务结果 JSON）；两者皆无 → 空数组+提示（老任务日志可能已清理）。
pub(crate) async fn queue_log_v2_api(headers: axum::http::HeaderMap, uri: axum::http::Uri,
    axum::extract::Path(jid): axum::extract::Path<i64>,
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>)
    -> axum::response::Response {
    use axum::response::IntoResponse;
    if identity_principal_of(&headers, &uri).is_some() {
        return (axum::http::StatusCode::FORBIDDEN,
            Json(serde_json::json!({"error":
                "任务队列为实例级运维面（无空间归属），身份 key 不可用，请用本机/root 形态"}))).into_response();
    }
    let tail = q.get("tail").and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(200).clamp(1, 1000);
    // X1 同型：文件读+库查段入 spawn_blocking；闭包内纯同步无 await。
    let (st, v) = tokio::task::spawn_blocking(move || -> (axum::http::StatusCode, serde_json::Value) {
        let conn = match Connection::open(kernel_db()) {
            Ok(c) => c,
            Err(_) => return (axum::http::StatusCode::SERVICE_UNAVAILABLE,
                serde_json::json!({"error": "queue.db unavailable"})),
        };
        let exists: i64 = conn.query_row(
            "SELECT COUNT(*) FROM jobs WHERE id=?", [jid], |r| r.get(0)).unwrap_or(0);
        if exists == 0 {
            return (axum::http::StatusCode::NOT_FOUND,
                serde_json::json!({"error": format!("任务 {jid} 不存在")}));
        }
        let t = job_log_tail(jid, tail, &conn);
        let truncated = t.lines.len() < t.total_lines;
        let note = if t.source == "none" {
            "无执行日志（老任务日志可能已清理，或该任务无日志产出）".to_string()
        } else if truncated {
            format!("共 {} 行，仅显示末 {} 行", t.total_lines, t.lines.len())
        } else {
            String::new()
        };
        (axum::http::StatusCode::OK, serde_json::json!({
            "id": jid, "tail": tail, "lines": t.lines, "total_lines": t.total_lines,
            "source": t.source, "truncated": truncated, "note": note}))
    }).await.unwrap_or_else(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
        serde_json::json!({"error": format!("任务日志工作线程异常: {e}")})));
    (st, Json(v)).into_response()
}

pub(crate) async fn automation_definitions_api() -> Json<serde_json::Value> {
    let Some(conn) = queue_conn() else {
        return Json(serde_json::json!({"definitions": [], "error": "queue.db unavailable"}));
    };
    let mut definitions = vec![];
    if let Ok(mut stmt) = conn.prepare(
        "SELECT d.id,d.kind,d.label,d.status,d.enabled,d.version,d.config_json,
                d.authority_snapshot,d.created_at,d.updated_at,
                COALESCE(s.schedule,''),COALESCE(s.timezone,''),COALESCE(s.next_run_at,'')
         FROM automation_definitions d LEFT JOIN automation_schedules s ON s.definition_id=d.id
         ORDER BY d.label",
    ) {
        for row in stmt.query_map([], |r| Ok(serde_json::json!({
            "id": r.get::<_,String>(0)?, "kind": r.get::<_,String>(1)?,
            "label": r.get::<_,String>(2)?, "status": r.get::<_,String>(3)?,
            "enabled": r.get::<_,i64>(4)? != 0, "version": r.get::<_,i64>(5)?,
            "config": serde_json::from_str::<serde_json::Value>(&r.get::<_,String>(6)?)
                .unwrap_or(serde_json::json!({})),
            "authority_snapshot": serde_json::from_str::<serde_json::Value>(&r.get::<_,String>(7)?)
                .unwrap_or(serde_json::Value::Null),
            "created_at": r.get::<_,String>(8)?, "updated_at": r.get::<_,String>(9)?,
            "schedule": r.get::<_,String>(10)?, "timezone": r.get::<_,String>(11)?,
            "next_run_at": r.get::<_,String>(12)?,
        }))).unwrap().flatten() {
            definitions.push(row);
        }
    }
    Json(serde_json::json!({"definitions": definitions}))
}

pub(crate) async fn automation_definition_create_api(
    Json(body): Json<serde_json::Value>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let kind = body["kind"].as_str().unwrap_or("");
    let Some((_, default_label)) = AUTOMATION_KINDS.iter().find(|(candidate, _)| *candidate == kind) else {
        return (axum::http::StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "unknown automation kind"}))).into_response();
    };
    let config = body.get("config").cloned().unwrap_or_else(|| serde_json::json!({}));
    if !config.is_object() {
        return (axum::http::StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "config must be an object"}))).into_response();
    }
    let label = body["label"].as_str().filter(|v| !v.trim().is_empty())
        .unwrap_or(default_label).trim();
    if label.chars().count() > 80 {
        return (axum::http::StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "label too long"}))).into_response();
    }
    let Some(conn) = queue_conn() else {
        return (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": "queue.db unavailable"}))).into_response();
    };
    let id = format!("automation:{}", uuid_v4());
    let now = now_utc();
    match conn.execute(
        "INSERT INTO automation_definitions(id,kind,label,status,enabled,version,config_json,
           authority_snapshot,created_at,updated_at) VALUES(?,?,?,'draft',0,1,?,'',?,?)",
        rusqlite::params![id, kind, label, config.to_string(), now, now],
    ) {
        Ok(_) => (axum::http::StatusCode::CREATED, Json(serde_json::json!({
            "id": id, "kind": kind, "label": label, "status": "draft", "enabled": false,
            "version": 1, "config": config,
        }))).into_response(),
        Err(error) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": error.to_string()}))).into_response(),
    }
}

pub(crate) async fn automation_definition_confirm_api(
    axum::extract::Path(id): axum::extract::Path<String>,
    Json(body): Json<serde_json::Value>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let expected_version = body["expected_version"].as_i64().unwrap_or(0);
    let authority = body.get("authority_snapshot").cloned().unwrap_or(serde_json::Value::Null);
    if expected_version < 1 || !authority.as_object().map(|v| !v.is_empty()).unwrap_or(false) {
        return (axum::http::StatusCode::BAD_REQUEST, Json(serde_json::json!({
            "error": "expected_version and non-empty authority_snapshot are required"
        }))).into_response();
    }
    let schedule = body.get("schedule").cloned().unwrap_or_else(|| serde_json::json!({}));
    if !schedule.is_object() {
        return (axum::http::StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "schedule must be an object"}))).into_response();
    }
    // 写段整体迁 spawn_blocking。事务边界：
    // Immediate 事务整体进闭包（开→draft/version 校验重查→UPDATE 定义→schedule_next_at
    // 计算→INSERT automation_schedules→COMMIT），事务不跨 await（文本序上提交点先于
    // join .await）；参数校验（version/authority/schedule 形状）留闭包外。早退路径
    // tx 随闭包 return drop 回滚（X4 adjudicate_apply 同型）。
    let (status, v) = tokio::task::spawn_blocking(move || -> (axum::http::StatusCode, serde_json::Value) {
        let Some(mut conn) = queue_conn() else {
            return (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                serde_json::json!({"error": "queue.db unavailable"}));
        };
        let tx = match conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate) {
            Ok(tx) => tx,
            Err(error) => return (axum::http::StatusCode::CONFLICT,
                serde_json::json!({"error": error.to_string()})),
        };
        let current: Option<(String, i64)> = tx.query_row(
            "SELECT status,version FROM automation_definitions WHERE id=?", [&id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        ).inspect_err(qr_noise).ok();
        let Some((status, version)) = current else {
            return (axum::http::StatusCode::NOT_FOUND,
                serde_json::json!({"error": "definition not found"}));
        };
        if status != "draft" || version != expected_version {
            return (axum::http::StatusCode::CONFLICT, serde_json::json!({
                "error": "definition changed or already confirmed", "status": status, "version": version,
            }));
        }
        let now = now_utc();
        if let Err(error) = tx.execute(
            "UPDATE automation_definitions SET status='active',enabled=1,version=version+1,
               authority_snapshot=?,updated_at=? WHERE id=? AND status='draft' AND version=?",
            rusqlite::params![authority.to_string(), now, id, expected_version],
        ) {
            return (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                serde_json::json!({"error": error.to_string()}));
        }
        let schedule_expr = schedule["expression"].as_str().unwrap_or("");
        let timezone = schedule["timezone"].as_str().unwrap_or("Asia/Shanghai");
        let next_run_at = if schedule_expr.is_empty() {
            String::new()
        } else {
            match schedule_next_at(schedule_expr, timezone, chrono::Utc::now()) {
                Ok(value) => value,
                Err(error) => return (axum::http::StatusCode::BAD_REQUEST,
                    serde_json::json!({"error": error})),
            }
        };
        if !schedule_expr.is_empty() {
            if let Err(error) = tx.execute(
                "INSERT INTO automation_schedules(definition_id,schedule,timezone,next_run_at)
                 VALUES(?,?,?,?) ON CONFLICT(definition_id) DO UPDATE SET
                   schedule=excluded.schedule,timezone=excluded.timezone,next_run_at=excluded.next_run_at",
                rusqlite::params![id, schedule_expr, timezone, next_run_at],
            ) {
                return (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    serde_json::json!({"error": error.to_string()}));
            }
        }
        if let Err(error) = tx.commit() {
            return (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                serde_json::json!({"error": error.to_string()}));
        }
        (axum::http::StatusCode::OK, serde_json::json!({
            "id": id, "status": "active", "enabled": true,
            "version": expected_version + 1, "authority_snapshot": authority,
            "schedule": {"expression": schedule_expr, "timezone": timezone, "next_run_at": next_run_at},
        }))
    }).await.unwrap_or_else(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
        serde_json::json!({"error": format!("确认工作线程异常: {e}")})));
    (status, Json(v)).into_response()
}

pub(crate) async fn automation_definition_pause_api(
    axum::extract::Path(id): axum::extract::Path<String>,
    Json(body): Json<serde_json::Value>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let expected = body["expected_version"].as_i64().unwrap_or(0);
    if expected < 1 {
        return (axum::http::StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "expected_version is required"}))).into_response();
    }
    let Some(conn) = queue_conn() else {
        return (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": "queue.db unavailable"}))).into_response();
    };
    let changed = conn.execute(
        "UPDATE automation_definitions SET status='paused',enabled=0,version=version+1,updated_at=?
         WHERE id=? AND status='active' AND version=?",
        rusqlite::params![now_utc(), id, expected],
    ).unwrap_or(0);
    if changed == 1 {
        return Json(serde_json::json!({"id": id, "status": "paused", "enabled": false,
            "version": expected + 1, "running_runs_unchanged": true})).into_response();
    }
    let current: Option<(String, i64)> = conn.query_row(
        "SELECT status,version FROM automation_definitions WHERE id=?", [&id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    ).inspect_err(qr_noise).ok();
    match current {
        None => (axum::http::StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": "definition not found"}))).into_response(),
        Some((status, version)) => (axum::http::StatusCode::CONFLICT,
            Json(serde_json::json!({"error": "definition changed or is not active", "status": status, "version": version}))).into_response(),
    }
}

pub(crate) async fn automation_definition_resume_api(
    axum::extract::Path(id): axum::extract::Path<String>,
    Json(body): Json<serde_json::Value>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let expected = body["expected_version"].as_i64().unwrap_or(0);
    if expected < 1 {
        return (axum::http::StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "expected_version is required"}))).into_response();
    }
    // Immediate 事务整体进闭包（开→paused/version 校验重查→
    // schedule 重算 next_run_at→UPDATE 定义→UPDATE schedule→COMMIT），事务不跨 await；
    // 参数校验留闭包外。早退路径 tx drop 回滚（confirm 同型）。
    let (status, v) = tokio::task::spawn_blocking(move || -> (axum::http::StatusCode, serde_json::Value) {
        let Some(mut conn) = queue_conn() else {
            return (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                serde_json::json!({"error": "queue.db unavailable"}));
        };
        let tx = match conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate) {
            Ok(tx) => tx,
            Err(error) => return (axum::http::StatusCode::CONFLICT,
                serde_json::json!({"error": error.to_string()})),
        };
        let current: Option<(String, i64)> = tx.query_row(
            "SELECT status,version FROM automation_definitions WHERE id=?", [&id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        ).inspect_err(qr_noise).ok();
        let Some((status, version)) = current else {
            return (axum::http::StatusCode::NOT_FOUND,
                serde_json::json!({"error": "definition not found"}));
        };
        if status != "paused" || version != expected {
            return (axum::http::StatusCode::CONFLICT,
                serde_json::json!({"error": "definition changed or is not paused", "status": status, "version": version}));
        }
        let schedule: Option<(String, String)> = tx.query_row(
            "SELECT schedule,timezone FROM automation_schedules WHERE definition_id=?", [&id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        ).inspect_err(qr_noise).ok();
        let next = match schedule {
            Some((expression, timezone)) => match schedule_next_at(&expression, &timezone, chrono::Utc::now()) {
                Ok(value) => Some(value),
                Err(error) => return (axum::http::StatusCode::BAD_REQUEST,
                    serde_json::json!({"error": error})),
            },
            None => None,
        };
        // 事务内写库失败不再 unwrap panic——match Err 返回 500（tx 随早退 drop 回滚），
        // 对齐同族 confirm 端点 1266-1294 口径
        if let Err(error) = tx.execute(
            "UPDATE automation_definitions SET status='active',enabled=1,version=version+1,updated_at=?
             WHERE id=? AND status='paused' AND version=?",
            rusqlite::params![now_utc(), id, expected],
        ) {
            return (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                serde_json::json!({"error": error.to_string()}));
        }
        if let Some(next) = &next {
            if let Err(error) = tx.execute("UPDATE automation_schedules SET next_run_at=? WHERE definition_id=?",
                rusqlite::params![next, id]) {
                return (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    serde_json::json!({"error": error.to_string()}));
            }
        }
        if let Err(error) = tx.commit() {
            return (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                serde_json::json!({"error": error.to_string()}));
        }
        (axum::http::StatusCode::OK, serde_json::json!({"id": id, "status": "active", "enabled": true,
            "version": expected + 1, "next_run_at": next}))
    }).await.unwrap_or_else(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
        serde_json::json!({"error": format!("恢复工作线程异常: {e}")})));
    (status, Json(v)).into_response()
}

pub(crate) async fn automation_schedule_update_api(
    axum::extract::Path(id): axum::extract::Path<String>,
    Json(body): Json<serde_json::Value>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let expected = body["expected_version"].as_i64().unwrap_or(0);
    let expression = body["expression"].as_str().unwrap_or("").trim().to_string();
    let timezone = body["timezone"].as_str().unwrap_or("Asia/Shanghai").to_string();
    if expected < 1 {
        return (axum::http::StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "expected_version is required"}))).into_response();
    }
    let next = if expression.is_empty() { None } else {
        match schedule_next_at(&expression, &timezone, chrono::Utc::now()) {
            Ok(value) => Some(value),
            Err(error) => return (axum::http::StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": error}))).into_response(),
        }
    };
    // Immediate 事务整体进闭包（开→UPDATE 定义 version→
    // INSERT/DELETE automation_schedules→COMMIT），事务不跨 await；表达式/时区解析
    // 与 next 预算（纯 CPU 无 IO）留闭包外。早退路径 tx drop 回滚（confirm 同型）。
    let (status, v) = tokio::task::spawn_blocking(move || -> (axum::http::StatusCode, serde_json::Value) {
        let Some(mut conn) = queue_conn() else {
            return (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                serde_json::json!({"error": "queue.db unavailable"}));
        };
        let tx = match conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate) {
            Ok(tx) => tx,
            Err(error) => return (axum::http::StatusCode::CONFLICT,
                serde_json::json!({"error": error.to_string()})),
        };
        let changed = tx.execute(
            "UPDATE automation_definitions SET version=version+1,updated_at=?
             WHERE id=? AND status IN ('active','paused') AND version=?",
            rusqlite::params![now_utc(), id, expected],
        ).unwrap_or(0);
        if changed != 1 {
            return (axum::http::StatusCode::CONFLICT,
                serde_json::json!({"error": "definition changed or cannot be scheduled"}));
        }
        // 事务内写库失败不再 unwrap panic——match Err 返回 500（tx 随早退 drop 回滚），
        // 对齐同族 confirm 端点 1266-1294 口径
        if let Some(next_at) = &next {
            if let Err(error) = tx.execute(
                "INSERT INTO automation_schedules(definition_id,schedule,timezone,next_run_at)
                 VALUES(?,?,?,?) ON CONFLICT(definition_id) DO UPDATE SET
                   schedule=excluded.schedule,timezone=excluded.timezone,next_run_at=excluded.next_run_at",
                rusqlite::params![id, expression.as_str(), timezone.as_str(), next_at],
            ) {
                return (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    serde_json::json!({"error": error.to_string()}));
            }
        } else if let Err(error) = tx.execute(
            "DELETE FROM automation_schedules WHERE definition_id=?", [&id]) {
            return (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                serde_json::json!({"error": error.to_string()}));
        }
        if let Err(error) = tx.commit() {
            return (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                serde_json::json!({"error": error.to_string()}));
        }
        (axum::http::StatusCode::OK, serde_json::json!({"id": id, "version": expected + 1,
            "expression": expression, "timezone": timezone, "next_run_at": next}))
    }).await.unwrap_or_else(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
        serde_json::json!({"error": format!("排程更新工作线程异常: {e}")})));
    (status, Json(v)).into_response()
}

pub(crate) async fn automation_schedule_preview_api(
    axum::extract::Path(_id): axum::extract::Path<String>,
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String,String>>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let expression = q.get("expression").map(String::as_str).unwrap_or("");
    let timezone = q.get("timezone").map(String::as_str).unwrap_or("Asia/Shanghai");
    let count = q.get("count").and_then(|v| v.parse::<usize>().ok()).unwrap_or(5).clamp(1, 20);
    let mut cursor = chrono::Utc::now();
    let mut occurrences = vec![];
    for _ in 0..count {
        let next = match schedule_next_at(expression, timezone, cursor) {
            Ok(value) => value,
            Err(error) => return (axum::http::StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": error}))).into_response(),
        };
        cursor = chrono::DateTime::parse_from_rfc3339(&next).unwrap().with_timezone(&chrono::Utc);
        occurrences.push(next);
    }
    Json(serde_json::json!({"expression": expression, "timezone": timezone,
        "occurrences": occurrences})).into_response()
}

pub(crate) async fn automation_budget_api(
    axum::extract::Path(id): axum::extract::Path<String>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let Some(conn) = queue_conn() else {
        return (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": "queue.db unavailable"}))).into_response();
    };
    match automation_budget_snapshot(&conn, &id, chrono::Utc::now()) {
        Some(value) => Json(value).into_response(),
        None => (axum::http::StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": "definition not found"}))).into_response(),
    }
}

pub(crate) async fn automation_run_start_api(
    axum::extract::Path(id): axum::extract::Path<String>,
    Json(body): Json<serde_json::Value>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let idempotency_key = body["idempotency_key"].as_str().unwrap_or("").trim().to_string();
    if idempotency_key.is_empty() || idempotency_key.chars().count() > 120 {
        return (axum::http::StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "idempotency_key is required"}))).into_response();
    }
    // 幂等查重读 + Immediate 事务整体进闭包（开→INSERT jobs→
    // INSERT automation_runs→COMMIT，jobs/runs 双写原子），事务不跨 await；key 校验
    // 留闭包外。input 哈希（sha256 纯 CPU）随写段同入闭包。
    let (status, v) = tokio::task::spawn_blocking(move || -> (axum::http::StatusCode, serde_json::Value) {
        let Some(mut conn) = queue_conn() else {
            return (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                serde_json::json!({"error": "queue.db unavailable"}));
        };
        if let Ok(existing) = conn.query_row(
            "SELECT id,legacy_job_id,status FROM automation_runs WHERE idempotency_key=?",
            [idempotency_key.as_str()], |r| Ok(serde_json::json!({
                "run_id": r.get::<_,String>(0)?, "job_id": r.get::<_,Option<i64>>(1)?,
                "status": r.get::<_,String>(2)?, "already": true,
            })),
        ) {
            return (axum::http::StatusCode::OK, existing);
        }
        let definition: Option<(String, String, String, i64)> = conn.query_row(
            "SELECT kind,label,status,enabled FROM automation_definitions WHERE id=?", [&id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        ).inspect_err(qr_noise).ok();
        let Some((kind, label, status, enabled)) = definition else {
            return (axum::http::StatusCode::NOT_FOUND,
                serde_json::json!({"error": "definition not found"}));
        };
        if status != "active" || enabled == 0 {
            return (axum::http::StatusCode::CONFLICT,
                serde_json::json!({"error": "only active enabled definitions can run"}));
        }
        if !AUTOMATION_KINDS.iter().any(|(candidate, _)| *candidate == kind) {
            return (axum::http::StatusCode::BAD_REQUEST,
                serde_json::json!({"error": "definition kind has no executor"}));
        }
        let tx = match conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate) {
            Ok(tx) => tx,
            Err(error) => return (axum::http::StatusCode::CONFLICT,
                serde_json::json!({"error": error.to_string()})),
        };
        let now = now_utc();
        let argv = format!("[\"{kind}\"]");
        if let Err(error) = tx.execute(
            "INSERT INTO jobs(kind,label,argv,status,created_at) VALUES(?,?,?,'queued',?)",
            rusqlite::params![kind, label, argv, now],
        ) {
            return (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                serde_json::json!({"error": error.to_string()}));
        }
        let job_id = tx.last_insert_rowid();
        let run_id = format!("run:{}", uuid_v4());
        let mut digest = sha2::Sha256::new();
        use sha2::Digest;
        digest.update(id.as_bytes());
        digest.update(kind.as_bytes());
        digest.update(body.get("input").unwrap_or(&serde_json::Value::Null).to_string().as_bytes());
        let input_hash = format!("{:x}", digest.finalize());
        if let Err(error) = tx.execute(
            "INSERT INTO automation_runs(id,definition_id,legacy_job_id,trigger_kind,status,
               idempotency_key,input_hash,created_at) VALUES(?,?,?,'interactive','queued',?,?,?)",
            rusqlite::params![run_id, id, job_id, idempotency_key, input_hash, now],
        ) {
            return (axum::http::StatusCode::CONFLICT,
                serde_json::json!({"error": error.to_string()}));
        }
        if let Err(error) = tx.commit() {
            return (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                serde_json::json!({"error": error.to_string()}));
        }
        (axum::http::StatusCode::ACCEPTED, serde_json::json!({
            "run_id": run_id, "job_id": job_id, "status": "queued", "already": false,
            "input_hash": input_hash,
        }))
    }).await.unwrap_or_else(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
        serde_json::json!({"error": format!("起跑工作线程异常: {e}")})));
    (status, Json(v)).into_response()
}

pub(crate) async fn automation_run_stop_api(
    axum::extract::Path(id): axum::extract::Path<String>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    // worker 进程终止（kill/taskkill 均阻塞系统调用）+ Immediate
    // 事务整体进闭包（开→UPDATE jobs→UPDATE automation_runs→COMMIT，双状态源同步
    // 原子），事务不跨 await；「先杀进程再开事务」的次序在闭包内原样保留。
    let (status, v) = tokio::task::spawn_blocking(move || -> (axum::http::StatusCode, serde_json::Value) {
        let Some(mut conn) = queue_conn() else {
            return (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                serde_json::json!({"error": "queue.db unavailable"}));
        };
        let current: Option<(String, Option<i64>, Option<i64>)> = conn.query_row(
            "SELECT r.status,r.legacy_job_id,j.pid FROM automation_runs r
             LEFT JOIN jobs j ON j.id=r.legacy_job_id WHERE r.id=?", [&id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        ).inspect_err(qr_noise).ok();
        let Some((status, job_id, pid)) = current else {
            return (axum::http::StatusCode::NOT_FOUND,
                serde_json::json!({"error": "run not found"}));
        };
        if status == "stopped" {
            return (axum::http::StatusCode::OK,
                serde_json::json!({"run_id": id, "status": "stopped", "already": true}));
        }
        if !["queued", "running"].contains(&status.as_str()) {
            return (axum::http::StatusCode::CONFLICT, serde_json::json!({
                "error": "terminal run cannot be stopped", "status": status,
            }));
        }
        // 先结束进程，再以 Immediate transaction 同步两个状态源；失败不会误报 stopped。
        if status == "running" {
            if let Some(pid) = pid {
                // 门控：Unix kill -TERM 优雅终止原样；Windows 对 console 子进程无
                // SIGTERM 等价物，用 taskkill /F 强停（worker 均为 st 自身子进程，强停安全）
                #[cfg(unix)]
                let result = std::process::Command::new("kill").args(["-TERM", &pid.to_string()]).status();
                #[cfg(windows)]
                let result = std::process::Command::new("taskkill")
                    .args(["/PID", &pid.to_string(), "/F"]).status();
                if !result.map(|v| v.success()).unwrap_or(false) {
                    return (axum::http::StatusCode::CONFLICT,
                        serde_json::json!({"error": "worker process could not be stopped"}));
                }
            }
        }
        let tx = match conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate) {
            Ok(tx) => tx,
            Err(error) => return (axum::http::StatusCode::CONFLICT,
                serde_json::json!({"error": error.to_string()})),
        };
        let now = now_utc();
        if let Some(job_id) = job_id {
            let legacy = if status == "queued" { "cancelled" } else { "killed" };
            if let Err(error) = tx.execute(
                "UPDATE jobs SET status=?,finished_at=?,progress='用户停止' WHERE id=? AND status IN ('queued','running')",
                rusqlite::params![legacy, now, job_id],
            ) {
                return (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    serde_json::json!({"error": error.to_string()}));
            }
        }
        let changed = tx.execute(
            "UPDATE automation_runs SET status='stopped',finished_at=?,phase='用户停止',error_code=''
             WHERE id=? AND status IN ('queued','running')",
            rusqlite::params![now, id],
        ).unwrap_or(0);
        if changed != 1 {
            return (axum::http::StatusCode::CONFLICT,
                serde_json::json!({"error": "run changed while stopping"}));
        }
        if let Err(error) = tx.commit() {
            return (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                serde_json::json!({"error": error.to_string()}));
        }
        (axum::http::StatusCode::OK,
            serde_json::json!({"run_id": id, "status": "stopped", "already": false}))
    }).await.unwrap_or_else(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
        serde_json::json!({"error": format!("停止工作线程异常: {e}")})));
    (status, Json(v)).into_response()
}

pub(crate) async fn automation_runs_api(
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String,String>>,
) -> Json<serde_json::Value> {
    let limit = q.get("limit").and_then(|v| v.parse::<i64>().ok()).unwrap_or(50).clamp(1, 200);
    let Some(conn) = queue_conn() else {
        return Json(serde_json::json!({"runs": [], "error": "queue.db unavailable"}));
    };
    let _ = sync_legacy_runs(&conn);
    let mut runs = vec![];
    if let Ok(mut stmt) = conn.prepare(
        "SELECT r.id,r.definition_id,r.legacy_job_id,r.trigger_kind,r.status,r.input_hash,
                r.phase,r.tokens,r.steps,r.output_uri,r.error_code,r.created_at,r.started_at,
                r.finished_at,d.kind,d.label
         FROM automation_runs r LEFT JOIN automation_definitions d ON d.id=r.definition_id
         ORDER BY r.created_at DESC,r.id DESC LIMIT ?",
    ) {
        for row in stmt.query_map([limit], |r| Ok(serde_json::json!({
            "id": r.get::<_,String>(0)?, "definition_id": r.get::<_,String>(1)?,
            "legacy_job_id": r.get::<_,Option<i64>>(2)?, "trigger": r.get::<_,String>(3)?,
            "status": r.get::<_,String>(4)?, "input_hash": r.get::<_,String>(5)?,
            "phase": r.get::<_,String>(6)?, "tokens": r.get::<_,i64>(7)?,
            "steps": r.get::<_,i64>(8)?, "output_uri": r.get::<_,String>(9)?,
            "error_code": r.get::<_,String>(10)?, "created_at": r.get::<_,String>(11)?,
            "started_at": r.get::<_,String>(12)?, "finished_at": r.get::<_,String>(13)?,
            "kind": r.get::<_,Option<String>>(14)?.unwrap_or_default(),
            "label": r.get::<_,Option<String>>(15)?.unwrap_or_default(),
        }))).unwrap().flatten() {
            runs.push(row);
        }
    }
    Json(serde_json::json!({"runs": runs, "status_contract": [
        "queued", "running", "completed", "failed", "stopped", "skipped", "degraded", "unknown"
    ]}))
}

pub(crate) async fn automation_usage_api() -> Json<serde_json::Value> {
    let Some(conn) = queue_conn() else {
        return Json(serde_json::json!({"error": "queue.db unavailable"}));
    };
    let since_1h = (chrono::Utc::now() - chrono::Duration::hours(1)).to_rfc3339();
    let since_24h = (chrono::Utc::now() - chrono::Duration::hours(24)).to_rfc3339();
    let sum = |since: &str, channel: &str| -> (i64, i64) {
        conn.query_row(
            "SELECT COALESCE(SUM(tokens),0),COALESCE(SUM(steps),0) FROM automation_usage
             WHERE datetime(ts)>=datetime(?) AND channel=?",
            rusqlite::params![since, channel], |r| Ok((r.get(0)?, r.get(1)?),
        )).inspect_err(qr_noise).unwrap_or((0, 0))
    };
    let legacy_24h = Connection::open(kernel_db()).ok().and_then(|usage| {
        usage.query_row(
            "SELECT COALESCE(SUM(tokens_in+tokens_out),0) FROM llm_usage WHERE datetime(ts)>=datetime(?)",
            [&since_24h], |r| r.get::<_,i64>(0),
        ).inspect_err(qr_noise).ok()
    }).unwrap_or(0);
    let (auto_1h, auto_steps_1h) = sum(&since_1h, "automatic");
    let (interactive_1h, interactive_steps_1h) = sum(&since_1h, "interactive");
    let (auto_24h, auto_steps_24h) = sum(&since_24h, "automatic");
    let (interactive_24h, interactive_steps_24h) = sum(&since_24h, "interactive");
    Json(serde_json::json!({
        "one_hour": {"automatic_tokens": auto_1h, "automatic_steps": auto_steps_1h,
            "interactive_tokens": interactive_1h, "interactive_steps": interactive_steps_1h},
        "twenty_four_hours": {"automatic_tokens": auto_24h, "automatic_steps": auto_steps_24h,
            "interactive_tokens": interactive_24h, "interactive_steps": interactive_steps_24h,
            "legacy_unattributed_tokens": legacy_24h},
        "note": "legacy_unattributed_tokens 尚无 run/channel 归属，不计入自动或主动分账"
    }))
}

pub(crate) async fn model_slots_api() -> Json<serde_json::Value> {
    let v = std::fs::read_to_string(data_file("model_slots.json")).ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .unwrap_or(serde_json::json!({}));
    // api_key 掩码（永不回传明文）
    if let Some(obj) = v.as_object() {
        let mut safe = obj.clone();
        for (_sk, slot) in safe.iter_mut() {
            if let Some(opts) = slot["options"].as_object_mut() {
                for (_ok, opt) in opts.iter_mut() {
                    if let Some(k) = opt["api_key"].as_str() {
                        if k.len() > 10 {
                            let masked = format!("{}...{}", &k[..6], &k[k.len()-4..]);
                            opt["api_key_masked"] = masked.into();
                        }
                        opt["api_key"] = "".into();
                    }
                }
            }
        }
        return Json(serde_json::Value::Object(safe));
    }
    Json(v)
}

pub(crate) async fn runtime_api() -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "api_version": 1,
        "version": env!("CARGO_PKG_VERSION"),
        "build_id": runtime_build_id(),
        "ui": "react",
        "assets": "embedded"
    }))
}

pub(crate) async fn docs_page() -> axum::response::Html<String> {
    let html = include_str!("../../../desktop/src-tauri/frontend/docs.html").to_string();
    axum::response::Html(html)
}

// ── ：/skill.md 连接器自助安装契约（沿旧版 SKILL.md 范式：宿主检测/安装/验证/DoD/恢复）──
pub(crate) async fn skill_md_page() -> axum::response::Response {
    use axum::response::IntoResponse;
    ([(axum::http::header::CONTENT_TYPE, "text/markdown; charset=utf-8")],
     include_str!("../../../desktop/src-tauri/frontend/skill.md")).into_response()
}

// ── ：/mcp streamable HTTP MCP 端点（无状态 JSON-RPC，Bearer 鉴权同同步面）──
// L9：加 ConnectInfo<SocketAddr> 提取器（serve 已用
// into_make_service_with_connect_info:<SocketAddr>，参数天然可用）——回环宽限判定要区分连接来源
pub(crate) async fn mcp_http_api(headers: axum::http::HeaderMap,
    axum::extract::ConnectInfo(addr): axum::extract::ConnectInfo<std::net::SocketAddr>,
    body: axum::body::Bytes) -> axum::response::Response {
    use axum::response::IntoResponse;
    // 身份 key（远程薄客户端）——principal 解析后以内核机器令牌内部分发，
    // 角色/空间强制在本层单点生效：viewer 只读工具面、知识面空间注入/拒绝。
    let identity_scope = if resolve_credential_h(&headers) == CredKind::Identity {
        let cfg = load_remote_access().unwrap_or(serde_json::json!({}));
        let key = remote_key_from_headers(&headers);
        match remote_principal_by_key(&cfg, &key) {
            Some(p) => {
                // 0.6.65身份调用套 remote-api 同款限流（默认 60/min，
                // ST_REMOTE_RATE_PER_MIN 可调）——防身份 key 无限触发向量检索/嵌入
                if remote_rate_limit(&p).is_err() {
                    return (axum::http::StatusCode::TOO_MANY_REQUESTS,
                        axum::Json(serde_json::json!({"error": "请求过于频繁（身份限流）"}))).into_response();
                }
                let tok = auth_cli_token_ensure_at(&auth_file()).unwrap_or_default();
                if tok.is_empty() {
                    return (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                        axum::Json(serde_json::json!({"error": "内核机器令牌不可用"}))).into_response();
                }
                // （迭代）：通配判定换用 auth:spaces_wildcard 单源（行为
                // 零变化——"*"=root 轨 force=None 既有先例，与 identity_principal_of
                // 通配短路同语义两面一致）
                let force = if crate::auth::spaces_wildcard(&p.spaces) { None } else { Some(p.spaces.clone()) };
                if p.user != "owner" {
                    log_event("info", "remote", &format!(
                        "MCP 身份调用 user={} role={} spaces={}", p.user, p.role, p.spaces.join(",")));
                }
                Some(mcp_tools::DispatchScope {
                    auth: tok, readonly: p.role == "viewer", force_spaces: force,
                    // 身份 user 名随作用域携带（owner 作者溯源）；master（user=
                    // "owner"）与通配（root 轨）归 None——不注入零变化
                    owner_user: if p.user == "owner" { None } else { Some(p.user.clone()) },
                })
            }
            None => {
                return (axum::http::StatusCode::UNAUTHORIZED,
                    axum::Json(serde_json::json!({"error": "身份密钥无效或已停用"}))).into_response();
            }
        }
    } else { None };
    // L9：旧机器令牌回环宽限——轮换（G6 异常场景）后嵌入静态令牌的集成
    // （Zcode 侧书童 MCP 等）立即 401；镜像文件自动跟随而嵌入副本不会。宽限三条件
    // 全满足才放行：①连接来自回环 ②presented key 的 sha256 命中轮换存档的
    // cli_token_prev ③距轮换 ≤7 天。安全边界（红线）：只回环（本层判地址）+只哈希
    // 比对+只 7 天窗口，「回环不免鉴权」总纪律不破——仍须持有曾真实的密钥。
    // 非回环/窗口外/不匹配/无存档 → 原样 401（错误信息不变）。
    let mut grace = false;
    if identity_scope.is_none() {
        if let Err(e) = sync_bearer_auth(&headers) {
            // 任一合法凭据即可（Master/Cli/Session；middleware 已全链路把关）
            if !matches!(resolve_credential_h(&headers),
                CredKind::Master | CredKind::Cli | CredKind::Session) {
                // presented key 取法：x-shutong-key 优先，回退 Authorization Bearer
                // 裸值（同 sync_bearer_auth 的 strip 通道）——与凭据解析同源
                let presented = headers.get("x-shutong-key").and_then(|v| v.to_str().ok())
                    .map(str::trim).filter(|v| !v.is_empty())
                    .or_else(|| headers.get(axum::http::header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                        .and_then(|v| v.strip_prefix("Bearer ")).map(str::trim)
                        .filter(|v| !v.is_empty()))
                    .unwrap_or_default().to_string();
                if !addr.ip().is_loopback()
                    || !retired_cli_token_grace_at(&auth_file(), &presented, now_unix() as i64) {
                    return (axum::http::StatusCode::UNAUTHORIZED,
                            axum::Json(serde_json::json!({"error": e}))).into_response();
                }
                grace = true;
                log_event("info", "mcp-grace", "回环旧令牌宽限通过（曾有效，7 天窗口内）；内部分发已换当前机器令牌——建议尽快重跑 st-cli setup --tool zcode 刷新嵌入配置");
            }
        }
    }
    let Ok(req) = serde_json::from_slice::<serde_json::Value>(&body) else {
        return (axum::http::StatusCode::BAD_REQUEST,
            axum::Json(serde_json::json!({"error": "invalid JSON-RPC body"}))).into_response();
    };
    let port = std::env::var("ST_KERNEL_PORT").ok()
        .and_then(|v| v.parse::<u16>().ok()).unwrap_or(8431);
    let base = format!("http://127.0.0.1:{port}");
    // 全链路鉴权下回环调用也须带凭据——转发原始凭据头（否则自调 401）；
    // 身份调用已换成机器令牌（身份强制完成于分发层，内部分发不再受身份面约束）。
    // L9：宽限通过同样必须换当前机器令牌做内部分发（identity_scope 同款先例）——
    // 不能转发旧 key：MCP 分发会拿转发凭据自调 /api/*，内层中间件同样会 401 旧值
    let fwd = if grace {
        match auth_cli_token_ensure_at(&auth_file()) {
            Ok(tok) if !tok.is_empty() => Some(tok),
            _ => return (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                axum::Json(serde_json::json!({"error": "内核机器令牌不可用"}))).into_response(),
        }
    } else {
        headers.get("x-shutong-key").and_then(|v| v.to_str().ok()).map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .or_else(|| headers.get(axum::http::header::AUTHORIZATION).and_then(|v| v.to_str().ok())
                .map(|v| v.to_string()).filter(|v| !v.is_empty()))
    };
    // call_kernel 为阻塞客户端，分发整体入 spawn_blocking（tools/call 会自调本进程 HTTP）
    // 读取档位请求头 x-st-mcp-profile（core/full；缺失或非法值经 profile_norm
    // 归一为 full），经 ProfileGuard 带进分发闭包——tools/list 与 tools/call 双面生效。
    // 闭包外归一次（&'static str 可复制），身份与机器令牌两分支同口径。
    let profile = mcp_tools::profile_norm(
        headers.get("x-st-mcp-profile").and_then(|v| v.to_str().ok()).map(str::trim));
    let resp = if let Some(scope) = identity_scope {
        tokio::task::spawn_blocking(move || {
            let _g = mcp_tools::ProfileGuard::new(profile);
            mcp_tools::mcp_dispatch_scoped(&base, &req, scope)
        }).await
    } else {
        let fwd = fwd.unwrap_or_default();
        tokio::task::spawn_blocking(move || {
            let _g = mcp_tools::ProfileGuard::new(profile);
            mcp_tools::mcp_dispatch_auth(&base, &req, if fwd.is_empty() { None } else { Some(&fwd) })
        }).await
    };
    match resp {
        Ok(Some(v)) => axum::Json(v).into_response(),
        // 通知类（notifications/*）无须应答
        Ok(None) => axum::http::StatusCode::ACCEPTED.into_response(),
        Err(e) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            axum::Json(serde_json::json!({"error": e.to_string()}))).into_response(),
    }
}

/// streamable HTTP 无状态实现：不提供 GET SSE 通道，客户端回落 POST-only
pub(crate) async fn mcp_get_reject() -> axum::http::StatusCode {
    axum::http::StatusCode::METHOD_NOT_ALLOWED
}

// ── BE-CONN-01：连接中心（instances/capabilities/events 三表 + 状态机 + doctor）──
pub(crate) async fn integrations_api() -> Json<serde_json::Value> {
    let Ok(conn) = kconn_or_err() else {
        return Json(serde_json::json!({"error": "kernel.db 不可用"}));
    };
    init_integration_schema(&conn);
    let instances = integrations_refresh(&conn);
    let mut capabilities = vec![];
    if let Ok(mut st) = conn.prepare("SELECT instance_id,capability,enabled FROM integration_capabilities ORDER BY instance_id") {
        for r in st.query_map([], |r| Ok(serde_json::json!({
            "instance_id": r.get::<_,String>(0)?, "capability": r.get::<_,String>(1)?,
            "enabled": r.get::<_,i64>(2)? != 0,
        }))).unwrap().flatten() { capabilities.push(r); }
    }
    let mut events = vec![];
    if let Ok(mut st) = conn.prepare(
        "SELECT instance_id,ts,event,detail FROM integration_events ORDER BY id DESC LIMIT 50") {
        for r in st.query_map([], |r| Ok(serde_json::json!({
            "instance_id": r.get::<_,String>(0)?, "ts": r.get::<_,String>(1)?,
            "event": r.get::<_,String>(2)?, "detail": r.get::<_,String>(3)?,
        }))).unwrap().flatten() { events.push(r); }
    }
    Json(serde_json::json!({"instances": instances, "capabilities": capabilities,
        "events": events, "status_contract": [
        "detected", "installed", "connected", "auth_expired", "degraded", "needs_upgrade"]}))
}

pub(crate) async fn integrations_doctor_api() -> Json<serde_json::Value> {
    let Ok(conn) = kconn_or_err() else {
        return Json(serde_json::json!({"error": "kernel.db 不可用"}));
    };
    init_integration_schema(&conn);
    let _ = integrations_refresh(&conn);
    Json(serde_json::json!({"checks": integrations_doctor(&conn)}))
}

// ── ：更新下载站（data/updater 只读；文件名白名单防穿越）──
/// /updater/{file} 文件名白名单（纯函数，便于矩阵测试）。
/// 字符集校验（alnum . _ -）自 起保持不变——防穿越语义零变化：
/// 不含 / 与空串先行拒绝，后缀/清单白名单放行。放行面：
/// 桌面签名包 .tar.gz/.sig、Android APK 与 android-latest.json。
/// WIN2A新增 .zip / .exe——Windows 自验证包与 NSIS 安装包
/// 需经域名通道分发（WIN2A A3 产物，决策 D2），统筹实测两者原被 400 bad file。
pub(crate) fn updater_file_allowed(file: &str) -> bool {
    !file.is_empty()
        && file.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-')
        && (file.ends_with(".tar.gz") || file.ends_with(".sig") || file.ends_with(".apk")
            || file.ends_with(".zip") || file.ends_with(".exe")
            || file == "android-latest.json")
}
pub(crate) async fn updater_latest() -> axum::response::Response {
    use axum::response::IntoResponse;
    match std::fs::read(data_file("updater/latest.json")) {
        Ok(b) => ([(axum::http::header::CONTENT_TYPE, "application/json"),
                    (axum::http::header::CACHE_CONTROL, "no-cache")], b).into_response(),
        Err(_) => (axum::http::StatusCode::NOT_FOUND,
                   axum::Json(serde_json::json!({"error": "尚未发布更新"}))).into_response(),
    }
}
pub(crate) async fn updater_file(
    axum::extract::Path(file): axum::extract::Path<String>,
    headers: axum::http::HeaderMap,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    // 白名单判定收敛到 updater_file_allowed 纯函数（字符集校验不变，防穿越语义零变化）
    if !updater_file_allowed(&file) {
        return (axum::http::StatusCode::BAD_REQUEST, "bad file").into_response();
    }
    match std::fs::read(data_file(&format!("updater/{file}"))) {
        Ok(b) => {
            let content_type = if file.ends_with(".json") { "application/json" }
                else if file.ends_with(".apk") { "application/vnd.android.package-archive" }
                else { "application/octet-stream" };
            let cache_control = if file.ends_with(".json") { "no-cache" } else { "public, max-age=86400" };
            let total = b.len();
            if let Some(range) = headers.get(axum::http::header::RANGE).and_then(|v| v.to_str().ok()) {
                if let Some(spec) = range.strip_prefix("bytes=").filter(|v| !v.contains(',')) {
                    let (start_text, end_text) = spec.split_once('-').unwrap_or(("", ""));
                    let parsed = if start_text.is_empty() {
                        end_text.parse::<usize>().ok().and_then(|suffix| {
                            (suffix > 0 && total > 0).then(|| (total.saturating_sub(suffix.min(total)), total - 1))
                        })
                    } else {
                        start_text.parse::<usize>().ok().and_then(|start| {
                            let end = if end_text.is_empty() { total.checked_sub(1)? } else { end_text.parse::<usize>().ok()?.min(total.checked_sub(1)?) };
                            (start <= end && start < total).then_some((start, end))
                        })
                    };
                    if let Some((start, end)) = parsed {
                        let mut response = (axum::http::StatusCode::PARTIAL_CONTENT, b[start..=end].to_vec()).into_response();
                        let h = response.headers_mut();
                        h.insert(axum::http::header::CONTENT_TYPE, content_type.parse().unwrap());
                        h.insert(axum::http::header::CACHE_CONTROL, cache_control.parse().unwrap());
                        h.insert(axum::http::header::ACCEPT_RANGES, "bytes".parse().unwrap());
                        h.insert(axum::http::header::CONTENT_RANGE, format!("bytes {start}-{end}/{total}").parse().unwrap());
                        return response;
                    }
                    let mut response = axum::http::StatusCode::RANGE_NOT_SATISFIABLE.into_response();
                    response.headers_mut().insert(
                        axum::http::header::CONTENT_RANGE,
                        format!("bytes */{total}").parse().unwrap(),
                    );
                    return response;
                }
            }
            let mut response = b.into_response();
            let h = response.headers_mut();
            h.insert(axum::http::header::CONTENT_TYPE, content_type.parse().unwrap());
            h.insert(axum::http::header::CACHE_CONTROL, cache_control.parse().unwrap());
            h.insert(axum::http::header::ACCEPT_RANGES, "bytes".parse().unwrap());
            response
        },
        Err(_) => (axum::http::StatusCode::NOT_FOUND, "not found").into_response(),
    }
}

// 通用回退：未移植端点返回空对象/数组，页面各 tab 优雅降级
pub(crate) async fn fallback_empty(req: axum::extract::Request) -> axum::response::Response {
    use axum::response::IntoResponse;
    // 未知 /api/* 明确 404，禁止空对象伪成功；页面路径维持原降级
    if req.uri().path().starts_with("/api/") {
        return (axum::http::StatusCode::NOT_FOUND,
                axum::Json(serde_json::json!({"error": "未知端点"}))).into_response();
    }
    axum::Json(serde_json::json!({})).into_response()
}

// ── 端点实现 ──

/// 环境自检（内核世界版）：模型/库/语料/队列逐项真实探测
pub(crate) async fn doctor_api() -> Json<serde_json::Value> {
    let mut checks = vec![];
    let mut ok = true;
    let mut item = |passed: bool, msg: String| {
        if !passed { ok = false; }
        checks.push(serde_json::json!({"ok": passed, "msg": msg}));
    };
    // 嵌入模型
    let gguf = gguf_path();
    match std::fs::metadata(&gguf) {
        Ok(m) => item(true, format!("嵌入模型 {}（{}MB）", gguf, m.len() / 1048576)),
        Err(_) => item(false, format!("嵌入模型缺失：{gguf}")),
    }
    // kernel.db 各表计数
    match Connection::open(&kernel_db()) {
        Ok(c) => {
            for (t, label) in [("memories", "L1 记忆（镜像）"), ("chunks", "L0 语料块"),
                               ("entities", "L2 实体"), ("kg_relations", "图谱关系")] {
                match c.query_row(&format!("SELECT COUNT(*) FROM {t}"), [], |r| r.get::<_, i64>(0)) {
                    Ok(n) => item(n > 0, format!("{label}：{n}")),
                    Err(e) => item(false, format!("{label}读取失败：{e}")),
                }
            }
        }
        Err(e) => item(false, format!("kernel.db 打开失败：{e}")),
    }
    // memory.db（运行库）
    match mem_db().query_row("SELECT COUNT(*) FROM memories WHERE status='active'", [], |r| r.get::<_, i64>(0)) {
        Ok(n) => item(true, format!("memory.db 活跃记忆：{n}")),
        Err(e) => item(false, format!("memory.db 读取失败：{e}")),
    }
    // 语料 inbox（与 memhealth::corpus_inbox_dir 单源一致）
    let inbox = crate::memhealth::corpus_inbox_dir();
    let n = std::fs::read_dir(&inbox).map(|rd| rd.flatten()
        .filter(|e| e.path().extension().map(|x| x == "md").unwrap_or(false)).count())
        .unwrap_or(0);
    item(n > 0, format!("语料 inbox：{n} 个文件"));
    // 云脑配置
    item(std::path::Path::new(&data_file("llm.json")).exists(), "云脑配置 llm.json".to_string());
    // Wiki
    item(!wiki_list().is_empty(), format!("Wiki 页：{}", wiki_list().len()));
    Json(serde_json::json!({"ok": ok, "checks": checks}))
}

/// 待回顾队列：重要性随时间衰减（半衰期 90 天），跌破 0.30 入队（对齐 旧版实现）
/// 闲置基准：COALESCE(last_accessed_at, created_at)——被检索持续命中的记忆自然续命
/// 持续命中的记忆自然续命，高频有用记忆不再与死记忆同速衰减（last_confirmed 人工确认续命优先级不变）
pub(crate) async fn review_queue_api(axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>) -> Json<serde_json::Value> {
    let limit: usize = q.get("limit").and_then(|v| v.parse().ok()).unwrap_or(10);
    let conn = mem_db();
    let mut st = match conn.prepare(
        "SELECT id,title,type,importance,created_at,last_confirmed,COALESCE(last_accessed_at,'') FROM memories WHERE status='active'") {
        Ok(s) => s, Err(e) => return Json(serde_json::json!({"error": e.to_string()})),
    };
    let now = chrono::Utc::now();
    let mut out: Vec<serde_json::Value> = st.query_map([], |r| {
        Ok(serde_json::json!({
            "id": r.get::<_,String>(0)?, "title": r.get::<_,String>(1)?,
            "type": r.get::<_,String>(2)?, "importance": r.get::<_,f64>(3)?,
            "created_at": r.get::<_,String>(4)?,
            "last_confirmed": r.get::<_,Option<String>>(5)?,
            "last_accessed_at": r.get::<_,String>(6)?,
        }))
    }).unwrap().flatten().filter_map(|m| {
        let imp = m["importance"].as_f64().unwrap_or(0.5);
        // 闲置基准：人工确认 > 最近命中 > 创建时间（COALESCE 语义，空串视同 NULL）
        let refr = idle_refr(m["last_confirmed"].as_str().unwrap_or(""),
            m["last_accessed_at"].as_str().unwrap_or(""),
            m["created_at"].as_str().unwrap_or(""));
        // 运行库时间戳两种形态并存：RFC3339（forget 系）与裸 naive（remember 系），统一按 UTC 处理
        let days = chrono::DateTime::parse_from_rfc3339(&refr).map(|t| t.with_timezone(&chrono::Utc))
            .or_else(|_| chrono::NaiveDateTime::parse_from_str(&refr, "%Y-%m-%d %H:%M:%S")
                .map(|t| t.and_utc()))
            .or_else(|_| chrono::NaiveDateTime::parse_from_str(&refr, "%Y-%m-%dT%H:%M:%S")
                .map(|t| t.and_utc()))
            .map(|t| (now - t).num_seconds().max(0) as f64 / 86400.0)
            .unwrap_or(0.0);
        let decayed = imp * 0.5f64.powf(days / 90.0);
        (decayed < 0.30).then(|| {
            let mut m = m.clone();
            m["decayed"] = serde_json::json!((decayed * 1000.0).round() / 1000.0);
            m
        })
    }).collect();
    out.sort_by(|a, b| a["decayed"].as_f64().partial_cmp(&b["decayed"].as_f64()).unwrap_or(std::cmp::Ordering::Equal));
    out.truncate(limit);
    Json(serde_json::Value::Array(out))
}

/// 回顾确认：keep=true 刷新 last_confirmed（续命）；false 归档（对齐 confirm_review）
pub(crate) async fn review_confirm_api(Json(body): Json<serde_json::Value>) -> Json<serde_json::Value> {
    let id = body["id"].as_str().unwrap_or_default().to_string();
    let keep = body["keep"].as_bool().unwrap_or(true);
    if id.is_empty() { return Json(serde_json::json!({"error": "id 必填"})); }
    // 写段整体迁 spawn_blocking。写路径：memory.db
    // UPDATE（keep 续命/归档）→ 归档分支同步 kernel 镜像 → 审计 SELECT+audit——均为
    // 同步阻塞库操作，整体入闭包；id/keep 参数校验留闭包外。响应形状零变化。
    let v = tokio::task::spawn_blocking(move || -> serde_json::Value {
        let conn = mem_db();
        let now = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S+00:00").to_string();
        let n = if keep {
            conn.execute("UPDATE memories SET last_confirmed=? WHERE id=?", [&now as &dyn rusqlite::ToSql, &id])
        } else {
            conn.execute("UPDATE memories SET status='archived' WHERE id=?", [&id as &dyn rusqlite::ToSql])
            // 归档不同步镜像=已归档记忆仍被向量召回（ 同款）。
            // 镜像写失败必须留痕——静默失败恰在失败时复活重复写入。
            .map(|n| {
                if n > 0 {
                    match Connection::open(kernel_db())
                        .and_then(|kc| kc.execute("UPDATE memories SET status='archived' WHERE id=?", [&id]).map(|_| ())) {
                        Ok(()) => {}
                        Err(e) => log_event("warn", "mirror", &format!("review_confirm 归档镜像同步失败（检索仍会命中，待 refresh 兜底）: {e}")),
                    }
                }
                n
            })
        };
        // 回归补漏：review_confirm 归档/续命路径此前无审计（health 面有、本路径漏）
        if let Ok(_) = n {
            if let Ok(title) = conn.query_row("SELECT title FROM memories WHERE id=?", [&id], |r| r.get::<_, String>(0)) {
                let t60: String = title.chars().take(60).collect();
                let action = if keep { "memory.review_keep" } else { "memory.archive" };
                audit(action, &id, &serde_json::json!({"title": t60, "via": "review_confirm"}).to_string());
            }
        }
        match n {
            Ok(0) => serde_json::json!({"ok": false, "error": "记忆不存在"}),
            Ok(_) => serde_json::json!({"ok": true, "id": id, "keep": keep}),
            Err(e) => serde_json::json!({"ok": false, "error": e.to_string()}),
        }
    }).await
    .unwrap_or_else(|e| serde_json::json!({"ok": false, "error": format!("回顾确认工作线程异常: {e}")}));
    Json(v)
}

/// Export a self-contained, redacted, read-only SQLite knowledge capsule scoped to `space`.
pub(crate) fn export_space_capsule_to_file(
    kconn: &Connection,
    mconn: &Connection,
    space: &str,
    out_path: &Path,
) -> Result<serde_json::Value, String> {
    let sp = space.trim();
    if sp.is_empty() {
        return Err("space is required".to_string());
    }
    let has_table = |conn: &Connection, table: &str| -> bool {
        conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
            [table],
            |r| r.get::<_, i64>(0),
        )
        .unwrap_or(0)
            > 0
    };
    let table_has_col = |conn: &Connection, table: &str, col: &str| -> bool {
        conn.query_row(
            &format!("SELECT COUNT(*) FROM pragma_table_info('{table}') WHERE name=?1"),
            [col],
            |r| r.get::<_, i64>(0),
        )
        .unwrap_or(0)
            > 0
    };

    if let Some(parent) = out_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|e| format!("create capsule parent dir failed: {e}"))?;
        }
    }
    let tmp_path = std::path::PathBuf::from(unique_tmp_name(&out_path.display().to_string()));
    let res = (|| -> Result<serde_json::Value, String> {
        let cap = Connection::open(&tmp_path).map_err(|e| format!("create capsule db failed: {e}"))?;
        cap.execute_batch(
            "CREATE TABLE capsule_meta(key TEXT PRIMARY KEY, value TEXT);
             CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
               importance REAL, labels TEXT, created_at TEXT, space_id TEXT);
             CREATE TABLE chunks(id INTEGER PRIMARY KEY, file TEXT, section TEXT, type TEXT,
               date TEXT, text TEXT, space_id TEXT);
             CREATE TABLE kg_entities(name TEXT PRIMARY KEY, type TEXT, desc TEXT, space_id TEXT);
             CREATE TABLE kg_relations(a TEXT, b TEXT, type TEXT, source TEXT, weight REAL,
               valid_from TEXT, invalid_at TEXT);",
        )
        .map_err(|e| format!("init capsule schema failed: {e}"))?;

        let now = now_utc();
        cap.execute(
            "INSERT INTO capsule_meta(key, value) VALUES ('space', ?1), ('exported_at', ?2), ('format', 'shutong-capsule-v1')",
            rusqlite::params![sp, now],
        )
        .map_err(|e| e.to_string())?;

        let mut mem_cnt = 0usize;
        if has_table(mconn, "memories") {
            let mem_where = if table_has_col(mconn, "memories", "space_id") {
                "WHERE status='active' AND COALESCE(space_id,'default')=?1"
            } else {
                "WHERE status='active' AND 'default'=?1"
            };
            let mem_sql = format!(
                "SELECT id, COALESCE(title,''), COALESCE(content,''), COALESCE(type,'fact'),
                        COALESCE(importance,0.5), COALESCE(labels,''), COALESCE(created_at,'')
                 FROM memories {mem_where}"
            );
            let mut st = mconn.prepare(&mem_sql).map_err(|e| format!("prepare capsule memories failed: {e}"))?;
            let rows = st
                .query_map([sp], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, f64>(4)?,
                        r.get::<_, String>(5)?,
                        r.get::<_, String>(6)?,
                    ))
                })
                .map_err(|e| format!("query capsule memories failed: {e}"))?;
            for row in rows {
                let row = row.map_err(|e| format!("read capsule memory row failed: {e}"))?;
                let title_red = crate::session_index::redact_session_text(&row.1);
                let content_red = crate::session_index::redact_session_text(&row.2);
                cap.execute(
                    "INSERT INTO memories(id,title,content,type,importance,labels,created_at,space_id)
                     VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
                    rusqlite::params![row.0, title_red, content_red, row.3, row.4, row.5, row.6, sp],
                )
                .map_err(|e| e.to_string())?;
                mem_cnt += 1;
            }
        }

        let mut chunk_cnt = 0usize;
        if has_table(kconn, "chunks") {
            let chunk_where = if table_has_col(kconn, "chunks", "space_id") {
                "WHERE COALESCE(space_id,'default')=?1"
            } else {
                "WHERE 'default'=?1"
            };
            let chunk_sql = format!(
                "SELECT id, COALESCE(file,''), COALESCE(section,''), COALESCE(type,''),
                        COALESCE(date,''), COALESCE(text,'')
                 FROM chunks {chunk_where}"
            );
            let mut st = kconn.prepare(&chunk_sql).map_err(|e| format!("prepare capsule chunks failed: {e}"))?;
            let rows = st
                .query_map([sp], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, String>(5)?,
                    ))
                })
                .map_err(|e| format!("query capsule chunks failed: {e}"))?;
            for row in rows {
                let row = row.map_err(|e| format!("read capsule chunk row failed: {e}"))?;
                let text_red = crate::session_index::redact_session_text(&row.5);
                cap.execute(
                    "INSERT INTO chunks(id,file,section,type,date,text,space_id)
                     VALUES(?1,?2,?3,?4,?5,?6,?7)",
                    rusqlite::params![row.0, row.1, row.2, row.3, row.4, text_red, sp],
                )
                .map_err(|e| e.to_string())?;
                chunk_cnt += 1;
            }
        }

        let mut ent_cnt = 0usize;
        let mut space_entities = std::collections::HashSet::new();
        if has_table(kconn, "kg_entities") {
            let desc_expr = if table_has_col(kconn, "kg_entities", "desc") { "COALESCE(desc,'')" } else { "''" };
            let space_cond = if table_has_col(kconn, "kg_entities", "space_id") {
                "COALESCE(space_id,'default')=?1"
            } else {
                "'default'=?1"
            };
            let arch_cond = if table_has_col(kconn, "kg_entities", "archived") {
                " AND COALESCE(archived,0)=0"
            } else {
                ""
            };
            let ent_sql = format!(
                "SELECT name, COALESCE(type,''), {desc_expr} FROM kg_entities WHERE {space_cond}{arch_cond}"
            );
            let mut st = kconn.prepare(&ent_sql).map_err(|e| format!("prepare capsule entities failed: {e}"))?;
            let rows = st
                .query_map([sp], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
                })
                .map_err(|e| format!("query capsule entities failed: {e}"))?;
            for row in rows {
                let row = row.map_err(|e| format!("read capsule entity row failed: {e}"))?;
                let desc_red = crate::session_index::redact_session_text(&row.2);
                space_entities.insert(row.0.clone());
                cap.execute(
                    "INSERT OR IGNORE INTO kg_entities(name,type,desc,space_id) VALUES(?1,?2,?3,?4)",
                    rusqlite::params![row.0, row.1, desc_red, sp],
                )
                .map_err(|e| e.to_string())?;
                ent_cnt += 1;
            }
        }

        let mut rel_cnt = 0usize;
        if has_table(kconn, "kg_relations") && !space_entities.is_empty() {
            let vf_expr = if table_has_col(kconn, "kg_relations", "valid_from") {
                "COALESCE(valid_from,'')"
            } else {
                "''"
            };
            let ia_expr = if table_has_col(kconn, "kg_relations", "invalid_at") {
                "COALESCE(invalid_at,'')"
            } else {
                "''"
            };
            let rel_sql = format!(
                "SELECT a, b, COALESCE(type,''), COALESCE(source,''), COALESCE(weight,1.0), {vf_expr}, {ia_expr}
                 FROM kg_relations"
            );
            let mut st = kconn.prepare(&rel_sql).map_err(|e| format!("prepare capsule relations failed: {e}"))?;
            let rows = st
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, f64>(4)?,
                        r.get::<_, String>(5)?,
                        r.get::<_, String>(6)?,
                    ))
                })
                .map_err(|e| format!("query capsule relations failed: {e}"))?;
            for row in rows {
                let row = row.map_err(|e| format!("read capsule relation row failed: {e}"))?;
                if !space_entities.contains(&row.0) || !space_entities.contains(&row.1) {
                    continue;
                }
                let src_red = crate::session_index::redact_session_text(&row.3);
                cap.execute(
                    "INSERT INTO kg_relations(a,b,type,source,weight,valid_from,invalid_at)
                     VALUES(?1,?2,?3,?4,?5,?6,?7)",
                    rusqlite::params![row.0, row.1, row.2, src_red, row.4, row.5, row.6],
                )
                .map_err(|e| e.to_string())?;
                rel_cnt += 1;
            }
        }

        drop(cap);
        std::fs::rename(&tmp_path, out_path).map_err(|e| format!("finalize capsule file failed: {e}"))?;
        Ok(serde_json::json!({
            "ok": true,
            "space": sp,
            "out": out_path.display().to_string(),
            "counts": {
                "memories": mem_cnt,
                "chunks": chunk_cnt,
                "entities": ent_cnt,
                "relations": rel_cnt,
            }
        }))
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp_path);
    }
    res
}

/// `POST /api/v2/export/capsule`: Owner/local-only endpoint to export a single-file redacted Space capsule.
pub(crate) async fn export_capsule_api(
    headers: axum::http::HeaderMap,
    uri: axum::http::Uri,
    Json(body): Json<serde_json::Value>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    if identity_principal_of(&headers, &uri).is_some() {
        return (
            axum::http::StatusCode::FORBIDDEN,
            Json(serde_json::json!({"ok": false, "error": "capsule export is owner/local-only"})),
        )
            .into_response();
    }
    let space = body["space"].as_str().unwrap_or("default").trim().to_string();
    if space.is_empty()
        || space.contains('/')
        || space.contains('\\')
        || space.contains("..")
        || space.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return (
            axum::http::StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"ok": false, "error": "invalid space name"})),
        )
            .into_response();
    }
    let out_raw = body["out"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("./shutong-capsule-{space}.db"));
    if out_raw.contains("..") {
        return (
            axum::http::StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"ok": false, "error": "invalid output path"})),
        )
            .into_response();
    }
    let res = tokio::task::spawn_blocking(move || -> Result<serde_json::Value, String> {
        let k = kconn_or_err()?;
        let m = mem_db();
        export_space_capsule_to_file(&k, &m, &space, Path::new(&out_raw))
    })
    .await;
    match res {
        Ok(Ok(v)) => (axum::http::StatusCode::OK, Json(v)).into_response(),
        Ok(Err(e)) => (
            axum::http::StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"ok": false, "error": e})),
        )
            .into_response(),
        Err(e) => (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"ok": false, "error": format!("capsule worker error: {e}")})),
        )
            .into_response(),
    }
}

/// 全量导出（JSONL 逐类型；zip 与 parquet 快照走旧导出脚本）
pub(crate) async fn export_api(Json(body): Json<serde_json::Value>) -> Json<serde_json::Value> {
    let out_dir = body["out"].as_str().unwrap_or("./shutong-export");
    let types = body["types"].as_str().unwrap_or("all");
    // 补 spaces/links/skills——回灌不再孤儿。links/skills 只在 memory.db；
    // spaces 双库都有（kernel 侧仅 id/name/created_at 的同步缓存），按归属取 memory.db
    // 侧（真相源，含 sharing 列，spaces_create/list 均以该侧为准）。
    const ALL: &[&str] = &["memories", "chunks", "entities", "crystals", "wiki", "artifacts",
                           "spaces", "links", "skills"];
    let want: Vec<&str> = if types == "all" { ALL.to_vec() } else { types.split(',').map(|s| s.trim()).collect() };
    if let Some(u) = want.iter().find(|t| !ALL.contains(t)) {
        return Json(serde_json::json!({"error": format!("未知类型：{u}，可选 {}", ALL.join("/"))}));
    }
    if let Err(e) = std::fs::create_dir_all(out_dir) {
        return Json(serde_json::json!({"error": format!("建目录失败：{e}")}));
    }
    // 通用整表导出（Blob 列跳过并计数）。：先写 .tmp，flush 后 rename 正名——
    // 中断/失败不留半截 jsonl 冒充完整导出；行级解码错误不再静默滤掉，按条数返回。
    fn dump_table(conn: &Connection, table: &str, path: &std::path::Path) -> Result<(usize, usize), String> {
        // tmp 唯一名——多表导出串行循环+可能双实例并发导出，固定名互踩会让
        // 失败清理误删他人 tmp；唯一名后清理只清自己的
        let tmp = std::path::PathBuf::from(unique_tmp_name(&path.display().to_string()));
        use std::io::Write;
        let res = (|| -> Result<(usize, usize), String> {
            let mut st = conn.prepare(&format!("SELECT * FROM {table}")).map_err(|e| e.to_string())?;
            let cols: Vec<String> = st.column_names().iter().map(|s| s.to_string()).collect();
            let rows = st.query_map([], |r| {
                let mut m = serde_json::Map::new();
                for (i, c) in cols.iter().enumerate() {
                    let v = match r.get_ref(i)? {
                        rusqlite::types::ValueRef::Null => serde_json::Value::Null,
                        rusqlite::types::ValueRef::Integer(x) => serde_json::json!(x),
                        rusqlite::types::ValueRef::Real(x) => serde_json::json!(x),
                        rusqlite::types::ValueRef::Text(x) => serde_json::json!(String::from_utf8_lossy(x)),
                        rusqlite::types::ValueRef::Blob(_) => continue,   // 向量不入导出（重嵌入可再生）
                    };
                    m.insert(c.clone(), v);
                }
                Ok(serde_json::Value::Object(m))
            }).map_err(|e| e.to_string())?;
            let mut f = std::io::BufWriter::new(std::fs::File::create(&tmp).map_err(|e| e.to_string())?);
            let (mut n, mut bad) = (0usize, 0usize);
            for r in rows {
                match r {
                    Ok(v) => { writeln!(f, "{v}").map_err(|e| e.to_string())?; n += 1; }
                    Err(_) => { bad += 1; }   // D2-I8：行级解码失败计数不中断（errors 聚合体现条数）
                }
            }
            f.flush().map_err(|e| e.to_string())?;   // D2-I8：rename 前显式 flush，防半截数据换名
            drop(f);
            std::fs::rename(&tmp, path).map_err(|e| e.to_string())?;
            Ok((n, bad))
        })();
        if res.is_err() { let _ = std::fs::remove_file(&tmp); }   // 失败清 .tmp 残骸
        res
    }
    let kconn = Connection::open(&kernel_db()).map_err(|e| e.to_string());
    let mconn = std::panic::catch_unwind(mem_db).ok();
    let mut counts = serde_json::Map::new();
    let mut errors = vec![];
    for t in &want {
        let r: Result<(usize, usize), String> = match *t {
            "memories" => mconn.as_ref().ok_or("memory.db 不可达".to_string())
                .and_then(|c| dump_table(c, "memories", &std::path::Path::new(out_dir).join("memories.jsonl"))),
            "crystals" => mconn.as_ref().ok_or("memory.db 不可达".to_string())
                .and_then(|c| dump_table(c, "crystals", &std::path::Path::new(out_dir).join("crystals.jsonl"))),
            "artifacts" => mconn.as_ref().ok_or("memory.db 不可达".to_string())
                .and_then(|c| dump_table(c, "artifacts", &std::path::Path::new(out_dir).join("artifacts.jsonl"))),
            // spaces/links/skills 归属 memory.db（spaces 双库取真相源侧，见 ALL 注释）
            "spaces" => mconn.as_ref().ok_or("memory.db 不可达".to_string())
                .and_then(|c| dump_table(c, "spaces", &std::path::Path::new(out_dir).join("spaces.jsonl"))),
            "links" => mconn.as_ref().ok_or("memory.db 不可达".to_string())
                .and_then(|c| dump_table(c, "links", &std::path::Path::new(out_dir).join("links.jsonl"))),
            "skills" => mconn.as_ref().ok_or("memory.db 不可达".to_string())
                .and_then(|c| dump_table(c, "skills", &std::path::Path::new(out_dir).join("skills.jsonl"))),
            "chunks" => kconn.as_ref().map_err(|e| e.clone())
                .and_then(|c| dump_table(c, "chunks", &std::path::Path::new(out_dir).join("chunks.jsonl"))),
            "entities" => kconn.as_ref().map_err(|e| e.clone()).and_then(|c| {
                let (a, abad) = dump_table(c, "kg_entities", &std::path::Path::new(out_dir).join("kg_entities.jsonl"))?;
                let (b, bbad) = dump_table(c, "kg_relations", &std::path::Path::new(out_dir).join("kg_relations.jsonl"))?;
                counts.insert("kg_relations".into(), serde_json::json!(b));
                if bbad > 0 { errors.push(format!("entities/kg_relations: {bbad} 行解码失败跳过")); }
                Ok((a, abad))
            }),
            "wiki" => (|| -> Result<usize, String> {
                let mut n = 0;
                let wdir = std::path::Path::new(out_dir).join("wiki");
                std::fs::create_dir_all(&wdir).map_err(|e| e.to_string())?;
                for sub in ["wiki", "wiki/topics"] {
                    if let Ok(rd) = std::fs::read_dir(data_file(sub)) {
                        for e in rd.flatten() {
                            let p = e.path();
                            if p.extension().map(|x| x == "md").unwrap_or(false) {
                                let dst = if sub == "wiki" { wdir.clone() } else { wdir.join("topics") };
                                std::fs::create_dir_all(&dst).map_err(|e| e.to_string())?;
                                if std::fs::copy(&p, dst.join(p.file_name().unwrap_or_default())).is_ok() { n += 1; }
                            }
                        }
                    }
                }
                Ok(n)
            })().map(|n| (n, 0)),
            _ => Ok((0, 0)),
        };
        match r {
            Ok((n, bad)) => {
                counts.insert(t.to_string(), serde_json::json!(n));
                if bad > 0 {
                    // 行级解码错误计入 errors 聚合（响应可数，不静默丢行）
                    errors.push(format!("{t}: {bad} 行解码失败跳过"));
                    log_event("warn", "export", &format!("{t}: {bad} 行解码失败跳过"));
                }
            }
            Err(e) => errors.push(format!("{t}: {e}")),
        }
    }
    let manifest = serde_json::json!({"exported_at": chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S+00:00").to_string(),
        "types": want, "counts": counts, "errors": errors,
        // 其余表有意排除——outbox/sync_inbox/sync_meta（同步运行态）、ingest_errors/
        // kg_failed（错误台账）、memory_archive/skill_proposals（流程中间态）、队列/审计/
        // 凭证等运行面均不入导出包；全库回灌走 backup_restore 快照，端间同步走 sync 通道，
        // 导出包只承担知识数据搬家。
        "excluded_tables": ["outbox", "sync_inbox", "sync_meta", "ingest_errors", "kg_failed",
                            "memory_archive", "skill_proposals", "队列/审计/凭证等非知识表"],
        "note": "zip/parquet 快照留 Python exporter"});
    std::fs::write(std::path::Path::new(out_dir).join("manifest.json"),
        serde_json::to_string_pretty(&manifest).unwrap_or_default()).ok();
    Json(manifest)
}

/// Wiki 批量候选：高频实体（滤 SHA/工单/单字，对齐 wiki.top_entities）
pub(crate) async fn wiki_top_entities_api(axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>) -> Json<serde_json::Value> {
    // n 钳制 [1,100]——未钳制时超大 n 直进 SQL LIMIT 且 n*4 拉浅候选池（乘法随入参膨胀）
    let n: usize = q.get("n").and_then(|v| v.parse().ok()).unwrap_or(15).clamp(1, 100);
    let conn = match Connection::open(&kernel_db()) {
        Ok(c) => c, Err(e) => return Json(serde_json::json!({"error": e.to_string()})),
    };
    let mut st = match conn.prepare("SELECT name,count FROM entities ORDER BY count DESC LIMIT ?") {
        Ok(s) => s, Err(e) => return Json(serde_json::json!({"error": e.to_string()})),
    };
    let sha = regex::Regex::new(r"^[0-9a-f]{7,40}$").unwrap();
    let out: Vec<serde_json::Value> = st.query_map([rusqlite::types::Value::from(n as i64 * 4)], |r| {
        Ok((r.get::<_,String>(0)?, r.get::<_,i64>(1)?))
    }).unwrap().flatten()
      .filter(|(name, _)| name.chars().count() >= 2 && !name.starts_with("工单") && !sha.is_match(name))
      .take(n)
      .map(|(name, cnt)| serde_json::json!({"name": name, "count": cnt}))
      .collect();
    Json(serde_json::Value::Array(out))
}


// ═══ ：fs_find 走查负例收口——op=find 的 type/mentions 守卫 ═══
// 回归场景：find?type=entity 不带 mentions 原静默空
// （实体分支按提及词匹配，mentions 空整支短路）；find?type=foo 非法值原静默空
// （want 闭包永不命中）。两类「合法-looking 查询拿空结果」均无诊断价值，改 400 可指导。
#[cfg(test)]
mod c1_fs_guard_tests {
    use super::*;

    /// 异步并发约束：ST_HOME 夹具持锁全程 + Drop 清临时目录（票 H 改粘性口径：不摘 env）
    struct C1FsEnv {
        _g: std::sync::MutexGuard<'static, ()>,
        dir: std::path::PathBuf,
    }
    fn fx(tag: &str) -> C1FsEnv {
        let lock = crate::rules_api::ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_c1fs_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        C1FsEnv { _g: lock, dir }
    }
    impl Drop for C1FsEnv {
        fn drop(&mut self) {
            // 票 H · X2 教训：Drop 内摘 ST_HOME 开「未钉窗口」，并行无锁测试经
            // log_event→data_root 撞 G6 守卫 panic（rules_api t3 观测表明）；
            // 下一夹具自会重钉（R4Env 粘性口径）
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
    async fn body_of(r: axum::response::Response) -> (axum::http::StatusCode, serde_json::Value) {
        let status = r.status();
        let v = serde_json::from_slice(
            &axum::body::to_bytes(r.into_body(), usize::MAX).await.unwrap()).unwrap();
        (status, v)
    }
    fn q(pairs: &[(&str, &str)]) -> axum::extract::Query<std::collections::HashMap<String, String>> {
        axum::extract::Query(pairs.iter()
            .map(|(k, v)| (k.to_string(), v.to_string())).collect())
    }

    /// find?type=entity 无 mentions → 400（文案须指路：配 mentions 或 op=ls 浏览实体）
    #[tokio::test]
    async fn c1_fs_find_entity_requires_mentions() {
        let _e = fx("em");
        let (st, v) = body_of(fs_api(q(&[("op", "find"), ("type", "entity")])).await).await;
        assert_eq!(st, axum::http::StatusCode::BAD_REQUEST, "{v}");
        let err = v["error"].as_str().unwrap_or("");
        assert!(err.contains("mentions"), "须点名缺 mentions: {v}");
        assert!(err.contains("/entities"), "须指路 op=ls path=/entities: {v}");
    }

    /// find?type=foo（白名单外）→ 400（mode/kind 白名单同款文案）
    #[tokio::test]
    async fn c1_fs_find_invalid_type_rejected() {
        let _e = fx("ft");
        let (st, v) = body_of(fs_api(q(&[("op", "find"), ("type", "foo")])).await).await;
        assert_eq!(st, axum::http::StatusCode::BAD_REQUEST, "{v}");
        assert!(v["error"].as_str().unwrap_or("").contains("type 只接受"), "{v}");
    }

    /// 守卫不拦合法路径：type=memory 正常出结果（type 缺省全桶不拦——usage 指引形态）
    #[tokio::test]
    async fn c1_fs_find_memory_type_still_works() {
        let e = fx("mw");
        let m = Connection::open(e.dir.join("memory.db")).unwrap();
        m.execute_batch("CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT,
            labels TEXT DEFAULT '', created_at TEXT DEFAULT '', status TEXT DEFAULT 'active');").unwrap();
        m.execute("INSERT INTO memories(id,title,content) VALUES('m1','标题甲','正文提及X')", []).unwrap();
        let (st, v) = body_of(fs_api(q(&[("op", "find"), ("type", "memory")])).await).await;
        assert_eq!(st, axum::http::StatusCode::OK, "{v}");
        assert_eq!(v["count"].as_i64().unwrap_or(0), 1, "{v}");
        // type 缺省（全桶）不须 mentions——find 无参仍可用（usage 指引形态保留）
        let (st2, v2) = body_of(fs_api(q(&[("op", "find")])).await).await;
        assert_eq!(st2, axum::http::StatusCode::OK, "{v2}");
        assert_eq!(v2["count"].as_i64().unwrap_or(0), 1, "{v2}");
    }
}

// ═══ K：memory_graph 取数排序——importance DESC, rowid DESC ═══
// 背景：原 `SELECT … FROM memories LIMIT 50` 无 ORDER BY（rowid 序=最旧 50 条先进图），
// 「取哪些记忆进图」缺乏语义依据。此处对齐
// memories_list 先例（api_native.rs ORDER BY importance DESC, rowid DESC LIMIT 50）：
// 重要记忆优先入图，同分以新（rowid 大）优先，序确定可复现。evolve_chain（MCP 工具
// 与 CLI evolve chain）同取数面（同端点 GET /api/memory_graph），排序口径自动同频。
#[cfg(test)]
mod k_graph_ordering_tests {
    use super::*;

    /// 异步并发约束：ST_HOME 夹具持锁全程 + Drop 清临时目录（票 H 粘性口径：不摘 env）
    struct KEnv {
        _g: std::sync::MutexGuard<'static, ()>,
        dir: std::path::PathBuf,
    }
    fn fx(tag: &str) -> KEnv {
        let lock = crate::rules_api::ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_kg_{tag}_{}", &uuid_v4()[..8]));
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

    /// importance 高者先进图；同分以新（rowid 大）优先（红=现状 rowid 序，旧行先进图）
    #[tokio::test]
    async fn k_memory_graph_importance_ordering() {
        let e = fx("ord");
        let m = Connection::open(e.dir.join("memory.db")).unwrap();
        m.execute_batch(
            "CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, type TEXT, \
             cognitive_type TEXT, status TEXT, importance REAL);").unwrap();
        // rowid 升序插入：低分旧→同分旧→同分新→高分新——旧实现（无 ORDER BY=rowid 序）
        // 首位是 m_low_old；新口径首位须是 m_high（importance 最高者先进图）
        m.execute("INSERT INTO memories VALUES('m_low_old','低分最旧','fact',NULL,'active',0.1)", []).unwrap();
        m.execute("INSERT INTO memories VALUES('m_tie_old','同分较旧','fact',NULL,'active',0.5)", []).unwrap();
        m.execute("INSERT INTO memories VALUES('m_tie_new','同分较新','fact',NULL,'active',0.5)", []).unwrap();
        m.execute("INSERT INTO memories VALUES('m_high','高分最新','fact',NULL,'active',0.9)", []).unwrap();
        let v = memory_graph_api().await.0;
        let nodes = v["nodes"].as_array().cloned().unwrap_or_default();
        assert_eq!(nodes.len(), 4, "{v}");
        assert_eq!(nodes[0]["id"], serde_json::json!("m_high"),
            "importance 最高者先进图: {v}");
        assert_eq!(nodes[1]["id"], serde_json::json!("m_tie_new"),
            "同分以新（rowid 大）优先——稳定序: {v}");
        assert_eq!(nodes[2]["id"], serde_json::json!("m_tie_old"), "{v}");
        assert_eq!(nodes[3]["id"], serde_json::json!("m_low_old"), "{v}");
        // 响应形状锚：{nodes, edges} 双键保留（消费方 UI Lineage/MCP evolve_chain 同形）
        assert!(v["edges"].is_array(), "edges 键保留: {v}");
    }
}

// ═══ ：sources lib 聚合改「全行皆 lib 才算」 ═══
// 背景：sources_list_api 的 type 聚合用 `MIN(type) … AND type='lib'` 子查询——任一
// lib 行即把整卷标为 lib，与 C2 走查 判型口径（write_document_core 全行
// 皆 lib 才放行覆写）不对偶：病态混合文件（直插/迁移产生的同名 lib+session 行）会
// 混入知识库 tab。改全行皆 lib 才算（COALESCE NULL 视为非 lib，与 F3 守卫同口径）。
#[cfg(test)]
mod w3_sources_lib_gate_tests {
    use super::*;

    /// a①：handler 返回 Response 后的响应体解包助手（状态码断言走 oneshot 红测）
    async fn jbody(r: axum::response::Response) -> serde_json::Value {
        serde_json::from_slice(
            &axum::body::to_bytes(r.into_body(), usize::MAX).await.unwrap()).unwrap()
    }

    /// ST_HOME 夹具持锁全程 + Drop 清临时目录（票 H 粘性口径：不摘 env）；
    /// kernel.db 落 dir/home（sources_list_api 经 kconn_or_err→kernel_db 打开）
    struct W3SrcEnv {
        _g: std::sync::MutexGuard<'static, ()>,
        dir: std::path::PathBuf,
    }
    fn fx(tag: &str) -> W3SrcEnv {
        let lock = crate::rules_api::ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_w3src_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(dir.join("home")).unwrap();
        std::fs::create_dir_all(dir.join("corpus/inbox")).unwrap();
        std::env::set_var("ST_HOME", dir.join("home").to_str().unwrap());
        W3SrcEnv { _g: lock, dir }
    }
    impl Drop for W3SrcEnv {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
    fn q(pairs: &[(&str, &str)]) -> axum::extract::Query<std::collections::HashMap<String, String>> {
        axum::extract::Query(pairs.iter()
            .map(|(k, v)| (k.to_string(), v.to_string())).collect())
    }

    /// W3-③（红=现状任一 lib 行即算 lib 卷，混合文件混入知识库 tab）：
    /// lib=1 过滤后仅全行皆 lib 的卷在列；混合卷 lib 标志=false（C2 F3 同口径）。
    #[tokio::test]
    async fn w3_mixed_type_file_excluded_from_lib_list() {
        let e = fx("mix");
        let conn = Connection::open(e.dir.join("home/kernel.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE chunks(
               id INTEGER PRIMARY KEY, file TEXT, section TEXT, type TEXT, date TEXT,
               text TEXT, vector BLOB, vector_i8 BLOB, origin TEXT NOT NULL DEFAULT 'python',
               alias_tokens TEXT NOT NULL DEFAULT '',
               occurred_start TEXT, occurred_end TEXT);").unwrap();
        conn.execute_batch(
            "INSERT INTO chunks(file,section,type,date,text) VALUES('a-lib.md','s','lib','2026-10-01','全lib卷正文');
             INSERT INTO chunks(file,section,type,date,text) VALUES('b-mixed.md','s1','lib','2026-10-01','混合卷lib行一');
             INSERT INTO chunks(file,section,type,date,text) VALUES('b-mixed.md','s2','lib','2026-10-01','混合卷lib行二');
             INSERT INTO chunks(file,section,type,date,text) VALUES('b-mixed.md','s3','session','2026-10-01','混合卷session行');
             INSERT INTO chunks(file,section,type,date,text) VALUES('c-session.md','s','session','2026-10-01','纯session卷正文');").unwrap();
        drop(conn);
        // 知识库 tab（lib=1）：全 lib 卷在列，混合卷/纯 session 卷不得混入
        // （KB 票签名扩展：headers/uri 为身份分支参数，root 形态空头直过零变化）
        let v = jbody(sources_list_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            q(&[("lib", "1")])).await).await;
        let names: Vec<&str> = v["sources"].as_array().unwrap().iter()
            .map(|s| s["file"].as_str().unwrap_or("")).collect();
        assert!(names.contains(&"a-lib.md"), "全 lib 卷须在知识库列表: {v}");
        assert!(!names.contains(&"b-mixed.md"),
            "混合类型文件（任一非 lib 行）不得算 lib 卷混入知识库 tab: {v}");
        assert!(!names.contains(&"c-session.md"), "纯 session 卷不得混入: {v}");
        // 不过滤视角：混合卷 lib 标志=false（红=现状 true）、纯 lib 卷=true
        let v2 = jbody(sources_list_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            q(&[])).await).await;
        let lib_of = |v: &serde_json::Value, f: &str| v["sources"].as_array().unwrap().iter()
            .find(|s| s["file"] == f).unwrap_or_else(|| panic!("{f} 须在列表: {v}"))["lib"].clone();
        assert_eq!(lib_of(&v2, "a-lib.md"), serde_json::json!(true), "全 lib 卷标志 true: {v2}");
        assert_eq!(lib_of(&v2, "b-mixed.md"), serde_json::json!(false),
            "混合卷 lib 标志须 false（全行皆 lib 才算）: {v2}");
        assert_eq!(lib_of(&v2, "c-session.md"), serde_json::json!(false), "{v2}");
    }

    /// 边界锚：NULL type 行视为非 lib（COALESCE 口径与 C2 F3 守卫对偶）——
    /// 全行 NULL 的文件不算 lib 卷（旧库 NULL type 形态）
    #[tokio::test]
    async fn w3_null_type_rows_not_treated_as_lib() {
        let e = fx("null");
        let conn = Connection::open(e.dir.join("home/kernel.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE chunks(
               id INTEGER PRIMARY KEY, file TEXT, section TEXT, type TEXT, date TEXT,
               text TEXT, vector BLOB, vector_i8 BLOB, origin TEXT NOT NULL DEFAULT 'python',
               alias_tokens TEXT NOT NULL DEFAULT '',
               occurred_start TEXT, occurred_end TEXT);").unwrap();
        conn.execute_batch(
            "INSERT INTO chunks(file,section,type,date,text) VALUES('d-null.md','s',NULL,'2026-10-01','全NULL行正文');").unwrap();
        drop(conn);
        let v = jbody(sources_list_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            q(&[("lib", "1")])).await).await;
        let names: Vec<&str> = v["sources"].as_array().unwrap().iter()
            .map(|s| s["file"].as_str().unwrap_or("")).collect();
        assert!(!names.contains(&"d-null.md"), "全 NULL type 文件不得算 lib 卷: {v}");
    }
}

// ═══ KB：知识库卷浏览按空间开放（清单 lib=1 + 全文，两 strict 空间 alpha/beta）═══
// 口径（已确认）：卷归属 = 其全部 chunks 行空间集合——清单仅「全行皆 lib 且空间
// 集合 ⊆ 授权集」可见；身份不带 lib=1 拒（语料原料维持 身份不可见定性）；
// 无块孤儿卷（inbox 有文件无 chunks）身份不可见/拒（无空间归属证据，保守口径）；
// 病态同名跨空间卷不可见；root/本机零变化（四锚）。
// 红证据：白名单面红=auth.rs identity_api_allowlist_matrix（HEAD 现状 GET /api/v2/
// sources 与 /{file} 均 false → middleware 403，此处放行）；本模块为签名扩展后的
// 新行为测试（绿=放行+空间过滤生效），HEAD 旧签名无身份参数不可编译属预期。
#[cfg(test)]
mod kb_sources_identity_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    /// ST_HOME 夹具持锁全程 + Drop 清临时目录（票 H 粘性口径：不摘 env）；
    /// kernel.db 落 home/（含 space_id 列全 schema），身份 key（kbed/editor/
    /// spaces=[alpha]，明文 key）——beta 为他空间秘密域
    struct KbEnv {
        _g: std::sync::MutexGuard<'static, ()>,
        dir: std::path::PathBuf,
    }
    fn fx(tag: &str) -> KbEnv {
        let lock = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_kbsrc_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(dir.join("home")).unwrap();
        std::fs::create_dir_all(dir.join("corpus/inbox")).unwrap();
        std::env::set_var("ST_HOME", dir.join("home").to_str().unwrap());
        std::fs::write(dir.join("home/remote_access.json"),
            r#"{"enabled":true,"users":{"kbed":{"key":"k_kb_ed","role":"editor","spaces":["alpha"],"enabled":true}}}"#
        ).unwrap();
        let conn = Connection::open(dir.join("home/kernel.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE chunks(
               id INTEGER PRIMARY KEY, file TEXT, section TEXT, type TEXT, date TEXT,
               text TEXT, vector BLOB, vector_i8 BLOB, origin TEXT NOT NULL DEFAULT 'python',
               alias_tokens TEXT NOT NULL DEFAULT '', occurred_start TEXT, occurred_end TEXT,
               space_id TEXT NOT NULL DEFAULT 'default');
             CREATE TABLE ingest_ledger(file TEXT PRIMARY KEY, sig TEXT, updated_at TEXT);
             CREATE TABLE ingest_errors(file TEXT PRIMARY KEY, error TEXT NOT NULL, ts TEXT NOT NULL);").unwrap();
        // 两 strict 空间造数：alpha 授权域（正当 lib 卷 + 混合卷）、beta 他空间秘密卷、
        // 跨空间病态卷（同名 alpha+beta 行）、beta 语料原料卷（非 lib）、无块孤儿卷
        conn.execute_batch(
            "INSERT INTO chunks(file,section,type,date,text,space_id) VALUES
               ('alpha-lib.md','s1','lib','2026-10-01','ALPHA 卷正文块一','alpha'),
               ('alpha-lib.md','s2','lib','2026-10-01','ALPHA 卷正文块二','alpha'),
               ('beta-lib.md','s1','lib','2026-10-01','BETA-SECRET-LIB 正文','beta'),
               ('cross-lib.md','s1','lib','2026-10-01','跨空间行 alpha','alpha'),
               ('cross-lib.md','s2','lib','2026-10-01','跨空间行 beta','beta'),
               ('mixed-alpha.md','s1','lib','2026-10-01','混合卷 lib 行','alpha'),
               ('mixed-alpha.md','s2','session','2026-10-01','混合卷 session 行','alpha'),
               ('beta-corpus.md','s1','session','2026-10-01','beta 语料原料正文','beta');").unwrap();
        drop(conn);
        // inbox 源文件（含秘密标记供泄漏断言；orphan-lib.md 无 chunks 行=孤儿卷）
        for (name, body) in [
            ("alpha-lib.md", "# alpha 卷\nALPHA 卷正文（可读）"),
            ("beta-lib.md", "# beta 卷\nBETA-SECRET-LIB 正文"),
            ("cross-lib.md", "# 跨空间卷\n跨空间 alpha/beta 行"),
            ("mixed-alpha.md", "# 混合卷\nlib+session 混合"),
            ("orphan-lib.md", "# 孤儿卷\n未入库无块"),
            ("beta-corpus.md", "# beta 语料\nbeta 语料原料正文"),
        ] { std::fs::write(dir.join("corpus/inbox").join(name), body).unwrap(); }
        KbEnv { _g: lock, dir }
    }
    impl Drop for KbEnv {
        fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.dir); }
    }
    fn q(pairs: &[(&str, &str)]) -> axum::extract::Query<std::collections::HashMap<String, String>> {
        axum::extract::Query(pairs.iter()
            .map(|(k, v)| (k.to_string(), v.to_string())).collect())
    }
    fn id_headers() -> axum::http::HeaderMap {
        let mut h = axum::http::HeaderMap::new();
        h.insert("x-shutong-key", axum::http::HeaderValue::from_static("k_kb_ed"));
        h
    }
    fn names_of(v: &serde_json::Value) -> Vec<&str> {
        v["sources"].as_array().map(|arr| arr.iter()
            .map(|s| s["file"].as_str().unwrap_or("")).collect()).unwrap_or_default()
    }
    /// a①：handler 返回 Response 后的响应体解包助手（状态码断言走 oneshot 红测）
    async fn jbody(r: axum::response::Response) -> serde_json::Value {
        serde_json::from_slice(
            &axum::body::to_bytes(r.into_body(), usize::MAX).await.unwrap()).unwrap()
    }

    async fn detail_body(r: axum::response::Response) -> (axum::http::StatusCode, serde_json::Value) {
        let st = r.status();
        let v = serde_json::from_slice(
            &axum::body::to_bytes(r.into_body(), usize::MAX).await.unwrap()).unwrap();
        (st, v)
    }

    /// ①身份清单（lib=1）：仅 alpha 全行 lib 卷可见——beta 秘密卷/跨空间病态卷/
    /// 混合卷/无块孤儿卷均不可见（KB 票核心口径）
    #[tokio::test]
    async fn kb_identity_list_shows_only_alpha_lib_volumes() {
        let e = fx("list");
        let v = jbody(sources_list_api(id_headers(), axum::http::Uri::default(),
            q(&[("lib", "1")])).await).await;
        let names = names_of(&v);
        assert!(names.contains(&"alpha-lib.md"), "授权空间 alpha 的 lib 卷须可见: {v}");
        for hidden in ["beta-lib.md", "cross-lib.md", "mixed-alpha.md", "orphan-lib.md"] {
            assert!(!names.contains(&hidden), "他空间/病态/混合/孤儿卷 {hidden} 不得混入: {v}");
        }
        assert!(!v.to_string().contains("BETA-SECRET"), "清单响应不得携带 beta 秘密内容: {v}");
        drop(e);
    }

    /// ②身份全文：alpha 卷 200 可读；beta 卷 403 可读文案且拒绝体不带 beta 正文
    ///（红=HEAD 现状 middleware 403 连 alpha 也拒——白名单面红见 auth.rs 矩阵）
    #[tokio::test]
    async fn kb_identity_detail_alpha_ok_beta_forbidden() {
        let e = fx("detail");
        let (st, v) = detail_body(source_detail_api(id_headers(), axum::http::Uri::default(),
            axum::extract::Path("alpha-lib.md".to_string())).await).await;
        assert_eq!(st, axum::http::StatusCode::OK, "授权空间 alpha 卷全文须可读: {v}");
        assert!(v["content"].as_str().unwrap_or("").contains("可读"), "正文内容须返回: {v}");
        let (st, v) = detail_body(source_detail_api(id_headers(), axum::http::Uri::default(),
            axum::extract::Path("beta-lib.md".to_string())).await).await;
        assert_eq!(st, axum::http::StatusCode::FORBIDDEN, "beta 卷对 alpha 身份须 403: {v}");
        assert!(v["error"].as_str().unwrap_or("").contains("授权范围"), "可读文案: {v}");
        assert!(!v.to_string().contains("BETA-SECRET"), "拒绝体不得携带 beta 正文: {v}");
        drop(e);
    }

    /// ③跨空间病态卷（同名 alpha+beta 行）：空间集合 ⊄ 授权集——清单不可见+全文拒
    #[tokio::test]
    async fn kb_cross_space_volume_invisible_for_identity() {
        let e = fx("cross");
        let v = jbody(sources_list_api(id_headers(), axum::http::Uri::default(),
            q(&[("lib", "1")])).await).await;
        assert!(!names_of(&v).contains(&"cross-lib.md"), "跨空间病态卷清单不可见: {v}");
        let (st, v) = detail_body(source_detail_api(id_headers(), axum::http::Uri::default(),
            axum::extract::Path("cross-lib.md".to_string())).await).await;
        assert_eq!(st, axum::http::StatusCode::FORBIDDEN, "跨空间卷全文须拒: {v}");
        assert!(v["error"].as_str().unwrap_or("").contains("授权范围"), "可读文案: {v}");
        drop(e);
    }

    /// ④身份不带 lib 参数（或 lib=0）：拒+可读文案（语料原料维持 身份不可见）
    #[tokio::test]
    async fn kb_identity_without_lib_param_rejected() {
        let e = fx("nolib");
        for pairs in [&[] as &[(&str, &str)], &[("lib", "0")]] {
            let v = jbody(sources_list_api(id_headers(), axum::http::Uri::default(),
                q(pairs)).await).await;
            assert!(v.get("sources").is_none(), "无 lib/lib=0 身份请求须拒（不出清单）: {v}");
            let msg = v["error"].as_str().unwrap_or_default();
            assert!(msg.contains("lib=1") && msg.contains("身份"), "可读文案指明 lib=1: {v}");
        }
        drop(e);
    }

    /// ④b G-8①：身份无 lib 请求 → 403（红=200+error 体伪成功，文案不变）。
    /// oneshot 过 Router 层取真实状态码——handler 返回类型 Json→Response 改造前后
    /// 本测试零改动（消费方核证：UI api.ts 403 分支同读 JSON error 字段，零适配）。
    #[tokio::test]
    async fn g8_identity_sources_without_lib_403() {
        let e = fx("g8nolib");
        use tower::ServiceExt;
        let app = axum::Router::new().route("/api/v2/sources",
            axum::routing::get(sources_list_api));
        let resp = app.oneshot(axum::http::Request::builder()
            .method("GET").uri("/api/v2/sources")
            .header("x-shutong-key", "k_kb_ed")
            .body(axum::body::Body::empty()).unwrap()).await.unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::FORBIDDEN,
            "身份无 lib 语料面请求须 403（红=200+error 体）");
        let v: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap()).unwrap();
        let msg = v["error"].as_str().unwrap_or_default();
        assert!(msg.contains("lib=1") && msg.contains("身份"), "403 拒绝体文案不变: {v}");
        assert!(v.get("sources").is_none(), "拒绝体不出清单: {v}");
        drop(e);
    }

    /// ⑤无块孤儿卷（inbox 有文件无 chunks）：身份清单不含+全文拒（owner 保守口径）
    #[tokio::test]
    async fn kb_orphan_volume_invisible_for_identity() {
        let e = fx("orphan");
        let v = jbody(sources_list_api(id_headers(), axum::http::Uri::default(),
            q(&[("lib", "1")])).await).await;
        assert!(!names_of(&v).contains(&"orphan-lib.md"), "无块孤儿卷身份清单不含: {v}");
        let (st, v) = detail_body(source_detail_api(id_headers(), axum::http::Uri::default(),
            axum::extract::Path("orphan-lib.md".to_string())).await).await;
        assert_eq!(st, axum::http::StatusCode::FORBIDDEN, "孤儿卷全文对身份须拒: {v}");
        assert!(v["error"].as_str().unwrap_or("").contains("孤儿"), "可读文案: {v}");
        drop(e);
    }

    /// ⑥root 四对照锚（零变化）：lib=1 清单含 beta/跨空间卷；lib=0 语料清单照常；
    /// 全文任意卷（含 beta/孤儿）200 可见可修复
    #[tokio::test]
    async fn kb_root_anchors_unchanged() {
        let e = fx("root");
        // 锚1：root lib 清单含 beta 卷与跨空间卷（全行皆 lib 判型与空间无关， 锚）
        let v = jbody(sources_list_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            q(&[("lib", "1")])).await).await;
        let names = names_of(&v);
        assert!(names.contains(&"alpha-lib.md") && names.contains(&"beta-lib.md")
            && names.contains(&"cross-lib.md"), "root lib 清单含 beta/跨空间卷（零变化）: {v}");
        assert!(!names.contains(&"mixed-alpha.md"), "root 判型仍全行皆 lib（W3 锚）: {v}");
        // 锚2：lib=0（无过滤）语料清单照常——含语料卷与孤儿卷
        let v2 = jbody(sources_list_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            q(&[])).await).await;
        let names2 = names_of(&v2);
        assert!(names2.contains(&"beta-corpus.md"), "root 语料原料清单照常（零变化）: {v2}");
        assert!(names2.contains(&"orphan-lib.md"), "root 孤儿卷可见（detected 可修复）: {v2}");
        // 锚3：root 全文任意卷（beta 200）
        let (st, _) = detail_body(source_detail_api(axum::http::HeaderMap::new(),
            axum::http::Uri::default(),
            axum::extract::Path("beta-lib.md".to_string())).await).await;
        assert_eq!(st, axum::http::StatusCode::OK, "root 读 beta 卷照常 200");
        // 锚4：root 全文孤儿卷 200 可见（detected，运维可修复面保持）
        let (st, _) = detail_body(source_detail_api(axum::http::HeaderMap::new(),
            axum::http::Uri::default(),
            axum::extract::Path("orphan-lib.md".to_string())).await).await;
        assert_eq!(st, axum::http::StatusCode::OK, "root 读孤儿卷照常 200");
        drop(e);
    }
}

// ═══ sources_list_api kernel.db 不可用 500 化锚定 ═══
// 该分支
// 已按 kconn_or_err 统一范式对齐 500（本文件 sources_list_api 开库失败分支）。
// 本测试为绿测行为锚定（零行为改动）：kernel.db 打不开时 sources 清单返回
// 500+error 体，非 panic 断连、非 200 伪成功——与 T4 范式注释口径逐字一致。
#[cfg(test)]
mod fix10_sources_kernel_unavailable_tests {
    use super::*;

    /// kernel.db 不可用环境：ST_HOME 钉临时目录（G6 守卫要求，防 data_root 落生产）+
    /// ST_KERNEL_DB 指向父目录不存在的库路径——Connection:open eager 失败
    /// （SQLITE_CANTOPEN「unable to open database file」，python sqlite3 同 C 库语义
    /// 先行观测表明），与锁死/损坏/盘故障同属 kconn_or_err 不可用族。持
    /// ST_HOME_TEST_LOCK 全程（ST_KERNEL_DB 优先级高于 ST_HOME，并行窗口内其他
    /// 持锁测试不被撕裂）；Drop 摘 ST_KERNEL_DB（R4Env 同款），ST_HOME 粘性不摘（票 H 口径）。
    struct KernelDownEnv {
        _g: std::sync::MutexGuard<'static, ()>,
        _dir: std::path::PathBuf,
    }
    impl KernelDownEnv {
        fn new() -> Self {
            let lock = crate::rules_api::ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let dir = std::env::temp_dir().join(format!("st_fix10b_{}", &uuid_v4()[..8]));
            std::fs::create_dir_all(dir.join("home")).unwrap();
            std::env::set_var("ST_HOME", dir.join("home").to_str().unwrap());
            std::env::set_var("ST_KERNEL_DB", "/nonexistent-st-fix10/kernel.db");
            KernelDownEnv { _g: lock, _dir: dir }
        }
    }
    impl Drop for KernelDownEnv {
        fn drop(&mut self) {
            std::env::remove_var("ST_KERNEL_DB");
            let _ = std::fs::remove_dir_all(&self._dir);
        }
    }

    /// 绿测锚：开库失败 → 500 + {"error":"kernel.db 不可用"}（既有行为零改动，
    /// 防后续重构悄悄退回 panic 或 200+error 伪成功形态）
    #[tokio::test]
    async fn fix10b_sources_kernel_unavailable_returns_500_with_error_body() {
        let _e = KernelDownEnv::new();
        let r = sources_list_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            axum::extract::Query(std::collections::HashMap::new())).await;
        assert_eq!(r.status(), axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            "kernel.db 不可用须 500（kconn_or_err 统一范式），非 panic/非 200 伪成功");
        let b: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(r.into_body(), usize::MAX).await.unwrap()).unwrap();
        assert_eq!(b["error"], serde_json::json!("kernel.db 不可用"), "错误体文案: {b}");
    }
}

// ═══ WIN2A：/updater/{file} 分发通道白名单扩展 ═══
// 背景：A3 产出 Windows 自验证包 shutong-win-check-.zip 与 NSIS 安装包
// Shutong_0.6.165_x64-setup.exe 落 data/updater/，经域名通道分发（决策 D2）；
// 统筹实测 updater_file 白名单只放 .tar.gz/.sig/.apk/android-latest.json，
// .zip/.exe 被 400 bad file。此处放行两类后缀——字符集校验（alnum . _ -）不变，
// 防穿越语义零变化（穿越需 / 或空名，均先行拒绝）。
#[cfg(test)]
mod win2a_updater_whitelist_tests {
    use super::*;

    /// 放行矩阵：既有四类保留 + 新增 .zip/.exe（红=现状后两者 false）
    #[test]
    fn win2a_allowed_matrix() {
        // 既有放行面保留（防回退：桌面签名包 / APK / Android 清单）
        for keep in ["Shutong_0.6.165_aarch64.app.tar.gz", "shutong-cli-macos-arm64.tar.gz",
                     "Shutong_0.6.165_aarch64.app.tar.gz.sig", "shutong-android_0.1.8_arm64.apk",
                     "android-latest.json"] {
            assert!(updater_file_allowed(keep), "既有放行面回退: {keep}");
        }
        // WIN2A 新增：Windows 自验证包与 NSIS 安装包（A3 实产文件名）
        for add in ["shutong-win-check-2026-10-23.zip", "Shutong_0.6.165_x64-setup.exe",
                    "a.exe", "x_y.zip"] {
            assert!(updater_file_allowed(add), "WIN2A 须放行 .zip/.exe 分发: {add}");
        }
    }

    /// 拒绝矩阵：穿越/字符集/白名单外后缀——扩展前后必须始终拒绝（防穿越面零扩大）
    #[test]
    fn win2a_traversal_matrix() {
        for bad in ["", "..", "../kernel.db", "a/b.zip", "a/b.tar.gz", "../x.exe",
                    "x.exe/..%2Fy", "x zip", "x?.exe", "x..zip..", ".exe.exe~",
                    "x.ZIP", "x.EXE", "x.txt", "x.json", "some-latest.json"] {
            assert!(!updater_file_allowed(bad), "须拒绝: {bad:?}");
        }
    }

    /// handler 级联验证：ST_HOME 夹具下真实读文件——200+字节一致+octet-stream+缓存头；
    /// 穿越名 400 bad file（路由单段 {file} 先拦 /，此处直接打 handler 证守卫兜底）
    #[tokio::test]
    async fn win2a_handler_serves_zip_and_exe() {
        // 异步并发约束：ST_HOME 夹具持锁全程 + Drop 清临时目录（票 H 粘性口径：不摘 env）
        struct WEnv {
            _g: std::sync::MutexGuard<'static, ()>,
            dir: std::path::PathBuf,
        }
        let lock = crate::rules_api::ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_win2a_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(dir.join("updater")).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        let e = WEnv { _g: lock, dir: dir.clone() };
        impl Drop for WEnv {
            fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.dir); }
        }

        let zip_body = b"PK\x03\x04fake-zip-bytes-win2a".to_vec();
        let exe_body = b"MZfake-exe-bytes-win2a".to_vec();
        std::fs::write(dir.join("updater/shutong-win-check-test.zip"), &zip_body).unwrap();
        std::fs::write(dir.join("updater/Shutong_setup-test.exe"), &exe_body).unwrap();

        for (name, want) in [("shutong-win-check-test.zip", &zip_body),
                             ("Shutong_setup-test.exe", &exe_body)] {
            let r = updater_file(axum::extract::Path(name.to_string()),
                                 axum::http::HeaderMap::new()).await;
            assert_eq!(r.status(), axum::http::StatusCode::OK, "{name} 须 200");
            assert_eq!(r.headers().get(axum::http::header::CONTENT_TYPE).unwrap(),
                       "application/octet-stream", "{name} 二进制流走 octet-stream");
            assert_eq!(r.headers().get(axum::http::header::CACHE_CONTROL).unwrap(),
                       "public, max-age=86400", "{name} 沿用 86400 公共缓存");
            let got = axum::body::to_bytes(r.into_body(), usize::MAX).await.unwrap();
            assert_eq!(&got[..], want.as_slice(), "{name} 字节须原样");
        }
        // 穿越与白名单外：handler 400 bad file（守卫在 fs:read 之前生效）
        for bad in ["..", "../kernel.db", "a/b.zip", "x.json"] {
            let r = updater_file(axum::extract::Path(bad.to_string()),
                                 axum::http::HeaderMap::new()).await;
            assert_eq!(r.status(), axum::http::StatusCode::BAD_REQUEST, "{bad} 须 400");
            let b = axum::body::to_bytes(r.into_body(), usize::MAX).await.unwrap();
            assert_eq!(&b[..], b"bad file", "{bad} 文案 bad file");
        }
        // 存在但白名单外后缀：守卫先行 400（非 404）——放行面未扩大
        std::fs::write(dir.join("updater/secret.txt"), b"x").unwrap();
        let r = updater_file(axum::extract::Path("secret.txt".to_string()),
                             axum::http::HeaderMap::new()).await;
        assert_eq!(r.status(), axum::http::StatusCode::BAD_REQUEST, "白名单外后缀须 400");
        drop(e);
    }
}

// ═══ ：memory_detail 联想四源跨空间泄漏 ═══
// 隔离域串扰 实锤：身份 key（spaces=[alpha]）查 alpha 记忆，related 联想区带出 beta
// 空间记忆标题（BETA-SECRET-TITLE）+id——联想四源不认授权空间栈。修复=handler 压
// SEARCH_SPACE_SCOPE（search_api 先例）；root/本机不压栈联想不变（兼容锚）。
#[cfg(test)]
mod crit1_memory_detail_scope_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    /// 钉 ST_HOME + memory.db（memories/links 最小超集）+ 身份 key 配置（ed1/editor/
    /// spaces=[alpha]，明文 key 可与 key_matches 的 sha256 等值比对互通）
    fn fx(tag: &str) -> (std::sync::MutexGuard<'static, ()>, std::path::PathBuf) {
        let lock = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_crit1_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        Connection::open(dir.join("kernel.db")).unwrap()
            .execute_batch("PRAGMA journal_mode=WAL;").unwrap();
        Connection::open(dir.join("memory.db")).unwrap().execute_batch(
            "CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
               importance REAL DEFAULT 0.5, labels TEXT DEFAULT '', source_ref TEXT DEFAULT '',
               created_at TEXT DEFAULT '', status TEXT DEFAULT 'active', supersedes TEXT DEFAULT '',
               owner TEXT DEFAULT 'shared', last_confirmed TEXT DEFAULT '',
               is_latest INTEGER DEFAULT 1, follow_up_at TEXT DEFAULT '',
               source_grounding TEXT DEFAULT '', space_id TEXT DEFAULT 'default');
             CREATE TABLE links(src TEXT, dst TEXT, relation TEXT, created_at TEXT,
               confidence REAL DEFAULT 1.0, status TEXT DEFAULT 'active');").unwrap();
        std::fs::write(dir.join("remote_access.json"),
            r#"{"enabled":true,"users":{"ed1":{"key":"k_crit1_ed","role":"editor","spaces":["alpha"],"enabled":true}}}"#
        ).unwrap();
        (lock, dir)
    }

    fn seed(conn: &Connection) {
        conn.execute("INSERT INTO memories(id,title,content,type,created_at,space_id) VALUES\
            ('m_a','ALPHA-MEM','alpha 内容','fact','2026-10-23T00:00:00+00:00','alpha')", []).unwrap();
        conn.execute("INSERT INTO memories(id,title,content,type,created_at,space_id) VALUES\
            ('m_b','BETA-SECRET-TITLE','beta 秘密','fact','2026-10-23T00:00:00+00:00','beta')", []).unwrap();
        // 授权空间内的正当链端（alpha）——修复后应保留，证明是「过滤他空间」而非「清空联想」
        conn.execute("INSERT INTO memories(id,title,content,type,created_at,space_id) VALUES\
            ('m_a2','ALPHA-PEER','alpha 同伴','fact','2026-10-23T00:00:00+00:00','alpha')", []).unwrap();
        conn.execute("INSERT INTO links(src,dst,relation,created_at,status) VALUES\
            ('m_a','m_b','supports','2026-10-23T00:00:00+00:00','active')", []).unwrap();
        conn.execute("INSERT INTO links(src,dst,relation,created_at,status) VALUES\
            ('m_a','m_a2','enriches','2026-10-23T00:00:00+00:00','active')", []).unwrap();
    }

    fn id_headers() -> axum::http::HeaderMap {
        let mut h = axum::http::HeaderMap::new();
        h.insert("x-shutong-key", axum::http::HeaderValue::from_static("k_crit1_ed"));
        h
    }

    async fn detail(h: axum::http::HeaderMap, id: &str)
        -> (axum::http::StatusCode, serde_json::Value) {
        let mut q = std::collections::HashMap::new();
        q.insert("id".to_string(), id.to_string());
        let r = memory_detail_api(h, axum::http::Uri::default(),
            axum::extract::Query(q)).await;
        let st = r.status();
        let v = serde_json::from_slice(
            &axum::body::to_bytes(r.into_body(), usize::MAX).await.unwrap()).unwrap();
        (st, v)
    }

    /// 回归测试（红=修复前联想区含 BETA-SECRET-TITLE）：身份 key 查 alpha 记忆，
    /// related 不得出现他空间（beta）条目标题/id——links 源经 spaces_pred 过滤。
    #[tokio::test]
    async fn crit1_related_excludes_other_space_for_identity() {
        let (_g, dir) = fx("leak");
        let conn = Connection::open(dir.join("memory.db")).unwrap();
        seed(&conn);
        let (st, v) = detail(id_headers(), "m_a").await;
        assert_eq!(st, axum::http::StatusCode::OK, "alpha 记忆在授权空间内应可见: {v}");
        let related = v["related"].as_array().cloned().unwrap_or_default();
        // 授权空间内的链端（m_a2@alpha）保留——过滤的是他空间，不是清空联想
        assert!(related.iter().any(|r| r["uri"].as_str().unwrap_or("").contains("m_a2")),
            "授权空间内联想须保留（alpha 链端）: {v}");
        for r in &related {
            let title = r["title"].as_str().unwrap_or_default();
            let uri = r["uri"].as_str().unwrap_or_default();
            assert!(!title.contains("BETA-SECRET"), "联想区不得带出 beta 标题: {r}");
            assert!(!uri.contains("m_b"), "联想区不得带出 beta 记忆 id: {r}");
        }
    }

    /// 兼容锚：root/本机（无身份头）联想保持原有行为——beta 链端照常联想（不收口）。
    #[tokio::test]
    async fn crit1_related_unchanged_without_identity() {
        let (_g, dir) = fx("anchor");
        let conn = Connection::open(dir.join("memory.db")).unwrap();
        seed(&conn);
        let (st, v) = detail(axum::http::HeaderMap::new(), "m_a").await;
        assert_eq!(st, axum::http::StatusCode::OK, "{v}");
        let related = v["related"].as_array().cloned().unwrap_or_default();
        assert!(related.iter().any(|r| r["uri"].as_str().unwrap_or("").contains("m_b")),
            "root 全权形态联想须含 beta 链端（零回归锚）: {v}");
    }

    /// G-10：memory_detail 补 owner 字段（红=响应缺 owner，recent 列表有详情无）。
    /// NULL 语义与 recent 列表一致：COALESCE(owner,'') 空串落位。
    #[tokio::test]
    async fn g10_memory_detail_emits_owner() {
        let (_g, dir) = fx("g10owner");
        let conn = Connection::open(dir.join("memory.db")).unwrap();
        conn.execute("INSERT INTO memories(id,title,content,type,created_at,space_id,owner) VALUES\
            ('m_own','OWNED','正文','fact','2026-10-26T00:00:00+00:00','alpha','alice')", []).unwrap();
        conn.execute("INSERT INTO memories(id,title,content,type,created_at,space_id,owner) VALUES\
            ('m_noowner','NOOWNER','正文','fact','2026-10-26T00:00:00+00:00','alpha',NULL)", []).unwrap();
        // 有 owner 行：原样回显
        let (st, v) = detail(axum::http::HeaderMap::new(), "m_own").await;
        assert_eq!(st, axum::http::StatusCode::OK, "{v}");
        assert_eq!(v["memory"]["owner"].as_str(), Some("alice"),
            "memory_detail.memory 须带 owner 字段（红=缺字段）: {v}");
        // owner 列 NULL 行：与 recent 列表同口径落空串（不缺字段、不落 null）
        let (st, v) = detail(axum::http::HeaderMap::new(), "m_noowner").await;
        assert_eq!(st, axum::http::StatusCode::OK, "{v}");
        assert!(v["memory"].get("owner").is_some(), "owner 字段须恒在（NULL→空串）: {v}");
        assert_eq!(v["memory"]["owner"], serde_json::json!(""),
            "NULL owner 与 recent 列表同口径空串: {v}");
    }
}

// ═══ ：queue_api 身份分支（api_kg 域）═══
// 回归测试：身份 403（红=修复前 200 全库任务清单）；root 对照锚（形状不变）。
#[cfg(test)]
mod i2_kg_queue_guard_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    fn fx(tag: &str) -> (std::sync::MutexGuard<'static, ()>, std::path::PathBuf) {
        let lock = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_i2q_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        Connection::open(dir.join("kernel.db")).unwrap().execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE jobs(id INTEGER PRIMARY KEY, kind TEXT, status TEXT, progress TEXT,
              created_at TEXT, finished_at TEXT, retry_of INTEGER, attempt INTEGER,
              max_attempts INTEGER, next_attempt_at TEXT, dead_letter INTEGER, log TEXT,
              label TEXT);  -- A2 补：label 触发来源列（与生产 schema 对齐，SELECT 已带出）
             CREATE TABLE IF NOT EXISTS job_runs(id INTEGER PRIMARY KEY AUTOINCREMENT,
              job_id INTEGER, models TEXT);
             INSERT INTO jobs(kind,status,progress,created_at,finished_at,attempt,max_attempts,
              next_attempt_at,dead_letter) VALUES('ingest','done','beta空间进度泄露','t','t',1,1,'t',0);").unwrap();
        std::fs::write(dir.join("remote_access.json"),
            r#"{"enabled":true,"users":{"edi2":{"key":"k_i2_q","role":"editor","spaces":["alpha"],"enabled":true}}}"#
        ).unwrap();
        (lock, dir)
    }

    fn id_headers() -> axum::http::HeaderMap {
        let mut h = axum::http::HeaderMap::new();
        h.insert("x-shutong-key", axum::http::HeaderValue::from_static("k_i2_q"));
        h
    }

    async fn body_of(r: axum::response::Response) -> (axum::http::StatusCode, serde_json::Value) {
        let st = r.status();
        let v = serde_json::from_slice(
            &axum::body::to_bytes(r.into_body(), usize::MAX).await.unwrap()).unwrap();
        (st, v)
    }

    /// queue：身份 403（红=修复前 200 任务清单含 progress 文本）；root 对照 200
    #[tokio::test]
    async fn i2_queue_denied_for_identity_root_unchanged() {
        let (_g, _dir) = fx("q");
        let (st, v) = body_of(queue_api(id_headers(), axum::http::Uri::default()).await).await;
        assert_eq!(st, axum::http::StatusCode::FORBIDDEN, "身份 key 须 403: {v}");
        assert!(v["error"].as_str().unwrap_or("").contains("无空间归属"), "可读文案: {v}");
        assert!(!v.to_string().contains("beta空间进度泄露"), "拒绝体不得携带任务内容: {v}");
        // root 对照（兼容锚）
        let (st2, v2) = body_of(queue_api(axum::http::HeaderMap::new(),
            axum::http::Uri::default()).await).await;
        assert_eq!(st2, axum::http::StatusCode::OK, "root 照常可读: {v2}");
        assert_eq!(v2["jobs"].as_array().map(Vec::len), Some(1), "root 任务清单形状: {v2}");
    }
}

// ═══ ：queue v2 重跑/日志端点 + jobs 列表 error 派生 ═══
// 回归测试：身份 403（root 运维面定性）；404/409/成功建行（retry_of 链）；日志尾读
//（文件优先/db 兜底/none 提示 + tail 钳 1..=1000）；列表 error 字段（失败出原因、成功空）。
#[cfg(test)]
mod t2_queue_v2_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    /// 钉 ST_HOME（queue_conn/data_file 均解析至临时目录）+ 持锁全程（粘性口径不摘）
    struct T2Env { _g: std::sync::MutexGuard<'static, ()>, #[allow(dead_code)] dir: std::path::PathBuf }
    fn fx(tag: &str) -> T2Env {
        let g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_t2v2_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        T2Env { _g: g, dir }
    }

    fn seed_job(status: &str, progress: &str) -> i64 {
        let conn = queue_conn().unwrap();
        conn.execute(
            "INSERT INTO jobs(kind,label,argv,status,progress,created_at)
             VALUES('graph_index','图谱增量抽取','[\"graph_index\"]',?,?,?)",
            rusqlite::params![status, progress, now_utc()]).unwrap();
        conn.last_insert_rowid()
    }

    fn id_headers() -> axum::http::HeaderMap {
        let mut h = axum::http::HeaderMap::new();
        h.insert("x-shutong-key", axum::http::HeaderValue::from_static("k_t2_ed"));
        h
    }

    /// 身份 key 生效夹具（remote_access.json 含启用用户）
    fn seed_identity() {
        let dir = std::env::var("ST_HOME").unwrap();
        std::fs::write(std::path::Path::new(&dir).join("remote_access.json"),
            r#"{"enabled":true,"users":{"ed":{"key":"k_t2_ed","role":"editor","spaces":["alpha"],"enabled":true}}}"#,
        ).unwrap();
    }

    async fn body_of(r: axum::response::Response) -> (axum::http::StatusCode, serde_json::Value) {
        let st = r.status();
        let v = serde_json::from_slice(
            &axum::body::to_bytes(r.into_body(), usize::MAX).await.unwrap()).unwrap();
        (st, v)
    }

    fn qmap(pairs: &[(&str, &str)]) -> std::collections::HashMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    // ── retry 端点：身份 403 / 404 / 409 / 成功建行 + 连点 ──

    #[tokio::test]
    async fn t2_retry_identity_denied_root_reachable() {
        let _e = fx("id");
        seed_identity();
        let (st, v) = body_of(queue_retry_v2_api(id_headers(), axum::http::Uri::default(),
            Json(serde_json::json!({"id": 1}))).await).await;
        assert_eq!(st, axum::http::StatusCode::FORBIDDEN, "身份 key 须 403: {v}");
        assert!(v["error"].as_str().unwrap_or("").contains("身份 key 不可用"), "可读文案: {v}");
        // root 对照可达（id=1 不存在 → 404 而非 403）
        let (st2, v2) = body_of(queue_retry_v2_api(axum::http::HeaderMap::new(),
            axum::http::Uri::default(), Json(serde_json::json!({"id": 1}))).await).await;
        assert_eq!(st2, axum::http::StatusCode::NOT_FOUND, "root 对照: {v2}");
        assert!(v2["error"].as_str().unwrap_or("").contains("不存在"), "{v2}");
    }

    #[tokio::test]
    async fn t2_retry_409_running_then_success_chain_and_repeat() {
        let _e = fx("retry");
        let running = seed_job("running", "");
        let (st, v) = body_of(queue_retry_v2_api(axum::http::HeaderMap::new(),
            axum::http::Uri::default(), Json(serde_json::json!({"id": running}))).await).await;
        assert_eq!(st, axum::http::StatusCode::CONFLICT, "running 拒 409: {v}");
        assert!(v["error"].as_str().unwrap_or("").contains("任务仍在执行"), "{v}");

        let failed = seed_job("failed", "预算不足");
        let (st, v) = body_of(queue_retry_v2_api(axum::http::HeaderMap::new(),
            axum::http::Uri::default(), Json(serde_json::json!({"id": failed}))).await).await;
        assert_eq!(st, axum::http::StatusCode::OK, "failed 可重跑: {v}");
        assert_eq!(v["ok"], serde_json::json!(true), "{v}");
        assert_eq!(v["retry_of"], serde_json::json!(failed), "retry_of=原 id: {v}");
        assert_eq!(v["attempt"], serde_json::json!(2), "attempt 递进: {v}");
        let new_id = v["id"].as_i64().unwrap();
        let conn = Connection::open(kernel_db()).unwrap();
        let (status, kind, retry_of): (String, String, i64) = conn.query_row(
            "SELECT status,kind,retry_of FROM jobs WHERE id=?", [new_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
        assert_eq!((status.as_str(), kind.as_str(), retry_of), ("queued", "graph_index", failed),
            "新行 queued 承接 kind");
        // 连点：第二次仍成功且新行 id 不同（人工重跑允许连点）
        let (st2, v2) = body_of(queue_retry_v2_api(axum::http::HeaderMap::new(),
            axum::http::Uri::default(), Json(serde_json::json!({"id": failed}))).await).await;
        assert_eq!(st2, axum::http::StatusCode::OK, "连点允许: {v2}");
        assert_ne!(v2["id"], serde_json::json!(new_id), "每次点新建一次执行");
    }

    // ── log 端点：身份 403 / 404 / tail 钳制 / file→db→none 三源 ──

    #[tokio::test]
    async fn t2_log_identity_denied_root_reachable() {
        let _e = fx("logid");
        seed_identity();
        let (st, v) = body_of(queue_log_v2_api(id_headers(), axum::http::Uri::default(),
            axum::extract::Path(1), axum::extract::Query(qmap(&[]))).await).await;
        assert_eq!(st, axum::http::StatusCode::FORBIDDEN, "身份 key 须 403: {v}");
        let (st2, _) = body_of(queue_log_v2_api(axum::http::HeaderMap::new(),
            axum::http::Uri::default(), axum::extract::Path(1), axum::extract::Query(qmap(&[]))).await).await;
        assert_eq!(st2, axum::http::StatusCode::NOT_FOUND, "root 对照可达（id=1 不存在）");
    }

    #[tokio::test]
    async fn t2_log_tail_clamp_file_db_none() {
        let _e = fx("log");
        // 404：任务不存在
        let (st, v) = body_of(queue_log_v2_api(axum::http::HeaderMap::new(),
            axum::http::Uri::default(), axum::extract::Path(9999), axum::extract::Query(qmap(&[]))).await).await;
        assert_eq!(st, axum::http::StatusCode::NOT_FOUND, "{v}");

        // file 源：1500 行日志文件，tail 钳制四态（缺省 200 / 5000→1000 / 0→1 / 非法→200）
        let jid = seed_job("failed", "boom");
        let dir = std::path::PathBuf::from(data_file("queue_logs"));
        std::fs::create_dir_all(&dir).unwrap();
        let body: String = (1..=1500).map(|i| format!("L{i}\n")).collect();
        std::fs::write(dir.join(format!("{jid}.log")), &body).unwrap();
        let call = |tail: &[(&str, &str)]| queue_log_v2_api(axum::http::HeaderMap::new(),
            axum::http::Uri::default(), axum::extract::Path(jid), axum::extract::Query(qmap(tail)));
        let (_, v) = body_of(call(&[]).await).await;
        assert_eq!(v["lines"].as_array().map(Vec::len), Some(200), "缺省 200 行: {v}");
        assert_eq!(v["source"], serde_json::json!("file"), "{v}");
        assert_eq!(v["total_lines"], serde_json::json!(1500), "{v}");
        assert_eq!(v["lines"][199], serde_json::json!("L1500"), "取末窗: {v}");
        let (_, v) = body_of(call(&[("tail", "5000")]).await).await;
        assert_eq!(v["lines"].as_array().map(Vec::len), Some(1000), "tail 钳上限 1000: {v}");
        let (_, v) = body_of(call(&[("tail", "0")]).await).await;
        assert_eq!(v["lines"].as_array().map(Vec::len), Some(1), "tail 钳下限 1: {v}");
        let (_, v) = body_of(call(&[("tail", "abc")]).await).await;
        assert_eq!(v["lines"].as_array().map(Vec::len), Some(200), "非法 tail 落缺省 200: {v}");
        std::fs::remove_file(dir.join(format!("{jid}.log"))).ok();

        // db 源：文件已删，jobs.log 列兜底（native 任务形状）
        let conn = Connection::open(kernel_db()).unwrap();
        conn.execute("UPDATE jobs SET log=? WHERE id=?", rusqlite::params!["{\"ok\":1}\n{\"bytes\":240}", jid]).unwrap();
        drop(conn);
        let (_, v) = body_of(call(&[]).await).await;
        assert_eq!(v["source"], serde_json::json!("db"), "文件缺失回落库内日志: {v}");
        assert_eq!(v["lines"].as_array().map(Vec::len), Some(2), "{v}");

        // none 源：无文件无库内日志 → 空数组+提示（老任务日志可能已清理）
        let jid2 = seed_job("done", "完成");
        let (_, v) = body_of(queue_log_v2_api(axum::http::HeaderMap::new(),
            axum::http::Uri::default(), axum::extract::Path(jid2), axum::extract::Query(qmap(&[]))).await).await;
        assert_eq!(v["lines"], serde_json::json!([]), "空数组: {v}");
        assert_eq!(v["source"], serde_json::json!("none"), "{v}");
        assert!(v["note"].as_str().unwrap_or("").contains("已清理"), "提示可读: {v}");
    }

    // ── queue_api 列表 error 派生字段 ──

    #[tokio::test]
    async fn t2_queue_api_rows_carry_derived_error() {
        let _e = fx("errfield");
        let failed = seed_job("failed", "执行超时（超过 1800s 已强制终止）");
        let done = seed_job("done", "完成");
        let (st, v) = body_of(queue_api(axum::http::HeaderMap::new(), axum::http::Uri::default()).await).await;
        assert_eq!(st, axum::http::StatusCode::OK, "{v}");
        let jobs = v["jobs"].as_array().expect("jobs 数组");
        let f = jobs.iter().find(|j| j["id"] == serde_json::json!(failed)).expect("failed 行在列");
        assert_eq!(f["error"], serde_json::json!("执行超时（超过 1800s 已强制终止）"),
            "失败行 error=超时原因: {f}");
        let d = jobs.iter().find(|j| j["id"] == serde_json::json!(done)).expect("done 行在列");
        assert_eq!(d["error"], serde_json::json!(""), "成功行 error 为空: {d}");
    }
}

// ═══ ：api_kg.rs 写路径 handler spawn_blocking 专项（X4 同型）═══
// R 点名盲区收口：automation 五连 Immediate 事务（confirm/resume/schedule_update/
// run_start/run_stop）+ review_confirm/fs_write/source_extract_apply/nmem_import/
// source_url_ingest 尾段（抓取段 T3 已包，inbox 落盘+入队段此处补齐）。
// 双锚纪律同 //：包裹锚（静态检查：迁移写 handler 函数体内须含 spawn_blocking——
// 迁移前红=同步直跑缺口观测表明迁移后绿=防回退）+ 事务安全约束测试（Immediate 事务开启→提交
// 段无 .await 静态守卫）+ 行为锚（窄表夹具下 confirm 落库/坏 schedule 整体回滚/
// run_start 幂等双落库——迁移前已绿（事务逻辑本体不动），迁移后仍绿=闭包搬移未破坏
// 事务完整性与响应形状）。
#[cfg(test)]
mod m1_kg_write_blocking_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    /// 异步并发约束：持锁全程 + Drop 清临时目录（X4Env 粘性口径：ST_KERNEL_DB
    /// 摘除、ST_HOME 不摘——摘了开「未钉窗口」毒化并行，X2 教训）
    struct M1Env {
        _g: std::sync::MutexGuard<'static, ()>,
        dir: std::path::PathBuf,
    }
    impl Drop for M1Env {
        fn drop(&mut self) {
            std::env::remove_var("ST_KERNEL_DB");
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
    fn fx(tag: &str) -> M1Env {
        let g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_m1kg_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        M1Env { _g: g, dir }
    }
    /// 夹具建库：queue_conn 自建 jobs 表 + init_run_schema 建 automation 控制面四表
    fn automation_schema(e: &M1Env) {
        let conn = queue_conn().expect("queue_conn 夹具建库");
        crate::queue::init_run_schema(&conn).expect("automation 表初始化");
        drop(conn);
        let _ = &e.dir;
    }
    fn insert_draft_definition(e: &M1Env, id: &str, status: &str, enabled: i64, version: i64) {
        queue_conn().unwrap().execute(
            "INSERT INTO automation_definitions(id,kind,label,status,enabled,version,
             config_json,authority_snapshot,created_at,updated_at)
             VALUES(?,?,'测试定义',?,?,?,'{}','','2026-10-24T00:00:00+00:00','2026-10-24T00:00:00+00:00')",
            rusqlite::params![id, "ingest", status, enabled, version],
        ).unwrap();
        let _ = e;
    }
    async fn resp_of(r: axum::response::Response) -> (axum::http::StatusCode, serde_json::Value) {
        let st = r.status();
        let v = serde_json::from_slice(
            &axum::body::to_bytes(r.into_body(), usize::MAX).await.unwrap()).unwrap();
        (st, v)
    }

    /// 包裹锚：此处（M1 api_kg 域）迁移的写 handler 函数体内须含 spawn_blocking。
    /// 迁移前红=同步直跑缺口观测表明；迁移后绿且防回退
    /// （X4 x4_native_write_wrap_anchored 同型）。
    #[test]
    fn m1_kg_write_wrap_anchored() {
        let src = include_str!("api_kg.rs");
        for fn_name in ["automation_definition_confirm_api", "automation_definition_resume_api",
            "automation_schedule_update_api", "automation_run_start_api",
            "automation_run_stop_api", "review_confirm_api", "fs_write_api",
            "source_extract_apply_api", "nmem_import_api", "source_url_ingest_api"] {
            let seg = src.split(&format!("\npub(crate) async fn {fn_name}")).nth(1)
                .unwrap_or_else(|| panic!("{fn_name} 定义可定位"));
            let body = &seg[..seg.find("\n}").unwrap_or(seg.len())];
            assert!(body.contains("spawn_blocking"),
                "{fn_name} 同步写段须在 spawn_blocking 内执行（M1 api_kg 写迁移不得回退）");
        }
    }

    /// 事务安全约束测试：五个 Immediate 事务 handler（confirm/resume/schedule_update/
    /// run_start/run_stop）事务开启点→提交点之间不得出现 .await（「事务禁止跨
    /// await」异步并发约束的静态守卫；迁移后事务整体在闭包内=文本序上提交点
    /// 先于 join .await）。X4 x4_tx_handlers_no_await_between_begin_and_commit 同型。
    #[test]
    fn m1_tx_handlers_no_await_between_begin_and_commit() {
        let src = include_str!("api_kg.rs");
        for fn_name in ["automation_definition_confirm_api", "automation_definition_resume_api",
            "automation_schedule_update_api", "automation_run_start_api",
            "automation_run_stop_api"] {
            let seg = src.split(&format!("\npub(crate) async fn {fn_name}")).nth(1)
                .unwrap_or_else(|| panic!("{fn_name} 定义可定位"));
            let body = &seg[..seg.find("\n}").unwrap_or(seg.len())];
            let (b, c) = (body.find("transaction_with_behavior"), body.find("commit"));
            assert!(b.is_some() && c.is_some(), "{fn_name} 须含事务开/提交点");
            let (b, c) = (b.unwrap(), c.unwrap());
            assert!(b < c, "{fn_name} 事务开启点须先于提交点");
            assert!(!body[b..c].contains(".await"),
                "{fn_name} 事务开启→提交段出现 .await：事务跨 await 违红线（M1）");
        }
    }

    /// 行为锚 1（迁移前绿→迁移后仍绿）：draft→confirm 落库——status=active、
    /// version+1、automation_schedules 行同生（Immediate 事务双写原子性）。
    #[tokio::test]
    async fn m1_automation_confirm_roundtrip_lands() {
        let e = fx("cfr");
        automation_schema(&e);
        insert_draft_definition(&e, "auto:t1", "draft", 0, 1);
        let (st, v) = resp_of(automation_definition_confirm_api(
            axum::extract::Path("auto:t1".into()),
            Json(serde_json::json!({"expected_version": 1,
                "authority_snapshot": {"owner": "m1"},
                "schedule": {"expression": "hourly", "timezone": "Asia/Shanghai"}}))).await).await;
        assert_eq!(st, axum::http::StatusCode::OK, "confirm 须 200: {v}");
        assert_eq!(v["status"], serde_json::json!("active"), "{v}");
        assert_eq!(v["version"], serde_json::json!(2), "{v}");
        let (status, enabled, version): (String, i64, i64) = queue_conn().unwrap().query_row(
            "SELECT status,enabled,version FROM automation_definitions WHERE id='auto:t1'",
            [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
        assert_eq!((status.as_str(), enabled, version), ("active", 1, 2),
            "定义行须 active/enabled/version+1 落库");
        let (sched, next): (String, String) = queue_conn().unwrap().query_row(
            "SELECT schedule,next_run_at FROM automation_schedules WHERE definition_id='auto:t1'",
            [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(sched, "hourly", "schedule 行同生");
        assert!(!next.is_empty(), "next_run_at 须已计算");
    }

    /// 行为锚 2（事务失败整体回滚，X4 x4_adjudicate_apply_mid_failure_rolls_back_all
    /// 同型思路）：confirm 的 schedule_next_at 在 UPDATE 之后失败 → tx drop 整体回滚
    /// 定义行保持 draft/version 不变，无 schedule 残留（迁移不得破坏回滚语义）。
    #[tokio::test]
    async fn m1_automation_confirm_bad_schedule_rolls_back() {
        let e = fx("cbr");
        automation_schema(&e);
        insert_draft_definition(&e, "auto:t2", "draft", 0, 1);
        let (st, v) = resp_of(automation_definition_confirm_api(
            axum::extract::Path("auto:t2".into()),
            Json(serde_json::json!({"expected_version": 1,
                "authority_snapshot": {"owner": "m1"},
                "schedule": {"expression": "daily@99:00", "timezone": "Asia/Shanghai"}}))).await).await;
        assert_eq!(st, axum::http::StatusCode::BAD_REQUEST, "坏 schedule 须 400: {v}");
        let (status, version): (String, i64) = queue_conn().unwrap().query_row(
            "SELECT status,version FROM automation_definitions WHERE id='auto:t2'",
            [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((status.as_str(), version), ("draft", 1),
            "事务中途失败须整体回滚（draft/version 原样）");
        let n: i64 = queue_conn().unwrap().query_row(
            "SELECT COUNT(*) FROM automation_schedules WHERE definition_id='auto:t2'",
            [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0, "无 schedule 残留");
    }

    /// 行为锚 3（迁移前绿→迁移后仍绿）：run_start 双库落库（jobs+automation_runs
    /// Immediate 事务原子）+ 幂等重放 already:true 不重复落库。
    #[tokio::test]
    async fn m1_automation_run_start_lands_and_idempotent() {
        let e = fx("rsi");
        automation_schema(&e);
        insert_draft_definition(&e, "auto:t3", "active", 1, 2);
        let (st, v) = resp_of(automation_run_start_api(
            axum::extract::Path("auto:t3".into()),
            Json(serde_json::json!({"idempotency_key": "m1-key-1"}))).await).await;
        assert_eq!(st, axum::http::StatusCode::ACCEPTED, "run_start 须 202: {v}");
        assert_eq!(v["already"], serde_json::json!(false), "{v}");
        assert_eq!(v["status"], serde_json::json!("queued"), "{v}");
        let (jobs, runs): (i64, i64) = queue_conn().unwrap().query_row(
            "SELECT (SELECT COUNT(*) FROM jobs WHERE kind='ingest'),
                    (SELECT COUNT(*) FROM automation_runs WHERE idempotency_key='m1-key-1')",
            [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((jobs, runs), (1, 1), "jobs+automation_runs 双落库");
        // 幂等重放：同 idempotency_key 返回 already:true，不重复落库
        let (st2, v2) = resp_of(automation_run_start_api(
            axum::extract::Path("auto:t3".into()),
            Json(serde_json::json!({"idempotency_key": "m1-key-1"}))).await).await;
        assert_eq!(st2, axum::http::StatusCode::OK, "幂等重放 200: {v2}");
        assert_eq!(v2["already"], serde_json::json!(true), "{v2}");
        let (jobs2, runs2): (i64, i64) = queue_conn().unwrap().query_row(
            "SELECT (SELECT COUNT(*) FROM jobs WHERE kind='ingest'),
                    (SELECT COUNT(*) FROM automation_runs WHERE idempotency_key='m1-key-1')",
            [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((jobs2, runs2), (1, 1), "重放不重复落库");
    }
}

// ═══ ：chunk_overrides 覆写编辑层——写闸/UPSERT/撤销/叠加/trim 幸存 ═══
#[cfg(test)]
mod b16_chunk_override_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    /// ST_HOME 夹具持锁全程 + Drop 清临时目录（票 H 粘性口径：不摘 env）；
    /// kernel.db 自建 chunks + chunk_overrides（旧夹具形态：覆写表写侧 handler 懒建
    /// 兜底亦可，此处显式建好聚焦行为断言）
    struct B16Env {
        _g: std::sync::MutexGuard<'static, ()>,
        dir: std::path::PathBuf,
    }
    impl B16Env {
        fn fx(tag: &str) -> B16Env {
            let lock = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let dir = std::env::temp_dir().join(format!("st_b16_{tag}_{}", &uuid_v4()[..8]));
            std::fs::create_dir_all(dir.join("home")).unwrap();
            std::fs::create_dir_all(dir.join("corpus/inbox")).unwrap();
            std::env::set_var("ST_HOME", dir.join("home").to_str().unwrap());
            let conn = Connection::open(dir.join("home/kernel.db")).unwrap();
            conn.execute_batch(
                "CREATE TABLE chunks(
                   id INTEGER PRIMARY KEY, file TEXT, section TEXT, type TEXT, date TEXT,
                   text TEXT, vector BLOB, vector_i8 BLOB, origin TEXT NOT NULL DEFAULT 'python',
                   alias_tokens TEXT NOT NULL DEFAULT '', occurred_start TEXT, occurred_end TEXT,
                   space_id TEXT NOT NULL DEFAULT 'default');
                 CREATE TABLE ingest_ledger(file TEXT PRIMARY KEY, sig TEXT, updated_at TEXT);").unwrap();
            conn.execute_batch(
                "INSERT INTO chunks(id,file,section,type,date,text) VALUES
                   (1,'b16-doc.md','s1','lib','2026-10-01','B16 原始块文本一'),
                   (2,'b16-doc.md','s2','lib','2026-10-01','B16 原始块文本二'),
                   (3,'b16-other.md','s1','lib','2026-10-01','B16 他文件块');").unwrap();
            drop(conn);
            std::fs::write(dir.join("corpus/inbox/b16-doc.md"), "# B16\nB16 原始块文本一\n\nB16 原始块文本二").unwrap();
            B16Env { _g: lock, dir }
        }
        fn db(&self) -> Connection { Connection::open(self.dir.join("home/kernel.db")).unwrap() }
    }
    impl Drop for B16Env {
        fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.dir); }
    }

    /// ST_FS_WRITE=1 置位守卫：Drop 摘除，开关态不外泄给并行/后续测试
    struct FsGateOn;
    impl FsGateOn { fn on() -> Self { std::env::set_var("ST_FS_WRITE", "1"); FsGateOn } }
    impl Drop for FsGateOn { fn drop(&mut self) { std::env::remove_var("ST_FS_WRITE"); } }

    async fn resp_of(r: axum::response::Response) -> (axum::http::StatusCode, serde_json::Value) {
        let st = r.status();
        let v = serde_json::from_slice(
            &axum::body::to_bytes(r.into_body(), usize::MAX).await.unwrap()).unwrap();
        (st, v)
    }

    /// 写闸关（缺省：无 env 无 config）→ 两写端点 403 同款中文文案；GET 预填读无闸照常
    #[tokio::test]
    async fn b16_gate_closed_write_endpoints_403_read_open() {
        let _e = B16Env::fx("gate");
        std::env::remove_var("ST_FS_WRITE"); // 防并行残留（守卫语义上不该有，双保险）
        let (st, v) = resp_of(chunk_override_api(Json(serde_json::json!(
            {"file": "b16-doc.md", "chunk_id": 1, "text": "覆写"}))).await).await;
        assert_eq!(st, axum::http::StatusCode::FORBIDDEN, "写闸关须 403: {v}");
        assert!(v["error"].as_str().unwrap_or("").contains("块覆写默认关闭"),
            "关闸文案与 fs_write 同款风格: {v}");
        let (st, v) = resp_of(chunk_override_delete_api(Json(serde_json::json!(
            {"file": "b16-doc.md", "chunk_id": 1}))).await).await;
        assert_eq!(st, axum::http::StatusCode::FORBIDDEN, "撤销端点同闸: {v}");
        // GET 预填读只读无闸
        let (st, _) = resp_of(chunk_override_get_api(axum::extract::Query(
            [("file".to_string(), "b16-doc.md".to_string()),
             ("chunk_id".to_string(), "1".to_string())].into_iter().collect())).await).await;
        assert_eq!(st, axum::http::StatusCode::OK, "预填读无闸: {st}");
        // fs_write_status 与写闸同一真相源：关=fs_write:false
        let v = fs_write_status_api().await.0;
        assert_eq!(v["fs_write"], serde_json::json!(false), "关闸状态面: {v}");
    }

    /// UPSERT 主链：首写 revision=1 + text_hash=sha256(原块全文)；再编辑 revision 递增
    /// 且覆写文更新；chunks.text 原封不动（安全约束测试）
    #[tokio::test]
    async fn b16_upsert_revision_increments_and_hash_matches_chunk_text() {
        let _e = B16Env::fx("upsert");
        let _g = FsGateOn::on();
        let (st, v) = resp_of(chunk_override_api(Json(serde_json::json!(
            {"file": "b16-doc.md", "chunk_id": 1, "text": "覆写一", "source": "test"}))).await).await;
        assert_eq!(st, axum::http::StatusCode::OK, "首写须 200: {v}");
        assert_eq!(v["ok"], serde_json::json!(true), "{v}");
        assert_eq!(v["revision"], serde_json::json!(1), "首写 revision=1: {v}");
        assert_eq!(v["text_hash"], serde_json::json!(chunk_text_hash("B16 原始块文本一")),
            "hash=sha256(原块全文): {v}");
        let (st, v2) = resp_of(chunk_override_api(Json(serde_json::json!(
            {"file": "b16-doc.md", "chunk_id": 1, "text": "覆写二"}))).await).await;
        assert_eq!(st, axum::http::StatusCode::OK);
        assert_eq!(v2["revision"], serde_json::json!(2), "再编辑 revision+1: {v2}");
        let (otext, rev): (String, i64) = _e.db().query_row(
            "SELECT override_text, revision FROM chunk_overrides WHERE file='b16-doc.md' AND text_hash=?",
            [&v["text_hash"].as_str().unwrap()], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((otext.as_str(), rev), ("覆写二", 2), "UPSERT 更新覆写文与版本");
        let raw: String = _e.db().query_row(
            "SELECT text FROM chunks WHERE id=1", [], |r| r.get(0)).unwrap();
        assert_eq!(raw, "B16 原始块文本一", "chunks.text 原封不动（禁 UPDATE 红线）");
        assert_eq!(fs_write_status_api().await.0["fs_write"], serde_json::json!(true),
            "开闸状态面与写侧同函数");
    }

    /// 校验面：块不存在 / file 与 chunk_id 不匹配 → 404；text 缺/空白 → 400；
    /// 非法文件名（路径穿越形态）→ 400
    #[tokio::test]
    async fn b16_validation_404_and_400() {
        let _e = B16Env::fx("valid");
        let _g = FsGateOn::on();
        // chunk_id 不存在
        let (st, v) = resp_of(chunk_override_api(Json(serde_json::json!(
            {"file": "b16-doc.md", "chunk_id": 999, "text": "覆写"}))).await).await;
        assert_eq!(st, axum::http::StatusCode::NOT_FOUND, "{v}");
        // id+file 不匹配（块 3 属他文件）
        let (st, v) = resp_of(chunk_override_api(Json(serde_json::json!(
            {"file": "b16-doc.md", "chunk_id": 3, "text": "覆写"}))).await).await;
        assert_eq!(st, axum::http::StatusCode::NOT_FOUND, "id+file 必须双匹配: {v}");
        // text 空白
        let (st, _) = resp_of(chunk_override_api(Json(serde_json::json!(
            {"file": "b16-doc.md", "chunk_id": 1, "text": "   "}))).await).await;
        assert_eq!(st, axum::http::StatusCode::BAD_REQUEST, "空白 text 400");
        // 非法文件名（穿越形态）
        let (st, _) = resp_of(chunk_override_api(Json(serde_json::json!(
            {"file": "../escape.md", "chunk_id": 1, "text": "覆写"}))).await).await;
        assert_eq!(st, axum::http::StatusCode::BAD_REQUEST, "非法文件名 400");
        // 撤销：块不存在 404；无覆写行 404
        let (st, _) = resp_of(chunk_override_delete_api(Json(serde_json::json!(
            {"file": "b16-doc.md", "chunk_id": 999}))).await).await;
        assert_eq!(st, axum::http::StatusCode::NOT_FOUND, "块不存在 404");
        let (st, v) = resp_of(chunk_override_delete_api(Json(serde_json::json!(
            {"file": "b16-doc.md", "chunk_id": 1}))).await).await;
        assert_eq!(st, axum::http::StatusCode::NOT_FOUND, "无覆写行 404: {v}");
        assert!(v["error"].as_str().unwrap_or("").contains("无覆写记录"), "可读文案: {v}");
    }

    /// 撤销闭环：写 → 删（ok）→ 再删 404；检索侧叠加随撤销消失（见 retrieval 组同款）
    #[tokio::test]
    async fn b16_delete_reverts_to_original() {
        let _e = B16Env::fx("del");
        let _g = FsGateOn::on();
        let (_, v) = resp_of(chunk_override_api(Json(serde_json::json!(
            {"file": "b16-doc.md", "chunk_id": 2, "text": "待撤销覆写"}))).await).await;
        assert_eq!(v["revision"], serde_json::json!(1), "{v}");
        let (st, v) = resp_of(chunk_override_delete_api(Json(serde_json::json!(
            {"file": "b16-doc.md", "chunk_id": 2}))).await).await;
        assert_eq!(st, axum::http::StatusCode::OK, "撤销 ok: {v}");
        assert_eq!(v["deleted"], serde_json::json!(1));
        let n: i64 = _e.db().query_row("SELECT COUNT(*) FROM chunk_overrides", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0, "覆写行已物理删除");
    }

    /// source_detail 块预览叠加：覆写命中块 preview 换覆写文 + overridden/override_revision
    /// 标记 + 全文 override_text；未覆写块零变化（无标记键）
    #[tokio::test]
    async fn b16_source_detail_marks_overridden_blocks() {
        let _e = B16Env::fx("detail");
        let _g = FsGateOn::on();
        let (_, _) = resp_of(chunk_override_api(Json(serde_json::json!(
            {"file": "b16-doc.md", "chunk_id": 1, "text": "B16 已修正的块文本一（详情可见）"}))).await).await;
        let (st, v) = resp_of(source_detail_api(axum::http::HeaderMap::new(),
            axum::http::Uri::default(),
            axum::extract::Path("b16-doc.md".to_string())).await).await;
        assert_eq!(st, axum::http::StatusCode::OK);
        let parse = v["parse"].as_array().unwrap();
        assert_eq!(parse.len(), 2, "两块全列: {v}");
        let first = parse.iter().find(|b| b["rowid"] == serde_json::json!(1)).unwrap();
        assert_eq!(first["overridden"], serde_json::json!(true), "覆写标记: {v}");
        assert_eq!(first["override_revision"], serde_json::json!(1), "版本标记: {v}");
        assert!(first["preview"].as_str().unwrap_or("").starts_with("B16 已修正"),
            "preview 换覆写文: {first}");
        assert_eq!(first["override_text"], serde_json::json!("B16 已修正的块文本一（详情可见）"),
            "全文 override_text 供编辑预填");
        let second = parse.iter().find(|b| b["rowid"] == serde_json::json!(2)).unwrap();
        assert!(second.get("overridden").is_none(), "未覆写块零变化: {second}");
        assert_eq!(second["preview"], serde_json::json!("B16 原始块文本二"),
            "未覆写块 preview 仍原文（substr 200 字符同义）");
    }

    /// trim 幸存契约：overridden/override_revision 与 uri 同属出处保留面——trim_slim_hits
    /// 黑名单剥除集不含（api_native.rs 不在此处文件域，契约以本测试钉死）
    #[test]
    fn b16_overridden_markers_survive_trim_slim_hits() {
        let long = "覆".repeat(260);
        let hit = serde_json::json!({
            "kind": "chunk", "id": 1, "uri": "mem://source/b16.md", "file": "b16.md",
            "text": long, "overridden": true, "override_revision": 3, "score": 0.9});
        let kept = crate::api_native::trim_slim_hits(vec![hit], 4);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0]["overridden"], serde_json::json!(true), "overridden 幸存: {kept:?}");
        assert_eq!(kept[0]["override_revision"], serde_json::json!(3), "override_revision 幸存: {kept:?}");
        assert!(kept[0]["text"].as_str().unwrap_or("").chars().count() <= 201,
            "正文照常截 200（覆写文同样受截断契约管）");
        assert_eq!(kept[0]["uri"], serde_json::json!("mem://source/b16.md"), "出处面同锚");
    }
}

#[cfg(test)]
mod lineage_v2_and_chain_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    fn setup_lineage_db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE spaces(id TEXT PRIMARY KEY, name TEXT, sharing TEXT DEFAULT 'private');
             INSERT INTO spaces(id, name, sharing) VALUES('alpha','Alpha','private'),('beta','Beta','private'),('pub','Pub','shared');
             CREATE TABLE memories(
               id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
               importance REAL DEFAULT 0.5, labels TEXT DEFAULT '', source_ref TEXT DEFAULT '',
               created_at TEXT DEFAULT '', status TEXT DEFAULT 'active', supersedes TEXT DEFAULT '',
               owner TEXT DEFAULT 'shared', last_confirmed TEXT DEFAULT '',
               claim_status TEXT DEFAULT 'asserted', relation TEXT DEFAULT '',
               is_latest INTEGER DEFAULT 1, valid_from TEXT DEFAULT '', valid_to TEXT DEFAULT '',
               follow_up_at TEXT DEFAULT '', source_grounding TEXT DEFAULT '',
               space_id TEXT DEFAULT 'default');
             CREATE TABLE links(
               src TEXT, dst TEXT, relation TEXT, title TEXT DEFAULT '',
               created_at TEXT DEFAULT '', confidence REAL DEFAULT 1.0, status TEXT DEFAULT 'active');
             CREATE TABLE crystals(
               id TEXT PRIMARY KEY, title TEXT, content TEXT, mem_ids TEXT DEFAULT '',
               score REAL DEFAULT 0.8, updated_at TEXT DEFAULT '', archived INTEGER DEFAULT 0);",
        )
        .unwrap();
        conn.execute_batch(
            "INSERT INTO memories(id,title,content,type,importance,created_at,status,supersedes,is_latest,space_id) VALUES
               ('m1','偏好 v1 喜欢短句','回答用短句','preference',0.6,'2026-12-01T00:00:00Z','superseded','m2',0,'alpha'),
               ('m2','偏好 v2 少用专业词','短句且少用术语','preference',0.7,'2026-12-05T00:00:00Z','superseded','m3',0,'alpha'),
               ('m3','偏好 v3 结合例子说明','短句+少术语+举例','preference',0.9,'2026-12-10T00:00:00Z','active','',1,'alpha'),
               ('s1','语义起点 缓存策略','基础缓存设计','decision',0.8,'2026-12-02T00:00:00Z','active','',1,'alpha'),
               ('s2','语义补充 双写一致性','补充双写细节','fact',0.85,'2026-12-06T00:00:00Z','active','',1,'alpha'),
               ('b_sec','BETA-机密演进旧','他空间旧','fact',0.9,'2026-12-03T00:00:00Z','superseded','m3',0,'beta'),
               ('c1','环节点一','环测试1','fact',0.5,'2026-12-04T00:00:00Z','superseded','c2',0,'alpha'),
               ('c2','环节点二','环测试2','fact',0.5,'2026-12-05T00:00:00Z','superseded','c1',0,'alpha');
             INSERT INTO links(src,dst,relation,created_at,status) VALUES
               ('s2','s1','enriches','2026-12-06T00:00:00Z','active'),
               ('b_sec','s1','challenges','2026-12-06T00:00:00Z','active'),
               ('s1','cry_1','crystallized_from','2026-12-07T00:00:00Z','active');
             INSERT INTO crystals(id,title,content,score,updated_at,archived) VALUES
               ('cry_1','缓存设计结晶','结晶总结',0.92,'2026-12-07T00:00:00Z',0);",
        )
        .unwrap();
        conn
    }

    #[test]
    fn lineage_v2_edges_first_clusters_and_space_scope() {
        let conn = setup_lineage_db();
        let scope = crate::RemotePrincipal {
            user: "ed1".into(),
            role: "editor".into(),
            spaces: vec!["alpha".into()],
            retrieval_mode: "merged".into(),
        };

        // 1) 全量模式（不含他空间 b_sec）：应分出 3 簇（evolves 链 + 环簇 + 语义簇），且方向为旧→新
        let v = query_lineage_v2_on(&conn, Some(&scope), "all", "", "s2", 40, 36);
        assert_eq!(v["ok"], serde_json::json!(true));
        let clusters = v["clusters"].as_array().unwrap();
        assert_eq!(clusters.len(), 3, "应形成 3 个独立连通簇: {v}");
        // focus='s2' 所在簇排第一
        assert_eq!(clusters[0]["has_focus"], serde_json::json!(true), "{v}");
        assert!(clusters[0]["nodes"].as_array().unwrap().iter().all(|n| n["id"] != "b_sec"),
            "不得泄漏他空间 b_sec 节点: {v}");

        // 2) evolves 模式校验旧→新方向（m1 -> m2 -> m3）
        let ev = query_lineage_v2_on(&conn, Some(&scope), "evolves", "偏好", "", 40, 36);
        let ec = ev["clusters"].as_array().unwrap();
        assert_eq!(ec.len(), 1, "关键词搜'偏好'仅命中演化簇: {ev}");
        let edges = ec[0]["edges"].as_array().unwrap();
        assert!(edges.iter().any(|e| e["source"] == "m1" && e["target"] == "m2" && e["rel"] == "evolves"));
        assert!(edges.iter().any(|e| e["source"] == "m2" && e["target"] == "m3" && e["rel"] == "evolves"));
        assert!(!edges.iter().any(|e| e["source"] == "b_sec"), "不得包含 beta 跨空间边: {ev}");

        // 3) max_nodes 截断应保连通核而不崩
        let trunc = query_lineage_v2_on(&conn, None, "evolves", "", "m1", 40, 2);
        let tc = trunc["clusters"].as_array().unwrap().iter().find(|c| c["has_focus"] == true).unwrap();
        assert!(tc["nodes"].as_array().unwrap().len() <= 5, "max_nodes clamp 5..80 下不崩溃");

        // 4) crystal 模式
        let cv = query_lineage_v2_on(&conn, Some(&scope), "crystal", "", "", 40, 36);
        let cc = cv["clusters"].as_array().unwrap();
        assert_eq!(cc.len(), 1, "仅命中带授权端点的结晶簇: {cv}");
        assert_eq!(cc[0]["edges"][0]["rel"], serde_json::json!("crystal"));
        assert_eq!(cc[0]["edges"][0]["target"], serde_json::json!("cry_1"));
    }

    #[tokio::test]
    async fn memory_detail_populates_evolution_chain_and_hides_cross_space() {
        let _lock = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_lin_chain_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        Connection::open(dir.join("kernel.db")).unwrap().execute_batch("PRAGMA journal_mode=WAL;").unwrap();
        let mem = Connection::open(dir.join("memory.db")).unwrap();
        mem.execute_batch(
            "CREATE TABLE spaces(id TEXT PRIMARY KEY, name TEXT, sharing TEXT DEFAULT 'private');
             INSERT INTO spaces(id, name, sharing) VALUES('alpha','Alpha','private'),('beta','Beta','private');
             CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
               importance REAL DEFAULT 0.5, labels TEXT DEFAULT '', source_ref TEXT DEFAULT '',
               created_at TEXT DEFAULT '', status TEXT DEFAULT 'active', supersedes TEXT DEFAULT '',
               owner TEXT DEFAULT 'shared', last_confirmed TEXT DEFAULT '',
               is_latest INTEGER DEFAULT 1, valid_from TEXT DEFAULT '', valid_to TEXT DEFAULT '',
               relation TEXT DEFAULT '', follow_up_at TEXT DEFAULT '', source_grounding TEXT DEFAULT '',
               space_id TEXT DEFAULT 'default');
             CREATE TABLE links(src TEXT, dst TEXT, relation TEXT, created_at TEXT,
               confidence REAL DEFAULT 1.0, status TEXT DEFAULT 'active');
             INSERT INTO memories(id,title,content,type,source_ref,created_at,status,supersedes,is_latest,space_id) VALUES
               ('v1','初版规矩','正文1','preference','corpus/inbox/s.md#message-1','2026-12-01','superseded','v2',0,'alpha'),
               ('v2','二版规矩','正文2','preference','corpus/inbox/s.md#message-2','2026-12-02','active','',1,'alpha'),
               ('v_sec','他空间秘密','秘密','preference','','2026-12-03','superseded','v2',0,'beta');",
        )
        .unwrap();
        std::fs::write(dir.join("remote_access.json"),
            r#"{"enabled":true,"users":{"ed1":{"key":"k_chain_ed","role":"editor","spaces":["alpha"],"enabled":true}}}"#
        ).unwrap();

        let mut h = axum::http::HeaderMap::new();
        h.insert("x-shutong-key", axum::http::HeaderValue::from_static("k_chain_ed"));
        let mut q = std::collections::HashMap::new();
        q.insert("id".to_string(), "v2".to_string());
        let resp = memory_detail_api(h, axum::http::Uri::default(), axum::extract::Query(q)).await;
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
        let body: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap(),
        )
        .unwrap();

        assert_eq!(body["memory"]["source_ref"], serde_json::json!("corpus/inbox/s.md#message-2"));
        let chain = body["chain"].as_array().unwrap();
        assert_eq!(chain.len(), 2, "只含同授权空间 v1→v2，隐藏 v_sec: {body}");
        assert_eq!(chain[0]["id"], serde_json::json!("v1"));
        assert_eq!(chain[1]["id"], serde_json::json!("v2"));
        assert_eq!(chain[1]["is_current"], serde_json::json!(true));
    }
}

#[cfg(test)]
mod evidence_drilldown_tests {
    use super::*;

    fn setup_evidence_dbs() -> (Connection, Connection) {
        let kconn = Connection::open_in_memory().unwrap();
        kconn
            .execute_batch(
                "CREATE TABLE session_index_parts (
                    file TEXT PRIMARY KEY,
                    session_key TEXT NOT NULL,
                    tool TEXT NOT NULL DEFAULT 'codex',
                    base_sid TEXT NOT NULL DEFAULT 'sid1',
                    part_num INTEGER NOT NULL DEFAULT 1,
                    space TEXT NOT NULL DEFAULT 'default',
                    date TEXT NOT NULL DEFAULT '2026-12-16',
                    title TEXT NOT NULL DEFAULT '',
                    summary TEXT NOT NULL DEFAULT '',
                    msg_count INTEGER NOT NULL DEFAULT 0,
                    size_bytes INTEGER NOT NULL DEFAULT 0,
                    mtime INTEGER NOT NULL DEFAULT 0
                 );
                 CREATE TABLE session_messages (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    session_key TEXT NOT NULL,
                    file TEXT NOT NULL,
                    part_num INTEGER NOT NULL,
                    file_index INTEGER NOT NULL,
                    role TEXT NOT NULL,
                    text TEXT NOT NULL,
                    text_truncated INTEGER NOT NULL DEFAULT 0,
                    mtime INTEGER NOT NULL DEFAULT 0,
                    UNIQUE(file, file_index)
                 );
                 CREATE TABLE chunks (
                    id INTEGER PRIMARY KEY,
                    file TEXT,
                    section TEXT,
                    type TEXT,
                    date TEXT,
                    text TEXT,
                    space_id TEXT NOT NULL DEFAULT 'default'
                 );
                 INSERT INTO session_index_parts(file, session_key, space, date, msg_count) VALUES
                    ('2026-12-16-codex-session-alpha.md', 'codex:alpha-1', 'alpha', '2026-12-16', 3),
                    ('2026-12-16-codex-session-beta.md', 'codex:beta-secret', 'beta', '2026-12-16', 2);
                 INSERT INTO session_messages(session_key, file, part_num, file_index, role, text) VALUES
                    ('codex:alpha-1', '2026-12-16-codex-session-alpha.md', 1, 0, 'user', '为什么血缘图节点都挤在一起？'),
                    ('codex:alpha-1', '2026-12-16-codex-session-alpha.md', 1, 1, 'assistant', '因为缺少分层 DAG 布局：建议按层级与重心交叉最小化排布，同层间距固定为 24px。'),
                    ('codex:alpha-1', '2026-12-16-codex-session-alpha.md', 1, 2, 'user', '好，那我们就按这个分层方案改！'),
                    ('codex:beta-secret', '2026-12-16-codex-session-beta.md', 1, 0, 'user', 'beta 私密会话消息，绝对不能跨空间外泄');
                 INSERT INTO chunks(id, file, section, type, date, text, space_id) VALUES
                    (10, '01-arch.md', '架构原则', 'lib', '2026-12-10', '分模块职责说明：查询与写入分离，证据链不可变。', 'alpha'),
                    (20, '01-arch.md', '细节', 'lib', '2026-12-11', '回退策略：仅允许生成新修订，不得覆盖旧快照。', 'alpha'),
                    (30, 'notes/redis.md', '缓存章节', 'lib', '2026-12-12', 'Redis 命中率优化与分级淘汰规则。', 'alpha'),
                    (99, '2026-12-17-noise.md', '无关文档', 'note', '2026-12-17', '这里也有分层 DAG 布局四个字，但它是较新的无关笔记。', 'alpha'),
                    (100, 'beta-doc.md', '机密', 'lib', '2026-12-17', '分层 DAG 布局 机密文案', 'beta');",
            )
            .unwrap();

        let mconn = Connection::open_in_memory().unwrap();
        mconn
            .execute_batch(
                "CREATE TABLE spaces(id TEXT PRIMARY KEY, name TEXT, sharing TEXT DEFAULT 'private');
                 INSERT INTO spaces(id, name, sharing) VALUES('alpha','Alpha','private'),('beta','Beta','private');",
            )
            .unwrap();
        (kconn, mconn)
    }

    #[test]
    fn parse_source_ref_anchor_handles_all_supported_formats() {
        let a1 = parse_source_ref_anchor("corpus/inbox/2026-12-16-codex-session-alpha.md#message-1").unwrap();
        assert_eq!(a1.bare_file, "2026-12-16-codex-session-alpha.md");
        assert_eq!(a1.msg_index, Some(1));
        assert!(a1.is_session_file);

        let a2 = parse_source_ref_anchor("corpus/inbox/01-arch.md#chunk-20").unwrap();
        assert_eq!(a2.bare_file, "01-arch.md");
        assert_eq!(a2.chunk_index, Some(20));
        assert!(!a2.is_session_file);

        let a3 = parse_source_ref_anchor("lib-distill:2026-12-16-codex-session-alpha.md").unwrap();
        assert_eq!(a3.bare_file, "2026-12-16-codex-session-alpha.md");
        assert!(a3.msg_index.is_none());
        assert!(a3.is_session_file);

        let a4 = parse_source_ref_anchor("lib-distill:notes/redis.md").unwrap();
        assert_eq!(a4.rel_path, "notes/redis.md");
        assert_eq!(a4.bare_file, "redis.md");
        assert!(!a4.is_session_file);

        assert!(parse_source_ref_anchor("").is_none());
        assert!(parse_source_ref_anchor("agent-run:job-123").is_none());
    }

    #[test]
    fn evidence_resolves_exact_session_turn_and_context() {
        let (kconn, mconn) = setup_evidence_dbs();
        let scope = crate::RemotePrincipal {
            user: "ed1".into(),
            role: "editor".into(),
            spaces: vec!["alpha".into()],
            retrieval_mode: "merged".into(),
        };

        // 1) 精确消息锚点 #message-1 + ±1 上下文 + 深链 URI
        let (ev, denied) = resolve_memory_evidence(
            &kconn,
            &mconn,
            "corpus/inbox/2026-12-16-codex-session-alpha.md#message-1",
            "血缘图布局决定",
            3,
            Some(&scope),
            true,
        );
        assert!(!denied);
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0]["match_kind"], serde_json::json!("exact_source"));
        assert_eq!(ev[0]["uri"], serde_json::json!("mem://thread/2026-12-16-codex-session-alpha.md/message/1"));
        assert_eq!(ev[0]["session_key"], serde_json::json!("codex:alpha-1"));
        assert_eq!(ev[0]["file_index"], serde_json::json!(1));
        assert!(ev[0]["snippet"].as_str().unwrap().contains("重心交叉最小化"));
        let ctx = ev[0]["context"].as_array().unwrap();
        assert_eq!(ctx.len(), 2);
        assert_eq!(ctx[0]["position"], serde_json::json!("prev"));
        assert_eq!(ctx[0]["file_index"], serde_json::json!(0));
        assert_eq!(ctx[1]["position"], serde_json::json!("next"));
        assert_eq!(ctx[1]["file_index"], serde_json::json!(2));

        // 2) lib-distill:*-session-*.md 无行号时也能在同一会话里按标题匹配出 #1
        let (ev2, _) = resolve_memory_evidence(
            &kconn,
            &mconn,
            "lib-distill:2026-12-16-codex-session-alpha.md",
            "分层 DAG 布局规范",
            3,
            Some(&scope),
            true,
        );
        assert_eq!(ev2.len(), 1);
        assert_eq!(ev2[0]["match_kind"], serde_json::json!("exact_source"));
        assert_eq!(ev2[0]["session_key"], serde_json::json!("codex:alpha-1"));
        assert_eq!(ev2[0]["file_index"], serde_json::json!(1));
        assert_eq!(ev2[0]["uri"], serde_json::json!("mem://thread/2026-12-16-codex-session-alpha.md/message/1"));

        // 3) 超长消息截断安全性（>4000 字）
        let long_txt = "长消息正文X".repeat(900);
        kconn.execute(
            "INSERT INTO session_messages(session_key, file, part_num, file_index, role, text) VALUES(?1,?2,1,3,'assistant',?3)",
            rusqlite::params!["codex:alpha-1", "2026-12-16-codex-session-alpha.md", long_txt],
        ).unwrap();
        let (ev_long, _) = resolve_memory_evidence(
            &kconn,
            &mconn,
            "corpus/inbox/2026-12-16-codex-session-alpha.md#message-3",
            "长消息",
            1,
            Some(&scope),
            false,
        );
        assert_eq!(ev_long.len(), 1);
        assert!(ev_long[0]["snippet"].as_str().unwrap().chars().count() <= 401);
    }

    #[test]
    fn evidence_resolves_exact_doc_file_and_falls_back_to_title_like() {
        let (kconn, mconn) = setup_evidence_dbs();

        // 1) lib-distill:<doc>.md 精确限定 01-arch.md，不被更新的 -noise.md 抢占
        let (ev, _) = resolve_memory_evidence(
            &kconn,
            &mconn,
            "lib-distill:01-arch.md",
            "证据链不可变原则",
            3,
            None,
            true,
        );
        assert!(!ev.is_empty());
        assert!(ev.iter().all(|e| e["file"] == "01-arch.md"));
        assert_eq!(ev[0]["match_kind"], serde_json::json!("exact_source"));

        // 2) 子目录相对路径 lib-distill:notes/redis.md 精确命中且输出 #c30 深链
        let (ev_sub, _) = resolve_memory_evidence(
            &kconn,
            &mconn,
            "lib-distill:notes/redis.md",
            "Redis 缓存",
            2,
            None,
            true,
        );
        assert_eq!(ev_sub.len(), 1);
        assert_eq!(ev_sub[0]["file"], serde_json::json!("notes/redis.md"));
        assert_eq!(ev_sub[0]["uri"], serde_json::json!("mem://source/notes%2Fredis.md#c30"));

        // 3) #chunk-20 精准命中 id=20 并带 #c20 深链
        let (ev_chunk, _) = resolve_memory_evidence(
            &kconn,
            &mconn,
            "corpus/inbox/01-arch.md#chunk-20",
            "回退策略",
            3,
            None,
            true,
        );
        assert_eq!(ev_chunk.len(), 1);
        assert_eq!(ev_chunk[0]["uri"], serde_json::json!("mem://source/01-arch.md#c20"));
        assert!(ev_chunk[0]["snippet"].as_str().unwrap().contains("不得覆盖旧快照"));

        // 4) source_ref 为空或无源文件格式时，回退 title LIKE（本机可见全空间；受限身份仅见授权空间）
        let (fb_root, _) = resolve_memory_evidence(
            &kconn,
            &mconn,
            "agent-run:r1",
            "分层 DAG 布局",
            2,
            None,
            true,
        );
        assert_eq!(fb_root.len(), 2);
        assert_eq!(fb_root[0]["match_kind"], serde_json::json!("title_fallback"));

        let scope = crate::RemotePrincipal {
            user: "ed1".into(),
            role: "editor".into(),
            spaces: vec!["alpha".into()],
            retrieval_mode: "merged".into(),
        };
        let (fb, _) = resolve_memory_evidence(
            &kconn,
            &mconn,
            "agent-run:r1",
            "分层 DAG 布局",
            2,
            Some(&scope),
            true,
        );
        assert_eq!(fb.len(), 1);
        assert_eq!(fb[0]["match_kind"], serde_json::json!("title_fallback"));
        assert_eq!(fb[0]["file"], serde_json::json!("2026-12-17-noise.md"));
    }

    #[test]
    fn evidence_respects_space_scope_on_session_drilldown() {
        let (kconn, mconn) = setup_evidence_dbs();
        let scope = crate::RemotePrincipal {
            user: "ed1".into(),
            role: "editor".into(),
            spaces: vec!["alpha".into()],
            retrieval_mode: "merged".into(),
        };

        // 跨空间引用 beta 会话时必须被拦截，且不得借 title_fallback 偷看 beta chunks
        let (ev_sess, denied_sess) = resolve_memory_evidence(
            &kconn,
            &mconn,
            "corpus/inbox/2026-12-16-codex-session-beta.md#message-0",
            "分层 DAG 布局",
            3,
            Some(&scope),
            true,
        );
        assert!(denied_sess);
        assert!(ev_sess.is_empty(), "禁止跨空间下钻会话证据: {ev_sess:?}");

        let (ev_doc, denied_doc) = resolve_memory_evidence(
            &kconn,
            &mconn,
            "lib-distill:beta-doc.md",
            "分层 DAG 布局",
            3,
            Some(&scope),
            true,
        );
        assert!(denied_doc);
        assert!(ev_doc.is_empty(), "禁止跨空间下钻文档证据: {ev_doc:?}");
    }

    #[tokio::test]
    async fn memory_detail_api_emits_exact_evidence_and_blocks_cross_space() {
        let _lock = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_ev_detail_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());

        let kconn = Connection::open(dir.join("kernel.db")).unwrap();
        kconn.execute_batch(
            "CREATE TABLE session_index_parts(file TEXT PRIMARY KEY, session_key TEXT, tool TEXT, base_sid TEXT, part_num INTEGER, space TEXT, date TEXT, title TEXT, summary TEXT, msg_count INTEGER, size_bytes INTEGER, mtime INTEGER);
             CREATE TABLE session_messages(id INTEGER PRIMARY KEY AUTOINCREMENT, session_key TEXT, file TEXT, part_num INTEGER, file_index INTEGER, role TEXT, text TEXT, text_truncated INTEGER DEFAULT 0, mtime INTEGER DEFAULT 0);
             CREATE TABLE chunks(id INTEGER PRIMARY KEY, file TEXT, section TEXT, type TEXT, date TEXT, text TEXT, space_id TEXT DEFAULT 'default');
             INSERT INTO session_index_parts(file,session_key,tool,base_sid,part_num,space,date,msg_count)
               VALUES('2026-12-16-codex-session-alpha.md','codex:alpha-1','codex','alpha-1',1,'alpha','2026-12-16',2);
             INSERT INTO session_messages(session_key,file,part_num,file_index,role,text) VALUES
               ('codex:alpha-1','2026-12-16-codex-session-alpha.md',1,0,'user','问题背景'),
               ('codex:alpha-1','2026-12-16-codex-session-alpha.md',1,1,'assistant','定稿结论：采用两级精确下钻');",
        ).unwrap();

        let mem = Connection::open(dir.join("memory.db")).unwrap();
        mem.execute_batch(
            "CREATE TABLE spaces(id TEXT PRIMARY KEY, name TEXT, sharing TEXT DEFAULT 'private');
             INSERT INTO spaces(id,name,sharing) VALUES('alpha','Alpha','private'),('beta','Beta','private');
             CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
               importance REAL DEFAULT 0.5, labels TEXT DEFAULT '', source_ref TEXT DEFAULT '',
               created_at TEXT DEFAULT '', status TEXT DEFAULT 'active', supersedes TEXT DEFAULT '',
               owner TEXT DEFAULT 'shared', last_confirmed TEXT DEFAULT '',
               is_latest INTEGER DEFAULT 1, valid_from TEXT DEFAULT '', valid_to TEXT DEFAULT '',
               relation TEXT DEFAULT '', follow_up_at TEXT DEFAULT '', source_grounding TEXT DEFAULT '',
               space_id TEXT DEFAULT 'default');
             CREATE TABLE links(src TEXT, dst TEXT, relation TEXT, created_at TEXT, confidence REAL DEFAULT 1.0, status TEXT DEFAULT 'active');
             INSERT INTO memories(id,title,content,type,source_ref,source_grounding,space_id)
               VALUES('m_ev','下钻规则','正文','decision','corpus/inbox/2026-12-16-codex-session-alpha.md#message-1','确认示例规则','alpha');",
        ).unwrap();

        std::fs::write(
            dir.join("remote_access.json"),
            r#"{"enabled":true,"users":{"ed1":{"key":"k_ev_ed","role":"editor","spaces":["alpha"],"enabled":true}}}"#,
        ).unwrap();

        let mut h = axum::http::HeaderMap::new();
        h.insert("x-shutong-key", axum::http::HeaderValue::from_static("k_ev_ed"));
        let mut q = std::collections::HashMap::new();
        q.insert("id".to_string(), "m_ev".to_string());
        let resp = memory_detail_api(h, axum::http::Uri::default(), axum::extract::Query(q)).await;
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
        let body: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap(),
        ).unwrap();
        let ev = body["evidence"].as_array().unwrap();
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0]["match_kind"], serde_json::json!("exact_source"));
        assert_eq!(ev[0]["session_key"], serde_json::json!("codex:alpha-1"));
        assert_eq!(ev[0]["file_index"], serde_json::json!(1));
        assert_eq!(ev[0]["context"][0]["position"], serde_json::json!("prev"));
    }

    #[tokio::test]
    async fn memory_edit_and_rollback_endpoints_require_root_and_emit_revisions() {
        let _lock = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_e2_http_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());

        let kconn = Connection::open(dir.join("kernel.db")).unwrap();
        kconn.execute_batch(
            "CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
               importance REAL, labels TEXT, status TEXT, vector BLOB, origin TEXT,
               space_id TEXT DEFAULT 'default', rev INTEGER DEFAULT 1, source_ref TEXT);
             CREATE TABLE outbox(event_id TEXT PRIMARY KEY, space_id TEXT, object_type TEXT,
               object_id TEXT, op TEXT, base_revision INTEGER, revision INTEGER,
               payload TEXT, created_at TEXT);",
        ).unwrap();
        let mem = Connection::open(dir.join("memory.db")).unwrap();
        mem.execute_batch(
            "CREATE TABLE spaces(id TEXT PRIMARY KEY, name TEXT, sharing TEXT DEFAULT 'private');
             INSERT INTO spaces(id,name,sharing) VALUES('default','Default','private');
             CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
               importance REAL DEFAULT 0.5, labels TEXT DEFAULT '', source_ref TEXT DEFAULT '',
               created_at TEXT DEFAULT '', status TEXT DEFAULT 'active', supersedes TEXT DEFAULT '',
               owner TEXT DEFAULT 'shared', last_confirmed TEXT DEFAULT '',
               is_latest INTEGER DEFAULT 1, valid_from TEXT DEFAULT '', valid_to TEXT DEFAULT '',
               relation TEXT DEFAULT '', follow_up_at TEXT DEFAULT '', source_grounding TEXT DEFAULT '',
               space_id TEXT DEFAULT 'default');
             CREATE TABLE links(src TEXT, dst TEXT, relation TEXT, created_at TEXT, confidence REAL DEFAULT 1.0, status TEXT DEFAULT 'active');
             INSERT INTO memories(id,title,content,type,labels,created_at,space_id)
               VALUES('m_http','初始标题','初始正文','decision','标签A','2026-12-10','default');",
        ).unwrap();
        kconn.execute(
            "INSERT INTO memories(id,title,content,type,importance,labels,status,origin,space_id,rev)
             VALUES('m_http','初始标题','初始正文','decision',0.5,'标签A','active','desktop','default',1)",
            [],
        ).unwrap();
        std::fs::write(
            dir.join("remote_access.json"),
            r#"{"enabled":true,"users":{"ed1":{"key":"k_e2_remote","role":"editor","spaces":["default"],"enabled":true}}}"#,
        ).unwrap();

        // 1) 身份密钥调用 edit / rollback 必须 403 拦截
        let mut rh = axum::http::HeaderMap::new();
        rh.insert("x-shutong-key", axum::http::HeaderValue::from_static("k_e2_remote"));
        let r_edit_deny = memory_edit_api(
            rh.clone(),
            axum::http::Uri::default(),
            Json(serde_json::json!({"id":"m_http","body":"越权改写"})),
        ).await;
        assert_eq!(r_edit_deny.status(), axum::http::StatusCode::FORBIDDEN);
        let r_rb_deny = memory_rollback_api(
            rh,
            axum::http::Uri::default(),
            Json(serde_json::json!({"id":"m_http","target_rev":1})),
        ).await;
        assert_eq!(r_rb_deny.status(), axum::http::StatusCode::FORBIDDEN);

        // 2) 本机编辑 -> 详情返回 revisions [v1, v2] -> 回滚到 v1 生成 v3
        let r_edit = memory_edit_api(
            axum::http::HeaderMap::new(),
            axum::http::Uri::default(),
            Json(serde_json::json!({"id":"m_http","title":"二版标题","body":"二版正文","reason":"补细节"})),
        ).await;
        assert_eq!(r_edit.status(), axum::http::StatusCode::OK);

        let mut q = std::collections::HashMap::new();
        q.insert("id".to_string(), "m_http".to_string());
        let det1 = memory_detail_api(axum::http::HeaderMap::new(), axum::http::Uri::default(), axum::extract::Query(q.clone())).await;
        let b1: serde_json::Value = serde_json::from_slice(&axum::body::to_bytes(det1.into_body(), usize::MAX).await.unwrap()).unwrap();
        assert_eq!(b1["revisions"].as_array().unwrap().len(), 2);
        assert_eq!(b1["revisions"][0]["op"], serde_json::json!("baseline"));
        assert_eq!(b1["revisions"][1]["op"], serde_json::json!("edit"));

        let r_rb = memory_rollback_api(
            axum::http::HeaderMap::new(),
            axum::http::Uri::default(),
            Json(serde_json::json!({"id":"m_http","target_rev":1})),
        ).await;
        assert_eq!(r_rb.status(), axum::http::StatusCode::OK);
        let det2 = memory_detail_api(axum::http::HeaderMap::new(), axum::http::Uri::default(), axum::extract::Query(q)).await;
        let b2: serde_json::Value = serde_json::from_slice(&axum::body::to_bytes(det2.into_body(), usize::MAX).await.unwrap()).unwrap();
        assert_eq!(b2["memory"]["content"], serde_json::json!("初始正文"));
        assert_eq!(b2["revisions"].as_array().unwrap().len(), 3);
        assert_eq!(b2["revisions"][2]["op"], serde_json::json!("rollback"));
    }

    #[tokio::test]
    async fn memory_detail_api_emits_scope_and_source_trust() {
        let _lock = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_e3_det_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());

        let kconn = Connection::open(dir.join("kernel.db")).unwrap();
        kconn.execute_batch(
            "CREATE TABLE session_index_parts(file TEXT PRIMARY KEY, session_key TEXT, tool TEXT, base_sid TEXT, part_num INTEGER, space TEXT, date TEXT, title TEXT, summary TEXT, msg_count INTEGER, size_bytes INTEGER, mtime INTEGER);
             CREATE TABLE session_messages(id INTEGER PRIMARY KEY AUTOINCREMENT, session_key TEXT, file TEXT, part_num INTEGER, file_index INTEGER, role TEXT, text TEXT, text_truncated INTEGER DEFAULT 0, mtime INTEGER DEFAULT 0);
             CREATE TABLE chunks(id INTEGER PRIMARY KEY, file TEXT, section TEXT, type TEXT, date TEXT, text TEXT, space_id TEXT DEFAULT 'default');",
        ).unwrap();
        let mem = Connection::open(dir.join("memory.db")).unwrap();
        mem.execute_batch(
            "CREATE TABLE spaces(id TEXT PRIMARY KEY, name TEXT, sharing TEXT DEFAULT 'private');
             INSERT INTO spaces(id,name,sharing) VALUES('default','Default','private');
             CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
               importance REAL DEFAULT 0.5, labels TEXT DEFAULT '', source_ref TEXT DEFAULT '',
               created_at TEXT DEFAULT '', status TEXT DEFAULT 'active', supersedes TEXT DEFAULT '',
               owner TEXT DEFAULT 'shared', last_confirmed TEXT DEFAULT '',
               is_latest INTEGER DEFAULT 1, valid_from TEXT DEFAULT '', valid_to TEXT DEFAULT '',
               relation TEXT DEFAULT '', follow_up_at TEXT DEFAULT '', source_grounding TEXT DEFAULT '',
               space_id TEXT DEFAULT 'default', scope TEXT NOT NULL DEFAULT '');
             CREATE TABLE links(src TEXT, dst TEXT, relation TEXT, created_at TEXT, confidence REAL DEFAULT 1.0, status TEXT DEFAULT 'active');
             INSERT INTO memories(id,title,content,type,source_ref,space_id,scope) VALUES
               ('m_ext','外链笔记','来自网页','fact','https://example.com/a','default','code'),
               ('m_loc','本地决策','来自会话','decision','corpus/inbox/2026-12-16-codex-session-a.md#message-0','default','chat');",
        ).unwrap();

        let mut q1 = std::collections::HashMap::new();
        q1.insert("id".to_string(), "m_ext".to_string());
        let d1 = memory_detail_api(axum::http::HeaderMap::new(), axum::http::Uri::default(), axum::extract::Query(q1)).await;
        let b1: serde_json::Value = serde_json::from_slice(&axum::body::to_bytes(d1.into_body(), usize::MAX).await.unwrap()).unwrap();
        assert_eq!(b1["memory"]["scope"], serde_json::json!("code"));
        assert_eq!(b1["memory"]["source_trust"], serde_json::json!("restricted"));

        let mut q2 = std::collections::HashMap::new();
        q2.insert("id".to_string(), "m_loc".to_string());
        let d2 = memory_detail_api(axum::http::HeaderMap::new(), axum::http::Uri::default(), axum::extract::Query(q2)).await;
        let b2: serde_json::Value = serde_json::from_slice(&axum::body::to_bytes(d2.into_body(), usize::MAX).await.unwrap()).unwrap();
        assert_eq!(b2["memory"]["scope"], serde_json::json!("chat"));
        assert_eq!(b2["memory"]["source_trust"], serde_json::json!("standard"));
    }

    #[test]
    fn t43_export_space_capsule_isolates_space_and_redacts_secrets() {
        let m = Connection::open_in_memory().unwrap();
        let k = Connection::open_in_memory().unwrap();
        m.execute_batch(
            "CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
               importance REAL, labels TEXT, created_at TEXT, status TEXT, space_id TEXT);
             INSERT INTO memories VALUES
               ('m_work', 'Auth key', 'Use token=secret12345 at /Users/alice/app', 'decision', 0.9, 'sec', '2026-12-28', 'active', 'work'),
               ('m_other', 'Private', 'Should not leak', 'fact', 0.5, '', '2026-12-28', 'active', 'personal');",
        ).unwrap();
        // Omit `valid_from` to match main's kernel.db schema and verify cross-space edges are excluded.
        k.execute_batch(
            "CREATE TABLE chunks(id INTEGER PRIMARY KEY, file TEXT, section TEXT, type TEXT, date TEXT, text TEXT, space_id TEXT);
             CREATE TABLE kg_entities(name TEXT PRIMARY KEY, type TEXT, desc TEXT, space_id TEXT, archived INTEGER DEFAULT 0);
             CREATE TABLE kg_relations(a TEXT, b TEXT, type TEXT, source TEXT, weight REAL, invalid_at TEXT);
             INSERT INTO chunks VALUES (1, 'a.md', 'sec', 'lib', '2026-12-28', 'hello /Users/alice/doc', 'work');
             INSERT INTO chunks VALUES (2, 'b.md', 'sec', 'lib', '2026-12-28', 'other space', 'personal');
             INSERT INTO kg_entities VALUES ('svc_a', 'SERVICE', 'desc', 'work', 0);
             INSERT INTO kg_entities VALUES ('svc_b', 'SERVICE', 'desc', 'work', 0);
             INSERT INTO kg_entities VALUES ('secret_ent', 'SERVICE', 'desc', 'personal', 0);
             INSERT INTO kg_relations VALUES ('svc_a', 'svc_b', 'DEPENDS_ON', 'doc', 1.0, '');
             INSERT INTO kg_relations VALUES ('svc_a', 'secret_ent', 'DEPENDS_ON', 'doc', 1.0, '');",
        ).unwrap();

        let out_db = std::env::temp_dir().join(format!("st_capsule_{}.db", std::process::id()));
        let res = export_space_capsule_to_file(&k, &m, "work", &out_db).unwrap();
        assert_eq!(res["counts"]["memories"], 1);
        assert_eq!(res["counts"]["chunks"], 1);
        assert_eq!(res["counts"]["entities"], 2);
        assert_eq!(res["counts"]["relations"], 1);

        let cap = Connection::open(&out_db).unwrap();
        let content: String = cap.query_row("SELECT content FROM memories WHERE id='m_work'", [], |r| r.get(0)).unwrap();
        assert!(!content.contains("secret12345"), "token must be redacted: {content}");
        assert!(!content.contains("/Users/alice"), "home path must be redacted: {content}");
        let n_personal: i64 = cap.query_row("SELECT COUNT(*) FROM memories WHERE space_id!='work'", [], |r| r.get(0)).unwrap();
        assert_eq!(n_personal, 0);
        let n_leak: i64 = cap.query_row("SELECT COUNT(*) FROM kg_relations WHERE b='secret_ent'", [], |r| r.get(0)).unwrap();
        assert_eq!(n_leak, 0, "cross-space entity names must not leak through relations");
        drop(cap);
        let _ = std::fs::remove_file(&out_db);
    }
}
