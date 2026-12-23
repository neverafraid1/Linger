//! Emby user ID parsing and shared access checks.

use axum::http::StatusCode;
use emby_core::error::{AppError, AppResult};
use uuid::Uuid;

pub use emby_app::access::*;

/// Parses an optional `UserId` query value with the observable Emby rules.
///
/// An explicit empty value is treated exactly like an omitted one. A nonempty
/// value that is not a GUID reaches Emby's GUID parser and produces its plain
/// text 500 rather than the API validation envelope.
pub fn parse_emby_query_user_id(requested: Option<&str>) -> AppResult<Option<Uuid>> {
    requested
        .filter(|value| !value.is_empty())
        .map(parse_emby_path_user_id)
        .transpose()
}

/// Parses a required user identifier from an Emby URL path.
pub fn parse_emby_path_user_id(value: &str) -> AppResult<Uuid> {
    Uuid::parse_str(value).map_err(|_| AppError::PlainText {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: "Unrecognized Guid format.".into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_user_id_matches_emby_empty_and_invalid_value_rules() {
        assert_eq!(parse_emby_query_user_id(None).unwrap(), None);
        assert_eq!(parse_emby_query_user_id(Some("")).unwrap(), None);
        assert_eq!(
            parse_emby_query_user_id(Some("0e2a5770617b4ba2ae981f2462c14076")).unwrap(),
            Some(Uuid::parse_str("0e2a5770-617b-4ba2-ae98-1f2462c14076").unwrap())
        );

        match parse_emby_query_user_id(Some("not-an-id")).unwrap_err() {
            AppError::PlainText { status, message } => {
                assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
                assert_eq!(message, "Unrecognized Guid format.");
            }
            error => panic!("expected Emby GUID error, got {error:?}"),
        }
    }

    #[test]
    fn path_user_id_matches_emby_invalid_value_rule() {
        match parse_emby_path_user_id("not-an-id").unwrap_err() {
            AppError::PlainText { status, message } => {
                assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
                assert_eq!(message, "Unrecognized Guid format.");
            }
            error => panic!("expected Emby GUID error, got {error:?}"),
        }
    }
}
