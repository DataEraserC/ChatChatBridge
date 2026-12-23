# 官方权限插件：`ccb-plugin-official-permission`

仓库内置的官方权限插件二进制为 `ccb-plugin-official-permission`，manifest `id = "official.permission"`，声明 `permission` 与 `command` 能力（实现 `/approve`、`/reject`）。它使用 `ccb-proto` 的 `RoomMember` 作为持久化权限主体，支持成员直授权限字符、角色授权与 system admin 救生通道。

## 1. 启动配置

`gateway.toml`：

```toml
[[plugins]]
plugin_id = "official.permission"
command = "/opt/ccb/ccb-plugin-official-permission"
args = ["--state", "/home/user/.local/state/ccb/permission-members.json"]
startup_timeout_secs = 5
request_timeout_secs = 5
# 可选：非 ccb:su 的 denied 请求固定交给这个 system admin 审批；
# 未配置时按 SenderRef 排序选择第一个 system admin。
# args = ["--state", "...", "--approver", "qq:group/123", "admin"]
```

`bootstrap.toml`：

```toml
[permission]
mode = "plugin"
authority = "official.permission"
fallback = "strict"
strict = { allowlist = ["s", "r"] }
```

`bootstrap.toml` 仍是唯一信任根：`mode`、`authority`、`fallback`、`strict.allowlist`、`admins` 只从这里读取。插件的 `--state` 文件是权限数据（`RoomMember` / 角色表），不能自报成为 authority。

## 2. 状态文件与权限模型

`--state <path>` 必填。文件为 JSON（版本 `1`），写入时原子替换并设为 `0600`；插件每次判定/审批/指令都重新读取，所以用同一二进制的管理子命令修改后立即生效，无需重启网关：

```json
{
  "version": 1,
  "members": [
    {
      "sender": {"room_id": "agent:doubao/prod-1", "sender_id": "doubao"},
      "roles": ["agent"],
      "scopes": {},
      "permission_chars": ["s", "r"],
      "is_system_admin": false
    }
  ],
  "role_grants": {
    "agent": ["s", "r"]
  }
}
```

判定规则（始终以 `request.effective_sender` 为主体）：

1. 找不到该 `SenderRef` 的 `RoomMember` → `deny`。
2. `member.is_system_admin == true` → `allow`（救生通道；AI 以自己的身份发起调用时仍是普通成员，不会因管理员在 `requester` 位置而获得豁免）。
3. 请求的 `permission_chars` 是「成员直授字符 ∪ 其所有 `roles` 对应 `role_grants`」的子集 → `allow`，否则 `deny`。
4. `scopes` 作为成员元数据持久化，当前 v1 判定不消费；需要资源级 scopes 时再扩展。

审批策略：

- `tool == "ccb:su"`：解析 `args.target` 为 `SenderRef`，目标是已登记成员时返回 `pending`，审批人就是该 target（本人同意后内层任务才按 target 的 `effective_sender` 重新判权）；目标未登记或参数非法则 `reject`。
- 其他被拒请求：使用 `--approver` 指定且为 system admin 的成员；未指定时选择按 `SenderRef` 排序的第一个 system admin；没有任何 system admin 则 `reject`。
- `validate_approver` 与 `/approve`、`/reject` 指令实时校验：批准人必须等于票据 `approver`；`ccb:su` 票据要求该 target 是已登记成员，其他票据要求其是 system admin。

## 3. 控制面 CLI

同一二进制支持离线/在线管理命令，只操作本地状态文件，不暴露成员隐私到聊天平台：

```bash
# 首次初始化系统管理员（权限字符按需给，- 表示空）
ccb-plugin-official-permission --state /path/permission-members.json \
  member set qq:group/123 admin s,r --admin

# 成员管理
ccb-plugin-official-permission --state /path/permission-members.json member list
ccb-plugin-official-permission --state /path/permission-members.json member get qq:group/123 admin
ccb-plugin-official-permission --state /path/permission-members.json \
  member set agent:doubao/prod-1 doubao s,r --roles agent
ccb-plugin-official-permission --state /path/permission-members.json member remove qq:group/123 someone

# 角色授权
ccb-plugin-official-permission --state /path/permission-members.json role set agent s,r
ccb-plugin-official-permission --state /path/permission-members.json role list
ccb-plugin-official-permission --state /path/permission-members.json role remove agent
```

`member set` 是整条替换：`<chars|->` 必填，`--admin` / `--no-admin` 默认非管理员，`--roles a,b` 与 `--scopes '{"k":true}'` 默认空。为避免锁死，若当前已有 system admin，任何会移除最后一个 system admin 的 CLI 操作都会失败。

## 4. 失败与安全语义

- 状态文件不存在视为空目录：所有判定 `deny`、不生成审批；初始化第一个管理员请用上面的 CLI。
- 状态文件损坏/不可读时，`evaluate_permission` 直接返回 `Deny`（不会返回错误触发宿主 strict fallback 放宽权限）；审批策略和批准人校验返回错误，`/approve`、`/reject` 返回显式错误。
- 插件进程崩溃/超时由宿主按原 fail-closed 逻辑处理（见 [capabilities.md](capabilities.md)）。
- 插件不再提供查看/修改成员的聊天指令，避免管理数据通过公开回复泄露；`/approve`、`/reject` 仅返回审批动作意图，票据状态机、TTL、快照与一次性消费仍由宿主校验。
