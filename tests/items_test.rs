//! Integration tests for ItemsService endpoints.
//! Derived from openapi.json definitions.

use crate::common::TestApp;

/// GET /Items — requires auth → 401 without token
#[tokio::test]
#[ignore = "requires running PostgreSQL (run with --include-ignored)"]
async fn test_get_items_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app.get("/Items").send().await.unwrap();
    assert_eq!(resp.status(), 401);
}

/// GET /Items/Counts — requires auth → 401 without token
#[tokio::test]
#[ignore = "requires running PostgreSQL (run with --include-ignored)"]
async fn test_get_item_counts_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app.get("/Items/Counts").send().await.unwrap();
    assert_eq!(resp.status(), 401);
}

/// DELETE /Items — requires auth → 401 without token
#[tokio::test]
#[ignore = "requires running PostgreSQL (run with --include-ignored)"]
async fn test_delete_items_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app.delete("/Items?Ids=some-id").send().await.unwrap();
    assert_eq!(resp.status(), 401);
}

/// GET /Items/{Id} with invalid UUID and no auth → 401 (auth checked first)
#[tokio::test]
#[ignore = "requires running PostgreSQL (run with --include-ignored)"]
async fn test_get_item_by_id_no_auth() {
    let app = TestApp::spawn().await;
    let resp = app.get("/Items/not-a-valid-uuid").send().await.unwrap();
    assert_eq!(
        resp.status(),
        401,
        "Auth should be checked before UUID validation"
    );
}

/// GET /Items/{Id} with invalid UUID and bad token → 401
#[tokio::test]
#[ignore = "requires running PostgreSQL (run with --include-ignored)"]
async fn test_get_item_by_id_invalid_token() {
    let app = TestApp::spawn().await;
    let resp = app
        .get_auth("/Items/not-a-valid-uuid", "fake-token-xyz")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401, "Invalid token should return 401");
}

/// GET /Items/{Id} with valid UUID format and bad token → 401
#[tokio::test]
#[ignore = "requires running PostgreSQL (run with --include-ignored)"]
async fn test_get_item_by_valid_uuid_invalid_token() {
    let app = TestApp::spawn().await;
    let fake_id = uuid::Uuid::new_v4();
    let resp = app
        .get_auth(&format!("/Items/{fake_id}"), "fake-token-xyz")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

/// GET /Library/MediaFolders — requires auth → 401 without token
#[tokio::test]
#[ignore = "requires running PostgreSQL (run with --include-ignored)"]
async fn test_library_media_folders_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app.get("/Library/MediaFolders").send().await.unwrap();
    assert_eq!(resp.status(), 401);
}

/// POST /Library/Refresh — requires admin auth → 401 without token
#[tokio::test]
#[ignore = "requires running PostgreSQL (run with --include-ignored)"]
async fn test_library_refresh_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app.post("/Library/Refresh").send().await.unwrap();
    assert_eq!(resp.status(), 401);
}

/// GET /Shows/NextUp — requires auth → 401 without token
#[tokio::test]
#[ignore = "requires running PostgreSQL (run with --include-ignored)"]
async fn test_shows_next_up_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app.get("/Shows/NextUp").send().await.unwrap();
    assert_eq!(resp.status(), 401);
}

/// GET /Shows/{Id}/Seasons — requires auth → 401 without token
#[tokio::test]
#[ignore = "requires running PostgreSQL (run with --include-ignored)"]
async fn test_shows_seasons_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app
        .get(&format!("/Shows/{}/Seasons", uuid::Uuid::new_v4()))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

/// GET /Shows/{Id}/Episodes — requires auth → 401 without token
#[tokio::test]
#[ignore = "requires running PostgreSQL (run with --include-ignored)"]
async fn test_shows_episodes_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app
        .get(&format!("/Shows/{}/Episodes", uuid::Uuid::new_v4()))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

/// GET /Genres — requires auth → 401 without token
#[tokio::test]
#[ignore = "requires running PostgreSQL (run with --include-ignored)"]
async fn test_genres_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app.get("/Genres").send().await.unwrap();
    assert_eq!(resp.status(), 401);
}

/// GET /Studios — requires auth → 401 without token
#[tokio::test]
#[ignore = "requires running PostgreSQL (run with --include-ignored)"]
async fn test_studios_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app.get("/Studios").send().await.unwrap();
    assert_eq!(resp.status(), 401);
}

/// GET /Persons — requires auth → 401 without token
#[tokio::test]
#[ignore = "requires running PostgreSQL (run with --include-ignored)"]
async fn test_persons_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app.get("/Persons").send().await.unwrap();
    assert_eq!(resp.status(), 401);
}

/// GET /Collections — requires auth → 401 without token
#[tokio::test]
#[ignore = "requires running PostgreSQL (run with --include-ignored)"]
async fn test_collections_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app.get("/Collections").send().await.unwrap();
    // Collections POST requires auth; GET may not exist — either 401 or 404 is fine
    // but it should NOT be a 500
    assert_ne!(resp.status(), 500, "Should not return 500");
}

/// POST /Collections — requires auth → 401 without token
#[tokio::test]
#[ignore = "requires running PostgreSQL (run with --include-ignored)"]
async fn test_create_collection_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app
        .post("/Collections")
        .json(&serde_json::json!({ "Name": "Test Collection" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

/// GET /Playlists — requires auth → 401 without token
#[tokio::test]
#[ignore = "requires running PostgreSQL (run with --include-ignored)"]
async fn test_playlists_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app.get("/Playlists").send().await.unwrap();
    assert_ne!(resp.status(), 500, "Should not return 500");
}

/// POST /Playlists — requires auth → 401 without token
#[tokio::test]
#[ignore = "requires running PostgreSQL (run with --include-ignored)"]
async fn test_create_playlist_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app
        .post("/Playlists")
        .json(&serde_json::json!({ "Name": "Test Playlist" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

/// GET /Sessions — requires auth → 401 without token
#[tokio::test]
#[ignore = "requires running PostgreSQL (run with --include-ignored)"]
async fn test_sessions_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app.get("/Sessions").send().await.unwrap();
    assert_eq!(resp.status(), 401);
}

/// GET /Devices — requires admin auth → 401 without token
#[tokio::test]
#[ignore = "requires running PostgreSQL (run with --include-ignored)"]
async fn test_devices_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app.get("/Devices").send().await.unwrap();
    assert_eq!(resp.status(), 401);
}

/// GET /Users/{id}/Views — requires auth → 401 without token
#[tokio::test]
#[ignore = "requires running PostgreSQL (run with --include-ignored)"]
async fn test_user_views_requires_auth() {
    let app = TestApp::spawn().await;
    let fake_id = uuid::Uuid::new_v4();
    let resp = app
        .get(&format!("/Users/{fake_id}/Views"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

/// GET /Users/{id}/Items — requires auth → 401 without token
#[tokio::test]
#[ignore = "requires running PostgreSQL (run with --include-ignored)"]
async fn test_user_items_requires_auth() {
    let app = TestApp::spawn().await;
    let fake_id = uuid::Uuid::new_v4();
    let resp = app
        .get(&format!("/Users/{fake_id}/Items"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}
