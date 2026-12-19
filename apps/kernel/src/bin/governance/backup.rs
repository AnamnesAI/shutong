use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Value};
use std::path::Path;
use sha2::{Digest, Sha256};

pub fn validate(dir:&Path) -> Result<Value,String> {
    let manifest:Value=serde_json::from_slice(&std::fs::read(dir.join("manifest.json")).map_err(|e|e.to_string())?).map_err(|e|e.to_string())?;
    if manifest["app"]!="shutong" || manifest["format"]!=1 {return Err("不支持的备份格式".into())}
    for file in ["kernel.db.snap","memory.db.snap"] {
        let path=dir.join(file);
        // manifest 缺 sha256 不得静默跳过哈希校验——完整性依据缺失
        // 即拒绝（防被篡改/损坏的快照绕过哈希门直达 integrity_check/恢复）
        let want=manifest["sha256"][file].as_str()
            .ok_or_else(||format!("{file} 在 manifest 缺 sha256，完整性无法验证"))?;
        let got=format!("{:x}",Sha256::digest(std::fs::read(&path).map_err(|e|e.to_string())?));
        if got!=want {return Err(format!("{file} SHA256 不匹配"))}
        let c=Connection::open_with_flags(path,OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(|e|e.to_string())?;
        let check:String=c.query_row("PRAGMA integrity_check",[],|r|r.get(0)).map_err(|e|e.to_string())?;
        if check!="ok" {return Err(format!("{file} 完整性检查失败"))}
        c.prepare("SELECT id,title,content FROM memories LIMIT 0").map_err(|e|e.to_string())?;
    }
    Ok(manifest)
}

/// Merge logical tables only. Never replay jobs, credentials, sync cursors or pending plans.
/// SQLite transaction protects ordinary failures; separate WAL databases still require system backups for power loss.
pub fn restore(dir:&Path, kernel:&str, memory:&str) -> Result<Value,String> {
    validate(dir)?;
    let mut c=Connection::open(kernel).map_err(|e|e.to_string())?;
    c.execute("ATTACH DATABASE ? AS target_memory",[memory]).map_err(|e|e.to_string())?;
    c.execute("ATTACH DATABASE ? AS backup_kernel",[format!("file:{}?mode=ro",dir.join("kernel.db.snap").display())]).map_err(|e|e.to_string())?;
    c.execute("ATTACH DATABASE ? AS backup_memory",[format!("file:{}?mode=ro",dir.join("memory.db.snap").display())]).map_err(|e|e.to_string())?;
    let tx=c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).map_err(|e|e.to_string())?;
    let mut counts=serde_json::Map::new();
    // 图谱表归一主库（v8 迁移），恢复清单随之补全；旧快照缺表时由列探测守卫跳过，INSERT OR IGNORE 对空/新表安全。
    for (source,target,tables) in [
        ("backup_kernel","main",vec!["spaces","memories","chunks","kg_entities","kg_relations","kg_ledger","kg_meta","kg_failed","community_summaries","entities","cooccur","ingest_ledger"]),
        ("backup_memory","target_memory",vec!["spaces","memories","links","flags","crystals","insights","artifacts","threads","thread_messages","skills"]),
    ] {
        for table in tables {
            let columns=|schema:&str| -> Result<Vec<String>,String> {
                let mut st=tx.prepare(&format!("PRAGMA {schema}.table_info({table})")).map_err(|e|e.to_string())?;
                let rows=st.query_map([],|r|r.get::<_,String>(1)).map_err(|e|e.to_string())?;
                rows.collect::<Result<Vec<_>,_>>().map_err(|e|e.to_string())
            };
            let src=columns(source)?; let dst=columns(target)?;
            if src.is_empty() || dst.is_empty(){continue}
            // Names come only from a local target schema, never execute backup-provided identifiers.
            let names=dst.iter().filter(|s|src.contains(s)).map(|s|format!("\"{}\"",s.replace('"',"\"\""))).collect::<Vec<_>>().join(",");
            let n=tx.execute(&format!("INSERT OR IGNORE INTO {target}.{table}({names}) SELECT {names} FROM {source}.{table}"),[]).map_err(|e|format!("{table} 恢复回滚：{e}"))?;
            counts.insert(format!("{target}.{table}"),json!(n));
        }
    }
    tx.commit().map_err(|e|e.to_string())?;
    Ok(json!({"ok":true,"imported_memories":counts.get("main.memories"),"counts":counts,"note":"按主键合并知识表；同 ID 保留现有记录。模型、凭证、后台任务与同步状态不恢复。"}))
}
