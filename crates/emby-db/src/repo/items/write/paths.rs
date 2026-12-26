use super::*;

/// Result of an in-place same-library path migration for a renamed file or directory.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RenamedPathOutcome {
    pub migrated_count: usize,
    pub affected_ids: Vec<i64>,
    pub conflicted: bool,
}

fn rewrite_media_sources_path(sources: &mut JsonValue, old_path: &str, new_path: &str) {
    if let Some(arr) = sources.as_array_mut() {
        for source in arr.iter_mut().filter_map(JsonValue::as_object_mut) {
            if source
                .get("Path")
                .and_then(JsonValue::as_str)
                .is_some_and(|p| p == old_path)
            {
                source.insert("Path".into(), JsonValue::String(new_path.to_string()));
            }
        }
    }
}

pub(crate) fn rewrite_directory_child_path(
    current: &str,
    old_dir: &str,
    new_dir: &str,
) -> Option<String> {
    let old_trimmed = old_dir.trim_end_matches('/');
    let new_trimmed = new_dir.trim_end_matches('/');
    if current == old_trimmed || current == old_dir {
        return Some(new_trimmed.to_string());
    }
    let old_prefix = if old_trimmed.is_empty() {
        "/".to_string()
    } else {
        format!("{old_trimmed}/")
    };
    let suffix = current.strip_prefix(&old_prefix)?;
    if new_trimmed.is_empty() {
        Some(format!("/{suffix}"))
    } else {
        Some(format!("{new_trimmed}/{suffix}"))
    }
}

/// Update a single renamed media file's `path` in-place within `library_id` so
/// its version ID, `user_item_data`, playlist/collection links, and metadata are
/// preserved across file renames and same-library moves.
pub async fn migrate_renamed_file_path(
    pool: &PgPool,
    library_id: i64,
    old_path: &str,
    new_path: &str,
) -> AppResult<RenamedPathOutcome> {
    if old_path == new_path {
        return Ok(RenamedPathOutcome::default());
    }
    let mut tx = pool.begin().await?;
    let existing: Option<(i64, JsonValue, Option<String>, Option<String>)> = sqlx::query_as(
        r#"SELECT id, media_sources, container, strm_target
           FROM media_versions
           WHERE library_id = $1 AND path = $2
           FOR UPDATE"#,
    )
    .bind(library_id)
    .bind(old_path)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((id, mut media_sources, container, strm_target)) = existing else {
        tx.commit().await?;
        return Ok(RenamedPathOutcome::default());
    };

    let target_exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM media_versions WHERE library_id = $1 AND path = $2 AND id <> $3)",
    )
    .bind(library_id)
    .bind(new_path)
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    if target_exists {
        tx.rollback().await?;
        return Ok(RenamedPathOutcome {
            conflicted: true,
            ..Default::default()
        });
    }

    rewrite_media_sources_path(&mut media_sources, old_path, new_path);
    let next_container = if strm_target.is_some() {
        container
    } else {
        std::path::Path::new(new_path)
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase)
            .or(container)
    };

    sqlx::query(
        r#"UPDATE media_versions
           SET path = $2,
               media_sources = $3,
               container = $4,
               date_modified = NOW()
           WHERE id = $1"#,
    )
    .bind(id)
    .bind(new_path)
    .bind(&media_sources)
    .bind(&next_container)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;
    Ok(RenamedPathOutcome {
        migrated_count: 1,
        affected_ids: vec![id],
        conflicted: false,
    })
}

/// Batch-update `path` for all rows in `library_id` at or beneath `old_dir` to
/// their corresponding paths under `new_dir` inside one transaction, preserving
/// all version IDs, watch progress, favorites, playlists, and collections.
pub async fn migrate_renamed_directory_paths(
    pool: &PgPool,
    library_id: i64,
    old_dir: &str,
    new_dir: &str,
) -> AppResult<RenamedPathOutcome> {
    let old_trimmed = old_dir.trim_end_matches('/');
    let new_trimmed = new_dir.trim_end_matches('/');
    if old_trimmed.is_empty() || new_trimmed.is_empty() || old_trimmed == new_trimmed {
        return Ok(RenamedPathOutcome::default());
    }
    let pattern = super::super::lookup::directory_like_pattern(old_trimmed);

    let mut tx = pool.begin().await?;
    let rows: Vec<(i64, Option<String>, JsonValue, Option<String>)> = sqlx::query_as(
        r#"SELECT id, path, media_sources, source_group
           FROM media_versions
           WHERE library_id = $1
             AND (
                 (path IS NOT NULL AND (path = $2 OR path LIKE $3 ESCAPE '\'))
                 OR (source_group IS NOT NULL AND (source_group = $2 OR source_group LIKE $3 ESCAPE '\'))
             )
           ORDER BY id
           FOR UPDATE"#,
    )
    .bind(library_id)
    .bind(old_trimmed)
    .bind(&pattern)
    .fetch_all(&mut *tx)
    .await?;

    if rows.is_empty() {
        tx.commit().await?;
        return Ok(RenamedPathOutcome::default());
    }

    let mut planned: Vec<(i64, String, String, JsonValue, Option<String>)> =
        Vec::with_capacity(rows.len());
    let mut group_only_updates: Vec<(i64, String)> = Vec::new();
    let mut moving_ids: Vec<i64> = Vec::with_capacity(rows.len());
    let mut new_paths_set: std::collections::HashSet<String> =
        std::collections::HashSet::with_capacity(rows.len());
    let mut old_paths_set: std::collections::HashSet<String> =
        std::collections::HashSet::with_capacity(rows.len());

    for (id, maybe_old_path, mut media_sources, old_source_group) in rows {
        let rewritten_group = old_source_group
            .as_deref()
            .and_then(|sg| rewrite_directory_child_path(sg, old_trimmed, new_trimmed));
        let next_source_group = rewritten_group.clone().or(old_source_group);

        if let Some(old_path) = maybe_old_path
            && let Some(new_path) =
                rewrite_directory_child_path(&old_path, old_trimmed, new_trimmed)
        {
            if !new_paths_set.insert(new_path.clone()) {
                tx.rollback().await?;
                return Ok(RenamedPathOutcome {
                    conflicted: true,
                    ..Default::default()
                });
            }
            old_paths_set.insert(old_path.clone());
            moving_ids.push(id);
            rewrite_media_sources_path(&mut media_sources, &old_path, &new_path);
            planned.push((id, old_path, new_path, media_sources, next_source_group));
        } else if let Some(new_sg) = rewritten_group {
            group_only_updates.push((id, new_sg));
        }
    }

    if planned.is_empty() && group_only_updates.is_empty() {
        tx.commit().await?;
        return Ok(RenamedPathOutcome::default());
    }

    if !planned.is_empty() {
        let new_paths_vec: Vec<String> =
            planned.iter().map(|(_, _, np, _, _)| np.clone()).collect();
        let external_conflict: bool = sqlx::query_scalar(
            r#"SELECT EXISTS(
                   SELECT 1 FROM media_versions
                   WHERE library_id = $1
                     AND path = ANY($2)
                     AND NOT (id = ANY($3))
               )"#,
        )
        .bind(library_id)
        .bind(&new_paths_vec)
        .bind(&moving_ids)
        .fetch_one(&mut *tx)
        .await?;
        if external_conflict {
            tx.rollback().await?;
            return Ok(RenamedPathOutcome {
                conflicted: true,
                ..Default::default()
            });
        }

        // If any target path overlaps an old path within the same moving batch,
        // stage through a unique sentinel prefix first to avoid transient unique-index conflicts.
        let has_internal_overlap = planned
            .iter()
            .any(|(_, _, np, _, _)| old_paths_set.contains(np));
        if has_internal_overlap {
            let stage_prefix = format!("\0rename:{}:", Uuid::new_v4());
            for (id, _, new_path, _, _) in &planned {
                let staged = format!("{stage_prefix}{new_path}");
                sqlx::query("UPDATE media_versions SET path = $2 WHERE id = $1")
                    .bind(id)
                    .bind(&staged)
                    .execute(&mut *tx)
                    .await?;
            }
        }
    }

    let mut affected_ids = Vec::with_capacity(planned.len());
    for (id, _, new_path, media_sources, next_source_group) in &planned {
        sqlx::query(
            r#"UPDATE media_versions
                  SET path = $2,
                      media_sources = $3,
                      source_group = $4,
                      date_modified = NOW()
                WHERE id = $1"#,
        )
        .bind(id)
        .bind(new_path)
        .bind(media_sources)
        .bind(next_source_group)
        .execute(&mut *tx)
        .await?;
        affected_ids.push(*id);
    }

    for (id, new_sg) in &group_only_updates {
        sqlx::query(
            "UPDATE media_versions SET source_group = $2, date_modified = NOW() WHERE id = $1",
        )
        .bind(id)
        .bind(new_sg)
        .execute(&mut *tx)
        .await?;
    }

    // Tier 2b (strictly after Tier 2a `media_versions` row locks): keep
    // `media_presentations.source_group` aligned with the renamed directory prefix.
    let presentation_rows: Vec<(i64, String)> = sqlx::query_as(
        r#"SELECT id, source_group
           FROM media_presentations
           WHERE library_id = $1
             AND source_group IS NOT NULL
             AND (source_group = $2 OR source_group LIKE $3 ESCAPE '\')
           ORDER BY id
           FOR UPDATE"#,
    )
    .bind(library_id)
    .bind(old_trimmed)
    .bind(&pattern)
    .fetch_all(&mut *tx)
    .await?;
    for (presentation_id, old_sg) in presentation_rows {
        if let Some(new_sg) = rewrite_directory_child_path(&old_sg, old_trimmed, new_trimmed) {
            sqlx::query(
                "UPDATE media_presentations SET source_group = $2, date_modified = NOW() WHERE id = $1",
            )
            .bind(presentation_id)
            .bind(&new_sg)
            .execute(&mut *tx)
            .await?;
        }
    }

    tx.commit().await?;
    Ok(RenamedPathOutcome {
        migrated_count: planned.len(),
        affected_ids,
        conflicted: false,
    })
}

/// Update the stored path on a version row (e.g. binding a synthetic Series or
/// Season container to its canonical library folder path).
pub async fn update_version_path(pool: &PgPool, id: i64, path: &str) -> AppResult<()> {
    sqlx::query(
        "UPDATE media_versions SET path = $2, date_modified = NOW() WHERE id = $1 AND path IS DISTINCT FROM $2",
    )
    .bind(id)
    .bind(path)
    .execute(pool)
    .await?;
    Ok(())
}
