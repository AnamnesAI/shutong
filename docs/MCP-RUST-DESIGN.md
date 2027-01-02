# Rust MCP 协议与 53 工具规格

> `st-kernel` 内置的 Streamable HTTP MCP 服务端（`/mcp`）与独立的 stdio 桥接客户端 `st-mcp` 共享同一份工具定义源文件（`crates/shutong-client/src/mcp_tools.rs`）。

---

## 1. 架构与双通道设计

| 组件 | 形态 | 适用宿主 | 通信链路 |
|---|---|---|---|
| **`/mcp`（内置端点）** | `st-kernel` HTTP 路由（`POST /mcp`） | Claude Code、ZCode、远程 HTTP MCP 客户端 | 宿主 → HTTPS/HTTP（`x-shutong-key`）→ `st-kernel` |
| **`st-mcp`（stdio 薄壳）** | Rust 独立二进制 | Codex、Cursor、Gemini CLI 等 stdio MCP 宿主 | 宿主 stdin/stdout JSON-RPC → `st-mcp` → `ST_MCP_BASE/mcp` |

设计原则：
1. **单源工具定义**：`TOOLS` 静态表由 `st-kernel` 与 `st-mcp` 编译期共同引入，消除两端 schema 漂移。
2. **薄转发边界**：`st-mcp` 不直接访问数据库与模型文件，断网或内核未启动时返回明确 JSON-RPC 错误。
3. **统一鉴权头**：远程或本地鉴权统一使用 `x-shutong-key`（机器令牌 `cli_token` 或远程用户身份密钥），不接受 URL query 传参。

---

## 2. 工具档位（`full` / `core`）

针对上下文窗口较小的模型或轻量化场景，MCP 支持两档工具面切换：

- **`full` 档（默认）**：`tools/list` 暴露全部 **53 个** 工具。
- **`core` 档**：只暴露 **8 个**高频读写工具（按 `TOOLS` 顺序）：
  `search_work_memory`、`remember`、`graph_search`、`upload_session`、`wiki_read`、`recall_with_evidence`、`fs_find`、`context_pack`。
  在 `core` 档下调用档外工具会在分发层被直接拒绝，并返回 `"该工具不在 core 档，需 full 档"`。

**档位配置方式**：
- CLI 接线：`st-cli setup --tool <宿主> --profile core`（重跑不带 `--profile` 即恢复 `full`）。
- stdio 宿主：环境变量 `ST_MCP_PROFILE=core`。
- HTTP 直连：请求头 `x-st-mcp-profile: core`。
- 归一化规则：仅精确匹配 `"core"` 时生效，未指定或其他非法值一律按 `full` 处理。

---

## 3. 身份作用域与空间隔离语义

当客户端使用**非全权身份密钥**（`viewer` / `editor` 等受限身份，见 [REMOTE_ACCESS.md](REMOTE_ACCESS.md)）访问 `/mcp` 时，分发层会按工具所属类别强制执行空间边界：

| 分类 | 工具数量 | 行为说明 |
|---|---|---|
| **`SPACE_SCOPED_TOOLS`** | 27 | 分发层自动注入或校验 `space` / `scope_spaces`，确保检索、写入、审裁、影响面与会话全文检索严格限定在授权空间内；跨空间操作直接拒绝 |
| **`SPACE_UNSUPPORTED_TOOLS`** | 21 | 无空间维度的全局能力（实体 Wiki 全局视图、全局任务队列写操作、Artifact 全局桶、`ingest_corpus` 等），受限身份调用直接拒绝 |
| **`SPACE_EXEMPT_TOOLS`** | 5 | `scan_sessions`、`session_search`、`queue_status`、`kg_stats`、`follow_up`；允许调用但对受限身份自动脱敏（剥离宿主目录前缀或跨空间聚合计数） |

> 本机或持有机器全权令牌（`cli_token` / `root`）时拥有全空间读写权限，不受上述裁剪限制。

---

## 4. Schema 结构防漂移锚点

`crates/shutong-client/src/mcp_tools.rs` 内的单测 `u2_schema_structure_hash_anchor` 对去除了 `description` 文本后的 53 个工具 JSON Schema（`required`、参数名、枚举值、类型、`example`）计算确定性哈希，用于防止无意破坏工具调用契约：

- 当前 `u2::STRUCT_HASH`：**`0x86242248bd2eac38`**
- 长度约束：默认单工具 `inputSchema` ≤ 650 字符（特例：`search_work_memory` ≤ 1,550、`fs_find` ≤ 1,000、`remember` ≤ 1,100、`search_sessions` ≤ 1,150），53 个工具总计不超过预设预算上限 `18,500`（英文工具与参数描述）。

---

## 5. 全量 53 工具一览

### 检索、上下文与事实核查（16）

| 工具名 | 后端端点 | 身份作用域分类 | 职责概述 |
|---|---|---|---|
| `search_work_memory` | `POST /api/search` | `SCOPED` | 混合检索语料块与记忆（`hybrid` / `vector` / `bm25` / `deep`，支持 `trim` / `deep_rerank`） |
| `recall_with_evidence` | `GET /api/recall_evidence` | `UNSUPPORTED` | 面向记忆面的混合检索并返回支撑证据块计数 |
| `graph_search` | `POST /api/graph_search` | `UNSUPPORTED` | 实体语义命中后回查 `kernel.db` 实时语料块 |
| `claims_check` | `POST /api/claims_check` | `SCOPED` | 将长文本或报告拆句，对照记忆库核查是否被支撑、冲突或已被取代 |
| `context_pack` | `POST /api/v2/context/pack` | `SCOPED` | 按查询、diff 文本或工单号打包相关规则、记忆与图谱邻域 |
| `context_bundle` | `GET /api/v2/context/bundle` | `SCOPED` | 会话启动上下文包（支持按 `cwd` 命中项目规则路由与简报预览） |
| `impact_scan` | `POST /api/v2/impact/scan` | `SCOPED` | 从代码 diff 抽取标识符锚点，反查可能受影响的记忆并可选挂复核标记 |
| `fs_find` | `GET /api/v2/fs` | `UNSUPPORTED` | 虚拟记忆文件系统检索（`ls` / `cat` / `grep` / `recall` / `find`，支持 `prefix` 字面量前缀过滤） |
| `fs_write` | `POST /api/v2/fs` | `UNSUPPORTED` | 覆写指定 `/memories/{id}`（默认关闭，需开启 `ST_FS_WRITE=1`） |
| `wiki_list` | `GET /api/wiki_list` | `UNSUPPORTED` | 列出已生成的实体 Wiki 页面及体积 |
| `wiki_read` | `POST /api/wiki_read` | `UNSUPPORTED` | 读取指定实体的 Wiki 页面全文 |
| `wiki_gen` | `POST /api/wiki_gen` | `UNSUPPORTED` | 触发或强制重新生成指定实体的 Wiki 页面 |
| `wiki_topics` | `GET /api/v2/wiki/topics` | `UNSUPPORTED` | 获取知识图谱主题社区投影列表 |
| `entity_search` | `GET /api/graph` | `SCOPED` | 获取实体与共现边概览图谱 |
| `topics_list` | `GET /api/graph_insight_hist` | `UNSUPPORTED` | 获取主题历史洞察分布 |
| `related_entities` | `GET /api/graph_bridges` | `UNSUPPORTED` | 查询跨实体共现与桥接实体 |

### 记忆管理、演化与审裁（16）

| 工具名 | 后端端点 | 身份作用域分类 | 职责概述 |
|---|---|---|---|
| `remember` | `POST /api/remember` | `SCOPED` | 写入 7 类结构化记忆（含余弦去重、`event_date`、`valid_until`、`source_kind` 与 `author` 归因） |
| `recall_memory` | `GET /api/memories` | `SCOPED` | 按空间列出记忆条目（按重要度与时间倒序） |
| `memories_recent` | `GET /api/memories` | `SCOPED` | 读取近期活跃记忆列表 |
| `improve_memory` | `POST /api/improve` | `SCOPED` | 对记忆进行正/负评分及反馈（连续差评触发 `outdated` 标记） |
| `forget_stale_memories` | `POST /api/forget` | `SCOPED` | 过期记忆归档预览（`dry_run`）或执行（保护规则/决策/教训类） |
| `list_pending_memories` | `GET /api/pending` | `SCOPED` | 查看低置信度待确认记忆队列 |
| `resolve_pending_memory` | `POST /api/pending_resolve` | `SCOPED` | 转正入库或拒绝待确认候选记忆 |
| `list_flags` | `GET /api/flags` | `SCOPED` | 查看矛盾、重复、变更影响等待处理标记 |
| `resolve_flag` | `POST /api/flag_resolve` | `SCOPED` | 将标记置为已解决或忽略 |
| `evolve_chain` | `GET /api/memory_graph` | `UNSUPPORTED` | 读取记忆 `evolves` 演化关系图与连通分量 |
| `adjudicate` | `POST /api/adjudicate` | `SCOPED` | 创建新旧记忆冲突审裁计划 |
| `adjudicate_plans` | `GET /api/adjudicate_plans` | `SCOPED` | 查看待审裁预演计划列表 |
| `adjudicate_apply` | `POST /api/v2/review/act` | `SCOPED` | 对复核事件执行两段式预览/确认动作（如合并或归档） |
| `memory_link` | `POST /api/memory_link` | `SCOPED` | 在两条记忆之间建立语义关系边（`supports` / `challenges` 等） |
| `memory_relation_suggest` | `POST /api/v2/links/suggest` | `SCOPED` | 基于向量近邻与实体共现推荐潜在关联记忆 |
| `follow_up` | `GET /api/follow_ups` | `EXEMPT` | 获取近期到期的跟进提醒列表 |

### 文档库与知识摄取（5）

| 工具名 | 后端端点 | 身份作用域分类 | 职责概述 |
|---|---|---|---|
| `add_document` | `POST /api/add_document` | `SCOPED` | 写入 Markdown 文档并入库（支持 `kb: true` 生成稳定知识库卷） |
| `write_document` | `POST /api/write_document` | `SCOPED` | 全量覆写已存在的 `type=lib` 知识库卷宗 |
| `doc_link_supplement` | `POST /api/doc_supplement` | `SCOPED` | 登记或解除知识库增补篇与母卷的附属关系 |
| `extract_memories` | `POST /api/extract_memories` | `SCOPED` | 从文档或正文抽取候选记忆（含指纹防重与置信分流） |
| `ingest_corpus` | `POST /api/ingest` | `UNSUPPORTED` | 触发指定目录或收件箱语料的增量入库 |

### 会话采集与全文检索（5）

| 工具名 | 后端端点 | 身份作用域分类 | 职责概述 |
|---|---|---|---|
| `upload_session` | `POST /api/session_upload` | `SCOPED` | 幂等上传结构化 AI 会话分片（支持按 `cwd` 自动路由目标空间） |
| `scan_sessions` | `GET /api/session_scan` | `EXEMPT` | 扫描主机本地各 AI 工具会话文件清单（受限身份下仅返回文件名） |
| `session_search` | `GET /api/session_scan` | `EXEMPT` | `scan_sessions` 的兼容别名 |
| `import_session` | `POST /api/session_import` | `SCOPED` | 从本机落盘会话文件直接解析导入 |
| `search_sessions` | `GET /api/v2/sessions/search` | `SCOPED` | 基于 FTS5 与中文分词的会话消息级全文检索、覆盖率查询与会话导出（`export_key` 支持 `handoff`/`md`/`json`） |

### 队列、图谱统计与运维工具（11）

| 工具名 | 后端端点 | 身份作用域分类 | 职责概述 |
|---|---|---|---|
| `queue_status` | `GET /api/queue_status` | `EXEMPT` | 查看后台任务队列各状态计数 |
| `queue_jobs` | `GET /api/queue` | `UNSUPPORTED` | 查看后台任务队列明细列表 |
| `queue_add` | `POST /api/queue/add` | `UNSUPPORTED` | 向后台队列提交维护任务（如 `ingest`、`entities_rebuild`、`chunks_dedup` 等） |
| `kg_stats` | `GET /api/stats` | `EXEMPT` | 获取记忆、分块、实体与共现边规模统计 |
| `ontology_read` | `GET /api/ontology` | `UNSUPPORTED` | 读取实体类型与关系本体词表 |
| `get_briefing` | `GET /api/briefing` | `UNSUPPORTED` | 获取每日工作记忆简报 |
| `list_crystals` | `GET /api/crystals` | `UNSUPPORTED` | 列出已沉淀的知识结晶 |
| `skill_report` | `GET /api/skill_list` | `UNSUPPORTED` | 获取团队技能清单及状态 |
| `artifact_create` | `POST /api/artifact_save` | `UNSUPPORTED` | 创建可持久化交付产物条目 |
| `artifact_update` | `POST /api/artifact_save` | `UNSUPPORTED` | 更新已有产物内容 |
| `artifacts_list` | `GET /api/artifacts` | `UNSUPPORTED` | 列出当前保存的产物清单 |
