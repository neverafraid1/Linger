//! Virtual Person records, normalization, filtering, and mixed-list person projection.

use chrono::Datelike;
use emby_core::error::AppResult;
use emby_db::repo::items::ItemQuery;
use emby_dto::{
    base_item::{BaseItemDto, BaseItemPerson},
    enums::MediaStreamType,
    media_source::{ExternalUrl, NameLongIdPair},
};
use serde_json::{Value, json};
use std::collections::HashMap;
use uuid::Uuid;

use super::dto::stable_tag;
use super::projection::{ItemProjection, project_item_dto_with_image_options};
use super::query::{ItemsQuery, csv_values};
use super::update::parse_emby_datetime;
use crate::routes::library::emby_date;
use crate::state::ApiState;

pub(super) fn normalize_people(people: Vec<BaseItemPerson>) -> Vec<BaseItemPerson> {
    people
        .into_iter()
        .map(|mut person| {
            normalize_person_identity(&mut person);
            person
        })
        .collect()
}

pub(super) fn normalize_people_for_item(
    item_type: &str,
    people: Vec<BaseItemPerson>,
) -> Vec<BaseItemPerson> {
    normalize_people(people)
        .into_iter()
        .filter_map(|mut person| {
            if item_type == "Episode" {
                if person.person_type.as_deref() == Some("Actor") {
                    person.person_type = Some("GuestStar".into());
                }
                if !person_has_primary_image(&person) {
                    return None;
                }
            }
            rewrite_person_public_id(&mut person);
            person
                .id
                .as_deref()
                .is_some_and(|id| !id.is_empty())
                .then_some(person)
        })
        .collect()
}

pub(super) fn normalize_person_identity(person: &mut BaseItemPerson) {
    if person.id.as_deref().map(str::trim).unwrap_or("").is_empty() {
        if let Some(name) = person
            .name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            person.id = Some(format!("person-{}", stable_tag(name)));
        }
    }
}

pub(super) fn person_has_primary_image(person: &BaseItemPerson) -> bool {
    person
        .primary_image_tag
        .as_deref()
        .map(str::trim)
        .is_some_and(|tag| !tag.is_empty())
}

pub(super) fn rewrite_person_public_id(person: &mut BaseItemPerson) {
    // Prefer the materialized decimal public ID. When a credit has not been
    // projected yet, never omit `Id` (strict-typed clients such as Flutter/Dart
    // cast `Id` as non-null `String`) and never emit either a synthetic number
    // that could collide with an unrelated media item or a raw provider key.
    if let Some(public_id) = public_person_id(person) {
        person.id = Some(public_id);
        return;
    }

    let fallback_seed = person
        .id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .or_else(|| {
            person
                .name
                .as_deref()
                .map(str::trim)
                .filter(|name| !name.is_empty())
        });

    person.id = fallback_seed.map(|seed| {
        if seed.starts_with("person-") {
            seed.to_string()
        } else {
            format!("person-{}", stable_tag(seed))
        }
    });
}

pub fn public_person_id(person: &BaseItemPerson) -> Option<String> {
    person
        .public_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(ToOwned::to_owned)
}

pub(super) fn stable_numeric_id(value: &str) -> i64 {
    let mut hash = 0xcbf29ce484222325u64;
    for byte in value.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    (hash % 2_147_483_647) as i64
}

pub(super) fn name_long_id_pairs_from_json(value: &Value, namespace: &str) -> Vec<NameLongIdPair> {
    let Some(entries) = value.as_array() else {
        return Vec::new();
    };

    entries
        .iter()
        .filter_map(|entry| {
            if let Some(name) = entry
                .as_str()
                .map(str::trim)
                .filter(|name| !name.is_empty())
            {
                return Some(NameLongIdPair {
                    name: Some(name.to_string()),
                    id: Some(stable_numeric_id(&format!("{namespace}:{name}"))),
                });
            }

            let object = entry.as_object()?;
            let name = object
                .get("Name")
                .or_else(|| object.get("name"))
                .and_then(|value| value.as_str())
                .map(str::trim)
                .filter(|name| !name.is_empty())?
                .to_string();
            // Always derive Linlang's own deterministic numeric ID from the
            // canonical name rather than echoing a foreign source server's
            // imported `Id` (which `GenreIds`/`StudioIds` cannot resolve).
            let id = stable_numeric_id(&format!("{namespace}:{name}"));
            Some(NameLongIdPair {
                name: Some(name),
                id: Some(id),
            })
        })
        .collect()
}

#[derive(Clone)]
pub struct PersonRecord {
    pub person: BaseItemPerson,
    pub image_url: Option<String>,
    pub image_path: Option<String>,
    pub provider_ids: Option<HashMap<String, String>>,
    pub overview: Option<String>,
    pub external_urls: Vec<ExternalUrl>,
    pub premiere_date: Option<chrono::DateTime<chrono::Utc>>,
    pub production_locations: Vec<String>,
    pub date_created: Option<chrono::DateTime<chrono::Utc>>,
    pub date_modified: Option<chrono::DateTime<chrono::Utc>>,
}

pub(crate) fn person_record_from_stored(stored: emby_db::repo::people::PersonRow) -> PersonRecord {
    let person_id = stored.id;
    let provider_ids = if stored.provider_ids.is_null() {
        None
    } else {
        match serde_json::from_value(stored.provider_ids) {
            Ok(parsed) => Some(parsed),
            Err(error) => {
                tracing::warn!(%person_id, field = "provider_ids", %error, "Corrupt person JSONB column");
                None
            }
        }
    };
    let external_urls =
        super::dto::decode_jsonb_or_default(person_id, "external_urls", stored.external_urls);
    let production_locations = super::dto::decode_jsonb_or_default(
        person_id,
        "production_locations",
        stored.production_locations,
    );
    PersonRecord {
        person: BaseItemPerson {
            name: Some(stored.name),
            id: Some(stored.identity_key),
            public_id: Some(stored.public_id.to_string()),
            primary_image_tag: stored.primary_image_tag,
            ..Default::default()
        },
        image_url: stored.image_url,
        image_path: stored.image_path,
        provider_ids,
        overview: stored.overview,
        external_urls,
        premiere_date: stored.premiere_date,
        production_locations,
        date_created: Some(stored.date_created),
        date_modified: Some(stored.date_modified),
    }
}

pub(super) async fn person_records_for_libraries(
    state: &ApiState,
    library_ids: Option<Vec<Uuid>>,
    policy: emby_db::repo::VisibilityPolicy<'_>,
) -> AppResult<Vec<PersonRecord>> {
    Ok(
        emby_db::repo::people::list_in_libraries(&state.db, library_ids.as_deref(), policy)
            .await?
            .into_iter()
            .map(person_record_from_stored)
            .collect(),
    )
}

pub(super) async fn person_records_for_user(
    state: &ApiState,
    user_id: Uuid,
) -> AppResult<Vec<PersonRecord>> {
    let access = crate::routes::access::UserAccessContext::load(state, user_id).await?;
    person_records_for_libraries(
        state,
        Some(access.visible_library_ids.clone()),
        access.visibility_policy(),
    )
    .await
}

pub async fn find_person_record(
    state: &ApiState,
    id_or_name: &str,
) -> AppResult<Option<PersonRecord>> {
    let needle = id_or_name.trim();
    if needle.is_empty() {
        return Ok(None);
    }
    if let Ok(public_id) = needle.parse::<i64>() {
        return Ok(
            emby_db::repo::people::get_by_public_id(&state.db, public_id)
                .await?
                .map(person_record_from_stored),
        );
    }
    if let Some(person) = emby_db::repo::people::get_by_identity(&state.db, needle).await? {
        return Ok(Some(person_record_from_stored(person)));
    }
    Ok(emby_db::repo::people::get_by_name(&state.db, needle)
        .await?
        .map(person_record_from_stored))
}

pub async fn find_person_record_for_user(
    state: &ApiState,
    user_id: Uuid,
    id_or_name: &str,
) -> AppResult<Option<PersonRecord>> {
    let needle = id_or_name.trim();
    if needle.is_empty() {
        return Ok(None);
    }
    let access = crate::routes::access::UserAccessContext::load(state, user_id).await?;
    let library_ids = &access.visible_library_ids;
    let policy = access.visibility_policy();
    if let Ok(public_id) = needle.parse::<i64>() {
        return Ok(emby_db::repo::people::get_by_public_id_in_libraries(
            &state.db,
            public_id,
            library_ids,
            policy,
        )
        .await?
        .map(person_record_from_stored));
    }
    if let Some(person) =
        emby_db::repo::people::get_by_identity_in_libraries(&state.db, needle, library_ids, policy)
            .await?
    {
        return Ok(Some(person_record_from_stored(person)));
    }
    Ok(
        emby_db::repo::people::get_by_name_in_libraries(&state.db, needle, library_ids, policy)
            .await?
            .map(person_record_from_stored),
    )
}

pub async fn find_person_item_dto(
    state: &ApiState,
    id_or_name: &str,
) -> AppResult<Option<BaseItemDto>> {
    let Some(record) = find_person_record(state, id_or_name).await? else {
        return Ok(None);
    };
    Ok(Some(person_record_to_dto(
        record,
        Some(state.config.server_id.as_str()),
    )))
}

pub async fn find_person_item_dto_for_user(
    state: &ApiState,
    user_id: Uuid,
    id_or_name: &str,
) -> AppResult<Option<BaseItemDto>> {
    let Some(record) = find_person_record_for_user(state, user_id, id_or_name).await? else {
        return Ok(None);
    };
    Ok(Some(person_record_to_dto(
        record,
        Some(state.config.server_id.as_str()),
    )))
}

pub(crate) fn person_record_to_dto(record: PersonRecord, server_id: Option<&str>) -> BaseItemDto {
    let id = public_person_id(&record.person).or(record.person.id.clone());
    let date_created = record
        .date_created
        .as_ref()
        .map(|value| emby_date(value.clone()));
    let date_modified = record
        .date_modified
        .as_ref()
        .map(|value| emby_date(value.clone()));
    let name = record.person.name.clone();
    let raw_person_id = record.person.id.as_deref().unwrap_or_default();
    let presentation_unique_key = format!(
        "{}{}",
        stable_tag(&format!("person-id:{raw_person_id}")),
        stable_tag(&format!(
            "person-name:{}",
            name.as_deref().unwrap_or_default()
        ))
    );
    let primary_image_tag = record.person.primary_image_tag.clone();
    let mut image_tags = HashMap::new();
    if let Some(tag) = primary_image_tag.clone() {
        image_tags.insert("Primary".into(), tag);
    }

    BaseItemDto {
        name: name.clone(),
        server_id: server_id.map(str::to_string),
        id: id.clone(),
        etag: id
            .as_deref()
            .or(record.person.name.as_deref())
            .map(stable_tag),
        provider_ids: person_provider_ids_for_emby(record.provider_ids),
        date_created: date_created.clone(),
        date_modified,
        sort_name: name.clone(),
        forced_sort_name: name,
        presentation_unique_key: Some(presentation_unique_key),
        is_folder: Some(false),
        item_type: Some("Person".into()),
        primary_image_tag: primary_image_tag.clone(),
        primary_image_item_id: if primary_image_tag.is_some() {
            id.clone()
        } else {
            None
        },
        image_tags,
        primary_image_aspect_ratio: if primary_image_tag.is_some() {
            Some(2.0 / 3.0)
        } else {
            None
        },
        overview: record.overview,
        premiere_date: record.premiere_date.map(emby_date),
        production_year: record.premiere_date.map(|date| date.year()),
        production_locations: record.production_locations,
        external_urls: record.external_urls,
        display_preferences_id: id,
        can_delete: Some(false),
        can_download: Some(false),
        ..Default::default()
    }
}

pub(super) fn person_provider_ids_for_emby(
    provider_ids: Option<HashMap<String, String>>,
) -> Option<HashMap<String, String>> {
    let mut provider_ids = provider_ids?;
    let mut tmdb_value = None;
    provider_ids.retain(|key, value| {
        if key.eq_ignore_ascii_case("tmdb") {
            if key == "tmdb" || tmdb_value.is_none() {
                tmdb_value = Some(value.clone());
            }
            false
        } else {
            true
        }
    });
    if let Some(value) = tmdb_value {
        provider_ids.insert("tmdb".into(), value);
    }
    Some(provider_ids)
}

pub(super) fn should_include_requested_virtual_people(q: &ItemsQuery, user_route: bool) -> bool {
    if requested_item_types_exclude_person(q) {
        return false;
    }
    if user_route {
        return requested_item_types_are_only_person(q);
    }
    let include_types = csv_values(q.include_item_types.as_deref());
    include_types.is_empty() || requested_item_types_include_person(q)
}

pub(super) async fn apply_person_filters(
    state: &ApiState,
    query: &mut ItemQuery,
    person_ids: Option<&str>,
    persons: Option<&str>,
    person_types: Option<&str>,
) -> AppResult<()> {
    let requested_ids = csv_values(person_ids);
    let mut identity_keys = Vec::new();
    let names = csv_values(persons);
    if !requested_ids.is_empty() {
        for id in &requested_ids {
            let person = match id.parse::<i64>() {
                Ok(public_id) => {
                    emby_db::repo::people::get_by_public_id(&state.db, public_id).await?
                }
                Err(_) => emby_db::repo::people::get_by_identity(&state.db, id).await?,
            };
            if let Some(person) = person {
                // Emby public Person IDs are a presentation identifier. Cast
                // credits are keyed by the stable metadata identity, so never
                // leak the decimal ID into the credit predicate. Doing so
                // alongside a display-name OR forces a full cast scan.
                if !identity_keys
                    .iter()
                    .any(|existing| existing == &person.identity_key)
                {
                    identity_keys.push(person.identity_key);
                }
            }
        }
    }
    if !identity_keys.is_empty() {
        query.person_ids = Some(identity_keys);
    } else if !requested_ids.is_empty() {
        // Preserve the normal no-match behavior for an unknown PersonId.
        query.person_ids = Some(vec!["__linlang_missing_person__".into()]);
    }
    if !names.is_empty() {
        query.person_names = Some(names);
    }
    let types = person_type_filter_values(person_types);
    if !types.is_empty() {
        query.person_types = Some(types);
    }
    Ok(())
}

pub(super) fn person_type_filter_values(value: Option<&str>) -> Vec<String> {
    let mut values = csv_values(value);
    if values
        .iter()
        .any(|value| value.eq_ignore_ascii_case("GuestStar"))
        && !values
            .iter()
            .any(|value| value.eq_ignore_ascii_case("Actor"))
    {
        values.push("Actor".into());
    }
    values
}

pub(super) fn requested_item_types_include_person(q: &ItemsQuery) -> bool {
    csv_values(q.include_item_types.as_deref())
        .iter()
        .any(|item_type| item_type.eq_ignore_ascii_case("Person"))
}

pub(super) fn requested_item_types_are_only_person(q: &ItemsQuery) -> bool {
    let item_types = csv_values(q.include_item_types.as_deref());
    item_types.len() == 1 && item_types[0].eq_ignore_ascii_case("Person")
}

pub(super) fn requested_item_types_exclude_person(q: &ItemsQuery) -> bool {
    csv_values(q.exclude_item_types.as_deref())
        .iter()
        .any(|item_type| item_type.eq_ignore_ascii_case("Person"))
}

pub(super) fn virtual_person_matches_item_query(person: &BaseItemDto, query: &ItemQuery) -> bool {
    if let Some(year) = query.production_year
        && person.production_year != Some(year)
    {
        return false;
    }
    if let Some(years) = query.production_years.as_ref()
        && !years.is_empty()
        && !person
            .production_year
            .is_some_and(|year| years.contains(&year))
    {
        return false;
    }

    let provider_ids = person.provider_ids.as_ref();
    let provider_matches = |provider_name: &str, provider_id: &str| {
        provider_ids.is_some_and(|provider_ids| {
            provider_ids.iter().any(|(key, value)| {
                key.eq_ignore_ascii_case(provider_name)
                    && value.trim().eq_ignore_ascii_case(provider_id.trim())
            })
        })
    };
    let provider_present = |provider_name: &str| {
        provider_ids.is_some_and(|provider_ids| {
            provider_ids.iter().any(|(key, value)| {
                key.eq_ignore_ascii_case(provider_name) && !value.trim().is_empty()
            })
        })
    };

    if let Some(provider_filters) = query.any_provider_id_equals.as_ref() {
        if provider_filters.is_empty()
            || !provider_filters
                .iter()
                .any(|(provider_name, provider_id)| provider_matches(provider_name, provider_id))
        {
            return false;
        }
    }
    if query
        .provider_id_presence
        .iter()
        .any(|(provider_name, expected)| provider_present(provider_name) != *expected)
    {
        return false;
    }
    if let Some(expected) = query.has_overview {
        let present = person
            .overview
            .as_deref()
            .is_some_and(|overview| !overview.trim().is_empty());
        if present != expected {
            return false;
        }
    }
    if let Some(expected) = query.has_official_rating {
        let present = person
            .official_rating
            .as_deref()
            .is_some_and(|rating| !rating.trim().is_empty());
        if present != expected {
            return false;
        }
    }
    if let Some(expected) = query.has_subtitles {
        let present = person
            .media_streams
            .iter()
            .any(|stream| stream.stream_type == Some(MediaStreamType::Subtitle));
        if present != expected {
            return false;
        }
    }
    // Real Emby does not apply HasParentalRating to virtual Person records;
    // it leaves the person result set unchanged for either boolean value.
    if query.is_special_season.is_some() {
        return false;
    }
    if let Some(expected) = query.is_unaired {
        let Some(premiere_date) = person
            .premiere_date
            .as_deref()
            .and_then(parse_emby_datetime)
        else {
            return false;
        };
        if (premiere_date > chrono::Utc::now()) != expected {
            return false;
        }
    }
    if let Some(expected) = query.is_folder
        && expected
    {
        return false;
    }
    // Favourite state for virtual Person records is stored separately from
    // playable media state and is applied by the caller before this generic
    // metadata predicate runs.
    if query.is_played == Some(true) {
        return false;
    }
    if query.parental_rating_limit.is_some_and(|limit| limit < 0) {
        return false;
    }
    if query.min_premiere_date.is_some_and(|min| {
        person
            .premiere_date
            .as_deref()
            .and_then(parse_emby_datetime)
            .is_none_or(|date| date < min)
    }) {
        return false;
    }
    if query.max_premiere_date.is_some_and(|max| {
        person
            .premiere_date
            .as_deref()
            .and_then(parse_emby_datetime)
            .is_none_or(|date| date > max)
    }) {
        return false;
    }
    if let Some(prefix) = query.name_starts_with.as_deref() {
        let lower = prefix.to_lowercase();
        let name_matches = person
            .name
            .as_deref()
            .is_some_and(|name| name.to_lowercase().starts_with(&lower));
        let sort_matches = person
            .sort_name
            .as_deref()
            .is_some_and(|sort_name| sort_name.to_lowercase().starts_with(&lower));
        if !name_matches && !sort_matches {
            return false;
        }
    }
    if let Some(bound) = query.name_starts_with_or_greater.as_deref() {
        let sort_text = person
            .sort_name
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .or(person.name.as_deref())
            .unwrap_or_default()
            .to_lowercase();
        if sort_text.as_str() < bound.to_lowercase().as_str() {
            return false;
        }
    }
    if let Some(bound) = query.name_less_than.as_deref() {
        let sort_text = person
            .sort_name
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .or(person.name.as_deref())
            .unwrap_or_default()
            .to_lowercase();
        if sort_text.as_str() >= bound.to_lowercase().as_str() {
            return false;
        }
    }
    if query
        .audio_codecs
        .as_ref()
        .is_some_and(|codecs| !codecs.is_empty())
        || query
            .subtitle_codecs
            .as_ref()
            .is_some_and(|codecs| !codecs.is_empty())
        || query.parent_index_number.is_some()
    {
        return false;
    }
    if query
        .genres
        .as_ref()
        .is_some_and(|genres| !genres.is_empty())
        || query
            .studios
            .as_ref()
            .is_some_and(|studios| !studios.is_empty())
        || query.tags.as_ref().is_some_and(|tags| !tags.is_empty())
        || (query.policy_tag_blocking_mode_inclusive
            && query
                .policy_blocked_tags
                .as_ref()
                .is_some_and(|tags| !tags.is_empty()))
    {
        return false;
    }

    true
}

pub(super) fn can_page_virtual_people_in_database(query: &ItemQuery) -> bool {
    use emby_db::repo::items::{SortKey, SortSpec};

    let sort_spec = SortSpec::parse(query.sort_by.as_deref(), query.sort_order.as_deref());
    let sql_supported_sort = sort_spec.clauses.iter().all(|clause| {
        matches!(
            clause.key,
            SortKey::SortName
                | SortKey::Name
                | SortKey::DateCreated
                | SortKey::DateLastContentAdded
        )
    });

    sql_supported_sort
        && query.production_year.is_none()
        && query.production_years.is_none()
        && query.any_provider_id_equals.is_none()
        && query.provider_id_presence.is_empty()
        && query.has_overview.is_none()
        && query.has_official_rating.is_none()
        && query.has_subtitles.is_none()
        && query.is_special_season.is_none()
        && query.is_unaired.is_none()
        && query.is_folder != Some(true)
        && query.is_played != Some(true)
        && !query.parental_rating_limit.is_some_and(|limit| limit < 0)
        && query.min_premiere_date.is_none()
        && query.max_premiere_date.is_none()
        && query.name_starts_with.is_none()
        && query.name_starts_with_or_greater.is_none()
        && query.name_less_than.is_none()
        && query.parent_index_number.is_none()
        && query.audio_codecs.is_none()
        && query.subtitle_codecs.is_none()
        && query.exclude_ids.as_ref().is_none_or(Vec::is_empty)
        && query.genres.as_ref().is_none_or(Vec::is_empty)
        && query.studios.as_ref().is_none_or(Vec::is_empty)
        && query.tags.as_ref().is_none_or(Vec::is_empty)
        && !(query.policy_tag_blocking_mode_inclusive
            && query
                .policy_blocked_tags
                .as_ref()
                .is_some_and(|tags| !tags.is_empty()))
}

pub(super) async fn person_dtos_with_optional_user_data(
    state: &ApiState,
    user_id: Uuid,
    rows: Vec<emby_db::repo::people::PersonRow>,
    include_user_data: bool,
) -> AppResult<Vec<BaseItemDto>> {
    let server_id = state.config.server_id.as_str();
    let mut dtos = rows
        .into_iter()
        .map(person_record_from_stored)
        .map(|record| person_record_to_dto(record, Some(server_id)))
        .collect::<Vec<_>>();
    if include_user_data {
        let public_ids = dtos
            .iter()
            .filter_map(|dto| dto.id.as_deref()?.parse::<i64>().ok())
            .collect::<Vec<_>>();
        let favorites =
            emby_db::repo::people::favorite_public_ids(&state.db, user_id, &public_ids).await?;
        for dto in &mut dtos {
            let is_favorite = dto
                .id
                .as_deref()
                .and_then(|id| id.parse::<i64>().ok())
                .is_some_and(|id| favorites.contains(&id));
            dto.user_data = Some(json!({
                "PlaybackPositionTicks": 0,
                "PlayCount": 0,
                "IsFavorite": is_favorite,
                "Played": false,
            }));
        }
    }
    Ok(dtos)
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn project_person_rows_with_user_data(
    state: &ApiState,
    user_id: Uuid,
    rows: Vec<emby_db::repo::people::PersonRow>,
    include_user_data: bool,
    fields: Option<&str>,
    enable_images: Option<bool>,
    enable_image_types: Option<&str>,
    image_type_limit: Option<i32>,
) -> AppResult<Vec<Value>> {
    let dtos = person_dtos_with_optional_user_data(state, user_id, rows, include_user_data).await?;
    Ok(dtos
        .into_iter()
        .map(|dto| {
            project_item_dto_with_image_options(
                dto,
                ItemProjection::Person,
                fields,
                enable_images,
                enable_image_types,
                image_type_limit,
            )
        })
        .collect())
}

pub(super) fn should_include_people_in_mixed_items(q: &ItemsQuery, query: &ItemQuery) -> bool {
    if q.parent_id.is_some()
        || q.library_id.is_some()
        || q.ids.is_some()
        || q.is_folder.is_some()
        || query.person_ids.is_some()
        || query.person_names.is_some()
        || query.person_types.is_some()
    {
        return false;
    }

    if requested_item_types_exclude_person(q) {
        return false;
    }

    let include_types = csv_values(q.include_item_types.as_deref());
    if !include_types.is_empty() {
        return requested_item_types_include_person(q);
    }

    match (&query.item_type, &query.item_types) {
        (Some(item_type), _) => item_type.eq_ignore_ascii_case("Person"),
        (_, Some(item_types)) => item_types
            .iter()
            .any(|item_type| item_type.eq_ignore_ascii_case("Person")),
        (None, None) => true,
    }
}

pub(super) fn person_matches_query(
    record: &PersonRecord,
    search_term: Option<&str>,
    enable_chinese_search: bool,
) -> bool {
    let Some(term) = search_term.map(str::trim).filter(|term| !term.is_empty()) else {
        return true;
    };
    let Some(name) = record.person.name.as_deref() else {
        return false;
    };
    if enable_chinese_search {
        emby_core::chinese::matches_chinese_search(&[Some(name)], term)
    } else {
        name.to_ascii_lowercase()
            .contains(&term.to_ascii_lowercase())
    }
}

pub(super) fn compare_optional_text(
    left: Option<&str>,
    right: Option<&str>,
    descending: bool,
) -> std::cmp::Ordering {
    match (left, right) {
        (Some(left), Some(right)) if descending => right.cmp(left),
        (Some(left), Some(right)) => left.cmp(right),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    }
}

pub(super) fn compare_optional_ord<T: Ord>(
    left: Option<T>,
    right: Option<T>,
    descending: bool,
) -> std::cmp::Ordering {
    match (left, right) {
        (Some(left), Some(right)) if descending => right.cmp(&left),
        (Some(left), Some(right)) => left.cmp(&right),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    }
}

pub(super) fn compare_optional_f64(
    left: Option<f64>,
    right: Option<f64>,
    descending: bool,
) -> std::cmp::Ordering {
    match (left, right) {
        (Some(left), Some(right)) if descending => right
            .partial_cmp(&left)
            .unwrap_or(std::cmp::Ordering::Equal),
        (Some(left), Some(right)) => left
            .partial_cmp(&right)
            .unwrap_or(std::cmp::Ordering::Equal),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    }
}

pub(super) fn projected_sort_text(item: &Value) -> String {
    item.get("SortName")
        .or_else(|| item.get("Name"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase()
}

pub(super) fn projected_name_text(item: &Value) -> String {
    item.get("Name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase()
}

pub(super) fn sort_projected_items(
    items: &mut [Value],
    sort_by: Option<&str>,
    sort_order: Option<&str>,
) {
    use emby_db::repo::items::{SortKey, SortSpec, parental_rating_value};

    let spec = SortSpec::parse(sort_by, sort_order);
    items.sort_by(|left, right| {
        for clause in &spec.clauses {
            let desc = clause.direction.is_descending();
            let ord = match clause.key {
                SortKey::Name => {
                    let ord = projected_name_text(left).cmp(&projected_name_text(right));
                    if desc { ord.reverse() } else { ord }
                }
                SortKey::DateCreated | SortKey::DateLastContentAdded => compare_optional_text(
                    left.get("DateCreated").and_then(Value::as_str),
                    right.get("DateCreated").and_then(Value::as_str),
                    desc,
                ),
                SortKey::DateModified => compare_optional_text(
                    left.get("DateModified").and_then(Value::as_str),
                    right.get("DateModified").and_then(Value::as_str),
                    desc,
                ),
                SortKey::PremiereDate => compare_optional_text(
                    left.get("PremiereDate").and_then(Value::as_str),
                    right.get("PremiereDate").and_then(Value::as_str),
                    desc,
                ),
                SortKey::ProductionYear => compare_optional_ord(
                    left.get("ProductionYear").and_then(Value::as_i64),
                    right.get("ProductionYear").and_then(Value::as_i64),
                    desc,
                ),
                SortKey::CommunityRating => compare_optional_f64(
                    left.get("CommunityRating").and_then(Value::as_f64),
                    right.get("CommunityRating").and_then(Value::as_f64),
                    desc,
                ),
                SortKey::CriticRating => compare_optional_f64(
                    left.get("CriticRating").and_then(Value::as_f64),
                    right.get("CriticRating").and_then(Value::as_f64),
                    desc,
                ),
                SortKey::Runtime => compare_optional_ord(
                    left.get("RunTimeTicks").and_then(Value::as_i64),
                    right.get("RunTimeTicks").and_then(Value::as_i64),
                    desc,
                ),
                SortKey::OfficialRating => compare_optional_ord(
                    left.get("OfficialRating")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .map(|value| parental_rating_value(Some(value))),
                    right
                        .get("OfficialRating")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .map(|value| parental_rating_value(Some(value))),
                    desc,
                ),
                SortKey::IsFolder => {
                    let l = left
                        .get("IsFolder")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let r = right
                        .get("IsFolder")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    if desc { r.cmp(&l) } else { l.cmp(&r) }
                }
                SortKey::IndexNumber => compare_optional_ord(
                    left.get("IndexNumber").and_then(Value::as_i64),
                    right.get("IndexNumber").and_then(Value::as_i64),
                    desc,
                ),
                SortKey::ParentIndexNumber => compare_optional_ord(
                    left.get("ParentIndexNumber").and_then(Value::as_i64),
                    right.get("ParentIndexNumber").and_then(Value::as_i64),
                    desc,
                ),
                SortKey::DatePlayed => compare_optional_text(
                    left.pointer("/UserData/LastPlayedDate")
                        .and_then(Value::as_str),
                    right
                        .pointer("/UserData/LastPlayedDate")
                        .and_then(Value::as_str),
                    desc,
                ),
                SortKey::PlayCount => {
                    let l = left
                        .pointer("/UserData/PlayCount")
                        .and_then(Value::as_i64)
                        .unwrap_or(0);
                    let r = right
                        .pointer("/UserData/PlayCount")
                        .and_then(Value::as_i64)
                        .unwrap_or(0);
                    if desc { r.cmp(&l) } else { l.cmp(&r) }
                }
                SortKey::IsPlayed => {
                    let l = if left
                        .pointer("/UserData/Played")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                    {
                        0
                    } else {
                        1
                    };
                    let r = if right
                        .pointer("/UserData/Played")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                    {
                        0
                    } else {
                        1
                    };
                    if desc { r.cmp(&l) } else { l.cmp(&r) }
                }
                SortKey::IsFavoriteOrLiked => {
                    let l = left
                        .pointer("/UserData/IsFavorite")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let r = right
                        .pointer("/UserData/IsFavorite")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    if desc { r.cmp(&l) } else { l.cmp(&r) }
                }
                SortKey::SortName
                | SortKey::SeriesPresentation
                | SortKey::SeriesSortName
                | SortKey::Random => {
                    let ord = projected_sort_text(left).cmp(&projected_sort_text(right));
                    if desc { ord.reverse() } else { ord }
                }
            };
            if ord != std::cmp::Ordering::Equal {
                return ord;
            }
        }
        let fallback = projected_sort_text(left).cmp(&projected_sort_text(right));
        if spec.primary_direction.is_descending() {
            fallback.reverse()
        } else {
            fallback
        }
    });
}

pub(super) fn remove_person_aspect_ratio(items: &mut [Value]) {
    for item in items {
        let Value::Object(object) = item else {
            continue;
        };
        if object.get("Type").and_then(Value::as_str) == Some("Person") {
            object.remove("PrimaryImageAspectRatio");
        }
    }
}

pub(super) fn remove_series_runtime_ticks(items: &mut [Value]) {
    for item in items {
        let Value::Object(object) = item else {
            continue;
        };
        if object.get("Type").and_then(Value::as_str) == Some("Series") {
            object.remove("RunTimeTicks");
        }
    }
}

pub(super) async fn person_dtos_for_mixed_items(
    state: &ApiState,
    user_id: Uuid,
    search_term: Option<&str>,
    item_query: &ItemQuery,
    exclude_person_tokens: &[String],
    include_user_data: bool,
) -> AppResult<Vec<BaseItemDto>> {
    let server_id = state.config.server_id.as_str();
    let enable_chinese_search = item_query.enable_chinese_search;
    let people = person_records_for_user(state, user_id)
        .await?
        .into_iter()
        .filter(|record| person_matches_query(record, search_term, enable_chinese_search))
        .map(|record| person_record_to_dto(record, Some(server_id)))
        .filter(|dto| virtual_person_matches_item_query(dto, item_query))
        .filter(|dto| {
            exclude_person_tokens.is_empty()
                || dto.id.as_deref().is_none_or(|id| {
                    !exclude_person_tokens
                        .iter()
                        .any(|excluded| excluded.eq_ignore_ascii_case(id))
                })
        })
        .collect::<Vec<_>>();
    let public_ids = people
        .iter()
        .filter_map(|person| person.id.as_deref()?.parse::<i64>().ok())
        .collect::<Vec<_>>();
    let favorites = if item_query.is_favorite.is_some() || include_user_data {
        emby_db::repo::people::favorite_public_ids(&state.db, user_id, &public_ids).await?
    } else {
        Default::default()
    };
    Ok(people
        .into_iter()
        .filter(|person| {
            item_query.is_favorite.is_none_or(|is_favorite| {
                person
                    .id
                    .as_deref()
                    .and_then(|id| id.parse::<i64>().ok())
                    .is_some_and(|id| favorites.contains(&id))
                    == is_favorite
            })
        })
        .map(|mut person| {
            if include_user_data {
                let is_favorite = person
                    .id
                    .as_deref()
                    .and_then(|id| id.parse::<i64>().ok())
                    .is_some_and(|id| favorites.contains(&id));
                person.user_data = Some(json!({
                    "PlaybackPositionTicks": 0,
                    "PlayCount": 0,
                    "IsFavorite": is_favorite,
                    "Played": false,
                }));
            }
            person
        })
        .collect())
}

/// Fetch only the leading virtual Person candidates needed to merge a mixed
/// Items response. Returns unprojected `BaseItemDto`s so mixed sorting sees all
/// metadata fields (`CommunityRating`, `PremiereDate`, `DateCreated`, etc.)
/// before the final page is projected.
#[allow(clippy::too_many_arguments)]
pub(super) async fn person_dtos_page_for_mixed_items(
    state: &ApiState,
    visibility_user_id: Uuid,
    item_query: &ItemQuery,
    include_user_data: bool,
    take: i64,
    include_total_count: bool,
) -> AppResult<(Vec<BaseItemDto>, i64)> {
    let user_id = item_query.user_id.unwrap_or(visibility_user_id);
    let library_ids = item_query.library_ids.as_deref().unwrap_or_default();
    let policy = emby_db::repo::VisibilityPolicy {
        parental_rating_limit: item_query.parental_rating_limit,
        blocked_tags: item_query.policy_blocked_tags.as_deref(),
        tag_blocking_mode_inclusive: item_query.policy_tag_blocking_mode_inclusive,
    };
    let search_term = item_query
        .name_contains
        .as_deref()
        .map(str::trim)
        .filter(|term| !term.is_empty());
    let sort_spec = emby_db::repo::items::SortSpec::parse(
        item_query.sort_by.as_deref(),
        item_query.sort_order.as_deref(),
    );
    let sort_by_date_created = sort_spec.is_primary_date_created();
    let descending = sort_spec.primary_direction.is_descending();
    let enable_chinese_search = item_query.enable_chinese_search;
    let rows = match item_query.is_favorite {
        Some(is_favorite) => {
            emby_db::repo::people::list_page_by_favorite_in_libraries(
                &state.db,
                user_id,
                is_favorite,
                library_ids,
                policy,
                None,
                None,
                true,
                search_term,
                enable_chinese_search,
                sort_by_date_created,
                descending,
                0,
                take,
            )
            .await?
        }
        None => {
            emby_db::repo::people::list_mixed_items_page_in_libraries(
                &state.db,
                library_ids,
                policy,
                search_term,
                enable_chinese_search,
                sort_by_date_created,
                descending,
                0,
                take,
            )
            .await?
        }
    };
    let people =
        person_dtos_with_optional_user_data(state, user_id, rows, include_user_data).await?;
    let total = if include_total_count {
        match item_query.is_favorite {
            Some(is_favorite) => {
                emby_db::repo::people::count_by_favorite_in_libraries(
                    &state.db,
                    user_id,
                    is_favorite,
                    library_ids,
                    policy,
                    None,
                    None,
                    true,
                    search_term,
                    enable_chinese_search,
                )
                .await?
            }
            None => {
                emby_db::repo::people::count_in_libraries(
                    &state.db,
                    library_ids,
                    policy,
                    search_term,
                    enable_chinese_search,
                )
                .await?
            }
        }
    } else {
        0
    };
    Ok((people, total))
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn projected_requested_virtual_people(
    state: &ApiState,
    user_id: Uuid,
    requested_ids: &[&str],
    item_query: &ItemQuery,
    fields: Option<&str>,
    enable_images: Option<bool>,
    enable_image_types: Option<&str>,
    image_type_limit: Option<i32>,
) -> AppResult<Vec<Value>> {
    let requested_ids = requested_ids
        .iter()
        .filter_map(|id| id.parse::<i64>().ok())
        .collect::<Vec<_>>();
    if requested_ids.is_empty() {
        return Ok(Vec::new());
    }
    let access = crate::routes::access::UserAccessContext::load(state, user_id).await?;
    let server_id = state.config.server_id.as_str();
    Ok(emby_db::repo::people::get_by_public_ids_in_libraries(
        &state.db,
        &requested_ids,
        &access.visible_library_ids,
        access.visibility_policy(),
    )
    .await?
    .into_iter()
    .map(person_record_from_stored)
    .map(|record| person_record_to_dto(record, Some(server_id)))
    .filter(|dto| virtual_person_matches_item_query(dto, item_query))
    .map(|dto| {
        project_item_dto_with_image_options(
            dto,
            ItemProjection::Person,
            fields,
            enable_images,
            enable_image_types,
            image_type_limit,
        )
    })
    .collect())
}
