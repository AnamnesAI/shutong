//! 跨编译入口共用的 ST_HOME 隔离域判定、路径派生与凭证读取编排（纯 std）。
//!
//! 设计原则：
//! 内核（`auth.rs`）与独立二进制（`st-cli` / `st-mcp`）统一使用 `DEFAULT_EXTRA_TEMP_ROOTS`
//!   与 `std:env:temp_dir` 作为候选临时根（词法前缀 + canonicalize 双通道）。
//! 正式实例形态（未设 `ST_HOME`、仓库 `data/`、桌面 App Support 数据目录）均位于临时树之外，
//!   继续保持原有的凭证与钥匙串访问行为。
//! 严禁依赖 `crate:*`、第三方库或读取真实系统凭证。

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

/// 统一的额外临时根（POSIX 字面量；Windows 路径组件不匹配，无副作用）。
#[allow(dead_code)]
pub const DEFAULT_EXTRA_TEMP_ROOTS: &[&str] = &[
    "/tmp",
    "/private/tmp",
    "/var/tmp",
    "/private/var/tmp",
];

/// 兼容别名：指向统一规则 `DEFAULT_EXTRA_TEMP_ROOTS`。
#[allow(dead_code)]
pub const KERNEL_EXTRA_TEMP_ROOTS: &[&str] = DEFAULT_EXTRA_TEMP_ROOTS;

/// `ST_HOME` 分类结果。
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HomeClassification {
    /// 未设置或为空字符串（生产默认形态）。
    DefaultUnset,
    /// 已设置且落在候选临时目录树下（测试/黑盒隔离域）。
    IsolatedTemp,
    /// 已设置且落在候选临时目录树之外（如仓库 `data/` 或 App Support 数据目录）。
    ExplicitHome,
}

#[allow(dead_code)]
impl HomeClassification {
    pub fn is_isolated(self) -> bool {
        matches!(self, HomeClassification::IsolatedTemp)
    }
}

/// 词法级判定（按路径组件边界比较，`Path:starts_with` 防 `/tmp-other` 误判）。
#[allow(dead_code)]
pub fn classify_st_home_lexical(
    st_home: Option<&str>,
    cwd: &Path,
    temp_root: &Path,
    extra_temp_roots: &[&str],
) -> HomeClassification {
    let Some(h) = st_home.filter(|s| !s.is_empty()) else {
        return HomeClassification::DefaultUnset;
    };
    let raw = Path::new(h);
    let candidate = if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        cwd.join(raw)
    };
    if candidate.starts_with(temp_root)
        || extra_temp_roots
            .iter()
            .any(|r| candidate.starts_with(Path::new(r)))
    {
        HomeClassification::IsolatedTemp
    } else {
        HomeClassification::ExplicitHome
    }
}

/// 词法 + 可注入 canonicalize 双通道分类判定。
#[allow(dead_code)]
pub fn classify_st_home_with<F>(
    st_home: Option<&str>,
    cwd: &Path,
    temp_root: &Path,
    extra_temp_roots: &[&str],
    mut canonicalize: F,
) -> HomeClassification
where
    F: FnMut(&Path) -> std::io::Result<PathBuf>,
{
    let lexical = classify_st_home_lexical(st_home, cwd, temp_root, extra_temp_roots);
    if lexical != HomeClassification::ExplicitHome {
        return lexical;
    }
    let h = st_home.expect("ExplicitHome guarantees non-empty ST_HOME");
    // A new instance may not exist yet. Resolve the nearest existing ancestor
    // so a symlink into a temporary tree cannot select the regular credentials.
    let candidate = cwd.join(h);
    let mut path = candidate.as_path();
    let resolved_home = loop {
        match canonicalize(path) {
            Ok(real) => break real,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let Some(parent) = path.parent() else {
                    return HomeClassification::ExplicitHome;
                };
                path = parent;
            }
            Err(_) => return HomeClassification::IsolatedTemp,
        }
    };
    if canonicalize(temp_root)
        .map(|b| resolved_home.starts_with(b))
        .unwrap_or(false)
    {
        return HomeClassification::IsolatedTemp;
    }
    if extra_temp_roots
        .iter()
        .any(|r| canonicalize(Path::new(r)).map(|b| resolved_home.starts_with(b)).unwrap_or(false))
    {
        return HomeClassification::IsolatedTemp;
    }
    HomeClassification::ExplicitHome
}

/// 使用统一默认临时根列表的词法级分类判定。
#[allow(dead_code)]
pub fn classify_st_home_default_lexical(
    st_home: Option<&str>,
    cwd: &Path,
    temp_root: &Path,
) -> HomeClassification {
    classify_st_home_lexical(st_home, cwd, temp_root, DEFAULT_EXTRA_TEMP_ROOTS)
}

/// 使用统一默认临时根列表的词法 + canonicalize 双通道分类判定。
#[allow(dead_code)]
pub fn classify_st_home_default_with<F>(
    st_home: Option<&str>,
    cwd: &Path,
    temp_root: &Path,
    canonicalize: F,
) -> HomeClassification
where
    F: FnMut(&Path) -> std::io::Result<PathBuf>,
{
    classify_st_home_with(st_home, cwd, temp_root, DEFAULT_EXTRA_TEMP_ROOTS, canonicalize)
}

/// 基于进程环境变量与 `std:fs:canonicalize` 的分类判定。
#[allow(dead_code)]
pub fn classify_current_st_home(extra_temp_roots: &[&str]) -> HomeClassification {
    let st_home = std::env::var("ST_HOME").ok();
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let tmp = std::env::temp_dir();
    classify_st_home_with(
        st_home.as_deref(),
        &cwd,
        &tmp,
        extra_temp_roots,
        |p| std::fs::canonicalize(p),
    )
}

/// 统一入口（内核 / CLI / MCP 共用）：基于进程环境变量与默认临时根执行分类判定。
#[allow(dead_code)]
pub fn classify_current_st_home_default() -> HomeClassification {
    classify_current_st_home(DEFAULT_EXTRA_TEMP_ROOTS)
}

/// 钥匙串是否允许访问（纯函数，保留原有全部开关与隔离域禁读禁写语义）。
#[allow(dead_code)]
pub fn keychain_mirror_allowed(
    is_macos: bool,
    st_vault: Option<&str>,
    st_auth_mirror: Option<&str>,
    classification: HomeClassification,
) -> bool {
    is_macos
        && st_vault != Some("0")
        && st_auth_mirror != Some("0")
        && !classification.is_isolated()
}

/// CLI 令牌镜像路径派生（纯函数）：
/// 隔离域 → `$ST_HOME/.cli_token.mirror`
/// 非隔离域 → `$HOME/.shutong/cli_token`
#[allow(dead_code)]
pub fn cli_token_mirror_path(
    st_home: Option<&str>,
    classification: HomeClassification,
    home: Option<&OsStr>,
) -> Option<PathBuf> {
    if classification.is_isolated() {
        return st_home
            .filter(|s| !s.is_empty())
            .map(|h| Path::new(h).join(".cli_token.mirror"));
    }
    home.map(|h| Path::new(h).join(".shutong").join("cli_token"))
}

/// `client.json` 路径派生（纯函数）：
/// `ST_CLIENT_CONFIG` 显式钉定最高优先
/// 隔离域 → `$ST_HOME/.client.json`（缺失防御回落 `.client.json`）
/// 非隔离域 → `$HOME/.shutong/client.json`（`HOME` 缺失保持 `.shutong/client.json`）
#[allow(dead_code)]
pub fn client_config_path(
    explicit_override: Option<&str>,
    st_home: Option<&str>,
    classification: HomeClassification,
    home: Option<&OsStr>,
) -> PathBuf {
    if let Some(p) = explicit_override {
        return PathBuf::from(p);
    }
    if classification.is_isolated() {
        return st_home
            .filter(|s| !s.is_empty())
            .map(|h| Path::new(h).join(".client.json"))
            .unwrap_or_else(|| PathBuf::from(".client.json"));
    }
    let home = home.and_then(|h| h.to_str()).unwrap_or_default();
    Path::new(home).join(".shutong").join("client.json")
}

/// 凭证读取来源抽象（供测试注入 mock，断言调用次数和严格优先级顺序）。
#[allow(dead_code)]
pub trait CredentialSource {
    fn from_env(&mut self) -> Option<String>;
    fn from_mirror_or_file(&mut self) -> Option<String>;
    fn from_keychain(&mut self) -> Option<String>;
}

/// 严格按 env → mirror/file → keychain 顺序读取凭证；
/// 当 `keychain_allowed == false`（隔离域或 `ST_VAULT=0` / `ST_AUTH_MIRROR=0`）时，
/// 保证 `from_keychain` 调用次数恒为 0。
#[allow(dead_code)]
pub fn resolve_credential_with<S: CredentialSource>(
    source: &mut S,
    keychain_allowed: bool,
) -> Option<String> {
    if let Some(v) = source.from_env().filter(|s| !s.is_empty()) {
        return Some(v);
    }
    if let Some(v) = source.from_mirror_or_file().filter(|s| !s.is_empty()) {
        return Some(v);
    }
    if keychain_allowed {
        return source.from_keychain().filter(|s| !s.is_empty());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[test]
    fn table_driven_classification_and_prefix_boundaries() {
        let cwd = Path::new("/repo/shutong/desktop");
        let tmp = Path::new("/var/folders/xx/T");
        let cases: &[(&str, Option<&str>, &Path, &[&str], HomeClassification)] = &[
            ("unset", None, tmp, &[], HomeClassification::DefaultUnset),
            ("empty", Some(""), tmp, &[], HomeClassification::DefaultUnset),
            ("kernel unset", None, tmp, KERNEL_EXTRA_TEMP_ROOTS, HomeClassification::DefaultUnset),
            ("explicit repo data", Some("/repo/shutong/data"), tmp, KERNEL_EXTRA_TEMP_ROOTS, HomeClassification::ExplicitHome),
            ("macOS App Support", Some("/Users/someone/Library/Application Support/com.shutong.desktop"), tmp, KERNEL_EXTRA_TEMP_ROOTS, HomeClassification::ExplicitHome),
            ("under temp_dir", Some("/var/folders/xx/T/st-case-1"), tmp, &[], HomeClassification::IsolatedTemp),
            ("relative into temp_dir", Some("sub/case"), tmp, &[], HomeClassification::ExplicitHome),
            ("tmp-other prefix collision", Some("/tmp-other/st"), tmp, KERNEL_EXTRA_TEMP_ROOTS, HomeClassification::ExplicitHome),
            ("kernel /tmp isolated", Some("/tmp/st-case-2"), tmp, DEFAULT_EXTRA_TEMP_ROOTS, HomeClassification::IsolatedTemp),
            ("unified default /tmp isolated", Some("/tmp/st-case-2"), tmp, DEFAULT_EXTRA_TEMP_ROOTS, HomeClassification::IsolatedTemp),
            ("unified default /private/tmp isolated", Some("/private/tmp/st-case-3"), tmp, DEFAULT_EXTRA_TEMP_ROOTS, HomeClassification::IsolatedTemp),
            ("explicit empty extra /tmp not recognized", Some("/tmp/st-case-2"), tmp, &[], HomeClassification::ExplicitHome),
            ("kernel /private/tmp isolated", Some("/private/tmp/st-case-3"), tmp, DEFAULT_EXTRA_TEMP_ROOTS, HomeClassification::IsolatedTemp),
            ("kernel /var/tmp isolated", Some("/var/tmp/st-case-4"), tmp, DEFAULT_EXTRA_TEMP_ROOTS, HomeClassification::IsolatedTemp),
            ("kernel /private/var/tmp isolated", Some("/private/var/tmp/st-case-5"), tmp, DEFAULT_EXTRA_TEMP_ROOTS, HomeClassification::IsolatedTemp),
            ("windows temp path", Some("C:\\SyntheticHome\\AppData\\Local\\Temp\\st"), Path::new("C:\\SyntheticHome\\AppData\\Local\\Temp"), KERNEL_EXTRA_TEMP_ROOTS, if cfg!(windows) { HomeClassification::IsolatedTemp } else { HomeClassification::ExplicitHome }),
            ("windows temp-other path", Some("C:\\SyntheticHome\\AppData\\Local\\Temp-other\\st"), Path::new("C:\\SyntheticHome\\AppData\\Local\\Temp"), KERNEL_EXTRA_TEMP_ROOTS, HomeClassification::ExplicitHome),
        ];
        for (name, st_home, temp_root, extra, expected) in cases {
            let got = classify_st_home_lexical(*st_home, cwd, temp_root, extra);
            assert_eq!(got, *expected, "case={name}");
        }
        // Relative path resolved against cwd=temp_root -> isolated
        assert_eq!(
            classify_st_home_lexical(Some("st-rel"), tmp, tmp, &[]),
            HomeClassification::IsolatedTemp
        );
    }

    #[cfg(unix)]
    #[test]
    fn missing_children_of_temp_link_never_use_regular_credentials() {
        let cwd = Path::new("/work");
        for home in ["alias/new/deep", "/work/alias/new", "/work/regular/new"] {
            let class = classify_st_home_default_with(Some(home), cwd, Path::new("/tmp"), |p| {
                match p.to_str().unwrap() {
                    "/work/alias" => Ok("/private/tmp/instance".into()),
                    "/work/regular" | "/private/tmp" => Ok(p.to_owned()),
                    _ => Err(std::io::ErrorKind::NotFound.into()),
                }
            });
            let isolated = home.contains("alias");
            assert_eq!(class.is_isolated(), isolated);
            assert_eq!(keychain_mirror_allowed(true, None, None, class), !isolated);
        }
    }

    #[test]
    fn canonicalize_handles_symlinks_and_missing_paths() {
        let cwd = Path::new("/work");
        let tmp = Path::new("/var/tmp_root");

        // Symlink pointing INTO temp root -> isolated
        let got_in = classify_st_home_with(
            Some("/link/into-temp"),
            cwd,
            tmp,
            &[],
            |p| {
                if p == Path::new("/link/into-temp") {
                    Ok(PathBuf::from("/private/var/tmp_root/box"))
                } else if p == tmp {
                    Ok(PathBuf::from("/private/var/tmp_root"))
                } else {
                    Err(std::io::Error::new(std::io::ErrorKind::NotFound, "missing"))
                }
            },
        );
        assert_eq!(got_in, HomeClassification::IsolatedTemp);

        // Symlink pointing OUTSIDE temp root -> explicit
        let got_out = classify_st_home_with(
            Some("/link/outside"),
            cwd,
            tmp,
            KERNEL_EXTRA_TEMP_ROOTS,
            |p| {
                if p == Path::new("/link/outside") {
                    Ok(PathBuf::from("/Users/someone/data"))
                } else {
                    Ok(p.to_path_buf())
                }
            },
        );
        assert_eq!(got_out, HomeClassification::ExplicitHome);

        // Missing path outside lexical temp roots -> explicit
        let got_missing = classify_st_home_with(
            Some("/does/not/exist/shutong"),
            cwd,
            tmp,
            KERNEL_EXTRA_TEMP_ROOTS,
            |_| Err(std::io::Error::new(std::io::ErrorKind::NotFound, "missing")),
        );
        assert_eq!(got_missing, HomeClassification::ExplicitHome);
    }

    #[test]
    fn mirror_and_client_config_path_derivation() {
        let home = Some(OsStr::new("/Users/someone"));
        assert_eq!(
            cli_token_mirror_path(Some("/tmp/st-iso"), HomeClassification::IsolatedTemp, home),
            Some(PathBuf::from("/tmp/st-iso/.cli_token.mirror"))
        );
        assert_eq!(
            cli_token_mirror_path(None, HomeClassification::DefaultUnset, home),
            Some(PathBuf::from("/Users/someone/.shutong/cli_token"))
        );
        assert_eq!(
            client_config_path(Some("/explicit/c.json"), Some("/tmp/st-iso"), HomeClassification::IsolatedTemp, home),
            PathBuf::from("/explicit/c.json")
        );
        assert_eq!(
            client_config_path(None, Some("/tmp/st-iso"), HomeClassification::IsolatedTemp, home),
            PathBuf::from("/tmp/st-iso/.client.json")
        );
        assert_eq!(
            client_config_path(None, None, HomeClassification::DefaultUnset, None),
            PathBuf::from(".shutong/client.json")
        );
    }

    #[test]
    fn mock_credential_source_respects_order_and_never_touches_keychain_when_blocked() {
        struct MockSource<'a> {
            env: Option<&'a str>,
            file: Option<&'a str>,
            kc: Option<&'a str>,
            calls: RefCell<Vec<&'static str>>,
        }
        impl<'a> CredentialSource for MockSource<'a> {
            fn from_env(&mut self) -> Option<String> {
                self.calls.borrow_mut().push("env");
                self.env.map(str::to_string)
            }
            fn from_mirror_or_file(&mut self) -> Option<String> {
                self.calls.borrow_mut().push("file");
                self.file.map(str::to_string)
            }
            fn from_keychain(&mut self) -> Option<String> {
                self.calls.borrow_mut().push("keychain");
                self.kc.map(str::to_string)
            }
        }

        // 1. env wins immediately
        let mut s1 = MockSource { env: Some("e"), file: Some("f"), kc: Some("k"), calls: RefCell::new(vec![]) };
        assert_eq!(resolve_credential_with(&mut s1, true).as_deref(), Some("e"));
        assert_eq!(*s1.calls.borrow(), vec!["env"]);

        // 2. mirror/file wins second
        let mut s2 = MockSource { env: None, file: Some("f"), kc: Some("k"), calls: RefCell::new(vec![]) };
        assert_eq!(resolve_credential_with(&mut s2, true).as_deref(), Some("f"));
        assert_eq!(*s2.calls.borrow(), vec!["env", "file"]);

        // 3. keychain called ONLY when allowed
        let mut s3 = MockSource { env: None, file: None, kc: Some("k"), calls: RefCell::new(vec![]) };
        let allowed_iso = keychain_mirror_allowed(true, None, None, HomeClassification::IsolatedTemp);
        assert!(!allowed_iso);
        assert_eq!(resolve_credential_with(&mut s3, allowed_iso), None);
        assert_eq!(*s3.calls.borrow(), vec!["env", "file"]);

        assert!(!keychain_mirror_allowed(true, Some("0"), None, HomeClassification::DefaultUnset));
        assert!(!keychain_mirror_allowed(true, None, Some("0"), HomeClassification::DefaultUnset));
        assert!(!keychain_mirror_allowed(false, None, None, HomeClassification::DefaultUnset));

        let mut s4 = MockSource { env: None, file: None, kc: Some("k"), calls: RefCell::new(vec![]) };
        let allowed_prod = keychain_mirror_allowed(true, None, None, HomeClassification::ExplicitHome);
        assert!(allowed_prod);
        assert_eq!(resolve_credential_with(&mut s4, allowed_prod).as_deref(), Some("k"));
        assert_eq!(*s4.calls.borrow(), vec!["env", "file", "keychain"]);
    }

    #[cfg(unix)]
    #[test]
    fn default_policy_isolates_real_macos_temp_and_symlinks_without_keychain() {
        use std::os::unix::fs::symlink;
        use std::time::{SystemTime, UNIX_EPOCH};

        struct TempDirGuard(PathBuf);
        impl Drop for TempDirGuard {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let real_tmp = std::env::temp_dir().join(format!("st_hp_real_{}_{nanos}", std::process::id()));
        let target_in_tmp = real_tmp.join("target_in_tmp");
        let link_in_tmp = real_tmp.join("link_in_tmp");
        std::fs::create_dir_all(&target_in_tmp).unwrap();
        let _guard = TempDirGuard(real_tmp.clone());
        symlink(&target_in_tmp, &link_in_tmp).unwrap();

        // 真实临时目录及其符号链接均归类为隔离域，并禁止钥匙串访问
        let fake_temp_root = Path::new("/nonexistent-temp-root");
        let class_link = classify_st_home_default_with(
            Some(link_in_tmp.to_str().unwrap()),
            Path::new("/"),
            fake_temp_root,
            |p| std::fs::canonicalize(p),
        );
        // 若宿主 temp_dir 在 /var/folders 下，用宿主真实 temp_dir 复核双通道
        let class_host = classify_st_home_default_with(
            Some(link_in_tmp.to_str().unwrap()),
            Path::new("/"),
            &std::env::temp_dir(),
            |p| std::fs::canonicalize(p),
        );
        assert_eq!(class_host, HomeClassification::IsolatedTemp);
        assert!(!keychain_mirror_allowed(true, None, None, class_host));
        // 若实际落在 /tmp / /private/tmp / /var/tmp / /private/var/tmp 下，假 temp_root 也应命中默认根
        if target_in_tmp.starts_with("/tmp")
            || target_in_tmp.starts_with("/private/tmp")
            || target_in_tmp.starts_with("/var/tmp")
            || target_in_tmp.starts_with("/private/var/tmp")
        {
            assert_eq!(class_link, HomeClassification::IsolatedTemp);
        }

        // macOS /tmp、/private/tmp、/var/tmp、/private/var/tmp 全部统一隔离
        for root in DEFAULT_EXTRA_TEMP_ROOTS {
            let p = format!("{root}/st-unified-check");
            let c = classify_st_home_default_lexical(Some(&p), Path::new("/"), fake_temp_root);
            assert_eq!(c, HomeClassification::IsolatedTemp, "path={p}");
            assert!(!keychain_mirror_allowed(true, None, None, c));
            assert_eq!(
                cli_token_mirror_path(Some(&p), c, Some(OsStr::new("/Users/demo"))),
                Some(PathBuf::from(format!("{p}/.cli_token.mirror")))
            );
            assert_eq!(
                client_config_path(None, Some(&p), c, Some(OsStr::new("/Users/demo"))),
                PathBuf::from(format!("{p}/.client.json"))
            );
        }

        // 正式路径保持非隔离与原有凭证路径
        for prod in [
            None,
            Some("/repo/shutong/data"),
            Some("/Users/demo/Library/Application Support/com.shutong.desktop"),
            Some("/tmp-other/st-prod-like"),
        ] {
            let c = classify_st_home_default_lexical(prod, Path::new("/"), fake_temp_root);
            assert!(!c.is_isolated(), "prod={prod:?}");
            assert!(keychain_mirror_allowed(true, None, None, c));
            assert_eq!(
                cli_token_mirror_path(prod, c, Some(OsStr::new("/Users/demo"))),
                Some(PathBuf::from("/Users/demo/.shutong/cli_token"))
            );
            assert_eq!(
                client_config_path(None, prod, c, Some(OsStr::new("/Users/demo"))),
                PathBuf::from("/Users/demo/.shutong/client.json")
            );
        }
    }
}
