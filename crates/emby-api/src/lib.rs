#![recursion_limit = "256"]

pub mod localization_data;
pub(crate) mod media_io;
pub mod middleware;
pub mod query;
pub mod router;
pub mod routes;
pub mod state;

pub use emby_app::types::{BackupStatus, EMBY_COMPAT_VERSION, ServerControl, emby_date};
pub use emby_app::user_helpers;
pub use emby_app::{
    backup, bif, emby_migration, opensubtitles, playback_reporting, resource_ids, scrobble,
    webhooks,
};

#[cfg(test)]
mod tests {
    use super::scrobble::ScrobbleClientError;
    use axum::{http::StatusCode, response::IntoResponse};

    #[test]
    fn sessions_and_webhooks_report_the_same_emby_version() {
        assert_eq!(
            super::routes::sessions::EMBY_COMPAT_VERSION,
            super::EMBY_COMPAT_VERSION
        );
    }

    #[test]
    fn account_and_import_defaults_agree() {
        use super::{routes::users, user_helpers};

        assert_eq!(
            users::default_user_policy(),
            user_helpers::default_user_policy()
        );
        assert_eq!(
            users::default_user_configuration(),
            user_helpers::default_user_configuration()
        );
        assert_eq!(
            users::password_hash_for("").unwrap(),
            user_helpers::password_hash_for("").unwrap()
        );
    }

    #[test]
    fn scrobble_reauthentication_preserves_the_local_login() {
        let error = ScrobbleClientError::ReauthRequired("expired".into()).into_api_error();
        assert_eq!(error.into_response().status(), StatusCode::CONFLICT);
    }
}
