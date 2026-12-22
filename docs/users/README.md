# 用户文档：使用官方适配器部署 CCB

本目录面向**部署、配置和运维 CCB 的用户**，重点覆盖 CCB 官方随仓库提供的适配器和推荐部署姿势：

- **OneBot 11 适配器**：`ccb-adapter-onebot`
- **Discord 适配器**：`ccb-adapter-discord`
- **ACP Agent 适配器**：`ccb-adapter-agent-acp`（例如接入 `doubao acp serve`）

> 边界说明：这里只说明**官方已实现适配器的使用方法**，包括配置字段、进程参数、会话控制、文件中继、备份和排查。自定义适配器协议、插件协议、核心源码结构和内部数据库 schema 分别见 [适配器开发者文档](../adapter-developers/README.md)、[插件开发者文档](../plugin-developers/README.md) 和 [CCB 开发者文档](../developers/README.md)。本文档不要求也不建议普通用户自行实现适配器 wire 协议。

## 推荐阅读顺序

1. [快速开始](getting-started.md)：构建产物、目录约定、最小配置、启动和第一次验证。
2. [配置与密钥](configuration.md)：`gateway.toml` / `bootstrap.toml`、`managed` vs `mutable`、`config_vars` 和加密引用、权限模式、systemd。
3. 官方适配器：
   - [OneBot 11 适配器](official-adapters/onebot.md)：SnowLuma / 容器文件转发 / 多账号连接 / 投递策略。
   - [Discord 适配器](official-adapters/discord.md)：Webhook 出站、Bot 入站、附件和头像 R2。
   - [ACP Agent 适配器](official-adapters/acp-agent.md)：Doubao 等 ACP Agent、模型和会话配置、唤醒条件、控制 socket。
4. [运行、验证与排查](operations.md)：热更新、日志检查、端到端验证、备份和安全注意事项。

## 官方支持范围

- 官方适配器由仓库内对应 crate 提供，配置示例见 `deploy/` 目录；用户只需写配置和运行 `ccb-gateway`。
- 适配器热更新、重启和错误处理由网关托管；如果需要增加新平台，请转到 [适配器开发者文档](../adapter-developers/README.md)；如果需要增加插件能力，请转到 [插件开发者文档](../plugin-developers/README.md)。
- 任何真实凭证都不要提交到仓库、贴到公开渠道或写进日志；使用 `config_vars` + `${var:name}` 或权限 `600` 的本地配置文件。