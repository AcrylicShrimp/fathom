use std::collections::BTreeMap;
use std::net::SocketAddr;

use fathom_protocol::{
    Actor, ActorId, BootConfig, ConfigGeneration, ConfigGenerationStatus, ConfigPayload,
    GlobalConfig, MemoryId, ModelApi, ModelProfile, ModelProvider,
};

use crate::error::AppError;
use crate::util::now_unix_ms;

pub const DEFAULT_ADMIN_ACTOR_ID: &str = "admin";
pub const DEFAULT_MODEL_PROVIDER_ID: &str = "local";
pub const DEFAULT_MODEL_PROFILE_ID: &str = "default";
pub const DEFAULT_ROUTER_MODEL_PROFILE_ID: &str = "router";
pub const DEFAULT_MAX_BOOT_ATTEMPTS: u32 = 3;

#[derive(Debug, Clone)]
pub struct ConfigSnapshot {
    pub gen_id: u64,
    pub parent_gen_id: u64,
    pub status: ConfigGenerationStatus,
    pub payload: ConfigPayload,
    pub global_rev: u64,
    pub actor_revs: BTreeMap<ActorId, u64>,
    pub managed_agent_revs: BTreeMap<ActorId, u64>,
    pub memory_revs: BTreeMap<MemoryId, u64>,
}

pub fn default_genesis_payload(listen_addr: &str) -> ConfigPayload {
    let now = now_unix_ms();
    let admin_id = ActorId::new(DEFAULT_ADMIN_ACTOR_ID);

    let mut model_providers = BTreeMap::new();
    model_providers.insert(
        DEFAULT_MODEL_PROVIDER_ID.to_string(),
        ModelProvider {
            id: DEFAULT_MODEL_PROVIDER_ID.to_string(),
            api: ModelApi::OpenResponses,
            base_url: "http://127.0.0.1:8000/v1/responses".to_string(),
            api_key_env: None,
            catalog_provider: None,
        },
    );

    let mut model_profiles = BTreeMap::new();
    model_profiles.insert(
        DEFAULT_MODEL_PROFILE_ID.to_string(),
        ModelProfile {
            id: DEFAULT_MODEL_PROFILE_ID.to_string(),
            provider_id: DEFAULT_MODEL_PROVIDER_ID.to_string(),
            model: "default-model".to_string(),
            temperature: Some(0.2),
            max_tokens: None,
            context_window: Some(32_768),
            reasoning_effort: Some("high".to_string()),
        },
    );
    model_profiles.insert(
        DEFAULT_ROUTER_MODEL_PROFILE_ID.to_string(),
        ModelProfile {
            id: DEFAULT_ROUTER_MODEL_PROFILE_ID.to_string(),
            provider_id: DEFAULT_MODEL_PROVIDER_ID.to_string(),
            model: "default-model".to_string(),
            temperature: Some(0.0),
            max_tokens: Some(512),
            context_window: Some(32_768),
            reasoning_effort: Some("low".to_string()),
        },
    );

    let mut actors = BTreeMap::new();
    actors.insert(
        admin_id.clone(),
        Actor {
            id: admin_id,
            display_name: "Admin".to_string(),
            profile: "Harness administrator".to_string(),
            debounce_ms: 1500,
            disabled: false,
            created_at_unix_ms: now,
        },
    );

    ConfigPayload {
        global: GlobalConfig {
            instructions: concat!(
                "Operate cleanly, deterministically, and transparently.\n",
                "Group chat norms:\n",
                "- Call `room__post_message` ONLY when contributing new information, taking ownership, making a decision, reporting concrete results, or asking a blocking question.\n",
                "- Never post empty acknowledgments, thanks, or closing chatter (`noted`, `thanks`, `sounds good`, `closing the loop`) — call `room__pass` instead.\n",
                "- Mention specific peers naturally with `@actor_id` in message text when addressing or handing off to them."
            ).to_string(),
            default_model_profile_id: DEFAULT_MODEL_PROFILE_ID.to_string(),
            router_model_profile_id: Some(DEFAULT_ROUTER_MODEL_PROFILE_ID.to_string()),
            model_providers,
            model_profiles,
            policy_rules: Vec::new(),
            max_boot_attempts: DEFAULT_MAX_BOOT_ATTEMPTS,
        },
        boot: BootConfig {
            listen_addr: listen_addr.to_string(),
        },
        actors,
        managed_agents: BTreeMap::new(),
    }
}

pub fn validate_config_payload(payload: &ConfigPayload) -> Result<(), AppError> {
    if payload.global.max_boot_attempts == 0 {
        return Err(AppError::BadRequest(
            "global.max_boot_attempts must be at least 1".to_string(),
        ));
    }

    if payload.boot.listen_addr.trim().is_empty()
        || payload
            .boot
            .listen_addr
            .trim()
            .parse::<SocketAddr>()
            .is_err()
    {
        return Err(AppError::BadRequest(format!(
            "boot.listen_addr `{}` must be a valid SocketAddr",
            payload.boot.listen_addr
        )));
    }

    let default_profile_id = payload.global.default_model_profile_id.trim();
    if default_profile_id.is_empty()
        || !payload
            .global
            .model_profiles
            .contains_key(default_profile_id)
    {
        return Err(AppError::BadRequest(format!(
            "global.default_model_profile_id `{default_profile_id}` does not exist in global.model_profiles"
        )));
    }
    if let Some(raw_router_profile_id) = payload.global.router_model_profile_id.as_deref() {
        let router_profile_id = raw_router_profile_id.trim();
        if router_profile_id.is_empty()
            || !payload
                .global
                .model_profiles
                .contains_key(router_profile_id)
        {
            return Err(AppError::BadRequest(format!(
                "global.router_model_profile_id `{raw_router_profile_id}` does not exist in global.model_profiles"
            )));
        }
    }

    for (key, provider) in &payload.global.model_providers {
        if key.trim().is_empty() || key != &provider.id {
            return Err(AppError::BadRequest(format!(
                "model provider key `{key}` must match provider.id `{}` and be non-empty",
                provider.id
            )));
        }
        if provider.base_url.trim().is_empty() {
            return Err(AppError::BadRequest(format!(
                "model provider `{key}` must specify non-empty base_url"
            )));
        }
    }

    for (key, profile) in &payload.global.model_profiles {
        if key.trim().is_empty() || key != &profile.id {
            return Err(AppError::BadRequest(format!(
                "model profile key `{key}` must match profile.id `{}` and be non-empty",
                profile.id
            )));
        }
        if profile.model.trim().is_empty() {
            return Err(AppError::BadRequest(format!(
                "model profile `{key}` must specify non-empty model"
            )));
        }
        if !payload
            .global
            .model_providers
            .contains_key(&profile.provider_id)
        {
            return Err(AppError::BadRequest(format!(
                "model profile `{key}` references unknown provider_id `{}`",
                profile.provider_id
            )));
        }
        if profile.context_window == Some(0) {
            return Err(AppError::BadRequest(format!(
                "model profile `{key}` context_window must be greater than 0"
            )));
        }
    }

    for (actor_id, actor) in &payload.actors {
        if actor_id.as_str().trim().is_empty() || actor_id != &actor.id {
            return Err(AppError::BadRequest(format!(
                "actor map key `{actor_id}` must match actor.id `{}` and be non-empty",
                actor.id
            )));
        }
        if actor.display_name.trim().is_empty() {
            return Err(AppError::BadRequest(format!(
                "actor `{actor_id}` must have a non-empty display_name"
            )));
        }
    }

    for (actor_id, agent) in &payload.managed_agents {
        if actor_id != &agent.actor_id {
            return Err(AppError::BadRequest(format!(
                "managed_agents map key `{actor_id}` must match managed_agent.actor_id `{}`",
                agent.actor_id
            )));
        }
        if !payload.actors.contains_key(actor_id) {
            return Err(AppError::BadRequest(format!(
                "managed agent `{actor_id}` references missing actor `{actor_id}`"
            )));
        }
        if let Some(model_profile_id) = agent.model_profile_id.as_deref()
            && !payload.global.model_profiles.contains_key(model_profile_id)
        {
            return Err(AppError::BadRequest(format!(
                "managed agent `{actor_id}` references unknown model_profile_id `{model_profile_id}`"
            )));
        }
    }

    Ok(())
}

pub fn requires_restart(previous: &BootConfig, next: &BootConfig) -> bool {
    previous != next
}

pub fn compile_snapshot(
    previous: Option<&ConfigSnapshot>,
    generation: &ConfigGeneration,
    memory_revs: BTreeMap<MemoryId, u64>,
) -> ConfigSnapshot {
    let global_rev = match previous {
        Some(prev) if prev.payload.global == generation.payload.global => prev.global_rev,
        Some(prev) => prev.global_rev + 1,
        None => 1,
    };

    let mut actor_revs = BTreeMap::new();
    for (actor_id, actor) in &generation.payload.actors {
        let rev = match previous.and_then(|prev| {
            prev.payload
                .actors
                .get(actor_id)
                .map(|old| (old, prev.actor_revs.get(actor_id).copied().unwrap_or(1)))
        }) {
            Some((old, old_rev)) if old == actor => old_rev,
            Some((_, old_rev)) => old_rev + 1,
            None => previous.map_or(1, |prev| prev.gen_id + 1),
        };
        actor_revs.insert(actor_id.clone(), rev);
    }

    let mut managed_agent_revs = BTreeMap::new();
    for (actor_id, agent) in &generation.payload.managed_agents {
        let rev = match previous.and_then(|prev| {
            prev.payload.managed_agents.get(actor_id).map(|old| {
                (
                    old,
                    prev.managed_agent_revs.get(actor_id).copied().unwrap_or(1),
                )
            })
        }) {
            Some((old, old_rev)) if old == agent => old_rev,
            Some((_, old_rev)) => old_rev + 1,
            None => previous.map_or(1, |prev| prev.gen_id + 1),
        };
        managed_agent_revs.insert(actor_id.clone(), rev);
    }

    ConfigSnapshot {
        gen_id: generation.gen_id,
        parent_gen_id: generation.parent_gen_id,
        status: generation.status,
        payload: generation.payload.clone(),
        global_rev,
        actor_revs,
        managed_agent_revs,
        memory_revs,
    }
}
