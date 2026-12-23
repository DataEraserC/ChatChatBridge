use ccb_core::bridge::Bridge;
use ccb_core::error::CoreError;
use ccb_core::repository::Repository;
use ccb_proto::error::{ContractViolation, ErrorCode};
use ccb_proto::ids::{MergedRoomId, MessageId};
use ccb_proto::message::Message;
use ccb_proto::port::{InboundEnvelope, IngestOutcome};
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::Arc;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedCommand {
    pub name: String,
    pub raw_args: String,
}

/// 指令匹配只看 canonical `Message.content["text"]`，且只在入站时匹配一次。
pub fn parse_command(content: &Value) -> Option<ParsedCommand> {
    let text = content.get("text")?.as_str()?;
    let rest = text.strip_prefix('/')?;
    let mut parts = rest.splitn(2, char::is_whitespace);
    let name = parts.next()?;
    if name.is_empty() {
        return None;
    }
    let raw_args = parts.next().unwrap_or("").trim().to_string();
    Some(ParsedCommand {
        name: name.to_string(),
        raw_args,
    })
}

#[derive(Debug, Clone, PartialEq)]
pub struct CommandReply {
    pub speaker: String,
    pub content: Value,
}

pub struct CommandContext<'a> {
    pub message: &'a Message,
    pub command: &'a ParsedCommand,
    pub source_merged_room_ids: &'a [MergedRoomId],
}

pub trait CommandHandler: Send + Sync {
    fn handle(&self, ctx: &CommandContext<'_>) -> Result<CommandReply, CoreError>;

    /// Remote plugin commands may block on subprocess I/O. The gateway runs
    /// them asynchronously when this returns true.
    fn deferred(&self) -> bool {
        false
    }
}

pub struct CommandFn<F>(pub F);

impl<F> CommandHandler for CommandFn<F>
where
    F: Fn(&CommandContext<'_>) -> Result<CommandReply, CoreError> + Send + Sync + 'static,
{
    fn handle(&self, ctx: &CommandContext<'_>) -> Result<CommandReply, CoreError> {
        (self.0)(ctx)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum CommandExecution {
    Replied {
        command: String,
        reply: CommandReply,
    },
    Failed {
        command: String,
        error: CoreError,
    },
    Deferred {
        command: String,
    },
}

#[derive(Debug, PartialEq)]
pub enum CommandOutcome {
    Replied {
        command: String,
        message_id: MessageId,
    },
    Failed {
        command: String,
        error: CoreError,
    },
    Deferred {
        command: String,
        message_id: MessageId,
    },
}

#[derive(Debug, PartialEq)]
pub struct CommandIngest {
    pub ingest: IngestOutcome,
    pub command: Option<CommandOutcome>,
}

/// 插件注册的指令拦截器目录。
#[derive(Default, Clone)]
pub struct CommandEngine {
    handlers: BTreeMap<String, Arc<dyn CommandHandler>>,
}

impl CommandEngine {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(
        &mut self,
        name: impl Into<String>,
        handler: Box<dyn CommandHandler>,
    ) -> Result<(), ContractViolation> {
        let name = name.into();
        if name.is_empty() || name.contains('/') || name.chars().any(char::is_whitespace) {
            return Err(ContractViolation(format!(
                "invalid command name {name:?}: must be a single non-empty token without '/'"
            )));
        }
        if self.handlers.contains_key(&name) {
            return Err(ContractViolation(format!(
                "duplicate command interceptor: {name}"
            )));
        }
        self.handlers.insert(name, Arc::from(handler));
        Ok(())
    }

    pub fn has(&self, name: &str) -> bool {
        self.handlers.contains_key(name)
    }

    /// 对 canonical 消息匹配一次指令；没有匹配返回 `None`。
    pub fn execute(&self, message: &Message) -> Option<CommandExecution> {
        self.execute_with_merged(message, &[])
    }

    /// 对 canonical 消息匹配一次指令，并附带宿主解析的当前房间所属 merged room。
    pub fn execute_with_merged(
        &self,
        message: &Message,
        source_merged_room_ids: &[MergedRoomId],
    ) -> Option<CommandExecution> {
        let command = parse_command(&message.content)?;
        let handler = self.handlers.get(&command.name)?;
        if handler.deferred() {
            return Some(CommandExecution::Deferred {
                command: command.name,
            });
        }
        self.run_handler(handler.as_ref(), message, &command, source_merged_room_ids)
    }

    /// Execute a previously deferred command, bypassing the deferred gate.
    pub fn execute_deferred_with_merged(
        &self,
        message: &Message,
        source_merged_room_ids: &[MergedRoomId],
    ) -> Option<CommandExecution> {
        let command = parse_command(&message.content)?;
        let handler = self.handlers.get(&command.name)?;
        self.run_handler(handler.as_ref(), message, &command, source_merged_room_ids)
    }

    fn run_handler(
        &self,
        handler: &dyn CommandHandler,
        message: &Message,
        command: &ParsedCommand,
        source_merged_room_ids: &[MergedRoomId],
    ) -> Option<CommandExecution> {
        let ctx = CommandContext {
            message,
            command,
            source_merged_room_ids,
        };
        Some(match handler.handle(&ctx) {
            Ok(reply) => CommandExecution::Replied {
                command: command.name.clone(),
                reply,
            },
            Err(error) => CommandExecution::Failed {
                command: command.name.clone(),
                error,
            },
        })
    }
}

/// 对已入库的 canonical 消息匹配一次指令；匹配到则把回复作为公开消息投递到原广播域（含源房间）。
/// 入站消息和 Agent 通过 `ccb:send` 等生成的指令消息共用此路径。
pub fn execute_command_for_message<R: Repository>(
    bridge: &mut Bridge<R>,
    engine: &CommandEngine,
    message: &Message,
) -> Result<Option<CommandOutcome>, CoreError> {
    let source_merged_room_ids: Vec<MergedRoomId> = bridge
        .repository()
        .memberships_for_room(&message.origin_room_id)
        .into_iter()
        .collect();
    let Some(execution) = engine.execute_with_merged(message, &source_merged_room_ids) else {
        return Ok(None);
    };
    let command = match execution {
        CommandExecution::Replied { command, reply } => {
            ccb_proto::content::parse_content(&reply.content).map_err(|message| {
                CoreError::new(
                    ErrorCode::InvalidArgument,
                    format!("invalid command reply content: {message}"),
                )
            })?;
            let reply_id = bridge.publish_reply(
                &message.origin_room_id,
                reply.speaker,
                reply.content,
                Some(message.id.clone()),
            )?;
            CommandOutcome::Replied {
                command,
                message_id: reply_id,
            }
        }
        CommandExecution::Failed { command, error } => CommandOutcome::Failed { command, error },
        CommandExecution::Deferred { command } => CommandOutcome::Deferred {
            command,
            message_id: message.id.clone(),
        },
    };
    Ok(Some(command))
}

/// 入站管线：消息照常入库/广播（指令消息不吞），Accepted 后按 canonical 内容
/// 匹配一次指令；有回复则作为公开 Message 投递到原广播域（含源房间）。
pub fn ingest_with_commands<R: Repository>(
    bridge: &mut Bridge<R>,
    engine: &CommandEngine,
    envelope: InboundEnvelope,
) -> Result<CommandIngest, CoreError> {
    let ingest = bridge.ingest(envelope)?;
    let message_id = match &ingest {
        IngestOutcome::Accepted { message_id } => message_id.clone(),
        _ => {
            return Ok(CommandIngest {
                ingest,
                command: None,
            });
        }
    };

    let message = bridge
        .repository()
        .get_message(&message_id)
        .ok_or_else(|| CoreError::new(ErrorCode::NotFound, "ingested message missing"))?;
    let command = execute_command_for_message(bridge, engine, &message)?;
    Ok(CommandIngest { ingest, command })
}
