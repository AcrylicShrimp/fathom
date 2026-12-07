use std::collections::BTreeSet;

use fathom_client::api::FathomClient;
use fathom_client::registry::{
    LocalServerRecord, RemoteServerProfile, ServerOrigin, discover_all_servers, save_local_server,
    server_env_path, upsert_dotenv_var, upsert_remote_server,
};
use fathom_client::server_ctl::{
    LocalModelBootstrap, STARTER_AGENT_ID, bootstrap_local_server_with_starter_agent,
};
use fathom_client::tui::state::{ConversationItem, RoomKey, WorkbenchOptions, WorkbenchState};
use fathom_protocol::{
    ActorId, EventId, ExecutionMode, ExecutionStatus, ModelApi, RoomEvent, RoomEventKind, RoomId,
};
use fathom_server::{ServerOptions, start_server};
use tempfile::tempdir;

#[tokio::test]
async fn bootstrap_local_server_creates_starter_fathom_agent_and_lobby() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("fathom.db");
    let started = start_server(ServerOptions::new(
        db_path,
        "127.0.0.1:0".parse().expect("addr"),
    ))
    .await
    .expect("start server");

    let base_url = format!("http://{}", started.addr);
    let token = started.bootstrap_admin_token.clone().expect("admin token");
    let server_task = tokio::spawn(async move {
        let _ = started.run().await;
    });

    let client = FathomClient::new(&base_url, token);
    let me = client.me().await.expect("GET /v1/me");
    assert_eq!(me.actor.id, ActorId::new("admin"));

    let room = bootstrap_local_server_with_starter_agent(
        &client,
        &LocalModelBootstrap {
            api: ModelApi::OpenResponses,
            base_url: "https://api.openai.com/v1/responses".to_string(),
            model: "gpt-4.1-mini".to_string(),
            api_key_env: Some("OPENAI_API_KEY".to_string()),
            context_window: Some(64_000),
            reasoning_effort: Some("high".to_string()),
        },
    )
    .await
    .expect("bootstrap local server");

    assert_eq!(room.id, RoomId::new("lobby"));
    assert!(room.participants.contains(&ActorId::new("admin")));
    assert!(room.participants.contains(&ActorId::new(STARTER_AGENT_ID)));

    let exported = client.export_config().await.expect("export config");
    let payload = exported.generation.payload;
    assert_eq!(payload.global.default_model_profile_id, "default");
    assert_eq!(
        payload.global.router_model_profile_id.as_deref(),
        Some("router")
    );
    assert_eq!(
        payload.global.model_profiles["default"].model,
        "gpt-4.1-mini"
    );
    assert_eq!(
        payload.global.model_profiles["router"].model,
        "gpt-4.1-mini"
    );

    let starter = payload
        .managed_agents
        .get(&ActorId::new(STARTER_AGENT_ID))
        .expect("starter fathom agent");
    assert_eq!(
        starter.capability_domains,
        BTreeSet::from([
            "filesystem".to_string(),
            "harness".to_string(),
            "history".to_string(),
            "memory".to_string(),
            "shell".to_string(),
        ])
    );

    server_task.abort();
}

#[tokio::test]
async fn multi_server_multi_room_sync_search_and_execution_inspection() {
    let dir = tempdir().expect("tempdir");
    let s1 = start_server(ServerOptions::new(
        dir.path().join("s1.db"),
        "127.0.0.1:0".parse().expect("addr"),
    ))
    .await
    .expect("start s1");
    let s2 = start_server(ServerOptions::new(
        dir.path().join("s2.db"),
        "127.0.0.1:0".parse().expect("addr"),
    ))
    .await
    .expect("start s2");

    let url1 = format!("http://{}", s1.addr);
    let tok1 = s1.bootstrap_admin_token.clone().expect("s1 token");
    let addr1 = s1.addr.to_string();
    let t1 = tokio::spawn(async move {
        let _ = s1.run().await;
    });

    let url2 = format!("http://{}", s2.addr);
    let tok2 = s2.bootstrap_admin_token.clone().expect("s2 token");
    let t2 = tokio::spawn(async move {
        let _ = s2.run().await;
    });

    // Seed registry discovery using temporary $FATHOM_HOME.
    let home = dir.path().join("home");
    upsert_dotenv_var(
        &server_env_path(&home, "local"),
        "OPENAI_API_KEY",
        "sk-demo",
    )
    .expect("write env");
    save_local_server(
        &home,
        &LocalServerRecord {
            id: "local".to_string(),
            listen_addr: addr1,
            admin_token: tok1.clone(),
            pid: None,
            created_at_unix_ms: 1,
        },
    )
    .expect("save local record");
    upsert_remote_server(
        &home,
        RemoteServerProfile {
            id: "remote-b".to_string(),
            server_url: url2.clone(),
            token: tok2.clone(),
            actor_id: ActorId::new("admin"),
            created_at_unix_ms: 2,
        },
    )
    .expect("save remote profile");

    let targets = discover_all_servers(&home).expect("discover all servers");
    assert_eq!(targets.len(), 2);
    assert!(matches!(targets[0].origin, ServerOrigin::Local { .. }));
    assert!(matches!(targets[1].origin, ServerOrigin::Remote));

    let client1 = FathomClient::new(&url1, &tok1);
    let client2 = FathomClient::new(&url2, &tok2);

    let _ = client1
        .create_room(Some(RoomId::new("lobby")), "Lobby")
        .await
        .expect("create s1 lobby");
    let backend_room = client1
        .create_room(Some(RoomId::new("backend")), "Backend")
        .await
        .expect("create s1 backend");
    let _ = client2
        .create_room(Some(RoomId::new("ops")), "Ops")
        .await
        .expect("create s2 ops");

    client1
        .append_room_events(
            &backend_room.id,
            vec![RoomEventKind::MessagePosted {
                message_id: "m-search".into(),
                content: "한글 캐시 키 설계: LEGACY_TOKEN_99 확인 필요".to_string(),
                in_reply_to: None,
            }],
        )
        .await
        .expect("post searchable message");

    let hits = client1
        .search_room_events(&backend_room.id, "LEGACY_TOKEN_99", 10)
        .await
        .expect("search room events");
    assert_eq!(hits.hits.len(), 1);
    assert!(hits.hits[0].content.contains("LEGACY_TOKEN_99"));

    // Verify WorkbenchState synchronizes both servers and all rooms concurrently.
    let mut wb = WorkbenchState::new(WorkbenchOptions {
        home: Some(home),
        initial_servers: targets,
        initial_room: None,
    });
    wb.sync_server_metadata(
        "local",
        client1.me().await.expect("me1"),
        client1.list_actors().await.expect("actors1").actors,
        client1.list_rooms().await.expect("rooms1"),
        client1.list_executions(None).await.expect("execs1"),
    );
    wb.sync_server_metadata(
        "remote-b",
        client2.me().await.expect("me2"),
        client2.list_actors().await.expect("actors2").actors,
        client2.list_rooms().await.expect("rooms2"),
        client2.list_executions(None).await.expect("execs2"),
    );

    assert_eq!(wb.active, Some(RoomKey::new("local", RoomId::new("lobby"))));

    // Initial history catchup does not create unread notifications.
    let backend_key = RoomKey::new("local", RoomId::new("backend"));
    let backend_events = client1
        .list_room_events(&RoomId::new("backend"), 0, 50)
        .await
        .expect("backend history");
    for ev in backend_events {
        wb.apply_room_event(&backend_key, ev, true);
    }
    assert_eq!(wb.servers["local"].rooms[&RoomId::new("backend")].unread, 0);

    // Live peer message + execution lifecycle on inactive room updates unread & execution card.
    let ops_key = RoomKey::new("remote-b", RoomId::new("ops"));
    wb.apply_room_event(
        &ops_key,
        RoomEvent {
            room_id: RoomId::new("ops"),
            seq: 1,
            event_id: EventId::new("e1"),
            actor_id: ActorId::new("fathom"),
            created_at_unix_ms: 100,
            kind: RoomEventKind::MessagePosted {
                message_id: "ops-m1".into(),
                content: "Deployment check complete".to_string(),
                in_reply_to: None,
            },
        },
        false,
    );
    assert_eq!(wb.servers["remote-b"].rooms[&RoomId::new("ops")].unread, 1);

    let exec_id = fathom_protocol::ExecutionId::new("exec_ops_1");
    wb.apply_room_event(
        &ops_key,
        RoomEvent {
            room_id: RoomId::new("ops"),
            seq: 2,
            event_id: EventId::new("e2"),
            actor_id: ActorId::new("fathom"),
            created_at_unix_ms: 110,
            kind: RoomEventKind::ExecutionStarted {
                execution_id: exec_id.clone(),
                agent_id: ActorId::new("fathom"),
                action_id: "shell__run".to_string(),
                mode: ExecutionMode::Await,
            },
        },
        false,
    );
    wb.apply_room_event(
        &ops_key,
        RoomEvent {
            room_id: RoomId::new("ops"),
            seq: 3,
            event_id: EventId::new("e3"),
            actor_id: ActorId::new("fathom"),
            created_at_unix_ms: 120,
            kind: RoomEventKind::ExecutionFinished {
                execution_id: exec_id,
                status: ExecutionStatus::Succeeded,
                summary: "ok".to_string(),
            },
        },
        false,
    );
    let ops_conv = &wb.servers["remote-b"].rooms[&RoomId::new("ops")].conversation;
    assert_eq!(ops_conv.len(), 2);
    assert!(matches!(
        ops_conv[1],
        ConversationItem::Execution {
            status: ExecutionStatus::Succeeded,
            ..
        }
    ));

    wb.select_room(ops_key);
    assert_eq!(wb.servers["remote-b"].rooms[&RoomId::new("ops")].unread, 0);

    t1.abort();
    t2.abort();
}
