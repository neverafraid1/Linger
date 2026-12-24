//! Emby requests used by Filmly, Yamby, VidHub and Hills.

use chrono::Utc;
use emby_db::repo::{
    collections, images, items, libraries, people, playstate, sessions, tasks, users,
};
use reqwest::{RequestBuilder, Response};
use serde_json::{Value, json};
use sqlx::PgPool;
use std::path::{Path, PathBuf};
use uuid::Uuid;

use crate::common::{TestApp, empty_media_insert, insert_test_library, test_pool};

const RUNTIME: i64 = 36_000_000_000;
const POSITION: i64 = 6_000_000_000;

async fn response(request: RequestBuilder, status: u16) -> Response {
    let response = request.send().await.unwrap();
    assert_eq!(response.status(), status, "{}", response.url());
    response
}

async fn json_response(request: RequestBuilder) -> Value {
    response(request, 200).await.json().await.unwrap()
}

fn item_ids(items: &Value) -> Vec<i64> {
    items
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["Id"].as_str().unwrap().parse().unwrap())
        .collect()
}

fn assert_page(page: &Value, expected: &[i64]) {
    assert_eq!(page["TotalRecordCount"], expected.len(), "{page}");
    let mut actual = item_ids(&page["Items"]);
    let mut expected = expected.to_vec();
    actual.sort_unstable();
    expected.sort_unstable();
    assert_eq!(actual, expected, "{page}");
}

// Keep requests with an empty ParentId independent of other tests' libraries.
async fn viewer(app: &TestApp, pool: &PgPool, name: &str, libraries: &[i64]) -> (Uuid, String) {
    let policy = json!({
        "IsAdministrator": false,
        "EnableAllDevices": true,
        "EnableAllFolders": false,
        "EnabledFolders": libraries.iter().map(i64::to_string).collect::<Vec<_>>()
    });
    let uid = users::insert(pool, name, "", &policy, &json!({}))
        .await
        .unwrap();
    let token = app.authenticate_token(name, &format!("dev-{name}")).await;
    (uid, token)
}

fn video(library: i64, kind: &str, name: &str) -> items::MediaItemInsert {
    let mut row = empty_media_insert(name.into(), kind, library);
    row.path = Some(format!("/media/{library}/{name}.mkv"));
    row.overview = Some(format!("Overview of {name}"));
    row.run_time_ticks = Some(RUNTIME);
    row.container = Some("mkv".into());
    row.video_codec = Some("h264".into());
    row.audio_codec = Some("aac".into());
    row.size = Some(500_000_000);
    row.media_streams = json!([
        {"Type": "Video", "Index": 0, "Codec": "h264", "Width": 1920, "Height": 1080},
        {"Type": "Audio", "Index": 1, "Codec": "aac"}
    ]);
    row
}

fn cast(label: &str) -> Value {
    json!([
        {"Id": format!("actor-{label}"), "Name": format!("Lead {label}"),
         "Type": "Actor", "Role": "Pilot", "SortOrder": 0},
        {"Id": format!("director-{label}"), "Name": format!("Director {label}"),
         "Type": "Director", "SortOrder": 1}
    ])
}

async fn remove_cast(pool: &PgPool, credits: &Value) {
    sqlx::query("DELETE FROM people WHERE identity_key IN ($1, $2)")
        .bind(credits[0]["Id"].as_str().unwrap())
        .bind(credits[1]["Id"].as_str().unwrap())
        .execute(pool)
        .await
        .unwrap();
}

struct Season {
    id: i64,
    episodes: [i64; 2],
}

struct Show {
    id: i64,
    seasons: Vec<Season>,
}

impl Show {
    fn credited_ids(&self) -> Vec<i64> {
        std::iter::once(self.id)
            .chain(self.seasons.iter().flat_map(|season| season.episodes))
            .collect()
    }
}

// Use real Season IDs in addition to season numbers so clients can target either level.
async fn seed_show(
    pool: &PgPool,
    library: i64,
    title: &str,
    season_count: i32,
    credits: &Value,
) -> Show {
    let mut series = empty_media_insert(title.into(), "Series", library);
    series.is_folder = true;
    series.is_synthetic = true;
    series.people = credits.clone();
    let id = items::insert(pool, &series).await.unwrap();
    let mut seasons = Vec::new();
    for number in 1..=season_count {
        let mut season = empty_media_insert(format!("Season {number}"), "Season", library);
        season.is_folder = true;
        season.is_synthetic = true;
        season.parent_id = Some(id);
        season.series_id = Some(id);
        season.index_number = Some(number);
        let season_id = items::insert(pool, &season).await.unwrap();
        let mut episodes = [0; 2];
        for (index, episode_id) in (1..=2).zip(&mut episodes) {
            let name = format!("S{number:02}E{index:02}");
            let mut episode = video(library, "Episode", &name);
            episode.path = Some(format!("/media/{library}/{title}/{name}.mkv"));
            episode.parent_id = Some(season_id);
            episode.series_id = Some(id);
            episode.season_id = Some(season_id);
            episode.index_number = Some(index);
            episode.parent_index_number = Some(number);
            episode.people = credits.clone();
            *episode_id = items::insert(pool, &episode).await.unwrap();
        }
        seasons.push(Season {
            id: season_id,
            episodes,
        });
    }
    Show { id, seasons }
}

async fn make_resumable(pool: &PgPool, user: Uuid, item: i64) {
    playstate::update_from_user_data(pool, user, item, POSITION, false, Some(1))
        .await
        .unwrap();
}

// Red, green and blue 1x1 PNGs share a header and trailer. Distinct pixels
// catch a route returning a poster or a placeholder for every image type.
fn artwork(kind: &str) -> Vec<u8> {
    let data = match kind {
        "Primary" => b"\x78\x9c\x63\xf8\xcf\xc0\0\0\x03\x01\x01\0\xc9\xfe\x92\xef",
        "Logo" => b"\x78\x9c\x63\x60\xf8\xcf\0\0\x02\x02\x01\0\x7b\x09\x81\x78",
        "Backdrop" => b"\x78\x9c\x63\x60\x60\xf8\x0f\0\x01\x03\x01\0\x08\x89\xc2\xec",
        _ => panic!("unknown artwork type {kind}"),
    };
    let header = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x01\0\0\0\x01\
                   \x08\x02\0\0\0\x90wS\xde\0\0\0\x0cIDAT";
    let mut png = header.to_vec();
    png.extend_from_slice(data);
    png.extend_from_slice(b"\0\0\0\0IEND\xae\x42\x60\x82");
    png
}

async fn seed_artwork(pool: &PgPool, root: &Path, id: i64) {
    let entity = items::entity_id_for_version(pool, id)
        .await
        .unwrap()
        .unwrap();
    for kind in ["Primary", "Logo", "Backdrop"] {
        let tag = format!("{id}-{kind}");
        let path = root.join(format!("{tag}.png"));
        let bytes = artwork(kind);
        tokio::fs::write(&path, &bytes).await.unwrap();
        // Entity image writes synchronize both tag fields in the same transaction.
        images::upsert_owner_image(
            pool,
            "Entity",
            entity,
            kind,
            0,
            path.to_str().unwrap(),
            &tag,
            Some(1),
            Some(1),
            bytes.len() as i64,
            "png",
        )
        .await
        .unwrap();
    }
}

async fn project_cast(pool: &PgPool, root: &Path, credits: &Value, ids: &[i64]) -> i64 {
    let first = ids[0];
    people::materialize_item_credits(pool, first).await.unwrap();
    let key = credits[0]["Id"].as_str().unwrap();
    let portrait = root.join(format!("{key}.png"));
    tokio::fs::write(&portrait, artwork("Primary"))
        .await
        .unwrap();
    people::set_local_image(pool, key, portrait.to_str().unwrap(), "portrait")
        .await
        .unwrap();
    for &id in ids {
        people::cache_item_person_projection(pool, id)
            .await
            .unwrap();
    }
    let actor = people::get_by_identity(pool, key).await.unwrap().unwrap();
    actor.id
}

fn assert_cast(item: &Value, actor: i64, expected_type: &str) {
    let people = item["People"].as_array().unwrap();
    assert!(people.iter().all(|p| p["Type"] != "Person"));
    let actor_id = actor.to_string();
    let lead = people
        .iter()
        .find(|p| p["Id"] == actor_id)
        .expect("missing actor credit");
    assert_eq!(lead["Type"], expected_type);
    assert_eq!(lead["Role"], "Pilot");
    assert_eq!(lead["PrimaryImageTag"], "portrait");
    if expected_type == "Actor" {
        assert!(people.iter().any(|p| p["Type"] == "Director"));
    }
}

#[tokio::test]
#[ignore = "requires PostgreSQL 18"]
async fn test_client_compat_filmly_artwork_people_and_detail_fields() {
    let app = TestApp::spawn().await;
    let pool = test_pool().await;
    let name = format!("filmly-{}", Uuid::new_v4().simple());
    let root = tempfile::tempdir().unwrap();
    let movies = insert_test_library(&pool, &format!("{name}-movies"), "movies").await;
    let tv = insert_test_library(&pool, &format!("{name}-tv"), "tvshows").await;
    let (uid, token, _) = app.create_and_login_user(&pool, &name, false).await;
    let credits = cast(&name);
    let mut movie = video(movies, "Movie", "Flight");
    movie.people = credits.clone();
    let movie_id = items::insert(&pool, &movie).await.unwrap();
    let show = seed_show(&pool, tv, "Flight School", 1, &credits).await;
    let series_id = show.id;
    let season = &show.seasons[0];
    let [pilot, next] = season.episodes;
    let mut ids = show.credited_ids();
    ids.push(movie_id);
    let actor = project_cast(&pool, root.path(), &credits, &ids).await;
    make_resumable(&pool, uid, movie_id).await;
    playstate::mark_played(&pool, uid, pilot, Utc::now())
        .await
        .unwrap();

    let items_url = format!("/emby/Users/{uid}/Items");
    for (id, kind) in [(movie_id, "Movie"), (series_id, "Series")] {
        seed_artwork(&pool, root.path(), id).await;
        let path = format!("{items_url}/{id}?Fields=ShareLevel");
        let item = json_response(app.get_auth(&path, &token)).await;
        assert_eq!(item["Id"], id.to_string());
        assert_eq!(item["Type"], kind);
        assert_eq!(item["ImageTags"]["Primary"], format!("{id}-Primary"));
        assert_eq!(item["ImageTags"]["Logo"], format!("{id}-Logo"));
        assert_eq!(item["BackdropImageTags"], json!([format!("{id}-Backdrop")]));
        assert_cast(&item, actor, "Actor");
    }

    for id in [season.id, pilot] {
        let item = json_response(app.get_auth(&format!("{items_url}/{id}"), &token)).await;
        assert_eq!(item["Id"], id.to_string());
        assert_eq!(item["ParentBackdropItemId"], series_id.to_string());
        assert_eq!(
            item["ParentBackdropImageTags"],
            json!([format!("{series_id}-Backdrop")])
        );
        assert_eq!(item["ParentLogoItemId"], series_id.to_string());
        assert_eq!(item["ParentLogoImageTag"], format!("{series_id}-Logo"));
        if id == pilot {
            assert_cast(&item, actor, "GuestStar");
        }
    }

    for kind in ["Backdrop", "Logo", "Primary"] {
        let path = format!("/emby/Items/{series_id}/Images/{kind}");
        let image = response(app.get_auth(&path, &token), 200).await;
        assert_eq!(image.headers()["content-type"], "image/png");
        let bytes = image.bytes().await.unwrap();
        assert_eq!(bytes.as_ref(), artwork(kind).as_slice());
    }

    let resume = format!(
        "{items_url}/Resume?EnableImageTypes=Primary,Backdrop,Thumb&MediaTypes=Video\
         &SortBy=DatePlayed&StartIndex=0&Limit=18&Recursive=true"
    );
    let page = json_response(app.get_auth(&resume, &token)).await;
    assert_page(&page, &[movie_id]);
    let resumed = &page["Items"][0];
    assert_eq!(resumed["UserData"]["PlaybackPositionTicks"], POSITION);
    let tags = &resumed["ImageTags"];
    assert_eq!(tags["Primary"], format!("{movie_id}-Primary"));
    assert!(tags.get("Logo").is_none());

    let latest = format!("{items_url}/Latest?ParentId={tv}&Limit=15");
    let rows = json_response(app.get_auth(&latest, &token)).await;
    assert_eq!(item_ids(&rows), [series_id]);
    let seasons = format!("/emby/Shows/{series_id}/Seasons");
    let page = json_response(app.get_auth(&seasons, &token)).await;
    assert_page(&page, &[season.id]);
    let next_up =
        format!("/emby/Shows/NextUp?SeriesId={series_id}&Limit=1&EnableTotalRecordCount=false");
    let page = json_response(app.get_auth(&next_up, &token)).await;
    assert_eq!(item_ids(&page["Items"]), [next]);
    assert_eq!(page["TotalRecordCount"], 0);

    libraries::delete(&pool, movies).await.unwrap();
    libraries::delete(&pool, tv).await.unwrap();
    remove_cast(&pool, &credits).await;
    users::delete(&pool, uid).await.unwrap();
}

async fn assert_refresh_library(app: &TestApp, pool: &PgPool, token: &str) {
    let list = json_response(app.get_auth("/ScheduledTasks", token)).await;
    let task = list
        .as_array()
        .unwrap()
        .iter()
        .find(|task| task["Key"] == "RefreshLibrary")
        .expect("missing RefreshLibrary task");
    let id = task["Id"].as_str().unwrap();
    let before = tasks::get_by_id(pool, id).await.unwrap().unwrap();
    assert_eq!(before.key, "RefreshLibrary");
    assert_eq!(before.state, "Idle");
    let path = format!("/ScheduledTasks/Running/{id}");
    response(app.post_auth(&path, token), 204).await;

    // TestApp queues the scan without a worker. Restore only the dispatch fields
    // and preserve any schedule another test changed while the task was running.
    let restored = sqlx::query(
        "UPDATE scheduled_tasks SET state = 'Idle', current_progress = $2, started_at = $3,
             next_run_at = CASE WHEN triggers = $4 THEN $5 ELSE next_run_at END
         WHERE id = $1 AND state = 'Running'",
    )
    .bind(id)
    .bind(before.current_progress)
    .bind(before.started_at)
    .bind(before.triggers)
    .bind(before.next_run_at)
    .execute(pool)
    .await
    .unwrap();
    assert_eq!(restored.rows_affected(), 1);
}

async fn local_movie(pool: &PgPool, library: i64, root: &Path, name: &str) -> (i64, PathBuf) {
    let path = root.join(format!("{name}.mkv"));
    tokio::fs::write(&path, name.as_bytes()).await.unwrap();
    let mut movie = video(library, "Movie", name);
    movie.path = Some(path.to_str().unwrap().into());
    movie.size = Some(name.len() as i64);
    (items::insert(pool, &movie).await.unwrap(), path)
}

#[tokio::test]
#[ignore = "requires PostgreSQL 18"]
async fn test_client_compat_yamby_tasks_delete_and_season_routes() {
    let app = TestApp::spawn().await;
    let pool = test_pool().await;
    let name = format!("yamby-{}", Uuid::new_v4().simple());
    let root = tempfile::tempdir().unwrap();
    // Explicit empty fetcher lists keep metadata requests offline even with provider keys.
    let movies = libraries::insert(
        &pool,
        &format!("{name}-movies"),
        "movies",
        &json!([root.path()]),
        &json!({
            "TypeOptions": [{"Type": "Movie", "MetadataFetchers": [], "ImageFetchers": []}]
        }),
    )
    .await
    .unwrap();
    let tv = insert_test_library(&pool, &format!("{name}-tv"), "tvshows").await;
    let (uid, token) = viewer(&app, &pool, &name, &[movies, tv]).await;
    let admin_name = format!("{name}-admin");
    let admin_id = users::insert(
        &pool,
        &admin_name,
        "",
        &json!({
            "IsAdministrator": true,
            "EnableAllFolders": true,
            "EnableAllDevices": true,
            "EnableContentDeletion": true
        }),
        &json!({}),
    )
    .await
    .unwrap();
    let admin = app.authenticate_token(&admin_name, &admin_name).await;
    assert_refresh_library(&app, &pool, &admin).await;

    let (first, first_path) = local_movie(&pool, movies, root.path(), "First").await;
    let (second, second_path) = local_movie(&pool, movies, root.path(), "Second").await;
    let show = seed_show(&pool, tv, "Two seasons", 2, &json!([])).await;
    let season = &show.seasons[1];
    let season_id = season.id;
    let path = format!(
        "/emby/Shows/{season_id}/Episodes?UserId={uid}&SeasonId={season_id}\
         &Fields=BasicSyncInfo,Overview"
    );
    let page = json_response(app.get_auth(&path, &token)).await;
    assert_page(&page, &season.episodes);
    for episode in page["Items"].as_array().unwrap() {
        assert_eq!(episode["SeasonId"], season_id.to_string());
        assert_eq!(episode["SeriesId"], show.id.to_string());
        assert_eq!(episode["SupportsSync"], true);
        assert!(episode["Overview"].is_string());
    }

    playstate::set_favorite(&pool, uid, second, true)
        .await
        .unwrap();
    let items_url = format!("/emby/Users/{uid}/Items");
    for parent in ["ParentId=", "ParentId"] {
        let path = format!(
            "{items_url}?Recursive=true&{parent}&IncludeItemTypes=Movie\
             &SortBy=IsFavoriteOrLiked,Random&SortOrder=Descending&Fields=BasicSyncInfo,OverView"
        );
        let page = json_response(app.get_auth(&path, &token)).await;
        // Each favorite group has just one member, so Random cannot change the order.
        assert_eq!(item_ids(&page["Items"]), [second, first]);
        assert_eq!(page["Items"][0]["Overview"], "Overview of Second");
        assert_eq!(page["Items"][0]["SupportsSync"], true);
    }

    let lists = format!("{items_url}?Recursive=true&IncludeItemTypes=Playlist,BoxSet");
    let collection = collections::insert_with_items(&pool, &name, Some(uid), &[first], false)
        .await
        .unwrap();
    let path = format!("{lists}&ListItemIds={second}");
    assert_page(&json_response(app.get_auth(&path, &token)).await, &[]);
    let path = format!("{lists}&ListItemIds={second}&Ids={collection}");
    assert_page(&json_response(app.get_auth(&path, &token)).await, &[]);
    let path = format!("{lists}&ListItemIds={first}&Ids={collection}");
    let page = json_response(app.get_auth(&path, &token)).await;
    assert_page(&page, &[collection]);
    assert_eq!(page["Items"][0]["Type"], "BoxSet");
    collections::delete(&pool, collection).await.unwrap();

    let remote_images = format!("/Items/{first}/RemoteImages");
    let remote_search = "/Items/RemoteSearch/Movie";
    let search = json!({"ItemId": first.to_string(), "SearchInfo": {"Name": "First"}});
    response(app.get(&remote_images), 401).await;
    response(app.post(remote_search).json(&search), 401).await;
    let picker = json_response(app.get_auth(&remote_images, &admin)).await;
    assert_eq!(picker["Images"], json!([]));
    assert_eq!(picker["TotalRecordCount"], 0);
    assert!(picker["Providers"].is_array());
    let results = json_response(app.post_auth(remote_search, &admin).json(&search)).await;
    assert_eq!(results, json!([]));

    let post = format!("/emby/Items/{first}/Delete");
    let delete = format!("/emby/Items/{second}");
    for (id, path, contents, restricted, allowed) in [
        (
            first,
            first_path,
            "First",
            app.post_auth(&post, &token),
            app.post_auth(&post, &admin),
        ),
        (
            second,
            second_path,
            "Second",
            app.delete_auth(&delete, &token),
            app.delete_auth(&delete, &admin),
        ),
    ] {
        let denied = response(restricted, 400).await;
        assert_eq!(denied.text().await.unwrap(), "Item cannot be deleted");
        assert!(items::get_by_id(&pool, id).await.unwrap().is_some());
        assert_eq!(tokio::fs::read_to_string(&path).await.unwrap(), contents);

        response(allowed, 204).await;
        assert!(items::get_by_id(&pool, id).await.unwrap().is_none());
        assert!(!tokio::fs::try_exists(path).await.unwrap());
    }

    libraries::delete(&pool, tv).await.unwrap();
    libraries::delete(&pool, movies).await.unwrap();
    users::delete(&pool, uid).await.unwrap();
    users::delete(&pool, admin_id).await.unwrap();
}

#[tokio::test]
#[ignore = "requires PostgreSQL 18"]
async fn test_client_compat_vidhub_episodes_season_scope_and_playback_flow() {
    let app = TestApp::spawn_with_background_workers().await;
    let pool = test_pool().await;
    let name = format!("vidhub-{}", Uuid::new_v4().simple());
    let root = tempfile::tempdir().unwrap();
    let library = insert_test_library(&pool, &name, "tvshows").await;
    let (uid, token, session_id) = app.create_and_login_user(&pool, &name, false).await;
    let cast_a = cast(&format!("{name}-a"));
    let cast_b = cast(&format!("{name}-b"));
    let a = seed_show(&pool, library, "Series A 黑袍纠察队", 2, &cast_a).await;
    let b = seed_show(&pool, library, "Series B", 1, &cast_b).await;
    let credits_a = a.credited_ids();
    let actor = project_cast(&pool, root.path(), &cast_a, &credits_a).await;
    project_cast(&pool, root.path(), &cast_b, &b.credited_ids()).await;

    let episodes = format!("/emby/Shows/{}/Episodes?UserId={uid}", a.id);
    // The same season number exists in both shows. SeasonId wins even when
    // it belongs to a different series from the one in the URL.
    for (series, season) in [(a.id, &a.seasons[0]), (b.id, &b.seasons[0])] {
        let path = format!("{episodes}&SeasonId={}", season.id);
        let page = json_response(app.get_auth(&path, &token)).await;
        assert_page(&page, &season.episodes);
        for episode in page["Items"].as_array().unwrap() {
            assert_eq!(episode["Type"], "Episode");
            assert_eq!(episode["SeriesId"], series.to_string());
            assert_eq!(episode["SeasonId"], season.id.to_string());
            assert_eq!(episode["ParentIndexNumber"], 1);
        }
    }
    let stale = format!("{episodes}&SeasonId=999999999");
    response(app.get_auth(&stale, &token), 404).await;

    let items_url = format!("/emby/Users/{uid}/Items");
    let search = format!("{items_url}?ParentId={library}&Recursive=true&IncludeItemTypes=Series");
    for term in ["黑袍纠察队", "hpjcd"] {
        let request = app.get_auth(&search, &token).query(&[("SearchTerm", term)]);
        assert_page(&json_response(request).await, &[a.id]);
    }
    let path = format!("{items_url}/{actor}");
    let person = json_response(app.get_auth(&path, &token)).await;
    assert_eq!(person["Id"], actor.to_string());
    assert_eq!(person["Type"], "Person");
    assert_eq!(person["Name"], cast_a[0]["Name"]);
    assert_eq!(person["ImageTags"]["Primary"], "portrait");
    let path = format!("{items_url}?PersonIds={actor}&Recursive=true");
    let page = json_response(app.get_auth(&path, &token)).await;
    assert_page(&page, &credits_a);

    let episode = a.seasons[0].episodes[0];
    let path = format!("/emby/Items/{episode}/PlaybackInfo");
    let info = json_response(
        app.post_auth(&path, &token)
            .json(&json!({"UserId": uid.to_string(), "EnableDirectStream": true})),
    )
    .await;
    let play_session = info["PlaySessionId"].as_str().unwrap();
    let source = &info["MediaSources"][0];
    let source_id = source["Id"].as_str().unwrap();
    assert!(!play_session.is_empty() && !source_id.is_empty());
    assert_eq!(source["ItemId"], episode.to_string());
    assert_eq!(source["RunTimeTicks"], RUNTIME);

    for (path, position, playing) in [
        ("/emby/Sessions/Playing", 0, Some(episode)),
        ("/emby/Sessions/Playing/Progress", POSITION, Some(episode)),
        ("/emby/Sessions/Playing/Stopped", POSITION * 2, None),
    ] {
        let report = json!({
            "ItemId": episode.to_string(),
            "MediaSourceId": source_id,
            "PlaySessionId": play_session,
            "PlayMethod": "DirectStream",
            "PositionTicks": position
        });
        response(app.post_auth(path, &token).json(&report), 204).await;
        app.flush_background_workers().await.unwrap();
        let session = sessions::get_by_id(&pool, &session_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(session.now_playing_item_id, playing, "{path}");
        let state = playstate::get(&pool, uid, episode).await.unwrap().unwrap();
        assert_eq!(state.playback_position_ticks, position, "{path}");
        assert_eq!(state.play_count, 1, "{path}");
        assert!(!state.played, "{path}");
    }

    libraries::delete(&pool, library).await.unwrap();
    remove_cast(&pool, &cast_a).await;
    remove_cast(&pool, &cast_b).await;
    users::delete(&pool, uid).await.unwrap();
}

#[tokio::test]
#[ignore = "requires PostgreSQL 18"]
async fn test_client_compat_hills_case_insensitivity_blank_params_and_filters() {
    let app = TestApp::spawn().await;
    let pool = test_pool().await;
    let name = format!("hills-{}", Uuid::new_v4().simple());
    let library = insert_test_library(&pool, &name, "movies").await;
    let (uid, token) = viewer(&app, &pool, &name, &[library]).await;
    let mut movies = [0; 4];
    let titles = ["Amber", "B.D. Summer", "Cove", "D. Orbit"];
    for (id, title) in movies.iter_mut().zip(titles) {
        let movie = video(library, "Movie", title);
        *id = items::insert(&pool, &movie).await.unwrap();
    }
    let [unwatched, resumable, favorite, both] = movies;
    for id in [resumable, both] {
        make_resumable(&pool, uid, id).await;
    }
    for id in [favorite, both] {
        playstate::set_favorite(&pool, uid, id, true).await.unwrap();
    }

    let items_url = format!("/emby/Users/{uid}/Items");
    let camel = format!(
        "{items_url}?parentId={library}&includeItemTypes=Movie&sortBy=SortName\
         &sortOrder=Descending&recursive=true&startIndex=1&limit=2&fields=Overview,SortName"
    );
    let pascal = format!(
        "{items_url}?ParentId={library}&IncludeItemTypes=Movie&SortBy=SortName\
         &SortOrder=Descending&Recursive=true&StartIndex=1&Limit=2&Fields=Overview,SortName"
    );
    let camel_response = response(app.get_auth(&camel, &token), 200).await;
    let pascal_response = response(app.get_auth(&pascal, &token), 200).await;
    let camel_bytes = camel_response.bytes().await.unwrap();
    let pascal_bytes = pascal_response.bytes().await.unwrap();
    assert_eq!(camel_bytes, pascal_bytes);
    let page: Value = serde_json::from_slice(&camel_bytes).unwrap();
    assert_eq!(page["TotalRecordCount"], 4);
    assert_eq!(item_ids(&page["Items"]), [favorite, resumable]);
    assert_eq!(page["Items"][0]["Overview"], "Overview of Cove");

    for params in [
        "Limit=&StartIndex=&IsFavorite=&Recursive=&ParentId=",
        "Limit&StartIndex&IsFavorite&Recursive&ParentId",
    ] {
        let path = format!("{items_url}?{params}");
        let root = json_response(app.get_auth(&path, &token)).await;
        assert_page(&root, &[library]);
    }

    let browse = format!("{items_url}?ParentId={library}&IncludeItemTypes=Movie&Recursive=true");
    let page = json_response(app.get_auth(&browse, &token)).await;
    assert_eq!(
        item_ids(&page["Items"]),
        [unwatched, resumable, favorite, both]
    );
    assert_eq!(page["Items"][0]["UserData"]["Played"], false);
    assert_eq!(page["Items"][0]["UserData"]["PlaybackPositionTicks"], 0);
    for (filter, expected) in [
        ("IsResumable", [resumable, both]),
        ("IsFavorite", [favorite, both]),
    ] {
        let path = format!("{browse}&Filters={filter}");
        assert_page(&json_response(app.get_auth(&path, &token)).await, &expected);
    }
    let path = format!("{browse}&Filters=IsResumable,IsFavorite");
    let page = json_response(app.get_auth(&path, &token)).await;
    assert_page(&page, &[both]);
    let data = &page["Items"][0]["UserData"];
    assert_eq!(data["IsFavorite"], true);
    assert_eq!(data["PlaybackPositionTicks"], POSITION);

    let path = format!("{browse}&SearchTerm=d.");
    let page = json_response(app.get_auth(&path, &token)).await;
    assert_page(&page, &[resumable, both]);

    libraries::delete(&pool, library).await.unwrap();
    users::delete(&pool, uid).await.unwrap();
}
