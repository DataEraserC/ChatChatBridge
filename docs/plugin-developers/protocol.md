# 插件协议与 manifest

插件协议类型定义在 `crates/ccb-proto/src/plugin.rs` 与 `plugin_wire.rs`：

- `PLUGIN_WIRE_VERSION = 1`
- 传输：stdio 行分隔 JSON；每行一个完整 JSON 对象；stdout 只用于协议消息，日志/调试信息写 stderr
- 所有枚举带 `deny_unknown_fields` 语义：未知字段/拼错字段会解析失败

## 1. 启动握手

插件进程启动后的**第一条有效消息**必须是 manifest：

```json
{
  "type": "manifest",
  "version": 1,
  "manifest": {
    "id": "demo.echo",
    "name": "Demo Echo Plugin",
    "version": "0.1.0",
    "capabilities": ["tool", "command"],
    "transport": "stdio_json",
    "tools": [
      {
        "name": "demo:echo",
        "plugin_id": "demo.echo",
        "layer": "curated",
        "class_a_f": "A",
        "permission_chars": [],
        "input_schema": {"type": "object"},
        "execution": {"kind": "plugin"}
      }
    ],
    "commands": [
      {"pattern": "echo", "handler": "echo", "description": "echo raw args"}
    ],
    "config_schema": null
  }
}
```

宿主校验（`PluginManifest::validate` 及宿主启动逻辑）：

- `version == PLUGIN_WIRE_VERSION`；manifest 的 `id` 必须等于 `[[plugins]] plugin_id`；
- `id` / `name` / `version` 非空；
- `capabilities` 非空；声明 `tool` 时 `tools` 必须非空，列出 `tools` 时必须声明 `tool`；声明 `command` 时 `commands` 必须非空，列出 `commands` 时必须声明 `command`；
- 每个工具必须满足 `ToolDescriptor::validate`：`name` 形如 `<prefix>:<verb>`，`prefix` 非空、`verb` 非空且不含 `:`；`Neutral` 层要求 `prefix == "ccb"` 且不是 `ccb:su`，`NeutralHighRisk` 仅 `ccb:su`，`Curated` 要求 `prefix != "ccb"`，`Raw` 要求 `prefix != "ccb"` 且 `verb == "raw"`；`tool.plugin_id` 必须等于 manifest `id`；
- `commands[].pattern` 是精确指令名：非空、不含 `/`、不含空白；同一 manifest 内不能重复；`handler` 非空；
- `PluginTransport` 支持 `stdio_json`（默认）与 `native`（可信原生层占位/预留，普通插件用 `stdio_json`）。

`config_schema` 当前为可选透传字段（JSON Schema 形状），宿主暂不执行配置页渲染或自动校验，但不要依赖其侧效果。

## 2. Host → Plugin 请求

所有请求带递增 `request_id: u64`，插件必须原样回传对应的 `*_result`。宿主串行等待当前请求结果，超时/退出会终止或判定插件错误。常见形状：

### 2.1 权限判定

```json
{
  "type": "evaluate_permission",
  "request_id": 1,
  "request": {
    "id": "req-1",
    "action_id": "act-1",
    "requester": {"room_id": "qq:group/demo", "sender_id": "alice"},
    "effective_sender": {"room_id": "qq:group/demo", "sender_id": "alice"},
    "source_room_id": "qq:group/demo",
    "tool": "ccb:send",
    "args": {"content": {"text": "hi"}},
    "class_a_f": "B",
    "permission_chars": ["s"],
    "actor_merged_room_id": "prod-verify",
    "targets": [{"kind": "merged_room", "id": "prod-verify"}],
    "bootstrap_admin": false
  }
}
```

协议版本为 `2`。`actor_merged_room_id`、`targets`、`bootstrap_admin` 均由宿主计算填充；`bootstrap_admin` 是只读事实，官方权限插件忽略它，第三方插件可按需使用。

`request_approval` 携带同一个 `PermissionRequest` 形状，只是 `type` 不同：

```json
{"type": "request_approval", "request_id": 2, "request": { ...PermissionRequest... }}
```

`validate_approver` 用于宿主实时校验某发送者是否是某个审批的合格批准人：

```json
{
  "type": "validate_approver",
  "request_id": 3,
  "approval": { ...Approval... },
  "approver": {"room_id": "qq:group/demo", "sender_id": "admin"}
}
```

### 2.2 工具调用

```json
{
  "type": "call_tool",
  "request_id": 4,
  "action": {
    "id": "act-echo",
    "action_type": "demo:echo",
    "source_room_id": "qq:group/demo",
    "sender": {"room_id": "qq:group/demo", "sender_id": "alice"},
    "effective_sender": {"room_id": "qq:group/demo", "sender_id": "alice"},
    "target_kind": "room",
    "target_id": "qq:group/demo",
    "args": {"text": "hello"},
    "permission_chars": [],
    "status": "pending"
  }
}
```

### 2.3 指令拦截

```json
{
  "type": "invoke_command",
  "request_id": 5,
  "invocation": {
    "handler": "echo",
    "command": "echo",
    "raw_args": "hello world",
    "message": { ...Message... },
    "sender": {"room_id": "qq:group/demo", "sender_id": "alice"},
    "approvals": []
  }
}
```

`approvals` 是当前宿主审批快照（批准人资格由插件实时判断，状态机校验仍回到宿主）。

### 2.4 关闭

```json
{"type": "shutdown"}
```

插件应尽快退出；宿主会等待短暂宽限后终止进程。

## 3. Plugin → Host 响应

通用结果包装 `PluginResult<T>`：

```json
{"status": "ok", "value": <T>}
{"status": "err", "error": "可读错误信息"}
```

| 请求 | 响应 `type` | `result` 内容 |
| --- | --- | --- |
| `evaluate_permission` | `evaluate_permission_result` | `PluginResult<Verdict>`；`Verdict` 为 `"allow"` 或 `"deny"` |
| `request_approval` | `request_approval_result` | `PluginResult<ApprovalPolicy>`：`{"kind":"reject"}` / `{"kind":"auto_approve"}` / `{"kind":"pending","approver":SenderRef}` |
| `validate_approver` | `validate_approver_result` | `PluginResult<bool>` |
| `call_tool` | `call_tool_result` | `PluginResult<Value>`（工具返回值 JSON） |
| `invoke_command` | `invoke_command_result` | `PluginCommandResult`（不是 PluginResult，见下） |

示例：

```json
{"type": "evaluate_permission_result", "request_id": 1, "result": {"status": "ok", "value": "allow"}}
{"type": "request_approval_result", "request_id": 2, "result": {"status": "ok", "value": {"kind": "pending", "approver": {"room_id": "qq:group/demo", "sender_id": "admin"}}}}
{"type": "validate_approver_result", "request_id": 3, "result": {"status": "ok", "value": true}}
{"type": "call_tool_result", "request_id": 4, "result": {"status": "ok", "value": {"echo": "hello"}}}
```

指令结果 `PluginCommandResult` 直接按 `status` 分派：

```json
{"status": "handled", "action": {"kind": "reply", "speaker": "tool:demo", "content": {"text": "echo:hello world"}}}
```

```json
{"status": "handled", "action": {"kind": "approve", "handle": "<ticket-or-approval-id>"}}
```

```json
{"status": "handled", "action": {"kind": "reject", "handle": "<ticket-or-approval-id>", "reason": "rejected by admin"}}
```

```json
{"status": "not_handled"}
```

```json
{"status": "error", "code": "invalid_argument", "message": "requires a ticket id"}
```

`CommandAction` 只有三种动作：`reply` / `approve` / `reject`。插件返回 `approve` / `reject` 只是意图，宿主仍校验 pending/TTL/原请求快照/一次性消费；插件无法绕过审批状态机。`not_handled` 会让指令失败而不是静默吞掉。

## 4. 协议约束速查

- 每个请求必须用相同 `request_id` 回应；不要发送未请求的消息或复用旧 id。
- stdout 必须逐行 flush；不要输出多行美化 JSON 或非协议文本。
- 错误响应使用 `{"status":"err","error":"..."}` 或指令的 `{"status":"error","code":...,"message":...}`；不要把可恢复错误伪装成 `ok`。
- 超时、进程退出、协议解析失败由宿主处理：插件被判失败并按退避策略重启；重启后的 manifest 必须与首次一致。