// ═══ （结构重分区第四步）：自 obs.rs 搬移模型下载+会话扫描+real_main（保持原有行为）═══
// 模块：bootstrap——机器身份+模型下载+会话扫描+主命令分发（启动引导域）。G4c 种子：
// device_id 自 agent.rs 搬入（agent/rules_api 裸调用方经根部 glob 供给恢复）。
// 搬移清单：model_status/start_model_download（模型下载）、walk/scan_tool_sessions/
// parse_codex_rollout/parse_zcode_model_io/session_scan_api（会话扫描）、real_main（主命令
// 分发器）。根部 glob 重导出（lib.rs `pub(crate) use bootstrap:*;`）：lib.rs 裸调用方
// （real_main/scan_tool_sessions/parse_*/session_scan_api 路由）供给自动恢复；本模块经
// `use crate:obs:{...}` 直连嵌入器族+CLI 命令族（import/search/recall/kg 等）。
use crate::{Connection, Path, export_dir, gguf_path, serve, uuid_v4};
use crate::session_scan::scan_tool_sessions;
use crate::agent::{list_pending, process_document, wiki_generate};
use crate::alias::alias_rebuild_native;
use crate::conn::{
    MODEL_DOWNLOADED, MODEL_DOWNLOADING, MODEL_ERROR, MODEL_SHA256, MODEL_TOTAL, MODEL_URL,
    crystal_run_enqueue, entities_delete_in, export_zip, forget_list, forget_restore,
    kernel_db, label_tokens, rename_label_tokens, wiki_topics_rebuild,
};
use crate::ingest::{anchor_body, ingest, refresh_kernel_native};
use crate::kg::{detect_communities, entities_rebuild, llmdbg};
use crate::log::log_event;
use crate::obs::{embeddbg, import, kg, queue, recall, remember, search, stats};
use crate::queue::{
    community_summaries_native, crystal_native, ingest_inbox_native, kg_extract_pending,
    kg_index_native, kg_invalidate, nmem_import_path, NmemImportOpts, task_result_json, wiki_batch_native,
};
use crate::retrieval::hybrid_search;
use crate::rules_api::{
    guidance_ensure, routes_add_on, routes_list_on, routes_rm_on, rules_act_on, rules_add_on,
    rules_budget, rules_budget_info, rules_render_markdown, rules_stack,
    rules_sync_args_specs, rules_sync_selected_specs,
};
use crate::util::{mem_db, row_ok};
use axum::Json;

/// ═══ ：同步基础设施（设备 ID + outbox 排队）═══
pub(crate) fn device_id() -> String {
    // expect 降级（B4 同纪律）——并行测试 env 竞态/盘故障下库不可达时，
    // 事件命名降级 dev_local 不 panic（生产影响=事件前缀暂失唯一性，库恢复即回正常；
    // 此前该 expect 是 outbox 测试并行模式偶发 panic 根因）
    let Ok(conn) = Connection::open(&kernel_db()) else { return "dev_local".to_string() };
    if let Ok(v) = conn.query_row(
        "SELECT value FROM sync_meta WHERE key='device_id'", [], |r| r.get::<_,String>(0)) {
        return v;
    }
    let id = format!("dev_{}", &uuid_v4()[..12]);
    conn.execute("INSERT OR REPLACE INTO sync_meta VALUES('device_id',?)", [&id]).inspect_err(|e| log_event("warn", "db-write", &e.to_string())).ok();
    id
}

pub(crate) fn model_status() -> serde_json::Value {
    use std::sync::atomic::Ordering;
    let installed = Path::new(&gguf_path()).exists();
    serde_json::json!({
        "installed": installed,
        "downloading": MODEL_DOWNLOADING.load(Ordering::Relaxed),
        "downloaded": MODEL_DOWNLOADED.load(Ordering::Relaxed),
        "total": MODEL_TOTAL.load(Ordering::Relaxed),
        "error": MODEL_ERROR.get_or_init(|| std::sync::Mutex::new(String::new()))
            .lock().map(|s| s.clone()).unwrap_or_default(),
    })
}

pub(crate) fn start_model_download() -> serde_json::Value {
    use std::sync::atomic::Ordering;
    if Path::new(&gguf_path()).exists() {
        return serde_json::json!({"ok": true, "installed": true});
    }
    if MODEL_DOWNLOADING.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst).is_err() {
        return serde_json::json!({"ok": true, "downloading": true});
    }
    MODEL_DOWNLOADED.store(0, Ordering::Relaxed);
    MODEL_TOTAL.store(0, Ordering::Relaxed);
    if let Ok(mut e) = MODEL_ERROR.get_or_init(|| std::sync::Mutex::new(String::new())).lock() {
        e.clear();
    }
    std::thread::spawn(|| {
        use sha2::{Digest, Sha256};
        use std::io::{Read, Write};
        let target = std::path::PathBuf::from(gguf_path());
        let part = target.with_extension("gguf.part");
        let result = (|| -> Result<(), String> {
            if let Some(parent) = target.parent() { std::fs::create_dir_all(parent).map_err(|e| e.to_string())?; }
            let configured = std::env::var("ST_MODEL_URL").ok();
            let urls = configured.map(|u| vec![u]).unwrap_or_else(|| {
                let mut list = Vec::new();
                if let Some(ep) = std::env::var("HF_ENDPOINT")
                    .ok()
                    .map(|s| s.trim().trim_end_matches('/').to_string())
                    .filter(|s| s.starts_with("https://") || s.starts_with("http://"))
                {
                    list.push(MODEL_URL.replace("https://huggingface.co", &ep));
                }
                let upstream = MODEL_URL.to_string();
                if !list.contains(&upstream) {
                    list.push(upstream);
                }
                let mirror = MODEL_URL.replace("https://huggingface.co", "https://hf-mirror.com");
                if !list.contains(&mirror) {
                    list.push(mirror);
                }
                list
            });
            // 统一收口 sync_http_client（1800s 键；下载线程本无 runtime 风险，
            // 收口为全库单一机制，杜绝未来调用链漂移回归）
            let client = crate::util::sync_http_client(1800, None);
            let mut last = String::new();
            for url in urls {
                let attempt = (|| -> Result<(), String> {
                    let mut response = client.get(&url).send().map_err(|e| e.to_string())?
                        .error_for_status().map_err(|e| e.to_string())?;
                    MODEL_TOTAL.store(response.content_length().unwrap_or(0), Ordering::Relaxed);
                    let mut out = std::fs::File::create(&part).map_err(|e| e.to_string())?;
                    let mut hash = Sha256::new();
                    let mut buf = [0u8; 1024 * 256];
                    loop {
                        let n = response.read(&mut buf).map_err(|e| e.to_string())?;
                        if n == 0 { break; }
                        out.write_all(&buf[..n]).map_err(|e| e.to_string())?;
                        hash.update(&buf[..n]);
                        MODEL_DOWNLOADED.fetch_add(n as u64, Ordering::Relaxed);
                    }
                    out.sync_all().map_err(|e| e.to_string())?;
                    let actual = format!("{:x}", hash.finalize());
                    if actual != MODEL_SHA256 { return Err(format!("SHA256 校验失败: {actual}")); }
                    std::fs::rename(&part, &target).map_err(|e| e.to_string())?;
                    Ok(())
                })();
                match attempt {
                    Ok(()) => return Ok(()),
                    Err(e) => { last = e; let _ = std::fs::remove_file(&part); MODEL_DOWNLOADED.store(0, Ordering::Relaxed); }
                }
            }
            Err(last)
        })();
        if let Err(e) = result {
            if let Ok(mut slot) = MODEL_ERROR.get_or_init(|| std::sync::Mutex::new(String::new())).lock() {
                *slot = e;
            }
        }
        MODEL_DOWNLOADING.store(false, Ordering::SeqCst);
    });
    serde_json::json!({"ok": true, "downloading": true})
}

/// codex rollout 解析：只取 response_item.payload.type=="message" 的对话消息，
/// content 数组拼各块 text（input_text/output_text 通用）；reasoning/函数调用跳过。
// ═══ 会话扫描/上传/导入原生化 ═══
    // 扫描器提为可复用函数（autoimport 复用），并新增 codex（~/.codex/sessions 年/月/日 三层 → walk 4）
    pub(crate) async fn session_scan_api(axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String,String>>) -> Json<serde_json::Value> {
        // 形状对齐 scan_local_sessions：[{tool,file,size,mtime}]，各扫描器按 mtime 取最新
        let tool = q.get("tool").cloned().unwrap_or_else(|| "all".into());
        let limit: usize = q.get("limit").and_then(|v| v.parse().ok()).unwrap_or(10);
        let home = std::env::var("HOME").unwrap_or_default();
        Json(serde_json::Value::Array(scan_tool_sessions(&home, &tool, limit)))
    }

/// zcode rollout（model-io-sess_*.jsonl）解析：每行一次模型调用，
/// request.messages 是滑动窗口（跨行重复，user 原文在内），response.text 是该轮答复。
/// 重建策略：按首现顺序收 user 消息（内容去重）+ 每行 response.text 作 assistant 轮。


pub(crate) fn real_main() {
    let cmd = std::env::args().nth(1).unwrap_or_default();
    let arg = std::env::args().nth(2);
    if matches!(cmd.as_str(), "--version" | "-V") {
        let bid = crate::conn::runtime_build_id();
        println!("st-kernel {} (build {})", env!("CARGO_PKG_VERSION"), bid);
        return;
    }
    match cmd.as_str() {
        "import" => import(arg.unwrap_or_else(|| export_dir())),
        "search" => search(arg.expect("用法: st-kernel search <查询>")),
        "recall" => recall(arg.expect("用法: st-kernel recall <查询>")),
        "kg" => kg(arg.expect("用法: st-kernel kg <查询>")),
        "stats" => stats(),
        "embeddbg" => embeddbg(arg.expect("用法: st-kernel embeddbg <文本>")),
        "import-chunks" => {
            eprintln!("import-chunks 已退役：请直接使用 `st-kernel ingest` 导入语料到 kernel.db");
            std::process::exit(2);
        }
        "ingest" => { let _ = ingest(arg.unwrap_or_else(|| "inbox".into())); },
        "anchordbg" => {
            let d = arg.expect("用法: anchordbg <日期> <文本>");
            let t = std::env::args().nth(3).expect("缺文本");
            println!("{}", anchor_body(&t, &d));
        }
        "hybrid" => hybrid_search(arg.expect("用法: st-kernel hybrid <查询>")),
        "serve" => {
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("tokio runtime")
                .block_on(serve())
        }
        "remember" => remember(
            std::env::args().nth(2).expect("用法: st-kernel remember <内容> [--title 标题]"),
            std::env::args().nth(3),
        ),
        "entities" => println!("{}", serde_json::to_string_pretty(&entities_rebuild()).unwrap()),
        // entities --delete <名称> [--apply]（预览/应用）
        "entities-delete" => {
            let name = arg.expect("用法: st-kernel entities-delete <名称> [--apply]").to_string();
            let apply = std::env::args().any(|a| a == "--apply");
            let conn = Connection::open(&kernel_db()).expect("kernel.db");
            println!("{}", serde_json::to_string_pretty(&entities_delete_in(&conn, &name, apply)).unwrap());
        }
        // forget --list / forget --restore <id>
        "forget" => {
            let a2 = std::env::args().nth(2).unwrap_or_default();
            match a2.as_str() {
                "--list" => println!("{}", serde_json::to_string_pretty(&forget_list()).unwrap()),
                "--restore" => {
                    let id = std::env::args().nth(3).expect("用法: st-kernel forget --restore <归档id>");
                    println!("{}", serde_json::to_string_pretty(&forget_restore(&id)).unwrap());
                }
                _ => println!("用法: st-kernel forget --list | --restore <归档id>"),
            }
        }
        // crystal --run（入队）
        "crystal" => println!("{}", serde_json::to_string_pretty(&crystal_run_enqueue()).unwrap()),
        // 图谱与知识任务直跑（对拍/诊断用；常规调度走队列 native 分支）
        "kg-index" => println!("{}", serde_json::to_string_pretty(&task_result_json(kg_index_native())).unwrap()),
        "kg-invalidate" => {
            // 用法: st-kernel kg-invalidate <a> <b> <type> [原因]
            let mut it = std::env::args().skip(2);
            let (a, b, t) = (it.next().unwrap_or_default(), it.next().unwrap_or_default(), it.next().unwrap_or_default());
            let reason = it.collect::<Vec<String>>().join(" ");
            println!("{}", serde_json::to_string_pretty(
                &kg_invalidate(&a, &b, &t, &reason, "cli")).unwrap());
        }
        "rules-add" => {
            // 用法: st-kernel rules-add <scope> <title> <content> [space_id]（manual 即生效；learned 走 API）
            let mut it = std::env::args().skip(2);
            let (scope, title, content, space) = (it.next().unwrap_or_default(), it.next().unwrap_or_default(),
                it.next().unwrap_or_default(), it.next().unwrap_or_default());
            let p = serde_json::json!({"scope": scope, "title": title, "content": content, "space_id": space});
            match rules_add_on(&mem_db(), &p, "cli") {
                Ok(v) => println!("{}", serde_json::to_string_pretty(&v).unwrap()),
                Err(e) => { eprintln!("Error: {e}"); std::process::exit(1); }
            }
        }
        "rules-list" => {
            let space = std::env::args().nth(2).unwrap_or_default();
            let conn = mem_db(); guidance_ensure(&conn);
            // 预算元信息随栈输出（limit/kept_chars/dropped_ids），stack 键原样保留
            let stack = rules_stack(&conn, &space);
            println!("{}", serde_json::to_string_pretty(
                &serde_json::json!({"stack": stack,
                    "budget": rules_budget_info(&stack, rules_budget())})).unwrap());
        }
        "rules-act" => {
            // 用法: st-kernel rules-act <id> <activate|dismiss|delete>（当前状态自动读取作乐观锁）
            let mut it = std::env::args().skip(2);
            let (id, action) = (it.next().unwrap_or_default(), it.next().unwrap_or_default());
            let conn = mem_db(); guidance_ensure(&conn);
            let cur: String = conn.query_row("SELECT status FROM guidance_rules WHERE id=?", [&id],
                |r| r.get(0)).unwrap_or_default();
            if cur.is_empty() { eprintln!("Error: 规则不存在: {id}"); std::process::exit(1); }
            match rules_act_on(&conn, &id, &action, &cur, "cli") {
                Ok(v) => println!("{}", serde_json::to_string_pretty(&v).unwrap()),
                Err(e) => { eprintln!("Error: {e}"); std::process::exit(1); }
            }
        }
        "rules-render" => {
            let space = std::env::args().nth(2).unwrap_or_default();
            // stdout 保持纯 markdown；同一份预算信息以一行 eprintln 打到 stderr
            let conn = mem_db(); guidance_ensure(&conn);
            let stack = rules_stack(&conn, &space);
            eprintln!("rules-render 预算: {}", rules_budget_info(&stack, rules_budget()));
            print!("{}", rules_render_markdown(&space));
        }
        "rules-sync" => {
            // U1-F14：显式运维触发点—— 部署后让新预算落地（同步只由规则变更
            // 与每日老化任务触发，内核启动刻意不同步：防隔离环境验证用临时库起内核时把
            // 空栈写进真实 AGENTS.md）。逐行打印同步报告（路径/是否写入/改前改后字符数/
            // 未注入条数与 id）。
            // 可点名落点——`st-kernel rules-sync <段>…` 只同步点名的落点（运维定点
            // 写一个宿主，不碰其余落点）；不点名 = 全部配置落点（内置两处 + ST_RULES_HOSTS）。
            // 段既可以是 <路径> 也可以是 <路径>=<空间id>（绑定落点写出
            // 空间子块）；绑定落点行尾追加 space=/dropped_space=（未绑定行格式不变）。
            // ROUTE 参数经 rules_sync_args_specs 解析——空参保持 旧语义
            //（当空路径、读不到即静默跳过、不中止其余点名段），不能滤成空集触发全部落点。
            let only = rules_sync_args_specs(&std::env::args().skip(2).collect::<Vec<_>>())
                .unwrap_or_else(|e| { eprintln!("Error: {e}"); std::process::exit(1); });
            for r in rules_sync_selected_specs(&only) {
                let bound = match &r.space {
                    Some(sid) => format!(" space={sid} dropped_space={}", r.dropped_space_ids.len()),
                    None => String::new(),
                };
                let err = r.error.as_ref().map(|e| format!(" error={e}")).unwrap_or_default();
                println!("{} changed={} before_chars={} after_chars={} dropped={} ids={}{}{}",
                    r.path.display(), r.changed, r.before_chars, r.after_chars,
                    r.dropped_ids.len(), r.dropped_ids.join(","), bound, err);
            }
        }
        "rules-route" => {
            // 路由管理——工作目录前缀 → 空间的增删查（钩子 cwd 路由与
            // 上下文包 cwd 追加的真相源表；与 rules-act / rules-sync 两分支并列）。
            // 用法: st-kernel rules-route list
            // st-kernel rules-route add <工作目录前缀> <空间id>
            // st-kernel rules-route rm <工作目录前缀>
            let mut it = std::env::args().skip(2);
            let sub = it.next().unwrap_or_default();
            let conn = mem_db();
            match sub.as_str() {
                "list" => println!("{}", serde_json::to_string_pretty(&routes_list_on(&conn)).unwrap()),
                "add" => {
                    let (prefix, space) = (it.next().unwrap_or_default(), it.next().unwrap_or_default());
                    match routes_add_on(&conn, &prefix, &space) {
                        Ok(v) => println!("{}", serde_json::to_string_pretty(&v).unwrap()),
                        Err(e) => { eprintln!("Error: {e}"); std::process::exit(1); }
                    }
                }
                "rm" => {
                    let prefix = it.next().unwrap_or_default();
                    match routes_rm_on(&conn, &prefix) {
                        Ok(v) => println!("{}", serde_json::to_string_pretty(&v).unwrap()),
                        Err(e) => { eprintln!("Error: {e}"); std::process::exit(1); }
                    }
                }
                _ => {
                    eprintln!("用法: st-kernel rules-route list | add <工作目录前缀> <空间id> | rm <工作目录前缀>");
                    std::process::exit(2);
                }
            }
        }
        "kg-retry" => println!("{}", serde_json::to_string_pretty(
            &kg_extract_pending(None, std::env::args().any(|a| a == "--reset"))).unwrap()),
        "community-summaries" => println!("{}", serde_json::to_string_pretty(&task_result_json(community_summaries_native())).unwrap()),
        "wiki-batch" => println!("{}", serde_json::to_string_pretty(&task_result_json(wiki_batch_native())).unwrap()),
        "crystal-run" => println!("{}", serde_json::to_string_pretty(&task_result_json(crystal_native())).unwrap()),
        "wiki-topics" => println!("{}", serde_json::to_string_pretty(&wiki_topics_rebuild()).unwrap()),
        // nmem 导出导入直跑（诊断用；UI 走 /api/v2/import/nmem）：st-kernel nmem-import <导出目录|zip>
        // [include_personal]（ 第三位置参数，"true" 时个人项写入 confidential: personal）
        "nmem-import" => println!("{}", serde_json::to_string_pretty(
            &nmem_import_path(arg.as_deref().unwrap_or(""),
                &NmemImportOpts { include_personal: std::env::args().nth(3).as_deref() == Some("true") })).unwrap()),
        "ingest-inbox" => println!("{}", serde_json::to_string_pretty(&task_result_json(ingest_inbox_native())).unwrap()),
        "refresh-native" => println!("{}", serde_json::to_string_pretty(&task_result_json(refresh_kernel_native())).unwrap()),
        // alias 互灌手动全量重算（设计 触发时机之二；不受 alias_bridge 闸约束）
        "alias-rebuild" => println!("{}", serde_json::to_string_pretty(&task_result_json(alias_rebuild_native())).unwrap()),
        "export-zip" => println!("{}", serde_json::to_string_pretty(
            &export_zip(&arg.unwrap_or_default())).unwrap()),
        "labels-rename" => {
            // 用法: labels-rename <旧> <新>
            let from = arg.expect("用法: st-kernel labels-rename <旧标签> <新标签>");
            let to = std::env::args().nth(3).expect("缺新标签");
            let m = mem_db();
            let mut changed = 0usize;
            let rows: Vec<(String, String)> = m.prepare(
                "SELECT id,labels FROM memories WHERE status='active' AND labels LIKE ?1")
                .and_then(|mut st| st.query_map([format!("%{from}%")],
                    |r| Ok((r.get::<_,String>(0)?, r.get::<_,String>(1)?))).map(|x| x.filter_map(row_ok).collect()))
                .unwrap_or_default();
            for (id, labels) in rows {
                if label_tokens(&labels).iter().any(|t| t == &from) {
                    let next = rename_label_tokens(&labels, &from, &to);
                    if m.execute("UPDATE memories SET labels=? WHERE id=?",
                        rusqlite::params![next, id]).unwrap_or(0) > 0 { changed += 1; }
                }
            }
            println!("{}", serde_json::to_string_pretty(&serde_json::json!({
                "ok": true, "renamed": changed, "from": from, "to": to})).unwrap());
        }
        "communities" => {
            for c in detect_communities() {
                println!("{}", serde_json::to_string(&c).unwrap());
            }
        }
        "wiki" => {
            let e = arg.expect("用法: st-kernel wiki <实体> [--force]");
            let force = std::env::args().any(|a| a == "--force");
            println!("{}", serde_json::to_string(&wiki_generate(&e, force)).unwrap());
        }
        "extract" => {
            let f = arg.expect("用法: st-kernel extract <文件.md>");
            let text = std::fs::read_to_string(&f)
                .unwrap_or_else(|e| panic!("读 {f}: {e}"));
            println!("{}", serde_json::to_string_pretty(&process_document(&text, &f)).unwrap());
        }
        "pending" => println!("{}", serde_json::to_string_pretty(&list_pending(20)).unwrap()),
        "llmdbg" => llmdbg(),
        "queue" => queue(
            std::env::args().nth(2).unwrap_or_else(|| "list".into()),
            std::env::args().nth(3),
        ),
        _ => {
            eprintln!("用法: st-kernel import [<export_dir>] | search|recall|kg <查询> | stats");
            std::process::exit(2);
        }
    }
}
