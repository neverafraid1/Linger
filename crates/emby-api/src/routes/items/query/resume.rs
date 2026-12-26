use super::*;

pub(crate) struct ResumePage<'a> {
    pub library_ids: &'a [i64],
    pub parent_id: Option<i64>,
    pub include_types: Option<&'a [String]>,
    pub start: i64,
    pub limit: i64,
    pub enable_total_record_count: Option<bool>,
    pub lite_projection: bool,
}

pub(crate) async fn resume_item_page(
    state: &ApiState,
    user_id: Uuid,
    access: &UserAccessContext,
    page: ResumePage<'_>,
) -> AppResult<(Vec<emby_db::models::MediaItemRow>, i32)> {
    let rows = emby_db::repo::playstate::get_resume_item_page_projected(
        &state.db,
        user_id,
        page.library_ids,
        page.parent_id,
        page.include_types,
        access.parental_rating_limit,
        access.policy_tags(),
        access.policy_inclusive(),
        page.start,
        page.limit,
        page.lite_projection,
    )
    .await?;
    let total = if page.enable_total_record_count == Some(false) {
        0
    } else if let Some(derived) =
        emby_db::repo::items::derived_total_from_page(page.start, Some(page.limit), rows.len())
    {
        derived as i32
    } else {
        emby_db::repo::playstate::count_resume_items(
            &state.db,
            user_id,
            page.library_ids,
            page.parent_id,
            page.include_types,
            access.parental_rating_limit,
            access.policy_tags(),
            access.policy_inclusive(),
        )
        .await? as i32
    };
    Ok((rows, total))
}

pub(in crate::routes::items) async fn get_resume_items(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(user_id_str): Path<String>,
    Query(q): Query<ItemsQuery>,
) -> AppResult<impl IntoResponse> {
    let user_id = authorized_item_path_user_id(&auth, &user_id_str)?;
    let start = q.start_index.unwrap_or(0).max(0);
    let take = q.limit.unwrap_or(i64::MAX).max(0);
    let parent_id = parse_optional_parent_id(q.parent_id.as_deref())?;
    let mut include_types: Vec<String> = csv_values(q.include_item_types.as_deref())
        .into_iter()
        .map(|value| value.to_ascii_lowercase())
        .collect();
    if intersect_media_types(&mut include_types, q.media_types.as_deref(), true) {
        return Ok(Json(empty_items_value()));
    }
    let include_types_opt = (!include_types.is_empty()).then_some(include_types);
    let access = UserAccessContext::load(&state, user_id).await?;
    let cache_key = if state.redis.is_some() {
        let payload = serde_json::to_vec(&json!({
            "Query": &q,
            "Libraries": crate::state::hash_sorted_id_list(&access.visible_library_ids),
            "RatingLimit": access.parental_rating_limit,
            "TagPolicy": access.tag_visibility_policy.as_ref().map(|p| (p.inclusive, &p.tags)),
            "CanDownload": access.can_download,
        }))
        .map_err(|error| {
            AppError::InternalError(format!("Cannot encode resume-items cache key: {error}"))
        })?;
        format!(
            "resume-items:{user_id}:{}",
            hex::encode(sha2::Sha256::digest(payload))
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
                let options = ItemListOptions {
                    projection: ItemProjection::Browse,
                    fields: q.fields.as_deref(),
                    enable_images: q.enable_images,
                    enable_image_types: q.enable_image_types.as_deref(),
                    image_type_limit: q.image_type_limit,
                    enable_user_data: q.enable_user_data,
                    include_tv_counts: false,
                };
                let (ordered_rows, total) = resume_item_page(
                    &state,
                    user_id,
                    &access,
                    ResumePage {
                        library_ids: &access.visible_library_ids,
                        parent_id,
                        include_types: include_types_opt.as_deref(),
                        start,
                        limit: take,
                        enable_total_record_count: q.enable_total_record_count,
                        lite_projection: options.can_use_lite_projection(),
                    },
                )
                .await?;
                let items = options
                    .finalize_rows(&state, ordered_rows, user_id, None, &access, None)
                    .await?;
                Ok(json!({
                    "Items": items,
                    "TotalRecordCount": total_record_count(&q, total)
                }))
            },
        )
        .await?;
    Ok(Json(value))
}
