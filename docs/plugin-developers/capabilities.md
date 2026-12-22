# 插件能力与宿主语义

本文说明三类稳定能力（`permission`、`tool`、`command`）在宿主侧的行为和安全边界，以及插件进程的失败/重启语义。

## 1. 权限与审批（`permission`）

- 权限配置信任根只来自 `bootstrap.toml` 的 `[permission]`：`mode`（`wide`/`strict`/`plugin`）、`authority`（插件 ID）、`fallback`（仅 `strict`）、`strict.allowlist`、`admins`。
- 当 `permission.mode = "plugin"` 时，宿主要求 `authority` 指向已配置且声明了 `permission` 能力的插件；启动时校验。
- 宿主把 `evaluate_permission`（工具调用权限判定）、`request_approval`（需要审批时的策略）、`validate_approver`（批准人实时校验）转发给该插件。

权限插件返回值：

- `Verdict`：只有 `"allow"` 或 `"deny"`，没有 abstain/reject 第三态。
- `ApprovalPolicy`：
  - `{"kind":"reject"}`：直接拒绝，不进入审批；
  - `{"kind":"auto_approve"}`：自动批准；
  - `{"kind":"pending","approver":{"room_id":"...","sender_id":"..."}}`：生成 pending 审批票据，等待该批准人（由 `validate_approver` 实时确认资格）。
- `validate_approver` 返回 `bool`：当前发送者是否有资格批准该 `Approval`。宿主仍会校验票据状态机（pending、TTL、原请求快照、一次性消费）。

失败与安全语义（fail-closed）：

- 权限插件崩溃、退出、请求超时或返回错误时，宿主判定回落 `fallback = "strict"`，并使所有 pending 审批失效（`Invalidated`）；不会放行请求。
- 宿主在运行期监听到权限插件不可用时，后续判定/审批请求显式报错，不静默成功。
- 插件无法自报 `mode`/`admins`/`allowlist`；manifest 只声明能力，权限权威由 `bootstrap.toml` 决定。
- 插件在 `request_approval` 中返回的 `approver` 必须符合宿主信任模型；批准人资格校验与票据状态机不可由插件绕过。

## 2. 工具（`tool`）

- manifest 声明 `tool` 能力并列出 `ToolDescriptor`；宿主在校验 manifest 时检查每个工具（见 [protocol.md](protocol.md)），并登记进统一 Tool Registry。
- 调用时宿主向插件发送 `call_tool { request_id, action }`，插件返回 `call_tool_result { request_id, result: PluginResult<Value> }`。
- 工具权限判定与审计仍由宿主/权限插件走统一流程；`permission_chars`、`class_a_f`、`layer` 等描述符字段影响权限判定和注册分层。
- 工具名与层约束：
  - 中立层 `neutral`：`ccb:<verb>`（不能是 `ccb:su`）；
  - 中立高危 `neutral_high_risk`：仅 `ccb:su`；
  - 改良层 `curated`：`<adapter>:<verb>` 且前缀不是 `ccb`；
  - raw 层 `raw`：`<adapter>:raw` 且前缀不是 `ccb`。
  插件通常使用自己的非 `ccb` 前缀（例如 `demo:echo`）并声明 `layer = "curated"`；不要试图占用 `ccb:*` 命名空间。
- `action.args` 是调用参数 JSON；`action.action_type` 是工具名；插件应校验参数并返回结构化 JSON 或错误。

## 3. 指令拦截（`command`）

- manifest 声明 `command` 能力并列出 `commands: [{pattern, handler, description?}]`。`pattern` 是精确指令名（不带 `/`、不含空白、不重复）；宿主把各插件指令注册进 `CommandEngine`，重复指令名会导致启动失败。
- 收到形如 `/pattern args...` 的 canonical 消息时（包括人类入站消息和 Agent 通过 `ccb:send` 生成的消息，二者对已注册指令执行一次同一路径并公开回复），宿主发送 `invoke_command { request_id, invocation }`：
  - `invocation.handler`：manifest 中对应该 pattern 的 handler；
  - `invocation.command`：指令名；
  - `invocation.raw_args`：原始参数字符串；
  - `invocation.message`：完整规范消息；
  - `invocation.sender`：发送者 `SenderRef`；
  - `invocation.approvals`：当前宿主审批快照。
- 插件可返回：
  - `handled + action`：`reply`（宿主发布公开回复，`speaker` + 规范 `content`）、`approve`/`reject`（宿主校验并推进审批状态机）；
  - `not_handled`：指令失败而不是静默吞掉；
  - `error { code, message }`：显式错误。
- 插件只返回动作意图；`Reply` 发布、审批票据校验、TTL、快照匹配与一次性消费都由宿主/core 执行。
- 指令插件启动失败/崩溃时，网关按插件错误处理并退避重启；对应指令在不可用期间显式失败。

## 4. `alert` / `config_page`（预留，未实现）

`PluginCapability` 枚举中包含 `Alert` 与 `ConfigPage`，但当前宿主没有实现对应的展示或请求协议；manifest 不要依赖这两项提供服务。等协议正式加入并通过测试后再作为稳定能力使用。

## 5. 进程生命周期、超时与重启

- 启动超时默认 5s（`[[plugins]] startup_timeout_secs`），单请求超时默认 5s（`request_timeout_secs`），由 `gateway.toml` 配置。
- 请求超时或协议错误会终止当前插件进程并返回错误；插件被宿主的监督器按退避策略重启（初始 500ms，每次失败翻倍，上限 10s；成功后重置）。
- 重启后插件必须重新发送 manifest；宿主校验其 `id` 与能力声明与首次一致（包括工具/指令集合等 manifest 内容），不一致则关闭新进程并继续退避。
- 重启窗口内依赖该插件的能力不可用：权限判定走 fallback fail-closed；工具/指令调用显式报错。宿主不做健康检查请求，也不支持无重启热替换插件代码。
- 多个插件可以同时配置，但 `plugin_id` 不能重复；一个插件 manifest 不能注册与已装载指令重复的 pattern。

## 6. 安全清单

1. 不依赖 manifest 自报权限；权限权威/管理员只在 `bootstrap.toml`。
2. stdout 只写协议 JSON；日志写 stderr，不带真实 token/用户隐私。
3. 对 `action.args`、`raw_args`、消息内容做输入校验和长度限制；不要执行任意 shell。
4. 权限插件失败时不要返回 `allow` 兜底；返回错误让宿主 fail-closed。
5. 插件进程长期运行时按行处理输入，避免阻塞 stdin；对 `shutdown` 立即有序退出。
6. 不要把审批通过当作已执行：审批动作仍需宿主状态机校验，插件只返回意图。