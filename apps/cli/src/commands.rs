//! st-cli 补齐命令：audit 审计日志 / wiki topics 主题投影 / skill sync 技能区块
//! 同步到 AGENTS.md。自 cli.rs 搬移，零行为变化。

use serde_json::{json, Value};

use crate::Args;
use crate::client::{get, post};
use crate::i18n::{is_zh, t};
use crate::pretty;

// ═══ ：CLI 补齐（audit/wiki topics/skill sync/eval）+ 四宿主 setup ═══

pub(crate) fn audit_cmd(a: &Args) {
    let limit = a.opt("limit").unwrap_or("30").to_string();
    let v = get("/api/audit_log", &[("limit", limit)]);
    let arr = v.as_array().cloned().unwrap_or_default();
    if arr.is_empty() { println!("{}", t("(audit log is empty)", "（审计日志为空）")); return; }
    for r in &arr {
        println!("{}  {}  {}  {}",
            r["ts"].as_str().unwrap_or(""), r["user"].as_str().unwrap_or(""),
            r["action"].as_str().unwrap_or(""), r["target_id"].as_str().unwrap_or(""));
    }
    if is_zh() {
        println!("共 {} 条", arr.len());
    } else {
        println!("Total: {} entries", arr.len());
    }
}

pub(crate) fn wiki_topics_cmd(a: &Args) {
    if a.flag("rebuild") {
        let v = post("/api/v2/wiki/topics", json!({"rebuild": true}));
        println!("{}", pretty(&v));
        return;
    }
    let v = get("/api/v2/wiki/topics", &[]);
    let topics = v["topics"].as_array().cloned().unwrap_or_default();
    for topic in topics.iter().take(50) {
        let n = topic["members"].as_array().map(|m| m.len()).unwrap_or(0);
        if is_zh() {
            println!("{}  {}（{} 实体）", topic["id"].as_str().unwrap_or(""), topic["label"].as_str().unwrap_or(""), n);
        } else {
            println!("{}  {} ({} entities)", topic["id"].as_str().unwrap_or(""), topic["label"].as_str().unwrap_or(""), n);
        }
    }
    let count = v["count"].as_u64().unwrap_or(topics.len() as u64);
    if is_zh() {
        println!("共 {} 主题（--rebuild 重建投影）", count);
    } else {
        println!("Total: {} topics (--rebuild to rebuild projection)", count);
    }
}

/// 技能区块标记（旧工具同源同标记，幂等互认）
const SKILLS_SYNC_BEGIN: &str = "<!-- SHUTONG:SKILLS:START -->";
const SKILLS_SYNC_END: &str = "<!-- SHUTONG:SKILLS:END -->";

/// 缺省宿主路径不再烘焙机器布局——旧硬编码
/// `{home}/Workspace/AGENTS.md` 只在本机目录名恰好叫 Workspace 时命中，他机/
/// 他布局必落空（skill sync 静默零写入）。改与内核 rules_sync_hosts 同口径推导：
/// ST_HOME 优先 → cwd 候选（data/ 与 ../data/，仓根与 desktop/ 两种跑法）→
/// data 根上一级即仓根，宿主=仓根上一级的 AGENTS.md（工作区级，等价旧目标文件的
/// 语义位置）；openclaw 宿主为约定路径保留。显式 --agents 原样尊重不经此函数。
fn default_skill_sync_hosts(home: &str) -> Vec<std::path::PathBuf> {
    let data_root = match std::env::var("ST_HOME") {
        Ok(h) => h,
        Err(_) => ["data", "../data"].iter()
            .map(|c| c.to_string())
            .find(|c| std::path::Path::new(c).exists())
            .unwrap_or_else(|| "data".into()),
    };
    let repo_root = std::path::Path::new(&data_root).join("..")
        .canonicalize().map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| data_root.clone());
    vec![
        std::path::PathBuf::from(format!("{repo_root}/../AGENTS.md")),
        std::path::PathBuf::from(format!("{home}/.openclaw/workspace/AGENTS.md")),
    ]
}

/// Check whether a skill JSON entry is enabled (kernel emits integer 0/1; accept bool too).
pub(crate) fn skill_is_enabled(s: &Value) -> bool {
    if let Some(b) = s["enabled"].as_bool() {
        return b;
    }
    if let Some(n) = s["enabled"].as_i64() {
        return n != 0;
    }
    true
}

pub(crate) fn skill_sync_cmd(a: &Args) {
    let skills = get("/api/skill_list", &[]);
    let enabled: Vec<&Value> = skills.as_array().map(|arr|
        arr.iter().filter(|s| skill_is_enabled(s)).collect()).unwrap_or_default();
    let body = enabled.iter().map(|s|
        format!("{} {}\n{}\n", t("### Team Skill:", "### 团队技能："), s["name"].as_str().unwrap_or(""), s["body"].as_str().unwrap_or("")))
        .collect::<Vec<_>>().join("\n");
    let section = format!(
        "\n{SKILLS_SYNC_BEGIN}\n\n{}\n\n{body}\n{SKILLS_SYNC_END}\n",
        t("## Shutong Team Skills (auto-synced, do not edit manually)", "## 书童团队技能（自动同步，勿手改本区块）")
    );
    let home = std::env::var("HOME").unwrap_or_default();
    let hosts: Vec<std::path::PathBuf> = match a.opt("agents") {
        Some(p) => vec![std::path::PathBuf::from(p)],
        None => default_skill_sync_hosts(&home),
    };
    let mut written = 0;
    for h in hosts {
        let dir_ok = h.parent().map(|d| d.exists()).unwrap_or(false);
        if !dir_ok { continue; }
        let old = std::fs::read_to_string(&h).unwrap_or_default();
        let new = if old.contains(SKILLS_SYNC_BEGIN) {
            let (pre, rest) = old.split_once(SKILLS_SYNC_BEGIN).unwrap();
            let post = rest.split_once(SKILLS_SYNC_END).map(|(_, t)| t.trim_start_matches('\n')).unwrap_or("");
            format!("{}\n{}{}\n{}", pre.trim_end(), SKILLS_SYNC_BEGIN,
                section.split_once(SKILLS_SYNC_BEGIN).unwrap().1.trim_end_matches('\n'), post)
        } else {
            format!("{}\n{}", old.trim_end(), section.trim_end())
        };
        match std::fs::write(&h, new) {
            Ok(()) => {
                if is_zh() {
                    println!("✅ {} 个技能 → {}", enabled.len(), h.display());
                } else {
                    println!("✅ {} skills -> {}", enabled.len(), h.display());
                }
                written += 1;
            }
            // 单宿主失败原因不再被 is_ok 吞——多宿主一败一成时
            // 须能看到失败侧原因（权限/磁盘/路径等），否则只剩「未写入任何宿主」误诊
            Err(e) => {
                if is_zh() {
                    println!("❌ 写入失败 {}：{e}", h.display());
                } else {
                    println!("❌ Failed to write {}: {e}", h.display());
                }
            }
        }
    }
    if written == 0 {
        println!("{}", t(
            "⚠️ No host files written (directory missing? Use --agents to specify path)",
            "⚠️ 未写入任何宿主（目录不存在？--agents 指定路径）",
        ));
    }
}

#[cfg(test)]
mod t63_skill_enabled_tests {
    use super::*;

    #[test]
    fn skill_is_enabled_handles_int_and_bool() {
        assert!(!skill_is_enabled(&serde_json::json!({"enabled": 0})));
        assert!(skill_is_enabled(&serde_json::json!({"enabled": 1})));
        assert!(!skill_is_enabled(&serde_json::json!({"enabled": false})));
        assert!(skill_is_enabled(&serde_json::json!({"enabled": true})));
        assert!(skill_is_enabled(&serde_json::json!({})));
    }
}

#[cfg(test)]
mod t13_l29_host_path_tests {
    use super::*;

    /// 缺省宿主路径 env/cwd 推导——ST_HOME 优先，无则
    /// cwd 候选（data/ 与 ../data/），宿主=仓根上一级 AGENTS.md；不再烘焙
    /// {home}/Workspace 机器布局（他机目录名不同即静默零写入）。
    /// 两分支合入单测试，并经 crate 级 `test_env::EnvGuard` 互斥且在 Drop 时恢复
    /// `ST_HOME`（含 panic 展开），避免与其他读写 env 的单测并行互撕。
    #[test]
    fn host_paths_derive_from_env_then_cwd() {
        let _guard = crate::test_env::EnvGuard::lock(&["ST_HOME"]);
        // ① ST_HOME 优先（沙箱/App 形态）：宿主从 ST_HOME 上一级推导
        let tmp = std::env::temp_dir().join(format!("st_l29_test_{}", std::process::id()));
        std::fs::create_dir_all(tmp.join("data")).unwrap();
        // macOS temp 走 /var→/private/var symlink，canonicalize 后对齐前缀再比
        let tmp_canon = tmp.canonicalize().unwrap_or_else(|_| tmp.clone());
        std::env::set_var("ST_HOME", tmp.join("data"));
        let hosts = default_skill_sync_hosts("/home/nobody");
        let h0 = hosts[0].to_string_lossy().into_owned();
        assert!(h0.starts_with(tmp_canon.to_str().unwrap()),
            "ST_HOME 在场时宿主应从其上一级推导: {h0}");
        assert!(h0.ends_with("/../AGENTS.md"), "宿主=仓根上一级 AGENTS.md: {h0}");
        // openclaw 约定宿主保留（约定路径非机器烘焙）
        assert_eq!(hosts[1].to_string_lossy(), "/home/nobody/.openclaw/workspace/AGENTS.md");
        std::env::remove_var("ST_HOME");
        // ② 无 ST_HOME：由 shutong_home 统一仓根解析推导——
        // 旧实现此处恒 {home}/Workspace/AGENTS.md 字面量
        let hosts2 = default_skill_sync_hosts("/home/nobody");
        let h02 = hosts2[0].to_string_lossy().into_owned();
        assert!(h02.ends_with("/../AGENTS.md"),
            "cwd 推导同样落仓根上一级 AGENTS.md（非烘焙字面量）: {h02}");
        // 推导路径的规范形态应解析到真实文件（本仓工作区 AGENTS.md）或至少
        // 保持「仓根上一级」结构——两种都成立即通过
        let resolved = std::path::Path::new(&h02).canonicalize();
        if let Ok(r) = resolved {
            assert!(r.to_string_lossy().ends_with("AGENTS.md"));
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
