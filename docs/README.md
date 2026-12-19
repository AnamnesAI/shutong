# 书童文档导航

本目录收录 Shutong 面向自托管用户与开发者的核心参考文档：

| 主题 | 文档 |
|------|------|
| **代码架构与模块职责** | [../ARCHITECTURE.md](../ARCHITECTURE.md) —— 页面 → 接口 → 用例 → 存储入口图与兼容层说明 |
| **贡献与开发指南** | [../CONTRIBUTING.md](../CONTRIBUTING.md) —— 新增页面、新增接口与本地隔离验证步骤 |
| **CLI 使用手册** | [CLI-GUIDE.md](CLI-GUIDE.md) —— `st-cli` 全量命令与参数说明 |
| **远程接入与安全** | [REMOTE_ACCESS.md](REMOTE_ACCESS.md) —— 反向代理、SSO/密钥门与只读/空间权限模型 |
| **多端同步协议** | [SYNC-PROTOCOL.md](SYNC-PROTOCOL.md) —— Outbox/Inbox 增量事件与 Blob 传输协议 |
| **MCP 协议设计** | [MCP-RUST-DESIGN.md](MCP-RUST-DESIGN.md) —— Rust MCP 工具面规格与空间语义 |
| **HTTP API 清单** | [API-INVENTORY.md](API-INVENTORY.md) —— 内核 HTTP 接口一览 |
| **数据归属设计** | [DATA-OWNERSHIP.md](DATA-OWNERSHIP.md) —— 数据库分工与所有权边界 |
| **存储演进说明** | [STORAGE-EVOLUTION.md](STORAGE-EVOLUTION.md) —— SQLite / 向量索引存储结构 |
| **检索评测脚本** | [evals/README.md](evals/README.md) —— `st-cli eval` 与示例题集格式说明 |
| **品牌标识规范** | [logo/README.md](logo/README.md) —— Shutong Memory Spark Logo 资产 |

## 在线部署与本地预览

本目录已配置 VitePress 文档站与 GitHub Actions 自动部署（[.github/workflows/docs.yml](../.github/workflows/docs.yml)）：

```bash
cd docs
npm install   # 或 npm ci（存在 package-lock.json 时）
npm run dev   # 启动本地实时预览
npm run build # 构建静态站点（输出至 docs/.vitepress/dist）
```

> 桌面端内置的 `/docs` 页面仅保留轻量化本机入口（含本地预览说明、`/skill.md` 复制按钮与常用 `st-cli` 命令），完整文档统一维护在本目录。

## 可选词表

本地运行内核时，`ST_KG_EXTRA_TYPES` 可追加实体类型（如 `LIBRARY,COMPONENT`），
`ST_TIME_EXTRA_WORDS` 可追加日期后的动作词（如 `编译,部署`）。两项均用英文逗号分隔，默认不追加。
