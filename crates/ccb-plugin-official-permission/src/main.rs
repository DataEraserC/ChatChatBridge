//! CCB 官方权限插件：基于持久化 `RoomMember` 的 RBAC 判定、审批策略与 `/approve`、`/reject` 指令。
//!
//! 插件状态保存在本地 JSON 文件（建议 `0600`），每次判定/指令都从文件读取，
//! 因此可用同一二进制的 `member` / `role` 子命令在线管理，无需重启网关或插件进程。

use ccb_proto::error::ErrorCode;
use ccb_proto::ids::PluginId;
use ccb_proto::permission::{Approval, PermissionChars, PermissionRequest, Verdict};
use ccb_proto::plugin::{
    ApprovalPolicy, CommandDescriptor, PluginCapability, PluginManifest, PluginTransport,
};
use ccb_proto::plugin_wire::{
    CommandAction, CommandInvocation, HostToPlugin, PLUGIN_WIRE_VERSION, PluginCommandResult,
    PluginResult, PluginToHost,
};
use ccb_proto::room::{RoomMember, SenderRef};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};

const STATE_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StateFile {
    #[serde(default = "default_state_version")]
    version: u32,
    #[serde(default)]
    members: Vec<RoomMember>,
    #[serde(default)]
    role_grants: BTreeMap<String, PermissionChars>,
}

fn default_state_version() -> u32 {
    STATE_VERSION
}

impl Default for StateFile {
    fn default() -> Self {
        Self {
            version: STATE_VERSION,
            members: Vec::new(),
            role_grants: BTreeMap::new(),
        }
    }
}

impl StateFile {
    fn validate(&self) -> Result<(), String> {
        if self.version != STATE_VERSION {
            return Err(format!(
                "unsupported permission state version {} (expected {STATE_VERSION})",
                self.version
            ));
        }
        let mut seen = BTreeSet::new();
        for member in &self.members {
            if !seen.insert(member.sender.clone()) {
                return Err(format!(
                    "duplicate member {} / {}",
                    member.sender.room_id, member.sender.sender_id
                ));
            }
        }
        Ok(())
    }

    fn get(&self, sender: &SenderRef) -> Option<&RoomMember> {
        self.members.iter().find(|member| &member.sender == sender)
    }

    fn effective_chars(&self, member: &RoomMember) -> PermissionChars {
        let mut chars = member.permission_chars.0.clone();
        for role in &member.roles {
            if let Some(grant) = self.role_grants.get(role) {
                chars.extend(grant.0.iter().cloned());
            }
        }
        PermissionChars(chars)
    }

    fn is_admin(&self, sender: &SenderRef) -> bool {
        self.get(sender)
            .is_some_and(|member| member.is_system_admin)
    }

    fn first_admin(&self) -> Option<SenderRef> {
        self.members
            .iter()
            .filter(|member| member.is_system_admin)
            .map(|member| member.sender.clone())
            .min()
    }

    fn admin_count(&self) -> usize {
        self.members
            .iter()
            .filter(|member| member.is_system_admin)
            .count()
    }

    fn upsert(&mut self, member: RoomMember) {
        if let Some(existing) = self
            .members
            .iter_mut()
            .find(|existing| existing.sender == member.sender)
        {
            *existing = member;
        } else {
            self.members.push(member);
        }
        self.members.sort_by(|a, b| a.sender.cmp(&b.sender));
    }

    fn remove(&mut self, sender: &SenderRef) -> Option<RoomMember> {
        let index = self
            .members
            .iter()
            .position(|member| &member.sender == sender)?;
        Some(self.members.remove(index))
    }
}

fn load_state(path: &Path) -> Result<StateFile, String> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(StateFile::default()),
        Err(error) => return Err(format!("read permission state {}: {error}", path.display())),
    };
    let state: StateFile = serde_json::from_str(&text)
        .map_err(|error| format!("decode permission state {}: {error}", path.display()))?;
    state.validate()?;
    Ok(state)
}

fn save_state(path: &Path, state: &StateFile) -> Result<(), String> {
    state.validate()?;
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|error| format!("create state directory {}: {error}", parent.display()))?;
    }
    let text = serde_json::to_string_pretty(state)
        .map_err(|error| format!("encode permission state: {error}"))?;
    let temp_path = path.with_extension(format!("tmp-{}", std::process::id()));
    let mut options = OpenOptions::new();
    options.create(true).truncate(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(&temp_path)
        .map_err(|error| format!("open temp state {}: {error}", temp_path.display()))?;
    file.write_all(text.as_bytes())
        .and_then(|_| file.write_all(b"\n"))
        .and_then(|_| file.sync_all())
        .map_err(|error| format!("write temp state {}: {error}", temp_path.display()))?;
    drop(file);
    fs::rename(&temp_path, path)
        .map_err(|error| format!("replace permission state {}: {error}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))
            .map_err(|error| format!("chmod permission state {}: {error}", path.display()))?;
    }
    Ok(())
}

fn parse_sender(room_id: &str, sender_id: &str) -> Result<SenderRef, String> {
    if room_id.trim().is_empty() || sender_id.trim().is_empty() {
        return Err("room_id and sender_id must not be empty".into());
    }
    Ok(SenderRef::new(
        ccb_proto::ids::RoomId::new(room_id),
        ccb_proto::ids::SenderId::new(sender_id),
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

fn parse_roles(text: &str) -> Result<BTreeSet<String>, String> {
    if text == "-" {
        return Ok(BTreeSet::new());
    }
    let mut roles = BTreeSet::new();
    for part in text.split(',') {
        let part = part.trim();
        if part.is_empty() {
            return Err(format!("invalid roles {text:?}: empty item"));
        }
        roles.insert(part.to_string());
    }
    Ok(roles)
}

fn parse_scopes(text: &str) -> Result<BTreeMap<String, Value>, String> {
    if text == "-" || text == "{}" {
        return Ok(BTreeMap::new());
    }
    let scopes: BTreeMap<String, Value> = serde_json::from_str(text)
        .map_err(|error| format!("invalid scopes JSON {text:?}: {error}"))?;
    Ok(scopes)
}

#[derive(Debug, Clone)]
struct ApproverConfig {
    approver: Option<SenderRef>,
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
            "--state" => {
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
        capabilities: [PluginCapability::Permission, PluginCapability::Command]
            .into_iter()
            .collect(),
        transport: PluginTransport::StdioJson,
        tools: Vec::new(),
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
        ],
        config_schema: None,
    }
}

fn evaluate(state: &StateFile, request: &PermissionRequest) -> Verdict {
    let Some(member) = state.get(&request.effective_sender) else {
        return Verdict::Deny;
    };
    if member.is_system_admin {
        return Verdict::Allow;
    }
    let granted = state.effective_chars(member);
    if request.permission_chars.0.is_subset(&granted.0) {
        Verdict::Allow
    } else {
        Verdict::Deny
    }
}

fn su_target(request: &PermissionRequest) -> Option<SenderRef> {
    request
        .args
        .get("target")
        .cloned()
        .and_then(|value| serde_json::from_value::<SenderRef>(value).ok())
}

fn approval_policy(
    state: &StateFile,
    request: &PermissionRequest,
    approver_config: &ApproverConfig,
) -> ApprovalPolicy {
    if request.tool == "ccb:su" {
        return match su_target(request) {
            Some(target) if state.get(&target).is_some() => {
                ApprovalPolicy::Pending { approver: target }
            }
            _ => ApprovalPolicy::Reject,
        };
    }
    if let Some(configured) = &approver_config.approver {
        return if state.is_admin(configured) {
            ApprovalPolicy::Pending {
                approver: configured.clone(),
            }
        } else {
            ApprovalPolicy::Reject
        };
    }
    match state.first_admin() {
        Some(approver) => ApprovalPolicy::Pending { approver },
        None => ApprovalPolicy::Reject,
    }
}

fn validate_approver(state: &StateFile, approval: &Approval, approver: &SenderRef) -> bool {
    if approver != &approval.approver {
        return false;
    }
    if approval.snapshot.tool == "ccb:su" {
        state.get(approver).is_some()
    } else {
        state.is_admin(approver)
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
    let handle = invocation.raw_args.trim();
    if handle.is_empty() {
        return Ok(PluginCommandResult::Error {
            code: ErrorCode::InvalidArgument,
            message: "approval command requires a ticket id".into(),
        });
    }
    let Some(approval) = find_approval(invocation, handle) else {
        return Ok(PluginCommandResult::Error {
            code: ErrorCode::NotFound,
            message: format!("unknown approval {handle}"),
        });
    };
    let state = match load_state(state_path) {
        Ok(state) => state,
        Err(error) => {
            return Ok(PluginCommandResult::Error {
                code: ErrorCode::Internal,
                message: format!("approver validation unavailable: {error}"),
            });
        }
    };
    if !validate_approver(&state, approval, &invocation.sender) {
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

fn run_protocol(settings: &Settings) -> Result<(), String> {
    let approver_config = ApproverConfig {
        approver: settings.approver.clone(),
    };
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
                // 状态读取/解析失败时直接 Deny，绝不退回宿主 strict fallback 放宽权限。
                let verdict = match load_state(&settings.state_path) {
                    Ok(state) => evaluate(&state, &request),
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
                let result = match load_state(&settings.state_path) {
                    Ok(state) => PluginResult::Ok {
                        value: approval_policy(&state, &request, &approver_config),
                    },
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
                let result = match load_state(&settings.state_path) {
                    Ok(state) => PluginResult::Ok {
                        value: validate_approver(&state, &approval, &approver),
                    },
                    Err(error) => PluginResult::Err { error },
                };
                send(
                    &mut writer,
                    &PluginToHost::ValidateApproverResult { request_id, result },
                )
                .map_err(|error| format!("send validate result: {error}"))?;
            }
            HostToPlugin::CallTool { request_id, .. } => {
                send(
                    &mut writer,
                    &PluginToHost::CallToolResult {
                        request_id,
                        result: PluginResult::Err {
                            error: "official permission plugin declares no tools".into(),
                        },
                    },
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

fn parse_member_set(rest: &[String]) -> Result<RoomMember, String> {
    if rest.len() < 3 {
        return Err("usage: member set <room_id> <sender_id> <chars|-> [--admin|--no-admin] [--roles a,b] [--scopes <json>]".into());
    }
    let sender = parse_sender(&rest[0], &rest[1])?;
    let permission_chars = parse_chars(&rest[2])?;
    let mut is_system_admin = false;
    let mut roles = BTreeSet::new();
    let mut scopes = BTreeMap::new();
    let mut index = 3;
    while index < rest.len() {
        match rest[index].as_str() {
            "--admin" => {
                is_system_admin = true;
                index += 1;
            }
            "--no-admin" => {
                is_system_admin = false;
                index += 1;
            }
            "--roles" => {
                let value = rest
                    .get(index + 1)
                    .ok_or_else(|| "--roles requires a value".to_string())?;
                roles = parse_roles(value)?;
                index += 2;
            }
            "--scopes" => {
                let value = rest
                    .get(index + 1)
                    .ok_or_else(|| "--scopes requires a JSON object".to_string())?;
                scopes = parse_scopes(value)?;
                index += 2;
            }
            other => return Err(format!("unknown member set option {other}")),
        }
    }
    Ok(RoomMember {
        sender,
        roles,
        scopes,
        permission_chars,
        is_system_admin,
    })
}

fn run_cli(settings: &Settings, command: &[String]) -> Result<String, String> {
    let mut state = load_state(&settings.state_path)?;
    match command.first().map(String::as_str) {
        Some("member") => match command.get(1).map(String::as_str) {
            Some("list") => {
                if command.len() != 2 {
                    return Err("usage: member list".into());
                }
                serde_json::to_string_pretty(&state.members)
                    .map_err(|error| format!("encode members: {error}"))
            }
            Some("get") => {
                if command.len() != 4 {
                    return Err("usage: member get <room_id> <sender_id>".into());
                }
                let sender = parse_sender(&command[2], &command[3])?;
                let member = state
                    .get(&sender)
                    .ok_or_else(|| format!("member {} / {} not found", sender.room_id, sender.sender_id))?;
                serde_json::to_string_pretty(member)
                    .map_err(|error| format!("encode member: {error}"))
            }
            Some("set") => {
                let member = parse_member_set(&command[2..])?;
                let had_admins = state.admin_count() > 0;
                let sender = member.sender.clone();
                state.upsert(member);
                if had_admins && state.admin_count() == 0 {
                    return Err("refusing to remove the last system admin".into());
                }
                save_state(&settings.state_path, &state)?;
                let saved = state.get(&sender).expect("just upserted member");
                serde_json::to_string_pretty(saved)
                    .map_err(|error| format!("encode member: {error}"))
            }
            Some("remove") => {
                if command.len() != 4 {
                    return Err("usage: member remove <room_id> <sender_id>".into());
                }
                let sender = parse_sender(&command[2], &command[3])?;
                let had_admins = state.admin_count() > 0;
                let removed = state
                    .remove(&sender)
                    .ok_or_else(|| format!("member {} / {} not found", sender.room_id, sender.sender_id))?;
                if had_admins && state.admin_count() == 0 {
                    return Err("refusing to remove the last system admin".into());
                }
                save_state(&settings.state_path, &state)?;
                serde_json::to_string_pretty(&removed)
                    .map_err(|error| format!("encode member: {error}"))
            }
            _ => Err("usage: member list|get|set|remove ...".into()),
        },
        Some("role") => match command.get(1).map(String::as_str) {
            Some("list") => {
                if command.len() != 2 {
                    return Err("usage: role list".into());
                }
                serde_json::to_string_pretty(&state.role_grants)
                    .map_err(|error| format!("encode role grants: {error}"))
            }
            Some("set") => {
                if command.len() != 4 {
                    return Err("usage: role set <role> <chars|->".into());
                }
                let role = command[2].trim();
                if role.is_empty() {
                    return Err("role name must not be empty".into());
                }
                let chars = parse_chars(&command[3])?;
                state.role_grants.insert(role.to_string(), chars);
                save_state(&settings.state_path, &state)?;
                serde_json::to_string_pretty(&state.role_grants[role])
                    .map_err(|error| format!("encode role grants: {error}"))
            }
            Some("remove") => {
                if command.len() != 3 {
                    return Err("usage: role remove <role>".into());
                }
                let role = command[2].trim();
                let removed = state
                    .role_grants
                    .remove(role)
                    .ok_or_else(|| format!("role {role} not found"))?;
                save_state(&settings.state_path, &state)?;
                serde_json::to_string_pretty(&removed)
                    .map_err(|error| format!("encode role grants: {error}"))
            }
            _ => Err("usage: role list|set|remove ...".into()),
        },
        _ => Err("usage: ccb-plugin-official-permission --state <path> [--approver <room_id> <sender_id>] [member|role ...]".into()),
    }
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
