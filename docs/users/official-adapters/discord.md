# 官方 Discord 适配器

`ccb-adapter-discord` 是官方 Discord 适配器：**出站走频道 Webhook**，**入站用 Bot Token 连 Discord Gateway WebSocket**。一个连接可以同时维护多个频道房间。

## 1. 在 Discord 准备

1. 创建频道 Webhook（频道设置 → 集成 → Webhook），复制 URL，**只放在本地 600 配置或加密配置变量中**。
2. 创建 Discord Bot，并在 Developer Portal 打开 `MESSAGE_CONTENT` intent；把 Bot 加入目标 guild，并给它在目标频道收发消息/读取历史所需权限。
3. 房间 ID 使用 `discord:channel/<channel-id>`。

## 2. 网关托管配置

```toml
[[rooms]]
id = "discord:channel/<channel-id>"
adapter_id = "discord"

[[adapter_connections]]
id = "discord-main"
adapter_id = "discord"
settings = {
  bot_token = "${var:discord_bot_token}",
  timeout_ms = 10000
}

[[adapter_rooms]]
room_id = "discord:channel/<channel-id>"
adapter_id = "discord"
connection_id = "discord-main"
settings = { webhook_url = "${var:discord_webhook_url}" }

[[adapters]]
adapter_id = "discord"
command = "/opt/ccb/ccb-adapter-discord"
startup_timeout_secs = 5
deliver_timeout_secs = 15
```

连接 `settings` 字段：

| 字段 | 说明 |
| --- | --- |
| `bot_token` | Discord Bot Token，用于入站 Gateway WebSocket；推荐 `${var:...}` |
| `timeout_ms` | 出站 HTTP 超时，默认 `10000` |
| `avatar_url_template` | 可选，对 `blob` 头像表示生成 URL 的模板，支持 `{sender_id}`、`{avatar_hash}`、`{avatar_media_type}`；需指向公网可访问地址；使用 R2 时不要配 |
| `avatar_preference` | 可选，头像表示偏好顺序，字符串（逗号分隔）或数组；默认 `public_url,blob` |
| `r2_endpoint` / `r2_bucket` / `r2_public_base_url` | 可选，Cloudflare R2 头像公共桶配置；只配置部分字段会启动失败 |
| `r2_access_key_id` / `r2_secret_access_key` | 可选，R2 API 凭证；也可用环境变量 `CCB_DISCORD_R2_ACCESS_KEY_ID` / `CCB_DISCORD_R2_SECRET_ACCESS_KEY` |

房间 `settings`：

| 字段 | 说明 |
| --- | --- |
| `webhook_url` | 该频道对应的 Discord Webhook URL（每个房间可映射到不同频道 Webhook） |
| `card` | 可选，`{ render = "text" 或 "image" }`；`card` 信息卡片默认渲染为文本，设为 `image` 时由 Discord 适配器自行渲染 PNG 并作为附件上传；渲染或发送失败回退文本 |

`bot_token`、Webhook URL、R2 凭证不要写进参数、仓库或日志。用 `config_vars` 保存时可用 `${var:discord_bot_token}` / `${var:discord_webhook_url}` 引用。

> 未登记连接时适配器可独立运行：`--adapter-id`、`--rooms`、`--avatar-url-template`、`--avatar-preference`、`--timeout-ms`（默认 10000），环境变量 `CCB_DISCORD_WEBHOOK_URL`（单 Webhook 应用于所有 `--rooms`）与 `CCB_DISCORD_BOT_TOKEN`（启用入站）。独立运行还支持环境变量 `CCB_DISCORD_R2_ENDPOINT` / `CCB_DISCORD_R2_BUCKET` / `CCB_DISCORD_R2_PUBLIC_BASE_URL`。

## 3. 出站行为

1. 每条投递先发送独立的**来源归属消息**：内容为 spoiler 遮罩 `||[房间名(room_id)/发送者名(sender_id)]||`（内部 `|` 替换为全角 `｜`；多个共同 MergedRoom 时追加 `@M1,M2`）。归属发送失败则不发送正文。
2. 再发送正文消息：去掉来源归属后的正文/提及/未知段占位；Discord 支持文字与附件放在**同一条** Webhook 消息中，所以正文与附件合并为一次 multipart 请求（`payload_json` + `files[n]`）。消息带引用关系时，正文消息开头用引用块（`> 发送者: 原消息摘要`）呈现被引用消息——Discord Webhook 不支持原生 `message_reference`，因此不会伪装成原生回复，仍保持“来源归属消息 + 带引用的正文消息”两条投影。
3. 附件：规范 `image` / `file` 段最多合计 10 个；适配器自行下载图片或读取/下载文件字节后上传，单文件 ≤ 8 MiB、合计 ≤ 24 MiB。图片失败或超限回落 `embeds[].image.url`，文件失败回落为文件链接文本或 `[文件不可用: 名称]` 占位。
4. 发送请求带 `?wait=true`，返回消息 ID；正文（含附件）消息与归属消息通过 `Sent { parts }` 返回，`Delivery.parts` 按「正文主 ID（`part=null`，承载整条 canonical 消息）、归属 ID（`part=attribution`）」保存；Discord 一条正文消息承载若干图片和文件，所以这里只有两条平台消息。撤回时两者都会尝试删除，不因消息年龄预先跳过（允许平台拒绝）；HTTP 429/5xx 记为可重试 `failed`，其它非 2xx 记为不可重试 `failed`，传输错误或成功响应缺 `id` 记为 `unknown`（不自动重试）；目标房间未配置 Webhook 时返回 `Skipped`。
5. 展示名使用发送者名称（清洗 `@#:\` 等禁用字符；为空或含 `discord`/`clyde` 时回退 `speaker` ID，截断到 80 字符），并按头像偏好设置 Webhook `username` / `avatar_url`。

## 4. 入站行为

- 通过 Discord Gateway WebSocket 监听已注册房间的 `MESSAGE_CREATE`，上报文本、附件与转发消息：Discord 转发消息的正文/附件位于 `message_snapshots[].message`，适配器会展开为 canonical `forward` 段（每条快照消息保留自身文本/图片/文件内容，若有 `author` 也保留发送者信息）；`message_reference.type = 1 (FORWARD)` 指向原频道源消息，不会被当作本房间回复目标。普通消息的文本与附件入站：图片附件映射为规范 `image` 段，非图片附件（http(s) URL）映射为规范 `file` 段；用户对某条消息使用 Discord 回复时，上报 `message_reference.message_id`（Discord 单条消息只有一个原生回复目标），QQ 等其他平台回复 Discord 广播过去的消息时同样按“来源归属 + 引用正文”投影。
- 出站时 Discord 平台本身支持原生 `message_reference` 回复（用户端和普通 Bot 消息可跳转原消息），但官方适配器当前通过 Webhook Execute 发送，该接口不支持 `message_reference`，因此 `quote` 段仍以引用块 `> 发送者: 摘要` 呈现；多个引用目标会按顺序渲染为多个引用块。
- 出站 canonical `forward` 段渲染为 `[合并转发]` 展开文本（逐条显示 `序号. 发送者: 内容`），内层图片/文件继续走 Discord 附件上传（受总大小和最多 10 个附件限制），不会出现 `[qq 消息段: forward]` 这类平台占位。
- 忽略 Bot/Webhook 自身消息、无文本且无有效附件的内容以及未注册频道。
- 启动时通过 REST 读取频道名与 guild 图标上报房间资料，按作者缓存头像并上报发送者昵称（`global_name` 优先，其次 `username`）。
- 需要 Bot 开启 `MESSAGE_CONTENT` intent 并已加入目标 guild；不要遗漏 `[[rooms]]` 与 `[[merged_rooms]]` 登记。

## 5. 头像与 R2 可选配置

头像以带标签的表示集合上报（`public_url` 公网地址 / `blob` 字节快照）。适配器按 `avatar_preference` 顺序选择投递请求中已有的表示：

- `public_url`：直接作为 Webhook `avatar_url`，不触发下载或 R2 上传；
- `blob`：优先套用 `avatar_url_template`；未配置模板且启用 R2 时，向网关请求字节快照并按 `avatars/<hash>` 以 AWS SigV4 `PUT` 上传（`Content-Type` 用头像 MIME），内存缓存 `hash -> URL`；上传或取头像失败不阻塞消息，继续尝试后续偏好，全部失败才省略 `avatar_url`，下次同 hash 投递时重试未缓存上传。

R2 侧需先创建 bucket、启用公共访问（Public Development URL 或自定义域绑定）并创建仅限该 bucket 的 Object Read & Write API token；这些值只放本地 `600` 配置或环境变量。

## 6. 常见问题

- **入站完全没有消息**：确认 Bot Token 有效、Bot 已加入 guild 且拥有读取频道消息权限、已在 Developer Portal 打开 `MESSAGE_CONTENT` intent，并确认频道 ID 已在 `[[rooms]]` / `[[adapter_rooms]]` 登记。
- **出站返回 401/403/404**：Webhook URL 错误或已删除；检查房间 `settings.webhook_url` 与目标频道是否匹配。不要打印完整 Webhook URL 到公开日志。
- **投递 `unknown`**：通常是网络错误或响应缺少消息 ID；默认不自动重试，避免重复发送，必要时确认后手动调用 `ccb:retry_delivery`。
- **附件被降级为链接**：文件超过单文件 8 MiB / 合计 24 MiB 或下载失败，检查文件大小与来源 URL 可达性。
- **头像不显示**：检查 `avatar_preference`、`avatar_url_template` 与 R2 配置是否完整；R2 端点/桶/公共域名任一缺失会启动失败。