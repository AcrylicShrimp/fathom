use axum::Json;
use axum::extract::State;
use fathom_protocol::HealthResponse;

use crate::control::ControlPlane;

pub async fn health(State(control): State<ControlPlane>) -> Json<HealthResponse> {
    let snapshot = control.snapshot();
    Json(HealthResponse {
        status: "ok".to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        active_gen_id: snapshot.gen_id,
    })
}
