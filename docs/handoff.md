# CCB 交接文档

更新：2026-12-24

## 1. 当前仓库状态

- 主工作仓库：`/home/nixos/Documents/code/ChatChatBridge`，分支 `main`；远程 `origin = https://github.com/DataEraserC/ChatChatBridge`（公开仓库）。历史中的真实 QQ 号、群号、Discord/消息 ID 与会话 UUID 已统一替换为 12 位/18 位等合成占位值，并通过删除重建远程仓库清除了旧历史缓存。
- 最近提交主题：
  - `refactor(onebot): 文件中继配置下放到连接级`（`ccb-adapter-onebot` 文件中继按连接配置与单测/集成测试）
  - `fix(delivery): OneBot 容器文件投递新增 HTTP 文件中继`（真实 QQ/Discord 验证与文档）
  - `fix(delivery): 文件投递、独立来源归属与 ACP 断线重连`（含 `ccb-proto`/`ccb-extension`/ACP/OneBot/Discord/网关测试/prompt/文档）
  - `feat(content): 统一跨平台消息内容模型并支持图片投递`（含 `ccb_proto::content`、OneBot/ACP/Discord 适配与文档）
  - `refactor(acp): 将 Agent prompt 模板外置为运行时文件`
  - `feat(acp): 支持唤醒条件与 Agent 身份工具说明`
  - `feat(config): 支持配置变量表与可选加密引用`
- 工作区应保持干净；未跟踪目录 `.codeartsdoer/`、`.security/` 保留原状，不提交。
- 当前验证命令：`cargo test --offline --workspace`；若 shell 继承了生产 `CCB_ADAPTER_CONFIG_DB` / `CCB_ADAPTER_ID` / `CCB_GATEWAY_MCP_*` / `CCB_CONFIG_KEY_FILE` 等变量，需先 `env -u <这些变量>` 清掉，否则 ACP 进程测试会读取生产配置库。提交前只对改动 Rust 文件运行 `rustfmt --edition 2024 <file>`，不要运行 `cargo fmt --all`。
- 旧 ACB checkout `/home/nixos/Documents/code/AgentChatBridge` 不要改动。
- 未 push 的提交可 `GIT_CONFIG_GLOBAL=/dev/null git -c credential.helper='!gh auth git-credential' push -u origin main`（全局 git config 把 GitHub HTTPS 重写成不可用 SSH）；不要提交真实 `gateway.toml`、`bootstrap.toml`、`config.key`、SQLite 状态或任何 token/webhook。

## 2. 已实现的核心能力

### 配置变量与密钥

- `ccb-store` 新增 `config_vars(name, value, encrypted, sensitive, updated_at)` 表与 `crates/ccb-store/src/config_vars.rs`。
- 支持 `${var:name}` 字符串插值与 `$${var:name}` 转义，解析发生在网关加载配置与适配器 `load_adapter_config` 读取时；普通配置表与 `runtime_config` 保留引用原文。
- 可选 AES-256-GCM 加密（AAD 绑定变量名），密钥来自 `CCB_CONFIG_KEY_FILE`（32 原始字节或 64 hex）或 `CCB_CONFIG_KEY`（64 hex）。
- `ccb-config` CLI：`list` / `get <name>` / `set <name> [--encrypted] [--sensitive]`（值从 stdin 读）/ `delete <name>`。
- `config_vars` 不被 `managed`/`mutable` 拓扑与适配器配置同步清空或替换；变量摘要进入热更新指纹。

### ACP 唤醒条件与 prompt 注入

- ACP 房间 `settings` 新增：
  - `wake_condition = { contains_any = ["doubao", "豆包"], wake_on_reply = true }`：大小写不敏感匹配消息内容；`wake_on_reply` 默认 `true`，回复本 Agent 的消息也直接唤醒，设为 `false` 可关闭该行为；不匹配返回 `Skipped`，不创建 ACP 会话、不调用 ACP，但消息仍在 MergedRoom 历史中。
  - `instructions`：提示词补充说明文件路径数组（仅数组），按顺序拼接后渲染到 `{{instructions_block}}`；每次投递读取文件，修改路径映射会触发热重载。
  - `prompt_file`：运行时读取的 prompt 模板路径；**每次投递重新读取**，改文案无需重编译或重启。
  - `prompt_blocks`：按房间配置的提示词块文件路径数组映射（仅数组，按顺序拼接）；模板用 `{{block:<name>}}` 插入，未配置的块渲染为空，配置了但文件读取失败会报错；每次投递重新读取文件内容，修改路径映射会触发热重载。用于按房间启用不同提示词片段，不按测试/非测试环境硬编码。
- 模板文件：`deploy/agent-prompt.md`，支持占位符 `{{agent_name}}`、`{{room_id}}`、`{{sender_id}}`、`{{room_display}}`、`{{merged_rooms}}`、`{{wake}}`、`{{last_wake}}`、`{{block:<name>}}`、`{{instructions_block}}`、`{{delivery}}`；`{{last_wake}}` 提示该房间上次成功唤醒的消息 ID，并提醒 Agent 可按需调用 `ccb:query_messages` 查看部分上下文，ID 持久化在 ACP 会话库的 `acp_agent_wake_state` 表，可用房间设置 `include_last_wake = false` 关闭该提示；ACP worker 在每轮 prompt 结束时会按 `batch_max_messages`（默认 20，1 关闭）合并队列中连续的待投递消息，以一次 `session/prompt` 处理，减少多轮往返 token 消耗。
- 未配置 `prompt_file` 时回退旧的 `[房间/发送者] 内容` 格式。
- 生产配置两个豆包房间均已配置 `prompt_file = "/home/nixos/Documents/code/ChatChatBridge/deploy/agent-prompt.md"`。

### 规范消息内容模型（T16/T17）

- `crates/ccb-proto/src/content.rs` 定义平台无关的规范内容：
  - 形态：唯一 `{"text": "<纯文本摘要>", "segments": [...]}`（纯文本也包含 `text` 段，`text` 为全部 text 段拼接摘要）；只接受 `text`/`segments` 顶层字段，未知顶层字段（如旧误用的 `files`）解析失败，`ccb:send` 在工具调用时即返回参数错误。引用关系保存在 `content.segments` 中有序 `quote` 段，顶层 `reply_to` 字段已删除。
  - 规范段：`text`、`at`（`target`/`all`）、`quote`（`message_id`）、`image`（`url`，可选 `name`/`mime`/`width`/`height`/`size`）、`file`（`url` 与 `path` 二选一，可选 `name`/`mime`/`size`）、`opaque`（`platform`+`payload`，平台私有兜底）。
  - 未知段类型与跨平台 `opaque` 必须占位降级（`[未知消息段: video]` / `[qq 消息段: face]`），不能让整条投递失败。
  - 图片媒体契约：`image.url` 是投递时可被任意 CCB 适配器直接 GET 的 http(s) 地址（允许短期签名 URL）；消费适配器必须自己下载字节再以目标平台方式上传，不假设目标平台服务器能抓取来源 URL；下载失败回落为原 URL（如 Discord embed）或文本占位，不影响投递成功。
  - 文件媒体契约：`file.url` 为 http(s) 地址或 `file.path` 为适配器本机可读绝对路径；适配器必须自己读取/下载字节并作为附件上传，不能只发路径文本。OneBot 在发任何消息前逐个准备文件，任一失败整次返回不可重试失败且不发动作；OneBot 跑在 podman/docker 容器时按连接启用文件中继：在 `adapter_connections.settings.file_relay_base` 写容器可达暴露地址（如 `http://host.containers.internal:3131`），适配器把 `file.path` 复制到 `--file-relay-dir` 并换成 `{file_relay_base}/f/<token>/<文件名>` 只读 URL，容器通过 `host.containers.internal` 取回；未写该键的连接不中继、本地路径原样透传。进程级只保留共享服务端参数 `--file-relay-listen`（默认 `0.0.0.0:3131`）/`--file-relay-dir`（默认 state-db 同目录 `relay/`）/`--file-relay-max-bytes`（默认 4 GiB），且仅当至少一条连接设置 `file_relay_base` 时才启动监听；数据库模式下拒绝进程级 `--file-relay-base`（独立单连接模式仍可用）。`file.url` 原样透传由 OneBot 下载。Discord 在单条消息内上传，文件失败按链接/不可用占位降级。`file` 段支持 `ccb:send` 的规范内容，Agent prompt `deploy/agent-prompt.md` 已给出示例并明确不要用顶层 `files`。
  - `render_text` 用于 ACP prompt / 唤醒匹配：`[图片: url]`、`[文件: 名称 来源]`、`[引用: id]`、未知/不透明段占位。
- 来源归属（T17）：`ccb_proto::port::attribution_text` 统一生成 `[房间名(id)/发送者名(id)]@M1,M2`（唯一 merged 不显示后缀）；适配器把归属作为独立消息先发，不拼进正文，归属发送失败则不发送正文/附件。平台差异只在适配器内部处理。
- 适配器映射：
  - OneBot：入站 `image`/`file` 仅在 http(s) URL 时映射为规范段，否则回落 `opaque(qq)`；其他未知段保留 `opaque(qq)`。出站按平台能力拆成独立归属文本消息 → 正文消息（纯文字/提及，不含归属）→ 逐个文件 `upload_group_file`/`upload_private_file` 上传；文件先全部准备（本地路径校验可读并按需经 HTTP 文件中继换成容器可访问 URL，http(s) URL 原样透传），任一失败整次返回不可重试失败且不发任何动作；`opaque(qq)` 还原，其他 `opaque`/未知段文本占位。文件中继按连接 `settings.file_relay_base` 启用、按 128-bit 随机 token 只读提供文件，默认保留 24 小时后清理，`--file-relay-max-bytes` 默认 4 GiB。
  - Discord：出站拆成两条 Webhook 消息——先发独立归属消息（`||...||` spoiler），再发正文消息（文字/提及与图片、文件附件合并在同一条 multipart 请求；`image`/`file` 合计 ≤10 个、单文件 ≤8 MiB、合计 ≤24 MiB；图片下载失败回落 `embeds[].image.url`，文件失败回落正文链接/不可用占位）；`native_id` 取正文消息 ID。入站：文本 + 图片附件 → `image` 段、非图片附件（http(s) URL）→ `file` 段。
  - ACP：`render_delivery` 使用 `ccb_proto::content::render_text`，图片以 `[图片: url]`、文件以 `[文件: 名称 来源]` 告知 Agent。`session/prompt` 前检测连接已关闭（如空闲后 `doubao acp serve` 退出）或 prompt 返回 `connection closed` 时，丢弃旧连接、按已有 `session_id` 重新初始化/`session/load` 续接并重试一次；仍失败才报错。
- `ccb-adapter-discord` 启用 `ureq` 的 `multipart` feature（`Cargo.lock` 增加 `mime_guess`/`getrandom` 等依赖）。

## 3. 生产环境状态

- 当前项目**不由 Nix 构建/打包**：`~/nix-config` 只生成 systemd 用户服务，运行本地 `target/release` 二进制。
- nix-config 仓库 `/home/nixos/nix-config`（分支 `replay/upstream-2026-11-22`）已提交 `69d9f0b8 feat(ccb): 新增 CCB 本地仓库开机自启服务`；模块 `modules/nixos/base/downstream/ai/ccb/default.nix`，`hosts/idols-ai/downstream.nix` 启用，`preservation-downstream.nix` 已同步到 3 个 host；`just build-host ai-gnome-wayland` 已通过，用户已执行 `just gnome-wayland`。
- systemd 用户服务：`ccb-gateway.service`，`wantedBy = default.target`（用户 linger 已启用），当前 `active (running)`；最新 release 已于 2026-12-24 02:20:52 重启生效（包含 `Delivery.parts` 引用语义、适配器线协议 v8 与连接级文件中继）；生产 `deliveries` 表 4266 行已迁移为 `parts` 并全量反序列化校验，迁移前备份为 `~/.local/state/ccb/ccb.sqlite3.bak-before-delivery-parts-20261224`，Discord Gateway 已就绪。`qq-main` 在 `adapter_connections.settings.file_relay_base = "http://host.containers.internal:3131"` 启用中继；OneBot 适配器仅以进程级共享服务端参数 `--file-relay-listen 0.0.0.0:3131 --file-relay-dir /home/nixos/.local/state/ccb/relay` 启动（无 `--file-relay-base`），文件服务按需监听 `0.0.0.0:3131`，`runtime_config(key='gateway')` 已同步上述连接级配置。
  - 两个豆包 ACP 连接（`doubao-prod-main`、`doubao-test-main`）的 `argv` 均追加 `--model person-deepseek-v4-1-flash-261017`；因 `session/load` 会恢复会话原模型，两个 `session_db_path` 的 `acp_agent_sessions.config_options` 也持久化为 `{"model":"person-deepseek-v4-1-flash-261017"}`。已验证 `doubao-test` 触发后日志出现 `acp session config model=person-deepseek-v4-1-flash-261017`，`doubao-prod` 下次 `session/load` 时应用同一配置。
  - 非登录 shell 查询需：`XDG_RUNTIME_DIR=/run/user/1000 DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus systemctl --user status ccb-gateway`
  - 日志：`journalctl --user -u ccb-gateway`。
- 持久目录（首次 preservation 会隐藏切换前创建的同名 home 文件，后续配置写入当前挂载目录）：
  - `~/.config/ccb/`：`gateway.toml`、`bootstrap.toml`、`config.key`、`setup-discord-prod.sh`（600/700）。
  - `~/.local/state/ccb/`：`ccb.sqlite3`、`agent_sessions_prod.sqlite3`、`agent_sessions_test.sqlite3`、`onebot.sqlite3`、`workspace/`。
- `config_vars` 已写入（不记录真实值）：加密 `onebot_token`、`discord_bot_token`、`discord_prod_webhook_url`、`discord_test_webhook_url`；明文 `onebot_port=53001`、`qq_prod_group_id=200000000003`、`doubao_prod_room_name=豆包生产房间`、`doubao_prod_sender_name=豆包`、`avatar_pref=public_url,blob`、`perm_allow=s`、`perm_query=r` 等。
- 当前生产 mergedroom：
  - `prod-verify`：`qq:group/200000000003`、`agent:doubao/prod-1`（adapter `doubao-prod`，有唤醒条件）、`discord:channel/900000000000000002`。
  - `standard`：`qq:private/100000000001`、`qq:private/100000000002`、`qq:group/200000000002`、`qq:group/200000000001`、`agent:doubao/room-1`（adapter `doubao-test`，无唤醒条件）、`discord:channel/900000000000000001`。
- 权限：`bootstrap.toml` 为 `strict`，allowlist 通过 `${var:perm_allow}`/`${var:perm_query}` 放行 `s` 与 `r`。

## 4. 已验证的真实链路

- 唤醒条件：`@桥` 消息不含唤醒词 → 豆包投递 `skipped`、不创建 ACP 会话，Discord 正常 `sent`；`@doubao 说话` 唤醒豆包并创建新 ACP 会话，豆包 `ccb:query_messages`/`ccb:send` 均 `ok=true`，回复投递 QQ 群与 Discord。
- QQ 图片 → Discord（2026-12-22）：`msg-44`（图片-only）与 `msg-46`（图文混排）在 QQ 私聊入站，规范内容解析出 `image` 段；投递 Discord 频道 `native_id` 分别为 `900000000000000013`、`900000000000000014`，其余 QQ 房间与 `agent:doubao/room-1` 全部 `sent`；豆包在 ACP 侧收到 `[图片: url]` 并读取到图片内容。
- Discord 图片 → QQ/Agent（2026-12-22）：`msg-42` 入站解析为 `text` + 带 `mime`/`width`/`height`/`size` 的 `image` 段（Discord CDN URL），4 个 QQ 房间与 `agent:doubao/room-1` 投递全部 `sent`。

- 文件投递、独立来源归属与 ACP 断线重连已通过全工作区测试、release 部署与真实 Discord 适配器验证（2026-12-22）：`cargo test --offline --workspace` 全绿。真实 Discord 测试频道验证：归属消息 `900000000000000011` 为 `||[豆包测试房间(agent:doubao/room-1)/豆包(doubao)]@M1,M2||`，正文消息 `900000000000000012` 含文字与附件 `ccb_e2e_test.txt`（47 字节、`text/plain`），无 embed。
- **真实 QQ 群触发与容器文件投递已验证（2026-12-22 04:40）**：从 SnowLuma 账号 `100000000002` 的 OneBot HTTP（端口 `53020`）以群 `200000000001` 发送触发消息（`message_id=40000001`），网关入站 `qq:group/200000000001`、ACP 加载会话 `00000000-0000-4000-8000-000000000001`，豆包 `ccb:send` 生成 `bridge-prod-msg-67`（文字 + `file.path=/tmp/ccb_e2e_test.txt`），5 个目标房间全部 `sent`：QQ 群 `200000000001` 独立归属消息 `40000003`、正文 `-40000004`、文件消息 `-40000005`（`get_msg` 读回 `file=ccb_e2e_test.txt`、83 字节）；QQ 另外三个房间与 Discord 均收到文件（Discord 消息 `900000000000000015` 附件 83 字节 `text/plain`）。
- 文件中继真实网络已单独验证（2026-12-22 04:40）：SnowLuma 容器通过 `http://host.containers.internal:3131/f/<token>/...` 下载宿主文件并成功执行 `upload_group_file`（日志 `staged http source ccb_e2e_test.txt (83 bytes)`、`highway upload done`），证明容器到宿主 `3131` 端口可达。
- **连接级文件中继迁移已验证（2026-12-22 05:05）**：生产 `qq-main` 连接配置 `file_relay_base`、适配器 args 移除 `--file-relay-base` 后重启，文件中继按需监听 `0.0.0.0:3131`；再次从 `100000000002` 触发群 `200000000001`（触发消息 `40000002`），`bridge-prod-msg-79` 五个目标房间全部 `sent`；SnowLuma 日志显示 `200000000002`、`200000000001` 群文件及 `100000000002`、`100000000001` 私聊文件共 4 次上传均从 `http://host.containers.internal:3131/f/...` 拉取（`staged http source ccb_e2e_test.txt (83 bytes)`）。
- **跨平台拆分投递引用语义（2026-12-24）**：全工作区 `cargo test --offline --workspace` 全绿，release 构建并重启 `ccb-gateway` 成功；Adapters 均以 v8 连接，OneBot 已连接 SnowLuma WS。核心验收 `cross_room_quote_preserves_delivery_part_semantics` 覆盖拆分正文第三段跨 QQ 房间引用、文件块、独立归属与 Discord 单消息整条引用及预览。
- 说明：本次真实 QQ 测试在 04:39 重启后立即触发，未单独等待 10 分钟空闲窗口；ACP 断开自动重连逻辑由代码与测试覆盖，如需复现真实空闲断线可在下次空闲后触发并查 `ccb-adapter-agent-acp` 日志。
## 5. 下一步建议

1. 按需 push；push 前确认不包含本地配置/状态/真实 token。
2. 文件投递与容器文件中继已完成真实 QQ/Discord 链路验证；如需验证 ACP 空闲 10 分钟后的真实断线重连，等待空闲窗口后从 `100000000002` 触发并在网关日志确认 `acp connection closed ... reconnecting`。
3. 后续语音/视频等媒体，先在 `ccb_proto::content` 新增规范段与媒体契约，再让各适配器按语义映射；新段类型对旧适配器继续以未知段占位降级。
4. 其他功能待办见 `docs/plan/todo-ledger.md`（T2/T4 hold，T8 余 `/get_avatar` pending）。