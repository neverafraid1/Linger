use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde_json::json;
use thiserror::Error;

#[derive(Error, Debug)]
pub enum AppError {
    #[error("{message}")]
    PlainText { status: StatusCode, message: String },

    #[error("资源未找到: {0}")]
    NotFound(String),

    #[error("未授权: {0}")]
    Unauthorized(String),

    #[error("禁止访问: {0}")]
    Forbidden(String),

    #[error("验证错误: {0}")]
    ValidationError(String),

    #[error("内部错误: {0}")]
    InternalError(String),

    #[error("数据库错误: {0}")]
    DatabaseError(#[from] sqlx::Error),

    #[error("媒体探测错误: {path} - {reason}")]
    MediaProbeError { path: String, reason: String },

    #[error("转码错误: {0}")]
    TranscodeError(String),

    #[error("I/O 错误: {0}")]
    IoError(#[from] std::io::Error),
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        if let AppError::PlainText { status, message } = self {
            return (
                status,
                [(axum::http::header::CONTENT_TYPE, "text/plain")],
                message,
            )
                .into_response();
        }

        let (status, error_code) = match &self {
            AppError::PlainText { .. } => unreachable!("plain text errors return above"),
            AppError::NotFound(_) => (StatusCode::NOT_FOUND, "NotFound"),
            AppError::Unauthorized(_) => (StatusCode::UNAUTHORIZED, "Unauthorized"),
            AppError::Forbidden(_) => (StatusCode::FORBIDDEN, "Forbidden"),
            AppError::ValidationError(_) => (StatusCode::BAD_REQUEST, "ValidationError"),
            AppError::InternalError(_) => (StatusCode::INTERNAL_SERVER_ERROR, "InternalError"),
            AppError::DatabaseError(_) => (StatusCode::INTERNAL_SERVER_ERROR, "DatabaseError"),
            AppError::MediaProbeError { .. } => {
                (StatusCode::INTERNAL_SERVER_ERROR, "MediaProbeError")
            }
            AppError::TranscodeError(_) => (StatusCode::INTERNAL_SERVER_ERROR, "TranscodeError"),
            AppError::IoError(_) => (StatusCode::INTERNAL_SERVER_ERROR, "IoError"),
        };

        let message = if status.is_server_error() {
            // Database errors, local paths, FFmpeg commands and upstream URLs
            // belong in server logs, not in responses visible to clients.
            tracing::error!(error = %self, error_code, "request failed");
            "Internal server error".to_string()
        } else {
            self.to_string()
        };

        let body = json!({
            "error_code": error_code,
            "message": message,
        });

        (status, Json(body)).into_response()
    }
}

pub type AppResult<T> = Result<T, AppError>;

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;

    #[tokio::test]
    async fn plain_text_errors_preserve_emby_status_and_body() {
        let response = AppError::PlainText {
            status: StatusCode::FORBIDDEN,
            message: "User compat-user does not have access to ManageServer feature.".into(),
        }
        .into_response();

        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            response
                .headers()
                .get(axum::http::header::CONTENT_TYPE)
                .unwrap(),
            "text/plain"
        );
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert_eq!(
            body,
            "User compat-user does not have access to ManageServer feature."
        );
    }

    #[tokio::test]
    async fn internal_errors_do_not_expose_operational_details() {
        let response = AppError::InternalError(
            "ffmpeg failed for /private/media/movie.mkv with token secret".into(),
        )
        .into_response();

        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["error_code"], "InternalError");
        assert_eq!(value["message"], "Internal server error");
        assert!(!String::from_utf8_lossy(&body).contains("/private/media"));
        assert!(!String::from_utf8_lossy(&body).contains("secret"));
    }
}
