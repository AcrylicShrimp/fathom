use std::time::Instant;

use chrono::DateTime;
use fathom_capability_domain::{
    ActionFuture, CapabilityActionDefinition, CapabilityActionKey, CapabilityActionResult,
    CapabilityDomain, CapabilityDomainContext, CapabilityDomainSpec,
};
use fathom_protocol::{
    ActorId, Execution, ExecutionId, ExecutionStatus, RoomEvent, RoomEventKind, RoomId,
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{invalid_args, map_app_error, parse_args};
use crate::control::ControlPlane;
use crate::util::{truncate_utf8_head_tail, truncate_utf8_preview};

pub const HISTORY_CAPABILITY_DOMAIN_ID: &str = "history";

const HISTORY_SEARCH_MESSAGES_KEY: CapabilityActionKey = CapabilityActionKey(0);
const HISTORY_READ_EVENTS_KEY: CapabilityActionKey = CapabilityActionKey(1);
const HISTORY_LIST_EXECUTIONS_KEY: CapabilityActionKey = CapabilityActionKey(2);
const HISTORY_GET_EXECUTION_KEY: CapabilityActionKey = CapabilityActionKey(3);
const HISTORY_READ_EXECUTION_KEY: CapabilityActionKey = CapabilityActionKey(4);

const PREVIEW_HEAD_BYTES: usize = 4_096;
const PREVIEW_TAIL_BYTES: usize = 2_048;
const MESSAGE_HIT_PREVIEW_BYTES: usize = 512;
const DEFAULT_SLICE_LIMIT: usize = 8_192;
pub const MAX_SLICE_LIMIT: usize = 11_776;
const DEFAULT_SEARCH_LIMIT: usize = 20;
const MAX_SEARCH_LIMIT: usize = 100;
const DEFAULT_READ_BEFORE: u64 = 5;
const MAX_READ_BEFORE: u64 = 50;
const DEFAULT_READ_AFTER: u64 = 10;
const MAX_READ_AFTER: u64 = 100;
const DEFAULT_EVENTS_LIMIT: usize = 30;
const MAX_EVENTS_LIMIT: usize = 100;
const DEFAULT_EXEC_LIST_LIMIT: usize = 50;
const MAX_EXEC_LIST_LIMIT: usize = 200;

pub struct HistoryDomain {
    control: ControlPlane,
}

impl HistoryDomain {
    pub fn new(control: ControlPlane) -> Self {
        Self { control }
    }
}

impl CapabilityDomain for HistoryDomain {
    fn spec(&self) -> CapabilityDomainSpec {
        CapabilityDomainSpec {
            id: HISTORY_CAPABILITY_DOMAIN_ID,
            name: "History",
            description: "Room-scoped full-text search over compacted message history, sequential event window inspection, execution logs, and paged execution payloads.",
            schema_version: 1,
        }
    }

    fn actions(&self) -> Vec<CapabilityActionDefinition> {
        vec![
            CapabilityActionDefinition {
                key: HISTORY_SEARCH_MESSAGES_KEY,
                action_name: "search_messages",
                description: "Full-text search (FTS5) past room messages including compacted history, optionally filtered by actor_id or seq bounds.",
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "query": { "type": "string" },
                        "actor_id": { "type": "string" },
                        "after_seq": { "type": "integer", "minimum": 0 },
                        "before_seq": { "type": "integer", "minimum": 1 },
                        "limit": { "type": "integer", "minimum": 1, "maximum": 100 }
                    },
                    "required": ["query"],
                    "additionalProperties": false
                }),
            },
            CapabilityActionDefinition {
                key: HISTORY_READ_EVENTS_KEY,
                action_name: "read_events",
                description: "Read verbatim room events (messages, structural updates, execution refs) around a target `seq` or sequentially after `after_seq`.",
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "around_seq": { "type": "integer", "minimum": 1 },
                        "before": { "type": "integer", "minimum": 0, "maximum": 50 },
                        "after": { "type": "integer", "minimum": 0, "maximum": 100 },
                        "after_seq": { "type": "integer", "minimum": 0 },
                        "limit": { "type": "integer", "minimum": 1, "maximum": 100 }
                    },
                    "required": [],
                    "additionalProperties": false
                }),
            },
            CapabilityActionDefinition {
                key: HISTORY_LIST_EXECUTIONS_KEY,
                action_name: "list_executions",
                description: "List recent tool executions inside the current room, optionally filtered by status, agent_id, or action_id.",
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "status": {
                            "type": "string",
                            "enum": ["pending", "running", "succeeded", "failed", "canceled"]
                        },
                        "agent_id": { "type": "string" },
                        "action_id": { "type": "string" },
                        "limit": { "type": "integer", "minimum": 1, "maximum": 200 }
                    },
                    "required": [],
                    "additionalProperties": false
                }),
            },
            CapabilityActionDefinition {
                key: HISTORY_GET_EXECUTION_KEY,
                action_name: "get_execution",
                description: "Inspect one execution in the current room, returning status and bounded head/tail input and result previews with total byte counts.",
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "execution_id": { "type": "string" }
                    },
                    "required": ["execution_id"],
                    "additionalProperties": false
                }),
            },
            CapabilityActionDefinition {
                key: HISTORY_READ_EXECUTION_KEY,
                action_name: "read_execution",
                description: "Read a paged UTF-8 slice of an execution's `result` (default) or `input` payload in the current room (limit defaults to 8192, max 11776).",
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "execution_id": { "type": "string" },
                        "stream": {
                            "type": "string",
                            "enum": ["result", "input"],
                            "default": "result"
                        },
                        "offset": { "type": "integer", "minimum": 0 },
                        "limit": { "type": "integer", "minimum": 1, "maximum": 11776 }
                    },
                    "required": ["execution_id"],
                    "additionalProperties": false
                }),
            },
        ]
    }

    fn execute<'a>(
        &'a self,
        context: CapabilityDomainContext,
        action_key: CapabilityActionKey,
        args: Value,
    ) -> ActionFuture<'a> {
        Box::pin(async move {
            let room_id = RoomId::new(context.room_id);
            let actor_id = ActorId::new(context.actor_id);
            let started = Instant::now();
            let outcome = match action_key {
                HISTORY_SEARCH_MESSAGES_KEY => self.search_messages(&room_id, &actor_id, args),
                HISTORY_READ_EVENTS_KEY => self.read_events(&room_id, &actor_id, args),
                HISTORY_LIST_EXECUTIONS_KEY => self.list_executions(&room_id, &actor_id, args),
                HISTORY_GET_EXECUTION_KEY => self.get_execution(&room_id, &actor_id, args),
                HISTORY_READ_EXECUTION_KEY => self.read_execution(&room_id, &actor_id, args),
                other => Err(CapabilityActionResult::runtime_error(
                    "unknown_action_key",
                    format!("history domain does not recognize action key {}", other.0),
                    None,
                    0,
                )),
            };

            let elapsed = started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
            match outcome {
                Ok(output) => CapabilityActionResult::success(output, elapsed),
                Err(mut err) => {
                    err.execution_time_ms = elapsed;
                    err
                }
            }
        })
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchMessagesArgs {
    query: String,
    actor_id: Option<String>,
    after_seq: Option<u64>,
    before_seq: Option<u64>,
    limit: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadEventsArgs {
    around_seq: Option<u64>,
    before: Option<u64>,
    after: Option<u64>,
    after_seq: Option<u64>,
    limit: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ListExecutionsArgs {
    status: Option<String>,
    agent_id: Option<String>,
    action_id: Option<String>,
    limit: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GetExecutionArgs {
    execution_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadExecutionArgs {
    execution_id: String,
    stream: Option<String>,
    offset: Option<u64>,
    limit: Option<u64>,
}

impl HistoryDomain {
    fn search_messages(
        &self,
        room_id: &RoomId,
        actor_id: &ActorId,
        args: Value,
    ) -> Result<String, CapabilityActionResult> {
        let args: SearchMessagesArgs = parse_args("history__search_messages", args)?;
        let query = args.query.trim();
        if query.is_empty() {
            return Err(invalid_args(
                "`history__search_messages.query` must not be empty",
            ));
        }
        let actor_filter = args
            .actor_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ActorId::new);
        let limit = clamp_limit(
            args.limit,
            DEFAULT_SEARCH_LIMIT,
            MAX_SEARCH_LIMIT,
            "`history__search_messages.limit`",
        )?;

        let hits = self
            .control
            .search_room_messages(
                actor_id,
                room_id,
                query,
                actor_filter.as_ref(),
                args.after_seq,
                args.before_seq,
                limit,
            )
            .map_err(map_app_error)?;

        let mut out = format!("message_hits ({}):", hits.len());
        if hits.is_empty() {
            out.push_str("\n(none)");
            return Ok(out);
        }
        for hit in &hits {
            let preview = truncate_utf8_preview(&hit.content, MESSAGE_HIT_PREVIEW_BYTES);
            out.push_str(&format!(
                "\n- [seq={} ts={}] from={}: {}",
                hit.seq,
                format_utc_ts(hit.created_at_unix_ms),
                hit.actor_id,
                preview
            ));
        }
        out.push_str("\n(expand surrounding context with history__read_events(around_seq=<seq>))");
        Ok(out)
    }

    fn read_events(
        &self,
        room_id: &RoomId,
        actor_id: &ActorId,
        args: Value,
    ) -> Result<String, CapabilityActionResult> {
        let args: ReadEventsArgs = parse_args("history__read_events", args)?;
        if args.around_seq.is_some() && args.after_seq.is_some() {
            return Err(invalid_args(
                "`history__read_events` accepts either `around_seq` or `after_seq`, not both",
            ));
        }

        let events = if let Some(target_seq) = args.around_seq {
            if target_seq == 0 {
                return Err(invalid_args("`around_seq` must be >= 1"));
            }
            let before = args
                .before
                .unwrap_or(DEFAULT_READ_BEFORE)
                .min(MAX_READ_BEFORE);
            let after = args.after.unwrap_or(DEFAULT_READ_AFTER).min(MAX_READ_AFTER);
            let from_seq = target_seq.saturating_sub(before).max(1);
            let to_seq = target_seq.saturating_add(after);
            let max_count = usize::try_from(before.saturating_add(after).saturating_add(1))
                .unwrap_or(151)
                .clamp(1, 151);
            self.control
                .list_room_events_range(actor_id, room_id, from_seq, Some(to_seq), max_count)
                .map_err(map_app_error)?
        } else {
            let limit = clamp_limit(
                args.limit,
                DEFAULT_EVENTS_LIMIT,
                MAX_EVENTS_LIMIT,
                "`history__read_events.limit`",
            )?;
            self.control
                .list_room_events(actor_id, room_id, args.after_seq.unwrap_or(0), limit)
                .map_err(map_app_error)?
        };

        let rendered: Vec<String> = events.iter().filter_map(render_history_event).collect();
        let mut out = format!("room_events ({}):", rendered.len());
        if rendered.is_empty() {
            out.push_str("\n(none)");
            return Ok(out);
        }
        for line in rendered {
            out.push('\n');
            out.push_str(&line);
        }
        Ok(out)
    }

    fn list_executions(
        &self,
        room_id: &RoomId,
        actor_id: &ActorId,
        args: Value,
    ) -> Result<String, CapabilityActionResult> {
        let args: ListExecutionsArgs = parse_args("history__list_executions", args)?;
        let status_filter = match args.status.as_deref() {
            Some(raw) => Some(parse_status(raw)?),
            None => None,
        };
        let limit = clamp_limit(
            args.limit,
            DEFAULT_EXEC_LIST_LIMIT,
            MAX_EXEC_LIST_LIMIT,
            "`history__list_executions.limit`",
        )?;

        let all = self
            .control
            .list_executions(actor_id, Some(room_id))
            .map_err(map_app_error)?;

        let items: Vec<Execution> = all
            .into_iter()
            .rev()
            .filter(|exec| status_filter.is_none_or(|status| exec.status == status))
            .filter(|exec| {
                args.agent_id
                    .as_deref()
                    .is_none_or(|agent| exec.agent_id.as_str() == agent.trim())
            })
            .filter(|exec| {
                args.action_id
                    .as_deref()
                    .is_none_or(|action| exec.action_id == action.trim())
            })
            .take(limit)
            .collect();

        let mut out = format!("executions ({}):", items.len());
        if items.is_empty() {
            out.push_str("\n(none)");
            return Ok(out);
        }
        for exec in items {
            let payload_len = exec.result_payload.as_ref().map_or(0, String::len);
            out.push_str(&format!(
                "\n- {} | agent={} | action={} | status={} | result_bytes={} | msg={:?}",
                exec.id,
                exec.agent_id,
                exec.action_id,
                exec.status.as_str(),
                payload_len,
                exec.result_message
            ));
        }
        Ok(out)
    }

    fn get_execution(
        &self,
        room_id: &RoomId,
        actor_id: &ActorId,
        args: Value,
    ) -> Result<String, CapabilityActionResult> {
        let args: GetExecutionArgs = parse_args("history__get_execution", args)?;
        let exec = self.load_room_execution(room_id, actor_id, &args.execution_id)?;

        let mut out = format!(
            "execution_id: {} | room: {} | agent: {} | by: {} | action: {} | status: {}\n\
             result_message: {}\n\
             created_at: {} | updated_at: {}",
            exec.id,
            exec.room_id,
            exec.agent_id,
            exec.initiated_by_actor_id,
            exec.action_id,
            exec.status.as_str(),
            exec.result_message,
            format_utc_ts(exec.created_at_unix_ms),
            format_utc_ts(exec.updated_at_unix_ms),
        );

        let (input_preview, input_trunc) = format_preview(&exec.input_json);
        out.push_str(&format!(
            "\ninput (total_bytes={}, truncated={input_trunc}):\n{input_preview}",
            exec.input_json.len()
        ));
        if input_trunc {
            out.push_str(&format!(
                "\n(inspect full input with history__read_execution(execution_id=\"{}\", stream=\"input\", offset=0, limit={DEFAULT_SLICE_LIMIT}))",
                exec.id
            ));
        }

        if let Some(payload) = &exec.result_payload {
            let (res_preview, res_trunc) = format_preview(payload);
            out.push_str(&format!(
                "\nresult (total_bytes={}, truncated={res_trunc}):\n{res_preview}",
                payload.len()
            ));
            if res_trunc {
                out.push_str(&format!(
                    "\n(inspect full result with history__read_execution(execution_id=\"{}\", stream=\"result\", offset=0, limit={DEFAULT_SLICE_LIMIT}))",
                    exec.id
                ));
            }
        } else {
            out.push_str("\nresult: (none yet)");
        }

        Ok(out)
    }

    fn read_execution(
        &self,
        room_id: &RoomId,
        actor_id: &ActorId,
        args: Value,
    ) -> Result<String, CapabilityActionResult> {
        let args: ReadExecutionArgs = parse_args("history__read_execution", args)?;
        let stream_name = args.stream.as_deref().map(str::trim).unwrap_or("result");
        let is_input = match stream_name {
            "result" => false,
            "input" => true,
            other => {
                return Err(invalid_args(format!(
                    "invalid `stream` `{other}` (expected `result` or `input`)"
                )));
            }
        };

        let exec = self.load_room_execution(room_id, actor_id, &args.execution_id)?;
        let offset = match args.offset {
            Some(v) => usize::try_from(v).map_err(|_| invalid_args("`offset` is out of range"))?,
            None => 0,
        };
        let limit = clamp_limit(args.limit, DEFAULT_SLICE_LIMIT, MAX_SLICE_LIMIT, "`limit`")?;

        let slice = if is_input {
            self.control
                .read_execution_input(actor_id, &exec.id, offset, limit)
                .map_err(map_app_error)?
        } else {
            self.control
                .read_execution_result(actor_id, &exec.id, offset, limit)
                .map_err(map_app_error)?
        };
        let end_offset = slice.offset.saturating_add(slice.content.len());
        let next_label = match slice.next_offset {
            Some(next) => next.to_string(),
            None => "end".to_string(),
        };

        Ok(format!(
            "execution_id: {} | stream: {stream_name} | bytes: {}..{end_offset}/{} | next_offset: {next_label}\n---\n{}",
            slice.execution_id, slice.offset, slice.total_bytes, slice.content
        ))
    }

    fn load_room_execution(
        &self,
        room_id: &RoomId,
        actor_id: &ActorId,
        raw_id: &str,
    ) -> Result<Execution, CapabilityActionResult> {
        let trimmed = raw_id.trim();
        if trimmed.is_empty() {
            return Err(invalid_args("`execution_id` must not be empty"));
        }
        let exec_id = ExecutionId::new(trimmed);
        let exec = self
            .control
            .get_execution(actor_id, &exec_id)
            .map_err(map_app_error)?;
        if &exec.room_id != room_id {
            return Err(CapabilityActionResult::input_error(
                "not_found",
                format!("execution `{exec_id}` does not exist in room `{room_id}`"),
                None,
                0,
            ));
        }
        Ok(exec)
    }
}

fn render_history_event(event: &RoomEvent) -> Option<String> {
    let ts = format_utc_ts(event.created_at_unix_ms);
    let prefix = format!("[seq={} ts={ts}]", event.seq);
    match &event.kind {
        RoomEventKind::MessagePosted {
            message_id,
            content,
            in_reply_to,
        } => {
            let reply_note = in_reply_to
                .as_ref()
                .map(|id| format!(" reply_to=`{id}`"))
                .unwrap_or_default();
            Some(format!(
                "{prefix} message id=`{message_id}` from=`{}`{reply_note}: {content}",
                event.actor_id
            ))
        }
        RoomEventKind::ParticipantAdded { target_actor_id } => Some(format!(
            "{prefix} participant_added actor=`{target_actor_id}` by=`{}`",
            event.actor_id
        )),
        RoomEventKind::ParticipantRemoved { target_actor_id } => Some(format!(
            "{prefix} participant_removed actor=`{target_actor_id}` by=`{}`",
            event.actor_id
        )),
        RoomEventKind::WorkspaceAttached {
            workspace_id,
            alias,
        } => Some(format!(
            "{prefix} workspace_attached alias=`{alias}` workspace_id=`{workspace_id}`"
        )),
        RoomEventKind::WorkspaceDetached {
            workspace_id,
            alias,
        } => Some(format!(
            "{prefix} workspace_detached alias=`{alias}` workspace_id=`{workspace_id}`"
        )),
        RoomEventKind::RoomMetadataUpdated {
            title,
            max_concurrent_turns,
        } => {
            let turns_label =
                max_concurrent_turns.map_or_else(|| "unlimited".to_string(), |n| n.to_string());
            Some(format!(
                "{prefix} room_metadata_updated title={title:?} max_concurrent_turns={turns_label} by=`{}`",
                event.actor_id
            ))
        }
        RoomEventKind::ExecutionStarted {
            execution_id,
            agent_id,
            action_id,
            mode,
        } => Some(format!(
            "{prefix} execution_started id=`{execution_id}` agent=`{agent_id}` action=`{action_id}` mode={mode:?}"
        )),
        RoomEventKind::ExecutionUpdated {
            execution_id,
            status,
            summary,
        } => Some(format!(
            "{prefix} execution_updated id=`{execution_id}` status={} summary={summary:?}",
            status.as_str()
        )),
        RoomEventKind::ExecutionFinished {
            execution_id,
            status,
            summary,
        } => Some(format!(
            "{prefix} execution_finished id=`{execution_id}` status={} summary={summary:?}",
            status.as_str()
        )),
        RoomEventKind::ExecutionCanceled {
            execution_id,
            canceled_by,
        } => Some(format!(
            "{prefix} execution_canceled id=`{execution_id}` canceled_by=`{canceled_by}`"
        )),
        RoomEventKind::ScheduleCreated { schedule_id } => {
            Some(format!("{prefix} schedule_created id=`{schedule_id}`"))
        }
        RoomEventKind::ScheduleUpdated { schedule_id } => {
            Some(format!("{prefix} schedule_updated id=`{schedule_id}`"))
        }
        RoomEventKind::ScheduleDeleted { schedule_id } => {
            Some(format!("{prefix} schedule_deleted id=`{schedule_id}`"))
        }
        RoomEventKind::ConfigRollback {
            rolled_back_gen_id,
            restored_gen_id,
            reason,
            ..
        } => Some(format!(
            "{prefix} config_rollback rolled_back_gen={rolled_back_gen_id} restored_gen={restored_gen_id} reason={reason:?}"
        )),
        RoomEventKind::AgentCompacted { .. } => None,
    }
}

fn format_utc_ts(unix_ms: i64) -> String {
    DateTime::from_timestamp_millis(unix_ms).map_or_else(
        || unix_ms.to_string(),
        |dt| dt.format("%Y-%m-%dT%H:%M:%SZ").to_string(),
    )
}

fn format_preview(raw: &str) -> (String, bool) {
    let preview = truncate_utf8_head_tail(raw, PREVIEW_HEAD_BYTES, PREVIEW_TAIL_BYTES);
    let truncated = preview.len() != raw.len() || preview != raw;
    (preview, truncated)
}

fn clamp_limit(
    raw: Option<u64>,
    default_limit: usize,
    max_limit: usize,
    field: &str,
) -> Result<usize, CapabilityActionResult> {
    match raw {
        Some(v) => usize::try_from(v)
            .map_err(|_| invalid_args(format!("{field} is out of range")))
            .map(|n| n.clamp(1, max_limit)),
        None => Ok(default_limit),
    }
}

fn parse_status(raw: &str) -> Result<ExecutionStatus, CapabilityActionResult> {
    match raw.trim() {
        "pending" => Ok(ExecutionStatus::Pending),
        "running" => Ok(ExecutionStatus::Running),
        "succeeded" => Ok(ExecutionStatus::Succeeded),
        "failed" => Ok(ExecutionStatus::Failed),
        "canceled" => Ok(ExecutionStatus::Canceled),
        other => Err(invalid_args(format!("invalid execution status `{other}`"))),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use fathom_capability_domain::{ActionError, CapabilityDomain, CapabilityDomainContext};
    use fathom_protocol::{
        ActorId, CommitConfigGenerationRequest, CreateActorRequest, CreateRoomRequest,
        ExecutionMode, ExecutionStatus, RoomEventKind, RoomId,
    };
    use serde_json::json;
    use tempfile::tempdir;

    use super::{
        HISTORY_GET_EXECUTION_KEY, HISTORY_READ_EVENTS_KEY, HISTORY_READ_EXECUTION_KEY,
        HISTORY_SEARCH_MESSAGES_KEY, HistoryDomain,
    };
    use crate::control::ControlPlane;

    fn ctx(room_id: &RoomId, actor_id: &ActorId) -> CapabilityDomainContext {
        CapabilityDomainContext {
            room_id: room_id.to_string(),
            actor_id: actor_id.to_string(),
            workspaces: BTreeMap::new(),
        }
    }

    #[tokio::test]
    async fn history_domain_enforces_room_isolation_and_pages_both_execution_streams() {
        let dir = tempdir().expect("tempdir");
        let (control, _) =
            ControlPlane::open(&dir.path().join("fathom.db"), "127.0.0.1:0").expect("open control");
        let admin = ActorId::new("admin");
        let room_a = control
            .create_room(
                &admin,
                CreateRoomRequest {
                    id: Some(RoomId::new("room-a")),
                    title: "A".to_string(),
                    max_concurrent_turns: None,
                },
            )
            .expect("room a");
        let room_b = control
            .create_room(
                &admin,
                CreateRoomRequest {
                    id: Some(RoomId::new("room-b")),
                    title: "B".to_string(),
                    max_concurrent_turns: None,
                },
            )
            .expect("room b");

        let exec_a = control
            .start_execution(
                &room_a.id,
                &admin,
                &admin,
                "shell__run",
                "{\"command\":\"echo INPUT_PAYLOAD_ABC\"}",
                ExecutionMode::Await,
            )
            .await
            .expect("start exec in room a");
        control
            .finish_execution(
                &exec_a.id,
                ExecutionStatus::Succeeded,
                "ok",
                Some("OUTPUT_PAYLOAD_XYZ"),
            )
            .await
            .expect("finish exec a");

        let exec_b = control
            .start_execution(
                &room_b.id,
                &admin,
                &admin,
                "shell__run",
                "{}",
                ExecutionMode::Await,
            )
            .await
            .expect("start exec in room b");

        let domain = HistoryDomain::new(control);
        let c = ctx(&room_a.id, &admin);

        let res_slice = domain
            .execute(
                c.clone(),
                HISTORY_READ_EXECUTION_KEY,
                json!({ "execution_id": exec_a.id.as_str(), "stream": "result" }),
            )
            .await
            .outcome
            .expect("read result stream")
            .output;
        assert!(res_slice.contains("OUTPUT_PAYLOAD_XYZ"));

        let in_slice = domain
            .execute(
                c.clone(),
                HISTORY_READ_EXECUTION_KEY,
                json!({ "execution_id": exec_a.id.as_str(), "stream": "input" }),
            )
            .await
            .outcome
            .expect("read input stream")
            .output;
        assert!(in_slice.contains("INPUT_PAYLOAD_ABC"));

        let cross_room = domain
            .execute(
                c,
                HISTORY_GET_EXECUTION_KEY,
                json!({ "execution_id": exec_b.id.as_str() }),
            )
            .await;
        assert!(matches!(
            &cross_room.outcome,
            Err(ActionError::InputError(e)) if e.code == "not_found"
        ));
    }

    #[tokio::test]
    async fn history_search_and_read_events_handle_numeric_seq_filters_and_around_windows() {
        let dir = tempdir().expect("tempdir");
        let (control, _) =
            ControlPlane::open(&dir.path().join("fathom.db"), "127.0.0.1:0").expect("open control");
        let admin = ActorId::new("admin");
        let alice = ActorId::new("alice");
        let snap = control.snapshot();
        control
            .create_actor(
                &admin,
                CreateActorRequest {
                    parent_gen_id: snap.gen_id,
                    reason: "add alice".to_string(),
                    id: alice.clone(),
                    display_name: "Alice".to_string(),
                    profile: String::new(),
                    debounce_ms: 0,
                    disabled: false,
                    managed_agent: None,
                },
            )
            .expect("alice");

        let room = control
            .create_room(
                &admin,
                CreateRoomRequest {
                    id: Some(RoomId::new("room-hist")),
                    title: "History".to_string(),
                    max_concurrent_turns: None,
                },
            )
            .expect("room");

        // Post 12 messages (seq 1..=12) so lexicographical "10" vs "2" bugs would fail if seq lacked INTEGER cast.
        for seq_num in 1..=12 {
            let sender = if seq_num % 2 == 0 { &alice } else { &admin };
            control
                .append_room_events(
                    sender,
                    &room.id,
                    vec![RoomEventKind::MessagePosted {
                        message_id: format!("m-{seq_num}").into(),
                        content: format!("alpha_note item number {seq_num}"),
                        in_reply_to: None,
                    }],
                )
                .await
                .expect("append msg");
        }
        // Keep clippy clean if CommitConfigGenerationRequest isn't used in this test module.
        let _ = std::marker::PhantomData::<CommitConfigGenerationRequest>;

        let domain = HistoryDomain::new(control);
        let c = ctx(&room.id, &admin);

        // Numeric after_seq=9 + actor_id="alice" -> must return seq 10 & 12 (never seq 2/4/6/8).
        let search_out = domain
            .execute(
                c.clone(),
                HISTORY_SEARCH_MESSAGES_KEY,
                json!({
                    "query": "alpha_note",
                    "actor_id": "alice",
                    "after_seq": 9,
                }),
            )
            .await
            .outcome
            .expect("search messages")
            .output;
        assert!(search_out.contains("seq=10"));
        assert!(search_out.contains("seq=12"));
        assert!(!search_out.contains("seq=2 "));
        assert!(!search_out.contains("seq=8 "));

        // Numeric before_seq=4 -> only seq 1..=3.
        let before_out = domain
            .execute(
                c.clone(),
                HISTORY_SEARCH_MESSAGES_KEY,
                json!({
                    "query": "alpha_note",
                    "before_seq": 4,
                }),
            )
            .await
            .outcome
            .expect("before search")
            .output;
        assert!(before_out.contains("seq=1 "));
        assert!(before_out.contains("seq=2 "));
        assert!(before_out.contains("seq=3 "));
        assert!(!before_out.contains("seq=10"));

        // around_seq=6, before=1, after=1 -> seq 5, 6, 7.
        let window = domain
            .execute(
                c.clone(),
                HISTORY_READ_EVENTS_KEY,
                json!({ "around_seq": 6, "before": 1, "after": 1 }),
            )
            .await
            .outcome
            .expect("read around_seq")
            .output;
        assert!(window.contains("seq=5 "));
        assert!(window.contains("seq=6 "));
        assert!(window.contains("seq=7 "));
        assert!(!window.contains("seq=4 "));
        assert!(!window.contains("seq=8 "));

        // after_seq=10, limit=2 -> seq 11, 12.
        let tail = domain
            .execute(
                c,
                HISTORY_READ_EVENTS_KEY,
                json!({ "after_seq": 10, "limit": 2 }),
            )
            .await
            .outcome
            .expect("read after_seq")
            .output;
        assert!(tail.contains("seq=11 "));
        assert!(tail.contains("seq=12 "));
        assert!(!tail.contains("seq=10 "));
    }
}
