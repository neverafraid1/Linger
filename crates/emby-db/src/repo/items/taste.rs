//! User taste profile extraction for dynamic virtual smart libraries.

use std::collections::{HashMap, HashSet};

use emby_core::error::AppResult;
use serde_json::Value as JsonValue;
use sqlx::{FromRow, PgPool};
use uuid::Uuid;

const MAX_SEED_ROWS: i64 = 200;
const TOP_GENRES_LIMIT: usize = 12;
const TOP_STUDIOS_LIMIT: usize = 8;
const TOP_TAGS_LIMIT: usize = 8;
const MAX_GENRE_WEIGHT: f32 = 10.0;
const MAX_STUDIO_WEIGHT: f32 = 5.0;
const MAX_TAG_WEIGHT: f32 = 5.0;

#[derive(Debug, Default, Clone, PartialEq)]
pub struct UserTasteProfile {
    pub top_genres: Vec<(String, f32)>,
    pub top_studios: Vec<(String, f32)>,
    pub top_tags: Vec<(String, f32)>,
    pub seed_count: usize,
}

#[derive(Debug, FromRow)]
struct TasteSeedRow {
    entity_id: i64,
    genres: JsonValue,
    studios: JsonValue,
    tags: JsonValue,
    is_favorite: bool,
    play_count: i32,
}

struct MergedSeed {
    weight: f32,
    genres: JsonValue,
    studios: JsonValue,
    tags: JsonValue,
}

fn seed_weight(is_favorite: bool, play_count: i32) -> f32 {
    let base = if is_favorite { 3.0 } else { 2.0 };
    base + (play_count.clamp(1, 4) - 1) as f32 * 0.5
}

fn extract_normalized_terms(value: &JsonValue) -> HashSet<String> {
    let Some(items) = value.as_array() else {
        return HashSet::new();
    };
    let mut terms = HashSet::new();
    for item in items {
        let raw = match item {
            JsonValue::String(text) => Some(text.as_str()),
            JsonValue::Object(map) => map
                .get("Name")
                .or_else(|| map.get("name"))
                .and_then(JsonValue::as_str),
            _ => None,
        };
        if let Some(trimmed) = raw.map(str::trim).filter(|text| !text.is_empty()) {
            terms.insert(trimmed.to_lowercase());
        }
    }
    terms
}

fn accumulate_terms(target: &mut HashMap<String, f32>, value: &JsonValue, weight: f32) {
    for term in extract_normalized_terms(value) {
        *target.entry(term).or_insert(0.0) += weight;
    }
}

fn top_normalized(
    counts: HashMap<String, f32>,
    limit: usize,
    max_scale: f32,
) -> Vec<(String, f32)> {
    let mut entries: Vec<(String, f32)> = counts
        .into_iter()
        .filter(|(_, weight)| weight.is_finite() && *weight > 0.0)
        .collect();
    entries.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    entries.truncate(limit);
    let Some(max_weight) = entries
        .first()
        .map(|(_, weight)| *weight)
        .filter(|weight| *weight > 0.0)
    else {
        return Vec::new();
    };
    for (_, weight) in &mut entries {
        *weight = (*weight / max_weight) * max_scale;
    }
    entries
}

fn build_taste_profile(
    direct: Vec<TasteSeedRow>,
    rolled_up: Vec<TasteSeedRow>,
) -> UserTasteProfile {
    let mut merged: HashMap<i64, MergedSeed> = HashMap::new();
    for row in direct.into_iter().chain(rolled_up) {
        let weight = seed_weight(row.is_favorite, row.play_count);
        merged
            .entry(row.entity_id)
            .and_modify(|existing| {
                if weight > existing.weight {
                    existing.weight = weight;
                }
            })
            .or_insert(MergedSeed {
                weight,
                genres: row.genres,
                studios: row.studios,
                tags: row.tags,
            });
    }

    if merged.is_empty() {
        return UserTasteProfile::default();
    }

    let mut genre_weights = HashMap::new();
    let mut studio_weights = HashMap::new();
    let mut tag_weights = HashMap::new();

    for seed in merged.values() {
        accumulate_terms(&mut genre_weights, &seed.genres, seed.weight);
        accumulate_terms(&mut studio_weights, &seed.studios, seed.weight);
        accumulate_terms(&mut tag_weights, &seed.tags, seed.weight);
    }

    UserTasteProfile {
        top_genres: top_normalized(genre_weights, TOP_GENRES_LIMIT, MAX_GENRE_WEIGHT),
        top_studios: top_normalized(studio_weights, TOP_STUDIOS_LIMIT, MAX_STUDIO_WEIGHT),
        top_tags: top_normalized(tag_weights, TOP_TAGS_LIMIT, MAX_TAG_WEIGHT),
        seed_count: merged.len(),
    }
}

/// Build a per-user taste profile from recently played or favorited Movies,
/// Series, and Episodes (rolled up to their parent Series) within
/// `allowed_library_ids`.
pub async fn load_user_taste_profile(
    pool: &PgPool,
    user_id: Uuid,
    seed_days: i32,
    allowed_library_ids: &[i64],
) -> AppResult<UserTasteProfile> {
    if allowed_library_ids.is_empty() {
        return Ok(UserTasteProfile::default());
    }
    let clamped_days = seed_days.clamp(1, 365);

    let direct_rows = sqlx::query_as::<_, TasteSeedRow>(
        r#"SELECT
               me.id AS entity_id,
               me.genres,
               me.studios,
               me.tags,
               uid.is_favorite,
               uid.play_count
           FROM user_item_data uid
           JOIN media_entities me
             ON me.user_data_key = uid.data_key
           WHERE uid.user_id = $1
             AND me.library_id = ANY($3)
             AND me.type IN ('Movie', 'Series')
             AND me.user_data_key <> ''
             AND (
                 uid.is_favorite = TRUE
                 OR (
                     uid.played = TRUE
                     AND COALESCE(uid.last_played_date, uid.playback_position_updated_at)
                         >= NOW() - make_interval(days => $2)
                 )
             )
           ORDER BY uid.is_favorite DESC,
                    COALESCE(uid.last_played_date, uid.playback_position_updated_at) DESC NULLS LAST,
                    me.id DESC
           LIMIT $4"#,
    )
    .bind(user_id)
    .bind(clamped_days)
    .bind(allowed_library_ids)
    .bind(MAX_SEED_ROWS)
    .fetch_all(pool)
    .await?;

    let episode_series_rows = sqlx::query_as::<_, TasteSeedRow>(
        r#"SELECT
               s.id AS entity_id,
               s.genres,
               s.studios,
               s.tags,
               BOOL_OR(uid.is_favorite) AS is_favorite,
               GREATEST(COUNT(*)::INTEGER, COALESCE(MAX(uid.play_count), 1)) AS play_count
           FROM user_item_data uid
           JOIN media_entities ep
             ON ep.user_data_key = uid.data_key
           JOIN media_versions sv
             ON sv.id = ep.series_id
           JOIN media_entities s
             ON s.id = sv.entity_id
           WHERE uid.user_id = $1
             AND ep.library_id = ANY($3)
             AND s.library_id = ANY($3)
             AND ep.type = 'Episode'
             AND ep.series_id IS NOT NULL
             AND s.type = 'Series'
             AND ep.user_data_key <> ''
             AND (
                 uid.is_favorite = TRUE
                 OR (
                     uid.played = TRUE
                     AND COALESCE(uid.last_played_date, uid.playback_position_updated_at)
                         >= NOW() - make_interval(days => $2)
                 )
             )
           GROUP BY s.id
           ORDER BY BOOL_OR(uid.is_favorite) DESC,
                    MAX(COALESCE(uid.last_played_date, uid.playback_position_updated_at)) DESC NULLS LAST,
                    s.id DESC
           LIMIT $4"#,
    )
    .bind(user_id)
    .bind(clamped_days)
    .bind(allowed_library_ids)
    .bind(MAX_SEED_ROWS)
    .fetch_all(pool)
    .await?;

    Ok(build_taste_profile(direct_rows, episode_series_rows))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn deduplicates_entities_taking_max_weight_and_normalizes_top_buckets() {
        let direct = vec![
            TasteSeedRow {
                entity_id: 1,
                genres: json!(["Sci-Fi", " sci-fi ", "Thriller"]),
                studios: json!([{"Name": "A24"}, "Warner Bros"]),
                tags: json!(["Mind-Bending", "IMAX"]),
                is_favorite: false,
                play_count: 1, // weight = 2.0
            },
            TasteSeedRow {
                entity_id: 2,
                genres: json!(["Sci-Fi"]),
                studios: json!([{"name": "a24"}]),
                tags: json!(["IMAX"]),
                is_favorite: true,
                play_count: 4, // weight = 4.5
            },
        ];
        // Same series entity_id=1 rolled up from episodes with higher weight (3.5 > 2.0)
        let rolled_up = vec![TasteSeedRow {
            entity_id: 1,
            genres: json!(["Sci-Fi", "Thriller"]),
            studios: json!([{"Name": "A24"}, "Warner Bros"]),
            tags: json!(["Mind-Bending", "IMAX"]),
            is_favorite: false,
            play_count: 6, // clamped to 4 -> weight = 3.5
        }];

        let profile = build_taste_profile(direct, rolled_up);
        assert_eq!(profile.seed_count, 2);

        // sci-fi: 3.5 + 4.5 = 8.0 -> scaled to 10.0
        // thriller: 3.5 -> scaled to (3.5 / 8.0) * 10.0 = 4.375
        assert_eq!(profile.top_genres[0].0, "sci-fi");
        assert!((profile.top_genres[0].1 - 10.0).abs() < 1e-5);
        assert_eq!(profile.top_genres[1].0, "thriller");
        assert!((profile.top_genres[1].1 - 4.375).abs() < 1e-5);

        // a24: 8.0 -> 5.0, warner bros: 3.5 -> 2.1875
        assert_eq!(profile.top_studios[0].0, "a24");
        assert!((profile.top_studios[0].1 - 5.0).abs() < 1e-5);
        assert_eq!(profile.top_studios[1].0, "warner bros");
        assert!((profile.top_studios[1].1 - 2.1875).abs() < 1e-5);

        // imax: 8.0 -> 5.0, mind-bending: 3.5 -> 2.1875
        assert_eq!(profile.top_tags[0].0, "imax");
        assert!((profile.top_tags[0].1 - 5.0).abs() < 1e-5);
        assert_eq!(profile.top_tags[1].0, "mind-bending");
        assert!((profile.top_tags[1].1 - 2.1875).abs() < 1e-5);
    }

    #[test]
    fn truncates_taxonomy_buckets_to_limits() {
        let genres: Vec<String> = (0..20).map(|i| format!("genre-{i:02}")).collect();
        let studios: Vec<String> = (0..15).map(|i| format!("studio-{i:02}")).collect();
        let tags: Vec<String> = (0..15).map(|i| format!("tag-{i:02}")).collect();
        let profile = build_taste_profile(
            vec![TasteSeedRow {
                entity_id: 99,
                genres: json!(genres),
                studios: json!(studios),
                tags: json!(tags),
                is_favorite: true,
                play_count: 1,
            }],
            vec![],
        );
        assert_eq!(profile.seed_count, 1);
        assert_eq!(profile.top_genres.len(), TOP_GENRES_LIMIT);
        assert_eq!(profile.top_studios.len(), TOP_STUDIOS_LIMIT);
        assert_eq!(profile.top_tags.len(), TOP_TAGS_LIMIT);
    }

    #[test]
    fn empty_seeds_produce_empty_profile() {
        assert_eq!(
            build_taste_profile(vec![], vec![]),
            UserTasteProfile::default()
        );
    }
}
