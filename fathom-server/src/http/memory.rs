use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use fathom_protocol::{
    AppendMemoryInboxRequest, ArchiveMemoryInboxRequest, ArchiveMemoryInboxResponse,
    CreateMemoryStoreRequest, ListMemoryCuratedResponse, ListMemoryInboxResponse,
    ListMemoryStoresResponse, MemoryCuratedEntry, MemoryId, MemoryInboxItem, MemoryStore,
    SearchMemoryResponse, UpdateMemoryStoreRequest, UpsertMemoryCuratedRequest,
};
use serde::Deserialize;

use crate::control::ControlPlane;
use crate::error::AppError;
use crate::http::AuthenticatedActor;

#[derive(Deserialize)]
pub struct MemoryInboxQuery {
    pub memory_id: MemoryId,
    #[serde(default)]
    pub include_archived: bool,
}

#[derive(Deserialize)]
pub struct MemoryCuratedQuery {
    pub memory_id: MemoryId,
}

#[derive(Deserialize)]
pub struct DeleteMemoryCuratedQuery {
    pub memory_id: MemoryId,
    pub entry_key: String,
}

#[derive(Deserialize)]
pub struct MemorySearchQuery {
    pub q: String,
    pub memory_id: Option<MemoryId>,
    #[serde(default = "default_search_limit")]
    pub limit: usize,
}

fn default_search_limit() -> usize {
    50
}

pub async fn create_store(
    State(control): State<ControlPlane>,
    AuthenticatedActor(caller): AuthenticatedActor,
    Json(req): Json<CreateMemoryStoreRequest>,
) -> Result<(StatusCode, Json<MemoryStore>), AppError> {
    let store = control.create_memory_store(&caller, req)?;
    Ok((StatusCode::CREATED, Json(store)))
}

pub async fn list_stores(
    State(control): State<ControlPlane>,
    AuthenticatedActor(caller): AuthenticatedActor,
) -> Result<Json<ListMemoryStoresResponse>, AppError> {
    let stores = control.list_memory_stores(&caller)?;
    Ok(Json(ListMemoryStoresResponse { stores }))
}

pub async fn update_store(
    State(control): State<ControlPlane>,
    AuthenticatedActor(caller): AuthenticatedActor,
    Path(memory_id): Path<String>,
    Json(req): Json<UpdateMemoryStoreRequest>,
) -> Result<Json<MemoryStore>, AppError> {
    let memory_id = MemoryId::new(memory_id);
    let store = control.update_memory_store(&caller, &memory_id, req)?;
    Ok(Json(store))
}

pub async fn delete_store(
    State(control): State<ControlPlane>,
    AuthenticatedActor(caller): AuthenticatedActor,
    Path(memory_id): Path<String>,
) -> Result<StatusCode, AppError> {
    let memory_id = MemoryId::new(memory_id);
    control.delete_memory_store(&caller, &memory_id)?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn append_inbox(
    State(control): State<ControlPlane>,
    AuthenticatedActor(caller): AuthenticatedActor,
    Json(req): Json<AppendMemoryInboxRequest>,
) -> Result<(StatusCode, Json<MemoryInboxItem>), AppError> {
    let item = control.append_memory_inbox(&caller, req)?;
    Ok((StatusCode::CREATED, Json(item)))
}

pub async fn list_inbox(
    State(control): State<ControlPlane>,
    AuthenticatedActor(caller): AuthenticatedActor,
    Query(query): Query<MemoryInboxQuery>,
) -> Result<Json<ListMemoryInboxResponse>, AppError> {
    let items = control.list_memory_inbox(&caller, &query.memory_id, query.include_archived)?;
    Ok(Json(ListMemoryInboxResponse { items }))
}

pub async fn upsert_curated(
    State(control): State<ControlPlane>,
    AuthenticatedActor(caller): AuthenticatedActor,
    Json(req): Json<UpsertMemoryCuratedRequest>,
) -> Result<Json<MemoryCuratedEntry>, AppError> {
    let entry = control.upsert_memory_curated(&caller, req)?;
    Ok(Json(entry))
}

pub async fn list_curated(
    State(control): State<ControlPlane>,
    AuthenticatedActor(caller): AuthenticatedActor,
    Query(query): Query<MemoryCuratedQuery>,
) -> Result<Json<ListMemoryCuratedResponse>, AppError> {
    let entries = control.list_memory_curated(&caller, &query.memory_id)?;
    Ok(Json(ListMemoryCuratedResponse { entries }))
}

pub async fn delete_curated(
    State(control): State<ControlPlane>,
    AuthenticatedActor(caller): AuthenticatedActor,
    Query(query): Query<DeleteMemoryCuratedQuery>,
) -> Result<StatusCode, AppError> {
    control.delete_memory_curated(&caller, &query.memory_id, &query.entry_key)?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn archive_inbox(
    State(control): State<ControlPlane>,
    AuthenticatedActor(caller): AuthenticatedActor,
    Json(req): Json<ArchiveMemoryInboxRequest>,
) -> Result<Json<ArchiveMemoryInboxResponse>, AppError> {
    let response = control.archive_memory_inbox(&caller, req)?;
    Ok(Json(response))
}

pub async fn search_archive(
    State(control): State<ControlPlane>,
    AuthenticatedActor(caller): AuthenticatedActor,
    Query(query): Query<MemorySearchQuery>,
) -> Result<Json<SearchMemoryResponse>, AppError> {
    let hits =
        control.search_memory_archive(&caller, &query.q, query.memory_id.as_ref(), query.limit)?;
    Ok(Json(SearchMemoryResponse { hits }))
}
