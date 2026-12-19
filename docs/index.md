---
layout: home

hero:
  name: Shutong 书童
  text: AI 编码代理的本地优先记忆内核
  tagline: 单一 Rust 内核提供混合检索、知识图谱、53 个 MCP 工具面与多端增量同步——为 Claude Code、Codex、Cursor、Gemini CLI 等工具提供共享长期记忆。
  image:
    src: /logo.png
    alt: Shutong Memory Spark Logo
  actions:
    - theme: brand
      text: CLI 快速接入 →
      link: /CLI-GUIDE
    - theme: alt
      text: MCP 工具规格 (53)
      link: /MCP-RUST-DESIGN
    - theme: alt
      text: HTTP API 清单 (289)
      link: /API-INVENTORY

features:
  - title: st-cli 全量手册
    details: 覆盖 35 条命令、六大功能域、core/full 工具档位、环境变量调试与远程薄客户端接入流程。
    link: /CLI-GUIDE
  - title: Rust MCP 工具面
    details: 支持 Streamable HTTP (/mcp) 与 stdio (st-mcp)，内置 SCOPED (27) / UNSUPPORTED (21) / EXEMPT (5) 三层空间权限隔离。
    link: /MCP-RUST-DESIGN
  - title: 289 条 HTTP 路由清单
    details: 与 apps/kernel/src/lib.rs 源码同源生成的最新 HTTP API 全景参考，按核心、认证与 V2 分域组织。
    link: /API-INVENTORY
  - title: 远程接入与多端同步
    details: 涵盖反向代理、一次性配对码兑换、角色钉住、Outbox/Inbox 增量事件与分块 Blob 同步协议。
    link: /REMOTE_ACCESS
  - title: 数据归属与存储演进
    details: 详述 SQLite kernel.db / FTS5 / 向量索引分工边界、真相源 Markdown 文件与 schema 演进规则。
    link: /DATA-OWNERSHIP
  - title: 检索评测与品牌规范
    details: 内置 st-cli eval 长程记忆检索回归格式规范，以及 Memory Spark Logo 的矢量与平台图标资产说明。
    link: /evals/
---
