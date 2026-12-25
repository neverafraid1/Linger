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

    #[error("{0}")]
    Conflict(String),

    #[error("{message}")]
    TooManyRequests {
        message: String,
        retry_after_secs: u64,
    },

    #[error("验证错误: {0}")]
    ValidationError(String),

    #[error("{0}")]
    BadGateway(String),

    #[error("{0}")]
    GatewayTimeout(String),

    #[error("{0}")]
    ServiceUnavailable(String),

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

impl AppError {
    pub fn plain_text_status(status_code: u16, message: impl Into<String>) -> Self {
        Self::PlainText {
            status: StatusCode::from_u16(status_code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            message: message.into(),
        }
    }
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

        if let AppError::TooManyRequests {
            message,
            retry_after_secs,
        } = self
        {
            let body = json!({
                "error_code": "TooManyRequests",
                "message": message,
            });
            return (
                StatusCode::TOO_MANY_REQUESTS,
                [(
                    axum::http::header::RETRY_AFTER,
                    retry_after_secs.max(1).to_string(),
                )],
                Json(body),
            )
                .into_response();
        }

        let (status, error_code) = match &self {
            AppError::PlainText { .. } | AppError::TooManyRequests { .. } => {
                unreachable!("special errors return above")
            }
            AppError::NotFound(_) => (StatusCode::NOT_FOUND, "NotFound"),
            AppError::Unauthorized(_) => (StatusCode::UNAUTHORIZED, "Unauthorized"),
            AppError::Forbidden(_) => (StatusCode::FORBIDDEN, "Forbidden"),
            AppError::Conflict(_) => (StatusCode::CONFLICT, "Conflict"),
            AppError::ValidationError(_) => (StatusCode::BAD_REQUEST, "ValidationError"),
            AppError::BadGateway(_) => (StatusCode::BAD_GATEWAY, "BadGateway"),
            AppError::GatewayTimeout(_) => (StatusCode::GATEWAY_TIMEOUT, "GatewayTimeout"),
            AppError::ServiceUnavailable(_) => {
                (StatusCode::SERVICE_UNAVAILABLE, "ServiceUnavailable")
            }
            AppError::InternalError(_) => (StatusCode::INTERNAL_SERVER_ERROR, "InternalError"),
            AppError::DatabaseError(_) => (StatusCode::INTERNAL_SERVER_ERROR, "DatabaseError"),
            AppError::MediaProbeError { .. } => {
                (StatusCode::INTERNAL_SERVER_ERROR, "MediaProbeError")
            }
            AppError::TranscodeError(_) => (StatusCode::INTERNAL_SERVER_ERROR, "TranscodeError"),
            AppError::IoError(_) => (StatusCode::INTERNAL_SERVER_ERROR, "IoError"),
        };

        let message = match &self {
            // Database errors, local paths, FFmpeg commands and internal failures
            // belong in server logs, not in responses visible to clients.
            AppError::InternalError(_)
            | AppError::DatabaseError(_)
            | AppError::MediaProbeError { .. }
            | AppError::TranscodeError(_)
            | AppError::IoError(_) => {
                tracing::error!(error = %self, error_code, "request failed");
                "Internal server error".to_string()
            }
            AppError::BadGateway(_)
            | AppError::GatewayTimeout(_)
            | AppError::ServiceUnavailable(_) => {
                tracing::warn!(
                    error = %self,
                    error_code,
                    status = status.as_u16(),
                    "upstream or availability request failed"
                );
                self.to_string()
            }
            _ => self.to_string(),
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
        let response = AppError::plain_text_status(
            403,
            "User compat-user does not have access to ManageServer feature.",
        )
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

    #[tokio::test]
    async fn upstream_and_availability_errors_return_non_500_with_actionable_messages() {
        let cases = [
            (
                AppError::BadGateway("源 Emby 服务返回异常状态（HTTP 502）".into()),
                StatusCode::BAD_GATEWAY,
                "BadGateway",
                "源 Emby 服务返回异常状态（HTTP 502）",
            ),
            (
                AppError::GatewayTimeout("连接源 Emby 超时".into()),
                StatusCode::GATEWAY_TIMEOUT,
                "GatewayTimeout",
                "连接源 Emby 超时",
            ),
            (
                AppError::ServiceUnavailable("上游 API 触发限流，请稍后重试".into()),
                StatusCode::SERVICE_UNAVAILABLE,
                "ServiceUnavailable",
                "上游 API 触发限流，请稍后重试",
            ),
        ];

        for (error, expected_status, expected_code, expected_message) in cases {
            let response = error.into_response();
            assert_eq!(response.status(), expected_status);
            let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(value["error_code"], expected_code);
            assert_eq!(value["message"], expected_message);
        }
    }
}
