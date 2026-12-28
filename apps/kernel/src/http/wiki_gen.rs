//! 实体 Wiki 生成 HTTP 处理函数（自 `lib.rs` 迁出）。
//! 必须显式导入异步 `crate:llm:llm_chat`，避免误解析为同步 `agent:llm_chat`。

use std::path::Path;

use axum::Json;
use rusqlite::Connection;

use crate::conn::{data_file, kernel_db};
use crate::llm::llm_chat;
use crate::log::log_event;
use crate::obs::{blob_to_vec, cosine, embed_query_shared, head_chars};
use crate::util::{mem_db, row_ok};
use crate::{gguf_path, token_budget_check, token_retry_after_secs, wiki_write_with_rev, MODEL_NOT_INSTALLED};

/// 截断修复（，落地
/// 「可在内核拼装处改存全名」）：素材清单「语料」行拼装——来源名全名保留不截断
///（旧「尾 30 字符」截断使 LLM 照抄尾片段生成「未解析」引用，chunks.file LIKE 全名
/// 匹配失败）；正文仍 400 字截断不变。独立纯函数
/// 供单测锁长度语义（corpus_listing_tests）。prompt 长度影响评估：≤15 条语料、
/// 文件名典型 <100 字符，增量 <1KB，远小于 30000 字符素材窗口，可忽略。
pub(crate) fn corpus_listing_line(file: &str, text: &str) -> String {
    let ts: String = text.chars().take(400).collect();
    format!("\n[语料:{file}] {ts}")
}


pub(crate) async fn wiki_gen_api(Json(body): Json<serde_json::Value>) -> Json<serde_json::Value> {
    let entity = body["entity"].as_str().unwrap_or_default().trim().to_string();
    if entity.is_empty() || entity.contains("..") || entity.contains('/') {
        return Json(serde_json::json!({"error": "entity 必填（且不得含路径符号）"}));
    }
    let force = body["force"].as_bool().unwrap_or(false);
    let cache_path = data_file(&format!("wiki/{entity}.md"));
    if !force {
        if let Ok(t) = std::fs::read_to_string(&cache_path) {
            return Json(serde_json::json!({"cached": true, "content": t}));
        }
    }
    // 素材收集段（嵌入向量计算 + kernel.db memories 全表扫描
    // + chunks LIKE + memory.db crystals 扫描 + 素材清单拼装）入 spawn_blocking
    // 。llm_chat
    // .await 留闭包外；段间无事务（段 A 纯读零写入，无「事务跨 await」问题）。
    // 闭包内纯同步无 await；embed_query_shared 全局静态互斥（无 thread_local）闭包安全。
    // entity 克隆进闭包（E0382：原件留 prompt/响应用）。
    let entity_in = entity.clone();
    let r = tokio::task::spawn_blocking(move || -> Result<(Vec<(String,String)>, usize, usize, String), String> {
        // 收集素材：向量召回记忆 + 语料块 + 结晶
        if !Path::new(&gguf_path()).exists() {
            return Err(MODEL_NOT_INSTALLED.to_string());
        }
        let qv = embed_query_shared(&entity_in);
        let kconn = Connection::open(&kernel_db()).unwrap();
        let mut mem_list: Vec<(String, String)> = vec![];
        {
            let mut st = kconn.prepare(
                "SELECT id,title,content,vector FROM memories WHERE status='active'").unwrap();
            let mut scored: Vec<(f32, String, String, String)> = st.query_map([], |r| {
                Ok((r.get::<_,String>(0)?, r.get::<_,String>(1)?,
                    r.get::<_,String>(2)?, r.get::<_,Vec<u8>>(3)?))
            }).unwrap().flatten()
            .map(|(id, t, c, blob)| (cosine(&qv, &blob_to_vec(&blob)), id, t, c))
            .collect();
            scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
            // 深度版：素材窗口 8→30 条（长文需要足量证据，卡片版 8 条只够摘要）
            scored.truncate(30);
            mem_list = scored.into_iter().map(|(_, id, c, _content)| (id, c)).collect();
        }
        let mut chunk_list: Vec<(String, String)> = vec![];
        // 素材新鲜度修复（ 观测表明无 ORDER BY 恒按入库序取最旧块，历史语料引用
        // 无一指向新证据）：加 ORDER BY date DESC——date 为 ISO 文本列（%Y-%m-%d），
        // 同表零 JOIN，字典序即时间序；NULL/空 date 行在 DESC 下排尾，不劣于旧行为
        if let Ok(mut st) = kconn.prepare(
            "SELECT file,text FROM chunks WHERE text LIKE ? AND file!='?' \
             ORDER BY date DESC LIMIT 15") {
            let pat = format!("%{entity_in}%");
            if let Ok(rows) = st.query_map([&pat], |r| {
                Ok((r.get::<_,String>(0)?, r.get::<_,String>(1)?))
            }) { for x in rows.filter_map(row_ok) { chunk_list.push(x); } }
        }
        let mut crystal_list: Vec<(String, String)> = vec![];
        let mconn = mem_db();
        if let Ok(mut st) = mconn.prepare(
            "SELECT title,content FROM crystals WHERE COALESCE(archived,0)=0 AND (content LIKE ? OR title LIKE ?) LIMIT 10") {
            let pat = format!("%{entity_in}%");
            let rows: Vec<(String, String)> = match st.query_map(rusqlite::params![pat, pat], |r| {
                Ok((r.get::<_,String>(0)?, r.get::<_,String>(1)?))
            }) { Ok(r) => r.flatten().collect(), Err(_) => vec![] };
            crystal_list.extend(rows);
        }
        if mem_list.is_empty() && chunk_list.is_empty() {
            return Err(format!("无相关素材：{entity_in}"));
        }
        let mut listing = String::new();
        // 深度版：单条素材 150→400 字（结晶 600），总窗口 3500→30000
        for (t, c) in &mem_list {
            let cs: String = c.chars().take(400).collect();
            listing.push_str(&format!("\n[记忆] {t}: {cs}"));
        }
        for (t, c) in &crystal_list {
            let cs: String = c.chars().take(600).collect();
            listing.push_str(&format!("\n[结晶] {t}: {cs}"));
        }
        for (f, t) in chunk_list.iter().take(15) {
            // 截断修复：
            // 来源名旧「尾 30 字符」截断使 LLM 照抄尾片段生成「未解析」引用
            //（chunks.file LIKE 全名匹配失败）——改走
            // corpus_listing_line 全名拼装（正文 400 字口径不变）
            listing.push_str(&corpus_listing_line(f, t));
        }
        Ok((mem_list, chunk_list.len(), crystal_list.len(), listing))
    }).await
    .unwrap_or_else(|e| Err(format!("素材收集工作线程异常: {e}")));
    let (mem_list, chunks_n, crystals_n, listing) = match r {
        Ok(v) => v,
        Err(e) => return Json(serde_json::json!({"error": e})),
    };
    // 深度版：卡片摘要（300 字）→ 多章节长文（1500~3000 字），对齐旧版 Wiki 详细度
    let prompt = format!(
        "你是资深知识库 Wiki 编辑。围绕实体「{entity}」，把以下素材综合成一篇尽可能详尽的深度参考文章（Markdown，篇幅不限——素材能支撑多详尽就写多详尽，总量由 token 预算闸统一管控）。\n\
         结构要求（按素材充分程度取舍，素材不足以支撑的小节可省略）：\n\
         ## 角色定位 —— 这个实体在本团队工作中是什么、解决什么问题\n\
         ## 架构与组成 —— 关键模块/子域/数据流\n\
         ## 关键决策与口径 —— 沉淀过的决策、业务规则、阈值口径\n\
         ## 事故与教训 —— 踩过的坑、修复史\n\
         ## 关联模块 —— 与哪些实体协作、上下游关系\n\
         ## 常见问题 —— 高频疑问与答案\n\n\
         每个论断尽量标注来源（[记忆]/[结晶]/[语料:文件名]）；不要逐条复述素材，要综合提炼；\
         素材没有支撑的内容不要编造。\n\n素材：\n{}",
        head_chars(&listing, 30000));
    let out = match llm_chat("你是知识 Wiki 编辑，输出纯文章正文（可含多级标题）。", &prompt, 16000).await {
        Ok(o) if !o.is_empty() => o,
        _ => {
            // LLM 失败不再落盘兜底（旧逻辑曾把触顶兜底条目列表写盘覆盖真文——旧逻辑曾覆写已有文档）；
            // 预算被拦返回结构化可等待错误（调用方睡 retry_after_secs 后重试即续跑）
            if let Some(reason) = token_budget_check().err() {
                log_event("warn", "wiki", &format!("生成被 token 预算拦截: {entity}: {reason}"));
                return Json(serde_json::json!({"ok": false, "code": "token_budget", "error": reason,
                    "retry_after_secs": token_retry_after_secs(),
                    "hint": "Token 预算触顶，窗口滚动恢复后重试即可继续（不会丢进度，未写盘）"}));
            }
            let mut fallback = format!("# {entity}\n\n");
            for (t, c) in mem_list.iter().take(6) {
                let cs: String = c.chars().take(120).collect();
                fallback.push_str(&format!("- {t}: {cs}\n"));
            }
            return Json(serde_json::json!({"ok": true, "cached": false, "fallback": true,
                "title": entity, "content": fallback, "note": "LLM 暂不可用，预览兜底未落盘——稍后重试可获真文",
                "sources": {"memories": mem_list.len(), "chunks": chunks_n,
                            "crystals": crystals_n}}));
        }
    };
    // 成文落盘段（create_dir_all + 文件写）入 spawn_blocking
    // 。事务边界：无事务——纯文件写，
    // 失败容忍（let _ =）口径不变；闭包内纯同步无 await。
    // entity/out 克隆进闭包（E0382：原件留响应用）。
    // 落盘统一走 wiki_write_with_rev——覆写前旧文快照进 artifacts 版本链
    //（id=wiki:{entity}、kind=wiki_rev；与 agent wiki_generate 核心共调同一核心，
    // 快照钩子单点）。幂等缓存秒回路径（!force 且文件存在）函数头已 return 不触发；
    // 快照失败尽力而为（helper 内 warn 留痕不阻断落盘），落盘失败容忍口径不变。
    let topic_view = body["topic_view"].as_bool().unwrap_or(false);
    let source_ids: Vec<String> = mem_list.iter().map(|(id, _)| id.clone()).collect();
    let (entity_w, out_w) = (entity.clone(), out.clone());
    tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        wiki_write_with_rev(&entity_w, &out_w)
    }).await
    .unwrap_or_else(|e| { log_event("warn", "wiki", &format!("落盘工作线程异常: {e}")); Ok(()) })
    .ok();
    let mut resp = serde_json::json!({"cached": false, "title": entity, "content": out,
        "sources": {"memories": mem_list.len(), "chunks": chunks_n,
                    "crystals": crystals_n}});
    if topic_view {
        resp["mental_model_md"] = serde_json::json!(build_topic_mental_model_markdown(&entity, &source_ids, &out));
    }
    Json(resp)
}

/// Build a strictly recomputable, read-only topic mental model Markdown projection.
/// Never mutates underlying `memories` rows (enforces anti-degradation red line).
pub(crate) fn build_topic_mental_model_markdown(topic: &str, source_ids: &[String], body: &str) -> String {
    let ids = source_ids.join(", ");
    format!(
        "---\ntopic: \"{topic}\"\nderived: true\nrecomputable: true\nsource_ids: [{ids}]\n---\n\n{body}"
    )
}

#[cfg(test)]
mod t33_wiki_mental_model_tests {
    use super::*;

    #[test]
    fn topic_mental_model_marks_derived_and_recomputable() {
        let md = build_topic_mental_model_markdown(
            "Release Pipeline",
            &["mem_1".to_string(), "mem_2".to_string()],
            "## Overview\nHybrid release flow.",
        );
        assert!(md.contains("derived: true"));
        assert!(md.contains("recomputable: true"));
        assert!(md.contains("source_ids: [mem_1, mem_2]"));
        assert!(md.contains("Hybrid release flow."));
    }
}

