use emby_db::models::ImageRow;
use emby_db::repo::{images, items, libraries, people, taxonomy, users};
use reqwest::header::{CACHE_CONTROL, CONTENT_TYPE, ETAG, IF_NONE_MATCH};
use serde_json::{Value, json};
use std::path::Path;
use std::time::Duration;
use tokio::time::{sleep, timeout};
use uuid::Uuid;

use crate::common::{TestApp, empty_media_insert, insert_test_library, test_pool};

#[tokio::test]
#[ignore = "requires PostgreSQL 18"]
async fn listing_after_missing_backdrop_returns_compacted_deletion_indices() {
    let app = TestApp::spawn().await;
    let pool = test_pool().await;
    let suffix = Uuid::new_v4().simple().to_string();
    let (admin, token, _) = app
        .create_and_login_user(&pool, &format!("backdrops-{suffix}"), true)
        .await;
    let library = insert_test_library(&pool, &format!("Artwork {suffix}"), "movies").await;
    let mut movie = empty_media_insert(format!("Movie {suffix}"), "Movie", library);
    movie.path = Some(format!("/media/{suffix}.mkv"));
    let (id, entity, _) = items::insert_with_status(&pool, &movie).await.unwrap();
    let endpoint = format!("/Items/{id}/Images");

    // Three different 1x1 PNGs (red, green, blue) ensure distinct blob paths.
    for png in [
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC",
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGNg+M8AAAICAQB7CYF4AAAAAElFTkSuQmCC",
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGNgYPgPAAEDAQAIicLsAAAAAElFTkSuQmCC",
    ] {
        let response = app
            .post_auth(&format!("{endpoint}/Backdrop"), &token)
            .body(png)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 204);
    }
    let original = images::list_owner_images_ordered(&pool, "Entity", entity)
        .await
        .unwrap();
    let [missing, a, b] = original.as_slice() else {
        panic!("expected three backdrops");
    };
    assert_eq!(
        [missing.image_index, a.image_index, b.image_index],
        [0, 1, 2]
    );
    tokio::fs::remove_file(&missing.path).await.unwrap();

    let response = app.get_auth(&endpoint, &token).send().await.unwrap();
    assert_eq!(response.status(), 200);
    let listed: Vec<Value> = response.json().await.unwrap();
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[0]["Path"], a.path);
    assert_eq!(listed[1]["Path"], b.path);
    let indices: Vec<_> = listed
        .iter()
        .map(|row| row["ImageIndex"].as_i64().unwrap())
        .collect();
    assert_eq!(indices, [0, 1]);

    let response = app
        .delete_auth(&format!("{endpoint}/Backdrop/{}", indices[0]), &token)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 204);
    let remaining = images::list_owner_images_ordered(&pool, "Entity", entity)
        .await
        .unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].id, b.id);
    assert_eq!(remaining[0].image_index, 0);
    assert_eq!(remaining[0].path, b.path);
    assert!(tokio::fs::try_exists(&b.path).await.unwrap());

    libraries::delete(&pool, library).await.unwrap();
    users::delete(&pool, admin).await.unwrap();
}

const IMMUTABLE: &str = "public, max-age=31536000, immutable";
const REVALIDATE: &str = "public, max-age=0, must-revalidate";

// Distinct 1-bit PNGs keep each route's content tag and cache entry independent.
const POSTER: &str = "iVBORw0KGgoAAAANSUhEUgAAAMgAAAEsAQAAAACugcETAAAAHklEQVR42u3BMQEAAADCoPVPbQdvoAAAAAAAAADgNx54AAG94zQeAAAAAElFTkSuQmCC";
const RESTRICTED: &str = "iVBORw0KGgoAAAANSUhEUgAAAMoAAAEvAQAAAAAs4GOAAAAAH0lEQVR42u3BAQ0AAADCoPdPbQ43oAAAAAAAAACASwMf9QABsWZ/BwAAAABJRU5ErkJggg==";
const LEGACY: &str = "iVBORw0KGgoAAAANSUhEUgAAAMwAAAEyAQAAAACetgKCAAAAHklEQVR42u3BAQ0AAADCoPdP7ewBFAAAAAAAAADADSBGAAHy9RuOAAAAAElFTkSuQmCC";
const GENRE: &str = "iVBORw0KGgoAAAANSUhEUgAAAM4AAAE1AQAAAACHRuIHAAAAH0lEQVR42u3BMQEAAADCoPVPbQo/oAAAAAAAAAAALgYglwABHUf7RAAAAABJRU5ErkJggg==";
const PERSON: &str = "iVBORw0KGgoAAAANSUhEUgAAANAAAAE4AQAAAAACv0CCAAAAH0lEQVR42u3BAQ0AAADCoPdPbQ43oAAAAAAAAAAAPgwg6AABXHlGggAAAABJRU5ErkJggg==";

async fn upload_primary(app: &TestApp, token: &str, id: i64, png: &'static str) {
    let response = app
        .post_auth(&format!("/Items/{id}/Images/Primary"), token)
        .body(png)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 204);
}

async fn primary_row(pool: &sqlx::PgPool, kind: &str, owner: i64) -> ImageRow {
    images::get_owner_image(pool, kind, owner, "Primary", 0)
        .await
        .unwrap()
        .unwrap()
}

#[tokio::test]
#[ignore = "requires PostgreSQL 18"]
async fn missing_library_primary_is_pruned_and_replaced_by_placeholder_on_first_get() {
    let app = TestApp::spawn().await;
    let pool = test_pool().await;
    let suffix = Uuid::new_v4().simple().to_string();
    let (admin, token, _) = app
        .create_and_login_user(&pool, &format!("library-image-{suffix}"), true)
        .await;
    let library = insert_test_library(&pool, &format!("Artwork {suffix}"), "movies").await;
    upload_primary(&app, &token, library, POSTER).await;
    let row = primary_row(&pool, "Library", library).await;
    tokio::fs::remove_file(&row.path).await.unwrap();

    let endpoint = format!("/Items/{library}/Images/Primary");
    let first = app.get_auth(&endpoint, &token).send().await.unwrap();
    assert_eq!(first.status(), 200);
    assert_eq!(first.headers()[CONTENT_TYPE], "image/png");
    assert_ne!(first.headers()[ETAG], format!("\"{}\"", row.tag).as_str());
    let placeholder = first.bytes().await.unwrap();
    assert_eq!(
        emby_metadata::images::read_image_dimensions_with_limits(&placeholder).unwrap(),
        (512, 288)
    );
    assert!(
        images::get_owner_image(&pool, "Library", library, "Primary", 0)
            .await
            .unwrap()
            .is_none()
    );
    let indexed = app
        .get_auth(&format!("{endpoint}/1"), &token)
        .send()
        .await
        .unwrap();
    assert_eq!(indexed.status(), 404);

    libraries::delete(&pool, library).await.unwrap();
    users::delete(&pool, admin).await.unwrap();
}

async fn poster_movie(
    app: &TestApp,
    pool: &sqlx::PgPool,
    token: &str,
    library: i64,
    png: &'static str,
) -> (String, ImageRow) {
    let name = format!("Poster-{}", Uuid::new_v4());
    let mut movie = empty_media_insert(name.clone(), "Movie", library);
    movie.path = Some(format!("/media/{name}.mkv"));
    let (id, entity, _) = items::insert_with_status(pool, &movie).await.unwrap();
    upload_primary(app, token, id, png).await;
    let row = primary_row(pool, "Entity", entity).await;
    (format!("/Items/{id}/Images/Primary"), row)
}

fn variant_etag(response: &reqwest::Response, tag: &str, policy: &str) -> String {
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()[CACHE_CONTROL], policy);
    let etag = response.headers()[ETAG].to_str().unwrap();
    let hash = etag
        .strip_prefix(&format!("\"{tag}-"))
        .and_then(|s| s.strip_suffix('"'))
        .unwrap();
    assert_eq!(hash.len(), 16);
    assert!(hash.bytes().all(|b| b.is_ascii_hexdigit()));
    etag.to_owned()
}

async fn assert_warm_without_original(
    app: &TestApp,
    token: &str,
    url: &str,
    tag: &str,
    path: &str,
    policy: &str,
) {
    let first = app.get_auth(url, token).send().await.unwrap();
    let etag = variant_etag(&first, tag, policy);
    let body = first.bytes().await.unwrap();
    assert_eq!(
        emby_metadata::images::read_image_dimensions_with_limits(&body).unwrap(),
        (100, 150)
    );

    let moved = format!("{path}.aside");
    tokio::fs::rename(path, &moved).await.unwrap();
    let conditional = app
        .get_auth(url, token)
        .header(IF_NONE_MATCH, format!("W/{etag}"))
        .send()
        .await
        .unwrap();
    assert_eq!(conditional.status(), 304);
    assert_eq!(conditional.headers()[ETAG], etag.as_str());
    assert_eq!(conditional.headers()[CACHE_CONTROL], policy);
    assert!(conditional.bytes().await.unwrap().is_empty());

    let warm = app.get_auth(url, token).send().await.unwrap();
    assert_eq!(variant_etag(&warm, tag, policy), etag);
    assert_eq!(warm.bytes().await.unwrap(), body);
    tokio::fs::rename(moved, path).await.unwrap();
}

async fn assert_poster_access(
    app: &TestApp,
    pool: &sqlx::PgPool,
    admin: &str,
    limited: &str,
    restricted: i64,
    rendered: &Path,
) {
    let (endpoint, row) = poster_movie(app, pool, admin, restricted, RESTRICTED).await;
    let url = format!("{endpoint}?maxWidth=100&tag={}", row.tag);
    let first = app.get_auth(&url, admin).send().await.unwrap();
    let etag = variant_etag(&first, &row.tag, IMMUTABLE);
    let bytes = first.bytes().await.unwrap();
    // Publication precedes the asynchronous atomic rename.
    timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(mut entries) = tokio::fs::read_dir(rendered).await {
                while let Some(file) = entries.next_entry().await.unwrap() {
                    if file.file_name().to_string_lossy().starts_with("v2_") {
                        assert_eq!(bytes, tokio::fs::read(file.path()).await.unwrap());
                        return;
                    }
                }
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    for request in [
        app.get_auth(&url, limited),
        app.get_auth(&url, limited).header(IF_NONE_MATCH, etag),
    ] {
        assert_eq!(request.send().await.unwrap().status(), 404);
    }
}

async fn assert_lazy_backfill(app: &TestApp, pool: &sqlx::PgPool, token: &str, library: i64) {
    let (url, row) = poster_movie(app, pool, token, library, LEGACY).await;
    sqlx::query("UPDATE images SET width = NULL, height = NULL WHERE id = $1")
        .bind(row.id)
        .execute(pool)
        .await
        .unwrap();
    let dimensions = || {
        sqlx::query_as::<_, (Option<i32>, Option<i32>)>(
            "SELECT width, height FROM images WHERE id = $1",
        )
        .bind(row.id)
        .fetch_one(pool)
    };
    let original = app.get_auth(&url, token).send().await.unwrap();
    assert_eq!(original.status(), 200);
    assert_eq!(dimensions().await.unwrap(), (None, None));
    let url = format!("{url}?maxWidth=100");
    let first = app.get_auth(&url, token).send().await.unwrap();
    let etag = variant_etag(&first, &row.tag, REVALIDATE);
    timeout(Duration::from_secs(5), async {
        while dimensions().await.unwrap() != (Some(204), Some(306)) {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let second = app.get_auth(&url, token).send().await.unwrap();
    assert_eq!(variant_etag(&second, &row.tag, REVALIDATE), etag);
    assert!(
        !images::backfill_dimensions_if_missing(pool, row.id, &row.tag, &row.path, 1, 2)
            .await
            .unwrap()
    );
    assert_eq!(dimensions().await.unwrap(), (Some(204), Some(306)));

    // Force a fresh header read on a cold movie. Hold a replacement uncommitted
    // so the HTTP read observes the old tag while its background UPDATE waits on our lock.
    let (race_url, race_row) = poster_movie(app, pool, token, library, LEGACY).await;
    let race_url = format!("{race_url}?maxWidth=100");
    let old_tag = Uuid::new_v4().to_string();
    sqlx::query("UPDATE images SET tag = $2, width = NULL, height = NULL WHERE id = $1")
        .bind(race_row.id)
        .bind(&old_tag)
        .execute(pool)
        .await
        .unwrap();
    let mut replacement = pool.begin().await.unwrap();
    let blocker: i32 =
        sqlx::query_scalar("UPDATE images SET tag = $2 WHERE id = $1 RETURNING pg_backend_pid()")
            .bind(race_row.id)
            .bind(Uuid::new_v4().to_string())
            .fetch_one(&mut *replacement)
            .await
            .unwrap();
    let response = app
        .get_auth(&race_url, token)
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .unwrap();
    variant_etag(&response, &old_tag, REVALIDATE);
    timeout(Duration::from_secs(5), async {
        loop {
            let blocked: bool = sqlx::query_scalar(
                "SELECT EXISTS (
                    SELECT 1 FROM pg_stat_activity WHERE $1 = ANY(pg_blocking_pids(pid))
                )",
            )
            .bind(blocker)
            .fetch_one(pool)
            .await
            .unwrap();
            if blocked {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    replacement.commit().await.unwrap();
    // Queue behind the writer before checking what it committed.
    let after: (Option<i32>, Option<i32>) =
        sqlx::query_as("SELECT width, height FROM images WHERE id = $1 FOR UPDATE")
            .bind(race_row.id)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(after, (None, None));
}

async fn assert_genre_and_person_hits(
    app: &TestApp,
    pool: &sqlx::PgPool,
    token: &str,
    genre: &str,
    actor: &str,
    identity: &str,
) {
    let genre_id = taxonomy::ensure_genre_rows(pool, &[genre.to_owned()])
        .await
        .unwrap()[0]
        .id;
    upload_primary(app, token, genre_id, GENRE).await;
    let row = primary_row(pool, "Genre", genre_id).await;
    assert_warm_without_original(
        app,
        token,
        &format!(
            "/Genres/{genre}/Images/Primary?maxWidth=100&tag={}",
            row.tag
        ),
        &row.tag,
        &row.path,
        IMMUTABLE,
    )
    .await;

    let person = people::get_by_identity(pool, identity)
        .await
        .unwrap()
        .unwrap();
    upload_primary(app, token, person.id, PERSON).await;
    let person = people::get_by_identity(pool, identity)
        .await
        .unwrap()
        .unwrap();
    let tag = person.primary_image_tag.unwrap();
    assert_warm_without_original(
        app,
        token,
        &format!("/Persons/{actor}/Images/Primary?maxWidth=100&tag={tag}"),
        &tag,
        &person.image_path.unwrap(),
        IMMUTABLE,
    )
    .await;

    images::delete_owner_images(pool, "Genre", genre_id, "Primary", None)
        .await
        .unwrap();
    sqlx::query("DELETE FROM taxonomy_items WHERE id = $1")
        .bind(genre_id)
        .execute(pool)
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "requires PostgreSQL 18"]
async fn poster_wall_hot_path_enforces_access_tag_caching_variant_304_and_lazy_backfill() {
    let app = TestApp::spawn().await;
    let pool = test_pool().await;
    let suffix = Uuid::new_v4().simple().to_string();
    let allowed = insert_test_library(&pool, &format!("Allowed {suffix}"), "movies").await;
    let restricted = insert_test_library(&pool, &format!("Private {suffix}"), "movies").await;
    let (admin, token, _) = app
        .create_and_login_user(&pool, &format!("admin-{suffix}"), true)
        .await;
    let username = format!("viewer-{suffix}");
    let viewer = users::insert(
        &pool,
        &username,
        "",
        &json!({
            "IsAdministrator": false, "IsDisabled": false, "EnableAllDevices": true,
            "EnableAllFolders": false, "EnabledFolders": [allowed.to_string()]
        }),
        &json!({}),
    )
    .await
    .unwrap();
    let limited = app.authenticate_token(&username, &username).await;
    let genre = format!("Genre-{suffix}");
    let actor = format!("Actor-{suffix}");
    let identity = format!("actor-id-{suffix}");
    let mut movie = empty_media_insert(format!("Movie {suffix}"), "Movie", allowed);
    movie.path = Some(format!("/media/{suffix}.mkv"));
    movie.genres = json!([genre]);
    movie.people = json!([{"Id": identity, "Name": actor, "Type": "Actor"}]);
    let (id, entity, _) = items::insert_with_status(&pool, &movie).await.unwrap();
    people::materialize_item_credits(&pool, id).await.unwrap();
    upload_primary(&app, &token, id, POSTER).await;
    let row = primary_row(&pool, "Entity", entity).await;
    let tag = &row.tag;
    let endpoint = format!("/Items/{id}/Images/Primary");
    let url = format!("{endpoint}?quality=90&maxWidth=500&tag={tag}");
    let original_etag = format!("\"{tag}\"");
    let original = tokio::fs::read(&row.path).await.unwrap();
    for request in [app.get_auth(&url, &limited), app.get(&url)] {
        let response = request.send().await.unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(response.headers()[ETAG], original_etag.as_str());
        assert_eq!(response.headers()[CACHE_CONTROL], IMMUTABLE);
        assert_eq!(response.headers()[CONTENT_TYPE], "image/png");
        assert_eq!(response.bytes().await.unwrap(), original);
    }
    // TestApp uses a unique cache root, with originals in images/blobs/xx/.
    let rendered = Path::new(&row.path)
        .ancestors()
        .nth(3)
        .unwrap()
        .join("rendered");
    if tokio::fs::try_exists(&rendered).await.unwrap() {
        let mut files = tokio::fs::read_dir(&rendered).await.unwrap();
        assert!(files.next_entry().await.unwrap().is_none());
    }
    assert_poster_access(&app, &pool, &token, &limited, restricted, &rendered).await;

    let variant = format!("{endpoint}?maxWidth=100");
    let mismatch = app
        .get_auth(&variant, &limited)
        .header(IF_NONE_MATCH, original_etag.as_str())
        .send()
        .await
        .unwrap();
    let etag = variant_etag(&mismatch, tag, REVALIDATE);
    assert_ne!(etag, original_etag);
    let stale = app
        .get_auth(&format!("{endpoint}?tag=stale&maxWidth=100"), &limited)
        .send()
        .await
        .unwrap();
    assert_eq!(variant_etag(&stale, tag, REVALIDATE), etag);
    for suffix in ["", "/50"] {
        let path = format!("{endpoint}/0/{tag}/jpg/100/0/0/0{suffix}");
        let response = app.get_auth(&path, &limited).send().await.unwrap();
        assert_ne!(variant_etag(&response, tag, IMMUTABLE), etag);
        assert_eq!(response.headers()[CONTENT_TYPE], "image/jpeg");
        let stale = app
            .get_auth(&format!("{path}?tag=stale"), &limited)
            .send()
            .await
            .unwrap();
        assert_eq!(stale.headers()[CACHE_CONTROL], REVALIDATE);
    }
    assert_warm_without_original(&app, &limited, &variant, tag, &row.path, REVALIDATE).await;
    assert_lazy_backfill(&app, &pool, &token, allowed).await;
    assert_genre_and_person_hits(&app, &pool, &token, &genre, &actor, &identity).await;

    libraries::delete(&pool, restricted).await.unwrap();
    libraries::delete(&pool, allowed).await.unwrap();
    sqlx::query("DELETE FROM people WHERE identity_key = $1")
        .bind(identity)
        .execute(&pool)
        .await
        .unwrap();
    users::delete(&pool, viewer).await.unwrap();
    users::delete(&pool, admin).await.unwrap();
}

#[tokio::test]
#[ignore = "requires PostgreSQL 18"]
async fn image_target_cache_hits_locally_enforces_acl_and_invalidates_on_mutations() {
    let app = TestApp::spawn().await;
    let pool = test_pool().await;
    let suffix = Uuid::new_v4().simple().to_string();
    let visible_lib = insert_test_library(&pool, &format!("ImgCacheVis {suffix}"), "movies").await;
    let hidden_lib = insert_test_library(&pool, &format!("ImgCacheHid {suffix}"), "movies").await;
    let (admin, admin_token, _) = app
        .create_and_login_user(&pool, &format!("img-cache-admin-{suffix}"), true)
        .await;
    let viewer_name = format!("img-cache-viewer-{suffix}");
    let viewer = users::insert(
        &pool,
        &viewer_name,
        "",
        &json!({
            "IsAdministrator": false,
            "IsDisabled": false,
            "EnableAllDevices": true,
            "EnableAllFolders": false,
            "EnabledFolders": [visible_lib.to_string()]
        }),
        &json!({}),
    )
    .await
    .unwrap();
    let viewer_token = app.authenticate_token(&viewer_name, &viewer_name).await;

    let mut movie = empty_media_insert(format!("CachedPoster {suffix}"), "Movie", hidden_lib);
    movie.path = Some(format!("/media/img-cache-{suffix}.mkv"));
    let (id, entity, _) = items::insert_with_status(&pool, &movie).await.unwrap();
    upload_primary(&app, &admin_token, id, POSTER).await;
    let initial_row = primary_row(&pool, "Entity", entity).await;

    let endpoint = format!("/Items/{id}/Images/Primary");
    let variant_url = format!("{endpoint}?maxWidth=100");

    // 1. Admin warms the in-process image target cache + rendered variant cache.
    let first = app
        .get_auth(&variant_url, &admin_token)
        .send()
        .await
        .unwrap();
    let first_etag = variant_etag(&first, &initial_row.tag, REVALIDATE);

    // 2. Out-of-band DB tag change must NOT bypass the warm cache (proves local hit).
    sqlx::query("UPDATE images SET tag = 'out-of-band-tag' WHERE id = $1")
        .bind(initial_row.id)
        .execute(&pool)
        .await
        .unwrap();
    let warm_hit = app
        .get_auth(&variant_url, &admin_token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        variant_etag(&warm_hit, &initial_row.tag, REVALIDATE),
        first_etag
    );

    // 3. Even while the target is cached, restricted user without library access gets 404.
    let denied = app
        .get_auth(&variant_url, &viewer_token)
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status(), 404);

    // 4. Playstate update must NOT flush the catalog image target cache.
    let played = app
        .post_auth(&format!("/Users/{admin}/PlayedItems/{id}"), &admin_token)
        .send()
        .await
        .unwrap();
    assert_eq!(played.status(), 200);
    let still_warm = app
        .get_auth(&variant_url, &admin_token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        variant_etag(&still_warm, &initial_row.tag, REVALIDATE),
        first_etag
    );

    // 5. Uploading a replacement image immediately invalidates the cache.
    upload_primary(&app, &admin_token, id, RESTRICTED).await;
    let replaced_row = primary_row(&pool, "Entity", entity).await;
    assert_ne!(replaced_row.tag, initial_row.tag);
    let after_upload = app
        .get_auth(&variant_url, &admin_token)
        .send()
        .await
        .unwrap();
    let replaced_etag = variant_etag(&after_upload, &replaced_row.tag, REVALIDATE);
    assert_ne!(replaced_etag, first_etag);

    // 6. Removing the backing file on disk (without rendered cache hit via raw original)
    //    evicts the cached target and deletes the stale DB row (Emby returns 500 for a
    //    playable Movie's missing Primary image).
    tokio::fs::remove_file(&replaced_row.path).await.unwrap();
    let after_missing = app.get_auth(&endpoint, &admin_token).send().await.unwrap();
    assert_eq!(after_missing.status(), 500);
    assert!(
        images::get_owner_image(&pool, "Entity", entity, "Primary", 0)
            .await
            .unwrap()
            .is_none()
    );

    // 7. Re-upload then DELETE via API immediately invalidates the cache back to missing (500).
    upload_primary(&app, &admin_token, id, GENRE).await;
    let reuploaded_row = primary_row(&pool, "Entity", entity).await;
    let warm_before_delete = app
        .get_auth(&variant_url, &admin_token)
        .send()
        .await
        .unwrap();
    variant_etag(&warm_before_delete, &reuploaded_row.tag, REVALIDATE);
    let del_resp = app
        .delete_auth(&endpoint, &admin_token)
        .send()
        .await
        .unwrap();
    assert_eq!(del_resp.status(), 204);
    let after_delete = app
        .get_auth(&variant_url, &admin_token)
        .send()
        .await
        .unwrap();
    assert_eq!(after_delete.status(), 500);

    libraries::delete(&pool, hidden_lib).await.unwrap();
    libraries::delete(&pool, visible_lib).await.unwrap();
    users::delete(&pool, viewer).await.unwrap();
    users::delete(&pool, admin).await.unwrap();
}
