use super::*;

#[test]
fn virtual_detail_genre_items_emit_numeric_i64_ids_matching_name_long_id_pair() {
    let item = ExternalListItemRow {
        id: 900_001,
        list_id: 7,
        position: 1,
        media_type: "Movie".into(),
        title: "Inception".into(),
        original_title: None,
        production_year: Some(2010),
        overview: Some("Dream heist".into()),
        community_rating: Some(8.8),
        tmdb_id: Some("27205".into()),
        imdb_id: Some("tt1375666".into()),
        poster_url: None,
        backdrop_url: None,
        genres: json!(["Sci-Fi", "Action"]),
        updated_at: chrono::Utc::now(),
    };

    let detail = build_virtual_external_item_json("srv-1", &item, true, true);
    let genre_items = detail["GenreItems"]
        .as_array()
        .expect("GenreItems must be an array");
    assert_eq!(genre_items.len(), 2);
    assert_eq!(genre_items[0]["Name"], json!("Sci-Fi"));
    assert_eq!(
        genre_items[0]["Id"].as_i64(),
        Some(emby_app::item_dto::stable_numeric_id("genre:Sci-Fi"))
    );
    assert_eq!(genre_items[1]["Name"], json!("Action"));
    assert_eq!(
        genre_items[1]["Id"].as_i64(),
        Some(emby_app::item_dto::stable_numeric_id("genre:Action"))
    );
}

#[test]
fn trakt_provider_mapping_and_presets_are_consistent() {
    assert_eq!(
        provider_to_str(ExternalListProviderDto::TraktList),
        "trakt_list"
    );
    assert_eq!(
        provider_from_str("trakt_list"),
        ExternalListProviderDto::TraktList
    );
    assert_eq!(
        provider_from_str("trakt"),
        ExternalListProviderDto::TraktList
    );
    assert_eq!(
        provider_from_str("TRAKT_LIST"),
        ExternalListProviderDto::TraktList
    );

    let presets = trakt_builtin_presets();
    assert_eq!(presets.len(), 2);
    assert_eq!(presets[0].id, "trakt_trending_movies");
    assert_eq!(presets[0].name, "Trakt 全球实时热门电影");
    assert_eq!(presets[0].source_url, "https://trakt.tv/movies/trending");
    assert_eq!(presets[0].collection_type, "movies");
    assert_eq!(presets[1].id, "trakt_trending_shows");
    assert_eq!(presets[1].name, "Trakt 全球实时热门剧集");
    assert_eq!(presets[1].source_url, "https://trakt.tv/shows/trending");
    assert_eq!(presets[1].collection_type, "tvshows");
}
