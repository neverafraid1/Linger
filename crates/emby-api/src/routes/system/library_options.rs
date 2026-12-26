use super::*;

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
pub(super) struct AvailableLibraryOptionsQuery {
    library_content_type: Option<String>,
}

/// GET /Libraries/AvailableOptions — 返回媒体库可用的刮削源、图片源等选项
pub(super) async fn get_available_library_options(
    Extension(_auth): Extension<AuthenticatedUser>,
    Query(q): Query<AvailableLibraryOptionsQuery>,
) -> impl IntoResponse {
    let content_type = q.library_content_type.unwrap_or_else(|| "movies".into());
    let type_options = available_type_options_for_content_type(&content_type);
    let default_library_options = default_library_options(&content_type);

    Json(serde_json::json!({
        "MetadataSavers": [
            { "Name": "Nfo", "DefaultEnabled": false, "Features": [] }
        ],
        "MetadataReaders": [
            { "Name": "Nfo", "DefaultEnabled": true, "Features": ["Collections"] }
        ],
        "SubtitleFetchers": [
            { "Name": "Open Subtitles", "DefaultEnabled": true, "Features": ["RequiredSetup"] }
        ],
        "LyricsFetchers": [],
        "TypeOptions": type_options,
        "DefaultLibraryOptions": default_library_options
    }))
}

pub(super) fn available_type_options_for_content_type(
    content_type: &str,
) -> Vec<serde_json::Value> {
    if content_type.eq_ignore_ascii_case("tvshows") {
        vec![
            available_type_option(
                "Series",
                vec![
                    provider("TheTVDB", false, vec![]),
                    provider("TheMovieDb", true, vec!["Adult"]),
                    provider("Bangumi", false, vec![]),
                    provider("The Open Movie Database", false, vec![]),
                ],
                vec![
                    provider("TheTVDB", false, vec![]),
                    provider("FanArt", false, vec![]),
                    provider("TheMovieDb", true, vec![]),
                    provider("Bangumi", false, vec![]),
                    provider("The Open Movie Database", false, vec![]),
                ],
                vec!["Primary", "Banner", "Backdrop", "Logo", "Art", "Thumb"],
                default_image_options(false),
            ),
            available_type_option(
                "Season",
                vec![
                    provider("TheTVDB", false, vec![]),
                    provider("TheMovieDb", true, vec!["Adult"]),
                    provider("Bangumi", false, vec![]),
                ],
                vec![
                    provider("TheTVDB", false, vec![]),
                    provider("FanArt", false, vec![]),
                    provider("TheMovieDb", true, vec![]),
                    provider("Bangumi", false, vec![]),
                ],
                vec!["Primary", "Banner", "Backdrop", "Thumb"],
                vec![
                    serde_json::json!({ "Type": "Backdrop", "Limit": 0, "MinWidth": 1280 }),
                    serde_json::json!({ "Type": "Primary", "Limit": 1, "MinWidth": 0 }),
                    serde_json::json!({ "Type": "Banner", "Limit": 0, "MinWidth": 0 }),
                    serde_json::json!({ "Type": "Thumb", "Limit": 0, "MinWidth": 0 }),
                ],
            ),
            available_type_option(
                "Episode",
                vec![
                    provider("TheTVDB", false, vec![]),
                    provider("TheMovieDb", true, vec!["Adult"]),
                    provider("Bangumi", false, vec![]),
                    provider("The Open Movie Database", false, vec![]),
                    provider("Unified IntroDb", false, vec![]),
                ],
                vec![
                    provider("TheTVDB", false, vec![]),
                    provider("TheMovieDb", true, vec![]),
                    provider("The Open Movie Database", false, vec![]),
                    provider("Image Capture", true, vec![]),
                ],
                vec!["Primary"],
                vec![
                    serde_json::json!({ "Type": "Backdrop", "Limit": 0, "MinWidth": 1280 }),
                    serde_json::json!({ "Type": "Primary", "Limit": 1, "MinWidth": 0 }),
                ],
            ),
        ]
    } else {
        vec![available_type_option(
            "Movie",
            vec![
                provider("TheMovieDb", true, vec!["Adult", "Collections"]),
                provider("Bangumi", false, vec![]),
                provider("The Open Movie Database", false, vec![]),
                provider("TheTVDB", false, vec![]),
                provider("Unified IntroDb", false, vec![]),
            ],
            vec![
                provider("TheTVDB", false, vec![]),
                provider("TheMovieDb", true, vec![]),
                provider("FanArt", false, vec![]),
                provider("Bangumi", false, vec![]),
                provider("The Open Movie Database", false, vec![]),
                provider("Image Capture", false, vec![]),
            ],
            vec![
                "Primary", "Banner", "Backdrop", "Logo", "Art", "Thumb", "Disc",
            ],
            default_image_options(true),
        )]
    }
}

pub use emby_core::library_options::{default_library_options, effective_library_options};

fn provider(name: &str, default_enabled: bool, features: Vec<&str>) -> serde_json::Value {
    serde_json::json!({
        "Name": name,
        "DefaultEnabled": default_enabled,
        "Features": features
    })
}

fn available_type_option(
    item_type: &str,
    metadata_fetchers: Vec<serde_json::Value>,
    mut image_fetchers: Vec<serde_json::Value>,
    supported_images: Vec<&str>,
    default_image_options: Vec<serde_json::Value>,
) -> serde_json::Value {
    if matches!(item_type, "Movie" | "Series" | "Season" | "Episode") {
        image_fetchers.push(provider("Posterizarr", false, vec![]));
    }
    serde_json::json!({
        "Type": item_type,
        "MetadataFetchers": metadata_fetchers,
        "ImageFetchers": image_fetchers,
        "SupportedImageTypes": supported_images,
        "DefaultImageOptions": default_image_options,
    })
}

fn default_image_options(include_disc: bool) -> Vec<serde_json::Value> {
    let mut options = vec![
        serde_json::json!({ "Type": "Backdrop", "Limit": 1, "MinWidth": 1280 }),
        serde_json::json!({ "Type": "Art", "Limit": 0, "MinWidth": 0 }),
    ];
    if include_disc {
        options.push(serde_json::json!({ "Type": "Disc", "Limit": 0, "MinWidth": 0 }));
    }
    options.extend([
        serde_json::json!({ "Type": "Primary", "Limit": 1, "MinWidth": 0 }),
        serde_json::json!({ "Type": "Banner", "Limit": 0, "MinWidth": 0 }),
        serde_json::json!({ "Type": "Thumb", "Limit": 1, "MinWidth": 0 }),
        serde_json::json!({ "Type": "Logo", "Limit": 1, "MinWidth": 0 }),
    ]);
    options
}
