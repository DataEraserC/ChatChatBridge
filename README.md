# ChatChatBridge (CCB)

多聊天平台 × 多 Agent 的桥接进程。当前实现：

- `ccb-proto`：`Room` / `MergedRoom` / `Message` / `Delivery` / `Action` 等契约。
- `ccb-core`：房间、MergedRoom、去重与 outbox 投递（只发规范内容与逻辑来源）。
- `ccb-extension`：指令、工具注册、权限判定、审批、委托。
- `ccb-adapter-onebot`：OneBot 11 WebSocket 适配器（独立进程，走 `adapter_wire`）。
- `ccb-adapter-agent-acp`：通用 ACP Agent 适配器（独立进程，走 `adapter_wire`）与 MCP stdio 工具面。
- `ccb-adapter-fixture`：测试用外部适配器进程，验证 stdio 适配器协议与宿主。
- `ccb-plugin-fixture`：测试用外部插件进程，验证插件 stdio 协议与宿主。
- `ccb-gateway`：组合以上部分的网关进程。

## 构建与测试

```bash
cargo build --offline --workspace
cargo test --offline
```

## 运行

部署与配置说明见 [`docs/running.md`](docs/running.md)；
配置模板见 [`deploy/gateway.example.toml`](deploy/gateway.example.toml)、
[`deploy/agent-acp.example.toml`](deploy/agent-acp.example.toml) 与
[`deploy/bootstrap.example.toml`](deploy/bootstrap.example.toml)。

```bash
ccb-gateway --config <gateway.toml> --bootstrap <bootstrap.toml>
```
