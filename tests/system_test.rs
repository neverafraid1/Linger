//! Integration tests for SystemService endpoints.
//! Derived from openapi.json definitions.

use crate::common::TestApp;

/// GET /System/Info/Public — no auth required → 200 with version fields
#[tokio::test]
#[ignore = "requires running PostgreSQL (run with --include-ignored)"]
async fn test_system_info_public_no_auth() {
    let app = TestApp::spawn().await;
    let resp = app.get("/System/Info/Public").send().await.unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert!(
        body.get("Version").is_some(),
        "Response should have Version field"
    );
    assert!(
        body.get("ServerName").is_some(),
        "Response should have ServerName field"
    );
}

/// GET /System/Info — requires auth → 401 without token
#[tokio::test]
#[ignore = "requires running PostgreSQL (run with --include-ignored)"]
async fn test_system_info_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app.get("/System/Info").send().await.unwrap();
    assert_eq!(resp.status(), 401, "Should return 401 without auth");
}

/// GET /System/Configuration — requires admin auth → 401 without token
#[tokio::test]
#[ignore = "requires running PostgreSQL (run with --include-ignored)"]
async fn test_system_configuration_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app.get("/System/Configuration").send().await.unwrap();
    assert_eq!(resp.status(), 401);
}

/// GET /ScheduledTasks — requires auth → 401 without token
#[tokio::test]
#[ignore = "requires running PostgreSQL (run with --include-ignored)"]
async fn test_scheduled_tasks_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app.get("/ScheduledTasks").send().await.unwrap();
    assert_eq!(resp.status(), 401);
}

/// Unknown endpoints preserve Emby's plain-text file-not-found response.
#[tokio::test]
#[ignore = "requires running PostgreSQL (run with --include-ignored)"]
async fn test_unknown_endpoint_returns_404() {
    let app = TestApp::spawn().await;
    let resp = app
        .get("/NonExistentEndpoint/Foo/Bar")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404);
    assert_eq!(
        resp.headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok()),
        Some("text/plain")
    );
    let body = resp.text().await.unwrap();
    assert_eq!(body, "找不到文件 “/NonExistentEndpoint/Foo/Bar” 。");
}

/// POST /System/Restart — requires admin auth → 401 without token
#[tokio::test]
#[ignore = "requires running PostgreSQL (run with --include-ignored)"]
async fn test_system_restart_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app.post("/System/Restart").send().await.unwrap();
    assert_eq!(resp.status(), 401);
}

/// GET /System/ActivityLog/Entries — requires admin auth → 401 without token
#[tokio::test]
#[ignore = "requires running PostgreSQL (run with --include-ignored)"]
async fn test_activity_log_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app.get("/System/ActivityLog/Entries").send().await.unwrap();
    assert_eq!(resp.status(), 401);
}

async fn m11_test_pool() -> sqlx::PgPool {
    let database_url = std::env::var("TEST_DATABASE_URL")
        .or_else(|_| std::env::var("DATABASE_URL"))
        .unwrap_or_else(|_| "postgres://linlang:password@localhost:5432/linlang_test".into());
    let pool = emby_db::pool::create_pool(&database_url, 4)
        .await
        .expect("Cannot connect to test database");
    emby_db::pool::run_migrations(&pool)
        .await
        .expect("Test database migration failed");
    pool
}

async fn m11_authenticate(app: &TestApp, username: &str, device_id: &str) -> String {
    let auth_header = format!(
        r#"MediaBrowser Client="M11Test", Device="Test", DeviceId="{device_id}", Version="1.0""#
    );
    let resp = app
        .post("/Users/AuthenticateByName")
        .header("X-Emby-Authorization", auth_header)
        .json(&serde_json::json!({ "Username": username, "Pw": "" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    body["AccessToken"].as_str().unwrap().to_string()
}

async fn m11_ws_handshake(app: &TestApp, path_and_query: &str) -> (String, tokio::net::TcpStream) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let addr = app.base_url.strip_prefix("http://").unwrap();
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let req = format!(
        "GET {path_and_query} HTTP/1.1\r\n\
         Host: {addr}\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
         Sec-WebSocket-Version: 13\r\n\r\n"
    );
    stream.write_all(req.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    let mut b = [0u8; 1];
    while !buf.ends_with(b"\r\n\r\n") {
        let n = tokio::time::timeout(std::time::Duration::from_secs(2), stream.read(&mut b))
            .await
            .unwrap()
            .unwrap();
        assert!(n > 0);
        buf.push(b[0]);
    }
    (String::from_utf8_lossy(&buf).into_owned(), stream)
}

async fn m11_open_ws(app: &TestApp, path_and_query: &str) -> tokio::net::TcpStream {
    let (header, stream) = m11_ws_handshake(app, path_and_query).await;
    assert!(
        header.starts_with("HTTP/1.1 101"),
        "Expected 101 upgrade for {path_and_query}, got: {header}"
    );
    stream
}

/// Module 11 contract suite: query middleware ordering & duplicate ApiKey,
/// Branding configuration & CSS, IsBehindProxy & Encoding HW accel
/// preservation, DisplayPreferences case-insensitivity & admin UserSettings
/// targeting, Environment admin-before-validation & ValidateWritable,
/// live-log WS 404 & session revocation, and API-key WS deviceId isolation +
/// DELETE /Devices eviction.
#[tokio::test]
#[ignore = "requires running PostgreSQL (run with --include-ignored)"]
async fn test_module11_system_branding_display_environment_middleware_and_ws_contracts() {
    use serde_json::{Value, json};
    use tokio::io::AsyncReadExt;
    use uuid::Uuid;

    let app = TestApp::spawn().await;
    let pool = m11_test_pool().await;
    let suffix = Uuid::new_v4().simple().to_string();

    let admin_name = format!("m11-admin-{suffix}");
    let user_name = format!("m11-user-{suffix}");
    let admin_id = emby_db::repo::users::insert(
        &pool,
        &admin_name,
        "",
        &json!({ "IsAdministrator": true, "EnableAllFolders": true }),
        &json!({}),
    )
    .await
    .unwrap();
    let user_id = emby_db::repo::users::insert(
        &pool,
        &user_name,
        "",
        &json!({ "IsAdministrator": false, "EnableAllFolders": true }),
        &json!({}),
    )
    .await
    .unwrap();

    let admin_token = m11_authenticate(&app, &admin_name, &format!("dev-m11-adm-{suffix}")).await;
    let user_token = m11_authenticate(&app, &user_name, &format!("dev-m11-usr-{suffix}")).await;

    // Bug #6: Unauthenticated malformed query must return 401 (auth BEFORE query normalization)
    let unauth_bad_query = app.get("/Items?Limit=abc").send().await.unwrap();
    assert_eq!(
        unauth_bad_query.status(),
        401,
        "Unauthenticated /Items?Limit=abc must return 401, not 500"
    );

    // Bug #6: Repeated ApiKey query params must authenticate cleanly (200, not 401)
    let dup_apikey = app
        .get(&format!("/Items?apikey={admin_token}&ApiKey={admin_token}"))
        .send()
        .await
        .unwrap();
    assert_eq!(
        dup_apikey.status(),
        200,
        "Repeated apikey/ApiKey query parameters must not break authentication"
    );

    // Bug #8 & #9: Branding Configuration/CSS + IsBehindProxy + Encoding HW accel preservation
    let cfg_post = app
        .post("/System/Configuration")
        .header("X-Emby-Token", &admin_token)
        .json(&json!({
            "LoginDisclaimer": "Welcome M11",
            "CustomCss": "body { color: teal; }",
            "IsBehindProxy": true,
            "HardwareAcceleration": "vaapi"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(cfg_post.status(), 204);

    let cfg_get: Value = app
        .get("/System/Configuration")
        .header("X-Emby-Token", &admin_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        cfg_get["IsBehindProxy"], true,
        "POST /System/Configuration must persist IsBehindProxy"
    );
    assert_eq!(cfg_get["HardwareAcceleration"], "vaapi");

    let branding_cfg: Value = app
        .get("/Branding/Configuration")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(branding_cfg["LoginDisclaimer"], "Welcome M11");
    assert_eq!(branding_cfg["CustomCss"], "body { color: teal; }");

    let branding_css = app
        .get("/Branding/Css.css")
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert_eq!(branding_css, "body { color: teal; }");

    // Saving /System/Configuration/Encoding with EnableHardwareEncoding: true must NOT clobber "vaapi" to "auto"
    let enc_post = app
        .post("/System/Configuration/Encoding")
        .header("X-Emby-Token", &admin_token)
        .json(&json!({ "EnableHardwareEncoding": true, "H264Crf": 21 }))
        .send()
        .await
        .unwrap();
    assert_eq!(enc_post.status(), 204);
    let cfg_after_enc: Value = app
        .get("/System/Configuration")
        .header("X-Emby-Token", &admin_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        cfg_after_enc["HardwareAcceleration"], "vaapi",
        "Saving Encoding section with EnableHardwareEncoding=true must preserve specific HW accel backend 'vaapi'"
    );

    // Bug #10: DisplayPreferences client="Emby" vs "emby" & admin targeting /UserSettings/{other_user_id}
    let dp_post = app
        .post("/DisplayPreferences/usersettings?client=Emby")
        .header("X-Emby-Token", &admin_token)
        .json(&json!({
            "Client": "Emby",
            "CustomPrefs": { "homeSection0": "smalllibrarytiles" }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(dp_post.status(), 204);

    let dp_lower: Value = app
        .get("/DisplayPreferences/usersettings?client=emby")
        .header("X-Emby-Token", &admin_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        dp_lower["CustomPrefs"]["homeSection0"], "smalllibrarytiles",
        "DisplayPreferences saved under client=Emby must be readable under client=emby"
    );

    let admin_us: Value = app
        .get(&format!("/UserSettings/{admin_id}"))
        .header("X-Emby-Token", &admin_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        admin_us["homeSection0"], "smalllibrarytiles",
        "/UserSettings/{{uid}} must reflect DisplayPreferences saved under client=Emby"
    );

    // Admin updating another user's /UserSettings/{user_id}/Partial must target user_id, not admin_id
    let other_us_post = app
        .post(&format!("/UserSettings/{user_id}/Partial"))
        .header("X-Emby-Token", &admin_token)
        .json(&json!({ "targetKey": "for-regular-user" }))
        .send()
        .await
        .unwrap();
    assert_eq!(other_us_post.status(), 204);

    let other_us_get: Value = app
        .get(&format!("/UserSettings/{user_id}"))
        .header("X-Emby-Token", &user_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        other_us_get["targetKey"], "for-regular-user",
        "Admin POST /UserSettings/{{user_id}}/Partial must update target user, not admin"
    );

    // Bug #11: Non-admin GET /Environment/DirectoryContents without Path must return 403 (not 400),
    // and POST /Environment/ValidatePath with ValidateWritable=true must reject read-only dirs.
    let env_non_admin = app
        .get("/Environment/DirectoryContents")
        .header("X-Emby-Token", &user_token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        env_non_admin.status(),
        403,
        "Non-admin /Environment/DirectoryContents without Path must return 403"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let ro_dir = std::env::temp_dir().join(format!("linlang-m11-ro-{suffix}"));
        std::fs::create_dir_all(&ro_dir).unwrap();
        std::fs::set_permissions(&ro_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        let ro_resp = app
            .post("/Environment/ValidatePath")
            .header("X-Emby-Token", &admin_token)
            .json(&json!({
                "Path": ro_dir.to_string_lossy(),
                "ValidateWritable": true
            }))
            .send()
            .await
            .unwrap();
        let _ = std::fs::set_permissions(&ro_dir, std::fs::Permissions::from_mode(0o755));
        let _ = std::fs::remove_dir_all(&ro_dir);
        assert_eq!(
            ro_resp.status(),
            403,
            "ValidatePath with ValidateWritable=true must reject read-only directory"
        );
    }

    // Bug #4: Missing log file on /System/Logs/{name}/Stream WS handshake must
    // return 404 (not 500), and an open live-log WS must close on session logout.
    let (missing_log_header, _stream) = m11_ws_handshake(
        &app,
        &format!("/System/Logs/nonexistent-{suffix}.log/Stream?api_key={admin_token}"),
    )
    .await;
    assert!(
        missing_log_header.starts_with("HTTP/1.1 404"),
        "Missing log file WS handshake on /System/Logs/{{name}}/Stream must return 404, got: {missing_log_header}"
    );

    let sys_info: Value = app
        .get("/System/Info")
        .header("X-Emby-Token", &admin_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    if let Some(log_path_str) = sys_info["LogPath"].as_str() {
        let log_dir = std::path::PathBuf::from(log_path_str);
        std::fs::create_dir_all(&log_dir).unwrap();
        let temp_log_name = format!("m11-live-{suffix}.log");
        let temp_log_path = log_dir.join(&temp_log_name);
        std::fs::write(&temp_log_path, "initial line\n").unwrap();

        let logout_admin_token =
            m11_authenticate(&app, &admin_name, &format!("dev-m11-logws-{suffix}")).await;
        let mut log_ws = m11_open_ws(
            &app,
            &format!("/System/Logs/{temp_log_name}/Stream?api_key={logout_admin_token}"),
        )
        .await;

        let logout_resp = app
            .post("/Sessions/Logout")
            .header("X-Emby-Token", &logout_admin_token)
            .send()
            .await
            .unwrap();
        assert_eq!(logout_resp.status(), 204);

        let mut log_ws_buf = [0u8; 64];
        let log_ws_read = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            log_ws.read(&mut log_ws_buf),
        )
        .await
        .expect("POST /Sessions/Logout must close live-log WS promptly")
        .unwrap();
        let _ = std::fs::remove_file(&temp_log_path);
        let log_ws_closed = log_ws_read == 0 || (log_ws_buf[0] & 0x0f) == 0x08;
        assert!(
            log_ws_closed,
            "Expected live-log WS to close after session logout, got {log_ws_read} bytes: {:?}",
            &log_ws_buf[..log_ws_read]
        );
    }

    // Bug #5: API-key WebSockets with distinct ?deviceId= must not evict each other,
    // and DELETE /Devices?Id=devA must evict devA while keeping devB alive.
    let api_key = format!("m11-apikey-{suffix}");
    emby_db::repo::api_keys::insert(&pool, &api_key, "M11WsApp", "1.0", "", 0, "", "")
        .await
        .unwrap();
    let dev_a = format!("m11-dev-a-{suffix}");
    let dev_b = format!("m11-dev-b-{suffix}");
    for (dev_id, dev_name) in [(&dev_a, "Dev A"), (&dev_b, "Dev B")] {
        sqlx::query(
            "INSERT INTO devices (id, name, app_name, app_version, last_user_id, last_user_name) VALUES ($1, $2, 'M11App', '1.0', $3, $4)",
        )
        .bind(dev_id)
        .bind(dev_name)
        .bind(admin_id)
        .bind(&admin_name)
        .execute(&pool)
        .await
        .unwrap();
    }

    let mut ws_a = m11_open_ws(&app, &format!("/socket?api_key={api_key}&deviceId={dev_a}")).await;
    let mut ws_b = m11_open_ws(&app, &format!("/socket?api_key={api_key}&deviceId={dev_b}")).await;

    // Both sockets must stay open right after opening ws_b (no cross-eviction)
    let mut probe_a = [0u8; 16];
    let early_close_a = tokio::time::timeout(
        std::time::Duration::from_millis(150),
        ws_a.read(&mut probe_a),
    )
    .await;
    assert!(
        early_close_a.is_err(),
        "Opening second API-key WS with different deviceId must NOT evict first WS (got {early_close_a:?})"
    );

    // Deleting dev_a must close ws_a while leaving ws_b open
    let del_dev_a = app
        .delete(&format!("/Devices?Id={dev_a}"))
        .header("X-Emby-Token", &admin_token)
        .send()
        .await
        .unwrap();
    assert_eq!(del_dev_a.status(), 204);

    let mut evict_buf = [0u8; 64];
    let read_a = tokio::time::timeout(std::time::Duration::from_secs(2), ws_a.read(&mut evict_buf))
        .await
        .expect("DELETE /Devices?Id=dev_a must close ws_a promptly")
        .unwrap();
    let closed_or_close_frame = read_a == 0 || (evict_buf[0] & 0x0f) == 0x08;
    assert!(
        closed_or_close_frame,
        "Expected ws_a to close after DELETE /Devices?Id=dev_a, got {read_a} bytes: {:?}",
        &evict_buf[..read_a]
    );

    let mut probe_b = [0u8; 16];
    let early_close_b = tokio::time::timeout(
        std::time::Duration::from_millis(150),
        ws_b.read(&mut probe_b),
    )
    .await;
    assert!(
        early_close_b.is_err(),
        "Deleting dev_a must NOT close ws_b (got {early_close_b:?})"
    );

    // Cleanup
    let _ = emby_db::repo::devices::delete_with_sessions(&pool, &dev_b).await;
    let _ = emby_db::repo::api_keys::delete_by_key(&pool, &api_key).await;
    let _ = emby_db::repo::users::delete(&pool, admin_id).await;
    let _ = emby_db::repo::users::delete(&pool, user_id).await;
}

/// Verifies that high-concurrency & cache tuning knobs are exposed via
/// `GET/POST /System/Configuration`, validated strictly, and persisted cleanly.
#[tokio::test]
#[ignore = "requires running PostgreSQL (run with --include-ignored)"]
async fn test_advanced_performance_configuration_roundtrip_and_validation() {
    use serde_json::{Value, json};
    use uuid::Uuid;

    let app = TestApp::spawn().await;
    let pool = m11_test_pool().await;
    let suffix = Uuid::new_v4().simple().to_string();
    let admin_name = format!("adv-cfg-admin-{suffix}");
    let admin_id = emby_db::repo::users::insert(
        &pool,
        &admin_name,
        "",
        &json!({ "IsAdministrator": true, "EnableAllFolders": true }),
        &json!({}),
    )
    .await
    .unwrap();
    let admin_token = m11_authenticate(&app, &admin_name, &format!("dev-adv-{suffix}")).await;

    let initial: Value = app
        .get("/System/Configuration")
        .header("X-Emby-Token", &admin_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        initial["ImageRenderConcurrency"].as_i64().is_some(),
        "GET /System/Configuration must expose ImageRenderConcurrency"
    );
    assert!(
        initial["ItemDetailCacheLimit"].as_i64().is_some(),
        "GET /System/Configuration must expose ItemDetailCacheLimit"
    );
    assert!(
        initial["ItemDtoConcurrency"].as_i64().is_some(),
        "GET /System/Configuration must expose ItemDtoConcurrency"
    );
    assert!(
        initial["PasswordVerificationConcurrency"]
            .as_i64()
            .is_some(),
        "GET /System/Configuration must expose PasswordVerificationConcurrency"
    );
    assert!(
        initial["DatabaseMaxConnections"].as_i64().is_some(),
        "GET /System/Configuration must expose DatabaseMaxConnections"
    );
    assert!(
        initial["ActiveDatabaseMaxConnections"].as_i64().is_some(),
        "GET /System/Configuration must expose ActiveDatabaseMaxConnections"
    );
    assert!(
        initial["DatabaseMaxConnectionsEnvOverride"]
            .as_bool()
            .is_some(),
        "GET /System/Configuration must expose DatabaseMaxConnectionsEnvOverride"
    );

    // Transcode concurrency must now support up to 256 (default 5), along with
    // all centralized advanced concurrency/cache parameters.
    let update = app
        .post("/System/Configuration")
        .header("X-Emby-Token", &admin_token)
        .json(&json!({
            "MaxConcurrentTranscodes": 128,
            "ImageRenderConcurrency": 8,
            "ItemDetailCacheLimit": 8192,
            "ItemDtoConcurrency": 16,
            "PasswordVerificationConcurrency": 8,
            "DatabaseMaxConnections": 80
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(update.status(), 204);

    let updated: Value = app
        .get("/System/Configuration")
        .header("X-Emby-Token", &admin_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(updated["MaxConcurrentTranscodes"], 128);
    assert_eq!(updated["ImageRenderConcurrency"], 8);
    assert_eq!(updated["ItemDetailCacheLimit"], 8192);
    assert_eq!(updated["ItemDtoConcurrency"], 16);
    assert_eq!(updated["PasswordVerificationConcurrency"], 8);
    assert_eq!(updated["DatabaseMaxConnections"], 80);

    // Out-of-range values must be rejected with 400
    for invalid in [
        json!({ "MaxConcurrentTranscodes": 0 }),
        json!({ "MaxConcurrentTranscodes": 257 }),
        json!({ "ImageRenderConcurrency": 0 }),
        json!({ "ImageRenderConcurrency": 33 }),
        json!({ "ItemDetailCacheLimit": 128 }),
        json!({ "ItemDetailCacheLimit": 100000 }),
        json!({ "ItemDtoConcurrency": 0 }),
        json!({ "PasswordVerificationConcurrency": 0 }),
        json!({ "DatabaseMaxConnections": 1 }),
        json!({ "DatabaseMaxConnections": 201 }),
    ] {
        let bad = app
            .post("/System/Configuration")
            .header("X-Emby-Token", &admin_token)
            .json(&invalid)
            .send()
            .await
            .unwrap();
        assert_eq!(
            bad.status(),
            400,
            "Invalid advanced config payload {invalid} must be rejected with 400"
        );
    }

    let _ = emby_db::repo::users::delete(&pool, admin_id).await;
}
