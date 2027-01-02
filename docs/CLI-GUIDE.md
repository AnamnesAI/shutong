# 书童 st-cli 完整手册（CLI-GUIDE）

> **事实源**：本文命令清单与四段式详情（【用途】【参数】【语义定义】【注意】）整理自 `apps/cli/src/main.rs` 的 `COMMANDS` 注册表（35 条，六域分组），命令实时帮助以 `st-cli help <命令>` 输出为准。
> **线上版**：接入快速指南见内核 `/skill.md` 页（单页精简版）。

## 目录

- [快速接入（三步）](#快速接入三步)
- [环境变量与本地调试](#环境变量与本地调试)
- [一、记忆管理](#一记忆管理)（remember / recall / improve / forget / pending / review / flags / evolve）
- [二、检索与知识](#二检索与知识)（search / graph / kg / wiki / wiki-export / crystal / extract / audit / briefing）
- [三、知识库卷宗](#三知识库卷宗)（doc-new / doc-write / doc-link / doc-unlink）
- [四、会话](#四会话)（sessions / hook）
- [五、队列与任务](#五队列与任务)（queue）
- [六、接入与运维](#六接入与运维)（setup / token / connect / 身份 key 管理 / doctor / verify / serve / skill / export / ingest / eval / entities）
- [常见工作流](#常见工作流)
- [远程薄客户端须知](#远程薄客户端须知)
- [测试安全](#测试安全)
- [排障](#排障)
- [与 MCP 工具面的对应关系](#与-mcp-工具面的对应关系)

---

## 快速接入（三步）

**第 1 步：安装薄客户端**。远程形态（团队主机）：薄客户端包（`st-cli`/`st-mcp`/`setup.sh`）解压后 `bash setup.sh host.example.com`，按提示输入机器令牌。脚本把二进制装入 `~/.local/bin`、密钥落 `~/.shutong/cli_token`（0600）、并 `st-cli setup --tool none` 持久化 `~/.shutong/client.json`（此后裸钩子命令在宿主干净环境也能找对主机）。本机形态（App 跑在本机）：`st-cli` 已随 App 分发，凭据链自动发现，无需安装包。

**第 2 步：宿主接线**：`st-cli setup --tool zcode`（或 codex/claude_code/cursor/gemini_cli/openclaw/all）。幂等写 MCP（http 型 `/mcp`）+ 三钩子 + AGENTS.md 托管区块，写前备份 `.bak-shutong`；完成后宿主须重启；codex 首次须跑 `/hooks` 审核信任。

**第 3 步：验证**：`st-cli doctor`（不健康退出码 1）。宿主重启后新会话问「用书童搜一下最近的工作简报」即闭环。

## 环境变量与本地调试

- **`ST_CLI_BASE`**：覆盖 `st-cli` / `st-mcp` 的目标内核 URL（如测试实例 `http://127.0.0.1:8432`）。解析优先级为 `ST_CLI_BASE` > `ST_MCP_BASE` > `~/.shutong/client.json` > 默认 `http://127.0.0.1:8431`。未显式覆盖时默认连接本机正式内核。
- **`ST_KERNEL_PORT`**：仅控制内核进程自身的监听端口，**不进入** CLI 的目标地址解析链；切换测试目标须使用 `ST_CLI_BASE`。
- **`ST_HOME`**：内核数据根目录（默认 `~/.shutong`）；测试或隔离运行可指向临时目录，避免写入正式 `kernel.db`。
- **进程停止约定**：停止测试内核时请按 PID 精确停止（`kill <PID>` 或通过端口反查 `lsof -i :<端口>` 确认命令行后停止），避免 `pkill -f` 误停正常运行的内核实例。

---

## 一、记忆管理

本域命令：remember · recall · improve · forget · pending · review · flags · evolve

### remember —— 存一条新记忆（七类类型/重要度）

【用途】写入一条新记忆（工作记忆主通道）。
【参数】`<content>`（位置 0，必填）；`--title` 文本（默认空）；`--type fact|decision|lesson|preference|plan|procedure|context`（默认 fact，白名单外直接报错）；`--importance` 0~1 小数（默认 0.5）；`--event-date` YYYY-MM-DD（默认空，事件双时间轴的事件日）。
【语义定义】POST /api/remember；响应 ok:false 时退出码 2；labels/source-ref/on-dup 暂不支持——传了只告警忽略（复杂元数据写入请使用 MCP `remember` 工具）。owner 归因：owner 落库=身份 key 写入身份名、root/本机=root、萃取转正/auto-accept=agent；HTTP body 可选 `author` 字段作声明性归因覆盖（优先于通道身份，响应回显实际生效 owner）——CLI 无 `--author` 旗标，需归因覆盖时走 MCP `remember` 或直调 API。
【注意】远程薄客户端形态直连远端内核；七类类型口径见 setup 注入的 AGENTS.md 分类指南。

示例：

```bash
st-cli remember "增量同步通道保留：export+import 幂等可重跑" --type decision --title "增量同步"
st-cli remember "守卫须真实流量验证" --importance 0.8 --event-date 2026-10-20
```

### recall —— 记忆混合检索，命中带证据块

【用途】面向记忆面的混合检索，命中返回 id/标题/摘要与证据块数。
【参数】`<query>`（位置 0，必填）；`-n` 条数（默认 5）。
【语义定义】GET /api/recall_evidence；响应含 error 字段即报错退出；与 search 的区别在命中面（记忆 vs 语料块+记忆）。
【注意】无结果时输出「（无结果）」正常退出。

示例：

```bash
st-cli recall "api-gateway 限流配置" -n 3
```

### improve —— 对记忆打分与反馈（调重要度）

【用途】对单条记忆打分/写反馈。
【参数】`--id` 记忆id（必填）；`--rating 1|-1`（默认 0=仅记反馈）；`--feedback` 文本（默认空）。
【语义定义】POST /api/improve；内核语义：1=有益（importance+0.15）、-1=无用（-0.2，连续 2 次出 outdated flag）；ok:false 报错退出。
【注意】评级与反馈可独立使用。

示例：

```bash
st-cli improve --id mem_123 --rating 1 --feedback "评审时帮上忙"
```

### forget —— 遗忘清理：预览计划/执行/恢复归档

【用途】过期/低分记忆的清理与归档管理。
【参数】`--execute`（布尔，真删）；`--archived`（布尔，列归档清单）；`--restore <id>`（恢复一条归档）。
【语义定义】无参=干跑出清理计划（dry_run）并提示执行命令；--execute 才真删；决策/偏好/计划/流程/教训等保护类型不自动删（内核语义）；--restore 重嵌入保持可检索（POST /api/v2/memories/restore）；--archived 走 GET /api/v2/memories/archive。
【注意】执行前后都建议先干跑核对计划再 --execute。

示例：

```bash
st-cli forget
st-cli forget --execute
```

### pending —— 待确认记忆队列：查看/转正/拒绝

【用途】萃取候选中置信分流到待确认队列的记忆的处置入口。
【参数】`--accept <id>`（转正入库）；`--reject <id>`（拒绝）。
【语义定义】无参 GET /api/pending 列队（id/类型/标题）；处置走 POST /api/pending_resolve（accept true/false，经 remember_core 重复检测）；ok:false 报错退出。
【注意】队列为空输出「（队列为空）」正常退出。

示例：

```bash
st-cli pending --accept p_1
```

### review —— 衰减记忆两段式回顾（确认/归档）

【用途】衰减记忆回顾队列的两段式处置：先列队，再逐条确认保留或归档。
【参数】`--confirm <id>`（确认保留）；`--archive <id>`（归档）。
【语义定义】无参 GET /api/review_queue（id/衰减值/标题）；处置走 POST /api/review_confirm（keep true/false）；ok:false 报错退出。
【注意】列表尾部直接提示下一步命令。

示例：

```bash
st-cli review
st-cli review --confirm r_9
```

### flags —— 矛盾/过时标记的处理（解决/忽略）

【用途】矛盾/过时等标记（flag）队列的查看与处置。
【参数】`--resolve <id>`（置 resolved）；`--ignore <id>`（置 ignored）。
【语义定义】无参 GET /api/flags（id/类别/原因摘要）；处置走 POST /api/flag_resolve；ok:false 报错退出（对不存在 id 不得打印成功）。
【注意】flag 由 improve 连续差评/矛盾判定等内核链路产生。

示例：

```bash
st-cli flags --resolve f_2
```

### evolve —— 记忆演化链查询与冲突审裁

【用途】记忆演化链查询、新旧结论冲突审裁。
【参数】`chain <id>`；`adjudicate <a> <b> <action> [--keep id] [--note 说明]`；`apply <plan_id>`。
【语义定义】chain 从 memory_graph 的 evolves 边走连通分量（上限 50），已删成员打印「（已删除）」占位不断链；adjudicate 仅建审裁预演计划返回 plan_id（keep_memory/keep_both_linked/mark_unrelated 等 action）；apply 按 plan_id 执行——审裁两段式：先预演后确认。
【注意】内核无专用演化链端点，chain 为客户端连通分量推导。

示例：

```bash
st-cli evolve chain mem_1
st-cli evolve adjudicate mem_a mem_b keep_memory --keep mem_a --note "新结论取代旧版"
```

[↑ 返回目录](#目录)

---

## 二、检索与知识

本域命令：search · graph · kg · wiki · wiki-export · crystal · extract · audit · briefing

### search —— 混合检索语料与记忆（RRF 融合）

【用途】主力检索：混合召回语料块与记忆，RRF 融合排序。
【参数】`<query>`（位置 0，必填）；`-n` 条数（默认 5）；`--mode hybrid|vector|bm25`（默认 hybrid）；`--json`（原始 JSON 输出）；`--rerank`（深精排）；`--timing`（五段耗时）；`--trim`（瘦身模式：正文截 200 字+剥联想字段，超长条带 text_truncated:true）。
【语义定义】POST /api/search；mode 定义：hybrid=向量+关键词融合、vector=纯向量、bm25=纯关键词；--rerank 发 deep_rerank（内核参数真名，记忆管道深重排）；--timing 输出嵌入/载入/扫描/重排/融合五段耗时；--trim 同名透传内核 trim 参数（agent 初筛推荐）；kind（chunk/memory/all）是同端点 MCP 工具面的参数，CLI 旗标面未暴露；query 空串/纯空白内核 400。
【注意】检索指南见 AGENTS.md 注入区块（支持工单号/SHA/类名/自然语言）。

示例：

```bash
st-cli search "api-gateway 限流 配置" -n 3 --mode hybrid
st-cli search "缓存失效 规则" --rerank --json --trim
```

### graph —— 图谱辅助检索（实体命中取语料）

【用途】图谱辅助检索：实体语义命中后取支撑语料块。
【参数】`<query>`（位置 0，必填）；`-n` 条数（默认 3）。
【语义定义】POST /api/graph_search；适合多跳/关系类问题（先实体后语料两段式）。
【注意】无结果输出「（无结果）」正常退出；语料支撑自 kernel.db chunks 活表实时检索，与 search 同语料源。

示例：

```bash
st-cli graph "api-gateway" -n 5
```

### kg —— 知识图谱统计与去重瘦身（kg stats|slim）

【用途】知识图谱规模统计与同空间实体去重瘦身。
【参数】`stats`（无额外参数）；`slim [--space <id>] [--limit <N>] [--apply] [--json]`（`limit` 范围 `1..=200`）。
【语义定义】`stats` 走 GET /api/stats，输出图谱计数 JSON；`slim` 走 POST /api/v2/kg/slim（仅限 owner/root 本机形态，无 MCP 工具面）：默认 dry-run 预览同空间重复实体合并候选（`from -> to`），传入 `--apply` 才执行两段式事务合并（归档源实体并保留历史边，不物理删除）。其余图谱浏览与合并/删除治理请使用 `entities` 命令或 Web UI 图谱视图。
【注意】执行 `--apply` 前建议先备份并先 dry-run 核对候选清单；图谱全景实体/边明细走 entities 或 MCP 实体工具。

示例：

```bash
st-cli kg stats
st-cli kg slim --limit 50
st-cli kg slim --space default --apply
```

### wiki —— 实体 Wiki 页列表/读取/生成

【用途】实体知识页（wiki）的列表、读取与生成。
【参数】`list`；`read <实体>`；`gen <实体> [--force]`；`batch [n] [--force]`（n 默认 15）；`topics [--rebuild]`。
【语义定义】list 走 GET /api/wiki_list（实体名+大小）；read 走 POST /api/wiki_read（未命中 found:false 打提示并指路 wiki list）；gen 走 POST /api/wiki_gen（已存在页须 --force 才重生）；batch 取 top 实体逐个生成（失败跳过并计数）；topics 输出主题投影（GET /api/v2/wiki/topics，--rebuild 触发重建）。
【注意】未知子命令直接报错退出。

示例：

```bash
st-cli wiki read api-gateway
st-cli wiki gen api-gateway --force
```

### wiki-export —— 导出全部 Wiki 页（obsidian/okf）

【用途】全部实体 Wiki 页批量导出。
【参数】`--format obsidian|okf`（默认 obsidian，白名单外报错）。
【语义定义】POST /api/v2/export/wiki；响应 ok:false 退出码 2。
【注意】与 export（记忆/语料/会话 JSONL）是两个命令。

示例：

```bash
st-cli wiki-export --format obsidian
```

### crystal —— 知识结晶查看与结晶管线触发

【用途】知识结晶（洞察沉淀）的查看与生成。
【参数】`--run`（布尔，触发结晶管线）。
【语义定义】无参 GET /api/crystals 列前 5 条（id+内容摘要）；--run 入队内核原生结晶管线（POST /api/v2/crystals/run），异步执行，进度看 queue list 或 App 队列页。
【注意】--run 是入队不是同步执行。

示例：

```bash
st-cli crystal --run
```

### extract —— 从文件/文本萃取候选记忆

【用途】把一篇文档/一段文本走记忆萃取（LLM 候选→噪声过滤→置信分流）。
【参数】`<文件路径或文本>`（位置 0，必填）。
【语义定义】参数按文件路径可读则读全文，否则按字面文本处理；POST /api/extract_memories（doc_type 固定 design）；候选按置信分流 auto 入库 / pending 待确认。
【注意】萃取结果去 pending 队列处置。

示例：

```bash
st-cli extract ./docs/README.md
```

### audit —— 审计日志查询（谁何时做了什么）

【用途】内核审计日志查询。
【参数】`--limit` 条数（默认 30）。
【语义定义】GET /api/audit_log；每行输出 时间/用户/动作/目标id。
【注意】只读命令，无写操作。

示例：

```bash
st-cli audit --limit 50
```

### briefing —— 每日简报（洞察/标记/语料动态）

【用途】每日工作简报。
【参数】`--days` 天数（默认 7）。
【语义定义】GET /api/briefing；当前返回缓存简报，days 暂未生效。
【注意】每日工作开始时先看简报是团队约定用法。

示例：

```bash
st-cli briefing --days 7
```

[↑ 返回目录](#目录)

---

## 三、知识库卷宗

本域命令：doc-new · doc-write · doc-link · doc-unlink

### doc-new —— 手写知识库新建/同名覆写（kb 模式）

【用途】手写知识库文档新建入口（kb 模式：type=lib、稳定文件名、标题进 slug）。
【参数】`<标题>`（位置 0，必填）；`--file` 路径（读文件全文为 content）与 `--text` 内容（字面正文）二选一——同给报错、都缺报错。
【语义定义】POST /api/add_document（title+content+type=note+kb=true）；同名幂等覆写更新（响应 mode: created/updated）；lib/重名判定在内核端点，CLI 不重复判型。
【注意】走内核 /api/* 面，仅本机内核形态可达；远程薄客户端的远程写走 MCP add_document 工具。

示例：

```bash
st-cli doc-new <标题> (--file 路径|--text 内容)
st-cli doc-new "评审规范" --file ./review-spec.md
```

### doc-write —— 知识库卷宗全量覆写（仅 lib 卷）

【用途】知识库卷宗（chunks.type=lib 的手写成品）全量覆写更新。
【参数】`<知识库文档>`（位置 0，必填）；`--file` 路径 与 `--text` 内容 二选一——同给报错、都缺报错。
【语义定义】POST /api/write_document（file+content）；仅 type=lib 知识库卷可覆写，非 lib 内核拒「会话语料不可改」；覆写是全量替换非增量追加；CLI 不判型（判定在内核端点）。
【注意】走内核 /api/* 面，仅本机内核形态可达；远程写走 MCP；新卷用 doc-new，旧卷改内容用本命令。

示例：

```bash
st-cli doc-write <知识库文档> (--file 路径|--text 内容)
st-cli doc-write lib-team-rules.md --text "新正文"
```

### doc-link —— 登记增补篇→母卷关系（附注）

【用途】登记知识库增补关系：增补篇指向母卷。
【参数】`<增补篇>`（位置 0，必填）；`<母卷>`（位置 1，必填）；`--note` 说明（默认空，值参）。
【语义定义】POST /api/doc_supplement（action=register，child+parent+note）；ok:false 报错退出。
【注意】文件名是稳定 slug 名，同 doc-new 产出的卷名。

示例：

```bash
st-cli doc-link 增补篇.md 母卷.md --note "v1.1 补充"
```

### doc-unlink —— 解除增补篇与母卷的关系

【用途】解除知识库增补关系。
【参数】`<增补篇>`（位置 0，必填）。
【语义定义】POST /api/doc_supplement（action=unregister，child）；ok:false 报错退出。
【注意】只解除关系，不删除增补篇本身。

示例：

```bash
st-cli doc-unlink 增补篇.md
```

[↑ 返回目录](#目录)

---

## 四、会话

本域命令：sessions · hook

### sessions —— 本机会话扫描、导入与增量同步

【用途】多宿主（ZCode / OpenCode / Antigravity / Gemini CLI / Codex / Cursor / Cindy / Claude Code / OpenClaw）会话文件的发现、手动导入、批量推送及后台增量监听同步。
【参数】
- `scan [--tool all|zcode|opencode|antigravity|gemini_cli|codex|cursor|cindy|claude_code|openclaw]`（默认 all）`[--limit N]`（默认 10）`[--local]`（直接扫描本机 `~/.zcode/cli/db/db.sqlite`、`~/.local/share/opencode/opencode.db`、`~/.codex`、`~/.gemini/antigravity/brain`、`~/.gemini/tmp`、`~/.cursor/projects`、`~/.claude`、Cindy `cindy-*.db` + 遗留目录等，无需经内核；ZCode/OpenCode/Cindy 只读直读 SQLite 库并返回 `sqlite://` URI）；
- `import --file <路径>`（必填）`[--tool zcode|antigravity|gemini_cli|codex|cursor|cindy|claude_code|openclaw|custom]`（默认 zcode；仅限落盘文本文件，`sqlite://` 须走 `push` / `watch`）；
- `push [--tool all|...]`、`[--file <路径或 sqlite://>]`、`[--limit N]`、`[--space <空间>]`、`[--full 全量分片]`（本地解析并按 50 条消息分片经 `upload_session` / `POST /api/session_upload` 推送）；
- `search <关键词> [--tool ...] [--space ...] [--scope all|conversation|user] [--since 7d|YYYY-MM-DD] [--sort relevance|newest] [--limit N] [--cursor C] [--fresh] [--json]`（会话消息级 FTS5 全文检索；本机走 `GET /api/v2/sessions/search`，远程走 MCP `search_sessions`）；
- `status [--space ...] [--json]`（查询会话全文索引覆盖率与后台回填进度；本机走 `GET /api/v2/sessions/status`，远程走 `search_sessions(status=true)`）；
- `export <session_key> [--format handoff|md|json] [--redact] [--recent N] [--out <路径>] [--json]`（导出结构化 `md`/`json` 或轻量跨端交接包 `handoff`，含 AI 摘要 + 已提炼记忆 + 涉及文件 + 初始诉求 + 最近 N 轮；`--redact` 自动遮蔽密钥/家目录/内网 IP；支持本机与远程薄客户端）；
- `rename <session_key> --title <新标题>`（持久化自定义会话标题，增量同步不覆盖；传空串恢复自动标题）；
- `delete <session_key> [--execute]`（清理 `inbox/*.md`、`chunks`、`session_index*`、`session_messages_fts` 与导入账本，保留已提炼 L1 记忆；缺省只预览，传 `--execute` 真删）；
- `watch [--once]`、`[--dry-run]`、`[--force]`（绕过连续 3 次失败的 `failed_mtime` 冷却重试）、`[--interval <秒>]`（默认 60）、`[--quiet <秒>]`（默认 120）、`[--max-age-days N]`、`[--tool all|...]`、`[--limit N]`、`[--space <空间>]`、`[install|uninstall|status [--json]]`（macOS LaunchAgent 常驻/卸载/状态查询，v2 状态账本 `~/.shutong/session_watch_state.json` 0600 权限，支持字节偏移增量 tailing 与 `48+3` 尾窗状态机）。
【语义定义】scan（不带 `--local`）走 GET /api/session_scan；import 走 POST /api/session_import；push / watch 走 `upload_session` / `POST /api/session_upload`（分片统一命名：首片 `<sid>`、续片 `<sid>-p2`…，按 `cwd` 自动路由空间，服务端按 `(tool, base_sid, part_num, space)` 跨天原地锚定覆盖，不生成重复日期副本）。
【注意】不带 `--local` 的 `scan` 扫描的是内核所在主机的会话目录；远程薄客户端采集本机多宿主会话请使用 `sessions scan --local`、`sessions push` 或 `sessions watch install`。

示例：

```bash
st-cli sessions scan --local --tool all --limit 20
st-cli sessions search "ERR_CONNECTION_RESET" --scope conversation --limit 10
st-cli sessions export codex:abc123 --format handoff --redact
st-cli sessions rename codex:abc123 --title "会话治理迭代"
st-cli sessions delete codex:abc123 --execute
st-cli sessions status --json
st-cli sessions import --file ./s.jsonl --tool zcode
st-cli sessions push --tool codex --limit 10 --full
st-cli sessions watch --once --force
st-cli sessions watch install
st-cli sessions watch status --json
```

### hook —— 宿主钩子内部入口（stdin JSON 进）

【用途】宿主（zcode/codex 等）钩子事件的处理入口，由 setup 接线后自动调用。
【参数】`--event SessionStart|UserPromptSubmit|Stop`（必填，缺省直接报用法）；`--tool` 宿主名（Stop 归档用，默认 zcode）。
【语义定义】stdin 收宿主 JSON（上限 1MB）；钩子态总开关 ST_HOOK_SILENT——本进程任何失败静默退出 0（记忆系统故障绝不阻塞编码）；SessionStart 注入简报+规则栈、UserPromptSubmit 按中英触发词召回（kind=all）、Stop 归档会话；远端形态经 /mcp 工具面（本机扫描+上传）；stdout 恒干净，非空才输出 additionalContext JSON（上限 6000 字）。
【注意】一般不手动调用；若本机已安装或常驻运行覆盖同 tool 的 `sessions watch`，Stop 会自动避让跳过上传（由 watch 统一做全量增量切片），设 `ST_HOOK_STOP_FORCE=1` 可强制上传；排障可配 `ST_HOOK_LOCAL=1` 强制走本机路径。

示例：

```bash
st-cli hook --event Stop --tool zcode（宿主自动调用形态）
```

[↑ 返回目录](#目录)

---

## 五、队列与任务

本域命令：queue

### queue —— 后台任务队列：查看/入队/取消/统计

【用途】内核后台任务队列的操作面。
【参数】`list`；`add <kind>`（可带旗标参数）；`cancel <任务id>`（数字）；`stats`。
【语义定义】add 的 args 白名单：仅 review_auto 可加 --backlog（忽略宽限期清积压）与 --dry-run（只出预演清单零写入），其余 kind 服务端拒绝 args；cancel 支持 -1 这类负数短参；手动调度触发可通过 Web UI 或内核 `/api/queue/add` 执行；写子命令 ok:false 报错退出。
【注意】任务状态图符：⏳排队/▶️运行/✅完成/❌失败/🛑killed/🚫取消。

示例：

```bash
st-cli queue list
st-cli queue add review_auto --backlog
st-cli queue cancel 12
```

[↑ 返回目录](#目录)

---

## 六、接入与运维

本域命令：setup · token · connect · doctor · verify · serve · skill · export · ingest · eval · entities

### setup —— 宿主一键接线（MCP+钩子+指令）

【用途】AI 宿主一键接线：MCP 工具 + 三事件钩子 + AGENTS.md 指令注入三件套。
【参数】`--tool zcode|codex|claude_code|cursor|gemini_cli|openclaw|all|none`（默认 all）；`--profile core|full`（默认 full，控制 MCP 工具档位）；`--server` URL（默认当前 base 解析链，远程客户端形态自动指向远端）；`--token` T（默认凭据链：--token > env/auth.json/镜像/client.json > tokens.json 兜底）；`--agents` PATH（覆盖 zcode 的 AGENTS.md 位置）。
【语义定义】幂等注入与迁移：托管区块/钩子组重复执行不叠加、旧形态自动迁移；只动 shutong 自己的条目，写前备份 .bak-shutong；远程形态持久化 client.json（裸钩子命令干净环境可解析）；--tool none 仅持久化不接线；完成后宿主须重启加载 MCP 与钩子。
【档位】`--profile core`：`tools/list` 只暴露 8 个高频工具（search_work_memory/remember/graph_search/upload_session/wiki_read/recall_with_evidence/fs_find/context_pack），档外工具报「该工具不在 core 档，需 full 档」。stdio 宿主（codex/claude_code/cursor/gemini_cli）env 表写 `ST_MCP_PROFILE=core`，zcode（http 直连）headers 写 `x-st-mcp-profile: core`；kernel `/mcp` 直连方也可随请求带 `x-st-mcp-profile` 头（缺失/非法值一律 full）。`--profile full` 或缺省：不写档位配置并清除上次写入的残留项——重跑不带 `--profile` 即回 full（全表 53 工具）。
【注意】codex 首次接线须在 Codex 内跑一次 /hooks 审核信任新钩子。
【规则区块同步（内核 CLI）】AGENTS.md 的 `SHUTONG:RULES` 托管区块按预算渲染（内核侧 `ST_RULES_BUDGET_CHARS`，缺省 6000 字符，`0`=不限；钩子规则段 `ST_HOOK_RULES_BUDGET_CHARS`，缺省 2000；钩子项目规则段 `ST_HOOK_SPACE_RULES_BUDGET_CHARS`、文件区块空间子块 `ST_RULES_SPACE_BUDGET_CHARS`，均缺省 5000/3000、`0`=不限）。同步只由「新建/激活规则」与每日老化任务触发，**内核启动不同步**——调整预算后要让新预算落到宿主文件，须显式执行 `st-kernel rules-sync`（逐行打印：宿主路径 / 是否写入 / 改前改后字符数 / 未注入条数与规则 id）。查看当前取舍用 `st-kernel rules-list [space]`（JSON 的 `budget` 键含 `limit` / `kept_chars` / `dropped_ids`）；`st-kernel rules-render [space]` 的 stdout 仍是全栈 markdown，预算信息走 stderr。取舍顺序：同层内人工规则先于 learned；nmem 批量导入的规则排在其它人工规则之后；再按 `updated_at` 降序、同刻按 id 升序——想让某条规则优先保留，重新保存一次（触新 `updated_at`）即可。**落点扩展**：内置两处（`{repo_root}/../AGENTS.md` 与 `$HOME/.openclaw/workspace/AGENTS.md`）之外，可用环境变量 `ST_RULES_HOSTS`（逗号分隔的绝对路径）追加落点，排在内置之后；不设则与默认行为一致。当 `ST_HOME=~/.shutong` 时内置第一处若不存在会被跳过，如需同步项目目录的 `AGENTS.md`，请在服务进程环境中配置 `ST_RULES_HOSTS`。`st-kernel rules-sync <路径>…` 点名落点时只同步点名的文件、不碰其余落点；不点名 = 全部配置落点。**落点绑空间**：`ST_RULES_HOSTS` 各段与 `st-kernel rules-sync` 各参数均支持 `<路径>=<空间id>` 绑定语法（按最后一个 `=` 切分；路径本身含 `=` 的落点不适用）——绑定落点在托管区块 END 标记前插入「### 项目规则（空间：`<名>`）」子块（该空间 active 规则按保真序取舍，预算 `ST_RULES_SPACE_BUDGET_CHARS` 缺省 3000、`0`=不限）；绑定空间不存在则该落点跳过不写并在报告/日志报错。同一路径既有内置条目又有 `ST_RULES_HOSTS` 条目时，`ST_RULES_HOSTS` 条目优先生效。**规则按项目路由**：`st-kernel rules-route list | add <工作目录前缀> <空间id> | rm <工作目录前缀>` 管理路由表（前缀须绝对路径、去尾斜杠、同前缀覆盖、空间必须存在；写审计 `rules_route.add/rm`）；钩子 SessionStart 与 `context_bundle` 带 `cwd` 参数时命中路由表即把该空间的 space 层规则追加进上下文包（身份作用域只追加授权集内的空间，无权命中静默忽略；`cwd` 只作匹配输入，不落库不写日志）。

示例：

```bash
st-cli setup --tool zcode
st-cli setup --tool zcode --profile core
st-cli setup --tool all --server https://host.example.com:8431
```

### token —— 内核访问令牌签发与列表 + 钥匙串诊断（本机）

【用途】内核访问令牌（st_ 前缀）的签发与查看；doctor-keychain 只读诊断钥匙串污染。
【参数】`add <用户名> [--admin|--viewer] [--spaces sp_a,default]`；`list`；`doctor-keychain`。
【语义定义】直读写本机 tokens.json（flock 互斥+原子替换+0600，v2 信封/平铺双形态兼容）；角色缺省 member；--spaces 逗号分隔空间列表，未声明时 admin=全空间、其余角色仅 default；远程薄客户端形态直接报错（本机令牌对远端内核无效，须在主机执行）；doctor-keychain 只读列出钥匙串 shutong.* 条目并标记疑似测试假值（k_/FAKE 前缀或长度<30），不写不删——清理须 owner 逐条人工确认。
【注意】令牌真值能进钥匙串则文件只留 kc: 引用；签发后令牌只显示一次；隔离环境验证请先 source scripts/blackbox_env.sh 隔离环境。

示例：

```bash
st-cli token add alice --admin
st-cli token list
st-cli token doctor-keychain
```

### connect —— 远程薄客户端接入（写 client.json）

【用途】把本机接入远程书童主机：兑换/验证身份后写 ~/.shutong/client.json（0600），之后 st-cli/st-mcp/setup 全链路自动指向远端。
【参数】`<配对链接|服务器URL>`（位置 0，必填）；`--key` 身份key（直连 URL 必给，配对链接免）；`--space` 空间（默认取 whoami 首空间）；`--repin`（显式重钉角色）。
【语义定义】配对链接（?pair= 或 /api/v2/remote_pair/redeem?token= 形态）一次性兑换；whoami 验证身份（user/role/spaces）；角色钉住纵深防御：同 base 的服务端声明抬升（角色升高或空间集扩张）拒绝更新，--repin 才放行。
【注意】双凭据池：机器 cli_token 走 /mcp 通道（setup 接线/doctor 体检），tokens.json 身份 key 走 /remote-api 面（本命令 --key）——不可互替；反代 SSO 域名 /remote-api 会被 302 登录页拦截（connect 会明确提示），CLI 接入改用 `setup.sh`（`bash setup.sh host.example.com`）。记忆只记录在主机端，本机模型自带；接好后跑 setup 写宿主 MCP 配置。

示例：

```bash
st-cli connect "https://host.example.com/?pair=example"
```

### 身份 key 管理 —— 停用即断连，恢复需重启会话

【语义定义】主机侧停用（或删除）某身份 key 后，该 key 已建立的 MCP 连接**立即断连**（客户端侧表现为 `no_credentials` / `not connected`；本地 token 文件仍在，属服务侧吊销）——停用期间该身份无法访问任何数据。重新启用 key 后连接**不会自动重建**：已断开的 MCP 会话须**重启会话**（重开客户端/重跑 setup 后新会话）才恢复连接。此为预期安全边界行为而非故障。

【注意】`no_credentials` / `not connected` 报错与 401 令牌轮换（见「排障」2）不同：前者是身份 key 被服务侧停用，重启会话前一切重试均无效；确认 key 状态请让主机侧查 remote_access.json 的 enabled 位。排查链路健康仍先用 `st-cli doctor`。

### doctor —— 环境体检（本机/远程双形态）

【用途】链路健康体检。
【参数】无参数。
【语义定义】本机形态：GET /api/doctor 检查项 + 关键锁持有者探测（端点缺失软跳过）；远程薄客户端形态：远端可达/身份、MCP 工具面 /mcp（tools/list）、只读工具实调 kg_stats；反代 SSO 域名形态的身份探测降级为提示（CLI 通道不依赖它）；不健康退出码 1。
【注意】远程体检不依赖 /remote-api 网页登录态。

示例：

```bash
st-cli doctor
```

### verify —— 主张核查（整段/句级管线，verdict 门）

【用途】发前核查：把结论文本对照记忆库核查是否被支撑。
【参数】`<结论文本>`（位置 0，无 --file 时的整段核查）；`--file <报告路径>`（整篇报告句级核查）；`--llm`（句级 LLM 判定）；`--json`（原始 JSON 输出）。
【语义定义】无 --file 走 POST /api/claims_check（整段）；--file 读全文后 sentences=true 句级管线（拆句→混合召回→裁定），汇总 OK/SUPERSEDED/CONTESTED/UNSUPPORTED；verdict 门：仅 pass 放行，block/缺 verdict（错误形态或旧内核）一律退出码 2，可被编排方捕获。
【注意】文件为空直接报错；--file 与位置参数二选一，给 --file 优先。

示例：

```bash
st-cli verify "api-gateway 限流阈值不可低于上游连接池上限"
st-cli verify --file report.md --llm
```

### serve —— 已退役占位：内核即全服务

【用途】历史命令占位，已退役。
【参数】无参数，执行即报错退出。
【语义定义】内核即全服务：App 启动即得 8431 端口；远程 MCP 走 /mcp 域名通道，无需独立 serve。
【注意】保留命令名只为给老脚本明确报错指引。

示例：

```bash
st-cli serve（恒报错：见退役提示）
```

### skill —— 技能列表/新增/删除/同步 AGENTS.md

【用途】团队技能的增删查与同步到宿主指令文件。
【参数】`list`；`add <技能名> --file <正文文件>`（正文非空校验）；`drop <名|id>`（按名自动解析 id）；`sync [--agents PATH]`。
【语义定义】list 走 GET /api/skill_list（含启用态图符）；add/drop 写命令 ok:false 报错退出；sync 把启用技能写成 AGENTS.md 托管区块（SHUTONG:SKILLS 标记幂等替换），缺省宿主按 ST_HOME/cwd 推导 + openclaw 约定路径，--agents 显式指定。
【注意】sync 单宿主写失败会逐条列出原因。

示例：

```bash
st-cli skill list
st-cli skill add 评审七步法 --file ./skill.md
```

### export —— 记忆/语料/会话 JSONL 导出

【用途】把库内数据导出为 JSONL 归档。
【参数】`--out` 目录（默认 ./shutong-export）；`--type` 类型（默认 all）；`--zip`（布尔，未生效仅告警）。
【语义定义】POST /api/export（out+types）；当前仅输出 JSONL，`--zip` 参数保留兼容占位，如要压缩归档请自行打包输出目录。
【注意】与 wiki-export（Wiki 页导出）是两个命令。

示例：

```bash
st-cli export --out ./export-2026-10
```

### ingest —— 摄取语料目录入库（缺省 inbox）

【用途】把语料目录整批摄取入库（分块+嵌入）。
【参数】`--dir` 路径（不传则由内核用缺省 inbox 目录，收口到数据根兄弟 corpus/inbox）。
【语义定义】POST /api/ingest；返回 files/chunks/failed 真实统计；目录不存在等错误 ok:false 报错退出。
【注意】摄取后语料进检索面（chunks），与记忆（remember）是两条通道。

示例：

```bash
st-cli ingest --dir ./corpus/inbox
```

### eval —— 评测集跑分（longmemeval 别名）

【用途】对冻结评测题集跑检索回归（eval 引擎）。
【参数】`--set 50` 使用内嵌题集（默认），`--set 150` 使用 `ST_EVAL_FILE` 指定的 JSONL 或通用示例；`--search-kind <chunk|memory|all>` 覆盖检索车道（也可在题集 JSONL 每行写 `search_kind`）。`--file` 用于 `--trend` 的趋势文件。
【语义定义】本地评测执行器，产趋势 jsonl；别名 longmemeval 等价。
【注意】开发回归用，接入方日常用不到。

示例：

```bash
ST_EVAL_FILE=$HOME/evalset.jsonl st-cli eval --set 150
```

### entities —— 实体详情/合并/删除（预演-执行两段式）

【用途】知识图谱实体的详情查看与治理（合并/删除）。
【参数】`<name>`（位置 0，必填）；`--merge T`（合并到目标实体，预演）；`--merge T --execute`（执行合并）；`--delete`（删除预览牵连）；`--delete --apply`（真删）。
【语义定义】无旗标 GET /api/entity_detail（名称/关联数/关联 top 20）；--merge 预演走 /api/entity_merge_preview、--execute 走 /api/entity_merge_apply；--delete 走 /api/v2/entities/delete（apply 缺省 false 只预览）；预演后输出确认执行命令。
【注意】合并/删除都是先预演后执行，防误操作。

示例：

```bash
st-cli entities api-gateway
st-cli entities 旧实体名 --merge 新实体名 --execute
```

[↑ 返回目录](#目录)

---

## 常见工作流

### 1. 存记忆（写入 → 转正 → 反馈）

```bash
st-cli remember "增量同步通道保留：export+import 幂等可重跑" --type decision --title "增量同步"
st-cli extract ./docs/README.md          # 文档整篇萃取：高置信 auto 入库，低置信进待确认
st-cli pending                           # 查看待确认队列
st-cli pending --accept p_1              # 转正（经重复检测）
st-cli improve --id mem_123 --rating 1 --feedback "评审时帮上忙"
```

类型七选一：fact/decision/lesson/preference/plan/procedure/context（白名单外直接报错）。连续两次 -1 差评会出 outdated flag，用 `st-cli flags --resolve <id>` 处置。

### 2. 检索（主力 → 多跳 → 记忆面 → 发前核查）

```bash
st-cli search "api-gateway 限流 配置" -n 3 --mode hybrid   # 主力：语料+记忆 RRF 融合
st-cli search "缓存失效 规则" --rerank --json                  # 深精排 + 原始 JSON
st-cli graph "api-gateway" -n 5                                  # 多跳/关系类：实体命中取支撑语料
st-cli recall "并发锁 异常退避" -n 3                            # 记忆面：命中带证据块
st-cli verify "高并发写路径必须保留幂等键校验"                  # 发前核查：verdict 门仅 pass 放行
```

支持工单号 / git SHA / 类名 / 业务域名 / 自然语言；返回带出处（文件名+日期+全文）。

### 3. 知识库卷宗（doc-new → doc-link → doc-write 演进流）

```bash
st-cli doc-new "02-核心表结构" --file ./schema.md        # 建 lib 母卷（kb 模式，同名幂等覆写）
st-cli doc-new "核心数据模型增补" --file ./note.md       # 增补篇同样是 lib 卷
st-cli doc-link 增补篇.md 母卷.md --note "v1.1 补充"     # 登记增补篇→母卷关系
st-cli doc-write 母卷.md --file ./schema-v2.md           # 母卷全量演进（仅 lib 卷可改）
st-cli doc-unlink 增补篇.md                              # 只解除关系，不删增补篇
```

### 4. 队列任务（queue add 与参数白名单）

```bash
st-cli queue list                                       # 看板（⏳排队/▶️运行/✅完成/❌失败/🛑killed/🚫取消）
st-cli queue stats                                      # 队列统计
st-cli queue add review_auto --backlog                  # 唯一可带参数的 kind：--backlog 忽略宽限期清积压
st-cli queue add review_auto --dry-run                  # 只出预演清单零写入
st-cli queue cancel 12                                  # 取消任务（支持负数短参如 -1）
```

args 白名单：**仅 review_auto** 可加 `--backlog` 与 `--dry-run`，其余 kind 传 args 会被服务端拒绝。

## 远程薄客户端须知

- **`/api/*` 仅本机内核形态可达**：远程身份 key 直打 `/api/*` 会被防旁路拦截——这是预期安全边界。
- **远程写一律走 MCP 工具面 `/mcp`**：`doc-new` ↔ `add_document`、`remember` ↔ `remember`、`doc-write` ↔ `write_document`、`doc-link`/`doc-unlink` ↔ `doc_link_supplement`。身份作用域内五写工具（`add_document`/`write_document`/`doc_link_supplement`/`memory_link`/`improve_memory`）按授权空间校验——跨空间写一律拒，`add_document` 新卷落注入授权空间而非硬编码 default；治理面与萃取/会话工具同为 `SCOPED`（详见下节）；`wiki_read` 无空间维度（跨空间全局层），身份作用域内不可用（root/本机直连不受影响）。
- **三钩子经 `/mcp` 分流**：SessionStart → `context_bundle`（stdin JSON 带 `cwd` 即透传——命中路由表时钩子输出追加「📋 项目规则（空间：`<名>`）」段，预算 `ST_HOOK_SPACE_RULES_BUDGET_CHARS` 缺省 5000、`0`=不限）；UserPromptSubmit → `search_work_memory`（kind=all，触发词命中才调）；Stop → 本机解析会话 + `upload_session` 上传（stdin 带 `cwd` 即透传按路由表自动选空间，远端会话文件不在主机上，由客户端直接解析上传）。
- **connect 之后全链路自动指向远端**：`st-cli connect` 兑换配对链接写 `~/.shutong/client.json`，此后 st-cli/st-mcp/setup/钩子的 base 解析链自动生效；角色钉住是纵深防御——同 base 的服务端角色抬升（角色升高或空间集扩张）默认拒绝，`--repin` 才放行。
- **token 命令仅本机形态可用**：本机令牌对远端内核无效，签发须在主机执行（远程形态直接报错并提示）。

## 身份 key 权限与工具面隔离

> 非 root/本机直连的身份 key（viewer/editor 等）在 MCP 工具面上受授权空间严格隔离；root 与本机直连行为不受限制。

- **空间分级（共 53 工具，与 `mcp_tools.rs` 一致）**：`SCOPED`（按授权空间隔离）**27 个**、`UNSUPPORTED`（身份作用域内禁用）**21 个**、`EXEMPT`（跨空间裁剪/豁免）**5 个**。完整工具归类清单见 [MCP 协议设计](MCP-RUST-DESIGN.md)。
- **不可用（`UNSUPPORTED`，身份作用域内直接拒）共 21 个**：包括全局层读写与图谱全局工具（`graph_search`/`recall_with_evidence`/`evolve_chain`/`fs_find`/`fs_write`/`list_crystals`/`get_briefing`/`topics_list`/`wiki_read`/`wiki_list`/`wiki_gen`/`wiki_topics`/`related_entities`/`ontology_read`/`artifacts_list`/`artifact_create`/`artifact_update`）以及主机运维面工具（`queue_jobs`/`queue_add`/`skill_report`/`ingest_corpus`）。调用时返回明确权限说明。
- **保留但身份裁剪（`EXEMPT` 中运维类）**：`queue_status` 剥 `recent` 流水，仅保留四态计数与 total；`kg_stats` 剥六项跨空间聚合计数，仅保留全局运维指标（queries/llm/backend/version）。
- **按授权空间隔离的写/治理面（`SCOPED`）**：治理面（`forget_stale_memories`/`adjudicate`/`adjudicate_apply`/`adjudicate_plans`/`resolve_flag`/`resolve_pending_memory`）、会话面（`upload_session`/`import_session`/`search_sessions`）与萃取面（`extract_memories`）均按授权空间校验并落库。
- **上下文面按空间裁剪**：`context_bundle`/`context_pack` 身份下规则栈仅注入授权空间 space 层（global/owner 全局层与全局洞察/待处理标记省略并标注）、简报预览按空间渲染、图谱邻域按授权空间过滤。
- **脱敏**：`scan_sessions`/`session_search` 身份下响应 `file` 字段只留文件名（不暴露宿主目录路径）。
- **知识库浏览按空间开放**：`GET /api/v2/sources?lib=1` 知识库卷清单与 `GET /api/v2/sources/{file}` 卷全文对身份 key 开放（单段 `{file}` 校验、仅限全部 chunks 归属授权空间且全行皆 `lib` 的卷）；语料原料查询对身份 key 仍拒绝。

## 测试安全

> 开发、测试与黑盒走查时请严格隔离环境与数据目录，避免误连或误操作正式运行中的内核。

1. **连测试内核必须 `export ST_CLI_BASE`**：CLI base 解析链 `ST_CLI_BASE` > `ST_MCP_BASE` > `~/.shutong/client.json` > 默认 `http://127.0.0.1:8431`——**默认直连正式内核，不设覆盖变量时写命令会落在正式库**。本机起测试内核（如 8432 端口）后须显式 `export ST_CLI_BASE=http://127.0.0.1:8432` 再跑命令。
2. **`ST_KERNEL_PORT` 对 CLI 无效**：那是内核进程自身的端口变量，不进 CLI base 解析链。CLI 侧唯一生效的覆盖变量是 `ST_CLI_BASE`。
3. **测试内核只按 PID kill，禁止 `pkill -f`**：`pkill -f` 按命令行模糊匹配，容易连带杀掉正式内核进程。正确姿势：启动测试内核时记下 PID，结束用 `kill <PID>`；若丢失 PID 用 `lsof -i :<测试端口>` 反查确认命令行后精确停止。
4. **隔离环境验证必须 source 黑盒标准环境**：`source scripts/blackbox_env.sh` 后按 `blackbox_env_init` → `blackbox_kernel_start` → … → `blackbox_env_cleanup` 序列跑，禁止裸起测试内核——脚本固化隔离契约（临时 `ST_HOME`/`ST_VAULT=0` 禁钥匙串/`ST_AUTH_MIRROR=0` 禁写真实镜像/随机回环端口/按 PID kill）；内核侧另有 `st_home_is_isolated` 隔离判定兜底（`ST_HOME` 落临时目录树时自动关 kc 门+镜像派生 `$HOME` 内）。疑似钥匙串残留用 `st-cli token doctor-keychain` 只读排查。

## 排障

1. **第一步永远是 `st-cli doctor`**（不健康退出码 1）。本机查内核健康与锁；远程查可达/身份、`/mcp` tools/list、只读实调；反代 SSO 域名的身份探测会降级为提示（CLI 通道不依赖它）。
2. **401 / 鉴权失败**：最常见是令牌轮换后嵌入宿主配置的旧副本未刷新——重跑 `st-cli setup --tool <宿主>` 即可；本机回环下旧机器令牌有 7 天宽限窗口（须持曾真实密钥，仅回环+哈希比对），宽限期日志会提示尽快重跑 setup。
3. **指向不对（连错内核）**：base 解析链 `ST_CLI_BASE` > `ST_MCP_BASE` > `~/.shutong/client.json` > `http://127.0.0.1:8431`——显式 `export ST_CLI_BASE=<URL>` 覆盖；远程形态由 connect 写的 client.json 兜底。
4. **凭据不对**：token 解析链 `ST_SHUTONG_TOKEN` 环境变量 > `auth.json` 的 cli_token > `~/.shutong/cli_token` 镜像 > client.json 身份 key——钩子环境无 ST_HOME 时靠镜像与 client.json。
5. **钩子不触发**：先裸验 `st-cli hook --event SessionStart`（stdin 喂 `{}`）；远程排障可 `ST_HOOK_LOCAL=1` 强制走本机路径；钩子态任何失败静默退出 0（`ST_HOOK_SILENT` 总开关，记忆系统故障绝不阻塞编码）——所以"没反应"时看 doctor 而不是等报错。
6. **`st-cli serve` 已退役**：内核即全服务（App 启动即得 8431 端口；远程 MCP 走 `/mcp` 域名通道）——保留命令名只为给老脚本明确报错指引。

---

## 与 MCP 工具面的对应关系

st-cli 命令与 MCP 工具（`/mcp` 端点 `tools/list`，共 53 个）大多落在同一内核端点上。下表逐条对照（素材：`crates/shutong-client/src/mcp_tools.rs` TOOLS 表与 `main.rs` dispatch 实参，未列出的 CLI 命令为 CLI 独有通道；身份作用域内工具面差异见「身份 key 权限与工具面隔离」节）：

| st-cli 命令 | MCP 工具 | 内核端点 | 备注 |
|---|---|---|---|
| remember | remember | POST /api/remember | MCP 面多 space 参数（身份作用域内注入）；可选 valid_until 有效期至 YYYY-MM-DD（到期夜间链挂 expired 复核票）与 source_kind 来源信任层 |
| recall | recall_with_evidence | GET /api/recall_evidence | 注意：MCP 的 recall_memory 是记忆列表（GET /api/memories），不是证据召回 |
| improve | improve_memory | POST /api/improve | 同一打分语义 |
| forget | forget_stale_memories | POST /api/forget | 仅覆盖干跑/执行；--archived/--restore 为 CLI 独有 |
| pending | list_pending_memories + resolve_pending_memory | GET /api/pending、POST /api/pending_resolve | 查看/处置两工具 |
| review | —（无对应工具） | GET /api/review_queue、POST /api/review_confirm | CLI 独有通道 |
| flags | list_flags + resolve_flag | GET /api/flags、POST /api/flag_resolve | 查看/处置两工具 |
| evolve chain | evolve_chain | GET /api/memory_graph | 两侧同为客户端连通分量推导（图谱快照上限 50 节点） |
| evolve adjudicate | adjudicate | POST /api/adjudicate | 预演计划清单另有 adjudicate_plans（GET /api/adjudicate_plans） |
| evolve apply | adjudicate_apply | POST /api/adjudicate_apply（CLI）/ POST /api/v2/review/act（MCP） | CLI 执行 `adjudicate` 的 `plan_xxx`；MCP `adjudicate_apply` 为两段式审阅事件（`evt-`）动作（`SCOPED`） |
| search | search_work_memory | POST /api/search | MCP 面多 kind/space/params/event 窗口等参数；CLI 的 --rerank 即 deep_rerank |
| graph | graph_search | POST /api/graph_search | |
| kg stats | kg_stats | GET /api/stats | 身份作用域内剥六项跨空间聚合计数，纯全局运维数字保留 |
| wiki list | wiki_list | GET /api/wiki_list | 跨空间全局层清单：身份作用域内 MCP 面拒（UNSUPPORTED）；root/本机直连可用 |
| wiki read | wiki_read | POST /api/wiki_read | 身份作用域内 MCP 面拒（UNSUPPORTED）；本机 /api 直连与 root 不受影响 |
| wiki gen / topics | wiki_gen / wiki_topics | POST /api/wiki_gen、GET /api/v2/wiki/topics | 身份作用域内 MCP 面拒（UNSUPPORTED）；`wiki batch` 为 CLI 独有循环生成 |
| wiki-export | —（无对应工具） | POST /api/v2/export/wiki | CLI 独有 |
| crystal | list_crystals | GET /api/crystals | 结晶查看 |
| crystal --run | queue_add（kind=crystal） | POST /api/v2/crystals/run / POST /api/queue/add | 入队结晶管线，两侧同为异步 |
| extract | extract_memories | POST /api/extract_memories | MCP 面多 doc_type/source_ref 参数 |
| audit | —（无对应工具） | GET /api/audit_log | CLI 独有 |
| briefing | get_briefing | GET /api/briefing | |
| doc-new | add_document | POST /api/add_document | CLI 即 kb=true 形态；远程薄客户端远程写走此工具；身份作用域内新卷落注入授权空间 |
| doc-write | write_document | POST /api/write_document | 仅 lib 卷放行；远程写走此工具 |
| doc-link / doc-unlink | doc_link_supplement | POST /api/doc_supplement | action=register/unregister 对应两命令 |
| sessions scan | scan_sessions、session_search | GET /api/session_scan | 同端点两工具名；身份作用域内 file 脱敏只留文件名 |
| sessions search / status / export | search_sessions | GET /api/v2/sessions/search、/status、/export | 消息级 FTS5 + 中文分词全文检索、索引状态与会话导出（远程经 `export_key` 导出 `handoff`/`md`/`json`），严格按授权空间过滤 |
| sessions import | import_session | POST /api/session_import | 身份作用域内会话块落授权空间（SCOPED） |
| hook（远端形态） | context_bundle、search_work_memory、upload_session | 经 /mcp tools/call | 三钩子远端分流通道；SessionStart/Stop 均透传宿主 `cwd` 按路由表选空间 |
| queue list | queue_jobs | GET /api/queue | 运维面无空间归属：身份作用域内 MCP 面拒（UNSUPPORTED） |
| queue stats | queue_status | GET /api/queue_status | 身份作用域内剥 recent 流水，四态计数保留 |
| queue add | queue_add | POST /api/queue/add | args 白名单两侧一致（仅 review_auto 可带 --backlog/--dry-run） |
| queue cancel | —（无对应工具） | POST /api/queue/cancel | CLI 独有 |
| verify | claims_check | POST /api/claims_check | MCP 面多 sentences/llm/space 参数；CLI 的 --file 句级即 sentences=true |
| skill list | skill_report | GET /api/skill_list | 工具名为历史遗留，实为技能清单；运维面无空间归属：身份作用域内 MCP 面拒（UNSUPPORTED） |
| skill add/drop/sync | —（无对应工具） | POST /api/skill_add 等 | CLI 独有（写与同步） |
| ingest | ingest_corpus | POST /api/ingest | |
| setup / token / connect / doctor / serve | —（无对应工具） | 本机运维面 | CLI 独有（接线/签发/接入/体检/退役占位） |
| export | —（无对应工具） | POST /api/export | CLI 独有 |
| eval | —（无对应工具） | 本地评测器 | CLI 独有（不连内核） |
| entities | —（详情/合并/删除无对应工具） | GET /api/entity_detail 等 | 预演-执行两段式为 CLI 通道；MCP 侧相近只读为 entity_search（GET /api/graph，实体图快照） |

另有仅存在于 MCP 工具面、无 st-cli 命令对应的常用工具：memory_link（记忆关系边写入）、memory_relation_suggest（关系建议）、memories_recent（最近记忆列表）、fs_find / fs_write（记忆树文件系统面，find 支持 prefix 字面量前缀过滤）、context_pack（上下文打包）、impact_scan（变更→影响面：从 diff 抽代码锚点反查现行记忆与规则，open=true 挂 impact 复核票）、follow_up（跟进项）、related_entities（图谱桥）、topics_list、ontology_read、artifact_create / artifact_update / artifacts_list（产物面）。

### `st-cli upgrade`（本机升级与双回滚）

本机运维专用命令族，用于查看版本一致性、执行零副作用预检、原子升级并自动生成冷快照还原点，以及按 Schema 门禁回退。详见 [版本更新与双回滚设计](/UPGRADE-BACKUP-RESTORE)。

```bash
st-cli upgrade status [--json]
st-cli upgrade check [--channel stable|beta] [--feed <url-or-file>] [--json]
st-cli upgrade preflight --from-dir <dir> [--allow-downgrade] [--json]
st-cli upgrade apply --from-dir <dir> [--allow-downgrade] [--channel stable|beta] [--json]
st-cli upgrade list [--json]
st-cli upgrade rollback <id> [--mode bin-only|bin-and-data] [--yes] [--force] [--json]
st-cli upgrade prune [--keep 3] [--dry-run] [--json]
```

退出码约定：`0` 成功，`2` 预检拦截，`10` 失败已自动回滚，`20` 需人工介入。
