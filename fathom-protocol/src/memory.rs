use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::{ActorId, MemoryId, RoomId};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "actors", rename_all = "snake_case")]
pub enum MemoryReaders {
    AllManagedAgents,
    Actors(BTreeSet<ActorId>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RoomVisibilityRule {
    Always,
    WhenParticipantPresent { actor_id: ActorId },
    OnlyWhenSoleExternalActor { actor_id: ActorId },
    OnlyInRooms { room_ids: BTreeSet<RoomId> },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryStore {
    pub id: MemoryId,
    pub name: String,
    pub purpose: String,
    pub readers: MemoryReaders,
    pub room_condition: RoomVisibilityRule,
    pub max_entries: usize,
    pub max_bytes: usize,
    pub created_at_unix_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryInboxItem {
    pub id: String,
    pub memory_id: MemoryId,
    pub author_actor_id: ActorId,
    pub source_room_id: Option<RoomId>,
    pub content: String,
    pub metadata_json: String,
    pub created_at_unix_ms: i64,
    pub archived_at_unix_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryCuratedEntry {
    pub memory_id: MemoryId,
    pub entry_key: String,
    pub content: String,
    pub updated_by: ActorId,
    pub updated_at_unix_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryArchiveHit {
    pub archive_id: String,
    pub memory_id: MemoryId,
    pub entry_key: String,
    pub content: String,
    pub archived_at_unix_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateMemoryStoreRequest {
    pub id: MemoryId,
    pub name: String,
    pub purpose: String,
    pub readers: MemoryReaders,
    pub room_condition: RoomVisibilityRule,
    pub max_entries: usize,
    pub max_bytes: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct UpdateMemoryStoreRequest {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub purpose: Option<String>,
    #[serde(default)]
    pub readers: Option<MemoryReaders>,
    #[serde(default)]
    pub room_condition: Option<RoomVisibilityRule>,
    #[serde(default)]
    pub max_entries: Option<usize>,
    #[serde(default)]
    pub max_bytes: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListMemoryStoresResponse {
    pub stores: Vec<MemoryStore>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppendMemoryInboxRequest {
    pub memory_id: MemoryId,
    pub source_room_id: Option<RoomId>,
    pub content: String,
    #[serde(default = "default_empty_json_object")]
    pub metadata_json: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListMemoryInboxResponse {
    pub items: Vec<MemoryInboxItem>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpsertMemoryCuratedRequest {
    pub memory_id: MemoryId,
    pub entry_key: String,
    pub content: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListMemoryCuratedResponse {
    pub entries: Vec<MemoryCuratedEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveMemoryInboxRequest {
    pub memory_id: MemoryId,
    pub item_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveMemoryInboxResponse {
    pub archived_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchMemoryResponse {
    pub hits: Vec<MemoryArchiveHit>,
}

fn default_empty_json_object() -> String {
    "{}".to_string()
}
