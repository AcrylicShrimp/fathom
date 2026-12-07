use std::sync::OnceLock;

use fathom_capability_domain::{CapabilityActionDefinition, CapabilityActionKey};
use serde_json::json;

pub(crate) const SHELL_RUN_ACTION_KEY: CapabilityActionKey = CapabilityActionKey(0);

pub(crate) fn definition() -> CapabilityActionDefinition {
    static DESCRIPTION: OnceLock<String> = OnceLock::new();
    let description = DESCRIPTION.get_or_init(|| {
        format!(
            "Run one non-interactive shell command in a directory specified by workspace URI (`workspace://<alias>` or `workspace://<alias>/<subpath>`). Optional `timeout_ms` defaults to 120000; pass `0` to disable timeout for long builds or servers. Host runtime: {}.",
            crate::runtime_info::detect_shell_runtime().summary()
        )
    });

    CapabilityActionDefinition {
        key: SHELL_RUN_ACTION_KEY,
        action_name: "run",
        description: description.as_str(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "command": { "type": "string" },
                "path": { "type": "string" },
                "timeout_ms": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "Optional timeout in milliseconds. Defaults to 120000; pass 0 for no timeout."
                },
                "env": {
                    "type": "object",
                    "additionalProperties": { "type": "string" }
                }
            },
            "required": ["command", "path"],
            "additionalProperties": false
        }),
    }
}
