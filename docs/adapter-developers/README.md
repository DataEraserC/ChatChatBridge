# 适配器开发者文档

本目录面向**开发 CCB 外部适配器进程**的开发者。适配器把第三方聊天平台或 Agent 接入 CCB，以独立子进程运行，通过 stdio 行分隔 JSON 与 `ccb-gateway` 通信；新增或替换适配器不需要修改、重新编译网关。

> 边界说明：这里只说明稳定的适配器契约（`crates/ccb-proto/src/adapter_wire.rs`、`port.rs`、`room.rs`、`profile.rs`、`content.rs` 及宿主行为）。只部署官方适配器的用户见 [用户文档](../users/README.md)；编写外部插件进程见 [插件开发者文档](../plugin-developers/README.md)；修改 CCB 核心、网关或官方适配器内部实现见 [CCB 开发者文档](../developers/README.md)。

## 文档列表

1. [适配器协议与生命周期](protocol.md)：`ADAPTER_WIRE_VERSION = 5`、注册、消息清单、入站/投递契约、配置热更新与进程监督。
2. [规范内容与平台渲染](rendering.md)：来源归属、规范内容段、跨平台引用解析、图片/文件/头像与降级策略。
3. [示例、测试与接入](testing.md)：`ccb-adapter-fixture` 参考实现、最小适配器步骤、网关配置、测试方法与检查清单。

## 适配器在 CCB 中的位置

```mermaid
flowchart LR
    P[聊天平台 / Agent] <--> A[适配器子进程]
    A <-->|stdio JSON: adapter_wire| G[ccb-gateway]
    G --> C[ccb-core]
    G --> X[ccb-extension]
    G --> S[ccb-store]
```

适配器只做平台翻译：

- **入站**：把平台事件转成 `InboundEnvelope`，通过 `ingest` 上报；重复投递、命令识别、MergedRoom 投影和广播全部由网关/core 处理。
- **出站**：接收 `DeliverRequest`，把 `content` 渲染成平台消息并返回 `DeliverOutcome`；跨平台引用已由 core 解析成目标房间原生消息 ID，适配器不需要知道来源平台。
- **平台差异**：分条/合并、spoiler、引用块、文件上传方式等展示差异留在适配器内部；适配器之间互不感知，也不直接通信。

## 适配器与插件的区别

| 维度 | 外部适配器 | 外部插件 |
| --- | --- | --- |
| 解决的问题 | 接入新的聊天平台或 Agent | 增加权限判定、工具或 `/指令` 拦截能力 |
| 与网关的连接 | 入站消息、出站投递、房间/发送者资料、配置重载 | 权限判定/审批、工具调用、指令拦截 |
| 配置声明 | `gateway.toml` 的 `[[adapters]]` + 连接/房间配置 | `gateway.toml` 的 `[[plugins]]` + `bootstrap.toml` 权限配置 |
| 稳定契约 | `ccb_proto::adapter_wire`、`port`、`content`、`profile` | `ccb_proto::plugin`、`plugin_wire` |

如果只是想在消息进入房间前后增加业务逻辑，优先写插件；需要支持新的平台或 Agent 才写适配器。

## 最小实现路径

1. 进程启动后向 stdout 输出一行 `register` JSON 并 flush，声明 `version`、`adapter_id`、房间和 sender 绑定。
2. 循环按行读取 stdin；处理 `deliver`、`ingest_result`、`reload_config`、`avatar_blob`、`shutdown` 等消息，并用相同 `request_id` 回复结果。
3. 把平台事件转换为规范内容，调用 `ingest`；收到 `deliver` 时按 [规范内容与平台渲染](rendering.md) 发送并返回 `DeliverOutcome`。
4. 日志只写 stderr，stdout 只写协议 JSON。

继续阅读 [适配器协议与生命周期](protocol.md)。