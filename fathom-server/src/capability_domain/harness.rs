use std::collections::BTreeSet;
use std::time::Instant;

use fathom_capability_domain::{
    ActionFuture, CapabilityActionDefinition, CapabilityActionKey, CapabilityActionResult,
    CapabilityDomain, CapabilityDomainContext, CapabilityDomainSpec,
};
use fathom_protocol::{
    ActorId, CommitConfigGenerationRequest, CompactRoomRequest, ConfigGeneration,
    CreateActorRequest, CreateRoomRequest, CreateScheduleRequest, CreateWorkspaceRequest,
    DeleteManagedAgentRequest, ExecutionId, ModelApi, ModelProfile, ModelProvider, PolicyEffect,
    PolicyRule, ProviderCatalog, RollbackConfigRequest, Room, RoomEventKind, RoomId, Schedule,
    ScheduleId, ScheduleSpecKind, UpdateActorRequest, UpdateScheduleRequest,
    UpsertManagedAgentInput, UpsertManagedAgentRequest, WorkspaceId,
};
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};

use super::{invalid_args, map_app_error, parse_args};
use crate::control::ControlPlane;

pub const HARNESS_CAPABILITY_DOMAIN_ID: &str = "harness";

const HARNESS_LIST_SCHEDULES_KEY: CapabilityActionKey = CapabilityActionKey(0);
const HARNESS_CREATE_SCHEDULE_KEY: CapabilityActionKey = CapabilityActionKey(1);
const HARNESS_UPDATE_SCHEDULE_KEY: CapabilityActionKey = CapabilityActionKey(2);
const HARNESS_DELETE_SCHEDULE_KEY: CapabilityActionKey = CapabilityActionKey(3);
const HARNESS_LIST_SCHEDULE_RUNS_KEY: CapabilityActionKey = CapabilityActionKey(4);
const HARNESS_LIST_ROOMS_KEY: CapabilityActionKey = CapabilityActionKey(5);
const HARNESS_GET_ROOM_KEY: CapabilityActionKey = CapabilityActionKey(6);
const HARNESS_CREATE_ROOM_KEY: CapabilityActionKey = CapabilityActionKey(7);
const HARNESS_UPDATE_ROOM_KEY: CapabilityActionKey = CapabilityActionKey(8);
const HARNESS_LIST_WORKSPACES_KEY: CapabilityActionKey = CapabilityActionKey(9);
const HARNESS_CREATE_WORKSPACE_KEY: CapabilityActionKey = CapabilityActionKey(10);
const HARNESS_DELETE_WORKSPACE_KEY: CapabilityActionKey = CapabilityActionKey(11);
const HARNESS_LIST_ACTORS_KEY: CapabilityActionKey = CapabilityActionKey(12);
const HARNESS_CREATE_ACTOR_KEY: CapabilityActionKey = CapabilityActionKey(13);
const HARNESS_UPDATE_ACTOR_KEY: CapabilityActionKey = CapabilityActionKey(14);
const HARNESS_UPSERT_MANAGED_AGENT_KEY: CapabilityActionKey = CapabilityActionKey(15);
const HARNESS_DELETE_MANAGED_AGENT_KEY: CapabilityActionKey = CapabilityActionKey(16);
const HARNESS_GET_CONFIG_KEY: CapabilityActionKey = CapabilityActionKey(17);
const HARNESS_UPDATE_GLOBAL_CONFIG_KEY: CapabilityActionKey = CapabilityActionKey(18);
const HARNESS_ROLLBACK_CONFIG_KEY: CapabilityActionKey = CapabilityActionKey(19);
const HARNESS_CANCEL_EXECUTION_KEY: CapabilityActionKey = CapabilityActionKey(20);
const HARNESS_COMPACT_ROOM_KEY: CapabilityActionKey = CapabilityActionKey(21);
const HARNESS_LIST_MODEL_CATALOG_KEY: CapabilityActionKey = CapabilityActionKey(22);

const DEFAULT_SCHEDULE_RUN_LIMIT: usize = 20;
const MAX_SCHEDULE_RUN_LIMIT: usize = 100;
const RECENT_GENERATION_LIMIT: usize = 10;

pub struct HarnessDomain {
    control: ControlPlane,
    config_mutation_lock: tokio::sync::Mutex<()>,
}

impl HarnessDomain {
    pub fn new(control: ControlPlane) -> Self {
        Self {
            control,
            config_mutation_lock: tokio::sync::Mutex::new(()),
        }
    }
}

impl CapabilityDomain for HarnessDomain {
    fn spec(&self) -> CapabilityDomainSpec {
        CapabilityDomainSpec {
            id: HARNESS_CAPABILITY_DOMAIN_ID,
            name: "Harness",
            description: "Self-management actions for rooms, workspaces, actors, managed agents, durable schedules, immutable config generations, and runtime controls enforced under the calling actor's policy.",
            schema_version: 1,
        }
    }

    fn actions(&self) -> Vec<CapabilityActionDefinition> {
        vec![
            CapabilityActionDefinition {
                key: HARNESS_LIST_SCHEDULES_KEY,
                action_name: "list_schedules",
                description: "List durable schedules (filter by room_id, or omit room_id to list across all rooms).",
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "room_id": { "type": "string" }
                    },
                    "required": [],
                    "additionalProperties": false
                }),
            },
            CapabilityActionDefinition {
                key: HARNESS_CREATE_SCHEDULE_KEY,
                action_name: "create_schedule",
                description: "Create a durable SQLite schedule (`at`, `after`, `interval`, or 5-field `cron`) targeting `(room_id, target_actor_id)`. Defaults room_id/target_actor_id to the current room/actor.",
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "id": { "type": "string" },
                        "room_id": { "type": "string" },
                        "target_actor_id": { "type": "string" },
                        "spec_kind": {
                            "type": "string",
                            "enum": ["at", "after", "interval", "cron"]
                        },
                        "spec_expr": { "type": "string" },
                        "timezone": { "type": "string", "default": "UTC" },
                        "instruction": { "type": "string" },
                        "enabled": { "type": "boolean", "default": true }
                    },
                    "required": ["spec_kind", "spec_expr", "instruction"],
                    "additionalProperties": false
                }),
            },
            CapabilityActionDefinition {
                key: HARNESS_UPDATE_SCHEDULE_KEY,
                action_name: "update_schedule",
                description: "Update an existing schedule's spec, timezone, instruction, or enabled state.",
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "schedule_id": { "type": "string" },
                        "spec_kind": {
                            "type": "string",
                            "enum": ["at", "after", "interval", "cron"]
                        },
                        "spec_expr": { "type": "string" },
                        "timezone": { "type": "string" },
                        "instruction": { "type": "string" },
                        "enabled": { "type": "boolean" }
                    },
                    "required": ["schedule_id"],
                    "additionalProperties": false
                }),
            },
            CapabilityActionDefinition {
                key: HARNESS_DELETE_SCHEDULE_KEY,
                action_name: "delete_schedule",
                description: "Delete a schedule and its run history.",
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "schedule_id": { "type": "string" }
                    },
                    "required": ["schedule_id"],
                    "additionalProperties": false
                }),
            },
            CapabilityActionDefinition {
                key: HARNESS_LIST_SCHEDULE_RUNS_KEY,
                action_name: "list_schedule_runs",
                description: "Inspect recent trigger run audit rows (`responded`, `passed`, `failed`, `skipped`) for a schedule.",
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "schedule_id": { "type": "string" },
                        "limit": { "type": "integer", "minimum": 1, "maximum": 100 }
                    },
                    "required": ["schedule_id"],
                    "additionalProperties": false
                }),
            },
            CapabilityActionDefinition {
                key: HARNESS_LIST_ROOMS_KEY,
                action_name: "list_rooms",
                description: "List all rooms with titles, last_seq, participants, and attached workspace aliases.",
                input_schema: json!({
                    "type": "object",
                    "properties": {},
                    "required": [],
                    "additionalProperties": false
                }),
            },
            CapabilityActionDefinition {
                key: HARNESS_GET_ROOM_KEY,
                action_name: "get_room",
                description: "Inspect a room's metadata, participants, attached workspaces, and last_seq (defaults to current room).",
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "room_id": { "type": "string" }
                    },
                    "required": [],
                    "additionalProperties": false
                }),
            },
            CapabilityActionDefinition {
                key: HARNESS_CREATE_ROOM_KEY,
                action_name: "create_room",
                description: "Create a new room and optionally attach workspaces and initial participants atomically.",
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "id": { "type": "string" },
                        "title": { "type": "string" },
                        "max_concurrent_turns": {
                            "type": ["integer", "null"],
                            "minimum": 1,
                            "description": "Maximum number of managed agents allowed to run wake turns concurrently in this room (1 = strict turn-by-turn; null = unlimited parallel)."
                        },
                        "participant_ids": {
                            "type": "array",
                            "items": { "type": "string" }
                        },
                        "workspaces": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "workspace_id": { "type": "string" },
                                    "alias": { "type": "string" }
                                },
                                "required": ["workspace_id", "alias"],
                                "additionalProperties": false
                            }
                        }
                    },
                    "required": ["title"],
                    "additionalProperties": false
                }),
            },
            CapabilityActionDefinition {
                key: HARNESS_UPDATE_ROOM_KEY,
                action_name: "update_room",
                description: "Atomically update room title, max_concurrent_turns, attach/detach workspaces, and add/remove participants (defaults to current room).",
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "room_id": { "type": "string" },
                        "title": { "type": "string" },
                        "max_concurrent_turns": {
                            "type": ["integer", "null"],
                            "minimum": 1,
                            "description": "Maximum number of managed agents allowed to run wake turns concurrently in this room (1 = strict turn-by-turn; null = unlimited parallel)."
                        },
                        "add_participants": {
                            "type": "array",
                            "items": { "type": "string" }
                        },
                        "remove_participants": {
                            "type": "array",
                            "items": { "type": "string" }
                        },
                        "attach_workspaces": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "workspace_id": { "type": "string" },
                                    "alias": { "type": "string" }
                                },
                                "required": ["workspace_id", "alias"],
                                "additionalProperties": false
                            }
                        },
                        "detach_workspaces": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "workspace_id": { "type": "string" },
                                    "alias": { "type": "string" }
                                },
                                "required": ["workspace_id", "alias"],
                                "additionalProperties": false
                            }
                        }
                    },
                    "required": [],
                    "additionalProperties": false
                }),
            },
            CapabilityActionDefinition {
                key: HARNESS_LIST_WORKSPACES_KEY,
                action_name: "list_workspaces",
                description: "List all registered host workspaces.",
                input_schema: json!({
                    "type": "object",
                    "properties": {},
                    "required": [],
                    "additionalProperties": false
                }),
            },
            CapabilityActionDefinition {
                key: HARNESS_CREATE_WORKSPACE_KEY,
                action_name: "create_workspace",
                description: "Register a host filesystem directory as a reusable workspace.",
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "id": { "type": "string" },
                        "project_id": { "type": "string" },
                        "name": { "type": "string" },
                        "root_path": { "type": "string" }
                    },
                    "required": ["name", "root_path"],
                    "additionalProperties": false
                }),
            },
            CapabilityActionDefinition {
                key: HARNESS_DELETE_WORKSPACE_KEY,
                action_name: "delete_workspace",
                description: "Delete a registered workspace by workspace_id.",
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "workspace_id": { "type": "string" }
                    },
                    "required": ["workspace_id"],
                    "additionalProperties": false
                }),
            },
            CapabilityActionDefinition {
                key: HARNESS_LIST_ACTORS_KEY,
                action_name: "list_actors",
                description: "List all configured actors and attached managed agent profiles in the active config generation.",
                input_schema: json!({
                    "type": "object",
                    "properties": {},
                    "required": [],
                    "additionalProperties": false
                }),
            },
            CapabilityActionDefinition {
                key: HARNESS_CREATE_ACTOR_KEY,
                action_name: "create_actor",
                description: "Create a new actor (and optional managed agent attachment) in a new config generation.",
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "id": { "type": "string" },
                        "display_name": { "type": "string" },
                        "profile": { "type": "string" },
                        "debounce_ms": { "type": "integer", "minimum": 0 },
                        "disabled": { "type": "boolean" },
                        "parent_gen_id": { "type": "integer", "minimum": 1 },
                        "reason": { "type": "string" },
                        "managed_agent": {
                            "type": "object",
                            "properties": {
                                "soul": { "type": "string" },
                                "model_profile_id": {
                                    "type": ["string", "null"],
                                    "description": "Optional model profile ID from global.model_profiles (inspect available profiles via harness__get_config and catalog models/efforts via harness__list_model_catalog); omit or null to use global.default_model_profile_id."
                                },
                                "capability_domains": {
                                    "type": "array",
                                    "items": { "type": "string" }
                                }
                            },
                            "required": [],
                            "additionalProperties": false
                        }
                    },
                    "required": ["id", "display_name"],
                    "additionalProperties": false
                }),
            },
            CapabilityActionDefinition {
                key: HARNESS_UPDATE_ACTOR_KEY,
                action_name: "update_actor",
                description: "Update an actor's display_name, profile, debounce_ms, or disabled status in a new config generation.",
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "actor_id": { "type": "string" },
                        "display_name": { "type": "string" },
                        "profile": { "type": "string" },
                        "debounce_ms": { "type": "integer", "minimum": 0 },
                        "disabled": { "type": "boolean" },
                        "parent_gen_id": { "type": "integer", "minimum": 1 },
                        "reason": { "type": "string" }
                    },
                    "required": ["actor_id"],
                    "additionalProperties": false
                }),
            },
            CapabilityActionDefinition {
                key: HARNESS_UPSERT_MANAGED_AGENT_KEY,
                action_name: "upsert_managed_agent",
                description: "Attach or update a managed agent's soul, model_profile_id (null clears to global default), or capability_domains while preserving omitted fields.",
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "actor_id": { "type": "string" },
                        "soul": { "type": "string" },
                        "model_profile_id": {
                            "type": ["string", "null"],
                            "description": "Optional model profile ID from global.model_profiles (inspect available profiles via harness__get_config and catalog models/efforts via harness__list_model_catalog); omit or null to use global.default_model_profile_id."
                        },
                        "capability_domains": {
                            "type": "array",
                            "items": { "type": "string" }
                        },
                        "parent_gen_id": { "type": "integer", "minimum": 1 },
                        "reason": { "type": "string" }
                    },
                    "required": ["actor_id"],
                    "additionalProperties": false
                }),
            },
            CapabilityActionDefinition {
                key: HARNESS_DELETE_MANAGED_AGENT_KEY,
                action_name: "delete_managed_agent",
                description: "Detach the managed agent configuration from an actor while keeping the actor record.",
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "actor_id": { "type": "string" },
                        "parent_gen_id": { "type": "integer", "minimum": 1 },
                        "reason": { "type": "string" }
                    },
                    "required": ["actor_id"],
                    "additionalProperties": false
                }),
            },
            CapabilityActionDefinition {
                key: HARNESS_GET_CONFIG_KEY,
                action_name: "get_config",
                description: "Inspect a specific config generation (by gen_id) or the active config generation, including global.model_providers, global.model_profiles (provider_id, model, context_window, reasoning_effort), default/router profile IDs, actors, and recent generation history.",
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "gen_id": { "type": "integer", "minimum": 1 }
                    },
                    "required": [],
                    "additionalProperties": false
                }),
            },
            CapabilityActionDefinition {
                key: HARNESS_UPDATE_GLOBAL_CONFIG_KEY,
                action_name: "update_global_config",
                description: "Commit a new config generation patching global instructions, model providers/profiles, router_model_profile_id (null disables routing), policy_rules, max_boot_attempts, or boot_listen_addr.",
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "parent_gen_id": { "type": "integer", "minimum": 1 },
                        "reason": { "type": "string" },
                        "instructions": { "type": "string" },
                        "default_model_profile_id": { "type": "string" },
                        "router_model_profile_id": { "type": ["string", "null"] },
                        "upsert_model_providers": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "id": { "type": "string" },
                                    "api": { "type": "string", "enum": ["open_responses", "gemini"] },
                                    "base_url": { "type": "string" },
                                    "api_key_env": { "type": ["string", "null"] },
                                    "catalog_provider": { "type": ["string", "null"] }
                                },
                                "required": ["id", "base_url"],
                                "additionalProperties": false
                            }
                        },
                        "remove_model_provider_ids": {
                            "type": "array",
                            "items": { "type": "string" }
                        },
                        "upsert_model_profiles": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "id": { "type": "string" },
                                    "provider_id": { "type": "string" },
                                    "model": { "type": "string" },
                                    "temperature": { "type": ["number", "null"] },
                                    "max_tokens": { "type": ["integer", "null"] },
                                    "context_window": { "type": ["integer", "null"] },
                                    "reasoning_effort": { "type": ["string", "null"] }
                                },
                                "required": ["id", "provider_id", "model"],
                                "additionalProperties": false
                            }
                        },
                        "remove_model_profile_ids": {
                            "type": "array",
                            "items": { "type": "string" }
                        },
                        "policy_rules": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "id": { "type": "string" },
                                    "actor_id": { "type": ["string", "null"] },
                                    "action": { "type": "string" },
                                    "resource": { "type": ["string", "null"] },
                                    "effect": { "type": "string", "enum": ["allow", "deny"] }
                                },
                                "required": ["id", "action", "effect"],
                                "additionalProperties": false
                            }
                        },
                        "max_boot_attempts": { "type": "integer", "minimum": 1 },
                        "boot_listen_addr": { "type": "string" }
                    },
                    "required": [],
                    "additionalProperties": false
                }),
            },
            CapabilityActionDefinition {
                key: HARNESS_ROLLBACK_CONFIG_KEY,
                action_name: "rollback_config",
                description: "Create a new config generation restoring payload state from target_gen_id and emitting ConfigRollback in the system room.",
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "target_gen_id": { "type": "integer", "minimum": 1 },
                        "parent_gen_id": { "type": "integer", "minimum": 1 },
                        "reason": { "type": "string" }
                    },
                    "required": ["target_gen_id"],
                    "additionalProperties": false
                }),
            },
            CapabilityActionDefinition {
                key: HARNESS_CANCEL_EXECUTION_KEY,
                action_name: "cancel_execution",
                description: "Cancel a pending or running background execution by execution_id.",
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "execution_id": { "type": "string" }
                    },
                    "required": ["execution_id"],
                    "additionalProperties": false
                }),
            },
            CapabilityActionDefinition {
                key: HARNESS_COMPACT_ROOM_KEY,
                action_name: "compact_room",
                description: "Trigger rolling prompt compaction for managed agents in a room (defaults to current room).",
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "room_id": { "type": "string" },
                        "actor_ids": {
                            "type": "array",
                            "items": { "type": "string" }
                        },
                        "focus": { "type": "string" }
                    },
                    "required": [],
                    "additionalProperties": false
                }),
            },
            CapabilityActionDefinition {
                key: HARNESS_LIST_MODEL_CATALOG_KEY,
                action_name: "list_model_catalog",
                description: "Inspect the server-synced model catalog (models, context windows, max output tokens, and supported reasoning_effort values per provider). Set sync=true to refresh live provider /models and models.dev metadata.",
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "provider_id": { "type": "string" },
                        "sync": { "type": "boolean", "default": false },
                        "force_refresh": { "type": "boolean", "default": false }
                    },
                    "required": [],
                    "additionalProperties": false
                }),
            },
        ]
    }

    fn execute<'a>(
        &'a self,
        context: CapabilityDomainContext,
        action_key: CapabilityActionKey,
        args: Value,
    ) -> ActionFuture<'a> {
        Box::pin(async move {
            let room_id = RoomId::new(context.room_id);
            let actor_id = ActorId::new(context.actor_id);
            let started = Instant::now();

            let outcome = match action_key {
                HARNESS_LIST_SCHEDULES_KEY => self.list_schedules(&actor_id, args),
                HARNESS_CREATE_SCHEDULE_KEY => {
                    self.create_schedule(&room_id, &actor_id, args).await
                }
                HARNESS_UPDATE_SCHEDULE_KEY => self.update_schedule(&actor_id, args).await,
                HARNESS_DELETE_SCHEDULE_KEY => self.delete_schedule(&actor_id, args).await,
                HARNESS_LIST_SCHEDULE_RUNS_KEY => self.list_schedule_runs(&actor_id, args),
                HARNESS_LIST_ROOMS_KEY => self.list_rooms(&actor_id, args),
                HARNESS_GET_ROOM_KEY => self.get_room(&room_id, &actor_id, args),
                HARNESS_CREATE_ROOM_KEY => self.create_room(&actor_id, args).await,
                HARNESS_UPDATE_ROOM_KEY => self.update_room(&room_id, &actor_id, args).await,
                HARNESS_LIST_WORKSPACES_KEY => self.list_workspaces(&actor_id, args),
                HARNESS_CREATE_WORKSPACE_KEY => self.create_workspace(&actor_id, args),
                HARNESS_DELETE_WORKSPACE_KEY => self.delete_workspace(&actor_id, args),
                HARNESS_LIST_ACTORS_KEY => self.list_actors(&actor_id, args),
                HARNESS_CREATE_ACTOR_KEY => self.create_actor(&actor_id, args).await,
                HARNESS_UPDATE_ACTOR_KEY => self.update_actor(&actor_id, args).await,
                HARNESS_UPSERT_MANAGED_AGENT_KEY => {
                    self.upsert_managed_agent(&actor_id, args).await
                }
                HARNESS_DELETE_MANAGED_AGENT_KEY => {
                    self.delete_managed_agent(&actor_id, args).await
                }
                HARNESS_GET_CONFIG_KEY => self.get_config(&actor_id, args),
                HARNESS_UPDATE_GLOBAL_CONFIG_KEY => {
                    self.update_global_config(&actor_id, args).await
                }
                HARNESS_ROLLBACK_CONFIG_KEY => self.rollback_config(&actor_id, args).await,
                HARNESS_CANCEL_EXECUTION_KEY => self.cancel_execution(&actor_id, args).await,
                HARNESS_COMPACT_ROOM_KEY => self.compact_room(&room_id, &actor_id, args),
                HARNESS_LIST_MODEL_CATALOG_KEY => self.list_model_catalog(&actor_id, args).await,
                other => Err(CapabilityActionResult::runtime_error(
                    "unknown_action_key",
                    format!("harness domain does not recognize action key {}", other.0),
                    None,
                    0,
                )),
            };

            let elapsed = started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
            match outcome {
                Ok(output) => CapabilityActionResult::success(output, elapsed),
                Err(mut err) => {
                    err.execution_time_ms = elapsed;
                    err
                }
            }
        })
    }
}

fn deserialize_some<'de, T, D>(deserializer: D) -> Result<Option<T>, D::Error>
where
    T: Deserialize<'de>,
    D: Deserializer<'de>,
{
    Deserialize::deserialize(deserializer).map(Some)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct EmptyArgs {}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ListSchedulesArgs {
    room_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateScheduleArgs {
    id: Option<String>,
    room_id: Option<String>,
    target_actor_id: Option<String>,
    spec_kind: ScheduleSpecKind,
    spec_expr: String,
    timezone: Option<String>,
    instruction: String,
    enabled: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateScheduleArgs {
    schedule_id: String,
    spec_kind: Option<ScheduleSpecKind>,
    spec_expr: Option<String>,
    timezone: Option<String>,
    instruction: Option<String>,
    enabled: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DeleteScheduleArgs {
    schedule_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ListScheduleRunsArgs {
    schedule_id: String,
    limit: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GetRoomArgs {
    room_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkspaceBindingArg {
    workspace_id: String,
    alias: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateRoomArgs {
    id: Option<String>,
    title: String,
    #[serde(default)]
    max_concurrent_turns: Option<u32>,
    #[serde(default)]
    participant_ids: Vec<String>,
    #[serde(default)]
    workspaces: Vec<WorkspaceBindingArg>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateRoomArgs {
    room_id: Option<String>,
    title: Option<String>,
    #[serde(default, deserialize_with = "deserialize_some")]
    max_concurrent_turns: Option<Option<u32>>,
    #[serde(default)]
    add_participants: Vec<String>,
    #[serde(default)]
    remove_participants: Vec<String>,
    #[serde(default)]
    attach_workspaces: Vec<WorkspaceBindingArg>,
    #[serde(default)]
    detach_workspaces: Vec<WorkspaceBindingArg>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateWorkspaceArgs {
    id: Option<String>,
    project_id: Option<String>,
    name: String,
    root_path: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DeleteWorkspaceArgs {
    workspace_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateActorManagedAgentArg {
    #[serde(default)]
    soul: String,
    #[serde(default)]
    model_profile_id: Option<String>,
    #[serde(default)]
    capability_domains: BTreeSet<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateActorArgs {
    id: String,
    display_name: String,
    #[serde(default)]
    profile: String,
    #[serde(default)]
    debounce_ms: u64,
    #[serde(default)]
    disabled: bool,
    parent_gen_id: Option<u64>,
    #[serde(default)]
    reason: String,
    managed_agent: Option<CreateActorManagedAgentArg>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateActorArgs {
    actor_id: String,
    display_name: Option<String>,
    profile: Option<String>,
    debounce_ms: Option<u64>,
    disabled: Option<bool>,
    parent_gen_id: Option<u64>,
    #[serde(default)]
    reason: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct UpsertManagedAgentArgs {
    actor_id: String,
    soul: Option<String>,
    #[serde(default, deserialize_with = "deserialize_some")]
    model_profile_id: Option<Option<String>>,
    capability_domains: Option<BTreeSet<String>>,
    parent_gen_id: Option<u64>,
    #[serde(default)]
    reason: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DeleteManagedAgentArgs {
    actor_id: String,
    parent_gen_id: Option<u64>,
    #[serde(default)]
    reason: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GetConfigArgs {
    gen_id: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ListModelCatalogArgs {
    provider_id: Option<String>,
    #[serde(default)]
    sync: bool,
    #[serde(default)]
    force_refresh: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelProviderArg {
    id: String,
    #[serde(default)]
    api: ModelApi,
    base_url: String,
    #[serde(default)]
    api_key_env: Option<String>,
    #[serde(default)]
    catalog_provider: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelProfileArg {
    id: String,
    provider_id: String,
    model: String,
    #[serde(default)]
    temperature: Option<f32>,
    #[serde(default)]
    max_tokens: Option<u32>,
    #[serde(default)]
    context_window: Option<u32>,
    #[serde(default)]
    reasoning_effort: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PolicyRuleArg {
    id: String,
    #[serde(default)]
    actor_id: Option<String>,
    action: String,
    #[serde(default)]
    resource: Option<String>,
    effect: PolicyEffect,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateGlobalConfigArgs {
    parent_gen_id: Option<u64>,
    #[serde(default)]
    reason: String,
    instructions: Option<String>,
    default_model_profile_id: Option<String>,
    #[serde(default, deserialize_with = "deserialize_some")]
    router_model_profile_id: Option<Option<String>>,
    #[serde(default)]
    upsert_model_providers: Vec<ModelProviderArg>,
    #[serde(default)]
    remove_model_provider_ids: Vec<String>,
    #[serde(default)]
    upsert_model_profiles: Vec<ModelProfileArg>,
    #[serde(default)]
    remove_model_profile_ids: Vec<String>,
    policy_rules: Option<Vec<PolicyRuleArg>>,
    max_boot_attempts: Option<u32>,
    boot_listen_addr: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RollbackConfigArgs {
    target_gen_id: u64,
    parent_gen_id: Option<u64>,
    #[serde(default)]
    reason: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CancelExecutionArgs {
    execution_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CompactRoomArgs {
    room_id: Option<String>,
    #[serde(default)]
    actor_ids: Vec<String>,
    focus: Option<String>,
}

impl HarnessDomain {
    fn list_schedules(
        &self,
        caller: &ActorId,
        args: Value,
    ) -> Result<String, CapabilityActionResult> {
        let args: ListSchedulesArgs = parse_args("harness__list_schedules", args)?;
        let room_filter = args
            .room_id
            .map(|r| parse_non_empty(&r, "room_id"))
            .transpose()?
            .map(RoomId::new);

        let schedules = self
            .control
            .list_schedules(caller, room_filter.as_ref())
            .map_err(map_app_error)?;

        let mut out = format!("schedules ({}):", schedules.len());
        if schedules.is_empty() {
            out.push_str("\n(none)");
            return Ok(out);
        }
        for s in schedules {
            out.push_str(&format!("\n- {}", format_schedule_line(&s)));
        }
        Ok(out)
    }

    async fn create_schedule(
        &self,
        current_room_id: &RoomId,
        caller: &ActorId,
        args: Value,
    ) -> Result<String, CapabilityActionResult> {
        let args: CreateScheduleArgs = parse_args("harness__create_schedule", args)?;
        let id = args
            .id
            .map(|s| parse_non_empty(&s, "id"))
            .transpose()?
            .map(ScheduleId::new);
        let room_id = match args.room_id {
            Some(raw) => RoomId::new(parse_non_empty(&raw, "room_id")?),
            None => current_room_id.clone(),
        };
        let target_actor_id = match args.target_actor_id {
            Some(raw) => ActorId::new(parse_non_empty(&raw, "target_actor_id")?),
            None => caller.clone(),
        };
        let timezone = args
            .timezone
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("UTC")
            .to_string();

        let sched = self
            .control
            .create_schedule(
                caller,
                CreateScheduleRequest {
                    id,
                    room_id,
                    target_actor_id,
                    spec_kind: args.spec_kind,
                    spec_expr: args.spec_expr,
                    timezone,
                    instruction: args.instruction,
                    enabled: args.enabled.unwrap_or(true),
                },
            )
            .await
            .map_err(map_app_error)?;

        Ok(format!(
            "created schedule:\n{}",
            format_schedule_line(&sched)
        ))
    }

    async fn update_schedule(
        &self,
        caller: &ActorId,
        args: Value,
    ) -> Result<String, CapabilityActionResult> {
        let args: UpdateScheduleArgs = parse_args("harness__update_schedule", args)?;
        if args.spec_kind.is_none()
            && args.spec_expr.is_none()
            && args.timezone.is_none()
            && args.instruction.is_none()
            && args.enabled.is_none()
        {
            return Err(invalid_args(
                "harness__update_schedule requires at least one field to update",
            ));
        }
        let schedule_id = ScheduleId::new(parse_non_empty(&args.schedule_id, "schedule_id")?);
        let sched = self
            .control
            .update_schedule(
                caller,
                &schedule_id,
                UpdateScheduleRequest {
                    spec_kind: args.spec_kind,
                    spec_expr: args.spec_expr,
                    timezone: args.timezone,
                    instruction: args.instruction,
                    enabled: args.enabled,
                },
            )
            .await
            .map_err(map_app_error)?;

        Ok(format!(
            "updated schedule:\n{}",
            format_schedule_line(&sched)
        ))
    }

    async fn delete_schedule(
        &self,
        caller: &ActorId,
        args: Value,
    ) -> Result<String, CapabilityActionResult> {
        let args: DeleteScheduleArgs = parse_args("harness__delete_schedule", args)?;
        let schedule_id = ScheduleId::new(parse_non_empty(&args.schedule_id, "schedule_id")?);
        self.control
            .delete_schedule(caller, &schedule_id)
            .await
            .map_err(map_app_error)?;
        Ok(format!("deleted schedule `{schedule_id}`"))
    }

    fn list_schedule_runs(
        &self,
        caller: &ActorId,
        args: Value,
    ) -> Result<String, CapabilityActionResult> {
        let args: ListScheduleRunsArgs = parse_args("harness__list_schedule_runs", args)?;
        let schedule_id = ScheduleId::new(parse_non_empty(&args.schedule_id, "schedule_id")?);
        let limit = match args.limit {
            Some(raw) => usize::try_from(raw)
                .map_err(|_| invalid_args("`harness__list_schedule_runs.limit` is out of range"))?
                .clamp(1, MAX_SCHEDULE_RUN_LIMIT),
            None => DEFAULT_SCHEDULE_RUN_LIMIT,
        };

        let runs = self
            .control
            .list_schedule_runs(caller, &schedule_id)
            .map_err(map_app_error)?;
        let shown: Vec<_> = runs.into_iter().take(limit).collect();

        let mut out = format!("schedule_runs for `{schedule_id}` ({}):", shown.len());
        if shown.is_empty() {
            out.push_str("\n(none)");
            return Ok(out);
        }
        for run in shown {
            out.push_str(&format!(
                "\n- {} | fired_at_ms={} | outcome={} | detail={:?}",
                run.run_id,
                run.fired_at_ms,
                run.outcome.as_str(),
                run.detail
            ));
        }
        Ok(out)
    }

    fn list_rooms(&self, caller: &ActorId, args: Value) -> Result<String, CapabilityActionResult> {
        let _: EmptyArgs = parse_args("harness__list_rooms", args)?;
        let rooms = self.control.list_rooms(caller).map_err(map_app_error)?;
        let mut out = format!("rooms ({}):", rooms.len());
        if rooms.is_empty() {
            out.push_str("\n(none)");
            return Ok(out);
        }
        for room in rooms {
            out.push_str(&format!("\n- {}", format_room_summary(&room)));
        }
        Ok(out)
    }

    fn get_room(
        &self,
        current_room_id: &RoomId,
        caller: &ActorId,
        args: Value,
    ) -> Result<String, CapabilityActionResult> {
        let args: GetRoomArgs = parse_args("harness__get_room", args)?;
        let room_id = match args.room_id {
            Some(raw) => RoomId::new(parse_non_empty(&raw, "room_id")?),
            None => current_room_id.clone(),
        };
        let room = self
            .control
            .get_room(caller, &room_id)
            .map_err(map_app_error)?;
        Ok(format_room_detail(&room))
    }

    async fn create_room(
        &self,
        caller: &ActorId,
        args: Value,
    ) -> Result<String, CapabilityActionResult> {
        let args: CreateRoomArgs = parse_args("harness__create_room", args)?;
        let id = args
            .id
            .map(|s| parse_non_empty(&s, "id"))
            .transpose()?
            .map(RoomId::new);
        let mut events = Vec::new();
        for ws in args.workspaces {
            let workspace_id = WorkspaceId::new(parse_non_empty(&ws.workspace_id, "workspace_id")?);
            let alias = parse_non_empty(&ws.alias, "alias")?;
            events.push(RoomEventKind::WorkspaceAttached {
                workspace_id,
                alias,
            });
        }
        for actor in args.participant_ids {
            events.push(RoomEventKind::ParticipantAdded {
                target_actor_id: ActorId::new(parse_non_empty(&actor, "participant_ids[]")?),
            });
        }

        if args.max_concurrent_turns == Some(0) {
            return Err(invalid_args("`max_concurrent_turns` must be >= 1 or null"));
        }

        let room = self
            .control
            .create_room(
                caller,
                CreateRoomRequest {
                    id,
                    title: args.title,
                    max_concurrent_turns: args.max_concurrent_turns,
                },
            )
            .map_err(map_app_error)?;

        if !events.is_empty() {
            self.control
                .append_room_events(caller, &room.id, events)
                .await
                .map_err(map_app_error)?;
        }

        let final_room = self
            .control
            .get_room(caller, &room.id)
            .map_err(map_app_error)?;
        Ok(format!(
            "created room:\n{}",
            format_room_detail(&final_room)
        ))
    }

    async fn update_room(
        &self,
        current_room_id: &RoomId,
        caller: &ActorId,
        args: Value,
    ) -> Result<String, CapabilityActionResult> {
        let args: UpdateRoomArgs = parse_args("harness__update_room", args)?;
        let room_id = match args.room_id {
            Some(raw) => RoomId::new(parse_non_empty(&raw, "room_id")?),
            None => current_room_id.clone(),
        };

        let mut events = Vec::new();
        if args.title.is_some() || args.max_concurrent_turns.is_some() {
            if args.max_concurrent_turns == Some(Some(0)) {
                return Err(invalid_args("`max_concurrent_turns` must be >= 1 or null"));
            }
            let current = self
                .control
                .get_room(caller, &room_id)
                .map_err(map_app_error)?;
            let title = args.title.unwrap_or(current.title);
            let max_concurrent_turns = args
                .max_concurrent_turns
                .unwrap_or(current.max_concurrent_turns);
            events.push(RoomEventKind::RoomMetadataUpdated {
                title,
                max_concurrent_turns,
            });
        }
        for ws in args.detach_workspaces {
            events.push(RoomEventKind::WorkspaceDetached {
                workspace_id: WorkspaceId::new(parse_non_empty(&ws.workspace_id, "workspace_id")?),
                alias: parse_non_empty(&ws.alias, "alias")?,
            });
        }
        for ws in args.attach_workspaces {
            events.push(RoomEventKind::WorkspaceAttached {
                workspace_id: WorkspaceId::new(parse_non_empty(&ws.workspace_id, "workspace_id")?),
                alias: parse_non_empty(&ws.alias, "alias")?,
            });
        }
        for actor in args.add_participants {
            events.push(RoomEventKind::ParticipantAdded {
                target_actor_id: ActorId::new(parse_non_empty(&actor, "add_participants[]")?),
            });
        }
        for actor in args.remove_participants {
            events.push(RoomEventKind::ParticipantRemoved {
                target_actor_id: ActorId::new(parse_non_empty(&actor, "remove_participants[]")?),
            });
        }

        if events.is_empty() {
            return Err(invalid_args(
                "harness__update_room requires at least one mutation field",
            ));
        }

        let committed = self
            .control
            .append_room_events(caller, &room_id, events)
            .await
            .map_err(map_app_error)?;
        let room = self
            .control
            .get_room(caller, &room_id)
            .map_err(map_app_error)?;
        Ok(format!(
            "updated room (appended {} event(s)):\n{}",
            committed.len(),
            format_room_detail(&room)
        ))
    }

    fn list_workspaces(
        &self,
        caller: &ActorId,
        args: Value,
    ) -> Result<String, CapabilityActionResult> {
        let _: EmptyArgs = parse_args("harness__list_workspaces", args)?;
        let workspaces = self
            .control
            .list_workspaces(caller)
            .map_err(map_app_error)?;
        let mut out = format!("workspaces ({}):", workspaces.len());
        if workspaces.is_empty() {
            out.push_str("\n(none)");
            return Ok(out);
        }
        for ws in workspaces {
            out.push_str(&format!(
                "\n- {} | name={:?} | root_path={:?} | project_id={:?}",
                ws.id,
                ws.name,
                ws.root_path,
                ws.project_id.as_ref().map(|p| p.as_str())
            ));
        }
        Ok(out)
    }

    fn create_workspace(
        &self,
        caller: &ActorId,
        args: Value,
    ) -> Result<String, CapabilityActionResult> {
        let args: CreateWorkspaceArgs = parse_args("harness__create_workspace", args)?;
        let id = args
            .id
            .map(|s| parse_non_empty(&s, "id"))
            .transpose()?
            .map(WorkspaceId::new);
        let project_id = args
            .project_id
            .map(|s| parse_non_empty(&s, "project_id"))
            .transpose()?
            .map(fathom_protocol::ProjectId::new);

        let ws = self
            .control
            .create_workspace(
                caller,
                CreateWorkspaceRequest {
                    id,
                    project_id,
                    name: args.name,
                    root_path: args.root_path,
                },
            )
            .map_err(map_app_error)?;
        Ok(format!(
            "created workspace {} | name={:?} | root_path={:?}",
            ws.id, ws.name, ws.root_path
        ))
    }

    fn delete_workspace(
        &self,
        caller: &ActorId,
        args: Value,
    ) -> Result<String, CapabilityActionResult> {
        let args: DeleteWorkspaceArgs = parse_args("harness__delete_workspace", args)?;
        let workspace_id = WorkspaceId::new(parse_non_empty(&args.workspace_id, "workspace_id")?);
        self.control
            .delete_workspace(caller, &workspace_id)
            .map_err(map_app_error)?;
        Ok(format!("deleted workspace `{workspace_id}`"))
    }

    fn list_actors(&self, caller: &ActorId, args: Value) -> Result<String, CapabilityActionResult> {
        let _: EmptyArgs = parse_args("harness__list_actors", args)?;
        let resp = self.control.list_actors(caller).map_err(map_app_error)?;
        let mut out = format!(
            "actors (gen_id={}, count={}):",
            resp.gen_id,
            resp.actors.len()
        );
        if resp.actors.is_empty() {
            out.push_str("\n(none)");
            return Ok(out);
        }
        for rec in resp.actors {
            let agent_note = match &rec.managed_agent {
                Some(agent) => format!(
                    " | managed(profile={:?}, domains={:?})",
                    agent.model_profile_id.as_deref().unwrap_or("<default>"),
                    agent.capability_domains
                ),
                None => " | external".to_string(),
            };
            out.push_str(&format!(
                "\n- {} | display_name={:?} | disabled={} | debounce_ms={} | profile={:?}{}",
                rec.actor.id,
                rec.actor.display_name,
                rec.actor.disabled,
                rec.actor.debounce_ms,
                rec.actor.profile,
                agent_note
            ));
        }
        Ok(out)
    }

    async fn create_actor(
        &self,
        caller: &ActorId,
        args: Value,
    ) -> Result<String, CapabilityActionResult> {
        let args: CreateActorArgs = parse_args("harness__create_actor", args)?;
        let id = ActorId::new(parse_non_empty(&args.id, "id")?);
        let managed_agent = args.managed_agent.map(|ma| UpsertManagedAgentInput {
            soul: ma.soul,
            model_profile_id: ma
                .model_profile_id
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
            capability_domains: ma.capability_domains,
        });

        let _guard = self.config_mutation_lock.lock().await;
        let parent_gen_id = args
            .parent_gen_id
            .unwrap_or_else(|| self.control.snapshot().gen_id);

        let (rec, gen_rec) = self
            .control
            .create_actor(
                caller,
                CreateActorRequest {
                    parent_gen_id,
                    reason: args.reason,
                    id,
                    display_name: args.display_name,
                    profile: args.profile,
                    debounce_ms: args.debounce_ms,
                    disabled: args.disabled,
                    managed_agent,
                },
            )
            .map_err(map_app_error)?;

        Ok(format!(
            "created actor `{}` (gen_id={}, managed={})",
            rec.actor.id,
            gen_rec.gen_id,
            rec.managed_agent.is_some()
        ))
    }

    async fn update_actor(
        &self,
        caller: &ActorId,
        args: Value,
    ) -> Result<String, CapabilityActionResult> {
        let args: UpdateActorArgs = parse_args("harness__update_actor", args)?;
        if args.display_name.is_none()
            && args.profile.is_none()
            && args.debounce_ms.is_none()
            && args.disabled.is_none()
        {
            return Err(invalid_args(
                "harness__update_actor requires at least one of display_name, profile, debounce_ms, disabled",
            ));
        }
        let target_id = ActorId::new(parse_non_empty(&args.actor_id, "actor_id")?);

        let _guard = self.config_mutation_lock.lock().await;
        let parent_gen_id = args
            .parent_gen_id
            .unwrap_or_else(|| self.control.snapshot().gen_id);

        let (rec, gen_rec) = self
            .control
            .update_actor(
                caller,
                &target_id,
                UpdateActorRequest {
                    parent_gen_id,
                    reason: args.reason,
                    display_name: args.display_name,
                    profile: args.profile,
                    debounce_ms: args.debounce_ms,
                    disabled: args.disabled,
                },
            )
            .map_err(map_app_error)?;

        Ok(format!(
            "updated actor `{}` (gen_id={}, display_name={:?}, disabled={}, debounce_ms={})",
            rec.actor.id,
            gen_rec.gen_id,
            rec.actor.display_name,
            rec.actor.disabled,
            rec.actor.debounce_ms
        ))
    }

    async fn upsert_managed_agent(
        &self,
        caller: &ActorId,
        args: Value,
    ) -> Result<String, CapabilityActionResult> {
        let args: UpsertManagedAgentArgs = parse_args("harness__upsert_managed_agent", args)?;
        let target_id = ActorId::new(parse_non_empty(&args.actor_id, "actor_id")?);

        let _guard = self.config_mutation_lock.lock().await;
        let snapshot = self.control.snapshot();
        let parent_gen_id = args.parent_gen_id.unwrap_or(snapshot.gen_id);
        let existing = snapshot.payload.managed_agents.get(&target_id);

        let soul = args
            .soul
            .or_else(|| existing.map(|m| m.soul.clone()))
            .unwrap_or_default();
        let model_profile_id = match args.model_profile_id {
            Some(opt) => opt.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()),
            None => existing.and_then(|m| m.model_profile_id.clone()),
        };
        let capability_domains = args
            .capability_domains
            .or_else(|| existing.map(|m| m.capability_domains.clone()))
            .unwrap_or_default();

        let (rec, gen_rec) = self
            .control
            .upsert_managed_agent(
                caller,
                &target_id,
                UpsertManagedAgentRequest {
                    parent_gen_id,
                    reason: args.reason,
                    soul,
                    model_profile_id,
                    capability_domains,
                },
            )
            .map_err(map_app_error)?;

        let agent = rec.managed_agent.as_ref();
        Ok(format!(
            "upserted managed agent `{}` (gen_id={}, model_profile_id={:?}, capability_domains={:?})",
            rec.actor.id,
            gen_rec.gen_id,
            agent.and_then(|a| a.model_profile_id.as_deref()),
            agent.map(|a| &a.capability_domains)
        ))
    }

    async fn delete_managed_agent(
        &self,
        caller: &ActorId,
        args: Value,
    ) -> Result<String, CapabilityActionResult> {
        let args: DeleteManagedAgentArgs = parse_args("harness__delete_managed_agent", args)?;
        let target_id = ActorId::new(parse_non_empty(&args.actor_id, "actor_id")?);

        let _guard = self.config_mutation_lock.lock().await;
        let parent_gen_id = args
            .parent_gen_id
            .unwrap_or_else(|| self.control.snapshot().gen_id);

        let (rec, gen_rec) = self
            .control
            .delete_managed_agent(
                caller,
                &target_id,
                DeleteManagedAgentRequest {
                    parent_gen_id,
                    reason: args.reason,
                },
            )
            .map_err(map_app_error)?;
        Ok(format!(
            "detached managed agent from `{}` (gen_id={})",
            rec.actor.id, gen_rec.gen_id
        ))
    }

    fn get_config(&self, caller: &ActorId, args: Value) -> Result<String, CapabilityActionResult> {
        let args: GetConfigArgs = parse_args("harness__get_config", args)?;
        if let Some(gen_id) = args.gen_id {
            let generation = self
                .control
                .get_config_generation(caller, gen_id)
                .map_err(map_app_error)?;
            return Ok(format_generation_detail(&generation, None));
        }

        let active = self
            .control
            .export_active_config(caller)
            .map_err(map_app_error)?;
        let list = self
            .control
            .list_config_generations(caller)
            .map_err(map_app_error)?;
        Ok(format_generation_detail(&active, Some(&list.generations)))
    }

    async fn update_global_config(
        &self,
        caller: &ActorId,
        args: Value,
    ) -> Result<String, CapabilityActionResult> {
        let args: UpdateGlobalConfigArgs = parse_args("harness__update_global_config", args)?;
        if args.instructions.is_none()
            && args.default_model_profile_id.is_none()
            && args.router_model_profile_id.is_none()
            && args.upsert_model_providers.is_empty()
            && args.remove_model_provider_ids.is_empty()
            && args.upsert_model_profiles.is_empty()
            && args.remove_model_profile_ids.is_empty()
            && args.policy_rules.is_none()
            && args.max_boot_attempts.is_none()
            && args.boot_listen_addr.is_none()
        {
            return Err(invalid_args(
                "harness__update_global_config requires at least one field to update",
            ));
        }

        let _guard = self.config_mutation_lock.lock().await;
        let snapshot = self.control.snapshot();
        let parent_gen_id = args.parent_gen_id.unwrap_or(snapshot.gen_id);
        let mut payload = snapshot.payload.clone();

        if let Some(instructions) = args.instructions {
            payload.global.instructions = instructions;
        }
        if let Some(default_id) = args.default_model_profile_id {
            payload.global.default_model_profile_id = default_id.trim().to_string();
        }
        if let Some(router_opt) = args.router_model_profile_id {
            payload.global.router_model_profile_id = router_opt
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
        }
        for provider in args.upsert_model_providers {
            let id = parse_non_empty(&provider.id, "upsert_model_providers[].id")?;
            payload.global.model_providers.insert(
                id.clone(),
                ModelProvider {
                    id,
                    api: provider.api,
                    base_url: provider.base_url.trim().to_string(),
                    api_key_env: provider
                        .api_key_env
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty()),
                    catalog_provider: provider
                        .catalog_provider
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty()),
                },
            );
        }
        for remove_id in args.remove_model_provider_ids {
            let key = parse_non_empty(&remove_id, "remove_model_provider_ids[]")?;
            payload.global.model_providers.remove(&key);
        }
        for profile in args.upsert_model_profiles {
            let id = parse_non_empty(&profile.id, "upsert_model_profiles[].id")?;
            let provider_id =
                parse_non_empty(&profile.provider_id, "upsert_model_profiles[].provider_id")?;
            payload.global.model_profiles.insert(
                id.clone(),
                ModelProfile {
                    id,
                    provider_id,
                    model: profile.model.trim().to_string(),
                    temperature: profile.temperature,
                    max_tokens: profile.max_tokens,
                    context_window: profile.context_window,
                    reasoning_effort: profile
                        .reasoning_effort
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty()),
                },
            );
        }
        for remove_id in args.remove_model_profile_ids {
            let key = parse_non_empty(&remove_id, "remove_model_profile_ids[]")?;
            payload.global.model_profiles.remove(&key);
        }
        if let Some(rules) = args.policy_rules {
            let mut converted = Vec::with_capacity(rules.len());
            for rule in rules {
                let id = parse_non_empty(&rule.id, "policy_rules[].id")?;
                let action = parse_non_empty(&rule.action, "policy_rules[].action")?;
                let actor_id = rule
                    .actor_id
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .map(ActorId::new);
                let resource = rule
                    .resource
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                converted.push(PolicyRule {
                    id,
                    actor_id,
                    action,
                    resource,
                    effect: rule.effect,
                });
            }
            payload.global.policy_rules = converted;
        }
        if let Some(attempts) = args.max_boot_attempts {
            payload.global.max_boot_attempts = attempts;
        }
        if let Some(addr) = args.boot_listen_addr {
            payload.boot.listen_addr = addr.trim().to_string();
        }

        let reason = if args.reason.trim().is_empty() {
            format!("update global config by `{caller}`")
        } else {
            args.reason.trim().to_string()
        };

        let resp = self
            .control
            .commit_config_generation(
                caller,
                CommitConfigGenerationRequest {
                    parent_gen_id,
                    reason,
                    payload,
                },
            )
            .map_err(map_app_error)?;

        Ok(format!(
            "committed config generation gen_id={} (parent_gen_id={}, status={}, requires_restart={})",
            resp.generation.gen_id,
            resp.generation.parent_gen_id,
            resp.generation.status.as_str(),
            resp.requires_restart
        ))
    }

    async fn rollback_config(
        &self,
        caller: &ActorId,
        args: Value,
    ) -> Result<String, CapabilityActionResult> {
        let args: RollbackConfigArgs = parse_args("harness__rollback_config", args)?;
        let _guard = self.config_mutation_lock.lock().await;
        let parent_gen_id = args
            .parent_gen_id
            .unwrap_or_else(|| self.control.snapshot().gen_id);
        let reason = if args.reason.trim().is_empty() {
            format!("rollback to gen_id={} by `{caller}`", args.target_gen_id)
        } else {
            args.reason.trim().to_string()
        };

        let resp = self
            .control
            .rollback_config(
                caller,
                RollbackConfigRequest {
                    parent_gen_id,
                    target_gen_id: args.target_gen_id,
                    reason,
                },
            )
            .await
            .map_err(map_app_error)?;

        Ok(format!(
            "rolled back to target_gen_id={}: new gen_id={} (status={}, requires_restart={})",
            args.target_gen_id,
            resp.generation.gen_id,
            resp.generation.status.as_str(),
            resp.requires_restart
        ))
    }

    async fn cancel_execution(
        &self,
        caller: &ActorId,
        args: Value,
    ) -> Result<String, CapabilityActionResult> {
        let args: CancelExecutionArgs = parse_args("harness__cancel_execution", args)?;
        let exec_id = ExecutionId::new(parse_non_empty(&args.execution_id, "execution_id")?);
        let resp = self
            .control
            .cancel_execution(caller, &exec_id)
            .await
            .map_err(map_app_error)?;
        Ok(format!(
            "execution `{}` canceled={} status={}",
            resp.execution.id,
            resp.canceled,
            resp.execution.status.as_str()
        ))
    }

    fn compact_room(
        &self,
        current_room_id: &RoomId,
        caller: &ActorId,
        args: Value,
    ) -> Result<String, CapabilityActionResult> {
        let args: CompactRoomArgs = parse_args("harness__compact_room", args)?;
        let room_id = match args.room_id {
            Some(raw) => RoomId::new(parse_non_empty(&raw, "room_id")?),
            None => current_room_id.clone(),
        };
        let mut actor_ids = Vec::with_capacity(args.actor_ids.len());
        for raw in args.actor_ids {
            actor_ids.push(ActorId::new(parse_non_empty(&raw, "actor_ids[]")?));
        }

        let resp = self
            .control
            .compact_room(
                caller,
                &room_id,
                CompactRoomRequest {
                    actor_ids,
                    focus: args.focus,
                },
            )
            .map_err(map_app_error)?;
        let targets: Vec<&str> = resp.targeted_actors.iter().map(ActorId::as_str).collect();
        Ok(format!(
            "compaction scheduled in room `{}` for {} actor(s): {:?}",
            resp.room_id,
            targets.len(),
            targets
        ))
    }

    async fn list_model_catalog(
        &self,
        caller: &ActorId,
        args: Value,
    ) -> Result<String, CapabilityActionResult> {
        let args: ListModelCatalogArgs = parse_args("harness__list_model_catalog", args)?;
        let filter_pid = args
            .provider_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let snapshot = self.control.snapshot();
        let active_provider_ids: Vec<String> = match filter_pid {
            Some(pid) => vec![pid.to_string()],
            None => snapshot
                .payload
                .global
                .model_providers
                .keys()
                .cloned()
                .collect(),
        };

        let mut catalogs = std::collections::BTreeMap::<String, ProviderCatalog>::new();
        if args.sync {
            for pid in &active_provider_ids {
                let synced = self
                    .control
                    .sync_provider_catalog(caller, pid, args.force_refresh)
                    .await
                    .map_err(map_app_error)?;
                catalogs.insert(pid.clone(), synced.catalog);
            }
        } else {
            let mut listed = self
                .control
                .list_model_catalog(caller)
                .map_err(map_app_error)?
                .providers;
            if let Some(pid) = filter_pid {
                if !snapshot.payload.global.model_providers.contains_key(pid) {
                    return Err(map_app_error(crate::error::AppError::NotFound(format!(
                        "model provider `{pid}` does not exist in active config"
                    ))));
                }
                listed.retain(|k, _| k == pid);
            }
            catalogs = listed;
        }

        if active_provider_ids.is_empty() {
            return Ok("(no model providers configured)".to_string());
        }

        let mut sections = Vec::new();
        for pid in active_provider_ids {
            match catalogs.get(&pid) {
                Some(cat) => {
                    let mut lines = vec![format!(
                        "provider `{}` (synced_at_unix_ms={}, models={}):",
                        cat.provider_id,
                        cat.synced_at_unix_ms,
                        cat.models.len()
                    )];
                    if !cat.warnings.is_empty() {
                        lines.push(format!("  warnings: {:?}", cat.warnings));
                    }
                    if cat.models.is_empty() {
                        lines.push("  (no models returned)".to_string());
                    } else {
                        for m in &cat.models {
                            lines.push(format!(
                                "  - {} | ctx={:?} | max_out={:?} | efforts={:?} | tool_call={} | source={:?}",
                                m.id,
                                m.context_window,
                                m.max_output_tokens,
                                m.reasoning_efforts,
                                m.tool_call,
                                m.source
                            ));
                        }
                    }
                    sections.push(lines.join("\n"));
                }
                None => {
                    sections.push(format!(
                        "provider `{pid}`: (not synced yet — call harness__list_model_catalog with sync=true)"
                    ));
                }
            }
        }
        Ok(sections.join("\n\n"))
    }
}

fn parse_non_empty(raw: &str, field: &str) -> Result<String, CapabilityActionResult> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(invalid_args(format!("`{field}` must not be empty")));
    }
    Ok(trimmed.to_string())
}

fn format_schedule_line(s: &Schedule) -> String {
    format!(
        "{} | room={} | target={} | spec={}:{} ({}) | enabled={} | next_run_ms={:?} | last_run_ms={:?} | instruction={:?}",
        s.id,
        s.room_id,
        s.target_actor_id,
        s.spec_kind.as_str(),
        s.spec_expr,
        s.timezone,
        s.enabled,
        s.next_run_ms,
        s.last_run_ms,
        s.instruction
    )
}

fn format_max_concurrent_turns(value: Option<u32>) -> String {
    value.map_or_else(|| "unlimited".to_string(), |n| n.to_string())
}

fn format_room_summary(room: &Room) -> String {
    let participants: Vec<&str> = room.participants.iter().map(ActorId::as_str).collect();
    let workspaces: Vec<String> = room
        .workspaces
        .iter()
        .map(|(alias, ws)| format!("{alias}:{}", ws.workspace_id))
        .collect();
    format!(
        "{} | title={:?} | max_concurrent_turns={} | last_seq={} | participants={:?} | workspaces={:?}",
        room.id,
        room.title,
        format_max_concurrent_turns(room.max_concurrent_turns),
        room.last_seq,
        participants,
        workspaces
    )
}

fn format_room_detail(room: &Room) -> String {
    let participants: Vec<&str> = room.participants.iter().map(ActorId::as_str).collect();
    let workspaces: Vec<String> = room
        .workspaces
        .iter()
        .map(|(alias, ws)| {
            format!(
                "{alias} (workspace_id={}, attached_seq={})",
                ws.workspace_id, ws.attached_seq
            )
        })
        .collect();
    format!(
        "room_id: {}\ntitle: {:?}\nmax_concurrent_turns: {}\nlast_seq: {}\nparticipants: {:?}\nworkspaces: {:?}",
        room.id,
        room.title,
        format_max_concurrent_turns(room.max_concurrent_turns),
        room.last_seq,
        participants,
        workspaces
    )
}

fn format_generation_detail(
    generation: &ConfigGeneration,
    all_generations: Option<&[ConfigGeneration]>,
) -> String {
    let global_json =
        serde_json::to_string_pretty(&generation.payload.global).unwrap_or_else(|_| "{}".into());
    let actor_lines: Vec<String> = generation
        .payload
        .actors
        .values()
        .map(|actor| {
            let managed = generation.payload.managed_agents.contains_key(&actor.id);
            format!(
                "{} (managed={}, disabled={})",
                actor.id, managed, actor.disabled
            )
        })
        .collect();

    let mut out = format!(
        "gen_id: {}\nparent_gen_id: {}\nstatus: {}\nauthor: {}\nreason: {:?}\nboot.listen_addr: {}\nactors ({}): {:?}\nglobal:\n{}",
        generation.gen_id,
        generation.parent_gen_id,
        generation.status.as_str(),
        generation.author_actor_id,
        generation.reason,
        generation.payload.boot.listen_addr,
        actor_lines.len(),
        actor_lines,
        global_json
    );

    if let Some(history) = all_generations {
        let mut recent: Vec<&ConfigGeneration> = history.iter().collect();
        recent.sort_by_key(|a| std::cmp::Reverse(a.gen_id));
        out.push_str("\nrecent_generations:");
        for g in recent.into_iter().take(RECENT_GENERATION_LIMIT) {
            out.push_str(&format!(
                "\n- gen_id={} | parent={} | status={} | author={} | reason={:?}",
                g.gen_id,
                g.parent_gen_id,
                g.status.as_str(),
                g.author_actor_id,
                g.reason
            ));
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use fathom_capability_domain::{ActionError, CapabilityDomain, CapabilityDomainContext};
    use fathom_protocol::{
        ActorId, CommitConfigGenerationRequest, CreateActorRequest, PolicyEffect, PolicyRule,
        SYSTEM_ROOM_ID, UpsertManagedAgentInput,
    };
    use serde_json::json;
    use tempfile::tempdir;

    use super::{
        HARNESS_CREATE_ACTOR_KEY, HARNESS_CREATE_ROOM_KEY, HARNESS_LIST_MODEL_CATALOG_KEY,
        HARNESS_UPDATE_GLOBAL_CONFIG_KEY, HARNESS_UPDATE_ROOM_KEY,
        HARNESS_UPSERT_MANAGED_AGENT_KEY, HarnessDomain,
    };
    use crate::control::ControlPlane;
    use axum::Router;
    use axum::http::StatusCode;
    use axum::routing::get;
    use fathom_protocol::{ModelApi, ModelProvider};
    use tokio::net::TcpListener;

    fn ctx(actor_id: &str) -> CapabilityDomainContext {
        CapabilityDomainContext {
            room_id: SYSTEM_ROOM_ID.to_string(),
            actor_id: actor_id.to_string(),
            workspaces: BTreeMap::new(),
        }
    }

    #[tokio::test]
    async fn upsert_managed_agent_and_update_global_config_support_nullable_patch_semantics() {
        let dir = tempdir().expect("tempdir");
        let (control, _) =
            ControlPlane::open(&dir.path().join("fathom.db"), "127.0.0.1:0").expect("open control");
        let admin = ActorId::new("admin");
        let arch = ActorId::new("architect");
        control
            .create_actor(
                &admin,
                CreateActorRequest {
                    parent_gen_id: 1,
                    reason: "add architect".to_string(),
                    id: arch.clone(),
                    display_name: "Architect".to_string(),
                    profile: "Systems".to_string(),
                    debounce_ms: 0,
                    disabled: false,
                    managed_agent: Some(UpsertManagedAgentInput {
                        soul: "Original soul".to_string(),
                        model_profile_id: Some("router".to_string()),
                        capability_domains: BTreeSet::from([
                            "filesystem".to_string(),
                            "harness".to_string(),
                        ]),
                    }),
                },
            )
            .expect("create architect");

        let domain = HarnessDomain::new(control.clone());

        // Clear model_profile_id with explicit `null` while omitting soul & capability_domains.
        let res = domain
            .execute(
                ctx("architect"),
                HARNESS_UPSERT_MANAGED_AGENT_KEY,
                json!({
                    "actor_id": "architect",
                    "model_profile_id": null,
                }),
            )
            .await;
        res.outcome.expect("nullable upsert should succeed");

        let snap = control.snapshot();
        let agent = snap
            .payload
            .managed_agents
            .get(&arch)
            .expect("architect managed agent");
        assert_eq!(agent.soul, "Original soul");
        assert_eq!(agent.model_profile_id, None);
        assert_eq!(
            agent.capability_domains,
            BTreeSet::from(["filesystem".to_string(), "harness".to_string()])
        );

        // Clear router_model_profile_id via `null` while updating instructions.
        let cfg_res = domain
            .execute(
                ctx("architect"),
                HARNESS_UPDATE_GLOBAL_CONFIG_KEY,
                json!({
                    "instructions": "New global rule",
                    "router_model_profile_id": null,
                }),
            )
            .await;
        cfg_res.outcome.expect("global config update succeeds");

        let snap2 = control.snapshot();
        assert_eq!(snap2.payload.global.instructions, "New global rule");
        assert_eq!(snap2.payload.global.router_model_profile_id, None);
    }

    #[tokio::test]
    async fn harness_reports_cas_conflict_and_policy_denial_deterministically() {
        let dir = tempdir().expect("tempdir");
        let (control, _) =
            ControlPlane::open(&dir.path().join("fathom.db"), "127.0.0.1:0").expect("open control");
        let admin = ActorId::new("admin");
        let guest = ActorId::new("architect");
        control
            .create_actor(
                &admin,
                CreateActorRequest {
                    parent_gen_id: 1,
                    reason: "add architect".to_string(),
                    id: guest.clone(),
                    display_name: "Architect".to_string(),
                    profile: "Systems".to_string(),
                    debounce_ms: 0,
                    disabled: false,
                    managed_agent: Some(UpsertManagedAgentInput {
                        soul: "Original".to_string(),
                        model_profile_id: None,
                        capability_domains: BTreeSet::from(["harness".to_string()]),
                    }),
                },
            )
            .expect("create architect");

        let domain = HarnessDomain::new(control.clone());

        // Stale parent_gen_id (1 when active is 2) returns conflict with current_gen_id=2.
        let conflict = domain
            .execute(
                ctx("architect"),
                HARNESS_UPDATE_GLOBAL_CONFIG_KEY,
                json!({
                    "parent_gen_id": 1,
                    "instructions": "Stale attempt",
                }),
            )
            .await;
        match conflict.outcome {
            Err(ActionError::RuntimeError(err)) => {
                assert_eq!(err.code, "conflict");
                assert!(err.message.contains("current_gen_id=2"));
            }
            other => panic!("expected runtime conflict error, got {other:?}"),
        }

        // Deny config.* for architect via PolicyRule.
        let snap = control.snapshot();
        let mut payload = snap.payload.clone();
        payload.global.policy_rules.push(PolicyRule {
            id: "deny-arch-config".to_string(),
            actor_id: Some(guest),
            action: "config.*".to_string(),
            resource: None,
            effect: PolicyEffect::Deny,
        });
        control
            .commit_config_generation(
                &admin,
                CommitConfigGenerationRequest {
                    parent_gen_id: snap.gen_id,
                    reason: "deny architect config mutations".to_string(),
                    payload,
                },
            )
            .expect("commit deny policy");

        let denied = domain
            .execute(
                ctx("architect"),
                HARNESS_UPDATE_GLOBAL_CONFIG_KEY,
                json!({
                    "instructions": "Blocked attempt",
                }),
            )
            .await;
        assert!(matches!(
            denied.outcome,
            Err(ActionError::RuntimeError(err)) if err.code == "forbidden"
        ));
    }

    #[tokio::test]
    async fn harness_manages_providers_profiles_and_lists_model_catalog() {
        let mock_app = Router::new()
            .route(
                "/api.json",
                get(|| async {
                    axum::Json(json!({
                        "google-vertex": {
                            "models": {
                                "gemini-4-hydrogen": {
                                    "id": "gemini-4-hydrogen",
                                    "name": "Gemini 4 Hydrogen",
                                    "reasoning": true,
                                    "reasoning_options": [
                                        {"type": "effort", "values": ["low", "medium", "high", "xhigh"]}
                                    ],
                                    "tool_call": true,
                                    "limit": {"context": 1048576, "output": 65536},
                                    "modalities": {"output": ["text"]},
                                    "provider": {"npm": "@ai-sdk/google-vertex"}
                                }
                            }
                        }
                    }))
                }),
            )
            .route(
                "/v1/publishers/google/models",
                get(|| async { StatusCode::NOT_FOUND }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock_app).await;
        });
        let base_url = format!("http://{addr}");

        let dir = tempdir().expect("tempdir");
        let (control, _) =
            ControlPlane::open(&dir.path().join("fathom.db"), "127.0.0.1:0").expect("open control");
        let control = control.with_models_dev_url(Some(format!("{base_url}/api.json")));
        let admin = ActorId::new("admin");
        let arch = ActorId::new("architect");
        control
            .create_actor(
                &admin,
                CreateActorRequest {
                    parent_gen_id: 1,
                    reason: "add architect".to_string(),
                    id: arch,
                    display_name: "Architect".to_string(),
                    profile: "Systems".to_string(),
                    debounce_ms: 0,
                    disabled: false,
                    managed_agent: Some(UpsertManagedAgentInput {
                        soul: "Plan".to_string(),
                        model_profile_id: None,
                        capability_domains: BTreeSet::from(["harness".to_string()]),
                    }),
                },
            )
            .expect("create architect");

        let domain = HarnessDomain::new(control.clone());
        let update_res = domain
            .execute(
                ctx("architect"),
                HARNESS_UPDATE_GLOBAL_CONFIG_KEY,
                json!({
                    "upsert_model_providers": [{
                        "id": "vertex",
                        "api": "gemini",
                        "base_url": format!("{base_url}/v1/publishers/google"),
                        "catalog_provider": "google-vertex"
                    }],
                    "upsert_model_profiles": [{
                        "id": "hydrogen-fast",
                        "provider_id": "vertex",
                        "model": "gemini-4-hydrogen",
                        "context_window": 1048576,
                        "reasoning_effort": "low"
                    }]
                }),
            )
            .await;
        update_res.outcome.expect("upsert provider and profile");

        let snap = control.snapshot();
        assert_eq!(
            snap.payload.global.model_providers.get("vertex"),
            Some(&ModelProvider {
                id: "vertex".to_string(),
                api: ModelApi::Gemini,
                base_url: format!("{base_url}/v1/publishers/google"),
                api_key_env: None,
                catalog_provider: Some("google-vertex".to_string()),
            })
        );
        assert_eq!(
            snap.payload.global.model_profiles["hydrogen-fast"].provider_id,
            "vertex"
        );

        let sync_res = domain
            .execute(
                ctx("architect"),
                HARNESS_LIST_MODEL_CATALOG_KEY,
                json!({
                    "provider_id": "vertex",
                    "sync": true
                }),
            )
            .await;
        let out = sync_res.outcome.expect("sync catalog");
        assert!(out.output.contains("gemini-4-hydrogen"));
        assert!(out.output.contains("1048576"));
        assert!(out.output.contains("xhigh"));

        let cached_res = domain
            .execute(
                ctx("architect"),
                HARNESS_LIST_MODEL_CATALOG_KEY,
                json!({
                    "provider_id": "vertex",
                    "sync": false
                }),
            )
            .await;
        let cached_out = cached_res.outcome.expect("read cached catalog");
        assert!(cached_out.output.contains("gemini-4-hydrogen"));
    }

    #[tokio::test]
    async fn harness_room_tools_manage_and_validate_max_concurrent_turns() {
        let dir = tempdir().expect("tempdir");
        let (control, _) =
            ControlPlane::open(&dir.path().join("fathom.db"), "127.0.0.1:0").expect("open control");
        let admin = ActorId::new("admin");
        let arch = ActorId::new("architect");
        control
            .create_actor(
                &admin,
                CreateActorRequest {
                    parent_gen_id: 1,
                    reason: "add architect".to_string(),
                    id: arch.clone(),
                    display_name: "Architect".to_string(),
                    profile: "Coordinator".to_string(),
                    debounce_ms: 0,
                    disabled: false,
                    managed_agent: Some(UpsertManagedAgentInput {
                        soul: "Manage rooms.".to_string(),
                        model_profile_id: None,
                        capability_domains: BTreeSet::from(["harness".to_string()]),
                    }),
                },
            )
            .expect("create architect");

        let domain = HarnessDomain::new(control.clone());

        // Reject 0 on create_room.
        let invalid_create = domain
            .execute(
                ctx("architect"),
                HARNESS_CREATE_ROOM_KEY,
                json!({
                    "id": "room-zero",
                    "title": "Invalid",
                    "max_concurrent_turns": 0
                }),
            )
            .await;
        assert!(matches!(
            invalid_create.outcome,
            Err(ActionError::InputError(err)) if err.code == "invalid_args"
        ));

        // Create room with max_concurrent_turns = 1.
        let create_res = domain
            .execute(
                ctx("architect"),
                HARNESS_CREATE_ROOM_KEY,
                json!({
                    "id": "mafia-plaza",
                    "title": "Mafia Plaza",
                    "max_concurrent_turns": 1,
                    "participant_ids": ["admin", "architect"]
                }),
            )
            .await;
        let create_out = create_res.outcome.expect("create room");
        assert!(create_out.output.contains("max_concurrent_turns: 1"));
        let room_id = fathom_protocol::RoomId::new("mafia-plaza");
        assert_eq!(
            control
                .get_room(&admin, &room_id)
                .expect("get")
                .max_concurrent_turns,
            Some(1)
        );

        // Title-only update preserves existing max_concurrent_turns = Some(1).
        let title_update = domain
            .execute(
                ctx("architect"),
                HARNESS_UPDATE_ROOM_KEY,
                json!({
                    "room_id": "mafia-plaza",
                    "title": "Mafia Plaza Day 1"
                }),
            )
            .await;
        let title_out = title_update.outcome.expect("title update");
        assert!(title_out.output.contains("max_concurrent_turns: 1"));
        let room_after_title = control.get_room(&admin, &room_id).expect("get");
        assert_eq!(room_after_title.title, "Mafia Plaza Day 1");
        assert_eq!(room_after_title.max_concurrent_turns, Some(1));

        // Reject 0 on update_room.
        let invalid_update = domain
            .execute(
                ctx("architect"),
                HARNESS_UPDATE_ROOM_KEY,
                json!({
                    "room_id": "mafia-plaza",
                    "max_concurrent_turns": 0
                }),
            )
            .await;
        assert!(matches!(
            invalid_update.outcome,
            Err(ActionError::InputError(err)) if err.code == "invalid_args"
        ));

        // Clear to null (unlimited) while preserving title.
        let clear_update = domain
            .execute(
                ctx("architect"),
                HARNESS_UPDATE_ROOM_KEY,
                json!({
                    "room_id": "mafia-plaza",
                    "max_concurrent_turns": null
                }),
            )
            .await;
        let clear_out = clear_update.outcome.expect("clear max_concurrent_turns");
        assert!(clear_out.output.contains("max_concurrent_turns: unlimited"));
        let room_cleared = control.get_room(&admin, &room_id).expect("get");
        assert_eq!(room_cleared.title, "Mafia Plaza Day 1");
        assert_eq!(room_cleared.max_concurrent_turns, None);
    }

    #[tokio::test]
    async fn harness_serializes_concurrent_config_mutations_when_parent_gen_id_omitted() {
        let dir = tempdir().expect("tempdir");
        let (control, _) =
            ControlPlane::open(&dir.path().join("fathom.db"), "127.0.0.1:0").expect("open control");
        let admin = ActorId::new("admin");
        let fathom = ActorId::new("fathom");
        control
            .create_actor(
                &admin,
                CreateActorRequest {
                    parent_gen_id: 1,
                    reason: "add fathom".to_string(),
                    id: fathom,
                    display_name: "Fathom".to_string(),
                    profile: "Coordinator".to_string(),
                    debounce_ms: 0,
                    disabled: false,
                    managed_agent: Some(UpsertManagedAgentInput {
                        soul: "Orchestrate.".to_string(),
                        model_profile_id: None,
                        capability_domains: BTreeSet::from(["harness".to_string()]),
                    }),
                },
            )
            .expect("create fathom");

        let start_gen_id = control.snapshot().gen_id;
        assert_eq!(start_gen_id, 2);

        let domain = HarnessDomain::new(control.clone());
        let create_one = |id: &str| {
            domain.execute(
                ctx("fathom"),
                HARNESS_CREATE_ACTOR_KEY,
                json!({
                    "id": id,
                    "display_name": id,
                    "profile": "Player",
                    "managed_agent": {
                        "soul": "Play cleanly.",
                        "capability_domains": []
                    }
                }),
            )
        };

        let (r1, r2, r3, r4, r5) = tokio::join!(
            create_one("p1"),
            create_one("p2"),
            create_one("p3"),
            create_one("p4"),
            create_one("p5"),
        );

        let mut seen_gens = BTreeSet::new();
        for res in [r1, r2, r3, r4, r5] {
            let out = res.outcome.expect("concurrent create_actor must succeed");
            let gen_part = out
                .output
                .split("gen_id=")
                .nth(1)
                .and_then(|s| s.split([',', ')']).next())
                .and_then(|s| s.parse::<u64>().ok())
                .expect("extract gen_id");
            seen_gens.insert(gen_part);
        }

        assert_eq!(seen_gens, BTreeSet::from([3, 4, 5, 6, 7]));
        let final_snap = control.snapshot();
        assert_eq!(final_snap.gen_id, 7);
        for id in ["p1", "p2", "p3", "p4", "p5"] {
            assert!(
                final_snap.payload.actors.contains_key(&ActorId::new(id)),
                "missing actor `{id}`"
            );
        }
    }
}
