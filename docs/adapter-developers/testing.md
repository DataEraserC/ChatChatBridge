# 适配器示例、测试与接入

## 1. 参考实现：`ccb-adapter-fixture`

仓库内置的测试适配器 `crates/ccb-adapter-fixture/src/main.rs` 是完整 `adapter_wire` 示例，用于验证外部适配器子进程的注册、入站、投递、重启和热更新。它实现：

- 启动后输出 `register`，声明测试房间与 sender 绑定；
- 循环读取 stdin 协议 JSON，按 `request_id` 回复 `deliver_result`、`reloaded` 等结果；
- 提供脚本化的失败/重启行为，供网关测试进程监督、超时和 `unknown` 语义。

官方适配器也作为参考（实现差异见各自 crate，测试不依赖真实平台账号）：

- `crates/ccb-adapter-onebot`：OneBot 11 WebSocket/HTTP 适配器，`tests/onebot.rs` 使用假 OneBot WS 服务端与本地文件中继测试；支持连接级 `settings.file_relay_base`。
- `crates/ccb-adapter-discord`：Discord Bot Gateway 入站 + Webhook 出站适配器，测试覆盖附件、引用块、归属 spoiler、头像偏好与 R2。
- `crates/ccb-adapter-agent-acp`：ACP Agent 适配器，使用假 ACP 服务端测试会话、权限、配置选项、断线重连与 MCP 工具面。

## 2. 最小实现步骤（任意语言）

1. 启动后向 stdout 写一行 `register` JSON 并 flush；`version` 等于 `ADAPTER_WIRE_VERSION`，`adapter_id` 与网关 `[[adapters]]` 一致。
2. 循环读取 stdin 每一行，解析为请求对象；根据 `type` 处理 `deliver`、`ingest_result`、`reload_config`、`avatar_blob`、`shutdown`，并用相同 `request_id` 回复对应消息。
3. 收到平台事件后转换成规范内容，发送 `ingest { request_id, envelope }`；保存 `request_id` 等待 `ingest_result`，正确处理 `Accepted` / `Duplicate` / `IgnoredEcho`。
4. 收到 `deliver` 后按 [规范内容与平台渲染](rendering.md) 发送：先独立归属消息，再正文/附件；返回准确的 `DeliverOutcome`。
5. 收到 `reload_config` 后重新读取注入配置并返回 `reloaded`；若进程级配置变化无法热应用，返回 `restart_required = true`。
6. 日志只写 stderr，stdout 只写协议 JSON，逐行 flush。

```mermaid
flowchart TD
    A[启动适配器进程] --> B[写一行 register JSON 并 flush]
    B --> C[循环读取 stdin 每行 JSON]
    C --> D{消息类型}
    D -->|deliver| E[渲染并发送平台消息]
    E --> F[写 deliver_result]
    D -->|ingest_result| G[按 request_id 完成入站确认]
    D -->|reload_config| H[重读配置并写 reloaded]
    D -->|avatar_blob| I[按 request_id 接收头像字节]
    D -->|shutdown| Z[有序退出]
    F --> C
    G --> C
    H --> C
    I --> C
```

## 3. 接入 `gateway.toml`

适配器进程通过 `[[adapters]]` 声明；房间和广播域通过 `[[rooms]]` / `[[merged_rooms]]` 登记。需要由网关托管连接/房间配置时，再登记 `[[adapter_connections]]` / `[[adapter_rooms]]`（`settings` 对该适配器是不透明 JSON，由适配器自己解析）。

```toml
bridge_id = "demo-bridge"
config_mode = "managed"
database_path = "state/ccb.sqlite3"

[[rooms]]
id = "demo:room/<room-id>"
adapter_id = "demo"

[[rooms]]
id = "agent:demo/room-1"
adapter_id = "demo"

[[merged_rooms]]
id = "demo-room"
rooms = ["demo:room/<room-id>", "agent:demo/room-1"]

[[adapters]]
adapter_id = "demo"
command = "/opt/ccb/ccb-adapter-demo"
args = ["--state-db", "/opt/ccb/state/demo.sqlite3"]
startup_timeout_secs = 5
deliver_timeout_secs = 15
```

说明：

- `command` 必须是独立可执行文件路径；`args`、`env`、`cwd` 和超时字段以网关配置结构为准。
- 如果适配器需要从网关数据库读取连接/房间配置，在 `[[adapter_connections]]` / `[[adapter_rooms]]` 中按 `adapter_id` 登记；网关会注入 `CCB_ADAPTER_CONFIG_DB`、`CCB_ADAPTER_ID` 等环境变量，适配器通过 `load_adapter_config` 读取。未登记时适配器应使用自己的启动参数/配置文件，不依赖这些环境变量。
- `managed` 模式每次启动用配置文件覆盖数据库拓扑和适配器配置；`mutable` 模式首次写入后以数据库为准。适配器收到 `reload_config` 时应重新读取当前生效配置。
- 真实 token、Webhook URL、平台账号/群号/频道 ID 只放本地权限 `600` 的配置或环境变量，示例中始终使用 `<...>` 占位符。

## 4. 测试策略

仓库内相关测试：

```bash
env -u CCB_ADAPTER_CONFIG_DB -u CCB_ADAPTER_ID \
    -u CCB_GATEWAY_MCP_ENDPOINT -u CCB_GATEWAY_MCP_TOKEN \
    -u CCB_CONFIG_KEY_FILE -u STATE_DIRECTORY \
    cargo test --offline -p ccb-proto -p ccb-core -p ccb-gateway
cargo test --offline -p ccb-adapter-fixture
```

自己的适配器建议至少覆盖：

- **注册与握手**：版本号不匹配、`adapter_id` 不一致、房间冲突、重复 sender 绑定、stdout 混入日志导致解析失败；
- **入站**：文本/提及/图片/文件/引用/未知段转换；多个回复目标按顺序去重；确认 `Accepted`/`Duplicate`/`IgnoredEcho` 处理；webhook/bot 自身消息过滤；
- **出站**：独立归属消息先于正文；多个 `quote` 的顺序和原生/引用块映射；图片/文件自下载与上传；文件路径在本机与容器场景的配置校验；失败时不报告成功；
- **投递语义**：`sent.parts` 非空且其中 `native_id` 在该房间不重复，并按适配器实际拆分上报 `attribution` / `body{segments}` / `file{segment}`（单条承载整条时 `part` 省略或为 null）；不可恢复错误返回不可重试 `failed`；不确定结果返回 `unknown`；策略跳过返回 `skipped + reason`；异步失败可发 `delivery_update`；
- **生命周期**：`reload_config` 可热更新与 `restart_required` 分支；进程崩溃后网关重启并重新注册；重启窗口内投递不丢；
- **安全**：不在 stdout 输出日志、不把真实 token/用户隐私写入错误信息或日志、不执行来源内容中的任意命令。

推荐端到端测试方式：写一个轻量 fake 平台服务端 + 真实适配器子进程；或者复用 `ccb-adapter-fixture` 思路，通过 `ccb-gateway` 拉起独立适配器进程，验证 `register` → `ingest` → `deliver` → `delivery_update` → `reload_config` 全链路。不要直接调用 core 内部函数绕过协议。

## 5. 常见问题

- **网关一直等待启动/关闭适配器**：确认第一条 stdout 行是合法的 `register`，版本号等于 `ADAPTER_WIRE_VERSION`，并且没有把日志写到 stdout。
- **注册被拒**：检查 `adapter_id` 是否与 `[[adapters]]` 一致、房间是否与其他适配器冲突、sender 是否绑定到已注册房间、重启后的房间/sender 集合是否与初次注册一致。
- **收不到投递**：确认房间已登记在 `[[rooms]]` / `[[merged_rooms]]`，适配器注册了该房间，且网关日志里该适配器处于 running 状态。
- **消息重复发送**：检查 `Sent` 之后的超时/断线是否被误判为可重试；`unknown` 不应自动重试。确认平台回显自己消息时正确返回 `IgnoredEcho` 或通过 `origin_bridge_id` 过滤。
- **文件在容器里找不到**：`file.path` 是适配器进程所在环境的路径；若适配器运行在 Podman/其他容器，需要按连接配置可访问的中继 URL，而不是假设宿主机路径可见。
- **平台不支持某内容段**：按 [规范内容与平台渲染](rendering.md) 降级为占位或引用块，不要让整次投递失败，也不要静默丢内容。

## 6. 开发检查清单

1. 第一条输出必须是 `register`，版本号匹配；stdout 不输出非 JSON 噪声。
2. 房间 ID、`adapter_id`、sender 绑定通过网关注册校验；重启后保持一致。
3. 正确处理 echo 回环（返回 `IgnoredEcho`），避免自己消息无限循环。
4. 严格遵守规范内容段语义：自己下载/上传图片与文件，未知段占位降级，不把 `file.path` 当文本发送。
5. 先发送独立归属消息，再发送正文/附件；多个 `quote` 按顺序处理。
6. 明确投递结果：成功返回非空且不重复的 `parts`，并按 `content_sources` 正确上报每个原生消息的语义 `part`；不可恢复错误不要标记为可重试；无法确认用 `unknown`；按策略跳过用 `skipped + reason`。
7. 支持 `reload_config`，用正确的 `request_id` 回复 `reloaded`；进程级配置变化返回 `restart_required=true`。
8. 同步更新适配器开发者文档、用户文档中对应官方适配器页面（如涉及官方适配器）以及受影响的测试。