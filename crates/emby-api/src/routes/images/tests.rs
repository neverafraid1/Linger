use super::*;
use crate::state::{CachedRenderedImage, SharedRenderError};
use emby_db::models::ImageRow;
use image::GenericImageView;
use std::time::{Duration, Instant};
use tokio::sync::oneshot;
use tokio::time::timeout;

#[test]
fn only_backdrops_expose_an_image_index_in_image_info() {
    assert!(image_info_includes_index("Backdrop"));
    assert!(image_info_includes_index("backdrop"));
    assert!(!image_info_includes_index("Primary"));
    assert!(!image_info_includes_index("Logo"));
}

#[test]
fn missing_item_primary_matches_reference_emby_status() {
    let response = missing_image_response("0", "Primary", true);
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[test]
fn missing_item_backdrop_matches_reference_emby_status() {
    let response = missing_image_response("0", "Backdrop", true);
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[test]
fn missing_library_primary_is_not_treated_as_an_item_error() {
    let response = missing_image_response("0", "Primary", true);
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[test]
fn missing_season_primary_matches_reference_emby_not_found() {
    let response =
        missing_owned_image_response_for_type("Item", Some("Season"), "393913", "Primary", true);
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[test]
fn missing_episode_primary_keeps_reference_emby_null_response() {
    let response =
        missing_owned_image_response_for_type("Item", Some("Episode"), "347977", "Primary", true);
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
}

#[test]
fn missing_collection_primary_keeps_reference_emby_null_response() {
    let response = missing_owned_image_response_for_type("Collection", None, "0", "Primary", true);
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
}

fn test_jpeg(width: u32, height: u32) -> Vec<u8> {
    // Mix smooth gradients, sharp edges and fine grain for the resize workload.
    let mut seed = 12345_u32;
    let image = image::RgbImage::from_fn(width, height, |x, y| {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let grain = (seed >> 27) as u8;
        let light = (x * 180 / width) as u8;
        let shade = (y * 180 / height) as u8;
        let accent = if (x + y / 2) % width < width / 4 {
            80
        } else {
            0
        };
        image::Rgb([light + grain, shade + grain, 64 + accent + grain])
    });
    let mut output = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut output, 90)
        .encode_image(&image::DynamicImage::ImageRgb8(image))
        .unwrap();
    output
}

fn render_test_state(root: &FsPath) -> ApiState {
    use emby_core::{config::AppConfig, state::AppState};
    use emby_media::transcode::TranscodeManager;
    use std::sync::Arc;

    let config = AppConfig {
        database_url: "postgres://localhost/unused".into(),
        database_max_connections: 1,
        redis_url: None,
        redis_key_prefix: "test".into(),
        server_host: "127.0.0.1".into(),
        server_port: 0,
        ffmpeg_path: "ffmpeg".into(),
        ffprobe_path: "ffprobe".into(),
        transcode_dir: root.into(),
        cache_dir: root.into(),
        config_dir: root.into(),
        data_dir: root.into(),
        server_id: "render-test".into(),
        web_dir: None,
    };
    let pool = emby_db::PgPool::connect_lazy(&config.database_url).unwrap();
    let transcode = TranscodeManager::new(config.ffmpeg_path.clone(), config.transcode_dir.clone());
    let (tx, _rx) = tokio::sync::mpsc::channel(1);
    let (app, _, _) = AppState::new(pool, config, tx, None);
    ApiState::new(app, Arc::new(transcode))
        .with_rendered_image_memory_cache_budget(64 * 1024 * 1024)
}

fn jpeg_plan(width: u32, height: u32, max_width: u32) -> RenderPlan {
    let query = ImageQuery {
        max_width: Some(max_width),
        ..Default::default()
    };
    plan_render(Some((width, height)), "image/jpeg", &query).unwrap()
}

async fn published_bytes(path: &FsPath) -> Vec<u8> {
    timeout(Duration::from_secs(5), async {
        loop {
            match tokio::fs::read(path).await {
                Ok(data) => return data,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                Err(error) => panic!("Cannot read rendered image: {error}"),
            }
        }
    })
    .await
    .unwrap()
}

async fn cached_jpeg(state: &ApiState, key: &str) -> CachedRenderedImage {
    let hit = render_or_fetch_cached_variant(
        state,
        Uuid::nil(),
        key.to_owned(),
        "image/jpeg",
        true,
        None,
        || panic!("cache hit must not start a second render"),
    )
    .await
    .unwrap();
    let CachedVariantHit::Bytes(image) = hit else {
        panic!("GET must return bytes");
    };
    image
}

#[tokio::test]
async fn render_leader_rechecks_memory_before_waiting_for_a_permit() {
    let root = tempfile::tempdir().unwrap();
    let state = render_test_state(root.path());
    state.set_image_render_concurrency(1);
    let _permit = state.acquire_image_render_permit().await.unwrap();
    let key = canonical_v2_cache_key("published", jpeg_plan(16, 16, 8)).unwrap();
    let request = cached_jpeg(&state, &key);
    tokio::pin!(request);
    // The initial RAM lookup missed. On this single-threaded runtime the
    // spawned leader cannot run until we yield back to the executor.
    assert!(futures_util::poll!(request.as_mut()).is_pending());
    let cached = CachedRenderedImage {
        bytes: test_jpeg(8, 8).into(),
        mime: "image/jpeg",
    };
    assert!(state.insert_cached_rendered_image(key.clone(), cached.clone()));
    let hit = timeout(Duration::from_secs(5), request).await.unwrap();
    assert_eq!(hit.bytes.as_ptr(), cached.bytes.as_ptr());
}

#[cfg(unix)]
#[tokio::test]
async fn rendered_cache_lookup_errors_preserve_the_failure_for_head_and_get() {
    let root = tempfile::tempdir().unwrap();
    let state = render_test_state(root.path());
    let key = canonical_v2_cache_key("blocked", jpeg_plan(16, 16, 8)).unwrap();
    tokio::fs::write(root.path().join("images"), b"not a directory")
        .await
        .unwrap();
    for include_body in [false, true] {
        let result = render_or_fetch_cached_variant(
            &state,
            Uuid::nil(),
            key.clone(),
            "image/jpeg",
            include_body,
            None,
            || panic!("a storage failure must not start a render"),
        )
        .await;
        assert!(matches!(
            result,
            Err(SharedRenderError::Unavailable {
                kind: std::io::ErrorKind::NotADirectory,
                ..
            })
        ));
        assert!(state.get_cached_rendered_image(&key).is_none());
    }
}

#[tokio::test]
async fn cancelled_request_keeps_permit_until_blocking_render_finishes() {
    let root = tempfile::tempdir().unwrap();
    let state = render_test_state(root.path());
    state.set_image_render_concurrency(1);
    let plan = jpeg_plan(16, 16, 8);
    let key = canonical_v2_cache_key("permit", plan).unwrap();
    let path = rendered_image_cache_path(&state, &key);
    let (started, entered) = oneshot::channel();
    let (resume, paused) = oneshot::channel();
    let (finished, mut completion) = oneshot::channel();
    let request_state = state.clone();
    let request = tokio::spawn(async move {
        render_or_fetch_cached_variant(
            &request_state,
            Uuid::nil(),
            key,
            "image/jpeg",
            true,
            None,
            move || {
                started.send(()).unwrap();
                paused.blocking_recv().unwrap();
                let result = render_bytes_with_plan(test_jpeg(16, 16), "image/jpeg", plan);
                finished.send(result.is_ok()).unwrap();
                result
            },
        )
        .await
    });
    entered.await.unwrap();
    request.abort();
    assert!(request.await.unwrap_err().is_cancelled());

    // Poll the competing request while the blocking worker is still paused.
    let next = state.acquire_image_render_permit();
    tokio::pin!(next);
    assert!(futures_util::poll!(next.as_mut()).is_pending());
    resume.send(()).unwrap();
    let _next_permit = timeout(Duration::from_secs(5), next)
        .await
        .unwrap()
        .unwrap();
    assert!(completion.try_recv().unwrap());
    assert!(!published_bytes(&path).await.is_empty());
}

#[tokio::test]
async fn cancelled_render_publishes_to_memory_lru_and_disk_for_returning_scroll() {
    let root = tempfile::tempdir().unwrap();
    let state = render_test_state(root.path());
    let source = root.path().join("poster.jpg");
    tokio::fs::write(&source, test_jpeg(200, 300))
        .await
        .unwrap();
    let plan = jpeg_plan(200, 300, 100);
    let key = canonical_v2_cache_key("poster", plan).unwrap();
    assert!(key.starts_with("v2_") && key.ends_with(".jpg"));
    let path = root.path().join("images").join("rendered").join(&key);
    let (started, entered) = oneshot::channel();
    let (resume, paused) = oneshot::channel();
    let request_state = state.clone();
    let request_key = key.clone();
    let poster = source.clone();
    let request = tokio::spawn(async move {
        render_or_fetch_cached_variant(
            &request_state,
            Uuid::nil(),
            request_key,
            "image/jpeg",
            true,
            Some(poster.clone()),
            move || {
                started.send(()).unwrap();
                paused.blocking_recv().unwrap();
                let bytes = read_image_source_for_render_blocking(&poster)?;
                render_bytes_with_plan(bytes, "image/jpeg", plan)
            },
        )
        .await
    });
    entered.await.unwrap();
    request.abort();
    assert!(request.await.unwrap_err().is_cancelled());
    resume.send(()).unwrap();

    let disk = published_bytes(&path).await;
    let cached = state.get_cached_rendered_image(&key).unwrap();
    assert_eq!(cached.bytes, disk);
    assert_eq!(
        image::load_from_memory(&disk).unwrap().dimensions(),
        (100, 150)
    );
    tokio::fs::remove_file(source).await.unwrap();
    tokio::fs::remove_file(path).await.unwrap();
    let returning = cached_jpeg(&state, &key).await;
    assert_eq!(returning, cached);
    assert_eq!(returning.bytes.as_ptr(), cached.bytes.as_ptr());
}

#[tokio::test]
async fn oversized_variant_stays_shared_during_disk_write_and_skips_memory_lru() {
    let root = tempfile::tempdir().unwrap();
    let state = render_test_state(root.path());
    let key = canonical_v2_cache_key("backdrop", jpeg_plan(7680, 4320, 3840)).unwrap();
    let path = rendered_image_cache_path(&state, &key);
    // Occupy all eight write slots so the second GET must join the published job.
    let mut permits = Vec::new();
    for _ in 0..8 {
        permits.push(
            state
                .acquire_rendered_image_disk_write_permit()
                .await
                .unwrap(),
        );
    }
    let first = timeout(
        Duration::from_secs(5),
        render_or_fetch_cached_variant(
            &state,
            Uuid::nil(),
            key.clone(),
            "image/jpeg",
            true,
            None,
            || Ok((vec![42; 600 * 1024], "image/jpeg")),
        ),
    )
    .await
    .unwrap()
    .unwrap();
    let CachedVariantHit::Bytes(first) = first else {
        panic!("GET must return bytes");
    };
    assert!(state.get_cached_rendered_image(&key).is_none());
    assert!(!tokio::fs::try_exists(&path).await.unwrap());
    let second = cached_jpeg(&state, &key).await;
    assert_eq!(second.bytes.as_ptr(), first.bytes.as_ptr());
    drop(permits);
    let disk = published_bytes(&path).await;
    assert_eq!(first.bytes, disk);

    // A fresh state shares only the disk cache with the original owner.
    let fresh = render_test_state(root.path());
    let head = render_or_fetch_cached_variant(
        &fresh,
        Uuid::nil(),
        key.clone(),
        "image/jpeg",
        false,
        None,
        || panic!("HEAD must use metadata"),
    )
    .await
    .unwrap();
    assert!(matches!(
        head,
        CachedVariantHit::HeadOnly {
            content_length,
            mime: "image/jpeg"
        } if content_length == first.bytes.len() as u64
    ));
    assert_eq!(cached_jpeg(&fresh, &key).await, first);
    assert!(fresh.get_cached_rendered_image(&key).is_none());
}

#[tokio::test]
async fn saturated_disk_queue_publishes_the_render_and_releases_the_job() {
    let root = tempfile::tempdir().unwrap();
    let state = render_test_state(root.path());
    let key = canonical_v2_cache_key("saturated", jpeg_plan(16, 16, 8)).unwrap();
    let path = rendered_image_cache_path(&state, &key);
    let _permits: Vec<_> = (0..16)
        .map(|_| {
            state
                .try_acquire_rendered_image_disk_write_queue_permit()
                .unwrap()
        })
        .collect();
    assert!(
        state
            .try_acquire_rendered_image_disk_write_queue_permit()
            .is_none()
    );

    let hit = timeout(
        Duration::from_secs(5),
        render_or_fetch_cached_variant(
            &state,
            Uuid::nil(),
            key.clone(),
            "image/jpeg",
            true,
            None,
            || Ok((test_jpeg(8, 8), "image/jpeg")),
        ),
    )
    .await
    .unwrap()
    .unwrap();
    let CachedVariantHit::Bytes(rendered) = hit else {
        panic!("GET must return the rendered bytes");
    };
    assert_eq!(state.get_cached_rendered_image(&key), Some(rendered));
    assert_eq!(state.inflight_render_queued_waiters(&key), None);
    assert!(!tokio::fs::try_exists(path).await.unwrap());
}

#[test]
fn remote_person_download_key_coalesces_by_source_identity_not_variant() {
    let remote = RemotePortrait {
        identity_key: Some("actor".into()),
        image_path: None,
        image_url: "https://example.com/actor.jpg".into(),
        primary_image_tag: None,
    };
    let keys = |portrait: &RemotePortrait, query: &str| {
        let q = serde_urlencoded::from_str(query).unwrap();
        let plan = plan_render(Some((1000, 1500)), "image/jpeg", &q).unwrap();
        (
            remote_person_download_key(portrait),
            canonical_v2_cache_key("actor", plan).unwrap(),
        )
    };
    let (source, small) = keys(&remote, "maxWidth=360");
    let mut other = RemotePortrait {
        image_path: Some("missing.jpg".into()),
        primary_image_tag: Some("stale".into()),
        ..remote
    };
    let (same_source, large) = keys(&other, "maxWidth=480");
    assert_ne!(small, large);
    assert_eq!(source, same_source);
    other.identity_key = Some("other".into());
    assert_ne!(remote_person_download_key(&other), source);
    other.identity_key = Some("actor".into());
    other.image_url.push_str("?revision=2");
    assert_ne!(remote_person_download_key(&other), source);
}

#[tokio::test]
async fn poster_wall_100_poster_simd_cold_and_warm_memory_lru_benchmark() {
    use std::hint::black_box;

    let root = tempfile::tempdir().unwrap();
    let state = render_test_state(root.path());
    // `fast_image_resize::Resizer::resize` is generic over `IntoImageView`, so
    // it monomorphizes at the caller crate's `opt-level` (`opt-level = 0` in
    // debug tests vs `opt-level = 3` in release builds), whereas
    // `image::DynamicImage::resize` is non-generic and compiled inside `image`
    // at `opt-level = 3`. Keep debug CI runs fast while verifying full 100x
    // 1000x1500 SIMD vs scalar throughput under `--release`.
    let (src_w, src_h, target_w, cold_iterations) = if cfg!(debug_assertions) {
        (320_u32, 480_u32, 120_u32, 4_u8)
    } else {
        (1000_u32, 1500_u32, 360_u32, 100_u8)
    };
    let mut source = image::load_from_memory(&test_jpeg(src_w, src_h)).unwrap();
    assert_eq!(source.color(), image::ColorType::Rgb8);
    let plan = jpeg_plan(src_w, src_h, target_w);
    let RenderPlan::Resize {
        geometry,
        format,
        jpeg_quality,
    } = plan
    else {
        panic!("poster must need resizing");
    };
    let ResizeGeometry::Fit {
        width: dst_w,
        height: dst_h,
    } = geometry
    else {
        panic!("maxWidth poster plan must use Fit geometry");
    };
    let mut scalar = Duration::ZERO;
    let mut simd = Duration::ZERO;
    let mut posters = Vec::with_capacity(100);
    // Time the two Lanczos3 kernels on identical decoded RGB pixels. Keep
    // cloning, JPEG coding, and cache population outside both timed sections.
    for i in 0..cold_iterations {
        // Give each poster a distinct stripe so a wrong cache hit is detectable.
        let stripe = image::Rgb([i * 2, 32, 220]);
        for pixel in source.as_mut_rgb8().unwrap().pixels_mut().take(16_000) {
            *pixel = stripe;
        }
        let input = source.clone();
        let start = Instant::now();
        let baseline = black_box(input.resize(dst_w, dst_h, image::imageops::FilterType::Lanczos3));
        scalar += start.elapsed();
        let start = Instant::now();
        let resized = black_box(resize_dynamic_image(input, geometry).unwrap());
        simd += start.elapsed();
        assert_eq!(resized.dimensions(), (dst_w, dst_h));
        assert_eq!(baseline.dimensions(), resized.dimensions());

        let key = canonical_v2_cache_key(&format!("poster-{i}"), plan).unwrap();
        let (bytes, mime) = encode_dynamic_image(&resized, format, jpeg_quality).unwrap();
        let cached = CachedRenderedImage {
            bytes: bytes.into(),
            mime,
        };
        assert!(state.insert_cached_rendered_image(key.clone(), cached.clone()));
        posters.push((key, cached));
    }
    for i in cold_iterations..100 {
        let key = canonical_v2_cache_key(&format!("poster-{i}"), plan).unwrap();
        let template = posters[usize::from(i % cold_iterations)].1.clone();
        assert!(state.insert_cached_rendered_image(key.clone(), template.clone()));
        posters.push((key, template));
    }

    let start = Instant::now();
    for (key, expected) in &posters {
        let hit = cached_jpeg(&state, key).await;
        assert_eq!(hit.bytes.as_ptr(), expected.bytes.as_ptr());
        assert_eq!(&hit, expected);
    }
    let warm = start.elapsed();
    eprintln!(
        "{cold_iterations} RGB JPEG posters {src_w}x{src_h} -> {dst_w}x{dst_h}: \
         scalar {scalar:?}, SIMD {simd:?}, 100 warm LRU {warm:?} ({:?}/hit)",
        warm / 100
    );
    #[cfg(not(debug_assertions))]
    assert!(simd < scalar, "SIMD {simd:?}, scalar {scalar:?}");
    assert!(warm / 100 < Duration::from_millis(1));
}

fn stored_poster(path: &FsPath) -> ImageRow {
    ImageRow {
        id: 1,
        item_id: 2,
        owner_type: Some("Entity".into()),
        image_type: "Primary".into(),
        image_index: 0,
        path: path.to_string_lossy().into_owned(),
        tag: "poster".into(),
        width: None,
        height: None,
        size: None,
        format: Some("jpg".into()),
    }
}

#[tokio::test]
async fn missing_render_leader_allows_another_owner_to_retry_its_valid_source() {
    let root = tempfile::tempdir().unwrap();
    let state = render_test_state(root.path());
    let bytes = test_jpeg(32, 48);
    let valid_path = root.path().join("valid.jpg");
    tokio::fs::write(&valid_path, &bytes).await.unwrap();
    let missing = ImageRow {
        tag: emby_metadata::images::image_content_tag(&bytes),
        width: Some(32),
        height: Some(48),
        ..stored_poster(&root.path().join("missing.jpg"))
    };
    let valid = ImageRow {
        id: 3,
        item_id: 4,
        path: valid_path.to_string_lossy().into_owned(),
        ..missing.clone()
    };
    let q = ImageQuery {
        max_width: Some(16),
        ..Default::default()
    };
    let headers = HeaderMap::new();
    let key = canonical_v2_cache_key(&missing.tag, jpeg_plan(32, 48, 16)).unwrap();

    // Hold the only render slot until the missing owner leads and both
    // requests are waiting on that exact job.
    state.set_image_render_concurrency(1);
    let permit = state.acquire_image_render_permit().await.unwrap();
    let wait_for = async |count| {
        while state.inflight_render_queued_waiters(&key) != Some(count) {
            tokio::task::yield_now().await;
        }
    };
    let (leader, follower, ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(
            serve_stored_image_row(&state, Uuid::nil(), &missing, &q, &headers, true),
            async {
                wait_for(1).await;
                serve_stored_image_row(&state, Uuid::nil(), &valid, &q, &headers, true).await
            },
            async {
                wait_for(2).await;
                drop(permit);
            }
        )
    })
    .await
    .unwrap();
    assert!(matches!(leader, StoredImageOutcome::Missing));
    let StoredImageOutcome::Served(response) = follower else {
        panic!("the follower's row must be retained");
    };
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap();
    assert_eq!(
        image::load_from_memory(&bytes).unwrap().dimensions(),
        (16, 24)
    );
    let disk_path = rendered_image_cache_path(&state, &key);
    assert_eq!(bytes, published_bytes(&disk_path).await);
}

#[cfg(unix)]
#[tokio::test]
async fn non_regular_sources_are_missing_even_with_a_stored_size() {
    let root = tempfile::tempdir().unwrap();
    let state = render_test_state(root.path());
    let socket = root.path().join("image.sock");
    let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    for path in [root.path(), socket.as_path(), FsPath::new("/dev/null")] {
        let row = ImageRow {
            size: Some(100),
            ..stored_poster(path)
        };
        let outcome = serve_stored_image_row(
            &state,
            Uuid::nil(),
            &row,
            &ImageQuery::default(),
            &HeaderMap::new(),
            true,
        )
        .await;
        assert!(matches!(outcome, StoredImageOutcome::Missing));
        let error = read_image_source_for_render_blocking(path).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
    }
}

#[tokio::test]
async fn stored_image_uses_disk_then_memory_and_original_304_without_source() {
    let root = tempfile::tempdir().unwrap();
    let state = render_test_state(root.path());
    let mut row = stored_poster(&root.path().join("absent.jpg"));
    row.width = Some(200);
    row.height = Some(300);
    let q = ImageQuery {
        max_width: Some(100),
        tag: Some(row.tag.clone()),
        ..Default::default()
    };
    let plan = jpeg_plan(200, 300, 100);
    let key = canonical_v2_cache_key(&row.tag, plan).unwrap();
    let path = rendered_image_cache_path(&state, &key);
    tokio::fs::create_dir_all(path.parent().unwrap())
        .await
        .unwrap();
    let encoded = test_jpeg(100, 150);
    tokio::fs::write(&path, &encoded).await.unwrap();
    let mut headers = HeaderMap::new();
    let user = Uuid::nil();

    for include_body in [false, true] {
        let outcome = serve_stored_image_row(&state, user, &row, &q, &headers, include_body).await;
        let StoredImageOutcome::Served(response) = outcome else {
            panic!("cached variant must be served without probing the original");
        };
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[header::CONTENT_LENGTH].to_str().unwrap(),
            encoded.len().to_string()
        );
        assert_eq!(
            response.headers()[header::ETAG].to_str().unwrap(),
            quoted_etag(&effective_etag_tag(&row.tag, plan))
        );
        let bytes = axum::body::to_bytes(response.into_body(), encoded.len())
            .await
            .unwrap();
        if include_body {
            assert_eq!(bytes, encoded);
            assert_eq!(state.get_cached_rendered_image(&key).unwrap().bytes, bytes);
        } else {
            assert!(bytes.is_empty());
            assert!(state.get_cached_rendered_image(&key).is_none());
        }
    }
    tokio::fs::remove_file(path).await.unwrap();
    assert_eq!(cached_jpeg(&state, &key).await.bytes, encoded);

    headers.insert(header::IF_NONE_MATCH, r#"W/"poster""#.parse().unwrap());
    let original = ImageQuery::default();
    let outcome = serve_stored_image_row(&state, user, &row, &original, &headers, true).await;
    let StoredImageOutcome::Served(response) = outcome else {
        panic!("a matching validator should skip opening the original");
    };
    assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
    assert_eq!(
        response.headers()[header::CACHE_CONTROL],
        IMAGE_CACHE_CONTROL_REVALIDATE
    );
}

#[tokio::test]
async fn truncated_webp_header_returns_render_failure_and_retains_the_row() {
    let root = tempfile::tempdir().unwrap();
    let state = render_test_state(root.path());
    let path = root.path().join("truncated.webp");
    tokio::fs::write(&path, b"RIFF\x20\x00\x00\x00WEBPVP8 ")
        .await
        .unwrap();
    let row = ImageRow {
        format: Some("webp".into()),
        ..stored_poster(&path)
    };
    let q = ImageQuery {
        max_width: Some(100),
        ..Default::default()
    };
    let outcome =
        serve_stored_image_row(&state, Uuid::nil(), &row, &q, &HeaderMap::new(), true).await;
    let StoredImageOutcome::Served(response) = outcome else {
        panic!("a truncated header must not trigger cleanup");
    };
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = axum::body::to_bytes(response.into_body(), 1024)
        .await
        .unwrap();
    assert_eq!(body, "Failed to render image");
    assert!(state.cached_image_dimensions(&row.tag).is_none());
}

#[tokio::test]
async fn legacy_header_errors_preserve_corrupt_and_unavailable_references() {
    let root = tempfile::tempdir().unwrap();
    let state = render_test_state(root.path());
    let file = root.path().join("broken.jpg");
    tokio::fs::write(&file, b"invalid image").await.unwrap();
    let q = ImageQuery {
        max_width: Some(100),
        ..Default::default()
    };
    let headers = HeaderMap::new();
    for path in [root.path().to_owned(), root.path().join("absent.jpg")] {
        let row = stored_poster(&path);
        let outcome = serve_stored_image_row(&state, Uuid::nil(), &row, &q, &headers, true).await;
        assert!(matches!(outcome, StoredImageOutcome::Missing));
    }
    // An invalid path component produces ENOTDIR, a storage error distinct
    // from a missing file. Neither it nor a bad header authorizes cleanup.
    for (path, expected) in [
        (file.join("poster.jpg"), StatusCode::SERVICE_UNAVAILABLE),
        (file, StatusCode::INTERNAL_SERVER_ERROR),
    ] {
        let row = stored_poster(&path);
        let outcome = serve_stored_image_row(&state, Uuid::nil(), &row, &q, &headers, true).await;
        let StoredImageOutcome::Served(response) = outcome else {
            panic!("an unreadable image must retain its row");
        };
        assert_eq!(response.status(), expected);
        assert!(state.cached_image_dimensions(&row.tag).is_none());
    }
}

#[tokio::test]
async fn failed_renders_are_classified_and_never_cached() {
    use std::io::ErrorKind;

    let root = tempfile::tempdir().unwrap();
    let state = render_test_state(root.path());
    let key = canonical_v2_cache_key("fault", jpeg_plan(200, 300, 100)).unwrap();
    let source = root.path().join("fault.jpg");
    for kind in [
        ErrorKind::NotFound,
        ErrorKind::InvalidData,
        ErrorKind::UnexpectedEof,
        ErrorKind::Other,
        ErrorKind::PermissionDenied,
    ] {
        let error = render_or_fetch_cached_variant(
            &state,
            Uuid::nil(),
            key.clone(),
            "image/jpeg",
            true,
            Some(source.clone()),
            move || Err(image::ImageError::IoError(kind.into())),
        )
        .await
        .unwrap_err();
        match kind {
            ErrorKind::NotFound => assert!(matches!(
                error,
                SharedRenderError::NotFound { source_path: Some(path) } if path == source
            )),
            ErrorKind::PermissionDenied => {
                assert!(matches!(
                    error,
                    SharedRenderError::Unavailable {
                        kind: ErrorKind::PermissionDenied,
                        ..
                    }
                ));
            }
            _ => assert!(matches!(error, SharedRenderError::InvalidData(_))),
        }
        assert!(state.get_cached_rendered_image(&key).is_none());
        assert!(
            !tokio::fs::try_exists(rendered_image_cache_path(&state, &key))
                .await
                .unwrap()
        );
    }
}

#[test]
fn cancelled_validation_keeps_permit_until_blocking_decode_finishes() {
    use emby_app::image_store::ImageStoreContext;

    let root = tempfile::tempdir().unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    runtime.block_on(async {
        let state = render_test_state(root.path());
        state.set_image_render_concurrency(1);
        let body = test_jpeg(16, 16);
        // Hold the sole blocking thread so the real validation task cannot
        // finish before its caller is cancelled, regardless of image size.
        let (started, entered) = oneshot::channel();
        let (resume, paused) = oneshot::channel();
        let worker = tokio::task::spawn_blocking(move || {
            started.send(()).unwrap();
            paused.blocking_recv().unwrap();
        });
        entered.await.unwrap();
        let mut validation = Box::pin(state.validate_image(body.into()));
        assert!(futures_util::poll!(validation.as_mut()).is_pending());
        drop(validation);

        let next = state.acquire_image_render_permit();
        tokio::pin!(next);
        assert!(futures_util::poll!(next.as_mut()).is_pending());
        resume.send(()).unwrap();
        worker.await.unwrap();
        let _permit = tokio::time::timeout(Duration::from_secs(5), next)
            .await
            .unwrap()
            .unwrap();
    });
}

#[test]
fn max_width_preserves_image_aspect_ratio() {
    let query = ImageQuery {
        max_width: Some(100),
        ..Default::default()
    };
    let plan = plan_render(Some((640, 360)), "image/jpeg", &query).unwrap();
    let (rendered, mime) = render_bytes_with_plan(test_jpeg(640, 360), "image/jpeg", plan).unwrap();
    let decoded = image::load_from_memory(&rendered).unwrap();
    assert_eq!(mime, "image/jpeg");
    assert_eq!(decoded.dimensions(), (100, 56));
}

#[test]
fn width_and_height_fill_the_requested_output_box() {
    let query = ImageQuery {
        width: Some(100),
        height: Some(50),
        ..Default::default()
    };
    let plan = plan_render(Some((640, 360)), "image/jpeg", &query).unwrap();
    let (rendered, _) = render_bytes_with_plan(test_jpeg(640, 360), "image/jpeg", plan).unwrap();
    assert_eq!(
        image::load_from_memory(&rendered).unwrap().dimensions(),
        (100, 50)
    );
}

#[test]
fn requested_format_controls_image_mime_and_encoding() {
    let query = ImageQuery {
        max_width: Some(100),
        format: Some("png".into()),
        ..Default::default()
    };
    let plan = plan_render(Some((640, 360)), "image/jpeg", &query).unwrap();
    let (rendered, mime) = render_bytes_with_plan(test_jpeg(640, 360), "image/jpeg", plan).unwrap();
    let decoded = image::load_from_memory(&rendered).unwrap();
    assert_eq!(mime, "image/png");
    assert_eq!(decoded.dimensions(), (100, 56));
}

#[test]
fn zero_dimensions_and_unknown_format_leave_the_original_image_untouched() {
    let source = test_jpeg(640, 360);
    let query = ImageQuery {
        max_width: Some(0),
        width: Some(0),
        quality: Some(0),
        format: Some("not-a-format".into()),
        ..Default::default()
    };
    let plan = plan_render(Some((640, 360)), "image/jpeg", &query).unwrap();
    assert_eq!(plan, RenderPlan::Original);
    let (rendered, mime) = render_bytes_with_plan(source.clone(), "image/jpeg", plan).unwrap();
    assert_eq!(rendered, source);
    assert_eq!(mime, "image/jpeg");
}

#[test]
fn if_none_match_uses_emby_style_quoted_etag_and_returns_not_modified() {
    let mut headers = HeaderMap::new();
    headers.insert(header::IF_NONE_MATCH, "\"image-tag\"".parse().unwrap());
    let response = not_modified_image_response_with_cache_control(
        &headers,
        "image-tag",
        IMAGE_CACHE_CONTROL_IMMUTABLE,
    )
    .unwrap();
    assert_eq!(
        response.headers()[header::CACHE_CONTROL],
        IMAGE_CACHE_CONTROL_IMMUTABLE
    );
    assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
    assert_eq!(
        response.headers().get(header::ETAG).unwrap(),
        "\"image-tag\""
    );
}

#[test]
fn image_query_accepts_emby_case_insensitive_parameter_spellings() {
    for query in [
        "MaxHeight=48&Quality=80",
        "maxHeight=48&quality=80",
        "maxheight=48&QUALITY=80",
    ] {
        let parsed: ImageQuery = serde_urlencoded::from_str(query).unwrap();
        assert_eq!(parsed.max_height, Some(48));
        assert_eq!(parsed.quality, Some(80));
    }
}

#[test]
fn path_and_query_tags_must_all_match_for_immutable_caching() {
    for (path, query, expected) in [
        ("current", "tag=old", IMAGE_CACHE_CONTROL_REVALIDATE),
        ("old", "tag=current", IMAGE_CACHE_CONTROL_REVALIDATE),
        (" current ", "tag=current", IMAGE_CACHE_CONTROL_IMMUTABLE),
        (" current ", "", IMAGE_CACHE_CONTROL_IMMUTABLE),
        ("  ", "tag=current", IMAGE_CACHE_CONTROL_IMMUTABLE),
        ("  ", "", IMAGE_CACHE_CONTROL_REVALIDATE),
    ] {
        let q: ImageQuery = serde_urlencoded::from_str(query).unwrap();
        let query_tag = q.tag.clone();
        let q = q.with_path_options(path.into(), "jpg".into(), "100".into(), "0".into());
        assert_eq!(q.tag, query_tag);
        assert_eq!(
            q.path_tag.as_deref(),
            Some(path.trim()).filter(|s| !s.is_empty())
        );
        assert_eq!(image_cache_control_for_query(&q, "current"), expected);
    }
}

#[test]
fn remote_image_ip_filter_blocks_local_and_reserved_networks() {
    for address in [
        "127.0.0.1",
        "10.0.0.1",
        "172.16.1.1",
        "192.168.1.1",
        "169.254.169.254",
        "100.64.0.1",
        "192.0.2.1",
        "::1",
        "fd00::1",
        "fe80::1",
        "::ffff:127.0.0.1",
    ] {
        assert!(
            validate_remote_ip(address.parse().unwrap()).is_err(),
            "{address} must be rejected"
        );
    }
}

#[test]
fn remote_image_ip_filter_accepts_public_addresses() {
    for address in ["1.1.1.1", "8.8.8.8", "2606:4700:4700::1111"] {
        assert!(
            validate_remote_ip(address.parse().unwrap()).is_ok(),
            "{address} must be accepted"
        );
    }
}

#[tokio::test]
async fn remote_image_url_validator_rejects_private_ipv6_literals_even_with_proxy() {
    for raw in [
        "http://[::1]/poster.jpg",
        "http://[::ffff:127.0.0.1]/poster.jpg",
        "http://[::ffff:169.254.169.254]/latest/meta-data/",
        "http://[fe80::1]/poster.jpg",
        "http://[fd00::1]/poster.jpg",
        "http://127.0.0.1/poster.jpg",
        "http://169.254.169.254/latest/meta-data/",
    ] {
        let url = reqwest::Url::parse(raw).unwrap();
        assert!(
            validate_remote_image_url(&url, true).await.is_err(),
            "{raw} must be rejected even when HTTP proxy is configured"
        );
        assert!(
            validate_remote_image_url(&url, false).await.is_err(),
            "{raw} must be rejected without HTTP proxy"
        );
    }
}

#[test]
fn proxied_remote_image_rejects_svg_html_and_sets_nosniff_for_raster_images() {
    let svg = build_proxied_image_response(b"<svg onload=alert(1)></svg>".to_vec());
    assert_eq!(svg.status(), StatusCode::BAD_REQUEST);

    let html = build_proxied_image_response(b"<html><body>oops</body></html>".to_vec());
    assert_eq!(html.status(), StatusCode::BAD_REQUEST);

    let png_ok = build_proxied_image_response(b"\x89PNG\r\n\x1a\nrest".to_vec());
    assert_eq!(png_ok.status(), StatusCode::OK);
    assert_eq!(
        png_ok.headers().get(header::CONTENT_TYPE).unwrap(),
        "image/png"
    );
    assert_eq!(
        png_ok
            .headers()
            .get(header::X_CONTENT_TYPE_OPTIONS)
            .unwrap(),
        "nosniff"
    );

    assert_eq!(canonical_image_type("primary"), "Primary");
    assert_eq!(canonical_image_type("LOGO"), "Logo");
    assert_eq!(canonical_image_type("backdrop"), "Backdrop");
}
