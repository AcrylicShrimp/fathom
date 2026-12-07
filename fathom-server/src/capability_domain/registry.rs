use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use fathom_capability_domain::{
    CapabilityActionDefinition, CapabilityActionKey, CapabilityDomain, canonical_action_id,
    parse_action_id,
};
use fathom_capability_domain_brave_search::BraveSearchDomain;
use fathom_capability_domain_fs::FilesystemDomain;
use fathom_capability_domain_jina::JinaDomain;
use fathom_capability_domain_shell::ShellDomain;
use serde_json::{Map, Value, json};

use crate::control::ControlPlane;

use super::harness::HarnessDomain;
use super::history::HistoryDomain;
use super::memory::MemoryDomain;

pub const ACTION_BACKGROUND_KEY: &str = "background";
pub const ROOM_COMPACT_TOOL_NAME: &str = "room__compact";
pub const ROOM_PASS_TOOL_NAME: &str = "room__pass";
pub const ROOM_POST_MESSAGE_TOOL_NAME: &str = "room__post_message";

#[derive(Clone)]
pub struct ResolvedAction {
    pub capability_domain_id: String,
    pub domain: Arc<dyn CapabilityDomain>,
    pub action_key: CapabilityActionKey,
}

#[derive(Debug, Clone)]
pub struct DomainSummary {
    pub id: &'static str,
    pub name: &'static str,
    pub description: &'static str,
}

#[derive(Clone)]
pub struct CapabilityDomainRegistry {
    inner: Arc<RegistryInner>,
}

struct RegistryInner {
    domains: BTreeMap<&'static str, Arc<dyn CapabilityDomain>>,
    actions: BTreeMap<String, RegisteredAction>,
}

struct RegisteredAction {
    canonical_action_id: String,
    capability_domain_id: &'static str,
    definition: CapabilityActionDefinition,
}

impl CapabilityDomainRegistry {
    pub fn build_default_registry(control: ControlPlane) -> Self {
        Self::from_domains(vec![
            Arc::new(FilesystemDomain::new()),
            Arc::new(ShellDomain::new()),
            Arc::new(HarnessDomain::new(control.clone())),
            Arc::new(HistoryDomain::new(control.clone())),
            Arc::new(MemoryDomain::new(control)),
            Arc::new(BraveSearchDomain::new()),
            Arc::new(JinaDomain::new()),
        ])
    }

    pub fn from_domains(domains: Vec<Arc<dyn CapabilityDomain>>) -> Self {
        let mut domain_map: BTreeMap<&'static str, Arc<dyn CapabilityDomain>> = BTreeMap::new();
        for domain in domains {
            let id = domain.spec().id;
            let prev = domain_map.insert(id, domain);
            assert!(prev.is_none(), "duplicate domain registration `{id}`");
        }

        let mut actions = BTreeMap::new();
        for domain in domain_map.values() {
            let spec = domain.spec();
            for definition in domain.actions() {
                let canonical = canonical_action_id(spec.id, definition.action_name);
                let prev = actions.insert(
                    canonical.clone(),
                    RegisteredAction {
                        canonical_action_id: canonical,
                        capability_domain_id: spec.id,
                        definition,
                    },
                );
                assert!(
                    prev.is_none(),
                    "duplicate canonical action registration `{}`",
                    spec.id
                );
            }
        }

        Self {
            inner: Arc::new(RegistryInner {
                domains: domain_map,
                actions,
            }),
        }
    }

    pub fn resolve_action(&self, action_id: &str) -> Option<ResolvedAction> {
        let (domain_id, action_name) = parse_action_id(action_id)?;
        let canonical = canonical_action_id(&domain_id, &action_name);
        let entry = self.inner.actions.get(&canonical)?;
        let domain = self.inner.domains.get(entry.capability_domain_id)?.clone();
        Some(ResolvedAction {
            capability_domain_id: entry.capability_domain_id.to_string(),
            domain,
            action_key: entry.definition.key,
        })
    }

    pub fn tool_definitions_for_domains(&self, domain_ids: &BTreeSet<String>) -> Vec<Value> {
        let mut tools = builtin_room_tools();
        for entry in self.inner.actions.values() {
            if domain_ids.contains(entry.capability_domain_id) {
                tools.push(json!({
                    "type": "function",
                    "name": entry.canonical_action_id,
                    "description": entry.definition.description,
                    "parameters": with_background_hint(entry.definition.input_schema.clone()),
                }));
            }
        }
        tools
    }

    pub fn domain_summaries(&self, domain_ids: &BTreeSet<String>) -> Vec<DomainSummary> {
        domain_ids
            .iter()
            .filter_map(|domain_id| {
                let spec = self.inner.domains.get(domain_id.as_str())?.spec();
                Some(DomainSummary {
                    id: spec.id,
                    name: spec.name,
                    description: spec.description,
                })
            })
            .collect()
    }
}

fn builtin_room_tools() -> Vec<Value> {
    vec![
        json!({
            "type": "function",
            "name": ROOM_COMPACT_TOOL_NAME,
            "description": "Compact your older room working history into a rolling summary checkpoint and refresh your baseline context.",
            "parameters": {
                "type": "object",
                "properties": {
                    "focus": {
                        "type": "string",
                        "description": "Optional brief hint on what decisions, artifacts, or open threads to emphasize in the summary."
                    }
                },
                "required": [],
                "additionalProperties": false
            }
        }),
        json!({
            "type": "function",
            "name": ROOM_PASS_TOOL_NAME,
            "description": "Explicitly decline to speak or act on this turn without posting a room message.",
            "parameters": {
                "type": "object",
                "properties": {
                    "reason": {
                        "type": "string",
                        "description": "Optional brief internal note explaining why no reply is needed."
                    }
                },
                "required": [],
                "additionalProperties": false
            }
        }),
        json!({
            "type": "function",
            "name": ROOM_POST_MESSAGE_TOOL_NAME,
            "description": "Post a message to the current room or another room you participate in (optional `room_id`). Mention specific peers naturally with `@actor_id` in `content` when addressing or handing off to them.",
            "parameters": {
                "type": "object",
                "properties": {
                    "content": {
                        "type": "string",
                        "description": "Message text to post to the room."
                    },
                    "in_reply_to": {
                        "type": "string",
                        "description": "Optional message_id this message replies to."
                    },
                    "room_id": {
                        "type": "string",
                        "description": "Optional target room_id. Omit to post to the current room; when targeting another room, you must be a participant of that room."
                    }
                },
                "required": ["content"],
                "additionalProperties": false
            }
        }),
    ]
}

fn with_background_hint(input_schema: Value) -> Value {
    let Value::Object(mut schema) = input_schema else {
        return input_schema;
    };
    let props_val = schema
        .entry("properties".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if let Value::Object(props) = props_val {
        props
            .entry(ACTION_BACKGROUND_KEY.to_string())
            .or_insert_with(|| {
                json!({
                    "type": "boolean",
                    "description": "Optional scheduling hint. Set true to run asynchronously in the background without blocking the current turn."
                })
            });
    }
    Value::Object(schema)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use tempfile::tempdir;

    use super::{
        CapabilityDomainRegistry, ROOM_COMPACT_TOOL_NAME, ROOM_PASS_TOOL_NAME,
        ROOM_POST_MESSAGE_TOOL_NAME,
    };
    use crate::control::ControlPlane;

    #[test]
    fn registry_emits_deterministic_sorted_tools() {
        let dir = tempdir().expect("tempdir");
        let (control, _) =
            ControlPlane::open(&dir.path().join("fathom.db"), "127.0.0.1:0").expect("open control");
        let registry = CapabilityDomainRegistry::build_default_registry(control);

        let tools = registry.tool_definitions_for_domains(&BTreeSet::from([
            "shell".to_string(),
            "filesystem".to_string(),
            "harness".to_string(),
            "history".to_string(),
            "memory".to_string(),
        ]));
        let names = tools
            .iter()
            .filter_map(|t| t.get("name").and_then(|v| v.as_str()))
            .collect::<Vec<_>>();

        assert_eq!(names[0], ROOM_COMPACT_TOOL_NAME);
        assert_eq!(names[1], ROOM_PASS_TOOL_NAME);
        assert_eq!(names[2], ROOM_POST_MESSAGE_TOOL_NAME);
        assert!(names.contains(&"filesystem__read"));
        assert!(names.contains(&"harness__create_schedule"));
        assert!(names.contains(&"harness__update_global_config"));
        assert!(names.contains(&"harness__update_room"));
        assert!(names.contains(&"harness__upsert_managed_agent"));
        assert!(names.contains(&"history__search_messages"));
        assert!(names.contains(&"history__read_events"));
        assert!(names.contains(&"history__list_executions"));
        assert!(names.contains(&"history__get_execution"));
        assert!(names.contains(&"history__read_execution"));
        assert!(names.contains(&"memory__list_stores"));
        assert!(names.contains(&"memory__update_store"));
        assert!(names.contains(&"memory__delete_store"));
        assert!(names.contains(&"memory__list_inbox"));
        assert!(names.contains(&"memory__upsert_curated"));
        assert!(names.contains(&"memory__delete_curated"));
        assert!(names.contains(&"memory__archive_inbox"));
        assert!(names.contains(&"memory__search_archive"));
        assert!(names.contains(&"shell__run"));
        assert!(!names.iter().any(|name| name.starts_with("system__")));
        assert!(!names.contains(&"brave_search__web_search"));

        // Domain tools after built-ins must stay strictly sorted.
        let domain_names = &names[3..];
        let mut sorted = domain_names.to_vec();
        sorted.sort();
        assert_eq!(domain_names, sorted.as_slice());
    }
}
