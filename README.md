# ChatChatBridge (CCB)

多聊天平台 × 多 Agent 的桥接进程。当前实现：

- `ccb-proto`：`Room` / `MergedRoom` / `Message` / `Delivery` / `Action` 等契约，以及适配器/插件跨进程协议。
- `ccb-core`：房间、MergedRoom、去重与 outbox 投递（只发规范内容与逻辑来源）。
- `ccb-extension`：指令、工具注册、权限判定、审批、委托与外部插件宿主。
- `ccb-store`：SQLite 存储、配置变量加密与 `ccb-config`。
- `ccb-adapter-onebot`：官方 OneBot 11 适配器（独立进程，走 `adapter_wire`）。
- `ccb-adapter-discord`：官方 Discord 适配器（Webhook 出站 + Bot 入站）。
- `ccb-adapter-agent-acp`：官方通用 ACP Agent 适配器（独立进程，走 `adapter_wire`）与 MCP stdio 工具面。
- `ccb-adapter-fixture`：测试用外部适配器进程，验证 stdio 适配器协议与宿主。
- `ccb-plugin-fixture`：测试用外部插件进程，验证插件 stdio 协议与宿主。
- `ccb-gateway`：组合以上部分的网关进程。

## 文档入口（按受众分类）

在线文档：<https://DataEraserC.github.io/ChatChatBridge/>

CCB 文档按角色明确分成四类，请按你的身份选择：

| 文档分类 | 面向谁 | 入口 |
| --- | --- | --- |
| **用户文档** | 部署/运维 CCB、使用**官方适配器**（OneBot、Discord、ACP Agent）的人 | [`docs/users/README.md`](docs/users/README.md) |
| **适配器开发者文档** | 接入新聊天平台或 Agent、实现外部适配器进程的开发者 | [`docs/adapter-developers/README.md`](docs/adapter-developers/README.md) |
| **插件开发者文档** | 编写外部插件进程（权限/工具/指令）的开发者 | [`docs/plugin-developers/README.md`](docs/plugin-developers/README.md) |
| **CCB 开发者文档** | 修改 CCB 核心、网关或官方适配器的贡献者 | [`docs/developers/README.md`](docs/developers/README.md) |

完整分类说明见 [`docs/README.md`](docs/README.md)。用户文档只说明官方已实现适配器的受支持使用方式，不涉及内部 wire 协议、核心源码结构或自定义适配器/插件开发。

## 构建与测试

```bash
cargo build --offline --workspace
cargo test --offline --workspace
```

部署与配置模板见 [`deploy/`](deploy/)：

- [`deploy/gateway.example.toml`](deploy/gateway.example.toml)
- [`deploy/agent-acp.example.toml`](deploy/agent-acp.example.toml)
- [`deploy/bootstrap.example.toml`](deploy/bootstrap.example.toml)

## 运行

用户侧快速开始见 [`docs/users/getting-started.md`](docs/users/getting-started.md)：

```bash
ccb-gateway --config <gateway.toml> --bootstrap <bootstrap.toml>
```