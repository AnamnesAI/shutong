# Shutong Developer & Agent Guide

Local-first long-term memory kernel (`st-kernel`), CLI (`st-cli`), MCP server (`st-mcp`), Web UI, and Tauri desktop/Android shell.

## Repository Layout

| Path | Role |
|---|---|
| `desktop/src/` | Rust workspace for `st-kernel`, `st-cli`, `st-mcp`, HTTP routes (`lib.rs`), and MCP registry (`mcp_tools.rs`) |
| `desktop/ui/` | React + TypeScript + Vite Web UI embedded into the kernel binary |
| `desktop/src-tauri/` | Tauri v2 desktop & Android shell (`src/lib.rs`, `frontend/docs.html`, `frontend/skill.md`) |
| `docs/` | Standalone VitePress site deployed to GitHub Pages (`.github/workflows/docs.yml`) |
| `scripts/` | Audit (`oss_audit.sh`), inventory generator (`gen_api_inventory.py`), build, and sandbox scripts |

## Context Pointers

Read the matching reference before editing a subsystem:

- **MCP tools or permission scopes** → `desktop/src/mcp_tools.rs` and [docs/MCP-RUST-DESIGN.md](docs/MCP-RUST-DESIGN.md)
- **HTTP routes** → `desktop/src/lib.rs` and [docs/API-INVENTORY.md](docs/API-INVENTORY.md)
- **CLI subcommands, hooks, or client config** → `desktop/src/bin/cli/main.rs` and [docs/CLI-GUIDE.md](docs/CLI-GUIDE.md)
- **Remote proxy auth or security model** → [docs/REMOTE_ACCESS.md](docs/REMOTE_ACCESS.md) and [SECURITY.md](SECURITY.md)
- **Sync protocol, SQLite ownership, or schema** → [docs/SYNC-PROTOCOL.md](docs/SYNC-PROTOCOL.md), [docs/DATA-OWNERSHIP.md](docs/DATA-OWNERSHIP.md), and [docs/STORAGE-EVOLUTION.md](docs/STORAGE-EVOLUTION.md)

## Invariants

- **MCP 3-tier lockstep**: Classify every tool defined in `desktop/src/mcp_tools.rs` in exactly one of `SPACE_SCOPED_TOOLS`, `SPACE_UNSUPPORTED_TOOLS`, or `SPACE_EXEMPT_TOOLS`, and keep `CORE_PROFILE_TOOLS` and `docs/MCP-RUST-DESIGN.md` / `docs/CLI-GUIDE.md` synchronized.
- **Route inventory sync**: Whenever `.route(...)` registrations change in `desktop/src/lib.rs`, run `python3 scripts/gen_api_inventory.py` to regenerate `docs/API-INVENTORY.md`.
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

# Rust kernel & CLI (if desktop/src/ or embedded frontend/ changed)
cd desktop && cargo check --bins && cargo test --lib && cargo test --bin st-cli

# Tauri shell (if desktop/src-tauri/ changed)
cd desktop/src-tauri && TAURI_CONFIG='{"bundle":{"externalBin":[]}}' cargo test --lib

# Docs site (if docs/ changed)
cd docs && npm run build
```
