# 适配器协议与生命周期 `adapter_wire`

本文档面向实现或维护 CCB 适配器的开发者。官方适配器（OneBot/Discord/ACP）也作为独立子进程运行该协议，不链接进 `ccb-gateway`。类型定义见 `crates/ccb-proto/src/adapter_wire.rs`、`port.rs`、`room.rs`、`profile.rs`、`content.rs`。

- 协议版本：`ADAPTER_WIRE_VERSION = 8`
- 传输：stdio 行分隔 JSON（每行一个完整 JSON 对象），stdout 仅用于协议消息；调试日志写 stderr
- 启动后**第一条有效消息必须是 `register`**，之后双向收发

```mermaid
sequenceDiagram
    participant A as 适配器进程
    participant G as ccb-gateway
    A->>G: register(version, adapter_id, rooms, senders, room_profiles)
    G-->>A: registered / 校验失败关闭进程
    A->>G: ingest(request_id, envelope)
    G-->>A: ingest_result(request_id, Accepted/Duplicate/IgnoredEcho)
    G->>A: deliver(request_id, DeliverRequest)
    A-->>G: deliver_result(request_id, Sent/Failed/Unknown/Skipped)
    G->>A: reload_config(request_id)
    A-->>G: reloaded(request_id, AdapterReloadOutcome)
    G->>A: shutdown
```

## 1. 注册

适配器 → 网关：

```json
{
  "type": "register",
  "version": 6,
  "adapter_id": "demo",
  "rooms": [
    {"id": "demo:room/<room-id>", "adapter_id": "demo", "capabilities": {}}
  ],
  "senders": [
    {
      "room_id": "agent:demo/room-1",
      "sender_id": "demo",
      "profile": {"name": "Demo Agent", "avatar": null}
    }
  ],
  "room_profiles": [
    {
      "room_id": "demo:room/<room-id>",
      "name": "示例房间",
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
  "room_id": "demo:room/<room-id>",
  "sender_id": "<platform-user-id>",
  "native_message_id": "<platform-message-id>",
  "content": {"text": "你好", "segments": [{"type": "text", "text": "你好"}]},
  "reply_to_native_ids": [],
  "origin_bridge_id": null,
  "sender_profile": {"name": "昵称", "avatar": null}
}
```

网关返回 `IngestOutcome`：

- `Accepted { message_id }`
- `Duplicate { message_id }`
- `IgnoredEcho`（适配器回显桥自己的投递时必须得到该结果，不产生新消息）

`reply_to_native_ids` 是本房间内的平台原生消息 ID 数组，按引用顺序填写（例如 QQ 的多个 `reply` 段 id、Discord 的 `message_reference.message_id`），适配器无需判断它来自本平台用户消息还是桥接投递。网关入站时 trim 并按 `(canonical MessageId, 语义 part)` 去重，在当前房间入站消息（整条 `part=null`）和目标房间历史投递的 `Delivery.parts`（解析出该原生消息承载的 `part`）里逐个解析，再把这些 canonical `quote` 段写入 `Message.content.segments`；例如 `{"type":"quote","message_id":"M","part":{"kind":"body","segments":[3,4]}}`。来源 `content` 中残留的平台 quote 占位会被剥离。生成投递时再按目标房间逐个解析：优先目标房间语义完全相同的 `DeliveryPart`，其次覆盖该语义的最小分块（例如整条单消息平台），找不到则回退主分块；平台原生 ID 不写进 canonical quote，始终可由 `quote.part` 在目标房间投递记录中反查。`content` 唯一合法形态是 `{"text": "...", "segments": [...]}`，纯文本也必须带 `text` 段。

`origin_bridge_id` 用于标识消息/投递是否由本桥自身产生，避免回环；`sender_profile` 用于展示发送者名称和头像，缺失时网关回退到 `sender_id`。

## 4. 投递契约

`DeliverRequest`：

```json
{
  "message_id": "msg-1",
  "target_room_id": "demo:room/<room-id>",
  "origin_room_id": "agent:demo/room-1",
  "speaker": "demo",
  "content": {"text": "...", "segments": [{"type": "text", "text": "..."}]},
  "content_sources": [0],
  "origin_room_name": "示例房间",
  "origin_room_avatar": null,
  "sender_name": "Demo Agent",
  "sender_avatar": null,
  "merged_room_ids": ["demo-room"],
  "reply_targets": [
    {
      "message_id": "m-original",
      "speaker": "agent",
      "sender_name": "Demo Agent",
      "text": "被回复消息的摘要"
    }
  ]
}
```

适配器需要遵守的契约：

- 来源归属与消息本体分离，统一使用 `ccb_proto::port::attribution_text(&request)` 生成归属文本；适配器先发送独立归属消息，再发送正文/附件，归属发送失败时不要再发送正文/附件。具体展示差异见 [规范内容与平台渲染](rendering.md)。
- `content` 的 `quote` 段已经由 core 按 `target_room_id` 解析：`message_id` 是本目标房间可直接引用的原生消息 ID；可选 `sender`/`text` 是按源语义 part 生成的平台无关摘要。支持原生引用的适配器只使用 `message_id`；不支持原生引用的适配器用 `sender`/`text` 渲染为引用块。一个 `content` 可以按顺序包含多个 `quote` 段，适配器必须按顺序处理全部引用目标，禁止自行猜测其他平台 ID。
- `content_sources` 与 `content.segments` 等长平行：每项是该目标段对应的原 canonical `content.segments` 下标，`null` 表示 core 合成的回落段。适配器拆条、分组或单独上传文件时必须携带这层映射，并在 `Sent.parts` 中上报每个原生消息的语义归属：`{"kind":"attribution"}`、`{"kind":"body","segments":[原下标...]}` 或 `{"kind":"file","segment":原下标}`；单条平台消息承载整条 canonical 消息时省略 `part`（或为 `null`）。
- `reply_targets` 独立于 `content` 中的 `quote` 段，列出本条消息回复的 canonical 目标（按引用顺序去重）：`message_id` 是 canonical `MessageId`，`speaker` 是被回复消息的原发送者 canonical ID（与 `Message.speaker` 一致），可选 `sender_name`/`text` 是展示名与纯文本摘要。平台适配器渲染引用继续只使用 `quote` 段，不得把 canonical ID 透传到平台；需要识别“回复了原发送者”的消费者（如 ACP 适配器唤醒）读取 `speaker`。当目标房间无法解析原生引用（例如 ACP Agent 自己发出的生成消息在源房间没有平台原生消息 ID）时，`quote` 段可能缺席，但 `reply_targets` 仍会携带完整关系；字段为空时省略。
- 所有 `image`/`file` 媒体必须由适配器自己下载/读取后上传，不能假设目标平台能直接抓取来源 URL；具体规则见 [规范内容与平台渲染](rendering.md)。
- `origin_room_avatar` / `sender_avatar` 是已展开的 `AvatarSet<AvatarRepresentation>`：`blob { hash, media_type }` 或 `public_url { url }`（URL 已由核心从 `avatar_urls` 查表填充）。

投递结果 `DeliverOutcome`：

- `{"status":"sent","parts":[{"native_id":"主体 ID","part":{"kind":"body","segments":[0]}},{"native_id":"归属 ID","part":{"kind":"attribution"}},{"native_id":"附件 ID","part":{"kind":"file","segment":1}}]}`：一次投递产生的全部平台原生消息及其语义归属，第一项为主消息；整条消息承载者 `part` 可省略或为 `null`；所有 `native_id` 必须在目标房间内非空且不重复。网关写入 `Delivery.parts`，支持任一原生消息被引用时保留语义部分，并在撤回时逐个尝试撤回；
- `{"status":"failed","error":"...","retryable":true|false}`：发送失败，是否可重试由适配器判断；
- `{"status":"unknown","error":null}`：发送结果不确定（例如丢确认、超时），不自动重试，避免重复发送；
- `{"status":"skipped","reason":"..."}`：按策略跳过，必须带原因，是终态。

状态机语义（由网关保证，适配器只需返回结果）：

- `pending` → `sent` / `failed` / `unknown` / `skipped`；终态不会自动重试。
- 返回 `Sent` 后如果后台发送才失败，适配器可发送 `delivery_update` 纠正为 `failed`/`unknown`/`skipped`；网关校验目标房间归属后更新。
- `unknown` 可由操作者通过 `ccb:retry_delivery` 显式重新入队为 `pending`；`skipped` 与已确认终态不会被自动重试。
- `Sent` 之后异步失败不会自动重试，避免重复投递。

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
- 不通过 `CCB_ADAPTER_CONFIG_DB` 托管的适配器应使用自己的独立参数/配置，并在 `reload_config` 中返回当前注册信息或 `restart_required`。

## 6. 进程生命周期与监督

```mermaid
stateDiagram-v2
    [*] --> Starting
    Starting --> Running: register 校验通过
    Starting --> Backoff: 启动超时 / 协议错误 / register 失败
    Running --> Backoff: 进程退出 / 断线 / 请求超时
    Running --> Running: reload_config 成功
    Running --> Backoff: reload 失败 / restart_required
    Backoff --> Starting: 退避后重启
    Running --> [*]: shutdown
```

- 网关配置 `startup_timeout_secs`、`deliver_timeout_secs` 分别限制启动注册与单次投递等待时间。
- 进程退出检测后按同样退避策略重启；重启窗口内路由到该适配器的投递保持 `pending`，重启成功后 flush；请求写入后进程退出/断开/超时则结果记 `unknown` 不自动重试。
- 重启后适配器必须重新发送 `register`，且房间集合与 MCP sender 绑定必须与初次一致；否则网关关闭新进程并继续退避。
- 适配器可以对任一 host 请求返回错误 `WireResult`，但必须用相同的 `request_id` 配对；stdout 绝不能输出非协议 JSON 或日志行。

## 7. 版本与兼容性

- 当前版本号是 `ADAPTER_WIRE_VERSION = 8`。总线上的 `version` 不匹配时网关拒绝注册并关闭进程。版本 8 将投递结果 `Sent.native_ids` 替换为带语义归属的 `Sent.parts`，`Delivery.native_ids` 替换为 `Delivery.parts`，`DeliverRequest` 新增与 segments 平行的 `content_sources`；canonical `quote` 段新增可选 `part` 用于保留跨房间拆分投递的引用语义。版本 7 已统一 canonical content、引用关系改为 `content.segments` 中多个 canonical `quote` 段、入站引用改名为 `reply_to_native_ids` 数组，并删除头像旧格式兼容。
- 协议新增可选字段时旧适配器/旧网关仍按缺省值工作；适配器应忽略未知的非关键展示字段，但不要依赖未文档化的内部字段。
- 修改 `ccb-proto` 的适配器契约时必须同步更新本页、[规范内容与平台渲染](rendering.md)、[示例与测试](testing.md)，并更新受影响的网关与适配器测试。