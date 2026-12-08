use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use fathom_protocol::{ActorId, ExecutionId, RoomEvent, RoomId, ScheduleRunOutcome};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

use crate::agent::model::ModelClient;
use crate::capability_domain::CapabilityDomainRegistry;
use crate::control::{ControlPlane, RuntimeSignal};
use crate::error::AppError;
use crate::scheduler::ScheduledTurnOutcome;

use super::kernel::{KernelCommand, RoomKernelHandle, spawn_room_kernel};

#[derive(Debug, Clone)]
pub struct RoomRuntimeConfig {
    pub foreground_wait_budget: Duration,
}

impl Default for RoomRuntimeConfig {
    fn default() -> Self {
        Self {
            foreground_wait_budget: Duration::from_secs(10),
        }
    }
}

pub struct RoomRuntimeHandle {
    shutdown_tx: watch::Sender<bool>,
    task: JoinHandle<()>,
}

impl Drop for RoomRuntimeHandle {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
        self.task.abort();
    }
}

#[derive(Clone, Default)]
pub(super) struct ActorTurnLocks {
    locks: Arc<Mutex<BTreeMap<ActorId, Arc<tokio::sync::Mutex<()>>>>>,
}

impl ActorTurnLocks {
    pub(super) fn lock_for(&self, actor_id: &ActorId) -> Arc<tokio::sync::Mutex<()>> {
        let mut guard = self.locks.lock().expect("actor turn locks poisoned");
        guard
            .entry(actor_id.clone())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }
}

pub struct RoomRuntime;

impl RoomRuntime {
    pub fn start(
        control: ControlPlane,
        config: RoomRuntimeConfig,
    ) -> Result<RoomRuntimeHandle, AppError> {
        let registry = CapabilityDomainRegistry::build_default_registry(control.clone());
        let responses = control.model_client().clone();
        let actor_locks = ActorTurnLocks::default();

        let (signal_tx, mut signal_rx) = mpsc::unbounded_channel::<RuntimeSignal>();
        control.attach_runtime_sender(signal_tx);

        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);

        let existing_rooms = control.list_rooms_internal()?;
        let snapshot = control.snapshot();
        let mut initial_kernels: BTreeMap<RoomId, RoomKernelHandle> = BTreeMap::new();

        for room in existing_rooms {
            let participants = control.list_room_participants_with_seq(&room.id)?;
            let has_enabled_agent = participants.iter().any(|(actor_id, _)| {
                snapshot.payload.managed_agents.contains_key(actor_id)
                    && snapshot
                        .payload
                        .actors
                        .get(actor_id)
                        .is_some_and(|a| !a.disabled)
            });
            if has_enabled_agent {
                let handle = spawn_room_kernel(
                    room.id.clone(),
                    room.last_seq,
                    room.max_concurrent_turns,
                    participants,
                    control.clone(),
                    registry.clone(),
                    responses.clone(),
                    config.clone(),
                    actor_locks.clone(),
                );
                initial_kernels.insert(room.id, handle);
            }
        }

        let task = tokio::spawn(async move {
            let mut kernels = initial_kernels;
            loop {
                tokio::select! {
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                    }
                    signal = signal_rx.recv() => {
                        let Some(signal) = signal else {
                            break;
                        };
                        match signal {
                            RuntimeSignal::RoomEventsCommitted { room_id, events } => {
                                if events.is_empty() {
                                    continue;
                                }
                                let kernel = match kernels.get(&room_id) {
                                    Some(existing) => existing.clone(),
                                    None => {
                                        let first_seq = events[0].seq;
                                        let participants = control
                                            .list_room_participants_with_seq(&room_id)
                                            .unwrap_or_default()
                                            .into_iter()
                                            .filter(|(_, joined_seq)| *joined_seq < first_seq)
                                            .collect::<Vec<(ActorId, u64)>>();
                                        let max_concurrent_turns = control
                                            .get_room_internal(&room_id)
                                            .ok()
                                            .and_then(|r| r.max_concurrent_turns);
                                        let baseline_seq = first_seq.saturating_sub(1);
                                        let handle = spawn_room_kernel(
                                            room_id.clone(),
                                            baseline_seq,
                                            max_concurrent_turns,
                                            participants,
                                            control.clone(),
                                            registry.clone(),
                                            responses.clone(),
                                            config.clone(),
                                            actor_locks.clone(),
                                        );
                                        kernels.insert(room_id.clone(), handle.clone());
                                        handle
                                    }
                                };
                                kernel.send(KernelCommand::EventsBatch(events));
                            }
                            RuntimeSignal::CompactRoom {
                                room_id,
                                actor_ids,
                                focus,
                            } => {
                                if let Some(kernel) = ensure_room_kernel(
                                    &mut kernels,
                                    &control,
                                    &registry,
                                    &responses,
                                    &config,
                                    &actor_locks,
                                    &room_id,
                                ) {
                                    kernel.send(KernelCommand::CompactActors { actor_ids, focus });
                                }
                            }
                            RuntimeSignal::ScheduleTriggered {
                                schedule,
                                fired_at_ms,
                                reply_tx,
                            } => {
                                if let Some(kernel) = ensure_room_kernel(
                                    &mut kernels,
                                    &control,
                                    &registry,
                                    &responses,
                                    &config,
                                    &actor_locks,
                                    &schedule.room_id,
                                ) {
                                    kernel.send(KernelCommand::TriggerSchedule {
                                        schedule: Box::new(schedule),
                                        fired_at_ms,
                                        reply_tx,
                                    });
                                } else {
                                    let _ = reply_tx.send(ScheduledTurnOutcome {
                                        outcome: ScheduleRunOutcome::Skipped,
                                        detail: format!("room `{}` not found", schedule.room_id),
                                    });
                                }
                            }
                            RuntimeSignal::ExecutionCanceled {
                                room_id,
                                execution_id,
                                ..
                            } => {
                                if let Some(kernel) = kernels.get(&room_id) {
                                    kernel.send(KernelCommand::ExecutionCanceled { execution_id });
                                }
                            }
                            RuntimeSignal::ConfigSwapped { .. } => {
                                for kernel in kernels.values() {
                                    kernel.send(KernelCommand::ConfigSwapped);
                                }
                            }
                        }
                    }
                }
            }

            for kernel in kernels.into_values() {
                kernel.send(KernelCommand::Shutdown);
            }
        });

        Ok(RoomRuntimeHandle { shutdown_tx, task })
    }
}

#[allow(clippy::too_many_arguments)]
fn ensure_room_kernel(
    kernels: &mut BTreeMap<RoomId, RoomKernelHandle>,
    control: &ControlPlane,
    registry: &CapabilityDomainRegistry,
    responses: &ModelClient,
    config: &RoomRuntimeConfig,
    actor_locks: &ActorTurnLocks,
    room_id: &RoomId,
) -> Option<RoomKernelHandle> {
    if let Some(existing) = kernels.get(room_id) {
        return Some(existing.clone());
    }
    let room = control.get_room_internal(room_id).ok()?;
    let participants = control.list_room_participants_with_seq(room_id).ok()?;
    let handle = spawn_room_kernel(
        room.id.clone(),
        room.last_seq,
        room.max_concurrent_turns,
        participants,
        control.clone(),
        registry.clone(),
        responses.clone(),
        config.clone(),
        actor_locks.clone(),
    );
    kernels.insert(room_id.clone(), handle.clone());
    Some(handle)
}

pub(super) fn execution_event_targets_agent(
    control: &ControlPlane,
    known_executions: &BTreeMap<ExecutionId, ActorId>,
    execution_id: &ExecutionId,
) -> Option<ActorId> {
    known_executions.get(execution_id).cloned().or_else(|| {
        control
            .get_execution_internal(execution_id)
            .ok()
            .map(|e| e.agent_id)
    })
}

#[allow(dead_code)]
fn _assert_room_event_send_sync(_ev: RoomEvent) {}
