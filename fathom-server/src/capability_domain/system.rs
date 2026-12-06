use std::time::Instant;

use fathom_capability_domain::{
    ActionFuture, CapabilityActionDefinition, CapabilityActionKey, CapabilityActionResult,
    CapabilityDomain, CapabilityDomainContext, CapabilityDomainSpec,
};
use fathom_protocol::{ActorId, Execution, ExecutionId, ExecutionStatus, RoomId};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::control::ControlPlane;
use crate::error::AppError;
use crate::util::truncate_utf8_head_tail;

pub const SYSTEM_CAPABILITY_DOMAIN_ID: &str = "system";

const SYSTEM_LIST_EXECUTIONS_KEY: CapabilityActionKey = CapabilityActionKey(0);
const SYSTEM_GET_EXECUTION_KEY: CapabilityActionKey = CapabilityActionKey(1);
const SYSTEM_READ_EXECUTION_INPUT_KEY: CapabilityActionKey = CapabilityActionKey(2);
const SYSTEM_READ_EXECUTION_RESULT_KEY: CapabilityActionKey = CapabilityActionKey(3);
const SYSTEM_GET_TIME_KEY: CapabilityActionKey = CapabilityActionKey(4);

const PREVIEW_HEAD_BYTES: usize = 4_096;
const PREVIEW_TAIL_BYTES: usize = 2_048;
const DEFAULT_SLICE_LIMIT: usize = 8_192;
pub const MAX_SLICE_LIMIT: usize = 11_776;
const DEFAULT_LIST_LIMIT: usize = 50;
const MAX_LIST_LIMIT: usize = 200;

pub struct SystemDomain {
    control: ControlPlane,
}

impl SystemDomain {
    pub fn new(control: ControlPlane) -> Self {
        Self { control }
    }
}

impl CapabilityDomain for SystemDomain {
    fn spec(&self) -> CapabilityDomainSpec {
        CapabilityDomainSpec {
            id: SYSTEM_CAPABILITY_DOMAIN_ID,
            name: "System",
            description: "Room-scoped runtime inspection tools for executions (including peers), paged input/result reads, and server clock.",
            schema_version: 3,
        }
    }

    fn actions(&self) -> Vec<CapabilityActionDefinition> {
        vec![
            CapabilityActionDefinition {
                key: SYSTEM_LIST_EXECUTIONS_KEY,
                action_name: "list_executions",
                description: "List recent executions inside the current room, optionally filtered by status, agent_id, or action_id.",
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
                key: SYSTEM_GET_EXECUTION_KEY,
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
                key: SYSTEM_READ_EXECUTION_INPUT_KEY,
                action_name: "read_execution_input",
                description: "Read a paged UTF-8 slice of an execution's input payload inside the current room (limit defaults to 8192, max 11776).",
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "execution_id": { "type": "string" },
                        "offset": { "type": "integer", "minimum": 0 },
                        "limit": { "type": "integer", "minimum": 1, "maximum": 11776 }
                    },
                    "required": ["execution_id"],
                    "additionalProperties": false
                }),
            },
            CapabilityActionDefinition {
                key: SYSTEM_READ_EXECUTION_RESULT_KEY,
                action_name: "read_execution_result",
                description: "Read a paged UTF-8 slice of an execution's result payload inside the current room (limit defaults to 8192, max 11776).",
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "execution_id": { "type": "string" },
                        "offset": { "type": "integer", "minimum": 0 },
                        "limit": { "type": "integer", "minimum": 1, "maximum": 11776 }
                    },
                    "required": ["execution_id"],
                    "additionalProperties": false
                }),
            },
            CapabilityActionDefinition {
                key: SYSTEM_GET_TIME_KEY,
                action_name: "get_time",
                description: "Return the current server wall-clock time in RFC 3339 UTC and Unix milliseconds.",
                input_schema: json!({
                    "type": "object",
                    "properties": {},
                    "required": [],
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
                SYSTEM_LIST_EXECUTIONS_KEY => self.list_executions(&room_id, &actor_id, args),
                SYSTEM_GET_EXECUTION_KEY => self.get_execution(&room_id, &actor_id, args),
                SYSTEM_READ_EXECUTION_INPUT_KEY => {
                    self.read_execution_payload(&room_id, &actor_id, args, true)
                }
                SYSTEM_READ_EXECUTION_RESULT_KEY => {
                    self.read_execution_payload(&room_id, &actor_id, args, false)
                }
                SYSTEM_GET_TIME_KEY => get_time(args),
                other => Err(CapabilityActionResult::runtime_error(
                    "unknown_action_key",
                    format!("system domain does not recognize action key {}", other.0),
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
struct ReadExecutionPayloadArgs {
    execution_id: String,
    offset: Option<u64>,
    limit: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GetTimeArgs {}

impl SystemDomain {
    fn list_executions(
        &self,
        room_id: &RoomId,
        actor_id: &ActorId,
        args: Value,
    ) -> Result<String, CapabilityActionResult> {
        let args: ListExecutionsArgs = parse_args("system__list_executions", args)?;
        let status_filter = match args.status.as_deref() {
            Some(raw) => Some(parse_status(raw)?),
            None => None,
        };
        let limit = match args.limit {
            Some(raw) => usize::try_from(raw)
                .map_err(|_| invalid_args("`system__list_executions.limit` is out of range"))?
                .clamp(1, MAX_LIST_LIMIT),
            None => DEFAULT_LIST_LIMIT,
        };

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
        let args: GetExecutionArgs = parse_args("system__get_execution", args)?;
        let exec = self.load_room_execution(room_id, actor_id, &args.execution_id)?;

        let mut out = format!(
            "execution_id: {} | room: {} | agent: {} | by: {} | action: {} | status: {}\n\
             result_message: {}\n\
             created_at_unix_ms: {} | updated_at_unix_ms: {}",
            exec.id,
            exec.room_id,
            exec.agent_id,
            exec.initiated_by_actor_id,
            exec.action_id,
            exec.status.as_str(),
            exec.result_message,
            exec.created_at_unix_ms,
            exec.updated_at_unix_ms,
        );

        let (input_preview, input_trunc) = format_preview(&exec.input_json);
        out.push_str(&format!(
            "\ninput (total_bytes={}, truncated={input_trunc}):\n{input_preview}",
            exec.input_json.len()
        ));
        if input_trunc {
            out.push_str(&format!(
                "\n(inspect full input with system__read_execution_input(execution_id=\"{}\", offset=0, limit={DEFAULT_SLICE_LIMIT}))",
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
                    "\n(inspect full result with system__read_execution_result(execution_id=\"{}\", offset=0, limit={DEFAULT_SLICE_LIMIT}))",
                    exec.id
                ));
            }
        } else {
            out.push_str("\nresult: (none yet)");
        }

        Ok(out)
    }

    fn read_execution_payload(
        &self,
        room_id: &RoomId,
        actor_id: &ActorId,
        args: Value,
        is_input: bool,
    ) -> Result<String, CapabilityActionResult> {
        let action_name = if is_input {
            "system__read_execution_input"
        } else {
            "system__read_execution_result"
        };
        let args: ReadExecutionPayloadArgs = parse_args(action_name, args)?;
        let exec = self.load_room_execution(room_id, actor_id, &args.execution_id)?;
        let offset = match args.offset {
            Some(v) => usize::try_from(v).map_err(|_| invalid_args("`offset` is out of range"))?,
            None => 0,
        };
        let limit = match args.limit {
            Some(v) => usize::try_from(v)
                .map_err(|_| invalid_args("`limit` is out of range"))?
                .clamp(1, MAX_SLICE_LIMIT),
            None => DEFAULT_SLICE_LIMIT,
        };

        let slice = if is_input {
            self.control
                .read_execution_input(actor_id, &exec.id, offset, limit)
                .map_err(map_app_error)?
        } else {
            self.control
                .read_execution_result(actor_id, &exec.id, offset, limit)
                .map_err(map_app_error)?
        };
        let stream_name = if is_input { "input" } else { "result" };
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

fn get_time(args: Value) -> Result<String, CapabilityActionResult> {
    let _: GetTimeArgs = parse_args("system__get_time", args)?;
    let now = chrono::Utc::now();
    Ok(format!(
        "rfc3339_utc: {}\nunix_ms: {}",
        now.to_rfc3339(),
        now.timestamp_millis()
    ))
}

fn format_preview(raw: &str) -> (String, bool) {
    let preview = truncate_utf8_head_tail(raw, PREVIEW_HEAD_BYTES, PREVIEW_TAIL_BYTES);
    let truncated = preview.len() != raw.len() || preview != raw;
    (preview, truncated)
}

fn parse_args<T: for<'de> Deserialize<'de>>(
    action_id: &str,
    args: Value,
) -> Result<T, CapabilityActionResult> {
    serde_json::from_value(args)
        .map_err(|error| invalid_args(format!("failed to parse args for `{action_id}`: {error}")))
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

fn invalid_args(msg: impl Into<String>) -> CapabilityActionResult {
    CapabilityActionResult::input_error("invalid_args", msg, None, 0)
}

fn map_app_error(err: AppError) -> CapabilityActionResult {
    match err {
        AppError::BadRequest(msg) => {
            CapabilityActionResult::input_error("invalid_args", msg, None, 0)
        }
        AppError::NotFound(msg) => CapabilityActionResult::input_error("not_found", msg, None, 0),
        AppError::Forbidden(msg) | AppError::Unauthorized(msg) => {
            CapabilityActionResult::runtime_error("forbidden", msg, None, 0)
        }
        AppError::Conflict { message, .. } => {
            CapabilityActionResult::runtime_error("conflict", message, None, 0)
        }
        AppError::Internal(msg) => CapabilityActionResult::runtime_error("internal", msg, None, 0),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use fathom_capability_domain::{ActionError, CapabilityDomain, CapabilityDomainContext};
    use fathom_protocol::{ActorId, CreateRoomRequest, ExecutionMode, RoomId};
    use serde_json::json;
    use tempfile::tempdir;

    use super::{SYSTEM_GET_EXECUTION_KEY, SYSTEM_GET_TIME_KEY, SystemDomain};
    use crate::control::ControlPlane;

    #[tokio::test]
    async fn system_domain_enforces_room_isolation_and_returns_time() {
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
                },
            )
            .expect("room a");
        let room_b = control
            .create_room(
                &admin,
                CreateRoomRequest {
                    id: Some(RoomId::new("room-b")),
                    title: "B".to_string(),
                },
            )
            .expect("room b");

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

        let domain = SystemDomain::new(control);
        let ctx = CapabilityDomainContext {
            room_id: room_a.id.to_string(),
            actor_id: admin.to_string(),
            workspaces: BTreeMap::new(),
        };

        let time_res = domain
            .execute(ctx.clone(), SYSTEM_GET_TIME_KEY, json!({}))
            .await;
        assert!(
            time_res
                .outcome
                .expect("get_time succeeds")
                .output
                .contains("rfc3339_utc:")
        );

        let cross_room = domain
            .execute(
                ctx,
                SYSTEM_GET_EXECUTION_KEY,
                json!({ "execution_id": exec_b.id.as_str() }),
            )
            .await;
        assert!(matches!(
            &cross_room.outcome,
            Err(ActionError::InputError(e)) if e.code == "not_found"
        ));
    }
}
