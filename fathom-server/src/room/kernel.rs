use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use fathom_protocol::{
    ActorId, CompactionTrigger, ExecutionId, RoomEvent, RoomEventKind, RoomId, Schedule,
    ScheduleRunOutcome,
};
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;

use crate::agent::model::ModelClient;
use crate::capability_domain::CapabilityDomainRegistry;
use crate::config::ConfigSnapshot;
use crate::control::ControlPlane;
use crate::scheduler::ScheduledTurnOutcome;

use super::router;
use super::runner::{RunnerCommand, RunnerHandle, spawn_runner};
use super::runtime::{RoomRuntimeConfig, execution_event_targets_agent};

const MAX_DEBOUNCE_WAIT_MS: u64 = 10_000;

#[derive(Clone)]
pub(super) struct RoomKernelHandle {
    tx: mpsc::UnboundedSender<KernelCommand>,
}

impl RoomKernelHandle {
    pub(super) fn send(&self, cmd: KernelCommand) {
        let _ = self.tx.send(cmd);
    }
}

pub(super) enum KernelCommand {
    EventsBatch(Vec<RoomEvent>),
    RouteResolved {
        target_seq: u64,
        actor_ids: Vec<ActorId>,
    },
    CompactActors {
        actor_ids: Vec<ActorId>,
        focus: Option<String>,
    },
    TriggerSchedule {
        schedule: Box<Schedule>,
        fired_at_ms: i64,
        reply_tx: oneshot::Sender<ScheduledTurnOutcome>,
    },
    ExecutionCanceled {
        execution_id: ExecutionId,
    },
    ConfigSwapped,
    Shutdown,
}

#[derive(Debug, Clone)]
struct PendingDebounce {
    sender_id: ActorId,
    last_seq: u64,
    first_enqueued_at: Instant,
    flush_at: Instant,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn spawn_room_kernel(
    room_id: RoomId,
    initial_last_seq: u64,
    initial_participants: Vec<(ActorId, u64)>,
    control: ControlPlane,
    registry: CapabilityDomainRegistry,
    responses: ModelClient,
    config: RoomRuntimeConfig,
) -> RoomKernelHandle {
    let (tx, rx) = mpsc::unbounded_channel();
    let self_tx = tx.clone();
    tokio::spawn(async move {
        let mut kernel = RoomKernel::new(
            room_id,
            initial_last_seq,
            initial_participants,
            control,
            registry,
            responses,
            config,
            self_tx,
        );
        kernel.run(rx).await;
    });
    RoomKernelHandle { tx }
}

struct RoomKernel {
    room_id: RoomId,
    control: ControlPlane,
    registry: CapabilityDomainRegistry,
    responses: ModelClient,
    config: RoomRuntimeConfig,
    self_tx: mpsc::UnboundedSender<KernelCommand>,
    participants: Vec<(ActorId, u64)>,
    runners: BTreeMap<ActorId, RunnerHandle>,
    pending_debounces: BTreeMap<ActorId, PendingDebounce>,
    known_executions: BTreeMap<ExecutionId, ActorId>,
}

impl RoomKernel {
    #[allow(clippy::too_many_arguments)]
    fn new(
        room_id: RoomId,
        initial_last_seq: u64,
        mut initial_participants: Vec<(ActorId, u64)>,
        control: ControlPlane,
        registry: CapabilityDomainRegistry,
        responses: ModelClient,
        config: RoomRuntimeConfig,
        self_tx: mpsc::UnboundedSender<KernelCommand>,
    ) -> Self {
        sort_participants(&mut initial_participants);
        let snapshot = control.snapshot();
        let mut kernel = Self {
            room_id,
            control,
            registry,
            responses,
            config,
            self_tx,
            participants: initial_participants,
            runners: BTreeMap::new(),
            pending_debounces: BTreeMap::new(),
            known_executions: BTreeMap::new(),
        };
        kernel.reconcile_runners(&snapshot, initial_last_seq, false);
        kernel
    }

    async fn run(&mut self, mut rx: mpsc::UnboundedReceiver<KernelCommand>) {
        loop {
            let next_deadline = self.pending_debounces.values().map(|d| d.flush_at).min();

            tokio::select! {
                cmd = rx.recv() => {
                    match cmd {
                        Some(KernelCommand::EventsBatch(events)) => {
                            self.handle_events_batch(&events);
                        }
                        Some(KernelCommand::RouteResolved { target_seq, actor_ids }) => {
                            let mut wake_targets = BTreeMap::new();
                            for actor_id in actor_ids {
                                if self.runners.contains_key(&actor_id) {
                                    wake_targets.insert(actor_id, target_seq);
                                }
                            }
                            self.dispatch_wakes_in_joined_order(&wake_targets);
                        }
                        Some(KernelCommand::CompactActors { actor_ids, focus }) => {
                            for actor_id in actor_ids {
                                if let Some(runner) = self.runners.get(&actor_id) {
                                    runner.send(RunnerCommand::Compact {
                                        trigger: CompactionTrigger::Manual,
                                        focus: focus.clone(),
                                    });
                                }
                            }
                        }
                        Some(KernelCommand::TriggerSchedule {
                            schedule,
                            fired_at_ms,
                            reply_tx,
                        }) => {
                            if let Some(runner) = self.runners.get(&schedule.target_actor_id) {
                                runner.send(RunnerCommand::ScheduledTurn {
                                    schedule,
                                    fired_at_ms,
                                    reply_tx,
                                });
                            } else {
                                let _ = reply_tx.send(ScheduledTurnOutcome {
                                    outcome: ScheduleRunOutcome::Skipped,
                                    detail: format!(
                                        "target actor `{}` has no active runner in room `{}`",
                                        schedule.target_actor_id, self.room_id
                                    ),
                                });
                            }
                        }
                        Some(KernelCommand::ExecutionCanceled { execution_id }) => {
                            for runner in self.runners.values() {
                                runner.cancel_execution(execution_id.clone());
                            }
                        }
                        Some(KernelCommand::ConfigSwapped) => {
                            let snapshot = self.control.snapshot();
                            let latest_seq = self
                                .control
                                .get_room_internal(&self.room_id)
                                .map(|r| r.last_seq)
                                .unwrap_or(0);
                            self.reconcile_runners(&snapshot, latest_seq, false);
                        }
                        Some(KernelCommand::Shutdown) | None => break,
                    }
                }
                _ = async {
                    if let Some(deadline) = next_deadline {
                        tokio::time::sleep_until(deadline).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {
                    self.flush_due_debounces();
                }
            }
        }

        for runner in self.runners.values() {
            runner.send(RunnerCommand::Shutdown);
        }
    }

    fn handle_events_batch(&mut self, events: &[RoomEvent]) {
        if events.is_empty() {
            return;
        }
        let snapshot = self.control.snapshot();
        let now = Instant::now();
        let batch_max_seq = events.last().map(|e| e.seq).unwrap_or(0);

        let mut immediate_join_wakes: BTreeMap<ActorId, u64> = BTreeMap::new();
        let mut wake_targets: BTreeMap<ActorId, u64> = BTreeMap::new();

        for event in events {
            match &event.kind {
                RoomEventKind::ParticipantAdded { target_actor_id } => {
                    let was_new = !self
                        .participants
                        .iter()
                        .any(|(actor_id, _)| actor_id == target_actor_id);
                    if was_new {
                        self.participants.push((target_actor_id.clone(), event.seq));
                        sort_participants(&mut self.participants);
                    }
                    if is_enabled_managed_agent(&snapshot, target_actor_id) {
                        let runner_was_absent = !self.runners.contains_key(target_actor_id);
                        if runner_was_absent {
                            let handle = spawn_runner(
                                self.room_id.clone(),
                                target_actor_id.clone(),
                                event.seq.saturating_sub(1),
                                false,
                                self.control.clone(),
                                self.registry.clone(),
                                self.responses.clone(),
                                self.config.clone(),
                            );
                            self.runners.insert(target_actor_id.clone(), handle);
                        }
                        if was_new || runner_was_absent {
                            immediate_join_wakes
                                .entry(target_actor_id.clone())
                                .and_modify(|s| *s = (*s).max(batch_max_seq))
                                .or_insert(batch_max_seq);
                            wake_targets
                                .entry(target_actor_id.clone())
                                .and_modify(|s| *s = (*s).max(batch_max_seq))
                                .or_insert(batch_max_seq);
                        }
                    }
                }
                RoomEventKind::ParticipantRemoved { target_actor_id } => {
                    self.participants
                        .retain(|(actor_id, _)| actor_id != target_actor_id);
                    if let Some(removed) = self.runners.remove(target_actor_id) {
                        removed.send(RunnerCommand::Shutdown);
                    }
                }
                RoomEventKind::MessagePosted { .. } => {
                    let debounce_ms = snapshot
                        .payload
                        .actors
                        .get(&event.actor_id)
                        .map(|a| a.debounce_ms)
                        .unwrap_or(0);

                    if debounce_ms > 0
                        && let Some(existing) = self.pending_debounces.get_mut(&event.actor_id)
                    {
                        let max_deadline = existing.first_enqueued_at
                            + Duration::from_millis(MAX_DEBOUNCE_WAIT_MS);
                        let desired = (now + Duration::from_millis(debounce_ms)).min(max_deadline);
                        existing.last_seq = event.seq;
                        existing.flush_at = desired;
                        continue;
                    }

                    // If every active peer runner was JUST added in this same atomic batch,
                    // don't hold the batch behind an extra debounce timer.
                    let peer_runners: Vec<ActorId> = self
                        .participants
                        .iter()
                        .map(|(id, _)| id)
                        .filter(|id| *id != &event.actor_id && self.runners.contains_key(*id))
                        .cloned()
                        .collect();
                    let all_already_joining = !peer_runners.is_empty()
                        && peer_runners
                            .iter()
                            .all(|id| immediate_join_wakes.contains_key(id));

                    if debounce_ms == 0 || all_already_joining {
                        self.trigger_message_routing(
                            &snapshot,
                            &event.actor_id,
                            event.seq,
                            &mut wake_targets,
                        );
                    } else {
                        let max_deadline = now + Duration::from_millis(MAX_DEBOUNCE_WAIT_MS);
                        let flush_at = (now + Duration::from_millis(debounce_ms)).min(max_deadline);
                        self.pending_debounces.insert(
                            event.actor_id.clone(),
                            PendingDebounce {
                                sender_id: event.actor_id.clone(),
                                last_seq: event.seq,
                                first_enqueued_at: now,
                                flush_at,
                            },
                        );
                    }
                }
                RoomEventKind::ExecutionStarted {
                    execution_id,
                    agent_id,
                    ..
                } => {
                    self.known_executions
                        .insert(execution_id.clone(), agent_id.clone());
                }
                RoomEventKind::ExecutionFinished { execution_id, .. }
                | RoomEventKind::ExecutionCanceled { execution_id, .. } => {
                    if let Some(agent_id) = execution_event_targets_agent(
                        &self.control,
                        &self.known_executions,
                        execution_id,
                    ) && self.runners.contains_key(&agent_id)
                    {
                        wake_targets
                            .entry(agent_id)
                            .and_modify(|s| *s = (*s).max(event.seq))
                            .or_insert(event.seq);
                    }
                }
                RoomEventKind::ConfigRollback { .. } => {
                    for (actor_id, _) in &self.participants {
                        if self.runners.contains_key(actor_id) {
                            wake_targets
                                .entry(actor_id.clone())
                                .and_modify(|s| *s = (*s).max(event.seq))
                                .or_insert(event.seq);
                        }
                    }
                }
                RoomEventKind::WorkspaceAttached { .. }
                | RoomEventKind::WorkspaceDetached { .. }
                | RoomEventKind::RoomMetadataUpdated { .. }
                | RoomEventKind::ExecutionUpdated { .. }
                | RoomEventKind::ScheduleCreated { .. }
                | RoomEventKind::ScheduleUpdated { .. }
                | RoomEventKind::ScheduleDeleted { .. }
                | RoomEventKind::AgentCompacted { .. } => {}
            }
        }

        self.dispatch_wakes_in_joined_order(&wake_targets);
    }

    fn flush_due_debounces(&mut self) {
        let now = Instant::now();
        let mut due: Vec<PendingDebounce> = self
            .pending_debounces
            .values()
            .filter(|d| d.flush_at <= now)
            .cloned()
            .collect();
        due.sort_by(|a, b| {
            a.last_seq
                .cmp(&b.last_seq)
                .then(a.sender_id.cmp(&b.sender_id))
        });

        let snapshot = self.control.snapshot();
        let mut wake_targets: BTreeMap<ActorId, u64> = BTreeMap::new();
        for item in due {
            self.pending_debounces.remove(&item.sender_id);
            self.trigger_message_routing(
                &snapshot,
                &item.sender_id,
                item.last_seq,
                &mut wake_targets,
            );
        }
        self.dispatch_wakes_in_joined_order(&wake_targets);
    }

    fn trigger_message_routing(
        &self,
        snapshot: &ConfigSnapshot,
        sender_id: &ActorId,
        seq: u64,
        wake_targets: &mut BTreeMap<ActorId, u64>,
    ) {
        let candidates: Vec<ActorId> = self
            .participants
            .iter()
            .map(|(id, _)| id)
            .filter(|id| {
                *id != sender_id
                    && self.runners.contains_key(*id)
                    && !wake_targets.contains_key(*id)
            })
            .cloned()
            .collect();
        if candidates.is_empty() {
            return;
        }

        let router_binding = snapshot
            .payload
            .global
            .router_model_profile_id
            .as_deref()
            .and_then(|id| snapshot.payload.global.resolve_model_profile(id))
            .map(|(provider, profile)| (provider.clone(), profile.clone()));

        // In a 1:1 room (at most one active managed agent runner) or when no router profile is
        // configured, wake directly. Once >= 2 managed agents participate, always route so one
        // agent addressing a human does not unconditionally ping-pong the remaining peer agent.
        let Some((router_provider, router_profile)) =
            router_binding.filter(|_| self.runners.len() > 1)
        else {
            for actor_id in candidates {
                wake_targets
                    .entry(actor_id)
                    .and_modify(|s| *s = (*s).max(seq))
                    .or_insert(seq);
            }
            return;
        };

        let candidate_descriptions: Vec<(ActorId, String)> = candidates
            .iter()
            .map(|id| {
                let desc = snapshot
                    .payload
                    .actors
                    .get(id)
                    .map(|a| format!("{} — {}", a.display_name, a.profile))
                    .unwrap_or_else(|| "Managed agent".to_string());
                (id.clone(), desc)
            })
            .collect();

        let control = self.control.clone();
        let responses = self.responses.clone();
        let room_id = self.room_id.clone();
        let sender_id = sender_id.clone();
        let self_tx = self.self_tx.clone();

        tokio::spawn(async move {
            let woken = router::route_message_wake(
                control,
                responses,
                room_id,
                router_provider,
                router_profile,
                sender_id,
                seq,
                candidates,
                candidate_descriptions,
            )
            .await;
            if !woken.is_empty() {
                let _ = self_tx.send(KernelCommand::RouteResolved {
                    target_seq: seq,
                    actor_ids: woken,
                });
            }
        });
    }

    fn dispatch_wakes_in_joined_order(&self, wake_targets: &BTreeMap<ActorId, u64>) {
        if wake_targets.is_empty() {
            return;
        }
        for (actor_id, _) in &self.participants {
            if let Some(&target_seq) = wake_targets.get(actor_id)
                && let Some(runner) = self.runners.get(actor_id)
            {
                runner.send(RunnerCommand::Wake { target_seq });
            }
        }
    }

    fn reconcile_runners(
        &mut self,
        snapshot: &ConfigSnapshot,
        current_room_seq: u64,
        initial_wake: bool,
    ) {
        let active_participant_agents: BTreeSet<ActorId> = self
            .participants
            .iter()
            .map(|(id, _)| id)
            .filter(|id| is_enabled_managed_agent(snapshot, id))
            .cloned()
            .collect();

        let existing_keys: Vec<ActorId> = self.runners.keys().cloned().collect();
        for actor_id in existing_keys {
            if !active_participant_agents.contains(&actor_id)
                && let Some(removed) = self.runners.remove(&actor_id)
            {
                removed.send(RunnerCommand::Shutdown);
            }
        }

        for actor_id in active_participant_agents {
            if !self.runners.contains_key(&actor_id) {
                let handle = spawn_runner(
                    self.room_id.clone(),
                    actor_id.clone(),
                    current_room_seq,
                    initial_wake,
                    self.control.clone(),
                    self.registry.clone(),
                    self.responses.clone(),
                    self.config.clone(),
                );
                self.runners.insert(actor_id, handle);
            }
        }
    }
}

fn is_enabled_managed_agent(snapshot: &ConfigSnapshot, actor_id: &ActorId) -> bool {
    snapshot.payload.managed_agents.contains_key(actor_id)
        && snapshot
            .payload
            .actors
            .get(actor_id)
            .is_some_and(|a| !a.disabled)
}

fn sort_participants(participants: &mut [(ActorId, u64)]) {
    participants.sort_by(|(a_id, a_seq), (b_id, b_seq)| a_seq.cmp(b_seq).then(a_id.cmp(b_id)));
}
