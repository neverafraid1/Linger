//! Canonical Emby-compatible library options defaults and normalization.
//!
//! Lives in `emby-core` so API routes, background scanners, and metadata
//! services all share the same defaults without cross-layer dependencies.

use serde_json::{Value, json};

/// Emby's baseline options supplied to a newly created video library.
///
/// Clients may omit `LibraryOptions` when creating a virtual folder, but the
/// server must still persist the same defaults returned by AvailableOptions.
pub fn default_library_options(content_type: &str) -> Value {
    let is_tv = content_type.eq_ignore_ascii_case("tvshows");
    let default_type_options = if is_tv {
        vec![
            default_type_option("Series", vec!["TheMovieDb"], vec!["TheMovieDb"]),
            default_type_option("Season", vec!["TheMovieDb"], vec!["TheMovieDb"]),
            default_type_option(
                "Episode",
                vec!["TheMovieDb"],
                vec!["TheMovieDb", "Image Capture"],
            ),
        ]
    } else {
        vec![default_type_option(
            "Movie",
            vec!["TheMovieDb"],
            vec!["TheMovieDb"],
        )]
    };

    json!({
        "EnableArchiveMediaFiles": false,
        "EnablePhotos": true,
        "EnableRealtimeMonitor": true,
        "EnableMarkerDetection": false,
        "EnableMarkerDetectionDuringLibraryScan": false,
        "IntroDetectionFingerprintLength": 10,
        "LinlangExtractMediaInfoDuringLibraryScan": false,
        "LinlangRefreshMetadataDuringLibraryScan": true,
        "EnableChapterImageExtraction": false,
        "ExtractChapterImagesDuringLibraryScan": false,
        "DownloadImagesInAdvance": false,
        "CacheImages": false,
        "ExcludeFromSearch": false,
        "EnablePlexIgnore": false,
        "PathInfos": [],
        "IgnoreHiddenFiles": false,
        "IgnoreFileExtensions": [],
        "SaveLocalMetadata": false,
        "SaveArtworkIntoMediaFolders": false,
        "SaveMetadataHidden": false,
        "SaveLocalThumbnailSets": false,
        "ImportPlaylists": true,
        "EnableAutomaticSeriesGrouping": true,
        "ShareEmbeddedMusicAlbumImages": true,
        "EnableEmbeddedTitles": false,
        "EnableAudioResume": false,
        "AutoGenerateChapters": true,
        "MergeTopLevelFolders": false,
        "AutoGenerateChapterIntervalMinutes": 5,
        "AutomaticRefreshIntervalDays": 0,
        "PlaceholderMetadataRefreshIntervalDays": 0,
        "PreferredMetadataLanguage": "zh-CN",
        "PreferredImageLanguage": "",
        "MetadataCountryCode": "",
        "ContentType": content_type,
        "MetadataSavers": [],
        "DisabledLocalMetadataReaders": [],
        "DisabledLyricsFetchers": [],
        "SaveLyricsWithMedia": true,
        "LyricsDownloadMaxAgeDays": 180,
        "LyricsFetcherOrder": [],
        "LyricsDownloadLanguages": [],
        "DisabledSubtitleFetchers": ["Open Subtitles"],
        "SubtitleFetcherOrder": [],
        "SkipSubtitlesIfEmbeddedSubtitlesPresent": false,
        "SkipSubtitlesIfAudioTrackMatches": false,
        "SubtitleDownloadLanguages": [],
        "SubtitleDownloadMaxAgeDays": 180,
        "RequirePerfectSubtitleMatch": true,
        "SaveSubtitlesWithMedia": true,
        "ForcedSubtitlesOnly": false,
        "HearingImpairedSubtitlesOnly": false,
        "TypeOptions": default_type_options,
        "CollapseSingleItemFolders": false,
        "ForceCollapseSingleItemFolders": false,
        "EnableAdultMetadata": false,
        "ImportCollections": false,
        "EnableMultiVersionByFiles": true,
        "EnableMultiVersionByMetadata": true,
        "EnableMultiPartItems": true,
        "MinCollectionItems": 2,
        "MinResumePct": 2,
        "MaxResumePct": 90,
        "MinResumeDurationSeconds": 120,
        "ThumbnailImagesIntervalSeconds": -1,
        "SampleIgnoreSize": 314572800
    })
}

/// Hydrate missing keys from `default_library_options` without replacing
/// explicitly saved options (except treating an empty `TypeOptions` list as unset).
pub fn effective_library_options(options: &Value, content_type: &str) -> Value {
    let mut effective = default_library_options(content_type);
    let Some(configured) = options.as_object() else {
        return effective;
    };
    let Some(target) = effective.as_object_mut() else {
        return effective;
    };
    for (key, value) in configured {
        if key == "TypeOptions" && value.as_array().is_some_and(Vec::is_empty) {
            continue;
        }
        target.insert(key.clone(), value.clone());
    }
    effective
}

fn default_type_option(
    item_type: &str,
    metadata_fetchers: Vec<&str>,
    image_fetchers: Vec<&str>,
) -> Value {
    json!({
        "Type": item_type,
        "MetadataFetchers": metadata_fetchers,
        "MetadataFetcherOrder": [],
        "ImageFetchers": image_fetchers,
        "ImageFetcherOrder": [],
        "ImageOptions": [],
    })
}
