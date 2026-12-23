# 运行、验证与排查

本页面向使用官方适配器的用户，说明如何观察运行状态、验证端到端链路、处理常见告警并安全备份。

## 1. 启动与日志

```bash
./target/release/ccb-gateway \
  --config ~/.config/ccb/gateway.toml \
  --bootstrap ~/.config/ccb/bootstrap.toml
```

启动日志应包含：

```text
ccb-gateway: started; mcp endpoint 127.0.0.1:<port>
ccb-adapter-onebot: connected to ws://127.0.0.1:<port>/
```

常驻运行交给 systemd 等进程管理器（示例见 [配置与密钥](configuration.md)），不要挂在临时终端会话里。适配器是网关子进程；重启/停止网关会一起停止适配器。网关输出到 journald 时用：

```bash
journalctl --user -u ccb-gateway -f
```

不要在公开渠道贴出完整日志中的 token、Webhook URL、Cookie 或私密消息正文。

## 2. 端到端验证

1. 用测试发送账号或群成员向目标群/频道发送一条普通消息，触发 Agent（如果 ACP 房间配置了 `wake_condition`，消息需匹配关键词）；消息应保留在 MergedRoom 历史中。
2. 观察网关日志依次出现：

   ```text
   ccb-gateway: inbound adapter=qq room=qq:group/<group-id> sender=<sender-id>
   ccb-gateway: mcp call ccb:send from <agent-room-id>/<sender-id> ok=true
   ```

   若有失败、结果未知或被跳过的投递，会打印汇总：
   `ccb-gateway: flush sent=<n> failed=<n> unknown=<n> skipped=<n> pending_retry=<n>`。
3. 在目标平台确认消息顺序：先看到独立来源归属消息，再看到正文消息和（如有）附件消息。Discord 归属带 spoiler 遮罩；QQ 群中文件以单独文件消息出现。
4. 用 OneBot HTTP API（如 `get_msg` / 群客户端）或 Discord 频道确认桥接账号/Bot 实际发出的消息。

仓库自带无外部依赖的端到端测试（假 OneBot WebSocket、假 ACP Agent 子进程）：

```bash
cargo test --offline -p ccb-gateway
```

## 3. 热更新与重启

- `managed` 模式下修改数据库中的 `runtime_config("gateway")`、`adapter_connections`、`adapter_rooms` 会触发热更新；修改 `gateway.toml` 文件本身需要重启网关才重新覆盖数据库。
- 能就地重载的配置（例如 OneBot 连接 URL/token、Discord 房间/Webhook、ACP 房间展示名）无需重启；ACP 的 `argv`/`cwd`/`env` 等进程级变化会导致网关自动重启该适配器进程。
- 适配器进程退出会按退避策略（初始 500ms，上限 10s）自动重启；重启窗口内投递保持 `pending`，恢复后自动 flush。重启后注册的房间与发送者绑定必须与初次一致，否则网关保持退避并报错。
- 投递写入后若适配器断开/超时，结果记为 `unknown` 而不自动重试（桥级 at-most-once）；确认需要重发时由 Agent 调用 `ccb:retry_delivery`（参数 `message_id` 与 `target_room_id`，仅允许 `unknown` 重新入队为 `pending`）。
- `Skipped` 是终态：表示目标适配器按自身策略明确未呈现/触发（例如未匹配唤醒条件、`mention_all_only`），不自动重试；`retry_delivery` 对其返回冲突。

## 4. 常见问题排查

| 现象 | 优先检查 |
| --- | --- |
| 网关启动失败：引用未登记房间 | `[[rooms]]`、`[[adapter_connections]]`、`[[adapter_rooms]]`、`[[merged_rooms]]` 是否齐全且 ID 一致；重复 `adapter_id` 或重复连接到同一房间也会失败 |
| 配置变量未定义/解密失败 | `ccb-config list` 是否有该变量；`CCB_CONFIG_KEY_FILE` 或 `CCB_CONFIG_KEY` 是否正确注入到网关和适配器子进程；变量名只允许 ASCII 字母数字 `_-.` |
| OneBot 重复连接/鉴权失败 | 停掉旧网关进程；确认 `url`/`token` 与 OneBot 实现一致；同一账号 WS 会话同时只能被一个进程使用 |
| OneBot `file.path` 在容器里找不到 | 在该连接 `settings` 配置 `file_relay_base`（容器可达地址），确认共享服务端 `--file-relay-listen`/`--file-relay-dir` 正常；检查 `file_relay_max_bytes` 和容器到宿主 3131 的连通性 |
| OneBot 消息被 `Skipped` | 目标房间是否设置了 `mention_all_only`；消息是否含 `@全体` 规范段 |
| Discord 收不到入站消息 | Bot Token 是否有效；Bot 是否加入 guild 并具备读消息权限；Developer Portal 是否开启 `MESSAGE_CONTENT` intent；频道房间是否已登记 |
| Discord 出站 401/403/404 | 房间 `settings.webhook_url` 是否与频道匹配、是否被删除；不要把完整 Webhook 发到公开渠道 |
| ACP Agent 不响应 | `wake_condition` 是否匹配；MergedRoom 是否包含 Agent 房间；检查日志 `acp session options` 与超时设置 |
| ACP 会话 `broken` | `session/load` 不可恢复；备份后删除该房间记录重建会话；不要反复重试同一个失效 `session_id` |
| 模型未生效 | 检查连接 `argv` 是否含 `--model`，并确认已有会话的 `config_options` 或控制 socket `set_config` 已设置正确模型 ID |
| 审批/工具调用被拒绝 | 检查 `bootstrap.toml` 的 `permission.mode`、`strict.allowlist` 与 `admins`；`plugin` 模式检查 `[[plugins]]`、状态文件，以及调用者 `effective_sender` 在官方权限插件中是否有对应权限字符/角色 |

## 5. 备份、安全与恢复

- 备份核心库 `ccb.sqlite3`、各 ACP 会话库 `agent_sessions*.sqlite3`、OneBot 策略库 `onebot.sqlite3`、`gateway.toml`、`bootstrap.toml` 与密钥文件；备份文件权限保持 `600`。
- 备份命令示例：

  ```bash
  sqlite3 ~/.local/state/ccb/ccb.sqlite3 ".backup /path/to/backup/ccb.sqlite3"
  ```

- 审批状态恢复语义：pending 审批票据及请求快照跨重启恢复，TTL 按原签发时间计算，过期直接标为 expired；已批准但尚未执行的待执行队列不持久化，重启后不会自动补执行，票据保持已消费。审计日志只追加，编号跨重启接续；持久化写入失败时审批变更回滚并报错。
- 不要把真实 token/Webhook 写进命令行参数、仓库、公开日志或 issue；用 600 配置文件或加密的 `config_vars`。加密只保护静态数据库/备份，不能防止进程或 root 读取运行期内存。
- 生产环境可使用 `mode = "strict"` 并最小化 `strict.allowlist`，或使用官方权限插件 `mode = "plugin"`（v2 使用 SQLite 权限库 `permission.sqlite3`，备份该文件并保持 `600`）；`strict` 的 admin rescue 与权限插件一样按 `effective_sender` 判定。