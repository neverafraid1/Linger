use super::*;

fn migration_scopes(row: &MediaItemInsert, keys: &EntityUserDataKeys) -> Vec<String> {
    if keys.alias_keys.is_empty() {
        return Vec::new();
    }
    let mut scopes =
        user_data_key::cross_library_scopes_for_provider_ids(&row.item_type, &row.provider_ids);
    scopes.extend(
        std::iter::once(&keys.canonical_key)
            .chain(&keys.alias_keys)
            .filter_map(|key| user_data_key::cross_library_key_lock_scope(key)),
    );
    scopes.sort();
    scopes.dedup();
    scopes
}

/// Any existing binding requires canonical resolution, including an identity
/// owned by another series. It must be filtered out before inserting bindings.
async fn migration_owner_exists(
    tx: &mut Transaction<'_, Postgres>,
    row: &MediaItemInsert,
    providers: &[&str],
    external_ids: &[&str],
) -> AppResult<bool> {
    if providers.is_empty() {
        return Ok(false);
    }
    Ok(sqlx::query_scalar(
        r#"SELECT EXISTS (
               SELECT 1
                 FROM UNNEST($3::text[], $4::text[]) AS q(provider, external_id)
                 JOIN media_entity_provider_ids p
                   ON p.library_id = $1
                  AND p.media_type = $2
                  AND p.provider = q.provider
                  AND p.external_id = q.external_id
           )"#,
    )
    .bind(row.library_id)
    .bind(&row.item_type)
    .bind(providers)
    .bind(external_ids)
    .fetch_one(&mut **tx)
    .await?)
}

/// Identifies the survivor of a migration write. Only a newly created version
/// belongs to the caller for the purpose of rolling back an empty hierarchy.
#[derive(Debug, Clone, Copy)]
pub struct MigrationWrite {
    pub version_id: i64,
    pub entity_id: i64,
    pub created: bool,
    pub preserved_locked_target: bool,
}

impl MigrationWrite {
    pub fn preserved(version_id: i64, entity_id: i64) -> Self {
        Self {
            version_id,
            entity_id,
            created: false,
            preserved_locked_target: true,
        }
    }

    fn created(version_id: i64, entity_id: i64) -> Self {
        Self {
            version_id,
            entity_id,
            created: true,
            preserved_locked_target: false,
        }
    }
}

pub async fn insert_migrated_item(pool: &PgPool, row: &MediaItemInsert) -> AppResult<(i64, i64)> {
    let result = row.insert_migrated_with_status(pool).await?;
    Ok((result.version_id, result.entity_id))
}

impl MediaItemInsert {
    pub async fn insert_migrated_with_status(&self, pool: &PgPool) -> AppResult<MigrationWrite> {
        let extracted = extract_insert_fields(self);
        let identities = user_data_key::trusted_provider_pairs_from_json(&self.provider_ids);
        let parents = parent_versions(self);
        if identities.is_empty() && parents.is_empty() {
            let keys = insert_keys(self, &self.provider_ids, None);
            let (version_id, entity_id) = insert_new_entity(
                pool,
                self,
                &extracted,
                &self.provider_ids,
                &keys.canonical_key,
                InsertMode::Migration,
            )
            .await?;
            return Ok(MigrationWrite::created(version_id, entity_id));
        }
        insert_migrated_with_locks(pool, self, &extracted, &identities, &parents).await
    }
}

/// Probe only to plan advisory locks. Both the key written to the entity and
/// every alias used for migration must come from the locked series snapshot.
async fn insert_migrated_with_locks(
    pool: &PgPool,
    row: &MediaItemInsert,
    extracted: &ExtractedInsertFields,
    identities: &[(String, String)],
    parents: &[i64],
) -> AppResult<MigrationWrite> {
    let providers: Vec<_> = identities.iter().map(|(p, _)| p.as_str()).collect();
    let external_ids: Vec<_> = identities.iter().map(|(_, id)| id.as_str()).collect();
    let mut scopes: Option<Vec<String>> = None;
    for _ in 0..4 {
        let mut tx = pool.begin().await?;
        lock_provider_identities(&mut tx, row.library_id, &row.item_type, identities).await?;
        if migration_owner_exists(&mut tx, row, &providers, &external_ids).await? {
            tx.rollback().await?;
            return insert_migrated_sibling(pool, row, extracted).await;
        }
        let planned = if let Some(scopes) = scopes.take() {
            scopes
        } else {
            let probe = if let Some(series_id) = series_version(row) {
                sqlx::query_scalar::<_, JsonValue>(
                    r#"SELECT e.provider_ids FROM media_versions v
                       JOIN media_entities e ON e.id = v.entity_id WHERE v.id = $1"#,
                )
                .bind(series_id)
                .fetch_optional(&mut *tx)
                .await?
            } else {
                None
            };
            migration_scopes(row, &insert_keys(row, &row.provider_ids, probe.as_ref()))
        };
        user_data_key::lock_udk_scopes_advisory(&mut tx, &planned).await?;
        lock_versions_ordered_mixed(&mut tx, &[], parents).await?;
        let series = locked_series_providers(&mut tx, row).await?;
        let keys = insert_keys(row, &row.provider_ids, series.as_ref());
        let required = migration_scopes(row, &keys);
        if required != planned {
            tx.rollback().await?;
            scopes = Some(required);
            continue;
        }

        let (version_id, entity_id) = insert_new_entity(
            &mut *tx,
            row,
            extracted,
            &row.provider_ids,
            &keys.canonical_key,
            InsertMode::Migration,
        )
        .await?;
        if !identities.is_empty() {
            sqlx::query(
                r#"INSERT INTO media_entity_provider_ids
                       (entity_id, library_id, media_type, provider, external_id)
                   SELECT $1, $2, $3, q.provider, q.external_id
                     FROM UNNEST($4::text[], $5::text[]) AS q(provider, external_id)"#,
            )
            .bind(entity_id)
            .bind(row.library_id)
            .bind(&row.item_type)
            .bind(&providers)
            .bind(&external_ids)
            .execute(&mut *tx)
            .await?;
        }
        if !keys.alias_keys.is_empty() {
            let targets = vec![keys.canonical_key; keys.alias_keys.len()];
            merge_content_keys_in_tx(&mut tx, &keys.alias_keys, &targets).await?;
        }
        tx.commit().await?;
        return Ok(MigrationWrite::created(version_id, entity_id));
    }

    Err(AppError::InternalError(
        "Series identity changed repeatedly while planning migrated item locks".into(),
    ))
}

/// A provider collision goes through the regular canonical merge path. The
/// provisional version has no trusted providers and does not migrate aliases.
async fn insert_migrated_sibling(
    pool: &PgPool,
    row: &MediaItemInsert,
    extracted: &ExtractedInsertFields,
) -> AppResult<MigrationWrite> {
    let mut tx = pool.begin().await?;
    lock_versions_ordered_mixed(&mut tx, &[], &parent_versions(row)).await?;
    let series = locked_series_providers(&mut tx, row).await?;
    let empty_providers = serde_json::json!({});
    let keys = insert_keys(row, &empty_providers, series.as_ref());
    let (version_id, _) = insert_new_entity(
        &mut *tx,
        row,
        extracted,
        &empty_providers,
        &keys.canonical_key,
        InsertMode::Migration,
    )
    .await?;
    tx.commit().await?;
    let merge_update = MediaItemUpdate {
        provider_ids: Some(row.provider_ids.clone()),
        index_number: row.index_number,
        parent_index_number: row.parent_index_number,
        ..Default::default()
    };
    let result = update_metadata_with_status(pool, version_id, &merge_update, false).await;
    match result {
        Ok(mut outcome) => {
            outcome.created = outcome.version_id == version_id;
            Ok(outcome)
        }
        Err(error) => {
            // The provisional version was committed before canonical locking.
            // Failed resolution must not strand an empty synthetic container.
            if row.is_synthetic
                && let Err(cleanup) = delete_orphaned_synthetic_tv_containers(
                    pool,
                    row.library_id,
                    &row.item_type,
                    Some(&[version_id]),
                )
                .await
            {
                tracing::warn!(version_id, %cleanup, "Cannot remove provisional TV container");
            }
            Err(error)
        }
    }
}
