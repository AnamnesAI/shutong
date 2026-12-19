# 多端双向同步协议规范

> 状态：**已生效** · 关联：[DATA-OWNERSHIP.md](DATA-OWNERSHIP.md) · [REMOTE_ACCESS.md](REMOTE_ACCESS.md)

## 1. 目标与边界

支持成员桌面端与中心服务端之间的**逻辑记录双向同步**。当前已支持记忆（`memory`）、知识图谱关系（`kg_relation`）与技能（`skill`），大文件通过分块 Blob 通道传输。

**明确不同步**：正在写入的 SQLite 数据库文件（禁止直接文件级同步）、本地 GGUF 嵌入模型、向量缓存、API 密钥，以及 `kernel.db` 中的可重建衍生检索索引。

## 2. 标识与版本

| 概念 | 定义 | 生成方 |
|---|---|---|
| `object_id` | 稳定记录 ID（如 `mem_*`） | 首写设备 |
| `device_id` | 设备唯一标识（安装时生成一次，随端点凭证绑定） | 客户端安装期 |
| `revision` | 对象单调修订号（`rev INTEGER`，每次合法修改 `+1`） | 持有该对象权威写的进程 |
| `event_id` | `{device_id}:{seq}`，设备内严格递增 | 客户端 |
| `server_seq` | 服务端收件序号（空间内单调递增） | 服务端 |
| `base_revision` | 客户端发起变更时依据的已知 `revision` | 客户端 |

> 时间戳仅作展示，不作为并发胜负判定依据（避免依赖各端本地时钟）。

## 3. 事件信封示例

```json
// 新增
{"event_id":"devA:42","device_id":"devA","space_id":"default",
 "object_type":"memory","object_id":"mem_x01","op":"upsert",
 "base_revision":0,"revision":1,
 "payload":{"title":"t","content":"c","type":"fact","importance":0.5},
 "ts":"2026-09-08T12:00:00Z"}

// 修改（base_revision=3 表示基于 rev3 修改）
{"...op":"upsert","base_revision":3,"revision":4,"payload":{"content":"新结论"}}

// 删除 → 墓碑（不立即物理删除，保留 30 天供其他端拉取 tombstone）
{"...op":"delete","base_revision":6}
```

## 4. 端点与游标

- `POST /api/sync/push`：批量推送事件（单批 ≤ 100 条），按 `event_id` 幂等去重；逐条返回 `{event_id, status: accepted|conflict|rejected, server_seq, reason?}`。
- `GET /api/sync/pull?space=&cursor={server_seq}&limit=`：拉取 `> cursor` 的事件（含其他设备事件与本端确认），响应返回 `next_cursor`。
- **游标语义**：按「每设备 × 每空间」独立持久化，仅在事件确认 `accepted` 后推进。
- **断网重试**：客户端采用指数退避重试，服务端依托 `event_id` 幂等吸收重放；连续多次被永久性拒绝（如空间已删除或无权）的事件转入 `dead_lettered` 避免队头阻塞。

## 5. 冲突消解策略

1. `upsert` 且 `base_revision == 当前 rev` → 直接受理，`rev + 1`。
2. `base_revision < 当前 rev` → 判定为**并发修改**：服务端保留新旧两个版本写入 `conflicts` 表，原对象 `rev + 1`，并生成 `sync_conflict` 审裁计划交由人工裁决，**绝不静默覆盖或复活已删除墓碑**。
3. 删除与修改并发 → 删除方生效，修改内容保留在冲突表中供审裁恢复。
4. 跨空间事件直接拒绝（隔离边界）。

## 6. 事务与可靠性保障

- **客户端 Outbox**：本地数据变更与 outbox 事件写入在同一数据库事务中提交，由后台 pump 异步推送，进程崩溃不丢事件。
- **服务端 Inbox 幂等表**：`event_id` 建有唯一索引，重复投递直接返回原受理结果。
- **源记录与衍生索引分离**：同步只流转源记录（`memory.db`），各端本地检索索引（`kernel.db` / 向量）由本地重算流水线异步消化更新。

## 7. 鉴权、空间隔离与通道暴露

**反向代理配置**：复用意图对外暴露的自建公网域名（例如 `shutong.example.com`），反代仅允许将 `/api/sync/push`、`/api/sync/pull`、`/api/sync/blob/*` 暴露到同步通道；`/api/sync/status` 与 `/api/sync/capabilities` 保持仅本机可访问。

**令牌格式**（`tokens.json`，内核逐请求读盘，撤销与改权即时生效）：

```json
{"st_xxx": {"user": "alice", "role": "admin", "created": "...", "spaces": ["default", "sp_team"]}}
```

- `role`：`admin` / `member` / `viewer`；**`viewer` 只读**（允许 `pull`，拒绝 `push` 与 `blob` 上传）。
- `spaces`：显式授权列表优先；未声明时仅 `admin` 默认拥有全空间权限，其余角色仅限 `default`。
- **事件级校验**：`push` 时每条事件的 `space_id` 必须落在令牌授权空间内，缺 `space_id` 直接拒绝；`pull` 缺 `space` 参数返回 `400`，不静默回落 `default`。
- **客户端凭据**：推送守护线程使用环境变量 `ST_SYNC_TOKEN`（服务端签发的同步专用令牌）。

## 8. 对象支持矩阵（`/api/sync/capabilities`）

| 对象 | 状态 | 说明 |
|---|---|---|
| `memory` | `supported` | 支持 `upsert` / `delete`，同步写入 `memory.db` 与检索索引 `kernel.db`，删除双向清理 |
| `kg_relation` | `supported` | 校验本体词表与两端点实体同空间 |
| `skill` | `supported` | `skill_add` / `skill_drop` 自动入 outbox 并同步至 `memory.db` |
| `file` | `blob-channel-ready` | 分块上传通道（`init` / `chunk` / `complete` / `status`，含 SHA-256 校验）已就绪 |
