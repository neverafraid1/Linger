//! Panic catch middleware — converts unexpected panics to HTTP 500 responses.

use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde_json::json;
use std::any::Any;

/// Handler for tower's CatchPanic layer.
/// Converts a panic payload into a JSON 500 response.
pub fn handle_panic(err: Box<dyn Any + Send + 'static>) -> Response {
    let message = if let Some(s) = err.downcast_ref::<String>() {
        s.clone()
    } else if let Some(s) = err.downcast_ref::<&str>() {
        s.to_string()
    } else {
        "An unexpected error occurred".to_string()
    };

    tracing::error!("Panic caught by middleware: {message}");

    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({
            "error_code": "InternalError",
            "message": "Internal server error"
        })),
    )
        .into_response()
}
