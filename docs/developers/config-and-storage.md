# 配置、数据库与热更新

本页面向 CCB 开发者，说明核心数据库、`runtime_config`、`adapter_connections`/`adapter_rooms`、`config_vars`、热更新指纹、`managed`/`mutable` 同步语义和审批持久化。用户侧操作教程见 [用户文档 · 配置与密钥](../users/configuration.md)。

## 1. SQLite 数据库划分

- **核心数据库**（`gateway.toml` 的 `database_path`，默认 `state/ccb.sqlite3`）：房间、消息、MergedRoom 投影、投递、审批快照、审计日志、`runtime_config`、`adapter_connections`、`adapter_rooms`、`config_vars`、头像 blobs/urls。
- **ACP 会话数据库**（每个 ACP 适配器连接 `session_db_path`，默认 `state/agent_sessions.sqlite3`）：`acp_agent_sessions(room_id, session_id, status, error, session_mode, config_options, ...)`。与核心库物理分离，由 ACP 适配器维护 schema。
- **OneBot 策略数据库**（`--state-db`）：`onebot_delivery_policies` 等适配器自有状态，投递时实时读取。
- 各数据库目录不存在时启动自动创建；备份时分别备份。

### 核心库中的消息、回复关系与 MergedRoom 逻辑房间

- `messages(id, origin_room_id, native_message_id, data)`：每条 canonical 消息只存一份完整 JSON。`data` 中包含 `speaker`、`content` 以及回复关系：
  - `reply_to`：第一引用目标的 canonical `MessageId`；
  - `reply_to_message_ids`：完整引用目标列表（有序去重，第一项与 `reply_to` 相同）。
  - 入站平台回复在 `ingest` 时按当前房间入站消息/历史投递解析成 canonical ID 后写入；`ccb:send` 生成消息中的 canonical `quote.message_id` 在创建时归一化写入；`publish_reply` 的显式回复目标与内容中的 canonical quote 同样合并写入。无法解析到 CCB 已有消息的平台原生回复不会伪造 canonical 关系。
- `message_projections(merged_room_id, message_id, seq)`：MergedRoom 逻辑房间时间线索引，不存渲染内容。包含源房间的每个 MergedRoom 都会得到一条投影，`seq` 在每个 MergedRoom 内单调递增；`query_messages` 通过 `JOIN messages` 返回完整 canonical 消息（含回复关系）。
- 写入原子性：`ingest`、`send_from_room`、`publish_reply` 走 `Repository::commit_new_message`，SQLite 在单个事务中写入 `messages` + 全部 `message_projections` + 初始 `deliveries`；冲突/错误整体回滚。投递成功、失败或跳过只改变 `deliveries`，不影响逻辑房间历史。
- 历史数据回填：网关启动时幂等执行 `backfill_reply_relations`，补齐旧版本遗留的“生成消息仅有 canonical `quote` 段而 `reply_to`/`reply_to_message_ids` 为空”以及“只有 `reply_to` 单值、缺少 `reply_to_message_ids`”的记录；只接受确实存在于 `messages` 的 canonical 目标。回填完成后再接入正常请求。
- 明确边界：`send_to_room`（`ccb:dispatch` 底层定向投递）不写投影；不在任何 MergedRoom 中的房间没有投影；拓扑新增成员不自动回填加入前的历史消息投影。

## 2. 网关拓扑与适配器配置表

`gateway.toml` 的主要结构：

- `[[rooms]]`：平台/Agent 房间登记（`id`、`adapter_id`、可选 `capabilities`）；
- `[[adapter_connections]]`：`id`、`adapter_id`、`settings`（不透明 JSON，连接级配置；例如 OneBot 的 `account`/`url`/`token`/`file_relay_base`，ACP 的 `argv`/`cwd`/`session_db_path` 等）；
- `[[adapter_rooms]]`：`room_id`、`adapter_id`、`connection_id`、`settings`（不透明 JSON，房间级配置；例如 Discord `webhook_url`、ACP `sender_id`/`prompt_file`/`wake_condition`、OneBot/Discord 的 `card = { render = "text" 或 "image" }`）；
- `[[merged_rooms]]`：`id` + `rooms`；
- `[[adapters]]`：外部适配器子进程定义（`adapter_id`、`command`、`args`、`env`、`cwd`、超时）；
- `[[plugins]]`：外部插件进程定义（`plugin_id`、`command`、`args`、`env`、`cwd`、超时）。

`runtime_config` 按 key 保存 JSON：`gateway` 保存整份拓扑（包含 adapters 与 adapter_connections/adapter_rooms），`permission` 保存权限配置。`config_vars` 的摘要也纳入热更新指纹。

## 3. `managed` 与 `mutable` 同步语义

- `config_mode = "managed"`（默认）：每次网关**启动**时用配置文件覆盖数据库中的拓扑、适配器配置和权限配置；启动后的运行期以数据库为准，修改数据库会触发热更新，修改文件需重启才覆盖数据库。
- `config_mode = "mutable"`：首次启动写入数据库，之后拓扑、连接/房间配置全部以数据库为准，不再回读文件。
- 两种模式下 `adapter_connections`/`adapter_rooms` 同步都不会清空或覆盖 `config_vars` 表；`config_vars` 必须独立管理（`ccb-config`）。
- 写入适配器连接/房间配置时应完整替换而不是部分提交，避免适配器读到中间状态。
- `runtime_config` / 连接 / 房间 / 配置变量内容变化通过指纹检测：配置变量变更加入热更新指纹并通知适配器 `reload_config`；拓扑或权限变化会重建对应状态。

## 4. 适配器配置分发

网关启动适配器子进程时注入 `CCB_ADAPTER_CONFIG_DB`、`CCB_ADAPTER_ID`、`CCB_GATEWAY_MCP_ENDPOINT`、`CCB_GATEWAY_MCP_TOKEN`（仅当该 `adapter_id` 在 `[[adapter_connections]]` 中登记时注入配置 DB/ID；未登记适配器回落到独立启动参数）。适配器通过 `load_adapter_config` 读取其 `adapter_connections.settings` 与 `adapter_rooms.settings`。

- OneBot：一个适配器进程可维护多条连接（每连接独立 WS），按 `adapter_rooms.connection_id` 路由目标房间；连接 `settings` 的 `file_relay_base` 按连接启用文件 HTTP 中继；进程级共享服务端参数 `--file-relay-listen`/`--file-relay-dir`/`--file-relay-max-bytes`，至少一条连接启用才监听，数据库模式拒绝进程级 `--file-relay-base`。
- Discord：一个连接多个频道房间；连接 `settings` 含 `bot_token`/`avatar_preference`/`avatar_url_template`/R2 字段/`timeout_ms`，房间 `settings.webhook_url`；Bot Token 变化重启 Gateway 线程，房间/Webhook/超时可就地更新。
- ACP：每个适配器恰好一条连接与一个绑定房间；`argv`/`cwd`/`env` 变化返回 `restart_required=true`，房间展示名等非进程配置可热更新；会话选项在 `session_db_path` 的 `config_options`/`session_mode`，不在网关数据库或 `gateway.toml`。

## 5. 配置变量、插值与加密

`config_vars` schema：

```sql
CREATE TABLE config_vars (
  name TEXT PRIMARY KEY,
  value BLOB NOT NULL,          -- 明文 UTF-8，或 nonce||ciphertext
  encrypted INTEGER NOT NULL DEFAULT 0,
  sensitive INTEGER NOT NULL DEFAULT 0,
  updated_at INTEGER NOT NULL
);
```

- 配置字符串支持 `${var:name}`（字符串内任意位置、多个引用、前后缀）；`$${var:name}` 转义为字面量；未定义变量显式报错；变量值不递归解析；`database_path` 不参与解析。
- 变量名只允许 ASCII 字母数字、`_`、`-`、`.`。
- 解析发生在读取边界：网关加载拓扑/适配器进程配置/权限配置时；适配器通过 `load_adapter_config` 加载连接/房间时；`runtime_config`、`adapter_connections`、`adapter_rooms` 中始终保存引用原文，不写回解析值。
- 加密：AES-256-GCM（AEAD，AAD 绑定变量名）；密钥不存数据库，按顺序读取 `CCB_CONFIG_KEY_FILE`（32 原始字节或 64 hex）或 `CCB_CONFIG_KEY`（64 hex）。缺少密钥/解密失败/变量未定义显式失败，不静默回退。`sensitive` 是管理元数据，解析器不把变量值写日志；加密只保护静态数据库/备份，不防进程/root 内存读取。
- `ccb-config` 命令：`set <name> [--encrypted] [--sensitive]`（值从 stdin 读）、`list`、`get <name>`；`--db` 指定核心库，`--key-file` 指定密钥文件。

## 6. 权限与审批持久化

- 信任根仅在 `bootstrap.toml` 的 `[permission]`：`mode`（`wide`/`strict`/`plugin`）、`authority`（插件 ID）、`fallback`（仅 `strict`）、`strict.allowlist`、`admins`（`SenderRef` 列表）。
- 插件模式不可用时回落 `strict` 并使 pending 审批失效；外部插件崩溃/超时/返回错误时同样 fail-closed。官方权限插件 `ccb-plugin-official-permission` 的状态文件与 CLI 控制面见 [官方权限插件](../plugin-developers/official-permission.md)；`strict` admin rescue 与插件判定均按 `effective_sender`。
- 审批票据绑定原请求快照、一次性、带 TTL；审批状态全量快照持久化在核心库，任务执行队列不持久化。
- 恢复规则：pending 票据与请求快照跨重启恢复，TTL 按原签发时间计算，已过期标 expired；已批准/拒绝/过期/失效保持终态；已批准但尚未执行的队列重启后不自动补执行，票据仍保持已消费；审计日志只追加并接续编号；持久化写入失败时审批变更回滚并报错。

## 7. 投递状态机与错误语义

- `pending` → 适配器结果：`sent` / `failed` / `unknown` / `skipped`；终态不会自动重试。
- 适配器可在返回 `Sent` 后通过 `delivery_update` 异步更新为 `failed`/`unknown`/`skipped`；网关校验目标房间归属后落库。
- `unknown`：迟到确认仍可纠正为 `sent`/`failed`，默认不自动重试；`ccb:retry_delivery` 仅允许把 `unknown` 重新入队为 `pending`，其他状态返回冲突。
- `skipped`：带 `skip_reason`，终态；迟到 `sent`/`failed` 更新忽略，不自动重试，`retry_delivery` 返回冲突。
- 适配器进程断开/超时导致投递结果未知时记 `unknown`，避免重复发送（at-most-once）。
- `Sent` 之后的异步失败（例如 ACP 后台加载会话/prompt 失败）可由适配器发 `delivery_update` 纠正，不自动重试。

## 8. 测试基线

修改配置/存储相关逻辑时至少运行：

```bash
env -u CCB_ADAPTER_CONFIG_DB -u CCB_ADAPTER_ID \
    -u CCB_GATEWAY_MCP_ENDPOINT -u CCB_GATEWAY_MCP_TOKEN \
    -u CCB_CONFIG_KEY_FILE -u STATE_DIRECTORY \
    cargo test --offline --workspace
```

测试应覆盖：`managed`/`mutable` 同步、配置变量插值与加密缺失报错、`adapter_connections`/`adapter_rooms` 热更新、热更新指纹、审批恢复与持久化失败回滚、连接级文件 relay 配置与独立单连接 CLI 兼容。