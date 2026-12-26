use super::*;

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
pub(in crate::routes::items) struct UserItemDetailQuery {
    pub(in crate::routes::items) fields: Option<String>,
}

pub(in crate::routes::items) async fn get_user_item(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((user_id_str, id_str)): Path<(String, String)>,
    Query(detail_query): Query<UserItemDetailQuery>,
) -> AppResult<Response> {
    let user_id = authorized_item_path_user_id(&auth, &user_id_str)?;
    let requested_fields = detail_query
        .fields
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    match id_str.as_str() {
        "1" => return Ok(Json(aggregate_root_item_value(&state, user_id).await?).into_response()),
        "2" => return Ok(Json(user_root_item_value(&state, user_id).await?).into_response()),
        _ => {}
    }
    let Some(resource_id) = parse_media_id(&id_str) else {
        if !is_well_formed_media_id(&id_str) {
            return Err(emby_guid_format_error());
        }
        return Err(AppError::NotFound(format!("Item {id_str} not found")));
    };
    let Some(kind) = resolve_media_resource_kind_cached(&state.inner, resource_id).await? else {
        if let Some(virtual_item) = crate::routes::external_lists::virtual_item_detail_json(
            &state,
            user_id,
            auth.is_admin,
            resource_id,
        )
        .await?
        {
            return Ok(Json(virtual_item).into_response());
        }
        return Err(AppError::NotFound(format!("Item {id_str} not found")));
    };
    let item_id = match kind {
        MediaResourceKind::MediaVersion => resource_id,
        MediaResourceKind::Collection => {
            let collection = collection_detail_item(&state, user_id, auth.is_admin, resource_id)
                .await?
                .ok_or_else(|| AppError::NotFound(format!("Item {id_str} not found")))?;
            return Ok(Json(collection).into_response());
        }
        MediaResourceKind::Playlist => {
            let playlist = playlist_detail_item(&state, user_id, auth.is_admin, resource_id)
                .await?
                .ok_or_else(|| AppError::NotFound(format!("Item {id_str} not found")))?;
            return Ok(Json(playlist).into_response());
        }
        MediaResourceKind::Library => {
            let library = library_detail_item(&state, user_id, resource_id)
                .await?
                .ok_or_else(|| AppError::NotFound(format!("Item {id_str} not found")))?;
            return Ok(Json(library).into_response());
        }
        MediaResourceKind::Person => {
            let mut dto = find_person_item_dto_for_user(&state, user_id, &id_str)
                .await?
                .ok_or_else(|| AppError::NotFound(format!("Item {id_str} not found")))?;
            attach_user_data(&state, &mut dto, user_id).await?;
            return Ok(Json(project_item_dto_with_image_options(
                dto,
                ItemProjection::Detail,
                requested_fields,
                None,
                None,
                None,
            ))
            .into_response());
        }
        MediaResourceKind::Genre => {
            let genre = crate::routes::taxonomy::genre_detail_item_by_id(&state, resource_id, true)
                .await?
                .ok_or_else(|| AppError::NotFound(format!("Item {id_str} not found")))?;
            return Ok(Json(genre).into_response());
        }
    };
    // The shared DTO also uses this row. Carry both the global catalog epoch
    // and the user-scoped media epoch through access checks, single-flight
    // locks, and both levels of cache fills.
    let user_cache_epoch = state.user_media_read_cache_epoch(user_id);
    let cache_epoch = user_cache_epoch.0;
    let row = emby_db::repo::items::get_by_id(&state.db, item_id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("Item {id_str} not found")))?;
    let access = UserAccessContext::load(&state, user_id).await?;
    require_item_row_access_with_context(&state, &access, &row).await?;
    let mut user_cache_key = user_item_detail_cache_key(item_id);
    let mut local_user_cache_key = local_user_item_detail_cache_key(user_id, item_id);
    if let Some(fields) = requested_fields {
        let suffix = format!(
            ":fields={}",
            hex::encode(sha2::Sha256::digest(fields.as_bytes()))
        );
        user_cache_key.push_str(&suffix);
        local_user_cache_key.push_str(&suffix);
    }
    state
        .user_media_response(
            user_id,
            Some(item_id),
            &user_cache_key,
            &local_user_cache_key,
            user_cache_epoch,
            ITEM_DETAIL_USER_CACHE_TTL,
            usize::MAX,
            || async {
                let downloads_allowed = access.can_download;
                let payload = if requested_fields.is_none()
                    && supports_shared_item_detail_cache(&row.r#type)
                {
                    let mut payload = item_detail_payload(&state, cache_epoch, row).await?;
                    attach_user_data_to_detail_payload(
                        &state,
                        &mut payload,
                        user_id,
                        item_id,
                        downloads_allowed,
                    )
                    .await?;
                    payload
                } else {
                    // Series/Season, explicit `Fields=` requests, and other non-shared-cached
                    // item types build their DTO once, attach user data + per-user TV folder
                    // counts directly on the typed struct, and project to JSON in a single pass.
                    let is_tv_folder = matches!(row.r#type.as_str(), "Series" | "Season");
                    let mut dto = dto_with_playable_versions(
                        &state,
                        row,
                        Some(state.config.server_id.as_str()),
                    )
                    .await?;
                    attach_tv_folder_metadata(&state, std::slice::from_mut(&mut dto)).await?;
                    attach_user_data_for_item_id(
                        &state,
                        &mut dto,
                        user_id,
                        item_id,
                        downloads_allowed,
                    )
                    .await?;
                    if is_tv_folder {
                        attach_counts_with_access(
                            &state,
                            std::slice::from_mut(&mut dto),
                            user_id,
                            Some(&access),
                            None,
                        )
                        .await?;
                    }
                    project_item_dto_with_image_options(
                        dto,
                        ItemProjection::Detail,
                        requested_fields,
                        None,
                        None,
                        None,
                    )
                };
                Ok(payload)
            },
        )
        .await
}
