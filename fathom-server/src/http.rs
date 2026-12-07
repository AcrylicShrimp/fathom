mod actors;
mod catalog;
mod config;
mod executions;
mod health;
mod memory;
mod rooms;
mod schedules;
mod workspaces;

use axum::Router;
use axum::extract::FromRequestParts;
use axum::http::header::AUTHORIZATION;
use axum::http::request::Parts;
use axum::routing::{delete, get, post, put};
use fathom_protocol::ActorId;

use crate::control::ControlPlane;
use crate::error::AppError;

pub struct AuthenticatedActor(pub ActorId);

impl FromRequestParts<ControlPlane> for AuthenticatedActor {
    type Rejection = AppError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &ControlPlane,
    ) -> Result<Self, Self::Rejection> {
        let header = parts
            .headers
            .get(AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .ok_or_else(|| {
                AppError::Unauthorized("missing Authorization bearer header".to_string())
            })?;
        let token = header
            .strip_prefix("Bearer ")
            .or_else(|| header.strip_prefix("bearer "))
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                AppError::Unauthorized("Authorization header must use Bearer token".to_string())
            })?;

        let actor_id = state.authenticate_token(token)?;
        Ok(Self(actor_id))
    }
}

pub fn build_router(control: ControlPlane) -> Router {
    Router::new()
        .route("/health", get(health::health))
        .route("/v1/me", get(actors::whoami))
        .route(
            "/v1/actors",
            get(actors::list_actors).post(actors::create_actor),
        )
        .route(
            "/v1/actors/{actor_id}",
            axum::routing::patch(actors::update_actor),
        )
        .route(
            "/v1/actors/{actor_id}/agent",
            put(actors::upsert_managed_agent).delete(actors::delete_managed_agent),
        )
        .route(
            "/v1/tokens",
            get(actors::list_tokens).post(actors::issue_token),
        )
        .route("/v1/tokens/{token_id}", delete(actors::revoke_token))
        .route(
            "/v1/projects",
            get(workspaces::list_projects).post(workspaces::create_project),
        )
        .route(
            "/v1/projects/{project_id}",
            delete(workspaces::delete_project),
        )
        .route(
            "/v1/workspaces",
            get(workspaces::list_workspaces).post(workspaces::create_workspace),
        )
        .route(
            "/v1/workspaces/{workspace_id}",
            get(workspaces::get_workspace).delete(workspaces::delete_workspace),
        )
        .route("/v1/rooms", get(rooms::list_rooms).post(rooms::create_room))
        .route("/v1/rooms/{room_id}", get(rooms::get_room))
        .route(
            "/v1/rooms/{room_id}/events",
            get(rooms::list_room_events).post(rooms::append_room_events),
        )
        .route(
            "/v1/rooms/{room_id}/events/search",
            get(rooms::search_room_events),
        )
        .route("/v1/rooms/{room_id}/compact", post(rooms::compact_room))
        .route(
            "/v1/rooms/{room_id}/events/stream",
            get(rooms::stream_room_sse),
        )
        .route("/v1/rooms/{room_id}/stream", get(rooms::stream_room_ws))
        .route(
            "/v1/config/generations",
            get(config::list_generations).post(config::commit_generation),
        )
        .route(
            "/v1/config/generations/{gen_id}",
            get(config::get_generation),
        )
        .route("/v1/config/rollback", post(config::rollback))
        .route("/v1/config/export", get(config::export_config))
        .route("/v1/config/apply", post(config::apply_config))
        .route("/v1/models/catalog", get(catalog::list_catalog))
        .route(
            "/v1/models/providers/{provider_id}/sync",
            post(catalog::sync_provider),
        )
        .route("/v1/models/probe", post(catalog::probe_model))
        .route(
            "/v1/schedules",
            get(schedules::list_schedules).post(schedules::create_schedule),
        )
        .route(
            "/v1/schedules/{schedule_id}",
            axum::routing::patch(schedules::update_schedule).delete(schedules::delete_schedule),
        )
        .route(
            "/v1/schedules/{schedule_id}/runs",
            get(schedules::list_schedule_runs),
        )
        .route(
            "/v1/memory/stores",
            get(memory::list_stores).post(memory::create_store),
        )
        .route(
            "/v1/memory/stores/{memory_id}",
            axum::routing::patch(memory::update_store).delete(memory::delete_store),
        )
        .route(
            "/v1/memory/inbox",
            get(memory::list_inbox).post(memory::append_inbox),
        )
        .route(
            "/v1/memory/curated",
            get(memory::list_curated)
                .put(memory::upsert_curated)
                .delete(memory::delete_curated),
        )
        .route("/v1/memory/archive", post(memory::archive_inbox))
        .route("/v1/memory/search", get(memory::search_archive))
        .route("/v1/executions", get(executions::list_executions))
        .route(
            "/v1/executions/{execution_id}",
            get(executions::get_execution),
        )
        .route(
            "/v1/executions/{execution_id}/input",
            get(executions::read_execution_input),
        )
        .route(
            "/v1/executions/{execution_id}/result",
            get(executions::read_execution_result),
        )
        .route(
            "/v1/executions/{execution_id}/cancel",
            post(executions::cancel_execution),
        )
        .with_state(control)
}

#[cfg(test)]
mod tests {
    use axum::body::{Body, to_bytes};
    use axum::http::{Method, Request, StatusCode};
    use fathom_protocol::{
        ActorId, CancelExecutionResponse, Execution, ExecutionId, ExecutionPayloadSlice,
        ExecutionStatus, ListExecutionsResponse, MemoryId, RoomEventKind, RoomId,
        SYSTEM_FRICTION_MEMORY_ID, SYSTEM_ROOM_ID,
    };
    use tempfile::tempdir;
    use tower::ServiceExt;

    use super::build_router;
    use crate::control::ControlPlane;
    use crate::store::executions::insert_execution_for_test;

    #[tokio::test]
    async fn execution_slicing_and_cancel_auto_ingest_friction() {
        let dir = tempdir().expect("temp dir");
        let db_path = dir.path().join("fathom.db");
        let (control, token) =
            ControlPlane::open(&db_path, "127.0.0.1:0").expect("open control plane");
        let token = token.expect("bootstrap token");

        control
            .store()
            .with_conn(|conn| {
                insert_execution_for_test(
                    conn,
                    &Execution {
                        id: ExecutionId::new("exec-1"),
                        room_id: RoomId::new(SYSTEM_ROOM_ID),
                        agent_id: ActorId::new("architect"),
                        initiated_by_actor_id: ActorId::new("admin"),
                        action_id: "shell__run".to_string(),
                        input_json: "{\"command\":\"cargo test --workspace\"}".to_string(),
                        status: ExecutionStatus::Running,
                        result_message: String::new(),
                        result_payload: Some("hello world payload".to_string()),
                        created_at_unix_ms: 100,
                        updated_at_unix_ms: 100,
                    },
                )
            })
            .expect("insert test execution");

        let app = build_router(control.clone());

        let list_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/v1/executions?room_id=system")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("list response");
        assert_eq!(list_resp.status(), StatusCode::OK);
        let list_bytes = to_bytes(list_resp.into_body(), usize::MAX)
            .await
            .expect("bytes");
        let listed: ListExecutionsResponse = serde_json::from_slice(&list_bytes).expect("json");
        assert_eq!(listed.executions.len(), 1);

        let slice1_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/v1/executions/exec-1/result?offset=0&limit=5")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("slice 1");
        assert_eq!(slice1_resp.status(), StatusCode::OK);
        let slice1_bytes = to_bytes(slice1_resp.into_body(), usize::MAX)
            .await
            .expect("bytes");
        let slice1: ExecutionPayloadSlice = serde_json::from_slice(&slice1_bytes).expect("json");
        assert_eq!(slice1.content, "hello");
        assert_eq!(slice1.next_offset, Some(5));

        let slice2_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/v1/executions/exec-1/result?offset=5&limit=100")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("slice 2");
        let slice2_bytes = to_bytes(slice2_resp.into_body(), usize::MAX)
            .await
            .expect("bytes");
        let slice2: ExecutionPayloadSlice = serde_json::from_slice(&slice2_bytes).expect("json");
        assert_eq!(slice2.content, " world payload");
        assert_eq!(slice2.next_offset, None);

        let cancel_resp = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1/executions/exec-1/cancel")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("cancel");
        assert_eq!(cancel_resp.status(), StatusCode::OK);
        let cancel_bytes = to_bytes(cancel_resp.into_body(), usize::MAX)
            .await
            .expect("bytes");
        let canceled: CancelExecutionResponse =
            serde_json::from_slice(&cancel_bytes).expect("json");
        assert!(canceled.canceled);
        assert_eq!(canceled.execution.status, ExecutionStatus::Canceled);

        let events = control
            .list_room_events(&ActorId::new("admin"), &RoomId::new(SYSTEM_ROOM_ID), 0, 100)
            .expect("room events");
        assert!(events.iter().any(|ev| matches!(
            &ev.kind,
            RoomEventKind::ExecutionCanceled { execution_id, .. } if execution_id.as_str() == "exec-1"
        )));

        let inbox = control
            .list_memory_inbox(
                &ActorId::new("admin"),
                &MemoryId::new(SYSTEM_FRICTION_MEMORY_ID),
                false,
            )
            .expect("friction inbox");
        assert_eq!(inbox.len(), 1);
        assert!(inbox[0].content.contains("execution_canceled"));
    }
}
