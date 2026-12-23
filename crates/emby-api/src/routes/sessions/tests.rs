use super::*;

fn test_auth(user_id: Uuid, is_admin: bool) -> AuthenticatedUser {
    AuthenticatedUser {
        user_id,
        is_admin,
        is_api_key: false,
        device_id: "test-device".into(),
        client_name: Some("test-client".into()),
        token: "test-token".into(),
        session_id: "test-session".into(),
    }
}

#[test]
fn playback_user_scope_rejects_cross_user_updates() {
    let own = Uuid::new_v4();
    let other = Uuid::new_v4();
    let error = playback_user_id(&test_auth(own, false), Some(&other.to_string()))
        .expect_err("cross-user update must be rejected");
    assert!(matches!(error, AppError::Forbidden(_)));
}

#[test]
fn playback_user_scope_allows_admin_and_rejects_malformed_ids() {
    let admin = test_auth(Uuid::new_v4(), true);
    let target = Uuid::new_v4();
    assert_eq!(
        playback_user_id(&admin, Some(&target.to_string())).unwrap(),
        Some(target)
    );
    assert!(matches!(
        playback_user_id(&admin, Some("not-a-user-id")),
        Err(AppError::ValidationError(_))
    ));
}

#[test]
fn legacy_user_report_merges_query_and_body_fields() {
    let query = PlaybackReportQuery {
        position_ticks: Some(42),
        media_source_id: Some("media-source".into()),
        play_session_id: Some("query-session".into()),
        ..Default::default()
    };
    let report = legacy_user_playback_report(None, &query, 11);
    assert_eq!(report.item_id.as_deref(), Some("11"));
    assert_eq!(report.position_ticks, Some(42));
    assert_eq!(report.play_session_id.as_deref(), Some("query-session"));
    assert_eq!(
        report.play_method,
        Some(emby_dto::enums::PlayMethod::DirectPlay)
    );

    let report = legacy_user_playback_report(
        Some(&json!({ "PositionTicks": 84, "PlaySessionId": "body-session" })),
        &query,
        11,
    );
    assert_eq!(report.position_ticks, Some(84),);
    assert_eq!(report.play_session_id.as_deref(), Some("body-session"));
}

#[test]
fn playback_body_parser_is_tolerant_of_client_extra_fields() {
    let body = serde_json::json!({
        "ItemId": "cab2e4f6-e1ef-4d35-b951-a294f47389fd",
        "PositionTicks": "12345",
        "IsPaused": "true",
        "EventName": "time_update",
        "PlayMethod": "ClientCustomMode",
        "RepeatMode": "RepeatNone",
        "NowPlayingQueue": [
            { "Id": "cab2e4f6-e1ef-4d35-b951-a294f47389fd", "PlaylistItemId": 7 },
            42
        ],
        "UnknownYambyField": { "Nested": true }
    });

    let report = parse_playback_body(Bytes::from(body.to_string())).unwrap();

    assert_eq!(
        report.item_id.as_deref(),
        Some("cab2e4f6-e1ef-4d35-b951-a294f47389fd")
    );
    assert_eq!(report.position_ticks, Some(12345));
    assert_eq!(report.is_paused, Some(true));
    assert_eq!(
        report.event_name,
        Some(emby_dto::enums::ProgressEvent::TimeUpdate)
    );
    assert_eq!(
        report.repeat_mode,
        Some(emby_dto::enums::RepeatMode::RepeatNone)
    );
    assert_eq!(report.play_method, None);
    assert_eq!(report.now_playing_queue.len(), 2);
    assert_eq!(
        report.now_playing_queue[0].playlist_item_id.as_deref(),
        Some("7")
    );
}

#[test]
fn invalid_playback_body_is_a_noop_report() {
    let report = parse_playback_body(Bytes::from_static(b"{not json")).unwrap();

    assert_eq!(report.item_id, None);
    assert_eq!(report.position_ticks, None);
    assert_eq!(report.is_paused, None);
    assert!(report.now_playing_queue.is_empty());
}

#[test]
fn position_only_progress_does_not_mutate_session_runtime_state() {
    let report = PlaybackProgressInfo {
        item_id: Some("42".into()),
        position_ticks: Some(123_000),
        ..Default::default()
    };

    assert!(play_queue_from_report(&report, false).is_none());
    assert!(!has_player_state_update(&report));
}

#[test]
fn playback_start_keeps_a_single_item_queue() {
    let report = PlaybackProgressInfo {
        item_id: Some("42".into()),
        ..Default::default()
    };

    let queue = play_queue_from_report(&report, true).expect("start queue");
    assert_eq!(queue.item_ids, ["42"]);
}

#[test]
fn playback_ping_requires_a_nonempty_query_key() {
    let missing = PlaybackPingQuery::default();
    assert!(matches!(
        required_play_session_id(&missing),
        Err(AppError::PlainText { .. })
    ));

    let empty = PlaybackPingQuery {
        play_session_id: Some(String::new()),
    };
    assert!(matches!(
        required_play_session_id(&empty),
        Err(AppError::PlainText { .. })
    ));

    let valid = PlaybackPingQuery {
        play_session_id: Some("play-session".into()),
    };
    assert_eq!(required_play_session_id(&valid).unwrap(), "play-session");
}

#[test]
fn create_api_key_query_accepts_emby_lowercase_app_parameter() {
    let query: CreateApiKeyQuery =
        serde_json::from_value(serde_json::json!({ "app": "compat-audit" })).unwrap();

    assert_eq!(query.app.as_deref(), Some("compat-audit"));
}

#[test]
fn api_key_paging_uses_reference_integer_rules() {
    assert_eq!(parse_api_key_page_value(None).unwrap(), None);
    assert_eq!(parse_api_key_page_value(Some("1")).unwrap(), Some(1));
    assert_eq!(parse_api_key_page_value(Some("-1")).unwrap(), Some(-1));
    let error = parse_api_key_page_value(Some("bad")).expect_err("bad integer must fail");
    assert!(matches!(error, AppError::PlainText { .. }));

    assert_eq!(api_key_page_window(None, None), (0, 300, false));
    assert_eq!(api_key_page_window(Some(0), None), (0, 300, false));
    assert_eq!(api_key_page_window(Some(1), None), (1, 1, true));
    assert_eq!(api_key_page_window(Some(-1), None), (0, 1, true));
    assert_eq!(api_key_page_window(None, Some(0)), (0, 0, true));
}

#[test]
fn play_queue_from_report_preserves_client_public_ids_without_rewriting() {
    let body = serde_json::to_vec(&serde_json::json!({
        "ItemId": "100",
        "NowPlayingQueue": [
            { "Id": 100, "PlaylistItemId": "playlistItem0" },
            { "Id": "101", "PlaylistItemId": "playlistItem1" }
        ],
        "PlaylistIndex": 0,
        "PlaylistLength": 2
    }))
    .unwrap();
    let report = parse_playback_body(Bytes::from(body)).unwrap();
    let queue = play_queue_from_report(&report, false).expect("queue must be extracted");
    assert_eq!(queue.item_ids, vec!["100", "101"]);
    assert_eq!(
        queue.playlist_item_ids,
        vec!["playlistItem0", "playlistItem1"]
    );
    assert_eq!(queue.playlist_index, 0);
    assert_eq!(queue.playlist_length, 2);
}
