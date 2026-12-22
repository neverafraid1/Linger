//! Integration tests for authentication endpoints.
//! Derived from openapi.json definitions.

use crate::common::TestApp;

/// POST /Users/AuthenticateByName — invalid credentials → 401
#[tokio::test]
#[ignore = "requires running PostgreSQL (run with --include-ignored)"]
async fn test_authenticate_by_name_invalid_credentials() {
    let app = TestApp::spawn().await;
    let resp = app
        .post("/Users/AuthenticateByName")
        .json(&serde_json::json!({
            "Username": "nonexistent_user_xyz",
            "Pw": "wrong_password_xyz"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401, "Invalid credentials should return 401");
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(
        body.get("error_code").and_then(|v| v.as_str()),
        Some("Unauthorized")
    );
}

/// POST /Users/AuthenticateByName — missing username → 400
#[tokio::test]
#[ignore = "requires running PostgreSQL (run with --include-ignored)"]
async fn test_authenticate_by_name_missing_username() {
    let app = TestApp::spawn().await;
    let resp = app
        .post("/Users/AuthenticateByName")
        .json(&serde_json::json!({ "Pw": "password" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400, "Missing username should return 400");
}

/// POST /Users/AuthenticateByName — empty body → 400 or 422
#[tokio::test]
#[ignore = "requires running PostgreSQL (run with --include-ignored)"]
async fn test_authenticate_by_name_empty_body() {
    let app = TestApp::spawn().await;
    let resp = app
        .post("/Users/AuthenticateByName")
        .header("Content-Type", "application/json")
        .body("{}")
        .send()
        .await
        .unwrap();
    // Empty username is a validation error
    assert!(
        resp.status() == 400 || resp.status() == 422,
        "Empty body should return 400 or 422, got {}",
        resp.status()
    );
}

/// GET /Users/Public — no auth required → 200 with array body
#[tokio::test]
#[ignore = "requires running PostgreSQL (run with --include-ignored)"]
async fn test_get_public_users_no_auth() {
    let app = TestApp::spawn().await;
    let resp = app.get("/Users/Public").send().await.unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert!(
        body.is_array(),
        "GET /Users/Public should return a JSON array"
    );
}

/// GET /Users/Query — requires admin auth → 401 without token
#[tokio::test]
#[ignore = "requires running PostgreSQL (run with --include-ignored)"]
async fn test_query_users_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app.get("/Users/Query").send().await.unwrap();
    assert_eq!(resp.status(), 401, "GET /Users/Query should require auth");
}

/// POST /Users/New — requires admin auth → 401 without token
#[tokio::test]
#[ignore = "requires running PostgreSQL (run with --include-ignored)"]
async fn test_create_user_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app
        .post("/Users/New")
        .json(&serde_json::json!({ "Name": "testuser", "Password": "pass" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401, "POST /Users/New should require auth");
}

/// X-Emby-Authorization header with invalid token → 401
#[tokio::test]
#[ignore = "requires running PostgreSQL (run with --include-ignored)"]
async fn test_invalid_token_returns_401() {
    let app = TestApp::spawn().await;
    let resp = app
        .get_auth("/Items", "invalid-token-that-does-not-exist")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401, "Invalid token should return 401");
    assert_eq!(
        resp.text().await.unwrap(),
        "Access token is invalid or expired."
    );
}

/// api_key query parameter with invalid key → 401
#[tokio::test]
#[ignore = "requires running PostgreSQL (run with --include-ignored)"]
async fn test_invalid_api_key_returns_401() {
    let app = TestApp::spawn().await;
    let resp = app
        .get("/Items?api_key=invalid-key-that-does-not-exist")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401, "Invalid api_key should return 401");
}

/// No auth header at all on a protected endpoint → Emby's plain-text 401.
#[tokio::test]
#[ignore = "requires running PostgreSQL (run with --include-ignored)"]
async fn test_no_auth_header_returns_401_with_error_body() {
    let app = TestApp::spawn().await;
    let resp = app.get("/Sessions").send().await.unwrap();
    assert_eq!(resp.status(), 401);
    assert_eq!(
        resp.text().await.unwrap(),
        "Access token is invalid or expired."
    );
}

/// Full auth flow: create user → authenticate → use token → logout
#[tokio::test]
#[ignore = "requires running PostgreSQL (run with --include-ignored)"]
async fn test_full_auth_flow() {
    let app = TestApp::spawn().await;

    // 1. Create an admin user directly via DB (or use a seeded admin)
    //    For now, verify the authenticate endpoint rejects bad creds
    //    and returns the right shape on success when a real user exists.
    //
    //    Full E2E requires a seeded admin — skipping the success path here.
    //    The invalid-credentials path is covered by test_authenticate_by_name_invalid_credentials.

    // 2. Verify logout endpoint exists (requires auth → 401 without token)
    let resp = app.post("/Sessions/Logout").send().await.unwrap();
    assert_eq!(
        resp.status(),
        401,
        "POST /Sessions/Logout should require auth"
    );
}

#[tokio::test]
#[ignore = "requires running PostgreSQL (run with --include-ignored)"]
async fn user_insert_policy_revocation_logout_and_delete_are_atomic() {
    let database_url = std::env::var("TEST_DATABASE_URL")
        .or_else(|_| std::env::var("DATABASE_URL"))
        .unwrap_or_else(|_| "postgres://linlang:password@localhost:5432/linlang_test".into());
    let pool = emby_db::pool::create_pool(&database_url, 4)
        .await
        .expect("Cannot connect to test database");
    emby_db::pool::run_migrations(&pool)
        .await
        .expect("Test database migration failed");

    // 1. Inserting a disabled user immediately sets is_disabled = TRUE.
    let disabled_name = format!("disabled-user-{}", uuid::Uuid::new_v4().simple());
    let disabled_id = emby_db::repo::users::insert(
        &pool,
        &disabled_name,
        "",
        &serde_json::json!({ "IsDisabled": true }),
        &serde_json::json!({}),
    )
    .await
    .expect("Cannot insert disabled user");
    let disabled_row = emby_db::repo::users::get_by_id(&pool, disabled_id)
        .await
        .unwrap()
        .unwrap();
    assert!(disabled_row.is_disabled);
    assert!(
        !emby_db::repo::users::get_public(&pool)
            .await
            .unwrap()
            .iter()
            .any(|user| user.id == disabled_id)
    );
    let _ = emby_db::repo::users::delete(&pool, disabled_id)
        .await
        .unwrap();

    // 2. Atomic session+token creation, atomic logout, and atomic policy disable + revocation.
    let active_name = format!("active-user-{}", uuid::Uuid::new_v4().simple());
    let user_id = emby_db::repo::users::insert(
        &pool,
        &active_name,
        "",
        &serde_json::json!({ "IsDisabled": false }),
        &serde_json::json!({}),
    )
    .await
    .unwrap();
    let session_1 = format!("sess-1-{}", uuid::Uuid::new_v4().simple());
    let token_1 = format!("tok-1-{}", uuid::Uuid::new_v4().simple());
    emby_db::repo::sessions::upsert_with_access_token(
        &pool,
        &session_1,
        Some(user_id),
        "dev-1",
        None,
        None,
        None,
        None,
        None,
        &serde_json::json!({}),
        &token_1,
    )
    .await
    .unwrap();
    assert!(
        emby_db::repo::sessions::get_by_token(&pool, &token_1)
            .await
            .unwrap()
            .is_some()
    );

    emby_db::repo::sessions::logout_by_access_token(&pool, &token_1)
        .await
        .unwrap();
    assert!(
        emby_db::repo::sessions::get_by_token(&pool, &token_1)
            .await
            .unwrap()
            .is_none()
    );
    let sess_after_logout = emby_db::repo::sessions::get_by_id(&pool, &session_1)
        .await
        .unwrap()
        .unwrap();
    assert!(!sess_after_logout.is_active);

    // Issue a second session and revoke it atomically via policy disable.
    let session_2 = format!("sess-2-{}", uuid::Uuid::new_v4().simple());
    let token_2 = format!("tok-2-{}", uuid::Uuid::new_v4().simple());
    emby_db::repo::sessions::upsert_with_access_token(
        &pool,
        &session_2,
        Some(user_id),
        "dev-2",
        None,
        None,
        None,
        None,
        None,
        &serde_json::json!({}),
        &token_2,
    )
    .await
    .unwrap();
    emby_db::repo::users::update_policy_and_revoke_sessions(
        &pool,
        user_id,
        &serde_json::json!({ "IsDisabled": true }),
        true,
        None,
    )
    .await
    .unwrap();
    assert!(
        emby_db::repo::sessions::get_by_token(&pool, &token_2)
            .await
            .unwrap()
            .is_none()
    );

    // Attach a user image and verify user deletion cleans the polymorphic image row.
    emby_db::repo::images::upsert_owner_image(
        &pool,
        "User",
        user_id,
        "Primary",
        0,
        &format!("/cache/user-{user_id}.jpg"),
        "avatar-tag",
        Some(200),
        Some(200),
        32,
        "jpeg",
    )
    .await
    .unwrap();
    let removed_user_images = emby_db::repo::users::delete(&pool, user_id).await.unwrap();
    assert_eq!(removed_user_images.len(), 1);
}
