# 官方 OneBot 11 适配器

`ccb-adapter-onebot` 是官方提供的 OneBot 11 WebSocket 适配器，常用于接入 QQ（如 SnowLuma / NapCat 等 OneBot 实现）与 CCB/ACP Agent。

## 1. 准备 OneBot 账号

推荐准备两个账号（或使用同一账号的测试发送方式）：

- **桥接账号**：`ccb-adapter-onebot` 以它连接 OneBot WebSocket，接收群/私聊事件，并以它的身份发送消息和上传文件。它必须已加入目标群。
- **测试发送账号**（可选）：用于模拟群成员给桥接账号发消息，可通过该账号的 OneBot HTTP API 发送。

同一账号的 OneBot WebSocket 会话同时只能给一个网关进程使用；重启前先停掉旧进程，否则会重复连接/鉴权失败。

## 2. 网关托管配置

在 `gateway.toml` 中登记连接与房间（连接级 `settings`）：

```toml
[[rooms]]
id = "qq:group/<group-id>"
adapter_id = "qq"

[[adapter_connections]]
id = "qq-main"
adapter_id = "qq"
settings = { account = "qq", url = "ws://127.0.0.1:<onebot-ws-port>/", token = "${var:onebot_token}" }

[[adapter_rooms]]
room_id = "qq:group/<group-id>"
adapter_id = "qq"
connection_id = "qq-main"
settings = {}

[[adapters]]
adapter_id = "qq"
command = "/opt/ccb/ccb-adapter-onebot"
args = ["--state-db", "/home/you/.local/state/ccb/onebot.sqlite3"]
```

字段说明：

| 位置 | 字段 | 说明 |
| --- | --- | --- |
| 连接 `settings` | `account` | 房间前缀，如 `qq`，对应房间 ID `qq:group/<群号>` / `qq:private/<用户号>` |
| 连接 `settings` | `url` | OneBot 正向 WebSocket 地址，如 `ws://127.0.0.1:<port>/` |
| 连接 `settings` | `token` | 可选，OneBot access token；推荐用 `${var:onebot_token}` |
| 连接 `settings` | `file_relay_base` | 可选，容器内可达的 HTTP 文件中继基地址，见下文 |
| 房间 `settings` | `card` | 可选，`{ render = "text" 或 "image" }`；`card` 信息卡片默认渲染为文本，设为 `image` 时由 OneBot 适配器自行渲染 PNG 并通过图片段发送；渲染或发送失败回退文本 |

一个适配器进程可登记多条 OneBot 连接（多个 `[[adapter_connections]]`），每条连接独立 WebSocket，按 `adapter_rooms.connection_id` 路由目标房间；每条连接的房间 ID 使用自己的 `account` 前缀，房间不能跨连接重复。

> 未登记 `[[adapter_connections]]` 时，适配器也可独立运行：使用 `--adapter-id`、`--account`、`--url`、`--rooms`、`--state-db`、`--send-timeout-ms` 及环境变量 `CCB_ONEBOT_TOKEN`。网关托管的常规部署优先用数据库配置。

## 3. 适配器进程参数

常用参数：

- `--state-db <path>`：适配器自有 SQLite，保存投递策略；推荐配置。
- `--avatar-size <40|100|140|640>`、`--avatar-ttl-secs <秒>`、`--avatar-timeout-ms <毫秒>`、`--avatar-mode <blob|public-url|both>`、`--no-avatars`：头像上报行为（默认 `640`、`3600`、`3000`、`blob`，头像默认开启）。
- 文件中继的**共享服务端参数**（仅在至少一条连接设置 `file_relay_base` 时启动监听）：
  - `--file-relay-listen <host:port>`：默认 `0.0.0.0:3131`；
  - `--file-relay-dir <目录>`：默认 `--state-db` 同目录的 `relay/`；
  - `--file-relay-max-bytes <字节>`：默认 4 GiB。
- 数据库模式不接受进程级 `--file-relay-base`（应写到连接 `settings.file_relay_base`）；独立单连接模式仍可用 `--file-relay-base <URL>`。

## 4. 文件中继：容器里的 OneBot 如何读取宿主机本地文件

规范消息中的 `file.path` 表示“发送适配器本机可读的绝对路径”。如果 OneBot 运行在 podman/docker 容器里（例如 SnowLuma），容器看不到宿主机路径。处理方式：

1. 在该连接的 `settings` 中写入容器可访问的暴露地址：

```toml
[[adapter_connections]]
id = "qq-main"
adapter_id = "qq"
settings = {
  account = "qq",
  url = "ws://127.0.0.1:<onebot-ws-port>/",
  token = "${var:onebot_token}",
  file_relay_base = "http://host.containers.internal:3131"
}
```

2. 保持适配器进程级共享参数默认值（监听 `0.0.0.0:3131`，目录使用 `--state-db` 同目录 `relay/`），或按需覆盖 `--file-relay-listen` / `--file-relay-dir` / `--file-relay-max-bytes`。
3. 适配器会把 `file.path` 复制到中继目录，并替换为 `{file_relay_base}/f/<随机 token>/<文件名>` 的短期只读 URL，再交给 `upload_group_file` / `upload_private_file`。中继按 128-bit 随机 token 只读提供文件，默认保留 24 小时并自动清理过期文件。
4. 未设置 `file_relay_base` 的连接不启用中继，`file.path` 原样透传（适用于同机裸跑或共享文件系统的 OneBot）。`file.url` 始终原样透传，由 OneBot 自行下载。

注意：中继目录下是即将发送的文件副本，请确保状态目录权限安全；`host.containers.internal` 在 podman 容器中需能解析到宿主网关（SnowLuma 默认可用）。如果容器使用其他网络模式，请把 `file_relay_base` 改为该容器实际可访问的宿主机地址。

## 5. 出站行为与平台差异

- 先发一条独立的来源归属文本消息（`[房间名(room_id)/发送者名(sender_id)]...`）；归属发送失败时不再发正文/附件。
- OneBot 不支持文字与文件混发：正文/提及/引用按 `reply` 分组拆成多条消息（遇到 `quote` 开启新组，初始文字在第一个 `quote` 前独立成组，例如 `{文字, 引用, 文字, 引用, 引用, 文字}` → `文字` / `{引用 文字}` / `{引用}` / `{引用 文字}`），每个 `quote` 映射为对应消息里的 OneBot `reply` 段；`file` 段随后逐个通过 `upload_group_file` / `upload_private_file` 上传为文件消息。私聊目标不支持 `at` 消息段，投递到 `qq:private/*` 时会把 `at` 降级为纯文本 `@目标` / `@全体成员`，避免 QQ 拒绝整条正文而只剩来源归属。canonical `forward` 段会先发独立来源归属消息，再通过 `send_group_forward_msg` / `send_private_forward_msg` 发送 QQ 原生合并转发：每个子消息默认成为一个 `node`，节点内保留文本/图片/文件段，但一个 `node` 最多包含一个媒体段（图片或文件）；QQ 客户端在一个 node 同时含图片和视频时可能只显示其中一项，私聊还会拒绝超过一个文件的 node，所以同一子消息里的多个媒体会按顺序拆成多个同发送者的 `node`（例如图片+视频+meta JSON → `[图片]`、`[视频]`、`[meta JSON]` 三个 node）；嵌套 `forward`、引用与 opaque 段在节点内降级为文本；原生合并转发动作失败时回退为可读 `[合并转发]` 文本正文（不丢内容）。
- 一次投递产生多条平台消息时返回 `Sent { parts }`：正文消息（或纯归属消息）为主消息；归属消息标记 `part=attribution`，每个正文/引用组根据 `content_sources` 标记 `part=body{segments}`（原 canonical 段下标），每个上传成功的文件标记 `part=file{segment}`；合并转发视为整条 canonical 消息（`part=null`）。这些项保存在 `Delivery.parts` 中。撤回时逐个尝试 `delete_msg`，不按消息年龄预先跳过；平台不允许或返回无 ID 时记录失败/跳过，不误标为已撤回。
- 入站消息含一个或多个 `reply` 段时，目标原生 ID 按出现顺序放入 `reply_to_native_ids` 数组（core 会 trim 并按 canonical 目标与语义 part 去重），不把来源 `quote` 留在 canonical content；若回复的是拆分投递的某一分块，网关会把 `DeliveryPart.part` 写入 canonical `quote.part`。跨平台投递时 core 优先选择目标房间对应语义分块的原生 ID，再交给本适配器生成 `reply` 段。
- 在 Discord/其他平台回复由 QQ 广播过去的消息，会以“独立来源归属消息 + 带引用回复的正文消息”回到 QQ；QQ 原生回复段由 core 解析成目标 QQ 消息 ID。无法解析到目标消息时不会发送指向不存在消息的 `reply` 段；多个引用目标只保留能解析的部分。
- 所有文件在发送任何动作前先准备：本地路径校验可读并复制进中继，http(s) URL 原样透传；任一文件准备失败则整次投递失败且不发送已准备的消息，不会只发文字却报告成功。
- 未知内容段降级为文本占位；`opaque(qq)` 可还原为 OneBot 原始段。
- 入站非图片附件若为 http(s) URL 会映射为规范 `file` 段；QQ 平台私有引用（如 `base64://`）保留为 `opaque` 占位。
- 入站 `forward` 段会在入站时通过 `get_forward_msg` 取回节点，展开为 canonical `forward` 段（逐条保留发送者昵称/ID 与嵌套规范内容；嵌套最多展开 4 层；取回失败或超深仍保留为 `opaque(qq, forward)` 占位，不丢消息）。回写到不支持原生转发的平台时由目标适配器渲染为可读内容。

## 6. 投递策略（`mention_all_only`）

配置 `--state-db` 后，可对目标房间设置策略（默认 `all`）：

```bash
./target/release/ccb-adapter-onebot --state-db ~/.local/state/ccb/onebot.sqlite3 \
  --set-policy qq:group/<group-id>=mention_all_only

./target/release/ccb-adapter-onebot --state-db ~/.local/state/ccb/onebot.sqlite3 \
  --get-policy qq:group/<group-id>
```

`mention_all_only` 只允许规范内容含 `@全体` 段（`{"type":"at","all":true}`，或 `target` 为 `all`）的消息；其它消息在建立连接/发送前返回 `Skipped` 和原因，桥接账号不会发出该消息。策略保存在适配器 SQLite 的 `onebot_delivery_policies` 表，投递时实时读取，修改后无需重启。策略库读取失败时投递显式报错且不发送。

## 7. 头像与房间资料

群房间名称通过 OneBot `get_group_info`（失败时尝试 `get_group_info_ex`）读取；私聊房间名保持缺失并回退显示房间 ID，私聊头像使用对方个人头像。入站消息优先使用发送者群名片/昵称，缺失时尝试 `get_group_member_info` / `get_stranger_info` 补齐。群头像与个人头像通过 qlogo CDN 获取并做 TTL/条件请求刷新；下载失败保留旧头像或降级，相同内容在核心按 SHA-256 去重。`blob` 上报字节，`public-url` 直接上报 qlogo 公网 URL，`both` 同时上报；头像失败不阻塞消息投递。

## 8. 常见问题

- **启动时 WebSocket 鉴权失败/重复连接**：检查 `url`、`token` 是否与 OneBot 实现一致，并确认没有另一个网关或旧适配器进程占用同一账号的 WS 会话。
- **`file.path` 在容器里报找不到文件**：确认该连接已配置 `file_relay_base`，并确认容器内能访问 `file_relay_base` 的地址（例如 `curl http://host.containers.internal:3131/` 连通性）；只配置监听参数但不写 `file_relay_base` 不会启用中继。
- **文件没发出去但日志曾显示 sent**：检查 SnowLuma/OneBot 实现日志里的下载与上传结果；确认文件准备阶段全部通过、`--file-relay-max-bytes` 足够大且目录可写。本次官方实现会在任一文件准备失败时整次失败且不发送任何动作。
- **消息被跳过**：查看网关日志中的 `skip_reason`，确认目标房间是否配置了 `mention_all_only` 且消息是否含 `@全体`。
- **房间没有出现在 `[[merged_rooms]]` 中**：`[[rooms]]`、`[[adapter_connections]]`、`[[adapter_rooms]]` 与 `[[merged_rooms]]` 需要同时登记，并且 `connection_id`/`adapter_id` 一致。