use std::collections::BTreeSet;

use anyhow::Result;
use fathom_protocol::{
    Actor, ActorId, CommitConfigGenerationRequest, ManagedAgent, ModelProvider, Room,
    RoomEventKind, RoomId, build_profiles_from_catalog,
};

use crate::api::FathomClient;
use crate::util::now_unix_ms;

pub const STARTER_AGENT_ID: &str = "fathom";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StarterBootstrapConfig {
    pub provider: ModelProvider,
    pub model: String,
    pub default_reasoning_effort: Option<String>,
    pub context_window: Option<u32>,
    pub sync_catalog: bool,
}

/// Provisions `provider`, catalog-derived `model_profiles`, starter `@fathom` agent, and `#lobby`.
pub async fn bootstrap_server_with_starter_agent(
    client: &FathomClient,
    cfg: &StarterBootstrapConfig,
) -> Result<Room> {
    let exported = client.export_config().await?;
    let mut payload = exported.generation.payload;
    let gen_id = exported.generation.gen_id;

    payload
        .global
        .model_providers
        .insert(cfg.provider.id.clone(), cfg.provider.clone());
    payload.global.default_model_profile_id = "default".to_string();
    payload.global.router_model_profile_id = Some("router".to_string());
    payload.global.model_profiles = build_profiles_from_catalog(
        &cfg.provider.id,
        &cfg.model,
        None,
        cfg.default_reasoning_effort.as_deref(),
        None,
        None,
        cfg.context_window,
    );

    let starter_id = ActorId::new(STARTER_AGENT_ID);
    let starter_soul = concat!(
        "You are `@fathom`, the user's primary coordinator and assistant in `#lobby`.\n",
        "- You have `harness`, `history`, `memory`, `filesystem`, and `shell` domains.\n",
        "- Before creating teammates or rooms for a multi-room workflow, design the room topology, static vs mutable state boundaries (`soul` vs scoped `MemoryStore`s using `only_in_rooms` with clear key/reset conventions in `purpose`), and required `capability_domains` (`memory`, `history`, etc.).\n",
        "- Help the user directly OR use `harness__*` tools and `room__post_message` (optional `room_id` for rooms you participate in) to orchestrate workflows, attach workspaces (`workspace://...`), schedule tasks/curators, or adjust prompts and models.\n",
        "- Always confirm with concrete tool outputs before claiming state changed, and keep replies concise."
    )
    .to_string();

    if !payload.actors.contains_key(&starter_id) {
        payload.actors.insert(
            starter_id.clone(),
            Actor {
                id: starter_id.clone(),
                display_name: "Fathom".to_string(),
                profile: "Harness coordinator and general assistant".to_string(),
                debounce_ms: 0,
                disabled: false,
                created_at_unix_ms: now_unix_ms(),
            },
        );
    }
    payload.managed_agents.insert(
        starter_id.clone(),
        ManagedAgent {
            actor_id: starter_id.clone(),
            soul: starter_soul,
            model_profile_id: None,
            capability_domains: BTreeSet::from([
                "filesystem".to_string(),
                "harness".to_string(),
                "history".to_string(),
                "memory".to_string(),
                "shell".to_string(),
            ]),
        },
    );

    let committed = client
        .commit_config_generation(&CommitConfigGenerationRequest {
            parent_gen_id: gen_id,
            reason: "setup wizard: configure model provider and starter @fathom agent".to_string(),
            payload,
        })
        .await?;

    if cfg.sync_catalog
        && let Ok(sync_resp) = client.sync_provider_catalog(&cfg.provider.id, false).await
        && let Some(spec) = sync_resp
            .catalog
            .models
            .iter()
            .find(|m| m.id == cfg.model.trim())
    {
        let enriched_profiles = build_profiles_from_catalog(
            &cfg.provider.id,
            &cfg.model,
            Some(spec),
            cfg.default_reasoning_effort.as_deref(),
            None,
            None,
            cfg.context_window,
        );
        if enriched_profiles != committed.generation.payload.global.model_profiles {
            let mut next_payload = committed.generation.payload;
            next_payload.global.model_profiles = enriched_profiles;
            let _ = client
                .commit_config_generation(&CommitConfigGenerationRequest {
                    parent_gen_id: committed.generation.gen_id,
                    reason: "setup wizard: apply synced catalog model specs".to_string(),
                    payload: next_payload,
                })
                .await?;
        }
    }

    let lobby_id = RoomId::new("lobby");
    let room = match client.get_room(&lobby_id).await? {
        Some(existing) => existing,
        None => client.create_room(Some(lobby_id.clone()), "Lobby").await?,
    };

    let admin_id = ActorId::new("admin");
    let mut additions = Vec::new();
    if !room.participants.contains(&admin_id) {
        additions.push(RoomEventKind::ParticipantAdded {
            target_actor_id: admin_id,
        });
    }
    if !room.participants.contains(&starter_id) {
        additions.push(RoomEventKind::ParticipantAdded {
            target_actor_id: starter_id,
        });
    }
    if !additions.is_empty() {
        let _ = client.append_room_events(&room.id, additions).await?;
    }

    let refreshed = client.get_room(&room.id).await?.unwrap_or(room);
    Ok(refreshed)
}
