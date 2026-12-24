# 官方 ACP Agent 适配器

`ccb-adapter-agent-acp` 是官方通用 ACP（Agent Client Protocol，JSON-RPC 2.0 over stdio，`protocolVersion = 1`）适配器，用于把 ACP Agent（例如 `doubao-acp-shared acp serve`）接入 CCB。适配器为每个 Agent 维护独立的连接、虚拟房间和会话数据库。

> 多个 ACP 连接共享同一 Doubao 账号/实例时，请使用 `doubao-acp-shared` 代替 `doubao` 作为 `argv` 的可执行文件。它会先分离启动共享的 `--type=service` 后端，避免某个连接重启或退出时把共享后端一起杀掉，影响其他 ACP 连接。

## 1. 网关托管配置

每个 ACP 适配器必须恰好有一条连接，并且恰好有一个绑定到该连接的房间：

```toml
[[rooms]]
id = "agent:doubao/room-1"
adapter_id = "doubao"

[[adapter_connections]]
id = "doubao-main"
adapter_id = "doubao"
settings = {
  argv = ["multi-instance", "doubao-cli", "1", "doubao-acp-shared", "acp", "serve", "--model", "person-deepseek-v4-1-flash-261017"],
  cwd = "/home/you/.local/state/ccb/workspace",
  permission = "allow",
  mcp_command = "/opt/ccb/ccb-mcp-stdio",
  session_db_path = "/home/you/.local/state/ccb/agent_sessions.sqlite3"
}

[[adapter_rooms]]
room_id = "agent:doubao/room-1"
adapter_id = "doubao"
connection_id = "doubao-main"
settings = { sender_id = "doubao", room_name = "豆包房间", sender_name = "豆包" }

[[adapters]]
adapter_id = "doubao"
command = "/opt/ccb/ccb-adapter-agent-acp"
startup_timeout_secs = 5
deliver_timeout_secs = 10
```

### 连接 `settings` 字段

| 字段 | 说明 |
| --- | --- |
| `argv` | 启动 ACP Agent 的命令与参数，例如 `["multi-instance", "doubao-cli", "1", "doubao-acp-shared", "acp", "serve"]`；可追加 Agent 支持的原生参数如 `--model` |
| `cwd` | 可选，Agent 工作目录 |
| `env` | 可选，传给 Agent 子进程的环境变量映射 |
| `permission` | `allow` 或 `reject`，自动同意或拒绝 ACP 的 `session/request_permission`（只影响 Agent 内部工具确认，不改变 CCB 对 `ccb:*` 的权限判定） |
| `mcp_command` | `ccb-mcp-stdio` 路径；缺省在适配器二进制同目录、上一层目录或 `PATH` 查找 |
| `session_db_path` | ACP 会话映射与选项 SQLite 路径，默认 `state/agent_sessions.sqlite3` |
| `initialize_timeout_secs` | 可选，ACP `initialize` 超时，默认 30s |
| `session_timeout_secs` | 可选，`session/new` / `load` / 选项设置超时，默认 120s |
| `prompt_timeout_secs` | 可选，`session/prompt` 超时，默认 300s |
| `control_socket` | 可选，在线控制 Unix socket 路径（启动时创建，权限 0600，退出清理） |

### 房间 `settings` 字段

| 字段 | 说明 |
| --- | --- |
| `sender_id` | 该 Agent 通过 MCP 调用工具时的发送者身份 |
| `room_name` | 可选，虚拟房间展示名；缺失时投递来源显示 `(room_id)` |
| `sender_name` | 可选，发送者展示名；缺失时显示 `(sender_id)` |
| `instructions` | 可选，提示词补充说明的文件路径数组。多个文件按配置顺序拼接（文件间插入空行），渲染到 `{{instructions_block}}`；不配置或空数组时为空。每次投递重新读取文件内容，修改路径映射会触发热重载；配置了文件但读取失败时渲染 prompt 失败。 |
| `prompt_file` | 可选，运行时读取的 prompt 模板路径（例如 `deploy/agent-prompt.md`）；每次投递重新读取，修改文案无需重启 |
| `prompt_blocks` | 可选，按名称配置的提示词块文件路径数组映射。每个值必须是非空文件路径数组（仅支持数组），按配置顺序拼接并在文件间插入空行；模板中使用 `{{block:<name>}}` 插入。未配置对应块时占位符渲染为空；配置了块但文件不存在或读取失败时渲染 prompt 失败。每次投递重新读取文件内容，修改文件无需重启；修改路径映射会触发热重载。适合按房间配置仅该房间需要的提示词片段，不应在适配器代码里按“测试/非测试”环境硬编码。 |
| `wake_condition` | 可选，唤醒条件，例如 `{ contains_any = ["doubao", "豆包"], wake_on_reply = true }`；命中关键词的投递唤醒 Agent。`wake_on_reply` 是可配置开关，默认 `true`：开启时回复本 Agent（`sender_id`）发出的消息，即使正文不含任何关键词也会直接唤醒；设为 `false` 则回复也必须命中关键词。其他不匹配的投递返回 `Skipped`，不创建会话、不调用 ACP，但消息仍保留在 MergedRoom 历史中 |
| `include_last_wake` | 可选布尔开关，默认 `true`。控制是否在 prompt 模板的 `{{last_wake}}` 位置注入“上次成功唤醒的消息 ID”和相关提示；设为 `false` 时该占位符渲染为空，也不会读取上次唤醒 ID。 |
| `batch_max_messages` | 可选整数，默认 `20`，必须 `>= 1`。ACP 适配器 worker 在上一轮 `session/prompt` 完成后，会一次性合并当前队列中连续的已入队投递，最多 N 条作为一次 ACP 轮次；设为 `1` 等价于关闭合并。合并只发生在已入队消息之间：有条件唤醒时未命中的 `Skipped` 消息不会入队，也不会被合并进 prompt。 |
| `room_avatar_url` | 可选，房间头像的 http(s) 公网地址；注册/热重载时作为 `RoomProfile.avatar` 的 `public_url` 表示上报，核心会按 URL 内容去重保存。省略时房间无头像。 |
| `sender_avatar_url` | 可选，Agent/发送者头像的 http(s) 公网地址；注册/热重载时作为 `SenderProfile.avatar` 的 `public_url` 表示上报，用于投递到支持发送者头像的平台（如 Discord Webhook）。省略时发送者无头像。 |

投递给 Agent 的文本（`{{delivery}}` / 内置格式）会在消息处于回复关系时附加 `（回复上下文：发送者: 被回复消息摘要）`，其中发送者身份来自 canonical 引用关系，即使目标房间没有平台原生引用也会保留。多条引用目标按顺序展示。

`prompt_file` 模板支持占位符：`{{agent_name}}`、`{{room_id}}`、`{{sender_id}}`、`{{room_display}}`、`{{merged_rooms}}`、`{{wake}}`、`{{last_wake}}`、`{{block:<name>}}`、`{{instructions_block}}`、`{{delivery}}`。未配置 `prompt_file` 时使用内置旧格式 `[房间/发送者] 内容`。默认模板见 `deploy/agent-prompt.md`。

`{{block:<name>}}` 会读取房间 `prompt_blocks.<name>` 配置的文件路径数组，按顺序拼接后插入；未配置该名称时渲染为空，不会报错。`instructions` 同样只接受文件路径数组。提示词文件缺失会导致本次 prompt 渲染报错，避免静默跳过已配置的策略片段。注意这是提示词约束，不是文件系统沙箱或权限隔离；真正的文件访问限制需要宿主/工具层执行。

`{{last_wake}}` 会告诉 Agent 该虚拟房间上次成功唤醒的消息 ID，并提醒它可按需调用 `ccb:query_messages` 查看当前 MergedRoom 的历史消息以获取部分上下文；适配器不会自动拉取或嵌入历史消息，也不维护已读/未读状态。上次唤醒 ID 只在 `session/prompt` 成功后更新，首次唤醒或上次提示失败时显示暂无记录；可通过 `include_last_wake = false` 完全关闭这项提示。

投递队列的合并行为：ACP worker 是单线程 FIFO，每当上一轮 `session/prompt` 结束后，会立即从队列中收集连续的待投递 `Deliver`，按最多 `batch_max_messages` 条合并成一次 prompt（按入队顺序编号展示各条消息）；如果队列不足或没有积压，则只处理当前一条。无论是无条件投递还是有条件唤醒，合并的都是实际进入队列的消息；有条件唤醒下被 `Skipped` 的消息不占队列、不进入合并 prompt。

> 未登记 `[[adapter_connections]]` 时，可用 `--config <agent-acp.toml>` 独立运行，模板见 [`deploy/agent-acp.example.toml`](https://github.com/DataEraserC/ChatChatBridge/blob/main/deploy/agent-acp.example.toml)。字段名与上面的 `settings` 基本一致，并额外提供 `adapter_id`、`room_id`、`sender_id` 等单连接 TOML 字段。

## 2. 会话、模型与持久化选项

ACP 会话映射与选项保存在 `session_db_path` 的 `acp_agent_sessions` 表（每个虚拟房间 `room_id` 一行），**不写在 `gateway.toml` 或 `agent-acp.toml` 中**；与 CCB 核心数据库物理分离。主要列：`room_id`、`session_id`、`status`（`active`/`broken`）、`error`、`session_mode`、`config_options`（JSON）。同一数据库的 `acp_agent_wake_state` 表按 `room_id` 保存 `last_wake_message_id`，用于在后续唤醒 prompt 中提示上次唤醒的消息 ID；该表独立于会话记录，重置 ACP 会话不会清除上次唤醒 ID。

### 设置模型

有两种方式，建议同时配置以保证新会话和已有会话一致：

1. **启动参数**：在连接 `settings.argv` 中给 ACP Agent 加原生参数。以 Doubao CLI 为例：

   ```toml
   argv = ["multi-instance", "doubao-cli", "1", "doubao-acp-shared", "acp", "serve", "--model", "person-deepseek-v4-1-flash-261017"]
   ```

   具体模型 ID 以 `doubao-acp-shared acp serve --help` / `doubao model list` 输出为准。

2. **持久化会话选项 `config_options`**：`session/load` 时会话可能恢复为原模型，仅改启动参数不足以改变已有会话。把期望配置写入对应会话库：

   ```sql
   -- 示例：先停网关或确认适配器空闲，再修改对应 session_db_path 的 SQLite
   UPDATE acp_agent_sessions
   SET config_options = '{"model":"person-deepseek-v4-1-flash-261017"}'
   WHERE room_id = 'agent:doubao/room-1';
   ```

   也可以配置 `control_socket` 后通过在线控制命令修改（见下节）。`config_options` 的值类型为字符串（select）或布尔（boolean）；key 必须是 Agent 声明的选项，select 值必须在可选项内。模型选择项（`model` 或 category 为 `model`）会先于其它选项应用。

### 会话生命周期

- 首次投递没有会话记录时调用 `session/new` 并把返回的 `sessionId` 写入记录；之后进程重启/重连时用 `session/load` 续接同一会话。
- `session/prompt` 前若检测到 ACP 连接已关闭（例如 Agent 空闲退出），适配器丢弃旧连接、重新初始化并 `session/load` 后重试该次 prompt；收到 `connection closed` 时同样重连重试一次，仍失败才把投递标为失败。
- 若 Agent 未声明 `loadSession = true` 或 `session/load` 返回会话不存在/不可恢复，适配器把记录标为 `broken` 并保持原 `session_id`，不会静默新建会话。确认需要重开时，删除该 `room_id` 的记录后再投递才会重新 `session/new`。
- `session_mode` 必须是 Agent 声明的 mode；配置错误会报错并断开该会话，不会静默回退默认模式。
- 适配器跟踪 Agent 的 `current_mode_update` / `config_option_update`，若与持久化期望配置不一致会自动重设；失败则断开当前连接，下次投递重连后重试应用。
- 会话选项日志示例：`acp session options: modes ...; config [...]`；修改/应用时可能看到 `acp session config model=...`。

## 3. 在线控制 socket

配置 `control_socket` 后，适配器用同一个 worker 串行处理 Unix socket 请求（每行一个 JSON），也可以用适配器二进制发请求：

```bash
./target/release/ccb-adapter-agent-acp --control /path/to/control.sock '{"command":"get"}'
./target/release/ccb-adapter-agent-acp --control /path/to/control.sock '{"command":"set_mode","mode":"plan"}'
./target/release/ccb-adapter-agent-acp --control /path/to/control.sock '{"command":"set_config","id":"model","value":"person-deepseek-v4-1-flash-261017"}'
./target/release/ccb-adapter-agent-acp --control /path/to/control.sock '{"command":"set_config","id":"trace","value":true}'
```

- 请求排在当前 `session/prompt` 回合之后，不中断进行中的回合；成功返回 `{"ok":true,"state":...}`，失败返回 `{"ok":false,"error":"..."}`。
- `get` 不会为尚无会话的房间新建 ACP 会话；`set_mode` / `set_config` 会在需要时建立会话，先按服务端声明校验并在线应用，成功后才写回 SQLite。
- `state` 同时列出持久化的期望配置（`session_mode` / `config_options`）和当前会话实时状态（`modes` / `current_config_options`）。

## 4. Agent 工具与消息

- `ccb:send` 只接收 `content`（规范消息内容），不暴露目标参数：网关以调用者绑定的 `room_id` 为源房间，按所属全部 MergedRoom 投影到集合历史，并投递给成员房间并集（排除源房间自身）。
- `ccb:query_messages` 可按 MergedRoom 查询历史消息（支持过滤、分页、是否包含投递状态）；权限字符为 `r`，`strict` 模式需在 `strict.allowlist` 放行。
- 工具调用只允许适配器注册的 `(room_id, sender_id)` 绑定；绑定到未注册房间、空 sender 或重复绑定会导致网关启动失败。
- Agent 投递正文由 `render_text` 生成：图片以 `[图片: url]` 告知 Agent，文件以 `[文件: 名称 来源]` 告知 Agent；Agent 不能只把本地路径当文本发送，需要通过 `ccb:send` 的规范内容段表达附件。

## 5. 常见问题

- **启动失败：未找到 ACP Agent**：检查 `argv[0]` 与 PATH/cwd，确认 `ccb-mcp-stdio` 路径存在且可执行。
- **模型没有切换**：确认不仅改了 `argv --model`，也对已有会话更新了 `config_options` 或通过控制 socket 执行 `set_config`；检查日志是否出现 `acp session config model=...`。
- **会话 `broken`**：原会话无法 `session/load`；备份后删除该房间记录（或对应 SQLite 中该行）再投递以新建会话。
- **Agent 不响应群消息**：检查房间 `wake_condition` 的关键词是否匹配消息文本，或（当 `wake_on_reply = true` 时）是否直接回复了该 Agent 之前发送的消息；确认 MergedRoom 是否包含 Agent 房间，以及 `prompt_timeout_secs` 是否足够长。若回复的是其他发送者的消息且正文不含关键词，或关闭了 `wake_on_reply` 且回复正文不含关键词，该投递按唤醒条件仍会被跳过。
- **`permission = "allow"` 风险**：它只自动同意 Agent 内部工具确认；CCB 工具权限仍由 `bootstrap.toml` 决定。需要更保守时用 `session_mode` / `config_options` 限制 Agent 能力或设为 `reject`。