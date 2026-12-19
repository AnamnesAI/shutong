<div align="center">

<img src="docs/logo/icon-macos.png" width="112" alt="Shutong Logo" />

# 书童 Shutong

**面向个人与团队的本地优先、自托管 AI 工作记忆工作台**

[![License](https://img.shields.io/badge/License-Apache_2.0-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/Built_with-Rust-orange.svg)](Cargo.toml)
[![Tauri 2](https://img.shields.io/badge/Shell-Tauri_2-24C8DB.svg)](desktop/src-tauri/Cargo.toml)
[![MCP](https://img.shields.io/badge/MCP-53_Tools-6366F1.svg)](docs/MCP-RUST-DESIGN.md)
[![Deployment](https://img.shields.io/badge/Deploy-Self--Hosted-22C55E.svg)](docker-compose.yml)

[English](README.md) · **简体中文**

[为什么需要书童](#为什么需要书童) · [系统架构](#系统架构) · [AI 宿主兼容矩阵](#ai-宿主兼容矩阵) · [快速开始](#快速开始) · [核心工作流](#核心工作流) · [参考项目与致谢](#参考项目与开源致谢)

</div>

> **胶水项目声明**
>
> 书童（Shutong）明确是一个**「胶水项目」**：我们不重复造轮子去重写底层推理引擎、嵌入式数据库、图渲染或记忆理论基础设施，而是将社区中久经验证的开源组件粘合在一起，并吸收多款优秀记忆与工作台项目的产品及架构思路，组装成一个可单二进制自托管的 AI 记忆工作台。完整致谢与灵感来源见 [参考项目与开源致谢](#参考项目与开源致谢)。

---

## 为什么需要书童

团队或个人长期使用 AI 编程助手时，通常会遇到三个反复出现的痛点：

1. **跨工具会话失忆**：上下文散落在各自独立的客户端日志里（`Claude Code`、`Codex`、`Cursor`、`Gemini CLI`、`ZCode` 等），换设备或开新会话就丢失前因后果。
2. **普通 RAG 陈旧且互相打架**：单纯做切片召回会把已作废的旧口径和最新规则一起喂给模型，缺乏证据级别、演化版本与人工审裁机制。
3. **运维过重**：传统知识库往往依赖外置向量数据库、消息队列与多语言后端，个人或小团队维护成本高。

| 能力维度 | 普通向量 RAG | 多容器知识库平台 | 云端记忆 SaaS | **书童（Shutong）** |
|---|---|---|---|---|
| **部署形态** | 应用 + 外置向量库 | 4~8 个容器编排 | 托管闭源服务 | **纯 Rust 单内核 (`st-kernel`) + SQLite** |
| **数据主权与离线** | 自托管 | 自托管 | 第三方云端 | **本地优先 SQLite + Markdown 原文层** |
| **演进、溯源与审裁** | 无 | 有限支持 | 有限 | **版本快照对比/回滚、冲突检测、两段式审裁** |
| **多 AI 工具会话回流** | 手动导入 | 依赖连接器 | 仅 SDK 接入 | **后台增量 `sessions watch` + 脱敏交接包** |
| **桌面与移动端体验** | 仅 Web | 仅 Web | Web 控制台 | **Tauri 2 桌面端 + 自适应完整版 Android APK** |

---

## 系统架构

```mermaid
flowchart TB
    subgraph Clients["客户端与 AI 工具宿主"]
        UI["Web / Tauri 桌面端工作台"]
        MOB["Android 客户端 (/ui/)"]
        CLI["st-cli 与生命周期钩子"]
        MCP_C["MCP 宿主 (Claude / Codex / Cursor / ZCode)"]
    end

    subgraph Kernel["st-kernel (单二进制 Rust 内核 · 127.0.0.1:8431)"]
        GW["HTTP API + Streamable HTTP /mcp (53 工具) + 鉴权与空间隔离"]
        RET["混合检索 (常驻 FlatIndex · BM25 · 图谱扩展 · 精排)"]
        GOV["记忆治理 (演进版本链 · 分层规则栈 · 两段式审裁)"]
        Q["后台任务队列 + 会话增量同步 + Wiki / 知识结晶"]
    end

    subgraph Foundation["嵌入式本地基础层"]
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

## AI 宿主兼容矩阵

通过 `st-cli setup` 幂等注入 MCP 配置、三事件生命周期钩子与指令区块（自动备份 `.bak-shutong`）：

| AI 宿主 | MCP 传输方式 | 生命周期钩子（启动 / 提问 / 结束） | 指令文件 | `st-cli setup` | 会话扫描 / 增量同步 |
|---|---|---|---|---|---|
| **Claude Code** | Streamable HTTP (`/mcp`) | 三事件（`st-cli hook`） | `~/.claude/CLAUDE.md` | 完整支持 | 支持 |
| **Codex** | stdio (`st-mcp`) | 三事件（`st-cli hook`） | `~/.codex/AGENTS.md` | 完整支持 | 支持 |
| **ZCode** | Streamable HTTP (`/mcp`) | 三事件 | `~/.zcode/AGENTS.md` | 完整支持 | 支持 |
| **Cursor** | stdio (`st-mcp`) | — | `~/.cursorrules` | 完整支持 | 支持 |
| **Gemini CLI** | stdio (`st-mcp`) | — | `GEMINI.md` | 完整支持 | 支持 |
| **OpenClaw** | 手动注册（HTTP 或 stdio） | — | `~/.openclaw/workspace/AGENTS.md` | 仅指令注入 | 支持 |
| **OpenCode / Antigravity** | 手动配置（HTTP 或 stdio） | — | 手动 | 手动 | 支持 |

- **模型支持**：基于 `llama.cpp` 运行本地 GGUF 嵌入模型，基于 `Candle` 运行可选本地推理（支持 CPU 与 Apple Metal），并支持路由至 OpenAI / Anthropic 兼容云端模型且按调用归因 Token。

---

## 快速开始

### 方式一：Docker Compose 一键启动

```bash
# 在仓库根目录执行
docker compose up -d
```

服务默认监听 `8431` 端口，数据与语料通过 `./data -> /app/data` 与 `./corpus -> /app/corpus` 持久化挂载。启动后访问 `http://127.0.0.1:8431/ui/` 创建 `root` 账号并按引导下载本地嵌入模型。

### 方式二：源码编译安装

前置条件：Rust 工具链（`cargo`）、Node.js（`npm`）。

```bash
# 在仓库根目录执行

(cd desktop/ui && npm install && npm run build)
bash install.sh
```

服务就绪后访问 `http://127.0.0.1:8431/ui/`。

### 接入本机 AI 编程助手

```bash
# 为指定工具一键接线（或传入 --tool all）
st-cli setup --tool codex

# 任何支持 HTTP MCP 或读取 /skill.md 的代理均可按契约自助接入：
# http://127.0.0.1:8431/skill.md
```

### 远程接入与移动端（Android）

1. 在服务端前挂载 Nginx / Traefik / Caddy / Cloudflare Tunnel 等 HTTPS 反向代理终止 TLS，按需叠加 SSO（`forwardAuth`）或内层身份密钥。
2. 在主机界面「连接中心 → 随处访问」设置公网基址并生成一次性配对链接（默认 600 秒有效、单次兑换）。
3. 在 [desktop/src-tauri](desktop/src-tauri) 下按 [scripts/build_android.sh](scripts/build_android.sh) 构建 Android APK。首次启动引导页由用户自行填写自建服务器地址与密钥或粘贴配对链接，开源构建不含任何预设服务端地址。
4. 详情参见 [docs/REMOTE_ACCESS.md](docs/REMOTE_ACCESS.md) 与 [docs/SYNC-PROTOCOL.md](docs/SYNC-PROTOCOL.md)。

---

## 核心工作流

```bash
# 1. 沉淀决策记忆与每日治理简报
st-cli remember "索引表结构迁移统一采用乐观锁校验" --type decision
st-cli briefing                                 # 查看近期变更、冲突与健康度简报

# 2. 混合召回、图谱邻域与发布前主张核查
st-cli search "缓存一致性" --rerank              # BM25 + 向量 RRF 融合 + 精排
st-cli graph "index-svc" -n 5                   # 实体关系邻域与支撑证据块
st-cli verify --file ./release-notes.md --llm   # 对照已有记忆校验报告结论

# 3. 后台无感会话同步、全文检索与脱敏交接包导出
st-cli sessions watch install                   # 常驻后台增量同步多宿主会话
st-cli sessions search "ERR_CONNECTION_RESET"   # FTS5 跨工具会话消息检索
st-cli sessions export codex:abc123 --format handoff --redact

# 4. 厂商中立的知识导出
st-cli wiki read index-svc                      # 查看生成的实体 Wiki 页
st-cli export                                   # 导出 Obsidian / OKF 开放知识包
```

完整 CLI 手册参见：[docs/CLI-GUIDE.md](docs/CLI-GUIDE.md)。

---

## 适用边界与非目标

- **最适合**：重视数据本地主权、希望零外部数据库维护、需要跨多种 AI 编程工具沉淀可溯源工作记忆的个人开发者与中小团队。
- **非目标**：
  - 不追求亿级向量规模的分布式集群调度；
  - 不构建多租户云端商业 SaaS 计费与中心化控制面；
  - 不从零自研底层 ML 运行时或持久化存储引擎（显式依托 `llama.cpp`、`Candle` 与 `SQLite`）。

---

## 文档导航

| 主题 | 文档 |
|---|---|
| 文档总览 | [docs/README.md](docs/README.md) |
| CLI 完整手册 | [docs/CLI-GUIDE.md](docs/CLI-GUIDE.md) |
| 远程接入与安全边界 | [docs/REMOTE_ACCESS.md](docs/REMOTE_ACCESS.md) |
| 多端增量同步协议 | [docs/SYNC-PROTOCOL.md](docs/SYNC-PROTOCOL.md) |
| Rust MCP 协议设计（53 工具） | [docs/MCP-RUST-DESIGN.md](docs/MCP-RUST-DESIGN.md) |
| HTTP API 接口清单 | [docs/API-INVENTORY.md](docs/API-INVENTORY.md) |
| 数据归属与存储演进 ADR | [docs/DATA-OWNERSHIP.md](docs/DATA-OWNERSHIP.md) · [docs/STORAGE-EVOLUTION.md](docs/STORAGE-EVOLUTION.md) |
| 检索评测脚本说明 | [docs/evals/README.md](docs/evals/README.md) |
| 安全策略与加固建议 | [SECURITY.md](SECURITY.md) |

<details>
<summary>仓库目录结构</summary>

```text
shutong/
├── README.md               # 英文主说明（默认）
├── README.zh-CN.md         # 简体中文说明
├── Cargo.toml              # Rust 工作区根清单（apps/* + crates/*；排除 desktop/src-tauri）
├── apps/
│   ├── kernel/             # shutong-kernel（st-kernel、spike、llmprobe）
│   ├── cli/                # shutong-cli（st-cli）
│   └── mcp/                # shutong-mcp（st-mcp）
├── crates/
│   ├── shutong-home/       # 纯 std 的 ST_HOME 隔离与凭证策略库
│   ├── shutong-session/    # 共享会话扫描与 SQLite/JSONL 解析库
│   └── shutong-client/     # 共享 53 工具 MCP 注册表与 HTTP 桥接客户端
├── desktop/
│   ├── src-tauri/          # 桌面端与 Android Tauri 壳及本地引导页
│   └── ui/                 # React + Tailwind + Sigma.js Web 工作台（/ui/）
├── docs/                   # 架构文档、协议规范、CLI 手册与示例评测集
├── corpus/                 # 本地语料目录规范（inbox / parsed / raw）
├── scripts/                # 构建、部署、打包与开源合规审计脚本
├── install.sh              # 本地 Rust 三件套安装脚本
├── Dockerfile / docker-compose.yml
├── SECURITY.md
└── LICENSE                 # Apache-2.0 License
```

</details>

---

## 参考项目与开源致谢

作为**胶水项目**，书童站在众多优秀开源基础设施之上，并在交互体验、记忆模型与检索架构上直接借鉴了以下项目：

### 产品设计、记忆模型与 UI 参考

| 项目 | 借鉴方向 |
|---|---|
| **[Orca](https://github.com/stablyai/orca)** | 桌面端工作台布局、信息密度与整体 UI/UX 壳层风格 |
| **[Magpie](https://usemagpie.ai)** | 克制清晰的视觉层级、导航结构与开发者工具交互质感 |
| **[Nowledge Mem](https://mem.nowledge.co)**（[GitHub](https://github.com/nowledge-co/nowledge-mem)） | 记忆演化链、知识结晶、多宿主会话回流与「随处访问」体验 |
| **[WeKnora](https://github.com/Tencent/WeKnora)** | 按空间分域的 `sha1` 萃取指纹止重抑制与知识平台 RAG 思路 |
| **[Hindsight](https://github.com/vectorize-io/hindsight)** | 智能体分层记忆、多路检索（`retain` / `recall` / `reflect`）与证据驱动更新 |
| **[LightRAG](https://github.com/HKUDS/LightRAG)** | 知识图谱与向量结合的双层检索范式 |
| **[Obsidian](https://obsidian.md)** | `[[wikilink]]` 双链语法与厂商中立的 Markdown 知识导出规范 |

### 核心底层开源组件

| 组件 | 在书童中的职责 |
|---|---|
| **[llama.cpp](https://github.com/ggml-org/llama.cpp)**（`llama-cpp-2`）与 **[Candle](https://github.com/huggingface/candle)** | 本地 GGUF 嵌入计算与本地 LLM 推理（支持 CPU 与 Apple Metal） |
| **[SQLite](https://www.sqlite.org)**（`rusqlite`）与 **FTS5** | 嵌入式事务存储、会话全文检索与向量持久化 |
| **[Tauri 2](https://github.com/tauri-apps/tauri)** | 跨平台桌面端与 Android 原生应用外壳 |
| **[Axum](https://github.com/tokio-rs/axum)** 与 **[Tokio](https://github.com/tokio-rs/tokio)** | 异步 HTTP 服务与 Streamable HTTP MCP 通道 |
| **[jieba-rs](https://github.com/messense/jieba-rs)** | BM25 词法检索中文分词 |
| **[React](https://react.dev)**、**[Tailwind CSS](https://tailwindcss.com)**、**[Sigma.js](https://github.com/jacomyal/sigma.js)** 与 **[Graphology](https://github.com/graphology/graphology)** | Web 工作台与交互式知识图谱渲染（Louvain 聚类、ForceAtlas2 布局） |
| **[Model Context Protocol (MCP)](https://modelcontextprotocol.io)** | 面向各类 AI 编程工具的标准化上下文与工具接入协议 |

---

## 贡献与安全

提交代码前，请先运行内置开源合规审计、前端构建检查与 Rust 核心测试：

```bash
bash scripts/oss_audit.sh
(cd desktop/ui && npx tsc -b && npm run build)
cargo test --workspace --no-fail-fast
```

安全漏洞上报与自托管加固指南请见 [SECURITY.md](SECURITY.md)。仓库模块职责、依赖方向与新增页面/接口指引请见 [ARCHITECTURE.md](ARCHITECTURE.md) 与 [CONTRIBUTING.md](CONTRIBUTING.md)。

## 开源协议

本项目基于 [Apache License 2.0](LICENSE) 开源。
