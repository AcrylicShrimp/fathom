pub mod harness;
pub mod history;
pub mod memory;
pub mod registry;

pub use harness::{HARNESS_CAPABILITY_DOMAIN_ID, HarnessDomain};
pub use history::{HISTORY_CAPABILITY_DOMAIN_ID, HistoryDomain};
pub use memory::{MEMORY_CAPABILITY_DOMAIN_ID, MemoryDomain};
pub use registry::{
    ACTION_BACKGROUND_KEY, CapabilityDomainRegistry, DomainSummary, ROOM_COMPACT_TOOL_NAME,
    ROOM_PASS_TOOL_NAME, ROOM_POST_MESSAGE_TOOL_NAME, ResolvedAction,
};

use fathom_capability_domain::CapabilityActionResult;
use serde::Deserialize;
use serde_json::Value;

use crate::error::AppError;

pub(super) fn parse_args<T: for<'de> Deserialize<'de>>(
    action_id: &str,
    args: Value,
) -> Result<T, CapabilityActionResult> {
    serde_json::from_value(args)
        .map_err(|error| invalid_args(format!("failed to parse args for `{action_id}`: {error}")))
}

pub(super) fn invalid_args(msg: impl Into<String>) -> CapabilityActionResult {
    CapabilityActionResult::input_error("invalid_args", msg, None, 0)
}

pub(super) fn map_app_error(err: AppError) -> CapabilityActionResult {
    match err {
        AppError::BadRequest(msg) => {
            CapabilityActionResult::input_error("invalid_args", msg, None, 0)
        }
        AppError::NotFound(msg) => CapabilityActionResult::input_error("not_found", msg, None, 0),
        AppError::Forbidden(msg) | AppError::Unauthorized(msg) => {
            CapabilityActionResult::runtime_error("forbidden", msg, None, 0)
        }
        AppError::Conflict {
            message,
            current_gen_id,
        } => {
            let msg = match current_gen_id {
                Some(gen_id) => format!("{message} (current_gen_id={gen_id})"),
                None => message,
            };
            CapabilityActionResult::runtime_error("conflict", msg, None, 0)
        }
        AppError::Internal(msg) => CapabilityActionResult::runtime_error("internal", msg, None, 0),
    }
}
