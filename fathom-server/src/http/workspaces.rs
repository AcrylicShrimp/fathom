use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use fathom_protocol::{
    CreateProjectRequest, CreateWorkspaceRequest, ListProjectsResponse, ListWorkspacesResponse,
    Project, ProjectId, Workspace, WorkspaceId,
};

use crate::control::ControlPlane;
use crate::error::AppError;
use crate::http::AuthenticatedActor;

pub async fn create_project(
    State(control): State<ControlPlane>,
    AuthenticatedActor(caller): AuthenticatedActor,
    Json(req): Json<CreateProjectRequest>,
) -> Result<(StatusCode, Json<Project>), AppError> {
    let project = control.create_project(&caller, req)?;
    Ok((StatusCode::CREATED, Json(project)))
}

pub async fn list_projects(
    State(control): State<ControlPlane>,
    AuthenticatedActor(caller): AuthenticatedActor,
) -> Result<Json<ListProjectsResponse>, AppError> {
    let projects = control.list_projects(&caller)?;
    Ok(Json(ListProjectsResponse { projects }))
}

pub async fn delete_project(
    State(control): State<ControlPlane>,
    AuthenticatedActor(caller): AuthenticatedActor,
    Path(project_id): Path<ProjectId>,
) -> Result<StatusCode, AppError> {
    control.delete_project(&caller, &project_id)?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn create_workspace(
    State(control): State<ControlPlane>,
    AuthenticatedActor(caller): AuthenticatedActor,
    Json(req): Json<CreateWorkspaceRequest>,
) -> Result<(StatusCode, Json<Workspace>), AppError> {
    let workspace = control.create_workspace(&caller, req)?;
    Ok((StatusCode::CREATED, Json(workspace)))
}

pub async fn list_workspaces(
    State(control): State<ControlPlane>,
    AuthenticatedActor(caller): AuthenticatedActor,
) -> Result<Json<ListWorkspacesResponse>, AppError> {
    let workspaces = control.list_workspaces(&caller)?;
    Ok(Json(ListWorkspacesResponse { workspaces }))
}

pub async fn get_workspace(
    State(control): State<ControlPlane>,
    AuthenticatedActor(caller): AuthenticatedActor,
    Path(workspace_id): Path<WorkspaceId>,
) -> Result<Json<Workspace>, AppError> {
    let workspace = control.get_workspace(&caller, &workspace_id)?;
    Ok(Json(workspace))
}

pub async fn delete_workspace(
    State(control): State<ControlPlane>,
    AuthenticatedActor(caller): AuthenticatedActor,
    Path(workspace_id): Path<WorkspaceId>,
) -> Result<StatusCode, AppError> {
    control.delete_workspace(&caller, &workspace_id)?;
    Ok(StatusCode::NO_CONTENT)
}
