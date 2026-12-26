//! Integration tests for authentication endpoints.
//! Derived from openapi.json definitions.

use crate::common::{TestApp, test_database_url, test_pool};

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
    let pool = test_pool().await;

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
    let _ = emby_db::repo::users::update_policy_and_revoke_sessions_guarded(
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

    // Attach a user image and verify user deletion cleans the user_images row.
    emby_db::repo::images::upsert_user_image(
        &pool,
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

fn replace_database_name_in_url(url: &str, db_name: &str) -> String {
    let (without_query, query) = match url.split_once('?') {
        Some((base, q)) => (base, Some(q)),
        None => (url, None),
    };
    let slash_pos = without_query
        .rfind('/')
        .expect("database URL must contain a path slash");
    let prefix = &without_query[..=slash_pos];
    match query {
        Some(q) => format!("{prefix}{db_name}?{q}"),
        None => format!("{prefix}{db_name}"),
    }
}

/// Regression test covering:
/// 1. `POST /Users/{id}/Policy` omitting `IsDisabled` on a previously disabled
///    user must synchronize `users.is_disabled` to `false` (no split-brain).
/// 2. Legacy `POST /Users/{id}/Authenticate` must be reachable without an
///    existing access token.
/// 3. Login rejected for a disallowed device must NOT mutate `users.policy` in
///    DB prior to rejection.
/// 4. User-bound API keys must honor `EnableAllDevices` / `EnabledDevices`, and
///    cached API keys must still reject requests arriving from a disabled device.
#[tokio::test]
#[ignore = "requires running PostgreSQL (run with --include-ignored)"]
async fn test_auth_policy_disabled_sync_public_user_id_login_and_device_rejection() {
    let app = TestApp::spawn().await;
    let pool = test_pool().await;

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let admin_name = format!("auth-adm-{suffix}");
    let alice_name = format!("auth-alice-{suffix}");
    let bob_name = format!("auth-bob-{suffix}");

    let admin_id = emby_db::repo::users::insert(
        &pool,
        &admin_name,
        "",
        &serde_json::json!({ "IsAdministrator": true, "EnableAllFolders": true }),
        &serde_json::json!({}),
    )
    .await
    .unwrap();
    let alice_id = emby_db::repo::users::insert(
        &pool,
        &alice_name,
        "",
        &serde_json::json!({ "IsAdministrator": false, "IsDisabled": false, "EnableAllFolders": true }),
        &serde_json::json!({}),
    )
    .await
    .unwrap();
    let bob_allowed_dev = format!("bob-allowed-{suffix}");
    let bob_denied_dev = format!("bob-denied-{suffix}");
    let bob_banned_dev = format!("bob-banned-{suffix}");
    let bob_id = emby_db::repo::users::insert(
        &pool,
        &bob_name,
        "",
        &serde_json::json!({
            "IsAdministrator": false,
            "IsDisabled": false,
            "EnableAllDevices": false,
            "EnabledDevices": [bob_allowed_dev]
        }),
        &serde_json::json!({}),
    )
    .await
    .unwrap();

    // Authenticate admin
    let admin_login: serde_json::Value = app
        .post("/Users/AuthenticateByName")
        .header(
            "X-Emby-Authorization",
            format!(r#"MediaBrowser Client="Test", Device="Test", DeviceId="adm-{suffix}", Version="1.0""#),
        )
        .json(&serde_json::json!({ "Username": admin_name, "Pw": "" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let admin_token = admin_login["AccessToken"].as_str().unwrap().to_string();

    // 1. Disable Alice via Policy, then re-enable via partial policy omitting IsDisabled.
    let resp = app
        .post(&format!("/Users/{alice_id}/Policy"))
        .header("X-Emby-Token", &admin_token)
        .json(&serde_json::json!({
            "IsAdministrator": false,
            "IsDisabled": true,
            "EnableAllFolders": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 204);

    let disabled_login = app
        .post("/Users/AuthenticateByName")
        .json(&serde_json::json!({ "Username": alice_name, "Pw": "" }))
        .send()
        .await
        .unwrap();
    assert_eq!(disabled_login.status(), 403);

    // Partial policy update omits IsDisabled (default false in effective_user_policy).
    let reenable_resp = app
        .post(&format!("/Users/{alice_id}/Policy"))
        .header("X-Emby-Token", &admin_token)
        .json(&serde_json::json!({
            "IsAdministrator": false,
            "EnableAllFolders": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(reenable_resp.status(), 204);

    let alice_row = emby_db::repo::users::get_by_id(&pool, alice_id)
        .await
        .unwrap()
        .unwrap();
    assert!(
        !alice_row.is_disabled,
        "users.is_disabled must sync to false when policy omits IsDisabled"
    );
    let public_users: serde_json::Value = app
        .get("/Users/Public")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        public_users
            .as_array()
            .unwrap()
            .iter()
            .any(|u| u["Name"].as_str() == Some(alice_name.as_str())),
        "Re-enabled user must reappear in GET /Users/Public"
    );

    // 2. Unauthenticated POST /Users/{id}/Authenticate must succeed with valid credentials.
    let id_login_resp = app
        .post(&format!("/Users/{}/Authenticate", alice_id.simple()))
        .header(
            "X-Emby-Authorization",
            format!(r#"MediaBrowser Client="LegacyClient", Device="TV", DeviceId="alice-id-dev-{suffix}", Version="1.0""#),
        )
        .json(&serde_json::json!({ "Pw": "" }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        id_login_resp.status(),
        200,
        "Unauthenticated POST /Users/{{id}}/Authenticate must be public and succeed"
    );
    let id_login_body: serde_json::Value = id_login_resp.json().await.unwrap();
    assert!(
        id_login_body["AccessToken"]
            .as_str()
            .is_some_and(|t| !t.is_empty()),
        "POST /Users/{{id}}/Authenticate must issue an AccessToken"
    );

    // Wrong password on POST /Users/{id}/Authenticate returns 401.
    let bad_pw_resp = app
        .post(&format!("/Users/{}/Authenticate", alice_id.simple()))
        .json(&serde_json::json!({ "Pw": "wrong-password" }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_pw_resp.status(), 401);

    // 3. Login denied by user device policy must NOT mutate users.policy in PostgreSQL.
    let denied_login = app
        .post("/Users/AuthenticateByName")
        .header(
            "X-Emby-Authorization",
            format!(r#"MediaBrowser Client="Test", Device="Test", DeviceId="{bob_denied_dev}", Version="1.0""#),
        )
        .json(&serde_json::json!({ "Username": bob_name, "Pw": "" }))
        .send()
        .await
        .unwrap();
    assert_eq!(denied_login.status(), 403);
    let bob_row_after_denied = emby_db::repo::users::get_by_id(&pool, bob_id)
        .await
        .unwrap()
        .unwrap();
    assert!(
        bob_row_after_denied
            .policy
            .get("AuthenticationProviderId")
            .is_none(),
        "Rejected device login must not mutate users.policy before authorization succeeds"
    );

    // 4. User-bound API key must enforce user_policy_allows_device, and cached API keys
    //    must still enforce global device disablement on subsequent requests from banned devices.
    let bob_api_key = format!("bob-key-{suffix}");
    sqlx::query(
        "INSERT INTO api_keys (key, name, user_id, app_version, ip_address) VALUES ($1, $2, $3, '1.0', '')",
    )
    .bind(&bob_api_key)
    .bind("BobScopedApp")
    .bind(bob_id)
    .execute(&pool)
    .await
    .unwrap();

    let denied_key_resp = app
        .get(&format!("/Users/{}", bob_id.simple()))
        .header("X-Emby-Token", &bob_api_key)
        .header("X-Emby-Device-Id", &bob_denied_dev)
        .send()
        .await
        .unwrap();
    assert!(
        denied_key_resp.status() == 401 || denied_key_resp.status() == 403,
        "User-bound API key from disallowed device must be rejected, got {}",
        denied_key_resp.status()
    );

    let allowed_key_resp = app
        .get(&format!("/Users/{}", bob_id.simple()))
        .header("X-Emby-Token", &bob_api_key)
        .header("X-Emby-Device-Id", &bob_allowed_dev)
        .send()
        .await
        .unwrap();
    assert_eq!(
        allowed_key_resp.status(),
        200,
        "User-bound API key from allowed device must succeed"
    );

    // Mark bob_banned_dev disabled in devices table; even though bob_api_key is now cached,
    // a request presenting bob_banned_dev MUST be rejected with 403.
    sqlx::query(
        "INSERT INTO devices (id, name, is_disabled) VALUES ($1, 'Banned Device', TRUE) \
         ON CONFLICT (id) DO UPDATE SET is_disabled = TRUE",
    )
    .bind(&bob_banned_dev)
    .execute(&pool)
    .await
    .unwrap();

    let banned_key_resp = app
        .get(&format!("/Users/{}", bob_id.simple()))
        .header("X-Emby-Token", &bob_api_key)
        .header("X-Emby-Device-Id", &bob_banned_dev)
        .send()
        .await
        .unwrap();
    assert_eq!(
        banned_key_resp.status(),
        403,
        "Cached API key must still block requests arriving from a disabled device"
    );

    // Cleanup
    let _ = sqlx::query("DELETE FROM api_keys WHERE key = $1")
        .bind(&bob_api_key)
        .execute(&pool)
        .await;
    let _ = sqlx::query("DELETE FROM devices WHERE id = ANY($1)")
        .bind(&[
            bob_banned_dev,
            bob_allowed_dev,
            format!("adm-{suffix}"),
            format!("alice-id-dev-{suffix}"),
        ])
        .execute(&pool)
        .await;
    let _ = emby_db::repo::users::delete(&pool, bob_id).await;
    let _ = emby_db::repo::users::delete(&pool, alice_id).await;
    let _ = emby_db::repo::users::delete(&pool, admin_id).await;
}

/// Regression test on a fresh isolated database covering:
/// - `/Setup/Status` and `/Setup/InitialAdmin` first-run lifecycle
/// - Refusing self-deletion (`DELETE /Users/{self}`)
/// - Refusing deletion, demotion, or disabling of the last remaining active
///   administrator (both via user session and unbound admin API key)
/// - Allowing deletion/demotion/disabling once a second active administrator exists
#[tokio::test]
#[ignore = "requires running PostgreSQL (run with --include-ignored)"]
async fn test_last_active_administrator_cannot_be_deleted_demoted_or_disabled() {
    let base_db_url = test_database_url();
    let admin_db_url = replace_database_name_in_url(&base_db_url, "postgres");
    let isolated_db_name = format!(
        "linlang_admin_guard_test_{}",
        &uuid::Uuid::new_v4().simple().to_string()[..12]
    );
    let isolated_db_url = replace_database_name_in_url(&base_db_url, &isolated_db_name);

    let maintenance_pool = emby_db::pool::create_pool(&admin_db_url, 2)
        .await
        .expect("Cannot connect to postgres maintenance database");
    sqlx::query(sqlx::AssertSqlSafe(format!(
        r#"CREATE DATABASE "{isolated_db_name}""#
    )))
    .execute(&maintenance_pool)
    .await
    .expect("Cannot create isolated test database");

    let test_result = tokio::spawn({
        let isolated_db_url = isolated_db_url.clone();
        async move {
            let app = TestApp::spawn_with_database_url(isolated_db_url.clone()).await;
            let pool = emby_db::pool::create_pool(&isolated_db_url, 4)
                .await
                .unwrap();

            // 1. First-run setup creates the sole initial administrator.
            let status_before: serde_json::Value = app
                .get("/Setup/Status")
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            assert_eq!(status_before["NeedsInitialAdmin"], true);

            let setup_resp = app
                .post("/Setup/InitialAdmin")
                .json(&serde_json::json!({
                    "Username": "sole_admin",
                    "Password": "StrongPassword123!"
                }))
                .send()
                .await
                .unwrap();
            assert_eq!(setup_resp.status(), 204);

            let duplicate_setup = app
                .post("/Setup/InitialAdmin")
                .json(&serde_json::json!({
                    "Username": "another_admin",
                    "Password": "StrongPassword123!"
                }))
                .send()
                .await
                .unwrap();
            assert_eq!(duplicate_setup.status(), 409);

            // Authenticate sole_admin
            let login: serde_json::Value = app
                .post("/Users/AuthenticateByName")
                .header(
                    "X-Emby-Authorization",
                    r#"MediaBrowser Client="Test", Device="Test", DeviceId="sole-admin-dev", Version="1.0""#,
                )
                .json(&serde_json::json!({
                    "Username": "sole_admin",
                    "Pw": "StrongPassword123!"
                }))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            let admin_token = login["AccessToken"].as_str().unwrap().to_string();
            let admin_id = login["User"]["Id"].as_str().unwrap().to_string();

            // Create a non-admin member and an unbound admin API key
            let member: serde_json::Value = app
                .post("/Users/New")
                .header("X-Emby-Token", &admin_token)
                .json(&serde_json::json!({ "Name": "member" }))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            let member_id = member["Id"].as_str().unwrap().to_string();

            assert_eq!(
                app.post("/Auth/Keys?app=AdminGuard")
                    .header("X-Emby-Token", &admin_token)
                    .send()
                    .await
                    .unwrap()
                    .status(),
                204
            );
            let keys: serde_json::Value = app
                .get("/Auth/Keys")
                .header("X-Emby-Token", &admin_token)
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            let api_key = keys["Items"][0]["AccessToken"]
                .as_str()
                .unwrap()
                .to_string();

            // 2. Sole active admin cannot be deleted (by self or via unbound API key),
            //    demoted, or disabled.
            let del_self = app
                .delete(&format!("/Users/{admin_id}"))
                .header("X-Emby-Token", &admin_token)
                .send()
                .await
                .unwrap();
            assert_eq!(
                del_self.status(),
                400,
                "Admin must not be able to delete themselves / last active admin"
            );

            let del_via_key = app
                .post(&format!("/Users/{admin_id}/Delete"))
                .header("X-Emby-Token", &api_key)
                .send()
                .await
                .unwrap();
            assert_eq!(
                del_via_key.status(),
                400,
                "Even an unbound API key must not delete the last active admin"
            );

            let demote_sole = app
                .post(&format!("/Users/{admin_id}/Policy"))
                .header("X-Emby-Token", &api_key)
                .json(&serde_json::json!({
                    "IsAdministrator": false,
                    "IsDisabled": false
                }))
                .send()
                .await
                .unwrap();
            assert_eq!(
                demote_sole.status(),
                400,
                "Must not demote the last active administrator"
            );

            let disable_sole = app
                .post(&format!("/Users/{admin_id}/Policy"))
                .header("X-Emby-Token", &api_key)
                .json(&serde_json::json!({
                    "IsAdministrator": true,
                    "IsDisabled": true
                }))
                .send()
                .await
                .unwrap();
            assert_eq!(
                disable_sole.status(),
                400,
                "Must not disable the last active administrator"
            );

            // 3. Promote member to a second active admin.
            let promote_member = app
                .post(&format!("/Users/{member_id}/Policy"))
                .header("X-Emby-Token", &admin_token)
                .json(&serde_json::json!({
                    "IsAdministrator": true,
                    "IsDisabled": false
                }))
                .send()
                .await
                .unwrap();
            assert_eq!(promote_member.status(), 204);

            // sole_admin STILL cannot delete themselves even with a second admin present.
            let del_self_with_two = app
                .delete(&format!("/Users/{admin_id}"))
                .header("X-Emby-Token", &admin_token)
                .send()
                .await
                .unwrap();
            assert_eq!(
                del_self_with_two.status(),
                400,
                "Admin must not delete their own active account"
            );

            // With member active as admin, unbound API key CAN demote sole_admin.
            let demote_first = app
                .post(&format!("/Users/{admin_id}/Policy"))
                .header("X-Emby-Token", &api_key)
                .json(&serde_json::json!({
                    "IsAdministrator": false,
                    "IsDisabled": false
                }))
                .send()
                .await
                .unwrap();
            assert_eq!(demote_first.status(), 204);

            // Now member is the sole active admin -> disabling member MUST fail with 400.
            let disable_new_sole = app
                .post(&format!("/Users/{member_id}/Policy"))
                .header("X-Emby-Token", &api_key)
                .json(&serde_json::json!({
                    "IsAdministrator": true,
                    "IsDisabled": true
                }))
                .send()
                .await
                .unwrap();
            assert_eq!(
                disable_new_sole.status(),
                400,
                "Must not disable the remaining sole active administrator"
            );

            // Deleting the now-demoted non-admin user via API key MUST succeed.
            let del_demoted = app
                .delete(&format!("/Users/{admin_id}"))
                .header("X-Emby-Token", &api_key)
                .send()
                .await
                .unwrap();
            assert_eq!(del_demoted.status(), 204);

            pool.close().await;
            drop(app);
        }
    })
    .await;

    let _ = sqlx::query(sqlx::AssertSqlSafe(format!(
        r#"DROP DATABASE IF EXISTS "{isolated_db_name}" WITH (FORCE)"#
    )))
    .execute(&maintenance_pool)
    .await;
    maintenance_pool.close().await;

    if let Err(err) = test_result {
        std::panic::resume_unwind(err.into_panic());
    }
}

#[tokio::test]
#[ignore = "requires running PostgreSQL (run with --include-ignored)"]
async fn login_rate_limiting_exempts_lan_ignores_spoofed_proxy_headers_and_locks_public_ip() {
    let app = TestApp::spawn().await;
    let pool = test_pool().await;
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let (_, admin_token, _) = app
        .create_and_login_user(&pool, &format!("rl-admin-{suffix}"), true)
        .await;
    let victim = format!("rl-victim-{suffix}");
    let victim_id = emby_db::repo::users::insert(
        &pool,
        &victim,
        &emby_app::user_helpers::password_hash_for("CorrectPass!1").unwrap(),
        &emby_app::user_helpers::default_user_policy(),
        &emby_app::user_helpers::default_user_configuration(),
    )
    .await
    .unwrap();

    // Ensure direct mode (IsBehindProxy = false): spoofed X-Forwarded-For must be ignored.
    assert_eq!(
        app.post_auth("/System/Configuration", &admin_token)
            .json(&serde_json::json!({ "IsBehindProxy": false }))
            .send()
            .await
            .unwrap()
            .status(),
        204
    );
    for _ in 0..6 {
        let resp = app
            .post("/Users/AuthenticateByName")
            .header("X-Forwarded-For", "203.0.113.77")
            .json(&serde_json::json!({ "Username": victim, "Pw": "wrong" }))
            .send()
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            401,
            "Spoofed X-Forwarded-For must not trigger public rate limit when IsBehindProxy is false"
        );
    }

    // Enable proxy mode: LAN forwarded IP remains exempt, public forwarded IP locks out after 5 failures.
    assert_eq!(
        app.post_auth("/System/Configuration", &admin_token)
            .json(&serde_json::json!({ "IsBehindProxy": true }))
            .send()
            .await
            .unwrap()
            .status(),
        204
    );
    for _ in 0..6 {
        let resp = app
            .post("/Users/AuthenticateByName")
            .header("X-Forwarded-For", "192.168.50.10")
            .json(&serde_json::json!({ "Username": victim, "Pw": "wrong" }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 401, "LAN clients must remain exempt");
    }

    let attacker_ip = "203.0.113.99";
    for _ in 0..5 {
        let resp = app
            .post("/Users/AuthenticateByName")
            .header("X-Forwarded-For", attacker_ip)
            .json(&serde_json::json!({ "Username": victim, "Pw": "wrong" }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 401);
    }
    let blocked = app
        .post("/Users/AuthenticateByName")
        .header("X-Forwarded-For", attacker_ip)
        .json(&serde_json::json!({ "Username": victim, "Pw": "CorrectPass!1" }))
        .send()
        .await
        .unwrap();
    assert_eq!(blocked.status(), 429);
    assert!(blocked.headers().contains_key("retry-after"));

    // Alternating to `/Users/{id}/Authenticate` or spoofing a leftmost loopback IP
    // in X-Forwarded-For (as appended by Nginx) must NOT bypass the lockout.
    let blocked_by_id = app
        .post(&format!("/Users/{}/Authenticate", victim_id.simple()))
        .header("X-Forwarded-For", attacker_ip)
        .json(&serde_json::json!({ "Pw": "CorrectPass!1" }))
        .send()
        .await
        .unwrap();
    assert_eq!(blocked_by_id.status(), 429);

    let blocked_spoofed_xff = app
        .post("/Users/AuthenticateByName")
        .header("X-Forwarded-For", format!("127.0.0.1, {attacker_ip}"))
        .json(&serde_json::json!({ "Username": victim, "Pw": "CorrectPass!1" }))
        .send()
        .await
        .unwrap();
    assert_eq!(blocked_spoofed_xff.status(), 429);

    // A different public IP can still authenticate legitimately and records its IP.
    let legit = app
        .post("/Users/AuthenticateByName")
        .header("X-Forwarded-For", "198.51.100.21")
        .json(&serde_json::json!({ "Username": victim, "Pw": "CorrectPass!1" }))
        .send()
        .await
        .unwrap();
    assert_eq!(legit.status(), 200);
    let legit_body: serde_json::Value = legit.json().await.unwrap();
    assert_eq!(legit_body["SessionInfo"]["RemoteEndPoint"], "198.51.100.21");

    // Restore IsBehindProxy = false for sibling tests sharing the pool.
    assert_eq!(
        app.post_auth("/System/Configuration", &admin_token)
            .json(&serde_json::json!({ "IsBehindProxy": false }))
            .send()
            .await
            .unwrap()
            .status(),
        204
    );
    let _ = emby_db::repo::users::delete(&pool, victim_id).await;
}

#[tokio::test]
#[ignore = "requires running PostgreSQL (run with --include-ignored)"]
async fn linlang_atomic_user_creation_and_private_collection_cascade_on_user_delete() {
    let app = TestApp::spawn().await;
    let pool = test_pool().await;
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let (_, admin_token, _) = app
        .create_and_login_user(&pool, &format!("atomic-admin-{suffix}"), true)
        .await;

    let unique_name = format!("atomic_user_{suffix}");
    let created = app
        .post_auth("/Linlang/Users", &admin_token)
        .json(&serde_json::json!({
            "Name": unique_name,
            "Password": "AtomicUserPass!9"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 200);
    let created_json: serde_json::Value = created.json().await.unwrap();
    let user_id_str = created_json["Id"].as_str().unwrap().to_string();
    let user_uuid = uuid::Uuid::parse_str(&user_id_str).unwrap();
    assert_eq!(
        created_json["Policy"]["EnableContentDownloading"],
        serde_json::json!(false),
        "new users created via /Linlang/Users must default EnableContentDownloading to false"
    );

    // Empty password login must be rejected immediately (zero empty-password window).
    let empty_pw_login = app
        .post("/Users/AuthenticateByName")
        .json(&serde_json::json!({ "Username": unique_name, "Pw": "" }))
        .send()
        .await
        .unwrap();
    assert_eq!(empty_pw_login.status(), 401);

    // Configured password succeeds immediately.
    let login = app
        .post("/Users/AuthenticateByName")
        .json(&serde_json::json!({ "Username": unique_name, "Pw": "AtomicUserPass!9" }))
        .send()
        .await
        .unwrap();
    assert_eq!(login.status(), 200);
    let user_token = login.json::<serde_json::Value>().await.unwrap()["AccessToken"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(!user_token.is_empty());

    // User owns a private collection with a polymorphic Collection image row;
    // deleting the user must CASCADE delete the private collection AND clean up
    // its polymorphic `images` row, never turning user_id NULL (public collection).
    let col_id =
        emby_db::repo::collections::insert(&pool, "PrivateSecretBoxSet", Some(user_uuid), false)
            .await
            .unwrap();
    emby_db::repo::images::upsert_owner_image(
        &pool,
        "Collection",
        col_id,
        "Primary",
        Some(0),
        "/tmp/nonexistent-private-collection-cover.jpg",
        "privtag123",
        Some(600),
        Some(900),
        1234,
        "jpg",
    )
    .await
    .unwrap();

    let del_resp = app
        .delete_auth(&format!("/Users/{user_id_str}"), &admin_token)
        .send()
        .await
        .unwrap();
    assert_eq!(del_resp.status(), 204);

    let remaining = emby_db::repo::collections::get_by_id(&pool, col_id)
        .await
        .unwrap();
    assert!(
        remaining.is_none(),
        "deleting user {user_uuid} must cascade-delete private collection {col_id} instead of making it public"
    );
    let remaining_img = emby_db::repo::images::get_owner_image_path_and_tag(
        &pool,
        "Collection",
        col_id,
        "Primary",
        0,
    )
    .await
    .unwrap();
    assert!(
        remaining_img.is_none(),
        "deleting user {user_uuid} must also delete polymorphic Collection image rows"
    );
}
