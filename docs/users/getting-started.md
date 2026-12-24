# 快速开始：运行官方适配器

本页帮助你在本机把 `ccb-gateway` 接到官方适配器上。所有示例中的 `<...>` 都是占位符，真实值只放本机配置。

## 1. 准备二进制

在仓库根目录构建（离线构建需要已有依赖缓存）：

```bash
cargo build --offline --release --workspace
```

常用产物位于 `target/release/`：

- `ccb-gateway`：网关主进程；
- `ccb-adapter-onebot`：OneBot 11 适配器；
- `ccb-adapter-discord`：Discord 适配器；
- `ccb-adapter-agent-acp`：ACP Agent 适配器；
- `ccb-mcp-stdio`：ACP Agent 通过 MCP 回连网关的工具入口；
- `ccb-config`：配置变量管理工具（读写 `config_vars`）。

也可以把二进制部署到固定目录（例如 `/opt/ccb/`），下文配置里的路径按实际路径填写。

## 2. 推荐目录

| 路径 | 用途 |
| --- | --- |
| `~/.config/ccb/gateway.toml` | 拓扑与官方适配器连接配置，权限 `600` |
| `~/.config/ccb/bootstrap.toml` | 权限信任根，权限 `600` |
| `~/.config/ccb/config.key` | 可选：32 字节或 64 位 hex 配置变量密钥，权限 `600` |
| `~/.local/state/ccb/ccb.sqlite3` | 核心状态数据库 |
| `~/.local/state/ccb/agent_sessions.sqlite3` | ACP 适配器会话库（每个 Agent 可单独指定） |
| `~/.local/state/ccb/onebot.sqlite3` | OneBot 适配器投递策略库（可选） |
| `~/.local/state/ccb/workspace/` | ACP Agent 工作目录 |

目录权限建议 `700`，配置文件与密钥权限 `600`。状态目录可以在 `gateway.toml` 中用绝对路径分别指定。

## 3. 最小配置

[`deploy/gateway.example.toml`](https://github.com/DataEraserC/ChatChatBridge/blob/main/deploy/gateway.example.toml)、[`deploy/agent-acp.example.toml`](https://github.com/DataEraserC/ChatChatBridge/blob/main/deploy/agent-acp.example.toml) 和 [`deploy/bootstrap.example.toml`](https://github.com/DataEraserC/ChatChatBridge/blob/main/deploy/bootstrap.example.toml) 是完整模板。一个最小拓扑通常是：

```toml
bridge_id = "bridge-1"
config_mode = "managed"
database_path = "/home/you/.local/state/ccb/ccb.sqlite3"

[[rooms]]
id = "qq:group/<group-id>"
adapter_id = "qq"

[[rooms]]
id = "agent:doubao/room-1"
adapter_id = "doubao"

[[merged_rooms]]
id = "demo-room"
rooms = ["qq:group/<group-id>", "agent:doubao/room-1"]

[[adapter_connections]]
id = "qq-main"
adapter_id = "qq"
settings = { account = "qq", url = "ws://127.0.0.1:<onebot-ws-port>/", token = "${var:onebot_token}" }

[[adapter_rooms]]
room_id = "qq:group/<group-id>"
adapter_id = "qq"
connection_id = "qq-main"
settings = {}

[[adapter_connections]]
id = "doubao-main"
adapter_id = "doubao"
settings = { argv = ["multi-instance", "doubao-cli", "1", "doubao-acp-shared", "acp", "serve"], cwd = "/home/you/.local/state/ccb/workspace", permission = "allow", mcp_command = "/opt/ccb/ccb-mcp-stdio", session_db_path = "/home/you/.local/state/ccb/agent_sessions.sqlite3" }

[[adapter_rooms]]
room_id = "agent:doubao/room-1"
adapter_id = "doubao"
connection_id = "doubao-main"
settings = { sender_id = "doubao", room_name = "豆包房间", sender_name = "豆包" }

[[adapters]]
adapter_id = "qq"
command = "/opt/ccb/ccb-adapter-onebot"
args = ["--state-db", "/home/you/.local/state/ccb/onebot.sqlite3"]

[[adapters]]
adapter_id = "doubao"
command = "/opt/ccb/ccb-adapter-agent-acp"
```

`bootstrap.toml`：

```toml
[permission]
mode = "wide"
```

正式环境建议改用 `strict` 并只放行必需权限字符，详见 [配置与密钥](configuration.md)。

## 4. 写入敏感变量

推荐把 token/Webhook 等放到 `config_vars` 再用 `${var:name}` 引用，避免写在普通配置表：

```bash
printf '%s' "$ONEBOT_TOKEN" | ./target/release/ccb-config \
  --db ~/.local/state/ccb/ccb.sqlite3 \
  --key-file ~/.config/ccb/config.key \
  set onebot_token --encrypted --sensitive

CCB_CONFIG_KEY_FILE=~/.config/ccb/config.key \
  ./target/release/ccb-gateway \
  --config ~/.config/ccb/gateway.toml \
  --bootstrap ~/.config/ccb/bootstrap.toml
```

如果不使用加密变量，至少把 `gateway.toml` 权限设为 `600` 且不要提交到仓库。

## 5. 启动与验证

启动日志应包含 `ccb-gateway: started; mcp endpoint ...`，以及对应适配器连接日志（例如 OneBot 的 `connected to ws://...`）。端到端验证：

1. 用另一个账号或测试客户端向桥接的群/频道发送一条普通消息；
2. 观察网关日志出现 `inbound adapter=... room=... sender=...`；
3. 让 Agent 调用 `ccb:send`，在目标平台应看到：独立来源归属消息、正文消息，以及（如有）附件消息；
4. 若出现 `flush sent/failed/unknown/skipped` 汇总，按 [运行与排查](operations.md) 检查。

## 6. 下一步

- 选择并配置官方适配器：[OneBot](official-adapters/onebot.md)、[Discord](official-adapters/discord.md)、[ACP Agent](official-adapters/acp-agent.md)。
- 需要 systemd 常驻、热更新和备份？见 [配置与密钥](configuration.md) 与 [运行与排查](operations.md)。