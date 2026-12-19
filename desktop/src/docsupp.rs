//! ═══ 卷宗增补登记（doc supplements，T1 纯核心层）═══
//! 设计来源：知识库卷宗（corpus 语料文档，chunks 表按 file 标识）需要「增补登记」
//! 能力——一篇新文档可登记为某既有卷宗的增补篇（child→parent 单父模型），原卷一
//! 字不动（策展定稿完整性红线：登记只写 doc_supplements 关系表，不触碰 chunks 原文）。
//!
//! 本模块刻意保持零 crate 内依赖（只用 rusqlite/serde_json/chrono，不 `use crate:*`），
//! 便于后续 CLI 票直接复用。Connection 参数化：无 HTTP/MCP/环境变量依赖，纯核心层。

use rusqlite::Connection;

/// 幂等建表：CREATE TABLE IF NOT EXISTS doc_supplements(
/// child_file TEXT PRIMARY KEY, parent_file TEXT NOT NULL,
/// created_at TEXT NOT NULL, created_by TEXT NOT NULL DEFAULT '',
/// note TEXT NOT NULL DEFAULT '')
pub(crate) fn ensure_table(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS doc_supplements(
           child_file TEXT PRIMARY KEY, parent_file TEXT NOT NULL,
           created_at TEXT NOT NULL, created_by TEXT NOT NULL DEFAULT '',
           note TEXT NOT NULL DEFAULT '');")
        .map_err(|e| e.to_string())
}

/// 登记增补关系。校验（任一不过即 Err，中文错误信息）：
/// 1) child≠parent；2) child 与 parent 均在 chunks 表存在（SELECT COUNT(*) FROM chunks WHERE file=?）
/// 3/4) lib 判型（G-16，已确认 ）：child 与 parent 双方均须 type=lib 知识库卷——
/// 普通语料（design/manual 等）乃至会话语料一律拒（文案指路 add_document kb:true 定稿后再登记）
/// 5) 两者 space_id 一致（chunks.space_id，取任一行；无行按不存在处理）
/// 6) 无环：沿 parent 的祖先链（parent 的 parent 的 parent…）向上走，不得遇到 child；链长超 32 视为环
/// 7) child 已登记且 parent 相同 → 幂等成功，返回 json {"ok":true,"already":true}（注意：
/// 判型闸在幂等判定之前——历史非 lib 关系重复登记同样拒，出路=unregister）；
/// child 已登记且 parent 不同 → Err("已登记为 <旧parent> 的增补，请先解除")
/// 成功返回 {"ok":true,"already":false}。created_at 用 chrono:Utc:now.to_rfc3339
/// unregister 不判型（解除历史关系不拦）。
pub(crate) fn register(conn: &Connection, child: &str, parent: &str, by: &str, note: &str)
    -> Result<serde_json::Value, String> {
    // 事务化（参考 adjudicate.rs evt_apply 模式）：校验+写入原子完成，防半成品
    conn.execute_batch("BEGIN IMMEDIATE").map_err(|e| format!("事务开启失败: {e}"))?;
    match register_inner(conn, child, parent, by, note) {
        Ok(v) => {
            conn.execute_batch("COMMIT").map_err(|e| format!("事务提交失败: {e}"))?;
            Ok(v)
        }
        Err(e) => { let _ = conn.execute_batch("ROLLBACK"); Err(e) }
    }
}

/// G-16：lib 判型——该 file 是否知识库卷（type=lib）。
/// 判型口径与 KB 写通道 write_document_core 的 C2-F3 覆写守卫（api_native.rs：
/// `COUNT(*) FROM chunks WHERE file=? AND COALESCE(type,'')!='lib'`）及 sources
/// 清单 W3 聚合（api_kg.rs「全行皆 lib 才算」）同源，勿在他处另造第二套口径：
/// 全行皆 lib 才算 lib 卷（混合卷/NULL type 视为非 lib）。查询失败（旧库无 type
/// 列）与 F3 守卫 unwrap_or(0) 同款降级：视为 lib 放行（列缺失的库早于 lib 分型
/// 时代，维持既有行为；本模块零 crate 内依赖，故就地落同 SQL 而非跨模块调用）。
fn is_lib_volume(conn: &Connection, file: &str) -> bool {
    conn.query_row(
        "SELECT COUNT(*) FROM chunks WHERE file=?1 AND COALESCE(type,'')!='lib'",
        [file], |r| r.get::<_, i64>(0))
        .map(|non_lib| non_lib == 0)
        .unwrap_or(true) // 列缺失降级=F3 守卫 unwrap_or(0)（0 非 lib 行 → 算 lib）
}

/// register 的事务内主体：七条校验按规范顺序，全部通过才 INSERT
fn register_inner(conn: &Connection, child: &str, parent: &str, by: &str, note: &str)
    -> Result<serde_json::Value, String> {
    // 1) child≠parent
    if child == parent {
        return Err("增补篇（child）与原卷（parent）不能是同一文件".into());
    }
    // 2) 双方均在 chunks 存在
    let cnt = |f: &str| conn.query_row("SELECT COUNT(*) FROM chunks WHERE file=?", [f],
        |r| r.get::<_, i64>(0)).map_err(|e| e.to_string());
    if cnt(child)? == 0 { return Err(format!("增补篇 {child} 在语料库不存在，请先摄取入库")); }
    if cnt(parent)? == 0 { return Err(format!("原卷 {parent} 在语料库不存在，请先摄取入库")); }
    // 3/4) lib 判型（G-16，已确认）：child 与 parent 双方均须 type=lib 知识库卷。
    // 判型闸先于幂等（见 7) 注——历史非 lib 关系重复登记同样拒，出路=unregister）
    if !is_lib_volume(conn, child) {
        return Err(format!(
            "增补篇 {child} 不是知识库卷：仅知识库卷（type=lib）支持增补登记，\
             普通语料请先以 kb 卷形态定稿（add_document kb:true）再登记"));
    }
    if !is_lib_volume(conn, parent) {
        return Err(format!(
            "原卷 {parent} 不是知识库卷：仅知识库卷（type=lib）支持增补登记，\
             普通语料请先以 kb 卷形态定稿（add_document kb:true）再登记"));
    }
    // 5) space_id 一致（取任一行）
    let sp = |f: &str| conn.query_row("SELECT space_id FROM chunks WHERE file=? LIMIT 1", [f],
        |r| r.get::<_, String>(0)).map_err(|e| e.to_string());
    let (cs, ps) = (sp(child)?, sp(parent)?);
    if cs != ps {
        return Err(format!("空间不一致：{child} 属 {cs}，{parent} 属 {ps}，跨空间禁止登记增补"));
    }
    // 6) 无环：沿 parent 祖先链向上走，不得遇到 child；链长超 32 视为环
    // （单父模型 + child_file 主键下正常数据是森林，回头/超长即环）
    let mut cur = parent.to_string();
    let mut steps = 0usize;
    loop {
        let next = match conn.query_row(
            "SELECT parent_file FROM doc_supplements WHERE child_file=?", [&cur],
            |r| r.get::<_, String>(0)) {
            Ok(p) => Some(p),
            Err(rusqlite::Error::QueryReturnedNoRows) => None, // 到根，链闭合无环
            Err(e) => return Err(e.to_string()),
        };
        let Some(p) = next else { break };
        steps += 1;
        if p == child {
            return Err(format!("登记将构成环：{child} 已在 {parent} 的祖先链上"));
        }
        if steps > 32 {
            return Err(format!("祖先链超过 32 层仍未到根，视为存在环（止步于 {cur}）"));
        }
        cur = p;
    }
    // 7) 幂等 / 换父须先解除（判型闸已在其前通过）
    let existing = match conn.query_row(
        "SELECT parent_file FROM doc_supplements WHERE child_file=?", [child],
        |r| r.get::<_, String>(0)) {
        Ok(old) => Some(old),
        Err(rusqlite::Error::QueryReturnedNoRows) => None,
        Err(e) => return Err(e.to_string()),
    };
    if let Some(old) = existing {
        if old == parent {
            return Ok(serde_json::json!({"ok": true, "already": true}));
        }
        return Err(format!("已登记为 {old} 的增补，请先解除"));
    }
    conn.execute(
        "INSERT INTO doc_supplements(child_file, parent_file, created_at, created_by, note)
         VALUES(?,?,?,?,?)",
        rusqlite::params![child, parent, chrono::Utc::now().to_rfc3339(), by, note])
        .map_err(|e| e.to_string())?;
    Ok(serde_json::json!({"ok": true, "already": false}))
}

/// 解除登记，返回删除行数
pub(crate) fn unregister(conn: &Connection, child: &str) -> Result<usize, String> {
    // 事务化：与 register 同款 BEGIN IMMEDIATE/COMMIT/ROLLBACK 骨架
    conn.execute_batch("BEGIN IMMEDIATE").map_err(|e| format!("事务开启失败: {e}"))?;
    match conn.execute("DELETE FROM doc_supplements WHERE child_file=?", [child])
        .map_err(|e| e.to_string()) {
        Ok(n) => {
            conn.execute_batch("COMMIT").map_err(|e| format!("事务提交失败: {e}"))?;
            Ok(n)
        }
        Err(e) => { let _ = conn.execute_batch("ROLLBACK"); Err(e) }
    }
}

/// child 的父卷 (parent_file, created_at)；无则 None
pub(crate) fn parent_of(conn: &Connection, child: &str) -> Option<(String, String)> {
    conn.query_row(
        "SELECT parent_file, created_at FROM doc_supplements WHERE child_file=?",
        [child], |r| Ok((r.get(0)?, r.get(1)?))).ok()
}

/// parent 的增补篇列表 [(child_file, created_at, note)]，按 created_at 升序
// M1告警清理：仅 t153_docsupp_tests（cfg(test)）引用——同门控
#[cfg(test)]
pub(crate) fn children_of(conn: &Connection, parent: &str) -> Vec<(String, String, String)> {
    let mut out = Vec::new();
    let Ok(mut stmt) = conn.prepare(
        "SELECT child_file, created_at, note FROM doc_supplements
         WHERE parent_file=? ORDER BY created_at ASC") else { return out };
    let Ok(rows) = stmt.query_map([parent], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
    }) else { return out };
    for row in rows.flatten() { out.push(row); }
    out
}

/// 检索结果富化（原地改 hits 数组）：仅处理 kind=="chunk" 且有 "file" 字段的项。
/// file 是某 child → 加 "supplement_of": {"file": parent, "date": <parent 文件名日期前缀>, "registered": created_at}
/// file 是某 parent → 加 "has_supplements": [{"file": child, "date": <child 文件名日期前缀>, "registered": at}, …]
/// 日期前缀取文件名前 10 位（YYYY-MM-DD），不合法（不以数字开头/长度不足）则空串。
/// 查询一次全表构建映射（doc_supplements 行数量级极小，全表扫可接受）。
pub(crate) fn enrich_hits(conn: &Connection, hits: &mut Vec<serde_json::Value>) {
    // 一次全表扫构建双向映射（doc_supplements 行数量级极小）：
    // child→(parent, created_at)、parent→[(child, created_at)…]（created_at 升序）
    let mut child_map: std::collections::HashMap<String, (String, String)> = Default::default();
    let mut parent_map: std::collections::HashMap<String, Vec<(String, String)>> = Default::default();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT child_file, parent_file, created_at FROM doc_supplements ORDER BY created_at ASC") {
        if let Ok(rows) = stmt.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
        }) {
            for (child, parent, at) in rows.flatten() {
                child_map.insert(child.clone(), (parent.clone(), at.clone()));
                parent_map.entry(parent).or_default().push((child, at));
            }
        }
    }
    for hit in hits.iter_mut() {
        if hit.get("kind").and_then(|k| k.as_str()) != Some("chunk") { continue; }
        // 先取所有权再改 hit：避免 file 借用与 hit[..] = 赋值的可变借用冲突
        let Some(file) = hit.get("file").and_then(|f| f.as_str()).map(|s| s.to_string()) else { continue; };
        if let Some((parent, at)) = child_map.get(&file) {
            hit["supplement_of"] = serde_json::json!({
                "file": parent, "date": date_prefix(parent), "registered": at });
        }
        if let Some(children) = parent_map.get(&file) {
            hit["has_supplements"] = serde_json::Value::Array(children.iter().map(|(c, at)| {
                serde_json::json!({"file": c, "date": date_prefix(c), "registered": at})
            }).collect());
        }
    }
}

/// 文件名日期前缀：前 10 位且以数字开头（YYYY-MM-DD 口径），否则空串
fn date_prefix(file: &str) -> String {
    let cs: Vec<char> = file.chars().take(11).collect();
    if cs.len() < 10 || !cs[0].is_ascii_digit() { return String::new(); }
    cs[..10].iter().collect()
}

// ═══ T153 测试（TDD：先红后绿；纯内存夹具，无环境变量）═══
#[cfg(test)]
mod t153_docsupp_tests {
    use super::*;

    fn fx() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch("CREATE TABLE chunks(file TEXT, space_id TEXT NOT NULL DEFAULT 'default', date TEXT);
            CREATE TABLE doc_supplements(child_file TEXT PRIMARY KEY, parent_file TEXT NOT NULL,
            created_at TEXT NOT NULL, created_by TEXT NOT NULL DEFAULT '', note TEXT NOT NULL DEFAULT '');").unwrap();
        c
    }
    fn add_chunk(c: &Connection, file: &str, space: &str) {
        c.execute("INSERT INTO chunks(file, space_id) VALUES(?,?)",
            rusqlite::params![file, space]).unwrap();
    }

    /// 1. ensure_table 幂等（连调两次 Ok）
    #[test]
    fn t153_ensure_table_idempotent() {
        let c = Connection::open_in_memory().unwrap();
        ensure_table(&c).unwrap();
        ensure_table(&c).unwrap();
    }

    /// 2. register 基本成功 + parent_of/children_of 正确
    #[test]
    fn t153_register_basic_success() {
        let c = fx();
        add_chunk(&c, "2026-01-10-parent.md", "default");
        add_chunk(&c, "2026-02-15-child.md", "default");
        let r = register(&c, "2026-02-15-child.md", "2026-01-10-parent.md", "tester", "补充结论").unwrap();
        assert_eq!(r, serde_json::json!({"ok": true, "already": false}));
        let (p, at) = parent_of(&c, "2026-02-15-child.md").unwrap();
        assert_eq!(p, "2026-01-10-parent.md");
        assert!(!at.is_empty(), "created_at 应为 rfc3339 非空");
        let kids = children_of(&c, "2026-01-10-parent.md");
        assert_eq!(kids.len(), 1);
        assert_eq!(kids[0].0, "2026-02-15-child.md");
        assert_eq!(kids[0].1, at);
        assert_eq!(kids[0].2, "补充结论");
    }

    /// 3. child 不在 chunks → Err 含"不存在"
    #[test]
    fn t153_register_child_missing() {
        let c = fx();
        add_chunk(&c, "2026-01-10-parent.md", "default");
        let e = register(&c, "2026-02-15-ghost.md", "2026-01-10-parent.md", "t", "").unwrap_err();
        assert!(e.contains("不存在"), "实际错误：{e}");
    }

    /// 4. parent 不在 chunks → Err 含"不存在"
    #[test]
    fn t153_register_parent_missing() {
        let c = fx();
        add_chunk(&c, "2026-02-15-child.md", "default");
        let e = register(&c, "2026-02-15-child.md", "2026-01-10-ghost.md", "t", "").unwrap_err();
        assert!(e.contains("不存在"), "实际错误：{e}");
    }

    /// 5. child==parent → Err
    #[test]
    fn t153_register_self_rejected() {
        let c = fx();
        add_chunk(&c, "2026-01-10-same.md", "default");
        assert!(register(&c, "2026-01-10-same.md", "2026-01-10-same.md", "t", "").is_err());
    }

    /// 6. 同 child 同 parent 重复 register → already:true
    #[test]
    fn t153_register_same_parent_idempotent() {
        let c = fx();
        add_chunk(&c, "2026-01-10-parent.md", "default");
        add_chunk(&c, "2026-02-15-child.md", "default");
        register(&c, "2026-02-15-child.md", "2026-01-10-parent.md", "t", "n").unwrap();
        let r = register(&c, "2026-02-15-child.md", "2026-01-10-parent.md", "t", "n").unwrap();
        assert_eq!(r, serde_json::json!({"ok": true, "already": true}));
    }

    /// 7. 同 child 不同 parent → Err 含"请先解除"
    #[test]
    fn t153_register_other_parent_rejected() {
        let c = fx();
        add_chunk(&c, "2026-01-10-a.md", "default");
        add_chunk(&c, "2026-01-11-b.md", "default");
        add_chunk(&c, "2026-02-15-child.md", "default");
        register(&c, "2026-02-15-child.md", "2026-01-10-a.md", "t", "").unwrap();
        let e = register(&c, "2026-02-15-child.md", "2026-01-11-b.md", "t", "").unwrap_err();
        assert!(e.contains("请先解除"), "实际错误：{e}");
        assert!(e.contains("2026-01-10-a.md"), "应指明旧 parent：{e}");
    }

    /// 8. 环检测：B 登记为 A 的增补后，把 A 登记为 B 的增补 → Err 含"环"
    #[test]
    fn t153_register_cycle_rejected() {
        let c = fx();
        add_chunk(&c, "2026-01-10-a.md", "default");
        add_chunk(&c, "2026-01-11-b.md", "default");
        register(&c, "2026-01-11-b.md", "2026-01-10-a.md", "t", "").unwrap();
        let e = register(&c, "2026-01-10-a.md", "2026-01-11-b.md", "t", "").unwrap_err();
        assert!(e.contains("环"), "实际错误：{e}");
        // 环失败后 A 保持无登记（事务回滚不留半成品）
        assert!(parent_of(&c, "2026-01-10-a.md").is_none());
    }

    /// 9. space_id 不一致 → Err 含"空间"
    #[test]
    fn t153_register_space_mismatch_rejected() {
        let c = fx();
        add_chunk(&c, "2026-01-10-parent.md", "default");
        add_chunk(&c, "2026-02-15-child.md", "other-space");
        let e = register(&c, "2026-02-15-child.md", "2026-01-10-parent.md", "t", "").unwrap_err();
        assert!(e.contains("空间"), "实际错误：{e}");
    }

    /// 10. unregister 后 parent_of 为 None、children_of 为空；再 unregister 返回 0
    #[test]
    fn t153_unregister_roundtrip() {
        let c = fx();
        add_chunk(&c, "2026-01-10-parent.md", "default");
        add_chunk(&c, "2026-02-15-child.md", "default");
        register(&c, "2026-02-15-child.md", "2026-01-10-parent.md", "t", "n").unwrap();
        assert_eq!(unregister(&c, "2026-02-15-child.md").unwrap(), 1);
        assert!(parent_of(&c, "2026-02-15-child.md").is_none());
        assert!(children_of(&c, "2026-01-10-parent.md").is_empty());
        assert_eq!(unregister(&c, "2026-02-15-child.md").unwrap(), 0, "重复解除应为 0");
    }

    /// 11. enrich_hits：B(子) 得 supplement_of；A(父) 得 has_supplements；
    /// memory 项与无关系项不变；同文件多车道出现都富化
    #[test]
    fn t153_enrich_hits_marks_both_sides() {
        let c = fx();
        let (a, b) = ("2026-01-10-parent.md", "2026-02-15-child.md");
        add_chunk(&c, a, "default");
        add_chunk(&c, b, "default");
        register(&c, b, a, "tester", "").unwrap();
        let at = parent_of(&c, b).unwrap().1;
        let mut hits = vec![
            serde_json::json!({"kind": "chunk", "file": b, "text": "子卷块1"}),
            serde_json::json!({"kind": "chunk", "file": a, "text": "父卷块"}),
            serde_json::json!({"kind": "memory", "file": b, "title": "记忆不富化"}),
            serde_json::json!({"kind": "chunk", "file": "2026-03-01-unrelated.md"}),
            serde_json::json!({"kind": "chunk", "file": b, "text": "子卷块2（多车道）"}),
        ];
        enrich_hits(&c, &mut hits);
        // 子命中：supplement_of 指向父，date=父文件名前 10 位
        let sup = hits[0]["supplement_of"].as_object().expect("子命中应有 supplement_of");
        assert_eq!(sup["file"], serde_json::json!(a));
        assert_eq!(sup["date"], serde_json::json!("2026-01-10"));
        assert_eq!(sup["registered"], serde_json::json!(at));
        // 父命中：has_supplements 含子（date=子文件名前 10 位）
        let hs = hits[1]["has_supplements"].as_array().expect("父命中应有 has_supplements");
        assert_eq!(hs.len(), 1);
        assert_eq!(hs[0]["file"], serde_json::json!(b));
        assert_eq!(hs[0]["date"], serde_json::json!("2026-02-15"));
        assert_eq!(hs[0]["registered"], serde_json::json!(at));
        // memory 项与无关系项不动
        assert!(hits[2].get("supplement_of").is_none());
        assert!(hits[2].get("has_supplements").is_none());
        assert!(hits[3].get("supplement_of").is_none());
        assert!(hits[3].get("has_supplements").is_none());
        // 同文件多车道出现都富化
        assert!(hits[4]["supplement_of"].is_object(), "第二车道的子命中也须富化");
    }

    /// 12. enrich 对日期前缀不合法的文件名（如 "notes.md"）date 为空串
    /// （不合法文件名出现在哪一侧，哪一侧的 date 就空串：子侧 supplement_of.date
    /// 取父前缀、父侧 has_supplements[].date 取子前缀——两侧都用不合法名覆盖）
    #[test]
    fn t153_enrich_hits_invalid_date_prefix_empty() {
        let c = fx();
        let (a, n) = ("parent-old.md", "notes.md"); // 双侧文件名均不以日期开头
        add_chunk(&c, a, "default");
        add_chunk(&c, n, "default");
        register(&c, n, a, "t", "").unwrap();
        let mut hits = vec![
            serde_json::json!({"kind": "chunk", "file": n}),
            serde_json::json!({"kind": "chunk", "file": a}),
        ];
        enrich_hits(&c, &mut hits);
        // 子命中：supplement_of.date = 父（不合法名）前缀 → 空串；file 仍指父
        assert_eq!(hits[0]["supplement_of"]["file"], serde_json::json!(a));
        assert_eq!(hits[0]["supplement_of"]["date"], serde_json::json!(""));
        // 父命中：has_supplements[0].date = 子（不合法名）前缀 → 空串
        let hs = hits[1]["has_supplements"].as_array().unwrap();
        assert_eq!(hs[0]["file"], serde_json::json!(n));
        assert_eq!(hs[0]["date"], serde_json::json!(""), "子文件名不合法同样空串");
    }

    // ═══ G-16（ 修复）：增补登记 lib 判型 ═══
    // 已确认：child 与 parent 双方都必须是 type=lib 知识库卷。
    // 判型口径与 KB 写通道 write_document_core F3 守卫 / sources W3 聚合同源
    // （全行皆 lib 才算 lib 卷，COALESCE NULL type 视为非 lib）。
    // 带真 type 列的夹具（生产 chunks schema 同款）；无 type 列旧库走降级放行
    // （同 F3 守卫 unwrap_or(0) 语义），上方 t153_ 系列旧夹具即降级路径锚。

    /// 带 type 列夹具（生产 chunks 列序同款：file/type/space_id/date）
    fn fx_g16() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch("CREATE TABLE chunks(file TEXT, type TEXT, space_id TEXT NOT NULL DEFAULT 'default', date TEXT);
            CREATE TABLE doc_supplements(child_file TEXT PRIMARY KEY, parent_file TEXT NOT NULL,
            created_at TEXT NOT NULL, created_by TEXT NOT NULL DEFAULT '', note TEXT NOT NULL DEFAULT '');").unwrap();
        c
    }
    fn add_typed_chunk(c: &Connection, file: &str, ctype: &str, space: &str) {
        c.execute("INSERT INTO chunks(file, type, space_id) VALUES(?,?,?)",
            rusqlite::params![file, ctype, space]).unwrap();
    }

    /// G16-红1：普通语料 child（type=session）→ 拒，文案含裁决句+kb 定稿指路；
    /// 失败不留半成品（doc_supplements 零行）
    #[test]
    fn t153_g16_register_child_non_lib_rejected() {
        let c = fx_g16();
        add_typed_chunk(&c, "2026-01-10-parent.md", "lib", "default");
        add_typed_chunk(&c, "2026-02-15-session-child.md", "session", "default");
        let e = register(&c, "2026-02-15-session-child.md", "2026-01-10-parent.md", "t", "").unwrap_err();
        assert!(e.contains("仅知识库卷（type=lib）支持增补登记"), "实际错误：{e}");
        assert!(e.contains("add_document kb:true"), "文案须指路 kb 定稿：{e}");
        assert!(e.contains("2026-02-15-session-child.md"), "应点名 child：{e}");
        let n: i64 = c.query_row("SELECT COUNT(*) FROM doc_supplements", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0, "拒绝后不得留半成品关系行");
    }

    /// G16-红2：普通语料 parent（type=design）→ 拒（child 已是 lib 卷）
    #[test]
    fn t153_g16_register_parent_non_lib_rejected() {
        let c = fx_g16();
        add_typed_chunk(&c, "2026-01-10-design-parent.md", "design", "default");
        add_typed_chunk(&c, "2026-02-15-lib-child.md", "lib", "default");
        let e = register(&c, "2026-02-15-lib-child.md", "2026-01-10-design-parent.md", "t", "").unwrap_err();
        assert!(e.contains("仅知识库卷（type=lib）支持增补登记"), "实际错误：{e}");
        assert!(e.contains("add_document kb:true"), "文案须指路 kb 定稿：{e}");
        assert!(e.contains("2026-01-10-design-parent.md"), "应点名 parent：{e}");
    }

    /// G16-红3：混合卷不算 lib（全行皆 lib 才算，/F3 同口径）——parent 一行 lib
    /// 一行 session → 拒
    #[test]
    fn t153_g16_register_mixed_volume_not_lib() {
        let c = fx_g16();
        add_typed_chunk(&c, "2026-01-10-mixed.md", "lib", "default");
        add_typed_chunk(&c, "2026-01-10-mixed.md", "session", "default");
        add_typed_chunk(&c, "2026-02-15-lib-child.md", "lib", "default");
        let e = register(&c, "2026-02-15-lib-child.md", "2026-01-10-mixed.md", "t", "").unwrap_err();
        assert!(e.contains("仅知识库卷（type=lib）支持增补登记"), "混合卷须按非 lib 拒：{e}");
    }

    /// G16-对照锚：真 type 列在，lib↔lib 照常 ok（新判型不误伤合法登记）
    #[test]
    fn t153_g16_register_lib_to_lib_ok() {
        let c = fx_g16();
        add_typed_chunk(&c, "2026-01-10-parent.md", "lib", "default");
        add_typed_chunk(&c, "2026-02-15-child.md", "lib", "default");
        let r = register(&c, "2026-02-15-child.md", "2026-01-10-parent.md", "t", "n").unwrap();
        assert_eq!(r, serde_json::json!({"ok": true, "already": false}));
        assert_eq!(parent_of(&c, "2026-02-15-child.md").unwrap().0, "2026-01-10-parent.md");
    }

    /// G16-语义锁：判型闸先于幂等——历史（判型前时代）登记的 session child 重复
    /// register 同一 parent 不得 already:true 放行，仍拒（状态已不合法，出路=unregister）
    #[test]
    fn t153_g16_register_gate_precedes_idempotent() {
        let c = fx_g16();
        add_typed_chunk(&c, "2026-01-10-parent.md", "lib", "default");
        add_typed_chunk(&c, "2026-02-15-session-child.md", "session", "default");
        // 直插一行「判型闸上线前」的历史关系
        c.execute("INSERT INTO doc_supplements(child_file, parent_file, created_at, created_by)
            VALUES('2026-02-15-session-child.md','2026-01-10-parent.md','2026-01-01T00:00:00Z','legacy')", []).unwrap();
        let e = register(&c, "2026-02-15-session-child.md", "2026-01-10-parent.md", "t", "").unwrap_err();
        assert!(e.contains("仅知识库卷（type=lib）支持增补登记"), "历史非 lib 关系重登记须拒而非幂等放行：{e}");
    }

    /// G16-锚：unregister 不判型——历史非 lib 关系可解除（解除历史关系不拦）
    #[test]
    fn t153_g16_unregister_skips_type_check() {
        let c = fx_g16();
        add_typed_chunk(&c, "2026-01-10-parent.md", "lib", "default");
        add_typed_chunk(&c, "2026-02-15-session-child.md", "session", "default");
        c.execute("INSERT INTO doc_supplements(child_file, parent_file, created_at, created_by)
            VALUES('2026-02-15-session-child.md','2026-01-10-parent.md','2026-01-01T00:00:00Z','legacy')", []).unwrap();
        assert_eq!(unregister(&c, "2026-02-15-session-child.md").unwrap(), 1,
            "unregister 不判型：历史关系照常解除");
    }

    /// 组合覆盖：ensure_table 后 register 成功（真实建表路径，非夹具手建表）
    #[test]
    fn t153_ensure_table_then_register_ok() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch("CREATE TABLE chunks(file TEXT, space_id TEXT NOT NULL DEFAULT 'default', date TEXT);").unwrap();
        ensure_table(&c).unwrap();
        add_chunk(&c, "2026-01-01-a.md", "default");
        add_chunk(&c, "2026-01-02-b.md", "default");
        let r = register(&c, "2026-01-02-b.md", "2026-01-01-a.md", "tester", "").unwrap();
        assert_eq!(r["ok"], serde_json::json!(true));
        assert_eq!(r["already"], serde_json::json!(false));
        assert!(parent_of(&c, "2026-01-02-b.md").is_some());
    }
}
