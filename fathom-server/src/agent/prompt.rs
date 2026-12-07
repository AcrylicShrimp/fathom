use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use fathom_protocol::{
    ActorId, CompactionTrigger, Execution, ExecutionId, ExecutionStatus, MemoryCuratedEntry,
    MemoryId, MemoryStore, ModelProfile, Room, RoomEvent, RoomEventKind, RoomId, Schedule,
    ScheduleId, WorkspaceId, format_workspace_uri, parse_workspace_uri,
};
use serde_json::{Value, json};

use crate::capability_domain::{CapabilityDomainRegistry, DomainSummary};
use crate::config::ConfigSnapshot;
use crate::control::ControlPlane;
use crate::error::AppError;
use crate::store::checkpoints::PromptCheckpoint;
use crate::util::{
    ceil_char_boundary, floor_char_boundary, now_unix_ms, truncate_utf8_head_tail,
    truncate_utf8_preview,
};

use super::compaction::{
    CompactionBudget, CompactionPlan, estimate_tokens_from_bytes, plan_compaction,
};
use super::types::PromptItem;

const ROOT_AGENTS_MD_MAX_BYTES: usize = 32 * 1024;
const TIMELINE_CHUNK_MAX_CHARS: usize = 10_000;
const EVENT_PAGE_LIMIT: usize = 1_000;
pub(crate) const INLINE_EXECUTION_OUTPUT_MAX_BYTES: usize = 12_288;
const SHELL_INLINE_HEAD_BYTES: usize = 4_096;
const SHELL_INLINE_TAIL_BYTES: usize = 8_192;
const DEFAULT_INLINE_HEAD_BYTES: usize = 8_192;
const DEFAULT_INLINE_TAIL_BYTES: usize = 4_096;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SyncOutcome {
    pub rebuilt_epoch: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TimelineEntryKind {
    Conversation,
    StructuralDelta,
    MemoryDelta,
    ExecutionStart,
    ExecutionProgress,
    ExecutionEnd,
}

impl TimelineEntryKind {
    pub(crate) fn is_summarizable(self) -> bool {
        !matches!(self, Self::StructuralDelta | Self::MemoryDelta)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TimelinePayload {
    UserLine(String),
    OwnMessage {
        call_id: String,
        arguments: String,
        output: String,
    },
    OwnToolExchange {
        call_id: String,
        action_id: String,
        arguments: String,
        output: String,
    },
}

#[derive(Debug, Clone)]
pub(crate) struct TimelineEntry {
    pub(crate) seq: u64,
    pub(crate) kind: TimelineEntryKind,
    pub(crate) execution_id: Option<ExecutionId>,
    pub(crate) payload: TimelinePayload,
}

impl TimelineEntry {
    pub(crate) fn byte_len(&self) -> usize {
        match &self.payload {
            TimelinePayload::UserLine(text) => text.len().saturating_add(1),
            TimelinePayload::OwnMessage {
                call_id,
                arguments,
                output,
            } => call_id
                .len()
                .saturating_add("room__post_message".len())
                .saturating_add(arguments.len())
                .saturating_add(output.len())
                .saturating_add(32),
            TimelinePayload::OwnToolExchange {
                call_id,
                action_id,
                arguments,
                output,
            } => call_id
                .len()
                .saturating_add(action_id.len())
                .saturating_add(arguments.len())
                .saturating_add(output.len())
                .saturating_add(32),
        }
    }

    pub(crate) fn render_for_summary(&self) -> String {
        match &self.payload {
            TimelinePayload::UserLine(text) => text.clone(),
            TimelinePayload::OwnMessage {
                arguments, output, ..
            } => format!(
                "[seq={}] own_call room__post_message({arguments}) -> {output}",
                self.seq
            ),
            TimelinePayload::OwnToolExchange {
                action_id,
                arguments,
                output,
                ..
            } => format!(
                "[seq={}] own_call {action_id}({arguments}) -> {output}",
                self.seq
            ),
        }
    }
}

pub struct PromptEpoch {
    room_id: RoomId,
    actor_id: ActorId,
    stable_prefix: PromptItem,
    checkpoint: Option<PromptCheckpoint>,
    timeline: Vec<TimelineEntry>,
    last_measured_input_tokens: Option<u64>,
    last_measured_bytes: usize,
    pub last_seen_seq: u64,
    pub last_seen_config_gen: u64,
    last_seen_global_rev: u64,
    last_seen_own_agent_rev: u64,
    last_seen_actor_revs: BTreeMap<ActorId, u64>,
    last_seen_snapshot_memory_revs: BTreeMap<MemoryId, u64>,
    injected_memory_ids: BTreeSet<MemoryId>,
    last_seen_workspaces: BTreeMap<String, WorkspaceId>,
    last_seen_participants: BTreeSet<ActorId>,
    last_seen_membership_rev: u64,
    last_seen_other_rooms: BTreeMap<RoomId, String>,
    known_executions: BTreeMap<ExecutionId, ActorId>,
    started_own_executions: BTreeMap<ExecutionId, (String, String)>,
    paired_own_executions: BTreeSet<ExecutionId>,
    loaded_nested_agents_md: BTreeSet<(String, String)>,
}

impl PromptEpoch {
    pub fn initialize(
        control: &ControlPlane,
        registry: &CapabilityDomainRegistry,
        room_id: &RoomId,
        actor_id: &ActorId,
    ) -> Result<Self, AppError> {
        let snapshot = control.snapshot();
        let room = control.get_room_internal(room_id)?;
        let participants_with_seq = control.list_room_participants_with_seq(room_id)?;
        let workspace_roots = control.list_room_workspace_roots(room_id)?;
        let schedules = control.list_schedules_internal(room_id)?;
        let eligible_memories = control.list_eligible_memory_curated(&room, actor_id, &snapshot)?;
        let initial_membership_rev = control.room_membership_rev();
        let other_joined_rooms = control.list_other_joined_rooms(actor_id, room_id)?;

        let stable_prefix = build_stable_prefix(
            &snapshot,
            registry,
            &room,
            actor_id,
            &participants_with_seq,
            &other_joined_rooms,
            &workspace_roots,
            &schedules,
            &eligible_memories,
        )?;

        if !snapshot.payload.managed_agents.contains_key(actor_id) {
            return Err(AppError::NotFound(format!(
                "managed agent `{actor_id}` missing"
            )));
        }
        let mut last_seen_actor_revs = BTreeMap::new();
        let mut last_seen_participants = BTreeSet::new();
        for (p_id, _) in &participants_with_seq {
            last_seen_participants.insert(p_id.clone());
            if let Some(rev) = snapshot.actor_revs.get(p_id) {
                last_seen_actor_revs.insert(p_id.clone(), *rev);
            }
        }

        let last_seen_workspaces = workspace_roots
            .iter()
            .map(|(alias, (ws_id, _))| (alias.clone(), ws_id.clone()))
            .collect();
        let injected_memory_ids = eligible_memories.keys().cloned().collect();

        let checkpoint = control.get_prompt_checkpoint(room_id, actor_id)?;
        let initial_seq = checkpoint.as_ref().map_or(0, |cp| cp.compacted_through_seq);

        let mut epoch = Self {
            room_id: room_id.clone(),
            actor_id: actor_id.clone(),
            stable_prefix,
            checkpoint,
            timeline: Vec::new(),
            last_measured_input_tokens: None,
            last_measured_bytes: 0,
            last_seen_seq: initial_seq,
            last_seen_config_gen: snapshot.gen_id,
            last_seen_global_rev: snapshot.global_rev,
            last_seen_own_agent_rev: snapshot
                .managed_agent_revs
                .get(actor_id)
                .copied()
                .unwrap_or(1),
            last_seen_actor_revs,
            last_seen_snapshot_memory_revs: snapshot.memory_revs.clone(),
            injected_memory_ids,
            last_seen_workspaces,
            last_seen_participants,
            last_seen_membership_rev: initial_membership_rev,
            last_seen_other_rooms: other_joined_rooms,
            known_executions: BTreeMap::new(),
            started_own_executions: BTreeMap::new(),
            paired_own_executions: BTreeSet::new(),
            loaded_nested_agents_md: BTreeSet::new(),
        };

        epoch.ingest_events_since(control, &snapshot, &workspace_roots, &schedules, true)?;
        Ok(epoch)
    }

    pub fn sync_epoch(
        &mut self,
        control: &ControlPlane,
        registry: &CapabilityDomainRegistry,
    ) -> Result<SyncOutcome, AppError> {
        let mut outcome = SyncOutcome::default();
        let snapshot = control.snapshot();
        let workspace_roots = control.list_room_workspace_roots(&self.room_id)?;
        let schedules = control.list_schedules_internal(&self.room_id)?;

        let prev_participants = self.last_seen_participants.clone();

        self.ingest_events_since(control, &snapshot, &workspace_roots, &schedules, false)?;

        let participants_dirty = self.last_seen_participants != prev_participants;
        let config_gen_changed = snapshot.gen_id != self.last_seen_config_gen;

        if config_gen_changed {
            self.append_config_deltas(&snapshot)?;
        }

        if participants_dirty
            || config_gen_changed
            || snapshot.memory_revs != self.last_seen_snapshot_memory_revs
        {
            let room = control.get_room_internal(&self.room_id)?;
            let eligible_now =
                control.list_eligible_memory_curated(&room, &self.actor_id, &snapshot)?;
            let revoked = self
                .injected_memory_ids
                .iter()
                .any(|id| !eligible_now.contains_key(id));

            if revoked {
                let participants_with_seq =
                    control.list_room_participants_with_seq(&self.room_id)?;
                let cur_membership_rev = control.room_membership_rev();
                let other_joined_rooms =
                    control.list_other_joined_rooms(&self.actor_id, &self.room_id)?;
                self.stable_prefix = build_stable_prefix(
                    &snapshot,
                    registry,
                    &room,
                    &self.actor_id,
                    &participants_with_seq,
                    &other_joined_rooms,
                    &workspace_roots,
                    &schedules,
                    &eligible_now,
                )?;
                self.timeline
                    .retain(|entry| entry.kind != TimelineEntryKind::MemoryDelta);
                self.injected_memory_ids = eligible_now.keys().cloned().collect();
                self.last_seen_snapshot_memory_revs = snapshot.memory_revs.clone();
                self.last_seen_other_rooms = other_joined_rooms;
                self.last_seen_membership_rev = cur_membership_rev;
                self.last_measured_input_tokens = None;
                self.last_measured_bytes = 0;
                outcome.rebuilt_epoch = true;
            } else {
                for (mem_id, (store, curated)) in &eligible_now {
                    let cur_rev = snapshot.memory_revs.get(mem_id).copied().unwrap_or(1);
                    let newly_eligible = !self.injected_memory_ids.contains(mem_id);
                    let rev_changed =
                        self.last_seen_snapshot_memory_revs.get(mem_id).copied() != Some(cur_rev);
                    if newly_eligible || rev_changed {
                        self.timeline.push(TimelineEntry {
                            seq: self.last_seen_seq,
                            kind: TimelineEntryKind::MemoryDelta,
                            execution_id: None,
                            payload: TimelinePayload::UserLine(render_memory_store_delta(
                                store,
                                curated,
                                newly_eligible,
                            )),
                        });
                        self.injected_memory_ids.insert(mem_id.clone());
                    }
                }
                self.last_seen_snapshot_memory_revs = snapshot.memory_revs.clone();
            }
        }

        let cur_membership_rev = control.room_membership_rev();
        if cur_membership_rev != self.last_seen_membership_rev {
            let other_rooms = control.list_other_joined_rooms(&self.actor_id, &self.room_id)?;
            if other_rooms != self.last_seen_other_rooms {
                self.timeline.push(TimelineEntry {
                    seq: self.last_seen_seq,
                    kind: TimelineEntryKind::StructuralDelta,
                    execution_id: None,
                    payload: TimelinePayload::UserLine(render_joined_rooms_delta(&other_rooms)),
                });
                self.last_seen_other_rooms = other_rooms;
            }
            self.last_seen_membership_rev = cur_membership_rev;
        }

        Ok(outcome)
    }

    pub fn render_items(
        &self,
        scheduled_prompt: Option<&str>,
        transient_notes: &[String],
    ) -> Vec<PromptItem> {
        let mut items = vec![self.stable_prefix.clone()];

        if let Some(cp) = &self.checkpoint {
            items.push(PromptItem::Message {
                role: "user".to_string(),
                label: "compaction_summary".to_string(),
                content: format!(
                    "## Compacted History Summary (through seq={})\n\
                     (Earlier verbatim messages and executions through seq={} remain searchable via `history__search_messages`, `history__read_events`, and `history__get_execution`.)\n{}",
                    cp.compacted_through_seq, cp.compacted_through_seq, cp.summary_text
                ),
            });
        }

        if self.timeline.is_empty() && self.checkpoint.is_none() {
            if scheduled_prompt.is_none() {
                items.push(PromptItem::Message {
                    role: "user".to_string(),
                    label: "turn_input".to_string(),
                    content: "## Turn Input\nReview the room state and invoke an appropriate tool (`room__post_message`, domain action, `room__pass`, or `room__compact`).".to_string(),
                });
            }
        } else {
            let mut chunk_idx = 0usize;
            let mut current_lines: Vec<&str> = Vec::new();
            let mut current_chars = 0usize;

            let flush_user_lines = |items: &mut Vec<PromptItem>,
                                    chunk_idx: &mut usize,
                                    current_lines: &mut Vec<&str>,
                                    current_chars: &mut usize| {
                if current_lines.is_empty() {
                    return;
                }
                items.push(PromptItem::Message {
                    role: "user".to_string(),
                    label: format!("event_transcript_{}", *chunk_idx),
                    content: current_lines.join("\n"),
                });
                *chunk_idx += 1;
                current_lines.clear();
                *current_chars = 0;
            };

            for entry in &self.timeline {
                match &entry.payload {
                    TimelinePayload::UserLine(text) => {
                        let line_chars = text.len().saturating_add(1);
                        if !current_lines.is_empty()
                            && current_chars.saturating_add(line_chars) > TIMELINE_CHUNK_MAX_CHARS
                        {
                            flush_user_lines(
                                &mut items,
                                &mut chunk_idx,
                                &mut current_lines,
                                &mut current_chars,
                            );
                        }
                        current_lines.push(text.as_str());
                        current_chars = current_chars.saturating_add(line_chars);
                    }
                    TimelinePayload::OwnMessage {
                        call_id,
                        arguments,
                        output,
                    } => {
                        flush_user_lines(
                            &mut items,
                            &mut chunk_idx,
                            &mut current_lines,
                            &mut current_chars,
                        );
                        items.push(PromptItem::FunctionCall {
                            call_id: call_id.clone(),
                            name: "room__post_message".to_string(),
                            arguments: arguments.clone(),
                        });
                        items.push(PromptItem::FunctionCallOutput {
                            call_id: call_id.clone(),
                            output: output.clone(),
                        });
                    }
                    TimelinePayload::OwnToolExchange {
                        call_id,
                        action_id,
                        arguments,
                        output,
                    } => {
                        flush_user_lines(
                            &mut items,
                            &mut chunk_idx,
                            &mut current_lines,
                            &mut current_chars,
                        );
                        items.push(PromptItem::FunctionCall {
                            call_id: call_id.clone(),
                            name: action_id.clone(),
                            arguments: arguments.clone(),
                        });
                        items.push(PromptItem::FunctionCallOutput {
                            call_id: call_id.clone(),
                            output: output.clone(),
                        });
                    }
                }
            }

            flush_user_lines(
                &mut items,
                &mut chunk_idx,
                &mut current_lines,
                &mut current_chars,
            );
        }

        if let Some(prompt) = scheduled_prompt {
            items.push(PromptItem::Message {
                role: "user".to_string(),
                label: "scheduled_trigger".to_string(),
                content: prompt.to_string(),
            });
        }

        if !transient_notes.is_empty() {
            items.push(PromptItem::Message {
                role: "user".to_string(),
                label: "turn_notes".to_string(),
                content: format!("## Turn Notes\n{}", transient_notes.join("\n")),
            });
        }

        items
    }

    fn ingest_events_since(
        &mut self,
        control: &ControlPlane,
        snapshot: &ConfigSnapshot,
        workspace_roots: &BTreeMap<String, (WorkspaceId, PathBuf)>,
        schedules: &[Schedule],
        initial_history: bool,
    ) -> Result<(), AppError> {
        let schedule_map: BTreeMap<&ScheduleId, &Schedule> =
            schedules.iter().map(|s| (&s.id, s)).collect();

        loop {
            let batch = control.list_room_events_internal(
                &self.room_id,
                self.last_seen_seq,
                EVENT_PAGE_LIMIT,
            )?;
            if batch.is_empty() {
                break;
            }
            let count = batch.len();
            for event in batch {
                self.last_seen_seq = event.seq;
                let entries = self.render_event_entries(
                    control,
                    snapshot,
                    workspace_roots,
                    &schedule_map,
                    &event,
                    initial_history,
                );
                self.timeline.extend(entries);
            }
            if count < EVENT_PAGE_LIMIT {
                break;
            }
        }

        Ok(())
    }

    fn render_event_entries(
        &mut self,
        control: &ControlPlane,
        snapshot: &ConfigSnapshot,
        workspace_roots: &BTreeMap<String, (WorkspaceId, PathBuf)>,
        schedule_map: &BTreeMap<&ScheduleId, &Schedule>,
        event: &RoomEvent,
        initial_history: bool,
    ) -> Vec<TimelineEntry> {
        let ts = format_event_ts(event.created_at_unix_ms);
        match &event.kind {
            RoomEventKind::ParticipantAdded { target_actor_id } => {
                self.last_seen_participants.insert(target_actor_id.clone());
                if let Some(rev) = snapshot.actor_revs.get(target_actor_id) {
                    self.last_seen_actor_revs
                        .insert(target_actor_id.clone(), *rev);
                }
                let text = if initial_history {
                    format!(
                        "[seq={} ts={ts}] participant_added: `{}` (by `{}`)",
                        event.seq, target_actor_id, event.actor_id
                    )
                } else if let Some(actor) = snapshot.payload.actors.get(target_actor_id) {
                    let managed = snapshot
                        .payload
                        .managed_agents
                        .contains_key(target_actor_id);
                    format!(
                        "[seq={} ts={ts}] [contract_delta: participant_added] actor=`{}` display_name={:?} managed={} profile={:?}",
                        event.seq, actor.id, actor.display_name, managed, actor.profile
                    )
                } else {
                    format!(
                        "[seq={} ts={ts}] [contract_delta: participant_added] actor=`{}`",
                        event.seq, target_actor_id
                    )
                };
                vec![TimelineEntry {
                    seq: event.seq,
                    kind: TimelineEntryKind::StructuralDelta,
                    execution_id: None,
                    payload: TimelinePayload::UserLine(text),
                }]
            }
            RoomEventKind::ParticipantRemoved { target_actor_id } => {
                self.last_seen_participants.remove(target_actor_id);
                self.last_seen_actor_revs.remove(target_actor_id);
                vec![TimelineEntry {
                    seq: event.seq,
                    kind: TimelineEntryKind::StructuralDelta,
                    execution_id: None,
                    payload: TimelinePayload::UserLine(format!(
                        "[seq={} ts={ts}] [contract_delta: participant_removed] actor=`{}` (by `{}`)",
                        event.seq, target_actor_id, event.actor_id
                    )),
                }]
            }
            RoomEventKind::WorkspaceAttached {
                workspace_id,
                alias,
            } => {
                self.last_seen_workspaces
                    .insert(alias.clone(), workspace_id.clone());
                let text = if initial_history {
                    format!(
                        "[seq={} ts={ts}] workspace_attached: alias=`{alias}` uri={} workspace_id=`{workspace_id}`",
                        event.seq,
                        format_workspace_uri(alias, ".")
                    )
                } else if let Some((attached_ws_id, root_path)) = workspace_roots.get(alias)
                    && attached_ws_id == workspace_id
                {
                    let agents_md = read_root_agents_md(root_path);
                    let agents_section = match agents_md {
                        Some(text) => format!(
                            "\n<workspace_root_agents_md uri=\"{}/AGENTS.md\">\n{text}\n</workspace_root_agents_md>",
                            format_workspace_uri(alias, ".")
                        ),
                        None => " (no root AGENTS.md)".to_string(),
                    };
                    format!(
                        "[seq={} ts={ts}] [contract_delta: workspace_attached] alias=`{alias}` uri={} workspace_id=`{workspace_id}`{agents_section}",
                        event.seq,
                        format_workspace_uri(alias, ".")
                    )
                } else {
                    format!(
                        "[seq={} ts={ts}] [contract_delta: workspace_attached] alias=`{alias}` workspace_id=`{workspace_id}` (later detached)",
                        event.seq
                    )
                };
                vec![TimelineEntry {
                    seq: event.seq,
                    kind: TimelineEntryKind::StructuralDelta,
                    execution_id: None,
                    payload: TimelinePayload::UserLine(text),
                }]
            }
            RoomEventKind::WorkspaceDetached {
                workspace_id,
                alias,
            } => {
                if self.last_seen_workspaces.get(alias) == Some(workspace_id) {
                    self.last_seen_workspaces.remove(alias);
                }
                self.loaded_nested_agents_md.retain(|(a, _)| a != alias);
                vec![TimelineEntry {
                    seq: event.seq,
                    kind: TimelineEntryKind::StructuralDelta,
                    execution_id: None,
                    payload: TimelinePayload::UserLine(format!(
                        "[seq={} ts={ts}] [contract_delta: workspace_detached] alias=`{alias}` workspace_id=`{workspace_id}`",
                        event.seq
                    )),
                }]
            }
            RoomEventKind::RoomMetadataUpdated {
                title,
                max_concurrent_turns,
            } => {
                let turns_label =
                    max_concurrent_turns.map_or_else(|| "unlimited".to_string(), |n| n.to_string());
                vec![TimelineEntry {
                    seq: event.seq,
                    kind: TimelineEntryKind::StructuralDelta,
                    execution_id: None,
                    payload: TimelinePayload::UserLine(format!(
                        "[seq={} ts={ts}] [contract_delta: room_metadata_updated] title={:?} max_concurrent_turns={turns_label} (by `{}`)",
                        event.seq, title, event.actor_id
                    )),
                }]
            }
            RoomEventKind::MessagePosted {
                message_id,
                content,
                in_reply_to,
            } => {
                if event.actor_id == self.actor_id {
                    let mut args = serde_json::Map::new();
                    args.insert("content".to_string(), json!(content));
                    if let Some(reply_id) = in_reply_to {
                        args.insert("in_reply_to".to_string(), json!(reply_id));
                    }
                    vec![TimelineEntry {
                        seq: event.seq,
                        kind: TimelineEntryKind::Conversation,
                        execution_id: None,
                        payload: TimelinePayload::OwnMessage {
                            call_id: format!("call_msg_{message_id}"),
                            arguments: Value::Object(args).to_string(),
                            output: format!("posted message `{message_id}` (seq={})", event.seq),
                        },
                    }]
                } else {
                    let reply_note = in_reply_to
                        .as_ref()
                        .map(|id| format!(" reply_to=`{id}`"))
                        .unwrap_or_default();
                    vec![TimelineEntry {
                        seq: event.seq,
                        kind: TimelineEntryKind::Conversation,
                        execution_id: None,
                        payload: TimelinePayload::UserLine(format!(
                            "[seq={} ts={ts}] message id=`{}` from=`{}`{}: {}",
                            event.seq, message_id, event.actor_id, reply_note, content
                        )),
                    }]
                }
            }
            RoomEventKind::ExecutionStarted {
                execution_id,
                agent_id,
                action_id,
                mode,
            } => {
                self.known_executions
                    .insert(execution_id.clone(), agent_id.clone());
                if agent_id == &self.actor_id {
                    let input_json = control
                        .get_execution_internal(execution_id)
                        .map(|exec| exec.input_json)
                        .unwrap_or_else(|_| "{}".to_string());
                    self.started_own_executions
                        .insert(execution_id.clone(), (action_id.clone(), input_json));
                    // Defer emitting the OpenResponses `function_call` until paired with an atomic
                    // `function_call_output` on background transition or completion.
                    Vec::new()
                } else {
                    vec![TimelineEntry {
                        seq: event.seq,
                        kind: TimelineEntryKind::ExecutionStart,
                        execution_id: Some(execution_id.clone()),
                        payload: TimelinePayload::UserLine(format!(
                            "[seq={} ts={ts}] peer_execution_started id=`{execution_id}` agent=`{agent_id}` action=`{action_id}` mode={mode:?}",
                            event.seq
                        )),
                    }]
                }
            }
            RoomEventKind::ExecutionUpdated {
                execution_id,
                status,
                summary,
            } => {
                let owner = self.lookup_execution_owner(control, execution_id);
                if owner.as_ref() == Some(&self.actor_id) {
                    if let Some((action_id, arguments)) =
                        self.started_own_executions.remove(execution_id)
                    {
                        self.paired_own_executions.insert(execution_id.clone());
                        vec![TimelineEntry {
                            seq: event.seq,
                            kind: TimelineEntryKind::ExecutionStart,
                            execution_id: Some(execution_id.clone()),
                            payload: TimelinePayload::OwnToolExchange {
                                call_id: execution_id.to_string(),
                                action_id,
                                arguments,
                                output: format!(
                                    "running in background (execution_id={execution_id}, status={}): {summary}",
                                    status.as_str()
                                ),
                            },
                        }]
                    } else {
                        vec![TimelineEntry {
                            seq: event.seq,
                            kind: TimelineEntryKind::ExecutionProgress,
                            execution_id: Some(execution_id.clone()),
                            payload: TimelinePayload::UserLine(format!(
                                "[seq={} ts={ts}] background_execution_updated id=`{execution_id}` status={} summary={:?}",
                                event.seq,
                                status.as_str(),
                                summary
                            )),
                        }]
                    }
                } else {
                    vec![TimelineEntry {
                        seq: event.seq,
                        kind: TimelineEntryKind::ExecutionProgress,
                        execution_id: Some(execution_id.clone()),
                        payload: TimelinePayload::UserLine(format!(
                            "[seq={} ts={ts}] peer_execution_updated id=`{execution_id}` status={} summary={:?}",
                            event.seq,
                            status.as_str(),
                            summary
                        )),
                    }]
                }
            }
            RoomEventKind::ExecutionFinished {
                execution_id,
                status,
                summary,
            } => {
                let exec_opt = control.get_execution_internal(execution_id).ok();
                let is_own = exec_opt
                    .as_ref()
                    .map(|exec| exec.agent_id == self.actor_id)
                    .or_else(|| {
                        self.known_executions
                            .get(execution_id)
                            .map(|owner| owner == &self.actor_id)
                    })
                    .unwrap_or(false);

                if !is_own {
                    let peer_id = exec_opt
                        .map(|exec| exec.agent_id.to_string())
                        .or_else(|| {
                            self.known_executions
                                .get(execution_id)
                                .map(|id| id.to_string())
                        })
                        .unwrap_or_else(|| "unknown".to_string());
                    return vec![TimelineEntry {
                        seq: event.seq,
                        kind: TimelineEntryKind::ExecutionEnd,
                        execution_id: Some(execution_id.clone()),
                        payload: TimelinePayload::UserLine(format!(
                            "[seq={} ts={ts}] peer_execution_finished id=`{execution_id}` agent=`{peer_id}` status={} summary={:?} (inspect with history__get_execution if needed)",
                            event.seq,
                            status.as_str(),
                            summary
                        )),
                    }];
                }

                let mut entries = Vec::new();
                let output = match &exec_opt {
                    Some(exec) => format_inline_execution_output(exec),
                    None => format!("status={}: {summary}", status.as_str()),
                };

                if let Some((action_id, arguments)) =
                    self.started_own_executions.remove(execution_id)
                {
                    self.paired_own_executions.insert(execution_id.clone());
                    entries.push(TimelineEntry {
                        seq: event.seq,
                        kind: TimelineEntryKind::ExecutionEnd,
                        execution_id: Some(execution_id.clone()),
                        payload: TimelinePayload::OwnToolExchange {
                            call_id: execution_id.to_string(),
                            action_id,
                            arguments,
                            output,
                        },
                    });
                } else {
                    self.paired_own_executions.insert(execution_id.clone());
                    let action_label = exec_opt
                        .as_ref()
                        .map(|exec| exec.action_id.as_str())
                        .unwrap_or("unknown");
                    entries.push(TimelineEntry {
                        seq: event.seq,
                        kind: TimelineEntryKind::ExecutionEnd,
                        execution_id: Some(execution_id.clone()),
                        payload: TimelinePayload::UserLine(format!(
                            "[seq={} ts={ts}] background_execution_finished id=`{execution_id}` action=`{action_label}` status={}\n{output}",
                            event.seq,
                            status.as_str(),
                        )),
                    });
                }

                if *status == ExecutionStatus::Succeeded
                    && let Some(exec) = &exec_opt
                {
                    entries.extend(self.discover_nested_agents_md(
                        event.seq,
                        exec,
                        workspace_roots,
                    ));
                }

                entries
            }
            RoomEventKind::ExecutionCanceled {
                execution_id,
                canceled_by,
            } => {
                if let Some((action_id, arguments)) =
                    self.started_own_executions.remove(execution_id)
                {
                    self.paired_own_executions.insert(execution_id.clone());
                    vec![TimelineEntry {
                        seq: event.seq,
                        kind: TimelineEntryKind::ExecutionEnd,
                        execution_id: Some(execution_id.clone()),
                        payload: TimelinePayload::OwnToolExchange {
                            call_id: execution_id.to_string(),
                            action_id,
                            arguments,
                            output: format!(
                                "status=canceled: execution `{execution_id}` canceled by `{canceled_by}`"
                            ),
                        },
                    }]
                } else {
                    vec![TimelineEntry {
                        seq: event.seq,
                        kind: TimelineEntryKind::ExecutionEnd,
                        execution_id: Some(execution_id.clone()),
                        payload: TimelinePayload::UserLine(format!(
                            "[seq={} ts={ts}] execution_canceled id=`{execution_id}` canceled_by=`{canceled_by}`",
                            event.seq
                        )),
                    }]
                }
            }
            RoomEventKind::ScheduleCreated { schedule_id }
            | RoomEventKind::ScheduleUpdated { schedule_id } => {
                let kind_label = if matches!(event.kind, RoomEventKind::ScheduleCreated { .. }) {
                    "schedule_created"
                } else {
                    "schedule_updated"
                };
                let text = if let Some(sched) = schedule_map.get(schedule_id) {
                    format!(
                        "[seq={} ts={ts}] [contract_delta: {kind_label}] id=`{}` target=`{}` spec={}:{} tz={} enabled={} instruction={:?}",
                        event.seq,
                        sched.id,
                        sched.target_actor_id,
                        sched.spec_kind.as_str(),
                        sched.spec_expr,
                        sched.timezone,
                        sched.enabled,
                        sched.instruction
                    )
                } else {
                    format!(
                        "[seq={} ts={ts}] [contract_delta: {kind_label}] id=`{schedule_id}`",
                        event.seq
                    )
                };
                vec![TimelineEntry {
                    seq: event.seq,
                    kind: TimelineEntryKind::StructuralDelta,
                    execution_id: None,
                    payload: TimelinePayload::UserLine(text),
                }]
            }
            RoomEventKind::ScheduleDeleted { schedule_id } => vec![TimelineEntry {
                seq: event.seq,
                kind: TimelineEntryKind::StructuralDelta,
                execution_id: None,
                payload: TimelinePayload::UserLine(format!(
                    "[seq={} ts={ts}] [contract_delta: schedule_deleted] id=`{schedule_id}`",
                    event.seq
                )),
            }],
            RoomEventKind::ConfigRollback {
                rolled_back_gen_id,
                restored_gen_id,
                reason,
                diff_summary,
            } => vec![TimelineEntry {
                seq: event.seq,
                kind: TimelineEntryKind::Conversation,
                execution_id: None,
                payload: TimelinePayload::UserLine(format!(
                    "[seq={} ts={ts}] config_rollback rolled_back_gen={rolled_back_gen_id} restored_gen={restored_gen_id} reason={reason:?} diff={diff_summary:?}",
                    event.seq
                )),
            }],
            RoomEventKind::AgentCompacted { .. } => Vec::new(),
        }
    }

    fn discover_nested_agents_md(
        &mut self,
        seq: u64,
        exec: &Execution,
        workspace_roots: &BTreeMap<String, (WorkspaceId, PathBuf)>,
    ) -> Vec<TimelineEntry> {
        if !exec.action_id.starts_with("filesystem__")
            || exec.action_id == "filesystem__list_workspaces"
        {
            return Vec::new();
        }
        let Ok(args) = serde_json::from_str::<Value>(&exec.input_json) else {
            return Vec::new();
        };
        let Some(raw_path) = args.get("path").and_then(Value::as_str) else {
            return Vec::new();
        };
        let Ok(uri) = parse_workspace_uri(raw_path) else {
            return Vec::new();
        };
        if uri.subpath == "." || uri.subpath.is_empty() {
            return Vec::new();
        }
        let Some((_, root_path)) = workspace_roots.get(&uri.alias) else {
            return Vec::new();
        };
        let Ok(canonical_root) = fs::canonicalize(root_path) else {
            return Vec::new();
        };

        let mut discovered = Vec::new();
        let mut current_rel = String::new();
        for segment in uri
            .subpath
            .split('/')
            .filter(|s| !s.is_empty() && *s != ".")
        {
            if !current_rel.is_empty() {
                current_rel.push('/');
            }
            current_rel.push_str(segment);

            let candidate_dir = canonical_root.join(&current_rel);
            let Ok(canonical_dir) = fs::canonicalize(&candidate_dir) else {
                continue;
            };
            if !canonical_dir.starts_with(&canonical_root) || !canonical_dir.is_dir() {
                continue;
            }
            let key = (uri.alias.clone(), current_rel.clone());
            if self.loaded_nested_agents_md.contains(&key) {
                continue;
            }
            let Some(content) = read_agents_md_at(&canonical_root, &canonical_dir) else {
                continue;
            };
            self.loaded_nested_agents_md.insert(key);
            discovered.push(TimelineEntry {
                seq,
                kind: TimelineEntryKind::StructuralDelta,
                execution_id: None,
                payload: TimelinePayload::UserLine(format!(
                    "<workspace_nested_agents_md uri=\"{}\">\n{}\n</workspace_nested_agents_md>",
                    format_workspace_uri(&uri.alias, &format!("{current_rel}/AGENTS.md")),
                    content
                )),
            });
        }

        discovered
    }

    fn lookup_execution_owner(
        &mut self,
        control: &ControlPlane,
        execution_id: &ExecutionId,
    ) -> Option<ActorId> {
        if let Some(owner) = self.known_executions.get(execution_id) {
            return Some(owner.clone());
        }
        if let Ok(exec) = control.get_execution_internal(execution_id) {
            self.known_executions
                .insert(execution_id.clone(), exec.agent_id.clone());
            return Some(exec.agent_id);
        }
        None
    }

    fn append_config_deltas(&mut self, snapshot: &ConfigSnapshot) -> Result<(), AppError> {
        if snapshot.global_rev != self.last_seen_global_rev {
            self.timeline.push(TimelineEntry {
                seq: self.last_seen_seq,
                kind: TimelineEntryKind::StructuralDelta,
                execution_id: None,
                payload: TimelinePayload::UserLine(format!(
                    "[contract_delta: global_instructions_updated gen={} global_rev={}]\n{}",
                    snapshot.gen_id, snapshot.global_rev, snapshot.payload.global.instructions
                )),
            });
            self.last_seen_global_rev = snapshot.global_rev;
        }

        if let Some(agent) = snapshot.payload.managed_agents.get(&self.actor_id) {
            let new_agent_rev = snapshot
                .managed_agent_revs
                .get(&self.actor_id)
                .copied()
                .unwrap_or(1);
            if new_agent_rev != self.last_seen_own_agent_rev {
                let domains = agent
                    .capability_domains
                    .iter()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ");
                self.timeline.push(TimelineEntry {
                    seq: self.last_seen_seq,
                    kind: TimelineEntryKind::StructuralDelta,
                    execution_id: None,
                    payload: TimelinePayload::UserLine(format!(
                        "[contract_delta: managed_agent_updated gen={} rev={new_agent_rev}] capability_domains=[{domains}]\nsoul:\n{}",
                        snapshot.gen_id, agent.soul
                    )),
                });
                self.last_seen_own_agent_rev = new_agent_rev;
            }
        }

        for p_id in &self.last_seen_participants {
            let Some(actor) = snapshot.payload.actors.get(p_id) else {
                continue;
            };
            let new_rev = snapshot.actor_revs.get(p_id).copied().unwrap_or(1);
            if self.last_seen_actor_revs.get(p_id).copied() != Some(new_rev) {
                self.timeline.push(TimelineEntry {
                    seq: self.last_seen_seq,
                    kind: TimelineEntryKind::StructuralDelta,
                    execution_id: None,
                    payload: TimelinePayload::UserLine(format!(
                        "[contract_delta: actor_profile_updated gen={}] actor=`{}` rev={new_rev} display_name={:?} profile={:?}",
                        snapshot.gen_id, actor.id, actor.display_name, actor.profile
                    )),
                });
                self.last_seen_actor_revs.insert(p_id.clone(), new_rev);
            }
        }

        self.last_seen_config_gen = snapshot.gen_id;
        Ok(())
    }

    pub fn rendered_bytes(&self) -> usize {
        let prefix_bytes = self.stable_prefix.byte_len();
        let checkpoint_bytes = self
            .checkpoint
            .as_ref()
            .map_or(0, |cp| cp.summary_text.len().saturating_add(64));
        let timeline_bytes: usize = self.timeline.iter().map(TimelineEntry::byte_len).sum();
        prefix_bytes
            .saturating_add(checkpoint_bytes)
            .saturating_add(timeline_bytes)
    }

    pub fn record_usage(&mut self, rendered_bytes: usize, input_tokens: u64) {
        self.last_measured_bytes = rendered_bytes;
        self.last_measured_input_tokens = Some(input_tokens);
    }

    pub fn estimate_input_tokens(&self) -> u64 {
        let current_bytes = self.rendered_bytes();
        match self.last_measured_input_tokens {
            Some(measured) => {
                let delta_bytes = current_bytes.saturating_sub(self.last_measured_bytes);
                measured.saturating_add(estimate_tokens_from_bytes(delta_bytes))
            }
            None => estimate_tokens_from_bytes(current_bytes),
        }
    }

    pub fn should_hard_compact(&self, profile: &ModelProfile) -> bool {
        !self.timeline.is_empty()
            && self.estimate_input_tokens()
                >= CompactionBudget::from_profile(profile).hard_trigger_tokens
    }

    pub fn should_soft_compact(&self, profile: &ModelProfile) -> bool {
        !self.timeline.is_empty()
            && self.estimate_input_tokens()
                >= CompactionBudget::from_profile(profile).soft_trigger_tokens
    }

    pub fn prepare_compaction_plan(
        &self,
        profile: &ModelProfile,
        trigger: CompactionTrigger,
    ) -> Option<CompactionPlan> {
        let budget = CompactionBudget::from_profile(profile);
        plan_compaction(&self.timeline, self.checkpoint.as_ref(), &budget, trigger)
    }

    pub fn apply_compaction(
        &mut self,
        control: &ControlPlane,
        registry: &CapabilityDomainRegistry,
        plan: &CompactionPlan,
        summary_text: String,
        trigger: CompactionTrigger,
        fallback_drop: bool,
    ) -> Result<PromptCheckpoint, AppError> {
        let snapshot = control.snapshot();
        let room = control.get_room_internal(&self.room_id)?;
        let participants_with_seq = control.list_room_participants_with_seq(&self.room_id)?;
        let workspace_roots = control.list_room_workspace_roots(&self.room_id)?;
        let schedules = control.list_schedules_internal(&self.room_id)?;
        let eligible = control.list_eligible_memory_curated(&room, &self.actor_id, &snapshot)?;
        let cur_membership_rev = control.room_membership_rev();
        let other_joined_rooms = control.list_other_joined_rooms(&self.actor_id, &self.room_id)?;

        self.stable_prefix = build_stable_prefix(
            &snapshot,
            registry,
            &room,
            &self.actor_id,
            &participants_with_seq,
            &other_joined_rooms,
            &workspace_roots,
            &schedules,
            &eligible,
        )?;

        if !snapshot.payload.managed_agents.contains_key(&self.actor_id) {
            return Err(AppError::NotFound(format!(
                "managed agent `{}` missing",
                self.actor_id
            )));
        }

        self.last_seen_config_gen = snapshot.gen_id;
        self.last_seen_global_rev = snapshot.global_rev;
        self.last_seen_own_agent_rev = snapshot
            .managed_agent_revs
            .get(&self.actor_id)
            .copied()
            .unwrap_or(1);
        self.last_seen_snapshot_memory_revs = snapshot.memory_revs.clone();
        self.injected_memory_ids = eligible.keys().cloned().collect();
        self.last_seen_other_rooms = other_joined_rooms;
        self.last_seen_membership_rev = cur_membership_rev;
        self.last_seen_workspaces = workspace_roots
            .iter()
            .map(|(alias, (ws_id, _))| (alias.clone(), ws_id.clone()))
            .collect();
        self.last_seen_participants.clear();
        self.last_seen_actor_revs.clear();
        for (p_id, _) in &participants_with_seq {
            self.last_seen_participants.insert(p_id.clone());
            if let Some(rev) = snapshot.actor_revs.get(p_id) {
                self.last_seen_actor_revs.insert(p_id.clone(), *rev);
            }
        }
        // Clear nested AGENTS.md cache so post-compaction accesses re-inject directory guidance cleanly.
        self.loaded_nested_agents_md.clear();

        let cut = plan.cut_idx.min(self.timeline.len());
        self.timeline.drain(..cut);

        let checkpoint = PromptCheckpoint {
            room_id: self.room_id.clone(),
            actor_id: self.actor_id.clone(),
            compacted_through_seq: plan.compacted_through_seq,
            summary_text,
            dropped_entries: plan.dropped_entries,
            trigger,
            fallback_drop,
            updated_at_unix_ms: now_unix_ms(),
        };
        self.checkpoint = Some(checkpoint.clone());
        self.last_measured_input_tokens = None;
        self.last_measured_bytes = 0;

        Ok(checkpoint)
    }
}

pub(crate) fn format_inline_execution_output(exec: &Execution) -> String {
    let body = match &exec.result_payload {
        Some(payload) if !payload.is_empty() => {
            if payload.len() <= INLINE_EXECUTION_OUTPUT_MAX_BYTES {
                payload.clone()
            } else {
                let (head_bytes, tail_bytes) = if exec.action_id == "shell__run" {
                    (SHELL_INLINE_HEAD_BYTES, SHELL_INLINE_TAIL_BYTES)
                } else {
                    (DEFAULT_INLINE_HEAD_BYTES, DEFAULT_INLINE_TAIL_BYTES)
                };
                let head_end = floor_char_boundary(payload, head_bytes);
                let tail_start =
                    ceil_char_boundary(payload, payload.len().saturating_sub(tail_bytes))
                        .max(head_end);
                let tail_len = payload.len().saturating_sub(tail_start);
                let preview = truncate_utf8_head_tail(payload, head_bytes, tail_bytes);
                format!(
                    "[output truncated inline: showing first {head_end} + last {tail_len} of {} bytes; read omitted middle via history__read_execution(execution_id=\"{}\", stream=\"result\", offset={head_end}, limit=8192)]\n{preview}",
                    payload.len(),
                    exec.id
                )
            }
        }
        _ => exec.result_message.clone(),
    };

    if exec.status == ExecutionStatus::Succeeded {
        body
    } else if body == exec.result_message {
        format!("status={}: {}", exec.status.as_str(), exec.result_message)
    } else {
        format!(
            "status={}: {}\n{body}",
            exec.status.as_str(),
            exec.result_message
        )
    }
}

fn format_event_ts(unix_ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(unix_ms).map_or_else(
        || unix_ms.to_string(),
        |dt| dt.format("%Y-%m-%dT%H:%M:%SZ").to_string(),
    )
}

#[allow(clippy::too_many_arguments)]
fn build_stable_prefix(
    snapshot: &ConfigSnapshot,
    registry: &CapabilityDomainRegistry,
    room: &Room,
    actor_id: &ActorId,
    participants_with_seq: &[(ActorId, u64)],
    other_joined_rooms: &BTreeMap<RoomId, String>,
    workspace_roots: &BTreeMap<String, (WorkspaceId, PathBuf)>,
    schedules: &[Schedule],
    eligible_memories: &BTreeMap<MemoryId, (MemoryStore, Vec<MemoryCuratedEntry>)>,
) -> Result<PromptItem, AppError> {
    let actor = snapshot
        .payload
        .actors
        .get(actor_id)
        .ok_or_else(|| AppError::NotFound(format!("actor `{actor_id}` missing")))?;
    let managed_agent = snapshot
        .payload
        .managed_agents
        .get(actor_id)
        .ok_or_else(|| AppError::NotFound(format!("managed agent `{actor_id}` missing")))?;

    let own_agent_rev = snapshot
        .managed_agent_revs
        .get(actor_id)
        .copied()
        .unwrap_or(1);
    let own_actor_rev = snapshot.actor_revs.get(actor_id).copied().unwrap_or(1);

    let domain_summaries: Vec<DomainSummary> =
        registry.domain_summaries(&managed_agent.capability_domains);
    let mut domains_section = String::new();
    for domain in domain_summaries {
        domains_section.push_str(&format!(
            "- `{}` ({}): {}\n",
            domain.id, domain.name, domain.description
        ));
    }
    if domains_section.is_empty() {
        domains_section.push_str("(none assigned)\n");
    }

    let participants_json: Vec<Value> = participants_with_seq
        .iter()
        .map(|(p_id, joined_seq)| {
            let p_actor = snapshot.payload.actors.get(p_id);
            let managed = snapshot.payload.managed_agents.contains_key(p_id);
            json!({
                "actor_id": p_id,
                "joined_seq": joined_seq,
                "managed": managed,
                "display_name": p_actor.map(|a| a.display_name.as_str()).unwrap_or(""),
                "profile": p_actor.map(|a| a.profile.as_str()).unwrap_or(""),
            })
        })
        .collect();

    let other_rooms_section = format_other_rooms(other_joined_rooms);

    let mut workspaces_section = String::new();
    for (alias, (workspace_id, root_path)) in workspace_roots {
        let uri = format_workspace_uri(alias, ".");
        let root_agents = read_root_agents_md(root_path);
        workspaces_section.push_str(&format!(
            "- alias=`{alias}` uri=`{uri}` workspace_id=`{workspace_id}`\n"
        ));
        if let Some(content) = root_agents {
            workspaces_section.push_str(&format!(
                "<workspace_root_agents_md uri=\"{uri}/AGENTS.md\">\n{content}\n</workspace_root_agents_md>\n"
            ));
        }
    }
    if workspaces_section.is_empty() {
        workspaces_section.push_str("(none attached)\n");
    }

    let schedules_json: Vec<Value> = schedules
        .iter()
        .map(|s| {
            json!({
                "schedule_id": s.id,
                "target_actor_id": s.target_actor_id,
                "spec_kind": s.spec_kind.as_str(),
                "spec_expr": s.spec_expr,
                "timezone": s.timezone,
                "enabled": s.enabled,
                "instruction": s.instruction,
            })
        })
        .collect();

    let mut memory_section = String::new();
    for (store, curated) in eligible_memories.values() {
        memory_section.push_str(&format!(
            "### Store `{}` ({}) — {}\n",
            store.id, store.name, store.purpose
        ));
        if curated.is_empty() {
            memory_section.push_str("(empty)\n");
        } else {
            for entry in curated {
                memory_section.push_str(&format!("- {}: {}\n", entry.entry_key, entry.content));
            }
        }
    }
    if memory_section.is_empty() {
        memory_section.push_str("(none eligible)\n");
    }

    let content = format!(
        "## Fathom v2 Harness Contract\n\
         You operate inside a deterministic multi-actor room runtime.\n\
         - Strict Tool-Only Turn Contract: Every turn MUST invoke one or more API tools (`room__post_message`, `room__pass`, `room__compact`, or domain actions). Plain-text output without a tool call is invalid and rejected.\n\
         - To speak in the current room—or post directly to another room you participate in (listed under `Other Joined Rooms`)—call `room__post_message` (`content`, optional `room_id`, optional `in_reply_to`). Address or hand off to peers with `@actor_id`; when handing off across rooms, include self-contained context since peers only see messages in rooms they share.\n\
         - Room Isolation & Cross-Room State: Each room maintains an isolated message timeline and `history__*` scope—messages in one room are never visible in other rooms. Keep static identity and directives in `soul`, and persist mutable cross-room or per-run state in scoped `MemoryStore`s (`only_in_rooms`, key-based `memory__upsert_curated` overwrite, `memory__delete_curated` archive, `memory__update_store` / `memory__delete_store`).\n\
         - Coordinating Multi-Room Workflows (`harness`): Before creating actors or rooms for a workflow, design its room topology (set `max_concurrent_turns: 1` for sequential discussions/games vs `null` for parallel work), static vs mutable state boundaries (assign scoped `MemoryStore`s with clear key/reset conventions in `purpose`), required `capability_domains` (`memory`, `history`, etc.) so participants remain self-sufficient, and `harness__create_schedule` (`after`/`interval`) deadlines whenever a phase or workflow must advance even if participants settle into silence (`room__pass`).\n\
         - If no reply or action is warranted (e.g., another peer handles it, nothing new on a scheduled check, or simple acknowledgment with no new action), call `room__pass`.\n\
         - When working history grows long or switching tasks, call `room__compact` (optional `focus`) to summarize older events cleanly.\n\
         - Workspace paths use `workspace://<alias>` or `workspace://<alias>/<subpath>`. Nested subdirectory `AGENTS.md` files inject automatically once when you access paths inside subdirectories.\n\
         - Tool outputs above {INLINE_EXECUTION_OUTPUT_MAX_BYTES} bytes are truncated inline (tail-preserved for `shell__run`, head+tail for others); use `history__read_execution` (`stream=\"result\"` or `\"input\"`) with the exact suggested `offset` and `limit` (up to 11,776 bytes) to read omitted bytes without re-truncation. Long executions transition to background (`ExecutionUpdated`) and finish asynchronously.\n\
         - When working history has been compacted, recall earlier verbatim messages or events on demand via `history__search_messages` and `history__read_events`.\n\n\
         ## Layer 1 — Global Harness Instructions (global_rev={})\n\
         {}\n\n\
         ## Layer 2 — Actor Identity (actor_id=`{}`, rev={own_actor_rev})\n\
         display_name: {}\n\
         profile: {}\n\n\
         ## Layer 3 — ManagedAgent Soul (rev={own_agent_rev})\n\
         {}\n\n\
         ## Room Baseline Anchor\n\
         room_id: {}\n\
         title: {}\n\
         max_concurrent_turns: {}\n\
         config_gen_id: {}\n\n\
         ## Assigned Capability Domains\n\
         {}\n\
         ## Initial Participants (joined_seq order)\n\
         {}\n\n\
         ## Initial Other Joined Rooms\n\
         {}\n\n\
         ## Initial Attached Workspaces & Layer 4 Root AGENTS.md\n\
         {}\n\n\
         ## Initial Room Schedules\n\
         {}\n\n\
         ## Initial Eligible Curated Memory Stores\n\
         {}",
        snapshot.global_rev,
        snapshot.payload.global.instructions,
        actor.id,
        actor.display_name,
        actor.profile,
        managed_agent.soul,
        room.id,
        room.title,
        room.max_concurrent_turns
            .map_or_else(|| "unlimited".to_string(), |n| n.to_string()),
        snapshot.gen_id,
        domains_section,
        serde_json::to_string_pretty(&participants_json).unwrap_or_else(|_| "[]".to_string()),
        other_rooms_section,
        workspaces_section.trim_end(),
        serde_json::to_string_pretty(&schedules_json).unwrap_or_else(|_| "[]".to_string()),
        memory_section.trim_end(),
    );

    Ok(PromptItem::Message {
        role: "system".to_string(),
        label: "system_prefix".to_string(),
        content,
    })
}

fn format_other_rooms(other_rooms: &BTreeMap<RoomId, String>) -> String {
    let mut text = String::new();
    for (room_id, title) in other_rooms {
        text.push_str(&format!("- room_id=`{room_id}` title={title:?}\n"));
    }
    if text.is_empty() {
        "(none)".to_string()
    } else {
        text.trim_end().to_string()
    }
}

fn render_joined_rooms_delta(other_rooms: &BTreeMap<RoomId, String>) -> String {
    format!(
        "[contract_delta: joined_rooms_updated] other_joined_rooms:\n{}",
        format_other_rooms(other_rooms)
    )
}

fn render_memory_store_delta(
    store: &MemoryStore,
    curated: &[MemoryCuratedEntry],
    newly_eligible: bool,
) -> String {
    let reason = if newly_eligible {
        "became_eligible"
    } else {
        "updated"
    };
    let mut text = format!(
        "[contract_delta: memory_store_{reason}] id=`{}` name={:?} purpose={:?}\n",
        store.id, store.name, store.purpose
    );
    if curated.is_empty() {
        text.push_str("(empty)");
    } else {
        for entry in curated {
            text.push_str(&format!("- {}: {}\n", entry.entry_key, entry.content));
        }
    }
    text.trim_end().to_string()
}

fn read_root_agents_md(workspace_root: &Path) -> Option<String> {
    let canonical_root = fs::canonicalize(workspace_root).ok()?;
    read_agents_md_at(&canonical_root, &canonical_root)
}

fn read_agents_md_at(canonical_root: &Path, dir: &Path) -> Option<String> {
    let candidate = dir.join("AGENTS.md");
    let canonical_candidate = fs::canonicalize(&candidate).ok()?;
    if !canonical_candidate.starts_with(canonical_root) || !canonical_candidate.is_file() {
        return None;
    }
    let raw = fs::read_to_string(&canonical_candidate).ok()?;
    Some(truncate_utf8_preview(&raw, ROOT_AGENTS_MD_MAX_BYTES))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use fathom_protocol::{
        ActorId, CommitConfigGenerationRequest, CompactionTrigger, CreateActorRequest,
        CreateMemoryStoreRequest, CreateRoomRequest, CreateWorkspaceRequest, Execution,
        ExecutionId, ExecutionMode, ExecutionStatus, MemoryId, MemoryReaders, RoomEventKind,
        RoomId, RoomVisibilityRule, UpsertManagedAgentInput, UpsertMemoryCuratedRequest,
    };
    use tempfile::tempdir;

    use super::{INLINE_EXECUTION_OUTPUT_MAX_BYTES, PromptEpoch, format_inline_execution_output};
    use crate::agent::types::PromptItem;
    use crate::capability_domain::CapabilityDomainRegistry;
    use crate::control::ControlPlane;

    #[test]
    fn format_inline_execution_output_enforces_12kb_cap_and_shell_keeps_tail() {
        let make_exec = |action_id: &str, payload: String| Execution {
            id: ExecutionId::new("exec_cap"),
            room_id: RoomId::new("room-1"),
            agent_id: ActorId::new("builder"),
            initiated_by_actor_id: ActorId::new("builder"),
            action_id: action_id.to_string(),
            input_json: "{}".to_string(),
            status: ExecutionStatus::Succeeded,
            result_message: "ok".to_string(),
            result_payload: Some(payload),
            created_at_unix_ms: 1,
            updated_at_unix_ms: 1,
        };

        let large = format!(
            "{}{}{}",
            "H".repeat(9_000),
            "M".repeat(12_000),
            "T".repeat(9_000)
        );
        let shell_out = format_inline_execution_output(&make_exec("shell__run", large.clone()));
        assert!(shell_out.contains("offset=4096, limit=8192"));
        assert!(shell_out.contains(&"T".repeat(8_000)));
        assert!(!shell_out.contains(&"H".repeat(5_000)));

        let read_out = format_inline_execution_output(&make_exec("filesystem__read", large));
        assert!(read_out.contains("offset=8192, limit=8192"));
        assert!(read_out.contains(&"H".repeat(8_000)));
        assert!(!read_out.contains(&"T".repeat(5_000)));

        let page_chunk = "P".repeat(INLINE_EXECUTION_OUTPUT_MAX_BYTES - 64);
        let read_res = format_inline_execution_output(&make_exec(
            "history__read_execution",
            page_chunk.clone(),
        ));
        assert_eq!(read_res, page_chunk);
    }

    #[tokio::test]
    async fn prompt_epoch_keeps_prefix_byte_identical_across_config_deltas_and_rebuilds_on_privacy_revoke()
     {
        let dir = tempdir().expect("tempdir");
        let ws_dir = dir.path().join("backend");
        std::fs::create_dir_all(ws_dir.join("crates/auth")).expect("create nested dir");
        std::fs::write(ws_dir.join("AGENTS.md"), "ROOT BACKEND RULES").expect("root AGENTS");
        std::fs::write(
            ws_dir.join("crates/auth/AGENTS.md"),
            "NESTED AUTH SECRET SHOULD NOT PRELOAD",
        )
        .expect("nested AGENTS");

        let (control, _) =
            ControlPlane::open(&dir.path().join("fathom.db"), "127.0.0.1:0").expect("open control");
        let registry = CapabilityDomainRegistry::build_default_registry(control.clone());
        let admin = ActorId::new("admin");

        control
            .create_actor(
                &admin,
                CreateActorRequest {
                    parent_gen_id: 1,
                    reason: "add alice".to_string(),
                    id: ActorId::new("alice"),
                    display_name: "Alice".to_string(),
                    profile: "Owner".to_string(),
                    debounce_ms: 0,
                    disabled: false,
                    managed_agent: None,
                },
            )
            .expect("alice");
        control
            .create_actor(
                &admin,
                CreateActorRequest {
                    parent_gen_id: 2,
                    reason: "add bob".to_string(),
                    id: ActorId::new("bob"),
                    display_name: "Bob".to_string(),
                    profile: "Teammate".to_string(),
                    debounce_ms: 0,
                    disabled: false,
                    managed_agent: None,
                },
            )
            .expect("bob");
        control
            .create_actor(
                &admin,
                CreateActorRequest {
                    parent_gen_id: 3,
                    reason: "add architect".to_string(),
                    id: ActorId::new("architect"),
                    display_name: "Architect".to_string(),
                    profile: "Systems".to_string(),
                    debounce_ms: 0,
                    disabled: false,
                    managed_agent: Some(UpsertManagedAgentInput {
                        soul: "Follow rules.".to_string(),
                        model_profile_id: None,
                        capability_domains: BTreeSet::from(["filesystem".to_string()]),
                    }),
                },
            )
            .expect("architect");

        let priv_mem = MemoryId::new("mem:alice:private");
        control
            .create_memory_store(
                &admin,
                CreateMemoryStoreRequest {
                    id: priv_mem.clone(),
                    name: "Alice Private".to_string(),
                    purpose: "Sole external actor memory".to_string(),
                    readers: MemoryReaders::AllManagedAgents,
                    room_condition: RoomVisibilityRule::OnlyWhenSoleExternalActor {
                        actor_id: ActorId::new("alice"),
                    },
                    max_entries: 10,
                    max_bytes: 4096,
                },
            )
            .expect("priv store");
        control
            .upsert_memory_curated(
                &admin,
                UpsertMemoryCuratedRequest {
                    memory_id: priv_mem,
                    entry_key: "secret_pin".to_string(),
                    content: "SECRET_PIN_9988".to_string(),
                },
            )
            .expect("curated secret");

        let ws = control
            .create_workspace(
                &admin,
                CreateWorkspaceRequest {
                    id: None,
                    project_id: None,
                    name: "backend".to_string(),
                    root_path: ws_dir.display().to_string(),
                },
            )
            .expect("ws");
        let room = control
            .create_room(
                &admin,
                CreateRoomRequest {
                    id: Some(RoomId::new("room-dm")),
                    title: "DM".to_string(),
                    max_concurrent_turns: None,
                },
            )
            .expect("room");
        control
            .append_room_events(
                &admin,
                &room.id,
                vec![
                    RoomEventKind::WorkspaceAttached {
                        workspace_id: ws.id,
                        alias: "backend".to_string(),
                    },
                    RoomEventKind::ParticipantAdded {
                        target_actor_id: ActorId::new("alice"),
                    },
                    RoomEventKind::ParticipantAdded {
                        target_actor_id: ActorId::new("architect"),
                    },
                ],
            )
            .await
            .expect("setup batch");

        let mut epoch =
            PromptEpoch::initialize(&control, &registry, &room.id, &ActorId::new("architect"))
                .expect("init epoch");
        let turn1 = epoch.render_items(None, &[]);
        assert_eq!(turn1.len(), 2);
        match &turn1[0] {
            PromptItem::Message { role, content, .. } => {
                assert_eq!(role, "system");
                assert!(content.contains("ROOT BACKEND RULES"));
                assert!(!content.contains("NESTED AUTH SECRET"));
                assert!(content.contains("SECRET_PIN_9988"));
                assert!(!content.contains("filesystem__read"));
            }
            other => panic!("expected system message, got {other:?}"),
        }

        // Update global instructions -> ContractDelta appended; stable_prefix MUST stay byte-identical.
        let mut next_payload = control.snapshot().payload.clone();
        next_payload.global.instructions = "NEW GLOBAL INSTRUCTION RULE".to_string();
        control
            .commit_config_generation(
                &admin,
                CommitConfigGenerationRequest {
                    parent_gen_id: control.snapshot().gen_id,
                    reason: "update global".to_string(),
                    payload: next_payload,
                },
            )
            .expect("commit global update");

        let sync2 = epoch.sync_epoch(&control, &registry).expect("sync2");
        assert!(!sync2.rebuilt_epoch);
        let turn2 = epoch.render_items(None, &[]);
        assert_eq!(turn2[0], turn1[0]);
        assert!(turn2.iter().skip(1).any(|item| matches!(
            item,
            PromptItem::Message { content, .. } if content.contains("NEW GLOBAL INSTRUCTION RULE")
        )));

        // Second external actor `bob` joins -> OnlyWhenSoleExternalActor revokes Alice's private memory!
        control
            .append_room_events(
                &admin,
                &room.id,
                vec![RoomEventKind::ParticipantAdded {
                    target_actor_id: ActorId::new("bob"),
                }],
            )
            .await
            .expect("add bob");

        let sync3 = epoch.sync_epoch(&control, &registry).expect("sync3");
        assert!(sync3.rebuilt_epoch);
        let turn3 = epoch.render_items(None, &[]);
        assert!(!turn3.iter().any(|item| matches!(
            item,
            PromptItem::Message { content, .. } if content.contains("SECRET_PIN_9988")
        )));
    }

    #[tokio::test]
    async fn prompt_epoch_pairs_own_tools_discovers_nested_agents_and_reloads_after_compaction() {
        let dir = tempdir().expect("tempdir");
        let ws_dir = dir.path().join("backend");
        std::fs::create_dir_all(ws_dir.join("crates/auth/src")).expect("create nested dir");
        std::fs::write(ws_dir.join("AGENTS.md"), "ROOT RULES").expect("root AGENTS");
        std::fs::write(ws_dir.join("crates/auth/AGENTS.md"), "AUTH SUBDIR RULES")
            .expect("nested AGENTS");
        std::fs::write(ws_dir.join("crates/auth/src/lib.rs"), "pub fn ok() {}").expect("src file");

        let (control, _) =
            ControlPlane::open(&dir.path().join("fathom.db"), "127.0.0.1:0").expect("open control");
        let registry = CapabilityDomainRegistry::build_default_registry(control.clone());
        let admin = ActorId::new("admin");
        let arch = ActorId::new("architect");
        control
            .create_actor(
                &admin,
                CreateActorRequest {
                    parent_gen_id: 1,
                    reason: "add architect".to_string(),
                    id: arch.clone(),
                    display_name: "Architect".to_string(),
                    profile: "Systems".to_string(),
                    debounce_ms: 0,
                    disabled: false,
                    managed_agent: Some(UpsertManagedAgentInput {
                        soul: "Follow rules.".to_string(),
                        model_profile_id: None,
                        capability_domains: BTreeSet::from(["filesystem".to_string()]),
                    }),
                },
            )
            .expect("architect");
        let ws = control
            .create_workspace(
                &admin,
                CreateWorkspaceRequest {
                    id: None,
                    project_id: None,
                    name: "backend".to_string(),
                    root_path: ws_dir.display().to_string(),
                },
            )
            .expect("ws");
        let room = control
            .create_room(
                &admin,
                CreateRoomRequest {
                    id: Some(RoomId::new("room-nested")),
                    title: "Nested".to_string(),
                    max_concurrent_turns: None,
                },
            )
            .expect("room");
        control
            .append_room_events(
                &admin,
                &room.id,
                vec![
                    RoomEventKind::WorkspaceAttached {
                        workspace_id: ws.id,
                        alias: "backend".to_string(),
                    },
                    RoomEventKind::ParticipantAdded {
                        target_actor_id: arch.clone(),
                    },
                ],
            )
            .await
            .expect("setup");

        let mut epoch =
            PromptEpoch::initialize(&control, &registry, &room.id, &arch).expect("init");

        // Own execution reading a deep file injects nested AGENTS.md cleanly regardless of payload content.
        let e1 = control
            .start_execution(
                &room.id,
                &arch,
                &arch,
                "filesystem__read",
                "{\"path\":\"workspace://backend/crates/auth/src/lib.rs\"}",
                ExecutionMode::Await,
            )
            .await
            .expect("start e1");
        control
            .finish_execution(
                &e1.id,
                ExecutionStatus::Succeeded,
                "ok",
                Some("pub fn ok() {}"),
            )
            .await
            .expect("finish e1");

        epoch.sync_epoch(&control, &registry).expect("sync e1");
        let items1 = epoch.render_items(None, &[]);
        assert!(items1.iter().any(|item| matches!(
            item,
            PromptItem::FunctionCall { call_id, name, .. }
                if call_id == e1.id.as_str() && name == "filesystem__read"
        )));
        assert!(items1.iter().any(|item| matches!(
            item,
            PromptItem::FunctionCallOutput { call_id, output }
                if call_id == e1.id.as_str() && output == "pub fn ok() {}"
        )));
        let nested_count_1 = items1
            .iter()
            .filter(|item| matches!(
                item,
                PromptItem::Message { content, .. }
                    if content.contains("<workspace_nested_agents_md uri=\"workspace://backend/crates/auth/AGENTS.md\">")
                        && content.contains("AUTH SUBDIR RULES")
            ))
            .count();
        assert_eq!(nested_count_1, 1);

        // Second read inside same subdir does NOT re-inject AGENTS.md in the same epoch.
        let e2 = control
            .start_execution(
                &room.id,
                &arch,
                &arch,
                "filesystem__list",
                "{\"path\":\"workspace://backend/crates/auth\"}",
                ExecutionMode::Await,
            )
            .await
            .expect("start e2");
        control
            .finish_execution(
                &e2.id,
                ExecutionStatus::Succeeded,
                "ok",
                Some("AGENTS.md\nsrc/"),
            )
            .await
            .expect("finish e2");
        epoch.sync_epoch(&control, &registry).expect("sync e2");
        let items2 = epoch.render_items(None, &[]);
        let nested_count_2 = items2
            .iter()
            .filter(|item| {
                matches!(
                    item,
                    PromptItem::Message { content, .. } if content.contains("AUTH SUBDIR RULES")
                )
            })
            .count();
        assert_eq!(nested_count_2, 1);

        // Compaction clears loaded_nested_agents_md so subsequent reads re-inject nested AGENTS.md cleanly.
        let profile = control.snapshot().payload.global.model_profiles["default"].clone();
        let plan = epoch
            .prepare_compaction_plan(&profile, CompactionTrigger::Manual)
            .expect("compaction plan");
        epoch
            .apply_compaction(
                &control,
                &registry,
                &plan,
                "compacted summary".to_string(),
                CompactionTrigger::Manual,
                false,
            )
            .expect("apply compaction");

        let e3 = control
            .start_execution(
                &room.id,
                &arch,
                &arch,
                "filesystem__read",
                "{\"path\":\"workspace://backend/crates/auth/src/lib.rs\"}",
                ExecutionMode::Await,
            )
            .await
            .expect("start e3");
        control
            .finish_execution(
                &e3.id,
                ExecutionStatus::Succeeded,
                "ok",
                Some("pub fn ok() {}"),
            )
            .await
            .expect("finish e3");
        epoch.sync_epoch(&control, &registry).expect("sync e3");
        let items3 = epoch.render_items(None, &[]);
        assert!(items3.iter().any(|item| matches!(
            item,
            PromptItem::Message { content, .. } if content.contains("AUTH SUBDIR RULES")
        )));
    }

    #[tokio::test]
    async fn prompt_epoch_tracks_other_joined_rooms_without_breaking_prefix_and_rebuilds_on_store_delete()
     {
        let dir = tempdir().expect("tempdir");
        let (control, _) =
            ControlPlane::open(&dir.path().join("fathom.db"), "127.0.0.1:0").expect("open control");
        let registry = CapabilityDomainRegistry::build_default_registry(control.clone());
        let admin = ActorId::new("admin");
        let arch = ActorId::new("architect");
        control
            .create_actor(
                &admin,
                CreateActorRequest {
                    parent_gen_id: 1,
                    reason: "add architect".to_string(),
                    id: arch.clone(),
                    display_name: "Architect".to_string(),
                    profile: "Systems".to_string(),
                    debounce_ms: 0,
                    disabled: false,
                    managed_agent: Some(UpsertManagedAgentInput {
                        soul: "Coordinate cleanly.".to_string(),
                        model_profile_id: None,
                        capability_domains: BTreeSet::from(["memory".to_string()]),
                    }),
                },
            )
            .expect("architect");

        let room_a = control
            .create_room(
                &admin,
                CreateRoomRequest {
                    id: Some(RoomId::new("room-a")),
                    title: "Room A".to_string(),
                    max_concurrent_turns: None,
                },
            )
            .expect("room_a");
        let room_b = control
            .create_room(
                &admin,
                CreateRoomRequest {
                    id: Some(RoomId::new("room-b")),
                    title: "Room B".to_string(),
                    max_concurrent_turns: None,
                },
            )
            .expect("room_b");
        let room_c = control
            .create_room(
                &admin,
                CreateRoomRequest {
                    id: Some(RoomId::new("room-c")),
                    title: "Room C".to_string(),
                    max_concurrent_turns: None,
                },
            )
            .expect("room_c");

        for room_id in [&room_a.id, &room_b.id] {
            control
                .append_room_events(
                    &admin,
                    room_id,
                    vec![RoomEventKind::ParticipantAdded {
                        target_actor_id: arch.clone(),
                    }],
                )
                .await
                .expect("join initial rooms");
        }

        let store_id = MemoryId::new("mem:team:multi");
        control
            .create_memory_store(
                &admin,
                CreateMemoryStoreRequest {
                    id: store_id.clone(),
                    name: "Team Multi".to_string(),
                    purpose: "Shared state across room-a and room-b".to_string(),
                    readers: MemoryReaders::AllManagedAgents,
                    room_condition: RoomVisibilityRule::OnlyInRooms {
                        room_ids: BTreeSet::from([room_a.id.clone(), room_b.id.clone()]),
                    },
                    max_entries: 4,
                    max_bytes: 1024,
                },
            )
            .expect("create multi-room store");
        control
            .upsert_memory_curated(
                &admin,
                UpsertMemoryCuratedRequest {
                    memory_id: store_id.clone(),
                    entry_key: "shared_key".to_string(),
                    content: "MULTI_ROOM_STATE_1".to_string(),
                },
            )
            .expect("upsert shared state");

        let mut epoch =
            PromptEpoch::initialize(&control, &registry, &room_a.id, &arch).expect("init");
        let turn1 = epoch.render_items(None, &[]);
        let PromptItem::Message { content: sys1, .. } = &turn1[0] else {
            panic!("expected system message");
        };
        assert!(sys1.contains("## Initial Other Joined Rooms"));
        assert!(sys1.contains("room_id=`room-b` title=\"Room B\""));
        assert!(!sys1.contains("room_id=`room-a`"));
        assert!(!sys1.contains("room_id=`room-c`"));
        assert!(sys1.contains("MULTI_ROOM_STATE_1"));
        assert!(sys1.contains("Room Isolation & Cross-Room State"));

        // Joining room-c appends a ContractDelta while keeping stable_prefix byte-identical.
        control
            .append_room_events(
                &admin,
                &room_c.id,
                vec![RoomEventKind::ParticipantAdded {
                    target_actor_id: arch.clone(),
                }],
            )
            .await
            .expect("join room-c");
        let sync2 = epoch.sync_epoch(&control, &registry).expect("sync2");
        assert!(!sync2.rebuilt_epoch);
        let turn2 = epoch.render_items(None, &[]);
        assert_eq!(turn2[0], turn1[0]);
        assert!(turn2.iter().skip(1).any(|item| matches!(
            item,
            PromptItem::Message { content, .. }
                if content.contains("[contract_delta: joined_rooms_updated]")
                    && content.contains("room_id=`room-b`")
                    && content.contains("room_id=`room-c`")
        )));

        // Leaving room-b appends an updated delta still preserving stable_prefix.
        control
            .append_room_events(
                &admin,
                &room_b.id,
                vec![RoomEventKind::ParticipantRemoved {
                    target_actor_id: arch.clone(),
                }],
            )
            .await
            .expect("leave room-b");
        let sync3 = epoch.sync_epoch(&control, &registry).expect("sync3");
        assert!(!sync3.rebuilt_epoch);
        let turn3 = epoch.render_items(None, &[]);
        assert_eq!(turn3[0], turn1[0]);
        let latest_delta = turn3
            .iter()
            .rev()
            .find_map(|item| match item {
                PromptItem::Message { content, .. } => content
                    .rsplit_once("[contract_delta: joined_rooms_updated]")
                    .map(|(_, tail)| tail),
                _ => None,
            })
            .expect("latest joined_rooms_updated delta");
        assert!(latest_delta.contains("room_id=`room-c`"));
        assert!(!latest_delta.contains("room_id=`room-b`"));

        // Deleting the eligible memory store triggers epoch rebuild and purges its content.
        control
            .delete_memory_store(&admin, &store_id)
            .expect("delete memory store");
        let sync4 = epoch.sync_epoch(&control, &registry).expect("sync4");
        assert!(sync4.rebuilt_epoch);
        let turn4 = epoch.render_items(None, &[]);
        assert!(!turn4.iter().any(|item| matches!(
            item,
            PromptItem::Message { content, .. } if content.contains("MULTI_ROOM_STATE_1")
        )));
    }
}
