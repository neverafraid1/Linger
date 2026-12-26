use super::*;

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
pub(super) struct RemoteSubtitleQuery {
    media_source_id: Option<String>,
    is_perfect_match: Option<bool>,
    is_forced: Option<bool>,
    is_hearing_impaired: Option<bool>,
}

async fn require_subtitle_downloading(state: &ApiState, user_id: Uuid) -> AppResult<()> {
    if let Some(user_name) =
        crate::routes::access::policy_denied_user_name(state, user_id, "EnableSubtitleDownloading")
            .await?
    {
        return Err(AppError::Forbidden(format!(
            "User {user_name} does not have access to SubtitleDownloading feature."
        )));
    }
    Ok(())
}

pub(super) async fn download_remote_subtitle(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((id, subtitle_id)): Path<(String, String)>,
    Query(q): Query<RemoteSubtitleQuery>,
) -> AppResult<impl IntoResponse> {
    require_subtitle_downloading(&state, auth.user_id).await?;
    let item_id = parse_media_id(&id).ok_or_else(|| AppError::PlainText {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: "Unrecognized Guid format.".into(),
    })?;
    // Emby validates the provider identifier before resolving a requested
    // media source. Clients rely on this precedence: an invalid provider id
    // returns the provider's legacy plain-text error even when MediaSourceId
    // is stale or absent.
    if !valid_remote_subtitle_id(&subtitle_id) || !opensubtitles_is_configured(&state).await {
        return Err(unavailable_remote_subtitle_error());
    }
    let row = require_item_media_source_access(
        &state,
        auth.user_id,
        item_id,
        q.media_source_id.as_deref(),
    )
    .await?;
    let client = build_opensubtitles_client(&state).await?;
    let downloaded = client.download(&subtitle_id).await?;
    let (path, next_index) = save_managed_subtitle(
        &state,
        row.id,
        ManagedSubtitle {
            data: &downloaded.data,
            display_title: &downloaded.file_name,
            format: &downloaded.format,
            language: "und",
            is_forced: q.is_forced.unwrap_or(false),
            is_hearing_impaired: q.is_hearing_impaired.unwrap_or(false),
        },
    )
    .await?;

    Ok(Json(json!({
        "Result": "Success",
        "ItemId": row.id.to_string(),
        "MediaSourceId": q.media_source_id.unwrap_or_else(|| row.id.to_string()),
        "SubtitleStreamIndex": next_index,
        "Path": path.to_string_lossy(),
    })))
}

pub(super) async fn download_provider_subtitle(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(subtitle_id): Path<String>,
) -> AppResult<Response> {
    require_subtitle_downloading(&state, auth.user_id).await?;
    if !valid_remote_subtitle_id(&subtitle_id) || !opensubtitles_is_configured(&state).await {
        return Err(unavailable_remote_subtitle_error());
    }
    let client = build_opensubtitles_client(&state).await?;
    let downloaded = client.download(&subtitle_id).await?;
    let mime = subtitle_mime(&downloaded.format);
    let file_name = sanitize_attachment_filename(&downloaded.file_name);
    let response = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, mime)
        .header(
            header::CONTENT_DISPOSITION,
            format!("attachment; filename=\"{file_name}\""),
        )
        .body(Body::from(downloaded.data))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    Ok(response)
}

pub(super) async fn search_remote_subtitles(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((id, language)): Path<(String, String)>,
    Query(q): Query<RemoteSubtitleQuery>,
) -> AppResult<impl IntoResponse> {
    let item_id =
        parse_media_id(&id).ok_or_else(|| AppError::ValidationError("Invalid item ID".into()))?;
    let row = require_item_media_source_access(
        &state,
        auth.user_id,
        item_id,
        q.media_source_id.as_deref(),
    )
    .await?;
    if !opensubtitles_is_configured(&state).await {
        return Ok(Json(Vec::<Value>::new()));
    }
    let provider_ids = row.provider_ids.as_object();
    let client = build_opensubtitles_client(&state).await?;
    let languages = emby_language_to_opensubtitles(&language);
    let results = client
        .search(OpenSubtitlesSearch {
            query: Some(row.name.clone()),
            languages: Some(languages),
            imdb_id: provider_ids
                .and_then(|p| p.get("Imdb").or_else(|| p.get("IMDb")))
                .and_then(|v| v.as_str())
                .map(String::from),
            tmdb_id: provider_ids
                .and_then(|p| p.get("Tmdb").or_else(|| p.get("TMDB")))
                .and_then(|v| v.as_str())
                .map(String::from),
            season_number: row.parent_index_number,
            episode_number: row.index_number,
        })
        .await?;

    let filtered: Vec<Value> = results
        .into_iter()
        .filter(|r| {
            if let Some(v) = q.is_forced
                && r.get("IsForced").and_then(|v| v.as_bool()).unwrap_or(false) != v
            {
                return false;
            }
            if let Some(v) = q.is_hearing_impaired
                && r.get("IsHearingImpaired")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false)
                    != v
            {
                return false;
            }
            if let Some(v) = q.is_perfect_match
                && r.get("IsPerfectMatch")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false)
                    != v
            {
                return false;
            }
            true
        })
        .collect();

    Ok(Json(filtered))
}

async fn build_opensubtitles_client(state: &ApiState) -> AppResult<OpenSubtitlesClient> {
    let rt = state.runtime_config.read().await;
    OpenSubtitlesClient::new(OpenSubtitlesConfig {
        api_key: non_empty_config_value(rt.opensubtitles_api_key.clone()).unwrap_or_default(),
        username: non_empty_config_value(rt.opensubtitles_username.clone()),
        password: non_empty_config_value(rt.opensubtitles_password.clone()),
        http_proxy: rt.http_proxy.clone(),
    })
}

async fn opensubtitles_is_configured(state: &ApiState) -> bool {
    let rt = state.runtime_config.read().await;
    if non_empty_config_value(rt.opensubtitles_api_key.clone()).is_some() {
        return true;
    }
    let username = non_empty_config_value(rt.opensubtitles_username.clone());
    let password = non_empty_config_value(rt.opensubtitles_password.clone());
    username.is_some() && password.is_some()
}

pub(super) fn unavailable_remote_subtitle_error() -> AppError {
    // Current Emby returns this plain 500 when no subtitle provider can resolve
    // a requested remote subtitle. Do not leak Linlang's provider credentials.
    AppError::PlainText {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: "Index was outside the bounds of the array.".into(),
    }
}

pub(super) fn valid_remote_subtitle_id(subtitle_id: &str) -> bool {
    let file_id = subtitle_id
        .strip_prefix("opensubtitles:")
        .or_else(|| subtitle_id.strip_prefix("opensubtitles-xmlrpc:"))
        .unwrap_or(subtitle_id);
    !file_id.is_empty() && file_id.bytes().all(|byte| byte.is_ascii_digit())
}

fn emby_language_to_opensubtitles(language: &str) -> String {
    match language.to_lowercase().as_str() {
        "chi" | "zho" | "zh" | "zh-cn" | "chs" => "zh-cn".into(),
        "zht" | "zh-tw" | "cht" => "zh-tw".into(),
        "eng" | "en" | "en-us" => "en".into(),
        "jpn" | "ja" => "ja".into(),
        "kor" | "ko" => "ko".into(),
        "fre" | "fra" | "fr" => "fr".into(),
        "ger" | "deu" | "de" => "de".into(),
        other => other.to_string(),
    }
}
