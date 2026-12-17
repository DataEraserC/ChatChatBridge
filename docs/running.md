# 部署与运行

本文说明如何把 `ccb-gateway` 接到真实 OneBot 平台账号与 ACP Agent 上。
示例配置里的 `<...>` 全部是占位符；真实 token 只放在本机配置文件中，权限设为 `600`，
不要提交进仓库。

## 组成与链路

一个网关进程包含三部分：

1. **OneBot 11 适配器进程**：网关通过 `[[adapters]]` 拉起独立的
   `ccb-adapter-onebot` 子进程，它用桥接账号连接 OneBot WebSocket 服务，
   收群聊/私聊事件，并通过同一连接发送 `send_group_msg` / `send_private_msg`。
   房间 ID 形如 `<account>:group/<群号>` 或 `<account>:private/<用户号>`；
   `account` 与 `adapter_id` 默认都是 `qq`。
2. **ACP Agent 适配器**：按 `[[agents]]` 启动 ACP Agent 子进程
   （当前仍由网关内嵌实现，后续迁到独立进程）
   （JSON-RPC 2.0 over stdio，`protocolVersion = 1`），
   在 `session/new` 时把本地 MCP 工具面注入给 Agent，并向其推送房间投递。
3. **MCP 回连入口**：网关在 `127.0.0.1` 监听一个临时端口，生成一次性随机 token，
   通过环境变量 `CCB_MCP_ENDPOINT` / `CCB_MCP_TOKEN` /
   `CCB_AGENT_ROOM_ID` / `CCB_AGENT_SENDER_ID` 注入每个 Agent 会话的 MCP 配置。
   Agent 通过 `ccb-mcp-stdio` 调 `tools/list`、`tools/call`，
   网关按配置的 Agent 身份校验后执行 `ccb:*` 工具并返回结果。

`core` 不知道平台类型：OneBot 事件先转成规范入站消息，再进入房间/去重/指令/MergedRoom
路由；Agent 调用工具的结果也走同一套 Action / outbox。

核心状态（房间、消息、投影、投递）持久化在 `database_path` 指向的 SQLite 数据库里，
默认 `state/ccb.sqlite3`；ACP 会话映射与选项由 agent 适配器持久化在独立的
`agent_sessions_path`，默认 `state/agent_sessions.sqlite3`。两个库物理分离、各自维护
schema，目录不存在时启动会自动创建。

## 准备 OneBot 账号

在 OneBot 实现（如 SnowLuma）里准备两个账号时，推荐分工：

- **桥接账号**：`ccb-adapter-onebot` 以它连接 OneBot WebSocket；它负责接收群消息，
  并在投递时以它的身份向群发送消息。`[[adapters]]` 中传给 `ccb-adapter-onebot` 的
  `--account`、`--url` 与 `CCB_ONEBOT_TOKEN` 要对应这个账号。
- **测试发送账号**（可选）：用于模拟另一个群成员发消息，可走该账号的 HTTP API 发送。

同一账号的 OneBot WebSocket 会话同时只给一个网关进程使用；重启前先停掉旧进程，
否则会出现重复连接/鉴权失败。桥接账号需要已经被拉进目标群。

## 配置 `gateway.toml`

模板见 [`deploy/gateway.example.toml`](../deploy/gateway.example.toml)。字段说明：

| 字段 | 说明 |
| --- | --- |
| `bridge_id` | 网桥标识，默认 `bridge-1` |
| `poll_interval_ms` | 主循环轮询间隔，默认 `50` |
| `flush_interval_ms` | outbox 定时 flush 间隔，默认 `1000` |
| `database_path` | CCB 核心状态 SQLite 路径，默认 `state/ccb.sqlite3` |
| `agent_sessions_path` | ACP 适配器会话映射与选项 SQLite 路径，默认 `state/agent_sessions.sqlite3` |
| `mcp_listen` | MCP 回连监听地址，默认 `127.0.0.1:0`（临时端口） |
| `mcp_command` | 注入给 Agent 的 `ccb-mcp-stdio` 可执行文件路径；缺省时在网关二进制同目录或上一层目录查找 |
| `[[rooms]]` | 平台房间登记：`id`（如 `qq:group/<group-id>`）、`adapter_id`（与适配器进程的 `adapter_id` 一致）、可选 `capabilities` |
| `[[merged_rooms]]` | 广播域：`id` 与成员房间列表 `rooms`；成员可以混平台房间与 Agent 房间 |
| `[[adapters]]` | 外部适配器子进程：`adapter_id`、`command`、可选 `args`、`env`、`cwd`、`startup_timeout_secs`（默认 5）、`deliver_timeout_secs`（默认 10） |
| `[[agents]]` | 一个 ACP Agent（当前内嵌实现）：`adapter_id`、`room_id`、`sender_id`、`argv`、可选 `cwd`、`env`、`permission`（`allow`/`reject`）、初始化/会话/提示超时秒数；ACP 会话选项在数据库中配置 |

### 外部适配器进程

`[[adapters]]` 用于启动独立进程形式的适配器，协议为 stdio 行分隔 JSON（`ccb_proto::adapter_wire`）：
进程启动后的第一条有效消息必须是 `register`（带协议版本号、`adapter_id` 与房间清单），之后通过
`ingest` 上报入站消息、接收 `deliver` 请求并返回 `DeliverResult`。适配器进程自行负责平台连接、
房间标识与自有状态存储；网关只按 `adapter_id` 路由投递，不依赖具体适配器实现。

OneBot 适配器已经以独立进程提供：`ccb-adapter-onebot`。它接受
`--adapter-id <id>`、`--account <account>`、`--url <ws-url>`、`--rooms <room1,room2>`、
`--send-timeout-ms <ms>`，令牌通过环境变量 `CCB_ONEBOT_TOKEN` 传入（不要把真实 token 写进仓库）。
它注册的房间必须使用 `<account>:` 前缀，例如 `qq:group/<group-id>`。

当前 `[[agents]]` 仍走网关内的现有实现；后续会把 ACP Agent 适配器也迁到独立进程。
`[[adapters]]` 声明的 `adapter_id` 不能与其它适配器或 `[[agents]]` 冲突；注册的房间在
`[[merged_rooms]]` 链接前登记。

注意：

- Agent 的 `room_id` 会自动登记成房间，`adapter_id` 不能与该房间已登记的其他适配器冲突。
- `[[merged_rooms]]` 引用的房间必须先登记，否则启动失败。
- Agent 的 `argv` 必须启动支持 ACP `protocolVersion = 1` 的子进程。
  例如可用的 ACP 启动方式之一是 `multi-instance doubao-cli 1 ... acp serve`
  （具体实例名与参数按本机 ACP 配置填写）。
- 工具调用中 `ccb:send` 的目标参数由网关从 MCP 参数中剥离成 Action 目标：
  `target_kind` 为 `merged_room` 或 `room`，`target_id` 为目标 ID，`content` 为消息内容。
- ACP 会话映射与选项由 agent 适配器保存在 `agent_sessions_path` 的
  `acp_agent_sessions` 表里，按虚拟房间 `room_id` 配置，不再写进 `gateway.toml`。
  该表列包括 `room_id`、`session_id`、
  `status`（`active`/`broken`）、`error`、`session_mode` 与 `config_options`（JSON）：
  - 首次投递且没有会话记录时，适配器调用 `session/new` 并把返回的 `sessionId` 写入记录；
    之后进程重启或重连时，若已有 `session_id`，适配器调用 `session/load` 续接同一会话。
  - 若 Agent 未声明 `agentCapabilities.loadSession = true`，或 `session/load` 返回明确 RPC
    错误（会话不存在/不可恢复），适配器会把记录标为 `broken` 并显式报错，保持原
    `session_id` 不再投递，不会静默新建会话。确认需要重开时，删除该 `room_id` 的记录后
    再投递，才会重新 `session/new`。
  - `session_mode` 可选，值必须是 Agent 声明的 mode（`modes.availableModes`；若服务端只提供
    `configOptions` 里的 mode 选择项，则按该项校验）。配置了错误或未声明的模式时会报错并
    断开该会话，不会悄悄回落到 Agent 默认模式。
  - `config_options` 是 JSON 对象，值为字符串（select）或布尔（boolean），用于覆盖 Agent
    返回的 `configOptions`。会话建立/恢复时网关会打印
    `acp session options: modes ...; config [...]`，列出服务端声明的全部选项及其
    `currentValue`；未在配置里覆盖的项保持服务端当前值。配置里出现的 key 必须被服务端声明，
    select 值必须在可选项内且类型匹配，否则报错并断开该会话；模型选择项（`model` 或
    category 为 `model`）会先于其它配置项应用，以兼容切换模型后重设依赖选项的 Agent。
    `session_mode` 与同一 mode 选择项的 `config_options` 冲突时也会报错。
  - 目前修改记录后，选项会在下一次新建或恢复会话时生效；当前网关还没有在线修改会话配置的
    控制接口，也尚未跟踪 Agent 运行中通过 `session/update` 推送的
    `current_mode_update` / `config_option_update` 来重设已配置选项。
- ACP 的 mode、`configOptions`、模型选择和 `permission` 只影响 Agent 自己的行为与内部工具；
  它们不改变 CCB 权限判定（Agent 通过 MCP 调 `ccb:*` 仍走 `bootstrap.toml` 配置的权限模式）。
  其中 `permission = "allow"` 会自动同意 Agent 发来的 `session/request_permission`，
  即自动放行 Agent 内部工具的确认请求；需要更保守时用 `session_mode` / `config_options`
  限制 Agent 能力，或设为 `permission = "reject"`。

## 配置 `bootstrap.toml`

模板见 [`deploy/bootstrap.example.toml`](../deploy/bootstrap.example.toml)。
`[permission]` 信任根：

- `mode = "wide"`：审批人只需与被审批动作来自同一 `SenderRef`（测试/单用户）。
- `mode = "strict"`：审批人来自 `admins` 列表，可配合 `strict.allowlist`。
- `mode = "plugin"`：需要 `authority` 指定权限插件；当前网关未加载官方权限插件，
  该模式下审批会失败关闭（fail closed），不要在 P5 之前依赖。

`admins` 的元素是 `{ room_id = "...", sender_id = "..." }`。

## 启动

```bash
cargo build --offline --workspace
./target/debug/ccb-gateway \
  --config /path/to/gateway.toml \
  --bootstrap /path/to/bootstrap.toml
```

启动日志应包含：

```text
ccb-gateway: started; mcp endpoint 127.0.0.1:<port>
ccb-adapter-onebot: connected to ws://127.0.0.1:<port>/
```

常驻运行请交给 systemd 等进程管理器，不要挂在临时终端会话里。

## 验证端到端链路

1. 用测试发送账号（或群成员）向目标群发送一条普通消息，内容要求 Agent 调用
   `ccb:send`，并给出 `target_kind = merged_room`、`target_id = <merged-room-id>`
   与目标文本。
2. 观察网关日志依次出现：

   ```text
   ccb-gateway: inbound adapter=qq room=qq:group/<group-id> sender=<sender-id>
   ccb-gateway: mcp call ccb:send from <agent-room-id>/<sender-id> ok=true
   ```

   若投递失败或结果未知，才会另外打印
   `ccb-gateway: flush sent=<n> failed=<n> unknown=<n> pending_retry=<n>`。

3. 用 OneBot HTTP API（如 `get_group_msg_history`）或群客户端确认桥接账号已发出目标消息。
4. 测试命令与审批时，可发送 `/approve <request-id>` 等指令；宽模式下必须有对应审批人。

仓库自带的无外部依赖端到端测试用假 OneBot WebSocket 与假 ACP Agent 覆盖同一条链路：

```bash
cargo test --offline -p ccb-gateway
```
