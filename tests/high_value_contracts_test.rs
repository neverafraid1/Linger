//! End-to-end contracts for library visibility, playback, search and HTTP caching.

use std::path::{Path, PathBuf};

use emby_db::repo::{collections, images, items, libraries, users};
use reqwest::header::{ACCEPT_ENCODING, CONTENT_ENCODING, ETAG, IF_NONE_MATCH, VARY};
use reqwest::{RequestBuilder, Response};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::fs;
use uuid::Uuid;

use crate::common::{TestApp, empty_media_insert, test_database_url, test_pool, unique_tmdb_id};

struct Catalog {
    app: TestApp,
    pool: PgPool,
    dir: tempfile::TempDir,
}

// Admin counts cover the whole database, and collections share provider identities
// across libraries. Keep those fixtures isolated even when tests run concurrently.
async fn with_catalog<F>(test: impl FnOnce(Catalog) -> F + Send + 'static)
where
    F: Future<Output = ()> + Send + 'static,
{
    let maintenance = test_pool().await;
    let name = format!("linlang_contract_test_{}", Uuid::new_v4().simple());
    let mut url = reqwest::Url::parse(&test_database_url()).unwrap();
    url.set_path(&name);
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE {name}")))
        .execute(&maintenance)
        .await
        .unwrap();

    // Keep cleanup outside the task so failed assertions also remove users and media.
    let result = tokio::spawn(async move {
        let app = TestApp::spawn_with_database_url(url.to_string()).await;
        let pool = emby_db::pool::create_pool(url.as_str(), 2).await.unwrap();
        test(Catalog {
            app,
            pool,
            dir: tempfile::tempdir().unwrap(),
        })
        .await;
    })
    .await;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "DROP DATABASE {name} WITH (FORCE)"
    )))
    .execute(&maintenance)
    .await
    .unwrap();
    if let Err(error) = result {
        std::panic::resume_unwind(error.into_panic());
    }
}

impl Catalog {
    async fn library(&self, name: &str, kind: &str) -> (i64, PathBuf) {
        let path = self.dir.path().join(name);
        fs::create_dir(&path).await.unwrap();
        let id = libraries::insert(&self.pool, name, kind, &json!([path]), &json!({}))
            .await
            .unwrap();
        (id, path)
    }

    async fn admin(&self) -> Viewer<'_> {
        let (id, token, _) = self
            .app
            .create_and_login_user(&self.pool, "admin", true)
            .await;
        Viewer {
            app: &self.app,
            id,
            token,
        }
    }

    async fn viewer(&self, name: &str, folders: &[i64], blocked_tags: &[&str]) -> Viewer<'_> {
        let policy = json!({
            "IsAdministrator": false,
            "EnableAllDevices": true,
            "EnableAllFolders": false,
            "EnabledFolders": folders.iter().map(i64::to_string).collect::<Vec<_>>(),
            "BlockedTags": blocked_tags,
        });
        let id = users::insert(&self.pool, name, "", &policy, &json!({}))
            .await
            .unwrap();
        let token = self
            .app
            .authenticate_token(name, &format!("dev-{name}"))
            .await;
        Viewer {
            app: &self.app,
            id,
            token,
        }
    }
}

struct Viewer<'a> {
    app: &'a TestApp,
    id: Uuid,
    token: String,
}

impl Viewer<'_> {
    fn get(&self, path: &str) -> RequestBuilder {
        self.app.get_auth(path, &self.token)
    }

    async fn items(&self, query: &str) -> Value {
        let url = format!("/emby/Users/{}/Items?{query}", self.id);
        json_ok(self.get(&url)).await
    }

    fn detail_and_playback(&self, id: i64) -> [RequestBuilder; 2] {
        [
            self.get(&format!("/emby/Users/{}/Items/{id}", self.id)),
            self.app
                .post_auth(&format!("/emby/Items/{id}/PlaybackInfo"), &self.token)
                .json(&json!({ "UserId": self.id })),
        ]
    }

    fn video_and_subtitle(&self, id: i64) -> [RequestBuilder; 2] {
        let subtitle = format!("/emby/Videos/{id}/mediasource_{id}/Subtitles/1/Stream.srt");
        [
            self.get(&format!("/emby/Videos/{id}/stream?Static=true")),
            self.get(&subtitle),
        ]
    }
}

async fn ok(request: RequestBuilder) -> Response {
    let response = request.send().await.unwrap();
    assert_eq!(response.status(), 200, "{}", response.url());
    response
}

async fn json_ok(request: RequestBuilder) -> Value {
    ok(request).await.json().await.unwrap()
}

fn assert_hidden(body: &str, forbidden: &[&str]) {
    for &text in forbidden {
        assert!(!body.contains(text), "response leaked {text:?}");
    }
}

async fn assert_concealed(request: RequestBuilder, forbidden: &[&str]) {
    let response = request.send().await.unwrap();
    assert_eq!(response.status(), 404, "{}", response.url());
    assert_hidden(&response.text().await.unwrap(), forbidden);
}

fn page_ids(page: &Value) -> Vec<i64> {
    let items = page["Items"].as_array().unwrap();
    assert_eq!(page["TotalRecordCount"], items.len());
    items
        .iter()
        .map(|item| item["Id"].as_str().unwrap().parse().unwrap())
        .collect()
}

// One second of uncompressed 64x64 I420 video in Matroska. Vary the luma
// so a stream served from the wrong physical file fails a byte comparison.
fn tiny_mkv(luma: u8) -> Vec<u8> {
    let mut bytes = b"\x1a\x45\xdf\xa3\xa3\x42\x86\x81\x01\x42\xf7\x81\x01\x42\xf2\x81\x04\
        \x42\xf3\x81\x08\x42\x82\x88matroska\x42\x87\x81\x02\x42\x85\x81\x02\
        \x18\x53\x80\x67\xff\x15\x49\xa9\x66\x9c\x2a\xd7\xb1\x83\x0f\x42\x40\
        \x4d\x80\x84test\x57\x41\x84test\x44\x89\x84\x44\x7a\x00\x00\
        \x16\x54\xae\x6b\xb7\xae\xb5\xd7\x81\x01\x73\xc5\x81\x01\x83\x81\x01\
        \x9c\x81\x00\x23\xe3\x83\x84\x3b\x9a\xca\x00\x86\x8eV_UNCOMPRESSED\
        \xe0\x8e\xb0\x81\x40\xba\x81\x40\x2e\xb5\x24\x84I420\
        \x1f\x43\xb6\x75\x58\x0a\xe7\x81\x00\xa3\x58\x04\x81\x00\x00\x80"
        .to_vec();
    bytes.extend([luma; 64 * 64]);
    bytes.extend([128; 2 * 32 * 32]);
    bytes
}

async fn movie(library: i64, name: &str, path: &Path, luma: u8) -> items::MediaItemInsert {
    let bytes = tiny_mkv(luma);
    fs::write(path, &bytes).await.unwrap();
    let mut row = empty_media_insert(name.into(), "Movie", library);
    row.path = Some(path.to_str().unwrap().into());
    row.container = Some("mkv".into());
    row.size = Some(bytes.len() as i64);
    row.run_time_ticks = Some(10_000_000);
    row.media_streams = json!([{ "Index": 0, "Type": "Video", "Codec": "rawvideo" }]);
    row
}

struct Version {
    id: i64,
    path: PathBuf,
}

fn assert_sources(body: &Value, expected: &[Version]) {
    let sources = body["MediaSources"].as_array().unwrap();
    assert_eq!(sources.len(), expected.len());
    for (source, Version { id, path }) in sources.iter().zip(expected) {
        assert_eq!(source["Id"], format!("mediasource_{id}"));
        assert_eq!(source["ItemId"], id.to_string());
        assert_eq!(source["Path"], path.to_str().unwrap());
    }
}

async fn subtitled_movie(
    pool: &PgPool,
    library: i64,
    path: PathBuf,
    title: &str,
    tmdb: &str,
    line: &str,
    luma: u8,
) -> Version {
    let mut row = movie(library, title, &path, luma).await;
    let subtitle = path.with_extension("srt");
    let srt = format!("1\n00:00:00,000 --> 00:00:01,000\n{line}\n");
    fs::write(&subtitle, srt).await.unwrap();
    row.provider_ids = json!({ "Tmdb": tmdb });
    row.media_streams.as_array_mut().unwrap().push(json!({
        "Index": 1, "Type": "Subtitle", "Codec": "subrip", "IsExternal": true, "Path": subtitle
    }));
    let (id, _) = items::insert_migrated_item(pool, &row).await.unwrap();
    Version { id, path }
}

async fn assert_playable(viewer: &Viewer<'_>, video: &Version, line: &str, forbidden: &[&str]) {
    let subtitle = video.path.with_extension("srt");
    for request in viewer.detail_and_playback(video.id) {
        let body = json_ok(request).await;
        assert_hidden(&body.to_string(), forbidden);
        assert_sources(&body, std::slice::from_ref(video));
        let stream = &body["MediaSources"][0]["MediaStreams"][1];
        assert_eq!(stream["Type"], "Subtitle");
        assert_eq!(stream["Index"], 1);
        assert_eq!(stream["IsExternal"], true);
        assert_eq!(stream["Path"], subtitle.to_str().unwrap());
    }
    let [stream, subtitles] = viewer.video_and_subtitle(video.id);
    let bytes = ok(stream).await.bytes().await.unwrap();
    let expected = fs::read(&video.path).await.unwrap();
    assert_eq!(bytes.as_ref(), expected.as_slice());
    let text = ok(subtitles).await.text().await.unwrap();
    assert!(text.lines().any(|cue| cue == line));
    assert_hidden(&text, forbidden);
}

#[tokio::test]
#[ignore = "requires PostgreSQL 18"]
async fn test_cross_library_boxset_playback_and_subtitle_acl_isolation() {
    with_catalog(|c| async move {
        let (visible, visible_dir) = c.library("VisibleLib", "movies").await;
        let (hidden, hidden_dir) = c.library("HiddenLib", "movies").await;
        // Give the hidden copy the lower ID so filtering after grouping would lose A1.
        let a2 = subtitled_movie(
            &c.pool,
            hidden,
            hidden_dir.join("hidden.mkv"),
            "Movie A",
            "910001",
            "HIDDEN_SUB_LINE",
            32,
        )
        .await;
        let a1 = subtitled_movie(
            &c.pool,
            visible,
            visible_dir.join("visible.mkv"),
            "Movie A",
            "910001",
            "VISIBLE_SUB_LINE",
            128,
        )
        .await;
        let b = subtitled_movie(
            &c.pool,
            hidden,
            hidden_dir.join("hidden-b.mkv"),
            "Movie B",
            "910002",
            "HIDDEN_SUB_LINE_B",
            224,
        )
        .await;
        let boxset = collections::insert(&c.pool, "Shared movies", None, false)
            .await
            .unwrap();
        collections::add_items(&c.pool, boxset, &[a1.id, a2.id, b.id])
            .await
            .unwrap();
        let admin = c.admin().await;
        let viewer = c.viewer("limited", &[visible], &[]).await;
        let members = format!("ParentId={boxset}&Recursive=true");

        // One representative per content key. Filtering before grouping lets
        // the administrator select either physical copy of the same title.
        assert_eq!(page_ids(&admin.items(&members).await), [a2.id, b.id]);
        for (video, line) in [
            (&a1, "VISIBLE_SUB_LINE"),
            (&a2, "HIDDEN_SUB_LINE"),
            (&b, "HIDDEN_SUB_LINE_B"),
        ] {
            let page = admin.items(&format!("{members}&Ids={}", video.id)).await;
            assert_eq!(page_ids(&page), [video.id]);
            assert_playable(&admin, video, line, &[]).await;
        }

        let forbidden = [
            "HiddenLib",
            "hidden.mkv",
            "hidden.srt",
            "hidden-b.mkv",
            "hidden-b.srt",
            "HIDDEN_SUB_LINE",
            "Movie B",
        ];
        let sets = viewer.items("IncludeItemTypes=BoxSet&Recursive=true").await;
        assert_eq!(page_ids(&sets), [boxset]);
        assert_eq!(sets["Items"][0]["Type"], "BoxSet");
        assert_hidden(&sets.to_string(), &forbidden);
        let page = viewer.items(&members).await;
        assert_eq!(page_ids(&page), [a1.id]);
        assert_hidden(&page.to_string(), &forbidden);
        assert_playable(&viewer, &a1, "VISIBLE_SUB_LINE", &forbidden).await;

        for id in [a2.id, b.id] {
            let page = viewer.items(&format!("{members}&Ids={id}")).await;
            assert!(page_ids(&page).is_empty());
            for request in viewer
                .detail_and_playback(id)
                .into_iter()
                .chain(viewer.video_and_subtitle(id))
            {
                assert_concealed(request, &forbidden).await;
            }
        }
    })
    .await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL 18"]
async fn test_multipart_additional_parts_and_multiversion_ordering_stability() {
    with_catalog(|c| async move {
        let (library, dir) = c.library("Movies", "movies").await;
        let insert_part = async |title: &str, file: &str| {
            let row = movie(library, title, &dir.join(file), 64).await;
            items::insert(&c.pool, &row).await.unwrap()
        };
        // Identical sort names and scrambled IDs force ordering by part number.
        let cd3 = insert_part("Saga", "Saga.2024.cd3.mkv").await;
        let cd1 = insert_part("Saga", "Saga.2024.cd1.mkv").await;
        let cd10 = insert_part("Saga", "Saga.2024.cd10.mkv").await;
        let cd2 = insert_part("Saga", "Saga.2024.cd2.mkv").await;
        insert_part("Saga Bonus", "Saga.2024.Bonus.mkv").await;
        insert_part("Other", "Other.2024.cd1.mkv").await;
        insert_part("Other", "Other.2024.cd2.mkv").await;

        let tmdb = unique_tmdb_id().to_string();
        let mut versions = Vec::new();
        let mut canonical = None;
        for (height, luma) in [(2160, 48), (720, 96), (1080, 144)] {
            let path = dir.join(format!("Multi.2024.{height}p.mkv"));
            let mut row = movie(library, "Multi", &path, luma).await;
            row.provider_ids = json!({ "Tmdb": tmdb });
            row.height = Some(height);
            row.width = Some(height * 16 / 9);
            let (id, entity) = items::insert_migrated_item(&c.pool, &row).await.unwrap();
            assert_eq!(*canonical.get_or_insert(entity), entity);
            versions.push(Version { id, path });
        }

        let viewer = c.viewer("member", &[library], &[]).await;
        let outside = c.viewer("outside", &[], &[]).await;
        let parts = format!("/emby/Videos/{cd1}/AdditionalParts");
        let page = json_ok(viewer.get(&format!("{parts}?UserId={}", viewer.id))).await;
        assert_eq!(page_ids(&page), [cd2, cd3, cd10]);
        let denied = outside.get(&format!("{parts}?UserId={}", outside.id));
        assert_concealed(denied, &["Saga"]).await;

        // Both endpoints order sources by physical version ID, independent of resolution.
        for _ in 0..3 {
            for request in viewer.detail_and_playback(versions[0].id) {
                assert_sources(&json_ok(request).await, &versions);
            }
        }
    })
    .await;
}

async fn seed_season(
    pool: &PgPool,
    library: i64,
    dir: &Path,
    series: i64,
    series_name: &str,
    number: i32,
    episode_count: i32,
) -> (i64, Vec<i64>) {
    let season_name = format!("{series_name} Season {number}");
    let mut season = empty_media_insert(season_name.clone(), "Season", library);
    season.is_folder = true;
    season.is_synthetic = true;
    season.parent_id = Some(series);
    season.series_id = Some(series);
    season.index_number = Some(number);
    let season_id = items::insert(pool, &season).await.unwrap();

    let mut episodes = Vec::new();
    for index in 1..=episode_count {
        let name = format!("{season_name} Episode {index}");
        let path = dir.join(format!("{name}.mkv"));
        fs::write(&path, tiny_mkv(64)).await.unwrap();
        let mut episode = empty_media_insert(name, "Episode", library);
        episode.path = Some(path.to_str().unwrap().into());
        episode.parent_id = Some(season_id);
        episode.series_id = Some(series);
        episode.season_id = Some(season_id);
        episode.parent_index_number = Some(number);
        episode.index_number = Some(index);
        episode.extra_data = json!({ "SeriesName": series_name, "SeasonName": season_name });
        episodes.push(items::insert(pool, &episode).await.unwrap());
    }
    (season_id, episodes)
}

async fn assert_search(viewer: &Viewer<'_>, parent: i64, term: &str, expected: &[i64]) {
    let query = format!("ParentId={parent}&SearchTerm={term}&Recursive=true");
    let page = viewer.items(&query).await;
    let mut actual = page_ids(&page);
    let mut expected = expected.to_vec();
    actual.sort_unstable();
    expected.sort_unstable();
    assert_eq!(actual, expected, "search under parent {parent}");
}

#[tokio::test]
#[ignore = "requires PostgreSQL 18"]
async fn test_scoped_search_ancestors_acl_and_per_user_item_counts() {
    with_catalog(|c| async move {
        let (tv, tv_dir) = c.library("TvLib", "tvshows").await;
        let (movies, movie_dir) = c.library("MovieLib", "movies").await;
        let term = format!("AuroraScope{}", Uuid::new_v4().simple());
        let name_a = format!("{term} Series A");
        let name_b = format!("{term} Series B");
        let add_series = async |name: &str| {
            let mut row = empty_media_insert(name.into(), "Series", tv);
            row.is_folder = true;
            row.is_synthetic = true;
            items::insert(&c.pool, &row).await.unwrap()
        };
        let a = add_series(&name_a).await;
        let b = add_series(&name_b).await;
        let (a1, ep_a1) = seed_season(&c.pool, tv, &tv_dir, a, &name_a, 1, 2).await;
        let (a2, ep_a2) = seed_season(&c.pool, tv, &tv_dir, a, &name_a, 2, 2).await;
        let (b1, ep_b1) = seed_season(&c.pool, tv, &tv_dir, b, &name_b, 1, 1).await;

        // SeriesName and SeasonName are searchable too. Link this episode by ID only.
        let path = tv_dir.join("Interlude.mkv");
        fs::write(&path, tiny_mkv(64)).await.unwrap();
        let mut control = empty_media_insert("Interlude".into(), "Episode", tv);
        control.path = Some(path.to_str().unwrap().into());
        control.parent_id = Some(a1);
        control.series_id = Some(a);
        control.season_id = Some(a1);
        control.parent_index_number = Some(1);
        control.index_number = Some(3);
        let control_id = items::insert(&c.pool, &control).await.unwrap();

        let family = movie_dir.join("pg.mkv");
        let drama = movie_dir.join("r.mkv");
        let mut pg = movie(movies, &format!("{term} Family"), &family, 64).await;
        pg.official_rating = Some("PG".into());
        let pg_id = items::insert(&c.pool, &pg).await.unwrap();
        let mut rated = movie(movies, &format!("{term} Drama"), &drama, 128).await;
        rated.official_rating = Some("R".into());
        rated.tags = json!(["restricted-tag"]);
        let rated_id = items::insert(&c.pool, &rated).await.unwrap();
        for library in [tv, movies] {
            items::refresh_library_item_counts(&c.pool, library)
                .await
                .unwrap();
        }

        let admin = c.admin().await;
        let tv_user = c.viewer("tv", &[tv], &[]).await;
        let movie_user = c.viewer("films", &[movies], &["restricted-tag"]).await;

        // The searcher can see every matching title in both libraries.
        let mut under_a = vec![a1, a2];
        under_a.extend_from_slice(&ep_a1);
        under_a.extend_from_slice(&ep_a2);
        let mut under_tv = vec![a, b, b1, ep_b1[0]];
        under_tv.extend_from_slice(&under_a);
        assert_search(&admin, movies, &term, &[pg_id, rated_id]).await;
        assert_search(&admin, tv, &term, &under_tv).await;
        assert_search(&admin, a, &term, &under_a).await;
        // Interlude is in scope, but only the two seeded titles match the token.
        assert_search(&admin, a1, "Interlude", &[control_id]).await;
        assert_search(&admin, a1, &term, &ep_a1).await;
        assert_search(&movie_user, movies, &term, &[pg_id]).await;

        let path = format!("/emby/Items/{}/Ancestors", ep_a1[0]);
        let ancestors = json_ok(tv_user.get(&path)).await;
        assert_eq!(ancestors.as_array().unwrap().len(), 2);
        assert_eq!(ancestors[0]["Type"], "Season");
        assert_eq!(ancestors[0]["Id"], a1.to_string());
        assert_eq!(ancestors[0]["Name"], format!("{name_a} Season 1"));
        assert_eq!(ancestors[1]["Type"], "Series");
        assert_eq!(ancestors[1]["Id"], a.to_string());
        assert_eq!(ancestors[1]["Name"], name_a);
        let forbidden = [term.as_str(), "Series A", "Season 1", "TvLib"];
        assert_concealed(movie_user.get(&path), &forbidden).await;

        let scopes = [
            (&tv_user, 0, 2, 6),
            (&movie_user, 1, 0, 0),
            (&admin, 2, 2, 6),
        ];
        for (viewer, movies, series, episodes) in scopes {
            let url = format!("/emby/Items/Counts?UserId={}", viewer.id);
            let counts = json_ok(viewer.get(&url)).await;
            assert_eq!(counts["MovieCount"], movies);
            assert_eq!(counts["SeriesCount"], series);
            assert_eq!(counts["EpisodeCount"], episodes);
        }
        let cross_user = tv_user
            .get(&format!("/emby/Items/Counts?UserId={}", movie_user.id))
            .send()
            .await
            .unwrap();
        assert_eq!(cross_user.status(), 403);
        let body = cross_user.text().await.unwrap();
        assert_hidden(&body, &["MovieCount", "MovieLib"]);
    })
    .await;
}

// A 24x24 grayscale PNG with a stored DEFLATE block. The uncompressed scanlines
// keep even the image above the compression middleware's 512-byte threshold.
fn primary_png() -> Vec<u8> {
    let mut png = b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR\
        \x00\x00\x00\x18\x00\x00\x00\x18\x08\x00\x00\x00\x00\xc5\x1c\x62\x24\
        \x00\x00\x02\x63IDAT\x78\x01\x01\x58\x02\xa7\xfd"
        .to_vec();
    png.extend([0; 24 * 25]);
    let trailer = b"\x02\x58\x00\x01\x2a\xdb\x10\x56\x00\x00\x00\x00IEND\xae\x42\x60\x82";
    png.extend_from_slice(trailer);
    png
}

fn weak_etag(response: &Response) -> String {
    let headers = response.headers();
    assert!(
        headers
            .get_all(VARY)
            .iter()
            .flat_map(|value| value.to_str().unwrap().split(','))
            .any(|name| name.trim().eq_ignore_ascii_case("Accept-Encoding")),
        "missing Accept-Encoding in Vary"
    );
    let tag = headers[ETAG].to_str().unwrap();
    let opaque = tag
        .strip_prefix("W/\"")
        .and_then(|s| s.strip_suffix('"'))
        .expect("expected a weak, quoted ETag");
    assert!(!opaque.is_empty());
    assert!(opaque.bytes().all(|b| matches!(b, b'!' | b'#'..=b'~')));
    tag.to_owned()
}

#[tokio::test]
#[ignore = "requires PostgreSQL 18"]
async fn test_http_gzip_and_etag_304_contract_on_json_and_binary_routes() {
    with_catalog(|mut c| async move {
        c.app.client = reqwest::Client::builder().no_gzip().build().unwrap();
        let (library, dir) = c.library("Movies", "movies").await;
        let overview = "An expedition follows the river through the mountains. ".repeat(24);
        let mut movies = Vec::new();
        for n in 0..15 {
            let path = dir.join(format!("movie-{n}.mkv"));
            let mut row = movie(library, &format!("Movie {n}"), &path, 64 + n).await;
            row.overview = Some(overview.clone());
            let (id, entity, _) = items::insert_with_status(&c.pool, &row).await.unwrap();
            movies.push((id, entity));
        }
        let (id, entity) = movies[0];
        let video = fs::read(dir.join("movie-0.mkv")).await.unwrap();
        assert!(video.len() > 4096);
        let image = primary_png();
        assert!(image.len() > 512);
        let poster = dir.join("poster.png");
        fs::write(&poster, &image).await.unwrap();
        // Entity upserts synchronize ImageTags in the same transaction.
        images::upsert_owner_image(
            &c.pool,
            "Entity",
            entity,
            "Primary",
            0,
            poster.to_str().unwrap(),
            "primary-test-tag",
            Some(24),
            Some(24),
            image.len() as i64,
            "png",
        )
        .await
        .unwrap();

        let viewer = c.viewer("viewer", &[library], &[]).await;
        let uid = viewer.id;
        let query = format!("ParentId={library}&Recursive=true&Fields=Overview");
        let url = format!("/emby/Users/{uid}/Items?{query}");
        let movie_id = id.to_string();
        let assert_page = |page: &Value, favorite: bool| {
            assert_eq!(page_ids(page).len(), 15);
            let movie = page["Items"]
                .as_array()
                .unwrap()
                .iter()
                .find(|item| item["Id"] == movie_id)
                .unwrap();
            assert_eq!(movie["Overview"], overview);
            assert_eq!(movie["ImageTags"]["Primary"], "primary-test-tag");
            assert_eq!(movie["UserData"]["IsFavorite"], favorite);
        };

        let plain = ok(viewer.get(&url)).await;
        assert!(!plain.headers().contains_key(CONTENT_ENCODING));
        let etag = weak_etag(&plain);
        let plain = plain.bytes().await.unwrap();
        assert!(plain.len() > 512);
        assert_page(&serde_json::from_slice(&plain).unwrap(), false);

        let gzip = ok(viewer.get(&url).header(ACCEPT_ENCODING, "gzip")).await;
        assert_eq!(gzip.headers()[CONTENT_ENCODING], "gzip");
        assert_eq!(weak_etag(&gzip), etag);
        let compressed = gzip.bytes().await.unwrap();
        assert!(compressed.starts_with(b"\x1f\x8b"));
        assert!(compressed.len() < plain.len());
        // The integration test crate has no direct flate2 dependency.
        let wire = c.dir.path().join("items.json.gz");
        fs::write(&wire, &compressed).await.unwrap();
        let decoded = tokio::process::Command::new("gzip")
            .arg("-dc")
            .arg(wire)
            .output()
            .await
            .expect("gzip is required to decode the wire response");
        assert!(
            decoded.status.success(),
            "gzip failed: {}",
            String::from_utf8_lossy(&decoded.stderr)
        );
        assert_eq!(decoded.stdout.as_slice(), plain.as_ref());

        for request in [
            viewer.get(&url),
            viewer.get(&url).header(ACCEPT_ENCODING, "gzip"),
        ] {
            let response = request.header(IF_NONE_MATCH, &etag).send().await.unwrap();
            assert_eq!(response.status(), 304);
            assert_eq!(weak_etag(&response), etag);
            assert!(response.bytes().await.unwrap().is_empty());
        }

        let favorite_url = format!("/emby/Users/{uid}/FavoriteItems/{id}");
        let favorite = json_ok(c.app.post_auth(&favorite_url, &viewer.token)).await;
        assert_eq!(favorite["IsFavorite"], true);
        let updated = ok(viewer.get(&url).header(IF_NONE_MATCH, &etag)).await;
        assert_ne!(weak_etag(&updated), etag);
        assert_page(&updated.json().await.unwrap(), true);

        let poster = viewer.get(&format!("/emby/Items/{id}/Images/Primary"));
        let response = ok(poster.header(ACCEPT_ENCODING, "gzip")).await;
        assert!(!response.headers().contains_key(CONTENT_ENCODING));
        let bytes = response.bytes().await.unwrap();
        assert!(bytes.starts_with(b"\x89PNG"));
        assert_eq!(bytes.as_ref(), image.as_slice());

        let stream = viewer.get(&format!("/emby/Videos/{id}/stream?Static=true"));
        let response = ok(stream.header(ACCEPT_ENCODING, "gzip")).await;
        assert!(!response.headers().contains_key(CONTENT_ENCODING));
        assert_eq!(response.bytes().await.unwrap().as_ref(), video.as_slice());
    })
    .await;
}
