# CCB 交接文档

更新：2026-12-22

## 1. 当前仓库状态

- 主工作仓库：`/home/nixos/Documents/code/ChatChatBridge`，分支 `main`。
- 最近提交（均未 push）：
  - `feat(content): 统一跨平台消息内容模型并支持图片投递`（在 `c992916` 之后，含 `ccb_proto::content`、OneBot/ACP/Discord 适配与文档）
  - `c992916 refactor(acp): 将 Agent prompt 模板外置为运行时文件`
  - `90ea3f5 feat(acp): 支持唤醒条件与 Agent 身份工具说明`
  - `e63a315 feat(config): 支持配置变量表与可选加密引用`
- 工作区应保持干净；未跟踪目录 `.codeartsdoer/`、`.security/` 保留原状，不提交。
- 当前验证命令：`cargo test --offline --workspace`；若 shell 继承了生产 `CCB_ADAPTER_CONFIG_DB` / `CCB_ADAPTER_ID` / `CCB_GATEWAY_MCP_*` / `CCB_CONFIG_KEY_FILE` 等变量，需先 `env -u <这些变量>` 清掉，否则 ACP 进程测试会读取生产配置库。提交前只对改动 Rust 文件运行 `rustfmt --edition 2024 <file>`，不要运行 `cargo fmt --all`。
- 旧 ACB checkout `/home/nixos/Documents/code/AgentChatBridge` 不要改动。
- 未 push；不要提交真实 `gateway.toml`、`bootstrap.toml`、`config.key`、SQLite 状态或任何 token/webhook。

## 2. 已实现的核心能力

### 配置变量与密钥

- `ccb-store` 新增 `config_vars(name, value, encrypted, sensitive, updated_at)` 表与 `crates/ccb-store/src/config_vars.rs`。
- 支持 `${var:name}` 字符串插值与 `$${var:name}` 转义，解析发生在网关加载配置与适配器 `load_adapter_config` 读取时；普通配置表与 `runtime_config` 保留引用原文。
- 可选 AES-256-GCM 加密（AAD 绑定变量名），密钥来自 `CCB_CONFIG_KEY_FILE`（32 原始字节或 64 hex）或 `CCB_CONFIG_KEY`（64 hex）。
- `ccb-config` CLI：`list` / `get <name>` / `set <name> [--encrypted] [--sensitive]`（值从 stdin 读）/ `delete <name>`。
- `config_vars` 不被 `managed`/`mutable` 拓扑与适配器配置同步清空或替换；变量摘要进入热更新指纹。

### ACP 唤醒条件与 prompt 注入

- ACP 房间 `settings` 新增：
  - `wake_condition = { contains_any = ["doubao", "豆包"] }`：大小写不敏感匹配消息内容；不匹配返回 `Skipped`，不创建 ACP 会话、不调用 ACP，但消息仍在 MergedRoom 历史中。
  - `instructions`：附加说明。
  - `prompt_file`：运行时读取的 prompt 模板路径；**每次投递重新读取**，改文案无需重编译或重启。
- 模板文件：`deploy/agent-prompt.md`，支持占位符 `{{agent_name}}`、`{{room_id}}`、`{{sender_id}}`、`{{room_display}}`、`{{merged_rooms}}`、`{{wake}}`、`{{instructions_block}}`、`{{delivery}}`。
- 未配置 `prompt_file` 时回退旧的 `[房间/发送者] 内容` 格式。
- 生产配置两个豆包房间均已配置 `prompt_file = "/home/nixos/Documents/code/ChatChatBridge/deploy/agent-prompt.md"`。

### 规范消息内容模型（T16）

- `crates/ccb-proto/src/content.rs` 定义平台无关的规范内容：
  - 形态：纯字符串，或 `{"text": "<纯文本摘要>", "segments": [...]}`；`text` 供 `content.text` 查询与纯文本消费者使用。
  - 规范段：`text`、`at`（`target`/`all`）、`quote`（`message_id`）、`image`（`url`，可选 `name`/`mime`/`width`/`height`/`size`）、`opaque`（`platform`+`payload`，平台私有兜底）。
  - 未知段类型与跨平台 `opaque` 必须占位降级（`[未知消息段: video]` / `[qq 消息段: face]`），不能让整条投递失败。
  - 图片媒体契约：`image.url` 是投递时可被任意 CCB 适配器直接 GET 的 http(s) 地址（允许短期签名 URL）；消费适配器必须自己下载字节再以目标平台方式上传，不假设目标平台服务器能抓取来源 URL；下载失败回落为原 URL（如 Discord embed）或文本占位，不影响投递成功。
  - `render_text` 用于 ACP prompt / 唤醒匹配：`[图片: url]`、`[引用: id]`、未知/不透明段占位。
- 适配器映射：
  - OneBot 入站：`image` 仅在 http(s) URL 时作为规范 `image` 段，否则回落 `opaque(qq)`；其他未知段保留 `opaque(qq)`。出站：`opaque(qq)` 原样还原，其他 `opaque` 与未知段降级为文本占位。
  - Discord 出站：规范 `image` 段最多 10 张，适配器逐张下载（单张 ≤8 MiB、合计 ≤24 MiB）后以 Webhook multipart `files[n]` 附件上传（`payload_json` 中登记 `attachments`）；下载失败/超限回落 `embeds[].image.url`。入站：文本 + `attachments` 中图片附件映射为 `text`/`image` 段（非图片附件忽略）。
  - ACP：`render_delivery` 改用 `ccb_proto::content::render_text`，图片以 `[图片: url]` 告知 Agent。
- `ccb-adapter-discord` 启用 `ureq` 的 `multipart` feature（`Cargo.lock` 增加 `mime_guess`/`getrandom` 等依赖）。

## 3. 生产环境状态

- 当前项目**不由 Nix 构建/打包**：`~/nix-config` 只生成 systemd 用户服务，运行本地 `target/release` 二进制。
- nix-config 仓库 `/home/nixos/nix-config`（分支 `replay/upstream-2026-11-22`）已提交 `69d9f0b8 feat(ccb): 新增 CCB 本地仓库开机自启服务`；模块 `modules/nixos/base/downstream/ai/ccb/default.nix`，`hosts/idols-ai/downstream.nix` 启用，`preservation-downstream.nix` 已同步到 3 个 host；`just build-host ai-gnome-wayland` 已通过，用户已执行 `just gnome-wayland`。
- systemd 用户服务：`ccb-gateway.service`，`wantedBy = default.target`（用户 linger 已启用），当前 `active (running)`；新 release 已于 2026-12-22 03:40:05 重启生效，Discord Gateway 已就绪。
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

## 5. 下一步建议

1. 按需 push；push 前确认不包含本地配置/状态/真实 token。
2. 后续平台若需要非图片媒体（文件、语音、视频），先在 `ccb_proto::content` 扩展规范段类型与媒体契约，再让各适配器按语义映射；新段类型对旧适配器应继续以未知段占位降级。
3. 其他功能待办见 `docs/plan/todo-ledger.md`（T2/T4 hold，T8 余 `/get_avatar` pending）。