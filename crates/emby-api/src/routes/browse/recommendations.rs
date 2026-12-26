use super::*;

pub(super) async fn get_movie_recommendations(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(q): Query<BrowseQuery>,
) -> AppResult<impl IntoResponse> {
    let user_id = user_id_from_query(&auth, q.user_id.as_deref())?;
    let category_limit = parse_recommendation_limit(q.category_limit.as_deref())?.unwrap_or(3);
    if category_limit <= 0 {
        return Ok(Json(json!([])));
    }
    // Emby accepts zero and negative ItemLimit values but falls back to its
    // internal per-category default rather than returning zero-item groups.
    let item_limit = parse_recommendation_limit(q.item_limit.as_deref())?
        .filter(|limit| *limit > 0)
        .unwrap_or(20) as i64;
    let mut access = UserAccessContext::load(&state, user_id).await?;
    let rating_limit = access.parental_rating_limit;

    if let Some(parent_id) = q.parent_id.as_deref() {
        validate_recommendation_parent_id(parent_id)?;
        if let Some(resolved_parent) = parse_optional_parent_id(Some(parent_id))? {
            if access.visible_library_ids.contains(&resolved_parent) {
                access.visible_library_ids = vec![resolved_parent];
            } else {
                return Ok(Json(json!([])));
            }
        }
    }

    let cache_key = if state.redis.is_some() {
        let query_bytes = serde_json::to_vec(&json!({
            "Query": &q,
            "TagPolicy": access
                .tag_visibility_policy
                .as_ref()
                .map(|policy| (policy.inclusive, &policy.tags)),
        }))
        .map_err(|error| {
            AppError::InternalError(format!("Cannot encode recommendations cache key: {error}"))
        })?;
        format!(
            "movie-recommendations:{user_id}:rating={rating_limit:?}:query={}:libraries={}",
            hex::encode(sha2::Sha256::digest(query_bytes)),
            crate::state::hash_sorted_id_list(&access.visible_library_ids),
        )
    } else {
        String::new()
    };
    let value = state
        .get_or_compute_user_media_read_json(
            user_id,
            &cache_key,
            Duration::from_secs(30),
            || async {
                let mut source_rows = recommendation_source_rows(&state, user_id, &access).await?;
                if source_rows.is_empty() {
                    source_rows = recommendation_fallback_rows(&state, &access).await?;
                }

                const MAX_CANDIDATE_PEOPLE: usize = 60;
                let mut candidate_people: Vec<(RecommendationPerson, i64)> = Vec::new();
                let mut seen_people = std::collections::HashSet::new();
                'collect_people: for source in &source_rows {
                    for person in recommendation_people(source) {
                        let dedupe_key = person
                            .id
                            .as_deref()
                            .map(|id| format!("id:{id}"))
                            .unwrap_or_else(|| {
                                format!("name:{}", person.name.to_ascii_lowercase())
                            });
                        if !seen_people.insert(dedupe_key) {
                            continue;
                        }
                        candidate_people.push((person, source.id));
                        if candidate_people.len() >= MAX_CANDIDATE_PEOPLE {
                            break 'collect_people;
                        }
                    }
                }

                let mut categories = Vec::new();
                if !candidate_people.is_empty() {
                    let mut batch_ids = Vec::new();
                    let mut batch_names = Vec::new();
                    for (person, _) in &candidate_people {
                        if let Some(id) = person.id.as_deref() {
                            batch_ids.push(id.to_string());
                        } else {
                            batch_names.push(person.name.clone());
                        }
                    }
                    let batch_limit = (i64::from(category_limit) * item_limit * 4).clamp(100, 600);
                    let mut batch_query = ItemQuery {
                        item_type: Some("Movie".into()),
                        collapse_media_versions: true,
                        person_ids: (!batch_ids.is_empty()).then_some(batch_ids),
                        person_names: (!batch_names.is_empty()).then_some(batch_names),
                        person_types: Some(vec!["Actor".into(), "Director".into()]),
                        sort_by: Some("CommunityRating".into()),
                        sort_order: Some("Descending".into()),
                        limit: Some(batch_limit),
                        skip_total_count: true,
                        ..Default::default()
                    };
                    access.apply_to_item_query(&mut batch_query);
                    let candidate_movies =
                        emby_db::repo::items::query_items(&state.db, &batch_query)
                            .await?
                            .items;

                    for (person, source_id) in candidate_people {
                        let rows: Vec<MediaItemRow> = candidate_movies
                            .iter()
                            .filter(|row| {
                                row.id != source_id
                                    && row_matches_recommendation_person(row, &person)
                            })
                            .take(item_limit as usize)
                            .cloned()
                            .collect();
                        if rows.is_empty() {
                            continue;
                        }
                        let items = ItemListOptions {
                            fields: None,
                            ..q.list_options(ItemProjection::Suggestions, false)
                        }
                        .finalize_rows(&state, rows, user_id, None, &access, None)
                        .await?;
                        let recommendation_type = if person.kind.eq_ignore_ascii_case("Director") {
                            "HasDirectorFromRecentlyPlayed"
                        } else {
                            "HasActorFromRecentlyPlayed"
                        };
                        categories.push(json!({
                            "RecommendationType": recommendation_type,
                            "BaselineItemName": person.name,
                            "CategoryId": recommendation_category_id(&person),
                            "Items": items,
                        }));
                        if categories.len() >= category_limit as usize {
                            break;
                        }
                    }
                }
                Ok(json!(categories))
            },
        )
        .await?;
    Ok(Json(value))
}

#[derive(Clone, Debug)]
pub(super) struct RecommendationPerson {
    pub(super) id: Option<String>,
    pub(super) name: String,
    pub(super) kind: String,
}

// Enough recent source titles to form several actor/director categories while
// keeping both the play-state lookup and the subsequent `ids = ANY(...)`
// media query bounded for users with long playback histories.
const RECOMMENDATION_RECENT_SOURCE_LIMIT: i64 = 50;

pub(super) fn parse_recommendation_limit(value: Option<&str>) -> AppResult<Option<i32>> {
    value
        .map(|value| {
            value.parse::<i32>().map_err(|_| AppError::PlainText {
                status: StatusCode::INTERNAL_SERVER_ERROR,
                message: format!("The input string '{value}' was not in a correct format."),
            })
        })
        .transpose()
}

pub(super) fn validate_recommendation_parent_id(value: &str) -> AppResult<()> {
    if is_well_formed_media_id(value) {
        return Ok(());
    }
    Err(emby_guid_format_error())
}

async fn recommendation_source_rows(
    state: &ApiState,
    user_id: Uuid,
    access: &UserAccessContext,
) -> AppResult<Vec<emby_db::models::MediaItemRow>> {
    let ids = emby_db::repo::playstate::get_recently_played_item_ids_for_user(
        &state.db,
        user_id,
        Some("Movie"),
        &access.visible_library_ids,
        access.parental_rating_limit,
        access.policy_tags(),
        access.policy_inclusive(),
        RECOMMENDATION_RECENT_SOURCE_LIMIT,
    )
    .await?;
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    // The recently-played source itself must obey the same library, rating,
    // and tag visibility rules as the recommendation items.  Reading rows by
    // ID directly can otherwise expose a blocked title through its actor name.
    let mut query = ItemQuery {
        item_type: Some("Movie".into()),
        ids: Some(ids.clone()),
        collapse_media_versions: true,
        limit: Some(ids.len() as i64),
        skip_total_count: true,
        ..Default::default()
    };
    access.apply_to_item_query(&mut query);
    let rows = emby_db::repo::items::query_items(&state.db, &query)
        .await?
        .items;
    let by_id: std::collections::HashMap<i64, emby_db::models::MediaItemRow> =
        rows.into_iter().map(|row| (row.id, row)).collect();
    Ok(ids
        .into_iter()
        .filter_map(|id| by_id.get(&id).cloned())
        .collect())
}

async fn recommendation_fallback_rows(
    state: &ApiState,
    access: &UserAccessContext,
) -> AppResult<Vec<emby_db::models::MediaItemRow>> {
    let mut query = ItemQuery {
        item_type: Some("Movie".into()),
        collapse_media_versions: true,
        sort_by: Some("CommunityRating".into()),
        sort_order: Some("Descending".into()),
        limit: Some(50),
        skip_total_count: true,
        ..Default::default()
    };
    access.apply_to_item_query(&mut query);
    Ok(emby_db::repo::items::query_items(&state.db, &query)
        .await?
        .items)
}

fn recommendation_people(row: &emby_db::models::MediaItemRow) -> Vec<RecommendationPerson> {
    row.people
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|value| {
            let name = value.get("Name")?.as_str()?.trim();
            let kind = value.get("Type").and_then(Value::as_str).unwrap_or("Actor");
            (kind.eq_ignore_ascii_case("Actor") || kind.eq_ignore_ascii_case("Director")).then(
                || RecommendationPerson {
                    id: value
                        .get("Id")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned),
                    name: name.to_owned(),
                    kind: kind.to_owned(),
                },
            )
        })
        .collect()
}

fn row_matches_recommendation_person(
    row: &emby_db::models::MediaItemRow,
    person: &RecommendationPerson,
) -> bool {
    row.people.as_array().into_iter().flatten().any(|value| {
        let kind = value.get("Type").and_then(Value::as_str).unwrap_or("Actor");
        if !kind.eq_ignore_ascii_case(&person.kind) {
            return false;
        }
        if let Some(expected_id) = person.id.as_deref()
            && value
                .get("Id")
                .and_then(Value::as_str)
                .is_some_and(|id| id == expected_id)
        {
            return true;
        }
        value
            .get("Name")
            .and_then(Value::as_str)
            .map(str::trim)
            .is_some_and(|name| name.eq_ignore_ascii_case(&person.name))
    })
}

pub(super) fn recommendation_category_id(person: &RecommendationPerson) -> i64 {
    person
        .id
        .as_deref()
        .and_then(|id| id.parse::<i64>().ok())
        .filter(|id| *id > 0)
        .unwrap_or_else(|| stable_numeric_id(&person.name))
}
