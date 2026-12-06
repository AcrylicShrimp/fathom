mod execute;
mod jina_read_url;
mod validate;

use std::time::Instant;

use fathom_capability_domain::{
    ActionFuture, CapabilityActionDefinition, CapabilityActionKey, CapabilityActionResult,
    CapabilityDomain, CapabilityDomainContext, CapabilityDomainSpec,
};
use serde_json::Value;

pub const JINA_CAPABILITY_DOMAIN_ID: &str = "jina";
pub(crate) const JINA_ACTION_MAX_TIMEOUT_MS: u64 = 30_000;
pub(crate) const JINA_DEFAULT_EXECUTION_TIMEOUT_MS: u64 = 20_000;
pub(crate) const JINA_MAX_CONTENT_BYTES: usize = 100_000;
pub(crate) const JINA_TOKEN_BUDGET_DEFAULT: u64 = 200_000;
pub(crate) const JINA_TOKEN_BUDGET_MAX: u64 = 500_000;
pub use execute::execute_action;

#[derive(Debug, Clone)]
pub struct JinaDomain {
    execution_timeout_ms: u64,
}

impl JinaDomain {
    pub fn new() -> Self {
        Self {
            execution_timeout_ms: JINA_DEFAULT_EXECUTION_TIMEOUT_MS,
        }
    }
}

impl Default for JinaDomain {
    fn default() -> Self {
        Self::new()
    }
}

impl CapabilityDomain for JinaDomain {
    fn spec(&self) -> CapabilityDomainSpec {
        CapabilityDomainSpec {
            id: JINA_CAPABILITY_DOMAIN_ID,
            name: "Jina Reader",
            description: "Web page reader backed by Jina Reader API returning extracted markdown and metadata.",
            schema_version: 2,
        }
    }

    fn actions(&self) -> Vec<CapabilityActionDefinition> {
        vec![jina_read_url::definition()]
    }

    fn execute<'a>(
        &'a self,
        _context: CapabilityDomainContext,
        action_key: CapabilityActionKey,
        args: Value,
    ) -> ActionFuture<'a> {
        Box::pin(async move {
            let Some(action_name) = action_name_for_key(action_key) else {
                return CapabilityActionResult::runtime_error(
                    "unknown_action_key",
                    format!("jina domain does not recognize action key {}", action_key.0),
                    None,
                    0,
                );
            };
            let args_json = match serde_json::to_string(&args) {
                Ok(args_json) => args_json,
                Err(error) => {
                    return CapabilityActionResult::runtime_error(
                        "invalid_submission_args",
                        format!("failed to serialize action arguments: {error}"),
                        None,
                        0,
                    );
                }
            };

            let started_at = Instant::now();
            let mut result = execute_action(
                action_name,
                &args_json,
                &Value::Null,
                self.execution_timeout_ms,
            )
            .await
            .unwrap_or_else(|| {
                CapabilityActionResult::runtime_error(
                    "unknown_action",
                    format!("jina action `{action_name}` is not implemented"),
                    None,
                    0,
                )
            });
            if result.execution_time_ms == 0 {
                result.execution_time_ms =
                    started_at.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
            }
            result
        })
    }
}

fn action_name_for_key(key: CapabilityActionKey) -> Option<&'static str> {
    match key {
        jina_read_url::JINA_READ_URL_ACTION_KEY => Some("read_url"),
        _ => None,
    }
}

#[cfg(test)]
mod factory_tests {
    use std::collections::BTreeMap;

    use fathom_capability_domain::{ActionError, CapabilityDomain, CapabilityDomainContext};
    use serde_json::json;

    use super::{JinaDomain, jina_read_url};

    #[tokio::test]
    async fn jina_domain_validates_url() {
        let domain = JinaDomain::new();
        let res = domain
            .execute(
                CapabilityDomainContext {
                    room_id: "room-test".to_string(),
                    actor_id: "architect".to_string(),
                    workspaces: BTreeMap::new(),
                },
                jina_read_url::JINA_READ_URL_ACTION_KEY,
                json!({ "url": "" }),
            )
            .await;

        assert!(matches!(
            &res.outcome,
            Err(ActionError::InputError(error)) if error.code == "invalid_args"
        ));
    }
}
