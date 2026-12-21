# 部署与运行

本文说明如何把 `ccb-gateway` 接到真实 OneBot 平台账号与 ACP Agent 上。
示例配置里的 `<...>` 全部是占位符；真实 token 只放在本机配置文件中，权限设为 `600`，
不要提交进仓库。

## 组成与链路

一个网关进程拉起若干独立适配器子进程，并提供一个 MCP 回连入口：

1. **OneBot 11 适配器进程**：网关通过 `[[adapters]]` 拉起独立的
   `ccb-adapter-onebot` 子进程，它用桥接账号连接 OneBot WebSocket 服务，
   收群聊/私聊事件，并通过同一连接发送 `send_group_msg` / `send_private_msg`。
   房间 ID 形如 `<account>:group/<群号>` 或 `<account>:private/<用户号>`；
   `account` 与 `adapter_id` 默认都是 `qq`。
2. **ACP Agent 适配器进程**：网关通过 `[[adapters]]` 拉起独立的
   `ccb-adapter-agent-acp` 子进程（每个 Agent 一份自己的 TOML 配置），
   它再按配置的 `argv` 启动 ACP Agent
   （JSON-RPC 2.0 over stdio，`protocolVersion = 1`），
   在 `session/new` 时把本地 MCP 工具面注入给 Agent，并向其推送房间投递。
   虚拟房间 `room_id` 到 ACP `sessionId` 的映射和会话选项由该适配器保存在自己的
   SQLite 数据库中，与 CCB core 的数据库物理分离。
3. **MCP 回连入口**：网关在 `127.0.0.1` 监听一个临时端口，生成一次性随机 token，
   通过环境变量 `CCB_GATEWAY_MCP_ENDPOINT` / `CCB_GATEWAY_MCP_TOKEN` 注入每个
   `[[adapters]]` 子进程。ACP 适配器在 `register` 消息里声明
   `(room_id, sender_id)` 身份绑定，再把这些值翻译为
   `CCB_MCP_ENDPOINT` / `CCB_MCP_TOKEN` / `CCB_AGENT_ROOM_ID` / `CCB_AGENT_SENDER_ID`
   传给 Agent 的 `ccb-mcp-stdio`。Agent 调 `tools/list`、`tools/call` 时，
   网关按适配器注册的绑定校验 `room_id` / `sender_id`，再执行 `ccb:*` 工具。
4. **外部插件进程**：网关通过 `[[plugins]]` 拉起独立的插件进程，协议为 stdio
   行分隔 JSON（`ccb_proto::plugin_wire`，`PLUGIN_WIRE_VERSION = 1`）。插件启动后的
   第一条有效消息必须是 `manifest`；`permission.mode = "plugin"` 时，网关把
   `permission.authority` 指向的插件作为权限权威，判定、审批策略和批准人实时校验
   都转发给该进程。声明 `tool` 能力的插件会在 manifest 里列出工具，网关登记进
   统一 Tool Registry，工具调用时转发给插件执行。声明 `command` 能力的插件在
   manifest 的 `commands` 列表里声明 `{pattern, handler}` 指令拦截器，网关按指令名
   精确匹配后把 `InvokeCommand` 转发给插件；插件只返回 `Reply`、`Approve` 或
   `Reject` 动作，公开回复发布与审批状态机（pending、TTL、快照、一次性消费）仍由
   网关/core 执行。`/approve` 不再由网关硬编码，而是由插件 manifest 声明。
   权限插件崩溃、超时或返回错误时判定回落 `strict` 并使 pending 审批失效。网关同时
   监督插件进程：检测到退出后按退避策略自动重启，重启前/期间调用插件显式报错并保持
   fail-closed；重启后校验 manifest 与首次一致，不一致则关闭新进程并继续退避。

`core` 不知道平台或 Agent 类型：事件先转成规范入站消息，再进入房间/去重/指令/MergedRoom
路由；Agent 调用工具的结果也走同一套 Action / outbox。适配器在注册、入站消息和
`update_room` 中上报房间展示名/头像与发送者昵称/群名片/头像；头像以带标签的表示集合
`AvatarSet` 上报（`blob` 字节快照或 `public_url` 公网地址）。core 将名称与头像快照落库：
字节按 SHA-256 去重到 `avatar_blobs`，公网 URL 按 URL 内容 SHA-256 去重到 `avatar_urls`，
快照与房间只保存 `AvatarRef` 短引用（`Blob { hash, media_type }` / `PublicUrl { hash }`）。
消息引用对应快照 ID，投递时按该消息对应的历史快照组装请求（`origin_room_name`、
`sender_name`），并把 `origin_room_avatar`、`sender_avatar` 展开为 `AvatarRepresentation`
表示集合（`Blob { hash, media_type }` 或 `PublicUrl { url }`），不按时间反查最新资料，
也不要求消费方理解来源平台。来源归属与消息本体分离：适配器先单独发送一条归属消息，再发送
正文/附件消息，不把归属拼进正文。归属文本由 `ccb_proto::port::attribution_text` 统一生成：
`[房间名(room_id)/发送者名(sender_id)]`，名称缺失时该侧只显示 `(完整 ID)`，
不出现空括号；一次投递同时属于多个 MergedRoom 时（来源房间与目标房间共同属于多个）在归属后
追加 `@M1,M2`（按 ID 排序），只属于一个时不显示。归属发送失败时不再发送正文/附件。
平台差异只在适配器内部处理：Discord 给归属消息加 spoiler 遮罩，并支持把文字与附件放在同一条
正文消息；OneBot 不支持文字与文件混发，拆成归属消息、正文消息与逐个文件上传动作。
新增平台适配器或 Agent 适配器只需提供新的独立进程与配置，不需要修改或
重新编译 `ccb-gateway`。

所有适配器的连接与房间配置统一登记在网关配置的 `[[adapter_connections]]` /
`[[adapter_rooms]]`（见下文），网关启动时写入 CCB 数据库，适配器通过网关注入的
`CCB_ADAPTER_CONFIG_DB` / `CCB_ADAPTER_ID` 只读加载；未登记连接时适配器回落启动参数或
`--config` 独立运行。运行期修改数据库中的 `runtime_config` 与这两张表会触发热更新，
无需重启网关进程。

核心状态（房间、消息、投影、投递）以及审批快照、审计日志持久化在 `database_path`
指向的 SQLite 数据库里，默认 `state/ccb.sqlite3`；ACP 会话映射与选项由 ACP Agent
适配器持久化在它自己配置的 `session_db_path`（默认 `state/agent_sessions.sqlite3`）；
OneBot 适配器的投递策略保存在 `--state-db` 指定的自有 SQLite（建议如
`state/onebot.sqlite3`）。这些数据库物理分离、各自维护 schema，目录不存在时启动会自动创建。

审批与审计的恢复语义：

- pending 审批票据及其原请求快照跨重启恢复，TTL 按原签发时间继续计算；恢复时已过期的
  直接标为 expired。
- 已批准、已拒绝、已过期、已失效的票据保持终态，重启后重复批准/拒绝不会重新打开。
- 已批准但尚未执行的待执行队列不持久化，进程重启后不会自动补执行，票据仍保持已消费。
- 审计日志只追加，重启后加载已有记录并接续 `audit-N` 编号；工具请求的 `req-N` 编号
  也会从已持久化的审批/审计记录恢复，避免新请求与历史记录冲突。
- 持久化写入失败时审批变更回滚并向调用方报错，不把未落盘的状态当成成功。

## 准备 OneBot 账号

在 OneBot 实现（如 SnowLuma）里准备两个账号时，推荐分工：

- **桥接账号**：`ccb-adapter-onebot` 以它连接 OneBot WebSocket；它负责接收群消息，
  并在投递时以它的身份向群发送消息。`[[adapters]]` 中传给 `ccb-adapter-onebot` 的
  `--account`、`--url` 与 `CCB_ONEBOT_TOKEN` 要对应这个账号。
- **测试发送账号**（可选）：用于模拟另一个群成员发消息，可走该账号的 HTTP API 发送。

同一账号的 OneBot WebSocket 会话同时只给一个网关进程使用；重启前先停掉旧进程，
否则会出现重复连接/鉴权失败。桥接账号需要已经被拉进目标群。

## 配置 `gateway.toml`

模板见 [`deploy/gateway.example.toml`](../deploy/gateway.example.toml)。字段说明：

| 字段 | 说明 |
| --- | --- |
| `bridge_id` | 网桥标识，默认 `bridge-1` |
| `poll_interval_ms` | 主循环轮询间隔，默认 `50` |
| `flush_interval_ms` | outbox 定时 flush 间隔，默认 `1000` |
| `database_path` | CCB 核心状态 SQLite 路径，默认 `state/ccb.sqlite3` |
| `mcp_listen` | MCP 回连监听地址，默认 `127.0.0.1:0`（临时端口） |
| `config_mode` | `managed`（默认）每次启动用配置覆盖数据库拓扑与适配器配置；`mutable` 首次启动写入数据库，之后以数据库为准 |
| `[[rooms]]` | 平台房间登记：`id`（如 `qq:group/<group-id>`）、`adapter_id`（与适配器进程的 `adapter_id` 一致）、可选 `capabilities` |
| `[[adapter_connections]]` | 适配器连接配置：`id`、`adapter_id`、`settings`（对网关不透明的 JSON，由适配器自己解释，如 token/ws 地址） |
| `[[adapter_rooms]]` | 适配器房间配置：`room_id`、`adapter_id`、`connection_id`、`settings`（不透明 JSON，如 Webhook URL）；网关是唯一写者，适配器只读加载 |
| `[[merged_rooms]]` | 广播域：`id` 与成员房间列表 `rooms`；成员可以混平台房间与 Agent 房间 |
| `[[adapters]]` | 外部适配器子进程：`adapter_id`、`command`、可选 `args`、`env`、`cwd`、`startup_timeout_secs`（默认 5）、`deliver_timeout_secs`（默认 10） |
| `[[plugins]]` | 外部插件子进程：`plugin_id`、`command`、可选 `args`、`env`、`cwd`、`startup_timeout_secs`（默认 5）、`request_timeout_secs`（默认 5） |

### 外部适配器进程

`[[adapters]]` 用于启动独立进程形式的适配器，协议为 stdio 行分隔 JSON（`ccb_proto::adapter_wire`，
当前 `ADAPTER_WIRE_VERSION = 5`）：
进程启动后的第一条有效消息必须是 `register`（带协议版本号、`adapter_id`、房间清单
`rooms`、MCP 身份绑定 `senders`，以及可选的房间展示资料 `room_profiles` 和绑定上的
`profile`），之后通过 `ingest`（可携带发送者资料 `sender_profile`）上报入站消息、
通过 `update_room` 更新所属房间的名称/头像，并接收 `deliver` 请求与返回 `DeliverResult`。
适配器上报的 `avatar` 是 `AvatarSet<AvatarInput>`：`Blob { media_type, data_base64 }`
或 `PublicUrl { url }`；`update_room`、注册的 `room_profiles` 与入站/注册的发送者资料
都接受同一形状。快照只保存引用，投递请求中的 `origin_room_avatar` / `sender_avatar`
是已展开的 `AvatarSet<AvatarRepresentation>`，其中 `PublicUrl { url }` 已由 core 从
`avatar_urls` 按引用 hash 查表填充，网关不解释具体平台的头像存储。需要字节快照的
适配器可在投递期间发送 `FetchAvatar { request_id, hash }`，网关在同步投递循环内从仓库
读取 `avatar_blobs` 并以 `AvatarBlob { request_id, result: Ok(AvatarData) }`（base64 字节）
回复；查无此 hash 或读库失败返回 `Err`。`public_url` 不经过 `FetchAvatar`。
网关校验 `update_room` 只能更新该适配器登记的房间，且不能修改房间所属 `adapter_id`；
运行期资料更新校验失败时记录错误并忽略该次更新，不中断网关；注册阶段资料不合法则启动失败。
适配器进程自行负责平台连接、房间标识与自有状态存储；网关只按 `adapter_id` 路由投递，
不依赖具体适配器实现。

### 规范消息内容模型

`Message.content` / `DeliverRequest.content` 是平台无关的规范内容（契约与解析集中在
`ccb_proto::content`），适配器只按段语义渲染，不消费其他平台的私有结构：

- 纯字符串等价于纯文本；对象形态为 `{"text": "<纯文本摘要>", "segments": [...]}`。
  `text` 用于 `content.text` 查询与纯文本消费者，`segments` 保持原顺序与结构语义。
- 规范段：`text`、`at`（`target` / `all`）、`quote`（`message_id`）、
  `image`（`url`，可选 `name` / `mime` / `width` / `height` / `size`）、
  `file`（`url` 与 `path` 二选一，可选 `name` / `mime` / `size`）、
  `opaque`（`platform` + `payload`，平台私有兜底）。
- 内容对象只接受上述顶层字段（`text` / `segments`），未知顶层字段（例如旧误用的 `files`）
  会解析失败；`ccb:send` 在调用工具时即校验内容，不合法直接返回参数错误。
- 文件媒体契约：`file.url` 必须是 http(s) 地址；`file.path` 必须是适配器本机可读的绝对路径；
  消费适配器必须自己读取或下载字节并以目标平台方式上传为附件（不能只把路径当文本发送）。
  OneBot 在发送任何动作前逐个准备文件，任一文件不可读或中继失败则整次投递返回不可重试失败、
  不会只发文字却报告成功；Discord 在单条消息内上传，文件失败按链接/不可用占位降级。
  `name` 缺省时用文件名或路径末段，`mime` 缺省时按二进制流处理。
- OneBot 常跑在 podman/docker 容器里，看不到宿主机文件系统。文件中继按**连接**
  配置：在 `adapter_connections.settings` 写 `file_relay_base`（容器内可达的暴露地址，
  如 `http://host.containers.internal:3131`）的连接会把 `file.path` 先复制到本机
  `--file-relay-dir` 并换成 `{file_relay_base}/f/<token>/<文件名>` 的短期只读 URL
  再交给 `upload_*_file`；未写 `file_relay_base` 的连接不中继，本地路径原样透传
  （适合同机裸跑或共享文件系统）。`file.url` 始终原样透传，由 OneBot 自行下载。
- 未来新增的段类型对旧适配器是未知段：消费方必须降级为占位文本
  （如 `[未知消息段: video]`），不能让整条投递失败；`opaque` 只在来源平台适配器还原，
  其他适配器同样占位降级（如 `[qq 消息段: face]`）。
- 图片媒体契约：`image.url` 是投递时可由任意 CCB 适配器直接 GET 的 http(s) 地址
  （允许来源平台的短期签名 URL）。消费适配器必须**自己下载字节**再以目标平台方式上传，
  不假设目标平台服务器能抓取来源 URL；下载失败时回落为原 URL（如 Discord embed）或
  文本占位，且不影响整条投递成功。平台私有引用（如 QQ 的 `base64://` 或本地路径）
  不作为规范图片段，保留为 `opaque` 并降级为占位文本。
- 纯文本消费者（Agent prompt、唤醒条件匹配）使用 `ccb_proto::content::render_text`：
  图片渲染为 `[图片: url]`，引用为 `[引用: id]`，不透明/未知段渲染为占位文字。

当前各适配器映射：

| 适配器 | 入站 | 出站 |
| --- | --- | --- |
| OneBot | `text` / `at` / `reply`→`quote` / `image`（仅 http(s) URL，否则 `opaque`）；`file`（仅 http(s) URL，否则 `opaque(qq)`）；其他段保留为 `opaque(qq)` | 先发独立归属消息（普通文本）；再发正文消息（纯文字/提及，不含归属，也不混文件）；`file` 段逐个以 `upload_group_file` / `upload_private_file` 上传（本地路径先经文件中继换成容器可访问 URL，http(s) URL 原样透传）；`opaque(qq)` 原样还原，其他平台的 `opaque` 与未知段降级为文本占位 |
| Discord | 文本 + `attachments`：图片 → `image` 段、非图片附件 → `file` 段；忽略无 http(s) URL 的附件 | 先发独立归属消息（`||...||` spoiler）；正文消息合并文字/提及与图片、文件附件（multipart `files[n]`，合计 ≤ 24 MiB、单文件 ≤ 8 MiB），图片下载失败回落 `embeds[].image.url`，文件不可读/下载失败回落正文链接占位 |
| ACP Agent | — | `render_text` 作为投递正文，图片以 `[图片: url]` 告知 Agent，文件以 `[文件: 名称 来源]` 告知 Agent |

### 运行期热更新

网关在每个轮询周期读取数据库中的 `runtime_config("gateway")`、
`runtime_config("permission")` 以及 `adapter_connections` / `adapter_rooms`，按内容指纹
检测变化（`config_mode = "managed"` 只在启动时用文件覆盖数据库，运行期同样以数据库为准）：

- 适配器连接/房间的 `settings` 变化时，网关向该 `adapter_id` 的适配器进程发送
  `reload_config`；适配器重新读取数据库，返回新的注册信息（房间、MCP sender 绑定、
  房间资料）与 `restart_required`。
- `restart_required = false` 时适配器就地更新：OneBot 复用 URL/token 未变的连接，
  变化的连接重建 WebSocket；Discord 更新房间集合、Webhook 与超时，Bot Token 变化时重启
  Gateway 线程；ACP 的房间展示名等非进程配置变化直接更新，`argv`/`cwd`/`env` 等进程配置
  变化返回 `restart_required = true`，由网关关闭旧进程并用新配置重启。
- 网关校验适配器返回的注册信息并重建房间/MergedRoom/MCP sender 拓扑；已有房间的名称与
  头像资料保留，新注册的 `room_profiles` 会写入资料快照。重启后的新注册按当前配置接受，
  不再要求与首次注册的房间集合一致。
- `runtime_config("permission")` 变化时重新校验并替换权限配置与权限插件句柄
  （`mode = "plugin"` 需要已配置且声明 `permission` 能力的插件）。
- 适配器重载失败或注册被拒绝时，网关关闭该适配器并按退避策略重启，使其在启动时重新读取
  数据库配置；网关只记录一次相同错误，不阻塞其他适配器与主循环。

适配器热更新会改变 `settings` 时，数据库写入应是完整替换而不是部分提交，避免适配器读到
中间状态。

适配器返回 `DeliverResult::Sent` 后若后台执行失败（例如 ACP 会话加载或 prompt 失败），
可再发送 `delivery_update`（带 `message_id`、`target_room_id` 与 `DeliverOutcome`）。
网关校验目标房间归属后把投递状态更新为 `failed`、`unknown` 或 `skipped` 并保留错误/跳过原因，
不会自动重试已进入终态的投递；不发送 `delivery_update` 的适配器保持原有同步结果行为。
`unknown` 表示适配器无法确认消息是否已经送出（可能已送达也可能没有）；迟到确认仍可通过
`delivery_update` 纠正为 `sent` 或 `failed`，但网关默认不自动重试。确认需要重发某条
`unknown` 投递时，可调用内置工具 `ccb:retry_delivery`，参数为 `message_id` 与
`target_room_id`；该工具只允许把 `unknown` 重新入队为 `pending`，其他状态返回冲突，
调用照常经过权限判定与审计。

`DeliverOutcome::Skipped`（`DeliveryStatus::Skipped`，带 `skip_reason`）表示目标适配器按
自身策略明确未呈现/触发，不是发送失败。core 仍保存所有规范消息、MergedRoom 投影和投递记录；
`skipped` 是终态：迟到 `sent`/`failed` 更新会被忽略，不自动重试，`ccb:retry_delivery` 返回冲突。
适配器也可以在后台通过 `delivery_update` 把已回 `Sent` 的投递纠正为 `Skipped`。

### Agent 查询历史消息 `ccb:query_messages`

内置只读工具 `ccb:query_messages` 供 Agent 通过 MCP 查询 MergedRoom 历史消息，
不需要修改或重新编译 `ccb-gateway`。工具描述符为 Neutral 层、Class A，权限字符为 `r`；
`permission.mode = "strict"` 时需要把 `"r"` 加入 `strict.allowlist`（或由管理员放行），
所有调用照常写入审计日志。

查询范围与权限：

- 只返回投影到目标 `merged_room_id` 的消息。`ccb:send` 按调用者源房间所属的全部
  MergedRoom 投影到集合历史并广播，因此发送的消息会进入对应集合历史并可被查到。
- 调用者（MCP 绑定的 `room_id`）必须属于请求的 `merged_room_id`，否则返回
  `room_not_in_merged_room`；MCP 的 `(room_id, sender_id)` 绑定校验与其它工具一致。
- 查询只读，不会写消息、投递或改变任何状态。被适配器记为 `Skipped` 的消息仍在集合历史中，
  可以正常查到；传 `include_deliveries = true` 时会返回每条消息的投递记录（含
  `status`、`skip_reason` 等）。适配器本身不负责历史查询。

参数：

```json
{
  "merged_room_id": "fake-target",
  "filter": {
    "op": "and",
    "clauses": [
      {
        "op": "or",
        "clauses": [
          {"op": "eq", "field": "speaker", "value": "alice"},
          {"op": "contains", "field": "content.text", "value": "公告"}
        ]
      },
      {
        "op": "not",
        "clause": {"op": "eq", "field": "origin_room_id", "value": "qq:group/<group-id>"}
      }
    ]
  },
  "order": "desc",
  "limit": 20,
  "before_seq": null,
  "after_seq": null,
  "include_deliveries": true
}
```

- `merged_room_id` 必填；`order` 为 `"asc"` 或 `"desc"`（默认 `"desc"`）；`limit` 为
  1–100（默认 20）；`before_seq` / `after_seq` 为 `seq` 开区间游标；`include_deliveries`
  默认 `false`。
- `filter` 是递归 AST，支持 `and` / `or` 任意嵌套 `not` 以及相互嵌套：
  - `{"op":"and","clauses":[...]}`、`{"op":"or","clauses":[...]}`（列表非空）
  - `{"op":"not","clause":{...}}`
  - 比较：`{"op":"eq"|"ne"|"gt"|"gte"|"lt"|"lte","field":...,"value":...}`
  - 集合：`{"op":"in","field":...,"value":[...]}`
  - 子串：`{"op":"contains","field":...,"value":"..."}`（大小写敏感）
- 字段：`seq`（整数）、`message_id`、`origin_room_id`、`speaker`、`native_message_id`、
  `reply_to`、`content.text`（取字符串内容或 `content.text` 字符串；其它内容形状视为空串）。
  `gt`/`gte`/`lt`/`lte` 仅支持 `seq`；`contains` 仅支持字符串字段。
- 限制：过滤树深度 ≤ 8、节点数 ≤ 64、`in` 值个数 ≤ 32、`contains` 值长度 ≤ 256 字符；
  过滤对象与参数中的未知字段会直接报错。缺失的可选字符串字段（如无 `reply_to`）按空串比较。
- 返回 `{"messages":[{"seq":...,"message":{...},"deliveries":[...]}],"has_more":...}`；
  `deliveries` 仅在请求时出现。`has_more = true` 时，`desc` 返回 `next_before_seq` 作为下一页
  `before_seq`，`asc` 返回 `next_after_seq` 作为下一页 `after_seq`。
- 查询由核心编译为固定字段、参数化的 SQLite 查询，不接受原始 SQL/OData 字符串；过滤语法
  （未来若增加 OData/RSQL 前端）与执行/存储层分离。当前 `Message` 尚无时间戳字段，因此暂不
  提供按时间过滤或中文全文检索。

网关会监督外部适配器进程：检测到进程退出后按退避策略自动重启（初始 500ms，
每次失败翻倍，上限 10s；重启成功后重置）。重启后的适配器必须重新注册，且房间集合
与 MCP sender 绑定必须与初次注册一致，否则网关关闭新进程并继续退避。重启窗口内
路由到该适配器的投递保持 `pending`，重启成功后自动 flush；投递请求写入后若进程退出、
断开或超时，结果记为 `unknown` 而不自动重试，避免重复发送（后续确认或显式
`ccb:retry_delivery` 与上文相同）。插件进程采用同样的退避策略重启（初始 500ms，
上限 10s），并校验重启后的 manifest 能力声明与首次一致；不一致时保持不可用并继续
退避。当前不做健康检查与热重启。

- OneBot 适配器：`ccb-adapter-onebot` 接受
  `--adapter-id <id>`、`--account <account>`、`--url <ws-url>`、`--rooms <room1,room2>`、
  `--state-db <path>`（可选，适配器自有 SQLite 投递策略库）、`--send-timeout-ms <ms>`，
  以及头像选项 `--avatar-size <40|100|140|640>`（默认 `640`）、`--avatar-ttl-secs <秒>`
  （默认 `3600`）、`--avatar-timeout-ms <毫秒>`（默认 `3000`）、
  `--avatar-mode <blob|public-url|both>`（默认 `blob`）、`--no-avatars`（禁用头像），
  以及文件中继参数：是否启用及容器看到的暴露地址在连接 `settings.file_relay_base`
  （容器内可达地址，如 `http://host.containers.internal:3131`；不写则该连接不中继），
  适配器进程级仅保留共享服务端选项 `--file-relay-listen <host:port>`（默认 `0.0.0.0:3131`）、
  `--file-relay-dir <目录>`（默认 `--state-db` 同目录的 `relay/`）与
  `--file-relay-max-bytes <字节>`（默认 4 GiB），仅当至少一条连接设置 `file_relay_base`
  时才启动监听；数据库模式下不接受进程级 `--file-relay-base`（会报错提示改用连接配置），
  独立单连接模式仍可用 `--file-relay-base <容器可访问的桥地址>` 开启中继；
  令牌通过环境变量 `CCB_ONEBOT_TOKEN` 传入（不要把真实 token 写进仓库）。
  若该适配器在 `[[adapter_connections]]` 中登记了连接（`settings.account`、`settings.url`、
  可选 `settings.token`），则从 `[[adapter_rooms]]` 读取各连接绑定的房间清单并忽略
  `--rooms`/`--account`/`--url`/`CCB_ONEBOT_TOKEN`；未登记时使用上述启动参数与环境变量。
  数据库模式支持一个适配器进程同时维护多条 OneBot 连接（每个连接一条独立正向 WS，
  按 `adapter_rooms.connection_id` 把目标房间路由到对应连接，事件按连接的 `account`
  前缀解析），适合桥接多个 OneBot 账号；房间不能跨连接重复。
  它注册的房间必须使用 `<account>:` 前缀，例如 `qq:group/<group-id>`。
  群房间名称通过 SnowLuma 的 `get_group_info`（失败时尝试 `get_group_info_ex`）读取
  `group_name`，私聊房间名保持缺失并回退显示房间 ID，私聊房间头像使用对方 QQ 的个人头像；
  入站消息优先使用 `sender.card`/
  `sender.nickname`（群聊群名片优先，空则昵称），缺失时分别用 `get_group_member_info` /
  `get_stranger_info` 补齐。头像没有平台版本字段，按 QQ 号从 qlogo CDN 获取
  （群头像 `https://p.qlogo.cn/gh/<群号>/<群号>/<size>`，个人头像
  `https://q1.qlogo.cn/g?b=qq&nk=<QQ>&s=<size>`），按 TTL 刷新并用
  `If-None-Match` / `If-Modified-Since` 做条件请求；下载失败保留旧头像或降级为无头像，
  相同头像内容在 core 按 SHA-256 去重。群名/头像变化通过 `update_room` 上报。
  `--avatar-mode blob` 上报下载到的字节；`public-url` 直接上报上述 qlogo 公网 URL、
  不做 HTTP 下载；`both` 同时上报两种表示，由消费方按偏好选择。群头像与发送者头像
  使用同一套表示模型。
  配置 `--state-db` 后可用同一二进制管理按目标房间生效的投递策略（默认 `all`）：

  ```bash
  ./target/debug/ccb-adapter-onebot --state-db state/onebot.sqlite3 \
    --set-policy qq:group/<group-id>=mention_all_only
  ./target/debug/ccb-adapter-onebot --state-db state/onebot.sqlite3 \
    --get-policy qq:group/<group-id>
  ```

  策略保存在适配器 SQLite 的 `onebot_delivery_policies` 表，投递时实时读取，修改后无需重启
  适配器进程。`mention_all_only` 只允许规范内容含 `@全体` 段
  （`{"type":"at","all":true}`，或 `target` 为 `all`）的消息；其余消息在建立连接/发送前
  直接返回 `Skipped` 与原因，桥接账号不会发出该消息。策略库读取失败时投递显式报错且不发送。
  出站按平台能力拆分发送，统一先发独立归属文本消息：若有非文件段再发一条正文消息；
  `file` 段逐个上传为文件消息（`upload_group_file` / `upload_private_file`，群聊/私聊按目标
  房间类型选择）。文件先全部准备（本地路径校验可读并复制进文件中继，http(s) URL 原样透传），
  任一文件准备失败则整次投递返回不可重试失败且不发送任何动作，不会只发文字却报告成功。
  SnowLuma 在 podman 容器内时，在该连接 `settings` 加
  `file_relay_base = "http://host.containers.internal:3131"`（服务监听默认
  `0.0.0.0:3131`；同适配器下其它非容器连接不写该项即可原样透传本地路径），
  即可让容器取回宿主机本地文件；中继按 128-bit 随机 token 提供只读 URL，
  保留 24 小时并自动清理过期文件。返回 `native_id` 优先取正文消息
  ID，纯文件/纯归属时取对应动作 ID。入站非图片附件若为 http(s) URL 映射为规范 `file` 段。
- ACP Agent 适配器：`ccb-adapter-agent-acp` 优先读取网关注入的
  `CCB_ADAPTER_CONFIG_DB` / `CCB_ADAPTER_ID` 对应数据库配置（每个 Agent 一条连接与一个
  房间）；未登记时回落独立运行 `--config <agent-acp.toml>`，模板见
  [`deploy/agent-acp.example.toml`](../deploy/agent-acp.example.toml)。
- Discord 适配器：`ccb-adapter-discord` 出站走频道 Webhook，入站用 Bot Token 连 Discord
  Gateway WebSocket（`GUILD_MESSAGES` + `MESSAGE_CONTENT` intent）。网关启动适配器时通过
  `CCB_ADAPTER_CONFIG_DB` / `CCB_ADAPTER_ID` 让它只读加载数据库里的 `adapter_connections`
  （`settings.bot_token`、可选 `settings.avatar_url_template`、可选
  `settings.avatar_preference`、R2 图床字段、`settings.timeout_ms`）
  与 `adapter_rooms`（每房间 `settings.webhook_url`，可映射到不同频道 Webhook），因此一个适配器
  可同时维护多个频道房间；只有该 `adapter_id` 在 `[[adapter_connections]]` 中登记时网关才注入
  这两个环境变量，未登记时适配器回落到启动参数/环境变量。`room_id` 形如
  `discord:channel/<channel_id>`。独立运行/测试时仍可用
  `--adapter-id <id>`、`--rooms <room1,room2>`、`--avatar-url-template <模板>`、
  `--avatar-preference <标签列表>`、`--timeout-ms <毫秒>`（默认 10000），以及环境变量
  `CCB_DISCORD_WEBHOOK_URL`（单 Webhook
  应用于所有 `--rooms`）和 `CCB_DISCORD_BOT_TOKEN`（启用入站）。真实 token/Webhook URL
  不要写进参数、仓库或日志。
  Discord 头像可选走 Cloudflare R2 公共桶：连接 `settings` 配置 `r2_endpoint`
  （`https://<account-id>.r2.cloudflarestorage.com`，可带路径前缀）、`r2_bucket`、
  `r2_public_base_url`（公共访问域名或 R2.dev 地址，生成 `<base>/avatars/<hash>`），
  以及 `r2_access_key_id` / `r2_secret_access_key`；凭证也可用环境变量
  `CCB_DISCORD_R2_ACCESS_KEY_ID` / `CCB_DISCORD_R2_SECRET_ACCESS_KEY` 提供，独立运行时其余
  R2 字段同样支持 `CCB_DISCORD_R2_ENDPOINT`、`CCB_DISCORD_R2_BUCKET`、
  `CCB_DISCORD_R2_PUBLIC_BASE_URL`。仅配置部分 R2 字段会启动失败。消费 `blob` 表示且
  未配置模板时，适配器向网关发 `FetchAvatar` 取字节，按 `avatars/<hash>` 以 SigV4
  `PUT` 到 R2（`Content-Type` 使用头像 `media_type`），并在内存缓存 `hash -> URL`；
  上传或取头像失败不阻塞消息，继续尝试后续头像偏好，全部失败才省略该条 `avatar_url`，
  并在下次同 hash 投递时重试未缓存的上传。
  Discord 按 `avatar_preference` 顺序选择投递请求中已有的头像表示标签，默认
  `public_url,blob`：`public_url` 直接作为 Webhook 的 `avatar_url`，不触发
  `FetchAvatar` 或 R2 上传；`blob` 优先套用 `avatar_url_template`，否则走 R2 上传；
  某表示不可用或上传失败时继续尝试后续偏好，全部失败则省略 `avatar_url`。配置
  `avatar_url_template` 时它对 `blob` 表示生效（手动覆盖 R2）；只消费 `blob` 时可使用
  `--avatar-preference blob` / 连接 `settings.avatar_preference = "blob"`。
  R2 侧需先创建 bucket、启用公共访问（Public Development URL 或自定义域绑定）并创建仅限
  该 bucket 的 Object Read & Write API token；这些值只放本地 600 配置文件或环境变量。
  出站把每次 `DeliverRequest` 拆成两条独立 Webhook 消息，均使用发送者展示名作为 `username`
  （去掉控制/格式字符与 `@#:\` 等 Discord 禁用字符，清洗后为空或包含 `discord`/`clyde`
  时回退 `speaker` ID，截断到 80 字符）并按偏好带 `avatar_url`：先发归属消息，`content`
  仅为 `||[房间名(room_id)/发送者名(sender_id)]||`（内部 `|` 替换为全角 `｜`；多个共同
  MergedRoom 时归属后加 `@M1,M2`）；再发正文消息，`content` 为去除了来源归属的正文/提及/
  未知段占位（总长截断到 2000 字符，空正文不写 `content` 字段），文字与附件合并在同一条
  Webhook 请求里。规范 `image` / `file` 段最多合计 10 个：适配器自行下载图片或读取/下载
  文件字节后以 multipart `files[n]` 附件上传（`payload_json` 中登记 `attachments`；单文件
  ≤ 8 MiB、合计 ≤ 24 MiB），图片失败或超限回落 `embeds[].image.url`，文件失败回落正文
  `[文件: 名称](url)` 或 `[文件不可用: 名称]`。归属发送成功后再发正文，`native_id` 取正文
  消息 ID（无正文时取归属消息 ID）；归属发送失败则直接返回失败且不发正文。
  头像按偏好消费 `sender_avatar` 表示集合：`public_url` 直接使用；`blob` 在配置模板时按
  占位符 `{sender_id}`、`{avatar_hash}`、`{avatar_media_type}` 生成 `avatar_url`（需指向
  可公网访问的头像地址），否则在启用 R2 时向网关 `FetchAvatar` 取字节并上传后补充
  R2 的 `avatar_url`。发送请求带 `?wait=true`，返回消息 `id` 作为 `native_id`；
  HTTP 429/5xx 记为可重试 `failed`，其它非 2xx 记为不可重试 `failed`，传输错误或成功响应
  缺 `id` 记为 `unknown`（不自动重试）；目标房间没有配置 Webhook 时返回 `Skipped`。
  入站上报已注册房间的 `MESSAGE_CREATE` 文本消息与附件：图片附件映射为规范 `image` 段，
  非图片附件（http(s) URL）映射为规范 `file` 段，整体忽略 Bot/Webhook 自身消息、无文本且
  无有效附件的内容与未注册频道；启动时通过 REST 读取频道名与 guild 图标上报房间资料，按作者
  资料缓存头像并上报发送者昵称（`global_name` 优先，其次 `username`）。需要 Bot 在 Developer
  Portal 开启 `MESSAGE_CONTENT` intent 并已加入目标 guild。

### 配置 `[[plugins]]`

外部插件是独立分发的进程，新增或替换插件不需要修改或重编译 `ccb-gateway`。
`plugin_id` 必须与插件在 `manifest` 里声明的 `id` 一致且不能重复。

- 权限插件：`bootstrap.toml` 的 `permission.mode = "plugin"` 要求
  `permission.authority` 指向已配置的 `[[plugins]]` 项，且该插件 manifest 声明
  `permission` 能力；插件负责 `evaluate`、`request_approval` 与
  `validate_approver`。插件在运行中不可用时按 `fallback = "strict"` 回落并令
  pending 审批失效。
- 指令插件：manifest 声明 `command` 能力并列出 `commands`（每项 `pattern` 与
  `handler`；`pattern` 是不含 `/` 与空白的精确指令名，且不能重复声明）。网关启动时
  把各插件的指令注册进 `CommandEngine`，重复指令名会使启动失败。宿主转发指令时带
  上当前审批快照；插件实时判断批准人资格，返回 `handled`（`Reply`/`Approve`/`Reject`）动作后由宿主核对
  pending/TTL/快照/一次性消费，插件无法绕过这些状态机约束。某个插件返回
  `not_handled` 时指令失败而不是静默吞掉。
- 工具插件：manifest 声明 `tool` 能力并列出 `tools`；网关把描述符登记进
  Tool Registry，调用时通过 `call_tool` 转发给插件进程。当前不支持
  `alert`/`config_page` 能力、健康检查与插件热重启。
- 测试用外部插件见 `ccb-plugin-fixture`（声明权限、工具与指令能力，内置
  `/approve`、`/reject`、`/fixture-echo` 示例）；插件 manifest 校验、权限/工具/指令
  调用由 `cargo test --offline -p ccb-plugin-fixture` 覆盖。

### 配置 ACP Agent

网关托管时 ACP 配置登记在 `[[adapter_connections]]`（`settings`：`argv`、可选 `cwd`、
`env`、`permission`、`mcp_command`、`session_db_path`、`initialize_timeout_secs`、
`session_timeout_secs`、`prompt_timeout_secs`、`control_socket`）与 `[[adapter_rooms]]`
（`settings`：`sender_id`、可选 `room_name`、`sender_name`、`instructions`、`prompt_file`、`wake_condition`），
每个 ACP 适配器必须恰好有一条连接与一个绑定到该连接的房间。未在 `adapter_connections`
登记时，适配器可用 `--config <path>` 读取独立 TOML 配置（模板见 `deploy/agent-acp.example.toml`）。

- `wake_condition` 可选，用于控制是否唤醒 Agent：`{ contains_any = ["doubao", "豆包"] }`
  表示消息内容（忽略大小写）包含任意关键词时才投递给 ACP Agent；不匹配的投递由适配器返回
  `Skipped`（`skip_reason` 为唤醒条件未匹配），不创建会话、不调用 ACP，但消息仍保留在
  MergedRoom 历史中，Agent 可通过 `ccb:query_messages` 主动拉取。未配置时所有投递都会唤醒。
- `prompt_file` 可选，运行时读取的 prompt 模板路径（例如 `deploy/agent-prompt.md`）；每次投递
  重新读取文件，修改文案无需重编译或重启。模板支持 `{{agent_name}}`、`{{room_id}}`、
  `{{sender_id}}`、`{{room_display}}`、`{{merged_rooms}}`、`{{wake}}`、`{{instructions_block}}`、
  `{{delivery}}` 占位符。未配置时退回仅发送 `[房间/发送者] 内容` 的旧格式。
- `instructions` 可选，附加到 prompt 的自定义说明。默认模板 `deploy/agent-prompt.md` 已包含
  Agent 身份（聊天与自然语言任务处理）、虚拟房间、当前 MergedRoom、`ccb:send` 发言方式、
  `ccb:query_messages` 上下文/未投递消息拉取方式以及唤醒规则；`ccb:send` 是延迟工具时
  提示先 `tool_search` 再 `execute_defer_tool`。

独立 TOML 配置字段：

| 字段 | 说明 |
| --- | --- |
| `adapter_id` | 必须与网关 `[[adapters]]` 中该项的 `adapter_id` 一致 |
| `room_id` | 提供给 CCB/MergedRoom 的稳定虚拟房间号，如 `agent:doubao/room-1` |
| `sender_id` | 该 Agent 通过 MCP 调工具时使用的 sender 身份 |
| `room_name` | 可选，虚拟房间展示名；缺失时投递来源显示 `(房间 ID)` |
| `sender_name` | 可选，Agent 发送者展示名；缺失时投递来源显示 `(sender ID)` |
| `instructions` | 可选，附加到 ACP prompt 的自定义说明 |
| `prompt_file` | 可选，运行时读取的 prompt 模板路径；默认模板见 `deploy/agent-prompt.md` |
| `wake_condition` | 可选，唤醒条件；例如 `{ contains_any = ["doubao", "豆包"] }`，不匹配则 `Skipped` |
| `argv` | 启动 ACP Agent 的命令与参数，例如 `multi-instance doubao-cli 1 ... acp serve` |
| `cwd` | 可选，ACP Agent 工作目录 |
| `env` | 可选，传给 ACP Agent 子进程的环境变量表 |
| `permission` | `allow` 或 `reject`，自动同意或拒绝 ACP 的 `session/request_permission` |
| `mcp_command` | 可选，`ccb-mcp-stdio` 路径；缺省在适配器二进制同目录、上一层目录或 `PATH` 查找 |
| `session_db_path` | ACP 会话映射与选项 SQLite 路径，默认 `state/agent_sessions.sqlite3` |
| `control_socket` | 可选，在线控制 Unix socket 路径；配置后适配器启动时监听，权限设为 0600，退出时清理 |
| `initialize_timeout_secs` | 可选，ACP `initialize` 超时，默认 30s |
| `session_timeout_secs` | 可选，`session/new` / `load` / 选项设置超时，默认 120s |
| `prompt_timeout_secs` | 可选，`session/prompt` 超时，默认 300s |

注意：

- 适配器注册的房间在 `[[merged_rooms]]` 链接前登记，因此 `[[merged_rooms]]` 可以直接引用
  ACP 适配器或 OneBot 适配器注册的房间；引用了未登记房间仍会启动失败。
- 一个 `[[adapters]]` 的 `adapter_id` 不能重复；适配器不能注册已被其它适配器占用的房间。
- Agent 的 `argv` 必须启动支持 ACP `protocolVersion = 1` 的子进程。
  例如可用的 ACP 启动方式之一是 `multi-instance doubao-cli 1 ... acp serve`
  （具体实例名与参数按本机 ACP 配置填写）。
- 工具调用中 `ccb:send` 只接收 `content`（消息内容），不暴露目标参数；
  网关以调用者绑定的 `room_id` 作为源房间，按该房间所属的全部 MergedRoom 投影到集合历史，
  并投递给这些集合成员房间的并集（排除源房间自身）。
- MCP 调用只能使用适配器 `register.senders` 声明的 `(room_id, sender_id)`；
  绑定到未注册房间、空 sender 或重复绑定都会被网关拒绝启动。
- ACP 会话映射与选项由 ACP 适配器保存在 `session_db_path` 的
  `acp_agent_sessions` 表里，按虚拟房间 `room_id` 配置，不写进 `gateway.toml` 或
  `agent-acp.toml`。该表列包括 `room_id`、`session_id`、
  `status`（`active`/`broken`）、`error`、`session_mode` 与 `config_options`（JSON）：
  - 首次投递且没有会话记录时，适配器调用 `session/new` 并把返回的 `sessionId` 写入记录；
    之后进程重启或重连时，若已有 `session_id`，适配器调用 `session/load` 续接同一会话。
  - `session/prompt` 前若检测到 ACP 连接已关闭（例如空闲约 10 分钟后 `doubao acp serve`
    子进程退出），适配器丢弃旧连接、按已有 `session_id` 重新初始化并 `session/load` 续接后
    重试该次 prompt；prompt 返回 `connection closed` 时同样重连并重试一次，仍失败才把投递
    标记为失败；其他 RPC 错误不重试。
  - 若 Agent 未声明 `agentCapabilities.loadSession = true`，或 `session/load` 返回明确 RPC
    错误（会话不存在/不可恢复），适配器会把记录标为 `broken` 并显式报错，保持原
    `session_id` 不再投递，不会静默新建会话。确认需要重开时，删除该 `room_id` 的记录后
    再投递，才会重新 `session/new`。
  - `session_mode` 可选，值必须是 Agent 声明的 mode（`modes.availableModes`；若服务端只提供
    `configOptions` 里的 mode 选择项，则按该项校验）。配置了错误或未声明的模式时会报错并
    断开该会话，不会悄悄回落到 Agent 默认模式。
  - `config_options` 是 JSON 对象，值为字符串（select）或布尔（boolean），用于覆盖 Agent
    返回的 `configOptions`。会话建立/恢复时适配器会记录
    `acp session options: modes ...; config [...]`（日志经网关打印为
    `ccb-gateway: adapter <adapter-id>: ...`），列出服务端声明的全部选项及其
    `currentValue`；未在配置里覆盖的项保持服务端当前值。配置里出现的 key 必须被服务端声明，
    select 值必须在可选项内且类型匹配，否则报错并断开该会话；模型选择项（`model` 或
    category 为 `model`）会先于其它配置项应用，以兼容切换模型后重设依赖选项的 Agent。
    `session_mode` 与同一 mode 选择项的 `config_options` 冲突时也会报错。
  - 适配器支持在线控制接口（`control_socket` 配置后启用）：Unix socket 每行一个 JSON 请求，
    也可以直接用适配器二进制发请求：
    - `./target/debug/ccb-adapter-agent-acp --control /path/to/control.sock '{"command":"get"}'`
    - `... '{"command":"set_mode","mode":"plan"}'`
    - `... '{"command":"set_config","id":"model","value":"smart"}'`
    - `... '{"command":"set_config","id":"trace","value":true}'`
    请求由适配器同一个 worker 串行处理；若正在执行 `session/prompt`，控制请求会排在当前回合之后，
    不会中断进行中的回合。成功返回 `{"ok":true,"state":...}`，失败返回 `{"ok":false,"error":"..."}`。
    `state` 同时列出持久化的期望配置（`session_mode` / `config_options`）与当前会话实时状态
    （`modes` / `current_config_options`）。`get` 不会为尚无会话的虚拟房间新建 ACP 会话；
    `set_mode` / `set_config` 会在需要时建立会话，先按服务端声明的 availableModes / configOptions
    校验并在线应用，成功后才写回适配器 SQLite；未声明、类型/可选项不匹配、与 `session_mode`
    冲突或 Agent 拒绝都会显式返回错误且不修改已保存的期望配置。在线修改 mode 选项时应使用
    `set_mode`；直接 `set_config` 修改 mode 选项若与已有 `session_mode` 不一致会被拒绝。
  - 适配器会跟踪 Agent 通过 `session/update` 推送的 `current_mode_update` /
    `config_option_update`：更新实时状态，并在与持久化期望配置不一致时自动重设（例如重新
    `session/set_mode` 或 `session/set_config_option`），不静默接受漂移。重设失败会打印日志并断开
    当前 ACP 连接，下次投递会重新恢复会话并重试应用期望配置，仍失败则显式报错。
- ACP 的 mode、`configOptions`、模型选择和 `permission` 只影响 Agent 自己的行为与内部工具；
  它们不改变 CCB 权限判定（Agent 通过 MCP 调 `ccb:*` 仍走 `bootstrap.toml` 配置的权限模式）。
  其中 `permission = "allow"` 会自动同意 Agent 发来的 `session/request_permission`，
  即自动放行 Agent 内部工具的确认请求；需要更保守时用 `session_mode` / `config_options`
  限制 Agent 能力，或设为 `permission = "reject"`。

## 配置 `bootstrap.toml`

模板见 [`deploy/bootstrap.example.toml`](../deploy/bootstrap.example.toml)。
`[permission]` 信任根：

- `mode = "wide"`：审批人只需与被审批动作来自同一 `SenderRef`（测试/单用户）。
- `mode = "strict"`：审批人来自 `admins` 列表，可配合 `strict.allowlist`。
- `mode = "plugin"`：需要 `authority` 指定权限插件；当前网关未加载官方权限插件，
  该模式下审批会失败关闭（fail closed），不要在 P5 之前依赖。

`admins` 的元素是 `{ room_id = "...", sender_id = "..." }`。

## 配置变量与密钥

网关数据库有独立的 `config_vars` 表，用于保存不常变化、需要与拓扑/适配器配置分离的值（如 token、Webhook URL、QQ 号）：

```sql
CREATE TABLE config_vars (
  name TEXT PRIMARY KEY,
  value BLOB NOT NULL,          -- 明文 UTF-8，或 nonce||ciphertext
  encrypted INTEGER NOT NULL DEFAULT 0,
  sensitive INTEGER NOT NULL DEFAULT 0,
  updated_at INTEGER NOT NULL
);
```

`managed` / `mutable` 的拓扑与 `adapter_connections` / `adapter_rooms` 同步不会清空或替换该表。配置中的字符串可用 `${var:name}` 插值，支持字符串内任意位置、多个引用和前后缀文本；`$${var:name}` 转义为字面量 `${var:name}`；未定义变量显式报错；不递归解析变量值。变量名只允许 ASCII 字母数字、`_`、`-`、`.`；`database_path` 不参与解析。

解析发生在读取边界：

- 网关加载拓扑、适配器进程配置和权限配置时解析；
- 适配器通过 `load_adapter_config` 从数据库加载连接/房间时解析；
- `runtime_config("gateway")`、`adapter_connections`、`adapter_rooms` 中始终保存引用原文，不把解析后的值写回普通配置表；
- 变量表内容摘要进入热更新指纹；变量变化会通知适配器 `reload_config`，拓扑或权限变化会重建对应状态。

管理命令由 `ccb-store` 构建出的 `ccb-config` 提供（`set` 从 stdin 读取值，避免进入进程参数）：

```bash
printf '%s' "$TOKEN" | ./target/debug/ccb-config --db ~/.local/state/ccb/ccb.sqlite3 \
  set onebot_token --encrypted --sensitive
./target/debug/ccb-config --db ~/.local/state/ccb/ccb.sqlite3 list
./target/debug/ccb-config --db ~/.local/state/ccb/ccb.sqlite3 get onebot_token
```

配置示例：

```toml
[[adapter_connections]]
id = "qq-main"
adapter_id = "qq"
settings = { account = "qq", url = "ws://127.0.0.1:${var:onebot_port}/", token = "${var:onebot_token}" }
```

加密行使用 AES-256-GCM（AEAD，AAD 绑定变量名）。密钥不存放在数据库中，按顺序读取：

- `CCB_CONFIG_KEY_FILE`：文件内容为 32 个原始字节或 64 个十六进制字符；
- `CCB_CONFIG_KEY`：64 个十六进制字符的环境变量。

密钥环境变量需对网关及其适配器子进程可见（子进程默认继承环境）；也可以用 `--key-file` 传给 `ccb-config`。加密只保护数据库文件与备份，不能防止进程或 root 读取运行期内存；`sensitive` 目前是管理元数据，解析器不会把变量值写入日志。缺少密钥、解密失败或变量未定义都会显式失败，不静默回退。

## 生产环境试运行

真实试运行不要把 token、Webhook 或临时配置放在 `/tmp`。推荐目录：

- 配置：`~/.config/ccb/`（目录 `700`），放 `gateway.toml`、`bootstrap.toml`（`600`）。
- 状态：`~/.local/state/ccb/`（目录 `700`），放 `ccb.sqlite3`、`agent_sessions.sqlite3`、`onebot.sqlite3` 与 Agent 工作目录。
- 构建：`cargo build --offline --release --workspace`，配置中的适配器路径指向 `target/release/` 的绝对路径。

凭证来源建议：

- **推荐：`config_vars` + `${var:name}`**。把 token、Webhook URL 等写入 `config_vars`，配置文件与数据库普通配置表只保存引用；敏感行可用 `--encrypted --sensitive`，密钥通过 `CCB_CONFIG_KEY_FILE`（或 `CCB_CONFIG_KEY`）注入。该表不被 `managed` 同步覆盖。
- **600 配置文件 / agenix**：仍可直接在 `gateway.toml` 写真实值，每次启动同步到数据库；适合简单试运行或由 agenix 直接管理整份配置。
- **数据库为唯一源**：`config_mode = "mutable"`，首次用 600 配置启动后配置写入数据库，
  之后修改 `adapter_connections` / `adapter_rooms` 与 `runtime_config("gateway")` JSON 会热更新并跨重启保留；
  此时文件可以只保留最小启动配置，但数据库是明文 SQLite，必须备份到安全位置，丢失数据库等于丢失凭证。
  拓扑修改在 `mutable` 模式下也以数据库为准，不再回读文件。

权限建议用 `strict` 并只放行所需字符（例如 `[permission] mode = "strict"`、
`strict = { allowlist = ["s"] }`；需要查询历史时再加 `"r"`），不要使用尚未有官方插件的 `plugin` 模式。
日志交给 systemd journal，至少定期备份 SQLite 并观察 `flush sent/failed/unknown/skipped`。

systemd 用户服务示例（NixOS 可写进 nix-config 的 `systemd.user.services`）：

```ini
[Unit]
Description=CCB gateway
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
WorkingDirectory=/home/nixos/Documents/code/ChatChatBridge
ExecStart=/home/nixos/Documents/code/ChatChatBridge/target/release/ccb-gateway --config %h/.config/ccb/gateway.toml --bootstrap %h/.config/ccb/bootstrap.toml
Environment=CCB_CONFIG_KEY_FILE=%h/.config/ccb/config.key
UMask=0077
Restart=on-failure
RestartSec=3

[Install]
WantedBy=default.target
```

用户未保持登录时需 `loginctl enable-linger nixos`，或改用系统级 service。适配器是网关子进程，
停止/重启网关会随 cgroup 一起退出；OneBot WebSocket 端口同一时间只能被一个网关进程占用。
备份示例（输出文件保持 `600`）：`sqlite3 ~/.local/state/ccb/ccb.sqlite3 ".backup /path/to/backup/ccb.sqlite3"`。

## 启动

```bash
cargo build --offline --workspace
./target/debug/ccb-gateway \
  --config /path/to/gateway.toml \
  --bootstrap /path/to/bootstrap.toml
```

启动日志应包含：

```text
ccb-gateway: started; mcp endpoint 127.0.0.1:<port>
ccb-adapter-onebot: connected to ws://127.0.0.1:<port>/
```

常驻运行请交给 systemd 等进程管理器，不要挂在临时终端会话里。

## 验证端到端链路

1. 用测试发送账号（或群成员）向目标群发送一条普通消息，内容要求 Agent 调用
   `ccb:send`（只需 `content`，例如 `{"content":{"text":"..."}}`）；消息会从
   Agent 的虚拟房间按所属 MergedRoom 投影并广播回群。
2. 观察网关日志依次出现：

   ```text
   ccb-gateway: inbound adapter=qq room=qq:group/<group-id> sender=<sender-id>
   ccb-gateway: mcp call ccb:send from <agent-room-id>/<sender-id> ok=true
   ```

   若有失败、结果未知或被跳过的投递，才会另外打印
   `ccb-gateway: flush sent=<n> failed=<n> unknown=<n> skipped=<n> pending_retry=<n>`。

3. 用 OneBot HTTP API（如 `get_group_msg_history`）或群客户端确认桥接账号已发出目标消息。
4. 测试命令与审批时，可发送 `/approve <ticket-id>` 等指令；该拦截器需由已配置插件
   的 manifest 声明（`ccb-plugin-fixture` 提供示例实现），网关不再硬编码 `/approve`。
   审批票据只在 `permission.mode = "plugin"` 下产生。

仓库自带的无外部依赖端到端测试用假 OneBot WebSocket 与假 ACP Agent 覆盖同一条链路：
`ccb-adapter-onebot` 与 `ccb-adapter-agent-acp` 都以独立子进程运行；其中
`onebot_mention_all_policy_skips_ordinary_and_delivers_at_all` 覆盖目标房间
`mention_all_only` 策略下普通消息记 `Skipped`、`@全体` 消息正常 `Sent` 的完整链路：

```bash
cargo test --offline -p ccb-gateway
```
