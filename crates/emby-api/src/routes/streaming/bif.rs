use super::*;

pub(super) fn serve_bif_bytes(bytes: Vec<u8>, headers: HeaderMap) -> Response {
    let plan = match RangePlan::from_headers(&headers, bytes.len() as u64) {
        Ok(plan) => plan,
        Err(error) => return error.into_response(),
    };
    let body = match plan.start {
        Some(start) => Body::from(
            axum::body::Bytes::from(bytes).slice(start as usize..(start + plan.length) as usize),
        ),
        None => Body::from(bytes),
    };
    plan.response("application/octet-stream", body)
}

pub(super) async fn video_index_bif(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
    RawQuery(raw_query): RawQuery,
    headers: HeaderMap,
) -> Response {
    let width = match crate::query::parse_emby_optional_i32_query_parameter(
        raw_query.as_deref(),
        "Width",
    ) {
        Ok(width) => width,
        Err(error) => return error.into_response(),
    };
    let asset = crate::bif::accessible_bif_asset(&state, auth.user_id, &id, width).await;
    match asset {
        Ok(Some(asset)) => {
            let path = asset.bif_path.to_string_lossy().to_string();
            serve_file_with_range(&path, "application/octet-stream", headers).await
        }
        Ok(None) => serve_bif_bytes(crate::bif::empty_bif_bytes(), headers),
        Err(error) => error.into_response(),
    }
}
