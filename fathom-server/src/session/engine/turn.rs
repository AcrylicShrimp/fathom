mod coordinator;
mod invocation;
mod runner;
mod types;

use std::collections::HashMap;

use tokio::sync::broadcast;

use crate::capability_domain::CapabilityDomainActorHandle;
use crate::runtime::Runtime;
use crate::session::state::SessionState;
use fathom_protocol::pb;

use self::coordinator::TurnCoordinator;

pub(super) async fn process_turns(
    runtime: &Runtime,
    state: &mut SessionState,
    events_tx: &broadcast::Sender<pb::SessionEvent>,
    capability_domain_handles: &HashMap<String, CapabilityDomainActorHandle>,
) {
    TurnCoordinator::new(runtime, state, events_tx, capability_domain_handles)
        .process()
        .await;
}
