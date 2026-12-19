//! 模型引擎（llama.cpp / ggml / Metal）日志分流：排障信息留下，重复的刷屏去掉。
//!
//! 背景：内核从没给引擎装过日志回调，引擎走默认回调把每一行都打到标准错误。
//! 书童的嵌入每算一条文本建一次推理上下文，引擎每次都打约 100 行——一半是 DEBUG 细节
//! （逐层缓存、图预留），另一半是每次原样重复的 INFO 套话（同一套设备信息、上下文参数、
//! 融合算子、调度信息）。launchd 把标准输出重定向到 /tmp/shutong.kernel.log 且不轮转，
//! 开机 9 天攒到 451M，其中 99.99% 是这些行。
//!
//! 日志是排障的主要来源，所以规则以「不丢信息」为前提（实测数字见 tests:t7）：
//! 错误：每次都打。
//! 警告：第一次必打；同一条警告 WARN_REPEAT_MS 内重复的省略并计数，下次打的时候
//! 附一行「此前省略了多少次」——既不刷屏，也知道它一直在发生。
//! 常规信息（INFO 及不认识的级别）：每一种只打第一次（数字不同算同一种）。内核每次
//! 启动后，模型、设备、上下文参数的完整信息照样打一遍；之后只有新的种类才会出现。
//! 调试细节（DEBUG）：丢。
//! 续行（CONT 级）没有自己的级别，跟随上一条。
//! 需要看每一次的完整过程时设环境变量 ST_ENGINE_LOG_DEBUG=1，以上规则全部失效、原样全打。
//!
//! 装回调要直接调 FFI（llama_log_set）：llama-cpp-2 只提供「转 tracing」与「全部静音」
//! 两个选项，前者会改掉日志行的样子，后者把排障信息一起丢掉。

use llama_cpp_sys_2::{ggml_log_level, GGML_LOG_LEVEL_CONT, GGML_LOG_LEVEL_DEBUG, GGML_LOG_LEVEL_ERROR, GGML_LOG_LEVEL_WARN};
use std::collections::HashMap;
use std::io::Write;
use std::sync::{Mutex, OnceLock};

/// 同一条警告至少隔多久才再打一遍；其间省略的次数附在那一行后面
const WARN_REPEAT_MS: u64 = 10 * 60 * 1000;

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub(crate) enum Verdict {
    Print,
    /// 打出来，并在后面附一行「此前省略了多少次」
    PrintWithNote(u64),
    Skip,
}

/// 一条日志的样子：数字抹平（0x 开头的指针、十六进制整体抹成一个）。
/// 「n_ctx = 256」和「n_ctx = 512」是同一种，只打第一次；换了措辞才算新的。
pub(crate) fn shape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut it = text.chars().peekable();
    while let Some(c) = it.next() {
        if !c.is_ascii_digit() {
            out.push(c);
        } else if c == '0' && matches!(it.peek(), Some('x') | Some('X')) {
            it.next();
            out.push_str("0x#");
            while it.peek().is_some_and(|n| n.is_ascii_hexdigit()) {
                it.next();
            }
        } else {
            out.push('#');
            while it.peek().is_some_and(|n| n.is_ascii_digit()) {
                it.next();
            }
        }
    }
    out
}

#[derive(Debug)]
pub(crate) struct Filter {
    verbose: bool,
    /// 常规行：打过的样子
    seen: HashMap<String, ()>,
    /// 警告：样子 → （上次打印的时刻, 其后省略的次数）
    warn: HashMap<String, (u64, u64)>,
    /// 上一条非续行日志打没打——续行跟随它。初始为 true：开机第一条万一就是续行（没有上一条）时保守保留
    parent_kept: bool,
}

impl Filter {
    pub(crate) fn new(verbose: bool) -> Self {
        Self { verbose, seen: HashMap::new(), warn: HashMap::new(), parent_kept: true }
    }

    /// 一条日志怎么处理。now_ms 是当前时刻（Unix 毫秒），由调用方传入便于测试。
    pub(crate) fn handle(&mut self, level: i32, text: &str, now_ms: u64) -> Verdict {
        if self.verbose {
            self.parent_kept = true;
            return Verdict::Print;
        }
        if level == GGML_LOG_LEVEL_CONT as i32 {
            return if self.parent_kept { Verdict::Print } else { Verdict::Skip };
        }
        let verdict = if level == GGML_LOG_LEVEL_DEBUG as i32 {
            Verdict::Skip
        } else if level == GGML_LOG_LEVEL_ERROR as i32 {
            Verdict::Print
        } else if level == GGML_LOG_LEVEL_WARN as i32 {
            match self.warn.entry(shape(text)) {
                std::collections::hash_map::Entry::Vacant(v) => {
                    v.insert((now_ms, 0));
                    Verdict::Print
                }
                std::collections::hash_map::Entry::Occupied(mut o) => {
                    let e = o.get_mut();
                    if now_ms.saturating_sub(e.0) >= WARN_REPEAT_MS {
                        let v = if e.1 > 0 { Verdict::PrintWithNote(e.1) } else { Verdict::Print };
                        *e = (now_ms, 0);
                        v
                    } else {
                        e.1 += 1;
                        Verdict::Skip
                    }
                }
            }
        } else if self.seen.insert(shape(text), ()).is_none() {
            Verdict::Print
        } else {
            Verdict::Skip
        };
        self.parent_kept = !matches!(verdict, Verdict::Skip);
        verdict
    }
}

static FILTER: OnceLock<Mutex<Filter>> = OnceLock::new();
static INSTALLED: std::sync::Once = std::sync::Once::new();

fn verbose() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| matches!(std::env::var("ST_ENGINE_LOG_DEBUG"), Ok(v) if v == "1"))
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

extern "C" fn forward(
    level: ggml_log_level,
    text: *const std::os::raw::c_char,
    _user: *mut std::os::raw::c_void,
) {
    if text.is_null() {
        return;
    }
    let text = unsafe { std::ffi::CStr::from_ptr(text) }.to_string_lossy();
    let filter = FILTER.get_or_init(|| Mutex::new(Filter::new(verbose())));
    // 锁坏了（别的线程在持锁时 panic）也照常打：日志不能因为自己出问题而丢
    let verdict = filter
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .handle(level as i32, &text, now_ms());
    let mut err = std::io::stderr();
    match verdict {
        Verdict::Print => {
            let _ = err.write_all(text.as_bytes());
        }
        Verdict::PrintWithNote(n) => {
            let _ = err.write_all(text.as_bytes());
            let _ = writeln!(
                err,
                " [engine_log] 同一条警告在此前 {} 分钟内又出现 {} 次，已省略",
                WARN_REPEAT_MS / 60000,
                n
            );
        }
        Verdict::Skip => {}
    }
}

/// 幂等。必须在第一次调用引擎之前——现在挂在 obs:llama_backend 里、后端初始化之前，
/// 任何走这里的引擎调用都得先过后端初始化，所以没有更早的日志会遗漏项。
/// 例外：spike 开发验证工具（src/main.rs）自己初始化后端、不经这里，仍是引擎全量输出。
pub(crate) fn install() {
    INSTALLED.call_once(|| {
        let _ = FILTER.get_or_init(|| Mutex::new(Filter::new(verbose())));
        unsafe { llama_cpp_sys_2::llama_log_set(Some(forward), std::ptr::null_mut()) };
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    const NONE: i32 = llama_cpp_sys_2::GGML_LOG_LEVEL_NONE as i32;
    const DEBUG: i32 = GGML_LOG_LEVEL_DEBUG as i32;
    const INFO: i32 = llama_cpp_sys_2::GGML_LOG_LEVEL_INFO as i32;
    const WARN: i32 = GGML_LOG_LEVEL_WARN as i32;
    const ERROR: i32 = GGML_LOG_LEVEL_ERROR as i32;
    const CONT: i32 = GGML_LOG_LEVEL_CONT as i32;
    const MIN: u64 = 60_000;

    #[test]
    fn t1_levels() {
        let mut f = Filter::new(false);
        assert_eq!(f.handle(DEBUG, "llama_kv_cache: layer  0: dev = MTL0\n", 0), Verdict::Skip);
        assert_eq!(f.handle(INFO, "llama_context: n_ctx = 256\n", 0), Verdict::Print);
        // 不认识的级别一律保留（第一次）
        assert_eq!(f.handle(NONE, "something\n", 0), Verdict::Print);
        assert_eq!(f.handle(9, "other\n", 0), Verdict::Print);
        // 错误每次都打
        assert_eq!(f.handle(ERROR, "ggml assert: x == 1 failed\n", 0), Verdict::Print);
        assert_eq!(f.handle(ERROR, "ggml assert: x == 1 failed\n", 1), Verdict::Print);
    }

    #[test]
    fn t2_routine_lines_once_per_shape() {
        let mut f = Filter::new(false);
        assert_eq!(f.handle(INFO, "llama_context: n_ctx = 256\n", 0), Verdict::Print);
        // 一字不差地重复：省略
        assert_eq!(f.handle(INFO, "llama_context: n_ctx = 256\n", 1), Verdict::Skip);
        // 数字不同算同一种
        assert_eq!(f.handle(INFO, "llama_context: n_ctx = 4096\n", 2), Verdict::Skip);
        assert_eq!(f.handle(INFO, "sched_reserve: reserve took 4.99 ms\n", 3), Verdict::Print);
        assert_eq!(f.handle(INFO, "sched_reserve: reserve took 7.31 ms\n", 4), Verdict::Skip);
        // 换了措辞才是新的
        assert_eq!(f.handle(INFO, "llama_context: n_ubatch = 512\n", 5), Verdict::Print);
        // 被省略的行之后，再来一条新的照常打（省略不会「传染」）
        assert_eq!(f.handle(INFO, "ggml_metal_init: size = 2.00 MiB\n", 6), Verdict::Print);
    }

    #[test]
    fn t3_warning_first_time_then_rate_limited_with_count() {
        let mut f = Filter::new(false);
        let w = "init: embeddings required but some input tokens were not marked as outputs -> overriding\n";
        let other = "llama_context: n_ctx_seq (256) < n_ctx_train (32768)\n";
        assert_eq!(f.handle(WARN, w, 0), Verdict::Print);
        assert_eq!(f.handle(WARN, w, 1 * MIN), Verdict::Skip);
        assert_eq!(f.handle(WARN, w, 9 * MIN), Verdict::Skip);
        // 另一条警告互不影响：第一次必打
        assert_eq!(f.handle(WARN, other, 9 * MIN), Verdict::Print);
        // 10 分钟到：再打一遍，并附上省略的次数
        assert_eq!(f.handle(WARN, w, 10 * MIN), Verdict::PrintWithNote(2));
        // 计数从头再来
        assert_eq!(f.handle(WARN, w, 11 * MIN), Verdict::Skip);
        assert_eq!(f.handle(WARN, w, 20 * MIN), Verdict::PrintWithNote(1));
        // 数字不同的同一条警告算同一种（距它上次打出来才 6 分钟：省略）
        assert_eq!(f.handle(WARN, "llama_context: n_ctx_seq (512) < n_ctx_train (32768)\n", 15 * MIN), Verdict::Skip);
    }

    #[test]
    fn t4_cont_follows_parent() {
        let mut f = Filter::new(false);
        // 父行打出来 → 续行跟着打
        assert_eq!(f.handle(WARN, "load: control-looking token: 128247\n", 0), Verdict::Print);
        assert_eq!(f.handle(CONT, " was not control-type\n", 0), Verdict::Print);
        assert_eq!(f.handle(CONT, ".\n", 0), Verdict::Print);
        // 父行被省略 → 续行也省略，而且不额外计数（一条消息算一次）
        assert_eq!(f.handle(WARN, "load: control-looking token: 128247\n", MIN), Verdict::Skip);
        assert_eq!(f.handle(CONT, " was not control-type\n", MIN), Verdict::Skip);
        assert_eq!(f.handle(CONT, ".\n", MIN), Verdict::Skip);
        assert_eq!(f.handle(WARN, "load: control-looking token: 128247\n", 11 * MIN), Verdict::PrintWithNote(1));
        // 父行是 DEBUG → 续行省略
        assert_eq!(f.handle(DEBUG, "llama_kv_cache: layer  3: dev = MTL0\n", 0), Verdict::Skip);
        assert_eq!(f.handle(CONT, " more\n", 0), Verdict::Skip);
        // 没有任何父行时的第一个续行：保守保留
        assert_eq!(Filter::new(false).handle(CONT, "orphan\n", 0), Verdict::Print);
    }

    #[test]
    fn t5_verbose_prints_everything() {
        let mut f = Filter::new(true);
        for lv in [DEBUG, INFO, WARN, ERROR, CONT, NONE] {
            assert_eq!(f.handle(lv, "x\n", 0), Verdict::Print);
            assert_eq!(f.handle(lv, "x\n", 1), Verdict::Print);
        }
    }

    #[test]
    fn t6_shape_masks_numbers_and_pointers() {
        assert_eq!(shape("n_ctx = 256, took 4.99 ms\n"), "n_ctx = #, took #.# ms\n");
        assert_eq!(shape("k = 0x7f8a1c0030, v = 0x10A\n"), "k = 0x#, v = 0x#\n");
        assert_eq!(shape("no digits 中文\n"), "no digits 中文\n");
        assert_eq!(shape("layer  3: x12y\n"), "layer  #: x#y\n");
    }

    /// 实测（需要真模型，默认跳过）：
    /// ST_DIAG_GGUF=<模型路径> cargo test --release --lib engine_log:tests:t7 -- --ignored --nocapture
    /// 捕获引擎原始日志，分三段过一遍 Filter：「后端初始化 + 模型加载」「一条短文本的嵌入」
    /// 「一条接近生产分块长度的文本的嵌入」。各段列级别分布、过滤后打了几行、省了几行，
    /// 并把打出来的行按出处汇总、警告和错误打原文。用来复核「省掉的是重复、留下的是排障信息」。
    /// 升级 llama-cpp-2 之后重跑一遍。
    #[test]
    #[ignore]
    fn t7_real_model_report() {
        let Ok(gguf) = std::env::var("ST_DIAG_GGUF") else {
            eprintln!("未设 ST_DIAG_GGUF（模型文件路径），跳过");
            return;
        };
        crate::obs::Embedder::ggml_env_safe();
        static CAPTURED: Mutex<Vec<(u32, String, u64)>> = Mutex::new(Vec::new());
        extern "C" fn capture(
            level: ggml_log_level,
            text: *const std::os::raw::c_char,
            _: *mut std::os::raw::c_void,
        ) {
            if text.is_null() {
                return;
            }
            let s = unsafe { std::ffi::CStr::from_ptr(text) }
                .to_string_lossy()
                .into_owned();
            CAPTURED.lock().unwrap().push((level, s, now_ms()));
        }
        unsafe { llama_cpp_sys_2::llama_log_set(Some(capture), std::ptr::null_mut()) };

        use llama_cpp_2::context::params::LlamaContextParams;
        use llama_cpp_2::llama_backend::LlamaBackend;
        use llama_cpp_2::llama_batch::LlamaBatch;
        use llama_cpp_2::model::{AddBos, LlamaModel, params::LlamaModelParams};
        let backend = LlamaBackend::init().expect("后端初始化");
        #[cfg(target_os = "macos")]
        let params = LlamaModelParams::default().with_n_gpu_layers(99);
        #[cfg(not(target_os = "macos"))]
        let params = LlamaModelParams::default().with_n_gpu_layers(0);
        let model = LlamaModel::load_from_file(&backend, &gguf, &params).expect("加载模型");
        let after_load = CAPTURED.lock().unwrap().len();

        // 与 obs:Embedder:embed 同款：每条文本独立上下文，超长截断，按 512 一批解码
        let embed = |text: &str, n_tokens: &mut usize| {
            let tokens: Vec<_> = model
                .str_to_token(text, AddBos::Always)
                .expect("分词")
                .into_iter()
                .take(4096 - 8)
                .collect();
            *n_tokens = tokens.len();
            let total = tokens.len();
            let n_ctx = (total + 8 + 255) / 256 * 256;
            let mut ctx = model
                .new_context(
                    &backend,
                    LlamaContextParams::default()
                        .with_embeddings(true)
                        .with_n_batch(512)
                        .with_n_ctx(std::num::NonZeroU32::new(n_ctx as u32)),
                )
                .expect("建上下文");
            for (ci, chunk) in tokens.chunks(512).enumerate() {
                let mut batch = LlamaBatch::new(chunk.len(), 1);
                for (j, tok) in chunk.iter().enumerate() {
                    let g = ci * 512 + j;
                    batch.add(*tok, g as i32, &[0], g + 1 == total).expect("入 batch");
                }
                ctx.decode(&mut batch).expect("前向");
            }
            let _ = ctx.embeddings_seq_ith(0).expect("取嵌入");
            drop(ctx);
        };
        let mut marks = vec![("后端初始化 + 模型加载", after_load, 0usize)];
        let mut n = 0;
        embed("书童内核日志分流的实测文本。", &mut n);
        marks.push(("短文本嵌入（第一次建上下文）", CAPTURED.lock().unwrap().len(), n));
        embed(
            &"书童团队的工作记忆系统负责沉淀评审规则、业务口径与事故教训，检索时按混合召回排序并带出处。".repeat(30),
            &mut n,
        );
        marks.push(("接近生产长度的文本嵌入（第二次）", CAPTURED.lock().unwrap().len(), n));

        let lines = std::mem::take(&mut *CAPTURED.lock().unwrap());
        let name = |l: u32| match l {
            0 => "NONE",
            1 => "DEBUG",
            2 => "INFO",
            3 => "WARN",
            4 => "ERROR",
            5 => "CONT",
            _ => "?",
        };
        let mut f = Filter::new(false);
        let (mut start, mut all, mut printed_all, mut saved_all) = (0usize, 0usize, 0usize, 0usize);
        for (label, end, n_tokens) in marks.iter().copied() {
            let mut counts = [0usize; 6];
            let (mut printed, mut saved, mut shapes) =
                (0usize, 0usize, std::collections::BTreeMap::<String, usize>::new());
            for (level, text, now) in &lines[start..end] {
                counts[*level as usize] += 1;
                match f.handle(*level as i32, text, *now) {
                    Verdict::Skip => saved += 1,
                    v => {
                        printed += 1;
                        if *level != 5 {
                            let head: String = text.split_whitespace().next().unwrap_or("").to_string();
                            *shapes.entry(head).or_insert(0) += 1;
                        }
                        if *level >= 3 || matches!(v, Verdict::PrintWithNote(_)) {
                            eprintln!("      {} ｜ {}", name(*level), text.trim_end());
                        }
                    }
                }
            }
            all += end - start;
            printed_all += printed;
            saved_all += saved;
            eprintln!(
                "【{}】{} 行（{} token）：DEBUG {}、INFO {}、WARN {}、ERROR {}、CONT {} ｜ 打 {} 行、省 {} 行",
                label,
                end - start,
                n_tokens,
                counts[1],
                counts[2],
                counts[3],
                counts[4],
                counts[5],
                printed,
                saved
            );
            let brief: Vec<String> = shapes.iter().map(|(k, v)| format!("{}×{}", k, v)).collect();
            eprintln!("      打出来的行按出处：{}", brief.join("  "));
            start = end;
        }
        eprintln!("合计 {} 行：打 {} 行，省 {} 行（{:.1}%）", all, printed_all, saved_all, saved_all as f64 * 100.0 / all.max(1) as f64);
        // 第二次建上下文与第一次一模一样：除了按期限流的那条警告，应当全部省掉
        let third = lines[marks[1].1..].len();
        let third_printed = marks[2].1 - marks[1].1 - {
            let mut s = 0;
            let mut f = Filter::new(false);
            for (l, t, now) in &lines[..marks[1].1] {
                f.handle(*l as i32, t, *now);
            }
            for (l, t, now) in &lines[marks[1].1..] {
                if matches!(f.handle(*l as i32, t, *now), Verdict::Skip) {
                    s += 1;
                }
            }
            s
        };
        assert!(third_printed <= 2, "第二次建上下文仍有 {} / {} 行打出——去重没生效", third_printed, third);
        assert!(saved_all * 2 >= all, "省掉的不足一半——引擎日志的样子变了，规则需要重新评估");
    }
}
