use serde_json::Value;
use tokio::sync::broadcast;

use crate::history;
use crate::runtime::Runtime;
use crate::session::diagnostics::{execution_to_json, trigger_to_json};
use crate::session::state::SessionState;
use crate::util::now_unix_ms;
use fathom_protocol::pb;
use fathom_protocol::{execution_status_label, execution_update_phase_label};

use super::events::{emit_event, emit_execution_update_event, enqueue_trigger};

pub(super) enum SessionRecord {
    TurnStarted {
        turn_id: u64,
        turn_triggers: Vec<pb::Trigger>,
    },
    TriggerConsumed {
        trigger: pb::Trigger,
    },
    ProfileRefreshed {
        scope: i32,
        refreshed_user_ids: Vec<String>,
        agent_spec_version: u64,
    },
    SystemNotice {
        level: pb::SystemNoticeLevel,
        code: String,
        message: String,
    },
    AssistantOutput {
        content: String,
        stream_id: String,
    },
    TurnFailure {
        turn_id: u64,
        reason_code: String,
        message: String,
    },
    InvocationStarted {
        turn_id: u64,
        invocation_seq: u64,
        context_path: String,
    },
    InvocationFinished {
        turn_id: u64,
        invocation_seq: u64,
        failed: bool,
        failure_code: String,
        failure_message: String,
        action_call_count: usize,
        assistant_outputs: Vec<String>,
        diagnostics: Vec<String>,
        stream_notes: Vec<Value>,
        action_dispatches: Vec<Value>,
    },
    TurnEnded {
        turn_id: u64,
        trigger_count: usize,
        action_call_count: Option<usize>,
        assistant_output_count: Option<usize>,
        is_quiescent: bool,
    },
    ExecutionStateChanged {
        execution: pb::Execution,
    },
    ExecutionRequested {
        execution: pb::Execution,
    },
    ExecutionBackgrounded {
        execution: pb::Execution,
        call_key: String,
        call_id: Option<String>,
    },
    ExecutionRejected {
        execution: pb::Execution,
        call_key: String,
        call_id: Option<String>,
    },
    ExecutionFinished {
        execution: pb::Execution,
        call_key: String,
        call_id: Option<String>,
        succeeded: bool,
    },
    ExecutionCanceled {
        execution: pb::Execution,
        call_key: String,
        call_id: Option<String>,
    },
}

pub(super) fn publish_record(
    runtime: &Runtime,
    state: &mut SessionState,
    events_tx: &broadcast::Sender<pb::SessionEvent>,
    record: SessionRecord,
) {
    match record {
        SessionRecord::TurnStarted {
            turn_id,
            turn_triggers,
        } => {
            runtime.diagnostics().append_session_record(
                &state.session_id,
                serde_json::json!({
                    "ts_unix_ms": now_unix_ms(),
                    "event": "turn.started",
                    "session_id": state.session_id,
                    "turn_id": turn_id,
                    "trigger_count": turn_triggers.len(),
                    "triggers": turn_triggers.iter().map(trigger_to_json).collect::<Vec<_>>(),
                }),
            );
            emit_event(
                events_tx,
                &state.session_id,
                pb::session_event::Kind::TurnStarted(pb::TurnStartedEvent {
                    turn_id,
                    trigger_count: turn_triggers.len() as u64,
                }),
            );
        }
        SessionRecord::TriggerConsumed { trigger } => {
            history::append_trigger_history(state, &trigger);
        }
        SessionRecord::ProfileRefreshed {
            scope,
            refreshed_user_ids,
            agent_spec_version,
        } => {
            emit_event(
                events_tx,
                &state.session_id,
                pb::session_event::Kind::ProfileRefreshed(pb::ProfileRefreshedEvent {
                    scope,
                    refreshed_user_ids,
                    agent_spec_version,
                }),
            );
        }
        SessionRecord::SystemNotice {
            level,
            code,
            message,
        } => {
            emit_event(
                events_tx,
                &state.session_id,
                pb::session_event::Kind::SystemNotice(pb::SystemNoticeEvent {
                    level: level as i32,
                    code,
                    message,
                }),
            );
        }
        SessionRecord::AssistantOutput { content, stream_id } => {
            emit_event(
                events_tx,
                &state.session_id,
                pb::session_event::Kind::AssistantOutput(pb::AssistantOutputEvent {
                    content: content.clone(),
                    stream_id,
                }),
            );
            history::append_assistant_output_history(state, &content);
        }
        SessionRecord::TurnFailure {
            turn_id,
            reason_code,
            message,
        } => {
            emit_event(
                events_tx,
                &state.session_id,
                pb::session_event::Kind::TurnFailure(pb::TurnFailureEvent {
                    turn_id,
                    reason_code,
                    message,
                }),
            );
        }
        SessionRecord::InvocationStarted {
            turn_id,
            invocation_seq,
            context_path,
        } => {
            runtime.diagnostics().append_session_record(
                &state.session_id,
                serde_json::json!({
                    "ts_unix_ms": now_unix_ms(),
                    "event": "agent.invocation.started",
                    "session_id": state.session_id,
                    "turn_id": turn_id,
                    "invocation_seq": invocation_seq,
                    "context_path": context_path,
                }),
            );
        }
        SessionRecord::InvocationFinished {
            turn_id,
            invocation_seq,
            failed,
            failure_code,
            failure_message,
            action_call_count,
            assistant_outputs,
            diagnostics,
            stream_notes,
            action_dispatches,
        } => {
            runtime.diagnostics().append_session_record(
                &state.session_id,
                serde_json::json!({
                    "ts_unix_ms": now_unix_ms(),
                    "event": "agent.invocation.finished",
                    "session_id": state.session_id,
                    "turn_id": turn_id,
                    "invocation_seq": invocation_seq,
                    "failed": failed,
                    "failure_code": failure_code,
                    "failure_message": failure_message,
                    "action_call_count": action_call_count,
                    "assistant_outputs": assistant_outputs,
                    "diagnostics": diagnostics,
                    "stream_notes": stream_notes,
                    "action_dispatches": action_dispatches,
                }),
            );
        }
        SessionRecord::TurnEnded {
            turn_id,
            trigger_count,
            action_call_count,
            assistant_output_count,
            is_quiescent,
        } => {
            emit_event(
                events_tx,
                &state.session_id,
                pb::session_event::Kind::TurnEnded(pb::TurnEndedEvent {
                    turn_id,
                    reason: format!("processed {trigger_count} trigger(s)"),
                    history_size: state.history.len() as u64,
                }),
            );
            runtime.diagnostics().append_session_record(
                &state.session_id,
                serde_json::json!({
                    "ts_unix_ms": now_unix_ms(),
                    "event": "turn.ended",
                    "session_id": state.session_id,
                    "turn_id": turn_id,
                    "history_size": state.history.len(),
                    "pending_trigger_count": state.trigger_queue.len(),
                    "blocking_submission_count": state.foreground_submission_ids.len(),
                    "agent_summary": action_call_count.zip(assistant_output_count).map(|(action_call_count, assistant_output_count)| serde_json::json!({
                        "action_call_count": action_call_count,
                        "assistant_output_count": assistant_output_count,
                    })),
                    "quiescent": is_quiescent,
                }),
            );
        }
        SessionRecord::ExecutionStateChanged { execution } => {
            emit_execution_state_changed(state, events_tx, &execution);
        }
        SessionRecord::ExecutionRequested { execution } => {
            emit_execution_state_changed(state, events_tx, &execution);
            history::append_execution_requested_history(state, &execution);
            runtime.diagnostics().append_session_record(
                &state.session_id,
                serde_json::json!({
                    "ts_unix_ms": now_unix_ms(),
                    "event": "execution.started",
                    "session_id": state.session_id,
                    "execution": execution_to_json(&execution),
                }),
            );
        }
        SessionRecord::ExecutionBackgrounded {
            execution,
            call_key,
            call_id,
        } => {
            let detail = queued_action_output(&execution, call_id.as_deref(), true);
            publish_execution_update(
                runtime,
                state,
                events_tx,
                &execution,
                &call_key,
                call_id,
                pb::ExecutionUpdateKind::ExecutionBackgrounded,
                pb::ExecutionUpdatePhase::ExecutionBackgrounded,
                detail,
                String::new(),
                String::new(),
            );
        }
        SessionRecord::ExecutionRejected {
            execution,
            call_key,
            call_id,
        } => {
            runtime.diagnostics().append_session_record(
                &state.session_id,
                serde_json::json!({
                    "ts_unix_ms": now_unix_ms(),
                    "event": "execution.rejected",
                    "session_id": state.session_id,
                    "execution": execution_to_json(&execution),
                }),
            );
            publish_execution_update(
                runtime,
                state,
                events_tx,
                &execution,
                &call_key,
                call_id,
                pb::ExecutionUpdateKind::ExecutionRejected,
                pb::ExecutionUpdatePhase::ExecutionRejected,
                execution_update_output(&execution, pb::ExecutionUpdatePhase::ExecutionRejected),
                execution.result_message.clone(),
                String::new(),
            );
        }
        SessionRecord::ExecutionFinished {
            execution,
            call_key,
            call_id,
            succeeded,
        } => {
            emit_execution_state_changed(state, events_tx, &execution);
            runtime.diagnostics().append_session_record(
                &state.session_id,
                serde_json::json!({
                    "ts_unix_ms": now_unix_ms(),
                    "event": "execution.finished",
                    "session_id": state.session_id,
                    "execution": execution_to_json(&execution),
                }),
            );
            let phase = if succeeded {
                pb::ExecutionUpdatePhase::ExecutionSucceeded
            } else {
                pb::ExecutionUpdatePhase::ExecutionFailed
            };
            let kind = if succeeded {
                pb::ExecutionUpdateKind::ExecutionSucceeded
            } else {
                pb::ExecutionUpdateKind::ExecutionFailed
            };
            publish_execution_update(
                runtime,
                state,
                events_tx,
                &execution,
                &call_key,
                call_id,
                kind,
                phase,
                execution_update_output(&execution, phase),
                if succeeded {
                    String::new()
                } else {
                    execution.result_message.clone()
                },
                execution.result_message.clone(),
            );
        }
        SessionRecord::ExecutionCanceled {
            execution,
            call_key,
            call_id,
        } => {
            emit_execution_state_changed(state, events_tx, &execution);
            runtime.diagnostics().append_session_record(
                &state.session_id,
                serde_json::json!({
                    "ts_unix_ms": now_unix_ms(),
                    "event": "execution.canceled",
                    "session_id": state.session_id,
                    "execution": execution_to_json(&execution),
                }),
            );
            publish_execution_update(
                runtime,
                state,
                events_tx,
                &execution,
                &call_key,
                call_id,
                pb::ExecutionUpdateKind::ExecutionCanceled,
                pb::ExecutionUpdatePhase::ExecutionCanceled,
                execution_update_output(&execution, pb::ExecutionUpdatePhase::ExecutionCanceled),
                execution.result_message.clone(),
                String::new(),
            );
        }
    }
}

fn emit_execution_state_changed(
    state: &SessionState,
    events_tx: &broadcast::Sender<pb::SessionEvent>,
    execution: &pb::Execution,
) {
    emit_event(
        events_tx,
        &state.session_id,
        pb::session_event::Kind::ExecutionStateChanged(pb::ExecutionStateChangedEvent {
            execution: Some(execution.clone()),
        }),
    );
}

#[allow(clippy::too_many_arguments)]
fn publish_execution_update(
    runtime: &Runtime,
    state: &mut SessionState,
    events_tx: &broadcast::Sender<pb::SessionEvent>,
    execution: &pb::Execution,
    call_key: &str,
    call_id: Option<String>,
    kind: pb::ExecutionUpdateKind,
    phase: pb::ExecutionUpdatePhase,
    detail: String,
    message: String,
    payload_message: String,
) {
    emit_execution_update_event(
        events_tx,
        &state.session_id,
        phase,
        call_key.to_string(),
        call_id,
        Some(execution.action_id.clone()),
        Some(execution.execution_id.clone()),
        String::new(),
        String::new(),
        detail,
    );

    enqueue_trigger(
        state,
        events_tx,
        pb::Trigger {
            trigger_id: runtime.next_trigger_id(),
            created_at_unix_ms: now_unix_ms(),
            kind: Some(pb::trigger::Kind::ExecutionUpdate(
                pb::ExecutionUpdateTrigger {
                    execution_id: execution.execution_id.clone(),
                    action_id: execution.action_id.clone(),
                    kind: kind as i32,
                    message,
                    payload_message,
                },
            )),
        },
    );
}

fn queued_action_output(
    execution: &pb::Execution,
    call_id: Option<&str>,
    background: bool,
) -> String {
    let status = pb::ExecutionStatus::try_from(execution.status)
        .map(execution_status_label)
        .unwrap_or("unknown");
    let call_suffix = call_id
        .map(|value| format!(" call_id={value}"))
        .unwrap_or_default();
    let mode_suffix = if background { " background=true" } else { "" };

    format!(
        "submitted action `{}` as {} ({status}){}{}",
        execution.action_id, execution.execution_id, call_suffix, mode_suffix
    )
}

fn execution_update_output(execution: &pb::Execution, phase: pb::ExecutionUpdatePhase) -> String {
    let status = pb::ExecutionStatus::try_from(execution.status)
        .map(execution_status_label)
        .unwrap_or("unknown");
    match phase {
        pb::ExecutionUpdatePhase::ExecutionSucceeded => format!(
            "{} execution `{}` finished as {}",
            execution_update_phase_label(phase),
            execution.execution_id,
            status
        ),
        pb::ExecutionUpdatePhase::ExecutionFailed | pb::ExecutionUpdatePhase::ExecutionCanceled => {
            format!(
                "{} execution `{}` finished as {} message={}",
                execution_update_phase_label(phase),
                execution.execution_id,
                status,
                truncate_inline(&execution.result_message, 180)
            )
        }
        pb::ExecutionUpdatePhase::ExecutionBackgrounded => format!(
            "{} execution `{}`",
            execution_update_phase_label(phase),
            execution.execution_id
        ),
        pb::ExecutionUpdatePhase::ExecutionRejected => format!(
            "{} execution `{}` message={}",
            execution_update_phase_label(phase),
            execution.execution_id,
            truncate_inline(&execution.result_message, 180)
        ),
        _ => format!(
            "execution `{}` finished as {}",
            execution.execution_id, status
        ),
    }
}

fn truncate_inline(value: &str, max_chars: usize) -> String {
    let value = value.replace('\n', "\\n");
    if value.chars().count() <= max_chars {
        return value;
    }
    let mut truncated = value.chars().take(max_chars).collect::<String>();
    truncated.push_str("...");
    truncated
}
