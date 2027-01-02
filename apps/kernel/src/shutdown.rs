// ═══ ：内核退出竞态根治——静默化退出 ═══
// 因果链（G5 研究票实锤）：llama.cpp Metal 后端在进程 exit 时由 C++ 静态析构释放
// MTLDevice（ggml-metal-device.cpp:21 函数局部 static vector，上游 PR #24368 已知未修）；
// lib.rs SIGTERM/Ctrl-C 信号 task 与孤儿看门狗（stdin EOF）直接 std:process:exit(0)，
// 与在飞 embed-warmup/检索查询/native-job 的 Metal 工作竞态 → 近 NULL SIGSEGV
// （st-kernel--042602.ips / -031314.ips 同签名）。副作用：正常
// exit(0) 变 SIGSEGV(11) 可能被 launchd KeepAlive 误判触发重启循环。
//
// 修复（统筹采纳 G5 建议 1，建议 2 作纵深）：
// 1) 静默化：退出路径先置 SHUTTING_DOWN 闸（此后所有 Metal 推理入口降级短路，不再
// 发起新工作）→ 限时等待 INFLIGHT 在飞计数归零（默认 5s，ST_QUIET_EXIT_BUDGET_MS
// 可调）→ 归零走 exit(0)（正常关停时序不变：保存/flush 逻辑仍在 exit 前）；
// 2) 超时降级 std:process:_exit(0) 兜底（绕过 C++ 静态析构，即便残余窗口也彻底
// 消崩；代价仅丢 stdout 尾巴——已在限时等待后属可接受）。两条路退出码都是 0，
// launchd KeepAlive 不误判。
//
// 登记点（在飞计数，全部经 RAII 守卫，panic unwind 走 Drop 安全）：
// Embedder:embed 入口（obs.rs）——Metal 推理唯一收口：embed_query_shared/查询
// 侧/warmup/全部直锁调用方（api_kg/api_mem/agent/conn/api_native/api_remote）
// 都汇聚到该方法，单点覆盖，无需触碰任何读面文件；
// native_job_body_db（queue.rs）——native 队列任务执行点（覆盖 work+finalize）。
//
// 无死锁面论证（设计纪律）：计数是 lock-free 原子；等待路径不持任何锁（纯轮询+
// sleep）；守卫临界区=推理/任务执行本体，无嵌套锁引入。关停后再登记（acquire 返
// None）走既有降级口径（嵌入空向量沉底 / job 留 running 由 stale-requeue 重排）。
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};

struct ShutdownGate {
    shutting_down: AtomicBool,
    inflight: AtomicIsize,
}

struct GateGuard<'a> {
    gate: &'a ShutdownGate,
}

impl Drop for GateGuard<'_> {
    fn drop(&mut self) {
        self.gate.inflight.fetch_sub(1, Ordering::AcqRel);
    }
}

impl ShutdownGate {
    const fn new() -> Self {
        Self {
            shutting_down: AtomicBool::new(false),
            inflight: AtomicIsize::new(0),
        }
    }

    fn shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::Acquire)
    }

    fn inflight(&self) -> isize {
        self.inflight.load(Ordering::Acquire)
    }

    fn begin_shutdown(&self) {
        self.shutting_down.store(true, Ordering::SeqCst);
    }

    fn acquire(&self) -> Option<GateGuard<'_>> {
        if self.shutting_down() {
            return None;
        }
        self.inflight.fetch_add(1, Ordering::AcqRel);
        if self.shutting_down() {
            self.inflight.fetch_sub(1, Ordering::AcqRel);
            return None;
        }
        Some(GateGuard { gate: self })
    }

    /// 纯等待循环（时钟/睡眠注入，可测）：轮询在飞计数归零；限时 budget 内归零返回
    /// (true, 等待时长)，超时返回 (false, 实际耗时)。now 返回自开始起经过的时长。
    /// 单次睡眠钳 ≤POLL_MS（有界轮询，虚拟时钟测试断言无长眠）。
    fn wait_drained<FN, SL>(
        &self,
        mut now: FN,
        mut sleep: SL,
        budget: std::time::Duration,
    ) -> (bool, std::time::Duration)
    where
        FN: FnMut() -> std::time::Duration,
        SL: FnMut(std::time::Duration),
    {
        loop {
            if self.inflight() == 0 {
                return (true, now());
            }
            let elapsed = now();
            if elapsed >= budget {
                return (false, elapsed);
            }
            let remain = budget.saturating_sub(elapsed);
            sleep(std::time::Duration::from_millis(POLL_MS).min(remain));
        }
    }
}

/// 全局关停闸：置位后（a）InflightGuard:acquire 拒绝登记并让调用方降级，
/// （b）quiet_exit 的限时等待开始计时。只置不清（进程即将退出）。
static GLOBAL_GATE: ShutdownGate = ShutdownGate::new();

/// 默认限时等待预算：5s（G5 建议口径）。超时即降级 _exit 兜底，防死锁反噬可用性。
const DEFAULT_BUDGET_MS: u64 = 5000;
/// 轮询间隔：在飞归零的感知延迟上界（相对 5s 预算可忽略）。
const POLL_MS: u64 = 50;

pub(crate) fn shutting_down() -> bool {
    GLOBAL_GATE.shutting_down()
}

pub(crate) fn inflight() -> isize {
    GLOBAL_GATE.inflight()
}

fn parse_quiet_budget(raw: Option<&str>) -> std::time::Duration {
    match raw.and_then(|v| v.parse::<u64>().ok()) {
        Some(ms) if ms > 0 => std::time::Duration::from_millis(ms),
        _ => std::time::Duration::from_millis(DEFAULT_BUDGET_MS),
    }
}

/// 限时等待预算（ST_QUIET_EXIT_BUDGET_MS 可调，黑盒验证用；非法值回落默认 5s）。
fn quiet_budget() -> std::time::Duration {
    parse_quiet_budget(std::env::var("ST_QUIET_EXIT_BUDGET_MS").ok().as_deref())
}

/// 在飞守卫：acquire 成功=计数 +1 并持守至 Drop（-1）。关停闸已置 → None（调用方
/// 走降级）。双检口径：+1 后复读闸——若置位发生在 +1 与复读之间，立即回退计数并
/// 返 None（避免无谓拖住退出至超时）；若置位发生在 +1 前，置位方的等待必然看到
/// 本计数，先等后出，安全。
pub(crate) struct InflightGuard(GateGuard<'static>);

impl InflightGuard {
    pub(crate) fn acquire() -> Option<InflightGuard> {
        GLOBAL_GATE.acquire().map(InflightGuard)
    }
}

/// 静默退出唯一入口（lib.rs 信号 task 与孤儿看门狗共用，替代裸 exit(0)）：
/// 置闸 → 留痕（事件日志+stderr）→ 限时等在飞归零 → 归零 exit(0) / 超时 _exit(0)。
/// 阻塞 ≤budget（信号 task 是 tokio 任务、看门狗是独立线程——进程将亡，阻塞无碍；
/// 二者并发触发时置闸幂等、先到者退出生效）。
pub(crate) fn quiet_exit(reason: &str) -> ! {
    GLOBAL_GATE.begin_shutdown();
    let budget = quiet_budget();
    // ASCII 稳定标记（quiet_exit_started/drained/timeout）供脚本/日志检索机器化
    // （黑盒验收 grep 锚点，与中文正文编码无关）。
    crate::log::log_event("info", "shutdown",
        &format!("quiet shutdown started ({reason}): waiting for inflight Metal/task work to drain (<={}ms) quiet_exit_started budget_ms={}",
            budget.as_millis(), budget.as_millis()));
    eprintln!("[shutdown] 静默退出（{reason}）：等待在飞工作归零（≤{}ms）…", budget.as_millis());
    let start = std::time::Instant::now();
    let (drained, waited) = GLOBAL_GATE.wait_drained(
        || start.elapsed(),
        |d| std::thread::sleep(d),
        budget);
    if drained {
        crate::log::log_event("info", "shutdown",
            &format!("quiet shutdown ({reason}): inflight work drained (waited {}ms), exiting normally with exit(0) quiet_exit_drained waited_ms={} quiet_exit=normal",
                waited.as_millis(), waited.as_millis()));
        eprintln!("[shutdown] 在飞工作已归零（等待 {}ms），正常退出", waited.as_millis());
    } else {
        crate::log::log_event("warn", "shutdown",
            &format!("quiet shutdown ({reason}): inflight work not drained within {}ms ({} remaining), falling back to _exit(0) (bypassing C++ static destructors to avoid SIGSEGV) quiet_exit_timeout remaining={} quiet_exit=timeout_fallback",
                budget.as_millis(), inflight(), inflight()));
        eprintln!("[shutdown] 在飞工作超时未归零（剩 {}），_exit(0) 兜底", inflight());
    }
    // log_event 是异步落盘通道：退前给 logger 线程一个冲刷窗口，
    // 保证静默痕迹落盘（黑盒验收证据）。200ms 相对 5s 预算可忽略；stderr 行即时不
    // 缓冲，属保底证据通道。（log_flush_wait 现为 cfg(test) 专用，解门控留后续票。）
    std::thread::sleep(std::time::Duration::from_millis(200));
    use std::io::Write as _;
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    if drained {
        std::process::exit(0)
    } else {
        // glibc/msvcrt 的 _exit：立即终止，不经 atexit/stdio/C++ 静态析构
        // （Rust std 无 process:_exit；extern 声明同 alias.rs flock 先例纪律）
        extern "C" { fn _exit(code: i32) -> !; }
        unsafe { _exit(0) }
    }
}

// ═══ G5b TDD：静默退出纯逻辑（计数登记/等待/超时判定，时钟注入） ═══
// Each test constructs an isolated local ShutdownGate so parallel tests in other
// modules (e.g. obs/queue) can call GLOBAL_GATE concurrently without interference.
#[cfg(test)]
mod g5b_shutdown_tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;
    use std::time::Duration;

    /// 计数登记/释放：acquire +1、Drop -1，归零语义成立（exit 路径等的就是它）。
    #[test]
    fn g5b_acquire_release_counts() {
        let gate = ShutdownGate::new();
        assert_eq!(gate.inflight(), 0);
        let g = gate.acquire().expect("非关停态必须登记成功");
        assert_eq!(gate.inflight(), 1, "acquire 后在飞计数 +1");
        drop(g);
        assert_eq!(gate.inflight(), 0, "Drop 后在飞计数归零（exit 路径可立即放行）");
    }

    /// 多守卫叠加（嵌套场景：native job 内再走 embed）：计数累加、逐一释放后归零。
    #[test]
    fn g5b_nested_guards_count_up_and_drain() {
        let gate = ShutdownGate::new();
        let g1 = gate.acquire().unwrap();
        let g2 = gate.acquire().unwrap();
        assert_eq!(gate.inflight(), 2, "双守卫叠加计数=2");
        drop(g2);
        assert_eq!(gate.inflight(), 1);
        drop(g1);
        assert_eq!(gate.inflight(), 0);
    }

    /// panic 安全：守卫活在栈上，unwind 走 Drop——panic 后计数必须归零
    /// （设计纪律「登记必须 panic 安全」，防计数泄漏永久卡住退出等待）。
    #[test]
    fn g5b_panic_unwind_releases_guard() {
        let gate = ShutdownGate::new();
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _g = gate.acquire().unwrap();
            assert_eq!(gate.inflight(), 1);
            panic!("模拟工作 panic");
        }));
        assert!(r.is_err());
        assert_eq!(gate.inflight(), 0, "unwind 必须经 Drop 释放在飞计数");
    }

    /// 关停闸置位后 acquire 拒登记：返回 None 且计数不变（新 Metal 工作被闸住，
    /// 调用方走既有降级口径——嵌入空向量/job 重排）。
    #[test]
    fn g5b_acquire_rejected_when_shutting_down() {
        let gate = ShutdownGate::new();
        gate.begin_shutdown();
        assert!(gate.shutting_down());
        assert!(gate.acquire().is_none(), "关停中必须拒登记");
        assert_eq!(gate.inflight(), 0, "拒登记不得污染计数");
    }

    /// 关停闸置位瞬间已持守的工作不受影响：守卫仍有效、计数仍 >0（等待方必须
    /// 等它），直到 Drop 归零——双检只拦「新登记」，不撤「已登记」。
    #[test]
    fn g5b_existing_guard_survives_shutdown_flag() {
        let gate = ShutdownGate::new();
        let g = gate.acquire().unwrap();
        gate.begin_shutdown();
        assert_eq!(gate.inflight(), 1, "已登记的在飞工作不被闸撤销");
        drop(g);
        assert_eq!(gate.inflight(), 0);
    }

    /// 集成红（可测形态）——「在飞工作时 exit 路径先等后出」：在飞工作持守中
    /// （模拟 embed/native job 在飞），退出等待在虚拟时钟 t=400ms 处观察到工作
    /// 完成释放，须等到归零才放行（drained=true、等待 ≥400ms），而非立即退出。
    #[test]
    fn g5b_wait_first_exit_later_inflight_drains_midway() {
        let gate = ShutdownGate::new();
        let guard: Rc<RefCell<Option<GateGuard<'_>>>> =
            Rc::new(RefCell::new(gate.acquire()));
        assert_eq!(gate.inflight(), 1, "在飞工作已登记");
        let t = Rc::new(Cell::new(0u64));
        let sleeps = Rc::new(RefCell::new(Vec::<u64>::new()));
        let t_now = t.clone();
        let now = move || Duration::from_millis(t_now.get());
        let t_slp = t.clone();
        let s_slp = sleeps.clone();
        let g_rel = guard.clone();
        let sleep = move |d: Duration| {
            s_slp.borrow_mut().push(d.as_millis() as u64);
            t_slp.set(t_slp.get() + d.as_millis() as u64);
            if t_slp.get() >= 400 {
                // t=400ms：在飞工作完成（模拟 embed 推理结束）——Drop 守卫计数 -1
                *g_rel.borrow_mut() = None;
            }
        };
        let (drained, waited) = gate.wait_drained(now, sleep, Duration::from_millis(5000));
        assert!(drained, "在飞工作限时内归零 → drained 放行");
        assert!(waited >= Duration::from_millis(400),
            "必须先等在飞归零（≥400ms）再出：waited={waited:?}");
        assert_eq!(gate.inflight(), 0, "放行时计数已归零（C++ 静态析构无并发 Metal 用户）");
        assert!(sleeps.borrow().iter().all(|&d| d <= 50), "单次睡眠有界（≤POLL_MS）: {:?}",
            sleeps.borrow());
    }

    /// 超时判定：在飞工作永不归零 → 恰在预算点返回 drained=false（exit 路径据此
    /// 降级 _exit 兜底），耗时=预算、无死循环、睡眠有界。
    #[test]
    fn g5b_wait_timeout_bails_at_budget() {
        let gate = ShutdownGate::new();
        let _g = gate.acquire().unwrap(); // 永不释放
        let t = Rc::new(Cell::new(0u64));
        let sleeps = Rc::new(RefCell::new(Vec::<u64>::new()));
        let t_now = t.clone();
        let now = move || Duration::from_millis(t_now.get());
        let t_slp = t.clone();
        let s_slp = sleeps.clone();
        let sleep = move |d: Duration| {
            s_slp.borrow_mut().push(d.as_millis() as u64);
            t_slp.set(t_slp.get() + d.as_millis() as u64);
        };
        let budget = Duration::from_millis(5000);
        let (drained, waited) = gate.wait_drained(now, sleep, budget);
        assert!(!drained, "在飞不归零必须超时判定 false");
        assert_eq!(waited, budget, "恰在预算点返回（虚拟时钟精确）");
        assert!(sleeps.borrow().iter().all(|&d| d <= 50), "睡眠有界");
        assert_eq!(sleeps.borrow().len(), 100, "5s/50ms 恰 100 轮（无多余等待）");
    }

    /// 预算=0 的边界：在飞未清时立即超时（不 sleep 一轮就返回），降级路径零延迟。
    #[test]
    fn g5b_zero_budget_times_out_immediately() {
        let gate = ShutdownGate::new();
        let _g = gate.acquire().unwrap();
        let t = Rc::new(Cell::new(0u64));
        let now = move || Duration::from_millis(t.get());
        let (drained, waited) = gate.wait_drained(now, |_| {}, Duration::ZERO);
        assert!(!drained);
        assert_eq!(waited, Duration::ZERO);
    }

    /// 已归零则零等待放行（常态路径：无在飞工作时退出不等）。
    #[test]
    fn g5b_drained_immediate_when_no_inflight() {
        let gate = ShutdownGate::new();
        let t = Rc::new(Cell::new(0u64));
        let now = move || Duration::from_millis(t.get());
        let (drained, waited) = gate.wait_drained(now, |_| {}, Duration::from_millis(5000));
        assert!(drained);
        assert_eq!(waited, Duration::ZERO, "无在飞工作零等待");
    }

    /// 预算解析：ST_QUIET_EXIT_BUDGET_MS 合法值生效、非法/零值/缺失回落默认 5s。
    #[test]
    fn g5b_budget_env_override() {
        assert_eq!(parse_quiet_budget(Some("1234")), Duration::from_millis(1234));
        assert_eq!(
            parse_quiet_budget(Some("not-a-number")),
            Duration::from_millis(DEFAULT_BUDGET_MS),
            "非法值回落默认"
        );
        assert_eq!(
            parse_quiet_budget(Some("0")),
            Duration::from_millis(DEFAULT_BUDGET_MS),
            "0 视为非法（0 预算=放弃静默，与静默期要求冲突）"
        );
        assert_eq!(
            parse_quiet_budget(None),
            Duration::from_millis(DEFAULT_BUDGET_MS)
        );
    }
}
