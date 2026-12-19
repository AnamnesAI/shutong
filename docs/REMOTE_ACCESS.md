# 远程接入运维说明

> **说明**：远程接入支持通过反向代理（Traefik / Nginx / Caddy 等）结合「配对链接 + 对外地址（public_url）」快速配置。

## 能力与边界

远程业务面固定为 `/remote-api/v1/`，试点阶段只读。白名单只有：`GET capabilities`、`GET spaces`、`POST search`、`GET memories`、`GET memory`、`GET graph`。除前两个端点外，必须显式携带 `space`；未知远程端点返回 404。模型配置、凭证、本地路径、管理接口与本机 `/api/*` 不得暴露在未受保护的公网路由中。

典型公网部署示例为 `https://shutong.example.com`，链路是 `HTTPS 反向代理（Traefik / Nginx / Caddy）→ 可选 SSO forwardAuth 身份代理 → 宿主机 127.0.0.1:8431`。

移动端 App 首次启动在引导页填入自建主机地址与密钥（或配对链接）后直连完整版 `/ui/`；如果前层启用了 SSO 身份代理，放行 `/`、`/ui`、`/ui/*`、`/api/*` 或按单因子策略保护即可，远端页面在移动端原生壳内保持零 Tauri IPC 权限。

HTTPS 入口可使用 ForwardAuth SSO 身份代理。代理认证后覆盖并注入 `Remote-User`，内核再读取 `$ST_HOME/remote_access.json` 做第二层授权：

```json
{"users":{"alice@example.com":{"enabled":true,"role":"viewer","spaces":["default","sp_team"]}}}
```

角色只接受 `owner`、`editor`、`viewer`。试点面统一只读，owner/editor 不会自动获得写接口。Spaces 必须显式列举。文件逐请求读取，禁用用户、删除用户或移除 Space 后立即生效。

只有由本机 loopback 反向代理拉起的内核进程可以设置 `ST_TRUST_REMOTE_AUTH=1`。普通桌面启动保持未设置，直接伪造身份头只得到 404。反向代理必须覆盖客户端同名头，并且只转发 `/remote-api/v1/`。

## 身份生命周期

1. 签发：在 SSO 身份代理启用成员，再把同一规范化用户名加入 `remote_access.json`，仅授予所需 Space。
2. 改权：修改 role/spaces，保存后用 capabilities/spaces 验证。
3. 撤销：先设 `enabled: false` 并验证 401，再回收 SSO 会话；确认无依赖后删除条目。
4. 轮换：Web 会话由 SSO 管理；同步 Bearer 使用独立 `tokens.json`，不得复用。同步令牌按“新增→客户端切换→删除旧令牌→验证 401”轮换。

`remote_access.json`、`tokens.json`、Cookie、密钥和用户数据不得提交 Git。

## 限流、审计与威胁模型

网关使用 rate-limit 中间件；内核按用户再限流，默认每分钟 60 次，可用 `ST_REMOTE_RATE_PER_MIN` 调整。超限返回 429 和 `Retry-After: 60`。事件写入 `memory.db.audit_log`，action 以 `remote.` 开头；不记录查询正文、凭证和本地路径。

| 风险 | 控制 |
|---|---|
| 绕过代理、伪造身份头 | 内核仅监听 127.0.0.1；远程面默认关闭；受信代理显式开关；代理覆盖身份头 |
| 横向读取其他 Space | 请求强制显式 Space；内核二次校验；详情 SQL 同时匹配 id 与 space |
| 未登记接口意外暴露 | 独立前缀白名单；远程 catch-all 404；公网不路由 `/api/*` |
| 凭证或内容进入日志 | 审计不记录 Header、Cookie、查询正文和路径；错误消息固定化 |
| 暴力请求或资源耗尽 | 网关与内核双限流；查询 500 字、top_n 20、列表 50 上限 |
| 隧道故障影响桌面 | 远程开关只影响独立前缀；本机 App/CLI/MCP 不依赖隧道 |

## 验证与回滚

```bash
cargo build --manifest-path desktop/Cargo.toml --bin st-kernel
cargo test --manifest-path desktop/Cargo.toml --lib auth
st-cli doctor
```

验证要点：无身份/未知用户 401、缺 Space 400、跨 Space 403、未知写端点 404、撤销后 401、超限 429、审计含 allowed/denied，且本机 `/api/runtime` 仍为 200。

回滚时先移除网关远程路由并重载反代配置，再移除内核进程的 `ST_TRUST_REMOTE_AUTH`，最后复测本机 App/CLI/MCP。不要通过删除本地数据库回滚。
