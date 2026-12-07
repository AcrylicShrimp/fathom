use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use fathom_protocol::{
    ActorId, ActorRecord, CreateActorRequest, DeleteManagedAgentRequest, IssueTokenRequest,
    IssueTokenResponse, ListActorsResponse, ListTokensResponse, MeResponse, TokenId,
    UpdateActorRequest, UpsertManagedAgentRequest,
};
use serde::Deserialize;

use crate::control::ControlPlane;
use crate::error::AppError;
use crate::http::AuthenticatedActor;

#[derive(Deserialize)]
pub struct ListTokensQuery {
    pub actor_id: Option<ActorId>,
}

pub async fn whoami(
    State(control): State<ControlPlane>,
    AuthenticatedActor(caller): AuthenticatedActor,
) -> Result<Json<MeResponse>, AppError> {
    let response = control.whoami(&caller)?;
    Ok(Json(response))
}

pub async fn list_actors(
    State(control): State<ControlPlane>,
    AuthenticatedActor(caller): AuthenticatedActor,
) -> Result<Json<ListActorsResponse>, AppError> {
    let response = control.list_actors(&caller)?;
    Ok(Json(response))
}

pub async fn create_actor(
    State(control): State<ControlPlane>,
    AuthenticatedActor(caller): AuthenticatedActor,
    Json(req): Json<CreateActorRequest>,
) -> Result<(StatusCode, Json<ActorRecord>), AppError> {
    let (record, _gen) = control.create_actor(&caller, req)?;
    Ok((StatusCode::CREATED, Json(record)))
}

pub async fn update_actor(
    State(control): State<ControlPlane>,
    AuthenticatedActor(caller): AuthenticatedActor,
    Path(actor_id): Path<ActorId>,
    Json(req): Json<UpdateActorRequest>,
) -> Result<Json<ActorRecord>, AppError> {
    let (record, _gen) = control.update_actor(&caller, &actor_id, req)?;
    Ok(Json(record))
}

pub async fn upsert_managed_agent(
    State(control): State<ControlPlane>,
    AuthenticatedActor(caller): AuthenticatedActor,
    Path(actor_id): Path<ActorId>,
    Json(req): Json<UpsertManagedAgentRequest>,
) -> Result<Json<ActorRecord>, AppError> {
    let (record, _gen) = control.upsert_managed_agent(&caller, &actor_id, req)?;
    Ok(Json(record))
}

pub async fn delete_managed_agent(
    State(control): State<ControlPlane>,
    AuthenticatedActor(caller): AuthenticatedActor,
    Path(actor_id): Path<ActorId>,
    Json(req): Json<DeleteManagedAgentRequest>,
) -> Result<Json<ActorRecord>, AppError> {
    let (record, _gen) = control.delete_managed_agent(&caller, &actor_id, req)?;
    Ok(Json(record))
}

pub async fn issue_token(
    State(control): State<ControlPlane>,
    AuthenticatedActor(caller): AuthenticatedActor,
    Json(req): Json<IssueTokenRequest>,
) -> Result<(StatusCode, Json<IssueTokenResponse>), AppError> {
    let response = control.issue_token(&caller, req)?;
    Ok((StatusCode::CREATED, Json(response)))
}

pub async fn list_tokens(
    State(control): State<ControlPlane>,
    AuthenticatedActor(caller): AuthenticatedActor,
    Query(query): Query<ListTokensQuery>,
) -> Result<Json<ListTokensResponse>, AppError> {
    let tokens = control.list_tokens(&caller, query.actor_id.as_ref())?;
    Ok(Json(ListTokensResponse { tokens }))
}

pub async fn revoke_token(
    State(control): State<ControlPlane>,
    AuthenticatedActor(caller): AuthenticatedActor,
    Path(token_id): Path<TokenId>,
) -> Result<StatusCode, AppError> {
    control.revoke_token(&caller, &token_id)?;
    Ok(StatusCode::NO_CONTENT)
}
