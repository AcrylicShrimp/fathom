mod actor;
mod config;
mod error;
mod execution;
mod health;
mod ids;
mod memory;
mod room;
mod schedule;
mod workspace;

pub use actor::{
    Actor, ActorRecord, ActorTokenMetadata, CreateActorRequest, DeleteManagedAgentRequest,
    IssueTokenRequest, IssueTokenResponse, ListActorsResponse, ListTokensResponse, ManagedAgent,
    MeResponse, UpdateActorRequest, UpsertManagedAgentInput, UpsertManagedAgentRequest,
};
pub use config::{
    ApplyConfigRequest, BootConfig, CommitConfigGenerationRequest, CommitConfigGenerationResponse,
    ConfigGeneration, ConfigGenerationStatus, ConfigPayload, ExportConfigResponse, GlobalConfig,
    ListConfigGenerationsResponse, ModelApi, ModelProfile, PolicyEffect, PolicyRule,
    RollbackConfigRequest,
};
pub use error::ApiErrorResponse;
pub use execution::{
    CancelExecutionResponse, Execution, ExecutionPayloadSlice, ListExecutionsResponse,
};
pub use health::HealthResponse;
pub use ids::{
    ActorId, EventId, ExecutionId, MemoryId, MessageId, ProjectId, RoomId,
    SYSTEM_FRICTION_MEMORY_ID, SYSTEM_ROOM_ID, ScheduleId, TokenId, WorkspaceId,
};
pub use memory::{
    AppendMemoryInboxRequest, ArchiveMemoryInboxRequest, ArchiveMemoryInboxResponse,
    CreateMemoryStoreRequest, ListMemoryCuratedResponse, ListMemoryInboxResponse,
    ListMemoryStoresResponse, MemoryArchiveHit, MemoryCuratedEntry, MemoryInboxItem, MemoryReaders,
    MemoryStore, RoomVisibilityRule, SearchMemoryResponse, UpdateMemoryStoreRequest,
    UpsertMemoryCuratedRequest,
};
pub use room::{
    AgentActivity, AgentActivityPhase, AppendRoomEventsRequest, AppendRoomEventsResponse,
    CompactRoomRequest, CompactRoomResponse, CompactionTrigger, CreateRoomRequest, ExecutionMode,
    ExecutionStatus, ListRoomEventsResponse, ListRoomsResponse, Room, RoomEvent, RoomEventKind,
    RoomMessageSearchHit, RoomStreamFrame, SearchRoomEventsResponse,
};
pub use schedule::{
    CreateScheduleRequest, ListScheduleRunsResponse, ListSchedulesResponse, Schedule, ScheduleRun,
    ScheduleRunOutcome, ScheduleSpecKind, UpdateScheduleRequest,
};
pub use workspace::{
    AttachedWorkspace, CreateProjectRequest, CreateWorkspaceRequest, ListProjectsResponse,
    ListWorkspacesResponse, Project, WORKSPACE_URI_SCHEME, Workspace, WorkspaceUri,
    format_workspace_uri, normalize_workspace_alias, parse_workspace_uri,
};

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use super::{
        Actor, ActorId, BootConfig, CompactionTrigger, ConfigPayload, EventId, GlobalConfig,
        ManagedAgent, MemoryReaders, MemoryStore, MessageId, ModelApi, ModelProfile, RoomEvent,
        RoomEventKind, RoomId, RoomVisibilityRule, WorkspaceId, format_workspace_uri,
        normalize_workspace_alias, parse_workspace_uri,
    };

    #[test]
    fn workspace_uri_parses_and_formats_valid_paths() {
        let parsed = parse_workspace_uri("workspace://Backend/src/main.rs").expect("valid uri");
        assert_eq!(parsed.alias, "backend");
        assert_eq!(parsed.subpath, "src/main.rs");
        assert_eq!(
            format_workspace_uri(&parsed.alias, &parsed.subpath),
            "workspace://backend/src/main.rs"
        );

        let root = parse_workspace_uri("workspace://backend").expect("root uri");
        assert_eq!(root.alias, "backend");
        assert_eq!(root.subpath, ".");
        assert_eq!(
            format_workspace_uri(&root.alias, &root.subpath),
            "workspace://backend"
        );
    }

    #[test]
    fn workspace_uri_rejects_traversal_and_invalid_schemes() {
        assert!(parse_workspace_uri("/etc/passwd").is_err());
        assert!(parse_workspace_uri("file:///tmp/a").is_err());
        assert!(parse_workspace_uri("workspace://backend/../secret").is_err());
        assert!(parse_workspace_uri("workspace:///src/lib.rs").is_err());
        assert!(parse_workspace_uri("workspace://backend\\src").is_err());
        assert!(normalize_workspace_alias("bad/alias").is_err());
        assert!(normalize_workspace_alias("..").is_err());
    }

    #[test]
    fn room_event_and_config_payload_round_trip_serde_json() {
        let event = RoomEvent {
            room_id: RoomId::new("room-1"),
            seq: 1,
            event_id: EventId::new("ev-1"),
            actor_id: ActorId::new("alice"),
            created_at_unix_ms: 1234,
            kind: RoomEventKind::WorkspaceAttached {
                workspace_id: WorkspaceId::new("ws-1"),
                alias: "backend".to_string(),
            },
        };
        let json = serde_json::to_string(&event).expect("serialize room event");
        let decoded: RoomEvent = serde_json::from_str(&json).expect("deserialize room event");
        assert_eq!(decoded, event);

        let msg_event = RoomEvent {
            room_id: RoomId::new("room-1"),
            seq: 2,
            event_id: EventId::new("ev-2"),
            actor_id: ActorId::new("alice"),
            created_at_unix_ms: 1235,
            kind: RoomEventKind::MessagePosted {
                message_id: MessageId::new("msg-1"),
                content: "hello".to_string(),
                in_reply_to: None,
            },
        };
        let msg_json = serde_json::to_string(&msg_event).expect("serialize message event");
        let decoded_msg: RoomEvent =
            serde_json::from_str(&msg_json).expect("deserialize message event");
        assert_eq!(decoded_msg, msg_event);

        let payload = ConfigPayload {
            global: GlobalConfig {
                instructions: "Be direct.".to_string(),
                default_model_profile_id: "local".to_string(),
                router_model_profile_id: Some("local".to_string()),
                model_profiles: BTreeMap::from([(
                    "local".to_string(),
                    ModelProfile {
                        id: "local".to_string(),
                        api: ModelApi::OpenResponses,
                        base_url: "http://127.0.0.1:8000/v1/responses".to_string(),
                        model: "Inkling-2-Mini-Unbound-oQ4e".to_string(),
                        api_key_env: Some("OMLX_API_KEY".to_string()),
                        temperature: None,
                        max_tokens: Some(4096),
                        context_window: Some(32_768),
                        reasoning_effort: Some("high".to_string()),
                    },
                )]),
                policy_rules: Vec::new(),
                max_boot_attempts: 3,
            },
            boot: BootConfig {
                listen_addr: "127.0.0.1:7700".to_string(),
            },
            actors: BTreeMap::from([(
                ActorId::new("architect"),
                Actor {
                    id: ActorId::new("architect"),
                    display_name: "Architect".to_string(),
                    profile: "Systems architect".to_string(),
                    debounce_ms: 0,
                    disabled: false,
                    created_at_unix_ms: 100,
                },
            )]),
            managed_agents: BTreeMap::from([(
                ActorId::new("architect"),
                ManagedAgent {
                    actor_id: ActorId::new("architect"),
                    soul: "Think from first principles.".to_string(),
                    model_profile_id: None,
                    capability_domains: BTreeSet::from(["fs".to_string(), "shell".to_string()]),
                },
            )]),
        };
        let payload_json = serde_json::to_string(&payload).expect("serialize payload");
        let decoded_payload: ConfigPayload =
            serde_json::from_str(&payload_json).expect("deserialize payload");
        assert_eq!(decoded_payload, payload);

        let store = MemoryStore {
            id: "mem:alice:private".into(),
            name: "Alice Private".to_string(),
            purpose: "Private notes".to_string(),
            readers: MemoryReaders::AllManagedAgents,
            room_condition: RoomVisibilityRule::OnlyWhenSoleExternalActor {
                actor_id: ActorId::new("alice"),
            },
            max_entries: 64,
            max_bytes: 16_384,
            created_at_unix_ms: 100,
        };
        let store_json = serde_json::to_string(&store).expect("serialize memory store");
        let decoded_store: MemoryStore =
            serde_json::from_str(&store_json).expect("deserialize memory store");
        assert_eq!(decoded_store, store);

        let compacted = RoomEvent {
            room_id: RoomId::new("room-1"),
            seq: 2,
            event_id: EventId::new("ev-2"),
            actor_id: ActorId::new("architect"),
            created_at_unix_ms: 5678,
            kind: RoomEventKind::AgentCompacted {
                agent_id: ActorId::new("architect"),
                compacted_through_seq: 1,
                dropped_entries: 4,
                summary_chars: 120,
                trigger: CompactionTrigger::Manual,
                fallback_drop: false,
            },
        };
        let compacted_json = serde_json::to_string(&compacted).expect("serialize compacted event");
        let decoded_compacted: RoomEvent =
            serde_json::from_str(&compacted_json).expect("deserialize compacted event");
        assert_eq!(decoded_compacted, compacted);
        assert_eq!(
            CompactionTrigger::parse(CompactionTrigger::SelfRequested.as_str()),
            Some(CompactionTrigger::SelfRequested)
        );
    }
}
