// ═══ 存量重复会话块清洗通道（chunks_dedup，；评审修正随票落）═══
//
// 【调查定口径（迭代；量化基线=只读快照 + ）】
// 病灶：远端 Stop 钩子（hook.rs）上传 metadata 缺 session_id → 服务端按 now 分钟级
// 时间戳缺省（lib.rs session_upload_api：%Y%m%d%H%M%S 取 sid12=分钟级 12 位数字）→ 每次
// Stop 生成新文件整插同一会话快照（「全文件快照重灌」导入语义，唯一去重=同 (file,space)
// 替换 + 单批 seen_text，跨文件无账本）。 内容账本只止「稳定 sid 会话与同分钟
// 重试」——缺 sid 上传每次生成新键恒 miss，仍会持续产冗余：故本通道不止一次性清洗，
// 需周期复跑（复跑幂等，见下执行语义）。
//
// 按整份文件的有序块哈希去重，避免跨文件拆散证据，保留可恢复的完整副本。
//
// 【保留准则】组键=(space_id, 内容哈希)（同名文件两空间并存各成各组，跨空间
// 不连坐—— lib.rs session_chunks_rewrite 同款防线）。组内：①优先保留非时间戳
// 文件副本（稳定 sid/其他来源，同空间同哈希扫描；实测 0 组命中，纯保险丝）；
// ②否则保留「sid 段」最大的时间戳副本——sid=分钟级时间戳 %Y%m%d%H%M 跨天单调，全名
// 仅做同 sid 异 tool 的确定性平手断（文件名日期前缀做主键会在午夜 straddle/
// 异 tool 混排时错序，sid 段才是真时间序）。误分组无害性：整文件内容哈希精确相等才
// 成组——被删副本与保留副本逐字节同文，检索面零文本损失（仅 file 归属向保留副本收敛，
// 与 (b) 的全域塌缩不同：非同组文件一概不动）。
//
// 【执行语义（迭代第二段，干跑默认）】queue_add kind=chunks_dedup：
// argv 缺省 / --dry-run：只出报告（将删文件数/块数/回收字节/保留准则/top 组样本），
// 零写入；
// execute：真删。删前强制新鲜冷备份守卫——ST_CHUNKS_DEDUP_BACKUP 显式指定路径，
// 否则自动发现 backups/kernel.db.pre-chunks-dedup* 最新一份；存在且 mtime ≤7 天才
// 放行，否则拒绝执行并提示先 .backup（运维序列：sqlite3 $ST_HOME/kernel.db
// ".backup $ST_HOME/backups/kernel.db.pre-chunks-dedup-<ts>"）。不自动做备份；
// 删除单事务（BEGIN IMMEDIATE + (file,space_id) 双键临时表清单 + 单句 DELETE，
// 中-1 防线：同名文件两空间并存各删各的），执行期断言「实删行数=计划块数」
// （防计划→执行窗口 autoimport 并发写入），不符整体回滚；
// vacuum 可选（缺省不做）：提交后 VACUUM 物理回收；回报注明空间回收需 VACUUM
// 或等增量写入。vacuum 是独立动作不依赖删项：零删项（复跑幂等）+ --vacuum 仍执行
// VACUUM 纯物理回收（生产实跑：复跑幂等形态跳过 VACUUM 致清洗后无单独
// 回收通道，只能手工 sqlite3）；备份守卫对 vacuum-only 同样前置生效（VACUUM 逻辑
// 无损但物理 rebuild 整库，中途事故无备份不可恢复；目标场景=清洗后同窗回收，清洗
// 时的备份天然在新鲜窗内，守卫成本≈0——运维安全优先于免备份易用，规范二选一取守卫）；
// 执行成功审计一行（audit action=chunks_dedup.execute，回收统计摘要）+ log_event
// （vacuum-only 形态同样审计，details 带 vacuum_only:true 标记）。
// 复跑幂等：清洗后复跑零删项（测试锚 plan_is_idempotent_and_empty_on_clean_corpus /
// execute 复跑 no-op）；零删项 + 无 vacuum = 真空跑维持零动库；缺 sid 上传仍会持续
// 产新冗余文件，运维序列可周期复跑本通道兜底（无需改任何状态，跑一次算一次）。
// 手动型任务：不排程、不入日链、不在 TIMER_KINDS 自动重排（entities_rebuild 先例）。
//
// 测试：plan 纯函数三组夹具（bug 形态多副本/稳定副本优先/唯一内容保留）+ sid 段排序键
// + 跨空间组隔离、干跑零写、执行删对删错（副本保留+
// gold 文本仍在库）、无备份/陈旧备份拒绝、自动发现分支选 pre-chunks-dedup 前缀且
// pre-badate 不干扰、DELETE 中断回滚、零删项 vacuum-only 纯物理回收（页数下降+
// freelist 清零锚）/零删项无 vacuum 零动库（页数+freelist+mtime 不变锚）/vacuum-only
// 无备份守卫拒绝、MCP/HTTP 白名单（lib.rs w3 测试段 + mcp_tools enum 锚）。

use crate::Connection;
use crate::api_sync::backup_root;
use crate::conn::kernel_db;
use crate::log::log_event;
use serde_json::json;

/// 上传时间戳 sid 会话文件判定：`{date}-session-{tool}-{12 位数字}.md`。
/// sid=session_id 前 12 字符（lib.rs ingest_session_core），缺省缺 sid 时=分钟级
/// 时间戳 `%Y%m%d%H%M` 的 12 位数字形态；稳定 sid（uuid/model-io-ses 等）非纯数字
/// 不命中。误命中无害性：本判定只圈「参组分母」，真正删除前提是整文件内容哈希
/// 与他文件精确相等（冗余副本），故非 bug 形态文件即使误圈也不会被删。
pub(crate) fn is_upload_timestamp_session_file(file: &str) -> bool {
    let stem = file.strip_suffix(".md").unwrap_or(file);
    let Some(idx) = stem.rfind("-session-") else { return false };
    let rest = &stem[idx + "-session-".len()..];
    // rest = {tool}-{sid}；sid=最后一个 '-' 后段，须恰好 12 位 ASCII 数字
    let Some(sep) = rest.rfind('-') else { return false };
    let sid = &rest[sep + 1..];
    sid.len() == 12 && sid.bytes().all(|b| b.is_ascii_digit())
}

/// 时间戳文件时间序键：(sid12 段, 全名)。sid=分钟级时间戳 %Y%m%d%H%M
/// 跨天单调；全名仅做同 sid 异 tool 的确定性平手断。非 12 位数字 sid（稳定形态——
/// 只出现在稳定副本保序路径，不参与时间戳排序）回落 (空, 全名) 保持确定性。
fn ts_sort_key(file: &str) -> (String, String) {
    let stem = file.strip_suffix(".md").unwrap_or(file);
    let sid = stem.rsplit('-').next().unwrap_or("");
    if sid.len() == 12 && sid.bytes().all(|b| b.is_ascii_digit()) {
        (sid.to_string(), file.to_string())
    } else {
        (String::new(), file.to_string())
    }
}

/// plan 输入行（caller 任意序，plan 内按 (space,file,id) 排序兜底）
#[derive(Clone, Debug)]
pub(crate) struct ChunkLite {
    pub id: i64,
    pub file: String,
    pub space: String,
    pub text: String,
}

/// per-(file,space) 统计（块数 + 回收字节估算：vector+vector_i8+text 物理字节）
#[derive(Clone, Debug)]
pub(crate) struct FileStat {
    pub chunks: i64,
    pub bytes: i64,
}

/// 单个内容组摘要（报告 top 组样本用；组单空间，space 标注来源空间）
#[derive(Clone, Debug)]
pub(crate) struct GroupSummary {
    pub space: String,
    pub files: usize,
    pub chunks: i64,
    pub keep: String,
    pub sample_drop: Vec<String>,
}

/// 清洗计划（纯数据；dry-run 报告与执行删除都只消费它）。
/// keep/drop 均为 (file, space_id) 双键——执行删除面按双键联查，同名文件两空间并存
/// 时各删各的（防线）。
#[derive(Clone, Debug, Default)]
pub(crate) struct DedupPlan {
    pub ts_files: usize,
    pub groups: usize,
    pub keep_pairs: Vec<(String, String)>,
    pub drop_pairs: Vec<(String, String)>,
    pub drop_chunks: i64,
    pub drop_bytes: i64,
    pub largest_groups: Vec<GroupSummary>,
}

type StatMap = std::collections::HashMap<(String, String), FileStat>;

/// 文件内容哈希（有序块文本 \x00 连接后 sha256 前 16 位 hex）——与调查脚本同口径
/// （lib.rs session_content_hash 同族 sha256-16；\x00 分隔防文本边界拼接碰撞）。
fn file_content_hash(texts: &[&str]) -> String {
    use sha2::{Digest, Sha256};
    let mut d = Sha256::new();
    let mut first = true;
    for t in texts {
        if !first { d.update(b"\x00"); }
        d.update(t.as_bytes());
        first = false;
    }
    d.finalize().iter().map(|b| format!("{b:02x}")).collect::<String>()[..16].to_string()
}

/// 口径 (a) 计划纯函数：按 (space, 文件内容哈希) 分组，组内保一删余（保留准则见模块
/// 头注）。rows 须含全库块（含非时间戳文件——同哈希稳定副本扫描面）；stats 供块数/
/// 字节估算，键=(file, space_id)。
pub(crate) fn plan_chunks_dedup(rows: &[ChunkLite], stats: &StatMap) -> DedupPlan {
    // 按 (space, file, id) 排序兜底（caller 已排序时零开销语义不变）——块文本顺序
    // 确定性是内容哈希可比的前提；(space,file) 双键分组是中-1 防线的另一半：同名
    // 文件两空间并存（ 场景）文本绝不混算
    let mut sorted: Vec<&ChunkLite> = rows.iter().collect();
    sorted.sort_by(|a, b| a.space.cmp(&b.space).then(a.file.cmp(&b.file)).then(a.id.cmp(&b.id)));

    // (space,file) → 有序文本（单次线性扫描分组）
    let mut order: Vec<(String, String)> = Vec::new(); // (file, space)
    let mut by_pair: std::collections::HashMap<(String, String), Vec<&str>> = std::collections::HashMap::new();
    for r in sorted {
        let pair = (r.file.clone(), r.space.clone());
        let v = by_pair.entry(pair.clone()).or_insert_with(|| { order.push(pair.clone()); Vec::new() });
        v.push(r.text.as_str());
    }
    // (space,file) → 内容哈希
    let mut hash_of: std::collections::HashMap<(String, String), String> = std::collections::HashMap::new();
    for p in &order {
        hash_of.insert(p.clone(), file_content_hash(&by_pair[p]));
    }
    // 分组：键=(space, 内容哈希)；仅「含 ≥1 时间戳文件的组」
    // 入清洗面；组员=同空间同哈希全部文件
    let mut groups: std::collections::HashMap<(String, String), Vec<String>> = std::collections::HashMap::new();
    for (f, sp) in &order {
        if is_upload_timestamp_session_file(f) {
            let h = hash_of.get(&(f.clone(), sp.clone())).cloned().unwrap_or_default();
            groups.entry((sp.clone(), h)).or_default().push(f.clone());
        }
    }

    let mut plan = DedupPlan::default();
    plan.ts_files = order.iter().filter(|(f, _)| is_upload_timestamp_session_file(f)).count();
    let mut summaries: Vec<(GroupSummary, i64)> = Vec::new(); // (summary, drop_chunks 排序键)
    for ((space, _hash), mut members) in groups {
        let hash_in = |f: &str| hash_of.get(&(f.to_string(), space.clone())).cloned().unwrap_or_default();
        // 同哈希非时间戳副本「同空间」扫描（保留准则①；快照实测 0 组命中，
        // 纯保险丝）。order 元组序=(file, space)
        let stable: Vec<String> = order.iter()
            .filter(|(f, sp)| *sp == space && !is_upload_timestamp_session_file(f)
                && hash_in(f) == hash_in(&members[0]))
            .map(|(f, _)| f.clone()).collect();
        // 保留准则：①同哈希非时间戳副本（确定性取字典序最小）；②否则「sid 段」最大
        // 的时间戳副本
        let keep = if let Some(s) = stable.iter().min() {
            s.clone()
        } else {
            if members.len() < 2 { continue; } // 单份时间戳文件且无稳定副本：无冗余
            members.sort_by(|a, b| ts_sort_key(a).cmp(&ts_sort_key(b)));
            members[members.len() - 1].clone()
        };
        let mut summary = GroupSummary {
            space: space.clone(), files: members.len() + stable.len(),
            chunks: 0, keep: keep.clone(), sample_drop: vec![],
        };
        let mut dc = 0i64;
        for f in members.drain(..) {
            if f == keep { continue; } // 保留副本自身不删
            dc += stat_chunks(stats, &f, &space);
            summary.sample_drop.push(f.clone());
            plan.drop_pairs.push((f, space.clone()));
        }
        summary.chunks = dc;
        plan.groups += 1;
        plan.keep_pairs.push((keep, space));
        summaries.push((summary, dc));
    }

    plan.drop_chunks = plan.drop_pairs.iter().map(|(f, sp)| stat_chunks(stats, f, sp)).sum();
    plan.drop_bytes = plan.drop_pairs.iter().map(|(f, sp)| stat_bytes(stats, f, sp)).sum();
    // 报告样本：按组冗余块数降序 top5（样本文件截 3 个防报告膨胀）
    summaries.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.keep.cmp(&b.0.keep)));
    plan.largest_groups = summaries.into_iter().take(5).map(|(mut s, _)| {
        s.sample_drop.truncate(3);
        s
    }).collect();
    plan
}

fn stat_chunks(stats: &StatMap, file: &str, space: &str) -> i64 {
    stats.get(&(file.to_string(), space.to_string())).map(|s| s.chunks).unwrap_or(0)
}
fn stat_bytes(stats: &StatMap, file: &str, space: &str) -> i64 {
    stats.get(&(file.to_string(), space.to_string())).map(|s| s.bytes).unwrap_or(0)
}

/// 装载 plan 输入（kernel.db 只读两查）：全库 (id,file,space_id,text) 保序行 +
/// per-(file,space) 统计。
fn load_dedup_input(conn: &Connection) -> Result<(Vec<ChunkLite>, StatMap), String> {
    let mut rows = Vec::new();
    {
        let mut stmt = conn.prepare("SELECT id, file, space_id, text FROM chunks ORDER BY space_id, file, id")
            .map_err(|e| format!("chunks 全表读取失败: {e}"))?;
        let it = stmt.query_map([], |r| Ok(ChunkLite {
            id: r.get(0)?, file: r.get(1)?, space: r.get(2)?, text: r.get(3)?,
        })).map_err(|e| format!("chunks 全表读取失败: {e}"))?;
        for r in it { rows.push(r.map_err(|e| format!("chunks 行读取失败: {e}"))?); }
    }
    let mut stats = StatMap::new();
    {
        let mut stmt = conn.prepare(
            "SELECT file, space_id, COUNT(*), \
             COALESCE(SUM(COALESCE(LENGTH(vector),0)+COALESCE(LENGTH(vector_i8),0)+COALESCE(LENGTH(text),0)),0) \
             FROM chunks GROUP BY file, space_id").map_err(|e| format!("chunks 统计失败: {e}"))?;
        let it = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?,
            FileStat { chunks: r.get(2)?, bytes: r.get(3)? })))
            .map_err(|e| format!("chunks 统计失败: {e}"))?;
        for r in it {
            let (f, sp, s) = r.map_err(|e| format!("chunks 统计行读取失败: {e}"))?;
            stats.insert((f, sp), s);
        }
    }
    Ok((rows, stats))
}

/// 冷备份守卫（execute 前置；纯逻辑可测——backup 显式路径/自动发现 + 新鲜窗注入）。
/// ①显式：ST_CHUNKS_DEDUP_BACKUP 指定路径（存在且新鲜）；②自动：backup_root 下
/// kernel.db.pre-chunks-dedup* 最新 mtime 一份（同新鲜窗；异前缀如 kernel.db.pre-
/// badate-* 一律不匹配不干扰）；都不满足 → Err 提示运维先 .backup（不做自动备份——
/// 备份属运维序列，内核不自担）。
pub(crate) fn locate_fresh_backup(max_age_secs: u64) -> Result<String, String> {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs()).unwrap_or(0);
    if let Ok(p) = std::env::var("ST_CHUNKS_DEDUP_BACKUP") {
        if !p.trim().is_empty() {
            return check_backup_fresh(&p, max_age_secs, now);
        }
    }
    let dir = backup_root();
    let mut best: Option<(std::time::SystemTime, String)> = None;
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if !name.starts_with("kernel.db.pre-chunks-dedup") { continue; }
            let mt = e.metadata().and_then(|m| m.modified()).unwrap_or(std::time::UNIX_EPOCH);
            let path = e.path().to_string_lossy().to_string();
            if best.as_ref().map(|(t, _)| mt > *t).unwrap_or(true) {
                best = Some((mt, path));
            }
        }
    }
    match best {
        Some((_, path)) => check_backup_fresh(&path, max_age_secs, now),
        None => Err(format!(
            "拒绝执行：未发现冷备份（backups/kernel.db.pre-chunks-dedup*）。\
             清洗删除不可自动回滚，请先做 .backup 快照再 --execute，例如：\
             sqlite3 {kernel} \".backup {bk}/kernel.db.pre-chunks-dedup-$(date +%Y%m%d%H%M%S)\"",
            kernel = kernel_db(), bk = dir.to_string_lossy())),
    }
}

/// 新鲜窗判定（存在 + mtime 距今 ≤ max_age_secs；now 秒注入=纯逻辑可测，免 mtime
/// 秒级粒度与墙钟同秒竞态）
fn check_backup_fresh(path: &str, max_age_secs: u64, now_secs: u64) -> Result<String, String> {
    let md = std::fs::metadata(path).map_err(|e| format!(
        "拒绝执行：指定备份不存在（{path}: {e}）——请先 .backup 快照再 --execute"))?;
    let mtime = md.modified().map_err(|e| format!("备份 mtime 不可读（{path}: {e}）"))?
        .duration_since(std::time::UNIX_EPOCH).map_err(|_| "备份 mtime 早于纪元".to_string())?
        .as_secs();
    if mtime + max_age_secs < now_secs {
        return Err(format!(
            "拒绝执行：备份已过新鲜窗（{path}，>{max_age_secs}s）——请重新 .backup 快照"));
    }
    Ok(path.to_string())
}

/// 冷备份新鲜窗缺省 7 天（生产 kernel.db ~1GB，.backup 分钟级；7 天足够覆盖一次
/// 运维窗口，又卡死拿 ancient 备份充数的裸跑）。
pub(crate) const BACKUP_FRESH_SECS: u64 = 7 * 24 * 3600;

/// VACUUM 独立动作（不能在事务内，须在上游事务提交后调用；对删项无依赖——零删项
/// 纯物理回收同样走这里）。失败不回滚上游已提交变更，只告警（空间回收等增量写入
/// 或复跑 --vacuum）；返回是否实际执行。
fn run_vacuum(conn: &Connection, ctx: &str) -> bool {
    match conn.execute_batch("VACUUM;") {
        Ok(_) => true,
        Err(e) => {
            log_event("warn", "chunks-dedup",
                &format!("VACUUM 失败（{ctx}，空间回收待增量/复跑 --vacuum）: {e}"));
            false
        }
    }
}

/// 执行核（事务删；conn 入参可测——回滚断言经 DELETE 中断触发器注入）。
/// 执行期断言：实删行数=计划块数（防计划→执行窗口并发写入），不符整体回滚。
pub(crate) fn chunks_dedup_execute(conn: &mut Connection, plan: &DedupPlan, vacuum: bool)
    -> Result<serde_json::Value, String> {
    use rusqlite::TransactionBehavior;
    let expected = plan.drop_chunks;
    {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| format!("开事务失败: {e}"))?;
        tx.execute_batch("CREATE TEMP TABLE IF NOT EXISTS chunks_dedup_drop(\
             file TEXT, space_id TEXT, PRIMARY KEY(file, space_id))")
            .map_err(|e| format!("临时表创建失败: {e}"))?;
        tx.execute("DELETE FROM chunks_dedup_drop", []).map_err(|e| format!("临时表清理失败: {e}"))?;
        {
            let mut stmt = tx.prepare("INSERT INTO chunks_dedup_drop(file, space_id) VALUES(?,?)")
                .map_err(|e| format!("临时表准备失败: {e}"))?;
            for (f, sp) in &plan.drop_pairs {
                stmt.execute([f, sp]).map_err(|e| format!("临时表写入失败: {e}"))?;
            }
        }
        // 中-1 防线：DELETE 按 (file, space_id) 双键联查清单——（lib.rs
        // session_chunks_rewrite 跨空间覆写）同款，同名文件两空间并存时各删各的
        let deleted = tx.execute(
            "DELETE FROM chunks WHERE EXISTS(SELECT 1 FROM chunks_dedup_drop d \
             WHERE d.file = chunks.file AND d.space_id = chunks.space_id)", [])
            .map_err(|e| format!("删除失败（事务将回滚）: {e}"))?;
        if deleted as i64 != expected {
            // tx drop = 回滚：计划窗口内有并发写入（autoimport 小时级重灌），不放行半删
            return Err(format!(
                "拒绝执行：实删 {deleted} 块 ≠ 计划 {expected} 块（窗口期数据变化），已回滚——请重新 dry-run 后再执行"));
        }
        tx.commit().map_err(|e| format!("事务提交失败（已回滚）: {e}"))?;
    }
    let reclaimed = plan.drop_bytes;
    let vacuum_done = vacuum && run_vacuum(conn, "删除已提交");
    Ok(json!({
        "mode": "execute",
        "deleted_files": plan.drop_pairs.len(),
        "deleted_chunks": expected,
        "reclaimed_bytes": reclaimed,
        "vacuum": vacuum_done,
        "note": if vacuum_done { "空间已物理回收" } else { "空间回收需 VACUUM（--execute --vacuum）或等增量写入" },
    }))
}

/// 生产入口（queue kind=chunks_dedup；argv 缺省/--dry-run 只出报告零写入，--execute 真删）。
pub(crate) fn chunks_dedup_run(execute: bool, vacuum: bool) -> Result<serde_json::Value, String> {
    let mut conn = Connection::open(kernel_db()).map_err(|e| format!("kernel.db 打不开: {e}"))?;
    conn.execute_batch("PRAGMA busy_timeout=8000;").map_err(|e| e.to_string())?;
    let (rows, stats) = load_dedup_input(&conn)?;
    let plan = plan_chunks_dedup(&rows, &stats);
    if !execute {
        let report = dry_run_report(&plan, vacuum);
        log_event("info", "chunks-dedup",
            &format!("dry-run 报告: files={} chunks={} bytes={}",
                plan.drop_pairs.len(), plan.drop_chunks, plan.drop_bytes));
        return Ok(report);
    }
    // execute：备份守卫先于一切写路径（无新鲜冷备份直接拒——不做自动备份）。
    // 守卫对 vacuum-only 同样前置生效：VACUUM 逻辑无损但物理 rebuild 整库，中途事故
    // （磁盘满/进程被杀）无备份不可恢复；目标场景（清洗后同窗回收）清洗时的备份天然
    // 在新鲜窗内，守卫成本≈0——运维安全优先于免备份易用。
    let backup = locate_fresh_backup(BACKUP_FRESH_SECS)?;
    if plan.drop_pairs.is_empty() {
        if !vacuum {
            // 真空跑：零删项 + 无 vacuum = 纯只读盘点，零动库（维持现状）
            return Ok(json!({
                "mode": "execute", "deleted_files": 0, "deleted_chunks": 0,
                "reclaimed_bytes": 0, "backup": backup, "vacuum": false,
                "note": "无可清洗冗余（零删项，未动库）",
            }));
        }
        // 零删项 + --vacuum：纯物理回收（vacuum 是独立动作，不依赖删项）
        let vacuum_done = run_vacuum(&conn, "零删项纯物理回收");
        let details = json!({
            "deleted_files": 0, "deleted_chunks": 0, "reclaimed_bytes": 0,
            "keep_pairs": plan.keep_pairs.len(), "backup": backup,
            "vacuum": vacuum_done, "vacuum_only": true,
        }).to_string();
        crate::auth::audit("chunks_dedup.execute", "0 files (vacuum-only)", &details);
        log_event("info", "chunks-dedup", &format!(
            "execute vacuum-only: 零删项纯物理回收，vacuum={vacuum_done}，备份 {backup}"));
        return Ok(json!({
            "mode": "execute", "deleted_files": 0, "deleted_chunks": 0,
            "reclaimed_bytes": 0, "backup": backup, "vacuum": vacuum_done,
            "note": if vacuum_done {
                "零删项：VACUUM 纯物理回收完成（vacuum 独立动作，未删任何数据）"
            } else {
                "零删项：VACUUM 失败（未删任何数据；可复跑 --vacuum 或等增量写入回收空间）"
            },
        }));
    }
    let result = chunks_dedup_execute(&mut conn, &plan, vacuum)?;
    // 审计一行（回收统计摘要；audit 禁正文全文，只落数字与保留副本计数）
    let details = json!({
        "deleted_files": plan.drop_pairs.len(), "deleted_chunks": plan.drop_chunks,
        "reclaimed_bytes": plan.drop_bytes, "keep_pairs": plan.keep_pairs.len(),
        "backup": backup, "vacuum": result["vacuum"],
    }).to_string();
    crate::auth::audit("chunks_dedup.execute", &format!("{} files", plan.drop_pairs.len()), &details);
    log_event("info", "chunks-dedup",
        &format!("execute 完成: 删 {} 文件/{} 块，回收 {} 字节，备份 {backup}",
            plan.drop_pairs.len(), plan.drop_chunks, plan.drop_bytes));
    Ok(json!({
        "mode": "execute",
        "deleted_files": result["deleted_files"],
        "deleted_chunks": result["deleted_chunks"],
        "reclaimed_bytes": result["reclaimed_bytes"],
        "vacuum": result["vacuum"],
        "note": result["note"],
        "backup": backup,
    }))
}

/// dry-run 报告（零写入口共用）
fn dry_run_report(plan: &DedupPlan, vacuum_requested: bool) -> serde_json::Value {
    json!({
        "mode": "dry_run",
        "criterion": "file-level-content-hash（上传时间戳 sid 会话文件按 (space_id, 整文件内容哈希) 分组保一删余）",
        "writes": 0,
        "ts_files": plan.ts_files,
        "groups": plan.groups,
        "drop_files": plan.drop_pairs.len(),
        "drop_chunks": plan.drop_chunks,
        "drop_bytes": plan.drop_bytes,
        "keep_files": plan.keep_pairs.len(),
        "keep_rule": "组键=(space_id, 内容哈希) 跨空间不连坐；组内优先保留非时间戳文件副本，否则保留 sid 段（分钟级时间戳，跨天单调）最新副本，全名做平手断",
        "largest_groups": plan.largest_groups.iter().map(|g| json!({
            "space": g.space, "files": g.files, "chunks": g.chunks, "keep": g.keep,
            "sample_drop": g.sample_drop,
        })).collect::<Vec<_>>(),
        "note": if vacuum_requested {
            "--vacuum 仅随 --execute 生效（干跑零写不触碰库）"
        } else {
            "干跑零写入；确认后 queue_add kind=chunks_dedup args=[--execute] 真删（须先有新鲜冷备份）；复跑幂等（清洗后复跑零删项），缺 sid 上传仍会持续产冗余，可周期复跑兜底"
        },
    })
}

// ═══════════ 测试（夹具三组重复形态 + 跨空间/排序键 + 干跑零写 + 删对删错 + 守卫/回滚） ═══════════
#[cfg(test)]
pub(crate) mod chunks_dedup_tests {
    use super::*;
    use std::collections::HashMap;

    /// 集成测试组共用进程级 ST_HOME / ST_CHUNKS_DEDUP_BACKUP——默认并行 cargo test
    /// 跨模块互踩，改用全局 ST_HOME_TEST_LOCK 全程持锁 + 内联钉定（rules_api 快修票
    /// 「m4/m5 合流修」同款：g6_pin_home 短持锁钉完即释有裸奔窗口，且 std:Mutex
    /// 不可重入不能包 g6_pin_home）。纯函数测试不取锁。
    fn pin_home(tag: &str) -> (std::sync::MutexGuard<'static, ()>, String) {
        let g = crate::rules_api::ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir()
            .join(format!("st-chunks-dedup-{tag}-{}", &crate::obs::uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        crate::log::log_path_override_set(
            Some(dir.join("logs/kernel.log").to_str().unwrap().to_string()));
        (g, dir.to_str().unwrap().to_string())
    }

    fn lite(id: i64, file: &str, space: &str, text: &str) -> ChunkLite {
        ChunkLite { id, file: file.into(), space: space.into(), text: text.into() }
    }

    /// 夹具三组重复形态（规范「夹具造 3 组重复形态」）：
    /// 组A bug 形态：3 份时间戳文件同内容 → 保最新 sid，删 2；
    /// 组B 稳定副本：2 份时间戳文件 + 1 份稳定 sid 会话文件同内容 → 保稳定副本，删 2
    ///（非时间戳优先准则不限来源，kb 文档同哈希时同样适用）；
    /// 组C 唯一内容：1 份时间戳文件独有内容 → 无删项。
    /// 另有非会话独有文件不参与任何组。全部落 default 空间（跨空间形态另测）。
    fn fixture_rows() -> Vec<ChunkLite> {
        let mut v = vec![];
        // 组A：三份同内容（文本 3 块），sid 递增=时间递增
        for (i, sid) in ["202611100001", "202611100002", "202611100009"].iter().enumerate() {
            for b in 0..3 {
                v.push(lite((100 + i * 10 + b) as i64, &format!("2026-11-10-session-codex-{sid}.md"),
                    "default", &format!("组A-会话首部脚手架-块{b}")));
            }
        }
        // 组B：两份时间戳 + 一份稳定 sid（uuid 形态）同内容（2 块）
        for (i, sid) in ["202611110001", "202611110002"].iter().enumerate() {
            for b in 0..2 {
                v.push(lite((200 + i * 10 + b) as i64, &format!("2026-11-11-session-zcode-{sid}.md"),
                    "default", &format!("组B-同文证据块{b}")));
            }
        }
        // 稳定副本=单文件两块（与时间戳副本同内容全集，哈希才同组）
        v.push(lite(230, "2026-11-05-session-nmem-codex-cafe0001.md", "default", "组B-同文证据块0"));
        v.push(lite(231, "2026-11-05-session-nmem-codex-cafe0001.md", "default", "组B-同文证据块1"));
        // 组C：唯一内容时间戳文件（保留，无删项）
        v.push(lite(300, "2026-11-12-session-codex-202611120001", "default", "组C-独有内容块"));
        // 非会话文件（不参与）
        v.push(lite(400, "2026-11-01-lib-src_xxx.md", "default", "库文档独立内容"));
        v
    }

    fn fixture_stats(rows: &[ChunkLite]) -> HashMap<(String, String), FileStat> {
        let mut m: HashMap<(String, String), FileStat> = HashMap::new();
        for r in rows {
            let e = m.entry((r.file.clone(), r.space.clone())).or_insert(FileStat { chunks: 0, bytes: 0 });
            e.chunks += 1;
            e.bytes += (r.text.len() as i64) * 10 + 64; // 模拟 vector+text 物理字节
        }
        m
    }

    #[test]
    fn timestamp_file_detector_shapes() {
        assert!(is_upload_timestamp_session_file("2026-11-11-session-zcode-202611110930.md"));
        assert!(is_upload_timestamp_session_file("2026-11-11-session-codex-202611110930.md"));
        // 稳定形态不命中
        assert!(!is_upload_timestamp_session_file(
            "2026-07-25-session-nmem-codex-00000000-0000-7000-8000-000000000009-abcdef0123456789.md"));
        assert!(!is_upload_timestamp_session_file("2026-11-17-session-zcode-model-io-ses.md"));
        assert!(!is_upload_timestamp_session_file("2026-11-01-lib-src_xxx.md"));
        assert!(!is_upload_timestamp_session_file("2026-11-11-session-zcode-20261111093.md")); // 11 位
        assert!(!is_upload_timestamp_session_file("2026-11-11-session-zcode-202611110930x.md"));
    }

    /// keep 排序键=sid 段（真时间序）而非文件名日期前缀——跨日 straddle/
    /// 异 tool 混排时全名排序会保错副本：A=zcode、sid=11-10 23:59（午夜 straddle 使
    /// 文件名前缀同为 11-11，真更旧）；B=aaa、sid=11-11 00:01（真更新）。全名排序
    /// 因 tool 段 a<z 保 A（错），sid 段排序保 B（对）
    #[test]
    fn keep_rule_sorts_by_sid_segment_not_filename_prefix() {
        let a = "2026-11-11-session-zcode-202611102359.md";
        let b = "2026-11-11-session-aaa-202611110001.md";
        let rows = vec![
            lite(1, a, "default", "块0"), lite(2, a, "default", "块1"),
            lite(3, b, "default", "块0"), lite(4, b, "default", "块1"),
        ];
        let plan = plan_chunks_dedup(&rows, &fixture_stats(&rows));
        assert_eq!(plan.keep_pairs, vec![(b.to_string(), "default".to_string())],
            "sid 段最大者保留（真时间序）: {:?}", plan.keep_pairs);
        assert_eq!(plan.drop_pairs, vec![(a.to_string(), "default".to_string())],
            "真更旧副本删除: {:?}", plan.drop_pairs);
    }

    /// 评审修正（纯函数面）：组键=(space, 内容哈希)——两空间同内容时间戳文件各成各组；
    /// alpha 单份同名文件（无空间内冗余）绝不因 default 组被连坐
    #[test]
    fn plan_scopes_groups_by_space() {
        let f1 = "2026-11-12-session-zcode-202611120001.md";
        let f2 = "2026-11-12-session-zcode-202611120002.md";
        let rows = vec![
            lite(500, f1, "default", "跨空间同文块0"),
            lite(501, f1, "default", "跨空间同文块1"),
            lite(510, f2, "default", "跨空间同文块0"),
            lite(511, f2, "default", "跨空间同文块1"),
            // alpha 同名 0001 同内容单份——修前全局组键会并组连坐删掉 alpha 唯一副本
            lite(600, f1, "alpha", "跨空间同文块0"),
            lite(601, f1, "alpha", "跨空间同文块1"),
        ];
        let plan = plan_chunks_dedup(&rows, &fixture_stats(&rows));
        assert_eq!(plan.drop_pairs, vec![(f1.to_string(), "default".to_string())],
            "只删 default 组冗余副本，alpha 不动: {:?}", plan.drop_pairs);
        assert_eq!(plan.keep_pairs, vec![(f2.to_string(), "default".to_string())],
            "default 组保最新 sid: {:?}", plan.keep_pairs);
        assert_eq!(plan.drop_chunks, 2);
        // alpha 块全部存活于 keep 面（无删项）
        assert!(plan.drop_pairs.iter().all(|(_, sp)| sp != "alpha"), "alpha 零连坐");
    }

    #[test]
    fn plan_keeps_newest_and_drops_bug_form_copies() {
        let rows = fixture_rows();
        let stats = fixture_stats(&rows);
        let plan = plan_chunks_dedup(&rows, &stats);
        // 组A：保最新 sid 202611100009，删两份
        let a_drops: Vec<&(String, String)> = plan.drop_pairs.iter()
            .filter(|(f, _)| f.contains("2026111000")).collect();
        assert_eq!(a_drops.len(), 2, "组A 删两份冗余副本: {a_drops:?}");
        assert!(plan.keep_pairs.iter().any(|(f, _)| f.ends_with("-202611100009.md")),
            "组A 保最新 sid: {:?}", plan.keep_pairs);
        // 组B：稳定副本优先（uuid 文件），两份时间戳全删
        assert!(plan.keep_pairs.iter().any(|(f, _)| f.starts_with("2026-11-05-session-nmem-codex-cafe0001")),
            "组B 保稳定副本: {:?}", plan.keep_pairs);
        let b_drops: Vec<&(String, String)> = plan.drop_pairs.iter()
            .filter(|(f, _)| f.contains("2026111100")).collect();
        assert_eq!(b_drops.len(), 2, "组B 两份时间戳副本全删: {b_drops:?}");
        // 组C：唯一内容不删
        assert!(!plan.drop_pairs.iter().any(|(f, _)| f.contains("202611120001")), "组C 保留");
        // 总量：删 4 文件 / 10 块（组A 2×3 + 组B 2×2）
        assert_eq!(plan.drop_pairs.len(), 4);
        assert_eq!(plan.drop_chunks, 10);
        assert_eq!(plan.groups, 2, "组C 不成组");
        // 字节估算=stats 直和
        let expect_bytes: i64 = plan.drop_pairs.iter()
            .map(|(f, sp)| fixture_stats(&rows)[&(f.clone(), sp.clone())].bytes).sum();
        assert_eq!(plan.drop_bytes, expect_bytes);
        // top 组样本：组A（6 冗余块）排第一
        assert_eq!(plan.largest_groups[0].chunks, 6, "top 组按冗余块数降序: {:?}", plan.largest_groups);
    }

    #[test]
    fn plan_is_idempotent_and_empty_on_clean_corpus() {
        let rows = fixture_rows();
        let stats = fixture_stats(&rows);
        let plan1 = plan_chunks_dedup(&rows, &stats);
        // 模拟清洗后的库：全库只剩 keep + 非 session 文件 → 二次 plan 零删项（幂等）
        let mut survivors: Vec<ChunkLite> = rows.into_iter()
            .filter(|r| !plan1.drop_pairs.iter().any(|(f, sp)| *f == r.file && *sp == r.space))
            .collect();
        // 重排 id 不影响判定（哈希按文件内 id 序）
        for (i, r) in survivors.iter_mut().enumerate() { r.id = 9000 + i as i64; }
        let stats2 = fixture_stats(&survivors);
        let plan2 = plan_chunks_dedup(&survivors, &stats2);
        assert!(plan2.drop_pairs.is_empty(), "清洗后复跑零删项（幂等）: {:?}", plan2.drop_pairs);
        assert_eq!(plan2.drop_chunks, 0);
    }

    // ── 集成夹具：真 sqlite kernel.db（G6 钉数据根），chunks 最小 schema ──
    fn fx_chunks(conn: &Connection) {
        conn.execute_batch(
            "CREATE TABLE chunks(id INTEGER PRIMARY KEY, file TEXT, section TEXT, type TEXT,
             date TEXT, text TEXT, vector BLOB, vector_i8 BLOB, origin TEXT NOT NULL DEFAULT 'desktop',
             space_id TEXT NOT NULL DEFAULT 'default', alias_tokens TEXT NOT NULL DEFAULT '',
             occurred_start TEXT, occurred_end TEXT);").unwrap();
    }
    fn ins(conn: &Connection, id: i64, file: &str, space: &str, text: &str) {
        conn.execute("INSERT INTO chunks(id,file,section,type,date,text,vector,vector_i8,space_id) \
            VALUES(?,?,?,?,?,?,?,?,?)",
            rusqlite::params![id, file, "sec", "session", "2026-11-10", text,
                vec![0u8, 1, 2], vec![0u8, 1, 2], space]).unwrap();
    }

    /// 干跑零写：报告数字正确 + chunks 行数/内容零变化 + jobs 面零污染
    #[test]
    fn dry_run_reports_and_writes_nothing() {
        let (_g, _dir) = pin_home("dry");
        let conn = Connection::open(crate::conn::kernel_db()).unwrap();
        fx_chunks(&conn);
        let rows = fixture_rows();
        // 写入库（vector 为夹具字节——报告 drop_bytes 走 DB 侧 LENGTH 实算，非 fixture_stats）
        for r in &rows { ins(&conn, r.id, &r.file, &r.space, &r.text); }
        let total_before: i64 = conn.query_row("SELECT COUNT(*) FROM chunks", [], |r| r.get(0)).unwrap();

        let rep = chunks_dedup_run(false, false).unwrap();
        assert_eq!(rep["mode"], "dry_run");
        assert_eq!(rep["writes"], 0);
        assert_eq!(rep["drop_files"], 4, "dry-run 报告删 4 文件: {rep}");
        assert_eq!(rep["drop_chunks"], 10);
        assert!(rep["drop_bytes"].as_i64().unwrap_or(0) > 0, "回收字节估算非零: {rep}");
        assert_eq!(rep["largest_groups"].as_array().unwrap().len(), 2, "top 组样本（两个有删项组）: {rep}");
        let total_after: i64 = conn.query_row("SELECT COUNT(*) FROM chunks", [], |r| r.get(0)).unwrap();
        assert_eq!(total_after, total_before, "干跑零写入");
        // 文本级零变化锚（组A 头块文本份数不变）
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM chunks WHERE text='组A-会话首部脚手架-块0'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 3, "干跑后同文本份数不变");
    }

    /// 执行删对删错：无备份拒绝（零写）；有新鲜备份 → 删 4 文件 10 块，保留副本与
    /// gold 文本仍在库；二次执行零删项（幂等 no-op 审计不落）
    #[test]
    fn execute_requires_fresh_backup_then_deletes_exact_set() {
        let (_g, _dir) = pin_home("exec");
        let conn = Connection::open(crate::conn::kernel_db()).unwrap();
        fx_chunks(&conn);
        let rows = fixture_rows();
        for r in &rows { ins(&conn, r.id, &r.file, &r.space, &r.text); }
        let total_before: i64 = conn.query_row("SELECT COUNT(*) FROM chunks", [], |r| r.get(0)).unwrap();

        // ① 无备份 → 拒绝执行，零写
        let err = chunks_dedup_run(true, false).unwrap_err();
        assert!(err.contains(".backup"), "无备份拒绝并提示先 .backup: {err}");
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM chunks", [], |r| r.get(0)).unwrap();
        assert_eq!(n, total_before, "拒绝路径零写入");

        // ② 显式新鲜备份 → 放行删对
        let bk = std::env::temp_dir().join(format!("st-dedup-bk-{}.db", crate::obs::uuid_v4()));
        std::fs::write(&bk, b"backup").unwrap();
        // ST_CHUNKS_DEDUP_BACKUP env 并行竞态——全局锁在手（pin_home），无竞态
        std::env::set_var("ST_CHUNKS_DEDUP_BACKUP", bk.to_str().unwrap());
        let rep = chunks_dedup_run(true, false).unwrap();
        std::env::remove_var("ST_CHUNKS_DEDUP_BACKUP");
        assert_eq!(rep["mode"], "execute");
        assert_eq!(rep["deleted_files"], 4, "执行删 4 文件: {rep}");
        assert_eq!(rep["deleted_chunks"], 10);
        assert_eq!(rep["backup"], bk.to_string_lossy().as_ref() as &str, "备份路径入报告");
        // 删对删错：四份冗余文件整退场
        for f in ["-202611100001.md", "-202611100002.md", "-202611110001.md", "-202611110002.md"] {
            let n: i64 = conn.query_row("SELECT COUNT(*) FROM chunks WHERE file LIKE ?",
                [format!("%{f}")], |r| r.get(0)).unwrap();
            assert_eq!(n, 0, "冗余文件 {f} 块整删");
        }
        // 保留副本仍在：组A 最新 sid 全 3 块、组B 稳定副本 2 块、组C 1 块、非会话 1 块
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM chunks WHERE file LIKE '%-202611100009.md'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 3, "组A 保留副本完整");
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM chunks WHERE file LIKE '%cafe0001%'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 2, "组B 稳定副本完整");
        // gold 文本仍在库（被删副本的文本 100% 在保留副本中——口径 (a) 零文本损失）
        for t in ["组A-会话首部脚手架-块0", "组B-同文证据块1"] {
            let n: i64 = conn.query_row("SELECT COUNT(*) FROM chunks WHERE text=?", [t],
                |r| r.get(0)).unwrap();
            assert!(n >= 1, "gold 文本「{t}」仍在库（保留副本）");
        }
        let total_after: i64 = conn.query_row("SELECT COUNT(*) FROM chunks", [], |r| r.get(0)).unwrap();
        assert_eq!(total_after, total_before - 10, "净删 10 块");
        // ③ 复跑：零删项 no-op（不报错、不误删保留副本）
        std::env::set_var("ST_CHUNKS_DEDUP_BACKUP", bk.to_str().unwrap());
        let rep2 = chunks_dedup_run(true, false).unwrap();
        std::env::remove_var("ST_CHUNKS_DEDUP_BACKUP");
        assert_eq!(rep2["deleted_files"], 0, "复跑零删项: {rep2}");
        assert_eq!(rep2["deleted_chunks"], 0);
        let _ = std::fs::remove_file(&bk);
    }

    /// 评审修正（集成面）：两空间同内容同名时间戳文件，default 组删冗余副本时
    /// alpha 同名文件零连坐（修前 DELETE 按 file 单键会把 alpha 唯一副本连坐清空
    /// 跨空间覆写同款病灶）
    #[test]
    fn cross_space_same_content_never_collapses() {
        let (_g, _dir) = pin_home("sp");
        let mut conn = Connection::open(crate::conn::kernel_db()).unwrap();
        fx_chunks(&conn);
        let f1 = "2026-11-12-session-zcode-202611120001.md";
        let f2 = "2026-11-12-session-zcode-202611120002.md";
        // default：f1+f2 同内容（组冗余）；alpha：f1 同名单份（无空间内冗余）
        ins(&conn, 500, f1, "default", "跨空间同文块0");
        ins(&conn, 501, f1, "default", "跨空间同文块1");
        ins(&conn, 510, f2, "default", "跨空间同文块0");
        ins(&conn, 511, f2, "default", "跨空间同文块1");
        ins(&conn, 600, f1, "alpha", "跨空间同文块0");
        ins(&conn, 601, f1, "alpha", "跨空间同文块1");
        let (rows, stats) = load_dedup_input(&conn).unwrap();
        let plan = plan_chunks_dedup(&rows, &stats);
        assert_eq!(plan.drop_pairs, vec![(f1.to_string(), "default".to_string())],
            "计划只含 default 组删项: {:?}", plan.drop_pairs);
        chunks_dedup_execute(&mut conn, &plan, false).unwrap();
        // alpha 唯一副本零连坐（双键 DELETE 防线）
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM chunks WHERE file=? AND space_id='alpha'", [f1], |r| r.get(0)).unwrap();
        assert_eq!(n, 2, "alpha 同名文件完整存活");
        // default 组内删旧保新
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM chunks WHERE file=? AND space_id='default'", [f1], |r| r.get(0)).unwrap();
        assert_eq!(n, 0, "default 冗余副本删除");
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM chunks WHERE file=? AND space_id='default'", [f2], |r| r.get(0)).unwrap();
        assert_eq!(n, 2, "default 保留副本完整");
    }

    /// 自动发现分支——backups/ 同放 kernel.db.pre-chunks-dedup-<新> 与
    /// kernel.db.pre-badate-<新>，断言选中前者且 pre-badate 不干扰；无匹配目录/仅异
    /// 前缀断言 Err 提示 .backup
    #[test]
    fn locate_fresh_backup_auto_discovery_selects_dedup_prefix_and_refuses_when_absent() {
        let (_g, dir) = pin_home("bk");
        // 显式分支优先——本测只验自动发现分支，清 env（全局锁在手，无竞态）
        std::env::remove_var("ST_CHUNKS_DEDUP_BACKUP");
        let broot = std::path::Path::new(&dir).join("backups");
        // ① 无 backups 目录 → Err 提示 .backup
        let e1 = locate_fresh_backup(BACKUP_FRESH_SECS).unwrap_err();
        assert!(e1.contains(".backup"), "无备份目录拒绝并提示: {e1}");
        // ② 目录只有异前缀备份（pre-badate 同新鲜）→ 前缀不匹配仍拒
        std::fs::create_dir_all(&broot).unwrap();
        std::fs::write(broot.join("kernel.db.pre-badate-20261117090000"), b"x").unwrap();
        let e2 = locate_fresh_backup(BACKUP_FRESH_SECS).unwrap_err();
        assert!(e2.contains(".backup"), "仅异前缀备份仍拒: {e2}");
        // ③ 放入 pre-chunks-dedup 真目标 → 选中它且 pre-badate 不干扰
        std::fs::write(broot.join("kernel.db.pre-chunks-dedup-20261117100000"), b"bk").unwrap();
        let ok = locate_fresh_backup(BACKUP_FRESH_SECS).unwrap();
        assert!(ok.contains("kernel.db.pre-chunks-dedup-"), "自动发现选 dedup 前缀: {ok}");
        assert!(!ok.contains("pre-badate"), "pre-badate 不干扰: {ok}");
    }

    /// 陈旧备份拒绝：备份存在但超过新鲜窗 → 拒（防拿 ancient 备份充数裸跑）
    #[test]
    fn execute_refuses_stale_backup_via_max_age_injection() {
        // 守卫纯逻辑直测（now 注入免墙钟同秒竞态）：刚创建的备份 mtime≈now，
        // 注入 now=mtime+1h 且 max_age=0 → 判过窗拒
        let bk = std::env::temp_dir().join(format!("st-dedup-stale-{}.db", crate::obs::uuid_v4()));
        std::fs::write(&bk, b"old").unwrap();
        let mtime = std::fs::metadata(&bk).unwrap().modified().unwrap()
            .duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        let r = check_backup_fresh(bk.to_str().unwrap(), 0, mtime + 3600);
        assert!(r.is_err(), "过窗备份判陈旧拒: {r:?}");
        // 放行对照：同窗内 → 新鲜
        let r2 = check_backup_fresh(bk.to_str().unwrap(), BACKUP_FRESH_SECS, mtime);
        assert!(r2.is_ok(), "窗内备份放行: {r2:?}");
        // 窗界恰好相等放行（mtime+max_age == now 不严格小于）
        let r3 = check_backup_fresh(bk.to_str().unwrap(), 0, mtime);
        assert!(r3.is_ok(), "窗界等值放行: {r3:?}");
        // 不存在路径拒绝
        assert!(check_backup_fresh("/nowhere/no-such-backup.db", BACKUP_FRESH_SECS, mtime).is_err());
        let _ = std::fs::remove_file(&bk);
    }

    /// 执行核回滚：DELETE 中断（触发器 RAISE(ABORT)）→ 事务整体回滚，chunks 零变化
    #[test]
    fn execute_rolls_back_on_midway_delete_failure() {
        let (_g, _dir) = pin_home("rb");
        let mut conn = Connection::open(crate::conn::kernel_db()).unwrap();
        fx_chunks(&conn);
        let rows = fixture_rows();
        let stats = fixture_stats(&rows);
        for r in &rows { ins(&conn, r.id, &r.file, &r.space, &r.text); }
        let plan = plan_chunks_dedup(&rows, &stats);
        assert_eq!(plan.drop_pairs.len(), 4);
        // 注入中断：删除组A 冗余副本（drop 文件，确保在 DELETE 删除集内）时 RAISE(ABORT)
        // 语句中途炸（此前已删的行随事务回滚）
        conn.execute_batch(&format!(
            "CREATE TRIGGER chunks_dedup_boom BEFORE DELETE ON chunks \
             WHEN OLD.file = '{}' BEGIN SELECT RAISE(ABORT, 'inject'); END;",
            plan.drop_pairs[0].0)).unwrap();
        let total_before: i64 = conn.query_row("SELECT COUNT(*) FROM chunks", [], |r| r.get(0)).unwrap();
        let err = chunks_dedup_execute(&mut conn, &plan, false).unwrap_err();
        assert!(err.contains("回滚"), "删除失败上抛: {err}");
        let total_after: i64 = conn.query_row("SELECT COUNT(*) FROM chunks", [], |r| r.get(0)).unwrap();
        assert_eq!(total_after, total_before, "回滚后零净删");
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM chunks WHERE file LIKE '%-202611100001.md'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 3, "先扫到的组A 冗余副本也随事务回滚（部分删除不留半账）");
    }

    /// 执行期断言：实删行数 ≠ 计划块数（窗口期并发写入）→ 拒绝并回滚
    #[test]
    fn execute_refuses_when_deleted_count_mismatch_plan() {
        let (_g, _dir) = pin_home("mm");
        let mut conn = Connection::open(crate::conn::kernel_db()).unwrap();
        fx_chunks(&conn);
        let rows = fixture_rows();
        let stats = fixture_stats(&rows);
        for r in &rows { ins(&conn, r.id, &r.file, &r.space, &r.text); }
        let mut plan = plan_chunks_dedup(&rows, &stats);
        // 伪造计划偏大（模拟计划→执行窗口 autoimport 并发写入使实际可删行变少）
        plan.drop_chunks += 5;
        let total_before: i64 = conn.query_row("SELECT COUNT(*) FROM chunks", [], |r| r.get(0)).unwrap();
        let err = chunks_dedup_execute(&mut conn, &plan, false).unwrap_err();
        assert!(err.contains("已回滚"), "计数不符拒绝: {err}");
        let total_after: i64 = conn.query_row("SELECT COUNT(*) FROM chunks", [], |r| r.get(0)).unwrap();
        assert_eq!(total_after, total_before, "计数不符回滚零净删");
    }

    /// VACUUM 路径：execute+vacuum 提交后物理回收（小夹具秒回）
    #[test]
    fn execute_with_vacuum_flag_reports_vacuum_done() {
        let (_g, _dir) = pin_home("vac");
        let mut conn = Connection::open(crate::conn::kernel_db()).unwrap();
        fx_chunks(&conn);
        let rows = fixture_rows();
        let stats = fixture_stats(&rows);
        for r in &rows { ins(&conn, r.id, &r.file, &r.space, &r.text); }
        let plan = plan_chunks_dedup(&rows, &stats);
        let rep = chunks_dedup_execute(&mut conn, &plan, true).unwrap();
        assert_eq!(rep["vacuum"], true, "vacuum 完成态: {rep}");
        assert_eq!(rep["deleted_files"], 4);
    }

    /// db 物理形态三元组：(page_count, freelist_count, 文件 mtime)——vacuum-only
    /// 回收锚与零动库锚共用
    fn db_shape(conn: &Connection) -> (i64, i64, std::time::SystemTime) {
        let pages: i64 = conn.query_row("PRAGMA page_count", [], |r| r.get(0)).unwrap();
        let free: i64 = conn.query_row("PRAGMA freelist_count", [], |r| r.get(0)).unwrap();
        let mtime = std::fs::metadata(crate::conn::kernel_db()).unwrap().modified().unwrap();
        (pages, free, mtime)
    }

    /// 零删项三形态：
    /// ① 零删项 + 无 vacuum = 真空跑零动库（页数/freelist/mtime 三锚原封不动）；
    /// ② 零删项 + --vacuum 无备份 → 守卫仍拒（守卫语义对齐 execute——运维安全取舍）；
    /// ③ 零删项 + --vacuum 有新鲜备份 → VACUUM 独立执行纯物理回收（page_count 严格
    /// 下降 + freelist 清零 + 零行删锚）。
    /// 夹具：200 个唯一内容时间戳文件（每文件 1 块 256B vector）→ plan 零删项；
    /// 手删半数行造 free pages（模拟已清洗未 VACUUM 的碎片库）。
    #[test]
    fn vacuum_only_on_clean_corpus_reclaims_and_no_vacuum_leaves_db_untouched() {
        let (_g, _dir) = pin_home("vonly");
        let conn = Connection::open(crate::conn::kernel_db()).unwrap();
        fx_chunks(&conn);
        for i in 0..200i64 {
            let vec: Vec<u8> = (0..256u32).map(|j| (i as u8).wrapping_add(j as u8)).collect();
            conn.execute(
                "INSERT INTO chunks(id,file,section,type,date,text,vector,vector_i8,space_id) \
                 VALUES(?,?,?,?,?,?,?,?,?)",
                rusqlite::params![9000 + i,
                    format!("2026-11-12-session-codex-20261112{:04}", 100 + i as u32),
                    "sec", "session", "2026-11-12", format!("唯一内容块{i}"),
                    vec, vec.clone(), "default"]).unwrap();
        }
        conn.execute("DELETE FROM chunks WHERE id % 2 = 0", []).unwrap();
        let shape0 = db_shape(&conn);
        assert!(shape0.1 > 0, "夹具须有 free pages 才能锚 VACUUM 回收（free={})", shape0.1);
        let set_bk = |g: &str| {
            let bk = std::env::temp_dir().join(format!("st-dedup-bkv-{g}-{}.db", crate::obs::uuid_v4()));
            std::fs::write(&bk, b"backup").unwrap();
            std::env::set_var("ST_CHUNKS_DEDUP_BACKUP", bk.to_str().unwrap());
            bk
        };

        // ① 零删项 + 无 vacuum：真空跑零动库（若此形态误跑 VACUUM，页数必降——锚有效）
        let bk = set_bk("noop");
        let rep0 = chunks_dedup_run(true, false).unwrap();
        std::env::remove_var("ST_CHUNKS_DEDUP_BACKUP");
        assert_eq!(rep0["deleted_files"], 0);
        assert_eq!(rep0["vacuum"], false);
        assert!(rep0["note"].as_str().unwrap().contains("未动库"), "no-op note 保持: {rep0}");
        let shape1 = db_shape(&conn);
        assert_eq!(shape1.0, shape0.0, "无 vacuum 页数不动（零动库锚）");
        assert_eq!(shape1.1, shape0.1, "无 vacuum freelist 不动");
        assert_eq!(shape1.2, shape0.2, "无 vacuum 文件 mtime 不动（零写锚）");
        let _ = std::fs::remove_file(&bk);

        // ② 零删项 + --vacuum：无备份 → 守卫先拒（守卫对 vacuum-only 同样生效）
        let err = chunks_dedup_run(true, true).unwrap_err();
        assert!(err.contains(".backup"), "vacuum-only 无备份拒绝并提示 .backup: {err}");

        // ③ 新鲜备份在位 → VACUUM 纯物理回收（页数下降 + freelist 清零 + 零行删）
        let bk = set_bk("vac");
        let rep = chunks_dedup_run(true, true).unwrap();
        std::env::remove_var("ST_CHUNKS_DEDUP_BACKUP");
        assert_eq!(rep["mode"], "execute");
        assert_eq!(rep["deleted_files"], 0, "零删项: {rep}");
        assert_eq!(rep["deleted_chunks"], 0);
        assert_eq!(rep["vacuum"], true, "vacuum-only 执行完成态: {rep}");
        assert!(rep["note"].as_str().unwrap().contains("纯物理回收"), "回收 note: {rep}");
        let shape2 = db_shape(&conn);
        assert!(shape2.0 < shape0.0, "VACUUM 页数下降锚: {} → {}", shape0.0, shape2.0);
        assert_eq!(shape2.1, 0, "VACUUM 后 freelist 清零");
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM chunks", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 100, "vacuum 不删数据（行数零变化）");
        let _ = std::fs::remove_file(&bk);
    }

    /// 只读快照数字锚（调查第一段结论固化——plan 对快照口径的量化回归锚，
    /// 用小夹具等比形态锁行为，不触真库）
    #[test]
    fn module_criterion_documented_for_report() {
        // 锚定模块头注调查数字在 json 报告形态里的语义：criterion/keep_rule 字段
        let rows = fixture_rows();
        let stats = fixture_stats(&rows);
        let plan = plan_chunks_dedup(&rows, &stats);
        let rep = dry_run_report(&plan, false);
        assert!(rep["criterion"].as_str().unwrap().contains("file-level-content-hash"));
        let kr = rep["keep_rule"].as_str().unwrap();
        assert!(kr.contains("非时间戳"), "keep_rule 保留准则声明: {kr}");
        assert!(kr.contains("space_id"), "keep_rule 须声明跨空间不连坐（中-1）: {kr}");
        assert!(kr.contains("sid 段"), "keep_rule 须声明 sid 段排序键（低-3）: {kr}");
        assert_eq!(rep["writes"], 0);
    }
}
