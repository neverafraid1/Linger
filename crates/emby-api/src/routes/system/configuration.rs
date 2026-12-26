use super::*;
use emby_core::config::HARDWARE_TOGGLE;

pub(super) async fn get_configuration(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
) -> AppResult<impl IntoResponse> {
    // Emby permits authenticated users to call this endpoint but returns an
    // empty configuration object unless the caller can manage the server.
    if !auth.is_admin {
        return Ok(Json(json!({})));
    }
    let port = state.config.server_port as i64;

    // 读取运行时配置
    let rt = state.runtime_config.read().await;
    let server_name = rt
        .server_name
        .clone()
        .unwrap_or_else(|| DEFAULT_SERVER_NAME.to_string());
    let metadata_lang = rt
        .preferred_metadata_language
        .clone()
        .unwrap_or_else(|| "zh-CN".into());
    let metadata_country = rt
        .metadata_country_code
        .clone()
        .unwrap_or_else(|| "US".into());
    let playback_track_preferences = rt.playback_track_preferences.clone();
    drop(rt);

    // 从数据库读取其他持久化配置
    let db_settings = emby_db::repo::settings::get_all(&state.db).await?;
    let hardware = resolved_hardware_acceleration_setting(&db_settings);
    let playback_track_preferences = db_settings
        .get(PLAYBACK_TRACK_PREFERENCES_SETTING_KEY)
        .map(String::as_str)
        .map(PlaybackTrackPreferences::from_json_str)
        .unwrap_or(playback_track_preferences);

    let bool_setting =
        |key: &str, default: bool| db_settings.get(key).map(|v| v == "true").unwrap_or(default);
    let num_setting = |key: &str, default: i64| {
        db_settings
            .get(key)
            .and_then(|v| v.parse::<i64>().ok())
            .unwrap_or(default)
    };
    let str_setting = |key: &str, default: &str| {
        db_settings
            .get(key)
            .cloned()
            .unwrap_or_else(|| default.to_string())
    };
    let log_level = db_settings
        .get("log_level")
        .and_then(|value| normalize_log_level(value).ok())
        .unwrap_or("info")
        .to_ascii_uppercase();
    let list_setting = |key: &str, default: Vec<&str>| {
        db_settings
            .get(key)
            .map(|v| {
                v.split(',')
                    .filter(|s| !s.is_empty())
                    .map(String::from)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_else(|| default.into_iter().map(String::from).collect())
    };
    let public_port = num_setting("public_port", port);
    Ok(Json(json!({
        "EnableUPnP": false,
        "PublicPort": public_port,
        "PublicHttpsPort": num_setting("public_https_port", 8920),
        "HttpServerPortNumber": port,
        "HttpsPortNumber": num_setting("https_port_number", 8920),
        "EnableHttps": bool_setting("enable_https", false),
        "IsPortAuthorized": true,
        "AutoRunWebApp": bool_setting("auto_run_web_app", true),
        "EnableRemoteAccess": bool_setting("enable_remote_access", true),
        "LogAllQueryTimes": bool_setting("log_all_query_times", false),
        "DisableOutgoingIPv6": bool_setting("disable_outgoing_ipv6", false),
        "EnableCaseSensitiveItemIds": bool_setting("enable_case_sensitive_item_ids", true),
        "PreferredMetadataLanguage": metadata_lang,
        "MetadataCountryCode": metadata_country,
        "SortRemoveWords": list_setting("sort_remove_words", vec!["the", "a", "an", "das", "der", "el", "la"]),
        "LibraryMonitorDelaySeconds": num_setting("library_monitor_delay_seconds", 90),
        "EnableDashboardResponseCaching": bool_setting("enable_dashboard_response_caching", true),
        "ImageSavingConvention": str_setting("image_saving_convention", "Compatible"),
        "EnableAutomaticRestart": bool_setting("enable_automatic_restart", false),
        "ServerName": server_name,
        "PreferredDetectedRemoteAddressFamily": str_setting("preferred_detected_remote_address_family", "InterNetwork"),
        "UICulture": str_setting("ui_culture", "zh-CN"),
        "RemoteClientBitrateLimit": num_setting("remote_client_bitrate_limit", 0),
        "LocalNetworkSubnets": list_setting("local_network_subnets", vec![]),
        "LocalNetworkAddresses": list_setting("local_network_addresses", vec![]),
        "EnableExternalContentInSuggestions": bool_setting("enable_external_content_in_suggestions", false),
        "RequireHttps": bool_setting("require_https", false),
        "IsBehindProxy": bool_setting("is_behind_proxy", false),
        "RemoteIPFilter": list_setting("remote_ip_filter", vec![]),
        "IsRemoteIPFilterBlacklist": bool_setting("is_remote_ip_filter_blacklist", false),
        "ImageExtractionTimeoutMs": num_setting("image_extraction_timeout_ms", 0),
        "PathSubstitutions": [],
        "UninstalledPlugins": ["MovieDb.dll", "CoverArt.dll", "Lastfm.dll", "EmbyIcons.dll"],
        "CollapseVideoFolders": bool_setting("collapse_video_folders", false),
        "EnableOriginalTrackTitles": bool_setting("enable_original_track_titles", false),
        "VacuumDatabaseOnStartup": bool_setting("vacuum_database_on_startup", false),
        "SimultaneousStreamLimit": num_setting("simultaneous_stream_limit", 0),
        "MaxConcurrentTranscodes": num_setting(
            "max_concurrent_transcodes",
            DEFAULT_MAX_CONCURRENT_TRANSCODES as i64,
        ),
        "ImageRenderConcurrency": num_setting(
            "image_render_concurrency",
            default_image_render_concurrency() as i64,
        ),
        "ItemDetailCacheLimit": num_setting(
            "item_detail_cache_limit",
            DEFAULT_ITEM_DETAIL_CACHE_LIMIT as i64,
        ),
        "ItemDtoConcurrency": num_setting(
            "item_dto_concurrency",
            default_item_dto_concurrency() as i64,
        ),
        "PasswordVerificationConcurrency": num_setting(
            "password_verification_concurrency",
            default_password_verification_concurrency() as i64,
        ),
        "DatabaseMaxConnections": num_setting(
            "database_max_connections",
            i64::from(state.config.database_max_connections),
        ),
        "ActiveDatabaseMaxConnections": i64::from(state.config.database_max_connections),
        "DatabaseMaxConnectionsEnvOverride": database_max_connections_env_override().is_some(),
        "HardwareAcceleration": hardware,
        "EnableHardwareEncoding": hardware != "none",
        "AllowHwTranscodeSoftwareFallback": bool_setting(
            "configuration_section_Encoding_AllowHwTranscodeSoftwareFallback",
            false,
        ),
        "EnableSubtitleExtraction": bool_setting(
            "configuration_section_Encoding_EnableSubtitleExtraction",
            false,
        ),
        "EnableOnTheFlyAttachmentExtraction": bool_setting(
            "configuration_section_Encoding_EnableOnTheFlyAttachmentExtraction",
            false,
        ),
        "EnableLanDiscovery": bool_setting("discovery_enabled", true),
        "LanDiscoveryAdvertiseUrl": str_setting("discovery_advertise_url", ""),
        "ScanDeleteProtectMinItems": num_setting(
            "scan_delete_protect_min_items",
            DEFAULT_SCAN_DELETE_PROTECT_MIN_ITEMS as i64,
        ),
        "ScanDeleteProtectMaxRatioPercent": num_setting(
            "scan_delete_protect_max_ratio_percent",
            DEFAULT_SCAN_DELETE_PROTECT_MAX_RATIO_PERCENT as i64,
        ),
        "DatabaseCacheSizeMB": num_setting("database_cache_size_mb", 128),
        "EnableSqLiteMmio": bool_setting("enable_sqlite_mmio", false),
        "PlaylistsUpgradedToM3U": bool_setting("playlists_upgraded_to_m3u", true),
        "ImageExtractorUpgraded1": bool_setting("image_extractor_upgraded1", true),
        "EnablePeopleLetterSubFolders": bool_setting("enable_people_letter_sub_folders", true),
        "OptimizeDatabaseOnShutdown": bool_setting("optimize_database_on_shutdown", true),
        "DatabaseAnalysisLimit": num_setting("database_analysis_limit", 400),
        "MaxLibraryDatabaseConnections": num_setting("max_library_database_connections", 5),
        "MaxAuthDbConnections": num_setting("max_auth_db_connections", 5),
        "MaxOtherDbConnections": num_setting("max_other_db_connections", 3),
        "DisableAsyncIO": bool_setting("disable_async_io", false),
        "MigratedToUserItemShares8": bool_setting("migrated_to_user_item_shares8", true),
        "MigratedLibraryOptionsToDb": bool_setting("migrated_library_options_to_db", true),
        "AllowLegacyLocalNetworkPassword": bool_setting("allow_legacy_local_network_password", false),
        "EnableSavedMetadataForPeople": bool_setting("enable_saved_metadata_for_people", false),
        "TvChannelsRefreshed": bool_setting("tv_channels_refreshed", true),
        "ProxyHeaderMode": str_setting("proxy_header_mode", "AllAddresses"),
        "IsInMaintenanceMode": bool_setting("is_in_maintenance_mode", false),
        "EnableDebugLevelLogging": bool_setting("enable_debug_level_logging", false),
        "LogLevel": log_level,
        "EnableAutoUpdate": bool_setting("enable_auto_update", true),
        "LogFileRetentionDays": num_setting("log_file_retention_days", 3),
        "RunAtStartup": bool_setting("run_at_startup", true),
        "IsStartupWizardCompleted": true,
        "PlaybackTrackPreferences": playback_track_preferences
    })))
}

pub(super) async fn get_metadata_provider_settings(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
) -> AppResult<Json<emby_dto::admin::MetadataProviderSettings>> {
    require_server_feature(&state, &auth, "ManageServer").await?;
    let settings = emby_db::repo::settings::get_all(&state.db).await?;
    let tmdb = configured_secret(&settings, "tmdb_api_key");
    let tvdb = configured_secret(&settings, "tvdb_api_key");
    let fanart = configured_secret(&settings, "fanart_api_key");
    let bangumi = configured_secret(&settings, "bangumi_access_token");
    let opensubtitles = configured_secret(&settings, "opensubtitles_api_key");
    let opensubtitles_password = configured_secret(&settings, "opensubtitles_password");
    let opensubtitles_username = configured_secret(&settings, "opensubtitles_username");
    let configured_username = opensubtitles_username.is_some();
    Ok(Json(emby_dto::admin::MetadataProviderSettings {
        tmdb_api_key: masked_secret(&tmdb).map(str::to_owned),
        tmdb_api_key_configured: tmdb.is_some(),
        tvdb_api_key: masked_secret(&tvdb).map(str::to_owned),
        tvdb_api_key_configured: tvdb.is_some(),
        fanart_api_key: masked_secret(&fanart).map(str::to_owned),
        fanart_api_key_configured: fanart.is_some(),
        bangumi_access_token: masked_secret(&bangumi).map(str::to_owned),
        bangumi_access_token_configured: bangumi.is_some(),
        open_subtitles_api_key: masked_secret(&opensubtitles).map(str::to_owned),
        open_subtitles_api_key_configured: opensubtitles.is_some(),
        open_subtitles_username: opensubtitles_username.unwrap_or_default(),
        open_subtitles_username_configured: configured_username,
        open_subtitles_password: masked_secret(&opensubtitles_password).map(str::to_owned),
        open_subtitles_password_configured: opensubtitles_password.is_some(),
        http_proxy: settings.get("http_proxy").cloned().unwrap_or_default(),
    }))
}

pub(super) fn stage_bounded_i64(
    body: &Value,
    db_updates: &mut Vec<(&'static str, Option<String>)>,
    key: &'static str,
    field: &str,
    min: i64,
    max: i64,
) -> AppResult<Option<i64>> {
    let Some(value) = body.get(field).and_then(Value::as_i64) else {
        return Ok(None);
    };
    if !(min..=max).contains(&value) {
        return Err(AppError::ValidationError(format!(
            "{field} must be between {min} and {max}"
        )));
    }
    db_updates.push((key, Some(value.to_string())));
    Ok(Some(value))
}

fn stage_playback_track_preferences(
    body: &Value,
    db_updates: &mut Vec<(&'static str, Option<String>)>,
) -> AppResult<()> {
    let Some(raw) = body.get("PlaybackTrackPreferences") else {
        return Ok(());
    };
    if raw.is_null() {
        return Ok(());
    }
    if !raw.is_object() {
        return Err(AppError::ValidationError(
            "PlaybackTrackPreferences must be a JSON object".into(),
        ));
    }
    let prefs = PlaybackTrackPreferences::from_json_value(raw);
    let encoded = serde_json::to_string(&prefs).map_err(|error| {
        AppError::InternalError(format!(
            "Failed to serialize PlaybackTrackPreferences: {error}"
        ))
    })?;
    db_updates.push((PLAYBACK_TRACK_PREFERENCES_SETTING_KEY, Some(encoded)));
    Ok(())
}

fn hardware_preference(
    explicit: Option<&str>,
    toggle: Option<bool>,
    current: &str,
) -> AppResult<Option<&'static str>> {
    use emby_core::config::normalize_hardware_acceleration;
    if let Some(raw) = explicit {
        let normalized = normalize_hardware_acceleration(raw);
        if normalized == "none" && !raw.trim().eq_ignore_ascii_case("none") {
            return Err(AppError::ValidationError(
                "Invalid HardwareAcceleration".into(),
            ));
        }
        return Ok(Some(normalized));
    }
    let selected = normalize_hardware_acceleration(current);
    Ok(toggle.map(|enabled| match (enabled, selected) {
        (false, _) => "none",
        (true, "none") => "auto",
        (true, backend) => backend,
    }))
}

/// Both Emby configuration endpoints commit the same encoding preferences.
/// Keep all live changes behind the successful batch write.
async fn commit_configuration(
    state: &ApiState,
    mut updates: Vec<(&str, Option<&str>)>,
    explicit: Option<&str>,
) -> AppResult<()> {
    let toggle = updates
        .iter()
        .find(|(key, _)| *key == HARDWARE_TOGGLE)
        .and_then(|(_, value)| *value)
        .map(|raw| raw == "true");
    let hardware = hardware_preference(
        explicit,
        toggle,
        &state.runtime_config.read().await.hardware_acceleration,
    )?;
    if let Some(preference) = hardware {
        updates.retain(|(key, _)| *key != HARDWARE_TOGGLE);
        updates.push(("hardware_acceleration", Some(preference)));
        updates.push((
            HARDWARE_TOGGLE,
            Some(if preference == "none" {
                "false"
            } else {
                "true"
            }),
        ));
    }
    emby_db::repo::settings::apply_batch(&state.db, &updates).await?;
    {
        let mut rt = state.runtime_config.write().await;
        for (key, value) in updates {
            rt.apply_setting(key, value);
        }
    }
    if let Some(preference) = hardware {
        state
            .transcode_manager
            .refresh_hardware_acceleration(preference)
            .await;
    }
    Ok(())
}

// Keep optional Emby fields typed. Omitted or differently typed fields
// leave the stored value intact, including in a partial client update.
fn stage_plain_settings(body: &Value, updates: &mut Vec<(&'static str, Option<String>)>) {
    for (field, key) in [
        ("UICulture", "ui_culture"),
        ("LoginDisclaimer", "login_disclaimer"),
        ("CustomCss", "custom_css"),
        ("CachePath", "cache_path"),
        ("ProxyHeaderMode", "proxy_header_mode"),
        ("PreferredMetadataLanguage", "preferred_metadata_language"),
        ("MetadataCountryCode", "metadata_country_code"),
    ] {
        if let Some(value) = body.get(field).and_then(Value::as_str) {
            updates.push((key, Some(value.to_owned())));
        }
    }
    for (field, key) in [
        ("EnableHardwareEncoding", HARDWARE_TOGGLE),
        (
            "AllowHwTranscodeSoftwareFallback",
            "configuration_section_Encoding_AllowHwTranscodeSoftwareFallback",
        ),
        (
            "EnableSubtitleExtraction",
            "configuration_section_Encoding_EnableSubtitleExtraction",
        ),
        (
            "EnableOnTheFlyAttachmentExtraction",
            "configuration_section_Encoding_EnableOnTheFlyAttachmentExtraction",
        ),
        ("EnableLanDiscovery", "discovery_enabled"),
        ("EnableRemoteAccess", "enable_remote_access"),
        ("IsBehindProxy", "is_behind_proxy"),
        (
            "EnableCaseSensitiveItemIds",
            "enable_case_sensitive_item_ids",
        ),
        ("DownloadImagesInAdvance", "download_images_in_advance"),
        ("SaveLocalMetadata", "save_local_metadata"),
    ] {
        if let Some(value) = body.get(field).and_then(Value::as_bool) {
            updates.push((key, Some(value.to_string())));
        }
    }
    for (field, key) in [
        ("PublicPort", "public_port"),
        ("RemoteClientBitrateLimit", "remote_client_bitrate_limit"),
        (
            "LibraryMonitorDelaySeconds",
            "library_monitor_delay_seconds",
        ),
        ("SimultaneousStreamLimit", "simultaneous_stream_limit"),
    ] {
        if let Some(value) = body.get(field).and_then(Value::as_i64) {
            updates.push((key, Some(value.to_string())));
        }
    }
    for (field, key) in [
        ("LocalNetworkSubnets", "local_network_subnets"),
        ("LocalNetworkAddresses", "local_network_addresses"),
        ("RemoteIPFilter", "remote_ip_filter"),
        ("SortRemoveWords", "sort_remove_words"),
    ] {
        if let Some(value) = body.get(field).and_then(Value::as_array) {
            updates.push((
                key,
                Some(
                    value
                        .iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(","),
                ),
            ));
        }
    }
}

fn stage_provider_settings(body: &Value, updates: &mut Vec<(&'static str, Option<String>)>) {
    for (field, key) in [
        ("TmdbApiKey", "tmdb_api_key"),
        ("TvdbApiKey", "tvdb_api_key"),
        ("FanartApiKey", "fanart_api_key"),
        ("BangumiAccessToken", "bangumi_access_token"),
        ("OpenSubtitlesApiKey", "opensubtitles_api_key"),
        ("OpenSubtitlesPassword", "opensubtitles_password"),
    ] {
        if let Some(raw) = body.get(field).and_then(Value::as_str)
            && !raw.contains("***")
        {
            let trimmed = raw.trim();
            let value = if field == "OpenSubtitlesPassword" {
                raw
            } else {
                trimmed
            };
            updates.push((key, (!trimmed.is_empty()).then(|| value.to_owned())));
        }
    }
    if let Some(username) = body.get("OpenSubtitlesUsername").and_then(Value::as_str) {
        updates.push(("opensubtitles_username", Some(username.trim().to_owned())));
    }
}

struct StagedConfigurationUpdates {
    db_updates: Vec<(&'static str, Option<String>)>,
    branding_updated: bool,
    log_level: Option<&'static str>,
    max_concurrent_transcodes: Option<usize>,
    image_render_concurrency: Option<usize>,
    item_detail_cache_limit: Option<usize>,
    item_dto_concurrency: Option<usize>,
    password_verification_concurrency: Option<usize>,
}

fn apply_optional_limit(limit: Option<usize>, setting: &'static str, apply: impl FnOnce(usize)) {
    if let Some(limit) = limit {
        apply(limit);
        tracing::info!(setting, limit, "Runtime limit updated live via admin UI");
    }
}

impl StagedConfigurationUpdates {
    fn apply_live_limits(self, state: &ApiState) -> AppResult<()> {
        if let Some(level) = self.log_level {
            state
                .set_log_level(level)
                .map_err(AppError::ValidationError)?;
            tracing::info!(log_level = level, "Log level updated via admin UI");
        }
        apply_optional_limit(
            self.max_concurrent_transcodes,
            "max_concurrent_transcodes",
            |limit| state.transcode_manager.set_max_concurrent(limit),
        );
        apply_optional_limit(
            self.image_render_concurrency,
            "image_render_concurrency",
            |limit| state.set_image_render_concurrency(limit),
        );
        apply_optional_limit(
            self.item_detail_cache_limit,
            "item_detail_cache_limit",
            |limit| state.set_item_detail_cache_limit(limit),
        );
        apply_optional_limit(self.item_dto_concurrency, "item_dto_concurrency", |limit| {
            state.set_item_dto_concurrency(limit)
        });
        apply_optional_limit(
            self.password_verification_concurrency,
            "password_verification_concurrency",
            |limit| state.set_password_verification_concurrency(limit),
        );
        Ok(())
    }
}

fn stage_network_url_settings(
    body: &Value,
    db_updates: &mut Vec<(&'static str, Option<String>)>,
) -> AppResult<()> {
    if let Some(proxy) = body.get("HttpProxy").and_then(Value::as_str) {
        let proxy = proxy.trim();
        if !proxy.is_empty() {
            reqwest::Proxy::all(proxy).map_err(|error| {
                AppError::ValidationError(format!("Invalid HTTP proxy URL: {error}"))
            })?;
        }
        db_updates.push(("http_proxy", Some(proxy.to_owned())));
    }
    if let Some(url) = body.get("LanDiscoveryAdvertiseUrl").and_then(Value::as_str) {
        let url = url.trim().trim_end_matches('/');
        if !url.is_empty() && !url.starts_with("http://") && !url.starts_with("https://") {
            return Err(AppError::ValidationError(
                "LanDiscoveryAdvertiseUrl must start with http:// or https://".into(),
            ));
        }
        db_updates.push((
            "discovery_advertise_url",
            (!url.is_empty()).then(|| url.to_owned()),
        ));
    }
    Ok(())
}

fn stage_configuration_updates(
    state: &ApiState,
    body: &Value,
) -> AppResult<StagedConfigurationUpdates> {
    let mut db_updates: Vec<(&'static str, Option<String>)> = Vec::new();

    if let Some(name) = body.get("ServerName").and_then(Value::as_str) {
        let name = name.trim();
        if name.is_empty() {
            return Err(AppError::ValidationError(
                "ServerName cannot be empty".into(),
            ));
        }
        db_updates.push(("server_name", Some(name.to_owned())));
    }

    let log_level = match body.get("LogLevel").and_then(Value::as_str) {
        Some(raw) => {
            let level = state
                .validate_log_level(raw)
                .map_err(AppError::ValidationError)?;
            db_updates.push(("log_level", Some(level.to_ascii_uppercase())));
            Some(level)
        }
        None => None,
    };

    let max_concurrent_transcodes = stage_bounded_i64(
        body,
        &mut db_updates,
        "max_concurrent_transcodes",
        "MaxConcurrentTranscodes",
        1,
        MAX_CONCURRENT_TRANSCODES_LIMIT as i64,
    )?
    .map(|value| value as usize);
    let image_render_concurrency = stage_bounded_i64(
        body,
        &mut db_updates,
        "image_render_concurrency",
        "ImageRenderConcurrency",
        1,
        MAX_IMAGE_RENDER_CONCURRENCY as i64,
    )?
    .map(|value| value as usize);
    let item_detail_cache_limit = stage_bounded_i64(
        body,
        &mut db_updates,
        "item_detail_cache_limit",
        "ItemDetailCacheLimit",
        MIN_ITEM_DETAIL_CACHE_LIMIT as i64,
        MAX_ITEM_DETAIL_CACHE_LIMIT as i64,
    )?
    .map(|value| value as usize);
    let item_dto_concurrency = stage_bounded_i64(
        body,
        &mut db_updates,
        "item_dto_concurrency",
        "ItemDtoConcurrency",
        1,
        MAX_ITEM_DTO_CONCURRENCY as i64,
    )?
    .map(|value| value as usize);
    let password_verification_concurrency = stage_bounded_i64(
        body,
        &mut db_updates,
        "password_verification_concurrency",
        "PasswordVerificationConcurrency",
        1,
        MAX_PASSWORD_VERIFICATION_CONCURRENCY as i64,
    )?
    .map(|value| value as usize);
    stage_bounded_i64(
        body,
        &mut db_updates,
        "database_max_connections",
        "DatabaseMaxConnections",
        i64::from(MIN_DATABASE_MAX_CONNECTIONS),
        i64::from(MAX_DATABASE_MAX_CONNECTIONS),
    )?;
    stage_bounded_i64(
        body,
        &mut db_updates,
        "log_file_retention_days",
        "LogFileRetentionDays",
        1,
        90,
    )?;

    stage_network_url_settings(body, &mut db_updates)?;

    stage_bounded_i64(
        body,
        &mut db_updates,
        "scan_delete_protect_min_items",
        "ScanDeleteProtectMinItems",
        0,
        1_000_000,
    )?;
    stage_bounded_i64(
        body,
        &mut db_updates,
        "scan_delete_protect_max_ratio_percent",
        "ScanDeleteProtectMaxRatioPercent",
        0,
        100,
    )?;

    stage_playback_track_preferences(body, &mut db_updates)?;
    stage_plain_settings(body, &mut db_updates);
    stage_provider_settings(body, &mut db_updates);

    let branding_updated = body
        .get("LoginDisclaimer")
        .and_then(Value::as_str)
        .is_some()
        || body.get("CustomCss").and_then(Value::as_str).is_some();

    Ok(StagedConfigurationUpdates {
        db_updates,
        branding_updated,
        log_level,
        max_concurrent_transcodes,
        image_render_concurrency,
        item_detail_cache_limit,
        item_dto_concurrency,
        password_verification_concurrency,
    })
}

pub(super) async fn update_configuration(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Json(body): Json<Value>,
) -> AppResult<impl IntoResponse> {
    require_server_feature(&state, &auth, "ManageServer").await?;
    let _config_guard = state.system_config_update_lock.lock().await;

    let staged = stage_configuration_updates(&state, &body)?;

    let batch_refs: Vec<(&str, Option<&str>)> = staged
        .db_updates
        .iter()
        .map(|(key, value)| (*key, value.as_deref()))
        .collect();
    commit_configuration(
        &state,
        batch_refs,
        body.get("HardwareAcceleration").and_then(Value::as_str),
    )
    .await?;
    if staged.branding_updated {
        crate::routes::misc::invalidate_branding_cache(&state);
    }

    staged.apply_live_limits(&state)?;

    Ok(StatusCode::NO_CONTENT)
}

pub(super) fn config_section_defaults(key: &str) -> Option<Value> {
    match key {
        "Metadata" => Some(json!({
            "UseFileCreationTimeForDateAdded": true
        })),
        "Encoding" => Some(json!({
            "EncodingThreadCount": -1,
            "ExtractionThreadCount": 1,
            "DownMixAudioBoost": 2,
            "EnableThrottling": false,
            "ThrottleBufferSize": 120,
            "ThrottleHysteresis": 8,
            "ThrottlingMethod": "ByStreamBufferSize",
            "H264Crf": 23,
            "EnableHardwareEncoding": false,
            "AllowHwTranscodeSoftwareFallback": false,
            "EnableSubtitleExtraction": false,
            "EnableOnTheFlyAttachmentExtraction": false,
            "CodecConfigurations": [],
            "HardwareAccelerationMode": 1,
            "EnableHardwareToneMapping": false,
            "EnableSoftwareToneMapping": false,
            "TranscodingMaxWidth": 0,
            "EnableHevcEncoding": false
        })),
        _ => None,
    }
}

pub(super) fn config_section_setting_key(section: &str, field: &str) -> String {
    format!("configuration_section_{section}_{field}")
}

pub(super) fn config_value_matches_default(default: &Value, value: &Value) -> bool {
    match default {
        Value::Null => true,
        Value::Bool(_) => value.is_boolean(),
        Value::Number(_) => value.is_number(),
        Value::String(_) => value.is_string(),
        Value::Array(_) => value.is_array(),
        Value::Object(_) => value.is_object(),
    }
}

async fn read_config_section(state: &ApiState, key: &str) -> AppResult<Value> {
    let mut section = config_section_defaults(key).ok_or_else(|| AppError::PlainText {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: "Sequence contains no matching element".into(),
    })?;
    let settings = emby_db::repo::settings::get_all(&state.db).await?;
    let Some(fields) = section.as_object_mut() else {
        return Ok(section);
    };
    for (field, value) in fields.iter_mut() {
        let setting_key = config_section_setting_key(key, field);
        let Some(raw) = settings.get(&setting_key) else {
            continue;
        };
        let stored = match serde_json::from_str::<Value>(raw) {
            Ok(stored) => stored,
            Err(error) => {
                tracing::warn!(
                    section = key,
                    field = %field,
                    setting_key = %setting_key,
                    %error,
                    "Ignoring malformed JSON in configuration section setting"
                );
                continue;
            }
        };
        if config_value_matches_default(value, &stored) {
            *value = stored;
        }
    }
    if key == "Encoding" {
        fields.insert(
            "EnableHardwareEncoding".into(),
            Value::Bool(resolved_hardware_acceleration_setting(&settings) != "none"),
        );
    }
    Ok(section)
}

pub(super) async fn get_config_section(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(key): Path<String>,
) -> AppResult<impl IntoResponse> {
    require_server_feature(&state, &auth, "ReadServerConfiguration").await?;
    Ok(Json(read_config_section(&state, &key).await?))
}

pub(super) async fn update_config_section(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(key): Path<String>,
    Json(body): Json<Value>,
) -> AppResult<impl IntoResponse> {
    require_server_feature(&state, &auth, "ManageServer").await?;
    let _config_guard = state.system_config_update_lock.lock().await;

    let defaults = config_section_defaults(&key).ok_or_else(|| AppError::PlainText {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: "Sequence contains no matching element".into(),
    })?;
    let body = body.as_object().ok_or_else(|| {
        AppError::ValidationError("Configuration section must be a JSON object".into())
    })?;
    let default_fields = defaults
        .as_object()
        .ok_or_else(|| AppError::InternalError("Invalid configuration section defaults".into()))?;

    let mut updates = Vec::new();
    for (field, value) in body {
        let Some(default) = default_fields.get(field) else {
            continue;
        };
        if !config_value_matches_default(default, value) {
            return Err(AppError::ValidationError(format!(
                "Invalid value for configuration field {field}"
            )));
        }
        let encoded = serde_json::to_string(value)
            .map_err(|error| AppError::InternalError(error.to_string()))?;
        updates.push((config_section_setting_key(&key, field), encoded));
    }
    let refs: Vec<(&str, Option<&str>)> = updates
        .iter()
        .map(|(setting_key, encoded)| (setting_key.as_str(), Some(encoded.as_str())))
        .collect();
    commit_configuration(&state, refs, None).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_settings_patch_distinguishes_false_zero_and_missing() {
        let mut updates = vec![];
        stage_plain_settings(
            &json!({
                "EnableRemoteAccess": false,
                "PublicPort": 0,
                "SortRemoveWords": ["the", "a"],
                "LocalNetworkAddresses": [],
                "UICulture": null,
                "EnableSubtitleExtraction": "yes"
            }),
            &mut updates,
        );
        let stored: std::collections::HashMap<_, _> = updates.into_iter().collect();
        assert_eq!(stored.len(), 4);
        assert_eq!(stored["enable_remote_access"].as_deref(), Some("false"));
        assert_eq!(stored["public_port"].as_deref(), Some("0"));
        assert_eq!(stored["sort_remove_words"].as_deref(), Some("the,a"));
        assert_eq!(stored["local_network_addresses"].as_deref(), Some(""));
    }

    #[test]
    fn hardware_toggle_preserves_the_selected_backend() {
        for (explicit, toggle, current, expected) in [
            (None, None, "nvenc", None),
            (None, Some(true), "qsv", Some("qsv")),
            (None, Some(true), "none", Some("auto")),
            (None, Some(false), "vaapi", Some("none")),
            (Some(" NVENC "), Some(false), "none", Some("nvenc")),
        ] {
            assert_eq!(
                hardware_preference(explicit, toggle, current).unwrap(),
                expected
            );
        }
        assert!(hardware_preference(Some("bad"), None, "qsv").is_err());
    }

    #[test]
    fn credential_patch_distinguishes_masked_empty_and_literal_secrets() {
        let mut updates = Vec::new();
        stage_provider_settings(
            &json!({
                "TmdbApiKey": "********", "TvdbApiKey": "  ",
                "FanartApiKey": " foo ", "OpenSubtitlesPassword": " secret "
            }),
            &mut updates,
        );
        assert_eq!(
            updates,
            vec![
                ("tvdb_api_key", None),
                ("fanart_api_key", Some("foo".into())),
                ("opensubtitles_password", Some(" secret ".into())),
            ]
        );

        let mut blank_pw = Vec::new();
        stage_provider_settings(&json!({ "OpenSubtitlesPassword": "   " }), &mut blank_pw);
        assert_eq!(blank_pw, vec![("opensubtitles_password", None)]);
    }
}
