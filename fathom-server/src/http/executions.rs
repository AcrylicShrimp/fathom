use axum::Json;
use axum::extract::{Path, Query, State};
use fathom_protocol::{
    CancelExecutionResponse, Execution, ExecutionId, ExecutionPayloadSlice, ListExecutionsResponse,
    RoomId,
};
use serde::Deserialize;

use crate::control::ControlPlane;
use crate::error::AppError;
use crate::http::AuthenticatedActor;

#[derive(Deserialize)]
pub struct ListExecutionsQuery {
    pub room_id: Option<RoomId>,
}

#[derive(Deserialize)]
pub struct PayloadSliceQuery {
    #[serde(default)]
    pub offset: usize,
    #[serde(default = "default_slice_limit")]
    pub limit: usize,
}

fn default_slice_limit() -> usize {
    4096
}

pub async fn list_executions(
    State(control): State<ControlPlane>,
    AuthenticatedActor(caller): AuthenticatedActor,
    Query(query): Query<ListExecutionsQuery>,
) -> Result<Json<ListExecutionsResponse>, AppError> {
    let executions = control.list_executions(&caller, query.room_id.as_ref())?;
    Ok(Json(ListExecutionsResponse { executions }))
}

pub async fn get_execution(
    State(control): State<ControlPlane>,
    AuthenticatedActor(caller): AuthenticatedActor,
    Path(execution_id): Path<ExecutionId>,
) -> Result<Json<Execution>, AppError> {
    let execution = control.get_execution(&caller, &execution_id)?;
    Ok(Json(execution))
}

pub async fn read_execution_input(
    State(control): State<ControlPlane>,
    AuthenticatedActor(caller): AuthenticatedActor,
    Path(execution_id): Path<ExecutionId>,
    Query(query): Query<PayloadSliceQuery>,
) -> Result<Json<ExecutionPayloadSlice>, AppError> {
    let slice = control.read_execution_input(&caller, &execution_id, query.offset, query.limit)?;
    Ok(Json(slice))
}

pub async fn read_execution_result(
    State(control): State<ControlPlane>,
    AuthenticatedActor(caller): AuthenticatedActor,
    Path(execution_id): Path<ExecutionId>,
    Query(query): Query<PayloadSliceQuery>,
) -> Result<Json<ExecutionPayloadSlice>, AppError> {
    let slice = control.read_execution_result(&caller, &execution_id, query.offset, query.limit)?;
    Ok(Json(slice))
}

pub async fn cancel_execution(
    State(control): State<ControlPlane>,
    AuthenticatedActor(caller): AuthenticatedActor,
    Path(execution_id): Path<ExecutionId>,
) -> Result<Json<CancelExecutionResponse>, AppError> {
    let response = control.cancel_execution(&caller, &execution_id).await?;
    Ok(Json(response))
}
