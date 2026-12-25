use super::*;
use crate::media_io::{
    LocalFileProbe, image_unavailable_response, is_image_data_error, probe_local_file,
};
use crate::state::SharedRenderError;
use emby_core::state::MediaResourceKind;
use emby_db::models::ImageRow;
use emby_db::repo::images;
use std::io::{self, ErrorKind};
use std::sync::Arc;

pub(super) async fn list_item_images(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
) -> AppResult<impl IntoResponse> {
    let Some(request_id) = parse_media_id(&id) else {
        return list_person_images(&state, auth.user_id, &id).await;
    };
    if resolve_media_resource_kind_cached(&state.inner, request_id).await?
        == Some(MediaResourceKind::Person)
    {
        return list_person_images(&state, auth.user_id, &id).await;
    }
    let owner = require_image_owner_access(&state, auth.user_id, auth.is_admin, request_id).await?;
    let rows = listed_owner_images(&state, owner).await?;
    let mut items = Vec::with_capacity(rows.len());
    for image in rows {
        items.push(image.info().await);
    }
    if items.is_empty() && owner.storage_type == "Library" {
        Ok(Json(vec![json!({
            "ImageType": "Primary",
            "Path": format!("/Items/{request_id}/Images/Primary"),
            "Size": 0,
        })]))
    } else {
        Ok(Json(items))
    }
}

struct ListedImage {
    row: ImageRow,
    available: bool,
}

impl ListedImage {
    async fn info(&self) -> Value {
        let row = &self.row;
        // Emby exposes ImageInfo.Size as its DTO default for readable artwork.
        let mut item = json!({
            "ImageType": row.image_type,
            "Path": row.path,
            "Size": if self.available { 0 } else { row.size.unwrap_or(0) },
        });
        if image_info_includes_index(&row.image_type) {
            item["ImageIndex"] = json!(row.image_index);
        }
        if !self.available {
            return item;
        }
        if let Some(filename) = local_image_filename(&row.path) {
            item["Filename"] = Value::String(filename);
        }
        if let Some((width, height)) = image_info_dimensions(row).await {
            item["Height"] = json!(height);
            item["Width"] = json!(width);
        }
        item
    }
}

async fn inspect_owner_images(
    state: &ApiState,
    owner: ImageOwner,
) -> AppResult<(Vec<ListedImage>, Vec<ImageRow>)> {
    let rows = emby_db::repo::images::list_owner_images_ordered(
        &state.db,
        owner.storage_type,
        owner.storage_id,
    )
    .await?;
    let mut listed = Vec::with_capacity(rows.len());
    let mut missing = Vec::new();
    for row in rows {
        let available = match probe_local_file(FsPath::new(&row.path)).await {
            LocalFileProbe::File(_) => true,
            LocalFileProbe::Missing => {
                missing.push(row);
                continue;
            }
            LocalFileProbe::Unavailable(error) => {
                tracing::warn!(path = %row.path, %error, "Cannot inspect stored image path");
                false
            }
        };
        listed.push(ListedImage { row, available });
    }
    Ok((listed, missing))
}

async fn listed_owner_images(state: &ApiState, owner: ImageOwner) -> AppResult<Vec<ListedImage>> {
    let (listed, missing) = inspect_owner_images(state, owner).await?;
    if missing.is_empty() {
        return Ok(listed);
    }

    let mut removed = false;
    for row in missing {
        match emby_db::repo::images::delete_missing_file_record(
            &state.db,
            row.id,
            &row.path,
            owner.storage_type,
            owner.storage_id,
        )
        .await
        {
            Ok(deleted) => removed |= deleted,
            Err(error) => {
                tracing::warn!(image_id = row.id, %error, "Cannot remove stale image record");
            }
        }
    }
    if removed {
        state.invalidate_media_read_cache().await;
    }
    // Deletion compacts indexes. Even a failed comparison can mean another
    // request already deleted or replaced the row, so read one final snapshot.
    let (current, _) = inspect_owner_images(state, owner).await?;
    Ok(current)
}

pub(super) fn image_info_includes_index(image_type: &str) -> bool {
    image_type.eq_ignore_ascii_case("Backdrop")
}

pub(super) fn local_image_filename(path: &str) -> Option<String> {
    (!path.starts_with("http://") && !path.starts_with("https://"))
        .then(|| FsPath::new(path).file_name()?.to_str().map(str::to_owned))
        .flatten()
}

pub(super) async fn image_info_dimensions(row: &ImageRow) -> Option<(i32, i32)> {
    match (row.width, row.height) {
        (Some(width), Some(height)) if width > 0 && height > 0 => Some((width, height)),
        _ => {
            let path = PathBuf::from(&row.path);
            tokio::task::spawn_blocking(move || {
                image::image_dimensions(path)
                    .ok()
                    .and_then(|(width, height)| {
                        Some((i32::try_from(width).ok()?, i32::try_from(height).ok()?))
                    })
            })
            .await
            .ok()
            .flatten()
        }
    }
}

pub(super) async fn serve_item_image(
    method: Method,
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    headers: HeaderMap,
    Path((id, image_type)): Path<(String, String)>,
    Query(q): Query<ImageQuery>,
) -> Response {
    serve_image(
        &state,
        auth.user_id,
        auth.is_admin,
        &id,
        &image_type,
        0,
        q,
        &headers,
        method != Method::HEAD,
    )
    .await
}

pub(super) async fn serve_item_image_by_index(
    method: Method,
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    headers: HeaderMap,
    Path((id, image_type, index)): Path<(String, String, i32)>,
    Query(q): Query<ImageQuery>,
) -> Response {
    serve_image(
        &state,
        auth.user_id,
        auth.is_admin,
        &id,
        &image_type,
        index,
        q,
        &headers,
        method != Method::HEAD,
    )
    .await
}

type ImageParamsPath = (
    String,
    String,
    i32,
    String,
    String,
    String,
    String,
    String,
    String,
);

type ImagePlayedPercentagePath = (
    String,
    String,
    i32,
    String,
    String,
    String,
    String,
    String,
    String,
    String,
);

pub(super) async fn serve_item_image_with_params(
    method: Method,
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    headers: HeaderMap,
    Path((id, image_type, index, tag, format, max_width, max_height, _pct, _unplayed)): Path<
        ImageParamsPath,
    >,
    Query(q): Query<ImageQuery>,
) -> Response {
    serve_image(
        &state,
        auth.user_id,
        auth.is_admin,
        &id,
        &image_type,
        index,
        q.with_path_options(tag, format, max_width, max_height),
        &headers,
        method != Method::HEAD,
    )
    .await
}

pub(super) async fn serve_item_image_with_played_percentage(
    method: Method,
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    headers: HeaderMap,
    Path((id, image_type, index, tag, format, max_width, max_height, _pct, _unplayed, _played)): Path<
        ImagePlayedPercentagePath,
    >,
    Query(q): Query<ImageQuery>,
) -> Response {
    serve_image(
        &state,
        auth.user_id,
        auth.is_admin,
        &id,
        &image_type,
        index,
        q.with_path_options(tag, format, max_width, max_height),
        &headers,
        method != Method::HEAD,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn serve_image(
    state: &ApiState,
    user_id: Uuid,
    is_admin: bool,
    id: &str,
    image_type: &str,
    index: i32,
    q: ImageQuery,
    request_headers: &HeaderMap,
    include_body: bool,
) -> Response {
    let q = q.normalized();
    let Some(item_id) = parse_media_id(id) else {
        return serve_unresolved_item_image(state, user_id, id, include_body, &q, request_headers)
            .await;
    };
    let kind = match resolve_media_resource_kind_cached(&state.inner, item_id).await {
        Ok(Some(MediaResourceKind::Person)) => {
            return serve_unresolved_item_image(
                state,
                user_id,
                id,
                include_body,
                &q,
                request_headers,
            )
            .await;
        }
        Ok(None) => {
            let canonical_type = canonical_image_type(image_type);
            if let Some(response) = serve_external_list_item_image(
                state,
                user_id,
                is_admin,
                item_id,
                &canonical_type,
                index,
                &q,
                request_headers,
                include_body,
            )
            .await
            {
                return response;
            }
            return serve_unresolved_item_image(
                state,
                user_id,
                id,
                include_body,
                &q,
                request_headers,
            )
            .await;
        }
        Ok(Some(kind)) => kind,
        Err(error) => return error.into_response(),
    };

    let image_type = canonical_image_type(image_type);
    let request = ItemImageRequest {
        state,
        user_id,
        is_admin,
        q: &q,
        request_headers,
        include_body,
    };
    let result = if kind == MediaResourceKind::MediaVersion {
        request
            .serve_media_version(item_id, id, &image_type, index)
            .await
    } else {
        request
            .serve_owner(kind, item_id, id, &image_type, index)
            .await
    };
    result.unwrap_or_else(IntoResponse::into_response)
}

struct ItemImageRequest<'a> {
    state: &'a ApiState,
    user_id: Uuid,
    is_admin: bool,
    q: &'a ImageQuery,
    request_headers: &'a HeaderMap,
    include_body: bool,
}

impl ItemImageRequest<'_> {
    async fn serve_media_version(
        &self,
        item_id: i64,
        id: &str,
        image_type: &str,
        index: i32,
    ) -> AppResult<Response> {
        let not_found = || AppError::NotFound(format!("Item or library {item_id} not found"));
        let cache_epoch = self.state.catalog_media_cache_epoch();
        let target = if let Some(cached) =
            self.state
                .cached_media_version_image_target(item_id, image_type, index, cache_epoch)
        {
            cached
        } else {
            let target = Arc::new(
                images::get_media_version_image_target(&self.state.db, item_id, image_type, index)
                    .await?
                    .ok_or_else(not_found)?,
            );
            if self.state.catalog_media_cache_epoch() == cache_epoch {
                self.state.cache_media_version_image_target(
                    item_id,
                    image_type,
                    index,
                    Arc::clone(&target),
                    cache_epoch,
                );
            }
            target
        };
        if self.user_id.is_nil() {
            if !can_access_library(self.state, self.user_id, target.library_id).await? {
                return Err(not_found());
            }
        } else {
            let access =
                crate::routes::access::UserAccessContext::for_user(&self.state.inner, self.user_id)
                    .await?;
            if !access.can_view_item_fields(
                target.library_id,
                target.official_rating.as_deref(),
                &target.tags,
            ) {
                return Err(not_found());
            }
            if access.parental_rating_limit.is_some()
                && target.official_rating.is_none()
                && matches!(target.item_type.as_str(), "Season" | "Episode")
                && crate::routes::access::require_item_access(
                    &self.state.inner,
                    self.user_id,
                    item_id,
                )
                .await
                .is_err()
            {
                return Err(not_found());
            }
        }
        if image_type.eq_ignore_ascii_case("Chapter")
            && let Some(response) = serve_chapter_image(
                self.state,
                self.user_id,
                item_id,
                index,
                self.q,
                self.request_headers,
                self.include_body,
            )
            .await?
        {
            return Ok(response);
        }
        if let Some(ref img) = target.image {
            if let Some(response) = self.serve_row("Entity", img).await {
                return Ok(response);
            }
            self.state
                .evict_cached_media_version_image_target(item_id, image_type, index);
        }
        Ok(missing_owned_image_response_for_type(
            "Item",
            Some(&target.item_type),
            id,
            image_type,
            self.include_body,
        ))
    }

    async fn serve_owner(
        &self,
        kind: MediaResourceKind,
        item_id: i64,
        id: &str,
        image_type: &str,
        index: i32,
    ) -> AppResult<Response> {
        let owner = require_image_owner_access_for_kind(
            self.state,
            self.user_id,
            self.is_admin,
            item_id,
            Some(kind),
        )
        .await?;
        let row = images::get_owner_image(
            &self.state.db,
            owner.storage_type,
            owner.storage_id,
            image_type,
            index,
        )
        .await?;
        if let Some(img) = row
            && let Some(response) = self.serve_row(owner.storage_type, &img).await
        {
            return Ok(response);
        }
        if owner.storage_type == "Library" {
            if index != 0 || !image_type.eq_ignore_ascii_case("Primary") {
                return Ok(missing_image_response(id, image_type, self.include_body));
            }
            return Ok(fallback_library_image_response(
                self.state,
                self.user_id,
                owner.storage_id,
                self.include_body,
                self.q,
                self.request_headers,
            )
            .await);
        }
        Ok(missing_owned_image_response_for_type(
            owner.storage_type,
            None,
            id,
            image_type,
            self.include_body,
        ))
    }

    async fn serve_row(&self, owner_type: &'static str, img: &ImageRow) -> Option<Response> {
        match serve_stored_image_row(
            self.state,
            self.user_id,
            img,
            self.q,
            self.request_headers,
            self.include_body,
        )
        .await
        {
            StoredImageOutcome::Served(response) => Some(response),
            StoredImageOutcome::Missing => {
                cleanup_missing_image_record(self.state, owner_type, img).await;
                None
            }
        }
    }
}

fn resolve_external_list_image_target<'a>(
    item: &'a emby_db::models::ExternalListItemRow,
    image_type: &str,
    index: i32,
) -> Option<(&'a str, String)> {
    if index != 0 {
        return None;
    }
    if image_type.eq_ignore_ascii_case("Primary") {
        let url = item
            .poster_url
            .as_deref()
            .map(str::trim)
            .filter(|url| !url.is_empty())?;
        return Some((
            url,
            crate::routes::external_lists::external_item_primary_image_tag(item.id, url),
        ));
    }
    if image_type.eq_ignore_ascii_case("Backdrop") {
        let url = item
            .backdrop_url
            .as_deref()
            .map(str::trim)
            .filter(|url| !url.is_empty())?;
        return Some((
            url,
            crate::routes::external_lists::external_item_backdrop_image_tag(item.id, url),
        ));
    }
    None
}

#[allow(clippy::too_many_arguments)]
async fn serve_external_list_item_image(
    state: &ApiState,
    user_id: Uuid,
    is_admin: bool,
    item_id: i64,
    image_type: &str,
    index: i32,
    q: &ImageQuery,
    request_headers: &HeaderMap,
    include_body: bool,
) -> Option<Response> {
    let (item, list) = match emby_db::repo::external_lists::get_item_by_id(&state.db, item_id).await
    {
        Ok(Some(pair)) => pair,
        Ok(None) => return None,
        Err(error) => return Some(error.into_response()),
    };
    match crate::routes::external_lists::can_access_external_list_virtual_item(
        state, user_id, is_admin, &list,
    )
    .await
    {
        Ok(true) => {}
        Ok(false) => {
            return Some(missing_image_response(
                &item_id.to_string(),
                image_type,
                include_body,
            ));
        }
        Err(error) => return Some(error.into_response()),
    }

    let Some((remote_url, tag)) = resolve_external_list_image_target(&item, image_type, index)
    else {
        return Some(missing_image_response(
            &item_id.to_string(),
            image_type,
            include_body,
        ));
    };

    let cache_control = if q.matches_current_tag(&tag) {
        IMAGE_CACHE_CONTROL_IMMUTABLE
    } else {
        "public, max-age=86400"
    };
    if let Some(not_modified) =
        not_modified_image_response_with_cache_control(request_headers, &tag, cache_control)
    {
        return Some(not_modified);
    }

    let mut response = proxy_remote_image_response(state, remote_url).await;
    if response.status() == StatusCode::OK {
        if let Ok(etag_val) = axum::http::HeaderValue::from_str(&quoted_etag(&tag)) {
            response.headers_mut().insert(header::ETAG, etag_val);
        }
        response.headers_mut().insert(
            header::CACHE_CONTROL,
            axum::http::HeaderValue::from_static(cache_control),
        );
        if !include_body {
            let (parts, _) = response.into_parts();
            response = Response::from_parts(parts, Body::empty());
        }
    }
    Some(response)
}

pub(super) async fn serve_unresolved_item_image(
    state: &ApiState,
    user_id: Uuid,
    id: &str,
    include_body: bool,
    q: &ImageQuery,
    request_headers: &HeaderMap,
) -> Response {
    let response = serve_person_image(state, user_id, id, include_body, q, request_headers).await;
    if response.status() == StatusCode::NOT_FOUND {
        return unresolved_item_image_response(id, include_body);
    }
    response
}

pub(crate) enum StoredImageOutcome {
    Served(Response),
    Missing,
}

pub(super) enum LocalImageOutcome {
    Served(Response),
    Missing,
    Unavailable(io::Error),
}

pub(crate) async fn serve_stored_image_row(
    state: &ApiState,
    user_id: Uuid,
    img: &ImageRow,
    q: &ImageQuery,
    request_headers: &HeaderMap,
    include_body: bool,
) -> StoredImageOutcome {
    let source = ImageFile {
        path: FsPath::new(&img.path),
        tag: &img.tag,
        mime: img
            .format
            .as_deref()
            .map(format_to_mime)
            .unwrap_or("image/jpeg"),
        row: Some(img),
    };
    match source
        .serve(state, user_id, q, request_headers, include_body)
        .await
    {
        LocalImageOutcome::Served(response) => StoredImageOutcome::Served(response),
        LocalImageOutcome::Missing => StoredImageOutcome::Missing,
        LocalImageOutcome::Unavailable(error) => StoredImageOutcome::Served(
            image_unavailable_response(&img.path, "original_read", &error),
        ),
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn serve_local_image_file(
    state: &ApiState,
    user_id: Uuid,
    path: &FsPath,
    tag: &str,
    source_mime: &'static str,
    include_body: bool,
    q: &ImageQuery,
    request_headers: &HeaderMap,
) -> LocalImageOutcome {
    ImageFile {
        path,
        tag,
        mime: source_mime,
        row: None,
    }
    .serve(state, user_id, q, request_headers, include_body)
    .await
}

struct ImageFile<'a> {
    path: &'a FsPath,
    tag: &'a str,
    mime: &'static str,
    row: Option<&'a ImageRow>,
}

pub(super) fn positive_dimensions(width: Option<i32>, height: Option<i32>) -> Option<(u32, u32)> {
    width
        .zip(height)
        .filter(|&(w, h)| w > 0 && h > 0)
        .map(|(w, h)| (w as u32, h as u32))
}

impl ImageFile<'_> {
    async fn dimensions(
        &self,
        state: &ApiState,
        q: &ImageQuery,
    ) -> Result<Option<(u32, u32)>, image::ImageError> {
        let stored = self
            .row
            .and_then(|row| positive_dimensions(row.width, row.height));
        if stored.is_some() || !query_has_dimension_bounds(q) {
            return Ok(stored);
        }
        if let Some(dims) = state.cached_image_dimensions(self.tag) {
            return Ok(Some(dims));
        }

        let path = self.path.to_path_buf();
        let dims = tokio::task::spawn_blocking(move || {
            emby_metadata::images::read_image_dimensions_from_file_with_limits(&path)
        })
        .await
        .map_err(|error| io::Error::new(ErrorKind::InvalidData, error))??;
        state.cache_image_dimensions(self.tag.to_owned(), dims);
        if let Some(row) = self.row {
            backfill_dimensions(state, row, dims);
        }
        Ok(Some(dims))
    }

    fn header_error(&self, error: image::ImageError) -> LocalImageOutcome {
        match error {
            image::ImageError::IoError(error) if error.kind() == ErrorKind::NotFound => {
                LocalImageOutcome::Missing
            }
            image::ImageError::IoError(error) if !is_image_data_error(error.kind()) => {
                match self.row {
                    Some(row) => LocalImageOutcome::Served(image_unavailable_response(
                        &row.path,
                        "header_read",
                        &error,
                    )),
                    None => LocalImageOutcome::Unavailable(error),
                }
            }
            error => LocalImageOutcome::Served(crate::media_io::image_render_error_response(
                &self.path.to_string_lossy(),
                error,
            )),
        }
    }

    async fn serve(
        &self,
        state: &ApiState,
        user_id: Uuid,
        q: &ImageQuery,
        request_headers: &HeaderMap,
        include_body: bool,
    ) -> LocalImageOutcome {
        let dims = match self.dimensions(state, q).await {
            Ok(dims) => dims,
            Err(error) => return self.header_error(error),
        };
        let plan = plan_render(dims, self.mime, q).unwrap_or(RenderPlan::Original);
        let etag_tag = effective_etag_tag(self.tag, plan);
        let cache_control = image_cache_control_for_query(q, self.tag);
        if let Some(response) = not_modified_image_response_with_cache_control(
            request_headers,
            &etag_tag,
            cache_control,
        ) {
            return LocalImageOutcome::Served(response);
        }

        let Some(key) = canonical_v2_cache_key(self.tag, plan) else {
            return self.original(&etag_tag, cache_control, include_body).await;
        };
        let mut retried = false;
        loop {
            match self
                .render_variant(state, user_id, &key, plan, include_body)
                .await
            {
                Ok(hit) => {
                    return LocalImageOutcome::Served(hit.into_image_response(
                        &etag_tag,
                        cache_control,
                        include_body,
                    ));
                }
                Err(SharedRenderError::NotFound { source_path }) => {
                    if source_path.as_deref() == Some(self.path) {
                        return LocalImageOutcome::Missing;
                    }
                    // The key identifies content shared by potentially distinct paths.
                    // Only our own path can authorize deletion of this row.
                    match probe_local_file(self.path).await {
                        LocalFileProbe::Missing => return LocalImageOutcome::Missing,
                        LocalFileProbe::Unavailable(error) => {
                            return LocalImageOutcome::Unavailable(error);
                        }
                        LocalFileProbe::File(_) if !retried => retried = true,
                        LocalFileProbe::File(_) => {
                            return LocalImageOutcome::Unavailable(io::Error::new(
                                ErrorKind::WouldBlock,
                                "Another image source failed during render retry",
                            ));
                        }
                    }
                }
                Err(SharedRenderError::Unavailable { kind, message }) if self.row.is_none() => {
                    return LocalImageOutcome::Unavailable(io::Error::new(kind, message));
                }
                Err(error) => {
                    return LocalImageOutcome::Served(shared_render_error_response(
                        &self.path.to_string_lossy(),
                        error,
                    ));
                }
            }
        }
    }

    async fn render_variant(
        &self,
        state: &ApiState,
        user_id: Uuid,
        key: &str,
        plan: RenderPlan,
        include_body: bool,
    ) -> Result<CachedVariantHit, SharedRenderError> {
        let path = self.path.to_path_buf();
        let source_mime = self.mime;
        render_or_fetch_cached_variant(
            state,
            user_id,
            key.to_owned(),
            plan.output_mime(source_mime),
            include_body,
            Some(path.clone()),
            move || {
                let source = read_image_source_for_render_blocking(&path)?;
                render_bytes_with_plan(source, source_mime, plan)
            },
        )
        .await
    }

    async fn original(
        &self,
        etag_tag: &str,
        cache_control: &'static str,
        include_body: bool,
    ) -> LocalImageOutcome {
        let size = self
            .row
            .and_then(|row| row.size)
            .and_then(|n| u64::try_from(n).ok());
        let (body, length) = if include_body {
            match stream_original(self.path, size).await {
                Ok(stream) => stream,
                Err(error)
                    if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::IsADirectory) =>
                {
                    return LocalImageOutcome::Missing;
                }
                Err(error) => return LocalImageOutcome::Unavailable(error),
            }
        } else {
            match probe_local_file(self.path).await {
                LocalFileProbe::File(meta) => (Body::empty(), size.unwrap_or(meta.len())),
                LocalFileProbe::Missing => return LocalImageOutcome::Missing,
                LocalFileProbe::Unavailable(error) => return LocalImageOutcome::Unavailable(error),
            }
        };
        let response = image_response_builder(self.mime, etag_tag, cache_control, Some(length))
            .body(body)
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
        LocalImageOutcome::Served(response)
    }
}

async fn stream_original(path: &FsPath, size: Option<u64>) -> io::Result<(Body, u64)> {
    let mut options = tokio::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(libc::O_NONBLOCK);
    #[cfg(not(unix))]
    if !tokio::fs::metadata(path).await?.is_file() {
        return Err(ErrorKind::NotFound.into());
    }
    let file = match options.open(path).await {
        Ok(file) => file,
        Err(error)
            if error.kind() != ErrorKind::NotFound
                && tokio::fs::metadata(path)
                    .await
                    .is_ok_and(|meta| !meta.is_file()) =>
        {
            return Err(ErrorKind::NotFound.into());
        }
        Err(error) => return Err(error),
    };
    let meta = file.metadata().await?;
    if !meta.is_file() {
        return Err(ErrorKind::NotFound.into());
    }
    let length = size.unwrap_or(meta.len());
    // Surface initial read errors before sending the 200 response.
    let mut stream = ReaderStream::with_capacity(file, 64 * 1024);
    let first = stream.next().await.transpose()?;
    let body = Body::from_stream(futures_util::stream::iter(first.map(Ok)).chain(stream));
    Ok((body, length))
}

fn backfill_dimensions(state: &ApiState, row: &ImageRow, (w, h): (u32, u32)) {
    let (Ok(width), Ok(height)) = (i32::try_from(w), i32::try_from(h)) else {
        return;
    };
    let db = state.db.clone();
    let id = row.id;
    let tag = row.tag.clone();
    let path = row.path.clone();
    tokio::spawn(async move {
        if let Err(error) =
            images::backfill_dimensions_if_missing(&db, id, &tag, &path, width, height).await
        {
            tracing::debug!(image_id = id, %error, "Cannot backfill image dimensions");
        }
    });
}

pub(super) struct ChapterImageAsset {
    pub(super) path: PathBuf,
    pub(super) tag: String,
}

pub(super) async fn serve_chapter_image(
    state: &ApiState,
    user_id: Uuid,
    item_id: i64,
    index: i32,
    q: &ImageQuery,
    request_headers: &HeaderMap,
    include_body: bool,
) -> AppResult<Option<Response>> {
    let Some(asset) = chapter_image_asset(state, item_id, index).await? else {
        return Ok(None);
    };
    let outcome = serve_local_image_file(
        state,
        user_id,
        &asset.path,
        &asset.tag,
        "image/jpeg",
        include_body,
        q,
        request_headers,
    )
    .await;
    Ok(match outcome {
        LocalImageOutcome::Served(response) => Some(response),
        LocalImageOutcome::Missing => None,
        LocalImageOutcome::Unavailable(error) => Some(image_unavailable_response(
            &asset.path.to_string_lossy(),
            "chapter_read",
            &error,
        )),
    })
}

pub(super) async fn chapter_image_asset(
    state: &ApiState,
    item_id: i64,
    index: i32,
) -> AppResult<Option<ChapterImageAsset>> {
    let Some(index) = usize::try_from(index).ok() else {
        return Ok(None);
    };
    let Some(item) = emby_db::repo::items::get_by_id(&state.db, item_id).await? else {
        return Ok(None);
    };
    let Some(chapter) = item
        .chapters
        .as_array()
        .and_then(|chapters| chapters.get(index))
    else {
        return Ok(None);
    };
    let Some(path) = chapter
        .get("ImagePath")
        .and_then(Value::as_str)
        .filter(|path| !path.is_empty())
    else {
        return Ok(None);
    };
    let path = PathBuf::from(path);
    let chapter_cache_dir = state
        .config
        .cache_dir
        .join("chapters")
        .join(item_id.to_string());
    if !path.starts_with(&chapter_cache_dir) {
        tracing::warn!(item_id = %item_id, path = %path.display(), "Ignoring chapter image outside its cache directory");
        return Ok(None);
    }
    let tag = chapter
        .get("ImageTag")
        .and_then(Value::as_str)
        .filter(|tag| !tag.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| stable_tag(&path.to_string_lossy()));
    Ok(Some(ChapterImageAsset { path, tag }))
}

pub(super) fn missing_image_response(
    owner_id: &str,
    image_type: &str,
    include_body: bool,
) -> Response {
    plain_image_error_response(
        StatusCode::NOT_FOUND,
        format!("{owner_id} does not have an image of type {image_type}"),
        include_body,
    )
}

pub(super) fn missing_owned_image_response_for_type(
    owner_type: &str,
    item_type: Option<&str>,
    owner_id: &str,
    image_type: &str,
    include_body: bool,
) -> Response {
    // Emby treats a Season folder with no artwork as an ordinary missing
    // image, while a playable item or empty collection keeps its historical
    // null-reference response for a missing Primary image.
    if owner_type == "Item"
        && item_type.is_some_and(|item_type| item_type.eq_ignore_ascii_case("Season"))
    {
        return missing_image_response(owner_id, image_type, include_body);
    }
    if image_type.eq_ignore_ascii_case("Primary") {
        unresolved_item_image_response(owner_id, include_body)
    } else {
        missing_image_response(owner_id, image_type, include_body)
    }
}

pub(super) fn unresolved_item_image_response(id: &str, include_body: bool) -> Response {
    let message = if is_well_formed_media_id(id) {
        "Object reference not set to an instance of an object.".to_string()
    } else {
        "Unrecognized Guid format.".to_string()
    };
    plain_image_error_response(StatusCode::INTERNAL_SERVER_ERROR, message, include_body)
}

pub(super) fn plain_image_error_response(
    status: StatusCode,
    message: String,
    include_body: bool,
) -> Response {
    let builder = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "text/plain")
        .header(header::CONTENT_LENGTH, message.len().to_string());
    if include_body {
        builder
            .body(Body::from(message))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
    } else {
        builder
            .body(Body::empty())
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
    }
}
