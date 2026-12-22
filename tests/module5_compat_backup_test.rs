//! Module 5 contract tests: Emby wire-contract edge cases (Tags/Add|Delete,
//! Playlists/Items/Delete without JSON body, system root ParentId=2,
//! Person UserData.IsFavorite, Movie Recommendations ParentId scoping,
//! Environment/ParentPath valid JSON string, local Download Content-Disposition,
//! SupportsRemoteControl, Collection child EnableUserData & IncludeItemTypes).

use chrono::Utc;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::common::TestApp;

fn test_database_url() -> String {
    std::env::var("TEST_DATABASE_URL")
        .or_else(|_| std::env::var("DATABASE_URL"))
        .unwrap_or_else(|_| "postgres://linlang:password@localhost:5432/linlang_test".into())
}

async fn test_pool() -> sqlx::PgPool {
    let pool = emby_db::pool::create_pool(&test_database_url(), 4)
        .await
        .expect("Cannot connect to test database");
    emby_db::pool::run_migrations(&pool)
        .await
        .expect("Test database migration failed");
    pool
}

async fn authenticate(app: &TestApp, username: &str, device_id: &str) -> (String, String) {
    let auth_header = format!(
        r#"MediaBrowser Client="Module5Test", Device="Test", DeviceId="{device_id}", Version="1.0""#
    );
    let resp = app
        .post("/Users/AuthenticateByName")
        .header("X-Emby-Authorization", auth_header)
        .json(&json!({ "Username": username, "Pw": "" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "auth failed for {username}");
    let body: Value = resp.json().await.unwrap();
    (
        body["AccessToken"].as_str().unwrap().to_string(),
        body["SessionInfo"]["Id"].as_str().unwrap().to_string(),
    )
}

#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn tags_playlist_delete_and_root_parent_id_contracts() {
    let app = TestApp::spawn().await;
    let pool = test_pool().await;
    let suffix = Uuid::new_v4().simple().to_string();

    let admin_id = emby_db::repo::users::insert(
        &pool,
        &format!("m5-admin-{suffix}"),
        "",
        &json!({ "IsAdministrator": true, "EnableAllFolders": true }),
        &json!({}),
    )
    .await
    .unwrap();
    let (token, _) =
        authenticate(&app, &format!("m5-admin-{suffix}"), &format!("m5-{suffix}")).await;
    let lib_id = emby_db::repo::libraries::insert(
        &pool,
        &format!("M5 Movies {suffix}"),
        "movies",
        &json!(["/tmp/m5-movies"]),
        &json!({}),
    )
    .await
    .unwrap();
    let movie_id = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            name: format!("M5 Movie {suffix}"),
            sort_name: Some("m5 movie".into()),
            item_type: "Movie".into(),
            library_id: lib_id,
            path: Some(format!("/tmp/m5-movies/movie-{suffix}.mkv")),
            date_created: Utc::now(),
            provider_ids: json!({}),
            media_sources: json!([]),
            media_streams: json!([]),
            image_tags: json!({}),
            backdrop_image_tags: json!([]),
            people: json!([]),
            genres: json!([]),
            studios: json!([]),
            tags: json!([]),
            extra_data: json!({}),
            chapters: json!([]),
            external_urls: json!([]),
            remote_trailers: json!([]),
            locked_fields: json!([]),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let movie = emby_db::repo::items::get_by_id(&pool, movie_id)
        .await
        .unwrap()
        .unwrap();

    // 1. Tags/Add and Tags/Delete with Emby NameIdPair objects
    let add_resp = app
        .post(&format!("/Items/{}/Tags/Add", movie.public_id))
        .header("X-Emby-Token", &token)
        .json(&json!({ "Tags": [{ "Name": "SciFi", "Id": "10" }] }))
        .send()
        .await
        .unwrap();
    assert_eq!(add_resp.status(), 204);
    let after_add = emby_db::repo::items::get_by_id(&pool, movie_id)
        .await
        .unwrap()
        .unwrap();
    assert!(
        after_add
            .tags
            .as_array()
            .is_some_and(|arr| arr.iter().any(|v| v == "SciFi")),
        "Tags/Add must accept NameIdPair objects, got {:?}",
        after_add.tags
    );

    let del_resp = app
        .post(&format!("/Items/{}/Tags/Delete", movie.public_id))
        .header("X-Emby-Token", &token)
        .json(&json!({ "Tags": [{ "Name": "SciFi" }] }))
        .send()
        .await
        .unwrap();
    assert_eq!(del_resp.status(), 204);
    let after_del = emby_db::repo::items::get_by_id(&pool, movie_id)
        .await
        .unwrap()
        .unwrap();
    assert!(
        after_del
            .tags
            .as_array()
            .is_none_or(|arr| !arr.iter().any(|v| v == "SciFi")),
        "Tags/Delete must accept NameIdPair objects, got {:?}",
        after_del.tags
    );

    // 2. POST /Playlists/{id}/Items/Delete?EntryIds=... with empty body (no Content-Type)
    let pl_resp = app
        .post("/Playlists")
        .header("X-Emby-Token", &token)
        .json(&json!({
            "Name": format!("M5 Playlist {suffix}"),
            "UserId": admin_id.simple().to_string(),
            "Ids": movie.public_id.to_string(),
            "MediaType": "Video"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(pl_resp.status(), 200);
    let pl_body: Value = pl_resp.json().await.unwrap();
    let pl_id = pl_body["Id"].as_str().unwrap();

    let pl_items: Value = app
        .get(&format!(
            "/Playlists/{pl_id}/Items?UserId={}",
            admin_id.simple()
        ))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let entry_id = pl_items["Items"][0]["PlaylistItemId"].as_str().unwrap();

    let del_pl_resp = app
        .post(&format!(
            "/Playlists/{pl_id}/Items/Delete?EntryIds={entry_id}"
        ))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        del_pl_resp.status(),
        204,
        "POST /Playlists/{{id}}/Items/Delete?EntryIds=... with empty body must succeed"
    );

    // 3. System root ParentId=2 accepted on Recursive Items and Latest
    let rec_resp = app
        .get(&format!(
            "/Users/{}/Items?Recursive=true&ParentId=2&IncludeItemTypes=Movie",
            admin_id.simple()
        ))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        rec_resp.status(),
        200,
        "Recursive /Users/{{id}}/Items?ParentId=2 must not return 400"
    );

    let latest_resp = app
        .get(&format!(
            "/Users/{}/Items/Latest?ParentId=2",
            admin_id.simple()
        ))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        latest_resp.status(),
        200,
        "/Users/{{id}}/Items/Latest?ParentId=2 must not return 400"
    );

    let _ = emby_db::repo::libraries::delete(&pool, lib_id).await;
    let _ = emby_db::repo::users::delete(&pool, admin_id).await;
}

#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn person_favorite_recommendations_parent_id_env_json_download_and_capabilities() {
    let app = TestApp::spawn().await;
    let pool = test_pool().await;
    let suffix = Uuid::new_v4().simple().to_string();

    let admin_id = emby_db::repo::users::insert(
        &pool,
        &format!("m5-rec-admin-{suffix}"),
        "",
        &json!({ "IsAdministrator": true, "EnableAllFolders": true, "EnableContentDownloading": true }),
        &json!({}),
    )
    .await
    .unwrap();
    let (token, _session_id) = authenticate(
        &app,
        &format!("m5-rec-admin-{suffix}"),
        &format!("m5r-{suffix}"),
    )
    .await;

    let temp_dir = std::env::temp_dir().join(format!("linlang-m5-dl-{suffix}"));
    std::fs::create_dir_all(&temp_dir).unwrap();
    let local_file = temp_dir.join("SampleFilm.mkv");
    std::fs::write(&local_file, b"hello-movie").unwrap();

    let lib_a = emby_db::repo::libraries::insert(
        &pool,
        &format!("M5 Lib A {suffix}"),
        "movies",
        &json!([temp_dir.to_string_lossy().to_string()]),
        &json!({}),
    )
    .await
    .unwrap();
    let lib_b = emby_db::repo::libraries::insert(
        &pool,
        &format!("M5 Lib B {suffix}"),
        "movies",
        &json!(["/tmp/m5-lib-b"]),
        &json!({}),
    )
    .await
    .unwrap();
    let lib_a_row = emby_db::repo::libraries::get_by_id(&pool, lib_a)
        .await
        .unwrap()
        .unwrap();

    let shared_actor = format!("SharedActor{suffix}");
    let actor_id_str = format!("person-m5-{suffix}");
    emby_db::repo::people::upsert_stubs(
        &pool,
        &[emby_db::repo::people::PersonStub {
            identity_key: actor_id_str.clone(),
            name: shared_actor.clone(),
            provider_ids: json!({}),
            image_url: None,
        }],
    )
    .await
    .unwrap();
    let people_json = json!([{
        "Name": shared_actor,
        "Id": actor_id_str,
        "Type": "Actor"
    }]);

    let insert_movie = |lib: Uuid, title: String, path: String| {
        let people = people_json.clone();
        emby_db::repo::items::MediaItemInsert {
            name: title.clone(),
            sort_name: Some(title.to_lowercase()),
            item_type: "Movie".into(),
            library_id: lib,
            path: Some(path),
            date_created: Utc::now(),
            community_rating: Some(8.5),
            provider_ids: json!({}),
            media_sources: json!([]),
            media_streams: json!([]),
            image_tags: json!({}),
            backdrop_image_tags: json!([]),
            people,
            genres: json!([]),
            studios: json!([]),
            tags: json!([]),
            extra_data: json!({}),
            chapters: json!([]),
            external_urls: json!([]),
            remote_trailers: json!([]),
            locked_fields: json!([]),
            ..Default::default()
        }
    };

    let movie_a1 = emby_db::repo::items::insert(
        &pool,
        &insert_movie(
            lib_a,
            format!("Movie A1 {suffix}"),
            local_file.to_string_lossy().to_string(),
        ),
    )
    .await
    .unwrap();
    let movie_a2 = emby_db::repo::items::insert(
        &pool,
        &insert_movie(
            lib_a,
            format!("Movie A2 {suffix}"),
            format!("/tmp/m5-lib-a/a2-{suffix}.mkv"),
        ),
    )
    .await
    .unwrap();
    let movie_b1 = emby_db::repo::items::insert(
        &pool,
        &insert_movie(
            lib_b,
            format!("Movie B1 {suffix}"),
            format!("/tmp/m5-lib-b/b1-{suffix}.mkv"),
        ),
    )
    .await
    .unwrap();
    let movie_a1_row = emby_db::repo::items::get_by_id(&pool, movie_a1)
        .await
        .unwrap()
        .unwrap();
    let movie_a2_row = emby_db::repo::items::get_by_id(&pool, movie_a2)
        .await
        .unwrap()
        .unwrap();
    let movie_b1_row = emby_db::repo::items::get_by_id(&pool, movie_b1)
        .await
        .unwrap()
        .unwrap();

    // Mark movie_a1 as played so it becomes a recommendation source
    let played_resp = app
        .post(&format!(
            "/Users/{}/PlayedItems/{}",
            admin_id.simple(),
            movie_a1_row.public_id
        ))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap();
    assert_eq!(played_resp.status(), 200);

    // 1. GET /Movies/Recommendations?ParentId={lib_a} must only return Lib A items (never Lib B)
    let rec_resp = app
        .get(&format!(
            "/Movies/Recommendations?UserId={}&ParentId={}",
            admin_id.simple(),
            lib_a_row.public_id
        ))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap();
    assert_eq!(rec_resp.status(), 200);
    let rec_body: Value = rec_resp.json().await.unwrap();
    let all_rec_ids: Vec<String> = rec_body
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|cat| cat["Items"].as_array().into_iter().flatten())
        .filter_map(|item| item["Id"].as_str().map(String::from))
        .collect();
    assert!(
        all_rec_ids.contains(&movie_a2_row.public_id.to_string()),
        "Expected Lib A movie A2 in recommendations, got {all_rec_ids:?}"
    );
    assert!(
        !all_rec_ids.contains(&movie_b1_row.public_id.to_string()),
        "ParentId={lib_a} must not leak Lib B movie B1 into recommendations, got {all_rec_ids:?}"
    );

    // 2. Favorite person and fetch via GET /Persons/{name}?UserId=...
    let person_list: Value = app
        .get(&format!(
            "/Persons?UserId={}&SearchTerm={shared_actor}",
            admin_id.simple(),
        ))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let person_id = person_list["Items"][0]["Id"].as_str().unwrap();
    let fav_resp = app
        .post(&format!(
            "/Users/{}/FavoriteItems/{person_id}",
            admin_id.simple()
        ))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap();
    assert_eq!(fav_resp.status(), 200);

    let person_by_name: Value = app
        .get(&format!(
            "/Persons/{shared_actor}?UserId={}",
            admin_id.simple()
        ))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        person_by_name["UserData"]["IsFavorite"],
        json!(true),
        "GET /Persons/{{name}}?UserId=... must preserve IsFavorite=true, got {person_by_name}"
    );

    // 3. GET /Environment/ParentPath must return valid quoted JSON string
    let parent_resp = app
        .get("/Environment/ParentPath?Path=%2Fmedia%2Fmovies%2FFilm.mkv")
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap();
    assert_eq!(parent_resp.status(), 200);
    let parent_text = parent_resp.text().await.unwrap();
    let parsed_parent: String = serde_json::from_str(&parent_text)
        .unwrap_or_else(|e| panic!("Expected valid JSON string, got {parent_text:?}: {e}"));
    assert_eq!(parsed_parent, "/media/movies");

    // 4. Local file Download Content-Disposition must expose filename only
    let dl_resp = app
        .get(&format!("/Items/{}/Download", movie_a1_row.public_id))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap();
    assert_eq!(dl_resp.status(), 200);
    let disposition = dl_resp
        .headers()
        .get("content-disposition")
        .unwrap()
        .to_str()
        .unwrap();
    assert!(
        disposition.contains("SampleFilm.mkv") && !disposition.contains("%2F"),
        "Content-Disposition must not expose full server directory path: {disposition}"
    );

    // 5. POST /Sessions/Capabilities/Full with SupportsMediaControl=true updates SupportsRemoteControl
    let cap_resp = app
        .post("/Sessions/Capabilities/Full")
        .header("X-Emby-Token", &token)
        .json(&json!({
            "PlayableMediaTypes": ["Video"],
            "SupportedCommands": ["PlayState"],
            "SupportsMediaControl": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(cap_resp.status(), 204);
    let sessions: Value = app
        .get("/Sessions")
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let my_session = sessions
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["DeviceId"] == format!("m5r-{suffix}"))
        .expect("session should exist");
    assert_eq!(
        my_session["SupportsRemoteControl"],
        json!(true),
        "SupportsRemoteControl must reflect SupportsMediaControl=true, got {my_session}"
    );

    // 6. Collection child items respect EnableUserData=false and IncludeItemTypes
    let col_id =
        emby_db::repo::collections::insert(&pool, &format!("M5 Col {suffix}"), None, false)
            .await
            .unwrap();
    emby_db::repo::collections::add_items(&pool, col_id, &[movie_a1])
        .await
        .unwrap();
    let col_row = emby_db::repo::collections::get_by_id(&pool, col_id)
        .await
        .unwrap()
        .unwrap();
    let col_no_ud: Value = app
        .get(&format!(
            "/Users/{}/Items?ParentId={}&EnableUserData=false",
            admin_id.simple(),
            col_row.public_id
        ))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        col_no_ud["Items"][0].get("UserData").is_none(),
        "Collection children must omit UserData when EnableUserData=false, got {}",
        col_no_ud["Items"][0]
    );
    let col_filtered: Value = app
        .get(&format!(
            "/Users/{}/Items?ParentId={}&IncludeItemTypes=Series",
            admin_id.simple(),
            col_row.public_id
        ))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        col_filtered["TotalRecordCount"],
        json!(0),
        "Collection children must honor IncludeItemTypes filter"
    );

    emby_db::repo::collections::add_items(&pool, col_id, &[movie_a2])
        .await
        .unwrap();
    emby_db::repo::playstate::set_favorite(&pool, admin_id, movie_a2, true)
        .await
        .unwrap();
    let children = format!("/Users/{admin_id}/Items?ParentId={}", col_row.public_id);
    for (params, expected_count, expected_first) in [
        ("Limit=1", 2, movie_a1_row.public_id),
        ("Filters=IsFavorite", 1, movie_a2_row.public_id),
        (
            "SortBy=IsFavorite&SortOrder=Descending&Limit=1",
            2,
            movie_a2_row.public_id,
        ),
        (
            "SortBy=IsFavorite&SortOrder=Descending&StartIndex=1",
            2,
            movie_a1_row.public_id,
        ),
        ("ExcludeItemTypes=Movie", 0, 0),
    ] {
        let response = app
            .get(&format!("{children}&EnableUserData=false&{params}"))
            .header("X-Emby-Token", &token)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200, "{params}");
        let page: Value = response.json().await.unwrap();
        assert_eq!(page["TotalRecordCount"], expected_count, "{params}: {page}");
        if expected_count > 0 {
            assert_eq!(
                page["Items"][0]["Id"],
                expected_first.to_string(),
                "{params}"
            );
            assert!(page["Items"][0].get("UserData").is_none());
        }
    }
    emby_db::repo::collections::set_favorite(&pool, admin_id, col_id, true)
        .await
        .unwrap();
    let counts: Value = app
        .get(&format!("/Items/Counts?UserId={admin_id}&IsFavorite=true"))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(counts["BoxSetCount"], 1);

    let _ = std::fs::remove_dir_all(&temp_dir);
    let _ = emby_db::repo::collections::delete(&pool, col_id).await;
    let _ = emby_db::repo::libraries::delete(&pool, lib_a).await;
    let _ = emby_db::repo::libraries::delete(&pool, lib_b).await;
    let _ = emby_db::repo::users::delete(&pool, admin_id).await;
}
