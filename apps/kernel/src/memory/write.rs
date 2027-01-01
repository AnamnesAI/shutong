//! 记忆写入公共用例（原自 `agent.rs` / `ingest.rs` 共同写入链原样收拢）。
//!
//! 职责边界：
//! 调用方（`api_native:remember_api`、`agent:process_document_core`、`api_mem:pending_resolve_api` 等）
//!   负责入参校验、身份/空间授权、嵌入器生命周期与加锁顺序、审计与后置字段更新。
//! 本模块负责统一的写入核心：
//!   1. `owner`（空串回落 `"shared"`）与 `event_date` 归一化；
//!   2. 打开 `kernel.db`，对活跃记忆执行 `cosine >= 0.92` 去重（保留既有跨空间全局查重语义）；
//!   3. `kernel.db` 单事务内原子写入 `memories` 镜像 + `outbox` `upsert` 事件；
//!   4. 提交后再写 `memory.db` 真相源，失败仅记 warn 并附 `warning` 字段，不回滚已提交镜像。

use rusqlite::Connection;

use crate::agent::normalize_event_date;
use crate::bootstrap::device_id;
use crate::conn::kernel_db;
use crate::log::log_event;
use crate::obs::{blob_to_vec, cosine, uuid_v4, vec_to_blob, Embedder};
use crate::util::{mem_db_raw, row_ok};

pub(crate) fn validate_source_kind(raw: &str) -> Result<&'static str, String> {
    match raw.trim() {
        "" => Ok(""),
        "human_explicit" => Ok("human_explicit"),
        "agent_experience" => Ok("agent_experience"),
        "tool_trace" => Ok("tool_trace"),
        "llm_inferred" => Ok("llm_inferred"),
        other => Err(format!(
            "invalid source_kind '{other}': expected human_explicit|agent_experience|tool_trace|llm_inferred"
        )),
    }
}

pub(crate) fn source_kind_trust_rank(kind: &str) -> u8 {
    match kind.trim() {
        "human_explicit" => 3,
        "agent_experience" | "tool_trace" | "" => 2,
        "llm_inferred" => 1,
        _ => 1,
    }
}

/// Calibrated retrieval multiplier for RRF k=60 (~1.6% per rank).
/// Keeps legacy empty `source_kind` neutral (1.000) without overriding a full rank step.
pub(crate) fn source_kind_trust_multiplier(kind: &str) -> f64 {
    match source_kind_trust_rank(kind) {
        3 => 1.012,
        2 => 1.000,
        _ => 0.985,
    }
}

pub(crate) fn remember_core(
    emb: &mut Embedder,
    content: &str,
    title: &str,
    mtype: &str,
    imp: f64,
    cap: f64,
    owner: &str,
) -> serde_json::Value {
    remember_core_src(emb, content, title, mtype, imp, cap, "", owner)
}

pub(crate) fn remember_core_src(
    emb: &mut Embedder,
    content: &str,
    title: &str,
    mtype: &str,
    imp: f64,
    cap: f64,
    source_ref: &str,
    owner: &str,
) -> serde_json::Value {
    remember_core_event(emb, content, title, mtype, imp, cap, source_ref, "", owner)
}

pub(crate) fn remember_core_event(
    emb: &mut Embedder,
    content: &str,
    title: &str,
    mtype: &str,
    imp: f64,
    cap: f64,
    source_ref: &str,
    event_date: &str,
    owner: &str,
) -> serde_json::Value {
    remember_core_event_spaced(
        emb, content, title, mtype, imp, cap, source_ref, event_date, "default", owner,
    )
}

pub(crate) fn remember_core_event_spaced(
    emb: &mut Embedder,
    content: &str,
    title: &str,
    mtype: &str,
    imp: f64,
    cap: f64,
    source_ref: &str,
    event_date: &str,
    space: &str,
    owner: &str,
) -> serde_json::Value {
    remember_core_event_spaced_superseding(
        emb, content, title, mtype, imp, cap, source_ref, event_date, space, owner, None,
    )
}

pub(crate) fn remember_core_event_spaced_superseding(
    emb: &mut Embedder,
    content: &str,
    title: &str,
    mtype: &str,
    imp: f64,
    cap: f64,
    source_ref: &str,
    event_date: &str,
    space: &str,
    owner: &str,
    supersedes_id: Option<&str>,
) -> serde_json::Value {
    let event_date = normalize_event_date(event_date);
    let vec = emb.embed(&[content.to_string()]).remove(0);
    remember_event_persist_superseding(
        &vec,
        content,
        title,
        mtype,
        imp,
        cap,
        source_ref,
        &event_date,
        space,
        owner,
        supersedes_id,
    )
}

/// 记忆持久化核心（向量已计算；免 Embedder 可直接用隔离夹具测试所有降级路径）。
pub(crate) fn remember_event_persist(
    vec: &[f32],
    content: &str,
    title: &str,
    mtype: &str,
    imp: f64,
    cap: f64,
    source_ref: &str,
    event_date: &str,
    space: &str,
    owner: &str,
) -> serde_json::Value {
    remember_event_persist_superseding(
        vec, content, title, mtype, imp, cap, source_ref, event_date, space, owner, None,
    )
}

pub(crate) fn remember_event_persist_superseding(
    vec: &[f32],
    content: &str,
    title: &str,
    mtype: &str,
    imp: f64,
    cap: f64,
    source_ref: &str,
    event_date: &str,
    space: &str,
    owner: &str,
    supersedes_id: Option<&str>,
) -> serde_json::Value {
    let owner = if owner.trim().is_empty() {
        "shared"
    } else {
        owner.trim()
    };
    let event_date = normalize_event_date(event_date);
    let mut conn = match Connection::open(&kernel_db()) {
        Ok(c) => c,
        Err(e) => {
            log_event("warn", "db-write", &format!("remember 打开 kernel.db 失败: {e}"));
            return serde_json::json!({"ok": false, "error": format!("kernel.db 打开失败: {e}")});
        }
    };

    let supersedes_id = supersedes_id.map(str::trim).filter(|s| !s.is_empty());
    let dup: Option<(f32, String)> = {
        let probe = conn
            .prepare("SELECT id,title,vector FROM memories WHERE status='active'")
            .and_then(|mut stmt| {
                let rows = stmt.query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Vec<u8>>(2)?,
                    ))
                })?;
                let mut dup: Option<(f32, String)> = None;
                for row in rows.filter_map(row_ok) {
                    if supersedes_id == Some(row.0.as_str()) {
                        continue;
                    }
                    let sim = cosine(vec, &blob_to_vec(&row.2));
                    if dup.as_ref().map_or(true, |(s, _)| sim > *s) {
                        dup = Some((sim, row.1));
                    }
                }
                Ok(dup)
            });
        match probe {
            Ok(d) => d,
            Err(e) => {
                log_event(
                    "warn",
                    "db-write",
                    &format!("remember 查重失败放行（重复风险降级）: {e}"),
                );
                None
            }
        }
    };
    if let Some((sim, t)) = dup.as_ref() {
        if *sim >= 0.92 {
            return serde_json::json!({"ok": false, "reason": "duplicate", "sim": sim, "existing": t});
        }
    }

    let id = format!("mem_{}", &uuid_v4()[..12]);
    let tx = match conn.transaction() {
        Ok(t) => t,
        Err(e) => {
            log_event("warn", "db-write", &format!("remember 事务开启失败: {e}"));
            return serde_json::json!({"ok": false, "id": id, "error": format!("事务开启失败: {e}")});
        }
    };
    if let Err(e) = tx.execute(
        "INSERT INTO memories(id,title,content,type,importance,labels,source_ref,status,vector,origin,space_id,rev)
         VALUES(?,?,?,?,?,?,?,?,?, 'desktop',?,1)",
        rusqlite::params![
            id,
            title,
            content,
            mtype,
            imp.min(cap),
            "",
            source_ref,
            "active",
            vec_to_blob(vec),
            space
        ],
    ) {
        log_event("warn", "db-write", &format!("remember 写镜像失败: {e}"));
        return serde_json::json!({"ok": false, "error": format!("镜像写入失败: {e}")});
    }
    let event_id = format!("{}:{}", device_id(), uuid_v4());
    if let Err(e) = tx.execute(
        "INSERT OR IGNORE INTO outbox(event_id,space_id,object_type,object_id,op,base_revision,revision,payload,created_at)
         VALUES(?,?,?,?,?,?,?,?, datetime('now'))",
        rusqlite::params![
            event_id,
            space,
            "memory",
            id,
            "upsert",
            0,
            1,
            serde_json::json!({"title": title, "content": content, "type": mtype,
                               "importance": imp.min(cap)})
            .to_string()
        ],
    ) {
        log_event(
            "warn",
            "db-write",
            &format!("remember 写 outbox 失败（镜像已回滚）: {e}"),
        );
        return serde_json::json!({"ok": false, "error": format!("outbox 写入失败: {e}")});
    }
    let mut kern_superseded = false;
    if let Some(old_id) = supersedes_id {
        let old_rev: Option<i64> = tx
            .query_row(
                "SELECT COALESCE(rev, 1) FROM memories WHERE id=?1 AND status='active'",
                [old_id],
                |r| r.get(0),
            )
            .ok();
        if let Some(base_rev) = old_rev {
            let next_rev = base_rev + 1;
            let updated = tx
                .execute(
                    "UPDATE memories SET status='superseded', rev=?1 WHERE id=?2 AND status='active'",
                    rusqlite::params![next_rev, old_id],
                )
                .unwrap_or(0);
            if updated > 0 {
                let sup_event_id = format!("{}:{}", device_id(), uuid_v4());
                if let Err(e) = tx.execute(
                    "INSERT OR IGNORE INTO outbox(event_id,space_id,object_type,object_id,op,base_revision,revision,payload,created_at)
                     VALUES(?,?,?,?,?,?,?,?, datetime('now'))",
                    rusqlite::params![
                        sup_event_id,
                        space,
                        "memory",
                        old_id,
                        "upsert",
                        base_rev,
                        next_rev,
                        serde_json::json!({"status": "superseded", "supersedes": id, "is_latest": 0})
                            .to_string()
                    ],
                ) {
                    log_event(
                        "warn",
                        "db-write",
                        &format!("remember supersede outbox insert failed: {e}"),
                    );
                    return serde_json::json!({"ok": false, "error": "failed to record supersede sync event"});
                }
                kern_superseded = true;
            }
        }
    }
    if let Err(e) = tx.commit() {
        log_event("warn", "db-write", &format!("remember 事务提交失败: {e}"));
        return serde_json::json!({"ok": false, "error": format!("事务提交失败: {e}")});
    }

    let mut truth_warn = String::new();
    let mut mem_superseded = false;
    match mem_db_raw().and_then(|mut d| {
        let m_tx = d.transaction()?;
        m_tx.execute(
            "INSERT OR IGNORE INTO memories(id,title,content,type,importance,labels,source_ref,created_at,status,owner,last_confirmed,claim_status,importance_cap,relation,is_latest,valid_from,valid_to,cognitive_type,follow_up_at,supersedes,event_date,space_id)
             VALUES(?,?,?,?,?,'','',datetime('now'),'active',?,datetime('now'),'asserted',1.0,'',1,'','','','', '',?,?)",
            rusqlite::params![id, title, content, mtype, imp.min(cap), owner, event_date, space],
        )?;
        if let Some(old_id) = supersedes_id {
            // Canonical T1 direction: old.supersedes = new (forward old -> new edge).
            let updated = m_tx.execute(
                "UPDATE memories SET status='superseded', is_latest=0, supersedes=?1, relation='replaces' WHERE id=?2 AND status='active'",
                rusqlite::params![id, old_id],
            )?;
            mem_superseded = updated > 0;
        }
        m_tx.commit()
    }) {
        Ok(_) => {}
        Err(e) => {
            log_event(
                "warn",
                "db-write",
                &format!("remember 真相源写入失败（refresh_kernel 可重建）: {e}"),
            );
            truth_warn = format!("真相源写入失败，待 refresh_kernel 重建: {e}");
        }
    }
    let mut out = match dup {
        Some((sim, _)) => serde_json::json!({"ok": true, "id": id, "nearest": sim}),
        None => serde_json::json!({"ok": true, "id": id}),
    };
    out["owner"] = serde_json::json!(owner);
    if let Some(old_id) = supersedes_id {
        let applied = mem_superseded && kern_superseded;
        if !applied {
            log_event(
                "warn",
                "db-write",
                &format!("remember supersede partially applied: mem={mem_superseded} kern={kern_superseded}"),
            );
        }
        out["supersedes"] = serde_json::json!(old_id);
        out["superseded_applied"] = serde_json::json!(applied);
    }
    if !truth_warn.is_empty() {
        out["warning"] = serde_json::json!(truth_warn);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    struct FixtureGuard {
        _lock: std::sync::MutexGuard<'static, ()>,
        old_home: Option<std::ffi::OsString>,
        dir: PathBuf,
    }

    impl FixtureGuard {
        fn new(label: &str, init_truth: bool) -> Self {
            let lock = crate::ST_HOME_TEST_LOCK
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let old_home = std::env::var_os("ST_HOME");
            let dir = std::env::temp_dir().join(format!("st_mem_write_{label}_{}", uuid_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            std::env::set_var("ST_HOME", &dir);

            let kconn = Connection::open(&kernel_db()).unwrap();
            kconn
                .execute_batch(
                    "CREATE TABLE memories(
                        id TEXT PRIMARY KEY,
                        title TEXT,
                        content TEXT,
                        type TEXT,
                        importance REAL,
                        labels TEXT,
                        source_ref TEXT,
                        status TEXT,
                        vector BLOB,
                        origin TEXT,
                        space_id TEXT,
                        rev INTEGER
                    );
                    CREATE TABLE outbox(
                        event_id TEXT PRIMARY KEY,
                        space_id TEXT,
                        object_type TEXT,
                        object_id TEXT,
                        op TEXT,
                        base_revision INTEGER,
                        revision INTEGER,
                        payload TEXT,
                        created_at TEXT
                    );",
                )
                .unwrap();
            drop(kconn);

            if init_truth {
                let mconn = Connection::open(dir.join("memory.db")).unwrap();
                mconn
                    .execute_batch(
                        "CREATE TABLE memories(
                            id TEXT PRIMARY KEY,
                            title TEXT,
                            content TEXT,
                            type TEXT,
                            importance REAL,
                            labels TEXT,
                            source_ref TEXT,
                            created_at TEXT,
                            status TEXT,
                            owner TEXT,
                            last_confirmed TEXT,
                            claim_status TEXT,
                            importance_cap REAL,
                            relation TEXT,
                            is_latest INTEGER,
                            valid_from TEXT,
                            valid_to TEXT,
                            cognitive_type TEXT,
                            follow_up_at TEXT,
                            supersedes TEXT,
                            event_date TEXT,
                            space_id TEXT
                        );",
                    )
                    .unwrap();
            }

            Self {
                _lock: lock,
                old_home,
                dir,
            }
        }

        fn counts(&self) -> (i64, i64, i64) {
            let k = Connection::open(&kernel_db()).unwrap();
            let km: i64 = k
                .query_row("SELECT COUNT(*) FROM memories", [], |r| r.get(0))
                .unwrap();
            let ob: i64 = k
                .query_row("SELECT COUNT(*) FROM outbox", [], |r| r.get(0))
                .unwrap();
            let tm: i64 = Connection::open(self.dir.join("memory.db"))
                .ok()
                .and_then(|m| {
                    m.query_row("SELECT COUNT(*) FROM memories", [], |r| r.get(0))
                        .ok()
                })
                .unwrap_or(0);
            (km, ob, tm)
        }
    }

    impl Drop for FixtureGuard {
        fn drop(&mut self) {
            match self.old_home.take() {
                Some(v) => std::env::set_var("ST_HOME", v),
                None => std::env::remove_var("ST_HOME"),
            }
        }
    }

    #[test]
    fn duplicate_request_returns_duplicate_with_zero_extra_outbox() {
        let fx = FixtureGuard::new("dup", true);
        let r1 = remember_event_persist(
            &[1.0, 0.0, 0.0],
            "synthetic fact alpha",
            "Alpha",
            "fact",
            0.8,
            1.0,
            "",
            "2026-12-01",
            "default",
            "",
        );
        assert_eq!(r1["ok"], true);
        assert_eq!(r1["owner"], "shared");
        assert_eq!(fx.counts(), (1, 1, 1));

        let r2 = remember_event_persist(
            &[1.0, 0.0, 0.0],
            "synthetic fact alpha",
            "Alpha",
            "fact",
            0.8,
            1.0,
            "",
            "2026-12-01",
            "default",
            "tester",
        );
        assert_eq!(r2["ok"], false);
        assert_eq!(r2["reason"], "duplicate");
        assert_eq!(r2["existing"], "Alpha");
        assert_eq!(fx.counts(), (1, 1, 1));
    }

    #[test]
    fn cross_space_same_text_locks_current_dedup_behavior() {
        let fx = FixtureGuard::new("cross_space", true);
        let r1 = remember_event_persist(
            &[0.0, 1.0, 0.0],
            "synthetic cross space note",
            "SpaceA Note",
            "fact",
            0.7,
            1.0,
            "",
            "",
            "space_a",
            "alice",
        );
        assert_eq!(r1["ok"], true);
        // 既有行为：active 查重未按 space_id 过滤，第二空间同向量当前判 duplicate。
        // 本测试锁定重构前后语义完全一致，不擅自更改业务预期。
        let r2 = remember_event_persist(
            &[0.0, 1.0, 0.0],
            "synthetic cross space note",
            "SpaceB Note",
            "fact",
            0.7,
            1.0,
            "",
            "",
            "space_b",
            "bob",
        );
        assert_eq!(r2["ok"], false);
        assert_eq!(r2["reason"], "duplicate");
        assert_eq!(fx.counts(), (1, 1, 1));
    }

    #[test]
    fn concurrent_writes_succeed_with_exact_event_counts() {
        let fx = FixtureGuard::new("concurrent", true);
        let vecs: Vec<[f32; 4]> = vec![
            [1.0, 0.0, 0.0, 0.0],
            [0.0, 1.0, 0.0, 0.0],
            [0.0, 0.0, 1.0, 0.0],
            [0.0, 0.0, 0.0, 1.0],
        ];
        let handles: Vec<_> = vecs
            .into_iter()
            .enumerate()
            .map(|(i, v)| {
                std::thread::spawn(move || {
                    remember_event_persist(
                        &v,
                        &format!("concurrent note {i}"),
                        &format!("C{i}"),
                        "fact",
                        0.6,
                        1.0,
                        "",
                        "",
                        "default",
                        "worker",
                    )
                })
            })
            .collect();
        let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        // 全部线程无 panic；由于 kernel.db 未设 busy_timeout，至少首条必成功，
        // 成功数必须与 kernel memories、outbox、truth memories 严格相等。
        let ok_count = results.iter().filter(|r| r["ok"] == true).count() as i64;
        assert!(ok_count >= 1, "并发写入应至少成功 1 条: {results:?}");
        let (km, ob, tm) = fx.counts();
        assert_eq!(km, ok_count, "镜像行数须等于成功数");
        assert_eq!(ob, ok_count, "outbox 事件数须等于成功数");
        assert_eq!(tm, ok_count, "真相源行数须等于成功数");
    }

    #[test]
    fn model_unavailable_writes_nothing_and_zero_outbox() {
        let fx = FixtureGuard::new("no_model", true);
        let res = crate::agent::process_document_core(
            "合成测试文档：记录一条用于测试嵌入失败的事实。",
            "synthetic.md",
            "default",
            |_texts| Err("mock model unavailable".into()),
        );
        assert!(res["error"].as_str().unwrap_or("").contains("mock model unavailable"));
        assert_eq!(fx.counts(), (0, 0, 0));
    }

    #[test]
    fn transaction_failure_leaves_no_partial_commit_or_truth_row() {
        let fx = FixtureGuard::new("tx_fail", true);
        // 删除 outbox 表以模拟事务第二步失败 → memories INSERT 必须整体回滚，且不写 memory.db
        let k = Connection::open(&kernel_db()).unwrap();
        k.execute_batch("DROP TABLE outbox;").unwrap();
        drop(k);

        let r = remember_event_persist(
            &[1.0, 0.0, 0.0],
            "should rollback completely",
            "Rollback",
            "fact",
            0.5,
            1.0,
            "",
            "",
            "default",
            "alice",
        );
        assert_eq!(r["ok"], false);
        assert!(r["error"].as_str().unwrap_or("").contains("outbox"));

        let k2 = Connection::open(&kernel_db()).unwrap();
        let km: i64 = k2
            .query_row("SELECT COUNT(*) FROM memories", [], |r| r.get(0))
            .unwrap();
        let tm: i64 = Connection::open(fx.dir.join("memory.db"))
            .unwrap()
            .query_row("SELECT COUNT(*) FROM memories", [], |r| r.get(0))
            .unwrap();
        assert_eq!(km, 0, "事务回滚后 kernel.db 不得残留半截镜像");
        assert_eq!(tm, 0, "事务失败不得写入 memory.db");
    }

    #[test]
    fn truth_db_unavailable_keeps_kernel_commit_and_returns_warning() {
        let fx = FixtureGuard::new("truth_fail", false);
        // 创建缺少 memories 表的 memory.db 以模拟真相源不可写
        let _ = Connection::open(fx.dir.join("memory.db")).unwrap();

        let r = remember_event_persist(
            &[0.5, 0.5, 0.0],
            "truth unavailable test",
            "TruthWarn",
            "fact",
            0.5,
            1.0,
            "",
            "",
            "default",
            "alice",
        );
        assert_eq!(r["ok"], true, "kernel 提交成功后应仍返回 ok=true: {r}");
        assert!(
            r["warning"].as_str().unwrap_or("").contains("真相源写入失败"),
            "应携带 warning 字段: {r}"
        );
        let k = Connection::open(&kernel_db()).unwrap();
        let km: i64 = k
            .query_row("SELECT COUNT(*) FROM memories", [], |r| r.get(0))
            .unwrap();
        let ob: i64 = k
            .query_row("SELECT COUNT(*) FROM outbox", [], |r| r.get(0))
            .unwrap();
        assert_eq!((km, ob), (1, 1), "kernel.db 镜像与 outbox 须完整保留");
    }

    #[test]
    fn t22_source_kind_validation_and_trust_rank() {
        assert_eq!(validate_source_kind("").unwrap(), "");
        assert_eq!(validate_source_kind(" agent_experience ").unwrap(), "agent_experience");
        assert_eq!(validate_source_kind("tool_trace").unwrap(), "tool_trace");
        assert!(validate_source_kind("unknown_src").is_err());
        assert!(source_kind_trust_rank("human_explicit") > source_kind_trust_rank("agent_experience"));
        assert!(source_kind_trust_rank("agent_experience") > source_kind_trust_rank("llm_inferred"));
        assert!((source_kind_trust_multiplier("") - 1.000).abs() < 1e-12);
        assert!((source_kind_trust_multiplier("agent_experience") - 1.000).abs() < 1e-12);
        assert!((source_kind_trust_multiplier("tool_trace") - 1.000).abs() < 1e-12);
        assert!((source_kind_trust_multiplier("human_explicit") - 1.012).abs() < 1e-12);
        assert!((source_kind_trust_multiplier("llm_inferred") - 0.985).abs() < 1e-12);
        assert!(source_kind_trust_multiplier("human_explicit") > source_kind_trust_multiplier("agent_experience"));
        assert!(source_kind_trust_multiplier("agent_experience") > source_kind_trust_multiplier("llm_inferred"));
    }

    #[test]
    fn exclude_dup_id_allows_superseding_similar_memory() {
        let _fx = FixtureGuard::new("exclude_dup", true);
        let first = remember_event_persist(
            &[1.0, 0.0, 0.0],
            "initial rate limiter uses local bucket",
            "Rate Limiter",
            "decision",
            0.7,
            1.0,
            "",
            "",
            "default",
            "alice",
        );
        assert_eq!(first["ok"], true);
        let old_id = first["id"].as_str().unwrap().to_string();

        let blocked = remember_event_persist(
            &[0.99, 0.14, 0.0],
            "updated rate limiter uses redis",
            "Rate Limiter",
            "decision",
            0.9,
            1.0,
            "",
            "",
            "default",
            "alice",
        );
        assert_eq!(blocked["ok"], false);
        assert_eq!(blocked["reason"], "duplicate");

        let allowed = remember_event_persist_superseding(
            &[0.99, 0.14, 0.0],
            "updated rate limiter uses redis",
            "Rate Limiter",
            "decision",
            0.9,
            1.0,
            "",
            "",
            "default",
            "alice",
            Some(&old_id),
        );
        assert_eq!(allowed["ok"], true, "superseding write should succeed: {allowed}");
        assert_eq!(allowed["supersedes"], old_id);
        assert_eq!(allowed["superseded_applied"], true);
    }

    #[test]
    fn supersedes_chain_three_nodes_preserves_t1_direction_and_outbox() {
        let _fx = FixtureGuard::new("supersede_3chain", true);
        let r1 = remember_event_persist(&[1.0, 0.0, 0.0], "v1", "Chain", "decision", 0.7, 1.0, "", "", "default", "alice");
        let m1 = r1["id"].as_str().unwrap().to_string();

        let r2 = remember_event_persist_superseding(&[0.99, 0.14, 0.0], "v2", "Chain", "decision", 0.8, 1.0, "", "", "default", "alice", Some(&m1));
        assert_eq!(r2["superseded_applied"], true);
        let m2 = r2["id"].as_str().unwrap().to_string();

        let r3 = remember_event_persist_superseding(&[0.98, 0.2, 0.0], "v3", "Chain", "decision", 0.9, 1.0, "", "", "default", "alice", Some(&m2));
        assert_eq!(r3["superseded_applied"], true);
        let m3 = r3["id"].as_str().unwrap().to_string();

        let mc = mem_db_raw().unwrap();
        let row = |id: &str| -> (String, i64, String) {
            mc.query_row(
                "SELECT status, is_latest, COALESCE(supersedes,'') FROM memories WHERE id=?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            ).unwrap()
        };
        assert_eq!(row(&m1), ("superseded".into(), 0, m2.clone()));
        assert_eq!(row(&m2), ("superseded".into(), 0, m3.clone()));
        assert_eq!(row(&m3), ("active".into(), 1, String::new()));

        let latest = crate::related::load_latest_map(&mc);
        assert_eq!(latest.get(&m1).map(String::as_str), Some(m3.as_str()));
        assert_eq!(latest.get(&m2).map(String::as_str), Some(m3.as_str()));

        let kc = Connection::open(&kernel_db()).unwrap();
        let (st1, rev1): (String, i64) = kc.query_row("SELECT status, rev FROM memories WHERE id=?1", [&m1], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((st1.as_str(), rev1), ("superseded", 2));
        let ob_cnt: i64 = kc.query_row("SELECT COUNT(*) FROM outbox", [], |r| r.get(0)).unwrap();
        assert_eq!(ob_cnt, 5, "3 inserts + 2 supersede outbox events");
    }
}
