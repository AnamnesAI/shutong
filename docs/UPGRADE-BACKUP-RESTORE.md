# Shutong 版本更新自动备份、双回滚与可视化版本管理设计文档

- **状态**：阶段一已落地（macOS 优先，默认保留 3 份还原点，保护当前运行态 + 最新 1 份）；阶段二规划中
- **适用协议**：Apache-2.0（公开开源架构规范）
- **目标版本**：阶段一 `0.6.238`（macOS 优先），阶段二跨平台与在线下载器
- **参考蓝本**：[`t8y2/dbx`](https://github.com/t8y2/dbx)（同属 Tauri 2 + Rust + CLI/MCP 桌面架构）

> [!NOTE]
> 本文档面向开源仓库长期演进设计，所有路径、指纹与配置示例均为通用占位符（如 `<ST_HOME>`、`<USER_HOME>`），不包含任何个人环境信息、生产统计或凭证。

---

## 一、背景、目标与设计原则

### 1.1 现状与割裂点

当前 Shutong 仓库中存在三套互不打通的更新与备份机制：

| 机制 | 现有位置 | 职责 | 缺口 |
|---|---|---|---|
| 内核运维换装脚本 | `scripts/deploy_kernel.sh` | 备份/替换 `st-kernel` / `st-cli` / `st-mcp`、写入 `.bundle-manifest.json`、健康检查与程序回滚 | **仅备份和还原程序**，不创建升级前数据库冷快照；与桌面端及定时备份状态不互通；无看门狗互斥锁 |
| 定时本地备份 | `scripts/backup_shutong.py` | 按计划对 `memory.db` / `kernel.db` 做在线热备并归档 `corpus/` 与 `wiki/` | `daily` 与 `kernel` 归档存在跨库时间差；仅偏运维脚本，桌面端无统一可视化管理面板 |
| 桌面端自修复与更新 | `desktop/src-tauri/src/lib.rs`（`updater_for`、`sync_bundle_bins`） | `ST_UPDATE_ENDPOINT` 单源检查更新；`stage_and_swap_all_three` 对齐随包三件套 | 不支持 `Stable`/`Beta` 双通道；无升级前数据冷快照与还原点时间线；无 UI 可视化预检与一键回退 |

此外，`apps/kernel/src/conn.rs` 已引入数据库前向保护（`CURRENT_SCHEMA_VERSION = 12`、`check_schema_version_compatible`）：一旦新版内核推进了 `PRAGMA user_version`，旧版内核将**拒绝打开新库**。因此仅回滚二进制在 Schema 升级场景下无法完成恢复。

### 1.2 核心目标

1. **原子还原点**：将「旧三件套 + `.bundle-manifest.json` + 停服一致性数据冷快照」绑定为统一的升级还原点（Upgrade Restore Point）。
2. **自动双回滚**：升级失败或新内核健康/指纹门禁失败时，先恢复旧三件套；若 Schema 已推进或数据库损坏，自动配套还原升级前冷快照。
3. **双通道发布体系**：支持 `Stable` / `Beta` 双通道切换，兼顾开源自建更新源（不强绑硬编码中心服务器）。
4. **可视化版本中心**：在现有设置页新增「版本与更新」面板，直观展示运行态、三件套一致性、预检清单、执行步进条、还原点时间线与定时备份状态。
5. **单源状态机**：Tauri 桌面端、`st-cli upgrade` 与 `deploy_kernel.sh` 共享同一套还原点规范与状态机，避免多套逻辑漂移。

### 1.3 设计原则

- **身份三元组**：始终以 `(version, build_id, schema_version)` 唯一标识一次构建与数据态，严禁仅靠单一版本号判断是否已更新，严禁直接执行行为未知的历史旧版 `--version`。
- **凭据零混入**：认证与密钥文件原地保留、不进入普通还原点；若认证/加密结构发生跨版本迁移，单独走 `0600` 凭据迁移备份。
- **失败必可逆**：任一阶段失败均保留诊断证据（如将异常库重命名为 `*.failed-<ts>`，禁止静默删除），无法证实旧身份时禁止误报回滚成功。
- **最小磁盘开销**：在 APFS / 支持 reflink 的文件系统优先采用 Copy-on-Write 秒级克隆；非 CoW 文件系统自动退化为普通拷贝并配严格磁盘门禁。

---

## 二、参考架构对比（借鉴 `t8y2/dbx`）

| 能力维度 | `t8y2/dbx` 做法 | Shutong 落地方案 |
|---|---|---|
| 发布通道 | 支持 `Stable` / `Beta` 双通道及稳定通道回退 | 支持 `Stable` / `Beta` 切换，默认读取用户配置的自建或 GitHub Releases 通道清单；Beta→Stable 强制走受控降级与 Schema 门禁 |
| 后台备份调度 | 共享 Rust worker 驱动原生调度器（LaunchAgent / systemd / Task Scheduler），支持取消与压缩 | 阶段一复用现有 `backup_shutong.py` 状态与调度，通过 UI/CLI 统一展示与触发；阶段二评估收口进共享 Rust worker |
| 凭据迁移备份 | 密钥/安全升级时独立生成 migration backup | `auth.json`、`llm.json`、`remote_access.json`、`tokens.json` 不进普通还原点；结构升级前单独生成 `0600` `secret-migration-<ts>` 备份 |
| 可视化预检与进度 | 桌面端可查看更新源、进度与状态 | 新增「版本与更新」页面，内置预检红绿灯、6 步升级进度条、可展开脱敏日志与还原点时间线 |
| CLI 与桌面端共用 | 桌面端与 CLI 共用同一套核心 worker | 新增共享 crate `crates/shutong-upgrade`，统一供 Tauri 宿主、`st-cli upgrade` 调用，并与 `deploy_kernel.sh` 对齐 JSON 规范 |

---

## 三、总体架构与模块边界

### 3.1 模块交互图

```mermaid
flowchart TD
    UI["桌面 Web UI：设置 → 版本与更新"] --> Tauri["Tauri 宿主命令层 (desktop/src-tauri)"]
    UI --> KernelAPI["Kernel 只读查询 API (/api/v2/upgrade/status)"]
    CLI["运维入口：st-cli upgrade"] --> Core["共享核心：crates/shutong-upgrade"]
    Script["运维脚本：scripts/deploy_kernel.sh"] --> RP["还原点目录 ($ST_HOME/backups/upgrades/)"]
    Tauri --> Core
    Core --> RP
    Core --> Lock["静默互斥锁 ($ST_HOME/backups/upgrades/.upgrade.lock)"]
    WD["看门狗 / 定时备份调度"] -. "检测到有效锁即跳过" .-> Lock
    Core --> Bins["程序目录 (st-kernel / st-cli / st-mcp + .bundle-manifest.json)"]
    Core --> Data["数据目录 (kernel.db / memory.db / config.json / ontology.json)"]
    Core --> Service["服务管理器 (launchd / systemd / Windows Service)"]
    KernelAPI --> Data
```

### 3.2 关键职责边界

> [!IMPORTANT]
> **停服、冷快照与二进制替换必须由内核外部进程执行**（Tauri 宿主进程、`st-cli upgrade` 或 `scripts/deploy_kernel.sh`）。`st-kernel` 自身**绝不**执行自停服或自替换，仅提供只读的 `/api/v2/upgrade/status` 运行态快照。

- **`crates/shutong-upgrade`**（新增共享 crate，零重型模型/Tauri 依赖）：
  - 还原点元数据模型（`RestorePoint`）、校验与滚动保留策略。
  - 快照引擎（macOS APFS `clonefile`、Linux reflink、通用拷贝 + SHA-256）。
  - 磁盘门禁计算、`.upgrade.lock` 获取/续约/释放与过期检测。
  - 升级/回滚状态机、三件套两阶段原子替换（复用/演进 `desktop/src-tauri/src/lib.rs` 的 `stage_and_swap_all_three` 与 `compare_semver` 逻辑）。
  - 双通道清单解析与签名校验（阶段二接通在线下载器）。
- **`apps/kernel`**：只读暴露当前 `version`、`build_id`、`kernel_schema_version`、`manifest_sync`、`disk_free_bytes` 与 `backup_summary`。
- **`apps/cli`**：新增 `st-cli upgrade` 子命令族，支持无桌面端服务器环境完整操作。
- **`desktop/src-tauri`**：暴露 Tauri Commands 与 `upgrade://progress` 进度事件；将原有 `restore_missing_bins` 升级路径收口到 `shutong-upgrade`。
- **`desktop/ui`**：新增「版本与更新」设置页，复用现有设计系统组件。

---

## 四、双通道发布体系（`Stable` / `Beta`）

### 4.1 通道清单规范

开源构建**不硬编码预设中心更新域名**，保持现有 `desktop/src-tauri/src/lib.rs` `ST_UPDATE_ENDPOINT` 兼容，同时支持用户在设置页配置自定义更新源或镜像源（如自建 HTTPS 服务或 GitHub Releases）。

每个通道对应一个清单文件（例如 `<feed_base>/stable.json` 与 `<feed_base>/beta.json`）：

```json
{
  "manifest_version": 1,
  "channel": "stable",
  "version": "0.6.238",
  "build_id": "<64-char-lowercase-hex>",
  "published_at": "2026-12-20T08:00:00Z",
  "min_schema_version": 12,
  "target_schema_version": 12,
  "release_notes": {
    "zh": "新增版本更新自动还原点与可视化版本管理面板。",
    "en": "Add automatic upgrade restore points and visual version management."
  },
  "artifacts": {
    "darwin-arm64": {
      "desktop_url": "https://example.com/releases/0.6.238/shutong-darwin-arm64.tar.gz",
      "bundle_url": "https://example.com/releases/0.6.238/shutong-bins-darwin-arm64.tar.gz",
      "sha256": "<64-char-lowercase-hex>",
      "signature": "<minisign-or-tauri-sig>"
    }
  }
}
```

### 4.2 通道切换与升降级策略

| 当前状态 → 目标选择 | 判定 | 默认策略 |
|---|---|---|
| `Stable` → 新版 `Stable`（同或更高 Schema） | 常规升级 | 预检通过后自动建还原点并升级 |
| `Stable` → `Beta`（更高版本号） | 尝鲜升级 | UI 显式提示「将切换至 Beta 通道」并强制建还原点 |
| `Beta` → `Stable`（目标版本低于当前版本） | **受控降级** | 禁止静默降级；需二次确认且根据 `target_schema_version` 与当前 `schema_version` 决定是否强制数据配套回滚 |
| 任意通道 → 同版本号但 `build_id` 不同 | 同版本构建替换 | 按 `(version, build_id)` 识别差异并正常走还原点与换装流程 |
| 目标 `min_schema_version > 当前库` 或 `目标支持上限 < 当前库` | 不兼容 | 预检红灯直接阻断，禁止执行换装 |

---

## 五、升级还原点（Upgrade Restore Point）数据规范

### 5.1 目录结构

```text
<ST_HOME>/backups/upgrades/
├── .upgrade.lock                           # 升级互斥锁（看门狗静默信号）
└── 20261220-031500-0.6.237-to-0.6.238/     # 权限 0700
    ├── restore-point.json                  # 权限 0600，元数据与校验清单
    ├── bin/                                # 权限 0700
    │   ├── st-kernel                       # 旧内核
    │   ├── st-cli                          # 旧 CLI
    │   ├── st-mcp                          # 旧 MCP
    │   └── .bundle-manifest.json           # 旧构建清单（如存在）
    └── data/                               # 权限 0700，停服冷态快照
        ├── kernel.db
        ├── memory.db
        ├── config.json
        └── ontology.json
```

### 5.2 `restore-point.json` Schema

```json
{
  "schema_version": 1,
  "id": "20261220-031500-0.6.237-to-0.6.238",
  "created_at": "2026-12-20T03:15:00Z",
  "trigger": "upgrade",
  "channel": "stable",
  "state": "verified",
  "snapshot_mode": "cold_cow",
  "from": {
    "version": "0.6.237",
    "build_id": "<64-char-hex-or-null>",
    "build_id_source": "/api/runtime",
    "kernel_schema_version": 12,
    "memory_schema_version": 0,
    "bins": {
      "st-kernel": { "size": 0, "sha256": "<hex>" },
      "st-cli": { "size": 0, "sha256": "<hex>" },
      "st-mcp": { "size": 0, "sha256": "<hex>" }
    }
  },
  "to": {
    "version": "0.6.238",
    "build_id": "<64-char-hex>",
    "target_schema_version": 12
  },
  "data": {
    "files": {
      "kernel.db": { "size": 0, "sha256": "<hex>" },
      "memory.db": { "size": 0, "sha256": "<hex>" },
      "config.json": { "size": 0, "sha256": "<hex>" },
      "ontology.json": { "size": 0, "sha256": "<hex>" }
    },
    "total_logical_bytes": 0
  },
  "audit": [
    { "step": "preflight", "at": "2026-12-20T03:14:58Z", "ok": true },
    { "step": "snapshot", "at": "2026-12-20T03:15:01Z", "ok": true },
    { "step": "swap", "at": "2026-12-20T03:15:03Z", "ok": true },
    { "step": "verify", "at": "2026-12-20T03:15:06Z", "ok": true }
  ]
}
```

`state` 枚举：`preparing` → `snapshotted` → `swapped` → `verified` ｜ `rolling_back` → `rolled_back` ｜ `needs_intervention`。

### 5.3 数据边界表

| 文件/目录 | 是否纳入普通还原点 | 理由 |
|---|---|---|
| `st-kernel` / `st-cli` / `st-mcp` / `.bundle-manifest.json` | ✅ 纳入 | 二进制回滚必须成套一致 |
| `kernel.db` / `memory.db`（停服冷态，无未刷 WAL） | ✅ 纳入 | Schema 推进或异常时的配套数据回滚基线 |
| `config.json` / `ontology.json` | ✅ 纳入 | 非凭证业务设置与本体词表，体积小、可快速回退 |
| `auth.json` / `llm.json` / `model_slots.json` / `remote_access.json` / `tokens.json` / 各类密钥 | ❌ **不纳入** | 凭据零混入原则；原地保留不被普通回滚覆盖（凭据结构变更另走 `0600` 独立迁移备份） |
| `models/` | ❌ 不纳入 | 可重新下载的大体积只读权重，避免浪费空间 |
| `corpus/` | ❌ 不纳入 | 原件语料由定时备份单独保护，升级过程只读不改写 |
| `logs/` / `queue_logs/` / `backups/` | ❌ 不纳入 | 避免递归备份与无意义膨胀 |

### 5.4 快照引擎与磁盘门禁

| 平台/文件系统 | 首选模式 | 降级模式 | 特性 |
|---|---|---|---|
| macOS APFS | `cold_cow`（`clonefile` / `cp -c`） | `cold_copy` | 停服后秒级完成，初始物理增量接近 `0` |
| Linux Btrfs / XFS | `cold_cow`（`FICLONE` / `cp --reflink=auto`） | `cold_copy` | 同盘秒级克隆 |
| Windows NTFS / ext4 / 跨分区 | `cold_copy` | — | 普通复制 + 分块 SHA-256 校验 |

**磁盘门禁公式**：
- `cold_copy` 模式：要求可用空间 `>= (kernel.db + memory.db) × 2 + 2 GiB`。
- `cold_cow` 模式：要求可用空间 `>= max(4 GiB, (kernel.db + memory.db) + 2 GiB)`（预留新版本写入、WAL 增长与失败留证空间）。
- 未通过磁盘门禁时预检返回红灯，**禁止开始停服或写盘**。

---

## 六、原子升级与自动双回滚状态机

### 6.1 状态转换图

```mermaid
stateDiagram-v2
    [*] --> Idle
    Idle --> Preflight: 触发升级
    Preflight --> Idle: 预检不通过（零副作用）
    Preflight --> Quiescing: 预检通过 & 写 .upgrade.lock
    Quiescing --> Idle: 停服超时（释放锁，不动文件）
    Quiescing --> Snapshotting: 服务已停且 DB 句柄归零
    Snapshotting --> RollingBack: 快照/校验失败（恢复旧服务）
    Snapshotting --> Swapping: 还原点落盘完成
    Swapping --> RollingBack: 阶段一/二任一失败
    Swapping --> Verifying: 三件套验签替换并启动新服务
    Verifying --> Verified: version + build_id + 进程路径 + API 全通过
    Verifying --> RollingBack: 健康/指纹/Schema/启动任一失败
    RollingBack --> RolledBack: 确认卸载 → 恢复旧件(必要时恢复数据) → 旧 build_id 强校验通过
    RollingBack --> NeedsIntervention: 卸载超时 / 备份损坏 / 旧身份无法证实
    Verified --> Idle: 释放锁 & 滚动清理超额还原点
    RolledBack --> Idle: 释放锁 & 保留失败留证
    NeedsIntervention --> [*]
```

### 6.2 异常与自动恢复矩阵

| 故障场景 | 触发阶段 | 自动处理动作 | 最终状态与退出语义 |
|---|---|---|---|
| 磁盘余量不足 / 架构不匹配 / 签名无效 | `Preflight` | 拒绝启动升级，不写锁、不停服 | `Idle`（非零退出） |
| 服务停服/卸载超时（默认 30s） | `Quiescing` | **禁止替换任何文件**，释放锁并告警 | `Idle` / `NeedsIntervention` |
| 冷快照写入或 SHA-256 校验失败 | `Snapshotting` | 清理未完成临时目录，重新拉起原服务 | `Idle`（零数据变更） |
| 三件套阶段一 `.new` 复制/重签失败 | `Swapping` | 清理全部 `.new`，不动现役三件套，拉起原服务 | `RolledBack`（程序未动） |
| 新内核启动崩溃 / 端口未监听 | `Verifying` | 等待卸载确认 → 恢复 `bin/` 旧三件套 → 启动并强校验旧 `build_id` | `RolledBack`（升级命令仍返非零） |
| `version` 或 `build_id` 不匹配 / 进程路径错误 | `Verifying` | 同上，阻止同版本号旧进程冒充成功 | `RolledBack` |
| **Schema 已推进**（`new_schema > from_schema`）或 DB 报错 | `Verifying` | 卸载后恢复 `bin/`，**同时将当前库重命名为 `*.failed-<ts>` 留证，从还原点恢复 `data/`**，拉起旧内核强校验 | `RolledBack`（数据完整回到升级前） |
| 旧 `build_id` 缺失 / 回滚卸载超时 / 备份包损坏 | `RollingBack` | 保留全部现场与备份，**严禁输出 `ROLLBACK_OK`** | `NeedsIntervention`（需人工介入） |

### 6.3 看门狗与并发互斥协议（`.upgrade.lock`）

锁文件位于 `<ST_HOME>/backups/upgrades/.upgrade.lock`（权限 `0600`），内容为 JSON：

```json
{
  "pid": 12345,
  "owner": "shutong-upgrade",
  "operation": "apply",
  "restore_point_id": "20261220-031500-0.6.237-to-0.6.238",
  "started_at": 1797736500,
  "expires_at": 1797737100
}
```

- **看门狗行为**：`com.shutong.freeze-watchdog`、`shutong.backup` 与桌面端自修复在操作服务或数据库前先检查 `.upgrade.lock`；若锁存在、未过期且 PID 存活，则**直接跳过本轮**并记录静默日志。
- **陈旧锁保护**：若 PID 已死亡或超过 `expires_at`（默认 10 分钟），仅在明确报告告警后允许人工或下一次预检清理陈旧锁。

---

## 七、事后手动还原与 Schema 门禁策略

除了升级当场失败自动回滚，用户可在升级后观察期内随时从可视化面板或 CLI 回退到任意有效还原点：

| Schema 关系 | 「仅回退程序」 | 「程序 + 数据一起还原」 |
|---|---|---|
| `target.schema == current.schema`（如 `v12 == v12`） | ✅ **默认推荐**（保留升级后新增的记忆/图谱/会话） | ✅ 可选（明确提示将退回还原点时刻的数据） |
| `target.schema < current.schema`（如 `v12 < v13`） | 🚫 **强制禁用**（旧内核前向保护拒启） | ✅ 唯一选项（UI 高亮预警并需二次确认） |
| `target.schema` 未知或无法验证 `build_id` | 🚫 禁用 | ⚠️ 需显式 `--force` + 人工确认 |

**防误操作双重保险**：任何事后手动「程序 + 数据」还原执行前，引擎必须**自动为当前运行态再生成一份 `trigger: "pre-rollback"` 的保护快照**，保证回退本身也可逆。

---

## 八、接口契约设计

### 8.1 Kernel 只读 HTTP API

`GET /api/v2/upgrade/status`（仅本机/root 鉴权，身份 key 拒绝）：

```json
{
  "kernel_version": "0.6.237",
  "build_id": "<64-char-hex>",
  "api_version": 1,
  "kernel_schema_version": 12,
  "memory_schema_version": 0,
  "manifest_sync": {
    "status": "ok",
    "bins_consistent": true,
    "manifest_version": "0.6.237",
    "manifest_build_id": "<64-char-hex>"
  },
  "storage": {
    "st_home_free_bytes": 0,
    "kernel_db_bytes": 0,
    "memory_db_bytes": 0,
    "cow_supported": true
  },
  "backup_summary": {
    "last_daily_at": "2026-12-20T04:10:05Z",
    "last_kernel_at": "2026-12-20T04:12:04Z",
    "last_result": "ok",
    "cross_db_skew_secs": 119
  }
}
```

### 8.2 Tauri Commands & Progress Event

| Command | 入参 | 返回/行为 |
|---|---|---|
| `upgrade_get_status` | — | 聚合本地 App 版本、`.bundle-manifest.json`、通道配置与 Kernel `/api/v2/upgrade/status` |
| `upgrade_set_channel` | `{ channel: "stable" \| "beta", customFeedUrl?: string \| null }` | 持久化更新通道配置（仅 `https://`，不立即安装） |
| `upgrade_check` | `{ channel?: string }` | 读取对应通道清单并校验兼容性（仅 `https://`、禁重定向、限 1 MiB，不写二进制） |
| `upgrade_preflight` | `{ targetSource: string, allowDowngrade?: boolean }` | 返回磁盘门禁、架构/签名校验、Schema 对比、锁状态及绿/黄/红检查项 |
| `upgrade_apply` | `{ targetSource: string, createRestorePoint?: boolean, allowDowngrade?: boolean }` | 启动原子升级状态机，实时推送 `upgrade://progress` 事件 |
| `upgrade_list_restore_points` | — | 列出本地还原点元数据与占用空间（保护当前版本与最新 1 份） |
| `upgrade_rollback` | `{ id: string, mode: "bin_only" \| "bin_and_data", confirmDataLoss?: boolean }` | 执行手动还原（强制先建 `pre-rollback` 快照） |
| `upgrade_delete_restore_point` | `{ id: string }` | 仅允许删除非受保护的旧还原点 |
| `backup_get_status` | — | 读取定时备份状态与归档列表 |
| `backup_run_now` | `{ kind: "daily" \| "kernel" \| "all" }` | 异步触发一次本地备份并推送进度 |
| `backup_verify_latest` | — | 校验最新归档完整性（`tar`/SHA-256） |

**进度事件 `upgrade://progress`**：

```json
{
  "run_id": "<uuid>",
  "state": "snapshotting",
  "step_index": 3,
  "step_total": 6,
  "percent": 50,
  "message_key": "upgrade.step.snapshotting",
  "elapsed_ms": 1420,
  "log_line": "Snapshot mode: cold_cow (APFS)"
}
```

### 8.3 CLI 子命令（`st-cli upgrade`）

| 命令 | 说明 | 退出码约定 |
|---|---|---|
| `st-cli upgrade status [--json]` | 输出当前版本、`build_id`、Schema 版本、三件套一致性 | `0` 正常，`1` 不一致/异常 |
| `st-cli upgrade check [--channel stable\|beta] [--json]` | 检查更新通道清单 | `0` 成功 |
| `st-cli upgrade preflight --from-dir <dir> [--json]` | 零副作用预检（架构/签名/磁盘/Schema/锁） | `0` 可升级，`2` 预检拦截 |
| `st-cli upgrade apply --from-dir <dir> [--allow-downgrade]` | 执行停服冷快照 + 换装 + 校验（失败自动双回滚） | `0` 成功，`10` 失败已自动回滚，`20` 需人工介入 |
| `st-cli upgrade list [--json]` | 列出本地还原点 | `0` 成功 |
| `st-cli upgrade rollback <id> [--mode bin-only\|bin-and-data] [--yes]` | 一键回退到指定还原点 | `0` 成功，`20` 需人工介入 |
| `st-cli upgrade prune [--keep 3] [--dry-run]` | 滚动清理超额非受保护还原点 | `0` 成功 |

`scripts/deploy_kernel.sh` 在阶段一保持向后兼容，已对齐 `.upgrade.lock` 与 `.bundle-manifest.json`；完整的 `restore-point.json` 冷快照与双回滚由 `st-cli upgrade` / Tauri 桌面端提供，阶段二视需要进一步统一。

---

## 九、可视化「版本与更新」UI 交互设计

在 `desktop/ui/src/features/settings/SettingsPage.tsx` 扩展 `SettingsSection`：新增 `'version'`（`settings.nav.version`），并与现有 `'backup'`（`BackupWizard` / `SettingsBackup`）互相跳转。

### 9.1 页面布局结构（4 大卡片）

```text
┌──────────────────────────────────────────────────────────────────────┐
│ [卡片 1] 当前运行版本与组件一致性                                     │
│  App: 0.6.237   Kernel: 0.6.237   build_id: fe255e7076f2 [复制]       │
│  Schema: v12    更新通道: [ Stable | Beta ]   更新源: 自定义/未配置    │
│  三件套状态: ● st-kernel (0.6.237)  ● st-cli (0.6.237)  ● st-mcp     │
│              [✅ 一致 / ⚠ 版本错配 -> 一键对齐]                      │
├──────────────────────────────────────────────────────────────────────┤
│ [卡片 2] 检查更新与升级预检                                           │
│  [检查更新]   可用版本: 0.6.238 (Stable)   Schema: v12 → v12 (无变更) │
│  预检清单:  ✅ 磁盘空间充足   ✅ 签名与架构匹配   ✅ 无互斥锁          │
│  ☑ 升级前自动创建一致性还原点（推荐开启）                              │
│  [开始升级]  (执行时显示 6 步进度条 + 耗时 + 可展开脱敏日志)           │
├──────────────────────────────────────────────────────────────────────┤
│ [卡片 3] 升级还原点时间线（保留最近 3 份）                             │
│  ● 0.6.237 (fe255e70)  2026-12-20 03:15  v12  cold_cow  [当前运行]    │
│  ○ 0.6.237 (e6ae37cb)  2026-12-19 15:18  v12  cold_cow  [已验证]      │
│     [查看校验摘要]   [还原到此版本]   [删除]                          │
├──────────────────────────────────────────────────────────────────────┤
│ [卡片 4] 定时备份与存储概览                                           │
│  上次 daily: 04:10 (OK)   上次 kernel: 04:12 (OK)   时间差: 119s      │
│  磁盘剩余: XX GiB    还原点占用: XX MiB    归档占用: X.X GiB          │
│  [立即备份]   [校验最新归档]   [前往备份向导]                          │
└──────────────────────────────────────────────────────────────────────┘
```

### 9.2 还原二次确认弹窗（Schema 联动）

- 弹窗显式展示：**当前版本/Schema** → **目标版本/Schema**、预计中断时间。
- 选项 A：`仅回退程序`（若 `target.schema < current.schema`，置灰禁用并显示原因说明）。
- 选项 B：`程序 + 数据一起还原`（提示「当前状态将自动另存 `pre-rollback` 快照」）。
- 用户确认前禁用提交按钮；执行中锁定窗口防重复点击。

### 9.3 现有组件与国际化复用

- 复用 `PageShell`（`SectionBlock`、`MetricStrip`、`SettingRow`、`SegmentedTabs`）、`Badge`、`Button`、`InlineAlert`、`Progress`、`Switch`。
- 所有文案新增到中英双语 i18n 字典（`upgrade.*` 命名空间），须通过 `node scripts/selfcheck_i18n.js`。

---

## 十、安全、隐私与兼容性约束

1. **凭据隔离**：普通还原点严禁拷贝 `auth.json`、`llm.json`、`model_slots.json`、`remote_access.json`、`tokens.json`、`cli_token`、`*.key`、`root-password`。
2. **路径与链接防护**：创建、读取、恢复和清理还原点时，全部执行 `realpath` 归属校验，拒绝 `..` 路径穿越、绝对路径成员与指向 `<ST_HOME>` 外部的符号链接。
3. **历史旧版探测防护**：不得对缺少可信 `.bundle-manifest.json` 的历史 `st-kernel` 执行 `--version`（防止触发存储初始化副作用）；优先读取 `/api/runtime` 的 `build_id`。
4. **隔离域保护**：测试/临时 `ST_HOME` 继续复用 `shutong-home` 的隔离判定逻辑，绝不触碰默认用户数据目录或系统钥匙串。
5. **代码签名与完整性**：macOS 替换前执行 `codesign -f -s -`（本地构建）或严格验证发行签名（在线下载）；三件套均通过 `codesign -v --strict` 与 SHA-256 校验后才允许提交 manifest。
6. **开源合规**：文档、测试夹具与 UI 示例均使用合成路径与占位指纹，持续通过 `scripts/oss_audit.sh`。

---

## 十一、两阶段实施路线图与验收标准

### 阶段一：核心闭环与可视化管理（macOS 优先，目标 `0.6.238`）

1. 新增 `crates/shutong-upgrade`：实现 `RestorePoint`、`clonefile`/拷贝快照引擎、磁盘门禁、`.upgrade.lock`、状态机与自动双回滚。
2. 扩展 `apps/kernel`：提供只读 `GET /api/v2/upgrade/status`。
3. 扩展 `apps/cli`：新增 `st-cli upgrade {status,check,preflight,apply,list,rollback,prune}`，并让 `scripts/deploy_kernel.sh` 对齐 `.upgrade.lock` 与 `.bundle-manifest.json`。
4. 升级 `desktop/src-tauri`：接通 Tauri Commands 与 `upgrade://progress` 事件；收口 `sync_bundle_bins`。
5. 新增 `desktop/ui/src/features/settings/VersionPage.tsx` 并挂载到 `SettingsPage` 侧栏 `'version'`，补齐 en/zh i18n。
6. 补齐看门狗与 `backup_shutong.py` 的 `.upgrade.lock` 静默检测。

**阶段一验收标准**：
- Rust Workspace 全量测试（并行 + 串行）通过，`shutong-cli` / `shutong-mcp` 依赖树保持轻量无重型模型依赖。
- 沙箱故障注入测试全通过（覆盖：磁盘不足拦截、看门狗遇锁静默、停服超时阻断替换、三件套部分替换失败、新内核 `build_id` 不匹配自动回滚、Schema 推进后触发程序+数据双回滚、手动回退前自动生成 `pre-rollback` 快照、旧身份缺失拒绝误报成功）。
- 前端 `tsc -b`、`npm run build`、`npm test`（含 `selfcheck_i18n.js`）通过，并在浏览器验证空态/正常态/错配态/还原确认弹窗。
- OSS 合规扫描 `scripts/oss_audit.sh` 零命中。

### 阶段二：双通道在线下载器与跨平台适配

1. 实现 `Stable` / `Beta` 在线清单拉取、镜像源配置、产物断点下载、取消、SHA-256 与发行签名验证。
2. 实现独立的 `Secret Migration Backup`（认证/密钥结构升级前自动生成 `0600` 快照）。
3. 适配 Windows（服务/进程释放、文件句柄占用检测、NTFS 快照）与 Linux（`systemd --user` 启停、reflink/拷贝快照）。
4. 接入 GitHub Actions 分平台构建与沙箱回归矩阵（macOS / Windows / Linux）。
5. 增加受控「升级观察期」提示与一键回退快捷入口（如升级后 24~72 小时内在顶部弱提示回退入口）。

**阶段二验收标准**：
- 三平台 CI 构建与升级/回滚沙箱测试通过。
- 在线下载验签失败、网络中断取消、Beta→Stable 受控降级（含 Schema 差异拦截）端到端验证通过。

---

## 十二、决议记录与后续事项

1. 本文档已作为正式规范入库到 `docs/UPGRADE-BACKUP-RESTORE.md`。
2. 默认保留的升级还原点数量定为 **3 份**（受保护项：当前运行态 + 最新 1 份）。
3. 阶段一已完成：`crates/shutong-upgrade`、只读 `GET /api/v2/upgrade/status`、`st-cli upgrade`、Tauri 宿主命令、`VersionPage.tsx` 及 `.upgrade.lock` 运维脚本对齐；阶段二（在线双通道下载器、独立凭据迁移快照、Windows/Linux 适配）待后续迭代推进。
