//! 结构拆分（大文件治理）：自 lib.rs 迁出——纯结构搬移零行为变化
//!
// ═══ ：本地 LLM——candle Qwen3 GGUF（B 路线）═══
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const IDLE_UNLOAD_SECS: u64 = 300;
const CHAT_TIMEOUT_SECS: u64 = 240;

// M1告警清理：Handle/Msg 提 pub(crate) 对齐 dispatch/acquire_handle
// 等六个 pub(crate) fn 签名可见性（private_interfaces 六连；字段仍私有）
pub(crate) struct Handle { tx: Sender<Msg> }
pub(crate) enum Msg {
    Chat { system: String, user: String, max_tokens: i64, out: Sender<Result<String, String>> },
}
// E-：句柄可替换容器（原 OnceLock 终身绑定首个 worker——generate panic 线程殉职后
// tx.send 永远失败，本地推理永久退化直到内核重启）。置 None / 换新句柄 = 下次调用重建。
static HANDLE: Mutex<Option<Arc<Handle>>> = Mutex::new(None);

/// 就位判定可测核心：gguf 主文件存在且 >min_gguf_bytes，tokenizer.json 存在
pub fn installed_at_min(dir: &str, min_gguf_bytes: u64) -> bool {
    let gguf = std::path::Path::new(dir).join("model.gguf");
    std::fs::metadata(&gguf).map(|m| m.len() > min_gguf_bytes).unwrap_or(false)
        && std::path::Path::new(dir).join("tokenizer.json").exists()
}
/// installed_at 加尺寸下限——gguf 主文件 >1GB 才算就位
/// （旧判定只查存在，截断/半截件会蒙混「已就位」，chat 加载即崩）
pub fn installed_at(dir: &str) -> bool {
    installed_at_min(dir, super::MODEL_MIN_GGUF_BYTES)
}
pub fn installed() -> bool { installed_at(&super::data_file("models/qwen3-4b")) }

pub fn qwen3_chat_prompt(system: &str, user: &str) -> String {
    format!(
        "<|im_start|>system\n{system}<|im_end|>\n<|im_start|>user\n{user}<|im_end|>\n<|im_start|>assistant\n")
}

// ═══ ：本地提示窗（token 数）三层优先级 ═══
// ① env ST_LOCAL_CTX_WINDOW 显式覆盖一切（正整数才生效；非法/0/空视同未设，回落下一层）；
// ② 模型目录（model_catalog:catalog_meta）命中且有 ctx_window → min(目录值, 32768)
// candle KV 缓存内存随窗线性涨，保守封顶 32768；
// ③ 缺省 7800（历史现状值，目录未命中时保持）。
/// 纯解析核心（env 值与目录值注入，可单测）；生产入口 local_ctx_window 读真实 env+目录。
pub(crate) fn local_ctx_window_resolved(env_val: Option<&str>, catalog_ctx: Option<u32>) -> usize {
    if let Some(s) = env_val {
        if let Ok(n) = s.trim().parse::<usize>() {
            if n > 0 { return n; }
        }
    }
    match catalog_ctx {
        Some(c) if c > 0 => (c as usize).min(32_768),
        _ => 7_800,
    }
}

/// 生产入口：本地固定 Qwen3-4B——目录按模型名 qwen3-4b 查（qwen3 前缀命中，ctx=131072）
pub(crate) fn local_ctx_window() -> usize {
    let env_val = std::env::var("ST_LOCAL_CTX_WINDOW").ok();
    local_ctx_window_resolved(env_val.as_deref(),
        crate::model_catalog::catalog_meta("qwen3-4b").map(|m| m.ctx_window))
}

pub fn chat(system: &str, user: &str, max_tokens: i64) -> Result<String, String> {
    if !installed() {
        return Err("本地 LLM 未安装（App 设置页下载 Qwen3-4B GGUF，或保持 route_mode=cloud）".into());
    }
    chat_via_worker(system, user, max_tokens)
}

/// E-I7 主路径：取句柄 → send 失败（worker 已死）→ 丢弃句柄重建重试一次；
/// recv 超时不取消生成（无法中断 candle 前向）但丢弃句柄——卡死的 worker 由
/// 下次调用重建（重载模型秒级代价），后续消息不再在死队列后各等满 240s。
pub(crate) fn chat_via_worker(system: &str, user: &str, max_tokens: i64) -> Result<String, String> {
    let mut h = acquire_handle();
    let out_rx = match dispatch(&h, system, user, max_tokens) {
        Ok(rx) => rx,
        Err(_) => {
            // worker 已死（generate panic 退出 / 上次超时被弃后通道断开）→ 重建重试一次
            h = replace_dead_handle(&h);
            dispatch(&h, system, user, max_tokens)
                .map_err(|_| "本地 LLM worker 重建后仍不可用".to_string())?
        }
    };
    match out_rx.recv_timeout(Duration::from_secs(CHAT_TIMEOUT_SECS)) {
        Ok(res) => res,
        Err(RecvTimeoutError::Timeout) => {
            discard_handle_if_current(&h);
            Err(format!("本地 LLM {CHAT_TIMEOUT_SECS}s 无响应，已丢弃 worker（下次调用重建）"))
        }
        // #7：worker 处理并发方消息 panic 退出时清死句柄，下调用即重建而非等 send 失败
        Err(RecvTimeoutError::Disconnected) => {
            discard_handle_if_current(&h);
            Err("本地 LLM worker 不在".into())
        }
    }
}

/// 发一条 Chat 消息并取回接收端；Err = tx 断开（worker 线程已退出）
pub(crate) fn dispatch(h: &Arc<Handle>, system: &str, user: &str, max_tokens: i64)
            -> Result<Receiver<Result<String, String>>, ()> {
    let (out_tx, out_rx) = channel();
    h.tx.send(Msg::Chat { system: system.into(), user: user.into(), max_tokens, out: out_tx })
        .map_err(|_| ())?;
    Ok(out_rx)
}

pub(crate) fn acquire_handle() -> Arc<Handle> {
    let mut g = HANDLE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(h) = g.as_ref() { return h.clone(); }
    let h = Arc::new(spawn_worker());
    *g = Some(h.clone());
    h
}

// worker 重建累计计数（进程级单调递增）：挂死（generate panic / 超时弃置后断链）
// 的累积次数在此可观测——重建行频繁增长说明本地模型反复挂，需查 OOM/权重损坏
static REBUILD_COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// 重建 worker；仅当容器里仍是调用方刚发现已死的那个句柄才替换——
/// 防止覆盖并发方刚重建的新句柄（Arc 指针对比，不依赖 sender 可比性）。
/// 重建成功即 eprintln 一行观测：累计序号 + 容器原状（Some=死句柄在位换新 /
/// None=空容器新建）+ 重建原因（唯一调用方 chat_via_worker 的 send 失败路径）。
pub(crate) fn replace_dead_handle(dead: &Arc<Handle>) -> Arc<Handle> {
    let mut g = HANDLE.lock().unwrap_or_else(|e| e.into_inner());
    let stale = g.as_ref().map(|h| Arc::ptr_eq(h, dead)).unwrap_or(false);
    if !stale {
        if let Some(h) = g.as_ref() { return h.clone(); } // 并发方已重建，直接复用不计数
    }
    let h = Arc::new(spawn_worker());
    *g = Some(h.clone());
    let n = std::sync::atomic::AtomicUsize::fetch_add(&REBUILD_COUNT,
        1, std::sync::atomic::Ordering::Relaxed) + 1;
    eprintln!("[local-llm] worker 重建 #{n}（容器原状={}，原因=send 失败检测到 worker 退出，重建重试）",
        if stale { "Some(死句柄)" } else { "None" });
    h
}

/// 超时弃置：只清掉自己正在用的句柄，不动并发方重建的新句柄；
/// 被弃 worker 的通道随最后一个 tx 落地断开，线程走 Disconnected 自然退出
pub(crate) fn discard_handle_if_current(h: &Arc<Handle>) {
    let mut g = HANDLE.lock().unwrap_or_else(|e| e.into_inner());
    if g.as_ref().map(|cur| Arc::ptr_eq(cur, h)).unwrap_or(false) {
        *g = None;
    }
}

pub(crate) fn spawn_worker() -> Handle {
    let (tx, rx) = channel::<Msg>();
    std::thread::Builder::new().name("local-llm".into()).stack_size(64 * 1024 * 1024)
        .spawn(move || worker_loop(rx)).expect("spawn local-llm worker");
    Handle { tx }
}

struct Loaded {
    tokenizer: tokenizers::Tokenizer,
    model: candle_transformers::models::quantized_qwen3::ModelWeights,
    device: candle_core::Device,
    eos_id: u32,
}

impl Loaded {
    fn load() -> Result<Self, String> {
        use candle_core::quantized::gguf_file;
        let dir = super::data_file("models/qwen3-4b");
        // Metal 设备仅 macOS（candle metal feature 随 target 段注入，new_metal
        // 仅 metal feature 下存在）；macOS 分支保持原代码原样（含 Metal 失败回落 CPU 语义）。
        // 非 macOS 走 candle 纯 CPU——本地 LLM Windows 首版语义=CPU 推理（慢但可用，不降级禁用）
        #[cfg(target_os = "macos")]
        let device = candle_core::Device::new_metal(0).unwrap_or(candle_core::Device::Cpu);
        #[cfg(not(target_os = "macos"))]
        let device = candle_core::Device::Cpu;
        let gguf_path = std::path::Path::new(&dir).join("model.gguf");
        let mut reader = std::io::BufReader::new(
            std::fs::File::open(&gguf_path).map_err(|e| format!("打开 {gguf_path:?}: {e}"))?);
        let ct = gguf_file::Content::read(&mut reader).map_err(|e| format!("GGUF 头解析: {e}"))?;
        let model = candle_transformers::models::quantized_qwen3::ModelWeights::from_gguf(
            ct, &mut reader, &device).map_err(|e| format!("权重装载: {e}"))?;
        let tokenizer = tokenizers::Tokenizer::from_file(
            std::path::Path::new(&dir).join("tokenizer.json"))
            .map_err(|e| format!("tokenizer: {e}"))?;
        let eos_id = tokenizer.get_vocab(true).get("<|im_end|>").copied()
            .or_else(|| tokenizer.token_to_id("<|im_end|>"))
            .ok_or("vocab 缺 <|im_end|>")? as u32;
        Ok(Self { tokenizer, model, device, eos_id })
    }

    fn generate(&mut self, system: &str, user: &str, max_tokens: i64) -> Result<String, String> {
        use candle_core::{DType, Tensor};
        let prompt = qwen3_chat_prompt(system, user);
        let encoding = self.tokenizer.encode(prompt.as_str(), true)
            .map_err(|e| format!("encode: {e}"))?;
        let mut tokens: Vec<u32> = encoding.get_ids().to_vec();
        // 提示窗按三层优先级解析（env ST_LOCAL_CTX_WINDOW > 目录 min 32768 > 缺省 7800）
        let keep = local_ctx_window();
        if tokens.len() > keep {
            let cut = tokens.len() - keep;
            tokens.drain(..cut);
        }
        let mut index_pos = 0usize;
        let mut generated: Vec<u32> = Vec::new();
        let steps = max_tokens.clamp(64, 4096) as usize;
        for _ in 0..steps {
            let ctxt: &[u32] = if index_pos == 0 { &tokens } else { &tokens[tokens.len() - 1..] };
            let input = Tensor::new(ctxt, &self.device)
                .and_then(|t| t.unsqueeze(0)).map_err(|e| e.to_string())?;
            let logits = self.model.forward(&input, index_pos).map_err(|e| e.to_string())?;
            let logits = logits.squeeze(0).map_err(|e| e.to_string())?
                .to_dtype(DType::F32).map_err(|e| e.to_string())?;
            let next = logits.argmax(candle_core::D::Minus1)
                .and_then(|t| t.to_scalar::<u32>()).map_err(|e| e.to_string())?;
            index_pos += ctxt.len();
            if next == self.eos_id { break; }
            tokens.push(next);
            generated.push(next);
        }
        let text = self.tokenizer.decode(&generated, false).map_err(|e| format!("decode: {e}"))?;
        // Qwen3 thinking 模型：<think> 段剥除（与云路径 llm_chat 尾部同语义——local 分支早退不走那段）
        Ok(match text.find("</think>") {
            Some(i) => text[i + 8..].trim().to_string(),
            None => text.trim().to_string(),
        })
    }
}

pub(crate) fn worker_loop(rx: Receiver<Msg>) {
    let mut loaded: Option<Loaded> = None;
    loop {
        match rx.recv_timeout(Duration::from_secs(IDLE_UNLOAD_SECS)) {
            Ok(Msg::Chat { system, user, max_tokens, out }) => {
                if loaded.is_none() {
                    let t0 = Instant::now();
                    match Loaded::load() {
                        Ok(l) => {
                            eprintln!("[local-llm] 模型已装载（{}s）", t0.elapsed().as_secs());
                            loaded = Some(l);
                        }
                        Err(e) => { let _ = out.send(Err(format!("本地模型加载失败: {e}"))); continue; }
                    }
                }
                let t0 = Instant::now();
                // E-：generate 包 catch_unwind——candle 前向 panic 不再殉职整条线程：
                // panic 转发 Err 给等待者后线程退出，tx 断开触发下次 chat 重建（重载模型）
                let gen = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    loaded.as_mut().unwrap().generate(&system, &user, max_tokens)
                }));
                match gen {
                    Ok(res) => {
                        eprintln!("[local-llm] 生成完成（{}s）", t0.elapsed().as_secs());
                        let _ = out.send(res);
                    }
                    Err(p) => {
                        let msg = panic_text(&p);
                        eprintln!("[local-llm] generate panic，worker 退出待重建: {msg}");
                        let _ = out.send(Err(format!(
                            "本地 LLM 生成 panic（worker 已退出，下次调用重建）: {msg}")));
                        return;
                    }
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                if loaded.take().is_some() {
                    eprintln!("[local-llm] 空闲 {}s 已卸载（释放 ~2.5GB）", IDLE_UNLOAD_SECS);
                }
            }
            Err(RecvTimeoutError::Disconnected) => {
                // 句柄已被弃/换新且无人再持 tx（孤儿 worker）→ 自然退出，不再空转
                return;
            }
        }
    }
}

/// panic payload 提取（&str / String / 其他）
pub(crate) fn panic_text(p: &Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = p.downcast_ref::<&str>() { (*s).to_string() }
    else if let Some(s) = p.downcast_ref::<String>() { s.clone() }
    else { "unknown panic".into() }
}

#[cfg(test)]
mod rebuild_tests {
    use super::*;

    // 两个测试都动全局 HANDLE：进程内互斥，防并行 test 线程互踩
    static TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn dead_handle_detected_and_replaced() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // 模拟 worker 死亡：接收端已消失，tx.send 必失败
        let (tx, rx) = channel::<Msg>();
        drop(rx);
        let dead = Arc::new(Handle { tx });
        *HANDLE.lock().unwrap() = Some(dead.clone());
        // 重建语义：死句柄在容器 → 换新并占位
        let fresh = replace_dead_handle(&dead);
        assert!(!Arc::ptr_eq(&fresh, &dead), "死句柄必须被换新");
        {
            let g = HANDLE.lock().unwrap();
            assert!(g.as_ref().map(|h| Arc::ptr_eq(h, &fresh)).unwrap_or(false), "新句柄已入容器");
        }
        // 并发防护：容器已换成他人新句柄时，不得覆盖（返回现有）
        let (tx2, rx2) = channel::<Msg>();
        let other = Arc::new(Handle { tx: tx2 });
        drop(rx2);
        *HANDLE.lock().unwrap() = Some(other.clone());
        let again = replace_dead_handle(&dead);
        assert!(Arc::ptr_eq(&again, &other), "不得覆盖并发方刚重建的句柄");
        // 超时弃置语义：只清自己正在用的句柄
        discard_handle_if_current(&other);
        assert!(HANDLE.lock().unwrap().is_none(), "当前句柄被弃后容器为 None");
        discard_handle_if_current(&fresh);
        assert!(HANDLE.lock().unwrap().is_none(), "弃非当前句柄不动容器（已为 None 即保持）");
        // 收尾置空：被孤立的 worker 线程随通道断开自然退出
        *HANDLE.lock().unwrap() = None;
    }

    #[test]
    fn chat_via_worker_rebuilds_after_dead_handle() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // 重建路径 log_event 经 data_file 解析数据根——钉临时目录防落生产
        let _g6_home = crate::conn::g6_pin_home("llm_rebuild");
        if installed() {
            // 本机装了模型：真走 generate 太重，重建语义由上一测覆盖
            return;
        }
        // 注入死句柄 → acquire 拿到 → send 失败 → 重建重试一次 → 新 worker 活着
        // （模型未装时新 worker 首条消息在 load 处回 Err——证明走通了新通道而非报「worker 不在」）
        let (tx, rx) = channel::<Msg>();
        drop(rx);
        let dead = Arc::new(Handle { tx });
        *HANDLE.lock().unwrap() = Some(dead.clone());
        let r = chat_via_worker("sys", "hi", 8);
        {
            let g = HANDLE.lock().unwrap();
            assert!(g.is_some(), "重建后容器应有新句柄");
            assert!(!Arc::ptr_eq(g.as_ref().unwrap(), &dead), "死句柄应被替换");
        }
        let err = r.unwrap_err();
        assert!(err.contains("模型加载失败"), "实际错误: {err}");
        // 收尾置空：孤儿线程随通道断开退出
        *HANDLE.lock().unwrap() = None;
    }
}

// ═══ ：本地提示窗三层优先级解析测试（纯函数注入，不动全局 env）═══
#[cfg(test)]
mod b12_local_window_tests {
    use super::local_ctx_window_resolved;
    use crate::model_catalog::catalog_meta;

    #[test]
    fn env_overrides_everything() {
        // ① env 正整数覆盖一切（目录命中也让位）
        assert_eq!(local_ctx_window_resolved(Some("4096"), Some(131_072)), 4096);
        assert_eq!(local_ctx_window_resolved(Some("16384"), None), 16_384);
        // 首尾空白容错
        assert_eq!(local_ctx_window_resolved(Some(" 8192 "), Some(131_072)), 8192);
    }

    #[test]
    fn env_invalid_or_zero_falls_through_to_catalog() {
        // ① 失效（非数字/0/空）→ 回落 ②：目录命中取 min(目录值, 32768)
        assert_eq!(local_ctx_window_resolved(Some("abc"), Some(131_072)), 32_768);
        assert_eq!(local_ctx_window_resolved(Some("0"), Some(131_072)), 32_768);
        assert_eq!(local_ctx_window_resolved(Some(""), Some(131_072)), 32_768);
        // 目录值低于封顶时取目录值本身
        assert_eq!(local_ctx_window_resolved(Some("nope"), Some(4_096)), 4_096);
    }

    #[test]
    fn catalog_then_default_tiers() {
        // ② 命中且超 32768 封顶 → 32768（candle KV 缓存内存随窗涨，保守上限）
        assert_eq!(local_ctx_window_resolved(None, Some(131_072)), 32_768);
        // ③ 目录未命中 / 0=未知 → 缺省 7800（历史现状值）
        assert_eq!(local_ctx_window_resolved(None, None), 7_800);
        assert_eq!(local_ctx_window_resolved(None, Some(0)), 7_800);
        // 接线口径：本地固定 Qwen3-4B 在静态目录命中（qwen3 前缀 ctx=131072）→ 缺省窗=32768
        assert_eq!(local_ctx_window_resolved(None,
            catalog_meta("qwen3-4b").map(|m| m.ctx_window)), 32_768);
    }
}
