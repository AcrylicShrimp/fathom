mod constants;
mod execute;
pub mod runtime_info;
mod shell_run;

use std::sync::OnceLock;
use std::time::Instant;

use fathom_capability_domain::{
    ActionFuture, CapabilityActionDefinition, CapabilityActionKey, CapabilityActionResult,
    CapabilityDomain, CapabilityDomainContext, CapabilityDomainSpec,
};
use serde_json::Value;

use crate::constants::DEFAULT_EXECUTION_TIMEOUT_MS;

pub const SHELL_CAPABILITY_DOMAIN_ID: &str = "shell";
pub use execute::execute_action;
pub use runtime_info::{ShellRuntimeInfo, detect_shell_runtime};

#[derive(Debug, Clone)]
pub struct ShellDomain {
    default_timeout_ms: u64,
}

impl ShellDomain {
    pub fn new() -> Self {
        Self {
            default_timeout_ms: DEFAULT_EXECUTION_TIMEOUT_MS,
        }
    }

    pub fn with_timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.default_timeout_ms = timeout_ms;
        self
    }
}

impl Default for ShellDomain {
    fn default() -> Self {
        Self::new()
    }
}

impl CapabilityDomain for ShellDomain {
    fn spec(&self) -> CapabilityDomainSpec {
        static DESCRIPTION: OnceLock<String> = OnceLock::new();
        let description = DESCRIPTION.get_or_init(|| {
            format!(
                "Workspace-scoped shell command runner resolving `workspace://<alias>/<subpath>` URIs [host: {}].",
                detect_shell_runtime().summary()
            )
        });

        CapabilityDomainSpec {
            id: SHELL_CAPABILITY_DOMAIN_ID,
            name: "Shell",
            description: description.as_str(),
            schema_version: 4,
        }
    }

    fn actions(&self) -> Vec<CapabilityActionDefinition> {
        vec![shell_run::definition()]
    }

    fn execute<'a>(
        &'a self,
        context: CapabilityDomainContext,
        action_key: CapabilityActionKey,
        args: Value,
    ) -> ActionFuture<'a> {
        Box::pin(async move {
            let Some(action_name) = action_name_for_key(action_key) else {
                return CapabilityActionResult::runtime_error(
                    "unknown_action_key",
                    format!(
                        "shell domain does not recognize action key {}",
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
                &context.workspaces,
                self.default_timeout_ms,
            )
            .await
            .unwrap_or_else(|| {
                CapabilityActionResult::runtime_error(
                    "unknown_action",
                    format!("shell action `{action_name}` is not implemented"),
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
        shell_run::SHELL_RUN_ACTION_KEY => Some("run"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use fathom_capability_domain::{CapabilityDomain, CapabilityDomainContext};
    use serde_json::json;

    use super::{ShellDomain, shell_run};

    #[tokio::test]
    async fn shell_domain_executes_run_action() {
        let cwd = std::env::current_dir().expect("current directory for shell domain");
        let domain = ShellDomain::new();
        let outcome = domain
            .execute(
                CapabilityDomainContext {
                    room_id: "room-test".to_string(),
                    actor_id: "architect".to_string(),
                    workspaces: BTreeMap::from([("repo".to_string(), cwd)]),
                },
                shell_run::SHELL_RUN_ACTION_KEY,
                json!({ "command": "pwd", "path": "workspace://repo" }),
            )
            .await;

        let success = outcome.outcome.expect("shell run succeeds");
        assert!(
            success
                .output
                .contains("cwd: workspace://repo | exit_code: 0")
        );
    }

    #[test]
    fn shell_domain_includes_detected_os_and_shell_in_descriptions() {
        let domain = ShellDomain::new();
        let spec = domain.spec();
        assert!(spec.description.contains("os="));
        assert!(spec.description.contains("shell="));

        let actions = domain.actions();
        assert_eq!(actions.len(), 1);
        assert!(actions[0].description.contains("os="));
        assert!(actions[0].description.contains("shell="));
    }
}
