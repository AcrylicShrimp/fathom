use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::{ActorId, TokenId};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Actor {
    pub id: ActorId,
    pub display_name: String,
    pub profile: String,
    pub debounce_ms: u64,
    pub disabled: bool,
    pub created_at_unix_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagedAgent {
    pub actor_id: ActorId,
    pub soul: String,
    pub model_profile_id: Option<String>,
    pub capability_domains: BTreeSet<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActorRecord {
    pub actor: Actor,
    pub managed_agent: Option<ManagedAgent>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActorTokenMetadata {
    pub token_id: TokenId,
    pub actor_id: ActorId,
    pub label: String,
    pub created_at_unix_ms: i64,
    pub revoked_at_unix_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateActorRequest {
    pub parent_gen_id: u64,
    #[serde(default)]
    pub reason: String,
    pub id: ActorId,
    pub display_name: String,
    #[serde(default)]
    pub profile: String,
    #[serde(default)]
    pub debounce_ms: u64,
    #[serde(default)]
    pub disabled: bool,
    pub managed_agent: Option<UpsertManagedAgentInput>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateActorRequest {
    pub parent_gen_id: u64,
    #[serde(default)]
    pub reason: String,
    pub display_name: Option<String>,
    pub profile: Option<String>,
    pub debounce_ms: Option<u64>,
    pub disabled: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpsertManagedAgentInput {
    #[serde(default)]
    pub soul: String,
    pub model_profile_id: Option<String>,
    #[serde(default)]
    pub capability_domains: BTreeSet<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpsertManagedAgentRequest {
    pub parent_gen_id: u64,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub soul: String,
    pub model_profile_id: Option<String>,
    #[serde(default)]
    pub capability_domains: BTreeSet<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteManagedAgentRequest {
    pub parent_gen_id: u64,
    #[serde(default)]
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueTokenRequest {
    pub actor_id: ActorId,
    #[serde(default)]
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueTokenResponse {
    pub metadata: ActorTokenMetadata,
    pub token: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListActorsResponse {
    pub gen_id: u64,
    pub actors: Vec<ActorRecord>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListTokensResponse {
    pub tokens: Vec<ActorTokenMetadata>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MeResponse {
    pub actor: Actor,
    pub managed_agent: Option<ManagedAgent>,
    pub active_gen_id: u64,
}
