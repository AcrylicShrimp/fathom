use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use fathom_protocol::{
    ApplyConfigRequest, CommitConfigGenerationRequest, CommitConfigGenerationResponse,
    ConfigGeneration, ExportConfigResponse, ListConfigGenerationsResponse, RollbackConfigRequest,
};

use crate::control::ControlPlane;
use crate::error::AppError;
use crate::http::AuthenticatedActor;

pub async fn list_generations(
    State(control): State<ControlPlane>,
    AuthenticatedActor(caller): AuthenticatedActor,
) -> Result<Json<ListConfigGenerationsResponse>, AppError> {
    let response = control.list_config_generations(&caller)?;
    Ok(Json(response))
}

pub async fn get_generation(
    State(control): State<ControlPlane>,
    AuthenticatedActor(caller): AuthenticatedActor,
    Path(gen_id): Path<u64>,
) -> Result<Json<ConfigGeneration>, AppError> {
    let generation = control.get_config_generation(&caller, gen_id)?;
    Ok(Json(generation))
}

pub async fn commit_generation(
    State(control): State<ControlPlane>,
    AuthenticatedActor(caller): AuthenticatedActor,
    Json(req): Json<CommitConfigGenerationRequest>,
) -> Result<(StatusCode, Json<CommitConfigGenerationResponse>), AppError> {
    let response = control.commit_config_generation(&caller, req)?;
    Ok((StatusCode::CREATED, Json(response)))
}

pub async fn rollback(
    State(control): State<ControlPlane>,
    AuthenticatedActor(caller): AuthenticatedActor,
    Json(req): Json<RollbackConfigRequest>,
) -> Result<(StatusCode, Json<CommitConfigGenerationResponse>), AppError> {
    let response = control.rollback_config(&caller, req).await?;
    Ok((StatusCode::CREATED, Json(response)))
}

pub async fn export_config(
    State(control): State<ControlPlane>,
    AuthenticatedActor(caller): AuthenticatedActor,
) -> Result<Json<ExportConfigResponse>, AppError> {
    let generation = control.export_active_config(&caller)?;
    Ok(Json(ExportConfigResponse { generation }))
}

pub async fn apply_config(
    State(control): State<ControlPlane>,
    AuthenticatedActor(caller): AuthenticatedActor,
    Json(req): Json<ApplyConfigRequest>,
) -> Result<(StatusCode, Json<CommitConfigGenerationResponse>), AppError> {
    let response = control.apply_config(&caller, req)?;
    Ok((StatusCode::CREATED, Json(response)))
}
