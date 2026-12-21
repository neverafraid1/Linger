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
