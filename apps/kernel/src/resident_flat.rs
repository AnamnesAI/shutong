//! 常驻 flat 索引后台重装与预热模块（原从 shadow_hnsw.rs 按域拆分迁入）。
//! 影子 HNSW 实验相关状态已随方案退役移除，默认只走 flat 装载与滞后重装。
use crate::*;
use rusqlite::Connection;

// 当重装耗时异常时记录告警，便于检查 IO 和锁竞争。
pub(crate) const RESIDENT_RELOAD_SLOW_WARN_MS: u128 = 5000;

/// 常驻重装进程内原子计数器（只增不减；测试用差值断言）。
/// 挂点：/api/governance/shadow-report 的 obs.resident_reload 键。
pub(crate) struct ResidentObs {
    /// 常驻后台重装成功轮数（含收敛循环多轮）
    pub(crate) reload_ok: std::sync::atomic::AtomicU64,
    /// 常驻后台重装失败轮数（快照保持旧态可重试）
    pub(crate) reload_fail: std::sync::atomic::AtomicU64,
    /// 常驻后台重装成功轮累计装载耗时 ms（reload_ok 除之=均值）
    pub(crate) reload_total_ms: std::sync::atomic::AtomicU64,
    /// 慢装载轮数（单轮装载耗时 > RESIDENT_RELOAD_SLOW_WARN_MS）
    pub(crate) reload_slow: std::sync::atomic::AtomicU64,
}

pub(crate) static RESIDENT_OBS: ResidentObs = ResidentObs {
    reload_ok: std::sync::atomic::AtomicU64::new(0),
    reload_fail: std::sync::atomic::AtomicU64::new(0),
    reload_total_ms: std::sync::atomic::AtomicU64::new(0),
    reload_slow: std::sync::atomic::AtomicU64::new(0),
};

impl ResidentObs {
    /// 观测快照（shadow-report 诊断面/测试读取；Relaxed 足够——量化面不要求强一致）。
    /// 退役清账：影子 skip 五桶随影子实验退役，快照只剩 resident_reload 段。
    pub(crate) fn snapshot_json(&self) -> serde_json::Value {
        use std::sync::atomic::Ordering::Relaxed;
        serde_json::json!({
            "resident_reload": {
                "ok": self.reload_ok.load(Relaxed),
                "fail": self.reload_fail.load(Relaxed),
                "total_ms": self.reload_total_ms.load(Relaxed),
                "slow": self.reload_slow.load(Relaxed),
            },
        })
    }
}
/// 常驻重装判定（纯函数可测）——四款触发：
/// ① 戳失配（数据变更，既有口径）；② 空行集但库非空（装载半途/回读失败后自愈，既有口径）；
/// ③ 常驻侧戳无效（(-1,-1)：mark_reload/notify 脏戳、首载占位）→ 显式强制重装；
/// ④ 当轮戳查询失败（stamp_now=(-1,-1)）→ 显式强制重装。旧实现仅凭 != 判等，③④
/// 交叠（双侧同为 (-1,-1)）时判等相等会吞掉强制重装意图 双重形态」）。
/// 已知限制（如实声明）：戳查询持续失败的极端态下，后台线程每轮收敛复检都判需
/// 重装、检索侧每请求都触发一轮重装通知（正确性优先于装载成本；正常库戳查询失败即意味
/// 着库已不可读，重装会同步失败上抛/后台留痕）。
pub(crate) fn resident_needs_reload(resident_stamp: (i64, i64), stamp_now: (i64, i64),
    rows_empty: bool) -> bool {
    resident_stamp != stamp_now
        || (rows_empty && stamp_now.0 > 0)
        || resident_stamp.0 < 0
        || stamp_now.0 < 0
}


// ═══ F2 取检索用常驻索引（首载/失配双臂/stale-serve）═══
/// 取检索用索引：space=None 走常驻（首检索装载/戳变化重装，其余仅付一次戳查询）；
/// space 检索仍构造即弃实例（多空间常驻留后续需要时再做）。
/// G1-fix-C【终态】：本函数对常驻路只做「短锁：戳查询+失配判定+Arc 克隆」——返回的
/// IdxHandle:Resident 持 Arc 快照而非 Mutex 守卫，检索全程零持 RESIDENT_FLAT（
/// 异常场景「守卫贯穿 do_hybrid_timed + 锁内阻塞点拖死全库」从结构上不可能）。
/// 戳失配分支不持锁整体重装——后台重装线程在岗时先
/// 服务旧快照+通知后台（stale-serve）；重装工作归 resident_reload_spawn 线程锁外全量
/// 装载后短锁原子换入。
pub(crate) fn flat_for_search(space: Option<&str>) -> Result<IdxHandle, String> {
    flat_for_search_with_tx(space, RESIDENT_RELOAD_TX.get().is_some())
}

/// F2 内核体（拆缝）：tx_live 显式参数化——生产包装函数按全局 TX 判定；
/// 测试经本入口显式传值，**不注入全局 TX**（OnceLock 进程残留会翻转其他测试的
/// 臂选择=套件顺序赌博，模块纪律禁止）。
/// G1-fix-C 锁纪律：临界区只有三段短锁——①首载 get_or_init（进程一次）；②主判定
/// （戳查询+失配判定+Arc 克隆，微秒级）；③sync 兜底臂换入（锁外装载完成后）。两段
/// 短锁之间绝不嵌入重活（失配装载在 drop 守卫后锁外做，与后台线程同构）。
const RESIDENT_SPACE_CAP: usize = 4;

struct ResidentSpaceEntry {
    slot: ResidentFlatSlot,
    last_used: u64,
}

static RESIDENT_SPACE_FLATS: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<(String, String), ResidentSpaceEntry>>,
> = std::sync::OnceLock::new();
static RESIDENT_SPACE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
static RESIDENT_SPACE_DIRTY_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn mark_space_flats_dirty() {
    use std::sync::atomic::Ordering::Release;
    RESIDENT_SPACE_DIRTY_GEN.fetch_add(1, Release);
    if let Some(cell) = RESIDENT_SPACE_FLATS.get() {
        let mut map = cell.lock().unwrap_or_else(|e| e.into_inner());
        for entry in map.values_mut() {
            entry.slot.stamp = (-1, -1);
        }
    }
}

fn flat_for_space_cached(space: &str) -> Result<IdxHandle, String> {
    use std::sync::atomic::Ordering::{Acquire, Relaxed};
    let db_path = kernel_db();
    let key = (db_path.clone(), space.to_string());
    let cell = RESIDENT_SPACE_FLATS.get_or_init(|| {
        std::sync::Mutex::new(std::collections::HashMap::new())
    });

    // Step A: short map lock ONLY (no nested snap.conn or SQLite work inside global map mutex).
    let cached: Option<(std::sync::Arc<FlatIndex>, (i64, i64))> = {
        let map = cell.lock().unwrap_or_else(|e| e.into_inner());
        map.get(&key)
            .map(|entry| (entry.slot.snap.clone(), entry.slot.stamp))
    };

    // Step B: check chunks_stamp outside the global map lock.
    if let Some((snap, cached_stamp)) = cached {
        if cached_stamp.0 >= 0 {
            let conn = snap.conn.lock().unwrap_or_else(|e| e.into_inner());
            let stamp_now = chunks_stamp(&conn);
            drop(conn);
            if stamp_now == cached_stamp && stamp_now.0 >= 0 {
                let mut map = cell.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(entry) = map.get_mut(&key) {
                    if std::sync::Arc::ptr_eq(&entry.slot.snap, &snap) {
                        entry.last_used = RESIDENT_SPACE_SEQ.fetch_add(1, Relaxed);
                    }
                }
                return Ok(IdxHandle::Resident(snap, stamp_now));
            }
        }
    }

    // Step C: load outside lock with dirty generation guard against concurrent invalidations.
    let gen_before = RESIDENT_SPACE_DIRTY_GEN.load(Acquire);
    let ix = Connection::open(&db_path)
        .map_err(|e| format!("kernel.db open failed (space search): {e}"))
        .and_then(|conn| {
            FlatIndex::try_load(conn, Some(space))
                .map_err(|(_, e)| format!("chunks(space) load failed: {e}"))
        })?;
    let fresh_stamp = ix.stamp;
    let snap = std::sync::Arc::new(ix);
    let keep_dirty = RESIDENT_SPACE_DIRTY_GEN.load(Acquire) != gen_before;
    let eff_stamp = if keep_dirty { (-1, -1) } else { fresh_stamp };
    let seq = RESIDENT_SPACE_SEQ.fetch_add(1, Relaxed);

    {
        let mut map = cell.lock().unwrap_or_else(|e| e.into_inner());
        if !map.contains_key(&key) && map.len() >= RESIDENT_SPACE_CAP {
            if let Some(lru_key) = map
                .iter()
                .min_by_key(|(_, e)| e.last_used)
                .map(|(k, _)| k.clone())
            {
                map.remove(&lru_key);
            }
        }
        map.insert(
            key,
            ResidentSpaceEntry {
                slot: ResidentFlatSlot {
                    snap: snap.clone(),
                    stamp: eff_stamp,
                },
                last_used: seq,
            },
        );
    }

    Ok(IdxHandle::Resident(snap, eff_stamp))
}

fn flat_for_search_with_tx(space: Option<&str>, tx_live: bool) -> Result<IdxHandle, String> {
    // E2：签名 Result 化——开库失败原三重兜底（B6 加固）与两处 expect 全部收敛为
    // Err 上抛，由唯一生产调用方 do_hybrid_timed 降级空结果（可观察行为与旧「空索引」口径
    // 逐位一致：空结果+warn 留痕）。检索路径自此零 panic。
    // 残留缺口清零：装载链（FlatIndex:load→load_chunks_space 的
    // chunks expect）同样收敛 Err 上抛；首载占位分支开库失败不再喂空内存库硬闯装载链
    //（旧实现恰好踩中该 expect panic），改为「空索引+脏戳+warn」占位、下轮强制重装自愈。
    if let Some(sp) = space {
        return flat_for_space_cached(sp);
    }
    // ① 首载（进程一次；G1-fix-C：槽=Arc 快照+生效戳）
    let cell = RESIDENT_FLAT.get_or_init(|| {
        std::sync::Mutex::new(match Connection::open(&kernel_db())
            .map_err(|e| format!("kernel.db 首载打开失败: {e}"))
            .and_then(|conn| FlatIndex::try_load(conn, None)
                .map_err(|(_, e)| format!("常驻首载装载失败: {e}")))
        {
            Ok(ix) => {
                let stamp = ix.stamp;
                ResidentFlatSlot { snap: std::sync::Arc::new(ix), stamp }
            }
            Err(e) => {
                // 占位空索引+脏戳（(-1,-1)→下轮 resident_needs_reload 强制重装自愈：
                // kernel.db 恢复后首个检索即整体重装；持续失败则重装分支 Err 上抛走
                // do_hybrid_timed 降级——与 E2 口径一致，进程绝不 panic）
                log_event("warn", "index", &format!("常驻 flat 首载失败，占位空索引（下轮重试自愈）: {e}"));
                ResidentFlatSlot { snap: std::sync::Arc::new(FlatIndex::empty(flat_placeholder_conn())),
                    stamp: (-1, -1) }
            }
        })
    });
    // ② 主判定短锁（G1-fix-C：临界区=戳查询+失配判定+Arc 克隆，绝不重装绝不等待）
    let (snap, eff_stamp) = {
        let g = probe_lock(cell, PROBE_RESIDENT_FLAT);
        // conn 内锁嵌套（外→内同向短临界区）：戳查询单条 SQL 毫秒级
        let conn = g.snap.conn.lock().unwrap_or_else(|e| e.into_inner());
        let stamp_now = chunks_stamp(&conn);
        drop(conn);
        if resident_needs_reload(g.stamp, stamp_now, g.snap.rows().is_empty()) {
            if tx_live {
                // F2 defer 臂（后台重装线程在岗，serve 常态）：通知双后台+旧 Arc 快照
                // 原样直返（stale-serve 核心：本臂绝不重装，检索请求零重建工作且零持锁；
                // 陈旧窗=去抖窗+装载时长（F2b 合帧去抖：静默窗缺省 300s/陈旧上限缺省
                // 600s，上限有界）——装载持续失败期间快照保持旧态、下轮信号重试，观测面
                // 见 obs.resident_reload.{fail,slow} 桶）
                return Ok(resident_mismatch_defer_arm(&g));
            }
            // F2 sync 兜底臂（线程未启动：测试进程/ST_NO_INDEX_WARMUP=1 消融态）——
            // 旧行为原样保留，绝不静默陈旧：放锁后锁外装载完整新快照（与后台线程同构，
            // 装载窗内并发检索可能拿旧 Arc、其下轮失配判定再兜底），短锁换入+新 Arc 直返
            //（测试确定性依赖「失配后下轮检索即见新数据」）。
            std::mem::drop(g);
            let reloaded = Connection::open(&kernel_db())
                .map_err(|e| format!("kernel.db 打开失败（常驻重装）: {e}"))
                .and_then(|conn| FlatIndex::try_load(conn, None)
                    .map_err(|(_, e)| format!("常驻重装装载失败: {e}")))?;
            // F15：stamp_now 是 (-1,-1)（当轮戳查询失败）时不得用它覆盖——否则下轮必再判
            // 失配触发二次重装；改用装载内实测戳（F16：先戳后数据，取自
            // 装载连接）。stamp_now 有效时维持既有预计算口径不变。
            let fresh_stamp = reloaded.stamp;
            let snap = std::sync::Arc::new(reloaded);
            let eff = if stamp_now.0 >= 0 { stamp_now } else { fresh_stamp };
            // 换入短锁（原实现持锁覆盖，现短锁原子换入）。装载窗内
            // 他人置脏的 (-1,-1)（戳盲区写显形——同 id 重灌 UPDATE 不移 COUNT/MAX 戳，
            // notify 置脏正是其唯一信号）不得被本臂 eff 无条件覆盖——否则盲区写的新文本
            // 驻留旧库直至下个移戳事件。守卫=槽位已脏时保留脏标志随新快照（下轮强制再装
            // 一轮收敛）；eff 命中库戳的常规路径不受影响。
            {
                let mut g2 = probe_lock(cell, PROBE_RESIDENT_FLAT);
                let keep_dirty = g2.stamp == (-1, -1) && stamp_now.0 >= 0;
                *g2 = ResidentFlatSlot { snap: snap.clone(), stamp: if keep_dirty { (-1, -1) } else { eff } };
            }
            return Ok(IdxHandle::Resident(snap, eff));
        }
        (g.snap.clone(), g.stamp)
    };
    Ok(IdxHandle::Resident(snap, eff_stamp))
}

/// F2 defer 臂（G1-fix-C 拆缝：原 resident_mismatch_defer_or_reload 的 tx_live=true 分支）——
/// 通知常驻重装后台，槽位原样不动，旧 Arc 快照+生效戳直返。调用方持有
/// RESIDENT_FLAT 短锁（flat_for_search 主判定临界区/f2 测试直调），本函数零阻塞
///（仅容量 1 通道 try_send，满则丢弃=合并）。
fn resident_mismatch_defer_arm(slot: &ResidentFlatSlot) -> IdxHandle {
    resident_reload_notify();   // F2：重装移交后台（通知可能被合并/丢弃，换入后收敛复检兜底）
    IdxHandle::Resident(slot.snap.clone(), slot.stamp)
}

/// 常驻首载占位兜底连接（三重机制，kg_index_load 同款口径）——in-memory →
/// ":memory:" → 临时文件连接；三重全败=进程级资源耗尽（与 kg 路同判，属可接受终态）。
fn flat_placeholder_conn() -> Connection {
    Connection::open_in_memory()
        .or_else(|_| Connection::open(":memory:"))
        .or_else(|_| {
            let p = std::env::temp_dir()
                .join(format!("st-empty-flat-{}.db", std::process::id()));
            let c = Connection::open(&p);
            let _ = std::fs::remove_file(&p);   // unix 即时 unlink（连接仍持句柄）；失败无害
            c
        })
        .expect("空 flat 索引占位连接创建失败（三重机制全败=进程级资源耗尽）")
}

/// 写路径 best-effort 增量同步（tx 提交后调用）。
/// F2语义变更：文件级 prune+build_tokens+h8 增量同步退役——
/// 旧实现在请求/导入调用栈持 RESIDENT_FLAT 锁做全量分词+簇表重算（与重装同构的持锁
/// 尖峰）；现改为「通知后台重装+置脏」，导入调用立即返回，快照收敛归 resident_reload_spawn
/// 线程（stale-serve：有界陈旧窗内检索先服务旧快照）。全量装载读全列（含 alias_tokens），
/// 旧「增量回读丢列静默清 alias」类风险随增量路径一并退役（ 四点 SQL 锚仍在）。
/// 参数保留调用方签名兼容（ingest/lib/memhealth 四调用点零改动）；_conn/_file 不再消费。
/// L9 失败口径随增量路径退役：后台装载失败不换不推戳（快照保持旧态），下轮信号重试。
pub(crate) fn resident_notify_file(_conn: &Connection, _file: &str) {
    resident_reload_notify(); // F2：常驻快照后台重装通知（容量 1 合并频发导入）
    // 防戳盲区：DELETE+重灌的 id 复用窗口 COUNT/MAX 可能双双不变（ 同型盲区；旧
    // 实现文件级 prune 直接改行不经戳判定，不受此影响）——显式置脏保证后台预检必判
    // 需重装，收敛语义不依赖「戳必移动」。
    if let Some(cell) = RESIDENT_FLAT.get() {
        // G1-fix-C：置脏写槽位生效戳（Arc 快照本体只读，不 mutate 共享体）
        probe_lock(cell, PROBE_RESIDENT_FLAT).stamp = (-1, -1);
    }
    mark_space_flats_dirty();
}

/// 维护操作（回填/截断）后强制下轮整体重装
pub(crate) fn resident_mark_reload() {
    resident_reload_notify(); // F2：脏戳只标记意图，重装动作归后台（线程未启时失配分支同步兜底）
    if let Some(cell) = RESIDENT_FLAT.get() {
        // G1-fix-C：置脏写槽位生效戳（Arc 快照本体只读，不 mutate 共享体）
        probe_lock(cell, PROBE_RESIDENT_FLAT).stamp = (-1, -1);
    }
    mark_space_flats_dirty();
}



// ═══ ：常驻 flat 索引后台重装（stale-serve）═══
// 病灶：flat_for_search 戳失配分支曾持 RESIDENT_FLAT 锁整体重装（47k 行全读+jieba
// 全量分词+h8 簇表 ≈1-2.4s），且 IdxHandle:Resident 守卫从取索引一路持到
// do_hybrid_timed 结束——重装期间所有车道（含 bm25）检索串行排队，churn 窗内每请求
// ~1.65s（C5 沙箱实测 bm25 12.6x 尖峰与 ingest 逐一对齐）。定案：stale-serve，不做
// 增量分词——失配请求先服务旧快照（有界陈旧窗：F2 原为 debounce+装载时长，F2b 起为
// 去抖窗+装载时长、上限有界，见下 F2b 段），重装工作
// 归本后台线程：锁外全量装载完整新快照 → RESIDENT_FLAT 短锁原子换入（检索要么全旧
// 要么全新，不见半成品；旧 Arc 快照由在途检索的克隆引用保活——G1-fix-C 起检索持
// Arc 克隆而非 Mutex 守卫，保活语义不变）。
// 与影子 rearm 线程的历史分工（该线程已随 影子实验退役删除）：本线程
// 独担常驻快照重装；语料变更触发点（notify_file/mark_reload/失配分支）只通知本链。
// 单例后台线程 + 容量 1 通道：try_send 满=丢弃=合并频发变更；线程内 debounce 1s
//（常驻快照直接决定检索新鲜度，陈旧窗收紧优先；仍足够合并批量导入连发信号）→
// resident_reload_once 收敛循环：装载期间再有变更，换入后预检复检兜底
// （信号可能已被容量 1 通道合并丢弃，循环复检保证不漏）。
// ST_NO_INDEX_WARMUP=1 时线程不启动（与启动预热共用开关，serve 侧同点调用）：
// 该消融态下 flat_for_search 失配分支回退既有同步重装（旧行为原样保留，绝不静默陈旧）。
//
// 合并短时间内的重复重装请求，避免后台空转。
static RESIDENT_RELOAD_TX: std::sync::OnceLock<std::sync::mpsc::SyncSender<()>> = std::sync::OnceLock::new();

/// F2b：重装通知源头计数器——notify 每调 +1（无条件，线程未启=测试进程也计）。
/// 容量 1 通道满时 try_send 丢弃，通道侧无法数信号；去抖合并留痕按本计数器水位差
/// 计算（闸内 seen_seq 锚定上轮已归属水位，差值=窗内真实变更信号数）。
static RESIDENT_RELOAD_NOTIFY_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// 语料变更/维护操作后通知常驻快照后台重装（触发点一行调用；容量 1，满则丢弃=合并）。
/// 线程未启动（ST_NO_INDEX_WARMUP=1 / 测试进程）时静默 no-op——flat_for_search 失配
/// 分支按「通道不存在」走同步重装兜底，收敛语义不依赖本通知必达。
pub(crate) fn resident_reload_notify() {
    // F2b：通知源头无条件计数（容量 1 通道满丢弃不影响计数；线程未启=测试进程时
    // 通道 no-op 只计数，闸的 seen_seq 水位锚定使该计数零副作用）
    RESIDENT_RELOAD_NOTIFY_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    if let Some(tx) = RESIDENT_RELOAD_TX.get() {
        let _ = tx.try_send(());
    }
}

/// F2b：常驻重装合帧去抖闸（纯状态机：Instant 全参数注入、零时钟/零全局读的 observe_n
/// 纯核可测；线程体专用状态，不在请求路径）。职责：重装完成后对后续变更信号做
/// 「静默窗 + 陈旧上限」双界节流——静默窗（min_interval）内再变只刷新目标（窗自最晚
/// 变更重启，多次变化并为一次重装）；上限（max_stale）自最早未应用变更起算，到期必装
/// （连变不止时静默窗永不满，由上限强制节流）。
/// 状态语义：last_swap=上轮重装完成/尝试时刻（None=本线程尚无完成轮→首装直通，即
/// boot 后首个信号立即装，去抖只约束「完成-后」的变化）；first/last_pending=去抖窗内
/// 最早/最晚未应用变更；window_changes=窗内合并变更信号数（合并留痕用）；
/// seen_seq=已归属完成轮的通知序号水位（容量 1 通道丢弃不影响计数——notify 源头
/// RESIDENT_RELOAD_NOTIFY_SEQ 无条件累加，水位差即窗内真实信号数）。
struct ResidentReloadGate {
    min_interval: std::time::Duration,   // 静默窗（缺省 300s；0=关）
    max_stale: std::time::Duration,      // 陈旧上限（缺省 600s；0=关）
    last_swap: Option<std::time::Instant>,
    first_pending: Option<std::time::Instant>,
    last_pending: Option<std::time::Instant>,
    window_changes: u64,
    seen_seq: u64,
}

/// 去抖到期裁定（ready_at 出口）：Immediate=不必等待（首装直通/双档全关/窗内无变更）；
/// Wait(at, bound)=至早 at 再判（bound=该期限对应的界）；Fire(bound)=到期应装
/// （bound 供合并留痕）。
#[derive(Debug)]
enum GateDecision { Immediate, Wait(std::time::Instant, &'static str), Fire(&'static str) }

impl ResidentReloadGate {
    /// 线程启动构造：两档缺省 300s/600s，ST_ 环境变量可调（秒；解析失败回退缺省；
    /// 0=该档关闭）。seen_seq 锚定为当前序号（此前信号归属既有快照装载，不入首窗）。
    fn from_env() -> Self {
        let secs = |name: &str, dflt: u64| -> u64 {
            std::env::var(name).ok().and_then(|v| v.parse::<u64>().ok()).unwrap_or(dflt)
        };
        Self::with_durations(
            std::time::Duration::from_secs(secs("ST_RESIDENT_RELOAD_MIN_INTERVAL_SECS", 300)),
            std::time::Duration::from_secs(secs("ST_RESIDENT_RELOAD_MAX_STALE_SECS", 600)))
    }
    /// 测试注入构造（ durations 任意，含亚秒——纯状态机不读时钟）
    fn with_durations(min_interval: std::time::Duration, max_stale: std::time::Duration) -> Self {
        Self { min_interval, max_stale, last_swap: None, first_pending: None,
            last_pending: None, window_changes: 0,
            seen_seq: RESIDENT_RELOAD_NOTIFY_SEQ.load(std::sync::atomic::Ordering::Relaxed) }
    }
    /// 生产适配：按通知序号水位差取窗内新到信号数（observe_n 纯核），水位推进到当前
    fn observe(&mut self, now: std::time::Instant) {
        let seq = RESIDENT_RELOAD_NOTIFY_SEQ.load(std::sync::atomic::Ordering::Relaxed);
        let fresh = seq.saturating_sub(self.seen_seq);
        self.seen_seq = seq;
        self.observe_n(fresh, now);
    }
    /// 纯核：窗内新到 n 个变更信号——首到开窗、再到只刷新目标（静默窗重启、上限不动）
    fn observe_n(&mut self, n: u64, now: std::time::Instant) {
        if n == 0 { return; }
        self.window_changes += n;
        if self.first_pending.is_none() { self.first_pending = Some(now); }
        self.last_pending = Some(now);
    }
    /// 到期裁定。期限=min(最晚变更+静默窗, 最早变更+陈旧上限)，先到先触发；
    /// 双档全关或首装直通（尚无完成轮）=Immediate（立即装）。
    fn ready_at(&self, now: std::time::Instant) -> GateDecision {
        let Some(last) = self.last_pending else { return GateDecision::Immediate };
        if self.last_swap.is_none() { return GateDecision::Immediate; }   // 首装直通
        if self.min_interval.is_zero() && self.max_stale.is_zero() { return GateDecision::Immediate; }
        let first = self.first_pending.unwrap_or(last);
        let quiet_at = last + self.min_interval;
        let cap_at = first + self.max_stale;
        if now >= cap_at { return GateDecision::Fire("陈旧上限"); }
        if now >= quiet_at { return GateDecision::Fire("静默窗"); }
        if cap_at <= quiet_at { GateDecision::Wait(cap_at, "陈旧上限") } else { GateDecision::Wait(quiet_at, "静默窗") }
    }
    /// 起装（线程体在 ready_at 到期/直通后调用）：复位窗并返回（合并变更数, 等待时长）
    /// 供合并留痕；装载窗内新信号不入本窗（由 reload_once 收敛循环消费，on_swapped
    /// 时水位一并吸收）。
    fn fire(&mut self, now: std::time::Instant) -> (u64, std::time::Duration) {
        let merged = std::mem::take(&mut self.window_changes);
        let waited = self.first_pending.take()
            .map(|f| now.saturating_duration_since(f))
            .unwrap_or_default();
        self.last_pending = None;
        (merged, waited)
    }
    /// 重装完成（或失败尝试——同为「已尽一轮」基准）后记账：完成时刻落位（去抖自此
    /// 生效，首装直通态结束）、水位推进到当前序号（装载窗内信号已由收敛循环消费，
    /// 归属本轮、不入下窗）。
    fn on_swapped(&mut self, now: std::time::Instant) {
        self.last_swap = Some(now);
        self.seen_seq = RESIDENT_RELOAD_NOTIFY_SEQ.load(std::sync::atomic::Ordering::Relaxed);
    }
    #[cfg(test)]
    fn intervals(&self) -> (std::time::Duration, std::time::Duration) {
        (self.min_interval, self.max_stale)
    }
}

/// F2b：去抖等待驱动（线程体段抽缝，测试以本地通道直驱——全局 TX 纪律不破）。
/// 到期前 recv 吸收信号（每信号只刷新目标=静默窗重启、上限不动），到期（先到界）/首装
/// 直通/双档关即起装。返回 Some((是否经去抖窗, 合并变更数, 等待时长, 触发界))；
/// None=通道断开（线程收尾）。
fn resident_reload_gate_wait(rx: &std::sync::mpsc::Receiver<()>, gate: &mut ResidentReloadGate)
    -> Option<(bool, u64, std::time::Duration, &'static str)> {
    gate.observe(std::time::Instant::now());
    let mut debounced = false;
    let mut reason = "静默窗";
    loop {
        match gate.ready_at(std::time::Instant::now()) {
            GateDecision::Immediate => break,
            GateDecision::Fire(r) => { debounced = true; reason = r; break; }
            GateDecision::Wait(at, bound) => {
                match rx.recv_timeout(at.saturating_duration_since(std::time::Instant::now())) {
                    Ok(()) => gate.observe(std::time::Instant::now()),   // 窗内再变：只刷新目标
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => { debounced = true; reason = bound; break; }
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return None,
                }
            }
        }
    }
    let (merged, waited) = gate.fire(std::time::Instant::now());
    Some((debounced, merged, waited, reason))
}

/// serve 启动单例重装线程（OnceLock 幂等，重复调用 no-op）。lib.rs serve 在
/// ST_NO_INDEX_WARMUP 开关下调用（原与影子 rearm 线程同点，该线程已退役）。
/// F2b：线程体在既有 1s 微合帧之后叠加长去抖闸（静默窗 300s/陈旧上限 600s 缺省，
/// ST_RESIDENT_RELOAD_{MIN_INTERVAL,MAX_STALE}_SECS 可调）——完成-后变更合帧为一次
/// 重装，最坏陈旧度=上限+装载时长；首装直通；查询侧 stale-serve 语义零变化。
pub(crate) fn resident_reload_spawn() {
    if RESIDENT_RELOAD_TX.get().is_some() { return; }   // 已启动（快路径幂等）
    let (tx, rx) = std::sync::mpsc::sync_channel::<()>(1);
// 先 spawn 后登记——原顺序 spawn 失败会留下无接收者的已登记 tx（通道
    // Disconnected、try_send 永远静默失败）=永久 stale-serve 且无重装无留痕；新序
    // 失败时不登记（下轮失配检索走同步兜底臂，行为正确）并落 critical 留痕
    let spawned = std::thread::Builder::new().name("resident-reload".into()).spawn(move || {
        let mut gate = ResidentReloadGate::from_env();
        while let Ok(()) = rx.recv() {
            // debounce：1s 窗口内再来信号则继续等（合并连续变更，如批量导入；既有微合帧不动）
            loop {
                match rx.recv_timeout(std::time::Duration::from_secs(1)) {
                    Ok(()) => continue,
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => break,
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
                }
            }
            // F2b 合帧去抖：静默窗内再变只刷新目标，上限到期必装；首装直通（尚无完成轮）
            let Some((debounced, merged, waited, reason)) =
                resident_reload_gate_wait(&rx, &mut gate) else { return };
            if debounced && merged > 1 {
                log_event("info", "index", &format!(
                    "常驻 flat 重装去抖合并 {} 次变更信号为一次重装（等待 {}s，{} 到期）",
                    merged, waited.as_secs(), reason));
            }
            resident_reload_once();
            gate.on_swapped(std::time::Instant::now());
        }
    });
    match spawned {
        Ok(_) => { if RESIDENT_RELOAD_TX.set(tx).is_err() {
            // 极端并发双调用：双线程竞起、后到者登记失败——多余线程 rx 无信号闲置无害
            log_event("warn", "index", "resident-reload 并发双启动窗口：多余实例闲置");
        } }
        Err(e) => log_event_critical("warn", "index",
            &format!("resident-reload 线程启动失败（{e}）——常驻重装退同步兜底（失配检索原地重装）")),
    }
}

/// 后台重装单轮（resident-reload 线程体；pub(crate) 供测试进程无后台线程时同步直调
/// 收敛）。流程：预检（快照已新鲜即退——防合并信号空转重装）→ 锁外全量装载完整新
/// 快照（47k 行+jieba+h8，~1-2.4s 不持 RESIDENT_FLAT 锁）→ 短锁原子换入 → 循环复检
/// （装载期间又有变更则再来一轮，直至快照戳与库戳收敛）。失败不换不推进（快照保持
/// 旧态，下轮信号重试；环节 warn 留痕）。持续写入期间本循环持续追赶（写停即收敛，
/// 单用户场景可接受）；ST_RESIDENT_RELOAD_DELAY_MS=n 为测试注入桩（放大「装载时长」
/// 供性能锚断言检索延迟与之无关；生产未置位零成本）。
/// 完成行加收敛轮次 rounds、超 RESIDENT_RELOAD_SLOW_WARN_MS
/// 升 warn 并计 reload_slow 桶，且整行走 log_event_critical 直写兜底（通道满不丢——
/// C5 调查盲区教训）；成功/失败/累计耗时入 RESIDENT_OBS 计数桶。重装逻辑语义零变化。
pub(crate) fn resident_reload_once() {
    let Some(cell) = RESIDENT_FLAT.get() else { return };   // 未初始化（无检索发生的进程）no-op
    let mut rounds = 0u64;   // F4：收敛轮次（本调用内循环轮数，完成行观测字段）
    loop {
        // 预检（短锁）：复用 resident_needs_reload 判定口径（与失配分支同源，含
        // 置脏 (-1,-1) 强制重装/空行集自愈两形态）。G1-fix-C：槽=snap+生效戳，
        // 快照本体只读，conn 内锁嵌套（外→内同向短临界区）
        let needs = {
            let g = probe_lock(cell, PROBE_RESIDENT_FLAT);
            let conn = g.snap.conn.lock().unwrap_or_else(|e| e.into_inner());
            let cur = chunks_stamp(&conn);
            drop(conn);
            resident_needs_reload(g.stamp, cur, g.snap.rows().is_empty())
        };
        if !needs { return; }
        rounds += 1;
        let t0 = std::time::Instant::now();
        if let Some(ms) = std::env::var("ST_RESIDENT_RELOAD_DELAY_MS").ok()
            .and_then(|v| v.parse::<u64>().ok()) {
            std::thread::sleep(std::time::Duration::from_millis(ms));   // 测试桩：放大装载时长
        }
        // 锁外全量装载（完整新快照：行集+驻留分词+h8 簇表一次成型，无半成品暴露面）
        let built = Connection::open(&kernel_db())
            .map_err(|e| format!("kernel.db 打开失败（常驻后台重装）: {e}"))
            .and_then(|conn| FlatIndex::try_load(conn, None)
                .map_err(|(_, e)| format!("常驻后台重装装载失败: {e}")));
        match built {
            Ok(ix) => {
                use std::sync::atomic::Ordering::Relaxed;
                let (rows_n, st) = (ix.rows().len(), ix.stamp);
                let mut g = probe_lock(cell, PROBE_RESIDENT_FLAT);
                // G1-fix-C 原子换入：旧 Arc 由在途检索持有保活（引用计数），检索要么
                // 全旧要么全新，无撕裂（Arc 语义天然保证，原守卫保活注记的等价形态）
                *g = ResidentFlatSlot { snap: std::sync::Arc::new(ix), stamp: st };
                let load_ms = t0.elapsed().as_millis();
                RESIDENT_OBS.reload_ok.fetch_add(1, Relaxed);
                RESIDENT_OBS.reload_total_ms.fetch_add(load_ms as u64, Relaxed);
                let slow = load_ms > RESIDENT_RELOAD_SLOW_WARN_MS;
                if slow { RESIDENT_OBS.reload_slow.fetch_add(1, Relaxed); }
                // 完成行走 critical 直写（通道满不丢）；慢装载升 warn 并入文标记
                log_event_critical(if slow { "warn" } else { "info" }, "index", &format!(
                    "常驻 flat 索引后台重装完成 rows={} stamp=({},{}) build_ms={} rounds={}（检索侧 stale-serve 不排队{}）",
                    rows_n, st.0, st.1, load_ms, rounds,
                    if slow { "；慢装载超阈值" } else { "" }));
            }
            Err(e) => {
                RESIDENT_OBS.reload_fail.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                log_event("warn", "index", &format!("{e}（快照保持旧态，下轮信号重试）"));
                return;
            }
        }
        // 循环收敛：换入后预检复检——库戳又有变更（装载窗口内新写）则再来一轮
    }
}


// ═══ L2b①：启动索引预热（serve 的 warmup 线程 embed 段之后调用，ST_NO_INDEX_WARMUP
// 门控在调用方）——消解首条 hybrid 查询两大隐形成本：常驻 flat 首载 ~1s（load_ms）、
// KG 实体路首用 ~430ms（entity_scan_ms）。原第 3 步影子 HNSW 预建是冷启动 bootstrap，
// 影子实验退役随影子整体删除，预热自三件套收敛为两件。
//
// 锁纪律（红线）——G1-fix-C 起：flat_for_search 短锁取 Arc 快照即放，检索全程零持
// RESIDENT_FLAT；entity 车道 kg_top_entities 取 RESIDENT_KG（独立锁）。本函数两步
// 串行「拿锁→干活→释放」，任一时刻至多持一把常驻锁、绝不嵌套，与请求路径锁序无冲突。
// F2 起常驻重装同样不在 RESIDENT_FLAT 锁内（stale-serve：resident_reload_once 锁外
// 装载+短锁换入），本函数第 1 步 flat_for_search 预热只付首载/戳查询，绝不触发持锁重装。
// 每步 log_event("info","index-warmup") 带耗时；失败只 warn 不殉职（调用方整段
// catch_unwind 兜底，L2a 同款）。═══
pub(crate) fn index_warmup() {
    // 1) 常驻 flat 首载（RESIDENT_FLAT OnceLock 填充；Arc 快照即刻克隆后放锁）
    {
        let t0 = std::time::Instant::now();
        let res = flat_for_search(None);
        let ms = t0.elapsed().as_millis();
        match &res {
            Ok(_) => log_event("info", "index-warmup",
                &format!("常驻 flat 索引预热完成 {ms}ms")),
            Err(e) => log_event("warn", "index-warmup",
                &format!("常驻 flat 索引预热失败（首查惰性兜底）{ms}ms: {e}")),
        }
        drop(res);
    }
    // 2) KG 实体索引首载（实体车道同一触发入口：RESIDENT_KG.get_or_init）
    {
        let t1 = std::time::Instant::now();
        RESIDENT_KG.get_or_init(|| std::sync::Mutex::new(kg_index_load()));
        let ms = t1.elapsed().as_millis();
        log_event("info", "index-warmup", &format!("KG 实体索引预热完成 {ms}ms"));
    }
}



pub(crate) fn load_chunks(conn: &Connection) -> Vec<ChunkRow> {
    // 兼容入口（agent.rs bm25_top 素材路等）——装载失败降级
    // 空行集+warn，不再经装载链 expect panic；检索主路的 Err 上抛口径见 load_chunks_space。
    load_chunks_space(conn, None).unwrap_or_else(|e| {
        log_event("warn", "index", &format!("chunks 装载失败，降级空行集: {e}"));
        vec![]
    })
}

/// f32 路装载收敛为 Result——prepare/查询失败 Err 上抛，由
/// 检索调用链（FlatIndex:try_load→flat_for_search→do_hybrid_timed）降级空结果+warn，
/// 兑现 E2「检索路径自此零 panic」承诺（旧实现两处 .expect 就地清除）。
/// SQL 字面量与 管道四点静态检查测试（alias.rs r4a_pipeline_four_points_source_anchored）
/// 保持逐字一致。
pub(crate) fn load_chunks_space(conn: &Connection, space: Option<&str>) -> Result<Vec<ChunkRow>, String> {
    // space 过滤在召回前执行（None=不过滤，兼容旧调用）
    let mut stmt = match space {
        Some(_sp) => conn.prepare(
            "SELECT id,file,section,type,date,text,vector,alias_tokens FROM chunks WHERE space_id=?")
            .map_err(|e| format!("chunks(space) 查询 prepare 失败: {e}"))?,
        None => conn.prepare(
            "SELECT id,file,section,type,date,text,vector,alias_tokens FROM chunks")
            .map_err(|e| format!("chunks 查询 prepare 失败: {e}"))?,
    };
    let map_rows = |r: &rusqlite::Row| Ok(ChunkRow {
        id: r.get(0)?, file: r.get(1)?, section: r.get(2)?, ctype: r.get(3)?,
        date: r.get(4)?, text: r.get(5)?,
        vector: blob_to_vec(&r.get::<_, Vec<u8>>(6)?),
        vector_i8: None,
        alias: r.get(7)?,   // R4a：alias 源文本随行装载（词袋消费见 build_tokens）
    });
    let rows = match space {
        Some(sp) => stmt.query_map([sp], map_rows),
        None => stmt.query_map([], map_rows),
    }.map_err(|e| format!("chunks 查询执行失败: {e}"))?;
    Ok(rows.filter_map(row_ok).collect())
}

/// T2.1：i8 路装载——不取 f32 vector 列（载入税 80MB→20MB），量化 blob 进内存；
/// 重打分按候选 id 回查 f32（vector_scan 内完成）。
pub(crate) fn load_chunks_i8_space(conn: &Connection, space: Option<&str>) -> Vec<ChunkRow> {
    let sql = match space {
        Some(_) => "SELECT id,file,section,type,date,text,vector_i8,alias_tokens FROM chunks WHERE space_id=?",
        None => "SELECT id,file,section,type,date,text,vector_i8,alias_tokens FROM chunks",
    };
    let map_rows = |r: &rusqlite::Row| Ok(ChunkRow {
        id: r.get(0)?, file: r.get(1)?, section: r.get(2)?, ctype: r.get(3)?,
        date: r.get(4)?, text: r.get(5)?,
        vector: vec![],
        vector_i8: r.get::<_, Option<Vec<u8>>>(6)?,
        alias: r.get(7)?,   // R4a：alias 源文本随行装载（词袋消费见 build_tokens）
    });
    match conn.prepare(sql) {
        Ok(mut stmt) => match space {
            Some(sp) => stmt.query_map([sp], map_rows).map(|it| it.filter_map(row_ok).collect())
                .unwrap_or_default(),
            None => stmt.query_map([], map_rows).map(|it| it.filter_map(row_ok).collect())
                .unwrap_or_default(),
        },
        // 列不存在（旧库未迁移）→ 空结果由调用方降级 f32
        Err(_) => vec![],
    }
}

/// T2.1：i8 就绪度——列存在且无 NULL 行才切 i8（回填未完/旧库自动留 f32，保持原有行为过渡）
pub(crate) fn i8_ready(conn: &Connection, space: Option<&str>) -> bool {
    let sql = match space {
        Some(_) => "SELECT COUNT(*) FROM chunks WHERE vector_i8 IS NULL AND space_id=?",
        None => "SELECT COUNT(*) FROM chunks WHERE vector_i8 IS NULL",
    };
    let n: Option<i64> = conn.prepare(sql).ok().and_then(|mut st| match space {
        Some(sp) => st.query_row([sp], |r| r.get(0)).ok(),
        None => st.query_row([], |r| r.get(0)).ok(),
    });
    n == Some(0)
}
// ═══ ：常驻重装后台化（stale-serve）测试 ═══
// 覆盖面：失配双臂策略（defer/sync 兜底）、reload_once 收敛与幂等、churn 并发下快照
// 无撕裂、后台装载时长与检索延迟解耦（性能锚，ST_RESIDENT_RELOAD_DELAY_MS 桩）、
// notify 置脏防戳盲区。env 纪律：ST_HOME_TEST_LOCK 全程持有 + ST_HOME 钉临时目录
// + Drop 置脏清场（GEnv/retrieval 异步并发约束 同款）。
// 全局线程纪律：本模块【绝不】调用 resident_reload_spawn / 手动 set RESIDENT_RELOAD_TX
// OnceLock 进程级残留会把其他测试的失配分支从同步兜底翻成异步通知（套件级顺序
// 靠运气=禁止）；后台线程体经 resident_reload_once 同步直调覆盖，spawn 接线为
// serve 侧单点（原与影子 rearm 线程同构，该线程已随 影子退役删除）。
#[cfg(test)]
pub(crate) mod f2_resident_reload_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    /// 夹具：钉 ST_HOME=<tmp>/home + 持 ST_HOME_TEST_LOCK 全程；Drop 置脏常驻+
    /// 摘 ST_RESIDENT_RELOAD_DELAY_MS+清目录（防本库行/目录残留给后续测试）。
    pub(crate) struct F2Env {
        _g: std::sync::MutexGuard<'static, ()>,
        pub(crate) dir: std::path::PathBuf,
    }
    pub(crate) fn f2_fx(tag: &str) -> F2Env {
        let lock = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_f2_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        F2Env { _g: lock, dir }
    }
    impl Drop for F2Env {
        fn drop(&mut self) {
            // B1 起 resident 测试置脏纪律：防本库行残留给后续测试（flat_for_search
            // 失配分支会按后续测试自钉的 ST_HOME 重新装载自愈）
            resident_mark_reload();
            std::env::remove_var("ST_RESIDENT_RELOAD_DELAY_MS");
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// chunks 新 schema（g_seed 同款 DDL）+ 种子行（向量 [1,0] 全对齐，id=from..=to；
    /// 区间入参支持追加播种不撞 UNIQUE）。
    pub(crate) fn f2_seed(home: &std::path::Path, from: i64, to: i64) {
        let c = Connection::open(home.join("kernel.db")).unwrap();
        c.execute_batch(
            "CREATE TABLE IF NOT EXISTS chunks(id INTEGER PRIMARY KEY, file TEXT, section TEXT,
               type TEXT, date TEXT, text TEXT, vector BLOB, vector_i8 BLOB,
               origin TEXT NOT NULL DEFAULT 'python', alias_tokens TEXT NOT NULL DEFAULT '');")
            .unwrap();
        for i in from..=to {
            c.execute("INSERT INTO chunks(id,file,section,type,date,text,vector) \
                       VALUES(?,?,?,?,'2026-10-01',?,?)",
                rusqlite::params![i, format!("f2-seed-{i}.md"), "s", "doc",
                    format!("F2 种子块 {i} 号正文"), vec_to_blob(&[1.0f32, 0.0])]).unwrap();
        }
    }

    /// 快照内部一致性不变量（撕裂检测）：驻留分词/字段词袋与 rows 平行同长（旧
    /// 断连异常场景），行集 id 全落在种子全集 [1,32]（半成品行集检测），戳 COUNT 元落在
    /// 种子区间。注：不锚「stamp==行数」——F15 预计算戳/F16 先戳后数据本就存在毫秒级
    /// 窗口使快照戳落后于自身行集（既有如实语义），精确相等只在收敛终态断言。
    /// G1-fix-C：戳取 eff_stamp（槽位生效戳=检索消费面口径，与旧守卫 g.stamp 逐位一致）。
    pub(crate) fn assert_snapshot_consistent(handle: &IdxHandle, ctx: &str) {
        assert_eq!(handle.docs_tok.len(), handle.rows.len(),
            "{ctx}: docs_tok 与 rows 平行向量失配（快照撕裂）");
        assert_eq!(handle.docs_field_tok.len(), handle.rows.len(),
            "{ctx}: docs_field_tok 与 rows 平行向量失配（快照撕裂）");
        assert!(handle.rows.iter().all(|r| r.id >= 1 && r.id <= 32),
            "{ctx}: 行集出现种子全集 [1,32] 之外的 id（半成品快照）");
        let st = handle.eff_stamp();
        assert!(st.0 >= 2 && st.0 <= 32,
            "{ctx}: 戳 COUNT 元须落在 [2,32] 种子区间: {}", st.0);
    }

    /// 常驻快照整体换入为「当前 ST_HOME 库」的干净装载（行集/戳/连接同源自当前库）。
    /// 不走 flat_for_search 失配重装收敛：F15 预计算口径会把【重装前旧快照连接】上读到
    /// 的戳赋给新快照——他测残留快照的连接指向他测库时（仅测试进程可能），该戳与本次
    /// 装载行集跨库错配；测试夹具直接整体换入规避（生产新旧连接同库，无此形态）。
    /// 顺带预热 jieba（FlatIndex:load→build_tokens），perf 锚的计时窗不含冷启动。
    pub(crate) fn f2_init_resident() {
        RESIDENT_FLAT.get_or_init(|| {
            std::sync::Mutex::new(ResidentFlatSlot {
                snap: std::sync::Arc::new(FlatIndex::empty(flat_placeholder_conn())),
                stamp: (-1, -1),
            })
        });
        let ix = FlatIndex::load(Connection::open(kernel_db()).unwrap(), None);
        let st = ix.stamp;
        *RESIDENT_FLAT.get().unwrap().lock().unwrap_or_else(|e| e.into_inner()) =
            ResidentFlatSlot { snap: std::sync::Arc::new(ix), stamp: st };
    }

    // ── 1. 失配双臂策略：后台线程在岗=defer（旧快照原样），不在岗=同步重装兜底 ──
    // G1-fix-C 机械适配：defer 臂经 resident_mismatch_defer_arm（槽位借引用直调，语义
    // 不降级：槽位 stamp/行集不动 + 旧 Arc 直返）；conn 为快照内方法级 Mutex。
    #[test]
    fn f2_mismatch_policy_defers_when_background_thread_live() {
        let e = f2_fx("defer");
        f2_seed(&e.dir, 1, 2);
        f2_init_resident();
        // 库加一行 → 戳 (2,2)→(3,3) 失配；tx_live=true 臂：通知+旧快照原样（stale-serve 核心）
        f2_seed(&e.dir, 3, 3);
        let g = RESIDENT_FLAT.get().unwrap().lock().unwrap_or_else(|e| e.into_inner());
        let cur = chunks_stamp(&g.snap.conn.lock().unwrap_or_else(|er| er.into_inner()));
        assert_eq!(cur, (3, 3), "前置：库戳须 (3,3)");
        let handle = resident_mismatch_defer_arm(&g);
        assert_eq!(handle.eff_stamp(), (2, 2), "defer 臂返回旧快照旧戳（stale-serve 直返）");
        drop(handle);
        assert_eq!(g.stamp, (2, 2), "defer 臂不得动快照（旧戳原样）");
        assert_eq!(g.snap.rows().len(), 2, "defer 臂不得动快照（旧行集原样，重装归后台）");
    }

    #[test]
    fn f2_mismatch_policy_sync_reloads_when_thread_absent() {
        let e = f2_fx("syncfb");
        f2_seed(&e.dir, 1, 2);
        f2_init_resident();
        f2_seed(&e.dir, 3, 3);
        // G1-fix-C 机械适配：sync 兜底臂经 flat_for_search_with_tx(None, false) 端到端
        // 直驱（锁外装载+短锁换入+新 Arc 直返——旧行为原样，锚力不降反升：覆盖换入面）
        let handle = flat_for_search_with_tx(None, false).expect("sync 兜底臂不得 Err");
        assert_eq!(handle.eff_stamp(), (3, 3), "兜底臂须同步重装到新戳（旧行为，测试确定性依赖）");
        assert_eq!(handle.rows().len(), 3, "兜底臂须同步重装到新行集");
        let g = RESIDENT_FLAT.get().unwrap().lock().unwrap_or_else(|er| er.into_inner());
        assert_eq!(g.stamp, (3, 3), "兜底臂换入后槽位戳须收敛到新戳");
        assert!(std::sync::Arc::ptr_eq(&g.snap, match &handle { IdxHandle::Resident(s, _) => s, _ => panic!("须 Resident") }),
            "兜底臂返回的 Arc 与槽位换入的是同一新快照");
    }

    // ── 2. reload_once 收敛与幂等（后台线程体直调）──
    // G1-fix-C 机械适配：行集消费经槽位 snap（快照本体只读），戳仍为槽位生效戳（语义不变）
    #[test]
    fn f2_reload_once_converges_then_idempotent() {
        let e = f2_fx("once");
        f2_seed(&e.dir, 1, 2);
        f2_init_resident();
        f2_seed(&e.dir, 3, 5);   // 库戳 (2,2)→(5,5)
        // 3 轮有界重试——未持 ST_HOME_TEST_LOCK 的并行方 notify 置脏/
        // 检索 sync 换入「外来快照」落在窗口内会闪断言（r4a 同型，F4 全量实测过一例
        // 闪红）；重试前重驱 reload_once 幂等收敛，真回归持续失配跨轮必红
        let mut ok = false;
        for _ in 0..3 {
            resident_reload_once();
            let g = RESIDENT_FLAT.get().unwrap().lock().unwrap_or_else(|er| er.into_inner());
            if g.stamp == (5, 5) && g.snap.rows().len() == 5
                && g.snap.rows().iter().all(|r| r.text.contains("F2 种子块")) { ok = true; break; }
        }
        assert!(ok, "reload_once 后快照须收敛到库戳 (5,5) 且行集完整且来自当前库");
        // 幂等：已新鲜再调 = 预检早退，零重建零漂移
        resident_reload_once();
        let g = RESIDENT_FLAT.get().unwrap().lock().unwrap_or_else(|er| er.into_inner());
        assert_eq!(g.stamp, (5, 5), "幂等轮不得动已新鲜快照");
    }

    // ── 3. churn 并发一致性：写线程+后台重装线程+检索线程并发，快照无撕裂 ──
    #[test]
    fn f2_churn_concurrent_search_never_sees_torn_snapshot() {
        let e = f2_fx("churn");
        f2_seed(&e.dir, 1, 2);
        f2_init_resident();
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let done_w = done.clone();
        // 写线程：连续 30 行插入（模拟 churn 语料变更流）
        let writer = std::thread::spawn(move || {
            let c = Connection::open(kernel_db()).unwrap();
            for i in 3..=32 {
                c.execute("INSERT INTO chunks(id,file,section,type,date,text,vector) \
                           VALUES(?,?,?,?,'2026-10-01',?,?)",
                    rusqlite::params![i, format!("f2-churn-{i}.md"), "s", "doc",
                        format!("F2 churn 块 {i}"), vec_to_blob(&[1.0f32, 0.0])]).unwrap();
            }
            done_w.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        // 后台重装线程：写期间持续收敛（resident_reload_once 即生产线程体；2ms 间隔
        // 防「已新鲜瞬返」态的空转占核）
        let done_b = done.clone();
        let builder = std::thread::spawn(move || {
            while !done_b.load(std::sync::atomic::Ordering::SeqCst) {
                resident_reload_once();
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            resident_reload_once();   // 终局收敛
        });
        // 检索线程 ×2：每次取得的快照必须内部一致（旧或新完整态，无撕裂）
        let mut searchers = Vec::new();
        for sn in 0..2 {
            searchers.push(std::thread::spawn(move || {
                for k in 0..60 {
                    let handle = flat_for_search(None).expect("churn 期检索不得 Err");
                    assert_snapshot_consistent(&handle,
                        &format!("searcher{sn} 第{k} 轮"));
                    drop(handle);
                }
            }));
        }
        for h in searchers { h.join().unwrap(); }
        writer.join().unwrap();
        builder.join().unwrap();
        // 3 轮有界重试（同①口径——并行方置脏干扰闪红防护）
        let mut ok = false;
        for _ in 0..3 {
            resident_reload_once();   // 收口：写毕必收敛
            let g = RESIDENT_FLAT.get().unwrap().lock().unwrap_or_else(|e| e.into_inner());
            if g.stamp == (32, 32) && g.snap.rows().len() == 32 { ok = true; break; }
        }
        assert!(ok, "churn 结束后快照须收敛到终态戳 (32,32) 且行集 32");
    }

    // ── 4. 性能锚：后台装载时长（桩 1200ms）与检索延迟解耦——不再串行排队 ──
    #[test]
    fn f2_background_build_duration_does_not_block_search_latency() {
        let e = f2_fx("perf");
        f2_seed(&e.dir, 1, 2);
        f2_init_resident();
        f2_seed(&e.dir, 3, 3);   // 制造失配 → 后台重装任务
        std::env::set_var("ST_RESIDENT_RELOAD_DELAY_MS", "1200");
        let builder = std::thread::spawn(resident_reload_once);
        // 修锚：经 with_tx 缝显式走 defer 臂（测试进程 TX 恒未 set，旧写法
        // flat_for_search 实走 sync 兜底臂，1200ms 桩不被消费、「必红」承诺虚假）。
        // 装载窗（桩 1200ms）内连续检索：①延迟与装载时长解耦（≤600ms）②每次拿旧
        // 快照（stamp (1,2)，stale-serve 语义）——若回退「持锁同步重装」形态，首查
        // 即同步换新戳，旧快照断言必红（双锚）
        let mut max_ms = 0u128;
        for _ in 0..5 {
            let t0 = std::time::Instant::now();
            let handle = flat_for_search_with_tx(None, true).expect("重装窗内检索不得 Err");
            max_ms = max_ms.max(t0.elapsed().as_millis());
            assert_snapshot_consistent(&handle, "重装窗内检索");
            drop(handle);
            let g = RESIDENT_FLAT.get().unwrap().lock().unwrap_or_else(|e| e.into_inner());
            assert_eq!(g.stamp, (2, 2), "装载窗内快照必须保持旧态（defer 臂不重装）");
        }
        builder.join().unwrap();
        assert!(max_ms < 600, "重装装载窗（桩 1200ms）内检索 max={max_ms}ms——检索延迟不得随装载时长线性放大");
        let g = RESIDENT_FLAT.get().unwrap().lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(g.stamp, (3, 3), "后台重装完成后快照须收敛");
    }

    // ── 5. notify 置脏防戳盲区：COUNT/MAX 双不变的重灌也必触发后台重装 ──
    #[test]
    fn f2_notify_marks_dirty_so_stamp_blind_reingest_still_reloads() {
        let e = f2_fx("dirty");
        f2_seed(&e.dir, 1, 2);
        f2_init_resident();
        {
            let c = Connection::open(kernel_db()).unwrap();
            // 同 id 重灌（id=2 DELETE+原 id 重 INSERT）：COUNT/MAX 不变=戳盲区
            c.execute("DELETE FROM chunks WHERE id=2", []).unwrap();
            c.execute("INSERT INTO chunks(id,file,section,type,date,text,vector) \
                       VALUES(2,'f2-seed-2.md','s','doc','2026-10-01','F2 重灌改写正文',?)",
                rusqlite::params![vec_to_blob(&[1.0f32, 0.0])]).unwrap();
        }
        {
            let conn = Connection::open(kernel_db()).unwrap();
            resident_notify_file(&conn, "f2-seed-2.md");
        }
        // 3 轮有界重试——外来 flat_for_search（未持锁测试方）sync 重装会
        // 把脏戳换走，重 notify 一次即恢复置脏；真置脏缺失跨轮必红
        let mut dirty = false;
        for _ in 0..3 {
            let g = RESIDENT_FLAT.get().unwrap().lock().unwrap_or_else(|e| e.into_inner());
            if g.stamp == (-1, -1) { dirty = true; break; }
            drop(g);
            let conn = Connection::open(kernel_db()).unwrap();
            resident_notify_file(&conn, "f2-seed-2.md");
        }
        assert!(dirty, "notify 须置脏（防戳盲区：同 id 重灌 COUNT/MAX 不变）");
        resident_reload_once();
        let g = RESIDENT_FLAT.get().unwrap().lock().unwrap_or_else(|e| e.into_inner());
        let row2 = g.snap.rows().iter().find(|r| r.id == 2).expect("id=2 行须在快照");
        assert_eq!(row2.text, "F2 重灌改写正文", "置脏后的后台重装须看到重灌新文本");
    }
}


// ═══ 常驻重装完成-后-合帧去抖测试 ═══
// 覆盖面：首装直通（首信号立即装，去抖只约束完成-后变化）、静默窗内多次变化并为一次
// 重装（单一 deadline、窗内再变只重启静默窗）、陈旧上限到期强制重装（连变不止不无限
// 推迟，最坏陈旧度=上限锚定最早变更）、双档全关直通、env 旋钮缺省/覆盖/坏值回退、
// 等待驱动环真实时钟行为（亚秒档连发合并 + 单变化真实延迟起装）。
// 纪律：①纯状态机测试 Instant 全注入、零真实睡眠零全局读（observe_n 纯核）；②等待
// 驱动环测试用本地 sync_channel 直驱 resident_reload_gate_wait——绝不 spawn 全局重装
// 线程/手动 set RESIDENT_RELOAD_TX（f2 模块同款纪律），信号源走生产同路
// resident_reload_notify（源头计数+本地通道）；③notify 序号计数器是进程级全局——
// 真实时钟两测全程持 ST_HOME_TEST_LOCK 围栏外噪，合并数断言留噪音容差（纯状态机测
// 精确计数由 observe_n 隔离保证）。
#[cfg(test)]
pub(crate) mod f2b_reload_debounce_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;
    use std::time::Duration;

    /// 构造「已完成一轮重装」的闸（last_swap 落位——去抖自此生效，首装直通态结束）
    fn gate_with_round(min: Duration, max: Duration) -> ResidentReloadGate {
        let mut g = ResidentReloadGate::with_durations(min, max);
        let t0 = std::time::Instant::now();
        g.observe_n(1, t0);
        let _ = g.fire(t0);
        g.on_swapped(t0);
        g
    }

    // ── 1. 首装立即：本线程尚无完成轮（last_swap=None）时首信号直通，不进去抖等待 ──
    #[test]
    fn f2b_first_reload_passes_through_without_debounce() {
        let mut g = ResidentReloadGate::with_durations(Duration::from_secs(300), Duration::from_secs(600));
        let t0 = std::time::Instant::now();
        g.observe_n(2, t0);   // boot 后首批变更信号
        assert!(matches!(g.ready_at(t0), GateDecision::Immediate),
            "首装须直通立即装（去抖只约束完成-后变化），实得 {:?}", g.ready_at(t0));
        let (merged, _) = g.fire(t0);
        assert_eq!(merged, 2, "直通轮合并数如实统计");
        g.on_swapped(t0);
        // 完成轮之后：再有变化须进去抖窗（静默窗未满=Wait，不再直通）
        g.observe_n(1, t0 + Duration::from_secs(1));
        assert!(matches!(g.ready_at(t0 + Duration::from_secs(1)), GateDecision::Wait(_, "静默窗")),
            "完成轮后变化须去抖（静默窗 300s 未满）");
    }

    // ── 2. 合帧去抖：窗内多次变化只算一次重装；再变只重启静默窗，上限锚定最早变更 ──
    #[test]
    fn f2b_window_changes_coalesce_into_single_reload() {
        let mut g = gate_with_round(Duration::from_secs(300), Duration::from_secs(600));
        let t0 = std::time::Instant::now();
        g.observe_n(1, t0);   // 最早变更（陈旧上限锚点）
        match g.ready_at(t0) {
            GateDecision::Wait(at, "静默窗") => assert_eq!(at, t0 + Duration::from_secs(300)),
            other => panic!("首变化后须 Wait(静默窗@300s)，实得 {other:?}"),
        }
        g.observe_n(1, t0 + Duration::from_secs(200));   // 窗内再变：只刷新目标
        match g.ready_at(t0 + Duration::from_secs(200)) {
            GateDecision::Wait(at, "静默窗") => assert_eq!(at, t0 + Duration::from_secs(500),
                "窗内再变须重启静默窗（200s+300s），不得提前放行"),
            other => panic!("实得 {other:?}"),
        }
        g.observe_n(1, t0 + Duration::from_secs(350));
        match g.ready_at(t0 + Duration::from_secs(350)) {
            GateDecision::Wait(at, "陈旧上限") => assert_eq!(at, t0 + Duration::from_secs(600),
                "静默窗重启越过上限时，期限须收口到上限（最早变更+600s）"),
            other => panic!("实得 {other:?}"),
        }
        assert!(matches!(g.ready_at(t0 + Duration::from_secs(599)), GateDecision::Wait(_, _)),
            "上限未满不得放行");
        match g.ready_at(t0 + Duration::from_secs(600)) {
            GateDecision::Fire("陈旧上限") => {}
            other => panic!("上限到期须强制重装，实得 {other:?}"),
        }
        let (merged, waited) = g.fire(t0 + Duration::from_secs(600));
        assert_eq!(merged, 3, "三次变化须并为一次重装");
        assert_eq!(waited, Duration::from_secs(600), "等待时长自最早变更起算（上限界）");
        // 起装后窗复位：窗空即直通（下一轮变化重新开窗）
        assert!(matches!(g.ready_at(t0 + Duration::from_secs(600)), GateDecision::Immediate));
    }

    // ── 3. 静默窗正常放行：单变化等满静默窗起装一次（无续信号不合并、不靠上限）──
    #[test]
    fn f2b_quiet_window_single_change_fires_once_at_quiet() {
        let mut g = gate_with_round(Duration::from_secs(300), Duration::from_secs(600));
        let t0 = std::time::Instant::now();
        g.observe_n(1, t0 + Duration::from_secs(10));
        assert!(matches!(g.ready_at(t0 + Duration::from_secs(10)), GateDecision::Wait(_, "静默窗")));
        assert!(matches!(g.ready_at(t0 + Duration::from_secs(309)), GateDecision::Wait(_, "静默窗")),
            "静默窗未满不得放行");
        match g.ready_at(t0 + Duration::from_secs(310)) {
            GateDecision::Fire("静默窗") => {}
            other => panic!("静默窗满须起装（先于上限 610s），实得 {other:?}"),
        }
        let (merged, waited) = g.fire(t0 + Duration::from_secs(310));
        assert_eq!(merged, 1, "单变化无合并（合并数=信号数）");
        assert_eq!(waited, Duration::from_secs(300), "等待=静默窗全长");
    }

    // ── 4. 最坏陈旧度有界：连变不止（静默窗永不满）由上限强制，期限恒锚最早变更 ──
    #[test]
    fn f2b_stale_cap_bounds_worst_case_under_continuous_changes() {
        let mut g = gate_with_round(Duration::from_secs(300), Duration::from_secs(600));
        let t0 = std::time::Instant::now();
        // 连发流态：每 100s 一次变化（<300s 静默窗→静默窗被持续重启）
        for k in 0..6u64 {
            let t = t0 + Duration::from_secs(k * 100);
            g.observe_n(1, t);
            match g.ready_at(t) {
                GateDecision::Wait(at, _) => assert!(at <= t0 + Duration::from_secs(600),
                    "第{k}变后期限不得越过上限（最早变更+600s，最坏陈旧度有界；早期静默期限较小属正常）"),
                other => panic!("连变中途不得放行，实得 {other:?}"),
            }
        }
        // 静默窗被持续重启越过上限后（末变 t=500 → 静默 800 > 600），期限恒收口到上限
        match g.ready_at(t0 + Duration::from_secs(599)) {
            GateDecision::Wait(at, "陈旧上限") => assert_eq!(at, t0 + Duration::from_secs(600),
                "上限接管后期限恒锚最早变更+600s（不随新变化无限推迟）"),
            other => panic!("实得 {other:?}"),
        }
        match g.ready_at(t0 + Duration::from_secs(600)) {
            GateDecision::Fire("陈旧上限") => {}
            other => panic!("上限到期必装（不能无限推迟），实得 {other:?}"),
        }
        let (merged, waited) = g.fire(t0 + Duration::from_secs(600));
        assert_eq!(merged, 6, "连发 6 变并为一次重装");
        assert_eq!(waited, Duration::from_secs(600), "最坏陈旧度=上限（600s）");
    }

    // ── 5. 双档全关（两 env 皆 0）=去抖关：变化立即放行 ──
    #[test]
    fn f2b_both_intervals_zero_disables_debounce() {
        let mut g = gate_with_round(Duration::ZERO, Duration::ZERO);
        let t0 = std::time::Instant::now();
        g.observe_n(1, t0);
        assert!(matches!(g.ready_at(t0), GateDecision::Immediate),
            "双档 0=去抖关（回退每信号一装旧行为）");
    }

    // ── 6. env 旋钮：缺省 300s/600s、覆盖生效、坏值回退缺省（进程级 env——持测试锁）──
    #[test]
    fn f2b_env_knob_defaults_override_and_bad_value() {
        let _lock = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        std::env::remove_var("ST_RESIDENT_RELOAD_MIN_INTERVAL_SECS");
        std::env::remove_var("ST_RESIDENT_RELOAD_MAX_STALE_SECS");
        assert_eq!(ResidentReloadGate::from_env().intervals(),
            (Duration::from_secs(300), Duration::from_secs(600)), "缺省静默窗 300s/上限 600s");
        std::env::set_var("ST_RESIDENT_RELOAD_MIN_INTERVAL_SECS", "5");
        std::env::set_var("ST_RESIDENT_RELOAD_MAX_STALE_SECS", "9");
        assert_eq!(ResidentReloadGate::from_env().intervals(),
            (Duration::from_secs(5), Duration::from_secs(9)), "ST_ 覆盖生效");
        std::env::set_var("ST_RESIDENT_RELOAD_MIN_INTERVAL_SECS", "abc");
        std::env::set_var("ST_RESIDENT_RELOAD_MAX_STALE_SECS", "-3");
        assert_eq!(ResidentReloadGate::from_env().intervals(),
            (Duration::from_secs(300), Duration::from_secs(600)), "坏值回退缺省");
        std::env::remove_var("ST_RESIDENT_RELOAD_MIN_INTERVAL_SECS");
        std::env::remove_var("ST_RESIDENT_RELOAD_MAX_STALE_SECS");
    }

    // ── 7. 等待驱动环真实时钟（亚秒档 250ms/500ms，本地通道直驱）：连发流恰一次起装
    // 且被上限兜住；单变化真实延迟到静默窗满才起装（去抖确实推迟而非直通）──
    #[test]
    fn f2b_thread_wait_loop_coalesces_burst_and_delays_single_change() {
        let _lock = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (tx, rx) = std::sync::mpsc::sync_channel::<()>(1);
        let mut gate = ResidentReloadGate::with_durations(
            Duration::from_millis(250), Duration::from_millis(500));
        let t0 = std::time::Instant::now();
        gate.observe_n(1, t0);
        let _ = gate.fire(t0);
        gate.on_swapped(t0);   // 已有完成轮→去抖生效
        // 驱动一：连发流（每 60ms 一信号 ×12，总窗 720ms > 上限 500ms）——信号源走生产
        // 同路 resident_reload_notify（源头计数）+本地通道（唤醒）；发送用 try_send（满
        // 则丢弃）与生产容量 1 通道同语义——阻塞 send 在驱动环到期退出后无消费者必挂死。
        // 先同步预发首信号再起 sender：生产线程体是 recv 先行（信号必已在通道）+notify
        // 先计数后发送，直调驱动环须复刻该形态，否则入口 observe 见零新信号=窗未开即直通
        let _ = tx.send(());
        resident_reload_notify();
        let txw = tx.clone();
        let sender = std::thread::spawn(move || {
            for _ in 0..12 {
                resident_reload_notify();
                let _ = txw.try_send(());
                std::thread::sleep(Duration::from_millis(60));
            }
        });
        let d1 = resident_reload_gate_wait(&rx, &mut gate);
        sender.join().unwrap();
        let (debounced, merged, waited, _reason) = d1.expect("通道不得断开");
        assert!(debounced, "连发流须经去抖窗（非每信号一装）");
        assert!(merged >= 2, "连发信号须合并为一次起装（实得 {merged}）");
        assert!(waited >= Duration::from_millis(350) && waited <= Duration::from_millis(2500),
            "连发流等待须被上限（500ms）兜住（不无限推迟）：实得 {waited:?}");
        gate.on_swapped(std::time::Instant::now());   // 起装完成记账（join 后执行，吸收尾信号）
        // 驱动二：单变化后无续信号——须真实等满静默窗（~250ms）才起装；deadline 后可能
        // 有通道残留信号（生产线程归下轮消费，测试排水隔离场景）
        while rx.try_recv().is_ok() {}
        let _ = tx.send(());
        resident_reload_notify();
        let d2 = resident_reload_gate_wait(&rx, &mut gate);
        let (debounced2, merged2, waited2, _reason2) = d2.expect("通道不得断开");
        assert!(debounced2, "单变化须经去抖窗（完成轮后不再直通）");
        assert!(merged2 >= 1, "起装须消费窗内信号");
        assert!(waited2 >= Duration::from_millis(200),
            "去抖须真实延迟起装（静默窗 250ms，非直通）：实得 {waited2:?}");
        assert!(waited2 <= Duration::from_millis(1500),
            "无续信号时静默窗满即放行（200ms 下限、1500ms 容差）：实得 {waited2:?}");
    }
}


// ═══ G1-fix-C【终态】测试（，故障排查
// 长期项收口）：检索全程零持 RESIDENT_FLAT 锚 ═══
// 覆盖面：churn 注入（写线程连续变更 + 桩放大后台装载 800ms）下并发检索循环 +
// 重装循环 + lock-probe 高频采样——RESIDENT_FLAT 槽位全程无 ≥50ms 持有（终态锚，
// 对照 G1 异常场景：守卫贯穿+锁内嵌入等待会把 probe held_ms 顶到秒级）；快照无撕裂
// 照 F2 先例（f2_churn）。非空转证据：reload_ok 计数增量锚 churn 真实发生（防采样
// 全空导致断言空转通过）。
// 纪律：同 f2 模块——ST_HOME_TEST_LOCK 全程 + f2_fx 夹具；【绝不】spawn 全局后台
// 线程/手动 set RESIDENT_RELOAD_TX（重装线程体同步直调、检索经 with_tx 缝显式走
// defer 臂=serve 默认部署形态，f2 perf 测试同款修锚口径）。
#[cfg(test)]
pub(crate) mod g1c_zero_lock_tests {
    use super::*;
    use super::f2_resident_reload_tests::{f2_fx, f2_seed, f2_init_resident, assert_snapshot_consistent};
    use crate::util::{probe_read, PROBE_RESIDENT_FLAT};
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};

    /// 终态锚：churn 注入下并发检索全程零持锁（try_lock 结构断言 + probe held_ms < 180ms）+ 快照无撕裂。
    /// 形态对照：旧守卫贯穿形态下本测必红——检索线程模拟检索工作含 250ms 等待窗
    ///（G1 嵌入等待窗的缩比），守卫存续期覆盖该窗 → try_lock 必失败且 watcher 必采到 ≥250ms held_ms；
    /// 阈值 180ms 严格小于 250ms 等待窗，同时留足共享 CI 机 70–100ms 调度抢占余量。
    #[test]
    fn g1c_concurrent_search_holds_no_resident_flat_lock_during_churn() {
        let e = f2_fx("g1c");
        f2_seed(&e.dir, 1, 2);
        f2_init_resident();
        std::env::set_var("ST_RESIDENT_RELOAD_DELAY_MS", "800");   // 桩放大装载窗
        let done = std::sync::Arc::new(AtomicBool::new(false));
        let reload_d = RESIDENT_OBS.reload_ok.load(SeqCst);
        // 写线程：10 行 ×40ms 间隔（churn 窗 ~400ms，多轮戳变更）
        let done_w = done.clone();
        let writer = std::thread::spawn(move || {
            let c = Connection::open(kernel_db()).unwrap();
            for i in 3..=12 {
                c.execute("INSERT INTO chunks(id,file,section,type,date,text,vector) \
                           VALUES(?,?,?,?,'2026-10-01',?,?)",
                    rusqlite::params![i, format!("f2-g1c-{i}.md"), "s", "doc",
                        format!("F2 g1c 块 {i}"), vec_to_blob(&[1.0f32, 0.0])]).unwrap();
                std::thread::sleep(std::time::Duration::from_millis(40));
            }
            done_w.store(true, SeqCst);
        });
        // 重装线程（生产线程体直调）：写期间持续收敛
        let done_b = done.clone();
        let reloader = std::thread::spawn(move || {
            while !done_b.load(SeqCst) {
                resident_reload_once();
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            resident_reload_once();   // 终局收敛
        });
        // watcher 线程：2ms 间隔高频采样 lock-probe 槽（held>180ms 必被采中——采样距
        // 远小于阈值），记录全程最大 held_ms
        let done_p = done.clone();
        let max_held = std::sync::Arc::new(AtomicU64::new(0));
        let max_held_w = max_held.clone();
        let watcher = std::thread::spawn(move || {
            while !done_p.load(SeqCst) {
                let (_, held) = probe_read(PROBE_RESIDENT_FLAT);
                max_held_w.fetch_max(held, SeqCst);
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
        });
        // Keep strict `max_held_ms < wait_ms` invariant while giving shared CI VMs
        // enough scheduler-preemption headroom under 1,700+ parallel unit tests.
        let (wait_ms, max_held_ms) = if std::env::var_os("CI").is_some() {
            (600_u64, 450_u64)
        } else {
            (250_u64, 180_u64)
        };
        // 检索线程 ×2：defer 臂（serve 默认部署形态）循环取快照——每轮含 text_scan +
        // wait_ms 等待窗（模拟嵌入等待：旧形态此处全程持守卫 → try_lock 必失败且 held_ms ≥wait_ms）
        let unlocked_checks = std::sync::Arc::new(AtomicU64::new(0));
        let mut searchers = Vec::new();
        for sn in 0..2 {
            let done_s = done.clone();
            let rounds = std::sync::Arc::new(AtomicU64::new(0));
            let rounds_s = rounds.clone();
            let unlocked_s = unlocked_checks.clone();
            searchers.push(std::thread::spawn(move || {
                while !done_s.load(SeqCst) {
                    let handle = flat_for_search_with_tx(None, true).expect("churn 期检索不得 Err");
                    // Deterministic structural check: holding `handle` must not hold RESIDENT_FLAT.
                    if let Some(m) = RESIDENT_FLAT.get() {
                        if let Ok(g) = m.try_lock() {
                            drop(g);
                            unlocked_s.fetch_add(1, SeqCst);
                        }
                    }
                    assert_snapshot_consistent(&handle, &format!("g1c searcher{sn}"));
                    let _lane = handle.text_scan("F2 种子块", 5, None);   // 检索工作（快照上）
                    std::thread::sleep(std::time::Duration::from_millis(wait_ms));   // 等待窗缩比
                    drop(handle);
                    rounds_s.fetch_add(1, SeqCst);
                }
                rounds_s.load(SeqCst)
            }));
        }
        for h in searchers { assert!(h.join().unwrap() > 0, "检索线程须真实循环（非空转）"); }
        writer.join().unwrap();
        reloader.join().unwrap();
        watcher.join().unwrap();
        // 结构锚：持守检索快照期间必须能无阻塞取得 RESIDENT_FLAT（旧守卫贯穿形态必为 0）
        assert!(
            unlocked_checks.load(SeqCst) > 0,
            "持守检索快照 handle 期间 try_lock(RESIDENT_FLAT) 从未成功——检索零持锁终态被破坏"
        );
        // 终态锚①：churn 全程 probe 观测面无 ≥max_held_ms 持有（严格小于 wait_ms 模拟等待窗）
        let held = max_held.load(SeqCst);
        println!("g1c 实测 RESIDENT_FLAT 全程最大持有 {held}ms（阈值 {max_held_ms}ms，模拟等待窗 {wait_ms}ms；G1 事故形态秒级）");
        assert!(
            held < max_held_ms,
            "churn 注入下 RESIDENT_FLAT 最大持有 {held}ms ≥{max_held_ms}ms——\
            检索零持锁终态被破坏（守卫贯穿/锁内阻塞点回潮）"
        );
        // 非空转证据：churn 真实发生（后台重装 ≥1 轮成功；桩 800ms 下写窗 400ms 至少
        // 触发信号，装载完成计 reload_ok）
        assert!(RESIDENT_OBS.reload_ok.load(SeqCst) > reload_d,
            "churn 期后台重装须真实发生（reload_ok 增量锚，防断言空转）");
        // 终态锚②（收敛）：写毕快照收敛到终态戳 (12,12)（3 轮有界重试防并行方置脏闪红）
        let mut ok = false;
        for _ in 0..3 {
            resident_reload_once();
            let g = RESIDENT_FLAT.get().unwrap().lock().unwrap_or_else(|er| er.into_inner());
            if g.stamp == (12, 12) && g.snap.rows().len() == 12 { ok = true; break; }
        }
        assert!(ok, "churn 结束后快照须收敛到终态戳 (12,12) 且行集 12");
    }
}


// ═══ F4测试（退役清账后驻留面：常驻重装观测桶 + 诊断面 obs 键）═══
// 原 f4_obs_tests 四测拆账：skip 落痕/计数分桶两测为影子专属随影子实验删除；
// reload 完成行观测与 shadow-report obs 键两测为 /诊断面契约，随 RESIDENT_OBS
// 迁驻本文件（断言零漂移；skip 段键随影子退役不再存在）。
#[cfg(test)]
pub(crate) mod f4_resident_obs_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;
    use std::sync::atomic::Ordering::Relaxed;

    // ── 3. reload 完成行字段（戳/耗时/行数/轮次）+ critical 通道落盘 + 失败桶 ──
    // f2_fx 同款环境纪律：ST_HOME_TEST_LOCK 长持 + ST_HOME 钉临时目录 + 收尾置脏清场。
    #[test]
    fn f4_reload_completion_line_fields_observed() {
        let lock = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_f4_reload_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        crate::log::log_path_override_set(
            Some(dir.join("logs/kernel.log").to_str().unwrap().to_string()));
        // 种子 chunks（f2_seed 同款 DDL，3 行）
        let c = Connection::open(dir.join("kernel.db")).unwrap();
        c.execute_batch(
            "CREATE TABLE IF NOT EXISTS chunks(id INTEGER PRIMARY KEY, file TEXT, section TEXT,
               type TEXT, date TEXT, text TEXT, vector BLOB, vector_i8 BLOB,
               origin TEXT NOT NULL DEFAULT 'python', alias_tokens TEXT NOT NULL DEFAULT '');")
            .unwrap();
        for i in 1..=3 {
            c.execute("INSERT INTO chunks(id,file,section,type,date,text,vector) \
                       VALUES(?,?,?,?,'2026-10-01',?,?)",
                rusqlite::params![i, format!("f4-seed-{i}.md"), "s", "doc",
                    format!("F4 种子块 {i} 号正文"), vec_to_blob(&[1.0f32, 0.0])]).unwrap();
        }
        drop(c);
        RESIDENT_FLAT.get_or_init(|| std::sync::Mutex::new(ResidentFlatSlot {
            snap: std::sync::Arc::new(FlatIndex::empty(flat_placeholder_conn())), stamp: (-1, -1) }));

        // 成功轮：完成行四字段齐全 + reload_ok/total_ms 桶累加
        let ok0 = RESIDENT_OBS.reload_ok.load(Relaxed);
        let ms0 = RESIDENT_OBS.reload_total_ms.load(Relaxed);
        resident_reload_once();
        {
            let g = RESIDENT_FLAT.get().unwrap().lock().unwrap_or_else(|e| e.into_inner());
            assert_eq!(g.snap.rows().len(), 3, "重装后行集收敛到本测种子");
        }
        assert_eq!(RESIDENT_OBS.reload_ok.load(Relaxed) - ok0, 1, "成功轮计 reload_ok 桶");
        assert!(RESIDENT_OBS.reload_total_ms.load(Relaxed) >= ms0, "累计耗时单调不减");
        crate::log::log_flush_wait(2000);
        let log = std::fs::read_to_string(crate::log::log_path_override_get()).unwrap_or_default();
        let line = log.lines().find(|l| l.contains("常驻 flat 索引后台重装完成"))
            .expect("完成行须落盘（critical 通道 happy path）");
        for f in ["rows=3", "stamp=(3,3)", "build_ms=", "rounds=1"] {
            assert!(line.contains(f), "完成行缺观测字段「{f}」: {line}");
        }
        assert!(line.contains("\"level\":\"info\""), "常态装载 info 级: {line}");

        // 幂等轮：已新鲜预检早退——无第二完成行、reload_ok 不动
        let ok1 = RESIDENT_OBS.reload_ok.load(Relaxed);
        resident_reload_once();
        assert_eq!(RESIDENT_OBS.reload_ok.load(Relaxed), ok1, "幂等轮不计 reload");
        crate::log::log_flush_wait(2000);
        let log = std::fs::read_to_string(crate::log::log_path_override_get()).unwrap_or_default();
        assert_eq!(log.matches("常驻 flat 索引后台重装完成").count(), 1,
            "幂等轮不得产生第二完成行");

        // 失败轮：chunks 表删除 → 戳查询 (-1,-1) 强制重装 → 装载 Err → fail 桶 +1、
        // 快照保持旧态、warn 留痕（失败轮日志为普通通道，规范只要求完成行直写）
        let c = Connection::open(dir.join("kernel.db")).unwrap();
        c.execute("DROP TABLE chunks", []).unwrap();
        drop(c);
        let f0 = RESIDENT_OBS.reload_fail.load(Relaxed);
        resident_reload_once();
        assert_eq!(RESIDENT_OBS.reload_fail.load(Relaxed) - f0, 1, "失败轮计 reload_fail 桶");
        {
            let g = RESIDENT_FLAT.get().unwrap().lock().unwrap_or_else(|e| e.into_inner());
            assert_eq!(g.snap.rows().len(), 3, "失败不换快照（L9 口径不变）");
        }
        crate::log::log_flush_wait(2000);
        let log = std::fs::read_to_string(crate::log::log_path_override_get()).unwrap_or_default();
        assert!(log.contains("（快照保持旧态，下轮信号重试）"), "失败轮 warn 留痕: {log}");

        // 收尾清场（f2 纪律）：置脏防本库行残留给后续测试 + 摘测试桩 + 清目录
        resident_mark_reload();
        std::env::remove_var("ST_RESIDENT_RELOAD_DELAY_MS");
        drop(lock);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── 4. shadow-report 诊断面 obs 键形状（计数器挂点消费契约；退役清账
    // 适配：端点改「已退役+历史只读」形态，obs 只剩 resident_reload 段，影子 skip
    // 段不再存在——负锚定防退役回潮）──
    #[tokio::test]
    async fn f4_shadow_report_exposes_obs_snapshot() {
        let _home = crate::conn::g6_pin_home("f4_shadow_report_obs");
        let axum::Json(v) = crate::api_native::shadow_report_api().await;
        assert_eq!(v["ok"], serde_json::json!(true), "{v}");
        assert_eq!(v["retired"], serde_json::json!(true), "端点已退役形态: {v}");
        for k in ["ok", "fail", "total_ms", "slow"] {
            assert!(v["obs"]["resident_reload"].get(k).is_some(), "obs.resident_reload 缺键 {k}: {v}");
        }
        assert!(v["obs"].get("skip").is_none(), "影子 skip 段已随退役删除，不得回潮: {v}");
    }

    struct SpaceTestEnv {
        _lock: std::sync::MutexGuard<'static, ()>,
        old_home: Option<std::ffi::OsString>,
        dir: std::path::PathBuf,
    }
    impl SpaceTestEnv {
        fn new(tag: &str) -> Self {
            let _lock = crate::rules_api::ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let old_home = std::env::var_os("ST_HOME");
            let dir = std::env::temp_dir().join(format!("st-space-{tag}-{}", crate::uuid_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            std::env::set_var("ST_HOME", &dir);
            Self { _lock, old_home, dir }
        }
    }
    impl Drop for SpaceTestEnv {
        fn drop(&mut self) {
            resident_mark_reload();
            match &self.old_home {
                Some(v) => std::env::set_var("ST_HOME", v),
                None => std::env::remove_var("ST_HOME"),
            }
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn space_flat_cache_hit_reuses_arc_and_isolates_spaces() {
        let _env = SpaceTestEnv::new("cache_hit");
        let kconn = Connection::open(&kernel_db()).unwrap();
        kconn
            .execute_batch(
                "CREATE TABLE IF NOT EXISTS chunks(id INTEGER PRIMARY KEY, file TEXT, section TEXT, text TEXT, type TEXT, date TEXT, vector BLOB, space_id TEXT DEFAULT 'default', alias_tokens TEXT DEFAULT '');
                 INSERT INTO chunks(file, section, text, type, date, vector, space_id) VALUES
                 ('f_def.md', 's1', 'default space chunk', 'note', '2026-12-30', X'', 'default'),
                 ('f_oth.md', 's2', 'other space chunk', 'note', '2026-12-30', X'', 'other');",
            )
            .unwrap();
        drop(kconn);

        let h1 = flat_for_search(Some("default")).unwrap();
        let h2 = flat_for_search(Some("default")).unwrap();
        assert!(h1.is_resident() && h2.is_resident());
        assert_eq!(h1.rows().len(), 1);
        assert_eq!(h1.rows()[0].file, "f_def.md");
        match (&h1, &h2) {
            (IdxHandle::Resident(a, _), IdxHandle::Resident(b, _)) => {
                assert!(std::sync::Arc::ptr_eq(a, b), "cache hit should reuse Arc");
            }
            _ => panic!("expected Resident handles"),
        }

        let h_other = flat_for_search(Some("other")).unwrap();
        assert_eq!(h_other.rows().len(), 1);
        assert_eq!(h_other.rows()[0].file, "f_oth.md");
    }

    #[test]
    fn space_flat_cache_invalidates_on_mark_reload() {
        let _env = SpaceTestEnv::new("cache_reload");
        let kconn = Connection::open(&kernel_db()).unwrap();
        kconn
            .execute_batch(
                "CREATE TABLE IF NOT EXISTS chunks(id INTEGER PRIMARY KEY, file TEXT, section TEXT, text TEXT, type TEXT, date TEXT, vector BLOB, space_id TEXT DEFAULT 'default', alias_tokens TEXT DEFAULT '');
                 INSERT INTO chunks(file, section, text, type, date, vector, space_id) VALUES
                 ('f1.md', 's1', 'first text', 'note', '2026-12-30', X'', 'default');",
            )
            .unwrap();
        drop(kconn);

        let h1 = flat_for_search(Some("default")).unwrap();
        assert_eq!(h1.rows().len(), 1);

        let kconn = Connection::open(&kernel_db()).unwrap();
        kconn
            .execute(
                "UPDATE chunks SET text='updated text' WHERE file='f1.md'",
                [],
            )
            .unwrap();
        drop(kconn);
        resident_mark_reload();

        let h2 = flat_for_search(Some("default")).unwrap();
        match (&h1, &h2) {
            (IdxHandle::Resident(a, _), IdxHandle::Resident(b, _)) => {
                assert!(!std::sync::Arc::ptr_eq(a, b), "dirty mark should reload Arc");
                assert_eq!(b.rows()[0].text, "updated text");
            }
            _ => panic!("expected Resident handles"),
        }
    }

    #[test]
    fn space_flat_cache_evicts_lru_at_cap() {
        let _env = SpaceTestEnv::new("cache_lru");
        let kconn = Connection::open(&kernel_db()).unwrap();
        kconn
            .execute_batch(
                "CREATE TABLE IF NOT EXISTS chunks(id INTEGER PRIMARY KEY, file TEXT, section TEXT, text TEXT, type TEXT, date TEXT, vector BLOB, space_id TEXT DEFAULT 'default', alias_tokens TEXT DEFAULT '');
                 INSERT INTO chunks(file, section, text, type, date, vector, space_id) VALUES
                 ('f1.md', 's', 't1', 'note', '2026-12-30', X'', 'sp1'),
                 ('f2.md', 's', 't2', 'note', '2026-12-30', X'', 'sp2'),
                 ('f3.md', 's', 't3', 'note', '2026-12-30', X'', 'sp3'),
                 ('f4.md', 's', 't4', 'note', '2026-12-30', X'', 'sp4'),
                 ('f5.md', 's', 't5', 'note', '2026-12-30', X'', 'sp5');",
            )
            .unwrap();
        drop(kconn);

        let h1 = flat_for_search(Some("sp1")).unwrap();
        let _ = flat_for_search(Some("sp2")).unwrap();
        let _ = flat_for_search(Some("sp3")).unwrap();
        let _ = flat_for_search(Some("sp4")).unwrap();
        let _ = flat_for_search(Some("sp5")).unwrap();
        let h1_after = flat_for_search(Some("sp1")).unwrap();
        match (&h1, &h1_after) {
            (IdxHandle::Resident(a, _), IdxHandle::Resident(b, _)) => {
                assert!(!std::sync::Arc::ptr_eq(a, b), "sp1 should have been evicted at cap 4");
            }
            _ => panic!("expected Resident handles"),
        }
    }
}
