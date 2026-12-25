use std::collections::HashMap;

use emby_db::models::{EntityScrapeState, MediaItemRow};
use emby_db::repo::items::{self, ItemQuery};
use emby_db::repo::scrape_tracking::{self, MetadataIssue};
use emby_dto::admin::{
    MetadataIssueFilter, MetadataIssueItem, MetadataIssuePage, MetadataIssueQuery,
    MetadataRetryRequest, MetadataRetryResult, MetadataScrapeStatus,
};

use super::*;

fn library_scope(value: Option<&str>) -> AppResult<Option<i64>> {
    value
        .map(|id| {
            parse_media_id(id).ok_or_else(|| AppError::ValidationError("Invalid LibraryId".into()))
        })
        .transpose()
}

fn names(value: Option<String>) -> Option<Vec<String>> {
    value.map(|list| {
        list.split(['|', ','])
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .collect()
    })
}

fn issue_query(q: MetadataIssueQuery) -> AppResult<ItemQuery> {
    let issue_filter = match q.issue_filter.unwrap_or(MetadataIssueFilter::All) {
        MetadataIssueFilter::All => None,
        MetadataIssueFilter::Unmatched => Some(MetadataIssue::Unmatched),
        MetadataIssueFilter::Failed => Some(MetadataIssue::Failed),
        MetadataIssueFilter::NoMatch => Some(MetadataIssue::NoMatch),
        MetadataIssueFilter::MissingOverview => Some(MetadataIssue::MissingOverview),
    };
    let types = ["Movie", "Series", "Season", "Episode"];
    let item_types = match q.item_type.as_deref().map(str::trim) {
        None | Some("") => types.into_iter().map(str::to_owned).collect(),
        Some(value) => {
            let kind = items::canonical_item_type(value);
            if !types.contains(&kind.as_str()) {
                return Err(AppError::ValidationError("Invalid ItemType".into()));
            }
            vec![kind]
        }
    };
    Ok(ItemQuery {
        issue_filter,
        library_id: library_scope(q.library_id.as_deref())?,
        item_types: Some(item_types),
        name_contains: q.search_term.filter(|term| !term.trim().is_empty()),
        genres: names(q.genres),
        studios: names(q.studios),
        collapse_media_versions: true,
        sort_by: Some("SortName".into()),
        start_index: i64::from(q.start_index.unwrap_or_default()),
        limit: Some(i64::from(q.limit.unwrap_or(100).clamp(1, 500))),
        ..Default::default()
    })
}

fn provider_ids(value: &Value) -> HashMap<String, String> {
    value
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(provider, id)| {
            let id = match id {
                Value::String(s) if !s.trim().is_empty() => s.trim().to_owned(),
                Value::Number(n) => n.to_string(),
                _ => return None,
            };
            Some((provider.clone(), id))
        })
        .collect()
}

fn issue_item(row: MediaItemRow, scrape: EntityScrapeState) -> MetadataIssueItem {
    let provider_ids = provider_ids(&row.provider_ids);
    let has_provider_id = provider_ids.keys().any(|key| {
        ["Tmdb", "Tvdb", "Imdb", "Bangumi"]
            .iter()
            .any(|p| key.eq_ignore_ascii_case(p))
    });
    let scrape_status = match scrape.status.as_deref() {
        Some("ok") => Some(MetadataScrapeStatus::Ok),
        Some("no_match") => Some(MetadataScrapeStatus::NoMatch),
        Some("failed") => Some(MetadataScrapeStatus::Failed),
        _ => None,
    };
    MetadataIssueItem {
        id: row.id.to_string(),
        library_id: row.library_id.to_string(),
        name: row.name,
        item_type: row.r#type,
        production_year: row.production_year,
        series_name: row
            .extra_data
            .get("SeriesName")
            .and_then(Value::as_str)
            .map(str::to_owned),
        has_overview: row
            .overview
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty()),
        overview: row.overview,
        image_tags: serde_json::from_value(row.image_tags).unwrap_or_default(),
        provider_ids,
        lock_data: row.is_locked,
        locked_fields: serde_json::from_value(row.locked_fields).unwrap_or_default(),
        has_provider_id,
        scrape_status,
        scrape_error: scrape.error,
        scrape_attempted_at: scrape.attempted_at,
        scrape_next_retry_at: scrape.next_retry_at,
    }
}

pub(super) async fn list_metadata_issues(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(q): Query<MetadataIssueQuery>,
) -> AppResult<Json<MetadataIssuePage>> {
    require_admin(&auth)?;
    let mut query = issue_query(q)?;
    let flags = state.search_sort_flags().await;
    query.enable_chinese_search = flags.enable_chinese_search;
    query.enable_pinyin_sort = flags.enable_pinyin_sort;
    let (page, (pending_queue_count, failed_count, no_match_count)) = tokio::try_join!(
        items::query_items(&state.db, &query),
        scrape_tracking::scrape_counts(&state.db, query.library_id),
    )?;
    let ids: Vec<_> = page.items.iter().map(|item| item.entity_id).collect();
    let mut states = scrape_tracking::get_entity_scrape_states(&state.db, &ids).await?;
    let items = page
        .items
        .into_iter()
        .map(|row| {
            let scrape = states.remove(&row.entity_id).unwrap_or_default();
            issue_item(row, scrape)
        })
        .collect();
    Ok(Json(MetadataIssuePage {
        items,
        total_record_count: page.total_count,
        pending_queue_count,
        failed_count,
        no_match_count,
    }))
}

pub(super) async fn retry_failed(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(query): Query<MetadataRetryRequest>,
    body: Option<Json<MetadataRetryRequest>>,
) -> AppResult<Json<MetadataRetryResult>> {
    require_admin(&auth)?;
    let request = body.map(|Json(value)| value).unwrap_or_default();
    let library_id = library_scope(request.library_id.or(query.library_id).as_deref())?;
    let status = match request.issue_filter.or(query.issue_filter) {
        None | Some(MetadataIssueFilter::All) => None,
        Some(MetadataIssueFilter::Failed) => Some("failed"),
        Some(MetadataIssueFilter::NoMatch) => Some("no_match"),
        _ => return Err(AppError::ValidationError("Invalid retry filter".into())),
    };
    let enqueued_count =
        scrape_tracking::retry_failed_scrapes(&state.db, library_id, status).await?;
    if enqueued_count > 0 {
        state.notify_scrape_queue();
    }
    Ok(Json(MetadataRetryResult { enqueued_count }))
}
