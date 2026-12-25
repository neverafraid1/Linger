//! User defaults and password operations shared by account management and imports.

use argon2::{Argon2, PasswordHash, PasswordHasher, PasswordVerifier, password_hash::SaltString};
use emby_core::error::{AppError, AppResult};
use serde_json::{Value, json};
use std::sync::OnceLock;
use uuid::Uuid;

pub fn hash_password(password: &str) -> AppResult<String> {
    let salt = SaltString::encode_b64(Uuid::new_v4().as_bytes())
        .map_err(|error| AppError::InternalError(format!("Password salt failed: {error}")))?;
    let argon2 = Argon2::default();
    argon2
        .hash_password(password.as_bytes(), &salt)
        .map(|h| h.to_string())
        .map_err(|e| AppError::InternalError(format!("Password hash failed: {e}")))
}

pub fn verify_password(password: &str, hash: &str) -> bool {
    if hash.is_empty() {
        return password.is_empty();
    }
    let parsed = PasswordHash::new(hash).ok();
    parsed
        .map(|h| {
            Argon2::default()
                .verify_password(password.as_bytes(), &h)
                .is_ok()
        })
        .unwrap_or(false)
}

/// Precomputed valid Argon2 hash used to equalize authentication timing when a
/// requested username does not exist.
pub fn dummy_password_hash() -> &'static str {
    static DUMMY: OnceLock<String> = OnceLock::new();
    DUMMY.get_or_init(|| {
        hash_password("linlang-dummy-timing-sentinel").unwrap_or_else(|_| {
            // Static valid Argon2id PHC string with default parameters as a panic-free fallback.
            "$argon2id$v=19$m=19456,t=2,p=1$AAAAAAAAAAAAAAAAAAAAAA$AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".to_string()
        })
    })
}

pub fn password_hash_for(password: &str) -> AppResult<String> {
    if password.is_empty() {
        Ok(String::new())
    } else {
        hash_password(password)
    }
}

pub fn generate_password_reset_pin() -> String {
    let n = (Uuid::new_v4().as_u128() % 1_000_000) as u32;
    format!("{n:06}")
}

pub fn default_user_policy() -> Value {
    json!({
        "IsAdministrator": false,
        "IsHidden": false,
        "IsHiddenRemotely": true,
        "IsHiddenFromUnusedDevices": false,
        "IsDisabled": false,
        "LockedOutDate": 0,
        "AllowTagOrRating": false,
        "BlockedTags": [],
        "IsTagBlockingModeInclusive": false,
        "IncludeTags": [],
        "EnableUserPreferenceAccess": true,
        "AccessSchedules": [],
        "BlockUnratedItems": [],
        "EnableRemoteControlOfOtherUsers": false,
        "EnableSharedDeviceControl": true,
        "EnableRemoteAccess": true,
        "EnableLiveTvManagement": false,
        "EnableLiveTvAccess": false,
        "EnableMediaPlayback": true,
        "EnableAudioPlaybackTranscoding": true,
        "EnableVideoPlaybackTranscoding": true,
        "AutoRemoteQuality": 0,
        "EnablePlaybackRemuxing": true,
        "EnableContentDeletion": false,
        "RestrictedFeatures": [],
        "EnableContentDeletionFromFolders": [],
        "EnableContentDownloading": true,
        "EnableSubtitleDownloading": true,
        "EnableSubtitleManagement": false,
        "EnableSyncTranscoding": true,
        "EnableMediaConversion": true,
        "EnabledChannels": [],
        "EnableAllChannels": true,
        "EnabledFolders": [],
        "EnableAllFolders": true,
        "InvalidLoginAttemptCount": 0,
        "EnablePublicSharing": true,
        "RemoteClientBitrateLimit": 0,
        "ExcludedSubFolders": [],
        "SimultaneousStreamLimit": 0,
        "EnabledDevices": [],
        "EnableAllDevices": true,
        "AllowCameraUpload": true,
        "AllowSharingPersonalItems": false,
    })
}

pub fn default_user_configuration() -> Value {
    json!({
        "PlayDefaultAudioTrack": true,
        "DisplayMissingEpisodes": false,
        "SubtitleMode": "Smart",
        "OrderedViews": [],
        "LatestItemsExcludes": [],
        "MyMediaExcludes": [],
        "HidePlayedInLatest": true,
        "HidePlayedInMoreLikeThis": false,
        "HidePlayedInSuggestions": false,
        "RememberAudioSelections": true,
        "RememberSubtitleSelections": true,
        "EnableNextEpisodeAutoPlay": true,
        "ResumeRewindSeconds": 0,
        "IntroSkipMode": "ShowButton",
        "EnableLocalPassword": false,
    })
}

fn apply_user_defaults(defaults: Value, stored: &Value, optional_fields: &[&str]) -> Value {
    let Some(stored) = stored.as_object() else {
        return defaults;
    };
    let mut merged = defaults.as_object().cloned().unwrap_or_default();
    for (key, value) in stored {
        if value.is_null() {
            continue;
        }
        if merged.contains_key(key) || optional_fields.contains(&key.as_str()) {
            merged.insert(key.clone(), value.clone());
        }
    }
    Value::Object(merged)
}

pub fn effective_user_policy(policy: &Value) -> Value {
    let mut effective = apply_user_defaults(
        default_user_policy(),
        policy,
        &[
            "MaxParentalRating",
            "AuthenticationProviderId",
            "BlockedMediaFolders",
        ],
    );

    // Linlang deliberately excludes Live TV/IPTV/DVR. Existing databases may
    // contain Emby-style defaults with these permissions enabled, so constrain
    // the capability at the response boundary as well as for new users.
    if let Some(policy) = effective.as_object_mut() {
        policy.insert("EnableLiveTvManagement".into(), Value::Bool(false));
        policy.insert("EnableLiveTvAccess".into(), Value::Bool(false));
    }
    effective
}

pub fn effective_user_configuration(configuration: &Value) -> Value {
    apply_user_defaults(
        default_user_configuration(),
        configuration,
        &[
            "AudioLanguagePreference",
            "SubtitleLanguagePreference",
            "EnableDisplayMirroring",
        ],
    )
}

pub fn preserve_private_user_configuration(existing: &Value, replacement: &Value) -> Value {
    let mut replacement = replacement.as_object().cloned().unwrap_or_default();
    let Some(existing) = existing.as_object() else {
        return Value::Object(replacement);
    };
    for key in [
        "DisplayPreferences",
        "TypedSettings",
        // Displayed libraries are updated through the dedicated views
        // endpoint. Keeping this value avoids a stale full-configuration
        // update (for example from another tab in the admin UI) undoing a
        // just-saved library order.
        "OrderedViews",
        // This marker makes an explicitly empty OrderedViews list mean
        // "hide every library" instead of the legacy default "show all".
        "LinlangLibraryDisplayConfigured",
        // Keep the complete order, including hidden libraries, separate from
        // the visible subset stored in OrderedViews.
        "LinlangLibraryDisplayOrder",
    ] {
        if let Some(value) = existing.get(key) {
            replacement.insert(key.to_string(), value.clone());
        }
    }
    Value::Object(replacement)
}
