mod action;
mod capability_domain;
mod naming;
mod outcome;

pub use action::{CapabilityActionDefinition, CapabilityActionKey};
pub use capability_domain::{
    ActionFuture, CapabilityDomain, CapabilityDomainContext, CapabilityDomainSpec,
};
pub use naming::{canonical_action_id, parse_action_id};
pub use outcome::{ActionError, ActionFailure, ActionSuccess, CapabilityActionResult};
