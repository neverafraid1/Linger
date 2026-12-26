use super::*;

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
        "HardwareAcceleration": resolved_hardware_acceleration_setting(&db_settings),
        "EnableHardwareEncoding": resolved_hardware_acceleration_setting(&db_settings) != "none",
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
) -> AppResult<Option<PlaybackTrackPreferences>> {
    let Some(raw) = body.get("PlaybackTrackPreferences") else {
        return Ok(None);
    };
    if raw.is_null() {
        return Ok(None);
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
    Ok(Some(prefs))
}

#[expect(
    clippy::cognitive_complexity,
    reason = "subproject-3: decompose into emby-app"
)]
pub(super) async fn update_configuration(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Json(body): Json<Value>,
) -> AppResult<impl IntoResponse> {
    require_server_feature(&state, &auth, "ManageServer").await?;
    let _config_guard = state.system_config_update_lock.lock().await;

    let mut db_updates: Vec<(&'static str, Option<String>)> = Vec::new();

    // 辅助宏：从 body 提取字段并暂存到同一事务批次
    macro_rules! save_str {
        ($key:expr, $field:expr) => {
            if let Some(v) = body.get($field).and_then(|v| v.as_str()) {
                db_updates.push(($key, Some(v.to_string())));
            }
        };
    }
    macro_rules! save_bool {
        ($key:expr, $field:expr) => {
            if let Some(v) = body.get($field).and_then(|v| v.as_bool()) {
                db_updates.push(($key, Some(if v { "true" } else { "false" }.to_string())));
            }
        };
    }
    macro_rules! save_num {
        ($key:expr, $field:expr) => {
            if let Some(v) = body.get($field).and_then(|v| v.as_i64()) {
                db_updates.push(($key, Some(v.to_string())));
            }
        };
    }
    macro_rules! save_arr {
        ($key:expr, $field:expr) => {
            if let Some(arr) = body.get($field).and_then(|v| v.as_array()) {
                let joined = arr
                    .iter()
                    .filter_map(|v| v.as_str())
                    .collect::<Vec<_>>()
                    .join(",");
                db_updates.push(($key, Some(joined)));
            }
        };
    }

    // 1. 先完整校验所有输入，避免中途失败留下半更新状态
    let server_name_update = match body.get("ServerName").and_then(|value| value.as_str()) {
        Some(server_name) => {
            let server_name = server_name.trim();
            if server_name.is_empty() {
                return Err(AppError::ValidationError(
                    "ServerName cannot be empty".to_string(),
                ));
            }
            db_updates.push(("server_name", Some(server_name.to_string())));
            Some(server_name.to_string())
        }
        None => None,
    };

    let validated_log_level = match body.get("LogLevel").and_then(|value| value.as_str()) {
        Some(log_level) => {
            let level = state
                .validate_log_level(log_level)
                .map_err(AppError::ValidationError)?;
            db_updates.push(("log_level", Some(level.to_ascii_uppercase())));
            Some(level)
        }
        None => None,
    };

    let max_concurrent_transcodes_update = stage_bounded_i64(
        &body,
        &mut db_updates,
        "max_concurrent_transcodes",
        "MaxConcurrentTranscodes",
        1,
        MAX_CONCURRENT_TRANSCODES_LIMIT as i64,
    )?
    .map(|value| value as usize);
    let image_render_concurrency_update = stage_bounded_i64(
        &body,
        &mut db_updates,
        "image_render_concurrency",
        "ImageRenderConcurrency",
        1,
        MAX_IMAGE_RENDER_CONCURRENCY as i64,
    )?
    .map(|value| value as usize);
    let item_detail_cache_limit_update = stage_bounded_i64(
        &body,
        &mut db_updates,
        "item_detail_cache_limit",
        "ItemDetailCacheLimit",
        MIN_ITEM_DETAIL_CACHE_LIMIT as i64,
        MAX_ITEM_DETAIL_CACHE_LIMIT as i64,
    )?
    .map(|value| value as usize);
    let item_dto_concurrency_update = stage_bounded_i64(
        &body,
        &mut db_updates,
        "item_dto_concurrency",
        "ItemDtoConcurrency",
        1,
        MAX_ITEM_DTO_CONCURRENCY as i64,
    )?
    .map(|value| value as usize);
    let password_verification_concurrency_update = stage_bounded_i64(
        &body,
        &mut db_updates,
        "password_verification_concurrency",
        "PasswordVerificationConcurrency",
        1,
        MAX_PASSWORD_VERIFICATION_CONCURRENCY as i64,
    )?
    .map(|value| value as usize);
    stage_bounded_i64(
        &body,
        &mut db_updates,
        "database_max_connections",
        "DatabaseMaxConnections",
        i64::from(MIN_DATABASE_MAX_CONNECTIONS),
        i64::from(MAX_DATABASE_MAX_CONNECTIONS),
    )?;
    stage_bounded_i64(
        &body,
        &mut db_updates,
        "log_file_retention_days",
        "LogFileRetentionDays",
        1,
        90,
    )?;

    let http_proxy_update = match body.get("HttpProxy").and_then(|v| v.as_str()) {
        Some(proxy) => {
            let proxy = proxy.trim();
            if !proxy.is_empty() {
                reqwest::Proxy::all(proxy).map_err(|error| {
                    AppError::ValidationError(format!("Invalid HTTP proxy URL: {error}"))
                })?;
            }
            db_updates.push(("http_proxy", Some(proxy.to_string())));
            Some(if proxy.is_empty() {
                None
            } else {
                Some(proxy.to_string())
            })
        }
        None => None,
    };

    let hardware_acceleration_update: Option<&'static str> =
        if let Some(raw) = body.get("HardwareAcceleration").and_then(Value::as_str) {
            let trimmed = raw.trim().to_ascii_lowercase();
            let normalized = match trimmed.as_str() {
                "none" => "none",
                "auto" => "auto",
                "vaapi" => "vaapi",
                "qsv" => "qsv",
                "nvenc" => "nvenc",
                _ => {
                    return Err(AppError::ValidationError(
                        "HardwareAcceleration must be one of: none, auto, vaapi, qsv, nvenc".into(),
                    ));
                }
            };
            db_updates.push(("hardware_acceleration", Some(normalized.to_string())));
            db_updates.push((
                "configuration_section_Encoding_EnableHardwareEncoding",
                Some(
                    if normalized != "none" {
                        "true"
                    } else {
                        "false"
                    }
                    .to_string(),
                ),
            ));
            Some(normalized)
        } else if let Some(enabled) = body.get("EnableHardwareEncoding").and_then(Value::as_bool) {
            let normalized = if enabled { "auto" } else { "none" };
            db_updates.push(("hardware_acceleration", Some(normalized.to_string())));
            db_updates.push((
                "configuration_section_Encoding_EnableHardwareEncoding",
                Some(if enabled { "true" } else { "false" }.to_string()),
            ));
            Some(normalized)
        } else {
            None
        };

    let hw_software_fallback_update = body
        .get("AllowHwTranscodeSoftwareFallback")
        .and_then(Value::as_bool);
    if let Some(enabled) = hw_software_fallback_update {
        db_updates.push((
            "configuration_section_Encoding_AllowHwTranscodeSoftwareFallback",
            Some(if enabled { "true" } else { "false" }.to_string()),
        ));
    }

    let subtitle_extraction_update = body
        .get("EnableSubtitleExtraction")
        .and_then(Value::as_bool);
    if let Some(enabled) = subtitle_extraction_update {
        db_updates.push((
            "configuration_section_Encoding_EnableSubtitleExtraction",
            Some(if enabled { "true" } else { "false" }.to_string()),
        ));
    }

    let attachment_extraction_update = body
        .get("EnableOnTheFlyAttachmentExtraction")
        .and_then(Value::as_bool);
    if let Some(enabled) = attachment_extraction_update {
        db_updates.push((
            "configuration_section_Encoding_EnableOnTheFlyAttachmentExtraction",
            Some(if enabled { "true" } else { "false" }.to_string()),
        ));
    }

    let discovery_enabled_update = body.get("EnableLanDiscovery").and_then(Value::as_bool);
    if let Some(enabled) = discovery_enabled_update {
        db_updates.push((
            "discovery_enabled",
            Some(if enabled { "true" } else { "false" }.to_string()),
        ));
    }

    let discovery_advertise_url_update =
        match body.get("LanDiscoveryAdvertiseUrl").and_then(Value::as_str) {
            Some(url) => {
                let trimmed = url.trim().trim_end_matches('/');
                if !trimmed.is_empty()
                    && !trimmed.starts_with("http://")
                    && !trimmed.starts_with("https://")
                {
                    return Err(AppError::ValidationError(
                        "LanDiscoveryAdvertiseUrl must start with http:// or https://".into(),
                    ));
                }
                if trimmed.is_empty() {
                    db_updates.push(("discovery_advertise_url", None));
                    Some(None)
                } else {
                    db_updates.push(("discovery_advertise_url", Some(trimmed.to_string())));
                    Some(Some(trimmed.to_string()))
                }
            }
            None => None,
        };

    let scan_delete_protect_min_items_update = stage_bounded_i64(
        &body,
        &mut db_updates,
        "scan_delete_protect_min_items",
        "ScanDeleteProtectMinItems",
        0,
        1_000_000,
    )?
    .map(|value| value as usize);
    let scan_delete_protect_max_ratio_update = stage_bounded_i64(
        &body,
        &mut db_updates,
        "scan_delete_protect_max_ratio_percent",
        "ScanDeleteProtectMaxRatioPercent",
        0,
        100,
    )?
    .map(|value| value as u8);

    let playback_track_preferences_update =
        stage_playback_track_preferences(&body, &mut db_updates)?;

    save_str!("ui_culture", "UICulture");
    save_str!("login_disclaimer", "LoginDisclaimer");
    save_str!("custom_css", "CustomCss");
    save_str!("cache_path", "CachePath");
    save_str!("proxy_header_mode", "ProxyHeaderMode");
    save_str!("preferred_metadata_language", "PreferredMetadataLanguage");
    save_str!("metadata_country_code", "MetadataCountryCode");
    save_bool!("enable_remote_access", "EnableRemoteAccess");
    save_bool!("is_behind_proxy", "IsBehindProxy");
    save_bool!(
        "enable_case_sensitive_item_ids",
        "EnableCaseSensitiveItemIds"
    );
    save_bool!("download_images_in_advance", "DownloadImagesInAdvance");
    save_bool!("save_local_metadata", "SaveLocalMetadata");
    save_num!("public_port", "PublicPort");
    save_num!("remote_client_bitrate_limit", "RemoteClientBitrateLimit");
    save_num!(
        "library_monitor_delay_seconds",
        "LibraryMonitorDelaySeconds"
    );
    save_num!("simultaneous_stream_limit", "SimultaneousStreamLimit");
    save_arr!("local_network_subnets", "LocalNetworkSubnets");
    save_arr!("local_network_addresses", "LocalNetworkAddresses");
    save_arr!("remote_ip_filter", "RemoteIPFilter");
    save_arr!("sort_remove_words", "SortRemoveWords");

    // TMDB/TVDB/fanart/Bangumi/OpenSubtitles key — 非脱敏值才更新；空值表示清除数据库覆盖项。
    let mut extract_masked_secret =
        |field: &str, db_key: &'static str, trim: bool| -> Option<Option<String>> {
            let raw = body.get(field).and_then(|v| v.as_str())?;
            let value = if trim { raw.trim() } else { raw };
            if value.contains("***") {
                return None;
            }
            if value.is_empty() {
                db_updates.push((db_key, None));
                Some(None)
            } else {
                db_updates.push((db_key, Some(value.to_string())));
                Some(Some(value.to_string()))
            }
        };
    let tmdb_update = extract_masked_secret("TmdbApiKey", "tmdb_api_key", true);
    let tvdb_update = extract_masked_secret("TvdbApiKey", "tvdb_api_key", true);
    let fanart_update = extract_masked_secret("FanartApiKey", "fanart_api_key", true);
    let bangumi_update = extract_masked_secret("BangumiAccessToken", "bangumi_access_token", true);
    let opensubtitles_key_update =
        extract_masked_secret("OpenSubtitlesApiKey", "opensubtitles_api_key", true);
    let opensubtitles_password_update =
        extract_masked_secret("OpenSubtitlesPassword", "opensubtitles_password", false);
    let opensubtitles_username_update = body
        .get("OpenSubtitlesUsername")
        .and_then(|v| v.as_str())
        .map(|username| {
            db_updates.push(("opensubtitles_username", Some(username.to_string())));
            if username.is_empty() {
                None
            } else {
                Some(username.to_string())
            }
        });

    let branding_updated = body
        .get("LoginDisclaimer")
        .and_then(Value::as_str)
        .is_some()
        || body.get("CustomCss").and_then(Value::as_str).is_some();

    // 2. 单事务提交所有持久化配置
    let batch_refs: Vec<(&str, Option<&str>)> = db_updates
        .iter()
        .map(|(key, value)| (*key, value.as_deref()))
        .collect();
    emby_db::repo::settings::apply_batch(&state.db, &batch_refs).await?;
    if branding_updated {
        crate::routes::misc::invalidate_branding_cache(&state);
    }

    // 3. 应用进程内日志级别并一次性获取写锁热更新 RuntimeConfig
    if let Some(level) = validated_log_level {
        state
            .set_log_level(level)
            .map_err(AppError::ValidationError)?;
        tracing::info!(log_level = level, "Log level updated via admin UI");
    }

    {
        let mut rt = state.runtime_config.write().await;
        if let Some(value) = tmdb_update {
            rt.tmdb_api_key = value;
            tracing::info!("TMDB API key updated via admin UI");
        }
        if let Some(value) = tvdb_update {
            rt.tvdb_api_key = value;
            tracing::info!("TVDB API key updated via admin UI");
        }
        if let Some(value) = fanart_update {
            rt.fanart_api_key = value;
            tracing::info!("fanart.tv API key updated via admin UI");
        }
        if let Some(value) = bangumi_update {
            rt.bangumi_access_token = value;
            tracing::info!("Bangumi access token updated via admin UI");
        }
        if let Some(value) = opensubtitles_key_update {
            rt.opensubtitles_api_key = value;
            tracing::info!("OpenSubtitles API key updated via admin UI");
        }
        if let Some(value) = opensubtitles_username_update {
            rt.opensubtitles_username = value;
        }
        if let Some(value) = opensubtitles_password_update {
            rt.opensubtitles_password = value;
            tracing::info!("OpenSubtitles password updated via admin UI");
        }
        if let Some(value) = http_proxy_update {
            let configured = value.is_some();
            rt.http_proxy = value;
            tracing::info!(
                "HTTP proxy updated: {}",
                if configured { "configured" } else { "cleared" }
            );
        }
        if let Some(v) = server_name_update {
            rt.server_name = Some(v);
        }
        if let Some(v) = body
            .get("PreferredMetadataLanguage")
            .and_then(|v| v.as_str())
        {
            rt.preferred_metadata_language = Some(v.to_string());
        }
        if let Some(v) = body.get("MetadataCountryCode").and_then(|v| v.as_str()) {
            rt.metadata_country_code = Some(v.to_string());
        }
        if let Some(v) = hardware_acceleration_update {
            rt.hardware_acceleration = v.to_string();
        }
        if let Some(v) = hw_software_fallback_update {
            rt.allow_hw_transcode_software_fallback = v;
        }
        if let Some(v) = subtitle_extraction_update {
            rt.enable_subtitle_extraction = v;
        }
        if let Some(v) = attachment_extraction_update {
            rt.enable_on_the_fly_attachment_extraction = v;
        }
        if body.get("IsBehindProxy").is_some()
            || body.get("LocalNetworkSubnets").is_some()
            || body.get("LocalNetworkAddresses").is_some()
        {
            rt.client_network = None;
        }
        if let Some(v) = discovery_enabled_update {
            rt.discovery_enabled = v;
        }
        if let Some(v) = discovery_advertise_url_update {
            rt.discovery_advertise_url = v;
        }
        if let Some(v) = scan_delete_protect_min_items_update {
            rt.scan_delete_protect_min_items = v;
        }
        if let Some(v) = scan_delete_protect_max_ratio_update {
            rt.scan_delete_protect_max_ratio_percent = v;
        }
        if let Some(prefs) = playback_track_preferences_update {
            rt.playback_track_preferences = prefs;
        }
    }

    if let Some(limit) = max_concurrent_transcodes_update {
        state.transcode_manager.set_max_concurrent(limit);
        tracing::info!(
            max_concurrent_transcodes = limit,
            "Max concurrent transcodes updated live via admin UI"
        );
    }

    if let Some(limit) = image_render_concurrency_update {
        state.set_image_render_concurrency(limit);
        tracing::info!(
            image_render_concurrency = limit,
            "Image render concurrency updated live via admin UI"
        );
    }

    if let Some(limit) = item_detail_cache_limit_update {
        state.set_item_detail_cache_limit(limit);
        tracing::info!(
            item_detail_cache_limit = limit,
            "Item detail local cache limit updated live via admin UI"
        );
    }

    if let Some(limit) = item_dto_concurrency_update {
        state.set_item_dto_concurrency(limit);
        tracing::info!(
            item_dto_concurrency = limit,
            "Item DTO concurrency updated live via admin UI"
        );
    }

    if let Some(limit) = password_verification_concurrency_update {
        state.set_password_verification_concurrency(limit);
        tracing::info!(
            password_verification_concurrency = limit,
            "Password verification concurrency updated live via admin UI"
        );
    }

    if let Some(preference) = hardware_acceleration_update {
        apply_hardware_acceleration(&state, preference).await;
    }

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
    for (field, value) in fields {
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
    let mut hardware_encoding_toggle: Option<bool> = None;
    let mut hw_software_fallback_toggle: Option<bool> = None;
    let mut subtitle_extraction_toggle: Option<bool> = None;
    let mut attachment_extraction_toggle: Option<bool> = None;
    for (field, value) in body {
        let Some(default) = default_fields.get(field) else {
            continue;
        };
        if !config_value_matches_default(default, value) {
            return Err(AppError::ValidationError(format!(
                "Invalid value for configuration field {field}"
            )));
        }
        if key == "Encoding" {
            match (field.as_str(), value.as_bool()) {
                ("EnableHardwareEncoding", Some(enabled)) => {
                    hardware_encoding_toggle = Some(enabled);
                }
                ("AllowHwTranscodeSoftwareFallback", Some(enabled)) => {
                    hw_software_fallback_toggle = Some(enabled);
                }
                ("EnableSubtitleExtraction", Some(enabled)) => {
                    subtitle_extraction_toggle = Some(enabled);
                }
                ("EnableOnTheFlyAttachmentExtraction", Some(enabled)) => {
                    attachment_extraction_toggle = Some(enabled);
                }
                _ => {}
            }
        }
        let encoded = serde_json::to_string(value)
            .map_err(|error| AppError::InternalError(error.to_string()))?;
        updates.push((config_section_setting_key(&key, field), encoded));
    }
    let effective_hw_preference = if let Some(enabled) = hardware_encoding_toggle {
        if enabled {
            // Preserve an explicitly selected hardware backend (`vaapi`, `qsv`,
            // `nvenc`) when the Encoding section is saved with hardware
            // encoding still enabled.
            let current = state
                .runtime_config
                .read()
                .await
                .hardware_acceleration
                .clone();
            if current.eq_ignore_ascii_case("none") || current.trim().is_empty() {
                Some("auto".to_string())
            } else {
                Some(current)
            }
        } else {
            Some("none".to_string())
        }
    } else {
        None
    };
    if let Some(ref preference) = effective_hw_preference {
        updates.push(("hardware_acceleration".to_string(), preference.clone()));
    }
    let refs: Vec<(&str, Option<&str>)> = updates
        .iter()
        .map(|(setting_key, encoded)| (setting_key.as_str(), Some(encoded.as_str())))
        .collect();
    emby_db::repo::settings::apply_batch(&state.db, &refs).await?;
    if effective_hw_preference.is_some()
        || hw_software_fallback_toggle.is_some()
        || subtitle_extraction_toggle.is_some()
        || attachment_extraction_toggle.is_some()
    {
        let mut rt = state.runtime_config.write().await;
        if let Some(ref preference) = effective_hw_preference {
            rt.hardware_acceleration = preference.clone();
        }
        if let Some(enabled) = hw_software_fallback_toggle {
            rt.allow_hw_transcode_software_fallback = enabled;
        }
        if let Some(enabled) = subtitle_extraction_toggle {
            rt.enable_subtitle_extraction = enabled;
        }
        if let Some(enabled) = attachment_extraction_toggle {
            rt.enable_on_the_fly_attachment_extraction = enabled;
        }
    }
    if let Some(ref preference) = effective_hw_preference {
        apply_hardware_acceleration(&state, preference).await;
    }
    Ok(StatusCode::NO_CONTENT)
}
