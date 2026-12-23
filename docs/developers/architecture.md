# 架构与消息模型

## 1. 进程与链路

```mermaid
flowchart LR
    P[平台用户 / OneBot / Discord] --> A1[官方平台适配器进程]
    A1 -->|adapter_wire ingest| G[ccb-gateway]
    G -->|adapter_wire deliver| A1
    G --> C[ccb-core: 房间 / MergedRoom / outbox]
    C --> G
    G --> X[外部插件进程]
    G <--> A2[ACP Agent 适配器进程]
    A2 <-->|JSON-RPC over stdio| B[ACP Agent]
    B -->|MCP 工具调用| G
```

一个 `ccb-gateway` 进程拉起若干独立适配器子进程，并提供本地 MCP 回连入口：

1. **平台适配器进程**（OneBot、Discord 等）：通过 `[[adapters]]` 启动，经 `adapter_wire`（stdio 行分隔 JSON）与网关通信。适配器负责平台连接、房间标识、平台资料抓取和自有状态；网关只按 `adapter_id` 路由投递，不依赖具体实现。
2. **ACP Agent 适配器进程**：每个 Agent 一份配置，内部再按 `argv` 启动 ACP Agent（JSON-RPC 2.0 over stdio，`protocolVersion = 1`）。`session/new` 时把本地 MCP 工具面注入 Agent，并向其推送房间投递。虚拟房间 `room_id` 到 ACP `sessionId` 的映射及会话选项保存在适配器自有 SQLite（与核心库物理分离）。
3. **MCP 回连入口**：网关在 `127.0.0.1` 监听临时端口与一次性随机 token，通过 `CCB_GATEWAY_MCP_ENDPOINT` / `CCB_GATEWAY_MCP_TOKEN` 注入每个适配器子进程。ACP 适配器在 `register` 中声明 `(room_id, sender_id)` 身份绑定，再翻译为 `CCB_MCP_ENDPOINT` / `CCB_MCP_TOKEN` / `CCB_AGENT_ROOM_ID` / `CCB_AGENT_SENDER_ID` 传给 `ccb-mcp-stdio`。网关按注册绑定校验工具调用身份后执行 `ccb:*` 工具。
4. **外部插件进程**：通过 `[[plugins]]` 启动，协议为 `plugin_wire`（`PLUGIN_WIRE_VERSION = 1`），详见插件开发者文档。权限、指令和工具能力可委托给插件，但公开回复发布与审批状态机仍由网关/核心执行。

核心 `ccb-core` 不知道平台或 Agent 类型：事件先转换为规范入站消息，再进入房间/去重/指令/MergedRoom 路由；Agent 调工具产生的 `Action` 和 outbox 投递走同一套逻辑。

## 2. 核心概念

- **Room**：一个平台房间或 Agent 虚拟房间，带 `adapter_id` 与房间 ID（如 `qq:group/<group-id>`、`discord:channel/<channel-id>`、`agent:<name>/<room>`）。
- **MergedRoom**：广播域，成员可混合平台房间与 Agent 房间。Agent 的 `ccb:send` 以调用者源房间所属的全部 MergedRoom 投影到集合历史并广播到成员房间并集（排除源房间自身）；若生成的 canonical 内容匹配已注册指令（如 `/status ...`），宿主会在消息落库/投影/广播后按与人类入站指令相同的路径执行一次，并把工具回复作为公开消息投递到该广播域（包含源 Agent 虚拟房间）。教学展示不需要特殊消息类型：Agent 正常发送即可；未注册的 `/xxx` 只是普通消息。
- **Message**：规范入站/投影消息，含 `message_id`、来源房间、发送者、规范 `content`、可选 `native_message_id`/`reply_to`（第一引用目标）与 `reply_to_message_ids`（完整引用目标列表，旧数据缺省时按 `reply_to` 单值兼容）。
- **Delivery**：一次消息到目标房间的投递记录，状态机包含 `pending`、`sent`、`failed`、`unknown`、`skipped`。
- **Action**：Agent/指令提交的动作，经过权限判定、审批（若需要）后由工具执行器执行。
- **SenderRef**：`(room_id, sender_id)` 发送者引用；用于工具绑定、管理员配置和 MCP 身份校验。

## 3. 入站与投递流程

```mermaid
sequenceDiagram
    participant P as 平台适配器
    participant G as ccb-gateway
    participant A as ACP Agent 适配器
    participant B as ACP Agent
    P->>G: ingest(InboundEnvelope)
    G-->>P: Accepted / Duplicate / IgnoredEcho
    G->>A: deliver(DeliverRequest)
    A->>B: session/prompt
    B->>G: MCP ccb:send
    G->>P: deliver(DeliverRequest)
    P-->>G: Sent(native_id) / SentMany(native_ids)
```

1. 适配器将平台事件标准化为 `InboundEnvelope`（`room_id`、`sender_id`、`native_message_id`、`content`、可选 `reply_to_native_id` 与 `additional_reply_to_native_ids`、`origin_bridge_id`、`sender_profile`），通过 `ingest` 发给网关。
2. 网关去重并保存消息与投影，返回 `Accepted` / `Duplicate` / `IgnoredEcho`（适配器回显桥自己的投递应得到 `IgnoredEcho`）。
3. 网关按 MergedRoom 广播生成 outbox `DeliverRequest`，通过 `deliver` 发给目标适配器。
4. 适配器渲染规范内容并返回 `DeliverOutcome`：`Sent { native_id }`、`SentMany { native_ids }`、`Failed { error, retryable }`、`Unknown { error? }` 或 `Skipped { reason }`。一次投递拆成归属/正文/附件等多条平台消息时用 `SentMany` 返回全部 ID，第一项为主消息 ID；`Delivery` 持久化主 ID 与 `additional_native_ids`，任一 ID 都能反查回 canonical 消息并参与撤回。
5. 适配器可异步发送 `delivery_update` 纠正已回 `Sent` 的后台失败或跳过状态；网关校验目标房间归属后更新终态，不自动重试。
6. 确认/重试语义：桥级 at-most-once；`unknown` 不自动重试，仅可通过内置工具 `ccb:retry_delivery`（参数 `message_id` + `target_room_id`）显式重新入队为 `pending`；`skipped` 是终态，对 `retry_delivery` 返回冲突。

### 投递来源归属

来源归属与消息本体分离：适配器先单独发送一条归属消息，再发送正文/附件消息，不把归属拼进正文。归属文本由 `ccb_proto::port::attribution_text` 统一生成：

```text
[房间名(room_id)/发送者名(sender_id)]@M1,M2
```

名称缺失时该侧只显示 `(完整 ID)`；一次投递共同属于多个 MergedRoom 时追加按 ID 排序的 `@M1,M2`，不超过一个时不显示。归属发送失败时不再发送正文/附件。平台展示差异只在适配器内部处理（Discord 用 spoiler 遮罩并合并正文/附件；OneBot 拆为归属、正文、逐文件上传）。

## 4. 规范内容模型

`Message.content` / `DeliverRequest.content` 是平台无关规范内容（契约与解析集中在 `ccb_proto::content`），适配器只按段语义渲染：

- 纯字符串等价于纯文本；对象形态为 `{"text": "<纯文本摘要>", "segments": [...]}`，`text` 用于查询和纯文本消费者，`segments` 保持原顺序与结构语义。
- 规范段：`text`、`at`（`target`/`all`）、`quote`（`message_id`，可选 `sender`/`text` 展示摘要）、`image`（`url` + 可选 `name`/`mime`/`width`/`height`/`size`）、`file`（`url` 与 `path` 二选一 + 可选 `name`/`mime`/`size`）、`card`（通用非交互式信息卡片，`title`/可选 `subtitle`/`footer`/`sections`）、`opaque`（`platform` + `payload`）。
- 跨平台引用解析完全由 core 负责：入站适配器通过 `reply_to_native_id`（第一目标）与可选 `additional_reply_to_native_ids`（额外目标）上报本平台原生消息 ID，`InboundEnvelope::reply_to_native_ids()` 统一合并、去空、按顺序去重。core 先在当前房间的入站消息或历史投递中逐个查到被回复的 canonical `Message`，按解析顺序去重后写入 `Message.reply_to`（第一目标）与 `Message.reply_to_message_ids`（完整列表）；旧适配器和旧消息只填 `reply_to_native_id`/`reply_to` 时行为不变。投递时再为每个引用目标按目标房间解析出目标平台的原生消息 ID，写入 `DeliverRequest.content` 中一个或多个 `quote` 段（保持顺序并附带中性的 `sender`/`text` 摘要）。Agent/插件生成的消息若在 `segments` 里显式写入 `quote` 段，`message_id` 按 canonical MessageId 处理：创建消息时会把确实存在的目标按顺序去重归一化写入 `Message.reply_to`（第一目标）与 `Message.reply_to_message_ids`（完整列表），投递时再按目标房间解析为 `quote` 段。目标平台无法解析的引用会被移除，绝不把来源平台 ID 或 canonical ID 透传给其他适配器；适配器不需要知道来源平台，也不需要适配器间通信。每次 `DeliverRequest` 还会独立携带 `reply_targets`（canonical `message_id`、原发送者 `speaker`、可选展示名与摘要），供需要识别“回复了原发送者”的消费者使用（例如 ACP 适配器回复唤醒）；它与 `quote` 展示段解耦，即使某个目标房间没有平台原生消息 ID（例如 Agent 自己发出的生成消息在其源房间），`reply_targets` 仍完整保留。
- 顶层对象只接受 `text` / `segments`，未知顶层字段（例如旧误用的 `files`）解析失败；`ccb:send` 在调用时校验内容。
- 文件契约：`file.url` 必须是 http(s)；`file.path` 必须是适配器本机可读的绝对路径；消费适配器必须自行读取/下载并上传为附件，不能把路径当文本发送。
- 图片契约：`image.url` 是投递时任意 CCB 适配器可直接 GET 的 http(s) 地址（可用来源平台短期签名 URL）。消费适配器自己下载再上传，不假设目标服务器能抓取来源 URL；平台私有引用（如 QQ `base64://`）保留为 `opaque` 占位。
- 未知段必须降级为文本占位（如 `[未知消息段: video]`），不能让整条投递失败；`opaque` 只在来源平台适配器还原，其他适配器降级为占位（如 `[qq 消息段: face]`）。
- 纯文本消费者（Agent prompt、唤醒匹配）使用 `ccb_proto::content::render_text`：图片 `[图片: url]`、引用 `[引用: id]`、不透明/未知段占位文字。

各官方适配器映射：

| 适配器 | 入站 | 出站 |
| --- | --- | --- |
| OneBot | `text`/`at`/多个 `reply`→`quote`（按顺序去重上报回复目标）/`image`（仅 http(s) URL，否则 opaque）；`file`（仅 http(s) URL，否则 opaque(qq)）；其它段 opaque(qq) | 独立归属文本；正文（纯文字/提及/多个回复引用，不含归属、不混文件）；每个 `quote` 映射为正文消息里的 OneBot `reply` 段；`file` 逐个 `upload_group_file`/`upload_private_file`（本地路径经文件中继转 URL，http(s) 原样透传）；`opaque(qq)` 还原，其他 opaque/未知段降级为文本占位 |
| Discord | 文本 + `attachments`：图片 → `image`，非图片附件 → `file`（仅 http(s) URL）；忽略无有效 URL 附件；`message_reference/message_id` 上报为 `reply_to_native_id`（平台单条消息仅有一个原生回复目标） | 独立归属 spoiler 消息；正文与附件合并为单条 multipart（合计 ≤ 24 MiB、单文件 ≤ 8 MiB，最多 10 个）；每个 `quote` 在正文中渲染为引用块（`> 发送者: 摘要`）；Discord 原生消息本身支持 `message_reference` 回复，但官方适配器出站走 Webhook Execute，该接口不支持该字段，因此当前用引用块；未来若切换到支持原生回复的发送通路，可直接复用已解析的 `quote.message_id`；图片失败回落 embeds，文件失败回落链接/占位 |
| ACP Agent | — | `render_text` 作为 prompt 正文；图片 `[图片: url]`；文件 `[文件: 名称 来源]` |

## 5. 头像与房间资料

适配器在注册（`register.room_profiles` / `senders[].profile`）、入站（`sender_profile`）和 `update_room` 中上报展示资料。头像使用带标签的表示集合 `AvatarSet`：`Blob { media_type, data_base64 }` 或 `PublicUrl { url }`。核心将名称与头像快照落库：字节按 SHA-256 去重到 `avatar_blobs`，公网 URL 按 URL 内容 SHA-256 去重到 `avatar_urls`，快照与房间只保存 `AvatarRef` 短引用。投递时按消息对应历史快照组装 `origin_room_name` / `sender_name` 并展开 `origin_room_avatar` / `sender_avatar` 为 `AvatarRepresentation`，不按时间反查最新资料。

适配器在投递期间可发 `FetchAvatar { request_id, hash }` 向网关读取 `avatar_blobs`，网关在同步投递循环内回复 `AvatarBlob`（base64）；`public_url` 不经过 `FetchAvatar`。`update_room` 只能更新该适配器登记的房间，不能修改所属 `adapter_id`；运行期资料更新失败记录错误并忽略，注册阶段资料不合法则启动失败。

## 6. 持久化与恢复

- 核心状态（房间、消息、投影、投递）及审批快照、审计日志在 `database_path` 指向的 SQLite（默认 `state/ccb.sqlite3`）。
- **MergedRoom 逻辑房间完整性**：消息本体只存一份在 `messages`（canonical `Message`，含 `reply_to` / `reply_to_message_ids`）；`message_projections(merged_room_id, message_id, seq)` 保存每条消息属于哪些 MergedRoom 及该逻辑房间内的单调序号。入站 `ingest`、正常发言 `send_from_room`、回复发布 `publish_reply` 都通过 `Repository::commit_new_message` 在**单个 SQLite 事务**内写入消息、全部所属 MergedRoom 投影和初始投递记录，失败或崩溃不会留下半写入状态；平台投递状态不影响逻辑房间历史完整性。查询 MergedRoom 消息列表时按 `message_projections` 关联 `messages` 读取完整 canonical 数据（包含回复关系）。`send_to_room`（`ccb:dispatch` 定向投递）与不属于任何 MergedRoom 的房间不做投影，这是有意边界。
- ACP 会话映射与选项由适配器持久化在 `session_db_path`（默认 `state/agent_sessions.sqlite3`）。
- OneBot 投递策略在 `--state-db` 指定的自有 SQLite；Discord 主要状态由频道 Webhook / Bot API 维持。
- 各数据库物理分离、各自维护 schema，目录不存在启动自动创建。

审批恢复语义：

- pending 审批票据及原请求快照跨重启恢复；TTL 按原签发时间继续计算，已过期直接标为 expired。
- 已批准/拒绝/过期/失效保持终态，重启后重复操作不会重新打开。
- 已批准但尚未执行的待执行队列不持久化，重启后不自动补执行，票据仍保持已消费。
- 审计日志只追加，重启后接续 `audit-N` 编号；工具请求 `req-N` 编号从已持久化记录恢复，避免冲突。
- 持久化写入失败时审批变更回滚并报错，不把未落盘状态当成功。

## 7. 权限与工具

- 权限信任根只在 `bootstrap.toml`（`permission.authority/mode/fallback/strict/admins`）；`mode` 支持 `wide` / `strict` / `plugin`。
- `strict` 要求审批人来自 `admins`，并可用 `strict.allowlist` 限定权限字符子集；admin rescue 与 `plugin` 插件判定都以 `effective_sender` 为主体。`plugin` 模式委托给声明 `permission` 能力的外部插件（官方实现 `ccb-plugin-official-permission`，使用 SQLite 按 mergedroom 成员 + 角色 + target 绑定做 RBAC），不可用时回落 `strict` 并使 pending 审批失效。`PermissionRequest` 携带宿主解析的 `actor_merged_room_id`、`targets` 与只读 `bootstrap_admin` 事实；`ccb:su` 在外层权限通过后仍强制创建 target 异步同意审批：`plugin` 模式由权限插件提供审批策略和 /approve、/reject；`wide`/`strict` 模式由核心使用目标同意策略并注册内置 /approve、/reject（仅 target 本人可操作）；批准动作进入待执行队列后由 live gateway 的 `ccb-approved-executor` 后台线程执行（fork Runtime 共享存储、权限插件、审批、dispatch 与原子 ID 状态），主循环不等待内层动作；无后台执行器的独立 Runtime 直接执行队列。
- 工具目录统一在 `ccb_extension::registry`；Tool Registry 支持中立 `ccb:*`、中立高危 `ccb:su`、改良 `<adapter>:<verb>`、raw `<adapter>:raw`。内置工具包含 `ccb:send`、`ccb:query_messages`、`ccb:retry_delivery`、审批相关工具等。
- `ccb:query_messages` 只读查询 MergedRoom 历史，权限字符 `r`；过滤为递归 AST（`and`/`or`/`not`/比较/`in`/`contains`），深度 ≤ 8、节点 ≤ 64、`in` 值 ≤ 32、`contains` 长度 ≤ 256；由核心编译为固定字段参数化 SQLite 查询，不接受原始 SQL/OData。游标 `before_seq`/`after_seq` 为 `seq` 开区间；`deliveries` 仅在 `include_deliveries=true` 时出现。`reply_to` 字段匹配消息的任一 canonical 引用目标（`reply_to` 与 `reply_to_message_ids` 合集，旧数据仅 `reply_to` 时兼容）：`eq`/`in`/`contains` 为存在任一目标匹配，`ne` 为没有任何目标匹配，无引用消息按空字符串兼容；排序比较仅支持 `seq`。