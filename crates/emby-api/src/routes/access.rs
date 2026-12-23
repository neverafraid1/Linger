//! Per-user library visibility helpers.
//!
//! Emby stores library grants on `UserPolicy`: an unrestricted user has
//! `EnableAllFolders`, otherwise `EnabledFolders` is the allow list. Emby
//! accepts legacy blocked-folder fields in user-policy payloads but does not
//! apply them to library visibility. Keep the evaluation in one place so
//! browse, detail and streaming routes cannot drift apart.

use axum::http::StatusCode;
use emby_core::error::{AppError, AppResult};
use emby_core::state::AppState;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

use crate::state::ApiState;

async fn user_policy_app(state: &AppState, user_id: Uuid) -> AppResult<Value> {
    if let Some(policy) = state.cached_user_policy(user_id).await {
        return Ok(policy);
    }
    let user = emby_db::repo::users::get_by_id(&state.db, user_id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("User {user_id} not found")))?;
    state.cache_user_policy(user_id, user.policy.clone()).await;
    Ok(user.policy)
}

async fn user_policy(state: &ApiState, user_id: Uuid) -> AppResult<Value> {
    user_policy_app(&state.inner, user_id).await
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
    pub visible_library_ids: Vec<Uuid>,
    pub parental_rating_limit: Option<i32>,
    pub tag_visibility_policy: Option<TagVisibilityPolicy>,
}

impl UserAccessContext {
    pub async fn load(state: &ApiState, user_id: Uuid) -> AppResult<Self> {
        Self::load_for_app_state(&state.inner, user_id).await
    }

    pub async fn load_for_app_state(state: &AppState, user_id: Uuid) -> AppResult<Self> {
        if user_id.is_nil() {
            let libraries = emby_db::repo::libraries::get_all(&state.db).await?;
            return Ok(Self {
                visible_library_ids: libraries.into_iter().map(|library| library.id).collect(),
                parental_rating_limit: None,
                tag_visibility_policy: None,
            });
        }
        let policy = user_policy_app(state, user_id).await?;
        let visible_library_ids =
            visible_library_ids_with_policy_app(state, user_id, &policy).await?;
        let parental_rating_limit = policy_parental_rating_limit(&policy);
        let tag_visibility_policy = extract_tag_visibility_policy(&policy);
        Ok(Self {
            visible_library_ids,
            parental_rating_limit,
            tag_visibility_policy,
        })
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
    Uuid::parse_str(value).map_err(|_| AppError::PlainText {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: "Unrecognized Guid format.".into(),
    })
}

/// Applies the tag portion of `UserPolicy` to a media-item query. Emby uses
/// `BlockedTags` as either a deny list or, in inclusive mode, an allow list.
/// `IncludeTags` is persisted but does not constrain normal library browsing.
pub async fn apply_tag_visibility_policy(
    state: &ApiState,
    user_id: Uuid,
    query: &mut emby_db::repo::items::ItemQuery,
) -> AppResult<()> {
    let Some(policy) = tag_visibility_policy(state, user_id).await? else {
        return Ok(());
    };
    query.policy_tag_blocking_mode_inclusive = policy.inclusive;
    query.policy_blocked_tags = Some(policy.tags);
    Ok(())
}

/// Returns the tag visibility rule in a form reusable by specialized SQL
/// feeds which cannot be expressed through [`ItemQuery`].
pub async fn tag_visibility_policy(
    state: &ApiState,
    user_id: Uuid,
) -> AppResult<Option<TagVisibilityPolicy>> {
    if user_id.is_nil() {
        return Ok(None);
    }
    let policy = user_policy(state, user_id).await?;
    Ok(extract_tag_visibility_policy(&policy))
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
                .filter(|tag| !tag.is_empty())
                .map(str::to_string)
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

fn policy_ids(policy: &Value, key: &str) -> Vec<Uuid> {
    policy
        .get(key)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        // Emby writes library grants as the 32-character compact `Guid`
        // returned by VirtualFolders, not as the public decimal Id or a
        // hyphenated UUID. The latter values are persisted by Emby but do
        // not grant access when the policy is evaluated.
        .filter(|value| is_emby_compact_guid(value))
        .filter_map(|value| Uuid::parse_str(value).ok())
        .collect()
}

fn is_emby_compact_guid(value: &str) -> bool {
    value.len() == 32 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Returns every library the user may browse. Administrators always retain
/// access to all libraries, matching the server-side policy behavior.
pub async fn visible_library_ids(state: &ApiState, user_id: Uuid) -> AppResult<Vec<Uuid>> {
    if !user_id.is_nil()
        && let Some(library_ids) = state.cached_visible_library_ids(user_id).await
    {
        return Ok(library_ids);
    }

    if user_id.is_nil() {
        let libraries = emby_db::repo::libraries::get_all(&state.db).await?;
        return Ok(libraries.into_iter().map(|library| library.id).collect());
    }

    let policy = user_policy(state, user_id).await?;
    visible_library_ids_with_policy(state, user_id, &policy).await
}

async fn visible_library_ids_with_policy(
    state: &ApiState,
    user_id: Uuid,
    policy: &Value,
) -> AppResult<Vec<Uuid>> {
    visible_library_ids_with_policy_app(&state.inner, user_id, policy).await
}

async fn visible_library_ids_with_policy_app(
    state: &AppState,
    user_id: Uuid,
    policy: &Value,
) -> AppResult<Vec<Uuid>> {
    if let Some(library_ids) = state.cached_visible_library_ids(user_id).await {
        return Ok(library_ids);
    }

    let libraries = emby_db::repo::libraries::get_all(&state.db).await?;
    let all_ids: Vec<Uuid> = libraries.iter().map(|library| library.id).collect();

    if policy
        .get("IsAdministrator")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        state
            .cache_visible_library_ids(user_id, all_ids.clone())
            .await;
        return Ok(all_ids);
    }

    let enable_all = policy
        .get("EnableAllFolders")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let enabled: std::collections::HashSet<Uuid> =
        policy_ids(policy, "EnabledFolders").into_iter().collect();

    let library_ids: Vec<Uuid> = all_ids
        .into_iter()
        .filter(|id| enable_all || enabled.contains(id))
        .collect();
    state
        .cache_visible_library_ids(user_id, library_ids.clone())
        .await;
    Ok(library_ids)
}

pub async fn can_access_library(
    state: &ApiState,
    user_id: Uuid,
    library_id: Uuid,
) -> AppResult<bool> {
    Ok(visible_library_ids(state, user_id)
        .await?
        .into_iter()
        .any(|id| id == library_id))
}

/// Returns the browse-only parental-rating limit from a user's policy.
///
/// Emby does not apply this limit to a direct item lookup, and server admins
/// remain unrestricted. A missing or null value means unrestricted, while a
/// negative configured value deliberately produces an empty browse result.
pub async fn parental_rating_limit(state: &ApiState, user_id: Uuid) -> AppResult<Option<i32>> {
    if user_id.is_nil() {
        return Ok(None);
    }
    Ok(policy_parental_rating_limit(
        &user_policy(state, user_id).await?,
    ))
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

/// Returns the user name when a policy capability denies the operation. This
/// lets endpoints whose Emby contract uses a text/plain feature error preserve
/// that response shape instead of emitting the generic API error envelope.
pub async fn policy_denied_user_name(
    state: &ApiState,
    user_id: Uuid,
    flag: &str,
) -> AppResult<Option<String>> {
    if user_id.is_nil() {
        return Ok(None);
    }
    let policy = user_policy(state, user_id).await?;
    if policy_flag_enabled(&policy, flag) {
        Ok(None)
    } else {
        // Keep the user name live: it appears in Emby's denied-operation
        // response and can change independently of policy invalidation.
        let user = emby_db::repo::users::get_by_id(&state.db, user_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("User {user_id} not found")))?;
        Ok(Some(user.name))
    }
}

fn policy_flag_enabled(policy: &Value, flag: &str) -> bool {
    let effective = crate::routes::users::effective_user_policy(policy);
    effective
        .get(flag)
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

pub async fn require_item_row_access(
    state: &ApiState,
    user_id: Uuid,
    item: &emby_db::models::MediaItemRow,
) -> AppResult<()> {
    if !can_access_library(state, user_id, item.library_id).await? {
        return Err(AppError::NotFound(format!("Item {} not found", item.id)));
    }
    Ok(())
}

pub async fn require_item_access(
    state: &ApiState,
    user_id: Uuid,
    item_id: Uuid,
) -> AppResult<emby_db::models::MediaItemRow> {
    item_if_accessible(state, user_id, item_id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("Item {item_id} not found")))
}

/// Fetch a media item after applying library visibility. `None` means that no
/// media version owns this ID; callers which also support virtual resources
/// can then try their own namespace without adding that lookup for every
/// ordinary media request.
pub async fn item_if_accessible(
    state: &ApiState,
    user_id: Uuid,
    item_id: Uuid,
) -> AppResult<Option<emby_db::models::MediaItemRow>> {
    let Some(item) = emby_db::repo::items::get_by_id(&state.db, item_id).await? else {
        return Ok(None);
    };
    if !can_access_library(state, user_id, item.library_id).await? {
        // Return not found rather than disclosing the existence of a blocked
        // library item to a client that guessed its id.
        return Err(AppError::NotFound(format!("Item {item_id} not found")));
    }
    Ok(Some(item))
}

/// Validates a batch of items with one media lookup and one visibility lookup.
/// Keep the input order when reporting an inaccessible item so bulk mutation
/// routes retain the same externally observable error as single-item checks.
pub async fn require_items_access(
    state: &ApiState,
    user_id: Uuid,
    item_ids: &[Uuid],
) -> AppResult<()> {
    if item_ids.is_empty() {
        return Ok(());
    }
    let items = emby_db::repo::items::get_by_ids(&state.db, item_ids).await?;
    let items_by_id: HashMap<Uuid, _> = items.into_iter().map(|item| (item.id, item)).collect();
    let visible_libraries: HashSet<Uuid> = visible_library_ids(state, user_id)
        .await?
        .into_iter()
        .collect();

    for item_id in item_ids {
        let Some(item) = items_by_id.get(item_id) else {
            return Err(AppError::NotFound(format!("Item {item_id} not found")));
        };
        if !visible_libraries.contains(&item.library_id) {
            return Err(AppError::NotFound(format!("Item {item_id} not found")));
        }
    }
    Ok(())
}

/// Resolves an optional media source within the item's canonical work after
/// checking the caller can access the requested item. Movie DTOs may expose
/// sibling physical versions from different paths with the same provider ID.
pub async fn require_item_media_source_access(
    state: &ApiState,
    user_id: Uuid,
    item_id: Uuid,
    media_source_id: Option<&str>,
) -> AppResult<emby_db::models::MediaItemRow> {
    let item = require_item_access(state, user_id, item_id).await?;
    let Some(media_source_id) = media_source_id.filter(|value| !value.trim().is_empty()) else {
        return Ok(item);
    };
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
    Ok(source_item)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn missing_policy_flag_uses_effective_user_policy_defaults() {
        // Permissive Emby defaults remain enabled when omitted.
        assert!(policy_flag_enabled(&json!({}), "EnableContentDownloading"));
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
    fn enabled_folder_policy_accepts_emby_compact_guids() {
        let ids = policy_ids(
            &json!({ "EnabledFolders": ["0e2a5770617b4ba2ae981f2462c14076"] }),
            "EnabledFolders",
        );
        assert_eq!(ids.len(), 1);
        assert_eq!(
            ids[0],
            Uuid::parse_str("0e2a5770-617b-4ba2-ae98-1f2462c14076").unwrap()
        );
    }

    #[test]
    fn enabled_folder_policy_rejects_non_emby_identifier_formats() {
        let ids = policy_ids(
            &json!({
                "EnabledFolders": [
                    "1",
                    "0e2a5770-617b-4ba2-ae98-1f2462c14076",
                    "0E2A5770617B4BA2AE981F2462C14076"
                ]
            }),
            "EnabledFolders",
        );
        assert_eq!(ids.len(), 1);
        assert_eq!(
            ids[0],
            Uuid::parse_str("0e2a5770-617b-4ba2-ae98-1f2462c14076").unwrap()
        );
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
}
