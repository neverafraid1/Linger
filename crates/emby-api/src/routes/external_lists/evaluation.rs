use super::*;

fn entry_matches_search(entry: &ChartEntry, needle_lower: &str, enable_chinese: bool) -> bool {
    let (name, original_title): (&str, Option<&str>) = match entry {
        ChartEntry::Local(row) => (row.name.as_str(), row.original_title.as_deref()),
        ChartEntry::Virtual(item) => (item.title.as_str(), item.original_title.as_deref()),
    };
    if name.to_lowercase().contains(needle_lower)
        || original_title.is_some_and(|orig| orig.to_lowercase().contains(needle_lower))
    {
        return true;
    }
    enable_chinese
        && emby_core::chinese::matches_chinese_search(&[Some(name), original_title], needle_lower)
}

fn json_array_contains_any_ci(arr_val: &Value, wanted_lower: &[String]) -> bool {
    arr_val.as_array().is_some_and(|arr| {
        arr.iter().any(|entry| {
            let text = entry
                .as_str()
                .or_else(|| entry.get("Name").and_then(Value::as_str))
                .or_else(|| entry.get("name").and_then(Value::as_str))
                .unwrap_or_default()
                .trim()
                .to_lowercase();
            !text.is_empty() && wanted_lower.iter().any(|w| w == &text)
        })
    })
}

fn json_array_contains_all_ci(arr_val: &Value, wanted_lower: &[String]) -> bool {
    let present: HashSet<String> = arr_val
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let text = entry
                .as_str()
                .or_else(|| entry.get("Name").and_then(Value::as_str))
                .or_else(|| entry.get("name").and_then(Value::as_str))?
                .trim()
                .to_lowercase();
            (!text.is_empty()).then_some(text)
        })
        .collect();
    wanted_lower.iter().all(|w| present.contains(w))
}

fn entry_sort_key(entry: &ChartEntry, enable_pinyin_sort: bool) -> String {
    let (name, sort_name) = match entry {
        ChartEntry::Local(row) => (row.name.as_str(), row.sort_name.as_deref()),
        ChartEntry::Virtual(item) => (item.title.as_str(), None),
    };
    if enable_pinyin_sort {
        emby_core::chinese::pinyin_sort_key(name, sort_name)
    } else {
        sort_name
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(name)
            .to_lowercase()
    }
}

fn entry_matches_prefix_bounds(
    entry: &ChartEntry,
    filters: &ExternalListEvalFilters<'_>,
    enable_pinyin_sort: bool,
) -> bool {
    let (name, sort_name) = match entry {
        ChartEntry::Local(row) => (row.name.as_str(), row.sort_name.as_deref()),
        ChartEntry::Virtual(item) => (item.title.as_str(), None),
    };
    if let Some(prefix) = filters
        .name_starts_with
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let sort_key = entry_sort_key(entry, enable_pinyin_sort);
        let matched = if enable_pinyin_sort && prefix == "#" {
            !sort_key
                .chars()
                .next()
                .is_some_and(|ch| ch.is_ascii_alphabetic())
        } else {
            let prefix_lower = prefix.to_lowercase();
            let direct = name.to_lowercase().starts_with(&prefix_lower)
                || sort_name
                    .map(|s| s.to_lowercase().starts_with(&prefix_lower))
                    .unwrap_or(false);
            if direct {
                true
            } else if enable_pinyin_sort && !emby_core::chinese::contains_hanzi(prefix) {
                let norm = emby_core::chinese::pinyin_sort_key(prefix, None);
                !norm.is_empty() && sort_key.starts_with(&norm)
            } else {
                false
            }
        };
        if !matched {
            return false;
        }
    }
    if let Some(bound) = filters
        .name_starts_with_or_greater
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let sort_key = entry_sort_key(entry, enable_pinyin_sort);
        let norm_bound = if enable_pinyin_sort {
            let key = emby_core::chinese::pinyin_sort_key(bound, None);
            if key.is_empty() {
                bound.to_lowercase()
            } else {
                key
            }
        } else {
            bound.to_lowercase()
        };
        if sort_key < norm_bound {
            return false;
        }
    }
    if let Some(bound) = filters
        .name_less_than
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let sort_key = entry_sort_key(entry, enable_pinyin_sort);
        let norm_bound = if enable_pinyin_sort {
            let key = emby_core::chinese::pinyin_sort_key(bound, None);
            if key.is_empty() {
                bound.to_lowercase()
            } else {
                key
            }
        } else {
            bound.to_lowercase()
        };
        if sort_key >= norm_bound {
            return false;
        }
    }
    true
}

struct StaticFilterContext<'a> {
    filters: &'a ExternalListEvalFilters<'a>,
    search_needle: Option<String>,
    enable_chinese: bool,
    enable_pinyin_sort: bool,
    lowered_genres: Vec<String>,
    lowered_studios: Vec<String>,
    lowered_tags: Vec<String>,
    lowered_exclude_tags: Vec<String>,
}

fn entry_matches_static_filters(entry: &ChartEntry, ctx: &StaticFilterContext<'_>) -> bool {
    let filters = ctx.filters;
    if filters.local_only && matches!(entry, ChartEntry::Virtual(_)) {
        return false;
    }
    let (id, item_type, is_folder, year, rating) = match entry {
        ChartEntry::Local(row) => (
            row.id,
            row.r#type.as_str(),
            row.is_folder,
            row.production_year,
            row.community_rating,
        ),
        ChartEntry::Virtual(item) => {
            let kind = canonical_external_media_type(&item.media_type);
            (
                item.id,
                kind,
                kind == "Series",
                item.production_year,
                item.community_rating,
            )
        }
    };
    if let Some(ref wanted_ids) = filters.ids
        && !wanted_ids.contains(&id)
    {
        return false;
    }
    if filters.exclude_ids.contains(&id) {
        return false;
    }
    if !filters.include_item_types.is_empty()
        && !filters
            .include_item_types
            .iter()
            .any(|allowed| allowed.eq_ignore_ascii_case(item_type))
    {
        return false;
    }
    if filters
        .exclude_item_types
        .iter()
        .any(|excluded| excluded.eq_ignore_ascii_case(item_type))
    {
        return false;
    }
    if filters.is_folder.is_some_and(|wanted| is_folder != wanted) {
        return false;
    }
    if filters
        .years
        .as_deref()
        .is_some_and(|years| !years.is_empty() && !year.is_some_and(|y| years.contains(&y)))
    {
        return false;
    }
    if let Some(min_rating) = filters.min_community_rating
        && !rating.is_some_and(|r| r >= min_rating)
    {
        return false;
    }
    if !ctx.lowered_genres.is_empty() {
        let genres_val = match entry {
            ChartEntry::Local(row) => &row.genres,
            ChartEntry::Virtual(item) => &item.genres,
        };
        if !json_array_contains_any_ci(genres_val, &ctx.lowered_genres) {
            return false;
        }
    }
    if !ctx.lowered_studios.is_empty() {
        match entry {
            ChartEntry::Local(row) => {
                if !json_array_contains_any_ci(&row.studios, &ctx.lowered_studios) {
                    return false;
                }
            }
            ChartEntry::Virtual(_) => return false,
        }
    }
    if !ctx.lowered_tags.is_empty() {
        match entry {
            ChartEntry::Local(row) => {
                if !json_array_contains_all_ci(&row.tags, &ctx.lowered_tags) {
                    return false;
                }
            }
            ChartEntry::Virtual(_) => return false,
        }
    }
    if !ctx.lowered_exclude_tags.is_empty()
        && let ChartEntry::Local(row) = entry
        && json_array_contains_any_ci(&row.tags, &ctx.lowered_exclude_tags)
    {
        return false;
    }
    if !entry_matches_prefix_bounds(entry, filters, ctx.enable_pinyin_sort) {
        return false;
    }
    ctx.search_needle
        .as_deref()
        .is_none_or(|needle| entry_matches_search(entry, needle, ctx.enable_chinese))
}

#[derive(Default, Clone, Copy)]
struct EntryUserState {
    played: bool,
    is_favorite: bool,
    is_resumable: bool,
    play_count: i32,
    last_played_ts: Option<i64>,
}

async fn load_entries_user_state(
    state: &ApiState,
    user_id: Uuid,
    access: &UserAccessContext,
    entries: &[ChartEntry],
) -> AppResult<(HashMap<i64, EntryUserState>, ListUserData)> {
    let mut local_ids: Vec<i64> = Vec::new();
    let mut series_ids: Vec<i64> = Vec::new();
    for entry in entries {
        if let ChartEntry::Local(row) = entry {
            local_ids.push(row.id);
            if row.r#type == "Series" {
                series_ids.push(row.id);
            }
        }
    }
    local_ids.sort_unstable();
    local_ids.dedup();
    series_ids.sort_unstable();
    series_ids.dedup();

    let user_data = if local_ids.is_empty() {
        HashMap::new()
    } else {
        emby_db::repo::playstate::get_for_user_and_ids(&state.db, user_id, &local_ids).await?
    };
    let tv_counts = if series_ids.is_empty() {
        HashMap::new()
    } else {
        emby_db::repo::items::get_tv_folder_counts(
            &state.db,
            &series_ids,
            &[],
            user_id,
            access.visibility_policy(),
        )
        .await?
    };

    let mut out = HashMap::with_capacity(local_ids.len());
    for entry in entries {
        let ChartEntry::Local(row) = entry else {
            continue;
        };
        let ud = user_data.get(&row.id);
        // For Series, derive played state from policy-visible child episodes,
        // matching `push_played_filter` in `emby-db/src/repo/items/query.rs`.
        let played = if row.r#type == "Series" {
            tv_counts
                .get(&row.id)
                .is_some_and(|c| c.series_episode_count > 0 && c.unplayed_item_count == 0)
        } else {
            ud.is_some_and(|d| d.played)
        };
        let is_favorite = ud.is_some_and(|d| d.is_favorite);
        let is_resumable =
            ud.is_some_and(|d| d.playback_position_ticks > 0 && !d.played && !d.hide_from_resume);
        let play_count = ud.map(|d| d.play_count).unwrap_or(0);
        let last_played_ts = ud
            .and_then(|d| d.last_played_date)
            .map(|dt| dt.timestamp_nanos_opt().unwrap_or_default());
        out.insert(
            row.id,
            EntryUserState {
                played,
                is_favorite,
                is_resumable,
                play_count,
                last_played_ts,
            },
        );
    }
    Ok((
        out,
        ListUserData {
            user_data,
            tv_counts,
        },
    ))
}

fn filter_entries_by_user_state(
    filters: &ExternalListEvalFilters<'_>,
    user_states: &HashMap<i64, EntryUserState>,
    entries: &mut Vec<ChartEntry>,
) {
    if filters.is_played.is_none()
        && filters.is_favorite.is_none()
        && filters.is_resumable.is_none()
    {
        return;
    }
    entries.retain(|entry| {
        let st = match entry {
            ChartEntry::Local(row) => user_states.get(&row.id).copied().unwrap_or_default(),
            ChartEntry::Virtual(_) => EntryUserState::default(),
        };
        filters.is_played.is_none_or(|wanted| st.played == wanted)
            && filters
                .is_favorite
                .is_none_or(|wanted| st.is_favorite == wanted)
            && filters
                .is_resumable
                .is_none_or(|wanted| st.is_resumable == wanted)
    });
}

fn cmp_opt_nulls_last<T: Ord>(a: Option<T>, b: Option<T>, descending: bool) -> std::cmp::Ordering {
    match (a, b) {
        (Some(x), Some(y)) => {
            if descending {
                y.cmp(&x)
            } else {
                x.cmp(&y)
            }
        }
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    }
}

fn cmp_opt_f32_nulls_last(a: Option<f32>, b: Option<f32>, descending: bool) -> std::cmp::Ordering {
    match (a.filter(|v| v.is_finite()), b.filter(|v| v.is_finite())) {
        (Some(x), Some(y)) => {
            let ord = x.total_cmp(&y);
            if descending { ord.reverse() } else { ord }
        }
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    }
}

struct IndexedChartEntry {
    orig_idx: usize,
    sort_key: String,
    rand_key: u64,
    entry: ChartEntry,
}

fn entry_premiere_ts(entry: &ChartEntry) -> Option<i64> {
    match entry {
        ChartEntry::Local(r) => r.premiere_date.map(|d| d.timestamp()),
        ChartEntry::Virtual(v) => v
            .production_year
            .and_then(|y| chrono::NaiveDate::from_ymd_opt(y, 1, 1))
            .and_then(|d| d.and_hms_opt(0, 0, 0))
            .map(|dt| dt.and_utc().timestamp()),
    }
}

fn entry_user_state<'a>(
    entry: &ChartEntry,
    user_states: &'a HashMap<i64, EntryUserState>,
) -> Option<&'a EntryUserState> {
    match entry {
        ChartEntry::Local(r) => user_states.get(&r.id),
        ChartEntry::Virtual(_) => None,
    }
}

fn apply_direction(ord: std::cmp::Ordering, desc: bool) -> std::cmp::Ordering {
    if desc { ord.reverse() } else { ord }
}

fn compare_chart_entry_sort_key(
    key: emby_db::repo::items::SortKey,
    desc: bool,
    a: &IndexedChartEntry,
    b: &IndexedChartEntry,
    user_states: &HashMap<i64, EntryUserState>,
) -> std::cmp::Ordering {
    use emby_db::repo::items::SortKey;

    match key {
        SortKey::SortName | SortKey::SeriesSortName | SortKey::SeriesPresentation => {
            apply_direction(a.sort_key.cmp(&b.sort_key), desc)
        }
        SortKey::Name => {
            let name = |entry: &ChartEntry| match entry {
                ChartEntry::Local(r) => r.name.to_lowercase(),
                ChartEntry::Virtual(v) => v.title.to_lowercase(),
            };
            apply_direction(name(&a.entry).cmp(&name(&b.entry)), desc)
        }
        SortKey::ProductionYear => {
            let year = |entry: &ChartEntry| match entry {
                ChartEntry::Local(r) => r.production_year,
                ChartEntry::Virtual(v) => v.production_year,
            };
            cmp_opt_nulls_last(year(&a.entry), year(&b.entry), desc)
        }
        SortKey::CommunityRating | SortKey::CriticRating => {
            let rating = |entry: &ChartEntry| match entry {
                ChartEntry::Local(r) => r.community_rating,
                ChartEntry::Virtual(v) => v.community_rating,
            };
            cmp_opt_f32_nulls_last(rating(&a.entry), rating(&b.entry), desc)
        }
        SortKey::PremiereDate => cmp_opt_nulls_last(
            entry_premiere_ts(&a.entry),
            entry_premiere_ts(&b.entry),
            desc,
        ),
        SortKey::DateCreated | SortKey::DateLastContentAdded => {
            let created = |entry: &ChartEntry| match entry {
                ChartEntry::Local(r) => r.date_created.timestamp_nanos_opt(),
                ChartEntry::Virtual(v) => v.updated_at.timestamp_nanos_opt(),
            };
            cmp_opt_nulls_last(created(&a.entry), created(&b.entry), desc)
        }
        SortKey::DateModified => {
            let modified = |entry: &ChartEntry| match entry {
                ChartEntry::Local(r) => r.date_modified.and_then(|d| d.timestamp_nanos_opt()),
                ChartEntry::Virtual(v) => v.updated_at.timestamp_nanos_opt(),
            };
            cmp_opt_nulls_last(modified(&a.entry), modified(&b.entry), desc)
        }
        SortKey::Runtime => {
            let runtime = |entry: &ChartEntry| match entry {
                ChartEntry::Local(r) => r.media_source_run_time_ticks.or(r.run_time_ticks),
                ChartEntry::Virtual(_) => None,
            };
            cmp_opt_nulls_last(runtime(&a.entry), runtime(&b.entry), desc)
        }
        SortKey::OfficialRating => {
            let rating = |entry: &ChartEntry| match entry {
                ChartEntry::Local(r) => Some(emby_db::repo::items::parental_rating_value(
                    r.official_rating.as_deref(),
                )),
                ChartEntry::Virtual(_) => None,
            };
            cmp_opt_nulls_last(rating(&a.entry), rating(&b.entry), desc)
        }
        SortKey::IsFolder => {
            let folder = |entry: &ChartEntry| match entry {
                ChartEntry::Local(r) => r.is_folder,
                ChartEntry::Virtual(v) => canonical_external_media_type(&v.media_type) == "Series",
            };
            apply_direction(folder(&a.entry).cmp(&folder(&b.entry)), desc)
        }
        SortKey::IndexNumber => {
            let idx = |entry: &ChartEntry| match entry {
                ChartEntry::Local(r) => r.index_number,
                ChartEntry::Virtual(v) => Some(v.position),
            };
            cmp_opt_nulls_last(idx(&a.entry), idx(&b.entry), desc)
        }
        SortKey::ParentIndexNumber => {
            let pidx = |entry: &ChartEntry| match entry {
                ChartEntry::Local(r) => r.parent_index_number,
                ChartEntry::Virtual(_) => None,
            };
            cmp_opt_nulls_last(pidx(&a.entry), pidx(&b.entry), desc)
        }
        SortKey::DatePlayed => cmp_opt_nulls_last(
            entry_user_state(&a.entry, user_states).and_then(|s| s.last_played_ts),
            entry_user_state(&b.entry, user_states).and_then(|s| s.last_played_ts),
            desc,
        ),
        SortKey::PlayCount => {
            let ca = entry_user_state(&a.entry, user_states).map_or(0, |s| s.play_count);
            let cb = entry_user_state(&b.entry, user_states).map_or(0, |s| s.play_count);
            apply_direction(ca.cmp(&cb), desc)
        }
        SortKey::IsPlayed => {
            let pa = entry_user_state(&a.entry, user_states).is_some_and(|s| s.played);
            let pb = entry_user_state(&b.entry, user_states).is_some_and(|s| s.played);
            apply_direction(pa.cmp(&pb), desc)
        }
        SortKey::IsFavoriteOrLiked => {
            let fa = entry_user_state(&a.entry, user_states).is_some_and(|s| s.is_favorite);
            let fb = entry_user_state(&b.entry, user_states).is_some_and(|s| s.is_favorite);
            apply_direction(fa.cmp(&fb), desc)
        }
        SortKey::Random => a.rand_key.cmp(&b.rand_key),
    }
}

fn sort_chart_entries(
    entries: &mut Vec<ChartEntry>,
    sort_spec: &emby_db::repo::items::SortSpec,
    user_states: &HashMap<i64, EntryUserState>,
    enable_pinyin_sort: bool,
) {
    let mut indexed: Vec<IndexedChartEntry> = entries
        .drain(..)
        .enumerate()
        .map(|(orig_idx, entry)| {
            let sort_key = entry_sort_key(&entry, enable_pinyin_sort);
            let rand_key = if sort_spec.has_random() {
                let id = match &entry {
                    ChartEntry::Local(r) => r.id,
                    ChartEntry::Virtual(v) => v.id,
                };
                // Mix per-request timestamp nanos + id for non-trivial shuffle without external RNG dep
                let nanos = chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default() as u64;
                (id as u64)
                    .wrapping_mul(0x9E37_79B9_7F4A_7C15)
                    .wrapping_add(nanos ^ (orig_idx as u64).wrapping_mul(0xBF58_476D_1CE4_E5B9))
            } else {
                0
            };
            IndexedChartEntry {
                orig_idx,
                sort_key,
                rand_key,
                entry,
            }
        })
        .collect();

    indexed.sort_by(|a, b| {
        for clause in &sort_spec.clauses {
            let ord = compare_chart_entry_sort_key(
                clause.key,
                clause.direction.is_descending(),
                a,
                b,
                user_states,
            );
            if ord != std::cmp::Ordering::Equal {
                return ord;
            }
        }
        a.orig_idx.cmp(&b.orig_idx)
    });

    entries.extend(indexed.into_iter().map(|item| item.entry));
}

pub(crate) async fn evaluate_external_list_page(
    state: &ApiState,
    list: &ExternalListRow,
    access: &UserAccessContext,
    user_id: Uuid,
    filters: &ExternalListEvalFilters<'_>,
    options: ItemListOptions<'_>,
    visible_physical_ids: &[i64],
) -> AppResult<(Vec<Value>, i32)> {
    let mut entries = assemble_chart_entries(state, list, access, visible_physical_ids).await?;
    if entries.is_empty() {
        return Ok((Vec::new(), 0));
    }

    let search_needle = filters
        .search_term
        .map(str::trim)
        .filter(|term| !term.is_empty())
        .map(str::to_lowercase);
    let has_explicit_sort = filters.sort_by.is_some_and(|s| !s.trim().is_empty());
    let needs_flags = search_needle.is_some()
        || has_explicit_sort
        || filters.name_starts_with.is_some()
        || filters.name_starts_with_or_greater.is_some()
        || filters.name_less_than.is_some();
    let (enable_chinese, enable_pinyin_sort) = if needs_flags {
        let flags = state.search_sort_flags().await;
        (flags.enable_chinese_search, flags.enable_pinyin_sort)
    } else {
        (false, false)
    };

    let lowered_genres: Vec<String> = filters
        .genres
        .iter()
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    let lowered_studios: Vec<String> = filters
        .studios
        .iter()
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    let lowered_tags: Vec<String> = filters
        .tags
        .iter()
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    let lowered_exclude_tags: Vec<String> = filters
        .exclude_tags
        .iter()
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .collect();

    let filter_ctx = StaticFilterContext {
        filters,
        search_needle,
        enable_chinese,
        enable_pinyin_sort,
        lowered_genres,
        lowered_studios,
        lowered_tags,
        lowered_exclude_tags,
    };
    entries.retain(|entry| entry_matches_static_filters(entry, &filter_ctx));

    let explicit_sort_spec = has_explicit_sort
        .then(|| emby_db::repo::items::SortSpec::parse(filters.sort_by, filters.sort_order));
    let needs_user_state = filters.is_played.is_some()
        || filters.is_favorite.is_some()
        || filters.is_resumable.is_some()
        || explicit_sort_spec
            .as_ref()
            .is_some_and(|spec| spec.needs_user_data());
    let (user_states, preloaded) = if needs_user_state {
        let (states, data) = load_entries_user_state(state, user_id, access, &entries).await?;
        (states, Some(data))
    } else {
        (HashMap::new(), None)
    };
    filter_entries_by_user_state(filters, &user_states, &mut entries);

    if let Some(ref sort_spec) = explicit_sort_spec {
        sort_chart_entries(&mut entries, sort_spec, &user_states, enable_pinyin_sort);
    }

    let total = i32::try_from(entries.len()).unwrap_or(i32::MAX);
    let start = filters.start_index.max(0) as usize;
    let take = filters
        .limit
        .map(|limit| limit.max(0) as usize)
        .unwrap_or_else(|| entries.len().saturating_sub(start));
    let page_entries: Vec<ChartEntry> = entries.into_iter().skip(start).take(take).collect();
    if page_entries.is_empty() {
        return Ok((Vec::new(), total));
    }

    let items = project_chart_page(
        state,
        user_id,
        access,
        preloaded.as_ref(),
        page_entries,
        options,
    )
    .await?;
    Ok((items, total))
}
