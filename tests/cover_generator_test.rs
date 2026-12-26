//! PostgreSQL 18 integration tests for the Library & Collection Cover Generator:
//! config listing, live preview & apply across physical libraries, virtual
//! libraries, and BoxSet collections, batch generation with manual-cover
//! protection & exclusion enforcement, admin-only access control, and custom
//! font upload validation.

use std::path::{Path, PathBuf};

use reqwest::header::{CACHE_CONTROL, CONTENT_TYPE, ETAG};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::common::{TestApp, empty_media_insert, insert_test_library, test_pool};

// Valid 200x300 1-bit PNGs (distinct hashes/tags for movie poster & manual cover).
const MOVIE_POSTER_PNG_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAMgAAAEsAQAAAACugcETAAAAHklEQVR42u3BMQEAAADCoPVPbQdvoAAAAAAAAADgNx54AAG94zQeAAAAAElFTkSuQmCC";
const MANUAL_COVER_PNG_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAMoAAAEvAQAAAAAs4GOAAAAAH0lEQVR42u3BAQ0AAADCoPdPbQ43oAAAAAAAAACASwMf9QABsWZ/BwAAAABJRU5ErkJggg==";

fn find_target<'a>(config_body: &'a Value, target_key: &str) -> &'a Value {
    config_body["Targets"]
        .as_array()
        .expect("Targets array in cover generator config")
        .iter()
        .find(|entry| entry["TargetKey"].as_str() == Some(target_key))
        .unwrap_or_else(|| panic!("expected target '{target_key}' in config: {config_body}"))
}

fn find_batch_item<'a>(batch_body: &'a Value, target_key: &str) -> &'a Value {
    batch_body["Results"]
        .as_array()
        .expect("Results array in batch response")
        .iter()
        .find(|entry| entry["TargetKey"].as_str() == Some(target_key))
        .unwrap_or_else(|| panic!("expected batch result for '{target_key}': {batch_body}"))
}

fn find_host_ttf_font() -> Option<PathBuf> {
    const CANDIDATES: &[&str] = &[
        "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
        "/usr/share/fonts/truetype/liberation/LiberationSans-Bold.ttf",
        "/usr/share/fonts/truetype/noto/NotoSans-Bold.ttf",
        "/usr/share/fonts/truetype/freefont/FreeSansBold.ttf",
    ];
    for candidate in CANDIDATES {
        let path = Path::new(candidate);
        if path.is_file() {
            return Some(path.to_path_buf());
        }
    }
    None
}

#[tokio::test]
#[ignore = "requires PostgreSQL 18"]
async fn cover_generator_config_preview_and_generate_for_physical_virtual_and_collection() {
    let app = TestApp::spawn().await;
    let pool = test_pool().await;
    let suffix = &Uuid::new_v4().simple().to_string()[..8];

    let (admin_id, admin_token, _) = app
        .create_and_login_user(&pool, &format!("cg_admin_{suffix}"), true)
        .await;

    // 1. Seed physical library + movie with local Primary poster, virtual library, and BoxSet collection.
    let phys_lib = insert_test_library(&pool, &format!("华语电影_{suffix}"), "movies").await;
    let mut movie = empty_media_insert(format!("CoverFilm_{suffix}"), "Movie", phys_lib);
    movie.path = Some(format!("/media/cg_{suffix}/film.mkv"));
    movie.production_year = Some(2024);
    movie.community_rating = Some(8.9);
    movie.genres = json!(["Drama"]);
    let movie_id = emby_db::repo::items::insert(&pool, &movie).await.unwrap();

    let upload_poster = app
        .post_auth(&format!("/Items/{movie_id}/Images/Primary"), &admin_token)
        .body(MOVIE_POSTER_PNG_B64)
        .send()
        .await
        .unwrap();
    assert_eq!(upload_poster.status(), 204);

    let candidates = emby_db::repo::items::cover_candidates(&pool, &[movie_id])
        .await
        .unwrap();
    assert_eq!(candidates.len(), 1);
    let entity_id = candidates[0].entity_id;
    let paths = emby_db::repo::images::get_entity_artwork_paths(&pool, &[entity_id, entity_id, -1])
        .await
        .unwrap();
    let (poster_path, _) = emby_db::repo::images::get_owner_image_path_and_tag(
        &pool, "Entity", entity_id, "Primary", 0,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(paths.len(), 1);
    assert_eq!(paths.get(&(entity_id, false)), Some(&poster_path));

    let vlib_resp = app
        .post_auth("/Linlang/VirtualLibraries", &admin_token)
        .json(&json!({
            "Name": format!("高分佳作_{suffix}"),
            "CollectionType": "movies",
            "Config": {
                "SourceLibraryIds": [phys_lib.to_string()],
                "MinCommunityRating": 8.0
            }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(vlib_resp.status(), 200);
    let vlib_body: Value = vlib_resp.json().await.unwrap();
    let vlib_id = vlib_body["Id"].as_str().unwrap().parse::<i64>().unwrap();

    let col_id = emby_db::repo::collections::insert_with_items(
        &pool,
        &format!("诺兰合集_{suffix}"),
        None,
        &[movie_id],
        false,
    )
    .await
    .unwrap();

    let phys_key = format!("library:{phys_lib}");
    let vlib_key = format!("library:{vlib_id}");
    let col_key = format!("collection:{col_id}");

    // 2. GET /Linlang/CoverGenerator/Config enumerates all 3 targets with correct default aspect ratios.
    let cfg_resp = app
        .get_auth("/Linlang/CoverGenerator/Config", &admin_token)
        .send()
        .await
        .unwrap();
    assert_eq!(cfg_resp.status(), 200);
    let cfg_body: Value = cfg_resp.json().await.unwrap();
    assert_eq!(cfg_body["DefaultFontScale"], "standard");
    let builtin_fonts: Vec<&Value> = cfg_body["Fonts"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|f| f["IsCustom"] == false)
        .collect();
    assert_eq!(
        builtin_fonts.len(),
        11,
        "expected 11 built-in SIL OFL fonts"
    );
    assert_eq!(
        builtin_fonts
            .iter()
            .filter(|f| f["IsLatinOnly"] == false)
            .count(),
        7,
        "expected 7 built-in CJK fonts"
    );
    assert_eq!(
        builtin_fonts
            .iter()
            .filter(|f| f["IsLatinOnly"] == true)
            .count(),
        4,
        "expected 4 built-in Latin fonts"
    );

    let phys_target = find_target(&cfg_body, &phys_key);
    assert_eq!(phys_target["Kind"], "library");
    assert_eq!(phys_target["IsVirtual"], false);
    assert_eq!(phys_target["DefaultAspectRatio"], "landscape_16x9");
    assert_eq!(phys_target["HasPrimaryImage"], false);
    assert_eq!(phys_target["IsGeneratedCover"], false);
    assert_eq!(phys_target["HasManualCover"], false);

    let vlib_target = find_target(&cfg_body, &vlib_key);
    assert_eq!(vlib_target["Kind"], "library");
    assert_eq!(vlib_target["IsVirtual"], true);
    assert_eq!(vlib_target["DefaultAspectRatio"], "landscape_16x9");

    let col_target = find_target(&cfg_body, &col_key);
    assert_eq!(col_target["Kind"], "collection");
    assert_eq!(col_target["IsVirtual"], false);
    assert_eq!(col_target["DefaultAspectRatio"], "portrait_2x3");

    // 3. POST /Linlang/CoverGenerator/Preview renders all 4 templates across 16:9 / 2:3 and font scales.
    for (template, font_scale) in [
        ("diagonal_collage", "standard"),
        ("layered_fan", "large"),
        ("hero_backdrop", "compact"),
        ("grid_collage", "large"),
    ] {
        let lib_preview = app
            .post_auth("/Linlang/CoverGenerator/Preview", &admin_token)
            .json(&json!({
                "TargetKey": phys_key,
                "Template": template,
                "FontScale": font_scale,
                "OutputFormat": "jpeg"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(lib_preview.status(), 200);
        assert_eq!(lib_preview.headers()[CONTENT_TYPE], "image/jpeg");
        assert_eq!(lib_preview.headers()[CACHE_CONTROL], "no-store");
        let palette = lib_preview
            .headers()
            .get("x-cover-palette")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(
            palette.starts_with('#') && palette.len() == 7,
            "palette={palette}"
        );
        let lib_preview_bytes = lib_preview.bytes().await.unwrap();
        assert_eq!(
            emby_metadata::images::read_image_dimensions_with_limits(&lib_preview_bytes).unwrap(),
            (1920, 1080)
        );

        let col_preview = app
            .post_auth("/Linlang/CoverGenerator/Preview", &admin_token)
            .json(&json!({
                "TargetKey": col_key,
                "Template": template,
                "FontScale": font_scale,
                "OutputFormat": "jpeg"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(col_preview.status(), 200);
        assert_eq!(col_preview.headers()[CONTENT_TYPE], "image/jpeg");
        let col_preview_bytes = col_preview.bytes().await.unwrap();
        assert_eq!(
            emby_metadata::images::read_image_dimensions_with_limits(&col_preview_bytes).unwrap(),
            (1000, 1500)
        );
    }

    // 4. POST /Linlang/CoverGenerator/Generate applies covers to all 3 targets and persists FontScale.
    for (target_key, item_id, expected_dims, template, font_scale) in [
        (
            &phys_key,
            phys_lib,
            (1920_u32, 1080_u32),
            "diagonal_collage",
            "large",
        ),
        (
            &vlib_key,
            vlib_id,
            (1920_u32, 1080_u32),
            "layered_fan",
            "standard",
        ),
        (
            &col_key,
            col_id,
            (1000_u32, 1500_u32),
            "grid_collage",
            "compact",
        ),
    ] {
        let gen_resp = app
            .post_auth("/Linlang/CoverGenerator/Generate", &admin_token)
            .json(&json!({
                "TargetKey": target_key,
                "Template": template,
                "FontScale": font_scale,
                "OutputFormat": "jpeg",
                "SaveConfig": true
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(gen_resp.status(), 200);
        let gen_body: Value = gen_resp.json().await.unwrap();
        assert_eq!(gen_body["TargetKey"].as_str(), Some(target_key.as_str()));
        assert_eq!(gen_body["Width"], expected_dims.0);
        assert_eq!(gen_body["Height"], expected_dims.1);
        let image_tag = gen_body["ImageTag"].as_str().unwrap().to_string();
        assert!(!image_tag.is_empty());

        // Verify standard Emby Primary image endpoint serves our generated cover.
        let served = app
            .get_auth(&format!("/Items/{item_id}/Images/Primary"), &admin_token)
            .send()
            .await
            .unwrap();
        assert_eq!(served.status(), 200);
        assert_eq!(served.headers()[CONTENT_TYPE], "image/jpeg");
        assert_eq!(served.headers()[ETAG], format!("\"{image_tag}\"").as_str());
        let served_bytes = served.bytes().await.unwrap();
        assert_eq!(
            emby_metadata::images::read_image_dimensions_with_limits(&served_bytes).unwrap(),
            expected_dims
        );
    }

    // 5. GET /Linlang/CoverGenerator/Config now reports IsGeneratedCover=true for all 3 targets.
    let cfg_after: Value = app
        .get_auth("/Linlang/CoverGenerator/Config", &admin_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    for key in [&phys_key, &vlib_key, &col_key] {
        let summary = find_target(&cfg_after, key);
        assert_eq!(summary["HasPrimaryImage"], true, "target={key}");
        assert_eq!(summary["IsGeneratedCover"], true, "target={key}");
        assert_eq!(summary["HasManualCover"], false, "target={key}");
        assert_eq!(
            summary["CurrentImageTag"], summary["Config"]["LastGeneratedTag"],
            "target={key}"
        );
        assert!(summary["Config"]["LastGeneratedAt"].is_string());
    }
    assert_eq!(
        find_target(&cfg_after, &phys_key)["Config"]["FontScale"],
        "large"
    );
    assert_eq!(
        find_target(&cfg_after, &col_key)["Config"]["FontScale"],
        "compact"
    );

    let _ = emby_db::repo::collections::delete(&pool, col_id).await;
    let _ = emby_db::repo::libraries::delete(&pool, vlib_id).await;
    let _ = emby_db::repo::libraries::delete(&pool, phys_lib).await;
    let _ = emby_db::repo::users::delete(&pool, admin_id).await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL 18"]
async fn cover_generator_batch_respects_manual_covers_and_exclusions() {
    let app = TestApp::spawn().await;
    let pool = test_pool().await;
    let suffix = &Uuid::new_v4().simple().to_string()[..8];

    let (admin_id, admin_token, _) = app
        .create_and_login_user(&pool, &format!("cg_batch_{suffix}"), true)
        .await;

    let manual_lib = insert_test_library(&pool, &format!("Manual_{suffix}"), "movies").await;
    let excluded_lib = insert_test_library(&pool, &format!("Excluded_{suffix}"), "movies").await;
    let empty_lib = insert_test_library(&pool, &format!("Empty_{suffix}"), "movies").await;
    let regen_lib = insert_test_library(&pool, &format!("Regen_{suffix}"), "movies").await;

    let manual_key = format!("library:{manual_lib}");
    let excluded_key = format!("library:{excluded_lib}");
    let empty_key = format!("library:{empty_lib}");
    let regen_key = format!("library:{regen_lib}");

    // Upload a manual cover directly via standard Emby image upload.
    let manual_upload = app
        .post_auth(&format!("/Items/{manual_lib}/Images/Primary"), &admin_token)
        .body(MANUAL_COVER_PNG_B64)
        .send()
        .await
        .unwrap();
    assert_eq!(manual_upload.status(), 204);
    let (_, manual_tag_before) = emby_db::repo::images::get_owner_image_path_and_tag(
        &pool, "Library", manual_lib, "Primary", 0,
    )
    .await
    .unwrap()
    .expect("manual cover row stored");

    // Mark excluded_lib as excluded and ensure RespectManualCovers is enabled.
    let mut targets_patch = serde_json::Map::new();
    targets_patch.insert(excluded_key.clone(), json!({ "Excluded": true }));
    let exclude_resp = app
        .post_auth("/Linlang/CoverGenerator/Config", &admin_token)
        .json(&json!({
            "RespectManualCovers": true,
            "Targets": targets_patch
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(exclude_resp.status(), 200);

    // Pre-generate regen_lib so it starts with IsGeneratedCover=true.
    let regen_init = app
        .post_auth("/Linlang/CoverGenerator/Generate", &admin_token)
        .json(&json!({ "TargetKey": regen_key, "SaveConfig": true }))
        .send()
        .await
        .unwrap();
    assert_eq!(regen_init.status(), 200);

    // Inspect initial config statuses.
    let cfg_before: Value = app
        .get_auth("/Linlang/CoverGenerator/Config", &admin_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        find_target(&cfg_before, &manual_key)["HasManualCover"],
        true
    );
    assert_eq!(
        find_target(&cfg_before, &excluded_key)["Config"]["Excluded"],
        true
    );
    assert_eq!(
        find_target(&cfg_before, &empty_key)["HasPrimaryImage"],
        false
    );
    assert_eq!(
        find_target(&cfg_before, &regen_key)["IsGeneratedCover"],
        true
    );

    // Run batch with Force=false -> manual skipped, excluded skipped, empty + regen generated.
    let batch_resp = app
        .post_auth("/Linlang/CoverGenerator/GenerateBatch", &admin_token)
        .json(&json!({
            "TargetKeys": [&manual_key, &excluded_key, &empty_key, &regen_key],
            "Force": false
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(batch_resp.status(), 200);
    let batch_body: Value = batch_resp.json().await.unwrap();
    assert_eq!(batch_body["Generated"], 2);
    assert_eq!(batch_body["SkippedManual"], 1);
    assert_eq!(batch_body["SkippedExcluded"], 1);
    assert_eq!(batch_body["Failed"], 0);
    assert_eq!(
        find_batch_item(&batch_body, &manual_key)["Status"],
        "skipped_manual"
    );
    assert_eq!(
        find_batch_item(&batch_body, &excluded_key)["Status"],
        "skipped_excluded"
    );
    assert_eq!(
        find_batch_item(&batch_body, &empty_key)["Status"],
        "generated"
    );
    assert_eq!(
        find_batch_item(&batch_body, &regen_key)["Status"],
        "generated"
    );

    // Manual cover tag must be untouched; excluded library must still have no image row.
    let (_, manual_tag_after_safe) = emby_db::repo::images::get_owner_image_path_and_tag(
        &pool, "Library", manual_lib, "Primary", 0,
    )
    .await
    .unwrap()
    .expect("manual cover still present");
    assert_eq!(manual_tag_after_safe, manual_tag_before);
    assert!(
        emby_db::repo::images::get_owner_image_path_and_tag(
            &pool,
            "Library",
            excluded_lib,
            "Primary",
            0
        )
        .await
        .unwrap()
        .is_none()
    );
    assert!(
        emby_db::repo::images::get_owner_image_path_and_tag(
            &pool, "Library", empty_lib, "Primary", 0
        )
        .await
        .unwrap()
        .is_some()
    );

    // Run batch with Force=true -> overrides manual cover, still respects explicit exclusion.
    let force_resp = app
        .post_auth("/Linlang/CoverGenerator/GenerateBatch", &admin_token)
        .json(&json!({
            "TargetKeys": [&manual_key, &excluded_key],
            "Force": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(force_resp.status(), 200);
    let force_body: Value = force_resp.json().await.unwrap();
    assert_eq!(force_body["Generated"], 1);
    assert_eq!(force_body["SkippedManual"], 0);
    assert_eq!(force_body["SkippedExcluded"], 1);
    assert_eq!(force_body["Failed"], 0);
    assert_eq!(
        find_batch_item(&force_body, &manual_key)["Status"],
        "generated"
    );
    assert_eq!(
        find_batch_item(&force_body, &excluded_key)["Status"],
        "skipped_excluded"
    );

    let (_, manual_tag_after_force) = emby_db::repo::images::get_owner_image_path_and_tag(
        &pool, "Library", manual_lib, "Primary", 0,
    )
    .await
    .unwrap()
    .expect("forced cover stored");
    assert_ne!(manual_tag_after_force, manual_tag_before);

    let cfg_after_force: Value = app
        .get_auth("/Linlang/CoverGenerator/Config", &admin_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        find_target(&cfg_after_force, &manual_key)["IsGeneratedCover"],
        true
    );
    assert_eq!(
        find_target(&cfg_after_force, &manual_key)["HasManualCover"],
        false
    );

    for lib_id in [manual_lib, excluded_lib, empty_lib, regen_lib] {
        let _ = emby_db::repo::libraries::delete(&pool, lib_id).await;
    }
    let _ = emby_db::repo::users::delete(&pool, admin_id).await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL 18"]
async fn cover_generator_requires_admin_and_rejects_bad_font_uploads() {
    let app = TestApp::spawn().await;
    let pool = test_pool().await;
    let suffix = &Uuid::new_v4().simple().to_string()[..8];

    let (admin_id, admin_token, _) = app
        .create_and_login_user(&pool, &format!("cg_sec_admin_{suffix}"), true)
        .await;
    let (member_id, member_token, _) = app
        .create_and_login_user(&pool, &format!("cg_sec_member_{suffix}"), false)
        .await;

    // 1. Non-admin receives 403 Forbidden on every /Linlang/CoverGenerator/* endpoint.
    assert_eq!(
        app.get_auth("/Linlang/CoverGenerator/Config", &member_token)
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    assert_eq!(
        app.post_auth("/Linlang/CoverGenerator/Config", &member_token)
            .json(&json!({}))
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    assert_eq!(
        app.post_auth("/Linlang/CoverGenerator/Preview", &member_token)
            .json(&json!({ "TargetKey": "library:1" }))
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    assert_eq!(
        app.post_auth("/Linlang/CoverGenerator/Generate", &member_token)
            .json(&json!({ "TargetKey": "library:1" }))
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    assert_eq!(
        app.post_auth("/Linlang/CoverGenerator/GenerateBatch", &member_token)
            .json(&json!({ "Force": false }))
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    assert_eq!(
        app.get_auth("/Linlang/CoverGenerator/Fonts", &member_token)
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    assert_eq!(
        app.post_auth(
            "/Linlang/CoverGenerator/Fonts?filename=test.ttf",
            &member_token
        )
        .body(b"invalid".to_vec())
        .send()
        .await
        .unwrap()
        .status(),
        403
    );
    assert_eq!(
        app.delete_auth("/Linlang/CoverGenerator/Fonts/test.ttf", &member_token)
            .send()
            .await
            .unwrap()
            .status(),
        403
    );

    // 2. Admin bad font uploads (path traversal, invalid extensions, invalid bytes) -> 400.
    for query in [
        "filename=../evil.ttf",
        "filename=sub/evil.ttf",
        "filename=.hidden.ttf",
        "filename=bad.woff2",
        "filename=broken.ttf",
    ] {
        let resp = app
            .post_auth(
                &format!("/Linlang/CoverGenerator/Fonts?{query}"),
                &admin_token,
            )
            .header(CONTENT_TYPE, "application/octet-stream")
            .body(b"definitely-not-a-valid-font".to_vec())
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400, "expected 400 for query '{query}'");
    }

    let bad_multipart = reqwest::multipart::Form::new().part(
        "file",
        reqwest::multipart::Part::bytes(b"not-a-font".to_vec()).file_name("../escape.ttf"),
    );
    let bad_mp_resp = app
        .post_auth("/Linlang/CoverGenerator/Fonts", &admin_token)
        .multipart(bad_multipart)
        .send()
        .await
        .unwrap();
    assert_eq!(bad_mp_resp.status(), 400);

    // 3. Path traversal and built-in IDs rejected on DELETE -> 400.
    for bad_delete in ["..%2Fevil.ttf", "a..b.ttf", "smiley-sans"] {
        let resp = app
            .delete_auth(
                &format!("/Linlang/CoverGenerator/Fonts/{bad_delete}"),
                &admin_token,
            )
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400, "expected 400 deleting '{bad_delete}'");
    }

    // 4. Positive round-trip when a host TTF font is available.
    if let Some(font_path) = find_host_ttf_font() {
        let font_bytes = tokio::fs::read(&font_path).await.unwrap();
        let upload_name = format!("UploadTest_{suffix}.ttf");
        let form = reqwest::multipart::Form::new().part(
            "file",
            reqwest::multipart::Part::bytes(font_bytes).file_name(upload_name.clone()),
        );
        let upload_resp = app
            .post_auth("/Linlang/CoverGenerator/Fonts", &admin_token)
            .multipart(form)
            .send()
            .await
            .unwrap();
        assert_eq!(upload_resp.status(), 200);
        let upload_body: Value = upload_resp.json().await.unwrap();
        let expected_id = format!("custom:{upload_name}");
        assert_eq!(
            upload_body["Font"]["Id"].as_str(),
            Some(expected_id.as_str())
        );
        assert_eq!(upload_body["Font"]["IsCustom"], true);
        assert_eq!(upload_body["Font"]["Available"], true);

        let listed: Vec<Value> = app
            .get_auth("/Linlang/CoverGenerator/Fonts", &admin_token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(
            listed
                .iter()
                .any(|f| f["Id"].as_str() == Some(expected_id.as_str()))
        );

        let del_resp = app
            .delete_auth(
                &format!("/Linlang/CoverGenerator/Fonts/{expected_id}"),
                &admin_token,
            )
            .send()
            .await
            .unwrap();
        assert_eq!(del_resp.status(), 204);

        let del_again = app
            .delete_auth(
                &format!("/Linlang/CoverGenerator/Fonts/{expected_id}"),
                &admin_token,
            )
            .send()
            .await
            .unwrap();
        assert_eq!(del_again.status(), 404);
    }

    let _ = emby_db::repo::users::delete(&pool, admin_id).await;
    let _ = emby_db::repo::users::delete(&pool, member_id).await;
}
