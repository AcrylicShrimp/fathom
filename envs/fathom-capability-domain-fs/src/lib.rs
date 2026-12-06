mod execute;
mod fs_glob;
mod fs_list;
mod fs_list_workspaces;
mod fs_read;
mod fs_replace;
mod fs_search;
mod fs_write;

use std::time::Instant;

use fathom_capability_domain::{
    ActionFuture, CapabilityActionDefinition, CapabilityActionKey, CapabilityActionResult,
    CapabilityDomain, CapabilityDomainContext, CapabilityDomainSpec,
};
use serde_json::Value;

pub const FILESYSTEM_CAPABILITY_DOMAIN_ID: &str = "filesystem";
pub use execute::execute_action;

#[derive(Debug, Default, Clone, Copy)]
pub struct FilesystemDomain;

impl FilesystemDomain {
    pub fn new() -> Self {
        Self
    }
}

impl CapabilityDomain for FilesystemDomain {
    fn spec(&self) -> CapabilityDomainSpec {
        CapabilityDomainSpec {
            id: FILESYSTEM_CAPABILITY_DOMAIN_ID,
            name: "Filesystem",
            description: "Workspace-scoped filesystem tools resolving `workspace://<alias>/<subpath>` URIs against room workspaces.",
            schema_version: 3,
        }
    }

    fn actions(&self) -> Vec<CapabilityActionDefinition> {
        vec![
            fs_list_workspaces::definition(),
            fs_list::definition(),
            fs_read::definition(),
            fs_write::definition(),
            fs_replace::definition(),
            fs_glob::definition(),
            fs_search::definition(),
        ]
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
                        "filesystem domain does not recognize action key {}",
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
            let mut result = execute_action(action_name, &args_json, &context.workspaces)
                .unwrap_or_else(|| {
                    CapabilityActionResult::runtime_error(
                        "unknown_action",
                        format!("filesystem action `{action_name}` is not implemented"),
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
        fs_list_workspaces::FS_LIST_WORKSPACES_ACTION_KEY => Some("list_workspaces"),
        fs_list::FS_LIST_ACTION_KEY => Some("list"),
        fs_read::FS_READ_ACTION_KEY => Some("read"),
        fs_write::FS_WRITE_ACTION_KEY => Some("write"),
        fs_replace::FS_REPLACE_ACTION_KEY => Some("replace"),
        fs_glob::FS_GLOB_ACTION_KEY => Some("glob"),
        fs_search::FS_SEARCH_ACTION_KEY => Some("search"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::future::Future;
    use std::pin::pin;
    use std::task::{Context, Poll, Waker};

    use fathom_capability_domain::{CapabilityDomain, CapabilityDomainContext};
    use serde_json::json;

    use super::{FilesystemDomain, fs_list, fs_list_workspaces};

    #[test]
    fn filesystem_domain_lists_workspaces_and_entries() {
        let cwd = std::env::current_dir().expect("current directory for filesystem domain");
        let domain = FilesystemDomain::new();
        let ctx = CapabilityDomainContext {
            room_id: "room-test".to_string(),
            actor_id: "architect".to_string(),
            workspaces: BTreeMap::from([("repo".to_string(), cwd)]),
        };

        let workspaces_res = block_on(domain.execute(
            ctx.clone(),
            fs_list_workspaces::FS_LIST_WORKSPACES_ACTION_KEY,
            json!({}),
        ));
        let out = workspaces_res.outcome.expect("list_workspaces succeeds");
        assert!(out.output.contains("workspace://repo"));

        let list_res = block_on(domain.execute(
            ctx,
            fs_list::FS_LIST_ACTION_KEY,
            json!({ "path": "workspace://repo" }),
        ));
        assert!(list_res.outcome.is_ok());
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
