# 开发与发布流程

## 1. 构建与测试

```bash
# 离线构建
cargo build --offline --workspace

# 全量测试（清理可能从生产环境继承的变量，避免误用生产数据库）
env -u CCB_ADAPTER_CONFIG_DB -u CCB_ADAPTER_ID \
    -u CCB_GATEWAY_MCP_ENDPOINT -u CCB_GATEWAY_MCP_TOKEN \
    -u CCB_CONFIG_KEY_FILE -u STATE_DIRECTORY \
    cargo test --offline --workspace
```

- 只对本次改动的 Rust 文件运行 `rustfmt --edition 2024 <files>`；不要无差别 `cargo fmt --all` 造成无关 diff。
- 需要 release 二进制时：`cargo build --offline --release --workspace`。
- 新增/修改跨进程契约（`ccb-proto`）必须补协议序列化/校验测试，以及相应适配器或网关集成测试。
- 涉及官方适配器的改动优先使用本地假服务端/假适配器测试（如 `ccb-adapter-fixture`、假 OneBot WebSocket），不依赖真实平台账号。

## 2. 代码边界与评审要点

- `ccb-core` 不感知平台类型；平台差异留在各适配器内。
- 跨进程/跨 crate 数据统一使用 `ccb-proto` 类型和规范内容模型，禁止适配器私自消费其他平台私有 JSON 结构。
- 来源归属与消息本体分离，归属文本统一用 `ccb_proto::port::attribution_text`；新的适配器必须遵循该约定（平台差异只在展示/发送拆分上，如 Discord spoiler、OneBot 拆消息）。
- 文件契约：`file.path` 是适配器本机路径，适配器负责读取/中继；`file.url` 原样透传；文件准备失败不得发送部分消息或报告成功。
- 用户文档（`docs/users/`）只覆盖官方适配器使用；内部实现、数据库私表、实验性字段放在 `docs/developers/`。修改对外配置字段或官方适配器行为时同步更新 `docs/users/` 和示例配置。
- 修改适配器协议时同步更新 `docs/adapter-developers/`（`protocol.md`、`rendering.md`、`testing.md`）和 `crates/ccb-proto/src/adapter_wire.rs` / `port.rs` / `content.rs` 测试。
- 修改插件契约时同步更新 `docs/plugin-developers/` 和 `crates/ccb-proto/src/plugin*.rs` 测试。
- 不在仓库提交真实 `gateway.toml`、`bootstrap.toml`、`config.key`、SQLite 状态、token、Webhook URL、R2 密钥，也不要在测试/文档中写真实 QQ 号、群号、Discord 频道/消息 ID；必须示例时使用明显合成的占位值。
- 文档和测试中的占位符统一用 `<...>` 或明显合成 ID；不要复制生产日志。

## 3. 提交与发布

1. 在本地完成构建和测试，检查 `git status` 只包含意图内的文件。
2. 提交前扫描是否有真实凭证/平台 ID；提交消息说明用户可见行为与契约变化。
3. 推送远程仓库；该仓库是公开仓库，任何历史提交都会公开可见。需要修正敏感内容时必须重写历史并确认旧的远端提交不再可访问。
4. 生产部署使用 `target/release/` 二进制，更新后通过进程管理器（如 systemd user service）重启网关并检查日志；适配器会随网关子进程重启，并用数据库中的配置重新连接。
5. 更新 `docs/handoff.md` / `docs/plan/todo-ledger.md` 记录已完成的验证与遗留项（这些是内部维护记录，不放入用户文档入口）。

## 4. 文档维护

- 面向用户的文档入口：`docs/users/README.md`。新官方适配器必须新增 `docs/users/official-adapters/<name>.md`，至少覆盖：准备条件、连接/房间配置字段、进程参数、平台差异、故障排查。
- 在线文档站点使用 VitePress（配置文件 `docs/.vitepress/config.mts`），支持 Mermaid 图表，由 `.github/workflows/deploy-docs.yml` 自动部署到 GitHub Pages（`https://DataEraserC.github.io/ChatChatBridge/`）。
  - 本地构建：`npm ci && npm run docs:build`；本地预览：`npm run docs:dev`。`node_modules`、`docs/.vitepress/dist`、`docs/.vitepress/cache` 不提交。
  - 文档保留为仓库内可直接阅读的 Markdown；页面由 `docs/` 生成，站内首页为 `docs/index.md`，`docs/handoff.md` / `docs/plan/` 等内部记录不进入站点。
  - 图示统一使用 Mermaid（` ```mermaid ` 代码块）或 Markdown 表格，避免字符画/ASCII 图；目录布局用表格而非树状字符画。
- 适配器开发者文档入口：`docs/adapter-developers/README.md`。适配器协议字段、宿主交互或内容渲染契约变化必须更新 `protocol.md` 与 `rendering.md`，并检查 `testing.md`。
- 插件开发者文档入口：`docs/plugin-developers/README.md`。插件协议字段/能力变化必须更新 `protocol.md` 与 `capabilities.md`。
- CCB 开发者文档入口：`docs/developers/README.md`。架构、数据库 schema、热更新语义变化必须更新对应页面。
- 根 `README.md` 只放项目简介与四类文档入口，避免把长篇部署细节混回 README。