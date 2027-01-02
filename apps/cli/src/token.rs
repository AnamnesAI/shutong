//! st-cli 令牌管理：token add/list（直读写 tokens.json）+ 令牌解析链（setup 消费）。
//! 自 cli.rs 搬移；T3读写层重写对齐内核 v2：
//! 路径对齐内核 data_file 口径（conn.rs data_root）：ST_HOME 优先 → ../data 缺省
//! （cwd=desktop 仓库形态）；旧 ST_DATA_DIR 孤儿变量已删（全仓 grep 无写方无读者）。
//! 双形态兼容：v2 信封 {"v2":true,"entries":[{"kc":…,"meta":…}]}（内核 secrets_migrate
//! 产物，tokens_materialize 只认 entries）与平铺 map（迁移源形态）。v2 下 add 追加
//! entry——旧实现写顶层键对 v2 机器不可见（签发的令牌必失效）；内核逐请求读盘，
//! 新令牌 materialize 立即可见。
//! kc 引用语义对齐内核 secret_store：CLI 进程可写钥匙串则存 kc: 引用，否则文件留
//! 明文并告警（materialize 对明文 kc 字段原样放行，两种形态内核均可见）。
//! 写路径：tokens.json.lock flock 互斥（读改写全程持锁，alias.rs 队列执行器同款锁）
//! + 唯一 tmp + rename 原子替换 + 0600（内核 auth_merge_save 同纪律）——CLI 间并发
//! add 串行化、内核读者永不读到半截文件。

use serde_json::{json, Value};

use crate::Args;
use crate::i18n::{is_zh, t};
use crate::{die, pretty};

/// 统一数据根解析（与内核 shutong_home::data_paths 同口径）：
/// ST_HOME 优先 → 仓库内 <repo>/data → 仓库外平台安全默认目录。
pub(crate) fn data_root() -> String {
    shutong_home::resolve_data_paths_current()
        .data_root
        .to_string_lossy()
        .into_owned()
}

fn tokens_file() -> std::path::PathBuf {
    std::path::Path::new(&data_root()).join("tokens.json")
}

// ═══ 钥匙串（内核 auth.rs kc_*/secret_store 同语义——CLI 是独立二进制无法引用
// lib 的 auth 模块，此处独立实现，两处行为保持同步）═══

/// 钥匙串可用性（内核 kc_available 同口径）：macOS 且未显式关闭。ST_VAULT=0=无
/// 钥匙串环境；ST_AUTH_MIRROR=0= 隔离域声明（沙箱/单测进程禁碰生产钥匙串——
/// 账户名全机共享，隔离进程写入会覆盖生产条目）。
/// ST_HOME 落系统临时目录（测试形态）=隐式 ST_VAULT=0——黑盒
/// 凭据隔离防护（内核侧同款，见 auth.rs kc_available 注释）。
/// 调用方（kc_put/kc_get）均 cfg(unix) 门控——Windows 目标无调用面，
/// allow(dead_code) 消该侧告警；Unix 告警面不变（本就无此告警）。
#[cfg_attr(not(unix), allow(dead_code))]
fn kc_available() -> bool {
    shutong_home::keychain_mirror_allowed(
        cfg!(target_os = "macos"),
        std::env::var("ST_VAULT").ok().as_deref(),
        std::env::var("ST_AUTH_MIRROR").ok().as_deref(),
        shutong_home::classify_current_st_home_default(),
    )
}

/// 写钥匙串（security CLI -U upsert，内核 kc_put 同款命令面）。
/// 门控：Unix 保持原实现；Windows 无 macOS 钥匙串/security，恒 Err 走
/// 既有文件降级（secret_store 落明文+stderr 告警，与 ST_VAULT=0 环境同路径）
#[cfg(unix)]
fn kc_put(account: &str, value: &str) -> Result<(), String> {
    if !kc_available() {
        return Err(t(
            "Keychain unavailable (non-macOS or isolated ST_HOME)",
            "无钥匙串（非 macOS 或隔离域声明）",
        )
        .into());
    }
    let out = std::process::Command::new("security")
        .args(["add-generic-password", "-U",
            "-s", "com.shutong.desktop", "-a", account, "-w", value])
        .output().map_err(|e| e.to_string())?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let msg = stderr.trim();
        return Err(if is_zh() {
            format!("keychain 写失败: {msg}")
        } else {
            format!("keychain write failed: {msg}")
        });
    }
    Ok(())
}

/// kc_put 的 Windows 形态（无钥匙串，恒 Err → 文件明文降级+告警）
#[cfg(windows)]
fn kc_put(_account: &str, _value: &str) -> Result<(), String> {
    Err(t(
        "No keychain on Windows (tokens.json retains plaintext)",
        "Windows 无钥匙串（tokens.json 保留明文）",
    )
    .into())
}

/// 读钥匙串（内核 kc_get 同款；未命中/无钥匙串环境返回 None）。
/// 门控：Windows 恒 None（kc: 引用解析为空=凭据缺失口径）
#[cfg(unix)]
fn kc_get(account: &str) -> Option<String> {
    if !kc_available() { return None; }
    let out = std::process::Command::new("security")
        .args(["find-generic-password", "-s", "com.shutong.desktop", "-a", account, "-w"])
        .output().ok()?;
    if !out.status.success() { return None; }
    let v = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if v.is_empty() { None } else { Some(v) }
}

/// kc_get 的 Windows 形态（无钥匙串，恒 None）
#[cfg(windows)]
fn kc_get(_account: &str) -> Option<String> {
    None
}

/// kc: 引用解析（内核 secret_resolve 同款）：kc:<account> → 钥匙串值，其余原样
fn secret_resolve(v: &str) -> String {
    match v.strip_prefix("kc:") {
        Some(acc) => kc_get(acc).unwrap_or_default(),
        None => v.to_string(),
    }
}

/// 落文件封装（内核 secret_store 同语义）：能进钥匙串就进（文件留 kc: 引用），
/// 否则文件留明文并告警（内核侧走 log_event，CLI 进程打 stderr）
fn secret_store(field: &str, value: &str) -> String {
    let account = format!("shutong.{field}");
    match kc_put(&account, value) {
        Ok(()) => format!("kc:{account}"),
        Err(e) => {
            if is_zh() {
                eprintln!("⚠️ {field} 无法入钥匙串（tokens.json 保留明文）: {e}");
            } else {
                eprintln!("⚠️ {field} could not be stored in keychain (tokens.json retains plaintext): {e}");
            }
            value.to_string()
        }
    }
}

// ═══ ST_HOME 隔离域判定 + 镜像路径派生（共享纯策略见 crate:shared:home_policy）═══
// 内核、CLI、MCP 三端统一使用 DEFAULT_EXTRA_TEMP_ROOTS + temp_dir 双通道规则。
#[cfg(test)]
pub(crate) fn st_home_isolated_lexical(st_home: Option<&str>, cwd: &std::path::Path,
    temp_root: &std::path::Path) -> bool {
    shutong_home::classify_st_home_default_lexical(st_home, cwd, temp_root)
        .is_isolated()
}

pub(crate) fn st_home_is_isolated() -> bool {
    shutong_home::classify_current_st_home_default().is_isolated()
}

pub(crate) fn cli_token_mirror_path() -> Option<std::path::PathBuf> {
    cli_token_mirror_path_from(
        std::env::var("ST_HOME").ok().as_deref().filter(|s| !s.is_empty()),
        st_home_is_isolated(),
        std::env::var_os("HOME").as_deref())
}

pub(crate) fn cli_token_mirror_path_from(st_home: Option<&str>, isolated: bool,
    home: Option<&std::ffi::OsStr>) -> Option<std::path::PathBuf> {
    let class = if isolated {
        shutong_home::HomeClassification::IsolatedTemp
    } else {
        shutong_home::HomeClassification::ExplicitHome
    };
    shutong_home::cli_token_mirror_path(st_home, class, home)
}

// ═══ ：token doctor-keychain——钥匙串污染只读诊断 ═══
// 背景：多轮隔离环境验证把假令牌写进真实登录钥匙串（k_bb…/k_mast…/
// FAKE_T…）。本命令只读列出 shutong.* 条目并标记「疑似测试假值」，不写不删任何
// 条目——清理须 owner 人工确认后另行执行（红线）。

/// security dump-keychain 属性行取值（纯函数）：`"acct"<blob>="value"` → value
fn doctor_attr_value(line: &str, key: &str) -> Option<String> {
    let pat = format!("\"{key}\"<blob>=\"");
    let start = line.find(&pat)? + pat.len();
    let rest = &line[start..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

/// dump-keychain 块解析（纯函数）：抽取 svce=com.shutong.desktop 条目的账户名
/// （按 keychain:/class: 行分块，去重排序；实测格式见 g1 测试夹具）
pub(crate) fn doctor_parse_accounts(dump: &str) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    let mut acct: Option<String> = None;
    let mut svce_hit = false;
    fn flush(acct: &mut Option<String>, svce_hit: &mut bool, out: &mut Vec<String>) {
        if *svce_hit {
            if let Some(a) = acct.take() {
                if !a.is_empty() && !out.contains(&a) { out.push(a); }
            }
        }
        *acct = None;
        *svce_hit = false;
    }
    for line in dump.lines() {
        let t = line.trim();
        if t.starts_with("keychain:") || t.starts_with("class:") {
            flush(&mut acct, &mut svce_hit, &mut out);
            continue;
        }
        if let Some(v) = doctor_attr_value(t, "acct") { acct = Some(v); }
        if let Some(v) = doctor_attr_value(t, "svce") { svce_hit = v == "com.shutong.desktop"; }
    }
    flush(&mut acct, &mut svce_hit, &mut out);
    out.sort();
    out
}

/// 疑似测试假值判定（纯函数，形态启发自 污染观测表明）：k_/FAKE 前缀或
/// len<30 → Some(原因)。真值形态不误伤：内核 gen_remote_key 43 字符、CLI
/// issue_cli_token st_+36=39、实测 sync 令牌 35 字符、Cloudflare tunnel ≥40——
/// 全部 ≥30（矩阵测试钉死）。启发式只作「疑似」标记，最终以 已确认为准。
pub(crate) fn doctor_suspicion(value: &str) -> Option<&'static str> {
    let t_str = value.trim();
    if t_str.is_empty() {
        return Some(t("empty value (abnormal)", "空值（异常形态）"));
    }
    if t_str.starts_with("k_") {
        return Some(t("k_ prefix (test fixture)", "k_ 前缀（测试造数形态）"));
    }
    if t_str.starts_with("FAKE") {
        return Some(t("FAKE prefix (test fixture)", "FAKE 前缀（测试造数形态）"));
    }
    if t_str.chars().count() < 30 {
        return Some(t(
            "length <30 (real tokens are 35+ chars)",
            "长度 <30（真实令牌 35+ 字符）",
        ));
    }
    None
}

/// 值掩码（纯函数）：只露前 6 字符+总长；≤6 字符过短整体隐藏（安全红线：诊断
/// 输出绝不出现完整凭据）
pub(crate) fn doctor_mask(value: &str) -> String {
    let n = value.chars().count();
    if n <= 6 {
        return if is_zh() {
            format!("（{n} 字符，过短不展示）")
        } else {
            format!("({n} chars, too short to display)")
        };
    }
    let prefix: String = value.chars().take(6).collect();
    if is_zh() {
        format!("{prefix}…（{n} 字符）")
    } else {
        format!("{prefix}... ({n} chars)")
    }
}

/// 有界读取钥匙串值（security find -w；3s 超时借线程——内核 kc_get 同款，
/// securityd 卡顿时按不可读降级而非挂死 CLI）
fn doctor_read_value(account: &str) -> Option<String> {
    let acc = account.to_string();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let out = std::process::Command::new("security")
            .args(["find-generic-password", "-s", "com.shutong.desktop", "-a", &acc, "-w"])
            .output();
        let _ = tx.send(out.ok().filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()));
    });
    match rx.recv_timeout(std::time::Duration::from_secs(3)) {
        Ok(v) => v.filter(|s| !s.is_empty()),
        Err(_) => None, // 3s 未归（securityd 卡顿/ACL 弹窗挂起）按不可读处理
    }
}

/// token doctor-keychain：只读列出 shutong.* 钥匙串条目 + 疑似测试假值标记。
/// 纯只读诊断：dump-keychain 不带 -g（只出属性不出密码），逐条 find -w 读值也仅
/// 用于形态判定且输出经掩码——本命令不写/不删任何条目。
fn doctor_keychain_cmd() {
    if !cfg!(target_os = "macos") {
        die(t(
            "doctor-keychain is only available on macOS (login keychain)",
            "doctor-keychain 仅 macOS（登录钥匙串）可用",
        ));
    }
    let dump = match std::process::Command::new("security").arg("dump-keychain").output() {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).into_owned(),
        _ => die(t(
            "security dump-keychain failed — cannot enumerate keychain attributes read-only",
            "security dump-keychain 执行失败——无法只读枚举钥匙串属性",
        )),
    };
    let accounts = doctor_parse_accounts(&dump);
    if accounts.is_empty() {
        println!(
            "{}",
            t(
                "No shutong entries found in keychain (service com.shutong.desktop)",
                "钥匙串中未发现 shutong 条目（服务 com.shutong.desktop）",
            )
        );
        return;
    }
    if is_zh() {
        println!(
            "shutong 钥匙串条目（服务 com.shutong.desktop，共 {} 个）——只读诊断，不写不删：\n",
            accounts.len()
        );
    } else {
        println!(
            "shutong keychain entries (service com.shutong.desktop, {} total) — read-only diagnostic:\n",
            accounts.len()
        );
    }
    let mut suspect = 0usize;
    for acc in &accounts {
        match doctor_read_value(acc) {
            Some(v) => {
                let flag = match doctor_suspicion(&v) {
                    Some(r) => {
                        suspect += 1;
                        if is_zh() {
                            format!("⚠️ 疑似测试假值（{r}）")
                        } else {
                            format!("⚠️ Suspected test fixture ({r})")
                        }
                    }
                    None => t("normal", "正常形态").to_string(),
                };
                if is_zh() {
                    println!("  {:<28} 值 {}  {flag}", acc, doctor_mask(&v));
                } else {
                    println!("  {:<28} value {}  {flag}", acc, doctor_mask(&v));
                }
            }
            None => {
                if is_zh() {
                    println!("  {:<28} 值不可读（ACL 拒绝/3s 超时）——无法判定", acc);
                } else {
                    println!("  {:<28} value unreadable (ACL denied / 3s timeout) — cannot classify", acc);
                }
            }
        }
    }
    if is_zh() {
        println!("\n共 {} 个条目，其中 {suspect} 个疑似测试假值。", accounts.len());
    } else {
        println!("\nTotal {} entries, {suspect} suspected test fixtures.", accounts.len());
    }
    if suspect > 0 {
        if is_zh() {
            println!("清理须 owner 逐条人工确认后执行（本命令绝不自动删，误删真实凭据=生产事故）：");
            println!("  security delete-generic-password -s com.shutong.desktop -a <账户名>");
            println!("（后续黑盒测试请先 source scripts/blackbox_env.sh——隔离环境标准化，不再产生新污染）");
        } else {
            println!("Cleanup must be confirmed manually item by item by the owner (never auto-deleted):");
            println!("  security delete-generic-password -s com.shutong.desktop -a <account>");
            println!("(For future black-box tests, run `source scripts/blackbox_env.sh` first to isolate env)");
        }
    }
}

// ═══ tokens.json 双形态读写 ═══

/// tokens.json 形态。v2 判定见 is_v2_envelope。
enum TokensForm {
    /// v2 信封：entries 数组，每项 {"kc": kc:引用或明文, "meta": {user,role,created[,spaces]}}
    V2 { entries: Vec<Value> },
    /// 平铺 map（{token: ent}；内核启动迁移的源形态，无钥匙串机器长期停留）
    Flat(Value),
}

/// v2 信封判定收紧——v2==true 且 entries 为数组才算信封。原「有 "v2" 键
/// 即信封」在平铺文件被手工/外部工具写入字面 "v2" 键（如 false）时误判，token add
/// 随后落 v2 新基线把全部平铺令牌静默销毁。与内核 auth.rs 同口径双侧同步。
fn is_v2_envelope(v: &Value) -> bool {
    v["v2"] == json!(true) && v["entries"].is_array()
}

/// 解析（纯函数）：空串/非对象（含损坏文件）按空平铺处理——add 时落 v2 新基线
fn parse_tokens(raw: &str) -> TokensForm {
    let v: Value = serde_json::from_str(raw).unwrap_or(json!({}));
    if is_v2_envelope(&v) {
        TokensForm::V2 { entries: v["entries"].as_array().cloned().unwrap_or_default() }
    } else if v.is_object() {
        TokensForm::Flat(v)
    } else {
        TokensForm::Flat(json!({}))
    }
}

/// v2 信封序列化（内核 secrets_migrate 同款 pretty 排版）
fn v2_envelope(entries: &[Value]) -> Value {
    json!({"v2": true, "entries": entries})
}

/// add 的 v2 追加（纯函数）：新 entry = {"kc": <引用或明文>, "meta": ent}
fn v2_with_entry(entries: &[Value], kc: &str, meta: &Value) -> Value {
    let mut es = entries.to_vec();
    es.push(json!({"kc": kc, "meta": meta}));
    v2_envelope(&es)
}

/// 新 entry 的钥匙串账户序号：现有 kc:shutong.sync.N 取最大 N+1（内核迁移按
/// entries 顺序命名 sync.0..N——追加取新号，防覆盖既有条目）；无既有引用从 0 起
fn next_sync_idx(entries: &[Value]) -> u32 {
    entries.iter().filter_map(|e| e["kc"].as_str())
        .filter_map(|kc| kc.strip_prefix("kc:shutong.sync."))
        .filter_map(|n| n.parse::<u32>().ok())
        .max().map_or(0, |n| n.saturating_add(1))
}

/// 凭据面掩码：kc: 引用显示账户名（引用本身非机密，真值在钥匙串）；明文令牌只露前 12 字符
fn mask_kc(kc: &str) -> String {
    if let Some(acc) = kc.strip_prefix("kc:") {
        format!("kc:{acc}")
    } else if kc.chars().count() > 12 {
        format!("{}…", kc.chars().take(12).collect::<String>())
    } else {
        kc.to_string()
    }
}

/// CLI 签发令牌生成器（纯函数）——真带 st_ 前缀，
/// 与 token 命令帮助文案「内核访问令牌（st_ 前缀）」对齐。前缀保证首字符恒为字母
/// 's'，永不以 '-' 开头——--key/--token 类旗标传参不会把令牌首字符吞成旗标（实测
/// 「少了一位」异常场景是 43 位裸 base64url 串可 '-' 开头，源自内核 gen_remote_key
/// 机器令牌域，非本生成器）。校验侧不动：存量无前缀令牌继续有效（只改生成不改校验）。
fn issue_cli_token(buf: &[u8; 18]) -> String {
    format!("st_{}", buf.iter().map(|b| format!("{b:02x}")).collect::<String>())
}

/// 原子落盘：唯一 tmp（pid 防并发互踩）→ 0600 创建（凭据文件纪律）→ rename 原子替换。
/// 调用方持锁（lock_tokens）后调用；rename 保证内核读者（逐请求读盘）永不读半截。
/// tmp 以 create_new+0600 创建——旧实现 fs:write 先按默认 umask
/// （0644）落盘再 chmod，凭据内容存在半程窗口；残留 tmp（前次进程崩溃）先清再建保持幂等。
fn save_tokens(path: &std::path::Path, v: &Value) -> Result<(), String> {
    let tmp = std::path::PathBuf::from(format!("{}.tmp.{}", path.display(), std::process::id()));
    let data = pretty(v);
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        if tmp.exists() { let _ = std::fs::remove_file(&tmp); }
        let mut f = std::fs::OpenOptions::new().create_new(true).write(true).mode(0o600)
            .open(&tmp).map_err(|e| format!("写 {:?} 失败: {e}", tmp))?;
        f.write_all(data.as_bytes()).map_err(|e| format!("写 {:?} 失败: {e}", tmp))?;
    }
    #[cfg(not(unix))]
    {
        std::fs::write(&tmp, &data).map_err(|e| format!("写 {:?} 失败: {e}", tmp))?;
    }
    std::fs::rename(&tmp, path).map_err(|e| format!("原子替换 {path:?} 失败: {e}"))
}

/// tokens.json.lock flock 排它锁（alias.rs 队列执行器同款 extern 声明）；
/// 读改写全程持有，drop 自动释放。占用方 5s 未释放则告警放行（rename 原子性兜底，
/// 最坏丢一次并发追加——远好过挂死 CLI）。
fn lock_tokens(path: &std::path::Path) -> Option<std::fs::File> {
    #[cfg(unix)]
    {
        extern "C" { fn flock(fd: i32, op: i32) -> i32; }
        use std::os::unix::io::AsRawFd;
        const LOCK_EX: i32 = 2;
        const LOCK_NB: i32 = 4;
        let lock_path = std::path::PathBuf::from(format!("{}.lock", path.display()));
        let f = std::fs::OpenOptions::new().create(true).write(true).truncate(false)
            .open(&lock_path).ok()?;
        for _ in 0..50 {
            if unsafe { flock(f.as_raw_fd(), LOCK_EX | LOCK_NB) } == 0 {
                return Some(f);
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        eprintln!(
            "{}",
            t(
                "⚠️ tokens.json lock held >5s, proceeding with unlocked write (atomic rename fallback)",
                "⚠️ tokens.json 锁占用超 5s，继续无锁写入（rename 原子性兜底）",
            )
        );
        Some(f)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        None
    }
    // Windows 等价锁——LockFileEx 独占+立即失败（alias.rs queue_runner_loop
    // 同款 FFI；CLI 与 lib 不共享模块，就地复制零新依赖）。持锁语义同 flock：句柄
    // 存活期间独占，drop/进程退出自动释放；超时告警放行的兜底口径与 Unix 分支一致
    #[cfg(windows)]
    {
        use std::ffi::c_void;
        use std::os::windows::io::AsRawHandle;
        #[repr(C)]
        struct Overlapped { internal: usize, internal_high: usize,
            offset: u32, offset_high: u32, h_event: usize }
        extern "system" {
            fn LockFileEx(h: *mut c_void, flags: u32, reserved: u32,
                len_low: u32, len_high: u32, ov: *mut Overlapped) -> i32;
        }
        const LOCKFILE_FAIL_IMMEDIATELY: u32 = 0x1;
        const LOCKFILE_EXCLUSIVE_LOCK: u32 = 0x2;
        let try_lock = |f: &std::fs::File| {
            let mut ov = Overlapped { internal: 0, internal_high: 0,
                offset: 0, offset_high: 0, h_event: 0 };
            unsafe {
                LockFileEx(f.as_raw_handle(),
                    LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
                    0, !0u32, !0u32, &mut ov) != 0
            }
        };
        let lock_path = std::path::PathBuf::from(format!("{}.lock", path.display()));
        let f = std::fs::OpenOptions::new().create(true).write(true).truncate(false)
            .open(&lock_path).ok()?;
        for _ in 0..50 {
            if try_lock(&f) {
                return Some(f);
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        eprintln!(
            "{}",
            t(
                "⚠️ tokens.json lock held >5s, proceeding with unlocked write (atomic rename fallback)",
                "⚠️ tokens.json 锁占用超 5s，继续无锁写入（rename 原子性兜底）",
            )
        );
        Some(f)
    }
}

/// token add/list：生产线本机命令，直读写 tokens.json（双形态）
pub(crate) fn token_cmd(a: &Args) {
    // 远程薄客户端形态守卫——本命令只触本机 tokens.json，远端内核永远
    // 看不到新增令牌（后续必 401），list 则把「本机无凭据」误报成「0 个令牌」
    if crate::client::remote_client_mode() {
        die(t(
            "Token management must run on the Shutong host (current mode is remote thin-client; local tokens are not recognized by the remote kernel) — run on the host or use Shutong App Settings -> Root Account & Credentials",
            "token 管理须在书童主机端执行（当前为远程薄客户端形态，本机令牌对远端内核无效）——请在主机上运行，或用书童 App 设置→root 账号与凭据",
        ));
    }
    let path = tokens_file();
    match a.pos(0) {
        "add" => {
            let user = a.pos(1);
            if user.is_empty() {
                die(t(
                    "Usage: st-cli token add <username> [--admin|--viewer] [--spaces sp_a,default]",
                    "用法: st-cli token add <用户名> [--admin|--viewer] [--spaces sp_a,default]",
                ));
            }
            let mut buf = [0u8; 18];
            // 原裸读 /dev/urandom 改 getrandom 跨平台（失败仍 die，语义同）
            getrandom::fill(&mut buf).unwrap_or_else(|e| {
                die(&if is_zh() {
                    format!("随机数失败: {e}")
                } else {
                    format!("RNG failed: {e}")
                })
            });
            // 生成统一走 issue_cli_token（st_ 前缀不变式，测试钉死）
            let tok = issue_cli_token(&buf);
            let role = if a.flag("admin") { "admin" }
                else if a.flag("viewer") { "viewer" } else { "member" };
            // 空间级令牌：显式 spaces 列表；未声明时 admin=全空间，其余角色仅 default
            let mut ent = json!({"user": user, "role": role,
                "created": chrono::Local::now().format("%Y-%m-%d").to_string()});
            if let Some(list) = a.opt("spaces") {
                let spaces: Vec<&str> = list.split(',').map(str::trim)
                    .filter(|s| !s.is_empty()).collect();
                if spaces.is_empty() {
                    die(t(
                        "--spaces format: sp_a,default (comma-separated)",
                        "--spaces 格式: sp_a,default（逗号分隔）",
                    ));
                }
                ent["spaces"] = json!(spaces);
            }
            // 读改写全程持锁。v2 信封追加 entry（materialize 只认 entries，旧实现
            // 顶层键写入内核永不可见）；平铺形态保持原样顶层追加（内核迁移源形态不动）
            let _lock = lock_tokens(&path);
            let form = parse_tokens(&std::fs::read_to_string(&path).unwrap_or_default());
            let out = match form {
                TokensForm::V2 { entries } => {
                    let field = format!("sync.{}", next_sync_idx(&entries));
                    v2_with_entry(&entries, &secret_store(&field, &tok), &ent)
                }
                TokensForm::Flat(mut m) => { m[&tok] = ent; m }
            };
            save_tokens(&path, &out).unwrap_or_else(|e| die(&e));
            if is_zh() {
                println!("已创建 {role} 令牌：{user}\n{tok}");
            } else {
                println!("Created {role} token for {user}:\n{tok}");
            }
        }
        "list" => {
            let form = parse_tokens(&std::fs::read_to_string(&path).unwrap_or_default());
            // 统一 (凭据掩码, meta) 视图：v2 取 entries 的 kc/meta；平铺取 (token, ent)
            let rows: Vec<(String, &Value)> = match &form {
                TokensForm::V2 { entries } => entries.iter()
                    .map(|e| (mask_kc(e["kc"].as_str().unwrap_or("")), &e["meta"])).collect(),
                TokensForm::Flat(m) => m.as_object().map(|o| o.iter()
                    .map(|(t, ent)| (mask_kc(t), ent)).collect()).unwrap_or_default(),
            };
            for (tok_mask, v) in &rows {
                let spaces = v["spaces"].as_array().map(|a| a.iter()
                    .filter_map(|s| s.as_str()).collect::<Vec<_>>().join(","))
                    .unwrap_or_else(|| if v["role"] == "admin" { t("(all spaces)", "（全空间）").into() } else { "default".into() });
                if is_zh() {
                    println!("{}  {}  ({})  空间: {}",
                        tok_mask, v["user"].as_str().unwrap_or(""), v["role"].as_str().unwrap_or(""), spaces);
                } else {
                    println!("{}  {}  ({})  spaces: {}",
                        tok_mask, v["user"].as_str().unwrap_or(""), v["role"].as_str().unwrap_or(""), spaces);
                }
            }
            if is_zh() {
                println!("共 {} 个令牌（{}）", rows.len(), path.display());
            } else {
                println!("Total {} token(s) ({})", rows.len(), path.display());
            }
        }
        // 钥匙串污染只读诊断（黑盒凭据污染善后层）——只列不删，
        // 清理须 owner 人工确认；详见 doctor_keychain_cmd 注释
        "doctor-keychain" => doctor_keychain_cmd(),
        _ => die(t(
            "Usage: st-cli token add|list|doctor-keychain",
            "用法: st-cli token add|list|doctor-keychain",
        )),
    }
}

/// 令牌解析链（与内核 data_root 同口径）：ST_HOME/tokens.json → ../data/tokens.json。
/// v2 信封取首个可解析 entry 的 kc（kc: 引用经钥匙串取真值，无钥匙串/未命中则跳过
/// 该条；旧实现取顶层首键，v2 文件上会返回 "v2"/"entries" 垃圾值）；平铺取首键。
pub(crate) fn first_local_token() -> String {
    let candidates = [
        std::env::var("ST_HOME").ok().map(|h| format!("{h}/tokens.json")),
        Some("../data/tokens.json".to_string()),
    ];
    for path in candidates.into_iter().flatten() {
        let Ok(text) = std::fs::read_to_string(&path) else { continue };
        match parse_tokens(&text) {
            TokensForm::V2 { entries } => {
                for e in &entries {
                    if let Some(k) = e["kc"].as_str() {
                        let tok = secret_resolve(k);
                        if !tok.is_empty() { return tok; }
                    }
                }
            }
            TokensForm::Flat(m) => {
                if let Some(k) = m.as_object().and_then(|o| o.keys().next().cloned()) {
                    if !k.is_empty() { return k; }
                }
            }
        }
    }
    String::new()
}

// ═══ 单测：v2 读写/追加/双形态兼容（纯单测——不触真实钥匙串：secret_store/kc_*
// 不可达，kc 一律明文形态；materialize_emul 为内核 auth.rs tokens_materialize 的
// 明文分支镜像，验证「CLI 写出的文件内核侧立即可见」）═══
#[cfg(test)]
mod t3_tests {
    use super::*;

    /// 临时目录（自建自清，无 tempfile 依赖）
    fn tmp_dir(tag: &str) -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(0);
        let d = std::env::temp_dir()
            .join(format!("st-cli-t3-{}-{tag}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// 内核 tokens_materialize 明文分支镜像（auth.rs:254-268）：kc 非 kc: 前缀原样
    /// 即令牌；kc: 引用按不可见处理（=内核在 ST_VAULT=0/钥匙串未命中场景的行为）。
    /// 测试内不调 secret_resolve——杜绝任何环境变量形态下触真实钥匙串。
    fn materialize_emul(v: &Value) -> Value {
        if !is_v2_envelope(v) { return v.clone(); } // 与内核收紧后同口径（评审 B-I9）
        let mut out = json!({});
        for e in v["entries"].as_array().unwrap_or(&vec![]).iter() {
            if let Some(kc) = e["kc"].as_str() {
                let tok = if kc.starts_with("kc:") { String::new() } else { kc.to_string() };
                if !tok.is_empty() { out[&tok] = e["meta"].clone(); }
            }
        }
        out
    }

    #[test]
    fn t3_flat_with_stray_v2_key_not_envelope() {
        // 回归：平铺文件混入字面 "v2" 键（如手工写 false）不得被判信封——
        // 否则 token add 落 v2 新基线，全部平铺令牌静默销毁
        let stray = r#"{"st_aaa":{"user":"a","role":"member"},"v2":false}"#;
        match parse_tokens(stray) {
            TokensForm::Flat(m) => assert!(m.get("st_aaa").is_some(), "平铺令牌必须保留"),
            TokensForm::V2 { .. } => panic!("字面 v2 键不得判信封"),
        }
        // 真 v2 键但 entries 缺失/非数组 → 同样不判信封（保守回平铺视图）
        assert!(!is_v2_envelope(&json!({"v2": true})));
        assert!(!is_v2_envelope(&json!({"v2": true, "entries": "x"})));
        assert!(is_v2_envelope(&json!({"v2": true, "entries": []})));
    }

    #[test]
    fn t3_parse_dual_form() {
        // v2 信封（内核 secrets_migrate 产物形态）
        let v2 = r#"{"v2":true,"entries":[{"kc":"kc:shutong.sync.0","meta":{"user":"a","role":"admin","created":"2026-09-01"}},{"kc":"st_plain","meta":{"user":"b","role":"viewer","created":"2026-09-02"}}]}"#;
        match parse_tokens(v2) {
            TokensForm::V2 { entries } => assert_eq!(entries.len(), 2),
            TokensForm::Flat(_) => panic!("v2 信封应解析为 V2"),
        }
        // 平铺 map（迁移源形态）
        match parse_tokens(r#"{"st_x1":{"user":"a","role":"member","created":"2026-09-01"}}"#) {
            TokensForm::Flat(m) => assert_eq!(m.as_object().map(|o| o.len()), Some(1)),
            TokensForm::V2 { .. } => panic!("平铺应解析为 Flat"),
        }
        // 空/损坏 → 空平铺（add 落 v2 新基线）
        for raw in ["", "not json", "[1,2]"] {
            match parse_tokens(raw) {
                TokensForm::Flat(m) => assert!(m.as_object().unwrap().is_empty(), "{raw} 应空平铺"),
                TokensForm::V2 { .. } => panic!("{raw} 应空平铺"),
            }
        }
    }

    #[test]
    fn t3_v2_append_then_materialize_sees_new_token() {
        // v2 机器上 add：追加明文 entry（沙箱/无钥匙串形态）→ 落盘 → 内核 materialize
        // 视角（明文分支）新令牌可见—— 修直主断言
        let entries = vec![json!({"kc": "kc:shutong.sync.0", "meta": {"user": "old", "role": "member", "created": "2026-09-01"}})];
        let meta = json!({"user": "testuser", "role": "admin", "created": "2026-10-11"});
        let out = v2_with_entry(&entries, "st_new1234567890abcdef", &meta);
        // 信封形态与内核迁移产物逐键一致（不夹带顶层令牌键）
        let keys: Vec<&String> = out.as_object().unwrap().keys().collect();
        assert_eq!(keys.len(), 2);
        assert!(out.get("v2").is_some() && out.get("entries").is_some());
        let dir = tmp_dir("v2append");
        let path = dir.join("tokens.json");
        save_tokens(&path, &out).unwrap();
        // 落盘回读 round trip
        let re = parse_tokens(&std::fs::read_to_string(&path).unwrap());
        let TokensForm::V2 { entries: es } = re else { panic!("落盘后仍应 v2") };
        assert_eq!(es.len(), 2);
        assert_eq!(es[1]["kc"], "st_new1234567890abcdef");
        // 内核 materialize 明文分支：新令牌 → meta 可见；kc: 旧条目不可见（无钥匙串）
        let m = materialize_emul(&out);
        assert!(m["st_new1234567890abcdef"].is_object());
        assert_eq!(m["st_new1234567890abcdef"]["user"], "testuser");
        assert_eq!(m["st_new1234567890abcdef"]["role"], "admin");
        assert!(m.get("kc:shutong.sync.0").is_none());
        assert_eq!(m.as_object().unwrap().len(), 1);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn t3_flat_form_preserved_on_append() {
        // 平铺机器上 add：顶层追加、形态保持平铺（内核 materialize 平铺原样放行）
        let dir = tmp_dir("flatappend");
        let path = dir.join("tokens.json");
        save_tokens(&path, &json!({"st_old1": {"user": "a", "role": "member", "created": "2026-09-01"}})).unwrap();
        let TokensForm::Flat(mut m) = parse_tokens(&std::fs::read_to_string(&path).unwrap()) else {
            panic!("平铺应解析为 Flat")
        };
        m["st_new2"] = json!({"user": "b", "role": "admin", "created": "2026-10-11"});
        save_tokens(&path, &m).unwrap();
        match parse_tokens(&std::fs::read_to_string(&path).unwrap()) {
            TokensForm::Flat(m2) => {
                assert_eq!(m2.as_object().unwrap().len(), 2);
                let mm = materialize_emul(&m2);
                assert!(mm["st_old1"].is_object() && mm["st_new2"].is_object());
            }
            TokensForm::V2 { .. } => panic!("平铺追加后不应变 v2"),
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn t3_next_sync_idx_no_keychain_touch() {
        // 纯序号推导：最大 N+1；跳过明文 kc 与异名账户；空从 0 起
        let es = vec![
            json!({"kc": "kc:shutong.sync.0", "meta": {}}),
            json!({"kc": "kc:shutong.sync.7", "meta": {}}),
            json!({"kc": "st_plain", "meta": {}}),
            json!({"kc": "kc:shutong.other.9", "meta": {}}),
        ];
        assert_eq!(next_sync_idx(&es), 8);
        assert_eq!(next_sync_idx(&[]), 0);
        assert_eq!(next_sync_idx(&[json!({"kc": "st_plain", "meta": {}})]), 0);
    }

    #[test]
    fn t3_mask_kc() {
        // kc 引用露账户名（非机密）；明文令牌截 12 字符；短值原样
        assert_eq!(mask_kc("kc:shutong.sync.3"), "kc:shutong.sync.3");
        assert_eq!(mask_kc("st_abcdef1234567890"), "st_abcdef123…");
        assert_eq!(mask_kc("short"), "short");
        assert_eq!(mask_kc(""), "");
    }

    /// save_tokens 落盘即 0600（tmp create_new+mode，无默认权限
    /// 半程窗口），且重复写幂等、残留 tmp 不阻断
    #[test]
    #[cfg(unix)]
    fn t5_save_tokens_file_mode_0600() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tmp_dir("mode0600");
        let path = dir.join("tokens.json");
        save_tokens(&path, &v2_envelope(&[])).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600,
            "凭据文件权限须 0600（创建即收紧，非事后 chmod）");
        // 幂等重写：已 0600 文件再写，权限与内容保持
        save_tokens(&path, &v2_envelope(&[json!({"kc": "st_x", "meta": {"user": "u"}})])).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        match parse_tokens(&std::fs::read_to_string(&path).unwrap()) {
            TokensForm::V2 { entries } => assert_eq!(entries.len(), 1),
            TokensForm::Flat(_) => panic!("落盘后仍应 v2"),
        }
        // 残留 tmp（模拟前次崩溃）不阻断下次写
        let stale = dir.join(format!("tokens.json.tmp.{}", std::process::id()));
        std::fs::write(&stale, "stale").unwrap();
        save_tokens(&path, &v2_envelope(&[])).unwrap();
        assert!(!stale.exists(), "残留 tmp 应被清理重建");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Windows 等价面：0600 权限位断言系 Unix 模型（Windows 为 ACL，std 无
    /// 跨平台收紧 API，无法等价断言）→ 权限位显式 skip；落盘内容/v2 形态/幂等重写/
    /// 残留 tmp 清理无平台性，等价保留（save_tokens Windows 分支=fs:write 语义）
    #[test]
    #[cfg(windows)]
    fn t5_save_tokens_file_mode_0600() {
        let dir = tmp_dir("mode0600w");
        let path = dir.join("tokens.json");
        save_tokens(&path, &v2_envelope(&[])).unwrap();
        assert!(std::fs::metadata(&path).unwrap().is_file(), "凭据文件已落盘");
        // 幂等重写：内容更新且保持 v2 形态
        save_tokens(&path, &v2_envelope(&[json!({"kc": "st_x", "meta": {"user": "u"}})])).unwrap();
        match parse_tokens(&std::fs::read_to_string(&path).unwrap()) {
            TokensForm::V2 { entries } => assert_eq!(entries.len(), 1),
            TokensForm::Flat(_) => panic!("落盘后仍应 v2"),
        }
        // 残留 tmp（模拟前次崩溃）不阻断下次写（fs:write 覆盖创建，rename 后 tmp 消失）
        let stale = dir.join(format!("tokens.json.tmp.{}", std::process::id()));
        std::fs::write(&stale, "stale").unwrap();
        save_tokens(&path, &v2_envelope(&[])).unwrap();
        assert!(!stale.exists(), "残留 tmp 应被清理重建");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn t3_concurrent_add_serialize_via_lock() {
        // 同目录两次「持锁读改写」串行无丢失（模拟两进程 add 交错；flock 进程内
        // 重入同 fd 语义不适用，此处验证锁文件创建+持锁写+锁文件清理路径不炸）
        let dir = tmp_dir("lockpath");
        let path = dir.join("tokens.json");
        save_tokens(&path, &v2_envelope(&[])).unwrap();
        let _l1 = lock_tokens(&path);
        let out = v2_with_entry(&parse_tokens(&std::fs::read_to_string(&path).unwrap())
            .v2_entries(), "st_t1", &json!({"user": "u1", "role": "member", "created": "2026-10-11"}));
        save_tokens(&path, &out).unwrap();
        drop(_l1);
        let _l2 = lock_tokens(&path); // 前锁已释放，应立即可获
        let out2 = v2_with_entry(&parse_tokens(&std::fs::read_to_string(&path).unwrap())
            .v2_entries(), "st_t2", &json!({"user": "u2", "role": "member", "created": "2026-10-11"}));
        save_tokens(&path, &out2).unwrap();
        assert_eq!(materialize_emul(&out2).as_object().unwrap().len(), 2);
        assert!(path.with_file_name("tokens.json.lock").exists(), "锁文件在 tokens.json 侧");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 测试辅助：取 V2 entries（仅测试用）
    impl TokensForm {
        fn v2_entries(&self) -> Vec<Value> {
            match self {
                TokensForm::V2 { entries } => entries.clone(),
                TokensForm::Flat(_) => vec![],
            }
        }
    }

    // ═══ 令牌生成器不变式 ═══
    // 边界情况：43 位裸 base64url 串可 '-' 开头，--key/--token 类旗标
    // 传参时首 '-' 被吞成旗标（「少了一位」）。该形态源自内核 gen_remote_key（机器
    // cli_token/session/remote 域，见交付报告遗留），非本生成器；本测钉死 CLI 签发
    // 面永不回退到无前缀/可 '-' 开头形态：st_ 前缀（与帮助文案对齐）+ 前缀后小写 hex。

    #[test]
    fn s5_token_generator_prefix_and_first_char() {
        // 边界值确定性：全 0 / 全 ff
        assert_eq!(issue_cli_token(&[0u8; 18]), format!("st_{}", "00".repeat(18)));
        assert_eq!(issue_cli_token(&[0xff; 18]), format!("st_{}", "ff".repeat(18)));
        // 混合字节：不变式全量断言
        let mut b = [0u8; 18];
        for (i, v) in b.iter_mut().enumerate() { *v = (i * 17 % 256) as u8; }
        let tok = issue_cli_token(&b);
        assert!(tok.starts_with("st_"), "令牌必须带 st_ 前缀（帮助文案同口径）: {tok}");
        assert_eq!(tok.len(), 3 + 36, "st_ + 18 字节小写 hex = 39 字符");
        assert!(!tok.starts_with('-'), "首字符不得为 '-'（旗标传参会吞首字符）: {tok}");
        assert!(tok.chars().nth(0) == Some('s') && tok.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'),
            "字符集限定 [a-z0-9_]（hex 无大写无符号）: {tok}");
        // 不同输入不碰撞（确定性映射的单射性抽样）
        assert_ne!(issue_cli_token(&[0u8; 18]), issue_cli_token(&[1u8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]));
    }
}

// ═══ G1CLI 侧测试：隔离判定/镜像派生矩阵 + doctor 纯函数 ═══
// bin 侧无 ST_HOME_TEST_LOCK（lib 测试串行纪律件），全部走纯函数矩阵——env 耦合面
// 已收窄到 st_home_is_isolated/cli_token_mirror_path 两个包装函数（内核侧同逻辑的
// 行为级红灯/绿灯由 lib g1_blackbox_isolation_tests 覆盖）。
#[cfg(test)]
mod g1_cli_isolation_tests {
    use super::*;

    /// 判定矩阵（与内核 auth.rs g1_isolated_lexical_matrix 同口径双份锚）：
    /// 未设/空=生产；临时目录下（含相对路径经 cwd 解析）=隔离；仓库 data/打包壳
    /// App Support=生产（规范「≠缺省解析值」的收窄，理由见函数注释）
    #[test]
    fn g1_cli_isolated_lexical_matrix() {
        let tmp = std::path::Path::new("/var/folders/xx/T");
        let cwd = std::path::Path::new("/Users/someone/work");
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
        // 统一规则：CLI 与内核一致识别 POSIX 临时根，同时按路径组件边界防前缀误判
        for root in ["/tmp", "/private/tmp", "/var/tmp", "/private/var/tmp"] {
            assert!(st_home_isolated_lexical(Some(&format!("{root}/st-cli-iso")), cwd, tmp),
                "CLI 须识别 {root} 为隔离域");
        }
        assert!(!st_home_isolated_lexical(Some("/tmp-other/st-cli"), cwd, tmp),
            "前缀相似目录不得误判隔离");
    }

    /// 镜像路径派生矩阵 + 默认部署形态逐字节锚（与内核同口径）：生产恒
    /// $HOME/.shutong/cli_token（st-cli/钩子无 ST_HOME 发现链不动）；隔离域
    /// $ST_HOME/.cli_token.mirror（绝不指向 $HOME——黑盒取令牌不误读生产镜像）
    #[test]
    fn g1_cli_mirror_path_matrix_and_production_anchor() {
        for (st_home, isolated) in [
            (None as Option<&str>, false),
            (Some("/Users/someone/work/data"), false),
            (Some("/Users/someone/Library/Application Support/com.shutong.desktop/data"), false),
        ] {
            assert_eq!(cli_token_mirror_path_from(st_home, isolated,
                    Some(std::ffi::OsStr::new("/Users/someone"))),
                Some(std::path::PathBuf::from("/Users/someone/.shutong/cli_token")),
                "生产形态镜像路径逐字节不变（st_home={st_home:?}）");
        }
        assert_eq!(cli_token_mirror_path_from(Some("/var/folders/xx/T/st-bb"), true,
                Some(std::ffi::OsStr::new("/Users/someone"))),
            Some(std::path::PathBuf::from("/var/folders/xx/T/st-bb/.cli_token.mirror")),
            "隔离域镜像须落 ST_HOME 内");
        assert_eq!(cli_token_mirror_path_from(None, true, None), None,
            "隔离位但 ST_HOME 缺失=无镜像（不回退 $HOME）");
    }

    /// dump-keychain 解析（实测格式夹具）：shutong 条目全抽、异服务不混、
    /// 块边界（keychain:/class: 行）正确切分、去重
    #[test]
    fn g1_doctor_parse_accounts_from_dump() {
        // 合成钥匙串属性，覆盖跨服务过滤和重复账户。
        let dump = r#"keychain: "/Users/x/Library/Keychains/login.keychain-db"
version: 512
class: "genp"
attributes:
    0x00000007 <blob>="com.shutong.desktop"
    "acct"<blob>="shutong.cli_token"
    "svce"<blob>="com.shutong.desktop"
class: "genp"
attributes:
    "acct"<blob>="otherapp Safe Storage"
    "svce"<blob>="otherapp Safe Storage"
keychain: "/Users/x/Library/Keychains/login.keychain-db"
version: 512
class: "genp"
attributes:
    "acct"<blob>="shutong.user.alice"
    "crtr"<uint32>=<NULL>
    "svce"<blob>="com.shutong.desktop"
class: "genp"
attributes:
    "acct"<blob>="shutong.user.bot_demo"
    "svce"<blob>="com.someother.app"
"#;
        let accounts = doctor_parse_accounts(dump);
        assert_eq!(accounts, vec!["shutong.cli_token".to_string(), "shutong.user.alice".to_string()],
            "只抽 svce=com.shutong.desktop 的条目，异服务/无 svce 块不混入，结果排序");
        // 属性顺序反转（acct 在 svce 后）同样可解析
        let dump_rev = r#"class: "genp"
attributes:
    "svce"<blob>="com.shutong.desktop"
    "acct"<blob>="shutong.master"
"#;
        assert_eq!(doctor_parse_accounts(dump_rev), vec!["shutong.master".to_string()]);
        // 空串/无 shutong 条目
        assert!(doctor_parse_accounts("").is_empty());
        assert!(doctor_parse_accounts("class: \"genp\"\nattributes:\n    \"acct\"<blob>=\"a\"\n    \"svce\"<blob>=\"b\"\n").is_empty());
        // 重复条目去重
        let dup = format!("{dump_rev}class: \"genp\"\nattributes:\n    \"acct\"<blob>=\"shutong.master\"\n    \"svce\"<blob>=\"com.shutong.desktop\"\n");
        assert_eq!(doctor_parse_accounts(&dup).len(), 1, "重复账户去重");
    }

    /// 疑似测试假值判定矩阵：
    /// k_ 前缀（k_master…/k_ed_rfi…）/FAKE 前缀（FAKE_TOK…）/len<30（alice-viewer…）
    /// → 疑似；真实令牌形态（gen_remote_key/35 字符 sync/39 字符 st_）→ 不误伤
    #[test]
    fn g1_doctor_suspicion_matrix() {
        // 测试假值形态 → 疑似
        assert!(doctor_suspicion("k_master_test_1").is_some(), "k_ 前缀=测试造数形态");
        assert!(doctor_suspicion("k_ed_rfi_1").is_some());
        assert!(doctor_suspicion("FAKE_TOKEN_sample").is_some(), "FAKE 前缀=测试造数形态");
        assert!(doctor_suspicion("alice-viewer-key").is_some(), "len<30=疑似（真值 35+）");
        assert!(doctor_suspicion("bob-editor-key-1").is_some());
        assert!(doctor_suspicion("").is_some(), "空值=异常形态");
        // 真实长度合成令牌形态 → 不误伤
        let real_43 = "SyntheticRemoteKey0123456789abcdefghijklmno";
        assert!(doctor_suspicion(real_43).is_none(), "43 字符内核机器令牌不误伤");
        let real_35 = format!("st_demo123456{}", "x".repeat(22));
        assert_eq!(real_35.chars().count(), 35);
        assert!(doctor_suspicion(&real_35).is_none(), "35 字符 sync 令牌不误伤");
        let real_39 = format!("st_{}", "ab".repeat(18)); // issue_cli_token st_+36
        assert!(doctor_suspicion(&real_39).is_none(), "39 字符 CLI 签发令牌不误伤");
        // 29/30 边界：<30 疑似，=30 放行（阈值边界钉死）
        assert!(doctor_suspicion(&"a".repeat(29)).is_some());
        assert!(doctor_suspicion(&"a".repeat(30)).is_none());
    }

    /// 掩码红线：诊断输出绝不出现完整凭据——长值只露前 6 字符+长度；≤6 字符整体隐藏
    #[test]
    fn g1_doctor_mask_never_reveals_full_value() {
        let long = "SUPER_SECRET_TOKEN_0123456789abcdef";
        let m = doctor_mask(long);
        assert!(m.starts_with("SUPER_"), "只露前 6 字符: {m}");
        assert!(!m.contains(long), "完整凭据绝不出现: {m}");
        assert!(m.contains("35"), "带总长供形态判定: {m}");
        // 短值（≤6）整体隐藏——露 6 字符=全泄
        let short = "abc";
        let ms = doctor_mask(short);
        assert!(!ms.contains(short), "过短值整体隐藏: {ms}");
        assert!(ms.contains('3'));
        let masked = doctor_mask("abcdef");
        assert!(!masked.contains("abcdef"), "恰 6 字符=整体隐藏边界: {masked}");
        assert!(masked.contains('6'), "掩码须保留长度信息: {masked}");
        let seven = doctor_mask("abcdefg");
        assert!(seven.starts_with("abcdef") && !seven.contains("abcdefg"), "7 字符起露头 6");
    }
}
