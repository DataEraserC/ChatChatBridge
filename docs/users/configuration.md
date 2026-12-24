# 配置与密钥（官方适配器）

本页说明 `ccb-gateway` 的用户侧配置：`gateway.toml`、`bootstrap.toml`、配置变量与加密引用、`managed` / `mutable` 模式，以及 systemd 常驻。适配器内部协议与数据库 schema 见 [CCB 开发者文档](../developers/config-and-storage.md)。

## 1. `gateway.toml` 字段

模板：[`deploy/gateway.example.toml`](https://github.com/DataEraserC/ChatChatBridge/blob/main/deploy/gateway.example.toml)。

| 字段 | 说明 |
| --- | --- |
| `bridge_id` | 网桥标识，默认 `bridge-1` |
| `poll_interval_ms` | 主循环轮询间隔，默认 `50` |
| `flush_interval_ms` | outbox 定时 flush 间隔，默认 `1000` |
| `database_path` | CCB 核心状态 SQLite 路径，默认 `state/ccb.sqlite3` |
| `[media]` | 共享附件缓存：`retention_days` 默认 `3`，`max_bytes` 默认 `3221225472`（3 GiB）；网关把缓存目录和策略注入所有官方适配器 |
| `mcp_listen` | MCP 回连监听地址，默认 `127.0.0.1:0`（临时端口） |
| `config_mode` | `managed`（默认）：每次启动用配置覆盖数据库拓扑与适配器配置；`mutable`：首次启动写入数据库，之后以数据库为准 |
| `[[rooms]]` | 平台/Agent 房间登记：`id`、`adapter_id`、可选 `capabilities` |
| `[[adapter_connections]]` | 适配器连接：`id`、`adapter_id`、`settings`（由对应适配器解释的 JSON） |
| `[[adapter_rooms]]` | 适配器房间：`room_id`、`adapter_id`、`connection_id`、`settings`（不透明 JSON） |
| `[[merged_rooms]]` | 广播域：`id` 与成员 `rooms` 列表，可混平台房间与 Agent 房间 |
| `[[adapters]]` | 官方适配器子进程：`adapter_id`、`command`、可选 `args`、`env`、`cwd`、`startup_timeout_secs`、`deliver_timeout_secs` |
| `[[plugins]]` | 外部插件子进程：`plugin_id`、`command`、可选 `args`、`env`、`cwd`、`startup_timeout_secs`、`request_timeout_secs` |

说明：

- `[[rooms]]` 中登记的房间会被 `[[merged_rooms]]` 引用；房间 ID 规则由适配器定义（OneBot 为 `<account>:group/<群号>` 或 `<account>:private/<用户号>`，Discord 为 `discord:channel/<频道 ID>`，ACP 为 `agent:<名字>/<房间名>`）。
- 一个 `adapter_id` 不能重复出现在 `[[adapters]]` 中；不同适配器不能注册同一个房间。
- `[[adapter_connections]]` / `[[adapter_rooms]]` 的所有 `settings` 都支持 `${var:name}` 引用配置变量，网关和适配器都不会把解析后的值写回普通配置表。
- 适配器配置在网关托管时由数据库分发；未登记连接时，官方适配器可用各自独立运行参数（见各适配器页面）回退。

### `managed` 与 `mutable` 的区别

- **`managed`（推荐大多数部署）**：`gateway.toml` + `bootstrap.toml` 是期望状态。每次网关启动时，文件内容会覆盖数据库中的拓扑与适配器配置；运行期仍然以数据库为准，修改数据库里的 `runtime_config` / `adapter_connections` / `adapter_rooms` 会触发热更新。
- **`mutable`**：首次启动把配置写入数据库，之后拓扑、适配器连接/房间与 `runtime_config` 都以数据库为准，不再回读文件。适合把数据库作为唯一配置源，但数据库是明文 SQLite，必须安全备份。
- 两种模式下 `config_vars` 表都不会被拓扑同步清空或覆盖。

## 2. 运行期热更新行为

网关每轮询周期检测数据库中的 `runtime_config("gateway")`、`runtime_config("permission")`、`adapter_connections`、`adapter_rooms` 和配置变量摘要的变化：

- 连接/房间 `settings` 变化时通知对应适配器重载；能就地更新的配置（如 OneBot 连接 URL/token、Discord 房间/Webhook、ACP 房间展示名）无需重启进程；
- `argv` / `cwd` / `env` 等进程级配置变化时，ACP 等适配器返回 `restart_required`，网关关闭旧子进程并用新配置重启；
- 适配器重载失败或子进程退出时，网关按退避策略重启，重启窗口内目标投递保持 `pending`，恢复后自动 flush；
- 写入 `adapter_connections` / `adapter_rooms` 时请使用完整替换而非部分提交，避免适配器读到中间状态。

> 修改 `gateway.toml` 后，`managed` 模式需要重启网关才会重新覆盖数据库；如果直接改数据库并通过 `ccb-config` 等工具写入，运行期即可触发热更新。

## 3. 配置变量与密钥

核心数据库有 `config_vars` 表，用来存放不常变化、与拓扑分离的值（token、Webhook URL 等）：

```sql
CREATE TABLE config_vars (
  name TEXT PRIMARY KEY,
  value BLOB NOT NULL,          -- 明文 UTF-8，或 nonce||ciphertext
  encrypted INTEGER NOT NULL DEFAULT 0,
  sensitive INTEGER NOT NULL DEFAULT 0,
  updated_at INTEGER NOT NULL
);
```

在配置字符串中用 `${var:name}` 引用，支持字符串内任意位置、多个引用和前后缀；`$${var:name}` 转义为字面量 `${var:name}`；未定义变量会显式报错，变量值不递归解析，`database_path` 不参与解析。变量名只允许 ASCII 字母数字、`_`、`-`、`.`。

管理命令 `ccb-config`（`set` 从 stdin 读值，避免进入进程参数）：

```bash
# 设置加密且标记敏感的变量
printf '%s' "$TOKEN" | ./target/release/ccb-config \
  --db ~/.local/state/ccb/ccb.sqlite3 \
  --key-file ~/.config/ccb/config.key \
  set onebot_token --encrypted --sensitive

./target/release/ccb-config --db ~/.local/state/ccb/ccb.sqlite3 \
  --key-file ~/.config/ccb/config.key list

./target/release/ccb-config --db ~/.local/state/ccb/ccb.sqlite3 \
  --key-file ~/.config/ccb/config.key get onebot_token
```

配置示例：

```toml
[[adapter_connections]]
id = "qq-main"
adapter_id = "qq"
settings = { account = "qq", url = "ws://127.0.0.1:${var:onebot_port}/", token = "${var:onebot_token}" }
```

加密规则：

- 使用 AES-256-GCM（AEAD，AAD 绑定变量名）。
- 密钥不放在数据库里；按顺序读取：
  1. `CCB_CONFIG_KEY_FILE`：文件内容为 32 个原始字节或 64 个十六进制字符；
  2. `CCB_CONFIG_KEY`：64 个十六进制字符的环境变量。
- 密钥环境变量需对网关及其适配器子进程可见（子进程默认继承环境）；`ccb-config` 可用 `--key-file` 指定同一密钥。
- 加密只保护数据库文件与备份，不能防止进程或 root 读取运行期内存；`sensitive` 是管理元数据，解析器不会把变量值写进日志。
- 缺少密钥、解密失败或变量未定义都会显式失败，不静默回退。

## 4. `bootstrap.toml` 与权限

模板：[`deploy/bootstrap.example.toml`](https://github.com/DataEraserC/ChatChatBridge/blob/main/deploy/bootstrap.example.toml)。`[permission]` 是权限信任根：

- `mode = "wide"`：审批人只需与被审批动作来自同一发送者（测试/单用户）。
- `mode = "strict"`：审批人必须来自 `admins`，可用 `strict.allowlist` 只放行必要权限字符（例如 `["s"]`，需要历史查询时再加 `"r"`）。正式环境推荐。
- `mode = "plugin"`：需要 `authority` 指向 `[[plugins]]` 中声明了 `permission` 能力的插件；官方权限插件为 `ccb-plugin-official-permission`（见 [官方权限插件](../plugin-developers/official-permission.md)）。插件不可用时回落到 `strict` 并使 pending 审批失效（fail closed）。

`admins` 元素为 `{ room_id = "...", sender_id = "..." }`。注意 ACP Agent 的 `permission = "allow"/"reject"` 只控制 Agent 内部工具确认，不改变 CCB 对 `ccb:*` 工具的权限判定。

## 5. 生产目录与 systemd

推荐目录：

- 配置：`~/.config/ccb/`（`700`），放 `gateway.toml`、`bootstrap.toml`（`600`）、可选 `config.key`（`600`）。
- 状态：`~/.local/state/ccb/`（`700`），放 `ccb.sqlite3`、ACP 会话库、OneBot 策略库和 Agent 工作目录。
- 构建：`cargo build --offline --release --workspace`，配置里的适配器路径指向 `target/release/` 的绝对路径。

systemd 用户服务示例（路径按实际替换）：

```ini
[Unit]
Description=CCB gateway
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
WorkingDirectory=/opt/ccb
ExecStart=/opt/ccb/ccb-gateway --config %h/.config/ccb/gateway.toml --bootstrap %h/.config/ccb/bootstrap.toml
Environment=CCB_CONFIG_KEY_FILE=%h/.config/ccb/config.key
UMask=0077
Restart=on-failure
RestartSec=3

[Install]
WantedBy=default.target
```

用户未保持登录时需 `loginctl enable-linger <user>`，或改用系统级 service。适配器是网关子进程，停止/重启网关会随 cgroup 一起退出；同一账号的 OneBot WebSocket 端口同一时间只能被一个网关进程占用。

备份示例（输出文件保持 `600`）：

```bash
sqlite3 ~/.local/state/ccb/ccb.sqlite3 ".backup /path/to/backup/ccb.sqlite3"
```

同时备份 `agent_sessions*.sqlite3`、`onebot.sqlite3`（如使用）、`gateway.toml` / `bootstrap.toml` / 密钥文件。