//! CCB 官方权限插件：SQLite 中按逻辑房间成员 + 角色 + 目标绑定做 RBAC 判定，
//! 并为 `ccb:su` 等动作提供审批策略及 `/approve`、`/reject` 指令。

use ccb_proto::card::{Card, CardField, CardItem};
use ccb_proto::error::ErrorCode;
use ccb_proto::ids::{MergedRoomId, PluginId, RoomId, SenderId};
use ccb_proto::permission::{
    Approval, PermissionChars, PermissionRequest, TargetRef, TargetRefKind, ToolClass, Verdict,
};
use ccb_proto::plugin::{
    ApprovalPolicy, CommandDescriptor, PluginCapability, PluginManifest, PluginTransport,
};
use ccb_proto::plugin_wire::{
    CommandAction, CommandInvocation, HostToPlugin, PLUGIN_WIRE_VERSION, PluginCommandResult,
    PluginResult, PluginToHost,
};
use ccb_proto::room::SenderRef;
use ccb_proto::tool::{ToolDescriptor, ToolLayer};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::fs;
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const SYSTEM_ADMIN_ROLE: &str = "system_admin";
const WILDCARD: &str = "*";
const MANAGE_TOOL: &str = "permission:manage";
fn default_role_target_kind() -> TargetRefKind {
    TargetRefKind::MergedRoom
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum ManageOp {
    MemberList {
        merged_room_id: String,
    },
    MemberGet {
        merged_room_id: String,
        room_id: String,
        sender_id: String,
    },
    MemberSet {
        merged_room_id: String,
        room_id: String,
        sender_id: String,
        permission_chars: Vec<String>,
    },
    MemberRemove {
        merged_room_id: String,
        room_id: String,
        sender_id: String,
    },
    RoleList {
        merged_room_id: String,
    },
    RoleSet {
        merged_room_id: String,
        role: String,
        permission_chars: Vec<String>,
        #[serde(default = "default_role_target_kind")]
        target_kind: TargetRefKind,
        #[serde(default)]
        delegable: bool,
    },
    RoleRemove {
        merged_room_id: String,
        role: String,
    },
    Assign {
        merged_room_id: String,
        room_id: String,
        sender_id: String,
        role: String,
        target_kind: TargetRefKind,
        target_id: String,
    },
    Revoke {
        merged_room_id: String,
        room_id: String,
        sender_id: String,
        role: String,
        target_kind: TargetRefKind,
        target_id: String,
    },
    Bindings {
        merged_room_id: String,
        room_id: String,
        sender_id: String,
    },
}

impl ManageOp {
    fn merged_room_id(&self) -> &str {
        match self {
            Self::MemberList { merged_room_id }
            | Self::MemberGet { merged_room_id, .. }
            | Self::MemberSet { merged_room_id, .. }
            | Self::MemberRemove { merged_room_id, .. }
            | Self::RoleList { merged_room_id }
            | Self::RoleSet { merged_room_id, .. }
            | Self::RoleRemove { merged_room_id, .. }
            | Self::Assign { merged_room_id, .. }
            | Self::Revoke { merged_room_id, .. }
            | Self::Bindings { merged_room_id, .. } => merged_room_id,
        }
    }
}

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS members (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    merged_room_id TEXT NOT NULL,
    room_id TEXT NOT NULL,
    sender_id TEXT NOT NULL,
    UNIQUE (merged_room_id, room_id, sender_id)
);
CREATE TABLE IF NOT EXISTS member_permissions (
    member_id INTEGER NOT NULL REFERENCES members(id) ON DELETE CASCADE,
    capability TEXT NOT NULL,
    PRIMARY KEY (member_id, capability)
);
CREATE TABLE IF NOT EXISTS roles (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    name TEXT NOT NULL UNIQUE,
    builtin INTEGER NOT NULL DEFAULT 0,
    delegable INTEGER NOT NULL DEFAULT 0,
    target_kind TEXT NOT NULL CHECK (target_kind IN ('global', 'merged_room', 'account'))
);
CREATE TABLE IF NOT EXISTS role_permissions (
    role_id INTEGER NOT NULL REFERENCES roles(id) ON DELETE CASCADE,
    capability TEXT NOT NULL,
    PRIMARY KEY (role_id, capability)
);
CREATE TABLE IF NOT EXISTS member_roles (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    member_id INTEGER NOT NULL REFERENCES members(id) ON DELETE CASCADE,
    role_id INTEGER NOT NULL REFERENCES roles(id) ON DELETE CASCADE,
    target_kind TEXT NOT NULL CHECK (target_kind IN ('global', 'merged_room', 'account')),
    target_id TEXT NOT NULL,
    granted_by TEXT,
    created_at INTEGER NOT NULL,
    UNIQUE (member_id, role_id, target_kind, target_id)
);
INSERT OR IGNORE INTO roles(name, builtin, delegable, target_kind)
VALUES ('system_admin', 1, 0, 'global');
INSERT OR IGNORE INTO role_permissions(role_id, capability)
SELECT id, '*' FROM roles WHERE name = 'system_admin';
PRAGMA user_version = 2;
"#;

fn parse_sender(room_id: &str, sender_id: &str) -> Result<SenderRef, String> {
    if room_id.trim().is_empty() || sender_id.trim().is_empty() {
        return Err("room_id and sender_id must not be empty".into());
    }
    Ok(SenderRef::new(
        RoomId::new(room_id),
        SenderId::new(sender_id),
    ))
}

fn parse_chars(text: &str) -> Result<PermissionChars, String> {
    if text == "-" {
        return Ok(PermissionChars::default());
    }
    let mut chars = BTreeSet::new();
    for part in text.split(',') {
        let part = part.trim();
        if part.is_empty() {
            return Err(format!("invalid permission chars {text:?}: empty item"));
        }
        chars.insert(part.to_string());
    }
    Ok(PermissionChars(chars))
}

fn parse_target_kind(text: &str) -> Result<TargetRefKind, String> {
    match text {
        "global" => Ok(TargetRefKind::Global),
        "merged_room" => Ok(TargetRefKind::MergedRoom),
        "account" => Ok(TargetRefKind::Account),
        other => Err(format!(
            "invalid target kind {other:?} (expected global|merged_room|account)"
        )),
    }
}

fn target_kind_str(kind: TargetRefKind) -> &'static str {
    match kind {
        TargetRefKind::Global => "global",
        TargetRefKind::MergedRoom => "merged_room",
        TargetRefKind::Account => "account",
    }
}

fn is_valid_target_id(kind: TargetRefKind, id: &str) -> bool {
    match kind {
        TargetRefKind::Global => id == "global",
        TargetRefKind::MergedRoom | TargetRefKind::Account => !id.trim().is_empty(),
    }
}

fn open_db(path: &Path) -> Result<Connection, String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
        && let Err(error) = fs::create_dir_all(parent)
    {
        return Err(format!(
            "create state directory {}: {error}",
            parent.display()
        ));
    }
    let connection = Connection::open(path)
        .map_err(|error| format!("open permission database {}: {error}", path.display()))?;
    connection
        .busy_timeout(Duration::from_secs(5))
        .map_err(|error| format!("configure permission database: {error}"))?;
    connection
        .execute_batch("PRAGMA foreign_keys = ON;")
        .map_err(|error| format!("configure permission database: {error}"))?;
    initialize_schema(&connection)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))
            .map_err(|error| format!("chmod permission database {}: {error}", path.display()))?;
    }
    Ok(connection)
}

fn initialize_schema(connection: &Connection) -> Result<(), String> {
    connection
        .execute_batch(SCHEMA)
        .map_err(|error| format!("initialize permission database: {error}"))
}

fn member_id(
    connection: &Connection,
    merged_room_id: &str,
    room_id: &str,
    sender_id: &str,
) -> Result<Option<i64>, String> {
    connection
        .query_row(
            "SELECT id FROM members WHERE merged_room_id = ?1 AND room_id = ?2 AND sender_id = ?3",
            params![merged_room_id, room_id, sender_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| format!("query member: {error}"))
}

fn member_permissions(connection: &Connection, member_id: i64) -> Result<PermissionChars, String> {
    let mut statement = connection
        .prepare("SELECT capability FROM member_permissions WHERE member_id = ?1")
        .map_err(|error| format!("prepare member permissions: {error}"))?;
    let rows = statement
        .query_map(params![member_id], |row| row.get::<_, String>(0))
        .map_err(|error| format!("query member permissions: {error}"))?;
    let mut chars = PermissionChars::default();
    for row in rows {
        chars.insert(row.map_err(|error| format!("read member permission: {error}"))?);
    }
    Ok(chars)
}

#[derive(Debug, Serialize, Deserialize)]
struct BindingView {
    role: String,
    target_kind: String,
    target_id: String,
    granted_by: Option<String>,
    created_at: i64,
}

fn member_bindings(connection: &Connection, member_id: i64) -> Result<Vec<BindingView>, String> {
    let mut statement = connection
        .prepare(
            "SELECT r.name, mr.target_kind, mr.target_id, mr.granted_by, mr.created_at \
             FROM member_roles mr JOIN roles r ON r.id = mr.role_id \
             WHERE mr.member_id = ?1 ORDER BY r.name, mr.target_kind, mr.target_id",
        )
        .map_err(|error| format!("prepare member bindings: {error}"))?;
    let rows = statement
        .query_map(params![member_id], |row| {
            Ok(BindingView {
                role: row.get(0)?,
                target_kind: row.get(1)?,
                target_id: row.get(2)?,
                granted_by: row.get(3)?,
                created_at: row.get(4)?,
            })
        })
        .map_err(|error| format!("query member bindings: {error}"))?;
    let mut bindings = Vec::new();
    for row in rows {
        bindings.push(row.map_err(|error| format!("read member binding: {error}"))?);
    }
    Ok(bindings)
}

#[derive(Debug, Serialize, Deserialize)]
struct MemberView {
    merged_room_id: String,
    room_id: String,
    sender_id: String,
    permission_chars: Vec<String>,
    bindings: Vec<BindingView>,
}

fn member_view(
    connection: &Connection,
    merged_room_id: &str,
    room_id: &str,
    sender_id: &str,
) -> Result<Option<MemberView>, String> {
    let Some(id) = member_id(connection, merged_room_id, room_id, sender_id)? else {
        return Ok(None);
    };
    let permission_chars = member_permissions(connection, id)?.0.into_iter().collect();
    Ok(Some(MemberView {
        merged_room_id: merged_room_id.to_string(),
        room_id: room_id.to_string(),
        sender_id: sender_id.to_string(),
        permission_chars,
        bindings: member_bindings(connection, id)?,
    }))
}

fn admin_count(connection: &Connection) -> Result<i64, String> {
    connection
        .query_row(
            "SELECT COUNT(DISTINCT mr.member_id) FROM member_roles mr \
             JOIN roles r ON r.id = mr.role_id \
             WHERE r.name = ?1 AND mr.target_kind = 'global' AND mr.target_id = 'global'",
            params![SYSTEM_ADMIN_ROLE],
            |row| row.get(0),
        )
        .map_err(|error| format!("count system admins: {error}"))
}

fn is_system_admin(
    connection: &Connection,
    merged_room_id: Option<&str>,
    sender: &SenderRef,
) -> Result<bool, String> {
    let count: i64 = if let Some(merged) = merged_room_id {
        connection
            .query_row(
                "SELECT COUNT(*) FROM members m \
                 JOIN member_roles mr ON mr.member_id = m.id \
                 JOIN roles r ON r.id = mr.role_id \
                 WHERE m.merged_room_id = ?1 AND m.room_id = ?2 AND m.sender_id = ?3 \
                   AND r.name = ?4 AND mr.target_kind = 'global' AND mr.target_id = 'global'",
                params![
                    merged,
                    sender.room_id.as_str(),
                    sender.sender_id.as_str(),
                    SYSTEM_ADMIN_ROLE
                ],
                |row| row.get(0),
            )
            .map_err(|error| format!("check system admin: {error}"))?
    } else {
        connection
            .query_row(
                "SELECT COUNT(*) FROM members m \
                 JOIN member_roles mr ON mr.member_id = m.id \
                 JOIN roles r ON r.id = mr.role_id \
                 WHERE m.room_id = ?1 AND m.sender_id = ?2 \
                   AND r.name = ?3 AND mr.target_kind = 'global' AND mr.target_id = 'global'",
                params![
                    sender.room_id.as_str(),
                    sender.sender_id.as_str(),
                    SYSTEM_ADMIN_ROLE
                ],
                |row| row.get(0),
            )
            .map_err(|error| format!("check system admin: {error}"))?
    };
    Ok(count > 0)
}

fn first_admin(connection: &Connection, merged_room_id: &str) -> Result<Option<SenderRef>, String> {
    connection
        .query_row(
            "SELECT DISTINCT m.room_id, m.sender_id FROM members m \
             JOIN member_roles mr ON mr.member_id = m.id \
             JOIN roles r ON r.id = mr.role_id \
             WHERE m.merged_room_id = ?1 AND r.name = ?2 \
               AND mr.target_kind = 'global' AND mr.target_id = 'global' \
             ORDER BY m.room_id, m.sender_id LIMIT 1",
            params![merged_room_id, SYSTEM_ADMIN_ROLE],
            |row| {
                Ok(SenderRef::new(
                    RoomId::new(row.get::<_, String>(0)?),
                    SenderId::new(row.get::<_, String>(1)?),
                ))
            },
        )
        .optional()
        .map_err(|error| format!("query first system admin: {error}"))
}

fn evaluate(connection: &Connection, request: &PermissionRequest) -> Result<Verdict, String> {
    let Some(actor_merged_room_id) = request.actor_merged_room_id.as_ref() else {
        return Ok(Verdict::Deny);
    };
    let Some(member_id) = member_id(
        connection,
        actor_merged_room_id.as_str(),
        request.effective_sender.room_id.as_str(),
        request.effective_sender.sender_id.as_str(),
    )?
    else {
        return Ok(Verdict::Deny);
    };
    if request.targets.is_empty() {
        return Ok(Verdict::Deny);
    }

    let direct = member_permissions(connection, member_id)?;
    for target in &request.targets {
        let mut capabilities = direct.0.clone();
        let mut statement = connection
            .prepare(
                "SELECT rp.capability FROM member_roles mr \
                 JOIN role_permissions rp ON rp.role_id = mr.role_id \
                 WHERE mr.member_id = ?1 \
                   AND ((mr.target_kind = ?2 AND mr.target_id = ?3) \
                        OR (mr.target_kind = 'global' AND mr.target_id = 'global'))",
            )
            .map_err(|error| format!("prepare role permissions: {error}"))?;
        let rows = statement
            .query_map(
                params![member_id, target_kind_str(target.kind), target.id],
                |row| row.get::<_, String>(0),
            )
            .map_err(|error| format!("query role permissions: {error}"))?;
        for row in rows {
            capabilities.insert(row.map_err(|error| format!("read role permission: {error}"))?);
        }
        if capabilities.contains(WILDCARD) {
            continue;
        }
        if !request.permission_chars.0.is_subset(&capabilities) {
            return Ok(Verdict::Deny);
        }
    }
    Ok(Verdict::Allow)
}

fn su_target(request: &PermissionRequest) -> Option<SenderRef> {
    request
        .args
        .get("target")
        .cloned()
        .and_then(|value| serde_json::from_value::<SenderRef>(value).ok())
}

fn target_is_member(
    connection: &Connection,
    request: &PermissionRequest,
    target: &SenderRef,
) -> Result<bool, String> {
    let merged = request.actor_merged_room_id.as_ref().map(|id| id.as_str());
    if let Some(merged) = merged {
        return Ok(member_id(
            connection,
            merged,
            target.room_id.as_str(),
            target.sender_id.as_str(),
        )?
        .is_some());
    }
    let count: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM members WHERE room_id = ?1 AND sender_id = ?2",
            params![target.room_id.as_str(), target.sender_id.as_str()],
            |row| row.get(0),
        )
        .map_err(|error| format!("query target member: {error}"))?;
    Ok(count > 0)
}

fn approval_policy(
    connection: &Connection,
    request: &PermissionRequest,
    configured_approver: Option<&SenderRef>,
) -> Result<ApprovalPolicy, String> {
    if request.tool == "ccb:su" {
        let Some(target) = su_target(request) else {
            return Ok(ApprovalPolicy::Reject);
        };
        return if target_is_member(connection, request, &target)? {
            Ok(ApprovalPolicy::Pending { approver: target })
        } else {
            Ok(ApprovalPolicy::Reject)
        };
    }
    let merged = request.actor_merged_room_id.as_ref().map(|id| id.as_str());
    if let Some(configured) = configured_approver {
        return if is_system_admin(connection, merged, configured)? {
            Ok(ApprovalPolicy::Pending {
                approver: configured.clone(),
            })
        } else {
            Ok(ApprovalPolicy::Reject)
        };
    }
    let Some(merged) = merged else {
        return Ok(ApprovalPolicy::Reject);
    };
    match first_admin(connection, merged)? {
        Some(approver) => Ok(ApprovalPolicy::Pending { approver }),
        None => Ok(ApprovalPolicy::Reject),
    }
}

fn validate_approver(
    connection: &Connection,
    approval: &Approval,
    approver: &SenderRef,
) -> Result<bool, String> {
    if approver != &approval.approver {
        return Ok(false);
    }
    if approval.snapshot.tool == "ccb:su" {
        return Ok(member_id(
            connection,
            approval
                .snapshot
                .actor_merged_room_id
                .as_ref()
                .map(MergedRoomId::as_str)
                .unwrap_or(""),
            approver.room_id.as_str(),
            approver.sender_id.as_str(),
        )?
        .is_some());
    }
    is_system_admin(
        connection,
        approval
            .snapshot
            .actor_merged_room_id
            .as_ref()
            .map(MergedRoomId::as_str),
        approver,
    )
}

fn parse_chars_vec(values: &[String]) -> Result<PermissionChars, String> {
    let mut chars = PermissionChars::default();
    if values.is_empty() {
        return Ok(chars);
    }
    if values.len() == 1 && values[0].trim() == "-" {
        return Ok(chars);
    }
    for value in values {
        for part in value.split(',') {
            let part = part.trim();
            if part.is_empty() || part == "-" {
                return Err(format!("invalid permission_chars {values:?}"));
            }
            chars.insert(part.to_string());
        }
    }
    Ok(chars)
}

fn effective_capabilities(
    connection: &Connection,
    member: i64,
    target: &TargetRef,
) -> Result<BTreeSet<String>, String> {
    let mut capabilities = member_permissions(connection, member)?.0;
    let mut statement = connection
        .prepare(
            "SELECT rp.capability FROM member_roles mr \
             JOIN role_permissions rp ON rp.role_id = mr.role_id \
             WHERE mr.member_id = ?1 \
               AND ((mr.target_kind = ?2 AND mr.target_id = ?3) \
                    OR (mr.target_kind = 'global' AND mr.target_id = 'global'))",
        )
        .map_err(|error| format!("prepare effective capabilities: {error}"))?;
    let rows = statement
        .query_map(
            params![member, target_kind_str(target.kind), target.id],
            |row| row.get::<_, String>(0),
        )
        .map_err(|error| format!("query effective capabilities: {error}"))?;
    for row in rows {
        capabilities.insert(row.map_err(|error| format!("read effective capability: {error}"))?);
    }
    Ok(capabilities)
}

fn subset_of(actor: &BTreeSet<String>, required: &BTreeSet<String>) -> bool {
    actor.contains(WILDCARD) || required.is_subset(actor)
}

struct RoleInfo {
    delegable: bool,
    target_kind: String,
    permissions: BTreeSet<String>,
}

fn role_info(connection: &Connection, name: &str) -> Result<Option<RoleInfo>, String> {
    let row: Option<(i64, bool, String)> = connection
        .query_row(
            "SELECT id, delegable, target_kind FROM roles WHERE name = ?1",
            params![name],
            |row| Ok((row.get(0)?, row.get::<_, i64>(1)? != 0, row.get(2)?)),
        )
        .optional()
        .map_err(|error| format!("query role {name}: {error}"))?;
    let Some((role_id, delegable, target_kind)) = row else {
        return Ok(None);
    };
    let mut statement = connection
        .prepare("SELECT capability FROM role_permissions WHERE role_id = ?1")
        .map_err(|error| format!("prepare role permissions: {error}"))?;
    let rows = statement
        .query_map(params![role_id], |row| row.get::<_, String>(0))
        .map_err(|error| format!("query role permissions: {error}"))?;
    let mut permissions = BTreeSet::new();
    for row in rows {
        permissions.insert(row.map_err(|error| format!("read role permission: {error}"))?);
    }
    Ok(Some(RoleInfo {
        delegable,
        target_kind,
        permissions,
    }))
}

fn authorize_manage(
    connection: &Connection,
    actor: &SenderRef,
    op: &ManageOp,
) -> Result<(), String> {
    let merged = op.merged_room_id();
    if merged.trim().is_empty() {
        return Err("merged_room_id must not be empty".into());
    }
    let Some(member) = member_id(
        connection,
        merged,
        actor.room_id.as_str(),
        actor.sender_id.as_str(),
    )?
    else {
        return Err(format!(
            "permission denied: {} is not a member of mergedroom {merged}",
            actor.sender_id.as_str()
        ));
    };
    let admin = is_system_admin(connection, Some(merged), actor)?;
    let capabilities = effective_capabilities(connection, member, &TargetRef::merged_room(merged))?;
    let elevated = admin || capabilities.contains(WILDCARD);
    if !elevated && !capabilities.contains("m") {
        return Err("permission denied: requires permission char m or system_admin".into());
    }
    match op {
        ManageOp::RoleSet { .. } | ManageOp::RoleRemove { .. } => {
            if !elevated {
                return Err("permission denied: role management requires system_admin".into());
            }
        }
        ManageOp::MemberSet {
            merged_room_id,
            room_id,
            sender_id,
            permission_chars,
        } => {
            let new_permissions = parse_chars_vec(permission_chars)?;
            if !elevated {
                let target = parse_sender(room_id, sender_id)?;
                if let Some(target_id) = member_id(connection, merged_room_id, room_id, sender_id)?
                {
                    if is_system_admin(connection, Some(merged_room_id), &target)? {
                        return Err("permission denied: cannot modify system_admin".into());
                    }
                    let existing = member_permissions(connection, target_id)?.0;
                    if !subset_of(&capabilities, &existing) {
                        return Err(
                            "permission denied: target has capabilities you do not hold".into()
                        );
                    }
                }
                if !subset_of(&capabilities, &new_permissions.0) {
                    return Err(
                        "permission denied: cannot grant capabilities you do not hold".into(),
                    );
                }
            }
        }
        ManageOp::MemberRemove {
            merged_room_id,
            room_id,
            sender_id,
        } => {
            if !elevated {
                let target = parse_sender(room_id, sender_id)?;
                if let Some(target_id) = member_id(connection, merged_room_id, room_id, sender_id)?
                {
                    if is_system_admin(connection, Some(merged_room_id), &target)? {
                        return Err("permission denied: cannot remove system_admin".into());
                    }
                    let existing = member_permissions(connection, target_id)?.0;
                    if !subset_of(&capabilities, &existing) {
                        return Err(
                            "permission denied: target has capabilities you do not hold".into()
                        );
                    }
                    let mut statement = connection
                        .prepare(
                            "SELECT r.name, mr.target_kind, mr.target_id FROM member_roles mr \
                             JOIN roles r ON r.id = mr.role_id WHERE mr.member_id = ?1",
                        )
                        .map_err(|error| format!("prepare member roles: {error}"))?;
                    let rows = statement
                        .query_map(params![target_id], |row| {
                            Ok((
                                row.get::<_, String>(0)?,
                                row.get::<_, String>(1)?,
                                row.get::<_, String>(2)?,
                            ))
                        })
                        .map_err(|error| format!("query member roles: {error}"))?;
                    for row in rows {
                        let (role, binding_kind, binding_id) =
                            row.map_err(|error| format!("read member role: {error}"))?;
                        let Some(info) = role_info(connection, &role)? else {
                            continue;
                        };
                        if role == SYSTEM_ADMIN_ROLE
                            || !info.delegable
                            || binding_kind != "merged_room"
                            || binding_id != *merged_room_id
                            || !subset_of(&capabilities, &info.permissions)
                        {
                            return Err(
                                "permission denied: target has role bindings you cannot manage"
                                    .into(),
                            );
                        }
                    }
                }
            }
        }
        ManageOp::Assign {
            merged_room_id,
            room_id,
            sender_id,
            role,
            target_kind,
            target_id,
        }
        | ManageOp::Revoke {
            merged_room_id,
            room_id,
            sender_id,
            role,
            target_kind,
            target_id,
        } => {
            if !elevated {
                let Some(info) = role_info(connection, role)? else {
                    return Err(format!("role {role} not found"));
                };
                if role == SYSTEM_ADMIN_ROLE || !info.delegable || info.target_kind != "merged_room"
                {
                    return Err("permission denied: role is not delegable by this manager".into());
                }
                if *target_kind != TargetRefKind::MergedRoom || target_id != merged_room_id {
                    return Err(
                        "permission denied: managers may only bind roles to their own mergedroom"
                            .into(),
                    );
                }
                if !subset_of(&capabilities, &info.permissions) {
                    return Err(
                        "permission denied: cannot assign capabilities you do not hold".into(),
                    );
                }
                let target = parse_sender(room_id, sender_id)?;
                if is_system_admin(connection, Some(merged), &target)? {
                    return Err("permission denied: cannot modify system_admin".into());
                }
            }
        }
        _ => {}
    }
    Ok(())
}

fn execute_op(
    connection: &mut Connection,
    op: &ManageOp,
    granted_by: Option<String>,
) -> Result<Value, String> {
    match op {
        ManageOp::MemberList { merged_room_id } => list_members(connection, Some(merged_room_id)),
        ManageOp::MemberGet {
            merged_room_id,
            room_id,
            sender_id,
        } => {
            let view = member_view(connection, merged_room_id, room_id, sender_id)?
                .ok_or_else(|| "member not found".to_string())?;
            serde_json::to_value(view).map_err(|error| format!("encode member: {error}"))
        }
        ManageOp::MemberSet {
            merged_room_id,
            room_id,
            sender_id,
            permission_chars,
        } => {
            let chars = parse_chars_vec(permission_chars)?;
            let view = set_member(connection, merged_room_id, room_id, sender_id, &chars)?;
            serde_json::to_value(view).map_err(|error| format!("encode member: {error}"))
        }
        ManageOp::MemberRemove {
            merged_room_id,
            room_id,
            sender_id,
        } => {
            let view = remove_member(connection, merged_room_id, room_id, sender_id)?;
            serde_json::to_value(view).map_err(|error| format!("encode member: {error}"))
        }
        ManageOp::RoleList { .. } => role_list(connection),
        ManageOp::RoleSet {
            role,
            permission_chars,
            target_kind,
            delegable,
            ..
        } => {
            let chars = parse_chars_vec(permission_chars)?;
            set_role(connection, role, &chars, *target_kind, *delegable)
        }
        ManageOp::RoleRemove { role, .. } => {
            let builtin: bool = connection
                .query_row(
                    "SELECT builtin FROM roles WHERE name = ?1",
                    params![role],
                    |row| Ok(row.get::<_, i64>(0)? != 0),
                )
                .optional()
                .map_err(|error| format!("query role: {error}"))?
                .ok_or_else(|| format!("role {role} not found"))?;
            if builtin {
                return Err(format!("builtin role {role} cannot be removed"));
            }
            let bound: i64 = connection
                .query_row(
                    "SELECT COUNT(*) FROM member_roles mr JOIN roles r ON r.id = mr.role_id WHERE r.name = ?1",
                    params![role],
                    |row| row.get(0),
                )
                .map_err(|error| format!("count role bindings: {error}"))?;
            if bound > 0 {
                return Err(format!(
                    "role {role} is still assigned to {bound} binding(s)"
                ));
            }
            connection
                .execute("DELETE FROM roles WHERE name = ?1", params![role])
                .map_err(|error| format!("delete role: {error}"))?;
            Ok(json!({"removed": role}))
        }
        ManageOp::Assign {
            merged_room_id,
            room_id,
            sender_id,
            role,
            target_kind,
            target_id,
        } => assign_role(
            connection,
            merged_room_id,
            room_id,
            sender_id,
            role,
            *target_kind,
            target_id,
            granted_by,
        ),
        ManageOp::Revoke {
            merged_room_id,
            room_id,
            sender_id,
            role,
            target_kind,
            target_id,
        } => revoke_role(
            connection,
            merged_room_id,
            room_id,
            sender_id,
            role,
            *target_kind,
            target_id,
        ),
        ManageOp::Bindings {
            merged_room_id,
            room_id,
            sender_id,
            ..
        } => {
            let id = member_id(connection, merged_room_id, room_id, sender_id)?
                .ok_or_else(|| "member not found".to_string())?;
            serde_json::to_value(member_bindings(connection, id)?)
                .map_err(|error| format!("encode bindings: {error}"))
        }
    }
}

fn merged_or_default(arg: Option<&String>, default: Option<&str>) -> Result<String, String> {
    arg.cloned()
        .or_else(|| default.map(str::to_string))
        .ok_or_else(|| {
            "当前房间没有唯一的 merged_room_id 上下文；请显式写出 <merged_room_id>".to_string()
        })
}

fn parse_manage_tokens(
    tokens: &[String],
    default_merged: Option<&str>,
) -> Result<ManageOp, String> {
    let require = |condition: bool, usage: &str| {
        if condition {
            Ok(())
        } else {
            Err(format!("用法错误：{usage}"))
        }
    };
    let first = tokens.first().map(String::as_str);
    let second = tokens.get(1).map(String::as_str);
    match (first, second) {
        (Some("member"), Some("list")) => {
            require(
                (2..=3).contains(&tokens.len()),
                "/perm member list [merged_room_id]",
            )?;
            Ok(ManageOp::MemberList {
                merged_room_id: merged_or_default(
                    tokens.get(2).or_else(|| {
                        if tokens.len() == 2 {
                            None
                        } else {
                            tokens.get(2)
                        }
                    }),
                    default_merged,
                )?,
            })
        }
        (Some("member"), Some("get")) => {
            require(
                (4..=5).contains(&tokens.len()),
                "/perm member get [merged_room_id] <room_id> <sender_id>",
            )?;
            let (merged_room_id, room_id, sender_id) = if tokens.len() == 5 {
                (tokens[2].clone(), tokens[3].clone(), tokens[4].clone())
            } else {
                (
                    merged_or_default(None, default_merged)?,
                    tokens[2].clone(),
                    tokens[3].clone(),
                )
            };
            Ok(ManageOp::MemberGet {
                merged_room_id,
                room_id,
                sender_id,
            })
        }
        (Some("member"), Some("set")) => {
            require(
                (5..=6).contains(&tokens.len()),
                "/perm member set [merged_room_id] <room_id> <sender_id> <chars|->",
            )?;
            let (merged_room_id, room_id, sender_id, chars) = if tokens.len() == 6 {
                (
                    tokens[2].clone(),
                    tokens[3].clone(),
                    tokens[4].clone(),
                    tokens[5].clone(),
                )
            } else {
                (
                    merged_or_default(None, default_merged)?,
                    tokens[2].clone(),
                    tokens[3].clone(),
                    tokens[4].clone(),
                )
            };
            Ok(ManageOp::MemberSet {
                merged_room_id,
                room_id,
                sender_id,
                permission_chars: vec![chars],
            })
        }
        (Some("member"), Some("remove")) => {
            require(
                (4..=5).contains(&tokens.len()),
                "/perm member remove [merged_room_id] <room_id> <sender_id>",
            )?;
            let (merged_room_id, room_id, sender_id) = if tokens.len() == 5 {
                (tokens[2].clone(), tokens[3].clone(), tokens[4].clone())
            } else {
                (
                    merged_or_default(None, default_merged)?,
                    tokens[2].clone(),
                    tokens[3].clone(),
                )
            };
            Ok(ManageOp::MemberRemove {
                merged_room_id,
                room_id,
                sender_id,
            })
        }
        (Some("role"), Some("list")) => {
            require(
                (2..=3).contains(&tokens.len()),
                "/perm role list [merged_room_id]",
            )?;
            Ok(ManageOp::RoleList {
                merged_room_id: merged_or_default(tokens.get(2), default_merged)?,
            })
        }
        (Some("role"), Some("set")) => {
            require(
                tokens.len() >= 4,
                "/perm role set [merged_room_id] <role> <chars|-> [--target-kind global|merged_room|account] [--delegable|--no-delegable]",
            )?;
            let (merged_room_id, role, chars, mut index) = if tokens.len() == 4
                || tokens.get(4).is_some_and(|value| value.starts_with("--"))
            {
                (
                    merged_or_default(None, default_merged)?,
                    tokens[2].clone(),
                    tokens[3].clone(),
                    4,
                )
            } else {
                (tokens[2].clone(), tokens[3].clone(), tokens[4].clone(), 5)
            };
            let mut target_kind = TargetRefKind::MergedRoom;
            let mut delegable = false;
            while index < tokens.len() {
                match tokens[index].as_str() {
                    "--target-kind" => {
                        let value = tokens
                            .get(index + 1)
                            .ok_or_else(|| "--target-kind requires a value".to_string())?;
                        target_kind = parse_target_kind(value)?;
                        index += 2;
                    }
                    "--delegable" => {
                        delegable = true;
                        index += 1;
                    }
                    "--no-delegable" => {
                        delegable = false;
                        index += 1;
                    }
                    other => return Err(format!("unknown role set option {other}")),
                }
            }
            Ok(ManageOp::RoleSet {
                merged_room_id,
                role,
                permission_chars: vec![chars],
                target_kind,
                delegable,
            })
        }
        (Some("role"), Some("remove")) => {
            require(
                (3..=4).contains(&tokens.len()),
                "/perm role remove [merged_room_id] <role>",
            )?;
            let (merged_room_id, role) = if tokens.len() == 4 {
                (tokens[2].clone(), tokens[3].clone())
            } else {
                (merged_or_default(None, default_merged)?, tokens[2].clone())
            };
            Ok(ManageOp::RoleRemove {
                merged_room_id,
                role,
            })
        }
        (Some("assign"), _) => {
            require(
                (6..=7).contains(&tokens.len()),
                "/perm assign [merged_room_id] <room_id> <sender_id> <role> <target_kind> <target_id>",
            )?;
            let (merged_room_id, offset) = if tokens.len() == 7 {
                (tokens[1].clone(), 2)
            } else {
                (merged_or_default(None, default_merged)?, 1)
            };
            Ok(ManageOp::Assign {
                merged_room_id,
                room_id: tokens[offset].clone(),
                sender_id: tokens[offset + 1].clone(),
                role: tokens[offset + 2].clone(),
                target_kind: parse_target_kind(&tokens[offset + 3])?,
                target_id: tokens[offset + 4].clone(),
            })
        }
        (Some("revoke"), _) => {
            require(
                (6..=7).contains(&tokens.len()),
                "/perm revoke [merged_room_id] <room_id> <sender_id> <role> <target_kind> <target_id>",
            )?;
            let (merged_room_id, offset) = if tokens.len() == 7 {
                (tokens[1].clone(), 2)
            } else {
                (merged_or_default(None, default_merged)?, 1)
            };
            Ok(ManageOp::Revoke {
                merged_room_id,
                room_id: tokens[offset].clone(),
                sender_id: tokens[offset + 1].clone(),
                role: tokens[offset + 2].clone(),
                target_kind: parse_target_kind(&tokens[offset + 3])?,
                target_id: tokens[offset + 4].clone(),
            })
        }
        (Some("bindings"), _) => {
            require(
                (3..=4).contains(&tokens.len()),
                "/perm bindings [merged_room_id] <room_id> <sender_id>",
            )?;
            let (merged_room_id, room_id, sender_id) = if tokens.len() == 4 {
                (tokens[1].clone(), tokens[2].clone(), tokens[3].clone())
            } else {
                (
                    merged_or_default(None, default_merged)?,
                    tokens[1].clone(),
                    tokens[2].clone(),
                )
            };
            Ok(ManageOp::Bindings {
                merged_room_id,
                room_id,
                sender_id,
            })
        }
        _ => Err(
            "用法错误：/perm member|role|assign|revoke|bindings ...（输入 /perm help 查看说明）"
                .into(),
        ),
    }
}

fn permission_char_meaning(ch: &str) -> &'static str {
    match ch {
        "s" => "发送消息/文件",
        "r" => "查询历史",
        "d" => "dispatch 调度",
        "a" => "申请审批",
        "u" => "ccb:su 代理执行",
        "m" => "权限管理",
        "*" => "通配",
        _ => "未知权限字符",
    }
}

fn describe_chars(chars: &[String]) -> String {
    if chars.is_empty() {
        "无".into()
    } else {
        chars
            .iter()
            .map(|ch| format!("{ch}（{}）", permission_char_meaning(ch)))
            .collect::<Vec<_>>()
            .join("、")
    }
}

fn binding_summary(bindings: &[BindingView]) -> String {
    if bindings.is_empty() {
        "无角色绑定".into()
    } else {
        bindings
            .iter()
            .map(|binding| {
                format!(
                    "{}@{}/{}",
                    binding.role, binding.target_kind, binding.target_id
                )
            })
            .collect::<Vec<_>>()
            .join("、")
    }
}

fn render_perm_help_card(invocation: &CommandInvocation) -> Card {
    let merged = if invocation.source_merged_room_ids.is_empty() {
        "未识别（当前房间不属于任何 merged room，或宿主未提供上下文）".to_string()
    } else {
        invocation.source_merged_room_ids.join("、")
    };
    let chars = vec!["s", "r", "d", "a", "u", "m", "*"]
        .into_iter()
        .map(|ch| CardItem {
            title: ch.to_string(),
            description: Some(permission_char_meaning(ch).to_string()),
        })
        .collect();
    let commands = vec![
        ("/perm help", "显示本帮助、当前房间和当前 merged room。"),
        ("/perm member list [merged_room_id]", "列出成员及其直授权限字符、角色绑定。"),
        ("/perm member get [merged_room_id] <room_id> <sender_id>", "查看指定成员详情。"),
        ("/perm member set [merged_room_id] <room_id> <sender_id> <chars|->", "整条替换成员直授权限字符；- 表示清空。"),
        ("/perm member remove [merged_room_id] <room_id> <sender_id>", "从权限库移除成员。"),
        ("/perm role list [merged_room_id]", "列出角色定义（权限字符、target_kind、是否 delegable）。"),
        ("/perm role set [merged_room_id] <role> <chars|-> [--target-kind global|merged_room|account] [--delegable|--no-delegable]", "新建或更新角色定义；仅 system_admin 可操作。"),
        ("/perm role remove [merged_room_id] <role>", "删除角色定义。"),
        ("/perm assign [merged_room_id] <room_id> <sender_id> <role> <target_kind> <target_id>", "给成员绑定角色；普通 m 管理者只能分配 delegable 且 target 为当前 merged room 的角色。"),
        ("/perm revoke [merged_room_id] <room_id> <sender_id> <role> <target_kind> <target_id>", "解除成员角色绑定。"),
        ("/perm bindings [merged_room_id] <room_id> <sender_id>", "查看成员的角色绑定列表。"),
        ("/approve help", "查看批准审批的帮助说明。"),
        ("/reject help", "查看拒绝审批的帮助说明。"),
    ]
    .into_iter()
    .map(|(title, description)| CardItem {
        title: title.to_string(),
        description: Some(description.to_string()),
    })
    .collect();
    Card::new("权限管理帮助（别名 /permission）")
        .subtitle("用法（以下命令中的 [merged_room_id] 可省略，省略时使用当前 merged room）")
        .fields(
            Some("当前上下文"),
            vec![
                CardField {
                    label: "当前房间".into(),
                    value: invocation.sender.room_id.as_str().to_string(),
                },
                CardField {
                    label: "当前 merged room".into(),
                    value: merged,
                },
            ],
        )
        .list(Some("权限字符"), chars)
        .list(Some("指令"), commands)
        .footer("管理权限：调用者必须是当前 merged room 的登记成员，并拥有 system_admin、* 或 m。")
}

fn render_approval_help_card(handler: &str) -> Card {
    let (title, action, detail, example) = if handler == "reject" {
        (
            "拒绝审批帮助",
            "拒绝一个待处理的审批",
            "只有该审批指定的批准人可以拒绝；拒绝后待执行动作不会执行。",
            "/reject approval-ticket-1",
        )
    } else {
        (
            "批准审批帮助",
            "批准一个待处理的审批",
            "只有该审批指定的批准人可以批准；批准后内层动作会转后台异步执行，不会阻塞其他消息处理。",
            "/approve approval-ticket-1",
        )
    };
    Card::new(title)
        .fields(
            Some("说明"),
            vec![
                CardField {
                    label: "用途".into(),
                    value: action.into(),
                },
                CardField {
                    label: "票据 ID".into(),
                    value: "待审批票据 ID 会出现在 ccb:su 或其他审批申请提示中。".into(),
                },
            ],
        )
        .text_section(Some("权限与执行"), detail)
        .list(
            Some("用法"),
            vec![
                CardItem {
                    title: format!(
                        "/{} <ticket_id>",
                        if handler == "reject" {
                            "reject"
                        } else {
                            "approve"
                        }
                    ),
                    description: Some("对指定票据执行操作。".into()),
                },
                CardItem {
                    title: format!(
                        "/{} help",
                        if handler == "reject" {
                            "reject"
                        } else {
                            "approve"
                        }
                    ),
                    description: Some("显示本帮助。".into()),
                },
            ],
        )
        .footer(format!("示例：{example}"))
}

fn card_reply(speaker: &str, card: Card) -> PluginCommandResult {
    let text = card.plain_text();
    let content = json!({
        "text": text,
        "segments": [{
            "type": "card",
            "card": card,
        }],
    });
    PluginCommandResult::Handled {
        action: CommandAction::Reply {
            speaker: speaker.into(),
            content,
        },
    }
}

fn permission_card_reply(card: Card) -> PluginCommandResult {
    card_reply("tool:permission", card)
}

fn approval_card_reply(card: Card) -> PluginCommandResult {
    card_reply("tool:approval", card)
}

fn manage_reply(text: String) -> PluginCommandResult {
    let content = ccb_proto::content::text_content(text);
    PluginCommandResult::Handled {
        action: CommandAction::Reply {
            speaker: "tool:permission".into(),
            content,
        },
    }
}

fn member_card(title: &str, view: MemberView) -> Card {
    let permission_text = describe_chars(&view.permission_chars);
    let bindings: Vec<CardItem> = if view.bindings.is_empty() {
        vec![CardItem {
            title: "无角色绑定".into(),
            description: None,
        }]
    } else {
        view.bindings
            .iter()
            .map(|binding| CardItem {
                title: format!(
                    "{} @ {}/{}",
                    binding.role, binding.target_kind, binding.target_id
                ),
                description: Some(match &binding.granted_by {
                    Some(granted_by) if !granted_by.trim().is_empty() => {
                        format!("授权人：{}", granted_by.trim())
                    }
                    _ => "授权人：未记录".into(),
                }),
            })
            .collect()
    };
    Card::new(title)
        .subtitle(format!("merged room：{}", view.merged_room_id))
        .fields(
            Some("成员"),
            vec![
                CardField {
                    label: "房间".into(),
                    value: view.room_id,
                },
                CardField {
                    label: "发送者".into(),
                    value: view.sender_id,
                },
                CardField {
                    label: "直接权限".into(),
                    value: permission_text,
                },
            ],
        )
        .list(Some("角色绑定"), bindings)
}

fn render_role_list(value: Value) -> Result<Card, String> {
    let roles = value
        .as_array()
        .ok_or_else(|| "role list result is not an array".to_string())?;
    let mut items = Vec::new();
    for role in roles {
        let name = role
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("未命名角色");
        let permissions: Vec<String> = role
            .get("permissions")
            .and_then(Value::as_array)
            .map(|array| {
                array
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let target_kind = role
            .get("target_kind")
            .and_then(Value::as_str)
            .unwrap_or("未知");
        let delegable = role
            .get("delegable")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let builtin = role
            .get("builtin")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        items.push(CardItem {
            title: name.to_string(),
            description: Some(format!(
                "权限：{}；目标类型：{}；可委派：{}；内置：{}",
                describe_chars(&permissions),
                target_kind,
                if delegable { "是" } else { "否" },
                if builtin { "是" } else { "否" }
            )),
        });
    }
    if items.is_empty() {
        items.push(CardItem {
            title: "暂无角色".into(),
            description: None,
        });
    }
    Ok(Card::new("角色列表").list(Some("角色"), items))
}

fn render_manage_result(op: &ManageOp, value: Value) -> PluginCommandResult {
    match op {
        ManageOp::MemberList { merged_room_id } => {
            let members: Vec<MemberView> = match serde_json::from_value(value) {
                Ok(members) => members,
                Err(error) => return manage_reply(format!("成员列表生成失败：{error}")),
            };
            let mut items: Vec<CardItem> = members
                .iter()
                .map(|view| CardItem {
                    title: format!("{} / {}", view.room_id, view.sender_id),
                    description: Some(format!(
                        "直授权限：{}；角色绑定：{}",
                        describe_chars(&view.permission_chars),
                        binding_summary(&view.bindings)
                    )),
                })
                .collect();
            if items.is_empty() {
                items.push(CardItem {
                    title: "暂无成员".into(),
                    description: None,
                });
            }
            permission_card_reply(
                Card::new("权限成员列表")
                    .subtitle(format!("merged room：{merged_room_id}"))
                    .list(Some("成员"), items),
            )
        }
        ManageOp::MemberGet { .. } => match serde_json::from_value::<MemberView>(value) {
            Ok(view) => permission_card_reply(member_card("成员详情", view)),
            Err(error) => manage_reply(format!("成员详情生成失败：{error}")),
        },
        ManageOp::MemberSet {
            merged_room_id,
            room_id,
            sender_id,
            ..
        } => {
            let view = serde_json::from_value::<MemberView>(value).ok();
            let chars = view
                .as_ref()
                .map(|view| describe_chars(&view.permission_chars))
                .unwrap_or_else(|| "未知".into());
            manage_reply(format!(
                "已更新成员 {merged_room_id}/{room_id}/{sender_id} 的直接权限为：{chars}。"
            ))
        }
        ManageOp::MemberRemove {
            merged_room_id,
            room_id,
            sender_id,
        } => manage_reply(format!(
            "已从权限库移除成员 {merged_room_id}/{room_id}/{sender_id}。"
        )),
        ManageOp::RoleList { .. } => match render_role_list(value) {
            Ok(card) => permission_card_reply(card),
            Err(error) => manage_reply(format!("角色列表生成失败：{error}")),
        },
        ManageOp::RoleSet {
            role,
            target_kind,
            delegable,
            ..
        } => {
            let permissions: Vec<String> = value
                .get("permissions")
                .and_then(Value::as_array)
                .map(|array| {
                    array
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            manage_reply(format!(
                "已保存角色 {role}：权限 {}；目标类型 {}；{}委派。",
                describe_chars(&permissions),
                target_kind_str(*target_kind),
                if *delegable { "可" } else { "不可" }
            ))
        }
        ManageOp::RoleRemove { role, .. } => manage_reply(format!("已删除角色 {role}。")),
        ManageOp::Assign {
            merged_room_id,
            room_id,
            sender_id,
            role,
            target_kind,
            target_id,
        } => manage_reply(format!(
            "已为成员 {merged_room_id}/{room_id}/{sender_id} 绑定角色 {role}，目标：{}:{target_id}。",
            target_kind_str(*target_kind)
        )),
        ManageOp::Revoke {
            merged_room_id,
            room_id,
            sender_id,
            role,
            target_kind,
            target_id,
        } => manage_reply(format!(
            "已解除成员 {merged_room_id}/{room_id}/{sender_id} 的角色 {role}（目标 {}:{target_id}）。",
            target_kind_str(*target_kind)
        )),
        ManageOp::Bindings {
            merged_room_id,
            room_id,
            sender_id,
        } => {
            let bindings: Vec<BindingView> = match serde_json::from_value(value) {
                Ok(bindings) => bindings,
                Err(error) => return manage_reply(format!("角色绑定列表生成失败：{error}")),
            };
            let items: Vec<CardItem> = if bindings.is_empty() {
                vec![CardItem {
                    title: "无角色绑定".into(),
                    description: None,
                }]
            } else {
                bindings
                    .into_iter()
                    .map(|binding| CardItem {
                        title: format!(
                            "{} @ {}/{}",
                            binding.role, binding.target_kind, binding.target_id
                        ),
                        description: Some(match binding.granted_by {
                            Some(granted_by) if !granted_by.trim().is_empty() => {
                                format!("授权人：{}", granted_by.trim())
                            }
                            _ => "授权人：未记录".into(),
                        }),
                    })
                    .collect()
            };
            permission_card_reply(
                Card::new("成员角色绑定")
                    .subtitle(format!(
                        "merged room：{merged_room_id}；成员：{room_id}/{sender_id}"
                    ))
                    .list(Some("绑定"), items),
            )
        }
    }
}

fn friendly_manage_error(message: &str) -> String {
    let message = message.trim();
    if let Some(rest) = message.strip_prefix("permission denied: ") {
        let translated = match rest {
            "role management requires system_admin" => "角色管理需要 system_admin。",
            "requires permission char m or system_admin" => "需要权限字符 m 或 system_admin。",
            "cannot modify system_admin" => "不能修改 system_admin 成员。",
            "cannot grant capabilities you do not hold" => "不能授予自己不具备的权限。",
            "target has capabilities you do not hold" => "目标成员拥有你不具备的权限。",
            "cannot remove system_admin" => "不能移除 system_admin 成员。",
            "target has role bindings you cannot manage" => "目标成员拥有你无法管理的角色绑定。",
            "role is not delegable by this manager" => "该角色不能由当前管理者委派。",
            "managers may only bind roles to their own mergedroom" => {
                "管理者只能把角色绑定到当前 merged room。"
            }
            "cannot assign capabilities you do not hold" => "不能分配自己不具备的权限。",
            other => other,
        };
        return format!("权限不足：{translated}");
    }
    match message {
        "member not found" => "成员不存在。".into(),
        "merged_room_id must not be empty" => "merged_room_id 不能为空。".into(),
        "refusing to remove the last system admin" => "不能移除最后一个 system_admin。".into(),
        "role name must not be empty" => "角色名不能为空。".into(),
        other => {
            if let Some(role) = other
                .strip_prefix("role ")
                .and_then(|rest| rest.strip_suffix(" not found"))
            {
                return format!("角色不存在：{role}。");
            }
            if let Some(member) = other
                .strip_prefix("member ")
                .and_then(|rest| rest.strip_suffix(" not found"))
            {
                return format!("成员不存在：{member}。");
            }
            if let Some(builtin) = other
                .strip_prefix("builtin role ")
                .and_then(|rest| rest.strip_suffix(" cannot be modified"))
            {
                return format!("内置角色 {builtin} 不能修改。");
            }
            format!("操作失败：{other}")
        }
    }
}

fn handle_manage_command(
    state_path: &Path,
    invocation: &CommandInvocation,
) -> Result<PluginCommandResult, String> {
    let tokens: Vec<String> = invocation
        .raw_args
        .split_whitespace()
        .map(str::to_string)
        .collect();
    if tokens.is_empty() || matches!(tokens[0].as_str(), "help" | "?" | "--help") {
        return Ok(permission_card_reply(render_perm_help_card(invocation)));
    }
    let default_merged = if invocation.source_merged_room_ids.len() == 1 {
        Some(invocation.source_merged_room_ids[0].as_str())
    } else {
        None
    };
    let op = match parse_manage_tokens(&tokens, default_merged) {
        Ok(op) => op,
        Err(message) => {
            return Ok(manage_reply(format!(
                "{message}\n\n{}",
                render_perm_help_card(invocation).plain_text()
            )));
        }
    };
    let mut connection = match open_db(state_path) {
        Ok(connection) => connection,
        Err(error) => {
            return Ok(manage_reply(format!(
                "权限操作失败：数据库不可用（{error}）"
            )));
        }
    };
    let granted_by = format!(
        "{}/{}",
        invocation.sender.room_id.as_str(),
        invocation.sender.sender_id.as_str()
    );
    let result = authorize_manage(&connection, &invocation.sender, &op)
        .and_then(|()| execute_op(&mut connection, &op, Some(granted_by)));
    match result {
        Ok(value) => Ok(render_manage_result(&op, value)),
        Err(message) => Ok(manage_reply(format!(
            "操作失败：{}",
            friendly_manage_error(&message)
        ))),
    }
}

fn handle_manage_tool(
    state_path: &Path,
    action: &ccb_proto::action::Action,
) -> Result<Value, String> {
    let op: ManageOp = serde_json::from_value(action.args.clone())
        .map_err(|error| format!("invalid permission management args: {error}"))?;
    let mut connection = open_db(state_path)?;
    authorize_manage(&connection, &action.effective_sender, &op)?;
    let granted_by = format!(
        "{}/{}",
        action.effective_sender.room_id.as_str(),
        action.effective_sender.sender_id.as_str()
    );
    execute_op(&mut connection, &op, Some(granted_by))
}

fn manage_tool_descriptor() -> ToolDescriptor {
    ToolDescriptor {
        name: MANAGE_TOOL.into(),
        plugin_id: PluginId::new("official.permission"),
        layer: ToolLayer::Curated,
        class_a_f: ToolClass::C,
        permission_chars: PermissionChars::from_iter(["m".to_string()]),
        input_schema: json!({
            "type": "object",
            "required": ["op", "merged_room_id"],
            "properties": {
                "op": {
                    "type": "string",
                    "enum": [
                        "member_list", "member_get", "member_set", "member_remove",
                        "role_list", "role_set", "role_remove",
                        "assign", "revoke", "bindings"
                    ]
                },
                "merged_room_id": {"type": "string"},
                "room_id": {"type": "string"},
                "sender_id": {"type": "string"},
                "permission_chars": {"type": "array", "items": {"type": "string"}},
                "role": {"type": "string"},
                "target_kind": {"type": "string", "enum": ["global", "merged_room", "account"]},
                "target_id": {"type": "string"},
                "delegable": {"type": "boolean"}
            },
            "additionalProperties": false
        }),
        execution: json!({"kind": "plugin"}),
    }
}

fn find_approval<'a>(invocation: &'a CommandInvocation, handle: &str) -> Option<&'a Approval> {
    invocation.approvals.iter().find(|approval| {
        approval.ticket_id.as_str() == handle
            || approval.id.as_str() == handle
            || approval.request_id.as_str() == handle
    })
}

fn handle_command(
    state_path: &Path,
    invocation: &CommandInvocation,
) -> Result<PluginCommandResult, String> {
    if invocation.handler == "manage" {
        return handle_manage_command(state_path, invocation);
    }
    let handle = invocation.raw_args.trim();
    if handle.is_empty() || matches!(handle, "help" | "?" | "--help" | "-h") {
        return Ok(approval_card_reply(render_approval_help_card(
            invocation.handler.as_str(),
        )));
    }
    let Some(approval) = find_approval(invocation, handle) else {
        return Ok(PluginCommandResult::Error {
            code: ErrorCode::NotFound,
            message: format!("unknown approval {handle}"),
        });
    };
    let connection = match open_db(state_path) {
        Ok(connection) => connection,
        Err(error) => {
            return Ok(PluginCommandResult::Error {
                code: ErrorCode::Internal,
                message: format!("approver validation unavailable: {error}"),
            });
        }
    };
    let eligible = match validate_approver(&connection, approval, &invocation.sender) {
        Ok(eligible) => eligible,
        Err(error) => {
            return Ok(PluginCommandResult::Error {
                code: ErrorCode::Internal,
                message: format!("approver validation unavailable: {error}"),
            });
        }
    };
    if !eligible {
        return Ok(PluginCommandResult::Error {
            code: ErrorCode::PermissionDenied,
            message: "sender is not an eligible approver".into(),
        });
    }
    match invocation.handler.as_str() {
        "approve" => Ok(PluginCommandResult::Handled {
            action: CommandAction::Approve {
                handle: approval.ticket_id.to_string(),
            },
        }),
        "reject" => Ok(PluginCommandResult::Handled {
            action: CommandAction::Reject {
                handle: approval.ticket_id.to_string(),
                reason: format!("rejected by {}", invocation.sender.sender_id),
            },
        }),
        other => Ok(PluginCommandResult::Error {
            code: ErrorCode::CapabilityUnsupported,
            message: format!("unknown command handler {other}"),
        }),
    }
}

fn send(out: &mut impl Write, message: &PluginToHost) -> io::Result<()> {
    let line = serde_json::to_string(message)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    writeln!(out, "{line}")?;
    out.flush()
}

fn manifest() -> PluginManifest {
    PluginManifest {
        id: PluginId::new("official.permission"),
        name: "CCB official permission plugin".into(),
        version: env!("CARGO_PKG_VERSION").into(),
        capabilities: [
            PluginCapability::Permission,
            PluginCapability::Command,
            PluginCapability::Tool,
        ]
        .into_iter()
        .collect(),
        transport: PluginTransport::StdioJson,
        tools: vec![manage_tool_descriptor()],
        commands: vec![
            CommandDescriptor {
                pattern: "approve".into(),
                handler: "approve".into(),
                description: Some("approve a pending approval ticket".into()),
            },
            CommandDescriptor {
                pattern: "reject".into(),
                handler: "reject".into(),
                description: Some("reject a pending approval ticket".into()),
            },
            CommandDescriptor {
                pattern: "perm".into(),
                handler: "manage".into(),
                description: Some("manage members, roles and role bindings".into()),
            },
            CommandDescriptor {
                pattern: "permission".into(),
                handler: "manage".into(),
                description: Some("alias of /perm".into()),
            },
        ],
        config_schema: None,
    }
}

fn run_protocol(settings: &Settings) -> Result<(), String> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut reader = BufReader::new(stdin.lock());
    let mut writer = BufWriter::new(stdout.lock());
    send(
        &mut writer,
        &PluginToHost::Manifest {
            version: PLUGIN_WIRE_VERSION,
            manifest: manifest(),
        },
    )
    .map_err(|error| format!("send manifest: {error}"))?;

    let mut line = String::new();
    loop {
        line.clear();
        let read = reader
            .read_line(&mut line)
            .map_err(|error| format!("read host message: {error}"))?;
        if read == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let message: HostToPlugin = serde_json::from_str(trimmed)
            .map_err(|error| format!("decode host message {trimmed}: {error}"))?;
        match message {
            HostToPlugin::EvaluatePermission {
                request_id,
                request,
            } => {
                // 数据库读取/解析失败时直接 Deny，绝不退回宿主 strict fallback 放宽权限。
                let verdict = match open_db(&settings.state_path)
                    .and_then(|connection| evaluate(&connection, &request))
                {
                    Ok(verdict) => verdict,
                    Err(error) => {
                        eprintln!("ccb-plugin-official-permission: evaluate fail-closed: {error}");
                        Verdict::Deny
                    }
                };
                send(
                    &mut writer,
                    &PluginToHost::EvaluatePermissionResult {
                        request_id,
                        result: PluginResult::Ok { value: verdict },
                    },
                )
                .map_err(|error| format!("send evaluate result: {error}"))?;
            }
            HostToPlugin::RequestApproval {
                request_id,
                request,
            } => {
                let result = match open_db(&settings.state_path).and_then(|connection| {
                    approval_policy(&connection, &request, settings.approver.as_ref())
                }) {
                    Ok(policy) => PluginResult::Ok { value: policy },
                    Err(error) => PluginResult::Err { error },
                };
                send(
                    &mut writer,
                    &PluginToHost::RequestApprovalResult { request_id, result },
                )
                .map_err(|error| format!("send approval result: {error}"))?;
            }
            HostToPlugin::ValidateApprover {
                request_id,
                approval,
                approver,
            } => {
                let result = match open_db(&settings.state_path)
                    .and_then(|connection| validate_approver(&connection, &approval, &approver))
                {
                    Ok(valid) => PluginResult::Ok { value: valid },
                    Err(error) => PluginResult::Err { error },
                };
                send(
                    &mut writer,
                    &PluginToHost::ValidateApproverResult { request_id, result },
                )
                .map_err(|error| format!("send validate result: {error}"))?;
            }
            HostToPlugin::CallTool { request_id, action } => {
                let result = if action.action_type == MANAGE_TOOL {
                    match handle_manage_tool(&settings.state_path, &action) {
                        Ok(value) => PluginResult::Ok { value },
                        Err(error) => PluginResult::Err { error },
                    }
                } else {
                    PluginResult::Err {
                        error: format!(
                            "official permission plugin has no tool {}",
                            action.action_type
                        ),
                    }
                };
                send(
                    &mut writer,
                    &PluginToHost::CallToolResult { request_id, result },
                )
                .map_err(|error| format!("send call_tool result: {error}"))?;
            }
            HostToPlugin::InvokeCommand {
                request_id,
                invocation,
            } => {
                let result = handle_command(&settings.state_path, &invocation)?;
                send(
                    &mut writer,
                    &PluginToHost::InvokeCommandResult { request_id, result },
                )
                .map_err(|error| format!("send invoke_command result: {error}"))?;
            }
            HostToPlugin::Shutdown => break,
        }
    }
    Ok(())
}

struct Settings {
    state_path: PathBuf,
    approver: Option<SenderRef>,
}

fn parse_settings() -> Result<(Settings, Vec<String>), String> {
    let mut state_path = None;
    let mut approver = None;
    let mut rest = Vec::new();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--state" | "--db" => {
                let value = args
                    .next()
                    .ok_or_else(|| "--state requires a path".to_string())?;
                state_path = Some(PathBuf::from(value));
            }
            "--approver" => {
                let room_id = args
                    .next()
                    .ok_or_else(|| "--approver requires room_id and sender_id".to_string())?;
                let sender_id = args
                    .next()
                    .ok_or_else(|| "--approver requires room_id and sender_id".to_string())?;
                approver = Some(parse_sender(&room_id, &sender_id)?);
            }
            other => rest.push(other.to_string()),
        }
    }
    let state_path = state_path.ok_or_else(|| "--state <path> is required".to_string())?;
    Ok((
        Settings {
            state_path,
            approver,
        },
        rest,
    ))
}

fn now_epoch() -> Result<i64, String> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .map_err(|error| format!("system clock error: {error}"))
}

fn set_member(
    connection: &mut Connection,
    merged_room_id: &str,
    room_id: &str,
    sender_id: &str,
    chars: &PermissionChars,
) -> Result<MemberView, String> {
    let transaction = connection
        .transaction()
        .map_err(|error| format!("begin member transaction: {error}"))?;
    let existing = member_id(&transaction, merged_room_id, room_id, sender_id)?;
    let id = match existing {
        Some(id) => id,
        None => {
            transaction
                .execute(
                    "INSERT INTO members(merged_room_id, room_id, sender_id) VALUES (?1, ?2, ?3)",
                    params![merged_room_id, room_id, sender_id],
                )
                .map_err(|error| format!("insert member: {error}"))?;
            transaction.last_insert_rowid()
        }
    };
    transaction
        .execute(
            "DELETE FROM member_permissions WHERE member_id = ?1",
            params![id],
        )
        .map_err(|error| format!("clear member permissions: {error}"))?;
    for capability in &chars.0 {
        transaction
            .execute(
                "INSERT INTO member_permissions(member_id, capability) VALUES (?1, ?2)",
                params![id, capability],
            )
            .map_err(|error| format!("insert member permission: {error}"))?;
    }
    transaction
        .commit()
        .map_err(|error| format!("commit member update: {error}"))?;
    member_view(connection, merged_room_id, room_id, sender_id)?
        .ok_or_else(|| "member disappeared after update".to_string())
}

fn remove_member(
    connection: &mut Connection,
    merged_room_id: &str,
    room_id: &str,
    sender_id: &str,
) -> Result<MemberView, String> {
    let existing = member_view(connection, merged_room_id, room_id, sender_id)?
        .ok_or_else(|| format!("member {merged_room_id}/{room_id}/{sender_id} not found"))?;
    let has_admin = existing.bindings.iter().any(|binding| {
        binding.role == SYSTEM_ADMIN_ROLE
            && binding.target_kind == "global"
            && binding.target_id == "global"
    });
    let before = admin_count(connection)?;
    if has_admin && before <= 1 {
        return Err("refusing to remove the last system admin".into());
    }
    connection
        .execute(
            "DELETE FROM members WHERE merged_room_id = ?1 AND room_id = ?2 AND sender_id = ?3",
            params![merged_room_id, room_id, sender_id],
        )
        .map_err(|error| format!("remove member: {error}"))?;
    Ok(existing)
}

fn set_role(
    connection: &mut Connection,
    name: &str,
    chars: &PermissionChars,
    target_kind: TargetRefKind,
    delegable: bool,
) -> Result<Value, String> {
    if name.trim().is_empty() {
        return Err("role name must not be empty".into());
    }
    let transaction = connection
        .transaction()
        .map_err(|error| format!("begin role transaction: {error}"))?;
    let existing: Option<(i64, bool)> = transaction
        .query_row(
            "SELECT id, builtin FROM roles WHERE name = ?1",
            params![name],
            |row| Ok((row.get(0)?, row.get::<_, i64>(1)? != 0)),
        )
        .optional()
        .map_err(|error| format!("query role: {error}"))?;
    if let Some((_, true)) = existing {
        return Err(format!("builtin role {name} cannot be modified"));
    }
    let role_id = match existing {
        Some((id, _)) => {
            transaction
                .execute(
                    "UPDATE roles SET target_kind = ?1, delegable = ?2 WHERE id = ?3",
                    params![target_kind_str(target_kind), delegable as i64, id],
                )
                .map_err(|error| format!("update role: {error}"))?;
            id
        }
        None => {
            transaction
                .execute(
                    "INSERT INTO roles(name, builtin, delegable, target_kind) VALUES (?1, 0, ?2, ?3)",
                    params![name, delegable as i64, target_kind_str(target_kind)],
                )
                .map_err(|error| format!("insert role: {error}"))?;
            transaction.last_insert_rowid()
        }
    };
    transaction
        .execute(
            "DELETE FROM role_permissions WHERE role_id = ?1",
            params![role_id],
        )
        .map_err(|error| format!("clear role permissions: {error}"))?;
    for capability in &chars.0 {
        transaction
            .execute(
                "INSERT INTO role_permissions(role_id, capability) VALUES (?1, ?2)",
                params![role_id, capability],
            )
            .map_err(|error| format!("insert role permission: {error}"))?;
    }
    transaction
        .commit()
        .map_err(|error| format!("commit role update: {error}"))?;
    Ok(json!({
        "name": name,
        "target_kind": target_kind_str(target_kind),
        "delegable": delegable,
        "permissions": chars.0
    }))
}

fn assign_role(
    connection: &mut Connection,
    merged_room_id: &str,
    room_id: &str,
    sender_id: &str,
    role_name: &str,
    target_kind: TargetRefKind,
    target_id: &str,
    granted_by: Option<String>,
) -> Result<Value, String> {
    if !is_valid_target_id(target_kind, target_id) {
        return Err(format!(
            "invalid target id {target_id:?} for kind {}",
            target_kind_str(target_kind)
        ));
    }
    let member = member_id(connection, merged_room_id, room_id, sender_id)?
        .ok_or_else(|| format!("member {merged_room_id}/{room_id}/{sender_id} not found"))?;
    let role: Option<(i64, String)> = connection
        .query_row(
            "SELECT id, target_kind FROM roles WHERE name = ?1",
            params![role_name],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|error| format!("query role: {error}"))?;
    let Some((role_id, role_target_kind)) = role else {
        return Err(format!("role {role_name} not found"));
    };
    if role_target_kind != target_kind_str(target_kind) {
        return Err(format!(
            "role {role_name} targets {}, cannot bind to {}",
            role_target_kind,
            target_kind_str(target_kind)
        ));
    }
    connection
        .execute(
            "INSERT INTO member_roles(member_id, role_id, target_kind, target_id, granted_by, created_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6) \
             ON CONFLICT(member_id, role_id, target_kind, target_id) \
             DO UPDATE SET granted_by = excluded.granted_by, created_at = excluded.created_at",
            params![
                member,
                role_id,
                target_kind_str(target_kind),
                target_id,
                granted_by,
                now_epoch()?
            ],
        )
        .map_err(|error| format!("assign role: {error}"))?;
    Ok(json!({
        "merged_room_id": merged_room_id,
        "room_id": room_id,
        "sender_id": sender_id,
        "role": role_name,
        "target": TargetRef { kind: target_kind, id: target_id.to_string() },
        "granted_by": granted_by,
    }))
}

fn revoke_role(
    connection: &mut Connection,
    merged_room_id: &str,
    room_id: &str,
    sender_id: &str,
    role_name: &str,
    target_kind: TargetRefKind,
    target_id: &str,
) -> Result<Value, String> {
    let member = member_id(connection, merged_room_id, room_id, sender_id)?
        .ok_or_else(|| format!("member {merged_room_id}/{room_id}/{sender_id} not found"))?;
    let binding: Option<i64> = connection
        .query_row(
            "SELECT mr.id FROM member_roles mr JOIN roles r ON r.id = mr.role_id \
             WHERE mr.member_id = ?1 AND r.name = ?2 AND mr.target_kind = ?3 AND mr.target_id = ?4",
            params![member, role_name, target_kind_str(target_kind), target_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| format!("query role binding: {error}"))?;
    let Some(binding_id) = binding else {
        return Err(format!(
            "binding {role_name}@{}:{} not found for {merged_room_id}/{room_id}/{sender_id}",
            target_kind_str(target_kind),
            target_id
        ));
    };
    if role_name == SYSTEM_ADMIN_ROLE
        && target_kind == TargetRefKind::Global
        && target_id == "global"
        && admin_count(connection)? <= 1
    {
        return Err("refusing to remove the last system admin".into());
    }
    connection
        .execute(
            "DELETE FROM member_roles WHERE id = ?1",
            params![binding_id],
        )
        .map_err(|error| format!("revoke role: {error}"))?;
    Ok(json!({
        "revoked": binding_id,
        "merged_room_id": merged_room_id,
        "room_id": room_id,
        "sender_id": sender_id,
        "role": role_name,
        "target_kind": target_kind_str(target_kind),
        "target_id": target_id,
    }))
}

fn role_list(connection: &Connection) -> Result<Value, String> {
    let mut statement = connection
        .prepare("SELECT id, name, builtin, delegable, target_kind FROM roles ORDER BY name")
        .map_err(|error| format!("prepare role list: {error}"))?;
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)? != 0,
                row.get::<_, i64>(3)? != 0,
                row.get::<_, String>(4)?,
            ))
        })
        .map_err(|error| format!("query role list: {error}"))?;
    let mut roles = Vec::new();
    for row in rows {
        let (id, name, builtin, delegable, target_kind) =
            row.map_err(|error| format!("read role: {error}"))?;
        let mut permissions = Vec::new();
        let mut statement = connection
            .prepare(
                "SELECT capability FROM role_permissions WHERE role_id = ?1 ORDER BY capability",
            )
            .map_err(|error| format!("prepare role permissions: {error}"))?;
        let rows = statement
            .query_map(params![id], |row| row.get::<_, String>(0))
            .map_err(|error| format!("query role permissions: {error}"))?;
        for permission in rows {
            permissions.push(permission.map_err(|error| format!("read permission: {error}"))?);
        }
        roles.push(json!({
            "name": name,
            "builtin": builtin,
            "delegable": delegable,
            "target_kind": target_kind,
            "permissions": permissions,
        }));
    }
    Ok(Value::Array(roles))
}

fn list_members(connection: &Connection, merged_filter: Option<&str>) -> Result<Value, String> {
    let mut members = Vec::new();
    if let Some(merged) = merged_filter {
        let mut statement = connection
            .prepare(
                "SELECT merged_room_id, room_id, sender_id FROM members \
                 WHERE merged_room_id = ?1 ORDER BY merged_room_id, room_id, sender_id",
            )
            .map_err(|error| format!("prepare member list: {error}"))?;
        let rows = statement
            .query_map(params![merged], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })
            .map_err(|error| format!("query member list: {error}"))?;
        for row in rows {
            let (merged, room, sender) = row.map_err(|error| format!("read member: {error}"))?;
            if let Some(view) = member_view(connection, &merged, &room, &sender)? {
                members.push(view);
            }
        }
    } else {
        let mut statement = connection
            .prepare("SELECT merged_room_id, room_id, sender_id FROM members ORDER BY merged_room_id, room_id, sender_id")
            .map_err(|error| format!("prepare member list: {error}"))?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })
            .map_err(|error| format!("query member list: {error}"))?;
        for row in rows {
            let (merged, room, sender) = row.map_err(|error| format!("read member: {error}"))?;
            if let Some(view) = member_view(connection, &merged, &room, &sender)? {
                members.push(view);
            }
        }
    }
    serde_json::to_value(members).map_err(|error| format!("encode members: {error}"))
}

fn run_cli(settings: &Settings, command: &[String]) -> Result<String, String> {
    let mut connection = open_db(&settings.state_path)?;
    let value = match command.first().map(String::as_str) {
        Some("member") => match command.get(1).map(String::as_str) {
            Some("list") => {
                if command.len() == 2 {
                    list_members(&connection, None)?
                } else if command.len() == 4 && command[2] == "--merged-room" {
                    list_members(&connection, Some(&command[3]))?
                } else {
                    return Err("usage: member list [--merged-room <id>]".into());
                }
            }
            Some("get") => {
                if command.len() != 5 {
                    return Err("usage: member get <merged_room_id> <room_id> <sender_id>".into());
                }
                let view = member_view(&connection, &command[2], &command[3], &command[4])?
                    .ok_or_else(|| "member not found".to_string())?;
                serde_json::to_value(view).map_err(|error| format!("encode member: {error}"))?
            }
            Some("set") => {
                if command.len() < 6 {
                    return Err("usage: member set <merged_room_id> <room_id> <sender_id> <chars|->".into());
                }
                let chars = parse_chars(&command[5])?;
                let view = set_member(
                    &mut connection,
                    &command[2],
                    &command[3],
                    &command[4],
                    &chars,
                )?;
                serde_json::to_value(view).map_err(|error| format!("encode member: {error}"))?
            }
            Some("remove") => {
                if command.len() != 5 {
                    return Err("usage: member remove <merged_room_id> <room_id> <sender_id>".into());
                }
                let removed = remove_member(&mut connection, &command[2], &command[3], &command[4])?;
                serde_json::to_value(removed).map_err(|error| format!("encode member: {error}"))?
            }
            _ => return Err("usage: member list|get|set|remove ...".into()),
        },
        Some("role") => match command.get(1).map(String::as_str) {
            Some("list") => {
                if command.len() != 2 {
                    return Err("usage: role list".into());
                }
                role_list(&connection)?
            }
            Some("set") => {
                if command.len() < 4 {
                    return Err("usage: role set <role> <chars|-> [--target-kind global|merged_room|account] [--delegable|--no-delegable]".into());
                }
                let chars = parse_chars(&command[3])?;
                let mut target_kind = TargetRefKind::MergedRoom;
                let mut delegable = false;
                let mut index = 4;
                while index < command.len() {
                    match command[index].as_str() {
                        "--target-kind" => {
                            let value = command
                                .get(index + 1)
                                .ok_or_else(|| "--target-kind requires a value".to_string())?;
                            target_kind = parse_target_kind(value)?;
                            index += 2;
                        }
                        "--delegable" => {
                            delegable = true;
                            index += 1;
                        }
                        "--no-delegable" => {
                            delegable = false;
                            index += 1;
                        }
                        other => return Err(format!("unknown role set option {other}")),
                    }
                }
                set_role(&mut connection, &command[2], &chars, target_kind, delegable)?
            }
            Some("remove") => {
                if command.len() != 3 {
                    return Err("usage: role remove <role>".into());
                }
                let role = &command[2];
                let builtin: bool = connection
                    .query_row(
                        "SELECT builtin FROM roles WHERE name = ?1",
                        params![role],
                        |row| Ok(row.get::<_, i64>(0)? != 0),
                    )
                    .optional()
                    .map_err(|error| format!("query role: {error}"))?
                    .ok_or_else(|| format!("role {role} not found"))?;
                if builtin {
                    return Err(format!("builtin role {role} cannot be removed"));
                }
                let bound: i64 = connection
                    .query_row(
                        "SELECT COUNT(*) FROM member_roles mr JOIN roles r ON r.id = mr.role_id WHERE r.name = ?1",
                        params![role],
                        |row| row.get(0),
                    )
                    .map_err(|error| format!("count role bindings: {error}"))?;
                if bound > 0 {
                    return Err(format!("role {role} is still assigned to {bound} binding(s)"));
                }
                connection
                    .execute("DELETE FROM roles WHERE name = ?1", params![role])
                    .map_err(|error| format!("delete role: {error}"))?;
                json!({"removed": role})
            }
            _ => return Err("usage: role list|set|remove ...".into()),
        },
        Some("assign") => {
            if command.len() < 7 {
                return Err("usage: assign <merged_room_id> <room_id> <sender_id> <role> <target_kind> <target_id> [--by <room_id> <sender_id>]".into());
            }
            let target_kind = parse_target_kind(&command[5])?;
            let mut granted_by = None;
            if command.len() > 7 {
                if command.len() == 10 && command[7] == "--by" {
                    granted_by = Some(format!("{}/{}", command[8], command[9]));
                } else {
                    return Err("usage: assign ... [--by <room_id> <sender_id>]".into());
                }
            }
            assign_role(
                &mut connection,
                &command[1],
                &command[2],
                &command[3],
                &command[4],
                target_kind,
                &command[6],
                granted_by,
            )?
        }
        Some("revoke") => {
            if command.len() != 7 {
                return Err("usage: revoke <merged_room_id> <room_id> <sender_id> <role> <target_kind> <target_id>".into());
            }
            let target_kind = parse_target_kind(&command[5])?;
            revoke_role(
                &mut connection,
                &command[1],
                &command[2],
                &command[3],
                &command[4],
                target_kind,
                &command[6],
            )?
        }
        Some("bindings") => {
            if command.len() != 4 {
                return Err("usage: bindings <merged_room_id> <room_id> <sender_id>".into());
            }
            let id = member_id(&connection, &command[1], &command[2], &command[3])?
                .ok_or_else(|| "member not found".to_string())?;
            serde_json::to_value(member_bindings(&connection, id)?)
                .map_err(|error| format!("encode bindings: {error}"))?
        }
        _ => return Err("usage: ccb-plugin-official-permission --state <db> [--approver <room_id> <sender_id>] [member|role|assign|revoke|bindings ...]".into()),
    };
    serde_json::to_string_pretty(&value).map_err(|error| format!("encode output: {error}"))
}

fn main() {
    let result = (|| -> Result<(), String> {
        let (settings, command) = parse_settings()?;
        if command.is_empty() {
            run_protocol(&settings)
        } else {
            let output = run_cli(&settings, &command)?;
            println!("{output}");
            Ok(())
        }
    })();
    if let Err(error) = result {
        eprintln!("ccb-plugin-official-permission: {error}");
        std::process::exit(1);
    }
}
