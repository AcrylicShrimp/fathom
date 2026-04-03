use std::future::pending;
use std::time::Duration;

use fathom_capability_domain::CapabilityDomainSessionContext;
use tokio::sync::{broadcast, mpsc};

use crate::capability_domain::{CapabilityDomainActorHandle, spawn_capability_domain_actor};
use crate::runtime::Runtime;
use crate::session::inspection;
use crate::session::state::{SessionCommand, SessionState};
use fathom_protocol::pb;

use super::kernel::{SessionKernel, SessionSignal, SessionWork};

const AUTO_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30 * 60);

pub(crate) async fn run_session_actor(
    runtime: Runtime,
    state: SessionState,
    command_tx: mpsc::Sender<SessionCommand>,
    mut command_rx: mpsc::Receiver<SessionCommand>,
    events_tx: broadcast::Sender<pb::SessionEvent>,
) {
    let mut kernel = SessionKernel::new(state);
    let registry = runtime.capability_domain_registry();
    let capability_domain_handles = kernel
        .state()
        .engaged_capability_domain_ids
        .iter()
        .filter_map(|capability_domain_id| {
            registry
                .domain_factory(capability_domain_id)
                .map(|domain_factory| {
                    (
                        capability_domain_id.clone(),
                        spawn_capability_domain_actor(
                            capability_domain_id.clone(),
                            domain_factory.create_instance(CapabilityDomainSessionContext {
                                session_id: kernel.state().session_id.clone(),
                            }),
                            command_tx.clone(),
                        ),
                    )
                })
        })
        .collect::<std::collections::HashMap<String, CapabilityDomainActorHandle>>();

    let mut heartbeat_interval = tokio::time::interval(AUTO_HEARTBEAT_INTERVAL);
    heartbeat_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let _ = heartbeat_interval.tick().await;

    loop {
        let foreground_wait_deadline = kernel.next_foreground_wait_deadline();
        tokio::select! {
            command = command_rx.recv() => {
                let Some(command) = command else {
                    break;
                };

                match command {
                    SessionCommand::EnqueueTrigger {
                        trigger,
                        respond_to,
                    } => {
                        let outcome = kernel.apply_signal(
                            &runtime,
                            &events_tx,
                            &capability_domain_handles,
                            SessionSignal::EnqueueTrigger { trigger },
                        );
                        let response = outcome
                            .enqueue_response
                            .expect("enqueue trigger must produce response");
                        let _ = respond_to.send(Ok(response));
                        run_kernel_work(
                            &runtime,
                            &mut kernel,
                            &events_tx,
                            &capability_domain_handles,
                            outcome.work,
                        ).await;
                    }
                    SessionCommand::GetSummary { respond_to } => {
                        let _ = respond_to.send(kernel.state().to_summary());
                    }
                    SessionCommand::ListExecutions { respond_to } => {
                        let mut executions = kernel
                            .state()
                            .executions
                            .values()
                            .cloned()
                            .collect::<Vec<_>>();
                        executions.sort_by(|a, b| a.execution_id.cmp(&b.execution_id));
                        let _ = respond_to.send(executions);
                    }
                    SessionCommand::InspectListExecutions { query, respond_to } => {
                        let _ = respond_to.send(inspection::list_executions(kernel.state(), &query));
                    }
                    SessionCommand::InspectGetExecution {
                        execution_id,
                        respond_to,
                    } => {
                        let _ = respond_to.send(Ok(inspection::get_execution(
                            kernel.state(),
                            &execution_id,
                        )));
                    }
                    SessionCommand::InspectReadExecutionInput {
                        execution_id,
                        offset,
                        limit,
                        respond_to,
                    } => {
                        let _ = respond_to.send(inspection::read_execution_input(
                            kernel.state(),
                            &execution_id,
                            offset,
                            limit,
                        ));
                    }
                    SessionCommand::InspectReadExecutionResult {
                        execution_id,
                        offset,
                        limit,
                        respond_to,
                    } => {
                        let _ = respond_to.send(inspection::read_execution_result(
                            kernel.state(),
                            &execution_id,
                            offset,
                            limit,
                        ));
                    }
                    SessionCommand::CancelExecution {
                        execution_id,
                        respond_to,
                    } => {
                        let response = kernel.cancel_execution(
                            &runtime,
                            &events_tx,
                            &capability_domain_handles,
                            &execution_id,
                        );
                        let _ = respond_to.send(response);
                    }
                    SessionCommand::CapabilityDomainActionCommitted { committed } => {
                        let outcome = kernel.apply_signal(
                            &runtime,
                            &events_tx,
                            &capability_domain_handles,
                            SessionSignal::CapabilityDomainActionCommitted { committed },
                        );
                        run_kernel_work(
                            &runtime,
                            &mut kernel,
                            &events_tx,
                            &capability_domain_handles,
                            outcome.work,
                        ).await;
                    }
                }
            }
            _ = async {
                if let Some(deadline) = foreground_wait_deadline {
                    tokio::time::sleep_until(deadline).await;
                } else {
                    pending::<()>().await;
                }
            } => {
                let outcome = kernel.apply_signal(
                    &runtime,
                    &events_tx,
                    &capability_domain_handles,
                    SessionSignal::ForegroundWaitExpired,
                );
                run_kernel_work(
                    &runtime,
                    &mut kernel,
                    &events_tx,
                    &capability_domain_handles,
                    outcome.work,
                ).await;
            }
            _ = heartbeat_interval.tick() => {
                let outcome = kernel.apply_signal(
                    &runtime,
                    &events_tx,
                    &capability_domain_handles,
                    SessionSignal::HeartbeatTick,
                );
                run_kernel_work(
                    &runtime,
                    &mut kernel,
                    &events_tx,
                    &capability_domain_handles,
                    outcome.work,
                ).await;
            }
        }
    }
}

async fn run_kernel_work(
    runtime: &Runtime,
    kernel: &mut SessionKernel,
    events_tx: &broadcast::Sender<pb::SessionEvent>,
    capability_domain_handles: &std::collections::HashMap<String, CapabilityDomainActorHandle>,
    work: Vec<SessionWork>,
) {
    for item in work {
        kernel
            .run_work(runtime, events_tx, capability_domain_handles, item)
            .await;
    }
}
