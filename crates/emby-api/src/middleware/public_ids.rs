//! Translates Emby's public decimal media IDs back to Linger's internal UUIDs.

use axum::{
    body::{Body, to_bytes},
    extract::State,
    http::{Request, StatusCode, Uri, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use emby_core::error::AppResult;
use emby_core::state::{AppState, MediaResourceRef};
use emby_db::PgPool;
use uuid::Uuid;

const RESOURCE_PATH_SEGMENTS: &[&str] = &[
    "items",
    "videos",
    "images",
    "metadata",
    "collections",
    "playlists",
    "subtitles",
    "mediainfo",
    "movies",
    "shows",
    "trailers",
];

const RESOURCE_QUERY_KEYS: &[&str] = &[
    "id",
    "ids",
    "itemid",
    "itemids",
    "listitemids",
    "parentid",
    "parentids",
    "libraryid",
    "libraryids",
    "seriesid",
    "seasonid",
    "ancestorids",
    "excludeitemids",
    "includeitemids",
    "playlistid",
    "startitemid",
    "adjacentto",
];

const RESOURCE_BODY_KEYS: &[&str] = &[
    "id",
    "ids",
    "itemid",
    "itemids",
    "listitemids",
    "parentid",
    "parentids",
    "libraryid",
    "libraryids",
    "seriesid",
    "seasonid",
    "ancestorids",
    "excludeitemids",
    "includeitemids",
];

pub async fn rewrite_public_ids(
    State(state): State<AppState>,
    mut request: Request<Body>,
    next: Next,
) -> Response {
    let original = request.uri().clone();
    let path = original.path();
    let rewritten_path = match rewrite_path(&state, path).await {
        Ok(rewritten) => rewritten,
        Err(error) => return error.into_response(),
    };
    let rewritten_query = match rewrite_query(&state, path, original.query()).await {
        Ok(rewritten) => rewritten,
        Err(error) => return error.into_response(),
    };
    if rewritten_path != path || rewritten_query.as_deref() != original.query() {
        let path_and_query = match rewritten_query {
            Some(query) if !query.is_empty() => format!("{rewritten_path}?{query}"),
            _ => rewritten_path,
        };
        if let Ok(uri) = Uri::builder().path_and_query(path_and_query).build() {
            *request.uri_mut() = uri;
        }
    }
    if let Err(response) = rewrite_json_body(&state, &mut request, path).await {
        return response;
    }
    next.run(request).await
}

async fn rewrite_path(state: &AppState, path: &str) -> AppResult<String> {
    let mut segments = path.split('/').map(str::to_string).collect::<Vec<_>>();
    for index in 1..segments.len() {
        if !RESOURCE_PATH_SEGMENTS
            .iter()
            .any(|segment| segments[index - 1].eq_ignore_ascii_case(segment))
        {
            continue;
        }
        // Emby reserves these user-scoped system item IDs. They are not
        // database media resources, even when an early local database once
        // happened to allocate the same decimal value.
        if is_user_system_item_path(&segments, index) {
            continue;
        }
        if let Some(value) = resolve_token(state, &segments[index]).await? {
            segments[index] = value;
        }
    }
    Ok(segments.join("/"))
}

async fn rewrite_query(
    state: &AppState,
    path: &str,
    query: Option<&str>,
) -> AppResult<Option<String>> {
    let Some(query) = query else {
        return Ok(None);
    };
    if !path_has_media_query_parameters(path) {
        return Ok(Some(query.to_string()));
    }
    let mut tokens = std::collections::BTreeSet::new();
    for pair in query.split('&') {
        let Some((raw_key, raw_value)) = pair.split_once('=') else {
            continue;
        };
        let key = urlencoding::decode(raw_key)
            .unwrap_or_else(|_| raw_key.into())
            .to_ascii_lowercase();
        if !is_media_query_key(path, &key) {
            continue;
        }
        let value = urlencoding::decode(raw_value).unwrap_or_else(|_| raw_value.into());
        for token in value.split(',') {
            if key == "parentid" && is_emby_system_item_id(token) {
                continue;
            }
            tokens.insert(token.trim().to_string());
        }
    }
    let replacements = resolve_tokens(state, &tokens).await?;
    let mut changed = false;
    let mut pairs = Vec::new();
    for pair in query.split('&') {
        let Some((raw_key, raw_value)) = pair.split_once('=') else {
            pairs.push(pair.to_string());
            continue;
        };
        let key = urlencoding::decode(raw_key)
            .unwrap_or_else(|_| raw_key.into())
            .to_ascii_lowercase();
        if !is_media_query_key(path, &key) {
            pairs.push(pair.to_string());
            continue;
        }
        let value = urlencoding::decode(raw_value).unwrap_or_else(|_| raw_value.into());
        let mut values = Vec::new();
        let mut pair_changed = false;
        for token in value.split(',') {
            if key == "parentid" && is_emby_system_item_id(token) {
                values.push(token.to_string());
                continue;
            }
            if let Some(resolved) = replacements.get(token.trim()) {
                values.push(resolved.clone());
                pair_changed = true;
            } else {
                values.push(token.to_string());
            }
        }
        if pair_changed {
            changed = true;
            pairs.push(format!(
                "{raw_key}={}",
                urlencoding::encode(&values.join(","))
            ));
        } else {
            pairs.push(pair.to_string());
        }
    }
    Ok(changed
        .then(|| pairs.join("&"))
        .or_else(|| Some(query.to_string())))
}

fn is_user_system_item_path(segments: &[String], index: usize) -> bool {
    index > 0
        && segments[index - 1].eq_ignore_ascii_case("Items")
        && segments
            .iter()
            .any(|segment| segment.eq_ignore_ascii_case("Users"))
        && is_emby_system_item_id(&segments[index])
}

pub fn is_emby_system_item_id(value: &str) -> bool {
    matches!(value.trim(), "1" | "2" | "3")
}

fn path_has_media_resource(path: &str) -> bool {
    path.split('/').any(|segment| {
        RESOURCE_PATH_SEGMENTS
            .iter()
            .any(|resource| segment.eq_ignore_ascii_case(resource))
    }) || path
        .split('/')
        .any(|segment| segment.eq_ignore_ascii_case("library"))
}

fn path_has_media_query_parameters(path: &str) -> bool {
    // Skip internal Linger admin routes (for example import/backup jobs),
    // which never use Emby numeric media public IDs in query parameters.
    !path
        .split('/')
        .any(|segment| segment.eq_ignore_ascii_case("linger"))
}

fn is_media_query_key(path: &str, key: &str) -> bool {
    if path
        .split('/')
        .any(|segment| segment.eq_ignore_ascii_case("sessions"))
    {
        // `/Sessions/{Id}` uses a GUID session identifier. Only the remote
        // playback arguments below refer to media resources.
        return matches!(key, "itemid" | "itemids");
    }
    if key == "id" {
        // Bare `Id` is shared by non-media endpoints such as `/Devices`,
        // `/ScheduledTasks`, and `/DisplayPreferences`. Only rewrite bare `Id`
        // on explicit media-resource routes; unambiguously named media keys
        // such as `ParentId`, `SeriesId`, `StartItemId`, and `AdjacentTo` are
        // rewritten across all Emby API routes (including `/Genres`, `/Years`,
        // `/Studios`, `/Persons`, `/Tags`, `/OfficialRatings`, etc.).
        return path_has_media_resource(path);
    }
    RESOURCE_QUERY_KEYS.contains(&key)
}

async fn rewrite_json_body(
    state: &AppState,
    request: &mut Request<Body>,
    path: &str,
) -> Result<(), Response> {
    if !path_accepts_media_body_ids(path) || !is_json_request(request) {
        return Ok(());
    }
    let body = std::mem::replace(request.body_mut(), Body::empty());
    let bytes = match to_bytes(body, 4 * 1024 * 1024).await {
        Ok(bytes) => bytes,
        Err(_) => {
            return Err((
                StatusCode::PAYLOAD_TOO_LARGE,
                "JSON request body is too large",
            )
                .into_response());
        }
    };
    let Ok(mut value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        *request.body_mut() = Body::from(bytes);
        return Ok(());
    };

    let tokens = collect_body_tokens(&value);
    if tokens.is_empty() {
        *request.body_mut() = Body::from(bytes);
        return Ok(());
    }
    let replacements = resolve_tokens(state, &tokens)
        .await
        .map_err(|error| error.into_response())?;
    if replacements.is_empty() {
        *request.body_mut() = Body::from(bytes);
        return Ok(());
    }
    replace_body_tokens(&mut value, &replacements, true);
    match serde_json::to_vec(&value) {
        Ok(rewritten) => {
            request.headers_mut().remove(header::CONTENT_LENGTH);
            *request.body_mut() = Body::from(rewritten);
        }
        Err(_) => *request.body_mut() = Body::from(bytes),
    }
    Ok(())
}

fn is_json_request(request: &Request<Body>) -> bool {
    request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.to_ascii_lowercase().starts_with("application/json"))
}

fn path_accepts_media_body_ids(path: &str) -> bool {
    if path_has_media_resource(path) {
        return true;
    }
    let mut segments = path.split('/').filter(|segment| !segment.is_empty());
    segments
        .next()
        .is_some_and(|segment| segment.eq_ignore_ascii_case("sessions"))
        && segments.any(|segment| segment.eq_ignore_ascii_case("playing"))
}

fn collect_body_tokens(value: &serde_json::Value) -> std::collections::BTreeSet<String> {
    let mut tokens = std::collections::BTreeSet::new();
    collect_body_tokens_inner(value, true, &mut tokens);
    tokens
}

fn collect_body_tokens_inner(
    value: &serde_json::Value,
    allow_plain_id: bool,
    tokens: &mut std::collections::BTreeSet<String>,
) {
    match value {
        serde_json::Value::Object(object) => {
            for (key, nested) in object {
                let key = key.to_ascii_lowercase();
                let is_id_key =
                    RESOURCE_BODY_KEYS.contains(&key.as_str()) && (key != "id" || allow_plain_id);
                if is_id_key {
                    collect_token_value(nested, tokens);
                }
                // Playback reports carry a queue of { Id, PlaylistItemId }.
                // Only queue item objects may use a bare numeric Id here.
                let child_allows_plain_id = key == "nowplayingqueue";
                collect_body_tokens_inner(nested, child_allows_plain_id, tokens);
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                collect_body_tokens_inner(item, allow_plain_id, tokens);
            }
        }
        _ => {}
    }
}

fn collect_token_value(value: &serde_json::Value, tokens: &mut std::collections::BTreeSet<String>) {
    match value {
        serde_json::Value::String(value) => {
            for token in value.split(',') {
                if token.trim().parse::<i64>().is_ok() {
                    tokens.insert(token.trim().to_string());
                }
            }
        }
        serde_json::Value::Number(value) => {
            if let Some(value) = value.as_i64() {
                tokens.insert(value.to_string());
            }
        }
        serde_json::Value::Array(values) => {
            for value in values {
                collect_token_value(value, tokens);
            }
        }
        _ => {}
    }
}

fn replace_body_tokens(
    value: &mut serde_json::Value,
    replacements: &std::collections::HashMap<String, String>,
    allow_plain_id: bool,
) {
    match value {
        serde_json::Value::Object(object) => {
            for (key, nested) in object {
                let key = key.to_ascii_lowercase();
                let is_id_key =
                    RESOURCE_BODY_KEYS.contains(&key.as_str()) && (key != "id" || allow_plain_id);
                if is_id_key {
                    replace_token_value(nested, replacements);
                }
                let child_allows_plain_id = key == "nowplayingqueue";
                replace_body_tokens(nested, replacements, child_allows_plain_id);
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                replace_body_tokens(item, replacements, allow_plain_id);
            }
        }
        _ => {}
    }
}

fn replace_token_value(
    value: &mut serde_json::Value,
    replacements: &std::collections::HashMap<String, String>,
) {
    match value {
        serde_json::Value::String(raw) => {
            let rewritten = raw
                .split(',')
                .map(|token| {
                    replacements
                        .get(token.trim())
                        .cloned()
                        .unwrap_or_else(|| token.to_string())
                })
                .collect::<Vec<_>>()
                .join(",");
            *raw = rewritten;
        }
        serde_json::Value::Number(number) => {
            if let Some(replacement) = replacements.get(&number.to_string()) {
                *value = serde_json::Value::String(replacement.clone());
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                replace_token_value(item, replacements);
            }
        }
        _ => {}
    }
}

async fn resolve_token(state: &AppState, token: &str) -> AppResult<Option<String>> {
    Ok(resolve_media_resource_id_cached(state, token)
        .await?
        .map(|id| id.to_string()))
}

/// Resolves all numeric IDs in a request with one database query. UUIDs are
/// already internal IDs and retain the exact rewrite behavior without a query.
async fn resolve_tokens(
    state: &AppState,
    tokens: &std::collections::BTreeSet<String>,
) -> AppResult<std::collections::HashMap<String, String>> {
    let public_ids = tokens
        .iter()
        .filter_map(|token| {
            token
                .parse::<i64>()
                .ok()
                .filter(|id| *id > 0 && !is_emby_system_item_id(token))
        })
        .collect::<Vec<_>>();
    let mut resolved_public_ids = std::collections::HashMap::new();
    let mut missing = Vec::new();
    for public_id in public_ids {
        if let Some(resource) = state.public_resource_ids.get(&public_id) {
            resolved_public_ids.insert(public_id, resource.id);
        } else {
            missing.push(public_id);
        }
    }
    if !missing.is_empty() {
        let found = emby_db::repo::public_ids::resolve_many_resources(&state.db, &missing).await?;
        for (public_id, resource) in found {
            state.cache_public_resource(public_id, resource);
            resolved_public_ids.insert(public_id, resource.id);
        }
    }
    Ok(tokens
        .iter()
        .filter_map(|token| {
            if let Ok(id) = Uuid::parse_str(token) {
                return Some((token.clone(), id.to_string()));
            }
            let public_id = token.parse::<i64>().ok()?;
            resolved_public_ids
                .get(&public_id)
                .map(|id| (token.clone(), id.to_string()))
        })
        .collect())
}

/// Resolves either a legacy internal UUID or an Emby decimal media resource
/// identifier. Path extractors are populated before Axum middleware runs, so
/// handlers that receive a `{id}` path parameter must use this helper rather
/// than relying on URI rewriting alone.
pub async fn resolve_media_resource_id(pool: &PgPool, token: &str) -> AppResult<Option<Uuid>> {
    if let Ok(id) = Uuid::parse_str(token) {
        return Ok(Some(id));
    }
    let Ok(public_id) = token.parse::<i64>() else {
        return Ok(None);
    };
    if public_id <= 0 {
        return Ok(None);
    }
    if is_emby_system_item_id(token) {
        return Ok(None);
    }
    Ok(emby_db::repo::public_ids::resolve_resource(pool, public_id)
        .await?
        .map(|resource| resource.id))
}

/// Resolves either an Emby decimal media resource ID or a legacy internal UUID
/// together with its owning resource kind (`MediaVersion`, `Library`,
/// `Playlist`, or `Collection`). Positive results are cached in both forward
/// (`public_id -> resource`) and reverse (`uuid -> kind`) maps so polymorphic
/// endpoints such as `/Users/{userId}/Items/{id}` can dispatch directly without
/// probing unrelated tables.
pub async fn resolve_media_resource_cached(
    state: &AppState,
    token: &str,
) -> AppResult<Option<MediaResourceRef>> {
    if let Ok(id) = Uuid::parse_str(token) {
        if let Some(kind) = state.media_resource_kinds.get(&id) {
            return Ok(Some(MediaResourceRef { kind: *kind, id }));
        }
        let resolved = emby_db::repo::public_ids::resolve_resource_by_uuid(&state.db, id).await?;
        if let Some(resource) = resolved {
            state.cache_media_resource_kind(resource.id, resource.kind);
        }
        return Ok(resolved);
    }
    let Ok(public_id) = token.parse::<i64>() else {
        return Ok(None);
    };
    if public_id <= 0 || is_emby_system_item_id(token) {
        return Ok(None);
    }
    if let Some(resource) = state.public_resource_ids.get(&public_id) {
        return Ok(Some(*resource));
    }
    let resolved = emby_db::repo::public_ids::resolve_resource(&state.db, public_id).await?;
    if let Some(resource) = resolved {
        state.cache_public_resource(public_id, resource);
    }
    Ok(resolved)
}

/// Cached public-ID resolver for high-frequency routes. Only positive hits are
/// retained, so a request made before a new resource is inserted cannot leave
/// a stale negative entry behind.
pub async fn resolve_media_resource_id_cached(
    state: &AppState,
    token: &str,
) -> AppResult<Option<Uuid>> {
    if let Ok(id) = Uuid::parse_str(token) {
        return Ok(Some(id));
    }
    let Ok(public_id) = token.parse::<i64>() else {
        return Ok(None);
    };
    if public_id <= 0 || is_emby_system_item_id(token) {
        return Ok(None);
    }
    if let Some(resource) = state.public_resource_ids.get(&public_id) {
        return Ok(Some(resource.id));
    }
    let resolved = emby_db::repo::public_ids::resolve_resource(&state.db, public_id).await?;
    if let Some(resource) = resolved {
        state.cache_public_resource(public_id, resource);
    }
    Ok(resolved.map(|resource| resource.id))
}

/// Batch form of [`resolve_media_resource_id_cached`]. Results retain input
/// order, while all uncached decimal IDs are resolved in one SQL statement.
pub async fn resolve_media_resource_ids_cached(
    state: &AppState,
    tokens: &[&str],
) -> AppResult<Vec<Option<Uuid>>> {
    let mut missing = std::collections::BTreeSet::new();
    for token in tokens {
        if Uuid::parse_str(token).is_ok() {
            continue;
        }
        let Ok(public_id) = token.parse::<i64>() else {
            continue;
        };
        if public_id > 0
            && !is_emby_system_item_id(token)
            && !state.public_resource_ids.contains_key(&public_id)
        {
            missing.insert(public_id);
        }
    }
    if !missing.is_empty() {
        let missing = missing.into_iter().collect::<Vec<_>>();
        for (public_id, resource) in
            emby_db::repo::public_ids::resolve_many_resources(&state.db, &missing).await?
        {
            state.cache_public_resource(public_id, resource);
        }
    }

    Ok(tokens
        .iter()
        .map(|token| {
            Uuid::parse_str(token).ok().or_else(|| {
                token
                    .parse::<i64>()
                    .ok()
                    .filter(|id| *id > 0 && !is_emby_system_item_id(token))
                    .and_then(|public_id| {
                        state
                            .public_resource_ids
                            .get(&public_id)
                            .map(|resource| resource.id)
                    })
            })
        })
        .collect())
}

/// Returns whether a token uses one of Emby's resource-id wire formats.
///
/// A few read-only Emby endpoints deliberately accept unknown numeric values
/// (including zero and negatives) and legacy UUIDs, returning an empty result.
/// Keep this validation separate from resolution, which correctly rejects
/// non-positive public IDs for endpoints that require an existing resource.
pub fn is_well_formed_media_resource_id(token: &str) -> bool {
    token.parse::<i64>().is_ok() || Uuid::parse_str(token).is_ok()
}

/// Resolves an optional `ParentId` query parameter (accepting either an
/// internal UUID or an Emby numeric public ID). System root IDs (`1`/`2`/`3`)
/// map to `None`; well-formed but unknown numeric IDs map to `Some(Uuid::nil())`
/// so callers return an empty set rather than a 400 validation error.
pub async fn resolve_optional_parent_id(
    state: &AppState,
    raw: Option<&str>,
) -> AppResult<Option<Uuid>> {
    let Some(raw) = raw.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    if is_emby_system_item_id(raw) {
        return Ok(None);
    }
    if let Some(id) = resolve_media_resource_id_cached(state, raw).await? {
        return Ok(Some(id));
    }
    if is_well_formed_media_resource_id(raw) {
        return Ok(Some(Uuid::nil()));
    }
    Err(emby_core::error::AppError::ValidationError(
        "Invalid parent ID".into(),
    ))
}

/// Resolves only a playable media item. Use this for playback, subtitle, and
/// item-mutation routes where accepting a library, playlist, or collection ID
/// would be semantically invalid even though all public IDs share a sequence.
pub async fn resolve_media_item_id(pool: &PgPool, token: &str) -> AppResult<Option<Uuid>> {
    if let Ok(id) = Uuid::parse_str(token) {
        return Ok(Some(id));
    }
    let Ok(public_id) = token.parse::<i64>() else {
        return Ok(None);
    };
    if public_id <= 0 {
        return Ok(None);
    }
    if is_emby_system_item_id(token) {
        return Ok(None);
    }
    Ok(emby_db::repo::items::get_by_public_id(pool, public_id)
        .await?
        .map(|item| item.id))
}

#[cfg(test)]
mod tests {
    use super::{
        is_emby_system_item_id, is_media_query_key, is_user_system_item_path,
        is_well_formed_media_resource_id, path_accepts_media_body_ids, path_has_media_resource,
    };

    #[test]
    fn rewrites_media_query_keys_across_taxonomy_and_browse_routes_without_touching_non_media_ids()
    {
        assert!(path_has_media_resource("/Users/a/Items"));
        assert!(path_has_media_resource("/Library/VirtualFolders"));
        assert!(!path_has_media_resource("/ScheduledTasks"));
        assert!(!path_has_media_resource("/Devices"));
        assert!(is_media_query_key("/Items", "listitemids"));
        assert!(is_media_query_key("/Items", "id"));
        assert!(is_media_query_key("/Genres", "parentid"));
        assert!(is_media_query_key("/Years", "parentid"));
        assert!(is_media_query_key("/Studios", "parentid"));
        assert!(is_media_query_key("/Persons", "parentid"));
        assert!(is_media_query_key("/Shows/172/Episodes", "startitemid"));
        assert!(is_media_query_key("/Shows/172/Episodes", "adjacentto"));
        assert!(!is_media_query_key("/Devices", "id"));
        assert!(!is_media_query_key("/ScheduledTasks", "id"));
    }

    #[test]
    fn does_not_rewrite_session_identifiers_as_media_ids() {
        assert!(!is_media_query_key("/Sessions/Capabilities", "id"));
        assert!(is_media_query_key("/Sessions/abc/Playing", "itemids"));
    }

    #[test]
    fn accepts_playback_report_bodies_without_rewriting_session_identifiers() {
        assert!(path_accepts_media_body_ids("/Sessions/Playing"));
        assert!(path_accepts_media_body_ids("/Sessions/Playing/Stopped"));
        assert!(!path_accepts_media_body_ids("/Sessions/Capabilities"));
    }

    #[test]
    fn rewrites_only_media_id_fields_in_playback_bodies() {
        let mut value = serde_json::json!({
            "ItemId": "12",
            "NowPlayingQueue": [{"Id": 12, "PlaylistItemId": "1"}],
            "DeviceId": "12"
        });
        let replacements = std::collections::HashMap::from([(
            "12".to_string(),
            "00000000-0000-0000-0000-000000000012".to_string(),
        )]);
        super::replace_body_tokens(&mut value, &replacements, true);
        assert_eq!(value["ItemId"], replacements["12"]);
        assert_eq!(value["NowPlayingQueue"][0]["Id"], replacements["12"]);
        assert_eq!(value["NowPlayingQueue"][0]["PlaylistItemId"], "1");
        assert_eq!(value["DeviceId"], "12");
    }

    #[test]
    fn well_formed_media_resource_ids_allow_unknown_numeric_and_legacy_uuid_values() {
        assert!(is_well_formed_media_resource_id("0"));
        assert!(is_well_formed_media_resource_id("-1"));
        assert!(is_well_formed_media_resource_id(
            "00000000-0000-0000-0000-000000000000"
        ));
        assert!(!is_well_formed_media_resource_id("not-a-guid"));
    }

    #[test]
    fn user_system_root_ids_are_never_rewritten_as_media_resources() {
        assert!(is_emby_system_item_id("1"));
        assert!(is_emby_system_item_id(" 2 "));
        assert!(!is_emby_system_item_id("4"));

        let user_item_path = vec![
            "".into(),
            "Users".into(),
            "user".into(),
            "Items".into(),
            "1".into(),
        ];
        assert!(is_user_system_item_path(&user_item_path, 4));
        let global_item_path = vec!["".into(), "Items".into(), "1".into()];
        assert!(!is_user_system_item_path(&global_item_path, 2));
    }
}
