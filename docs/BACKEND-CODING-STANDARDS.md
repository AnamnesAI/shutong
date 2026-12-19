# Backend Coding Standards

Reference for Rust workspace boundaries, kernel HTTP/SQLite/concurrency discipline, cross-platform hygiene, and testing across `apps/*`, `crates/*`, and `desktop/src-tauri/`.

## 1. Workspace & Crate Boundaries

- **`crates/shutong-home/`**: Keep pure `std` only — zero external crates, SQLite, HTTP, or ML dependencies.
- **Lightweight client boundary (`apps/cli`, `apps/mcp`)**: Ensure both crates compile and pass `--version` smoke checks without `desktop/ui/dist`, `shutong-kernel`, Tauri, ML runtimes (`llama-cpp` / `candle`), Arrow/Parquet, or Axum. Enforced by `scripts/check_lightweight_deps.py` and CI.
- **Independent Tauri workspace (`desktop/src-tauri/`)**: It maintains its own `[workspace]` and `Cargo.lock`. Any crate shared across both workspaces must declare literal package metadata (instead of `workspace = true`) and depend only on crates present in both lockfiles.
- **Single-source versioning**: Keep `Cargo.toml` `[workspace.package].version`, `desktop/src-tauri/tauri.conf.json` `version`, and the workspace package entries in `Cargo.lock` synchronized (`g14_cargo_version_tracks_release` and CI enforce alignment).

## 2. HTTP Handlers, Auth & Read-Only Discipline

- **Module layout & imports**: Place extracted HTTP handlers under `apps/kernel/src/http/<domain>.rs` and re-export them from `apps/kernel/src/http/mod.rs`. Use explicit `crate::*` imports (avoid `use crate::*;`). Handlers calling async LLM APIs must explicitly import `crate::llm::{llm_chat, llm_chat_with}` rather than the sync root helper.
- **Middleware order**: Preserve the layering in `apps/kernel/src/lib.rs`: inner `http_log_mw`, outer `remote_auth_mw`, fallback `fallback_empty`.
- **Auth & rate-limit order**: Check rate limits before space-denial checks so denied probes cannot bypass rate budgets to flood audit logs. Explicitly classify new routes as owner/local-only or identity-key accessible via `crate::auth::identity_principal_of` / `identity_api_allowed`.
- **Zero write side effects on read paths**: `GET` status/health endpoints and `st-kernel --version` must stay strictly read-only — never create directories, write probe files, or open/initialize SQLite databases during status reads or version probes.
- **Structured errors & redaction**: Return structured JSON (`{ "ok": false, "error": "..." }`) with matching HTTP status codes. Omit raw credentials, tokens, personal home paths, internal SQL statements, and unredacted session identifiers from HTTP responses and logs.
- **API inventory sync**: Regenerate `docs/API-INVENTORY.md` via `python3 -B scripts/gen_api_inventory.py` whenever routes or MCP tools change. CI checks `git diff --exit-code docs/API-INVENTORY.md`.

## 3. Async Runtime, SQLite & Concurrency

- **Blocking I/O isolation**: Run blocking SQLite, filesystem, and subprocess calls inside `tokio::task::spawn_blocking`. Never hold a SQLite transaction or `std::sync::MutexGuard` across `.await`.
- **Lock ordering & search latency**: Keep retrieval paths lock-free on `RESIDENT_FLAT` under concurrent churn, and acquire locks in a consistent order to prevent deadlocks.
- **Unified data paths**: Resolve storage locations through `crates/shutong-home` (`data_paths` and `home_policy`). Honor explicit `ST_HOME` and `ST_KERNEL_DB` overrides cleanly; report ambiguous multi-candidate layouts instead of silently selecting or migrating data.

## 4. Fingerprint & MCP Registry Lockstep

- **Runtime fingerprint guard (`apps/kernel/src/conn.rs`)**: Whenever adding or removing `.rs` files under `apps/kernel/src/` or root workspace `crates/*/src/`, update both `RUNTIME_FINGERPRINT_INPUTS` and `RUNTIME_FINGERPRINT_INPUT_PATHS` in **strict lexicographic order** using repo-relative `/` paths.
- **MCP 3-tier classification (`crates/shutong-client/src/mcp_tools.rs`)**: Assign every MCP tool to exactly one of `SPACE_SCOPED_TOOLS`, `SPACE_UNSUPPORTED_TOOLS`, or `SPACE_EXEMPT_TOOLS`, and keep `CORE_PROFILE_TOOLS`, `docs/MCP-RUST-DESIGN.md`, and `docs/CLI-GUIDE.md` aligned.

## 5. Cross-Platform Paths, Style & Testing

- **Portable path construction**: Build filesystem paths segment by segment with `Path::join` / `PathBuf` (avoid multi-segment string literals like `.join(".shutong/logs")`). In cross-platform tests, construct expected paths with `Path::join` rather than hardcoding `/` literals.
- **Platform guards**: Gate OS-specific dependencies, APIs, and tests behind `#[cfg(unix)]`, `#[cfg(target_os = "macos")]`, or `#[cfg(windows)]`. Keep `ubuntu-latest`, `macos-15`, and `windows-latest` CI builds green for shared crates and `desktop/src-tauri`.
- **Language & warnings**: Write new code comments, error messages, and logs in English by default. Keep new Rust changes warning-free under `cargo check --locked --workspace --all-targets`.
- **Isolated & deterministic tests**:
  - Use synthetic fixtures only; run with temporary `HOME` / `ST_HOME` and `ST_VAULT=0 ST_AUTH_MIRROR=0`.
  - Hold `ST_HOME_TEST_LOCK` in tests that mutate process-wide `ST_HOME` (avoid calling lock-acquiring helpers recursively while holding it).
  - Read expected release versions dynamically from `Cargo.toml` / `tauri.conf.json` instead of hardcoding version literals (as in `scripts/deploy_kernel_test.py`).
  - Avoid overly tight wall-clock thresholds that flake on shared 2-core CI runners.

## 6. Verification

Use the verification matrix in [CONTRIBUTING.md](https://github.com/AnamnesAI/shutong/blob/main/CONTRIBUTING.md#local-verification-isolated-environment) and check CI workflows (`.github/workflows/ci.yml`, `.github/workflows/ci-platform.yml`) for the full automated gate set.
