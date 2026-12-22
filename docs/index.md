---
layout: home
hero:
  name: ChatChatBridge
  text: 多聊天平台 × 多 Agent 桥接文档
  tagline: 文档按用户、适配器开发者、插件开发者、CCB 开发者四类受众清晰组织
  actions:
    - theme: brand
      text: 用户文档
      link: /users/
    - theme: alt
      text: 适配器开发者文档
      link: /adapter-developers/
    - theme: alt
      text: 插件开发者文档
      link: /plugin-developers/
    - theme: alt
      text: CCB 开发者文档
      link: /developers/
features:
  - title: 用户文档（官方适配器）
    details: 面向部署和运维人员，覆盖 OneBot、Discord、ACP Agent 官方适配器的配置、运行、备份与排查。
    link: /users/
  - title: 适配器开发者文档
    details: 面向接入新聊天平台或 Agent 的开发者，说明 adapter_wire 协议、规范内容渲染、媒体与测试方式。
    link: /adapter-developers/
  - title: 插件开发者文档
    details: 面向外部插件进程开发者，说明插件 manifest、stdio JSON 协议、权限/工具/指令能力与测试。
    link: /plugin-developers/
  - title: CCB 开发者文档
    details: 面向核心、网关与官方适配器贡献者，说明架构、配置数据库、热更新和发布流程。
    link: /developers/
---

## 四类文档的边界

| 分类 | 面向谁 | 回答什么问题 |
| --- | --- | --- |
| **用户文档** | 部署和使用 CCB 的人 | 如何配置、运行、备份和排查**官方适配器**（OneBot、Discord、ACP Agent） |
| **适配器开发者文档** | 实现外部适配器进程的开发者 | `adapter_wire` 协议、注册/投递/热更新、规范内容渲染、媒体与测试接入 |
| **插件开发者文档** | 编写外部插件进程的开发者 | 插件 manifest、stdio JSON 协议、权限/指令/工具能力与测试方式 |
| **CCB 开发者文档** | 修改 CCB 核心、网关或官方适配器的贡献者 | 架构、进程模型、配置存储、构建测试与发布流程 |

用户文档只描述官方已实现适配器的受支持用法，不包含适配器/插件 wire 协议、核心源码结构或自定义适配器开发；需要扩展平台请阅读适配器开发者文档，需要编写插件请阅读插件开发者文档，参与核心开发请阅读 CCB 开发者文档。

## 文档仓库位置

源码与 Markdown 文档同仓维护：[`DataEraserC/ChatChatBridge`](https://github.com/DataEraserC/ChatChatBridge)。本页面由 VitePress 构建，支持 Mermaid 图表，并自动部署到 GitHub Pages。