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
        "EnableContentDownloading": false,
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

pub const LINLANG_TRACK_PREFERENCE_CONFIG_KEYS: [&str; 6] = [
    "LinlangAudioLanguageOrder",
    "LinlangSubtitleLanguageOrder",
    "LinlangPreferExternalSubtitles",
    "LinlangPreferAssSubtitles",
    "LinlangPreferTextSubtitles",
    "LinlangCustomSubtitleMode",
];

fn non_empty_subtitle_mode(user_config: &Value) -> Option<String> {
    user_config
        .get("SubtitleMode")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|mode| !mode.is_empty())
        .map(emby_core::state::sanitize_subtitle_mode)
}

/// Returns whether a stored user configuration carries an explicit per-user
/// `SubtitleMode` override rather than inheriting the server global default.
pub fn has_explicit_custom_subtitle_mode(user_config: &Value) -> bool {
    match user_config
        .get("LinlangCustomSubtitleMode")
        .and_then(Value::as_bool)
    {
        Some(custom) => custom,
        None => non_empty_subtitle_mode(user_config).is_some_and(|mode| mode != "Smart"),
    }
}

/// Resolves the effective `SubtitleMode` consistently for both User API
/// responses and `PlaybackInfo` track selection.
pub fn resolve_effective_subtitle_mode(user_config: &Value, global_mode: &str) -> String {
    let fallback = emby_core::state::sanitize_subtitle_mode(global_mode);
    match user_config
        .get("LinlangCustomSubtitleMode")
        .and_then(Value::as_bool)
    {
        Some(true) => non_empty_subtitle_mode(user_config).unwrap_or(fallback),
        Some(false) => fallback,
        None => match non_empty_subtitle_mode(user_config) {
            Some(mode) if mode != "Smart" => mode,
            _ => fallback,
        },
    }
}

pub fn effective_user_configuration(configuration: &Value) -> Value {
    apply_user_defaults(
        default_user_configuration(),
        configuration,
        &[
            "AudioLanguagePreference",
            "SubtitleLanguagePreference",
            "EnableDisplayMirroring",
            "LinlangAudioLanguageOrder",
            "LinlangSubtitleLanguageOrder",
            "LinlangPreferExternalSubtitles",
            "LinlangPreferAssSubtitles",
            "LinlangPreferTextSubtitles",
            "LinlangCustomSubtitleMode",
        ],
    )
}

pub fn effective_user_configuration_with_global(
    configuration: &Value,
    global_subtitle_mode: &str,
) -> Value {
    let mut effective = effective_user_configuration(configuration);
    let effective_mode = resolve_effective_subtitle_mode(configuration, global_subtitle_mode);
    if let Some(obj) = effective.as_object_mut() {
        obj.insert("SubtitleMode".into(), Value::String(effective_mode));
    }
    effective
}

pub fn preserve_private_user_configuration(existing: &Value, replacement: &Value) -> Value {
    let mut replacement = replacement.as_object().cloned().unwrap_or_default();
    let existing = existing.as_object();
    if let Some(existing) = existing {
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
    }
    for key in LINLANG_TRACK_PREFERENCE_CONFIG_KEYS {
        match replacement.get(key) {
            None => {
                if let Some(value) = existing.and_then(|obj| obj.get(key))
                    && !value.is_null()
                {
                    replacement.insert(key.to_string(), value.clone());
                }
            }
            Some(Value::Null) => {
                replacement.remove(key);
            }
            Some(_) => {}
        }
    }
    Value::Object(replacement)
}

struct SubtitleOverrideContext {
    prev_effective_mode: String,
    prev_custom: bool,
    incoming_explicit_custom: Option<bool>,
    incoming_subtitle_mode: Option<String>,
}

fn extract_subtitle_override_context(
    existing: &Value,
    incoming: &Value,
    global_mode: &str,
) -> SubtitleOverrideContext {
    let prev_effective_mode = resolve_effective_subtitle_mode(existing, global_mode);
    let prev_custom = has_explicit_custom_subtitle_mode(existing);
    let incoming_explicit_custom = match incoming.get("LinlangCustomSubtitleMode") {
        Some(Value::Bool(explicit)) => Some(*explicit),
        Some(Value::Null) => Some(false),
        _ => None,
    };
    let incoming_subtitle_mode = incoming
        .get("SubtitleMode")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|mode| !mode.is_empty())
        .map(emby_core::state::sanitize_subtitle_mode);
    SubtitleOverrideContext {
        prev_effective_mode,
        prev_custom,
        incoming_explicit_custom,
        incoming_subtitle_mode,
    }
}

fn apply_custom_subtitle_mode_marker(
    obj: &mut serde_json::Map<String, Value>,
    ctx: &SubtitleOverrideContext,
) {
    let custom = match ctx.incoming_explicit_custom {
        Some(explicit) => explicit,
        None => {
            ctx.prev_custom
                || ctx
                    .incoming_subtitle_mode
                    .as_deref()
                    .is_some_and(|mode| !ctx.prev_effective_mode.eq_ignore_ascii_case(mode))
        }
    };
    if custom {
        obj.insert("LinlangCustomSubtitleMode".into(), Value::Bool(true));
    } else {
        obj.remove("LinlangCustomSubtitleMode");
        obj.remove("SubtitleMode");
    }
}

fn merge_user_configuration_with_subtitle_override(
    existing: &Value,
    incoming: &Value,
    global_mode: &str,
) -> Value {
    let ctx = extract_subtitle_override_context(existing, incoming, global_mode);
    let mut merged = preserve_private_user_configuration(existing, incoming);
    if let Some(obj) = merged.as_object_mut() {
        apply_custom_subtitle_mode_marker(obj, &ctx);
    }
    merged
}

fn apply_partial_configuration_update(config: &mut Value, body: &Value, global_mode: &str) {
    let ctx = extract_subtitle_override_context(config, body, global_mode);
    let Some(new_obj) = body.as_object() else {
        return;
    };
    if !config.is_object() {
        *config = json!({});
    }
    let Some(obj) = config.as_object_mut() else {
        return;
    };
    for (k, v) in new_obj {
        // Library display is updated atomically through
        // /Users/{id}/Views/DisplayPreferences. Do not let an unrelated
        // stale partial configuration overwrite it.
        if matches!(
            k.as_str(),
            "OrderedViews" | "LinlangLibraryDisplayConfigured" | "LinlangLibraryDisplayOrder"
        ) {
            continue;
        }
        if v.is_null() && LINLANG_TRACK_PREFERENCE_CONFIG_KEYS.contains(&k.as_str()) {
            obj.remove(k);
            continue;
        }
        obj.insert(k.clone(), v.clone());
    }
    apply_custom_subtitle_mode_marker(obj, &ctx);
}

pub enum ConfigurationUpdate<'a> {
    Replace(&'a Value),
    Patch(&'a Value),
}

pub async fn update_configuration(
    state: &emby_core::state::AppState,
    uid: Uuid,
    name: Option<&str>,
    update: ConfigurationUpdate<'_>,
) -> AppResult<bool> {
    let mode = state
        .runtime_config
        .read()
        .await
        .playback_track_preferences
        .subtitle_mode
        .clone();
    let updated =
        emby_db::repo::users::update_name_and_configuration_with(&state.db, uid, name, |config| {
            match update {
                ConfigurationUpdate::Replace(body) => {
                    *config = merge_user_configuration_with_subtitle_override(config, body, &mode);
                }
                ConfigurationUpdate::Patch(body) => {
                    apply_partial_configuration_update(config, body, &mode)
                }
            }
        })
        .await?;
    if updated {
        state.invalidate_user_media_read_cache(uid).await;
        if let Some(name) = name {
            state.refresh_cached_user_name(uid, name).await;
        }
    }
    Ok(updated)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effective_user_configuration_with_global_applies_global_mode_unless_custom() {
        let inherited = effective_user_configuration_with_global(&json!({}), "Always");
        assert_eq!(inherited["SubtitleMode"], "Always");

        let default_smart_inherits =
            effective_user_configuration_with_global(&json!({ "SubtitleMode": "Smart" }), "Always");
        assert_eq!(default_smart_inherits["SubtitleMode"], "Always");

        let explicit_false_inherits = effective_user_configuration_with_global(
            &json!({
                "LinlangCustomSubtitleMode": false,
                "SubtitleMode": "None"
            }),
            "Always",
        );
        assert_eq!(explicit_false_inherits["SubtitleMode"], "Always");

        // Upgraded or migrated users who had an explicit non-Smart SubtitleMode
        // without LinlangCustomSubtitleMode preserve their override in both User API and PlaybackInfo.
        let upgraded_custom =
            effective_user_configuration_with_global(&json!({ "SubtitleMode": "Always" }), "Smart");
        assert_eq!(upgraded_custom["SubtitleMode"], "Always");
        assert_eq!(
            resolve_effective_subtitle_mode(&json!({ "SubtitleMode": "Always" }), "Smart"),
            "Always"
        );
        assert!(has_explicit_custom_subtitle_mode(
            &json!({ "SubtitleMode": "Always" })
        ));
        assert!(!has_explicit_custom_subtitle_mode(
            &json!({ "SubtitleMode": "Smart" })
        ));

        let custom = effective_user_configuration_with_global(
            &json!({
                "LinlangCustomSubtitleMode": true,
                "SubtitleMode": "Smart",
                "LinlangAudioLanguageOrder": ["zh-mandarin", "original"],
                "LinlangPreferExternalSubtitles": false
            }),
            "Always",
        );
        assert_eq!(custom["SubtitleMode"], "Smart");
        assert_eq!(custom["LinlangCustomSubtitleMode"], true);
        assert_eq!(
            custom["LinlangAudioLanguageOrder"],
            json!(["zh-mandarin", "original"])
        );
        assert_eq!(custom["LinlangPreferExternalSubtitles"], false);
    }

    #[test]
    fn default_user_policy_disables_content_downloading_by_default() {
        assert_eq!(default_user_policy()["EnableContentDownloading"], false);
        assert_eq!(
            effective_user_policy(&json!({}))["EnableContentDownloading"],
            false
        );
        assert_eq!(
            effective_user_policy(&json!({ "EnableContentDownloading": true }))["EnableContentDownloading"],
            true
        );
    }

    #[test]
    fn preserve_private_user_configuration_preserves_missing_track_keys_and_allows_clear_or_replace()
     {
        let existing = json!({
            "OrderedViews": ["1"],
            "LinlangAudioLanguageOrder": ["zh-mandarin", "original"],
            "LinlangSubtitleLanguageOrder": ["zh-hans"],
            "LinlangPreferAssSubtitles": false,
            "LinlangCustomSubtitleMode": true
        });
        // Emby client payload omits Linlang* keys -> preserved; Admin UI sends null -> removed; sends value -> replaced
        let replacement = json!({
            "OrderedViews": [],
            "LinlangAudioLanguageOrder": null,
            "LinlangSubtitleLanguageOrder": ["eng"]
        });
        let merged = preserve_private_user_configuration(&existing, &replacement);
        assert_eq!(merged["OrderedViews"], json!(["1"]));
        assert!(merged.get("LinlangAudioLanguageOrder").is_none());
        assert_eq!(merged["LinlangSubtitleLanguageOrder"], json!(["eng"]));
        assert_eq!(merged["LinlangPreferAssSubtitles"], false);
        assert_eq!(merged["LinlangCustomSubtitleMode"], true);
    }
}
