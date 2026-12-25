//! PostgreSQL 18 integration tests for external lists (MDBList & TMDB List),
//! full-chart virtual item rendering (`LocationType: "Virtual"`), smart
//! collection BoxSet sync, poster image proxy, ACL isolation, and admin CRUD.

use axum::{
    Json, Router,
    extract::Path as AxumPath,
    http::{StatusCode, header},
    response::IntoResponse,
    routing::get,
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::common::{
    TestApp, emby_auth_header, empty_media_insert, insert_test_library, test_pool, unique_tmdb_id,
};

const TINY_PNG_B64: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC";

fn tiny_png_bytes() -> Vec<u8> {
    STANDARD.decode(TINY_PNG_B64).expect("valid base64 1x1 PNG")
}

fn put_auth(app: &TestApp, path: &str, token: &str) -> reqwest::RequestBuilder {
    app.client
        .put(format!("{}{}", app.base_url, path))
        .header("X-Emby-Authorization", emby_auth_header(token))
}

async fn create_restricted_user(
    app: &TestApp,
    pool: &sqlx::PgPool,
    name: &str,
    enabled_folder_ids: &[i64],
) -> (Uuid, String) {
    let enabled_folders: Vec<String> = enabled_folder_ids.iter().map(ToString::to_string).collect();
    let policy = json!({
        "IsAdministrator": false,
        "IsDisabled": false,
        "EnableAllFolders": false,
        "EnabledFolders": enabled_folders,
        "EnableAllDevices": true,
    });
    let uid = emby_db::repo::users::insert(pool, name, "", &policy, &json!({}))
        .await
        .expect("insert restricted user");
    let token = app.authenticate_token(name, &format!("dev-{name}")).await;
    (uid, token)
}

async fn spawn_mock_router(router: Router) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock external list server");
    let addr = listener.local_addr().expect("mock local addr");
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    (format!("http://{addr}"), handle)
}

async fn insert_movie_with_tmdb(
    pool: &sqlx::PgPool,
    library_id: i64,
    name: &str,
    tmdb_id: &str,
    imdb_id: Option<&str>,
    year: i32,
    suffix: &str,
) -> i64 {
    let mut movie = empty_media_insert(name.to_owned(), "Movie", library_id);
    movie.path = Some(format!("/media/extlist_{suffix}/{tmdb_id}.mkv"));
    movie.production_year = Some(year);
    movie.community_rating = Some(8.5);
    movie.run_time_ticks = Some(120 * 600_000_000);
    let mut providers = serde_json::Map::new();
    providers.insert("Tmdb".into(), json!(tmdb_id));
    if let Some(imdb) = imdb_id {
        providers.insert("Imdb".into(), json!(imdb));
    }
    movie.provider_ids = Value::Object(providers);
    emby_db::repo::items::insert(pool, &movie)
        .await
        .expect("insert test movie")
}

/// Test 1: MDBList virtual library full-chart display (`LocationType: "Virtual"`),
/// exact chart rank order mixing owned & unowned titles, virtual item detail,
/// proxied poster image serving, and toggling `ShowMissingItems = false`.
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn external_list_mdblist_virtual_library_full_chart_and_missing_items() {
    let app = TestApp::spawn().await;
    app.state.runtime_config.write().await.tmdb_api_key = None;
    let pool = test_pool().await;
    let suffix = &Uuid::new_v4().simple().to_string()[..8];

    let (admin_id, admin_token, _) = app
        .create_and_login_user(&pool, &format!("el_vlib_admin_{suffix}"), true)
        .await;
    let lib_a = insert_test_library(&pool, &format!("ElLibA_{suffix}"), "movies").await;
    let inception_id = insert_movie_with_tmdb(
        &pool,
        lib_a,
        "Inception",
        "27205",
        Some("tt1375666"),
        2010,
        suffix,
    )
    .await;

    let png_bytes = tiny_png_bytes();
    let mock_router = Router::new()
        .route(
            "/lists/mock/top3/json",
            get(|| async {
                Json(json!([
                    {
                        "id": 155,
                        "tmdb_id": 155,
                        "rank": 1,
                        "title": "The Dark Knight",
                        "original_title": "The Dark Knight",
                        "imdb_id": "tt0468569",
                        "mediatype": "movie",
                        "release_year": 2008,
                        "overview": "Batman raises the stakes in his war on crime.",
                        "rating": 9.0,
                        "poster": "http://posters.example.com/posters/tdk.png",
                        "poster_url": "http://posters.example.com/posters/tdk.png",
                        "genres": ["Action", "Crime", "Drama"]
                    },
                    {
                        "id": 27205,
                        "tmdb_id": 27205,
                        "rank": 2,
                        "title": "Inception",
                        "original_title": "Inception",
                        "imdb_id": "tt1375666",
                        "mediatype": "movie",
                        "release_year": 2010,
                        "overview": "A thief steals corporate secrets through dream-sharing.",
                        "rating": 8.8,
                        "poster": "http://posters.example.com/posters/inception.png",
                        "poster_url": "http://posters.example.com/posters/inception.png",
                        "genres": ["Sci-Fi", "Action"]
                    },
                    {
                        "id": 680,
                        "tmdb_id": 680,
                        "rank": 3,
                        "title": "Pulp Fiction",
                        "original_title": "Pulp Fiction",
                        "imdb_id": "tt0110912",
                        "mediatype": "movie",
                        "release_year": 1994,
                        "overview": "Intertwining tales of crime in Los Angeles.",
                        "rating": 8.9,
                        "poster": "http://posters.example.com/posters/pulp.png",
                        "poster_url": "http://posters.example.com/posters/pulp.png",
                        "genres": ["Crime", "Drama"]
                    }
                ]))
            }),
        )
        .route(
            "/posters/{name}",
            get(move |AxumPath(_name): AxumPath<String>| {
                let bytes = png_bytes.clone();
                async move {
                    (StatusCode::OK, [(header::CONTENT_TYPE, "image/png")], bytes).into_response()
                }
            }),
        );
    let (mock_origin, mock_handle) = spawn_mock_router(mock_router).await;

    // 1. Create MDBList external list backed by a virtual library with ShowMissingItems = true
    let list_name = format!("ChartTop3_{suffix}");
    let create_resp = app
        .post_auth("/Linlang/ExternalLists", &admin_token)
        .json(&json!({
            "Name": list_name,
            "Provider": "mdblist",
            "SourceUrl": format!("{mock_origin}/lists/mock/top3/json"),
            "OutputMode": "virtual_library",
            "ShowMissingItems": true,
            "CollectionType": "movies",
            "SourceLibraryIds": [lib_a.to_string()],
            "SyncNow": false
        }))
        .send()
        .await
        .expect("POST /Linlang/ExternalLists failed");
    let create_status = create_resp.status();
    let created: Value = create_resp.json().await.expect("create response JSON");
    assert_eq!(create_status, 200, "create failed: {created}");
    let list_id = created["Id"].as_str().expect("list Id").to_owned();
    let target_library_id = created["TargetLibraryId"]
        .as_str()
        .expect("TargetLibraryId")
        .to_owned();
    assert!(created["TargetCollectionId"].is_null());

    // 2. Sync external list
    let sync_resp = app
        .post_auth(
            &format!("/Linlang/ExternalLists/{list_id}/Sync"),
            &admin_token,
        )
        .send()
        .await
        .expect("POST /Sync failed");
    let sync_status = sync_resp.status();
    let sync_body: Value = sync_resp.json().await.expect("sync response JSON");
    assert_eq!(sync_status, 200, "sync failed: {sync_body}");
    assert_eq!(sync_body["TotalEntries"], 3);
    assert_eq!(sync_body["MatchedEntries"], 1);
    assert_eq!(sync_body["List"]["TotalEntries"], 3);
    assert_eq!(sync_body["List"]["MatchedEntries"], 1);

    // 3. Query virtual library items -> 3 items in exact chart rank order
    let items_resp = app
        .get_auth(
            &format!("/Users/{admin_id}/Items?ParentId={target_library_id}&Recursive=true"),
            &admin_token,
        )
        .send()
        .await
        .expect("GET virtual library items failed");
    assert_eq!(items_resp.status(), 200);
    let items_body: Value = items_resp.json().await.unwrap();
    assert_eq!(items_body["TotalRecordCount"], 3);
    let items = items_body["Items"].as_array().expect("Items array");
    assert_eq!(items.len(), 3);

    // Index 0: The Dark Knight (unowned -> LocationType: "Virtual")
    assert_eq!(items[0]["Name"], "The Dark Knight");
    assert_eq!(items[0]["LocationType"], "Virtual");
    assert_eq!(items[0]["MediaSources"], json!([]));
    assert_eq!(items[0]["ProviderIds"]["Tmdb"], "155");
    assert!(
        items[0]["ImageTags"]["Primary"]
            .as_str()
            .is_some_and(|tag| !tag.is_empty()),
        "virtual item should expose ImageTags.Primary: {}",
        items[0]
    );
    let virtual_tdk_id = items[0]["Id"].as_str().expect("virtual TDK id").to_owned();

    // Index 1: Inception (owned local playable Movie)
    assert_eq!(items[1]["Id"], inception_id.to_string());
    assert_eq!(items[1]["Name"], "Inception");
    assert_ne!(
        items[1].get("LocationType").and_then(Value::as_str),
        Some("Virtual")
    );

    // Index 2: Pulp Fiction (unowned -> LocationType: "Virtual")
    assert_eq!(items[2]["Name"], "Pulp Fiction");
    assert_eq!(items[2]["LocationType"], "Virtual");
    assert_eq!(items[2]["ProviderIds"]["Tmdb"], "680");

    // ChildCount on virtual library detail matches full chart count
    let lib_detail: Value = app
        .get_auth(
            &format!("/Users/{admin_id}/Items/{target_library_id}"),
            &admin_token,
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(lib_detail["ChildCount"], 3);

    // Latest endpoint also returns all 3 chart items
    let latest: Value = app
        .get_auth(
            &format!("/Users/{admin_id}/Items/Latest?ParentId={target_library_id}"),
            &admin_token,
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(latest.as_array().expect("Latest array").len(), 3);

    // 4. Virtual item detail endpoint
    let detail_resp = app
        .get_auth(
            &format!("/Users/{admin_id}/Items/{virtual_tdk_id}"),
            &admin_token,
        )
        .send()
        .await
        .expect("GET virtual item detail failed");
    assert_eq!(detail_resp.status(), 200);
    let detail: Value = detail_resp.json().await.unwrap();
    assert_eq!(detail["Id"], virtual_tdk_id);
    assert_eq!(detail["Name"], "The Dark Knight");
    assert_eq!(detail["LocationType"], "Virtual");
    assert_eq!(detail["MediaSources"], json!([]));
    assert_eq!(detail["ProviderIds"]["Tmdb"], "155");
    assert!(
        detail["Overview"]
            .as_str()
            .is_some_and(|ov| ov.contains("Batman")),
        "detail should include Overview: {detail}"
    );
    assert!(
        detail["ImageTags"]["Primary"]
            .as_str()
            .is_some_and(|tag| !tag.is_empty())
    );

    // 5. Proxied poster image serving for virtual item
    app.state.runtime_config.write().await.http_proxy = Some(mock_origin.clone());
    let img_resp = app
        .get_auth(
            &format!("/Items/{virtual_tdk_id}/Images/Primary"),
            &admin_token,
        )
        .send()
        .await
        .expect("GET virtual item primary image failed");
    assert_eq!(img_resp.status(), 200);
    assert_eq!(
        img_resp
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("image/png")
    );
    assert!(img_resp.headers().contains_key(header::CACHE_CONTROL));
    let fetched_bytes = img_resp.bytes().await.unwrap();
    assert_eq!(fetched_bytes.as_ref(), tiny_png_bytes().as_slice());
    app.state.runtime_config.write().await.http_proxy = None;

    // 6. Toggle ShowMissingItems = false -> only owned Inception remains
    let update_resp = put_auth(
        &app,
        &format!("/Linlang/ExternalLists/{list_id}"),
        &admin_token,
    )
    .json(&json!({
        "Name": list_name,
        "Provider": "mdblist",
        "SourceUrl": format!("{mock_origin}/lists/mock/top3/json"),
        "ShowMissingItems": false,
        "CollectionType": "movies",
        "SourceLibraryIds": [lib_a.to_string()]
    }))
    .send()
    .await
    .expect("PUT external list failed");
    assert_eq!(update_resp.status(), 200);

    let owned_only: Value = app
        .get_auth(
            &format!("/Users/{admin_id}/Items?ParentId={target_library_id}&Recursive=true"),
            &admin_token,
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(owned_only["TotalRecordCount"], 1);
    let owned_items = owned_only["Items"].as_array().unwrap();
    assert_eq!(owned_items.len(), 1);
    assert_eq!(owned_items[0]["Id"], inception_id.to_string());

    // Cleanup
    let del_resp = app
        .delete_auth(
            &format!("/Linlang/ExternalLists/{list_id}?DeleteTarget=true"),
            &admin_token,
        )
        .send()
        .await
        .unwrap();
    assert_eq!(del_resp.status(), 204);
    let _ = emby_db::repo::libraries::delete(&pool, lib_a).await;
    let _ = emby_db::repo::users::delete(&pool, admin_id).await;
    mock_handle.abort();
}

/// Test 2: Collection output mode sync with pinned items + rank order,
/// followed by toggling `ShowMissingItems = true` to render full chart inside
/// the BoxSet collection.
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn external_list_collection_sync_with_pinned_and_full_chart() {
    let app = TestApp::spawn().await;
    app.state.runtime_config.write().await.tmdb_api_key = None;
    let pool = test_pool().await;
    let suffix = &Uuid::new_v4().simple().to_string()[..8];

    let (admin_id, admin_token, _) = app
        .create_and_login_user(&pool, &format!("el_col_admin_{suffix}"), true)
        .await;
    let lib_col = insert_test_library(&pool, &format!("ElColLib_{suffix}"), "movies").await;

    let tmdb_a = unique_tmdb_id();
    let tmdb_b = unique_tmdb_id();
    let tmdb_missing = unique_tmdb_id();
    let tmdb_pinned = unique_tmdb_id();

    let movie_a_id = insert_movie_with_tmdb(
        &pool,
        lib_col,
        "MovieA",
        &tmdb_a.to_string(),
        None,
        2021,
        suffix,
    )
    .await;
    let movie_b_id = insert_movie_with_tmdb(
        &pool,
        lib_col,
        "MovieB",
        &tmdb_b.to_string(),
        None,
        2022,
        suffix,
    )
    .await;
    let pinned_id = insert_movie_with_tmdb(
        &pool,
        lib_col,
        "PinnedMovie",
        &tmdb_pinned.to_string(),
        None,
        2020,
        suffix,
    )
    .await;

    let col_payload = json!([
        {
            "id": tmdb_b,
            "tmdb_id": tmdb_b,
            "rank": 1,
            "title": "MovieB",
            "mediatype": "movie",
            "release_year": 2022
        },
        {
            "id": tmdb_missing,
            "tmdb_id": tmdb_missing,
            "rank": 2,
            "title": "MissingMovie300",
            "mediatype": "movie",
            "release_year": 2023,
            "overview": "Not yet in local library."
        },
        {
            "id": tmdb_a,
            "tmdb_id": tmdb_a,
            "rank": 3,
            "title": "MovieA",
            "mediatype": "movie",
            "release_year": 2021
        }
    ]);
    let mock_router = Router::new().route(
        "/lists/mock/col/json",
        get(move || {
            let body = col_payload.clone();
            async move { Json(body) }
        }),
    );
    let (mock_origin, mock_handle) = spawn_mock_router(mock_router).await;

    let list_name = format!("SmartBoxSet_{suffix}");
    let create_resp = app
        .post_auth("/Linlang/ExternalLists", &admin_token)
        .json(&json!({
            "Name": list_name,
            "Provider": "mdblist",
            "SourceUrl": format!("{mock_origin}/lists/mock/col/json"),
            "OutputMode": "collection",
            "ShowMissingItems": false,
            "CollectionType": "movies",
            "SourceLibraryIds": [lib_col.to_string()],
            "PinnedItemIds": [pinned_id.to_string()]
        }))
        .send()
        .await
        .expect("POST /Linlang/ExternalLists collection failed");
    assert_eq!(create_resp.status(), 200);
    let created: Value = create_resp.json().await.unwrap();
    let list_id = created["Id"].as_str().unwrap().to_owned();
    let target_collection_id = created["TargetCollectionId"]
        .as_str()
        .expect("TargetCollectionId")
        .to_owned();
    assert!(created["TargetLibraryId"].is_null());

    // Sync collection
    let sync_resp = app
        .post_auth(
            &format!("/Linlang/ExternalLists/{list_id}/Sync"),
            &admin_token,
        )
        .send()
        .await
        .expect("POST /Sync collection failed");
    let sync_status = sync_resp.status();
    let sync_body: Value = sync_resp.json().await.unwrap();
    assert_eq!(sync_status, 200, "collection sync failed: {sync_body}");
    assert_eq!(sync_body["TotalEntries"], 3);
    assert_eq!(sync_body["MatchedEntries"], 2);
    assert_eq!(sync_body["SyncedCollectionItems"], 3);

    // 1. ShowMissingItems = false -> [PinnedMovie, MovieB, MovieA] in exact pinned + rank order
    let col_body: Value = app
        .get_auth(
            &format!("/Users/{admin_id}/Items?ParentId={target_collection_id}"),
            &admin_token,
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(col_body["TotalRecordCount"], 3);
    let col_ids: Vec<&str> = col_body["Items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["Id"].as_str().unwrap())
        .collect();
    assert_eq!(
        col_ids,
        vec![
            pinned_id.to_string(),
            movie_b_id.to_string(),
            movie_a_id.to_string(),
        ]
    );

    // 2. Toggle ShowMissingItems = true -> 4 items [PinnedMovie, MovieB, Missing(300, Virtual), MovieA]
    let update_resp = put_auth(
        &app,
        &format!("/Linlang/ExternalLists/{list_id}"),
        &admin_token,
    )
    .json(&json!({
        "Name": list_name,
        "Provider": "mdblist",
        "SourceUrl": format!("{mock_origin}/lists/mock/col/json"),
        "ShowMissingItems": true,
        "CollectionType": "movies",
        "SourceLibraryIds": [lib_col.to_string()],
        "PinnedItemIds": [pinned_id.to_string()]
    }))
    .send()
    .await
    .unwrap();
    assert_eq!(update_resp.status(), 200);

    let full_col_body: Value = app
        .get_auth(
            &format!("/Users/{admin_id}/Items?ParentId={target_collection_id}"),
            &admin_token,
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(full_col_body["TotalRecordCount"], 4);
    let full_items = full_col_body["Items"].as_array().unwrap();
    assert_eq!(full_items.len(), 4);
    assert_eq!(full_items[0]["Id"], pinned_id.to_string());
    assert_eq!(full_items[1]["Id"], movie_b_id.to_string());
    assert_eq!(full_items[2]["LocationType"], "Virtual");
    assert_eq!(
        full_items[2]["ProviderIds"]["Tmdb"],
        tmdb_missing.to_string()
    );
    assert_eq!(full_items[2]["MediaSources"], json!([]));
    assert_eq!(full_items[3]["Id"], movie_a_id.to_string());

    // Cleanup
    let del_resp = app
        .delete_auth(
            &format!("/Linlang/ExternalLists/{list_id}?DeleteTarget=true"),
            &admin_token,
        )
        .send()
        .await
        .unwrap();
    assert_eq!(del_resp.status(), 204);
    let _ = emby_db::repo::libraries::delete(&pool, lib_col).await;
    let _ = emby_db::repo::users::delete(&pool, admin_id).await;
    mock_handle.abort();
}

/// Test 3: Per-user ACL isolation across source libraries + TMDB List provider.
/// A restricted user who can access `LibA` + the virtual library (but NOT `LibB`)
/// never sees `LibB`'s local movie ID or playback metadata, even when
/// `ShowMissingItems = true`.
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn external_list_acl_isolation_and_tmdb_list_provider() {
    let app = TestApp::spawn().await;
    let pool = test_pool().await;
    let suffix = &Uuid::new_v4().simple().to_string()[..8];

    let (admin_id, admin_token, _) = app
        .create_and_login_user(&pool, &format!("el_acl_admin_{suffix}"), true)
        .await;
    let lib_a = insert_test_library(&pool, &format!("ElAclA_{suffix}"), "movies").await;
    let lib_b = insert_test_library(&pool, &format!("ElAclB_{suffix}"), "movies").await;

    let tmdb_a = unique_tmdb_id();
    let tmdb_b = unique_tmdb_id();
    let movie_a_id = insert_movie_with_tmdb(
        &pool,
        lib_a,
        &format!("AclMovieA_{suffix}"),
        &tmdb_a.to_string(),
        None,
        2023,
        suffix,
    )
    .await;
    let movie_b_id = insert_movie_with_tmdb(
        &pool,
        lib_b,
        &format!("AclMovieB_{suffix}"),
        &tmdb_b.to_string(),
        None,
        2024,
        suffix,
    )
    .await;

    let tmdb_list_id = "8251";
    let tmdb_payload = json!({
        "id": 8251,
        "name": "Mock TMDB Chart",
        "page": 1,
        "total_pages": 1,
        "total_results": 2,
        "items": [
            {
                "id": tmdb_a,
                "media_type": "movie",
                "title": format!("AclMovieA_{suffix}"),
                "original_title": format!("AclMovieA_{suffix}"),
                "release_date": "2023-05-01",
                "overview": "Authorized movie in LibA.",
                "vote_average": 8.4,
                "poster_path": "/movie_a.jpg"
            },
            {
                "id": tmdb_b,
                "media_type": "movie",
                "title": format!("AclMovieB_{suffix}"),
                "original_title": format!("AclMovieB_{suffix}"),
                "release_date": "2024-02-15",
                "overview": "Unauthorized movie in LibB.",
                "vote_average": 8.7,
                "poster_path": "/movie_b.jpg"
            }
        ],
        "results": [
            {
                "id": tmdb_a,
                "media_type": "movie",
                "title": format!("AclMovieA_{suffix}"),
                "original_title": format!("AclMovieA_{suffix}"),
                "release_date": "2023-05-01",
                "overview": "Authorized movie in LibA.",
                "vote_average": 8.4,
                "poster_path": "/movie_a.jpg"
            },
            {
                "id": tmdb_b,
                "media_type": "movie",
                "title": format!("AclMovieB_{suffix}"),
                "original_title": format!("AclMovieB_{suffix}"),
                "release_date": "2024-02-15",
                "overview": "Unauthorized movie in LibB.",
                "vote_average": 8.7,
                "poster_path": "/movie_b.jpg"
            }
        ]
    });

    let p1 = tmdb_payload.clone();
    let p2 = tmdb_payload.clone();
    let p3 = tmdb_payload;
    let mock_router = Router::new()
        .route(
            "/3/list/{id}",
            get(move || {
                let body = p1.clone();
                async move { Json(body) }
            }),
        )
        .route(
            "/4/list/{id}",
            get(move || {
                let body = p2.clone();
                async move { Json(body) }
            }),
        )
        .route(
            "/list/{id}",
            get(move || {
                let body = p3.clone();
                async move { Json(body) }
            }),
        );
    let (mock_origin, mock_handle) = spawn_mock_router(mock_router).await;

    let list_name = format!("TmdbAclChart_{suffix}");
    let tmdb_mock_base = mock_origin.clone();
    let create_resp = app
        .post_auth("/Linlang/ExternalLists", &admin_token)
        .json(&json!({
            "Name": list_name,
            "Provider": "tmdb_list",
            "SourceUrl": tmdb_mock_base,
            "SourceListId": tmdb_list_id,
            "OutputMode": "virtual_library",
            "ShowMissingItems": false,
            "CollectionType": "movies",
            "SourceLibraryIds": [lib_a.to_string(), lib_b.to_string()]
        }))
        .send()
        .await
        .expect("POST /Linlang/ExternalLists tmdb_list failed");
    let create_status = create_resp.status();
    let created: Value = create_resp.json().await.unwrap();
    assert_eq!(create_status, 200, "create tmdb_list failed: {created}");
    let list_id = created["Id"].as_str().unwrap().to_owned();
    let target_library_id: i64 = created["TargetLibraryId"]
        .as_str()
        .expect("TargetLibraryId")
        .parse()
        .unwrap();

    // Sync TMDB list
    let sync_resp = app
        .post_auth(
            &format!("/Linlang/ExternalLists/{list_id}/Sync"),
            &admin_token,
        )
        .send()
        .await
        .expect("POST /Sync tmdb_list failed");
    let sync_status = sync_resp.status();
    let sync_body: Value = sync_resp.json().await.unwrap();
    assert_eq!(sync_status, 200, "tmdb sync failed: {sync_body}");
    assert_eq!(sync_body["TotalEntries"], 2);
    assert_eq!(sync_body["MatchedEntries"], 2);

    // Restricted user U1: allowed LibA + target virtual library, NOT LibB
    let (u1_id, u1_token) = create_restricted_user(
        &app,
        &pool,
        &format!("el_acl_u1_{suffix}"),
        &[lib_a, target_library_id],
    )
    .await;

    // 1. ShowMissingItems = false -> U1 sees ONLY MovieA, NEVER MovieB
    let u1_owned_body: Value = app
        .get_auth(
            &format!("/Users/{u1_id}/Items?ParentId={target_library_id}&Recursive=true"),
            &u1_token,
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(u1_owned_body["TotalRecordCount"], 1);
    let u1_owned_items = u1_owned_body["Items"].as_array().unwrap();
    assert_eq!(u1_owned_items.len(), 1);
    assert_eq!(u1_owned_items[0]["Id"], movie_a_id.to_string());

    // 2. ShowMissingItems = true -> MovieB from unauthorized LibB MUST appear as
    //    unplayable LocationType: "Virtual" and NEVER leak LibB's local version ID
    let update_resp = put_auth(
        &app,
        &format!("/Linlang/ExternalLists/{list_id}"),
        &admin_token,
    )
    .json(&json!({
        "Name": list_name,
        "Provider": "tmdb_list",
        "SourceUrl": tmdb_mock_base,
        "SourceListId": tmdb_list_id,
        "ShowMissingItems": true,
        "CollectionType": "movies",
        "SourceLibraryIds": [lib_a.to_string(), lib_b.to_string()]
    }))
    .send()
    .await
    .unwrap();
    assert_eq!(update_resp.status(), 200);

    let u1_full_body: Value = app
        .get_auth(
            &format!("/Users/{u1_id}/Items?ParentId={target_library_id}&Recursive=true"),
            &u1_token,
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(u1_full_body["TotalRecordCount"], 2);
    let u1_full_items = u1_full_body["Items"].as_array().unwrap();
    assert_eq!(u1_full_items.len(), 2);

    assert_eq!(u1_full_items[0]["Id"], movie_a_id.to_string());
    assert_ne!(
        u1_full_items[0].get("LocationType").and_then(Value::as_str),
        Some("Virtual")
    );

    assert_eq!(u1_full_items[1]["LocationType"], "Virtual");
    assert_eq!(u1_full_items[1]["MediaSources"], json!([]));
    assert_ne!(
        u1_full_items[1]["Id"].as_str(),
        Some(movie_b_id.to_string().as_str()),
        "unauthorized LibB media_version ID must never leak"
    );
    assert_eq!(u1_full_items[1]["ProviderIds"]["Tmdb"], tmdb_b.to_string());

    // Cleanup
    let del_resp = app
        .delete_auth(
            &format!("/Linlang/ExternalLists/{list_id}?DeleteTarget=true"),
            &admin_token,
        )
        .send()
        .await
        .unwrap();
    assert_eq!(del_resp.status(), 204);
    let _ = emby_db::repo::libraries::delete(&pool, lib_a).await;
    let _ = emby_db::repo::libraries::delete(&pool, lib_b).await;
    let _ = emby_db::repo::users::delete(&pool, u1_id).await;
    let _ = emby_db::repo::users::delete(&pool, admin_id).await;
    mock_handle.abort();
}

/// Test 4: Non-admin 403 authorization on `/Linlang/ExternalLists*`, built-in
/// presets endpoint (>= 3 presets), and `DELETE ?DeleteTarget=true` removing
/// both the external list record and its backing virtual library / collection.
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn external_list_admin_auth_crud_and_delete_target() {
    let app = TestApp::spawn().await;
    let pool = test_pool().await;
    let suffix = &Uuid::new_v4().simple().to_string()[..8];

    let (admin_id, admin_token, _) = app
        .create_and_login_user(&pool, &format!("el_auth_admin_{suffix}"), true)
        .await;
    let (member_id, member_token, _) = app
        .create_and_login_user(&pool, &format!("el_auth_member_{suffix}"), false)
        .await;

    // 1. Non-admin gets 403 across all /Linlang/ExternalLists* endpoints
    assert_eq!(
        app.get_auth("/Linlang/ExternalLists", &member_token)
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    assert_eq!(
        app.post_auth("/Linlang/ExternalLists", &member_token)
            .json(&json!({
                "Name": "Unauthorized",
                "Provider": "mdblist",
                "SourceUrl": "https://mdblist.com/lists/example/test/json"
            }))
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    assert_eq!(
        put_auth(&app, "/Linlang/ExternalLists/1", &member_token)
            .json(&json!({
                "Name": "Unauthorized",
                "Provider": "mdblist",
                "SourceUrl": "https://mdblist.com/lists/example/test/json"
            }))
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    assert_eq!(
        app.delete_auth("/Linlang/ExternalLists/1", &member_token)
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    assert_eq!(
        app.post_auth("/Linlang/ExternalLists/1/Sync", &member_token)
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    assert_eq!(
        app.get_auth("/Linlang/ExternalLists/Presets", &member_token)
            .send()
            .await
            .unwrap()
            .status(),
        403
    );

    // 2. Presets endpoint returns >= 3 presets
    let presets_resp = app
        .get_auth("/Linlang/ExternalLists/Presets", &admin_token)
        .send()
        .await
        .unwrap();
    assert_eq!(presets_resp.status(), 200);
    let presets_body: Value = presets_resp.json().await.unwrap();
    let presets = presets_body["Items"].as_array().expect("Presets Items");
    assert!(
        presets.len() >= 3,
        "expected >= 3 presets, got {}",
        presets.len()
    );

    // 3. Create virtual_library and collection external lists
    let vlib_created: Value = app
        .post_auth("/Linlang/ExternalLists", &admin_token)
        .json(&json!({
            "Name": format!("CrudVlib_{suffix}"),
            "Provider": "mdblist",
            "SourceUrl": "https://mdblist.com/lists/example/crud-vlib/json",
            "OutputMode": "virtual_library",
            "CollectionType": "movies",
            "ShowMissingItems": true
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let vlib_list_id: i64 = vlib_created["Id"].as_str().unwrap().parse().unwrap();
    let target_lib_id: i64 = vlib_created["TargetLibraryId"]
        .as_str()
        .expect("TargetLibraryId")
        .parse()
        .unwrap();

    let col_created: Value = app
        .post_auth("/Linlang/ExternalLists", &admin_token)
        .json(&json!({
            "Name": format!("CrudCol_{suffix}"),
            "Provider": "mdblist",
            "SourceUrl": "https://mdblist.com/lists/example/crud-col/json",
            "OutputMode": "collection",
            "CollectionType": "movies",
            "ShowMissingItems": false
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let col_list_id: i64 = col_created["Id"].as_str().unwrap().parse().unwrap();
    let target_col_id: i64 = col_created["TargetCollectionId"]
        .as_str()
        .expect("TargetCollectionId")
        .parse()
        .unwrap();

    // Both appear in GET /Linlang/ExternalLists and their targets exist in DB
    let listed: Value = app
        .get_auth("/Linlang/ExternalLists", &admin_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let list_items = listed["Items"].as_array().unwrap();
    assert!(
        list_items
            .iter()
            .any(|item| item["Id"].as_str() == Some(vlib_list_id.to_string().as_str()))
    );
    assert!(
        list_items
            .iter()
            .any(|item| item["Id"].as_str() == Some(col_list_id.to_string().as_str()))
    );
    assert!(
        emby_db::repo::libraries::get_by_id(&pool, target_lib_id)
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        emby_db::repo::collections::get_by_id(&pool, target_col_id)
            .await
            .unwrap()
            .is_some()
    );

    // 4. DELETE ?DeleteTarget=true removes both the external list and backing targets
    let del_vlib = app
        .delete_auth(
            &format!("/Linlang/ExternalLists/{vlib_list_id}?DeleteTarget=true"),
            &admin_token,
        )
        .send()
        .await
        .unwrap();
    assert_eq!(del_vlib.status(), 204);
    assert!(
        emby_db::repo::external_lists::get_by_id(&pool, vlib_list_id)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        emby_db::repo::libraries::get_by_id(&pool, target_lib_id)
            .await
            .unwrap()
            .is_none()
    );

    let del_col = app
        .delete_auth(
            &format!("/Linlang/ExternalLists/{col_list_id}?DeleteTarget=true"),
            &admin_token,
        )
        .send()
        .await
        .unwrap();
    assert_eq!(del_col.status(), 204);
    assert!(
        emby_db::repo::external_lists::get_by_id(&pool, col_list_id)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        emby_db::repo::collections::get_by_id(&pool, target_col_id)
            .await
            .unwrap()
            .is_none()
    );

    let _ = emby_db::repo::users::delete(&pool, admin_id).await;
    let _ = emby_db::repo::users::delete(&pool, member_id).await;
}
