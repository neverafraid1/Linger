//! PostgreSQL 18 integration tests for dynamic virtual smart libraries:
//! admin CRUD/templates/preview/guards, rule & episode-penetration filtering,
//! ACL isolation & per-user watched state, deterministic daily random caps,
//! and personalized taste recommendations.

use std::collections::HashSet;

use chrono::{Duration, Utc};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::common::{
    TestApp, emby_auth_header, empty_media_insert, insert_test_library,
    insert_test_series_and_episodes, test_pool, unique_tmdb_id,
};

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

async fn create_virtual_library(
    app: &TestApp,
    admin_token: &str,
    name: &str,
    collection_type: &str,
    config: Value,
) -> (i64, Value) {
    let resp = app
        .post_auth("/Linlang/VirtualLibraries", admin_token)
        .json(&json!({
            "Name": name,
            "CollectionType": collection_type,
            "Config": config,
        }))
        .send()
        .await
        .expect("POST /Linlang/VirtualLibraries failed");
    let status = resp.status();
    let body: Value = resp
        .json()
        .await
        .expect("virtual library create response JSON");
    assert_eq!(
        status, 200,
        "expected 200 creating virtual library '{name}', got {status}: {body}"
    );
    let id = body["Id"]
        .as_str()
        .expect("created virtual library Id")
        .parse::<i64>()
        .expect("numeric virtual library Id");
    (id, body)
}

fn item_ids_from_envelope(body: &Value) -> Vec<i64> {
    body["Items"]
        .as_array()
        .expect("Items array")
        .iter()
        .map(|item| {
            item["Id"]
                .as_str()
                .expect("item Id string")
                .parse::<i64>()
                .expect("numeric item Id")
        })
        .collect()
}

fn item_names_from_envelope(body: &Value) -> Vec<String> {
    body["Items"]
        .as_array()
        .expect("Items array")
        .iter()
        .map(|item| item["Name"].as_str().expect("item Name").to_owned())
        .collect()
}

/// Admin CRUD, built-in templates, non-admin 403 enforcement, live preview,
/// VirtualFolders metadata tagging, and physical-operation guards.
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn virtual_library_admin_crud_templates_preview_and_guards() {
    let app = TestApp::spawn().await;
    let pool = test_pool().await;
    let suffix = &Uuid::new_v4().simple().to_string()[..8];

    let (admin_id, admin_token, _) = app
        .create_and_login_user(&pool, &format!("vl_admin_{suffix}"), true)
        .await;
    let (member_id, member_token, _) = app
        .create_and_login_user(&pool, &format!("vl_member_{suffix}"), false)
        .await;

    let phys_lib = insert_test_library(&pool, &format!("VlPhys_{suffix}"), "movies").await;
    let mut seed_movie = empty_media_insert(format!("CrudFilm_{suffix}"), "Movie", phys_lib);
    seed_movie.path = Some(format!("/media/vl_crud_{suffix}/film.mkv"));
    seed_movie.production_year = Some(2024);
    seed_movie.community_rating = Some(8.6);
    seed_movie.run_time_ticks = Some(100 * 600_000_000);
    seed_movie.genres = json!(["Sci-Fi"]);
    let seed_movie_id = emby_db::repo::items::insert(&pool, &seed_movie)
        .await
        .unwrap();

    // 1. Admin lists built-in templates (>= 5)
    let tpl_resp = app
        .get_auth("/Linlang/VirtualLibraries/Templates", &admin_token)
        .send()
        .await
        .unwrap();
    assert_eq!(tpl_resp.status(), 200);
    let tpl_body: Value = tpl_resp.json().await.unwrap();
    let templates = tpl_body["Items"].as_array().unwrap();
    assert!(
        templates.len() >= 5,
        "expected >= 5 builtin templates, got {}",
        templates.len()
    );

    // 2. Create virtual library as admin
    let vlib_name = format!("SmartCrud_{suffix}");
    let (vlib_id, created) = create_virtual_library(
        &app,
        &admin_token,
        &vlib_name,
        "movies",
        json!({
            "SourceLibraryIds": [phys_lib.to_string()],
            "MinCommunityRating": 8.0
        }),
    )
    .await;
    assert_eq!(created["Name"], vlib_name);
    assert_eq!(created["CollectionType"], "movies");
    assert_eq!(
        created["Config"]["SourceLibraryIds"],
        json!([phys_lib.to_string()])
    );

    // 3. Non-admin receives 403 on every /Linlang/VirtualLibraries* endpoint
    assert_eq!(
        app.get_auth("/Linlang/VirtualLibraries", &member_token)
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    assert_eq!(
        app.post_auth("/Linlang/VirtualLibraries", &member_token)
            .json(&json!({ "Name": "Nope", "CollectionType": "movies", "Config": {} }))
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    assert_eq!(
        put_auth(
            &app,
            &format!("/Linlang/VirtualLibraries/{vlib_id}"),
            &member_token
        )
        .json(&json!({ "Name": "Nope", "CollectionType": "movies", "Config": {} }))
        .send()
        .await
        .unwrap()
        .status(),
        403
    );
    assert_eq!(
        app.delete_auth(
            &format!("/Linlang/VirtualLibraries/{vlib_id}"),
            &member_token
        )
        .send()
        .await
        .unwrap()
        .status(),
        403
    );
    assert_eq!(
        app.post_auth("/Linlang/VirtualLibraries/Preview", &member_token)
            .json(&json!({ "CollectionType": "movies", "Config": {} }))
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    assert_eq!(
        app.get_auth("/Linlang/VirtualLibraries/Templates", &member_token)
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    assert_eq!(
        app.post_auth(
            &format!("/Linlang/VirtualLibraries/{vlib_id}/Sync"),
            &member_token
        )
        .send()
        .await
        .unwrap()
        .status(),
        403
    );

    // 4. List virtual libraries contains created item
    let list_body: Value = app
        .get_auth("/Linlang/VirtualLibraries", &admin_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let vlib_id_str = vlib_id.to_string();
    assert!(
        list_body["Items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["Id"].as_str() == Some(vlib_id_str.as_str()))
    );

    // 5. GET /Library/VirtualFolders marks virtual library with IsVirtual=true
    //    and omits IsVirtual on physical libraries.
    let vf_body: Value = app
        .get_auth("/Library/VirtualFolders", &admin_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let folders = vf_body.as_array().unwrap();
    let vf_virtual = folders
        .iter()
        .find(|f| f["Id"].as_str() == Some(vlib_id_str.as_str()))
        .expect("virtual library should appear in /Library/VirtualFolders");
    assert_eq!(vf_virtual["IsVirtual"], true);
    assert!(vf_virtual.get("VirtualLibraryConfig").is_some());

    let phys_id_str = phys_lib.to_string();
    let vf_phys = folders
        .iter()
        .find(|f| f["Id"].as_str() == Some(phys_id_str.as_str()))
        .expect("physical library should appear in /Library/VirtualFolders");
    assert!(
        vf_phys.get("IsVirtual").is_none(),
        "physical library must not expose IsVirtual: {vf_phys}"
    );

    // 6. Reject circular reference to another virtual library in SourceLibraryIds
    let circular_resp = app
        .post_auth("/Linlang/VirtualLibraries", &admin_token)
        .json(&json!({
            "Name": format!("Circular_{suffix}"),
            "CollectionType": "movies",
            "Config": { "SourceLibraryIds": [vlib_id_str] }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(circular_resp.status(), 400);

    // 7. Guards: physical path management -> 400; library refresh -> 204;
    //    enhancements hides virtual libraries and rejects patching them (400).
    let add_path_resp = app
        .post_auth("/Library/VirtualFolders/Paths", &admin_token)
        .json(&json!({ "Id": vlib_id_str, "Path": "/tmp" }))
        .send()
        .await
        .unwrap();
    assert_eq!(add_path_resp.status(), 400);

    let refresh_resp = app
        .post_auth(
            &format!("/Library/Refresh?LibraryId={vlib_id}"),
            &admin_token,
        )
        .send()
        .await
        .unwrap();
    assert_eq!(refresh_resp.status(), 204);

    let item_refresh_resp = app
        .post_auth(&format!("/Items/{vlib_id}/Refresh"), &admin_token)
        .send()
        .await
        .unwrap();
    assert_eq!(item_refresh_resp.status(), 204);

    let enh_body: Value = app
        .get_auth("/Linlang/Enhancements", &admin_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        !enh_body["Libraries"]
            .as_array()
            .unwrap()
            .iter()
            .any(|lib| lib["Id"].as_str() == Some(vlib_id_str.as_str())),
        "virtual library must be excluded from /Linlang/Enhancements"
    );
    let enh_patch_resp = app
        .post_auth("/Linlang/Enhancements", &admin_token)
        .json(&json!({
            "Libraries": [{ "Id": vlib_id_str, "ExtractMediaInfo": true }]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(enh_patch_resp.status(), 400);

    // 8. Preview matches seeded movie
    let preview_resp = app
        .post_auth("/Linlang/VirtualLibraries/Preview", &admin_token)
        .json(&json!({
            "CollectionType": "movies",
            "Config": {
                "SourceLibraryIds": [phys_id_str],
                "MinCommunityRating": 8.0,
                "Genres": ["Sci-Fi"]
            },
            "Limit": 10
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(preview_resp.status(), 200);
    let preview_body: Value = preview_resp.json().await.unwrap();
    assert_eq!(preview_body["TotalRecordCount"], 1);
    assert_eq!(
        preview_body["Items"][0]["Id"].as_str(),
        Some(seed_movie_id.to_string().as_str())
    );
    assert_eq!(preview_body["Items"][0]["Type"], "Movie");
    assert_eq!(preview_body["Items"][0]["RunTimeMinutes"], 100);

    // 9. Update virtual library
    let updated_name = format!("SmartCrudUpdated_{suffix}");
    let update_resp = put_auth(
        &app,
        &format!("/Linlang/VirtualLibraries/{vlib_id}"),
        &admin_token,
    )
    .json(&json!({
        "Name": updated_name,
        "CollectionType": "mixed",
        "Config": {
            "SourceLibraryIds": [phys_id_str],
            "MinCommunityRating": 8.5,
            "MaxItems": 12
        }
    }))
    .send()
    .await
    .unwrap();
    assert_eq!(update_resp.status(), 200);
    let updated_body: Value = update_resp.json().await.unwrap();
    assert_eq!(updated_body["Name"], updated_name);
    assert_eq!(updated_body["CollectionType"], "mixed");
    assert_eq!(updated_body["Config"]["MaxItems"], 12);

    // 10. Delete virtual library
    let del_resp = app
        .delete_auth(
            &format!("/Linlang/VirtualLibraries/{vlib_id}"),
            &admin_token,
        )
        .send()
        .await
        .unwrap();
    assert_eq!(del_resp.status(), 204);

    let list_after: Value = app
        .get_auth("/Linlang/VirtualLibraries", &admin_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        !list_after["Items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["Id"].as_str() == Some(vlib_id_str.as_str()))
    );

    let _ = emby_db::repo::libraries::delete(&pool, phys_lib).await;
    let _ = emby_db::repo::users::delete(&pool, admin_id).await;
    let _ = emby_db::repo::users::delete(&pool, member_id).await;
}

/// Rule matching (runtime, rating, 4K+DV with Series episode penetration,
/// exclude_genres/exclude_tags/production_locations/studios/added_within_days),
/// PinnedItemIds precedence, explicit client SortBy override, and Emby
/// Views / ChildCount / Latest / HomeSections / Genres integration.
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn virtual_library_rules_runtime_hdr_4k_series_penetration_and_pinned() {
    let app = TestApp::spawn().await;
    let pool = test_pool().await;
    let suffix = &Uuid::new_v4().simple().to_string()[..8];
    let now = Utc::now();

    let (admin_id, admin_token, _) = app
        .create_and_login_user(&pool, &format!("vl_rules_{suffix}"), true)
        .await;

    let movie_lib = insert_test_library(&pool, &format!("VlMovies_{suffix}"), "movies").await;
    let tv_lib = insert_test_library(&pool, &format!("VlTv_{suffix}"), "tvshows").await;

    // Movie 1: 60m, 8.8, Japan, StudioA, 1080p SDR, added 2d ago
    let mut m_short = empty_media_insert(format!("Alpha Short {suffix}"), "Movie", movie_lib);
    m_short.sort_name = Some(format!("alpha short {suffix}"));
    m_short.path = Some(format!("/media/vl_r_{suffix}/short.mkv"));
    m_short.production_year = Some(2022);
    m_short.community_rating = Some(8.8);
    m_short.run_time_ticks = Some(60 * 600_000_000);
    m_short.width = Some(1920);
    m_short.height = Some(1080);
    m_short.date_created = now - Duration::days(2);
    m_short.genres = json!(["Drama", "Comedy"]);
    m_short.tags = json!(["indie"]);
    m_short.studios = json!(["StudioA"]);
    m_short.extra_data = json!({ "ProductionLocations": ["Japan"] });
    let short_id = emby_db::repo::items::insert(&pool, &m_short).await.unwrap();

    // Movie 2: 100m, 8.5, US, StudioA, 4K Dolby Vision, added 3d ago
    let mut m_mid_4k = empty_media_insert(format!("Bravo Mid 4K {suffix}"), "Movie", movie_lib);
    m_mid_4k.sort_name = Some(format!("bravo mid 4k {suffix}"));
    m_mid_4k.path = Some(format!("/media/vl_r_{suffix}/mid_4k.mkv"));
    m_mid_4k.production_year = Some(2023);
    m_mid_4k.community_rating = Some(8.5);
    m_mid_4k.run_time_ticks = Some(100 * 600_000_000);
    m_mid_4k.width = Some(3840);
    m_mid_4k.height = Some(2160);
    m_mid_4k.video_codec = Some("hevc".into());
    m_mid_4k.media_streams = json!([{
        "Index": 0,
        "Type": "Video",
        "Codec": "hevc",
        "Width": 3840,
        "Height": 2160,
        "VideoRange": "HDR",
        "VideoRangeType": "DoviProfile8"
    }]);
    m_mid_4k.date_created = now - Duration::days(3);
    m_mid_4k.genres = json!(["Sci-Fi", "Action"]);
    m_mid_4k.tags = json!(["imax", "classic"]);
    m_mid_4k.studios = json!(["StudioA"]);
    m_mid_4k.extra_data = json!({ "ProductionLocations": ["United States"] });
    let mid_4k_id = emby_db::repo::items::insert(&pool, &m_mid_4k)
        .await
        .unwrap();

    // Movie 3: 150m, 9.0, France, StudioB, 1080p SDR, added 60d ago
    let mut m_long = empty_media_insert(format!("Charlie Long {suffix}"), "Movie", movie_lib);
    m_long.sort_name = Some(format!("charlie long {suffix}"));
    m_long.path = Some(format!("/media/vl_r_{suffix}/long.mkv"));
    m_long.production_year = Some(2015);
    m_long.community_rating = Some(9.0);
    m_long.run_time_ticks = Some(150 * 600_000_000);
    m_long.width = Some(1920);
    m_long.height = Some(1080);
    m_long.date_created = now - Duration::days(60);
    m_long.genres = json!(["Sci-Fi", "Horror"]);
    m_long.tags = json!(["imax", "gore"]);
    m_long.studios = json!(["StudioB"]);
    m_long.extra_data = json!({ "ProductionLocations": ["France"] });
    let long_id = emby_db::repo::items::insert(&pool, &m_long).await.unwrap();

    // Movie 4: 95m, 5.2, Germany, StudioC, 1080p SDR, added 10d ago (used for pinning)
    let mut m_low = empty_media_insert(format!("Zulu Low {suffix}"), "Movie", movie_lib);
    m_low.sort_name = Some(format!("zulu low {suffix}"));
    m_low.path = Some(format!("/media/vl_r_{suffix}/low.mkv"));
    m_low.production_year = Some(2021);
    m_low.community_rating = Some(5.2);
    m_low.run_time_ticks = Some(95 * 600_000_000);
    m_low.width = Some(1920);
    m_low.height = Some(1080);
    m_low.date_created = now - Duration::days(10);
    m_low.genres = json!(["Drama"]);
    m_low.tags = json!(["rough"]);
    m_low.studios = json!(["StudioC"]);
    m_low.extra_data = json!({ "ProductionLocations": ["Germany"] });
    let low_id = emby_db::repo::items::insert(&pool, &m_low).await.unwrap();

    // Series 1: synthetic Series row has NULL width & empty media_streams,
    // child Episode has width=3840 + VideoRangeType="DoviProfile8".
    let (dv_series_id, dv_eps) = insert_test_series_and_episodes(
        &pool,
        tv_lib,
        &format!("DvShow_{suffix}"),
        unique_tmdb_id(),
        45 * 600_000_000,
        &[(1, 1, "Pilot 4K DV")],
    )
    .await;
    sqlx::query(
        "UPDATE media_versions \
         SET width = 3840, height = 2160, video_codec = 'hevc', media_streams = $2 \
         WHERE id = $1",
    )
    .bind(dv_eps[0])
    .bind(json!([{
        "Index": 0,
        "Type": "Video",
        "Codec": "hevc",
        "Width": 3840,
        "Height": 2160,
        "VideoRange": "HDR",
        "VideoRangeType": "DoviProfile8"
    }]))
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE media_entities SET genres = '[\"Sci-Fi\"]'::jsonb, community_rating = 8.9 \
         WHERE primary_version_id = $1",
    )
    .bind(dv_series_id)
    .execute(&pool)
    .await
    .unwrap();

    // Series 2: 1080p SDR control series (must NOT match 4K DV)
    let (sdr_series_id, _) = insert_test_series_and_episodes(
        &pool,
        tv_lib,
        &format!("SdrShow_{suffix}"),
        unique_tmdb_id(),
        45 * 600_000_000,
        &[(1, 1, "Pilot SDR")],
    )
    .await;

    // A. "两小时内的高分电影" (75-120m, rating >= 8.0) -> ONLY mid_4k_id
    let (short_high_vlib, _) = create_virtual_library(
        &app,
        &admin_token,
        &format!("TwoHourHigh_{suffix}"),
        "movies",
        json!({
            "SourceLibraryIds": [movie_lib.to_string()],
            "MinRuntimeMinutes": 75,
            "MaxRuntimeMinutes": 120,
            "MinCommunityRating": 8.0
        }),
    )
    .await;
    let body_a: Value = app
        .get_auth(
            &format!("/Users/{admin_id}/Items?ParentId={short_high_vlib}&Recursive=true"),
            &admin_token,
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(body_a["TotalRecordCount"], 1);
    assert_eq!(item_ids_from_envelope(&body_a), vec![mid_4k_id]);

    // B. "4K 杜比视界" mixed virtual library -> matches BOTH mid_4k_id AND dv_series_id
    let (dv_vlib, _) = create_virtual_library(
        &app,
        &admin_token,
        &format!("UhdDv_{suffix}"),
        "mixed",
        json!({
            "SourceLibraryIds": [movie_lib.to_string(), tv_lib.to_string()],
            "Resolution": "4k",
            "HdrMode": "dolby_vision"
        }),
    )
    .await;
    let body_b: Value = app
        .get_auth(
            &format!("/Users/{admin_id}/Items?ParentId={dv_vlib}&Recursive=true"),
            &admin_token,
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(body_b["TotalRecordCount"], 2);
    let matched_b: HashSet<i64> = item_ids_from_envelope(&body_b).into_iter().collect();
    assert!(matched_b.contains(&mid_4k_id));
    assert!(matched_b.contains(&dv_series_id));
    assert!(!matched_b.contains(&short_id));
    assert!(!matched_b.contains(&sdr_series_id));

    // Verify Emby integration endpoints for mixed virtual library:
    // 1. /Users/{uid}/Views lists virtual library and omits CollectionType for mixed
    let views_body: Value = app
        .get_auth(&format!("/Users/{admin_id}/Views"), &admin_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let dv_vlib_str = dv_vlib.to_string();
    let dv_view = views_body["Items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["Id"].as_str() == Some(dv_vlib_str.as_str()))
        .expect("mixed virtual library should appear in /Users/{uid}/Views");
    assert!(
        dv_view.get("CollectionType").is_none(),
        "mixed virtual library should omit CollectionType in Views: {dv_view}"
    );

    // 2. /Users/{uid}/Items/{vlib} returns accurate ChildCount
    let detail_body: Value = app
        .get_auth(&format!("/Users/{admin_id}/Items/{dv_vlib}"), &admin_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(detail_body["ChildCount"], 2);

    // 3. /Users/{uid}/Items/Latest?ParentId={vlib} returns both 4K DV items
    let latest_body: Value = app
        .get_auth(
            &format!("/Users/{admin_id}/Items/Latest?ParentId={dv_vlib}"),
            &admin_token,
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let latest_ids: HashSet<i64> = latest_body
        .as_array()
        .unwrap()
        .iter()
        .map(|it| it["Id"].as_str().unwrap().parse::<i64>().unwrap())
        .collect();
    assert_eq!(latest_ids, matched_b);

    // 4. /Users/{uid}/HomeSections + /Users/{uid}/Sections/{latestmedia:vlib}/Items
    let sections_body: Value = app
        .get_auth(&format!("/Users/{admin_id}/HomeSections"), &admin_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let dv_section_id = sections_body
        .as_array()
        .unwrap()
        .iter()
        .find(|s| {
            s["SectionType"] == "latestmedia"
                && s["ParentId"].as_str() == Some(dv_vlib_str.as_str())
        })
        .expect("latestmedia HomeSection for virtual library")["Id"]
        .as_str()
        .unwrap()
        .to_owned();
    let section_items_body: Value = app
        .get_auth(
            &format!("/Users/{admin_id}/Sections/{dv_section_id}/Items"),
            &admin_token,
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let section_ids: HashSet<i64> = item_ids_from_envelope(&section_items_body)
        .into_iter()
        .collect();
    assert_eq!(section_ids, matched_b);

    // 5. /Genres?ParentId={vlib} resolves source physical libraries and returns genres
    let genres_body: Value = app
        .get_auth(&format!("/Genres?ParentId={dv_vlib}"), &admin_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let genre_names: HashSet<String> = item_names_from_envelope(&genres_body).into_iter().collect();
    assert!(
        genre_names.contains("Sci-Fi"),
        "expected Sci-Fi genre under virtual library, got {genre_names:?}"
    );

    // C. exclude_genres, exclude_tags, production_locations, studios, added_within_days
    let preview_check = |config: Value| {
        let app = &app;
        let token = admin_token.clone();
        async move {
            let body: Value = app
                .post_auth("/Linlang/VirtualLibraries/Preview", &token)
                .json(&json!({
                    "CollectionType": "movies",
                    "Config": config,
                    "Limit": 20
                }))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            item_ids_from_envelope(&body)
        }
    };

    assert_eq!(
        preview_check(json!({
            "SourceLibraryIds": [movie_lib.to_string()],
            "Genres": ["Sci-Fi"],
            "ExcludeGenres": ["Horror"]
        }))
        .await,
        vec![mid_4k_id]
    );
    assert_eq!(
        preview_check(json!({
            "SourceLibraryIds": [movie_lib.to_string()],
            "Tags": ["imax"],
            "ExcludeTags": ["gore"]
        }))
        .await,
        vec![mid_4k_id]
    );
    assert_eq!(
        preview_check(json!({
            "SourceLibraryIds": [movie_lib.to_string()],
            "ProductionLocations": ["Japan"]
        }))
        .await,
        vec![short_id]
    );
    let studio_a_ids: HashSet<i64> = preview_check(json!({
        "SourceLibraryIds": [movie_lib.to_string()],
        "Studios": ["StudioA"]
    }))
    .await
    .into_iter()
    .collect();
    assert_eq!(studio_a_ids, HashSet::from([short_id, mid_4k_id]));

    let recent_ids: HashSet<i64> = preview_check(json!({
        "SourceLibraryIds": [movie_lib.to_string()],
        "AddedWithinDays": 7
    }))
    .await
    .into_iter()
    .collect();
    assert_eq!(recent_ids, HashSet::from([short_id, mid_4k_id]));

    // D. PinnedItemIds precedence & explicit client SortBy override
    let (pinned_vlib, _) = create_virtual_library(
        &app,
        &admin_token,
        &format!("PinnedRule_{suffix}"),
        "movies",
        json!({
            "SourceLibraryIds": [movie_lib.to_string()],
            "MinCommunityRating": 8.0,
            "PinnedItemIds": [low_id.to_string()],
            "DefaultSortBy": "CommunityRating",
            "DefaultSortOrder": "Descending"
        }),
    )
    .await;

    let pinned_default: Value = app
        .get_auth(
            &format!("/Users/{admin_id}/Items?ParentId={pinned_vlib}&Recursive=true"),
            &admin_token,
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let default_ids = item_ids_from_envelope(&pinned_default);
    assert_eq!(default_ids, vec![low_id, long_id, short_id, mid_4k_id]);

    let client_sorted: Value = app
        .get_auth(
            &format!(
                "/Users/{admin_id}/Items?ParentId={pinned_vlib}&Recursive=true&SortBy=SortName&SortOrder=Ascending"
            ),
            &admin_token,
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let sorted_ids = item_ids_from_envelope(&client_sorted);
    assert_eq!(sorted_ids, vec![short_id, mid_4k_id, long_id, low_id]);

    for lib in [short_high_vlib, dv_vlib, pinned_vlib, movie_lib, tv_lib] {
        let _ = emby_db::repo::libraries::delete(&pool, lib).await;
    }
    let _ = emby_db::repo::users::delete(&pool, admin_id).await;
}

/// Strict physical-library & virtual-library ACL isolation (even for PinnedItemIds!)
/// plus real-time per-user watched state filtering across Items and Latest.
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn virtual_library_acl_isolation_and_per_user_watched_state() {
    let app = TestApp::spawn().await;
    let pool = test_pool().await;
    let suffix = &Uuid::new_v4().simple().to_string()[..8];

    let (admin_id, admin_token, _) = app
        .create_and_login_user(&pool, &format!("vl_acl_admin_{suffix}"), true)
        .await;

    let lib_a = insert_test_library(&pool, &format!("AclLibA_{suffix}"), "movies").await;
    let lib_b = insert_test_library(&pool, &format!("AclLibB_{suffix}"), "movies").await;

    let mut movie_a = empty_media_insert(format!("MovieA_{suffix}"), "Movie", lib_a);
    movie_a.path = Some(format!("/media/vl_acl_{suffix}/movie_a.mkv"));
    movie_a.community_rating = Some(8.5);
    let movie_a_id = emby_db::repo::items::insert(&pool, &movie_a).await.unwrap();

    let mut movie_b = empty_media_insert(format!("MovieB_{suffix}"), "Movie", lib_b);
    movie_b.path = Some(format!("/media/vl_acl_{suffix}/movie_b.mkv"));
    movie_b.community_rating = Some(9.2);
    let movie_b_id = emby_db::repo::items::insert(&pool, &movie_b).await.unwrap();

    // Virtual library with empty SourceLibraryIds, WatchedFilter=unplayed, and MovieB pinned
    let (all_movies_vlib, _) = create_virtual_library(
        &app,
        &admin_token,
        &format!("AllMovies_{suffix}"),
        "movies",
        json!({
            "SourceLibraryIds": [],
            "WatchedFilter": "unplayed",
            "PinnedItemIds": [movie_b_id.to_string()]
        }),
    )
    .await;

    // U1: allowed [LibA, AllMovies] — MUST NOT see LibB or MovieB even though pinned!
    let (u1_id, u1_token) = create_restricted_user(
        &app,
        &pool,
        &format!("vl_u1_{suffix}"),
        &[lib_a, all_movies_vlib],
    )
    .await;
    // U2: allowed [LibA, LibB, AllMovies] — sees both MovieA and MovieB (isolated from unrelated test libs)
    let (u2_id, u2_token) = create_restricted_user(
        &app,
        &pool,
        &format!("vl_u2_{suffix}"),
        &[lib_a, lib_b, all_movies_vlib],
    )
    .await;
    // U3: allowed [LibA] only (NOT AllMovies) — querying AllMovies returns 0 items
    let (u3_id, u3_token) =
        create_restricted_user(&app, &pool, &format!("vl_u3_{suffix}"), &[lib_a]).await;

    // 1. U1 sees ONLY MovieA and NEVER MovieB (even though MovieB is pinned)
    let u1_items: Value = app
        .get_auth(
            &format!("/Users/{u1_id}/Items?ParentId={all_movies_vlib}&Recursive=true"),
            &u1_token,
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(u1_items["TotalRecordCount"], 1);
    assert_eq!(item_ids_from_envelope(&u1_items), vec![movie_a_id]);

    let u1_latest: Value = app
        .get_auth(
            &format!("/Users/{u1_id}/Items/Latest?ParentId={all_movies_vlib}"),
            &u1_token,
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let u1_latest_ids: Vec<i64> = u1_latest
        .as_array()
        .unwrap()
        .iter()
        .map(|it| it["Id"].as_str().unwrap().parse::<i64>().unwrap())
        .collect();
    assert_eq!(u1_latest_ids, vec![movie_a_id]);

    // 2. U2 sees BOTH MovieB (pinned at 0) and MovieA
    let u2_before: Value = app
        .get_auth(
            &format!("/Users/{u2_id}/Items?ParentId={all_movies_vlib}&Recursive=true"),
            &u2_token,
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(u2_before["TotalRecordCount"], 2);
    assert_eq!(
        item_ids_from_envelope(&u2_before),
        vec![movie_b_id, movie_a_id]
    );

    // 3. U3 lacks ACL to AllMovies -> 0 items
    let u3_items: Value = app
        .get_auth(
            &format!("/Users/{u3_id}/Items?ParentId={all_movies_vlib}&Recursive=true"),
            &u3_token,
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(u3_items["TotalRecordCount"], 0);
    assert!(item_ids_from_envelope(&u3_items).is_empty());

    // 4. U2 marks MovieA played -> immediately disappears for U2 (Items & Latest),
    //    while U1 STILL sees MovieA!
    let mark_resp = app
        .post_auth(
            &format!("/Users/{u2_id}/PlayedItems/{movie_a_id}"),
            &u2_token,
        )
        .send()
        .await
        .unwrap();
    assert_eq!(mark_resp.status(), 200);

    let u2_after: Value = app
        .get_auth(
            &format!("/Users/{u2_id}/Items?ParentId={all_movies_vlib}&Recursive=true"),
            &u2_token,
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(u2_after["TotalRecordCount"], 1);
    assert_eq!(item_ids_from_envelope(&u2_after), vec![movie_b_id]);

    let u2_latest_after: Value = app
        .get_auth(
            &format!("/Users/{u2_id}/Items/Latest?ParentId={all_movies_vlib}"),
            &u2_token,
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let u2_latest_ids: Vec<i64> = u2_latest_after
        .as_array()
        .unwrap()
        .iter()
        .map(|it| it["Id"].as_str().unwrap().parse::<i64>().unwrap())
        .collect();
    assert_eq!(u2_latest_ids, vec![movie_b_id]);

    let u1_after: Value = app
        .get_auth(
            &format!("/Users/{u1_id}/Items?ParentId={all_movies_vlib}&Recursive=true"),
            &u1_token,
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(u1_after["TotalRecordCount"], 1);
    assert_eq!(item_ids_from_envelope(&u1_after), vec![movie_a_id]);

    for lib in [all_movies_vlib, lib_a, lib_b] {
        let _ = emby_db::repo::libraries::delete(&pool, lib).await;
    }
    for uid in [admin_id, u1_id, u2_id, u3_id] {
        let _ = emby_db::repo::users::delete(&pool, uid).await;
    }
}

/// Deterministic daily random pick with MaxItems pagination stability,
/// plus personalized TasteRecommend ranking vs cold-start fallback.
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn virtual_library_deterministic_daily_random_cap_and_taste_recommend() {
    let app = TestApp::spawn().await;
    let pool = test_pool().await;
    let suffix = &Uuid::new_v4().simple().to_string()[..8];

    let (admin_id, admin_token, _) = app
        .create_and_login_user(&pool, &format!("vl_taste_admin_{suffix}"), true)
        .await;
    let (user_a_id, user_a_token, _) = app
        .create_and_login_user(&pool, &format!("vl_taste_a_{suffix}"), false)
        .await;
    let (user_b_id, user_b_token, _) = app
        .create_and_login_user(&pool, &format!("vl_taste_b_{suffix}"), false)
        .await;

    let movie_lib = insert_test_library(&pool, &format!("TasteMovies_{suffix}"), "movies").await;

    let mut scifi_ids = Vec::new();
    let mut comedy_ids = Vec::new();
    for idx in 1..=6 {
        let mut scifi = empty_media_insert(format!("SciFi-{idx}-{suffix}"), "Movie", movie_lib);
        scifi.path = Some(format!("/media/vl_t_{suffix}/scifi_{idx}.mkv"));
        scifi.production_year = Some(2020 + idx);
        scifi.community_rating = Some(7.4 + (idx as f32) * 0.1);
        scifi.genres = json!(["Sci-Fi"]);
        scifi.studios = json!(["Nebula Pictures"]);
        scifi.tags = json!(["space"]);
        let id = emby_db::repo::items::insert(&pool, &scifi).await.unwrap();
        scifi_ids.push(id);

        let mut comedy = empty_media_insert(format!("Comedy-{idx}-{suffix}"), "Movie", movie_lib);
        comedy.path = Some(format!("/media/vl_t_{suffix}/comedy_{idx}.mkv"));
        comedy.production_year = Some(2020 + idx);
        comedy.community_rating = Some(8.0 + (idx as f32) * 0.1);
        comedy.genres = json!(["Comedy"]);
        comedy.studios = json!(["Laugh Factory"]);
        comedy.tags = json!(["sitcom"]);
        let id = emby_db::repo::items::insert(&pool, &comedy).await.unwrap();
        comedy_ids.push(id);
    }

    // 1. Deterministic daily random pick capped at MaxItems = 5
    let (daily_vlib, _) = create_virtual_library(
        &app,
        &admin_token,
        &format!("DailyPick_{suffix}"),
        "movies",
        json!({
            "SourceLibraryIds": [movie_lib.to_string()],
            "RandomPickEvery": "day",
            "MaxItems": 5
        }),
    )
    .await;

    let fetch_page = |start: i64, limit: i64| {
        let app = &app;
        let token = user_a_token.clone();
        async move {
            let body: Value = app
                .get_auth(
                    &format!(
                        "/Users/{user_a_id}/Items?ParentId={daily_vlib}&Recursive=true&StartIndex={start}&Limit={limit}"
                    ),
                    &token,
                )
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            let total = body["TotalRecordCount"].as_i64().unwrap();
            (total, item_ids_from_envelope(&body))
        }
    };

    let (t1, p1_first) = fetch_page(0, 3).await;
    let (t2, p2_first) = fetch_page(3, 3).await;
    assert_eq!(t1, 5);
    assert_eq!(t2, 5);
    assert_eq!(p1_first.len(), 3);
    assert_eq!(p2_first.len(), 2);
    let combined_first: HashSet<i64> = p1_first.iter().chain(p2_first.iter()).copied().collect();
    assert_eq!(
        combined_first.len(),
        5,
        "daily random pages must not overlap"
    );

    let (_, p1_second) = fetch_page(0, 3).await;
    let (_, p2_second) = fetch_page(3, 3).await;
    assert_eq!(
        p1_first, p1_second,
        "daily random page 1 must be deterministic across calls"
    );
    assert_eq!(
        p2_first, p2_second,
        "daily random page 2 must be deterministic across calls"
    );

    // 2. TasteRecommend ("猜你喜欢")
    let (taste_vlib, _) = create_virtual_library(
        &app,
        &admin_token,
        &format!("TasteRecommend_{suffix}"),
        "movies",
        json!({
            "Mode": "taste_recommend",
            "SourceLibraryIds": [movie_lib.to_string()],
            "WatchedFilter": "unplayed",
            "MaxItems": 5
        }),
    )
    .await;

    // User A watches & favorites 2 Sci-Fi movies
    for &seed_id in &scifi_ids[0..2] {
        assert_eq!(
            app.post_auth(
                &format!("/Users/{user_a_id}/PlayedItems/{seed_id}"),
                &user_a_token
            )
            .send()
            .await
            .unwrap()
            .status(),
            200
        );
        assert_eq!(
            app.post_auth(
                &format!("/Users/{user_a_id}/FavoriteItems/{seed_id}"),
                &user_a_token
            )
            .send()
            .await
            .unwrap()
            .status(),
            200
        );
    }

    let ua_taste: Value = app
        .get_auth(
            &format!("/Users/{user_a_id}/Items?ParentId={taste_vlib}&Recursive=true"),
            &user_a_token,
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let ua_ids = item_ids_from_envelope(&ua_taste);
    assert_eq!(ua_taste["TotalRecordCount"], 5);
    assert_eq!(ua_ids.len(), 5);
    // Excludes the 2 watched Sci-Fi seeds
    assert!(!ua_ids.contains(&scifi_ids[0]));
    assert!(!ua_ids.contains(&scifi_ids[1]));
    // Unwatched Sci-Fi movies rank ahead of Comedy movies despite lower base rating
    let remaining_scifi: HashSet<i64> = scifi_ids[2..].iter().copied().collect();
    for &top_id in &ua_ids[0..4] {
        assert!(
            remaining_scifi.contains(&top_id),
            "expected unwatched Sci-Fi in top 4 for User A, got {ua_ids:?}"
        );
    }
    assert!(
        comedy_ids.contains(&ua_ids[4]),
        "expected remaining slot to be filled by high-rated Comedy, got {ua_ids:?}"
    );

    // Brand-new User B (zero watch history) receives non-empty cold-start high-rated recommendations
    let ub_taste: Value = app
        .get_auth(
            &format!("/Users/{user_b_id}/Items?ParentId={taste_vlib}&Recursive=true"),
            &user_b_token,
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let ub_ids = item_ids_from_envelope(&ub_taste);
    assert_eq!(ub_taste["TotalRecordCount"], 5);
    assert_eq!(ub_ids.len(), 5);
    assert!(
        comedy_ids.contains(&ub_ids[0]),
        "cold-start User B should start with highest-rated items, got {ub_ids:?}"
    );

    for lib in [daily_vlib, taste_vlib, movie_lib] {
        let _ = emby_db::repo::libraries::delete(&pool, lib).await;
    }
    for uid in [admin_id, user_a_id, user_b_id] {
        let _ = emby_db::repo::users::delete(&pool, uid).await;
    }
}

/// Rule-based `People` filter (case-insensitive person_credits matching),
/// rule-scoped `/Years`, `/Genres`, `/Studios`, `/Items/Prefixes`, and
/// `/Shows/NextUp?ParentId={vlib}`.
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn virtual_library_people_filter_scoped_discovery_and_next_up() {
    let app = TestApp::spawn().await;
    let pool = test_pool().await;
    let suffix = &Uuid::new_v4().simple().to_string()[..8];

    let (admin_id, admin_token, _) = app
        .create_and_login_user(&pool, &format!("vl_people_admin_{suffix}"), true)
        .await;
    let movie_lib = insert_test_library(&pool, &format!("VlPeopleMov_{suffix}"), "movies").await;
    let tv_lib = insert_test_library(&pool, &format!("VlPeopleTv_{suffix}"), "tvshows").await;

    let mut nolan_film = empty_media_insert(format!("NolanSciFi_{suffix}"), "Movie", movie_lib);
    nolan_film.path = Some(format!("/media/vl_ppl_{suffix}/nolan.mkv"));
    nolan_film.production_year = Some(2014);
    nolan_film.genres = json!(["Sci-Fi"]);
    nolan_film.studios = json!(["Syncopy"]);
    nolan_film.people = json!([
        { "Id": format!("nolan_{suffix}"), "Name": "Christopher Nolan", "Type": "Director" }
    ]);
    let nolan_id = emby_db::repo::items::insert(&pool, &nolan_film)
        .await
        .unwrap();

    let mut tarantino_film =
        empty_media_insert(format!("TarantinoCrime_{suffix}"), "Movie", movie_lib);
    tarantino_film.path = Some(format!("/media/vl_ppl_{suffix}/tarantino.mkv"));
    tarantino_film.production_year = Some(1994);
    tarantino_film.genres = json!(["Crime"]);
    tarantino_film.studios = json!(["Miramax"]);
    tarantino_film.people = json!([
        { "Id": format!("tarantino_{suffix}"), "Name": "Quentin Tarantino", "Type": "Director" }
    ]);
    let _tarantino_id = emby_db::repo::items::insert(&pool, &tarantino_film)
        .await
        .unwrap();

    // TV Shows for NextUp scoping
    let (scifi_show_id, scifi_eps) = insert_test_series_and_episodes(
        &pool,
        tv_lib,
        &format!("SciFiNextShow_{suffix}"),
        unique_tmdb_id(),
        45 * 600_000_000,
        &[(1, 1, "S1E1"), (1, 2, "S1E2")],
    )
    .await;
    sqlx::query(
        "UPDATE media_entities SET genres = '[\"Sci-Fi\"]'::jsonb WHERE primary_version_id = $1",
    )
    .bind(scifi_show_id)
    .execute(&pool)
    .await
    .unwrap();

    let (comedy_show_id, comedy_eps) = insert_test_series_and_episodes(
        &pool,
        tv_lib,
        &format!("ComedyNextShow_{suffix}"),
        unique_tmdb_id(),
        45 * 600_000_000,
        &[(1, 1, "C1E1"), (1, 2, "C1E2")],
    )
    .await;
    sqlx::query(
        "UPDATE media_entities SET genres = '[\"Comedy\"]'::jsonb WHERE primary_version_id = $1",
    )
    .bind(comedy_show_id)
    .execute(&pool)
    .await
    .unwrap();

    // 1. People rule virtual library (case-insensitive)
    let (nolan_vlib, created) = create_virtual_library(
        &app,
        &admin_token,
        &format!("NolanCollection_{suffix}"),
        "movies",
        json!({
            "SourceLibraryIds": [movie_lib.to_string()],
            "People": ["christopher nolan"]
        }),
    )
    .await;
    assert_eq!(created["Config"]["People"], json!(["christopher nolan"]));

    let items: Value = app
        .get_auth(
            &format!("/Users/{admin_id}/Items?ParentId={nolan_vlib}&Recursive=true"),
            &admin_token,
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(items["TotalRecordCount"], 1);
    assert_eq!(item_ids_from_envelope(&items), vec![nolan_id]);

    // 2. Scoped /Years, /Genres, /Studios, /Items/Prefixes exclude TarantinoFilm
    let years: Value = app
        .get_auth(&format!("/Years?ParentId={nolan_vlib}"), &admin_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let year_names = item_names_from_envelope(&years);
    assert_eq!(year_names, vec!["2014"]);

    let genres: Value = app
        .get_auth(&format!("/Genres?ParentId={nolan_vlib}"), &admin_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(item_names_from_envelope(&genres), vec!["Sci-Fi"]);

    let studios: Value = app
        .get_auth(&format!("/Studios?ParentId={nolan_vlib}"), &admin_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(item_names_from_envelope(&studios), vec!["Syncopy"]);

    let prefixes: Value = app
        .get_auth(
            &format!("/Items/Prefixes?ParentId={nolan_vlib}"),
            &admin_token,
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let prefix_names: Vec<&str> = prefixes
        .as_array()
        .unwrap()
        .iter()
        .map(|it| it["Name"].as_str().unwrap())
        .collect();
    assert_eq!(prefix_names, vec!["N"]);

    // 3. /Shows/NextUp?ParentId={scifi_tv_vlib} scoped to SciFiShow only
    let (scifi_tv_vlib, _) = create_virtual_library(
        &app,
        &admin_token,
        &format!("SciFiTvOnly_{suffix}"),
        "tvshows",
        json!({
            "SourceLibraryIds": [tv_lib.to_string()],
            "Genres": ["Sci-Fi"]
        }),
    )
    .await;
    for ep in [scifi_eps[0], comedy_eps[0]] {
        assert_eq!(
            app.post_auth(&format!("/Users/{admin_id}/PlayedItems/{ep}"), &admin_token)
                .send()
                .await
                .unwrap()
                .status(),
            200
        );
    }

    let next_up: Value = app
        .get_auth(
            &format!("/Shows/NextUp?UserId={admin_id}&ParentId={scifi_tv_vlib}"),
            &admin_token,
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(item_ids_from_envelope(&next_up), vec![scifi_eps[1]]);

    for lib in [nolan_vlib, scifi_tv_vlib, movie_lib, tv_lib] {
        let _ = emby_db::repo::libraries::delete(&pool, lib).await;
    }
    let _ = emby_db::repo::users::delete(&pool, admin_id).await;
}

/// Rule-based Smart Collection (`OutputMode: "collection"`) end-to-end CRUD,
/// BoxSet visibility & ordered child membership, manual `POST .../Sync` refresh
/// after new movies arrive, global-rule validation guards (`WatchedFilter` /
/// `TasteRecommend` -> 400), live `OutputMode` switching (`collection <-> virtual_library`),
/// and `DELETE` BoxSet cleanup.
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn smart_rule_collection_crud_sync_boxset_visibility_and_mode_switch() {
    let app = TestApp::spawn().await;
    let pool = test_pool().await;
    let suffix = &Uuid::new_v4().simple().to_string()[..8];

    let (admin_id, admin_token, _) = app
        .create_and_login_user(&pool, &format!("sc_admin_{suffix}"), true)
        .await;
    let (member_id, member_token, _) = app
        .create_and_login_user(&pool, &format!("sc_member_{suffix}"), false)
        .await;

    let phys_lib = insert_test_library(&pool, &format!("ScMovies_{suffix}"), "movies").await;

    let mut m_4k_a = empty_media_insert(format!("4K_High_A_{suffix}"), "Movie", phys_lib);
    m_4k_a.path = Some(format!("/media/sc_{suffix}/a_4k.mkv"));
    m_4k_a.width = Some(3840);
    m_4k_a.height = Some(2160);
    m_4k_a.community_rating = Some(8.4);
    let movie_a_id = emby_db::repo::items::insert(&pool, &m_4k_a).await.unwrap();

    let mut m_4k_b = empty_media_insert(format!("4K_Higher_B_{suffix}"), "Movie", phys_lib);
    m_4k_b.path = Some(format!("/media/sc_{suffix}/b_4k.mkv"));
    m_4k_b.width = Some(3840);
    m_4k_b.height = Some(2160);
    m_4k_b.community_rating = Some(9.1);
    let movie_b_id = emby_db::repo::items::insert(&pool, &m_4k_b).await.unwrap();

    let mut m_1080p_c = empty_media_insert(format!("1080p_High_C_{suffix}"), "Movie", phys_lib);
    m_1080p_c.path = Some(format!("/media/sc_{suffix}/c_1080p.mkv"));
    m_1080p_c.width = Some(1920);
    m_1080p_c.height = Some(1080);
    m_1080p_c.community_rating = Some(9.5);
    let _movie_c_id = emby_db::repo::items::insert(&pool, &m_1080p_c)
        .await
        .unwrap();

    // 1. Reject WatchedFilter != "any" and Mode == "taste_recommend" on OutputMode: "collection"
    let bad_watched_resp = app
        .post_auth("/Linlang/VirtualLibraries", &admin_token)
        .json(&json!({
            "Name": format!("BadWatched_{suffix}"),
            "CollectionType": "movies",
            "OutputMode": "collection",
            "Config": {
                "SourceLibraryIds": [phys_lib.to_string()],
                "WatchedFilter": "unplayed"
            }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_watched_resp.status(), 400);

    let bad_taste_resp = app
        .post_auth("/Linlang/VirtualLibraries", &admin_token)
        .json(&json!({
            "Name": format!("BadTaste_{suffix}"),
            "CollectionType": "movies",
            "OutputMode": "collection",
            "Config": {
                "Mode": "taste_recommend",
                "SourceLibraryIds": [phys_lib.to_string()]
            }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_taste_resp.status(), 400);

    // 2. Create 4K + rating >= 8.0 Smart Collection (BoxSet)
    let sc_name = format!("4K高分精选_{suffix}");
    let create_resp = app
        .post_auth("/Linlang/VirtualLibraries", &admin_token)
        .json(&json!({
            "Name": sc_name,
            "CollectionType": "movies",
            "OutputMode": "collection",
            "Config": {
                "SourceLibraryIds": [phys_lib.to_string()],
                "Resolution": "4k",
                "MinCommunityRating": 8.0,
                "DefaultSortBy": "CommunityRating",
                "DefaultSortOrder": "Descending"
            }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(create_resp.status(), 201);
    let created: Value = create_resp.json().await.unwrap();
    let col_id_str = created["Id"].as_str().unwrap().to_owned();
    let col_id: i64 = col_id_str.parse().unwrap();
    assert_eq!(created["Name"], sc_name);
    assert_eq!(created["OutputMode"], "collection");
    assert_eq!(created["MatchedCount"], 2);
    assert!(
        created["LastSyncedAt"]
            .as_str()
            .is_some_and(|ts| !ts.is_empty())
    );

    // Visible in GET /Linlang/VirtualLibraries
    let admin_list: Value = app
        .get_auth("/Linlang/VirtualLibraries", &admin_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let listed_sc = admin_list["Items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|it| it["Id"].as_str() == Some(col_id_str.as_str()))
        .expect("smart collection should appear in /Linlang/VirtualLibraries");
    assert_eq!(listed_sc["OutputMode"], "collection");
    assert_eq!(listed_sc["MatchedCount"], 2);

    // Visible as a real BoxSet in /Items?Recursive=true&IncludeItemTypes=BoxSet and /Users/{uid}/Items?ParentId={col_id}
    let boxsets: Value = app
        .get_auth(
            "/Items?Recursive=true&IncludeItemTypes=BoxSet",
            &member_token,
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let found_boxset = boxsets["Items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|it| it["Id"].as_str() == Some(col_id_str.as_str()))
        .expect(
            "smart collection BoxSet must appear in /Items?Recursive=true&IncludeItemTypes=BoxSet",
        );
    assert_eq!(found_boxset["Type"], "BoxSet");
    assert_eq!(found_boxset["Name"], sc_name);

    let children_before: Value = app
        .get_auth(
            &format!("/Users/{member_id}/Items?ParentId={col_id}"),
            &member_token,
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(children_before["TotalRecordCount"], 2);
    assert_eq!(
        item_ids_from_envelope(&children_before),
        vec![movie_b_id, movie_a_id]
    );

    // 3. Insert a new matching 4K movie and trigger POST /Linlang/VirtualLibraries/{id}/Sync
    let mut m_4k_d = empty_media_insert(format!("4K_Top_D_{suffix}"), "Movie", phys_lib);
    m_4k_d.path = Some(format!("/media/sc_{suffix}/d_4k.mkv"));
    m_4k_d.width = Some(3840);
    m_4k_d.height = Some(2160);
    m_4k_d.community_rating = Some(9.6);
    let movie_d_id = emby_db::repo::items::insert(&pool, &m_4k_d).await.unwrap();

    let sync_resp = app
        .post_auth(
            &format!("/Linlang/VirtualLibraries/{col_id}/Sync"),
            &admin_token,
        )
        .send()
        .await
        .unwrap();
    assert_eq!(sync_resp.status(), 200);
    let sync_body: Value = sync_resp.json().await.unwrap();
    assert_eq!(sync_body["SyncedItems"], 3);
    assert_eq!(sync_body["Item"]["MatchedCount"], 3);

    let children_after_sync: Value = app
        .get_auth(
            &format!("/Users/{member_id}/Items?ParentId={col_id}"),
            &member_token,
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(children_after_sync["TotalRecordCount"], 3);
    assert_eq!(
        item_ids_from_envelope(&children_after_sync),
        vec![movie_d_id, movie_b_id, movie_a_id]
    );

    // 4. Switch OutputMode: Collection -> VirtualLibrary, then VirtualLibrary -> Collection
    let switch_to_vlib_resp = put_auth(
        &app,
        &format!("/Linlang/VirtualLibraries/{col_id}"),
        &admin_token,
    )
    .json(&json!({
        "Name": format!("4K高分虚拟库_{suffix}"),
        "CollectionType": "movies",
        "OutputMode": "virtual_library",
        "Config": {
            "SourceLibraryIds": [phys_lib.to_string()],
            "Resolution": "4k",
            "MinCommunityRating": 8.0,
            "DefaultSortBy": "CommunityRating",
            "DefaultSortOrder": "Descending"
        }
    }))
    .send()
    .await
    .unwrap();
    assert_eq!(switch_to_vlib_resp.status(), 200);
    let switched_vlib: Value = switch_to_vlib_resp.json().await.unwrap();
    let switched_vlib_id: i64 = switched_vlib["Id"].as_str().unwrap().parse().unwrap();
    assert_ne!(switched_vlib_id, col_id);
    assert_eq!(switched_vlib["OutputMode"], "virtual_library");
    assert!(
        emby_db::repo::collections::get_by_id(&pool, col_id)
            .await
            .unwrap()
            .is_none(),
        "old BoxSet should be removed when switching Collection -> VirtualLibrary"
    );

    // Calling /Sync on a virtual_library returns 400
    assert_eq!(
        app.post_auth(
            &format!("/Linlang/VirtualLibraries/{switched_vlib_id}/Sync"),
            &admin_token,
        )
        .send()
        .await
        .unwrap()
        .status(),
        400
    );

    // Switch back: VirtualLibrary -> Collection
    let renamed_sc = format!("4K高分合集V2_{suffix}");
    let switch_to_col_resp = put_auth(
        &app,
        &format!("/Linlang/VirtualLibraries/{switched_vlib_id}"),
        &admin_token,
    )
    .json(&json!({
        "Name": renamed_sc,
        "CollectionType": "movies",
        "OutputMode": "collection",
        "Config": {
            "SourceLibraryIds": [phys_lib.to_string()],
            "Resolution": "4k",
            "MinCommunityRating": 8.0,
            "DefaultSortBy": "CommunityRating",
            "DefaultSortOrder": "Descending"
        }
    }))
    .send()
    .await
    .unwrap();
    assert_eq!(switch_to_col_resp.status(), 200);
    let switched_col: Value = switch_to_col_resp.json().await.unwrap();
    let col2_id_str = switched_col["Id"].as_str().unwrap().to_owned();
    let col2_id: i64 = col2_id_str.parse().unwrap();
    assert_ne!(col2_id, switched_vlib_id);
    assert_eq!(switched_col["OutputMode"], "collection");
    assert_eq!(switched_col["MatchedCount"], 3);
    assert!(
        emby_db::repo::libraries::get_by_id(&pool, switched_vlib_id)
            .await
            .unwrap()
            .is_none(),
        "old virtual library should be removed when switching VirtualLibrary -> Collection"
    );

    // 5. Delete via DELETE /Linlang/VirtualLibraries/{id} removes the BoxSet
    let del_resp = app
        .delete_auth(
            &format!("/Linlang/VirtualLibraries/{col2_id}"),
            &admin_token,
        )
        .send()
        .await
        .unwrap();
    assert_eq!(del_resp.status(), 204);

    let boxsets_after_del: Value = app
        .get_auth(
            "/Items?Recursive=true&IncludeItemTypes=BoxSet",
            &member_token,
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        !boxsets_after_del["Items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|it| it["Id"].as_str() == Some(col2_id_str.as_str())),
        "deleted smart collection BoxSet must disappear from /Items?Recursive=true&IncludeItemTypes=BoxSet"
    );
    assert!(
        emby_db::repo::collections::get_by_id(&pool, col2_id)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        emby_db::repo::smart_collections::get_by_collection_id(&pool, col2_id)
            .await
            .unwrap()
            .is_none()
    );

    let _ = emby_db::repo::libraries::delete(&pool, phys_lib).await;
    let _ = emby_db::repo::users::delete(&pool, admin_id).await;
    let _ = emby_db::repo::users::delete(&pool, member_id).await;
}

#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn ordinary_delete_waits_for_adoption_and_preserves_rule_and_images() {
    use emby_db::repo::collections::{self, DeleteCollectionOutcome};
    use tokio::time::{Duration, sleep, timeout};

    let app = TestApp::spawn().await;
    let pool = test_pool().await;
    let name = format!("delete-adopt-{}", Uuid::new_v4().simple());
    let (admin, token, _) = app.create_and_login_user(&pool, &name, true).await;
    let id = collections::insert(&pool, &name, None, false)
        .await
        .unwrap();
    let path = format!("/tmp/{name}.jpg");
    sqlx::query(
        "INSERT INTO images (owner_type, owner_id, image_type, path, tag)
         VALUES ('Collection', $1, 'Primary', $2, 'original')",
    )
    .bind(id)
    .bind(&path)
    .execute(&pool)
    .await
    .unwrap();

    let mut adoption = pool.begin().await.unwrap();
    collections::lock_adoptable_global_collection_tx(&mut adoption, id)
        .await
        .unwrap();
    let blocker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *adoption)
        .await
        .unwrap();
    let request = app.delete_auth(&format!("/Items/{id}"), &token);
    let delete = tokio::spawn(request.send());
    // Wait for the actual lock conflict before publishing the rule.
    timeout(Duration::from_secs(5), async {
        loop {
            let blocked: bool = sqlx::query_scalar(
                "SELECT EXISTS (
                    SELECT 1 FROM pg_stat_activity WHERE $1 = ANY(pg_blocking_pids(pid))
                )",
            )
            .bind(blocker)
            .fetch_one(&pool)
            .await
            .unwrap();
            if blocked {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("ordinary deletion must wait for adoption");
    sqlx::query("INSERT INTO smart_collections (collection_id) VALUES ($1)")
        .bind(id)
        .execute(&mut *adoption)
        .await
        .unwrap();
    adoption.commit().await.unwrap();

    assert_eq!(delete.await.unwrap().unwrap().status(), 409);
    assert!(
        emby_db::repo::smart_collections::get_by_collection_id(&pool, id)
            .await
            .unwrap()
            .is_some()
    );
    sqlx::query("DELETE FROM smart_collections WHERE collection_id = $1")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        collections::delete_if_unmanaged(&pool, id).await.unwrap(),
        DeleteCollectionOutcome::Deleted(vec![path])
    );
    assert_eq!(
        collections::delete_if_unmanaged(&pool, id).await.unwrap(),
        DeleteCollectionOutcome::NotFound
    );
    let _ = emby_db::repo::users::delete(&pool, admin).await;
}

#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn smart_collection_adopt_external_ids_boxsets_view_library_scope_and_date_played_top_n() {
    let app = TestApp::spawn().await;
    let pool = test_pool().await;
    let suffix = &Uuid::new_v4().simple().to_string()[..8];

    let (admin_id, admin_token, _) = app
        .create_and_login_user(&pool, &format!("sc_adopt_adm_{suffix}"), true)
        .await;
    let movie_lib = insert_test_library(&pool, &format!("AdoptMovies_{suffix}"), "movies").await;
    let tv_lib = insert_test_library(&pool, &format!("AdoptTv_{suffix}"), "tvshows").await;
    let (member_id, member_token) = create_restricted_user(
        &app,
        &pool,
        &format!("sc_adopt_mem_{suffix}"),
        &[movie_lib, tv_lib],
    )
    .await;

    let imdb_1 = format!("tt9{:07}", unique_tmdb_id().rem_euclid(9_000_000) + 100_000);
    let tmdb_2 = unique_tmdb_id();
    let imdb_unmatched = format!("tt8{:07}", unique_tmdb_id().rem_euclid(9_000_000) + 100_000);

    let mut m1 = empty_media_insert(format!("Princess_A_{suffix}"), "Movie", movie_lib);
    m1.path = Some(format!("/media/adopt_{suffix}/a.mkv"));
    m1.provider_ids = json!({ "Imdb": imdb_1 });
    m1.community_rating = Some(8.2);
    let m1_id = emby_db::repo::items::insert(&pool, &m1).await.unwrap();

    let mut m2 = empty_media_insert(format!("Princess_B_{suffix}"), "Movie", movie_lib);
    m2.path = Some(format!("/media/adopt_{suffix}/b.mkv"));
    m2.provider_ids = json!({ "Tmdb": tmdb_2.to_string() });
    m2.community_rating = Some(9.1);
    let m2_id = emby_db::repo::items::insert(&pool, &m2).await.unwrap();

    let mut m3 = empty_media_insert(format!("Other_C_{suffix}"), "Movie", movie_lib);
    m3.path = Some(format!("/media/adopt_{suffix}/c.mkv"));
    m3.provider_ids = json!({ "Imdb": imdb_unmatched });
    m3.community_rating = Some(9.5);
    let m3_id = emby_db::repo::items::insert(&pool, &m3).await.unwrap();

    let (series_id, _) = insert_test_series_and_episodes(
        &pool,
        tv_lib,
        &format!("TvShow_{suffix}"),
        unique_tmdb_id(),
        24_000_000_000,
        &[(1, 1, "Pilot")],
    )
    .await;

    // Pre-existing imported static movie collection with custom overview + TV-only collection
    let static_col_id = emby_db::repo::collections::insert_with_items(
        &pool,
        &format!("迪士尼静态导入_{suffix}"),
        None,
        &[m3_id],
        false,
    )
    .await
    .unwrap();
    emby_db::repo::collections::update_manual_metadata(
        &pool,
        static_col_id,
        None,
        Some("原始导入合集简介"),
        true,
        None,
        None,
    )
    .await
    .unwrap();

    let tv_col_id = emby_db::repo::collections::insert_with_items(
        &pool,
        &format!("纯剧集合集_{suffix}"),
        None,
        &[series_id],
        false,
    )
    .await
    .unwrap();

    // 1. Adopt static_col_id in-place with ExternalIds rule (preserving existing Overview when omitted)
    let adopted_name = format!("迪士尼智能接管_{suffix}");
    let adopt_resp = app
        .post_auth("/Linlang/VirtualLibraries", &admin_token)
        .json(&json!({
            "Name": adopted_name,
            "CollectionType": "movies",
            "OutputMode": "collection",
            "AdoptCollectionId": static_col_id.to_string(),
            "Config": {
                "SourceLibraryIds": [movie_lib.to_string()],
                "ExternalIds": [imdb_1, tmdb_2.to_string()],
                "DefaultSortBy": "CommunityRating",
                "DefaultSortOrder": "Descending"
            }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(adopt_resp.status(), 201);
    let adopted_dto: Value = adopt_resp.json().await.unwrap();
    assert_eq!(adopted_dto["Id"], static_col_id.to_string());
    assert_eq!(adopted_dto["Overview"], "原始导入合集简介");
    assert_eq!(adopted_dto["MatchedCount"], 2);

    // Adopting an already-managed collection must fail with 400
    let dup_adopt = app
        .post_auth("/Linlang/VirtualLibraries", &admin_token)
        .json(&json!({
            "Name": format!("重复接管_{suffix}"),
            "CollectionType": "movies",
            "OutputMode": "collection",
            "AdoptCollectionId": static_col_id.to_string(),
            "Config": { "SourceLibraryIds": [movie_lib.to_string()] }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(dup_adopt.status(), 400);

    // Collection members replaced by ExternalIds matches (m2 then m1 by CommunityRating DESC)
    let adopted_children: Value = app
        .get_auth(
            &format!("/Users/{member_id}/Items?ParentId={static_col_id}"),
            &member_token,
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        item_ids_from_envelope(&adopted_children),
        vec![m2_id, m1_id]
    );

    // 2. Top-level /Users/{uid}/Views exposes "合集" (CollectionType="boxsets"), HomeSections omits latestmedia for boxsets
    let views: Value = app
        .get_auth(&format!("/Users/{member_id}/Views"), &member_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let boxsets_view = views["Items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["CollectionType"].as_str() == Some("boxsets"))
        .expect("top-level boxsets view must appear in /Users/{uid}/Views when collections exist");
    let boxsets_view_id = boxsets_view["Id"].as_str().unwrap();

    let boxsets_children: Value = app
        .get_auth(
            &format!("/Users/{member_id}/Items?ParentId={boxsets_view_id}"),
            &member_token,
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let boxsets_ids = item_ids_from_envelope(&boxsets_children);
    assert!(boxsets_ids.contains(&static_col_id));
    assert!(boxsets_ids.contains(&tv_col_id));
    assert!(
        boxsets_children["Items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|item| item.get("ChildCount").is_none()),
        "Default browse without Fields=ChildCount omits ChildCount on BoxSet cards"
    );

    // Real third-party client (CapyPlayer/Infuse) & WebUI MediaPage parameter matrix
    // against `CollectionType == "boxsets"` parent view:
    for client_qs in [
        format!("ParentId={boxsets_view_id}&Recursive=true&IncludeItemTypes=Movie"),
        format!("ParentId={boxsets_view_id}&Recursive=true&IncludeItemTypes=Movie,Series"),
        format!(
            "ParentId={boxsets_view_id}&Recursive=false&IncludeItemTypes=Movie,Series&ExcludeItemTypes=Folder,CollectionFolder&Fields=ChildCount,Overview"
        ),
    ] {
        let resp_body: Value = app
            .get_auth(
                &format!("/Users/{member_id}/Items?{client_qs}"),
                &member_token,
            )
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let ids = item_ids_from_envelope(&resp_body);
        assert!(
            ids.contains(&static_col_id) && ids.contains(&tv_col_id),
            "boxsets view must ignore generic IncludeItemTypes for `{client_qs}`, got {resp_body}"
        );
        if client_qs.contains("ChildCount") {
            let static_card = resp_body["Items"]
                .as_array()
                .unwrap()
                .iter()
                .find(|item| item["Id"].as_str() == Some(&static_col_id.to_string()))
                .unwrap();
            assert_eq!(
                static_card["ChildCount"], 2,
                "Fields=ChildCount must expose visible child count on BoxSet browse cards"
            );
        }
    }
    for empty_qs in [
        format!("ParentId={boxsets_view_id}&Recursive=true&ExcludeItemTypes=BoxSet"),
        format!("ParentId={boxsets_view_id}&Recursive=true&MediaTypes=Video"),
        format!("ParentId={boxsets_view_id}&Recursive=true&IsFolder=false"),
    ] {
        let empty_body: Value = app
            .get_auth(
                &format!("/Users/{member_id}/Items?{empty_qs}"),
                &member_token,
            )
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(
            empty_body["Items"].as_array().unwrap().len(),
            0,
            "explicit BoxSet exclusion `{empty_qs}` must return empty list"
        );
    }

    let home_sections: Value = app
        .get_auth(&format!("/Users/{member_id}/HomeSections"), &member_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        !home_sections
            .as_array()
            .unwrap()
            .iter()
            .any(|sec| sec["ParentId"].as_str() == Some(boxsets_view_id)),
        "HomeSections must not emit a latestmedia row for boxsets"
    );

    // Per-library ParentId={movie_lib}&IncludeItemTypes=BoxSet excludes TV-only collection!
    let movie_lib_boxsets: Value = app
        .get_auth(
            &format!(
                "/Users/{member_id}/Items?ParentId={movie_lib}&IncludeItemTypes=BoxSet&Recursive=true&Fields=ProviderIds,Overview"
            ),
            &member_token,
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let movie_boxset_ids = item_ids_from_envelope(&movie_lib_boxsets);
    assert!(movie_boxset_ids.contains(&static_col_id));
    assert!(
        !movie_boxset_ids.contains(&tv_col_id),
        "Movie library BoxSet browse must not leak TV-only collections"
    );

    // 3. SortBy=DatePlayed&SortOrder=Descending&EnableTotalRecordCount=false&Limit=1 fast path
    let unplayed_top1: Value = app
        .get_auth(
            &format!(
                "/Users/{member_id}/Items?ParentId={movie_lib}&SortBy=DatePlayed&SortOrder=Descending&Recursive=true&IncludeItemTypes=Movie,Episode&Fields=UserDataLastPlayedDate&EnableImages=false&EnableTotalRecordCount=false&Limit=1"
            ),
            &member_token,
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(unplayed_top1["Items"].as_array().unwrap().len(), 1);

    let mark_played = app
        .post_auth(
            &format!("/Users/{member_id}/PlayedItems/{m1_id}"),
            &member_token,
        )
        .send()
        .await
        .unwrap();
    assert_eq!(mark_played.status(), 200);

    let played_top1: Value = app
        .get_auth(
            &format!(
                "/Users/{member_id}/Items?ParentId={movie_lib}&SortBy=DatePlayed&SortOrder=Descending&Recursive=true&IncludeItemTypes=Movie,Episode&Fields=UserDataLastPlayedDate&EnableImages=false&EnableTotalRecordCount=false&Limit=1"
            ),
            &member_token,
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(item_ids_from_envelope(&played_top1), vec![m1_id]);

    // Cleanup
    let _ = app
        .delete_auth(
            &format!("/Linlang/VirtualLibraries/{static_col_id}"),
            &admin_token,
        )
        .send()
        .await;
    let _ = emby_db::repo::collections::delete(&pool, tv_col_id).await;
    let _ = emby_db::repo::libraries::delete(&pool, movie_lib).await;
    let _ = emby_db::repo::libraries::delete(&pool, tv_lib).await;
    let _ = emby_db::repo::users::delete(&pool, admin_id).await;
    let _ = emby_db::repo::users::delete(&pool, member_id).await;
}
