use super::*;
use serde_json::json;

#[test]
fn builtin_presets_are_valid_and_normalized() {
    let presets = builtin_presets();
    assert_eq!(presets.len(), 3);
    let ids: Vec<&str> = presets.iter().map(|p| p.id).collect();
    assert_eq!(ids, vec!["imdb_top_250", "mcu_movies", "dc_movies"]);
    for preset in presets {
        assert_eq!(preset.provider, "mdblist");
        assert_eq!(preset.collection_type, "movies");
        assert!(preset.show_missing_items);
        assert_eq!(
            normalize_mdblist_url(preset.source_url).unwrap(),
            preset.source_url
        );
    }
}

#[test]
fn normalize_mdblist_url_handles_shortcuts_mdblist_paths_and_rejects_invalid() {
    assert_eq!(
        normalize_mdblist_url("seannaber/imdb-top-250").unwrap(),
        "https://mdblist.com/lists/seannaber/imdb-top-250/json"
    );
    assert_eq!(
        normalize_mdblist_url("https://mdblist.com/lists/seannaber/mcu").unwrap(),
        "https://mdblist.com/lists/seannaber/mcu/json"
    );
    assert_eq!(
        normalize_mdblist_url("https://www.mdblist.com/lists/seannaber/dc/").unwrap(),
        "https://www.mdblist.com/lists/seannaber/dc/json"
    );
    assert_eq!(
        normalize_mdblist_url("https://mdblist.com/lists/seannaber/dc/json/").unwrap(),
        "https://mdblist.com/lists/seannaber/dc/json"
    );
    assert_eq!(
        normalize_mdblist_url("https://lists.example.com/custom-list.json").unwrap(),
        "https://lists.example.com/custom-list.json"
    );

    assert!(normalize_mdblist_url("").is_err());
    assert!(normalize_mdblist_url("   ").is_err());
    assert!(normalize_mdblist_url("ftp://mdblist.com/lists/a/b/json").is_err());
    assert!(normalize_mdblist_url("https://user:pass@mdblist.com/lists/a/b/json").is_err());
    assert!(normalize_mdblist_url("https://mdblist.com/").is_err());
    assert!(normalize_mdblist_url("just-one-segment").is_err());
    // SSRF literal private / loopback / metadata / local hostnames rejected
    assert!(normalize_mdblist_url("http://127.0.0.1:9999/mock-list.json").is_err());
    assert!(normalize_mdblist_url("http://10.0.0.1/secret.json").is_err());
    assert!(normalize_mdblist_url("http://172.16.0.1/secret.json").is_err());
    assert!(normalize_mdblist_url("http://192.168.1.1/secret.json").is_err());
    assert!(normalize_mdblist_url("http://169.254.169.254/latest/meta-data/").is_err());
    assert!(normalize_mdblist_url("http://0.0.0.0/list.json").is_err());
    assert!(normalize_mdblist_url("http://[::1]:8080/list.json").is_err());
    assert!(normalize_mdblist_url("http://[fc00::1]/list.json").is_err());
    assert!(normalize_mdblist_url("http://[fe80::1]/list.json").is_err());
    assert!(normalize_mdblist_url("http://localhost:8096/list.json").is_err());
    assert!(normalize_mdblist_url("http://metadata.internal/list.json").is_err());
    assert!(normalize_mdblist_url("http://nas.local/list.json").is_err());
}

#[test]
fn normalize_tmdb_list_id_handles_numeric_and_urls_and_rejects_invalid() {
    assert_eq!(normalize_tmdb_list_id("8268023").unwrap(), "8268023");
    assert_eq!(normalize_tmdb_list_id("  42 ").unwrap(), "42");
    assert_eq!(
        normalize_tmdb_list_id("https://www.themoviedb.org/list/8268023").unwrap(),
        "8268023"
    );
    assert_eq!(
        normalize_tmdb_list_id(
            "https://www.themoviedb.org/list/8268023-best-sci-fi?language=zh-CN"
        )
        .unwrap(),
        "8268023"
    );
    assert_eq!(
        normalize_tmdb_list_id("/list/1234-top-picks").unwrap(),
        "1234"
    );

    assert!(normalize_tmdb_list_id("").is_err());
    assert!(normalize_tmdb_list_id("0").is_err());
    assert!(normalize_tmdb_list_id("abc").is_err());
    assert!(normalize_tmdb_list_id("123abc").is_err());
    assert!(normalize_tmdb_list_id("https://www.themoviedb.org/movie/278").is_err());
    assert!(normalize_tmdb_list_id("https://www.themoviedb.org/list/not-numeric").is_err());
    assert!(normalize_tmdb_list_id("https://evil.example.com/list/8268023").is_err());
}

#[test]
fn parse_mdblist_json_filters_dedups_scores_and_caps() {
    let payload = json!([
        {
            "id": 278,
            "title": "The Shawshank Redemption",
            "imdb_id": "TT0111161",
            "mediatype": "movie",
            "release_year": 1994,
            "score": 93,
            "poster_path": "/shawshank.jpg",
            "genres": ["Drama", "Crime"]
        },
        {
            "tmdb_id": "278",
            "title": "Duplicate By TMDB",
            "mediatype": "movie",
            "release_year": 1994
        },
        {
            "id": 1396,
            "title": "Breaking Bad",
            "imdb_id": "tt0903747",
            "mediatype": "show",
            "year": 2008,
            "score_average": 9.5,
            "backdrop_url": "https://cdn.example/bb.jpg"
        },
        {
            "title": "Duplicate By IMDb",
            "imdb_id": "tt0903747",
            "mediatype": "tv",
            "year": 2008
        },
        {
            "id": 155,
            "title": "The Dark Knight",
            "mediatype": "movie",
            "release_year": 2008,
            "rating": 9.0
        }
    ])
    .to_string();

    let mixed = parse_mdblist_json(&payload, "mixed", None).unwrap();
    assert_eq!(mixed.len(), 3);
    assert_eq!(mixed[0].position, 1);
    assert_eq!(mixed[0].media_type, "Movie");
    assert_eq!(mixed[0].tmdb_id.as_deref(), Some("278"));
    assert_eq!(mixed[0].imdb_id.as_deref(), Some("tt0111161"));
    assert_eq!(mixed[0].community_rating, Some(9.3));
    assert_eq!(
        mixed[0].poster_url.as_deref(),
        Some("https://image.tmdb.org/t/p/w500/shawshank.jpg")
    );
    assert_eq!(mixed[0].genres, json!(["Drama", "Crime"]));

    assert_eq!(mixed[1].position, 2);
    assert_eq!(mixed[1].media_type, "Series");
    assert_eq!(mixed[1].community_rating, Some(9.5));
    assert_eq!(
        mixed[1].backdrop_url.as_deref(),
        Some("https://cdn.example/bb.jpg")
    );

    assert_eq!(mixed[2].position, 3);
    assert_eq!(mixed[2].title, "The Dark Knight");
    assert_eq!(mixed[2].community_rating, Some(9.0));

    let movies_only = parse_mdblist_json(&payload, "movies", Some(1)).unwrap();
    assert_eq!(movies_only.len(), 1);
    assert_eq!(movies_only[0].title, "The Shawshank Redemption");

    let tv_only = parse_mdblist_json(&payload, "tvshows", None).unwrap();
    assert_eq!(tv_only.len(), 1);
    assert_eq!(tv_only[0].title, "Breaking Bad");
}

#[test]
fn parse_mdblist_json_accepts_wrapped_objects_and_reports_errors() {
    let wrapped = json!({
        "items": [
            {"id": 603, "title": "The Matrix", "mediatype": "movie", "release_year": 1999}
        ]
    })
    .to_string();
    let items = parse_mdblist_json(&wrapped, "movies", None).unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].tmdb_id.as_deref(), Some("603"));

    let err_json = json!({"error": "List not found"}).to_string();
    assert!(
        parse_mdblist_json(&err_json, "mixed", None)
            .unwrap_err()
            .contains("List not found")
    );
    assert!(parse_mdblist_json("not-json", "mixed", None).is_err());
}

#[test]
fn parse_tmdb_list_page_parses_movies_tv_images_and_pagination() {
    let payload = json!({
        "id": "8268023",
        "item_count": 45,
        "total_pages": 3,
        "items": [
            {
                "id": 278,
                "media_type": "movie",
                "title": "肖申克的救赎",
                "original_title": "The Shawshank Redemption",
                "overview": "希望让人自由。",
                "release_date": "1994-09-23",
                "vote_average": 8.7,
                "poster_path": "/p278.jpg",
                "backdrop_path": "/b278.jpg",
                "genre_ids": [18, 80]
            },
            {
                "id": 1396,
                "media_type": "tv",
                "name": "绝命毒师",
                "original_name": "Breaking Bad",
                "first_air_date": "2008-01-20",
                "vote_average": 8.9,
                "poster_path": "/p1396.jpg"
            }
        ]
    })
    .to_string();

    let (items, total_pages) = parse_tmdb_list_page(&payload, "mixed").unwrap();
    assert_eq!(total_pages, 3);
    assert_eq!(items.len(), 2);

    assert_eq!(items[0].position, 1);
    assert_eq!(items[0].media_type, "Movie");
    assert_eq!(items[0].title, "肖申克的救赎");
    assert_eq!(
        items[0].original_title.as_deref(),
        Some("The Shawshank Redemption")
    );
    assert_eq!(items[0].production_year, Some(1994));
    assert_eq!(items[0].tmdb_id.as_deref(), Some("278"));
    assert_eq!(
        items[0].poster_url.as_deref(),
        Some("https://image.tmdb.org/t/p/w500/p278.jpg")
    );
    assert_eq!(
        items[0].backdrop_url.as_deref(),
        Some("https://image.tmdb.org/t/p/w1280/b278.jpg")
    );
    assert_eq!(items[0].genres, json!(["剧情", "犯罪"]));

    assert_eq!(items[1].position, 2);
    assert_eq!(items[1].media_type, "Series");
    assert_eq!(items[1].title, "绝命毒师");
    assert_eq!(items[1].production_year, Some(2008));

    // Legacy v3 list returning all items without total_pages resolves to 1 page.
    let single_page = json!({
        "item_count": 1,
        "items": [
            {"id": 603, "media_type": "movie", "title": "黑客帝国", "release_date": "1999-03-31"}
        ]
    })
    .to_string();
    let (single_items, pages) = parse_tmdb_list_page(&single_page, "movies").unwrap();
    assert_eq!(pages, 1);
    assert_eq!(single_items.len(), 1);
}

#[test]
fn tmdb_api_base_always_defaults_to_official_host_and_pins_auth_host() {
    assert_eq!(resolve_tmdb_api_base(None), DEFAULT_TMDB_API_BASE);
    assert_eq!(resolve_tmdb_api_base(Some("   ")), DEFAULT_TMDB_API_BASE);
    assert_eq!(
        build_tmdb_endpoint(DEFAULT_TMDB_API_BASE, "list/8268023"),
        "https://api.themoviedb.org/3/list/8268023"
    );
    assert!(is_official_tmdb_api_host(
        &reqwest::Url::parse("https://api.themoviedb.org/3/list/1").unwrap()
    ));
    assert!(!is_official_tmdb_api_host(
        &reqwest::Url::parse("https://evil.example.com/3/list/1").unwrap()
    ));
    assert!(!is_official_tmdb_api_host(
        &reqwest::Url::parse("https://api.themoviedb.org.evil.com/3/list/1").unwrap()
    ));
}

#[tokio::test]
async fn validate_outbound_url_blocks_ssrf_targets_and_allows_public_hosts() {
    for blocked in [
        "http://127.0.0.1:8080/list.json",
        "http://10.1.2.3/list.json",
        "http://172.16.5.4/list.json",
        "http://192.168.0.10/list.json",
        "http://169.254.169.254/latest/meta-data/",
        "http://0.0.0.0/list.json",
        "http://[::1]/list.json",
        "http://[fd12:3456:789a::1]/list.json",
        "http://[fe80::1]/list.json",
        "http://[::ffff:127.0.0.1]/list.json",
        "http://[::ffff:169.254.169.254]/latest/meta-data/",
        "http://localhost/list.json",
        "http://sub.localhost/list.json",
        "http://service.internal/list.json",
        "http://printer.local/list.json",
        "file:///etc/passwd",
        "https://user:pass@mdblist.com/lists/a/b/json",
    ] {
        let url = reqwest::Url::parse(blocked).unwrap();
        assert!(
            validate_outbound_url(&url, false).await.is_err(),
            "expected SSRF rejection without proxy for {blocked}"
        );
        assert!(
            validate_outbound_url(&url, true).await.is_err(),
            "expected SSRF rejection even with proxy for {blocked}"
        );
    }
    let public_ip = reqwest::Url::parse("https://1.1.1.1/list.json").unwrap();
    assert!(validate_outbound_url(&public_ip, false).await.is_ok());
}

#[test]
fn redact_error_secrets_strips_api_keys_and_tokens() {
    let secret = "tmdb_secret_key_abc123";
    let raw = format!(
        "error sending request for url (https://api.themoviedb.org/3/list/1?language=zh-CN&api_key={secret}&page=1)"
    );
    let redacted = redact_error_secrets(&raw, &[secret]);
    assert!(!redacted.contains(secret));
    assert!(redacted.contains("api_key=[REDACTED]"));

    let fallback = redact_error_secrets("upstream failed at ?API_KEY=leaked_value&other=1", &[]);
    assert!(!fallback.contains("leaked_value"));
    assert!(fallback.contains("API_KEY=[REDACTED]"));
}

#[tokio::test]
async fn send_ssrf_safe_get_rejects_non_tmdb_host_before_sending_auth() {
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let official_base = reqwest::Url::parse(DEFAULT_TMDB_API_BASE).unwrap();
    let err = send_ssrf_safe_get(
        &client,
        "https://1.1.1.1/3/list/8268023",
        &[("language", "zh-CN")],
        false,
        Some("never_leak_this_key"),
        Some(&official_base),
        "TMDB 榜单",
    )
    .await
    .unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("api.themoviedb.org"),
        "unexpected error: {msg}"
    );
    assert!(!msg.contains("never_leak_this_key"));
}

#[tokio::test]
async fn send_ssrf_safe_get_allows_validated_tmdb_base_override_and_blocks_cross_origin_redirect() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    // 1. SSRF private/loopback overrides are rejected by resolve_pinned_tmdb_base_url.
    for bad_override in [
        "http://127.0.0.1:8080/3",
        "http://169.254.169.254/latest",
        "http://localhost:8096",
    ] {
        assert!(
            resolve_pinned_tmdb_base_url(Some(bad_override), false)
                .await
                .is_err(),
            "expected SSRF rejection for override {bad_override}"
        );
    }

    // 2. Valid custom TMDB mirror succeeds (including same-origin redirect) via HTTP proxy,
    //    while cross-origin redirect is blocked BEFORE sending hop 2 (never leaking api_key).
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = listener.local_addr().unwrap();
    let client = reqwest::Client::builder()
        .proxy(reqwest::Proxy::all(format!("http://{proxy_addr}")).unwrap())
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();

    let mirror_override = "http://tmdb-mirror.example.com:8088";
    let pinned = resolve_pinned_tmdb_base_url(Some(mirror_override), true)
        .await
        .expect("public mirror domain must validate");
    let endpoint = build_tmdb_endpoint(mirror_override, "list/42");

    let server = tokio::spawn(async move {
        let mut seen_requests = Vec::new();
        let responses = [
            // Hop 1: same-origin redirect
            (
                302_u16,
                Some("http://tmdb-mirror.example.com:8088/v3/list/42?language=zh-CN"),
                "",
            ),
            // Hop 2: 200 OK
            (200_u16, None, r#"{"items":[]}"#),
            // Second call Hop 1: malicious cross-origin redirect that must be blocked
            (302_u16, Some("http://evil.example.org/collect"), ""),
        ];
        for (status, location, body) in responses {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(&mut stream);
            let mut headers = String::new();
            while !headers.ends_with("\r\n\r\n") {
                if reader.read_line(&mut headers).await.unwrap() == 0 {
                    break;
                }
            }
            let first_line = headers.lines().next().unwrap_or_default().to_owned();
            seen_requests.push(first_line);
            let loc_header = location
                .map(|loc| format!("Location: {loc}\r\n"))
                .unwrap_or_default();
            let resp = format!(
                "HTTP/1.1 {status} Reply\r\n{loc_header}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(resp.as_bytes()).await.unwrap();
        }
        seen_requests
    });

    let ok_resp = send_ssrf_safe_get(
        &client,
        &endpoint,
        &[("language", "zh-CN")],
        true,
        Some("mirror_secret_key"),
        Some(&pinned),
        "TMDB 榜单",
    )
    .await
    .expect("custom TMDB mirror with same-origin redirect must succeed");
    assert_eq!(ok_resp.status().as_u16(), 200);

    let cross_origin_err = send_ssrf_safe_get(
        &client,
        &endpoint,
        &[("language", "zh-CN")],
        true,
        Some("mirror_secret_key"),
        Some(&pinned),
        "TMDB 榜单",
    )
    .await
    .expect_err("cross-origin redirect from custom TMDB mirror must be rejected");
    let err_text = cross_origin_err.to_string();
    assert!(err_text.contains("tmdb-mirror.example.com"), "{err_text}");
    assert!(!err_text.contains("mirror_secret_key"));

    let seen = server.await.unwrap();
    assert_eq!(seen.len(), 3);
    assert!(
        seen.iter().all(|line| !line.contains("evil.example.org")),
        "cross-origin redirect target must never be contacted: {seen:?}"
    );
}

#[test]
fn capped_eligible_items_truncate_backing_collection_to_top_max_items_window() {
    let now = Utc::now();
    let make_item = |id: i64, pos: i32| ExternalListItemRow {
        id,
        list_id: 1,
        position: pos,
        media_type: "Movie".to_owned(),
        title: format!("Movie {pos}"),
        original_title: None,
        production_year: Some(2024),
        overview: None,
        community_rating: None,
        tmdb_id: Some(pos.to_string()),
        imdb_id: None,
        poster_url: None,
        backdrop_url: None,
        genres: json!([]),
        updated_at: now,
    };
    let persisted = vec![
        make_item(10, 1),
        make_item(20, 2),
        make_item(30, 3),
        make_item(40, 4),
    ];
    // Item 2 is missing locally; items 1, 3, and 4 exist locally.
    let matched = HashMap::from([(10_i64, 1001_i64), (30, 1003), (40, 1004)]);
    let list = ExternalListRow {
        id: 1,
        name: "Top Movies".to_owned(),
        provider: "tmdb_list".to_owned(),
        source_url: String::new(),
        source_list_id: "1".to_owned(),
        output_mode: "collection".to_owned(),
        target_library_id: None,
        target_collection_id: Some(99),
        show_missing_items: false,
        collection_type: "movies".to_owned(),
        source_library_ids: vec![],
        pinned_item_ids: vec![],
        max_items: Some(2),
        auto_refresh_hours: 24,
        enabled: true,
        last_synced_at: None,
        last_sync_status: "ok".to_owned(),
        last_error: None,
        total_entries: 4,
        matched_entries: 3,
        created_at: now,
        updated_at: now,
    };

    let cap = resolve_max_items(list.max_items);
    let eligible: Vec<ExternalListItemRow> = persisted
        .into_iter()
        .filter(|item| matches_collection_type(&item.media_type, &list.collection_type))
        .take(cap)
        .collect();
    let ordered = ordered_collection_version_ids(&list, &eligible, &matched);
    // Lowering max_items to 2 must only include local matches from the top-2 window ([1001]),
    // never backfilling from rank 3 or 4 ([1003, 1004]).
    assert_eq!(ordered, vec![1001]);
}

#[test]
fn trakt_chart_validation_and_multi_page_dedup_collector_work() {
    assert!(validate_trakt_chart_collection_type("shows/trending", "movies").is_err());
    assert!(validate_trakt_chart_collection_type("shows/anticipated", "MOVIES").is_err());
    assert!(validate_trakt_chart_collection_type("movies/popular", "tvshows").is_err());
    assert!(validate_trakt_chart_collection_type("movies/trending", "TVSHOWS").is_err());
    assert!(validate_trakt_chart_collection_type("shows/trending", "tvshows").is_ok());
    assert!(validate_trakt_chart_collection_type("shows/trending", "mixed").is_ok());
    assert!(validate_trakt_chart_collection_type("movies/popular", "movies").is_ok());
    assert!(validate_trakt_chart_collection_type("users/justin/lists/top", "movies").is_ok());

    for page in 1..=5 {
        let (url, kind) = build_trakt_page_endpoint_for_source(
            "https://api.trakt.tv",
            "users/justin/lists/imdb-top-250",
            page,
            100,
        )
        .unwrap();
        assert_eq!(
            url,
            format!(
                "https://api.trakt.tv/users/justin/lists/imdb-top-250/items?extended=full&page={page}&limit=100"
            )
        );
        assert_eq!(kind, TraktEndpointKind::ListItems);
    }

    // Simulate 3 pages of 100 items each with MaxItems=250 (e.g. IMDb Top 250 on Trakt)
    let mut collector = DedupItemCollector::new(Some(250));
    for page in 1..=3 {
        let body = Value::Array(
            (1..=100)
                .map(|idx| {
                    let global_idx = (page - 1) * 100 + idx;
                    json!({
                        "rank": global_idx,
                        "type": "movie",
                        "movie": {
                            "title": format!("Movie {global_idx}"),
                            "year": 2000,
                            "ids": { "tmdb": global_idx, "imdb": format!("tt{global_idx:07}") }
                        }
                    })
                })
                .collect(),
        )
        .to_string();
        let (page_items, raw_count) =
            parse_trakt_list_page(&body, TraktEndpointKind::ListItems, "movies").unwrap();
        assert_eq!(raw_count, 100);
        collector.push_all(page_items);
    }
    assert!(collector.is_full());
    let final_items = collector.finish();
    assert_eq!(final_items.len(), 250);
    assert_eq!(final_items[0].position, 1);
    assert_eq!(final_items[0].tmdb_id.as_deref(), Some("1"));
    assert_eq!(final_items[249].position, 250);
    assert_eq!(final_items[249].tmdb_id.as_deref(), Some("250"));
}
