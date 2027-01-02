// ═══ 结构重构 通用助手集中（纯结构搬移零行为变化）═══
// 模块：util——跨模块通用小助手，六符号自各模块原样迁入（函数体逐字符未动，可见性维持
// pub(crate)）：row_ok/qr_noise（自 sync， 读侧吞错留痕）、mem_db/mem_db_raw（自 sync，
// memory.db 连接）、now_utc（自 alias）、fnv1a64（自 queue）。引用方直改 use crate:util:…，
// 不留兼容转发；根部经 lib.rs `pub(crate) use util:*;` 供给（llm.rs 维持不重导出现状）。
use crate::Connection;
use crate::conn::data_file;
use crate::log::log_event;

// ════ ：读侧吞错留痕 ════
// 行级错误（如 INTEGER 列按 String 读）曾被 flatten 静默吞——chunks.id 404 假象同类。
pub(crate) fn row_ok<T>(r: Result<T, rusqlite::Error>) -> Option<T> {
    r.inspect_err(|e| log_event("warn", "db-row", &e.to_string())).ok()
}
// query_row 的 NoRows 是合法业务态（「行不存在」检查），只对真错误留痕。
pub(crate) fn qr_noise(e: &rusqlite::Error) {
    if !matches!(e, rusqlite::Error::QueryReturnedNoRows) { log_event("warn", "db-row", &e.to_string()); }
}

pub(crate) fn mem_db_raw() -> rusqlite::Result<Connection> {
    let c = Connection::open(data_file("memory.db"))?;
    c.execute_batch("PRAGMA busy_timeout=5000;")?;
    Ok(c)
}
/// Open `memory.db` strictly read-only without creating a missing database file.
pub(crate) fn mem_db_ro() -> rusqlite::Result<Connection> {
    let c = Connection::open_with_flags(
        data_file("memory.db"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    c.execute_batch("PRAGMA busy_timeout=5000;")?;
    Ok(c)
}
pub(crate) fn mem_db() -> Connection {
    mem_db_raw().expect("memory.db")
}

pub(crate) fn now_utc() -> String { chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S+00:00").to_string() }

/// FNV-1a 64 位（确定性跨运行，供裁决事件确定性 id 用——不得用 DefaultHasher，其跨版本不保证稳定）
pub(crate) fn fnv1a64(payload: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in payload.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

// ═══ I1-probe：关键锁持有者登记═══
// 背景：曾发生一次性内核楔死——一个 worker 卡 std Mutex 等待、一个卡 Metal/IOKit，产物
// 剥符号无法 atos 定位（证据 docs/incidents/）。四把关键锁（AUTH_LOCK/KC_CACHE/
// RESIDENT_FLAT/SHADOW_HNSW）加持有者登记后，复发时诊断从「采样+符号化」降为「查表」。
//
//
// 无锁红线（probe 自身不得成为死锁源）：登记表读写全无锁——per-slot AtomicU64
// （持有线程 id/获取毫秒/上次告警毫秒）+ thread_local 持有栈 + 线程名追加式注册表
// （CAS 占位+OnceLock 只写一次，永不回收=无 ABA）。全程零 Mutex/零全局临界区。
//
// 读写时序（Acquire/Release 配对防读到「新 tid 配旧时刻」）：
// 持锁线程 acquire：先写 start_ms（Relaxed）再写 tid（Release）；
// release：先清 tid（Release）再清 start_ms（Relaxed）；
// 读侧（告警线程/端点）：先读 tid（Acquire），非 0 才读 start_ms——保证读到的
// start_ms 不早于该次获取写入。释放/重取竞态下的短暂混读是良性诊断噪声，不影响
// 「谁持有+大概多久」的查表结论。
// 登记时点=lock 成功返回之后（真持有才登记）：等待中的线程不入表——表义=持有者，
// 纯等待混入会把竞争误报成「楔死」，且真凶（持锁卡死者）本就以增长中的 held_ms 显形。
use std::cell::{Cell, RefCell};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};

/// 登记槽位号（与 PROBE_NAMES 一一对应；告警线程与端点只扫 0..3 在册锁。原 3 号
/// SHADOW_HNSW 槽随 影子实验退役删除）
pub(crate) const PROBE_AUTH_LOCK: usize = 0;
pub(crate) const PROBE_KC_CACHE: usize = 1;
pub(crate) const PROBE_RESIDENT_FLAT: usize = 2;
/// 三把关键锁名（规范清单；原第 4 把 SHADOW_HNSW 已随影子退役删除），端点/告警按此序输出
pub(crate) const PROBE_NAMES: [&str; 3] = ["AUTH_LOCK", "KC_CACHE", "RESIDENT_FLAT"];
/// 表容量：3 把在册锁 + 测试保留位（测试用高位槽，与生产锁互不干扰）。槽位数维持 8
/// 不变：测试已按高位槽 4/5 寻址，缩减容量须连带改测试寻址且无收益（静态表开销可忽略）
pub(crate) const PROBE_TABLE_SLOTS: usize = 8;

pub(crate) struct ProbeSlot {
    tid: AtomicU64,                      // 持有线程的 probe id；0=空闲
    start_ms: AtomicU64,                 // 获取时刻（UNIX_EPOCH 起毫秒）
    pub(crate) last_alert_ms: AtomicU64, // 本锁上次告警时刻（同锁 60s 节流用）
}
static PROBE_TABLE: [ProbeSlot; PROBE_TABLE_SLOTS] =
    [const { ProbeSlot { tid: AtomicU64::new(0), start_ms: AtomicU64::new(0), last_alert_ms: AtomicU64::new(0) } };
     PROBE_TABLE_SLOTS];

// ── 线程名注册表（无锁追加式：CAS 占位 + OnceLock 只写一次，永不回收）──
const PROBE_THREAD_CAP: usize = 512;
struct ProbeThreadName { tid: AtomicU64, name: OnceLock<String> }
static PROBE_THREAD_NAMES: [ProbeThreadName; PROBE_THREAD_CAP] =
    [const { ProbeThreadName { tid: AtomicU64::new(0), name: OnceLock::new() } }; PROBE_THREAD_CAP];
static PROBE_TID_NEXT: AtomicU64 = AtomicU64::new(1);

thread_local! {
    // 本线程 probe id（首用登记线程名后缓存；thread_local 独占无争用）
    static PROBE_MY_TID: Cell<u64> = const { Cell::new(0) };
    // 本线程当前持有栈（锁名+获取时刻 Instant；guard drop 即清——非严格栈序也安全）
    static PROBE_HELD: RefCell<Vec<(usize, &'static str, std::time::Instant)>> = const { RefCell::new(Vec::new()) };
}

/// 本线程 probe id（进程内单调小整数，稳定可读）；首用时把线程名登入追加式注册表
fn probe_tid() -> u64 {
    PROBE_MY_TID.with(|c| {
        let v = c.get();
        if v != 0 { return v }
        let id = PROBE_TID_NEXT.fetch_add(1, Ordering::Relaxed);
        if let Some(n) = std::thread::current().name().map(str::to_string) {
            for slot in PROBE_THREAD_NAMES.iter() {
                if slot.tid.compare_exchange(0, id, Ordering::AcqRel, Ordering::Acquire).is_ok() {
                    let _ = slot.name.set(n);
                    break;
                }
            }
        }
        c.set(id);
        id
    })
}

/// 按 probe id 查线程名（读侧无锁；未登记/注册表满回落 id 显示）
pub(crate) fn probe_thread_name(tid: u64) -> Option<String> {
    PROBE_THREAD_NAMES.iter()
        .find(|s| s.tid.load(Ordering::Acquire) == tid)
        .and_then(|s| s.name.get().cloned())
}

fn probe_now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// 登记持有（仅 probe_lock 在 lock 成功后调用）
fn probe_acquire(idx: usize, name: &'static str) {
    PROBE_HELD.with(|h| h.borrow_mut().push((idx, name, std::time::Instant::now())));
    let s = &PROBE_TABLE[idx];
    s.start_ms.store(probe_now_ms(), Ordering::Relaxed);
    s.tid.store(probe_tid(), Ordering::Release);
}

/// 清除登记（仅 ProbeGuard:drop 调用——先清登记再放锁，登记不越过锁边界）
fn probe_release(idx: usize) {
    PROBE_HELD.with(|h| {
        let mut v = h.borrow_mut();
        if let Some(p) = v.iter().rposition(|(i, _, _)| *i == idx) { v.remove(p); }
    });
    let s = &PROBE_TABLE[idx];
    s.tid.store(0, Ordering::Release);
    s.start_ms.store(0, Ordering::Relaxed);
}

/// 读单槽当前持有者：(probe id, 已持有毫秒)。id=0 即空闲（start 未同步落地按 0ms 计）。
pub(crate) fn probe_read(idx: usize) -> (u64, u64) {
    let s = &PROBE_TABLE[idx];
    let tid = s.tid.load(Ordering::Acquire);
    if tid == 0 { return (0, 0) }
    let start = s.start_ms.load(Ordering::Relaxed);
    (tid, if start == 0 { 0 } else { probe_now_ms().saturating_sub(start) })
}

/// 关键锁 RAII 包装 guard：drop 时先清登记再放内层 MutexGuard。Deref/DerefMut 全转发，
/// 持锁点一行换 probe_lock(cell, 槽位) 即接线，锁语义/顺序/范围零变化（probe 只观察）。
pub(crate) struct ProbeGuard<'a, T: ?Sized> {
    inner: MutexGuard<'a, T>,
    idx: usize,
}
impl<T: ?Sized> std::ops::Deref for ProbeGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T { &self.inner }
}
impl<T: ?Sized> std::ops::DerefMut for ProbeGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T { &mut self.inner }
}
impl<T: ?Sized> Drop for ProbeGuard<'_, T> {
    fn drop(&mut self) { probe_release(self.idx) }
}

/// 锁获取点统一包装（毒锁自愈 into_inner 原口径不变）。lock 成功后才登记——
/// 等待中的线程不入表（表义=持有者，见模块头时序说明）。
pub(crate) fn probe_lock<'a, T: ?Sized>(m: &'a Mutex<T>, idx: usize) -> ProbeGuard<'a, T> {
    let inner = m.lock().unwrap_or_else(|e| e.into_inner());
    probe_acquire(idx, PROBE_NAMES.get(idx).copied().unwrap_or("PROBE-TEST"));
    ProbeGuard { inner, idx }
}

// ── 持锁超时告警 ──
pub(crate) const PROBE_ALERT_THRESHOLD_MS: u64 = 5_000;  // 持有 >5s 告警
pub(crate) const PROBE_ALERT_COOLDOWN_MS: u64 = 60_000;  // 同锁 60s 内不重复

/// 告警判定（纯函数可单测）：持有超阈值 且 距本锁上次告警超冷却窗。
/// last_alert_ms=0（从未告警）恒过冷却门（epoch 毫秒远大于冷却窗）。
pub(crate) fn probe_alert_due(now_ms: u64, held_ms: u64, last_alert_ms: u64,
                              threshold_ms: u64, cooldown_ms: u64) -> bool {
    held_ms > threshold_ms && now_ms.saturating_sub(last_alert_ms) > cooldown_ms
}

/// I1-probe 告警扫描线程（1s 一轮；serve 启动，ST_NO_LOCK_PROBE=1 不启动——ST_NO_*
/// 消融同款纪律）。只读原子登记表+写告警，自身不取任何锁、不碰业务数据。
/// 线程具名 lock-probe（ps -M 可见，消融验证/楔死现场线程清单可对号）。
pub(crate) fn lock_probe_alert_loop() {
    loop {
        std::thread::sleep(std::time::Duration::from_secs(1));
        let now = probe_now_ms();
        for (idx, name) in PROBE_NAMES.iter().enumerate() {
            let (tid, held) = probe_read(idx);
            if tid == 0 { continue }
            let s = &PROBE_TABLE[idx];
            if probe_alert_due(now, held, s.last_alert_ms.load(Ordering::Relaxed),
                    PROBE_ALERT_THRESHOLD_MS, PROBE_ALERT_COOLDOWN_MS) {
                s.last_alert_ms.store(now, Ordering::Relaxed);
                let who = probe_thread_name(tid).unwrap_or_else(|| format!("#{tid}"));
                // 附线程号——多个 tokio-rt-worker 同名撞名，第四案现场无法辨认持锁者
                log_event("warn", "lock-probe", &format!("{name} held {}s+ by {who}#{tid}", held / 1000));
            }
        }
    }
}

/// 告警线程启动口（serve 调用；具名 spawn 失败静默——扫描面缺失只影响告警不影响登记）
pub(crate) fn lock_probe_alert_spawn() {
    let _ = std::thread::Builder::new().name("lock-probe".into())
        .spawn(lock_probe_alert_loop);
}


// ═══ ：同步 HTTP 客户端统一收口（P0 死锁根治第二阶段·全量）═══
/// 全库唯一同步（reqwest:blocking）客户端工厂：按 (timeout, connect_timeout) 键缓存。
/// 背景：blocking Client 内部自建 tokio runtime——在已是 runtime 上下文的线程里 build
/// 会与 tokio 全局机制对撞互等。
/// 三层防线：
/// ① 键缓存 + Box:leak——每键只建一次，进程级常驻复用（连接池随之复用）；
/// ② 首建自防御——Handle:try_current 探测到 tokio 上下文时借临时线程 build
/// （毫秒级一次性），机制上永久杜绝「runtime 内建 runtime」，不依赖调用方线程分析；
/// ③ build 失败回落 Client:new（无超时）——资源耗尽不 panic，调用方按网络错误消化。
pub(crate) fn sync_http_client(timeout_secs: u64, connect_timeout_secs: Option<u64>) -> &'static reqwest::blocking::Client {
    use std::collections::HashMap;
    static CLIENTS: std::sync::OnceLock<std::sync::Mutex<HashMap<(u64, Option<u64>), &'static reqwest::blocking::Client>>> =
        std::sync::OnceLock::new();
    let map = CLIENTS.get_or_init(|| std::sync::Mutex::new(HashMap::new()));
    let key = (timeout_secs, connect_timeout_secs);
    if let Some(c) = map.lock().unwrap_or_else(|e| e.into_inner()).get(&key) { return c; }
    let mut g = map.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(c) = g.get(&key) { return c; } // 并发首建双查
    let built = build_blocking_client(timeout_secs, connect_timeout_secs);
    let leaked: &'static reqwest::blocking::Client = Box::leak(Box::new(built));
    g.insert(key, leaked);
    leaked
}

fn build_blocking_client(timeout_secs: u64, connect_timeout_secs: Option<u64>) -> reqwest::blocking::Client {
    let make = move || {
        let mut b = reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(timeout_secs));
        if let Some(c) = connect_timeout_secs {
            b = b.connect_timeout(std::time::Duration::from_secs(c));
        }
        b.build().unwrap_or_else(|_| reqwest::blocking::Client::new())
    };
    // runtime 上下文自防御：blocking Client 内部建 runtime，绝不能在 tokio 线程上 build
    if tokio::runtime::Handle::try_current().is_ok() {
        match std::thread::spawn(make).join() {
            Ok(c) => c,
            Err(_) => make(), // 临时线程 panic 兜底（本线程 build，极端态降级）
        }
    } else { make() }
}

#[cfg(test)]
mod i1_probe_tests {
    use super::*;

    // 并行测试共享全局槽位表——本组测试串行（测试互斥锁只约束测试自身，生产面无此锁）
    static T_MUTEX: Mutex<()> = Mutex::new(());
    const T0: usize = 4; // 测试保留槽（生产三锁 0..3 之外）

    #[test]
    fn probe_guard_registers_and_clears() {
        let _t = T_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let m: Mutex<i64> = Mutex::new(0);
        assert_eq!(probe_read(T0), (0, 0), "空闲槽读数为 0");
        {
            let mut g = probe_lock(&m, T0);
            *g += 1;
            let (tid, held) = probe_read(T0);
            assert_ne!(tid, 0, "guard 存活期间登记在表");
            assert!(held < 10_000, "刚获取的持有毫秒不应异常大: {held}");
        }
        assert_eq!(probe_read(T0), (0, 0), "guard drop 后登记清除（tid 与时长双清）");
        assert_eq!(*m.lock().unwrap(), 1, "锁语义不变（临界区写入生效）");
    }

    #[test]
    fn probe_nested_and_out_of_order_release() {
        let _t = T_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let a: Mutex<()> = Mutex::new(());
        let b: Mutex<()> = Mutex::new(());
        let ga = probe_lock(&a, 4);
        let gb = probe_lock(&b, 5);
        assert_ne!(probe_read(4).0, 0);
        assert_ne!(probe_read(5).0, 0);
        drop(gb); // 先放内层（非严格栈序）
        assert_eq!(probe_read(5).0, 0, "内层已清");
        assert_ne!(probe_read(4).0, 0, "外层仍持有");
        drop(ga);
        assert_eq!(probe_read(4).0, 0);
        // 释放从未获取的槽=no-op（防御口径，不清别人的登记也不 panic）
        probe_release(5);
        assert_eq!(probe_read(5), (0, 0));
    }

    #[test]
    fn probe_thread_local_stack_empties() {
        let _t = T_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        // std Mutex 不可重入——嵌套持有须两把不同锁（生产曾对应 RESIDENT_FLAT→SHADOW_HNSW
        // 序；SHADOW_HNSW 已随 影子退役删除）
        let m1: Mutex<()> = Mutex::new(());
        let m2: Mutex<()> = Mutex::new(());
        let g1 = probe_lock(&m1, 4);
        let g2 = probe_lock(&m2, 5);
        PROBE_HELD.with(|h| assert_eq!(h.borrow().len(), 2, "嵌套持有入栈两帧"));
        drop(g2);
        drop(g1);
        PROBE_HELD.with(|h| assert!(h.borrow().is_empty(), "guard 全放后持有栈清空"));
    }

    #[test]
    fn probe_tid_stable_and_name_lookup() {
        let a = probe_tid();
        assert_eq!(a, probe_tid(), "同线程 probe id 稳定");
        if let Some(n) = probe_thread_name(a) { assert!(!n.is_empty(), "登记过的名字非空"); }
        assert_eq!(probe_thread_name(u64::MAX / 2), None, "未登记 id 查无名（回落 id 显示）");
    }

    #[test]
    fn probe_atomic_read_across_threads() {
        let _t = T_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let m: Mutex<()> = Mutex::new(());
        let g = probe_lock(&m, T0);
        let (tid, _) = probe_read(T0);
        assert_eq!(tid, probe_tid(), "登记的是真持有线程 id（原子表跨线程可读）");
        drop(g);
        let h = std::thread::spawn(move || probe_read(T0)); // 异步线程读=释放后空闲
        assert_eq!(h.join().unwrap(), (0, 0));
    }

    #[test]
    fn probe_alert_due_pure() {
        assert!(!probe_alert_due(100_000, 4_999, 0, 5_000, 60_000), "低于阈值不告警");
        assert!(!probe_alert_due(100_000, 5_000, 0, 5_000, 60_000), "等于阈值不告警（> 才触发）");
        assert!(probe_alert_due(100_000, 5_001, 0, 5_000, 60_000), "超阈值且从未告警→告警");
        assert!(!probe_alert_due(130_000, 9_000, 100_000, 5_000, 60_000), "冷却窗内（30s）不重复");
        assert!(probe_alert_due(161_000, 9_000, 100_000, 5_000, 60_000), "冷却窗过（61s）再告警");
        assert!(!probe_alert_due(50_000, 9_000, 100_000, 5_000, 60_000), "时钟回退（now<last）不误告");
    }

    // ═══ ：sync_http_client 键缓存与自防御 ═══
    #[test]
    fn sync_http_client_caches_by_key_and_distinct_across_keys() {
        let a = super::sync_http_client(233, None);
        let a2 = super::sync_http_client(233, None);
        assert!(std::ptr::eq(a, a2), "同键必须同实例（缓存命中）");
        let b = super::sync_http_client(234, None);
        assert!(!std::ptr::eq(a, b), "异键不同实例（超时不串台）");
        let c = super::sync_http_client(233, Some(9));
        assert!(!std::ptr::eq(a, c), "connect_timeout 参与键");
    }

    #[tokio::test]
    async fn sync_http_client_builds_safe_inside_runtime_context() {
        // runtime 上下文首建（唯一键防缓存命中）——自防御借临时线程 build，不 panic
        let c = super::sync_http_client(987_654, Some(7));
        let c2 = super::sync_http_client(987_654, Some(7));
        assert!(std::ptr::eq(c, c2), "防御路径建好后照常缓存");
    }
}
