use fathom_capability_domain::{CapabilityActionDefinition, CapabilityActionKey};
use serde_json::json;

pub(crate) const FS_REPLACE_ACTION_KEY: CapabilityActionKey = CapabilityActionKey(4);

pub(crate) fn definition() -> CapabilityActionDefinition {
    CapabilityActionDefinition {
        key: FS_REPLACE_ACTION_KEY,
        action_name: "replace",
        description: "Apply literal string replacement to a UTF-8 text file at a workspace URI (`workspace://<alias>/<subpath>`). Defaults `mode` to `\"first\"`; set `mode: \"all\"` to replace every occurrence.",
        input_schema: json!({
            "type": "object",
            "properties": {
                "path": { "type": "string" },
                "old": { "type": "string" },
                "new": { "type": "string" },
                "mode": { "type": "string", "enum": ["first", "all"] },
                "expected_replacements": { "type": "integer", "minimum": 0 }
            },
            "required": ["path", "old", "new"],
            "additionalProperties": false
        }),
    }
}
