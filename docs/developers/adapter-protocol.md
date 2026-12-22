# 外部适配器协议 `adapter_wire`

本文档面向实现或维护 CCB 适配器的开发者。官方适配器（OneBot/Discord/ACP）均使用该协议作为独立子进程运行，不链接进 `ccb-gateway`。类型定义见 `crates/ccb-proto/src/adapter_wire.rs`、`port.rs`、`room.rs`、`profile.rs`、`content.rs`。

- 协议版本：`ADAPTER_WIRE_VERSION = 5`
- 传输：stdio 行分隔 JSON（每行一个完整 JSON 对象），stdout 仅用于协议消息；调试日志写 stderr
- 启动后**第一条有效消息必须是 `register`**，之后双向收发

## 1. 注册

适配器 → 网关：

```json
{
  "type": "register",
  "version": 5,
  "adapter_id": "qq",
  "rooms": [
    {"id": "qq:group/<group-id>", "adapter_id": "qq", "capabilities": {}}
  ],
  "senders": [
    {
      "room_id": "agent:doubao/room-1",
      "sender_id": "doubao",
      "profile": {"name": "豆包", "avatar": null}
    }
  ],
  "room_profiles": [
    {
      "room_id": "qq:group/<group-id>",
      "name": "测试群",
      "avatar": null
    }
  ]
}
```

字段（均以 Rust 结构为准，`deny_unknown_fields` 防止拼写错误静默生效）：

- `version`：必须等于 `ADAPTER_WIRE_VERSION`；
- `adapter_id`：必须与网关 `[[adapters]]` 的 `adapter_id` 一致；
- `rooms`：适配器注册的房间列表；不能占用其他适配器的房间；
- `senders`：`(room_id, sender_id)` MCP 工具调用身份绑定和可选 `SenderProfile`；不能绑定未注册房间、空 sender 或重复绑定；
- `room_profiles`：可选初始房间展示资料（名称/头像）。

`AdapterRegistration` 形状同时用于 `register` 与 `reloaded` 结果（此时 rooms/senders/room_profiles 作为字段直接携带）。重启后的适配器必须重新注册且房间集合与 MCP sender 绑定与初次一致，否则网关关闭新进程并继续退避。

## 2. 消息清单

### Adapter → Host

- `update_room { room_id, name?, avatar? }`：更新所属房间名称/头像；只能更新本适配器登记的房间。`avatar` 为 `AvatarSet<AvatarInput>`：`blob { media_type, data_base64 }` 或 `public_url { url }`。
- `ingest { request_id, envelope: InboundEnvelope }`：上报标准入站消息。
- `deliver_result { request_id, result: WireResult<DeliverOutcome> }`：响应 host 的 `deliver`。
- `delivery_update { message_id, target_room_id, outcome: DeliverOutcome }`：异步纠正先前 `Sent` 的投递结果。
- `reloaded { request_id, result: WireResult<AdapterReloadOutcome> }`：响应 `reload_config`；`AdapterReloadOutcome { registration, restart_required }`。
- `fetch_avatar { request_id, hash }`：投递期间按 hash 请求 `avatar_blobs` 字节快照。
- `log { message }`：调试日志（网关代为打印并加适配器前缀）。

### Host → Adapter

- `deliver { request_id, request: DeliverRequest }`
- `ingest_result { request_id, result: WireResult<IngestOutcome> }`
- `reload_config { request_id }`：适配器重新从注入的数据库路径读取配置，返回 `reloaded`
- `avatar_blob { request_id, result: WireResult<AvatarData> }`
- `shutdown`

所有请求/响应通过 `request_id` 配对；`WireResult<T>` 为 `{"status":"ok","value":...}` 或 `{"status":"err","error":PortError}`。

## 3. 入站契约

`InboundEnvelope`（`port.rs`）：

```json
{
  "room_id": "qq:group/<group-id>",
  "sender_id": "<qq-user-id>",
  "native_message_id": "<platform-message-id>",
  "content": {"text": "你好", "segments": [{"type": "text", "text": "你好"}]},
  "reply_to_native_id": null,
  "additional_reply_to_native_ids": [],
  "origin_bridge_id": null,
  "sender_profile": {"name": "昵称", "avatar": null}
}
```

网关返回 `IngestOutcome`：

- `Accepted { message_id }`
- `Duplicate { message_id }`
- `IgnoredEcho`（适配器回显桥自己的投递时必须得到该结果，不产生新消息）

`reply_to_native_id` 填写本房间内的平台原生消息 ID（例如 QQ 的 `reply` 段 id、Discord 的 `message_reference.message_id`），适配器无需判断它来自本平台用户消息还是桥接投递。平台支持一条消息同时回复多条时，把第一目标继续放在 `reply_to_native_id`，其余按顺序放入可选的 `additional_reply_to_native_ids`；`InboundEnvelope::reply_to_native_ids()` 会合并、去空并去重，旧适配器只填 `reply_to_native_id` 仍完全兼容。网关会同时在房间入站消息和目标房间历史投递里查这些 ID，把回复关系落到 canonical `Message.reply_to`（第一目标）和 `Message.reply_to_message_ids`（完整列表）；生成投递时再按目标房间逐个解析成目标平台原生 ID。

## 4. 投递请求

`DeliverRequest`：

```json
{
  "message_id": "msg-1",
  "target_room_id": "qq:group/<group-id>",
  "origin_room_id": "agent:doubao/room-1",
  "speaker": "doubao",
  "content": {"text": "...", "segments": [{"type": "text", "text": "..."}]},
  "origin_room_name": "豆包房间",
  "origin_room_avatar": null,
  "sender_name": "豆包",
  "sender_avatar": null,
  "merged_room_ids": ["demo-room"]
}
```

- 来源归属文本使用 `ccb_proto::port::attribution_text(&request)`；适配器先发送独立归属消息，再发送正文/附件。
- `content` 中的 `quote` 段已由 core 按 `target_room_id` 解析：`message_id` 是本目标房间可直接引用的原生消息 ID；可选 `sender` / `text` 是平台无关的展示摘要。一条消息可以按顺序携带多个 `quote` 段（对应多个引用目标）。支持原生引用的适配器只用 `message_id`（如 OneBot 把每个 `quote` 映射为 `reply` 段），不支持原生引用的适配器可用 `sender` / `text` 逐个渲染引用块；适配器禁止自行猜测其他平台 ID。入站扩展上报 `reply_to_native_id` 与 `additional_reply_to_native_ids`；Agent/插件生成内容里的 `quote.message_id` 使用 canonical MessageId，由网关解析为各目标房间原生 ID。
- `origin_room_avatar` / `sender_avatar` 是已展开的 `AvatarSet<AvatarRepresentation>`：`blob { hash, media_type }` 或 `public_url { url }`（URL 已由核心从 `avatar_urls` 查表填充）。
- 投递结果 `DeliverOutcome`：
  - `{"status":"sent","native_id":"..."}`
  - `{"status":"failed","error":"...","retryable":true|false}`
  - `{"status":"unknown","error":null}`
  - `{"status":"skipped","reason":"..."}`
- `Failed` 是否可重试由适配器判断；`Unknown` 表示丢确认，不自动重试；`Skipped` 必须带原因，是终态。

## 5. 配置加载与热更新

网关托管时注入环境变量：

- `CCB_ADAPTER_CONFIG_DB`：核心 SQLite 路径；
- `CCB_ADAPTER_ID`：当前适配器的 `adapter_id`；
- `CCB_GATEWAY_MCP_ENDPOINT` / `CCB_GATEWAY_MCP_TOKEN`：MCP 回连入口；
- 网关配置中的连接/房间 `settings` 被解析后由适配器通过核心的 `load_adapter_config` 按 `adapter_id` 只读加载（`managed` 同步写入数据库；变量引用在读取边界解析）。适配器不得直接写 `runtime_config` 或适配器配置表。

`reload_config` 时适配器重新读取数据库：

- 可热更新的配置就地生效（例如 OneBot 复用 URL/token 未变的连接，重建变化的连接；Discord 更新房间/Webhook/超时；ACP 更新非进程配置）；
- 进程级配置变化（如 ACP `argv`/`cwd`/`env`）返回 `restart_required = true`，网关关闭旧进程按新配置重启；
- 重载失败或注册被拒绝时，网关关闭适配器并按退避策略重启（初始 500ms，每次失败翻倍，上限 10s；成功后重置）；
- 适配器进程退出检测后按同样退避重启；重启窗口内路由到该适配器的投递保持 `pending`，重启成功后 flush；请求写入后进程退出/断开/超时则结果记 `unknown` 不自动重试。

## 6. 官方适配器示例与测试

- `crates/ccb-adapter-fixture`：测试用假适配器进程，验证 stdio 协议、注册校验、投递结果、重启/热更新行为。
- `crates/ccb-adapter-onebot`：官方 OneBot 适配器；`tests/onebot.rs` 含假 OneBot WS 与 relay 上传测试。注意文件中继按连接 `settings.file_relay_base` 启用，服务端参数 `--file-relay-listen`/`--file-relay-dir`/`--file-relay-max-bytes` 为进程级共享，至少一条连接启用才监听；DB 模式下拒绝进程级 `--file-relay-base`。
- `crates/ccb-adapter-discord`：官方 Discord 适配器；测试覆盖 Webhook 出站、Bot 入站、附件与头像偏好/R2。
- `crates/ccb-adapter-agent-acp`：官方 ACP 适配器；覆盖 ACP 会话/回复/断线重连/选项校验和 MCP 工具面。

自定义适配器的推荐集成测试方式：编写一个轻量 fake adapter（或复用 fixture 模式），通过 `ccb-gateway` 配置拉起独立子进程，验证 `register`、`ingest`、`deliver`、`delivery_update` 和 `reload_config` 的端到端行为；不要直接调用 core 内部函数绕过协议。

## 7. 开发检查清单

1. 第一条输出必须是 `register`，版本号匹配；stdout 不输出非 JSON 噪声。
2. 房间 ID、`adapter_id`、sender 绑定通过网关注册校验；重启后保持一致。
3. 正确处理 echo 回环（返回 `IgnoredEcho`），避免自己消息无限循环。
4. 严格遵守规范内容段语义：自己下载/上传图片与文件，未知段占位降级，不把 `file.path` 当文本发送。
5. 明确投递结果：成功返回 `native_id`；不可恢复错误不要标记为可重试；无法确认用 `unknown`；按策略跳过用 `skipped + reason`。
6. 支持 `reload_config`，用正确的 `request_id` 回复 `reloaded`；进程级配置变化返回 `restart_required=true`。
7. 更新本页、用户文档中对应官方适配器页面，以及受影响的测试。