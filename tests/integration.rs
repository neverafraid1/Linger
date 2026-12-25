//! 集成测试入口
//!
//! 所有测试都需要运行中的 PostgreSQL，默认标记为 `#[ignore]`。
//! 运行方式：
//!
//! ```sh
//! DATABASE_URL=postgres://linlang:password@localhost:5432/linlang_test \
//!   cargo test --package emby-integration-tests -- --include-ignored
//!
//! # 只运行某个测试：
//! DATABASE_URL=... cargo test --package emby-integration-tests \
//!   test_system_info_public_no_auth -- --include-ignored
//! ```

mod common;

// 系统端点
mod system_test;
// 认证流程与访问策略契约
mod access_policy_test;
mod auth_test;
// Emby client compatibility
mod client_compat_test;
// Items / UserLibrary
mod db_multiversion_test;
mod high_value_contracts_test;
mod image_integrity_test;
mod images_test;
mod items_test;
mod media_versions_test;
mod metadata_test;
mod module4_metadata_images_test;
mod module5_compat_backup_test;
mod person_credits_test;
mod scrape_governance_test;
// Sessions / Playstate / Auth Keys
mod sessions_test;
// Library / VirtualFolders / Browse / Views
mod library_test;
// Branding / Localization / Encoding / Devices / Collections / Playlists /
// DisplayPreferences / MediaInfo / Images / Streaming / Metadata / misc
mod misc_test;
// Compression / STRM sidecars / resilience
mod resilience_test;
// CloudDrive2 companion integration
mod clouddrive_test;
// Direct-play and download redirects
mod direct_link_test;
mod posterizarr_test;
// Emby-compatible Webhooks & Notifications
mod webhooks_test;
// Trakt & DuckLog bidirectional watch-tracking integration
mod scrobble_test;
// Playback Reporting, Admin Statistics & Embyboss standard API compat
mod playback_reporting_test;
// Emby full one-click migration (libraries, collections, users, user data, playlists, playback history)
mod emby_migration_test;
// Content-identity UserDataKey decoupling & multi-version scrape deduplication
mod user_data_decoupling_test;
// PG18 index pruning, unified search_text superset, and has_subtitles trigger regressions
mod search_and_index_regression_test;
// Fine-grained playback audio/subtitle preferences & cross-episode semantic track memory
mod playback_track_preferences_test;
// Dynamic virtual smart libraries (rules, taste recommendations, ACL, Emby integration)
mod virtual_libraries_test;
// External lists (MDBList & TMDB List), full-chart virtual items, and smart collection BoxSets
mod external_lists_test;
// Pure-Rust library & collection cover generator (templates, fonts, batch, manual-cover protection)
mod cover_generator_test;
