use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use fathom_protocol::{
    CreateScheduleRequest, ListScheduleRunsResponse, ListSchedulesResponse, RoomId, Schedule,
    ScheduleId, UpdateScheduleRequest,
};
use serde::Deserialize;

use crate::control::ControlPlane;
use crate::error::AppError;
use crate::http::AuthenticatedActor;

#[derive(Deserialize)]
pub struct ListSchedulesQuery {
    pub room_id: Option<RoomId>,
}

pub async fn create_schedule(
    State(control): State<ControlPlane>,
    AuthenticatedActor(caller): AuthenticatedActor,
    Json(req): Json<CreateScheduleRequest>,
) -> Result<(StatusCode, Json<Schedule>), AppError> {
    let schedule = control.create_schedule(&caller, req).await?;
    Ok((StatusCode::CREATED, Json(schedule)))
}

pub async fn list_schedules(
    State(control): State<ControlPlane>,
    AuthenticatedActor(caller): AuthenticatedActor,
    Query(query): Query<ListSchedulesQuery>,
) -> Result<Json<ListSchedulesResponse>, AppError> {
    let schedules = control.list_schedules(&caller, query.room_id.as_ref())?;
    Ok(Json(ListSchedulesResponse { schedules }))
}

pub async fn update_schedule(
    State(control): State<ControlPlane>,
    AuthenticatedActor(caller): AuthenticatedActor,
    Path(schedule_id): Path<ScheduleId>,
    Json(req): Json<UpdateScheduleRequest>,
) -> Result<Json<Schedule>, AppError> {
    let schedule = control.update_schedule(&caller, &schedule_id, req).await?;
    Ok(Json(schedule))
}

pub async fn delete_schedule(
    State(control): State<ControlPlane>,
    AuthenticatedActor(caller): AuthenticatedActor,
    Path(schedule_id): Path<ScheduleId>,
) -> Result<StatusCode, AppError> {
    control.delete_schedule(&caller, &schedule_id).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn list_schedule_runs(
    State(control): State<ControlPlane>,
    AuthenticatedActor(caller): AuthenticatedActor,
    Path(schedule_id): Path<ScheduleId>,
) -> Result<Json<ListScheduleRunsResponse>, AppError> {
    let runs = control.list_schedule_runs(&caller, &schedule_id)?;
    Ok(Json(ListScheduleRunsResponse { runs }))
}
