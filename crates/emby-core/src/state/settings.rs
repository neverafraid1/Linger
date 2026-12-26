//! Decode persisted settings identically at startup and after a committed patch.
use super::*;

impl ClientNetworkConfig {
    pub fn from_settings(settings: &HashMap<String, String>) -> Self {
        Self {
            is_behind_proxy: settings.get("is_behind_proxy").is_some_and(|v| v == "true"),
            local_networks: ["local_network_addresses", "local_network_subnets"]
                .into_iter()
                .filter_map(|key| settings.get(key))
                .flat_map(|value| value.split(','))
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
                .collect(),
        }
    }
}

impl RuntimeConfig {
    pub fn load_settings(&mut self, settings: &HashMap<String, String>) {
        for (key, value) in settings {
            self.apply_setting(key, Some(value));
        }
        // A complete snapshot also resolves the legacy hardware toggle and
        // combines all three network keys. A patch may contain only one.
        self.hardware_acceleration =
            crate::config::resolved_hardware_acceleration_setting(settings).to_owned();
        self.client_network = Some(ClientNetworkConfig::from_settings(settings));
    }

    pub fn load_delete_settings(&mut self, settings: &HashMap<String, String>) {
        for key in [
            "scan_delete_protect_min_items",
            "scan_delete_protect_max_ratio_percent",
        ] {
            self.apply_setting(key, settings.get(key).map(String::as_str));
        }
    }

    /// Apply one committed key. None removes a setting, omitted keys stay intact.
    pub fn apply_setting(&mut self, key: &str, value: Option<&str>) {
        let text = || {
            value
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_owned)
        };
        let enabled = value == Some("true");
        match key {
            "tmdb_api_key" => self.tmdb_api_key = text(),
            "tvdb_api_key" => self.tvdb_api_key = text(),
            "fanart_api_key" => self.fanart_api_key = text(),
            "bangumi_access_token" => self.bangumi_access_token = text(),
            "opensubtitles_api_key" => self.opensubtitles_api_key = text(),
            "opensubtitles_username" => self.opensubtitles_username = text(),
            "opensubtitles_password" => {
                self.opensubtitles_password =
                    value.filter(|v| !v.trim().is_empty()).map(str::to_owned);
            }
            "server_name" => self.server_name = text(),
            "preferred_metadata_language" => {
                self.preferred_metadata_language = value.map(str::to_owned)
            }
            "metadata_country_code" => self.metadata_country_code = value.map(str::to_owned),
            "http_proxy" => self.http_proxy = text(),
            "hardware_acceleration" => {
                self.hardware_acceleration =
                    crate::config::normalize_hardware_acceleration(value.unwrap_or_default())
                        .to_owned()
            }
            "configuration_section_Encoding_AllowHwTranscodeSoftwareFallback" => {
                self.allow_hw_transcode_software_fallback = enabled
            }
            "configuration_section_Encoding_EnableSubtitleExtraction" => {
                self.enable_subtitle_extraction = enabled
            }
            "configuration_section_Encoding_EnableOnTheFlyAttachmentExtraction" => {
                self.enable_on_the_fly_attachment_extraction = enabled
            }
            "is_behind_proxy" | "local_network_addresses" | "local_network_subnets" => {
                self.client_network = None
            }
            "discovery_enabled" => self.discovery_enabled = value.is_none() || enabled,
            "discovery_advertise_url" => {
                self.discovery_advertise_url = value
                    .map(|v| v.trim().trim_end_matches('/'))
                    .filter(|v| !v.is_empty())
                    .map(str::to_owned)
            }
            "scan_delete_protect_min_items" => {
                self.scan_delete_protect_min_items = value
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(DEFAULT_SCAN_DELETE_PROTECT_MIN_ITEMS)
            }
            "scan_delete_protect_max_ratio_percent" => {
                self.scan_delete_protect_max_ratio_percent = value
                    .and_then(|v| v.parse::<u8>().ok())
                    .unwrap_or(DEFAULT_SCAN_DELETE_PROTECT_MAX_RATIO_PERCENT)
                    .min(100)
            }
            ENHANCEMENTS_SETTING_KEY => {
                self.enhancements = EnhancementConfig::from_json_str(value.unwrap_or_default())
            }
            PLAYBACK_TRACK_PREFERENCES_SETTING_KEY => {
                self.playback_track_preferences =
                    PlaybackTrackPreferences::from_json_str(value.unwrap_or_default())
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn committed_patch_and_restart_agree_on_runtime_values() {
        let mut live = RuntimeConfig::default();
        let mut stored = HashMap::new();
        for (key, value) in [
            ("tmdb_api_key", Some(" old ")),
            ("tmdb_api_key", None),
            ("opensubtitles_password", Some(" spaced ")),
            ("discovery_advertise_url", Some(" https://nas/ ")),
            (
                "configuration_section_Encoding_EnableSubtitleExtraction",
                Some("true"),
            ),
            ("scan_delete_protect_max_ratio_percent", Some("135")),
            ("hardware_acceleration", Some("qsv")),
        ] {
            live.apply_setting(key, value);
            if let Some(value) = value {
                stored.insert(key.to_owned(), value.to_owned());
            } else {
                stored.remove(key);
            }
        }
        let mut restarted = RuntimeConfig::default();
        restarted.load_settings(&stored);
        for config in [live, restarted] {
            assert_eq!(config.tmdb_api_key, None);
            assert_eq!(config.opensubtitles_password.as_deref(), Some(" spaced "));
            assert_eq!(
                config.discovery_advertise_url.as_deref(),
                Some("https://nas")
            );
            assert!(config.enable_subtitle_extraction);
            assert_eq!(config.scan_delete_protect_max_ratio_percent, 100);
            assert_eq!(config.hardware_acceleration, "qsv");
        }
        let mut cleared = RuntimeConfig::default();
        cleared.apply_setting("opensubtitles_password", Some("   "));
        assert_eq!(cleared.opensubtitles_password, None);
    }
}
