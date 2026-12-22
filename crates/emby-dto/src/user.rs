//! User-related DTOs for Emby API compatibility.

use serde::{Deserialize, Serialize};

/// Request body for authenticating by username.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct AuthenticateUserByName {
    #[serde(alias = "username")]
    pub username: Option<String>,
    #[serde(alias = "pw")]
    pub pw: Option<String>,
    #[serde(alias = "password")]
    pub password: Option<String>,
}
