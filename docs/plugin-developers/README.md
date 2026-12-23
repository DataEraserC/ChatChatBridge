# 插件开发者文档

本目录面向**开发 CCB 外部插件进程**的开发者。插件以独立进程分发和运行，通过 stdio 行分隔 JSON 与 `ccb-gateway` 通信；新增或替换插件不需要修改、重新编译网关。

> 边界说明：这里只说明稳定的插件契约（`crates/ccb-proto/src/plugin.rs`、`plugin_wire.rs` 及宿主行为）。CCB 核心/网关/官方适配器的内部实现与各自数据库见 [CCB 开发者文档](../developers/README.md)；只部署官方适配器的用户见 [用户文档](../users/README.md)。

## 文档列表

1. [插件协议与 manifest](protocol.md)：`PLUGIN_WIRE_VERSION = 1`、手写握手、manifest 校验、请求/响应消息。
2. [能力与宿主语义](capabilities.md)：权限/审批、工具、指令三类能力，安全边界、错误与重启语义。
3. [官方权限插件](official-permission.md)：`ccb-plugin-official-permission` 的 `RoomMember` 状态、RBAC 判定、审批策略、CLI 控制面与失败语义。
4. [示例与测试](testing.md)：`ccb-plugin-fixture` 示例、最小插件实现步骤、接入配置与常见问题。
5. [内置外部系统插件](external-tools.md)：content-extractor（Agent 工具 + `/content` 指令）与 cua-sandbox（仅 Agent 工具面）的配置、工具与权限策略。

## 插件能做什么

当前宿主正式支持三类稳定能力（manifest 的 `capabilities`）：

| 能力 | 作用 | 宿主侧行为 |
| --- | --- | --- |
| `permission` | 接管权限判定、审批策略与批准人校验（`bootstrap.toml` 的 `permission.mode = "plugin"`） | `evaluate_permission` / `request_approval` / `validate_approver` 转发给插件 |
| `tool` | 注册工具到统一 Tool Registry 并执行 | 工具列表来自 manifest；`call_tool` 转发给插件 |
| `command` | 注册 `/指令` 拦截器 | manifest `commands` 声明 `pattern`/`handler`；命中后 `invoke_command` 转发给插件 |

`alert` 与 `config_page` 能力枚举已预留，但当前宿主没有实现对应请求/展示；不要依赖它们上线功能。

## 插件如何接入网关

插件在 `gateway.toml` 中通过 `[[plugins]]` 声明（用户或部署者配置）：

```toml
[[plugins]]
plugin_id = "demo.echo"
command = "/opt/ccb/ccb-plugin-demo"
args = ["--config", "/opt/ccb/demo-plugin.toml"]
startup_timeout_secs = 5
request_timeout_secs = 5
```

- `plugin_id` 必须与插件在 `manifest` 中声明的 `id` 完全一致且不能重复；
- 插件启动后的第一条有效输出必须是 `manifest`，版本号必须等于 `PLUGIN_WIRE_VERSION`；
- 权限权威、`admins`、`strict.allowlist` 和 `mode` 只可信地来自 `bootstrap.toml`，插件 manifest 不能自报权限权威；
- 宿主会监督插件进程：退出后按退避策略重启（初始 500ms，上限 10s）；重启后 manifest 校验不一致时关闭新进程并继续退避。

## 最小骨架（伪代码）

```mermaid
flowchart TD
    A[启动插件进程] --> B[向 stdout 写一行 manifest JSON 并 flush]
    B --> C[循环读取 stdin 每行 JSON]
    C --> D{请求类型}
    D -->|evaluate_permission| R1[写 evaluate_permission_result]
    D -->|request_approval| R2[写 request_approval_result]
    D -->|validate_approver| R3[写 validate_approver_result]
    D -->|call_tool| R4[写 call_tool_result]
    D -->|invoke_command| R5[写 invoke_command_result]
    D -->|shutdown| Z[退出进程]
    R1 --> C
    R2 --> C
    R3 --> C
    R4 --> C
    R5 --> C
```

日志写 stderr；stdout 只写协议 JSON，逐行 flush。

继续阅读 [协议细节](protocol.md)。