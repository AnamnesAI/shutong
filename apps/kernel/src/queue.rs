// ═══ 结构重构 自 kernel 单体按横幅分区搬移（保持原有行为）═══
// 模块：queue
// 去 `use crate:*;` 过渡 glob，显式导入真实引用项（依赖：根/agent/auth/
// conn/ingest/kg/llm/obs/retrieval/rules_api/util 十一处，共 49 项）。本模块无自有路由注册，
// 遗留 axum 预导入四行（Json/Html/any/delete/get/post）经编译器核实为死导入，随之
// 移除；裸 llm_chat 三处调用（压缩/图谱抽取/社区摘要）显式绑定 agent 同步版 Option<String>
// 口径不变（llm.rs async 版未在根重导出，不受影响）。仅测试段引用的 argv_finalize 在
// queue_timeout_tests 内就地 use（该 mod 另有多项 super 依赖，use super:* 保留不受影响）。
// fnv1a64 迁出 util.rs；now_utc 改由 util 供给；NATIVE_AUTOMATION_CONTEXT 改指
// crate:llm（自 sync 迁入）——对 sync 的依赖解除
// M1告警清理：下述死导入（PROTECTED_MEMORY_TYPES/Path/gguf_path/
// ensure_pending/llm_chat_json/llm_chat/wiki_generate/read_config/ingest 七项/kg
// detect_communities_in/obs 六项/retrieval 八项/rules_api 两项/fnv1a64+mem_db）经
// cargo check --lib 逐项核实本模块零引用（含 784 行起测试段）后删除；保留项均编译确认在用。
use crate::Connection;
use crate::auth::{token_budget_check, token_retry_after_secs};
use crate::conn::{data_file, kernel_db};
use crate::log::log_event;
use crate::obs::uuid_v4;
use crate::llm::NATIVE_AUTOMATION_CONTEXT;
use crate::util::{now_utc, qr_noise, row_ok};


// ═══ ：任务队列执行器 + 每日刷新链（内核定时器） ═══
// 存储沿用 data/queue.db（同库同表沿旧执行器），flock 同一把锁——
// 新旧执行器互斥，绝不双跑。
// job 体仍是脚本 argv（D19 胶水豁免，逐个原生化另列）；refresh_kernel 走原生链：
// 旧导出中转 → 自调 import --delta / import-chunks / entities。

pub(crate) const AUTOMATION_KINDS: &[(&str, &str)] = &[
    ("ingest", "语料入库"),
    ("entities_rebuild", "实体层重建（手动型：修复/迁移场景）"),
    ("memory_health", "记忆健康巡检（含 unverified 降权第⑥族）"),
    ("crystal", "知识结晶"),
    ("followup_scan", "到点跟进扫描"),
    ("graph_index", "图谱增量抽取"),
    ("import_inbox", "语料入库"),
    ("source_distill", "源记忆提炼（批量·每轮5文件）"),
    ("refresh_kernel", "刷新内核库"),
    // 日链四件补注册——原不在注册表（无任务卡/无预算面/MCP queue_add
    // 不可达），sync_legacy_runs 为其生成悬空 definition_id 行
    ("daily_briefing", "每日简报"),
    ("insights", "洞察检测"),
    ("wiki_auto", "Wiki 正文补全"),
    ("review_detect", "审阅三检测器"),
    // 审阅到期自动裁决——宽限期到点的 open 票按矩阵自动处置，须在日链 review_detect 之前跑
    ("review_auto", "审阅到期自动裁决"),
    // Wiki 月度滚动维护：陈旧度驱动 top-N force 重生，防文档陈旧积压。与 wiki_auto 分工不同：
    // wiki_auto=pagerank 补新页（cached 跳过）；本 kind=存量页 force 重生。
    // 调度走 automation_schedules monthly@1@03:37（init_run_schema 首启种排程，缺省开；
    // 避开 03:07 每日链；用户 pause/删排程后重启不复活；定义+排程同事务原子对，种子行
    // 写失败回滚定义、下次重启自动重试——）。手动触发 queue_add
    // kind=wiki_roll（--dry-run 只出选型报告零重生）。
    ("wiki_roll", "Wiki 月度滚动维护（陈旧度 top-N 重生）"),
    // 按空间和文件内容去重，保留可恢复的完整副本。
    ("chunks_dedup", "存量重复会话块清洗（文件级·干跑默认）"),
    // 评审摘除（裁决依据见 docs/TASK-AUDIT 或 commit 说明）：
    // memory_aging：并入 memory_health 第⑥族（每轮 20 条上限消化 214 条存量）
    // kg_retry：与 graph_index 共用任务体且永不 reset 死信，独立 kind 恒 no-op
    // sleep_maintenance：与 health ③ 软归档重叠且更激进，史上唯一运行被用户取消
    // compact：缺省关+零运行+与 sleep/health 三重重叠（2264 条库上 LLM 合并过度设计）
    // community_summaries：零消费方（全库无 UI/API 读 community_summaries 表）
    // wiki_batch/wiki_regen：被 wiki_auto 覆盖 / force=false 假重生成（语义破损）
    // shadow_report：影子 HNSW 实验已退役（对账日报停排，保留 jobs 历史排水兼容与历史只读端点）。
];

pub(crate) fn run_status_from_legacy(status: &str) -> &'static str {
    match status {
        "queued" => "queued",
        "running" => "running",
        "done" => "completed",
        "failed" => "failed",
        "degraded" => "degraded",
        "cancelled" | "killed" => "stopped",
        _ => "unknown",
    }
}

pub(crate) fn schedule_next_at(expression: &str, timezone: &str, after: chrono::DateTime<chrono::Utc>) -> Result<String, String> {
    use chrono::{Datelike, TimeZone, Timelike};
    // 首版只开放产品实际部署时区，避免把不完整 DST 处理伪装成通用时区支持。
    if timezone != "Asia/Shanghai" {
        return Err("unsupported timezone; currently only Asia/Shanghai is available".into());
    }
    let offset = chrono::FixedOffset::east_opt(8 * 3600).unwrap();
    let local = after.with_timezone(&offset);
    let next = if expression == "hourly" {
        local.with_minute(0).and_then(|v| v.with_second(0)).and_then(|v| v.with_nanosecond(0))
            .map(|v| v + chrono::Duration::hours(1))
            .ok_or_else(|| "cannot calculate next hourly run".to_string())?
    } else if let Some(raw) = expression.strip_prefix("every:").and_then(|v| v.strip_suffix('m')) {
        let minutes = raw.parse::<i64>().map_err(|_| "invalid every:Nm schedule".to_string())?;
        if !(1..=10_080).contains(&minutes) {
            return Err("schedule interval must be 1..10080 minutes".into());
        }
        local + chrono::Duration::minutes(minutes)
    } else if let Some(raw) = expression.strip_prefix("daily@") {
        let (hour, minute) = raw.split_once(':').ok_or_else(|| "daily schedule must be daily@HH:MM".to_string())?;
        let hour = hour.parse::<u32>().map_err(|_| "invalid daily hour".to_string())?;
        let minute = minute.parse::<u32>().map_err(|_| "invalid daily minute".to_string())?;
        if hour > 23 || minute > 59 {
            return Err("daily time is out of range".into());
        }
        let date = local.date_naive();
        let candidate = offset.with_ymd_and_hms(date.year(), date.month(), date.day(), hour, minute, 0)
            .single().ok_or_else(|| "cannot calculate daily schedule".to_string())?;
        if candidate > local { candidate } else { candidate + chrono::Duration::days(1) }
    } else if let Some(raw) = expression.strip_prefix("weekly@") {
        // weekly@Dow@HH:MM（Dow=Mon..Sun 三字母）。周内差取模映射到
        // 0..=6 天；本周该日时刻已过则进位 +7 天。只此一处消费 chrono:Weekday。
        let (dow, hm) = raw.split_once('@')
            .ok_or_else(|| "weekly schedule must be weekly@Mon@HH:MM".to_string())?;
        let wd = match dow {
            "Mon" => chrono::Weekday::Mon, "Tue" => chrono::Weekday::Tue,
            "Wed" => chrono::Weekday::Wed, "Thu" => chrono::Weekday::Thu,
            "Fri" => chrono::Weekday::Fri, "Sat" => chrono::Weekday::Sat,
            "Sun" => chrono::Weekday::Sun,
            _ => return Err("weekly day must be Mon..Sun".into()),
        };
        let (hour, minute) = hm.split_once(':')
            .ok_or_else(|| "weekly schedule must be weekly@Mon@HH:MM".to_string())?;
        let hour = hour.parse::<u32>().map_err(|_| "invalid weekly hour".to_string())?;
        let minute = minute.parse::<u32>().map_err(|_| "invalid weekly minute".to_string())?;
        if hour > 23 || minute > 59 {
            return Err("weekly time is out of range".into());
        }
        let date = local.date_naive();
        let days_ahead = (wd.num_days_from_monday() as i64
            - date.weekday().num_days_from_monday() as i64).rem_euclid(7);
        let candidate_date = date + chrono::Duration::days(days_ahead);
        let candidate = offset.with_ymd_and_hms(candidate_date.year(), candidate_date.month(),
            candidate_date.day(), hour, minute, 0)
            .single().ok_or_else(|| "cannot calculate weekly schedule".to_string())?;
        if candidate > local { candidate } else { candidate + chrono::Duration::days(7) }
    } else if let Some(raw) = expression.strip_prefix("monthly@") {
        // monthly@D@HH:MM（D=1..31 当月第几日；月内无该日（如 2 月遇 31）按月末钳制）。
        // Wiki 月度滚动维护引入——与 daily/weekly 同型扩展，仍只此一处
        // 消费 chrono 月算术。当日该时刻已过则进位到下月（同日钳制语义）。
        let (day_raw, hm) = raw.split_once('@')
            .ok_or_else(|| "monthly schedule must be monthly@D@HH:MM".to_string())?;
        let day = day_raw.parse::<u32>().map_err(|_| "invalid monthly day".to_string())?;
        if !(1..=31).contains(&day) {
            return Err("monthly day must be 1..31".into());
        }
        let (hour, minute) = hm.split_once(':')
            .ok_or_else(|| "monthly schedule must be monthly@D@HH:MM".to_string())?;
        let hour = hour.parse::<u32>().map_err(|_| "invalid monthly hour".to_string())?;
        let minute = minute.parse::<u32>().map_err(|_| "invalid monthly minute".to_string())?;
        if hour > 23 || minute > 59 {
            return Err("monthly time is out of range".into());
        }
        // 月内第 D 日：超月长则钳到月末（days_in_month）
        let at_day = |y: i32, m: u32| -> chrono::NaiveDate {
            let last = chrono::NaiveDate::from_ymd_opt(y, m, 1)
                .and_then(|d| d.checked_add_months(chrono::Months::new(1)))
                .map(|next| next.pred_opt())
                .flatten()
                .unwrap_or_else(|| chrono::NaiveDate::from_ymd_opt(y, m, 28).unwrap());
            chrono::NaiveDate::from_ymd_opt(y, m, day.min(last.day())).unwrap_or(last)
        };
        let build = |d: chrono::NaiveDate| -> Option<chrono::DateTime<chrono::FixedOffset>> {
            offset.with_ymd_and_hms(d.year(), d.month(), d.day(), hour, minute, 0).single()
        };
        let date = local.date_naive();
        let this_month = build(at_day(date.year(), date.month()));
        let candidate = match this_month {
            Some(c) if c > local => c,
            _ => {
                // 本月已过（或构造异常）：进位下月
                let (y, m) = if date.month() == 12 { (date.year() + 1, 1) }
                    else { (date.year(), date.month() + 1) };
                build(at_day(y, m)).ok_or_else(|| "cannot calculate monthly schedule".to_string())?
            }
        };
        candidate
    } else {
        return Err("unsupported schedule; use hourly, every:Nm, daily@HH:MM, weekly@Mon@HH:MM, or monthly@D@HH:MM".into());
    };
    Ok(next.to_rfc3339())
}

pub(crate) fn automatic_budget_block(conn: &Connection, definition_id: &str, now: chrono::DateTime<chrono::Utc>) -> Option<&'static str> {
    let config: String = conn.query_row(
        "SELECT config_json FROM automation_definitions WHERE id=?", [definition_id], |r| r.get(0),
    ).unwrap_or_else(|_| "{}".into());
    let config: serde_json::Value = serde_json::from_str(&config).unwrap_or_else(|_| serde_json::json!({}));
    // 真源从 automation_usage 换 llm_usage（channel='automatic'，与 llm_chat_as
    // chokepoint 同池同口径）——automation_usage 仅在 run 归因在场时入账，覆盖不全；
    // llm_usage 是全部云调用的一条不漏账本。cutoff 由入参 now 推（测试锚定固定时刻）。
    let sum = |since: chrono::DateTime<chrono::Utc>| -> i64 {
        conn.query_row(
            "SELECT COALESCE(SUM(tokens_in + tokens_out),0) FROM llm_usage
             WHERE channel='automatic' AND ts >= ?1",
            [since.to_rfc3339()], |r| r.get(0),
        ).inspect_err(qr_noise).unwrap_or(0)
    };
    let used_1h = sum(now - chrono::Duration::hours(1));
    let used_24h = sum(now - chrono::Duration::hours(24));
    let limit_1h = config["budget_1h_tokens"].as_i64().unwrap_or(0);
    let limit_24h = config["budget_24h_tokens"].as_i64().unwrap_or(0);
    if limit_1h > 0 && used_1h >= limit_1h {
        Some("budget_1h_exceeded")
    } else if limit_24h > 0 && used_24h >= limit_24h {
        Some("budget_24h_exceeded")
    } else {
        None
    }
}

/// BE-RUN-01：定义级预算快照——口径与 automatic_budget_block 门禁一致
///（automatic 通道全局 1h/24h 用量，limits 取本定义 config；limit<=0 视为不设限，remaining 为 null）。
pub(crate) fn automation_budget_snapshot(conn: &Connection, definition_id: &str, now: chrono::DateTime<chrono::Utc>) -> Option<serde_json::Value> {
    let config: String = conn.query_row(
        "SELECT config_json FROM automation_definitions WHERE id=?", [definition_id], |r| r.get(0),
    ).inspect_err(qr_noise).ok()?;
    let config: serde_json::Value = serde_json::from_str(&config).unwrap_or_else(|_| serde_json::json!({}));
    // 与 automatic_budget_block 同步换 llm_usage 真源（快照/门禁口径必须一致）
    let sum = |since: chrono::DateTime<chrono::Utc>| -> i64 {
        conn.query_row(
            "SELECT COALESCE(SUM(tokens_in + tokens_out),0) FROM llm_usage
             WHERE channel='automatic' AND ts >= ?1",
            [since.to_rfc3339()], |r| r.get(0),
        ).inspect_err(qr_noise).unwrap_or(0)
    };
    let used_1h = sum(now - chrono::Duration::hours(1));
    let used_24h = sum(now - chrono::Duration::hours(24));
    let limit_1h = config["budget_1h_tokens"].as_i64().unwrap_or(0);
    let limit_24h = config["budget_24h_tokens"].as_i64().unwrap_or(0);
    let max_steps = config["max_steps"].as_i64().unwrap_or(0);
    let remaining = |limit: i64, used: i64| -> serde_json::Value {
        if limit > 0 { serde_json::json!(std::cmp::max(0, limit - used)) } else { serde_json::Value::Null }
    };
    Some(serde_json::json!({
        "definition_id": definition_id,
        "limits": {"budget_1h_tokens": limit_1h, "budget_24h_tokens": limit_24h, "max_steps": max_steps},
        "used": {"tokens_1h": used_1h, "tokens_24h": used_24h},
        "remaining": {"tokens_1h": remaining(limit_1h, used_1h), "tokens_24h": remaining(limit_24h, used_24h)},
        "would_block": automatic_budget_block(conn, definition_id, now)
    }))
}

/// BE-RUN-01：在既有 queue.db 上只追加控制面表，jobs 仍是唯一执行队列。
pub(crate) fn init_run_schema(conn: &Connection) -> Result<(), rusqlite::Error> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS automation_definitions(
           id TEXT PRIMARY KEY, kind TEXT NOT NULL, label TEXT NOT NULL,
           status TEXT NOT NULL DEFAULT 'draft', enabled INTEGER NOT NULL DEFAULT 0,
           version INTEGER NOT NULL DEFAULT 1, config_json TEXT NOT NULL DEFAULT '{}',
           authority_snapshot TEXT NOT NULL DEFAULT '', created_at TEXT NOT NULL,
           updated_at TEXT NOT NULL);
         CREATE TABLE IF NOT EXISTS automation_schedules(
           definition_id TEXT PRIMARY KEY, schedule TEXT NOT NULL DEFAULT '',
           timezone TEXT NOT NULL DEFAULT 'Asia/Shanghai', next_run_at TEXT NOT NULL DEFAULT '',
           last_enqueued_at TEXT NOT NULL DEFAULT '', FOREIGN KEY(definition_id) REFERENCES automation_definitions(id));
         CREATE TABLE IF NOT EXISTS automation_runs(
           id TEXT PRIMARY KEY, definition_id TEXT NOT NULL, legacy_job_id INTEGER UNIQUE,
           trigger_kind TEXT NOT NULL DEFAULT 'legacy', status TEXT NOT NULL,
           idempotency_key TEXT NOT NULL DEFAULT '',
           input_hash TEXT NOT NULL DEFAULT '', phase TEXT NOT NULL DEFAULT '',
           tokens INTEGER NOT NULL DEFAULT 0, steps INTEGER NOT NULL DEFAULT 0,
           output_uri TEXT NOT NULL DEFAULT '', error_code TEXT NOT NULL DEFAULT '',
           created_at TEXT NOT NULL DEFAULT '', started_at TEXT NOT NULL DEFAULT '',
           finished_at TEXT NOT NULL DEFAULT '');
         CREATE TABLE IF NOT EXISTS automation_usage(
           id INTEGER PRIMARY KEY AUTOINCREMENT, run_id TEXT NOT NULL, ts TEXT NOT NULL,
           channel TEXT NOT NULL CHECK(channel IN ('automatic','interactive')),
           tokens INTEGER NOT NULL DEFAULT 0, steps INTEGER NOT NULL DEFAULT 0,
           purpose TEXT NOT NULL DEFAULT '');
         CREATE INDEX IF NOT EXISTS idx_automation_runs_definition_created
           ON automation_runs(definition_id,created_at DESC);
         CREATE INDEX IF NOT EXISTS idx_automation_definitions_kind
           ON automation_definitions(kind);
         CREATE INDEX IF NOT EXISTS idx_automation_usage_ts_channel
           ON automation_usage(ts,channel);",
    )?;
    let has_idempotency: i64 = conn.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('automation_runs') WHERE name='idempotency_key'",
        [], |r| r.get(0),
    ).inspect_err(qr_noise).unwrap_or(0);
    if has_idempotency == 0 {
        conn.execute_batch(
            "ALTER TABLE automation_runs ADD COLUMN idempotency_key TEXT NOT NULL DEFAULT '';",
        )?;
    }
    conn.execute_batch(
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_automation_runs_idempotency
           ON automation_runs(idempotency_key) WHERE idempotency_key!='';",
    )?;
    let now = now_utc();
    // Wiki 月度滚动维护缺省排程判定点：定义 seeding 前先记「升级前是否已存在」——
    // 仅「本轮新创建」（升级首启/新装）才种 monthly@1@03:37 缺省排程（规范「缺省开」）；
    // 此后用户 pause/删排程重启不复活。
    let wiki_roll_pre_existed: bool = conn.query_row(
        "SELECT 1 FROM automation_definitions WHERE id='builtin:wiki_roll'", [], |_| Ok(()),
    ).is_ok();
    for (kind, label) in AUTOMATION_KINDS {
        let id = format!("builtin:{kind}");
        // wiki_roll 走「定义 INSERT + 缺省排程
        // seed」原子对（同事务）——旧实现两步各自 autocommit，定义先落库、种子行写
        // 失败（或中途崩溃）后本判定下次启动恒 true → 排程永不再种，注释「下次重启
        // 重试」失实。事务化后种子行写失败 → 定义一并回滚，下次重启 pre_existed=false
        // 自动重试 seeding。其余 kind 维持逐条 autocommit（无配对写入，无需事务）。
        if *kind == "wiki_roll" && !wiki_roll_pre_existed {
            if let Err(e) = seed_wiki_roll_definition_and_schedule(conn, &id, label, &now) {
                log_event("warn", "automation",
                    &format!("wiki_roll definition and default schedule rolled back (will retry seeding on next restart): {e}"));
            }
            continue;
        }
        conn.execute(
            "INSERT OR IGNORE INTO automation_definitions(
               id,kind,label,status,enabled,version,config_json,authority_snapshot,created_at,updated_at)
             VALUES(?,?,?,'active',1,1,'{}',?, ?, ?)",
            rusqlite::params![id, kind, label, "{\"source\":\"legacy-local\",\"scope\":\"local\"}", now, now],
        )?;
    }
    // seed 同步化——注册表摘除的 kind（如 eval_run）其 builtin 定义一并下线，
    // 否则 UI 任务台仍可触发旧任务。只清 builtin: 前缀，用户自定义定义不动。
    let live: Vec<String> = AUTOMATION_KINDS.iter().map(|(k, _)| k.to_string()).collect();
    let mut del = conn.prepare(
        "DELETE FROM automation_definitions WHERE id LIKE 'builtin:%' AND kind NOT IN          (SELECT value FROM json_each(?1))")?;
    del.execute(rusqlite::params![serde_json::to_string(&live).unwrap()])?;
    sync_legacy_runs(conn)?;
    Ok(())
}

/// wiki_roll「定义 INSERT + 缺省排程 seed」原子对。
/// 返回：Ok(true)=定义与排程均已落库；Ok(false)=定义已落库、排程未种且无须重试
/// （表达式计算失败=常量表达式代码级缺陷，或排程行已存在）——定义保持注册以保
/// automations API 可见、可手工补排程；Err=种子行写失败，事务已随 drop 回滚（定义
/// 未落库，下次重启 pre_existed=false 自动重试 seeding）。Err 不上抛 init（调用方
/// log 留痕续跑——本轮定义缺席属可观测降级，好过定义在而排程永缺的静默半完成态）。
fn seed_wiki_roll_definition_and_schedule(conn: &Connection, id: &str, label: &str,
    now: &str) -> Result<bool, rusqlite::Error> {
    // unchecked_transaction：借用 &Connection 即可建事务（api_native 同款先例）；
    // 任一步 Err 经 ? 早退时 tx drop=回滚，成功路径显式 commit——原子对同生共死
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "INSERT OR IGNORE INTO automation_definitions(
           id,kind,label,status,enabled,version,config_json,authority_snapshot,created_at,updated_at)
         VALUES(?,?,?,'active',1,1,'{}',?, ?, ?)",
        rusqlite::params![id, "wiki_roll", label,
            "{\"source\":\"legacy-local\",\"scope\":\"local\"}", now, now],
    )?;
    let seeded = seed_wiki_roll_schedule(&tx)?;
    tx.commit()?;
    Ok(seeded)
}

/// Wiki 月度滚动维护缺省排程：为刚创建的 builtin:wiki_roll
/// 定义补一条 monthly@1@03:37 排程（避开 03:07 每日链）。已有排程不覆盖（ON CONFLICT
/// DO NOTHING）。返回：Ok(true)=已种；Ok(false)=未种且无须重启重试（表达式计算失败
/// 常量表达式属代码级缺陷重试无意义，log 留痕；或排程行已存在——升级遗留孤儿
/// 排程行，尊重既有行）；Err=排程行写失败（调用方与定义 INSERT 同事务——回滚后下次
/// 重启自动重试。旧实现两步 autocommit 分属两事务，种子行写
/// 失败后定义已落库 → wiki_roll_pre_existed=true 永不再种，「下次重启重试」声明失实）。
pub(crate) fn seed_wiki_roll_schedule(conn: &Connection) -> Result<bool, rusqlite::Error> {
    const DEF_ID: &str = "builtin:wiki_roll";
    let next = match schedule_next_at("monthly@1@03:37", "Asia/Shanghai", chrono::Utc::now()) {
        Ok(v) => v,
        Err(e) => {
            log_event("warn", "automation",
                &format!("failed to compute wiki_roll default schedule expression (constant expression bug; \
                          retry skipped; definition remains registered for manual scheduling via automations API): {e}"));
            return Ok(false);
        }
    };
    let n = conn.execute(
        "INSERT INTO automation_schedules(definition_id,schedule,timezone,next_run_at)
         VALUES(?,'monthly@1@03:37','Asia/Shanghai',?)
         ON CONFLICT(definition_id) DO NOTHING",
        rusqlite::params![DEF_ID, next],
    )?;
    if n == 0 {
        log_event("info", "automation",
            "wiki_roll default schedule not seeded: schedule row already exists (preserving existing row)");
        return Ok(false);
    }
    log_event("info", "automation",
        &format!("wiki_roll default schedule seeded (monthly@1@03:37, next {next}) - enabled by default, pause via automations API"));
    Ok(true)
}

pub(crate) fn sync_legacy_runs(conn: &Connection) -> Result<(), rusqlite::Error> {
    let mut stmt = conn.prepare(
        "SELECT id,kind,status,COALESCE(created_at,''),COALESCE(started_at,''),
                COALESCE(finished_at,''),COALESCE(progress,''),COALESCE(exit_code,0)
         FROM jobs",
    )?;
    let rows: Vec<(i64, String, String, String, String, String, String, i64)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?)))?
        .flatten()
        .collect();
    drop(stmt);
    for (job_id, kind, legacy_status, created, started, finished, progress, exit_code) in rows {
        let status = run_status_from_legacy(&legacy_status);
        let error_code = if status == "failed" { format!("legacy_exit_{exit_code}") } else { String::new() };
        conn.execute(
            "INSERT INTO automation_runs(id,definition_id,legacy_job_id,trigger_kind,status,phase,error_code,created_at,started_at,finished_at)
             VALUES(?,?,?,'legacy',?,?,?,?,?,?)
             ON CONFLICT(legacy_job_id) DO UPDATE SET
               status=CASE WHEN automation_runs.status IN ('stopped','skipped','degraded')
                 THEN automation_runs.status ELSE excluded.status END,
               phase=CASE WHEN automation_runs.status IN ('stopped','skipped','degraded')
                 THEN automation_runs.phase ELSE excluded.phase END,
               error_code=CASE WHEN automation_runs.status IN ('stopped','skipped','degraded')
                 THEN automation_runs.error_code ELSE excluded.error_code END,
               started_at=excluded.started_at,finished_at=excluded.finished_at",
            rusqlite::params![format!("legacy:{job_id}"), format!("builtin:{kind}"), job_id,
                status, progress, error_code, created, started, finished],
        )?;
    }
    Ok(())
}

/// E4v10：queue 归一收口——v10 后队列表在 kernel.db（迁移见 merge_side_dbs_into_kernel；
/// 旧 queue.db 启动时并入归档）。fresh 安装直接在 kernel.db 建表（queue_conn 的 CREATE IF NOT EXISTS）。
pub(crate) fn queue_db_path() -> String { kernel_db() }

/// C-：全程 .ok? 吞错曾让打开/建表失败静默变 None，执行器拿到 None 直接退（停摆）。
/// 打开与建表失败现留痕（kernel.log + stderr）供排查；列补丁保持 .ok（列已存在是常态噪音）。
pub(crate) fn queue_conn() -> Option<Connection> {
    let c = match Connection::open(queue_db_path()) {
        Ok(c) => c,
        Err(e) => {
            log_event("error", "queue", &format!("failed to open queue.db: {e}"));
            eprintln!("[queue] queue.db 打开失败: {e}");
            return None;
        }
    };
    c.execute_batch("PRAGMA busy_timeout=5000;").ok();
    if let Err(e) = c.execute_batch("CREATE TABLE IF NOT EXISTS jobs(id INTEGER PRIMARY KEY AUTOINCREMENT,
        kind TEXT,label TEXT,argv TEXT,status TEXT DEFAULT 'queued',progress TEXT,
        pid INTEGER,exit_code INTEGER,created_at TEXT,started_at TEXT,finished_at TEXT,
        log TEXT DEFAULT '');") {
        log_event("error", "queue", &format!("failed to initialize queue jobs table: {e}"));
        eprintln!("[queue] queue jobs 表初始化失败: {e}");
        return None;
    }
    for sql in [
        "ALTER TABLE jobs ADD COLUMN retry_of INTEGER",
        "ALTER TABLE jobs ADD COLUMN attempt INTEGER NOT NULL DEFAULT 1",
        "ALTER TABLE jobs ADD COLUMN max_attempts INTEGER NOT NULL DEFAULT 1",
        "ALTER TABLE jobs ADD COLUMN next_attempt_at TEXT NOT NULL DEFAULT ''",
        "ALTER TABLE jobs ADD COLUMN dead_letter INTEGER NOT NULL DEFAULT 0",
    ] { c.execute(sql, []).ok(); }
    if let Err(e) = init_run_schema(&c) {
        log_event("error", "queue", &format!("failed to initialize run control-plane schema: {e}"));
        eprintln!("[queue] run 控制面 schema 初始化失败: {e}");
        return None;
    }
    Some(c)
}

/// budget_wait 放行上限提升（等待预算不算失败次数，但 attempt 仍如实记录谱系）
pub(crate) fn allowed_upgrade(allowed: &mut i64, attempt: i64) { *allowed = (*allowed).max(attempt + 1); }

pub(crate) fn enqueue_job_retry(conn: &Connection, jid: i64, manual: bool, budget_wait: bool) -> Result<i64, String> {
    let (kind, label, argv, status, retry_of, attempt):
        (String, String, String, String, Option<i64>, i64) = conn.query_row(
        "SELECT kind,COALESCE(label,''),COALESCE(argv,'[]'),status,retry_of,attempt FROM jobs WHERE id=?",
        [jid], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?))
    ).map_err(|_| format!("任务 {jid} 不存在"))?;
    if manual && !["failed", "killed", "cancelled"].contains(&status.as_str()) {
        return Err(format!("任务 {jid} 当前为 {status}，无需重试"));
    }
    let run: Option<(String, String, String)> = conn.query_row(
        "SELECT r.definition_id,r.trigger_kind,COALESCE(d.config_json,'{}') FROM automation_runs r
         JOIN automation_definitions d ON d.id=r.definition_id WHERE r.legacy_job_id=?",
        [jid], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)),
    ).ok();
    let cfg: serde_json::Value = run.as_ref().and_then(|r| serde_json::from_str(&r.2).ok())
        .unwrap_or_else(|| serde_json::json!({}));
    let mut allowed = if manual { attempt + 1 } else { 1 + cfg["max_retries"].as_i64().unwrap_or(2).clamp(0, 10) };
    // token 预算等待不消耗自动重试名额（等预算≠任务失败），但放行上限仍防无限新行
    if budget_wait && attempt >= allowed { allowed_upgrade(&mut allowed, attempt); }
    if !manual && !budget_wait && attempt >= allowed {
        conn.execute("UPDATE jobs SET dead_letter=1 WHERE id=?", [jid]).inspect_err(|e| log_event("warn", "db-write", &e.to_string())).ok();
        conn.execute("UPDATE automation_runs SET phase='重试耗尽，待人工处理',error_code='retries_exhausted' WHERE legacy_job_id=?", [jid]).inspect_err(|e| log_event("warn", "db-write", &e.to_string())).ok();
        return Err("自动重试次数已耗尽".into());
    }
    let next_attempt = if budget_wait {
        let wait = token_retry_after_secs().unwrap_or(1_800).min(86_400) as i64;
        (chrono::Utc::now() + chrono::Duration::seconds(wait))
            .format("%Y-%m-%dT%H:%M:%S+00:00").to_string()
    } else if manual { now_utc() } else {
        let base = cfg["retry_backoff_seconds"].as_i64().unwrap_or(60).clamp(5, 86400);
        let factor = 1_i64.checked_shl((attempt.saturating_sub(1) as u32).min(10)).unwrap_or(1024);
        (chrono::Utc::now() + chrono::Duration::seconds(base.saturating_mul(factor)))
            .format("%Y-%m-%dT%H:%M:%S+00:00").to_string()
    };
    let root = retry_of.unwrap_or(jid);
    let new_attempt = attempt + 1;
    conn.execute(
        "INSERT INTO jobs(kind,label,argv,status,created_at,retry_of,attempt,max_attempts,next_attempt_at)
         VALUES(?,?,?,'queued',?,?,?,?,?)",
        rusqlite::params![kind,label,argv,now_utc(),root,new_attempt,allowed,next_attempt],
    ).map_err(|e| e.to_string())?;
    let new_jid = conn.last_insert_rowid();
    if let Some((definition_id, trigger, _)) = run {
        let retry_key = if manual { format!("manual-retry:{jid}:{}", uuid_v4()) }
            else { format!("retry:{root}:{new_attempt}") };
        conn.execute(
            "INSERT INTO automation_runs(id,definition_id,legacy_job_id,trigger_kind,status,idempotency_key,phase,created_at)
             VALUES(?,?,?,?,'queued',?,?,?)",
            rusqlite::params![format!("run:{}",uuid_v4()),definition_id,new_jid,
                if manual{"retry"}else{trigger.as_str()},retry_key,
                if manual{"人工补跑"}else{"等待自动重试"},now_utc()],
        ).map_err(|e| e.to_string())?;
    }
    Ok(new_jid)
}

pub(crate) fn maybe_retry_automatic(conn: &Connection, jid: i64) {
    if let Ok(trigger) = conn.query_row(
        "SELECT trigger_kind FROM automation_runs WHERE legacy_job_id=?", [jid], |r| r.get::<_, String>(0)) {
        if trigger == "automatic" {
            // 失败时预算正被拦≈因预算而败——按恢复时刻延排且不计重试次数（等待≠失败）
            let budget_wait = token_budget_check().is_err();
            if budget_wait { log_event("info", "budget", "automation job paused due to token budget; will resume automatically when window resets"); }
            let _ = enqueue_job_retry(conn, jid, false, budget_wait);
            return; // 真实 automatic 伴随行走既有重试通道，不走 timer 补排（两通道互斥）
        }
        // 'legacy' 是 sync_legacy_runs 给每个 job 补的合成影子行（非真实伴随），
        // 曾在此无条件 return——timer 补排通道在生产被短路成死代码（单测夹具 automation_runs
        // 空表绕过该前置，绿是假阴性）。legacy 影子放行落入 timer 补排。
        if trigger != "legacy" { return; }
    }
    maybe_requeue_timer_job(conn, jid);
}

/// C-：定时链失败重试通道——refresh_timer_loop 每日链入队的是裸 jobs（无 automation_runs
/// 伴随行），此前失败即终态，当天该件不再跑。此处补一次固定延迟重排。约束：
/// 识别：只认每日链 10 个 kind（refresh_timer_loop/daily_chain_enqueue 实际入队字符串，
/// 注意是 insights/crystal 而非别名 insights_scan/crystal_suggest； 补
/// followup_scan—— 评审 J/M 已恢复其入队但漏登本表，失败即终态无补跑；
/// 补 review_auto； 补 source_distill——挂日链后同享失败补跑；
/// 影子退役摘除 shadow_report——历史排队行失败即终态，不再 30min 补跑
/// （该 kind 已停止排程，重排无意义；drain 语义见 AUTOMATION_KINDS 摘除注记）；
/// 其他裸 jobs（ingest 等）语义不变；
/// 最多 1 次：本行 retry_of 非空、attempt>1、或已有重排子行三者任一命中即不排——
/// 用既有谱系列判重，不加新列、不引入 automation_runs 行（轻量版）；
/// 延迟 30min：复用 jobs.next_attempt_at 既有机制（runner 取任务已过滤
/// datetime(next_attempt_at)<=now），不动 created_at 排序语义。
pub(crate) fn maybe_requeue_timer_job(conn: &Connection, jid: i64) {
// T3补 graph_index——挂日链后与其他日链件同享失败单次
    // 30min 重排（原事件驱动裸 job 失败即终态；起事件停发后停摆且无补跑）
    const TIMER_KINDS: [&str; 11] = ["refresh_kernel", "memory_health",
        "daily_briefing", "insights", "crystal", "wiki_auto", "review_detect", "review_auto",
        "followup_scan", "source_distill", "graph_index"];
    let (kind, retry_of, attempt, children): (String, Option<i64>, i64, i64) = match conn.query_row(
        "SELECT j.kind, j.retry_of, j.attempt,
            (SELECT COUNT(*) FROM jobs c WHERE c.retry_of=j.id)
         FROM jobs j WHERE j.id=?", [jid],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))) {
        Ok(v) => v,
        Err(_) => return, // 行已不在（被清理）无需重排
    };
    if !TIMER_KINDS.contains(&kind.as_str()) { return; }
    if retry_of.is_some() || attempt > 1 || children > 0 { return; } // 已重排过，不无限
    let next = (chrono::Utc::now() + chrono::Duration::seconds(1_800))
        .format("%Y-%m-%dT%H:%M:%S+00:00").to_string();
    let n = conn.execute(
        "INSERT INTO jobs(kind,label,argv,status,created_at,retry_of,attempt,max_attempts,next_attempt_at)
         SELECT kind,COALESCE(label,''),COALESCE(argv,'[]'),'queued',?1,?2,2,2,?3 FROM jobs WHERE id=?2",
        rusqlite::params![now_utc(), jid, next],
    ).inspect_err(|e| log_event("warn", "queue", &format!("#{jid} timer requeue failed: {e}"))).unwrap_or(0);
    if n > 0 {
        log_event("info", "queue", &format!("#{jid} [{kind}] timer chain failed, requeued for retry in 30min"));
        eprintln!("[queue] #{jid} [{kind}] 定时链失败，已重排 30min 后补跑一次");
    }
}

/// LLM 花费快照（次数, tokens）——run_native_queue_job 前后差值归因到任务
/// （队列串行消费是既定红线，时间快照差值归属可靠）
pub(crate) fn llm_usage_snapshot() -> (i64, i64) {
    Connection::open(kernel_db()).map(|c| { let _ = c.execute_batch("PRAGMA busy_timeout=8000;"); c }).ok().and_then(|c| c.query_row(
        "SELECT COUNT(*), COALESCE(SUM(tokens_in+tokens_out),0) FROM llm_usage",
        [], |r| Ok((r.get(0)?, r.get(1)?))).ok()).unwrap_or((0, 0))
}

/// 按 source 聚合 LLM 用量（source → (次数, tokens)）——任务级模型归因的纯查询侧，
/// 与 llm_usage_snapshot 同源同库（usage.db，只读）
pub(crate) fn llm_usage_by_source() -> std::collections::BTreeMap<String, (i64, i64)> {
    let mut out = std::collections::BTreeMap::new();
    if let Ok(conn) = Connection::open(kernel_db()).map(|c| { let _ = c.execute_batch("PRAGMA busy_timeout=8000;"); c }).map(|c| { let _ = c.execute_batch("PRAGMA busy_timeout=8000;"); c }) {
        if let Ok(mut stmt) = conn.prepare(
            "SELECT COALESCE(source,''), COUNT(*), COALESCE(SUM(tokens_in+tokens_out),0) \
             FROM llm_usage GROUP BY 1")
        {
            let rows: Vec<(String, i64, i64)> = stmt.query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?))
            }).map(|it| it.filter_map(row_ok).collect()).unwrap_or_default();
            for (source, calls, tokens) in rows { out.insert(source, (calls, tokens)); }
        }
    }
    out
}

/// 任务级模型归因——两份 by_source 快照差分格式化为紧凑串，
/// 如 `glm-4.7×2/12.3k,kimi-k2×1/8.1k`（source 去 `rust:` 前缀；tokens k 缩写保留 1 位小数；
/// 零消耗/无差量=空串；负差量按 0 钳位，防串行窗口外写入导致倒挂）
pub(crate) fn llm_usage_diff_models(before: &std::collections::BTreeMap<String, (i64, i64)>,
                         after: &std::collections::BTreeMap<String, (i64, i64)>) -> String {
    let mut parts: Vec<String> = Vec::new();
    for (source, &(c1, t1)) in after {
        let &(c0, t0) = before.get(source).unwrap_or(&(0, 0));
        let (d_calls, d_tokens) = ((c1 - c0).max(0), (t1 - t0).max(0));
        if d_calls == 0 && d_tokens == 0 { continue; }
        let model = source.strip_prefix("rust:").unwrap_or(source);
        parts.push(format!("{model}×{d_calls}/{:.1}k", d_tokens as f64 / 1000.0));
    }
    parts.join(",")
}

/// job_runs 落账（gate_ok：无门控失败=1；失败=0 且 gate 存原因）。day 统一 UTC（与 llm_usage ts 同源）。
/// models：任务级模型归因串（如 `glm-4.7×2/12.3k`；零消耗=空串）
pub(crate) fn record_job_run(conn: &Connection, jid: i64, kind: &str, llm_calls: i64, tokens: i64,
                  gate_err: Option<&str>, started_at: &str, models: &str) {
    let gate = gate_err.unwrap_or("");
    conn.execute(
        "INSERT INTO job_runs(job_id,kind,day,llm_calls,tokens,gate,gate_ok,started_at,finished_at,models) \
         VALUES(?,?,?,?,?,?,?,?,?,?)",
        rusqlite::params![jid, kind, chrono::Utc::now().format("%Y-%m-%d").to_string(),
            llm_calls, tokens, gate, i64::from(gate.is_empty()), started_at, now_utc(), models])
        .inspect_err(|e| log_event("warn", "db-write", &format!("job_runs: {e}"))).ok();
}

/// 任务产物质量门控——不过关不进「完成」态（标记 degraded 留人工），防后台智能产垃圾。
/// 分批上限已内建于各 job：wiki_auto 每轮可配/ followups 5 /
/// insights LLM 段 24h 节流 / crystal 值分门槛。
pub(crate) fn quality_gate(kind: &str, result: &serde_json::Value) -> Result<(), String> {
    match kind {
        "daily_briefing" => {
            if result["ok"].as_bool() != Some(true) { return Err("简报生成未成功".into()); }
            if result["bytes"].as_i64().unwrap_or(0) < 200 { return Err("简报正文过短（<200 字节）".into()); }
            if result["sections"].as_i64().unwrap_or(0) < 1 { return Err("简报无章节".into()); }
            Ok(())
        }
        "insights" => insights_gate(),
        // 增强项：没出成的桶（额度或时限不够）不算完成——次夜续出，任务页要看得见
        "crystal" => {
            if let Some(n) = result_unfinished(result) {
                return Err(format!("结晶有 {n} 个桶出失败（模型调用失败、空正文或落库失败），次夜重试"));
            }
            crystal_gate()
        }
        "wiki_auto" => {
            let names: Vec<String> = result["generated_names"].as_array().cloned().unwrap_or_default()
                .into_iter().filter_map(|v| v.as_str().map(String::from)).collect();
            wiki_links_health(&names)
        }
        // 图谱抽取供应商级中止（kg_extract_pending 的
        // aborted 键，带 KG_LLM_UNAVAILABLE_PREFIX 原因）→ degraded：任务页可见、不进
        // 「完成」态、不触发立即重试，次日夜链再来。原因截 120 字防超长文案刷爆 progress。
        // kg_retry 与 graph_index 共用任务体（alias.rs 同一分支），门控同臂。
        "graph_index" | "kg_retry" => match result["aborted"].as_str() {
            Some(reason) => Err(format!("图谱抽取中止：{}", reason.chars().take(120).collect::<String>())),
            None => Ok(()),
        },
        // 基础设施任务（refresh_kernel/memory_health 等）只记账不做产物门控
        _ => Ok(()),
    }
}

/// 洞察门控：今日落库行内容不得过短（written=0 的安静日合法放行）
/// 结晶任务结果里的未完成桶数（没有或为 0 时 None）
fn result_unfinished(result: &serde_json::Value) -> Option<u64> {
    result["unfinished"].as_u64().filter(|n| *n > 0)
}

pub(crate) fn insights_gate() -> Result<(), String> {
    let m = Connection::open(data_file("memory.db")).map_err(|e| e.to_string())?;
    insights_gate_conn(&m)
}
pub(crate) fn insights_gate_conn(m: &Connection) -> Result<(), String> {
    let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
    let short: i64 = m.query_row(
        "SELECT COUNT(*) FROM insights WHERE created_at LIKE ?1 AND length(COALESCE(content,'')) < 8",
        rusqlite::params![format!("{today}%")], |r| r.get(0)).unwrap_or(0);
    if short > 0 { return Err(format!("{short} 条洞察内容过短（<8 字）")); }
    Ok(())
}

/// 结晶门控：今日结晶须 ≥3 独立源且正文非空（与写入侧 CRYSTAL_MIN_CLUSTER 双保险）
pub(crate) fn crystal_gate() -> Result<(), String> {
    let m = Connection::open(data_file("memory.db")).map_err(|e| e.to_string())?;
    crystal_gate_conn(&m)
}
pub(crate) fn crystal_gate_conn(m: &Connection) -> Result<(), String> {
    let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
    let mut stmt = match m.prepare(
        "SELECT COALESCE(title,''), COALESCE(content,''), COALESCE(mem_ids,'[]') \
         FROM crystals WHERE updated_at LIKE ?1 AND COALESCE(archived,0)=0") {
        Ok(st) => st,
        Err(_) => return Ok(()), // 旧库无表=无产出，放行
    };
    let rows: Vec<(String, String, String)> = stmt.query_map(
        rusqlite::params![format!("{today}%")],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .map(|it| it.filter_map(row_ok).collect()).unwrap_or_default();
    for (title, content, mem_ids) in &rows {
        let members = serde_json::from_str::<serde_json::Value>(mem_ids).ok()
            .and_then(|v| v.as_array().map(|a| a.len())).unwrap_or(0);
        if members < CRYSTAL_MIN_CLUSTER {
            return Err(format!("结晶「{title}」成员不足 {CRYSTAL_MIN_CLUSTER} 源（{members}）"));
        }
        if content.trim().chars().count() < 20 {
            return Err(format!("结晶「{title}」正文过短"));
        }
    }
    Ok(())
}

/// 提取 [[X]] 链接目标（别名语法取首段）
pub(crate) fn extract_wikilinks(text: &str) -> Vec<String> {
    let mut out = vec![];
    let mut rest = text;
    while let Some(i) = rest.find("[[") {
        let Some(len) = rest[i + 2..].find("]]") else { break };
        let target = rest[i + 2..i + 2 + len].split('|').next().unwrap_or("").trim().to_string();
        if !target.is_empty() { out.push(target); }
        rest = &rest[i + 2 + len + 2..];
    }
    out
}

/// wiki 断链显式校验器——本轮生成页的 [[X]] 目标须命中实体名或已有 wiki 页。
/// （根治「grep -c 0 命中断 && 链」四连坑的规范化替代：链路健康变成显式可测的门控。）
pub(crate) fn wiki_links_health(names: &[String]) -> Result<(), String> {
    if names.is_empty() { return Ok(()); }
    // K-中3：连接失败原 fail-closed（空实体集→新链接全计断链→误伤 degraded），
    // 与兄弟门（insights/crystal fail-open）对齐——kg_conn 打不开时本轮放行
    let Ok(kc) = kg_conn() else { return Ok(()); };
    let entities: std::collections::HashSet<String> = (|| -> Option<std::collections::HashSet<String>> {
        let mut st = kc.prepare("SELECT name FROM kg_entities").ok()?;
        let it = st.query_map([], |r| r.get::<_, String>(0)).ok()?;
        Some(it.filter_map(row_ok).collect())
    })().unwrap_or_default();
    let wiki_dir = std::path::PathBuf::from(data_file("wiki"));
    let (mut total, mut broken) = (0usize, 0usize);
    for name in names {
        let Ok(content) = std::fs::read_to_string(wiki_dir.join(format!("{name}.md"))) else { continue };
        for link in extract_wikilinks(&content) {
            total += 1;
            if !entities.contains(&link) && !wiki_dir.join(format!("{link}.md")).exists() {
                broken += 1;
            }
        }
    }
    // K-低12：样本下限——每轮 ≤6 页小轮次 1/3=33% 即 degraded 的假阳性空间
    if total >= 10 && broken * 100 / total > 30 {
        return Err(format!("wiki 断链超限 {broken}/{total}（阈值 30%）"));
    }
    Ok(())
}

/// C-：per-kind 超时（慷慨值——目标是「不粘死队列」而非微观管理）。
/// 已知慢类给 3600s，其余 1800s；ST_QUEUE_TIMEOUT_SECS 全局覆盖（>0 才生效，非法值回落表）。
pub(crate) fn queue_job_timeout_secs(kind: &str) -> u64 {
    if let Ok(v) = std::env::var("ST_QUEUE_TIMEOUT_SECS") {
        if let Ok(n) = v.trim().parse::<u64>() {
            if n > 0 { return n; }
        }
    }
    match kind {
        // 为耗时的批任务设置独立的超时预算。
        "wiki_auto" | "wiki_roll" | "refresh_kernel" | "ingest" | "import_inbox" | "graph_index"
        | "chunks_dedup" => 3600,
        _ => 1800,
    }
}

/// C-：native 任务无法安全杀线程——监督线程模式：job 体放独立线程自跑自结
/// （panic 隔离与终态守卫 finalize 都在 worker 侧），runner 只经 channel 带超时等待；
/// 超时把 job 标 failed（progress=执行超时）后继续下一任务，泄漏线程迟到的 finalize
/// 被 native_job_finalize 的终态守卫免疫。超时不触发自动重试：挂死任务重跑大概率再挂死，
/// 且泄漏线程可能仍持库连接，串行性优先。
pub(crate) fn run_native_queue_job<F>(jid: i64, label: &str, work: F)
where F: FnOnce() -> Result<serde_json::Value, String> + Send + 'static {
    run_native_queue_job_db(kernel_db(), jid, label, work)
}

/// 路径入参版：e2e 测试显式传临时库路径，消除对进程级 ST_HOME 的依赖
/// （默认并行 cargo test 下跨模块 env 竞态的根治）。
pub(crate) fn run_native_queue_job_db<F>(qdb: String, jid: i64, label: &str, work: F)
where F: FnOnce() -> Result<serde_json::Value, String> + Send + 'static {
    let open_q = || Connection::open(&qdb).ok().map(|c| { let _ = c.execute_batch("PRAGMA busy_timeout=8000;"); c });
    let kind: String = open_q().and_then(|c| c.query_row(
        "SELECT COALESCE(kind,'') FROM jobs WHERE id=?", [jid],
        |r| r.get(0)).inspect_err(qr_noise).ok()).unwrap_or_default();
    let timeout_secs = queue_job_timeout_secs(&kind);
    let (done_tx, done_rx) = std::sync::mpsc::channel::<bool>();
    let label_owned = label.to_string();
    let qdb_worker = qdb.clone();
    let spawned = std::thread::Builder::new().name(format!("native-job-{jid}"))
        .spawn(move || native_job_body_db(qdb_worker, jid, &label_owned, work, done_tx));
    match spawned {
        // 线程都起不出来（极端资源耗尽）：按超时同口径标 failed，队列不粘死。
        // 资源耗尽属瞬时基础设施故障，标账生效后与 argv 启动失败同口径
        // 走重试通道（automation 名额闸/timer 单次重排既有约束，不会放大）
        Err(e) => {
            if let Some(conn) = open_q() {
                if native_timeout_fail(&conn, jid, label, &format!("监督线程创建失败: {e}")) {
                    maybe_retry_automatic(&conn, jid);
                }
            }
        }
        Ok(_) => match done_rx.recv_timeout(std::time::Duration::from_secs(timeout_secs)) {
            Ok(true) => {} // worker 侧已自行落账并打印
            // worker 连不上队列库：按超时同口径兜底，防 job 永远卡 running。
            // 库连接瞬时故障同口径重试；超时分支维持永不重试
            Ok(false) => {
                if let Some(conn) = open_q() {
                    if native_timeout_fail(&conn, jid, label, "执行线程无法打开队列连接") {
                        maybe_retry_automatic(&conn, jid);
                    }
                }
            }
            Err(_) => {
                if let Some(conn) = open_q() {
                    native_timeout_fail(&conn, jid, label,
                        &format!("执行超时（超过 {timeout_secs}s 已标失败，线程泄漏待自然退出）"));
                }
            }
        },
    }
}

/// 自动化日池统计修复：队列 native 任务的用量通道归类（纯函数）——后台任务一律
/// 计入自动化通道：日链/事件链/手动入队的普通任务（trigger=legacy）、
/// 调度触发的 automation run（automatic）、人工补跑（retry）、无伴随 automation_runs 行的裸任务
///（None）。只有显式交互触发的 run（interactive）留在交互通道。
/// 此前映射是「trigger==automatic 才算自动化，其余一律 interactive」——而 llm.rs 的日池注释与
/// 设置页文案都写明日池覆盖结晶/洞察/简报/wiki 等全部后台调用，夜间链却从未被计入，
/// `automatic_daily_tokens`（200 万）对它们形同虚设。
pub(crate) fn native_usage_channel(trigger_kind: Option<&str>) -> &'static str {
    if trigger_kind == Some("interactive") { "interactive" } else { "automatic" }
}

/// native 任务体的用量通道上下文 (run_id, channel)：run_id 取伴随 automation_runs 行的 id
///（无行则空串，record_rust_llm_usage 据此跳过 automation_usage 分账），通道见 native_usage_channel。
fn native_usage_context(conn: &Connection, jid: i64) -> (String, String) {
    let context: Option<(String,String)> = conn.query_row(
        "SELECT id,trigger_kind FROM automation_runs WHERE legacy_job_id=?",[jid],
        |r|Ok((r.get(0)?,r.get(1)?))).inspect_err(qr_noise).ok();
    (context.as_ref().map(|v| v.0.clone()).unwrap_or_default(),
     native_usage_channel(context.as_ref().map(|v| v.1.as_str())).to_string())
}

/// native job 主体（worker 线程侧）：自带连接、panic 隔离与终态落账；done=是否完成落账。
/// 执行点登记在飞守卫——退出静默路径（shutdown:quiet_exit）据此
/// 等待在飞任务收尾再 exit，避免 exit(0) 的 C++ 静态析构与在飞 Metal/DB 工作竞态。
/// 守卫覆盖 work+finalize 全程（RAII，panic unwind 走 Drop）；关停闸置位后 acquire
/// 返 None → 跳过执行直接返回（job 留 running，下次启动 queue_recover_stale 自动
/// 重排兜底——进程已处退出流程，监督线程的 recv_timeout 等待随进程消亡，无悬挂面）。
pub(crate) fn native_job_body_db<F>(qdb: String, jid: i64, label: &str, work: F, done: std::sync::mpsc::Sender<bool>)
where F: FnOnce() -> Result<serde_json::Value, String> {
    let Some(_inflight) = crate::shutdown::InflightGuard::acquire() else {
        log_event("warn", "queue", &format!("shutting down: skipping job#{jid} {label} (quiet exit; stale requeue on restart)"));
        eprintln!("[queue] 关停中：job#{jid} {label} 跳过执行（退出静默）");
        return;
    };
    let Some(conn) = (|| Connection::open(std::path::Path::new(&qdb)).ok().map(|c| { let _ = c.execute_batch("PRAGMA busy_timeout=8000;"); c }))() else { let _ = done.send(false); return; };
    let kind: String = conn.query_row("SELECT COALESCE(kind,'') FROM jobs WHERE id=?", [jid],
        |r| r.get(0)).inspect_err(qr_noise).unwrap_or_default();
    let (calls0, tokens0) = llm_usage_snapshot();
    let source0 = llm_usage_by_source();
    let started = now_utc();
    // 自动化日池统计修复：队列 native 任务一律带通道上下文（无伴随行也带），
    // 归类见 native_usage_channel——此前 legacy/无行都落 interactive，日池对夜间链从未生效
    NATIVE_AUTOMATION_CONTEXT.with(|slot| *slot.borrow_mut() = Some(native_usage_context(&conn, jid)));
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work))
        .map_err(|_| "Rust 原生任务发生 panic".to_string()).and_then(|v| v);
    NATIVE_AUTOMATION_CONTEXT.with(|slot| *slot.borrow_mut()=None);
    let (c1, t1) = llm_usage_snapshot();
    // 任务级模型归因——by_source 终点快照差分出本任务的 per-source 消耗串
    let models = llm_usage_diff_models(&source0, &llm_usage_by_source());
    let (llm_calls, tokens) = ((c1 - calls0).max(0), (t1 - tokens0).max(0));
    native_job_finalize(&conn, jid, &kind, label, outcome, llm_calls, tokens, &models, &started);
    let _ = done.send(true);
}

/// C-C1 终态回读守卫 + 落账（conn 入参抽出便于单测）。
/// native 任务全程不写 pid，cancel API 的 kill -9 落不到进程，只能改 jobs.status；
/// C-I2 扩展守卫口径：current 已是任意非 running 终态（done/degraded/failed/cancelled/killed）
/// 典型如超时看护已标 failed、用户经 cancel API 标 cancelled——则不覆盖终态、不触发重试
/// （防取消被推翻/超时翻案）；正常完成路径 current 仍为 'running'，行为不变。
pub(crate) fn native_job_finalize(conn: &Connection, jid: i64, kind: &str, label: &str,
                       outcome: Result<serde_json::Value, String>,
                       llm_calls: i64, tokens: i64, models: &str, started: &str) {
    let current: String = conn.query_row("SELECT status FROM jobs WHERE id=?", [jid],
        |r| r.get(0)).inspect_err(qr_noise).unwrap_or_default();
    if ["done", "degraded", "failed", "cancelled", "killed"].contains(&current.as_str()) {
        // K-中4 修复：终态不翻不重试，但记账必须补——超时看护先标 failed 后，
        // 泄漏线程迟到的 finish 曾在此整体 return，本任务真实消耗的 llm_calls/tokens
        // 从此不落 job_runs（记账凭空消失且无人恢复；串行队列下这笔消耗只归属本 job）。
        // gate 列带「迟到落账」前缀区分正常路径行；job_runs 是纯追加账本，不影响状态机。
        let late_gate = format!("late-finalize:{current}:{}",
            outcome.as_ref().err().cloned().unwrap_or_default());
        record_job_run(conn, jid, kind, llm_calls, tokens, Some(&late_gate), started, models);
        sync_legacy_runs(conn).ok();
        eprintln!("[queue] #{jid} {label} → 已是终态（{current}），保留不覆盖不重试（记账已补）");
        return;
    }
    match outcome {
        Ok(result) => {
            let gate = quality_gate(kind, &result);
            let log = serde_json::to_string_pretty(&result).unwrap_or_else(|_| result.to_string());
            match gate.as_ref() {
                Ok(()) => {
                    conn.execute("UPDATE jobs SET status='done',exit_code=0,progress='完成',finished_at=?,log=? WHERE id=? AND status='running'",
                        rusqlite::params![now_utc(),log,jid]).inspect_err(|e| log_event("warn", "db-write", &e.to_string())).ok();
                    eprintln!("[queue] #{jid} {label} → done(native)");
                }
                Err(reason) => {
                    conn.execute("UPDATE jobs SET status='degraded',exit_code=0,progress=?,finished_at=?,log=? WHERE id=? AND status='running'",
                        rusqlite::params![format!("质量门控未过：{reason}"),now_utc(),log,jid])
                        .inspect_err(|e| log_event("warn", "db-write", &e.to_string())).ok();
                    eprintln!("[queue] #{jid} {label} → degraded(质量门控: {reason})");
                }
            }
            record_job_run(conn, jid, kind, llm_calls, tokens, gate.as_ref().err().map(String::as_str), started, models);
            sync_legacy_runs(conn).ok();
        }
        Err(error) => {
            // #2：落账带 running 条件，未生效（超时/取消已先落终态）则不再重试
            let applied = conn.execute("UPDATE jobs SET status='failed',exit_code=-1,progress=?,finished_at=?,log=? WHERE id=? AND status='running'",
                rusqlite::params![error,now_utc(),error,jid]).inspect_err(|e| log_event("warn", "db-write", &e.to_string())).unwrap_or(0);
            record_job_run(conn, jid, kind, llm_calls, tokens, Some(&error), started, models);
            sync_legacy_runs(conn).ok();
            if applied > 0 { maybe_retry_automatic(conn, jid); }
            else { eprintln!("[queue] #{jid} {label} 终态已被并发落账（超时/取消），跳过自动重试"); }
            log_event("warn", "queue", &format!("#{jid} {label} → failed(native)"));
        }
    }
}

/// C-：超时/线程创建失败的统一落账——标 failed 后队列继续。
/// 带 status='running' 条件：与 worker 迟到 finalize 的赛跑窗口里绝不翻转既有终态。
/// B5细分返回值=是否真正落账：调用方据此分流重试——超时永不重试
/// （确定性挂死， 口径）；监督线程创建失败/队列库打不开属瞬时基础设施故障，
/// 落账生效后与 argv 启动失败同口径走 maybe_retry_automatic（限额由既有通道约束）。
pub(crate) fn native_timeout_fail(conn: &Connection, jid: i64, label: &str, reason: &str) -> bool {
// log 列同写原因文案——原仅 progress 带原因，超时
    // 任务的任务页日志框恒空白（与 native 失败落账路径 Err 分支的 log=? 口径对齐）
    let applied = conn.execute(
        "UPDATE jobs SET status='failed',exit_code=-1,progress=?,finished_at=?,log=? WHERE id=? AND status='running'",
        rusqlite::params![reason, now_utc(), reason, jid],
    ).inspect_err(|e| log_event("warn", "db-write", &e.to_string())).unwrap_or(0);
    sync_legacy_runs(conn).ok();
    log_event("error", "queue", &format!("#{jid} {label} → {reason}"));
    eprintln!("[queue] #{jid} {label} → {reason}");
    applied > 0
}

#[cfg(test)]
pub(crate) mod queue_timeout_tests {
    use super::*;
    use crate::alias::argv_finalize; // 仅测试段引用（B5 收口测试）；其余经 super::* 解析
    /// #1：本组测试共用进程级 ST_QUEUE_TIMEOUT_SECS/ST_HOME——默认并行 cargo test 互踩，
    /// 统一串行（先例 local_llm:rebuild_tests 的 TEST_LOCK）。
    static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// 队列域最小夹具：jobs 全列 + finalize 链路会碰的 job_runs/automation_* 表
    fn queue_fixture() -> Connection {
        let m = Connection::open_in_memory().unwrap();
        m.execute_batch(
            "CREATE TABLE jobs(id INTEGER PRIMARY KEY AUTOINCREMENT,
                kind TEXT,label TEXT,argv TEXT,status TEXT DEFAULT 'queued',progress TEXT,
                pid INTEGER,exit_code INTEGER,created_at TEXT,started_at TEXT,finished_at TEXT,
                log TEXT DEFAULT '',retry_of INTEGER,attempt INTEGER NOT NULL DEFAULT 1,
                max_attempts INTEGER NOT NULL DEFAULT 1,next_attempt_at TEXT NOT NULL DEFAULT '',
                dead_letter INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE job_runs(job_id INTEGER,kind TEXT,day TEXT,llm_calls INTEGER,tokens INTEGER,
                gate TEXT,gate_ok INTEGER,started_at TEXT,finished_at TEXT,models TEXT);
             CREATE TABLE automation_runs(id TEXT PRIMARY KEY, definition_id TEXT NOT NULL,
                legacy_job_id INTEGER UNIQUE, trigger_kind TEXT NOT NULL DEFAULT 'legacy',
                status TEXT NOT NULL, idempotency_key TEXT NOT NULL DEFAULT '',
                input_hash TEXT NOT NULL DEFAULT '', phase TEXT NOT NULL DEFAULT '',
                tokens INTEGER NOT NULL DEFAULT 0, steps INTEGER NOT NULL DEFAULT 0,
                output_uri TEXT NOT NULL DEFAULT '', error_code TEXT NOT NULL DEFAULT '',
                created_at TEXT NOT NULL DEFAULT '', started_at TEXT NOT NULL DEFAULT '',
                finished_at TEXT NOT NULL DEFAULT '');
             CREATE TABLE automation_definitions(id TEXT PRIMARY KEY, kind TEXT NOT NULL,
                label TEXT NOT NULL, status TEXT NOT NULL DEFAULT 'draft',
                enabled INTEGER NOT NULL DEFAULT 0, version INTEGER NOT NULL DEFAULT 1,
                config_json TEXT NOT NULL DEFAULT '{}', authority_snapshot TEXT NOT NULL DEFAULT '',
                created_at TEXT NOT NULL, updated_at TEXT NOT NULL);",
        ).unwrap();
        m
    }

    fn insert_job(conn: &Connection, kind: &str, status: &str) -> i64 {
        conn.execute(
            "INSERT INTO jobs(kind,label,argv,status,created_at) VALUES(?,?,?, ?,?)",
            rusqlite::params![kind, "测试任务", format!("[\"{kind}\"]"), status, now_utc()],
        ).unwrap();
        conn.last_insert_rowid()
    }

    fn job_status(conn: &Connection, jid: i64) -> String {
        conn.query_row("SELECT status FROM jobs WHERE id=?", [jid], |r| r.get(0)).unwrap()
    }

    // ── 自动化日池统计修复：native 任务的用量通道归类 ──

    /// 后台任务一律计入自动化通道；只有显式交互触发的 run 留在交互通道。
    #[test]
    fn native_usage_channel_counts_queue_jobs_as_automatic() {
        assert_eq!(native_usage_channel(Some("legacy")), "automatic", "日链/事件链/手动入队的普通任务");
        assert_eq!(native_usage_channel(Some("automatic")), "automatic", "调度触发的 automation run");
        assert_eq!(native_usage_channel(Some("retry")), "automatic", "人工补跑的后台任务");
        assert_eq!(native_usage_channel(Some("interactive")), "interactive", "显式交互触发的 run 不动");
        assert_eq!(native_usage_channel(None), "automatic", "无伴随 automation_runs 行的裸任务");
    }

    /// 任务体上下文 (run_id, channel)：run_id 取伴随行 id、通道按归类；裸任务 run_id 为空串
    ///（record_rust_llm_usage 据此跳过 automation_usage 分账）但通道仍是自动化。
    #[test]
    fn native_usage_context_reads_companion_run_and_classifies_channel() {
        let m = queue_fixture();
        let j1 = insert_job(&m, "source_distill", "running");
        m.execute("INSERT INTO automation_runs(id,definition_id,legacy_job_id,trigger_kind,status)
                   VALUES(?1,'builtin:source_distill',?2,'legacy','running')",
            rusqlite::params![format!("legacy:{j1}"), j1]).unwrap();
        assert_eq!(native_usage_context(&m, j1), (format!("legacy:{j1}"), "automatic".to_string()),
            "日链任务（legacy）此前被归入交互通道——须计入自动化通道");
        let j2 = insert_job(&m, "wiki_auto", "running");   // 无伴随行（timer 系裸 jobs）
        assert_eq!(native_usage_context(&m, j2), (String::new(), "automatic".to_string()));
        let j3 = insert_job(&m, "crystal", "running");
        m.execute("INSERT INTO automation_runs(id,definition_id,legacy_job_id,trigger_kind,status)
                   VALUES('run:x','d1',?1,'interactive','running')", [j3]).unwrap();
        assert_eq!(native_usage_context(&m, j3), ("run:x".to_string(), "interactive".to_string()));
    }

    // ── queue_job_timeout_secs：per-kind 表 + env 全局覆盖 ──

    #[test]
    fn timeout_secs_known_slow_kinds_get_3600_others_1800() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        std::env::remove_var("ST_QUEUE_TIMEOUT_SECS");
        assert_eq!(queue_job_timeout_secs("wiki_auto"), 3600);
        // wiki_roll（月度滚动维护）：top-10 一轮 25 分钟量级（ ≈16.4k tokens/篇），同 wiki_auto 慷慨值
        assert_eq!(queue_job_timeout_secs("wiki_roll"), 3600);
        assert_eq!(queue_job_timeout_secs("refresh_kernel"), 3600);
        assert_eq!(queue_job_timeout_secs("ingest"), 3600);
        assert_eq!(queue_job_timeout_secs("import_inbox"), 3600);
        // chunks_dedup：全库扫描 + --execute --vacuum 时 VACUUM ~1GB
        // 库分钟级——同 3600s 慷慨值
        assert_eq!(queue_job_timeout_secs("chunks_dedup"), 3600);
        assert_eq!(queue_job_timeout_secs("insights"), 1800);
        assert_eq!(queue_job_timeout_secs("unknown_kind"), 1800, "未知 kind 走保守缺省");
    }

    #[test]
    fn timeout_secs_env_overrides_all_kinds_and_ignores_garbage() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        std::env::set_var("ST_QUEUE_TIMEOUT_SECS", "42");
        assert_eq!(queue_job_timeout_secs("wiki_auto"), 42);
        assert_eq!(queue_job_timeout_secs("insights"), 42);
        std::env::set_var("ST_QUEUE_TIMEOUT_SECS", "not-a-number");
        assert_eq!(queue_job_timeout_secs("insights"), 1800, "非法 env 回落 per-kind 表");
        std::env::set_var("ST_QUEUE_TIMEOUT_SECS", "0");
        assert_eq!(queue_job_timeout_secs("insights"), 1800, "0 会变成立刻超时，须拒绝");
        std::env::remove_var("ST_QUEUE_TIMEOUT_SECS");
    }

    // ── C-C1 扩展守卫：任意非 running 终态不覆盖、不重试 ──

    #[test]
    fn late_finalize_preserves_timeout_failed_terminal_state_without_retry() {
        let conn = queue_fixture();
        let jid = insert_job(&conn, "sleep_probe", "failed"); // 模拟超时看护已标 failed
        conn.execute(
            "INSERT INTO automation_runs(id,definition_id,legacy_job_id,trigger_kind,status,created_at)
             VALUES('run:t1','builtin:ingest',?1,'automatic','running',?2)",
            rusqlite::params![jid, now_utc()]).unwrap();
        // 最坏情形：泄漏线程其实带着 Ok 产物回来，也不得翻案
        native_job_finalize(&conn, jid, "sleep_probe", "测试任务",
            Ok(serde_json::json!({"ok": 1})), 0, 0, "", &now_utc());
        assert_eq!(job_status(&conn, jid), "failed", "终态 failed 不得被覆盖");
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM jobs", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1, "迟到 finalize 不得触发 automatic 重试入队");
    }

    #[test]
    fn late_finalize_preserves_user_cancelled_terminal_state() {
        let conn = queue_fixture();
        let jid = insert_job(&conn, "sleep_probe", "cancelled");
        native_job_finalize(&conn, jid, "sleep_probe", "测试任务",
            Ok(serde_json::json!({"ok": 1})), 0, 0, "", &now_utc());
        assert_eq!(job_status(&conn, jid), "cancelled", "用户取消终态保持既有保留语义");
    }

    #[test]
    fn finalize_running_job_keeps_done_and_failed_retry_semantics() {
    let _g6_home = crate::conn::g6_pin_home("finalize_running_job_keeps_done_and_failed_retry_semantics"); // G6：钉数据根（本测试经 data_file 间接解析，防落生产）
        let conn = queue_fixture();
        let jid = insert_job(&conn, "sleep_probe", "running");
        native_job_finalize(&conn, jid, "sleep_probe", "测试任务",
            Ok(serde_json::json!({"ok": 1})), 0, 0, "", &now_utc());
        assert_eq!(job_status(&conn, jid), "done", "正常完成路径行为不变");
        let jid2 = insert_job(&conn, "sleep_probe", "running");
        conn.execute(
            "INSERT INTO automation_runs(id,definition_id,legacy_job_id,trigger_kind,status,created_at)
             VALUES('run:t2','builtin:ingest',?1,'automatic','running',?2)",
            rusqlite::params![jid2, now_utc()]).unwrap();
        native_job_finalize(&conn, jid2, "sleep_probe", "测试任务",
            Err("炸了".into()), 0, 0, "", &now_utc());
        assert_eq!(job_status(&conn, jid2), "failed");
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM jobs WHERE retry_of=?", [jid2],
            |r| r.get(0)).unwrap();
        assert_eq!(n, 1, "失败路径自动重试行为不变");
    }

    // ── 超时落账：仅 running 可标，已终态不翻转 ──

    #[test]
    fn timeout_fail_marks_running_failed_and_keeps_terminal_states() {
    let _g6_home = crate::conn::g6_pin_home("timeout_fail_marks_running_failed_and_keeps_terminal_states"); // G6：钉数据根（本测试经 data_file 间接解析，防落生产）
        let conn = queue_fixture();
        let jid = insert_job(&conn, "sleep_probe", "running");
        native_timeout_fail(&conn, jid, "测试任务", "执行超时（测试）");
        let (status, progress, exit_code): (String, String, i64) = conn.query_row(
            "SELECT status,COALESCE(progress,''),COALESCE(exit_code,-99) FROM jobs WHERE id=?",
            [jid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
        assert_eq!(status, "failed");
        assert!(progress.contains("执行超时"), "超时原因须落 progress: {progress}");
        assert_eq!(exit_code, -1);
        let jid2 = insert_job(&conn, "sleep_probe", "cancelled");
        native_timeout_fail(&conn, jid2, "测试任务", "执行超时（测试）");
        assert_eq!(job_status(&conn, jid2), "cancelled", "与迟到 finalize 赛跑也不翻转既有终态");
    }

    // ── ：argv 终态守卫覆盖面 + applied 重试门控（对齐 native 口径）──

    /// 预读路径：current 已是 cancelled（cancel API 先落终态），failed 名义不得覆盖、不得重试
    #[test]
    fn argv_finalize_preserves_cancelled_terminal_without_retry() {
        let conn = queue_fixture();
        let jid = insert_job(&conn, "wiki_batch", "cancelled");
        argv_finalize(&conn, jid, "测试任务", 1, false, "boom", 1800);
        assert_eq!(job_status(&conn, jid), "cancelled", "用户取消终态不得被 failed 覆盖");
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM jobs", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1, "取消终态不得触发自动重试入队");
    }

    /// running 守卫本体：读后写前被并发终态化的竞态（以预置 done 站位），守卫必须不覆盖不重试
    #[test]
    fn argv_finalize_running_guard_skips_concurrent_terminal_and_retry() {
        let conn = queue_fixture();
        let jid = insert_job(&conn, "wiki_batch", "done");
        conn.execute(
            "INSERT INTO automation_runs(id,definition_id,legacy_job_id,trigger_kind,status,created_at)
             VALUES('run:a0','builtin:ingest',?1,'automatic','running',?2)",
            rusqlite::params![jid, now_utc()]).unwrap();
        argv_finalize(&conn, jid, "测试任务", 1, false, "boom", 1800);
        assert_eq!(job_status(&conn, jid), "done", "AND status='running' 守卫：并发终态不覆盖");
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM jobs WHERE retry_of=?", [jid],
            |r| r.get(0)).unwrap();
        assert_eq!(n, 0, "落账未生效（applied=0）不得借尸重试");
    }

    /// 普通失败（running、未超时、落账生效）：failed + automatic 重试行为保持
    #[test]
    fn argv_finalize_failed_applies_and_retries_automatic_once() {
    let _g6_home = crate::conn::g6_pin_home("argv_finalize_failed_applies_and_retries_automatic_once"); // G6：钉数据根（本测试经 data_file 间接解析，防落生产）
        let conn = queue_fixture();
        let jid = insert_job(&conn, "wiki_batch", "running");
        conn.execute(
            "INSERT INTO automation_runs(id,definition_id,legacy_job_id,trigger_kind,status,created_at)
             VALUES('run:a1','builtin:ingest',?1,'automatic','running',?2)",
            rusqlite::params![jid, now_utc()]).unwrap();
        argv_finalize(&conn, jid, "测试任务", 1, false, "boom", 1800);
        assert_eq!(job_status(&conn, jid), "failed");
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM jobs WHERE retry_of=?", [jid],
            |r| r.get(0)).unwrap();
        assert_eq!(n, 1, "普通失败（未超时、落账生效）仍走自动重试");
    }

    /// 超时：failed + progress 可识别标记，automatic 伴随行也不得重试
    #[test]
    fn argv_finalize_timeout_marks_failed_no_retry_even_automatic() {
    let _g6_home = crate::conn::g6_pin_home("argv_finalize_timeout_marks_failed_no_retry_even_automatic"); // G6：钉数据根（本测试经 data_file 间接解析，防落生产）
        let conn = queue_fixture();
        let jid = insert_job(&conn, "wiki_batch", "running");
        conn.execute(
            "INSERT INTO automation_runs(id,definition_id,legacy_job_id,trigger_kind,status,created_at)
             VALUES('run:a2','builtin:ingest',?1,'automatic','running',?2)",
            rusqlite::params![jid, now_utc()]).unwrap();
        argv_finalize(&conn, jid, "测试任务", -1, true, "", 1800);
        let (status, progress): (String, String) = conn.query_row(
            "SELECT status,COALESCE(progress,'') FROM jobs WHERE id=?", [jid],
            |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(status, "failed");
        assert!(progress.contains("执行超时"), "超时标记须落 progress: {progress}");
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM jobs WHERE retry_of=?", [jid],
            |r| r.get(0)).unwrap();
        assert_eq!(n, 0, "确定性挂死不自动重试（argv/native 对齐口径）");
    }

    /// B5 返回值语义 + 基础设施故障重试链路最小串联：native_timeout_fail 落账生效返回
    /// true → 裸 timer job（无 automation_runs 伴随）走 maybe_requeue_timer_job 单次重排；
    /// 已终态返回 false → 调用方不再重试。
    #[test]
    fn native_timeout_fail_applied_gate_and_infra_requeue_once() {
    let _g6_home = crate::conn::g6_pin_home("native_timeout_fail_applied_gate_and_infra_requeue_once"); // G6：钉数据根（本测试经 data_file 间接解析，防落生产）
        let conn = queue_fixture();
        let jid = insert_job(&conn, "refresh_kernel", "running");
        assert!(native_timeout_fail(&conn, jid, "测试任务", "监督线程创建失败（测试）"),
            "落账生效须返回 true（B5 基础设施故障重试门控依据）");
        let jid2 = insert_job(&conn, "refresh_kernel", "failed");
        assert!(!native_timeout_fail(&conn, jid2, "测试任务", "监督线程创建失败（测试）"),
            "已终态返回 false——调用方据此不重试");
        let jid3 = insert_job(&conn, "refresh_kernel", "running");
        if native_timeout_fail(&conn, jid3, "测试任务", "执行线程无法打开队列连接") {
            maybe_retry_automatic(&conn, jid3); // 与 run_native_queue_job_db 调用点同款接线
        }
        let n3: i64 = conn.query_row("SELECT COUNT(*) FROM jobs WHERE retry_of=?", [jid3],
            |r| r.get(0)).unwrap();
        assert_eq!(n3, 1, "基础设施故障（非超时）对裸 timer job 走单次重排");
        let (attempt, next): (i64, String) = conn.query_row(
            "SELECT attempt,COALESCE(next_attempt_at,'') FROM jobs WHERE retry_of=?", [jid3],
            |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(attempt, 2);
        assert!(!next.is_empty(), "重排行须带 next_attempt_at 延迟（30min 补跑窗口）");
    }

    /// TIMER_KINDS 补 followup_scan——每日链九件对齐
    /// refresh_timer_loop/daily_chain_enqueue 实际入队清单，followup_scan 失败
    /// 也走单次 30min 重排（原 8 项漏登，失败即终态当天不再跑）。
    #[test]
    fn timer_requeue_covers_followup_scan_kind() {
        let conn = queue_fixture();
        let jid = insert_job(&conn, "followup_scan", "running");
        maybe_requeue_timer_job(&conn, jid);
        let (n, attempt): (i64, i64) = conn.query_row(
            "SELECT COUNT(*), MAX(attempt) FROM jobs WHERE retry_of=?", [jid],
            |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(n, 1, "followup_scan 属每日链，失败须单次重排补跑");
        assert_eq!(attempt, 2);
        // 对照：非每日链 kind 不重排
        let jid2 = insert_job(&conn, "ingest", "running");
        maybe_requeue_timer_job(&conn, jid2);
        let n2: i64 = conn.query_row(
            "SELECT COUNT(*) FROM jobs WHERE retry_of=?", [jid2], |r| r.get(0)).unwrap();
        assert_eq!(n2, 0, "ingest 不在 TIMER_KINDS，语义不变");
    }

    /// source_distill 挂日链——TIMER_KINDS 补登后失败同样走单次 30min 重排
    /// （原事件驱动裸 job 失败即终态；挂日链后与 followup_scan 同语义）。
    #[test]
    fn timer_requeue_covers_source_distill_kind() {
        let conn = queue_fixture();
        let jid = insert_job(&conn, "source_distill", "running");
        maybe_requeue_timer_job(&conn, jid);
        let (n, attempt, next): (i64, i64, String) = conn.query_row(
            "SELECT COUNT(*), MAX(attempt), COALESCE(MAX(COALESCE(next_attempt_at,'')),'') FROM jobs WHERE retry_of=?",
            [jid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
        assert_eq!(n, 1, "source_distill 属每日链，失败须单次重排补跑");
        assert_eq!(attempt, 2);
        assert!(!next.is_empty(), "重排子行须带 next_attempt_at 延迟（30min 补跑窗口）");
        // 幂等：重排子行存在后不再二排
        maybe_requeue_timer_job(&conn, jid);
        let n2: i64 = conn.query_row(
            "SELECT COUNT(*) FROM jobs WHERE retry_of=?", [jid], |r| r.get(0)).unwrap();
        assert_eq!(n2, 1, "已有重排子行不重复排");
    }

    /// graph_index 挂日链——TIMER_KINDS 补登后失败同样
    /// 走单次 30min 重排（原仅 ingest/import_inbox 事件驱动，起事件停发
    /// 即永久停摆且失败无补跑；与 source_distill/followup_scan 同语义）。
    #[test]
    fn timer_requeue_covers_graph_index_kind() {
    let _g6_home = crate::conn::g6_pin_home("timer_requeue_covers_graph_index_kind"); // G6：钉数据根（重排成功会 log_event）
        let conn = queue_fixture();
        let jid = insert_job(&conn, "graph_index", "running");
        maybe_requeue_timer_job(&conn, jid);
        let (n, attempt, next): (i64, i64, String) = conn.query_row(
            "SELECT COUNT(*), MAX(attempt), COALESCE(MAX(COALESCE(next_attempt_at,'')),'') FROM jobs WHERE retry_of=?",
            [jid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
        assert_eq!(n, 1, "graph_index 属每日链，失败须单次重排补跑");
        assert_eq!(attempt, 2);
        assert!(!next.is_empty(), "重排子行须带 next_attempt_at 延迟（30min 补跑窗口）");
        // 幂等：重排子行存在后不再二排
        maybe_requeue_timer_job(&conn, jid);
        let n2: i64 = conn.query_row(
            "SELECT COUNT(*) FROM jobs WHERE retry_of=?", [jid], |r| r.get(0)).unwrap();
        assert_eq!(n2, 1, "已有重排子行不重复排");
    }

    /// 增强项：结晶任务没出成的桶（额度或时限不够）不算完成，次夜续出，任务页要看得见
    #[test]
    fn quality_gate_crystal_unfinished_degrades() {
        let r = quality_gate("crystal", &serde_json::json!({"made": 3, "unfinished": 2, "time_stop": true})).unwrap_err();
        assert!(r.contains("2 个桶出失败"), "{r}");
        // unfinished 为 0 或没有这个键时不在这里拦（后面走原来的结晶门，那边要开真相库，不在本测试里跑）
        assert_eq!(result_unfinished(&serde_json::json!({"made": 3, "unfinished": 0})), None);
        // 「没轮到」是补齐期的正常节奏，不算失败
        assert_eq!(result_unfinished(&serde_json::json!({"made": 2, "pending": 40, "time_stop": true})), None, "只有 pending 不拦");
        assert_eq!(result_unfinished(&serde_json::json!({"skipped": "尚无分桶中心"})), None);
    }

    /// graph_index 质量门控——供应商级中止（结果带字符串 aborted）不得进「完成」态，
    /// 落 degraded 任务页可见、不触发立即重试，次日夜链再来；正常结果（不带 aborted /
    /// aborted 非字符串的异常形状）放行。原因截 120 字防超长文案刷爆 progress 列。
    #[test]
    fn quality_gate_graph_index_aborted_degrades() {
        let ok = quality_gate("graph_index",
            &serde_json::json!({"done": 3, "failed": 0, "truncated": false}));
        assert!(ok.is_ok(), "无 aborted 放行: {ok:?}");
        let bad = quality_gate("graph_index",
            &serde_json::json!({"done": 0, "aborted": "LLM 不可用：无可用云 LLM 供应商（llm.json 未配置或未启用）"}));
        let reason = bad.unwrap_err();
        assert!(reason.starts_with("图谱抽取中止："), "门控文案前缀: {reason}");
        assert!(reason.contains("无可用云 LLM 供应商"), "中止原因须穿透: {reason}");
        // 原因截 120 字
        let long: String = "啊".repeat(200);
        let r2 = quality_gate("graph_index", &serde_json::json!({"aborted": long})).unwrap_err();
        let tail = r2.strip_prefix("图谱抽取中止：").unwrap();
        assert_eq!(tail.chars().count(), 120, "原因须截 120 字，实见 {}", tail.chars().count());
        // aborted 非字符串（异常形状）不触发门控
        assert!(quality_gate("graph_index", &serde_json::json!({"aborted": 1})).is_ok(),
            "仅字符串 aborted 触发");
        // kg_retry 与 graph_index 共用任务体——供应商级中止同样落 degraded，不冒充完成
        assert!(quality_gate("kg_retry", &serde_json::json!({"done": 0,
            "aborted": "LLM 不可用：模型鉴权失败（HTTP 401/403），请检查模型 API Key"})).is_err(),
            "kg_retry 中止须落 degraded");
        assert!(quality_gate("kg_retry", &serde_json::json!({"done": 2, "truncated": true})).is_ok(),
            "kg_retry 正常结果放行");
    }

    /// native_timeout_fail 落账同步写 log 列——任务页日志框不再空白
    ///（原仅 progress 带原因，超时任务 jobs.log 恒空串）。
    #[test]
    fn native_timeout_fail_writes_log_column() {
    let _g6_home = crate::conn::g6_pin_home("native_timeout_fail_writes_log_column"); // G6：钉数据根（log_event/sync_legacy_runs 间接解析）
        let conn = queue_fixture();
        let jid = insert_job(&conn, "graph_index", "running");
        let reason = "执行超时（超过 3600s 已标失败，线程泄漏待自然退出）";
        assert!(native_timeout_fail(&conn, jid, "图谱增量抽取", reason), "running 落账须生效");
        let (log, progress, status): (String, String, String) = conn.query_row(
            "SELECT COALESCE(log,''), COALESCE(progress,''), status FROM jobs WHERE id=?", [jid],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
        assert_eq!(status, "failed");
        assert_eq!(progress, reason, "progress 原因文案不变（既有口径）");
        assert_eq!(log, reason, "log 列须同写原因文案（任务页日志框可见）");
    }

    // ── C-I2 端到端：真线程超时标 failed + 泄漏线程迟到 finalize 免疫 ──
    // ST_HOME 钉临时目录（与 log_audit_tests 同手法）；依赖 --test-threads=1 防 env 竞态

    #[test]
    fn native_job_timeout_marks_failed_and_late_finalize_is_immune() {
    let _g6_home = crate::conn::g6_pin_home("native_job_timeout_marks_failed_and_late_finalize_is_immune"); // G6：钉数据根（本测试经 data_file 间接解析，防落生产）
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // #1 根治：显式临时库路径直传，不再碰 ST_HOME（跨模块并行 env 竞态免疫）
        let qdb_path = std::env::temp_dir().join(format!("st_qto_{}.db", &uuid_v4()[..8]));
        let qdb = qdb_path.to_str().unwrap().to_string();
        let conn0 = Connection::open(&qdb).unwrap();
        conn0.execute_batch(concat!(
            "CREATE TABLE jobs(id INTEGER PRIMARY KEY AUTOINCREMENT, kind TEXT,label TEXT,argv TEXT,",
            "status TEXT DEFAULT 'queued',progress TEXT,pid INTEGER,exit_code INTEGER,created_at TEXT,",
            "started_at TEXT,finished_at TEXT,log TEXT DEFAULT '',retry_of INTEGER,",
            "attempt INTEGER NOT NULL DEFAULT 1,automatic INTEGER NOT NULL DEFAULT 0);",
            "CREATE TABLE job_runs(job_id INTEGER,kind TEXT,day TEXT,llm_calls INTEGER,tokens INTEGER,",
            "gate TEXT,gate_ok INTEGER,started_at TEXT,finished_at TEXT,models TEXT);",
            "CREATE TABLE automation_runs(id TEXT PRIMARY KEY, definition_id TEXT NOT NULL,",
            "legacy_job_id INTEGER UNIQUE, trigger_kind TEXT NOT NULL DEFAULT 'legacy',",
            "status TEXT NOT NULL, idempotency_key TEXT NOT NULL DEFAULT '',",
            "input_hash TEXT NOT NULL DEFAULT '', phase TEXT NOT NULL DEFAULT '',",
            "tokens INTEGER NOT NULL DEFAULT 0, steps INTEGER NOT NULL DEFAULT 0,",
            "output_uri TEXT NOT NULL DEFAULT '', error_code TEXT NOT NULL DEFAULT '',",
            "created_at TEXT NOT NULL DEFAULT '', started_at TEXT NOT NULL DEFAULT '',",
            "finished_at TEXT NOT NULL DEFAULT '');")).unwrap();
        std::env::set_var("ST_QUEUE_TIMEOUT_SECS", "1");
        let jid = insert_job(&conn0, "sleep_probe", "running");
        drop(conn0); // worker 侧按路径自开
        run_native_queue_job_db(qdb.clone(), jid, "慢探针", || {
            std::thread::sleep(std::time::Duration::from_millis(2500));
            Ok(serde_json::json!({"ok": 1}))
        });
        let conn = Connection::open(&qdb).unwrap();
        let (status, progress, exit_code): (String, String, i64) = conn.query_row(
            "SELECT status,COALESCE(progress,''),COALESCE(exit_code,-99) FROM jobs WHERE id=?",
            [jid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
        assert_eq!(status, "failed", "超时须标 failed: {progress}");
        assert!(progress.contains("执行超时"), "progress 须带超时原因: {progress}");
        assert_eq!(exit_code, -1);
        // 等泄漏线程（sleep 2.5s）迟到 finalize 跑完，验证守卫免疫
        std::thread::sleep(std::time::Duration::from_millis(2600));
        let status = job_status(&conn, jid);
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM jobs", [], |r| r.get(0)).unwrap();
        assert_eq!(status, "failed", "迟到 finalize 不得翻案");
        assert_eq!(n, 1, "迟到 finalize 不得重试入队");
        // K-中4：迟到落账须补记账行（gate 带 late-finalize 前缀），不能凭空消失
        let (rn, rgate): (i64, String) = conn.query_row(
            "SELECT COUNT(*),COALESCE(MAX(gate),'') FROM job_runs WHERE job_id=?", [jid],
            |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(rn, 1, "迟到 finalize 必须补 job_runs 记账行");
        assert!(rgate.starts_with("late-finalize:failed"), "记账行须带迟到标记: {rgate}");
        std::env::remove_var("ST_QUEUE_TIMEOUT_SECS");
    }
}

// ═══ ：任务执行留痕可见+失败可重跑——核心逻辑三件 ═══
// queue_manual_retry（人工重跑）/ job_log_tail（执行日志尾读）/ derive_job_error（失败原因派生）。
// 语义裁定：
// 重跑幂等语义=每次点都新建一次执行行（连点允许叠加排队）；仅原 job running（仍在执行）
// 与 queued（已排队等待，同防重复叠加口径）拒 409；原 job 不存在拒 404；kind 不在
// AUTOMATION_KINDS 注册表拒 400（kind 合法性复用注册表）。
// retry_of 指向谱系根（retry_of.unwrap_or(jid)），与 enqueue_job_retry/maybe_requeue_timer_job
// 及 UI「源任务 #N」展示同口径——整条链 WHERE retry_of=root 一查全命中；attempt=原行+1 递进。
// max_attempts=new_attempt：人工重跑不放大自动重试名额（与 enqueue_job_retry manual 同口径）。
// 日志尾读：argv 任务文件日志 data_file("queue_logs")/{id}.log 优先（该文件此前无任何
// API 可读——旧 /api/queue_log 只读 jobs.log 列，属留痕可见性缺口）；native 任务无文件
// 日志，回落 jobs.log 列（结果 JSON）；两者皆无→none（API 层给「老任务日志可能已清理」提示）。

/// 人工重跑拒绝原因（API 层映射 404/409/400/500）
#[derive(Debug, PartialEq)]
pub(crate) enum ManualRetryError {
    /// 任务不存在
    NotFound,
    /// 任务仍在执行/已排队（409，防重复叠加）
    Busy(String),
    /// kind 不在注册表（400）
    BadKind(String),
    /// 库写失败（500）
    Db(String),
}

/// 人工重跑：按原 job kind+argv 建新执行行，返回 (新 jid, 谱系根 retry_of, 递进 attempt)。
pub(crate) fn queue_manual_retry(conn: &Connection, jid: i64) -> Result<(i64, i64, i64), ManualRetryError> {
    let (kind, label, argv, status, retry_of, attempt): (String, String, String, String, Option<i64>, i64) =
        conn.query_row(
            "SELECT kind,COALESCE(label,''),COALESCE(argv,'[]'),status,retry_of,attempt FROM jobs WHERE id=?",
            [jid],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
        ).map_err(|_| ManualRetryError::NotFound)?;
    if status == "running" {
        return Err(ManualRetryError::Busy("任务仍在执行".into()));
    }
    if status == "queued" {
        return Err(ManualRetryError::Busy("任务已排队，等待执行".into()));
    }
    if !AUTOMATION_KINDS.iter().any(|(k, _)| *k == kind) {
        return Err(ManualRetryError::BadKind(kind));
    }
    let root = retry_of.unwrap_or(jid);
    let new_attempt = attempt + 1;
    conn.execute(
        "INSERT INTO jobs(kind,label,argv,status,created_at,retry_of,attempt,max_attempts,next_attempt_at)
         VALUES(?,?,?,'queued',?,?,?,?,?)",
        rusqlite::params![kind, label, argv, now_utc(), root, new_attempt, new_attempt, now_utc()],
    ).map_err(|e| ManualRetryError::Db(e.to_string()))?;
    let new_jid = conn.last_insert_rowid();
    // automation_runs 伴随行：definition 关联任务才补（裸 timer job 无伴随不动）——
    // 与 enqueue_job_retry manual 同构（trigger='retry'，幂等键带 uuid 防撞）
    if let Ok(definition_id) = conn.query_row(
        "SELECT definition_id FROM automation_runs WHERE legacy_job_id=?", [jid], |r| r.get::<_, String>(0)) {
        conn.execute(
            "INSERT INTO automation_runs(id,definition_id,legacy_job_id,trigger_kind,status,idempotency_key,phase,created_at)
             VALUES(?,?,?,?,'queued',?,?,?)",
            rusqlite::params![format!("run:{}", uuid_v4()), definition_id, new_jid, "retry",
                format!("manual-retry:{jid}:{}", uuid_v4()), "人工重跑", now_utc()],
        ).map_err(|e| ManualRetryError::Db(e.to_string()))?;
    }
    log_event("info", "queue", &format!("#{jid} [{kind}] manual rerun -> new job #{new_jid} (attempt {new_attempt})"));
    Ok((new_jid, root, new_attempt))
}

/// 任务日志尾读结果：source ∈ file（queue_logs/{id}.log）| db（jobs.log 列）| none
pub(crate) struct JobLogTail {
    pub(crate) lines: Vec<String>,
    pub(crate) total_lines: usize,
    pub(crate) source: &'static str,
}

/// 读任务执行日志尾部（tail 行，调用方已钳 1..=1000）：文件日志优先，jobs.log 列兜底。
pub(crate) fn job_log_tail(jid: i64, tail: usize, conn: &Connection) -> JobLogTail {
    let tail = tail.max(1);
    let path = std::path::PathBuf::from(data_file("queue_logs")).join(format!("{jid}.log"));
    if let Ok(content) = std::fs::read_to_string(&path) {
        return finish_tail(&content, tail, "file");
    }
    let log: String = conn.query_row(
        "SELECT COALESCE(log,'') FROM jobs WHERE id=?", [jid], |r| r.get(0),
    ).inspect_err(qr_noise).unwrap_or_default();
    if log.trim().is_empty() { return JobLogTail { lines: vec![], total_lines: 0, source: "none" }; }
    finish_tail(&log, tail, "db")
}

/// 公共尾裁：按行拆→滤空行→取末 tail 行
fn finish_tail(content: &str, tail: usize, source: &'static str) -> JobLogTail {
    let lines: Vec<&str> = content.lines().filter(|l| !l.trim().is_empty()).collect();
    let total = lines.len();
    let start = total.saturating_sub(tail);
    JobLogTail {
        lines: lines[start..].iter().map(|s| s.to_string()).collect(),
        total_lines: total,
        source,
    }
}

/// 失败原因派生（查询层纯派生，不改表）：failed/degraded 行取 progress（超时原因/质量
/// 门控原因/错误摘要），progress 空则回落 jobs.log 末行摘要（截 200 字）；成功/停止态为空。
pub(crate) fn derive_job_error(status: &str, progress: &str, log: &str) -> String {
    if !["failed", "degraded"].contains(&status) { return String::new(); }
    let p = progress.trim();
    if !p.is_empty() { return p.chars().take(200).collect(); }
    log.lines().filter(|l| !l.trim().is_empty()).next_back()
        .map(|l| l.trim().chars().take(200).collect())
        .unwrap_or_default()
}

#[cfg(test)]
mod t2_queue_trace_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    /// 钉 ST_HOME（临时目录，经 data_file 间接解析防落生产 data/）+ 日志覆写；
    /// 持 ST_HOME_TEST_LOCK 全程（与 api 域 ST_HOME 系测试串行，粘性口径不摘）。
    fn t2_env(tag: &str) -> (std::sync::MutexGuard<'static, ()>, String) {
        let dir = crate::conn::g6_pin_home(tag);
        let g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        (g, dir)
    }

    /// T2 夹具：jobs 全列 + automation 控制面（伴随行断言用）；队列域最小建表
    /// （queue_timeout_tests:queue_fixture 同款）
    fn t2_fixture() -> Connection {
        let m = Connection::open_in_memory().unwrap();
        m.execute_batch(
            "CREATE TABLE jobs(id INTEGER PRIMARY KEY AUTOINCREMENT,
                kind TEXT,label TEXT,argv TEXT,status TEXT DEFAULT 'queued',progress TEXT,
                pid INTEGER,exit_code INTEGER,created_at TEXT,started_at TEXT,finished_at TEXT,
                log TEXT DEFAULT '',retry_of INTEGER,attempt INTEGER NOT NULL DEFAULT 1,
                max_attempts INTEGER NOT NULL DEFAULT 1,next_attempt_at TEXT NOT NULL DEFAULT '',
                dead_letter INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE automation_runs(id TEXT PRIMARY KEY, definition_id TEXT NOT NULL,
                legacy_job_id INTEGER UNIQUE, trigger_kind TEXT NOT NULL DEFAULT 'legacy',
                status TEXT NOT NULL, idempotency_key TEXT NOT NULL DEFAULT '',
                input_hash TEXT NOT NULL DEFAULT '', phase TEXT NOT NULL DEFAULT '',
                tokens INTEGER NOT NULL DEFAULT 0, steps INTEGER NOT NULL DEFAULT 0,
                output_uri TEXT NOT NULL DEFAULT '', error_code TEXT NOT NULL DEFAULT '',
                created_at TEXT NOT NULL DEFAULT '', started_at TEXT NOT NULL DEFAULT '',
                finished_at TEXT NOT NULL DEFAULT '');
             CREATE TABLE automation_definitions(id TEXT PRIMARY KEY, kind TEXT NOT NULL,
                label TEXT NOT NULL, status TEXT NOT NULL DEFAULT 'draft',
                enabled INTEGER NOT NULL DEFAULT 0, version INTEGER NOT NULL DEFAULT 1,
                config_json TEXT NOT NULL DEFAULT '{}', authority_snapshot TEXT NOT NULL DEFAULT '',
                created_at TEXT NOT NULL, updated_at TEXT NOT NULL);",
        ).unwrap();
        m
    }

    fn insert_job_full(conn: &Connection, kind: &str, status: &str, progress: &str, log: &str,
                       retry_of: Option<i64>, attempt: i64, argv: &str) -> i64 {
        conn.execute(
            "INSERT INTO jobs(kind,label,argv,status,progress,log,retry_of,attempt,created_at)
             VALUES(?,?,?,?,?,?,?,?,?)",
            rusqlite::params![kind, "测试任务", argv, status, progress, log, retry_of, attempt, now_utc()],
        ).unwrap();
        conn.last_insert_rowid()
    }

    // ── queue_manual_retry：404 / 409（running/queued） / 400（kind 注册表） ──

    #[test]
    fn retry_missing_job_is_not_found() {
        let (_g, _dir) = t2_env("miss");
        let conn = t2_fixture();
        assert_eq!(queue_manual_retry(&conn, 999), Err(ManualRetryError::NotFound));
    }

    #[test]
    fn retry_running_and_queued_jobs_are_busy() {
        let (_g, _dir) = t2_env("busy");
        let conn = t2_fixture();
        let running = insert_job_full(&conn, "graph_index", "running", "", "", None, 1, "[\"graph_index\"]");
        assert_eq!(queue_manual_retry(&conn, running),
            Err(ManualRetryError::Busy("任务仍在执行".into())), "running 拒「任务仍在执行」");
        let queued = insert_job_full(&conn, "graph_index", "queued", "", "", None, 1, "[\"graph_index\"]");
        assert_eq!(queue_manual_retry(&conn, queued),
            Err(ManualRetryError::Busy("任务已排队，等待执行".into())), "queued 同口径拒（防重复叠加）");
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM jobs", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 2, "拒绝路径零新行");
    }

    #[test]
    fn retry_unknown_kind_rejected_by_registry() {
        let (_g, _dir) = t2_env("badkind");
        let conn = t2_fixture();
        let jid = insert_job_full(&conn, "eval_run", "failed", "boom", "", None, 1, "[\"eval_run\"]");
        assert_eq!(queue_manual_retry(&conn, jid),
            Err(ManualRetryError::BadKind("eval_run".into())),
            "摘除注册表的 kind（R14-05 eval_run 先例）不得借重跑回流");
    }

    // ── 成功路径：新行 retry_of 链 / attempt 递进 / 连点叠加 / 伴随行 ──

    #[test]
    fn retry_failed_job_creates_new_row_with_lineage() {
        let (_g, _dir) = t2_env("lineage");
        let conn = t2_fixture();
        let jid = insert_job_full(&conn, "graph_index", "failed", "预算不足", "", None, 1, "[\"graph_index\"]");
        let (new_jid, root, attempt) = queue_manual_retry(&conn, jid).unwrap();
        assert_ne!(new_jid, jid, "重跑=新建执行行");
        assert_eq!(root, jid, "首代重跑谱系根=原 id");
        assert_eq!(attempt, 2, "attempt 递进");
        let (kind, argv, status, retry_of, new_attempt, max_att): (String, String, String, i64, i64, i64) =
            conn.query_row(
                "SELECT kind,argv,status,retry_of,attempt,max_attempts FROM jobs WHERE id=?", [new_jid],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?))).unwrap();
        assert_eq!((kind.as_str(), argv.as_str(), status.as_str()),
            ("graph_index", "[\"graph_index\"]", "queued"), "kind+argv 承接原行、状态 queued");
        assert_eq!((retry_of, new_attempt, max_att), (jid, 2, 2), "谱系列正确且不放大自动重试名额");
        assert!(!conn.query_row::<String, _, _>(
            "SELECT next_attempt_at FROM jobs WHERE id=?", [new_jid], |r| r.get(0)).unwrap().is_empty(),
            "next_attempt_at=now（runner 立即可拾取）");
        // 原行终态不被动
        let orig: String = conn.query_row("SELECT status FROM jobs WHERE id=?", [jid], |r| r.get(0)).unwrap();
        assert_eq!(orig, "failed");
    }

    #[test]
    fn retry_of_retry_row_keeps_root_lineage() {
        let (_g, _dir) = t2_env("chain");
        let conn = t2_fixture();
        let a = insert_job_full(&conn, "insights", "failed", "x", "", None, 1, "[\"insights\"]");
        let (b, _, _) = queue_manual_retry(&conn, a).unwrap();
        conn.execute("UPDATE jobs SET status='failed',finished_at=? WHERE id=?",
            rusqlite::params![now_utc(), b]).unwrap();
        let (_c, root, attempt) = queue_manual_retry(&conn, b).unwrap();
        assert_eq!(root, a, "重跑链谱系根恒指向始祖（enqueue_job_retry root 语义同口径）");
        assert_eq!(attempt, 3, "attempt 沿链递进");
        // 整链一查全命中（UI/黑盒验收口径）
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM jobs WHERE retry_of=?", [a], |r| r.get(0)).unwrap();
        assert_eq!(n, 2, "WHERE retry_of=root 命中整条重跑链");
    }

    #[test]
    fn retry_allows_repeated_clicks_and_terminal_variants() {
        let (_g, _dir) = t2_env("repeat");
        let conn = t2_fixture();
        let failed = insert_job_full(&conn, "crystal", "failed", "x", "", None, 1, "[\"crystal\"]");
        let done = insert_job_full(&conn, "memory_health", "done", "完成", "", None, 1, "[\"memory_health\"]");
        let degraded = insert_job_full(&conn, "wiki_auto", "degraded", "质量门控未过", "", None, 1, "[\"wiki_auto\"]");
        let killed = insert_job_full(&conn, "ingest", "killed", "", "", None, 1, "[\"ingest\"]");
        // 连点两次 → 两个新行（人工重跑允许连点）
        let (r1, _, _) = queue_manual_retry(&conn, failed).unwrap();
        let (r2, _, _) = queue_manual_retry(&conn, failed).unwrap();
        assert_ne!(r1, r2, "每次点都新建一次执行");
        assert!(queue_manual_retry(&conn, done).is_ok(), "done 可重跑");
        assert!(queue_manual_retry(&conn, degraded).is_ok(), "degraded（质量门控未过）可重跑");
        assert!(queue_manual_retry(&conn, killed).is_ok(), "killed 可重跑");
    }

    #[test]
    fn retry_creates_automation_runs_companion_for_linked_jobs() {
        let (_g, _dir) = t2_env("companion");
        let conn = t2_fixture();
        let jid = insert_job_full(&conn, "graph_index", "failed", "x", "", None, 1, "[\"graph_index\"]");
        conn.execute(
            "INSERT INTO automation_runs(id,definition_id,legacy_job_id,trigger_kind,status,created_at)
             VALUES('run:t2c','builtin:graph_index',?,'automatic','failed',?)",
            rusqlite::params![jid, now_utc()]).unwrap();
        let (new_jid, _, _) = queue_manual_retry(&conn, jid).unwrap();
        let (definition_id, trigger, phase): (String, String, String) = conn.query_row(
            "SELECT definition_id,trigger_kind,phase FROM automation_runs WHERE legacy_job_id=?",
            [new_jid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
        assert_eq!(definition_id, "builtin:graph_index");
        assert_eq!(trigger, "retry", "人工重跑伴随行 trigger=retry");
        assert_eq!(phase, "人工重跑");
        // 裸 timer job（无伴随）不新增伴随行
        let bare = insert_job_full(&conn, "refresh_kernel", "failed", "x", "", None, 1, "[\"refresh_kernel\"]");
        let (bare_new, _, _) = queue_manual_retry(&conn, bare).unwrap();
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM automation_runs WHERE legacy_job_id=?", [bare_new], |r| r.get(0)).unwrap();
        assert_eq!(n, 0, "无 definition 关联的裸 job 不补伴随行");
    }

    // ── job_log_tail：文件优先 / db 兜底 / none ──

    #[test]
    fn log_tail_reads_file_first_with_tail_window() {
        let (_g, _dir) = t2_env("tailfile");
        let conn = t2_fixture();
        let jid = insert_job_full(&conn, "ingest", "failed", "x", "库内日志不应命中（文件优先）", None, 1, "[]");
        let dir = std::path::PathBuf::from(data_file("queue_logs"));
        std::fs::create_dir_all(&dir).unwrap();
        let body: String = (1..=30).map(|i| format!("line-{i}\n")).collect();
        std::fs::write(dir.join(format!("{jid}.log")), &body).unwrap();
        let t = job_log_tail(jid, 10, &conn);
        assert_eq!(t.source, "file");
        assert_eq!(t.total_lines, 30);
        assert_eq!(t.lines.len(), 10, "tail 窗口取末 10 行");
        assert_eq!(t.lines[0], "line-21");
        assert_eq!(t.lines[9], "line-30");
        std::fs::remove_file(dir.join(format!("{jid}.log"))).ok();
    }

    #[test]
    fn log_tail_falls_back_to_db_log_column() {
        let (_g, _dir) = t2_env("taildb");
        let conn = t2_fixture();
        let jid = insert_job_full(&conn, "insights", "done", "完成",
            "{\"ok\":1}\n{\"bytes\":240}", None, 1, "[]");
        let t = job_log_tail(jid, 200, &conn);
        assert_eq!(t.source, "db", "native 任务无文件日志回落 jobs.log 列");
        assert_eq!(t.lines, vec!["{\"ok\":1}".to_string(), "{\"bytes\":240}".to_string()]);
        let none = insert_job_full(&conn, "crystal", "done", "完成", "", None, 1, "[]");
        let t2 = job_log_tail(none, 200, &conn);
        assert_eq!((t2.source, t2.lines.len(), t2.total_lines), ("none", 0, 0),
            "两处皆无 → none（API 层给老任务日志提示）");
    }

    // ── derive_job_error：失败/超时出原因，成功为空 ──

    #[test]
    fn derive_error_covers_failed_timeout_degraded_and_empty_on_success() {
        assert_eq!(derive_job_error("failed", "执行超时（超过 1800s 已强制终止）", ""),
            "执行超时（超过 1800s 已强制终止）", "超时原因取 progress");
        assert_eq!(derive_job_error("failed", "预算不足", ""), "预算不足");
        assert_eq!(derive_job_error("failed", "", " Traceback (most recent call last):\nValueError: boom"),
            "ValueError: boom", "progress 空回落日志末行摘要");
        assert_eq!(derive_job_error("degraded", "质量门控未过：简报正文过短", ""),
            "质量门控未过：简报正文过短", "degraded 属跑失败口径");
        assert_eq!(derive_job_error("done", "完成", "{}"), "", "成功为空");
        assert_eq!(derive_job_error("killed", "旧进度行", "x"), "", "用户停止态不算失败原因");
        let long: String = "长".repeat(300);
        assert_eq!(derive_job_error("failed", &long, "").chars().count(), 200, "错误摘要截 200 字");
    }
}

// 拆分桥接：adjudicate/memhealth 自本文件迁出后，历史 `crate:queue:X` 显式引用
// 与根部 glob 供给链保持不变（经本 re-export 转发；二域不再直接挂根部 glob，避免同名二义）
pub(crate) use crate::adjudicate::*;
pub(crate) use crate::memhealth::*;

// ── wiki_roll（Wiki 月度滚动维护，）：注册面/超时/缺省排程 seeding 守卫 ──
#[cfg(test)]
mod wiki_roll_registration_tests {
    use super::*;

    /// G6 纪律：seeding 里 log_event 会经 data_root 触碰数据根——钉临时 ST_HOME
    ///（g6_pin_home 先例，进程锁串行防并行 env 互踩）
    fn pin_home(tag: &str) -> std::sync::MutexGuard<'static, ()> {
        let g = crate::rules_api::ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_wroll_reg_{tag}-{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        crate::log::log_path_override_set(
            Some(dir.join("logs/kernel.log").to_str().unwrap().to_string()));
        g
    }

    fn jobs_only_fixture() -> Connection {
        let m = Connection::open_in_memory().unwrap();
        m.execute_batch(
            "CREATE TABLE jobs(id INTEGER PRIMARY KEY AUTOINCREMENT,
                kind TEXT,label TEXT,argv TEXT,status TEXT DEFAULT 'queued',progress TEXT,
                pid INTEGER,exit_code INTEGER,created_at TEXT,started_at TEXT,finished_at TEXT,
                log TEXT DEFAULT '',retry_of INTEGER,attempt INTEGER NOT NULL DEFAULT 1,
                max_attempts INTEGER NOT NULL DEFAULT 1,next_attempt_at TEXT NOT NULL DEFAULT '',
                dead_letter INTEGER NOT NULL DEFAULT 0);",
        ).unwrap();
        m
    }

    #[test]
    fn wiki_roll_registered_and_default_schedule_seeded_on_first_init() {
        let _home = pin_home("seed_first");
        let conn = jobs_only_fixture();
        // 升级前无 builtin:wiki_roll → init 首启创建定义并种 monthly@1@03:37 缺省排程
        init_run_schema(&conn).unwrap();
        let (status, enabled): (String, i64) = conn.query_row(
            "SELECT status,enabled FROM automation_definitions WHERE id='builtin:wiki_roll'",
            [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((status.as_str(), enabled), ("active", 1), "缺省开：active+enabled");
        let (schedule, next): (String, String) = conn.query_row(
            "SELECT schedule,next_run_at FROM automation_schedules WHERE definition_id='builtin:wiki_roll'",
            [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(schedule, "monthly@1@03:37", "避开 03:07 每日链的月度点");
        let parsed = chrono::DateTime::parse_from_rfc3339(&next)
            .expect("next_run_at 须为可解析 RFC3339");
        assert!(parsed > chrono::Utc::now(), "下次运行时刻应在未来: {next}");
        assert_eq!(parsed.format("%d%H%M").to_string(), "010337",
            "下次运行须落在某月 1 日 03:37（本地 +08:00）");
        // 二次 init（定义已存在）：不重种——用户改排程后重启不复活
        conn.execute(
            "UPDATE automation_schedules SET schedule='daily@09:00',next_run_at='2026-01-01T09:00:00+08:00'
             WHERE definition_id='builtin:wiki_roll'", []).unwrap();
        init_run_schema(&conn).unwrap();
        let schedule2: String = conn.query_row(
            "SELECT schedule FROM automation_schedules WHERE definition_id='builtin:wiki_roll'",
            [], |r| r.get(0)).unwrap();
        assert_eq!(schedule2, "daily@09:00", "已存在的排程二次 init 不得覆盖");
    }

    #[test]
    fn wiki_roll_seed_respects_user_disabled_definition() {
        // 用户升级前手动删过排程但定义在（enabled 仍 1 的极端场景）：二次 init 不得重种
        let _home = pin_home("seed_keep");
        let conn = jobs_only_fixture();
        init_run_schema(&conn).unwrap();
        conn.execute("DELETE FROM automation_schedules WHERE definition_id='builtin:wiki_roll'", []).unwrap();
        init_run_schema(&conn).unwrap();
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM automation_schedules WHERE definition_id='builtin:wiki_roll'",
            [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0, "升级前已存在的定义（含被用户删排程）重启不复活排程");
    }

    /// 失败注入：种子行写失败 → 定义+排程原子对整体回滚，
    /// 「下次重启」（注入面移除后重跑）自动重试成功。旧实现两步各自 autocommit，
    /// 此路径定义已落库 → wiki_roll_pre_existed 恒 true → 排程永不再种
    /// （「下次重启重试」声明失实的事故路径）。
    /// 注入面：只有 automation_definitions 表、无 automation_schedules → 排程 INSERT
    /// 必失败（no such table），精确复现「定义已提交、种子行写失败」半完成态。
    #[test]
    fn wiki_roll_seed_write_failure_rolls_back_definition_and_retries() {
        let _home = pin_home("seed_retry");
        let conn = jobs_only_fixture();
        conn.execute_batch(
            "CREATE TABLE automation_definitions(
               id TEXT PRIMARY KEY, kind TEXT NOT NULL, label TEXT NOT NULL,
               status TEXT NOT NULL DEFAULT 'draft', enabled INTEGER NOT NULL DEFAULT 0,
               version INTEGER NOT NULL DEFAULT 1, config_json TEXT NOT NULL DEFAULT '{}',
               authority_snapshot TEXT NOT NULL DEFAULT '', created_at TEXT NOT NULL,
               updated_at TEXT NOT NULL);",
        ).unwrap();
        let now = now_utc();
        let r = seed_wiki_roll_definition_and_schedule(&conn, "builtin:wiki_roll",
            "Wiki 月度滚动维护（陈旧度 top-N 重生）", &now);
        assert!(r.is_err(), "排程表缺失=种子行写失败（注入面必须命中）");
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM automation_definitions WHERE id='builtin:wiki_roll'",
            [], |x| x.get(0)).unwrap();
        assert_eq!(n, 0,
            "写失败须连定义一并回滚（下次重启 pre_existed=false 可重试）——\
             旧实现定义已 autocommit 落库，pre_existed 恒 true 永不再种");
        // 「下次重启」：注入面移除（补齐排程表）后重跑 → 定义+排程双双落库
        conn.execute_batch(
            "CREATE TABLE automation_schedules(
               definition_id TEXT PRIMARY KEY, schedule TEXT NOT NULL DEFAULT '',
               timezone TEXT NOT NULL DEFAULT 'Asia/Shanghai', next_run_at TEXT NOT NULL DEFAULT '',
               last_enqueued_at TEXT NOT NULL DEFAULT '',
               FOREIGN KEY(definition_id) REFERENCES automation_definitions(id));",
        ).unwrap();
        let seeded = seed_wiki_roll_definition_and_schedule(&conn, "builtin:wiki_roll",
            "Wiki 月度滚动维护（陈旧度 top-N 重生）", &now).unwrap();
        assert!(seeded, "重试成功=定义与排程均已落库（同一原子对）");
        let (def_n, schedule): (i64, String) = conn.query_row(
            "SELECT (SELECT COUNT(*) FROM automation_definitions WHERE id='builtin:wiki_roll'), \
                    (SELECT schedule FROM automation_schedules WHERE definition_id='builtin:wiki_roll')",
            [], |x| Ok((x.get(0)?, x.get(1)?))).unwrap();
        assert_eq!((def_n, schedule.as_str()), (1, "monthly@1@03:37"),
            "重试后定义与缺省排程须双双在库");
    }
}
