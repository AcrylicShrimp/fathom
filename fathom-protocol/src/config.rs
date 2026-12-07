use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::{Actor, ActorId, ManagedAgent};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfigGenerationStatus {
    PendingVerify,
    KnownGood,
    RolledBack,
}

impl ConfigGenerationStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PendingVerify => "pending_verify",
            Self::KnownGood => "known_good",
            Self::RolledBack => "rolled_back",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "pending_verify" => Some(Self::PendingVerify),
            "known_good" => Some(Self::KnownGood),
            "rolled_back" => Some(Self::RolledBack),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelApi {
    #[default]
    OpenResponses,
    Gemini,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelProfile {
    pub id: String,
    #[serde(default)]
    pub api: ModelApi,
    pub base_url: String,
    pub model: String,
    pub api_key_env: Option<String>,
    pub temperature: Option<f32>,
    pub max_tokens: Option<u32>,
    #[serde(default)]
    pub context_window: Option<u32>,
    pub reasoning_effort: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PolicyEffect {
    Allow,
    Deny,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyRule {
    pub id: String,
    pub actor_id: Option<ActorId>,
    pub action: String,
    pub resource: Option<String>,
    pub effect: PolicyEffect,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GlobalConfig {
    pub instructions: String,
    pub default_model_profile_id: String,
    #[serde(default)]
    pub router_model_profile_id: Option<String>,
    pub model_profiles: BTreeMap<String, ModelProfile>,
    pub policy_rules: Vec<PolicyRule>,
    pub max_boot_attempts: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BootConfig {
    pub listen_addr: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConfigPayload {
    pub global: GlobalConfig,
    pub boot: BootConfig,
    pub actors: BTreeMap<ActorId, Actor>,
    pub managed_agents: BTreeMap<ActorId, ManagedAgent>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConfigGeneration {
    pub gen_id: u64,
    pub parent_gen_id: u64,
    pub author_actor_id: ActorId,
    pub reason: String,
    pub status: ConfigGenerationStatus,
    pub boot_attempts: u32,
    pub payload: ConfigPayload,
    pub created_at_unix_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CommitConfigGenerationRequest {
    pub parent_gen_id: u64,
    #[serde(default)]
    pub reason: String,
    pub payload: ConfigPayload,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CommitConfigGenerationResponse {
    pub generation: ConfigGeneration,
    pub requires_restart: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RollbackConfigRequest {
    pub parent_gen_id: u64,
    pub target_gen_id: u64,
    #[serde(default)]
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ListConfigGenerationsResponse {
    pub active_gen_id: u64,
    pub generations: Vec<ConfigGeneration>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExportConfigResponse {
    pub generation: ConfigGeneration,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ApplyConfigRequest {
    pub parent_gen_id: u64,
    #[serde(default)]
    pub reason: String,
    pub payload: ConfigPayload,
}
