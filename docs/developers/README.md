# CCB 开发者文档

本目录面向**修改 CCB 核心、网关或官方适配器内部实现**的贡献者。这里描述内部架构、存储契约和发布流程；实现外部适配器请看 [适配器开发者文档](../adapter-developers/README.md)，编写插件请看 [插件开发者文档](../plugin-developers/README.md)，只使用官方适配器的部署用户请看 [用户文档](../users/README.md)。

## 文档列表

1. [架构与消息模型](architecture.md)：进程组成、核心概念、入站/出站链路、规范内容模型、投递语义、头像与审批持久化。
2. [配置、数据库与热更新](config-and-storage.md)：`runtime_config`、`adapter_connections`/`adapter_rooms`、`config_vars` 加密、`managed`/`mutable` 同步、核心/适配器数据库划分、交付状态机。
3. [开发与发布流程](contributing.md)：构建测试、格式化、提交与发布、生产重启、维护文档约定。

外部适配器可实现的 `adapter_wire` 契约与内容渲染规范在 [适配器开发者文档](../adapter-developers/README.md) 中维护；本目录只说明受其约束的网关内部实现和官方适配器维护要点。

## 仓库布局

- `ccb-proto`：所有跨进程/跨 crate 契约（`Room`、`MergedRoom`、`Message`、`Delivery`、`Action`、`InboundEnvelope`、`DeliverRequest`、`adapter_wire`、`plugin`/`plugin_wire`、`content`、`permission`、`tool`、`profile` 等）。
- `ccb-core`：房间、MergedRoom 投影、去重、outbox 投递（只处理规范内容与逻辑来源，不依赖平台）。
- `ccb-extension`：指令引擎、工具注册、权限判定、审批状态机、委托、插件宿主与外部插件进程管理。
- `ccb-store`：SQLite 存储、配置变量读写/加密、`ccb-config` CLI。
- `ccb-adapter-onebot`：官方 OneBot 11 适配器（独立进程，走 `adapter_wire`）；含连接级 HTTP 文件中继。
- `ccb-adapter-discord`：官方 Discord 适配器（Webhook 出站 + Bot Gateway 入站 + 可选 R2 头像）。
- `ccb-adapter-agent-acp`：官方 ACP Agent 适配器（JSON-RPC over stdio + MCP stdio 工具面）。
- `ccb-adapter-fixture`：测试用外部适配器进程，验证 stdio 适配器协议与宿主。
- `ccb-plugin-fixture`：测试用外部插件进程，验证插件 stdio 协议与宿主。
- `ccb-gateway`：组合核心/扩展/存储与各适配器/插件子进程的网关进程。

## 相关文档

- 适配器协议 `adapter_wire`、规范内容渲染与测试约定在 [适配器开发者文档](../adapter-developers/README.md) 中维护；CCB 开发者修改 `ccb-proto::adapter_wire` / `port` / `content` 或宿主侧适配器进程行为时需同步更新该文档。
- 插件协议与 manifest 校验规则在 [插件开发者文档](../plugin-developers/protocol.md) 中维护；CCB 开发者修改 `ccb-proto::plugin` 或宿主行为时需同步更新该文档。
- 历史的逐条交付记录见 `docs/handoff.md` 与 `docs/plan/todo-ledger.md`（内部维护记录，不是面向用户的操作手册）。
- 用户文档只覆盖官方适配器的使用，不要把内部 wire 协议、数据库私表或未稳定实现细节写进 `docs/users/`。