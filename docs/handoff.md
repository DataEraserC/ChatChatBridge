# CCB 交接文档

更新：2026-12-20

## 1. 仓库与当前状态

- 主工作仓库：`/home/nixos/Documents/code/ChatChatBridge`，分支 `main`。
- 当前已提交到本地的最新提交：`30deb86 refactor(send): ccb:send 按源房间正常广播并移除公开目标参数`（其上为 `b160f5d feat(query): 新增 ccb:query_messages 只读消息查询工具`、`9941f6d feat(delivery): 新增 skipped 状态与 OneBot 目标房间投递策略`）。
- 尚未推送到任何远端；未经用户明确要求不要 push。
- 旧 ACB checkout `/home/nixos/Documents/code/AgentChatBridge` 在 `no-agents` 分支，仅删除了 `AGENTS.md`，不要改动它；所有工作都在 `ChatChatBridge` 仓库内进行。
- 当前验证命令：`cargo test --offline --workspace`。本仓库不存在 `deploy/gate/verify.sh` 或 VitePress 文档构建流程，不要引用它们。
- 文档入口：
  - `docs/running.md`：部署、配置、MCP 查询语法、适配器/插件协议与真实链路启动方式。
  - `docs/plan/todo-ledger.md`：完整待办台账、完成项与最近真实验证记录。
  - 本文件：交接总览与下一步建议。

## 2. 产品目标与边界

- CCB（ChatChatBridge）采用增量开发，底层优先建立规范模型、持久化、权限与可验证的真实链路。
- 分发边界：核心 `ccb` 与适配器、插件分别分发。新增人类社交平台适配器、Agent 适配器或插件，不需要修改或重新编译 `ccb-gateway`。
- Agent 适配器优先实现通用 ACP 适配器，但不排斥非 ACP Agent；当前已有基于 ACP 的 `ccb-adapter-agent-acp`。
- 数据库物理分离：
  - CCB core 状态：`database_path` 指向的 SQLite（房间、消息、投影、投递、审批/审计）。
  - ACP 适配器自有：`session_db_path`（虚拟房间到 ACP `sessionId` 映射与会话选项）。
  - OneBot 适配器自有：`--state-db`（目标房间投递策略）。
- 适配器负责平台呈现与投递策略；core 保留所有规范消息、投影与投递记录，适配器向 core 回报 `sent` / `failed` / `unknown` / `skipped`。
- 不要求 core 自动向房间发送错误通知；通知策略尚未实现，用户已明确暂缓，不要自行扩展。

## 3. 代码结构

| Crate | 职责 |
| --- | --- |
| `ccb-proto` | 规范消息、投影、投递、房间/MergedRoom、Action/Tool、权限、适配器/插件 wire 协议 |
| `ccb-core` | `Bridge` 入站/投影/广播/投递、仓库接口、查询 AST 与过滤/分页语义 |
| `ccb-store` | SQLite/Memory 仓储实现，包含消息查询 SQL 编译与持久化 |
| `ccb-extension` | 内置工具（`ccb:send`、`ccb:query_messages`、`ccb:dispatch`、`ccb:retry_delivery`、审批等）、权限服务、审计 journal、bootstrap 配置 |
| `ccb-gateway` | 网关主进程：适配器/插件子进程监督、MCP 回连入口、入站事件转 Action/投递、outbox flush |
| `ccb-adapter-onebot` | OneBot 11 平台适配器进程，负责 SnowLuma 收发、来源渲染、投递策略 |
| `ccb-adapter-agent-acp` | ACP Agent 适配器进程，维护虚拟房间会话映射、会话配置、MCP 注入、`session/load` 续接与 broken 显式报错 |
| `ccb-adapter-fixture` / `ccb-plugin-fixture` | 测试用适配器与插件 |

## 4. 核心行为速查

### 消息与广播

- `Message` 是平台无关的规范消息（`id`、`origin_room_id`、`speaker`、`content`、`reply_to`、`origin_bridge_id`、`native_message_id`）。
- `MessageProjection` 把消息投影进一个或多个 MergedRoom 历史，`seq` 在 MergedRoom 内单调递增。
- `Delivery` 按 `(message_id, target_room_id)` 去重，状态为 `Pending` / `Sent` / `Failed` / `Unknown` / `Skipped`。

### `ccb:send`

- 工具只接受 `content`；旧的 `target_kind` / `target_id` 参数会被显式拒绝。
- 网关以调用者绑定的 `room_id` 作为源房间，core `send_from_room`：
  - 投影到所有包含源房间的 MergedRoom；
  - 投递给这些集合成员的并集减去源房间自身；
  - 源房间不属于任何 MergedRoom 时只保存 canonical 消息，不投影、不投递。
- 平台呈现由目标适配器决定，core 不写平台格式。
- `ccb:dispatch` 仍是独立的底层按房间定向投递路径（`send_to_room`），不带历史投影语义；是否需要统一或重新设计仍需后续评估。

### `ccb:query_messages`

- 内置只读工具，Neutral 层、Class A、权限字符 `r`；strict 模式需把 `"r"` 加入 `strict.allowlist` 或管理员放行，所有调用写审计日志。
- 只返回调用者 `room_id` 所属 MergedRoom 的投影历史；非成员返回 `room_not_in_merged_room`。
- 支持递归 `and` / `or` / `not`，比较 `eq`/`ne`/`gt`/`gte`/`lt`/`lte`，集合 `in`，子串 `contains`；字段见 `docs/running.md`。
- 支持 `order`、`limit`（1–100）、`before_seq`/`after_seq` 游标、`include_deliveries`（含 `skipped` 及 `skip_reason`）。
- 限制：过滤深度 ≤ 8、节点 ≤ 64、`in` ≤ 32、`contains` 字符串 ≤ 256；SQLite 使用固定字段参数化编译，不接收原始 SQL。
- 被记为 `Skipped` 的消息仍保留在历史投影中，可正常查询。

### 权限、审批与审计

- `bootstrap.toml` 的 `permission.mode` 支持 `wide` / `strict` / `plugin`。
- strict 判定：请求权限字符是 `strict.allowlist` 子集则放行；否则管理员可 rescue；仍不满足则拒绝。每次判定写入持久化审计 journal。
- 审批票据与审计记录跨重启恢复，pending 按原签发时间计算 TTL；已决定票据保持终态；`req-N` / `audit-N` 编号接续。
- 插件可声明 `command`、`tool`、`permission` 能力；`/approve`、`/reject` 已由插件声明，不再硬编码在网关。

### ACP 会话与适配器

- ACP 虚拟房间 `room_id` 由适配器持久的 SQLite 映射到 ACP `sessionId`；重启优先 `session/load` 续接同一会话。
- `session/load` 不可恢复或明确失败时标记 `broken` 并显式报错，保留原 `session_id`、不静默新建；需手动删除映射后重新投递才会 `session/new`。
- 支持虚拟房间级 `session_mode` / `config_options` 在线控制（`control_socket` / `--control`），偏离期望配置时自动重设；重设失败断开连接并在后续投递显式报错。
- 外部适配器与插件进程均有退出检测、500ms 起翻倍至 10s 的退避重启；适配器重启后校验注册房间与 MCP sender 绑定一致。
- 投递写入后适配器退出/断开/超时记为 `Unknown`，默认不自动重试；迟到确认可纠正，`ccb:retry_delivery` 只允许把 `Unknown` 重新入队为 `Pending`。

## 5. 最近已完成的真实链路验证

完整清单见 `docs/plan/todo-ledger.md` 的「最近已验证」。关键结论：

- 真实链路 测试账号 OneBot 入站 → `ccb-gateway` → 真实 ACP Agent → MCP `ccb:send` → 桥接账号 OneBot 出站已通过。
- ACP 会话重启 `session/load` 续接、会话配置在线管理、`session/load` 失败 broken 显式报错与手动恢复均已通过真实链路。
- 插件声明 `/approve`、`/reject`、Agent 知票号并回传、插件权限判定与动作执行已通过真实链路。
- `Skipped` 投递状态与 OneBot `mention_all_only` 策略已通过单元、适配器进程与完整网关链路。
- `ccb:send` 收敛为源房间广播已通过单元、网关 MCP 描述符、假 ACP Agent 与 OneBot 端到端测试。
- 2026-12-21 真实链路跨房间展示资料已验证（标准测试 mergedroom，见 §6）：两个私聊、两个群聊与 `agent:doubao/room-1` 同属一个 mergedroom。
  - 测试账号向桥接账号发私聊消息：入站广播到其余两个群和另一个私聊，来源前缀形如 `[qq:private/<id>/<昵称>(<id>)]`；Agent 调用 `ccb:send` 回复后广播到全部四个 QQ 房间，前缀 `[豆包房间(agent:doubao/room-1)/豆包(doubao)]` 且正文保留入站来源前缀；来源房不回投。房间名缺失时该侧显示为 `(id)`。
  - 数据库核对：五个房间及其快照（群有名称与头像、私聊无名有头像、Agent 房间有配置名称）、发送者快照、3 条按 SHA-256 去重的头像 blob（两群共用默认群头像）、投影 `seq=1/2`、8 条投递全部 `sent`。
- 2026-12-20 真实链路 `ccb:query_messages` 已通过：
  1. 测试账号 OneBot 在共同群发含唯一标记的消息；
  2. 网关投影到 MergedRoom 并投递给真实 ACP Agent；
  3. Agent 经 MCP 调用 `ccb:query_messages`（`content.text contains` 过滤、`include_deliveries=true`），拿到带正确 `seq`、`speaker`、`origin_room_id`、`sent` 投递详情的查询结果；
  4. Agent 调用 `ccb:send` 回复，桥接账号在真实群内发出包含 `QUERY-RESULT` 的结果消息；
  5. `strict.allowlist = ["s", "r"]` 下两条审计记录均为 `allow`（`strict allowlist`），核心 DB 投影 `seq=1/2`、两条投递均 `sent`。

## 6. 本地环境与真实测试方法

### SnowLuma / OneBot

- 沙箱内本地 rootless podman 不可用（`newuidmap` 权限问题），必须使用宿主远程 socket：
  ```bash
  podman --remote --url unix:///run/user/1000/podman/podman.sock start snowluma
  podman --remote --url unix:///run/user/1000/podman/podman.sock exec snowluma supervisorctl status
  ```
- 容器内有 `qq`、`qq-extra-1`、`snowluma` 服务；两个账号配置位于容器内 `/app/data/config/onebot_<QQ>.json`：
  - 桥接账号：宿主 HTTP/WS 端口 `53000`/`53001`。
  - 测试发送账号：宿主 HTTP/WS 端口 `53020`/`53021`。
- 具体测试群/私聊房间 ID 与账号 QQ 号只记在本地临时配置，不写入仓库。
- 真实 ACP Agent 启动命令：`multi-instance doubao-cli 1 doubao acp serve`。
- **标准真实链路测试 mergedroom**，以后真实链路测试默认用它：
  - 成员：两个私聊房间、两个群聊房间（以上 QQ 房间由本地临时配置指定）与 `agent:doubao/room-1`。
  - OneBot 适配器 `--rooms` 四个 QQ 房间；ACP 适配器配置 `room_name = "豆包房间"`、`sender_name = "豆包"`、`sender_id = "doubao"`。
  - 从测试账号向桥接账号发私聊（或群内）触发，消息应广播到其余房间，`ccb:send` 回复广播到四个 QQ 房间；来源房不回投。
  - 豆包的 `ccb:send` 是延迟工具，测试提示词需允许/指导先用 `tool_search` 搜索再用 `execute_defer_tool` 调用，否则 Agent 会声称没有该工具。
- 真实测试临时配置放在 `/tmp/ccb-...`（目录 `700`、配置文件 `600`），运行后立即删除。**不要把 token 写入仓库、文档、日志或提交。**

### 真实链路测试要点

- 参考 `docs/running.md` 的配置模板：网关配置、`agent-acp.toml`、`bootstrap.toml`。
- token 只在 shell 变量中从容器配置提取并通过环境或临时 600 文件使用；临时 `gateway.toml` 含桥接 token，测试后必须删除。
- OneBot HTTP 调用使用测试账号 token：`Authorization: Bearer <token>`，通过 `send_group_msg` 发消息，通过 `get_group_msg_history` 验证桥接账号实际出站。
- 验证时同时检查：网关日志的 `inbound` / `mcp call ... ok=true`、核心 SQLite 的 `messages` / `message_projections` / `deliveries` / `journal_records`、真实群历史。
- 真实测试时建议用 `strict` + 所需最小权限字符（如 `["s", "r"]`）顺带验证权限判定与审计。

## 7. 开发与提交约定

- 不要提交：真实 `gateway.toml`、`bootstrap.toml`、`agent-acp.toml`、`config.toml`、`deploy/acb.env`、`state/`、`*.bak`、任何 token/密钥或含密钥的临时文件。
- 不要使用 `--no-verify`，不要绕过 GPG 签名；不要 force-push；未经明确要求不要 push。
- 不要运行 `cargo fmt --all`；只对改动的 Rust 文件运行 `rustfmt --edition 2024 <file>`。
- 提交信息风格参考 `git log`；提交 footer 使用：
  `Assisted-by: QoderCN (deepseek-flash)`
- 用户此前允许在完成且验证过的切片上主动提交，但仍不要 push；提交前用 `git status` 核对文件，避免误带临时配置或密钥。
- 修改前确认在 `ChatChatBridge` 目录，Bash shell 默认 cwd 可能回到旧 `AgentChatBridge`。

## 8. 待办与下一步

状态以 `docs/plan/todo-ledger.md` 为准：

- 已完成且关闭：T1 `/approve` 插件化、T3 进程监督、T5 审批审计持久化、T6 ACP 会话配置在线管理、T7 投递可靠性、T10 真实链路补充测试、T11 `Skipped` 与 OneBot 投递策略、T12 `ccb:query_messages`、T13 `ccb:send` 源房间广播。
- Hold（需求/设计未明确，暂不实现）：
  - **T2** 插件 `Alert` / `ConfigPage` 能力（仅留枚举，无协议/需求）。
  - **T4** 官方权限插件与 P5（当前无官方权限插件；`plugin` 模式 fail-closed；后续 RoomMember、控制面、strict allowlist 初始化等）。
  - **T8** 发送者资料快照、头像去重与 `/get_avatar`（方案为入站消息携带可选资料并随 Message 持久化、按内容去重头像，不采用 hook 插件）。
  - **T9** Discord 适配器呈现示例（验证每条消息独立昵称/头像能力，core 不做平台分支）。
- 尚未落表或需继续评估的需求：
  - **配置入库**：用户希望尽量把可动态配置、用户经常调整的内容从配置文件迁到数据库（尤其房间/ MergedRoom 动态配置）；需要设计数据库优先的加载/热更新与启动初始化策略。
  - **`ccb:dispatch` 语义**：目前仍是按目标房间定向投递且不进入历史投影的底层路径；需要评估是否保留为底层原语、限制暴露范围，或改为与 `ccb:send` 统一的历史/广播语义。
  - **查询能力扩展**：当前无消息时间戳，暂不支持按时间过滤与中文全文检索；后续可补投递状态过滤、时间戳、全文检索，以及将 OData/RSQL 前端与现有安全 AST 分离（禁止原始 SQL）。
  - **可选真实链路补测**：T6 的 session/config 漂移自动重设真实链路、查询权限拒绝/分页真实链路等；核心逻辑已由单元/集成测试覆盖，可视额度排期补测。

建议接手顺序：先与用户确认“配置入库 + `ccb:dispatch` 语义”两项设计决策，再决定是否优先做 T8 资料快照/头像或查扩展；任何改动均按增量完成、补测试、必要时走真实 SnowLuma + ACP 链路验证后再提交。
