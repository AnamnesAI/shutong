//! 模型连通性与视觉能力探测 HTTP 处理函数（自 `lib.rs` 迁出）。
//! 必须显式导入异步 `crate:llm:llm_chat_with`，避免误解析为同步 `agent:llm_chat`。

use std::path::Path;

use axum::Json;

use crate::conn::data_file;
use crate::gguf_path;
use crate::llm::{llm_cfg, llm_chat_with, llm_is_anthropic, note_llm_success, record_rust_llm_usage};
use crate::obs::embed_query_shared;

/// 1x1 红色像素 PNG（base64）——内联常量不落文件（探测素材是固定测试向量，非用户数据）。
/// 生成口径：PNG 签名 + IHDR(1x1, 位深 8, 颜色类型 2 truecolor RGB) + IDAT(zlib("滤镜0"+RGB 纯红))
/// + IEND；本常量由脚本生成并回读验证（签名/IHDR/IDAT 解压/像素 RGB(255,0,0) 逐项断言）。
pub(crate) const VISION_PROBE_PNG_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC";

/// 提示词（两协议共用）：短问短答，答案可从图像唯一确定
pub(crate) const VISION_PROBE_PROMPT: &str = "图中是什么颜色？只回一个词";

/// vision 探测是否被请求（opt-in 严格匹配——probe 值非 "vision" 一律不探测，
/// 未知探测类型不猜不兜底，响应保持无 probe 字段）
pub(crate) fn vision_probe_requested(body: &serde_json::Value) -> bool {
    body["probe"].as_str() == Some("vision")
}

/// openai 格式视觉探测请求体（纯函数，形态由单测钉死）。
/// 图像走 content 数组 + image_url（data URI 内联，免文件/免外链）。
pub(crate) fn vision_probe_body_openai(model: &str) -> serde_json::Value {
    // max_tokens=32：视觉短答（提示词要求只回一个词，32 足够出词且不被截断；
    // 沿用主测 64 token 的同款道理——过小会先耗思考额度出空文本）
    serde_json::json!({"model": model, "max_tokens": 32, "temperature": 0.0,
        "messages": [{"role": "user", "content": [
            {"type": "text", "text": VISION_PROBE_PROMPT},
            {"type": "image_url", "image_url": {"url":
                format!("data:image/png;base64,{VISION_PROBE_PNG_B64}")}}
        ]}]})
}

/// anthropic 格式视觉探测请求体（纯函数，形态由单测钉死）。
/// 图像走 content 数组 + image source block（base64 source；media_type 固定 image/png）。
pub(crate) fn vision_probe_body_anthropic(model: &str) -> serde_json::Value {
    serde_json::json!({"model": model, "max_tokens": 32, "temperature": 0.0,
        "messages": [{"role": "user", "content": [
            {"type": "image", "source": {"type": "base64",
                "media_type": "image/png", "data": VISION_PROBE_PNG_B64}},
            {"type": "text", "text": VISION_PROBE_PROMPT}
        ]}]})
}

/// 探测结果挂载（纯函数）。probe=None（请求不带 probe 参数）→ 原样返回零变化
///（兼容：无 probe 时响应形状保持不变）；Some → 附加 probe 字段。
pub(crate) fn attach_probe_response(mut out: serde_json::Value,
    probe: Option<serde_json::Value>) -> serde_json::Value {
    if let Some(p) = probe { out["probe"] = p; }
    out
}

/// 视觉探测发送（对被测 base/key/model 原端点直发，不走 failover/冷却——
/// 探测对象由用户指定，失败如实回 probe.ok=false）。成功返回模型回复文本
///（剥 <think> 段、trim）；HTTP 错/超时/无文本一律 Err(中文原因)。
/// 用量入账与 llm_chat_with 同纪律（成功才入账；次数闸消费面不漏计这一次调用）。
pub(crate) async fn vision_probe_send(base: &str, key: &str, model: &str, anthropic: bool)
    -> Result<String, String> {
    let (url, body) = if anthropic {
        (format!("{}/v1/messages", base.trim_end_matches('/')),
            vision_probe_body_anthropic(model))
    } else {
        (format!("{base}/chat/completions"), vision_probe_body_openai(model))
    };
    let client = reqwest::Client::builder()
        // 60s：视觉短答单条消息，远小于主测 240s 上限；超时归 Err 不影响主测
        .timeout(std::time::Duration::from_secs(60)).build()
        .map_err(|e| format!("客户端构建失败: {e}"))?;
    let mut req = client.post(&url).bearer_auth(key).json(&body);
    if anthropic {
        req = req.header("x-api-key", key).header("anthropic-version", "2023-06-01");
    }
    let resp = req.send().await.map_err(|e| format!("不可达: {e}"))?;
    let status = resp.status();
    let v: serde_json::Value = resp.json().await.map_err(|e| format!("响应解析失败: {e}"))?;
    if !status.is_success() {
        let msg = v["error"]["message"].as_str()
            .or(v["error"].as_str()).unwrap_or("未知错误");
        return Err(format!("HTTP {status}: {msg}"));
    }
    let text = if anthropic {
        // 文本取 content[] 中 type==text 块（thinking 块天然隔离）——llm_chat_with 同口径
        v["content"].as_array().map(|blocks|
            blocks.iter().filter_map(|b| (b["type"] == "text")
                .then(|| b["text"].as_str().unwrap_or_default()).map(String::from))
            .collect::<Vec<_>>().join("")).unwrap_or_default()
    } else {
        v["choices"][0]["message"]["content"].as_str().unwrap_or_default().to_string()
    };
    let text = match text.find("</think>") {
        Some(i) => text[i + 8..].to_string(),
        None => text,
    };
    let text = text.trim().to_string();
    if text.is_empty() { return Err("响应无文本（可能不支持图像输入）".into()); }
    // usage 归一化入账（anthropic input/output_tokens → openai 形状），purpose=model_test_probe
    record_rust_llm_usage(&serde_json::json!({"usage": if anthropic {
        serde_json::json!({
            "prompt_tokens": v["usage"]["input_tokens"].as_i64().unwrap_or(0),
            "completion_tokens": v["usage"]["output_tokens"].as_i64().unwrap_or(0)})
    } else {
        v["usage"].clone()
    }}), &format!("rust:{model}"), "model_test_probe");
    // 成功登记（自 record_rust_llm_usage 挪至调用点）——模型测试探针成功即证明
    // 供应商/Key 可用，计为一次成功（改 Key 后点「测试模型」即可让健康面显示已恢复）
    note_llm_success(&format!("rust:{model}"));
    Ok(text)
}


// ═══ model_test（云槽 ping + 嵌入维度；其余槽位明确降级）═══
pub(crate) async fn model_test_api(Json(body): Json<serde_json::Value>) -> Json<serde_json::Value> {
    let slot = body["slot"].as_str().unwrap_or_default().to_string();
    let option = body["option"].as_str().unwrap_or_default().to_string();
    let slots: serde_json::Value = std::fs::read_to_string(data_file("model_slots.json"))
        .ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(serde_json::json!({}));
    let opt = &slots[&slot]["options"][&option];
    let provider = opt["provider"].as_str().unwrap_or_default();
    let is_cloud = provider == "openai_compat" || opt["base_url"].as_str().is_some();
    if is_cloud {
        // 逐字段回落 llm.json（glm 槽位历史上不含 provider/api_key）
        let cfg = llm_cfg();
        let supplied = |key: &str| body[key].as_str().filter(|s| !s.trim().is_empty());
        let base = supplied("base_url").or_else(|| opt["base_url"].as_str())
            .or(cfg.as_ref().map(|c| c.0.as_str())).map(|s| s.to_string());
        let key = supplied("api_key").or_else(|| opt["api_key"].as_str())
            .or(cfg.as_ref().map(|c| c.1.as_str())).map(|s| s.to_string());
        let model = supplied("model").or_else(|| opt["model"].as_str())
            .or(cfg.as_ref().map(|c| c.2.as_str())).map(|s| s.to_string());
        let (Some(base), Some(key), Some(model)) = (base, key, model) else {
            return Json(serde_json::json!({"ok": false,
                "error": "槽位缺 base_url/api_key/model"}));
        };
        // Coding Plan 思考模型会先耗小额 token，8 不够出文本；探测用 64
        let anthropic = body["format"].as_str() == Some("anthropic")
            || opt["format"].as_str() == Some("anthropic")
            || llm_is_anthropic(&base, None);
        // 主连通测试照旧先行（探测独立于主测——probe 失败只在 probe 字段报
        // ok:false 带原因，绝不改写本结果）
        let main = llm_chat_with(&base, &key, &model, anthropic,
            "你是连通性测试器", "只回复两个字母: OK", 64).await;
        let mut out = match main {
            Ok(r) => serde_json::json!({"ok": true,
                "reply": r.chars().take(40).collect::<String>()}),
            Err(e) => serde_json::json!({"ok": false, "error": e}),
        };
        // 可选视觉能力探测（opt-in——请求带 probe:"vision" 才发第二次调用；
        // 不带 → 响应与现状完全兼容，无 probe 字段）。主测失败也照跑探测：
        // 两者独立诊断（key 有效但模型不支持视觉等组合态需要各自结论）。
        if vision_probe_requested(&body) {
            out = attach_probe_response(out, Some(match
                vision_probe_send(&base, &key, &model, anthropic).await {
                Ok(t) => serde_json::json!({"type": "vision", "ok": true,
                    "reply": t.chars().take(50).collect::<String>()}),
                Err(e) => serde_json::json!({"type": "vision", "ok": false,
                    "error": e}),
            }));
        }
        return Json(out);
    }
    if slot == "embedding" && option == "llamacpp_qwen3" {
        if !Path::new(&gguf_path()).exists() {
            return Json(serde_json::json!({"ok": false, "error": "本地嵌入模型未安装"}));
        }
        let t0 = std::time::Instant::now();
        let v = embed_query_shared("测试");
        let ms = t0.elapsed().as_millis();
        return Json(serde_json::json!({"ok": true,
            "reply": format!("维度 {} · {}ms（Metal GPU）", v.len(), ms)}));
    }
    if slot == "llm_local" {
        return Json(serde_json::json!({"ok": false,
            "error": "本地推理由内核内嵌 GGUF 承担，无需连通性测试"}));
    }
    if slot == "rerank" {
        return Json(serde_json::json!({"ok": false,
            "error": "重排由内核内嵌 ONNX 承担，无需连通性测试"}));
    }
    Json(serde_json::json!({"ok": false,
        "error": format!("槽位类型暂未原生化: {slot}/{option}")}))
}

