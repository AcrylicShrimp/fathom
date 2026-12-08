use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use chrono::DateTime;
use fathom_capability_domain::{ActionError, CapabilityActionResult, CapabilityDomainContext};
use fathom_protocol::{
    ActorId, AgentActivityPhase, CompactionTrigger, ExecutionId, ExecutionMode, ExecutionStatus,
    ManagedAgent, MessageId, ModelProfile, ModelProvider, RoomEventKind, RoomId, Schedule,
    ScheduleRunOutcome,
};
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};
use tokio::task::AbortHandle;
use tokio::time::Instant;

use crate::agent::compaction::{
    CompactionBudget, build_fallback_drop_summary, summarize_compaction_plan,
};
use crate::agent::model::ModelClient;
use crate::agent::prompt::PromptEpoch;
use crate::capability_domain::{
    ACTION_BACKGROUND_KEY, CapabilityDomainRegistry, ROOM_COMPACT_TOOL_NAME, ROOM_PASS_TOOL_NAME,
    ROOM_POST_MESSAGE_TOOL_NAME,
};
use crate::control::ControlPlane;
use crate::scheduler::ScheduledTurnOutcome;
use crate::util::{new_id, truncate_utf8_preview};

use super::kernel::KernelCommand;
use super::runtime::RoomRuntimeConfig;

const MAX_SEMANTIC_RETRIES_PER_TURN: usize = 2;

#[derive(Clone)]
pub(super) struct RunnerHandle {
    tx: mpsc::UnboundedSender<RunnerCommand>,
    cancel_map: Arc<Mutex<BTreeMap<ExecutionId, AbortHandle>>>,
}

impl RunnerHandle {
    pub(super) fn send(&self, cmd: RunnerCommand) {
        let _ = self.tx.send(cmd);
    }

    pub(super) fn cancel_execution(&self, execution_id: ExecutionId) {
        let handle = self
            .cancel_map
            .lock()
            .ok()
            .and_then(|mut guard| guard.remove(&execution_id));
        if let Some(abort_handle) = handle {
            abort_handle.abort();
        }
    }
}

pub(super) enum RunnerCommand {
    Wake {
        target_seq: u64,
        dispatch_id: u64,
    },
    ScheduledTurn {
        schedule: Box<Schedule>,
        fired_at_ms: i64,
        reply_tx: oneshot::Sender<ScheduledTurnOutcome>,
    },
    Compact {
        trigger: CompactionTrigger,
        focus: Option<String>,
    },
    Shutdown,
}

type PendingScheduledTurn = (Box<Schedule>, i64, oneshot::Sender<ScheduledTurnOutcome>);

fn apply_runner_command(
    cmd: RunnerCommand,
    pending_wake_seq: &mut u64,
    pending_dispatch_id: &mut u64,
    pending_compact: &mut Option<(CompactionTrigger, Option<String>)>,
    pending_schedules: &mut VecDeque<PendingScheduledTurn>,
) -> bool {
    match cmd {
        RunnerCommand::Wake {
            target_seq,
            dispatch_id,
        } => {
            *pending_wake_seq = (*pending_wake_seq).max(target_seq);
            *pending_dispatch_id = (*pending_dispatch_id).max(dispatch_id);
            true
        }
        RunnerCommand::ScheduledTurn {
            schedule,
            fired_at_ms,
            reply_tx,
        } => {
            pending_schedules.push_back((schedule, fired_at_ms, reply_tx));
            true
        }
        RunnerCommand::Compact { trigger, focus } => {
            *pending_compact = Some((trigger, focus));
            true
        }
        RunnerCommand::Shutdown => false,
    }
}

struct TurnSummary {
    last_seen_seq: u64,
    last_posted_seq: u64,
    posted_messages: usize,
    executions_started: usize,
    called_pass: bool,
    failure_detail: Option<String>,
    skipped_detail: Option<String>,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn spawn_runner(
    room_id: RoomId,
    actor_id: ActorId,
    initial_last_seq: u64,
    initial_wake: bool,
    control: ControlPlane,
    registry: CapabilityDomainRegistry,
    responses: ModelClient,
    config: RoomRuntimeConfig,
    kernel_tx: mpsc::UnboundedSender<KernelCommand>,
    actor_turn_lock: Arc<tokio::sync::Mutex<()>>,
) -> RunnerHandle {
    let (tx, rx) = mpsc::unbounded_channel();
    let cancel_map = Arc::new(Mutex::new(BTreeMap::new()));
    let cancel_map_for_task = cancel_map.clone();

    tokio::spawn(async move {
        let mut runner = ManagedAgentRunner {
            room_id,
            actor_id,
            control,
            registry,
            responses,
            config,
            kernel_tx,
            actor_turn_lock,
            epoch: None,
            pending_mid_turn_window: None,
            cancel_map: cancel_map_for_task,
        };
        runner.run(rx, initial_last_seq, initial_wake).await;
    });

    RunnerHandle { tx, cancel_map }
}

struct ManagedAgentRunner {
    room_id: RoomId,
    actor_id: ActorId,
    control: ControlPlane,
    registry: CapabilityDomainRegistry,
    responses: ModelClient,
    config: RoomRuntimeConfig,
    kernel_tx: mpsc::UnboundedSender<KernelCommand>,
    actor_turn_lock: Arc<tokio::sync::Mutex<()>>,
    epoch: Option<PromptEpoch>,
    pending_mid_turn_window: Option<(u64, u64)>,
    cancel_map: Arc<Mutex<BTreeMap<ExecutionId, AbortHandle>>>,
}

impl ManagedAgentRunner {
    fn ack_wake_if_pending(
        &self,
        pending_dispatch_id: u64,
        acked_dispatch_id: &mut u64,
        pending_posted_seq: &mut u64,
    ) {
        if *acked_dispatch_id < pending_dispatch_id {
            let posted_through_seq = std::mem::take(pending_posted_seq);
            let _ = self.kernel_tx.send(KernelCommand::WakeCompleted {
                actor_id: self.actor_id.clone(),
                dispatch_id: pending_dispatch_id,
                posted_through_seq,
            });
            *acked_dispatch_id = pending_dispatch_id;
        }
    }

    async fn run(
        &mut self,
        mut rx: mpsc::UnboundedReceiver<RunnerCommand>,
        initial_last_seq: u64,
        initial_wake: bool,
    ) {
        let mut last_processed_seq = if initial_wake {
            initial_last_seq.saturating_sub(1)
        } else {
            initial_last_seq
        };
        let mut pending_wake_seq = initial_last_seq;
        let mut pending_dispatch_id = 0u64;
        let mut acked_dispatch_id = 0u64;
        let mut pending_posted_seq = 0u64;
        let mut pending_compact: Option<(CompactionTrigger, Option<String>)> = None;
        let mut pending_schedules: VecDeque<PendingScheduledTurn> = VecDeque::new();

        loop {
            if pending_wake_seq <= last_processed_seq {
                self.ack_wake_if_pending(
                    pending_dispatch_id,
                    &mut acked_dispatch_id,
                    &mut pending_posted_seq,
                );
            }

            if let Some((trigger, focus)) = pending_compact.take() {
                self.run_external_compaction(trigger, focus).await;
                continue;
            }

            if pending_wake_seq <= last_processed_seq && pending_schedules.is_empty() {
                match rx.recv().await {
                    Some(cmd) => {
                        if !apply_runner_command(
                            cmd,
                            &mut pending_wake_seq,
                            &mut pending_dispatch_id,
                            &mut pending_compact,
                            &mut pending_schedules,
                        ) {
                            break;
                        }
                    }
                    None => break,
                }
                continue;
            }

            while let Ok(cmd) = rx.try_recv() {
                if !apply_runner_command(
                    cmd,
                    &mut pending_wake_seq,
                    &mut pending_dispatch_id,
                    &mut pending_compact,
                    &mut pending_schedules,
                ) {
                    self.ack_wake_if_pending(
                        pending_dispatch_id,
                        &mut acked_dispatch_id,
                        &mut pending_posted_seq,
                    );
                    self.abort_all_executions();
                    return;
                }
            }

            if pending_wake_seq <= last_processed_seq {
                self.ack_wake_if_pending(
                    pending_dispatch_id,
                    &mut acked_dispatch_id,
                    &mut pending_posted_seq,
                );
            }

            if pending_compact.is_some() {
                continue;
            }

            if pending_wake_seq <= last_processed_seq && pending_schedules.is_empty() {
                continue;
            }

            // Acquire this actor's cross-room FIFO turn lock while aggregating any new room commands.
            let actor_turn_lock = self.actor_turn_lock.clone();
            let actor_turn_guard = {
                let lock_fut = actor_turn_lock.lock_owned();
                tokio::pin!(lock_fut);
                loop {
                    tokio::select! {
                        guard = &mut lock_fut => break guard,
                        cmd = rx.recv() => {
                            match cmd {
                                Some(cmd) => {
                                    if !apply_runner_command(
                                        cmd,
                                        &mut pending_wake_seq,
                                        &mut pending_dispatch_id,
                                        &mut pending_compact,
                                        &mut pending_schedules,
                                    ) {
                                        self.ack_wake_if_pending(
                                            pending_dispatch_id,
                                            &mut acked_dispatch_id,
                                            &mut pending_posted_seq,
                                        );
                                        self.abort_all_executions();
                                        return;
                                    }
                                }
                                None => {
                                    self.ack_wake_if_pending(
                                        pending_dispatch_id,
                                        &mut acked_dispatch_id,
                                        &mut pending_posted_seq,
                                    );
                                    self.abort_all_executions();
                                    return;
                                }
                            }
                        }
                    }
                }
            };

            while let Ok(cmd) = rx.try_recv() {
                if !apply_runner_command(
                    cmd,
                    &mut pending_wake_seq,
                    &mut pending_dispatch_id,
                    &mut pending_compact,
                    &mut pending_schedules,
                ) {
                    self.ack_wake_if_pending(
                        pending_dispatch_id,
                        &mut acked_dispatch_id,
                        &mut pending_posted_seq,
                    );
                    self.abort_all_executions();
                    return;
                }
            }

            if pending_wake_seq <= last_processed_seq {
                self.ack_wake_if_pending(
                    pending_dispatch_id,
                    &mut acked_dispatch_id,
                    &mut pending_posted_seq,
                );
            }

            if let Some((trigger, focus)) = pending_compact.take() {
                drop(actor_turn_guard);
                self.run_external_compaction(trigger, focus).await;
                continue;
            }

            if pending_wake_seq > last_processed_seq {
                let summary = self.run_turn(None).await;
                last_processed_seq = last_processed_seq
                    .max(summary.last_seen_seq)
                    .max(pending_wake_seq);
                pending_posted_seq = pending_posted_seq.max(summary.last_posted_seq);
            } else if let Some((schedule, fired_at_ms, reply_tx)) = pending_schedules.pop_front() {
                let (last_seen_seq, outcome) =
                    self.run_scheduled_turn(&schedule, fired_at_ms).await;
                last_processed_seq = last_processed_seq.max(last_seen_seq);
                let _ = reply_tx.send(outcome);
            }
            drop(actor_turn_guard);

            while let Ok(cmd) = rx.try_recv() {
                if !apply_runner_command(
                    cmd,
                    &mut pending_wake_seq,
                    &mut pending_dispatch_id,
                    &mut pending_compact,
                    &mut pending_schedules,
                ) {
                    self.ack_wake_if_pending(
                        pending_dispatch_id,
                        &mut acked_dispatch_id,
                        &mut pending_posted_seq,
                    );
                    self.abort_all_executions();
                    return;
                }
            }

            if pending_wake_seq <= last_processed_seq {
                self.ack_wake_if_pending(
                    pending_dispatch_id,
                    &mut acked_dispatch_id,
                    &mut pending_posted_seq,
                );
            }

            if pending_wake_seq <= last_processed_seq
                && pending_schedules.is_empty()
                && pending_compact.is_none()
            {
                self.maybe_run_soft_idle_compaction().await;
            }
        }

        self.ack_wake_if_pending(
            pending_dispatch_id,
            &mut acked_dispatch_id,
            &mut pending_posted_seq,
        );
        self.abort_all_executions();
    }

    async fn run_scheduled_turn(
        &mut self,
        schedule: &Schedule,
        fired_at_ms: i64,
    ) -> (u64, ScheduledTurnOutcome) {
        let scheduled_prompt = format_scheduled_trigger_prompt(schedule, fired_at_ms);
        let summary = self.run_turn(Some(&scheduled_prompt)).await;
        let outcome = if let Some(detail) = summary.skipped_detail {
            ScheduledTurnOutcome {
                outcome: ScheduleRunOutcome::Skipped,
                detail,
            }
        } else if let Some(detail) = summary.failure_detail {
            ScheduledTurnOutcome {
                outcome: ScheduleRunOutcome::Failed,
                detail,
            }
        } else if summary.posted_messages > 0 {
            ScheduledTurnOutcome {
                outcome: ScheduleRunOutcome::Responded,
                detail: format!("posted {} message(s)", summary.posted_messages),
            }
        } else if summary.called_pass {
            ScheduledTurnOutcome {
                outcome: ScheduleRunOutcome::Passed,
                detail: if summary.executions_started > 0 {
                    format!(
                        "checked via {} execution(s) and called room__pass",
                        summary.executions_started
                    )
                } else {
                    "called room__pass".to_string()
                },
            }
        } else if summary.executions_started > 0 {
            ScheduledTurnOutcome {
                outcome: ScheduleRunOutcome::Responded,
                detail: format!("executed {} domain action(s)", summary.executions_started),
            }
        } else {
            ScheduledTurnOutcome {
                outcome: ScheduleRunOutcome::Passed,
                detail: "completed with no room message".to_string(),
            }
        };
        (summary.last_seen_seq, outcome)
    }

    async fn run_turn(&mut self, scheduled_prompt: Option<&str>) -> TurnSummary {
        let activity =
            ActivityGuard::new_idle_on_drop(&self.control, &self.room_id, &self.actor_id);
        let mut semantic_retries = 0usize;
        let mut overflow_retried = false;
        let mut self_compacts_this_turn = 0usize;
        let mut mid_turn_notice: Option<String> = None;
        let mut transient_notes: Vec<String> = Vec::new();
        let mut summary = TurnSummary {
            last_seen_seq: self.epoch.as_ref().map_or(0, |e| e.last_seen_seq),
            last_posted_seq: 0,
            posted_messages: 0,
            executions_started: 0,
            called_pass: false,
            failure_detail: None,
            skipped_detail: None,
        };

        loop {
            let snapshot = self.control.snapshot();
            let Some(actor) = snapshot.payload.actors.get(&self.actor_id) else {
                summary.skipped_detail =
                    Some(format!("target actor `{}` not found", self.actor_id));
                break;
            };
            if actor.disabled {
                summary.skipped_detail =
                    Some(format!("target actor `{}` is disabled", self.actor_id));
                break;
            }
            let Some(managed_agent) = snapshot.payload.managed_agents.get(&self.actor_id) else {
                summary.skipped_detail = Some(format!(
                    "target actor `{}` is not a managed agent",
                    self.actor_id
                ));
                break;
            };
            let profile_id = managed_agent
                .model_profile_id
                .as_deref()
                .unwrap_or(&snapshot.payload.global.default_model_profile_id);
            let Some((model_provider, model_profile)) = snapshot
                .payload
                .global
                .resolve_model_profile(profile_id)
                .map(|(provider, profile)| (provider.clone(), profile.clone()))
            else {
                let detail = format!("missing model profile or provider for `{profile_id}`");
                self.control
                    .record_turn_failure_friction(&self.room_id, &self.actor_id, &detail);
                summary.failure_detail = Some(detail);
                break;
            };

            activity.set(AgentActivityPhase::Thinking, None);

            if let Err(err) = self.sync_epoch() {
                tracing::warn!(
                    room_id = %self.room_id,
                    actor_id = %self.actor_id,
                    error = %err,
                    "failed to synchronize PromptEpoch"
                );
                let detail = format!("prompt sync error: {err}");
                self.control
                    .record_turn_failure_friction(&self.room_id, &self.actor_id, &detail);
                summary.failure_detail = Some(detail);
                break;
            }
            if let Some((seen_seq, own_seq)) = self.pending_mid_turn_window.take() {
                mid_turn_notice = self.build_mid_turn_arrival_notice(seen_seq, own_seq);
            }

            if self
                .epoch
                .as_ref()
                .expect("epoch initialized above")
                .should_hard_compact(&model_profile)
            {
                let _ = self
                    .execute_compaction(
                        &model_provider,
                        &model_profile,
                        CompactionTrigger::HardBudget,
                        None,
                    )
                    .await;
            }

            let epoch_ref = self.epoch.as_ref().expect("epoch initialized above");
            let prompt_seen_seq = epoch_ref.last_seen_seq;
            let rendered_bytes = epoch_ref.rendered_bytes();
            let mut step_notes =
                Vec::with_capacity(transient_notes.len() + usize::from(mid_turn_notice.is_some()));
            if let Some(notice) = mid_turn_notice.as_deref() {
                step_notes.push(notice.to_string());
            }
            step_notes.extend(transient_notes.iter().cloned());
            let prompt_items = epoch_ref.render_items(scheduled_prompt, &step_notes);
            let tools = self
                .registry
                .tool_definitions_for_domains(&managed_agent.capability_domains);

            let outcome = match self
                .responses
                .invoke(&model_provider, &model_profile, &prompt_items, &tools)
                .await
            {
                Ok(outcome) => outcome,
                Err(err) if err.context_overflow && !overflow_retried => {
                    overflow_retried = true;
                    let _ = self.sync_epoch();
                    if self
                        .execute_compaction(
                            &model_provider,
                            &model_profile,
                            CompactionTrigger::Overflow,
                            None,
                        )
                        .await
                    {
                        continue;
                    }
                    tracing::warn!(
                        room_id = %self.room_id,
                        actor_id = %self.actor_id,
                        error = %err,
                        "managed agent context overflow recovery failed"
                    );
                    self.control.record_turn_failure_friction(
                        &self.room_id,
                        &self.actor_id,
                        &err.message,
                    );
                    summary.failure_detail = Some(err.message);
                    break;
                }
                Err(err) if err.semantic && semantic_retries < MAX_SEMANTIC_RETRIES_PER_TURN => {
                    semantic_retries += 1;
                    transient_notes.push(format!("Previous response error: {}", err.message));
                    continue;
                }
                Err(err) => {
                    tracing::warn!(
                        room_id = %self.room_id,
                        actor_id = %self.actor_id,
                        error = %err,
                        "managed agent model invocation failed"
                    );
                    self.control.record_turn_failure_friction(
                        &self.room_id,
                        &self.actor_id,
                        &err.message,
                    );
                    summary.failure_detail = Some(err.message);
                    break;
                }
            };

            if let Some(usage) = &outcome.usage
                && usage.input_tokens > 0
                && let Some(epoch) = self.epoch.as_mut()
            {
                epoch.record_usage(rendered_bytes, usage.input_tokens);
            }

            let tool_names: Vec<&str> = outcome
                .invocations
                .iter()
                .map(|inv| inv.action_id.as_str())
                .collect();
            tracing::info!(
                room_id = %self.room_id,
                actor_id = %self.actor_id,
                invocations = outcome.invocations.len(),
                tools = %tool_names.join(","),
                input_tokens = outcome.usage.as_ref().map_or(0, |u| u.input_tokens),
                cached_input_tokens = outcome.usage.as_ref().map_or(0, |u| u.cached_input_tokens),
                output_tokens = outcome.usage.as_ref().map_or(0, |u| u.output_tokens),
                reasoning_tokens = outcome.usage.as_ref().map_or(0, |u| u.reasoning_tokens),
                "managed agent response received"
            );

            transient_notes.clear();

            if outcome.invocations.is_empty() {
                let text_preview = outcome
                    .assistant_outputs
                    .iter()
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join(" ");
                let detail = if text_preview.is_empty() {
                    "Model returned empty output without any tool calls. You MUST invoke a tool every turn (`room__post_message`, domain action, `room__pass`, or `room__compact`).".to_string()
                } else {
                    "Plain-text response without tool calls is rejected. Never emit room text directly; invoke `room__post_message` to speak, a domain/system tool to act, or `room__pass` to stay silent.".to_string()
                };
                if semantic_retries < MAX_SEMANTIC_RETRIES_PER_TURN {
                    semantic_retries += 1;
                    transient_notes.push(detail);
                    continue;
                }
                tracing::warn!(
                    room_id = %self.room_id,
                    actor_id = %self.actor_id,
                    detail = %detail,
                    "managed agent exhausted strict tool-only semantic retries"
                );
                self.control
                    .record_turn_failure_friction(&self.room_id, &self.actor_id, &detail);
                summary.failure_detail = Some(detail);
                break;
            }

            mid_turn_notice = None;
            let workspaces: BTreeMap<String, PathBuf> = self
                .control
                .list_room_workspace_roots(&self.room_id)
                .map(|roots| {
                    roots
                        .into_iter()
                        .map(|(alias, (_ws_id, path))| (alias, path))
                        .collect()
                })
                .unwrap_or_default();

            let mut called_pass = false;
            let mut posted_message = false;
            let mut rejected_any = false;
            let mut started_background = false;
            let mut self_compact_request: Option<Option<String>> = None;
            let mut foreground_settled = 0usize;
            let mut foreground_action_names: Vec<String> = Vec::new();
            let mut foreground_pending: Vec<(
                ExecutionId,
                oneshot::Receiver<CapabilityActionResult>,
            )> = Vec::new();
            let mut post_requests: Vec<PostMessageArgs> = Vec::new();
            let mut validation_errors: Vec<String> = Vec::new();

            for inv in outcome.invocations {
                if inv.action_id == ROOM_PASS_TOOL_NAME {
                    called_pass = true;
                    summary.called_pass = true;
                    continue;
                }
                if inv.action_id == ROOM_COMPACT_TOOL_NAME {
                    match parse_compact_args(&inv.args_json) {
                        Ok(focus) => {
                            if self_compact_request.is_none() {
                                self_compact_request = Some(focus);
                            }
                        }
                        Err(reason) => validation_errors.push(reason),
                    }
                    continue;
                }
                if inv.action_id == ROOM_POST_MESSAGE_TOOL_NAME {
                    match parse_post_message_args(&inv.args_json) {
                        Ok(req) => post_requests.push(req),
                        Err(reason) => validation_errors.push(reason),
                    }
                    continue;
                }

                match parse_action_submission_args(&inv.args_json) {
                    Ok((background_requested, sanitized_args)) => {
                        let mode = if background_requested {
                            ExecutionMode::Detach
                        } else {
                            ExecutionMode::Await
                        };
                        let Some(resolved) = self.registry.resolve_action(&inv.action_id) else {
                            rejected_any = true;
                            let _ = self
                                .control
                                .reject_execution(
                                    &self.room_id,
                                    &self.actor_id,
                                    &self.actor_id,
                                    &inv.action_id,
                                    &inv.args_json,
                                    mode,
                                    &format!("unknown capability action `{}`", inv.action_id),
                                )
                                .await;
                            continue;
                        };
                        if !managed_agent
                            .capability_domains
                            .contains(&resolved.capability_domain_id)
                        {
                            rejected_any = true;
                            let _ = self
                                .control
                                .reject_execution(
                                    &self.room_id,
                                    &self.actor_id,
                                    &self.actor_id,
                                    &inv.action_id,
                                    &inv.args_json,
                                    mode,
                                    &format!(
                                        "capability domain `{}` is not assigned to `{}`",
                                        resolved.capability_domain_id, self.actor_id
                                    ),
                                )
                                .await;
                            continue;
                        }

                        let Ok(exec) = self
                            .control
                            .start_execution(
                                &self.room_id,
                                &self.actor_id,
                                &self.actor_id,
                                &inv.action_id,
                                &inv.args_json,
                                mode,
                            )
                            .await
                        else {
                            rejected_any = true;
                            continue;
                        };
                        summary.executions_started += 1;

                        let (reply_tx, reply_rx) = oneshot::channel();
                        let ctx = CapabilityDomainContext {
                            room_id: self.room_id.to_string(),
                            actor_id: self.actor_id.to_string(),
                            workspaces: workspaces.clone(),
                        };
                        let domain = resolved.domain;
                        let action_key = resolved.action_key;
                        let join_handle = tokio::spawn(async move {
                            let result = domain.execute(ctx, action_key, sanitized_args).await;
                            let _ = reply_tx.send(result);
                        });
                        if let Ok(mut lock) = self.cancel_map.lock() {
                            lock.insert(exec.id.clone(), join_handle.abort_handle());
                        }

                        if background_requested {
                            started_background = true;
                            let _ = self
                                .control
                                .update_execution(
                                    &exec.id,
                                    ExecutionStatus::Running,
                                    "running in background",
                                )
                                .await;
                            spawn_background_settlement(
                                exec.id,
                                reply_rx,
                                self.control.clone(),
                                self.cancel_map.clone(),
                            );
                        } else {
                            foreground_action_names.push(inv.action_id.clone());
                            foreground_pending.push((exec.id, reply_rx));
                        }
                    }
                    Err(reason) => {
                        rejected_any = true;
                        let _ = self
                            .control
                            .reject_execution(
                                &self.room_id,
                                &self.actor_id,
                                &self.actor_id,
                                &inv.action_id,
                                &inv.args_json,
                                ExecutionMode::Await,
                                &reason,
                            )
                            .await;
                    }
                }
            }

            if !foreground_pending.is_empty() {
                activity.set(
                    AgentActivityPhase::RunningTools,
                    format_running_tools_detail(&foreground_action_names),
                );
                let deadline = Instant::now() + self.config.foreground_wait_budget;
                for (exec_id, mut reply_rx) in foreground_pending {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    let wait_res = if remaining.is_zero() {
                        match reply_rx.try_recv() {
                            Ok(res) => Ok(Ok(res)),
                            Err(oneshot::error::TryRecvError::Closed) => Ok(Err(())),
                            Err(oneshot::error::TryRecvError::Empty) => Err(()),
                        }
                    } else {
                        match tokio::time::timeout(remaining, &mut reply_rx).await {
                            Ok(Ok(res)) => Ok(Ok(res)),
                            Ok(Err(_closed)) => Ok(Err(())),
                            Err(_elapsed) => Err(()),
                        }
                    };

                    match wait_res {
                        Ok(Ok(action_result)) => {
                            if let Ok(mut lock) = self.cancel_map.lock() {
                                lock.remove(&exec_id);
                            }
                            let (status, message, payload) =
                                serialize_action_result(&action_result);
                            let _ = self
                                .control
                                .finish_execution(&exec_id, status, &message, payload.as_deref())
                                .await;
                            foreground_settled += 1;
                        }
                        Ok(Err(())) => {
                            if let Ok(mut lock) = self.cancel_map.lock() {
                                lock.remove(&exec_id);
                            }
                            foreground_settled += 1;
                        }
                        Err(()) => {
                            started_background = true;
                            let _ = self
                                .control
                                .update_execution(
                                    &exec_id,
                                    ExecutionStatus::Running,
                                    "foreground wait budget elapsed; continuing in background",
                                )
                                .await;
                            spawn_background_settlement(
                                exec_id,
                                reply_rx,
                                self.control.clone(),
                                self.cancel_map.clone(),
                            );
                        }
                    }
                }
            }

            // Publish any `room__post_message` calls (current room and verified cross-room targets).
            let mut cross_room_notes: Vec<String> = Vec::new();
            if !post_requests.is_empty() {
                let mut current_room_events: Vec<RoomEventKind> = Vec::new();
                let mut cross_room_posts: Vec<(RoomId, RoomEventKind)> = Vec::new();
                for req in post_requests {
                    let event = RoomEventKind::MessagePosted {
                        message_id: MessageId::new(new_id("msg")),
                        content: req.content,
                        in_reply_to: req.in_reply_to,
                    };
                    match req.room_id {
                        Some(target_room_id) if target_room_id != self.room_id => {
                            cross_room_posts.push((target_room_id, event));
                        }
                        _ => current_room_events.push(event),
                    }
                }

                if !current_room_events.is_empty() {
                    let count = current_room_events.len();
                    match self
                        .control
                        .append_room_events(&self.actor_id, &self.room_id, current_room_events)
                        .await
                    {
                        Ok(committed) => {
                            posted_message = true;
                            summary.posted_messages += count;
                            if let Some(own_post_seq) = committed.last().map(|ev| ev.seq) {
                                summary.last_posted_seq = summary.last_posted_seq.max(own_post_seq);
                                if own_post_seq > prompt_seen_seq.saturating_add(1) {
                                    self.pending_mid_turn_window =
                                        Some((prompt_seen_seq, own_post_seq));
                                }
                            }
                        }
                        Err(err) => {
                            validation_errors
                                .push(format!("cannot post to room `{}`: {err}", self.room_id));
                        }
                    }
                }

                for (target_room_id, event) in cross_room_posts {
                    let target_room = match self.control.get_room_internal(&target_room_id) {
                        Ok(room) => room,
                        Err(err) => {
                            validation_errors
                                .push(format!("cannot post to room `{target_room_id}`: {err}"));
                            continue;
                        }
                    };
                    if !target_room.participants.contains(&self.actor_id) {
                        validation_errors.push(format!(
                            "cannot post to room `{target_room_id}`: actor `{}` is not a participant of that room",
                            self.actor_id
                        ));
                        continue;
                    }
                    match self
                        .control
                        .append_room_events(&self.actor_id, &target_room_id, vec![event])
                        .await
                    {
                        Ok(committed) => {
                            posted_message = true;
                            summary.posted_messages += committed.len();
                            let seq = committed.last().map_or(0, |e| e.seq);
                            cross_room_notes.push(format!(
                                "Posted message to room `{target_room_id}` (seq={seq})."
                            ));
                        }
                        Err(err) => {
                            validation_errors
                                .push(format!("cannot post to room `{target_room_id}`: {err}"));
                        }
                    }
                }
            }

            if !validation_errors.is_empty() {
                if semantic_retries < MAX_SEMANTIC_RETRIES_PER_TURN {
                    semantic_retries += 1;
                    transient_notes.extend(validation_errors);
                    transient_notes.extend(std::mem::take(&mut cross_room_notes));
                    let _ = self.sync_epoch();
                    continue;
                }
                let detail = validation_errors.join("; ");
                self.control
                    .record_turn_failure_friction(&self.room_id, &self.actor_id, &detail);
                if !posted_message && foreground_settled == 0 && !started_background && !called_pass
                {
                    summary.failure_detail = Some(detail);
                    break;
                }
            }

            let mut self_compacted = false;
            if let Some(focus) = self_compact_request {
                if self_compacts_this_turn == 0 {
                    let _ = self.sync_epoch();
                    self_compacted = self
                        .execute_compaction(
                            &model_provider,
                            &model_profile,
                            CompactionTrigger::SelfRequested,
                            focus.as_deref(),
                        )
                        .await;
                    self_compacts_this_turn += 1;
                } else {
                    transient_notes.push(
                        "room__compact already executed in this turn; proceed with your refreshed context or call room__post_message / room__pass.".to_string(),
                    );
                }
            }

            let needs_next_step = foreground_settled > 0
                || rejected_any
                || (started_background && !posted_message && !called_pass)
                || (self_compacted && !posted_message && !called_pass);
            if needs_next_step {
                transient_notes.extend(std::mem::take(&mut cross_room_notes));
                let _ = self.sync_epoch();
                continue;
            }

            break;
        }

        summary.last_seen_seq = self.epoch.as_ref().map_or(0, |e| e.last_seen_seq);
        summary
    }

    fn active_agent_and_profile(&self) -> Option<(ManagedAgent, ModelProvider, ModelProfile)> {
        let snapshot = self.control.snapshot();
        let actor = snapshot.payload.actors.get(&self.actor_id)?;
        if actor.disabled {
            return None;
        }
        let managed_agent = snapshot.payload.managed_agents.get(&self.actor_id)?.clone();
        let profile_id = managed_agent
            .model_profile_id
            .as_deref()
            .unwrap_or(&snapshot.payload.global.default_model_profile_id);
        let (provider, profile) = snapshot.payload.global.resolve_model_profile(profile_id)?;
        Some((managed_agent, provider.clone(), profile.clone()))
    }

    async fn run_external_compaction(&mut self, trigger: CompactionTrigger, focus: Option<String>) {
        let Some((_managed_agent, model_provider, model_profile)) = self.active_agent_and_profile()
        else {
            return;
        };
        if let Err(err) = self.sync_epoch() {
            tracing::warn!(
                room_id = %self.room_id,
                actor_id = %self.actor_id,
                error = %err,
                "failed to synchronize PromptEpoch before compaction"
            );
            return;
        }
        let _activity =
            ActivityGuard::new_idle_on_drop(&self.control, &self.room_id, &self.actor_id);
        let _ = self
            .execute_compaction(&model_provider, &model_profile, trigger, focus.as_deref())
            .await;
    }

    async fn maybe_run_soft_idle_compaction(&mut self) {
        let Some((_managed_agent, model_provider, model_profile)) = self.active_agent_and_profile()
        else {
            return;
        };
        if self.sync_epoch().is_err() {
            return;
        }
        if self
            .epoch
            .as_ref()
            .is_some_and(|epoch| epoch.should_soft_compact(&model_profile))
        {
            let _activity =
                ActivityGuard::new_idle_on_drop(&self.control, &self.room_id, &self.actor_id);
            let _ = self
                .execute_compaction(
                    &model_provider,
                    &model_profile,
                    CompactionTrigger::SoftIdle,
                    None,
                )
                .await;
        }
    }

    async fn execute_compaction(
        &mut self,
        provider: &ModelProvider,
        profile: &ModelProfile,
        trigger: CompactionTrigger,
        focus: Option<&str>,
    ) -> bool {
        let Some(plan) = self
            .epoch
            .as_ref()
            .and_then(|epoch| epoch.prepare_compaction_plan(profile, trigger))
        else {
            return false;
        };

        self.control.set_agent_activity(
            &self.room_id,
            &self.actor_id,
            AgentActivityPhase::Compacting,
            None,
        );
        let budget = CompactionBudget::from_profile(profile);
        let (summary_text, fallback_drop) = match summarize_compaction_plan(
            &self.responses,
            provider,
            profile,
            &self.actor_id,
            &self.room_id,
            &plan,
            &budget,
            focus,
        )
        .await
        {
            Ok(summary) => (summary, false),
            Err(err) => {
                tracing::warn!(
                    room_id = %self.room_id,
                    actor_id = %self.actor_id,
                    trigger = trigger.as_str(),
                    error = %err,
                    "prompt compaction summarization failed"
                );
                self.control.record_compaction_failure_friction(
                    &self.room_id,
                    &self.actor_id,
                    trigger,
                    &err.message,
                );
                if matches!(
                    trigger,
                    CompactionTrigger::HardBudget | CompactionTrigger::Overflow
                ) {
                    (build_fallback_drop_summary(&plan), true)
                } else {
                    return false;
                }
            }
        };

        let Some(epoch) = self.epoch.as_mut() else {
            return false;
        };
        let checkpoint = match epoch.apply_compaction(
            &self.control,
            &self.registry,
            &plan,
            summary_text,
            trigger,
            fallback_drop,
        ) {
            Ok(cp) => cp,
            Err(err) => {
                tracing::warn!(
                    room_id = %self.room_id,
                    actor_id = %self.actor_id,
                    trigger = trigger.as_str(),
                    error = %err,
                    "failed to apply compaction checkpoint"
                );
                return false;
            }
        };

        if let Err(err) = self
            .control
            .record_compaction_and_emit_event(&checkpoint)
            .await
        {
            tracing::warn!(
                room_id = %self.room_id,
                actor_id = %self.actor_id,
                trigger = trigger.as_str(),
                error = %err,
                "failed to persist compaction checkpoint"
            );
            return false;
        }

        tracing::info!(
            room_id = %self.room_id,
            actor_id = %self.actor_id,
            trigger = trigger.as_str(),
            compacted_through_seq = checkpoint.compacted_through_seq,
            dropped_entries = checkpoint.dropped_entries,
            fallback_drop = checkpoint.fallback_drop,
            "compacted managed agent prompt epoch"
        );
        true
    }

    fn sync_epoch(&mut self) -> Result<(), crate::error::AppError> {
        match self.epoch.as_mut() {
            None => {
                let epoch = PromptEpoch::initialize(
                    &self.control,
                    &self.registry,
                    &self.room_id,
                    &self.actor_id,
                )?;
                self.epoch = Some(epoch);
            }
            Some(epoch) => {
                let _ = epoch.sync_epoch(&self.control, &self.registry)?;
            }
        }
        Ok(())
    }

    fn abort_all_executions(&mut self) {
        if let Ok(mut lock) = self.cancel_map.lock() {
            let handles = std::mem::take(&mut *lock);
            for handle in handles.into_values() {
                handle.abort();
            }
        }
    }

    fn build_mid_turn_arrival_notice(
        &self,
        prompt_seen_seq: u64,
        own_post_seq: u64,
    ) -> Option<String> {
        let events = self
            .control
            .list_room_events_internal(&self.room_id, prompt_seen_seq, 64)
            .ok()?;
        let lines: Vec<String> = events
            .into_iter()
            .filter(|ev| ev.seq < own_post_seq && ev.actor_id != self.actor_id)
            .filter_map(|ev| match ev.kind {
                RoomEventKind::MessagePosted { content, .. } => Some(format!(
                    "- [seq={}] from `@{}`: {}",
                    ev.seq,
                    ev.actor_id,
                    truncate_utf8_preview(content.trim(), 240)
                )),
                _ => None,
            })
            .take(8)
            .collect();
        if lines.is_empty() {
            return None;
        }
        Some(format!(
            "Mid-turn arrival notice: while you were composing your previous message (seq={own_post_seq}), the following message(s) arrived before seq={own_post_seq} and were NOT visible to you when you wrote seq={own_post_seq}:\n{}\nThey appear earlier in the transcript only because of global room seq ordering. Address them now if seq={own_post_seq} did not already cover them, or call `room__pass` if no further response is needed.",
            lines.join("\n")
        ))
    }
}

fn format_scheduled_trigger_prompt(schedule: &Schedule, fired_at_ms: i64) -> String {
    let fired_at_utc = DateTime::from_timestamp_millis(fired_at_ms)
        .map(|dt| dt.to_rfc3339())
        .unwrap_or_else(|| fired_at_ms.to_string());
    format!(
        "## Scheduled Trigger\n\
         schedule_id: {}\n\
         fired_at_utc: {}\n\
         spec: {}:{} (timezone={})\n\n\
         Instruction:\n\
         {}\n\n\
         Execute this scheduled check cleanly. Use `room__post_message` or domain tools if action or reporting is warranted, or call `room__pass` if nothing needs attention (passing keeps the room transcript and prompt cache untouched).",
        schedule.id,
        fired_at_utc,
        schedule.spec_kind.as_str(),
        schedule.spec_expr,
        schedule.timezone,
        schedule.instruction,
    )
}

fn spawn_background_settlement(
    execution_id: ExecutionId,
    reply_rx: oneshot::Receiver<CapabilityActionResult>,
    control: ControlPlane,
    cancel_map: Arc<Mutex<BTreeMap<ExecutionId, AbortHandle>>>,
) {
    tokio::spawn(async move {
        if let Ok(action_result) = reply_rx.await {
            let (status, message, payload) = serialize_action_result(&action_result);
            let _ = control
                .finish_execution(&execution_id, status, &message, payload.as_deref())
                .await;
        }
        if let Ok(mut lock) = cancel_map.lock() {
            lock.remove(&execution_id);
        }
    });
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CompactArgs {
    #[serde(default)]
    focus: Option<String>,
}

fn parse_compact_args(args_json: &str) -> Result<Option<String>, String> {
    let trimmed = args_json.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let parsed: CompactArgs = serde_json::from_str(trimmed)
        .map_err(|err| format!("invalid arguments for `room__compact`: {err}"))?;
    Ok(parsed
        .focus
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty()))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PostMessageArgs {
    content: String,
    #[serde(default)]
    in_reply_to: Option<MessageId>,
    #[serde(default)]
    room_id: Option<RoomId>,
}

fn parse_post_message_args(args_json: &str) -> Result<PostMessageArgs, String> {
    let mut parsed: PostMessageArgs = serde_json::from_str(args_json)
        .map_err(|err| format!("invalid arguments for `room__post_message`: {err}"))?;
    if parsed.content.trim().is_empty() {
        return Err("`room__post_message.content` must not be empty".to_string());
    }
    if let Some(room_id) = parsed.room_id.take() {
        let trimmed = room_id.as_str().trim();
        if trimmed.is_empty() {
            return Err("`room__post_message.room_id` must not be empty".to_string());
        }
        parsed.room_id = Some(RoomId::new(trimmed));
    }
    Ok(parsed)
}

fn parse_action_submission_args(args_json: &str) -> Result<(bool, Value), String> {
    let mut value: Value = serde_json::from_str(args_json)
        .map_err(|err| format!("invalid action JSON arguments: {err}"))?;
    let Some(obj) = value.as_object_mut() else {
        return Err("action arguments must be a JSON object".to_string());
    };
    let background = match obj.remove(ACTION_BACKGROUND_KEY) {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => b,
        Some(_) => {
            return Err("optional `background` argument must be a boolean".to_string());
        }
    };
    Ok((background, value))
}

fn serialize_action_result(
    result: &CapabilityActionResult,
) -> (ExecutionStatus, String, Option<String>) {
    match &result.outcome {
        Ok(success) => (
            ExecutionStatus::Succeeded,
            "ok".to_string(),
            Some(success.output.clone()),
        ),
        Err(ActionError::InputError(err)) | Err(ActionError::RuntimeError(err)) => (
            ExecutionStatus::Failed,
            format!("{}: {}", err.code, err.message),
            err.output.clone(),
        ),
    }
}

struct ActivityGuard {
    control: ControlPlane,
    room_id: RoomId,
    actor_id: ActorId,
}

impl ActivityGuard {
    fn new_idle_on_drop(control: &ControlPlane, room_id: &RoomId, actor_id: &ActorId) -> Self {
        Self {
            control: control.clone(),
            room_id: room_id.clone(),
            actor_id: actor_id.clone(),
        }
    }

    fn set(&self, phase: AgentActivityPhase, detail: Option<String>) {
        self.control
            .set_agent_activity(&self.room_id, &self.actor_id, phase, detail);
    }
}

impl Drop for ActivityGuard {
    fn drop(&mut self) {
        self.control.set_agent_activity(
            &self.room_id,
            &self.actor_id,
            AgentActivityPhase::Idle,
            None,
        );
    }
}

fn format_running_tools_detail(actions: &[String]) -> Option<String> {
    let mut unique: Vec<&str> = Vec::new();
    for action in actions {
        let s = action.as_str();
        if !unique.contains(&s) {
            unique.push(s);
        }
    }
    match unique.as_slice() {
        [] => None,
        [a] => Some((*a).to_string()),
        [a, b] => Some(format!("{a}, {b}")),
        [a, rest @ ..] => Some(format!("{a} (+{} more)", rest.len())),
    }
}
