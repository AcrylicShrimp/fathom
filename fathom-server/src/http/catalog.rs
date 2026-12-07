use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, State};
use fathom_protocol::{
    ListModelCatalogResponse, ProbeModelRequest, ProbeModelResponse, SyncProviderCatalogRequest,
    SyncProviderCatalogResponse,
};

use crate::control::ControlPlane;
use crate::error::AppError;
use crate::http::AuthenticatedActor;

pub async fn list_catalog(
    State(control): State<ControlPlane>,
    AuthenticatedActor(caller): AuthenticatedActor,
) -> Result<Json<ListModelCatalogResponse>, AppError> {
    let resp = control.list_model_catalog(&caller)?;
    Ok(Json(resp))
}

pub async fn sync_provider(
    State(control): State<ControlPlane>,
    AuthenticatedActor(caller): AuthenticatedActor,
    Path(provider_id): Path<String>,
    body: Bytes,
) -> Result<Json<SyncProviderCatalogResponse>, AppError> {
    let req: SyncProviderCatalogRequest = if body.is_empty() {
        SyncProviderCatalogRequest::default()
    } else {
        serde_json::from_slice(&body)
            .map_err(|err| AppError::BadRequest(format!("invalid sync request JSON: {err}")))?
    };
    let resp = control
        .sync_provider_catalog(&caller, &provider_id, req.force_refresh)
        .await?;
    Ok(Json(resp))
}

pub async fn probe_model(
    State(control): State<ControlPlane>,
    AuthenticatedActor(caller): AuthenticatedActor,
    Json(req): Json<ProbeModelRequest>,
) -> Result<Json<ProbeModelResponse>, AppError> {
    let resp = control.probe_model(&caller, req).await?;
    Ok(Json(resp))
}
