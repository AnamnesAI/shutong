//! Transactional, reversible entity merges. Snapshots include original vectors and provenance.
use rusqlite::{Connection, types::{Value, ValueRef}, params, params_from_iter};
use serde_json::{json, Value as Json};
pub mod backup;

const TABLES: &[(&str, &str)] = &[
    ("kg_entities", "name IN (?1,?2)"), ("kg_relations", "a IN (?1,?2) OR b IN (?1,?2)"),
    ("entities", "name IN (?1,?2)"), ("cooccur", "a IN (?1,?2) OR b IN (?1,?2)")];

pub fn snapshot(c: &Connection, from: &str, to: &str) -> Result<Json, String> {
    let mut out = serde_json::Map::new();
    for (table, filter) in TABLES {
        let mut st = c.prepare(&format!("SELECT * FROM {table} WHERE {filter} ORDER BY rowid")).map_err(|e| e.to_string())?;
        let columns: Vec<String> = st.column_names().iter().map(|s| s.to_string()).collect();
        let mut rows = st.query(params![from,to]).map_err(|e| e.to_string())?;
        let mut values = vec![];
        while let Some(r) = rows.next().map_err(|e| e.to_string())? {
            let mut row = vec![];
            for i in 0..columns.len() {
                row.push(match r.get_ref(i).map_err(|e| e.to_string())? {
                    ValueRef::Null => Json::Null, ValueRef::Integer(v) => json!(v),
                    ValueRef::Real(v) => json!(v), ValueRef::Text(v) => json!(String::from_utf8_lossy(v)),
                    ValueRef::Blob(v) => json!({"blob":v}),
                });
            }
            values.push(row);
        }
        // Compare values, not insertion order: restore can change rowids.
        values.sort_by_key(|v| serde_json::to_string(v).unwrap());
        out.insert(table.to_string(), json!({"columns":columns,"rows":values}));
    }
    Ok(Json::Object(out))
}

pub fn validate(c: &Connection, from: &str, to: &str) -> Result<(), String> {
    let mut spaces = vec![];
    for name in [from, to] {
        let (space, archived): (String,i64) = c.query_row("SELECT space_id,archived FROM kg_entities WHERE name=?", [name], |r| Ok((r.get(0)?,r.get(1)?)))
            .map_err(|_| format!("实体不存在：{name}"))?;
        if archived != 0 { return Err(format!("实体已归档：{name}")); }
        spaces.push(space);
    }
    if spaces[0] != spaces[1] { return Err("禁止跨空间合并".into()); }
    for table in ["entities", "cooccur"] {
        let filter = if table == "entities" { "name IN (?1,?2)" } else { "(a IN (?1,?2) OR b IN (?1,?2))" };
        let n: i64 = c.query_row(&format!("SELECT COUNT(*) FROM {table} WHERE {filter} AND space_id<>?3"), params![from,to,spaces[0]], |r|r.get(0)).map_err(|e|e.to_string())?;
        if n>0 { return Err("关联派生数据跨空间，拒绝合并".into()); }
    }
    let n:i64 = c.query_row("SELECT COUNT(*) FROM kg_relations r JOIN kg_entities e ON e.name=r.a OR e.name=r.b WHERE (r.a IN (?1,?2) OR r.b IN (?1,?2)) AND e.space_id<>?3", params![from,to,spaces[0]], |r|r.get(0)).map_err(|e|e.to_string())?;
    if n>0 { return Err("关联关系跨空间，拒绝合并".into()); }
    Ok(())
}

pub fn merge(c: &Connection, from: &str, to: &str) -> Result<(), String> {
    // Rewrite only source-adjacent rows; retain every provenance-distinct edge.
    for (table, weight, keys) in [("kg_relations","weight","a,b,type,source"),("cooccur","n","a,b")] {
        let st = c.prepare(&format!("SELECT * FROM {table} LIMIT 0")).map_err(|e|e.to_string())?;
        let columns:Vec<String> = st.column_names().iter().map(|s|s.to_string()).collect();
        let projection = columns.iter().map(|s| if s=="a" || s=="b" { format!("CASE WHEN {s}=?1 THEN ?2 ELSE {s} END") } else {s.clone()}).collect::<Vec<_>>().join(",");
        // Materialize first so inserts never become input rows.
        c.execute_batch(&format!("CREATE TEMP TABLE merge_rows AS SELECT * FROM {table} WHERE 0;")).map_err(|e|e.to_string())?;
        c.execute(&format!("INSERT INTO merge_rows SELECT {projection} FROM {table} WHERE a=?1 OR b=?1"),params![from,to]).map_err(|e|e.to_string())?;
        c.execute(&format!("DELETE FROM {table} WHERE a=? OR b=?"),params![from,from]).map_err(|e|e.to_string())?;
        c.execute_batch(&format!("INSERT INTO {table} SELECT * FROM merge_rows WHERE a<>b ON CONFLICT({keys}) DO UPDATE SET {weight}=COALESCE({table}.{weight},0)+COALESCE(excluded.{weight},0); DROP TABLE merge_rows;")).map_err(|e|e.to_string())?;
        drop(st);
    }
    c.execute("UPDATE entities SET count=COALESCE(count,0)+COALESCE((SELECT count FROM entities WHERE name=?1),0) WHERE name=?2",params![from,to]).map_err(|e|e.to_string())?;
    c.execute("UPDATE entities SET name=?2 WHERE name=?1 AND NOT EXISTS(SELECT 1 FROM entities WHERE name=?2)",params![from,to]).map_err(|e|e.to_string())?;
    c.execute("DELETE FROM entities WHERE name=?",[from]).map_err(|e|e.to_string())?;
    c.execute("UPDATE kg_entities SET archived=1,merged_into=?2 WHERE name=?1",params![from,to]).map_err(|e|e.to_string())?;
    Ok(())
}

pub fn restore(c: &Connection, from: &str, to: &str, before: &Json) -> Result<(), String> {
    for (table, filter) in TABLES {
        c.execute(&format!("DELETE FROM {table} WHERE {filter}"),params![from,to]).map_err(|e|e.to_string())?;
        let obj=&before[*table];
        let columns=obj["columns"].as_array().ok_or("损坏的恢复快照")?;
        let names=columns.iter().map(|v|v.as_str().unwrap_or("")).collect::<Vec<_>>().join(",");
        let placeholders=vec!["?";columns.len()].join(",");
        for row in obj["rows"].as_array().ok_or("损坏的恢复记录")? {
            let vals:Vec<Value>=row.as_array().ok_or("损坏的恢复行")?.iter().map(|v| {
                if v.is_null(){Value::Null} else if let Some(n)=v.as_i64(){Value::Integer(n)}
                else if let Some(n)=v.as_f64(){Value::Real(n)} else if let Some(s)=v.as_str(){Value::Text(s.into())}
                else {Value::Blob(v["blob"].as_array().unwrap().iter().map(|n|n.as_u64().unwrap() as u8).collect())}
            }).collect();
            c.execute(&format!("INSERT INTO {table}({names}) VALUES({placeholders})"),params_from_iter(vals)).map_err(|e|e.to_string())?;
        }
    }
    Ok(())
}
