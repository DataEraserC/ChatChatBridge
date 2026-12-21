# CCB 待办台账

更新：2026-12-22

状态说明：`pending` 可排期 / `hold` 需求或设计未明确，先不做 / `drop` 不再做 / `done` 已完成。
所有标为 `未实现` 的条目都只是提案或待办，不是当前已有行为。

## 当前待办

| ID | 状态 | 条目 | 说明与下一步 |
| --- | --- | --- | --- |
| T1 | done | 插件指令能力与 `/approve` 迁移 | 已实现 manifest `command` 能力与 `commands`（`pattern`/`handler`）、`InvokeCommand` / `InvokeCommandResult` 协议、`RemoteCommandHandler` 与 `Reply`/`Approve`/`Reject` 宿主动作；网关不再硬编码 `/approve`，改由插件 manifest 声明并注册。真实链路 `/approve` 验证归入 T10。 |
| T2 | hold | **未实现**：插件 `Alert` / `ConfigPage` 能力 | 已在 `PluginCapability` 留枚举值，尚无协议行为、宿主实现与需求细节。 |
| T3 | done | 插件与外部适配器进程监督 | 外部适配器：检测退出、退避重启（500ms 起翻倍至 10s）、重启注册的房间与 MCP sender 绑定校验、重启窗口内 `pending` 保持；投递写入后退出/断开/超时记为 `unknown` 不自动重试；配置热更新见 T14。插件：检测退出、同策略退避重启，重启后校验 manifest 与首次一致，不一致关闭新进程并保持不可用；不可用时调用显式报错并保持 fail-closed。未实现：健康检查与插件热重启。 |
| T4 | hold | **未实现**：官方权限插件与 P5 | 当前仓库没有可用的官方权限插件；`permission.mode = "plugin"` 需要外部已配置插件。后续补官方插件、`RoomMember`、控制面、strict allowlist 初始化和安全加固。 |
| T5 | done | 审批与审计持久化 | 审批状态快照与审计日志已持久化到 core SQLite；重启后恢复 pending 并按原签发时间计算 TTL，已用/已拒/已过期/已失效票据保持终态，待执行队列不复活；`req-N` 与 `audit-N` 编号接续。 |
| T6 | done | ACP 会话配置在线管理 | 适配器自有 SQLite 保存期望 `session_mode` / `config_options`；配置 `control_socket` 后提供 Unix socket JSON 行控制接口与同二进制 `--control` 客户端，支持 `get` / `set_mode` / `set_config`，在线校验并应用到当前会话，失败显式报错不改持久化期望值。跟踪 `session/update` 的 `current_mode_update` / `config_option_update`，偏离期望时自动重设；重设失败断开连接并在下次投递显式恢复/报错。控制请求与投递共用 worker 串行执行。 |
| T7 | done | 投递可靠性加固 | 已完成：`Sent` 的 `native_id` 非空且同房间唯一校验；`adapter_wire` 新增 `delivery_update`，ACP 适配器后台失败异步回报并更新 core 投递状态；`Unknown` 迟到确认可纠正（含 `Unknown→Sent` 测试）；内置工具 `ccb:retry_delivery` 仅允许把 `Unknown` 显式重新入队为 `Pending`（走权限判定与审计）；外部适配器崩溃重启后退避重连，重启窗口内 pending 投递在重启后恢复，写入后退出/断开/超时记为 `Unknown` 不自动重试。 |
| T8 | pending | 发送者资料快照、头像去重与 `/get_avatar` | 已实现：房间/发送者资料快照（`room_snapshots`/`sender_snapshots`）、带标签头像表示集合（`AvatarInput` 的 `blob`/`public_url`）；字节按 SHA-256 去重到 `avatar_blobs`，公网 URL 按内容哈希去重到 `avatar_urls`，房间/快照只存 `AvatarRef` 短引用，投递时展开为 `AvatarRepresentation` 集合；OneBot 从 `get_group_info`/`get_group_member_info`/qlogo 上报（`--avatar-mode blob|public-url|both`），ACP 由 `room_name`/`sender_name` 提供；跨房间投递按消息对应历史快照渲染 `[房间名(id)/发送者名(id)]`，缺失时该侧为 `(id)`。**未实现**：`/get_avatar` 查询历史投递来源资料。不采用 hook 插件方案。 |
| T9 | done | Discord 适配器 | 已实现 `ccb-adapter-discord`：出站走频道 Webhook（逐条消息 `username`、`avatar_url`、剧透归属、`?wait=true` 取 `native_id`、可重试/不可重试失败与 `unknown`）；入站用 Bot Token 连 Gateway WebSocket（`GUILD_MESSAGES` + `MESSAGE_CONTENT`），只上报已注册房间的文本消息，过滤 Bot/Webhook/空消息，REST 读取频道名/guild 图标与作者头像昵称；出站支持头像表示集合按偏好消费（默认 `public_url,blob`，可由 `settings.avatar_preference` / `--avatar-preference` 调整）：`public_url` 直接使用，`blob` 可套模板或走可选 Cloudflare R2 公共桶上传（网关协议 `FetchAvatar`/`AvatarBlob` 取头像字节，适配器按 `avatars/<hash>` SigV4 PUT 并缓存 URL，失败按后续偏好降级并下次重试）。连接与房间配置由网关写入 `adapter_connections`/`adapter_rooms`（`settings` 对网关不透明），一个 Discord 适配器可维护多个频道房间、每房间独立 Webhook；OneBot 也支持从同两张表读取连接与房间（一个进程可维护多条 WS 连接），未登记时回落启动参数/环境变量。真实人类账号入站与出站链路均已通过。 |
| T10 | done | 真实链路补充测试 | 插件声明的 `/approve` 与 `/reject`、Agent 知票号并回传、插件权限链路，以及 ACP 会话 broken 后的显式报错与手动恢复均已完成真实 SnowLuma + 真实 ACP 链路验证。 |
| T11 | done | 跳过投递状态与适配器投递策略 | 新增终态 `DeliverOutcome::Skipped` / `DeliveryStatus::Skipped`（`skip_reason`）并跨 proto/core/store/gateway 与 `delivery_update` 持久化；core 保留规范消息、投影与投递记录且不自动重试。OneBot 适配器新增自有 SQLite 策略库与 `--state-db` / `--set-policy` / `--get-policy` 管理入口；`mention_all_only` 仅放行含规范 `@全体` 段的消息，其余在发送前回报 `Skipped`。 |
| T12 | done | Agent 历史消息查询工具 `ccb:query_messages` | 新增只读内置工具（Neutral / Class A / 权限字符 `r`），按调用者房间的 MergedRoom 成员资格查询投影历史；支持递归 `and`/`or`/`not` 与 `eq`/`ne`/`gt`/`gte`/`lt`/`lte`/`in`/`contains` 过滤、`seq` 游标分页、可选投递详情（含 `skipped`）；core 定义独立查询 AST 与限制（深度 8、节点 64、`in` 32、`contains` 256、limit 1–100），SQLite 以固定字段参数化编译执行，Memory/SQLite 语义一致；跳过投递的消息仍可查询。 |
| T14 | done | 适配器配置统一入库与运行期热更新 | 所有适配器启动配置统一登记在网关的 `adapter_connections` / `adapter_rooms`（`settings` 对网关不透明，由适配器解释），网关启动时写入数据库并在某 `adapter_id` 登记时注入 `CCB_ADAPTER_CONFIG_DB` / `CCB_ADAPTER_ID`，适配器只读加载，未登记时回落启动参数或 `--config`。协议 v3 新增 `reload_config` / `reloaded`（协议 v4 新增 `fetch_avatar` / `avatar_blob`，协议 v5 头像载荷改为带标签 `AvatarSet` 且 `DeliverRequest` 展开 `AvatarRepresentation`）；网关每个轮询周期按数据库配置指纹检测 `runtime_config`、适配器表变化，通知受影响适配器热重载（OneBot 复用未变连接、Discord 更新 Webhook/房间/Bot Token、ACP 非进程配置就地生效且进程配置变化返回 `restart_required` 由网关重启），重建房间/MergedRoom/MCP sender 拓扑并保留已有房间资料，同时重载权限配置与权限插件句柄；适配器重载失败或被拒绝时关闭并按退避重启。`ccb:dispatch` 暂不处理。 |
| T13 | done | `ccb:send` 收敛为源房间正常广播 | 移除 MCP/工具公开的 `target_kind`/`target_id`，仅接受 `content`，旧目标参数显式拒绝；core 新增 `send_from_room`，按源房间所属全部 MergedRoom 投影到集合历史，并投递给成员并集减去源房间；源房间不在任何集合时仅保留 canonical 消息、不投影不投递。`ccb:dispatch` 底层按房间定向投递保持独立。 |
| T15 | done | 配置变量表与可选加密引用 | 新增 `config_vars` 表（`name`/`value`/`encrypted`/`sensitive`/`updated_at`），不被 `managed`/`mutable` 的拓扑与适配器配置同步清空或替换；配置字符串支持 `${var:name}` 插值与 `$${var:name}` 转义，读取边界（网关加载拓扑/适配器/权限配置、适配器 `load_adapter_config`）解析，普通配置表与 `runtime_config` 保持引用原文，未定义变量显式失败，不做递归解析；变量表摘要进入网关热更新指纹并触发适配器重载/拓扑重建。支持 AES-256-GCM 可选加密（密钥来自 `CCB_CONFIG_KEY_FILE`/`CCB_CONFIG_KEY`，AAD 绑定变量名）；新增 `ccb-config` 管理 CLI（`list`/`get`/`set`/`delete`，值从 stdin 读取）。 |

## 最近已验证

- 真实链路 `测试账号 OneBot 入站 → ccb-gateway → 真实 ACP Agent → MCP ccb:send → 桥接账号 OneBot 出站` 已通过（2026-12-18）。
- 真实 ACP 会话重启 `session/load` 续接已通过，同一 `session_id` 被加载；同时修复了重启后消息 ID 复用冲突（提交 `1b02f2a`）。
- 真实链路插件声明 `/approve`、Agent 知票号并回传、插件权限判定与批准后动作执行已通过（2026-12-19）。
- 审批与审计持久化已由 store 往返、extension 恢复/过期/重放/存储失败回滚、网关审计落盘与重启加载测试覆盖（2026-12-19）。
- 真实链路 ACP `session/load` 失败（`-32002 Resource not found`）会把会话标为 `broken`、保留原 `session_id` 并显式报错；后续投递持续报错且不静默新建，删除该 `room_id` 记录后重新投递会 `session/new` 并恢复 Agent 回合（2026-12-20）。
- 真实链路 `/reject <ticket_id>` 已单独验证：插件拒绝 `ccb:dispatch`、Agent 知票号并回传、测试账号发 `/reject` 后桥接账号回复 `rejected approval-ticket-N`，票据持久化为 `rejected`，原动作未执行，后续 `/approve` 同一票据返回 `ApprovalRejected`（2026-12-20）。
- 跳过投递与 `@全体` 策略已通过单元、适配器进程与完整网关链路测试：
  `Skipped` 落盘并在重开数据库后保留，普通消息在 `mention_all_only` 目标房间记录
  `Skipped` 且适配器不发出任何 OneBot 动作，随后 `@全体` 消息正常 `Sent` 并保留规范消息与投影（2026-12-20）。
- 真实链路 ACP 会话配置在线管理已验证：`multi-instance doubao-cli 1 doubao acp serve` 声明 `modes` 与 `_permissions`/`model`/`effort` 配置项，在线 `set_config`/`set_mode` 生效并收到服务端 `current_mode_update` / `config_option_update`，期望配置持久化到适配器 SQLite，重启 `session/load` 后续接同一 `session_id` 并重放偏离的期望配置，非法值与未知选项显式报错且不修改持久化期望值（2026-12-20）。
- `ccb:query_messages` 已由 core 查询语义（嵌套 `and`/`or`/`not`、字段/范围/`in`/子串、游标分页、权限范围与校验上限）、store 的 SQLite/Memory 一致性及重开持久化、extension 权限字符 `r` 与 strict 放行/拒绝、以及网关 MCP `tools/list`/`tools/call` 调用测试覆盖；跳过投递消息可携带 `Skipped` 投递详情被查到（2026-12-20）。
- `ccb:send` 已收敛为按源房间正常广播：core 按源房间所属 MergedRoom 投影、投递成员并集并排除源房间，extension 拒绝旧目标参数，网关 MCP 描述符仅暴露 `content`，ACP 假 Agent 与 OneBot 端到端链路测试均通过（2026-12-20）。
- 真实链路跨房间展示资料（T8 已实现部分）已通过：标准测试 mergedroom（两个私聊、两个群聊与 `agent:doubao/room-1`）中，测试账号私聊入站广播到其余三个 QQ 房间，Agent 调 `ccb:send` 回复广播到四个 QQ 房间且来源房不回投；前缀形如 `[qq:private/<id>/<昵称>(<id>)]`、`[豆包房间(agent:doubao/room-1)/豆包(doubao)]`；DB 中五个房间快照、发送者快照、3 条按内容 SHA-256 去重的头像 blob、投影 `seq=1/2` 与 8 条 `sent` 投递均核对通过（2026-12-21）。
- 真实 Discord 出站链路已通过（2026-12-21）：标准 mergedroom 加 `discord:channel/<id>` 房间，配置来自数据库 `adapter_connections`/`adapter_rooms`；测试账号 QQ 私聊入站 → 豆包 ACP `ccb:send` → QQ 四房间与 Discord 频道 Webhook 全部 `sent`，Webhook 读回内容/作者昵称/归属剧透与数据库一致；Bot Gateway 以 `MESSAGE_CONTENT` intent 连上并记录 `gateway ready as ccb`，频道快照名读回为 `ccb-test`。
- 适配器配置入库与热更新已通过测试覆盖（2026-12-21）：ACP 从 `adapter_connections`/`adapter_rooms` 加载连接与房间配置；OneBot 进程从数据库热重载连接与房间并重建新增连接；Discord 进程热重载房间与 Webhook；网关端到端测试验证数据库配置变更触发适配器重载、拓扑/MergedRoom 重建、权限重载与指纹去重（重复调用不重复通知）。
- 真实 Discord 入站链路已通过（2026-12-21）：人类账号在 `#ccb-test` 发 `hi`，网关经 Discord Bot Gateway 收到并投影广播，QQ 两个私聊与两个群共 4 条投递均为 `sent`（含各自 `native_id`），Agent 房间投递也为 `sent`；日志确认 `inbound adapter=discord room=discord:channel/<id>`。
- 真实适配器配置热更新链路已通过（2026-12-21）：网关以 `mutable` 模式启动真实 SnowLuma OneBot、Discord 与豆包 ACP，配置全部来自数据库；修改数据库 `adapter_rooms` 的 ACP 房间展示名后热重载不重启适配器，后续真实 Discord 回复归属变为新房间名；修改 ACP 连接进程配置触发适配器进程重启并成功续接会话；从 OneBot 与拓扑配置移除/恢复一个 QQ 群房间后热重载，Agent 回复投递由 5 条变为 4 条再恢复 5 条且适配器进程 PID 不变；新增/移除临时 Discord 房间触发 Discord 适配器就地重载与拓扑增删；权限配置热重载为 `strict` 空白名单时真实 `ccb:send` 被拒绝（审计 `deny`），加入 `"s"` 后同链路恢复成功（审计 `allow`，`strict allowlist`）；最终两个真实 QQ 群历史均查到标记消息。
- 真实链路 `ccb:query_messages` 已通过：测试账号 OneBot 入站含唯一标记的消息 → `ccb-gateway` 投影并投递给真实 ACP Agent → Agent 经 MCP 调用 `ccb:query_messages`（`content.text contains` 过滤、`include_deliveries=true`，返回对应 `seq`、`speaker`、`origin_room_id` 与 `sent` 投递详情）→ 经 `ccb:send` 回复 → 桥接账号在真实群内发出 `QUERY-RESULT`；`strict.allowlist = ["s", "r"]` 下审计记录 `allow`，核心 DB 中投影 `seq=1/2`、两条投递均为 `sent`（2026-12-20）。
- 协议 v4 与 Discord R2 头像上传已通过单元与进程测试（2026-12-21）：`FetchAvatar`/`AvatarBlob` 序列化往返；网关同步投递中按 hash 从仓库返回头像字节（fixture 端到端）；Discord 适配器从 R2 环境变量解析配置、SigV4 签名、上传 `avatars/<hash>` 并设置 `Content-Type`、Webhook 使用生成的 `avatar_url`，上传 500 时消息仍 `Sent` 且省略头像，下次同 hash 重试成功并命中内存缓存；未做真实 Cloudflare R2 凭证链路验证。
- 通用头像表示与 URL 去重已通过协议、core、store、OneBot、Discord 与网关测试（2026-12-21）：`AvatarSet`/`AvatarInput`/`AvatarRef`/`AvatarRepresentation` 往返与旧 `{hash, media_type}` 房间数据兼容；房间/发送者相同 `public_url` 共用内容哈希引用、仅变化时生成新快照、投递展开完整 URL；`avatar_urls` 重开保留且按 hash/URL 去重；OneBot `blob`/`public-url`/`both` 模式与不下载 URL 分支；Discord 默认优先 `public_url` 且不发 `FetchAvatar`，模板仅消费 `blob`，偏好可经 CLI/数据库设置解析。
- 配置变量与可选加密已通过 store/gateway/CLI 与真实链路验证（2026-12-22）：`${var:name}` 插值、前后缀文本、多引用、`$${var:name}` 转义、非法/缺失引用行为；加密行在数据库中不含明文、错误密钥解密失败、`config_vars` 在 `replace_adapter_config`/`clear_topology` 后保留；`managed` 启动时解析拓扑与权限配置、数据库保留引用原文，变量修改触发 `reload_runtime_config` 重建拓扑；`load_adapter_config` 解析连接/房间 settings 与房间 ID 且原始行保持引用；`ccb-config set/list/get/delete` 加密路径冒烟通过；真实 SnowLuma + Discord 链路中 OneBot token、Discord Bot Token/Webhook 加密存于 `config_vars`，房间/适配器/权限配置使用 `${var:...}` 引用，5 条投递全部 `sent` 且 Discord 消息带头像，修改 `agent_room_name` 后网关热重载房间名更新且适配器 PID 不变，临时配置已清理。
- 非 R2 头像真实链路已通过（2026-12-22）：标准 mergedroom 加 Discord 测试频道，真实 SnowLuma OneBot 入站 → 网关 → Discord Webhook 三种非 R2 链路均 5 条投递 `sent` 且 Discord 消息带头像：`public-url` 直连（`avatar_urls=4`、`avatar_blobs=0`）、`both` + 默认偏好 `public_url,blob`（`avatar_urls=4`、`avatar_blobs=4`，优先使用 `public_url`）、`blob` + `avatar_url_template`（`avatar_blobs=4`、`avatar_urls=0`）；发送者与私聊房间相同头像共用同一 URL hash，临时配置已清理。
