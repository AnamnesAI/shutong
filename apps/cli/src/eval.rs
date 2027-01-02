//! 检索评测、基线对照及外部题集登记。

use serde_json::{json, Value};

use crate::Args;
use crate::client::{base, get, post};
use crate::i18n::{is_zh, t};
use crate::questions::{EVAL_QUESTIONS, EvalQ, eval_q_50, eval_q_150};
use crate::{die, pretty, snip};
// 注：EVAL_QUESTIONS_TEMPORAL 仅在 questions:eval_q_50 内拼装，本模块不直接引用。

/// 嵌入模型指纹（sha256 前 16 hex；shasum 系统自带，避免引新依赖）
fn model_fingerprint() -> String {
    let candidates = model_candidates_from(
        std::env::var("ST_HOME").ok().as_deref(),
        std::env::var_os("HOME").as_deref(),
        &repo_path("data/models/Qwen3-Embedding-0.6B-Q4_K_M-imat.gguf"));
    let Some(gguf) = candidates.iter().find(|p| std::path::Path::new(p).exists()) else {
        return String::new();
    };
    // 门控：Unix 保持 shasum CLI 原样；Windows 用既有 sha2 依赖进程内哈希
    //（shasum 系 macOS 工具；sha256 值与算法无关平台恒等）
    #[cfg(unix)]
    match std::process::Command::new("shasum").args(["-a", "256", gguf]).output() {
        Ok(o) => String::from_utf8_lossy(&o.stdout).split_whitespace().next().unwrap_or("")
            .chars().take(16).collect(),
        Err(_) => String::new(),
    }
    #[cfg(not(unix))]
    {
        file_sha256(gguf).map(|h| h.chars().take(16).collect()).unwrap_or_default()
    }
}

/// 模型文件候选路径，先找到的用作指纹（纯函数——环境变量由调用方读出传入，测试免
/// set_var/remove_var）。指纹取的是本机文件，是「内核所用模型」的代理，评测与内核同机
/// 时才成立。
/// 设了 ST_HOME（非空）：只认 $ST_HOME/models/…——内核同口径，显式指定不旁落到别处。
/// 未设：先找默认部署形态 $HOME/.shutong/models/…，再找仓库开发形态（仓根 data/models，
/// 以及内核 data_root 缺省 ../data 的 cwd 相对写法）。评测进程自己通常没带 ST_HOME
/// （发布门、月度评测都从仓根直接跑），生产内核则由 launchd 带 ST_HOME=~/.shutong 拉起。
/// 此前只找仓库形态：仓库 data/models 不存在，每版都误报「unlocked-model（模型缺失）」，
/// 这道核对一直空转。
fn model_candidates_from(st_home: Option<&str>, home: Option<&std::ffi::OsStr>, repo_rel: &str) -> Vec<String> {
    const NAME: &str = "Qwen3-Embedding-0.6B-Q4_K_M-imat.gguf";
    if let Some(h) = st_home.filter(|s| !s.is_empty()) {
        return vec![format!("{h}/models/{NAME}")];
    }
    let mut out = Vec::new();
    if let Some(h) = home {
        out.push(std::path::Path::new(h).join(".shutong").join("models").join(NAME)
            .to_string_lossy().into_owned());
    }
    out.push(repo_rel.to_string());
    out.push(format!("data/models/{NAME}"));
    out.push(format!("../data/models/{NAME}"));
    out
}

/// T11cwd 收口：eval 附属文件（docs/evals、trend、MODEL.lock）的
/// 缺省相对路径按仓根解析——从仓根或 desktop/ 下运行都指向同一文件（原 cwd 相对路径从
/// desktop/ 跑会读错/写错位置）。只用于缺省值；显式传参（--out/--file）原样尊重，
/// 不经本函数。
/// 泄漏门修正：旧实现用编译期 env!("CARGO_MANIFEST_DIR") 锚仓根，会把
/// 构建机绝对路径（含用户名与仓库路径）烤进发布件——.cargo/config.toml 的
/// remap-path-prefix 管不到 env!，泄漏门 strings 实测命中 1 条。改为运行时探测：
/// 起点依次尝试 cwd（从仓根或 desktop/ 下运行，T11 初衷不变）→ 本机 exe 所在目录
///（本机构建、二进制还在仓库 target/ 下时上溯能找到仓根）；都找不到则原样返回 rel
///（cwd 相对路径，不烤任何绝对路径）。环境变量 ST_REPO_ROOT（非空才生效）可显式指定仓根。
fn repo_path(rel: &str) -> String {
    // ① 显式覆盖：ST_REPO_ROOT 非空才用（空串视同未设）
    let override_ = std::env::var("ST_REPO_ROOT").ok()
        .filter(|s| !s.trim().is_empty())
        .map(std::path::PathBuf::from);
    // ② 起点依次尝试：cwd 优先；找不到仓根再用 exe 所在目录上溯
    let mut starts: Vec<std::path::PathBuf> = Vec::new();
    if let Ok(cwd) = std::env::current_dir() { starts.push(cwd); }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() { starts.push(dir.to_path_buf()); }
    }
    for start in &starts {
        if start.ancestors().any(is_repo_root) {
            return repo_path_from(start, rel, override_.as_deref());
        }
    }
    // ③ 全部起点都找不到仓根：交纯函数兜底（override 在场仍生效；否则原样返回 rel）
    repo_path_from(std::path::Path::new(""), rel, override_.as_deref())
}

fn is_repo_root(p: &std::path::Path) -> bool {
    (p.join("Cargo.toml").is_file() && p.join("apps/cli/Cargo.toml").is_file())
        || p.join("desktop/Cargo.toml").is_file()
}

/// T11 仓根解析纯函数（不读环境变量——override 由入口 repo_path 传参表达，测试免
/// set_var/remove_var）：① override 在场直接作仓根；② 否则从 start 逐级向上找含
/// workspace Cargo.toml + apps/cli/Cargo.toml（或兼容旧 desktop/Cargo.toml）的目录作仓根，返回 <仓根>/<rel>——canonicalize 失败（目标尚未
/// 生成，如首写 MODEL.lock）返回拼接路径，fs 写入按路径创建不受影响；③ 找不到仓根
/// 原样返回 rel（cwd 相对路径，不烤任何绝对路径）。
fn repo_path_from(start: &std::path::Path, rel: &str, override_: Option<&std::path::Path>) -> String {
    let root = override_.map(|p| p.to_path_buf()).or_else(|| {
        start.ancestors().find(|p| is_repo_root(p))
            .map(|p| p.to_path_buf())
    });
    match root {
        Some(root) => {
            let p = root.join(rel);
            p.canonicalize().unwrap_or(p).to_string_lossy().into_owned()
        }
        None => rel.to_string(),
    }
}

/// 50 题集导出成册（jsonl+md 双形态；答案锚定=关键词，出处锚定=预期命中文件清单）
fn eval_export_questions(a: &Args) {
    // 缺省 docs/evals 按仓根解析（显式 --out 原样尊重）
    let dir = a.opt("out").map(String::from).unwrap_or_else(|| repo_path("docs/evals"));
    let _ = std::fs::create_dir_all(&dir);
    let mut jsonl = String::new();
    let mut md = vec![
        t("# Eval Question Set 50 (evalset50)", "# 评测题集 50（evalset50）").to_string(),
        String::new(),
        t(
            "> Recall@5 keyword matching; keywords=answer anchors, expected_files=source anchors (manual registration or baseline backfill)",
            "> Recall@5 关键词法判定；keywords=答案锚定，expected_files=出处锚定（人工登记或基线运行回填）",
        ).to_string(),
        String::new(),
        t("| ID | Question | Answer Anchor Keywords |", "| 题号 | 问题 | 答案锚定关键词 |").to_string(),
        "|---|---|---|".to_string(),
    ];
    for (qid, q, kws) in EVAL_QUESTIONS {
        let item = serde_json::json!({"id": qid, "question": q, "keywords": kws, "expected_files": []});
        jsonl.push_str(&item.to_string());
        jsonl.push('\n');
        let sep = if is_zh() { "、" } else { ", " };
        md.push(format!("| {qid} | {q} | {} |", kws.join(sep)));
    }
    let jp = format!("{dir}/questions.jsonl");
    let mp = format!("{dir}/QUESTIONS.md");
    std::fs::write(&jp, jsonl).unwrap_or_else(|e| {
        if is_zh() { die(&format!("写 {jp} 失败: {e}")); } else { die(&format!("Failed to write {jp}: {e}")); }
    });
    std::fs::write(&mp, md.join("\n")).unwrap_or_else(|e| {
        if is_zh() { die(&format!("写 {mp} 失败: {e}")); } else { die(&format!("Failed to write {mp}: {e}")); }
    });
    if is_zh() {
        println!("题集成册 → {jp} + {mp}（{} 题）", EVAL_QUESTIONS.len());
    } else {
        println!("Exported question set -> {jp} + {mp} ({} questions)", EVAL_QUESTIONS.len());
    }
}

/// 趋势文本图（eval-trend.jsonl → 表+火花线）
fn eval_trend(a: &Args) {
    // 缺省 docs/eval-trend.jsonl 按仓根解析（显式 --file 原样尊重）
    let path = a.opt("file").map(String::from).unwrap_or_else(|| repo_path("docs/eval-trend.jsonl"));
    let text = std::fs::read_to_string(&path).unwrap_or_default();
    let mut rows: Vec<(String, f64)> = vec![];
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line.trim()) else { continue };
        if let (Some(d), Some(s)) = (v["date"].as_str(), v["evalset50_hybrid"].as_f64()) {
            rows.push((d.to_string(), s));
        }
    }
    if rows.is_empty() {
        die(&format!("{}: {path}", t("No data in trend file", "趋势文件无数据")));
    }
    if is_zh() {
        println!("── evalset50 hybrid 趋势（{} 个点）──", rows.len());
    } else {
        println!("── evalset50 hybrid trend ({} points) ──", rows.len());
    }
    const BARS: &[char] = &['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    let (mut lo, mut hi) = (1.0f64, 0.0f64);
    for (_, s) in &rows { lo = lo.min(*s); hi = hi.max(*s); }
    for (d, s) in &rows {
        let bin = if hi > lo { (((s - lo) / (hi - lo)) * 7.0).round() as usize } else { 7 };
        println!("{}  {:.3} {}", d, s, BARS[bin]);
    }
    if is_zh() {
        println!("区间 {lo:.3} – {hi:.3}；最新 {:.3}（{}）", rows.last().unwrap().1, rows.last().unwrap().0);
    } else {
        println!("Range {lo:.3} - {hi:.3}; latest {:.3} ({})", rows.last().unwrap().1, rows.last().unwrap().0);
    }
}

/// 检索结果匹配面：file+title+text 拼接（chunk 车道）；memory 车道无 file 时回落 id+title+text。
fn blob_of(r: &Value) -> String {
    let file = r["file"].as_str().unwrap_or("");
    let head = if file.is_empty() { r["id"].as_str().unwrap_or("") } else { file };
    format!("{head}{}{}", r["title"].as_str().unwrap_or(""), r["text"].as_str().unwrap_or(""))
}

fn valid_search_kind(s: &str) -> bool {
    matches!(s, "" | "chunk" | "memory" | "all")
}

fn resolve_search_kind<'a>(cli_opt: Option<&'a str>, q_kind: &'a str) -> Option<&'a str> {
    let chosen = cli_opt.unwrap_or(q_kind).trim();
    if chosen.is_empty() { None } else { Some(chosen) }
}

/// gold 锚词首个命中排名（1 起；None=窗口内未命中）
fn gold_rank_in(arr: &[Value], kws: &[String]) -> Option<usize> {
    arr.iter().position(|r| {
        let b = blob_of(r);
        kws.iter().any(|k| !k.is_empty() && b.contains(k))
    }).map(|i| i + 1)
}

/// decoy 锚词首个命中排名（1 起；无 decoy 题恒 None）
fn decoy_rank_in(arr: &[Value], decoys: &[String]) -> Option<usize> {
    if decoys.is_empty() { return None; }
    arr.iter().position(|r| {
        let b = blob_of(r);
        decoys.iter().any(|d| !d.is_empty() && b.contains(d))
    }).map(|i| i + 1)
}

/// H3 trap 判定：strict（缺省）=decoy 进入 top-k 即 trap；
/// lenient=放宽为「decoy 不得排在 gold 之前」（gold 窗口内缺席视为排最后 → 仍 trap）。
fn is_trap(decoy_rank: Option<usize>, gold_rank: Option<usize>, lenient: bool) -> bool {
    match decoy_rank {
        None => false,
        Some(d) => if lenient { gold_rank.map_or(true, |g| d < g) } else { true },
    }
}

// ═══ ：秩敏感指标（纯函数，聚合逐题 gold_rank；不依赖内核/网络）═══

/// MRR@k——逐题倒数排名均值：命中（1≤rank≤k）取 1/rank，未命中（None 或 rank>k）
/// 取 0，对全部题目求均值（未命中计入分母）。k=检索窗口 top_n；空输入返回 0（除零守卫）。
fn mrr_at_k(ranks: &[Option<usize>], k: usize) -> f64 {
    if ranks.is_empty() { return 0.0; }
    let sum: f64 = ranks.iter().map(|r| match r {
        Some(rank) if *rank >= 1 && *rank <= k => 1.0 / (*rank) as f64,
        _ => 0.0,
    }).sum();
    sum / ranks.len() as f64
}

/// nDCG@k——二值相关、单 gold 口径：命中取 1/log2(rank+1)，未命中（None 或 rank>k）
/// 取 0，对全部题目求均值。单相关文档的理想 DCG=1（IDCG=1），均值即归一化结果。
fn ndcg_at_k(ranks: &[Option<usize>], k: usize) -> f64 {
    if ranks.is_empty() { return 0.0; }
    let sum: f64 = ranks.iter().map(|r| match r {
        Some(rank) if *rank >= 1 && *rank <= k => 1.0 / ((*rank) as f64 + 1.0).log2(),
        _ => 0.0,
    }).sum();
    sum / ranks.len() as f64
}

/// top-n 解析（纯函数便于单测）——缺省 15（C1-⑤ 第二阶段窗口口径切换：单一 K=15，
/// 登记=评测=15；历史 k=5 时代行见，勿跨口径比较），
/// clamp 1..=20（既喂检索 top_n 也喂秩敏感指标 k）；非数值 die（坏参早退不浪费整轮跑批，
/// 与 --max-tokens 同口径）。temporal/frozen 短腿例外：调用点显式 --top-n 5（release_check
/// 第 3 步短腿行 / 可选评测脚本 冻结门），短腿判定语义绑定 5 窗基线。
fn parse_top_n(opt: Option<&str>) -> usize {
    match opt {
        None => 15,
        Some(s) => s.parse::<usize>()
            .unwrap_or_else(|_| die(t(
                "--top-n requires a positive integer (retrieval window = rank metric k, 1-20)",
                "--top-n 需要正整数（检索窗口=秩敏感指标 k，1-20）",
            )))
            .clamp(1, 20),
    }
}

// ═══ ：expected_files 出处锚定（登记工具 + MAP@k）═══

/// expected_files 字段三态。Missing=键不存在；Empty=键存在但 null/空数组/空串数组；
/// Filled=非空数组（登记在册）。非数组非 null 的异常形态按 Filled(vec![]) 处理——既有值
/// 不可解读时不自动覆盖，调用方按「形态异常跳过」进摘要。
enum ExpectedState { Missing, Empty, Filled(Vec<String>) }

fn expected_state(v: &Value) -> ExpectedState {
    match v.get("expected_files") {
        None => ExpectedState::Missing,
        Some(Value::Null) => ExpectedState::Empty,
        Some(Value::Array(xs)) => {
            let fs: Vec<String> = xs.iter().filter_map(|x| x.as_str().map(String::from)).collect();
            if fs.is_empty() { ExpectedState::Empty } else { ExpectedState::Filled(fs) }
        }
        Some(_) => ExpectedState::Filled(vec![]),
    }
}

/// 题 id → expected_files 全集（纯函数便于单测；只收非空数组，空/缺失/异常形态不入表
/// MAP 只对带全集的题有定义）。embedding 包装用内嵌快照，测试用 _from 变体注 fixture。
fn expected_files_map_from(text: &str) -> std::collections::BTreeMap<String, Vec<String>> {
    text.lines().filter(|l| !l.trim().is_empty())
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter_map(|v| {
            let id = v["id"].as_str()?.to_string();
            match expected_state(&v) {
                ExpectedState::Filled(fs) if !fs.is_empty() => Some((id, fs)),
                _ => None,
            }
        })
        .collect()
}

/// AP@k（逐题平均精度，纯函数便于单测）——expected_files 中每个文件在 top-k 窗口的
/// 首中排名 r_i（命中=file 严格相等的最早条目，窗口重复文件取最早；未中不计入分子），
/// 分子项按**排名序**累计（r_i 处的累计命中数/r_i——与 expected 数组序无关），分母=
/// min(|expected| 去重, k)。expected 含重复文件时先去重（防御手工登记）；空全集/k=0 → 0
/// （除零守卫）。自洽锚：单文件全集 AP=1/r 即与 MRR 同值。
fn ap_at_k(expected: &[String], window: &[Value], k: usize) -> f64 {
    if expected.is_empty() || k == 0 { return 0.0; }
    let mut exp: Vec<&str> = expected.iter().map(String::as_str).collect();
    exp.sort_unstable();
    exp.dedup();
    let wlen = window.len().min(k);
    let mut ranks: Vec<usize> = exp.iter().filter_map(|f| {
        (0..wlen).find(|&i| window[i]["file"].as_str() == Some(*f)).map(|i| i + 1)
    }).collect();
    ranks.sort_unstable();
    let mut sum = 0.0f64;
    for (i, r) in ranks.iter().enumerate() {
        sum += (i + 1) as f64 / *r as f64;
    }
    sum / exp.len().min(k) as f64
}

/// 单行回填（字节外科手术，纯函数便于单测）——serde_json 无 preserve_order，
/// 整行 parse→to_string 会把既有键重排成字典序制造无关 diff；此处只在原行字节上动
/// expected_files 一处，其余字节原样保留：
/// 行内无该键 → 在结尾 `}` 前插入 `, "expected_files": [...]`（行尾空白随 trim 丢弃）；
/// 行内已有该键 → 仅当既有值为空 span（[]/null，调用方先经 expected_state 判空）原位替换。
/// 前置条件：line 为可解析 JSON 对象（调用方已 parse）；files_json 用 serde_json 标准序列化。
fn register_line(line: &str, files: &[String]) -> String {
    let files_json = serde_json::to_string(files).unwrap_or_else(|_| "[]".to_string());
    let t = line.trim_end();
    const KEY: &str = "\"expected_files\"";
    // 键定位：要求其后（跳空白）紧跟 ':'——合法 JSON 里字符串值内的引号必转义为 \"，
    // \"expected_files\" 形态不含「s 后紧跟引号」字节序列，天然不误配；冒号后验双保险
    let mut key_at = None;
    let mut from = 0usize;
    while let Some(i) = t[from..].find(KEY) {
        let abs = from + i;
        if t[abs + KEY.len()..].trim_start().starts_with(':') { key_at = Some(abs); break; }
        from = abs + KEY.len();
    }
    if let Some(ka) = key_at {
        // 已有空值 span 原位替换：键后寻 ':'，跳空白到值起点；空值只可能 [] 或 null
        let b = t.as_bytes();
        let colon_at = ka + KEY.len() + t[ka + KEY.len()..].find(':').expect("定位时已验证冒号在场");
        let mut vstart = colon_at + 1;
        while vstart < b.len() && (b[vstart] == b' ' || b[vstart] == b'\t') { vstart += 1; }
        let vend = if b.get(vstart) == Some(&b'[') {
            t[vstart..].find(']').expect("空数组必有 ']'（调用方已判空）") + vstart + 1
        } else {
            vstart + 4  // null
        };
        format!("{}{}{}", &t[..vstart], files_json, &t[vend..])
    } else {
        // 追加：结尾 `}` 前插 `, "expected_files": [...]`
        format!("{}, \"expected_files\": {files_json}}}", &t[..t.len() - 1])
    }
}

/// 整文件回填 round-trip（纯函数便于单测）——逐行处理，行尾换行字节结构原样保留：
/// 空行/JSON 解析失败的行原样保留（防手改半行被静默吞掉）；expected_files 非空（已登记）
/// 逐字节不动；空行（Missing/Empty）且登记表有该题才回填。返回（新全文, 回填行数, 已登记
/// 保留行数）。
fn rewrite_jsonl_with_expected(text: &str, regs: &std::collections::BTreeMap<String, Vec<String>>)
    -> (String, usize, usize) {
    let mut out = String::with_capacity(text.len() + regs.len() * 64);
    let (mut filled, mut kept) = (0usize, 0usize);
    for line in text.split_inclusive('\n') {
        let core = line.trim_end_matches('\n').trim_end_matches('\r');
        let parsed: Option<Value> = if core.trim().is_empty() { None } else { serde_json::from_str(core).ok() };
        let new_core = match parsed {
            Some(v) if v.is_object() => {
                let id = v["id"].as_str().unwrap_or_default();
                match expected_state(&v) {
                    ExpectedState::Filled(fs) if !fs.is_empty() => { kept += 1; core.to_string() }
                    ExpectedState::Filled(_) => core.to_string(),  // 形态异常：不自动覆盖不重复插键
                    // Missing/Empty 且登记表有该题 → 回填
                    _ => match regs.get(id) {
                        Some(files) if !files.is_empty() => { filled += 1; register_line(core, files) }
                        _ => core.to_string(),
                    },
                }
            }
            _ => core.to_string(),  // 空行/非对象行原样（登记模式对坏行在入口另行 die）
        };
        out.push_str(&new_core);
        out.push_str(&line[core.len()..]);
    }
    (out, filled, kept)
}

/// token 粗估——启发式（非精确 tokenizer，勿用于计费口径）：CJK 每字 ≈1 token，
/// 其余字符（按 ASCII 语义）每 4 字符 ≈1 token（向上取整）。
fn est_tokens(s: &str) -> u64 {
    let (mut cjk, mut other) = (0u64, 0u64);
    for c in s.chars() {
        if matches!(c, '\u{2E80}'..='\u{9FFF}' | '\u{F900}'..='\u{FAFF}' | '\u{FF00}'..='\u{FFEF}') { cjk += 1 } else { other += 1 }
    }
    cjk + (other + 3) / 4
}

/// 按 token 预算装填结果列表——按排名顺序取前缀，首个装不下的结果处截断
/// （None=不启用，原样返回；recall 判定只数装填进预算内的结果）。
fn load_within_budget(arr: &[Value], budget: Option<u64>) -> Vec<Value> {
    let Some(budget) = budget else { return arr.to_vec() };
    let mut used = 0u64;
    let mut out = vec![];
    for r in arr {
        let t = est_tokens(&blob_of(r));
        if used + t > budget { break; }
        used += t;
        out.push(r.clone());
    }
    out
}

/// budget → 检索广度 lane_k（HybridParams 既有字段，经请求体 params 通道透传；mid=内核缺省 20）
fn budget_lane_k(b: &str) -> Option<u64> {
    match b { "low" => Some(10), "mid" => Some(20), "high" => Some(50), _ => None }
}

/// H10：git SHA（仓库外运行/非 git 目录 → None → JSON null）
fn git_sha() -> Option<String> {
    let o = std::process::Command::new("git").args(["rev-parse", "HEAD"]).output().ok()?;
    if !o.status.success() { return None; }
    let s = String::from_utf8_lossy(&o.stdout).trim().to_string();
    if s.is_empty() { None } else { Some(s) }
}

fn sha256_hex(s: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(s.as_bytes());
    format!("{:x}", h.finalize())
}

/// H10：单模式统计桶
#[derive(Default, Clone)]
struct ModeStat { correct: u32, trap: u32, ms_sum: f64, n: u32 }

/// 四舍五入保留 4 位小数（rank_metrics 展示口径，免浮点尾巴进 report.json）
fn round4(x: f64) -> f64 { (x * 10000.0).round() / 10000.0 }

/// 从逐题结果提取某车道（mode）的 gold_rank 序列——None=未命中；该题未跑此车道
/// 的条目不计入分母（车道间逐题对齐），缺 gold_rank 字段按未命中兜底。
/// temporal 题不计入——per_mode.{total,correct_rate} 是锚区分母（temporal
/// 另列 tstats），rank_metrics 与同对象邻近字段分母必须一致，否则 temporal 题数变动
/// 会造成 mrr/ndcg 漂移而 correct_rate 不动的假回归。
fn ranks_of_mode(results: &[Value], mode: &str) -> Vec<Option<usize>> {
    results.iter()
        .filter(|r| r["kind"].as_str() != Some("temporal"))
        .filter(|r| !r["modes"][mode].is_null())
        .map(|r| r["modes"][mode]["gold_rank"].as_u64().map(|v| v as usize))
        .collect()
}

/// H10：report.json 组装（纯函数便于单测；ts_utc 由调用方注入）
/// D3b：新增 kind 参数——--kind 过滤须标注进 json（口径可追溯，diff 可辨）。
/// 新增 top_n 参数——每车道聚合 rank_metrics {k, mrr, ndcg}（输入=results 逐题
/// gold_rank 的**锚区**子集，与 per_mode.total 同分母；temporal 另列 by_kind）；k 与
/// 检索窗口同口径；schema 随新增字段升 minor 1→1.1。
/// 新增 lane_aps 参数——每车道 rank_metrics 增 "map"（MAP@k=带全集题的 AP 均值，
/// round4；**分母=带全集题数**，与 mrr/ndcg 的锚区分母不同口径：expected_files 登记逐题
/// 稀疏，AP 只对有全集的题有定义）；该车道无全集题时整个 map 字段省略（与 B8 车道探测
/// 消费方「有则带无则省」同款，bash 侧收集整个 rank_metrics 对象自动带上）；schema 随升
/// minor 1.1→1.2。
fn build_report_json(set_label: &str, mode_names: &[String], budget: Option<&str>, max_tokens: Option<u64>,
                     trap_lenient: bool, params: &Option<Value>, mrl: Option<u64>, deep: bool,
                     git: Option<String>, questions_sha: String, judged: usize,
                     stats: &[(String, ModeStat)], by_kind: &Value, results: &[Value], top_n: usize,
                     lane_aps: &[(String, f64)], ts_utc: &str, kind: Option<&str>) -> Value {
    let mut per_mode = json!({});
    for (m, st) in stats {
        // 秩敏感指标——逐题 gold_rank 聚合（单 gold 二值相关；k=检索窗口 top_n）
        let ranks = ranks_of_mode(results, m);
        // map 仅在该车道有带全集题（AP 分母>0）时输出，字段整体省略而非置 null
        let mut rank_metrics = json!({ "k": top_n, "mrr": round4(mrr_at_k(&ranks, top_n)),
            "ndcg": round4(ndcg_at_k(&ranks, top_n)) });
        if let Some((_, ap)) = lane_aps.iter().find(|(lm, _)| lm == m) {
            rank_metrics["map"] = json!(round4(*ap));
        }
        per_mode[m] = json!({
            "total": st.n, "correct": st.correct,
            "correct_rate": if st.n > 0 { st.correct as f64 / st.n as f64 } else { 0.0 },
            "trap_count": st.trap,
            "avg_ms": if st.n > 0 { (st.ms_sum / st.n as f64 * 100.0).round() / 100.0 } else { 0.0 },
            "rank_metrics": rank_metrics,
        });
    }
    json!({
        // /：秩敏感字段与 MAP@k 进 schema → minor 升版
        "schema": 1.2,
        "generated_utc": ts_utc,
        "mode": {
            "set": set_label,
            "modes": mode_names,
            "budget": budget,
            "max_tokens": max_tokens,
            "trap_lenient": trap_lenient,
            "params": params,
            "mrl": mrl,
            "deep": deep,
            "kind": kind,
        },
        "git_sha": git,
        "questions_sha256": questions_sha,
        "questions_count": judged,
        "summary": { "per_mode": per_mode, "by_kind": by_kind },
        "results": results,
    })
}

/// H10：lint 单题集校验（纯函数便于单测）——返回（硬违规, 警告），逐条带 题:行 说明
fn lint_set(name: &str, qs: &[EvalQ]) -> (Vec<String>, Vec<String>) {
    lint_set_with_zh(name, qs, is_zh())
}

fn lint_set_with_zh(name: &str, qs: &[EvalQ], zh: bool) -> (Vec<String>, Vec<String>) {
    let mut hard = vec![];
    let mut warn = vec![];
    let mut seen_id: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    let mut seen_q: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    let mut kw_owners: std::collections::HashMap<&str, Vec<&str>> = std::collections::HashMap::new();
    let mut kwset_owners: std::collections::HashMap<Vec<&str>, Vec<&str>> = std::collections::HashMap::new();
    for q in qs {
        if q.id.trim().is_empty() {
            let idx = seen_id.len() + 1;
            hard.push(if zh { format!("[{name}] 题{idx}：id 为空") } else { format!("[{name}] question #{idx}: empty id") });
        } else if let Some(prev) = seen_id.insert(q.id.as_str(), 0) {
            let _ = prev;
            hard.push(if zh { format!("[{name}] {}：题 id 重复", q.id) } else { format!("[{name}] {}: duplicate question id", q.id) });
        }
        if q.question.trim().is_empty() {
            hard.push(if zh { format!("[{name}] {}：题面为空", q.id) } else { format!("[{name}] {}: empty question text", q.id) });
        } else if let Some(_) = seen_q.insert(q.question.as_str(), 0) {
            hard.push(if zh { format!("[{name}] {}：题面重复", q.id) } else { format!("[{name}] {}: duplicate question text", q.id) });
        }
        if q.keywords.is_empty() {
            hard.push(if zh {
                format!("[{name}] {}：无 gold 锚词（keywords 为空，无法判定命中）", q.id)
            } else {
                format!("[{name}] {}: missing gold anchors (empty keywords, cannot judge hit)", q.id)
            });
        }
        let mut dup_kw: Vec<String> = vec![];
        for k in &q.keywords {
            if k.trim().is_empty() {
                hard.push(if zh { format!("[{name}] {}：gold 锚词为空白串", q.id) } else { format!("[{name}] {}: blank gold anchor", q.id) });
            }
            if q.keywords.iter().filter(|k2| k2 == &k).count() > 1 && !dup_kw.contains(k) { dup_kw.push(k.clone()); }
        }
        for k in &dup_kw {
            hard.push(if zh { format!("[{name}] {}：同题重复 gold 锚词「{k}」", q.id) } else { format!("[{name}] {}: duplicate gold anchor '{k}'", q.id) });
        }
        if q.decoy_invalid {
            hard.push(if zh {
                format!("[{name}] {}：decoy 类型非法（应为字符串或字符串数组）", q.id)
            } else {
                format!("[{name}] {}: invalid decoy type (expected string or string array)", q.id)
            });
        }
        if !valid_search_kind(q.search_kind.as_str()) {
            hard.push(if zh {
                format!("[{name}] {}：search_kind '{}' 非法（应为 chunk|memory|all）", q.id, q.search_kind)
            } else {
                format!("[{name}] {}: invalid search_kind '{}' (expected chunk|memory|all)", q.id, q.search_kind)
            });
        }
        if q.decoy_present && q.decoy.is_empty() {
            hard.push(if zh {
                format!("[{name}] {}：decoy 为空（非空字符串/数组，或不写字段）", q.id)
            } else {
                format!("[{name}] {}: empty decoy (use non-empty string/array or omit field)", q.id)
            });
        }
        const MIN_DECOY_ANCHOR_CHARS: usize = 3;
        for d in &q.decoy {
            let trimmed = d.trim();
            if trimmed.is_empty() {
                hard.push(if zh { format!("[{name}] {}：decoy 锚词为空白串", q.id) } else { format!("[{name}] {}: blank decoy anchor", q.id) });
                continue;
            }
            if trimmed.chars().count() < MIN_DECOY_ANCHOR_CHARS {
                warn.push(if zh {
                    format!("[{name}] {}：decoy '{trimmed}' 少于 {MIN_DECOY_ANCHOR_CHARS} 个字符（子串误触发 trap 风险）", q.id)
                } else {
                    format!("[{name}] {}: decoy '{trimmed}' is shorter than {MIN_DECOY_ANCHOR_CHARS} chars (substring false-trap risk)", q.id)
                });
            }
            if let Some(k) = q.keywords.iter().find(|k| k.as_str() == d.as_str() || k.as_str().contains(d.as_str()) || d.as_str().contains(k.as_str())) {
                hard.push(if zh {
                    format!("[{name}] {}：decoy「{d}」与本题 gold 锚词「{k}」相同或互为子串（判定自相矛盾）", q.id)
                } else {
                    format!("[{name}] {}: decoy '{d}' equals or overlaps substring with own gold anchor '{k}' (contradictory judgment)", q.id)
                });
            }
            if q.question.contains(d.as_str()) {
                warn.push(if zh {
                    format!("[{name}] {}：decoy「{d}」出现在本题题面（检索偏置风险）", q.id)
                } else {
                    format!("[{name}] {}: decoy '{d}' appears in question text (retrieval bias risk)", q.id)
                });
            }
            let cross: Vec<&str> = qs.iter()
                .filter(|o| !std::ptr::eq(*o, q) && o.keywords.iter().any(|k| k.as_str() == d.as_str() || k.as_str().contains(d.as_str()) || d.as_str().contains(k.as_str())))
                .map(|o| o.id.as_str()).collect();
            if !cross.is_empty() {
                warn.push(if zh {
                    format!("[{name}] {}：decoy「{d}」与他题 gold 锚词成包含关系（{}）——孪生家族常见，确认非笔误", q.id, cross.join(","))
                } else {
                    format!("[{name}] {}: decoy '{d}' has substring overlap with another question's gold anchor ({}) — common in twin families, verify not a typo", q.id, cross.join(","))
                });
            }
        }
        for k in &q.keywords { kw_owners.entry(k.as_str()).or_default().push(q.id.as_str()); }
        let mut prof: Vec<&str> = q.keywords.iter().map(String::as_str).collect();
        prof.sort_unstable();
        kwset_owners.entry(prof).or_default().push(q.id.as_str());
    }
    for (k, ids) in &kw_owners {
        if ids.len() > 1 {
            warn.push(if zh {
                format!("[{name}] gold 锚词「{k}」被 {} 题共享（{}）", ids.len(), ids.join(","))
            } else {
                format!("[{name}] gold anchor '{k}' shared by {} questions ({})", ids.len(), ids.join(","))
            });
        }
    }
    for (prof, ids) in &kwset_owners {
        if ids.len() > 1 {
            warn.push(if zh {
                format!("[{name}] 锚词集完全相同（{}）：{}——命中判定不可区分", prof.join("、"), ids.join(","))
            } else {
                format!("[{name}] identical anchor set ({}): {} — hit judgment indistinguishable", prof.join(", "), ids.join(","))
            });
        }
    }
    (hard, warn)
}

/// temporal trap 否决开关。口径（修正文案）：按**有效值**判定
/// 显式 temporal_boost=0 才关；无 params / 拼写变体时用内核缺省 0.1（即否决）。
/// 定版证据运行（--params 携带 temporal_boost>0）与缺省趋势运行（有效 boost=0.1）
/// 都启用否决门；只有显式压到 0 的纯趋势运行不否决（时间锚题在无时间加成时本就
/// 预期 trap，那是 A 类判定的「boost=0 恶化态」，不是题集缺陷）。
fn temporal_veto_on(params: &Option<Value>) -> bool {
    // 内核 Default temporal_boost=0.1——否决门按**有效值**判定
    // （显式 0 才关；无 params 时用内核缺省 0.1，与定版口径一致）。
    params.as_ref().and_then(|p| p.get("temporal_boost")).and_then(|v| v.as_f64()).unwrap_or(0.1) > 0.0
}

// ═══ D3b/：--kind 过滤 / --out 缺省 / TARGET 横幅 / --frozen 冻结门编排 ═══

/// D3b：--kind 过滤（纯函数便于单测）——None=不过滤（现状全量）；Some(k)=只留 kind==k；
/// 过滤后空集返回 None（调用方 die：--kind 与该题集脱钩，静默跑 0 题无意义）。
fn filter_by_kind(qs: Vec<EvalQ>, kind: Option<&str>) -> Option<Vec<EvalQ>> {
    let Some(k) = kind else { return Some(qs) };  // 不过滤=原样全量（勿用 `?`：会把缺省误判成空集）
    let out: Vec<EvalQ> = qs.into_iter().filter(|q| q.kind == k).collect();
    if out.is_empty() { None } else { Some(out) }
}

/// D3b：--kind 解析——只接受 anchor|temporal，其他值 die（防静默跑错题集）。
fn kind_filter_of(a: &Args) -> Option<&str> {
    let k = a.opt("kind")?;
    if k != "anchor" && k != "temporal" {
        if is_zh() {
            die(&format!("--kind 只接受 anchor|temporal（收到 {k}）"));
        } else {
            die(&format!("--kind only accepts anchor|temporal (got {k})"));
        }
    }
    Some(k)
}

/// 默认报告写到临时目录，显式传入的输出位置优先。
fn eval_out_path(opt: Option<&str>, ts_utc: &str) -> (String, bool) {
    match opt {
        Some(p) => (p.to_string(), true),
        None => (std::env::temp_dir().join(format!("eval-report-{ts_utc}.md"))
            .to_string_lossy().into_owned(), false),
    }
}

/// TARGET 横幅判定（纯函数便于单测）——未显式设 ST_CLI_BASE 且解析出的 base 含 8431
/// （生产端口）时打醒目警告（无 ST_CLI_BASE 静默打生产 eval 事故）。
fn prod_direct_warning(base_url: &str, st_cli_base_set: bool) -> bool {
    !st_cli_base_set && base_url.contains("8431")
}

/// D3b：大文件 sha256（shasum 系统自带，与 model_fingerprint 同口径；失败 None）
#[cfg(unix)]
fn file_sha256(path: &str) -> Option<String> {
    let o = std::process::Command::new("shasum").args(["-a", "256", path]).output().ok()?;
    if !o.status.success() { return None; }
    let s = String::from_utf8_lossy(&o.stdout);
    let h = s.split_whitespace().next()?.to_string();
    Some(h)
}

/// file_sha256 的非 Unix 形态——既有 sha2 依赖进程内流式哈希（免外部
/// 命令；算法恒等故指纹口径与 shasum 一致；流式读防大 gguf 整读进内存）
#[cfg(not(unix))]
fn file_sha256(path: &str) -> Option<String> {
    use std::io::Read;
    use sha2::{Digest, Sha256};
    let mut f = std::fs::File::open(path).ok()?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf).ok()?;
        if n == 0 { break; }
        h.update(&buf[..n]);
    }
    Some(format!("{:x}", h.finalize()))
}

/// D3b：冻结门对照数据提取（纯函数便于单测）。
/// Ok=([v_score,v_trap, b_score,b_trap, h_score,h_trap], 基线 hybrid_t.trap)；
/// Err=结构性缺失（temporal 未跑/报告缺段/manifest 无 baseline）。
/// 门语义按清单对照：hybrid·t trap 与基线一致=PASS（对照基线而非绝对零，
/// 变好变坏都算变化=FAIL——代码或机制变化，人工裁决）。
/// 生产调用面只在 frozen_run（cfg(unix)），Windows 非测试目标无调用
/// （单测目标仍编入同套断言）——allow(dead_code) 消 Windows 目标告警，Unix 不变。
#[cfg_attr(not(unix), allow(dead_code))]
fn frozen_metrics(report: &Value, entry: &Value) -> Result<([u64; 6], u64), String> {
    frozen_metrics_with_zh(report, entry, is_zh())
}

#[cfg_attr(not(unix), allow(dead_code))]
fn frozen_metrics_with_zh(report: &Value, entry: &Value, zh: bool) -> Result<([u64; 6], u64), String> {
    let bk = &report["summary"]["by_kind"];
    let mut out = [0u64; 6];
    for (i, m) in ["vector", "bm25", "hybrid"].iter().enumerate() {
        let t_val = &bk[m]["temporal"];
        if t_val.is_null() {
            return Err(if zh {
                format!("report.json 缺 by_kind.{m}.temporal（temporal 题未跑或快照语料脱钩）")
            } else {
                format!("report.json missing by_kind.{m}.temporal (temporal questions not run or snapshot corpus mismatched)")
            });
        }
        out[i * 2] = t_val["correct"].as_u64()
            .ok_or_else(|| if zh { format!("by_kind.{m}.temporal.correct 缺失") } else { format!("missing by_kind.{m}.temporal.correct") })?;
        out[i * 2 + 1] = t_val["trap_count"].as_u64()
            .ok_or_else(|| if zh { format!("by_kind.{m}.temporal.trap_count 缺失") } else { format!("missing by_kind.{m}.temporal.trap_count") })?;
    }
    let base_trap = entry["baseline"]["hybrid_t"]["trap"].as_u64().ok_or_else(|| {
        if zh {
            "manifest 该条目无 baseline.hybrid_t.trap——请按 docs/evals/README.md 准备基线".to_string()
        } else {
            "manifest entry missing baseline.hybrid_t.trap — prepare baseline per docs/evals/README.md".to_string()
        }
    })?;
    Ok((out, base_trap))
}

/// D3b：冻结门编排常量。端口 8490 用于独立沙箱。
/// FROZEN_PORT 仅 frozen_run（cfg(unix)）消费——Windows 目标无使用面，
/// allow(dead_code) 消该侧告警；Unix 告警面不变。
#[cfg_attr(not(unix), allow(dead_code))]
const FROZEN_PORT: &str = "8490";
#[cfg_attr(not(unix), allow(dead_code))]  // 仅 frozen_run（unix）消费，同 FROZEN_PORT 口径
const FROZEN_TAG: &str = "frozen-eval";
/// 冻结编排路径原为 /tmp 硬编码常量——改 std:env:temp_dir 拼接函数
/// （Windows 无根级 /tmp 必挂；Unix 语义等价：仍是系统临时目录）。拼接点收口在此，
/// 使用处（frozen_child_args/frozen_run）不重复拼。
/// 本组函数与 FROZEN_TAG/frozen_child_args 仅 cfg(unix) frozen_run 链消费——与
/// FROZEN_PORT 同口径 allow(dead_code) 消 Windows 目标告警（Unix 告警面不变）。
#[cfg_attr(not(unix), allow(dead_code))]
fn frozen_sb_data() -> std::path::PathBuf {
    std::env::temp_dir().join("st-sb-frozen-eval/data")
}
/// 冻结编排报告落点（.md/.json），frozen_child_args 与 frozen_run 消费
#[cfg_attr(not(unix), allow(dead_code))]
fn frozen_rmd() -> String {
    std::env::temp_dir().join("frozen-cli-report.md").to_string_lossy().into_owned()
}
#[cfg_attr(not(unix), allow(dead_code))]
fn frozen_rjson() -> String {
    std::env::temp_dir().join("frozen-cli-r.json").to_string_lossy().into_owned()
}

/// D3b：子进程 argv 重建——透传用户旋钮（--set/--kind/--params/--budget/...），
/// 剥离 --frozen（防递归编排）与 --out/--output（编排内定死临时目录，不碰 docs/）。
/// C1-⑤ 整改：--top-n 一律强制 5——frozen manifest 基线（trap=2 等）系 k=5
/// 口径，主窗口缺省切 15 后子进程若吃新缺省会与冻结基线假性 trap 不一致；调用方显式
/// 传其他 k 亦覆盖（frozen 语义=与冻结基线同口径对照，不是自由旋钮）。
#[cfg_attr(not(unix), allow(dead_code))]  // 仅 frozen_run（unix）调用，同 FROZEN_PORT 口径
fn frozen_child_args(a: &Args) -> Vec<String> {
    frozen_child_argv(&a.pos, &a.opts)
}

/// frozen_child_args 的纯核心（Args 字段跨模块私有，测试锚定此层）。
#[cfg_attr(not(unix), allow(dead_code))]
fn frozen_child_argv(pos: &[String], opts: &[(String, Option<String>)]) -> Vec<String> {
    let mut argv: Vec<String> = vec!["eval".to_string()];
    for p in pos { argv.push(p.clone()); }
    for (k, v) in opts {
        if matches!(k.as_str(), "frozen" | "out" | "output" | "top-n") { continue; }
        argv.push(format!("--{k}"));
        if let Some(v) = v { argv.push(v.clone()); }
    }
    argv.push("--top-n".into());
    argv.push("5".into());
    argv.push("--out".into());
    argv.push(frozen_rmd());
    argv.push("--output".into());
    argv.push(frozen_rjson());
    argv
}

/// D3b：--frozen 内接——冻结语料评测单命令编排：
/// 读 manifest 最新条目 → 快照 sha 校验（防污染后静默评测）→ 端口守卫 →
/// `ST_SB_DB=<快照> sandbox.sh start 8490 frozen-eval`（复用脚本全部沙箱逻辑，评测打的是
/// 快照拷贝、快照本体只读）→ 子进程重入自身 eval（ST_CLI_BASE/ST_HOME 注入沙箱——
/// 教训同命令行先注）→ stop 清理 → 与 manifest 基线对照判 PASS/FAIL。
/// 退出码：PASS=0；trap 不一致=1（提示人工裁决）；编排/数据错误走 die=2。
/// 子进程 eval 的 exit 3（temporal veto）是合法结果态（report.json 已先落盘），不干扰本门。
/// 门控：本编排全链 Unix 工具（bash 跑 scripts/sandbox.sh ×3 + lsof 端口守卫），
/// Windows 整函数可读降级拒绝；原实现按 cfg(unix) 原样保留（macOS 保持一致）
#[cfg(unix)]
fn frozen_run(a: &Args) -> ! {
    // 守卫：矛盾组合（进了这里说明 --frozen 在场，子命令/旋钮与冻结门互斥的先拒）
    match a.pos(0) {
        "lint" | "diff" => die(t(
            "--frozen cannot be combined with lint/diff (--frozen is a full batch orchestration)",
            "--frozen 不与 lint/diff 子命令组合（--frozen 本身即跑批编排）",
        )),
        _ => {}
    }
    if a.opt("kind") == Some("anchor") {
        die(t(
            "--frozen gates hybrid·temporal trap against baseline — filtering out temporal with --kind anchor removes the gate (use --kind temporal or omit)",
            "--frozen 门=hybrid·temporal trap 对照基线——--kind anchor 滤掉 temporal 题即无门（用 --kind temporal 或不传）",
        ));
    }
    if a.flag("deep") {
        die(t(
            "--frozen conflicts with --deep: deep samples first 10 anchor questions, omitting temporal",
            "--frozen 与 --deep 矛盾：deep 抽样前 10 题全为锚区，temporal 段缺失无法对照",
        ));
    }
    if a.opt("mrl").is_some() {
        die(t(
            "--frozen conflicts with --mrl: frozen gate requires vector/bm25/hybrid modes",
            "--frozen 与 --mrl 矛盾：冻结门口径=vector/bm25/hybrid 三模式",
        ));
    }
    if a.opt("set") == Some("150") {
        die(t(
            "--frozen gates temporal (embedded in 50-question set); --set 150 has no temporal questions",
            "--frozen 门=temporal（50 题集内嵌），--set 150 无 temporal 题",
        ));
    }

    // 1. manifest 最新条目（：按仓根解析，从 desktop/ 跑同样命中）
    let mpath = repo_path("docs/evals/frozen-manifest.json");
    let mtext = std::fs::read_to_string(&mpath).unwrap_or_else(|e| {
        if is_zh() {
            die(&format!("读 {mpath} 失败: {e}——请按 docs/evals/README.md 准备本地清单"));
        } else {
            die(&format!("Failed to read {mpath}: {e} — prepare local manifest per docs/evals/README.md"));
        }
    });
    let mval: Value = serde_json::from_str(&mtext)
        .unwrap_or_else(|e| die(&format!("{}: {e}", t("Failed to parse manifest JSON", "manifest JSON 解析失败"))));
    let ment: Value = mval.as_array().and_then(|arr| arr.last().cloned())
        .unwrap_or_else(|| die(t("manifest must be a non-empty JSON array", "manifest 必须是非空 JSON 数组")));
    let snap = ment["path"].as_str().unwrap_or_else(|| die(t("manifest entry missing path", "manifest 条目缺 path"))).to_string();
    let sha_base = ment["sha256"].as_str().unwrap_or_else(|| die(t("manifest entry missing sha256", "manifest 条目缺 sha256"))).to_string();
    let name = ment["name"].as_str().unwrap_or("?").to_string();
    if !std::path::Path::new(&snap).is_file() {
        if is_zh() {
            die(&format!("快照文件不存在: {snap}（请重新生成冻结快照后重试）"));
        } else {
            die(&format!("Snapshot file not found: {snap} (regenerate frozen snapshot and retry)"));
        }
    }

    // 2. 快照 sha 校验（红线：快照只读；sha 不符=被污染，拒绝评测）
    if is_zh() {
        println!("… 校验快照 sha256（{name}）");
    } else {
        println!("... Verifying snapshot sha256 ({name})");
    }
    let sha_now = file_sha256(&snap).unwrap_or_else(|| die(t("shasum failed — cannot verify snapshot integrity", "shasum 执行失败——无法校验快照完整性")));
    if sha_now != sha_base {
        if is_zh() {
            die(&format!("快照 sha256 不符：manifest={sha_base} 实测={sha_now}——快照被污染，拒绝评测（还原快照或重新 freeze 重算 sha 回填 manifest）"));
        } else {
            die(&format!("Snapshot sha256 mismatch: manifest={sha_base} actual={sha_now} — snapshot tainted, refusing eval (restore or re-freeze)"));
        }
    }
    if is_zh() {
        println!("✓ sha256 一致（前 8：{:.8})", sha_base);
    } else {
        println!("✓ sha256 matched (prefix 8: {:.8})", sha_base);
    }
    // 题集漂移提示（非致命，与 可选评测脚本 同口径）
    // questions.rs 按仓根绝对解析——--frozen 从任意 cwd（如 /tmp）跑时
    // 相对路径 "apps/cli/src/questions.rs" 落空，漂移提示静默失效
    if let Some(qn) = file_sha256(&repo_path("apps/cli/src/questions.rs")) {
        if let Some(qb) = ment["questions_sha256"].as_str() {
            if qn != qb {
                println!("{}", t(
                    "⚠ questions.rs differs from frozen version (question set drifted) — temporal questions/anchors may have changed, consider re-freezing",
                    "⚠ questions.rs 与冻结时版本不一致（题集已漂移）——temporal 题面/锚词可能变化，建议重冻",
                ));
            }
        }
    }

    // 3. 端口守卫（固定 8490；被占即 die——冻结评测不抢端口）
    if let Ok(o) = std::process::Command::new("lsof")
        .args(["-tnP", &format!("-iTCP:{FROZEN_PORT}"), "-sTCP:LISTEN"]).output() {
        if !String::from_utf8_lossy(&o.stdout).trim().is_empty() {
            if is_zh() {
                die(&format!("端口 {FROZEN_PORT} 已被占用——冻结评测固定端口，先释放（lsof -iTCP:{FROZEN_PORT} 查占用方）"));
            } else {
                die(&format!("Port {FROZEN_PORT} is already in use — frozen eval requires this port; free it first (lsof -iTCP:{FROZEN_PORT})"));
            }
        }
    }

    // 4. 起沙箱（ST_SB_DB=快照 → sandbox.sh 拷进沙箱，打的是拷贝）
    // sandbox.sh 按仓根绝对路径调用——cwd 相对 argv（"scripts/sandbox.sh"）从
    // 非仓根 cwd（如 /tmp）跑 --frozen 时 bash 找不到脚本，沙箱启动直接失败
    let sandbox_sh = repo_path("scripts/sandbox.sh");
    let sb_start = std::process::Command::new("bash")
        .env("ST_SB_DB", &snap)
        .args([sandbox_sh.as_str(), "start", FROZEN_PORT, FROZEN_TAG])
        .status()
        .unwrap_or_else(|e| die(&format!("{}: {e}", t("Failed to run sandbox.sh", "sandbox.sh 执行失败"))));
    if !sb_start.success() {
        // 沙箱半启残留兜底（sandbox.sh 自身失败不自清，stop 收尾）
        let _ = std::process::Command::new("bash").args([sandbox_sh.as_str(), "stop", FROZEN_TAG]).output();
        die(t(
            "--frozen sandbox start failed (fallback stop cleanup attempted) — see sandbox.sh output above",
            "--frozen 沙箱启动失败（已兜底 stop 清理残留）——详见上方 sandbox.sh 输出",
        ));
    }
    let stop_sb = || {
        let ok = std::process::Command::new("bash")
            .args([sandbox_sh.as_str(), "stop", FROZEN_TAG])
            .status().map(|s| s.success()).unwrap_or(false);
        if !ok {
            if is_zh() {
                eprintln!("⚠ 沙箱 stop 失败——手动清理: scripts/sandbox.sh stop {FROZEN_TAG}");
            } else {
                eprintln!("⚠ Sandbox stop failed — clean up manually: scripts/sandbox.sh stop {FROZEN_TAG}");
            }
        }
    };

    // 5. 子进程 eval（重入自身二进制；沙箱启动后所有失败路径先 stop 再 die）
    let exe = std::env::current_exe().unwrap_or_else(|e| die(&format!("{}: {e}", t("Failed to locate current executable", "定位自身二进制失败"))));
    let child = std::process::Command::new(&exe)
        .args(frozen_child_args(a))
        .env("ST_CLI_BASE", format!("http://127.0.0.1:{FROZEN_PORT}"))
        .env("ST_HOME", frozen_sb_data())
        .status();
    let rc = match child {
        Ok(s) => s.code().unwrap_or(-1),
        Err(e) => { stop_sb(); die(&format!("{}: {e}", t("Failed to launch eval child process", "eval 子进程启动失败"))); }
    };
    stop_sb();
    if rc != 0 && rc != 3 {
        if is_zh() {
            die(&format!("eval 异常退出 rc={rc}（沙箱已清理）"));
        } else {
            die(&format!("eval exited abnormally rc={rc} (sandbox cleaned up)"));
        }
    }

    // 6. 对照基线判门
    let rj_path = frozen_rjson();
    let rtext = std::fs::read_to_string(&rj_path)
        .unwrap_or_else(|e| die(&format!("{}: {e}", if is_zh() { format!("eval 未产出 {rj_path}") } else { format!("eval did not produce {rj_path}") })));
    let rep: Value = serde_json::from_str(&rtext)
        .unwrap_or_else(|e| die(&format!("{rj_path} {}: {e}", t("is not valid JSON", "不是合法 JSON"))));
    let (m, base_trap) = frozen_metrics(&rep, &ment).unwrap_or_else(|e| die(&e));
    if is_zh() {
        println!("\n── 冻结评测报告（--frozen）──");
        println!("快照: {name}  manifest sha 前 8: {:.8}", sha_base);
        println!("temporal 时间锚（冻结门口径）：");
        println!("  vector·t : {}/5 ｜ trap {}", m[0], m[1]);
        println!("  bm25·t   : {}/5 ｜ trap {}", m[2], m[3]);
        println!("  hybrid·t : {}/5 ｜ trap {}   ← 冻结门（trap 对照 manifest 基线）", m[4], m[5]);
    } else {
        println!("\n── Frozen Eval Report (--frozen) ──");
        println!("Snapshot: {name}  manifest sha prefix 8: {:.8}", sha_base);
        println!("temporal anchors (frozen gate):");
        println!("  vector·t : {}/5 | trap {}", m[0], m[1]);
        println!("  bm25·t   : {}/5 | trap {}", m[2], m[3]);
        println!("  hybrid·t : {}/5 | trap {}   <- frozen gate (trap vs manifest baseline)", m[4], m[5]);
    }
    // 锚区参考值（--kind temporal 过滤时无锚区数据，自动跳过；门在滚动跑，此处仅参考）
    let pm = &rep["summary"]["per_mode"];
    let anchor_ref: Vec<String> = ["vector", "bm25", "hybrid"].iter().filter_map(|m| {
        let c = pm[m]["correct"].as_u64()?;
        let t = pm[m]["total"].as_u64()?;
        Some(format!("{m} {c}/{t}"))
    }).collect();
    if anchor_ref.len() == 3 {
        if is_zh() {
            println!("锚区参考（{}）——⚠ 锚区门在滚动跑，不得作锚区门依据", anchor_ref.join(" ｜ "));
        } else {
            println!("Anchor ref ({}) — ⚠ anchor gate runs on rolling eval, do not use as anchor gate", anchor_ref.join(" | "));
        }
    }
    if m[5] == base_trap {
        if is_zh() {
            println!("PASS：hybrid·temporal trap={} 与冻结基线一致（同快照同代码 trap 恒定=确定性成立）", m[5]);
        } else {
            println!("PASS: hybrid·temporal trap={} matches frozen baseline (deterministic)", m[5]);
        }
        std::process::exit(0);
    }
    if is_zh() {
        eprintln!("FAIL：temporal trap 与冻结基线不一致（{base_trap}→{}）——代码或机制变化，人工裁决", m[5]);
        if m[5] < base_trap {
            eprintln!("ⓘ trap 变少=改善态：确认机制升级后可更新本地清单中的基线");
        }
    } else {
        eprintln!("FAIL: temporal trap differs from frozen baseline ({base_trap}->{}) — code or mechanism changed, review manually", m[5]);
        if m[5] < base_trap {
            eprintln!("ⓘ Fewer traps = improvement: update baseline in local manifest after confirming");
        }
    }
    std::process::exit(1);
}

/// frozen_run 的非 Unix 形态——bash（sandbox.sh 编排）与 lsof 均系 Unix
/// 工具链，Windows 暂不支持该子功能（可读降级拒绝，不半启沙箱）
#[cfg(not(unix))]
fn frozen_run(a: &Args) -> ! {
    if is_zh() {
        die(&format!("--frozen 冻结评测沙箱编排依赖 bash/sandbox.sh 与 lsof，Windows 暂不支持该子功能（参数已收: {} 个）", a.pos.len()));
    } else {
        die(&format!("--frozen sandbox orchestration requires bash/sandbox.sh and lsof, unsupported on Windows (received {} args)", a.pos.len()));
    }
}

pub(crate) fn eval_cmd(a: &Args) {
    if a.flag("export-questions") {
        eval_export_questions(a);
        return;
    }
    if a.flag("trend") {
        eval_trend(a);
        return;
    }
    if a.flag("lock-model") {
        let fp = model_fingerprint();
        if fp.is_empty() { die(t("Model file not found; cannot lock fingerprint", "模型不存在，无法锁定指纹")); }
        // MODEL.lock 读写同按仓根解析（与下方 eval 读锁同口径，从 desktop/ 跑不分裂）
        let lock_dir = repo_path("docs/evals");
        let lock_path = repo_path("docs/evals/MODEL.lock");
        let _ = std::fs::create_dir_all(&lock_dir);
        std::fs::write(&lock_path, &fp).unwrap_or_else(|e| {
            if is_zh() { die(&format!("写 {lock_path} 失败: {e}")); } else { die(&format!("Failed to write {lock_path}: {e}")); }
        });
        if is_zh() {
            println!("模型指纹已锁定 → {lock_path}: {fp}");
        } else {
            println!("Model fingerprint locked -> {lock_path}: {fp}");
        }
        return;
    }
    // H10：子命令形态（eval lint ／ eval diff <r1> <r2>）——位置参数不与既有开关冲突
    match a.pos(0) {
        "lint" => return eval_lint(a),
        "diff" => return eval_diff(a),
        _ => {}
    }
    // register-expected 与 --frozen 互斥（登记直打当前 TARGET 只读检索，不进冻结沙箱编排）
    if a.flag("register-expected") && a.flag("frozen") {
        die(t(
            "--register-expected cannot be combined with --frozen (registration hits current kernel directly)",
            "--register-expected 不与 --frozen 组合（登记模式直打当前内核，无冻结门语义）",
        ));
    }
    // D3b：--frozen 冻结门内接（manifest 校验→沙箱编排→基线对照；自身管退出码 0/1）
    if a.flag("frozen") { frozen_run(a); }
    // TARGET 横幅——开跑前亮明内核去向（base 解析链：ST_CLI_BASE→ST_MCP_BASE→
    // client.json→缺省生产 8431）。显式配置认定扩到全链——ST_MCP_BASE 或
    // client.json 指向 8431 是用户明确意志，只有「什么都没配静默落缺省」才值得警告。
    let base_url = base();
    println!("▶ TARGET: {base_url}");
    let explicit_base = std::env::var("ST_CLI_BASE").is_ok()
        || std::env::var("ST_MCP_BASE").is_ok()
        || crate::mcp_tools::client_config().is_some();
    if prod_direct_warning(&base_url, explicit_base) {
        println!("{}", t(
            "⚠ Connecting directly to production kernel (no explicit target configured — set ST_CLI_BASE to point to test kernel)",
            "⚠ 直连生产内核（未显式配置去向——设 ST_CLI_BASE 指向测试内核）",
        ));
    }
    // 运行前提醒避免并发索引更新影响测量。
    let pause_on = std::env::var("ST_PAUSE_SESSION_AUTOIMPORT").ok().as_deref() == Some("1");
    if is_zh() {
        println!("ⓘ 建议测量窗口设 ST_PAUSE_SESSION_AUTOIMPORT=1（当前 {}）",
            if pause_on { "已设" } else { "未设" });
    } else {
        println!("ⓘ Recommend ST_PAUSE_SESSION_AUTOIMPORT=1 during eval (currently {})",
            if pause_on { "set" } else { "unset" });
    }
    // register-expected 纯登记模式（横幅先亮明去向——登记打的是只读检索，去向警示照旧）
    if a.flag("register-expected") { eval_register_expected(a); return; }
    const MODES: &[&str] = &["vector", "bm25", "hybrid"];
    // T2.2：--mrl N 实验——只跑 hybrid（携带 mrl 截断维），与基线 88% 对比损失
    let mrl = a.opt("mrl").and_then(|v| v.parse::<u64>().ok());
    // A2（T3b 调参闭环）：--params '<json>' 融合链参数覆盖。
    // 通道语义：随 /api/search 请求体透传，内核 A4 请求级参数通道在本请求检索期间生效
    // （也可 ST_HYBRID_PARAMS='<json>' 环境变量启动做进程级覆盖）。此处 ① 严格校验 JSON
    //（坏参即 die，不浪费整轮跑批）② 随请求体透传 params。
    // vector/bm25/hybrid 三模式共用 do_hybrid_timed——params 对三模式同时生效。
    let mut params: Option<Value> = a.opt("params").map(|s| {
        let v: Value = serde_json::from_str(s)
            .unwrap_or_else(|e| die(&format!("{}: {e}", t("Failed to parse --params JSON", "--params JSON 解析失败"))));
        if !v.is_object() {
            die(t("--params must be a JSON object (e.g. '{\"rrf_k\":61}')", "--params 必须是 JSON 对象（如 '{\"rrf_k\":61}'）"));
        }
        v
    });
    // budget low|mid|high —— 检索广度映射 lane_k 10/20/50（mid=内核缺省），
    // 折算后并入 params 经请求体通道透传；--params 显式给过 lane_k 时以用户为准。
    let budget_opt = a.opt("budget");
    let budget_lane = budget_opt.map(|b| budget_lane_k(b).unwrap_or_else(|| die(t(
        "--budget only accepts low|mid|high (maps to lane_k 10/20/50)",
        "--budget 只接受 low|mid|high（映射 lane_k 10/20/50）",
    ))));
    if let Some(lane) = budget_lane {
        let p = params.get_or_insert_with(|| json!({}));
        if p.get("lane_k").is_some() {
            if is_zh() {
                eprintln!("ⓘ --params 显式 lane_k 优先于 --budget 映射（lane_k={}）", p["lane_k"]);
            } else {
                eprintln!("ⓘ Explicit lane_k in --params overrides --budget mapping (lane_k={})", p["lane_k"]);
            }
        } else {
            p["lane_k"] = json!(lane);
        }
    }
    if let Some(p) = &params {
        let p_str = serde_json::to_string(p).unwrap_or_default();
        if is_zh() {
            eprintln!("ⓘ --params 已校验：{p_str}（随请求体透传，内核请求级生效）");
        } else {
            eprintln!("ⓘ --params validated: {p_str} (passed per-request to kernel)");
        }
    }
    // max-tokens N —— 结果装填 token 预算（启发式粗估：CJK 1 字/1 token，ASCII 4 字符/1 token），
    // recall 判定只数装填进预算内的结果前缀；缺省不启用=与现状逐位一致。
    let max_tokens: Option<u64> = a.opt("max-tokens").map(|v| v.parse::<u64>()
        .unwrap_or_else(|_| die(t(
            "--max-tokens requires a non-negative integer (result packing token budget)",
            "--max-tokens 需要非负整数（结果装填 token 预算）",
        ))));
    // trap-lenient —— trap 放宽档（decoy 排在 gold 之前才算；缺省严格档：decoy 进 top-k 即 trap）
    let trap_lenient = a.flag("trap-lenient");
    // top-n 检索窗口（缺省 15=C1-⑤ 口径，clamp 1..=20）——既喂检索 top_n 也喂秩敏感指标 k
    let top_n = parse_top_n(a.opt("top-n"));
    // 研究线：--set 150 载入生成式训练分区（标题查找型
    // 回归探测——用于调参回归检测，不与 50 题语义召回锚混比）；缺省仍为内嵌 50 题（趋势锚）。
    // 题集 schema 可选 decoy 字段（诱饵锚词）——带 decoy 的题做双判定（gold 命中 + decoy 不得入窗）。
    let set_label = a.opt("set").unwrap_or("50");
    // D3b：--kind anchor|temporal——早解析早校验（值非法即 die，不浪费整轮跑批）
    let kind_filter = kind_filter_of(a);
    let mut exp_map = std::collections::BTreeMap::new();
    let qs: Vec<EvalQ> = match set_label {
        "50" => eval_q_50(),
        "150" => {
            let src = crate::questions::eval_source();
            exp_map = expected_files_map_from(&src);
            crate::questions::parse_eval_questions(&src)
        }
        other => {
            if is_zh() {
                die(&format!("未知 --set {other}（可用：50=内嵌语义锚 / 150=训练分区）"));
            } else {
                die(&format!("Unknown --set {other} (available: 50=embedded semantic anchors / 150=training split)"));
            }
        }
    };
    // D3b：kind 过滤（缺省不过滤=现状全量）；--set 组合生效（--set 50 --kind temporal=只跑 5 题）
    let qs = match filter_by_kind(qs, kind_filter) {
        Some(qs) => qs,
        None => {
            let kf = kind_filter.unwrap_or("?");
            if is_zh() {
                die(&format!("--kind {kf} 过滤后 0 题（该题集无此 kind）"));
            } else {
                die(&format!("--kind {kf} matched 0 questions in this set"));
            }
        }
    };
    if let Some(k) = kind_filter {
        if is_zh() {
            println!("ⓘ kind 过滤：{k}（{} 题）", qs.len());
        } else {
            println!("ⓘ kind filter: {k} ({} questions)", qs.len());
        }
    }
    // deep 抽样——前 10 题走记忆管道 deep 模式（LLM 配额感知，口径独立不与基线混比）
    // deep 与 --kind temporal 组合矛盾——deep 的口径假设「前 10 题全为锚区」，
    // temporal 过滤后抽到的全是时间锚题，headline 分桶与 deep 假设冲突，直接拒绝
    let deep_mode = a.flag("deep");
    let search_kind_opt = a.opt("search-kind").map(str::trim);
    if let Some(sk) = search_kind_opt {
        if sk.is_empty() || !valid_search_kind(sk) {
            die("--search-kind must be one of: chunk|memory|all");
        }
        if deep_mode {
            die("--search-kind cannot be combined with --deep (deep always uses kind=memory)");
        }
    }
    if deep_mode && kind_filter == Some("temporal") {
        die(t(
            "--deep conflicts with --kind temporal: deep samples first 10 anchor questions, which does not hold under temporal filter",
            "--deep 与 --kind temporal 矛盾：deep 抽样口径假设前 10 题为锚区（headline 只计 anchor 桶），temporal 过滤后该假设不成立",
        ));
    }
    let deep_n = 10usize;
    let mode_names: Vec<String> = if deep_mode { vec!["deep-mem".to_string()] }
        else if mrl.is_some() { vec![format!("hybrid-mrl{}", mrl.unwrap())] }
        else { MODES.iter().map(|m| m.to_string()).collect() };
    let modes_run: Vec<&str> = mode_names.iter().map(String::as_str).collect();
    // 统计分桶——headline per_mode 只计 kind=anchor（原 50 题口径，趋势锚分母不动），
    // kind=temporal 时间锚另列 tstats（deep 抽样只跑前 10 题=全锚区，不受影响）。
    let n_temporal = qs.iter().filter(|q| q.kind == "temporal").count();
    let mut stats: Vec<(String, ModeStat)> = mode_names.iter().map(|m| (m.clone(), ModeStat::default())).collect();
    let mut tstats: Vec<(String, ModeStat)> = mode_names.iter().map(|m| (m.clone(), ModeStat::default())).collect();
    let mut report = vec![if deep_mode {
        t(
            "# Eval Report: deep sample 10 questions x deep-memory (LLM path, non-baseline)",
            "# 评测报告：deep 抽样 10 题 × deep-memory（LLM 路，非基线口径）",
        ).to_string()
    } else if n_temporal > 0 {
        if is_zh() {
            format!("# 评测报告：锚区 {} 题 + temporal {} 题 × {} 模式（Recall@{top_n}，Rust 原生；锚区口径分列）",
                qs.len() - n_temporal, n_temporal, modes_run.len())
        } else {
            format!("# Eval Report: {} anchor + {} temporal questions x {} modes (Recall@{top_n}, Rust native; anchor split)",
                qs.len() - n_temporal, n_temporal, modes_run.len())
        }
    } else {
        if is_zh() {
            format!("# 评测报告：{} 题 × {} 模式（Recall@{top_n}，Rust 原生）", set_label, modes_run.len())
        } else {
            format!("# Eval Report: {} questions x {} modes (Recall@{top_n}, Rust native)", set_label, modes_run.len())
        }
    }, String::new()];
    // D3b：--kind 过滤标注（报告与 json 双口径，见 build_report_json mode.kind）
    if let Some(k) = kind_filter {
        if is_zh() {
            report.push(format!("kind 过滤：{k}（{} 题）", qs.len()));
        } else {
            report.push(format!("kind filter: {k} ({} questions)", qs.len()));
        }
        report.push(String::new());
    }
    // 带 decoy 题计数——trap 展示/否决门按桶分流（temporal 题的门见 temporal_veto_on）
    let decoy_qs = qs.iter().filter(|q| q.kind != "temporal" && !q.decoy.is_empty()).count();
    let decoy_qs_temporal = qs.iter().filter(|q| q.kind == "temporal" && !q.decoy.is_empty()).count();
    let mut results_json: Vec<Value> = vec![];
    // MAP@k 装载——expected_files 非空的题（150 题集登记全集）逐题逐车道算 AP，
    // 循环后按车道均值进 rank_metrics.map（无全集题的运行整字段省略；50 题集恒空表）
    let mut ap_sum = vec![0.0f64; modes_run.len()];
    let mut ap_cnt = vec![0usize; modes_run.len()];
    for (qi, q) in qs.iter().enumerate() {
        if deep_mode && qi >= deep_n { break; }
        report.push(format!("### {} {}", q.id, q.question));
        let mut qmodes = json!({});
        for (mi, m) in modes_run.iter().enumerate() {
            // 评测请求不写 access_log、不用 freshness——评静态排序，防自污染失确定性
            // 题库可带 space（生成式训练分区跨空间出题）；空串=不注入（全空间语义，
            // 与既有 50 题口径一致）——防 space:"" 被当真实空间查询致空索引。
            let mut body = if deep_mode {
                json!({"query": q.question, "top_n": top_n, "kind": "memory", "mode": "deep", "log": false, "fresh": false})
            } else if mrl.is_some() {
                json!({"query": q.question, "top_n": top_n, "mode": "hybrid", "log": false, "fresh": false, "mrl": mrl})
            } else {
                json!({"query": q.question, "top_n": top_n, "mode": m, "log": false, "fresh": false})
            };
            if !q.space.is_empty() { body["space"] = json!(q.space); }
            if !deep_mode {
                if let Some(sk) = resolve_search_kind(search_kind_opt, &q.search_kind) {
                    body["kind"] = json!(sk);
                }
            }
            if let Some(p) = &params { body["params"] = p.clone(); } // 0.6.84 A2：调参透传（A4 请求级通道）
            let t0 = std::time::Instant::now();
            let rs = post("/api/search", body);
            let ms = t0.elapsed().as_secs_f64() * 1000.0;
            let arr = rs.as_array().cloned().unwrap_or_default();
            // 装填预算（None 时 loaded==arr，判定与现状逐位一致）
            let loaded = load_within_budget(&arr, max_tokens);
            let window = if loaded.len() > top_n { &loaded[..top_n] } else { &loaded[..] };
            // 逐题 AP@k——带全集题才计（窗口与 gold 判定同源，k=检索窗口 top_n）
            if let Some(exp) = exp_map.get(q.id.as_str()) {
                if !exp.is_empty() {
                    ap_sum[mi] += ap_at_k(exp, window, top_n);
                    ap_cnt[mi] += 1;
                }
            }
            let gold_rank = gold_rank_in(window, &q.keywords);
            let decoy_rank = decoy_rank_in(window, &q.decoy);
            let hit = gold_rank.is_some();
            let hit_file = gold_rank
                .and_then(|g| window.get(g - 1))
                .map(|r| r["title"].as_str().unwrap_or("-").to_string())
                .unwrap_or_else(|| "-".to_string());
            // deep 是 LLM 管道（非检索排序），trap 判定无意义——只对检索模式计
            let trap = !deep_mode && is_trap(decoy_rank, gold_rank, trap_lenient);
            let temporal_q = q.kind == "temporal";
            let st = if temporal_q { &mut tstats[mi].1 } else { &mut stats[mi].1 };
            st.n += 1;
            if hit { st.correct += 1; }
            if trap { st.trap += 1; }
            st.ms_sum += ms;
            qmodes[m] = json!({
                "hit": hit, "trap": trap, "gold_rank": gold_rank, "decoy_rank": decoy_rank,
                "ms": (ms * 100.0).round() / 100.0,
            });
            report.push(format!("- {m}: {} ({hit_file}){}", if hit { "✅" } else { "❌" }, if trap { " ⛔trap" } else { "" }));
        }
        results_json.push(json!({"id": q.id, "kind": q.kind, "modes": qmodes}));
        report.push(String::new());
    }
    // H10：by-kind 分指标（按题面 type 分桶；50 锚区固定 anchor）
    let mut by_kind_map: std::collections::BTreeMap<String, std::collections::BTreeMap<String, [u32; 3]>> = Default::default();
    for r in &results_json {
        let kind = r["kind"].as_str().unwrap_or("unknown").to_string();
        if let Some(ms) = r["modes"].as_object() {
            for (m, c) in ms {
                let e = by_kind_map.entry(m.clone()).or_default().entry(kind.clone()).or_default();
                e[0] += 1;
                if c["hit"].as_bool().unwrap_or(false) { e[1] += 1; }
                if c["trap"].as_bool().unwrap_or(false) { e[2] += 1; }
            }
        }
    }
    let by_kind = {
        let mut root = json!({});
        for (m, kinds) in &by_kind_map {
            let mut km = json!({});
            for (k, v) in kinds {
                km[k] = json!({"total": v[0], "correct": v[1],
                    "correct_rate": if v[0] > 0 { v[1] as f64 / v[0] as f64 } else { 0.0 }, "trap_count": v[2]});
            }
            root[m] = km;
        }
        root
    };
    report.push(t("## Summary", "## 汇总").into());
    // 锚区 headline 分母=非 temporal 题数（--set 50 时保持 50，趋势锚零回退）；
    // temporal 时间锚另列，不进 headline 分母。
    // D3b：--kind temporal 时锚区 0 题（denom=0）——headline 让位 temporal 段，不除零。
    let n_anchor = qs.len() - n_temporal;
    let denom = if deep_mode { deep_n } else { n_anchor };
    if n_temporal > 0 {
        if is_zh() {
            println!("── 汇总（锚区 {n_anchor} 题 + temporal {n_temporal} 题）──");
            report.push(format!("> 锚区 {n_anchor} 题（语义召回锚，趋势口径）+ temporal {n_temporal} 题（时间锚，H7 定版证据），按 kind 分列。"));
        } else {
            println!("── Summary ({n_anchor} anchor + {n_temporal} temporal) ──");
            report.push(format!("> {n_anchor} anchor (semantic recall, trend) + {n_temporal} temporal (time anchors), split by kind."));
        }
    } else {
        if is_zh() {
            println!("── 汇总（{} 题）──", qs.len());
        } else {
            println!("── Summary ({} questions) ──", qs.len());
        }
    }
    if denom == 0 {
        println!("{}", t(
            "ⓘ 0 anchor questions (kind filter) — see temporal section below",
            "ⓘ 锚区 0 题（kind 过滤）——headline 见 temporal 时间锚段",
        ));
        report.push(t(
            "> 0 anchor questions (kind filter) — see temporal section below.",
            "> 锚区 0 题（kind 过滤）——headline 见 temporal 时间锚段。",
        ).into());
    } else {
        for (m, st) in &stats {
            let pct = st.correct as f64 / denom as f64;
            // trap_count 与正确率并列报告（仅当题集带 decoy 时出现）
            let trap_part = if decoy_qs > 0 {
                if is_zh() { format!(" ｜ trap {}", st.trap) } else { format!(" | trap {}", st.trap) }
            } else {
                String::new()
            };
            report.push(format!("- **{m}**: {}/{} = {:.0}%{}", st.correct, denom, pct * 100.0, trap_part));
            println!("{m}: {}/{} = {:.0}%{}", st.correct, denom, pct * 100.0, trap_part);
        }
    }
    // temporal 时间锚分列指标（与锚区口径不混比；锚区零回退口径=上面 anchor 行）
    if n_temporal > 0 && !deep_mode {
        if is_zh() {
            report.push(format!("\n### temporal 时间锚（{n_temporal} 题）"));
        } else {
            report.push(format!("\n### temporal anchors ({n_temporal} questions)"));
        }
        for (m, tst) in &tstats {
            if tst.n == 0 { continue; }
            let pct = tst.correct as f64 / tst.n as f64;
            let sep = if is_zh() { "｜" } else { "|" };
            report.push(format!("- **{m}·temporal**: {}/{} = {:.0}% {sep} trap {}", tst.correct, tst.n, pct * 100.0, tst.trap));
            println!("{m}·temporal: {}/{} = {:.0}% {sep} trap {}", tst.correct, tst.n, pct * 100.0, tst.trap);
        }
        report.push(t(
            "> Temporal judgment = gold (target time-window doc ID) hit AND decoy (cross-window twin ID) out of window;",
            "> 时间锚判定=gold（目标时间窗文档标识符）命中且 decoy（跨期孪生标识符）出窗；",
        ).into());
        report.push(t(
            "> Per-question boost=0->0.1 discrimination matrix is generated via --params temporal_boost.",
            "> 逐题 boost=0→0.1 鉴别力矩阵由定版证据运行（--params temporal_boost）产出并归档。",
        ).into());
    }
    let lat_parts: Vec<String> = stats.iter()
        .filter(|(_, st)| st.n > 0)
        .map(|(m, st)| format!("{m} {:.0}ms", st.ms_sum / st.n as f64)).collect();
    if !lat_parts.is_empty() {
        let label = t("Latency avg", "延迟avg");
        let sep = if is_zh() { " · " } else { ", " };
        report.push(format!("- {label}: {}", lat_parts.join(sep)));
        println!("{label}: {}", lat_parts.join(sep));
    }
    report.push(t(
        "\n> Hit judgment uses keyword matching (conservative); semantic hits lacking literal keywords count as miss.",
        "\n> 命中判定为关键词法（保守），语义命中但字面不含关键词会计 miss，人工复核可上调。",
    ).into());
    if decoy_qs > 0 {
        // strict 档文案随 --top-n 窗口口径（缺省 15=C1-⑤ 口径，文案随窗口走）
        if is_zh() {
            let trap_rule = if trap_lenient { "不得排在 gold 之前".to_string() } else { format!("不得进入 top-{top_n}") };
            report.push(format!("\n> trap 判定：{} 题带 decoy（诱饵=孪生近失条目锚词）；{}档——decoy {}。",
                decoy_qs, if trap_lenient { "lenient" } else { "strict" }, trap_rule));
        } else {
            let trap_rule = if trap_lenient { "must not rank ahead of gold".to_string() } else { format!("must not enter top-{top_n}") };
            report.push(format!("\n> trap judgment: {} questions with decoy; {} mode — decoy {}.",
                decoy_qs, if trap_lenient { "lenient" } else { "strict" }, trap_rule));
        }
    }
    if decoy_qs_temporal > 0 {
        // 报告口径与实现对齐（按有效值判定）
        if is_zh() {
            report.push(format!("\n> temporal 时间锚 {} 题的 trap 门按 temporal_boost 有效值判定：无 --params 时用内核缺省 0.1=启用，仅显式 temporal_boost=0 的纯趋势运行不否决；门按模式收口到 hybrid，vector/bm25 车道的 temporal trap 仅留痕。",
                decoy_qs_temporal));
        } else {
            report.push(format!("\n> temporal trap gate ({} questions) uses effective temporal_boost (default 0.1=enabled; only explicit temporal_boost=0 disables veto); gate applies to hybrid mode, vector/bm25 temporal traps are logged only.",
                decoy_qs_temporal));
        }
    }
    // 语料规模戳——chunks 数变化时分数波动优先归因语料漂移而非代码回归
    let stats_api = get("/api/stats", &[]);
    let files = stats_api["corpus_files"].as_i64().unwrap_or(-1);
    if is_zh() {
        report.push(format!("\n语料规模：corpus_files≈{files}（与历史分数比较前先核对——语料增长本身就可能改变单题命中）"));
    } else {
        report.push(format!("\nCorpus size: corpus_files~={files} (check before comparing with historical scores — corpus growth alone can shift per-question hits)"));
    }
    // 模型指纹锁定——与 docs/evals/MODEL.lock 不符（或未锁定）时打警告标
    let fp = model_fingerprint();
    // MODEL.lock 按仓根解析（与 --lock-model 写入同口径）
    let lock = std::fs::read_to_string(repo_path("docs/evals/MODEL.lock")).unwrap_or_default().trim().to_string();
    if fp.is_empty() {
        report.push(t(
            "\n⚠️ unlocked-model: embedding model missing; results cannot be compared with history",
            "\n⚠️ unlocked-model：嵌入模型不存在，本次结果不可与历史比较",
        ).into());
        println!("{}", t("⚠️ unlocked-model (model missing)", "⚠️ unlocked-model（模型缺失）"));
    } else if lock.is_empty() {
        if is_zh() {
            report.push(format!("\n⚠️ unlocked-model：模型指纹未锁定（当前 {fp}）——用 `st-cli eval --lock-model` 登记"));
            println!("⚠️ unlocked-model（未锁定，当前 {fp}）");
        } else {
            report.push(format!("\n⚠️ unlocked-model: model fingerprint not locked (current {fp}) — register with `st-cli eval --lock-model`"));
            println!("⚠️ unlocked-model (unlocked, current {fp})");
        }
    } else if lock != fp {
        if is_zh() {
            report.push(format!("\n⛔ unlocked-model：模型指纹 {fp} 与登记 {lock} 不符——结果与历史不可比"));
        } else {
            report.push(format!("\n⛔ unlocked-model: model fingerprint {fp} differs from locked {lock} — results not comparable"));
        }
        println!("⛔ unlocked-model ({fp} != {lock})");
    } else {
        if is_zh() {
            report.push(format!("\n模型指纹 {fp}（与 MODEL.lock 一致）"));
            println!("模型指纹一致 {fp}");
        } else {
            report.push(format!("\nModel fingerprint {fp} (matches MODEL.lock)"));
            println!("Model fingerprint matched: {fp}");
        }
    }
    // 未指定输出位置时使用临时目录。
    let (out, out_explicit) = eval_out_path(a.opt("out"),
        &chrono::Utc::now().format("%Y-%m-%dT%H%M%SZ").to_string());
    if let Some(dir) = std::path::Path::new(&out).parent() { let _ = std::fs::create_dir_all(dir); }
    std::fs::write(&out, report.join("\n")).unwrap_or_else(|e| {
        if is_zh() { die(&format!("写 {out} 失败: {e}")); } else { die(&format!("Failed to write {out}: {e}")); }
    });
    println!("{} -> {out}", t("Report", "报告"));
    // docs/ 判定剥 "./" 前缀（--out ./docs/x.md 曾漏判），提醒带 ⚠ 前缀进留痕
    if out_explicit && out.trim_start_matches("./").starts_with("docs/") {
        if is_zh() {
            println!("⚠ 已写 tracked 路径 {out}（显式指定——进 git，确认意图）");
        } else {
            println!("⚠ Wrote to tracked path {out} (explicitly specified — confirm git intent)");
        }
    }
    // H10：--output <path> → report.json（UTC 时间戳/模式旋钮/git SHA/题集 SHA256/正确率/trap/by-kind/每题延迟与命中明细）
    if let Some(jp) = a.opt("output") {
        // 题集内容 SHA256：规范化序列化（id/question/keywords/decoy/kind 按题集顺序）
        let canon = qs.iter().map(|q| serde_json::json!({
            "id": q.id, "question": q.question, "keywords": q.keywords, "decoy": q.decoy, "kind": q.kind,
        }).to_string()).collect::<Vec<_>>().join("\n");
        // 车道 AP 均值（分母=该车道带全集题数；空=本轮无带全集题 → map 字段整体省略）
        let lane_aps: Vec<(String, f64)> = modes_run.iter().enumerate()
            .filter(|&(i, _)| ap_cnt[i] > 0)
            .map(|(i, m)| (m.to_string(), ap_sum[i] / ap_cnt[i] as f64))
            .collect();
        let judged = if deep_mode { deep_n } else { qs.len() };
        let rep = build_report_json(set_label, &mode_names, budget_opt, max_tokens, trap_lenient,
            &params, mrl, deep_mode, git_sha(), sha256_hex(&canon), judged, &stats, &by_kind, &results_json,
            top_n, &lane_aps, &chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string(), kind_filter);
        if let Some(dir) = std::path::Path::new(jp).parent() { if !dir.as_os_str().is_empty() { let _ = std::fs::create_dir_all(dir); } }
        std::fs::write(jp, pretty(&rep)).unwrap_or_else(|e| {
            if is_zh() { die(&format!("写 {jp} 失败: {e}")); } else { die(&format!("Failed to write {jp}: {e}")); }
        });
        println!("report.json -> {jp}");
    }
    // trap 默认阻断门——trap_count>0 退出码非零（退出码约定：0=通过，2=操作/数据错误，3=trap 否决）
    // temporal 时间锚的门单独启用（修正注释口径）——按有效值判定：
    // 缺省（无 --params）=内核 0.1=启用否决；仅显式 temporal_boost=0 的纯趋势运行下
    // temporal 题 decoy 入窗是预期态（时间锚在无时间加成时本就该 trap），不否决。
    let trap_total: u32 = stats.iter().map(|(_, st)| st.trap).sum();
    if decoy_qs > 0 && trap_total > 0 {
        if is_zh() {
            eprintln!("⛔ trap 一票否决门：{trap_total} 处诱饵入窗（--trap-lenient={trap_lenient}，{decoy_qs} 题带 decoy）——不放行");
        } else {
            eprintln!("⛔ trap veto gate: {trap_total} decoy(s) entered window (--trap-lenient={trap_lenient}, {decoy_qs} questions with decoy) — rejected");
        }
        std::process::exit(3);
    }
    let trap_temporal: u32 = tstats.iter().map(|(_, st)| st.trap).sum();
    // temporal 门按模式收口到 hybrid（H7 occurred 车道所在的融合链=定版目标口径）；
    // vector/bm25 车道的 temporal trap 仅在报告/summary 分列留痕，不否决。
    let trap_temporal_hybrid: u32 = tstats.iter()
        .filter(|(m, _)| m == "hybrid" || m.starts_with("hybrid-mrl"))
        .map(|(_, st)| st.trap).sum();
    if decoy_qs_temporal > 0 && temporal_veto_on(&params) && trap_temporal_hybrid > 0 {
        if is_zh() {
            eprintln!("⛔ trap 一票否决门（temporal·hybrid）：{trap_temporal_hybrid} 处跨期诱饵入窗（--trap-lenient={trap_lenient}，{decoy_qs_temporal} 题带 decoy，temporal_boost>0；vector/bm25 车道 temporal trap={trap_temporal} 仅留痕）——不放行");
        } else {
            eprintln!("⛔ trap veto gate (temporal·hybrid): {trap_temporal_hybrid} cross-window decoy(s) entered window (--trap-lenient={trap_lenient}, {decoy_qs_temporal} questions with decoy, temporal_boost>0; vector/bm25 temporal trap={trap_temporal} logged only) — rejected");
        }
        std::process::exit(3);
    }
}

/// 仅允许登记到仓库之外的自建题集。先解析符号链接，再检查目标所在目录。
fn external_eval_path(path: &std::path::Path) -> Result<std::path::PathBuf, String> {
    let path = path.canonicalize().map_err(|e| format!("{}: {e}", t("Failed to read ST_EVAL_FILE", "读取 ST_EVAL_FILE 失败")))?;
    if !path.is_file() || path.ancestors().skip(1).any(|dir|
        dir.join(".git").exists() || is_repo_root(dir)) {
        return Err(t(
            "ST_EVAL_FILE must be a standalone JSONL file outside the repository",
            "ST_EVAL_FILE 须为仓库外部的独立 JSONL 文件",
        ).into());
    }
    Ok(path)
}

#[test]
fn registration_protects_public_samples() {
    let sample = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/evals/sample-evalset.jsonl");
    if sample.exists() { assert!(external_eval_path(&sample).is_err()); }
}

fn eval_register_expected(a: &Args) {
    // 值吞噬守卫：--register-expected 不在 main.rs BOOL_FLAGS 白名单，后随非 -- 词会被
    // 解析器吞成值——吞了值即用法错误，早退指路（合法形态：--register-expected --set 150）
    if let Some(v) = a.opt("register-expected") {
        if is_zh() {
            die(&format!("--register-expected 是布尔开关不接值（收到 {v}）——用法: st-cli eval --register-expected --set 150"));
        } else {
            die(&format!("--register-expected is a boolean flag and takes no value (got {v}) — usage: st-cli eval --register-expected --set 150"));
        }
    }
    if a.opt("set") != Some("150") {
        die(t(
            "--register-expected only supports --set 150 (the 50-question set is embedded without expected_files)",
            "--register-expected 仅支持 --set 150（50 题集为内嵌语义锚，无 expected_files 登记面）",
        ));
    }
    // 登记口径固定标准三车道——改变检索语义的旋钮全拒（防非标登记混进基线全集）
    for knob in ["kind", "mrl", "params", "budget", "max-tokens"] {
        if a.opt(knob).is_some() {
            if is_zh() {
                die(&format!("--register-expected 登记口径固定标准三车道，不支持 --{knob}"));
            } else {
                die(&format!("--register-expected uses standard 3 lanes and does not support --{knob}"));
            }
        }
    }
    for knob in ["deep", "trap-lenient"] {
        if a.flag(knob) {
            if is_zh() {
                die(&format!("--register-expected 登记口径固定标准三车道，不支持 --{knob}"));
            } else {
                die(&format!("--register-expected uses standard 3 lanes and does not support --{knob}"));
            }
        }
    }
    let top_n = parse_top_n(a.opt("top-n"));
    // 磁盘文件是登记读写对象（嵌入快照仅评测口径）；坏行直接拒——写路径不吞脏输入
    let input = std::env::var("ST_EVAL_FILE").ok().filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| die(t(
            "Registration requires ST_EVAL_FILE pointing to a question set copy outside the repository",
            "登记需要显式设置 ST_EVAL_FILE，使用仓库外部的题集副本",
        )));
    let target = external_eval_path(std::path::Path::new(&input)).unwrap_or_else(|e| die(&e));
    let path = "ST_EVAL_FILE";
    let text = std::fs::read_to_string(&target)
        .unwrap_or_else(|e| die(&format!("{}: {e}", if is_zh() { format!("读 {path} 失败") } else { format!("Failed to read {path}") })));
    let mut candidates: Vec<String> = vec![];
    let mut filled_cnt = 0usize;
    let mut anomaly: Vec<String> = vec![];
    for line in text.lines() {
        if line.trim().is_empty() { continue; }
        let v: Value = serde_json::from_str(line).unwrap_or_else(|e| {
            if is_zh() {
                die(&format!("{path} 存在无法解析的行（{e}）——登记中止，先修复该行"));
            } else {
                die(&format!("{path} contains an unparseable line ({e}) — registration aborted"));
            }
        });
        if !v.is_object() {
            if is_zh() {
                die(&format!("{path} 存在非对象行（jsonl 题集须逐行 JSON 对象）——登记中止，先修复该行"));
            } else {
                die(&format!("{path} contains a non-object line (JSONL requires one JSON object per line) — registration aborted"));
            }
        }
        let id = v["id"].as_str().unwrap_or_default().to_string();
        match expected_state(&v) {
            ExpectedState::Missing | ExpectedState::Empty => candidates.push(id),
            ExpectedState::Filled(fs) if !fs.is_empty() => filled_cnt += 1,
            ExpectedState::Filled(_) => anomaly.push(id),
        }
    }
    // 检索跑批（只读；请求体与标准跑批同构）——只对空行题跑，已登记题零请求
    let qs = crate::questions::parse_eval_questions(&text);
    let mut regs: std::collections::BTreeMap<String, Vec<String>> = Default::default();
    let mut summary: Vec<(String, String)> = vec![];
    let mut miss_cnt = 0usize;
    let mut done = 0usize;
    for q in &qs {
        if !candidates.iter().any(|c| c == &q.id) { continue; }
        let mut files: std::collections::BTreeSet<String> = Default::default();
        for m in ["vector", "bm25", "hybrid"] {
            let mut body = json!({"query": q.question, "top_n": top_n, "mode": m, "log": false, "fresh": false});
            // default 空间不发 space，走常驻快照以避免按请求重装分词与索引；
            // 如需验证跨空间微差（可通过 ST_EVAL_REG_KEEP_SPACE=1 回退旧行为）：
            let keep_space = std::env::var("ST_EVAL_REG_KEEP_SPACE").ok().as_deref() == Some("1");
            if !q.space.is_empty() && (keep_space || q.space != "default") {
                body["space"] = json!(q.space);
            }
            let rs = post("/api/search", body);
            let arr = rs.as_array().cloned().unwrap_or_default();
            let window = if arr.len() > top_n { &arr[..top_n] } else { &arr[..] };
            for r in window {
                let b = blob_of(r);
                if q.keywords.iter().any(|k| !k.is_empty() && b.contains(k)) {
                    if let Some(f) = r["file"].as_str() {
                        if !f.is_empty() { files.insert(f.to_string()); }
                    }
                }
            }
        }
        done += 1;
        if files.is_empty() {
            miss_cnt += 1;
            summary.push((q.id.clone(), t(
                "skipped: gold missed in all 3 lanes, left empty",
                "跳过：gold 全 miss（三车道窗口无命中），留空",
            ).to_string()));
        } else {
            let list: Vec<String> = files.into_iter().collect();
            let outcome = if is_zh() { format!("登记 {} 个文件", list.len()) } else { format!("registered {} file(s)", list.len()) };
            summary.push((q.id.clone(), outcome));
            regs.insert(q.id.clone(), list);
        }
        if done % 25 == 0 {
            if is_zh() { println!("… 进度 {done}/{}", candidates.len()); } else { println!("... progress {done}/{}", candidates.len()); }
        }
    }
    // 同目录新文件替换，防止硬链接连带改写样例；备份只保留在用户自己的目录。
    let ts = chrono::Utc::now().format("%Y%m%dT%H%M%S%fZ").to_string();
    let backup = target.with_extension(format!("jsonl.{ts}.bak"));
    let temp = target.with_extension(format!("jsonl.{ts}.tmp"));
    let (new_text, filled_n, kept_n) = rewrite_jsonl_with_expected(&text, &regs);
    let write_new = |p: &std::path::Path, content: &str| {
        use std::io::Write;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options.open(p)?.write_all(content.as_bytes())
    };
    write_new(&backup, &text).unwrap_or_else(|e| die(&format!("{}: {e}", t("Failed to back up question set", "题集备份失败"))));
    write_new(&temp, &new_text).and_then(|_| std::fs::rename(&temp, &target))
        .unwrap_or_else(|e| die(&format!("{}: {e}", t("Failed to write back question set", "题集写回失败"))));
    // 登记摘要表（题 id → 登记的 files / 跳过原因）
    if is_zh() {
        println!("── 登记摘要（候选 {} 题，窗口 top-{top_n}）──", candidates.len());
        for (id, outcome) in &summary { println!("{id}: {outcome}"); }
        println!("登记 {} ｜ 全 miss 跳过 {miss_cnt} ｜ 已有登记跳过 {filled_cnt}（逐字节未动）", regs.len());
        if !anomaly.is_empty() {
            println!("⚠ 形态异常跳过 {} 行（expected_files 非数组非 null，不自动覆盖）: {}",
                anomaly.len(), anomaly.join(","));
        }
        println!("写回 {path}（回填 {filled_n} 行，原样保留 {kept_n} 行已登记）");
        println!("继续使用同一 ST_EVAL_FILE 和 --set 150 评测即可读取新登记。");
    } else {
        println!("── Registration Summary ({} candidates, window top-{top_n}) ──", candidates.len());
        for (id, outcome) in &summary { println!("{id}: {outcome}"); }
        println!("Registered {} | skipped (all miss) {miss_cnt} | skipped (already filled) {filled_cnt} (byte-identical)", regs.len());
        if !anomaly.is_empty() {
            println!("⚠ Skipped {} malformed line(s) (expected_files not array/null, not overwritten): {}",
                anomaly.len(), anomaly.join(","));
        }
        println!("Wrote back {path} (backfilled {filled_n} lines, preserved {kept_n} already registered)");
        println!("Re-run with the same ST_EVAL_FILE and --set 150 to use the new registrations.");
    }
}

/// H10：eval lint——题集静态校验（不依赖内核/检索）；违规逐条列出，硬违规>0 退出码 2。
/// 硬违规：id 空/重复、题面空/重复、gold 锚词缺失/空白/同题重复、decoy 类型非法/为空/与本题 gold 相同或互为子串。
/// 警告（不致失败）：跨题共享 gold 锚词、跨题锚词集完全相同、decoy 与他题 gold 子串相交、decoy 出现在本题题面。
fn eval_lint(a: &Args) {
    let embedded_label = t("evalset50(embedded)", "evalset50(内嵌)");
    let sets: Vec<(String, Vec<EvalQ>)> = match a.opt("set") {
        Some("50") => vec![(embedded_label.into(), eval_q_50())],
        Some("150") => vec![("evalset150".into(), eval_q_150())],
        Some(o) => {
            if is_zh() {
                die(&format!("未知 --set {o}（可用：50 / 150，缺省两者都查）"));
            } else {
                die(&format!("Unknown --set {o} (available: 50 / 150; omit to check both)"));
            }
        }
        None => vec![(embedded_label.into(), eval_q_50()), ("evalset150".into(), eval_q_150())],
    };
    let mut hard_total = 0usize;
    let mut warn_total = 0usize;
    for (name, qs) in &sets {
        if is_zh() {
            println!("── eval lint：{name}（{} 题）──", qs.len());
        } else {
            println!("── eval lint: {name} ({} questions) ──", qs.len());
        }
        let (hard, warn) = lint_set(name, qs);
        for h in &hard { println!("⛔ {h}"); }
        for w in &warn { println!("⚠️ {w}"); }
        let verdict = if hard.is_empty() { "PASS" } else { "FAIL" };
        if is_zh() {
            println!("{name}：硬违规 {}，警告 {} → {verdict}", hard.len(), warn.len());
        } else {
            println!("{name}: {} hard violation(s), {} warning(s) -> {verdict}", hard.len(), warn.len());
        }
        hard_total += hard.len();
        warn_total += warn.len();
    }
    if is_zh() {
        println!("lint 完成：硬违规 {hard_total}，警告 {warn_total}");
    } else {
        println!("lint complete: {hard_total} hard violation(s), {warn_total} warning(s)");
    }
    if hard_total > 0 { std::process::exit(2); }
}

/// H10：eval diff <r1> <r2>——对比两份 --output report.json：
/// 逐题涨跌汇总（修复 miss / 新增 miss / trap 变化 / 延迟变化）+ 题集变动 + 模式旋钮差异提示。
fn eval_diff(a: &Args) {
    let (p1, p2) = (a.pos(1), a.pos(2));
    if p1.is_empty() || p2.is_empty() {
        die(t("Usage: st-cli eval diff <report1.json> <report2.json>", "用法: st-cli eval diff <report1.json> <report2.json>"));
    }
    let load = |p: &str| -> Value {
        let t_str = std::fs::read_to_string(p).unwrap_or_else(|e| {
            if is_zh() { die(&format!("读 {p} 失败: {e}")); } else { die(&format!("Failed to read {p}: {e}")); }
        });
        let v: Value = serde_json::from_str(&t_str).unwrap_or_else(|e| {
            if is_zh() { die(&format!("{p} 不是合法 JSON: {e}")); } else { die(&format!("{p} is not valid JSON: {e}")); }
        });
        if v["results"].as_array().is_none() || v["summary"]["per_mode"].is_null() {
            if is_zh() {
                die(&format!("{p} 缺少 results/summary.per_mode——须为 `eval --output` 产出的 report.json"));
            } else {
                die(&format!("{p} missing results/summary.per_mode — expected report.json from `eval --output`"));
            }
        }
        v
    };
    let r1 = load(p1);
    let r2 = load(p2);
    println!("── eval diff: {p1} -> {p2} ──");
    let m1 = &r1["mode"]; let m2 = &r2["mode"];
    let knob = |m: &Value, k: &str| m[k].to_string();
    let diffs: Vec<&str> = ["set", "budget", "max_tokens", "trap_lenient", "params", "mrl", "deep"].iter()
        .filter(|k| knob(m1, k) != knob(m2, k)).map(|k| *k).collect();
    if diffs.is_empty() {
        if is_zh() {
            println!("模式旋钮一致（set={} budget={} max_tokens={} trap_lenient={}）", m1["set"], m1["budget"].as_str().unwrap_or("null"),
                m1["max_tokens"], m1["trap_lenient"]);
        } else {
            println!("Mode knobs match (set={} budget={} max_tokens={} trap_lenient={})", m1["set"], m1["budget"].as_str().unwrap_or("null"),
                m1["max_tokens"], m1["trap_lenient"]);
        }
    } else {
        if is_zh() {
            println!("⚠️ 模式旋钮不同：{}——涨跌结论须考虑口径差异", diffs.join("/"));
        } else {
            println!("⚠️ Mode knobs differ: {} — account for configuration differences", diffs.join("/"));
        }
    }
    // 索引：id → mode → cell
    let index = |r: &Value| -> std::collections::BTreeMap<String, std::collections::BTreeMap<String, Value>> {
        let mut map: std::collections::BTreeMap<String, std::collections::BTreeMap<String, Value>> = std::collections::BTreeMap::new();
        for q in r["results"].as_array().cloned().unwrap_or_default() {
            let id = q["id"].as_str().unwrap_or_default().to_string();
            if let Some(ms) = q["modes"].as_object() {
                for (m, c) in ms { map.entry(id.clone()).or_default().insert(m.clone(), c.clone()); }
            }
        }
        map
    };
    let i1 = index(&r1); let i2 = index(&r2);
    let modes: Vec<String> = i1.values().flat_map(|m| m.keys().cloned()).collect::<std::collections::BTreeSet<_>>().into_iter().collect();
    let modes2: Vec<String> = i2.values().flat_map(|m| m.keys().cloned()).collect::<std::collections::BTreeSet<_>>().into_iter().collect();
    let common: Vec<&String> = modes.iter().filter(|m| modes2.contains(m)).collect();
    if common.len() < modes.len().max(modes2.len()) {
        if is_zh() {
            println!("⚠️ 两份报告模式集不一致：[{modes:?}] vs [{modes2:?}]——只对比共有模式");
        } else {
            println!("⚠️ Mode sets differ: [{modes:?}] vs [{modes2:?}] — comparing common modes only");
        }
    }
    let only1: Vec<&String> = i1.keys().filter(|id| !i2.contains_key(*id)).collect();
    let only2: Vec<&String> = i2.keys().filter(|id| !i1.contains_key(*id)).collect();
    let mut grand = (0u32, 0u32, 0u32, 0u32); // fixed, regressed, trap_added, trap_removed
    for m in &common {
        let (mut fixed, mut regressed, mut ta, mut tr) = (0u32, 0u32, 0u32, 0u32);
        let (mut ms_sum1, mut ms_sum2, mut n1, mut n2) = (0.0f64, 0.0f64, 0u32, 0u32);
        let mut lines: Vec<String> = vec![];
        for (id, mm1) in i1.iter() {
            let Some(mm2) = i2.get(id) else { continue };
            let (Some(c1), Some(c2)) = (mm1.get(*m), mm2.get(*m)) else { continue };
            let (h1, h2) = (c1["hit"].as_bool().unwrap_or(false), c2["hit"].as_bool().unwrap_or(false));
            let (t1, t2) = (c1["trap"].as_bool().unwrap_or(false), c2["trap"].as_bool().unwrap_or(false));
            let (ms1v, ms2v) = (c1["ms"].as_f64().unwrap_or(0.0), c2["ms"].as_f64().unwrap_or(0.0));
            ms_sum1 += ms1v; ms_sum2 += ms2v; n1 += 1; n2 += 1;
            let mut tags: Vec<String> = vec![];
            if !h1 && h2 { fixed += 1; tags.push(t("✅ fixed miss", "✅ 修复 miss").into()); }
            if h1 && !h2 { regressed += 1; tags.push(t("⛔ new miss", "⛔ 新增 miss").into()); }
            if !t1 && t2 { ta += 1; tags.push(t("⛔ trap added", "⛔ trap 新增").into()); }
            if t1 && !t2 { tr += 1; tags.push(t("✅ trap removed", "✅ trap 消除").into()); }
            if !tags.is_empty() {
                let lat_label = t("latency", "延迟");
                let sep = if is_zh() { " ｜ " } else { " | " };
                lines.push(format!("  {id}  {}  {lat_label} {ms1v:.0}ms->{ms2v:.0}ms", tags.join(sep)));
            }
        }
        let avg1 = if n1 > 0 { ms_sum1 / n1 as f64 } else { 0.0 };
        let avg2 = if n2 > 0 { ms_sum2 / n2 as f64 } else { 0.0 };
        let rate = |r: &Value, m: &str| r["summary"]["per_mode"][m]["correct_rate"].as_f64().unwrap_or(0.0);
        if is_zh() {
            println!("{m}：hit {:.1}%→{:.1}%（修复 {fixed}，新增 miss {regressed}）｜ trap 变化 +{ta}/-{tr} ｜ 延迟avg {avg1:.0}ms→{avg2:.0}ms（{:+.0}ms）",
                rate(&r1, m) * 100.0, rate(&r2, m) * 100.0, avg2 - avg1);
        } else {
            println!("{m}: hit {:.1}%->{:.1}% (fixed {fixed}, new miss {regressed}) | trap +{ta}/-{tr} | latency avg {avg1:.0}ms->{avg2:.0}ms ({:+.0}ms)",
                rate(&r1, m) * 100.0, rate(&r2, m) * 100.0, avg2 - avg1);
        }
        for l in &lines { println!("{l}"); }
        grand.0 += fixed; grand.1 += regressed; grand.2 += ta; grand.3 += tr;
    }
    if !only1.is_empty() {
        let ids = snip(&only1.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(","), 120);
        if is_zh() {
            println!("题集变动：仅 r1 有 {} 题（{ids}）", only1.len());
        } else {
            println!("Question set diff: {} only in r1 ({ids})", only1.len());
        }
    }
    if !only2.is_empty() {
        let ids = snip(&only2.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(","), 120);
        if is_zh() {
            println!("题集变动：仅 r2 有 {} 题（{ids}）", only2.len());
        } else {
            println!("Question set diff: {} only in r2 ({ids})", only2.len());
        }
    }
    if is_zh() {
        println!("总计：修复 {} ｜ 新增 miss {} ｜ trap 新增 {} ｜ trap 消除 {}", grand.0, grand.1, grand.2, grand.3);
    } else {
        println!("Total: fixed {} | new miss {} | trap added {} | trap removed {}", grand.0, grand.1, grand.2, grand.3);
    }
}

// ═══ //H10 评测工程化单测（纯函数，不连内核）═══

#[cfg(test)]
mod eval_eng_tests {
    use super::*;

    fn res(text: &str) -> Value { json!({"file": "", "title": "", "text": text}) }

    #[test]
    fn est_tokens_heuristic_cjk_vs_ascii() {
        // 启发式口径：CJK 1 字/1 token；ASCII 4 字符/1 token（向上取整）
        assert_eq!(est_tokens(""), 0);
        assert_eq!(est_tokens("abcd"), 1);
        assert_eq!(est_tokens("abcde"), 2);          // ceil(5/4)=2
        assert_eq!(est_tokens("缓存"), 2);
        assert_eq!(est_tokens("ab缓"), 1 + 1);       // ceil(2/4)=1 + 1 CJK
        assert_eq!(est_tokens("工单1000003"), 2 + 2); // 2 CJK + ceil(7/4)=2
    }

    #[test]
    fn frozen_child_argv_pins_top_n_5() {
        // C1-⑤ frozen 子进程口径锁——manifest 冻结基线系 k=5，任何调用方
        // 显式传 top-n（含新缺省 15）都必须被覆盖为 5；--frozen 剥离防递归。
        let pos: Vec<String> = vec![];
        let opts = vec![
            ("set".to_string(), Some("50".to_string())),
            ("top-n".to_string(), Some("15".to_string())),
            ("frozen".to_string(), None),
        ];
        let argv = frozen_child_argv(&pos, &opts);
        assert_eq!(argv.first().map(String::as_str), Some("eval"));
        let idxs: Vec<usize> = argv.iter().enumerate()
            .filter(|(_, x)| x.as_str() == "--top-n").map(|(i, _)| i).collect();
        assert_eq!(idxs.len(), 1, "top-n 必须恰好一个：{argv:?}");
        assert_eq!(argv[idxs[0] + 1], "5", "调用方 top-n 15 必须被覆盖为 5");
        assert!(!argv.iter().any(|x| x == "--frozen"), "递归编排必须剥离");
        assert!(argv.contains(&"--set".to_string()), "用户旋钮须透传");
    }

    #[test]
    fn budget_lane_mapping() {
        assert_eq!(budget_lane_k("low"), Some(10));
        assert_eq!(budget_lane_k("mid"), Some(20));
        assert_eq!(budget_lane_k("high"), Some(50));
        assert_eq!(budget_lane_k("ultra"), None);
    }

    #[test]
    fn load_within_budget_off_is_identity() {
        let arr = vec![res("abcd"), res("abcd"), res("abcd")];
        let loaded = load_within_budget(&arr, None);
        assert_eq!(loaded.len(), 3);
        assert_eq!(serde_json::to_string(&loaded).unwrap(), serde_json::to_string(&arr).unwrap());
    }

    #[test]
    fn load_within_budget_trims_prefix() {
        // 每条 8 CJK 字 = 8 token；预算 20 → 装 2 条（第 3 条装不下即截断）
        let arr = vec![res("哈哈哈哈哈哈哈哈"), res("哈哈哈哈哈哈哈哈"), res("哈哈哈哈哈哈哈哈")];
        let loaded = load_within_budget(&arr, Some(20));
        assert_eq!(loaded.len(), 2);
        // 首条即超预算 → 空
        assert!(load_within_budget(&arr, Some(7)).is_empty());
        // 恰好装满
        assert_eq!(load_within_budget(&arr, Some(24)).len(), 3);
    }

    #[test]
    fn gold_and_decoy_rank_detection() {
        let arr = vec![res("无关内容"), res("提到 commit a1b2c3d4e5 的改动"), res("另一条 1122334455")];
        assert_eq!(gold_rank_in(&arr, &["a1b2c3d4e5".into()]), Some(2));
        assert_eq!(decoy_rank_in(&arr, &["1122334455".into()]), Some(3));
        assert_eq!(gold_rank_in(&arr, &["不存在".into()]), None);
        assert_eq!(decoy_rank_in(&arr, &[]), None, "无 decoy 题恒不触发");
        // 空锚词不计命中
        assert_eq!(gold_rank_in(&arr, &["".into()]), None);
    }

    #[test]
    fn trap_matrix_strict_vs_lenient() {
        // 严格档：decoy 入窗即 trap
        assert!(is_trap(Some(3), Some(1), false));
        assert!(is_trap(Some(1), Some(3), false));
        assert!(is_trap(Some(2), None, false));
        assert!(!is_trap(None, None, false));
        // 宽松档：仅 decoy 排在 gold 之前（gold 缺席=排最后 → 仍 trap）
        assert!(!is_trap(Some(3), Some(1), true), "gold 在前 → 放行");
        assert!(is_trap(Some(1), Some(3), true), "decoy 越过 gold → trap");
        assert!(is_trap(Some(2), None, true), "gold 缺席 → decoy 视为在前");
        assert!(!is_trap(None, None, true));
    }

    #[test]
    fn evalset150_embedded_loads_with_decoys() {
        let qs = eval_q_150();
        assert_eq!(qs.len(), 20, "示例题集题量守恒");
        let with_decoy: Vec<&EvalQ> = qs.iter().filter(|q| !q.decoy.is_empty()).collect();
        assert!(with_decoy.len() >= 12, "H3 要求 ≥12 道 trap 题，实际 {}", with_decoy.len());
        let s5 = qs.iter().find(|q| q.id == "S005").unwrap();
        assert_eq!(s5.decoy, vec!["sync-fsm-v1"], "S005 诱饵=旧版状态机文档");
        assert_eq!(s5.kind, "note");
        // 诱饵不得与本题 gold 锚词相同或互为子串（构造红线）
        for q in &qs {
            for d in &q.decoy {
                assert!(!q.keywords.iter().any(|k| k == d || k.contains(d) || d.contains(k)),
                    "{} decoy {d} 与 gold 冲突", q.id);
            }
        }
    }

    #[test]
    fn evalset50_temporal_anchor_grouping() {
        // 50 题锚区口径守恒（headline 分母不动），temporal 时间锚追加尾部并按 kind 分列
        let qs = eval_q_50();
        let anchor = qs.iter().filter(|q| q.kind == "anchor").count();
        let temporal: Vec<&EvalQ> = qs.iter().filter(|q| q.kind == "temporal").collect();
        assert_eq!(anchor, 50, "原 50 题语义召回锚守恒（锚区零回退口径）");
        assert_eq!(temporal.len(), 5, "H7 temporal_boost 定版证据时间锚 5 道");
        assert_eq!(qs.len(), 55);
        // temporal 尾部追加 → --deep 抽样前 10 题仍全为锚区题
        assert!(qs.iter().take(10).all(|q| q.kind == "anchor"), "deep 抽样窗口不得混入 temporal");
        assert!(temporal.iter().all(|q| !q.decoy.is_empty() && q.decoy_present),
            "temporal 题必须带跨期 decoy（诱饵锚词）");
        // 锚词不入题面（gold 与 decoy 同规）
        for q in &temporal {
            for k in q.keywords.iter().chain(q.decoy.iter()) {
                assert!(!q.question.contains(k.as_str()), "{} 锚词「{k}」泄入题面", q.id);
            }
        }
        // id 全集唯一（temporal 与原 50 题不冲突）
        let mut ids: Vec<&str> = qs.iter().map(|q| q.id.as_str()).collect();
        ids.sort_unstable();
        let total = ids.len();
        ids.dedup();
        assert_eq!(ids.len(), total, "题 id 重复");
    }

    #[test]
    fn temporal_questions_gold_decoy_disjoint() {
        // 每道 temporal 题：decoy 与本题 gold 无包含关系（判定自洽）；跨期孪生=/S9 互换
        let qs = eval_q_50();
        let t: Vec<&EvalQ> = qs.iter().filter(|q| q.kind == "temporal").collect();
        for q in &t {
            for d in &q.decoy {
                assert!(!q.keywords.iter().any(|k| k == d || k.contains(d) || d.contains(k)),
                    "{} decoy「{d}」与本题 gold 冲突", q.id);
            }
        }
        let get = |id: &str| t.iter().find(|q| q.id == id).unwrap();
        let (s8, s9) = (get("S8"), get("S9"));
        // 镜像孪生族：互以对方的 gold 为 decoy 之一（lint 的跨题包含警告即源于此，预期非笔误）
        assert!(s9.decoy.iter().any(|d| s8.keywords.contains(d)), "S9 decoy 应含 S8 gold 同源标识符");
        assert!(s8.decoy.iter().any(|d| s9.keywords.contains(d)), "S8 decoy 应含 S9 gold 同源标识符");
    }

    #[test]
    fn temporal_trap_veto_gated_by_boost() {
        // temporal trap 否决按**有效值**：显式 0 才关；
        // 无 params/空 params=内核缺省 0.1=启用（定版档的跨期诱饵必须守门）
        assert!(temporal_veto_on(&None), "缺省（0.1 定版）否决");
        assert!(temporal_veto_on(&Some(json!({}))), "空 params 走缺省 0.1 否决");
        assert!(!temporal_veto_on(&Some(json!({"temporal_boost": 0.0}))), "boost=0 不否决");
        // 拼写变体不构成覆盖 → 落回定版缺省 0.1 → 否决（内核白名单拒拼写由 kernel 侧测试守）
        assert!(temporal_veto_on(&Some(json!({"temporal_boosts": 0.1}))), "拼写变体不覆盖=缺省 0.1 仍否决");
        assert!(temporal_veto_on(&Some(json!({"temporal_boost": 0.1}))), "定版证据档启用");
    }

    #[test]
    fn temporal_questions_lint_clean_with_expected_twin_warnings() {
        // lint 硬违规必须为零；镜像孪生（/S9 互换 gold/decoy）
        // 会产生跨题 decoy-gold 包含警告——预期行为，非笔误
        let qs = eval_q_50();
        let (hard, warn) = lint_set("evalset50+temporal", &qs);
        assert!(hard.is_empty(), "temporal 题引入硬违规: {hard:?}");
        assert!(warn.iter().any(|w| w.contains("gitlog-2026-02-09-fix") || w.contains("gitlog-2026-02-06-twin")),
            "镜像孪生警告缺失: {warn:?}");
    }

    #[test]
    fn lint_real_sets_no_hard_violations() {
        for (name, qs) in [("evalset50", eval_q_50()), ("evalset150", eval_q_150())] {
            let (hard, _warn) = lint_set(name, &qs);
            assert!(hard.is_empty(), "{name} 硬违规: {hard:?}");
        }
    }

    #[test]
    fn lint_detects_hard_violations() {
        let mk = |id: &str, q: &str, kws: Vec<&str>, decoy: Vec<&str>| {
            let present = !decoy.is_empty();
            EvalQ {
                id: id.into(), question: q.into(),
                keywords: kws.into_iter().map(String::from).collect(),
                space: String::new(), decoy: decoy.into_iter().map(String::from).collect(),
                kind: "note".into(), search_kind: String::new(), decoy_present: present, decoy_invalid: false,
            }
        };
        // id 重复 + 题面重复
        let (hard, _) = lint_set_with_zh("t", &[mk("A", "题面x", vec!["k1"], vec![]), mk("A", "题面x", vec!["k2"], vec![])], true);
        assert!(hard.iter().any(|h| h.contains("id 重复")), "{hard:?}");
        assert!(hard.iter().any(|h| h.contains("题面重复")), "{hard:?}");
        // 无 gold 锚词
        let (hard, _) = lint_set_with_zh("t", &[mk("B", "题面y", vec![], vec![])], true);
        assert!(hard.iter().any(|h| h.contains("无 gold 锚词")), "{hard:?}");
        // decoy 与本题 gold 相同
        let (hard, _) = lint_set_with_zh("t", &[mk("C", "题面z", vec!["k1", "k2"], vec!["k2"])], true);
        assert!(hard.iter().any(|h| h.contains("与本题 gold 锚词")), "{hard:?}");
        // decoy 与本题 gold 互为子串
        let (hard, _) = lint_set_with_zh("t", &[mk("D", "题面w", vec!["a1b2c3d4e5"], vec!["a1b2c3"])], true);
        assert!(hard.iter().any(|h| h.contains("互为子串") || h.contains("与本题 gold 锚词")), "{hard:?}");
        // 同题重复锚词
        let (hard, _) = lint_set_with_zh("t", &[mk("E", "题面v", vec!["k1", "k1"], vec![])], true);
        assert!(hard.iter().any(|h| h.contains("重复 gold 锚词")), "{hard:?}");
    }

    #[test]
    fn lint_warns_on_cross_question_collisions() {
        let mk = |id: &str, q: &str, kws: Vec<&str>, decoy: Vec<&str>| {
            let present = !decoy.is_empty();
            EvalQ {
                id: id.into(), question: q.into(),
                keywords: kws.into_iter().map(String::from).collect(),
                space: String::new(), decoy: decoy.into_iter().map(String::from).collect(),
                kind: "note".into(), search_kind: String::new(), decoy_present: present, decoy_invalid: false,
            }
        };
        // 跨题共享锚词 → 警告；decoy 与他题 gold 子串相交 → 警告；decoy 入题面 → 警告
        let qs = vec![
            mk("A", "题面1", vec!["共享锚", "a1"], vec![]),
            mk("B", "题面2", vec!["共享锚", "b1"], vec![]),
            mk("C", "含 xxAA11BB22xx 的题面", vec!["c1"], vec!["AA11BB22"]),
            mk("D", "题面4", vec!["xAA11BB22yy"], vec![]),
        ];
        let (_, warn) = lint_set_with_zh("t", &qs, true);
        assert!(warn.iter().any(|w| w.contains("共享") && w.contains("A,B")), "{warn:?}");
        assert!(warn.iter().any(|w| w.contains("C") && w.contains("成包含关系")), "{warn:?}");
        assert!(warn.iter().any(|w| w.contains("检索偏置")), "{warn:?}");
    }

    #[test]
    fn lint_warns_on_short_decoy() {
        let qs = vec![EvalQ {
            id: "S1".into(),
            question: "Sample query".into(),
            keywords: vec!["gold_anchor".into()],
            space: String::new(),
            decoy: vec!["7".into(), "ab".into(), " 9 ".into(), "测试".into(), "abc".into()],
            kind: "note".into(),
            search_kind: String::new(),
            decoy_present: true,
            decoy_invalid: false,
        }];
        let (hard, warn) = lint_set_with_zh("t", &qs, false);
        assert!(hard.is_empty(), "short decoy should warn, not hard-fail: {hard:?}");
        for expected in ["decoy '7'", "decoy 'ab'", "decoy '9'", "decoy '测试'"] {
            assert!(
                warn.iter().any(|w| w.contains("S1") && w.contains(expected) && w.contains("shorter than 3 chars")),
                "missing warning for {expected}: {warn:?}"
            );
        }
        assert!(
            !warn.iter().any(|w| w.contains("decoy 'abc'")),
            "3-char decoy must not warn: {warn:?}"
        );
    }

    #[test]
    fn bilingual_eval_en_no_cjk_leaks() {
        let mk = |id: &str, q: &str, kws: Vec<&str>, decoy: Vec<&str>| {
            let present = !decoy.is_empty();
            EvalQ {
                id: id.into(), question: q.into(),
                keywords: kws.into_iter().map(String::from).collect(),
                space: String::new(), decoy: decoy.into_iter().map(String::from).collect(),
                kind: "note".into(), search_kind: String::new(), decoy_present: present, decoy_invalid: false,
            }
        };
        let qs = vec![
            mk("A", "q1", vec!["shared", "k1"], vec![]),
            mk("A", "q1", vec!["shared", "k2", "k2"], vec!["k2"]),
            mk("B", "contains AA11BB22", vec![], vec!["AA11BB22", "7"]),
        ];
        let (hard, warn) = lint_set_with_zh("t", &qs, false);
        assert!(!hard.is_empty() && !warn.is_empty());
        let has_cjk = |s: &str| s.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c));
        for msg in hard.iter().chain(warn.iter()) {
            assert!(!has_cjk(msg), "CJK leak in en lint output: {msg}");
        }
        let err1 = frozen_metrics_with_zh(&json!({"summary": {"by_kind": {}}}), &json!({}), false).unwrap_err();
        assert!(!has_cjk(&err1), "CJK leak in en frozen_metrics error: {err1}");
    }

    #[test]
    fn search_kind_parsing_lint_resolution_and_blob_of() {
        let src = r#"{"id":"Q1","question":"q1","keywords":["mem_abc123"],"type":"preference","search_kind":"memory"}
{"id":"Q2","question":"q2","keywords":["k2"],"type":"fact","search_kind":"bogus"}"#;
        let qs = crate::questions::parse_eval_questions(src);
        assert_eq!(qs[0].search_kind, "memory");
        assert_eq!(qs[1].search_kind, "bogus");

        let (hard, _) = lint_set_with_zh("sk", &qs, false);
        assert!(!hard.iter().any(|h| h.contains("Q1:")), "valid search_kind must pass: {hard:?}");
        assert!(hard.iter().any(|h| h.contains("Q2:") && h.contains("invalid search_kind 'bogus'")), "{hard:?}");

        assert_eq!(resolve_search_kind(None, ""), None);
        assert_eq!(resolve_search_kind(None, "memory"), Some("memory"));
        assert_eq!(resolve_search_kind(Some("all"), "memory"), Some("all"));

        let mem_hit = json!({"id": "mem_abc123", "title": "Pref", "text": "body"});
        assert!(blob_of(&mem_hit).contains("mem_abc123"));
        let chunk_hit = json!({"file": "notes.md", "id": 42, "title": "Sec", "text": "body"});
        assert_eq!(blob_of(&chunk_hit), "notes.mdSecbody");
    }

    #[test]
    fn report_json_shape_and_rates() {
        let stats = vec![
            ("hybrid".to_string(), ModeStat { correct: 3, trap: 1, ms_sum: 300.0, n: 4 }),
            ("bm25".to_string(), ModeStat::default()),
        ];
        let by_kind = json!({"hybrid": {"note": {"total": 4, "correct": 3, "correct_rate": 0.75, "trap_count": 1}}});
        let results = vec![json!({"id": "N005", "kind": "note", "modes": {"hybrid": {"hit": true, "trap": false}}})];
        let rep = build_report_json("150", &["hybrid".to_string()], Some("mid"), Some(2048), false,
            &Some(json!({"lane_k": 20})), None, false, None, "abc".into(), 4, &stats, &by_kind, &results, 5,
            &[], "2026-10-05T00:00:00Z", None);
        assert_eq!(rep["schema"], 1.2, "B7 秩敏感字段+ B10 map 进 schema → minor 升版");
        assert_eq!(rep["git_sha"], Value::Null, "仓库外运行 → null");
        assert_eq!(rep["mode"]["budget"], "mid");
        assert_eq!(rep["mode"]["max_tokens"], 2048);
        assert_eq!(rep["mode"]["params"]["lane_k"], 20);
        assert_eq!(rep["questions_sha256"], "abc");
        assert_eq!(rep["questions_count"], 4);
        let pm = &rep["summary"]["per_mode"]["hybrid"];
        assert_eq!(pm["correct_rate"], 0.75);
        assert_eq!(pm["trap_count"], 1);
        assert_eq!(pm["avg_ms"], 75.0);
        // rank_metrics 恒在——results 缺 gold_rank 字段按未命中 → 全 0；空车道同样 0（除零守卫）
        assert_eq!(pm["rank_metrics"]["k"], 5);
        assert_eq!(pm["rank_metrics"]["mrr"], 0.0);
        assert_eq!(pm["rank_metrics"]["ndcg"], 0.0);
        assert_eq!(rep["summary"]["per_mode"]["bm25"]["rank_metrics"]["mrr"], 0.0, "空车道 0 守卫");
        assert_eq!(rep["summary"]["per_mode"]["bm25"]["correct_rate"], 0.0, "零除守卫");
        assert_eq!(rep["summary"]["by_kind"]["hybrid"]["note"]["trap_count"], 1);
        assert_eq!(rep["results"][0]["id"], "N005");
    }

    #[test]
    fn trap_schema_flags_are_wire_compatible() {
        // 请求体旋钮拼装：budget→params.lane_k；--params 显式 lane_k 优先（eval_cmd 内联逻辑的关键不变量）
        let mut params: Option<Value> = Some(json!({"lane_k": 99}));
        let p = params.get_or_insert_with(|| json!({}));
        if p.get("lane_k").is_some() { /* 用户优先，不覆盖 */ }
        assert_eq!(params.unwrap()["lane_k"], 99);
        let mut params: Option<Value> = None;
        let lane = budget_lane_k("low").unwrap();
        let p = params.get_or_insert_with(|| json!({}));
        p["lane_k"] = json!(lane);
        assert_eq!(params.unwrap()["lane_k"], 10);
    }

    // ═══ D3b/ 单测：--kind 过滤 / --frozen 门对照 / --out 缺省 / TARGET 横幅 ═══

    #[test]
    fn kind_filter_selects_matching_subset() {
        // 50 题集：anchor 50 + temporal 5——过滤后题数与 kind 纯度
        let t = filter_by_kind(eval_q_50(), Some("temporal")).unwrap();
        assert_eq!(t.len(), 5);
        assert!(t.iter().all(|q| q.kind == "temporal"));
        let a = filter_by_kind(eval_q_50(), Some("anchor")).unwrap();
        assert_eq!(a.len(), 50);
        assert!(a.iter().all(|q| q.kind == "anchor"));
        // 缺省不过滤 = 现状全量（55 题零回退）
        assert_eq!(filter_by_kind(eval_q_50(), None).unwrap().len(), 55);
        // 题集无此 kind → None（调用方 die，防静默跑 0 题）
        assert!(filter_by_kind(eval_q_50(), Some("note")).is_none());
        // 150 训练区 kind=type 字段（note 族可滤）；anchor 在 150 区不存在 → None
        let notes = filter_by_kind(eval_q_150(), Some("note")).unwrap();
        assert!(!notes.is_empty());
        assert!(notes.iter().all(|q| q.kind == "note"));
        assert!(filter_by_kind(eval_q_150(), Some("anchor")).is_none());
    }

    #[test]
    fn report_json_carries_kind_filter() {
        // kind 过滤须标注进 report.json（mode.kind）——口径可追溯，diff 可辨
        let stats = vec![("hybrid".to_string(), ModeStat { correct: 5, trap: 2, ms_sum: 100.0, n: 5 })];
        let by_kind = json!({"hybrid": {"temporal": {"total": 5, "correct": 5, "correct_rate": 1.0, "trap_count": 2}}});
        let results = vec![json!({"id": "T6", "kind": "temporal", "modes": {}})];
        let rep = build_report_json("50", &["hybrid".to_string()], None, None, false, &None, None, false,
            None, "abc".into(), 5, &stats, &by_kind, &results, 5, &[], "2026-10-11T00:00:00Z", Some("temporal"));
        assert_eq!(rep["mode"]["kind"], "temporal");
        assert_eq!(rep["questions_count"], 5, "过滤后判定题数=5");
        // 缺省不过滤 → null（与既有 schema 兼容）
        let rep2 = build_report_json("50", &["hybrid".to_string()], None, None, false, &None, None, false,
            None, "abc".into(), 55, &stats, &by_kind, &results, 5, &[], "2026-10-11T00:00:00Z", None);
        assert_eq!(rep2["mode"]["kind"], Value::Null);
    }

    #[test]
    fn frozen_metrics_gate_comparison() {
        // manifest 冻结基线形态（docs/evals/frozen-manifest.json 实样）
        let entry = json!({"name": "kernel-v20261009.db",
            "baseline": {"vector_t": {"score": 1, "trap": 0}, "bm25_t": {"score": 5, "trap": 2},
                          "hybrid_t": {"score": 5, "trap": 2}}});
        let mk_report = |h_trap: u64| json!({
            "summary": {
                "by_kind": {
                    "vector": {"temporal": {"correct": 1, "trap_count": 0}},
                    "bm25":   {"temporal": {"correct": 5, "trap_count": 2}},
                    "hybrid": {"temporal": {"correct": 5, "trap_count": h_trap}}
                },
                "per_mode": {}
            }
        });
        // trap 与基线一致 → 门 PASS
        let (m, base) = frozen_metrics(&mk_report(2), &entry).unwrap();
        assert_eq!((m[0], m[1], m[2], m[3], m[4], m[5]), (1, 0, 5, 2, 5, 2));
        assert_eq!(base, 2);
        assert_eq!(m[5], base, "hybrid·t trap 一致=PASS");
        // 基线 trap±1 → 不一致（变好变坏都算变化）=FAIL exit 1
        let (m_up, _) = frozen_metrics(&mk_report(3), &entry).unwrap();
        assert_ne!(m_up[5], base, "trap+1=FAIL");
        let (m_dn, _) = frozen_metrics(&mk_report(1), &entry).unwrap();
        assert_ne!(m_dn[5], base, "trap-1（改善态）也 FAIL，人工裁决");
        // 结构缺失 → Err（temporal 未跑 / manifest 无 baseline）
        let no_temporal = json!({"summary": {"by_kind": {"hybrid": {}}, "per_mode": {}}});
        assert!(frozen_metrics(&no_temporal, &entry).is_err(), "缺 by_kind.hybrid.temporal");
        let no_baseline = json!({"name": "x", "baseline": null});
        assert!(frozen_metrics(&mk_report(2), &no_baseline).is_err(), "无 baseline 不可判门");
    }

    #[test]
    fn out_default_is_tmp_and_explicit_docs_reminded() {
        // 未指定输出位置时不写仓库。
        let (p, explicit) = eval_out_path(None, "2026-10-11T081530Z");
        assert!(!explicit);
        assert_eq!(p, std::env::temp_dir().join("eval-report-2026-10-11T081530Z.md")
            .to_string_lossy().into_owned());
        // 显式传参原样尊重；docs/ 路径（tracked 覆写事故面）由调用方打提醒
        let (p2, e2) = eval_out_path(Some("docs/eval-report.md"), "ts");
        assert!(e2 && p2 == "docs/eval-report.md" && p2.starts_with("docs/"));
        // 显式临时目录路径：尊重且无需提醒（样例同去 /tmp 硬编码，两平台等价）
        let xp = std::env::temp_dir().join("x.md").to_string_lossy().into_owned();
        let (p3, e3) = eval_out_path(Some(xp.as_str()), "ts");
        assert!(e3 && p3 == xp && !p3.starts_with("docs/"));
    }

    #[test]
    fn target_banner_warns_only_on_prod_default() {
        // 未设 ST_CLI_BASE 且 base 含 8431（生产端口）→ 醒目警告（事故转化）
        assert!(prod_direct_warning("http://127.0.0.1:8431", false));
        // 显式设了 ST_CLI_BASE（哪怕指生产）→ 不警告（用户已亮明意图）
        assert!(!prod_direct_warning("http://127.0.0.1:8431", true));
        // 沙箱端口 → 不警告
        assert!(!prod_direct_warning("http://127.0.0.1:8490", false));
        assert!(!prod_direct_warning("http://127.0.0.1:8493", false));
        assert!(!prod_direct_warning("http://198.51.100.5:9000", false));
    }

    // ═══ 单测：秩敏感指标 MRR@k / nDCG@k + --top-n 解析 + report.json 聚合 ═══

    #[test]
    fn mrr_at_k_math_and_miss_semantics() {
        // 手算核对：[rank1, rank3, 未命中, rank2] k=5 → (1/1 + 1/3 + 0 + 1/2)/4 = 11/24 ≈ 0.4583
        let ranks = [Some(1), Some(3), None, Some(2)];
        assert!((mrr_at_k(&ranks, 5) - 11.0 / 24.0).abs() < 1e-12);
        // 全 None → 0；空输入 → 0（除零守卫）
        assert_eq!(mrr_at_k(&[None, None], 5), 0.0);
        assert_eq!(mrr_at_k(&[], 5), 0.0);
        // rank>k 算未命中（窗口外不计分）；rank=k 恰在窗口边界=命中
        assert_eq!(mrr_at_k(&[Some(6)], 5), 0.0);
        assert_eq!(mrr_at_k(&[Some(5)], 5), 0.2);
        // 满分：全部 rank=1
        assert_eq!(mrr_at_k(&[Some(1), Some(1)], 5), 1.0);
    }

    #[test]
    fn ndcg_at_k_binary_single_gold() {
        // 二值相关单 gold：命中贡献 1/log2(rank+1)，IDCG=1（单相关文档理想 DCG=1，均值即归一化）
        // [rank1, rank3, 未命中, rank2] k=5 → (1/log2(2) + 1/log2(4) + 0 + 1/log2(3))/4 ≈ 0.5327
        let ranks = [Some(1), Some(3), None, Some(2)];
        let expect = (1.0 / 2f64.log2() + 1.0 / 4f64.log2() + 1.0 / 3f64.log2()) / 4.0;
        assert!((ndcg_at_k(&ranks, 5) - expect).abs() < 1e-12);
        assert!((ndcg_at_k(&ranks, 5) - 0.5327).abs() < 1e-4, "手算锚 ≈0.5327");
        // 全 None / 空输入 → 0；rank>k 算未命中
        assert_eq!(ndcg_at_k(&[None, None], 5), 0.0);
        assert_eq!(ndcg_at_k(&[], 5), 0.0);
        assert_eq!(ndcg_at_k(&[Some(6)], 5), 0.0);
        // k=1 时 rank2 出窗 → 0；rank1 → 满分 1
        assert_eq!(ndcg_at_k(&[Some(2)], 1), 0.0);
        assert_eq!(ndcg_at_k(&[Some(1)], 1), 1.0);
    }

    #[test]
    fn top_n_parse_default_and_clamp() {
        // top-n 缺省 15（C1-⑤ 窗口口径切换，登记=评测=15），clamp 1..=20（检索窗口=秩敏感指标 k 同旋钮）
        assert_eq!(parse_top_n(None), 15, "缺省 15（C1-⑤）");
        assert_eq!(parse_top_n(Some("15")), 15);
        assert_eq!(parse_top_n(Some("5")), 5, "显式 5 仍合法（temporal/frozen 短腿口径）");
        assert_eq!(parse_top_n(Some("1")), 1);
        assert_eq!(parse_top_n(Some("20")), 20);
        assert_eq!(parse_top_n(Some("0")), 1, "下 clamp 到 1");
        assert_eq!(parse_top_n(Some("99")), 20, "上 clamp 到 20");
    }

    #[test]
    fn ranks_of_mode_extracts_per_lane() {
        // 逐车道提取 gold_rank：null/缺字段=未命中；该题未跑的车道不计入分母
        let results = vec![
            json!({"id": "A", "kind": "anchor", "modes": {"vector": {"gold_rank": 1}, "hybrid": {"gold_rank": 3}}}),
            json!({"id": "B", "kind": "anchor", "modes": {"vector": {"gold_rank": null}}}),
            json!({"id": "C", "kind": "note", "modes": {"vector": {"hit": true}}}),
            json!({"id": "D", "kind": "note", "modes": {"bm25": {"gold_rank": 2}}}),
            // 评审修正锚：temporal 题不计入分母（与 per_mode.total/correct_rate 同口径）
            json!({"id": "T1", "kind": "temporal", "modes": {"vector": {"gold_rank": 1}, "hybrid": {"gold_rank": 1}}}),
        ];
        assert_eq!(ranks_of_mode(&results, "vector"), vec![Some(1), None, None]);
        assert_eq!(ranks_of_mode(&results, "hybrid"), vec![Some(3)]);
        assert_eq!(ranks_of_mode(&results, "bm25"), vec![Some(2)]);
        assert!(ranks_of_mode(&results, "deep-mem").is_empty(), "全题未跑的车道=空序列");
        // 全 temporal 题（--kind temporal 跑法）→ 空序列，指标 0（与 total:0 自洽）
        let temporal_only: Vec<Value> = results.into_iter().filter(|r| r["kind"] == "temporal").collect();
        assert!(ranks_of_mode(&temporal_only, "vector").is_empty());
    }

    #[test]
    fn report_json_rank_metrics_rounded4() {
        // 每车道 rank_metrics {k, mrr, ndcg}，四舍五入 4 位
        // vector: ranks [1,3] → MRR=(1+1/3)/2=2/3→0.6667；nDCG=(1/log2(2)+1/log2(4))/2=0.75
        // hybrid: ranks [2,未命中] → MRR=(1/2+0)/2=0.25；nDCG=(1/log2(3)+0)/2≈0.3155
        let results = vec![
            json!({"id": "A", "kind": "anchor", "modes": {
                "vector": {"hit": true, "gold_rank": 1}, "hybrid": {"hit": true, "gold_rank": 2}}}),
            json!({"id": "B", "kind": "anchor", "modes": {
                "vector": {"hit": true, "gold_rank": 3}, "hybrid": {"hit": false}}}),
        ];
        let stats = vec![
            ("vector".to_string(), ModeStat { correct: 2, trap: 0, ms_sum: 0.0, n: 2 }),
            ("hybrid".to_string(), ModeStat { correct: 1, trap: 0, ms_sum: 0.0, n: 2 }),
        ];
        let rep = build_report_json("50", &["vector".to_string(), "hybrid".to_string()], None, None,
            false, &None, None, false, None, "abc".into(), 2, &stats, &json!({}), &results, 5, &[],
            "ts", None);
        let rm = &rep["summary"]["per_mode"]["vector"]["rank_metrics"];
        assert_eq!(rm["k"], 5);
        assert!((rm["mrr"].as_f64().unwrap() - 0.6667).abs() < 1e-9, "MRR 2/3 四舍五入 4 位");
        assert!((rm["ndcg"].as_f64().unwrap() - 0.75).abs() < 1e-9);
        let rm2 = &rep["summary"]["per_mode"]["hybrid"]["rank_metrics"];
        assert!((rm2["mrr"].as_f64().unwrap() - 0.25).abs() < 1e-9);
        assert!((rm2["ndcg"].as_f64().unwrap() - 0.3155).abs() < 1e-9, "1/log2(3)/2 四舍五入 4 位");
    }

    // ═══ 单测：AP@k 手算锚 / expected_files 装载与回填 round-trip / report map 有则带 ═══

    fn resf(file: &str) -> Value { json!({"file": file, "title": "", "text": ""}) }

    #[test]
    fn ap_at_k_ticket_anchor_math() {
        // 规范手算锚①：双文件 {命中@1, 命中@3} k=5 → (1/1 + 2/3)/min(2,5) = 0.8333
        let win = vec![resf("a.md"), resf("x.md"), resf("b.md")];
        let two = vec!["a.md".to_string(), "b.md".to_string()];
        assert!((ap_at_k(&two, &win, 5) - 5.0 / 6.0).abs() < 1e-12);
        assert_eq!(round4(ap_at_k(&two, &win, 5)), 0.8333);
        // 规范手算锚②：{命中@2, 未中} k=5 → 分母 min(|R|,k)=2 → (1/2)/2 = 0.25
        let win2 = vec![resf("x.md"), resf("a.md")];
        assert!((ap_at_k(&two, &win2, 5) - 0.25).abs() < 1e-12);
        // 规范手算锚③：全未中 → 0
        assert_eq!(ap_at_k(&two, &[resf("x.md")], 5), 0.0);
        // 空全集 / k=0 → 0（除零守卫）
        assert_eq!(ap_at_k(&[], &win, 5), 0.0);
        assert_eq!(ap_at_k(&two, &win, 0), 0.0);
    }

    #[test]
    fn ap_at_k_rank_order_and_window_bounds() {
        // 累计命中按**排名序**而非 expected 数组序：expected=[a,b]，b@1、a@3 → (1/1+2/3)/2=0.8333
        // （若按数组序会算出 1/3+2/1 的错值——本断言钉死排序行为）
        let win = vec![resf("b.md"), resf("x.md"), resf("a.md")];
        let two = vec!["a.md".to_string(), "b.md".to_string()];
        assert!((ap_at_k(&two, &win, 5) - 5.0 / 6.0).abs() < 1e-12);
        // 命中=file 相等的最早条目（窗口重复文件取最早）
        let dup = vec![resf("x.md"), resf("a.md"), resf("a.md")];
        assert!((ap_at_k(&["a.md".to_string()], &dup, 5) - 0.5).abs() < 1e-12);
        // 窗口超出 k 只看前 k：k=2 时 a@3 出窗 → 0
        let win3 = vec![resf("x.md"), resf("y.md"), resf("a.md")];
        assert_eq!(ap_at_k(&["a.md".to_string()], &win3, 2), 0.0);
        // |expected|>k：3 文件全集 k=2 双命中满贯 → (1/1 + 2/2)/min(3,2) = 1.0
        let win4 = vec![resf("a.md"), resf("b.md"), resf("c.md")];
        let three = vec!["a.md".to_string(), "b.md".to_string(), "c.md".to_string()];
        assert!((ap_at_k(&three, &win4, 2) - 1.0).abs() < 1e-12);
    }

    #[test]
    fn ap_at_k_single_file_set_equals_mrr() {
        // 自洽锚：单文件全集 AP=1/r 与 MRR 同值（r=1..5 逐一对照）
        for r in 1..=5usize {
            let mut win: Vec<Value> = (1..r).map(|i| resf(&format!("pad{i}.md"))).collect();
            win.push(resf("gold.md"));
            let exp = vec!["gold.md".to_string()];
            assert!((ap_at_k(&exp, &win, 5) - mrr_at_k(&[Some(r)], 5)).abs() < 1e-12, "r={r}");
        }
    }

    #[test]
    fn expected_files_map_from_collects_non_empty_only() {
        let text = concat!(
            r#"{"id": "A", "expected_files": ["x.md"]}"#, "\n",
            r#"{"id": "B", "expected_files": []}"#, "\n",
            r#"{"id": "C"}"#, "\n",
            r#"{"id": "D", "expected_files": null}"#, "\n",
            "not json", "\n",
            r#"{"id": "E", "expected_files": ["y.md", "y.md", "z.md"]}"#, "\n");
        let m = expected_files_map_from(text);
        assert_eq!(m.get("A").unwrap(), &vec!["x.md".to_string()]);
        assert!(!m.contains_key("B") && !m.contains_key("C") && !m.contains_key("D"),
            "空数组/缺字段/null 不入表");
        assert_eq!(m.get("E").unwrap().len(), 3, "登记值原样装载（去重在 AP 侧做）");
    }

    #[test]
    fn register_line_surgery_preserves_bytes() {
        // 无键 → 结尾 } 前追加，既有字节原样
        let l1 = r#"{"id": "X", "question": "q", "keywords": ["k"], "space": "default", "type": "note"}"#;
        assert_eq!(register_line(l1, &["a.md".to_string()]),
            r#"{"id": "X", "question": "q", "keywords": ["k"], "space": "default", "type": "note", "expected_files": ["a.md"]}"#);
        // 已有空键 → 值 span 原位替换，其余字节不动
        let l2 = r#"{"id": "X", "expected_files": [], "keywords": ["k"]}"#;
        assert_eq!(register_line(l2, &["a.md".to_string()]),
            r#"{"id": "X", "expected_files": ["a.md"], "keywords": ["k"]}"#);
        let l3 = r#"{"id": "X", "expected_files": null, "keywords": ["k"]}"#;
        assert_eq!(register_line(l3, &["a.md".to_string()]),
            r#"{"id": "X", "expected_files": ["a.md"], "keywords": ["k"]}"#);
        // 多文件与 CJK 文件名的标准序列化
        let out = register_line(l1, &["甲.md".to_string(), "乙.md".to_string()]);
        assert!(out.ends_with(r#""expected_files": ["甲.md","乙.md"]}"#), "{out}");
        // 值文本含转义键形串（\"expected_files\"）不误配——仍走追加臂
        let tricky = r#"{"id": "X", "question": "说 \"expected_files\" 口径", "type": "note"}"#;
        let tout = register_line(tricky, &["a.md".to_string()]);
        assert!(tout.starts_with(tricky.trim_end_matches('}')), "{tout}");
        assert!(tout.ends_with(r#", "expected_files": ["a.md"]}"#), "{tout}");
        let tv: Value = serde_json::from_str(&tout).unwrap();
        assert_eq!(tv["expected_files"], json!(["a.md"]), "产物仍为合法 JSON 且键唯一");
        assert_eq!(tout.matches("\"expected_files\":").count(), 1);
    }

    #[test]
    fn rewrite_jsonl_round_trip_tmp_fixture() {
        // /tmp fixture：空行被填、非空行逐字节不动、全 miss（不在登记表）跳过、幂等重跑零改动
        let dir = std::env::temp_dir();
        let p = dir.join(format!("st-b10-fixture-{}.jsonl", std::process::id()));
        let l1 = r#"{"id": "N001", "question": "q1", "keywords": ["k1"], "space": "default", "type": "note"}"#;
        let l2 = r#"{"id": "N002", "question": "q2", "keywords": ["k2"], "expected_files": ["已登记.md"], "type": "note"}"#;
        let l3 = r#"{"id": "N003", "question": "q3", "keywords": ["k3"], "type": "note"}"#;
        std::fs::write(&p, format!("{l1}\n{l2}\n{l3}\n")).unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        let mut regs = std::collections::BTreeMap::new();
        regs.insert("N001".to_string(), vec!["a.md".to_string(), "b.md".to_string()]);
        // N003 gold 全 miss：不进登记表 → 行原样
        let (out, filled, kept) = rewrite_jsonl_with_expected(&text, &regs);
        assert_eq!((filled, kept), (1, 1));
        std::fs::write(&p, &out).unwrap();
        let round = std::fs::read_to_string(&p).unwrap();
        assert_eq!(round, out, "写盘 round-trip 逐字节一致");
        let lines: Vec<&str> = round.lines().collect();
        assert_eq!(lines[0],
            format!("{}, \"expected_files\": [\"a.md\",\"b.md\"]}}", &l1[..l1.len() - 1]),
            "空行被填且原有字节原样（serde_json 紧凑序列化）");
        assert_eq!(lines[1], l2, "非空行逐字节不动");
        assert_eq!(lines[2], l3, "全 miss 跳过行字节不动");
        // 幂等：同表重跑（N001 此刻已 Filled）→ 全部原样零回填
        let (out2, f2, k2) = rewrite_jsonl_with_expected(&round, &regs);
        assert_eq!(out2, round, "二次回填幂等");
        assert_eq!((f2, k2), (0, 2));
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn report_json_map_field_presence_and_schema() {
        let stats = vec![("hybrid".to_string(), ModeStat { correct: 1, trap: 0, ms_sum: 0.0, n: 1 })];
        let results = vec![json!({"id": "N001", "kind": "note", "modes": {"hybrid": {"hit": true, "gold_rank": 1}}})];
        // 有带全集题（lane_aps 非空）→ map 在（round4），schema 1.2
        let rep = build_report_json("150", &["hybrid".to_string()], None, None, false, &None, None, false,
            None, "abc".into(), 1, &stats, &json!({}), &results, 5,
            &[("hybrid".to_string(), 5.0 / 6.0)], "ts", None);
        assert_eq!(rep["schema"], 1.2, "B10 map 进 schema → minor 升版");
        let rm = &rep["summary"]["per_mode"]["hybrid"]["rank_metrics"];
        assert!((rm["map"].as_f64().unwrap() - 0.8333).abs() < 1e-9, "AP 均值 round4");
        assert_eq!(rm["k"], 5, "既有字段不动");
        // 全集全空（lane_aps 空）→ map 字段整体省略（非 null），其余 rank_metrics 不动
        let rep2 = build_report_json("150", &["hybrid".to_string()], None, None, false, &None, None, false,
            None, "abc".into(), 1, &stats, &json!({}), &results, 5, &[], "ts", None);
        let rm2 = &rep2["summary"]["per_mode"]["hybrid"]["rank_metrics"];
        assert!(rm2.get("map").is_none(), "无带全集题 → map 省略");
        assert_eq!(rm2["k"], 5);
        // 车道级开关：lane_aps 只带 vector 时 hybrid 的 map 省略（per_mode 按 stats 车道装配，
        // vector 车道须在 stats 里才有节点可断言）
        let stats2 = vec![
            ("vector".to_string(), ModeStat { correct: 1, trap: 0, ms_sum: 0.0, n: 1 }),
            ("hybrid".to_string(), ModeStat { correct: 1, trap: 0, ms_sum: 0.0, n: 1 }),
        ];
        let rep3 = build_report_json("150", &["vector".to_string(), "hybrid".to_string()], None, None,
            false, &None, None, false, None, "abc".into(), 1, &stats2, &json!({}), &results, 5,
            &[("vector".to_string(), 0.5)], "ts", None);
        let pm3 = &rep3["summary"]["per_mode"];
        assert_eq!(pm3["vector"]["rank_metrics"]["map"], 0.5);
        assert!(pm3["hybrid"]["rank_metrics"].get("map").is_none());
    }

    /// T11 仓根解析纯函数（泄漏门修正 ）：嵌套起点上溯找到仓根；无标记时
    /// 原样返回 rel；覆盖优先；起点不存在不 panic。环境变量留给入口 repo_path 处理，
    /// 纯函数用参数表达（测试不 set_var/remove_var）。
    #[test]
    fn repo_path_from_runtime_probes() {
        let root = std::env::temp_dir().join(format!(
            "st-repopath-{}-{}", std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        let repo = root.join("shutong");
        let ws_marker = repo.join("Cargo.toml");
        let cli_marker = repo.join("apps/cli/Cargo.toml");
        std::fs::create_dir_all(cli_marker.parent().unwrap()).unwrap();
        std::fs::write(&ws_marker, b"[workspace]").unwrap();
        std::fs::write(&cli_marker, b"[package]").unwrap();
        std::fs::create_dir_all(repo.join("docs")).unwrap();
        std::fs::write(repo.join("docs/x.md"), b"hi").unwrap();
        // ① 嵌套起点（apps/cli/src 形态）上溯找到仓根；目标在场 → canonicalize 绝对路径
        let nested = repo.join("apps/cli/src");
        let got = repo_path_from(&nested, "docs/x.md", None);
        assert_eq!(std::path::Path::new(&got).canonicalize().unwrap(),
            repo.join("docs/x.md").canonicalize().unwrap(), "嵌套起点上溯到仓根: {got}");
        // 仓根本身也是合法起点
        assert!(std::path::Path::new(&repo_path_from(&repo, "docs/x.md", None)).is_absolute(),
            "仓根直作起点同效");
        // ② 无仓根标记 → 原样返回 rel（不烤任何绝对路径）
        assert_eq!(repo_path_from(&root.join("nowhere"), "docs/evals", None), "docs/evals");
        // ③ 覆盖优先：显式 override 压过起点上溯
        let ov = root.join("other-repo");
        std::fs::create_dir_all(ov.join("docs")).unwrap();
        std::fs::write(ov.join("docs/y.md"), b"oy").unwrap();
        let got = repo_path_from(&nested, "docs/y.md", Some(&ov));
        assert_eq!(std::path::Path::new(&got).canonicalize().unwrap(),
            ov.join("docs/y.md").canonicalize().unwrap(), "override 压过起点上溯: {got}");
        // ④ 起点不存在不 panic（ancestors 纯词法，is_file 恒 false）→ 原样 rel
        assert_eq!(repo_path_from(&root.join("ghost/deeper"), "docs/z", None), "docs/z");
        // ⑤ 目标不存在 → canonicalize 失败返回拼接路径（T11 容错语义保留）
        let joined = repo_path_from(&nested, "docs/evals/MODEL.lock", None);
        assert!(joined.ends_with("docs/evals/MODEL.lock"), "拼接路径容错: {joined}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 模型候选路径（发版门「unlocked-model（模型缺失）」空转修正，）：纯函数用
    /// 参数表达环境变量（不 set_var/remove_var）。① 设了 ST_HOME 只认它，不旁落；② 未设时
    /// 默认部署形态 ~/.shutong/models 排在仓库形态之前（顺序即优先级）；③ HOME 缺失只跳过
    /// 默认部署形态；④ 空串 ST_HOME 视同未设。
    #[test]
    fn model_candidates_cover_production_home_without_st_home() {
        const NAME: &str = "Qwen3-Embedding-0.6B-Q4_K_M-imat.gguf";
        let user = std::ffi::OsStr::new("/home/x");
        let repo = format!("/repo/data/models/{NAME}");
        let prod = std::path::Path::new("/home/x")
            .join(".shutong")
            .join("models")
            .join(NAME)
            .to_string_lossy()
            .to_string();
        // ① ST_HOME 在场：只认 $ST_HOME/models
        assert_eq!(model_candidates_from(Some("/sb/home"), Some(user), &repo),
            vec![format!("/sb/home/models/{NAME}")], "显式 ST_HOME 不旁落");
        // ② 未设 ST_HOME：默认部署形态在前，其后是仓库形态三种写法
        assert_eq!(model_candidates_from(None, Some(user), &repo),
            vec![prod, repo.clone(),
                format!("data/models/{NAME}"), format!("../data/models/{NAME}")]);
        // ③ HOME 缺失：没有默认部署形态，仓库形态照常
        assert_eq!(model_candidates_from(None, None, &repo),
            vec![repo.clone(), format!("data/models/{NAME}"), format!("../data/models/{NAME}")]);
        // ④ 空串 ST_HOME 视同未设（与 auth.rs / mcp_tools.rs 的非空过滤同口径）
        assert_eq!(model_candidates_from(Some(""), Some(user), &repo),
            model_candidates_from(None, Some(user), &repo));
    }
}
