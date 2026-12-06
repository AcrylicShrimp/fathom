use std::collections::BTreeMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;

use serde_json::Value;

use crate::{CapabilityActionDefinition, CapabilityActionKey, CapabilityActionResult};

#[derive(Debug, Clone)]
pub struct CapabilityDomainSpec {
    pub id: &'static str,
    pub name: &'static str,
    pub description: &'static str,
    pub schema_version: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapabilityDomainContext {
    pub room_id: String,
    pub actor_id: String,
    /// Lowercase-normalized workspace alias -> configured root path on disk.
    pub workspaces: BTreeMap<String, PathBuf>,
}

pub type ActionFuture<'a> = Pin<Box<dyn Future<Output = CapabilityActionResult> + Send + 'a>>;

pub trait CapabilityDomain: Send + Sync + 'static {
    fn spec(&self) -> CapabilityDomainSpec;

    fn actions(&self) -> Vec<CapabilityActionDefinition>;

    fn execute<'a>(
        &'a self,
        context: CapabilityDomainContext,
        action_key: CapabilityActionKey,
        args: Value,
    ) -> ActionFuture<'a>;
}
