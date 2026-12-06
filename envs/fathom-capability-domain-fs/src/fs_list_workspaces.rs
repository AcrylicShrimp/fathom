use fathom_capability_domain::{CapabilityActionDefinition, CapabilityActionKey};
use serde_json::json;

pub(crate) const FS_LIST_WORKSPACES_ACTION_KEY: CapabilityActionKey = CapabilityActionKey(0);

pub(crate) fn definition() -> CapabilityActionDefinition {
    CapabilityActionDefinition {
        key: FS_LIST_WORKSPACES_ACTION_KEY,
        action_name: "list_workspaces",
        description: "List workspace aliases and canonical workspace://<alias> root URIs attached to this room.",
        input_schema: json!({
            "type": "object",
            "properties": {},
            "required": [],
            "additionalProperties": false
        }),
    }
}
