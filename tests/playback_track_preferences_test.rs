//! PostgreSQL 18 integration tests for global/per-user fine-grained playback
//! audio & subtitle language preferences and cross-episode semantic track memory.

use std::sync::OnceLock;

use serde_json::{Value, json};
use tokio::sync::Mutex;
use uuid::Uuid;

use crate::common::{
    TestApp, empty_media_insert, insert_test_library, insert_test_series_and_episodes, test_pool,
    unique_tmdb_id,
};

fn global_config_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn default_playback_track_preferences_json() -> Value {
    json!({
        "AudioLanguageOrder": ["original"],
        "SubtitleLanguageOrder": [
            "zh-hans-bilingual",
            "zh-hans",
            "zh-hant-bilingual",
            "zh-hant",
            "zho"
        ],
        "SubtitleMode": "Smart",
        "PreferExternalSubtitles": true,
        "PreferAssSubtitles": true,
        "PreferTextSubtitles": true
    })
}

async fn post_playback_info(app: &TestApp, item_id: i64, token: &str, body: Value) -> Value {
    let resp = app
        .post_auth(&format!("/Items/{item_id}/PlaybackInfo"), token)
        .json(&body)
        .send()
        .await
        .expect("PlaybackInfo request failed");
    assert_eq!(resp.status(), 200, "PlaybackInfo failed for item {item_id}");
    resp.json()
        .await
        .expect("PlaybackInfo response is not valid JSON")
}

async fn restore_global_track_preferences(app: &TestApp, pool: &sqlx::PgPool, admin_token: &str) {
    let resp = app
        .post_auth("/System/Configuration", admin_token)
        .json(&json!({
            "PlaybackTrackPreferences": default_playback_track_preferences_json()
        }))
        .send()
        .await
        .expect("restore PlaybackTrackPreferences failed");
    assert_eq!(resp.status(), 204);
    let _ = sqlx::query("DELETE FROM settings WHERE key = $1")
        .bind(emby_core::state::PLAYBACK_TRACK_PREFERENCES_SETTING_KEY)
        .execute(pool)
        .await;
}

/// Global `PlaybackTrackPreferences` persisted via `POST /System/Configuration`
/// round-trips through `GET /System/Configuration`, controls user `SubtitleMode`
/// inheritance, and immediately governs `PlaybackInfo` default audio/subtitle
/// stream selection.
#[tokio::test]
#[ignore = "requires running PostgreSQL (run with --include-ignored)"]
async fn test_global_playback_track_preferences_and_playback_info_selection() {
    let _guard = global_config_lock().lock().await;
    let app = TestApp::spawn().await;
    let pool = test_pool().await;
    let suffix = &Uuid::new_v4().simple().to_string()[..8];

    let (admin_id, admin_token, _admin_sess) = app
        .create_and_login_user(&pool, &format!("track_admin_{suffix}"), true)
        .await;
    let (viewer_id, viewer_token, _viewer_sess) = app
        .create_and_login_user(&pool, &format!("track_viewer_{suffix}"), false)
        .await;
    let library_id = insert_test_library(&pool, &format!("TrackPrefsLib_{suffix}"), "movies").await;

    // Movie A: Mandarin default audio + English audio + regular Simplified Chinese ASS subtitle.
    let mut movie_a = empty_media_insert(format!("MandarinFilm_{suffix}"), "Movie", library_id);
    movie_a.path = Some(format!("/media/trackprefs_{suffix}/MandarinFilm.mkv"));
    movie_a.container = Some("mkv".into());
    movie_a.size = Some(500_000_000);
    movie_a.run_time_ticks = Some(72_000_000_000);
    movie_a.media_streams = json!([
        {
            "Index": 0,
            "Type": "Video",
            "Codec": "hevc",
            "Width": 1920,
            "Height": 1080
        },
        {
            "Index": 1,
            "Type": "Audio",
            "Codec": "aac",
            "Language": "chi",
            "Title": "国语",
            "IsDefault": true
        },
        {
            "Index": 2,
            "Type": "Audio",
            "Codec": "aac",
            "Language": "eng",
            "Title": "English",
            "IsDefault": false
        },
        {
            "Index": 3,
            "Type": "Subtitle",
            "Codec": "ass",
            "Language": "chi",
            "Title": "简体中文",
            "IsExternal": true,
            "IsForced": false,
            "IsTextSubtitleStream": true,
            "Path": format!("/media/trackprefs_{suffix}/MandarinFilm.chs.ass")
        }
    ]);
    let movie_a_id = emby_db::repo::items::insert(&pool, &movie_a)
        .await
        .expect("insert movie A");

    // Movie B: Japanese default audio + embedded PGS Chinese + external Traditional SRT
    // + external Simplified-Japanese bilingual ASS.
    let mut movie_b = empty_media_insert(format!("AnimeFilm_{suffix}"), "Movie", library_id);
    movie_b.path = Some(format!("/media/trackprefs_{suffix}/AnimeFilm.mkv"));
    movie_b.container = Some("mkv".into());
    movie_b.size = Some(500_000_000);
    movie_b.run_time_ticks = Some(72_000_000_000);
    movie_b.media_streams = json!([
        {
            "Index": 0,
            "Type": "Video",
            "Codec": "hevc",
            "Width": 1920,
            "Height": 1080
        },
        {
            "Index": 1,
            "Type": "Audio",
            "Codec": "flac",
            "Language": "jpn",
            "Title": "Japanese",
            "IsDefault": true
        },
        {
            "Index": 2,
            "Type": "Subtitle",
            "Codec": "hdmv_pgs_subtitle",
            "Language": "chi",
            "Title": "简中 PGS",
            "IsExternal": false,
            "IsForced": false,
            "IsTextSubtitleStream": false
        },
        {
            "Index": 3,
            "Type": "Subtitle",
            "Codec": "subrip",
            "Language": "chi",
            "Title": "繁体中文",
            "IsExternal": true,
            "IsForced": false,
            "IsTextSubtitleStream": true,
            "Path": format!("/media/trackprefs_{suffix}/AnimeFilm.cht.srt")
        },
        {
            "Index": 4,
            "Type": "Subtitle",
            "Codec": "ass",
            "Language": "chi",
            "Title": "简日双语",
            "IsExternal": true,
            "IsForced": false,
            "IsTextSubtitleStream": true,
            "Path": format!("/media/trackprefs_{suffix}/AnimeFilm.chs&jpn.ass")
        }
    ]);
    let movie_b_id = emby_db::repo::items::insert(&pool, &movie_b)
        .await
        .expect("insert movie B");

    // 1. Persist Smart global preferences via POST /System/Configuration and verify GET round-trip.
    let smart_prefs = default_playback_track_preferences_json();
    let save_resp = app
        .post_auth("/System/Configuration", &admin_token)
        .json(&json!({ "PlaybackTrackPreferences": smart_prefs }))
        .send()
        .await
        .expect("POST /System/Configuration failed");
    assert_eq!(save_resp.status(), 204);

    let cfg_resp = app
        .get_auth("/System/Configuration", &admin_token)
        .send()
        .await
        .expect("GET /System/Configuration failed");
    assert_eq!(cfg_resp.status(), 200);
    let cfg_body: Value = cfg_resp.json().await.expect("config JSON");
    assert_eq!(cfg_body["PlaybackTrackPreferences"], smart_prefs);

    // 2. Smart mode: Mandarin audio skips regular Chinese subtitle.
    let info_a_smart = post_playback_info(
        &app,
        movie_a_id,
        &viewer_token,
        json!({ "UserId": viewer_id.to_string() }),
    )
    .await;
    assert_eq!(
        info_a_smart["MediaSources"][0]["DefaultAudioStreamIndex"],
        json!(1)
    );
    assert!(
        info_a_smart["MediaSources"][0]["DefaultSubtitleStreamIndex"].is_null(),
        "Mandarin audio + Smart mode must skip non-forced Chinese subtitle: {info_a_smart}"
    );

    // 3. Smart mode: Japanese audio prefers external 简日双语 ASS (index 4) over PGS (2) and Traditional SRT (3).
    let info_b_smart = post_playback_info(
        &app,
        movie_b_id,
        &viewer_token,
        json!({ "UserId": viewer_id.to_string() }),
    )
    .await;
    assert_eq!(
        info_b_smart["MediaSources"][0]["DefaultAudioStreamIndex"],
        json!(1)
    );
    assert_eq!(
        info_b_smart["MediaSources"][0]["DefaultSubtitleStreamIndex"],
        json!(4),
        "Japanese audio should select external simplified bilingual ASS: {info_b_smart}"
    );

    // 4. Switch global SubtitleMode to Always -> user inherits Always and Mandarin film now enables Chinese sub.
    let always_prefs = json!({
        "AudioLanguageOrder": ["original"],
        "SubtitleLanguageOrder": [
            "zh-hans-bilingual",
            "zh-hans",
            "zh-hant-bilingual",
            "zh-hant",
            "zho"
        ],
        "SubtitleMode": "Always",
        "PreferExternalSubtitles": true,
        "PreferAssSubtitles": true,
        "PreferTextSubtitles": true
    });
    assert_eq!(
        app.post_auth("/System/Configuration", &admin_token)
            .json(&json!({ "PlaybackTrackPreferences": always_prefs }))
            .send()
            .await
            .expect("POST /System/Configuration Always")
            .status(),
        204
    );

    let viewer_json: Value = app
        .get_auth(&format!("/Users/{}", viewer_id.simple()), &viewer_token)
        .send()
        .await
        .expect("GET /Users/{id}")
        .json()
        .await
        .expect("user JSON");
    assert_eq!(
        viewer_json["Configuration"]["SubtitleMode"],
        json!("Always")
    );

    let info_a_always = post_playback_info(
        &app,
        movie_a_id,
        &viewer_token,
        json!({ "UserId": viewer_id.to_string() }),
    )
    .await;
    assert_eq!(
        info_a_always["MediaSources"][0]["DefaultAudioStreamIndex"],
        json!(1)
    );
    assert_eq!(
        info_a_always["MediaSources"][0]["DefaultSubtitleStreamIndex"],
        json!(3),
        "Always mode must select Chinese subtitle even for Mandarin audio: {info_a_always}"
    );

    // 5. Saving an unrelated user preference while keeping the inherited SubtitleMode
    //    must preserve inheritance; explicitly changing SubtitleMode pins a per-user override.
    let mut untouched_cfg = viewer_json["Configuration"].clone();
    untouched_cfg["HidePlayedInLatest"] = json!(false);
    assert_eq!(
        app.post_auth(&format!("/Users/{}", viewer_id.simple()), &admin_token)
            .json(&json!({ "Configuration": untouched_cfg }))
            .send()
            .await
            .expect("update unrelated user preference")
            .status(),
        204
    );

    // Restore global mode back to Smart -> viewer must inherit Smart again.
    assert_eq!(
        app.post_auth("/System/Configuration", &admin_token)
            .json(&json!({ "PlaybackTrackPreferences": smart_prefs }))
            .send()
            .await
            .expect("restore Smart global config")
            .status(),
        204
    );
    let viewer_after_restore: Value = app
        .get_auth(&format!("/Users/{}", viewer_id.simple()), &viewer_token)
        .send()
        .await
        .expect("GET /Users/{id} after restore")
        .json()
        .await
        .expect("user JSON");
    assert_eq!(
        viewer_after_restore["Configuration"]["SubtitleMode"],
        json!("Smart")
    );
    let info_a_after_restore = post_playback_info(
        &app,
        movie_a_id,
        &viewer_token,
        json!({ "UserId": viewer_id.to_string() }),
    )
    .await;
    assert!(
        info_a_after_restore["MediaSources"][0]["DefaultSubtitleStreamIndex"].is_null(),
        "Restoring global Smart after an unrelated user save must restore Smart behavior in PlaybackInfo too: {info_a_after_restore}"
    );

    // Explicitly setting viewer SubtitleMode to None overrides global Smart even for Japanese audio.
    assert_eq!(
        app.post_auth(
            &format!("/Users/{}/Configuration", viewer_id.simple()),
            &viewer_token,
        )
        .json(&json!({ "SubtitleMode": "None" }))
        .send()
        .await
        .expect("POST /Users/{id}/Configuration None")
        .status(),
        204
    );
    let info_b_none = post_playback_info(
        &app,
        movie_b_id,
        &viewer_token,
        json!({ "UserId": viewer_id.to_string() }),
    )
    .await;
    assert!(
        info_b_none["MediaSources"][0]["DefaultSubtitleStreamIndex"].is_null(),
        "Explicit user SubtitleMode=None must override global Smart: {info_b_none}"
    );

    // Resetting LinlangCustomSubtitleMode via partial update removes the override and restores inheritance.
    assert_eq!(
        app.post_auth(
            &format!("/Users/{}/Configuration/Partial", viewer_id.simple()),
            &admin_token,
        )
        .json(&json!({
            "LinlangCustomSubtitleMode": false,
            "LinlangAudioLanguageOrder": null
        }))
        .send()
        .await
        .expect("POST /Users/{id}/Configuration/Partial reset override")
        .status(),
        204
    );
    let viewer_after_reset: Value = app
        .get_auth(&format!("/Users/{}", viewer_id.simple()), &viewer_token)
        .send()
        .await
        .expect("GET /Users/{id} after reset")
        .json()
        .await
        .expect("user JSON");
    assert_eq!(
        viewer_after_reset["Configuration"]["SubtitleMode"],
        json!("Smart")
    );
    assert!(
        viewer_after_reset["Configuration"]
            .get("LinlangCustomSubtitleMode")
            .is_none()
    );
    assert!(
        viewer_after_reset["Configuration"]
            .get("LinlangAudioLanguageOrder")
            .is_none()
    );
    let info_b_after_reset = post_playback_info(
        &app,
        movie_b_id,
        &viewer_token,
        json!({ "UserId": viewer_id.to_string() }),
    )
    .await;
    assert_eq!(
        info_b_after_reset["MediaSources"][0]["DefaultSubtitleStreamIndex"],
        json!(4),
        "Resetting custom SubtitleMode must restore global Smart selection in PlaybackInfo: {info_b_after_reset}"
    );

    // Cleanup global settings and test fixtures.
    restore_global_track_preferences(&app, &pool, &admin_token).await;
    emby_db::repo::libraries::delete(&pool, library_id)
        .await
        .expect("cleanup library");
    emby_db::repo::users::delete(&pool, viewer_id)
        .await
        .expect("cleanup viewer");
    emby_db::repo::users::delete(&pool, admin_id)
        .await
        .expect("cleanup admin");
}

/// Cross-episode semantic track memory:
/// - Switching subtitles during Episode 1 via `/Sessions/Playing/Progress` remembers the
///   semantic fingerprint (`cht&jpn` external ASS) and matches index 2 on Episode 2 despite
///   different stream numbering.
/// - Reporting `SubtitleStreamIndex: -1` disables subtitles on Episode 3 and omits
///   `SubtitleStreamIndex=-1` from `TranscodingUrl`.
/// - `DELETE /Users/{id}/TrackSelections/subtitle` clears memory while keeping
///   `RememberSubtitleSelections` enabled, restoring default preference selection on Episode 3.
/// - `PlaybackInfo` with `IsPlayback=true` and an explicit `SubtitleStreamIndex` also persists
///   semantic memory across episodes.
#[tokio::test]
#[ignore = "requires running PostgreSQL (run with --include-ignored)"]
async fn test_cross_episode_semantic_track_memory_and_clear() {
    let _guard = global_config_lock().lock().await;
    let app = TestApp::spawn().await;
    let pool = test_pool().await;
    let suffix = &Uuid::new_v4().simple().to_string()[..8];

    let (admin_id, admin_token, _admin_sess) = app
        .create_and_login_user(&pool, &format!("mem_admin_{suffix}"), true)
        .await;
    let (viewer_id, viewer_token, _viewer_sess) = app
        .create_and_login_user(&pool, &format!("mem_viewer_{suffix}"), false)
        .await;

    // Ensure global preferences are at the known default state.
    assert_eq!(
        app.post_auth("/System/Configuration", &admin_token)
            .json(&json!({
                "PlaybackTrackPreferences": default_playback_track_preferences_json()
            }))
            .send()
            .await
            .expect("set default track preferences")
            .status(),
        204
    );

    let library_id = insert_test_library(&pool, &format!("TrackMemLib_{suffix}"), "tvshows").await;
    let (_series_id, episodes) = insert_test_series_and_episodes(
        &pool,
        library_id,
        &format!("MemoryAnime_{suffix}"),
        unique_tmdb_id(),
        14_400_000_000,
        &[
            (1, 1, "Episode 1"),
            (1, 2, "Episode 2"),
            (1, 3, "Episode 3"),
        ],
    )
    .await;
    let [ep1, ep2, ep3] = [episodes[0], episodes[1], episodes[2]];

    let dir = format!("/media/trackmem_{suffix}");

    // Episode 1: PGS (2), Simplified bilingual ASS (3), Traditional bilingual ASS (4).
    let ep1_streams = json!([
        { "Index": 0, "Type": "Video", "Codec": "hevc", "Width": 1920, "Height": 1080 },
        { "Index": 1, "Type": "Audio", "Codec": "flac", "Language": "jpn", "Title": "Japanese", "IsDefault": true },
        {
            "Index": 2,
            "Type": "Subtitle",
            "Codec": "hdmv_pgs_subtitle",
            "Language": "chi",
            "Title": "内嵌简中",
            "IsExternal": false,
            "IsTextSubtitleStream": false
        },
        {
            "Index": 3,
            "Type": "Subtitle",
            "Codec": "ass",
            "Language": "chi",
            "Title": "简日双语",
            "IsExternal": true,
            "IsTextSubtitleStream": true,
            "Path": format!("{dir}/Show.S01E01.chs&jpn.ass")
        },
        {
            "Index": 4,
            "Type": "Subtitle",
            "Codec": "ass",
            "Language": "chi",
            "Title": "繁日双语",
            "IsExternal": true,
            "IsTextSubtitleStream": true,
            "Path": format!("{dir}/Show.S01E01.cht&jpn.ass")
        }
    ]);
    sqlx::query(
        "UPDATE media_versions SET path = $2, media_streams = $3, container = 'mkv', size = 500000000 WHERE id = $1",
    )
    .bind(ep1)
    .bind(format!("{dir}/Show.S01E01.mkv"))
    .bind(&ep1_streams)
    .execute(&pool)
    .await
    .expect("update ep1 streams");

    // Episode 2: Different layout — Traditional bilingual ASS moved to index 2, Simplified to index 3.
    let ep2_streams = json!([
        { "Index": 0, "Type": "Video", "Codec": "hevc", "Width": 1920, "Height": 1080 },
        { "Index": 1, "Type": "Audio", "Codec": "flac", "Language": "jpn", "Title": "Japanese", "IsDefault": true },
        {
            "Index": 2,
            "Type": "Subtitle",
            "Codec": "ass",
            "Language": "chi",
            "Title": "繁日双语",
            "IsExternal": true,
            "IsTextSubtitleStream": true,
            "Path": format!("{dir}/Show.S01E02.cht&jpn.ass")
        },
        {
            "Index": 3,
            "Type": "Subtitle",
            "Codec": "ass",
            "Language": "chi",
            "Title": "简日双语",
            "IsExternal": true,
            "IsTextSubtitleStream": true,
            "Path": format!("{dir}/Show.S01E02.chs&jpn.ass")
        }
    ]);
    sqlx::query(
        "UPDATE media_versions SET path = $2, media_streams = $3, container = 'mkv', size = 500000000 WHERE id = $1",
    )
    .bind(ep2)
    .bind(format!("{dir}/Show.S01E02.mkv"))
    .bind(&ep2_streams)
    .execute(&pool)
    .await
    .expect("update ep2 streams");

    // Episode 3: Simplified bilingual ASS at index 2, Traditional bilingual ASS at index 3.
    let ep3_streams = json!([
        { "Index": 0, "Type": "Video", "Codec": "hevc", "Width": 1920, "Height": 1080 },
        { "Index": 1, "Type": "Audio", "Codec": "flac", "Language": "jpn", "Title": "Japanese", "IsDefault": true },
        {
            "Index": 2,
            "Type": "Subtitle",
            "Codec": "ass",
            "Language": "chi",
            "Title": "简日双语",
            "IsExternal": true,
            "IsTextSubtitleStream": true,
            "Path": format!("{dir}/Show.S01E03.chs&jpn.ass")
        },
        {
            "Index": 3,
            "Type": "Subtitle",
            "Codec": "ass",
            "Language": "chi",
            "Title": "繁日双语",
            "IsExternal": true,
            "IsTextSubtitleStream": true,
            "Path": format!("{dir}/Show.S01E03.cht&jpn.ass")
        }
    ]);
    sqlx::query(
        "UPDATE media_versions SET path = $2, media_streams = $3, container = 'mkv', size = 500000000 WHERE id = $1",
    )
    .bind(ep3)
    .bind(format!("{dir}/Show.S01E03.mkv"))
    .bind(&ep3_streams)
    .execute(&pool)
    .await
    .expect("update ep3 streams");

    // 1. Before any memory exists, Episode 1 selects Simplified bilingual ASS (index 3).
    let ep1_initial = post_playback_info(
        &app,
        ep1,
        &viewer_token,
        json!({ "UserId": viewer_id.to_string() }),
    )
    .await;
    assert_eq!(
        ep1_initial["MediaSources"][0]["DefaultAudioStreamIndex"],
        json!(1)
    );
    assert_eq!(
        ep1_initial["MediaSources"][0]["DefaultSubtitleStreamIndex"],
        json!(3)
    );

    // 2. Start Episode 1, then switch to Traditional bilingual ASS (index 4) via /Sessions/Playing/Progress.
    let ps1 = format!("ps-ep1-{suffix}");
    assert_eq!(
        app.post_auth("/Sessions/Playing", &viewer_token)
            .json(&json!({
                "ItemId": ep1.to_string(),
                "PlaySessionId": ps1,
                "PositionTicks": 0,
                "AudioStreamIndex": 1,
                "SubtitleStreamIndex": 3
            }))
            .send()
            .await
            .expect("start ep1")
            .status(),
        204
    );
    assert_eq!(
        app.post_auth("/Sessions/Playing/Progress", &viewer_token)
            .json(&json!({
                "ItemId": ep1.to_string(),
                "PlaySessionId": ps1,
                "PositionTicks": 1_000_000_000i64,
                "AudioStreamIndex": 1,
                "SubtitleStreamIndex": 4
            }))
            .send()
            .await
            .expect("progress ep1 track switch")
            .status(),
        204
    );
    assert_eq!(
        app.post_auth("/Sessions/Playing/Stopped", &viewer_token)
            .json(&json!({
                "ItemId": ep1.to_string(),
                "PlaySessionId": ps1,
                "PositionTicks": 2_000_000_000i64,
                "AudioStreamIndex": 1,
                "SubtitleStreamIndex": 4
            }))
            .send()
            .await
            .expect("stop ep1")
            .status(),
        204
    );

    // 3. Episode 2 automatically selects index 2 (Show.S01E02.cht&jpn.ass) via semantic fingerprint!
    let ep2_info = post_playback_info(
        &app,
        ep2,
        &viewer_token,
        json!({ "UserId": viewer_id.to_string() }),
    )
    .await;
    assert_eq!(
        ep2_info["MediaSources"][0]["DefaultSubtitleStreamIndex"],
        json!(2),
        "Episode 2 must match remembered Traditional bilingual ASS at index 2: {ep2_info}"
    );

    // 4. Play Episode 2 and explicitly disable subtitles (SubtitleStreamIndex = -1).
    let ps2 = format!("ps-ep2-{suffix}");
    assert_eq!(
        app.post_auth("/Sessions/Playing", &viewer_token)
            .json(&json!({
                "ItemId": ep2.to_string(),
                "PlaySessionId": ps2,
                "PositionTicks": 0,
                "AudioStreamIndex": 1,
                "SubtitleStreamIndex": 2
            }))
            .send()
            .await
            .expect("start ep2")
            .status(),
        204
    );
    assert_eq!(
        app.post_auth("/Sessions/Playing/Progress", &viewer_token)
            .json(&json!({
                "ItemId": ep2.to_string(),
                "PlaySessionId": ps2,
                "PositionTicks": 1_000_000_000i64,
                "AudioStreamIndex": 1,
                "SubtitleStreamIndex": -1
            }))
            .send()
            .await
            .expect("disable subtitles on ep2")
            .status(),
        204
    );
    assert_eq!(
        app.post_auth("/Sessions/Playing/Stopped", &viewer_token)
            .json(&json!({
                "ItemId": ep2.to_string(),
                "PlaySessionId": ps2,
                "PositionTicks": 2_000_000_000i64,
                "AudioStreamIndex": 1,
                "SubtitleStreamIndex": -1
            }))
            .send()
            .await
            .expect("stop ep2")
            .status(),
        204
    );

    // 5. Episode 3 respects remembered disabled subtitle -> DefaultSubtitleStreamIndex is null.
    let ep3_disabled = post_playback_info(
        &app,
        ep3,
        &viewer_token,
        json!({ "UserId": viewer_id.to_string() }),
    )
    .await;
    assert!(
        ep3_disabled["MediaSources"][0]["DefaultSubtitleStreamIndex"].is_null(),
        "Episode 3 must inherit remembered disabled subtitles: {ep3_disabled}"
    );

    // Explicit SubtitleStreamIndex=-1 in PlaybackInfo must not leak into TranscodingUrl.
    let ep3_explicit_off = post_playback_info(
        &app,
        ep3,
        &viewer_token,
        json!({
            "UserId": viewer_id.to_string(),
            "SubtitleStreamIndex": -1,
            "MaxStreamingBitrate": 1_500_000
        }),
    )
    .await;
    assert!(ep3_explicit_off["MediaSources"][0]["DefaultSubtitleStreamIndex"].is_null());
    if let Some(url) = ep3_explicit_off["MediaSources"][0]["TranscodingUrl"].as_str() {
        assert!(
            !url.contains("SubtitleStreamIndex=-1"),
            "TranscodingUrl must not pass SubtitleStreamIndex=-1: {url}"
        );
    }

    // 6. DELETE /Users/{id}/TrackSelections/subtitle clears remembered subtitles while keeping
    //    RememberSubtitleSelections enabled -> Episode 3 falls back to preference rules (index 2).
    let clear_resp = app
        .delete_auth(
            &format!("/Users/{}/TrackSelections/subtitle", viewer_id.simple()),
            &viewer_token,
        )
        .send()
        .await
        .expect("clear subtitle track selections");
    assert_eq!(clear_resp.status(), 204);

    let viewer_after_clear: Value = app
        .get_auth(&format!("/Users/{}", viewer_id.simple()), &viewer_token)
        .send()
        .await
        .expect("GET /Users/{id} after clear")
        .json()
        .await
        .expect("user JSON");
    assert_eq!(
        viewer_after_clear["Configuration"]["RememberSubtitleSelections"],
        json!(true),
        "Clearing saved track selections must not disable RememberSubtitleSelections"
    );

    let ep3_after_clear = post_playback_info(
        &app,
        ep3,
        &viewer_token,
        json!({ "UserId": viewer_id.to_string() }),
    )
    .await;
    assert_eq!(
        ep3_after_clear["MediaSources"][0]["DefaultSubtitleStreamIndex"],
        json!(2),
        "Episode 3 must fall back to Simplified bilingual ASS (index 2) after clear: {ep3_after_clear}"
    );

    // 7. PlaybackInfo with IsPlayback=true + explicit SubtitleStreamIndex persists semantic memory too.
    let ep1_is_playback = post_playback_info(
        &app,
        ep1,
        &viewer_token,
        json!({
            "UserId": viewer_id.to_string(),
            "IsPlayback": true,
            "SubtitleStreamIndex": 4
        }),
    )
    .await;
    assert_eq!(
        ep1_is_playback["MediaSources"][0]["DefaultSubtitleStreamIndex"],
        json!(4)
    );
    let ep2_from_playback_info = post_playback_info(
        &app,
        ep2,
        &viewer_token,
        json!({ "UserId": viewer_id.to_string() }),
    )
    .await;
    assert_eq!(
        ep2_from_playback_info["MediaSources"][0]["DefaultSubtitleStreamIndex"],
        json!(2),
        "IsPlayback=true PlaybackInfo must persist semantic selection for Episode 2: {ep2_from_playback_info}"
    );

    // Cleanup global settings and test fixtures.
    restore_global_track_preferences(&app, &pool, &admin_token).await;
    emby_db::repo::libraries::delete(&pool, library_id)
        .await
        .expect("cleanup library");
    emby_db::repo::users::delete(&pool, viewer_id)
        .await
        .expect("cleanup viewer");
    emby_db::repo::users::delete(&pool, admin_id)
        .await
        .expect("cleanup admin");
}

/// Echoing server-computed default tracks or `-1` when no subtitle matched on
/// Episode 1 via `PlaybackInfo(IsPlayback=true)` or `/Sessions/Playing` must
/// never pollute series track memory and suppress subtitle auto-selection on
/// Episode 2.
#[tokio::test]
#[ignore = "requires running PostgreSQL (run with --include-ignored)"]
async fn test_echoed_default_and_disabled_subtitle_do_not_pollute_series_memory() {
    let _guard = global_config_lock().lock().await;
    let app = TestApp::spawn().await;
    let pool = test_pool().await;
    let suffix = &Uuid::new_v4().simple().to_string()[..8];

    let (admin_id, admin_token, _admin_sess) = app
        .create_and_login_user(&pool, &format!("echo_admin_{suffix}"), true)
        .await;
    let (viewer_id, viewer_token, _viewer_sess) = app
        .create_and_login_user(&pool, &format!("echo_viewer_{suffix}"), false)
        .await;

    assert_eq!(
        app.post_auth("/System/Configuration", &admin_token)
            .json(&json!({
                "PlaybackTrackPreferences": default_playback_track_preferences_json()
            }))
            .send()
            .await
            .expect("set default track preferences")
            .status(),
        204
    );

    let library_id = insert_test_library(&pool, &format!("TrackEchoLib_{suffix}"), "tvshows").await;
    let (series_id, episodes) = insert_test_series_and_episodes(
        &pool,
        library_id,
        &format!("EchoSeries_{suffix}"),
        unique_tmdb_id(),
        14_400_000_000,
        &[(1, 1, "Episode 1"), (1, 2, "Episode 2")],
    )
    .await;
    let [ep1, ep2] = [episodes[0], episodes[1]];
    let dir = format!("/media/trackecho_{suffix}");

    // Episode 1 has NO matching Chinese subtitle (only English) -> Smart returns DefaultSubtitleStreamIndex: null.
    let ep1_streams = json!([
        { "Index": 0, "Type": "Video", "Codec": "hevc", "Width": 1920, "Height": 1080 },
        { "Index": 1, "Type": "Audio", "Codec": "flac", "Language": "jpn", "Title": "Japanese", "IsDefault": true },
        {
            "Index": 2,
            "Type": "Subtitle",
            "Codec": "subrip",
            "Language": "eng",
            "Title": "English",
            "IsExternal": true,
            "IsTextSubtitleStream": true,
            "Path": format!("{dir}/Show.S01E01.eng.srt")
        }
    ]);
    sqlx::query(
        "UPDATE media_versions SET path = $2, media_streams = $3, container = 'mkv', size = 500000000 WHERE id = $1",
    )
    .bind(ep1)
    .bind(format!("{dir}/Show.S01E01.mkv"))
    .bind(&ep1_streams)
    .execute(&pool)
    .await
    .expect("update ep1 streams");

    // Episode 2 has Japanese audio + external zh-hans-bilingual ASS.
    let ep2_streams = json!([
        { "Index": 0, "Type": "Video", "Codec": "hevc", "Width": 1920, "Height": 1080 },
        { "Index": 1, "Type": "Audio", "Codec": "flac", "Language": "jpn", "Title": "Japanese", "IsDefault": true },
        {
            "Index": 2,
            "Type": "Subtitle",
            "Codec": "ass",
            "Language": "chi",
            "Title": "简日双语",
            "IsExternal": true,
            "IsTextSubtitleStream": true,
            "Path": format!("{dir}/Show.S01E02.chs&jpn.ass")
        }
    ]);
    sqlx::query(
        "UPDATE media_versions SET path = $2, media_streams = $3, container = 'mkv', size = 500000000 WHERE id = $1",
    )
    .bind(ep2)
    .bind(format!("{dir}/Show.S01E02.mkv"))
    .bind(&ep2_streams)
    .execute(&pool)
    .await
    .expect("update ep2 streams");

    // 1. Episode 1 PlaybackInfo returns null subtitle.
    let ep1_probe = post_playback_info(
        &app,
        ep1,
        &viewer_token,
        json!({ "UserId": viewer_id.to_string() }),
    )
    .await;
    assert_eq!(
        ep1_probe["MediaSources"][0]["DefaultAudioStreamIndex"],
        json!(1)
    );
    assert!(ep1_probe["MediaSources"][0]["DefaultSubtitleStreamIndex"].is_null());

    // 2. Client echoes IsPlayback=true + AudioStreamIndex=1 + SubtitleStreamIndex=-1 on Episode 1
    //    and reports the same initial tracks via /Sessions/Playing.
    let ep1_play = post_playback_info(
        &app,
        ep1,
        &viewer_token,
        json!({
            "UserId": viewer_id.to_string(),
            "IsPlayback": true,
            "AudioStreamIndex": 1,
            "SubtitleStreamIndex": -1
        }),
    )
    .await;
    assert!(ep1_play["MediaSources"][0]["DefaultSubtitleStreamIndex"].is_null());

    let ps1 = format!("ps-echo-ep1-{suffix}");
    assert_eq!(
        app.post_auth("/Sessions/Playing", &viewer_token)
            .json(&json!({
                "ItemId": ep1.to_string(),
                "PlaySessionId": ps1,
                "PositionTicks": 0,
                "AudioStreamIndex": 1,
                "SubtitleStreamIndex": -1
            }))
            .send()
            .await
            .expect("start ep1")
            .status(),
        204
    );
    assert_eq!(
        app.post_auth("/Sessions/Playing/Stopped", &viewer_token)
            .json(&json!({
                "ItemId": ep1.to_string(),
                "PlaySessionId": ps1,
                "PositionTicks": 500_000_000i64,
                "AudioStreamIndex": 1,
                "SubtitleStreamIndex": -1
            }))
            .send()
            .await
            .expect("stop ep1")
            .status(),
        204
    );

    let saved_after_ep1 =
        emby_db::repo::track_selections::get_for_playback(&pool, viewer_id, ep1, Some(series_id))
            .await
            .expect("query track selections after ep1");
    assert!(
        saved_after_ep1.is_empty(),
        "Echoed defaults on Episode 1 must not write user_track_selections: {saved_after_ep1:?}"
    );

    // 3. Episode 2 MUST still auto-select zh-hans-bilingual.ass (index 2), NOT null.
    let ep2_info = post_playback_info(
        &app,
        ep2,
        &viewer_token,
        json!({ "UserId": viewer_id.to_string() }),
    )
    .await;
    assert_eq!(
        ep2_info["MediaSources"][0]["DefaultSubtitleStreamIndex"],
        json!(2),
        "Episode 2 must still auto-select zh-hans-bilingual ASS after Episode 1 echoed -1: {ep2_info}"
    );

    // 4. Echoing Episode 2's auto-selected defaults (audio 1, subtitle 2) must also not freeze into DB.
    let ep2_play = post_playback_info(
        &app,
        ep2,
        &viewer_token,
        json!({
            "UserId": viewer_id.to_string(),
            "IsPlayback": true,
            "AudioStreamIndex": 1,
            "SubtitleStreamIndex": 2
        }),
    )
    .await;
    assert_eq!(
        ep2_play["MediaSources"][0]["DefaultSubtitleStreamIndex"],
        json!(2)
    );

    let ps2 = format!("ps-echo-ep2-{suffix}");
    assert_eq!(
        app.post_auth("/Sessions/Playing", &viewer_token)
            .json(&json!({
                "ItemId": ep2.to_string(),
                "PlaySessionId": ps2,
                "PositionTicks": 0,
                "AudioStreamIndex": 1,
                "SubtitleStreamIndex": 2
            }))
            .send()
            .await
            .expect("start ep2")
            .status(),
        204
    );
    let saved_after_ep2 =
        emby_db::repo::track_selections::get_for_playback(&pool, viewer_id, ep2, Some(series_id))
            .await
            .expect("query track selections after ep2");
    assert!(
        saved_after_ep2.is_empty(),
        "Echoed auto-selected defaults on Episode 2 must not write user_track_selections: {saved_after_ep2:?}"
    );

    // Cleanup global settings and test fixtures.
    restore_global_track_preferences(&app, &pool, &admin_token).await;
    emby_db::repo::libraries::delete(&pool, library_id)
        .await
        .expect("cleanup library");
    emby_db::repo::users::delete(&pool, viewer_id)
        .await
        .expect("cleanup viewer");
    emby_db::repo::users::delete(&pool, admin_id)
        .await
        .expect("cleanup admin");
}
