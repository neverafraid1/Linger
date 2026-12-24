//! Emby user ID parsing and shared access checks.

use axum::http::StatusCode;
use emby_core::error::{AppError, AppResult};
use uuid::Uuid;

use crate::middleware::auth::AuthenticatedUser;

pub use emby_app::access::*;

pub fn require_admin(auth: &AuthenticatedUser) -> AppResult<()> {
    if !auth.is_admin {
        return Err(AppError::Forbidden("Admin access required".into()));
    }
    Ok(())
}

pub fn emby_guid_format_error() -> AppError {
    AppError::PlainText {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: "Unrecognized Guid format.".into(),
    }
}

pub fn emby_object_ref_error() -> AppError {
    AppError::PlainText {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: "Object reference not set to an instance of an object.".into(),
    }
}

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
    Uuid::parse_str(value).map_err(|_| emby_guid_format_error())
}

pub fn authorized_item_path_user_id(
    auth: &AuthenticatedUser,
    raw_user_id: &str,
) -> AppResult<Uuid> {
    let user_id = parse_emby_path_user_id(raw_user_id)?;
    if !auth.is_admin && auth.user_id != user_id {
        return Err(AppError::Forbidden(
            "Cannot access another user's items".into(),
        ));
    }
    Ok(user_id)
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

    #[test]
    fn item_paths_allow_the_owner_or_an_admin_after_parsing() -> AppResult<()> {
        let mut auth = AuthenticatedUser {
            user_id: Uuid::new_v4(),
            is_admin: false,
            is_api_key: false,
            device_id: String::new(),
            client_name: None,
            token: String::new(),
            session_id: String::new(),
        };
        let own = auth.user_id.simple().to_string();
        let other = Uuid::new_v4();
        let path = other.to_string();
        assert_eq!(authorized_item_path_user_id(&auth, &own)?, auth.user_id);
        assert!(matches!(
            authorized_item_path_user_id(&auth, "invalid"),
            Err(AppError::PlainText { .. })
        ));
        assert!(matches!(
            authorized_item_path_user_id(&auth, &path),
            Err(AppError::Forbidden(message)) if message == "Cannot access another user's items"
        ));
        assert!(matches!(
            require_admin(&auth),
            Err(AppError::Forbidden(message)) if message == "Admin access required"
        ));
        auth.is_admin = true;
        require_admin(&auth)?;
        assert_eq!(authorized_item_path_user_id(&auth, &path)?, other);
        Ok(())
    }
}
