//! Per-user library visibility helpers.
//!
//! Emby stores library grants on `UserPolicy`: an unrestricted user has
//! `EnableAllFolders`, otherwise `EnabledFolders` is the allow list. Emby
//! accepts legacy blocked-folder fields in user-policy payloads but does not
//! apply them to library visibility. Keep the evaluation in one place so
//! browse, detail and streaming routes cannot drift apart.

use emby_core::error::{AppError, AppResult};
use emby_core::state::AppState;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

use crate::resource_ids::parse_media_id;

async fn user_policy(state: &AppState, user_id: Uuid) -> AppResult<Value> {
    if let Some(policy) = state.cached_user_policy(user_id).await {
        return Ok(policy);
    }
    let epoch = state.auth_cache_epoch();
    let policy = emby_db::repo::users::get_policy(&state.db, user_id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("User {user_id} not found")))?;
    state
        .cache_user_policy_if_current(user_id, policy.clone(), epoch)
        .await;
    Ok(policy)
}

#[derive(Clone, Debug)]
pub struct TagVisibilityPolicy {
    pub tags: Vec<String>,
    pub inclusive: bool,
}

/// Request-scoped snapshot of a user's access constraints so browse routes
/// fetch `UserPolicy` and visible libraries at most once per request.
#[derive(Clone, Debug)]
pub struct UserAccessContext {
    pub is_admin: bool,
    pub can_download: bool,
    pub visible_library_ids: Vec<i64>,
    pub parental_rating_limit: Option<i32>,
    pub tag_visibility_policy: Option<TagVisibilityPolicy>,
}

impl UserAccessContext {
    pub async fn for_user(state: &AppState, user_id: Uuid) -> AppResult<Self> {
        Self::load(state, user_id).await
    }

    pub async fn load(state: &AppState, user_id: Uuid) -> AppResult<Self> {
        Self::load_for_app_state(state, user_id).await
    }

    pub async fn load_for_app_state(state: &AppState, user_id: Uuid) -> AppResult<Self> {
        Self::load_with_permissions(state, user_id)
            .await
            .map(|(ctx, _)| ctx)
    }

    async fn load_with_permissions(
        state: &AppState,
        user_id: Uuid,
    ) -> AppResult<(Self, MediaPermissions)> {
        let visible_epoch = state.visible_library_ids_epoch();
        let permissions = MediaPermissions::load(state, user_id).await?;
        let Some(policy) = permissions.0.as_ref() else {
            let ctx = Self {
                is_admin: false,
                can_download: true,
                visible_library_ids: visible_library_ids(state, user_id).await?,
                parental_rating_limit: None,
                tag_visibility_policy: None,
            };
            return Ok((ctx, permissions));
        };
        let is_admin = policy
            .get("IsAdministrator")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let visible_library_ids =
            visible_library_ids_with_policy_at_epoch(state, user_id, policy, visible_epoch).await?;
        let ctx = Self {
            is_admin,
            can_download: permissions.allows("EnableContentDownloading"),
            visible_library_ids,
            parental_rating_limit: policy_parental_rating_limit(policy),
            tag_visibility_policy: extract_tag_visibility_policy(policy),
        };
        Ok((ctx, permissions))
    }

    pub fn apply_to_item_query(&self, query: &mut emby_db::repo::items::ItemQuery) {
        query.library_ids = Some(self.visible_library_ids.clone());
        query.parental_rating_limit = self.parental_rating_limit;
        if let Some(policy) = &self.tag_visibility_policy {
            query.policy_tag_blocking_mode_inclusive = policy.inclusive;
            query.policy_blocked_tags = Some(policy.tags.clone());
        }
    }

    pub fn policy_tags(&self) -> Option<&[String]> {
        self.tag_visibility_policy
            .as_ref()
            .map(|policy| policy.tags.as_slice())
    }

    pub fn policy_inclusive(&self) -> bool {
        self.tag_visibility_policy
            .as_ref()
            .is_some_and(|policy| policy.inclusive)
    }

    pub fn visibility_policy(&self) -> emby_db::repo::VisibilityPolicy<'_> {
        emby_db::repo::VisibilityPolicy {
            parental_rating_limit: self.parental_rating_limit,
            blocked_tags: self.policy_tags(),
            tag_blocking_mode_inclusive: self.policy_inclusive(),
        }
    }

    /// Evaluates library visibility, `MaxParentalRating`, and `BlockedTags`
    /// (both exclusive and `IsTagBlockingModeInclusive` modes) in memory using
    /// the exact same rating table and trimmed case-insensitive tag semantics
    /// as PostgreSQL `apply_to_item_query` / `policy_filter_sql`.
    pub fn can_view_item_fields(
        &self,
        library_id: i64,
        official_rating: Option<&str>,
        tags: &Value,
    ) -> bool {
        self.visible_library_ids.contains(&library_id)
            && matches_sql_parental_rating_limit(official_rating, self.parental_rating_limit)
            && self.matches_tag_visibility_policy(tags)
    }

    fn matches_tag_visibility_policy(&self, tags: &Value) -> bool {
        let Some(policy) = self.tag_visibility_policy.as_ref() else {
            return true;
        };
        if !policy.tags.iter().any(|tag| !tag.trim().is_empty()) {
            return true;
        }
        let has_match = tags.as_array().is_some_and(|entries| {
            entries.iter().filter_map(Value::as_str).any(|entry| {
                let trimmed = entry.trim();
                if trimmed.is_empty() {
                    return false;
                }
                if trimmed.is_ascii() {
                    policy
                        .tags
                        .iter()
                        .map(|tag| tag.trim())
                        .any(|policy_tag| policy_tag.eq_ignore_ascii_case(trimmed))
                } else {
                    let normalized = trimmed.to_lowercase();
                    policy.tags.iter().any(|policy_tag| {
                        let pt = policy_tag.trim();
                        pt == normalized || (!pt.is_ascii() && pt.to_lowercase() == normalized)
                    })
                }
            })
        });
        if policy.inclusive {
            has_match
        } else {
            !has_match
        }
    }
}

fn matches_sql_parental_rating_limit(official_rating: Option<&str>, limit: Option<i32>) -> bool {
    let Some(limit) = limit else {
        return true;
    };
    if limit < 0 {
        return false;
    }
    let trimmed = official_rating.map(str::trim).unwrap_or("");
    // Match `BTRIM(official_rating) ~ '^[0-9]+$'` in `PARENTAL_RATING_VALUE_SQL`:
    // signed strings like `"-5"` are not pure ASCII digits and map to 1000 in SQL.
    if !trimmed.is_empty()
        && (trimmed.starts_with('-') || trimmed.starts_with('+'))
        && trimmed[1..].bytes().all(|b| b.is_ascii_digit())
    {
        return 1000 <= limit;
    }
    emby_db::repo::items::matches_parental_rating_limit(official_rating, Some(limit))
}

fn extract_tag_visibility_policy(policy: &Value) -> Option<TagVisibilityPolicy> {
    if policy
        .get("IsAdministrator")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return None;
    }
    let blocked_tags = policy
        .get("BlockedTags")
        .and_then(Value::as_array)
        .map(|tags| {
            tags.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|tag| !tag.is_empty())
                .map(str::to_lowercase)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    if blocked_tags.is_empty() {
        return None;
    }
    let inclusive = policy
        .get("IsTagBlockingModeInclusive")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Some(TagVisibilityPolicy {
        tags: blocked_tags,
        inclusive,
    })
}

fn policy_ids(policy: &Value, key: &str) -> Vec<i64> {
    policy
        .get(key)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|value| match value {
            Value::String(s) => parse_media_id(s),
            Value::Number(n) => n.as_i64().filter(|id| *id > 3),
            _ => None,
        })
        .collect()
}

/// Returns every library the user may browse. Administrators always retain
/// access to all libraries, matching the server-side policy behavior.
pub async fn visible_library_ids(state: &AppState, user_id: Uuid) -> AppResult<Vec<i64>> {
    if let Some(library_ids) = state.cached_visible_library_ids(user_id).await {
        return Ok(library_ids);
    }

    let epoch = state.visible_library_ids_epoch();
    if user_id.is_nil() {
        let ids = emby_db::repo::libraries::list_ids(&state.db).await?;
        state
            .cache_visible_library_ids_if_current(user_id, ids.clone(), epoch)
            .await;
        return Ok(ids);
    }

    let policy = user_policy(state, user_id).await?;
    visible_library_ids_with_policy_at_epoch(state, user_id, &policy, epoch).await
}

async fn visible_library_ids_with_policy_at_epoch(
    state: &AppState,
    user_id: Uuid,
    policy: &Value,
    expected_epoch: u64,
) -> AppResult<Vec<i64>> {
    if let Some(library_ids) = state.cached_visible_library_ids(user_id).await {
        return Ok(library_ids);
    }

    let rows = emby_db::repo::libraries::list_ids_and_types(&state.db).await?;
    Ok(
        resolve_and_cache_visible_library_ids_at_epoch(
            state,
            user_id,
            policy,
            rows,
            expected_epoch,
        )
        .await,
    )
}

async fn resolve_and_cache_visible_library_ids_at_epoch(
    state: &AppState,
    user_id: Uuid,
    policy: &Value,
    rows: Vec<(i64, bool)>,
    expected_epoch: u64,
) -> Vec<i64> {
    let is_admin = policy
        .get("IsAdministrator")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let enable_all = policy
        .get("EnableAllFolders")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let ids: Vec<i64> = if !is_admin && !enable_all {
        let enabled: HashSet<i64> = policy_ids(policy, "EnabledFolders").into_iter().collect();
        rows.into_iter()
            .filter_map(|(id, is_system_boxsets)| {
                (enabled.contains(&id) || is_system_boxsets).then_some(id)
            })
            .collect()
    } else {
        rows.into_iter().map(|(id, _)| id).collect()
    };
    state
        .cache_visible_library_ids_if_current(user_id, ids.clone(), expected_epoch)
        .await;
    ids
}

pub async fn can_access_library(
    state: &AppState,
    user_id: Uuid,
    library_id: i64,
) -> AppResult<bool> {
    Ok(visible_library_ids(state, user_id)
        .await?
        .into_iter()
        .any(|id| id == library_id))
}

fn policy_parental_rating_limit(policy: &Value) -> Option<i32> {
    if policy
        .get("IsAdministrator")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return None;
    }
    policy
        .get("MaxParentalRating")
        .and_then(Value::as_i64)
        .and_then(|value| i32::try_from(value).ok())
}

/// Read a single capability without constructing a complete effective policy.
/// Stored nulls inherit defaults. Unknown and unsupported flags stay disabled.
pub fn policy_flag_enabled(policy: &Value, flag: &str) -> bool {
    static DEFAULTS: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
    if matches!(flag, "EnableLiveTvManagement" | "EnableLiveTvAccess") {
        return false;
    }
    let defaults = DEFAULTS.get_or_init(crate::user_helpers::default_user_policy);
    let Some(default) = defaults.get(flag).and_then(Value::as_bool) else {
        return false;
    };
    match policy.get(flag) {
        None | Some(Value::Null) => default,
        Some(value) => value.as_bool().unwrap_or(false),
    }
}

/// An unbound API key has no user policy. Callers requiring a real user
/// (such as content deletion) must check that separately.
pub struct MediaPermissions(Option<Value>);

impl MediaPermissions {
    pub async fn load(state: &AppState, user_id: Uuid) -> AppResult<Self> {
        if user_id.is_nil() {
            return Ok(Self(None));
        }
        Ok(Self(Some(user_policy(state, user_id).await?)))
    }

    pub fn allows(&self, flag: &str) -> bool {
        self.0
            .as_ref()
            .is_none_or(|policy| policy_flag_enabled(policy, flag))
    }

    pub async fn denied_user_name(
        &self,
        state: &AppState,
        user_id: Uuid,
        flag: &str,
    ) -> AppResult<Option<String>> {
        if self.allows(flag) {
            return Ok(None);
        }
        let name = emby_db::repo::users::get_name_by_id(&state.db, user_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("User {user_id} not found")))?;
        Ok(Some(name))
    }
}

pub async fn policy_allows(state: &AppState, user_id: Uuid, flag: &str) -> AppResult<bool> {
    Ok(MediaPermissions::load(state, user_id).await?.allows(flag))
}

/// Returns the user name when a policy capability denies the operation. This
/// lets endpoints whose Emby contract uses a text/plain feature error preserve
/// that response shape instead of emitting the generic API error envelope.
pub async fn policy_denied_user_name(
    state: &AppState,
    user_id: Uuid,
    flag: &str,
) -> AppResult<Option<String>> {
    MediaPermissions::load(state, user_id)
        .await?
        .denied_user_name(state, user_id, flag)
        .await
}

async fn inherited_series_official_rating(
    state: &AppState,
    item: &emby_db::models::MediaItemRow,
    ctx: &UserAccessContext,
) -> AppResult<Option<String>> {
    if ctx.parental_rating_limit.is_none() || item.official_rating.is_some() {
        return Ok(None);
    }
    let Some(series_id) = item.series_id else {
        return Ok(None);
    };
    let series = emby_db::repo::items::get_by_id_projected(&state.db, series_id, true).await?;
    Ok(series
        .filter(|row| row.r#type == "Series")
        .and_then(|row| row.official_rating))
}

pub async fn require_item_row_access(
    state: &AppState,
    user_id: Uuid,
    item: &emby_db::models::MediaItemRow,
) -> AppResult<()> {
    let ctx = UserAccessContext::for_user(state, user_id).await?;
    require_item_row_access_with_context(state, &ctx, item).await
}

pub async fn require_item_row_access_with_context(
    state: &AppState,
    ctx: &UserAccessContext,
    item: &emby_db::models::MediaItemRow,
) -> AppResult<()> {
    let inherited = inherited_series_official_rating(state, item, ctx).await?;
    let effective_rating = item.official_rating.as_deref().or(inherited.as_deref());
    if !ctx.can_view_item_fields(item.library_id, effective_rating, &item.tags) {
        return Err(AppError::NotFound(format!("Item {} not found", item.id)));
    }
    Ok(())
}

pub async fn require_item_access(
    state: &AppState,
    user_id: Uuid,
    item_id: i64,
) -> AppResult<emby_db::models::MediaItemRow> {
    require_item_with_permissions(state, user_id, item_id)
        .await
        .map(|(row, _)| row)
}

pub async fn require_item_with_permissions(
    state: &AppState,
    user_id: Uuid,
    item_id: i64,
) -> AppResult<(emby_db::models::MediaItemRow, MediaPermissions)> {
    accessible_item_with_permissions(state, user_id, item_id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("Item {item_id} not found")))
}

/// Fetch a media item after applying library, parental-rating, and tag
/// visibility. `None` means that no media version owns this ID; callers which
/// also support virtual resources can then try their own namespace without
/// adding that lookup for every ordinary media request.
pub async fn item_if_accessible(
    state: &AppState,
    user_id: Uuid,
    item_id: i64,
) -> AppResult<Option<emby_db::models::MediaItemRow>> {
    Ok(accessible_item_with_permissions(state, user_id, item_id)
        .await?
        .map(|(row, _)| row))
}

async fn accessible_item_with_permissions(
    state: &AppState,
    user_id: Uuid,
    item_id: i64,
) -> AppResult<Option<(emby_db::models::MediaItemRow, MediaPermissions)>> {
    let Some(item) = emby_db::repo::items::get_by_id(&state.db, item_id).await? else {
        return Ok(None);
    };
    let (access, permissions) = UserAccessContext::load_with_permissions(state, user_id).await?;
    require_item_row_access_with_context(state, &access, &item).await?;
    Ok(Some((item, permissions)))
}

/// Validates a batch of items with one media lookup and one visibility lookup.
/// Keep the input order when reporting an inaccessible item so bulk mutation
/// routes retain the same externally observable error as single-item checks.
pub async fn require_items_access(
    state: &AppState,
    user_id: Uuid,
    item_ids: &[i64],
) -> AppResult<()> {
    if item_ids.is_empty() {
        return Ok(());
    }
    let items = emby_db::repo::items::get_by_ids(&state.db, item_ids).await?;
    let items_by_id: HashMap<i64, _> = items.into_iter().map(|item| (item.id, item)).collect();
    let ctx = UserAccessContext::for_user(state, user_id).await?;
    let inherited_series_ratings: HashMap<i64, Option<String>> =
        if ctx.parental_rating_limit.is_some() {
            let mut series_ids: Vec<i64> = items_by_id
                .values()
                .filter(|item| item.official_rating.is_none())
                .filter_map(|item| item.series_id)
                .collect();
            series_ids.sort_unstable();
            series_ids.dedup();
            if series_ids.is_empty() {
                HashMap::new()
            } else {
                emby_db::repo::items::get_by_ids(&state.db, &series_ids)
                    .await?
                    .into_iter()
                    .filter(|row| row.r#type == "Series")
                    .map(|row| (row.id, row.official_rating))
                    .collect()
            }
        } else {
            HashMap::new()
        };

    for item_id in item_ids {
        let Some(item) = items_by_id.get(item_id) else {
            return Err(AppError::NotFound(format!("Item {item_id} not found")));
        };
        let effective_rating = item.official_rating.as_deref().or_else(|| {
            item.series_id
                .and_then(|sid| inherited_series_ratings.get(&sid))
                .and_then(Option::as_deref)
        });
        if !ctx.can_view_item_fields(item.library_id, effective_rating, &item.tags) {
            return Err(AppError::NotFound(format!("Item {item_id} not found")));
        }
    }
    Ok(())
}

/// Resolves an optional media source within the item's canonical work after
/// checking the caller can access the requested item. Movie DTOs may expose
/// sibling physical versions from different paths with the same provider ID.
pub async fn require_item_media_source_access(
    state: &AppState,
    user_id: Uuid,
    item_id: i64,
    media_source_id: Option<&str>,
) -> AppResult<emby_db::models::MediaItemRow> {
    require_media_source_with_permissions(state, user_id, item_id, media_source_id)
        .await
        .map(|(row, _)| row)
}

pub async fn require_media_source_with_permissions(
    state: &AppState,
    user_id: Uuid,
    item_id: i64,
    media_source_id: Option<&str>,
) -> AppResult<(emby_db::models::MediaItemRow, MediaPermissions)> {
    let (item, permissions) = require_item_with_permissions(state, user_id, item_id).await?;
    let Some(media_source_id) = media_source_id.filter(|value| !value.trim().is_empty()) else {
        return Ok((item, permissions));
    };
    if media_source_id == format!("mediasource_{}", item.id) {
        return Ok((item, permissions));
    }
    let source_item = emby_db::repo::items::get_by_entity_media_source_id(
        &state.db,
        item.entity_id,
        media_source_id,
    )
    .await?
    .ok_or_else(|| AppError::ValidationError("Invalid media source ID".into()))?;
    if source_item.library_id != item.library_id {
        return Err(AppError::NotFound(format!(
            "Item {} not found",
            source_item.id
        )));
    }
    Ok((source_item, permissions))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn missing_policy_flag_uses_effective_user_policy_defaults() {
        // Permissive defaults remain enabled when omitted.
        assert!(policy_flag_enabled(&json!({}), "EnableMediaPlayback"));

        // Content downloading defaults to false for regular users unless explicitly enabled.
        assert!(!policy_flag_enabled(&json!({}), "EnableContentDownloading"));
        assert!(policy_flag_enabled(
            &json!({"EnableContentDownloading": true}),
            "EnableContentDownloading"
        ));
        assert!(!policy_flag_enabled(
            &json!({"EnableContentDownloading": false}),
            "EnableContentDownloading"
        ));

        // Restrictive Emby defaults (e.g. deletion, subtitle management) and
        // unknown capability flags must default to false when omitted.
        assert!(!policy_flag_enabled(&json!({}), "EnableContentDeletion"));
        assert!(policy_flag_enabled(
            &json!({"EnableContentDeletion": true}),
            "EnableContentDeletion"
        ));
        assert!(!policy_flag_enabled(&json!({}), "EnableSubtitleManagement"));
        assert!(!policy_flag_enabled(&json!({}), "UnknownFutureCapability"));
    }

    #[test]
    fn media_permissions_match_effective_policy_for_stored_overrides() {
        let policy = json!({
            "EnableMediaPlayback": null,
            "EnableVideoPlaybackTranscoding": "true",
            "EnableLiveTvAccess": true,
            "UnknownFutureCapability": true,
        });
        let effective = crate::user_helpers::effective_user_policy(&policy);
        let permissions = MediaPermissions(Some(policy));
        for flag in [
            "EnableMediaPlayback",
            "EnableVideoPlaybackTranscoding",
            "EnableLiveTvAccess",
            "UnknownFutureCapability",
        ] {
            assert_eq!(
                permissions.allows(flag),
                effective
                    .get(flag)
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                "{flag}",
            );
        }
        assert!(MediaPermissions(None).allows("EnableContentDownloading"));
    }

    #[test]
    fn enabled_folder_policy_accepts_decimal_library_ids() {
        let ids = policy_ids(&json!({ "EnabledFolders": ["10", "42"] }), "EnabledFolders");
        assert_eq!(ids, vec![10, 42]);
    }

    #[test]
    fn enabled_folder_policy_rejects_system_and_non_numeric_formats() {
        let ids = policy_ids(
            &json!({
                "EnabledFolders": [
                    "1",
                    "2",
                    "0",
                    "-5",
                    "0e2a5770-617b-4ba2-ae98-1f2462c14076",
                    "0E2A5770617B4BA2AE981F2462C14076",
                    "25"
                ]
            }),
            "EnabledFolders",
        );
        assert_eq!(ids, vec![25]);
    }

    #[test]
    fn parental_rating_policy_distinguishes_null_zero_and_negative_values() {
        assert_eq!(policy_parental_rating_limit(&json!({})), None);
        assert_eq!(
            policy_parental_rating_limit(&json!({ "MaxParentalRating": null })),
            None
        );
        assert_eq!(
            policy_parental_rating_limit(&json!({ "MaxParentalRating": 0 })),
            Some(0)
        );
        assert_eq!(
            policy_parental_rating_limit(&json!({ "MaxParentalRating": -1 })),
            Some(-1)
        );
        assert_eq!(
            policy_parental_rating_limit(&json!({
                "IsAdministrator": true,
                "MaxParentalRating": 0
            })),
            None
        );
    }

    #[test]
    fn can_view_item_fields_matches_sql_library_rating_and_tag_semantics() {
        let base = UserAccessContext {
            is_admin: false,
            can_download: true,
            visible_library_ids: vec![10, 20],
            parental_rating_limit: Some(7), // PG-13
            tag_visibility_policy: Some(TagVisibilityPolicy {
                tags: vec![" NSFW ".into(), "儿童不宜".into()],
                inclusive: false,
            }),
        };

        // Library check comes first.
        assert!(!base.can_view_item_fields(99, Some("G"), &json!([])));
        assert!(base.can_view_item_fields(10, None, &json!([])));
        assert!(base.can_view_item_fields(10, Some("  "), &json!([])));
        assert!(base.can_view_item_fields(10, Some("pg-13"), &json!(["Family"])));
        assert!(!base.can_view_item_fields(10, Some("R"), &json!([])));
        assert!(!base.can_view_item_fields(10, Some("TV-MA"), &json!([])));
        // Unrecognized non-numeric ratings map to 1000 in SQL and must be blocked.
        assert!(!base.can_view_item_fields(10, Some("UNRECOGNIZED"), &json!([])));
        assert!(!base.can_view_item_fields(10, Some("-5"), &json!([])));
        assert!(base.can_view_item_fields(10, Some("7"), &json!([])));
        assert!(!base.can_view_item_fields(10, Some("8"), &json!([])));

        // Exclusive BlockedTags: trimmed & case-insensitive matching.
        assert!(!base.can_view_item_fields(10, Some("G"), &json!(["  nsfw  "])));
        assert!(!base.can_view_item_fields(10, Some("G"), &json!(["儿童不宜"])));
        assert!(base.can_view_item_fields(10, Some("G"), &json!(["Sci-Fi"])));

        // Negative MaxParentalRating blocks even unrated items (matching SQL `$limit >= 0`).
        let negative_rating = UserAccessContext {
            parental_rating_limit: Some(-1),
            tag_visibility_policy: None,
            ..base.clone()
        };
        assert!(!negative_rating.can_view_item_fields(10, None, &json!([])));
        assert!(!negative_rating.can_view_item_fields(10, Some(""), &json!([])));

        // Inclusive tag mode (`IsTagBlockingModeInclusive: true`) requires at least one match.
        let inclusive = UserAccessContext {
            parental_rating_limit: None,
            tag_visibility_policy: Some(TagVisibilityPolicy {
                tags: vec!["Kids".into(), "动画".into()],
                inclusive: true,
            }),
            ..base
        };
        assert!(!inclusive.can_view_item_fields(10, Some("R"), &json!([])));
        assert!(!inclusive.can_view_item_fields(10, Some("R"), &json!(null)));
        assert!(!inclusive.can_view_item_fields(10, Some("R"), &json!(["Drama"])));
        assert!(inclusive.can_view_item_fields(10, Some("R"), &json!(["  kIdS "])));
        assert!(inclusive.can_view_item_fields(10, Some("R"), &json!(["动画"])));

        // Whitespace-only BlockedTags in UserPolicy must be ignored rather than blocking everything.
        assert!(
            extract_tag_visibility_policy(&json!({
                "BlockedTags": ["   ", ""],
                "IsTagBlockingModeInclusive": true
            }))
            .is_none()
        );
        let extracted = extract_tag_visibility_policy(&json!({
            "BlockedTags": ["  NSFW ", "兒童不宜", "Sci-Fi"],
            "IsTagBlockingModeInclusive": false
        }))
        .unwrap();
        assert_eq!(extracted.tags, vec!["nsfw", "兒童不宜", "sci-fi"]);
        assert!(!extracted.inclusive);
    }

    #[tokio::test]
    async fn pre_policy_epoch_prevents_caching_stale_visible_library_ids_after_revocation() {
        let config = emby_core::config::AppConfig {
            database_url: "postgres://localhost/unused".into(),
            database_max_connections: 1,
            redis_url: None,
            redis_key_prefix: "test".into(),
            server_host: "127.0.0.1".into(),
            server_port: 0,
            ffmpeg_path: "ffmpeg".into(),
            ffprobe_path: "ffprobe".into(),
            transcode_dir: std::env::temp_dir(),
            cache_dir: std::env::temp_dir(),
            config_dir: std::env::temp_dir(),
            data_dir: std::env::temp_dir(),
            server_id: "visible-libraries-epoch-test".into(),
            web_dir: None,
        };
        let pool = emby_db::PgPool::connect_lazy(&config.database_url).unwrap();
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let (state, _, _) = AppState::new(pool, config, tx, None);

        let user_id = Uuid::new_v4();
        state
            .cache_user_policy(
                user_id,
                json!({
                    "IsAdministrator": false,
                    "EnableAllFolders": true
                }),
            )
            .await;

        // Reader captures epoch BEFORE reading `user_policy`, then an admin
        // revokes library access before visible_library_ids finishes caching.
        let epoch_before_policy = state.visible_library_ids_epoch();
        let stale_policy = user_policy(&state, user_id).await.unwrap();
        state.invalidate_user_authorization_cache(user_id).await;

        let computed = resolve_and_cache_visible_library_ids_at_epoch(
            &state,
            user_id,
            &stale_policy,
            vec![(10, false), (20, false)],
            epoch_before_policy,
        )
        .await;
        assert_eq!(computed, vec![10, 20]);
        assert_eq!(
            state.cached_visible_library_ids(user_id).await,
            None,
            "stale policy read before invalidation must not poison visible_library_ids cache"
        );

        // Once the epoch is current and stable, the restricted policy caches cleanly.
        let current_epoch = state.visible_library_ids_epoch();
        let fresh_policy = json!({
            "IsAdministrator": false,
            "EnableAllFolders": false,
            "EnabledFolders": ["10"]
        });
        let fresh_ids = resolve_and_cache_visible_library_ids_at_epoch(
            &state,
            user_id,
            &fresh_policy,
            vec![(10, false), (20, false), (30, true)],
            current_epoch,
        )
        .await;
        assert_eq!(fresh_ids, vec![10, 30]);
        assert_eq!(
            state.cached_visible_library_ids(user_id).await,
            Some(vec![10, 30])
        );
    }
}
