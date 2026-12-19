# Shutong Architecture

Shutong is organized as a **modular monolith** so contributors can trace any feature linearly along **Page → HTTP API → Use Case → Storage** while preserving a single-binary self-hosted deployment (`st-kernel`), thin CLI/MCP shells (`st-cli`, `st-mcp`), and cross-platform desktop/mobile clients.

## Entry-Point Map

```text
Cargo.toml                         # Root virtual workspace (resolver = "2", excludes desktop/src-tauri)
Cargo.lock                         # Unified lockfile for apps/* and crates/*
apps/
├── kernel/                        # shutong-kernel (lib shutong_desktop_spike; bins st-kernel, spike, llmprobe)
│   ├── Cargo.toml
│   ├── build.rs                   # Embeds ../../desktop/ui/dist into st-kernel
│   └── src/
│       ├── lib.rs                 # Module assembly, serve(), route table & middleware order
│       ├── http/                  # Extracted HTTP handlers (explicit crate:: imports)
│       ├── memory/                # Shared memory write pipeline (memory/write.rs)
│       ├── governance/            # Governance helpers (moved from bin/governance/)
│       ├── agent.rs / api_*.rs    # Orchestration, API handler groups & compatibility wrappers
│       ├── auth.rs                # Authentication, spaces, keychain & token lifecycle
│       ├── conn.rs                # DB paths & recursive workspace runtime fingerprint guard
│       └── bin/                   # kernel.rs (st-kernel), llmprobe.rs; main.rs (spike)
├── cli/                           # shutong-cli (st-cli)
│   ├── Cargo.toml
│   └── src/                       # main.rs, client.rs, commands.rs, connect.rs, eval.rs, hook.rs, questions.rs, setup.rs, token.rs, watch.rs
└── mcp/                           # shutong-mcp (st-mcp) — lightweight stdio MCP bridge
    ├── Cargo.toml
    └── src/main.rs
crates/
├── shutong-home/                  # Pure-std ST_HOME isolation & credential resolution policy
│   └── src/{lib.rs, home_policy.rs}
├── shutong-session/               # Shared session scanner & read-only SQLite/JSONL parsers
│   └── src/lib.rs
└── shutong-client/                # Shared 53-tool MCP registry, HTTP dispatch & bridge client
    └── src/{lib.rs, mcp_tools.rs}
desktop/
├── src-tauri/                     # Standalone Tauri 2 desktop & Android shell (own Cargo.lock & [workspace])
└── ui/src/
    ├── App.tsx                    # App shell & hash navigation
    ├── workspace.tsx              # Pure named barrel re-exporting all 12 legacy symbols
    ├── shared.tsx                 # Existing shared UI primitives (useApi, States, SlideOver, etc.)
    ├── shared/
    │   └── workspaceHelpers.ts    # Pure TS helpers shared across feature pages (Row, text, chunk labels)
    └── features/                  # Feature-scoped pages & components (no reverse imports of workspace.tsx)
        ├── search/                # SearchPage
        ├── briefing/              # BriefingPage
        ├── sessions/              # SessionsPage, ExternalSessionsImporter, SessionConversationView, types, highlight
        ├── crystals/              # CrystalsPage
        ├── artifacts/             # ArtifactsPage
        ├── wiki/                  # WikiPage (one-way embeds CrystalsPage & ArtifactsPage)
        ├── skills/                # SkillsPage
        ├── logs/                  # LogsPage
        ├── queue/                 # QueuePage
        └── settings/              # SettingsPage & isolated RemoteAccess
```

## Dependency Direction

```mermaid
flowchart LR
    UI["features/* (Web / Desktop / Android)"] --> API["apps/kernel (lib.rs + http/* + api_*.rs)"]
    CLI["apps/cli (st-cli)"] --> CLIENT["crates/shutong-client"]
    MCP["apps/mcp (st-mcp)"] --> CLIENT
    CLI --> SESSION["crates/shutong-session"]
    CLI --> HOME["crates/shutong-home (pure std)"]
    CLIENT --> HOME
    API --> CLIENT
    API --> SESSION
    API --> HOME
    CLIENT -. HTTP / MCP .-> API
    API --> UC["memory/write.rs & domain modules"]
    UC --> DB["SQLite (kernel.db / memory.db / queue.db)"]
```

Key invariants:
- `crates/shutong-home/` is **pure `std` only** — it must never depend on external crates, model runtimes, HTTP, or SQLite.
- `apps/mcp` and `apps/cli` build cleanly without `desktop/ui/dist`, `node_modules`, kernel crates, Tauri, ML runtimes, Arrow/Parquet, or Axum (enforced by `scripts/check_lightweight_deps.py`). `apps/mcp` also has zero SQLite dependency; `apps/cli` pulls `rusqlite` transitively only via `crates/shutong-session/` for read-only IDE SQLite session scanning.
- `apps/kernel/src/http/*` uses explicit `crate::*` imports (no `use crate::*;`). Handlers calling async LLM APIs must explicitly import `crate::llm::{llm_chat, llm_chat_with}` rather than relying on the crate root (where sync `agent::llm_chat` lives).
- Middleware order in `apps/kernel/src/lib.rs` is preserved: inner `http_log_mw`, outer `remote_auth_mw`, fallback `fallback_empty`.
- `desktop/ui/src/features/*` and `desktop/ui/src/shared/*` must never import from `workspace.tsx`.
- `apps/kernel/src/conn.rs` enforces that `apps/kernel/build.rs` and every `.rs` file under `apps/kernel/src/`, `crates/shutong-client/src/`, `crates/shutong-home/src/`, and `crates/shutong-session/src/` appears exactly once in strict lexicographic order inside `RUNTIME_FINGERPRINT_INPUTS` and `RUNTIME_FINGERPRINT_INPUT_PATHS`.

## Compatibility Facades (Round 1) & Removal Conditions

| Facade | Purpose | Condition to Remove |
|---|---|---|
| `desktop/ui/src/workspace.tsx` | Pure named re-export of all 12 original symbols (`SearchPage`, `BriefingPage`, `SessionsPage`, `CrystalsPage`, `WikiPage`, `SkillsPage`, `LogsPage`, `ArtifactsPage`, `QueuePage`, `RemoteAccess`, `SettingsPage`, `SettingsSection`) | All internal callers (`App.tsx`, `connections.tsx`) migrate to direct `features/*` imports in a subsequent cleanup round. |
| `apps/kernel/src/agent.rs` (`remember_core`, `remember_core_event`, `remember_core_event_spaced`, `remember_event_persist`) & `apps/kernel/src/ingest.rs` (`remember_core_src`) | Thin forwarding wrappers to `crate::memory::write::*` preserving historical signatures and source-text anchors (`api_mem.rs`). | All callers and source-text tests are migrated directly to `crate::memory::write::*`. |
| `apps/kernel/src/lib.rs` (`#[cfg(test)] pub(crate) use http::*`, `session_write_space`, `corpus_listing_line`) | Keeps existing crate-level test & helper references unchanged. | Existing unit tests are moved beside their respective `http/*` modules or switched to explicit `http::*` paths. |
| `crates/shutong-home/src/home_policy.rs` (`KERNEL_EXTRA_TEMP_ROOTS` alias) | Compatibility alias pointing to the unified `DEFAULT_EXTRA_TEMP_ROOTS` (`/tmp`, `/private/tmp`, `/var/tmp`, `/private/var/tmp`). Kernel, CLI, and MCP all enforce the same temp-directory isolation policy via `classify_current_st_home_default()`. | Remove the alias once all callers switch to `DEFAULT_EXTRA_TEMP_ROOTS` / `*_default` helpers. |

## Related Docs

- [CONTRIBUTING.md](CONTRIBUTING.md) — Shortest steps for adding pages, endpoints, and running checks
- [docs/API-INVENTORY.md](docs/API-INVENTORY.md) — Generated HTTP API & MCP tool matrix
- [docs/MCP-RUST-DESIGN.md](docs/MCP-RUST-DESIGN.md) — MCP tool surface & space scoping
- [docs/DATA-OWNERSHIP.md](docs/DATA-OWNERSHIP.md) — Database ownership boundaries
- [docs/STORAGE-EVOLUTION.md](docs/STORAGE-EVOLUTION.md) — SQLite & vector storage layout
- [docs/SYNC-PROTOCOL.md](docs/SYNC-PROTOCOL.md) — Outbox/Inbox sync protocol
- [SECURITY.md](SECURITY.md) — Security policy & self-hosting hardening
