// ═══ 结构重构 自 kernel 单体按横幅分区搬移（保持原有行为）═══
// 模块：auth
// 去 `use crate:*;` 过渡 glob，显式导入真实引用项（依赖：根/agent/conn/
// obs/retrieval/sync/util 七处）；Json 供 auth_*_api 路由处理器——预导入的 Html/any/
// delete/get/post 本模块零使用（路由注册在 lib.rs 组合根，测试路由自建于 e1b 测试模块）
// 一并清退；仅测试段引用的项在各测试模块内就地 use，不占文件头
use crate::{Connection, Path, REMOTE_RATE, RemotePrincipal};
use crate::agent::llm_chat_json;
use crate::util::now_utc;
use crate::conn::{data_file, data_root, kernel_db, unique_tmp_name};
use crate::log::log_event;
use crate::obs::{head_chars, uuid_v4};
use crate::retrieval::intel_on;
use crate::sync::{remote_allow_space, space_sharing, spaces_ensure_sharing};
use crate::util::{mem_db, probe_lock, PROBE_AUTH_LOCK, PROBE_KC_CACHE};
use axum::Json;


// ═══ ：访问身份体系——每身份一把 key（x-shutong-key/cookie 直认），key↔user↔{role,spaces[]} ═══
/// 主 key → owner 全权（通配 * 空间）；用户 key → 其配置身份；禁用/不匹配 → None。
pub(crate) fn remote_principal_by_key(cfg: &serde_json::Value, provided: &str) -> Option<RemotePrincipal> {
    if provided.is_empty() { return None }
    // 0.6.65顶层 enabled=false（随处访问总开关关闭）→ 身份面整体切断，
    // /remote-api 与 /mcp 工具面同口径（此前仅 per-user enabled，总开关形同虚设）
    if cfg["enabled"].as_bool() == Some(false) { return None }
    let mk = secret_resolve(cfg["key"].as_str().unwrap_or_default());
    if !mk.is_empty() && key_matches(provided, &mk) {
        return Some(RemotePrincipal { user: "owner".into(), role: "owner".into(),
            spaces: vec!["*".into()], retrieval_mode: "merged".into() });
    }
    let users = cfg["users"].as_object()?;
    for (name, ent) in users {
        if ent["enabled"].as_bool() == Some(false) { continue }
        let k = secret_resolve(ent["key"].as_str().unwrap_or_default());
        if !k.is_empty() && key_matches(provided, &k) {
            return Some(remote_principal_from_entry(name, ent));
        }
    }
    None
}

pub(crate) fn remote_principal_from_entry(name: &str, ent: &serde_json::Value) -> RemotePrincipal {
    RemotePrincipal {
        user: name.to_string(),
        role: ent["role"].as_str().unwrap_or("viewer").to_string(),
        spaces: ent["spaces"].as_array().map(|xs| xs.iter()
            .filter_map(|v| v.as_str()).map(str::to_string).collect()).unwrap_or_default(),
        retrieval_mode: if ent["retrieval_mode"].as_str() == Some("personal") { "personal" } else { "merged" }.into(),
    }
}

/// header 里取 key（remote_auth 无 uri，?key= 通道不适用 API 面）。
/// cookie shutong_key 通道已删除——服务端无法从请求判定 cookie 的 SameSite
/// 属性（该属性不随请求传输），被动附带面（CSRF 语义）与「凭据须显式出示」的
/// 安全依据矛盾；UI 实测只写 localStorage 并以 x-shutong-key 头显式携带
/// （App.tsx 旧注释提及 cookie 系历史残留），外部客户端 header 通道同样可用。
pub(crate) fn remote_key_from_headers(headers: &axum::http::HeaderMap) -> String {
    if let Some(v) = headers.get("x-shutong-key").and_then(|v| v.to_str().ok()) {
        let t = v.trim(); if !t.is_empty() { return t.to_string() }
    }
    String::new()
}

// ═══ ：密钥保险箱——令牌入 macOS 钥匙串（文件只留 kc: 引用，防文件窃取离线破解）═══
// 形态：文件字段值 = "kc:<account>"（引用）或原文字面（兼容/无钥匙串环境）。
// 钥匙串经 security CLI 存取 + 进程内缓存；创建者即 ACL 授权方（st-kernel 免提示读取）。

pub(crate) static KC_CACHE: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<String, String>>,
> = std::sync::OnceLock::new();

pub(crate) fn kc_available() -> bool {
    shutong_home::keychain_mirror_allowed(
        cfg!(target_os = "macos"),
        std::env::var("ST_VAULT").ok().as_deref(),
        std::env::var("ST_AUTH_MIRROR").ok().as_deref(),
        shutong_home::classify_current_st_home_default(),
    )
}

// ═══ ST_HOME 隔离域判定 + 镜像路径派生（共享纯策略见 crate:shared:home_policy）═══
// 内核、CLI、MCP 三端统一使用 DEFAULT_EXTRA_TEMP_ROOTS + temp_dir 双通道规则。
#[cfg(test)]
pub(crate) fn st_home_isolated_lexical(st_home: Option<&str>, cwd: &Path,
    temp_root: &Path) -> bool {
    shutong_home::classify_st_home_default_lexical(st_home, cwd, temp_root)
        .is_isolated()
}

pub(crate) fn st_home_is_isolated() -> bool {
    shutong_home::classify_current_st_home_default().is_isolated()
}

fn cli_token_mirror_path_from(st_home: Option<&str>, isolated: bool,
    home: Option<&std::ffi::OsStr>) -> Option<std::path::PathBuf> {
    let class = if isolated {
        shutong_home::HomeClassification::IsolatedTemp
    } else {
        shutong_home::HomeClassification::ExplicitHome
    };
    shutong_home::cli_token_mirror_path(st_home, class, home)
}

/// CLI 令牌镜像路径（env 包装）
pub(crate) fn cli_token_mirror_path() -> Option<std::path::PathBuf> {
    cli_token_mirror_path_from(
        std::env::var("ST_HOME").ok().as_deref().filter(|s| !s.is_empty()),
        st_home_is_isolated(),
        std::env::var_os("HOME").as_deref())
}

/// 写钥匙串（-U upsert）；失败返回 Err（调用方降级明文并告警）。
/// 值不再进 argv（`ps` 可见整条命令行，等于把密钥贴在进程表上）——改经
/// `security -i` 交互模式从 stdin 喂命令行（机制已于 macOS 实机验证：stdin 写入/
/// U upsert/错误命令退出码 1 均符合预期；另以 find 回读复核写入结果双保险）。
/// 交互行按其词法解析器拆词：值/账户只收显式安全字符集（字母数字与 -_.:=+/），
/// 白名单外的字符拒绝入库（防拆词/注入第二条命令），调用方走既有降级路径——
/// 现有值源（gen_remote_key base64url、uuid、Cloudflare token、keychain 账户名）
/// 均在安全字符集内。
/// 门控：security CLI 系 macOS 钥匙串工具——Unix 保持原实现；Windows 无
/// 钥匙串，恒 Err 走既有文件降级（调用方 secret_store 落明文+告警，与 ST_VAULT=0 同路径）
#[cfg(unix)]
pub(crate) fn kc_put(account: &str, value: &str) -> Result<(), String> {
    if !kc_available() { return Err("非 macOS 无钥匙串".into()) }
    let interactive_safe = |s: &str| !s.is_empty()
        && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':' | '=' | '+' | '/'));
    if !interactive_safe(account) || !interactive_safe(value) {
        return Err("keychain 值含交互模式不安全字符（白名单外）".into());
    }
    let mut child = std::process::Command::new("security")
        .arg("-i")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn().map_err(|e| e.to_string())?;
    use std::io::Write;
    let line = format!("add-generic-password -U -s com.shutong.desktop -a \"{account}\" -w \"{value}\"\n");
    if let Err(e) = child.stdin.as_mut().unwrap().write_all(line.as_bytes()) {
        return Err(format!("keychain 写失败（stdin）: {e}"));
    }
    drop(child.stdin.take()); // 关 stdin 触发 security 交互解释器退出
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(format!("keychain 写失败: {}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    // 写后复核：find 直读比对（不经 KC_CACHE，防缓存掩盖静默半失败；多一次低频
    // 读换确定写入成功——kc_put 调用点均为低频管理操作）
    let fresh = std::process::Command::new("security")
        .args(["find-generic-password", "-s", "com.shutong.desktop", "-a", account, "-w"])
        .output().map_err(|e| e.to_string())?;
    let readback = String::from_utf8_lossy(&fresh.stdout).trim().to_string();
    if !fresh.status.success() || readback != value {
        return Err(format!("keychain 写后复核不符（status={}）", fresh.status.code().unwrap_or(-1)));
    }
    if let Some(cache) = KC_CACHE.get() {
        probe_lock(cache, PROBE_KC_CACHE)
            .insert(account.to_string(), value.to_string());
    }
    kc_put_log_machine_credential(account, value);
    Ok(())
}

/// 机器凭据类账户（shutong.* 前缀，secret_store 全部落此形态）写入成功后留痕——
/// 钥匙串写入成功时只记录掩码，便于定位凭据变化。
/// 拆独立函数便于单测（kc_put 成功路径须真钥匙串，测试域禁触——夹具纪律）；
/// 仅 shutong.* 记（其余账户如 cloudflare token 非机器凭据类，不涨日志噪音）。
fn kc_put_log_machine_credential(account: &str, value: &str) {
    if account.starts_with("shutong.") {
        log_event("info", "vault", &format!("钥匙串凭据写入 {account} = {}", mask_key(value)));
    }
}

/// kc_put 的 Windows 形态（无钥匙串，恒 Err → 调用方走文件明文降级+告警）
#[cfg(windows)]
pub(crate) fn kc_put(_account: &str, _value: &str) -> Result<(), String> {
    Err("Windows 无钥匙串（文件降级路径）".into())
}

/// 读钥匙串（缓存优先）；未命中返回 None。
/// ═══ 第四次死锁根治 ═══：原实现缓存未命中时同步跑 `security` 子进程
/// 无超时——securityd 卡顿时（sample4 观测表明remote_auth_mw→secret_resolve 的
/// async worker 0% CPU 僵死，级联拖死持锁线程）无限期阻塞。三层防护：
/// ①有界读取：未命中借线程 3s 超时，超时回落 LAST_GOOD 最近有效值；
/// ②冷却窗：超时后 60s 内同账户不再起子进程（防请求速率×卡顿时长=线程堆积）；
/// ③成功读取同时记 LAST_GOOD（securityd 恢复前鉴权/隧道用旧值降级服务）。
pub(crate) fn kc_get(account: &str) -> Option<String> {
    if !kc_available() { return None }
    if let Some(cache) = KC_CACHE.get() {
        if let Some(v) = probe_lock(cache, PROBE_KC_CACHE).get(account) {
            return Some(v.clone());
        }
    }
    static LAST_GOOD: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, (String, std::time::Instant)>>> =
        std::sync::OnceLock::new();
    let lg = LAST_GOOD.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    // 冷却窗内：直接回落最近有效值，不起子进程
    if let Ok(m) = lg.lock() {
        if let Some((v, until)) = m.get(account) {
            if std::time::Instant::now() < *until {
                return Some(v.clone());
            }
        }
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let acc = account.to_string();
    std::thread::spawn(move || {
        let _ = tx.send(kc_get_uncached(&acc));
    });
    match rx.recv_timeout(std::time::Duration::from_secs(3)) {
        Ok(Some(v)) => {
            if let Ok(mut m) = lg.lock() {
                m.insert(account.to_string(), (v.clone(), std::time::Instant::now()));
            }
            Some(v)
        }
        Ok(None) => None,
        Err(_) => {
            // 超时：保留既有好值，只推进冷却窗；回落最近有效值（可能 None——
            // 冷启动即卡顿时诚实拒绝，鉴权面按凭据缺失处理）
            log_event("warn", "vault", &format!(
                "钥匙串读取 {account} 3s 未归（securityd 卡顿？），60s 冷却内回落最近有效值"));
            let mut fallback = None;
            if let Ok(mut m) = lg.lock() {
                let prev = m.get(account).map(|(v, _)| v.clone()).unwrap_or_default();
                fallback = if prev.is_empty() { None } else { Some(prev.clone()) };
                m.insert(account.to_string(), (prev,
                    std::time::Instant::now() + std::time::Duration::from_secs(60)));
            }
            fallback
        }
    }
}

/// 无缓存的裸钥匙串读取（kc_get 的子过程，借线程执行）
/// 门控：Windows 无 security CLI——恒 None（kc: 引用解析为空=凭据缺失口径，
/// 与 kc_available=false 环境行为一致；存量 kc: 引用的 Windows 迁移属运行时项）
#[cfg(unix)]
fn kc_get_uncached(account: &str) -> Option<String> {
    let out = std::process::Command::new("security")
        .args(["find-generic-password", "-s", "com.shutong.desktop", "-a", account, "-w"])
        .output().ok()?;
    if !out.status.success() { return None }
    let v = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if v.is_empty() { return None }
    if let Some(cache) = KC_CACHE.get() {
        probe_lock(cache, PROBE_KC_CACHE)
            .insert(account.to_string(), v.clone());
    }
    Some(v)
}

/// kc_get_uncached 的 Windows 形态（无钥匙串，恒 None）
#[cfg(windows)]
fn kc_get_uncached(_account: &str) -> Option<String> {
    None
}

/// 门控：Windows 无钥匙串条目可删，仅清进程内缓存（原函数去掉 security
/// 调用后的剩余面）
/// 隔离域（ST_HOME 落临时目录 / ST_VAULT=0 / ST_AUTH_MIRROR=0）禁触
/// security CLI——账户名全机共享，remote_users_delete_at 在隔离域误删生产条目与
/// 误写同罪（修复前仅在钥匙串可用与否上无门，删除是无条件直发的）；无钥匙串环境
/// （非 macOS/Linux 无 security）原行为=spawn 不存在的命令静默失败，跳过后可观察
/// 行为等价（无条目被删、缓存照清）
#[cfg(unix)]
pub(crate) fn kc_delete(account: &str) {
    if !kc_available() {
        if let Some(cache) = KC_CACHE.get() {
            probe_lock(cache, PROBE_KC_CACHE).remove(account);
        }
        return;
    }
    let _ = std::process::Command::new("security")
        .args(["delete-generic-password", "-s", "com.shutong.desktop", "-a", account])
        .output();
    if let Some(cache) = KC_CACHE.get() {
        probe_lock(cache, PROBE_KC_CACHE).remove(account);
    }
}

/// kc_delete 的 Windows 形态（无钥匙串，只清进程内缓存）
#[cfg(windows)]
pub(crate) fn kc_delete(account: &str) {
    if let Some(cache) = KC_CACHE.get() {
        probe_lock(cache, PROBE_KC_CACHE).remove(account);
    }
}

/// 统一解析：kc:<account> → 钥匙串值；其余原样返回（明文兼容/无钥匙串降级）
pub(crate) fn secret_resolve(v: &str) -> String {
    if let Some(acc) = v.strip_prefix("kc:") {
        return kc_get(acc).unwrap_or_default();
    }
    v.to_string()
}
/// 落库封装：能进钥匙串就进，文件写引用；否则文件留明文并告警（每次失败各记一条
/// warn，无去重——L24 口径修直：旧注「告警一次」与实现不符；调用点低频，逐条可接受）
pub(crate) fn secret_store(field: &str, value: &str) -> String {
    let account = format!("shutong.{field}");
    match kc_put(&account, value) {
        Ok(()) => format!("kc:{account}"),
        Err(e) => {
            log_event("warn", "vault", &format!("{field} 无法入钥匙串（保留文件明文）: {e}"));
            value.to_string()
        }
    }
}

// ═══ ：Root 账号全链路鉴权 ═══
// data/auth.json（0600）：root_user/salt/hash（PBKDF2-HMAC-SHA256 6 万轮）/sessions（哈希存）/cli_token（明文，机器本地信任域同 remote_access.json）。
// 首启未初始化 → 除豁免面外全拒；本地回环不再免鉴权（穿透代理伪装本地=全权的洞根除）。

/// 审计 E2 善后：llm_provider_info 曾因解构错位把云 api_key 拼进 brain 字段
/// （cloud:<key>@<provider>）随 extract 结果写入 memory.db extraction_queue.result——
/// 幂等清洗历史行（脱敏后 brain 段长 <8 不再命中，天然收敛；0 行时零开销）。
pub(crate) fn sanitize_leaked_brain() {
    let Ok(conn) = Connection::open(data_file("memory.db")) else { return };
    let Ok(mut st) = conn.prepare(
        "SELECT rowid, result FROM extraction_queue WHERE result LIKE '%\"brain\":\"cloud:%'")
        else { return };
    let rows: Vec<(i64, String)> = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .map(|it| it.filter_map(|r| r.ok()).collect()).unwrap_or_default();
    drop(st);
    let mut n = 0;
    for (id, json) in rows {
        let Ok(mut v) = serde_json::from_str::<serde_json::Value>(&json) else { continue };
        let Some(b) = v.get("brain").and_then(|b| b.as_str()).map(String::from) else { continue };
        let Some(at) = b.rfind('@') else { continue };
        if b.starts_with("cloud:") && b[6..at].len() > 3 { // 掩码 *** 长 3——阈值只需防重入，真实 key 均 >3
            v["brain"] = serde_json::Value::String(format!("cloud:***@{}", &b[at + 1..]));
            if conn.execute("UPDATE extraction_queue SET result=? WHERE rowid=?",
                rusqlite::params![v.to_string(), id]).is_ok() { n += 1; }
        }
    }
    if n > 0 { eprintln!("[sanitize] extraction_queue 脱敏 brain 字段 {n} 行（历史 key 泄漏清洗）"); }
}

/// 密钥入库迁移（幂等，启动时一次）——remote_access.json{key,account_token,users.*.key}
/// + tokens.json 的明文搬进钥匙串，文件留 kc: 引用；已是 kc: 跳过；无钥匙串保留明文并告警。
pub(crate) fn secrets_migrate() {
    if let Ok(raw) = std::fs::read_to_string(data_file("remote_access.json")) {
        if let Ok(mut v) = serde_json::from_str::<serde_json::Value>(&raw) {
            let mut changed = false;
            for (field, account) in [("key", "master"), ("account_token", "account_token")] {
                if let Some(t) = v[field].as_str() {
                    if !t.is_empty() && !t.starts_with("kc:") {
                        let stored = secret_store(account, t);
                        if stored.starts_with("kc:") { v[field] = serde_json::json!(stored); changed = true; }
                    }
                }
            }
            if let Some(users) = v["users"].as_object_mut() {
                let names: Vec<String> = users.keys().cloned().collect();
                for name in names {
                    let k = users[&name]["key"].as_str().unwrap_or_default().to_string();
                    if !k.is_empty() && !k.starts_with("kc:") {
                        let stored = secret_store(&format!("user.{name}"), &k);
                        if stored.starts_with("kc:") {
                            users.get_mut(&name).unwrap()["key"] = serde_json::json!(stored);
                            changed = true;
                        }
                    }
                }
            }
            if changed {
                let _ = save_remote_access_at(&data_file("remote_access.json"), &v);
                log_event("info", "vault", "remote_access.json 密钥已迁入钥匙串（文件留 kc: 引用）");
            }
        }
    }
    // auth.json.cli_token（若仍明文）
    let apath = data_file("auth.json");
    if let Ok(raw) = std::fs::read_to_string(&apath) {
        if let Ok(mut v) = serde_json::from_str::<serde_json::Value>(&raw) {
            if let Some(t) = v["cli_token"].as_str() {
                if !t.is_empty() && !t.starts_with("kc:") {
                    let stored = secret_store("cli_token", t);
                    if stored.starts_with("kc:") {
                        let plain = t.to_string();
                        cli_token_vault_finish(&apath, &mut v, &stored, &plain);
                    }
                }
            }
        }
    }
    let tpath = data_file("tokens.json");
    if let Ok(raw) = std::fs::read_to_string(&tpath) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) {
            if !is_v2_envelope(&v) {
                if let Some(map) = v.as_object() {
                    if map.is_empty() { return }
                    let mut entries = vec![];
                    let mut ok = true;
                    for (i, (tok, ent)) in map.iter().enumerate() {
                        let stored = secret_store(&format!("sync.{i}"), tok);
                        if stored.starts_with("kc:") {
                            entries.push(serde_json::json!({"kc": stored, "meta": ent}));
                        } else { ok = false; break }
                    }
                    if ok {
                        let _ = std::fs::write(&tpath, serde_json::to_string_pretty(
                            &serde_json::json!({"v2": true, "entries": entries})).unwrap_or_default());
                        log_event("info", "vault", "tokens.json 已迁入钥匙串（v2 引用形态）");
                    }
                }
            }
        }
    }
}

/// cli_token 明文→kc: 迁移成功尾部（文件改写引用 + 指纹归档 + info 日志 + 审计留痕）。
/// 观测补强：vault 化此前只有运行日志无审计行——
/// 事故链第二环（二次 boot migrate 覆写钥匙串）当场无审计可查。判定条件（明文非空/
/// 非 kc:/store 落 kc:）维持 secrets_migrate 原处不动，本函数只承接其成功尾部；
/// 拆出便于单测（真钥匙串迁移路径测试域禁触——夹具纪律，以成功尾部为测试锚）。
/// plaintext=vault 化前的明文令牌（指纹归档基准；只存哈希不存明文）。
fn cli_token_vault_finish(apath: &str, v: &mut serde_json::Value, kc_ref: &str, plaintext: &str) {
    v["cli_token"] = serde_json::json!(kc_ref);
    // 指纹归档：vault 化写序列同步更新。
    // 时序红线：归档 fp 与明文**不匹配**时保留旧 fp 不覆写——boot 序 secrets_migrate
    // 先于 ensure 漂移探测跑，此处若盲覆写会把「明文被外部换过」的漂移证据抢先洗掉
    // （迁移时可能将错误值写入钥匙串），boot 探测将永远失明。
    // 仅缺失/损坏（首次采用迁移语义）或已一致时才落当前明文指纹。
    let fp = cli_token_fp_of(plaintext);
    let archived = v["cli_token_fp"].as_str();
    if !cli_token_fp_wellformed(archived) || archived == Some(fp.as_str()) {
        v["cli_token_fp"] = serde_json::json!(fp);
    }
    let _ = save_auth_at(apath, v);
    log_event("info", "vault", "auth.json cli_token 已迁入钥匙串");
    audit("auth.cli_token_vaulted", "system", "cli_token 已迁入钥匙串（文件留 kc: 引用）");
}

/// v2 信封判定：v2==true 且 entries 为
/// 数组才算信封——平铺文件含字面 "v2" 键（手工/外部工具写入）时不再被误判，否则
/// materialize 会把全部平铺令牌当空信封丢弃。
fn is_v2_envelope(v: &serde_json::Value) -> bool {
    v["v2"] == serde_json::json!(true) && v["entries"].is_array()
}

/// v2 tokens.json → 运行时 token→ent 映射（钥匙串取真值；v1 原样兼容）
pub(crate) fn tokens_materialize() -> serde_json::Value {
    let raw = std::fs::read_to_string(data_file("tokens.json")).unwrap_or_default();
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) else { return serde_json::json!({}) };
    if !is_v2_envelope(&v) { return v }
    let mut out = serde_json::json!({});
    if let Some(ents) = v["entries"].as_array() {
        for e in ents {
            if let Some(kc) = e["kc"].as_str() {
                let tok = secret_resolve(kc);
                if !tok.is_empty() { out[&tok] = e["meta"].clone(); }
            }
        }
    }
    out
}

pub(crate) fn auth_file() -> String { data_file("auth.json") }

/// auth.json 变更全局锁（并发请求滑动续期/登录签发对同一文件读改写互踩——曾致会话丢失频发 401）
pub(crate) static AUTH_LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
/// I1-probe：AUTH_LOCK 获取点包 probe_lock（持有者登记，drop 清登记）——锁语义/顺序/范围零变化
pub(crate) fn auth_lock() -> crate::util::ProbeGuard<'static, ()> {
    probe_lock(AUTH_LOCK.get_or_init(|| std::sync::Mutex::new(())), PROBE_AUTH_LOCK)
}

/// 合并式原子保存——落盘前重读现有文件，sessions 按 token_hash 求并集
/// （双内核过渡期跨进程互写也不丢会话）+ tmp 原子替换防撕裂。
pub(crate) fn auth_merge_save(path: &str, a: &serde_json::Value) -> Result<(), String> {
    auth_merge_save_opt(path, a, true)
}
/// merge_sessions=false 用于删除类操作（吊销）——直接落盘不回并（否则被删会话被合并复活）
pub(crate) fn auth_merge_save_opt(path: &str, a: &serde_json::Value, merge_sessions: bool) -> Result<(), String> {
    let mut out = a.clone();
    if merge_sessions {
        if let Some(c) = std::fs::read_to_string(path).ok()
            .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok()) {
        let mine = out["sessions"].as_array().cloned().unwrap_or_default();
        let mut merged: Vec<serde_json::Value> = Vec::new();
        let mut seen: std::collections::HashSet<String> = Default::default();
        for s in c["sessions"].as_array().cloned().unwrap_or_default().into_iter().chain(mine) {
            let h = s["token_hash"].as_str().unwrap_or("").to_string();
            if h.is_empty() || !seen.insert(h.clone()) { continue }
            if let Some(prev) = merged.iter_mut().find(|m| m["token_hash"].as_str() == Some(h.as_str())) {
                if s["expires"].as_u64().unwrap_or(0) > prev["expires"].as_u64().unwrap_or(0) { *prev = s; }
            } else { merged.push(s); }
        }
        out["sessions"] = serde_json::Value::Array(merged);
        if out["cli_token"].as_str().unwrap_or("").is_empty() {
            if let Some(t) = c["cli_token"].as_str() { out["cli_token"] = serde_json::json!(t); }
        }
        }
    }
    // tmp 改唯一名（pid+计数），防并发/双实例同盘互踩；0o600 随 tmp 设，rename 后权限随行
    let tmp = unique_tmp_name(path);
    std::fs::write(&tmp, serde_json::to_string_pretty(&out).unwrap_or_default()).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    { use std::os::unix::fs::PermissionsExt;
      let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600)); }
    std::fs::rename(&tmp, path).map_err(|e| e.to_string())
}

/// 改密码——验旧设新（重掷盐），除当前会话外全部吊销（其余设备须重新登录）
pub(crate) fn auth_password_change_at(path: &str, old: &str, new: &str, current_token: &str, _now: u64)
    -> Result<(), String> {
    if new.len() < 8 || new.len() > 128 { return Err("新密码须 8~128 位".into()); }
    let _g = auth_lock();
    if !auth_initialized_at(path) { return Err("未初始化".into()); }
    if !auth_verify_password_at(path, old) { return Err("旧密码不正确".into()); }
    let mut a = load_auth_at(path);
    let salt = uuid_v4();
    a["salt"] = serde_json::json!(salt);
    a["hash"] = serde_json::json!(pbkdf2_sha256(new, &salt, pbkdf2_iters()));
    let cur_hash = sha256_hex(current_token);
    a["sessions"] = serde_json::Value::Array(a["sessions"].as_array().cloned().unwrap_or_default()
        .into_iter().filter(|s| s["token_hash"].as_str() == Some(cur_hash.as_str())).collect());
    auth_merge_save_opt(path, &a, false)?;
    audit("auth.password_change", a["root_user"].as_str().unwrap_or(""), "密码已修改，其他会话吊销");
    Ok(())
}

/// CLI 机器令牌重置——新令牌+镜像同步（st-cli 走 ~/.shutong/cli_token 自动跟随）
/// 现存值为 kc: 引用但本进程钥匙串不可读时拒绝重置——不可读即不可核对，
/// 盲重置=隔离域进程对读不到的生产凭据静默轮换（reset 落生产路径，
/// secret_store 直接 kc_put 覆盖共享账户+写新 kc: 引用+MIRROR=0 跳镜像，单调用三连伤）。
pub(crate) fn auth_cli_token_reset_at(path: &str) -> Result<String, String> {
    let _g = auth_lock();
    let mut a = load_auth_at(path);
    if !auth_initialized_at(path) { return Err("未初始化".into()); }
    if let Some(t) = a["cli_token"].as_str() {
        if t.starts_with("kc:") && secret_resolve(t).is_empty() {
            return Err(format!(
                "cli_token 钥匙串引用 {t} 不可读——拒绝重置（防隔离域进程轮换生产凭据，G6）；\
                 恢复路径：在可读钥匙串的进程重置，或确认引用指向的真实账户"));
        }
    }
    // L9：写入新令牌**之前**把旧值指纹（sha256，只存哈希不存明文）+ 轮换
    // 时刻存档——/mcp 回环宽限判定用（G6 事故：Zcode 侧嵌入静态令牌轮换后即全量
    // 401）。旧值可读性已由上方 检查保证（kc: 不可读早已 return，走到这里的一定
    // 可解析）；字段缺失/空明文=无旧值可存档，prev 留空（宽限判定自然 false）。
    if let Some(old) = a["cli_token"].as_str().map(secret_resolve) {
        if !old.is_empty() {
            a["cli_token_prev"] = serde_json::json!(sha256_hex(&old));
            a["cli_token_prev_at"] = serde_json::json!(now_unix() as i64);
        }
    }
    let token = gen_remote_key();
    a["cli_token"] = serde_json::json!(secret_store("cli_token", &token));
    // 指纹归档：合法轮换写令牌的同一写序列
    // 同步更新（sha256 前 16 hex，只存哈希不存明文）——boot 漂移探测的比对基准
    a["cli_token_fp"] = serde_json::json!(cli_token_fp_of(&token));
    auth_merge_save_opt(path, &a, false)?;
    // 镜像到 ~/.shutong/cli_token（0600）——钩子/脚本环境无 ST_HOME 也能机器级发现。
    // ST_AUTH_MIRROR=0 禁写（单测隔离真镜像，防测试令牌污染）
    // 镜像路径经 cli_token_mirror_path 派生——隔离域（ST_HOME 落
    // 系统临时目录）镜像落 $ST_HOME/.cli_token.mirror，绝不触真实 ~/.shutong（黑盒
    // 凭据隔离防护）；默认部署形态路径保持一致
    if std::env::var("ST_AUTH_MIRROR").as_deref() != Ok("0") {
        if let Some(mirror) = cli_token_mirror_path() {
            let _ = std::fs::write(&mirror, &token);
            #[cfg(unix)]
            { use std::os::unix::fs::PermissionsExt;
              let _ = std::fs::set_permissions(&mirror, std::fs::Permissions::from_mode(0o600)); }
        }
    }
    audit("auth.cli_token_reset", "root", "机器令牌已重置");
    Ok(token)
}

/// L9：旧 CLI 令牌回环宽限窗口——7 天（604800s）。
/// 背景（G6 事故）：Zcode 侧书童 MCP 在 config.json 嵌入静态机器令牌，轮换后嵌入值
/// 失效即 MCP 全量 401；镜像文件 ~/.shutong/cli_token 自动跟随轮换而嵌入副本不会。
/// 7 天=给宿主留出「重跑 st-cli setup --tool zcode 刷新嵌入配置」的缓冲期。
pub(crate) const CLI_TOKEN_GRACE_SECS: u64 = 604800;

/// L9：retired-token 宽限判定（纯函数，_at 路径入参纪律）。
/// 语义：presented 为请求携带的旧机器令牌明文；auth.json 存档 cli_token_prev
/// （旧值 sha256，64 hex）+ cli_token_prev_at（轮换 unix 秒）——哈希匹配且距轮换
/// ≤7 天 → true。presented 为空 / prev 字段缺失 → false。
/// 安全边界（红线，勿放宽）：
/// 只存/比哈希，auth.json 永不落旧令牌明文（防文件窃取回放）；
/// 只回环（回环判定在 /mcp 端点层做 addr.ip.is_loopback，本函数不判地址）；
/// 只 7 天窗口（窗口外即拒，无续期）；
/// 不破 「回环不免鉴权」总纪律——仍须持有曾真实有效的密钥；
/// ST_AUTH_MIRROR=0 语境天然不受影响（本函数只读 auth.json 文件字段，与钥匙串无关）。
pub(crate) fn retired_cli_token_grace_at(path: &str, presented: &str, now: i64) -> bool {
    if presented.is_empty() { return false }
    let a = load_auth_at(path);
    let (Some(prev), Some(at)) = (a["cli_token_prev"].as_str(), a["cli_token_prev_at"].as_i64()) else {
        return false
    };
    // 时钟回拨/未来轮换时刻（now<at）→ 拒（try_from 负数失败），不给隐式宽限
    sha256_hex(presented) == prev
        && u64::try_from(now.saturating_sub(at))
            .map(|age| age <= CLI_TOKEN_GRACE_SECS).unwrap_or(false)
}

/// 会话列表（掩码视图）与吊销
pub(crate) fn auth_sessions_list_at(path: &str) -> Vec<serde_json::Value> {
    let a = load_auth_at(path);
    a["sessions"].as_array().cloned().unwrap_or_default().into_iter().map(|s| serde_json::json!({
        "name": s["name"], "user": s["user"],
        "created": s["created"], "last": s["last"], "expires": s["expires"],
        "id": s["token_hash"].as_str().unwrap_or("").chars().take(8).collect::<String>(),
    })).collect()
}
pub(crate) fn auth_session_revoke_by_id_at(path: &str, id8: &str, keep_token: &str) -> Result<usize, String> {
    let _g = auth_lock();
    let keep = sha256_hex(keep_token);
    let mut a = load_auth_at(path);
    let before = a["sessions"].as_array().map(|l| l.len()).unwrap_or(0);
    a["sessions"] = serde_json::Value::Array(a["sessions"].as_array().cloned().unwrap_or_default()
        .into_iter().filter(|s| {
            let h = s["token_hash"].as_str().unwrap_or("");
            h == keep || h.len() < 8 || &h[..8] != id8
        }).collect());
    let removed = before - a["sessions"].as_array().map(|l| l.len()).unwrap_or(0);
    if removed > 0 { auth_merge_save_opt(path, &a, false)?; }
    Ok(removed)
}

/// HMAC-SHA256（sha2 无 hmac crate，标准 ipad/opad 构造）
pub(crate) fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    let mut k = [0u8; 64];
    if key.len() > 64 { k[..32].copy_from_slice(&Sha256::digest(key)); }
    else { k[..key.len()].copy_from_slice(key); }
    let (mut ipad, mut opad) = ([0u8; 64], [0u8; 64]);
    for i in 0..64 { ipad[i] = k[i] ^ 0x36; opad[i] = k[i] ^ 0x5c; }
    let mut inner = Sha256::new(); inner.update(ipad); inner.update(msg);
    let mut outer = Sha256::new(); outer.update(opad); outer.update(inner.finalize());
    let mut out = [0u8; 32]; out.copy_from_slice(&outer.finalize());
    out
}

/// 轮数口径：生产 210k（数值取 OWASP 对**标准** PBKDF2-HMAC-SHA256 的建议值；本仓
/// 实现并非标准 PBKDF2——见 pbkdf2_sha256 注释，OWASP 轮数结论不可直接套用本实现）；
/// ST_PBKDF2_ITERS 可降档（单测 1k，CI 秒级）
pub(crate) fn pbkdf2_iters() -> u32 {
    std::env::var("ST_PBKDF2_ITERS").ok().and_then(|v| v.parse().ok())
        .filter(|v| *v >= 1_000).unwrap_or(210_000)
}

/// 口令哈希——函数名沿用历史 pbkdf2_sha256，实现是**非标准 PBKDF2 的自定义构造**
/// （口径修直，，仅文档不动实现）：首轮 HMAC-SHA256 以盐
/// （"{salt}:shutong"）为 key、口令为消息；此后每轮以上一轮输出为 key、空串为消息
/// 再取 HMAC，各轮 32 字节输出异或累加；共 iters 轮 HMAC，输出定长 32 字节十六进制。
/// 与标准 PBKDF2（口令恒为 HMAC key、盐+块序号为消息、迭代不换 key、dkLen 按块派生）
/// 构造不同——按标准名与 OWASP 轮数做的安全评估不可直接套用于本实现，安全强度须按
/// 本构造单独评估。若需迁移到标准化实现属安全裁决（涉及存量口令档兼容与登录时重掷
/// 升级路线，auth_verify_password_at 已有 legacy 升格先例可挂载），见留档；
/// 为保全部存量口令档可验，本函数签名与实现保持不动。
pub(crate) fn pbkdf2_sha256(password: &str, salt: &str, iters: u32) -> String {
    let mut block = hmac_sha256(format!("{salt}:shutong").as_bytes(), password.as_bytes());
    let mut acc = block;
    for _ in 1..iters {
        block = hmac_sha256(block.as_slice(), &[]);
        for i in 0..32 { acc[i] ^= block[i]; }
    }
    acc.iter().map(|b| format!("{b:02x}")).collect()
}

pub(crate) fn load_auth_at(path: &str) -> serde_json::Value {
    std::fs::read_to_string(path).ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_else(|| serde_json::json!({}))
}
pub(crate) fn save_auth_at(path: &str, v: &serde_json::Value) -> Result<(), String> { save_remote_access_at(path, v) }
pub(crate) fn auth_initialized_at(path: &str) -> bool {
    let a = load_auth_at(path);
    !a["root_user"].as_str().unwrap_or("").is_empty() && !a["hash"].as_str().unwrap_or("").is_empty()
}
pub(crate) fn auth_verify_password_at(path: &str, password: &str) -> bool {
    let a = load_auth_at(path);
    let (Some(salt), Some(want)) = (a["salt"].as_str(), a["hash"].as_str()) else { return false };
    // 新口令 210k 轮（pbkdf2_iters；实现为非标准构造，口径见 pbkdf2_sha256
    // 注释——OWASP 结论不可直接套用）；兼容旧 60k——验证成功即地重掷升级
    let got = pbkdf2_sha256(password, salt, pbkdf2_iters());
    if key_matches(&got, want) { return true }
    let legacy = pbkdf2_sha256(password, salt, 60_000); // 旧档兼容定值
    if key_matches(&legacy, want) {
        let nsalt = uuid_v4();
        let nhash = pbkdf2_sha256(password, &nsalt, pbkdf2_iters());
        let _g = auth_lock();
        let mut a2 = load_auth_at(path);
        a2["salt"] = serde_json::json!(nsalt);
        a2["hash"] = serde_json::json!(nhash);
        let _ = auth_merge_save_opt(path, &a2, false);
        audit("auth.hash_upgrade", a["root_user"].as_str().unwrap_or(""), "PBKDF2 60k→210k");
        return true;
    }
    false
}

/// 签发会话：返回明文 token（只此一次；库存 sha256 哈希）。30 天滑动过期。
pub(crate) fn auth_session_issue_at(path: &str, user: &str, name: &str, now: u64) -> Result<String, String> {
    let _g = auth_lock();
    let mut a = load_auth_at(path);
    if !auth_initialized_at(path) { return Err("未初始化".into()); }
    let token = gen_remote_key();
    let thash = sha256_hex(&token);
    let list = a["sessions"].as_array().cloned().unwrap_or_default()
        .into_iter().filter(|s| s["expires"].as_u64().unwrap_or(0) > now).collect::<Vec<_>>();
    let mut all = list;
    all.push(serde_json::json!({
        "token_hash": thash, "user": user, "name": name,
        "created": now, "last": now, "expires": now + 30*86400,
    }));
    a["sessions"] = serde_json::Value::Array(all);
    auth_merge_save(path, &a)?;
    Ok(token)
}

/// 校验会话令牌（滑动续期：命中顺延 30 天）
pub(crate) fn auth_session_valid_at(path: &str, token: &str, now: u64) -> bool {
    if token.is_empty() { return false }
    let thash = sha256_hex(token);
    let a = load_auth_at(path);
    let Some(list) = a["sessions"].as_array().cloned() else { return false };
    // 滑动节流——距上次落盘 <1h 只验不写（并发续期互踩+高频 IO 双除）
    let mut hit = false;
    let mut need_persist = false;
    let next: Vec<_> = list.into_iter().map(|mut s| {
        if s["token_hash"].as_str() == Some(thash.as_str())
            && s["expires"].as_u64().unwrap_or(0) > now {
            hit = true;
            if now.saturating_sub(s["last"].as_u64().unwrap_or(0)) > 3600 {
                s["last"] = serde_json::json!(now);
                s["expires"] = serde_json::json!(now + 30*86400);
                need_persist = true;
            }
        }
        s
    }).collect();
    if hit && need_persist {
        let _g = auth_lock();
        let mut a2 = load_auth_at(path);
        a2["sessions"] = serde_json::Value::Array(next);
        let _ = auth_merge_save(path, &a2);
    }
    hit
}

pub(crate) fn auth_session_revoke_at(path: &str, token: &str) -> bool {
    let _g = auth_lock();
    let thash = sha256_hex(token);
    let mut a = load_auth_at(path);
    let before = a["sessions"].as_array().map(|l| l.len()).unwrap_or(0);
    a["sessions"] = serde_json::Value::Array(a["sessions"].as_array().cloned().unwrap_or_default()
        .into_iter().filter(|s| s["token_hash"].as_str() != Some(thash.as_str())).collect());
    let removed = before > a["sessions"].as_array().map(|l| l.len()).unwrap_or(0);
    if removed { let _ = auth_merge_save_opt(path, &a, false); }
    removed
}

/// CLI/MCP 机器令牌：明文存 0600 auth.json（首次惰性签发）
/// 区分「未配置」与「配置了 kc: 引用但钥匙串不可读」——后者拒绝铸造。
/// 修复前：隔离域进程（测试/沙箱，钥匙串 ACL 不含本进程或 ST_VAULT=0）读到空即误判
/// 「未配置」→ 铸新令牌 → save_auth_at 改写生产 auth.json → 内核 secrets_migrate 把
/// 明文 vault 化时覆盖钥匙串共享账户。语义：不可读≠未配置，凭据读不到
/// 就更不该轮换它；只有字段真缺失/空明文才走签发分支。
pub(crate) fn auth_cli_token_ensure_at(path: &str) -> Result<String, String> {
    let mut a = load_auth_at(path);
    let token = match a["cli_token"].as_str() {
        // kc: 引用：解析为空=本进程钥匙串不可读（隔离域/ACL 拒绝/条目丢失）——拒绝铸造
        Some(t) if t.starts_with("kc:") => {
            let real = secret_resolve(t);
            if real.is_empty() {
                return Err(format!(
                    "cli_token 钥匙串引用 {t} 不可读（进程无访问权或隔离上下文）——\
                     拒绝铸造新令牌防轮换生产凭据（G6）；如确需重置请经可读钥匙串的进程显式 reset"));
            }
            real
        }
        // 非空明文：原样返回（无钥匙串环境/降级形态）
        Some(t) if !t.is_empty() => t.to_string(),
        // 字段真缺失/空明文：首次惰性签发（原行为）
        _ => {
            let token = gen_remote_key();
            a["cli_token"] = serde_json::json!(token);
            // 指纹归档：首签发同写序列同步更新
            // （sha256 前 16 hex，只存哈希不存明文）——boot 漂移探测的比对基准
            a["cli_token_fp"] = serde_json::json!(cli_token_fp_of(&token));
            save_auth_at(path, &a)?;
            // 首次签发在当前实例的审计库留痕。
            audit("auth.cli_token_mint", a["root_user"].as_str().unwrap_or("system"),
                "CLI 令牌首签发（auth.json 无既有令牌）");
            log_event("warn", "auth", "CLI 令牌首签发（auth.json 无既有令牌）");
            token
        }
    };
    // 镜像到 ~/.shutong/cli_token（0600）——钩子/脚本环境无 ST_HOME 也能机器级发现。
    // ST_AUTH_MIRROR=0 禁写（单测隔离真镜像，防测试令牌污染）
    // 镜像路径经 cli_token_mirror_path 派生——隔离域（ST_HOME 落
    // 系统临时目录）镜像落 $ST_HOME/.cli_token.mirror，绝不触真实 ~/.shutong（黑盒
    // 凭据隔离防护，事故主写点之一）；默认部署形态路径/0600/幂等语义保持一致
    if std::env::var("ST_AUTH_MIRROR").as_deref() != Ok("0") {
    if let Some(mirror) = cli_token_mirror_path() {
        let _ = std::fs::create_dir_all(mirror.parent().unwrap_or_else(|| std::path::Path::new(".")));
        let old = std::fs::read_to_string(&mirror).ok();
        let need = old.as_deref().map(|t| t.trim() != token).unwrap_or(true);
        if need {
            // 镜像内容变化时仅记录掩码。
            // 旧/新值都只落前 6 位（红线，明文绝不落日志）；文件缺失（首落镜像）
            // 旧值记 <absent>。判定与写入语义零变化（need 计算原样）。
            log_event("warn", "auth", &format!("CLI 令牌镜像变化：旧 {} → 新 {}",
                old.as_deref().map(|t| mask_key(t.trim())).unwrap_or_else(|| "<absent>".into()),
                mask_key(&token)));
            let _ = std::fs::write(&mirror, &token);
            #[cfg(unix)]
            { use std::os::unix::fs::PermissionsExt;
              let _ = std::fs::set_permissions(&mirror, std::fs::Permissions::from_mode(0o600)); }
        }
    }
    }
    Ok(token)
}
pub(crate) fn auth_cli_token_valid_at(path: &str, token: &str) -> bool {
    if token.is_empty() { return false }
    let a = load_auth_at(path);
    a["cli_token"].as_str().map(|t| key_matches(token, &secret_resolve(t))).unwrap_or(false)
}

// ═══ 指纹归档 + boot 漂移探测═══
// 现有四点观测全落异常进程自己的域（沙盒 memory.db/日志），运行库取证仍
// 退回 mtime 反推。本组补上「生产内核自己发现凭据被换」的能力：auth.json.cli_token_fp
// 归档当前令牌指纹（合法写令牌路径 reset/mint/vault 化同写序列同步更新），boot ensure
// 解析出当前令牌后与归档比对，不匹配即 warn+audit——报警不阻断、不自愈（修复动作仍属
// 人工/守卫域），报警后 fp 更新为当前值（每次漂移只报一次，不每 boot 刷屏）。

/// CLI 令牌指纹口径：sha256 hex 前 16 位（只存哈希不存明文——红线，同 L9 prev 哈希先例）
pub(crate) fn cli_token_fp_of(token: &str) -> String {
    sha256_hex(token)[..16].to_string()
}

/// fp 字段良构判定：16 位 hex 才算有效归档；缺失/空/损坏（非 hex/长度不对）一律按缺失
/// 处理 → 走首次采用静默归档（迁移语义，零误报）
fn cli_token_fp_wellformed(fp: Option<&str>) -> bool {
    fp.map(|s| s.len() == 16 && s.chars().all(|c| c.is_ascii_hexdigit())).unwrap_or(false)
}

/// boot 漂移探测：lib.rs serve 启动链 ensure 成功（Ok）后调用；仅此一处报警——运行态
/// API 层 ensure 复用点（/api/auth/status 等）不探测，请求路径零写放大。current=ensure
/// 解析出的当前令牌（钥匙串真值或明文降级值）。
/// 语义：
/// 归档缺失/损坏 → 静默归档（首次采用/迁移语义，零误报不报警）；
/// 归档≠当前 → log_event warn + audit("auth.cli_token_drift","system")（不阻断不自愈），
/// 随后把 fp 更新为当前值（每次漂移只报一次）；归档更新失败不阻塞启动（let _ 容错）；
/// 隔离域（钥匙串不可读 → ensure Err）在 lib.rs 调用方门控短路——不探测不归档。
/// 留痕面只落指纹哈希前缀，令牌明文绝不落日志/审计（红线）。
pub(crate) fn cli_token_drift_probe_at(path: &str, current: &str) {
    let cur = cli_token_fp_of(current);
    let a = load_auth_at(path);
    let archived = a["cli_token_fp"].as_str();
    if !cli_token_fp_wellformed(archived) {
        let mut a = a;
        a["cli_token_fp"] = serde_json::json!(cur);
        let _ = save_auth_at(path, &a);
        return;
    }
    let old = archived.unwrap_or_default();
    if old == cur { return }
    log_event("warn", "auth", &format!(
        "CLI 令牌指纹漂移：归档 {old} ≠ 当前 {cur}——非本内核合法轮换路径，疑外部覆写（请检查密钥存储与同步配置）"));
    audit("auth.cli_token_drift", "system",
        &format!("CLI 令牌指纹漂移：归档 {old} ≠ 当前 {cur}"));
    // 报警后归档翻新为当前值（同一次漂移下次 boot 不再报）；写失败不阻塞启动
    let mut a2 = load_auth_at(path);
    a2["cli_token_fp"] = serde_json::json!(cur);
    let _ = save_auth_at(path, &a2);
}

pub(crate) fn sha256_hex(s: &str) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(s.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

/// 凭据种类（middleware 与 /mcp 共用解析）
#[derive(PartialEq, Clone, Copy)]
pub(crate) enum CredKind { Session, Cli, Master, Identity, BearerToken, None }

/// 从请求头解析并校验凭据（session/cli/master/身份 key/tokens.json Bearer；不含 ?key=）
pub(crate) fn resolve_credential_h(headers: &axum::http::HeaderMap) -> CredKind {
    let dummy: axum::http::Uri = "/".parse().unwrap();
    let key = extract_remote_key(headers, &dummy).unwrap_or_default();
    credential_from_key_or_bearer(headers, &key)
}

/// 从请求头+URL 解析（含 ?key= 通道）
pub(crate) fn resolve_credential(headers: &axum::http::HeaderMap, uri: &axum::http::Uri) -> CredKind {
    let key = extract_remote_key(headers, uri).unwrap_or_default();
    credential_from_key_or_bearer(headers, &key)
}

pub(crate) fn credential_from_key_or_bearer(headers: &axum::http::HeaderMap, key: &str) -> CredKind {
    if !key.is_empty() {
        let cfg = load_remote_access().unwrap_or_else(|| serde_json::json!({}));
        let mk = secret_resolve(cfg["key"].as_str().unwrap_or_default());
        if !mk.is_empty() && key_matches(&key, &mk) { return CredKind::Master }
        if auth_session_valid_at(&auth_file(), &key, now_unix()) { return CredKind::Session }
        if auth_cli_token_valid_at(&auth_file(), &key) { return CredKind::Cli }
        if remote_principal_by_key(&cfg, &key).is_some() { return CredKind::Identity }
    }
    if let Some(b) = headers.get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok()).and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim).filter(|t| !t.is_empty()) {
        let t = tokens_materialize();
        if t[b].is_object() { return CredKind::BearerToken }
    }
    CredKind::None
}

/// 用户 key 的可见面：仅远程 API 面（页面壳/兑换在 middleware 更早分支已豁免）
pub(crate) fn user_key_path_allowed(path: &str) -> bool { path.starts_with("/remote-api/") }

/// GUI 完整面（/ui）身份 key 只读白名单——方法+路径组合放行知识浏览面，
/// 客户端模式下身份 key 也进完整界面（用户主诉「所有功能都能看到」）。
/// 边界：写/管理/跑模型面一律拒（写需求走 /mcp 工具面，语义见 两清单）；
/// 白名单遵循显式清单原则。
/// 已知边界：聚合/结构类端点（stats/briefing/intelligence/activity/ledger/
/// governance/crystal/wiki/entity）的视图跨空间——明细类（search/memory_detail/asof/
/// spaces/context_pack/objects/resolve Memory kind）已按身份空间收口，图谱/实体为
/// 全局结构（与 /remote-api graph 先例同口径）。
/// I2收口：/api/stats 保留白名单但 handler 身份分支裁剪六项跨空间
/// 聚合计数（与 /mcp kg_stats 同口径，mcp_tools:ops_face_identity_trim 单源）；
/// /api/ontology 摘除白名单（跨空间全局层定性拒，ontology_read 工具同口径）。
/// R收口：/api/briefing 保留白名单但 handler 身份分支按授权
/// 空间渲染（修1，api_mem:briefing_api 复用 identity_briefing_preview）；
/// /api/v2/wiki/topics 摘除白名单（修2，主题清单为跨空间全局层定性拒，conn.rs
/// handler 守卫双保险）；/api/session_autoimport 摘除白名单（修3，扫宿主属运维
/// 动作，middleware 统一 403）。
/// KB 票口径修订：语料面旧注释「无空间维度无法收口」定性过时——
/// 知识库卷（lib=1）自 有 W3「全行皆 lib」判型维度、chunks 行有
/// space_id 空间维度，卷清单/全文对身份按「全行皆 lib 且行空间集合 ⊆ 授权集」
/// 过滤后开放（/api/v2/sources 与 /api/v2/sources/{file}，handler 层身份分支）；
/// 语料原料（无 lib 参数/lib=0）与 reparse/distill/url/report/ask/extract 等
/// 子资源面维持拒（写面/LLM 面/无空间归属证据的孤儿卷均不开放）。
/// objects/resolve 的 Thread/Source/Artifact/Skill kind 仍定性拒（评审 /，
/// 无空间维度结论不受此处影响——那是对象解析面，非卷浏览面）。
/// graph ask/interpret与 artifact_detail 不放行：问答管道 mem_search 全库
/// 注入+归档写副作用，artifacts 无空间维度——身份图谱问答后续版本做空间收口版。
pub(crate) fn identity_api_allowed(method: &axum::http::Method, path: &str) -> bool {
    use axum::http::Method;
    if method == Method::GET {
        const GET_EXACT: &[&str] = &[
            "/api/auth/status", // AuthGate 初始化探测（仅布尔，无敏感）
            // I2摘除 "/api/ontology"：本体词表为跨空间全局层（与
            // ontology_read MCP 工具移 UNSUPPORTED 同口径），身份 key 定性拒——
            // GUI 客户端模式的设置页词表视图对身份随之 403（产品语义：全局层不可见）
            "/api/stats", "/api/briefing", "/api/intelligence", "/api/spaces",
            "/api/memory_detail", "/api/entity_detail", "/api/crystal_detail",
            "/api/v2/stats/activity", "/api/v2/stats/ledger", "/api/v2/stats/governance",
            "/api/v2/health/metrics",
            "/api/v2/graph/centrality", "/api/v2/graph/neighborhood", "/api/v2/graph/path",
            "/api/v2/lineage",
            "/api/v2/memories/asof", "/api/v2/objects/resolve",
            // R摘除 "/api/v2/wiki/topics"：主题清单为
            // 跨空间全局层（全库图谱社区投影，成员实体名跨空间直出，受限身份实测
            // 取回 BETA-TOPIC-ENTITY）——与 /api/ontology 摘除同口径，身份 key 定性拒；
            // conn.rs wiki_topics_list_api 另有 handler 级 403 守卫（双保险）
            "/api/v2/views",
            "/api/retrieval/engine", "/api/v2/llm/health",
            // KB 知识库卷清单（lib=1）开放——身份请求不带 lib=1
            // 由 handler 层拒（语料原料维持 身份不可见定性），空间过滤同在
            // handler 层（api_kg:sources_list_api 身份分支）
            "/api/v2/sources",
            "/api/v2/sessions",
            "/api/v2/sessions/search",
            "/api/v2/sessions/status",
            "/api/v2/sessions/detail",
            "/api/v2/sessions/export",
            "/api/v2/handoffs", // Read-only, space-scoped recent handoff batons
            "/api/v2/wiki/overview", // Read-only, space-scoped recomputable L1 overview
            "/docs", // 0.6.119：文档站（自包含静态页）——远程身份可读接入提示词/skill 契约指引；0.6.58 防的是匿名外部，过身份验证的 viewer 读文档在产品意图内
            "/api/v2/context/bundle", // 0.6.123：SessionStart 钩子简报+规则栈——与 /api/briefing 同类只读聚合（既有先例）
        ];
        const GET_PREFIX: &[&str] = &[];
        if GET_EXACT.contains(&path) || GET_PREFIX.iter().any(|p| path.starts_with(p)) {
            return true;
        }
        // KB /api/v2/sources/{file} 卷全文——动态单段文件名无法进
        // GET_EXACT，仅放行「非空且单段」的路径段；深层子资源（{file}/extract/
        // preview 等运维/LLM 面）含斜杠不放行，显式清单原则不破。reserved 名（report/
        // url 等）GET 实际命中其静态子路由（matchit 静态段优先于 {file} 参数段，仅注册
        // POST）→ 405 空体，比进 handler 更前置保守（R 评审 黑盒观测表明）；纵使
        // 未来路由演变落进 {file}，handler 归属校验亦按孤儿卷拒兜底，无泄漏面；真正的
        // 写面是 POST，不在 POST 白名单，维持拒。
        if let Some(rest) = path.strip_prefix("/api/v2/sources/") {
            if !rest.is_empty() && !rest.contains('/') { return true; }
        }
        // +：/api/v2/sessions/{key} 只读会话详情（handler 层按 allowed_spaces 过滤空间）；
        // 仅放行非空且单段路径（含斜杠的子资源/或 POST /api/v2/sessions/import_batch 维持拒）
        if let Some(rest) = path.strip_prefix("/api/v2/sessions/") {
            if !rest.is_empty() && !rest.contains('/') { return true; }
        }
        return false;
    }
    if method == Method::POST {
        // 读性质 POST（检索/上下文打包）；跑模型类（graph ask/interpret）不放行
        const POST_EXACT: &[&str] = &[
            "/api/search", "/api/v2/context/pack",
            // R摘除 "/api/session_autoimport"：原注释
            // 称「与身份在 MCP 面可用的 upload_session（EXEMPT）同口径」已过期—— 批
            // 已将 upload_session 收 SCOPED（空间注入），且 session_autoimport 扫宿主
            // $HOME 属运维动作（I4 在 handler 层已对身份定性拒）。白名单摘除后由
            // middleware 统一 403（与 handler 拒绝行为面等价，纵深归一）；root/本机
            // Stop 钩子链路不受影响（无身份头不经本分支）
        ];
        return POST_EXACT.contains(&path);
    }
    false
}

/// 授权集含通配 "*" 判定——通配 principal（主 key 天然
/// 形态；per-user 授 "*" = 等价全空间授权）按 root 全权形态处理。单源判定防字面量
/// 散落漂移，消费点：identity_principal_of 短路（本文件）/ api_kg.rs /mcp dispatch
/// force=None（"*"=root 轨既有先例，机械换用单源）/ api_native.rs write_scope_spaces
/// 第二通道归一 / api_space_gate 防御拒。
pub(crate) fn spaces_wildcard(spaces: &[String]) -> bool {
    spaces.iter().any(|s| s == "*")
}

/// 从请求解析身份 key 对应的 principal（仅身份 key 有效时 Some；
/// 主 key/会话/无 key → None——身份空间过滤只作用于身份 key，root 全空间）。
/// 修复：必须与中间件同通道解析（extract_remote_key 支持 header/cookie/?key=
/// 三通道）——只认 header 会让 `?key=` 通道的身份请求绕过 handler 层空间收口。
/// （迭代）：spaces 含 "*" 的通配 principal（主 key、per-user 授 "*"）同样
/// 返回 None——root 全权形态不进身份收口路径。修复前主 key 在 middleware 解析为
/// CredKind:Master 全放行、handler 层却被当身份收口（403「请用本机/root 形态」自相
/// 矛盾 + api_space_gate 注入 space="*" 空渲染），与 /mcp 面（Master 不经
/// identity_scope 全量可用）两面不一致；通配归 None 后与 root/本机同轨、两面一致。
/// per-user "*" 的全空间授权语义不变（/remote-api remote_allow_space 通配、/mcp
/// dispatch force=None 均既有 root 轨；middleware 面白名单与 role 约束照常生效）。
pub(crate) fn identity_principal_of(headers: &axum::http::HeaderMap, uri: &axum::http::Uri) -> Option<RemotePrincipal> {
    let key = extract_remote_key(headers, uri)?;
    let cfg = load_remote_access()?;
    let pr = remote_principal_by_key(&cfg, &key)?;
    if spaces_wildcard(&pr.spaces) { return None }
    Some(pr)
}

/// 身份空间 gate（/api 面版，与 mcp space_gate 同语义）：
/// 空 allowed 拒；未指定 → 注入首个授权空间；指定越权 → 拒（shared 全员可读， 口径）
/// （迭代）：通配授权集 = root 全权形态，上游（identity_principal_of /
/// write_scope_spaces）已按 None 归一不进本闸——到达即误用，fail-closed 拒，防
///「注入 space="*" 查无数据空渲染 / 写进幻影空间」形态经未来调用点复燃。
pub(crate) fn api_space_gate(requested: &str, allowed: &[String]) -> Result<String, String> {
    if spaces_wildcard(allowed) {
        return Err("通配授权（*）为 root 全权形态，不应进入空间闸（上游须按 root 处理）".into());
    }
    if allowed.is_empty() { return Err("该身份未配置可访问空间".into()) }
    if requested.is_empty() { return Ok(allowed.first().cloned().unwrap_or_default()) }
    if allowed.iter().any(|s| s == requested) || space_sharing(&mem_db(), requested) == "shared" {
        return Ok(requested.to_string())
    }
    Err(format!("空间 {requested} 不在该身份可访问范围"))
}

/// GET 通道多空间空间闸——api_space_gate 多空间版（**仅读面 GET**）。
/// M2 留档⑤历史欠账清偿（ 走查 O-4 取舍：多空间身份缺省只见首授权空间——此处清偿）。
/// requested 支持逗号分隔多空间（?space=alpha,beta），逐段校验 ∈ 授权集或 shared；
/// 任一段越权整体 Err（文案同现行单空间风格，指名越权段）；
/// requested 缺省（空串/纯空白/全空段）→ 注入**全部授权空间**（对齐 /mcp dispatch
/// POST 面 scope_spaces 缺省语义；单空间身份注入集=[唯一授权空间]，行为不变）；
/// 去重保序（重复段与多归属空间均只出现一次，消费端 IN 谓词免重）。
/// 通配授权集防御拒同现行。**写面（POST/落库）继续用 api_space_gate 单值版**——写
/// 目标必须单空间，显式 "a,b" 在单值闸按字面校验照旧拒（写面零变化锚）。
pub(crate) fn api_space_gate_multi(requested: &str, allowed: &[String]) -> Result<Vec<String>, String> {
    if spaces_wildcard(allowed) {
        return Err("通配授权（*）为 root 全权形态，不应进入空间闸（上游须按 root 处理）".into());
    }
    if allowed.is_empty() { return Err("该身份未配置可访问空间".into()) }
    let segs: Vec<String> = requested.split(',').map(str::trim)
        .filter(|s| !s.is_empty()).map(str::to_string).collect();
    if segs.is_empty() { return Ok(allowed.to_vec()) }
    let mut out: Vec<String> = Vec::new();
    for s in segs {
        if out.iter().any(|x| x == &s) { continue; }
        if allowed.iter().any(|a| a == &s) || space_sharing(&mem_db(), &s) == "shared" {
            out.push(s);
        } else {
            return Err(format!("空间 {s} 不在该身份可访问范围"));
        }
    }
    Ok(out)
}

/// （，G6 同型）：users key 更新护栏判定——存量值为 kc: 引用且本进程解析为空
/// 即阻断（真缺失/空明文/非 kc: 形态不在此域，走原逻辑）。与 cli_token 的 G6 护栏
/// （auth_cli_token_ensure_at / auth_cli_token_reset_at）同语义：不可读≠未配置，
/// 读不到的生产凭据不该被改写或轮换。
fn user_key_update_blocked(stored: &str, resolved: &str) -> bool {
    stored.starts_with("kc:") && resolved.is_empty()
}

/// users CRUD 核心（路径版可测）：upsert（新建生成 key；regenerate_key 换新）
pub(crate) fn remote_users_upsert_at(path: &str, body: &serde_json::Value, now: &str) -> Result<serde_json::Value, String> {
    let name = body["name"].as_str().unwrap_or_default().trim().to_string();
    if name.is_empty() || name.len() > 32
        || !name.chars().all(|c| c.is_alphanumeric() || c == '-' || c == '_' || c == '·' || ('\u{4e00}'..='\u{9fff}').contains(&c)) {
        return Err("name 须为 1~32 位字母数字/中文/-/_/·".into());
    }
    if name == "owner" { return Err("owner 为保留名".into()); }
    let role = body["role"].as_str().unwrap_or("viewer").trim().to_string();
    if !["owner", "editor", "viewer"].contains(&role.as_str()) { return Err("role 须为 owner/editor/viewer".into()); }
    let spaces: Vec<String> = body["spaces"].as_array().map(|xs| xs.iter()
        .filter_map(|v| v.as_str()).map(str::to_string).collect()).unwrap_or_default();
    if spaces.is_empty() { return Err("spaces 至少授权一个空间".into()); }
    let mode = body["retrieval_mode"].as_str().unwrap_or("merged");
    if !["merged", "personal"].contains(&mode) { return Err("retrieval_mode 须为 merged/personal".into()); }
    let mut cfg = ensure_remote_access_at(path);
    let users = cfg["users"].as_object().cloned().unwrap_or_default();
    let existed = users.get(&name).cloned();
    let is_new = existed.is_none();
    let existing_key = existed.as_ref().and_then(|e| e["key"].as_str()).map(str::to_string);
    let resolved_existing = existing_key.as_deref().map(secret_resolve);
    // （，G6 同型护栏）：存量 key 为 kc: 引用且本进程解析为空（钥匙串不可读：
    // 隔离域/ACL 拒绝/条目丢失）→ 拒绝本次 upsert（更新与 regenerate 轮换同拒——
    // 盲轮换读不到的生产凭据即 G6 reset 语义）。修复前：更新分支 unwrap_or_default
    // 得空串，两次 secret_store 把空串落回 remote_access.json（该身份永久失效，
    // key_masked:"***" 掩盖空值）。非 kc: 明文路径不受影响（明文恒可解析）。
    if let (Some(k), Some(r)) = (existing_key.as_deref(), resolved_existing.as_deref()) {
        if user_key_update_blocked(k, r) {
            return Err(format!(
                "身份 {name} 的 key 钥匙串引用 {k} 本进程不可读——拒绝更新/轮换（防空串落库静默清空身份，M6/G6 同型）；\
                 请在可读钥匙串的进程操作，或确认引用指向的真实账户"));
        }
    }
    let (key, key_ref) = if is_new || body["regenerate_key"].as_bool() == Some(true) {
        let k = gen_remote_key();
        let r = secret_store(&format!("user.{name}"), &k);
        (k, Some(r))
    } else { (resolved_existing.unwrap_or_default(), None) };
    let key_ref = key_ref.unwrap_or_else(|| secret_store(&format!("user.{name}"), &key));
    let key_ref = if key_ref.starts_with("kc:") { key_ref } else { secret_store(&format!("user.{name}"), &key) };
    let entry = serde_json::json!({"enabled": body["enabled"].as_bool().unwrap_or(true),
        "role": role, "spaces": spaces, "retrieval_mode": mode,
        "key": key_ref, "key_created_at": now,
        "created_at": existed.and_then(|e| e["created_at"].as_str().map(String::from)).unwrap_or_else(|| now.to_string())});
    cfg["users"][&name] = entry;
    save_remote_access_at(path, &cfg)?;
    audit("remote.users.upsert", &name, &format!("role={role} spaces={}", spaces.join(",")));
    Ok(serde_json::json!({"ok": true, "name": name, "key_masked": mask_key(&key), "created": is_new}))
}

pub(crate) fn remote_users_delete_at(path: &str, name: &str) -> Result<serde_json::Value, String> {
    let mut cfg = ensure_remote_access_at(path);
    let removed = cfg["users"].as_object_mut().and_then(|m| m.remove(name));
    let had = removed.is_some();
    if !had { return Err("身份不存在".into()); }
    if let Some(ent) = removed.and_then(|e| e["key"].as_str().map(str::to_string)) {
        let acc = ent.strip_prefix("kc:").unwrap_or("").to_string();
        if !acc.is_empty() { kc_delete(&acc); }
    }
    save_remote_access_at(path, &cfg)?;
    audit("remote.users.delete", name, "");
    Ok(serde_json::json!({"ok": true}))
}

/// 写检查（drafts）：observed 仅 owner 可写；其余须空间授权（gate 已挡 viewer）——默认 strict 防误写。
pub(crate) fn write_allowed(conn: &Connection, p: &RemotePrincipal, space: &str) -> Result<(), String> {
    spaces_ensure_sharing(conn);
    if space_sharing(conn, space) == "observed" && p.role != "owner" {
        return Err("observed 空间只读，不可写入".into());
    }
    if !remote_allow_space(p, space) { return Err("space access denied".into()); }
    Ok(())
}

pub(crate) fn remote_rate_limit(p: &RemotePrincipal) -> Result<(u32, u32), ()> {
    let limit = std::env::var("ST_REMOTE_RATE_PER_MIN").ok()
        .and_then(|v| v.parse::<u32>().ok()).unwrap_or(60).clamp(1, 10_000);
    let minute = chrono::Utc::now().timestamp() / 60;
    let mut rates = REMOTE_RATE.get_or_init(Default::default).lock().unwrap();
    // 每次只保留本分钟记录，避免长时间运行后无界增长。
    rates.retain(|_, (bucket, _)| *bucket == minute);
    let entry = rates.entry(p.user.clone()).or_insert((minute, 0));
    entry.1 += 1;
    if entry.1 > limit { return Err(()); }
    Ok((limit, limit - entry.1))
}

pub(crate) fn remote_audit(user: &str, action: &str, target: &str, outcome: &str) {
    let conn = mem_db();
    if conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS audit_log(
           id INTEGER PRIMARY KEY AUTOINCREMENT, ts TEXT, user TEXT,
           action TEXT, target_id TEXT, details TEXT);"
    ).is_ok() {
        let details = serde_json::json!({"channel":"remote-api","outcome":outcome}).to_string();
        let _ = conn.execute(
            "INSERT INTO audit_log(ts,user,action,target_id,details) VALUES(datetime('now'),?,?,?,?)",
            rusqlite::params![user, action, target, details]);
    }
}

// ═══ LOG-AUDIT L2：操作审计统一入口 ═══
// 写 memory.db 的 audit_log（与 /api/audit_log 同源同表，不改既有 8 个写入点）。
// user='app'=本地应用操作；details 只存 id+标题等短摘要，禁止存正文全文/任何密钥。

/// HTTP/CLI 写路径用（自动开 mem_db 连接）
pub(crate) fn audit(action: &str, target_id: &str, details: &str) {
    audit_on(&mem_db(), "app", action, target_id, details);
}

/// 核心写路径已有 conn 时复用（rules_add_on/views_*/rule_outcome_record 等 *_on 系列）
pub(crate) fn audit_on(conn: &Connection, user: &str, action: &str, target_id: &str, details: &str) {
    let _ = conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS audit_log(id INTEGER PRIMARY KEY AUTOINCREMENT,
           ts TEXT, user TEXT, action TEXT, target_id TEXT, details TEXT);");
    let _ = conn.execute(
        "INSERT INTO audit_log(ts,user,action,target_id,details) VALUES(datetime('now'),?,?,?,?)",
        rusqlite::params![user, action, target_id, details]);
}

// ── Token 总量控制（全任务，对标旧版）：24h/7d/30d 三层滚动窗口 ──
// 计量=usage.db llm_usage 的 tokens_in+tokens_out 全量（本地模型零成本不计）；
// 闸门挂 llm_chat_with——所有云调用必经，interactive/automatic/wiki 生成/自动化全覆盖。
pub(crate) const TOKEN_LIMIT_DEFAULTS: (u64, u64, u64) = (6_000_000, 12_000_000, 20_000_000);

pub(crate) fn token_limits() -> (u64, u64, u64) {
    let v = read_config()["token_limits"].clone();
    let pick = |k: &str, d: u64| v[k].as_u64().filter(|n| *n > 0).unwrap_or(d);
    (pick("day", TOKEN_LIMIT_DEFAULTS.0),
     pick("week", TOKEN_LIMIT_DEFAULTS.1),
     pick("month", TOKEN_LIMIT_DEFAULTS.2))
}

// ── token→金额换算（对标旧版 0.10.85「按金额显示后台花费」）──
// config.json token_price_per_m = 每百万 token 人民币单价；0/缺失/非法回落默认。
pub(crate) const TOKEN_PRICE_PER_M_DEFAULT: f64 = 8.0;

/// 纯读取：从 config 值解析单价（0/缺失/负数回落默认 8.0）——独立成函数便于单测
pub(crate) fn token_price_per_m(cfg: &serde_json::Value) -> f64 {
    cfg["token_price_per_m"].as_f64().filter(|p| *p > 0.0)
        .unwrap_or(TOKEN_PRICE_PER_M_DEFAULT)
}

/// 纯换算：窗口已用 token → 人民币金额（used/1e6×单价，四舍五入保留 2 位小数）
pub(crate) fn token_cost_cny(used: u64, price_per_m: f64) -> f64 {
    (used as f64 / 1_000_000.0 * price_per_m * 100.0).round() / 100.0
}

/// 滚动窗口内已用 token（ts 为 ISO+00:00 定长格式，字符串比较即时间比较）
pub(crate) fn token_window_used(hours: i64) -> u64 {
    let cutoff = (chrono::Utc::now() - chrono::Duration::hours(hours))
        .format("%Y-%m-%dT%H:%M:%S+00:00").to_string();
    Connection::open(kernel_db()).ok().and_then(|c| c
        .query_row("SELECT COALESCE(SUM(tokens_in+tokens_out),0) FROM llm_usage WHERE ts >= ?1",
            rusqlite::params![cutoff], |r| r.get::<_, i64>(0)).ok())
        .unwrap_or(0) as u64
}

/// 纯判定：任一窗口触顶即拦截（返回原因）；窗口从小到大检查，报最先命中的
pub(crate) fn token_budget_verdict(day: (u64, u64), week: (u64, u64), month: (u64, u64)) -> Option<String> {
    for (name, (used, cap)) in [("24 小时", day), ("7 天", week), ("30 天", month)] {
        if used >= cap {
            return Some(format!("{name} token 上限已触顶（已用 {used}/{cap}），窗口滚动后自动恢复"));
        }
    }
    None
}

/// token 预算恢复时间估算（秒）——被拦窗口里最早滚出足够旧用量的时刻。
/// 遍历窗口内按时间升序的用量行，累计 freed ≥ 需释放量（used-cap+1）那行 ts + 窗口长即恢复点。
pub(crate) fn token_retry_after_secs() -> Option<u64> {
    let conn = Connection::open(kernel_db()).ok()?;
    let (dc, wc, mc) = token_limits();
    let mut best: Option<u64> = None;
    for (hours, cap) in [(24i64, dc), (24 * 7, wc), (24 * 30, mc)] {
        let used = token_window_used(hours);
        if used < cap { continue; }
        let cutoff = (chrono::Utc::now() - chrono::Duration::hours(hours))
            .format("%Y-%m-%dT%H:%M:%S+00:00").to_string();
        let need_free = (used - cap + 1) as i64;
        let mut freed: i64 = 0;
        let mut hit: Option<String> = None;
        if let Ok(mut st) = conn.prepare(
            "SELECT ts, tokens_in+tokens_out FROM llm_usage WHERE ts >= ?1 ORDER BY ts ASC") {
            if let Ok(rows) = st.query_map(rusqlite::params![cutoff], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)) }) {
                for (ts, tok) in rows.flatten() {
                    freed += tok;
                    if freed >= need_free { hit = Some(ts); break; }
                }
            }
        }
        let secs = match hit.as_deref()
            .and_then(|ts| chrono::DateTime::parse_from_rfc3339(ts).ok()) {
            Some(t) => ((t + chrono::Duration::hours(hours)).with_timezone(&chrono::Utc)
                - chrono::Utc::now()).num_seconds().max(60) as u64,
            None => 3_600,   // 算不出精确点（如空表异常）给 1h 兜底
        };
        best = Some(best.map_or(secs, |b: u64| b.min(secs)));
    }
    best
}

pub(crate) fn token_budget_check() -> Result<(), String> {
    let (d, w, m) = token_limits();
    token_budget_verdict(
        (token_window_used(24), d),
        (token_window_used(24 * 7), w),
        (token_window_used(24 * 30), m),
    ).map_or(Ok(()), Err)
}

/// token 总量状态（三窗口用量/上限/占比 + 当前是否拦截）
pub(crate) async fn token_budget_api() -> Json<serde_json::Value> {
    let (d, w, m) = token_limits();
    let (du, wu, mu) = (token_window_used(24), token_window_used(24 * 7), token_window_used(24 * 30));
    let price = token_price_per_m(&read_config());
    Json(serde_json::json!({
        "ok": true,
        "price_cny_per_m": price,
        "automatic_day": {
            "label": "自动化通道（crystal/agent/后台任务）当日总耗",
            "cap": automatic_daily_cap(), "used": automatic_day_used(),
            "blocked": automatic_daily_verdict(automatic_daily_cap(), automatic_day_used()),
        },
        "windows": {
            "day":   {"label": "24 小时", "cap": d, "used": du, "pct": if d > 0 { du * 100 / d } else { 100 }, "hours": 24, "cost_cny": token_cost_cny(du, price)},
            "week":  {"label": "7 天",    "cap": w, "used": wu, "pct": if w > 0 { wu * 100 / w } else { 100 }, "hours": 168, "cost_cny": token_cost_cny(wu, price)},
            "month": {"label": "30 天",   "cap": m, "used": mu, "pct": if m > 0 { mu * 100 / m } else { 100 }, "hours": 720, "cost_cny": token_cost_cny(mu, price)},
        },
        "blocked": token_budget_check().err(),
        "retry_after_secs": token_retry_after_secs(),
        "note": "所有云 LLM 调用统一计量与拦截（本地模型不计）；上限在 config.json token_limits 配置，窗口滚动自动恢复；金额=用量/百万×token_price_per_m 估算",
    }))
}

/// M1-：LLM 日预算（调用次数硬顶）——只管云通道（真金成本），本地路由不设限。
/// 从 serve 嵌套作用域提升到文件级：serve 外的同步调用方（llm_chat_as 等）
/// 也要过次数闸（审计 E3），嵌套 fn 对外不可见。
/// 上限来源：ST_LLM_DAILY_BUDGET 环境变量 > data/budget.json llm_calls_per_day > 默认 600
pub(crate) fn llm_budget_cap() -> u64 {
    if let Ok(v) = std::env::var("ST_LLM_DAILY_BUDGET") {
        if let Ok(n) = v.trim().parse::<u64>() { return n; }
    }
    std::fs::read_to_string(data_file("budget.json")).ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(t.trim()).ok())
        .and_then(|v| v["llm_calls_per_day"].as_u64())
        .unwrap_or(600)
}

/// 今日已用云 LLM 调用次数（llm_usage 全量按 UTC 日计数——失控熔断管总闸，不分 purpose）
pub(crate) fn llm_day_calls() -> u64 {
    let day = chrono::Utc::now().format("%Y-%m-%d").to_string();
    Connection::open(kernel_db()).ok().and_then(|c| c
        .query_row("SELECT COUNT(*) FROM llm_usage WHERE ts LIKE ?1",
            rusqlite::params![format!("{day}%")], |r| r.get::<_, i64>(0)).ok())
        .unwrap_or(0) as u64
}

/// ═══ ：自动化通道日预算（crystal/agent/全部后台任务共享一个 token 总池）═══
/// 上限来源：ST_AUTOMATIC_DAILY_TOKENS 环境变量 > config.json automatic_daily_tokens
/// > 默认 300k（当前自动通道日均 ~10k、crystal 大日 ~40k，7 倍余量只熔断不误伤）。
/// 0 = 不设限。口径：llm_usage channel='automatic' 按 UTC 日历日汇总（与次数闸同款），
/// 入账侧 record_rust_llm_usage 经 NATIVE_AUTOMATION_CONTEXT 归因，队列任务与 agent
/// run 全覆盖。Enforcement 在 llm_chat_as 同步路径（三类任务实际调用面）。
pub(crate) const AUTOMATIC_DAILY_TOKENS_DEFAULT: u64 = 300_000;

pub(crate) fn automatic_daily_cap() -> u64 {
    if let Ok(v) = std::env::var("ST_AUTOMATIC_DAILY_TOKENS") {
        if let Ok(n) = v.trim().parse::<u64>() { return n; }
    }
    read_config()["automatic_daily_tokens"].as_u64()
        .unwrap_or(AUTOMATIC_DAILY_TOKENS_DEFAULT)
}

/// 今日自动化通道已耗 tokens（UTC 日历日；打不开库按 0——闸宁松勿死锁后台）
pub(crate) fn automatic_day_used() -> u64 {
    let day = chrono::Utc::now().format("%Y-%m-%d").to_string();
    Connection::open(kernel_db()).ok().and_then(|c| c
        .query_row("SELECT COALESCE(SUM(tokens_in+tokens_out),0) FROM llm_usage WHERE channel='automatic' AND ts LIKE ?1",
            rusqlite::params![format!("{day}%")], |r| r.get::<_, i64>(0)).ok())
        .unwrap_or(0) as u64
}

/// 纯判定：自动化通道日池是否触顶（独立成函数便于单测）
pub(crate) fn automatic_daily_verdict(cap: u64, used: u64) -> Option<String> {
    if cap > 0 && used >= cap {
        Some(format!("自动化通道日预算已触顶（{used}/{cap} tokens，含 crystal/agent/后台任务总耗），次日恢复"))
    } else { None }
}

/// ═══ ：graph_insight 结果缓存（云 LLM 慢调用实测 ~12s，GET 无缓存不可接受）═══
/// 键=请求参数集内容哈希（当前 GET 无参=单键；端点后续参数化即自动分键）；
/// TTL 10min（对齐 原节流口径）；容量上限超限先清扫过期、再按写入序逐出最旧
/// （auth_fail_limiter 同款 Mutex<HashMap> 风格）。命中/过期/容量判定提炼为纯函数
/// （map+now 入参）便于单测，serve 内 handler 只做接线。
pub(crate) const INSIGHT_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(600);
pub(crate) const INSIGHT_CACHE_CAP: usize = 32;

pub(crate) type InsightCacheMap = std::collections::HashMap<u64, (std::time::Instant, serde_json::Value)>;

pub(crate) fn insight_cache() -> &'static std::sync::Mutex<InsightCacheMap> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<InsightCacheMap>> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

/// 请求参数集 → 缓存键（内容哈希；只求进程内一致，不要求跨版本稳定）
pub(crate) fn insight_cache_key(params: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::hash::DefaultHasher::new();
    params.hash(&mut h);
    h.finish()
}

/// 命中判定：存在且未过期返回副本；过期条目顺带清除（惰性过期，免后台清扫线程）
pub(crate) fn insight_cache_lookup(map: &mut InsightCacheMap, key: u64, now: std::time::Instant) -> Option<serde_json::Value> {
    let fresh = matches!(map.get(&key), Some((at, _)) if now.duration_since(*at) < INSIGHT_CACHE_TTL);
    if fresh { return map.get(&key).map(|(_, v)| v.clone()); }
    map.remove(&key);
    None
}

/// 写入：先惰性清过期，再判容量——超限按写入序（Instant 单调）逐出最旧，上限内不放大
pub(crate) fn insight_cache_store(map: &mut InsightCacheMap, key: u64, v: serde_json::Value, now: std::time::Instant) {
    map.retain(|_, (at, _)| now.duration_since(*at) < INSIGHT_CACHE_TTL);
    if map.len() >= INSIGHT_CACHE_CAP && !map.contains_key(&key) {
        if let Some(oldest) = map.iter().min_by_key(|(_, (at, _))| *at).map(|(k, _)| *k) {
            map.remove(&oldest);
        }
    }
    map.insert(key, (now, v));
}

#[cfg(test)]
pub(crate) mod insight_cache_tests {
    use super::*;

    #[test]
    fn insight_cache_hit_within_ttl_and_lazy_expiry() {
        let mut map = InsightCacheMap::new();
        let t0 = std::time::Instant::now();
        insight_cache_store(&mut map, 1, serde_json::json!([{"a": 1}]), t0);
        assert_eq!(insight_cache_lookup(&mut map, 1, t0 + std::time::Duration::from_secs(599)),
                   Some(serde_json::json!([{"a": 1}])), "TTL 内命中");
        assert!(map.contains_key(&1), "命中不清条目");
        assert_eq!(insight_cache_lookup(&mut map, 1, t0 + std::time::Duration::from_secs(601)),
                   None, "过 TTL 不命中");
        assert!(!map.contains_key(&1), "过期条目须被惰性清除");
    }

    #[test]
    fn insight_cache_key_distinguishes_params() {
        assert_ne!(insight_cache_key(""), insight_cache_key("entity=x"), "异参异键");
        assert_eq!(insight_cache_key("entity=x"), insight_cache_key("entity=x"), "同参同键");
    }

    #[test]
    fn insight_cache_capacity_evicts_oldest_when_full_and_fresh() {
        let mut map = InsightCacheMap::new();
        let t0 = std::time::Instant::now();
        for i in 0..INSIGHT_CACHE_CAP {
            insight_cache_store(&mut map, i as u64, serde_json::json!(i),
                                t0 + std::time::Duration::from_secs(i as u64));
        }
        assert_eq!(map.len(), INSIGHT_CACHE_CAP);
        // +31s 时键 0..31 全在 TTL 内（无过期可清）→ 逐出写入序最旧（键 0）
        insight_cache_store(&mut map, 999, serde_json::json!("new"),
                            t0 + std::time::Duration::from_secs(31));
        assert_eq!(map.len(), INSIGHT_CACHE_CAP, "容量上限不放大");
        assert!(!map.contains_key(&0), "最旧条目先逐出");
        assert!(map.contains_key(&999));
    }

    #[test]
    fn insight_cache_expiry_sweep_precedes_eviction() {
        let mut map = InsightCacheMap::new();
        let t0 = std::time::Instant::now();
        for i in 0..INSIGHT_CACHE_CAP {
            insight_cache_store(&mut map, i as u64, serde_json::json!(i),
                                t0 + std::time::Duration::from_secs(i as u64));
        }
        // 999 写于 +500s（+1100s 才过期）：+700s 时仍新鲜，而键 0..31 至 +631s 全过期
        insight_cache_store(&mut map, 999, serde_json::json!("fresh"),
                            t0 + std::time::Duration::from_secs(500));
        insight_cache_store(&mut map, 1000, serde_json::json!("sweep"),
                            t0 + std::time::Duration::from_secs(700));
        assert!(map.contains_key(&1000));
        assert!(map.contains_key(&999), "仍新鲜的条目不被清扫/逐出（清扫优先于逐出）");
        assert!(!map.contains_key(&1), "过期条目被清扫让位");
        assert!(map.len() <= INSIGHT_CACHE_CAP);
    }
}

// ═══ 随处访问（Access Anywhere）：远程访问密钥层 + cloudflared 隧道管理 ═══
// 安全设计（对标前身系统 Access Anywhere，判定规则不可偏离）：
// 外部流量 = 带 cf-connecting-ip（cloudflared 转发必带）或 x-shutong-remote=1，
// 或来源非回环；必须持访问密钥（header x-shutong-key / ?key= 二选一； 已删
// cookie shutong_key 通道——服务端无法判定 cookie SameSite，UI 实际只用 header）。
// 豁免 = 无 CF 头且来源回环（本机零变化）。不能用「来源=127.0.0.1」豁免隧道流量——
// cloudflared 在本机运行，其转发请求源 IP 也是回环，必须以 CF 头存在与否为准。
// /api/v2/remote/* 管理端点：无凭据流量仅允许无 CF 头的回环请求； 定案后
// root 会话/CLI 机器令牌凭据全放行（含经隧道远程，见 remote_auth_mw 的 Session|Cli
// 分支）——「远程不可改隧道配置」仅对无凭据流量成立（M8 口径修直）。
// 密钥 32B 随机 base64url，存 data/remote_access.json（0600）；日志只出前 6 位掩码。

/// cloudflared 版本 pin（官方 release 资产实测 SHA256；更新版本须同步换算）
pub(crate) const CLOUDFLARED_VERSION: &str = "2026.9.1";
pub(crate) const CLOUDFLARED_TGZ_URL: &str =
    "https://github.com/cloudflare/cloudflared/releases/download/2026.9.1/cloudflared-darwin-arm64.tgz";
pub(crate) const CLOUDFLARED_TGZ_SHA256: &str = "c27ab8fd0aa489449e3d201eb02f957ef460a13b613662928b1b23394bf1bcfe";

pub(crate) const REMOTE_MGMT_PREFIX: &str = "/api/v2/remote/";

// 一次性配对链接（对标前身系统登录链接）：本机生成、单次使用的 token，
// 远程设备打开链接即兑换出真访问密钥；轮换密钥即全部作废。
// 生成端点与管理端点同级（remote_auth_mw 强制仅本机）；兑换端点是引导入口，
// 与 /ui 同区免密钥（middleware 豁免），handler 内自带按来源限频。
pub(crate) const REMOTE_PAIR_GENERATE_PATH: &str = "/api/v2/remote_pair";
pub(crate) const REMOTE_PAIR_REDEEM_PATH: &str = "/api/v2/remote_pair/redeem";
/// 配对令牌时效：600 秒（10 分钟）。owner 配对转发流程实测（生成→聊天工具
/// 转发→远程设备粘贴打开）为分钟级，60 秒内完不成兑换——链接「永远失效」。安全面不实质
/// 削弱：token 仍为 256bit 随机（64 hex）+单次消费+兑换限频 10 次/60s。
pub(crate) const PAIR_TOKEN_TTL_SECS: u64 = 600;
/// 未兑换配对令牌留存上限：TTL 拉长到 600 秒后，窗口内连续生成（多身份批量配对/重试）
/// 变常见，5 条会让时效内的生效链接被挤旧直接作废——放宽到 8 留余量；条目仅 64hex 落
/// remote_access.json，存储成本可忽略，安全属性（熵/单次消费/限频）不变。
pub(crate) const PAIR_TOKEN_MAX: usize = 8;
/// 生成端点响应的时效提示文案：随 TTL=600 讲「10 分钟」并点明
/// 「需在目标设备完成兑换」——owner 配对转发流程分钟级，60 秒版提示随 TTL 一并废止。
pub(crate) const PAIR_GENERATE_NOTE: &str =
    "配对链接 10 分钟内有效且仅可使用一次，需在目标设备完成兑换；轮换访问密钥后自动作废";

pub(crate) fn remote_access_path() -> String {
    data_file("remote_access.json")
}

/// base64url 无填充（无 base64 crate：手撸标准表，32B → 43 字符）
pub(crate) fn b64url_encode(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        if chunk.len() > 1 { out.push(T[(n >> 6) as usize & 63] as char); }
        if chunk.len() > 2 { out.push(T[n as usize & 63] as char); }
    }
    out
}

/// 32 字节 /dev/urandom → base64url（与 uuid_v4 同款随机源，无新依赖）。
/// LR-1：首字符保证字母数字——b64url 字母表含 '-'/'_'
/// （索引 62/63），首字符取自首字节高 6 bit，可能落 '-'（实测签出 -eiw… 形态）；
/// 本函数产出机器 cli_token/会话令牌/remote_access 密钥/配对令牌，首 '-'
/// 在 `--key <值>` 类旗标传参时会被吞。长度 43 与 b64url 形态不变；
/// 校验侧零改动（存量无前缀/含 '-' 令牌继续有效）。
pub(crate) fn gen_remote_key() -> String {
    remote_key_from(read_urandom_32)
}

/// 32 字节 OS 随机源读数（抽独立函数：LR-1 随机源注入测试接缝；函数名保留
/// read_urandom_32 历史口径——原实现裸读 /dev/urandom，Windows 无此设备）。
/// 改 getrandom 跨平台（macOS 同为系统 CSPRNG，32 字节均匀分布语义不变）
fn read_urandom_32() -> [u8; 32] {
    let mut b = [0u8; 32];
    getrandom::fill(&mut b).expect("OS 随机源");
    b
}

/// 随机源可注入版：首字符落 '-'/'_'（首字节高 6 bit 为 62/63，概率 8/256≈3%）
/// 则整体重掷直至字母数字开头（期望 ~1.03 轮），43 字符 b64url 形态不变。
fn remote_key_from(mut draw: impl FnMut() -> [u8; 32]) -> String {
    loop {
        let s = b64url_encode(&draw());
        if s.as_bytes().first().map_or(false, |&c| c.is_ascii_alphanumeric()) {
            return s;
        }
    }
}

/// 日志/审计专用掩码：只出前 6 位（密钥/token 全文绝不落日志）
pub(crate) fn mask_key(k: &str) -> String {
    format!("{}***", k.chars().take(6).collect::<String>())
}

/// 恒时比较（先各过一遍 SHA256 再逐字节异或折叠，避免时序侧信道）
pub(crate) fn key_matches(provided: &str, stored: &str) -> bool {
    use sha2::{Digest, Sha256};
    let (a, b) = (Sha256::digest(provided.as_bytes()), Sha256::digest(stored.as_bytes()));
    a.iter().zip(b.iter()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

pub(crate) fn load_remote_access() -> Option<serde_json::Value> {
    load_remote_access_at(&remote_access_path())
}

/// 路径入参版可测（免 ST_HOME 并行竞态，同 settings_restore_file 惯例）
pub(crate) fn load_remote_access_at(path: &str) -> Option<serde_json::Value> {
    let t = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&t).ok()
}

/// 写 remote_access.json：先建文件即置 0600 再落内容（防半程窗口过权）
pub(crate) fn save_remote_access(v: &serde_json::Value) -> Result<(), String> {
    save_remote_access_at(&remote_access_path(), v)
}

pub(crate) fn save_remote_access_at(path: &str, v: &serde_json::Value) -> Result<(), String> {
    // 并发刷新会话时必须串行化读改写。
    if let Some(dir) = Path::new(path).parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let tmp = format!("{path}.tmp-{}", uuid_v4());
    std::fs::write(&tmp, serde_json::to_string_pretty(v).unwrap_or_default())
        .map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| e.to_string())?;
    }
    std::fs::rename(&tmp, path).map_err(|e| e.to_string())
}

/// 首次使用自动生成：文件缺失/无 key 即生成并落盘（0600）；已存在但权限过宽则收紧
pub(crate) fn ensure_remote_access() -> serde_json::Value {
    ensure_remote_access_at(&remote_access_path())
}

pub(crate) fn ensure_remote_access_at(path: &str) -> serde_json::Value {
    if let Some(v) = load_remote_access_at(path) {
        if v["key"].as_str().map(|k| !k.is_empty()).unwrap_or(false) {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if let Ok(md) = std::fs::metadata(path) {
                    if md.permissions().mode() & 0o077 != 0 {
                        let _ = std::fs::set_permissions(path,
                            std::fs::Permissions::from_mode(0o600));
                        log_event("warn", "remote", "remote_access.json 权限过宽，已收紧为 0600");
                    }
                }
            }
            return v;
        }
    }
    let key = gen_remote_key();
    let v = serde_json::json!({
        "key": key, "created_at": chrono::Local::now().to_rfc3339(), "enabled": true });
    match save_remote_access_at(path, &v) {
        Ok(_) => log_event("info", "remote",
            &format!("已生成远程访问密钥 {}（0600 落盘，默认启用）", mask_key(&key))),
        Err(e) => log_event("warn", "remote", &format!("remote_access.json 写入失败: {e}")),
    }
    v
}

/// 轮换密钥（同步核心，供端点与测试复用）：换 key、刷新 created_at，日志只出掩码
pub(crate) fn rotate_remote_key() -> Result<String, String> {
    rotate_remote_key_at(&remote_access_path())
}

pub(crate) fn rotate_remote_key_at(path: &str) -> Result<String, String> {
    let mut v = ensure_remote_access_at(path);
    let old_masked = mask_key(&secret_resolve(v["key"].as_str().unwrap_or_default()));
    let nk = gen_remote_key();
    v["key"] = serde_json::Value::String(secret_store("master", &nk));
    v["created_at"] = serde_json::Value::String(chrono::Local::now().to_rfc3339());
    v["pair_tokens"] = serde_json::Value::Array(vec![]); // 轮换即失效：未兑换的配对链接全部作废
    save_remote_access_at(path, &v)?;
    audit("remote.key_rotate", &mask_key(&nk), &format!("old={old_masked}"));
    log_event("info", "remote", &format!("远程访问密钥已轮换 {old_masked} → {}", mask_key(&nk)));
    Ok(nk)
}

/// middleware 判定核心（纯函数，判定矩阵测试覆盖）。
/// 管理端点：无 CF 头 + 回环才放行；其余流量：豁免=无 CF 头且回环，外部一律验密钥。
pub(crate) fn remote_auth_decision(has_cf: bool, marker: bool, src_loopback: bool, host_ok: bool, path: &str,
    provided: Option<&str>, stored: Option<&str>, enabled: bool) -> RemoteAuthDecision {
    if path.starts_with(REMOTE_MGMT_PREFIX) || path == REMOTE_PAIR_GENERATE_PATH {
        return if !has_cf && src_loopback && host_ok { RemoteAuthDecision::Allow }
                else { RemoteAuthDecision::MgmtLocalOnly };
    }
    if !remote_is_external(has_cf, marker, src_loopback, host_ok) { return RemoteAuthDecision::Allow; }
    match stored {
        Some(k) if !k.is_empty() => {
            if !enabled { return RemoteAuthDecision::Disabled; }
            match provided {
                Some(p) if !p.is_empty() && key_matches(p, k) => RemoteAuthDecision::Allow,
                _ => RemoteAuthDecision::Unauthorized,
            }
        }
        _ => RemoteAuthDecision::Unauthorized,
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum RemoteAuthDecision {
    Allow,
    Unauthorized,   // 401 需要访问密钥（含未配置密钥时的外部流量）
    Disabled,       // 403 密钥已配置但 enabled=false
    MgmtLocalOnly,  // 403 管理端点非本机访问
}

/// 外部流量判定：CF 头 / 显式标记（x-shutong-remote=1）/ 非回环来源 / Host 非本机名
/// 任一命中——四个析取项，与下方实现逐项对应（L25 口径修直）
pub(crate) fn remote_is_external(has_cf: bool, marker: bool, src_loopback: bool, host_ok: bool) -> bool {
    has_cf || marker || !src_loopback || !host_ok
}


// ── 认证失败限频：滑动窗口按来源身份记账，防隧道上在线爆破密钥 ──
// 身份 = cf-connecting-ip（隧道流量恒有）否则来源 IP；只记「外部流量验密钥失败」；
// 超限后需鉴权的外部请求一律 429（正确密钥也拒——不给在线猜测窗口），本机回环不记账不受限。
pub(crate) const AUTH_FAIL_MAX: usize = 10;
pub(crate) const AUTH_FAIL_WINDOW_MS: u64 = 60_000;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum AuthRateOutcome { Allowed, Limited { retry_after_ms: u64 } }

/// 纯函数：先剪枝窗口外失败，再判定；record=true 且未超限时记一笔本次失败。
/// retry_after 距窗口收口至少 1s，避免 0 值抖动。
pub(crate) fn auth_rate_check(fails: &mut Vec<u64>, now: u64, max: usize, window_ms: u64, record: bool) -> AuthRateOutcome {
    fails.retain(|t| now.saturating_sub(*t) < window_ms);
    if fails.len() >= max {
        let retry_after_ms = window_ms.saturating_sub(now.saturating_sub(fails[0])).max(1_000);
        return AuthRateOutcome::Limited { retry_after_ms };
    }
    if record { fails.push(now); }
    AuthRateOutcome::Allowed
}

pub(crate) fn mono_millis() -> u64 {
    static T: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    T.get_or_init(std::time::Instant::now).elapsed().as_millis() as u64
}

pub(crate) fn auth_fail_limiter() -> &'static std::sync::Mutex<std::collections::HashMap<String, Vec<u64>>> {
    static T: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, Vec<u64>>>> =
        std::sync::OnceLock::new();
    T.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

/// middleware 用的组合操作：先查是否已被限（不记账），超限时兜底清扫过期身份防 map 无界增长。
pub(crate) fn auth_rate_probe(identity: &str) -> Option<u64> {
    let now = mono_millis();
    let mut map = auth_fail_limiter().lock().unwrap_or_else(|e| e.into_inner());
    if map.len() > 4096 {
        map.retain(|_, v| { v.retain(|t| now.saturating_sub(*t) < AUTH_FAIL_WINDOW_MS); !v.is_empty() });
    }
    let fails = map.entry(identity.to_string()).or_default();
    match auth_rate_check(fails, now, AUTH_FAIL_MAX, AUTH_FAIL_WINDOW_MS, false) {
        AuthRateOutcome::Limited { retry_after_ms } => Some(retry_after_ms),
        AuthRateOutcome::Allowed => None,
    }
}

/// 认证失败记账：入窗后返回是否恰好触及阈值（调用方借此只记一条日志防刷屏）。
pub(crate) fn auth_rate_record(identity: &str) -> bool {
    let now = mono_millis();
    let mut map = auth_fail_limiter().lock().unwrap_or_else(|e| e.into_inner());
    let fails = map.entry(identity.to_string()).or_default();
    if let AuthRateOutcome::Allowed = auth_rate_check(fails, now, AUTH_FAIL_MAX, AUTH_FAIL_WINDOW_MS, true) {
        fails.len() == AUTH_FAIL_MAX
    } else { false }
}

/// 认证成功后清账：偶发手误的用户不应背负失败历史。
pub(crate) fn auth_rate_clear(identity: &str) {
    auth_fail_limiter().lock().unwrap_or_else(|e| e.into_inner()).remove(identity);
}

/// 429 统一形态：Retry-After 秒数 + JSON 错误
pub(crate) fn auth_rate_limited_response(retry_after_ms: u64) -> axum::response::Response {
    use axum::response::IntoResponse;
    let mut resp = (axum::http::StatusCode::TOO_MANY_REQUESTS,
        axum::Json(serde_json::json!({"error": "认证失败次数过多，请稍后再试"}))).into_response();
    if let Ok(hv) = axum::http::HeaderValue::from_str(&format!("{}", retry_after_ms.div_ceil(1000))) {
        resp.headers_mut().insert(axum::http::header::RETRY_AFTER, hv);
    }
    resp
}

// ── 一次性配对链接：600 秒（10 分钟）有效 / 单次使用 / 轮换密钥即失效 ──
// 落 remote_access.json 的 pair_tokens 数组（0600 同文件，复用 save_remote_access_at）。
// 兑换失败文案：命中但超时效 →「已过期…请重新生成」（可操作，
// 防用户误以为还能重试）；其余失败（不存在/已被使用/开关关闭/密钥不可读）仍统一一句，
// 防状态探测。

/// 当前 Unix 秒（token 有效期判定用）
pub(crate) fn now_unix() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs()).unwrap_or(0)
}

/// 32B OS 随机源 → hex（与 gen_remote_key 同款随机源：走 read_urandom_32 同一接缝。
/// 原内联裸读 /dev/urandom 改接缝复用，跨平台且消重）
pub(crate) fn gen_pair_token() -> String {
    read_urandom_32().iter().map(|x| format!("{x:02x}")).collect()
}

/// Host 头白名单净化：只留 host/端口合法字符，异常一律回落 127.0.0.1（防头注入进配对 URL）
pub(crate) fn pair_host_sanitize(host: &str) -> String {
    let h = host.trim();
    if !h.is_empty() && h.len() <= 253
        && h.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | ':' | '-' | '[' | ']')) {
        h.to_string()
    } else { "127.0.0.1".to_string() }
}

/// 纯函数：清过期 → 追加新条目 → 超上限挤最旧（数组序=创建序，头删尾插）
pub(crate) fn pair_tokens_push(list: &mut Vec<serde_json::Value>, entry: serde_json::Value, now: u64, max: usize) {
    list.retain(|e| e["expires_at_unix"].as_u64().unwrap_or(0) > now);
    list.push(entry);
    while list.len() > max { list.remove(0); }
}

/// take 结果三分：命中（摘除条目）/ 命中但已过期 / 未命中。
/// 区分「已过期」与「不存在」供 redeem 出可操作文案——旧版 retain 先删过期项再找，
/// 两者不可分，过期链接也回「无效」，用户会误以为链接还能重试。
#[derive(Debug, PartialEq)]
pub(crate) enum PairTake {
    /// 命中且未过期：携带被摘除的条目（可能含 user 绑定，单次使用）
    Hit(serde_json::Value),
    /// 命中但超过时效（expires<=now）：条目同样摘除，调用方按「已过期」提示重新生成
    Expired,
    /// 未命中：不存在或已被使用
    Miss,
}

/// 纯函数：恒时比较找匹配条目 → 判时效 → 命中即摘除（单次使用）。
/// 改为先查后判（旧版 retain 先清过期，令「已过期」退化为「不存在」）；
/// 过期条目在命中时顺手摘除，档内卫生由 push 侧 retain 兜底。
pub(crate) fn pair_tokens_take(list: &mut Vec<serde_json::Value>, token: &str, now: u64) -> PairTake {
    let Some(pos) = list.iter().position(|e| {
        e["token"].as_str().map(|t| key_matches(t, token)).unwrap_or(false)
    }) else { return PairTake::Miss };
    if list[pos]["expires_at_unix"].as_u64().unwrap_or(0) <= now {
        list.remove(pos);
        return PairTake::Expired;
    }
    PairTake::Hit(list.remove(pos))
}

/// 生成一次性配对 token（同步核心，供端点与测试复用）：600 秒（10 分钟）有效，
/// 落盘并返回完整配对 URL。仅当随处访问开启（enabled）时可生成。
pub(crate) fn create_pair_token_at(path: &str, host: &str, now: u64, user: Option<&str>) -> Result<String, String> {
    let mut v = ensure_remote_access_at(path);
    if !v["enabled"].as_bool().unwrap_or(true) {
        return Err("随处访问未开启，请先开启后再生成配对链接".into());
    }
    // 可为指定访问身份发配对链接（兑换出该身份的 key 而非主 key）
    let user = match user.map(str::trim).filter(|u| !u.is_empty()) {
        Some(u) => {
            let ent = v["users"][u].as_object()
                .filter(|e| e["enabled"].as_bool() != Some(false));
            if ent.is_none() { return Err(format!("访问身份「{u}」不存在或已停用")); }
            Some(u.to_string())
        }
        None => None,
    };
    let token = gen_pair_token();
    let mut list: Vec<serde_json::Value> = v["pair_tokens"].as_array().cloned().unwrap_or_default();
    let mut entry = serde_json::json!({
        "token": token, "created_at_unix": now, "expires_at_unix": now + PAIR_TOKEN_TTL_SECS,
    });
    if let Some(u) = &user { entry["user"] = serde_json::json!(u); }
    pair_tokens_push(&mut list, entry, now, PAIR_TOKEN_MAX);
    v["pair_tokens"] = serde_json::Value::Array(list);
    save_remote_access_at(path, &v)?;
    log_event("info", "remote", &format!(
        "已生成一次性配对链接（{} 秒有效）token {}", PAIR_TOKEN_TTL_SECS, mask_key(&token)));
    // 配置了对外地址（反向代理/自有域名，public_url）→ 链接用 redeem 直开
    // 形态（浏览器打开即 JSON 兑换，/ui 不出公网）；未配置维持 App 客户端粘贴形态。
    Ok(match v["public_url"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
        Some(base) => format!("{}/api/v2/remote_pair/redeem?token={}",
            base.trim_end_matches('/'), token),
        None => format!("http://{}/ui?pair={}", pair_host_sanitize(host), token),
    })
}

/// 对外地址校验/规整——须 http(s) 绝对地址；空串=清除；去掉尾斜杠。
/// 纯函数可测；拒绝带查询/片段（配对链接会拼自己的 query）。
pub(crate) fn public_url_sanitize(raw: &str) -> Result<String, String> {
    let t = raw.trim();
    if t.is_empty() { return Ok(String::new()); }
    let no_frag = t.split('#').next().unwrap_or("");
    let no_query = no_frag.split('?').next().unwrap_or("");
    let has_scheme = no_query.starts_with("https://") || no_query.starts_with("http://");
    let host_part = no_query.trim_start_matches("https://").trim_start_matches("http://");
    let host_ok = !host_part.is_empty() && host_part.contains('.') && !host_part.contains(' ');
    if !has_scheme || !host_ok {
        return Err("对外地址须为 http(s):// 开头的完整域名（如 https://xxx.example.com，不带路径）".into());
    }
    Ok(no_query.trim_end_matches('/').to_string())
}

pub(crate) fn create_pair_token(host: &str, user: Option<&str>) -> Result<String, String> {
    create_pair_token_at(&remote_access_path(), host, now_unix(), user)
}

/// 兑换一次性配对 token（同步核心，供端点与测试复用）：匹配且未过期 → 返回当前访问密钥并
/// 立即删除（单次使用）。失败文案三分：命中但超时效 →「已过期（10 分钟时效），
/// 请重新生成」（owner 转发流程分钟级，过期是常态，须给可操作提示防误以为还能重试）；
/// 其余（不存在/已被使用/开关关闭/密钥缺失）→ 统一「无效或已被使用」（404 语义防状态探测）。
pub(crate) fn redeem_pair_token_at(path: &str, token: &str, now: u64) -> Result<String, String> {
    const FAIL: &str = "配对链接无效或已被使用";
    const EXPIRED: &str = "配对链接已过期（10 分钟时效），请重新生成";
    if token.is_empty() { return Err(FAIL.into()); }
    let mut v = load_remote_access_at(path).ok_or_else(|| FAIL.to_string())?;
    if !v["enabled"].as_bool().unwrap_or(true) { return Err(FAIL.into()); }
    if v["key"].as_str().map(|k| secret_resolve(k).is_empty()).unwrap_or(true) { return Err(FAIL.into()); }
    let mut list: Vec<serde_json::Value> = v["pair_tokens"].as_array().cloned().unwrap_or_default();
    let entry = match pair_tokens_take(&mut list, token, now) {
        PairTake::Hit(e) => e,
        PairTake::Expired => return Err(EXPIRED.into()),
        PairTake::Miss => return Err(FAIL.into()),
    };
    v["pair_tokens"] = serde_json::Value::Array(list);
    // 绑定身份的链接兑换该身份的 key（停用身份即时失效）
    // 修直：user 分支同样过 secret_resolve—— 密钥入库迁移后
    // remote_access.json 存 kc: 钥匙串引用，原样返回=远端拿到的是引用串而非
    // 密钥本体。
    let out_key = match entry["user"].as_str() {
        Some(u) => {
            let ent = v["users"][u].as_object().filter(|e| e["enabled"].as_bool() != Some(false));
            match ent.and_then(|e| e["key"].as_str()) {
                Some(k) => secret_resolve(k),
                None => return Err(FAIL.into()),
            }
        }
        None => secret_resolve(v["key"].as_str().unwrap_or_default()),
    };
    if out_key.is_empty() { return Err(FAIL.into()); }
    if let Err(e) = save_remote_access_at(path, &v) {
        log_event("warn", "remote", &format!("配对 token 消费落盘失败: {e}"));
        return Err(FAIL.into());
    }
    Ok(out_key)
}

// 兑换限频：10 次/60s 按来源（独立于认证失败记账，避免互相冲账）
pub(crate) const PAIR_REDEEM_MAX: usize = 10;
pub(crate) const PAIR_REDEEM_WINDOW_MS: u64 = 60_000;

pub(crate) fn pair_redeem_limiter() -> &'static std::sync::Mutex<std::collections::HashMap<String, Vec<u64>>> {
    static T: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, Vec<u64>>>> =
        std::sync::OnceLock::new();
    T.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

// ── 隧道期望态：随启停落盘 remote_access.json，kernel 重启后自动恢复 ──
// 期望态=「用户想要开」而非「当前在跑」：start 成功即置位，stop 即清除；网络抖动导致的
// 进程退出不清除（下次重启还会尝试）。quick 无需凭据，account 用同文件已落的 account_token。
pub(crate) fn remote_desired_parse(v: &serde_json::Value) -> (bool, String) {
    let desired = v["desired_running"].as_bool().unwrap_or(false);
    let mode = v["desired_mode"].as_str().unwrap_or("").trim().to_string();
    if desired && (mode == "quick" || mode == "account") { (true, mode) } else { (false, String::new()) }
}

pub(crate) fn remote_desired_get_at(path: &str) -> (bool, String) {
    load_remote_access_at(path).map(|v| remote_desired_parse(&v)).unwrap_or((false, String::new()))
}

pub(crate) fn remote_desired_set_at(path: &str, running: bool, mode: &str) {
    let mut v = ensure_remote_access_at(path);
    v["desired_running"] = serde_json::Value::Bool(running);
    v["desired_mode"] = serde_json::Value::String(if running { mode.to_string() } else { String::new() });
    if let Err(e) = save_remote_access_at(path, &v) {
        log_event("warn", "remote", &format!("隧道期望态落盘失败: {e}"));
    }
}

pub(crate) fn remote_desired_set(running: bool, mode: &str) {
    remote_desired_set_at(&remote_access_path(), running, mode)
}

/// 自启用 account token 取值：盘上值经 secrets_migrate 后是 `kc:` 钥匙串引用，
/// 必须过 secret_resolve 取真值再交给 cloudflared——否则 cloudflared 收到引用串，
/// 自启必 tunnel_token_invalid。明文形态原样通过（无钥匙串环境兼容）；
/// 解析为空（引用存在但钥匙串不可读）按缺失处理，不把引用串当 token 用。
fn remote_autostart_token(saved: &serde_json::Value) -> String {
    saved["account_token"].as_str()
        .map(secret_resolve)
        .unwrap_or_default()
        .trim().to_string()
}

/// kernel 启动后按期望态自动恢复隧道（后台线程调用；失败只记日志不重试，防抖动循环）。
pub(crate) fn remote_autostart_restore() {
    let (desired, mode) = remote_desired_get_at(&remote_access_path());
    if !desired { return; }
    let saved = ensure_remote_access();
    // 自启前兜底校验：无密钥的隧道开了也用不了（外部一律 401），明确跳过
    if saved["key"].as_str().map(|k| k.is_empty()).unwrap_or(true) {
        log_event("warn", "remote", "隧道自启跳过：访问密钥缺失（先在设置页生成密钥）");
        return;
    }
    let token = if mode == "account" {
        let t = remote_autostart_token(&saved);
        if t.is_empty() {
            log_event("warn", "remote", "隧道自启跳过：account 模式但 token 未落盘或钥匙串不可读");
            return;
        }
        t
    } else { String::new() };
    log_event("info", "remote", &format!("kernel 重启：按上次状态自动恢复隧道（mode={mode}）"));
    let bin = match resolve_cloudflared() {
        Ok(b) => b,
        Err(e) => { log_event("warn", "remote", &format!("隧道自启失败：cloudflared 就绪失败: {e}")); return; }
    };
    if let Err(e) = tunnel_spawn(&bin, &mode, &token, kernel_port(), None) {
        log_event("warn", "remote", &format!("隧道自启失败: {e}"));
    }
}

/// 二选一取密钥：header x-shutong-key → query ?key=
/// （：cookie shutong_key 通道已删——SameSite 属性不随请求传输、服务端无从
/// 判定，被动附带面与「凭据须显式出示」矛盾；UI 只用 localStorage+header，详见
/// remote_key_from_headers 注释）
pub(crate) fn extract_remote_key(headers: &axum::http::HeaderMap, uri: &axum::http::Uri) -> Option<String> {
    if let Some(v) = headers.get("x-shutong-key").and_then(|v| v.to_str().ok()) {
        let t = v.trim();
        if !t.is_empty() { return Some(t.to_string()); }
    }
    if let Some(q) = uri.query() {
        for pair in q.split('&') {
            if let Some(v) = pair.strip_prefix("key=") {
                let t = v.trim();
                if !t.is_empty() { return Some(t.to_string()); }
            }
        }
    }
    None
}

/// 401 统一形态：WWW-Authenticate: ShutongKey（UI 据此弹密钥输入）
pub(crate) fn remote_unauth_response() -> axum::response::Response {
    use axum::response::IntoResponse;
    let mut resp = (axum::http::StatusCode::UNAUTHORIZED,
        axum::Json(serde_json::json!({"error": "需要访问密钥"}))).into_response();
    if let Ok(hv) = axum::http::HeaderValue::from_str("ShutongKey") {
        resp.headers_mut().insert(axum::http::header::WWW_AUTHENTICATE, hv);
    }
    resp
}

/// 外部入口豁免：仅静态壳、/updater 分发通道、一次性配对兑换、初始化布尔探测及带限频的登录入口。
fn remote_external_entry_exempt(method: &axum::http::Method, path: &str) -> bool {
    use axum::http::Method;
    if *method == Method::GET {
        return path == "/"
            || path.starts_with("/ui")
            || path.starts_with("/updater")
            || path == "/remote"
            || path.starts_with("/remote/")
            || path == REMOTE_PAIR_REDEEM_PATH
            || path == "/api/auth/status";
    }
    *method == Method::POST && path == "/api/auth/login"
}

/// 全局安全门 middleware：本机回环不再免鉴权——非豁免面请求（含本机回环）
/// 都要过凭据链（读 auth.json / remote_access.json，见下方 auth_exempt 与 CredKind 分支，
/// L25 口径修直：旧注「回环零文件 IO」是 前口径）；仅豁免面的回环请求保持
/// 零文件 IO 直放；外部流量另走密钥矩阵（remote_auth_decision）。
pub(crate) async fn remote_auth_mw(
    axum::extract::ConnectInfo(addr): axum::extract::ConnectInfo<std::net::SocketAddr>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let has_cf = req.headers().contains_key("cf-connecting-ip");
    let marker = req.headers().get("x-shutong-remote").and_then(|v| v.to_str().ok()) == Some("1");
    let src_loopback = addr.ip().is_loopback();
    // rebinding 防御：回环源还须 Host 为本机名，恶意网页经 DNS rebinding 打 127.0.0.1 时
    // Host 是攻击者域名 → 按外部流量处理（要密钥）
    let host_ok = req.headers().get("host")
        .and_then(|v| v.to_str().ok())
        .map(|h| {
            let name = h.rsplit_once(':').map(|(n, _)| n).unwrap_or(h).trim_matches(|c| c == '[' || c == ']');
            matches!(name, "localhost" | "127.0.0.1" | "::1")
        }).unwrap_or(false);
    let path = req.uri().path();
    // ═══ 全链路鉴权：本地回环不再免鉴权 ═══
    // 豁免面：页面壳+静态 / updater 分发 / auth 入口 / 配对兑换 / remote-api（自带鉴权）
    let auth_exempt = path == "/" || path.starts_with("/ui") || path.starts_with("/updater")
        // 审计 A1-/：/api/auth/ 宽前缀豁免曾把 cli_token(reset 无凭据回显明文
        // 令牌=本地提权)、sessions 枚举、session_revoke(登出 DoS) 误包进免鉴权面——
        // 收窄为四个入口端点；password/cli_token/sessions 等走正常凭据链（Session/Cli/Master 放行）。
        || matches!(path, "/api/auth/status" | "/api/auth/init" | "/api/auth/login" | "/api/auth/logout")
        || path == REMOTE_PAIR_REDEEM_PATH
        || path.starts_with("/remote-api")
        // 审计 A1-（F-L2 定论）：client_log 前端上报裸 fetch 无凭据同源不带
        // x-shutong-key，不豁免则管道恒 401 静默失效——handler 自带 2s 限频+2000 字截断，豁免安全。
        || path == "/api/v2/client_log"
        // /remote 轻量只读面页面壳放行（与 /ui 同区；数据走 /remote-api 自带 gate）。
        // 全鉴权曾把页面壳一并拦死——裸 401 JSON，App 客户端模式身份面打不开。
        // 段级匹配而非宽前缀：防未来 /remote-admin 之类新路由静默继承豁免
        || path == "/remote" || path.starts_with("/remote/")
        || path == "/api/runtime" // App 壳兼容探测（仅 api_version，0.6.48 闸曾误拦致横幅误报）
        // 静态文档页本地放行（全鉴权后本地导航 /docs 只见 401 裸 JSON）；
        // 外部仍走下方密钥矩阵（保持 防内网信息经隧道泄露）
        || (path == "/docs" && !remote_is_external(has_cf, marker, src_loopback, host_ok));
    if !auth_exempt {
        if !auth_initialized_at(&auth_file()) {
            return (axum::http::StatusCode::FORBIDDEN,
                axum::Json(serde_json::json!({"error": "未初始化：请先在页面完成 root 账号初始化"}))).into_response();
        }
        // M1告警清理：原 1808 行 `let mut cred = CredKind:None` 初值
        // 经 unused_assignments 证明不可达（全部读点在本块内且后于本赋值）——声明下沉。
        let cred = resolve_credential(req.headers(), req.uri());
        match cred {
            CredKind::None => {
                // L9：/mcp POST 回环旧令牌宽限——轮换后嵌入静态令牌的集成
                // （Zcode 侧书童 MCP 等）全量 401；此处是第一道闸（middleware），放行
                // 后 mcp_http_api 内同判定二次把关并换当前机器令牌内部分发。安全边界
                // （红线）：只回环+只 prev 哈希比对+只 7 天窗口+仍须持有曾真实的密钥
                // 宽限≠免鉴权，「回环不免鉴权」总纪律不破；非 /mcp/非回环/
                // 窗口外/不匹配一律原 401。
                if path == "/mcp" && req.method() == axum::http::Method::POST
                    && addr.ip().is_loopback() {
                    let presented = req.headers().get("x-shutong-key").and_then(|v| v.to_str().ok())
                        .map(str::trim).filter(|v| !v.is_empty())
                        .or_else(|| req.headers().get(axum::http::header::AUTHORIZATION)
                            .and_then(|v| v.to_str().ok())
                            .and_then(|v| v.strip_prefix("Bearer ")).map(str::trim)
                            .filter(|v| !v.is_empty()))
                        .unwrap_or_default().to_string();
                    if retired_cli_token_grace_at(&auth_file(), &presented, now_unix() as i64) {
                        return next.run(req).await;
                    }
                }
                return (axum::http::StatusCode::UNAUTHORIZED,
                    axum::Json(serde_json::json!({"error": "需要鉴权（请登录或携带令牌）"}))).into_response();
            }
            CredKind::Identity => {
                // 远程薄客户端——身份 key 放行 /mcp 工具面（POST）。
                // GUI 完整面只读白名单——客户端模式下身份 key 进 /ui 全功能浏览
                //（写/管理仍拒；知识明细端点在 handler 层按身份空间收口，见 identity_scope_of）。
                if path == "/mcp" && req.method() == axum::http::Method::POST {
                    return next.run(req).await;
                }
                if identity_api_allowed(req.method(), path) {
                    return next.run(req).await;
                }
                return (axum::http::StatusCode::FORBIDDEN,
                    axum::Json(serde_json::json!({"error": "身份密钥为只读权限：写操作与管理面请用 owner 账号（或经 MCP 工具面）"}))).into_response();
            }
            // 会话/CLI/Bearer 已过全链路闸。
            // 产品语义定案（显式确认，撤销 ）：单用户产品——owner 从任何来源
            // 登录（Session）或持 CLI 令牌（Cli）即主机本尊，可直调一切接口，管理面（隧道启停/
            // 密钥轮换/身份 CRUD/配对生成）随已鉴权 owner 凭据开放，不再限本机。安全性依据：
            // 会话/CLI 凭据经 x-shutong-key 头显式出示（非 Cookie，无 CSRF 被动附带），登录
            // 限频/会话吊销/过期机制在位。仍拒：Bearer（仅 sync 语义）与身份 key（viewer 只读）。
            CredKind::Session | CredKind::Cli => {
                return next.run(req).await;
            }
            CredKind::Master | CredKind::BearerToken => {
                if path.starts_with(REMOTE_MGMT_PREFIX) && cred == CredKind::BearerToken {
                    return (axum::http::StatusCode::FORBIDDEN,
                        axum::Json(serde_json::json!({"error": "该令牌不可访问管理面"}))).into_response();
                }
                // /api/sync/* 成员设备远程同步——tokens.json Bearer 是该面专用凭据，
                // 但下方外部矩阵只认 x-shutong-key 通道（extract_remote_key 不解析
                // Authorization 头），外部 Bearer 一律 401，成员设备远程同步被整体架空。
                // 此处对 /api/sync/ 前缀放行 Bearer；空间收口留给 handler（sync_push/
                // pull/blob 的 sync_bearer_auth 逐请求读盘 + token_space_allowed，已在位）。
                if cred == CredKind::BearerToken && path.starts_with("/api/sync/") {
                    return next.run(req).await;
                }
                // 继续走外部语义判定（限频/矩阵照旧）
            }
        }
    }
    // 本机零变化快速路径（仅对外部语义未涉的 Master/无凭据豁免面保留）
    if !path.starts_with(REMOTE_MGMT_PREFIX)
        && !remote_is_external(has_cf, marker, src_loopback, host_ok) {
        return next.run(req).await;
    }
    // 页面壳与认证入口豁免：
    // 外部流量仅静态壳、/updater 分发通道、一次性配对兑换、初始化状态探测（仅布尔）与
    // root 登录入口（内含 per-user auth_rate 限频与审计）免访问密钥网关；/api/auth/init
    // 与 /docs、/skill.md 及所有业务 /api/* 一律受密钥/会话保护。
    if remote_external_entry_exempt(req.method(), path) {
        return next.run(req).await;
    }
    // 认证失败限频：只作用于外部流量，且——
    // ① 正确密钥永远放行（先验密钥后探针）：连错 10 次后输入正确密钥不被 429 锁死（合法凭证即身份证明）；
    // ② 只记「提供了错误密钥」的失败：远程设备首次打开页面时 UI 并发十余个无密钥 401 不计数
    // （旧口径把真设备锁进 429 窗口，密钥门都进不去——用户实测"所有菜单 Error: HTTP 429"）。
    // 429 不逐条记 remote 日志（http_log_mw 的 ≥400 通道已覆盖），触发/解除边界才有事件。
    let external = remote_is_external(has_cf, marker, src_loopback, host_ok);
    let identity = if external {
        let id = req.headers().get("cf-connecting-ip").and_then(|v| v.to_str().ok())
            .map(str::to_string).unwrap_or_else(|| addr.ip().to_string());
        Some(id)
    } else { None };
    let stored = load_remote_access();
    let stored_key = stored.as_ref().and_then(|v| v["key"].as_str())
        .map(|k| secret_resolve(k));
    let enabled = stored.as_ref().and_then(|v| v["enabled"].as_bool()).unwrap_or(true);
    let provided = extract_remote_key(req.headers(), req.uri());
    // 每身份 key——非主 key 的用户 key 放行远程 API 面（/remote-api/*，user_key_
    // path_allowed）与 GUI 只读白名单（identity_api_allowed，/ui 知识浏览面），
    // 其余路径 403；主 key 与无 key 请求走原 decision（矩阵语义不变）。（L25 口径修直：
    // 旧注仅列 /remote-api 一面，漏 增设的只读白名单分支）
    if let Some(pk) = provided.as_deref() {
        if !pk.is_empty() {
            let is_master = stored_key.as_deref().map(|k| key_matches(pk, k)).unwrap_or(false);
            if !is_master {
                let is_user_key = stored.as_ref()
                    .map(|cfg| remote_principal_by_key(cfg, pk).is_some()).unwrap_or(false);
                if is_user_key {
                    if user_key_path_allowed(path) || identity_api_allowed(req.method(), path) {
                        if let Some(id) = &identity { auth_rate_clear(id); }
                        return next.run(req).await;
                    }
                    log_event("warn", "remote", &format!("身份 key 越权路径被拒: {path}"));
                    return (axum::http::StatusCode::FORBIDDEN,
                        axum::Json(serde_json::json!({"error": "该身份密钥仅可访问远程 API 面与只读知识面（/ui）"}))).into_response();
                }
            }
        }
    }
    match remote_auth_decision(has_cf, marker, src_loopback, host_ok, path,
        provided.as_deref(), stored_key.as_deref(), enabled) {
        RemoteAuthDecision::Allow => {
            if let Some(id) = &identity { auth_rate_clear(id); }
            next.run(req).await
        }
        RemoteAuthDecision::Unauthorized => {
            if let Some(id) = &identity {
                if let Some(retry_after_ms) = auth_rate_probe(id) {
                    return auth_rate_limited_response(retry_after_ms);
                }
                let wrong_key_attempt = provided.as_deref().map(|k| !k.is_empty()).unwrap_or(false);
                if wrong_key_attempt && auth_rate_record(id) {
                    log_event("warn", "remote", &format!(
                        "外部认证失败达阈值（{AUTH_FAIL_MAX} 次/{} 秒），来源 {id} 进入限频窗口",
                        AUTH_FAIL_WINDOW_MS / 1000));
                }
            }
            log_event("warn", "remote", &format!("外部请求未授权（无 CF 头豁免外）: {path} {}", req.method()));
            remote_unauth_response()
        }
        RemoteAuthDecision::Disabled => {
            log_event("warn", "remote", &format!("外部请求被拒（远程访问已禁用）: {path}"));
            (axum::http::StatusCode::FORBIDDEN,
                axum::Json(serde_json::json!({"error": "远程访问已禁用"}))).into_response()
        }
        RemoteAuthDecision::MgmtLocalOnly => {
            log_event("warn", "remote", &format!("管理端点拒绝非本机访问: {path}"));
            (axum::http::StatusCode::FORBIDDEN,
                axum::Json(serde_json::json!({"error": "管理端点仅限本机访问"}))).into_response()
        }
    }
}

// ── 隧道子进程全局管理 ──

pub(crate) struct TunnelState {
    pub(crate) running: bool,
    pub(crate) mode: String,            // "quick" | "account"
    pub(crate) url: String,             // quick 模式解析到的 https://xxx.trycloudflare.com
    pub(crate) connected: bool,         // 见到 "Registered tunnel connection"
    pub(crate) error_diag: String,      // 诊断代号（proxy_fake_ip_interception / tunnel_quic_failed / …）
    pub(crate) error_detail: String,    // 人类可读建议 + 触发行摘要
    pub(crate) started_at: String,
    pub(crate) fallback_tried: bool,    // QUIC 失败后 --protocol http2 只回退一次
    pub(crate) bin: String,             // 本次 spawn 使用的 cloudflared 路径（http2 回退复用，绝不重新下载）
    pub(crate) pid: u32,
    pub(crate) child: Option<std::process::Child>,
    pub(crate) recent: Vec<String>,     // 最近日志行（≤8 条 × 200 字符，供 status 诊断）
}

pub(crate) fn tunnel_state() -> &'static std::sync::Mutex<TunnelState> {
    static T: std::sync::OnceLock<std::sync::Mutex<TunnelState>> = std::sync::OnceLock::new();
    T.get_or_init(|| std::sync::Mutex::new(TunnelState {
        running: false, mode: String::new(), url: String::new(), connected: false,
        error_diag: String::new(), error_detail: String::new(), started_at: String::new(),
        fallback_tried: false, bin: String::new(), pid: 0, child: None, recent: vec![],
    }))
}

/// kernel 退出路径统一回收 cloudflared 子进程（stdin 看门狗 / Ctrl-C / SIGTERM）
pub(crate) fn kill_tunnel_process() {
    let mut st = tunnel_state().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(mut c) = st.child.take() {
        let _ = c.kill();
        let _ = c.wait();
        log_event("info", "remote", "kernel 退出，cloudflared 子进程已回收");
    }
    st.running = false;
    st.connected = false;
}

/// 诊断分类（沿用旧版思路）：返回 (代号, 建议)。顺序即优先级：fake-IP 最具体先判。
pub(crate) fn classify_tunnel_line(line: &str) -> Option<(&'static str, &'static str)> {
    let l = line.to_lowercase();
    if l.contains("198.18.") {
        return Some(("proxy_fake_ip_interception",
            "隧道地址解析到 198.18.0.0/15 保留段：VPN/代理 TUN fake-IP 模式劫持了 Cloudflare 边缘，请在该工具的 fake-IP/DNS 规则中绕过后重试"));
    }
    if (l.contains("tls") || l.contains("certificate") || l.contains("x509"))
        && (l.contains("err") || l.contains("fail") || l.contains("handshake")) {
        return Some(("tunnel_edge_tls_failed",
            "到 Cloudflare 边缘的 TLS 握手失败：检查 VPN/代理/TLS 审查/DNS 设置后重试"));
    }
    if l.contains("quic") && (l.contains("fail") || l.contains("error")
        || l.contains("timeout") || l.contains("refused")) {
        return Some(("tunnel_quic_failed",
            "QUIC 通道失败：自动以 --protocol http2 重试一次"));
    }
    if l.contains("no recent network activity") || l.contains("context deadline exceeded") {
        return Some(("tunnel_network_unreachable",
            "隧道无近期网络活动（超时）：检查网络、VPN、代理与 DNS 设置后重试"));
    }
    if l.contains("token is not valid") || l.contains("invalid tunnel token") {
        return Some(("tunnel_token_invalid",
            "cloudflared 报告 tunnel token 无效：请检查 token 是否复制完整、是否属于本账号的隧道"));
    }
    None
}

/// 从 cloudflared 日志行解析 quick 隧道公网地址
pub(crate) fn extract_trycloudflare_url(line: &str) -> Option<String> {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| regex::Regex::new(r"https://[a-z0-9-]+\.trycloudflare\.com").unwrap());
    re.find(line).map(|m| m.as_str().to_string())
}

pub(crate) fn truncate_line(line: &str, cap: usize) -> String {
    line.chars().take(cap).collect()
}

/// 单行隧道日志处理：记环形缓冲、抽 URL、分类诊断、QUIC 失败触发 http2 一次性回退。
/// stale 防护：子进程已被 stop/重启替换（pid 不符）后旧读线程的行一律丢弃。
pub(crate) fn tunnel_handle_line(line: &str, pid: u32) {
    // 仅对 cloudflared 结构化日志的错误/警告级别行（"…Z ERR "/"…Z WRN "）做诊断分类；
    // INF 成功行（如 Registered tunnel connection 内含 198.18. 边缘 IP）不得误报；
    // token 失效提示无级别前缀，按精确串单列。
    let l = line.to_lowercase();
    let errish = line.contains("ERR ") || line.contains("WRN ")
        || l.contains("token is not valid") || l.contains("invalid tunnel token");
    let diag = if errish { classify_tunnel_line(line) } else { None };
    let url = extract_trycloudflare_url(line);
    let registered = line.contains("Registered tunnel connection");
    let mut quic_fallback = false;
    {
        let mut st = tunnel_state().lock().unwrap_or_else(|e| e.into_inner());
        if st.pid != pid || !st.running { return; }
        st.recent.push(truncate_line(line, 200));
        if st.recent.len() > 8 { st.recent.remove(0); }
        if let Some(u) = url {
            if st.url != u {
                st.url = u.clone();
                st.error_diag.clear();
                st.error_detail.clear();
                log_event("info", "remote", &format!("隧道公网地址就绪: {u}"));
            }
        }
        if registered && !st.connected {
            st.connected = true;
            st.error_diag.clear();
            st.error_detail.clear();
            log_event("info", "remote", "隧道已注册到 Cloudflare 边缘（连接就绪）");
        }
        if let Some((code, hint)) = diag {
            st.error_diag = code.to_string();
            st.error_detail = format!("{hint}｜{}", truncate_line(line, 200));
            log_event("warn", "remote", &format!("隧道诊断 {code}: {hint}"));
            if code == "tunnel_quic_failed" && st.mode == "quick"
                && !st.fallback_tried && st.pid == pid {
                st.fallback_tried = true;
                quic_fallback = true;
            }
        }
    }
    if quic_fallback {
        std::thread::spawn(move || tunnel_http2_fallback(pid));
    }
}

/// QUIC 失败 → 杀当前子进程，以 --protocol http2 重启一次（仅 quick；仅一次）。
/// 复用 spawn 时解析好的 bin 路径（回退绝不触发重新下载）。
pub(crate) fn tunnel_http2_fallback(expected_pid: u32) {
    std::thread::sleep(std::time::Duration::from_millis(300));
    let bin = {
        let mut st = tunnel_state().lock().unwrap_or_else(|e| e.into_inner());
        if st.pid != expected_pid || !st.running { return; }
        let bin = st.bin.clone();
        if let Some(mut c) = st.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        st.running = false;
        bin
    };
    if bin.is_empty() { return; }
    log_event("info", "remote", "QUIC 失败，尝试 --protocol http2 重启隧道");
    if let Err(e) = tunnel_spawn(&bin, "quick", "", kernel_port(), Some("http2")) {
        let mut st = tunnel_state().lock().unwrap_or_else(|e| e.into_inner());
        st.error_diag = "tunnel_start_failed".into();
        st.error_detail = format!("http2 回退重启失败: {e}");
        log_event("warn", "remote", &format!("http2 回退重启失败: {e}"));
    }
}

/// spawn cloudflared 子进程 + 输出泵 + 退出监视线程。调用方不得持 TUNNEL 锁。
pub(crate) fn tunnel_spawn(bin: &str, mode: &str, token: &str, port: u16, protocol: Option<&str>) -> Result<(), String> {
    let mut cmd = std::process::Command::new(bin);
    match mode {
        "quick" => {
            cmd.args(["tunnel", "--no-autoupdate"]);
            if let Some(p) = protocol { cmd.args(["--protocol", p]); }
            cmd.args(["--url", &format!("http://127.0.0.1:{port}")]);
        }
        _ => {
            // token 走 TUNNEL_TOKEN 环境变量而非 argv（避免 ps 列表泄漏）
            cmd.env("TUNNEL_TOKEN", token);
            // 实测口径：--no-autoupdate/--protocol 必须置于 run 之前（run 后跟 flag 会报
            // "flag provided but not defined" 并打印 help）
            cmd.args(["tunnel", "--no-autoupdate"]);
            if let Some(p) = protocol { cmd.args(["--protocol", p]); }
            cmd.arg("run");
        }
    }
    cmd.stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| format!("cloudflared 启动失败: {e}"))?;
    let pid = child.id();
    // 双流统一为 Box<dyn Read + Send> 便于同一泵逻辑处理 stdout/stderr
    let stdout: Option<Box<dyn std::io::Read + Send>> =
        child.stdout.take().map(|s| Box::new(s) as _);
    let stderr: Option<Box<dyn std::io::Read + Send>> =
        child.stderr.take().map(|s| Box::new(s) as _);
    {
        let mut st = tunnel_state().lock().unwrap_or_else(|e| e.into_inner());
        st.running = true;
        st.mode = mode.to_string();
        st.url.clear();
        st.connected = false;
        st.error_diag.clear();
        st.error_detail.clear();
        st.started_at = chrono::Local::now().to_rfc3339();
        st.fallback_tried = protocol.is_some();
        st.bin = bin.to_string();
        st.pid = pid;
        st.child = Some(child);
        st.recent.clear();
    }
    log_event("info", "remote", &format!(
        "cloudflared 隧道启动 pid={pid} mode={mode} protocol={}（密钥/token 不落日志）",
        protocol.unwrap_or("auto")));
    // stdout/stderr 双泵异步读行（cloudflared 日志主要走 stderr）
    for (name, stream) in [("out", stdout), ("err", stderr)] {
        let _ = std::thread::Builder::new().name(format!("tunnel-{name}")).spawn(move || {
            let Some(stream) = stream else { return; };
            let reader = std::io::BufReader::new(stream);
            use std::io::BufRead;
            for l in reader.lines() {
                match l {
                    Ok(line) => tunnel_handle_line(&line, pid),
                    Err(_) => break,
                }
            }
        });
    }
    // 退出监视：进程终止且未就绪 → 记 tunnel_start_failed
    let _ = std::thread::Builder::new().name("tunnel-watch".into()).spawn(move || {
        loop {
            std::thread::sleep(std::time::Duration::from_secs(1));
            let mut st = tunnel_state().lock().unwrap_or_else(|e| e.into_inner());
            if st.pid != pid || !st.running || st.child.is_none() { return; }
            let done = st.child.as_mut().and_then(|c| c.try_wait().ok()).flatten();
            if let Some(code) = done {
                let established = !st.url.is_empty() || st.connected;
                st.child = None;
                st.running = false;
                if !established && st.error_diag.is_empty() {
                    st.error_diag = "tunnel_start_failed".into();
                    st.error_detail = format!("cloudflared 进程退出（{code}），隧道未能建立：检查网络、VPN、代理与 DNS 设置");
                }
                log_event("warn", "remote", &format!("cloudflared 退出 code={code} 就绪={established}"));
                return;
            }
        }
    });
    Ok(())
}

/// kernel 端口解析（与 serve 同口径：ST_KERNEL_PORT 优先，默认 8431）
pub(crate) fn kernel_port() -> u16 {
    std::env::var("ST_KERNEL_PORT").ok().and_then(|v| v.parse::<u16>().ok()).unwrap_or(8431)
}

/// 设置页手动路径（config.remote.cloudflared_path）：存在且可执行才优先
pub(crate) fn cloudflared_manual_path() -> Option<String> {
    let p = read_config()["remote"]["cloudflared_path"].as_str()?.trim().to_string();
    if p.is_empty() { return None; }
    if cloudflared_executable(&p) { return Some(p); }
    log_event("warn", "remote", &format!("config.remote.cloudflared_path 不可用（缺失或无执行位）: {p}，回落默认解析"));
    None
}

pub(crate) fn cloudflared_executable(path: &str) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).map(|m| m.permissions().mode() & 0o111 != 0).unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        Path::new(path).is_file()
    }
}

pub(crate) fn cloudflared_bin_path() -> String {
    data_file("bin/cloudflared")
}

/// 已就位判定（只读，不触发下载）：手动路径或 data/bin/cloudflared
pub(crate) fn cloudflared_local_ready() -> bool {
    if let Some(p) = cloudflared_manual_path() { return cloudflared_executable(&p); }
    cloudflared_executable(&cloudflared_bin_path())
}

/// 解析 cloudflared 可执行文件：手动路径 → data/bin 已就位 → 懒下载
pub(crate) fn resolve_cloudflared() -> Result<String, String> {
    if let Some(p) = cloudflared_manual_path() {
        log_event("info", "remote", &format!("使用手动配置的 cloudflared: {p}"));
        return Ok(p);
    }
    let bin = cloudflared_bin_path();
    if cloudflared_executable(&bin) { return Ok(bin); }
    download_cloudflared()?;
    Ok(bin)
}

/// 懒下载 cloudflared 2026.9.1（tgz → /usr/bin/tar 解包取二进制）：
/// 30s 总超时、SHA256 强校验（ST_CLOUDFLARED_SKIP_SHA256=1 调试跳过）、进度写 log_event。
pub(crate) fn download_cloudflared() -> Result<(), String> {
    let dir = data_file("bin");
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建 {dir} 失败: {e}"))?;
    let tgz = format!("{dir}/cloudflared-{CLOUDFLARED_VERSION}.tgz");
    let part = format!("{tgz}.part");
    log_event("info", "remote", &format!("开始下载 cloudflared {CLOUDFLARED_VERSION}（约 19MB，30s 超时）"));
    let dl = (|| -> Result<(), String> {
        // 统一收口（(30s,10s) 键——connect_timeout 参与键）；两处调用方
        //（API 已 spawn_blocking / 自启后台线程）均非 runtime 上下文
        let client = crate::util::sync_http_client(30, Some(10));
        let mut resp = client.get(CLOUDFLARED_TGZ_URL).send()
            .map_err(|e| format!("下载请求失败: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("下载源返回 HTTP {}", resp.status()));
        }
        let total: u64 = resp.headers().get(reqwest::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok()).and_then(|v| v.parse().ok()).unwrap_or(0);
        use std::io::{Read, Write};
        let mut out = std::fs::File::create(&part).map_err(|e| format!("写 {part} 失败: {e}"))?;
        let mut buf = [0u8; 1024 * 256];
        let mut done: u64 = 0;
        let mut next_report = 25u64;
        loop {
            let n = resp.read(&mut buf).map_err(|e| format!("下载中断: {e}"))?;
            if n == 0 { break; }
            out.write_all(&buf[..n]).map_err(|e| format!("落盘失败: {e}"))?;
            done += n as u64;
            if total > 0 {
                let pct = done * 100 / total;
                if pct >= next_report {
                    next_report += 25;
                    log_event("info", "remote", &format!("cloudflared 下载进度 {pct}%（{done}/{total}B）"));
                }
            }
        }
        out.flush().map_err(|e| e.to_string())?;
        log_event("info", "remote", &format!("cloudflared 下载完成（{done}B），校验 SHA256…"));
        Ok(())
    })();
    if let Err(e) = dl {
        let _ = std::fs::remove_file(&part);
        return Err(format!("cloudflared 下载失败: {e}（可手动放置到 {} 或在设置页配置手动路径）", cloudflared_bin_path()));
    }
    // SHA256 强校验（默认必须；ST_CLOUDFLARED_SKIP_SHA256=1 仅调试跳过）
    {
        use sha2::{Digest, Sha256};
        let bytes = std::fs::read(&part).map_err(|e| format!("读 {part} 失败: {e}"))?;
        let hex: String = Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect();
        if std::env::var("ST_CLOUDFLARED_SKIP_SHA256").ok().as_deref() == Some("1") {
            log_event("warn", "remote", "调试开关生效：跳过 cloudflared SHA256 校验（ST_CLOUDFLARED_SKIP_SHA256=1）");
        } else if hex != CLOUDFLARED_TGZ_SHA256 {
            let _ = std::fs::remove_file(&part);
            return Err(format!("cloudflared SHA256 校验失败：期望 {CLOUDFLARED_TGZ_SHA256}，实测 {hex}，已丢弃下载"));
        }
    }
    // 解包（macOS 系统自带 bsdtar；归档内单条目 cloudflared）。
    // 门控：Windows 用系统自带 tar.exe（Win10 1803+，System32，同为 bsdtar，
    // xzf/-C 参数同构）；Unix 保持 /usr/bin/tar 绝对路径原样
    #[cfg(unix)]
    let tar_bin = "/usr/bin/tar";
    #[cfg(windows)]
    let tar_bin = "tar";
    let out = std::process::Command::new(tar_bin)
        .args(["-xzf", &part, "-C", &dir]).output()
        .map_err(|e| format!("tar 解包失败: {e}"))?;
    if !out.status.success() {
        let _ = std::fs::remove_file(&part);
        return Err(format!("tar 解包失败: {}", String::from_utf8_lossy(&out.stderr)));
    }
    let _ = std::fs::remove_file(&part);
    let bin = cloudflared_bin_path();
    if !Path::new(&bin).is_file() {
        return Err("tar 解包完成但未找到 cloudflared 二进制".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755))
            .map_err(|e| format!("chmod 0755 失败: {e}"))?;
    }
    log_event("info", "remote", &format!("cloudflared {CLOUDFLARED_VERSION} 就绪: {bin}（SHA256 已校验）"));
    Ok(())
}

// ── 随处访问端点（管理面：无凭据仅本机回环； root 会话/CLI 凭据全放行含远程） ──

// ═══ ：/api/auth/* —— Root 账号初始化/登录（全链路鉴权的入口）═══
pub(crate) async fn auth_status_api() -> Json<serde_json::Value> {
    // 已初始化时顺路 ensure（幂等）——保持 ~/.shutong/cli_token 镜像与真值同步
    if auth_initialized_at(&auth_file()) { let _ = auth_cli_token_ensure_at(&auth_file()); }
    Json(serde_json::json!({"initialized": auth_initialized_at(&auth_file())}))
}
pub(crate) async fn auth_init_api(Json(body): Json<serde_json::Value>) -> axum::response::Response {
    use axum::response::IntoResponse;
    let path = auth_file();
    if auth_initialized_at(&path) {
        return (axum::http::StatusCode::FORBIDDEN,
            axum::Json(serde_json::json!({"ok": false, "error": "已完成初始化，请直接登录"}))).into_response();
    }
    let user = body["username"].as_str().unwrap_or_default().trim().to_string();
    let pass = body["password"].as_str().unwrap_or_default().to_string();
    if user.is_empty() || user.len() > 32 || user == "owner"
        || !user.chars().all(|c| c.is_alphanumeric() || c == '-' || c == '_' || c == '·' || ('\u{4e00}'..='\u{9fff}').contains(&c)) {
        return (axum::http::StatusCode::BAD_REQUEST,
            axum::Json(serde_json::json!({"ok": false, "error": "用户名须为 1~32 位字母数字/中文/-/_/·"}))).into_response();
    }
    if pass.len() < 8 || pass.len() > 128 {
        return (axum::http::StatusCode::BAD_REQUEST,
            axum::Json(serde_json::json!({"ok": false, "error": "密码须 8~128 位"}))).into_response();
    }
    let salt = uuid_v4();
    let hash = pbkdf2_sha256(&pass, &salt, pbkdf2_iters());
    let now = now_unix();
    let mut a = load_auth_at(&path);
    a["root_user"] = serde_json::json!(user);
    a["salt"] = serde_json::json!(salt);
    a["hash"] = serde_json::json!(hash);
    a["created_at"] = serde_json::json!(now_utc());
    if let Err(e) = save_auth_at(&path, &a) {
        return (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            axum::Json(serde_json::json!({"ok": false, "error": e}))).into_response();
    }
    let token = auth_session_issue_at(&path, &user, "init", now).unwrap_or_default();
    let cli = auth_cli_token_ensure_at(&path).unwrap_or_default();
    audit("auth.init", &user, "root 账号初始化");
    log_event("info", "auth", "root 账号已初始化，全链路鉴权生效（本地回环不再免鉴权）");
    // 响应附带机器令牌——GUI 凭据升级为机器令牌池形态
    // （与 CLI 同池），跨内核重启、跨 sessions 运维（吊销/改密）生存；ensure Err（隔离域/
    // 钥匙串不可读）→ 空串，UI 按 cli_token||token 回退会话令牌（原保持原有行为）
    axum::Json(serde_json::json!({"ok": true, "token": token, "cli_token": cli,
        "cli_token_written": !cli.is_empty()})).into_response()
}
pub(crate) async fn auth_login_api(Json(body): Json<serde_json::Value>) -> axum::response::Response {
    use axum::response::IntoResponse;
    let path = auth_file();
    if !auth_initialized_at(&path) {
        return (axum::http::StatusCode::FORBIDDEN,
            axum::Json(serde_json::json!({"ok": false, "error": "未初始化，请先完成初始化"}))).into_response();
    }
    let user = body["username"].as_str().unwrap_or_default().trim().to_string();
    let pass = body["password"].as_str().unwrap_or_default().to_string();
    // 登录限频：复用 auth_rate 记账（独立键 login:<user>）
    let id = format!("login:{user}");
    if auth_rate_probe(&id).is_some() {
        return (axum::http::StatusCode::TOO_MANY_REQUESTS,
            [("Retry-After", "60")],
            axum::Json(serde_json::json!({"ok": false, "error": "尝试过于频繁，请 1 分钟后再试"}))).into_response();
    }
    let want_user = load_auth_at(&path)["root_user"].as_str().unwrap_or_default().to_string();
    if user != want_user || !auth_verify_password_at(&path, &pass) {
        let _ = auth_rate_record(&id);
        remote_audit(&user, "auth.login", "", "denied");
        return (axum::http::StatusCode::UNAUTHORIZED,
            axum::Json(serde_json::json!({"ok": false, "error": "用户名或密码错误"}))).into_response();
    }
    auth_rate_clear(&id);
    match auth_session_issue_at(&path, &user, "login", now_unix()) {
        Ok(token) => {
            remote_audit(&user, "auth.login", "", "allowed");
            // 响应附带机器令牌——语义/安全边界：
            // 仅 root 口令验证通过后发放（与签发会话同信任级、同传输通道，本机回环+
            // 登录限频在位）；机器令牌=CLI 同池持久凭据，GUI 掉登录的 sessions 运维
            // （owner 手动吊销/改密全吊销）不再波及；ensure Err → 空串，UI 回退会话令牌。
            // 明文只在响应体，audit/http 日志零落盘。
            let cli = auth_cli_token_ensure_at(&path).unwrap_or_default();
            axum::Json(serde_json::json!({"ok": true, "token": token, "cli_token": cli}))
                .into_response()
        }
        Err(e) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            axum::Json(serde_json::json!({"ok": false, "error": e}))).into_response(),
    }
}
pub(crate) async fn auth_logout_api(Json(body): Json<serde_json::Value>) -> Json<serde_json::Value> {
    let token = body["token"].as_str().unwrap_or_default();
    let removed = auth_session_revoke_at(&auth_file(), token);
    Json(serde_json::json!({"ok": removed}))
}
pub(crate) async fn auth_password_api(headers: axum::http::HeaderMap, Json(body): Json<serde_json::Value>) -> Json<serde_json::Value> {
    let cur = remote_key_from_headers(&headers);
    match auth_password_change_at(&auth_file(),
        body["old"].as_str().unwrap_or_default(),
        body["new"].as_str().unwrap_or_default(), &cur, now_unix()) {
        Ok(()) => Json(serde_json::json!({"ok": true, "note": "其他设备已登出，本会话保持"})),
        Err(e) => Json(serde_json::json!({"ok": false, "error": e})),
    }
}
pub(crate) async fn auth_sessions_api() -> Json<serde_json::Value> {
    Json(serde_json::json!({"sessions": auth_sessions_list_at(&auth_file())}))
}
pub(crate) async fn auth_session_revoke_api(headers: axum::http::HeaderMap, Json(body): Json<serde_json::Value>) -> Json<serde_json::Value> {
    let cur = remote_key_from_headers(&headers);
    let id = body["id"].as_str().unwrap_or_default();
    match auth_session_revoke_by_id_at(&auth_file(), id, &cur) {
        Ok(n) => Json(serde_json::json!({"ok": true, "removed": n})),
        Err(e) => Json(serde_json::json!({"ok": false, "error": e})),
    }
}
pub(crate) async fn auth_cli_token_api(body: Option<Json<serde_json::Value>>) -> Json<serde_json::Value> {
    // GET=查看掩码（无 body）；POST {reset:true}=重置（Option 提取器兼容两法）
    let body = body.map(|Json(v)| v).unwrap_or_else(|| serde_json::json!({}));
    let a = load_auth_at(&auth_file());
    let user = a["root_user"].as_str().unwrap_or_default().to_string();
    if body["reset"].as_bool() == Some(true) {
        return match auth_cli_token_reset_at(&auth_file()) {
            // 新令牌仅此一次返回（同配对链接语义），此后只可再重置
            // L9：note 追加回环宽限提示——嵌入旧令牌的集成（Zcode MCP 等）
            // 轮换后 7 天内回环宽限可用，引导尽快重跑 setup 刷新嵌入配置
            Ok(t) => Json(serde_json::json!({"ok": true, "token": t,
                "note": "新机器令牌仅本次展示；~/.shutong/cli_token 镜像已同步，本机 st-cli/钩子自动跟随；嵌入旧令牌的集成 7 天内回环宽限可用，建议重跑 st-cli setup --tool zcode 刷新"})),
            Err(e) => Json(serde_json::json!({"ok": false, "error": e})),
        };
    }
    let tok = secret_resolve(a["cli_token"].as_str().unwrap_or_default());
    Json(serde_json::json!({"ok": true, "user": user, "masked": mask_key(&tok)}))
}

/// 访问身份管理（mgmt 面=仅本机）——列出（key 掩码）/新增或更新/删除
    pub(crate) async fn remote_users_api() -> Json<serde_json::Value> {
        let cfg = load_remote_access().unwrap_or_else(|| serde_json::json!({}));
        let rows: Vec<serde_json::Value> = cfg["users"].as_object().map(|m| m.iter()
            .map(|(name, e)| serde_json::json!({"name": name,
                "role": e["role"].as_str().unwrap_or("viewer"),
                "spaces": e["spaces"].as_array().cloned().unwrap_or_default(),
                "retrieval_mode": e["retrieval_mode"].as_str().unwrap_or("merged"),
                "enabled": e["enabled"].as_bool().unwrap_or(true),
                "key_masked": e["key"].as_str().map(|k| mask_key(&secret_resolve(k))).unwrap_or_default(),
                "key_created_at": e["key_created_at"].as_str().unwrap_or(""),
                "created_at": e["created_at"].as_str().unwrap_or("")}))
            .collect()).unwrap_or_default();
        Json(serde_json::Value::Array(rows))
    }
    pub(crate) async fn remote_users_upsert_api(Json(body): Json<serde_json::Value>) -> Json<serde_json::Value> {
        match remote_users_upsert_at(&remote_access_path(), &body, &now_utc()) {
            Ok(v) => Json(v),
            Err(e) => Json(serde_json::json!({"ok": false, "error": e})),
        }
    }
    pub(crate) async fn remote_users_delete_api(Json(body): Json<serde_json::Value>) -> Json<serde_json::Value> {
        let name = body["name"].as_str().unwrap_or_default().trim().to_string();
        match remote_users_delete_at(&remote_access_path(), &name) {
            Ok(v) => Json(v),
            Err(e) => Json(serde_json::json!({"ok": false, "error": e})),
        }
    }
    pub(crate) async fn remote_key_api(headers: axum::http::HeaderMap, uri: axum::http::Uri)
    -> axum::response::Response {
    use axum::response::IntoResponse;
    // handler 层再验一次凭据（纵深防御——middleware 已要求全链路鉴权，
    // 此处兜底：即使未来豁免面/判定矩阵回归把零凭据请求放进本端点，也拿不到密钥明文，
    // vault 防线（文件只留 kc: 引用）不再被 HTTP 面抵消）。收 Session/Cli；Master 同收
    // （持有者已握有主密钥本体，回显不构成新泄漏）；Bearer（仅 sync 语义）与身份 key 拒。
    // 凭据解析与 middleware 同源（resolve_credential 含 ?key= 通道，判定口径一致）。
    match resolve_credential(&headers, &uri) {
        CredKind::Session | CredKind::Cli | CredKind::Master => {}
        CredKind::BearerToken => {
            return (axum::http::StatusCode::FORBIDDEN,
                axum::Json(serde_json::json!({"ok": false, "error": "同步令牌不可访问管理面"}))).into_response();
        }
        _ => {
            return (axum::http::StatusCode::UNAUTHORIZED,
                axum::Json(serde_json::json!({"ok": false, "error": "需要鉴权（请登录或携带令牌）"}))).into_response();
        }
    }
    let v = ensure_remote_access();
    let key = secret_resolve(v["key"].as_str().unwrap_or_default());
    // 每次明文回显留审计痕（log/audit 只落掩码，绝不落全文）——CLI 令牌经本端点
    // 兑换主密钥（凭据形态升级面，M8 口径）自此有可追溯记录
    log_event("info", "remote", &format!("主密钥全文回显（凭据已验） {}", mask_key(&key)));
    audit("remote.key_reveal", &mask_key(&key), "plaintext returned to credentialed caller");
    axum::Json(serde_json::json!({
        "ok": true,
        "key": key,
        "enabled": v["enabled"].as_bool().unwrap_or(true),
        "created_at": v["created_at"],
        "note": "持有有效凭据（root 会话/CLI 机器令牌/主密钥）的进程可取回主密钥（每次全文回显写审计 remote.key_reveal；本机或经隧道远程均可，0.6.83 Session/Cli 全放行定案）；CLI 机器令牌经本端点即可兑换主密钥（凭据形态升级面，M8 口径修直）；无凭据的外部请求须持此密钥（header x-shutong-key / ?key=）",
    })).into_response()
}

pub(crate) async fn remote_key_rotate_api() -> axum::response::Response {
    use axum::response::IntoResponse;
    match rotate_remote_key() {
        Ok(k) => axum::Json(serde_json::json!({"ok": true, "key": k,
            "masked": mask_key(&k), "note": "旧密钥即刻失效，其他设备需换新密钥"})).into_response(),
        Err(e) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            axum::Json(serde_json::json!({"ok": false, "error": e}))).into_response(),
    }
}

/// POST /api/v2/remote_pair：生成本机一次性配对链接（10 分钟有效、单次使用）。
/// remote_auth_mw 将其与管理端点同级强制仅本机；URL 用请求 Host 头拼接（scheme 恒 http）。
pub(crate) async fn remote_pair_api(headers: axum::http::HeaderMap, Json(body): Json<serde_json::Value>) -> axum::response::Response {
    use axum::response::IntoResponse;
    let host = headers.get(axum::http::header::HOST)
        .and_then(|v| v.to_str().ok()).unwrap_or("");
    let user = body["user"].as_str();
    match create_pair_token(host, user) {
        Ok(url) => axum::Json(serde_json::json!({
            "ok": true, "url": url, "expires_in": PAIR_TOKEN_TTL_SECS,
            "note": PAIR_GENERATE_NOTE,
        })).into_response(),
        Err(e) => (axum::http::StatusCode::BAD_REQUEST,
            axum::Json(serde_json::json!({"ok": false, "error": e}))).into_response(),
    }
}

/// GET /api/v2/remote_pair/redeem?token=xxx：引导入口，免访问密钥（remote_auth_mw 按 /ui
/// 同区豁免），自带 10 次/60s 按来源限频；成功返回当前访问密钥并立即作废 token（单次使用）。
pub(crate) async fn remote_pair_redeem_api(
    uri: axum::http::Uri,
    headers: axum::http::HeaderMap,
    axum::extract::ConnectInfo(addr): axum::extract::ConnectInfo<std::net::SocketAddr>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let identity = headers.get("cf-connecting-ip").and_then(|v| v.to_str().ok())
        .map(str::to_string).unwrap_or_else(|| addr.ip().to_string());
    let outcome = {
        let now = mono_millis();
        let mut map = pair_redeem_limiter().lock().unwrap_or_else(|e| e.into_inner());
        auth_rate_check(map.entry(identity).or_default(), now,
            PAIR_REDEEM_MAX, PAIR_REDEEM_WINDOW_MS, true)
    };
    if let AuthRateOutcome::Limited { retry_after_ms } = outcome {
        let mut resp = (axum::http::StatusCode::TOO_MANY_REQUESTS,
            axum::Json(serde_json::json!({"ok": false, "error": "配对尝试过于频繁，请稍后再试"})))
            .into_response();
        if let Ok(hv) = axum::http::HeaderValue::from_str(&format!("{}", retry_after_ms.div_ceil(1000))) {
            resp.headers_mut().insert(axum::http::header::RETRY_AFTER, hv);
        }
        return resp;
    }
    let token = uri.query().unwrap_or("").split('&')
        .find_map(|p| p.strip_prefix("token=")).unwrap_or("").trim().to_string();
    match redeem_pair_token_at(&remote_access_path(), &token, now_unix()) {
        Ok(key) => {
            log_event("info", "remote", &format!("一次性配对链接已兑换 token {}", mask_key(&token)));
            axum::Json(serde_json::json!({"ok": true, "key": key})).into_response()
        }
        Err(e) => (axum::http::StatusCode::NOT_FOUND,
            axum::Json(serde_json::json!({"ok": false, "error": e}))).into_response(),
    }
}

pub(crate) async fn remote_stop_api() -> axum::response::Response {
    use axum::response::IntoResponse;
    let was = {
        let mut st = tunnel_state().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(mut c) = st.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        let was = st.running;
        st.running = false;
        st.connected = false;
        st.url.clear();
        if was { log_event("info", "remote", "隧道已停止（API）"); }
        was
    };
    // 期望态清除：用户显式停止 = 重启后不再自动恢复
    if was { remote_desired_set(false, ""); }
    axum::Json(serde_json::json!({"ok": true, "running": false,
        "note": if was { "隧道已停止" } else { "隧道未在运行" }})).into_response()
}

pub(crate) fn tunnel_status_json() -> serde_json::Value {
    let st = tunnel_state().lock().unwrap_or_else(|e| e.into_inner());
    let saved = load_remote_access();
    let key_configured = saved.as_ref()
        .and_then(|v| v["key"].as_str()).map(|k| !k.is_empty()).unwrap_or(false);
    let key_enabled = saved.as_ref().and_then(|v| v["enabled"].as_bool()).unwrap_or(true);
    let account_token_saved = saved.as_ref()
        .and_then(|v| v["account_token"].as_str()).map(|t| !t.is_empty()).unwrap_or(false);
    let (auto_desired, auto_mode) = saved.as_ref().map(remote_desired_parse)
        .unwrap_or((false, String::new()));
    serde_json::json!({
        "ok": true,
        "running": st.running,
        "mode": st.mode,
        "url": st.url,
        "connected": st.connected,
        "error_diag": st.error_diag,
        "error_detail": st.error_detail,
        "started_at": st.started_at,
        "recent": st.recent.iter().rev().take(5).collect::<Vec<_>>(),
        "key_configured": key_configured,
        "key_enabled": key_enabled,
        "key_masked": saved.as_ref().and_then(|v| v["key"].as_str()).map(mask_key),
        "account_token_saved": account_token_saved,
        // 对外地址（反向代理/自有域名）——配置后配对链接用 redeem 直开形态
        "public_url": saved.as_ref()
            .and_then(|v| v["public_url"].as_str()).map(str::trim).unwrap_or(""),
        "auto_start": { "desired": auto_desired, "mode": auto_mode },
        "cloudflared_ready": cloudflared_local_ready(),
        "cloudflared_path": cloudflared_bin_path(),
        "cloudflared_version": CLOUDFLARED_VERSION,
    })
}

/// 对外地址（配对链接公网形态）——GET 查看 / POST 设置（空串=清除）。
/// 位于 /api/v2/remote/ 管理前缀下：remote_auth_mw 强制仅本机（H4 同款外部拒绝）。
pub(crate) async fn remote_public_url_api(Json(body): Json<serde_json::Value>) -> axum::response::Response {
    use axum::response::IntoResponse;
    let raw = body["url"].as_str().unwrap_or("");
    match public_url_sanitize(raw) {
        Ok(u) => {
            let mut v = ensure_remote_access();
            v["public_url"] = serde_json::Value::String(u.clone());
            match save_remote_access(&v) {
                Ok(()) => axum::Json(serde_json::json!({"ok": true, "public_url": u})).into_response(),
                Err(e) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    axum::Json(serde_json::json!({"ok": false, "error": e}))).into_response(),
            }
        }
        Err(e) => (axum::http::StatusCode::BAD_REQUEST,
            axum::Json(serde_json::json!({"ok": false, "error": e}))).into_response(),
    }
}

pub(crate) async fn remote_status_api() -> axum::response::Response {
    use axum::response::IntoResponse;
    axum::Json(tunnel_status_json()).into_response()
}

pub(crate) async fn remote_start_api(Json(body): Json<serde_json::Value>) -> axum::response::Response {
    use axum::response::IntoResponse;
    let mode = body["mode"].as_str().unwrap_or("").trim().to_string();
    if mode != "quick" && mode != "account" {
        return (axum::http::StatusCode::BAD_REQUEST,
            axum::Json(serde_json::json!({"ok": false, "error": "mode 须为 quick|account"}))).into_response();
    }
    let token = body["token"].as_str().unwrap_or("").trim().to_string();
    if mode == "account" {
        if token.is_empty() {
            return (axum::http::StatusCode::BAD_REQUEST,
                axum::Json(serde_json::json!({"ok": false, "error": "account 模式必须提供 token"}))).into_response();
        }
        // account token 存 remote_access.json（0600，与密钥同文件）
        let mut v = ensure_remote_access();
        v["account_token"] = serde_json::Value::String(token.clone());
        if let Err(e) = save_remote_access(&v) {
            return (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                axum::Json(serde_json::json!({"ok": false, "error": format!("token 落盘失败: {e}")}))).into_response();
        }
        log_event("info", "remote", &format!("account tunnel token 已落盘 {}", mask_key(&token)));
    }
    // cloudflared 就绪（可能触发懒下载，放阻塞线程避免卡 runtime）
    let bin = match tokio::task::spawn_blocking(resolve_cloudflared).await {
        Ok(Ok(b)) => b,
        Ok(Err(e)) => {
            log_event("warn", "remote", &format!("隧道启动失败：cloudflared 就绪失败: {e}"));
            return (axum::http::StatusCode::BAD_GATEWAY,
                axum::Json(serde_json::json!({"ok": false, "error": e}))).into_response();
        }
        Err(e) => {
            return (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                axum::Json(serde_json::json!({"ok": false, "error": format!("下载线程失败: {e}")}))).into_response();
        }
    };
    // 幂等重启：先回收旧子进程
    {
        let mut st = tunnel_state().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(mut c) = st.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        st.running = false;
    }
    if let Err(e) = tunnel_spawn(&bin, &mode, &token, kernel_port(), None) {
        log_event("warn", "remote", &format!("隧道启动失败: {e}"));
        return (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            axum::Json(serde_json::json!({"ok": false, "error": e}))).into_response();
    }
    // 等待就绪信号（quick=解析到 URL / account=Registered / 失败=进程退出），上限 15s
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    loop {
        {
            let st = tunnel_state().lock().unwrap_or_else(|e| e.into_inner());
            if !st.running || st.connected
                || (mode == "quick" && !st.url.is_empty()) { break; }
        }
        if std::time::Instant::now() >= deadline { break; }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    // 期望态置位：spawn 成功即记住意图，kernel 重启后自动恢复——
    // 须在快照之前，响应里的 auto_start 才不是旧值
    remote_desired_set(true, &mode);
    let mut snapshot = tunnel_status_json();
    snapshot["phase"] = serde_json::Value::String(if snapshot["running"].as_bool().unwrap_or(false)
        && (!snapshot["url"].as_str().unwrap_or("").is_empty() || snapshot["connected"].as_bool().unwrap_or(false))
        { "ready".into() } else if snapshot["running"].as_bool().unwrap_or(false) { "starting".into() }
        else { "failed".into() });
    (axum::http::StatusCode::OK, axum::Json(snapshot)).into_response()
}

pub(crate) fn read_config() -> serde_json::Value {
    std::fs::read_to_string(data_file("config.json")).ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or(serde_json::json!({}))
}
pub(crate) fn write_config(v: &serde_json::Value) {
    std::fs::write(data_file("config.json"),
        serde_json::to_string_pretty(v).unwrap_or_default()).ok();
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ContentLanguage {
    Auto,
    En,
    ZhCn,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UiLocale {
    Auto,
    En,
    ZhCn,
}

pub(crate) fn parse_content_language(raw: &str) -> Option<ContentLanguage> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "auto" => Some(ContentLanguage::Auto),
        "en" => Some(ContentLanguage::En),
        "zh" | "zh-cn" | "zh_cn" => Some(ContentLanguage::ZhCn),
        _ => None,
    }
}

pub(crate) fn parse_ui_locale(raw: &str) -> Option<UiLocale> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "auto" => Some(UiLocale::Auto),
        "en" => Some(UiLocale::En),
        "zh" | "zh-cn" | "zh_cn" => Some(UiLocale::ZhCn),
        _ => None,
    }
}

pub(crate) fn resolve_content_language(
    space_lang: Option<&str>,
    cfg_lang: Option<&str>,
) -> ContentLanguage {
    space_lang
        .and_then(parse_content_language)
        .or_else(|| cfg_lang.and_then(parse_content_language))
        .unwrap_or(ContentLanguage::Auto)
}

pub(crate) fn resolve_ui_locale(explicit: Option<&str>, cfg_locale: Option<&str>) -> UiLocale {
    explicit
        .and_then(parse_ui_locale)
        .or_else(|| cfg_locale.and_then(parse_ui_locale))
        .unwrap_or(UiLocale::Auto)
}

#[allow(dead_code)]
pub(crate) fn read_ui_locale() -> UiLocale {
    resolve_ui_locale(None, read_config()["ui_locale"].as_str())
}

#[allow(dead_code)]
pub(crate) fn read_content_language() -> ContentLanguage {
    resolve_content_language(None, read_config()["content_language"].as_str())
}

#[allow(dead_code)]
pub(crate) fn space_language_of(conn: &Connection, space_id: &str) -> Option<String> {
    conn.query_row(
        "SELECT language FROM spaces WHERE id=?1",
        [space_id],
        |r| r.get::<_, Option<String>>(0),
    )
    .ok()
    .flatten()
    .map(|s| s.trim().to_string())
    .filter(|s| !s.is_empty())
}

/// 13 个后台智能开关（旧版实现 直译）
pub(crate) const INTEL: &[(&str, bool, &str, &str)] = &[
    ("background_intelligence", true, "后台智能", "总开关，关闭后所有后台任务停止"),
    ("daily_briefing", true, "每日简报", "每天定时生成工作记忆简报"),
    ("kg_extraction", true, "实体关系抽取", "从记忆中提取实体和关系构建图谱"),
    ("community_detection", true, "社区检测", "定期发现知识主题簇"),
    ("evolves_detection", true, "演化检测", "检测记忆间的取代/增补/矛盾关系"),
    ("crystallization", true, "知识结晶", "相关记忆自动综合为知识文章"),
    ("insight_detection", true, "洞察检测", "发现跨域关联/重复决策/知识空白"),
    ("thread_summaries", true, "会话摘要", "上传会话后自动生成轻量摘要"),
    ("working_memory_refresh", true, "工作记忆刷新", "简报内容随新知识更新"),
    ("community_ai_summaries", false, "社区AI摘要", "为每个主题簇生成AI摘要（耗LLM配额）"),
    ("decay_score_refresh", false, "衰减分刷新", "定期重算所有记忆的重要性衰减"),
    ("memory_health_review", true, "记忆健康审查", "过期/矛盾记忆进待处理队列"),
    ("memory_compaction", false, "记忆压缩", "合并相似旧记忆，释放存储空间"),
];

pub(crate) fn intelligence_all() -> serde_json::Value {
    let saved = read_config()["intelligence"].clone();
    let mut out = serde_json::Map::new();
    for (key, default, label, desc) in INTEL {
        out.insert(key.to_string(), serde_json::json!({
            "value": saved.get(*key).and_then(|v| v.as_bool()).unwrap_or(*default),
            "label": label, "description": desc,
        }));
    }
    serde_json::Value::Object(out)
}

pub(crate) fn intelligence_set(body: &serde_json::Value) -> serde_json::Value {
    let mut cfg = read_config();
    let intel = cfg["intelligence"].as_object().cloned().unwrap_or_default();
    let mut intel = intel;
    let mut changed = 0;
    if let Some(obj) = body.as_object() {
        for (k, v) in obj {
            let ok = INTEL.iter().any(|(key, _, _, _)| key == k);
            if ok && v.is_boolean() {
                intel.insert(k.clone(), v.clone());
                changed += 1;
            }
        }
    }
    cfg["intelligence"] = serde_json::Value::Object(intel);
    write_config(&cfg);
    serde_json::json!({"ok": changed > 0, "updated": changed})
}

// （旧代理层 8439 已删—— 起全部路由直读本机库，零调用死码， 清理）

/// 最新简报文件（data/briefing-YYYY-MM-DD.md，由每日链生成）
pub(crate) fn latest_briefing() -> String {
    let mut best: Option<(String, String)> = None;
    if let Ok(rd) = std::fs::read_dir(data_root()) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if name.starts_with("briefing-") && name.ends_with(".md") {
                let key = name.trim_start_matches("briefing-").trim_end_matches(".md").to_string();
                if best.as_ref().map_or(true, |(k, _)| key > *k) {
                    best = Some((key, e.path().to_string_lossy().to_string()));
                }
            }
        }
    }
    best.and_then(|(_, p)| std::fs::read_to_string(p).ok())
        .unwrap_or_else(|| "# 简报生成中\n\n每日链尚未产出今日简报。".into())
}

/// 每日简报生成（补 直译缺口：INTEL 开关表有 daily_briefing 但生成器未搬，09-10 起断档）。
/// 纯本地 SQL 组装零 LLM 配额；产物 data/briefing-YYYY-MM-DD.md（沿旧版同路径同格式）。
pub(crate) fn briefing_generate_native() -> Result<serde_json::Value, String> {
    let m = Connection::open(data_file("memory.db")).map_err(|e| e.to_string())?;
    let k = Connection::open(kernel_db()).map_err(|e| e.to_string())?;
    let md = briefing_render(&m, &k);
    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    let path = data_file(&format!("briefing-{today}.md"));
    std::fs::write(&path, &md).map_err(|e| e.to_string())?;
    Ok(serde_json::json!({
        "ok": true, "path": path, "bytes": md.len(),
        "sections": md.matches("\n## ").count(),
    }))
}

/// 本地汇总不消耗模型配额，图谱洞察按日节流。
pub(crate) fn insights_scan_native() -> Result<serde_json::Value, String> {
    if !intel_on("insight_detection") {
        return Ok(serde_json::json!({"skipped": "insight_detection disabled"}));
    }
    let m = Connection::open(data_file("memory.db")).map_err(|e| e.to_string())?;
    let k = Connection::open(kernel_db()).map_err(|e| e.to_string())?;
    insights_scan_core(&m, &k, true)
}

/// 洞察扫描核心（双连接入参可测；allow_llm=false 时只跑本地段，测试零配额）
pub(crate) fn insights_scan_core(m: &Connection, k: &Connection, allow_llm: bool) -> Result<serde_json::Value, String> {
    m.execute_batch("CREATE TABLE IF NOT EXISTS insights(
        id INTEGER PRIMARY KEY AUTOINCREMENT, content TEXT, created_at TEXT);")
        .map_err(|e| e.to_string())?;
    let now = now_utc();
    let since7 = (chrono::Utc::now() - chrono::Duration::days(7))
        .format("%Y-%m-%dT%H:%M:%S").to_string();
    let since24 = (chrono::Utc::now() - chrono::Duration::hours(24))
        .format("%Y-%m-%dT%H:%M:%S").to_string();
    let mut written = 0usize;

    // ── 本地段：近7天矛盾对/重复标记有动静才写一条动态行（幂等：同日已有则跳过）──
    let chal: i64 = m.query_row(
        "SELECT COUNT(*) FROM links WHERE relation='challenges' AND created_at>=?1",
        [&since7], |r| r.get(0)).unwrap_or(0);
    let dup: i64 = m.query_row(
        "SELECT COUNT(*) FROM flags WHERE kind='duplicate' AND status='open' AND created_at>=?1",
        [&since7], |r| r.get(0)).unwrap_or(0);
    let mut local_line = serde_json::json!({});
    if chal > 0 || dup > 0 {
        let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
        let dup_recent: i64 = m.query_row(
            "SELECT COUNT(*) FROM insights WHERE content LIKE '%\"source\":\"local\"%' AND created_at>=?1",
            [&today], |r| r.get(0)).unwrap_or(0);
        if dup_recent == 0 {
            let mut ev = vec![];
            if chal > 0 { ev.push(format!("{chal} contradiction pair(s) in the last 7d")); }
            if dup > 0 { ev.push(format!("{dup} duplicate flag(s) pending review")); }
            local_line = serde_json::json!({
                "kind": "activity", "source": "local",
                "insight": ev.join("; "),
                "evidence": format!("challenges+{chal}/duplicate+{dup}"),
                "metrics": {"challenges": chal, "duplicates": dup},
            });
            m.execute("INSERT INTO insights(content,created_at) VALUES(?1,?2)",
                rusqlite::params![local_line.to_string(), now])
                .map_err(|e| e.to_string())?;
            written += 1;
        }
    }

    // ── LLM 段：图谱结构洞察（24h 节流；失败静默跳过，绝不断链）──
    let llm_recent: i64 = m.query_row(
        "SELECT COUNT(*) FROM insights WHERE content LIKE '%\"source\":\"insight_scan\"%' AND created_at>=?1",
        [&since24], |r| r.get(0)).unwrap_or(0);
    let mut llm_made = 0usize;
    if allow_llm && llm_recent == 0 {
        let mut ctx = String::new();
        if let Ok(mut st) = k.prepare(
            "SELECT name, count FROM entities WHERE count > 2 ORDER BY count DESC LIMIT 12") {
            if let Ok(it) = st.query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
            }) {
                let hubs: Vec<String> = it.flatten()
                    .map(|(n, c)| format!("{n}({c})")).collect();
                if !hubs.is_empty() { ctx.push_str(&format!("高频实体: {}\n", hubs.join(", "))); }
            }
        }
        if let Ok(mut st) = k.prepare(
            "SELECT a,b,type FROM kg_relations ORDER BY weight DESC LIMIT 15") {
            if let Ok(it) = st.query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
            }) {
                let rels: Vec<String> = it.flatten()
                    .map(|(a, b, t)| format!("{a} -{t}-> {b}")).collect();
                if !rels.is_empty() { ctx.push_str(&format!("强关系: {}\n", rels.join("; "))); }
            }
        }
        if !ctx.trim().is_empty() {
            let sys = crate::prompts::prompt_for_space(crate::prompts::INSIGHTS_SCAN_SYS, None, None);
            if let Some(art) = llm_chat_json(
                &sys,
                &head_chars(&format!("图谱结构：\n{}", ctx), 3000), 1600)
            {
                if let Some(arr) = art.as_array() {
                    for item in arr.iter().take(3) {
                        let Some(ins) = item["insight"].as_str() else { continue };
                        let kind = normalize_insight_kind(
                            item["kind"].as_str().unwrap_or("cross_domain"),
                        );
                        let title: String = item["title"].as_str().unwrap_or("Insight")
                            .chars().take(60).collect();
                        let row = serde_json::json!({
                            "kind": kind, "title": title, "insight": ins,
                            "evidence": item["evidence"].as_str().unwrap_or(""),
                            "source": "insight_scan",
                        });
                        if m.execute("INSERT INTO insights(content,created_at) VALUES(?1,?2)",
                            rusqlite::params![row.to_string(), now])
                            .map(|n| n > 0).unwrap_or(false) { written += 1; llm_made += 1; }
                    }
                }
            }
        }
    }
    Ok(serde_json::json!({
        "ok": true, "written": written, "llm_made": llm_made,
        "challenges_7d": chal, "duplicate_7d": dup, "llm_skipped_throttled": llm_recent > 0,
    }))
}

/// 简报组装（纯本地 SQL 组装）：近7天系统动态/治理两栏/利用率四率/零产出文档/洞察/
/// 语料分组/高重要性记忆。段落顺序是硬约定（u4 顺序锚测试锁定）：
/// 系统动态 < 治理 < 利用率 < 零产出 < 洞察 < 语料 < 高重要性。
/// 治理段拆「待人工/参考」两栏（unverified 是系统每日自动核销、到期自动过期的
/// 参考信号，不再与需人确认的 duplicate/stale 混排）；新增利用率段（召回覆盖率/
/// 引用率/重搜率/注入成本，整段一行——U1 简报预览按行边界截断时不会出现半段）；
/// 洞察正文截 200 字符抵消新增两段的长度（简报总长不增）。
/// Normalize canonical English insight kinds and legacy Chinese kind labels.
pub(crate) fn normalize_insight_kind(raw: &str) -> &str {
    let trimmed = raw.trim();
    match trimmed {
        "动态" => "activity",
        "跨域" => "cross_domain",
        "风险" => "risk",
        "空白" => "gap",
        "洞察" => "insight",
        _ => match trimmed.to_ascii_lowercase().as_str() {
            "activity" => "activity",
            "cross_domain" => "cross_domain",
            "risk" => "risk",
            "gap" => "gap",
            "insight" => "insight",
            _ => trimmed,
        },
    }
}

/// Render a localized insight kind badge for the target UI locale.
pub(crate) fn localized_insight_kind(raw: &str, locale: UiLocale) -> &str {
    let norm = normalize_insight_kind(raw);
    match resolve_effective_locale(locale) {
        UiLocale::En => norm,
        UiLocale::ZhCn => match norm {
            "activity" => "动态",
            "cross_domain" => "跨域",
            "risk" => "风险",
            "gap" => "空白",
            "insight" => "洞察",
            other => other,
        },
        UiLocale::Auto => norm,
    }
}

fn resolve_effective_locale(locale: UiLocale) -> UiLocale {
    match locale {
        UiLocale::Auto => match read_ui_locale() {
            UiLocale::ZhCn => UiLocale::ZhCn,
            UiLocale::En | UiLocale::Auto => UiLocale::En,
        },
        other => other,
    }
}

/// Select up to `limit` distinct insight objects from raw JSON rows ordered newest-first.
/// Skips malformed JSON or entries lacking a non-empty `insight` string, keeps at most
/// one `"source": "local"` row (the newest encountered), and deduplicates `(normalized_kind, insight)`.
pub(crate) fn select_distinct_insights(rows: Vec<String>, limit: usize) -> Vec<serde_json::Value> {
    if limit == 0 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(limit.min(rows.len()));
    let mut seen_local = false;
    let mut seen_pairs: std::collections::HashSet<(String, String)> = std::collections::HashSet::new();
    for raw in rows {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) else {
            continue;
        };
        let Some(insight) = v["insight"].as_str().filter(|s| !s.trim().is_empty()) else {
            continue;
        };
        if v["source"].as_str() == Some("local") {
            if seen_local {
                continue;
            }
            seen_local = true;
        }
        let kind = v["kind"]
            .as_str()
            .map(normalize_insight_kind)
            .unwrap_or("insight")
            .to_string();
        if !seen_pairs.insert((kind, insight.to_string())) {
            continue;
        }
        out.push(v);
        if out.len() >= limit {
            break;
        }
    }
    out
}

#[derive(Debug, Clone)]
pub(crate) struct BriefingKindCount {
    pub kind: String,
    pub count: i64,
}

#[derive(Debug, Clone)]
pub(crate) struct BriefingFlagItem {
    pub kind: String,
    pub reason: String,
}

#[derive(Debug, Clone)]
pub(crate) struct BriefingAutoSample {
    pub action: String,
    pub target_id: String,
}

#[derive(Debug, Clone)]
pub(crate) struct BriefingGovernanceSnapshot {
    pub manual_total: i64,
    pub manual_by_kind: Vec<BriefingKindCount>,
    pub top_flags: Vec<BriefingFlagItem>,
    pub unverified_open: i64,
    pub unverified_expired: i64,
    pub review_auto_7d_count: usize,
    pub review_auto_by_action: Vec<BriefingKindCount>,
    pub review_auto_samples: Vec<BriefingAutoSample>,
}

#[derive(Debug, Clone)]
pub(crate) struct BriefingTopicCount {
    pub topic: String,
    pub count: usize,
}

#[derive(Debug, Clone)]
pub(crate) struct BriefingUtilizationSnapshot {
    pub recalled_30d: i64,
    pub active_total: i64,
    pub recall_coverage_pct: Option<i64>,
    pub cited_30d: i64,
    pub cite_collected: bool,
    pub citation_rate_pct: Option<i64>,
    pub re_search_rate_pct: Option<i64>,
    pub rule_chars: usize,
    pub mcp_chars: usize,
    pub injection_total_chars: usize,
    pub freshness_pct: Option<i64>,
    pub claim_coverage_pct: Option<i64>,
    pub gap_topics: Vec<BriefingTopicCount>,
}

#[derive(Debug, Clone)]
pub(crate) struct BriefingInsightItem {
    pub kind: String,
    pub insight: String,
    pub evidence: String,
    pub source: Option<String>,
    pub metrics: Option<serde_json::Value>,
}

#[derive(Debug, Clone)]
pub(crate) struct BriefingCorpusItem {
    pub corpus_type: String,
    pub count: i64,
    pub sample: String,
}

#[derive(Debug, Clone)]
pub(crate) struct BriefingMemoryItem {
    pub mem_type: String,
    pub importance: f64,
    pub title: String,
    pub date: String,
}

#[derive(Debug, Clone)]
pub(crate) struct BriefingSnapshot {
    pub generated_at: String,
    pub mem_new_7d: i64,
    pub corpus_total: i64,
    pub corpus_new_7d: i64,
    pub crystals_total: i64,
    pub anomaly_24h: i64,
    pub governance: BriefingGovernanceSnapshot,
    pub utilization: BriefingUtilizationSnapshot,
    pub insights: Vec<BriefingInsightItem>,
    pub recent_corpus: Vec<BriefingCorpusItem>,
    pub top_memories: Vec<BriefingMemoryItem>,
}

impl BriefingSnapshot {
    pub(crate) fn to_json(&self) -> serde_json::Value {
        let manual_by_kind: Vec<serde_json::Value> = self
            .governance
            .manual_by_kind
            .iter()
            .map(|x| serde_json::json!({ "kind": x.kind, "count": x.count }))
            .collect();
        let top_flags: Vec<serde_json::Value> = self
            .governance
            .top_flags
            .iter()
            .map(|f| serde_json::json!({ "kind": f.kind, "reason": f.reason }))
            .collect();
        let review_auto_by_action: Vec<serde_json::Value> = self
            .governance
            .review_auto_by_action
            .iter()
            .map(|x| serde_json::json!({ "kind": x.kind, "count": x.count }))
            .collect();
        let review_auto_samples: Vec<serde_json::Value> = self
            .governance
            .review_auto_samples
            .iter()
            .map(|s| serde_json::json!({ "action": s.action, "target_id": s.target_id }))
            .collect();
        let gap_topics: Vec<serde_json::Value> = self
            .utilization
            .gap_topics
            .iter()
            .map(|t| serde_json::json!({ "topic": t.topic, "count": t.count }))
            .collect();
        let insights: Vec<serde_json::Value> = self
            .insights
            .iter()
            .map(|i| {
                let mut obj = serde_json::json!({
                    "kind": i.kind,
                    "insight": i.insight,
                    "evidence": i.evidence,
                });
                if let Some(ref src) = i.source {
                    obj["source"] = serde_json::json!(src);
                }
                if let Some(ref m) = i.metrics {
                    obj["metrics"] = m.clone();
                }
                obj
            })
            .collect();
        let recent_corpus: Vec<serde_json::Value> = self
            .recent_corpus
            .iter()
            .map(|c| {
                serde_json::json!({
                    "type": c.corpus_type,
                    "count": c.count,
                    "sample": c.sample,
                })
            })
            .collect();
        let top_memories: Vec<serde_json::Value> = self
            .top_memories
            .iter()
            .map(|m| {
                serde_json::json!({
                    "type": m.mem_type,
                    "importance": m.importance,
                    "title": m.title,
                    "date": m.date,
                })
            })
            .collect();

        serde_json::json!({
            "generated_at": self.generated_at,
            "mem_new_7d": self.mem_new_7d,
            "corpus_total": self.corpus_total,
            "corpus_new_7d": self.corpus_new_7d,
            "crystals_total": self.crystals_total,
            "anomaly_24h": self.anomaly_24h,
            "governance": {
                "manual_total": self.governance.manual_total,
                "manual_by_kind": manual_by_kind,
                "top_flags": top_flags,
                "unverified_open": self.governance.unverified_open,
                "unverified_expired": self.governance.unverified_expired,
                "review_auto_7d_count": self.governance.review_auto_7d_count,
                "review_auto_by_action": review_auto_by_action,
                "review_auto_samples": review_auto_samples,
            },
            "utilization": {
                "recalled_30d": self.utilization.recalled_30d,
                "active_total": self.utilization.active_total,
                "recall_coverage_pct": self.utilization.recall_coverage_pct,
                "cited_30d": self.utilization.cited_30d,
                "cite_collected": self.utilization.cite_collected,
                "citation_rate_pct": self.utilization.citation_rate_pct,
                "re_search_rate_pct": self.utilization.re_search_rate_pct,
                "rule_chars": self.utilization.rule_chars,
                "mcp_chars": self.utilization.mcp_chars,
                "injection_total_chars": self.utilization.injection_total_chars,
                "freshness_pct": self.utilization.freshness_pct,
                "claim_coverage_pct": self.utilization.claim_coverage_pct,
                "gap_topics": gap_topics,
            },
            "insights": insights,
            "recent_corpus": recent_corpus,
            "top_memories": top_memories,
        })
    }
}

fn pct_opt(a: i64, b: i64) -> Option<i64> {
    if b == 0 {
        None
    } else {
        Some(((a as f64 / b as f64) * 100.0).round() as i64)
    }
}

fn fmt_pct_opt(v: Option<i64>) -> String {
    v.map(|p| format!("{p}%")).unwrap_or_else(|| "—".to_string())
}

fn snapshot_governance(m: &Connection) -> BriefingGovernanceSnapshot {
    let mut manual_by_kind: Vec<BriefingKindCount> = Vec::new();
    if let Ok(mut st) = m.prepare(
        "SELECT kind, COUNT(*) AS n FROM flags WHERE status='open' AND kind!='unverified' \
         GROUP BY kind ORDER BY n DESC, kind ASC",
    ) {
        if let Ok(it) = st.query_map([], |r| {
            Ok(BriefingKindCount {
                kind: r.get::<_, String>(0)?,
                count: r.get::<_, i64>(1)?,
            })
        }) {
            for row in it.flatten() {
                manual_by_kind.push(row);
            }
        }
    }
    let manual_total: i64 = manual_by_kind.iter().map(|x| x.count).sum();
    let mut top_flags: Vec<BriefingFlagItem> = Vec::new();
    if !manual_by_kind.is_empty() {
        if let Ok(mut st) = m.prepare(
            "SELECT kind, reason FROM flags WHERE status='open' AND kind!='unverified' \
             ORDER BY created_at DESC LIMIT 6",
        ) {
            if let Ok(it) = st.query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            }) {
                for (kind, reason) in it.flatten() {
                    let r: String = reason.chars().take(70).collect();
                    top_flags.push(BriefingFlagItem { kind, reason: r });
                }
            }
        }
    }
    let uv_open: i64 = m
        .query_row(
            "SELECT COUNT(*) FROM flags WHERE kind='unverified' AND status='open'",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);
    let uv_expired: i64 = m
        .query_row(
            "SELECT COUNT(*) FROM flags WHERE kind='unverified' AND status='expired'",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);

    let since7 = (chrono::Utc::now() - chrono::Duration::days(7))
        .format("%Y-%m-%d %H:%M:%S")
        .to_string();
    let mut arows: Vec<(String, String, String)> = Vec::new();
    if let Ok(mut st) = m.prepare(
        "SELECT ts, IFNULL(action,''), IFNULL(target_id,'') FROM audit_log \
         WHERE user='review_auto' AND ts>=?1 ORDER BY ts DESC",
    ) {
        if let Ok(it) = st.query_map([&since7], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        }) {
            arows.extend(it.flatten());
        }
    }
    let strip = |a: &str| a.strip_prefix("auto.").unwrap_or(a).to_string();
    let mut counts: Vec<(String, usize)> = Vec::new();
    for (_, action, _) in &arows {
        let action = strip(action);
        match counts.iter_mut().find(|(a, _)| a == &action) {
            Some(e) => e.1 += 1,
            None => counts.push((action, 1)),
        }
    }
    counts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let review_auto_by_action = counts
        .into_iter()
        .map(|(kind, count)| BriefingKindCount {
            kind,
            count: count as i64,
        })
        .collect();
    let review_auto_samples = arows
        .iter()
        .take(2)
        .map(|(_, action, target)| BriefingAutoSample {
            action: strip(action),
            target_id: target.chars().take(24).collect(),
        })
        .collect();

    BriefingGovernanceSnapshot {
        manual_total,
        manual_by_kind,
        top_flags,
        unverified_open: uv_open,
        unverified_expired: uv_expired,
        review_auto_7d_count: arows.len(),
        review_auto_by_action,
        review_auto_samples,
    }
}

fn snapshot_utilization(m: &Connection, k: &Connection) -> BriefingUtilizationSnapshot {
    crate::rules_api::guidance_ensure(m);
    let budget = crate::rules_api::rules_budget();
    let rows = crate::rules_api::rules_host_rows(m, budget);
    let (kept, dropped) = crate::rules_api::rules_budget_select(&rows, budget);
    let rule_chars = crate::rules_api::rules_block_markdown_budgeted(&kept, &dropped, budget)
        .chars()
        .count();
    let mcp_chars: usize = crate::mcp_tools::TOOLS
        .iter()
        .map(|t| t.2.chars().count())
        .sum();

    let since30 = (chrono::Utc::now() - chrono::Duration::days(30)).to_rfc3339();
    let active_total: i64 = m
        .query_row(
            "SELECT COUNT(*) FROM memories WHERE status='active'",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);
    let recalled: i64 = k
        .query_row(
            "SELECT COUNT(DISTINCT memory_id) FROM access_log WHERE ts>=?1 AND memory_id<>''",
            [&since30],
            |r| r.get(0),
        )
        .unwrap_or(0);
    let cite_any: i64 = k
        .query_row(
            "SELECT COUNT(*) FROM access_log WHERE source='cite'",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);
    let cited: i64 = k
        .query_row(
            "SELECT COUNT(DISTINCT memory_id) FROM access_log WHERE ts>=?1 AND source='cite' AND memory_id<>''",
            [&since30],
            |r| r.get(0),
        )
        .unwrap_or(0);

    let mut qrows: Vec<(String, String, String)> = Vec::new();
    if let Ok(mut st) = k.prepare("SELECT ts, user, query FROM query_log WHERE ts>=?1") {
        if let Ok(it) = st.query_map([&since30], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        }) {
            qrows.extend(it.flatten());
        }
    }

    let since90 = (chrono::Utc::now() - chrono::Duration::days(90))
        .format("%Y-%m-%d")
        .to_string();
    let health_rows = u4_health_rows(m);
    let (fresh_n, mem_n, cov_n, cov_den) = u4_health_rates(&health_rows, &since90);

    let mut topics: Vec<(String, usize)> = Vec::new();
    if let Some((_, hits)) = u4_re_search_hits(&qrows) {
        for (_, topic) in hits {
            match topics.iter_mut().find(|(t, _)| *t == topic) {
                Some(e) => e.1 += 1,
                None => topics.push((topic, 1)),
            }
        }
    }
    topics.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let gap_topics = topics
        .into_iter()
        .take(3)
        .map(|(topic, count)| BriefingTopicCount {
            topic: topic.chars().take(24).collect(),
            count,
        })
        .collect();

    let re_search_rate_pct = re_search_rate(&qrows).and_then(|(a, b)| pct_opt(a as i64, b as i64));

    BriefingUtilizationSnapshot {
        recalled_30d: recalled,
        active_total,
        recall_coverage_pct: pct_opt(recalled, active_total),
        cited_30d: cited,
        cite_collected: cite_any > 0,
        citation_rate_pct: if cite_any == 0 {
            None
        } else {
            pct_opt(cited, recalled)
        },
        re_search_rate_pct,
        rule_chars,
        mcp_chars,
        injection_total_chars: rule_chars + mcp_chars,
        freshness_pct: pct_opt(fresh_n as i64, mem_n as i64),
        claim_coverage_pct: pct_opt(cov_n as i64, cov_den as i64),
        gap_topics,
    }
}

pub(crate) fn briefing_snapshot(m: &Connection, k: &Connection) -> BriefingSnapshot {
    let since7_rfc = (chrono::Local::now() - chrono::Duration::days(7))
        .format("%Y-%m-%dT%H:%M:%S")
        .to_string();
    let since7_day = (chrono::Local::now() - chrono::Duration::days(7))
        .format("%Y-%m-%d")
        .to_string();

    let mem_new: i64 = m
        .query_row(
            "SELECT COUNT(*) FROM memories WHERE created_at>=?1",
            [&since7_rfc],
            |r| r.get(0),
        )
        .unwrap_or(0);
    let corpus_total: i64 = k
        .query_row("SELECT COUNT(DISTINCT file) FROM chunks", [], |r| r.get(0))
        .unwrap_or(0);
    let corpus_new: i64 = k
        .query_row(
            "SELECT COUNT(DISTINCT file) FROM chunks WHERE date>=?1",
            [&since7_day],
            |r| r.get(0),
        )
        .unwrap_or(0);
    let crystals: i64 = m
        .query_row("SELECT COUNT(*) FROM crystals", [], |r| r.get(0))
        .unwrap_or(0);
    let since24 = (chrono::Utc::now() - chrono::Duration::hours(24))
        .format("%Y-%m-%dT%H:%M:%S+00:00")
        .to_string();
    let anomaly_24h: i64 = k
        .query_row(
            "SELECT COUNT(*) FROM ingest_anomalies WHERE resolved_at='' AND time>=?1",
            [&since24],
            |r| r.get(0),
        )
        .unwrap_or(0);

    let mut recent_corpus = Vec::new();
    if let Ok(mut st) = k.prepare(
        "SELECT type, COUNT(DISTINCT file) AS n, MIN(file) AS sample FROM chunks \
         WHERE date>=?1 GROUP BY type ORDER BY n DESC LIMIT 10",
    ) {
        if let Ok(it) = st.query_map([&since7_day], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
            ))
        }) {
            for (corpus_type, count, sample_raw) in it.flatten() {
                let sample: String = sample_raw.chars().take(60).collect();
                recent_corpus.push(BriefingCorpusItem {
                    corpus_type,
                    count,
                    sample,
                });
            }
        }
    }

    let mut insights = Vec::new();
    if let Ok(mut st) = m.prepare(
        "SELECT content, created_at FROM insights WHERE created_at>=?1 ORDER BY created_at DESC LIMIT 25",
    ) {
        if let Ok(it) = st.query_map([&since7_rfc], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        }) {
            let raws: Vec<String> = it.flatten().map(|(raw, _ts)| raw).collect();
            for v in select_distinct_insights(raws, 5) {
                let kind = normalize_insight_kind(v["kind"].as_str().unwrap_or("insight"))
                    .to_string();
                let body_raw = v["insight"].as_str().unwrap_or("");
                let mut insight: String = body_raw.chars().take(200).collect();
                if body_raw.chars().count() > 200 {
                    insight.push('…');
                }
                let evidence: String = v["evidence"].as_str().unwrap_or("").chars().take(50).collect();
                let source = v["source"].as_str().map(str::to_string);
                let metrics = if v["metrics"].is_object() {
                    Some(v["metrics"].clone())
                } else {
                    None
                };
                insights.push(BriefingInsightItem {
                    kind,
                    insight,
                    evidence,
                    source,
                    metrics,
                });
            }
        }
    }

    let mut top_memories = Vec::new();
    if let Ok(mut st) = m.prepare(
        "SELECT type, importance, title, substr(created_at,1,10) AS d FROM memories \
         WHERE importance>=0.8 ORDER BY created_at DESC LIMIT 8",
    ) {
        if let Ok(it) = st.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, f64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        }) {
            for (mem_type, importance, title_raw, date) in it.flatten() {
                let title: String = title_raw.chars().take(50).collect();
                top_memories.push(BriefingMemoryItem {
                    mem_type,
                    importance,
                    title,
                    date,
                });
            }
        }
    }

    BriefingSnapshot {
        generated_at: chrono::Local::now().format("%Y-%m-%d %H:%M").to_string(),
        mem_new_7d: mem_new,
        corpus_total,
        corpus_new_7d: corpus_new,
        crystals_total: crystals,
        anomaly_24h,
        governance: snapshot_governance(m),
        utilization: snapshot_utilization(m, k),
        insights,
        recent_corpus,
        top_memories,
    }
}

fn render_governance_from_snapshot(gov: &BriefingGovernanceSnapshot, locale: UiLocale) -> String {
    let is_en = matches!(resolve_effective_locale(locale), UiLocale::En);
    let mut body = String::new();
    if gov.manual_by_kind.is_empty() {
        body.push_str(if is_en {
            "- No items requiring your review\n"
        } else {
            "- 无需你处理的事项\n"
        });
    } else {
        let sep = if is_en { " | " } else { " ｜ " };
        let ks = gov
            .manual_by_kind
            .iter()
            .map(|x| format!("{} {}", x.kind, x.count))
            .collect::<Vec<_>>()
            .join(sep);
        if is_en {
            body.push_str(&format!("- Pending review ({ks}) -- needs your confirmation:\n"));
        } else {
            body.push_str(&format!("- 待人工（{ks}）——需要你确认：\n"));
        }
        if gov.top_flags.is_empty() {
            body.push_str(if is_en { "- None\n" } else { "- 无\n" });
        } else {
            for f in &gov.top_flags {
                if is_en {
                    body.push_str(&format!("- 🔻{}: {}\n", f.kind, f.reason));
                } else {
                    body.push_str(&format!("- 🔻{}：{}\n", f.kind, f.reason));
                }
            }
        }
    }

    let auto = if gov.review_auto_7d_count == 0 {
        String::new()
    } else if is_en {
        let by_action = gov
            .review_auto_by_action
            .iter()
            .map(|x| format!("{} {}", x.kind, x.count))
            .collect::<Vec<_>>()
            .join(" | ");
        let samples = gov
            .review_auto_samples
            .iter()
            .map(|s| format!("{} \"{}\"", s.action, s.target_id))
            .collect::<Vec<_>>()
            .join("; ");
        format!(
            "- Auto-resolved: {} in the last 7d ({by_action}) -- spot-check: {samples}\n",
            gov.review_auto_7d_count
        )
    } else {
        let by_action = gov
            .review_auto_by_action
            .iter()
            .map(|x| format!("{} {}", x.kind, x.count))
            .collect::<Vec<_>>()
            .join(" ｜ ");
        let samples = gov
            .review_auto_samples
            .iter()
            .map(|s| format!("{}「{}」", s.action, s.target_id))
            .collect::<Vec<_>>()
            .join("；");
        format!(
            "- 自动处置：近 7 天 {} 条（{by_action}）——请抽查：{samples}\n",
            gov.review_auto_7d_count
        )
    };

    let ref_total = gov.unverified_open + gov.unverified_expired;
    if is_en {
        format!(
            "## 🛠 Governance: Pending review {} | Reference (auto-verifying) {ref_total}\n{body}{auto}\
             - Reference: unverified open {} · expired {} -- auto-expires on schedule, no manual action needed\n\n",
            gov.manual_total, gov.unverified_open, gov.unverified_expired
        )
    } else {
        format!(
            "## 🛠 治理：待人工 {} ｜ 参考（自动核销中）{ref_total}\n{body}{auto}\
             - 参考：unverified 待核 {} · 已到期 {}——到期自动过期，无需逐条处理\n\n",
            gov.manual_total, gov.unverified_open, gov.unverified_expired
        )
    }
}

fn render_utilization_from_snapshot(u: &BriefingUtilizationSnapshot, locale: UiLocale) -> String {
    let is_en = matches!(resolve_effective_locale(locale), UiLocale::En);
    let coverage = fmt_pct_opt(u.recall_coverage_pct);
    let citation = if !u.cite_collected {
        if is_en { "pending".to_string() } else { "待采集".to_string() }
    } else {
        fmt_pct_opt(u.citation_rate_pct)
    };
    let re_search = fmt_pct_opt(u.re_search_rate_pct);
    let freshness = fmt_pct_opt(u.freshness_pct);
    let claim_cov = fmt_pct_opt(u.claim_coverage_pct);

    let gap_line = if u.gap_topics.is_empty() {
        if is_en {
            "Re-searched topics: none\n".to_string()
        } else {
            "被换词重搜的主题：暂无\n".to_string()
        }
    } else if is_en {
        let shown: Vec<String> = u
            .gap_topics
            .iter()
            .map(|t| format!("{} ({}x)", t.topic, t.count))
            .collect();
        format!("Re-searched topics: {}\n", shown.join(" · "))
    } else {
        let shown: Vec<String> = u
            .gap_topics
            .iter()
            .map(|t| format!("{}（{} 次）", t.topic, t.count))
            .collect();
        format!("被换词重搜的主题：{}\n", shown.join(" · "))
    };

    if is_en {
        format!(
            "## 📈 Utilization (Last 30d): Recall coverage {coverage} · Citation rate {citation} · Re-search rate {re_search} · \
             Injection cost rules {} + MCP tools {} = {} chars | Health freshness {freshness} · coverage {claim_cov}\n{gap_line}\n",
            u.rule_chars, u.mcp_chars, u.injection_total_chars
        )
    } else {
        format!(
            "## 📈 利用率（近 30 天）：召回覆盖率 {coverage} · 引用率 {citation} · 重搜率 {re_search} · \
             注入成本 规则区块 {} + MCP 工具定义 {} = {} 字符｜ 健康度 新鲜度 {freshness} · 覆盖度 {claim_cov}\n{gap_line}\n",
            u.rule_chars, u.mcp_chars, u.injection_total_chars
        )
    }
}

pub(crate) fn briefing_render_from_snapshot(snap: &BriefingSnapshot, locale: UiLocale) -> String {
    let eff = resolve_effective_locale(locale);
    let is_en = matches!(eff, UiLocale::En);

    let mut md = if is_en {
        format!(
            "# Shutong · Working Memory Briefing (Last 7d)\n_Generated at {}_\n\n\
             ## 🤖 System Activity (Last 7d): {} corpus ingested ({} total) · {} new memories · {} crystals\n\n",
            snap.generated_at, snap.corpus_new_7d, snap.corpus_total, snap.mem_new_7d, snap.crystals_total
        )
    } else {
        format!(
            "# Shutong · 工作记忆简报（近7天）\n_生成时间 {}_\n\n\
             ## 🤖 系统动态（近7天）：入库 {} 份语料（累计 {}） · 新增 {} 条记忆 · 产出 {} 颗结晶\n\n",
            snap.generated_at, snap.corpus_new_7d, snap.corpus_total, snap.mem_new_7d, snap.crystals_total
        )
    };

    md.push_str(&render_governance_from_snapshot(&snap.governance, eff));
    md.push_str(&render_utilization_from_snapshot(&snap.utilization, eff));

    if snap.anomaly_24h > 0 {
        if is_en {
            md.push_str(&format!(
                "## ⚠️ Zero-output documents in last 24h ({})\n- Silent ingest failures (\"stored but unsearchable\"); POST /api/admin/reprocess with source to reprocess\n\n",
                snap.anomaly_24h
            ));
        } else {
            md.push_str(&format!(
                "## ⚠️ 近 24h 零产出文档（{}）\n- 「存进去了但查不到」的静默失败；POST /api/admin/reprocess 传 source 重灌\n\n",
                snap.anomaly_24h
            ));
        }
    }

    if !snap.insights.is_empty() {
        let mut insight_lines = String::new();
        for item in &snap.insights {
            let badge = localized_insight_kind(&item.kind, eff);
            if is_en {
                if item.evidence.is_empty() {
                    insight_lines.push_str(&format!("- [{badge}] {}\n", item.insight));
                } else {
                    insight_lines.push_str(&format!("- [{badge}] {} ({})\n", item.insight, item.evidence));
                }
            } else {
                insight_lines.push_str(&format!("- [{badge}] {}（{}）\n", item.insight, item.evidence));
            }
        }
        if is_en {
            md.push_str(&format!("## ⚡ Insights ({})\n{insight_lines}\n", snap.insights.len()));
        } else {
            md.push_str(&format!("## ⚡ 洞察（{}）\n{insight_lines}\n", snap.insights.len()));
        }
    }

    if !snap.recent_corpus.is_empty() {
        let mut corpus_lines = String::new();
        for c in &snap.recent_corpus {
            if is_en {
                corpus_lines.push_str(&format!("- **{}** ×{}: {}\n", c.corpus_type, c.count, c.sample));
            } else {
                corpus_lines.push_str(&format!("- **{}** ×{}：{}\n", c.corpus_type, c.count, c.sample));
            }
        }
        if is_en {
            md.push_str(&format!("## New Corpus (Last 7d) ({})\n{corpus_lines}\n", snap.corpus_new_7d));
        } else {
            md.push_str(&format!("## 近7天新增语料（{}）\n{corpus_lines}\n", snap.corpus_new_7d));
        }
    }

    if !snap.top_memories.is_empty() {
        let mut top_lines = String::new();
        for mem in &snap.top_memories {
            top_lines.push_str(&format!(
                "- [{}|{}] {} ({})\n",
                mem.mem_type, mem.importance, mem.title, mem.date
            ));
        }
        if is_en {
            md.push_str(&format!("## High-Importance Memories\n{top_lines}"));
        } else {
            md.push_str(&format!("## 高重要性记忆\n{top_lines}"));
        }
    }

    md
}

pub(crate) fn briefing_render_for_locale(m: &Connection, k: &Connection, locale: UiLocale) -> String {
    let snap = briefing_snapshot(m, k);
    briefing_render_from_snapshot(&snap, locale)
}

pub(crate) fn briefing_render(m: &Connection, k: &Connection) -> String {
    briefing_render_for_locale(m, k, UiLocale::ZhCn)
}

// ═══ ：简报治理段两栏化 + 利用率四率 ═══
/// 查询串归一化（trim + 小写 + 连续空白压成一个空格）——重搜率判定的「同一查询」
/// 口径：归一化后相等=同一查询的等价形（大小写/多空格差异），不算换词再查。
fn u4_norm_query(q: &str) -> String {
    q.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}

/// 结合字符重叠度判断相邻查询是否为换词重搜，避免将无关查询计入。
const U4_RESEARCH_SIM: f64 = 0.4;

/// 字符二元组集合——对「归一化文本去掉所有空格后的字符串」取相邻两字符的集合
/// （长度 1 的串返回它自己这一个元素；空串返回空集）。重搜率「换词/改词」相似度的
/// 度量基底：措辞相近的改写二元组大量重合，无关并行多查几乎不重合。
fn u4_bigrams(s: &str) -> std::collections::HashSet<String> {
    let compact: String = s.chars().filter(|c| !c.is_whitespace()).collect();
    let mut out = std::collections::HashSet::new();
    let chars: Vec<char> = compact.chars().collect();
    if chars.len() == 1 {
        out.insert(compact);
        return out;
    }
    for w in chars.windows(2) {
        out.insert(w.iter().collect::<String>());
    }
    out
}

/// Jaccard 相似度 = |A∩B| ÷ |A∪B|（并集为空返回 0.0）。
fn u4_jaccard(a: &std::collections::HashSet<String>, b: &std::collections::HashSet<String>) -> f64 {
    let inter = a.intersection(b).count();
    let union = a.len() + b.len() - inter;
    if union == 0 { return 0.0; }
    inter as f64 / union as f64
}

/// 重搜率（纯函数可测）——短窗内换词再查的查询占比（检索可能没一次打中的信号）。
/// 输入 (ts, user, query) 原始行（ts 为 RFC3339 字符串），返回（换词再查的查询数,
/// 总查询数）；无可解析行返回 None。口径（U4 最终版，替换「任意不同文本」与「结果
/// 为空才算未命中」两个不可用口径，出处见 U4_RESEARCH_SIM）：按解析后的时间升序，
/// 对每条 a 若存在更早的 b 满足「同 user（空串也当作一个 key）」且
/// 「0 < t_a − t_b ≤ 120 秒」且「归一化文本不同」且「字符二元组 Jaccard ≥
/// U4_RESEARCH_SIM——措辞相近的改写才算换词，排除 agent 并行的无关多查」→
/// a 计 1（一条只计一次）；分母=窗内可解析的查询总数；ts 解析不了的行整行跳过
/// （不进总数）。窗口内行数千级，双层循环足够。
pub(crate) fn re_search_rate(rows: &[(String, String, String)]) -> Option<(usize, usize)> {
    let (total, hits) = u4_re_search_hits(rows)?;
    Some((hits.len(), total))
}

/// 换词重搜的配对判定（纯函数，`re_search_rate` 与缺口主题共用的唯一口径）——
/// 口径全文见 `re_search_rate` 文档注释，此处不另立规则。返回（可解析查询总数, 命中
/// 列表）；命中列表每项为 (换词再查的那条 a 的下标, 被配到的更早那条 b 的归一化文本)，
/// a 的下标指按解析时间升序排好后的序。同一条 a 命中多个 b 时取时间最早的那个 b
/// （b 的文本即缺口主题，归一化去空白）。无可解析行返回 None。
fn u4_re_search_hits(rows: &[(String, String, String)]) -> Option<(usize, Vec<(usize, String)>)> {
    let mut parsed: Vec<(chrono::DateTime<chrono::Utc>, &str, &str)> = rows.iter()
        .filter_map(|(ts, user, q)| {
            chrono::DateTime::parse_from_rfc3339(ts).ok()
                .map(|t| (t.with_timezone(&chrono::Utc), user.as_str(), q.as_str()))
        }).collect();
    if parsed.is_empty() { return None; }
    parsed.sort_by(|a, b| a.0.cmp(&b.0));
    let total = parsed.len();
    let win = chrono::Duration::seconds(120);
    // 每行预取字符二元组集合（归一化去空格后），「换词/改词」相似度判定用
    let grams: Vec<std::collections::HashSet<String>> = parsed.iter()
        .map(|(_, _, q)| u4_bigrams(&u4_norm_query(q))).collect();
    let mut hits: Vec<(usize, String)> = Vec::new();
    for i in 1..total {
        let (ta, ua, qa) = parsed[i];
        let hit = parsed[..i].iter().zip(grams[..i].iter()).position(|((tb, ub, qb), gb)| {
            *ub == ua && *tb < ta && ta - *tb <= win
                && u4_norm_query(qa) != u4_norm_query(*qb)
                && u4_jaccard(&grams[i], gb) >= U4_RESEARCH_SIM
        });
        // 主题文本=归一化再去掉全部空白（与 u4_bigrams 的紧凑串同基底：「索引 重构」与
                // 「索引重建」改写前的主题都记作「索引重构」，否则同一主题被空格拆成两个）
        if let Some(j) = hit {
            let topic: String = u4_norm_query(parsed[j].2).chars()
                .filter(|c| !c.is_whitespace()).collect();
            hits.push((i, topic));
        }
    }
    Some((total, hits))
}

/// 缺口主题（纯函数）——每个换词重搜命中取较早那条查询（归一化去空白）为主题，
/// 按出现次数降序、并列按主题文本升序，最多 3 个。无查询返回「暂无」；无命中也返回
/// 「暂无」。整行以换行结尾（缺口主题行自成一行，紧随利用率行）。
#[cfg_attr(not(test), allow(dead_code))]
fn u4_gap_topics_line(rows: &[(String, String, String)]) -> String {
    let mut topics: Vec<(String, usize)> = Vec::new();
    if let Some((_, hits)) = u4_re_search_hits(rows) {
        for (_, topic) in hits {
            match topics.iter_mut().find(|(t, _)| *t == topic) {
                Some(e) => e.1 += 1,
                None => topics.push((topic, 1)),
            }
        }
    }
    topics.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let shown: Vec<String> = topics.iter().take(3)
        .map(|(t, n)| format!("{}（{n} 次）", t.chars().take(24).collect::<String>()))
        .collect();
    if shown.is_empty() { return "被换词重搜的主题：暂无\n".to_string(); }
    format!("被换词重搜的主题：{}\n", shown.join(" · "))
}

/// 治理段（总是出现，含全 0 态）——「待人工」= open 且 kind!='unverified'（需要
/// 人确认的 duplicate/stale 等）；「参考」= unverified 的 open+expired（系统每日自动
/// 核销、到期自动过期，人不必逐条处理，与待人工分栏防淹没）。表缺失/查询失败按 0 计。
#[cfg_attr(not(test), allow(dead_code))]
fn u4_governance_section(m: &Connection) -> String {
    // 待人工：逐 kind 计数（n 降序、并列按 kind 升序——输出确定性）
    let mut kinds: Vec<(String, i64)> = Vec::new();
    if let Ok(mut st) = m.prepare(
        "SELECT kind, COUNT(*) AS n FROM flags WHERE status='open' AND kind!='unverified' \
         GROUP BY kind ORDER BY n DESC, kind ASC") {
        if let Ok(it) = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))) {
            for row in it.flatten() { kinds.push(row); }
        }
    }
    let manual_total: i64 = kinds.iter().map(|(_, n)| *n).sum();
    let mut body = String::new();
    if kinds.is_empty() {
        // 待人工 0：明细只出一行（统筹验收简化文案——不出「需要你确认」的空壳标题）
        body.push_str("- 无需你处理的事项\n");
    } else {
        let ks = kinds.iter().map(|(k, n)| format!("{k} {n}")).collect::<Vec<_>>().join(" ｜ ");
        body.push_str(&format!("- 待人工（{ks}）——需要你确认：\n"));
        // 明细：同一过滤条件，最近优先，最多 6 行，reason 截 70 字（同旧口径）
        let mut shown = 0usize;
        if let Ok(mut st) = m.prepare(
            "SELECT kind, reason FROM flags WHERE status='open' AND kind!='unverified' \
             ORDER BY created_at DESC LIMIT 6") {
            if let Ok(it) = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))) {
                for (kind, reason) in it.flatten() {
                    let r: String = reason.chars().take(70).collect();
                    body.push_str(&format!("- 🔻{kind}：{r}\n"));
                    shown += 1;
                }
            }
        }
        if shown == 0 { body.push_str("- 无\n"); }
    }
    // 参考：unverified 的 open（待核）与 expired（已到期）之和
    let uv_open: i64 = m.query_row(
        "SELECT COUNT(*) FROM flags WHERE kind='unverified' AND status='open'", [], |r| r.get(0))
        .unwrap_or(0);
    let uv_expired: i64 = m.query_row(
        "SELECT COUNT(*) FROM flags WHERE kind='unverified' AND status='expired'", [], |r| r.get(0))
        .unwrap_or(0);
    // 自动处置抽查——近 7 天 audit_log 里 user='review_auto' 的行为 0 不出行。
    // audit_on 写的 ts 是 datetime('now')（YYYY-MM-DD HH:MM:SS），起点同格式字符串比较。
    let since7 = (chrono::Utc::now() - chrono::Duration::days(7)).format("%Y-%m-%d %H:%M:%S")
        .to_string();
    let mut arows: Vec<(String, String, String)> = Vec::new();
    if let Ok(mut st) = m.prepare(
        "SELECT ts, IFNULL(action,''), IFNULL(target_id,'') FROM audit_log \
         WHERE user='review_auto' AND ts>=?1 ORDER BY ts DESC") {
        if let Ok(it) = st.query_map([&since7], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
        }) { arows.extend(it.flatten()); }
    }
    let auto = u4_review_auto_line(&arows).unwrap_or_default();

    format!(
        "## 🛠 治理：待人工 {manual_total} ｜ 参考（自动核销中）{}\n{body}{auto}\
         - 参考：unverified 待核 {uv_open} · 已到期 {uv_expired}——到期自动过期，无需逐条处理\n\n",
        uv_open + uv_expired)
}

/// 自动处置抽查行（纯函数）——输入窗内 (ts, action, target_id) 行（新→旧，
/// 调用方已按 7 天窗筛过），输出 `- 自动处置：近 7 天 {n} 条（{action 计数}）——请抽查：
/// {action}「{target 截 24 字}」；{第二条同式}` + 换行；按 action 计数（n 降序、并列按
/// action 升序）；行数为 0 返回 None（整行不出现）。audit_log 的 action 带
/// `auto.` 前缀（如 `auto.archive_crystal`），渲染与计数时去掉该前缀。
#[cfg_attr(not(test), allow(dead_code))]
fn u4_review_auto_line(rows: &[(String, String, String)]) -> Option<String> {
    if rows.is_empty() { return None; }
    let strip = |a: &str| a.strip_prefix("auto.").unwrap_or(a).to_string();
    let mut counts: Vec<(String, usize)> = Vec::new();
    for (_, action, _) in rows {
        let action = strip(action);
        match counts.iter_mut().find(|(a, _)| a == &action) {
            Some(e) => e.1 += 1,
            None => counts.push((action, 1)),
        }
    }
    counts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let by_action = counts.iter().map(|(a, n)| format!("{a} {n}")).collect::<Vec<_>>().join(" ｜ ");
    let samples: Vec<String> = rows.iter().take(2)
        .map(|(_, action, target)| {
            let action = strip(action);
            let t: String = target.chars().take(24).collect();
            format!("{action}「{t}」")
        }).collect();
    Some(format!("- 自动处置：近 7 天 {} 条（{by_action}）——请抽查：{}\n", rows.len(), samples.join("；")))
}

/// 利用率段（整段一行）——近 30 天四率：召回覆盖率（30 天内被 access_log 召回的
/// 去重记忆数 ÷ active 记忆数）/ 引用率（30 天内 cite 的去重记忆数 ÷ 召回记忆数；全表
/// 无 cite 行=U5 引用采集未落地，显示「待采集」而非 0%）/ 重搜率（120 秒窗内换词
/// 再查的查询占比——检索可能没一次打中的信号；U4 最终口径=字符二元组 Jaccard ≥ 0.4
/// 的相近改写，排除 agent 并行的无关多查）
/// / 注入成本（预算取舍后的规则区块字符数 + MCP 工具定义字符数）。单行是为了 U1 的
/// briefing_preview_clip 按行边界截断时整段要么保留要么让位，不出现半段。
#[cfg_attr(not(test), allow(dead_code))]
fn u4_utilization_section(m: &Connection, k: &Connection) -> String {
    // 注入成本：先保证 guidance_rules 表在（旧库缺表不炸），再按预算取舍后量字符
    crate::rules_api::guidance_ensure(m);
    let budget = crate::rules_api::rules_budget();
    let rows = crate::rules_api::rules_host_rows(m, budget);
    let (kept, dropped) = crate::rules_api::rules_budget_select(&rows, budget);
    let rule_chars = crate::rules_api::rules_block_markdown_budgeted(&kept, &dropped, budget)
        .chars().count();
    // MCP 工具定义字符数：TOOLS 三元组第三列（inputSchema JSON 文本）求和
    let mcp_chars: usize = crate::mcp_tools::TOOLS.iter().map(|t| t.2.chars().count()).sum();

    // 30 天窗：RFC3339 UTC 字符串比较即时序（生产 access_log/query_log.ts 同格式）
    let since30 = (chrono::Utc::now() - chrono::Duration::days(30)).to_rfc3339();
    let active_total: i64 = m.query_row(
        "SELECT COUNT(*) FROM memories WHERE status='active'", [], |r| r.get(0)).unwrap_or(0);
    let recalled: i64 = k.query_row(
        "SELECT COUNT(DISTINCT memory_id) FROM access_log WHERE ts>=?1 AND memory_id<>''",
        [&since30], |r| r.get(0)).unwrap_or(0);
    // 引用率的「待采集」闸门看全表 cite（历史行也算已采集），窗口才参与分子
    let cite_any: i64 = k.query_row(
        "SELECT COUNT(*) FROM access_log WHERE source='cite'", [], |r| r.get(0)).unwrap_or(0);
    let cited: i64 = k.query_row(
        "SELECT COUNT(DISTINCT memory_id) FROM access_log WHERE ts>=?1 AND source='cite' AND memory_id<>''",
        [&since30], |r| r.get(0)).unwrap_or(0);
    let pct = |a: i64, b: i64| -> String {
        if b == 0 { "—".to_string() }
        else { format!("{}%", ((a as f64 / b as f64) * 100.0).round() as i64) }
    };
    let coverage = pct(recalled, active_total);
    let citation = if cite_any == 0 { "待采集".to_string() } else { pct(cited, recalled) };

    let mut qrows: Vec<(String, String, String)> = Vec::new();
    if let Ok(mut st) = k.prepare("SELECT ts, user, query FROM query_log WHERE ts>=?1") {
        if let Ok(it) = st.query_map([&since30], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
        }) { qrows.extend(it.flatten()); }
    }
    // 健康度（活跃记忆的新鲜度/覆盖度）；旧库缺列静默降级（缺列按「—」）
    let since90 = (chrono::Utc::now() - chrono::Duration::days(90)).format("%Y-%m-%d").to_string();
    let health_rows = u4_health_rows(m);
    let (fresh_n, mem_n, cov_n, cov_den) = u4_health_rates(&health_rows, &since90);
    let health = format!("｜ 健康度 新鲜度 {} · 覆盖度 {}", pct(fresh_n as i64, mem_n as i64),
        pct(cov_n as i64, cov_den as i64));
    let gap_line = u4_gap_topics_line(&qrows);

    let re_search = match re_search_rate(&qrows) {
        None => "—".to_string(), // 窗内无查询记录，无从算起
        Some((a, b)) => pct(a as i64, b as i64),
    };

    format!(
        "## 📈 利用率（近 30 天）：召回覆盖率 {coverage} · 引用率 {citation} · 重搜率 {re_search} · \
         注入成本 规则区块 {rule_chars} + MCP 工具定义 {mcp_chars} = {} 字符{health}\n{gap_line}\n",
        rule_chars + mcp_chars)
}

/// 健康度输入行（活跃记忆的 created_at, last_confirmed, claim_status）——
/// 后两列旧库可能缺：缺列时该列恒为 None（调用方按「无从算起」降级）。表缺/查询失败
/// 返回空 Vec。
fn u4_health_rows(m: &Connection) -> Vec<(String, Option<String>, Option<String>)> {
    let col = |name: &str| m.prepare(&format!("SELECT {name} FROM memories WHERE 0")).is_ok();
    let (lc, cs) = (col("last_confirmed"), col("claim_status"));
    let sql = format!(
        "SELECT IFNULL(created_at,''), {}, {} FROM memories WHERE status='active' ORDER BY rowid",
        if lc { "last_confirmed" } else { "NULL" },
        if cs { "claim_status" } else { "NULL" });
    let mut out: Vec<(String, Option<String>, Option<String>)> = Vec::new();
    if let Ok(mut st) = m.prepare(&sql) {
        if let Ok(it) = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?,
            r.get::<_, Option<String>>(2)?))) { out.extend(it.flatten()); }
    }
    out
}

/// 健康度两率（纯函数）——输入 (created_at, last_confirmed, claim_status) 行与
/// 90 天起点（YYYY-MM-DD），返回（新鲜分子, 新鲜分母, 覆盖分子, 覆盖分母）。新鲜=
/// created_at 或（非空）last_confirmed 的日期（截 10 字）≥ 起点；覆盖=claim_status 为
/// asserted/corroborated；覆盖分母只数 claim_status 列有值可读的行（旧库缺列=0 → 显示
/// 「—」）。空行不进任何分子分母。
fn u4_health_rates(rows: &[(String, Option<String>, Option<String>)], since90: &str) -> (usize, usize, usize, usize) {
    let day = |v: &str| -> String { v.chars().take(10).collect() };
    let (mut fresh, mut covered, mut cov_den) = (0usize, 0usize, 0usize);
    for (created, confirmed, claim) in rows {
        let by_created = day(created).as_str() >= since90;
        let by_confirmed = confirmed.as_deref().map(|c| !c.is_empty() && day(c).as_str() >= since90).unwrap_or(false);
        if by_created || by_confirmed { fresh += 1; }
        if let Some(c) = claim {
            cov_den += 1;
            if c == "asserted" || c == "corroborated" { covered += 1; }
        }
    }
    (fresh, rows.len(), covered, cov_den)
}

#[cfg(test)]
mod select_distinct_insights_tests {
    use super::select_distinct_insights;

    #[test]
    fn skips_invalid_collapses_local_dedups_pairs_and_respects_limit() {
        let rows = vec![
            "not json".to_string(),
            serde_json::json!({"kind": "动态", "insight": ""}).to_string(),
            serde_json::json!({"kind": "动态", "insight": "   "}).to_string(),
            serde_json::json!({"kind": "动态", "insight": "local newest", "source": "local"}).to_string(),
            serde_json::json!({"kind": "动态", "insight": "local older", "source": "local"}).to_string(),
            serde_json::json!({"kind": "跨域", "insight": "dup insight", "source": "insight_scan"}).to_string(),
            serde_json::json!({"kind": "跨域", "insight": "dup insight", "source": "insight_scan"}).to_string(),
            serde_json::json!({"insight": "default kind insight"}).to_string(),
            serde_json::json!({"kind": "风险", "insight": "should be cut by limit"}).to_string(),
        ];

        let selected = select_distinct_insights(rows, 3);
        assert_eq!(selected.len(), 3);
        assert_eq!(selected[0]["insight"].as_str(), Some("local newest"));
        assert_eq!(selected[1]["insight"].as_str(), Some("dup insight"));
        assert_eq!(selected[2]["insight"].as_str(), Some("default kind insight"));
        assert!(select_distinct_insights(vec![], 0).is_empty());

        let equiv_rows = vec![
            serde_json::json!({"kind": "activity", "insight": "same insight"}).to_string(),
            serde_json::json!({"kind": "动态", "insight": "same insight"}).to_string(),
        ];
        let deduped = select_distinct_insights(equiv_rows, 5);
        assert_eq!(deduped.len(), 1, "activity and 动态 with same text should deduplicate");
    }
}

// ═══ ：Router 级中间件直测——serve 迁出后 remote_auth_mw 可构造探针 Router
// 直测（H4 一役暴露的缺口补齐）。断言语义= 产品定案（单用户：远程 owner 会话=全权）。 ═══
#[cfg(test)]
pub(crate) mod e1b_remote_auth_mw_direct_tests {
    use super::*;
    use axum::body::Body;
    use axum::routing::{get, post};
    use tower::ServiceExt;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    fn probe_router() -> axum::Router {
        axum::Router::new()
            .route("/api/memories", post(|| async { "API" }))
            .route("/ui", get(|| async { "SHELL" }))
            .route("/docs", get(|| async { "DOCS" }))
            .route("/api/v2/remote/status", get(|| async { "MGMT" }))
            .route("/api/sync/push", post(|| async { "SYNC" }))
            .layer(axum::middleware::from_fn(remote_auth_mw))
    }

    fn req(method: &str, uri: &str, hdrs: &[(&str, &str)]) -> axum::http::Request<Body> {
        let mut b = axum::http::Request::builder().method(method).uri(uri);
        for (k, v) in hdrs { b = b.header(*k, *v); }
        // 本机口径必须带 localhost Host
        if !hdrs.iter().any(|(k, _)| *k == "host") && !hdrs.iter().any(|(k, _)| *k == "cf-connecting-ip") {
            b = b.header("host", "localhost");
        }
        b.extension(axum::extract::ConnectInfo::<std::net::SocketAddr>(
            "127.0.0.1:55555".parse().unwrap()))
            .body(Body::empty()).unwrap()
    }

    // C4 告警清理：删除本 mod 零引用的 pin_home(tag) 死代码（e1b 各测试体内联钉定；
    // 其余 pin_home 是别的测试 mod 的同名本地助手，各有调用方，不受影响）

    #[tokio::test]
    async fn e1b_uninitialized_rejects_and_exempt_passes() {
        let _g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_e1b_u_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        // 未初始化：非豁免面 403；豁免面（/ui 壳）放行
        let app = probe_router();
        let r = app.clone().oneshot(req("POST", "/api/memories", &[])).await.unwrap();
        assert_eq!(r.status(), 403, "未初始化非豁免面须 403");
        let r = app.oneshot(req("GET", "/ui", &[])).await.unwrap();
        assert_eq!(r.status(), 200, "页面壳豁免不受初始化态约束");
    }

    #[tokio::test]
    async fn e1b_credential_matrix_local_and_external() {
        let _g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_e1b_c_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        // 初始化 + 铸会话
        let af = auth_file();
        let mut a = serde_json::json!({"root_user": "root"});
        a["salt"] = serde_json::json!("s1");
        a["hash"] = serde_json::json!(pbkdf2_sha256("p", "s1", pbkdf2_iters()));
        save_auth_at(&af, &a).unwrap();
        let tok = auth_session_issue_at(&af, "root", "e1b", now_unix()).unwrap();

        let app = probe_router();
        // ① 已初始化+无凭据 → 401
        let r = app.clone().oneshot(req("POST", "/api/memories", &[])).await.unwrap();
        assert_eq!(r.status(), 401);
        // ② 本机会话凭据 → API 放行
        let r = app.clone().oneshot(req("POST", "/api/memories",
            &[("x-shutong-key", tok.as_str())])).await.unwrap();
        assert_eq!(r.status(), 200);
        // ③ 外部（cf 头）+ owner 会话 + 管理面 → 200（ 产品语义定案：远程 owner=全权，
        // H4 已撤销——断言现行为防未来无据收紧/放宽）
        let r = app.clone().oneshot(req("GET", "/api/v2/remote/status",
            &[("cf-connecting-ip", "203.0.113.7"), ("x-shutong-key", tok.as_str())])).await.unwrap();
        assert_eq!(r.status(), 200, "远程 owner 会话进管理面=0.6.83 定案行为");
        // ④ 外部裸访 /docs（非豁免）→ 401
        let r = app.clone().oneshot(req("GET", "/docs",
            &[("cf-connecting-ip", "203.0.113.7")])).await.unwrap();
        assert_eq!(r.status(), 401);
        // ⑤ 本机 /docs → 200
        let r = app.oneshot(req("GET", "/docs", &[])).await.unwrap();
        assert_eq!(r.status(), 200);
    }

    /// /api/sync/* 外部 Bearer 可达性——tokens.json Bearer 是同步面专用凭据，
    /// 修复前外部矩阵只认 x-shutong-key 通道（extract_remote_key 不解析 Authorization
    /// 头），成员设备经隧道远程同步被整体 401 架空。放行空间收口在 handler
    /// （sync_bearer_auth 逐请求读盘 + token_space_allowed），middleware 只认凭据形态。
    #[tokio::test]
    async fn t7_external_bearer_reaches_sync_face() {
        let _g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_e1b_t7s_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        // 初始化 + 铸同步令牌（tokens.json v1 平铺形态）
        let mut a = serde_json::json!({"root_user": "root"});
        a["salt"] = serde_json::json!("s1");
        a["hash"] = serde_json::json!(pbkdf2_sha256("p", "s1", pbkdf2_iters()));
        save_auth_at(&auth_file(), &a).unwrap();
        std::fs::write(crate::conn::data_file("tokens.json"),
            serde_json::json!({"SYNC-TOKEN-t7": {"user": "member", "role": "editor",
                "spaces": ["default"], "created": "2026-10-14"}}).to_string()).unwrap();

        let app = probe_router();
        // ① 外部 + 有效 Bearer → /api/sync/push 放行（修前恒 401）
        let r = app.clone().oneshot(req("POST", "/api/sync/push",
            &[("cf-connecting-ip", "203.0.113.9"), ("authorization", "Bearer SYNC-TOKEN-t7")]))
            .await.unwrap();
        assert_eq!(r.status(), 200, "外部 Bearer 须能达 /api/sync/*（空间收口在 handler）");
        // ② 外部 + 未知 Bearer → 401（middleware 凭据链照旧把关）
        let r = app.clone().oneshot(req("POST", "/api/sync/push",
            &[("cf-connecting-ip", "203.0.113.9"), ("authorization", "Bearer WRONG")]))
            .await.unwrap();
        assert_eq!(r.status(), 401, "未知令牌仍 401");
        // ③ 放行仅限 /api/sync/ 前缀：同 Bearer 打普通 API 面仍 401（外部矩阵照旧）
        let r = app.clone().oneshot(req("POST", "/api/memories",
            &[("cf-connecting-ip", "203.0.113.9"), ("authorization", "Bearer SYNC-TOKEN-t7")]))
            .await.unwrap();
        assert_eq!(r.status(), 401, "Bearer 放行不外溢到非 sync 面");
        // ④ 管理面不受影响：Bearer 打 /api/v2/remote/* 仍 403
        let r = app.clone().oneshot(req("GET", "/api/v2/remote/status",
            &[("cf-connecting-ip", "203.0.113.9"), ("authorization", "Bearer SYNC-TOKEN-t7")]))
            .await.unwrap();
        assert_eq!(r.status(), 403, "管理面仍拒 Bearer");
        // 钉定目录不回收（env 一致性约束：ST_HOME 仍指向它，后续未钉定测试要能解析）
    }
}


#[cfg(test)]
pub(crate) mod log_audit_tests {
    use super::*;
    use crate::log::{kernel_log_tail, log_path_override_get, LOG_ROTATE_BYTES};
    use crate::rules_api::ST_HOME_TEST_LOCK;

    /// G3 A 方案双通道物理隔离：ST_HOME 钉到弃子目录（st_log_sacrifice_*），线程级日志
    /// 覆盖指向本测试私有目录（st_log_*）——外来写者（不持锁的并发测试线程/遗留后台线程）
    /// 经 log_event→data_file→ST_HOME 动态解析全落弃子目录，本线程所有 log_event 与断言
    /// 读写经 override 走私有目录，两条通道互不可见。
    /// 锁上移到 attempt/测试体（pin_home 不再自持——与持锁 attempt 嵌套会非重入死锁）；
    /// attempt 重试重复 set 幂等无害。
    fn pin_home() -> String {
        let sacrifice = std::env::temp_dir().join(format!("st_log_sacrifice_{}", &uuid_v4()[..8]));
        let dir = std::env::temp_dir().join(format!("st_log_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&sacrifice).unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", sacrifice.to_str().unwrap());
        let d = dir.to_string_lossy().to_string();
        crate::log::log_path_override_set(Some(format!("{d}/logs/kernel.log")));
        d
    }

    /// ST_HOME 是进程级环境变量：并行测试中其他 fixture 也会 set_var（如 remember fixture）。
    /// 每次尝试全程持 ST_HOME_TEST_LOCK——重试只是
    /// 兜底不是根治；闭包内 pin_home 已不自持锁，无嵌套死锁。
    fn attempt(mut f: impl FnMut() -> Option<()>) {
        for _ in 0..3 {
            let _g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            if f().is_some() { return; }
        }
        panic!("隔离 ST_HOME 三次尝试均未通过（并行 set_var 竞态）");
    }

    // ── L1-1：log_event JSONL 写入 + 大小轮转 ──

    #[test]
    fn log_event_appends_jsonl_with_ts_level_scope_msg() {
        attempt(|| {
            pin_home();
            let p = log_path_override_get();
            log_event("warn", "db-write", "测试写入一");
            crate::log::log_flush_wait(2000);
            log_event("info", "http", "POST /api/x 200 5ms");
            crate::log::log_flush_wait(2000);
            let t = std::fs::read_to_string(&p).ok()?;
            let vals: Vec<serde_json::Value> = t.lines()
                .filter_map(|l| serde_json::from_str(l).ok()).collect();
            // 标记扫描（其他测试线程可能借同目录插入行，位置断言不稳）
            let w = vals.iter().find(|v| v["msg"] == "测试写入一")?;
            assert_eq!(w["level"], "warn");
            assert_eq!(w["scope"], "db-write");
            let i = vals.iter().find(|v| v["msg"] == "POST /api/x 200 5ms")?;
            assert_eq!(i["level"], "info");
            assert_eq!(i["scope"], "http");
            assert!(i["ts"].as_str().unwrap().contains("T"), "ts 应为 RFC3339 形态: {i}");
            Some(())
        });
    }

    /// 异步落盘架构——多线程并发 submit 全部收敛落盘且 flush 后可读
    ///（通道串行化保证无 interleaving 撕行：每行独立 write_all）
    #[test]
    fn log_async_multithread_submit_all_land() {
        attempt(|| {
            pin_home();
            let p = log_path_override_get();
            let mut hs = vec![];
            for t in 0..4 {
                let pp = p.clone();
                hs.push(std::thread::spawn(move || {
                    // thread_local 覆盖不随线程传播：子线程显式钉同一文件
                    crate::log::log_path_override_set(Some(pp));
                    for i in 0..50 {
                        log_event("info", "t143", &format!("并发写入 t{t}-i{i}"));
                    }
                }));
            }
            for h in hs { h.join().unwrap(); }
            crate::log::log_flush_wait(3000);
            let t = std::fs::read_to_string(&p).ok()?;
            for x in 0..4 {
                if !t.contains(&format!("并发写入 t{x}-i49")) { return None; }
            }
            // 全部行是合法 JSONL（无撕行）
            assert!(t.lines().all(|l| serde_json::from_str::<serde_json::Value>(l).is_ok()));
            Some(())
        });
    }

    #[test]
    fn log_rotation_keeps_three_generations() {
        attempt(|| {
            pin_home();
            let p = log_path_override_get();
            std::fs::create_dir_all(Path::new(&p).parent().unwrap()).unwrap();
            // 预置 .1/.2 两代旧日志；当前文件 set_len 到 >10MB 触发轮转
            std::fs::write(format!("{p}.1"), "gen-one").unwrap();
            std::fs::write(format!("{p}.2"), "gen-two").unwrap();
            let f = std::fs::OpenOptions::new().create(true).write(true).open(&p).unwrap();
            f.set_len(LOG_ROTATE_BYTES + 1).unwrap();
            drop(f);
            log_event("warn", "rotate", "触发轮转后写入");
            crate::log::log_flush_wait(2000);
            let cur = std::fs::read_to_string(&p).ok()?;
            if !cur.contains("触发轮转后写入") { return None; } // 写入被竞态劫走，换目录重试
            // 到此=轮转确已发生，后续断言从严：.2 被删、.1→.2、当前→.1 → 共保留 3 份
            assert_eq!(std::fs::read_to_string(format!("{p}.2")).unwrap(), "gen-one");
            let meta = std::fs::metadata(format!("{p}.1")).unwrap();
            assert_eq!(meta.len(), LOG_ROTATE_BYTES + 1, "旧 10MB 文件应滚到 .1");
            assert!(cur.len() < 1024, "新文件应重置为小文件");
            Some(())
        });
    }

    // ── L1-2：kernel_log 端点过滤逻辑 ──

    #[test]
    fn kernel_log_tail_filters_level_query_and_orders_newest_first() {
        let _g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        pin_home();
        let p = log_path_override_get();
        std::fs::create_dir_all(Path::new(&p).parent().unwrap()).unwrap();
        let mk = |level: &str, scope: &str, msg: &str| serde_json::json!(
            {"ts": "2026-09-24T00:00:00+00:00", "level": level, "scope": scope, "msg": msg}).to_string();
        // .1 = 旧代（更早的一条）；kernel.log = 三条
        std::fs::write(format!("{p}.1"), mk("warn", "queue", "lag behind") + "\n").unwrap();
        std::fs::write(&p, [
            mk("info", "http", "GET boot"),
            mk("warn", "db-write", "旧文件错误"),
            mk("error", "panic", "boom at main.rs:1"),
        ].join("\n") + "\n").unwrap();
        // level 精确过滤（：本测试线程写入经线程级 override 钉在本测试目录，还原总数断言）
        assert_eq!(kernel_log_tail(&p, "warn", "", 10).len(), 2, "warn 精确命中 2 条");
        assert!(kernel_log_tail(&p, "client", "", 10).is_empty(), "无 client 级别 → 空");
        // 全量含 .1 旧代，最新在前
        let all = kernel_log_tail(&p, "", "", 10);
        assert_eq!(all.len(), 4, "应含 .1 旧代共 4 条");
        assert_eq!(all[0]["msg"], "boom at main.rs:1", "最新在前");
        assert_eq!(all[3]["msg"], "lag behind", "最旧在末尾");
        // q 子串大小写不敏感（命中 scope）
        assert_eq!(kernel_log_tail(&p, "", "DB-WRITE", 10).len(), 1);
        // tail 截断取最新
        assert_eq!(kernel_log_tail(&p, "", "", 2).len(), 2);
        assert_eq!(kernel_log_tail(&p, "", "", 2)[1]["msg"], "旧文件错误");
        // 文件不存在 → 空数组
        assert!(kernel_log_tail("/nonexistent/logs/kernel.log", "", "", 10).is_empty());
    }

    // ── L2：audit helper 写入可查 ──

    #[test]
    fn audit_on_writes_rows_queryable_like_audit_log_api() {
        let conn = Connection::open_in_memory().unwrap();
        audit_on(&conn, "app", "memory.remember", "mem_abc123", r#"{"title":"测试标题"}"#);
        audit_on(&conn, "alice", "rules.create", "rule_1", "{}");
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM audit_log", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 2, "两条审计均落表");
        let (user, action, details): (String, String, String) = conn.query_row(
            "SELECT user,action,details FROM audit_log WHERE target_id='mem_abc123'", [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
        assert_eq!(user.as_str(), "app", "默认身份 app");
        assert_eq!(action.as_str(), "memory.remember");
        let dv: serde_json::Value = serde_json::from_str(&details).unwrap();
        assert_eq!(dv["title"], "测试标题");
        let ts: String = conn.query_row(
            "SELECT ts FROM audit_log WHERE target_id='rule_1'", [], |r| r.get(0)).unwrap();
        assert_eq!(ts.len(), 19, "datetime('now') 形态: {ts}");
        // 按 action 过滤可查（对齐 /api/audit_log?user=&action= 语义）
        let m: i64 = conn.query_row(
            "SELECT COUNT(*) FROM audit_log WHERE action='rules.create' AND user='alice'", [],
            |r| r.get(0)).unwrap();
        assert_eq!(m, 1);
    }
}

#[cfg(test)]
pub(crate) mod remote_access_tests {
    use super::*;
    use crate::log::log_file_path;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    /// ST_HOME 钉到临时目录（同 log_audit_tests 手法；进程级 env 有并行竞态，attempt 重试兜底）
    fn pin_home() -> String {
        let dir = std::env::temp_dir().join(format!("st_remote_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        dir.to_string_lossy().to_string()
    }
    fn attempt(mut f: impl FnMut() -> Option<()>) {
        // 每次尝试全程持 ST_HOME_TEST_LOCK——此前裸 set_var 与持锁邻居竞态
        // （remote_account_token 并行 flake 观测表明）；本模块 pin_home 不持锁，无嵌套死锁。
        for _ in 0..3 {
            let _g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            if f().is_some() { return; }
        }
        panic!("隔离 ST_HOME 三次尝试均未通过（并行 set_var 竞态）");
    }

    // ── P0-1：密钥生成 / 存储 / 轮换 / 0600 权限 ──

    #[test]
    fn b64url_encode_known_vectors() {
        // 标准向量：base64 "/+8B" → base64url "_-8B"（字母表替换 + 无填充）
        assert_eq!(b64url_encode(&[0xff, 0xef, 0x01]), "_-8B");
        // 32 字节 → 43 字符无填充
        assert_eq!(b64url_encode(&[0u8; 32]).len(), 43);
        assert_eq!(b64url_encode(&[]), "");
    }

    // ── LR-1：首字符必须字母数字，防 `--key <值>` 旗标吞值 ──
    // b64url 字母表含 '-'/'_'（索引 62/63），首字符取自首字节高 6 bit——首 '-'
    // 在 CLI 旗标传参时被吞（实测签出 -eiw… 形态）。gen_remote_key 产出机器
    // cli_token/会话令牌/remote_access 密钥/配对令牌，全部受影响。

    /// 构造性红锚：连续 5 次掷出 '_' 开头（全 0xff——首 6 bit=63）后才合法，
    /// 旧实现（单次掷出不校验）直接返回 "_…" 开头串——首字符断言必失败。
    #[test]
    fn remote_key_alnum_first_adversarial_source() {
        let mut calls = 0u32;
        let k = remote_key_from(|| {
            calls += 1;
            if calls <= 5 { [0xffu8; 32] } else { [0x01u8; 32] }
        });
        assert_eq!(calls, 6, "前 5 掷均 '_' 开头，必须重掷到第 6 次");
        let first = k.chars().next().unwrap();
        assert!(first.is_ascii_alphanumeric(), "首字符须字母数字，实际: {first}");
        // 重掷=整次新掷（43 字符整体），非截断/替换首位
        assert_eq!(k, b64url_encode(&[0x01u8; 32]));
        assert_eq!(k.len(), 43, "长度保持 43");
        assert!(k.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'),
            "整体仍为 b64url 字母表: {k}");
    }

    /// 首掷已合法则不空转（一次掷出即返回，防过度重掷）
    #[test]
    fn remote_key_first_draw_valid_no_extra_rolls() {
        let mut calls = 0u32;
        let k = remote_key_from(|| { calls += 1; [0x42u8; 32] });
        assert_eq!(calls, 1, "合法首掷不应触发重掷");
        assert!(k.chars().next().unwrap().is_ascii_alphanumeric());
    }

    /// 对外生成面不变式（真实 urandom 多次采样）：首字符 ∈ [A-Za-z0-9]、长度 43、
    /// 全串仍在 b64url 字母表（'-'/'_' 仅可出现在非首位）
    #[test]
    fn gen_remote_key_first_char_alnum_sampling() {
        for _ in 0..200 {
            let k = gen_remote_key();
            assert_eq!(k.len(), 43);
            let first = k.chars().next().unwrap();
            assert!(first.is_ascii_alphanumeric(), "首字符: {first}");
            assert!(k.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));
        }
    }

    #[test]
    fn remote_key_generate_store_rotate_and_perms() {
    let _g6_home = crate::conn::g6_pin_home("remote_key_generate_store_rotate_and_perms"); // G6：钉数据根（本测试经 data_file 间接解析，防落生产）
        // 路径入参版：自带独立临时文件，不依赖 ST_HOME（并行竞态免疫）
        let dir = std::env::temp_dir().join(format!("st_remote_gen_{}", &uuid_v4()[..8]));
        let p = dir.join("remote_access.json").to_str().unwrap().to_string();
        // 首次使用自动生成：43 字符 base64url，默认启用
        let v = ensure_remote_access_at(&p);
        let k1 = v["key"].as_str().unwrap().to_string();
        assert_eq!(k1.len(), 43);
        assert!(k1.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'),
            "base64url 字母表: {k1}");
        assert_eq!(v["enabled"], true, "默认启用");
        assert!(v["created_at"].as_str().unwrap().contains("T"), "created_at RFC3339");
        // 重读同 key（持久化，不重复生成）
        assert_eq!(ensure_remote_access_at(&p)["key"].as_str().unwrap(), k1);
        // 文件落盘 + 0600
        assert!(Path::new(&p).exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "密钥文件必须 0600，实际 {:o}", mode);
            // 权限过宽自动收紧：手写 0644 → ensure 收回 0600 且内容保留
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert_eq!(ensure_remote_access_at(&p)["key"].as_str().unwrap(), k1, "收紧时密钥保留");
            let mode = std::fs::metadata(&p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "过宽权限应被收紧，实际 {:o}", mode);
        }
        // Windows 显式 skip：0600/收紧断言系 Unix 权限位模型（Windows 为 ACL，
        // std 无跨平台收紧/断言 API，无法等价探针）；生成/持久化等内容行为已等价运行
        #[cfg(windows)]
        { /* skip：权限位断言仅 Unix（理由见上注释三行） */ }
        // 轮换：新 key ≠ 旧 key，文件更新且仍 0600
        let k2 = rotate_remote_key_at(&p).unwrap();
        assert_ne!(k2, k1, "轮换必须换新密钥");
        assert_eq!(k2.len(), 43);
        assert_eq!(load_remote_access_at(&p).unwrap()["key"].as_str().unwrap(), k2);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "轮换后仍须 0600");
        }
        // Windows 显式 skip：轮换后权限位断言仅 Unix 模型（同上块理由）；
        // 轮换换 key/内容更新断言（上方平台无关段）Windows 等价运行
        #[cfg(windows)]
        { /* skip：权限位断言仅 Unix */ }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn remote_key_logs_are_masked_never_full() {
        // 走 ST_HOME 版 rotate（日志落 pinned home）；marker 不过=并行竞态劫走 → 重试
        attempt(|| {
            pin_home();
            let k1 = rotate_remote_key().ok()?; // rotate 内部走 log_event + audit
            let k2 = rotate_remote_key().ok()?;
            if k1 == k2 { return None; }
            let log_path = log_file_path();
            let log = std::fs::read_to_string(&log_path).unwrap_or_default();
            if !log.contains("远程访问密钥已轮换") { return None; }
            assert!(!log.contains(&k1) && !log.contains(&k2),
                "密钥全文绝不能出现在日志");
            Some(())
        });
        // 掩码形态（纯函数，确定性）：恰为前 6 位 + ***
        let m = mask_key("AbCdEfGhIjKlMnOp");
        assert_eq!(m, "AbCdEf***");
        assert_eq!(m.len(), 9);
        assert_eq!(mask_key("abc"), "abc***", "短密钥也只露前 6 位");
    }

    // ── P0-1：middleware 判定矩阵（CF 头 × 标记 × 来源 × 密钥 组合）──

    #[test]
    fn remote_auth_decision_matrix() {
        let stored = Some("STOREDKEY_storedkey_storedkey_storedkey_12");
        // 管理端点：无 CF 头 + 回环 → 放行；带 CF 头 → 403；非回环 → 403（远程不可改隧道配置）
        assert_eq!(remote_auth_decision(false, false, true, true, "/api/v2/remote/key",
            None, stored, true), RemoteAuthDecision::Allow);
        assert_eq!(remote_auth_decision(true, false, true, true, "/api/v2/remote/start",
            Some("STOREDKEY_storedkey_storedkey_storedkey_12"), stored, true),
            RemoteAuthDecision::MgmtLocalOnly, "带 CF 头的管理请求即使密钥正确也拒");
        assert_eq!(remote_auth_decision(false, false, false, true, "/api/v2/remote/status",
            None, stored, true), RemoteAuthDecision::MgmtLocalOnly);
        // 本机零变化：无 CF 头 + 回环 → 豁免（即使未配置密钥）
        assert_eq!(remote_auth_decision(false, false, true, true, "/api/search",
            None, None, false), RemoteAuthDecision::Allow);
        assert_eq!(remote_auth_decision(false, false, true, true, "/ui/assets/app.js",
            None, stored, true), RemoteAuthDecision::Allow);
        // CF 头（隧道流量，即便源 IP 是回环）+ 无/错密钥 → 401
        assert_eq!(remote_auth_decision(true, false, true, true, "/api/search",
            None, stored, true), RemoteAuthDecision::Unauthorized);
        assert_eq!(remote_auth_decision(true, false, true, true, "/api/search",
            Some("WRONG"), stored, true), RemoteAuthDecision::Unauthorized);
        // CF 头 + 正确密钥 → 放行
        assert_eq!(remote_auth_decision(true, false, true, true, "/api/search",
            Some("STOREDKEY_storedkey_storedkey_storedkey_12"), stored, true),
            RemoteAuthDecision::Allow);
        // 未配置密钥时外部流量一律 401（不得放行）
        assert_eq!(remote_auth_decision(true, false, true, true, "/api/search",
            None, None, false), RemoteAuthDecision::Unauthorized);
        assert_eq!(remote_auth_decision(false, true, true, true, "/api/search",
            None, None, false), RemoteAuthDecision::Unauthorized);
        // x-shutong-remote=1 标记（回环模拟外部）同理
        assert_eq!(remote_auth_decision(false, true, true, true, "/api/search",
            None, stored, true), RemoteAuthDecision::Unauthorized);
        assert_eq!(remote_auth_decision(false, true, true, true, "/api/search",
            Some("STOREDKEY_storedkey_storedkey_storedkey_12"), stored, true),
            RemoteAuthDecision::Allow);
        // 非 CF 头但来源非回环（LAN 直连）→ 不豁免，须验密钥
        assert_eq!(remote_auth_decision(false, false, false, true, "/api/search",
            None, stored, true), RemoteAuthDecision::Unauthorized);
        assert_eq!(remote_auth_decision(false, false, false, true, "/api/search",
            Some("STOREDKEY_storedkey_storedkey_storedkey_12"), stored, true),
            RemoteAuthDecision::Allow);
        // enabled=false：密钥正确也 403 Disabled
        assert_eq!(remote_auth_decision(true, false, true, true, "/api/search",
            Some("STOREDKEY_storedkey_storedkey_storedkey_12"), stored, false),
            RemoteAuthDecision::Disabled);
        // 密钥对比恒等性：key_matches 空串/错串均拒
        assert!(key_matches("abc", "abc"));
        assert!(!key_matches("", "abc"));
        assert!(!key_matches("abc", ""));
        assert!(!key_matches("abd", "abc"));
    }

    // ── ：token 三层窗口纯判定 ──

    #[test]
    fn token_budget_verdict_windows() {
        let (d, w, m) = ((10u64, 100u64), (500u64, 1_000), (9_000u64, 20_000));
        assert!(token_budget_verdict(d, w, m).is_none(), "全窗口未触顶放行");
        // 各窗口单独触顶
        let r = token_budget_verdict((100, 100), w, m);
        assert!(r.as_deref().unwrap_or_default().contains("24 小时"), "日窗触顶报日窗: {r:?}");
        let r = token_budget_verdict(d, (1_000, 1_000), m);
        assert!(r.as_deref().unwrap_or_default().contains("7 天"), "周窗触顶报周窗: {r:?}");
        let r = token_budget_verdict(d, w, (20_000, 20_000));
        assert!(r.as_deref().unwrap_or_default().contains("30 天"), "月窗触顶报月窗: {r:?}");
        // 多窗同时触顶：报最先（最小窗口）
        let r = token_budget_verdict((100, 100), (1_000, 1_000), (20_000, 20_000));
        assert!(r.as_deref().unwrap_or_default().contains("24 小时"), "多窗触顶报最小窗");
        // 用量包含格式化数字（供 UI/日志直接展示）
        assert!(token_budget_verdict((7, 7), w, m).unwrap().contains("7/7"), "原因带用量明细");
    }

    #[test]
    fn remote_key_extraction_two_channels() {
        let mut h = axum::http::HeaderMap::new();
        h.insert("x-shutong-key", "HEADERKEY".parse().unwrap());
        let uri: axum::http::Uri = "/api/search".parse().unwrap();
        assert_eq!(extract_remote_key(&h, &uri).as_deref(), Some("HEADERKEY"), "header 优先");
        // cookie 通道（ 已删）：shutong_key cookie 不再被接受——服务端无从判定
        // SameSite，被动附带面与「凭据须显式出示」矛盾；UI 实际只用 localStorage+header
        let mut h = axum::http::HeaderMap::new();
        h.insert(axum::http::header::COOKIE, "other=1; shutong_key=COOKIEKEY".parse().unwrap());
        let uri: axum::http::Uri = "/api/search".parse().unwrap();
        assert_eq!(extract_remote_key(&h, &uri), None, "cookie 通道已删除，密钥不再从 cookie 取");
        // query 通道
        let h = axum::http::HeaderMap::new();
        let uri: axum::http::Uri = "/api/search?key=QUERYKEY&x=1".parse().unwrap();
        assert_eq!(extract_remote_key(&h, &uri).as_deref(), Some("QUERYKEY"));
        // 两通道全空 → None
        let h = axum::http::HeaderMap::new();
        let uri: axum::http::Uri = "/api/search?key=".parse().unwrap();
        assert_eq!(extract_remote_key(&h, &uri), None);
        // header 优先级高于 query
        let mut h = axum::http::HeaderMap::new();
        h.insert("x-shutong-key", "H".parse().unwrap());
        let uri: axum::http::Uri = "/api/search?key=Q".parse().unwrap();
        assert_eq!(extract_remote_key(&h, &uri).as_deref(), Some("H"));
    }

    // ── P0-3：account token 落盘 0600 ──

    // ── ：认证失败限频（滑动窗口纯函数）──

    #[test]
    fn auth_rate_sliding_window() {
        const MAX: usize = 3;
        const WIN: u64 = 60_000;
        let mut f: Vec<u64> = vec![];
        // 未达阈值：记账放行
        assert_eq!(auth_rate_check(&mut f, 0, MAX, WIN, true), AuthRateOutcome::Allowed);
        assert_eq!(auth_rate_check(&mut f, 1_000, MAX, WIN, true), AuthRateOutcome::Allowed);
        assert_eq!(f.len(), 2);
        // 恰好第 MAX 笔记账仍放行（本次放行、下次受限——与 middleware 记账语义一致）
        assert_eq!(auth_rate_check(&mut f, 2_000, MAX, WIN, true), AuthRateOutcome::Allowed);
        assert_eq!(f.len(), 3);
        // 超限：不再记账，retry_after = 窗口 − 距最早一笔
        assert_eq!(auth_rate_check(&mut f, 3_500, MAX, WIN, true),
            AuthRateOutcome::Limited { retry_after_ms: WIN - 3_500 });
        assert_eq!(f.len(), 3, "受限期间不增记账");
        // 窗口滑过：三笔（0s/1s/2s）到 62.5s 全部过期剪枝 → 恢复放行
        assert_eq!(auth_rate_check(&mut f, 62_500, MAX, WIN, true), AuthRateOutcome::Allowed);
        assert_eq!(f.len(), 1, "过期失败已剪枝，仅剩新记账一笔");
        // retry_after 下限 1s（防 0 值抖动）：构造距窗口收口仅剩 500ms 的记账
        let mut f2: Vec<u64> = vec![450; MAX];
        assert_eq!(auth_rate_check(&mut f2, 59_950, MAX, WIN, false),
            AuthRateOutcome::Limited { retry_after_ms: 1_000 });
        // saturating 防时钟回拨：now 早于记账时刻不 panic、不误判过期
        let mut f3: Vec<u64> = vec![10_000];
        assert_eq!(auth_rate_check(&mut f3, 5_000, 1, WIN, false),
            AuthRateOutcome::Limited { retry_after_ms: WIN });
    }

    // ── ：隧道期望态落盘/解析 ──

    #[test]
    fn remote_desired_state_roundtrip() {
    let _g6_home = crate::conn::g6_pin_home("remote_desired_state_roundtrip"); // G6：钉数据根（本测试经 data_file 间接解析，防落生产）
        let dir = std::env::temp_dir().join(format!("st-desired-{}-{}", std::process::id(),
            mono_millis()));
        std::fs::create_dir_all(&dir).unwrap();
        let ps = dir.join("remote_access.json").to_string_lossy().to_string();
        // 无文件 → 不自启
        assert_eq!(remote_desired_get_at(&ps), (false, String::new()));
        // start 语义：置位 quick；同文件顺带确保密钥存在
        remote_desired_set_at(&ps, true, "quick");
        assert_eq!(remote_desired_get_at(&ps), (true, "quick".into()));
        assert!(!load_remote_access_at(&ps).unwrap()["key"].as_str().unwrap_or("").is_empty(),
            "期望态置位应经 ensure 兜底密钥");
        // stop 语义：清零
        remote_desired_set_at(&ps, false, "");
        assert_eq!(remote_desired_get_at(&ps), (false, String::new()));
        // 非法 mode / 缺 mode：一律视为不自启
        remote_desired_set_at(&ps, true, "weird");
        assert_eq!(remote_desired_get_at(&ps), (false, String::new()));
        assert_eq!(remote_desired_parse(&serde_json::json!({"desired_running": true})),
            (false, String::new()));
        assert_eq!(remote_desired_parse(&serde_json::json!({})), (false, String::new()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn remote_account_token_persisted_in_0600_file() {
    let _g6_home = crate::conn::g6_pin_home("remote_account_token_persisted_in_0600_file"); // G6：钉数据根（本测试经 data_file 间接解析，防落生产）
        // token 与密钥同文件共存（路径入参版，确定性）
        let dir = std::env::temp_dir().join(format!("st_remote_tok_{}", &uuid_v4()[..8]));
        let p = dir.join("remote_access.json").to_str().unwrap().to_string();
        let mut v = ensure_remote_access_at(&p);
        let key = v["key"].as_str().unwrap().to_string();
        v["account_token"] = serde_json::Value::String("acct-token-xyz".into());
        save_remote_access_at(&p, &v).unwrap();
        let back = load_remote_access_at(&p).unwrap();
        assert_eq!(back["account_token"].as_str(), Some("acct-token-xyz"));
        assert_eq!(back["key"].as_str(), Some(key.as_str()), "同文件共存互不影响");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "token 与密钥同文件 0600");
        }
        // Windows 显式 skip：同文件 0600 断言仅 Unix 权限位模型（Windows ACL
        // 无 mode 位可断言）；token/key 同文件共存与互不影响的断言已等价运行
        #[cfg(windows)]
        { /* skip：权限位断言仅 Unix */ }
        let _ = std::fs::remove_dir_all(&dir);
        // status 汇总不回 key/token 全文（ST_HOME 版；marker 不过=并行竞态 → 重试）
        // G6 死锁修复：顶部 g6_pin_home 已持 ST_HOME_TEST_LOCK 钉定全程——此处再 pin_home
        // 对同一非重入 Mutex 二次加锁=同线程自锁（全量并行曾 10 测试陪葬，sample 定位）
        attempt(|| {
            let kv = ensure_remote_access()["key"].as_str()?.to_string();
            let s = tunnel_status_json();
            if s["key_configured"] != true { return None; }
            if s["key_masked"].as_str() != Some(mask_key(&kv).as_str()) { return None; }
            let j = s.to_string();
            assert!(!j.contains(&kv), "status 绝不回 key 全文");
            assert!(!s["account_token"].is_object() && s.get("account_token").is_none(),
                "status 根本不带 account_token 字段");
            assert_eq!(s["account_token_saved"], false);
            Some(())
        });
    }

    // ── P0-3：隧道日志诊断分类 + 公网 URL 解析 ──

    #[test]
    fn tunnel_diag_classification() {
        // fake-IP 劫持（最具体，优先命中）
        assert_eq!(classify_tunnel_line("ERR connection to edge 198.18.3.7 failed"),
            Some(("proxy_fake_ip_interception",
                "隧道地址解析到 198.18.0.0/15 保留段：VPN/代理 TUN fake-IP 模式劫持了 Cloudflare 边缘，请在该工具的 fake-IP/DNS 规则中绕过后重试")));
        // QUIC 失败（触发 http2 回退）
        assert_eq!(classify_tunnel_line("ERR failed to connect to QUIC server: timeout"),
            Some(("tunnel_quic_failed", "QUIC 通道失败：自动以 --protocol http2 重试一次")));
        assert_eq!(classify_tunnel_line("INF quic connection refused by edge"),
            Some(("tunnel_quic_failed", "QUIC 通道失败：自动以 --protocol http2 重试一次")));
        // TLS/证书错误
        assert_eq!(classify_tunnel_line("ERR tls: failed to verify certificate: x509"),
            Some(("tunnel_edge_tls_failed",
                "到 Cloudflare 边缘的 TLS 握手失败：检查 VPN/代理/TLS 审查/DNS 设置后重试")));
        // 网络活动超时
        assert_eq!(classify_tunnel_line("ERR timeout: no recent network activity"),
            Some(("tunnel_network_unreachable",
                "隧道无近期网络活动（超时）：检查网络、VPN、代理与 DNS 设置后重试")));
        // token 无效（无级别前缀的精确串也能命中）
        assert_eq!(classify_tunnel_line("Provided Tunnel token is not valid."),
            Some(("tunnel_token_invalid",
                "cloudflared 报告 tunnel token 无效：请检查 token 是否复制完整、是否属于本账号的隧道")));
        // 正常行不误报
        assert_eq!(classify_tunnel_line("INF Registered tunnel connection connIndex=0"), None);
        assert_eq!(classify_tunnel_line("INF starting Hello World"), None);
    }

    #[test]
    fn tunnel_success_line_not_misdiagnosed() {
        // 成功日志中出现代理保留地址也不能触发故障提示。
        attempt(|| {
            pin_home();
            {
                let mut st = tunnel_state().lock().unwrap();
                st.pid = 88;
                st.running = true;
                st.mode = "quick".into();
                st.recent.clear();
            }
            tunnel_handle_line("2000-01-01T00:00:00Z INF Registered tunnel connection connIndex=0 connection=x event=0 ip=198.18.0.1 location=test01 protocol=http2", 88);
            let st = tunnel_state().lock().unwrap();
            if !st.connected { return None; }
            assert!(st.error_diag.is_empty(), "成功行不得触发诊断，实际 {}", st.error_diag);
            assert!(st.error_detail.is_empty());
            Some(())
        });
    }

    #[test]
    fn tunnel_url_parse_and_line_ring() {
        // 合成的 cloudflared 日志，保留解析器要求的公共后缀
        let l = "2000-01-01T00:00:00Z INF |  https://example-test.trycloudflare.com";
        assert_eq!(extract_trycloudflare_url(l).as_deref(),
            Some("https://example-test.trycloudflare.com"));
        assert_eq!(extract_trycloudflare_url("no url here"), None);
        assert_eq!(extract_trycloudflare_url("https://other.example.com?x=.trycloudflare.com"), None,
            "必须精确匹配 trycloudflare.com 域，防伪造");
        // 截断工具
        assert_eq!(truncate_line("abcdefg", 3), "abc");
        // 单行处理：URL 入状态、诊断入状态、环形缓冲封顶 8 条
        // （用 fake-IP 诊断行而非 QUIC 行：QUIC 会调度 http2 回退线程，测试不起子进程）
        attempt(|| {
            pin_home();
            {
                let mut st = tunnel_state().lock().unwrap();
                st.pid = 77;
                st.running = true;
                st.mode = "quick".into();
                st.recent.clear();
                st.url.clear();
                st.error_diag.clear();
            }
            tunnel_handle_line("ERR connection to edge 198.18.3.7 failed", 77);
            tunnel_handle_line("INF |  https://example-demo.trycloudflare.com", 77);
            for i in 0..10 { tunnel_handle_line(&format!("INF fill {i}"), 77); }
            let st = tunnel_state().lock().unwrap();
            if st.url != "https://example-demo.trycloudflare.com" { return None; }
            // QUIC 诊断在 URL 就绪时被清空（隧道已建）
            assert!(st.error_diag.is_empty(), "URL 就绪应清除早期诊断");
            assert_eq!(st.recent.len(), 8, "环形缓冲封顶 8 条");
            assert_eq!(st.recent.last().unwrap().as_str(), "INF fill 9", "保留最新");
            // stale 线程防护：pid 不符的旧行不写入
            drop(st);
            tunnel_handle_line("INF stale line", 66);
            let st = tunnel_state().lock().unwrap();
            assert_eq!(st.recent.last().unwrap().as_str(), "INF fill 9", "stale 行须丢弃");
            Some(())
        });
    }
}

// ═══ 单测：token→金额换算+ 后台专用模型路由═══
#[cfg(test)]
pub(crate) mod token_price_and_background_route_tests {
    use super::*;
    use crate::llm::reorder_background_first;

    // ── ：自动化通道日池纯判定（cap=0 不设限；触顶才拦）──
    #[test]
    fn automatic_daily_verdict_blocks_only_over_cap() {
        assert!(automatic_daily_verdict(300_000, 300_000).is_some(), "恰触顶即拦");
        assert!(automatic_daily_verdict(300_000, 299_999).is_none());
        assert!(automatic_daily_verdict(0, 9_000_000).is_none(), "cap=0 不设限");
        assert!(automatic_daily_verdict(300_000, 0).is_none());
    }

    // ── ：token_price_per_m（0/缺失/非法回落默认 8.0）──
    #[test]
    fn token_price_per_m_reads_config_or_falls_back_to_default() {
        assert_eq!(token_price_per_m(&serde_json::json!({"token_price_per_m": 12.5})), 12.5);
        // 整数形态（json 数字无小数点）也接受
        assert_eq!(token_price_per_m(&serde_json::json!({"token_price_per_m": 6})), 6.0);
        // 0、缺失、负数、非数字字符串 → 回落默认
        assert_eq!(token_price_per_m(&serde_json::json!({"token_price_per_m": 0})), TOKEN_PRICE_PER_M_DEFAULT);
        assert_eq!(token_price_per_m(&serde_json::json!({})), TOKEN_PRICE_PER_M_DEFAULT);
        assert_eq!(token_price_per_m(&serde_json::json!({"token_price_per_m": -3.0})), TOKEN_PRICE_PER_M_DEFAULT);
        assert_eq!(token_price_per_m(&serde_json::json!({"token_price_per_m": "abc"})), TOKEN_PRICE_PER_M_DEFAULT);
        assert_eq!(token_price_per_m(&serde_json::json!(null)), TOKEN_PRICE_PER_M_DEFAULT);
    }

    // ── ：token_cost_cny（used/1e6×单价，四舍五入保留 2 位）──
    #[test]
    fn token_cost_cny_rounds_to_two_decimals() {
        assert_eq!(token_cost_cny(0, 8.0), 0.0);
        assert_eq!(token_cost_cny(1_000_000, 8.0), 8.0);
        assert_eq!(token_cost_cny(1_500_000, 0.1), 0.15);
        assert_eq!(token_cost_cny(123_456, 3.0), 0.37);   // 0.370368 → 0.37
        assert_eq!(token_cost_cny(999_999, 1.0), 1.0);    // 0.999999 → 1.0
        assert_eq!(token_cost_cny(1, 8.0), 0.0);          // 微量不足 1 分抹零
    }

    // ── ：reorder_background_first 纯函数 ──
    fn bg_cfg(id: &str, model: &str) -> (String, String, String, String, bool) {
        (id.into(), format!("https://api.{id}.test"), format!("sk-{id}"), model.into(), false)
    }
    fn models_of(cfgs: &[(String, String, String, String, bool)]) -> Vec<String> {
        cfgs.iter().map(|c| c.3.clone()).collect()
    }

    #[test]
    fn reorder_background_first_moves_matching_model_to_front_keeping_order() {
        // 命中：model==bg_model 的多条配置整体提前且相对保序，其余保序跟随（作故障回退）
        let cfgs = vec![bg_cfg("a", "glm-5.3"), bg_cfg("b", "flash"), bg_cfg("c", "flash"), bg_cfg("d", "kimi")];
        let out = reorder_background_first(cfgs, "kernel_sync", "flash");
        assert_eq!(models_of(&out), vec!["flash", "flash", "glm-5.3", "kimi"]);
        // 后台用途集：kernel_async（异步路径唯一 purpose）同样命中
        let out2 = reorder_background_first(vec![bg_cfg("a", "glm-5.3"), bg_cfg("b", "flash")], "kernel_async", "flash");
        assert_eq!(models_of(&out2), vec!["flash", "glm-5.3"]);
    }

    #[test]
    fn reorder_background_first_no_model_match_keeps_original_order() {
        let cfgs = vec![bg_cfg("a", "glm-5.3"), bg_cfg("b", "kimi")];
        let out = reorder_background_first(cfgs.clone(), "kernel_sync", "deepseek-chat");
        assert_eq!(models_of(&out), models_of(&cfgs), "无匹配 model 配置时必须原序返回");
    }

    #[test]
    fn reorder_background_first_empty_bg_model_keeps_original_order() {
        let cfgs = vec![bg_cfg("a", "glm-5.3"), bg_cfg("b", "kimi")];
        let out = reorder_background_first(cfgs.clone(), "kernel_sync", "");
        assert_eq!(models_of(&out), models_of(&cfgs), "bg_model 空（不启用）必须原序返回");
        let out2 = reorder_background_first(cfgs.clone(), "kernel_sync", "   ");
        assert_eq!(models_of(&out2), models_of(&cfgs), "bg_model 纯空白视为未启用");
    }

    #[test]
    fn reorder_background_first_interactive_purpose_keeps_original_order() {
        let cfgs = vec![bg_cfg("a", "glm-5.3"), bg_cfg("b", "flash")];
        // 交互类 purpose 刻意不在后台集合：交互问答永不降级
        for purpose in ["source_ask", "graph_ask", "llm_debug", "unknown_future"] {
            let out = reorder_background_first(cfgs.clone(), purpose, "flash");
            assert_eq!(models_of(&out), vec!["glm-5.3", "flash"],
                "交互 purpose {purpose} 不得触发重排");
        }
    }
}

/// 历史版 0.10.83：任务级模型归因——by_source 差分格式化 + job_runs.models 落账读回
#[cfg(test)]
pub(crate) mod job_model_attribution_tests {
    use super::*;
    use crate::queue::{llm_usage_diff_models, record_job_run};

    fn map(pairs: &[(&str, (i64, i64))]) -> std::collections::BTreeMap<String, (i64, i64)> {
        pairs.iter().map(|(s, c)| (s.to_string(), *c)).collect()
    }

    #[test]
    fn diff_models_formats_compact_attribution() {
        let before = map(&[("rust:glm-4.7", (5, 1_000)), ("rust:kimi-k2", (9, 50_000))]);
        let after = map(&[
            ("rust:glm-4.7", (7, 13_300)),   // Δ=2 次 / 12.3k
            ("rust:kimi-k2", (10, 58_100)),  // Δ=1 次 / 8.1k
        ]);
        assert_eq!(llm_usage_diff_models(&before, &after),
            "glm-4.7×2/12.3k,kimi-k2×1/8.1k");
    }

    #[test]
    fn diff_models_edge_cases() {
        // 零消耗（快照无差量）= 空串
        let snap = map(&[("rust:glm-4.7", (3, 900))]);
        assert_eq!(llm_usage_diff_models(&snap, &snap), "");
        // 新出现的 source（before 无此键）从 0 起算；tokens k 缩写保留 1 位小数
        let before = map(&[]);
        let after = map(&[("rust:deepseek-chat", (1, 500))]);
        assert_eq!(llm_usage_diff_models(&before, &after), "deepseek-chat×1/0.5k");
        // source 无 rust: 前缀时原样保留
        let before2 = map(&[]);
        let after2 = map(&[("local:qwen3-4b", (2, 2_048))]);
        assert_eq!(llm_usage_diff_models(&before2, &after2), "local:qwen3-4b×2/2.0k");
        // 负差量按 0 钳位（防串行窗口外写入倒挂），钳到 0 即无输出
        let before3 = map(&[("local:qwen3-4b", (4, 4_000))]);
        let after3 = map(&[("local:qwen3-4b", (1, 100))]);
        assert_eq!(llm_usage_diff_models(&before3, &after3), "");
    }

    #[test]
    fn record_job_run_persists_models_column() {
        let q = Connection::open_in_memory().unwrap();
        q.execute_batch(
            "CREATE TABLE job_runs(id INTEGER PRIMARY KEY AUTOINCREMENT,
               job_id INTEGER NOT NULL, kind TEXT NOT NULL, day TEXT NOT NULL,
               llm_calls INTEGER NOT NULL DEFAULT 0, tokens INTEGER NOT NULL DEFAULT 0,
               gate TEXT NOT NULL DEFAULT '', gate_ok INTEGER NOT NULL DEFAULT 1,
               started_at TEXT NOT NULL DEFAULT '', finished_at TEXT NOT NULL DEFAULT '',
               models TEXT NOT NULL DEFAULT '');")
            .unwrap();
        record_job_run(&q, 11, "insights", 3, 20_400, None, "t0",
            "glm-4.7×2/12.3k,kimi-k2×1/8.1k");
        let models: String = q.query_row(
            "SELECT models FROM job_runs WHERE job_id=11", [], |r| r.get(0)).unwrap();
        assert_eq!(models, "glm-4.7×2/12.3k,kimi-k2×1/8.1k");
        // 零消耗落空串（NOT NULL DEFAULT '' 语义）
        record_job_run(&q, 12, "refresh_kernel", 0, 0, None, "t1", "");
        let empty: String = q.query_row(
            "SELECT models FROM job_runs WHERE job_id=12", [], |r| r.get(0)).unwrap();
        assert_eq!(empty, "");
    }
}

// ═══ 一次性配对链接：600 秒（10 分钟）有效 / 单次使用 / 轮换即失效 ═══
// 纯逻辑（过期判定/淘汰）走纯函数不经真实等待；落盘链路走路径入参版 + 独立临时文件
// （同 remote_access_tests 的 tempdir 夹具，ST_HOME 并行竞态免疫）。
#[cfg(test)]
pub(crate) mod pair_link_tests {
    use super::*;

    fn pair_tmp_path(tag: &str) -> (std::path::PathBuf, String) {
        std::env::set_var("ST_VAULT", "0");
        let dir = std::env::temp_dir().join(format!("st_pair_{tag}_{}", &uuid_v4()[..8]));
        let p = dir.join("remote_access.json").to_str().unwrap().to_string();
        (dir, p)
    }

    fn entry(tok: &str, created: u64, expires: u64) -> serde_json::Value {
        serde_json::json!({"token": tok, "created_at_unix": created, "expires_at_unix": expires})
    }

    #[test]
    fn pair_token_is_64_hex_and_unique() {
        let a = gen_pair_token();
        let b = gen_pair_token();
        assert_eq!(a.len(), 64, "32 字节 hex");
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()), "{a}");
        assert_ne!(a, b, "随机源两次生成不得相同");
    }

    #[test]
    fn pair_host_sanitize_falls_back_on_bad_input() {
        assert_eq!(pair_host_sanitize("localhost:9917"), "localhost:9917");
        assert_eq!(pair_host_sanitize("127.0.0.1:8080"), "127.0.0.1:8080");
        assert_eq!(pair_host_sanitize("[::1]:8080"), "[::1]:8080", "IPv6 带方括号保留");
        assert_eq!(pair_host_sanitize(""), "127.0.0.1", "空 Host 回落");
        assert_eq!(pair_host_sanitize("  local\u{0}host "), "127.0.0.1", "非法字符回落");
        assert_eq!(pair_host_sanitize("evil.com/ui?x="), "127.0.0.1", "路径/查询注入回落");
    }

    /// 对外地址校验——合法域名规整、空=清除、坏输入拒绝（无 scheme/
    /// 无点主机/带空格），带路径只收域名部分（配对链接自己拼路径）。
    #[test]
    fn public_url_sanitize_accepts_domains_only() {
        assert_eq!(public_url_sanitize("https://shutong.example.com").unwrap(),
            "https://shutong.example.com");
        assert_eq!(public_url_sanitize("  https://a.example.com/  ").unwrap(),
            "https://a.example.com", "首尾空白+尾斜杠规整");
        assert_eq!(public_url_sanitize("").unwrap(), "", "空串=清除");
        assert!(public_url_sanitize("shutong.example.com").is_err(), "无 scheme 拒绝");
        assert!(public_url_sanitize("ftp://x.com").is_err(), "非 http(s) 拒绝");
        assert!(public_url_sanitize("https://localhost").is_err(), "无点主机拒绝");
        assert!(public_url_sanitize("https://a .com").is_err(), "带空格拒绝");
    }

    /// 配置对外地址后配对链接用 redeem 直开形态（浏览器打开即兑换，
    /// /ui 不出公网）；未配置维持 App 客户端粘贴形态（localhost host 版）。
    #[test]
    fn pair_url_uses_public_url_redeem_form_when_configured() {
        // save/load 链触 data_root（日志/镜像）——内联钉定全程持锁（m4/m5 同款）
        let _g = crate::rules_api::ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let home = std::env::temp_dir().join(format!("st_puburl_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&home).unwrap();
        std::env::set_var("ST_HOME", home.to_str().unwrap());
        std::env::set_var("ST_AUTH_MIRROR", "0");
        std::env::set_var("ST_VAULT", "0");
        let dir = std::env::temp_dir().join(format!("st-auth-puburl-{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        let ra = dir.join("remote_access.json").to_string_lossy().to_string();
        let mut v = ensure_remote_access_at(&ra);
        v["users"]["u1"] = serde_json::json!({"key": "k-test-u1", "enabled": true});
        v["public_url"] = serde_json::json!("https://shutong.example.com/");
        save_remote_access_at(&ra, &v).unwrap();
        let url = create_pair_token_at(&ra, "localhost:9917", 1000, Some("u1")).unwrap();
        assert!(url.starts_with("https://shutong.example.com/api/v2/remote_pair/redeem?token="),
            "redeem 直开形态: {url}");
        // 清除配置 → 回落 legacy /ui?pair= 形态
        let mut v2 = ensure_remote_access_at(&ra);
        v2["public_url"] = serde_json::json!("");
        save_remote_access_at(&ra, &v2).unwrap();
        let url2 = create_pair_token_at(&ra, "localhost:9917", 2000, Some("u1")).unwrap();
        assert!(url2.starts_with("http://localhost:9917/ui?pair="), "legacy 形态: {url2}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pair_tokens_push_evicts_oldest_and_clears_expired() {
        let mut list: Vec<serde_json::Value> = vec![];
        for i in 0..5u64 { pair_tokens_push(&mut list, entry(&format!("t{i}"), i, i + 60), i, 5); }
        assert_eq!(list.len(), 5);
        assert_eq!(list[0]["token"], "t0", "数组序=创建序");
        // 第 6 个入列：最旧的 t0 被挤出
        pair_tokens_push(&mut list, entry("t5", 5, 65), 5, 5);
        assert_eq!(list.len(), 5, "超上限必须挤最旧");
        assert_eq!(list[0]["token"], "t1");
        assert!(list.iter().all(|e| e["token"] != "t0"));
        // 时间前进：t1（expires 61）/t2（62）过期，入列时顺手清理
        pair_tokens_push(&mut list, entry("t6", 100, 160), 62, 5);
        assert!(list.iter().all(|e| e["token"] != "t1" && e["token"] != "t2"), "过期条目应清理");
        assert_eq!(list.len(), 4);
    }

    #[test]
    fn pair_tokens_take_is_single_use_and_expiry_gated() {
        let mut list = vec![entry("a", 0, 60), entry("b", 0, 59)];
        assert!(matches!(pair_tokens_take(&mut list, "a", 30), PairTake::Hit(_)), "时效内兑换成功");
        assert_eq!(pair_tokens_take(&mut list, "a", 30), PairTake::Miss, "单次使用：第二次必须失败");
        assert_eq!(list.len(), 1, "命中即摘除");
        assert!(matches!(pair_tokens_take(&mut list, "b", 58), PairTake::Hit(_)), "未过期仍可兑换");
        assert_eq!(pair_tokens_take(&mut list, "zzz", 1), PairTake::Miss, "未知 token 失败");
        // 过期三分：命中但超时效 → Expired 而非 Miss（旧版 retain 先清
        // 过期会把两者混为一谈），条目同样摘除不再留在档内
        let mut expired = vec![entry("b", 0, 59)];
        assert_eq!(pair_tokens_take(&mut expired, "b", 59), PairTake::Expired, "expires<=now 视为过期");
        assert!(expired.is_empty(), "过期条目同样摘除");
    }

    /// 快修生成端点 note 文案锚——10 分钟时效 + 目标设备完成兑换提示。
    #[test]
    fn pair_generate_note_carries_ttl_hint() {
        assert!(PAIR_GENERATE_NOTE.contains("10 分钟"), "时效提示: {PAIR_GENERATE_NOTE}");
        assert!(PAIR_GENERATE_NOTE.contains("目标设备"), "兑换去向提示: {PAIR_GENERATE_NOTE}");
        assert!(PAIR_GENERATE_NOTE.contains("仅可使用一次"), "单次使用语义保留: {PAIR_GENERATE_NOTE}");
    }

    /// 快修票锚：TTL 600 秒（owner 配对转发流程=生成→聊天工具转发→远程设备
    /// 粘贴打开，实测分钟级，60 秒内完不成兑换——链接永远过期）；上限 8（600 秒窗口内
    /// 多次生成/多身份批量配对的留存容量，挤旧=直接作废生效中链接）。
    #[test]
    fn pair_token_ttl_and_cap_anchor() {
        assert_eq!(PAIR_TOKEN_TTL_SECS, 600,
            "10 分钟时效（2026-10-24 owner 配对转发流程实测 60s 不可用）");
        assert_eq!(PAIR_TOKEN_MAX, 8, "600 秒窗口内多次生成的留存容量");
    }

    #[test]
    fn pair_link_generate_redeem_full_flow() {
    let _g6_home = crate::conn::g6_pin_home("pair_link_generate_redeem_full_flow"); // G6：钉数据根（本测试经 data_file 间接解析，防落生产）
        let (dir, p) = pair_tmp_path("flow");
        let key = ensure_remote_access_at(&p)["key"].as_str().unwrap().to_string();
        // 生成：URL 形态 + token 落盘
        let url = create_pair_token_at(&p, "localhost:9917", 1000, None).unwrap();
        assert!(url.starts_with("http://localhost:9917/ui?pair="), "{url}");
        let token = url.rsplit("?pair=").next().unwrap().to_string();
        assert_eq!(token.len(), 64);
        assert_eq!(load_remote_access_at(&p).unwrap()["pair_tokens"].as_array().unwrap().len(), 1);
        // 时效内兑换成功：返回当前访问密钥
        assert_eq!(redeem_pair_token_at(&p, &token, 1000 + PAIR_TOKEN_TTL_SECS - 1).unwrap(), key);
        // 单次使用：再兑换失败——文案须指「已被使用」（可判别，防误以为还能重试）
        let err_used = redeem_pair_token_at(&p, &token, 1000 + PAIR_TOKEN_TTL_SECS - 1).unwrap_err();
        assert!(err_used.contains("已被使用"), "已用/无效文案: {err_used}");
        // 过期 token：兑换失败（TTL 边界 expires<=now 即失效）——文案须指「已过期」
        // 且提示重新生成
        let url2 = create_pair_token_at(&p, "localhost:9917", 2000, None).unwrap();
        let token2 = url2.rsplit("?pair=").next().unwrap().to_string();
        let err_expired = redeem_pair_token_at(&p, &token2, 2000 + PAIR_TOKEN_TTL_SECS).unwrap_err();
        assert!(err_expired.contains("已过期") && err_expired.contains("重新生成"), "过期文案: {err_expired}");
        // 落盘全程保持 0600
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "配对 token 与密钥同文件，必须 0600，实际 {:o}", mode);
        }
        // Windows 显式 skip：配对 token 落盘 0600 断言仅 Unix 权限位模型；
        // 生成/兑换/单次使用/过期语义断言（上方平台无关段）Windows 等价运行
        #[cfg(windows)]
        { /* skip：权限位断言仅 Unix */ }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pair_link_max_eviction_on_disk() {
    let _g6_home = crate::conn::g6_pin_home("pair_link_max_eviction_on_disk"); // G6：钉数据根（本测试经 data_file 间接解析，防落生产）
        let (dir, p) = pair_tmp_path("cap");
        ensure_remote_access_at(&p);
        let mut tokens: Vec<String> = vec![];
        // 超上限 2 个：最早两个被挤出
        for i in 0..(PAIR_TOKEN_MAX as u64 + 2) {
            let url = create_pair_token_at(&p, "127.0.0.1:9000", 100 + i, None).unwrap();
            tokens.push(url.rsplit("?pair=").next().unwrap().to_string());
        }
        let list = load_remote_access_at(&p).unwrap()["pair_tokens"].as_array().unwrap().clone();
        assert_eq!(list.len(), PAIR_TOKEN_MAX, "最多保留最近 {} 个", PAIR_TOKEN_MAX);
        // 最早两个已被挤出：兑换失败；最新一个未过期仍可兑换
        assert!(redeem_pair_token_at(&p, &tokens[0], 106).is_err());
        assert!(redeem_pair_token_at(&p, &tokens[1], 106).is_err());
        assert!(redeem_pair_token_at(&p, tokens.last().unwrap(), 106).is_ok(), "最新 token 可兑换");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pair_link_disabled_and_rotation_invalidate() {
    let _g6_home = crate::conn::g6_pin_home("pair_link_disabled_and_rotation_invalidate"); // G6：钉数据根（本测试经 data_file 间接解析，防落生产）
        let (dir, p) = pair_tmp_path("rot");
        ensure_remote_access_at(&p);
        // 开关关闭：生成被拒
        let mut v = load_remote_access_at(&p).unwrap();
        v["enabled"] = serde_json::Value::Bool(false);
        save_remote_access_at(&p, &v).unwrap();
        assert!(create_pair_token_at(&p, "localhost", 10, None).is_err(), "关闭时不可生成");
        // 开关关闭：已有 token 也兑换失败（统一错误，不泄漏开关状态）
        let mut v2 = load_remote_access_at(&p).unwrap();
        v2["enabled"] = serde_json::Value::Bool(true);
        v2["pair_tokens"] = serde_json::Value::Array(vec![entry("k", 0, 1000)]);
        save_remote_access_at(&p, &v2).unwrap();
        assert!(redeem_pair_token_at(&p, "k", 1).is_ok(), "开启时兑换成功（对照）");
        let mut v3 = load_remote_access_at(&p).unwrap();
        v3["enabled"] = serde_json::Value::Bool(false);
        v3["pair_tokens"] = serde_json::Value::Array(vec![entry("k2", 0, 1000)]);
        save_remote_access_at(&p, &v3).unwrap();
        assert!(redeem_pair_token_at(&p, "k2", 1).is_err(), "关闭时兑换必须失败");
        // 轮换密钥：pair_tokens 全部清空 → 旧 token 兑换失败
        rotate_remote_key_at(&p).unwrap();
        let saved = load_remote_access_at(&p).unwrap();
        assert_eq!(saved["pair_tokens"].as_array().unwrap().len(), 0, "轮换即失效：全部作废");
        assert!(redeem_pair_token_at(&p, "k", 1).is_err(), "轮换后旧 token 不可兑换");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pair_generate_path_is_mgmt_local_only() {
        // 生成端点与 /api/v2/remote/* 同级：本机放行；外部即便持正确密钥也只 403
        assert_eq!(remote_auth_decision(false, false, true, true, REMOTE_PAIR_GENERATE_PATH,
            None, Some("k"), true), RemoteAuthDecision::Allow, "本机生成放行");
        assert_eq!(remote_auth_decision(true, false, true, true, REMOTE_PAIR_GENERATE_PATH,
            Some("k"), Some("k"), true), RemoteAuthDecision::MgmtLocalOnly,
            "带 CF 头的生成请求即使密钥正确也拒");
        assert_eq!(remote_auth_decision(false, false, false, true, REMOTE_PAIR_GENERATE_PATH,
            None, Some("k"), true), RemoteAuthDecision::MgmtLocalOnly, "非回环生成请求拒");
        // 兑换端点不在管理前缀内：外部流量走普通密钥判定（middleware 另按 /ui 同区豁免 GET）
        assert_eq!(remote_auth_decision(true, false, true, true, REMOTE_PAIR_REDEEM_PATH,
            None, Some("k"), true), RemoteAuthDecision::Unauthorized);
    }

}

/// （鉴权/远程域评审修复）回归组：①自启 account token 过 secret_resolve；
/// ②remote_key_api handler 层凭据门 + 明文回显审计留痕。
#[cfg(test)]
pub(crate) mod t7_remote_domain_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    /// 自启 token 解析——明文原样、kc: 引用不可读按缺失（绝不把引用串交给
    /// cloudflared，否则自启必 tunnel_token_invalid）、缺失/空白剔除
    #[test]
    fn t7_autostart_token_resolves_secret_reference() {
        let _g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_t7_tok_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        // 单测关钥匙串：kc_available=false → kc: 引用解析为空（隔离域对钥匙串禁读禁写）
        std::env::set_var("ST_VAULT", "0");
        assert_eq!(remote_autostart_token(
            &serde_json::json!({"account_token": "plain-token-abc"})), "plain-token-abc",
            "明文形态原样通过（无钥匙串环境兼容）");
        assert_eq!(remote_autostart_token(
            &serde_json::json!({"account_token": "kc:shutong.account_token"})), "",
            "kc: 引用且钥匙串不可读 → 按缺失处理，不把引用串当 token 用");
        assert_eq!(remote_autostart_token(&serde_json::json!({})), "", "字段缺失 → 空");
        assert_eq!(remote_autostart_token(
            &serde_json::json!({"account_token": "  spaced  "})), "spaced", "首尾空白剔除");
        // 钉定目录不回收（env 一致性约束：ST_HOME 仍指向它，后续未钉定测试要能解析）
    }

    /// remote_key_api 凭据门（纵深防御——middleware 已挡零凭据，此处验证
    /// handler 自身：零凭据 401 / Bearer 403 / 会话凭据 200 且明文回显留审计痕
    /// （audit_log 只落掩码，绝不落全文）
    #[tokio::test]
    async fn t7_remote_key_api_credential_gate_and_audit() {
        let _g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_t7_key_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        std::env::set_var("ST_VAULT", "0"); // 单测关钥匙串（防测试密钥污染真保险箱）
        let mut a = serde_json::json!({"root_user": "root"});
        a["salt"] = serde_json::json!("s1");
        a["hash"] = serde_json::json!(pbkdf2_sha256("p", "s1", pbkdf2_iters()));
        save_auth_at(&auth_file(), &a).unwrap();
        let tok = auth_session_issue_at(&auth_file(), "root", "t7", now_unix()).unwrap();
        std::fs::write(crate::conn::data_file("tokens.json"),
            serde_json::json!({"SYNCTOK": {"user": "member", "role": "editor",
                "created": "2026-10-14"}}).to_string()).unwrap();
        let uri: axum::http::Uri = "/api/v2/remote/key".parse().unwrap();

        // ① 零凭据 → 401（vault 防线不再被 HTTP 面抵消：无凭据拿不到密钥明文）
        let r = remote_key_api(axum::http::HeaderMap::new(), uri.clone()).await;
        assert_eq!(r.status(), 401, "零凭据请求 handler 层直接拒");
        // ② Bearer（仅 sync 语义）→ 403
        let mut h = axum::http::HeaderMap::new();
        h.insert("authorization", "Bearer SYNCTOK".parse().unwrap());
        let r = remote_key_api(h, uri.clone()).await;
        assert_eq!(r.status(), 403, "同步令牌不可访问管理面");
        // ③ 会话凭据 → 200，key 与盘上一致（明文形态）
        let mut h = axum::http::HeaderMap::new();
        h.insert("x-shutong-key", tok.parse().unwrap());
        let r = remote_key_api(h, uri).await;
        assert_eq!(r.status(), 200);
        let body = axum::body::to_bytes(r.into_body(), 1 << 16).await.unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["ok"], serde_json::json!(true));
        let key = v["key"].as_str().unwrap_or_default().to_string();
        let saved = load_remote_access().unwrap();
        assert!(!key.is_empty(), "会话凭据可取回明文（设置页「显示」依赖）");
        assert_eq!(key, saved["key"].as_str().unwrap_or_default(), "回显须等于盘上密钥");
        // ④ 审计留痕：audit_log 有 remote.key_reveal 行；target 只落掩码、全文绝不落库
        let conn = crate::util::mem_db();
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM audit_log WHERE action='remote.key_reveal'",
            [], |r| r.get(0)).unwrap_or(0);
        assert!(n >= 1, "明文回显必须留审计痕");
        let leak: i64 = conn.query_row(
            "SELECT COUNT(*) FROM audit_log WHERE action='remote.key_reveal' AND (target_id LIKE ?1 OR details LIKE ?1)",
            [format!("%{key}%")], |r| r.get(0)).unwrap_or(0);
        assert_eq!(leak, 0, "审计只落掩码，密钥全文不得入库");
        // 钉定目录不回收（env 一致性约束：ST_HOME 仍指向它，后续未钉定测试要能解析）
    }

    /// 真钥匙串验证（默认关，须手动单跑——写/删一次性弃子账户，避免并行测试
    /// 污染机器级钥匙串工件）：
    /// `cargo test --lib -- --ignored t7_kc_put` —— 断言 stdin 写入 + 回读一致 + 清理。
    /// 平行佐证：security -i 机制已在 macOS 实机 shell 验证（stdin 喂命令/upsert/
    /// 错误命令退出码 1，见 kc_put 注释）。
    #[test]
    #[ignore = "写真钥匙串（一次性弃子账户 shutong.__t7_verify，跑完即删）；仅手动验证用"]
    fn t7_kc_put_stdin_writes_real_keychain() {
        let acc = "shutong.__t7_verify";
        let val = "T7verify_Abc123";
        kc_put(acc, val).expect("security -i stdin 写入 + find 回读复核须双通过");
        assert_eq!(kc_get(acc).as_deref(), Some(val), "缓存/钥匙串读回与写入一致");
        kc_delete(acc);
        assert!(kc_get(acc).is_none(), "验证账户已清理");
    }
}

#[cfg(test)]
pub(crate) mod remote_users_tests {
    use super::*;
    use crate::util::row_ok;

    fn cfg_fixture() -> serde_json::Value {
        serde_json::json!({
            "enabled": true, "key": "MASTERKEY000000000000000000000",
            "users": {
                "alice": {"enabled": true, "role": "editor", "spaces": ["default", "sp_a"], "retrieval_mode": "merged", "key": "ALICEKEY0000000000000000000000"},
                "bob-view": {"enabled": true, "role": "viewer", "spaces": ["sp_a"], "retrieval_mode": "personal", "key": "BOBKEY0000000000000000000000000"},
                "ghost": {"enabled": false, "role": "editor", "spaces": ["default"], "retrieval_mode": "merged", "key": "GHOSTKEY00000000000000000000000"}
            }
        })
    }

    #[test]
    fn principal_by_key_matrix() {
        let cfg = cfg_fixture();
        let master = remote_principal_by_key(&cfg, "MASTERKEY000000000000000000000").unwrap();
        assert_eq!(master.role, "owner");
        assert!(remote_allow_space(&master, "any_space"), "主 key 通配全空间");
        let alice = remote_principal_by_key(&cfg, "ALICEKEY0000000000000000000000").unwrap();
        assert_eq!((alice.user.as_str(), alice.role.as_str()), ("alice", "editor"));
        assert!(remote_allow_space(&alice, "sp_a"));
        assert!(!remote_allow_space(&alice, "sp_x"), "白名单外拒绝");
        let bob = remote_principal_by_key(&cfg, "BOBKEY0000000000000000000000000").unwrap();
        assert_eq!(bob.retrieval_mode, "personal");
        assert!(remote_principal_by_key(&cfg, "GHOSTKEY00000000000000000000000").is_none(), "停用身份失效");
        assert!(remote_principal_by_key(&cfg, "WRONGKEY").is_none(), "错 key 无身份");
        assert!(remote_principal_by_key(&cfg, "").is_none(), "空 key 无身份");
    }

    #[test]
    fn user_key_surface_scoping() {
        assert!(user_key_path_allowed("/remote-api/v1/search"));
        assert!(user_key_path_allowed("/remote-api/v1/memories"));
        assert!(!user_key_path_allowed("/api/memories"), "普通 API 面拒绝");
        assert!(!user_key_path_allowed("/api/v2/remote/users"), "管理面拒绝（仅本机无 key）");
        assert!(!user_key_path_allowed("/api/config"));
    }

    /// 身份 key 的 /ui 完整面只读白名单矩阵——方法+路径组合，
    /// 写/管理/跑模型 POST 拒，读面放行；宽前缀不吞未列端点
    #[test]
    fn identity_api_allowlist_matrix() {
        use axum::http::Method;
        let g = Method::GET;
        let p = Method::POST;
        let d = Method::DELETE;
        // 读面放行
        assert!(identity_api_allowed(&g, "/api/auth/status"));
        assert!(identity_api_allowed(&g, "/api/stats"));
        assert!(identity_api_allowed(&g, "/api/spaces"));
        assert!(identity_api_allowed(&g, "/api/memory_detail"));
        assert!(identity_api_allowed(&g, "/api/v2/graph/neighborhood"));
        assert!(identity_api_allowed(&g, "/docs"), "文档站（0.6.119 接入提示词专区）身份可读");
        assert!(identity_api_allowed(&g, "/api/v2/context/bundle"), "SessionStart 钩子简报（0.6.123）");
        assert!(identity_api_allowed(&p, "/api/search"), "检索（读性质 POST）");
        assert!(identity_api_allowed(&p, "/api/v2/context/pack"), "上下文打包");
        // 收紧：问答管道全库注入+归档写副作用、artifacts 无空间维度——全撤
        assert!(!identity_api_allowed(&p, "/api/v2/graph/ask"), "图谱问答撤（mem_search 全库注入）");
        assert!(!identity_api_allowed(&p, "/api/v2/graph/interpret"), "图谱解读撤");
        assert!(!identity_api_allowed(&g, "/api/v2/graph/interpret/run123"), "解读结果撤");
        assert!(!identity_api_allowed(&g, "/api/artifact_detail"), "artifact_detail 撤（无空间维度）");
        // 本体词表跨空间全局层撤（与 ontology_read MCP 工具移
        // UNSUPPORTED 同口径）；/api/stats 保留但 handler 身份分支裁剪（不在本函数职责）
        assert!(!identity_api_allowed(&g, "/api/ontology"),
            "I2：ontology 跨空间全局层撤（身份定性拒）");
        // R：主题清单为跨空间全局层撤（红=修复前
        // 白名单放行 200 全库主题）——middleware 403 + conn.rs handler 级守卫双保险
        assert!(!identity_api_allowed(&g, "/api/v2/wiki/topics"),
            "R·修2：wiki/topics 跨空间全局层撤（身份定性拒）");
        // R：session_autoimport 白名单摘除（红=修复前
        // 放行直达 handler；原注释口径「upload_session EXEMPT」已过期—— 批 upload_session
        // 收 SCOPED、handler 已对身份拒）——middleware 统一 403，root/本机 Stop 钩子不受影响
        assert!(!identity_api_allowed(&p, "/api/session_autoimport"),
            "R·修3：session_autoimport 撤（扫宿主属运维动作，身份 key 中间件统一 403）");
        // /api/query_stats 查询量三维统计——跨空间聚合画像
        // （by_user 按调用方全量计数），不给身份 key 放行（默认拒，与 /api/ontology
        // 全局层定性同口径）
        assert!(!identity_api_allowed(&g, "/api/query_stats"),
            "U3：query_stats 不进身份白名单（跨空间聚合画像，身份 key 默认拒）");
        // 写/管理/敏感面拒绝
        assert!(!identity_api_allowed(&p, "/api/remember"), "写记忆拒");
        assert!(!identity_api_allowed(&d, "/api/v2/views/123"), "删视图拒");
        assert!(!identity_api_allowed(&p, "/api/v2/entities/delete"), "删实体拒");
        assert!(!identity_api_allowed(&g, "/api/config"), "配置面拒（含敏感）");
        assert!(!identity_api_allowed(&g, "/api/v2/remote/key"), "主密钥读拒");
        // KB 知识库卷浏览面对身份开放（红=修复前 /api/v2/sources
        // 与单段 {file} 均拒——middleware 403，语料面无空间维度定性过时）；lib=1
        // 强制与空间过滤（全行皆 lib 且行空间集合 ⊆ 授权集）在 handler 层
        assert!(identity_api_allowed(&g, "/api/v2/sources"),
            "KB 票：卷清单放行（lib=1 由 handler 强制）");
        assert!(identity_api_allowed(&g, "/api/v2/sources/xx.md"),
            "KB 票：单段卷全文放行（归属校验在 handler）");
        assert!(!identity_api_allowed(&g, "/api/v2/sources/"),
            "KB 票：空路径段不放行");
        assert!(!identity_api_allowed(&g, "/api/v2/sources/xx.md/extract/preview"),
            "KB 票：多段子资源（extract/preview 运维面）不放行");
        // 结构化会话只读端点对身份放行（空间过滤在 handler 层），批量导入保持仅 root
        assert!(identity_api_allowed(&g, "/api/v2/sessions"));
        assert!(identity_api_allowed(&g, "/api/v2/sessions/search"));
        assert!(identity_api_allowed(&g, "/api/v2/sessions/status"));
        assert!(identity_api_allowed(&g, "/api/v2/sessions/detail"));
        assert!(identity_api_allowed(&g, "/api/v2/sessions/export"));
        assert!(!identity_api_allowed(&p, "/api/v2/sessions/rename"));
        assert!(!identity_api_allowed(&p, "/api/v2/sessions/delete"));
        assert!(!identity_api_allowed(&p, "/api/v2/sessions/search"));
        assert!(!identity_api_allowed(&p, "/api/v2/sessions/status"));
        assert!(identity_api_allowed(&g, "/api/v2/sessions/codex:abc"));
        assert!(!identity_api_allowed(&g, "/api/v2/sessions/"));
        assert!(!identity_api_allowed(&g, "/api/v2/sessions/a/b"));
        assert!(!identity_api_allowed(&p, "/api/v2/sessions/import_batch"));
        assert!(!identity_api_allowed(&p, "/api/v2/sources/xx.md/reparse"), "reparse 写面拒");
        assert!(!identity_api_allowed(&p, "/api/v2/sources/xx.md/distill"), "distill 写面拒");
        assert!(!identity_api_allowed(&p, "/api/v2/sources/xx.md/ask"), "ask 跑模型面拒");
        assert!(!identity_api_allowed(&p, "/api/v2/sources/url"), "url 摄取写面拒");
        assert!(!identity_api_allowed(&p, "/api/v2/sources/report"), "report 写面拒");
        assert!(!identity_api_allowed(&p, "/api/v2/remote/start"), "随处访问管理拒");
        assert!(!identity_api_allowed(&p, "/api/backup/create"), "备份拒");
        assert!(!identity_api_allowed(&g, "/api/backup/settings/history"), "备份历史拒");
        assert!(!identity_api_allowed(&p, "/api/v2/automations/x/run"), "自动化拒（跑模型花钱）");
        // 前缀不吞：未列出的相邻路径默认拒
        assert!(!identity_api_allowed(&g, "/api/statsx"), "精确匹配，不吞 /api/statsx");
        assert!(!identity_api_allowed(&g, "/api/v2/graph/centrality/evil"), "精确匹配，不吞子路径");
        assert!(!identity_api_allowed(&g, "/api/v2/interpret/"), "前缀仅 /api/v2/graph/interpret/");
        assert!(!identity_api_allowed(&p, "/api/search/evil"), "POST 精确匹配");
    }

    /// /api 面身份空间 gate——注入/校验/空拒/shared 放行（与 /mcp space_gate 同语义）
    #[test]
    fn api_space_gate_semantics() {
    let _g6_home = crate::conn::g6_pin_home("api_space_gate_semantics"); // G6：钉数据根（本测试经 data_file 间接解析，防落生产）
        let allowed = vec!["default".to_string(), "proj".to_string()];
        // 未指定 → 注入首个授权空间
        assert_eq!(api_space_gate("", &allowed).unwrap(), "default");
        // 授权空间放行
        assert_eq!(api_space_gate("proj", &allowed).unwrap(), "proj");
        // 越权空间拒（错误消息明示）
        assert!(api_space_gate("secret", &allowed).is_err());
        // 空 allowed 拒
        assert!(api_space_gate("", &vec![]).is_err());
        assert!(api_space_gate("any", &vec![]).is_err());
    }

    /// api_space_gate_multi 语义——缺省注入全授权集、逗号多空间逐段校验、
    /// 去重保序、任一越权整体拒、空授权集/通配防御拒、shared 段放行（单值闸同判据）。
    #[test]
    fn g4_api_space_gate_multi_semantics() {
        let _g6_home = crate::conn::g6_pin_home("g4_api_space_gate_multi_semantics");
        let dual = vec!["alpha".to_string(), "beta".to_string()];
        // 缺省 → 注入全部授权空间（多空间身份升级点；红=现行单值闸只能注入首个）
        assert_eq!(api_space_gate_multi("", &dual).unwrap(),
            vec!["alpha".to_string(), "beta".to_string()]);
        // 单空间身份缺省 → 注入集=[唯一授权空间]（行为不变锚）
        let single = vec!["alpha".to_string()];
        assert_eq!(api_space_gate_multi("", &single).unwrap(), vec!["alpha".to_string()]);
        // 显式单空间 → 单元素集（零变化锚）
        assert_eq!(api_space_gate_multi("beta", &dual).unwrap(), vec!["beta".to_string()]);
        // 显式逗号多空间 → 逐段放行，去重保序
        assert_eq!(api_space_gate_multi("beta,alpha,beta", &dual).unwrap(),
            vec!["beta".to_string(), "alpha".to_string()]);
        // 空白/纯逗号段 → 视同缺省
        assert_eq!(api_space_gate_multi(" , ,", &dual).unwrap(), dual);
        // 任一段越权 → 整体拒，文案指名越权段（同现行风格）
        assert_eq!(api_space_gate_multi("alpha,secret", &dual).unwrap_err(),
            "空间 secret 不在该身份可访问范围");
        // 空 allowed 拒（同现行）
        assert!(api_space_gate_multi("", &vec![]).is_err());
        assert!(api_space_gate_multi("alpha", &vec![]).is_err());
        // 通配授权集防御拒（同现行）
        assert!(api_space_gate_multi("", &vec!["*".to_string()]).is_err());
        // shared 段放行（与单值闸同判据：space_sharing=shared 可显式请求）。
        // 全程持 ST_HOME_TEST_LOCK（set_var+mem_db 查询同锁窗内完成——g6_pin_home
        // 即放锁，并行批下与持锁夹具测试竞态，G4 首跑观测表明）
        let _lock = crate::rules_api::ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _dir = std::env::temp_dir().join(format!("st_g4gate_{}", crate::uuid_v4()[..8].to_string()));
        std::fs::create_dir_all(&_dir).unwrap();
        std::env::set_var("ST_HOME", _dir.to_str().unwrap());
        let c = rusqlite::Connection::open(_dir.join("memory.db")).unwrap();
        c.execute_batch("CREATE TABLE spaces(id TEXT PRIMARY KEY, name TEXT DEFAULT '',
            sharing TEXT DEFAULT 'strict', archived INTEGER DEFAULT 0);
            INSERT INTO spaces(id,sharing) VALUES('pub','shared');").unwrap();
        assert_eq!(api_space_gate_multi("alpha,pub", &single).unwrap(),
            vec!["alpha".to_string(), "pub".to_string()]);
        // 归档 shared 闸面照旧放行（与单值闸逐段同判据——归档过滤在消费端，
        // spaces_pred shared_space_ids/spaces_list 既有口径）
        c.execute("UPDATE spaces SET archived=1 WHERE id='pub'", []).unwrap();
        assert_eq!(api_space_gate_multi("pub", &single).unwrap(), vec!["pub".to_string()],
            "闸面 shared 判据与单值闸同源（space_sharing 不查 archived）");
    }

    /// 索引同文件去重 SQL 语义——同 file+text 每组留最老 rowid；
    /// 跨文件同文本互不影响（各文件各留一份，保留来源证据）
    #[test]
    fn index_dedup_keeps_oldest_per_file() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE chunks(id INTEGER PRIMARY KEY, file TEXT, text TEXT)").unwrap();
        let ins = |conn: &Connection, id: i64, f: &str, t: &str| conn.execute(
            "INSERT INTO chunks(id,file,text) VALUES(?,?,?)", rusqlite::params![id, f, t]).unwrap();
        ins(&conn, 1, "a.md", "同文本"); ins(&conn, 2, "a.md", "同文本"); ins(&conn, 3, "a.md", "同文本");
        ins(&conn, 4, "b.md", "同文本"); ins(&conn, 5, "b.md", "同文本"); // 跨文件同文本
        ins(&conn, 6, "a.md", "独有文本");
        let n = conn.execute(
            "DELETE FROM chunks WHERE rowid NOT IN (SELECT MIN(rowid) FROM chunks GROUP BY file, text)", []).unwrap();
        // a.md 同文本去 2（id 2,3）+ b.md 同文本去 1（id 5）
        assert_eq!(n, 3);
        let left: Vec<(i64, String)> = conn.prepare("SELECT id, file FROM chunks ORDER BY id").unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().filter_map(row_ok).collect();
        // a.md 留 id=1（同文本最老）与 id=6（独有）；b.md 留 id=4
        assert_eq!(left, vec![(1, "a.md".into()), (4, "b.md".into()), (6, "a.md".into())]);
    }

    fn tmp_access_path(tag: &str) -> String {
        let dir = std::env::temp_dir().join(format!("st-ru-{tag}-{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("remote_access.json").to_str().unwrap().to_string()
    }

    #[test]
    fn users_upsert_delete_roundtrip() {
    let _g6_home = crate::conn::g6_pin_home("users_upsert_delete_roundtrip"); // G6：钉数据根（本测试经 data_file 间接解析，防落生产）
        let p = tmp_access_path("crud");
        let body = serde_json::json!({"name": "同事甲", "role": "editor", "spaces": ["default"], "retrieval_mode": "merged"});
        let r = remote_users_upsert_at(&p, &body, "t0").unwrap();
        assert_eq!(r["created"], true);
        // 重名更新不换 key；regenerate 换 key
        let r2 = remote_users_upsert_at(&p, &body, "t1").unwrap();
        assert_eq!(r2["created"], false);
        let r3 = remote_users_upsert_at(&p, &serde_json::json!({
            "name": "同事甲", "role": "viewer", "spaces": ["sp_a"], "retrieval_mode": "personal",
            "regenerate_key": true}), "t2").unwrap();
        assert_ne!(r["key_masked"], r3["key_masked"], "regenerate 换 key");
        // 身份 key 可解析出更新后的角色
        let cfg = load_remote_access_at(&p).unwrap();
        let key = cfg["users"]["同事甲"]["key"].as_str().unwrap().to_string();
        let pr = remote_principal_by_key(&cfg, &key).unwrap();
        assert_eq!((pr.role.as_str(), pr.retrieval_mode.as_str()), ("viewer", "personal"));
        // 校验拒绝矩阵
        assert!(remote_users_upsert_at(&p, &serde_json::json!({"name": "owner", "role": "viewer", "spaces": ["default"]}), "t").is_err(), "保留名");
        assert!(remote_users_upsert_at(&p, &serde_json::json!({"name": "x", "role": "admin", "spaces": ["default"]}), "t").is_err(), "非法角色");
        assert!(remote_users_upsert_at(&p, &serde_json::json!({"name": "x", "role": "viewer", "spaces": []}), "t").is_err(), "空空间");
        // 删除
        assert!(remote_users_delete_at(&p, "同事甲").unwrap()["ok"] == true);
        assert!(remote_users_delete_at(&p, "同事甲").is_err(), "再删报不存在");
    }

    #[test]
    fn pairing_binds_user_key() {
        // 子票 a（e1b 纪律，参照 api_remote pin_home_locked 先例）：全程长持
        // ST_HOME_TEST_LOCK + 内联钉定。旧 g6_pin_home 短持锁（set_var 后即 drop），
        // 全量并行下邻居重钉 ST_HOME 后，本测试 audit→mem_db→data_file 间接解析
        // 落进邻居数据根（ 观察③：单跑绿全量偶红根因）。内联钉定勿再调
        // g6_pin_home：其内部再取本锁=非重入死锁。
        let _g = crate::rules_api::ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st-f8pair-{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        crate::log::log_path_override_set(
            Some(dir.join("logs/kernel.log").to_str().unwrap().to_string()));
        let p = tmp_access_path("pair");
        let mk = ensure_remote_access_at(&p)["key"].as_str().unwrap().to_string();
        remote_users_upsert_at(&p, &serde_json::json!({
            "name": "alice", "role": "editor", "spaces": ["default"], "retrieval_mode": "merged"}), "t0").unwrap();
        let alice_key = load_remote_access_at(&p).unwrap()["users"]["alice"]["key"].as_str().unwrap().to_string();
        // 未绑定身份 → 主 key
        let url = create_pair_token_at(&p, "h", 100, None).unwrap();
        let tok = url.rsplit("pair=").next().unwrap().to_string();
        assert_eq!(redeem_pair_token_at(&p, &tok, 110).unwrap(), mk);
        // 绑定 alice → alice 的 key
        let url2 = create_pair_token_at(&p, "h", 200, Some("alice")).unwrap();
        let tok2 = url2.rsplit("pair=").next().unwrap().to_string();
        assert_eq!(redeem_pair_token_at(&p, &tok2, 210).unwrap(), alice_key, "兑换出该身份的 key");
        // 不存在身份 → 生成拒绝
        assert!(create_pair_token_at(&p, "h", 300, Some("nobody")).is_err());
        // 停用身份：兑换失败
        remote_users_upsert_at(&p, &serde_json::json!({
            "name": "alice", "role": "editor", "spaces": ["default"], "enabled": false}), "t1").unwrap();
        let url3 = create_pair_token_at(&p, "h", 400, Some("alice"));
        assert!(url3.is_err(), "停用身份不可发链接");
    }
}

#[cfg(test)]
pub(crate) mod mcp_owner_key_tests {
    use crate::agent::mcp_owner_key_ok;
    #[test]
    fn owner_key_passes_mcp_without_bearer() {
        let cfg = serde_json::json!({"key": "MASTER0000000000000000000000"});
        let mut h = axum::http::HeaderMap::new();
        assert!(!mcp_owner_key_ok(&h, &cfg), "无 key 拒绝");
        h.insert("x-shutong-key", "wrong".parse().unwrap());
        assert!(!mcp_owner_key_ok(&h, &cfg), "错 key 拒绝");
        h.insert("x-shutong-key", "MASTER0000000000000000000000".parse().unwrap());
        assert!(mcp_owner_key_ok(&h, &cfg), "主 key 单头放行");
        assert!(!mcp_owner_key_ok(&h, &serde_json::json!({})), "无主 key 配置拒绝");
    }
}

#[cfg(test)]
pub(crate) mod root_auth_tests {
    use super::*;
    fn tmp_auth(tag: &str) -> String {
        std::env::set_var("ST_AUTH_MIRROR", "0");
        std::env::set_var("ST_AUTH_MIRROR", "0"); // 单测禁写真镜像（防测试令牌污染）
        std::env::set_var("ST_VAULT", "0"); // 单测关钥匙串（防测试密钥污染真保险箱）
        std::env::set_var("ST_VAULT", "0"); // 单测关钥匙串（防测试密钥污染真保险箱）
        std::env::set_var("ST_PBKDF2_ITERS", "1000"); // 降档：210k×多测会拖死/OOM
        let dir = std::env::temp_dir().join(format!("st-auth-{tag}-{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("auth.json").to_str().unwrap().to_string()
    }
    #[test]
    fn pbkdf2_roundtrip_and_salted() {
        let h1 = pbkdf2_sha256("pass-word-8", "saltA", 1_000);
        let h2 = pbkdf2_sha256("pass-word-8", "saltA", 1_000);
        let h3 = pbkdf2_sha256("pass-word-8", "saltB", 1_000);
        let h4 = pbkdf2_sha256("pass-word-9", "saltA", 1_000);
        assert_eq!(h1, h2, "确定性");
        assert_ne!(h1, h3, "盐不同哈希不同");
        assert_ne!(h1, h4, "密码不同哈希不同");
        assert_eq!(h1.len(), 64);
    }
    #[test]
    fn init_state_and_verify() {
        let p = tmp_auth("init");
        assert!(!auth_initialized_at(&p));
        assert!(auth_session_issue_at(&p, "root", "t", 100).is_err(), "未初始化不可签会话");
        let mut a = serde_json::json!({"root_user": "root"});
        a["salt"] = serde_json::json!("s1");
        a["hash"] = serde_json::json!(pbkdf2_sha256("right-pass", "s1", pbkdf2_iters()));
        save_auth_at(&p, &a).unwrap();
        assert!(auth_initialized_at(&p));
        assert!(auth_verify_password_at(&p, "right-pass"));
        assert!(!auth_verify_password_at(&p, "wrong-pass"));
    }
    #[test]
    fn session_lifecycle_sliding_and_revoke() {
        let p = tmp_auth("sess");
        save_auth_at(&p, &serde_json::json!({"root_user": "root", "salt": "s", "hash": "x"})).unwrap();
        let t = auth_session_issue_at(&p, "root", "ui", 1000).unwrap();
        assert!(auth_session_valid_at(&p, &t, 1500), "有效期内通过");
        assert!(!auth_session_valid_at(&p, "wrong", 1500));
        // 过期验证用未触碰过的新令牌（validate 即滑动续期，先验过期再验滑动）
        let t2 = auth_session_issue_at(&p, "root", "ui2", 2000).unwrap();
        assert!(!auth_session_valid_at(&p, &t2, 2000 + 30*86400 + 1), "过期拒绝");
        assert!(auth_session_valid_at(&p, &t, 1500 + 10), "滑动续期后仍有效");
        assert!(auth_session_revoke_at(&p, &t));
        assert!(!auth_session_valid_at(&p, &t, 1500), "吊销后失效");
        assert!(!auth_session_revoke_at(&p, &t), "重复吊销 false");
    }
    #[test]
    fn cli_token_ensure_stable() {
        // 观测补强后首签发分支 audit→mem_db
        // →data_file 写数据根——全程长持 ST_HOME_TEST_LOCK + 钉定（e1b 纪律，
        // pairing_binds_user_key 先例）；不钉=测试审计行落生产 memory.db（夹具纪律）。
        let _g = crate::rules_api::ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let p = tmp_auth("cli");
        let dir = std::path::Path::new(&p).parent().unwrap().to_path_buf();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        crate::log::log_path_override_set(
            Some(dir.join("logs/kernel.log").to_str().unwrap().to_string()));
        let t1 = auth_cli_token_ensure_at(&p).unwrap();
        let t2 = auth_cli_token_ensure_at(&p).unwrap();
        assert_eq!(t1, t2, "惰性签发后稳定不变");
        assert!(auth_cli_token_valid_at(&p, &t1));
        assert!(!auth_cli_token_valid_at(&p, "nope"));
        assert!(!auth_cli_token_valid_at(&p, ""));
    }
}

#[cfg(test)]
pub(crate) mod auth_concurrency_tests {
    use super::*;
    /// 并发签发+续期互踩回归——修复前读改写竞争会丢会话（线上 401 根因）
    #[test]
    fn concurrent_issue_and_validate_lose_no_sessions() {
        std::env::set_var("ST_AUTH_MIRROR", "0");
        std::env::set_var("ST_VAULT", "0"); // 单测关钥匙串（防测试密钥污染真保险箱）
        let dir = std::env::temp_dir().join(format!("st-auth-conc-{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("auth.json").to_str().unwrap().to_string();
        save_auth_at(&p, &serde_json::json!({"root_user": "root", "salt": "s", "hash": "x"})).unwrap();
        let n: usize = 8;
        let mut handles = vec![];
        let pp = std::sync::Arc::new(p.clone());
        for i in 0..n {
            let pp = pp.clone();
            handles.push(std::thread::spawn(move || {
                let t = auth_session_issue_at(&pp, "root", &format!("s{i}"), 1000 + i as u64).unwrap();
                // 签发后立即高频并发校验（触发滑动节流路径）
                for _ in 0..20 {
                    assert!(auth_session_valid_at(&pp, &t, 1100 + (i as u64) * 10));
                }
                t
            }));
        }
        let tokens: Vec<String> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        let a = load_auth_at(&p);
        let count = a["sessions"].as_array().map(|l| l.len()).unwrap_or(0);
        assert_eq!(count, n, "并发签发 {n} 会话须全部存活（实存 {count}）——丢失即读改写竞态回归");
        for t in &tokens {
            assert!(auth_session_valid_at(&p, t, 120_000), "全部令牌仍可校验");
        }
    }
}

#[cfg(test)]
pub(crate) mod auth_account_tests {
    use super::*;
    /// 隔离审计日志与凭证存储，持锁到测试结束。
    fn prep(tag: &str) -> (String, std::sync::MutexGuard<'static, ()>) {
        let g = crate::rules_api::ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        std::env::set_var("ST_AUTH_MIRROR", "0");
        std::env::set_var("ST_VAULT", "0"); // 单测关钥匙串（防测试密钥污染真保险箱）
        std::env::set_var("ST_PBKDF2_ITERS", "1000");
        let dir = std::env::temp_dir().join(format!("st-acct-{tag}-{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        crate::log::log_path_override_set(
            Some(dir.join("logs/kernel.log").to_str().unwrap().to_string()));
        let p = dir.join("auth.json").to_str().unwrap().to_string();
        save_auth_at(&p, &serde_json::json!({"root_user": "root", "salt": "s",
            "hash": pbkdf2_sha256("old-pass-8", "s", pbkdf2_iters())})).unwrap();
        (p, g)
    }
    #[test]
    fn password_change_matrix() {
        let (p, _g) = prep("pw");
        let cur = auth_session_issue_at(&p, "root", "ui", 1000).unwrap();
        let other = auth_session_issue_at(&p, "root", "phone", 1000).unwrap();
        // 旧密码错 → 拒
        assert!(auth_password_change_at(&p, "wrong-pass", "new-pass-88", &cur, 2000).is_err());
        // 新密码弱 → 拒
        assert!(auth_password_change_at(&p, "old-pass-8", "short", &cur, 2000).is_err());
        // 正确流程 → 哈希轮换 + other 吊销 + cur 存活
        auth_password_change_at(&p, "old-pass-8", "new-pass-88", &cur, 2000).unwrap();
        assert!(auth_verify_password_at(&p, "new-pass-88"));
        assert!(!auth_verify_password_at(&p, "old-pass-8"));
        assert!(auth_session_valid_at(&p, &cur, 2100), "当前会话保留");
        assert!(!auth_session_valid_at(&p, &other, 2100), "其他会话吊销");
    }
    #[test]
    fn sessions_list_and_revoke_by_id() {
        let (p, _g) = prep("sess");
        let keep = auth_session_issue_at(&p, "root", "ui", 1000).unwrap();
        let kick = auth_session_issue_at(&p, "root", "pad", 1000).unwrap();
        let list = auth_sessions_list_at(&p);
        assert_eq!(list.len(), 2);
        assert!(list.iter().all(|s| s["id"].as_str().unwrap_or("").len() == 8), "id 为 8 位掩码");
        let kick_id: String = {
            let a = load_auth_at(&p);
            a["sessions"].as_array().unwrap().iter()
                .find(|s| s["token_hash"].as_str() == Some(sha256_hex(&kick).as_str()))
                .map(|s| s["token_hash"].as_str().unwrap_or("")[..8].to_string()).unwrap()
        };
        let n = auth_session_revoke_by_id_at(&p, &kick_id, &keep).unwrap();
        assert_eq!(n, 1);
        assert!(!auth_session_valid_at(&p, &kick, 1100));
        assert!(auth_session_valid_at(&p, &keep, 1100));
    }
    #[test]
    fn cli_token_reset_rotates() {
        let (p, _g) = prep("cli");
        let t1 = auth_cli_token_ensure_at(&p).unwrap();
        let t2 = auth_cli_token_reset_at(&p).unwrap();
        assert_ne!(t1, t2);
        assert!(auth_cli_token_valid_at(&p, &t2));
        assert!(!auth_cli_token_valid_at(&p, &t1), "旧机器令牌即废");
    }

    /// 登录响应附带机器令牌——GUI 凭据升级为机器令牌
    /// 池形态（与 CLI 同池）。修复前登录只发 30 天会话令牌，sessions 数组任何运维
    /// （owner 手动吊销/改密全吊销）即掉登录重输密码；
    /// 机器令牌跨内核重启、跨 sessions 运维生存。ensure Err（隔离域/钥匙串不可读）
    /// → cli_token 空串，UI 回退会话令牌（原行为零回退）。
    #[tokio::test]
    async fn g1_login_response_carries_machine_token() {
        let (p, _g) = prep("g1login");
        let r = auth_login_api(Json(serde_json::json!({
            "username": "root", "password": "old-pass-8"
        }))).await;
        assert_eq!(r.status(), 200, "正确口令登录成功");
        let body = axum::body::to_bytes(r.into_body(), 1 << 16).await.unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["ok"], serde_json::json!(true));
        let sess = v["token"].as_str().unwrap_or_default();
        assert!(!sess.is_empty(), "会话令牌照发（回退锚/多设备语义不变）");
        assert!(auth_session_valid_at(&p, sess, now_unix()), "会话令牌可校验");
        let cli = v["cli_token"].as_str().unwrap_or_default();
        assert!(!cli.is_empty(), "登录响应须附带机器令牌（G1 核心）");
        assert!(auth_cli_token_valid_at(&p, cli), "机器令牌与盘上 cli_token 池一致");
        assert_eq!(cli, auth_cli_token_ensure_at(&p).unwrap(),
            "响应机器令牌=惰性签发稳定值（幂等，跨重启不变）");
        assert_ne!(sess, cli, "两种凭据形态分离（会话可吊销/机器令牌常驻）");
    }

    /// 初始化响应同款附带机器令牌（首启向导完成即入机器令牌形态，二段式不落会话依赖）
    #[tokio::test]
    async fn g1_init_response_carries_machine_token() {
        let g = crate::rules_api::ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        std::env::set_var("ST_AUTH_MIRROR", "0");
        std::env::set_var("ST_VAULT", "0");
        std::env::set_var("ST_PBKDF2_ITERS", "1000");
        let dir = std::env::temp_dir().join(format!("st-g1-init-{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        crate::log::log_path_override_set(
            Some(dir.join("logs/kernel.log").to_str().unwrap().to_string()));
        // 不预写 auth.json：init 只在未初始化数据根可用
        let r = auth_init_api(Json(serde_json::json!({
            "username": "tester", "password": "testpass123"
        }))).await;
        assert_eq!(r.status(), 200, "全新数据根初始化成功");
        let body = axum::body::to_bytes(r.into_body(), 1 << 16).await.unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["ok"], serde_json::json!(true));
        assert!(!v["token"].as_str().unwrap_or_default().is_empty(), "初始化会话令牌照发");
        let cli = v["cli_token"].as_str().unwrap_or_default();
        assert!(!cli.is_empty(), "初始化响应须附带机器令牌（G1 核心）");
        assert!(auth_cli_token_valid_at(&auth_file(), cli), "初始化机器令牌与盘上一致");
        drop(g);
    }

    /// G1 生存差异锚（此处价值所在）：吊销全部会话后——会话令牌 401 形态、机器令牌仍有效
    /// （CLI doctor 跨重启/跨吊销永在的同款语义）；重启持久性由黑盒另证（同二进制重启
    /// 两种凭据均 200，见票报告）。
    #[tokio::test]
    async fn g1_machine_token_survives_session_revocation() {
        let (p, _g) = prep("g1surv");
        let r = auth_login_api(Json(serde_json::json!({
            "username": "root", "password": "old-pass-8"
        }))).await;
        let body = axum::body::to_bytes(r.into_body(), 1 << 16).await.unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let sess = v["token"].as_str().unwrap_or_default().to_string();
        let cli = v["cli_token"].as_str().unwrap_or_default().to_string();
        assert!(auth_session_revoke_at(&p, &sess), "吊销登录会话（owner 管理页同款动作）");
        assert!(!auth_session_valid_at(&p, &sess, now_unix()), "被吊销会话即失效");
        assert!(auth_cli_token_valid_at(&p, &cli), "机器令牌不受 sessions 运维影响（G1）");
    }
}

/// 回归组：隔离域进程（钥匙串不可读：ST_VAULT=0 /
/// MIRROR=0 隔离声明 / ACL 不含本进程）对「已配置 kc: 引用」的 auth.json——
/// ensure 不得铸造新令牌、reset 不得盲轮换。路径入参 + 临时目录，不碰生产。
#[cfg(test)]
pub(crate) mod g6_cli_token_isolation_tests {
    use super::*;

    /// 独立夹具：kc 关闭 + 镜像关 + 持锁钉 ST_HOME（e1b 纪律，锁守卫由测试持有）——
    /// reset 会 audit→mem_db→data_file 写数据根、secret_store 降级会 log_event，
    /// 不钉=写生产（G6 事故类）；日志另叠 G3 线程级 override 双保险。
    fn g6_dir(tag: &str) -> (String, std::sync::MutexGuard<'static, ()>) {
        let g = crate::rules_api::ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        std::env::set_var("ST_AUTH_MIRROR", "0");
        std::env::set_var("ST_VAULT", "0");
        std::env::set_var("ST_PBKDF2_ITERS", "1000");
        let dir = std::env::temp_dir().join(format!("st-g6-{tag}-{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        crate::log::log_path_override_set(
            Some(dir.join("logs/kernel.log").to_str().unwrap().to_string()));
        (dir.to_str().unwrap().to_string(), g)
    }
    fn write_auth(p: &str, cli_token: Option<&str>) {
        let mut a = serde_json::json!({"root_user": "root", "salt": "s", "hash": "x"});
        if let Some(t) = cli_token { a["cli_token"] = serde_json::json!(t); }
        save_auth_at(p, &a).unwrap();
    }

    /// ensure：kc: 引用不可读 → 拒绝铸造 + auth.json 零改写（修复前=铸新明文落盘，
    /// 内核 migrate 再覆盖钥匙串）
    #[test]
    fn ensure_refuses_mint_on_unreadable_kc_ref() {
        let (dir, _g) = g6_dir("ensure-ref");
        let p = format!("{dir}/auth.json");
        // 不存在的 kc: 账户模拟「钥匙串引用不可读」（隔离上下文 kc 关闭同效）
        write_auth(&p, Some("kc:shutong.ghost.g6.nonexistent"));
        let before = std::fs::read_to_string(&p).unwrap();
        let err = auth_cli_token_ensure_at(&p).unwrap_err();
        assert!(err.contains("拒绝铸造"), "语义=拒绝铸造新令牌，实际: {err}");
        assert_eq!(std::fs::read_to_string(&p).unwrap(), before, "auth.json 必须零改写");
    }

    /// ensure：字段真缺失/空明文 → 仍正常首次签发（原惰性签发语义不回归）
    #[test]
    fn ensure_mints_when_field_missing_or_empty() {
        let (dir, _g) = g6_dir("ensure-mint");
        let p = format!("{dir}/auth.json");
        write_auth(&p, None);
        let t1 = auth_cli_token_ensure_at(&p).unwrap();
        assert!(!t1.is_empty());
        assert_eq!(auth_cli_token_ensure_at(&p).unwrap(), t1, "签发后稳定");
        // 空明文=未配置
        let p2 = format!("{dir}/auth2.json");
        write_auth(&p2, Some(""));
        assert!(!auth_cli_token_ensure_at(&p2).unwrap().is_empty(), "空明文视为未配置走签发");
    }

    /// reset：kc: 引用不可读 → 拒绝重置 + auth.json 零改写（修复前=铸新令牌 +
    /// secret_store 直接 kc_put 覆盖生产钥匙串账户）
    #[test]
    fn reset_refuses_when_kc_ref_unreadable() {
        let (dir, _g) = g6_dir("reset-ref");
        let p = format!("{dir}/auth.json");
        write_auth(&p, Some("kc:shutong.ghost.g6.nonexistent"));
        let before = std::fs::read_to_string(&p).unwrap();
        let err = auth_cli_token_reset_at(&p).unwrap_err();
        assert!(err.contains("拒绝重置"), "语义=拒绝盲轮换，实际: {err}");
        assert_eq!(std::fs::read_to_string(&p).unwrap(), before, "auth.json 必须零改写");
    }

    /// reset：非 kc: 明文形态（可读）→ 显式重置语义保留（不误伤正常用法；
    /// kc 关闭时 secret_store 降级明文落盘，属既有行为）
    #[test]
    fn reset_proceeds_on_readable_plaintext() {
        let (dir, _g) = g6_dir("reset-ok");
        let p = format!("{dir}/auth.json");
        write_auth(&p, Some("st_plain_old_token_value_012345"));
        let t2 = auth_cli_token_reset_at(&p).unwrap();
        assert_ne!(t2, "st_plain_old_token_value_012345");
        assert!(auth_cli_token_valid_at(&p, &t2), "新令牌按明文落盘形态可校验");
    }
}

/// 观测补强回归组：令牌轮换过程
/// 零审计/零日志/零 prev 归档，事后取证只能靠文件 mtime/钥匙串 mdat 反推。守卫洞
/// 已由 /tmp 根补全收口，本组钉四个观测点的留痕行为——今后任何同类事件当场
/// 留痕可查：①ensure 首签发（mint）审计+warn；②kc_put 机器凭据类（shutong.*）
/// 成功写入掩码留痕；③ensure 镜像内容变化（need=true）双掩码 warn；④secrets_migrate
/// cli_token vault 化审计行。夹具纪律同 g6（持 ST_HOME_TEST_LOCK 钉临时 ST_HOME
/// 全程 + ST_VAULT=0 关钥匙串 + 日志线程级 override 钉定）——生产零触碰。
#[cfg(test)]
pub(crate) mod token_rotation_obs_tests {
    use super::*;

    fn obs_dir(tag: &str) -> (String, std::sync::MutexGuard<'static, ()>) {
        let g = crate::rules_api::ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        std::env::set_var("ST_AUTH_MIRROR", "0");
        std::env::set_var("ST_VAULT", "0");
        std::env::set_var("ST_PBKDF2_ITERS", "1000");
        let dir = std::env::temp_dir().join(format!("st-obs-{tag}-{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        crate::log::log_path_override_set(
            Some(dir.join("logs/kernel.log").to_str().unwrap().to_string()));
        (dir.to_str().unwrap().to_string(), g)
    }
    /// 读本线程钉定的日志文件并解析成 JSONL 行（log_flush_wait 冲刷后调用）
    fn obs_log_lines() -> Vec<serde_json::Value> {
        let p = crate::log::log_path_override_get();
        std::fs::read_to_string(p).unwrap_or_default().lines()
            .filter_map(|l| serde_json::from_str(l).ok()).collect()
    }
    fn find_log<'a>(lines: &'a [serde_json::Value], needle: &str) -> Option<&'a serde_json::Value> {
        lines.iter().find(|v| v["msg"].as_str().map(|m| m.contains(needle)).unwrap_or(false))
    }

    /// ① mint 留痕：字段缺失触发首签发 → audit_log 有 auth.cli_token_mint 行
    /// （target=auth.json root_user、details=规范定语）+ kernel.log warn 行；
    /// 掩码红线：令牌明文不入任何留痕面。
    #[test]
    fn mint_leaves_audit_row_and_warn_log() {
        let (dir, _g) = obs_dir("mint");
        let p = format!("{dir}/auth.json");
        save_auth_at(&p, &serde_json::json!({"root_user": "root", "salt": "s", "hash": "x"})).unwrap();
        let t = auth_cli_token_ensure_at(&p).unwrap();
        assert!(!t.is_empty());
        // 审计行：audit→mem_db→data_file("memory.db") 落钉定 ST_HOME
        let conn = crate::util::mem_db();
        let (n, target, details): (i64, String, String) = conn.query_row(
            "SELECT COUNT(*), COALESCE(MAX(target_id),''), COALESCE(MAX(details),'') \
             FROM audit_log WHERE action='auth.cli_token_mint'", [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
        assert!(n >= 1, "首签发必须留审计行（事故前此分支零审计）");
        assert_eq!(target, "root", "target=auth.json root_user");
        assert_eq!(details, "CLI 令牌首签发（auth.json 无既有令牌）");
        assert!(!details.contains(&t), "审计绝不落令牌明文");
        // 日志行：warn / auth scope
        crate::log::log_flush_wait(2000);
        let lines = obs_log_lines();
        let w = find_log(&lines, "CLI 令牌首签发").expect("kernel.log 须有首签发行");
        assert_eq!(w["level"], "warn");
        assert_eq!(w["scope"], "auth");
        assert!(!w["msg"].as_str().unwrap().contains(&t), "日志绝不落令牌明文");
    }

    /// ①b mint 稳态不重复留痕：签发后二次 ensure（命中既有明文）不加审计行——
    /// 观测面只盯「新铸」事件，常态启动的 ensure 复读不涨噪音。
    #[test]
    fn mint_audit_only_on_first_issue() {
        let (dir, _g) = obs_dir("mint2");
        let p = format!("{dir}/auth.json");
        save_auth_at(&p, &serde_json::json!({"root_user": "root", "salt": "s", "hash": "x"})).unwrap();
        let t1 = auth_cli_token_ensure_at(&p).unwrap();
        assert_eq!(auth_cli_token_ensure_at(&p).unwrap(), t1, "签发后稳定（既有断言语义）");
        let conn = crate::util::mem_db();
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM audit_log WHERE action='auth.cli_token_mint'", [],
            |r| r.get(0)).unwrap();
        assert_eq!(n, 1, "两次 ensure 只应有一条首签发审计行（实存 {n}）");
    }

    /// ② kc_put 机器凭据留痕：shutong.* 前缀（secret_store 全部落此形态）写入成功
    /// 留 info（掩码恒定）；非 shutong 前缀不留痕。直接测留痕函数——kc_put 成功
    /// 路径须真钥匙串，测试域禁触（夹具纪律），该函数即 kc_put 成功路径的尾部调用。
    #[test]
    fn kc_put_machine_credential_logs_masked_only_for_shutong_prefix() {
        let (_dir, _g) = obs_dir("kcput");
        // shutong.* 机器凭据类 → 留痕（info/vault），值只落前 6 位掩码
        kc_put_log_machine_credential("shutong.cli_token", "OBSVKC_value_0123456789");
        crate::log::log_flush_wait(2000);
        let lines = obs_log_lines();
        let l = find_log(&lines, "钥匙串凭据写入 shutong.cli_token").expect("机器凭据写入须留痕");
        assert_eq!(l["level"], "info");
        assert_eq!(l["scope"], "vault");
        assert!(l["msg"].as_str().unwrap().contains(&mask_key("OBSVKC_value_0123456789")),
            "须含掩码形值: {}", l["msg"]);
        assert!(!l["msg"].as_str().unwrap().contains("OBSVKC_value_0123456789"),
            "红线：凭据明文绝不落日志");
        // 非 shutong 前缀（如 cloudflare token 类账户）不留痕
        kc_put_log_machine_credential("cloudflare_tunnel", "OBSVKC_other_9876543210");
        crate::log::log_flush_wait(2000);
        let lines2 = obs_log_lines();
        assert!(find_log(&lines2, "钥匙串凭据写入 cloudflare_tunnel").is_none(),
            "非机器凭据类账户不得留痕");
        assert!(find_log(&lines2, "OBSVKC_other_9876543210").is_none());
    }

    /// ③ 镜像内容变化告警：预置旧镜像 + auth.json 令牌与镜像不同（need=true）→
    /// warn 行含双掩码（旧→新），旧/新明文均不落日志；文件缺失形态旧值记 <absent>。
    /// 镜像写判定/写入语义零变化（只加日志），夹具沿用 g1 隔离域镜像手法
    /// （隔离域 ST_HOME + ST_AUTH_MIRROR=1 → 镜像落 $ST_HOME/.cli_token.mirror，
    /// 绝不触真实 ~/.shutong），用例尾恢复 MIRROR=0（env 一致性约束）。
    #[test]
    fn mirror_change_warns_masked_old_and_new() {
        let (dir, _g) = obs_dir("mirror");
        std::env::set_var("ST_AUTH_MIRROR", "1");
        std::env::set_var("ST_VAULT", "0");
        let p = format!("{dir}/auth.json");
        // 明文令牌（ensure 原样返回，不触钥匙串）；旧镜像内容与其不同 → need=true
        save_auth_at(&p, &serde_json::json!({"root_user": "root", "salt": "s", "hash": "x",
            "cli_token": "st_plain_new_token_value_01"})).unwrap();
        std::fs::write(format!("{dir}/.cli_token.mirror"), "oldmir_content_012345").unwrap();
        let t = auth_cli_token_ensure_at(&p).unwrap();
        assert_eq!(t, "st_plain_new_token_value_01", "明文分支原样返回（零行为变化）");
        crate::log::log_flush_wait(2000);
        let lines = obs_log_lines();
        let l = find_log(&lines, "CLI 令牌镜像变化").expect("镜像变化须留 warn");
        assert_eq!(l["level"], "warn");
        let msg = l["msg"].as_str().unwrap();
        assert!(msg.contains(&mask_key("oldmir_content_012345")), "旧值掩码在行内: {msg}");
        assert!(msg.contains(&mask_key(&t)), "新值掩码在行内: {msg}");
        assert!(!msg.contains("oldmir_content_012345") && !msg.contains(&t), "明文绝不落日志");
        // 文件缺失形态：旧值记 <absent>（镜像判定 need=true 语义与旧实现逐字节一致）
        std::fs::remove_file(format!("{dir}/.cli_token.mirror")).unwrap();
        save_auth_at(&p, &serde_json::json!({"root_user": "root", "salt": "s", "hash": "x",
            "cli_token": "st_plain_absent_case_value"})).unwrap();
        let t2 = auth_cli_token_ensure_at(&p).unwrap();
        crate::log::log_flush_wait(2000);
        let lines2 = obs_log_lines();
        let l2 = find_log(&lines2, "<absent>").expect("镜像缺失须记 <absent>");
        assert!(l2["msg"].as_str().unwrap().contains(&mask_key(&t2)), "新值掩码在行内");
        std::env::set_var("ST_AUTH_MIRROR", "0");
    }

    /// ④ vault 化审计行：真钥匙串迁移分支测试域禁触（夹具纪律）——以成功尾部
    /// cli_token_vault_finish 为锚：文件改写 kc: 引用（原语义）+ 既有 info 日志保留
    /// + 新增 audit 行（target=system、规范定语）；pre-vault 明文不落任何留痕面。
    #[test]
    fn cli_token_vault_finish_writes_audit_row() {
        let (dir, _g) = obs_dir("vault");
        let p = format!("{dir}/auth.json");
        save_auth_at(&p, &serde_json::json!({"root_user": "root", "salt": "s", "hash": "x",
            "cli_token": "st_plain_prevault_value_1"})).unwrap();
        let mut v = load_auth_at(&p);
        cli_token_vault_finish(&p, &mut v, "kc:shutong.cli_token", "st_plain_prevault_value_1");
        assert_eq!(load_auth_at(&p)["cli_token"].as_str(), Some("kc:shutong.cli_token"),
            "迁移尾部：文件改写为 kc: 引用（原语义不变）");
        assert_eq!(load_auth_at(&p)["cli_token_fp"].as_str(),
            Some(cli_token_fp_of("st_plain_prevault_value_1").as_str()),
            "vault 化同写序列归档明文指纹（缺失→首次采用静默归档）");
        let conn = crate::util::mem_db();
        let (n, target, details): (i64, String, String) = conn.query_row(
            "SELECT COUNT(*), COALESCE(MAX(target_id),''), COALESCE(MAX(details),'') \
             FROM audit_log WHERE action='auth.cli_token_vaulted'", [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
        assert!(n >= 1, "vault 化必须留审计行");
        assert_eq!(target, "system");
        assert_eq!(details, "cli_token 已迁入钥匙串（文件留 kc: 引用）");
        crate::log::log_flush_wait(2000);
        let lines = obs_log_lines();
        assert!(find_log(&lines, "auth.json cli_token 已迁入钥匙串").is_some(),
            "既有 info 日志语义保留");
        assert!(find_log(&lines, "st_plain_prevault_value_1").is_none(), "明文绝不落日志");
    }
}

/// 指纹归档 + boot 漂移探测回归组：
/// 生产内核侧「自己发现凭据被换」的能力——auth.json.cli_token_fp（sha256 前 16 hex，
/// 只存哈希）由合法写令牌路径（reset/mint/vault 化）同写序列归档；boot ensure 解析出
/// 当前令牌后比对，不匹配即 warn+audit（不阻断不自愈），报警后 fp 翻新（同漂移只报
/// 一次）。全形态：合法轮换不误报 / 毒化外部覆写报警一次 / 首次采用静默 / 损坏 fp 按
/// 缺失 / 隔离域跳过。夹具纪律同 token_rotation_obs_tests（持 ST_HOME_TEST_LOCK
/// 钉临时 ST_HOME 全程 + ST_VAULT=0 关钥匙串 + 日志线程级 override）——生产零触碰；
/// 哈希比对用注入值测（真钥匙串面禁触）。
#[cfg(test)]
pub(crate) mod cli_token_fp_drift_tests {
    use super::*;

    fn fp_dir(tag: &str) -> (String, std::sync::MutexGuard<'static, ()>) {
        let g = crate::rules_api::ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        std::env::set_var("ST_AUTH_MIRROR", "0");
        std::env::set_var("ST_VAULT", "0");
        std::env::set_var("ST_PBKDF2_ITERS", "1000");
        let dir = std::env::temp_dir().join(format!("st-fp-{tag}-{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        crate::log::log_path_override_set(
            Some(dir.join("logs/kernel.log").to_str().unwrap().to_string()));
        (dir.to_str().unwrap().to_string(), g)
    }
    fn fp_log_lines() -> Vec<serde_json::Value> {
        let p = crate::log::log_path_override_get();
        std::fs::read_to_string(p).unwrap_or_default().lines()
            .filter_map(|l| serde_json::from_str(l).ok()).collect()
    }
    fn fp_find_log<'a>(lines: &'a [serde_json::Value], needle: &str) -> Option<&'a serde_json::Value> {
        lines.iter().find(|v| v["msg"].as_str().map(|m| m.contains(needle)).unwrap_or(false))
    }
    fn write_auth(p: &str, extra: serde_json::Value) {
        let mut a = serde_json::json!({"root_user": "root", "salt": "s", "hash": "x"});
        if let Some(o) = extra.as_object() { for (k, v) in o { a[k] = v.clone(); } }
        save_auth_at(p, &a).unwrap();
    }
    fn drift_audit_count() -> i64 {
        crate::util::mem_db().query_row(
            "SELECT COUNT(*) FROM audit_log WHERE action='auth.cli_token_drift'", [],
            |r| r.get(0)).unwrap_or(0)
    }
    /// 复刻 lib.rs serve 启动链门控原样（Ok→probe / Err→skip）——接线形态的单元锚
    fn boot_gate(p: &str) {
        if let Ok(tok) = auth_cli_token_ensure_at(p) {
            cli_token_drift_probe_at(p, &tok);
        }
    }

    /// 指纹口径：sha256 前 16 hex（只存哈希不存明文）
    #[test]
    fn fp_is_sha256_prefix16() {
        assert_eq!(cli_token_fp_of("abc"), &sha256_hex("abc")[..16]);
        assert_eq!(cli_token_fp_of("abc").len(), 16);
        assert!(cli_token_fp_of("abc").chars().all(|c| c.is_ascii_hexdigit()));
    }

    /// mint 归档：首签发同写序列落 fp；boot 门控（ensure Ok→probe）不报警——
    /// 新铸令牌与归档天然一致（零误报）
    #[test]
    fn mint_archives_fp_and_boot_silent() {
        let (dir, _g) = fp_dir("mint");
        let p = format!("{dir}/auth.json");
        write_auth(&p, serde_json::json!({}));
        let t = auth_cli_token_ensure_at(&p).unwrap();
        assert_eq!(load_auth_at(&p)["cli_token_fp"].as_str(),
            Some(cli_token_fp_of(&t).as_str()), "首签发同写序列归档 fp");
        let before = drift_audit_count();
        boot_gate(&p);
        crate::log::log_flush_wait(2000);
        assert_eq!(drift_audit_count(), before, "合法 mint 后 boot 不报警");
        assert!(fp_find_log(&fp_log_lines(), "CLI 令牌指纹漂移").is_none());
    }

    /// 合法 reset 归档链：reset→fp 翻新为新令牌指纹，boot 不报警；二次 reset 同样
    /// 静默（报警面只认「归档≠当前」，合法轮换路径自身同步归档=永远一致）
    #[test]
    fn reset_archives_fp_and_boot_silent_twice() {
        let (dir, _g) = fp_dir("reset");
        let p = format!("{dir}/auth.json");
        write_auth(&p, serde_json::json!({}));
        let t1 = auth_cli_token_reset_at(&p).unwrap();
        assert_eq!(load_auth_at(&p)["cli_token_fp"].as_str(),
            Some(cli_token_fp_of(&t1).as_str()), "reset 同写序列归档 fp");
        let before = drift_audit_count();
        boot_gate(&p);
        crate::log::log_flush_wait(2000);
        assert_eq!(drift_audit_count(), before, "合法 reset 后 boot 不报警");
        let t2 = auth_cli_token_reset_at(&p).unwrap();
        assert_ne!(t1, t2);
        assert_eq!(load_auth_at(&p)["cli_token_fp"].as_str(),
            Some(cli_token_fp_of(&t2).as_str()), "二次 reset fp 随新令牌翻新");
        boot_gate(&p);
        assert_eq!(drift_audit_count(), before, "二次 reset 后 boot 仍不报警");
    }

    /// vault 化归档两形态：缺失→静默归档；归档与明文不匹配→**保留旧 fp**（时序红线：
    /// boot 序 migrate 先于探测，盲覆写会洗掉漂移证据）——随后 boot 探测报警一次并翻新
    #[test]
    fn vault_mismatch_keeps_old_fp_then_boot_alarms() {
        let (dir, _g) = fp_dir("vault");
        let p = format!("{dir}/auth.json");
        let fp_old = cli_token_fp_of("st_fp_vault_old_value_01");
        // 明文已被外部换成新值（毒化形态），归档 fp 仍指旧令牌
        write_auth(&p, serde_json::json!({"cli_token": "st_fp_vault_new_value_02",
            "cli_token_fp": fp_old}));
        let mut v = load_auth_at(&p);
        cli_token_vault_finish(&p, &mut v, "kc:shutong.cli_token", "st_fp_vault_new_value_02");
        assert_eq!(load_auth_at(&p)["cli_token_fp"].as_str(), Some(fp_old.as_str()),
            "vault 化遇不匹配保留旧 fp（不抢先洗证据）");
        // 默认部署形态 ensure 会把 kc: 引用解析出明文新值 → Ok → probe；夹具 VAULT=0 无法
        // 真开钥匙串，以注入值直测探测函数（哈希比对用注入值测——夹具纪律）
        let before = drift_audit_count();
        cli_token_drift_probe_at(&p, "st_fp_vault_new_value_02");
        crate::log::log_flush_wait(2000);
        assert_eq!(drift_audit_count(), before + 1, "漂移报警恰一次");
        assert_eq!(load_auth_at(&p)["cli_token_fp"].as_str(),
            Some(cli_token_fp_of("st_fp_vault_new_value_02").as_str()), "报警后 fp 翻新");
        // 缺失形态：无 fp → vault 化静默归档（首次采用迁移语义）
        let p2 = format!("{dir}/auth2.json");
        write_auth(&p2, serde_json::json!({"cli_token": "st_fp_vault_plain_first_03"}));
        let mut v2 = load_auth_at(&p2);
        cli_token_vault_finish(&p2, &mut v2, "kc:shutong.cli_token", "st_fp_vault_plain_first_03");
        assert_eq!(load_auth_at(&p2)["cli_token_fp"].as_str(),
            Some(cli_token_fp_of("st_fp_vault_plain_first_03").as_str()),
            "fp 缺失 → vault 化静默归档");
    }

    /// 毒化模拟主形态：归档 fp 后外部改令牌值（夹具内直改 auth.json 模拟钥匙串/
    /// 明文被覆写，外部写者不归档 fp）→ boot 探测报警恰一次 + fp 翻新 → 二次 boot
    /// 不再报（同漂移只报一次）；留痕面只落指纹，令牌明文零落日志/审计/归档字段
    #[test]
    fn poison_swap_alarms_once_then_silent() {
        let (dir, _g) = fp_dir("poison");
        let p = format!("{dir}/auth.json");
        let tok_a = "st_fp_poison_token_aaaa_01";
        let tok_b = "st_fp_poison_token_bbbb_02";
        write_auth(&p, serde_json::json!({"cli_token": tok_a,
            "cli_token_fp": cli_token_fp_of(tok_a)}));
        // 外部覆写：只换令牌不动 fp（非产品路径写者不归档）
        let mut a = load_auth_at(&p);
        a["cli_token"] = serde_json::json!(tok_b);
        save_auth_at(&p, &a).unwrap();
        let before = drift_audit_count();
        boot_gate(&p);
        crate::log::log_flush_wait(2000);
        assert_eq!(drift_audit_count(), before + 1, "漂移报警恰一次");
        let conn = crate::util::mem_db();
        let (target, details): (String, String) = conn.query_row(
            "SELECT COALESCE(MAX(target_id),''), COALESCE(MAX(details),'') \
             FROM audit_log WHERE action='auth.cli_token_drift'", [],
            |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(target, "system");
        assert!(details.contains(&cli_token_fp_of(tok_a)), "审计含归档旧指纹");
        assert!(details.contains(&cli_token_fp_of(tok_b)), "审计含当前新指纹");
        assert!(!details.contains(tok_a) && !details.contains(tok_b), "审计绝不落令牌明文");
        let lines = fp_log_lines();
        let w = fp_find_log(&lines, "CLI 令牌指纹漂移").expect("warn 行必须在");
        assert_eq!(w["level"], "warn");
        assert_eq!(w["scope"], "auth");
        let msg = w["msg"].as_str().unwrap();
        assert!(msg.contains(&cli_token_fp_of(tok_a)) && msg.contains(&cli_token_fp_of(tok_b)));
        assert!(!msg.contains(tok_a) && !msg.contains(tok_b), "日志绝不落令牌明文");
        assert!(msg.contains("非本内核合法轮换路径"), "行内带原因与排查指引");
        assert_eq!(load_auth_at(&p)["cli_token_fp"].as_str(),
            Some(cli_token_fp_of(tok_b).as_str()), "报警后 fp 翻新为当前值");
        // 二次 boot：fp 已一致 → 零新报警（同漂移只报一次，不每 boot 刷屏）
        boot_gate(&p);
        crate::log::log_flush_wait(2000);
        assert_eq!(drift_audit_count(), before + 1, "二次 boot 不再报警");
        let drift_logs = fp_log_lines().iter()
            .filter(|v| v["msg"].as_str().map(|m| m.contains("CLI 令牌指纹漂移")).unwrap_or(false))
            .count();
        assert_eq!(drift_logs, 1, "warn 恰一行");
    }

    /// 首次采用：无 fp 字段静默归档（迁移语义，零误报不报警）
    #[test]
    fn first_adoption_silent_archive() {
        let (dir, _g) = fp_dir("first");
        let p = format!("{dir}/auth.json");
        write_auth(&p, serde_json::json!({"cli_token": "st_fp_first_plain_value"}));
        let before = drift_audit_count();
        cli_token_drift_probe_at(&p, "st_fp_first_plain_value");
        crate::log::log_flush_wait(2000);
        assert_eq!(drift_audit_count(), before, "首次采用不报警");
        assert!(fp_find_log(&fp_log_lines(), "CLI 令牌指纹漂移").is_none());
        assert_eq!(load_auth_at(&p)["cli_token_fp"].as_str(),
            Some(cli_token_fp_of("st_fp_first_plain_value").as_str()), "静默归档完成");
    }

    /// 损坏 fp 按缺失：非 hex 形态 / 长度不对形态 → 静默重归档，不报警不误判漂移
    #[test]
    fn corrupted_fp_treated_as_missing() {
        let (dir, _g) = fp_dir("corrupt");
        let before = drift_audit_count();
        for bad in ["zzzz-not-hex-xxxx!", "abcd1234", ""] {
            let p = format!("{dir}/auth-{}.json", bad.len());
            write_auth(&p, serde_json::json!({"cli_token": "st_fp_corrupt_plain_value",
                "cli_token_fp": bad}));
            cli_token_drift_probe_at(&p, "st_fp_corrupt_plain_value");
            assert_eq!(load_auth_at(&p)["cli_token_fp"].as_str(),
                Some(cli_token_fp_of("st_fp_corrupt_plain_value").as_str()),
                "损坏形态 {bad:?} 静默重归档");
        }
        crate::log::log_flush_wait(2000);
        assert_eq!(drift_audit_count(), before, "损坏 fp 不报警");
    }

    /// 隔离域跳过：kc: 引用不可读 → ensure Err → boot 门控走 Err 分支——
    /// 不探测不归档（auth.json 零 fp 写入、零漂移报警）
    #[test]
    fn isolated_domain_skips_probe_and_archive() {
        let (dir, _g) = fp_dir("iso");
        let p = format!("{dir}/auth.json");
        write_auth(&p, serde_json::json!({"cli_token": "kc:shutong.ghost.fp.nonexistent"}));
        let before_raw = std::fs::read_to_string(&p).unwrap();
        let before = drift_audit_count();
        boot_gate(&p);
        crate::log::log_flush_wait(2000);
        assert!(load_auth_at(&p)["cli_token_fp"].is_null(), "隔离域不归档");
        assert_eq!(std::fs::read_to_string(&p).unwrap(), before_raw, "auth.json 零改写");
        assert_eq!(drift_audit_count(), before, "隔离域零漂移报警");
    }
}

/// （，G6 同型）回归组：remote_users_upsert 对存量 key 的三态护栏——
/// ①存量 kc: 引用但本进程钥匙串不可读 → 拒更 + 拒 regenerate 盲轮换 + 文件零改写
/// （修复前：secret_resolve.unwrap_or_default 得空串，secret_store 把空串落回
/// remote_access.json，该身份永久失效且 key_masked 掩盖）；②非 kc: 明文 → 可更；
/// ③可读 kc:（解析非空）→ 可更。夹具纪律同 g6_cli_token_isolation_tests（持
/// ST_HOME_TEST_LOCK 全程，upsert 的 audit/save 走 data_file，不钉=写生产）。
#[cfg(test)]
pub(crate) mod m6_user_key_guard_tests {
    use super::*;

    fn m6_dir(tag: &str) -> (String, std::sync::MutexGuard<'static, ()>) {
        let g = crate::rules_api::ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        std::env::set_var("ST_AUTH_MIRROR", "0");
        std::env::set_var("ST_VAULT", "0");
        std::env::set_var("ST_PBKDF2_ITERS", "1000");
        let dir = std::env::temp_dir().join(format!("st-m6-{tag}-{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap().to_string());
        crate::log::log_path_override_set(
            Some(dir.join("logs/kernel.log").to_str().unwrap().to_string()));
        (dir.to_str().unwrap().to_string(), g)
    }
    /// 种入一个存量身份（key 形态由用例给定）
    fn seed_user(p: &str, name: &str, key: &str) {
        let mut v = ensure_remote_access_at(p);
        v["users"][name] = serde_json::json!({"enabled": true, "role": "viewer",
            "spaces": ["default"], "retrieval_mode": "merged", "key": key,
            "key_created_at": "t0", "created_at": "t0"});
        save_remote_access_at(p, &v).unwrap();
    }
    fn update_body(name: &str, regenerate: bool) -> serde_json::Value {
        serde_json::json!({"name": name, "role": "editor", "spaces": ["default"],
            "retrieval_mode": "merged", "regenerate_key": regenerate})
    }

    /// 态 1：不可读 kc:（隔离域 ST_VAULT=0 下 secret_resolve 恒空）→ 拒更 + 拒轮换
    /// + remote_access.json 零改写
    #[test]
    fn upsert_refuses_on_unreadable_kc_ref() {
        let (dir, _g) = m6_dir("ref");
        let p = format!("{dir}/remote_access.json");
        seed_user(&p, "alice", "kc:shutong.user.alice.ghost.m6");
        let before = std::fs::read_to_string(&p).unwrap();
        let err = remote_users_upsert_at(&p, &update_body("alice", false), "t1").unwrap_err();
        assert!(err.contains("拒绝更新"), "语义=拒空串清空身份，实际: {err}");
        assert!(err.contains("可读钥匙串"), "错误信息含恢复路径提示，实际: {err}");
        assert_eq!(std::fs::read_to_string(&p).unwrap(), before, "remote_access.json 必须零改写");
        // regenerate 盲轮换同拒（对齐 G6 reset：读不到的生产凭据不该被轮换）
        let err2 = remote_users_upsert_at(&p, &update_body("alice", true), "t2").unwrap_err();
        assert!(err2.contains("拒绝更新"), "regenerate 盲轮换同拒（G6 reset 同型），实际: {err2}");
        assert_eq!(std::fs::read_to_string(&p).unwrap(), before, "轮换拒绝亦零改写");
    }

    /// 态 2：非 kc: 明文（可读）→ 更新照常（key 原样保留，字段照更——不误伤正常用法）
    #[test]
    fn upsert_proceeds_on_readable_plaintext() {
        let (dir, _g) = m6_dir("plain");
        let p = format!("{dir}/remote_access.json");
        seed_user(&p, "bob", "plain_user_key_0123456789abcdef");
        let r = remote_users_upsert_at(&p, &update_body("bob", false), "t1").unwrap();
        assert_eq!(r["created"], false, "存量身份非新建");
        let cfg = load_remote_access_at(&p).unwrap();
        assert_eq!(cfg["users"]["bob"]["key"].as_str().unwrap(),
            "plain_user_key_0123456789abcdef", "明文 key 更新不换");
        assert_eq!(cfg["users"]["bob"]["role"].as_str().unwrap(), "editor", "字段照更");
        assert_eq!(r["key_masked"], mask_key("plain_user_key_0123456789abcdef"));
    }

    /// 态 3：可读 kc:（解析非空）→ 可更；同一引用解析为空 → 拒——三态分界=钥匙串可读性。
    /// （谓词级验证：隔离夹具无法真开钥匙串读通道，kc_get 的可读路径不触 security CLI
    /// 不可模拟；端到端的「拒/放行」分支已由态 1/态 2 全链覆盖，此处补齐判定矩阵）
    #[test]
    fn guard_three_states_by_resolvability() {
        let (_dir, _g) = m6_dir("pred");
        assert!(user_key_update_blocked("kc:shutong.user.x", ""),
            "kc:+空解析=拒（本进程钥匙串不可读）");
        assert!(!user_key_update_blocked("kc:shutong.user.x", "real_key_resolved_value"),
            "kc:+非空解析=可更（可读钥匙串进程）");
        assert!(!user_key_update_blocked("plain_user_key_0123456789abcdef", ""),
            "非 kc: 明文不属护栏域（空明文=存量残档，走原逻辑）");
        assert!(!user_key_update_blocked("plain_user_key_0123456789abcdef",
            "plain_user_key_0123456789abcdef"), "明文原样解析=可更");
        // 端到端印证态 1/态 3 的成因：隔离域下 secret_resolve 对 kc: 引用恒空、对明文原样
        assert_eq!(secret_resolve("kc:shutong.user.ghost.m6.pred"), "", "隔离进程 kc: 解析为空");
        assert_eq!(secret_resolve("plain_user_key_0123456789abcdef"),
            "plain_user_key_0123456789abcdef", "明文原样返回");
    }
}

/// L9回归组：旧 CLI 令牌回环宽限——纯函数语义矩阵 + reset 轮换存档链路。
/// 夹具同 g6_cli_token_isolation_tests 纪律（持 ST_HOME_TEST_LOCK 全程钉定，锁守卫
/// 由测试持有）：reset 会 audit→mem_db→data_file 写数据根，不钉=写生产（G6 事故类）。
#[cfg(test)]
pub(crate) mod l9_retired_grace_tests {
    use super::*;

    fn l9_dir(tag: &str) -> (String, std::sync::MutexGuard<'static, ()>) {
        let g = crate::rules_api::ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        std::env::set_var("ST_AUTH_MIRROR", "0");
        std::env::set_var("ST_VAULT", "0"); // 单测关钥匙串（明文形态 + 防测试密钥污染真保险箱）
        std::env::set_var("ST_PBKDF2_ITERS", "1000");
        let dir = std::env::temp_dir().join(format!("st-l9-{tag}-{}", &uuid_v4()[..8]));
        let _ = std::fs::create_dir_all(&dir);
        std::env::set_var("ST_HOME", dir.to_str().unwrap().to_string());
        crate::log::log_path_override_set(
            Some(dir.join("logs/kernel.log").to_str().unwrap().to_string()));
        (dir.to_str().unwrap().to_string(), g)
    }
    /// 初始化态 auth.json + 可选覆盖字段（cli_token / cli_token_prev / prev_at）
    fn write_auth(p: &str, extra: serde_json::Value) {
        let mut a = serde_json::json!({"root_user": "root", "salt": "s", "hash": "x"});
        if let Some(o) = extra.as_object() {
            for (k, v) in o { a[k] = v.clone(); }
        }
        save_auth_at(p, &a).unwrap();
    }

    /// 语义矩阵：无 prev 拒 / 哈希匹配+窗口内过（含 7 天边界）/ 窗口外拒 /
    /// 时钟回拨拒 / 错 key 拒 / 空 key 拒 / 当前新令牌不经宽限面
    #[test]
    fn retired_grace_semantics() {
        let (dir, _g) = l9_dir("sem");
        let p = format!("{dir}/auth.json");
        let old_token = "st_l9_old_token_semantic_0123456789";
        let now: i64 = 1_700_000_000;

        // 无 prev 存档 → 拒（含只有 prev 缺 prev_at 的残缺形态）
        write_auth(&p, serde_json::json!({"cli_token": "st_l9_current"}));
        assert!(!retired_cli_token_grace_at(&p, old_token, now), "无 prev 存档拒绝");
        write_auth(&p, serde_json::json!({"cli_token_prev": sha256_hex(old_token)}));
        assert!(!retired_cli_token_grace_at(&p, old_token, now), "缺 prev_at 残缺存档拒绝");

        // 哈希匹配 + 窗口内 → 过；恰 7 天整点（age=604800）为含边界的最后可通过时刻
        write_auth(&p, serde_json::json!({"cli_token": "st_l9_current",
            "cli_token_prev": sha256_hex(old_token), "cli_token_prev_at": now - 604800}));
        assert!(retired_cli_token_grace_at(&p, old_token, now), "哈希匹配+恰 7 天边界通过");
        write_auth(&p, serde_json::json!({"cli_token": "st_l9_current",
            "cli_token_prev": sha256_hex(old_token), "cli_token_prev_at": now - 1}));
        assert!(retired_cli_token_grace_at(&p, old_token, now), "窗口内通过");

        // 窗口外（age=604801）→ 拒
        write_auth(&p, serde_json::json!({"cli_token": "st_l9_current",
            "cli_token_prev": sha256_hex(old_token), "cli_token_prev_at": now - 604801}));
        assert!(!retired_cli_token_grace_at(&p, old_token, now), "窗口外拒绝");

        // 时钟回拨（prev_at > now）→ 拒（不给隐式宽限）
        write_auth(&p, serde_json::json!({"cli_token": "st_l9_current",
            "cli_token_prev": sha256_hex(old_token), "cli_token_prev_at": now + 3600}));
        assert!(!retired_cli_token_grace_at(&p, old_token, now), "时钟回拨拒绝");

        // 错 key / 空 key / 当前新令牌（哈希不命中 prev）→ 拒
        write_auth(&p, serde_json::json!({"cli_token": "st_l9_current",
            "cli_token_prev": sha256_hex(old_token), "cli_token_prev_at": now - 100}));
        assert!(!retired_cli_token_grace_at(&p, "st_l9_wrong_key", now), "错 key 拒绝");
        assert!(!retired_cli_token_grace_at(&p, "", now), "空 key 拒绝");
        assert!(!retired_cli_token_grace_at(&p, "st_l9_current", now), "当前令牌不经宽限面（常规校验管辖）");
    }

    /// reset 存档链路：ST_VAULT=0 明文形态下连续两次 auth_cli_token_reset_at——
    /// 首次 reset（无旧值）不写 prev；第二次 reset 把第一次的令牌存档为 prev，
    /// 此后第一次的令牌经宽限判定 true、错值 false；文件只留哈希不留旧明文。
    #[test]
    fn reset_records_prev_grace() {
        let (dir, _g) = l9_dir("reset");
        let p = format!("{dir}/auth.json");
        // reset 前须已初始化（root_user+hash）——未初始化直接 Err
        assert!(auth_cli_token_reset_at(&p).is_err(), "未初始化拒绝 reset");
        write_auth(&p, serde_json::json!({}));
        // 第一次 reset：无旧值 → prev 留空，新令牌即刻可用
        let t1 = auth_cli_token_reset_at(&p).unwrap();
        assert!(load_auth_at(&p)["cli_token_prev"].is_null(), "首次 reset 无旧值不写 prev");
        assert!(auth_cli_token_valid_at(&p, &t1), "新令牌即刻可用");
        // 第二次 reset：t1 被存档为 prev（进入 7 天宽限期）
        let t2 = auth_cli_token_reset_at(&p).unwrap();
        assert_ne!(t1, t2, "两次 reset 令牌必不同");
        // 子票 b：断言基准取文件存档的轮换时刻 prev_at 推导（不引入 wall-clock）。
        // 旧法在二次 reset 之后才采样 now_unix，并行负载跨秒时 now+604800 对 prev_at
        // 年龄 604801 越过含端点窗口（F 票当日 4 轮命中 2 次；产品判定 age<=604800
        // 语义无恙）。以 prev_at 为时钟基准，边界断言（+604800 含端点过 / +604801 拒）
        // 逐字节落在语义边界上，全并行确定性。
        let prev_at = load_auth_at(&p)["cli_token_prev_at"].as_i64()
            .expect("二次 reset 必存档 cli_token_prev_at");
        assert!(retired_cli_token_grace_at(&p, &t1, prev_at), "第一次令牌进入 7 天宽限期");
        assert!(!retired_cli_token_grace_at(&p, &t2, prev_at), "当前令牌不经宽限面");
        assert!(!retired_cli_token_grace_at(&p, "st_l9_wrong_after_reset", prev_at), "错值拒绝");
        assert!(retired_cli_token_grace_at(&p, &t1, prev_at + 604800), "窗口末端仍可通过");
        assert!(!retired_cli_token_grace_at(&p, &t1, prev_at + 604801), "窗口外不再通过");
        // 红线：prev 只存哈希；旧令牌明文不留存于文件（新令牌 t2 明文形态落盘属既有降级行为）
        let a = load_auth_at(&p);
        assert_eq!(a["cli_token_prev"].as_str().unwrap_or_default(), sha256_hex(&t1), "prev=旧值 sha256");
        assert!(!std::fs::read_to_string(&p).unwrap().contains(&t1), "旧令牌明文不留存");
    }
}

#[cfg(test)]
pub(crate) mod pbkdf2_upgrade_tests {
    use super::*;
    #[test]
    fn legacy_60k_hash_verifies_and_upgrades() {
        // 升级成功分支 audit→mem_db→data_file 写数据根——持锁钉临时目录（e1b 纪律）
        let _g = crate::rules_api::ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        std::env::set_var("ST_AUTH_MIRROR", "0");
        std::env::set_var("ST_VAULT", "0"); // 单测关钥匙串（防测试密钥污染真保险箱）
        std::env::set_var("ST_PBKDF2_ITERS", "1000");
        let dir = std::env::temp_dir().join(format!("st-pbk-{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        crate::log::log_path_override_set(
            Some(dir.join("logs/kernel.log").to_str().unwrap().to_string()));
        let p = dir.join("auth.json").to_str().unwrap().to_string();
        // 旧档 60k 落库（模拟 前的存量）
        save_auth_at(&p, &serde_json::json!({"root_user": "root", "salt": "oldsalt",
            "hash": pbkdf2_sha256("legacy-pass", "oldsalt", 60_000)})).unwrap();
        assert!(auth_verify_password_at(&p, "legacy-pass"), "旧档哈希可验证");
        let a = load_auth_at(&p);
        assert_ne!(a["hash"].as_str().unwrap_or(""), pbkdf2_sha256("legacy-pass", "oldsalt", 60_000),
            "验证成功后哈希已被地重掷升级");
        assert!(auth_verify_password_at(&p, "legacy-pass"), "升级后仍可验证");
        assert!(!auth_verify_password_at(&p, "wrong"));
    }
}

#[cfg(test)]
pub(crate) mod r0_6_65_identity_gate_tests {
    use super::*;

    /// 顶层 enabled=false（随处访问总开关关闭）→ 身份 key 整体失效
    #[test]
    fn principal_nil_when_remote_access_disabled() {
        let cfg = serde_json::json!({
            "enabled": false, "key": "mk",
            "users": { "alice": { "key": "ak", "role": "viewer", "spaces": ["default"] } }
        });
        assert!(remote_principal_by_key(&cfg, "ak").is_none());
        // 主 key 同样被总开关切断
        assert!(remote_principal_by_key(&cfg, "mk").is_none());
        // enabled=true 或缺省（向后兼容）时正常解析
        let on = serde_json::json!({
            "key": "mk", "users": { "alice": { "key": "ak", "role": "viewer", "spaces": ["default"] } }
        });
        assert!(remote_principal_by_key(&on, "ak").is_some());
        assert!(remote_principal_by_key(&on, "mk").is_some());
        // per-user enabled=false 仍即时失效
        let off_user = serde_json::json!({
            "enabled": true, "key": "mk",
            "users": { "alice": { "key": "ak", "role": "viewer", "spaces": ["default"], "enabled": false } }
        });
        assert!(remote_principal_by_key(&off_user, "ak").is_none());
    }
}

#[cfg(test)]
pub(crate) mod kg_merge_v8_tests {
    use super::*;
    use crate::queue::kg_merge_entities_into_kernel;

    fn has_col(c: &Connection, table: &str, col: &str) -> bool {
        let n: i64 = c.query_row(
            &format!("SELECT COUNT(*) FROM pragma_table_info('{table}') WHERE name='{col}'"),
            [], |r| r.get(0)).unwrap();
        n > 0
    }

    /// 真相源库（对齐 entities.db 真实 schema：富列齐、无 vector/协作列；手写 DDL 先例同 r13_1_tests）
    fn make_source_db(path: &str) {
        let c = Connection::open(path).unwrap();
        c.execute_batch(
            "CREATE TABLE kg_entities(
                name TEXT PRIMARY KEY, type TEXT DEFAULT '', desc TEXT DEFAULT '',
                aliases TEXT DEFAULT '[]', sources TEXT DEFAULT '[]',
                first_seen TEXT, updated_at TEXT, pagerank REAL DEFAULT 0);
             CREATE TABLE kg_relations(
                a TEXT, b TEXT, type TEXT DEFAULT '', desc TEXT DEFAULT '',
                source TEXT, weight REAL DEFAULT 1, confidence REAL DEFAULT 1,
                src_file TEXT DEFAULT '', invalid_at TEXT NOT NULL DEFAULT '',
                PRIMARY KEY(a, b, type, source));
             CREATE TABLE kg_ledger(
                file TEXT PRIMARY KEY, sig TEXT, status TEXT DEFAULT 'done',
                n_ent INTEGER DEFAULT 0, n_rel INTEGER DEFAULT 0, updated_at TEXT);
             CREATE TABLE kg_failed(file TEXT PRIMARY KEY, error TEXT, n_retries INTEGER DEFAULT 0, last_at TEXT);
             CREATE TABLE kg_meta(key TEXT PRIMARY KEY, value TEXT);
             CREATE TABLE entities(name TEXT PRIMARY KEY, count INTEGER);
             CREATE TABLE cooccur(a TEXT, b TEXT, n INTEGER, PRIMARY KEY(a,b));").unwrap();
        c.execute("INSERT INTO kg_entities(name,type,desc,aliases,sources,first_seen,updated_at,pagerank)
            VALUES('书童','tool','知识库',?,?,'2026-01-01','2026-09-01',0.5)",
            rusqlite::params![r#"["别名甲"]"#, r#"["f1.md"]"#]).unwrap();
        c.execute("INSERT INTO kg_entities(name,type,desc) VALUES('仅源侧','tool','源侧新增')", []).unwrap();
        c.execute("INSERT INTO kg_relations(a,b,type,desc,source,weight,confidence,src_file)
            VALUES('书童','用户','serves','源描述','f1.md',1.0,0.9,'f1.md')", []).unwrap();
        c.execute("INSERT INTO kg_relations(a,b,type,desc,source,weight,confidence,src_file)
            VALUES('书童','文档','uses','源侧新边','f2.md',1.0,0.8,'f2.md')", []).unwrap();
        c.execute_batch(
            "INSERT INTO kg_ledger VALUES('a.md','sig1','done',3,5,'2026-09-01');
             INSERT INTO kg_ledger VALUES('b.md','sig2','failed',0,0,'2026-09-02');
             INSERT INTO kg_meta VALUES('graph_version','src-gv-1');
             INSERT INTO kg_failed VALUES('c.md','boom',3,'2026-09-03');
             INSERT INTO entities VALUES('共有实体',10);
             INSERT INTO entities VALUES('仅源侧实体',10);
             INSERT INTO cooccur VALUES('a','b',5);").unwrap();
    }

    /// 镜像库（对齐迁移前 kernel.db 真实 schema：向量/协作/空间列，无富列）
    fn make_mirror_db(path: &str) {
        let c = Connection::open(path).unwrap();
        c.execute_batch(
            "CREATE TABLE kg_entities(name TEXT PRIMARY KEY, type TEXT, desc TEXT, vector BLOB,
                archived INTEGER NOT NULL DEFAULT 0, merged_into TEXT NOT NULL DEFAULT '',
                space_id TEXT NOT NULL DEFAULT 'default');
             CREATE TABLE kg_relations(a TEXT, b TEXT, type TEXT, source TEXT, weight REAL,
                created_by TEXT NOT NULL DEFAULT '', updated_by TEXT NOT NULL DEFAULT '',
                invalid_at TEXT NOT NULL DEFAULT '', desc TEXT NOT NULL DEFAULT '',
                PRIMARY KEY(a,b,type,source));
             CREATE TABLE entities(name TEXT PRIMARY KEY, count INTEGER);
             CREATE TABLE cooccur(a TEXT, b TEXT, n INTEGER, PRIMARY KEY(a,b));").unwrap();
        c.execute("INSERT INTO kg_entities(name,type,desc,vector,archived,merged_into,space_id)
            VALUES('书童','tool','知识库',?,0,'','sp9')", rusqlite::params![vec![1u8, 2, 3]]).unwrap();
        c.execute("INSERT INTO kg_entities(name,type,desc) VALUES('仅主侧','tool','主侧新增')", []).unwrap();
        c.execute("INSERT INTO kg_relations(a,b,type,source,weight,created_by,updated_by,invalid_at,desc)
            VALUES('书童','用户','serves','f1.md',1.0,'alice','bob','','主库描述')", []).unwrap();
        c.execute_batch(
            "INSERT INTO entities VALUES('共有实体',99);
             INSERT INTO entities VALUES('仅主侧实体',7);
             INSERT INTO cooccur VALUES('a','b',7);").unwrap();
    }

    #[test]
    fn kg_merge_backfills_union_schema_and_is_idempotent() {
        let dir = std::env::temp_dir().join(format!("st_kgmerge_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        let kdb = dir.join("kernel.db").to_string_lossy().to_string();
        let ents = dir.join("entities.db").to_string_lossy().to_string();
        make_mirror_db(&kdb);
        make_source_db(&ents);

        // 首迁：并集 schema + 富列回填 + 镜像列保留 + 账本/元数据搬运 + 源改名
        let ret = kg_merge_entities_into_kernel(&Connection::open(&kdb).unwrap(), &ents).unwrap();
        assert!(ret, "源存在须返回 Ok(true)");
        let c = Connection::open(&kdb).unwrap();
        // LR-R 收口：版本号写入已移出本函数（原事务尾无条件置 8 曾致 12↔8 摆动，见
        // kg_merge_rename_fail_holds_high_user_version）——版本号属 conn.rs 迁移链
        // sver 门；直调本函数不经迁移链，user_version 保持初始 0
        assert_eq!(c.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0)).unwrap(), 0);
        assert!(dir.join("kernel.db.pre-kg-merge-v8.snap").exists(), "迁移前快照只做一次");
        for col in ["aliases", "sources", "first_seen", "updated_at", "pagerank",
                    "vector", "archived", "merged_into", "space_id"] {
            assert!(has_col(&c, "kg_entities", col), "kg_entities 缺并集列 {col}");
        }
        for col in ["confidence", "src_file", "desc", "invalid_at", "created_by", "updated_by"] {
            assert!(has_col(&c, "kg_relations", col), "kg_relations 缺并集列 {col}");
        }
        // 富列按 name 回填进镜像行
        let (al, srcs, fs_, ua, pr): (String, String, String, String, f64) = c.query_row(
            "SELECT aliases,sources,first_seen,updated_at,pagerank FROM kg_entities WHERE name='书童'",
            [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))).unwrap();
        assert_eq!((al.as_str(), srcs.as_str(), fs_.as_str(), ua.as_str(), pr),
            (r#"["别名甲"]"#, r#"["f1.md"]"#, "2026-01-01", "2026-09-01", 0.5));
        // 镜像专属列保留主库值（向量不丢、空间不串）
        let (vec_, sp): (Vec<u8>, String) = c.query_row(
            "SELECT vector,space_id FROM kg_entities WHERE name='书童'",
            [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(vec_, vec![1u8, 2, 3], "镜像向量必须保留");
        assert_eq!(sp, "sp9");
        // 关系回填 confidence/src_file；协作列/desc/invalid_at 保留主库值
        let (cf, sf, cb, ub, d): (f64, String, String, String, String) = c.query_row(
            "SELECT confidence,src_file,created_by,updated_by,desc FROM kg_relations
             WHERE a='书童' AND b='用户' AND type='serves' AND source='f1.md'",
            [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))).unwrap();
        assert_eq!((cf, sf.as_str(), cb.as_str(), ub.as_str(), d.as_str()),
            (0.9, "f1.md", "alice", "bob", "主库描述"));
        // 源侧独有行补插（实体向量留 NULL 由 refresh 回填；新边带源侧 confidence）
        let (pd, nv): (f64, bool) = c.query_row(
            "SELECT pagerank, vector IS NULL FROM kg_entities WHERE name='仅源侧'",
            [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((pd, nv), (0.0, true));
        let cf2: f64 = c.query_row(
            "SELECT confidence FROM kg_relations WHERE b='文档'", [], |r| r.get(0)).unwrap();
        assert_eq!(cf2, 0.8);
        // ledger/meta/failed 搬运
        let (nl, gv, nf): (i64, String, i64) = c.query_row(
            "SELECT (SELECT COUNT(*) FROM kg_ledger),
                    (SELECT value FROM kg_meta WHERE key='graph_version'),
                    (SELECT COUNT(*) FROM kg_failed)", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
        assert_eq!((nl, gv.as_str(), nf), (2, "src-gv-1", 1));
        // 派生表只补缺、主库行绝不覆盖
        let (c1, c2, c3): (i64, i64, i64) = c.query_row(
            "SELECT (SELECT count FROM entities WHERE name='共有实体'),
                    (SELECT count FROM entities WHERE name='仅主侧实体'),
                    (SELECT n FROM cooccur WHERE a='a' AND b='b')",
            [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
        assert_eq!((c1, c2, c3), (99, 7, 7), "主库行/共现值不被源侧覆盖");
        let has_src_only: i64 = c.query_row(
            "SELECT COUNT(*) FROM entities WHERE name='仅源侧实体'", [], |r| r.get(0)).unwrap();
        assert_eq!(has_src_only, 1, "源侧独有的名字须补入");
        // 源库已改名归档
        let stamp = chrono::Local::now().format("%Y%m%d").to_string();
        assert!(!Path::new(&ents).exists(), "源库须改名");
        assert!(Path::new(&format!("{ents}.merged-v8-{stamp}")).exists(), "归档名 merged-v8-YYYYMMDD");
        drop(c);

        // 二次调用：源已改名 → Ok(false)，数据不动
        let ret2 = kg_merge_entities_into_kernel(&Connection::open(&kdb).unwrap(), &ents).unwrap();
        assert!(!ret2, "源不存在=fresh/已迁，无活可干");

        // 历史半迁态（sver>=8 但源仍在，如 rename 失败/文件还原）：重跑全守卫幂等收敛，数据不变
        std::fs::copy(format!("{ents}.merged-v8-{stamp}"), &ents).unwrap();
        let ret3 = kg_merge_entities_into_kernel(&Connection::open(&kdb).unwrap(), &ents).unwrap();
        assert!(ret3);
        let c3 = Connection::open(&kdb).unwrap();
        let (al3, vec3): (String, Vec<u8>) = c3.query_row(
            "SELECT aliases,vector FROM kg_entities WHERE name='书童'", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        let (cnt3, gv3): (i64, String) = c3.query_row(
            "SELECT (SELECT COUNT(*) FROM kg_entities),
                    (SELECT value FROM kg_meta WHERE key='graph_version')",
            [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(al3, r#"["别名甲"]"#, "重跑回填幂等");
        assert_eq!(vec3, vec![1u8, 2, 3], "重跑不动镜像向量");
        assert_eq!(gv3, "src-gv-1");
        assert_eq!(cnt3, 3, "行数不变（书童/仅主侧/仅源侧）");
        let c99: i64 = c3.query_row("SELECT count FROM entities WHERE name='共有实体'", [], |r| r.get(0)).unwrap();
        assert_eq!(c99, 99, "重跑不覆盖主库派生行");
    }

    /// LR 批 R 修正（F 前置）：归档改名持续失败的重试态下（本函数
    /// 自预期：数据已并入、仅 rename 失败、下次启动重跑），merge 不得把高版本库的
    /// user_version 打回 8——否则版本 12↔8 隔次启动摆动、conn.rs v12 populate
    /// 回放复活（回滚语义被静默破坏）。改名必败夹具：预占归档名为目录
    /// （rename 文件→已存在目录，EISDIR 必败，跨平台 Unix 语义）。
    /// 版本号写入已收口 conn.rs 迁移链 sver 门（本函数不写，静态检查见
    /// memhealth.rs lr_r8_version_write_anchor_tests）。
    #[test]
    fn kg_merge_rename_fail_holds_high_user_version() {
        let dir = std::env::temp_dir().join(format!("st_kgmerge_rf_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        let kdb = dir.join("kernel.db").to_string_lossy().to_string();
        let ents = dir.join("entities.db").to_string_lossy().to_string();
        make_mirror_db(&kdb);
        make_source_db(&ents);
        // 模拟已过 v12 迁移的高版本库（conn.rs 对该库因源仍在而每次启动重跑 merge）
        Connection::open(&kdb).unwrap().execute_batch("PRAGMA user_version = 12;").unwrap();
        // 预占归档名（今日+明日双戳防跨午夜）为目录 → 函数尾部 rename 必败（仅告警）
        let today = chrono::Local::now();
        for d in [today, today + chrono::Duration::days(1)] {
            std::fs::create_dir_all(dir.join(format!("entities.db.merged-v8-{}", d.format("%Y%m%d")))).unwrap();
        }
        let ret = kg_merge_entities_into_kernel(&Connection::open(&kdb).unwrap(), &ents).unwrap();
        assert!(ret, "数据并入成功、改名失败仅告警 → 仍 Ok(true)（重试态行为不变）");
        let c = Connection::open(&kdb).unwrap();
        assert_eq!(c.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0)).unwrap(), 12,
            "高版本库重放合并不得回写 user_version（红=现状被事务尾打回 8 → 12↔8 摆动）");
        assert!(Path::new(&ents).exists(), "改名失败源库仍在（下次启动重试态守卫，行为不变）");
        // 重试态下数据并入不受版本号收口影响（源侧独有行照常补插，幂等重放语义不变）
        let src_only: i64 = c.query_row(
            "SELECT COUNT(*) FROM kg_entities WHERE name='仅源侧'", [], |r| r.get(0)).unwrap();
        assert_eq!(src_only, 1, "数据并入行为不变");
        drop(c);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
pub(crate) mod e_i6_usage_gate_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;
    use crate::llm::record_rust_llm_usage;

    /// ST_HOME 钉临时目录（log_audit_tests 同款手法）：usage.db 不落真实 data/。
    /// ST_HOME 是进程级变量，并行测试存在 set_var 竞态——marker 校验不过换目录重试（≤3 次）。
    fn attempt(mut f: impl FnMut() -> Option<()>) {
        for _ in 0..3 {
            if f().is_some() { return; }
        }
        panic!("隔离 ST_HOME 三次尝试均未通过（并行 set_var 竞态）");
    }

    /// E-：零 usage 调用（不回传 usage 字段的 OpenAI 兼容代理）不得逃账——
    /// llm_day_calls 次数闸按 llm_usage 行数计数，零 token 行也是一次真实调用，必须落行。
    #[test]
    fn zero_usage_call_still_records_row_for_call_gate() {
        let _st_home_guard = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        attempt(|| {
            let dir = std::env::temp_dir().join(format!("st_usage_{}", &uuid_v4()[..8]));
            std::fs::create_dir_all(&dir).unwrap();
            std::env::set_var("ST_HOME", dir.to_str().unwrap());
            // 预建 usage schema（生产由启动 init 建立；测试只需本表）
            let udb = Connection::open(kernel_db()).unwrap();
            udb.execute_batch("CREATE TABLE IF NOT EXISTS llm_usage(
                ts TEXT,tokens_in INTEGER,tokens_out INTEGER,source TEXT,purpose TEXT,
                run_id TEXT DEFAULT '',channel TEXT DEFAULT 'interactive');").unwrap();
            // 无 usage 字段的代理响应：修复前在此直接 return 逃账
            record_rust_llm_usage(
                &serde_json::json!({"choices": [{"message": {"content": "hi"}}]}),
                "rust:proxy-model", "kernel_sync");
            let n: i64 = udb.query_row("SELECT COUNT(*) FROM llm_usage", [], |r| r.get(0)).unwrap_or(-1);
            let gated = llm_day_calls(); // 次数闸读同一张表（经 ST_HOME 定位）
            if n != 1 || gated != 1 { return None; } // 竞态污染 → 换目录重试
            let (ti, to): (i64, i64) = udb.query_row(
                "SELECT tokens_in,tokens_out FROM llm_usage", [],
                |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
            assert_eq!((ti, to), (0, 0), "零 usage 必须记 tokens=0 行（次数闸口径=行数）");
            assert_eq!(gated, 1, "零 token 行必须计入 llm_day_calls 次数闸");
            Some(())
        });
    }
}

/// ═══ B4 remember 降级链 + B6 空索引降级回归 ═══
#[cfg(test)]
pub(crate) mod b84_dataplane_tests {
    use super::*;
    use crate::agent::remember_event_persist;
    use crate::retrieval::flat_for_search;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    /// env 类测试纪律：ST_HOME_TEST_LOCK 全程持锁 + ST_HOME 钉临时目录（不落真实 data/）
    fn pin_home(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("st_b84_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        dir
    }

    /// 手搭 remember_event_persist 所需双库 schema（显式列名子集即可，生产由 init/迁移建全）
    fn init_b4_schemas(with_outbox: bool, with_truth: bool) {
        let k = Connection::open(data_file("kernel.db")).unwrap();
        k.execute_batch("CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT,
            type TEXT, importance REAL, labels TEXT, source_ref TEXT, status TEXT, vector BLOB,
            origin TEXT, space_id TEXT, rev INTEGER);").unwrap();
        if with_outbox {
            k.execute_batch("CREATE TABLE outbox(event_id TEXT PRIMARY KEY, space_id TEXT,
                object_type TEXT, object_id TEXT, op TEXT, base_revision INTEGER,
                revision INTEGER, payload TEXT, created_at TEXT);").unwrap();
        }
        if with_truth {
            let m = Connection::open(data_file("memory.db")).unwrap();
            m.execute_batch("CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT,
                type TEXT, importance REAL, labels TEXT, source_ref TEXT, created_at TEXT,
                status TEXT, owner TEXT, last_confirmed TEXT, claim_status TEXT, importance_cap REAL,
                relation TEXT, is_latest INTEGER, valid_from TEXT, valid_to TEXT,
                cognitive_type TEXT, follow_up_at TEXT, supersedes TEXT, event_date TEXT,
                space_id TEXT DEFAULT 'default');").unwrap();
        }
    }

    #[test]
    fn b4_persist_happy_path_writes_both_dbs_and_outbox() {
        let _g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        pin_home("b4happy");
        init_b4_schemas(true, true);
        let vec = vec![0.1f32, 0.2, 0.3];
        let r = remember_event_persist(&vec, "正文A", "标题A", "fact", 0.5, 1.0, "src#1", "2026-01-02", "default", "");
        assert_eq!(r["ok"], serde_json::json!(true), "{r}");
        let id = r["id"].as_str().unwrap().to_string();
        let k = Connection::open(data_file("kernel.db")).unwrap();
        let (origin, space, rev, status): (String, String, i64, String) = k.query_row(
            "SELECT origin,space_id,rev,status FROM memories WHERE id=?", [&id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))).unwrap();
        assert_eq!((origin.as_str(), space.as_str(), rev, status.as_str()),
            ("desktop", "default", 1, "active"), "镜像列口径不变");
        let n_out: i64 = k.query_row("SELECT COUNT(*) FROM outbox WHERE object_id=?", [&id],
            |row| row.get(0)).unwrap();
        assert_eq!(n_out, 1, "镜像与 outbox 同事务落位（D2-I4）");
        let m = Connection::open(data_file("memory.db")).unwrap();
        let ed: String = m.query_row("SELECT event_date FROM memories WHERE id=?", [&id],
            |row| row.get(0)).unwrap();
        assert_eq!(ed, "2026-01-02", "event_date 规范化后入真相源");
    }

    #[test]
    fn b4_outbox_failure_degrades_no_panic_and_rolls_back_mirror() {
        let _g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        pin_home("b4outbox");
        init_b4_schemas(false, false);   // 无 outbox 表 = 原 expect("写 outbox") 触发条件
        let vec = vec![0.5f32, 0.5];
        let r = remember_event_persist(&vec, "正文B", "标题B", "fact", 0.5, 1.0, "", "", "default", "");
        assert_eq!(r["ok"], serde_json::json!(false), "降级返回而非 panic: {r}");
        assert!(r["error"].as_str().unwrap_or("").contains("outbox"), "错误指明 outbox: {r}");
        let k = Connection::open(data_file("kernel.db")).unwrap();
        let n: i64 = k.query_row("SELECT COUNT(*) FROM memories", [], |row| row.get(0)).unwrap();
        assert_eq!(n, 0, "tx Drop=回滚，镜像不落半截（同生共死不变）");
    }

    #[test]
    fn b4_truth_source_failure_degrades_with_warning_not_panic() {
        let _g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        pin_home("b4truth");
        init_b4_schemas(true, false);    // 无 truth schema = 原 expect("写 memory.db") 触发条件
        let vec = vec![0.3f32, 0.4];
        let r = remember_event_persist(&vec, "正文C", "标题C", "fact", 0.5, 1.0, "", "", "default", "");
        assert_eq!(r["ok"], serde_json::json!(true), "镜像已提交不回滚，仍 ok: {r}");
        assert!(r["warning"].as_str().unwrap_or("").contains("真相源"), "降级须带 warning: {r}");
        let k = Connection::open(data_file("kernel.db")).unwrap();
        let n: i64 = k.query_row("SELECT COUNT(*) FROM memories WHERE status='active'",
            [], |row| row.get(0)).unwrap();
        assert_eq!(n, 1, "kernel 侧镜像可检索（refresh_kernel 可补真相源）");
    }

    #[test]
    fn b4_dup_detection_still_rejects_after_restructure() {
        let _g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        pin_home("b4dup");
        init_b4_schemas(true, false);
        let vec = vec![0.7f32, 0.7, 0.7];
        let r1 = remember_event_persist(&vec, "正文D", "标题D", "fact", 0.5, 1.0, "", "", "default", "");
        assert_eq!(r1["ok"], serde_json::json!(true), "{r1}");
        let r2 = remember_event_persist(&vec, "正文E", "标题E", "fact", 0.5, 1.0, "", "", "default", "");
        assert_eq!(r2["ok"], serde_json::json!(false), "同向量 ≥0.92 拒重: {r2}");
        assert_eq!(r2["reason"], serde_json::json!("duplicate"), "{r2}");
    }

    #[test]
    fn b6_flat_for_search_open_failure_degrades_to_empty_space_index() {
        let _g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = pin_home("b6flat");
        // ST_KERNEL_DB 指向不可创建路径 → Connection:open 失败 → 空索引降级
        //
        std::env::set_var("ST_KERNEL_DB", dir.join("nodir").join("kernel.db").to_str().unwrap());
        // E2：签名 Result 化后，开库失败上抛 Err（调用方 do_hybrid_timed 降级空结果）
        let r = flat_for_search(Some("space-x"));
        std::env::remove_var("ST_KERNEL_DB");
        assert!(r.is_err(), "打开失败必须 Err 上抛而非 panic/回退常驻");
    }
}

// ═══ （迭代）：主 key 通配语义统一——spaces 含 "*" 的 principal = root 全权形态 ═══
// 背景：主 key（remote master key）在 middleware 解析为
// CredKind:Master 全放行，但 handler 层 identity_principal_of 经 remote_principal_by_key
// 首查顶层 key 返回 Some(owner, spaces=["*"])——主 key 命中本批全部 handler 级身份守卫：
// /api/briefing 得 space="*" 空渲染、wiki/topics/artifacts/skill_list/ontology 等 403
//「请用本机/root 形态」（文案对主 key 自相矛盾）；/mcp 面主 key 走 Master 不经
// identity_scope 全量可用——同一凭据两面行为不一致。fail-closed 无泄漏向量，但语义混乱。
// 修复选型：identity_principal_of 对通配 principal 返回 None（与
// root/本机同轨，不进身份收口路径）——25 个调用点零适配；/mcp dispatch 对通配
// force=None（api_kg.rs "*"=root 轨）既有先例同构。per-user spaces=["*"] 的提权语义
//（授予 "*" 等价全空间授权）在选型下仍成立：/remote-api 走 remote_allow_space 通配
//（sync.rs:164 既有）、/mcp 走 force=None（既有）、/api handler 层同轨 root（此处统一）。
// 夹具照 r_mac_fix_tests / r_wiki_topics_guard_tests 模式（ST_HOME_TEST_LOCK 串行 +
// 临时 ST_HOME + Drop 清理；不设 ST_KERNEL_DB，双库走钉定解析）。
#[cfg(test)]
mod g2_wildcard_root_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    const MASTER_KEY: &str = "k_g2_master_0000000000000000000000";
    const ED_KEY: &str = "k_g2_ed_0000000000000000000000000";
    const WC_KEY: &str = "k_g2_wc_0000000000000000000000000";

    /// 夹具守卫：锁 + 临时目录，Drop 时清目录（公共前言粘性口径：全程持
    /// ST_HOME_TEST_LOCK，ST_HOME 环境变量不裸清——下个夹具钉定覆盖）
    struct G2Env {
        _g: std::sync::MutexGuard<'static, ()>,
        _dir: std::path::PathBuf,
    }
    impl Drop for G2Env {
        fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self._dir); }
    }

    /// 钉 ST_HOME + 双库最小超集（memory.db：memories/skills/artifacts；kernel.db：
    /// chunks/wiki_topics 族）+ 全局简报文件（BETA 秘密标记）+ 三身份：
    /// 主 key（顶层 key）、ed1（单空间 alpha，真实身份行为锚）、wc1（per-user 通配 "*"）
    fn fx(tag: &str) -> G2Env {
        let lock = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_g2_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        Connection::open(dir.join("memory.db")).unwrap().execute_batch(concat!(
            "CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,",
            "  importance REAL DEFAULT 0.5, created_at TEXT DEFAULT '', space_id TEXT DEFAULT 'default');",
            "CREATE TABLE skills(id TEXT PRIMARY KEY, name TEXT, body TEXT,",
            "  enabled INTEGER DEFAULT 1, created_at TEXT DEFAULT '');",
            "INSERT INTO skills(id,name,body,enabled,created_at)",
            "  VALUES('sk1','beta 技能','BETA-SKILL-BODY',1,'2026-10-23');",
            "CREATE TABLE artifacts(id TEXT, version INTEGER, title TEXT, kind TEXT, updated_at TEXT,",
            "  PRIMARY KEY(id, version));",
            "INSERT INTO artifacts(id,version,title,kind,updated_at)",
            "  VALUES('art_b',1,'beta 产物','note','2026-10-23');")).unwrap();
        Connection::open(dir.join("kernel.db")).unwrap().execute_batch(concat!(
            "CREATE TABLE chunks(id INTEGER PRIMARY KEY, file TEXT, type TEXT, date TEXT,",
            "  space_id TEXT NOT NULL DEFAULT 'default');",
            "CREATE TABLE wiki_topics(",
            "  id TEXT PRIMARY KEY, label TEXT NOT NULL, size INTEGER NOT NULL,",
            "  rebuilt_at TEXT NOT NULL, summary TEXT NOT NULL DEFAULT '');",
            "CREATE TABLE wiki_topic_members(",
            "  topic_id TEXT NOT NULL, entity_name TEXT NOT NULL,",
            "  PRIMARY KEY(topic_id, entity_name));",
            "INSERT INTO wiki_topics(id,label,size,rebuilt_at,summary)",
            "  VALUES('topic_b1','BETA-TOPIC-ENTITY',5,'2026-10-23','');",
            "INSERT INTO wiki_topic_members(topic_id,entity_name)",
            "  VALUES('topic_b1','BETA-TOPIC-ENTITY');")).unwrap();
        std::fs::write(dir.join("briefing-2026-10-23.md"),
            "# 每日简报\n\n## 高重要性记忆\n- BETA-SECRET-HI-TITLE（beta 空间）\n").unwrap();
        std::fs::write(dir.join("remote_access.json"), format!(
            r#"{{"enabled":true,"key":"{MASTER_KEY}","users":{{"ed1":{{"key":"{ED_KEY}","role":"editor","spaces":["alpha"],"enabled":true}},"wc1":{{"key":"{WC_KEY}","role":"viewer","spaces":["*"],"enabled":true}}}}}}"#
        )).unwrap();
        G2Env { _g: lock, _dir: dir }
    }

    fn key_headers(key: &'static str) -> axum::http::HeaderMap {
        let mut h = axum::http::HeaderMap::new();
        h.insert("x-shutong-key", axum::http::HeaderValue::from_static(key));
        h
    }

    async fn body_of(r: axum::response::Response) -> (axum::http::StatusCode, serde_json::Value) {
        let st = r.status();
        let v = serde_json::from_slice(
            &axum::body::to_bytes(r.into_body(), usize::MAX).await.unwrap()).unwrap();
        (st, v)
    }

    // ── 单元：identity_principal_of 通配矩阵（红=主 key/wc1 现状 Some(["*"])）──

    /// 通配 principal（主 key 与 per-user "*"）→ None（root 全权轨）；单空间真实身份
    /// → Some 不变；remote_principal_by_key 底层解析不变（/mcp dispatch 与 /remote-api
    /// 依赖该层，语义锚）；per-user "*" 的全空间授权（remote_allow_space 通配）仍成立
    #[test]
    fn g2_identity_principal_of_wildcard_matrix() {
        let _e = fx("matrix");
        // 主 key：handler 层身份解析 → None（红=现状 Some，spaces=["*"] 进守卫）
        assert!(identity_principal_of(&key_headers(MASTER_KEY),
            &axum::http::Uri::default()).is_none(), "主 key = root 全权形态，不进身份收口");
        // per-user 通配 "*"：同轨 None（数据面全空间授权；红=现状 Some）
        assert!(identity_principal_of(&key_headers(WC_KEY),
            &axum::http::Uri::default()).is_none(), "per-user \"*\" 通配 = root 全权形态");
        // 单空间真实身份：行为不变锚（守卫照常收口）
        let ed = identity_principal_of(&key_headers(ED_KEY), &axum::http::Uri::default())
            .expect("单空间身份仍解析为 principal");
        assert_eq!(ed.spaces, vec!["alpha".to_string()], "授权集原样透传");
        assert_eq!(ed.user, "ed1");
        // 无 key：None（既有锚）
        assert!(identity_principal_of(&axum::http::HeaderMap::new(),
            &axum::http::Uri::default()).is_none());
        // 底层 remote_principal_by_key 不变锚：主 key/wc1 仍解析（/mcp dispatch
        // force=None 判定与 /remote-api remote_gate 消费该层）
        let cfg = load_remote_access().expect("夹具配置可读");
        let mk = remote_principal_by_key(&cfg, MASTER_KEY).expect("主 key 底层解析不变");
        assert_eq!(mk.spaces, vec!["*".to_string()]);
        let wc = remote_principal_by_key(&cfg, WC_KEY).expect("wc1 底层解析不变");
        assert!(remote_allow_space(&wc, "beta"), "per-user \"*\" 全空间授权语义保留（sync.rs 通配轨）");
        assert!(remote_allow_space(&wc, "any_space"), "通配对任意空间放行");
    }

    /// api_space_gate 防御特判：通配授权集到达即拒（fail-closed）——红=现状
    /// requested="" 时 Ok("*") 注入（「"*" 注入查无数据空渲染/幻影空间写」形态）
    #[test]
    fn g2_api_space_gate_wildcard_fail_closed() {
        let wc = vec!["*".to_string()];
        assert!(api_space_gate("", &wc).is_err(), "通配授权不得注入 space=\"*\"（红=现状 Ok(\"*\")）");
        assert!(api_space_gate("beta", &wc).is_err(), "通配授权集不应进入空间闸（上游按 root 归一）");
    }

    /// write_scope_spaces 双通道通配归一：body.scope_spaces 含 "*"（root/机器令牌自限
    /// 自带或未来注入）→ None（root 轨）——红=现状 Some(["*"])（会被 gate 注入 space="*"
    /// 写进幻影空间、或 write_scope_check 全拒）；真实空间集/无 scope 行为不变锚
    #[test]
    fn g2_write_scope_spaces_wildcard_normalized() {
        let _e = fx("wscope");
        let h = axum::http::HeaderMap::new();
        let u = axum::http::Uri::default();
        // 红=现状 Some(["*"])
        assert!(crate::api_native::write_scope_spaces(&h, &u, &serde_json::json!({"scope_spaces": ["*"]})).is_none(),
            "第二通道通配归一 None（root 轨）");
        // 真实空间集不变锚
        assert_eq!(crate::api_native::write_scope_spaces(&h, &u,
            &serde_json::json!({"scope_spaces": ["alpha"]})),
            Some(vec!["alpha".to_string()]), "真实空间集照常自限");
        // 无 scope 不变锚（root 全权）
        assert!(crate::api_native::write_scope_spaces(&h, &u, &serde_json::json!({})).is_none());
        // 身份直连通道不变锚：单空间 ed1 → Some(["alpha"])
        assert_eq!(crate::api_native::write_scope_spaces(&key_headers(ED_KEY), &u, &serde_json::json!({})),
            Some(vec!["alpha".to_string()]), "真实身份第一通道照常收口");
    }

    // ── 面1：/api/briefing——主 key 走 root 路径（全局文件全文 + 无 notes 键）──
    /// 回归测试（红=现状身份分支 api_space_gate("", ["*"]) 注入 space="*" 空渲染 +
    /// notes 标注）：主 key 简报=root 行为（读全局文件，形状 {"briefing": ...} 无 notes）
    #[tokio::test]
    async fn g2_master_briefing_reads_global_file() {
        let _e = fx("brief");
        let Json(v) = crate::api_mem::briefing_api(key_headers(MASTER_KEY),
            axum::http::Uri::default()).await;
        assert_eq!(v["briefing"], serde_json::json!(
            "# 每日简报\n\n## 高重要性记忆\n- BETA-SECRET-HI-TITLE（beta 空间）\n"),
            "主 key 读全局简报文件全文（与 root 逐字同轨）: {v}");
        assert!(v.get("briefing_notes").is_none(), "root 轨响应不得多出 notes 键: {v}");
    }

    // ── 面2：/api/v2/wiki/topics——主 key 200 全库主题（红=现状 403「请用本机/root 形态」）──
    #[tokio::test]
    async fn g2_master_wiki_topics_200() {
        let _e = fx("topics");
        let (st, v) = body_of(crate::conn::wiki_topics_list_api(key_headers(MASTER_KEY),
            axum::http::Uri::default()).await).await;
        assert_eq!(st, axum::http::StatusCode::OK, "主 key = root 轨 200（红=现状 403）: {v}");
        assert!(v.to_string().contains("BETA-TOPIC-ENTITY"), "全库主题照常在列: {v}");
    }

    // ── 面3：/api/ontology——主 key 200 本体词表（红=现状 403）──
    #[tokio::test]
    async fn g2_master_ontology_200() {
        let _e = fx("onto");
        let (st, v) = body_of(crate::kg::ontology_api(key_headers(MASTER_KEY),
            axum::http::Uri::default()).await).await;
        assert_eq!(st, axum::http::StatusCode::OK, "主 key = root 轨 200（红=现状 403）: {v}");
        assert!(v["ontology"]["relations"].as_object().map(|o| !o.is_empty()).unwrap_or(false),
            "本体词表照常返回: {v}");
    }

    // ── 面4：/api/skill_list——主 key 200 技能清单（红=现状 403「请用本机/root 形态」）──
    #[tokio::test]
    async fn g2_master_skill_list_200() {
        let _e = fx("skill");
        let (st, v) = body_of(crate::api_mem::skill_list_api(key_headers(MASTER_KEY),
            axum::http::Uri::default()).await).await;
        assert_eq!(st, axum::http::StatusCode::OK, "主 key = root 轨 200（红=现状 403）: {v}");
        assert!(v.to_string().contains("BETA-SKILL-BODY"), "技能正文照常可见: {v}");
    }

    // ── 面5：/api/artifacts——主 key 200 产物清单（红=现状 403）──
    #[tokio::test]
    async fn g2_master_artifacts_200() {
        let _e = fx("art");
        let (st, v) = body_of(crate::api_mem::artifacts_api(key_headers(MASTER_KEY),
            axum::http::Uri::default()).await).await;
        assert_eq!(st, axum::http::StatusCode::OK, "主 key = root 轨 200（红=现状 403）: {v}");
        assert!(v.to_string().contains("beta 产物"), "产物清单全量可见: {v}");
    }

    // ── 锚：单空间真实身份守卫行为不变（主 key 放行不得殃及身份收口）──
    /// ed1（editor/[alpha]）：wiki_topics 仍 403、briefing 仍按授权空间渲染（无 beta
    /// 秘密）——此处只改通配轨，真实身份收口面零变化
    #[tokio::test]
    async fn g2_single_space_identity_guards_unchanged() {
        let _e = fx("anchor");
        let (st, v) = body_of(crate::conn::wiki_topics_list_api(key_headers(ED_KEY),
            axum::http::Uri::default()).await).await;
        assert_eq!(st, axum::http::StatusCode::FORBIDDEN, "真实身份 wiki_topics 仍 403: {v}");
        let Json(b) = crate::api_mem::briefing_api(key_headers(ED_KEY),
            axum::http::Uri::default()).await;
        assert!(!b["briefing"].as_str().unwrap_or_default().contains("BETA-SECRET-HI-TITLE"),
            "真实身份简报仍按授权空间渲染（无 beta 秘密）: {b}");
    }

    // ── 面6：/api/v2/context/bundle——主 key 走 root 路径（全局简报预览 + 三层规则，
    // 无身份收口标注键）；红=现状身份分支（api_space_gate("", ["*"]) 注入 space="*" +
    // rules_note/briefing_notes 身份收口键）──
    #[tokio::test]
    async fn g2_master_context_bundle_root_path() {
        let _e = fx("ctxb");
        let q: std::collections::HashMap<String, String> = std::collections::HashMap::new();
        let Json(v) = crate::api_rules::context_bundle_api(key_headers(MASTER_KEY),
            axum::http::Uri::default(),
            axum::extract::Query(q)).await;
        assert!(v["briefing_preview"].as_str().unwrap_or_default().contains("BETA-SECRET-HI-TITLE"),
            "主 key 简报预览取全局文件（root 路径）: {v}");
        assert!(v.get("rules_note").is_none(),
            "root 三层规则路径无身份收口标注（rules_note 仅身份作用域有）: {v}");
        assert!(v.get("briefing_notes").is_none(),
            "root 路径无 briefing_notes 身份标注: {v}");
        let rules = v["rules"].as_array().cloned().unwrap_or_default();
        let scopes: Vec<String> = rules.iter()
            .map(|r| r["scope"].as_str().unwrap_or_default().to_string()).collect();
        assert!(!scopes.iter().any(|s| s.is_empty()), "规则条目带 scope 字段（三层结构）: {v}");
    }
}

// ═══ G1回归组 ═══
// 三层断言：①隔离判定纯函数矩阵（测试形态=ST_HOME 落系统临时目录树；生产三形态
// 未设/仓库 data/打包壳 App Support——不误伤）②默认部署形态镜像路径逐字节硬锚
// （$HOME/.shutong/cli_token）③行为级隔离（黑盒事故重演，HOME 钉临时假壳沙箱化：
// 隔离域 ensure 铸令牌后假壳 ~/.shutong/cli_token 哨兵保持一致、镜像落
// $ST_HOME/.cli_token.mirror）。红线：测试绝不触碰真实 $HOME/.shutong 与真实钥匙串。
#[cfg(test)]
pub(crate) mod g1_blackbox_isolation_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    /// HOME 钉定守卫（Drop 还原，lib.rs i4_autoimport HomePin 同款）：镜像写测试须把
    /// HOME 钉到临时假壳——修复前的镜像写点硬编码 $HOME/.shutong，红灯阶段会在假壳
    /// 留痕（真实 $HOME 绝不被测试触碰，此处红线）
    struct HomePin(String);
    impl HomePin {
        fn pin(home: &Path) -> Self {
            let old = std::env::var("HOME").unwrap_or_default();
            std::env::set_var("HOME", home.to_str().unwrap_or("/nonexistent"));
            HomePin(old)
        }
    }
    impl Drop for HomePin {
        fn drop(&mut self) { std::env::set_var("HOME", &self.0); }
    }

    /// 判定矩阵（纯函数）：未设/空=生产；临时目录下（含相对路径经 cwd 解析）=隔离；
    /// 仓库 data / 打包壳 App Support 形态=生产（规范「≠缺省解析值即测试形态」的
    /// 收窄：按规范直译会切断打包壳生产镜像，见 st_home_is_isolated 注释理由）。
    /// 打回修法（第 1 次验收）：断言面为纯函数传值（「ST_HOME 未设=生产」以传 None
    /// 表达，不读进程 env——修法②为主），同时全程持 ST_HOME_TEST_LOCK（修法①兜底）
    /// 与套件夹具串行纪律一致；不 remove_var：一致性约束禁裸 remove，纯传值形态无需
    /// 真实 unset 进程 env 即可覆盖「未设」分支
    #[test]
    fn g1_isolated_lexical_matrix() {
        let _g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = Path::new("/var/folders/xx/T");
        let cwd = Path::new("/Users/someone/work");
        assert!(!st_home_isolated_lexical(None, cwd, tmp), "未设 ST_HOME=生产形态");
        assert!(!st_home_isolated_lexical(Some(""), cwd, tmp), "空串=未设");
        assert!(st_home_isolated_lexical(Some("/var/folders/xx/T/st-bb-1"), cwd, tmp),
            "临时目录下=隔离域（黑盒/单测夹具形态）");
        assert!(st_home_isolated_lexical(Some("t/st-bb-2"), tmp, tmp),
            "相对路径按 cwd 解析后落临时树下=隔离");
        assert!(!st_home_isolated_lexical(Some("/var/folders/xx/elsewhere"), cwd, tmp),
            "词法前缀不同的非临时路径=生产");
        assert!(!st_home_isolated_lexical(
            Some("/Users/someone/Library/Application Support/com.shutong.desktop/data"), cwd, tmp),
            "打包壳生产形态（App Support）不得误伤");
        assert!(!st_home_isolated_lexical(Some("/Users/someone/work/data"), cwd, tmp),
            "仓库开发形态（ST_HOME=仓库 data/）不得误伤");
        // /tmp 系四根补认——异常场景（隔离态内核
        // ST_HOME=/tmp/xxx）此前判 isolated=false 令镜像误写宿主环境 ~/.shutong/cli_token。
        // 传入 temp_root 刻意用 /var/folders（≠四根），证明四根补认独立于 temp_root 生效
        assert!(st_home_isolated_lexical(Some("/tmp/st-sr-1"), cwd, tmp),
            "ST_HOME=/tmp/... 须判隔离（事故形态主锚）");
        assert!(st_home_isolated_lexical(Some("/private/tmp/st-sr-2"), cwd, tmp),
            "/private/tmp（/tmp 的规范化形态）须判隔离");
        assert!(st_home_isolated_lexical(Some("/var/tmp/st-sr-3"), cwd, tmp),
            "/var/tmp 须判隔离");
        assert!(st_home_isolated_lexical(Some("/private/var/tmp/st-sr-4"), cwd, tmp),
            "/private/var/tmp（/var/tmp 的规范化形态）须判隔离");
        assert!(st_home_isolated_lexical(Some("/tmp/st-不存在-无须真实存在"), cwd, tmp),
            "词法通道按前缀判定，路径无须真实存在");
        // 前缀边界：starts_with 按组件比较（非字节前缀）——同名前缀目录不得误判
        assert!(!st_home_isolated_lexical(Some("/tmpx/st-sr-5"), cwd, tmp),
            "/tmpx ≠ /tmp 树下（组件级前缀，非字节前缀）");
        assert!(!st_home_isolated_lexical(Some("/private/tmpfoo"), cwd, tmp),
            "/private/tmpfoo ≠ /private/tmp 树下");
        assert!(!st_home_isolated_lexical(Some("/var/tmp.bak/x"), cwd, tmp),
            "/var/tmp.bak ≠ /var/tmp 树下");
    }

    /// 镜像路径派生（纯函数，默认部署形态逐字节硬锚）：生产恒 $HOME/.shutong/cli_token；
    /// 隔离域改 $ST_HOME/.cli_token.mirror（绝不指向 $HOME）。
    /// 打回修法（第 1 次验收）：同 g1_isolated_lexical_matrix——纯传值矩阵（修法②，
    /// 生产锚以 None/非临时路径参数表达，不读进程 env）+ 全程持锁兜底（修法①），
    /// 不 remove_var（一致性约束）
    #[test]
    fn g1_mirror_path_matrix_and_production_anchor() {
        let _g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // 默认部署形态硬锚：三种生产输入全部逐字节等于旧硬编码路径
        for (st_home, isolated) in [
            (None as Option<&str>, false),
            (Some("/Users/someone/work/data"), false),
            (Some("/Users/someone/Library/Application Support/com.shutong.desktop/data"), false),
        ] {
            assert_eq!(cli_token_mirror_path_from(st_home, isolated, Some(std::ffi::OsStr::new("/Users/someone"))),
                Some(Path::new("/Users/someone/.shutong/cli_token").to_path_buf()),
                "生产形态镜像路径逐字节不变（st_home={st_home:?}）");
        }
        // 隔离域：镜像跟随 ST_HOME，绝不落 $HOME
        assert_eq!(cli_token_mirror_path_from(Some("/var/folders/xx/T/st-bb"), true,
                Some(std::ffi::OsStr::new("/Users/someone"))),
            Some(Path::new("/var/folders/xx/T/st-bb/.cli_token.mirror").to_path_buf()),
            "隔离域镜像须落 ST_HOME 内");
    }

    /// 隔离域整合：钉临时 ST_HOME（不设 ST_VAULT/ST_AUTH_MIRROR 的黑盒异常场景）→
    /// ①st_home_is_isolated 判隔离 ②kc_available=false（隐式 ST_VAULT=0——隔离域串扰
    /// 根治点：修复前两变量未设时钥匙串可用，secrets_migrate/secret_store 直写真
    /// 钥匙串）。kc_available 为纯门不触 security CLI，红灯阶段直接可断言。
    /// 窗口纪律：ST_VAULT/ST_AUTH_MIRROR 置 "1"（等价未设）仅为本测断言需要，结束
    /// 恢复 "0"（测试二进制粘性主流形态；恢复 0 只会更安全，绝不放开邻居触真钥匙串）
    #[test]
    fn g1_isolated_st_home_disables_keychain_gate() {
        let _g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st-g1-gate-{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        // 打回加固（第 1 次验收）：ST_VAULT/ST_AUTH_MIRROR 存在**不持锁**的并行翻转者
        // （pair_tmp_path、root_auth_tests:tmp_auth 直接 set_var 不加锁），本测全程持
        // ST_HOME_TEST_LOCK 拦不住它们——kc_available 断言对 var 翻转敏感，按 conn.rs
        // attempt 重试纪律容忍并行劫走（隔离项对 ST_HOME=临时目录恒短路兜底，
        // 重试为确定性加固；st_home_is_isolated 读的 ST_HOME 写者均持锁，窗口内稳定）
        let mut ok = false;
        for _ in 0..3 {
            std::env::set_var("ST_HOME", dir.to_str().unwrap());
            std::env::set_var("ST_VAULT", "1");
            std::env::set_var("ST_AUTH_MIRROR", "1");
            if st_home_is_isolated() && !kc_available() { ok = true; break; }
        }
        assert!(ok, "临时目录 ST_HOME 须判隔离域且钥匙串禁用（隐式 ST_VAULT=0）——                     黑盒凭据污染根治主断言（3 次 attempt 内 var 被并行劫走属竞态噪声）");
        std::env::set_var("ST_VAULT", "0");
        std::env::set_var("ST_AUTH_MIRROR", "0");
        // 钉定目录不回收（env 一致性约束：ST_HOME 仍指向它，后续未钉定测试要能解析）
    }

    /// 整合锚（env 包装层）：ST_HOME=/tmp 系直建
    /// 形态（黑盒异常场景：未设 ST_VAULT/ST_AUTH_MIRROR，此处置 "1" 等价未设）→
    /// ①st_home_is_isolated=true ②kc_available=false（钥匙串禁用——secrets_migrate/
    /// kc_put 毒化共享账户的入口被断）③cli_token_mirror_path 落 $ST_HOME/.cli_token.mirror
    /// 绝不指向生产 ~/.shutong。/private/tmp、/var/tmp 直建与「根外 symlink 指入 /tmp」
    /// （canonicalize 通道，词法前缀不中须规范化兜住）同锚。夹具照
    /// g1_isolated_st_home_disables_keychain_gate 惯例：全程持 ST_HOME_TEST_LOCK +
    /// attempt 重试（防不持锁 var 翻转者竞态）+ 结束恢复粘性 "0"。
    #[test]
    fn g1_tmp_root_st_home_forms_are_isolated() {
        let _g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        for root in ["/tmp", "/private/tmp", "/var/tmp"] {
            let dir = std::path::PathBuf::from(root).join(format!("st-g1-sr-{}", &uuid_v4()[..8]));
            // 建目录尽力而为（词法通道不依赖真实存在；Linux 无 /private 时失败无妨）
            let _ = std::fs::create_dir_all(&dir);
            let mut ok = false;
            for _ in 0..3 {
                std::env::set_var("ST_HOME", dir.to_str().unwrap());
                std::env::set_var("ST_VAULT", "1");
                std::env::set_var("ST_AUTH_MIRROR", "1");
                let mirror = cli_token_mirror_path();
                if st_home_is_isolated() && !kc_available()
                    && mirror == Some(dir.join(".cli_token.mirror")) { ok = true; break; }
            }
            assert!(ok, "ST_HOME={root} 直建形态须判隔离 + 钥匙串禁用 + 镜像落 \
                         $ST_HOME/.cli_token.mirror（3 次 attempt 内 var 被并行劫走属竞态噪声）");
            // 钉定目录不回收（env 一致性约束；/tmp 系目录恰为隔离域，未钉定邻居解析它只会更安全）
        }
        // canonicalize 通道兜底（unix 符号链接）：ST_HOME 落在 temp_dir 与四根之外的
        // 路径（CARGO target/ 下，gitignored），经 symlink 指入 /tmp——词法前缀不中，
        // 规范化后落 /tmp（macOS 规范形 /private/tmp）树下，须判隔离
        #[cfg(unix)]
        {
            let target = std::path::PathBuf::from("/tmp")
                .join(format!("st-g1-sr-real-{}", &uuid_v4()[..8]));
            std::fs::create_dir_all(&target).unwrap();
            let target_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target");
            std::fs::create_dir_all(&target_dir).unwrap();
            let link = target_dir
                .join(format!("st-g1-sr-link-{}", &uuid_v4()[..8]));
            let _ = std::fs::remove_file(&link);
            std::os::unix::fs::symlink(&target, &link).unwrap();
            let mut ok = false;
            for _ in 0..3 {
                std::env::set_var("ST_HOME", link.to_str().unwrap());
                std::env::set_var("ST_VAULT", "1");
                std::env::set_var("ST_AUTH_MIRROR", "1");
                if st_home_is_isolated() && !kc_available() { ok = true; break; }
            }
            assert!(ok, "根外 symlink 指入 /tmp（canonicalize 通道）须判隔离——\
                         词法前缀与规范化双通道缺一不可");
            std::env::set_var("ST_HOME", target.to_str().unwrap());
            // 链接不回收（粘性：ST_HOME 已改指真实 /tmp 目标，链接体留在 gitignored
            // target/ 下体积极小，删除恐撕裂并行邻居对 ST_HOME 的解析窗口）
        }
        std::env::set_var("ST_VAULT", "0");
        std::env::set_var("ST_AUTH_MIRROR", "0");
    }

    /// 默认部署形态整合锚：ST_HOME 钉非临时目录（根 target/ 下，gitignored）→
    /// 不判隔离 + kc 门保持开（macOS）+ 镜像路径=真实 $HOME/.shutong/cli_token。
    /// 只断言路径派生与纯门，绝不真写镜像/钥匙串。
    #[test]
    fn g1_production_st_home_anchor() {
        let _g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target")
            .join(format!("g1-prod-anchor-{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        // 打回加固（第 1 次验收）：kc_available==true 断言要求两 var 非 "0"，而
        // pair_tmp_path/tmp_auth 等**不持锁**翻转者可在我 set 与 assert 之间把 var 打回
        // "0"（间歇失败形态）——按 conn.rs attempt 重试纪律重钉重试；镜像路径
        // 断言读 ST_HOME（写者均持锁，窗口内稳定）一并入 attempt 无妨
        let mut ok = false;
        for _ in 0..3 {
            std::env::set_var("ST_HOME", dir.to_str().unwrap());
            std::env::set_var("ST_VAULT", "1");
            std::env::set_var("ST_AUTH_MIRROR", "1");
            let iso = !st_home_is_isolated();
            let gate = if cfg!(target_os = "macos") { kc_available() } else { true };
            // C4 告警清理：expect 声明内联进循环（循环内先赋值后读，循环外首赋值 None 被覆盖前未读）
            let expect = std::env::var_os("HOME")
                .map(|h| std::path::PathBuf::from(h).join(".shutong/cli_token"));
            if iso && gate && cli_token_mirror_path() == expect { ok = true; break; }
        }
        assert!(ok, "生产形态（非临时 ST_HOME）不得判隔离 + macOS 钥匙串门保持开 + \
                     镜像路径=真实 ~/.shutong/cli_token 逐字节（3 次 attempt 内 var 被\
                     并行劫走属竞态噪声）");
        std::env::set_var("ST_VAULT", "0");
        std::env::set_var("ST_AUTH_MIRROR", "0");
        // 打回加固：不 remove_dir_all——目录留在 target/（gitignored、体积极小），
        // 防止把并发短持锁邻居 mid-read/mid-write 的文件抽走（g6_pin_home 系测试
        // 的 data_file 解析可能瞬时落在此目录，删除即撕裂它们的读写窗口）
    }

    /// 行为级隔离（黑盒事故重演，HOME 沙箱化）：钉临时 ST_HOME + HOME 钉临时假壳 +
    /// ST_AUTH_MIRROR/ST_VAULT 置 "1"（黑盒未设两变量的异常场景）→ ensure 铸令牌后：
    /// ①假壳 $HOME/.shutong/cli_token 哨兵保持一致（红=修复前被测试令牌覆写——
    /// 异常场景）②镜像落 $ST_HOME/.cli_token.mirror 且内容=令牌。
    /// 安全性：ensure 铸造分支只写 auth.json 明文（无钥匙串调用），红灯阶段真跑
    /// 也只污染临时假壳，绝不触真实 HOME/钥匙串。
    #[test]
    fn g1_ensure_mirror_isolated_from_home() {
        let _g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st-g1-mir-{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        // HOME 假壳 + 哨兵镜像（模拟真实 ~/.shutong/cli_token 的存在形态）
        let fake_home = dir.join("fakehome");
        std::fs::create_dir_all(fake_home.join(".shutong")).unwrap();
        std::fs::write(fake_home.join(".shutong/cli_token"),
            "REAL_TOKEN_SENTINEL_do_not_touch").unwrap();
        let _pin = HomePin::pin(&fake_home);
        std::env::set_var("ST_AUTH_MIRROR", "1");
        std::env::set_var("ST_VAULT", "1");
        let p = dir.join("auth.json").to_str().unwrap().to_string();
        save_auth_at(&p, &serde_json::json!({"root_user": "root", "salt": "s", "hash": "x"})).unwrap();
        let token = auth_cli_token_ensure_at(&p).unwrap();
        assert!(!token.is_empty());
        assert_ne!(token, "REAL_TOKEN_SENTINEL_do_not_touch");
        assert_eq!(std::fs::read_to_string(fake_home.join(".shutong/cli_token")).unwrap(),
            "REAL_TOKEN_SENTINEL_do_not_touch",
            "隔离域镜像绝不触真实 ~/.shutong/cli_token（黑盒污染根治主断言）");
        let iso_mirror = dir.join(".cli_token.mirror");
        assert_eq!(std::fs::read_to_string(&iso_mirror).unwrap().trim(), token,
            "镜像须跟随 ST_HOME 隔离（$ST_HOME/.cli_token.mirror）且内容=新令牌");
        std::env::set_var("ST_VAULT", "0");
        std::env::set_var("ST_AUTH_MIRROR", "0");
        // 钉定目录不回收（env 一致性约束）
    }

    /// reset 同口径（隔离域绿锚）：secret_store 走文件明文降级（隔离域钥匙串禁用，
    /// 无任何 security CLI 调用），镜像落 $ST_HOME/.cli_token.mirror；prev 存档语义
    /// 照常（旧明文可解析）。本测随实现落地（其红灯阶段 reset→secret_store→kc_put
    /// 会真写生产钥匙串 shutong.cli_token——即此处事故本身，红面已由判定矩阵/门/
    /// ensure 行为测全覆盖）
    #[test]
    fn g1_reset_mirror_isolated_plaintext_fallback() {
        let _g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st-g1-rst-{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        std::env::set_var("ST_VAULT", "1");
        std::env::set_var("ST_AUTH_MIRROR", "1");
        let fake_home = dir.join("fakehome2");
        std::fs::create_dir_all(fake_home.join(".shutong")).unwrap();
        std::fs::write(fake_home.join(".shutong/cli_token"), "REAL2").unwrap();
        let _pin = HomePin::pin(&fake_home);
        let p = dir.join("auth.json").to_str().unwrap().to_string();
        save_auth_at(&p, &serde_json::json!({"root_user": "root", "salt": "s", "hash": "x",
            "cli_token": "st_plain_old_token_value_012345"})).unwrap();
        let t2 = auth_cli_token_reset_at(&p).unwrap();
        let a = load_auth_at(&p);
        // 隔离域钥匙串禁用 → secret_store 明文降级（auth.json 存明文新令牌而非 kc: 引用）
        assert_eq!(a["cli_token"].as_str(), Some(t2.as_str()),
            "隔离域 reset 落文件明文（无钥匙串调用），不得出现 kc: 引用");
        assert_eq!(std::fs::read_to_string(fake_home.join(".shutong/cli_token")).unwrap(), "REAL2",
            "reset 镜像同样绝不触真实 ~/.shutong/cli_token");
        assert_eq!(std::fs::read_to_string(dir.join(".cli_token.mirror")).unwrap().trim(), t2,
            "reset 镜像落 $ST_HOME/.cli_token.mirror 且内容=新令牌");
        std::env::set_var("ST_VAULT", "0");
        std::env::set_var("ST_AUTH_MIRROR", "0");
        // 钉定目录不回收（env 一致性约束）
    }

    /// kc_delete 隔离域门（谓词级绿锚）：隔离域下删除绝不触 security CLI（账户名全机
    /// 共享，remote_users_delete_at 误删生产条目与误写同罪）——门由 kc_available 组合
    /// 封死（上方 g1_isolated_st_home_disables_keychain_gate 红灯已证），此处验证
    /// 调用安全返回不炸（对不存在的弃子账户）
    #[test]
    fn g1_kc_delete_gated_in_isolated_domain() {
        let _g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st-g1-del-{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        std::env::set_var("ST_VAULT", "1");
        std::env::set_var("ST_AUTH_MIRROR", "1");
        assert!(!kc_available(), "前置：隔离域钥匙串门关");
        kc_delete("shutong.g1.sandbox.nonexistent");
        std::env::set_var("ST_VAULT", "0");
        std::env::set_var("ST_AUTH_MIRROR", "0");
        // 钉定目录不回收（env 一致性约束）
    }
}

// ═══ ：简报治理段两栏 + 利用率四率 ═══
#[cfg(test)]
mod u4_briefing_governance_tests {
    use super::*;
    use crate::rules_api::{briefing_preview_clip, guidance_ensure, rules_budget,
        rules_budget_select, rules_block_markdown_budgeted, rules_host_rows, ST_HOME_TEST_LOCK};

    /// 夹具守卫：持 ST_HOME_TEST_LOCK 全程锁（ST_HOME 是进程级环境变量，测试互斥才
    /// 能钉住）+ Drop 删临时目录（env 一致性约束：禁 remove_var，同 rules_api G4Fx）。
    struct U4Fx { _g: std::sync::MutexGuard<'static, ()>, dir: std::path::PathBuf }
    impl Drop for U4Fx {
        fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.dir); }
    }

    fn fx(tag: &str) -> U4Fx {
        let lock = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_u4_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        U4Fx { _g: lock, dir }
    }

    /// memory.db 最小 schema（表存在但空，各行按需 INSERT）；guidance_rules 由
    /// guidance_ensure 建（利用率段的注入成本要量规则区块）
    fn m_db(dir: &std::path::Path) -> Connection {
        let m = Connection::open(dir.join("memory.db")).unwrap();
        m.execute_batch(
            "CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT DEFAULT '', content TEXT DEFAULT '',
               type TEXT DEFAULT 'fact', importance REAL DEFAULT 0.5, labels TEXT DEFAULT '',
               created_at TEXT DEFAULT '', status TEXT DEFAULT 'active', space_id TEXT DEFAULT 'default');
             CREATE TABLE flags(id INTEGER PRIMARY KEY, kind TEXT DEFAULT '', status TEXT DEFAULT '',
               reason TEXT DEFAULT '', created_at TEXT DEFAULT '');
             CREATE TABLE insights(id INTEGER PRIMARY KEY, content TEXT, created_at TEXT);").unwrap();
        guidance_ensure(&m);
        m
    }

    /// kernel.db 最小 schema（表存在但空，各行按需 INSERT）
    fn k_db(dir: &std::path::Path) -> Connection {
        let k = Connection::open(dir.join("kernel.db")).unwrap();
        k.execute_batch(
            "CREATE TABLE chunks(id INTEGER PRIMARY KEY, file TEXT, section TEXT, text TEXT,
               type TEXT DEFAULT '', date TEXT DEFAULT '', space_id TEXT NOT NULL DEFAULT 'default');
             CREATE TABLE ingest_anomalies(id INTEGER PRIMARY KEY, source TEXT DEFAULT '',
               resolved_at TEXT DEFAULT '', time TEXT DEFAULT '');
             CREATE TABLE access_log(id INTEGER PRIMARY KEY, memory_id TEXT DEFAULT '',
               chunk_id TEXT DEFAULT '', ts TEXT DEFAULT '', source TEXT DEFAULT '');
             CREATE TABLE query_log(id INTEGER PRIMARY KEY, ts TEXT DEFAULT '', user TEXT DEFAULT '',
               query TEXT DEFAULT '');").unwrap();
        k
    }

    /// 相对现在的 RFC3339 UTC（生产 access_log/query_log.ts 同格式，字符串序即时序）
    fn ts_ago(hours: i64, mins: i64) -> String {
        (chrono::Utc::now() - chrono::Duration::hours(hours) - chrono::Duration::minutes(mins))
            .to_rfc3339()
    }

    /// 铺齐各段输入：高重要记忆/洞察/今日语料/未解决异常，让全部段落出现（顺序锚用）
    fn seed_render_inputs(m: &Connection, k: &Connection) {
        let today = chrono::Local::now().format("%Y-%m-%d").to_string();
        let d1 = (chrono::Local::now() - chrono::Duration::days(1))
            .format("%Y-%m-%dT%H:%M:%S").to_string();
        m.execute_batch(&format!(
            "INSERT INTO memories(id,title,content,type,importance,created_at,status) VALUES
               ('m1','U4高重要','x','decision',0.9,'{d1}','active'),
               ('m2','U4普通','x','fact',0.5,'{d1}','active');")).unwrap();
        let ins = serde_json::json!({"kind":"矛盾","insight":"短洞察正文","evidence":"E"});
        m.execute("INSERT INTO insights(content,created_at) VALUES(?1,?2)",
            rusqlite::params![ins.to_string(), d1]).unwrap();
        k.execute_batch(&format!(
            "INSERT INTO chunks(file,section,text,type,date,space_id) VALUES
               ('u4-corpus.md','s1','正文','review','{today}','default');
             INSERT INTO ingest_anomalies(source,resolved_at,time) VALUES
               ('u4src','','{}');", ts_ago(1, 0))).unwrap();
    }

    /// (a) flags 两栏：unverified 只进参考栏，待人工只收 duplicate/stale
    #[test]
    fn u4_governance_two_lanes_split_unverified_from_actionable() {
        let f = fx("gov2");
        let m = m_db(&f.dir);
        let k = k_db(&f.dir);
        m.execute_batch("INSERT INTO flags(kind,status,reason,created_at) VALUES
            ('unverified','open','待核一','2026-12-01T10:00:00'),
            ('unverified','open','待核二','2026-12-01T09:00:00'),
            ('unverified','open','待核三','2026-12-01T08:00:00'),
            ('unverified','expired','过期一','2026-11-20T10:00:00'),
            ('unverified','expired','过期二','2026-11-19T10:00:00'),
            ('duplicate','open','两条记忆重复B','2026-12-02T12:00:00'),
            ('duplicate','open','两条记忆重复A','2026-12-01T12:00:00'),
            ('stale','open','结论已过时','2026-11-30T12:00:00');").unwrap();
        let md = briefing_render(&m, &k);
        assert!(md.contains("## 🛠 治理：待人工 3 ｜ 参考（自动核销中）5"),
            "两栏标题计数缺失: {md}");
        assert!(md.contains("- 待人工（duplicate 2 ｜ stale 1）——需要你确认："),
            "逐 kind 计数缺失: {md}");
        assert!(md.contains("- 参考：unverified 待核 3 · 已到期 2——到期自动过期，无需逐条处理"),
            "参考行缺失: {md}");
        // 明细行（- 🔻）只收非 unverified
        assert!(!md.lines().filter(|l| l.starts_with("- 🔻")).any(|l| l.contains("unverified")),
            "unverified 混进待人工明细: {md}");
        assert!(md.contains("- 🔻duplicate：两条记忆重复B"), "明细应取最近 created_at: {md}");
        assert!(md.contains("- 🔻stale：结论已过时"), "明细缺 stale: {md}");
    }

    /// 逐 kind 计数排序：n 降序、并列按 kind 升序（确定性输出）
    #[test]
    fn u4_governance_kind_ordering_n_desc_kind_asc() {
        let m = Connection::open_in_memory().unwrap();
        m.execute_batch("CREATE TABLE flags(id INTEGER PRIMARY KEY, kind TEXT DEFAULT '',
            status TEXT DEFAULT '', reason TEXT DEFAULT '', created_at TEXT DEFAULT '');").unwrap();
        m.execute_batch("INSERT INTO flags(kind,status,reason,created_at) VALUES
            ('stale','open','r','t'),('stale','open','r','t'),
            ('duplicate','open','r','t'),('duplicate','open','r','t'),
            ('alpha','open','r','t'),('alpha','open','r','t'),('alpha','open','r','t');").unwrap();
        let sec = u4_governance_section(&m);
        assert!(sec.contains("- 待人工（alpha 3 ｜ duplicate 2 ｜ stale 2）——需要你确认："),
            "并列 kind 应按字母升序: {sec}");
    }

    /// (b) 引用率：无 cite 行=「待采集」；造 cite 后按 30 天窗内分子算
    ///（40 天前的旧 cite 不进分子，但让全表 cite>0 退出待采集态）；(c) 覆盖率 50% 锚
    #[test]
    fn u4_citation_pending_then_windowed_percent() {
        let f = fx("cite");
        let m = m_db(&f.dir);
        let k = k_db(&f.dir);
        m.execute_batch("INSERT INTO memories(id,status,created_at) VALUES
            ('m1','active','2026-12-01T10:00:00'),('m2','active','2026-12-01T10:00:00'),
            ('m3','active','2026-12-01T10:00:00'),('m4','active','2026-12-01T10:00:00');").unwrap();
        // 召回 2/4 → 覆盖率 50%
        k.execute_batch("INSERT INTO access_log(memory_id,chunk_id,ts,source) VALUES
            ('m1','c1','x','search'),('m2','c2','x','search');").unwrap();
        let md0 = briefing_render(&m, &k);
        assert!(md0.contains("召回覆盖率 50%"), "覆盖率应为 50%: {md0}");
        assert!(md0.contains("引用率 待采集"), "全表无 cite 行应显示待采集: {md0}");
        // 窗内 cite m1 两行（去重 1）+ 40 天前 cite m3（不进窗）
        k.execute_batch(&format!("INSERT INTO access_log(memory_id,chunk_id,ts,source) VALUES
            ('m1','c1','{}','cite'),('m1','c2','{}','cite'),('m3','c3','{}','cite');",
            ts_ago(24, 0), ts_ago(20, 0), ts_ago(24 * 40, 0))).unwrap();
        let md1 = briefing_render(&m, &k);
        assert!(md1.contains("召回覆盖率 50%"), "覆盖率不变: {md1}");
        assert!(md1.contains("引用率 50%"), "引用率=窗内 cite 去重 1 ÷ 召回 2: {md1}");
    }

    /// (c) 召回覆盖率分母 0（无 active 记忆）→ 显示「—」
    #[test]
    fn u4_coverage_zero_denominator_renders_dash() {
        let f = fx("cov0");
        let m = m_db(&f.dir);
        let k = k_db(&f.dir);
        let md = briefing_render(&m, &k);
        assert!(md.contains("召回覆盖率 —"), "分母 0 应显示 —: {md}");
        assert!(md.contains("引用率 待采集"), "无 cite 行应显示待采集: {md}");
    }

    /// (d) 重搜率纯函数（U4 最终口径）：120 秒窗 / 字符二元组 Jaccard ≥ 0.4 才算
    /// 换词（相近改写计、无关并行多查不计）/ 归一化等价形不算 / 空 user 同 key /
    /// 乱序与坏 ts；bigrams/jaccard 基元断言
    #[test]
    fn u4_re_search_rate_window_normalization_and_keys() {
        let base = chrono::Utc::now();
        let at = |secs_ago: i64| (base - chrono::Duration::seconds(secs_ago)).to_rfc3339();
        let s = |v: &str| v.to_string();
        // bigrams/jaccard 基元：空串、单字符、相同串=1.0、无交集=0.0、多空格归一后相同
        assert!(u4_bigrams("").is_empty(), "空串返回空集");
        assert!(u4_bigrams("a").contains("a") && u4_bigrams("a").len() == 1, "长度 1 返回自身");
        let g = |v: &str| u4_bigrams(&u4_norm_query(v));
        assert_eq!(u4_jaccard(&g("索引重构"), &g("索引重构")), 1.0, "相同串=1.0");
        assert_eq!(u4_jaccard(&g("熔断事故"), &g("excel拆表")), 0.0, "无交集=0.0");
        assert_eq!(u4_jaccard(&g("Index  REBUILD"), &g("index rebuild")), 1.0,
            "多空格/大小写归一后相同=1.0");
        assert_eq!(u4_jaccard(&g("索引重构"), &g("索引重建")), 0.5, "改写示例：2/4=0.5");
        // 同 user 60 秒相近改写 → 计 1（乱序输入，函数内部按解析时间升序；0.5≥0.4）
        let rows = vec![
            (at(60), s("alice"), s("索引 重构")),
            (at(120), s("alice"), s("索引重建"))];
        assert_eq!(re_search_rate(&rows), Some((1, 2)), "同 user 60 秒换词应计 1");
        // 超 120 秒 → 不计（即使文本高度相近）
        let rows = vec![(at(240), s("bob"), s("索引 重构")), (at(60), s("bob"), s("索引 重建"))];
        assert_eq!(re_search_rate(&rows), Some((0, 2)), "超 120 秒不算换词");
        // 同文不同词形（大小写/多空格）→ 归一化相等，不算换词
        let rows = vec![(at(60), s("carol"), s("Index  REBUILD")),
            (at(0), s("carol"), s("index rebuild"))];
        assert_eq!(re_search_rate(&rows), Some((0, 2)), "等价形不算换词");
        // 空串 user 的历史行之间按同 key 处理（相近改写计 1）
        let rows = vec![(at(60), s(""), s("索引 重构")), (at(30), s(""), s("索引 重建"))];
        assert_eq!(re_search_rate(&rows), Some((1, 2)), "空串 user 同 key");
        // 不同 user 互不触发
        let rows = vec![(at(60), s("dave"), s("p")), (at(30), s("eve"), s("q"))];
        assert_eq!(re_search_rate(&rows), Some((0, 2)), "不同 user 不触发");
        // 同一时刻（差 0 秒）不算（要求 0 < 差）
        let t0 = at(60);
        let rows = vec![(t0.clone(), s("frank"), s("r1")), (t0, s("frank"), s("r2"))];
        assert_eq!(re_search_rate(&rows), Some((0, 2)), "0 间隔不算");
        // 坏 ts 行整行跳过不进总数；空输入 None
        let rows = vec![
            ("not-a-ts".to_string(), s("gina"), s("z")),
            (at(60), s("gina"), s("索引 重构")), (at(30), s("gina"), s("索引 重建"))];
        assert_eq!(re_search_rate(&rows), Some((1, 2)), "坏 ts 行跳过");
        assert_eq!(re_search_rate(&[]), None, "空输入 None");
        // U4 最终口径①：同主题改写（Jaccard≈0.83 ≥ 0.4）计 1——高相似度改写同型
        let rows = vec![(at(60), s("henry"), s("sync-worker 环境变量 部署")),
            (at(30), s("henry"), s("sync-worker 环境变量 迁移"))];
        assert_eq!(re_search_rate(&rows), Some((1, 2)), "相近改写（换词）计 1");
        // U4 最终口径②：两条完全无关的并行多查（Jaccard=0）不计
        let rows = vec![(at(60), s("iris"), s("熔断 事故")), (at(30), s("iris"), s("Excel 拆表"))];
        assert_eq!(re_search_rate(&rows), Some((0, 2)), "无关并行多查不计");
    }

    /// (e) 段落顺序锚：系统动态 < 治理 < 利用率 < 零产出 < 洞察 < 语料 < 高重要性；
    /// 旧「待处理标记」标题不再出现
    #[test]
    fn u4_section_order_anchor_and_old_flags_title_removed() {
        let f = fx("order");
        let m = m_db(&f.dir);
        let k = k_db(&f.dir);
        seed_render_inputs(&m, &k);
        let md = briefing_render(&m, &k);
        let pos = |s: &str| md.find(s).unwrap_or_else(|| panic!("缺段 {s}: {md}"));
        let (sys, gov) = (pos("## 🤖 系统动态"), pos("## 🛠 治理"));
        let (util, ano) = (pos("## 📈 利用率"), pos("## ⚠️ 近 24h 零产出文档"));
        let (ins, cor, top) = (pos("## ⚡ 洞察"), pos("## 近7天新增语料"), pos("## 高重要性记忆"));
        assert!(sys < gov && gov < util && util < ano && ano < ins && ins < cor && cor < top,
            "顺序错: sys={sys} gov={gov} util={util} ano={ano} ins={ins} cor={cor} top={top}");
        assert!(!md.contains("待处理标记"), "旧标题不得残留: {md}");
    }

    /// (f) 利用率段整段一行：preview 按行截断时该行要么整体在、要么整体不在
    #[test]
    fn u4_utilization_line_clip_all_or_nothing() {
        let f = fx("clip");
        let m = m_db(&f.dir);
        let k = k_db(&f.dir);
        seed_render_inputs(&m, &k);
        let md = briefing_render(&m, &k);
        let line = md.lines().find(|l| l.starts_with("## 📈 利用率"))
            .expect("利用率段缺失").to_string();
        assert!(!line.contains('\n'), "利用率段必须单行");
        let total = md.chars().count();
        for step in 0..=total / 37 + 1 {
            let n = step * 37 + 1;
            let clipped = briefing_preview_clip(&md, n);
            if clipped.contains("📈 利用率") {
                assert!(clipped.contains(&line), "截断 n={n} 出现半行利用率段: {clipped}");
            }
        }
    }

    /// (g) 洞察正文 250 字 → 输出 200 字 + 「…」，全文不出现
    #[test]
    fn u4_insight_body_truncated_to_200_chars() {
        let f = fx("ins");
        let m = m_db(&f.dir);
        let k = k_db(&f.dir);
        let body = "长".repeat(250);
        let ins = serde_json::json!({"kind":"矛盾","insight":body,"evidence":"E"});
        let d1 = (chrono::Local::now() - chrono::Duration::days(1))
            .format("%Y-%m-%dT%H:%M:%S").to_string();
        m.execute("INSERT INTO insights(content,created_at) VALUES(?1,?2)",
            rusqlite::params![ins.to_string(), d1]).unwrap();
        let md = briefing_render(&m, &k);
        let want: String = body.chars().take(200).collect::<String>() + "…";
        assert!(md.contains(&want), "应为 200 字 + …: {md}");
        assert!(!md.contains(&body), "250 字全文不得出现: {md}");
    }

    /// (h) 注入成本三数 = 同一夹具下直接用公式算出的值（guidance_ensure 后插 2 条规则）
    #[test]
    fn u4_injection_cost_matches_formula_on_same_fixture() {
        let f = fx("cost");
        let m = m_db(&f.dir);
        let k = k_db(&f.dir);
        m.execute_batch("INSERT INTO guidance_rules(id,scope,space_id,kind,title,content,status,
            confidence,created_by,created_at,updated_at) VALUES
            ('u4r1','global','','manual','u4规则一','规则正文甲内容','active',1,'t','2026-01-01','2026-01-01'),
            ('u4r2','global','','manual','u4规则二','规则正文乙内容','active',1,'t','2026-01-02','2026-01-02');").unwrap();
        // 同一公式现场计算（与渲染实现同源函数、独立调用路径）
        let budget = rules_budget();
        let rows = rules_host_rows(&m, budget);
        let (kept, dropped) = rules_budget_select(&rows, budget);
        let rule_chars = rules_block_markdown_budgeted(&kept, &dropped, budget).chars().count();
        let mcp_chars: usize = crate::mcp_tools::TOOLS.iter().map(|t| t.2.chars().count()).sum();
        let md = briefing_render(&m, &k);
        assert!(md.contains(&format!(
            "规则区块 {rule_chars} + MCP 工具定义 {mcp_chars} = {} 字符", rule_chars + mcp_chars)),
            "注入成本三数不符: {md}");
    }

    /// (i) 治理段空库不 panic：全 0 标题 + 「- 无」明细
    #[test]
    fn u4_governance_empty_flags_renders_zero_with_dash_none() {
        let f = fx("gov0");
        let m = m_db(&f.dir);
        let k = k_db(&f.dir);
        let md = briefing_render(&m, &k);
        assert!(md.contains("## 🛠 治理：待人工 0 ｜ 参考（自动核销中）0"),
            "空库治理段缺失: {md}");
        assert!(md.contains("- 无"), "空明细应出「- 无」: {md}");
    }
}

// ═══ 简报指标（健康度 / 自动处置抽查 / 缺口主题）测试 ═══
// 夹具不读写 ST_HOME：briefing_render / u4_*_section 只收 &Connection，全程不 set_var。
#[cfg(test)]
mod briefing_metrics_tests {
    use super::*;

    struct Fx { dir: std::path::PathBuf }
    impl Drop for Fx {
        fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.dir); }
    }
    fn fx(tag: &str) -> Fx {
        let dir = std::env::temp_dir().join(format!("st_brief_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        Fx { dir }
    }

    fn ago(days: i64, hours: i64) -> String {
        (chrono::Utc::now() - chrono::Duration::days(days) - chrono::Duration::hours(hours)).to_rfc3339()
    }
    /// 距今 n 秒的 RFC3339 UTC（query_log.ts 同格式）
    fn at(secs_ago: i64) -> String {
        (chrono::Utc::now() - chrono::Duration::seconds(secs_ago)).to_rfc3339()
    }

    /// memory.db：memories 带 last_confirmed/claim_status（与 conn.rs 生产 schema 同名列）
    fn m_db(dir: &std::path::Path) -> Connection {
        let m = Connection::open(dir.join("memory.db")).unwrap();
        m.execute_batch(
            "CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT DEFAULT '', content TEXT DEFAULT '',
               type TEXT DEFAULT 'fact', importance REAL DEFAULT 0.5, labels TEXT DEFAULT '',
               created_at TEXT DEFAULT '', status TEXT DEFAULT 'active', space_id TEXT DEFAULT 'default',
               last_confirmed TEXT DEFAULT '', claim_status TEXT DEFAULT 'asserted');
             CREATE TABLE flags(id INTEGER PRIMARY KEY, kind TEXT DEFAULT '', status TEXT DEFAULT '',
               reason TEXT DEFAULT '', created_at TEXT DEFAULT '');
             CREATE TABLE insights(id INTEGER PRIMARY KEY, content TEXT, created_at TEXT);
             CREATE TABLE audit_log(id INTEGER PRIMARY KEY AUTOINCREMENT,
               ts TEXT, user TEXT, action TEXT, target_id TEXT, details TEXT);").unwrap();
        crate::rules_api::guidance_ensure(&m);
        m
    }

    fn k_db(dir: &std::path::Path) -> Connection {
        let k = Connection::open(dir.join("kernel.db")).unwrap();
        k.execute_batch(
            "CREATE TABLE chunks(id INTEGER PRIMARY KEY, file TEXT, section TEXT, text TEXT,
               type TEXT DEFAULT '', date TEXT DEFAULT '', space_id TEXT NOT NULL DEFAULT 'default');
             CREATE TABLE ingest_anomalies(id INTEGER PRIMARY KEY, source TEXT DEFAULT '',
               resolved_at TEXT DEFAULT '', time TEXT DEFAULT '');
             CREATE TABLE access_log(id INTEGER PRIMARY KEY, memory_id TEXT DEFAULT '',
               chunk_id TEXT DEFAULT '', ts TEXT DEFAULT '', source TEXT DEFAULT '');
             CREATE TABLE query_log(id INTEGER PRIMARY KEY, ts TEXT DEFAULT '', user TEXT DEFAULT '',
               query TEXT DEFAULT '');").unwrap();
        k
    }

    /// 近 7 天（audit_on 的 ts 形如 datetime('now')：YYYY-MM-DD HH:MM:SS）
    fn audit_ts(days_ago: i64) -> String {
        (chrono::Utc::now() - chrono::Duration::days(days_ago)).format("%Y-%m-%d %H:%M:%S").to_string()
    }

    /// 铺齐三项输入：健康度 4 条活跃（新鲜 3、已断言 2）+ 换词重搜 2 次同主题 +
    /// review_auto 近 7 天 3 条（keep_newer 2 ｜ archive_crystal 1）+ 应被窗排除的干扰行
    fn seed_all(m: &Connection, k: &Connection) {
        let ins = serde_json::json!({"kind":"矛盾","insight":"短洞察正文","evidence":"E"});
        let today = chrono::Local::now().format("%Y-%m-%d").to_string();
        m.execute_batch(&format!(
            "INSERT INTO memories(id,title,content,importance,created_at,status,last_confirmed,claim_status) VALUES
               ('m1','简报条目一','x',0.9,'{old}','active','{fresh}','asserted'),
               ('m2','简报条目二','x',0.5,'{fresh}','active','','corroborated'),
               ('m3','简报条目三','x',0.5,'{old}','active','','unverified'),
               ('m4','简报条目四','x',0.5,'{fresh}','active','',''),
               ('m9','简报归档','x',0.5,'{old}','archived','{old}','asserted');
             INSERT INTO insights(content,created_at) VALUES('{ins}','{fresh}');",
            old = ago(200, 0), fresh = ago(1, 0))).unwrap();
        k.execute_batch(&format!(
            "INSERT INTO chunks(file,section,text,type,date,space_id) VALUES
               ('brief-corpus.md','s1','正文','review','{today}','default');
             INSERT INTO access_log(memory_id,chunk_id,ts,source) VALUES
               ('m1','c1','{a}','search'),('m2','c2','{a}','search'),('m1','c1','{a}','cite');
             INSERT INTO query_log(ts,user,query) VALUES
               ('{q0}','alice','索引 重构'),('{q1}','alice','索引重建'),
               ('{q2}','bob','索引 重构'),('{q3}','bob','索引 重建'),
               ('{q4}','carol','熔断 事故'),('{q5}','carol','Excel 拆表');",
            today = today, a = ago(0, 1),
            q0 = at(48 * 3600 + 30), q1 = at(48 * 3600),
            q2 = at(72 * 3600 + 30), q3 = at(72 * 3600),
            q4 = at(96 * 3600 + 30), q5 = at(96 * 3600))).unwrap();
        m.execute_batch(&format!(
            "INSERT INTO audit_log(ts,user,action,target_id,details) VALUES
               ('{t1}','review_auto','keep_newer','mem_旧的记忆条目一',''),
               ('{t2}','review_auto','keep_newer','mem_旧的记忆条目二',''),
               ('{t3}','review_auto','archive_crystal','crys_结晶主题',''),
               ('{t3}','app','keep_newer','mem_应用手动条目',''),
               ('{old}','review_auto','archive_crystal','crys_窗外的结晶','');",
            t1 = audit_ts(1), t2 = audit_ts(2), t3 = audit_ts(3), old = audit_ts(10))).unwrap();
    }


    fn util_line(md: &str) -> &str {
        md.lines().find(|l| l.starts_with("## 📈 利用率")).expect("利用率段缺失")
    }

    /// 渲染集成 + 字符预算：三项都出，并打印总字符数与新增行真实文本
    #[test]
    fn briefing_renders_all_three_items() {
        let f = fx("all");
        let (m, k) = (m_db(&f.dir), k_db(&f.dir));
        seed_all(&m, &k);
        let md = briefing_render(&m, &k);
        println!("BRIEFING_TOTAL_CHARS={}\n{}", md.chars().count(), md);
        assert!(util_line(&md).contains("注入成本 规则区块 "), "利用率既有尾段缺失: {md}");
        assert!(md.contains("｜ 健康度 新鲜度 75% · 覆盖度 50%"), "健康度缺失: {md}");
        assert!(md.contains("被换词重搜的主题：索引重构（2 次）\n"), "缺口主题缺失: {md}");
        assert!(md.contains(
            "- 自动处置：近 7 天 3 条（keep_newer 2 ｜ archive_crystal 1）——请抽查：keep_newer「mem_旧的记忆条目一」；keep_newer「mem_旧的记忆条目二」\n"),
            "自动处置行缺失: {md}");
    }

    /// 无 review_auto 行 / 无查询：两行分别为「不输出」与「暂无」；活跃记忆 0 → 两率「—」
    #[test]
    fn briefing_absent_forms() {
        let f = fx("none");
        let (m, k) = (m_db(&f.dir), k_db(&f.dir));
        let md = briefing_render(&m, &k);
        assert!(!md.contains("自动处置"), "无 review_auto 行不得输出: {md}");
        assert!(md.contains("被换词重搜的主题：暂无\n"), "无查询应出暂无: {md}");
        assert!(md.contains("｜ 健康度 新鲜度 — · 覆盖度 —"), "分母 0 应显示 —: {md}");
    }

    /// 缺口主题行紧跟利用率行之后，各自单行（preview 按行截断不出现半行）
    #[test]
    fn briefing_gap_line_follows_utilization_line() {
        let f = fx("order");
        let (m, k) = (m_db(&f.dir), k_db(&f.dir));
        seed_all(&m, &k);
        let md = briefing_render(&m, &k);
        let lines: Vec<&str> = md.lines().collect();
        let i = lines.iter().position(|l| l.starts_with("## 📈 利用率")).unwrap();
        assert!(lines[i + 1].starts_with("被换词重搜的主题："), "顺序错: {md}");
        let total = md.chars().count();
        for step in 0..=total / 37 + 1 {
            let n = step * 37 + 1;
            let clipped = crate::rules_api::briefing_preview_clip(&md, n);
            if clipped.contains("被换词重搜的主题：") {
                assert!(clipped.contains(lines[i + 1]), "截断 n={n} 出现半行: {clipped}");
            }
        }
    }

    // ── 纯函数断言 ──

    fn rows3(v: &[(&str, &str, &str)]) -> Vec<(String, String, String)> {
        v.iter().map(|(a, b, c)| (a.to_string(), b.to_string(), c.to_string())).collect()
    }

    /// 健康度两率：新鲜度看 created_at 或 last_confirmed（后者可救回旧记忆；空串不算）；
    /// 覆盖度只认 asserted/corroborated；claim_status 列全缺（None）→ 覆盖分母 0
    #[test]
    fn briefing_health_rates_numerators_and_denominators() {
        let since = "2026-09-13";
        let s = |v: &str| Some(v.to_string());
        let rows = vec![
            ("2026-12-01T10:00:00".into(), s(""), s("asserted")),          // created 新 → 新鲜
            ("2026-05-25 10:00:00".into(), s("2026-12-10T08:00:00".into()), s("corroborated")), // 靠 last_confirmed 救回
            ("2026-05-25".into(), s(""), s("unverified")),                 // 不新鲜、不覆盖
            ("2026-12-11".into(), None, s("")),                            // 新鲜、不覆盖
            ("2026-05-25".into(), s("2026-09-13".into()), s("asserted")),  // 边界日=新鲜
            ("".into(), None, s("asserted")),                              // 空 created：不新鲜、覆盖
        ];
        assert_eq!(u4_health_rates(&rows, since), (4, 6, 4, 6));
        let no_col = vec![("2026-12-01".to_string(), None, None), ("".to_string(), None, None)];
        assert_eq!(u4_health_rates(&no_col, since), (1, 2, 0, 0), "缺 claim_status 列：覆盖分母 0");
        assert_eq!(u4_health_rates(&[], since), (0, 0, 0, 0), "空输入全 0");
    }

    /// 旧夹具缺 last_confirmed/claim_status 列：不 panic，新鲜度照算、覆盖分母 0
    #[test]
    fn briefing_health_degrades_when_columns_missing() {
        let m = Connection::open_in_memory().unwrap();
        m.execute_batch("CREATE TABLE memories(id TEXT PRIMARY KEY, created_at TEXT, status TEXT);
            INSERT INTO memories VALUES('a','2026-05-25','active'),('b','2026-05-25','archived');").unwrap();
        let fresh = (chrono::Utc::now() - chrono::Duration::hours(1)).to_rfc3339();
        m.execute("UPDATE memories SET created_at=?1 WHERE id='a'", [&fresh]).unwrap();
        let rows = u4_health_rows(&m);
        assert_eq!(rows.len(), 1, "只数活跃记忆: {rows:?}");
        let since = (chrono::Utc::now() - chrono::Duration::days(90)).format("%Y-%m-%d").to_string();
        assert_eq!(u4_health_rates(&rows, &since), (1, 1, 0, 0));
    }

    /// 自动处置行：有=计数 + 最多 2 条抽查样本（target 截 24 字）；无=整行不出
    #[test]
    fn briefing_review_auto_line_present_and_absent_forms() {
        assert_eq!(u4_review_auto_line(&[]), None, "0 行不出");
        let long = "很".repeat(30);
        let rows = rows3(&[
            ("d", "archive_crystal", &long),
            ("c", "keep_newer", "mem_c"),
            ("b", "keep_newer", "mem_b"),
            ("a", "keep_newer", "mem_a"),
        ]);
        let line = u4_review_auto_line(&rows).unwrap();
        assert_eq!(line, format!(
            "- 自动处置：近 7 天 4 条（keep_newer 3 ｜ archive_crystal 1）——请抽查：archive_crystal「{}」；keep_newer「mem_c」\n",
            "很".repeat(24)));
        // 并列按 action 升序
        let rows = rows3(&[("b", "zz", "1"), ("a", "aa", "2")]);
        let line = u4_review_auto_line(&rows).unwrap();
        assert!(line.contains("（aa 1 ｜ zz 1）"), "并列应按 action 升序: {line}");
    }

    /// 带 `auto.` 前缀的 action 渲染时去前缀，并与不带前缀的同名合并计数
    #[test]
    fn briefing_review_auto_line_strips_auto_prefix() {
        let rows = rows3(&[
            ("a", "auto.archive_crystal", "crys_结晶主题"),
            ("b", "auto.keep_newer", "mem_旧的记忆条目"),
            ("c", "keep_newer", "mem_另一条"),
        ]);
        let line = u4_review_auto_line(&rows).unwrap();
        assert!(!line.contains("auto."), "渲染结果不得含 auto. 前缀: {line}");
        assert!(line.contains("（keep_newer 2 ｜ archive_crystal 1）"), "{line}");
        assert!(line.contains("请抽查：archive_crystal「crys_结晶主题」；keep_newer「mem_旧的记忆条目」"), "{line}");
        // 非 auto. 前缀不动
        let l2 = u4_review_auto_line(&rows3(&[("a", "x.archive_crystal", "t")])).unwrap();
        assert!(l2.contains("x.archive_crystal 1"), "{l2}");
    }

    /// 缺口主题：取较早那条查询、计数降序、并列按文本升序、上限 3、主题截 24 字、暂无
    #[test]
    fn briefing_gap_topics_count_order_cap_and_none() {
        let base = chrono::Utc::now();
        let at = |secs_ago: i64| (base - chrono::Duration::seconds(secs_ago)).to_rfc3339();
        let (k, s) = (at(200), at(100));
        let long = "很".repeat(30);
        let rows = vec![
            // 索引重构：alice、bob 各一次（bob 的 b 多了空格 → 归一化后同主题，计 2）
            (k.clone(), "alice".into(), "索引 重构".into()), (s.clone(), "alice".into(), "索引重建".into()),
            (k.clone(), "bob".into(), "索引   重构".into()), (s.clone(), "bob".into(), "索引重建".into()),
            // 熔断事故：1 次；长主题：1 次
            (k.clone(), "c".into(), "熔断 事故".into()), (s.clone(), "c".into(), "熔断 事象".into()),
            (k.clone(), "d".into(), long.clone()), (s.clone(), "d".into(), format!("{}啊", "很".repeat(29))),
            // 不计：超 120 秒 / 无关并行多查 / 不同 user
            (at(0), "e".into(), "无关 主题甲".into()), (at(5000), "e".into(), "无关 主题乙".into()),
            (k.clone(), "f".into(), "Excel 拆表".into()), (s.clone(), "f".into(), "熔断 事故".into()),
            (k.clone(), "g".into(), "孤儿 主题".into()), (s.clone(), "h".into(), "孤儿 主题啊".into()),
        ];
        assert_eq!(u4_gap_topics_line(&rows), format!(
            "被换词重搜的主题：索引重构（2 次） · {}（1 次） · {}（1 次）\n",
            "很".repeat(24), "熔断事故"));
        // a 同时配到多个 b：取时间最早的 b
        let rows = vec![
            (at(1000), "x".into(), "主题甲".into()), (at(950), "x".into(), "主题乙".into()),
            (at(900), "x".into(), "主题甲啊".into())];
        assert_eq!(u4_gap_topics_line(&rows), "被换词重搜的主题：主题甲（1 次）\n");
        // 无命中 / 无查询 / 坏 ts → 暂无
        assert_eq!(u4_gap_topics_line(&[]), "被换词重搜的主题：暂无\n");
        assert_eq!(u4_gap_topics_line(&rows3(&[(&at(60), "x", "Excel 拆表"), (&at(30), "x", "熔断 事故")])),
            "被换词重搜的主题：暂无\n");
        assert_eq!(u4_gap_topics_line(&rows3(&[("bad", "x", "主题")])),
            "被换词重搜的主题：暂无\n");
    }

    /// 共用口径：缺口主题的出现次数之和恒等于 re_search_rate 的分子（同一批输入）
    #[test]
    fn briefing_gap_topics_consistent_with_re_search_rate() {
        let base = chrono::Utc::now();
        let at = |secs_ago: i64| (base - chrono::Duration::seconds(secs_ago)).to_rfc3339();
        let rows = rows3(&[
            (&at(60), "a", "索引 重构"), (&at(30), "a", "索引重建"), (&at(10), "a", "索引 重构啊"),
            (&at(600), "b", "Excel 拆表"), (&at(590), "b", "Excel 拆表"),
            ("bad", "b", "索引 重构"), (&at(0), "c", "任意")]);
        let (re, total) = re_search_rate(&rows).unwrap();
        let line = u4_gap_topics_line(&rows);
        let sum: usize = line.split("（").skip(1).map(|seg| {
            seg.split(' ').next().unwrap().parse::<usize>().unwrap() }).sum();
        assert_eq!((re, total), (2, 6));
        assert_eq!(sum, re, "主题次数之和应等于重搜分子: {line}");
    }

    #[test]
    fn remote_external_entry_exempt_allows_login_and_blocks_init() {
        use axum::http::Method;
        assert!(remote_external_entry_exempt(&Method::GET, "/api/auth/status"));
        assert!(remote_external_entry_exempt(&Method::POST, "/api/auth/login"));
        assert!(remote_external_entry_exempt(&Method::GET, "/ui/"));
        assert!(remote_external_entry_exempt(&Method::GET, REMOTE_PAIR_REDEEM_PATH));
        assert!(!remote_external_entry_exempt(&Method::POST, "/api/auth/init"));
        assert!(!remote_external_entry_exempt(&Method::GET, "/api/stats"));
        assert!(!remote_external_entry_exempt(&Method::POST, "/api/auth/status"));
    }

    #[test]
    fn resolve_content_language_and_ui_locale_helpers() {
        assert_eq!(parse_content_language(""), None);
        assert_eq!(parse_content_language("fr"), None);
        assert_eq!(parse_content_language("auto"), Some(ContentLanguage::Auto));
        assert_eq!(parse_content_language("EN"), Some(ContentLanguage::En));
        assert_eq!(parse_content_language("zh"), Some(ContentLanguage::ZhCn));
        assert_eq!(parse_content_language("zh-CN"), Some(ContentLanguage::ZhCn));
        assert_eq!(parse_content_language("zh_cn"), Some(ContentLanguage::ZhCn));

        assert_eq!(parse_ui_locale(""), None);
        assert_eq!(parse_ui_locale("ja"), None);
        assert_eq!(parse_ui_locale("AUTO"), Some(UiLocale::Auto));
        assert_eq!(parse_ui_locale("en"), Some(UiLocale::En));
        assert_eq!(parse_ui_locale("zh-cn"), Some(UiLocale::ZhCn));
        assert_eq!(parse_ui_locale("zh_CN"), Some(UiLocale::ZhCn));

        assert_eq!(resolve_content_language(Some("en"), Some("zh-CN")), ContentLanguage::En);
        assert_eq!(resolve_content_language(Some(""), Some("zh-CN")), ContentLanguage::ZhCn);
        assert_eq!(resolve_content_language(None, Some("en")), ContentLanguage::En);
        assert_eq!(resolve_content_language(None, None), ContentLanguage::Auto);
        assert_eq!(resolve_content_language(Some("bad"), Some("bad")), ContentLanguage::Auto);

        assert_eq!(resolve_ui_locale(Some("zh"), Some("en")), UiLocale::ZhCn);
        assert_eq!(resolve_ui_locale(Some(""), Some("en")), UiLocale::En);
        assert_eq!(resolve_ui_locale(None, None), UiLocale::Auto);

        let conn = Connection::open_in_memory().unwrap();
        assert_eq!(space_language_of(&conn, "default"), None);
        conn.execute_batch("CREATE TABLE spaces(id TEXT PRIMARY KEY, name TEXT); INSERT INTO spaces VALUES('default', 'Default');").unwrap();
        assert_eq!(space_language_of(&conn, "default"), None);
        conn.execute_batch("ALTER TABLE spaces ADD COLUMN language TEXT NOT NULL DEFAULT '';").unwrap();
        assert_eq!(space_language_of(&conn, "default"), None);
        conn.execute("UPDATE spaces SET language='zh-CN' WHERE id='default'", []).unwrap();
        assert_eq!(space_language_of(&conn, "default"), Some("zh-CN".to_string()));
    }
}
