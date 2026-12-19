# Shutong Architecture

Shutong is organized as a **modular monolith** so contributors can trace any feature linearly along **Page → HTTP API → Use Case → Storage** while preserving a single-binary self-hosted deployment (`st-kernel`), thin CLI/MCP shells (`st-cli`, `st-mcp`), and cross-platform desktop/mobile clients.

## Entry-Point Map

```text
desktop/
├── Cargo.toml                     # Existing package & bin targets (st-kernel, st-cli, st-mcp)
├── src/
│   ├── lib.rs                     # Module assembly, serve(), route table & middleware order
│   ├── http/                      # Extracted HTTP handlers (explicit crate:: imports)
│   │   ├── mod.rs
│   │   ├── sessions.rs            # Session autoimport, upload, single & batch import
│   │   ├── model_test.rs          # Model connectivity & optional vision probe
│   │   └── wiki_gen.rs            # Entity wiki generation (async crate::llm::llm_chat)
│   ├── memory/                    # Domain use cases
│   │   ├── mod.rs
│   │   └── write.rs               # Shared memory write pipeline (dedup, kernel+outbox tx, truth mirror)
│   ├── shared/                    # Pure-std code shared by st-kernel, st-cli & st-mcp
│   │   ├── mod.rs
│   │   └── home_policy.rs         # ST_HOME isolation classification, mirror/client path derivation
│   ├── agent.rs                   # Orchestration, extraction & compatibility forwarding wrappers
│   ├── api_*.rs                   # Existing API handler groups (delegate to use cases)
│   ├── auth.rs                    # Authentication, spaces, keychain & token lifecycle
│   ├── conn.rs                    # DB paths & recursive runtime source fingerprint guard
│   ├── mcp_tools.rs               # Shared 53-tool MCP registry (reused via #[path] by st-cli/st-mcp)
│   └── bin/                       # st-kernel, st-cli, st-mcp, spike, llmprobe entrypoints
├── src-tauri/                     # Desktop & Android Tauri 2 shell (remote Web/Android use zero IPC)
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
    UI["features/* (Web / Desktop / Android)"] --> API["lib.rs Router + http/* + api_*.rs"]
    CLI["st-cli / st-mcp"] --> API
    CLI --> SHARED["shared/home_policy.rs (pure std)"]
    API --> SHARED
    API --> UC["memory/write.rs & domain modules"]
    UC --> DB["SQLite (kernel.db / memory.db / queue.db)"]
```

Key invariants:
- `desktop/src/shared/` is **pure `std` only** — it must never depend on `crate::*`, model runtimes, HTTP, or SQLite so standalone `st-cli` and `st-mcp` binaries stay lean.
- `desktop/src/http/*` uses explicit `crate::*` imports (no `use crate::*;`). Handlers calling async LLM APIs must explicitly import `crate::llm::{llm_chat, llm_chat_with}` rather than relying on the crate root (where sync `agent::llm_chat` lives).
- Middleware order in `desktop/src/lib.rs` is preserved: inner `http_log_mw`, outer `remote_auth_mw`, fallback `fallback_empty`.
- `desktop/ui/src/features/*` and `desktop/ui/src/shared/*` must never import from `workspace.tsx`.
- `desktop/src/conn.rs` enforces that every `.rs` file under `desktop/src/` (including nested subdirectories) appears exactly once in strict lexicographic order inside `RUNTIME_FINGERPRINT_INPUTS` and `RUNTIME_FINGERPRINT_INPUT_PATHS`.

## Compatibility Facades (Round 1) & Removal Conditions

| Facade | Purpose | Condition to Remove |
|---|---|---|
| `desktop/ui/src/workspace.tsx` | Pure named re-export of all 12 original symbols (`SearchPage`, `BriefingPage`, `SessionsPage`, `CrystalsPage`, `WikiPage`, `SkillsPage`, `LogsPage`, `ArtifactsPage`, `QueuePage`, `RemoteAccess`, `SettingsPage`, `SettingsSection`) | All internal callers (`App.tsx`, `connections.tsx`) migrate to direct `features/*` imports in a subsequent cleanup round. |
| `desktop/src/agent.rs` (`remember_core`, `remember_core_event`, `remember_core_event_spaced`, `remember_event_persist`) & `desktop/src/ingest.rs` (`remember_core_src`) | Thin forwarding wrappers to `crate::memory::write::*` preserving historical signatures and source-text anchors (`api_mem.rs`). | All callers and source-text tests are migrated directly to `crate::memory::write::*`. |
| `desktop/src/lib.rs` (`#[cfg(test)] pub(crate) use http::*`, `session_write_space`, `corpus_listing_line`) | Keeps existing crate-level test & helper references unchanged. | Existing unit tests are moved beside their respective `http/*` modules or switched to explicit `http::*` paths. |
| `desktop/src/shared/home_policy.rs` (`KERNEL_EXTRA_TEMP_ROOTS` alias) | Compatibility alias pointing to the unified `DEFAULT_EXTRA_TEMP_ROOTS` (`/tmp`, `/private/tmp`, `/var/tmp`, `/private/var/tmp`). Kernel, CLI, and MCP all enforce the same temp-directory isolation policy via `classify_current_st_home_default()`. | Remove the alias once all callers switch to `DEFAULT_EXTRA_TEMP_ROOTS` / `*_default` helpers. |

## Related Docs

- [CONTRIBUTING.md](CONTRIBUTING.md) — Shortest steps for adding pages, endpoints, and running checks
- [docs/API-INVENTORY.md](docs/API-INVENTORY.md) — Generated HTTP API & MCP tool matrix
- [docs/MCP-RUST-DESIGN.md](docs/MCP-RUST-DESIGN.md) — MCP tool surface & space scoping
- [docs/DATA-OWNERSHIP.md](docs/DATA-OWNERSHIP.md) — Database ownership boundaries
- [docs/STORAGE-EVOLUTION.md](docs/STORAGE-EVOLUTION.md) — SQLite & vector storage layout
- [docs/SYNC-PROTOCOL.md](docs/SYNC-PROTOCOL.md) — Outbox/Inbox sync protocol
- [SECURITY.md](SECURITY.md) — Security policy & self-hosting hardening
