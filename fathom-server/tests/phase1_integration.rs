use std::collections::BTreeSet;
use std::time::Duration;

use fathom_protocol::{
    ActorId, AppendMemoryInboxRequest, AppendRoomEventsRequest, AppendRoomEventsResponse,
    ArchiveMemoryInboxRequest, CommitConfigGenerationRequest, CommitConfigGenerationResponse,
    ConfigGenerationStatus, CreateActorRequest, CreateMemoryStoreRequest, CreateRoomRequest,
    CreateScheduleRequest, CreateWorkspaceRequest, HealthResponse, IssueTokenRequest,
    IssueTokenResponse, ListConfigGenerationsResponse, ListMemoryStoresResponse, MeResponse,
    MemoryId, MemoryReaders, PolicyEffect, PolicyRule, Room, RoomEventKind, RoomId,
    RoomStreamFrame, RoomVisibilityRule, SYSTEM_FRICTION_MEMORY_ID, SYSTEM_ROOM_ID,
    ScheduleSpecKind, SearchMemoryResponse, UpdateActorRequest, UpdateScheduleRequest,
    UpsertManagedAgentInput, UpsertManagedAgentRequest, UpsertMemoryCuratedRequest, WorkspaceId,
};
use futures_util::StreamExt;
use tempfile::tempdir;

use fathom_server::{ControlPlane, ServerOptions, start_server};

#[test]
fn bootstrap_is_idempotent_and_issues_token_once() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("fathom.db");

    let (control1, token1) = ControlPlane::open(&db_path, "127.0.0.1:0").expect("first open");
    let token1 = token1.expect("first boot issues admin token");
    let snap1 = control1.snapshot();
    assert_eq!(snap1.gen_id, 1);
    assert_eq!(snap1.parent_gen_id, 0);
    assert_eq!(snap1.status, ConfigGenerationStatus::KnownGood);
    assert!(snap1.payload.actors.contains_key(&ActorId::new("admin")));

    let sys_room = control1
        .get_room(&ActorId::new("admin"), &RoomId::new(SYSTEM_ROOM_ID))
        .expect("system room exists");
    assert_eq!(sys_room.id.as_str(), SYSTEM_ROOM_ID);

    let stores = control1
        .list_memory_stores(&ActorId::new("admin"))
        .expect("memory stores");
    assert!(
        stores
            .iter()
            .any(|s| s.id.as_str() == SYSTEM_FRICTION_MEMORY_ID)
    );

    assert_eq!(
        control1.authenticate_token(&token1).expect("auth works"),
        ActorId::new("admin")
    );
    drop(control1);

    let (_control2, token2) = ControlPlane::open(&db_path, "127.0.0.1:0").expect("second open");
    assert!(token2.is_none());
}

#[test]
fn config_snapshot_revisions_and_optimistic_locking_work() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("fathom.db");
    let (control, _token) = ControlPlane::open(&db_path, "127.0.0.1:0").expect("open");
    let admin = ActorId::new("admin");

    let (_, gen2) = control
        .create_actor(
            &admin,
            CreateActorRequest {
                parent_gen_id: 1,
                reason: "add architect".to_string(),
                id: ActorId::new("architect"),
                display_name: "Architect".to_string(),
                profile: "Systems".to_string(),
                debounce_ms: 0,
                disabled: false,
                managed_agent: Some(UpsertManagedAgentInput {
                    soul: "Be rigorous.".to_string(),
                    model_profile_id: None,
                    capability_domains: BTreeSet::from(["fs".to_string()]),
                }),
            },
        )
        .expect("create architect");
    assert_eq!(gen2.gen_id, 2);

    let (_, gen3) = control
        .create_actor(
            &admin,
            CreateActorRequest {
                parent_gen_id: 2,
                reason: "add reviewer".to_string(),
                id: ActorId::new("reviewer"),
                display_name: "Reviewer".to_string(),
                profile: "Code review".to_string(),
                debounce_ms: 0,
                disabled: false,
                managed_agent: Some(UpsertManagedAgentInput {
                    soul: "Check edge cases.".to_string(),
                    model_profile_id: None,
                    capability_domains: BTreeSet::new(),
                }),
            },
        )
        .expect("create reviewer");
    assert_eq!(gen3.gen_id, 3);

    let snap_before = control.snapshot();
    let admin_rev_before = snap_before.actor_revs[&admin];
    let reviewer_agent_rev_before = snap_before.managed_agent_revs[&ActorId::new("reviewer")];
    let arch_agent_rev_before = snap_before.managed_agent_revs[&ActorId::new("architect")];

    let stale = control.update_actor(
        &admin,
        &ActorId::new("architect"),
        UpdateActorRequest {
            parent_gen_id: 1,
            reason: "stale parent".to_string(),
            display_name: Some("Old".to_string()),
            profile: None,
            debounce_ms: None,
            disabled: None,
        },
    );
    assert!(matches!(
        stale,
        Err(fathom_server::error::AppError::Conflict {
            current_gen_id: Some(3),
            ..
        })
    ));

    let (_, gen4) = control
        .upsert_managed_agent(
            &admin,
            &ActorId::new("architect"),
            UpsertManagedAgentRequest {
                parent_gen_id: 3,
                reason: "tune architect soul".to_string(),
                soul: "Be maximally concise and rigorous.".to_string(),
                model_profile_id: None,
                capability_domains: BTreeSet::from(["fs".to_string(), "shell".to_string()]),
            },
        )
        .expect("update architect soul");
    assert_eq!(gen4.gen_id, 4);

    let snap_after = control.snapshot();
    assert_eq!(snap_after.actor_revs[&admin], admin_rev_before);
    assert_eq!(
        snap_after.managed_agent_revs[&ActorId::new("reviewer")],
        reviewer_agent_rev_before
    );
    assert_eq!(
        snap_after.managed_agent_revs[&ActorId::new("architect")],
        arch_agent_rev_before + 1
    );
}

#[tokio::test]
async fn boot_watchdog_rolls_back_after_max_attempts_and_emits_system_event() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("fathom.db");

    let started = start_server(ServerOptions::new(
        db_path.clone(),
        "127.0.0.1:0".parse().expect("addr"),
    ))
    .await
    .expect("start genesis server");
    let admin = ActorId::new("admin");

    let mut broken_payload = started.control.snapshot().payload.clone();
    broken_payload.boot.listen_addr = "192.0.2.1:65432".to_string();
    let committed = started
        .control
        .commit_config_generation(
            &admin,
            CommitConfigGenerationRequest {
                parent_gen_id: 1,
                reason: "bad bind port".to_string(),
                payload: broken_payload,
            },
        )
        .expect("commit broken boot config");
    assert!(committed.requires_restart);
    assert_eq!(committed.generation.gen_id, 2);
    assert_eq!(
        committed.generation.status,
        ConfigGenerationStatus::PendingVerify
    );
    drop(started);

    for expected_attempt in 1..=3 {
        let res = start_server(ServerOptions::new(
            db_path.clone(),
            "127.0.0.1:0".parse().expect("addr"),
        ))
        .await;
        assert!(res.is_err(), "attempt {expected_attempt} must fail bind");
    }

    let recovered = start_server(ServerOptions::new(
        db_path.clone(),
        "127.0.0.1:0".parse().expect("addr"),
    ))
    .await
    .expect("4th attempt must trigger automatic rollback and bind cleanly");

    let gens = recovered
        .control
        .list_config_generations(&admin)
        .expect("list generations");
    assert_eq!(gens.active_gen_id, 3);
    let gen2 = gens
        .generations
        .iter()
        .find(|g| g.gen_id == 2)
        .expect("gen 2 exists");
    assert_eq!(gen2.status, ConfigGenerationStatus::RolledBack);

    let gen3 = gens
        .generations
        .iter()
        .find(|g| g.gen_id == 3)
        .expect("gen 3 exists");
    assert_eq!(gen3.status, ConfigGenerationStatus::KnownGood);
    assert_eq!(gen3.parent_gen_id, 2);
    assert_eq!(gen3.payload.boot.listen_addr, "127.0.0.1:0");

    let sys_events = recovered
        .control
        .list_room_events(&admin, &RoomId::new(SYSTEM_ROOM_ID), 0, 100)
        .expect("system events");
    assert!(sys_events.iter().any(|ev| matches!(
        &ev.kind,
        RoomEventKind::ConfigRollback {
            rolled_back_gen_id: 2,
            restored_gen_id: 1,
            ..
        }
    )));

    let friction = recovered
        .control
        .list_memory_inbox(&admin, &MemoryId::new(SYSTEM_FRICTION_MEMORY_ID), false)
        .expect("friction inbox");
    assert_eq!(friction.len(), 1);
    assert!(friction[0].content.contains("boot_config_rollback"));
}

#[tokio::test]
async fn room_atomic_batch_alias_collision_and_reattach() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("fathom.db");
    let (control, _token) = ControlPlane::open(&db_path, "127.0.0.1:0").expect("open");
    let admin = ActorId::new("admin");

    control
        .create_actor(
            &admin,
            CreateActorRequest {
                parent_gen_id: 1,
                reason: "add alice".to_string(),
                id: ActorId::new("alice"),
                display_name: "Alice".to_string(),
                profile: "Engineer".to_string(),
                debounce_ms: 1500,
                disabled: false,
                managed_agent: None,
            },
        )
        .expect("create alice");

    let ws1 = control
        .create_workspace(
            &admin,
            CreateWorkspaceRequest {
                id: Some(WorkspaceId::new("ws-1")),
                project_id: None,
                name: "Backend".to_string(),
                root_path: dir.path().to_string_lossy().to_string(),
            },
        )
        .expect("ws1");
    let ws2 = control
        .create_workspace(
            &admin,
            CreateWorkspaceRequest {
                id: Some(WorkspaceId::new("ws-2")),
                project_id: None,
                name: "Backend Fork".to_string(),
                root_path: dir.path().to_string_lossy().to_string(),
            },
        )
        .expect("ws2");

    let room = control
        .create_room(
            &admin,
            CreateRoomRequest {
                id: Some(RoomId::new("room-a")),
                title: "Engineering".to_string(),
                max_concurrent_turns: None,
            },
        )
        .expect("create room");

    let batch = control
        .append_room_events(
            &admin,
            &room.id,
            vec![
                RoomEventKind::WorkspaceAttached {
                    workspace_id: ws1.id.clone(),
                    alias: "Backend".to_string(),
                },
                RoomEventKind::ParticipantAdded {
                    target_actor_id: ActorId::new("alice"),
                },
            ],
        )
        .await
        .expect("atomic batch");
    assert_eq!(batch.len(), 2);
    assert_eq!(batch[0].seq, 1);
    assert_eq!(batch[1].seq, 2);

    let collision = control
        .append_room_events(
            &admin,
            &room.id,
            vec![
                RoomEventKind::ParticipantAdded {
                    target_actor_id: admin.clone(),
                },
                RoomEventKind::WorkspaceAttached {
                    workspace_id: ws2.id.clone(),
                    alias: "backend".to_string(),
                },
            ],
        )
        .await;
    assert!(matches!(
        collision,
        Err(fathom_server::error::AppError::Conflict { .. })
    ));

    let fetched = control.get_room(&admin, &room.id).expect("get room");
    assert!(!fetched.participants.contains(&admin));
    assert_eq!(fetched.last_seq, 2);

    control
        .append_room_events(
            &admin,
            &room.id,
            vec![
                RoomEventKind::WorkspaceDetached {
                    workspace_id: ws1.id.clone(),
                    alias: "backend".to_string(),
                },
                RoomEventKind::WorkspaceAttached {
                    workspace_id: ws2.id.clone(),
                    alias: "backend".to_string(),
                },
            ],
        )
        .await
        .expect("detach then reattach same alias");

    let fetched = control.get_room(&admin, &room.id).expect("get room");
    assert_eq!(fetched.workspaces["backend"].workspace_id, ws2.id);
}

#[tokio::test]
async fn memory_store_budgets_fts5_and_sole_external_actor_privacy_invariant() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("fathom.db");
    let (control, _token) = ControlPlane::open(&db_path, "127.0.0.1:0").expect("open");
    let admin = ActorId::new("admin");

    for (id, name, managed) in [
        ("alice", "Alice", false),
        ("bob", "Bob", false),
        ("ci_script", "CI", false),
        ("architect", "Architect", true),
        ("reviewer", "Reviewer", true),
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
                        soul: "Help".to_string(),
                        model_profile_id: None,
                        capability_domains: BTreeSet::new(),
                    }),
                },
            )
            .expect("create actor");
    }

    control
        .create_memory_store(
            &admin,
            CreateMemoryStoreRequest {
                id: MemoryId::new("mem:alice:private"),
                name: "Alice Private".to_string(),
                purpose: "Private notes".to_string(),
                readers: MemoryReaders::AllManagedAgents,
                room_condition: RoomVisibilityRule::OnlyWhenSoleExternalActor {
                    actor_id: ActorId::new("alice"),
                },
                max_entries: 2,
                max_bytes: 40,
            },
        )
        .expect("private store");

    control
        .create_memory_store(
            &admin,
            CreateMemoryStoreRequest {
                id: MemoryId::new("mem:alice:shared"),
                name: "Alice Shared".to_string(),
                purpose: "Working style".to_string(),
                readers: MemoryReaders::AllManagedAgents,
                room_condition: RoomVisibilityRule::WhenParticipantPresent {
                    actor_id: ActorId::new("alice"),
                },
                max_entries: 16,
                max_bytes: 4096,
            },
        )
        .expect("shared store");

    control
        .upsert_memory_curated(
            &admin,
            UpsertMemoryCuratedRequest {
                memory_id: MemoryId::new("mem:alice:private"),
                entry_key: "k1".to_string(),
                content: "secret1".to_string(),
            },
        )
        .expect("k1");
    control
        .upsert_memory_curated(
            &admin,
            UpsertMemoryCuratedRequest {
                memory_id: MemoryId::new("mem:alice:private"),
                entry_key: "k2".to_string(),
                content: "secret2".to_string(),
            },
        )
        .expect("k2");
    let over_entries = control.upsert_memory_curated(
        &admin,
        UpsertMemoryCuratedRequest {
            memory_id: MemoryId::new("mem:alice:private"),
            entry_key: "k3".to_string(),
            content: "s".to_string(),
        },
    );
    assert!(matches!(
        over_entries,
        Err(fathom_server::error::AppError::BadRequest(_))
    ));
    let over_bytes = control.upsert_memory_curated(
        &admin,
        UpsertMemoryCuratedRequest {
            memory_id: MemoryId::new("mem:alice:private"),
            entry_key: "k2".to_string(),
            content: "x".repeat(50),
        },
    );
    assert!(matches!(
        over_bytes,
        Err(fathom_server::error::AppError::BadRequest(_))
    ));

    let inbox_item = control
        .append_memory_inbox(
            &admin,
            AppendMemoryInboxRequest {
                memory_id: MemoryId::new("mem:alice:shared"),
                source_room_id: None,
                content: "Prefer concise Rust patches without boilerplate".to_string(),
                metadata_json: "{}".to_string(),
            },
        )
        .expect("append inbox");
    let archived = control
        .archive_memory_inbox(
            &admin,
            ArchiveMemoryInboxRequest {
                memory_id: MemoryId::new("mem:alice:shared"),
                item_ids: vec![inbox_item.id],
            },
        )
        .expect("archive");
    assert_eq!(archived.archived_count, 1);
    let hits = control
        .search_memory_archive(
            &admin,
            "concise Rust-patches!",
            Some(&MemoryId::new("mem:alice:shared")),
            10,
        )
        .expect("fts search");
    assert_eq!(hits.len(), 1);

    let dm = control
        .create_room(
            &admin,
            CreateRoomRequest {
                id: Some(RoomId::new("dm-alice")),
                title: "DM".to_string(),
                max_concurrent_turns: None,
            },
        )
        .expect("dm room");
    control
        .append_room_events(
            &admin,
            &dm.id,
            vec![
                RoomEventKind::ParticipantAdded {
                    target_actor_id: ActorId::new("alice"),
                },
                RoomEventKind::ParticipantAdded {
                    target_actor_id: ActorId::new("architect"),
                },
                RoomEventKind::ParticipantAdded {
                    target_actor_id: ActorId::new("reviewer"),
                },
            ],
        )
        .await
        .expect("dm participants");

    let dm_stores = control
        .eligible_memory_stores_for_room(&dm.id, &ActorId::new("architect"))
        .expect("dm stores");
    let dm_ids: BTreeSet<_> = dm_stores.iter().map(|s| s.id.as_str()).collect();
    assert!(dm_ids.contains("mem:alice:private"));
    assert!(dm_ids.contains("mem:alice:shared"));

    let team = control
        .create_room(
            &admin,
            CreateRoomRequest {
                id: Some(RoomId::new("team-room")),
                title: "Team".to_string(),
                max_concurrent_turns: None,
            },
        )
        .expect("team room");
    control
        .append_room_events(
            &admin,
            &team.id,
            vec![
                RoomEventKind::ParticipantAdded {
                    target_actor_id: ActorId::new("alice"),
                },
                RoomEventKind::ParticipantAdded {
                    target_actor_id: ActorId::new("bob"),
                },
                RoomEventKind::ParticipantAdded {
                    target_actor_id: ActorId::new("architect"),
                },
            ],
        )
        .await
        .expect("team participants");

    let team_stores = control
        .eligible_memory_stores_for_room(&team.id, &ActorId::new("architect"))
        .expect("team stores");
    let team_ids: BTreeSet<_> = team_stores.iter().map(|s| s.id.as_str()).collect();
    assert!(!team_ids.contains("mem:alice:private"));
    assert!(team_ids.contains("mem:alice:shared"));

    let ci_room = control
        .create_room(
            &admin,
            CreateRoomRequest {
                id: Some(RoomId::new("ci-room")),
                title: "CI".to_string(),
                max_concurrent_turns: None,
            },
        )
        .expect("ci room");
    control
        .append_room_events(
            &admin,
            &ci_room.id,
            vec![
                RoomEventKind::ParticipantAdded {
                    target_actor_id: ActorId::new("alice"),
                },
                RoomEventKind::ParticipantAdded {
                    target_actor_id: ActorId::new("ci_script"),
                },
                RoomEventKind::ParticipantAdded {
                    target_actor_id: ActorId::new("architect"),
                },
            ],
        )
        .await
        .expect("ci participants");

    let ci_stores = control
        .eligible_memory_stores_for_room(&ci_room.id, &ActorId::new("architect"))
        .expect("ci stores");
    let ci_ids: BTreeSet<_> = ci_stores.iter().map(|s| s.id.as_str()).collect();
    assert!(!ci_ids.contains("mem:alice:private"));
    assert!(ci_ids.contains("mem:alice:shared"));
}

#[tokio::test]
async fn end_to_end_http_auth_policy_schedules_and_sse_streaming() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("fathom.db");
    let started = start_server(ServerOptions::new(
        db_path,
        "127.0.0.1:0".parse().expect("addr"),
    ))
    .await
    .expect("start server");

    let base_url = format!("http://{}", started.addr);
    let admin_token = started.bootstrap_admin_token.clone().expect("admin token");
    let server_task = tokio::spawn(async move {
        let _ = started.run().await;
    });

    let client = reqwest::Client::new();

    let health: HealthResponse = client
        .get(format!("{base_url}/health"))
        .send()
        .await
        .expect("health")
        .json()
        .await
        .expect("health json");
    assert_eq!(health.status, "ok");
    assert_eq!(health.active_gen_id, 1);

    let unauth = client
        .get(format!("{base_url}/v1/rooms"))
        .send()
        .await
        .expect("unauth");
    assert_eq!(unauth.status(), reqwest::StatusCode::UNAUTHORIZED);

    let unauth_me = client
        .get(format!("{base_url}/v1/me"))
        .send()
        .await
        .expect("unauth me");
    assert_eq!(unauth_me.status(), reqwest::StatusCode::UNAUTHORIZED);

    let admin_me: MeResponse = client
        .get(format!("{base_url}/v1/me"))
        .bearer_auth(&admin_token)
        .send()
        .await
        .expect("admin me")
        .json()
        .await
        .expect("admin me json");
    assert_eq!(admin_me.actor.id, ActorId::new("admin"));
    assert_eq!(admin_me.active_gen_id, 1);

    let guest_actor = CreateActorRequest {
        parent_gen_id: 1,
        reason: "add guest".to_string(),
        id: ActorId::new("guest"),
        display_name: "Guest".to_string(),
        profile: String::new(),
        debounce_ms: 0,
        disabled: false,
        managed_agent: None,
    };
    let resp = client
        .post(format!("{base_url}/v1/actors"))
        .bearer_auth(&admin_token)
        .json(&guest_actor)
        .send()
        .await
        .expect("create guest");
    assert_eq!(resp.status(), reqwest::StatusCode::CREATED);

    let guest_token_resp: IssueTokenResponse = client
        .post(format!("{base_url}/v1/tokens"))
        .bearer_auth(&admin_token)
        .json(&IssueTokenRequest {
            actor_id: ActorId::new("guest"),
            label: "guest-key".to_string(),
        })
        .send()
        .await
        .expect("issue guest token")
        .json()
        .await
        .expect("token json");

    let guest_me: MeResponse = client
        .get(format!("{base_url}/v1/me"))
        .bearer_auth(&guest_token_resp.token)
        .send()
        .await
        .expect("guest me")
        .json()
        .await
        .expect("guest me json");
    assert_eq!(guest_me.actor.id, ActorId::new("guest"));

    let gens: ListConfigGenerationsResponse = client
        .get(format!("{base_url}/v1/config/generations"))
        .bearer_auth(&admin_token)
        .send()
        .await
        .expect("list gens")
        .json()
        .await
        .expect("gens json");
    let active = gens
        .generations
        .iter()
        .find(|g| g.gen_id == gens.active_gen_id)
        .expect("active gen");
    let mut denied_payload = active.payload.clone();
    denied_payload.global.policy_rules.push(PolicyRule {
        id: "deny-guest-memory-create".to_string(),
        actor_id: Some(ActorId::new("guest")),
        action: "memory.stores.create".to_string(),
        resource: None,
        effect: PolicyEffect::Deny,
    });
    let commit_resp: CommitConfigGenerationResponse = client
        .post(format!("{base_url}/v1/config/generations"))
        .bearer_auth(&admin_token)
        .json(&CommitConfigGenerationRequest {
            parent_gen_id: gens.active_gen_id,
            reason: "restrict guest memory store creation".to_string(),
            payload: denied_payload,
        })
        .send()
        .await
        .expect("commit policy")
        .json()
        .await
        .expect("commit json");
    assert!(!commit_resp.requires_restart);

    let forbidden = client
        .post(format!("{base_url}/v1/memory/stores"))
        .bearer_auth(&guest_token_resp.token)
        .json(&CreateMemoryStoreRequest {
            id: MemoryId::new("mem:guest"),
            name: "Guest".to_string(),
            purpose: "test".to_string(),
            readers: MemoryReaders::AllManagedAgents,
            room_condition: RoomVisibilityRule::Always,
            max_entries: 10,
            max_bytes: 1024,
        })
        .send()
        .await
        .expect("forbidden request");
    assert_eq!(forbidden.status(), reqwest::StatusCode::FORBIDDEN);

    let allowed_resp = client
        .get(format!("{base_url}/v1/memory/stores"))
        .bearer_auth(&guest_token_resp.token)
        .send()
        .await
        .expect("allowed list");
    assert_eq!(allowed_resp.status(), reqwest::StatusCode::OK);
    let allowed_list: ListMemoryStoresResponse = allowed_resp.json().await.expect("stores json");
    assert!(!allowed_list.stores.is_empty());

    let room: Room = client
        .post(format!("{base_url}/v1/rooms"))
        .bearer_auth(&admin_token)
        .json(&CreateRoomRequest {
            id: Some(RoomId::new("lobby")),
            title: "Lobby".to_string(),
            max_concurrent_turns: None,
        })
        .send()
        .await
        .expect("create lobby")
        .json()
        .await
        .expect("room json");

    let sse_resp = client
        .get(format!("{base_url}/v1/rooms/{}/events/stream", room.id))
        .bearer_auth(&admin_token)
        .send()
        .await
        .expect("connect sse");
    assert_eq!(sse_resp.status(), reqwest::StatusCode::OK);
    let mut stream = sse_resp.bytes_stream();

    let appended: AppendRoomEventsResponse = client
        .post(format!("{base_url}/v1/rooms/{}/events", room.id))
        .bearer_auth(&guest_token_resp.token)
        .json(&AppendRoomEventsRequest {
            events: vec![RoomEventKind::MessagePosted {
                message_id: "msg-1".into(),
                content: "hello from sse test".to_string(),
                in_reply_to: None,
            }],
        })
        .send()
        .await
        .expect("append room event")
        .json()
        .await
        .expect("append json");
    assert_eq!(appended.events.len(), 1);

    let mut received_frame = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut buffer = String::new();
    while tokio::time::Instant::now() < deadline {
        if let Ok(Some(Ok(chunk))) =
            tokio::time::timeout(Duration::from_secs(2), stream.next()).await
        {
            buffer.push_str(&String::from_utf8_lossy(&chunk));
            for line in buffer.lines() {
                if let Some(data) = line.strip_prefix("data:") {
                    let trimmed = data.trim();
                    if let Ok(frame) = serde_json::from_str::<RoomStreamFrame>(trimmed) {
                        received_frame = Some(frame);
                        break;
                    }
                }
            }
            if received_frame.is_some() {
                break;
            }
        }
    }
    match received_frame {
        Some(RoomStreamFrame::Event { event }) => {
            assert_eq!(event.actor_id, ActorId::new("guest"));
            assert_eq!(event.seq, 1);
        }
        other => panic!("expected live RoomStreamFrame::Event over SSE, got {other:?}"),
    }

    let sched_resp = client
        .post(format!("{base_url}/v1/schedules"))
        .bearer_auth(&admin_token)
        .json(&CreateScheduleRequest {
            id: None,
            room_id: room.id.clone(),
            target_actor_id: ActorId::new("admin"),
            spec_kind: ScheduleSpecKind::Interval,
            spec_expr: "15m".to_string(),
            timezone: "UTC".to_string(),
            instruction: "check status".to_string(),
            enabled: true,
        })
        .send()
        .await
        .expect("create schedule");
    assert_eq!(sched_resp.status(), reqwest::StatusCode::CREATED);
    let sched: fathom_protocol::Schedule = sched_resp.json().await.expect("schedule json");

    let updated = client
        .patch(format!("{base_url}/v1/schedules/{}", sched.id))
        .bearer_auth(&admin_token)
        .json(&UpdateScheduleRequest {
            spec_kind: None,
            spec_expr: None,
            timezone: None,
            instruction: Some("updated check".to_string()),
            enabled: Some(false),
        })
        .send()
        .await
        .expect("update schedule");
    assert_eq!(updated.status(), reqwest::StatusCode::OK);

    let deleted = client
        .delete(format!("{base_url}/v1/schedules/{}", sched.id))
        .bearer_auth(&admin_token)
        .send()
        .await
        .expect("delete schedule");
    assert_eq!(deleted.status(), reqwest::StatusCode::NO_CONTENT);

    let fts_hits: SearchMemoryResponse = client
        .get(format!("{base_url}/v1/memory/search?q=nonexistent"))
        .bearer_auth(&admin_token)
        .send()
        .await
        .expect("search")
        .json()
        .await
        .expect("search json");
    assert!(fts_hits.hits.is_empty());

    server_task.abort();
}
