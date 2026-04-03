use tokio::sync::broadcast;

use crate::agent::{AgentTurnOutcome, ModelDeltaEvent, StreamNote};
use crate::session::engine::assistant_stream::TurnAssistantStreamEmitter;
use crate::session::engine::events::{emit_event, emit_execution_update_event};
use crate::util::now_unix_ms;
use fathom_protocol::pb;

use super::types::{CommittedAssistantOutput, TurnArtifact};

pub(super) struct TurnRunner<'a> {
    session_id: String,
    events_tx: &'a broadcast::Sender<pb::SessionEvent>,
    stream_emitter: TurnAssistantStreamEmitter,
    invocation_stream_notes: Vec<serde_json::Value>,
    streamed_assistant_outputs: Vec<CommittedAssistantOutput>,
    action_invocations: Vec<crate::agent::ActionInvocation>,
}

impl<'a> TurnRunner<'a> {
    pub(super) fn new(
        events_tx: &'a broadcast::Sender<pb::SessionEvent>,
        session_id: &str,
        turn_id: u64,
    ) -> Self {
        Self {
            session_id: session_id.to_string(),
            events_tx,
            stream_emitter: TurnAssistantStreamEmitter::new(turn_id),
            invocation_stream_notes: Vec::new(),
            streamed_assistant_outputs: Vec::new(),
            action_invocations: Vec::new(),
        }
    }

    pub(super) fn handle_model_event(&mut self, event: ModelDeltaEvent) {
        match event {
            ModelDeltaEvent::StreamNote(note) => self.on_stream_note(note),
            ModelDeltaEvent::ActionInvocation(action_invocation) => {
                self.action_invocations.push(action_invocation);
            }
            ModelDeltaEvent::ActionArgsDelta(note) => emit_execution_update_event(
                self.events_tx,
                &self.session_id,
                pb::ExecutionUpdatePhase::ArgumentsDelta,
                note.call_key,
                note.call_id,
                note.action_id,
                None,
                note.args_delta,
                String::new(),
                String::new(),
            ),
            ModelDeltaEvent::ActionArgsDone(note) => emit_execution_update_event(
                self.events_tx,
                &self.session_id,
                pb::ExecutionUpdatePhase::ArgumentsReady,
                note.call_key,
                note.call_id,
                note.action_id,
                None,
                String::new(),
                note.args_json,
                String::new(),
            ),
            ModelDeltaEvent::AssistantTextDelta(delta) => {
                let session_id = self.session_id.clone();
                let events_tx = self.events_tx;
                self.stream_emitter.on_assistant_text_delta(&delta, |kind| {
                    emit_event(events_tx, &session_id, kind)
                });
            }
            ModelDeltaEvent::AssistantTextDone(text) => {
                let session_id = self.session_id.clone();
                let events_tx = self.events_tx;
                let stream_id = self.stream_emitter.stream_id();
                let content = self
                    .stream_emitter
                    .on_assistant_text_done(Some(&text), |kind| {
                        emit_event(events_tx, &session_id, kind)
                    });
                self.streamed_assistant_outputs
                    .push(CommittedAssistantOutput { stream_id, content });
            }
        }
    }

    pub(super) fn finish(mut self, outcome: AgentTurnOutcome) -> TurnArtifact {
        let mut assistant_outputs = std::mem::take(&mut self.streamed_assistant_outputs);
        for output in outcome.assistant_outputs {
            if output.trim().is_empty() {
                continue;
            }
            if assistant_outputs
                .last()
                .is_some_and(|last| last.content == output)
            {
                continue;
            }
            assistant_outputs.push(CommittedAssistantOutput {
                stream_id: String::new(),
                content: output,
            });
        }

        TurnArtifact {
            action_call_count: outcome.action_call_count,
            action_invocations: self.action_invocations,
            assistant_outputs,
            diagnostics: outcome.diagnostics,
            stream_notes: self.invocation_stream_notes,
            failed: outcome.failed,
            failure_code: outcome.failure_code,
            failure_message: outcome.failure_message,
        }
    }

    fn on_stream_note(&mut self, note: StreamNote) {
        if note.phase != "openai.stream.event" {
            self.invocation_stream_notes.push(serde_json::json!({
                "phase": note.phase.clone(),
                "detail": note.detail.clone(),
            }));
        }
        emit_event(
            self.events_tx,
            &self.session_id,
            pb::session_event::Kind::AgentStream(pb::AgentStreamEvent {
                phase: note.phase,
                detail: note.detail,
                created_at_unix_ms: now_unix_ms(),
            }),
        );
    }
}

#[cfg(test)]
mod tests {
    use tokio::sync::broadcast;

    use super::TurnRunner;
    use crate::agent::{
        ActionArgDeltaNote, ActionArgDoneNote, AgentTurnOutcome, ModelDeltaEvent, StreamNote,
    };
    use fathom_protocol::pb;

    #[test]
    fn turn_runner_preserves_event_order_and_finishes_with_turn_artifact() {
        let (events_tx, mut events_rx) = broadcast::channel(32);
        let mut runner = TurnRunner::new(&events_tx, "session-1", 7);

        runner.handle_model_event(ModelDeltaEvent::StreamNote(StreamNote {
            phase: "agent.test".to_string(),
            detail: "begin".to_string(),
        }));
        runner.handle_model_event(ModelDeltaEvent::ActionArgsDelta(ActionArgDeltaNote {
            call_key: "call-key-1".to_string(),
            call_id: Some("call-id-1".to_string()),
            action_id: Some("filesystem__read".to_string()),
            args_delta: "{\"path\":\"".to_string(),
        }));
        runner.handle_model_event(ModelDeltaEvent::ActionArgsDone(ActionArgDoneNote {
            call_key: "call-key-1".to_string(),
            call_id: Some("call-id-1".to_string()),
            action_id: Some("filesystem__read".to_string()),
            args_json: "{\"path\":\"Cargo.toml\"}".to_string(),
        }));
        runner.handle_model_event(ModelDeltaEvent::AssistantTextDelta("hel".to_string()));
        runner.handle_model_event(ModelDeltaEvent::AssistantTextDone("hello".to_string()));

        let mut events = Vec::new();
        while let Ok(event) = events_rx.try_recv() {
            events.push(event);
        }

        assert!(matches!(
            events.first().and_then(|event| event.kind.as_ref()),
            Some(pb::session_event::Kind::AgentStream(pb::AgentStreamEvent { phase, detail, .. }))
                if phase == "agent.test" && detail == "begin"
        ));
        assert!(matches!(
            events.get(1).and_then(|event| event.kind.as_ref()),
            Some(pb::session_event::Kind::ExecutionUpdate(pb::ExecutionUpdateEvent { phase, call_key, action_id, args_delta, .. }))
                if *phase == pb::ExecutionUpdatePhase::ArgumentsDelta as i32
                    && call_key == "call-key-1"
                    && action_id == "filesystem__read"
                    && args_delta == "{\"path\":\""
        ));
        assert!(matches!(
            events.get(2).and_then(|event| event.kind.as_ref()),
            Some(pb::session_event::Kind::ExecutionUpdate(pb::ExecutionUpdateEvent { phase, call_key, action_id, args_json, .. }))
                if *phase == pb::ExecutionUpdatePhase::ArgumentsReady as i32
                    && call_key == "call-key-1"
                    && action_id == "filesystem__read"
                    && args_json.contains("\"Cargo.toml\"")
        ));

        let assistant_streams = events
            .iter()
            .filter_map(|event| match event.kind.as_ref() {
                Some(pb::session_event::Kind::AssistantStream(item)) => Some(item),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(assistant_streams.len(), 3);
        assert_eq!(assistant_streams[0].stream_id, "7:assistant");
        assert_eq!(assistant_streams[0].delta, "hel");
        assert!(!assistant_streams[0].done);
        assert_eq!(assistant_streams[1].stream_id, "7:assistant");
        assert_eq!(assistant_streams[1].delta, "lo");
        assert!(!assistant_streams[1].done);
        assert_eq!(assistant_streams[2].stream_id, "7:assistant");
        assert!(assistant_streams[2].delta.is_empty());
        assert!(assistant_streams[2].done);

        let artifact = runner.finish(AgentTurnOutcome::success(
            0,
            vec!["hello".to_string()],
            vec!["diag".to_string()],
        ));
        assert_eq!(artifact.assistant_outputs.len(), 1);
        assert_eq!(artifact.assistant_outputs[0].stream_id, "7:assistant");
        assert_eq!(artifact.assistant_outputs[0].content, "hello");
        assert_eq!(artifact.diagnostics, vec!["diag".to_string()]);
        assert_eq!(artifact.stream_notes.len(), 1);
    }
}
