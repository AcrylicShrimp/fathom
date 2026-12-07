use std::convert::Infallible;
use std::time::Duration;

use axum::Json;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::Response;
use axum::response::sse::{Event, KeepAlive, Sse};
use fathom_protocol::{
    ActorId, AppendRoomEventsRequest, AppendRoomEventsResponse, CompactRoomRequest,
    CompactRoomResponse, CreateRoomRequest, ListRoomEventsResponse, ListRoomsResponse, Room,
    RoomId, RoomStreamFrame, SearchRoomEventsResponse,
};
use serde::Deserialize;
use tokio_stream::StreamExt;
use tokio_stream::wrappers::BroadcastStream;
use tokio_stream::wrappers::errors::BroadcastStreamRecvError;

use crate::control::ControlPlane;
use crate::error::AppError;
use crate::http::AuthenticatedActor;

#[derive(Deserialize)]
pub struct ListRoomEventsQuery {
    #[serde(default)]
    pub after_seq: u64,
    #[serde(default = "default_events_limit")]
    pub limit: usize,
}

fn default_events_limit() -> usize {
    200
}

#[derive(Deserialize)]
pub struct SearchRoomEventsQuery {
    pub q: String,
    pub actor_id: Option<ActorId>,
    pub after_seq: Option<u64>,
    pub before_seq: Option<u64>,
    #[serde(default = "default_search_limit")]
    pub limit: usize,
}

fn default_search_limit() -> usize {
    20
}

pub async fn create_room(
    State(control): State<ControlPlane>,
    AuthenticatedActor(caller): AuthenticatedActor,
    Json(req): Json<CreateRoomRequest>,
) -> Result<(StatusCode, Json<Room>), AppError> {
    let room = control.create_room(&caller, req)?;
    Ok((StatusCode::CREATED, Json(room)))
}

pub async fn list_rooms(
    State(control): State<ControlPlane>,
    AuthenticatedActor(caller): AuthenticatedActor,
) -> Result<Json<ListRoomsResponse>, AppError> {
    let rooms = control.list_rooms(&caller)?;
    Ok(Json(ListRoomsResponse { rooms }))
}

pub async fn get_room(
    State(control): State<ControlPlane>,
    AuthenticatedActor(caller): AuthenticatedActor,
    Path(room_id): Path<RoomId>,
) -> Result<Json<Room>, AppError> {
    let room = control.get_room(&caller, &room_id)?;
    Ok(Json(room))
}

pub async fn list_room_events(
    State(control): State<ControlPlane>,
    AuthenticatedActor(caller): AuthenticatedActor,
    Path(room_id): Path<RoomId>,
    Query(query): Query<ListRoomEventsQuery>,
) -> Result<Json<ListRoomEventsResponse>, AppError> {
    let events = control.list_room_events(&caller, &room_id, query.after_seq, query.limit)?;
    Ok(Json(ListRoomEventsResponse { events }))
}

pub async fn search_room_events(
    State(control): State<ControlPlane>,
    AuthenticatedActor(caller): AuthenticatedActor,
    Path(room_id): Path<RoomId>,
    Query(query): Query<SearchRoomEventsQuery>,
) -> Result<Json<SearchRoomEventsResponse>, AppError> {
    let hits = control.search_room_messages(
        &caller,
        &room_id,
        &query.q,
        query.actor_id.as_ref(),
        query.after_seq,
        query.before_seq,
        query.limit,
    )?;
    Ok(Json(SearchRoomEventsResponse { hits }))
}

pub async fn append_room_events(
    State(control): State<ControlPlane>,
    AuthenticatedActor(caller): AuthenticatedActor,
    Path(room_id): Path<RoomId>,
    Json(req): Json<AppendRoomEventsRequest>,
) -> Result<(StatusCode, Json<AppendRoomEventsResponse>), AppError> {
    let events = control
        .append_room_events(&caller, &room_id, req.events)
        .await?;
    Ok((
        StatusCode::CREATED,
        Json(AppendRoomEventsResponse { events }),
    ))
}

pub async fn compact_room(
    State(control): State<ControlPlane>,
    AuthenticatedActor(caller): AuthenticatedActor,
    Path(room_id): Path<RoomId>,
    Json(req): Json<CompactRoomRequest>,
) -> Result<(StatusCode, Json<CompactRoomResponse>), AppError> {
    let response = control.compact_room(&caller, &room_id, req)?;
    Ok((StatusCode::ACCEPTED, Json(response)))
}

pub async fn stream_room_sse(
    State(control): State<ControlPlane>,
    AuthenticatedActor(caller): AuthenticatedActor,
    Path(room_id): Path<RoomId>,
) -> Result<
    Sse<impl futures_util::Stream<Item = Result<Event, Infallible>> + Send + 'static>,
    AppError,
> {
    let (initial_frames, rx) = control.subscribe_room(&caller, &room_id).await?;
    let initial = tokio_stream::iter(initial_frames).filter_map(frame_to_sse_event);
    let live = BroadcastStream::new(rx).filter_map(|item| {
        let frame = match item {
            Ok(frame) => frame,
            Err(BroadcastStreamRecvError::Lagged(skipped)) => RoomStreamFrame::Lagged { skipped },
        };
        frame_to_sse_event(frame)
    });
    Ok(Sse::new(initial.chain(live)).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("keepalive"),
    ))
}

fn frame_to_sse_event(frame: RoomStreamFrame) -> Option<Result<Event, Infallible>> {
    serde_json::to_string(&frame)
        .ok()
        .map(|payload| Ok(Event::default().event("room_event").data(payload)))
}

pub async fn stream_room_ws(
    State(control): State<ControlPlane>,
    AuthenticatedActor(caller): AuthenticatedActor,
    Path(room_id): Path<RoomId>,
    ws: WebSocketUpgrade,
) -> Result<Response, AppError> {
    let (initial_frames, rx) = control.subscribe_room(&caller, &room_id).await?;
    Ok(ws.on_upgrade(move |socket| serve_ws(socket, initial_frames, rx)))
}

async fn serve_ws(
    mut socket: WebSocket,
    initial_frames: Vec<RoomStreamFrame>,
    mut rx: tokio::sync::broadcast::Receiver<RoomStreamFrame>,
) {
    for frame in initial_frames {
        let Ok(text) = serde_json::to_string(&frame) else {
            continue;
        };
        if socket.send(Message::Text(text.into())).await.is_err() {
            return;
        }
    }
    loop {
        tokio::select! {
            item = rx.recv() => {
                let frame = match item {
                    Ok(frame) => frame,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                        RoomStreamFrame::Lagged { skipped }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                };
                let Ok(text) = serde_json::to_string(&frame) else {
                    continue;
                };
                if socket.send(Message::Text(text.into())).await.is_err() {
                    break;
                }
            }
            incoming = socket.recv() => {
                match incoming {
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                    Some(Ok(_)) => {}
                }
            }
        }
    }
}
