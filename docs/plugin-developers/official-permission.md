# 官方权限插件：`ccb-plugin-official-permission`

仓库内置的官方权限插件二进制为 `ccb-plugin-official-permission`，manifest `id = "official.permission"`，声明 `permission`、`command` 与 `tool` 能力（实现 `/approve`、`/reject`、管理指令，以及 `permission:manage` 工具）。v2 使用独立的 SQLite 数据库保存 RBAC 数据：成员按逻辑房间（mergedroom）划分，角色绑定到结构化 target。

## 1. 启动配置

`gateway.toml`：

```toml
[[plugins]]
plugin_id = "official.permission"
command = "/opt/ccb/ccb-plugin-official-permission"
args = ["--state", "/home/user/.local/state/ccb/permission.sqlite3"]
startup_timeout_secs = 5
request_timeout_secs = 5
# 可选：非 ccb:su 的 denied 请求固定交给这个 system_admin 审批；
# 未配置时按成员排序选择该逻辑房间内第一个 system_admin。
# args = ["--state", "...", "--approver", "qq:group/123", "admin"]
```

`--state` 与 `--db` 等价，指向 SQLite 文件。v1 的 JSON 状态文件不能直接作为 SQLite 打开，升级时需先用 CLI 导入并切换路径。

`bootstrap.toml` 仍是唯一信任根：`mode`、`authority`、`fallback`、`strict.allowlist`、`admins` 只从这里读取。`permission.admins` 由宿主计算成 `PermissionRequest.bootstrap_admin` 只读事实传给插件；**官方权限插件当前忽略该字段**，第三方权限插件可以选择用它兼容旧管理员名单或实现自己的策略。宿主 strict fallback 的救生管理员仍由核心使用。

## 2. 数据模型与 SQLite 表

成员唯一键为 `(merged_room_id, room_id, sender_id)`，同一个 `SenderRef` 在不同 mergedroom 中是不同成员。角色拥有 capability 集合，角色绑定为 `(member, role, target)`。

```sql
members(id, merged_room_id, room_id, sender_id, UNIQUE(merged_room_id, room_id, sender_id));
member_permissions(member_id, capability);
roles(id, name, builtin, delegable, target_kind);
role_permissions(role_id, capability);
member_roles(id, member_id, role_id, target_kind, target_id, granted_by, created_at);
```

内置角色 `system_admin` 的 `permissions = ["*"]`、`target_kind = "global"`、不可修改或删除；绑定到 `global/global` 后代表全局通配权限。它只解决权限判定，**不能绕过 `ccb:su` 的 target 强制同意**。

`PermissionRequest` 由宿主提供以下上下文：

- `actor_merged_room_id`：按 `effective_sender` 判定成员时所在的逻辑房间；缺失时拒绝；
- `targets`：本次动作实际影响的 `TargetRef { kind, id }`，初始支持 `global`、`merged_room`、`account`；为空时拒绝；
- `permission_chars`：工具要求的权限字符；
- `bootstrap_admin`：宿主事实，官方插件忽略。

判定规则：

1. 在 `actor_merged_room_id` 中按 `effective_sender` 查找成员，找不到 → `deny`。
2. 对 `targets` 中**每一个** target 分别计算能力：
   - 成员直授 `member_permissions`；
   - 该成员在 `target` 上的角色绑定（绑定 target 必须与请求 target 相同，或绑定为 `global/global` 时匹配任意 target）；
   - 合并角色权限后包含通配 `*`，或包含请求的全部 `permission_chars`，该 target 通过。
3. 所有 target 通过才 `allow`；任意一个不满足即 `deny`。

## 3. 审批策略

- `ccb:su`：解析 `args.target` 为 `SenderRef`，目标必须是与请求相同逻辑房间内的已登记成员，返回 `Pending { approver: target }`；否则 `Reject`。宿主在 `ccb:su` 外层判定通过后仍会强制创建这项 target 同意审批，异步等待，不阻塞无关调用。
- 其他被拒请求：使用 `--approver` 指定且为 system_admin 的成员；未指定时选择请求逻辑房间内按 `(room_id, sender_id)` 排序的第一个 system_admin；没有 system_admin 则 `Reject`。
- `validate_approver` 与 `/approve`、`/reject` 实时校验：批准人必须等于票据 `approver`；`ccb:su` 票据要求该 target 是登记成员，其他票据要求其是 system_admin。

## 4. 聊天内管理指令与 Agent 工具

除本地 CLI 外，权限管理也可通过聊天指令和 Agent 工具完成，二者复用同一套数据库操作与授权规则。

聊天指令（单条消息以 `/perm` 或 `/permission` 开头，支持人类或 Agent 通过 `ccb:send` 发出）。宿主会在 `CommandInvocation.source_merged_room_ids` 中传入来源房间所属的 merged room；`/perm help` 会显示当前房间、当前 merged room、权限字符含义以及每条指令的功能说明，校验失败也会附带帮助。下列指令中的 `merged_room_id` 可省略，省略时使用当前唯一的 merged room：

```text
/perm member list [merged_room_id]
/perm member get [merged_room_id] <room_id> <sender_id>
/perm member set [merged_room_id] <room_id> <sender_id> <chars|->
/perm member remove [merged_room_id] <room_id> <sender_id>
/perm role list [merged_room_id]
/perm role set [merged_room_id] <role> <chars|-> [--target-kind global|merged_room|account] [--delegable|--no-delegable]
/perm role remove [merged_room_id] <role>
/perm assign [merged_room_id] <room_id> <sender_id> <role> <target_kind> <target_id>
/perm revoke [merged_room_id] <room_id> <sender_id> <role> <target_kind> <target_id>
/perm bindings [merged_room_id] <room_id> <sender_id>
```

权限字符：`s`=发送消息/文件，`r`=查询历史，`d`=dispatch 调度，`a`=申请审批，`u`=`ccb:su` 代理执行，`m`=权限管理，`*`=通配。

官方权限插件默认把 `/perm help`、`member list`、`member get`、`role list`、`bindings` 以及 `/approve help`、`/reject help` 返回为通用 `card` 段（顶层带规范纯文本 fallback）；简单的 `member set`、`remove`、`role set` 等确认和错误返回人类可读文本。其他权限插件可以选择返回普通文本、使用同一 `card` 结构，或完全自行实现渲染。

Agent 工具：`permission:manage`（Curated 层、Class C、权限字符 `m`），参数 `{ "op": "...", "merged_room_id": "...", ... }`，`op` 取值与上面的子命令对应：`member_list`、`member_get`、`member_set`、`member_remove`、`role_list`、`role_set`、`role_remove`、`assign`、`revoke`、`bindings`。多字符权限用 `permission_chars` 数组传递。

授权规则：

- 调用者必须是目标 `merged_room_id` 的登记成员，并且在该逻辑房间拥有 `system_admin`（或通配 `*`）或权限字符 `m`；聊天指令由插件在命令处理时校验，工具调用先经过宿主 `PermissionRequest` 判定再由插件二次校验。
- `role set` / `role remove` 是全局角色定义管理，只允许 `system_admin`（或通配 `*`）。
- 普通 `m` 管理者只能在目标 mergedroom 内管理：不能修改或移除 `system_admin`；不能授予或改动调用者自己不具备的权限字符/角色权限；只能分配 `delegable = true`、`target_kind = merged_room` 且 target 等于当前 mergedroom 的角色，不能分配或撤销 `system_admin`；不能移除带有超出自身管理范围的角色绑定的成员。
- CLI 仍作为本地引导入口，不经过聊天指令/工具授权。

## 5. 控制面 CLI

CLI 只操作本地 SQLite，不暴露成员隐私到聊天平台：

```bash
DB=/home/user/.local/state/ccb/permission.sqlite3

# 成员；chars 为直授权限字符，- 表示空
ccb-plugin-official-permission --state "$DB" member set prod-verify agent:doubao/prod-1 doubao s,r
ccb-plugin-official-permission --state "$DB" member list [--merged-room prod-verify]
ccb-plugin-official-permission --state "$DB" member get prod-verify agent:doubao/prod-1 doubao
ccb-plugin-official-permission --state "$DB" member remove prod-verify agent:doubao/prod-1 doubao

# 角色；默认 target_kind=merged_room
ccb-plugin-official-permission --state "$DB" role set room_manager s,r --target-kind merged_room --delegable
ccb-plugin-official-permission --state "$DB" role list
ccb-plugin-official-permission --state "$DB" role remove room_manager

# 把角色绑定到某个 target
ccb-plugin-official-permission --state "$DB" assign prod-verify agent:doubao/prod-1 doubao room_manager merged_room prod-verify
ccb-plugin-official-permission --state "$DB" revoke prod-verify agent:doubao/prod-1 doubao room_manager merged_room prod-verify
ccb-plugin-official-permission --state "$DB" bindings prod-verify agent:doubao/prod-1 doubao

# 初始化/授予 system_admin（需要 global/global）
ccb-plugin-official-permission --state "$DB" assign prod-verify qq:group/123 admin system_admin global global
```

`member set` 整条替换成员直授字符；角色通过 `assign`/`revoke` 单独管理。角色绑定的 target kind 必须与角色的 `target_kind` 一致；`system_admin` 只能绑定 `global/global`。为避免锁死，任何会移除最后一个 system_admin 的 CLI 操作都会失败。

## 6. 失败与安全语义

- SQLite 文件不存在时会初始化空库和内置 `system_admin` 角色：所有成员判定 `deny`；需用 CLI 初始化成员。
- 数据库损坏/不可读时，`evaluate_permission` 直接返回 `Deny`（不会返回错误触发宿主 strict fallback 放宽权限）；审批策略和批准人校验返回错误，`/approve`、`/reject` 返回显式错误。
- 文件权限固定为 `0600`；写入使用 SQLite 事务，并开启 `foreign_keys` 与 5 秒 busy timeout。
- 插件进程崩溃/超时由宿主按原 fail-closed 逻辑处理（见 [capabilities.md](capabilities.md)）。
- 插件提供查看/修改成员与角色的聊天指令和工具，同时保留本地 CLI；`/approve`、`/reject` 仅返回审批动作意图，票据状态机、TTL、快照与一次性消费仍由宿主校验。
- `/perm help` 与 `/approve`/`/reject` 空参数或 `help` 返回人类可读的 `card` 信息；其他权限插件不强制使用该实现方式。
