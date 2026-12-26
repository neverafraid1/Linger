use super::*;

#[derive(Debug, Default)]
pub struct DeletedMediaCleanup {
    pub media_paths: Vec<String>,
    pub version_ids: Vec<i64>,
    pub entity_ids: Vec<i64>,
    pub image_paths: Vec<String>,
}

pub async fn delete(pool: &PgPool, id: i64) -> AppResult<DeletedMediaCleanup> {
    delete_many(pool, &[id]).await
}

/// Remove a scanner reconciliation batch in one transaction.  Versions can
/// share an entity or a presentation, so cleanup remains conditional on there
/// being no surviving version.  Keeping all three deletion stages in the same
/// transaction avoids both per-file commits and transient orphan rows.
pub async fn delete_many(pool: &PgPool, ids: &[i64]) -> AppResult<DeletedMediaCleanup> {
    delete_candidates(pool, ids, None).await
}

/// Only reconcile paths that still match the scanner's snapshot after locking.
/// A rename or a disappearing version is a successful no-op for that candidate.
pub async fn delete_many_matching_paths(
    pool: &PgPool,
    candidates: &[(i64, String)],
) -> AppResult<DeletedMediaCleanup> {
    let ids: Vec<_> = candidates.iter().map(|(id, _)| *id).collect();
    let paths = candidates
        .iter()
        .map(|(id, path)| (*id, path.as_str()))
        .collect();
    delete_candidates(pool, &ids, Some(&paths)).await
}

async fn delete_candidates(
    pool: &PgPool,
    ids: &[i64],
    paths: Option<&HashSet<(i64, &str)>>,
) -> AppResult<DeletedMediaCleanup> {
    if ids.is_empty() {
        return Ok(DeletedMediaCleanup::default());
    }
    loop {
        let mut tx = pool.begin().await?;
        let deletion = lock_deletion_versions(&mut tx, ids, paths, &[]).await?;
        if !deletion.lock_parents(&mut tx, None, Vec::new()).await? {
            tx.rollback().await?;
            continue;
        }
        let cleanup = deletion.execute(&mut tx).await?;
        tx.commit().await?;
        return Ok(cleanup);
    }
}

#[derive(Default)]
pub(super) struct LockedDeletion {
    versions: Vec<LockedVersion>,
    pub(super) targets: Vec<(i64, i64)>,
}

pub(super) async fn lock_deletion_versions(
    tx: &mut Transaction<'_, Postgres>,
    ids: &[i64],
    paths: Option<&HashSet<(i64, &str)>>,
    parent_ids: &[i64],
) -> AppResult<LockedDeletion> {
    let rows = lock_version_families(tx, ids, parent_ids).await?;
    let requested: HashSet<_> = ids.iter().copied().collect();
    let targets: Vec<_> = rows
        .iter()
        .filter(|v| requested.contains(&v.id))
        .filter(|v| {
            paths.is_none_or(|paths| {
                v.path
                    .as_deref()
                    .is_some_and(|p| paths.contains(&(v.id, p)))
            })
        })
        .map(|v| (v.id, v.entity_id))
        .collect();
    let affected: HashSet<_> = targets.iter().map(|&(_, entity)| entity).collect();
    let versions = rows
        .into_iter()
        .filter(|v| affected.contains(&v.entity_id))
        .collect();
    Ok(LockedDeletion { versions, targets })
}

impl LockedDeletion {
    pub(super) async fn lock_parents(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        destination: Option<i64>,
        mut entities: Vec<i64>,
    ) -> AppResult<bool> {
        let presentations: Vec<_> = self
            .versions
            .iter()
            .map(|v| v.presentation_id)
            .chain(destination)
            .collect();
        lock_presentations_ordered(tx, &presentations).await?;
        let affected: Vec<_> = self.targets.iter().map(|t| t.1).collect();
        entities.extend_from_slice(&affected);
        lock_entities_ordered(tx, &entities).await?;
        if affected.is_empty() {
            return Ok(true);
        }
        // A sibling may have joined while we waited. Retry from the version
        // tier instead of acquiring a late lock when promoting the survivor.
        let locked: Vec<_> = self.versions.iter().map(|v| v.id).collect();
        version_membership_locked(tx, &affected, &locked).await
    }

    pub(super) async fn execute(
        &self,
        tx: &mut Transaction<'_, Postgres>,
    ) -> AppResult<DeletedMediaCleanup> {
        if self.targets.is_empty() {
            return Ok(DeletedMediaCleanup::default());
        }
        delete_many_in_locked_tx(tx, &self.versions, &self.targets).await
    }
}

async fn delete_many_in_locked_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    entity_versions: &[LockedVersion],
    targets: &[(i64, i64)],
) -> AppResult<DeletedMediaCleanup> {
    let ids: Vec<_> = targets.iter().map(|&(id, _)| id).collect();
    let requested_set: HashSet<_> = ids.iter().copied().collect();

    // For any entity that retains at least one surviving sibling version, pick
    // the exact sibling that `refresh_media_entity_primary_version` will
    // promote and migrate sessions / activity_log before `DELETE FROM media_versions`.
    let mut survivors_by_entity: HashMap<i64, (bool, i64)> = HashMap::new();
    for version in entity_versions {
        let ver_id = version.id;
        if requested_set.contains(&ver_id) {
            continue;
        }
        let candidate_rank = (version.run_time_ticks.is_none(), ver_id);
        survivors_by_entity
            .entry(version.entity_id)
            .and_modify(|current| *current = (*current).min(candidate_rank))
            .or_insert(candidate_rank);
    }
    let mut migrate_old_ids = Vec::new();
    let mut migrate_new_ids = Vec::new();
    for &(deleted_id, entity_id) in targets {
        if let Some(&(_, survivor_id)) = survivors_by_entity.get(&entity_id) {
            migrate_old_ids.push(deleted_id);
            migrate_new_ids.push(survivor_id);
        }
    }
    migrate_version_references(transaction, &migrate_old_ids, &migrate_new_ids).await?;

    #[derive(sqlx::FromRow)]
    struct DeletedVersion {
        id: i64,
        entity_id: i64,
        presentation_id: i64,
        path: Option<String>,
    }
    let deleted: Vec<DeletedVersion> = sqlx::query_as(
        r#"DELETE FROM media_versions WHERE id = ANY($1)
           RETURNING id, entity_id, presentation_id, path"#,
    )
    .bind(&ids)
    .fetch_all(&mut **transaction)
    .await?;
    debug_assert!(!deleted.is_empty());

    let presentation_ids: Vec<i64> = deleted
        .iter()
        .map(|version| version.presentation_id)
        .collect();
    sqlx::query(
        r#"DELETE FROM media_presentations presentation
           WHERE presentation.id = ANY($1)
             AND NOT EXISTS (
                 SELECT 1 FROM media_versions version
                  WHERE version.presentation_id = presentation.id
             )"#,
    )
    .bind(&presentation_ids)
    .execute(&mut **transaction)
    .await?;

    let entity_ids: Vec<i64> = deleted.iter().map(|version| version.entity_id).collect();
    let removed_entities: Vec<i64> = sqlx::query_scalar(
        r#"DELETE FROM media_entities entity
           WHERE entity.id = ANY($1)
             AND NOT EXISTS (
                 SELECT 1 FROM media_versions version WHERE version.entity_id = entity.id
             )
           RETURNING entity.id"#,
    )
    .bind(&entity_ids)
    .fetch_all(&mut **transaction)
    .await?;
    let deleted_image_paths: Vec<String> = if removed_entities.is_empty() {
        Vec::new()
    } else {
        sqlx::query_scalar(
            "DELETE FROM images WHERE owner_type = 'Entity' AND owner_id = ANY($1) RETURNING path",
        )
        .bind(&removed_entities)
        .fetch_all(&mut **transaction)
        .await?
    };
    // Imported artwork is content-addressed and can be shared by multiple
    // entities, user avatars, or person records. Delete only files with no
    // surviving DB reference after this batch.
    let unreferenced_image_paths = if deleted_image_paths.is_empty() {
        Vec::new()
    } else {
        crate::repo::images::unreferenced_paths(&mut **transaction, &deleted_image_paths).await?
    };

    Ok(DeletedMediaCleanup {
        version_ids: deleted.iter().map(|version| version.id).collect(),
        media_paths: deleted
            .into_iter()
            .filter_map(|version| version.path)
            .collect(),
        entity_ids: removed_entities,
        image_paths: unreferenced_image_paths,
    })
}

/// Atomically verify and delete orphaned synthetic TV `Season` or `Series` rows
/// inside a single transaction, locking candidate version/presentation/entity
/// rows and re-checking `NOT EXISTS` before deletion so a concurrent episode
/// insert can never have its parent container deleted out from under it.
pub async fn delete_orphaned_synthetic_tv_containers(
    pool: &PgPool,
    library_id: i64,
    container_type: &str,
    candidate_ids: Option<&[i64]>,
) -> AppResult<DeletedMediaCleanup> {
    let child_link_col = match container_type {
        "Season" => "season_id",
        "Series" => "series_id",
        _ => return Ok(DeletedMediaCleanup::default()),
    };
    if let Some(ids) = candidate_ids
        && ids.is_empty()
    {
        return Ok(DeletedMediaCleanup::default());
    }

    loop {
        let mut tx = pool.begin().await?;
        let ids = orphaned_tv_ids(
            &mut tx,
            library_id,
            container_type,
            child_link_col,
            candidate_ids,
        )
        .await?;
        if ids.is_empty() {
            tx.commit().await?;
            return Ok(DeletedMediaCleanup::default());
        }
        let mut deletion = lock_deletion_versions(&mut tx, &ids, None, &[]).await?;
        if !deletion.lock_parents(&mut tx, None, Vec::new()).await? {
            tx.rollback().await?;
            continue;
        }
        // Verify the type and absence of children after taking the parent
        // locks. Only a verified subset may be passed to reference migration.
        let verified = orphaned_tv_ids(
            &mut tx,
            library_id,
            container_type,
            child_link_col,
            Some(&ids),
        )
        .await?;
        let verified: HashSet<_> = verified.into_iter().collect();
        deletion.targets.retain(|(id, _)| verified.contains(id));
        let cleanup = deletion.execute(&mut tx).await?;
        tx.commit().await?;
        return Ok(cleanup);
    }
}

async fn orphaned_tv_ids(
    tx: &mut Transaction<'_, Postgres>,
    library_id: i64,
    container_type: &str,
    child_link_col: &'static str,
    candidate_ids: Option<&[i64]>,
) -> AppResult<Vec<i64>> {
    Ok(sqlx::query_scalar(trusted_sql!(
        r#"SELECT version.id
           FROM media_versions version
           JOIN media_entities entity ON entity.id = version.entity_id
           WHERE entity.library_id = $1
             AND entity.type = $2
             AND version.is_synthetic = TRUE
             AND ($3::bigint[] IS NULL OR version.id = ANY($3))
             AND NOT EXISTS (
                 SELECT 1
                 FROM media_entities child
                 WHERE child.library_id = $1
                   AND (child.parent_id = version.id OR child.{child_link_col} = version.id)
             )
           ORDER BY version.id"#
    ))
    .bind(library_id)
    .bind(container_type)
    .bind(candidate_ids)
    .fetch_all(&mut **tx)
    .await?)
}
