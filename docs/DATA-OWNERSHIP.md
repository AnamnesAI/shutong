# ADR-D1 · 数据归属与权威源

> 状态：**已生效** · 关联：`SYNC-PROTOCOL.md`、`REMOTE_ACCESS.md`

## 1. 数据根目录与数据库分工

运行数据统一保存在 `$ST_HOME`（桌面端默认位于系统应用数据目录，如 macOS 下 `~/Library/Application Support/com.shutong.desktop/`，容器或 CLI 可通过环境变量 `ST_HOME` 覆盖）：

| 数据库 / 目录 | 作用与承载内容 | 备注 |
|---|---|---|
| `kernel.db` | **检索索引与知识图谱主库**：chunks、记忆向量索引、图谱表（`kg_entities`、`kg_relations`、`entities`、`cooccur` 等）、摄取账本 `ingest_ledger` | 单内核独占写入口 |
| `memory.db` | **记忆本体、空间与治理库**：`memories`、`links`、`spaces`、`flags`、`crystals`、`guidance_rules`、`audit_log`、`adjudication_plans` | 事实源与审裁记录 |
| `queue.db` | 后台异步任务队列与执行状态 | 调度持久化 |
| `usage.db` | Token 用量与成本归因统计 | 按日/用途汇总 |
| `corpus/inbox` 等 | 原始语料、知识库卷（`type=lib`）与会话导出文件 | 语料原文层 |

**单实例不变式**：同机同一时刻只允许一个 `st-kernel` 实例监听默认端口（`127.0.0.1:8431`），由单一数据根目录统一服务 Desktop UI、MCP 与 CLI，避免双实例并发写入或数据根漂移。

## 2. 权威源与 `origin` 保护策略

为避免增量刷新、导入脚本与本机原生写入互相覆盖，系统通过 `origin` 字段区分数据来源并保护原生创作：

| 对象 | 原生写入 (`origin='desktop'`) | 外部导入 / 刷新路径 | 权威源规则 |
|---|---|---|---|
| 记忆 (`remember` / UI / MCP) | 写入 `memory.db` 并同步向量至 `kernel.db` | 不删、不覆盖 `origin='desktop'` 记录 | **本机写入优先** |
| 知识库与语料块 (`add_document` / `write_document` / `ingest`) | 写入 `corpus/` 与 `kernel.db` | 只处理对应 `origin` 范围，不误删原生文档 | **本机写入优先** |
| `entities` / `cooccur` | 后台按 `chunks` 重建 | 随文本块变化触发派生刷新 | 派生索引（可重建） |
| `ingest_ledger` | 基于内容指纹做幂等去重账本 | 避免重复切块与重复嵌入 | 本机幂等控制 |

## 3. 版本化迁移与备份规范

1. **幂等迁移**：启动时检查 `PRAGMA user_version` 并顺序执行轻量增量 DDL，历史库升级时可安全重复执行。
2. **备份纪律**：执行批量清理、结构迁移或高风险批处理前，先通过备份脚本保存冷备份到独立 `backups/` 目录，**操作路径一律使用明确绝对路径并在备份确认后再执行写入**。
3. **跨设备同步**：多端通过增量 Outbox/Inbox 与基于时间戳/版本的修订语义协调状态（详见 [SYNC-PROTOCOL.md](SYNC-PROTOCOL.md)）。
