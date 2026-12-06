mod brave_web_search;
mod execute;

use std::time::Instant;

use fathom_capability_domain::{
    ActionFuture, CapabilityActionDefinition, CapabilityActionKey, CapabilityActionResult,
    CapabilityDomain, CapabilityDomainContext, CapabilityDomainSpec,
};
use serde_json::Value;

pub const BRAVE_SEARCH_CAPABILITY_DOMAIN_ID: &str = "brave_search";
pub(crate) const BRAVE_SEARCH_DEFAULT_COUNT: u8 = 5;
pub(crate) const BRAVE_SEARCH_MAX_COUNT: u8 = 20;
pub(crate) const BRAVE_SEARCH_DEFAULT_SAFESEARCH: &str = "off";
pub(crate) const BRAVE_SEARCH_DEFAULT_TIMEOUT_MS: u64 = 20_000;
pub use execute::execute_action;

#[derive(Debug, Clone)]
pub struct BraveSearchDomain {
    execution_timeout_ms: u64,
}

impl BraveSearchDomain {
    pub fn new() -> Self {
        Self {
            execution_timeout_ms: BRAVE_SEARCH_DEFAULT_TIMEOUT_MS,
        }
    }
}

impl Default for BraveSearchDomain {
    fn default() -> Self {
        Self::new()
    }
}

impl CapabilityDomain for BraveSearchDomain {
    fn spec(&self) -> CapabilityDomainSpec {
        CapabilityDomainSpec {
            id: BRAVE_SEARCH_CAPABILITY_DOMAIN_ID,
            name: "Brave Search",
            description: "Public web search via Brave Search API returning ranked titles, URLs, and snippets.",
            schema_version: 2,
        }
    }

    fn actions(&self) -> Vec<CapabilityActionDefinition> {
        vec![brave_web_search::definition()]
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
                    format!(
                        "brave_search domain does not recognize action key {}",
                        action_key.0
                    ),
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
                    format!("brave_search action `{action_name}` is not implemented"),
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
        brave_web_search::BRAVE_WEB_SEARCH_ACTION_KEY => Some("web_search"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::future::Future;
    use std::pin::pin;
    use std::task::{Context, Poll, Waker};

    use fathom_capability_domain::{ActionError, CapabilityDomain, CapabilityDomainContext};
    use serde_json::json;

    use super::{BraveSearchDomain, brave_web_search};

    #[test]
    fn brave_search_domain_validates_empty_query() {
        let domain = BraveSearchDomain::new();
        let res = block_on(domain.execute(
            CapabilityDomainContext {
                room_id: "room-test".to_string(),
                actor_id: "architect".to_string(),
                workspaces: BTreeMap::new(),
            },
            brave_web_search::BRAVE_WEB_SEARCH_ACTION_KEY,
            json!({ "query": "" }),
        ));

        assert!(matches!(
            &res.outcome,
            Err(ActionError::InputError(error)) if error.code == "invalid_args"
        ));
    }

    fn block_on<F: Future>(future: F) -> F::Output {
        let waker = Waker::noop();
        let mut future = pin!(future);
        let mut context = Context::from_waker(waker);
        loop {
            match future.as_mut().poll(&mut context) {
                Poll::Ready(output) => return output,
                Poll::Pending => std::thread::yield_now(),
            }
        }
    }
}
