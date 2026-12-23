# 插件示例、测试与接入

## 1. 参考实现：`ccb-plugin-fixture`

仓库内置的测试插件 `crates/ccb-plugin-fixture/src/main.rs` 是完整协议示例，默认声明 `permission` + `tool` + `command` 三类能力：

- manifest `id` 默认 `official.permission`，测试可传 `--plugin-id` 覆盖；
- 工具 `fixture:echo`：收到 `call_tool` 时若 `action.action_type == "fixture:echo"`，原样返回 `action.args`；
- 指令：
  - `approve <ticket/approval/request id>`：检查 `invocation.sender == approval.approver`，返回 `handled + approve`；
  - `reject <ticket/approval/request id> [reason]`：返回 `handled + reject`；
  - `fixture-echo <args>`：返回 `handled + reply`，`content` 为 `{"text":"echo:<args>"}`；
- 权限行为可通过参数脚本化：`--deny-tools a,b`、`--approval-policy reject|auto|pending`、`--approver-room`、`--approver-sender`、`--fail-evaluate`；
- 还支持 `--wire-version`、`--omit-tools`、`--exit-once-after-ms`、`--change-manifest-on-restart` 等用于验证协议错误、重启和 manifest 漂移。

## 2. 最小实现步骤（任意语言）

1. 程序启动后向 stdout 写一行 manifest JSON（参考 [protocol.md](protocol.md) 示例），逐行 flush。
2. 循环读取 stdin 每一行，解析为请求对象；按 `request_id` 回复对应的 `*_result`。
3. 把日志写到 stderr，绝不污染 stdout。
4. 收到 `shutdown` 或 stdin EOF 时退出。
5. 对 `permission`：实现 `evaluate_permission`、`request_approval`、`validate_approver`。
6. 对 `tool`：实现 `call_tool`，按 `action.action_type` 分派。
7. 对 `command`：实现 `invoke_command`，按 `invocation.handler` 分派，返回 `handled`/`not_handled`/`error`。

## 3. 接入 `gateway.toml`

```toml
[[plugins]]
plugin_id = "demo.echo"
command = "/opt/ccb/ccb-plugin-demo"
args = ["--config", "/opt/ccb/demo-plugin.toml"]
startup_timeout_secs = 5
request_timeout_secs = 5
```

如果使用权限插件，还需要在 `bootstrap.toml` 中设置：

```toml
[permission]
mode = "plugin"
authority = "demo.echo"
fallback = "strict"
admins = [
  { room_id = "qq:group/<group-id>", sender_id = "admin" }
]
```

`plugin_id` 必须与 manifest `id` 一致；权限插件必须声明 `permission` 能力，否则网关启动失败。

## 4. 测试

仓库内插件宿主测试：

```bash
cargo test --offline -p ccb-plugin-fixture
cargo test --offline -p ccb-plugin-official-permission
cargo test --offline -p ccb-extension
cargo test --offline -p ccb-proto plugin
```

`crates/ccb-plugin-fixture/tests/plugin_host.rs` 覆盖：manifest/权限/工具/指令往返、协议版本不匹配、manifest id 不匹配、错误上报、重启退避、manifest 变化检测、权限插件失败回落等。你自己的插件建议至少覆盖：

- 启动握手与 manifest 校验（版本、id、能力与列表一致性、指令重复/非法 pattern）；
- 每个 `HostToPlugin` 请求的响应类型和 `request_id` 配对；
- stdout 无额外输出、异常输入不会崩溃挂死、未知请求/未知工具返回显式错误；
- 权限插件对 `deny/allow/pending/validate_approver` 的返回值与错误路径；
- 指令返回 `reply`/`approve`/`reject`/`not_handled`/`error`；
- 进程退出后宿主重启、manifest 不一致拒绝，以及插件不可用时的 fail-closed 行为。

## 5. 常见问题

- **启动报 protocol version mismatch**：manifest 的 `version` 必须是 `PLUGIN_WIRE_VERSION`（当前 1），不要用字符串或别版本号。
- **启动报 manifest id 不匹配**：manifest `id` 与 `gateway.toml` 的 `plugin_id` 必须完全相同。
- **启动报 tool/command 校验失败**：声明 `tool` 必须列工具；声明 `command` 必须列指令；工具名必须是 `<prefix>:<verb>` 且 `plugin_id` 与 manifest 一致；指令 `pattern` 不能含 `/` 或空白且不能重复。
- **宿主一直超时/重启**：检查是否在 stdout 打了日志、是否每行 flush、是否同步阻塞在读请求上，或渲染了多行 JSON。
- **权限请求被拒绝**：确认 `bootstrap.toml` `permission.mode = "plugin"` 且 `authority` 指向声明 `permission` 能力的插件；插件返回错误会触发 `strict` 回落并失效 pending 审批。
- **指令被声明了但发 `/xxx` 没反应**：确认 protocol 里 message 的指令格式和 pattern 精确匹配（不含 `/`），插件已成功装载，且没有其他插件注册同名 pattern。