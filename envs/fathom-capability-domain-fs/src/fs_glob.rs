use fathom_capability_domain::{CapabilityActionDefinition, CapabilityActionKey};
use serde_json::json;

pub(crate) const FS_GLOB_ACTION_KEY: CapabilityActionKey = CapabilityActionKey(5);

pub(crate) fn definition() -> CapabilityActionDefinition {
    CapabilityActionDefinition {
        key: FS_GLOB_ACTION_KEY,
        action_name: "glob",
        description: "Find paths under a workspace URI (`workspace://<alias>` or `workspace://<alias>/<subpath>`) that match a glob pattern.",
        input_schema: json!({
            "type": "object",
            "properties": {
                "pattern": { "type": "string" },
                "path": { "type": "string" },
                "max_results": { "type": "integer", "minimum": 1 },
                "include_hidden": { "type": "boolean" }
            },
            "required": ["pattern", "path"],
            "additionalProperties": false
        }),
    }
}
