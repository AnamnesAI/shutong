# 书童接入指南（SHUTONG CONNECT SKILL）

**规范 URL**: `http://127.0.0.1:8431/skill.md`（本机形态）/ `https://<主机域名>/skill.md`（远程形态，凭据鉴权）
**受众**: AI 编码代理与接入方工程师（Codex / Claude Code / Cursor / ZCode 等）
**作用**: `st-cli` 薄客户端三步接入 + 35 条命令总览 + 常见工作流 + 远程形态边界 + 排障。接线后代理获得：53 个 MCP 工具（`/mcp`）、三事件钩子（开场简报/提示词召回/会话归档）、`AGENTS.md` 指令注入。

**凭据与口径（重要）**：
- ZCode MCP 的 `type` 必须写 **`"http"`**（写为 `streamableHttp` 会被客户端静默丢弃）。
- 鉴权头一律 **`x-shutong-key: <密钥>`**（机器令牌 cli_token 或远程身份 key；旧 Bearer 形态已弃用）
- 密钥只写入配置文件，**不回显在对话里、不入库、不外发**

---

## 1. 快速接入（三步）

### 第 1 步：安装薄客户端

远程形态（连接团队主机）——薄客户端包（`st-cli` / `st-mcp` / `setup.sh`）解压后执行以下命令，按提示输入机器令牌：

```bash
bash setup.sh host.example.com
```

脚本依次做三件事：① `st-cli`/`st-mcp` 装入 `~/.local/bin`；② 密钥落 `~/.shutong/cli_token`（0600）；③ `st-cli setup --tool none --server https://<主机域名>` 持久化 `~/.shutong/client.json`（base+key）——此后裸钩子命令在宿主干净环境也能自动找对主机，无需 shell env。

本机形态（书童 App 跑在本机）：`st-cli` 已随 App 分发（App bin 目录），凭据链（`../data/auth.json` → `~/.shutong/cli_token` 镜像）自动发现，无需安装包。

### 第 2 步：宿主接线

```bash
st-cli setup --tool zcode     # 或 codex|claude_code|cursor|gemini_cli|openclaw|all
```

幂等可重跑：MCP（http 型 `/mcp`）+ 三钩子（SessionStart/UserPromptSubmit/Stop）+ AGENTS.md 托管区块一次写齐；只动 shutong 自己的条目，写前备份 `.bak-shutong`；远程形态自动指向远端。完成后**宿主须重启**才加载 MCP 与钩子；codex 首次接线须在 Codex 会话里跑一次 `/hooks` 审核信任新钩子。

### 第 3 步：验证

```bash
st-cli doctor
```

本机形态：内核健康检查 + 关键锁持有者探测；远程形态：远端可达/身份、`/mcp` 工具面（tools/list）、只读工具实调 kg_stats；不健康退出码 1。宿主重启后新会话问一句「用书童搜一下最近的工作简报」即闭环。

### 完成判定（DoD）与恢复表

- [ ] `st-cli doctor` 健康（退出码 0）
- [ ] `POST <base>/mcp` 的 `tools/list` 返回工具清单（53 个）
- [ ] 三钩子：SessionStart 注入简报+规则栈；UserPromptSubmit 命中触发词（如「上次的…事故」）召回记忆；Stop 归档会话（`st-cli hook --event <事件>` 可裸验）
- [ ] AGENTS.md 含 `SHUTONG:INTEGRATION` 托管区块（setup 注入，幂等替换）
- [ ] 配置改动均有 `.bak-shutong` 备份；他人条目未被触碰；密钥未出现在对话输出

| 恢复场景 | 操作 |
|---|---|
| 误改宿主配置 | 从同目录 `.bak-shutong` 备份恢复 |
| 彻底移除书童接线 | 删 AGENTS.md 的 `SHUTONG:INTEGRATION:START~END` 托管区块 + 宿主配置中 shutong 条目 |
| 换主机/换密钥 | `st-cli connect <新配对链接|URL --key>` 后重跑 `setup --tool <宿主>` |
| 令牌轮换后 401 | 重跑 `st-cli setup --tool <宿主>` 刷新嵌入配置（见第 5 节排障） |

---

### MCP 工具档位（`core` / `full`）

轻量宿主或小上下文模型可切换 **`core` 档**：`tools/list` 只暴露 8 个高频读写工具，调用档外工具会在分发层拒绝并返回 `"该工具不在 core 档，需 full 档"`。8 个工具为：`search_work_memory`、`remember`、`graph_search`、`upload_session`、`wiki_read`、`recall_with_evidence`、`fs_find`、`context_pack`。切换方式：接线时传 `st-cli setup --profile core`（stdio 宿主写入 `ST_MCP_PROFILE=core`，HTTP 宿主写入请求头 `x-st-mcp-profile: core`），或直连 `/mcp` 时携带请求头 `x-st-mcp-profile: core`。缺省、未指定或非法值一律按 **`full` 档**（全表 53 工具）处理；重跑 `st-cli setup --tool <宿主>` 不带 `--profile` 即恢复 `full`。

### MCP 工具总览（53 个，与 `mcp_tools.rs` 同源）

> **身份作用域语义**：使用受限身份密钥（`viewer` / `editor`）接入 `/mcp` 时，工具分为三类：
> - **`SCOPED`（27 个）**：自动注入并校验 `space` / `scope_spaces`，读写与影响面严格隔离在授权空间内；
> - **`UNSUPPORTED`（21 个）**：无空间维度的全局能力（全局 Wiki、Artifact 桶、全局队列写、本机语料目录摄取等），受限身份直接拒绝；
> - **`EXEMPT`（5 个）**：`scan_sessions`、`session_search`、`queue_status`、`kg_stats`、`follow_up`，对受限身份自动脱敏或裁剪跨空间计数。
> 本机或持有机器全权令牌（`cli_token` / `root`）拥有全空间权限，不受上述裁剪限制。

#### 检索与知识
- `search_work_memory` → POST /api/search
- `recall_with_evidence` → GET /api/recall_evidence
- `graph_search` → POST /api/graph_search（语料支撑自 kernel.db chunks 活表实时检索，与 /api/search 同语料源；先实体后语料两段式）
- `claims_check` → POST /api/claims_check
- `context_pack` → POST /api/v2/context/pack（身份作用域内：规则栈仅 space 层、全局技能省略、图谱邻域按授权空间过滤）
- `impact_scan` → POST /api/v2/impact/scan（变更→影响面：从 diff 抽代码锚点，反查引用了被改代码的现行记忆与规则；`open=true` 给命中记忆挂 impact 复核票，缺省只看不挂；diff 正文只作输入绝不落库）
- `context_bundle` → GET /api/v2/context/bundle（身份作用域内：规则栈仅授权空间 space 层、简报预览按空间渲染，全局规则/洞察/待处理标记省略并标注）
- `fs_find` → GET /api/v2/fs
- `wiki_read` → POST /api/wiki_read（wiki 页无空间维度：身份作用域内 UNSUPPORTED 拒，root/直连可用）
- `wiki_gen` → POST /api/wiki_gen（生成实体 wiki 页，LLM 管线落主机磁盘；wiki 面无空间维度：身份作用域内 UNSUPPORTED 拒，root/直连可用；st-cli wiki gen 远端同款映射）
- `wiki_topics` → GET /api/v2/wiki/topics（主题投影清单，无参只读；身份作用域内 UNSUPPORTED 拒，root/直连可用）
- `wiki_list` → GET /api/wiki_list（跨空间全局层清单：身份作用域内 UNSUPPORTED 拒，root/直连可用）
- `topics_list` → GET /api/graph_insight_hist
- `entity_search` → GET /api/graph
- `kg_stats` → GET /api/stats（身份作用域内剥六项跨空间聚合计数，纯全局运维数字保留）
- `related_entities` → GET /api/graph_bridges（跨空间全局层：身份作用域内 UNSUPPORTED 拒，root/直连可用）
#### 记忆与治理
- `remember` → POST /api/remember（可选 `author` 作者归因覆盖（声明性，人工归因）；owner 落库=身份 key 写入身份名、root/本机=root、萃取转正/auto-accept=agent；author 覆盖优先，响应回显实际生效 owner；可选 `valid_until` 有效期至 YYYY-MM-DD，到期由夜间链挂 expired 复核票）
- `improve_memory` → POST /api/improve
- `forget_stale_memories` → POST /api/forget（身份作用域内候选集仅限授权空间，dry-run/execute 同口径）
- `list_pending_memories` → GET /api/pending
- `resolve_pending_memory` → POST /api/pending_resolve（身份作用域内行空间须 ∈ 授权空间；转正落行自身空间非 default）
- `list_flags` → GET /api/flags
- `adjudicate` → POST /api/adjudicate（身份作用域内两条记忆空间须 ∈ 授权空间）
- `adjudicate_plans` → GET /api/adjudicate_plans（身份作用域内仅返回 mem_a/mem_b 均在授权空间的计划）
- `adjudicate_apply` → POST /api/v2/review/act（两段式执行段：kind=flag + id/action/confirm_plan_id；身份作用域内目标 flag 关联记忆空间须 ∈ 授权空间）
- `memory_link` → POST /api/memory_link
- `memory_relation_suggest` → POST /api/v2/links/suggest
- `memories_recent` → GET /api/memories
- `recall_memory` → GET /api/memories
- `evolve_chain` → GET /api/memory_graph
- `follow_up` → GET /api/follow_ups
#### 知识库卷宗
- `add_document` → POST /api/add_document（新卷落注入授权空间、kb 覆写先例卷空间不在授权集则拒；跨空间写一律拒）
- `write_document` → POST /api/write_document
- `doc_link_supplement` → POST /api/doc_supplement
- `extract_memories` → POST /api/extract_memories（身份萃取落授权空间：pending 行与 auto 转正记忆均落注入空间，schema 已补 space；root/本机缺省 default）
#### 会话
- `upload_session` → POST /api/session_upload（身份作用域内会话块落授权空间，缺省首个授权空间；支持可选 `cwd` 在未指定 `space` 时按路由表选空间；viewer 可回流自有会话）
- `scan_sessions` → GET /api/session_scan（身份作用域内 file 脱敏只留文件名，不暴露宿主目录）
- `import_session` → POST /api/session_import（身份作用域内会话块落授权空间）
- `session_search` → GET /api/session_scan（scan_sessions 别名，身份作用域内同款脱敏）
- `search_sessions` → GET /api/v2/sessions/search（消息级 FTS5 + 中文分词全文检索，支持 `scope=all|conversation|user` / `since` / `sort` / `cursor` / `status=true`；身份作用域按授权空间严格隔离）
#### 队列与任务
- `queue_add` → POST /api/queue/add（全局队列运维：身份作用域内 UNSUPPORTED 拒，root/直连可用）
- `queue_status` → GET /api/queue_status（身份作用域内剥 recent 流水，四态计数/total 保留）
- `queue_jobs` → GET /api/queue（运维面无空间归属：身份作用域内 UNSUPPORTED 拒，root/直连可用）
#### 运维与洞察
- `get_briefing` → GET /api/briefing
- `list_crystals` → GET /api/crystals
- `skill_report` → GET /api/skill_list（工具名为历史遗留，实为技能清单；运维面无空间归属：身份作用域内 UNSUPPORTED 拒）
- `ontology_read` → GET /api/ontology（跨空间全局层本体词表：身份作用域内 UNSUPPORTED 拒，root/直连可用）
- `artifact_create` → POST /api/artifact_save（artifacts 无空间列：身份作用域内 UNSUPPORTED 拒，root/直连可用）
- `artifact_update` → POST /api/artifact_save（同 artifact_create：身份作用域内 UNSUPPORTED 拒，root/直连可用）
- `artifacts_list` → GET /api/artifacts（跨空间全局层清单：身份作用域内 UNSUPPORTED 拒，root/直连可用）
- `ingest_corpus` → POST /api/ingest（内核机路径摄取：身份作用域内 UNSUPPORTED 拒，root/直连可用）
#### 其他
- `resolve_flag` → POST /api/flag_resolve（身份作用域内 flag 关联记忆空间逐 id 校验 ∈ 授权空间）
- `fs_write` → POST /api/v2/fs

## 2. 六域命令总览（35 条）

单命令四段式详情（【用途】【参数】【语义定义】【注意】+ 示例）：`st-cli help <命令>`；六域全量：`st-cli help`。完整手册见仓库 `docs/CLI-GUIDE.md`。

### 记忆管理（8）

| 命令 | 一句话 | 常用示例 |
|---|---|---|
| remember | 存一条新记忆（七类类型/重要度） | `st-cli remember "结论" --type decision --title "标题"` |
| recall | 记忆混合检索，命中带证据块 | `st-cli recall "api-gateway 限流配置" -n 3` |
| improve | 对记忆打分与反馈（调重要度） | `st-cli improve --id mem_123 --rating 1` |
| forget | 遗忘清理：预览计划/执行/恢复归档 | `st-cli forget` → `st-cli forget --execute` |
| pending | 待确认记忆队列：查看/转正/拒绝 | `st-cli pending --accept p_1` |
| review | 衰减记忆两段式回顾（确认/归档） | `st-cli review` → `st-cli review --confirm r_9` |
| flags | 矛盾/过时标记的处理（解决/忽略） | `st-cli flags --resolve f_2` |
| evolve | 记忆演化链查询与冲突审裁 | `st-cli evolve chain mem_1` |

### 检索与知识（9）

| 命令 | 一句话 | 常用示例 |
|---|---|---|
| search | 混合检索语料与记忆（RRF 融合） | `st-cli search "api-gateway 限流 配置" -n 3` |
| graph | 图谱辅助检索（实体命中取语料） | `st-cli graph "api-gateway" -n 5` |
| kg | 知识图谱统计（kg stats） | `st-cli kg stats` |
| wiki | 实体 Wiki 页列表/读取/生成 | `st-cli wiki read api-gateway` |
| wiki-export | 导出全部 Wiki 页（obsidian/okf） | `st-cli wiki-export --format obsidian` |
| crystal | 知识结晶查看与结晶管线触发 | `st-cli crystal --run` |
| extract | 从文件/文本萃取候选记忆 | `st-cli extract ./docs/README.md` |
| audit | 审计日志查询（谁何时做了什么） | `st-cli audit --limit 50` |
| briefing | 每日简报（洞察/标记/语料动态） | `st-cli briefing --days 7` |

### 知识库卷宗（4）

| 命令 | 一句话 | 常用示例 |
|---|---|---|
| doc-new | 手写知识库新建/同名覆写（kb 模式） | `st-cli doc-new "评审规范" --file ./review-spec.md` |
| doc-write | 知识库卷宗全量覆写（仅 lib 卷） | `st-cli doc-write lib-team-rules.md --text "新正文"` |
| doc-link | 登记增补篇→母卷关系（附注） | `st-cli doc-link 增补篇.md 母卷.md --note "v1.1 补充"` |
| doc-unlink | 解除增补篇与母卷的关系 | `st-cli doc-unlink 增补篇.md` |

### 会话（2）

| 命令 | 一句话 | 常用示例 |
|---|---|---|
| sessions | 本机会话扫描与导入 | `st-cli sessions scan --tool zcode --limit 20` |
| hook | 宿主钩子内部入口（stdin JSON 进） | `st-cli hook --event Stop --tool zcode`（宿主自动调用） |

### 队列与任务（1）

| 命令 | 一句话 | 常用示例 |
|---|---|---|
| queue | 后台任务队列：查看/入队/取消/统计 | `st-cli queue add review_auto --backlog` |

### 接入与运维（11）

| 命令 | 一句话 | 常用示例 |
|---|---|---|
| setup | 宿主一键接线（MCP+钩子+指令） | `st-cli setup --tool zcode` |
| token | 内核访问令牌签发与列表（本机） | `st-cli token add alice --admin` |
| connect | 远程薄客户端接入（写 client.json） | `st-cli connect "https://host.example.com/?pair=example"` |
| doctor | 环境体检（本机/远程双形态） | `st-cli doctor` |
| verify | 主张核查（整段/句级管线，verdict 门） | `st-cli verify "结论文本"` |
| serve | 已退役占位：内核即全服务 | （恒报错：见退役提示） |
| skill | 技能列表/新增/删除/同步 AGENTS.md | `st-cli skill add 评审七步法 --file ./skill.md` |
| export | 记忆/语料/会话 JSONL 导出 | `st-cli export --out ./export-2026-10` |
| ingest | 摄取语料目录入库（缺省 inbox） | `st-cli ingest --dir ./corpus/inbox` |
| eval | 评测集跑分（longmemeval 别名） | `ST_EVAL_FILE=$HOME/evalset.jsonl st-cli eval --set 150` |
| entities | 实体详情/合并/删除（预演-执行两段式） | `st-cli entities api-gateway` |

---

## 3. 常见工作流

### 3.1 存记忆（写入 → 转正 → 反馈）

```bash
st-cli remember "增量同步通道保留：export+import 幂等可重跑" --type decision --title "增量同步"
st-cli extract ./docs/README.md          # 文档整篇萃取：高置信 auto 入库，低置信进待确认
st-cli pending                           # 查看待确认队列
st-cli pending --accept p_1              # 转正（经重复检测）
st-cli improve --id mem_123 --rating 1 --feedback "评审时帮上忙"
```

类型七选一：fact/decision/lesson/preference/plan/procedure/context（白名单外直接报错）。连续两次 -1 差评会出 outdated flag，用 `st-cli flags --resolve <id>` 处置。

### 3.2 检索（主力 → 多跳 → 记忆面 → 发前核查）

```bash
st-cli search "api-gateway 限流 配置" -n 3 --mode hybrid   # 主力：语料+记忆 RRF 融合
st-cli search "缓存失效 规则" --rerank --json --trim     # 深精排 + 原始 JSON + 瘦身（正文截 200 字初筛）
st-cli search "关键词" --trim                            # agent 初筛推荐 --trim：小响应快判相关性
st-cli graph "api-gateway" -n 5                                  # 多跳/关系类：实体命中取支撑语料
st-cli recall "并发锁 异常退避" -n 3                    # 记忆面：命中带证据块
st-cli verify "高并发写路径必须保留幂等键校验"    # 发前核查：verdict 门仅 pass 放行
```

支持工单号 / git SHA / 类名 / 业务域名 / 自然语言；返回带出处（文件名+日期+全文）。

### 3.3 知识库卷宗（doc-new → doc-link → doc-write 演进流）

```bash
st-cli doc-new "02-核心表结构" --file ./schema.md        # 建 lib 母卷（kb 模式，同名幂等覆写）
st-cli doc-new "核心数据模型增补" --file ./note.md       # 增补篇同样是 lib 卷
st-cli doc-link 增补篇.md 母卷.md --note "v1.1 补充"     # 登记增补篇→母卷关系
st-cli doc-write 母卷.md --file ./schema-v2.md           # 母卷全量演进（仅 lib 卷可改，非 lib 拒"会话语料不可改"）
st-cli doc-unlink 增补篇.md                              # 只解除关系，不删增补篇
```

### 3.4 队列任务（queue add 与参数白名单）

```bash
st-cli queue list                                       # 看板（⏳排队/▶️运行/✅完成/❌失败/🛑killed/🚫取消）
st-cli queue stats                                      # 队列统计
st-cli queue add review_auto --backlog                  # 唯一可带参数的 kind：--backlog 忽略宽限期清积压
st-cli queue add review_auto --dry-run                  # 只出预演清单零写入
st-cli queue cancel 12                                  # 取消任务（支持负数短参如 -1）
```

args 白名单：**仅 review_auto** 可加 `--backlog` 与 `--dry-run`，其余 kind 传 args 会被服务端拒绝。

---

## 4. 远程薄客户端须知

- **`/api/*` 仅本机内核形态可达**：远程身份 key 直打 `/api/*` 会被防旁路拦截——这不是故障，是安全边界。
- **远程写一律走 MCP 工具面 `/mcp`**：`doc-new` ↔ `add_document`、`remember` ↔ `remember`、`doc-write` ↔ `write_document`、`doc-link`/`doc-unlink` ↔ `doc_link_supplement`、`wiki gen` ↔ `wiki_gen`。`wiki-export`/`wiki batch`/`wiki topics`/`eval` 无远程工具面映射，远程形态预检拦截并提示原因。
- **三钩子经 `/mcp` 分流**：`SessionStart` → `context_bundle`（传入宿主 `cwd` 时自动按路由表附加「📋 项目规则」，预算由 `ST_HOOK_SPACE_RULES_BUDGET_CHARS` 控制，缺省 5000，`0`=不限）；`UserPromptSubmit` → `search_work_memory`（`kind=all`，触发词命中才调）；`Stop` → 本机解析会话 + `upload_session` 上传（传入 `cwd` 按路由表自动选空间）。
- **connect 之后全链路自动指向远端**：`st-cli connect` 兑换配对链接写 `~/.shutong/client.json`，此后 `st-cli`/`st-mcp`/`setup`/钩子的 base 解析链自动生效；若同服务端声明更高角色或扩张空间集，客户端默认拒绝以防权限漂移，显式传 `--repin` 才放行。
- **token 命令仅本机形态可用**：本机令牌对远端内核无效，签发须在主机执行（远程形态直接报错并提示）。

---

## 5. 排障

1. **第一步永远是 `st-cli doctor`**（不健康退出码 1）。本机查内核健康与锁；远程查可达/身份、`/mcp` tools/list、只读实调；反代 SSO 域名的身份探测会降级为提示（CLI 通道不依赖它）。
2. **401 / 鉴权失败**：最常见是令牌轮换后嵌入宿主配置的旧副本未刷新——重跑 `st-cli setup --tool <宿主>` 即可；本机回环下旧机器令牌有 7 天宽限窗口（须持曾真实密钥，仅回环+哈希比对），宽限期日志会提示尽快重跑 setup。
3. **指向不对（连错内核）**：base 解析链 `ST_CLI_BASE` > `ST_MCP_BASE` > `~/.shutong/client.json` > `http://127.0.0.1:8431`——显式 `export ST_CLI_BASE=<URL>` 覆盖；远程形态由 connect 写的 client.json 兜底。
4. **凭据不对**：token 解析链 `ST_SHUTONG_TOKEN` 环境变量 > `auth.json` 的 cli_token > `~/.shutong/cli_token` 镜像 > client.json 身份 key——钩子环境无 ST_HOME 时靠镜像与 client.json。
5. **钩子不触发**：先裸验 `st-cli hook --event SessionStart`（stdin 喂 `{}`）；远程排障可 `ST_HOOK_LOCAL=1` 强制走本机路径；钩子态任何失败静默退出 0（`ST_HOOK_SILENT` 总开关，记忆系统故障绝不阻塞编码）——所以"没反应"时看 doctor 而不是等报错。
6. **`st-cli serve` 已退役**：内核即全服务（App 启动即得 8431 端口；远程 MCP 走 `/mcp` 域名通道）——保留命令名只为给老脚本明确报错指引。
