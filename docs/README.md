# CCB 文档中心

在线文档（GitHub Pages，VitePress + Mermaid）：<https://DataEraserC.github.io/ChatChatBridge/>

CCB（ChatChatBridge）的文档按**受众和维护边界**分为四类。请先确认你要找的内容属于哪一类，不要把不同角色的文档混用：

| 分类 | 面向谁 | 回答什么问题 | 不包含 |
| --- | --- | --- | --- |
| [用户文档](users/README.md) | 部署和使用 CCB 的人 | 如何配置、运行、备份和排查**官方适配器**（OneBot、Discord、ACP Agent） | 适配器/插件 wire 协议、核心源码结构、自定义适配器开发 |
| [适配器开发者文档](adapter-developers/README.md) | 实现外部适配器进程的开发者 | `adapter_wire` 协议、注册/入站/投递/热更新、规范内容渲染、媒体与测试方式 | 核心/网关内部实现、官方适配器专属实现细节 |
| [插件开发者文档](plugin-developers/README.md) | 编写外部插件进程的开发者 | 插件 manifest、stdio JSON 协议、权限/指令/工具能力与测试方式 | 网关/核心内部实现、官方适配器实现细节 |
| [CCB 开发者文档](developers/README.md) | 修改 CCB 核心、网关或官方适配器的贡献者 | 架构、进程模型、配置存储、构建测试与发布流程 | 仅使用官方适配器的终端用户操作教程 |

## 快速选择

- **我只想部署 CCB，把 QQ / Discord 接到 ACP Agent 上** → 从 [用户文档首页](users/README.md) 开始，按官方适配器页面操作。
- **我想接入一个新的聊天平台或 Agent，写适配器** → 从 [适配器开发者文档首页](adapter-developers/README.md) 开始。
- **我想写一个插件，给 Agent 增加工具或接管权限/指令** → 从 [插件开发者文档首页](plugin-developers/README.md) 开始。
- **我要参与 CCB 核心、网关或官方适配器开发** → 从 [CCB 开发者文档首页](developers/README.md) 开始。

## 文档边界约定

1. **用户文档只描述官方适配器的受支持用法**：配置文件、示例模板、命令行参数、会话控制和故障排查。官方适配器源码与内部协议归开发者文档维护；用户不需要实现适配器 wire 协议。
2. **适配器开发者文档只依赖稳定的适配器契约**：`ccb_proto::adapter_wire` / `port` / `content` / `profile` 以及宿主对适配器进程的行为。外部适配器不能依赖网关内部数据库私表或未公开的 core 函数。
3. **插件开发者文档只依赖稳定的插件契约**：`ccb_proto::plugin` / `plugin_wire`（`PLUGIN_WIRE_VERSION = 1`）。插件不能依赖未公开的宿主内部状态。
4. **CCB 开发者文档描述内部实现与演进规则**：`ccb-proto` 内部契约、数据库 schema、热更新/重启语义和测试基线。修改对外契约时须同步更新适配器开发者/插件开发者文档中受影响的页面。
5. 旧的混合文档 [`docs/running.md`](running.md) 已拆分为上述四类文档，仅保留跳转说明。

## 示例与占位符

所有示例中的 `<...>`、`<group-id>`、`<account-id>` 等都是占位符。真实 token、Webhook URL、Bot Token、R2 密钥、QQ 号、群号、Discord 频道/消息 ID 只放在本机权限为 `600` 的配置或环境变量中，不提交进仓库，也不写进公开 issue/日志。