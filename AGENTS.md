# Shutong Developer & Agent Guide

Local-first long-term memory kernel (`st-kernel`), CLI (`st-cli`), MCP server (`st-mcp`), Web UI, and Tauri desktop/Android shell.

## Required Git workflow

- Treat `main` as the stable integration branch. Never edit, stage, commit, or push directly on `main`. Every change, including documentation and hotfixes, requires a dedicated branch and a reviewed pull request into `main`.
- Before editing, check `git status -sb`, `git branch --show-current`, and `git worktree list`. Verify the GitHub remote for `AnamnesAI/shutong`. Base new work on its latest `main`. Use a separate worktree for concurrent tasks. Preserve existing changes and continue related review fixes on the same task branch.
- Follow the [branch naming and review policy](CONTRIBUTING.md#branch-and-review-policy). Keep `personal` and private history isolated. Never publish private refs, force-push, mirror, or push all branches.
- Verify the effective author and committer identities on the task branch before committing. Branch-specific Git settings may differ from `main`. Never print private addresses or change global Git configuration.
- Get explicit user authorization for each commit and push. Push only the task branch to the intended remote. Open a draft PR by default when asked to submit one. Leave merging and cleanup to an authorized maintainer.

## Repository Layout

| Path | Role |
|---|---|
| `Cargo.toml` / `Cargo.lock` | Root Cargo Workspace (`resolver = "2"`, excludes `desktop/src-tauri`) |
| `apps/kernel/` | `shutong-kernel`: `st-kernel`, `spike`, `llmprobe`, library `shutong_desktop_spike`, HTTP routes (`src/lib.rs`), UI embedding (`build.rs`) |
| `apps/cli/` | `shutong-cli`: standalone `st-cli` binary |
| `apps/mcp/` | `shutong-mcp`: lightweight stdio MCP server `st-mcp` (no SQLite/ML/UI build script) |
| `crates/shutong-home/` | Pure-std `ST_HOME` isolation, path derivation & credential policy |
| `crates/shutong-session/` | Shared session scanning & read-only SQLite/JSONL parsers (`rusqlite` bundled) |
| `crates/shutong-client/` | Shared 53-tool MCP registry (`src/mcp_tools.rs`), HTTP dispatch & bridge client |
| `desktop/ui/` | React + TypeScript + Vite Web UI embedded into `st-kernel` by `apps/kernel/build.rs` |
| `desktop/src-tauri/` | Standalone Tauri v2 desktop & Android shell (independent `Cargo.lock` & `[workspace]`) |
| `docs/` | Standalone VitePress site deployed to GitHub Pages (`.github/workflows/docs.yml`) |
| `scripts/` | Audit (`oss_audit.sh`), inventory generator (`gen_api_inventory.py`), build, and sandbox scripts |

## Context Pointers

Read the matching reference before editing a subsystem:

- **MCP tools or permission scopes** → `crates/shutong-client/src/mcp_tools.rs` and [docs/MCP-RUST-DESIGN.md](docs/MCP-RUST-DESIGN.md)
- **HTTP routes** → `apps/kernel/src/lib.rs` and [docs/API-INVENTORY.md](docs/API-INVENTORY.md)
- **CLI subcommands, hooks, or client config** → `apps/cli/src/main.rs` and [docs/CLI-GUIDE.md](docs/CLI-GUIDE.md)
- **Remote proxy auth or security model** → [docs/REMOTE_ACCESS.md](docs/REMOTE_ACCESS.md) and [SECURITY.md](SECURITY.md)
- **Sync protocol, SQLite ownership, or schema** → [docs/SYNC-PROTOCOL.md](docs/SYNC-PROTOCOL.md), [docs/DATA-OWNERSHIP.md](docs/DATA-OWNERSHIP.md), and [docs/STORAGE-EVOLUTION.md](docs/STORAGE-EVOLUTION.md)
- **Frontend UI components, theme tokens, or styling** → [docs/UI-STYLE-GUIDE.md](docs/UI-STYLE-GUIDE.md)
- **Backend Rust style, HTTP/SQLite/lock rules, or cross-platform tests** → [docs/BACKEND-CODING-STANDARDS.md](docs/BACKEND-CODING-STANDARDS.md)

## Invariants

- **MCP 3-tier lockstep**: Classify every tool defined in `crates/shutong-client/src/mcp_tools.rs` in exactly one of `SPACE_SCOPED_TOOLS`, `SPACE_UNSUPPORTED_TOOLS`, or `SPACE_EXEMPT_TOOLS`, and keep `CORE_PROFILE_TOOLS` and `docs/MCP-RUST-DESIGN.md` / `docs/CLI-GUIDE.md` synchronized.
- **Route inventory sync**: Whenever `.route(...)` registrations change in `apps/kernel/src/lib.rs`, run `python3 scripts/gen_api_inventory.py` to regenerate `docs/API-INVENTORY.md`.
- **IPC isolation boundary**: Keep zero Tauri native IPC privileges exposed to remote Web UI (`/remote`) origins or the Android shell.
- **Internationalization (i18n)**: Keep Web UI source files under `desktop/ui/src/` (except `desktop/ui/src/i18n/locales/zh-CN.ts`) free of unextracted CJK strings; add new user-facing copy to both `en.ts` and `zh-CN.ts` with matching keys and `{var}` placeholders (`npm test` enforces parity). Use English by default for new code comments, error messages, and logs.
- **Documentation split**: Keep `desktop/src-tauri/frontend/docs.html` as a lightweight local portal; author full documentation under `docs/`. VitePress runs with `ignoreDeadLinks: false`, so wrap angle-bracket placeholders like `` `<command>` `` in backticks outside fenced code blocks.
- **Isolated local testing**: Point `st-cli` at a test kernel explicitly via `ST_CLI_BASE` and an isolated `ST_HOME` (or `source scripts/blackbox_env.sh`). `ST_KERNEL_PORT` controls only the server bind port and does not redirect `st-cli`. Stop test processes by their saved PID rather than broad `pkill -f`.
- **Open-source hygiene**: Keep tracked files free of private hosts, real credentials, personal home paths, real session UUIDs, internal ticket notes, and unofficial third-party proxies. Use `https://registry.npmjs.org/` in lockfiles, resolve model downloads via `HF_ENDPOINT` → `https://huggingface.co` (with mirror fallback), and treat this root `AGENTS.md` as strictly static source (keep it out of `ST_RULES_HOSTS` and `st-cli skill sync`).

## Verification Gates

Run the checks matching every modified area before finishing:

```bash
# Open-source hygiene & managed-block guard
bash scripts/oss_audit.sh

# Web UI (if desktop/ui/ changed)
cd desktop/ui && npx tsc -b && npm run build && npm run lint && npm test

# Rust workspace (requires desktop/ui/dist for shutong-kernel; CLI/MCP build without UI)
cargo check --locked --workspace --all-targets && cargo test --locked --workspace --no-fail-fast

# Lightweight client build check (no UI dist required)
python3 -B scripts/check_lightweight_deps.py

# Tauri shell (if desktop/src-tauri/ changed)
cd desktop/src-tauri && TAURI_CONFIG='{"bundle":{"externalBin":[]}}' cargo test --lib

# Docs site (if docs/ changed)
cd docs && npm run build
```
