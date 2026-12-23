//! Single-track `BIGINT` (`i64`) media resource ID parsing, validation, and
//! polymorphic kind caching.
//!
//! All externally addressable Emby media resources (`media_versions`,
//! `libraries`, `playlists`, `collections`, `people`, `taxonomy_items`) draw
//! primary keys directly from `emby_public_media_id_seq` (`START WITH 10`),
//! eliminating the historical `UUID <-> public_id` translation middleware.

use emby_core::error::{AppError, AppResult};
use emby_core::state::{AppState, MediaResourceKind};
use serde::de::{self, Deserializer, SeqAccess, Visitor};
use std::fmt;

/// Sentinel ID used by read-only browse routes when a client passes a
/// well-formed but non-positive numeric ID (such as `ParentId=0` or
/// `ParentId=-5`) that Emby treats as an empty result set rather than a 400.
/// All real media resource IDs start at `10`.
pub const NONEXISTENT_MEDIA_ID: i64 = 0;

/// Emby's reserved system root folder IDs (`1` = root, `2` = user views root,
/// `3` = default virtual root).
pub fn is_emby_system_item_id(value: &str) -> bool {
    matches!(value.trim(), "1" | "2" | "3")
}

/// Returns whether a token is syntactically an integer ID.
///
/// Several read-only Emby endpoints accept unknown numeric IDs (including `0`
/// and negative values) and return an empty result set while rejecting
/// non-numeric strings.
pub fn is_well_formed_media_id(token: &str) -> bool {
    token.trim().parse::<i64>().is_ok()
}

/// Parses a positive non-system decimal media resource ID.
pub fn parse_media_id(token: &str) -> Option<i64> {
    let trimmed = token.trim();
    if is_emby_system_item_id(trimmed) {
        return None;
    }
    trimmed.parse::<i64>().ok().filter(|id| *id > 0)
}

/// Parses an optional `ParentId` query parameter synchronously.
///
/// - Omitted / empty / Emby system root IDs (`1`/`2`/`3`) map to `Ok(None)`.
/// - Positive non-system decimal IDs map to `Ok(Some(id))`.
/// - Zero or negative integers map to `Ok(Some(NONEXISTENT_MEDIA_ID))` so
///   callers return an empty result set rather than a 400 validation error.
/// - Non-numeric strings fail with `ValidationError("Invalid parent ID")`.
pub fn parse_optional_parent_id(raw: Option<&str>) -> AppResult<Option<i64>> {
    let Some(raw) = raw.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    if is_emby_system_item_id(raw) {
        return Ok(None);
    }
    if let Some(id) = parse_media_id(raw) {
        return Ok(Some(id));
    }
    if is_well_formed_media_id(raw) {
        return Ok(Some(NONEXISTENT_MEDIA_ID));
    }
    Err(AppError::ValidationError("Invalid parent ID".into()))
}

/// Resolves and caches the owning resource kind for a positive non-system
/// media ID so polymorphic endpoints (`/Users/{u}/Items/{id}`,
/// `/Items/{id}/Images/{type}`, `DELETE /Items/{id}`) can dispatch directly
/// without probing unrelated tables on every request.
pub async fn resolve_media_resource_kind_cached(
    state: &AppState,
    id: i64,
) -> AppResult<Option<MediaResourceKind>> {
    if id <= 0 || matches!(id, 1..=3) {
        return Ok(None);
    }
    if let Some(kind) = state.media_resource_kinds.get(&id) {
        return Ok(Some(*kind));
    }
    let resolved = emby_db::repo::resource_ids::resolve_resource_kind(&state.db, id).await?;
    if let Some(kind) = resolved {
        state.cache_media_resource_kind(id, kind);
    }
    Ok(resolved)
}

/// Parses and verifies that `token` refers to a `MediaVersion` row (rejecting
/// libraries, playlists, collections, people, and genres even though all share
/// one monotonic sequence).
pub async fn resolve_media_item_id_cached(state: &AppState, token: &str) -> AppResult<Option<i64>> {
    let Some(id) = parse_media_id(token) else {
        return Ok(None);
    };
    let Some(kind) = resolve_media_resource_kind_cached(state, id).await? else {
        return Ok(None);
    };
    Ok((kind == MediaResourceKind::MediaVersion).then_some(id))
}

struct MediaIdStringVisitor;

impl<'de> Visitor<'de> for MediaIdStringVisitor {
    type Value = String;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a media ID string or integer")
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
        Ok(value.to_owned())
    }

    fn visit_string<E: de::Error>(self, value: String) -> Result<Self::Value, E> {
        Ok(value)
    }

    fn visit_i64<E: de::Error>(self, value: i64) -> Result<Self::Value, E> {
        Ok(value.to_string())
    }

    fn visit_u64<E: de::Error>(self, value: u64) -> Result<Self::Value, E> {
        Ok(value.to_string())
    }
}

struct OptMediaIdStringVisitor;

impl<'de> Visitor<'de> for OptMediaIdStringVisitor {
    type Value = Option<String>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("an optional media ID string or integer")
    }

    fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_some<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_any(MediaIdStringVisitor).map(Some)
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
        Ok(Some(value.to_owned()))
    }

    fn visit_string<E: de::Error>(self, value: String) -> Result<Self::Value, E> {
        Ok(Some(value))
    }

    fn visit_i64<E: de::Error>(self, value: i64) -> Result<Self::Value, E> {
        Ok(Some(value.to_string()))
    }

    fn visit_u64<E: de::Error>(self, value: u64) -> Result<Self::Value, E> {
        Ok(Some(value.to_string()))
    }
}

/// Deserializes a JSON string or integer into a `String` so clients such as
/// Hills sending `{"ItemId": 42}` work natively without body-rewriting
/// middleware.
pub fn deserialize_media_id_str<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    deserializer.deserialize_any(MediaIdStringVisitor)
}

/// Optional variant of [`deserialize_media_id_str`].
pub fn deserialize_opt_media_id_str<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    deserializer.deserialize_option(OptMediaIdStringVisitor)
}

struct MediaIdElement(String);

impl<'de> serde::Deserialize<'de> for MediaIdElement {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserialize_media_id_str(deserializer).map(Self)
    }
}

struct OptMediaIdVecVisitor;

impl<'de> Visitor<'de> for OptMediaIdVecVisitor {
    type Value = Option<Vec<String>>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("an optional list of media ID strings or integers")
    }

    fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_some<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_any(self)
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
        Ok(Some(vec![value.to_owned()]))
    }

    fn visit_string<E: de::Error>(self, value: String) -> Result<Self::Value, E> {
        Ok(Some(vec![value]))
    }

    fn visit_i64<E: de::Error>(self, value: i64) -> Result<Self::Value, E> {
        Ok(Some(vec![value.to_string()]))
    }

    fn visit_u64<E: de::Error>(self, value: u64) -> Result<Self::Value, E> {
        Ok(Some(vec![value.to_string()]))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut out = Vec::new();
        while let Some(MediaIdElement(item)) = seq.next_element()? {
            out.push(item);
        }
        Ok(Some(out))
    }
}

/// Deserializes an optional array (or single value) of media ID strings or
/// integers into `Option<Vec<String>>`.
pub fn deserialize_opt_media_id_vec<'de, D>(
    deserializer: D,
) -> Result<Option<Vec<String>>, D::Error>
where
    D: Deserializer<'de>,
{
    deserializer.deserialize_option(OptMediaIdVecVisitor)
}

/// Deserializes an array (or single value / null) of media ID strings or
/// integers into `Vec<String>`.
pub fn deserialize_media_id_vec<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: Deserializer<'de>,
{
    deserialize_opt_media_id_vec(deserializer).map(Option::unwrap_or_default)
}

/// Parses a media/library resource ID from a JSON value that may be either a
/// decimal string (`"10"`) or a positive integer (`10`).
pub fn parse_json_media_id(value: &serde_json::Value) -> Option<i64> {
    match value {
        serde_json::Value::String(s) => parse_media_id(s),
        serde_json::Value::Number(n) => n.as_i64().filter(|&id| id > 0),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct SamplePayload {
        #[serde(default, deserialize_with = "deserialize_opt_media_id_str")]
        item_id: Option<String>,
        #[serde(default, deserialize_with = "deserialize_opt_media_id_vec")]
        item_ids: Option<Vec<String>>,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct RequiredPayload {
        #[serde(deserialize_with = "deserialize_media_id_str")]
        item_id: String,
    }

    #[test]
    fn system_root_ids_and_well_formed_checks_match_emby_rules() {
        assert!(is_emby_system_item_id("1"));
        assert!(is_emby_system_item_id(" 2 "));
        assert!(is_emby_system_item_id("3"));
        assert!(!is_emby_system_item_id("4"));
        assert!(!is_emby_system_item_id("10"));

        assert!(is_well_formed_media_id("0"));
        assert!(is_well_formed_media_id("-5"));
        assert!(is_well_formed_media_id("42"));
        assert!(!is_well_formed_media_id("abc"));
        assert!(!is_well_formed_media_id(
            "00000000-0000-0000-0000-000000000000"
        ));

        assert_eq!(parse_media_id("42"), Some(42));
        assert_eq!(parse_media_id(" 100 "), Some(100));
        assert_eq!(parse_media_id("1"), None);
        assert_eq!(parse_media_id("2"), None);
        assert_eq!(parse_media_id("3"), None);
        assert_eq!(parse_media_id("0"), None);
        assert_eq!(parse_media_id("-5"), None);
        assert_eq!(parse_media_id("abc"), None);
    }

    #[test]
    fn optional_parent_id_maps_system_roots_nonpositive_and_malformed_strings() {
        assert_eq!(parse_optional_parent_id(None).unwrap(), None);
        assert_eq!(parse_optional_parent_id(Some("")).unwrap(), None);
        assert_eq!(parse_optional_parent_id(Some("  ")).unwrap(), None);
        assert_eq!(parse_optional_parent_id(Some("1")).unwrap(), None);
        assert_eq!(parse_optional_parent_id(Some("2")).unwrap(), None);
        assert_eq!(parse_optional_parent_id(Some("3")).unwrap(), None);
        assert_eq!(
            parse_optional_parent_id(Some("0")).unwrap(),
            Some(NONEXISTENT_MEDIA_ID)
        );
        assert_eq!(
            parse_optional_parent_id(Some("-5")).unwrap(),
            Some(NONEXISTENT_MEDIA_ID)
        );
        assert_eq!(parse_optional_parent_id(Some("42")).unwrap(), Some(42));
        assert_eq!(
            parse_optional_parent_id(Some("999999999")).unwrap(),
            Some(999_999_999)
        );
        match parse_optional_parent_id(Some("abc")).unwrap_err() {
            AppError::ValidationError(message) => assert_eq!(message, "Invalid parent ID"),
            other => panic!("expected Invalid parent ID validation error, got {other:?}"),
        }
    }

    #[test]
    fn media_id_deserializers_accept_both_json_strings_and_integers() {
        let numeric: SamplePayload =
            serde_json::from_str(r#"{"ItemId": 42, "ItemIds": [10, "11"]}"#).unwrap();
        assert_eq!(numeric.item_id.as_deref(), Some("42"));
        assert_eq!(
            numeric.item_ids.as_deref(),
            Some(&["10".to_string(), "11".to_string()][..])
        );

        let stringy: SamplePayload = serde_json::from_str(r#"{"ItemId": "42"}"#).unwrap();
        assert_eq!(stringy.item_id.as_deref(), Some("42"));
        assert_eq!(stringy.item_ids, None);

        let null_id: SamplePayload = serde_json::from_str(r#"{"ItemId": null}"#).unwrap();
        assert_eq!(null_id.item_id, None);

        let req_num: RequiredPayload = serde_json::from_str(r#"{"ItemId": 99}"#).unwrap();
        assert_eq!(req_num.item_id, "99");

        let req_str: RequiredPayload = serde_json::from_str(r#"{"ItemId": "99"}"#).unwrap();
        assert_eq!(req_str.item_id, "99");
    }
}
