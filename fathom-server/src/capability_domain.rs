pub mod registry;
pub mod system;

pub use registry::{
    ACTION_BACKGROUND_KEY, CapabilityDomainRegistry, DomainSummary, ROOM_COMPACT_TOOL_NAME,
    ROOM_PASS_TOOL_NAME, ROOM_POST_MESSAGE_TOOL_NAME, ResolvedAction,
};
pub use system::{SYSTEM_CAPABILITY_DOMAIN_ID, SystemDomain};
