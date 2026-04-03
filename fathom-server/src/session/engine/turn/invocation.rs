use std::collections::HashMap;

use tokio::sync::broadcast;

use crate::agent::{AgentInvocationContext, CompiledPrompt};
use crate::capability_domain::CapabilityDomainActorHandle;
use crate::runtime::Runtime;
use crate::session::diagnostics::agent_invocation_context_to_json;
use crate::session::engine::publisher::{SessionRecord, publish_record};
use crate::session::state::SessionState;
use crate::util::now_unix_ms;
use fathom_protocol::pb;

use super::super::action_dispatch::dispatch_action_invocations;
use super::super::events::emit_event;
use super::runner::TurnRunner;
use super::types::{AgentTurnSummary, PreparedTurn};

pub(super) async fn run_agent_invocation(
    runtime: &Runtime,
    state: &mut SessionState,
    events_tx: &broadcast::Sender<pb::SessionEvent>,
    capability_domain_handles: &HashMap<String, CapabilityDomainActorHandle>,
    turn_id: u64,
    invocation_seq: u64,
    prepared: &mut PreparedTurn,
) -> AgentTurnSummary {
    let assistant_output_start_len = prepared.assistant_outputs.len();
    let context = runtime.build_agent_invocation_context(state, &prepared.agent_triggers);
    let orchestrator = runtime.agent_orchestrator();
    let prompt_bundle = orchestrator.assemble_prompt_bundle(&context, None);

    write_invocation_context(
        runtime,
        state,
        turn_id,
        invocation_seq,
        &context,
        &prompt_bundle,
    );
    publish_record(
        runtime,
        state,
        events_tx,
        SessionRecord::InvocationStarted {
            turn_id,
            invocation_seq,
            context_path: invocation_detail_path(state, invocation_seq),
        },
    );

    let (mut artifact, action_dispatches) = {
        let mut runner = TurnRunner::new(events_tx, &state.session_id, turn_id);
        let outcome = orchestrator
            .run_turn(&context, prompt_bundle.clone(), |event| {
                runner.handle_model_event(event);
            })
            .await;
        let mut artifact = runner.finish(outcome);
        let action_dispatches = dispatch_action_invocations(
            runtime,
            state,
            events_tx,
            capability_domain_handles,
            std::mem::take(&mut artifact.action_invocations),
        );
        (artifact, action_dispatches)
    };

    let action_call_count = artifact.action_call_count;
    let model_diagnostics = &artifact.diagnostics;
    let failed = artifact.failed;
    let failure_code = artifact.failure_code.clone();
    let failure_message = artifact.failure_message.clone();

    for output in artifact.assistant_outputs.drain(..) {
        prepared.assistant_outputs.push(output.content);
        prepared.assistant_stream_ids.push(output.stream_id);
    }

    for diagnostic in model_diagnostics {
        emit_event(
            events_tx,
            &state.session_id,
            pb::session_event::Kind::AgentStream(pb::AgentStreamEvent {
                phase: "agent.diagnostic".to_string(),
                detail: diagnostic.clone(),
                created_at_unix_ms: now_unix_ms(),
            }),
        );
    }

    if failed {
        publish_record(
            runtime,
            state,
            events_tx,
            SessionRecord::TurnFailure {
                turn_id,
                reason_code: failure_code.clone(),
                message: failure_message.clone(),
            },
        );
    }

    let assistant_outputs_slice = prepared
        .assistant_outputs
        .iter()
        .skip(assistant_output_start_len)
        .cloned()
        .collect::<Vec<_>>();
    publish_record(
        runtime,
        state,
        events_tx,
        SessionRecord::InvocationFinished {
            turn_id,
            invocation_seq,
            failed,
            failure_code,
            failure_message,
            action_call_count,
            assistant_outputs: assistant_outputs_slice,
            diagnostics: model_diagnostics.to_vec(),
            stream_notes: artifact.stream_notes,
            action_dispatches,
        },
    );

    AgentTurnSummary {
        action_call_count,
        assistant_output_count: prepared
            .assistant_outputs
            .len()
            .saturating_sub(assistant_output_start_len),
    }
}

fn write_invocation_context(
    runtime: &Runtime,
    state: &SessionState,
    turn_id: u64,
    invocation_seq: u64,
    context: &AgentInvocationContext,
    prompt_bundle: &CompiledPrompt,
) {
    runtime.diagnostics().write_invocation_context(
        &state.session_id,
        invocation_seq,
        serde_json::json!({
            "ts_unix_ms": now_unix_ms(),
            "event": "agent.invocation.context",
            "session_id": state.session_id,
            "turn_id": turn_id,
            "invocation_seq": invocation_seq,
            "context": agent_invocation_context_to_json(context),
            "prompt": prompt_bundle.as_debug_prompt(),
            "prompt_messages": prompt_bundle.messages.clone(),
            "prompt_diagnostics": prompt_bundle.diagnostics.clone(),
        }),
    );
}

fn invocation_detail_path(state: &SessionState, invocation_seq: u64) -> String {
    format!(
        "sessions/{}/invocations/invocation-{}.json",
        state.session_id, invocation_seq
    )
}
