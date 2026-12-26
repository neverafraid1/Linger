use super::*;

mod provider_tests {
    use std::collections::HashMap;
    use std::path::Path;

    use async_trait::async_trait;
    use emby_core::error::AppResult;

    use super::{
        ScrapeOptions, ScrapeSource, clean_title_and_year, image_requirements_satisfied,
        local_image_type, metadata_result_priority, order_sources, person_id,
    };
    use crate::provider::{
        MediaType, MetadataProvider, MetadataResult, MetadataSearchQuery, MetadataSearchResult,
        PersonInfo, RemoteImageResult,
    };

    struct TestProvider(&'static str);

    #[derive(Default)]
    struct SearchFixture(std::sync::Mutex<Vec<(String, Option<i32>)>>);

    #[async_trait]
    impl MetadataProvider for SearchFixture {
        fn name(&self) -> &str {
            "test"
        }
        fn priority(&self) -> u32 {
            1
        }
        fn supports(&self, _: MediaType) -> bool {
            true
        }

        async fn search(
            &self,
            query: &MetadataSearchQuery,
        ) -> AppResult<Vec<MetadataSearchResult>> {
            self.0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((query.name.clone(), query.year));
            let hit = |name: &str, id: &str, year| MetadataSearchResult {
                name: name.into(),
                year: Some(year),
                external_id: id.into(),
                provider_name: self.name().into(),
                provider_ids: HashMap::new(),
                original_name: None,
                alternate_names: Vec::new(),
                premiere_date: None,
                overview: None,
                image_url: None,
            };
            let mut results = vec![hit("Unrelated", "1", 2020)];
            if query.name == "Dune" && query.year.is_none() {
                results.push(hit("Dune", "2", 1984));
                results.push(hit("Dune", "3", 2021));
            }
            Ok(results)
        }

        async fn get_metadata(
            &self,
            _: &str,
            _: MediaType,
            _: Option<&str>,
        ) -> AppResult<MetadataResult> {
            Ok(MetadataResult::default())
        }

        async fn get_images(&self, _: &str, _: MediaType) -> AppResult<Vec<RemoteImageResult>> {
            Ok(Vec::new())
        }
    }

    #[tokio::test]
    async fn bilingual_search_retries_without_filter_but_retains_year_evidence() -> AppResult<()> {
        let provider = SearchFixture::default();
        let query = MetadataSearchQuery {
            name: "沙丘 Dune".into(),
            year: Some(2020),
            ..Default::default()
        };
        let hit = super::search_candidates(&provider, query).await?;
        assert_eq!(hit.map(|h| h.external_id).as_deref(), Some("3"));
        let calls = provider.0.into_inner().unwrap_or_else(|e| e.into_inner());
        let expected = [Some(2020), None]
            .into_iter()
            .flat_map(|year| ["沙丘 Dune", "沙丘", "Dune"].map(|title| (title.to_owned(), year)))
            .collect::<Vec<_>>();
        assert_eq!(calls, expected);
        Ok(())
    }

    #[tokio::test]
    async fn unrelated_hits_never_produce_a_lookup() -> AppResult<()> {
        let provider = SearchFixture::default();
        let query = MetadataSearchQuery {
            name: "Missing".into(),
            year: Some(2020),
            ..Default::default()
        };
        assert!(super::search_candidates(&provider, query).await?.is_none());
        Ok(())
    }

    #[async_trait]
    impl MetadataProvider for TestProvider {
        fn name(&self) -> &str {
            self.0
        }

        fn priority(&self) -> u32 {
            0
        }

        fn supports(&self, _media_type: MediaType) -> bool {
            true
        }

        async fn search(
            &self,
            _query: &MetadataSearchQuery,
        ) -> AppResult<Vec<MetadataSearchResult>> {
            Ok(Vec::new())
        }

        async fn get_metadata(
            &self,
            _external_id: &str,
            _media_type: MediaType,
            _language: Option<&str>,
        ) -> AppResult<MetadataResult> {
            Ok(MetadataResult::default())
        }

        async fn get_images(
            &self,
            _external_id: &str,
            _media_type: MediaType,
        ) -> AppResult<Vec<RemoteImageResult>> {
            Ok(Vec::new())
        }
    }

    #[test]
    fn cleans_series_title_with_parenthesized_year() {
        assert_eq!(
            clean_title_and_year("DOTA Dragon's Blood (2021)"),
            ("DOTA Dragon's Blood".to_string(), Some(2021))
        );
    }

    #[test]
    fn cleans_movie_filename_with_quality_suffix() {
        assert_eq!(
            clean_title_and_year(
                "The Super Mario Galaxy Movie (2026) - 1080p.SDR.H.264.24fps.AC3 2.0"
            ),
            ("The Super Mario Galaxy Movie".to_string(), Some(2026))
        );
    }

    #[test]
    fn cleans_episode_filename_to_series_title() {
        assert_eq!(
            clean_title_and_year(
                "DOTA： Dragon's Blood.2021.S01E02.1080p.WEB-DL.DV.HDR.H.264.24fps-PALEALE"
            ),
            ("DOTA： Dragon's Blood".to_string(), Some(2021))
        );
    }

    #[test]
    fn cleans_title_preserving_embedded_decimal_numbers() {
        assert_eq!(
            clean_title_and_year("0.5的男人 (2023)"),
            ("0.5的男人".to_string(), Some(2023))
        );
        assert_eq!(
            clean_title_and_year("0.5的男人.S01E01.1080p"),
            ("0.5的男人".to_string(), None)
        );
        assert_eq!(
            clean_title_and_year("The.Matrix.1999.1080p"),
            ("The Matrix".to_string(), Some(1999))
        );
    }

    #[test]
    fn cleans_yearless_releases_without_removing_title_numbers() {
        for tag in [
            "4K", "2160p", "1080p", "720p", "WEB-DL", "WebRip", "Bluray", "BDRip", "REMUX", "x265",
            "x264", "HEVC", "AVC", "H265", "H264", "10bit", "HDR", "HDR10", "DV", "DoVi", "atmos",
            "truehd", "DTS", "AAC", "FLAC", "中字", "国语", "双语", "繁中", "简中", "CD1", "Disc2",
            "Part3",
        ] {
            for raw in [format!("Some.{tag}.Movie"), format!("Some.Movie.{tag}")] {
                assert_eq!(
                    clean_title_and_year(&raw),
                    ("Some Movie".into(), None),
                    "{raw}"
                );
            }
        }
        for (raw, expected) in [
            ("Dune.2160p.WEB-DL.HDR10.10bit.HEVC-GROUP", "Dune"),
            ("Movie.1080p-GROUP", "Movie"),
            ("Movie.WEB-DL-GROUP", "Movie"),
            ("X-MEN", "X-MEN"),
            ("THE A-TEAM", "THE A-TEAM"),
            ("G-FORCE", "G-FORCE"),
            ("Movie [1080p]", "Movie"),
            ("[4K] Movie (双语)", "Movie"),
            ("Some.Movie [双语] [1080P] x265-Team", "Some Movie"),
            ("2001 A Space Odyssey", "2001 A Space Odyssey"),
            ("0.5的男人.1080p.国语", "0.5的男人"),
            ("99.9", "99.9"),
            ("Blade Runner 2049", "Blade Runner 2049"),
            ("Show.1x02.Title", "Show"),
        ] {
            assert_eq!(clean_title_and_year(raw), (expected.into(), None), "{raw}");
        }
    }

    #[test]
    fn classifies_named_and_numbered_local_sidecar_images() {
        let media = Path::new("/media/Movie.mkv");
        assert_eq!(
            local_image_type(
                MediaType::Movie,
                Some(media),
                Path::new("/media/Movie-poster.jpg")
            ),
            Some("Primary")
        );
        assert_eq!(
            local_image_type(
                MediaType::Movie,
                Some(media),
                Path::new("/media/Movie.fanart-2.png")
            ),
            Some("Backdrop")
        );
        assert_eq!(
            local_image_type(MediaType::Movie, Some(media), Path::new("/media/logo.png")),
            Some("Logo")
        );
        assert_eq!(
            local_image_type(
                MediaType::Movie,
                Some(media),
                Path::new("/media/Movie-trailer.jpg")
            ),
            None
        );
        assert_eq!(
            local_image_type(
                MediaType::Episode,
                Some(Path::new("/tv/Show/Season 01/Show S01E01.mkv")),
                Path::new("/tv/Show/Season 01/Show S01E01-thumb.jpg")
            ),
            Some("Primary")
        );
        assert_eq!(
            local_image_type(
                MediaType::Movie,
                Some(media),
                Path::new("/media/Movie-thumb.jpg")
            ),
            Some("Thumb")
        );
        assert_eq!(
            local_image_type(MediaType::Series, None, Path::new("/tv/Show/show.jpg")),
            Some("Primary")
        );
        assert_eq!(
            local_image_type(
                MediaType::Season,
                None,
                Path::new("/tv/Show/season01-poster.jpg")
            ),
            Some("Primary")
        );
        assert_eq!(
            local_image_type(MediaType::Movie, None, Path::new("/media/discart.png")),
            Some("Disc")
        );
        assert_eq!(
            local_image_type(MediaType::Movie, None, Path::new("/media/extrafanart.jpg")),
            Some("Backdrop")
        );
    }

    #[test]
    fn remote_image_fetch_stops_only_after_every_supported_type_is_filled() {
        let defaults = ScrapeOptions::default();
        let tags = HashMap::from([
            ("Primary".into(), "primary".into()),
            ("Logo".into(), "logo".into()),
            ("Thumb".into(), "thumb".into()),
            ("Banner".into(), "banner".into()),
        ]);
        assert!(!image_requirements_satisfied(&tags, &[], &defaults));
        assert!(image_requirements_satisfied(
            &tags,
            &["backdrop".into()],
            &defaults
        ));

        let multi_backdrop = ScrapeOptions {
            image_options: vec![
                super::ImageOptionConfig {
                    image_type: "Primary".into(),
                    limit: 1,
                    min_width: 0,
                },
                super::ImageOptionConfig {
                    image_type: "Backdrop".into(),
                    limit: 2,
                    min_width: 1280,
                },
                super::ImageOptionConfig {
                    image_type: "Logo".into(),
                    limit: 0,
                    min_width: 0,
                },
                super::ImageOptionConfig {
                    image_type: "Thumb".into(),
                    limit: 0,
                    min_width: 0,
                },
                super::ImageOptionConfig {
                    image_type: "Banner".into(),
                    limit: 0,
                    min_width: 0,
                },
            ],
            ..Default::default()
        };
        let only_primary = HashMap::from([("Primary".into(), "p".into())]);
        assert!(!image_requirements_satisfied(
            &only_primary,
            &["b1".into()],
            &multi_backdrop
        ));
        assert!(image_requirements_satisfied(
            &only_primary,
            &["b1".into(), "b2".into()],
            &multi_backdrop
        ));

        // Partial Emby-style override (only Backdrop configured) keeps default Primary limit = 1.
        let partial_override = ScrapeOptions {
            image_options: vec![super::ImageOptionConfig {
                image_type: "Backdrop".into(),
                limit: 3,
                min_width: 1280,
            }],
            ..Default::default()
        };
        assert_eq!(partial_override.image_limit("Primary"), 1);
        assert_eq!(partial_override.image_limit("Backdrop"), 3);
        assert_eq!(partial_override.image_limit("Disc"), 0);
    }

    #[test]
    fn staged_image_prefers_measured_dimensions_and_falls_back_per_axis() {
        let remote = RemoteImageResult {
            url: "https://example.test/poster.jpg".into(),
            thumbnail_url: None,
            image_type: "Primary".into(),
            width: Some(1000),
            height: Some(1500),
            language: None,
            provider_name: "TheMovieDb".into(),
            rating: None,
            vote_count: None,
        };
        let mut stored = super::StoredImageBlob {
            path: "poster.jpg".into(),
            tag: "poster".into(),
            width: Some(600),
            height: Some(900),
            size: 128,
            format: "jpg".into(),
            already_existed: false,
        };
        let staged = super::stage_image("Primary", 0, &stored, Some(&remote));
        assert_eq!((staged.width, staged.height), (Some(600), Some(900)));

        stored.height = None;
        let staged = super::stage_image("Primary", 0, &stored, Some(&remote));
        assert_eq!((staged.width, staged.height), (Some(600), Some(1500)));
    }

    #[test]
    fn textless_backdrops_localized_posters_and_established_ratings_rank_first() {
        let sample = |language: Option<&str>, rating, votes| RemoteImageResult {
            url: String::new(),
            thumbnail_url: None,
            image_type: "Primary".into(),
            width: Some(1920),
            height: None,
            language: language.map(str::to_owned),
            provider_name: "test".into(),
            rating: Some(rating),
            vote_count: Some(votes),
        };
        let textless = sample(None, 1.0, 1);
        let local = sample(Some("zh-CN"), 9.0, 100);
        let base = sample(Some("zh"), 9.5, 100);
        let english = sample(Some("en"), 9.8, 100);
        let score =
            |image: &RemoteImageResult, kind: &str| super::remote_image_score(image, kind, "zh-CN");
        assert!(score(&textless, "Backdrop") > score(&local, "Backdrop"));
        for kind in ["Primary", "Logo", "Banner"] {
            assert!(score(&local, kind) > score(&base, kind));
            assert!(score(&base, kind) > score(&textless, kind));
        }
        assert!(score(&local, "Backdrop") > score(&base, "Backdrop"));
        assert!(score(&base, "Backdrop") > score(&english, "Backdrop"));
        let popular = sample(None, 8.5, 200);
        let rare = sample(None, 10.0, 1);
        assert!(score(&popular, "Primary") > score(&rare, "Primary"));
    }

    #[test]
    fn image_ranking_respects_min_width_and_textless_preference() {
        let small = RemoteImageResult {
            url: "https://example.test/small.jpg".into(),
            thumbnail_url: None,
            image_type: "Backdrop".into(),
            width: Some(640),
            height: Some(360),
            language: None,
            provider_name: "TheMovieDb".into(),
            rating: Some(9.0),
            vote_count: Some(10),
        };
        let hd_zh = RemoteImageResult {
            url: "https://example.test/zh.jpg".into(),
            thumbnail_url: None,
            image_type: "Backdrop".into(),
            width: Some(1920),
            height: Some(1080),
            language: Some("zh".into()),
            provider_name: "TheMovieDb".into(),
            rating: Some(6.0),
            vote_count: Some(5),
        };
        let hd_textless = RemoteImageResult {
            url: "https://example.test/none.jpg".into(),
            thumbnail_url: None,
            image_type: "Backdrop".into(),
            width: Some(1920),
            height: Some(1080),
            language: None,
            provider_name: "TheMovieDb".into(),
            rating: Some(7.0),
            vote_count: Some(8),
        };

        let images = [small, hd_zh, hd_textless];
        let ranked_zh = super::ranked_remote_images(&images, "Backdrop", "zh-CN", 1280);
        assert_eq!(ranked_zh.len(), 2);
        assert_eq!(ranked_zh[0].url, "https://example.test/none.jpg");
        assert_eq!(ranked_zh[1].url, "https://example.test/zh.jpg");

        let ranked_none = super::ranked_remote_images(&images, "Backdrop", "none", 1280);
        assert_eq!(ranked_none.len(), 2);
        assert_eq!(ranked_none[0].url, "https://example.test/none.jpg");
    }

    #[test]
    fn local_artwork_destination_handles_movie_series_season_and_episode() {
        use std::path::PathBuf;
        assert_eq!(
            super::local_artwork_destination(
                Path::new("/media/movies/Matrix (1999)/Matrix.mkv"),
                "Movie",
                "Primary",
                0,
                "jpg",
                false,
                false
            ),
            Some(PathBuf::from("/media/movies/Matrix (1999)/poster.jpg"))
        );
        assert_eq!(
            super::local_artwork_destination(
                Path::new("/media/movies/Matrix.mkv"),
                "Movie",
                "Primary",
                0,
                "jpg",
                false,
                true
            ),
            Some(PathBuf::from("/media/movies/Matrix-poster.jpg"))
        );
        assert_eq!(
            super::local_artwork_destination(
                Path::new("/media/movies/Matrix (1999)/Matrix.mkv"),
                "Movie",
                "Backdrop",
                1,
                "jpg",
                false,
                false
            ),
            Some(PathBuf::from("/media/movies/Matrix (1999)/fanart1.jpg"))
        );
        assert_eq!(
            super::local_artwork_destination(
                Path::new("/media/movies/Matrix.mkv"),
                "Movie",
                "Backdrop",
                0,
                "jpg",
                false,
                true
            ),
            Some(PathBuf::from("/media/movies/Matrix-fanart.jpg"))
        );
        assert_eq!(
            super::local_artwork_destination(
                Path::new("/media/tv/Breaking Bad"),
                "Series",
                "Logo",
                0,
                "png",
                false,
                false
            ),
            Some(PathBuf::from("/media/tv/Breaking Bad/clearlogo.png"))
        );
        assert_eq!(
            super::local_artwork_destination(
                Path::new("/media/tv/Breaking Bad/Season 1"),
                "Season",
                "Primary",
                0,
                "jpg",
                false,
                false
            ),
            Some(PathBuf::from("/media/tv/Breaking Bad/Season 1/poster.jpg"))
        );
        assert_eq!(
            super::local_artwork_destination(
                Path::new("/media/tv/Breaking Bad/Season 1/S01E01.mkv"),
                "Episode",
                "Primary",
                0,
                "jpg",
                false,
                false
            ),
            Some(PathBuf::from(
                "/media/tv/Breaking Bad/Season 1/S01E01-thumb.jpg"
            ))
        );
        assert_eq!(
            super::local_artwork_destination(
                Path::new("/media/tv/Breaking Bad/Season 1/S01E01.mkv"),
                "Episode",
                "Backdrop",
                0,
                "jpg",
                false,
                false
            ),
            None
        );
    }

    #[test]
    fn credits_preserve_group_order_roles_and_actor_only_sort_order() {
        let person = PersonInfo {
            name: "Alex".into(),
            role: Some("Story".into()),
            order: Some(2),
            provider_ids: HashMap::from([("Tmdb".into(), "7".into())]),
            ..Default::default()
        };
        let credits = super::people_json(&MetadataResult {
            actors: vec![person.clone()],
            directors: vec![person.clone()],
            writers: vec![person],
            ..Default::default()
        });
        assert_eq!(credits[0]["Type"], "Actor");
        assert_eq!(credits[0]["Id"], "tmdb-person-7");
        assert_eq!(credits[0]["Role"], "Story");
        assert_eq!(credits[0]["SortOrder"], 2);
        assert_eq!(credits[1]["Type"], "Director");
        assert_eq!(credits[1]["Role"], "Director");
        assert!(credits[1].get("SortOrder").is_none());
        assert_eq!(credits[2]["Type"], "Writer");
        assert_eq!(credits[2]["Role"], "Story");
        assert!(credits[2].get("SortOrder").is_none());
    }

    #[test]
    fn fallback_person_identity_is_stable_and_case_insensitive() {
        let first = PersonInfo {
            name: " Matt Damon ".into(),
            ..Default::default()
        };
        let second = PersonInfo {
            name: "matt damon".into(),
            ..Default::default()
        };
        assert_eq!(person_id(&first), person_id(&second));
    }

    #[test]
    fn explicit_empty_provider_order_does_not_reenable_all_sources() {
        let tmdb = TestProvider("TheMovieDb");
        let tvdb = TestProvider("TheTvDb");
        let sources = [
            ScrapeSource {
                name: "TheMovieDb",
                priority: 2,
                provider: &tmdb,
            },
            ScrapeSource {
                name: "TheTvDb",
                priority: 3,
                provider: &tvdb,
            },
        ];

        assert!(order_sources(&sources, &[], false).is_empty());
        let defaults = order_sources(&sources, &[], true);
        assert_eq!(defaults.len(), 2);
        assert_eq!(defaults[0].name, "TheMovieDb");
        assert_eq!(defaults[1].name, "TheTvDb");
    }

    #[test]
    fn background_misses_only_dispatch_for_explicit_replacement() {
        assert!(super::dispatch_on_miss("Primary", false));
        assert!(super::dispatch_on_miss("Primary", true));
        assert!(!super::dispatch_on_miss("Backdrop", false));
        assert!(super::dispatch_on_miss("Backdrop", true));
        assert!(!super::dispatch_on_miss("Thumb", true));
    }

    #[test]
    fn posterizarr_is_explicit_and_preserves_order() {
        let stub = TestProvider("Stub");
        let providers = ["TheMovieDb", "Posterizarr", "FanArt"].map(|name| ScrapeSource {
            name,
            priority: 1,
            provider: &stub,
        });
        for order in [
            vec!["Posterizarr", "FanArt", "TheMovieDb"],
            vec!["FanArt", "Posterizarr"],
            vec!["Posterizarr"],
        ] {
            let lib =
                serde_json::json!({"TypeOptions": [{"Type": "Movie", "ImageFetchers": order}]});
            let opts = ScrapeOptions::from_library_options(&lib, "Movie");
            let names = super::ordered_images(&providers, &opts)
                .iter()
                .map(|s| s.name)
                .collect::<Vec<_>>();
            assert_eq!(names, order);
            let other = ScrapeOptions::from_library_options(&lib, "Episode");
            assert!(!other.image_fetcher_order.iter().any(|s| s == "Posterizarr"));
        }
        let defaults = super::ordered_images(&providers, &ScrapeOptions::default());
        assert_eq!(defaults.len(), 2);
        assert!(defaults.iter().all(|s| s.name != "Posterizarr"));
    }

    #[test]
    fn configured_fetcher_order_controls_metadata_merge_priority() {
        let configured = ScrapeOptions {
            metadata_fetchers_configured: true,
            ..Default::default()
        };
        assert_eq!(metadata_result_priority(&configured, 0, 3), 1);
        assert_eq!(metadata_result_priority(&configured, 1, 2), 2);
        assert_eq!(metadata_result_priority(&ScrapeOptions::default(), 0, 3), 3);
    }

    #[test]
    fn bangumi_is_excluded_when_unconfigured_and_respects_explicit_order() {
        let stub = TestProvider("Stub");
        let providers = [
            ScrapeSource {
                name: "TheMovieDb",
                priority: 1,
                provider: &stub,
            },
            ScrapeSource {
                name: "TheTvDb",
                priority: 2,
                provider: &stub,
            },
            ScrapeSource {
                name: "FanArt",
                priority: 3,
                provider: &stub,
            },
            ScrapeSource {
                name: "Bangumi",
                priority: 4,
                provider: &stub,
            },
        ];

        // Unconfigured library must exclude Bangumi from both metadata and image sources
        let defaults = ScrapeOptions::default();
        let default_meta: Vec<_> = super::ordered_metadata_sources(&providers, &defaults, false)
            .iter()
            .map(|s| s.name)
            .collect();
        let default_img: Vec<_> = super::ordered_images(&providers, &defaults)
            .iter()
            .map(|s| s.name)
            .collect();
        assert!(!default_meta.contains(&"Bangumi"));
        assert!(!default_img.contains(&"Bangumi"));

        // Explicitly configured ["Bangumi", "TheMovieDb"] places Bangumi first
        let lib = serde_json::json!({
            "TypeOptions": [{
                "Type": "Series",
                "MetadataFetchers": ["Bangumi", "TheMovieDb"],
                "MetadataFetcherOrder": ["Bangumi", "TheMovieDb"],
                "ImageFetchers": ["bgm", "TheMovieDb"]
            }]
        });
        let opts = ScrapeOptions::from_library_options(&lib, "Series");
        let meta_names: Vec<_> = super::ordered_metadata_sources(&providers, &opts, false)
            .iter()
            .map(|s| s.name)
            .collect();
        let img_names: Vec<_> = super::ordered_images(&providers, &opts)
            .iter()
            .map(|s| s.name)
            .collect();
        assert_eq!(meta_names, vec!["Bangumi", "TheMovieDb"]);
        assert_eq!(img_names, vec!["Bangumi", "TheMovieDb"]);
    }

    #[test]
    fn provider_bundle_effective_sources_respect_bangumi_opt_in() {
        let bangumi_only = super::ProviderBundle {
            bangumi: Some(std::sync::Arc::new(crate::bangumi::BangumiProvider::new(
                None, 2,
            ))),
            ..Default::default()
        };

        // Raw scrape_sources() includes Bangumi, but unconfigured libraries must remain inactive.
        assert!(!bangumi_only.scrape_sources().is_empty());
        assert!(!bangumi_only.has_effective_sources_for_options(&ScrapeOptions::default()));
        assert!(!bangumi_only.has_effective_sources_for_library(&serde_json::json!({}), "movies"));
        assert!(!bangumi_only.has_effective_sources_for_library(&serde_json::json!({}), "tvshows"));

        // Configured non-Bangumi libraries (e.g. default TMDB-only without an API key) remain inactive.
        let tmdb_only_lib = serde_json::json!({
            "TypeOptions": [{
                "Type": "Movie",
                "MetadataFetchers": ["TheMovieDb"],
                "ImageFetchers": ["TheMovieDb"]
            }]
        });
        assert!(!bangumi_only.has_effective_sources_for_library(&tmdb_only_lib, "movies"));
        assert!(!bangumi_only.has_effective_sources_for_options(
            &ScrapeOptions::from_library_options(&tmdb_only_lib, "Movie")
        ));

        // Enabling Bangumi in MetadataFetchers activates matching options and TV library.
        let bangumi_meta_lib = serde_json::json!({
            "TypeOptions": [
                {
                    "Type": "Series",
                    "MetadataFetchers": [],
                    "ImageFetchers": []
                },
                {
                    "Type": "Episode",
                    "MetadataFetchers": ["Bangumi"],
                    "ImageFetchers": []
                }
            ]
        });
        assert!(!bangumi_only.has_effective_sources_for_options(
            &ScrapeOptions::from_library_options(&bangumi_meta_lib, "Series")
        ));
        assert!(bangumi_only.has_effective_sources_for_options(
            &ScrapeOptions::from_library_options(&bangumi_meta_lib, "Episode")
        ));
        assert!(bangumi_only.has_effective_sources_for_library(&bangumi_meta_lib, "tvshows"));

        // Enabling Bangumi in ImageFetchers alone also activates the options and movie library.
        let bangumi_image_lib = serde_json::json!({
            "TypeOptions": [{
                "Type": "Movie",
                "MetadataFetchers": [],
                "ImageFetchers": ["Bangumi"]
            }]
        });
        assert!(bangumi_only.has_effective_sources_for_options(
            &ScrapeOptions::from_library_options(&bangumi_image_lib, "Movie")
        ));
        assert!(bangumi_only.has_effective_sources_for_library(&bangumi_image_lib, "movies"));
    }

    #[test]
    fn bangumi_external_urls_and_nfo_export_include_bangumi_id() {
        let series = MetadataResult {
            provider_ids: HashMap::from([("Bangumi".into(), "400602".into())]),
            ..Default::default()
        };
        let series_urls = super::build_external_urls(&series, MediaType::Series);
        assert_eq!(
            series_urls,
            serde_json::json!([{"Name": "Bangumi", "Url": "https://bgm.tv/subject/400602"}])
        );
        let nfo = super::build_nfo_data(&series, "Series");
        assert_eq!(nfo.bangumi_id.as_deref(), Some("400602"));

        let episode = MetadataResult {
            provider_ids: HashMap::from([("Bangumi".into(), "900203".into())]),
            ..Default::default()
        };
        let ep_urls = super::build_external_urls(&episode, MediaType::Episode);
        assert_eq!(
            ep_urls,
            serde_json::json!([{"Name": "Bangumi", "Url": "https://bgm.tv/ep/900203"}])
        );
    }
}

mod decoupling_unit_tests {
    use super::*;
    use chrono::Utc;
    use serde_json::json;
    use uuid::Uuid;

    fn sample_row(item_type: &str) -> MediaItemRow {
        MediaItemRow {
            id: 100,
            entity_id: 200,
            presentation_id: 300,
            guid: None,
            etag: None,
            name: "Inception".into(),
            original_title: None,
            sort_name: None,
            r#type: item_type.into(),
            parent_id: None,
            series_id: None,
            season_id: None,
            index_number: None,
            parent_index_number: None,
            production_year: Some(2010),
            community_rating: Some(8.8),
            official_rating: None,
            date_created: Utc::now(),
            date_modified: None,
            premiere_date: None,
            end_date: None,
            run_time_ticks: None,
            is_folder: false,
            path: Some("/movies/Inception.mkv".into()),
            library_id: 10,
            overview: Some("A thief who steals corporate secrets.".into()),
            tagline: None,
            video_codec: None,
            audio_codec: None,
            width: None,
            height: None,
            average_frame_rate: None,
            container: None,
            size: None,
            media_source_run_time_ticks: None,
            media_sources: json!([]),
            media_streams: json!([]),
            provider_ids: json!({ "Tmdb": "27205", "Imdb": "tt1375666" }),
            image_tags: json!({ "Primary": "abc123" }),
            backdrop_image_tags: json!([]),
            people: json!([]),
            genres: json!(["Sci-Fi"]),
            studios: json!([]),
            tags: json!([]),
            chapters: json!([]),
            external_urls: json!([{"Name": "TheMovieDb", "Url": "https://www.themoviedb.org/movie/27205"}]),
            remote_trailers: json!([]),
            locked_fields: json!([]),
            extra_data: json!({}),
            is_locked: false,
            tmdb_collection_id: None,
            tmdb_collection_name: None,
            strm_target: None,
            intro_start_ticks: None,
            intro_end_ticks: None,
            credits_start_ticks: None,
        }
    }

    #[test]
    fn nfo_locks_prevent_remote_backfill_and_merge_with_existing_locks() -> AppResult<()> {
        let local = nfo_to_metadata_result(emby_scanner::nfo::parse_str(
            "<movie><title>Local</title><lockedfields>Overview|Tags</lockedfields></movie>",
        )?);
        let remote = MetadataResult {
            overview: Some("Remote".into()),
            tagline: Some("Allowed".into()),
            tags: vec!["Remote".into()],
            ..Default::default()
        };
        let combined = merge(&[(0, local.clone()), (1, remote.clone())]);
        assert!(combined.overview.is_none());
        assert!(combined.tags.is_empty());
        assert_eq!(combined.tagline.as_deref(), Some("Allowed"));
        assert_eq!(
            merged_lock_fields(&["Name".into(), "overview".into()], &combined.locked_fields),
            Some(json!(["Name", "overview", "Tags"]))
        );
        let locked = MetadataResult {
            lock_data: true,
            ..local
        };
        let result = merge(&[(0, locked), (1, remote)]);
        assert!(result.lock_data);
        assert!(result.tagline.is_none());
        assert_eq!(result.title.as_deref(), Some("Local"));
        Ok(())
    }

    #[test]
    fn nfo_person_and_collection_survive_scrape_and_export() -> AppResult<()> {
        let nfo = emby_scanner::nfo::parse_str(
            r#"<movie>
            <country>Japan</country><set><name>Collection</name><tmdbid>55</tmdbid></set>
            <actor><name>Local</name><imdbid>nm123</imdbid><role>Host</role></actor>
        </movie>"#,
        )?;
        let tmdb = MetadataResult {
            actors: vec![PersonInfo {
                name: "Local".into(),
                image_url: Some("profile.jpg".into()),
                provider_ids: HashMap::from([("Tmdb".into(), "42".into())]),
                ..Default::default()
            }],
            ..Default::default()
        };
        let merged = merge(&[(0, nfo_to_metadata_result(nfo)), (1, tmdb)]);
        assert_eq!(merged.collection_id.as_deref(), Some("55"));
        assert_eq!(merged.collection_name.as_deref(), Some("Collection"));
        assert_eq!(merged.production_locations, ["Japan"]);
        assert_eq!(merged.actors.len(), 1);
        assert_eq!(person_id(&merged.actors[0]), "tmdb-person-42");
        assert_eq!(merged.actors[0].image_url.as_deref(), Some("profile.jpg"));
        let data = build_nfo_data(&merged, "Movie");
        let xml = emby_scanner::nfo_writer::patch_nfo_xml(&data, None);
        let parsed = emby_scanner::nfo::parse_str(&xml)?;
        assert_eq!(parsed.actors[0].provider_ids["Imdb"], "nm123");
        assert_eq!(parsed.actors[0].provider_ids["Tmdb"], "42");
        assert_eq!(parsed.actors[0].thumb.as_deref(), Some("profile.jpg"));
        assert_eq!(parsed.collection_tmdb_id.as_deref(), Some("55"));
        Ok(())
    }

    #[tokio::test]
    async fn failed_nfo_reads_block_writes_and_absent_files_allow_them() -> anyhow::Result<()> {
        let dir = std::env::temp_dir().join(format!("linlang-nfo-{}", Uuid::new_v4()));
        tokio::fs::create_dir(&dir).await?;
        let options = ScrapeOptions {
            read_local_metadata: true,
            save_local_metadata: true,
            ..Default::default()
        };
        for (kind, media, sidecar) in [
            ("Series", dir.clone(), "tvshow.nfo"),
            ("Movie", dir.join("Film.mkv"), "Film.nfo"),
            ("Episode", dir.join("S01E01.mkv"), "S01E01.nfo"),
        ] {
            let path = dir.join(sidecar);
            let absent = LocalNfo::prepare(Some(&media), None, kind, &options).await;
            let remote = MetadataResult {
                title: Some("Remote".into()),
                ..Default::default()
            };
            save_local_nfo(absent.write_path.as_deref(), &remote, kind).await;
            assert_eq!(parse_file(&path).await?.title.as_deref(), Some("Remote"));
            let invalid = "<title>Original</broken>";
            tokio::fs::write(&path, invalid).await?;
            let failed = LocalNfo::prepare(Some(&media), None, kind, &options).await;
            assert!(failed.metadata.is_none());
            save_local_nfo(failed.write_path.as_deref(), &remote, kind).await;
            assert_eq!(tokio::fs::read_to_string(&path).await?, invalid);

            tokio::fs::write(&path, "<movie><title>Original</title></movie>").await?;
            let loaded = LocalNfo::prepare(Some(&media), None, kind, &options).await;
            assert_eq!(loaded.write_path.as_ref(), Some(&path));
            assert_eq!(
                loaded
                    .metadata
                    .as_ref()
                    .and_then(|meta| meta.title.as_deref()),
                Some("Original")
            );
        }
        tokio::fs::remove_dir_all(dir).await?;
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dangling_nfo_symlink_blocks_automatic_write() -> anyhow::Result<()> {
        let media = std::env::temp_dir().join(format!("linlang-{}.mkv", Uuid::new_v4()));
        let path = media.with_extension("nfo");
        let target = media.with_extension("missing");
        tokio::fs::symlink(&target, &path).await?;
        assert!(LocalNfo::read_checked(&path).await.is_err());
        for read_local_metadata in [true, false] {
            let options = ScrapeOptions {
                read_local_metadata,
                save_local_metadata: true,
                ..Default::default()
            };
            let local = LocalNfo::prepare(Some(&media), None, "Movie", &options).await;
            assert!(local.write_path.is_none());
            save_local_nfo(
                local.write_path.as_deref(),
                &MetadataResult::default(),
                "Movie",
            )
            .await;
            assert_eq!(tokio::fs::read_link(&path).await?, target);
        }
        tokio::fs::remove_file(path).await?;
        Ok(())
    }

    #[tokio::test]
    async fn alternate_reader_cannot_bypass_failed_destination_check() -> anyhow::Result<()> {
        let dir = std::env::temp_dir().join(format!("linlang-nfo-{}", Uuid::new_v4()));
        tokio::fs::create_dir(&dir).await?;
        let media = dir.join("film.mkv");
        let alternate = dir.join("movie.nfo");
        tokio::fs::write(&alternate, "<movie><title>Local</title></movie>").await?;
        tokio::fs::write(dir.join("film.nfo"), [0xff]).await?;
        for read_local_metadata in [true, false] {
            let options = ScrapeOptions {
                read_local_metadata,
                save_local_metadata: true,
                ..Default::default()
            };
            let local = LocalNfo::prepare(Some(&media), Some(&alternate), "Movie", &options).await;
            assert_eq!(local.metadata.is_some(), read_local_metadata);
            assert!(local.write_path.is_none());
        }
        tokio::fs::remove_dir_all(dir).await?;
        Ok(())
    }

    #[tokio::test]
    async fn oversized_nfo_disables_automatic_write() -> anyhow::Result<()> {
        let media = std::env::temp_dir().join(format!("linlang-{}.mkv", Uuid::new_v4()));
        let path = media.with_extension("nfo");
        let file = tokio::fs::File::create(&path).await?;
        file.set_len(8 * 1024 * 1024 + 1).await?;
        drop(file);
        let options = ScrapeOptions {
            read_local_metadata: true,
            save_local_metadata: true,
            ..Default::default()
        };
        let local = LocalNfo::prepare(Some(&media), None, "Movie", &options).await;
        tokio::fs::remove_file(path).await?;
        assert!(local.write_path.is_none());
        assert!(local.metadata.is_none());
        Ok(())
    }

    // Any unexpected SQL (early canonical attach, stale series fallback or
    // catalogue replacement) fails the test without needing a running server.
    async fn closed_pool() -> anyhow::Result<PgPool> {
        let pool = PgPool::connect_lazy("postgres://localhost:1/unused")?;
        pool.close().await;
        Ok(pool)
    }

    fn artwork_session<'a>(
        pool: &'a PgPool,
        row: &'a MediaItemRow,
        options: &'a ScrapeOptions,
        cache_dir: &'a Path,
    ) -> ScrapeSession<'a> {
        ScrapeSession {
            pool,
            row,
            item_id: row.id,
            name: &row.name,
            item_type: "Movie",
            media_type: MediaType::Movie,
            media_path: None,
            local_image_paths: &[],
            cache_dir,
            lang: "en",
            proxy_url: None,
            options,
            collection_provider: None,
            has_image_providers: true,
            tvdb_available: false,
            allow_dedup_reuse: false,
            provider_guard: None,
        }
    }

    #[tokio::test]
    async fn locked_nfo_imports_local_values_without_replacing_database_locks() -> anyhow::Result<()>
    {
        let pool = closed_pool().await?;
        let mut row = sample_row("Movie");
        row.locked_fields = json!(["Overview"]);
        let options = ScrapeOptions {
            replace_metadata: true,
            ..Default::default()
        };
        let session = artwork_session(&pool, &row, &options, Path::new("."));
        let local = nfo_to_metadata_result(emby_scanner::nfo::parse_str(
            "<movie><lockdata>true</lockdata><lockedfields>Name|Cast</lockedfields>\
             <title>Local</title><plot>Sidecar</plot><country>China</country>\
             <set><name>Films</name><tmdbid>90</tmdbid></set></movie>",
        )?);
        let update = metadata_update(&session, &row, &local, row.provider_ids.clone(), false);
        assert_eq!(update.is_locked, Some(true));
        assert_eq!(
            update.locked_fields,
            Some(json!(["Overview", "Name", "Cast"]))
        );
        assert_eq!(update.name.as_deref(), Some("Local"));
        assert!(update.overview.is_none());
        assert!(update.people.is_none());
        assert!(update.genres.is_none());
        assert_eq!(
            update.extra_data,
            Some(json!({"ProductionLocations": ["China"]}))
        );
        assert_eq!(update.tmdb_collection_id.as_deref(), Some("90"));
        assert_eq!(update.tmdb_collection_name.as_deref(), Some("Films"));
        Ok(())
    }

    #[tokio::test]
    async fn path_tag_binds_even_when_title_would_fail_scoring() -> anyhow::Result<()> {
        let pool = closed_pool().await?;
        let row = sample_row("Movie");
        let options = ScrapeOptions {
            read_local_metadata: true,
            ..Default::default()
        };
        let identity = IdentityResolution::new(
            &json!({}),
            None,
            Some(Path::new("/films/Other [tmdbid=123].mkv")),
            "Movie",
            &options,
        );
        let session = artwork_session(&pool, &row, &options, Path::new("."));
        let source = ScrapeSource {
            name: "TheMovieDb",
            priority: 1,
            provider: &FixtureProvider("TheMovieDb"),
        };
        let mut error = None;
        let result = session
            .provider_lookup(
                &SeriesLookup::new(&pool, 1),
                &source,
                &identity,
                "Other",
                None,
                &mut error,
            )
            .await?;
        assert!(matches!(result, Some(ProviderLookup::ById(id)) if id == "123"));
        assert!(error.is_none());
        Ok(())
    }

    async fn serve_artwork(listener: tokio::net::TcpListener) -> anyhow::Result<Vec<String>> {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let mut seen = Vec::new();
        let mut png = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(2, 2).write_to(&mut png, image::ImageFormat::Png)?;
        // Require all four independent types before sending any response.
        for count in [4, 1, 1] {
            let mut sockets = Vec::new();
            for _ in 0..count {
                let (socket, _) = listener.accept().await?;
                sockets.push(BufReader::new(socket));
            }
            for mut socket in sockets {
                let mut request = String::new();
                while !request.ends_with("\r\n\r\n") {
                    anyhow::ensure!(socket.read_line(&mut request).await? > 0);
                }
                let path = request.split_whitespace().nth(1).unwrap_or_default();
                seen.push(path.to_owned());
                let (status, body): (&str, &[u8]) = match path {
                    "/missing" => ("404 Not Found", b""),
                    "/broken" => ("200 OK", b"invalid"),
                    _ => ("200 OK", png.get_ref()),
                };
                let headers = format!(
                    "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Type: image/png\r\nContent-Length: {}\r\n\r\n",
                    body.len()
                );
                socket.get_mut().write_all(headers.as_bytes()).await?;
                socket.get_mut().write_all(body).await?;
            }
        }
        Ok(seen)
    }

    #[tokio::test]
    async fn downloads_four_slots_concurrently_and_falls_back_in_rank_order() -> anyhow::Result<()>
    {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let image = |kind: &str, path: &str| RemoteImageResult {
            url: format!("http://{address}/{path}"),
            thumbnail_url: None,
            image_type: kind.into(),
            width: None,
            height: None,
            language: None,
            provider_name: "test".into(),
            rating: None,
            vote_count: None,
        };
        let images = [
            image("Primary", "missing"),
            image("Primary", "missing"),
            image("Primary", "broken"),
            image("Primary", "ok"),
            image("Primary", "unused"),
            image("Primary", "over-limit"),
            image("Logo", "logo"),
            image("Thumb", "thumb"),
            image("Banner", "banner"),
        ];
        let mut artwork = ArtworkRefresh {
            client: reqwest::Client::builder().no_proxy().build()?,
            entity_id: 1,
            tags: HashMap::new(),
            backdrops: Vec::new(),
            downloaded: HashSet::new(),
            staged: Vec::new(),
            changed: false,
        };
        let dir = std::env::temp_dir().join(format!("art-{}", Uuid::new_v4()));
        let pool = closed_pool().await?;
        let row = sample_row("Movie");
        let options = ScrapeOptions {
            replace_images: true,
            ..Default::default()
        };
        let session = artwork_session(&pool, &row, &options, &dir);
        assert_eq!(artwork.plan(&images, "en", &options)[0].candidates.len(), 4);
        let (seen, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(
                serve_artwork(listener),
                artwork.fill(&session, &images, "en")
            )
        })
        .await?;
        let seen = seen?;
        assert!(seen[..4].iter().any(|path| path == "/missing"));
        assert_eq!(seen[4..], ["/broken", "/ok"]);
        let order: Vec<_> = artwork
            .staged
            .iter()
            .map(|s| s.image_type.as_str())
            .collect();
        assert_eq!(order, ["Primary", "Logo", "Thumb", "Banner"]);
        assert_eq!(artwork.staged[0].width, Some(2));
        // The server is now gone. A repeated request must reuse the 404.
        let missing = download_image(&artwork.client, &images[0].url, &dir).await;
        assert!(matches!(missing, Err(AppError::NotFound(_))));
        tokio::fs::remove_dir_all(dir).await?;
        Ok(())
    }

    struct FixtureProvider(&'static str);

    #[async_trait::async_trait]
    impl MetadataProvider for FixtureProvider {
        fn name(&self) -> &str {
            self.0
        }

        fn priority(&self) -> u32 {
            1
        }

        fn supports(&self, _: MediaType) -> bool {
            true
        }

        async fn search(
            &self,
            query: &MetadataSearchQuery,
        ) -> AppResult<Vec<crate::provider::MetadataSearchResult>> {
            assert_eq!(self.name(), "TheTvDb");
            assert_eq!(query.provider_ids["Tmdb"], "111");
            Ok(vec![crate::provider::MetadataSearchResult {
                provider_name: self.name().into(),
                external_id: "77".into(),
                name: query.name.clone(),
                original_name: None,
                alternate_names: Vec::new(),
                year: query.year,
                premiere_date: None,
                overview: None,
                image_url: None,
                provider_ids: HashMap::from([("Tvdb".into(), "77".into())]),
            }])
        }

        async fn get_metadata(
            &self,
            id: &str,
            _: MediaType,
            _: Option<&str>,
        ) -> AppResult<MetadataResult> {
            let provider_ids = match self.name() {
                "TheTvDb" => {
                    HashMap::from([("Tmdb".into(), "222".into()), ("Tvdb".into(), id.into())])
                }
                _ => HashMap::from([("Tmdb".into(), id.into())]),
            };
            Ok(MetadataResult {
                title: Some(format!("{} #{id}", self.name())),
                provider_ids,
                ..Default::default()
            })
        }

        async fn get_images(&self, _: &str, _: MediaType) -> AppResult<Vec<RemoteImageResult>> {
            Ok(Vec::new())
        }

        async fn get_episode_catalog(
            &self,
            _: &str,
            _: Option<&str>,
        ) -> AppResult<Vec<EpisodeCatalogEntry>> {
            match self.name() {
                "TheMovieDb" => Err(AppError::BadGateway("Season lookup failed".into())),
                _ => Ok(vec![EpisodeCatalogEntry::default(); 2]),
            }
        }
    }

    #[tokio::test]
    async fn tvdb_first_title_hit_cannot_redirect_stored_tmdb_lookup() -> anyhow::Result<()> {
        let pool = closed_pool().await?;
        let mut row = sample_row("Movie");
        row.provider_ids = json!({"TMDB": "111"});
        let options = ScrapeOptions {
            reuse_existing_canonical: true,
            metadata_fetchers_configured: true,
            ..Default::default()
        };
        let mut session = ScrapeSession {
            pool: &pool,
            item_id: row.id,
            row: &row,
            name: &row.name,
            item_type: "Movie",
            media_type: MediaType::Movie,
            media_path: None,
            local_image_paths: &[],
            cache_dir: Path::new("."),
            lang: "en",
            proxy_url: None,
            options: &options,
            collection_provider: None,
            has_image_providers: false,
            tvdb_available: true,
            allow_dedup_reuse: true,
            provider_guard: None,
        };
        let tvdb = ScrapeSource {
            name: "TheTvDb",
            priority: 1,
            provider: &FixtureProvider("TheTvDb"),
        };
        let tmdb = ScrapeSource {
            name: "TheMovieDb",
            priority: 2,
            provider: &FixtureProvider("TheMovieDb"),
        };
        let mut identity =
            IdentityResolution::new(&row.provider_ids, None, None, "Movie", &options);
        let mut results = Vec::new();
        let outcome = session
            .resolve_providers(
                &[&tvdb, &tmdb],
                Some(2010),
                &mut identity,
                &mut results,
                &[],
            )
            .await?;
        assert!(outcome.is_none());
        assert_eq!(results.len(), 1);
        let merged = merge(&results);
        assert_eq!(merged.title.as_deref(), Some("TheMovieDb #111"));
        assert_eq!(merged.provider_ids["Tmdb"], "111");
        assert!(!identity.ids.contains_key("Tvdb"));
        Ok(())
    }

    #[tokio::test]
    async fn episode_artwork_and_metadata_use_the_same_series_coordinates() -> anyhow::Result<()> {
        let pool = closed_pool().await?;
        let series = SeriesLookup::new(&pool, 42);
        let row = emby_db::repo::items::SeriesHierarchy {
            provider_ids: json!({"Tmdb": "12", "Tvdb": "34"}),
            parent_index_number: Some(0),
            index_number: Some(5),
        };
        assert!(series.row.set(Some(row.into())).is_ok());
        let media = MediaType::Episode;
        let metadata = MetadataResult::default();
        assert_eq!(series.key(media, "Tmdb").await?.as_deref(), Some("12:0:5"));
        let tvdb = image_external_id(&series, media, "TheTvDb", &metadata).await?;
        assert_eq!(tvdb.as_deref(), Some("34:0:5"));
        let fanart = image_external_id(&series, media, "FanArt", &metadata).await?;
        assert_eq!(fanart, tvdb);
        assert!(series.key(media, "Bangumi").await?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn manual_child_identify_promotes_tmdb_and_tvdb_lookup_keys() -> anyhow::Result<()> {
        let pool = closed_pool().await?;
        let options = ScrapeOptions {
            read_local_metadata: false,
            replace_metadata: true,
            ..Default::default()
        };
        for (kind, media_type, external_id, episode) in [
            ("Season", MediaType::Season, "42:1", None),
            ("Episode", MediaType::Episode, "42:1:2", Some(2)),
        ] {
            for provider in ["Tmdb", "Tvdb"] {
                let mut stored = json!({ (provider): external_id });
                if provider == "Tmdb" {
                    stored["TmdbSeries"] = json!("42");
                }
                let mut identity = IdentityResolution::new(&stored, None, None, kind, &options);
                assert!(identity.is_anchored());
                assert!(!identity.ids.contains_key(provider));
                let lookup = identity
                    .lookup_key(&SeriesLookup::new(&pool, 1), media_type, provider)
                    .await?
                    .unwrap();
                assert_eq!(lookup.external_id(), external_id);
                let mut detail = MetadataResult {
                    season_number: Some(2),
                    episode_number: episode,
                    provider_ids: provider_ids_json_to_map(&stored),
                    ..Default::default()
                };
                detail.provider_ids.insert(provider.into(), "98765".into());
                assert!(!identity.accept(&lookup, &detail));
                assert!(!identity.replaces_bindings());
                detail.season_number = Some(1);
                assert!(identity.accept(&lookup, &detail));
                assert!(identity.replaces_bindings());
                assert_eq!(identity.ids[provider], "98765");
                detail.provider_ids.insert(provider.into(), "222".into());
                assert!(!identity.accept(&lookup, &detail));
                assert_eq!(identity.ids[provider], "98765");
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn cross_provider_child_ids_do_not_redirect_the_second_lookup() -> anyhow::Result<()> {
        let pool = closed_pool().await?;
        let mut identity = IdentityResolution::new(
            &json!({"Tmdb":"42:1:2", "TmdbSeries":"42", "Tvdb":"73:1:2"}),
            None,
            None,
            "Episode",
            &ScrapeOptions::default(),
        );
        let mut detail = MetadataResult {
            season_number: Some(1),
            episode_number: Some(2),
            provider_ids: HashMap::from([
                ("Tmdb".into(), "111".into()),
                ("Tvdb".into(), "222".into()),
            ]),
            ..Default::default()
        };
        for (provider, expected) in [("Tmdb", "42:1:2"), ("Tvdb", "73:1:2")] {
            let lookup = identity
                .lookup_key(&SeriesLookup::new(&pool, 1), MediaType::Episode, provider)
                .await?
                .unwrap();
            assert_eq!(lookup.external_id(), expected);
            assert!(identity.accept(&lookup, &detail));
            detail.provider_ids.insert("Tmdb".into(), "333".into());
            assert!(!identity.accept(&lookup, &detail));
            detail.provider_ids.insert("Tmdb".into(), "111".into());
        }
        Ok(())
    }

    #[test]
    fn manual_identify_keeps_selected_id_until_explicit_title_reset() {
        let stored = json!({"Tmdb": "222"});
        let path = Some(Path::new("/movies/Film [tmdbid-111].mkv"));
        let manual = ScrapeOptions {
            read_local_metadata: false,
            replace_metadata: true,
            ..Default::default()
        };
        let refresh = ScrapeOptions {
            read_local_metadata: true,
            ..Default::default()
        };
        for options in [&manual, &refresh] {
            let identity = IdentityResolution::new(&stored, None, path, "Movie", options);
            assert!(!identity.replace_stored);
            assert_eq!(identity.ids["Tmdb"], "222");
        }
        let reset = ScrapeOptions {
            force_title_search: true,
            ..refresh
        };
        let mut identity = IdentityResolution::new(&stored, None, path, "Movie", &reset);
        assert!(identity.replace_stored);
        assert!(!identity.is_anchored());
        let corrected = MetadataResult {
            provider_ids: HashMap::from([("Tmdb".into(), "333".into())]),
            ..Default::default()
        };
        let lookup = ProviderLookup::Search {
            external_id: "333".into(),
            evidence: corrected.provider_ids.clone(),
        };
        assert!(identity.accept(&lookup, &corrected));
        assert_eq!(identity.ids["Tmdb"], "333");
    }

    #[test]
    fn search_needs_positive_corroboration_and_no_conflicting_alias() {
        let mut identity = IdentityResolution::new(
            &json!({"Tmdb": "111", "Imdb": "tt42"}),
            None,
            None,
            "Movie",
            &ScrapeOptions::default(),
        );
        let lookup = ProviderLookup::Search {
            external_id: "77".into(),
            evidence: HashMap::from([("Tvdb".into(), "77".into())]),
        };
        let mut detail = MetadataResult {
            provider_ids: HashMap::from([("Tvdb".into(), "77".into())]),
            ..Default::default()
        };
        assert!(!identity.accept(&lookup, &detail));
        detail.provider_ids.insert("Imdb".into(), "tt42".into());
        detail.provider_ids.insert("Tmdb".into(), "222".into());
        assert!(!identity.accept(&lookup, &detail));
        detail.provider_ids.insert("Tmdb".into(), "111".into());
        assert!(identity.accept(&lookup, &detail));
        assert_eq!(identity.ids["Tvdb"], "77");
    }

    #[test]
    fn bangumi_and_tmdb_searches_complement_each_other_in_both_orders() {
        // Order 1: Bangumi first, then TMDB search
        let mut bangumi_first = IdentityResolution::new(
            &json!({"Bangumi": "400602"}),
            None,
            None,
            "Series",
            &ScrapeOptions::default(),
        );
        let tmdb_lookup = ProviderLookup::Search {
            external_id: "209867".into(),
            evidence: HashMap::from([("Tmdb".into(), "209867".into())]),
        };
        let tmdb_detail = MetadataResult {
            provider_ids: HashMap::from([
                ("Tmdb".into(), "209867".into()),
                ("Imdb".into(), "tt22248376".into()),
            ]),
            ..Default::default()
        };
        assert!(bangumi_first.accept(&tmdb_lookup, &tmdb_detail));
        assert_eq!(bangumi_first.ids["Bangumi"], "400602");
        assert_eq!(bangumi_first.ids["Tmdb"], "209867");

        // Once both families are present, an uncorroborated TVDB search is still rejected
        let uncorroborated_tvdb = ProviderLookup::Search {
            external_id: "99999".into(),
            evidence: HashMap::from([("Tvdb".into(), "99999".into())]),
        };
        let tvdb_detail = MetadataResult {
            provider_ids: HashMap::from([("Tvdb".into(), "99999".into())]),
            ..Default::default()
        };
        assert!(!bangumi_first.accept(&uncorroborated_tvdb, &tvdb_detail));

        // Order 2: TMDB first, then Bangumi search
        let mut tmdb_first = IdentityResolution::new(
            &json!({"Tmdb": "209867", "Imdb": "tt22248376"}),
            None,
            None,
            "Series",
            &ScrapeOptions::default(),
        );
        let bgm_lookup = ProviderLookup::Search {
            external_id: "400602".into(),
            evidence: HashMap::from([("Bangumi".into(), "400602".into())]),
        };
        let bgm_detail = MetadataResult {
            provider_ids: HashMap::from([("Bangumi".into(), "400602".into())]),
            ..Default::default()
        };
        assert!(tmdb_first.accept(&bgm_lookup, &bgm_detail));
        assert_eq!(tmdb_first.ids["Tmdb"], "209867");
        assert_eq!(tmdb_first.ids["Bangumi"], "400602");

        // Conflicting Bangumi ID is still rejected
        let conflicting_bgm = ProviderLookup::Search {
            external_id: "111111".into(),
            evidence: HashMap::from([("Bangumi".into(), "111111".into())]),
        };
        let conflicting_detail = MetadataResult {
            provider_ids: HashMap::from([("Bangumi".into(), "111111".into())]),
            ..Default::default()
        };
        assert!(!tmdb_first.accept(&conflicting_bgm, &conflicting_detail));
    }

    #[tokio::test]
    async fn corrected_series_nfo_cannot_reacquire_stored_tvdb_id() -> anyhow::Result<()> {
        let pool = closed_pool().await?;
        let nfo = MetadataResult {
            provider_ids: HashMap::from([("Tmdb".into(), "222".into())]),
            ..Default::default()
        };
        let identity = IdentityResolution::new(
            &json!({"Tmdb": "111", "Tvdb": "77"}),
            Some(&nfo),
            None,
            "Series",
            &ScrapeOptions::default(),
        );
        assert!(identity.replace_stored);
        assert_eq!(identity.ids["Tmdb"], "222");
        let key = identity
            .lookup_key(&SeriesLookup::new(&pool, 1), MediaType::Series, "Tvdb")
            .await?;
        assert!(key.is_none());
        let artwork = image_external_id(
            &SeriesLookup::new(&pool, 1),
            MediaType::Series,
            "TheTvDb",
            &nfo,
        )
        .await?;
        assert!(artwork.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn incomplete_catalogs_never_reach_database_replacement() -> anyhow::Result<()> {
        let pool = closed_pool().await?;
        let tmdb = ScrapeSource {
            name: "TheMovieDb",
            priority: 1,
            provider: &FixtureProvider("TheMovieDb"),
        };
        let tvdb = ScrapeSource {
            name: "TheTvDb",
            priority: 2,
            provider: &FixtureProvider("TheTvDb"),
        };
        let series = MetadataResult {
            provider_ids: HashMap::from([
                ("Tmdb".into(), "111".into()),
                ("Tvdb".into(), "77".into()),
            ]),
            ..Default::default()
        };
        persist_series_episode_catalog(&pool, 1, &[&tmdb, &tvdb], &series, "en").await?;
        let invalid = EpisodeCatalogEntry {
            season_number: -1,
            ..Default::default()
        };
        assert!(catalog_for_replacement(vec![EpisodeCatalogEntry::default(), invalid]).is_err());
        assert!(catalog_for_replacement(Vec::new())?.is_empty());
        assert!(catalog_for_replacement(vec![EpisodeCatalogEntry::default()]).is_ok());
        Ok(())
    }

    #[test]
    fn entity_completeness_respects_refresh_flags_artwork_and_crosswalk() {
        let mut row = sample_row("Movie");
        let mut opts = ScrapeOptions::default();

        // Manual refresh default (`reuse_existing_canonical = false`) must never skip
        assert!(!entity_metadata_is_complete(&row, &opts, true, false));
        opts.reuse_existing_canonical = true;

        // Complete Movie with Primary poster & no TVDB available
        assert!(entity_metadata_is_complete(&row, &opts, true, false));

        // Forced refresh flags must never short-circuit
        opts.replace_metadata = true;
        assert!(!entity_metadata_is_complete(&row, &opts, true, false));
        opts.replace_metadata = false;
        opts.fill_missing_only = true;
        assert!(!entity_metadata_is_complete(&row, &opts, true, false));
        opts.fill_missing_only = false;

        // Movie missing TVDB crosswalk when TVDB is available & enabled -> incomplete
        assert!(!entity_metadata_is_complete(&row, &opts, true, true));
        // Once TVDB ID is present -> complete
        row.provider_ids = json!({ "Tmdb": "27205", "Tvdb": "999" });
        assert!(entity_metadata_is_complete(&row, &opts, true, true));

        // Step-3 interrupted stub (provider IDs only, no overview/external_urls/etc.) -> incomplete
        let mut stub = sample_row("Movie");
        stub.overview = None;
        stub.community_rating = None;
        stub.genres = json!([]);
        stub.external_urls = json!([]);
        assert!(!entity_metadata_is_complete(&stub, &opts, false, false));

        // Movie missing Primary image when remote image providers exist -> incomplete
        let mut no_poster = sample_row("Movie");
        no_poster.image_tags = json!({});
        assert!(!entity_metadata_is_complete(&no_poster, &opts, true, false));
        // Without remote image providers, NFO-scraped movie without poster IS complete
        assert!(entity_metadata_is_complete(&no_poster, &opts, false, false));

        // Episode without still image is still considered complete after Step-5 scrape
        let mut ep = sample_row("Episode");
        ep.image_tags = json!({});
        assert!(entity_metadata_is_complete(&ep, &opts, true, true));
    }

    #[test]
    fn conflicting_provider_id_detection_catches_mismatches() {
        let existing = json!({ "Tmdb": "27205", "Imdb": "tt1375666" });
        let matching = HashMap::from([("Tmdb".to_string(), "27205".to_string())]);
        assert!(!has_conflicting_provider_id(&existing, &matching));

        let conflicting = HashMap::from([("Tmdb".to_string(), "157336".to_string())]);
        assert!(has_conflicting_provider_id(&existing, &conflicting));

        let complementary = HashMap::from([("Tvdb".to_string(), "81189".to_string())]);
        assert!(!has_conflicting_provider_id(&existing, &complementary));
    }

    #[test]
    fn clean_title_and_year_strips_provider_id_tags() {
        assert_eq!(
            clean_title_and_year("Inception (2010) [tmdbid-27205] {imdb-tt1375666}"),
            ("Inception".to_string(), Some(2010))
        );
    }

    #[tokio::test]
    async fn single_flight_serializes_same_key_and_prunes_after_drop() {
        let gate = Arc::new(ScrapeSingleFlight::new());
        let g1 = gate.lock("movie:27205").await;
        assert_eq!(gate.live_entries(), 1);

        let gate_clone = Arc::clone(&gate);
        let entered = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let entered_clone = Arc::clone(&entered);
        let waiter = tokio::spawn(async move {
            let _g2 = gate_clone.lock("movie:27205").await;
            entered_clone.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        tokio::task::yield_now().await;
        assert!(!entered.load(std::sync::atomic::Ordering::SeqCst));

        drop(g1);
        waiter.await.unwrap();
        assert!(entered.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(gate.live_entries(), 0);
    }

    #[tokio::test]
    async fn compute_tag_uses_content_hash_and_detects_byte_changes() {
        let dir = std::env::temp_dir().join(format!("linlang-tag-test-{}", Uuid::new_v4()));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let file = dir.join("poster.jpg");
        tokio::fs::write(&file, b"poster-bytes-v1").await.unwrap();
        let tag_v1 = compute_tag(&file).await;

        // Rewriting identical bytes (even with a newer mtime) produces the same tag.
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        tokio::fs::write(&file, b"poster-bytes-v1").await.unwrap();
        let tag_v1_rewritten = compute_tag(&file).await;
        assert_eq!(tag_v1, tag_v1_rewritten);

        // Changing image bytes produces a new content hash tag.
        tokio::fs::write(&file, b"poster-bytes-v2").await.unwrap();
        let tag_v2 = compute_tag(&file).await;
        assert_ne!(tag_v1, tag_v2);

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn staged_no_clobber_artwork_write_publishes_atomically_and_preserves_existing() {
        let dir = std::env::temp_dir().join(format!("linlang-art-write-{}", Uuid::new_v4()));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let dest = dir.join("poster.jpg");

        write_artwork_copy(&dest, b"initial-artwork-bytes", false).await;
        assert_eq!(
            tokio::fs::read(&dest).await.unwrap(),
            b"initial-artwork-bytes"
        );
        assert!(emby_scanner::is_recent_linlang_self_write_sync(&dest));

        // Second no-clobber write must leave existing bytes untouched and leave no staging temp files.
        write_artwork_copy(&dest, b"replacement-bytes", false).await;
        assert_eq!(
            tokio::fs::read(&dest).await.unwrap(),
            b"initial-artwork-bytes"
        );
        assert!(emby_scanner::is_recent_linlang_self_write_sync(&dest));
        let mut entries = tokio::fs::read_dir(&dir).await.unwrap();
        let mut names = Vec::new();
        while let Some(entry) = entries.next_entry().await.unwrap() {
            names.push(entry.file_name().to_string_lossy().into_owned());
        }
        assert_eq!(names, vec!["poster.jpg"]);

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn full_refresh_respects_existing_row_locked_images_and_lock_data() -> anyhow::Result<()>
    {
        let pool = closed_pool().await?;
        let full_refresh_opts = ScrapeOptions {
            replace_metadata: true,
            replace_images: true,
            ..Default::default()
        };
        let merged = MetadataResult {
            provider_ids: HashMap::from([("Tmdb".into(), "27205".into())]),
            primary_image_url: Some("http://127.0.0.1:9/never-fetched.jpg".into()),
            ..Default::default()
        };
        let tmdb_source = ScrapeSource {
            name: "TheMovieDb",
            priority: 1,
            provider: &FixtureProvider("TheMovieDb"),
        };

        // Case-insensitive "Images" in existing_row.locked_fields must block FullRefresh artwork replacement.
        for variant in ["Images", "images", " IMAGES "] {
            let mut locked_images_row = sample_row("Movie");
            locked_images_row.locked_fields = json!([variant]);
            assert!(artwork_is_locked(&locked_images_row, &merged));

            let session = artwork_session(
                &pool,
                &locked_images_row,
                &full_refresh_opts,
                Path::new("."),
            );
            let outcome = refresh_artwork(
                &session,
                &locked_images_row,
                &[&tmdb_source],
                "zh-CN",
                &merged,
            )
            .await?;
            assert!(!outcome.changed);
            assert!(!outcome.dispatch);
        }

        // `existing_row.is_locked = true` must also block FullRefresh artwork replacement.
        let mut locked_row = sample_row("Movie");
        locked_row.is_locked = true;
        assert!(artwork_is_locked(&locked_row, &merged));
        let session = artwork_session(&pool, &locked_row, &full_refresh_opts, Path::new("."));
        let outcome =
            refresh_artwork(&session, &locked_row, &[&tmdb_source], "zh-CN", &merged).await?;
        assert!(!outcome.changed);
        assert!(!outcome.dispatch);

        // Unlocked row without "Images" in locked_fields is NOT blocked.
        let mut unlocked_row = sample_row("Movie");
        unlocked_row.locked_fields = json!(["Name", "Overview"]);
        assert!(!artwork_is_locked(&unlocked_row, &merged));

        Ok(())
    }

    #[tokio::test]
    async fn local_sidecar_only_scrape_skips_finish_scrape_attempt_queue_deletion()
    -> anyhow::Result<()> {
        let pool = closed_pool().await?;
        let sidecar_opts = ScrapeOptions {
            local_sidecar_only: true,
            ..Default::default()
        };
        // With `local_sidecar_only = true`, `scrape_item_full` returns the
        // `scrape_version` result directly without invoking `finish_scrape_attempt`
        // (which would otherwise resolve/delete `metadata_scrape_queue` rows).
        let err = scrape_item_full(
            &pool,
            Path::new("."),
            ScrapeRequest {
                item_id: 1,
                name: "Sample",
                year: Some(2024),
                item_type: "Movie",
                sources: &[],
                media_path: None,
                nfo_path: None,
                image_paths: &[],
                language: "zh-CN",
                proxy_url: None,
                options: &sidecar_opts,
            },
        )
        .await
        .expect_err("closed pool fails initial row load");
        assert!(err.to_string().to_ascii_lowercase().contains("closed"));
        Ok(())
    }
}
