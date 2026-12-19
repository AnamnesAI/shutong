//! Unified default data directory and `kernel.db` path resolver.
//!
//! Pure `std` implementation shared across `st-kernel`, `st-cli`, and `st-mcp`.
//! Never embeds compile-time `CARGO_MANIFEST_DIR` paths, never hardcodes usernames,
//! and never mutates, moves, merges, or deletes any user data files.

use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostPlatform {
    MacOs,
    Linux,
    Windows,
}

impl HostPlatform {
    pub fn current() -> Self {
        if cfg!(target_os = "macos") {
            Self::MacOs
        } else if cfg!(target_os = "windows") {
            Self::Windows
        } else {
            Self::Linux
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataPathMode {
    /// Explicit non-empty `ST_HOME` environment variable.
    ExplicitEnv,
    /// Running inside a Shutong repository checkout without `ST_HOME`.
    RepoDev,
    /// Running outside a repository checkout without `ST_HOME`.
    PlatformDefault,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataPathAmbiguity {
    pub kind: &'static str,
    pub candidates: Vec<PathBuf>,
    pub guidance: String,
}

#[derive(Debug, Clone)]
pub struct DataPathsInput {
    pub cwd: PathBuf,
    pub st_home: Option<String>,
    pub st_kernel_db: Option<String>,
    pub home_dir: Option<PathBuf>,
    pub local_app_data: Option<PathBuf>,
    pub platform: HostPlatform,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedDataPaths {
    pub mode: DataPathMode,
    pub data_root: PathBuf,
    pub kernel_db: PathBuf,
    pub memory_db: PathBuf,
    pub corpus_inbox: PathBuf,
    pub wiki_dir: PathBuf,
    pub models_dir: PathBuf,
    pub config_file: PathBuf,
    pub logs_dir: PathBuf,
    pub repo_root: Option<PathBuf>,
    pub ambiguity: Option<DataPathAmbiguity>,
}

fn non_empty_trimmed(val: Option<&str>) -> Option<&str> {
    val.map(str::trim).filter(|s| !s.is_empty())
}

fn has_existing_data(dir: &Path) -> bool {
    ["memory.db", "kernel.db", "config.json"]
        .iter()
        .any(|name| dir.join(name).is_file())
}

/// Walk ancestors of `start` looking for a Shutong repository root.
/// Supports both the Cargo workspace layout and the legacy `desktop/` layout.
pub fn find_repo_root(start: &Path) -> Option<PathBuf> {
    start.ancestors().find_map(|dir| {
        let is_workspace =
            dir.join("Cargo.toml").is_file() && dir.join("apps/kernel/Cargo.toml").is_file();
        let is_legacy = dir.join("desktop/Cargo.toml").is_file()
            && (dir.join("desktop/src-tauri").is_dir() || dir.join("data").is_dir());
        (is_workspace || is_legacy).then(|| dir.to_path_buf())
    })
}

fn build_resolved(
    mode: DataPathMode,
    data_root: PathBuf,
    kernel_db: PathBuf,
    corpus_inbox: PathBuf,
    repo_root: Option<PathBuf>,
    ambiguity: Option<DataPathAmbiguity>,
) -> ResolvedDataPaths {
    let memory_db = data_root.join("memory.db");
    let wiki_dir = data_root.join("wiki");
    let models_dir = data_root.join("models");
    let config_file = data_root.join("config.json");
    let logs_dir = data_root.join("logs");
    ResolvedDataPaths {
        mode,
        data_root,
        kernel_db,
        memory_db,
        corpus_inbox,
        wiki_dir,
        models_dir,
        config_file,
        logs_dir,
        repo_root,
        ambiguity,
    }
}

/// Resolve all default Shutong paths purely from injected inputs.
pub fn resolve_data_paths(input: &DataPathsInput) -> ResolvedDataPaths {
    let st_home = non_empty_trimmed(input.st_home.as_deref());
    let st_kernel_db = non_empty_trimmed(input.st_kernel_db.as_deref());

    // 1. Explicit ST_HOME always wins (preserves macOS ~/.shutong, Docker /app/data,
    //    and temp-dir test isolation verbatim, including symlinks and uncreated subdirs).
    if let Some(home) = st_home {
        let data_root = PathBuf::from(home);
        let kernel_db = st_kernel_db
            .map(PathBuf::from)
            .unwrap_or_else(|| data_root.join("kernel.db"));
        let corpus_inbox = data_root
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(|p| p.join("corpus").join("inbox"))
            .unwrap_or_else(|| data_root.join("..").join("corpus").join("inbox"));
        return build_resolved(
            DataPathMode::ExplicitEnv,
            data_root,
            kernel_db,
            corpus_inbox,
            None,
            None,
        );
    }

    // 2. Repository checkout development layout (works consistently from repo root,
    //    desktop/, apps/kernel/, or any nested directory inside the repo).
    if let Some(repo) = find_repo_root(&input.cwd) {
        let data_root = repo.join("data");
        let corpus_inbox = repo.join("corpus").join("inbox");
        if let Some(explicit_kdb) = st_kernel_db {
            return build_resolved(
                DataPathMode::RepoDev,
                data_root,
                PathBuf::from(explicit_kdb),
                corpus_inbox,
                Some(repo),
                None,
            );
        }

        let candidates: Vec<PathBuf> = [
            repo.join("desktop/kernel.db"),
            repo.join("data/kernel.db"),
            repo.join("kernel.db"),
        ]
        .into_iter()
        .filter(|p| p.is_file())
        .collect();

        let (kernel_db, ambiguity) = match candidates.as_slice() {
            [] => (repo.join("data/kernel.db"), None),
            [single] => (single.clone(), None),
            many => (
                many[0].clone(),
                Some(DataPathAmbiguity {
                    kind: "kernel_db",
                    candidates: many.to_vec(),
                    guidance: "检测到多套仓库内核数据库，请显式设置 ST_HOME 或 ST_KERNEL_DB 后重试"
                        .to_string(),
                }),
            ),
        };

        return build_resolved(
            DataPathMode::RepoDev,
            data_root,
            kernel_db,
            corpus_inbox,
            Some(repo),
            ambiguity,
        );
    }

    // 3. Outside any repo checkout: platform-safe default directory.
    let (data_root, ambiguity) = match input.platform {
        HostPlatform::MacOs => {
            if let Some(home) = input.home_dir.as_ref() {
                let app_support = home.join("Library/Application Support/com.shutong.desktop");
                let dot_shutong = home.join(".shutong");
                let existing: Vec<PathBuf> = [app_support.clone(), dot_shutong.clone()]
                    .into_iter()
                    .filter(|d| has_existing_data(d))
                    .collect();
                match existing.as_slice() {
                    [single] => (single.clone(), None),
                    [] => (dot_shutong, None),
                    many => (
                        dot_shutong,
                        Some(DataPathAmbiguity {
                            kind: "data_root",
                            candidates: many.to_vec(),
                            guidance: "检测到多套数据目录，请显式设置 ST_HOME 指定运行目录"
                                .to_string(),
                        }),
                    ),
                }
            } else {
                (input.cwd.join(".shutong"), None)
            }
        }
        HostPlatform::Windows => {
            let mut probes = Vec::new();
            if let Some(local) = input.local_app_data.as_ref() {
                probes.push(local.join("com.shutong.desktop"));
            }
            if let Some(home) = input.home_dir.as_ref() {
                probes.push(home.join(".shutong"));
            }
            let existing: Vec<PathBuf> = probes
                .iter()
                .filter(|d| has_existing_data(d))
                .cloned()
                .collect();
            match existing.as_slice() {
                [single] => (single.clone(), None),
                many if many.len() >= 2 => (
                    input
                        .home_dir
                        .as_ref()
                        .map(|h| h.join(".shutong"))
                        .unwrap_or_else(|| many[0].clone()),
                    Some(DataPathAmbiguity {
                        kind: "data_root",
                        candidates: many.to_vec(),
                        guidance: "检测到多套数据目录，请显式设置 ST_HOME 指定运行目录"
                            .to_string(),
                    }),
                ),
                _ => (
                    input
                        .home_dir
                        .as_ref()
                        .map(|h| h.join(".shutong"))
                        .or_else(|| {
                            input
                                .local_app_data
                                .as_ref()
                                .map(|l| l.join("com.shutong.desktop"))
                        })
                        .unwrap_or_else(|| input.cwd.join(".shutong")),
                    None,
                ),
            }
        }
        HostPlatform::Linux => (
            input
                .home_dir
                .as_ref()
                .map(|h| h.join(".shutong"))
                .unwrap_or_else(|| input.cwd.join(".shutong")),
            None,
        ),
    };

    let kernel_db = st_kernel_db
        .map(PathBuf::from)
        .unwrap_or_else(|| data_root.join("kernel.db"));
    let corpus_inbox = data_root
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.join("corpus").join("inbox"))
        .unwrap_or_else(|| data_root.join("..").join("corpus").join("inbox"));

    build_resolved(
        DataPathMode::PlatformDefault,
        data_root,
        kernel_db,
        corpus_inbox,
        None,
        ambiguity,
    )
}

/// Resolve paths using the current process environment and working directory.
pub fn resolve_data_paths_current() -> ResolvedDataPaths {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let st_home = std::env::var("ST_HOME").ok();
    let st_kernel_db = std::env::var("ST_KERNEL_DB").ok();
    let platform = HostPlatform::current();
    let home_dir = match platform {
        HostPlatform::Windows => std::env::var_os("USERPROFILE")
            .or_else(|| std::env::var_os("HOME"))
            .filter(|v| !v.is_empty())
            .map(PathBuf::from),
        _ => std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from),
    };
    let local_app_data = std::env::var_os("LOCALAPPDATA")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    resolve_data_paths(&DataPathsInput {
        cwd,
        st_home,
        st_kernel_db,
        home_dir,
        local_app_data,
        platform,
    })
}

/// Format an ambiguity error message suitable for CLI/startup diagnostics.
pub fn format_ambiguity_error(amb: &DataPathAmbiguity) -> String {
    let list = amb
        .candidates
        .iter()
        .map(|p| p.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    format!("路径歧义（{}）：[{}] — {}", amb.kind, list, amb.guidance)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let p = std::env::temp_dir().join(format!(
                "shutong-dp-{tag}-{}-{n}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&p);
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn touch(p: &Path) {
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(p, b"synthetic").unwrap();
    }

    fn make_workspace_repo(root: &Path) {
        touch(&root.join("Cargo.toml"));
        touch(&root.join("apps/kernel/Cargo.toml"));
        std::fs::create_dir_all(root.join("desktop")).unwrap();
    }

    fn base_input(cwd: &Path) -> DataPathsInput {
        DataPathsInput {
            cwd: cwd.to_path_buf(),
            st_home: None,
            st_kernel_db: None,
            home_dir: None,
            local_app_data: None,
            platform: HostPlatform::MacOs,
        }
    }

    // 1. Start from repo root (fresh repo, no existing kernel.db)
    #[test]
    fn repo_root_fresh_uses_repo_data_dir() {
        let tmp = TempDir::new("repo-root");
        make_workspace_repo(tmp.path());
        let r = resolve_data_paths(&base_input(tmp.path()));
        assert_eq!(r.mode, DataPathMode::RepoDev);
        assert_eq!(r.data_root, tmp.path().join("data"));
        assert_eq!(r.kernel_db, tmp.path().join("data/kernel.db"));
        assert_eq!(r.memory_db, tmp.path().join("data/memory.db"));
        assert_eq!(r.corpus_inbox, tmp.path().join("corpus/inbox"));
        assert_eq!(r.wiki_dir, tmp.path().join("data/wiki"));
        assert_eq!(r.models_dir, tmp.path().join("data/models"));
        assert_eq!(r.config_file, tmp.path().join("data/config.json"));
        assert_eq!(r.logs_dir, tmp.path().join("data/logs"));
        assert!(r.ambiguity.is_none());
    }

    // 2. Start from desktop/
    #[test]
    fn desktop_subdir_resolves_to_same_repo_data() {
        let tmp = TempDir::new("from-desktop");
        make_workspace_repo(tmp.path());
        let r = resolve_data_paths(&base_input(&tmp.path().join("desktop")));
        assert_eq!(r.mode, DataPathMode::RepoDev);
        assert_eq!(r.data_root, tmp.path().join("data"));
        assert_eq!(r.kernel_db, tmp.path().join("data/kernel.db"));
        assert!(r.ambiguity.is_none());
    }

    // 3. Start from apps/kernel/
    #[test]
    fn apps_kernel_subdir_resolves_to_same_repo_data() {
        let tmp = TempDir::new("from-apps-kernel");
        make_workspace_repo(tmp.path());
        let r = resolve_data_paths(&base_input(&tmp.path().join("apps/kernel")));
        assert_eq!(r.mode, DataPathMode::RepoDev);
        assert_eq!(r.data_root, tmp.path().join("data"));
        assert_eq!(r.kernel_db, tmp.path().join("data/kernel.db"));
        assert!(r.ambiguity.is_none());
    }

    // 4. Start outside repo (release binary)
    #[test]
    fn outside_repo_never_produces_parent_data() {
        let tmp = TempDir::new("outside");
        let home = tmp.path().join("home");
        let cwd = tmp.path().join("anywhere");
        std::fs::create_dir_all(&cwd).unwrap();
        let mut inp = base_input(&cwd);
        inp.home_dir = Some(home.clone());
        let r = resolve_data_paths(&inp);
        assert_eq!(r.mode, DataPathMode::PlatformDefault);
        assert_eq!(r.data_root, home.join(".shutong"));
        assert_eq!(r.kernel_db, home.join(".shutong/kernel.db"));
        assert!(!r.data_root.to_string_lossy().contains("../data"));
        assert!(r.ambiguity.is_none());
    }

    // 5. Explicit ST_HOME (and empty string treated as unset)
    #[test]
    fn explicit_st_home_wins_and_empty_treated_as_unset() {
        let tmp = TempDir::new("explicit-home");
        make_workspace_repo(tmp.path());
        let custom = tmp.path().join("custom-home");

        let mut inp = base_input(tmp.path());
        inp.st_home = Some(custom.to_string_lossy().into_owned());
        let r = resolve_data_paths(&inp);
        assert_eq!(r.mode, DataPathMode::ExplicitEnv);
        assert_eq!(r.data_root, custom);
        assert_eq!(r.kernel_db, custom.join("kernel.db"));
        assert!(r.ambiguity.is_none());

        let mut empty = base_input(tmp.path());
        empty.st_home = Some("   ".to_string());
        let r2 = resolve_data_paths(&empty);
        assert_eq!(r2.mode, DataPathMode::RepoDev);
        assert_eq!(r2.data_root, tmp.path().join("data"));
    }

    // 6. Explicit ST_KERNEL_DB
    #[test]
    fn explicit_st_kernel_db_overrides_repo_ambiguity() {
        let tmp = TempDir::new("explicit-kdb");
        make_workspace_repo(tmp.path());
        touch(&tmp.path().join("desktop/kernel.db"));
        touch(&tmp.path().join("data/kernel.db"));
        let override_db = tmp.path().join("override/k.db");

        let mut inp = base_input(tmp.path());
        inp.st_kernel_db = Some(override_db.to_string_lossy().into_owned());
        let r = resolve_data_paths(&inp);
        assert_eq!(r.mode, DataPathMode::RepoDev);
        assert_eq!(r.data_root, tmp.path().join("data"));
        assert_eq!(r.kernel_db, override_db);
        assert!(r.ambiguity.is_none());
    }

    // 7. Both ST_HOME and ST_KERNEL_DB set
    #[test]
    fn both_env_vars_honored_independently() {
        let tmp = TempDir::new("both-env");
        let sh = tmp.path().join("sh");
        let kdb = tmp.path().join("elsewhere/kernel.db");
        let mut inp = base_input(tmp.path());
        inp.st_home = Some(sh.to_string_lossy().into_owned());
        inp.st_kernel_db = Some(kdb.to_string_lossy().into_owned());
        let r = resolve_data_paths(&inp);
        assert_eq!(r.mode, DataPathMode::ExplicitEnv);
        assert_eq!(r.data_root, sh);
        assert_eq!(r.kernel_db, kdb);
        assert_eq!(r.memory_db, sh.join("memory.db"));
    }

    // 8. Legacy dev data layout (data/memory.db + desktop/kernel.db)
    #[test]
    fn legacy_desktop_kernel_db_reused_from_any_repo_cwd() {
        let tmp = TempDir::new("legacy-dev");
        make_workspace_repo(tmp.path());
        touch(&tmp.path().join("data/memory.db"));
        touch(&tmp.path().join("desktop/kernel.db"));

        for sub in ["", "desktop", "apps/kernel"] {
            let cwd = if sub.is_empty() {
                tmp.path().to_path_buf()
            } else {
                tmp.path().join(sub)
            };
            let r = resolve_data_paths(&base_input(&cwd));
            assert_eq!(r.mode, DataPathMode::RepoDev);
            assert_eq!(r.data_root, tmp.path().join("data"));
            assert_eq!(r.kernel_db, tmp.path().join("desktop/kernel.db"));
            assert!(r.ambiguity.is_none());
        }
    }

    // 9. Fresh install with no data and no home env
    #[test]
    fn fresh_install_without_home_env_falls_back_to_cwd_dot_shutong() {
        let tmp = TempDir::new("fresh-no-home");
        let r = resolve_data_paths(&base_input(tmp.path()));
        assert_eq!(r.mode, DataPathMode::PlatformDefault);
        assert_eq!(r.data_root, tmp.path().join(".shutong"));
        assert_eq!(r.kernel_db, tmp.path().join(".shutong/kernel.db"));
        assert!(r.ambiguity.is_none());
    }

    // 10. Multi-candidate ambiguity (both repo DBs and macOS App Support + ~/.shutong)
    #[test]
    fn multi_candidate_ambiguity_reported_without_mutating_files() {
        let tmp = TempDir::new("ambiguity");
        make_workspace_repo(tmp.path());
        let d_kdb = tmp.path().join("desktop/kernel.db");
        let data_kdb = tmp.path().join("data/kernel.db");
        touch(&d_kdb);
        touch(&data_kdb);

        let r = resolve_data_paths(&base_input(tmp.path()));
        let amb = r.ambiguity.expect("must report repo kernel_db ambiguity");
        assert_eq!(amb.kind, "kernel_db");
        assert_eq!(amb.candidates.len(), 2);
        assert!(amb.candidates.contains(&d_kdb));
        assert!(amb.candidates.contains(&data_kdb));
        assert!(d_kdb.is_file() && data_kdb.is_file());

        // macOS dual data dirs (isolated temp root outside any repo checkout)
        let mac_tmp = TempDir::new("ambiguity-macos");
        let outside = mac_tmp.path().join("outside");
        let home = mac_tmp.path().join("mac-home");
        std::fs::create_dir_all(&outside).unwrap();
        let app_sup = home.join("Library/Application Support/com.shutong.desktop");
        let dot_sh = home.join(".shutong");
        touch(&app_sup.join("memory.db"));
        touch(&dot_sh.join("config.json"));
        let mut inp = base_input(&outside);
        inp.home_dir = Some(home);
        let r2 = resolve_data_paths(&inp);
        let amb2 = r2.ambiguity.expect("must report macOS data_root ambiguity");
        assert_eq!(amb2.kind, "data_root");
        assert_eq!(amb2.candidates.len(), 2);
    }

    // 11. macOS Application Support directory (only App Support has data)
    #[test]
    fn macos_app_support_selected_when_sole_existing_data() {
        let tmp = TempDir::new("macos-appsup");
        let home = tmp.path().join("home");
        let outside = tmp.path().join("run");
        std::fs::create_dir_all(&outside).unwrap();
        let app_sup = home.join("Library/Application Support/com.shutong.desktop");
        touch(&app_sup.join("kernel.db"));

        let mut inp = base_input(&outside);
        inp.home_dir = Some(home);
        inp.platform = HostPlatform::MacOs;
        let r = resolve_data_paths(&inp);
        assert_eq!(r.mode, DataPathMode::PlatformDefault);
        assert_eq!(r.data_root, app_sup);
        assert_eq!(r.kernel_db, app_sup.join("kernel.db"));
        assert!(r.ambiguity.is_none());
    }

    // 12. Linux and Docker environment
    #[test]
    fn linux_and_docker_paths() {
        let tmp = TempDir::new("linux-docker");
        let home = tmp.path().join("home");
        let mut linux_inp = base_input(tmp.path());
        linux_inp.home_dir = Some(home.clone());
        linux_inp.platform = HostPlatform::Linux;
        let r1 = resolve_data_paths(&linux_inp);
        assert_eq!(r1.mode, DataPathMode::PlatformDefault);
        assert_eq!(r1.data_root, home.join(".shutong"));

        let mut docker_inp = base_input(Path::new("/app"));
        docker_inp.st_home = Some("/app/data".to_string());
        docker_inp.platform = HostPlatform::Linux;
        let r2 = resolve_data_paths(&docker_inp);
        assert_eq!(r2.mode, DataPathMode::ExplicitEnv);
        assert_eq!(r2.data_root, PathBuf::from("/app/data"));
        assert_eq!(r2.kernel_db, PathBuf::from("/app/data/kernel.db"));
        assert_eq!(
            r2.corpus_inbox,
            PathBuf::from("/app/corpus/inbox")
        );
    }

    // 13. Windows paths (single existing & dual ambiguity)
    #[test]
    fn windows_local_app_data_and_ambiguity() {
        let tmp = TempDir::new("windows");
        let home = tmp.path().join("Users-Test");
        let local = home.join("AppData/Local");
        let outside = tmp.path().join("win-cwd");
        std::fs::create_dir_all(&outside).unwrap();
        let app_dir = local.join("com.shutong.desktop");
        touch(&app_dir.join("memory.db"));

        let mut inp = base_input(&outside);
        inp.platform = HostPlatform::Windows;
        inp.home_dir = Some(home.clone());
        inp.local_app_data = Some(local.clone());
        let r1 = resolve_data_paths(&inp);
        assert_eq!(r1.data_root, app_dir);
        assert!(r1.ambiguity.is_none());

        touch(&home.join(".shutong/kernel.db"));
        let r2 = resolve_data_paths(&inp);
        let amb = r2.ambiguity.expect("must report Windows data_root ambiguity");
        assert_eq!(amb.kind, "data_root");
        assert_eq!(amb.candidates.len(), 2);
    }

    // 14. Temp dir, symlink, uncreated subdirs + isolation policy cooperation
    #[cfg(unix)]
    #[test]
    fn temp_dir_symlink_uncreated_subdir_preserves_isolation() {
        let tmp = TempDir::new("symlink");
        let real = tmp.path().join("real");
        std::fs::create_dir_all(&real).unwrap();
        let link = tmp.path().join("link-home");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let uncreated = link.join("nested/not-yet-created");

        let mut inp = base_input(tmp.path());
        inp.st_home = Some(uncreated.to_string_lossy().into_owned());
        let r = resolve_data_paths(&inp);
        assert_eq!(r.mode, DataPathMode::ExplicitEnv);
        assert_eq!(r.data_root, uncreated);
        assert_eq!(r.kernel_db, uncreated.join("kernel.db"));
        // Verify keychain isolation still treats temp symlink subdir as isolated
        let cls = crate::home_policy::classify_st_home_default_with(
            Some(uncreated.to_str().unwrap()),
            tmp.path(),
            &std::env::temp_dir(),
            |p| std::fs::canonicalize(p),
        );
        assert_eq!(cls, crate::home_policy::HomeClassification::IsolatedTemp);
        assert!(!crate::home_policy::keychain_mirror_allowed(true, None, None, cls));
    }

    // 15. Sibling corpus directory compatibility (ST_HOME=~/.shutong -> ~/corpus/inbox)
    #[test]
    fn sibling_corpus_inbox_compatibility() {
        let tmp = TempDir::new("sibling-corpus");
        let fake_home = tmp.path().join("userhome");
        let st_home = fake_home.join(".shutong");
        let inbox = fake_home.join("corpus/inbox");
        touch(&inbox.join("sample.md"));

        let mut inp = base_input(&fake_home);
        inp.st_home = Some(st_home.to_string_lossy().into_owned());
        let r = resolve_data_paths(&inp);
        assert_eq!(r.data_root, st_home);
        assert_eq!(r.kernel_db, st_home.join("kernel.db"));
        assert_eq!(r.memory_db, st_home.join("memory.db"));
        assert_eq!(
            r.corpus_inbox.canonicalize().unwrap(),
            inbox.canonicalize().unwrap()
        );
    }
}
