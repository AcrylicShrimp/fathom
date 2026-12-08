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
use super::runtime::{ActorTurnLocks, RoomRuntimeConfig, execution_event_targets_agent};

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
        route_request_id: u64,
        target_seq: u64,
        sender_is_managed: bool,
        actor_ids: Vec<ActorId>,
    },
    RouteAborted {
        route_request_id: u64,
    },
    WakeCompleted {
        actor_id: ActorId,
        dispatch_id: u64,
        posted_through_seq: u64,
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

#[derive(Debug, Clone, PartialEq, Eq)]
struct QueuedRouteWake {
    actor_id: ActorId,
    target_seq: u64,
    enqueued_seq: u64,
    latest_route_rank: Option<usize>,
}

/// Coordinates per-room wake dispatch limits, router priority order, and two-tier fairness.
struct TurnScheduler {
    max_concurrent_turns: Option<u32>,
    observed_room_seq: u64,
    awaiting_post_seq: u64,
    next_dispatch_id: u64,
    active_turns: BTreeMap<ActorId, u64>,
    last_spoke_seq: BTreeMap<ActorId, u64>,
    next_route_request_id: u64,
    latest_applied_route_id: u64,
    in_flight_routes: BTreeSet<u64>,
    direct_wakes: BTreeMap<ActorId, u64>,
    tier1_unspoken: Vec<QueuedRouteWake>,
    tier2_spoke: Vec<QueuedRouteWake>,
}

impl TurnScheduler {
    fn new(max_concurrent_turns: Option<u32>, initial_last_seq: u64) -> Self {
        Self {
            max_concurrent_turns,
            observed_room_seq: initial_last_seq,
            awaiting_post_seq: 0,
            next_dispatch_id: 0,
            active_turns: BTreeMap::new(),
            last_spoke_seq: BTreeMap::new(),
            next_route_request_id: 0,
            latest_applied_route_id: 0,
            in_flight_routes: BTreeSet::new(),
            direct_wakes: BTreeMap::new(),
            tier1_unspoken: Vec::new(),
            tier2_spoke: Vec::new(),
        }
    }

    fn set_max_concurrent_turns(&mut self, max_concurrent_turns: Option<u32>) {
        self.max_concurrent_turns = max_concurrent_turns;
    }

    fn record_observed_seq(&mut self, seq: u64) {
        self.observed_room_seq = self.observed_room_seq.max(seq);
    }

    fn record_message_posted(&mut self, sender_id: &ActorId, seq: u64) {
        self.last_spoke_seq
            .entry(sender_id.clone())
            .and_modify(|s| *s = (*s).max(seq))
            .or_insert(seq);
    }

    fn enqueue_direct_wakes(&mut self, wakes: &BTreeMap<ActorId, u64>) {
        for (actor_id, &target_seq) in wakes {
            self.direct_wakes
                .entry(actor_id.clone())
                .and_modify(|s| *s = (*s).max(target_seq))
                .or_insert(target_seq);
        }
    }

    fn allocate_route_request(&mut self, is_async: bool) -> u64 {
        self.next_route_request_id += 1;
        let id = self.next_route_request_id;
        if is_async {
            self.in_flight_routes.insert(id);
        }
        id
    }

    fn mark_route_aborted(&mut self, route_request_id: u64) {
        self.in_flight_routes.remove(&route_request_id);
    }

    fn is_waiting_for_routing(&self) -> bool {
        self.observed_room_seq < self.awaiting_post_seq
            || self
                .in_flight_routes
                .iter()
                .any(|&id| id > self.latest_applied_route_id)
    }

    fn apply_route_resolved(
        &mut self,
        route_request_id: u64,
        is_async: bool,
        target_seq: u64,
        sender_is_managed: bool,
        actor_ids: Vec<ActorId>,
        active_runners: &BTreeSet<ActorId>,
    ) {
        if is_async {
            self.in_flight_routes.remove(&route_request_id);
        }
        if route_request_id < self.latest_applied_route_id {
            return;
        }
        self.latest_applied_route_id = route_request_id;

        let mut seen = BTreeSet::new();
        let valid_wakes: Vec<ActorId> = actor_ids
            .into_iter()
            .filter(|id| active_runners.contains(id) && seen.insert(id.clone()))
            .collect();

        if !sender_is_managed {
            // A human/external message resets conversational floor priority cleanly.
            self.tier1_unspoken.clear();
            self.tier2_spoke.clear();
            for (rank, actor_id) in valid_wakes.into_iter().enumerate() {
                self.tier1_unspoken.push(QueuedRouteWake {
                    actor_id,
                    target_seq,
                    enqueued_seq: target_seq,
                    latest_route_rank: Some(rank),
                });
            }
            return;
        }

        // Preserve waiting unspoken agents (even if they spoke mid-turn on an older context)
        // so mid-turn follow-ups are never lost.
        self.tier1_unspoken
            .retain(|entry| active_runners.contains(&entry.actor_id));
        for entry in &mut self.tier1_unspoken {
            entry.latest_route_rank = None;
        }
        self.tier2_spoke.clear();

        let oldest_tier1_enqueued = self.tier1_unspoken.iter().map(|e| e.enqueued_seq).min();

        for (rank, actor_id) in valid_wakes.into_iter().enumerate() {
            if let Some(existing) = self
                .tier1_unspoken
                .iter_mut()
                .find(|entry| entry.actor_id == actor_id)
            {
                existing.target_seq = existing.target_seq.max(target_seq);
                existing.latest_route_rank = Some(rank);
                continue;
            }

            let already_spoke_while_others_wait = oldest_tier1_enqueued.is_some_and(|oldest| {
                self.last_spoke_seq.get(&actor_id).copied().unwrap_or(0) >= oldest
            });
            if already_spoke_while_others_wait {
                self.tier2_spoke.push(QueuedRouteWake {
                    actor_id,
                    target_seq,
                    enqueued_seq: target_seq,
                    latest_route_rank: Some(rank),
                });
            } else {
                self.tier1_unspoken.push(QueuedRouteWake {
                    actor_id,
                    target_seq,
                    enqueued_seq: target_seq,
                    latest_route_rank: Some(rank),
                });
            }
        }

        self.tier1_unspoken
            .sort_by_key(|entry| match entry.latest_route_rank {
                Some(rank) => (0u8, rank as u64),
                None => (1u8, entry.enqueued_seq),
            });
    }

    fn mark_wake_completed(
        &mut self,
        actor_id: &ActorId,
        dispatch_id: u64,
        posted_through_seq: u64,
    ) -> bool {
        if self.active_turns.get(actor_id).copied() == Some(dispatch_id) {
            self.active_turns.remove(actor_id);
            self.awaiting_post_seq = self.awaiting_post_seq.max(posted_through_seq);
            true
        } else {
            false
        }
    }

    fn remove_runner(&mut self, actor_id: &ActorId) {
        self.active_turns.remove(actor_id);
        self.direct_wakes.remove(actor_id);
        self.tier1_unspoken.retain(|e| &e.actor_id != actor_id);
        self.tier2_spoke.retain(|e| &e.actor_id != actor_id);
    }

    fn available_slots(&self) -> usize {
        self.max_concurrent_turns.map_or(usize::MAX, |n| {
            (n as usize).saturating_sub(self.active_turns.len())
        })
    }

    fn allocate_dispatch_id(&mut self) -> u64 {
        self.next_dispatch_id += 1;
        self.next_dispatch_id
    }

    fn take_queued_max_seq(&mut self, actor_id: &ActorId) -> u64 {
        let mut max_seq = 0u64;
        self.tier1_unspoken.retain(|entry| {
            if &entry.actor_id == actor_id {
                max_seq = max_seq.max(entry.target_seq);
                false
            } else {
                true
            }
        });
        self.tier2_spoke.retain(|entry| {
            if &entry.actor_id == actor_id {
                max_seq = max_seq.max(entry.target_seq);
                false
            } else {
                true
            }
        });
        max_seq
    }

    fn drain_dispatches(
        &mut self,
        participants: &[(ActorId, u64)],
        active_runners: &BTreeSet<ActorId>,
    ) -> Vec<(ActorId, u64, u64)> {
        self.direct_wakes
            .retain(|actor_id, _| active_runners.contains(actor_id));
        self.tier1_unspoken
            .retain(|entry| active_runners.contains(&entry.actor_id));
        self.tier2_spoke
            .retain(|entry| active_runners.contains(&entry.actor_id));

        let mut dispatches = Vec::new();

        for (actor_id, _) in participants {
            if !active_runners.contains(actor_id) {
                continue;
            }
            let Some(&direct_target_seq) = self.direct_wakes.get(actor_id) else {
                continue;
            };
            let is_active = self.active_turns.contains_key(actor_id);
            if !is_active && self.available_slots() == 0 {
                continue;
            }
            self.direct_wakes.remove(actor_id);
            let queued_seq = self.take_queued_max_seq(actor_id);
            let target_seq = direct_target_seq.max(queued_seq);
            let dispatch_id = self.allocate_dispatch_id();
            self.active_turns.insert(actor_id.clone(), dispatch_id);
            dispatches.push((actor_id.clone(), target_seq, dispatch_id));
        }

        if self.max_concurrent_turns.is_some() && self.is_waiting_for_routing() {
            return dispatches;
        }

        while self.available_slots() > 0 {
            let unlimited = self.max_concurrent_turns.is_none();
            let picked = if let Some(idx) = self.tier1_unspoken.iter().position(|entry| {
                active_runners.contains(&entry.actor_id)
                    && (unlimited || !self.active_turns.contains_key(&entry.actor_id))
            }) {
                self.tier1_unspoken.remove(idx)
            } else if let Some(idx) = self.tier2_spoke.iter().position(|entry| {
                active_runners.contains(&entry.actor_id)
                    && (unlimited || !self.active_turns.contains_key(&entry.actor_id))
            }) {
                self.tier2_spoke.remove(idx)
            } else {
                break;
            };

            let dispatch_id = self.allocate_dispatch_id();
            self.active_turns
                .insert(picked.actor_id.clone(), dispatch_id);
            dispatches.push((picked.actor_id, picked.target_seq, dispatch_id));
        }

        dispatches
    }
}

struct RouteFlightGuard {
    route_request_id: u64,
    self_tx: mpsc::UnboundedSender<KernelCommand>,
    completed: bool,
}

impl Drop for RouteFlightGuard {
    fn drop(&mut self) {
        if !self.completed {
            let _ = self.self_tx.send(KernelCommand::RouteAborted {
                route_request_id: self.route_request_id,
            });
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn spawn_room_kernel(
    room_id: RoomId,
    initial_last_seq: u64,
    initial_max_concurrent_turns: Option<u32>,
    initial_participants: Vec<(ActorId, u64)>,
    control: ControlPlane,
    registry: CapabilityDomainRegistry,
    responses: ModelClient,
    config: RoomRuntimeConfig,
    actor_locks: ActorTurnLocks,
) -> RoomKernelHandle {
    let (tx, rx) = mpsc::unbounded_channel();
    let self_tx = tx.clone();
    tokio::spawn(async move {
        let mut kernel = RoomKernel::new(
            room_id,
            initial_last_seq,
            initial_max_concurrent_turns,
            initial_participants,
            control,
            registry,
            responses,
            config,
            actor_locks,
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
    actor_locks: ActorTurnLocks,
    self_tx: mpsc::UnboundedSender<KernelCommand>,
    participants: Vec<(ActorId, u64)>,
    runners: BTreeMap<ActorId, RunnerHandle>,
    pending_debounces: BTreeMap<ActorId, PendingDebounce>,
    known_executions: BTreeMap<ExecutionId, ActorId>,
    scheduler: TurnScheduler,
}

impl RoomKernel {
    #[allow(clippy::too_many_arguments)]
    fn new(
        room_id: RoomId,
        initial_last_seq: u64,
        initial_max_concurrent_turns: Option<u32>,
        mut initial_participants: Vec<(ActorId, u64)>,
        control: ControlPlane,
        registry: CapabilityDomainRegistry,
        responses: ModelClient,
        config: RoomRuntimeConfig,
        actor_locks: ActorTurnLocks,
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
            actor_locks,
            self_tx,
            participants: initial_participants,
            runners: BTreeMap::new(),
            pending_debounces: BTreeMap::new(),
            known_executions: BTreeMap::new(),
            scheduler: TurnScheduler::new(initial_max_concurrent_turns, initial_last_seq),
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
                        Some(KernelCommand::RouteResolved {
                            route_request_id,
                            target_seq,
                            sender_is_managed,
                            actor_ids,
                        }) => {
                            let active_runners: BTreeSet<ActorId> =
                                self.runners.keys().cloned().collect();
                            self.scheduler.apply_route_resolved(
                                route_request_id,
                                true,
                                target_seq,
                                sender_is_managed,
                                actor_ids,
                                &active_runners,
                            );
                            self.dispatch_pending_wakes();
                        }
                        Some(KernelCommand::RouteAborted { route_request_id }) => {
                            self.scheduler.mark_route_aborted(route_request_id);
                            self.dispatch_pending_wakes();
                        }
                        Some(KernelCommand::WakeCompleted {
                            actor_id,
                            dispatch_id,
                            posted_through_seq,
                        }) => {
                            if self.scheduler.mark_wake_completed(
                                &actor_id,
                                dispatch_id,
                                posted_through_seq,
                            ) {
                                self.dispatch_pending_wakes();
                            }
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
        self.scheduler.record_observed_seq(batch_max_seq);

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
                        let is_self_join = &event.actor_id == target_actor_id;
                        let runner_was_absent = !self.runners.contains_key(target_actor_id);
                        if runner_was_absent {
                            let initial_last_seq = if is_self_join {
                                event.seq
                            } else {
                                event.seq.saturating_sub(1)
                            };
                            let handle = spawn_runner(
                                self.room_id.clone(),
                                target_actor_id.clone(),
                                initial_last_seq,
                                false,
                                self.control.clone(),
                                self.registry.clone(),
                                self.responses.clone(),
                                self.config.clone(),
                                self.self_tx.clone(),
                                self.actor_locks.lock_for(target_actor_id),
                            );
                            self.runners.insert(target_actor_id.clone(), handle);
                        }
                        if (was_new || runner_was_absent) && !is_self_join {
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
                    self.scheduler.remove_runner(target_actor_id);
                }
                RoomEventKind::MessagePosted { .. } => {
                    self.scheduler
                        .record_message_posted(&event.actor_id, event.seq);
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
                            &wake_targets,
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
                RoomEventKind::RoomMetadataUpdated {
                    max_concurrent_turns,
                    ..
                } => {
                    self.scheduler
                        .set_max_concurrent_turns(*max_concurrent_turns);
                }
                RoomEventKind::WorkspaceAttached { .. }
                | RoomEventKind::WorkspaceDetached { .. }
                | RoomEventKind::ExecutionUpdated { .. }
                | RoomEventKind::ScheduleCreated { .. }
                | RoomEventKind::ScheduleUpdated { .. }
                | RoomEventKind::ScheduleDeleted { .. }
                | RoomEventKind::AgentCompacted { .. } => {}
            }
        }

        self.scheduler.enqueue_direct_wakes(&wake_targets);
        self.dispatch_pending_wakes();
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
        let empty_direct = BTreeMap::new();
        for item in due {
            self.pending_debounces.remove(&item.sender_id);
            self.trigger_message_routing(&snapshot, &item.sender_id, item.last_seq, &empty_direct);
        }
        self.dispatch_pending_wakes();
    }

    fn trigger_message_routing(
        &mut self,
        snapshot: &ConfigSnapshot,
        sender_id: &ActorId,
        seq: u64,
        batch_direct_wakes: &BTreeMap<ActorId, u64>,
    ) {
        let candidates: Vec<ActorId> = self
            .participants
            .iter()
            .map(|(id, _)| id)
            .filter(|id| {
                *id != sender_id
                    && self.runners.contains_key(*id)
                    && !batch_direct_wakes.contains_key(*id)
            })
            .cloned()
            .collect();
        if candidates.is_empty() {
            return;
        }

        let sender_is_managed = snapshot.payload.managed_agents.contains_key(sender_id);
        let router_binding = snapshot
            .payload
            .global
            .router_model_profile_id
            .as_deref()
            .and_then(|id| snapshot.payload.global.resolve_model_profile(id))
            .map(|(provider, profile)| (provider.clone(), profile.clone()));

        // In a 1:1 room (at most one active managed agent runner) or when no router profile is
        // configured, route directly through the turn scheduler. Once >= 2 managed agents
        // participate, use the Tier-1 router so one agent addressing a human does not
        // unconditionally ping-pong the remaining peer agents.
        let Some((router_provider, router_profile)) =
            router_binding.filter(|_| self.runners.len() > 1)
        else {
            let route_request_id = self.scheduler.allocate_route_request(false);
            let active_runners: BTreeSet<ActorId> = self.runners.keys().cloned().collect();
            self.scheduler.apply_route_resolved(
                route_request_id,
                false,
                seq,
                sender_is_managed,
                candidates,
                &active_runners,
            );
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

        let route_request_id = self.scheduler.allocate_route_request(true);
        let control = self.control.clone();
        let responses = self.responses.clone();
        let room_id = self.room_id.clone();
        let sender_id = sender_id.clone();
        let self_tx = self.self_tx.clone();

        tokio::spawn(async move {
            let mut guard = RouteFlightGuard {
                route_request_id,
                self_tx: self_tx.clone(),
                completed: false,
            };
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
            guard.completed = true;
            let _ = self_tx.send(KernelCommand::RouteResolved {
                route_request_id,
                target_seq: seq,
                sender_is_managed,
                actor_ids: woken,
            });
        });
    }

    fn dispatch_pending_wakes(&mut self) {
        let active_runners: BTreeSet<ActorId> = self.runners.keys().cloned().collect();
        let dispatches = self
            .scheduler
            .drain_dispatches(&self.participants, &active_runners);
        for (actor_id, target_seq, dispatch_id) in dispatches {
            if let Some(runner) = self.runners.get(&actor_id) {
                runner.send(RunnerCommand::Wake {
                    target_seq,
                    dispatch_id,
                });
            } else {
                self.scheduler.remove_runner(&actor_id);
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
        let mut removed_any = false;
        for actor_id in existing_keys {
            if !active_participant_agents.contains(&actor_id)
                && let Some(removed) = self.runners.remove(&actor_id)
            {
                removed.send(RunnerCommand::Shutdown);
                self.scheduler.remove_runner(&actor_id);
                removed_any = true;
            }
        }

        for actor_id in active_participant_agents {
            if !self.runners.contains_key(&actor_id) {
                let lock = self.actor_locks.lock_for(&actor_id);
                let handle = spawn_runner(
                    self.room_id.clone(),
                    actor_id.clone(),
                    current_room_seq,
                    initial_wake,
                    self.control.clone(),
                    self.registry.clone(),
                    self.responses.clone(),
                    self.config.clone(),
                    self.self_tx.clone(),
                    lock,
                );
                self.runners.insert(actor_id, handle);
            }
        }

        if removed_any {
            self.dispatch_pending_wakes();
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

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use fathom_protocol::ActorId;

    use super::TurnScheduler;

    fn actors(names: &[&str]) -> Vec<ActorId> {
        names.iter().map(|n| ActorId::new(*n)).collect()
    }

    fn participants(names: &[&str]) -> Vec<(ActorId, u64)> {
        names
            .iter()
            .enumerate()
            .map(|(idx, n)| (ActorId::new(*n), (idx + 1) as u64))
            .collect()
    }

    fn runner_set(names: &[&str]) -> BTreeSet<ActorId> {
        names.iter().map(|n| ActorId::new(*n)).collect()
    }

    #[test]
    fn turn_scheduler_unlimited_dispatches_all_in_router_priority_order() {
        let mut scheduler = TurnScheduler::new(None, 0);
        let runners = runner_set(&["aria", "chloe", "rin"]);
        let parts = participants(&["aria", "chloe", "rin"]);

        let req1 = scheduler.allocate_route_request(true);
        scheduler.apply_route_resolved(
            req1,
            true,
            10,
            false,
            actors(&["rin", "chloe", "aria"]),
            &runners,
        );

        let dispatches = scheduler.drain_dispatches(&parts, &runners);
        let dispatched_actors: Vec<ActorId> =
            dispatches.iter().map(|(id, _, _)| id.clone()).collect();
        assert_eq!(dispatched_actors, actors(&["rin", "chloe", "aria"]));
        assert!(dispatches.iter().all(|(_, seq, _)| *seq == 10));
    }

    #[test]
    fn turn_scheduler_bounded_serializes_turns_and_promotes_on_pass() {
        let mut scheduler = TurnScheduler::new(Some(1), 0);
        let runners = runner_set(&["aria", "chloe", "rin"]);
        let parts = participants(&["aria", "chloe", "rin"]);

        let req1 = scheduler.allocate_route_request(true);
        scheduler.apply_route_resolved(
            req1,
            true,
            10,
            false,
            actors(&["chloe", "aria", "rin"]),
            &runners,
        );

        let d1 = scheduler.drain_dispatches(&parts, &runners);
        assert_eq!(d1.len(), 1);
        assert_eq!(d1[0].0, ActorId::new("chloe"));
        let chloe_dispatch = d1[0].2;

        // While chloe holds the sole slot, nobody else dispatches.
        assert!(scheduler.drain_dispatches(&parts, &runners).is_empty());

        // Chloe calls room__pass (no message, no in-flight route) -> aria wakes immediately.
        assert!(scheduler.mark_wake_completed(&ActorId::new("chloe"), chloe_dispatch, 0));
        let d2 = scheduler.drain_dispatches(&parts, &runners);
        assert_eq!(d2.len(), 1);
        assert_eq!(d2[0].0, ActorId::new("aria"));
    }

    #[test]
    fn turn_scheduler_pauses_while_non_stale_route_is_in_flight() {
        let mut scheduler = TurnScheduler::new(Some(1), 0);
        let runners = runner_set(&["aria", "chloe", "rin"]);
        let parts = participants(&["aria", "chloe", "rin"]);

        let req1 = scheduler.allocate_route_request(true);
        scheduler.apply_route_resolved(req1, true, 10, false, actors(&["aria", "rin"]), &runners);
        let d1 = scheduler.drain_dispatches(&parts, &runners);
        assert_eq!(d1[0].0, ActorId::new("aria"));
        let aria_dispatch = d1[0].2;

        // Aria posts seq=11, spawning async router request 2 before finishing turn.
        scheduler.record_observed_seq(11);
        scheduler.record_message_posted(&ActorId::new("aria"), 11);
        let req2 = scheduler.allocate_route_request(true);

        // Aria finishes BEFORE req2 returns -> rin must NOT jump ahead until req2 resolves.
        assert!(scheduler.mark_wake_completed(&ActorId::new("aria"), aria_dispatch, 11));
        assert!(scheduler.drain_dispatches(&parts, &runners).is_empty());

        // Router picks chloe (new priority rank 0) -> chloe runs before older waiter rin.
        scheduler.apply_route_resolved(req2, true, 11, true, actors(&["chloe"]), &runners);
        let d2 = scheduler.drain_dispatches(&parts, &runners);
        assert_eq!(d2.len(), 1);
        assert_eq!(d2[0].0, ActorId::new("chloe"));
    }

    #[test]
    fn turn_scheduler_two_tier_prevents_ping_pong_starvation_and_clears_on_empty_route() {
        let mut scheduler = TurnScheduler::new(Some(1), 0);
        let runners = runner_set(&["fathom", "aria", "chloe", "rin", "noelle"]);
        let parts = participants(&["fathom", "aria", "chloe", "rin", "noelle"]);

        // 1. Fathom opens debate -> router wakes [aria, chloe, rin, noelle].
        scheduler.record_observed_seq(10);
        scheduler.record_message_posted(&ActorId::new("fathom"), 10);
        let r1 = scheduler.allocate_route_request(true);
        scheduler.apply_route_resolved(
            r1,
            true,
            10,
            true,
            actors(&["aria", "chloe", "rin", "noelle"]),
            &runners,
        );
        let d1 = scheduler.drain_dispatches(&parts, &runners);
        assert_eq!(d1[0].0, ActorId::new("aria"));

        // 2. Aria speaks seq=11 addressing chloe; chloe hasn't spoken yet so chloe jumps to front.
        scheduler.record_observed_seq(11);
        scheduler.record_message_posted(&ActorId::new("aria"), 11);
        let r2 = scheduler.allocate_route_request(true);
        assert!(scheduler.mark_wake_completed(&ActorId::new("aria"), d1[0].2, 11));
        scheduler.apply_route_resolved(r2, true, 11, true, actors(&["chloe"]), &runners);
        let d2 = scheduler.drain_dispatches(&parts, &runners);
        assert_eq!(d2[0].0, ActorId::new("chloe"));
        assert_eq!(d2[0].1, 11);

        // 3. Chloe counters seq=12 addressing aria; aria ALREADY spoke at seq=11 while rin &
        // noelle waited at seq=10 -> aria is deferred to Tier 2, rin runs next!
        scheduler.record_observed_seq(12);
        scheduler.record_message_posted(&ActorId::new("chloe"), 12);
        let r3 = scheduler.allocate_route_request(true);
        assert!(scheduler.mark_wake_completed(&ActorId::new("chloe"), d2[0].2, 12));
        scheduler.apply_route_resolved(r3, true, 12, true, actors(&["aria"]), &runners);
        let d3 = scheduler.drain_dispatches(&parts, &runners);
        assert_eq!(d3[0].0, ActorId::new("rin"));

        // 4. Rin passes -> unspoken noelle still precedes Tier 2 aria.
        assert!(scheduler.mark_wake_completed(&ActorId::new("rin"), d3[0].2, 0));
        let d4 = scheduler.drain_dispatches(&parts, &runners);
        assert_eq!(d4[0].0, ActorId::new("noelle"));

        // 5. Noelle posts seq=13 and router returns [] -> Tier 2 aria is cleared cleanly.
        scheduler.record_observed_seq(13);
        scheduler.record_message_posted(&ActorId::new("noelle"), 13);
        let r4 = scheduler.allocate_route_request(true);
        assert!(scheduler.mark_wake_completed(&ActorId::new("noelle"), d4[0].2, 13));
        scheduler.apply_route_resolved(r4, true, 13, true, Vec::new(), &runners);
        assert!(scheduler.drain_dispatches(&parts, &runners).is_empty());
    }

    #[test]
    fn turn_scheduler_human_message_resets_agent_queue() {
        let mut scheduler = TurnScheduler::new(Some(1), 0);
        let runners = runner_set(&["aria", "chloe", "rin"]);
        let parts = participants(&["aria", "chloe", "rin"]);

        let r1 = scheduler.allocate_route_request(true);
        scheduler.apply_route_resolved(r1, true, 10, true, actors(&["aria", "chloe"]), &runners);
        let d1 = scheduler.drain_dispatches(&parts, &runners);
        assert_eq!(d1[0].0, ActorId::new("aria"));
        assert!(scheduler.mark_wake_completed(&ActorId::new("aria"), d1[0].2, 0));

        // Human (sender_is_managed = false) interrupts and directs only rin.
        let r2 = scheduler.allocate_route_request(true);
        scheduler.apply_route_resolved(r2, true, 11, false, actors(&["rin"]), &runners);
        let d2 = scheduler.drain_dispatches(&parts, &runners);
        assert_eq!(d2.len(), 1);
        assert_eq!(d2[0].0, ActorId::new("rin"));
        assert!(scheduler.mark_wake_completed(&ActorId::new("rin"), d2[0].2, 0));
        // Stale chloe waiter from before human message is gone.
        assert!(scheduler.drain_dispatches(&parts, &runners).is_empty());
    }

    #[test]
    fn turn_scheduler_ignores_stale_route_and_does_not_block_newer_route() {
        let mut scheduler = TurnScheduler::new(Some(1), 0);
        let runners = runner_set(&["aria", "chloe"]);
        let parts = participants(&["aria", "chloe"]);

        let stale_id = scheduler.allocate_route_request(true);
        let newer_id = scheduler.allocate_route_request(true);

        // Newer route completes first (while stale_id is still in flight).
        scheduler.apply_route_resolved(newer_id, true, 11, false, actors(&["chloe"]), &runners);
        // Stale route still in `in_flight_routes` must NOT block newer_id's dispatch.
        let d1 = scheduler.drain_dispatches(&parts, &runners);
        assert_eq!(d1.len(), 1);
        assert_eq!(d1[0].0, ActorId::new("chloe"));
        assert!(scheduler.mark_wake_completed(&ActorId::new("chloe"), d1[0].2, 0));

        // Late stale route completion picking aria is ignored completely.
        scheduler.apply_route_resolved(stale_id, true, 10, false, actors(&["aria"]), &runners);
        assert!(scheduler.drain_dispatches(&parts, &runners).is_empty());
    }

    #[test]
    fn turn_scheduler_direct_wakes_runner_removal_limit_bump_and_stale_ack() {
        let mut scheduler = TurnScheduler::new(Some(1), 0);
        let mut runners = runner_set(&["aria", "chloe", "rin"]);
        let parts = participants(&["aria", "chloe", "rin"]);

        let r1 = scheduler.allocate_route_request(true);
        scheduler.apply_route_resolved(
            r1,
            true,
            10,
            true,
            actors(&["aria", "chloe", "rin"]),
            &runners,
        );
        let d1 = scheduler.drain_dispatches(&parts, &runners);
        assert_eq!(d1[0].0, ActorId::new("aria"));
        let aria_dispatch = d1[0].2;

        // Enqueue ExecutionFinished direct wake for chloe and route for aria=11.
        let mut direct = BTreeMap::new();
        direct.insert(ActorId::new("chloe"), 12);
        scheduler.enqueue_direct_wakes(&direct);
        let r2 = scheduler.allocate_route_request(true);
        scheduler.apply_route_resolved(r2, true, 13, false, actors(&["rin"]), &runners);

        // Stale dispatch_id completion is rejected without releasing aria's slot.
        assert!(!scheduler.mark_wake_completed(&ActorId::new("aria"), aria_dispatch + 99, 0));
        assert!(scheduler.drain_dispatches(&parts, &runners).is_empty());

        // Removing active runner aria immediately unblocks direct wake for chloe first.
        runners.remove(&ActorId::new("aria"));
        scheduler.remove_runner(&ActorId::new("aria"));
        let d2 = scheduler.drain_dispatches(&parts, &runners);
        assert_eq!(d2.len(), 1);
        assert_eq!(d2[0].0, ActorId::new("chloe"));
        assert_eq!(d2[0].1, 12);

        // Raising concurrency limit from 1 -> 2 immediately dispatches remaining waiter rin.
        scheduler.set_max_concurrent_turns(Some(2));
        let d3 = scheduler.drain_dispatches(&parts, &runners);
        assert_eq!(d3.len(), 1);
        assert_eq!(d3[0].0, ActorId::new("rin"));
    }

    #[test]
    fn turn_scheduler_waits_for_posted_event_batch_before_dispatching_next_speaker() {
        let mut scheduler = TurnScheduler::new(Some(1), 9);
        let runners = runner_set(&["aria", "rin"]);
        let parts = participants(&["aria", "rin"]);

        scheduler.record_observed_seq(9);
        scheduler.record_message_posted(&ActorId::new("aria"), 9);
        let r1 = scheduler.allocate_route_request(true);
        scheduler.apply_route_resolved(r1, true, 9, true, actors(&["rin"]), &runners);
        // Simulate aria queued earlier in Tier 2 behind rin.
        scheduler.tier2_spoke.push(super::QueuedRouteWake {
            actor_id: ActorId::new("aria"),
            target_seq: 8,
            enqueued_seq: 8,
            latest_route_rank: Some(0),
        });

        let d1 = scheduler.drain_dispatches(&parts, &runners);
        assert_eq!(d1[0].0, ActorId::new("rin"));

        // Rin posts seq=10 and WakeCompleted reaches kernel BEFORE EventsBatch(seq=10).
        assert!(scheduler.mark_wake_completed(&ActorId::new("rin"), d1[0].2, 10));
        // Must pause rather than popping Tier 2 aria while observed_room_seq (9) < 10.
        assert!(scheduler.drain_dispatches(&parts, &runners).is_empty());

        // EventsBatch(seq=10) arrives and allocates async route -> still paused while in flight.
        scheduler.record_observed_seq(10);
        scheduler.record_message_posted(&ActorId::new("rin"), 10);
        let r2 = scheduler.allocate_route_request(true);
        assert!(scheduler.drain_dispatches(&parts, &runners).is_empty());

        // Router returns [] -> Tier 2 aria is cleared cleanly.
        scheduler.apply_route_resolved(r2, true, 10, true, Vec::new(), &runners);
        assert!(scheduler.drain_dispatches(&parts, &runners).is_empty());
    }
}
