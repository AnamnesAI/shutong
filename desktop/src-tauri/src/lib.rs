// V7-4：C 端壳——启动自动拉起 Rust 内核（st-kernel serve，127.0.0.1:8431）
// 单实例纪律：先探测端口，已在跑就不重复起（16GB 内存，嵌入模型只允许一份）。
use tauri::Manager;
#[cfg(desktop)] use std::net::TcpStream;
#[cfg(desktop)] use std::path::{Path, PathBuf};
#[cfg(desktop)] use std::process::{Child, Command};
#[cfg(desktop)] use std::sync::{Arc, Mutex};
#[cfg(desktop)] use std::time::Duration;
#[cfg(desktop)] use tauri_plugin_updater::UpdaterExt;
#[cfg(desktop)] use shutong_upgrade::{compare_semver, BundleManifest, BIN_NAMES};
#[cfg(all(desktop, test))] use shutong_upgrade::{sha256_bytes, BUNDLE_MANIFEST_FILE};

#[cfg(desktop)]
mod upgrade;

#[cfg(desktop)]
pub(crate) struct ManagedKernelState {
  pub(crate) child: Arc<Mutex<Option<Child>>>,
  pub(crate) launchd_managed: bool,
  pub(crate) bin_dir: PathBuf,
  pub(crate) exe_path: PathBuf,
}

#[cfg(desktop)]
#[derive(serde::Serialize)]
struct UpdateInfo {
  current_version: String,
  available_version: Option<String>,
  notes: Option<String>,
}

#[allow(dead_code)]
fn config_json_ui_locale() -> Option<String> {
  let mut candidates: Vec<std::path::PathBuf> = Vec::new();
  if let Some(st_home) = std::env::var_os("ST_HOME").filter(|v| !v.is_empty()) {
    candidates.push(std::path::PathBuf::from(st_home).join("config.json"));
  } else {
    #[cfg(desktop)]
    if let Some(dir) = persistent_data_dir() {
      candidates.push(dir.join("config.json"));
    }
    if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
      candidates.push(std::path::PathBuf::from(home).join(".shutong").join("config.json"));
    }
  }
  for path in candidates {
    if let Ok(raw) = std::fs::read_to_string(&path) {
      if let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) {
        if let Some(loc) = v
          .get("ui_locale")
          .and_then(|x| x.as_str())
          .map(str::trim)
          .filter(|s| !s.is_empty())
        {
          return Some(loc.to_string());
        }
      }
    }
  }
  None
}

#[allow(dead_code)]
fn is_zh_locale() -> bool {
  if let Some(loc) = config_json_ui_locale() {
    let lower = loc.to_ascii_lowercase();
    if lower.starts_with("zh") {
      return true;
    }
    if lower.starts_with("en") {
      return false;
    }
    // "auto" or unrecognized -> fall back to OS/system locale
  }
  for var in ["SHUTONG_LANG", "LC_ALL", "LC_MESSAGES", "LANG"] {
    if let Ok(val) = std::env::var(var) {
      let trimmed = val.trim().to_ascii_lowercase();
      if !trimmed.is_empty() && trimmed != "c" && trimmed != "posix" {
        return trimmed.starts_with("zh");
      }
    }
  }
  #[cfg(target_os = "macos")]
  {
    if let Ok(out) = std::process::Command::new("defaults")
      .args(["read", "-g", "AppleLocale"])
      .output()
    {
      if out.status.success() {
        let locale = String::from_utf8_lossy(&out.stdout).trim().to_ascii_lowercase();
        if !locale.is_empty() {
          return locale.starts_with("zh");
        }
      }
    }
  }
  false
}

#[allow(dead_code)]
fn tr<'a>(en: &'a str, zh: &'a str) -> &'a str {
  if is_zh_locale() { zh } else { en }
}

#[cfg(desktop)]
fn resolve_updater_pubkey(env_pubkey: Option<&str>, config_pubkey: Option<&str>) -> Option<String> {
  env_pubkey
    .map(str::trim)
    .filter(|s| !s.is_empty())
    .or_else(|| config_pubkey.map(str::trim).filter(|s| !s.is_empty()))
    .map(str::to_string)
}

#[cfg(desktop)]
pub(crate) fn updater_for_endpoint(
  handle: &tauri::AppHandle,
  endpoint: &str,
) -> Result<tauri_plugin_updater::Updater, String> {
  let endpoint = endpoint.trim();
  if endpoint.is_empty() {
    return Err(tr(
      "Update endpoint cannot be empty",
      "更新地址不能为空",
    ).to_string());
  }
  let env_pubkey = std::env::var("ST_UPDATE_PUBKEY").ok();
  let config_pubkey = handle
    .config()
    .plugins
    .0
    .get("updater")
    .and_then(|v| v.get("pubkey"))
    .and_then(|v| v.as_str());
  let effective_pubkey = resolve_updater_pubkey(env_pubkey.as_deref(), config_pubkey)
    .ok_or_else(|| tr(
      "Updater public key is not configured; set ST_UPDATE_PUBKEY (or build with plugins.updater.pubkey) to verify self-hosted updates",
      "未配置更新验签公钥；请设置 ST_UPDATE_PUBKEY（或在构建时配置 plugins.updater.pubkey）以校验自建更新源",
    ).to_string())?;
  let builder = handle.updater_builder();
  // 本地/内网更新源直连，绕过系统代理；公网 HTTPS 更新源遵循系统代理。
  let builder = if endpoint.starts_with("http://192.168.") || endpoint.starts_with("http://127.0.0.1") {
    builder.no_proxy()
  } else {
    builder
  };
  let builder = builder.pubkey(effective_pubkey);
  builder
    .endpoints(vec![endpoint.parse().map_err(|e| format!("{}{e}", tr("Invalid update URL: ", "更新地址无效：")))?])
    .map_err(|e| format!("{}{e}", tr("Failed to configure update URL: ", "更新地址配置失败：")))?
    .build()
    .map_err(|e| format!("{}{e}", tr("Failed to initialize updater: ", "更新器初始化失败：")))
}

#[cfg(desktop)]
fn updater_for(handle: &tauri::AppHandle) -> Result<tauri_plugin_updater::Updater, String> {
  let endpoint = std::env::var("ST_UPDATE_ENDPOINT").ok()
    .map(|u| u.trim().to_string())
    .filter(|u| !u.is_empty())
    .ok_or_else(|| tr(
      "This open-source build does not preset an update feed; set ST_UPDATE_ENDPOINT to your latest.json to enable auto-updates",
      "当前开源构建未预设更新源；如需启用自动更新，请设置 ST_UPDATE_ENDPOINT 指向自建 latest.json",
    ).to_string())?;
  updater_for_endpoint(handle, &endpoint)
}

#[cfg(desktop)]
#[tauri::command]
async fn check_desktop_update(handle: tauri::AppHandle) -> Result<UpdateInfo, String> {
  if std::env::var_os("ST_NO_UPDATE").is_some() {
    return Err(tr("Update check disabled by ST_NO_UPDATE", "更新检查已由 ST_NO_UPDATE 关闭").into());
  }
  let current_version = handle.config().version.clone().unwrap_or_default();
  let update = updater_for(&handle)?.check().await
    .map_err(|e| format!("{}{e}", tr("Update check failed: ", "检查更新失败：")))?;
  Ok(UpdateInfo {
    current_version,
    available_version: update.as_ref().map(|u| u.version.clone()),
    notes: update.and_then(|u| u.body),
  })
}

#[cfg(desktop)]
#[tauri::command]
async fn install_desktop_update(handle: tauri::AppHandle) -> Result<(), String> {
  let Some(update) = updater_for(&handle)?.check().await
    .map_err(|e| format!("{}{e}", tr("Update check failed: ", "检查更新失败：")))? else {
      return Err(tr("Already on the latest version", "当前已是最新版本").into());
    };
  update.download_and_install(|_, _| {}, || {}).await
    .map_err(|e| format!("{}{e}", tr("Download or install failed: ", "下载或安装失败：")))?;
  handle.restart();
}

#[cfg(desktop)]
fn persistent_data_dir() -> Option<PathBuf> {
  #[cfg(target_os = "macos")]
  {
    std::env::var_os("HOME").filter(|h| !h.is_empty()).map(|home| {
      PathBuf::from(home).join("Library/Application Support/com.shutong.desktop")
    })
  }
  #[cfg(target_os = "windows")]
  {
    std::env::var_os("LOCALAPPDATA")
      .filter(|v| !v.is_empty())
      .map(|dir| PathBuf::from(dir).join("com.shutong.desktop"))
      .or_else(|| {
        std::env::var_os("USERPROFILE")
          .or_else(|| std::env::var_os("HOME"))
          .filter(|v| !v.is_empty())
          .map(|home| PathBuf::from(home).join(".shutong"))
      })
  }
  #[cfg(not(any(target_os = "macos", target_os = "windows")))]
  {
    std::env::var_os("XDG_DATA_HOME")
      .filter(|v| !v.is_empty())
      .map(|dir| PathBuf::from(dir).join("com.shutong.desktop"))
      .or_else(|| {
        std::env::var_os("HOME")
          .filter(|v| !v.is_empty())
          .map(|home| PathBuf::from(home).join(".local/share/com.shutong.desktop"))
      })
  }
}

#[cfg(desktop)] fn copy_missing(src: &Path, dst: &Path) -> std::io::Result<()> {
  if src.is_dir() {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
      let entry = entry?;
      copy_missing(&entry.path(), &dst.join(entry.file_name()))?;
    }
  } else if !dst.exists() {
    if let Some(parent) = dst.parent() {
      std::fs::create_dir_all(parent)?;
    }
    std::fs::copy(src, dst)?;
  }
  Ok(())
}

#[cfg(desktop)] fn find_legacy_repo(exe: &Path) -> Option<PathBuf> {
  let mut starts = vec![exe.to_path_buf()];
  if let Ok(cwd) = std::env::current_dir() {
    starts.push(cwd);
  }
  starts.into_iter().find_map(|start| {
    start.ancestors().find_map(|p| {
      let root = if p.is_file() { p.parent()? } else { p };
      (root.join("data/memory.db").exists() && root.join("desktop/kernel.db").exists())
        .then(|| root.to_path_buf())
    })
  })
}

#[cfg(desktop)] fn prepare_persistent_data(exe: &Path) {
  if std::env::var_os("ST_HOME").is_some() {
    return;
  }
  let Some(dst) = persistent_data_dir() else { return };
  // Respect an existing ~/.shutong installation when App Support has no DBs yet,
  // keeping CLI, kernel, and desktop aligned on the same data root & .upgrade.lock.
  let dir_has_data = |d: &Path| {
    d.join("kernel.db").is_file()
      || d.join("memory.db").is_file()
      || d.join("config.json").is_file()
  };
  let app_has_data = dir_has_data(&dst);
  let dot_shutong_has_data = std::env::var_os("HOME")
    .filter(|h| !h.is_empty())
    .map(|h| dir_has_data(&PathBuf::from(h).join(".shutong")))
    .unwrap_or(false);
  if !app_has_data && dot_shutong_has_data {
    return;
  }
  if let Err(e) = std::fs::create_dir_all(&dst) {
    eprintln!("[data] Failed to create persistent directory {}: {e}", dst.display());
    return;
  }
  if let Some(repo) = find_legacy_repo(exe) {
    let legacy_data = repo.join("data");
    // 只迁移桌面端运行与记忆恢复所需资产；评测缓存和历史索引可重建，不复制数 GB 垃圾。
    // entities.db 必须保留在清单：repo→App 跨版本直达（≤ 未跑过 v8）时真相列/kg_ledger
    // 只在 entities.db 里，漏搬=永久丢失；已迁移用户源文件已改名，copy_missing 天然 no-op。
    for rel in [
      "memory.db", "entities.db", "queue.db", "usage.db", "config.json", "llm.json",
      "tokens.json", "model_slots.json", "wiki",
      "models/Qwen3-Embedding-0.6B-Q4_K_M-imat.gguf",
    ] {
      if let Err(e) = copy_missing(&legacy_data.join(rel), &dst.join(rel)) {
        if legacy_data.join(rel).exists() {
          eprintln!("[data] Failed to migrate legacy {rel}: {e}");
        }
      }
    }
    if let Ok(entries) = std::fs::read_dir(&legacy_data) {
      for entry in entries.flatten() {
        let name = entry.file_name();
        if name.to_string_lossy().starts_with("briefing-") {
          let _ = copy_missing(&entry.path(), &dst.join(name));
        }
      }
    }
    if let Err(e) = copy_missing(&repo.join("desktop/kernel.db"), &dst.join("kernel.db")) {
      eprintln!("[data] Failed to migrate legacy kernel.db: {e}");
    }
  }
  std::env::set_var("ST_HOME", &dst);
  std::env::set_var("ST_KERNEL_DB", dst.join("kernel.db"));
}

#[cfg(desktop)] fn port_alive(port: u16) -> bool {
    TcpStream::connect(("127.0.0.1", port)).is_ok()
}

/// BIN 自检补齐：生产 BIN 三件套（st-kernel/st-cli/st-mcp）放在
/// 持久目录 bin/ 下、内核由 launchd（KeepAlive）从那里启动，该目录曾被整个删除。
/// 实测：launchd 对缺失的可执行文件每 ~10 秒自行重试，文件补回去后 3 秒内自动拉起
/// 故此处只补文件，不做任何 launchctl 调用（launchd 自己会把内核带回来）。
/// 对三件逐个处理：bin_dir 已有 → 跳过（不覆盖现状；只认「在不在」——已存在但损坏的文件
/// 不在自检范围，那类问题由换装脚本 scripts/deploy_kernel.sh 的验签与标记串检查兜底）；
/// 包内没有（或非文件，App 包半装形态）→ 跳过；否则复制到 `<name>.new` 再 rename 原子
/// 落位——中断不会留下半截文件被下次启动误判为已存在。返回实际补齐的名字列表（按处理
/// 顺序）；单件出错带上文件名上抛交调用方记日志（此前已补齐的件完整无害）。
/// 包内 adhoc 签名的 sidecar 复制到别处 codesign 仍通过（已实测），纯复制即可，无需重签。
#[cfg(desktop)]
fn restore_missing_bins(bundle_dir: &Path, bin_dir: &Path) -> std::io::Result<Vec<&'static str>> {
    std::fs::create_dir_all(bin_dir)?;
    let mut restored = Vec::new();
    for name in ["st-kernel", "st-cli", "st-mcp"] {
        let dst = bin_dir.join(name);
        if dst.exists() { continue; }
        let src = bundle_dir.join(name);
        if !src.is_file() { continue; }
        let tmp = bin_dir.join(format!("{name}.new"));
        if let Err(e) = std::fs::copy(&src, &tmp).and_then(|_| std::fs::rename(&tmp, &dst)) {
            let _ = std::fs::remove_file(&tmp);
            return Err(std::io::Error::new(e.kind(), format!("{name}: {e}")));
        }
        restored.push(name);
    }
    Ok(restored)
}

#[cfg(desktop)]
#[derive(Debug, PartialEq, Eq)]
enum BinSyncOutcome {
    UpToDate,
    Installed(Vec<&'static str>),
    Repaired(Vec<&'static str>),
    Upgraded { from: String, to: String },
    Adopted,
    SkippedDowngrade { installed: String, bundled: String },
    SkippedUnverifiedExisting,
    PartialBundleFallback(Vec<&'static str>),
}

#[cfg(desktop)]
fn io_err(msg: impl Into<String>) -> std::io::Error {
    std::io::Error::other(msg.into())
}

#[cfg(desktop)]
fn bundle_manifest_build_id(dir: &Path) -> Option<String> {
    BundleManifest::read(dir).and_then(|m| m.build_id)
}

#[cfg(desktop)]
fn stage_and_swap_all_three(
    bundle_dir: &Path,
    bin_dir: &Path,
    bundled: &BundleManifest,
) -> std::io::Result<()> {
    // Phase 1: stage all 3 into .new and verify size + sha256 before touching live binaries.
    let mut staged: Vec<(&'static str, PathBuf, PathBuf, PathBuf)> = Vec::with_capacity(3);
    for name in BIN_NAMES {
        let src = bundle_dir.join(name);
        let dst = bin_dir.join(name);
        let tmp = bin_dir.join(format!("{name}.new"));
        let bak = bin_dir.join(format!("{name}.bak"));
        let _ = std::fs::remove_file(&tmp);
        if let Err(e) = std::fs::copy(&src, &tmp) {
            for (_, _, t, _) in &staged {
                let _ = std::fs::remove_file(t);
            }
            let _ = std::fs::remove_file(&tmp);
            return Err(std::io::Error::new(e.kind(), format!("{name} stage copy: {e}")));
        }
        let actual = shutong_upgrade::sha256_file(&tmp).map_err(|e| io_err(format!("{name}: {e}")))?;
        if let Some(exp) = bundled.bins.get(name) {
            if actual != *exp {
                for (_, _, t, _) in &staged {
                    let _ = std::fs::remove_file(t);
                }
                let _ = std::fs::remove_file(&tmp);
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("{name} staged checksum mismatch"),
                ));
            }
        }
        staged.push((name, dst, tmp, bak));
    }

    // Phase 2: move existing binaries to .bak (for rollback), then move .new into place.
    let mut backed_up: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut swapped: Vec<PathBuf> = Vec::new();
    for (name, dst, tmp, bak) in &staged {
        if dst.exists() {
            let _ = std::fs::remove_file(bak);
            if let Err(e) = std::fs::rename(dst, bak) {
                for s in &swapped {
                    let _ = std::fs::remove_file(s);
                }
                for (orig, b) in backed_up.iter().rev() {
                    let _ = std::fs::rename(b, orig);
                }
                for (_, _, t, _) in &staged {
                    let _ = std::fs::remove_file(t);
                }
                return Err(std::io::Error::new(e.kind(), format!("{name} backup rename: {e}")));
            }
            backed_up.push((dst.clone(), bak.clone()));
        }
        if let Err(e) = std::fs::rename(tmp, dst) {
            for s in &swapped {
                let _ = std::fs::remove_file(s);
            }
            for (orig, b) in backed_up.iter().rev() {
                let _ = std::fs::rename(b, orig);
            }
            for (_, _, t, _) in &staged {
                let _ = std::fs::remove_file(t);
            }
            return Err(std::io::Error::new(e.kind(), format!("{name} swap rename: {e}")));
        }
        swapped.push(dst.clone());
    }

    // Phase 3: write manifest and remove .bak only after all 3 binaries are in place.
    if let Err(e) = bundled.write(bin_dir).map_err(io_err) {
        for s in &swapped {
            let _ = std::fs::remove_file(s);
        }
        for (orig, b) in backed_up.iter().rev() {
            let _ = std::fs::rename(b, orig);
        }
        return Err(e);
    }
    for (_, bak) in backed_up {
        let _ = std::fs::remove_file(bak);
    }
    Ok(())
}

#[cfg(desktop)]
fn upgrade_lock_is_active(lock_path: &Path) -> bool {
    matches!(
        shutong_upgrade::inspect_lock(lock_path, shutong_upgrade::now_unix()),
        shutong_upgrade::LockStatus::Active(_)
    )
}

#[cfg(desktop)]
fn upgrade_lock_paths_to_check() -> Vec<PathBuf> {
    let mut paths = vec![shutong_upgrade::UpgradePaths::from_env().lock_path()];
    if let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) {
        let legacy = PathBuf::from(home)
            .join(".shutong")
            .join("backups")
            .join("upgrades")
            .join(shutong_upgrade::UPGRADE_LOCK_FILE);
        if !paths.contains(&legacy) {
            paths.push(legacy);
        }
    }
    paths
}

#[cfg(desktop)]
fn sync_bundle_bins_locked(
    bundle_dir: &Path,
    bin_dir: &Path,
    bundle_version: &str,
    primary_lock_dir: &Path,
    secondary_lock_paths: &[PathBuf],
) -> std::io::Result<Option<BinSyncOutcome>> {
    if secondary_lock_paths.iter().any(|p| upgrade_lock_is_active(p)) {
        return Ok(None);
    }
    let Ok((mut guard, _)) = shutong_upgrade::acquire_lock(
        primary_lock_dir,
        "startup_sync",
        "",
        shutong_upgrade::DEFAULT_LOCK_TTL_SECS,
        true,
    ) else {
        return Ok(None);
    };
    if secondary_lock_paths.iter().any(|p| upgrade_lock_is_active(p)) {
        guard.release();
        return Ok(None);
    }
    let outcome = sync_bundle_bins(bundle_dir, bin_dir, bundle_version);
    guard.release();
    outcome.map(Some)
}

/// Consistent 3-binary lifecycle manager:
/// - partial/incomplete bundle falls back to `restore_missing_bins` (never clobbers live bins);
/// - fresh install atomically stages & installs all 3 + writes `.bundle-manifest.json`;
/// - newer bundled version upgrades atomically with backup & rollback;
/// - older bundled version refuses silent downgrade;
/// - same version is a zero-write no-op when hashes match, repairs missing files,
///   and detects same-version rebuilt content when live bins still match the manifest;
/// - preserves `build_id` from bundle/existing manifest;
/// - never touches databases, corpus, config, or credentials.
#[cfg(desktop)]
fn sync_bundle_bins(
    bundle_dir: &Path,
    bin_dir: &Path,
    bundle_version: &str,
) -> std::io::Result<BinSyncOutcome> {
    std::fs::create_dir_all(bin_dir)?;
    let bundled_bid = bundle_manifest_build_id(bundle_dir);
    let Some(bundled) = BundleManifest::from_dir(bundle_dir, bundle_version, bundled_bid.clone())
        .map_err(io_err)?
    else {
        let restored = restore_missing_bins(bundle_dir, bin_dir)?;
        return Ok(BinSyncOutcome::PartialBundleFallback(restored));
    };

    let present_count = BIN_NAMES.iter().filter(|n| bin_dir.join(n).is_file()).count();
    if present_count == 0 {
        stage_and_swap_all_three(bundle_dir, bin_dir, &bundled)?;
        return Ok(BinSyncOutcome::Installed(BIN_NAMES.to_vec()));
    }

    if let Some(installed) = BundleManifest::read(bin_dir) {
        let Some(ord) = compare_semver(bundle_version, &installed.version) else {
            return Ok(BinSyncOutcome::SkippedUnverifiedExisting);
        };
        if ord == std::cmp::Ordering::Less {
            return Ok(BinSyncOutcome::SkippedDowngrade {
                installed: installed.version,
                bundled: bundle_version.to_string(),
            });
        }
        if ord == std::cmp::Ordering::Greater {
            let from = installed.version;
            stage_and_swap_all_three(bundle_dir, bin_dir, &bundled)?;
            return Ok(BinSyncOutcome::Upgraded {
                from,
                to: bundle_version.to_string(),
            });
        }
        // Same version: check missing, identical, rebuilt-same-version, or externally replaced.
        let preserved_bid = installed.build_id.clone().or(bundled_bid);
        if present_count < BIN_NAMES.len() {
            let restored = restore_missing_bins(bundle_dir, bin_dir)?;
            if let Ok(Some(cur)) = BundleManifest::from_dir(bin_dir, bundle_version, preserved_bid) {
                let _ = cur.write(bin_dir);
            }
            return Ok(BinSyncOutcome::Repaired(restored));
        }
        let disk = BundleManifest::from_dir(bin_dir, &installed.version, preserved_bid)
            .map_err(io_err)?;
        if let Some(ref d) = disk {
            if d.bins == bundled.bins {
                return Ok(BinSyncOutcome::UpToDate);
            }
            if d.bins == installed.bins {
                stage_and_swap_all_three(bundle_dir, bin_dir, &bundled)?;
                return Ok(BinSyncOutcome::Upgraded {
                    from: format!("{} (prev-build)", installed.version),
                    to: format!("{} (new-build)", bundle_version),
                });
            }
        }
        return Ok(BinSyncOutcome::SkippedUnverifiedExisting);
    }

    // No manifest yet (legacy 0.6.237 installation).
    if present_count < BIN_NAMES.len() {
        let restored = restore_missing_bins(bundle_dir, bin_dir)?;
        if let Ok(Some(cur)) = BundleManifest::from_dir(bin_dir, bundle_version, bundled_bid) {
            if cur.bins == bundled.bins {
                let _ = cur.write(bin_dir);
            }
        }
        return Ok(BinSyncOutcome::Repaired(restored));
    }
    if let Some(disk) = BundleManifest::from_dir(bin_dir, bundle_version, bundled_bid)
        .map_err(io_err)?
    {
        if disk.bins == bundled.bins {
            bundled.write(bin_dir).map_err(io_err)?;
            return Ok(BinSyncOutcome::Adopted);
        }
    }
    // Never execute an unmanifested legacy binary to probe its version:
    // older st-kernel builds run init_empty_storage() before parsing CLI flags.
    Ok(BinSyncOutcome::SkippedUnverifiedExisting)
}

#[cfg(desktop)]
fn fetch_runtime_info() -> Option<(u64, Option<String>)> {
    use std::io::{Read, Write};
    let mut conn = TcpStream::connect_timeout(
        &"127.0.0.1:8431".parse().unwrap(),
        Duration::from_secs(2),
    )
    .ok()?;
    let _ = conn.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = conn.set_write_timeout(Some(Duration::from_secs(3)));
    conn.write_all(b"GET /api/runtime HTTP/1.0\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
        .ok()?;
    let mut response = String::new();
    conn.take(16384).read_to_string(&mut response).ok()?;
    let (_, body) = response.split_once("\r\n\r\n")?;
    let v: serde_json::Value = serde_json::from_str(body).ok()?;
    let api_version = v["api_version"].as_u64()?;
    let version = v["version"].as_str().map(str::to_string);
    Some((api_version, version))
}

// ═══ ：客户端模式——本机不跑内核，WebView 直连远端主机（client.json 在场即启用）═══
// 形态：st-cli connect / App 内「连接远端」表单写 ~/.shutong/client.json（0600）→
// 重启后壳层不启动本地内核，探测远端身份定界面：owner → {base}/ui 完整面；身份 → {base}/remote 轻量面。
// 远端域无 IPC 权限（capabilities 只授予 127.0.0.1:8431），断开远端走托盘菜单（壳层 Rust 侧）。

#[cfg(desktop)]
fn client_config_file() -> Option<PathBuf> {
    std::env::var_os("ST_CLIENT_CONFIG").map(PathBuf::from).or_else(|| {
        std::env::var_os("HOME").map(|h| Path::new(&h).join(".shutong").join("client.json"))
    })
}

#[cfg(desktop)]
#[cfg(desktop)]
pub(crate) fn is_client_mode() -> bool {
  client_mode_config().is_some()
}

fn client_mode_config() -> Option<(String, Option<String>)> {
    let v: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(client_config_file()?).ok()?).ok()?;
    let base = v["base"].as_str()?.trim_end_matches('/').to_string();
    // 与写路径同校验，防畸形 scheme 借道 http 前缀（后果仅落到离线页，属对齐加固）
    if !base.starts_with("https://") && !base.starts_with("http://") { return None }
    Some((base, v["key"].as_str().map(str::to_string)))
}

/// 探测远端身份：Some((role, user)) 决定加载面；None = 不可达/无效 key → 错误页
#[cfg(desktop)]
fn probe_remote_role(base: &str, key: Option<&str>) -> Option<(String, String)> {
    // redirects(0)：不跟随重定向——防对端 302 把 x-shutong-key 头带往第三方主机
    let mut req = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(8))
        .redirects(0)
        .build()
        .get(&format!("{base}/remote-api/v1/whoami"));
    if let Some(k) = key.filter(|k| !k.is_empty()) {
        req = req.set("x-shutong-key", k);
    }
    let v: serde_json::Value = req.call().ok()?.into_json().ok()?;
    if v["ok"].as_bool() != Some(true) { return None }
    Some((v["role"].as_str()?.to_string(), v["user"].as_str()?.to_string()))
}

/// 客户端模式错误/离线页（data URL，纯 JS 重试——非 http origin 无 IPC，保持纯静态）
#[cfg(desktop)]
fn client_offline_page(base: &str) -> String {
    let esc = base.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;");
    let title = tr("Cannot Connect to Remote Host", "无法连接远端主机");
    let desc = tr(
        "Client mode is enabled (~/.shutong/client.json). Check network and remote server, or choose \"Disconnect Remote\" in the tray menu to return to local mode.",
        "客户端模式已启用（~/.shutong/client.json）。请检查网络与远端服务；托盘菜单「断开远端」可回到本地模式。",
    );
    let btn = tr("Retry", "重试");
    let html = format!(
        r#"<!doctype html><meta charset="utf-8"><body style="font:-apple-system 14px;display:flex;align-items:center;justify-content:center;height:100vh;margin:0;background:#f6f7f8">
<div style="text-align:center;max-width:420px">
<h3 id="t" style="margin:0 0 8px">{title}</h3>
<p style="color:#666;margin:0 0 16px;word-break:break-all">{esc}</p>
<p id="d" style="color:#666;font-size:12px;margin:0 0 16px">{desc}</p>
<button id="b" onclick="location.reload()" style="padding:8px 22px;border:1px solid #ccc;border-radius:8px;background:#fff">{btn}</button>
</div></body>"#);
    format!("data:text/html;charset=utf-8,{}", urlencode_min(&html))
}

#[cfg(desktop)]
fn client_connecting_page(base: &str) -> String {
    let esc = base.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;");
    let title = tr("Connecting to Remote Host…", "正在连接远端主机…");
    let desc = tr(
        "Identity probe usually takes a few seconds. If unresponsive, check your network or use \"Disconnect Remote\" from the tray menu to return to local mode.",
        "身份探测通常需要数秒；若长时间无响应请检查网络，或用托盘菜单「断开远端」回到本地模式。",
    );
    let html = format!(
        r#"<!doctype html><meta charset="utf-8"><body style="display:flex;align-items:center;justify-content:center;height:100vh;margin:0;background:#f6f7f8;font:14px -apple-system">
<div style="text-align:center;max-width:420px">
<h3 id="t" style="margin:0 0 8px">{title}</h3>
<p style="color:#666;margin:0 0 12px;word-break:break-all">{esc}</p>
<p id="d" style="color:#888;font-size:12px;margin:0 0 16px">{desc}</p>
</div></body>"#);
    format!("data:text/html;charset=utf-8,{}", urlencode_min(&html))
}

fn urlencode_min(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// 写 client.json（0600 先行防半程窗口——与 st-cli connect 同惯例）。AuthGate「连接远端」表单调用。
#[cfg(desktop)]
#[tauri::command]
async fn write_client_config(base: String, key: String, user: String, role: String, spaces: Vec<String>)
    -> Result<(), String> {
    use std::io::Write;
    let base = base.trim_end_matches('/').to_string();
    if !base.starts_with("https://") && !base.starts_with("http://") {
        return Err(tr("Server URL must start with http(s)://", "服务器地址须为 http(s)://").into());
    }
    if key.trim().is_empty() { return Err(tr("Identity key cannot be empty", "身份密钥不能为空").into()); }
    let space = spaces.first().cloned().unwrap_or_default();
    let cfg = serde_json::json!({
        "base": base, "key": key.trim(), "user": user, "role": role,
        "spaces": spaces, "space": space,
        "connected_at": std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or_default(),
    });
    let body = serde_json::to_string_pretty(&cfg).unwrap_or_default();
    let Some(path) = client_config_file() else { return Err(tr("Unable to locate client.json path", "无法定位 client.json 路径").into()) };
    if let Ok(prev) = std::fs::read_to_string(&path) {
        if let Ok(pc) = serde_json::from_str::<serde_json::Value>(&prev) {
            if pc["base"].as_str().is_some() && pc["base"] == cfg["base"] {
                let rank = |r: &str| match r { "viewer" => 0, "member" => 1, "admin" => 2, _ => 0 };
                let prev_role = pc["role"].as_str().unwrap_or("viewer");
                let prev_spaces: Vec<String> = pc["spaces"].as_array().map(|xs| xs.iter()
                    .filter_map(|v| v.as_str()).map(str::to_string).collect()).unwrap_or_default();
                let escalated = rank(&role) > rank(prev_role)
                    || spaces.iter().any(|s| !prev_spaces.contains(s));
                if escalated {
                    let prev_s = prev_spaces.join(",");
                    let new_s = spaces.join(",");
                    let msg = tr(
                        "Server claim escalation (pinned {prev_role}/{prev_s} -> claimed {role}/{new_s}), update rejected. If re-authorized by owner, delete client.json and reconnect.",
                        "服务端声明抬升（钉住 {prev_role}/{prev_s} → 声明 {role}/{new_s}），已拒绝更新。若确为主人重新授权，请删除 client.json 后重连。",
                    );
                    return Err(
                        msg.replace("{prev_role}", prev_role)
                            .replace("{prev_s}", &prev_s)
                            .replace("{role}", &role)
                            .replace("{new_s}", &new_s),
                    );
                }
            }
        }
    }
    if let Some(dir) = path.parent() { std::fs::create_dir_all(dir).map_err(|e| e.to_string())?; }
    #[cfg(unix)]
    {
      use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
      // F-：原子写——同目录 tmp 写全量 + fsync 落盘 + rename 原子替换目标。
      // 旧实现 truncate+write 直写目标：半程崩溃会把 client.json 截成残页，
      // client_mode_config 解析失败静默返回 None → 客户端模式无声退化成本地模式。
      // tmp 与目标同目录（同文件系统）保证 rename 原子；残页最坏留在 .tmp，目标始终完整。
      let tmp = path.with_extension("json.tmp");
      let mut f = std::fs::OpenOptions::new()
        .write(true).create(true).truncate(true).mode(0o600)
        .open(&tmp)
        .map_err(|e| format!("{}{}: {e}", tr("Failed to write ", "写入失败："), tmp.display()))?;
      f.write_all(body.as_bytes()).map_err(|e| e.to_string())?;
      // fsync 后再 rename：掉电窗口内最坏情况=旧 client.json 原样保留，不出现半写目标
      f.sync_all().map_err(|e| e.to_string())?;
      drop(f);
      std::fs::rename(&tmp, &path).map_err(|e| e.to_string())?;
      // rename 继承 tmp 创建时的 0o600；仍无条件收敛一次——
      // 防止手建/旧工具留下的宽松权限把明文 key 留在 world-readable 文件里
      std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).map_err(|e| e.to_string())?;
    }
    #[cfg(not(unix))]
    { std::fs::write(&path, &body).map_err(|e| e.to_string())?; }
    Ok(())
}

#[cfg(desktop)]
#[tauri::command]
async fn restart_app(handle: tauri::AppHandle) -> Result<(), String> {
    handle.restart();
    #[allow(unreachable_code)]
    Ok(())
}

// 只按公开 API 协议判断兼容性。build_id 仍用于诊断，但日常迭代不应因此封锁页面和更新按钮。
#[cfg(desktop)] fn kernel_compatible() -> bool {
  use std::io::{Read, Write};
  let Ok(mut conn) = TcpStream::connect_timeout(
    &"127.0.0.1:8431".parse().unwrap(), Duration::from_secs(2)) else { return false };
  let _ = conn.set_read_timeout(Some(Duration::from_secs(3)));
  let _ = conn.set_write_timeout(Some(Duration::from_secs(3)));
  if conn.write_all(b"GET /api/runtime HTTP/1.0\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n").is_err() { return false }
  let mut response = String::new();
  if conn.take(16384).read_to_string(&mut response).is_err() { return false }
  response.split_once("\r\n\r\n")
    .and_then(|(_, body)| serde_json::from_str::<serde_json::Value>(body).ok())
    .and_then(|v| v["api_version"].as_u64())
    .map(|version| version == 1).unwrap_or(false)
}

#[cfg(desktop)]
pub fn run() {
  // 按本进程 exe 定位内核（不依赖 cwd）：bundle=同目录 sidecar；开发=仓根 target/{debug,release}（保留旧 desktop/target 兼容回落）
  let exe_dir = std::env::current_exe().ok()
    .and_then(|p| p.parent().map(|d| d.to_path_buf()));
  let exe = exe_dir
    .as_ref()
    .map(|d| {
      [
        d.join("st-kernel"),
        d.join("../../../../target/debug/st-kernel"),
        d.join("../../../../target/release/st-kernel"),
        d.join("../../../target/debug/st-kernel"),
        d.join("../../../target/release/st-kernel"),
      ]
      .into_iter()
      .find(|p| p.exists())
    })
    .flatten()
    .unwrap_or_else(|| std::path::PathBuf::from("st-kernel"));

  // 数据根与库位置：优先沿用已有环境变量；仓库开发形态自动推导
  //（内核在 <repo>/target/{debug,release}/ → repo=<repo>；兼容旧 <repo>/desktop/target/{debug,release}/）
  let exe_abs = std::fs::canonicalize(&exe).unwrap_or_else(|_| exe.clone());
  let repo_root = exe_abs.parent()
    .and_then(|p| p.parent())
    .and_then(|p| p.parent())
    .and_then(|candidate| {
      if candidate.join("Cargo.toml").is_file() && candidate.join("apps/kernel/Cargo.toml").is_file() {
        Some(candidate.to_path_buf())
      } else {
        candidate.parent().map(|p| p.to_path_buf())
      }
    });
  let dev_data = repo_root.as_ref().map(|repo| repo.join("data"));
  let dev_legacy_kdb = repo_root.as_ref().map(|repo| repo.join("desktop/kernel.db"));
  let dev_data_kdb = repo_root.as_ref().map(|repo| repo.join("data/kernel.db"));
  let has_legacy_kdb = dev_legacy_kdb.as_ref().map(|d| d.is_file()).unwrap_or(false);
  let has_data_kdb = dev_data_kdb.as_ref().map(|d| d.is_file()).unwrap_or(false);
  let dev_kernel_db = match (has_legacy_kdb, has_data_kdb) {
    (true, true) => {
      if std::env::var_os("ST_KERNEL_DB").is_none() {
        eprintln!(
          "[data] Multiple repo kernel databases detected (desktop/kernel.db and data/kernel.db); set ST_KERNEL_DB explicitly. Skipping automatic overwrite or migration."
        );
      }
      None
    }
    (true, false) => dev_legacy_kdb,
    (false, true) => dev_data_kdb,
    (false, false) => None,
  };
  let repo_layout = dev_data.as_ref().map(|d| d.join("config.json").exists()).unwrap_or(false)
    && dev_kernel_db.is_some();
  if !repo_layout {
    prepare_persistent_data(&exe_abs);
    if let Some(bundle_dir) = exe_abs.parent().map(|p| p.to_path_buf()) {
      let upgrade_paths = shutong_upgrade::UpgradePaths::from_env();
      let bin_dir = upgrade_paths.bin_dir.clone();
      let primary_lock_path = upgrade_paths.lock_path();
      let secondary_locks: Vec<PathBuf> = upgrade_lock_paths_to_check()
        .into_iter()
        .filter(|p| p != &primary_lock_path)
        .collect();
      match sync_bundle_bins_locked(
        &bundle_dir,
        &bin_dir,
        env!("CARGO_PKG_VERSION"),
        &upgrade_paths.lock_dir,
        &secondary_locks,
      ) {
        Ok(None) => {
          eprintln!("[data] Active .upgrade.lock detected; skipping startup binary sync");
        }
        Ok(Some(outcome)) => match outcome {
        BinSyncOutcome::UpToDate => {}
        BinSyncOutcome::Installed(names) => {
          eprintln!("[data] Installed bundled binaries: {} -> {}", names.join(", "), bin_dir.display());
        }
        BinSyncOutcome::Repaired(names) if !names.is_empty() => {
          eprintln!("[data] Restored missing binaries at startup: {} -> {}", names.join(", "), bin_dir.display());
        }
        BinSyncOutcome::Repaired(_) => {}
        BinSyncOutcome::Upgraded { from, to } => {
          eprintln!("[data] Upgraded bundled binaries atomically: {from} -> {to} ({})", bin_dir.display());
        }
        BinSyncOutcome::Adopted => {
          eprintln!("[data] Adopted active binary manifest ({})", bin_dir.display());
        }
        BinSyncOutcome::SkippedDowngrade { installed, bundled } => {
          eprintln!("[data] Refused silent binary downgrade: active {installed} > bundled {bundled}");
        }
        BinSyncOutcome::SkippedUnverifiedExisting => {
          eprintln!("[data] Kept unverified active binaries (skipping silent overwrite); run scripts/deploy_kernel.sh to replace");
        }
        BinSyncOutcome::PartialBundleFallback(names) if !names.is_empty() => {
          eprintln!("[data] Partial bundle fallback, restored missing binaries: {} -> {}", names.join(", "), bin_dir.display());
        }
        BinSyncOutcome::PartialBundleFallback(_) => {}
        },
        Err(e) => eprintln!("[data] Startup binary sync failed ({}): {e}", bin_dir.display()),
      }
    }
  }
  if repo_layout {
    if std::env::var_os("ST_HOME").is_none() {
      if let Some(d) = dev_data.as_ref() {
        std::env::set_var("ST_HOME", d);
      }
    }
    if std::env::var_os("ST_KERNEL_DB").is_none() {
      if let Some(d) = dev_kernel_db.as_ref() {
        std::env::set_var("ST_KERNEL_DB", d);
      }
    }
  }

  let mut child = None;
  let launchd_managed = cfg!(target_os = "macos")
    && std::env::var_os("HOME")
      .map(|h| {
        std::path::Path::new(&h)
          .join("Library")
          .join("LaunchAgents")
          .join("shutong.kernel.plist")
          .exists()
      })
      .unwrap_or(false);
  // 客户端模式——client.json 在场则完全不启动/等待本地内核，直接进入远端连接流程
  let client_mode = client_mode_config();
  if client_mode.is_none() {
    // launchd 已接管内核（plist 在场）则不再自起子内核——根治双实例与端口互抢；
    // 仅在等待超时端口仍不可用时回退自起（服务未装/被禁场景）。
    if launchd_managed && !port_alive(8431) {
      // launchd 在装时只等待不自起——断电冷启动 launchd 代理可能 >10s 才起，
      // 原回退自起的子内核会抢占 8431（AppSupport 空数据），而正式内核按 让位
      // 逻辑永久让位（断电事故观测表明要求 root 重初始化 + 双实例连环 Metal
      // abort）。延长等待至 90s；仍未起则保持无内核态由 UI 提示重试。服务未装场景走
      // launchd_managed=false 的原自起路径，行为不变。
      for _ in 0..450 {
        if port_alive(8431) { break }
        std::thread::sleep(Duration::from_millis(200));
      }
    }
    if !port_alive(8431) && !launchd_managed {
      if let Ok(c) = Command::new(&exe)
        .arg("serve")
        .env("ST_SHELL_CHILD", "1")
        .stdin(std::process::Stdio::piped())
        .spawn()
      {
        child = Some(c);
        // 等内核起来（webui 就绪）再开窗口，避免白屏
        for _ in 0..50 {
          if port_alive(8431) {
            break;
          }
          std::thread::sleep(Duration::from_millis(200));
        }
      }
    }
  }

  let compatible_kernel = if client_mode.is_some() {
    true
  } else {
    match fetch_runtime_info() {
      Some((api_v, running_ver)) => {
        if let Some(rv) = running_ver.as_deref() {
          if rv != env!("CARGO_PKG_VERSION") {
            eprintln!(
              "[runtime] Running kernel version ({rv}) differs from desktop App ({}); consider restarting the kernel or running scripts/deploy_kernel.sh.",
              env!("CARGO_PKG_VERSION")
            );
          }
        }
        api_v == 1
      }
      None => kernel_compatible(),
    }
  };
  tauri::Builder::default()
    .on_page_load(move |window, _| {
      if !compatible_kernel {
        let banner_text = tr(
          "Local kernel protocol does not match this App version. You can continue using the page, or click \"Check for Updates\" in the top-right and restart the Shutong service.",
          "本地服务协议与当前 App 不一致。页面仍可使用，请点击右上角“检查更新”；更新后若仍提示，再重启 Shutong 本地服务。",
        );
        let banner_js = serde_json::to_string(banner_text)
          .unwrap_or_else(|_| "\"Local kernel protocol mismatch.\"".to_string());
        let script = format!(
          "addEventListener('DOMContentLoaded',()=>{{if(document.getElementById('st-compat-banner'))return;const n=document.createElement('div');n.id='st-compat-banner';n.setAttribute('role','alert');n.style.cssText='position:sticky;top:0;z-index:9999;padding:10px 16px;background:#fff3cd;color:#684f00;border-bottom:1px solid #ead58b;font:13px -apple-system';n.textContent={banner_js};document.body.prepend(n)}},{{once:true}})"
        );
        let _ = window.eval(&script);
      }
    })
    .plugin(tauri_plugin_updater::Builder::new().build())
    .plugin(tauri_plugin_autostart::init(
        tauri_plugin_autostart::MacosLauncher::LaunchAgent,
        None,
    ))
    .invoke_handler(tauri::generate_handler![
      check_desktop_update,
      install_desktop_update,
      write_client_config,
      restart_app,
      upgrade::upgrade_get_status,
      upgrade::upgrade_set_channel,
      upgrade::upgrade_check,
      upgrade::upgrade_open_release_url,
      upgrade::upgrade_preflight,
      upgrade::upgrade_apply,
      upgrade::upgrade_download_and_install,
      upgrade::upgrade_list_restore_points,
      upgrade::upgrade_rollback,
      upgrade::upgrade_delete_restore_point,
      upgrade::backup_get_status,
      upgrade::backup_run_now,
      upgrade::backup_verify_latest
    ])
    .manage(ManagedKernelState {
      child: Arc::new(Mutex::new(child)),
      launchd_managed,
      bin_dir: shutong_upgrade::UpgradePaths::from_env().bin_dir,
      exe_path: exe_abs.clone(),
    })
    .manage(upgrade::BackupTaskState::default())
    .on_window_event(|w, e| {
      // S7-3：关窗=隐藏到菜单栏托盘（后台常驻）；真退出走托盘菜单/Cmd+Q
      if let tauri::WindowEvent::CloseRequested { api, .. } = e {
        let _ = w.hide();
        api.prevent_close();
      }
      if let tauri::WindowEvent::Destroyed = e {
        if let Some(p) = w.app_handle().try_state::<ManagedKernelState>() {
          if let Ok(mut g) = p.child.lock() {
            if let Some(c) = g.as_mut() {
              let _ = c.kill();
            }
          }
        }
      }
    })
    .setup(move |app| {
      {
        // S7-3：菜单栏托盘——左键点图标显示主窗；菜单：打开主窗 / 退出（退出会停掉子内核）
        use tauri::menu::{Menu, MenuItem};
        use tauri::tray::TrayIconBuilder;
        let open = MenuItem::with_id(app, "st-open", tr("Open Shutong", "打开 Shutong"), true, None::<&str>)?;
        let quit = MenuItem::with_id(app, "st-quit", tr("Quit Shutong", "退出 Shutong"), true, None::<&str>)?;
        let disconnect = MenuItem::with_id(app, "st-disconnect",
          tr("Disconnect Remote · Return to Local", "断开远端 · 回到本地模式"), true, None::<&str>)?;
        let menu = if client_mode.is_some() {
          Menu::with_items(app, &[&open, &disconnect, &quit])?
        } else {
          Menu::with_items(app, &[&open, &quit])?
        };
        #[cfg(target_os = "macos")]
        let tray_icon = tauri::include_image!("icons/tray-template.png");
        #[cfg(not(target_os = "macos"))]
        let tray_icon = app.default_window_icon().unwrap().clone();
        TrayIconBuilder::with_id("st-tray")
          .icon(tray_icon)
          .icon_as_template(cfg!(target_os = "macos"))
          .tooltip(tr("Shutong · Working Memory", "Shutong · 工作记忆"))
          .menu(&menu)
          .show_menu_on_left_click(false)
          .on_tray_icon_event(|tray, ev| {
            if matches!(ev, tauri::tray::TrayIconEvent::Click { button: tauri::tray::MouseButton::Left, button_state: tauri::tray::MouseButtonState::Up, .. }) {
              if let Some(w) = tray.app_handle().get_webview_window("main") {
                let _ = w.show();
                let _ = w.set_focus();
              }
            }
          })
          .on_menu_event(|app, ev| match ev.id.as_ref() {
            "st-open" => {
              if let Some(w) = app.get_webview_window("main") {
                let _ = w.show();
                let _ = w.set_focus();
              }
            }
            "st-disconnect" => {
              // 客户端模式断开——删 client.json 重启回本地（本地未初始化则出向导）
              if let Some(p) = client_config_file() {
                let _ = std::fs::remove_file(p);
              }
              app.restart();
            }
            "st-quit" => {
              if let Some(p) = app.try_state::<ManagedKernelState>() {
                if let Ok(mut g) = p.child.lock() {
                  if let Some(c) = g.as_mut() { let _ = c.kill(); }
                }
              }
              app.exit(0);
            }
            _ => {}
          })
          .build(app)?;
      }
      {
        use tauri_plugin_log::{Target, TargetKind};
        let logs_dir = std::env::var("ST_HOME")
          .ok()
          .map(|s| s.trim().to_string())
          .filter(|s| !s.is_empty())
          .map(|p| PathBuf::from(p).join("logs"))
          .or_else(|| persistent_data_dir().map(|d| d.join("logs")))
          .unwrap_or_else(|| std::env::temp_dir().join("shutong-logs"));
        let _ = std::fs::create_dir_all(&logs_dir);
        let _ = app.handle().plugin(
          tauri_plugin_log::Builder::default()
            .level(log::LevelFilter::Info)
            .targets([Target::new(TargetKind::Folder {
              path: logs_dir,
              file_name: Some("app".into()),
            })])
            .build(),
        );
      }
      // 客户端模式统一进 /ui 完整面（用户主诉「所有功能都能看到」——
      // 把身份 key 导去 /remote 轻量面，功能落差太大）：
      // owner 主 key：?key= 免密直进（api.ts 进入即转存 localStorage+剥参数，主 key 不留 URL/历史）。
      // 注意：这是对 「主 key 不进 URL」安全决策的显式回退——
      // 代价=反代/边缘日志与剥参前窗口的暴露面，换来 owner 客户端免密体验；
      // kernel http_log 只记 path 不记 query，本机无残余
      // 身份 key（viewer/editor）：同面进入，内核 identity_api_allowed 只读白名单 +
      // 明细端点按身份空间收口（写/管理面 403，写需求走 MCP 工具面）
      // 不可达/无效 key → 离线错误页纯 JS 重试。F-：探测+导航整体挪到后台线程——
      // 同步 ureq 8s 超时曾把 setup 主线程（含托盘/窗口事件循环）一起冻住；
      // 窗口先导航到本地「连接中」占位页立即 show，探测完成后经 run_on_main_thread 异步导航。
      if let Some((base, key)) = &client_mode {
        if let Some(w) = app.get_webview_window("main") {
          // 占位页先上：data: URL 无 IPC，纯静态展示
          if let Ok(url) = client_connecting_page(base).parse::<tauri::Url>() {
            let _ = w.navigate(url);
          }
        }
        let handle = app.handle().clone();
        let base = base.clone();
        let key = key.clone();
        std::thread::spawn(move || {
          // 同步探测最多 8s：远端不可达时也只占用本工作线程，主线程保持响应
          let target = match probe_remote_role(&base, key.as_deref()) {
            Some((role, user)) => {
              let qs = match &key { Some(k) if !k.is_empty() => format!("?key={}", urlencode_min(k)), _ => String::new() };
              println!("[client] Remote identity {user} ({role}) -> {base}/ui");
              format!("{base}/ui{qs}")
            }
            None => {
              println!("[client] Remote unreachable or invalid key: {base}");
              client_offline_page(&base)
            }
          };
          // 窗口/导航操作回主线程执行（navigate 替代 eval：URL 无需 JS 字符串转义）
          let h2 = handle.clone();
          let _ = handle.run_on_main_thread(move || {
            if let Some(w) = h2.get_webview_window("main") {
              match target.parse::<tauri::Url>() {
                Ok(url) => { let _ = w.navigate(url); }
                Err(e) => eprintln!("[client] Invalid target URL ({e}): {target}"),
              }
              let _ = w.show();
              let _ = w.set_focus();
            }
          });
        });
      }
      // 更新改为页面内可见、可点击：启动不再静默下载安装或强制重启。
      // 兜底：config 窗口理应默认可见；若因任何原因（托盘 hide 后异常、系统回归）未显示，启动即强制 show。
      if let Some(w) = app.get_webview_window("main") {
        let _ = w.show();
        let _ = w.set_focus();
      }
      Ok(())
    })
    .build(tauri::generate_context!())
    .expect("error while building tauri application")
    .run(|app, event| {
      if matches!(event, tauri::RunEvent::Exit | tauri::RunEvent::ExitRequested { .. }) {
        if let Some(p) = app.try_state::<ManagedKernelState>() {
          if let Ok(mut g) = p.child.lock() {
            if let Some(c) = g.as_mut() {
              let _ = c.kill();
            }
          }
        }
      }
    });
}

// ═══ Android 客户端初始化：用户自建主机地址与密钥解析/持久化（零个人域名硬编码）═══
const MOBILE_SETUP_SENTINEL_HOST: &str = "shutong-mobile.local";
const MOBILE_SETUP_SENTINEL_PATH: &str = "/setup";

#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq)]
struct MobileParsedTarget {
  base: String,
  key: String,
  pair: Option<String>,
}

#[allow(dead_code)]
fn is_mobile_setup_sentinel(url: &tauri::Url) -> bool {
  url.host_str() == Some(MOBILE_SETUP_SENTINEL_HOST) && url.path() == MOBILE_SETUP_SENTINEL_PATH
}

#[allow(dead_code)]
fn mask_secret_hint(key: &str) -> String {
  let t = key.trim();
  if t.is_empty() {
    return String::new();
  }
  let chars: Vec<char> = t.chars().collect();
  if chars.len() > 4 {
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("••••{tail}")
  } else {
    "••••".to_string()
  }
}

#[allow(dead_code)]
fn normalize_mobile_base_url(u: &tauri::Url) -> Result<String, String> {
  let scheme = u.scheme();
  if scheme != "http" && scheme != "https" {
    return Err(tr("Host URL must start with https:// or http://", "主机地址须以 https:// 或 http:// 开头").into());
  }
  let host = u.host_str().filter(|h| !h.is_empty()).ok_or_else(|| tr("Host URL is missing a valid domain or IP", "主机地址缺少有效域名或 IP").to_string())?;
  let mut path = u.path().trim_end_matches('/').to_string();
  for suffix in ["/api/v2/remote_pair/redeem", "/ui", "/remote"] {
    if let Some(stripped) = path.strip_suffix(suffix) {
      path = stripped.trim_end_matches('/').to_string();
      break;
    }
  }
  let port_part = u.port().map(|p| format!(":{p}")).unwrap_or_default();
  Ok(format!("{scheme}://{host}{port_part}{path}"))
}

#[allow(dead_code)]
fn parse_mobile_target_input(raw_url: &str, raw_key: &str) -> Result<MobileParsedTarget, String> {
  let input = raw_url.trim();
  if !input.starts_with("https://") && !input.starts_with("http://") {
    return Err(tr("Host URL must start with https:// or http://", "主机地址须以 https:// 或 http:// 开头").into());
  }
  let u = tauri::Url::parse(input).map_err(|_| tr("Invalid host URL format; please check and retry", "主机地址格式无效，请检查后重试").to_string())?;
  let base = normalize_mobile_base_url(&u)?;

  let mut query_token: Option<String> = None;
  let mut param_pair: Option<String> = None;
  let mut param_key: Option<String> = None;
  for (k, v) in u.query_pairs() {
    let val = v.trim().to_string();
    if val.is_empty() {
      continue;
    }
    match k.as_ref() {
      "token" if query_token.is_none() => query_token = Some(val),
      "pair" if param_pair.is_none() => param_pair = Some(val),
      "key" if param_key.is_none() => param_key = Some(val),
      _ => {}
    }
  }
  if let Some(frag) = u.fragment() {
    let frag_query = frag.split_once('?').map(|(_, q)| q).unwrap_or(frag);
    if let Ok(fu) = tauri::Url::parse(&format!("http://shutong.local/?{frag_query}")) {
      for (k, v) in fu.query_pairs() {
        let val = v.trim().to_string();
        if val.is_empty() {
          continue;
        }
        match k.as_ref() {
          "token" if query_token.is_none() => query_token = Some(val),
          "pair" if param_pair.is_none() => param_pair = Some(val),
          "key" if param_key.is_none() => param_key = Some(val),
          _ => {}
        }
      }
    }
  }

  let is_redeem_path = u.path().trim_end_matches('/').ends_with("/api/v2/remote_pair/redeem");
  let pair = if is_redeem_path {
    query_token.or(param_pair)
  } else {
    param_pair
  };
  let explicit_key = raw_key.trim().to_string();
  let key = if pair.is_some() {
    // 一次性配对令牌不可作为持久密钥落盘
    String::new()
  } else if !explicit_key.is_empty() {
    explicit_key
  } else {
    param_key.unwrap_or_default()
  };
  Ok(MobileParsedTarget { base, key, pair })
}

#[allow(dead_code)]
fn build_mobile_ui_url(base: &str, key: Option<&str>, pair: Option<&str>) -> Result<String, String> {
  let b = base.trim().trim_end_matches('/');
  let u = tauri::Url::parse(b).map_err(|_| tr("Invalid host URL format", "主机地址格式无效").to_string())?;
  let norm = normalize_mobile_base_url(&u)?;
  if let Some(p) = pair.map(str::trim).filter(|s| !s.is_empty()) {
    return Ok(format!("{norm}/ui/?pair={}", urlencode_min(p)));
  }
  if let Some(k) = key.map(str::trim).filter(|s| !s.is_empty()) {
    return Ok(format!("{norm}/ui/?key={}", urlencode_min(k)));
  }
  Ok(format!("{norm}/ui/"))
}

#[cfg(mobile)]
struct MobileBootUrl(std::sync::Mutex<String>);

#[cfg(mobile)]
#[derive(serde::Serialize, serde::Deserialize, Default)]
struct MobileServerConfig {
  base: String,
  #[serde(default)]
  key: String,
  #[serde(default)]
  updated_at: u64,
}

#[cfg(mobile)]
#[derive(serde::Serialize)]
struct MobileServerView {
  configured: bool,
  base: String,
  has_key: bool,
  key_hint: String,
}

#[cfg(mobile)]
fn mobile_server_config_path(app: &tauri::AppHandle) -> Result<std::path::PathBuf, String> {
  app
    .path()
    .app_data_dir()
    .map(|d| d.join("mobile_server.json"))
    .map_err(|e| format!("{}{e}", tr("Failed to locate app data directory: ", "无法定位应用数据目录：")))
}

#[cfg(mobile)]
fn read_mobile_config(path: &std::path::Path) -> Option<MobileServerConfig> {
  let raw = std::fs::read_to_string(path).ok()?;
  let mut cfg: MobileServerConfig = serde_json::from_str(&raw).ok()?;
  cfg.base = cfg.base.trim().trim_end_matches('/').to_string();
  cfg.key = cfg.key.trim().to_string();
  if cfg.base.is_empty() {
    None
  } else {
    Some(cfg)
  }
}

#[cfg(mobile)]
fn write_mobile_config(path: &std::path::Path, cfg: &MobileServerConfig) -> Result<(), String> {
  use std::io::Write;
  if let Some(parent) = path.parent() {
    std::fs::create_dir_all(parent).map_err(|e| format!("{}{e}", tr("Failed to create config directory: ", "创建配置目录失败：")))?;
  }
  let body = serde_json::to_string_pretty(cfg).map_err(|e| format!("{}{e}", tr("Failed to serialize config: ", "序列化配置失败：")))?;
  let tmp = path.with_extension("json.tmp");
  #[cfg(unix)]
  let mut file = {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
      .create(true)
      .truncate(true)
      .write(true)
      .mode(0o600)
      .open(&tmp)
      .map_err(|e| format!("{}{e}", tr("Failed to write temporary config file: ", "写入临时配置文件失败：")))?
  };
  #[cfg(not(unix))]
  let mut file = std::fs::OpenOptions::new()
    .create(true)
    .truncate(true)
    .write(true)
    .open(&tmp)
    .map_err(|e| format!("{}{e}", tr("Failed to write temporary config file: ", "写入临时配置文件失败：")))?;
  file.write_all(body.as_bytes()).map_err(|e| format!("{}{e}", tr("Failed to write config: ", "写入配置失败：")))?;
  drop(file);
  std::fs::rename(&tmp, path).map_err(|e| {
    let _ = std::fs::remove_file(&tmp);
    format!("{}{e}", tr("Failed to save host config: ", "保存主机配置失败："))
  })
}

#[cfg(mobile)]
#[tauri::command]
fn mobile_get_server(window: tauri::WebviewWindow, app: tauri::AppHandle) -> Result<MobileServerView, String> {
  if let Ok(u) = window.url() {
    if u.host_str() == Some("tauri.localhost") {
      if let Some(boot) = app.try_state::<MobileBootUrl>() {
        if let Ok(mut g) = boot.0.lock() {
          *g = format!("{}://tauri.localhost/index.html", u.scheme());
        }
      }
    }
  }
  let path = mobile_server_config_path(&app)?;
  match read_mobile_config(&path) {
    Some(cfg) => Ok(MobileServerView {
      configured: true,
      base: cfg.base,
      has_key: !cfg.key.is_empty(),
      key_hint: mask_secret_hint(&cfg.key),
    }),
    None => Ok(MobileServerView {
      configured: false,
      base: String::new(),
      has_key: false,
      key_hint: String::new(),
    }),
  }
}

#[cfg(mobile)]
#[tauri::command]
fn mobile_save_and_open(
  window: tauri::WebviewWindow,
  app: tauri::AppHandle,
  url: String,
  key: String,
  keep_existing_key: bool,
) -> Result<(), String> {
  let parsed = parse_mobile_target_input(&url, &key)?;
  let path = mobile_server_config_path(&app)?;
  let prev = read_mobile_config(&path);
  let saved_key = if parsed.pair.is_some() {
    String::new()
  } else if parsed.key.is_empty() && keep_existing_key {
    prev
      .as_ref()
      .filter(|p| p.base == parsed.base)
      .map(|p| p.key.clone())
      .unwrap_or_default()
  } else {
    parsed.key
  };
  let updated_at = std::time::SystemTime::now()
    .duration_since(std::time::UNIX_EPOCH)
    .map(|d| d.as_secs())
    .unwrap_or_default();
  let cfg = MobileServerConfig {
    base: parsed.base.clone(),
    key: saved_key.clone(),
    updated_at,
  };
  write_mobile_config(&path, &cfg)?;
  let target = build_mobile_ui_url(
    &parsed.base,
    (!saved_key.is_empty()).then_some(saved_key.as_str()),
    parsed.pair.as_deref(),
  )?;
  let parsed_url: tauri::Url = target.parse().map_err(|e| format!("{}{e}", tr("Invalid target URL: ", "目标地址无效：")))?;
  window.navigate(parsed_url).map_err(|e| format!("{}{e}", tr("Failed to open host page: ", "打开主机页面失败：")))
}

#[cfg(mobile)]
#[tauri::command]
fn mobile_open_saved(window: tauri::WebviewWindow, app: tauri::AppHandle) -> Result<(), String> {
  let path = mobile_server_config_path(&app)?;
  let cfg = read_mobile_config(&path).ok_or_else(|| tr("No Shutong host configured yet", "尚未配置书童主机地址").to_string())?;
  let target = build_mobile_ui_url(
    &cfg.base,
    (!cfg.key.is_empty()).then_some(cfg.key.as_str()),
    None,
  )?;
  let parsed_url: tauri::Url = target.parse().map_err(|e| format!("{}{e}", tr("Invalid target URL: ", "目标地址无效：")))?;
  window.navigate(parsed_url).map_err(|e| format!("{}{e}", tr("Failed to open host page: ", "打开主机页面失败：")))
}

#[cfg(mobile)]
#[tauri::command]
fn mobile_clear_server(app: tauri::AppHandle) -> Result<(), String> {
  let path = mobile_server_config_path(&app)?;
  match std::fs::remove_file(&path) {
    Ok(()) => Ok(()),
    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
    Err(e) => Err(format!("{}{e}", tr("Failed to clear host config: ", "清除主机配置失败："))),
  }
}

/// Android 安全 WebView 壳：首次启动停在本地引导页让用户自填主机地址与密钥，
/// 不在开源 APK 内硬编码个人服务器域名；远端页面零 IPC，仅通过哨兵 URL 回到引导页切换主机。
#[cfg(mobile)]
#[tauri::mobile_entry_point]
pub fn run() {
  tauri::Builder::default()
    .manage(MobileBootUrl(std::sync::Mutex::new(
      "http://tauri.localhost/index.html".to_string(),
    )))
    .plugin(tauri_plugin_opener::init())
    .invoke_handler(tauri::generate_handler![
      mobile_get_server,
      mobile_save_and_open,
      mobile_open_saved,
      mobile_clear_server
    ])
    .setup(|app| {
      if app.get_webview_window("main").is_none() {
        let handle_nav = app.handle().clone();
        tauri::WebviewWindowBuilder::new(
          app,
          "main",
          tauri::WebviewUrl::App("index.html".into()),
        )
        .initialization_script("window.__SHUTONG_MOBILE_SHELL__ = true;")
        .on_navigation(move |url| {
          if url.host_str() == Some("tauri.localhost") {
            if let Some(boot) = handle_nav.try_state::<MobileBootUrl>() {
              if let Ok(mut g) = boot.0.lock() {
                *g = format!("{}://tauri.localhost/index.html", url.scheme());
              }
            }
            return true;
          }
          if is_mobile_setup_sentinel(url) {
            let base_boot = handle_nav
              .try_state::<MobileBootUrl>()
              .and_then(|b| b.0.lock().ok().map(|s| s.clone()))
              .unwrap_or_else(|| "http://tauri.localhost/index.html".to_string());
            let edit_str = format!("{base_boot}?edit=1");
            if let Ok(edit_url) = edit_str.parse::<tauri::Url>() {
              let h2 = handle_nav.clone();
              let _ = handle_nav.run_on_main_thread(move || {
                if let Some(w) = h2.get_webview_window("main") {
                  let _ = w.navigate(edit_url);
                }
              });
            }
            return false;
          }
          true
        })
        .build()?;
      }
      Ok(())
    })
    .run(tauri::generate_context!())
    .expect("error while running shutong android app");
}

// ═══ BIN 自检补齐单测═══
// 纯临时目录，不触真实 AppSupport/bin；macOS 上 cfg(desktop) 恒真，直接测。
#[cfg(test)]
mod bin_selfheal_tests {
    use super::*;

    // 每测独立临时目录（并行测试互不踩）
    fn temp_root(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "st-selfheal-{}-{}-{}", tag, std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    // 造一个带可执行位的假 sidecar（包内 sidecar 均带 +x；fs:copy 保留权限位）
    fn make_sidecar(path: &Path, body: &[u8]) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    #[cfg(unix)]
    fn is_exec(path: &Path) -> bool {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).unwrap().permissions().mode() & 0o111 != 0
    }

    /// ① 三件全缺、包内三件齐全 → 返回三个名字、字节与包内相同、带可执行位、无 .new 残留
    #[test]
    fn restores_all_three_when_bin_dir_empty() {
        let root = temp_root("all");
        let (bundle, bin) = (root.join("bundle"), root.join("bin"));
        let bodies: &[(&str, &[u8])] =
            &[("st-kernel", b"k"), ("st-cli", b"c"), ("st-mcp", b"m")];
        for (name, body) in bodies { make_sidecar(&bundle.join(name), body); }
        let restored = restore_missing_bins(&bundle, &bin).unwrap();
        assert_eq!(restored, vec!["st-kernel", "st-cli", "st-mcp"]);
        for (name, body) in bodies {
            let dst = bin.join(name);
            assert_eq!(std::fs::read(&dst).unwrap(), *body, "{name} 字节与包内相同");
            #[cfg(unix)]
            assert!(is_exec(&dst), "{name} 带可执行位");
            assert!(!bin.join(format!("{name}.new")).exists(), "{name} 无 .new 残留");
        }
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// ② 已存在的不被覆盖：预放内容不同的 st-cli → 不在补齐清单、内容原样
    #[test]
    fn keeps_existing_bin_untouched() {
        let root = temp_root("keep");
        let (bundle, bin) = (root.join("bundle"), root.join("bin"));
        std::fs::create_dir_all(&bin).unwrap();
        for name in ["st-kernel", "st-cli", "st-mcp"] {
            make_sidecar(&bundle.join(name), name.as_bytes());
        }
        let existing = b"local-old-cli".to_vec();
        std::fs::write(bin.join("st-cli"), &existing).unwrap();
        let restored = restore_missing_bins(&bundle, &bin).unwrap();
        assert_eq!(restored, vec!["st-kernel", "st-mcp"], "已存在的 st-cli 不进清单");
        assert_eq!(std::fs::read(bin.join("st-cli")).unwrap(), existing, "已存在内容未被覆盖");
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// ③ 包内缺 st-mcp → 不创建 st-mcp，其余照常补齐
    #[test]
    fn skips_when_bundle_missing_member() {
        let root = temp_root("partial");
        let (bundle, bin) = (root.join("bundle"), root.join("bin"));
        make_sidecar(&bundle.join("st-kernel"), b"k");
        make_sidecar(&bundle.join("st-cli"), b"c");
        let restored = restore_missing_bins(&bundle, &bin).unwrap();
        assert_eq!(restored, vec!["st-kernel", "st-cli"]);
        assert!(!bin.join("st-mcp").exists(), "包内缺件不创建");
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// ④ bin 目录原本不存在 → 被创建并补齐
    #[test]
    fn creates_missing_bin_dir() {
        let root = temp_root("mkdir");
        let (bundle, bin) = (root.join("bundle"), root.join("nested/bin"));
        for name in ["st-kernel", "st-cli", "st-mcp"] {
            make_sidecar(&bundle.join(name), name.as_bytes());
        }
        assert!(!bin.exists());
        let restored = restore_missing_bins(&bundle, &bin).unwrap();
        assert_eq!(restored, vec!["st-kernel", "st-cli", "st-mcp"]);
        assert!(bin.join("st-kernel").is_file());
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// ⑤ 包目录不存在 → Ok(空)；bin 目录仍被创建（幂等无害）
    #[test]
    fn empty_when_bundle_dir_absent() {
        let root = temp_root("nobundle");
        let bin = root.join("bin");
        let restored = restore_missing_bins(&root.join("no-such-bundle"), &bin).unwrap();
        assert!(restored.is_empty());
        assert!(bin.is_dir());
        std::fs::remove_dir_all(&root).unwrap();
    }
}

#[cfg(test)]
mod sync_bundle_bins_tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SYNC_SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_root(tag: &str) -> PathBuf {
        let n = SYNC_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "shutong-sync-bins-{tag}-{}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn make_bundle(dir: &Path, tag: &[u8]) {
        std::fs::create_dir_all(dir).unwrap();
        for name in BIN_NAMES {
            let p = dir.join(name);
            let mut body = name.as_bytes().to_vec();
            body.push(b'-');
            body.extend_from_slice(tag);
            std::fs::write(&p, body).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mut perm = std::fs::metadata(&p).unwrap().permissions();
                perm.set_mode(0o755);
                std::fs::set_permissions(&p, perm).unwrap();
            }
        }
    }

    #[test]
    fn semver_prerelease_numeric_order_and_metadata() {
        use std::cmp::Ordering::{Equal, Greater, Less};
        let versions = ["1.0.0-alpha", "1.0.0-alpha.1", "1.0.0-alpha.beta",
                        "1.0.0-beta", "1.0.0-beta.2", "1.0.0-beta.11",
                        "1.0.0-rc.2", "1.0.0-rc.10", "1.0.0"];
        for pair in versions.windows(2) {
            assert_eq!(compare_semver(pair[0], pair[1]), Some(Less));
            assert_eq!(compare_semver(pair[1], pair[0]), Some(Greater));
        }
        assert_eq!(compare_semver("v1.0.0-rc.2+dev-01", "1.0.0-rc.2+prod"), Some(Equal));
        for invalid in ["1.0.0-rc.01", "01.0.0", "1.0.0+bad..tag", "1.0.0-"] {
            assert_eq!(compare_semver(invalid, "1.0.0"), None);
        }
    }

    #[test]
    fn semver_ordering_handles_core_and_prerelease() {
        assert_eq!(compare_semver("0.6.238", "0.6.237"), Some(std::cmp::Ordering::Greater));
        assert_eq!(compare_semver("0.6.236", "0.6.237"), Some(std::cmp::Ordering::Less));
        assert_eq!(compare_semver("0.6.237", "0.6.237"), Some(std::cmp::Ordering::Equal));
        assert_eq!(compare_semver("0.6.237", "0.6.237-rc.1"), Some(std::cmp::Ordering::Greater));
    }

    #[test]
    fn sha256_known_vector_matches_rfc() {
        assert_eq!(
            sha256_bytes(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn fresh_install_then_noop_then_repair_missing() {
        let root = temp_root("lifecycle");
        let (bundle, bin) = (root.join("bundle"), root.join("bin"));
        make_bundle(&bundle, b"v1");

        let r1 = sync_bundle_bins(&bundle, &bin, "0.6.237").unwrap();
        assert_eq!(r1, BinSyncOutcome::Installed(BIN_NAMES.to_vec()));
        assert!(bin.join(BUNDLE_MANIFEST_FILE).is_file());

        let r2 = sync_bundle_bins(&bundle, &bin, "0.6.237").unwrap();
        assert_eq!(r2, BinSyncOutcome::UpToDate);

        std::fs::remove_file(bin.join("st-mcp")).unwrap();
        let r3 = sync_bundle_bins(&bundle, &bin, "0.6.237").unwrap();
        assert_eq!(r3, BinSyncOutcome::Repaired(vec!["st-mcp"]));
        assert!(bin.join("st-mcp").is_file());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn upgrades_newer_and_refuses_silent_downgrade() {
        let root = temp_root("upgrade-downgrade");
        let (b1, b2, bin) = (root.join("b1"), root.join("b2"), root.join("bin"));
        make_bundle(&b1, b"237");
        make_bundle(&b2, b"238");

        sync_bundle_bins(&b1, &bin, "0.6.237").unwrap();
        let up = sync_bundle_bins(&b2, &bin, "0.6.238").unwrap();
        assert_eq!(
            up,
            BinSyncOutcome::Upgraded {
                from: "0.6.237".to_string(),
                to: "0.6.238".to_string(),
            }
        );
        assert_eq!(std::fs::read(bin.join("st-kernel")).unwrap(), b"st-kernel-238");

        let down = sync_bundle_bins(&b1, &bin, "0.6.237").unwrap();
        assert_eq!(
            down,
            BinSyncOutcome::SkippedDowngrade {
                installed: "0.6.238".to_string(),
                bundled: "0.6.237".to_string(),
            }
        );
        assert_eq!(
            std::fs::read(bin.join("st-kernel")).unwrap(),
            b"st-kernel-238",
            "downgrade must never overwrite newer binaries"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn detects_same_version_rebuild_when_manifest_matches() {
        let root = temp_root("rebuilt");
        let (b1, b2, bin) = (root.join("b1"), root.join("b2"), root.join("bin"));
        make_bundle(&b1, b"buildA");
        make_bundle(&b2, b"buildB");

        sync_bundle_bins(&b1, &bin, "0.6.237").unwrap();
        let r = sync_bundle_bins(&b2, &bin, "0.6.237").unwrap();
        assert_eq!(
            r,
            BinSyncOutcome::Upgraded {
                from: "0.6.237 (prev-build)".to_string(),
                to: "0.6.237 (new-build)".to_string(),
            }
        );
        assert_eq!(std::fs::read(bin.join("st-cli")).unwrap(), b"st-cli-buildB");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn preserves_manually_deployed_unknown_bins_and_handles_partial_bundle() {
        let root = temp_root("manual-partial");
        let (b1, b2, partial, bin) = (
            root.join("b1"),
            root.join("b2"),
            root.join("partial"),
            root.join("bin"),
        );
        make_bundle(&b1, b"m1");
        make_bundle(&b2, b"m2");
        sync_bundle_bins(&b1, &bin, "0.6.237").unwrap();

        // Simulate manual deploy changing st-kernel bytes
        std::fs::write(bin.join("st-kernel"), b"custom-live-kernel").unwrap();
        let r = sync_bundle_bins(&b2, &bin, "0.6.237").unwrap();
        assert_eq!(r, BinSyncOutcome::SkippedUnverifiedExisting);
        assert_eq!(std::fs::read(bin.join("st-kernel")).unwrap(), b"custom-live-kernel");

        // Partial bundle only repairs missing, never overwrites live bins
        std::fs::create_dir_all(&partial).unwrap();
        std::fs::write(partial.join("st-mcp"), b"partial-mcp").unwrap();
        std::fs::remove_file(bin.join("st-mcp")).unwrap();
        let r2 = sync_bundle_bins(&partial, &bin, "0.6.238").unwrap();
        assert_eq!(r2, BinSyncOutcome::PartialBundleFallback(vec!["st-mcp"]));
        assert_eq!(std::fs::read(bin.join("st-kernel")).unwrap(), b"custom-live-kernel");
        assert_eq!(std::fs::read(bin.join("st-mcp")).unwrap(), b"partial-mcp");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn atomic_swap_cleans_temp_and_backup_files() {
        let root = temp_root("atomic");
        let (b1, b2, bin) = (root.join("b1"), root.join("b2"), root.join("bin"));
        make_bundle(&b1, b"old");
        make_bundle(&b2, b"new");
        sync_bundle_bins(&b1, &bin, "0.6.237").unwrap();
        sync_bundle_bins(&b2, &bin, "0.6.238").unwrap();
        for name in BIN_NAMES {
            assert!(!bin.join(format!("{name}.new")).exists());
            assert!(!bin.join(format!("{name}.bak")).exists());
        }
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn upgrade_lock_helper_distinguishes_active_stale_and_absent() {
        let root = temp_root("upgrade-lock");
        let lock_path = root.join(".upgrade.lock");
        assert!(!upgrade_lock_is_active(&lock_path));

        let (mut guard, _) = shutong_upgrade::acquire_lock(&root, "apply", "rp1", 300, false).unwrap();
        assert!(upgrade_lock_is_active(&lock_path));
        guard.release();
        assert!(!upgrade_lock_is_active(&lock_path));

        std::fs::write(
            &lock_path,
            r#"{"pid":999999,"owner":"old","operation":"apply","restore_point_id":"rp","started_at":1,"expires_at":2}"#,
        )
        .unwrap();
        assert!(!upgrade_lock_is_active(&lock_path));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn sync_bundle_bins_preserves_build_id_on_install_and_repair() {
        let root = temp_root("preserve-bid");
        let (bundle, bin) = (root.join("bundle"), root.join("bin"));
        let bid = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        make_bundle(&bundle, b"v1-bid");
        BundleManifest::from_dir(&bundle, "0.6.238", Some(bid.to_string()))
            .unwrap()
            .unwrap()
            .write(&bundle)
            .unwrap();

        let r1 = sync_bundle_bins(&bundle, &bin, "0.6.238").unwrap();
        assert_eq!(r1, BinSyncOutcome::Installed(BIN_NAMES.to_vec()));
        assert_eq!(
            BundleManifest::read(&bin).and_then(|m| m.build_id).as_deref(),
            Some(bid)
        );

        std::fs::remove_file(bin.join("st-mcp")).unwrap();
        let r2 = sync_bundle_bins(&bundle, &bin, "0.6.238").unwrap();
        assert_eq!(r2, BinSyncOutcome::Repaired(vec!["st-mcp"]));
        assert_eq!(
            BundleManifest::read(&bin).and_then(|m| m.build_id).as_deref(),
            Some(bid)
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn unmanifested_legacy_binary_is_never_executed() {
        use std::os::unix::fs::PermissionsExt;
        let root = temp_root("no-exec-legacy");
        let (bundle, bin) = (root.join("bundle"), root.join("bin"));
        let sentinel = root.join("EXECUTED_SENTINEL");
        make_bundle(&bundle, b"new-06238");
        std::fs::create_dir_all(&bin).unwrap();
        let script = format!("#!/bin/sh\necho touched > \"{}\"\necho 'st-kernel 0.6.237'\n", sentinel.display());
        for name in BIN_NAMES {
            let p = bin.join(name);
            std::fs::write(&p, &script).unwrap();
            let mut perm = std::fs::metadata(&p).unwrap().permissions();
            perm.set_mode(0o755);
            std::fs::set_permissions(&p, perm).unwrap();
        }
        let outcome = sync_bundle_bins(&bundle, &bin, "0.6.238").unwrap();
        assert_eq!(outcome, BinSyncOutcome::SkippedUnverifiedExisting);
        assert!(
            !sentinel.exists(),
            "unmanifested legacy st-kernel must NEVER be executed"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn sync_bundle_bins_locked_skips_when_primary_or_secondary_lock_active() {
        let root = temp_root("sync-locked");
        let (bundle, bin) = (root.join("bundle"), root.join("bin"));
        let primary_lock_dir = root.join("primary_lock");
        let secondary_lock_dir = root.join("secondary_lock");
        make_bundle(&bundle, b"locked-v1");

        // Primary lock contention skips sync without creating binaries.
        let (mut primary_guard, _) =
            shutong_upgrade::acquire_lock(&primary_lock_dir, "apply", "rp-1", 60, true).unwrap();
        let skipped_primary = sync_bundle_bins_locked(
            &bundle,
            &bin,
            "0.6.238",
            &primary_lock_dir,
            &[secondary_lock_dir.join(shutong_upgrade::UPGRADE_LOCK_FILE)],
        )
        .unwrap();
        assert_eq!(skipped_primary, None);
        assert!(!bin.join("st-kernel").exists());
        primary_guard.release();

        // Secondary lock active skips sync without creating binaries.
        let (mut secondary_guard, _) =
            shutong_upgrade::acquire_lock(&secondary_lock_dir, "apply", "rp-2", 60, true).unwrap();
        let skipped_secondary = sync_bundle_bins_locked(
            &bundle,
            &bin,
            "0.6.238",
            &primary_lock_dir,
            &[secondary_lock_dir.join(shutong_upgrade::UPGRADE_LOCK_FILE)],
        )
        .unwrap();
        assert_eq!(skipped_secondary, None);
        assert!(!bin.join("st-kernel").exists());
        secondary_guard.release();

        // Once both locks are free, sync installs and releases the primary lock afterward.
        let installed = sync_bundle_bins_locked(
            &bundle,
            &bin,
            "0.6.238",
            &primary_lock_dir,
            &[secondary_lock_dir.join(shutong_upgrade::UPGRADE_LOCK_FILE)],
        )
        .unwrap();
        assert_eq!(installed, Some(BinSyncOutcome::Installed(BIN_NAMES.to_vec())));
        assert!(!upgrade_lock_is_active(
            &primary_lock_dir.join(shutong_upgrade::UPGRADE_LOCK_FILE)
        ));
        std::fs::remove_dir_all(&root).unwrap();
    }
}

#[cfg(test)]
mod mobile_config_tests {
    use super::*;

    #[test]
    fn parses_plain_host_and_key() {
        let parsed = parse_mobile_target_input("https://shutong.example.com/", " st_owner_123 ").unwrap();
        assert_eq!(parsed.base, "https://shutong.example.com");
        assert_eq!(parsed.key, "st_owner_123");
        assert_eq!(parsed.pair, None);
        assert_eq!(
            build_mobile_ui_url(&parsed.base, Some(&parsed.key), parsed.pair.as_deref()).unwrap(),
            "https://shutong.example.com/ui/?key=st_owner_123"
        );
    }

    #[test]
    fn strips_ui_or_remote_suffix_and_preserves_subpath_and_port() {
        let p1 = parse_mobile_target_input("http://198.51.100.10:8431/ui/#/dash", "k1").unwrap();
        assert_eq!(p1.base, "http://198.51.100.10:8431");
        let p2 = parse_mobile_target_input("https://host.example.com/team/remote/", "").unwrap();
        assert_eq!(p2.base, "https://host.example.com/team");
        assert_eq!(
            build_mobile_ui_url(&p2.base, None, None).unwrap(),
            "https://host.example.com/team/ui/"
        );
    }

    #[test]
    fn extracts_embedded_key_and_respects_explicit_override() {
        let p1 = parse_mobile_target_input("https://host.example.com/ui/#/memories?key=emb%201", "").unwrap();
        assert_eq!(p1.base, "https://host.example.com");
        assert_eq!(p1.key, "emb 1");

        let p2 = parse_mobile_target_input("https://host.example.com/ui?key=old", "new_k").unwrap();
        assert_eq!(p2.key, "new_k");
    }

    #[test]
    fn parses_pair_links_without_persisting_pair_token_as_key() {
        let p1 = parse_mobile_target_input("https://host.example.com/ui?pair=pair_abc", "ignored_k").unwrap();
        assert_eq!(p1.base, "https://host.example.com");
        assert_eq!(p1.pair.as_deref(), Some("pair_abc"));
        assert_eq!(p1.key, "");
        assert_eq!(
            build_mobile_ui_url(&p1.base, None, p1.pair.as_deref()).unwrap(),
            "https://host.example.com/ui/?pair=pair_abc"
        );

        let p2 = parse_mobile_target_input(
            "https://host.example.com/api/v2/remote_pair/redeem?token=tok_xyz",
            "",
        ).unwrap();
        assert_eq!(p2.base, "https://host.example.com");
        assert_eq!(p2.pair.as_deref(), Some("tok_xyz"));
        assert_eq!(p2.key, "");
    }

    #[test]
    fn rejects_invalid_schemes_and_empty_hosts() {
        assert!(parse_mobile_target_input("javascript:alert(1)", "").is_err());
        assert!(parse_mobile_target_input("file:///etc/passwd", "").is_err());
        assert!(parse_mobile_target_input("shutong.example.com", "").is_err());
        assert!(parse_mobile_target_input("https://", "").is_err());
    }

    #[test]
    fn recognizes_sentinel_and_masks_secret() {
        let s1: tauri::Url = "https://shutong-mobile.local/setup".parse().unwrap();
        let s2: tauri::Url = "http://shutong-mobile.local/setup?from=ui".parse().unwrap();
        let other: tauri::Url = "https://shutong.example.com/setup".parse().unwrap();
        assert!(is_mobile_setup_sentinel(&s1));
        assert!(is_mobile_setup_sentinel(&s2));
        assert!(!is_mobile_setup_sentinel(&other));
        assert_eq!(mask_secret_hint(""), "");
        assert_eq!(mask_secret_hint("abcd"), "••••");
        assert_eq!(mask_secret_hint("st_secret_9876"), "••••9876");
    }
}

#[cfg(all(desktop, test))]
mod updater_config_tests {
    use super::*;

    #[test]
    fn tauri_conf_updater_plugin_deserializes() {
        let conf: serde_json::Value =
            serde_json::from_str(include_str!("../tauri.conf.json")).expect("valid tauri.conf.json");
        let updater_val = conf
            .pointer("/plugins/updater")
            .cloned()
            .expect("plugins.updater must be present to prevent updater plugin startup panic");
        let cfg: tauri_plugin_updater::Config =
            serde_json::from_value(updater_val).expect("plugins.updater must deserialize cleanly");
        assert!(cfg.endpoints.is_empty());
        assert!(!cfg.pubkey.trim().is_empty(), "plugins.updater.pubkey must be embedded for signed open-source updates");
    }

    #[test]
    fn resolve_updater_pubkey_helper() {
        assert_eq!(
            resolve_updater_pubkey(Some("  env_key  "), Some("cfg_key")).as_deref(),
            Some("env_key")
        );
        assert_eq!(
            resolve_updater_pubkey(Some("   "), Some("  cfg_key  ")).as_deref(),
            Some("cfg_key")
        );
        assert_eq!(
            resolve_updater_pubkey(None, Some("cfg_key")).as_deref(),
            Some("cfg_key")
        );
        assert_eq!(resolve_updater_pubkey(None, None), None);
        assert_eq!(resolve_updater_pubkey(Some(""), Some("  ")), None);
    }
}

#[cfg(test)]
mod locale_tests {
    use super::*;
    use std::sync::Mutex;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    struct EnvGuard {
        saved: Vec<(&'static str, Option<std::ffi::OsString>)>,
    }

    impl EnvGuard {
        fn new(keys: &[&'static str]) -> Self {
            let saved = keys.iter().map(|&k| (k, std::env::var_os(k))).collect();
            Self { saved }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (k, v) in self.saved.drain(..) {
                match v {
                    Some(val) => std::env::set_var(k, val),
                    None => std::env::remove_var(k),
                }
            }
        }
    }

    #[test]
    fn config_ui_locale_overrides_env_and_auto_falls_back_to_lang() {
        let _lock = ENV_LOCK.lock().unwrap();
        let _guard = EnvGuard::new(&["ST_HOME", "SHUTONG_LANG", "LC_ALL", "LC_MESSAGES", "LANG"]);

        let tmp = std::env::temp_dir().join(format!(
            "shutong-locale-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        std::env::set_var("ST_HOME", &tmp);
        std::env::remove_var("SHUTONG_LANG");
        std::env::remove_var("LC_ALL");
        std::env::remove_var("LC_MESSAGES");

        // 1. config.json ui_locale = "zh-CN" beats LANG=en_US.UTF-8
        std::env::set_var("LANG", "en_US.UTF-8");
        std::fs::write(tmp.join("config.json"), r#"{"ui_locale":"zh-CN"}"#).unwrap();
        assert!(is_zh_locale());
        assert_eq!(tr("Open", "打开"), "打开");

        // 2. config.json ui_locale = "en" beats LANG=zh_CN.UTF-8
        std::env::set_var("LANG", "zh_CN.UTF-8");
        std::fs::write(tmp.join("config.json"), r#"{"ui_locale":"en"}"#).unwrap();
        assert!(!is_zh_locale());
        assert_eq!(tr("Open", "打开"), "Open");

        // 3. config.json ui_locale = "auto" falls back to LANG
        std::fs::write(tmp.join("config.json"), r#"{"ui_locale":"auto"}"#).unwrap();
        std::env::set_var("LANG", "zh_CN.UTF-8");
        assert!(is_zh_locale());
        std::env::set_var("LANG", "en_US.UTF-8");
        assert!(!is_zh_locale());

        // 4. config.json absent falls back to LANG
        let _ = std::fs::remove_file(tmp.join("config.json"));
        std::env::set_var("LANG", "zh_CN.UTF-8");
        assert!(is_zh_locale());
        std::env::set_var("LANG", "en_US.UTF-8");
        assert!(!is_zh_locale());

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
