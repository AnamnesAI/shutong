<div align="center">

<img src="docs/logo/icon-macos.png" width="112" alt="Shutong Logo" />

# Shutong (书童)

**Local-First, Self-Hosted AI Working-Memory Workbench for Individuals & Teams**

[![License](https://img.shields.io/badge/License-Apache_2.0-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/Built_with-Rust-orange.svg)](Cargo.toml)
[![Tauri 2](https://img.shields.io/badge/Shell-Tauri_2-24C8DB.svg)](desktop/src-tauri/Cargo.toml)
[![MCP](https://img.shields.io/badge/MCP-53_Tools-6366F1.svg)](docs/MCP-RUST-DESIGN.md)
[![Deployment](https://img.shields.io/badge/Deploy-Self--Hosted-22C55E.svg)](docker-compose.yml)

**English** · [简体中文](README.zh-CN.md)

[Why Shutong](#why-shutong) · [Architecture](#architecture) · [Harness Compatibility](#harness-compatibility) · [Quick Start](#quick-start) · [Core Workflows](#core-workflows) · [References](#references--acknowledgments)

</div>

> **Glue Project Declaration**
>
> Shutong is unapologetically a **glue project**: rather than reinventing inference engines, embedded databases, UI frameworks, or memory theory from scratch, it stitches together battle-tested open-source components and synthesizes ideas from standout community projects into a cohesive, single-binary self-hosted memory workbench. See [References & Acknowledgments](#references--acknowledgments) for full attribution.

---

## Why Shutong

Most teams using AI coding assistants run into three recurring failures:

1. **Cross-tool session amnesia**: Context lives inside isolated tool logs (`Claude Code`, `Codex`, `Cursor`, `Gemini CLI`, `ZCode`, etc.) and disappears across devices or tasks.
2. **Stale & contradictory RAG**: Plain chunk retrieval returns superseded rules alongside current ones with no evidence hierarchy, evolution diff, or human adjudication.
3. **Heavy ops overhead**: Traditional knowledge platforms require external vector databases, Python/Node workers, message brokers, and cloud lock-in.

| Capability | Plain Vector RAG | Multi-Container KB | Cloud Memory SaaS | **Shutong (书童)** |
|---|---|---|---|---|
| **Deployment footprint** | App + Vector DB | 4–8 containers | Hosted / closed | **Single Rust binary (`st-kernel`) + SQLite** |
| **Data ownership & offline** | Self-hosted | Self-hosted | Vendor cloud | **Local-first SQLite + raw Markdown corpus** |
| **Memory evolution & adjudication** | None | Limited | Partial | **Version snapshots, conflicts & 2-phase review** |
| **Source provenance** | Chunk link only | Chunk link | Minimal | **Original session + evidence claims check** |
| **Multi-harness session sync** | Manual upload | Connectors | SDK-only | **Auto `sessions watch` + redacted handoff** |
| **Desktop / Mobile UI** | Web only | Web only | Web dashboard | **Tauri 2 Desktop + Adaptive Android APK** |

---

## Architecture

```mermaid
flowchart TB
    subgraph Clients["Clients & AI Harnesses"]
        UI["Web / Tauri Desktop UI"]
        MOB["Android App (/ui/)"]
        CLI["st-cli & Hooks"]
        MCP_C["MCP Hosts (Claude / Codex / Cursor / ZCode)"]
    end

    subgraph Kernel["st-kernel (Single Rust Binary · 127.0.0.1:8431)"]
        GW["HTTP API + Streamable HTTP /mcp (53 Tools) + Auth / Spaces"]
        RET["Hybrid Retrieval (FlatIndex · BM25 · KG · Rerank)"]
        GOV["Memory Governance (Evolution · Rules Stack · Two-Phase Adjudication)"]
        Q["Background Queue + Session Watcher + Wiki / Crystallizer"]
    end

    subgraph Foundation["Embedded Local Foundation"]
        DB["SQLite (kernel / memory / queue / usage + FTS5)"]
        ML["llama.cpp (GGUF) + Candle (CPU / Apple Metal)"]
    end

    UI & MOB --> GW
    CLI --> GW
    MCP_C --> GW
    GW --> RET & GOV & Q
    RET & GOV & Q --> DB
    RET & Q --> ML
```

---

## Harness Compatibility

`st-cli setup` configures MCP endpoints, lifecycle hooks, and instruction blocks idempotently with automatic `.bak-shutong` backups:

| AI Harness | MCP Transport | Lifecycle Hooks (Start / Prompt / Stop) | Instruction File | `st-cli setup` | Session Scan / Watch |
|---|---|---|---|---|---|
| **Claude Code** | Streamable HTTP (`/mcp`) | 3 events (`st-cli hook`) | `~/.claude/CLAUDE.md` | Full | Yes |
| **Codex** | stdio (`st-mcp`) | 3 events (`st-cli hook`) | `~/.codex/AGENTS.md` | Full | Yes |
| **ZCode** | Streamable HTTP (`/mcp`) | 3 events | `~/.zcode/AGENTS.md` | Full | Yes |
| **Cursor** | stdio (`st-mcp`) | — | `~/.cursorrules` | Full | Yes |
| **Gemini CLI** | stdio (`st-mcp`) | — | `GEMINI.md` | Full | Yes |
| **OpenClaw** | Manual (HTTP or stdio) | — | `~/.openclaw/workspace/AGENTS.md` | Instructions | Yes |
| **OpenCode / Antigravity** | Manual (HTTP or stdio) | — | Manual | Manual | Yes |

- **Model Support**: Local GGUF embeddings via `llama.cpp` and optional local LLM inference via `Candle` (CPU / Apple Metal), plus OpenAI-compatible and Anthropic-compatible cloud model routing with per-run token attribution.

---

## Quick Start

### Option A: Docker Compose

```bash
# Run from the repository root
docker compose up -d
```

Exposes port `8431` with persistent volumes `./data -> /app/data` and `./corpus -> /app/corpus`. Open `http://127.0.0.1:8431/ui/` to create the initial `root` account and download a local embedding model.

### Option B: Build from Source

Prerequisites: Rust toolchain (`cargo`) and Node.js (`npm`).

```bash
# Run from the repository root

(cd desktop/ui && npm install && npm run build)
bash install.sh
```

Visit `http://127.0.0.1:8431/ui/` once `st-kernel` starts.

### Restore a macOS client

Quit Shutong, then run these commands from the repository root with Python 3 installed.
The installer keeps the two most recent local backups, including backups made by the previous installer.

```bash
bash scripts/install_app.sh --list
bash scripts/install_app.sh --rollback           # Most recent backup
# Or choose a specific backup using the ID printed by --list
bash scripts/install_app.sh --rollback BACKUP_ID
```

To install a new build, use `bash scripts/install_app.sh /path/to/Shutong.app`.
Use only trusted builds. The installer checks the bundle ID and code signature and
prints an undo command after replacement. Restoring the app does not roll back
the separately installed kernel, database, or settings.

### Connect AI Coding Assistants

```bash
# Auto-wire MCP + hooks + instructions for a specific harness (or --tool all)
st-cli setup --tool codex

# Any HTTP-MCP or /skill.md-capable agent can self-onboard from:
# http://127.0.0.1:8431/skill.md
```

### Remote Access & Android Client

1. Terminate TLS in front of `st-kernel` with Nginx, Traefik, Caddy, or Cloudflare Tunnel (and optional SSO `forwardAuth` or scoped access keys).
2. In the UI under **Connections → Access Anywhere**, set your public base URL and mint a one-time pairing link (default TTL: 600s).
3. Build the Android APK under [desktop/src-tauri](desktop/src-tauri) via [scripts/build_android.sh](scripts/build_android.sh). First launch prompts for your own server URL or pairing link — open-source builds embed zero hardcoded endpoints.
4. See [docs/REMOTE_ACCESS.md](docs/REMOTE_ACCESS.md) and [docs/SYNC-PROTOCOL.md](docs/SYNC-PROTOCOL.md).

---

## Core Workflows

```bash
# 1. Capture & govern engineering decisions (deduplicated, typed, layered)
st-cli remember "Use optimistic locking on index schema migrations" --type decision
st-cli briefing                                 # Daily governance & conflict summary

# 2. Hybrid recall, graph neighborhood & pre-release claim verification
st-cli search "cache consistency" --rerank     # BM25 + Vector RRF + Reranker
st-cli graph "index-svc" -n 5                   # Entity neighborhood & evidence chunks
st-cli verify --file ./release-notes.md --llm   # Fact-check claims against memory

# 3. Continuous session indexing & redacted cross-agent handoff
st-cli sessions watch install                   # Background incremental session sync
st-cli sessions search "ERR_CONNECTION_RESET"   # FTS5 search across agent transcripts
st-cli sessions export codex:abc123 --format handoff --redact

# 4. Vendor-neutral knowledge export
st-cli wiki read index-svc                      # Synthesized entity wiki page
st-cli export                                   # Export Obsidian / OKF bundle
```

Full command reference: [docs/CLI-GUIDE.md](docs/CLI-GUIDE.md).

---

## Scope & Non-Goals

- **Best fit for**: Individuals and small-to-medium engineering teams who want local-first ownership, zero external database ops, traceable memory evolution, and unified recall across multiple AI coding assistants.
- **Non-goals**:
  - Distributed multi-billion-vector cluster orchestration.
  - Multi-tenant hosted SaaS billing or centralized telemetry control planes.
  - Writing custom ML runtimes or storage engines from scratch (Shutong deliberately delegates those to `llama.cpp`, `Candle`, and `SQLite`).

---

## Documentation

| Topic | Document |
|---|---|
| Documentation Hub | [docs/README.md](docs/README.md) |
| Full CLI Manual | [docs/CLI-GUIDE.md](docs/CLI-GUIDE.md) |
| Remote Access & Auth Boundaries | [docs/REMOTE_ACCESS.md](docs/REMOTE_ACCESS.md) |
| Multi-Device Sync Protocol | [docs/SYNC-PROTOCOL.md](docs/SYNC-PROTOCOL.md) |
| Rust MCP Design (53 Tools) | [docs/MCP-RUST-DESIGN.md](docs/MCP-RUST-DESIGN.md) |
| HTTP API Inventory | [docs/API-INVENTORY.md](docs/API-INVENTORY.md) |
| Data Ownership & Storage ADR | [docs/DATA-OWNERSHIP.md](docs/DATA-OWNERSHIP.md) · [docs/STORAGE-EVOLUTION.md](docs/STORAGE-EVOLUTION.md) |
| Retrieval Evaluation Guide | [docs/evals/README.md](docs/evals/README.md) |
| Security Policy | [SECURITY.md](SECURITY.md) |

<details>
<summary>Project Structure</summary>

```text
shutong/
├── README.md               # English README (default)
├── README.zh-CN.md         # Simplified Chinese README
├── Cargo.toml              # Rust workspace root (apps/* + crates/*; excludes desktop/src-tauri)
├── apps/
│   ├── kernel/             # shutong-kernel (st-kernel, spike, llmprobe)
│   ├── cli/                # shutong-cli (st-cli)
│   └── mcp/                # shutong-mcp (st-mcp)
├── crates/
│   ├── shutong-home/       # Pure-std ST_HOME isolation & credential policy
│   ├── shutong-session/    # Shared session scanner & SQLite/JSONL parsers
│   └── shutong-client/     # Shared 53-tool MCP registry & HTTP bridge client
├── desktop/
│   ├── src-tauri/          # Desktop & Android Tauri shell and mobile onboarding
│   └── ui/                 # React + Tailwind + Sigma.js Web workbench (/ui/)
├── docs/                   # Architecture, protocol specs, CLI manual, and sample evals
├── corpus/                 # Corpus inbox/parsed/raw directory conventions
├── scripts/                # Build, packaging, deployment, and OSS audit scripts
├── install.sh              # Local Rust binary installer
├── Dockerfile / docker-compose.yml
├── SECURITY.md
└── LICENSE                 # Apache-2.0 License
```

</details>

---

## References & Acknowledgments

As a **glue project**, Shutong stands on proven open-source infrastructure and draws product, memory-model, and UI inspiration from:

### Product, Memory & UI Inspiration

| Project | Inspiration Drawn |
|---|---|
| **[Orca](https://github.com/stablyai/orca)** | Desktop workbench layout, panel density, and UI/UX shell structure |
| **[Magpie](https://usemagpie.ai)** | Clean visual hierarchy, workspace navigation, and calm developer-tool craft |
| **[Nowledge Mem](https://mem.nowledge.co)** ([GitHub](https://github.com/nowledge-co/nowledge-mem)) | Memory evolution chains, crystallization, multi-harness ingestion, and "Access Anywhere" flow |
| **[WeKnora](https://github.com/Tencent/WeKnora)** | Per-space `sha1` extraction deduplication fingerprints and structured knowledge-platform patterns |
| **[Hindsight](https://github.com/vectorize-io/hindsight)** | Layered agent memory, multi-strategy retrieval (`retain` / `recall` / `reflect`), and evidence-driven updates |
| **[LightRAG](https://github.com/HKUDS/LightRAG)** | Dual-level knowledge-graph-augmented retrieval concepts |
| **[Obsidian](https://obsidian.md)** | `[[wikilink]]` graph conventions and portable, vendor-neutral Markdown export |

### Core Open-Source Building Blocks

| Component | Role in Shutong |
|---|---|
| **[llama.cpp](https://github.com/ggml-org/llama.cpp)** (`llama-cpp-2`) & **[Candle](https://github.com/huggingface/candle)** | Local GGUF embeddings and local LLM inference (CPU / Apple Metal) |
| **[SQLite](https://www.sqlite.org)** (`rusqlite`) & **FTS5** | Embedded transactional persistence, session full-text search, and vector BLOB storage |
| **[Tauri 2](https://github.com/tauri-apps/tauri)** | Cross-platform desktop and Android native shell |
| **[Axum](https://github.com/tokio-rs/axum)** & **[Tokio](https://github.com/tokio-rs/tokio)** | Async HTTP server and Streamable HTTP MCP transport |
| **[jieba-rs](https://github.com/messense/jieba-rs)** | Chinese word segmentation for BM25 lexical scoring |
| **[React](https://react.dev)**, **[Tailwind CSS](https://tailwindcss.com)**, **[Sigma.js](https://github.com/jacomyal/sigma.js)** & **[Graphology](https://github.com/graphology/graphology)** | Web workbench UI and interactive graph visualization (Louvain communities, ForceAtlas2) |
| **[Model Context Protocol (MCP)](https://modelcontextprotocol.io)** | Standardized context and tool protocol for AI coding assistants |

---

## Contributing & Security

Before submitting a pull request, run the built-in compliance audit, UI build, and Rust test suites:

```bash
bash scripts/oss_audit.sh
(cd desktop/ui && npx tsc -b && npm run build)
cargo test --workspace --no-fail-fast
```

For vulnerability reporting and self-hosting hardening advice, see [SECURITY.md](SECURITY.md). For repository layout, dependency rules, and contributor workflows, see [ARCHITECTURE.md](ARCHITECTURE.md) and [CONTRIBUTING.md](CONTRIBUTING.md).

## License

This project is open-sourced under the [Apache License 2.0](LICENSE).
