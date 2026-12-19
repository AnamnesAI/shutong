// ═══ ：自 obs.rs 按语义重分区搬移（保持原有行为）═══
// 模块：log
// 职责：运行日志基建——JSONL 写入/轮转/tail/客户端日志限频/http 请求日志 middleware/测试路径覆盖
use crate::Path;
use crate::conn::data_file;

// ═══ LOG-AUDIT L1：运行日志基建 ═══
// 独立 JSONL 文件（$ST_HOME/logs/kernel.log），绝不写 SQLite 主库（避免锁库）。

/// 单文件大小上限 10MB，超限轮转；保留 kernel.log + .1 + .2 共 3 份
pub(crate) const LOG_ROTATE_BYTES: u64 = 10 * 1024 * 1024;

pub(crate) fn log_file_path() -> String {
    data_file("logs/kernel.log")
}

/// 大小轮转：>10MB → .1（.1→.2、.2→删）。调用方须持 log_event 的锁。
pub(crate) fn log_rotate_if_needed(path: &str) {
    let over = std::fs::metadata(path).map(|m| m.len() > LOG_ROTATE_BYTES).unwrap_or(false);
    if !over { return; }
    let _ = std::fs::remove_file(format!("{path}.2"));
    let _ = std::fs::rename(format!("{path}.1"), format!("{path}.2"));
    let _ = std::fs::rename(path, format!("{path}.1"));
}

// G3 测试隔离机制：线程级日志路径覆盖。生产线程 thread_local 恒 None → log_event
// 走原 log_file_path，零行为变化；仅测试线程 set 后，其线程内所有 log_event
// （含被测代码间接触发）固定写指定文件，免受进程级 ST_HOME 漂移劫持写错目录。
thread_local! {
    static LOG_PATH_OVERRIDE: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// 设置/清除当前线程的日志路径覆盖（None 清除）。仅测试线程调用（cfg(test) 门控，
/// 零生产暴露）；重复 set 幂等无害；thread_local 随测试线程结束自动消亡，无需清理。
#[cfg(test)]
pub(crate) fn log_path_override_set(p: Option<String>) {
    LOG_PATH_OVERRIDE.with(|c| *c.borrow_mut() = p);
}

/// 读取当前线程的日志路径覆盖（无覆盖回落 log_file_path）。A 方案双通道隔离下，
/// 测试断言的读写统一取本函数——与该线程 log_event 的落盘路径严格一致。
#[cfg(test)]
pub(crate) fn log_path_override_get() -> String {
    LOG_PATH_OVERRIDE.with(|c| c.borrow().clone()).unwrap_or_else(|| log_file_path())
}

/// logger 单例句柄（ 原为 log_event 函数内 static；F4 起提升到模块级——
/// log_event 与 log_event_critical 两个入口必须共享同一个有界通道与同一条专职落盘
/// 线程，否则第二条通道会派生第二个写盘线程，同文件轮转/追加出现双写者竞态）。
static LOGGER: std::sync::OnceLock<Logger> = std::sync::OnceLock::new();

/// 统一运行日志入口：JSONL 追加一行 `{"ts","level","scope","msg"}`。
/// 将磁盘 IO 移出调用线程，避免日志锁阻塞其他工作线程。
/// ①调用者只做纯 CPU 序列化 + try_send 进有界通道（容量 16384）——零磁盘 IO、
/// 零全局锁等待、通道满即丢弃计数（日志可丢，服务不可僵）；
/// ②专职 logger 线程串行落盘（建目录/轮转/追加），单事件 catch_unwind 包裹绝不殉职；
/// ③PENDING 计数器供测试与关停冲刷对账。
pub(crate) fn log_event(level: &str, scope: &str, msg: &str) {
    let logger = LOGGER.get_or_init(Logger::new);
    let path = LOG_PATH_OVERRIDE.with(|c| c.borrow().clone()).unwrap_or_else(|| log_file_path());
    let line = format!("{}\n", serde_json::json!({
        "ts": chrono::Local::now().to_rfc3339(),
        "level": level, "scope": scope, "msg": msg }));
    logger.submit(path, line);
}

/// 关键完成行直写入口——行形状与 log_event 完全一致
///（同一 JSONL 四键），唯一差异在通道满/logger 不可用时的降级语义：
/// 普通日志（log_event）：通道满即丢并计数——「日志可丢，服务不可僵」的架构底线；
/// 关键完成行（本入口）：影子 rearm 完成/常驻重装完成这类「后台链路终态」行一旦
/// 被有界通道丢弃会影响诊断，因此 try_send 失败时写入 stderr。
/// 取舍说明：不做独立 unbounded 通道——unbounded 在 logger 线程失速时无界堆积内存，
/// 与「日志可丢」底线冲突；stderr 直出仅在「关键行 ∧ 通道满/线程亡」同时成立时发生，
/// 频率极低（正常态关键行与普通行同通道串行落盘，顺序不乱）。
pub(crate) fn log_event_critical(level: &str, scope: &str, msg: &str) {
    let logger = LOGGER.get_or_init(Logger::new);
    let path = LOG_PATH_OVERRIDE.with(|c| c.borrow().clone()).unwrap_or_else(|| log_file_path());
    let line = format!("{}\n", serde_json::json!({
        "ts": chrono::Local::now().to_rfc3339(),
        "level": level, "scope": scope, "msg": msg }));
    logger.submit_critical(path, line);
}

/// 关键完成行直写兜底发生次数（stderr 直出计数；测试断言「兜底函数被调」的锚）。
pub(crate) static CRITICAL_FALLBACK_COUNT: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// 关键行兜底直写（stderr → launchd 捕获）。计数先行（测试可断言「被调」），
/// 输出带 [shutong][critical-log] 前缀便于 grep 定位。
fn critical_stderr_fallback(line: &str) {
    CRITICAL_FALLBACK_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    eprintln!("[shutong][critical-log] {line}");
}

/// 异步落盘器。submit 永不阻塞超过通道锁的纳秒级窗口；
/// 溢出/线程亡故时降级 eprintln（launchd 捕获），并计数可观测。
struct Logger {
    tx: std::sync::mpsc::SyncSender<(String, String)>,
    pending: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    dropped: std::sync::atomic::AtomicU64,
}

impl Logger {
    fn new() -> Logger {
        let (tx, rx) = std::sync::mpsc::sync_channel::<(String, String)>(16_384);
        let pending = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let _ = LOG_PENDING.set(pending.clone());   // flush 句柄注册（幂等无害）
        let p2 = pending.clone();
        std::thread::Builder::new().name("log-writer".into()).spawn(move || {
            loop {
                let Ok((path, line)) = rx.recv() else { return };
                // 单事件隔离：任何 panic（路径/权限/序列化皆不可能但防御）不杀 logger。
                // pending 在写盘完成后才递减——「已接收未落盘」窗口里 flush 不得放行
                let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    write_log_line(&path, &line);
                }));
                p2.fetch_sub(1, std::sync::atomic::Ordering::Release);
                let _ = r;
            }
        }).ok(); // spawn 失败：submit 走 try_send Err 分支降级 eprintln，不 panic
        Logger { tx, pending, dropped: std::sync::atomic::AtomicU64::new(0) }
    }

    fn submit(&self, path: String, line: String) {
        // 计数先于发送（先发后增会让 logger 线程先递减→下溢→flush 假清空，实测闪败）
        self.pending.fetch_add(1, std::sync::atomic::Ordering::Release);
        match self.tx.try_send((path, line)) {
            Ok(()) => {}
            Err(_) => {
                self.pending.fetch_sub(1, std::sync::atomic::Ordering::Release);
                let n = self.dropped.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                if n == 1 || n % 1000 == 0 {
                    eprintln!("[shutong] 日志通道满/logger 不可用，已丢 {n} 条（服务不僵，通道恢复后自动续写）");
                }
            }
        }
    }

    /// 关键完成行提交——与 submit 唯一差异在溢出分支：不丢，走 stderr 直出兜底
    ///（见 log_event_critical 注）。pending 计数口径与 submit 一致：兜底行立即递减，
    /// 不占 flush 窗口（冲刷对账语义不受关键行影响）。
    fn submit_critical(&self, path: String, line: String) {
        self.pending.fetch_add(1, std::sync::atomic::Ordering::Release);
        match self.tx.try_send((path, line)) {
            Ok(()) => {}
            Err(e) => {
                self.pending.fetch_sub(1, std::sync::atomic::Ordering::Release);
                // Full/Disconnected 都携回原行——取回直出，零拷贝丢弃
                let line = match e {
                    std::sync::mpsc::TrySendError::Full((_, l)) => l,
                    std::sync::mpsc::TrySendError::Disconnected((_, l)) => l,
                };
                critical_stderr_fallback(&line);
            }
        }
    }
}

/// 落盘单行（logger 线程串行调用——天然互斥，无需全局锁）。
/// 写失败静默 + eprintln 告警。
fn write_log_line(path: &str, line: &str) {
    let Some(dir) = Path::new(path).parent().map(|d| d.to_path_buf()) else { return; };
    if std::fs::create_dir_all(&dir).is_err() { return; }
    log_rotate_if_needed(path);
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        use std::io::Write;
        let _ = f.write_all(line.as_bytes())
            .inspect_err(|e| eprintln!("[shutong] 日志写盘失败（盘满？）：{e}"))
            .ok();
    }
}

/// 全局 pending 句柄（Logger:new 注册；无日志时为 None=视为已清空）
static LOG_PENDING: std::sync::OnceLock<std::sync::Arc<std::sync::atomic::AtomicUsize>> =
    std::sync::OnceLock::new();

/// 等待通道清空（测试断言读盘前冲刷；超时软返回不 panic）。
// M1告警清理：仅测试 mod 引用（llm.rs t138/related.rs flat_index/
// auth.rs log_audit 三处，全 cfg(test)）——同门控，非 test 构建不编译
#[cfg(test)]
pub(crate) fn log_flush_wait(timeout_ms: u64) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(timeout_ms);
    while std::time::Instant::now() < deadline {
        let Some(p) = LOG_PENDING.get() else { return };
        if p.load(std::sync::atomic::Ordering::Acquire) == 0 { return }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

/// kernel_log 端点核心：读 kernel.log（含 .1 旧代）尾部 ≤tail 条 JSONL，
/// level 精确过滤 + msg/scope 子串过滤（大小写不敏感），最新在前。文件不存在返回空数组。
pub(crate) fn kernel_log_tail(path: &str, level: &str, q: &str, tail: usize) -> Vec<serde_json::Value> {
    let mut lines: Vec<String> = vec![];
    for p in [format!("{path}.1"), path.to_string()] {
        if let Ok(t) = std::fs::read_to_string(&p) {
            lines.extend(t.lines().filter(|l| !l.trim().is_empty()).map(String::from));
        }
    }
    let ql = q.to_lowercase();
    lines.iter().rev()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter(|v| level.is_empty() || v["level"].as_str() == Some(level))
        .filter(|v| ql.is_empty() || {
            let msg = v["msg"].as_str().unwrap_or("").to_lowercase();
            let scope = v["scope"].as_str().unwrap_or("").to_lowercase();
            msg.contains(&ql) || scope.contains(&ql)
        })
        .take(tail)
        .collect()
}

/// L1 client_log 限频：原全局单键让多源互相顶掉——一个高频源
/// 即可封死其余全部上报。改按远端 ip 分桶（键=ConnectInfo addr 的 ip 字符串），
/// 各源独立 2s 窗；桶数超 128 时清扫 10min 未活跃桶防无界增长（纯逻辑见 client_log_rate_allow）
pub(crate) static CLIENT_LOG_LAST: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, u64>>> =
    std::sync::OnceLock::new();

/// client_log 分源限频纯逻辑（可测）：同源距上次受理 <2s 丢弃；新源入桶时若桶数
/// 已超 128，先清扫 10min 未活跃桶。true=受理，false=限流跳过。
pub(crate) fn client_log_rate_allow(map: &mut std::collections::HashMap<String, u64>, key: &str, now_ms: u64) -> bool {
    const WINDOW_MS: u64 = 2000;
    const SWEEP_THRESHOLD: usize = 128;
    const STALE_MS: u64 = 10 * 60 * 1000;
    if map.get(key).map(|t| now_ms.saturating_sub(*t) < WINDOW_MS).unwrap_or(false) {
        return false;
    }
    if !map.contains_key(key) && map.len() >= SWEEP_THRESHOLD {
        map.retain(|_, t| now_ms.saturating_sub(*t) < STALE_MS);
    }
    map.insert(key.to_string(), now_ms);
    true
}

/// L1 请求日志 middleware：仅记三类——写操作(POST/PUT/DELETE)=info、状态≥400=warn、
/// 耗时>1000ms=warn（单请求至多一行，msg="METHOD path status Xms"）。GET 正常返回不记。
pub(crate) async fn http_log_mw(req: axum::extract::Request, next: axum::middleware::Next) -> axum::response::Response {
    let method = req.method().as_str().to_string();
    let path = req.uri().path().to_string();
    let t0 = std::time::Instant::now();
    let resp = next.run(req).await;
    let ms = t0.elapsed().as_millis();
    let status = resp.status().as_u16();
    let level = if status >= 400 || ms > 1000 { "warn" }
        else if matches!(method.as_str(), "POST" | "PUT" | "DELETE") { "info" }
        else { return resp; };
    log_event(level, "http", &format!("{method} {path} {status} {ms}ms"));
    resp
}

// ═══ ：关键完成行直写通道测试 ═══
// 纪律：通道满压力用【局部构造的 Logger】（自建小容量通道），绝不灌满进程级 LOGGER
// 单例的 16384 通道——灌满会连带丢掉并行测试线程的普通日志（log_flush_wait 对账
// 假清空→他测文件断言闪败）；G6 钉家纪律同全库（g6_pin_home）。
#[cfg(test)]
mod f4_critical_log_tests {
    use super::*;
    use std::sync::atomic::Ordering::Relaxed;

    /// 局部 Logger 构造器（满通道/健康通道两测共用；不 spawn 线程、不触碰单例）
    fn local_logger(tx: std::sync::mpsc::SyncSender<(String, String)>) -> Logger {
        Logger {
            tx,
            pending: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            dropped: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// 通道满压力：满容量 1 通道上再 submit_critical 必走 stderr 直出兜底（计数 +1、
    /// 不计 dropped、pending 对账回落）——「完成行不丢」的通道行为断言。
    #[test]
    fn f4_critical_full_channel_falls_back_to_stderr() {
        let (tx, rx) = std::sync::mpsc::sync_channel::<(String, String)>(1);
        tx.send(("seed-path".into(), "seed".into())).unwrap();   // 占满容量 1
        let logger = local_logger(tx);
        let before = CRITICAL_FALLBACK_COUNT.load(Relaxed);
        logger.submit_critical("/tmp/f4-fake.log".into(), "{\"msg\":\"f4-完成行\"}\n".into());
        assert_eq!(CRITICAL_FALLBACK_COUNT.load(Relaxed) - before, 1,
            "通道满时关键行必走直写兜底（被调计数 +1，不丢）");
        assert_eq!(logger.dropped.load(Relaxed), 0,
            "关键行不计入 dropped（与普通日志丢弃口径区分）");
        assert_eq!(logger.pending.load(Relaxed), 0, "兜底行立即递减 pending（flush 不被拖住）");
        drop(rx);   // 排空收端（防断连告警噪声）
    }

    /// 通道健康：submit_critical 正常入通道（不走兜底），消费侧收到原行——正常态与
    /// 普通日志同通道串行（顺序不乱）。
    #[test]
    fn f4_critical_healthy_channel_enqueues_without_fallback() {
        let (tx, rx) = std::sync::mpsc::sync_channel::<(String, String)>(4);
        let logger = local_logger(tx);
        let before = CRITICAL_FALLBACK_COUNT.load(Relaxed);
        logger.submit_critical("p".into(), "LINE-OK".into());
        assert_eq!(logger.pending.load(Relaxed), 1, "在途计数 +1（logger 未消费）");
        assert_eq!(CRITICAL_FALLBACK_COUNT.load(Relaxed), before, "通道健康不得走兜底");
        let (_path, line) = rx.recv().unwrap();
        assert_eq!(line, "LINE-OK", "消费侧须收到原行");
    }

    /// log_event_critical 落盘 happy path：G6 钉家后走线程级 override 文件，行形状与
    /// log_event 一致（ts/level/scope/msg 四键、scope/msg 原样）。
    #[test]
    fn f4_critical_log_event_writes_override_file() {
        let _dir = crate::conn::g6_pin_home("f4_critical_writes");
        log_event_critical("info", "f4-crit", "关键完成行形状锚");
        log_flush_wait(2000);
        let log = std::fs::read_to_string(log_path_override_get()).unwrap_or_default();
        assert!(log.contains("关键完成行形状锚"), "critical 行须落盘: {log}");
        let last = log.lines().rev().find(|l| l.contains("关键完成行形状锚")).unwrap();
        let v: serde_json::Value = serde_json::from_str(last).unwrap();
        for k in ["ts", "level", "scope", "msg"] {
            assert!(v.get(k).is_some(), "缺键 {k}: {v}");
        }
        assert_eq!(v["scope"], serde_json::json!("f4-crit"), "{v}");
        assert_eq!(v["level"], serde_json::json!("info"), "{v}");
    }
}
