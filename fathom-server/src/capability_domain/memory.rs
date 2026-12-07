use std::collections::BTreeSet;
use std::time::Instant;

use fathom_capability_domain::{
    ActionFuture, CapabilityActionDefinition, CapabilityActionKey, CapabilityActionResult,
    CapabilityDomain, CapabilityDomainContext, CapabilityDomainSpec,
};
use fathom_protocol::{
    ActorId, AppendMemoryInboxRequest, ArchiveMemoryInboxRequest, CreateMemoryStoreRequest,
    MemoryArchiveHit, MemoryId, MemoryReaders, RoomId, RoomVisibilityRule, SYSTEM_ROOM_ID,
    UpdateMemoryStoreRequest, UpsertMemoryCuratedRequest,
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{invalid_args, map_app_error, parse_args};
use crate::control::ControlPlane;

pub const MEMORY_CAPABILITY_DOMAIN_ID: &str = "memory";

const MEMORY_CREATE_STORE_KEY: CapabilityActionKey = CapabilityActionKey(0);
const MEMORY_LIST_STORES_KEY: CapabilityActionKey = CapabilityActionKey(1);
const MEMORY_APPEND_INBOX_KEY: CapabilityActionKey = CapabilityActionKey(2);
const MEMORY_LIST_INBOX_KEY: CapabilityActionKey = CapabilityActionKey(3);
const MEMORY_LIST_CURATED_KEY: CapabilityActionKey = CapabilityActionKey(4);
const MEMORY_UPSERT_CURATED_KEY: CapabilityActionKey = CapabilityActionKey(5);
const MEMORY_DELETE_CURATED_KEY: CapabilityActionKey = CapabilityActionKey(6);
const MEMORY_ARCHIVE_INBOX_KEY: CapabilityActionKey = CapabilityActionKey(7);
const MEMORY_SEARCH_ARCHIVE_KEY: CapabilityActionKey = CapabilityActionKey(8);
const MEMORY_UPDATE_STORE_KEY: CapabilityActionKey = CapabilityActionKey(9);
const MEMORY_DELETE_STORE_KEY: CapabilityActionKey = CapabilityActionKey(10);

const DEFAULT_LIST_INBOX_LIMIT: usize = 50;
const MAX_LIST_INBOX_LIMIT: usize = 200;
const DEFAULT_SEARCH_LIMIT: usize = 20;
const MAX_SEARCH_LIMIT: usize = 100;

pub struct MemoryDomain {
    control: ControlPlane,
}

impl MemoryDomain {
    pub fn new(control: ControlPlane) -> Self {
        Self { control }
    }
}

impl CapabilityDomain for MemoryDomain {
    fn spec(&self) -> CapabilityDomainSpec {
        CapabilityDomainSpec {
            id: MEMORY_CAPABILITY_DOMAIN_ID,
            name: "Memory",
            description: "Structured long-term memory stores: create/update/delete stores with room visibility scopes, append inbox items, curate bounded entries, and search FTS5 archives.",
            schema_version: 2,
        }
    }

    fn actions(&self) -> Vec<CapabilityActionDefinition> {
        vec![
            CapabilityActionDefinition {
                key: MEMORY_CREATE_STORE_KEY,
                action_name: "create_store",
                description: "Create a new structured memory store with reader permissions, room visibility rule (`always`, `when_participant_present`, `only_when_sole_external_actor`, or `only_in_rooms`), and curated size budgets.",
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "id": { "type": "string" },
                        "name": { "type": "string" },
                        "purpose": { "type": "string" },
                        "readers": readers_schema(),
                        "room_condition": room_condition_schema(),
                        "max_entries": { "type": "integer", "minimum": 1 },
                        "max_bytes": { "type": "integer", "minimum": 1 }
                    },
                    "required": ["id", "name", "purpose", "readers", "room_condition", "max_entries", "max_bytes"],
                    "additionalProperties": false
                }),
            },
            CapabilityActionDefinition {
                key: MEMORY_UPDATE_STORE_KEY,
                action_name: "update_store",
                description: "Update an existing memory store's name, purpose, readers, room_condition (`only_in_rooms` etc.), or budgets.",
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "memory_id": { "type": "string" },
                        "name": { "type": "string" },
                        "purpose": { "type": "string" },
                        "readers": readers_schema(),
                        "room_condition": room_condition_schema(),
                        "max_entries": { "type": "integer", "minimum": 1 },
                        "max_bytes": { "type": "integer", "minimum": 1 }
                    },
                    "required": ["memory_id"],
                    "additionalProperties": false
                }),
            },
            CapabilityActionDefinition {
                key: MEMORY_DELETE_STORE_KEY,
                action_name: "delete_store",
                description: "Delete a memory store and all of its inbox, curated, and archived entries (`mem:system:friction` cannot be deleted).",
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "memory_id": { "type": "string" }
                    },
                    "required": ["memory_id"],
                    "additionalProperties": false
                }),
            },
            CapabilityActionDefinition {
                key: MEMORY_LIST_STORES_KEY,
                action_name: "list_stores",
                description: "List memory stores visible in the current room (`system` room lists all stores; user rooms filter by room privacy rules).",
                input_schema: json!({
                    "type": "object",
                    "properties": {},
                    "required": [],
                    "additionalProperties": false
                }),
            },
            CapabilityActionDefinition {
                key: MEMORY_APPEND_INBOX_KEY,
                action_name: "append_inbox",
                description: "Append a raw observation, decision, or friction item to a visible memory store's inbox for later curation.",
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "memory_id": { "type": "string" },
                        "content": { "type": "string" },
                        "source_room_id": { "type": "string" },
                        "metadata": {}
                    },
                    "required": ["memory_id", "content"],
                    "additionalProperties": false
                }),
            },
            CapabilityActionDefinition {
                key: MEMORY_LIST_INBOX_KEY,
                action_name: "list_inbox",
                description: "List inbox items in a visible memory store (active unarchived items by default).",
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "memory_id": { "type": "string" },
                        "include_archived": { "type": "boolean", "default": false },
                        "limit": { "type": "integer", "minimum": 1, "maximum": 200 }
                    },
                    "required": ["memory_id"],
                    "additionalProperties": false
                }),
            },
            CapabilityActionDefinition {
                key: MEMORY_LIST_CURATED_KEY,
                action_name: "list_curated",
                description: "List all curated key/value entries and remaining capacity budget for a visible memory store.",
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "memory_id": { "type": "string" }
                    },
                    "required": ["memory_id"],
                    "additionalProperties": false
                }),
            },
            CapabilityActionDefinition {
                key: MEMORY_UPSERT_CURATED_KEY,
                action_name: "upsert_curated",
                description: "Insert or update a bounded curated memory entry under `entry_key` in a visible memory store.",
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "memory_id": { "type": "string" },
                        "entry_key": { "type": "string" },
                        "content": { "type": "string" }
                    },
                    "required": ["memory_id", "entry_key", "content"],
                    "additionalProperties": false
                }),
            },
            CapabilityActionDefinition {
                key: MEMORY_DELETE_CURATED_KEY,
                action_name: "delete_curated",
                description: "Remove a stale curated entry by `entry_key` (automatically archiving it into FTS5) and free budget.",
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "memory_id": { "type": "string" },
                        "entry_key": { "type": "string" }
                    },
                    "required": ["memory_id", "entry_key"],
                    "additionalProperties": false
                }),
            },
            CapabilityActionDefinition {
                key: MEMORY_ARCHIVE_INBOX_KEY,
                action_name: "archive_inbox",
                description: "Mark processed inbox items archived and index them into SQLite FTS5.",
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "memory_id": { "type": "string" },
                        "item_ids": {
                            "type": "array",
                            "minItems": 1,
                            "items": { "type": "string" }
                        }
                    },
                    "required": ["memory_id", "item_ids"],
                    "additionalProperties": false
                }),
            },
            CapabilityActionDefinition {
                key: MEMORY_SEARCH_ARCHIVE_KEY,
                action_name: "search_archive",
                description: "Full-text search (FTS5) archived memory entries visible in the current room.",
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "query": { "type": "string" },
                        "memory_id": { "type": "string" },
                        "limit": { "type": "integer", "minimum": 1, "maximum": 100 }
                    },
                    "required": ["query"],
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
                MEMORY_CREATE_STORE_KEY => self.create_store(&actor_id, args),
                MEMORY_UPDATE_STORE_KEY => self.update_store(&actor_id, args),
                MEMORY_DELETE_STORE_KEY => self.delete_store(&actor_id, args),
                MEMORY_LIST_STORES_KEY => self.list_stores(&room_id, &actor_id, args),
                MEMORY_APPEND_INBOX_KEY => self.append_inbox(&room_id, &actor_id, args),
                MEMORY_LIST_INBOX_KEY => self.list_inbox(&room_id, &actor_id, args),
                MEMORY_LIST_CURATED_KEY => self.list_curated(&room_id, &actor_id, args),
                MEMORY_UPSERT_CURATED_KEY => self.upsert_curated(&room_id, &actor_id, args),
                MEMORY_DELETE_CURATED_KEY => self.delete_curated(&room_id, &actor_id, args),
                MEMORY_ARCHIVE_INBOX_KEY => self.archive_inbox(&room_id, &actor_id, args),
                MEMORY_SEARCH_ARCHIVE_KEY => self.search_archive(&room_id, &actor_id, args),
                other => Err(CapabilityActionResult::runtime_error(
                    "unknown_action_key",
                    format!("memory domain does not recognize action key {}", other.0),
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

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct EmptyArgs {}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateStoreArgs {
    id: String,
    name: String,
    purpose: String,
    readers: MemoryReaders,
    room_condition: RoomVisibilityRule,
    max_entries: usize,
    max_bytes: usize,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateStoreArgs {
    memory_id: String,
    name: Option<String>,
    purpose: Option<String>,
    readers: Option<MemoryReaders>,
    room_condition: Option<RoomVisibilityRule>,
    max_entries: Option<usize>,
    max_bytes: Option<usize>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DeleteStoreArgs {
    memory_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AppendInboxArgs {
    memory_id: String,
    content: String,
    source_room_id: Option<String>,
    metadata: Option<Value>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ListInboxArgs {
    memory_id: String,
    include_archived: Option<bool>,
    limit: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ListCuratedArgs {
    memory_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct UpsertCuratedArgs {
    memory_id: String,
    entry_key: String,
    content: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DeleteCuratedArgs {
    memory_id: String,
    entry_key: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ArchiveInboxArgs {
    memory_id: String,
    item_ids: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchArchiveArgs {
    query: String,
    memory_id: Option<String>,
    limit: Option<u64>,
}

impl MemoryDomain {
    fn eligible_store_ids(
        &self,
        room_id: &RoomId,
        actor_id: &ActorId,
    ) -> Result<BTreeSet<MemoryId>, CapabilityActionResult> {
        self.control
            .eligible_memory_stores_for_room(room_id, actor_id)
            .map(|stores| stores.into_iter().map(|s| s.id).collect())
            .map_err(map_app_error)
    }

    fn ensure_store_visible(
        &self,
        room_id: &RoomId,
        actor_id: &ActorId,
        memory_id: &MemoryId,
    ) -> Result<(), CapabilityActionResult> {
        if room_id.as_str() == SYSTEM_ROOM_ID {
            return Ok(());
        }
        let eligible = self.eligible_store_ids(room_id, actor_id)?;
        if !eligible.contains(memory_id) {
            return Err(CapabilityActionResult::runtime_error(
                "forbidden",
                format!("memory store `{memory_id}` is not visible in room `{room_id}`"),
                None,
                0,
            ));
        }
        Ok(())
    }

    fn create_store(
        &self,
        caller: &ActorId,
        args: Value,
    ) -> Result<String, CapabilityActionResult> {
        let args: CreateStoreArgs = parse_args("memory__create_store", args)?;
        let memory_id = MemoryId::new(parse_non_empty(&args.id, "id")?);
        let store = self
            .control
            .create_memory_store(
                caller,
                CreateMemoryStoreRequest {
                    id: memory_id,
                    name: args.name,
                    purpose: args.purpose,
                    readers: args.readers,
                    room_condition: args.room_condition,
                    max_entries: args.max_entries,
                    max_bytes: args.max_bytes,
                },
            )
            .map_err(map_app_error)?;

        Ok(format!(
            "created memory store `{}` | name={:?} | readers={} | condition={} | max_entries={} | max_bytes={} | purpose={:?}",
            store.id,
            store.name,
            format_readers(&store.readers),
            format_room_condition(&store.room_condition),
            store.max_entries,
            store.max_bytes,
            store.purpose
        ))
    }

    fn update_store(
        &self,
        caller: &ActorId,
        args: Value,
    ) -> Result<String, CapabilityActionResult> {
        let args: UpdateStoreArgs = parse_args("memory__update_store", args)?;
        let memory_id = MemoryId::new(parse_non_empty(&args.memory_id, "memory_id")?);
        if args.name.is_none()
            && args.purpose.is_none()
            && args.readers.is_none()
            && args.room_condition.is_none()
            && args.max_entries.is_none()
            && args.max_bytes.is_none()
        {
            return Err(invalid_args(
                "memory__update_store requires at least one field to update",
            ));
        }

        let store = self
            .control
            .update_memory_store(
                caller,
                &memory_id,
                UpdateMemoryStoreRequest {
                    name: args.name,
                    purpose: args.purpose,
                    readers: args.readers,
                    room_condition: args.room_condition,
                    max_entries: args.max_entries,
                    max_bytes: args.max_bytes,
                },
            )
            .map_err(map_app_error)?;

        Ok(format!(
            "updated memory store `{}` | name={:?} | readers={} | condition={} | max_entries={} | max_bytes={} | purpose={:?}",
            store.id,
            store.name,
            format_readers(&store.readers),
            format_room_condition(&store.room_condition),
            store.max_entries,
            store.max_bytes,
            store.purpose
        ))
    }

    fn delete_store(
        &self,
        caller: &ActorId,
        args: Value,
    ) -> Result<String, CapabilityActionResult> {
        let args: DeleteStoreArgs = parse_args("memory__delete_store", args)?;
        let memory_id = MemoryId::new(parse_non_empty(&args.memory_id, "memory_id")?);
        self.control
            .delete_memory_store(caller, &memory_id)
            .map_err(map_app_error)?;
        Ok(format!("deleted memory store `{memory_id}`"))
    }

    fn list_stores(
        &self,
        room_id: &RoomId,
        caller: &ActorId,
        args: Value,
    ) -> Result<String, CapabilityActionResult> {
        let _: EmptyArgs = parse_args("memory__list_stores", args)?;
        let mut stores = self
            .control
            .list_memory_stores(caller)
            .map_err(map_app_error)?;

        if room_id.as_str() != SYSTEM_ROOM_ID {
            let eligible = self.eligible_store_ids(room_id, caller)?;
            stores.retain(|store| eligible.contains(&store.id));
        }

        let mut out = format!("memory_stores ({}):", stores.len());
        if stores.is_empty() {
            out.push_str("\n(none)");
            return Ok(out);
        }
        for store in stores {
            out.push_str(&format!(
                "\n- {} | name={:?} | readers={} | condition={} | max_entries={} | max_bytes={} | purpose={:?}",
                store.id,
                store.name,
                format_readers(&store.readers),
                format_room_condition(&store.room_condition),
                store.max_entries,
                store.max_bytes,
                store.purpose
            ));
        }
        Ok(out)
    }

    fn append_inbox(
        &self,
        room_id: &RoomId,
        caller: &ActorId,
        args: Value,
    ) -> Result<String, CapabilityActionResult> {
        let args: AppendInboxArgs = parse_args("memory__append_inbox", args)?;
        let memory_id = MemoryId::new(parse_non_empty(&args.memory_id, "memory_id")?);
        self.ensure_store_visible(room_id, caller, &memory_id)?;

        let source_room_id = match args.source_room_id {
            Some(raw) => Some(RoomId::new(parse_non_empty(&raw, "source_room_id")?)),
            None => Some(room_id.clone()),
        };
        let metadata_json = match args.metadata {
            Some(val) => serde_json::to_string(&val)
                .map_err(|err| invalid_args(format!("invalid metadata JSON: {err}")))?,
            None => "{}".to_string(),
        };

        let item = self
            .control
            .append_memory_inbox(
                caller,
                AppendMemoryInboxRequest {
                    memory_id,
                    source_room_id,
                    content: args.content,
                    metadata_json,
                },
            )
            .map_err(map_app_error)?;

        Ok(format!(
            "appended inbox item `{}` to `{}` (created_at_unix_ms={})",
            item.id, item.memory_id, item.created_at_unix_ms
        ))
    }

    fn list_inbox(
        &self,
        room_id: &RoomId,
        caller: &ActorId,
        args: Value,
    ) -> Result<String, CapabilityActionResult> {
        let args: ListInboxArgs = parse_args("memory__list_inbox", args)?;
        let memory_id = MemoryId::new(parse_non_empty(&args.memory_id, "memory_id")?);
        self.ensure_store_visible(room_id, caller, &memory_id)?;

        let include_archived = args.include_archived.unwrap_or(false);
        let limit = match args.limit {
            Some(raw) => usize::try_from(raw)
                .map_err(|_| invalid_args("`memory__list_inbox.limit` is out of range"))?
                .clamp(1, MAX_LIST_INBOX_LIMIT),
            None => DEFAULT_LIST_INBOX_LIMIT,
        };

        let all = self
            .control
            .list_memory_inbox(caller, &memory_id, include_archived)
            .map_err(map_app_error)?;
        let total = all.len();
        let shown: Vec<_> = all.into_iter().take(limit).collect();

        let mut out = format!(
            "inbox for `{memory_id}` (showing {}/{}, include_archived={include_archived}):",
            shown.len(),
            total
        );
        if shown.is_empty() {
            out.push_str("\n(empty)");
            return Ok(out);
        }
        for item in shown {
            out.push_str(&format!(
                "\n- {} | ts={} | author={} | room={} | archived={:?} | content={:?} | meta={}",
                item.id,
                item.created_at_unix_ms,
                item.author_actor_id,
                item.source_room_id.as_ref().map_or("none", RoomId::as_str),
                item.archived_at_unix_ms,
                item.content,
                item.metadata_json
            ));
        }
        Ok(out)
    }

    fn list_curated(
        &self,
        room_id: &RoomId,
        caller: &ActorId,
        args: Value,
    ) -> Result<String, CapabilityActionResult> {
        let args: ListCuratedArgs = parse_args("memory__list_curated", args)?;
        let memory_id = MemoryId::new(parse_non_empty(&args.memory_id, "memory_id")?);
        self.ensure_store_visible(room_id, caller, &memory_id)?;

        let entries = self
            .control
            .list_memory_curated(caller, &memory_id)
            .map_err(map_app_error)?;
        let used_bytes: usize = entries
            .iter()
            .map(|e| e.entry_key.len() + e.content.len())
            .sum();

        let store_budget = self
            .control
            .list_memory_stores(caller)
            .ok()
            .and_then(|stores| stores.into_iter().find(|s| s.id == memory_id))
            .map(|store| {
                format!(
                    " | entries={}/{} | bytes={}/{}",
                    entries.len(),
                    store.max_entries,
                    used_bytes,
                    store.max_bytes
                )
            })
            .unwrap_or_else(|| format!(" | entries={} | bytes={}", entries.len(), used_bytes));

        let mut out = format!("curated `{memory_id}`{store_budget}:");
        if entries.is_empty() {
            out.push_str("\n(empty)");
            return Ok(out);
        }
        for entry in entries {
            out.push_str(&format!(
                "\n- {} (by={}, updated_at_ms={}): {}",
                entry.entry_key, entry.updated_by, entry.updated_at_unix_ms, entry.content
            ));
        }
        Ok(out)
    }

    fn upsert_curated(
        &self,
        room_id: &RoomId,
        caller: &ActorId,
        args: Value,
    ) -> Result<String, CapabilityActionResult> {
        let args: UpsertCuratedArgs = parse_args("memory__upsert_curated", args)?;
        let memory_id = MemoryId::new(parse_non_empty(&args.memory_id, "memory_id")?);
        self.ensure_store_visible(room_id, caller, &memory_id)?;

        let entry = self
            .control
            .upsert_memory_curated(
                caller,
                UpsertMemoryCuratedRequest {
                    memory_id,
                    entry_key: args.entry_key,
                    content: args.content,
                },
            )
            .map_err(map_app_error)?;

        Ok(format!(
            "upserted curated entry `{}` in `{}` ({} bytes, updated_at_ms={})",
            entry.entry_key,
            entry.memory_id,
            entry.content.len(),
            entry.updated_at_unix_ms
        ))
    }

    fn delete_curated(
        &self,
        room_id: &RoomId,
        caller: &ActorId,
        args: Value,
    ) -> Result<String, CapabilityActionResult> {
        let args: DeleteCuratedArgs = parse_args("memory__delete_curated", args)?;
        let memory_id = MemoryId::new(parse_non_empty(&args.memory_id, "memory_id")?);
        let entry_key = parse_non_empty(&args.entry_key, "entry_key")?;
        self.ensure_store_visible(room_id, caller, &memory_id)?;

        self.control
            .delete_memory_curated(caller, &memory_id, &entry_key)
            .map_err(map_app_error)?;

        Ok(format!(
            "deleted and archived curated entry `{entry_key}` from `{memory_id}`"
        ))
    }

    fn archive_inbox(
        &self,
        room_id: &RoomId,
        caller: &ActorId,
        args: Value,
    ) -> Result<String, CapabilityActionResult> {
        let args: ArchiveInboxArgs = parse_args("memory__archive_inbox", args)?;
        if args.item_ids.is_empty() {
            return Err(invalid_args(
                "`memory__archive_inbox.item_ids` must not be empty",
            ));
        }
        let mut item_ids = Vec::with_capacity(args.item_ids.len());
        for raw in args.item_ids {
            item_ids.push(parse_non_empty(&raw, "item_ids[]")?);
        }

        let memory_id = MemoryId::new(parse_non_empty(&args.memory_id, "memory_id")?);
        self.ensure_store_visible(room_id, caller, &memory_id)?;

        let resp = self
            .control
            .archive_memory_inbox(
                caller,
                ArchiveMemoryInboxRequest {
                    memory_id: memory_id.clone(),
                    item_ids,
                },
            )
            .map_err(map_app_error)?;

        Ok(format!(
            "archived {} inbox item(s) from `{memory_id}` into FTS5",
            resp.archived_count
        ))
    }

    fn search_archive(
        &self,
        room_id: &RoomId,
        caller: &ActorId,
        args: Value,
    ) -> Result<String, CapabilityActionResult> {
        let args: SearchArchiveArgs = parse_args("memory__search_archive", args)?;
        let query = parse_non_empty(&args.query, "query")?;
        let memory_id = args
            .memory_id
            .map(|raw| parse_non_empty(&raw, "memory_id"))
            .transpose()?
            .map(MemoryId::new);
        let limit = match args.limit {
            Some(raw) => usize::try_from(raw)
                .map_err(|_| invalid_args("`memory__search_archive.limit` is out of range"))?
                .clamp(1, MAX_SEARCH_LIMIT),
            None => DEFAULT_SEARCH_LIMIT,
        };

        let hits: Vec<MemoryArchiveHit> = if room_id.as_str() == SYSTEM_ROOM_ID {
            self.control
                .search_memory_archive(caller, &query, memory_id.as_ref(), limit)
                .map_err(map_app_error)?
        } else if let Some(mid) = memory_id {
            self.ensure_store_visible(room_id, caller, &mid)?;
            self.control
                .search_memory_archive(caller, &query, Some(&mid), limit)
                .map_err(map_app_error)?
        } else {
            let eligible = self.eligible_store_ids(room_id, caller)?;
            if eligible.is_empty() {
                // Still evaluate `memory.search` policy before returning empty results.
                let _ = self
                    .control
                    .search_memory_archive(caller, "", None, 1)
                    .map_err(map_app_error)?;
                Vec::new()
            } else {
                let mut seen = BTreeSet::new();
                let mut merged = Vec::new();
                for mid in eligible {
                    let store_hits = self
                        .control
                        .search_memory_archive(caller, &query, Some(&mid), limit)
                        .map_err(map_app_error)?;
                    for hit in store_hits {
                        if seen.insert(hit.archive_id.clone()) {
                            merged.push(hit);
                        }
                    }
                }
                merged.sort_by(|a, b| {
                    b.archived_at_unix_ms
                        .cmp(&a.archived_at_unix_ms)
                        .then_with(|| b.archive_id.cmp(&a.archive_id))
                });
                merged.truncate(limit);
                merged
            }
        };

        let mut out = format!("archive search results ({}):", hits.len());
        if hits.is_empty() {
            out.push_str("\n(none)");
            return Ok(out);
        }
        for hit in hits {
            out.push_str(&format!(
                "\n- {} | store={} | key={} | ts={} | content={:?}",
                hit.archive_id, hit.memory_id, hit.entry_key, hit.archived_at_unix_ms, hit.content
            ));
        }
        Ok(out)
    }
}

fn readers_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "kind": { "type": "string", "enum": ["all_managed_agents", "actors"] },
            "actors": {
                "type": "array",
                "items": { "type": "string" }
            }
        },
        "required": ["kind"]
    })
}

fn room_condition_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "kind": {
                "type": "string",
                "enum": [
                    "always",
                    "when_participant_present",
                    "only_when_sole_external_actor",
                    "only_in_rooms"
                ]
            },
            "actor_id": { "type": "string" },
            "room_ids": {
                "type": "array",
                "minItems": 1,
                "items": { "type": "string" }
            }
        },
        "required": ["kind"]
    })
}

fn format_readers(readers: &MemoryReaders) -> String {
    match readers {
        MemoryReaders::AllManagedAgents => "all_managed_agents".to_string(),
        MemoryReaders::Actors(actors) => {
            let ids: Vec<&str> = actors.iter().map(ActorId::as_str).collect();
            format!("actors:[{}]", ids.join(","))
        }
    }
}

fn format_room_condition(condition: &RoomVisibilityRule) -> String {
    match condition {
        RoomVisibilityRule::Always => "always".to_string(),
        RoomVisibilityRule::WhenParticipantPresent { actor_id } => {
            format!("when_participant_present:{actor_id}")
        }
        RoomVisibilityRule::OnlyWhenSoleExternalActor { actor_id } => {
            format!("only_when_sole_external_actor:{actor_id}")
        }
        RoomVisibilityRule::OnlyInRooms { room_ids } => {
            let ids: Vec<&str> = room_ids.iter().map(RoomId::as_str).collect();
            format!("only_in_rooms:[{}]", ids.join(","))
        }
    }
}

fn parse_non_empty(raw: &str, field: &str) -> Result<String, CapabilityActionResult> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(invalid_args(format!("`{field}` must not be empty")));
    }
    Ok(trimmed.to_string())
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use fathom_capability_domain::{ActionError, CapabilityDomain, CapabilityDomainContext};
    use fathom_protocol::{
        ActorId, AppendMemoryInboxRequest, ArchiveMemoryInboxRequest, CreateActorRequest,
        CreateMemoryStoreRequest, CreateRoomRequest, MemoryId, MemoryReaders, RoomEventKind,
        RoomId, RoomVisibilityRule, SYSTEM_ROOM_ID, UpsertManagedAgentInput,
        UpsertMemoryCuratedRequest,
    };
    use serde_json::json;
    use tempfile::tempdir;

    use super::{
        MEMORY_CREATE_STORE_KEY, MEMORY_DELETE_CURATED_KEY, MEMORY_DELETE_STORE_KEY,
        MEMORY_LIST_CURATED_KEY, MEMORY_LIST_STORES_KEY, MEMORY_SEARCH_ARCHIVE_KEY,
        MEMORY_UPDATE_STORE_KEY, MEMORY_UPSERT_CURATED_KEY, MemoryDomain,
    };
    use crate::control::ControlPlane;

    fn ctx(room_id: &RoomId, actor_id: &ActorId) -> CapabilityDomainContext {
        CapabilityDomainContext {
            room_id: room_id.to_string(),
            actor_id: actor_id.to_string(),
            workspaces: BTreeMap::new(),
        }
    }

    #[tokio::test]
    async fn memory_domain_enforces_room_visibility_for_list_read_and_search() {
        let dir = tempdir().expect("tempdir");
        let (control, _) =
            ControlPlane::open(&dir.path().join("fathom.db"), "127.0.0.1:0").expect("open control");
        let admin = ActorId::new("admin");
        let alice = ActorId::new("alice");
        let bob = ActorId::new("bob");
        let arch = ActorId::new("architect");

        for (id, name, managed) in [
            ("alice", "Alice", false),
            ("bob", "Bob", false),
            ("architect", "Architect", true),
        ] {
            let snap = control.snapshot();
            control
                .create_actor(
                    &admin,
                    CreateActorRequest {
                        parent_gen_id: snap.gen_id,
                        reason: format!("add {id}"),
                        id: ActorId::new(id),
                        display_name: name.to_string(),
                        profile: String::new(),
                        debounce_ms: 0,
                        disabled: false,
                        managed_agent: managed.then(|| UpsertManagedAgentInput {
                            soul: "Assist cleanly.".to_string(),
                            model_profile_id: None,
                            capability_domains: BTreeSet::from(["memory".to_string()]),
                        }),
                    },
                )
                .expect("create actor");
        }

        let priv_id = MemoryId::new("mem:alice:private");
        let shared_id = MemoryId::new("mem:alice:shared");
        control
            .create_memory_store(
                &admin,
                CreateMemoryStoreRequest {
                    id: priv_id.clone(),
                    name: "Alice Private".to_string(),
                    purpose: "DM only".to_string(),
                    readers: MemoryReaders::AllManagedAgents,
                    room_condition: RoomVisibilityRule::OnlyWhenSoleExternalActor {
                        actor_id: alice.clone(),
                    },
                    max_entries: 8,
                    max_bytes: 1024,
                },
            )
            .expect("create priv store");
        control
            .create_memory_store(
                &admin,
                CreateMemoryStoreRequest {
                    id: shared_id.clone(),
                    name: "Alice Shared".to_string(),
                    purpose: "Shared notes".to_string(),
                    readers: MemoryReaders::AllManagedAgents,
                    room_condition: RoomVisibilityRule::WhenParticipantPresent {
                        actor_id: alice.clone(),
                    },
                    max_entries: 8,
                    max_bytes: 1024,
                },
            )
            .expect("create shared store");

        let priv_item = control
            .append_memory_inbox(
                &admin,
                AppendMemoryInboxRequest {
                    memory_id: priv_id.clone(),
                    source_room_id: None,
                    content: "ALICE_PRIVATE_TOKEN_XYZ".to_string(),
                    metadata_json: "{}".to_string(),
                },
            )
            .expect("priv inbox");
        control
            .archive_memory_inbox(
                &admin,
                ArchiveMemoryInboxRequest {
                    memory_id: priv_id.clone(),
                    item_ids: vec![priv_item.id],
                },
            )
            .expect("archive priv");
        let shared_item = control
            .append_memory_inbox(
                &admin,
                AppendMemoryInboxRequest {
                    memory_id: shared_id.clone(),
                    source_room_id: None,
                    content: "ALICE_SHARED_TOKEN_XYZ".to_string(),
                    metadata_json: "{}".to_string(),
                },
            )
            .expect("shared inbox");
        control
            .archive_memory_inbox(
                &admin,
                ArchiveMemoryInboxRequest {
                    memory_id: shared_id.clone(),
                    item_ids: vec![shared_item.id],
                },
            )
            .expect("archive shared");

        let team_room = control
            .create_room(
                &admin,
                CreateRoomRequest {
                    id: Some(RoomId::new("team-room")),
                    title: "Team".to_string(),
                    max_concurrent_turns: None,
                },
            )
            .expect("team");
        control
            .append_room_events(
                &admin,
                &team_room.id,
                vec![
                    RoomEventKind::ParticipantAdded {
                        target_actor_id: alice.clone(),
                    },
                    RoomEventKind::ParticipantAdded {
                        target_actor_id: bob,
                    },
                    RoomEventKind::ParticipantAdded {
                        target_actor_id: arch.clone(),
                    },
                ],
            )
            .await
            .expect("team join");

        let dm_room = control
            .create_room(
                &admin,
                CreateRoomRequest {
                    id: Some(RoomId::new("dm-room")),
                    title: "DM".to_string(),
                    max_concurrent_turns: None,
                },
            )
            .expect("dm");
        control
            .append_room_events(
                &admin,
                &dm_room.id,
                vec![
                    RoomEventKind::ParticipantAdded {
                        target_actor_id: alice,
                    },
                    RoomEventKind::ParticipantAdded {
                        target_actor_id: arch.clone(),
                    },
                ],
            )
            .await
            .expect("dm join");

        let domain = MemoryDomain::new(control);

        // Team room hides private store in list, curated read, and archive search.
        let team_list = domain
            .execute(ctx(&team_room.id, &arch), MEMORY_LIST_STORES_KEY, json!({}))
            .await
            .outcome
            .expect("team list_stores")
            .output;
        assert!(team_list.contains("mem:alice:shared"));
        assert!(!team_list.contains("mem:alice:private"));

        let team_priv_read = domain
            .execute(
                ctx(&team_room.id, &arch),
                MEMORY_LIST_CURATED_KEY,
                json!({ "memory_id": "mem:alice:private" }),
            )
            .await;
        assert!(matches!(
            team_priv_read.outcome,
            Err(ActionError::RuntimeError(err)) if err.code == "forbidden"
        ));

        let team_search = domain
            .execute(
                ctx(&team_room.id, &arch),
                MEMORY_SEARCH_ARCHIVE_KEY,
                json!({ "query": "TOKEN_XYZ" }),
            )
            .await
            .outcome
            .expect("team search")
            .output;
        assert!(team_search.contains("ALICE_SHARED_TOKEN_XYZ"));
        assert!(!team_search.contains("ALICE_PRIVATE_TOKEN_XYZ"));

        // DM room sees private store cleanly.
        let dm_search = domain
            .execute(
                ctx(&dm_room.id, &arch),
                MEMORY_SEARCH_ARCHIVE_KEY,
                json!({ "query": "ALICE_PRIVATE_TOKEN_XYZ" }),
            )
            .await
            .outcome
            .expect("dm search")
            .output;
        assert!(dm_search.contains("ALICE_PRIVATE_TOKEN_XYZ"));

        // System room bypasses room visibility so global curators can access all stores.
        let sys_room = RoomId::new(SYSTEM_ROOM_ID);
        let sys_list = domain
            .execute(ctx(&sys_room, &arch), MEMORY_LIST_STORES_KEY, json!({}))
            .await
            .outcome
            .expect("sys list_stores")
            .output;
        assert!(sys_list.contains("mem:alice:private"));
        assert!(sys_list.contains("mem:alice:shared"));
    }

    #[tokio::test]
    async fn delete_curated_frees_budget_bumps_revision_and_archives_to_fts5() {
        let dir = tempdir().expect("tempdir");
        let (control, _) =
            ControlPlane::open(&dir.path().join("fathom.db"), "127.0.0.1:0").expect("open control");
        let admin = ActorId::new("admin");
        let sys_room = RoomId::new(SYSTEM_ROOM_ID);

        let store_id = MemoryId::new("mem:compact:budget");
        control
            .create_memory_store(
                &admin,
                CreateMemoryStoreRequest {
                    id: store_id.clone(),
                    name: "Budget Test".to_string(),
                    purpose: "Test delete archival".to_string(),
                    readers: MemoryReaders::AllManagedAgents,
                    room_condition: RoomVisibilityRule::Always,
                    max_entries: 1,
                    max_bytes: 1024,
                },
            )
            .expect("create store");

        control
            .upsert_memory_curated(
                &admin,
                UpsertMemoryCuratedRequest {
                    memory_id: store_id.clone(),
                    entry_key: "old_rule".to_string(),
                    content: "RETIRED_GUIDANCE_TOKEN_99".to_string(),
                },
            )
            .expect("upsert old_rule");
        let rev_before = control.snapshot().memory_revs[&store_id];

        let domain = MemoryDomain::new(control.clone());

        // Exceeds max_entries=1 while old_rule exists.
        let over = domain
            .execute(
                ctx(&sys_room, &admin),
                MEMORY_UPSERT_CURATED_KEY,
                json!({
                    "memory_id": store_id.as_str(),
                    "entry_key": "new_rule",
                    "content": "Fresh rule",
                }),
            )
            .await;
        assert!(matches!(
            over.outcome,
            Err(ActionError::InputError(err)) if err.code == "invalid_args"
        ));

        // Deleting old_rule bumps revision, frees budget slot, and indexes content into FTS5.
        domain
            .execute(
                ctx(&sys_room, &admin),
                MEMORY_DELETE_CURATED_KEY,
                json!({
                    "memory_id": store_id.as_str(),
                    "entry_key": "old_rule",
                }),
            )
            .await
            .outcome
            .expect("delete old_rule");

        let rev_after = control.snapshot().memory_revs[&store_id];
        assert_eq!(rev_after, rev_before + 1);

        domain
            .execute(
                ctx(&sys_room, &admin),
                MEMORY_UPSERT_CURATED_KEY,
                json!({
                    "memory_id": store_id.as_str(),
                    "entry_key": "new_rule",
                    "content": "Fresh rule",
                }),
            )
            .await
            .outcome
            .expect("upsert new_rule succeeds after free");

        let hits = domain
            .execute(
                ctx(&sys_room, &admin),
                MEMORY_SEARCH_ARCHIVE_KEY,
                json!({
                    "memory_id": store_id.as_str(),
                    "query": "RETIRED_GUIDANCE_TOKEN_99",
                }),
            )
            .await
            .outcome
            .expect("search archived curated")
            .output;
        assert!(hits.contains("RETIRED_GUIDANCE_TOKEN_99"));
        assert!(hits.contains("key=old_rule"));
    }

    #[tokio::test]
    async fn only_in_rooms_update_store_and_delete_store_enforce_invariants() {
        let dir = tempdir().expect("tempdir");
        let (control, _) =
            ControlPlane::open(&dir.path().join("fathom.db"), "127.0.0.1:0").expect("open control");
        let admin = ActorId::new("admin");
        let arch = ActorId::new("architect");

        let snap = control.snapshot();
        control
            .create_actor(
                &admin,
                CreateActorRequest {
                    parent_gen_id: snap.gen_id,
                    reason: "add architect".to_string(),
                    id: arch.clone(),
                    display_name: "Architect".to_string(),
                    profile: String::new(),
                    debounce_ms: 0,
                    disabled: false,
                    managed_agent: Some(UpsertManagedAgentInput {
                        soul: "Manage scoped stores.".to_string(),
                        model_profile_id: None,
                        capability_domains: BTreeSet::from(["memory".to_string()]),
                    }),
                },
            )
            .expect("create architect");

        let room_a = control
            .create_room(
                &admin,
                CreateRoomRequest {
                    id: Some(RoomId::new("room-a")),
                    title: "Room A".to_string(),
                    max_concurrent_turns: None,
                },
            )
            .expect("room_a");
        let room_b = control
            .create_room(
                &admin,
                CreateRoomRequest {
                    id: Some(RoomId::new("room-b")),
                    title: "Room B".to_string(),
                    max_concurrent_turns: None,
                },
            )
            .expect("room_b");
        let room_c = control
            .create_room(
                &admin,
                CreateRoomRequest {
                    id: Some(RoomId::new("room-c")),
                    title: "Room C".to_string(),
                    max_concurrent_turns: None,
                },
            )
            .expect("room_c");

        let domain = MemoryDomain::new(control.clone());
        let created = domain
            .execute(
                ctx(&room_a.id, &arch),
                MEMORY_CREATE_STORE_KEY,
                json!({
                    "id": "mem:multi:scoped",
                    "name": "Scoped Multi",
                    "purpose": "Initial scoped store",
                    "readers": { "kind": "actors", "actors": ["architect"] },
                    "room_condition": { "kind": "only_in_rooms", "room_ids": ["room-a", "room-b"] },
                    "max_entries": 4,
                    "max_bytes": 512,
                }),
            )
            .await
            .outcome
            .expect("create_store");
        assert!(
            created
                .output
                .contains("condition=only_in_rooms:[room-a,room-b]")
        );

        domain
            .execute(
                ctx(&room_b.id, &arch),
                MEMORY_UPSERT_CURATED_KEY,
                json!({
                    "memory_id": "mem:multi:scoped",
                    "entry_key": "k1",
                    "content": "SHARED_MULTI_ROOM_FACT",
                }),
            )
            .await
            .outcome
            .expect("upsert from room-b");

        let list_a = domain
            .execute(ctx(&room_a.id, &arch), MEMORY_LIST_STORES_KEY, json!({}))
            .await
            .outcome
            .expect("list in room-a")
            .output;
        assert!(list_a.contains("mem:multi:scoped"));
        assert!(list_a.contains("readers=actors:[architect]"));
        assert!(list_a.contains("condition=only_in_rooms:[room-a,room-b]"));

        let read_c = domain
            .execute(
                ctx(&room_c.id, &arch),
                MEMORY_LIST_CURATED_KEY,
                json!({ "memory_id": "mem:multi:scoped" }),
            )
            .await;
        assert!(matches!(
            read_c.outcome,
            Err(ActionError::RuntimeError(err)) if err.code == "forbidden"
        ));

        // Empty room_ids and shrinking max_bytes below current curated usage are rejected.
        let empty_rooms = domain
            .execute(
                ctx(&room_a.id, &arch),
                MEMORY_UPDATE_STORE_KEY,
                json!({
                    "memory_id": "mem:multi:scoped",
                    "room_condition": { "kind": "only_in_rooms", "room_ids": [] },
                }),
            )
            .await;
        assert!(matches!(
            empty_rooms.outcome,
            Err(ActionError::InputError(err)) if err.code == "invalid_args"
        ));

        let shrink_bytes = domain
            .execute(
                ctx(&room_a.id, &arch),
                MEMORY_UPDATE_STORE_KEY,
                json!({
                    "memory_id": "mem:multi:scoped",
                    "max_bytes": 4,
                }),
            )
            .await;
        assert!(matches!(
            shrink_bytes.outcome,
            Err(ActionError::InputError(err)) if err.code == "invalid_args"
        ));

        // Expanding room_condition to include room-c makes curated entries visible there.
        let updated = domain
            .execute(
                ctx(&room_a.id, &arch),
                MEMORY_UPDATE_STORE_KEY,
                json!({
                    "memory_id": "mem:multi:scoped",
                    "purpose": "Updated scoped store",
                    "room_condition": { "kind": "only_in_rooms", "room_ids": ["room-a", "room-c"] },
                }),
            )
            .await
            .outcome
            .expect("update_store expands to room-c");
        assert!(updated.output.contains("only_in_rooms:[room-a,room-c]"));

        let read_c_after = domain
            .execute(
                ctx(&room_c.id, &arch),
                MEMORY_LIST_CURATED_KEY,
                json!({ "memory_id": "mem:multi:scoped" }),
            )
            .await
            .outcome
            .expect("read from room-c after update")
            .output;
        assert!(read_c_after.contains("SHARED_MULTI_ROOM_FACT"));

        // Deleting mem:system:friction is always rejected.
        let del_friction = domain
            .execute(
                ctx(&room_a.id, &arch),
                MEMORY_DELETE_STORE_KEY,
                json!({ "memory_id": fathom_protocol::SYSTEM_FRICTION_MEMORY_ID }),
            )
            .await;
        assert!(matches!(
            del_friction.outcome,
            Err(ActionError::InputError(err)) if err.code == "invalid_args"
        ));

        // Deleting a normal store removes the store, curated entries, and its FTS5 archive.
        domain
            .execute(
                ctx(&room_a.id, &arch),
                MEMORY_DELETE_CURATED_KEY,
                json!({ "memory_id": "mem:multi:scoped", "entry_key": "k1" }),
            )
            .await
            .outcome
            .expect("archive k1 before store delete");
        domain
            .execute(
                ctx(&room_a.id, &arch),
                MEMORY_DELETE_STORE_KEY,
                json!({ "memory_id": "mem:multi:scoped" }),
            )
            .await
            .outcome
            .expect("delete_store succeeds");

        let stores_after = control.list_memory_stores(&admin).expect("list stores");
        assert!(
            !stores_after
                .iter()
                .any(|s| s.id.as_str() == "mem:multi:scoped")
        );
        let hits = control
            .search_memory_archive(
                &admin,
                "SHARED_MULTI_ROOM_FACT",
                Some(&MemoryId::new("mem:multi:scoped")),
                10,
            )
            .expect("search deleted store archive");
        assert!(hits.is_empty());
    }
}
