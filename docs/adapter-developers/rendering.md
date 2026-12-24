# 规范内容与平台渲染

适配器不直接转发平台私有消息结构，而是把入站事件转换成 `ccb-proto::content` 的规范内容，并把出站 `DeliverRequest.content` 渲染为目标平台消息。本页说明跨平台必须遵守的语义和常见平台差异的处理方式；协议字段与生命周期见 [适配器协议与生命周期](protocol.md)。

## 1. 出站渲染总原则

1. **来源归属与消息本体分离**：先发送独立归属消息，再发送正文/附件；不要把归属文本拼进正文，也不要把它当成内容段。
2. **平台差异留在适配器内部**：分条、合并、spoiler、引用块/原生引用、上传接口等差异由适配器决定；适配器之间不直接通信，也不感知来源平台。
3. **不把内部标识透传给平台**：`quote.message_id` 已经是 core 按目标房间解析好的原生 ID；其他平台的原生 ID、canonical MessageId、内部数据库 ID 不得出现在平台消息中。
4. **未知内容安全降级**：无法表达的段用文本占位或引用块降级，不要让整次投递抛异常；但也不能把未发送报告为成功。

### 来源归属

归属文本由 `ccb_proto::port::attribution_text(&request)` 统一生成：

```text
[房间名(room_id)/发送者名(sender_id)]@M1,M2
```

名称缺失时对应部分只显示 `(完整 ID)`；`merged_room_ids` 超过一个时追加按 ID 排序的 `@M1,M2`，不超过一个时不显示。适配器可以按平台能力选择展示方式（例如 Discord 用 spoiler `||...||` 遮罩独立消息，OneBot 发独立纯文本消息），但必须保持“独立归属消息 + 独立正文/附件消息”的顺序。归属发送失败时不再发送正文/附件。

官方 OneBot 和 Discord 适配器在展示层按目标房间维护 sticky attribution：首次投递或适配器重启后发送完整归属；同一来源连续投递时不再重复发送归属消息；来源变化时发送 `来源变更：原 <旧归属>；现 <新归属>`（不使用容易误解为“谁发给谁”的箭头），并在归属消息成功发送后才更新状态。该状态只属于适配器展示层，不改变 canonical 内容、数据库归属或 ACP prompt 中的完整来源信息。适配器应保证同一目标房间的投递归属判断按顺序进行。

当最终投递结果为 `failed` 或 `unknown` 时，官方适配器会在对应目标房间尽力发送一条纯文本失败提示（包含来源、消息 ID 与原因），避免只写日志导致房间里静默失败；提示本身发送失败只记录日志，不改变原始 `DeliverOutcome`。`unknown` 场景可能原消息已送达，提示会明确写成“投递结果未知，可能未完整送达”。

## 2. 规范内容段

`Message.content` / `DeliverRequest.content` 的规范形态：

- 唯一规范形态为 `{"text": "<纯文本摘要>", "segments": [...]}`；`text` 是由全部 `text` 段按顺序拼接的纯文本摘要，供查询和纯文本消费者使用，非文本段不进入 `text`；`segments` 保持原顺序和结构语义；纯字符串/仅 `text`/仅 `segments` 都不再接受；纯文本也包含 `text` 段；
- 顶层对象只接受 `text` / `segments`，未知顶层字段（例如旧误用的 `files`）解析失败。

| 段类型 | 关键字段 | 出站渲染要求 |
| --- | --- | --- |
| `text` | `text` | 原样输出文本 |
| `at` | `target` 或 `all: true` | 按平台能力渲染为提及；无法提及时降级为可见文本（如 `@all` / `@<id>`） |
| `quote` | `message_id`，可选 `sender` / `text` | 见下方“引用与回复”；可同时出现多个，按顺序处理 |
| `image` | `url`（http/https），可选 `name` / `mime` / `width` / `height` / `size` | 适配器自行下载并作为图片上传/发送；失败按平台能力回落链接或占位 |
| `file` | `url`（http/https）或 `path`（适配器本机绝对路径），可选 `name` / `mime` / `size` | 适配器自行读取/下载并上传为文件；不能把 `path` 直接当文本发送 |
| `card` | `title`、可选 `subtitle`/`footer`、`sections`（`text`/`fields`/`list`） | 通用非交互式信息卡片；适配器按目标房间 `settings.card.render` 渲染为文本（默认）或自行上传图片；失败回退文本 |
| `forward` | `messages: [{ sender_name?, sender_id?, content }]`（每条 `content` 仍是规范 `{text, segments}`，支持有限嵌套） | 合并转发/转发消息；优先原生转发，不支持时展开为可读文本（如 `[合并转发]\n1. 发送者: 正文`），内层图片/文件按适配器能力继续上传或保留链接/占位 |
| `opaque` | `platform`、`payload` | 仅来源平台适配器可以还原；其他适配器降级为 `[<platform> 消息段: <type>]` 占位 |

未知段必须降级为文本占位（例如 `[未知消息段: video]`），不能让整条投递失败。

### 信息卡片 `card`

`card` 是通用的非交互式结构化信息段，不绑定具体指令或插件；任何插件或 Agent 均可通过 `ccb:send` 或 `CommandAction::Reply` 返回它。典型用途包括指令帮助、成员/角色列表、系统状态概览等。

- 段形态为 `{"type":"card","card":{"title":"...","sections":[...]}}`；`sections` 支持 `text`、`fields`、`list` 三种 `kind`。
- 顶层 `content.text` 必须同时提供可检索、可复制的规范纯文本 fallback；`render_text` 对卡片段返回同样的纯文本。
- 渲染触发条件是 canonical content 中存在 `card` 段，与 `/perm` 文本、发言者名称无关；卡片按普通消息链路入库、广播，由目标适配器在投递时决定呈现。
- 目标房间可在 `adapter_rooms.settings` 配置 `card = { render = "text" 或 "image" }`，默认 `text`。配置只影响投递到该房间且含 `card` 段的消息。
- 官方面向人类的适配器（OneBot、Discord）各自依赖 `ccb-card-render`，可选择文本或 PNG 图片；图片渲染或发送失败自动回退文本。官方 ACP 适配器当前投递模型是纯文本 prompt，但配置 `cwd` 时会通过共享 `ccb-media` 缓存先把图片/文件（包括 `forward` 内层媒体）物化到本地，再硬链接/复制到 `cwd/.ccb-attachments/`，prompt 展示本地路径而不是原始 URL。
- 第三方适配器可依赖 `ccb-card-render`、自行实现渲染，或配置房间能力 `capabilities.card = false` 让网关在投递前将卡片降级为文本段。
- 仓库提供的公共渲染实现（`ccb-card-render`）同时包含文本和图片渲染；各官方适配器显式依赖它，编译结果各自包含一份；第三方可选使用。

`ccb_proto::content::render_text` 是纯文本基线的 fallback：图片显示为 `[图片: url]`，引用显示为 `[引用: id]`，不透明/未知段使用占位文字。ACP 适配器投递给 Agent 时会在有 `cwd` 的情况下对媒体做本地化（见上），避免把平台签名 URL 带入 prompt。

## 3. 引用与回复

跨平台引用解析**完全由 core 负责**，适配器只负责上报入站原生目标和渲染出站已解析结果。

```mermaid
flowchart LR
    I[入站平台消息] -->|reply_to_native_ids 数组| N[core 解析当前房间入站消息 / 历史投递]
    N --> M[canonical Message.content.segments 中有序 quote 段]
    M -->|按目标房间解析| Q[DeliverRequest.content 中一个或多个 quote 段]
    Q --> A[适配器按自身平台能力渲染]
```

入站侧：

- 适配器只通过 `InboundEnvelope.reply_to_native_ids` 上报本房间内的平台原生消息 ID（数组，按引用顺序，core 会 trim 并按 `(canonical MessageId, part)` 去重），不需要判断被回复的是本平台用户消息还是桥接投递。若目标原生 ID 命中的是历史投递分块，core 会把该分块在 `Delivery.parts` 中的语义归属写入 canonical `quote.part`（`body{segments}` / `file{segment}` / `attribution`），同一 canonical 消息的不同分块引用可同时保留。
- 一条消息含多个回复目标时，全部按顺序放进数组；适配器不应把来源平台 quote 保留进 canonical content，core 入站时会剥离不可信的 quote 占位并按解析结果重建 canonical 段，无法解析的来源平台 ID 被丢弃。
- 平台只支持单引用（例如 Discord 的 `message_reference.message_id`）时数组只含一个元素。

出站侧：

- `quote.message_id` 已是目标房间可直接引用的原生消息 ID；可选 `sender` / `text` 是 core 基于源 `quote.part` 生成的中性摘要。core 优先选择目标房间语义完全相同的 `DeliveryPart`，其次选覆盖该语义的最小分块（例如整条单消息平台），找不到时回退主分块；目标没有已发送投递则移除该引用。
- 适配器拆条、分组或单独上传文件时，必须依据 `DeliverRequest.content_sources`（与目标 `content.segments` 平行的原 canonical 下标映射）在 `Sent.parts` 中上报每个平台原生消息的语义 `part`：独立归属为 `attribution`，正文组为 `body{segments}`，文件为 `file{segment}`；单条平台消息承载整条 canonical 消息时省略 `part`。
- 支持原生引用的平台只使用 `message_id`。若平台单条消息只能带一个原生引用（如 OneBot 的 `reply` 段），适配器可将正文按引用分组拆成多条消息：遇到 `quote` 开启新组，初始文字在第一个 `quote` 前独立成组，例如 `{文字, 引用, 文字, 引用, 引用, 文字}` → `文字` / `{引用 文字}` / `{引用}` / `{引用 文字}`；平台若不接受仅含引用的消息，适配器需补最小可见文本或降级。
- 不支持原生引用的平台按顺序渲染引用块，例如 `> 发送者: 摘要`；摘要缺失时使用 `[引用消息 <message_id>]` 占位。注意像 Discord 平台本身支持原生 `message_reference` 回复，但官方适配器当前走 Webhook Execute，该接口不支持此字段，因此官方实现用引用块；其他适配器若有支持原生引用的发送通路，应直接复用 `quote.message_id`。
- 多个 `quote` 不得合并丢失目标；若平台一条消息只能引用一个，适配器按平台能力选择拆分正文或全部以引用块呈现，但不得把多个目标拼成伪造的原生引用。
- Agent/插件生成内容中的 `quote.message_id` 可能是 canonical MessageId；网关会在每次投递前按目标房间解析并替换，适配器不应再解析 canonical ID。
- `DeliverRequest.reply_targets` 是与 `quote` 渲染独立的 canonical 引用元数据（`message_id`、`speaker`、可选 `sender_name`/`text`）：平台适配器不要把它渲染成平台消息或透传 canonical ID；需要识别“回复了原发送者”的消费者（如 ACP 唤醒“回复我”的消息）读取其中的 `speaker`。部分目标（例如 ACP Agent 自己发出的生成消息在其源房间没有平台原生 ID）可能没有对应 `quote` 段，但 `reply_targets` 仍完整存在。

## 4. 图片与文件

### 图片 `image.url`

- `image.url` 必须是投递时任意适配器可直接 GET 的 http(s) 地址，可能是来源平台短期签名 URL。
- 消费适配器必须自己下载再上传/发送，不假设目标平台服务器能访问来源 URL。
- 图片下载或上传失败时按平台能力降级（例如 Discord 回落 embeds，其他平台回落文本链接/占位），不能谎报成功。
- 平台私有引用（如 QQ `base64://`）在入站时应保留为 `opaque`，不要硬塞进 `image.url`；其他平台看到 `opaque` 会降级为占位。

### 文件 `file.url` / `file.path`

- `file.url` 必须是 http(s)，适配器自行下载后上传。
- `file.path` 是**适配器所在执行环境**可读的绝对路径；消费适配器必须自行读取并上传为文件，不能把路径当文本发送。
- 如果适配器运行在容器/Podman 等与网关不同文件系统的环境，不能假设 `file.path` 在容器内可见。推荐在适配器内部提供按连接配置的只读 HTTP 文件中继（类似 OneBot 的 `settings.file_relay_base`）：适配器把本地路径复制到中继目录并替换为容器内可访问的短期 URL，再交给平台上传接口。该差异属于适配器配置与实现，不需要 core 感知容器。
- 官方 OneBot 的约定：发布前先准备全部文件；任一文件读取/中继失败则整次投递失败且不发送任何已准备消息，避免只发文字却报告成功。其他适配器也应保证“准备失败不会留下半截投递却返回 sent”。

### 出站媒体准备顺序

建议在发送任何平台动作前完成所有媒体下载/读取/校验，再按“归属消息（sticky 跳过时可省略） → 正文（含引用/提及/文本） → 附件/文件”发送；具体能否文字与文件混发由各平台决定：

- OneBot 不支持文字与文件混发：正文/提及/引用按上述 `quote` 分组拆成若干条消息，文件随后逐个独立上传。
- Discord 支持 multipart：正文与附件合并为单条消息（受平台大小/数量限制），图片失败可回落 embeds，文件失败回落链接/占位。

## 5. 头像与房间资料

### 入站上报

适配器可以在注册、入站和 `update_room` 中上报展示资料：

- `RoomProfile { name?, avatar? }`；
- `SenderProfile { nickname?, card?, name?, avatar? }` 等字段以 `ccb_proto::profile` 结构为准；
- `AvatarSet<AvatarInput>` 支持两种表示：`blob { media_type, data_base64 }` 与 `public_url { url }`。

网关会将房间名/头像和发送者资料保存快照并按内容哈希去重；缺失时回退到完整 ID/`sender_id`。适配器应尽量上报展示名，避免跨平台消息全是数字 ID。

### 出站使用

`DeliverRequest` 中已展开为：

- `origin_room_name` / `sender_name`：用于归属文本和平台展示名；
- `origin_room_avatar` / `sender_avatar`：`AvatarSet<AvatarRepresentation>`，其中 `blob` 只给 `hash` 与 `media_type`，`public_url` 给 URL。

适配器按自身能力选一种：

- 直接使用 `public_url`；
- 或对 `blob.hash` 发送 `fetch_avatar { request_id, hash }` 向网关取字节快照（投递期间同步请求，需正确处理 `avatar_blob` 响应），再上传到平台或套用可访问模板；
- 全部失败时省略头像，不要因此让整条消息失败。

平台允许更新房间资料时，可在运行期发送 `update_room`，但只能更新本适配器注册的房间。

## 6. 平台差异与降级清单

| 场景 | 推荐处理 |
| --- | --- |
| 平台不支持原生引用 | 引用块渲染；多个 quote 按顺序渲染 |
| 平台一条消息只能引用一个目标 | 按平台能力拆分正文或全部降级为引用块，不能伪造原生引用 |
| 平台支持原生引用但发送接口不支持（如 Webhook） | 明确实现降级为引用块，保留 `quote.message_id` 供未来切换发送通路复用 |
| 平台不支持文字与文件混发 | 归属消息、正文消息、文件消息拆分发送，顺序稳定 |
| 媒体准备失败 | 按平台能力回落占位/链接；不得部分发送却报告完整成功 |
| 未知段 / 非本平台 opaque | 文本占位降级，不导致整条失败 |
| 头像获取失败 | 省略头像/使用默认名，不阻塞消息 |
| 平台私有限制（提及策略、静音、长度截断） | 在适配器内实现并在用户文档说明，超限时按平台规则截断或拆分，保持结果真实 |

实现完成后，回到 [示例、测试与接入](testing.md) 检查测试覆盖与提交清单。