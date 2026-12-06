use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use fathom_protocol::ApiErrorResponse;
use std::fmt;

#[derive(Debug)]
pub enum AppError {
    BadRequest(String),
    Unauthorized(String),
    Forbidden(String),
    NotFound(String),
    Conflict {
        message: String,
        current_gen_id: Option<u64>,
    },
    Internal(String),
}

impl AppError {
    pub fn conflict(message: impl Into<String>) -> Self {
        Self::Conflict {
            message: message.into(),
            current_gen_id: None,
        }
    }

    pub fn generation_conflict(message: impl Into<String>, current_gen_id: u64) -> Self {
        Self::Conflict {
            message: message.into(),
            current_gen_id: Some(current_gen_id),
        }
    }

    fn status_and_code(&self) -> (StatusCode, &'static str, &str, Option<u64>) {
        match self {
            Self::BadRequest(msg) => (StatusCode::BAD_REQUEST, "bad_request", msg, None),
            Self::Unauthorized(msg) => (StatusCode::UNAUTHORIZED, "unauthorized", msg, None),
            Self::Forbidden(msg) => (StatusCode::FORBIDDEN, "forbidden", msg, None),
            Self::NotFound(msg) => (StatusCode::NOT_FOUND, "not_found", msg, None),
            Self::Conflict {
                message,
                current_gen_id,
            } => (StatusCode::CONFLICT, "conflict", message, *current_gen_id),
            Self::Internal(msg) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                msg,
                None,
            ),
        }
    }
}

impl fmt::Display for AppError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadRequest(msg)
            | Self::Unauthorized(msg)
            | Self::Forbidden(msg)
            | Self::NotFound(msg)
            | Self::Internal(msg)
            | Self::Conflict { message: msg, .. } => f.write_str(msg),
        }
    }
}

impl std::error::Error for AppError {}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        let (status, code, message, current_gen_id) = self.status_and_code();
        let body = Json(ApiErrorResponse {
            code: code.to_string(),
            message: message.to_string(),
            current_gen_id,
        });
        (status, body).into_response()
    }
}

impl From<rusqlite::Error> for AppError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Internal(format!("sqlite error: {error}"))
    }
}

impl From<serde_json::Error> for AppError {
    fn from(error: serde_json::Error) -> Self {
        Self::Internal(format!("json error: {error}"))
    }
}
