//! PG18 regression tests for:
//! 1. Unified `search_text` superset & `enable_chinese_search` toggle parity
//!    (Traditional/Simplified/Pinyin/1-character titles/raw-SQL fallback/no path matching).
//! 2. Trigger-maintained `media_versions.has_subtitles` across all stream mutation paths.
//! 3. PG18 planner verification for pruned & partialized indexes (and 0 GIN on `media_versions`).
//! 4. Short and mixed-length search branches across items, people, taxonomy and collections.
//! 5. Home, TV browse and person-credit page plans against an analyzed catalog.

use serde_json::json;
use sqlx::Connection;
use uuid::Uuid;

use crate::common::{TestApp, test_database_url, test_pool};
use emby_db::repo::VisibilityPolicy;
use emby_db::repo::items::{self, ItemQuery, MediaItemInsert};

async fn explain_plan(tx: &mut sqlx::Transaction<'_, sqlx::Postgres>, sql: &str) -> String {
    let rows: Vec<(String,)> = sqlx::query_as(sqlx::AssertSqlSafe(format!("EXPLAIN {sql}")))
        .fetch_all(&mut **tx)
        .await
        .unwrap();
    rows.into_iter()
        .map(|(l,)| l)
        .collect::<Vec<_>>()
        .join("\n")
}

fn movie_insert(
    library_id: i64,
    name: &str,
    path: String,
    media_streams: serde_json::Value,
    people: serde_json::Value,
) -> MediaItemInsert {
    MediaItemInsert {
        name: name.to_string(),
        sort_name: Some(name.to_lowercase()),
        item_type: "Movie".to_string(),
        path: Some(path),
        library_id,
        container: Some("mkv".to_string()),
        size: Some(2048),
        media_sources: json!([]),
        media_streams,
        people,
        genres: json!(["Sci-Fi", "Drama"]),
        studios: json!([{"Name": "TestStudio"}]),
        tags: json!(["classic"]),
        ..Default::default()
    }
}

#[tokio::test]
#[ignore]
async fn test_search_text_superset_and_chinese_toggle_parity() {
    let app = TestApp::spawn().await;
    let pool = test_pool().await;
    let suffix = Uuid::new_v4().simple().to_string();
    let (admin_id, token, _) = app
        .create_and_login_user(&pool, &format!("srch_{suffix}"), true)
        .await;

    let lib_id = emby_db::repo::libraries::insert(
        &pool,
        &format!("SearchParityLib_{suffix}"),
        "movies",
        &json!([format!("/tmp/search_parity_{suffix}")]),
        &json!({}),
    )
    .await
    .unwrap();
    let tv_lib_id = emby_db::repo::libraries::insert(
        &pool,
        &format!("SearchParityTv_{suffix}"),
        "tvshows",
        &json!([format!("/tmp/search_parity_tv_{suffix}")]),
        &json!({}),
    )
    .await
    .unwrap();

    let trad_actor_key = format!("tmdb:trad-actor-{suffix}");
    let trad_actor_name = format!("周星馳{suffix}");
    let path_only_token = format!("RawPathOnlyToken{suffix}");

    // 1. Seed movies via standard repo insert (populates unified search_text)
    let trad_movie_id = emby_db::repo::items::insert(
        &pool,
        &movie_insert(
            lib_id,
            "龍珠改",
            format!("/tmp/search_parity_{suffix}/{path_only_token}/dragon.mkv"),
            json!([]),
            json!([{"Id": trad_actor_key, "Name": trad_actor_name, "Type": "Actor"}]),
        ),
    )
    .await
    .unwrap();
    emby_db::repo::people::materialize_item_credits(&pool, trad_movie_id)
        .await
        .unwrap();

    for (title, fname) in [
        ("流浪地球", "earth.mkv"),
        ("X", "single_x.mkv"),
        ("M", "single_m.mkv"),
        ("龙", "single_han.mkv"),
        ("三体：黑暗森林", "santi.mkv"),
        (&format!("ΝΙΚΟΣ {suffix}"), "greek.mkv"),
    ] {
        emby_db::repo::items::insert(
            &pool,
            &movie_insert(
                lib_id,
                title,
                format!("/tmp/search_parity_{suffix}/{fname}"),
                json!([]),
                json!([]),
            ),
        )
        .await
        .unwrap();
    }

    // Seed Greek uppercase person (`ΝΙΚΟΣ`) to verify Rust vs PG libc LOWER() final-sigma parity
    let greek_actor_key = format!("tmdb:greek-{suffix}");
    let greek_actor_name = format!("ΝΙΚΟΣ {suffix}");
    let greek_movie_id = emby_db::repo::items::insert(
        &pool,
        &movie_insert(
            lib_id,
            &format!("Greek Host {suffix}"),
            format!("/tmp/search_parity_{suffix}/greek_host.mkv"),
            json!([]),
            json!([{"Id": greek_actor_key, "Name": greek_actor_name, "Type": "Actor"}]),
        ),
    )
    .await
    .unwrap();
    emby_db::repo::people::materialize_item_credits(&pool, greek_movie_id)
        .await
        .unwrap();

    // Seed an Episode whose path contains the path-only token (must NOT match SearchTerm)
    emby_db::repo::items::insert(
        &pool,
        &MediaItemInsert {
            name: "Ordinary Episode".to_string(),
            sort_name: Some("ordinary episode".to_string()),
            item_type: "Episode".to_string(),
            path: Some(format!(
                "/tmp/search_parity_tv_{suffix}/{path_only_token}_S01E01.mkv"
            )),
            library_id: tv_lib_id,
            container: Some("mkv".to_string()),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    // 2. Raw SQL insert omitting `search_text` -> PG BEFORE INSERT trigger must populate fallback
    let raw_movie_name = format!("RawSqlMovie{suffix}");
    let raw_ent_id: i64 = sqlx::query_scalar(
        "INSERT INTO media_entities (library_id, name, type, is_folder) VALUES ($1, $2, 'Movie', FALSE) RETURNING id",
    )
    .bind(lib_id)
    .bind(&raw_movie_name)
    .fetch_one(&pool)
    .await
    .unwrap();
    let raw_pres_id: i64 = sqlx::query_scalar(
        "INSERT INTO media_presentations (entity_id, library_id) VALUES ($1, $2) RETURNING id",
    )
    .bind(raw_ent_id)
    .bind(lib_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO media_versions (entity_id, presentation_id, library_id, path, entity_type) VALUES ($1, $2, $3, $4, 'Movie')",
    )
    .bind(raw_ent_id)
    .bind(raw_pres_id)
    .bind(lib_id)
    .bind(format!("/tmp/search_parity_{suffix}/raw_sql.mkv"))
    .execute(&pool)
    .await
    .unwrap();

    // Raw SQL person insert omitting `search_text` + credit
    let raw_actor_key = format!("raw-actor-{suffix}");
    let raw_actor_name = format!("RawSqlActor{suffix}");
    sqlx::query("INSERT INTO people (identity_key, name) VALUES ($1, $2)")
        .bind(&raw_actor_key)
        .bind(&raw_actor_name)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO person_credits (entity_id, library_id, identity_key, name, role, person_type, sort_order) VALUES ($1, $2, $3, $4, 'Lead', 'Actor', 0)",
    )
    .bind(raw_ent_id)
    .bind(lib_id)
    .bind(&raw_actor_key)
    .bind(&raw_actor_name)
    .execute(&pool)
    .await
    .unwrap();

    // Collection with Traditional Chinese name + raw SQL collection omitting search_text
    let col_name = format!("龍珠合集{suffix}");
    emby_db::repo::collections::insert(&pool, &col_name, Some(admin_id), false)
        .await
        .unwrap();
    let raw_col_name = format!("RawSqlCol{suffix}");
    sqlx::query("INSERT INTO collections (name, user_id) VALUES ($1, $2)")
        .bind(&raw_col_name)
        .bind(admin_id)
        .execute(&pool)
        .await
        .unwrap();

    let query_names = |term: &str, enable_chinese: bool, libs: Vec<i64>| {
        let pool = pool.clone();
        let term = term.to_string();
        async move {
            let res = emby_db::repo::items::query_items(
                &pool,
                &ItemQuery {
                    library_ids: Some(libs),
                    name_contains: Some(term),
                    enable_chinese_search: enable_chinese,
                    collapse_media_versions: true,
                    limit: Some(50),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            res.items.into_iter().map(|r| r.name).collect::<Vec<_>>()
        }
    };

    // 3. enable_chinese_search = true parity checks
    for (term, expected) in [
        ("龙珠改", "龍珠改"),
        ("龍珠改", "龍珠改"),
        ("lzg", "龍珠改"),
        ("三体 黑暗森林", "三体：黑暗森林"),
        ("X", "X"),
        ("M", "M"),
        ("龙", "龙"),
        (raw_movie_name.as_str(), raw_movie_name.as_str()),
    ] {
        let got = query_names(term, true, vec![lib_id, tv_lib_id]).await;
        assert!(
            got.iter().any(|n| n == expected),
            "enable_chinese_search=true term={term:?} expected {expected:?}, got {got:?}"
        );
    }

    // Path-only token must NOT match Movies or Episodes (Emby-native metadata-only SearchTerm)
    let path_hits_on = query_names(&path_only_token, true, vec![lib_id, tv_lib_id]).await;
    assert!(
        path_hits_on.is_empty(),
        "SearchTerm must not match raw media_versions.path (chinese=true), got {path_hits_on:?}"
    );
    let path_hits_off = query_names(&path_only_token, false, vec![lib_id, tv_lib_id]).await;
    assert!(
        path_hits_off.is_empty(),
        "SearchTerm must not match raw media_versions.path (chinese=false), got {path_hits_off:?}"
    );

    // 4. enable_chinese_search = false strict parity (no pinyin or T->S leak!)
    let exact_trad = query_names("龍珠改", false, vec![lib_id]).await;
    assert_eq!(exact_trad, vec!["龍珠改"]);

    let simp_on_trad_off = query_names("龙珠改", false, vec![lib_id]).await;
    assert!(
        !simp_on_trad_off.iter().any(|n| n == "龍珠改"),
        "enable_chinese_search=false must not match Traditional 龍珠改 with Simplified 龙珠改: {simp_on_trad_off:?}"
    );

    let pinyin_off = query_names("lzg", false, vec![lib_id]).await;
    assert!(
        pinyin_off.is_empty(),
        "enable_chinese_search=false must not leak pinyin lzg: {pinyin_off:?}"
    );

    let single_x_off = query_names("X", false, vec![lib_id]).await;
    assert_eq!(single_x_off, vec!["X"]);

    let single_m_off = query_names("M", false, vec![lib_id]).await;
    assert!(
        single_m_off.iter().any(|n| n == "M"),
        "expected M in single_m_off, got {single_m_off:?}"
    );

    let single_han_off = query_names("龙", false, vec![lib_id]).await;
    assert_eq!(single_han_off, vec!["龙"]);

    // Greek uppercase final-sigma parity under enable_chinese_search = false (Rust vs PG libc LOWER())
    let greek_movie_off = query_names(&format!("ΝΙΚΟΣ {suffix}"), false, vec![lib_id]).await;
    assert_eq!(greek_movie_off, vec![format!("ΝΙΚΟΣ {suffix}")]);

    let greek_person_off = emby_db::repo::people::list_page_in_libraries(
        &pool,
        &[lib_id],
        VisibilityPolicy::default(),
        Some(&greek_actor_name),
        false,
        false,
        false,
        0,
        20,
    )
    .await
    .unwrap();
    assert_eq!(greek_person_off.len(), 1);
    assert_eq!(greek_person_off[0].name, greek_actor_name);

    let raw_sql_off = query_names(&raw_movie_name, false, vec![lib_id]).await;
    assert_eq!(raw_sql_off, vec![raw_movie_name.clone()]);

    // 5. People search (`people.rs` + `taxonomy.rs`) under both modes
    let vis = VisibilityPolicy::default();
    for term in [
        format!("周星驰{suffix}"),
        trad_actor_name.clone(),
        "zxc".to_string(),
        raw_actor_name.clone(),
    ] {
        let people_rows = emby_db::repo::people::list_page_in_libraries(
            &pool,
            &[lib_id],
            vis,
            Some(&term),
            true,
            false,
            false,
            0,
            20,
        )
        .await
        .unwrap();
        let names: Vec<String> = people_rows.into_iter().map(|p| p.name).collect();
        let expected = if term == raw_actor_name {
            &raw_actor_name
        } else {
            &trad_actor_name
        };
        assert!(
            names.contains(expected),
            "people search (chinese=true) term={term:?} expected {expected:?}, got {names:?}"
        );
    }

    let people_off_exact = emby_db::repo::people::list_page_in_libraries(
        &pool,
        &[lib_id],
        vis,
        Some(&trad_actor_name),
        false,
        false,
        false,
        0,
        20,
    )
    .await
    .unwrap();
    assert_eq!(people_off_exact.len(), 1);
    assert_eq!(people_off_exact[0].name, trad_actor_name);

    let people_off_pinyin = emby_db::repo::people::list_page_in_libraries(
        &pool,
        &[lib_id],
        vis,
        Some("zxc"),
        false,
        false,
        false,
        0,
        20,
    )
    .await
    .unwrap();
    assert!(
        people_off_pinyin.is_empty(),
        "people search (chinese=false) must not leak pinyin"
    );

    let people_off_simp = emby_db::repo::people::list_page_in_libraries(
        &pool,
        &[lib_id],
        vis,
        Some(&format!("周星驰{suffix}")),
        false,
        false,
        false,
        0,
        20,
    )
    .await
    .unwrap();
    assert!(
        people_off_simp.is_empty(),
        "people search (chinese=false) must not cross-match Simplified onto Traditional"
    );

    // Taxonomy `list_person_page` parity (verifies taxonomy.rs matched_people CTE)
    let tax_on = emby_db::repo::taxonomy::list_person_page(
        &pool,
        &["Movie"],
        &[lib_id],
        None,
        None,
        true,
        None,
        None,
        false,
        Some("zxc"),
        true,
        false,
        0,
        20,
    )
    .await
    .unwrap();
    assert!(
        tax_on
            .iter()
            .any(|(name, _)| name.as_deref() == Some(trad_actor_name.as_str())),
        "taxonomy people search (chinese=true) should match pinyin zxc: {tax_on:?}"
    );
    let tax_off = emby_db::repo::taxonomy::list_person_page(
        &pool,
        &["Movie"],
        &[lib_id],
        None,
        None,
        true,
        None,
        None,
        false,
        Some("zxc"),
        false,
        false,
        0,
        20,
    )
    .await
    .unwrap();
    assert!(
        tax_off.iter().all(|(name, _)| name.is_none()),
        "taxonomy people search (chinese=false) must not leak pinyin zxc: {tax_off:?}"
    );

    // Collections (`collections.rs`) parity
    let col_on =
        emby_db::repo::collections::list_filtered(&pool, Some(&format!("龙珠合集{suffix}")), true)
            .await
            .unwrap();
    assert!(col_on.iter().any(|c| c.name == col_name));
    let col_off_exact = emby_db::repo::collections::list_filtered(&pool, Some(&col_name), false)
        .await
        .unwrap();
    assert!(col_off_exact.iter().any(|c| c.name == col_name));
    let col_off_simp =
        emby_db::repo::collections::list_filtered(&pool, Some(&format!("龙珠合集{suffix}")), false)
            .await
            .unwrap();
    assert!(!col_off_simp.iter().any(|c| c.name == col_name));
    let raw_col_hits = emby_db::repo::collections::list_filtered(&pool, Some(&raw_col_name), false)
        .await
        .unwrap();
    assert!(raw_col_hits.iter().any(|c| c.name == raw_col_name));

    // Smoke-check HTTP /Users/{id}/Items?SearchTerm=
    let http_resp: serde_json::Value = app
        .get(&format!(
            "/Users/{admin_id}/Items?ParentId={lib_id}&Recursive=true&SearchTerm={path_only_token}"
        ))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(http_resp["Items"].as_array().unwrap().len(), 0);
}

// pg_prepared_statements is session-local. Keep the repository calls and SQL
// inspection on one connection, independent of the app's background work.
async fn search_query_pool_for(database_url: &str) -> sqlx::PgPool {
    sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(database_url)
        .await
        .unwrap()
}

async fn search_query_pool() -> sqlx::PgPool {
    search_query_pool_for(&test_database_url()).await
}

/// Give planner/EXPLAIN tests their own disposable migrated database so
/// `ANALYZE` and concurrent test writes never perturb `pg_statistic`.
async fn with_isolated_planner_db<F>(
    test: impl FnOnce(sqlx::PgPool, sqlx::PgPool) -> F + Send + 'static,
) where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    let maintenance = test_pool().await;
    let name = format!("linlang_planner_test_{}", Uuid::new_v4().simple());
    let mut url = reqwest::Url::parse(&test_database_url()).unwrap();
    url.set_path(&name);
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE {name}")))
        .execute(&maintenance)
        .await
        .unwrap();

    let result = tokio::spawn(async move {
        let pool = emby_db::pool::create_pool(url.as_str(), 2).await.unwrap();
        emby_db::pool::run_migrations(&pool).await.unwrap();
        let capture = search_query_pool_for(url.as_str()).await;
        test(pool, capture).await;
    })
    .await;

    sqlx::query(sqlx::AssertSqlSafe(format!(
        "DROP DATABASE {name} WITH (FORCE)"
    )))
    .execute(&maintenance)
    .await
    .unwrap();
    if let Err(error) = result {
        std::panic::resume_unwind(error.into_panic());
    }
}

async fn clear_search_statements(pool: &sqlx::PgPool) {
    let mut conn = pool.acquire().await.unwrap();
    conn.clear_cached_statements().await.unwrap();
}

fn catalog_search_query(library_id: i64, term: &str, chinese: bool, limit: i64) -> ItemQuery {
    ItemQuery {
        library_id: Some(library_id),
        item_type: Some("Movie".into()),
        name_contains: Some(term.into()),
        enable_chinese_search: chinese,
        collapse_media_versions: true,
        limit: Some(limit),
        ..Default::default()
    }
}

fn sorted_names(names: impl Iterator<Item = String>) -> Vec<String> {
    let mut names: Vec<_> = names.collect();
    names.sort_unstable();
    names
}

#[tokio::test]
#[ignore]
async fn test_pg18_short_search_across_repositories() {
    use emby_db::repo::{collections, libraries, people, taxonomy};

    let _app = TestApp::spawn().await;
    let pool = search_query_pool().await;
    let suffix = Uuid::new_v4().simple().to_string();
    let library_id = libraries::insert(
        &pool,
        &format!("ShortSearch_{suffix}"),
        "movies",
        &json!([format!("/tmp/short_search_{suffix}")]),
        &json!({}),
    )
    .await
    .unwrap();

    let mut collection_ids = Vec::new();
    for (i, name) in ["D", "D.", "谍影", "龙", "龍", "X"].into_iter().enumerate() {
        let key = format!("short-search-{suffix}-{i}");
        let id = items::insert(
            &pool,
            &movie_insert(
                library_id,
                name,
                format!("/tmp/short_search_{suffix}/d.{i}.mkv"),
                json!([]),
                json!([{"Id": key, "Name": name, "Type": "Actor"}]),
            ),
        )
        .await
        .unwrap();
        people::materialize_item_credits(&pool, id).await.unwrap();
        collection_ids.push(collections::insert(&pool, name, None, false).await.unwrap());
    }

    // list_values supplies the unfiltered, library-scoped names. The searchable
    // people taxonomy uses list_person_page and its matched_people CTE.
    let mut values = taxonomy::list_values(
        &pool,
        taxonomy::TaxonomyKind::People,
        &["Movie"],
        &[library_id],
        None,
        None,
        true,
        None,
        None,
        false,
    )
    .await
    .unwrap();
    values.sort_unstable();
    assert_eq!(values, vec!["D", "D.", "X", "谍影", "龍", "龙"]);

    for (term, chinese, expected, indexed_branches) in [
        ("d", true, vec!["D", "D.", "谍影"], 0_usize),
        ("d.", true, vec!["D", "D.", "谍影"], 0),
        ("Ｄ.", true, vec!["D", "D.", "谍影"], 0),
        ("龙", true, vec!["龍", "龙"], 0),
        ("d", false, vec!["D", "D."], 0),
        ("d.", false, vec!["D."], 1),
        ("龙", false, vec!["龙"], 0),
        ("谍影", true, vec!["谍影"], 1),
        ("谍.影", true, vec!["谍影"], 2),
    ] {
        let case = format!("term={term:?} chinese={chinese}");
        clear_search_statements(&pool).await;

        // A full page also exercises the separate count query.
        let query = catalog_search_query(library_id, term, chinese, expected.len() as i64);
        let page = items::query_items(&pool, &query).await.unwrap();
        assert_eq!(page.total_count, expected.len() as i64, "items {case}");
        let names = sorted_names(page.items.into_iter().map(|row| row.name));
        assert_eq!(names, expected, "items {case}");

        let rows = people::list_page_in_libraries(
            &pool,
            &[library_id],
            VisibilityPolicy::default(),
            Some(term),
            chinese,
            false,
            false,
            0,
            20,
        )
        .await
        .unwrap();
        let names = sorted_names(rows.into_iter().map(|row| row.name));
        assert_eq!(names, expected, "people {case}");

        let filtered_values: Vec<_> = values
            .iter()
            .map(String::as_str)
            .filter(|&name| {
                if chinese {
                    emby_core::chinese::matches_chinese_search(&[Some(name)], term)
                } else {
                    name.to_lowercase().contains(&term.to_lowercase())
                }
            })
            .collect();
        assert_eq!(filtered_values, expected, "taxonomy list_values {case}");
        let rows = taxonomy::list_person_page(
            &pool,
            &["Movie"],
            &[library_id],
            None,
            None,
            true,
            None,
            None,
            false,
            Some(term),
            chinese,
            false,
            0,
            20,
        )
        .await
        .unwrap();
        let names = sorted_names(rows.into_iter().filter_map(|(name, total)| {
            assert_eq!(total, expected.len() as i64, "taxonomy {case}");
            name
        }));
        assert_eq!(names, expected, "taxonomy {case}");

        let rows = collections::list_filtered(&pool, Some(term), chinese)
            .await
            .unwrap();
        let names = sorted_names(
            rows.into_iter()
                .filter(|row| collection_ids.contains(&row.id))
                .map(|row| row.name),
        );
        assert_eq!(names, expected, "collections {case}");

        let statements: Vec<String> = sqlx::query_scalar(
            "SELECT statement FROM pg_prepared_statements
             WHERE statement LIKE '%search_text%'
               AND statement NOT LIKE '%pg_prepared_statements%'",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(statements.len(), 5, "{case}: {statements:#?}");
        for sql in statements {
            // Each indexed branch calls the function on both the column and the term.
            assert_eq!(
                sql.matches("linlang_search_bigrams(").count(),
                2 * indexed_branches,
                "{case}: {sql}"
            );
            if indexed_branches == 0 {
                assert!(!sql.contains("search_entity"), "{case}: {sql}");
                if sql.contains("media_items.primary_version_id") {
                    assert!(
                        sql.contains("media_items.search_text <> ''"),
                        "{case}: {sql}"
                    );
                }
            }
        }
    }
}

#[tokio::test]
#[ignore]
async fn test_has_subtitles_trigger_sync_and_filter() {
    let app = TestApp::spawn().await;
    let pool = test_pool().await;
    let suffix = Uuid::new_v4().simple().to_string();
    let (admin_id, token, _) = app
        .create_and_login_user(&pool, &format!("sub_{suffix}"), true)
        .await;

    let lib_id = emby_db::repo::libraries::insert(
        &pool,
        &format!("SubTriggerLib_{suffix}"),
        "movies",
        &json!([format!("/tmp/sub_trigger_{suffix}")]),
        &json!({}),
    )
    .await
    .unwrap();

    let movie_a = emby_db::repo::items::insert(
        &pool,
        &movie_insert(
            lib_id,
            "Movie With Sub",
            format!("/tmp/sub_trigger_{suffix}/a.mkv"),
            json!([
                {"Index": 0, "Type": "Video", "Codec": "hevc"},
                {"Index": 1, "Type": "Subtitle", "Codec": "srt", "Language": "chi"}
            ]),
            json!([]),
        ),
    )
    .await
    .unwrap();

    let movie_b = emby_db::repo::items::insert(
        &pool,
        &movie_insert(
            lib_id,
            "Movie Without Sub",
            format!("/tmp/sub_trigger_{suffix}/b.mkv"),
            json!([{"Index": 0, "Type": "Video", "Codec": "hevc"}]),
            json!([]),
        ),
    )
    .await
    .unwrap();

    let fetch_ids = |has_sub: bool| {
        let client = app.client.clone();
        let url = format!(
            "{}/Users/{admin_id}/Items?ParentId={lib_id}&Recursive=true&IncludeItemTypes=Movie&HasSubtitles={has_sub}",
            app.base_url
        );
        let token = token.clone();
        async move {
            let body: serde_json::Value = client
                .get(&url)
                .header("X-Emby-Token", &token)
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            let mut ids: Vec<String> = body["Items"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|i| i["Id"].as_str().map(str::to_string))
                .collect();
            ids.sort();
            ids
        }
    };

    let mut both = vec![movie_a.to_string(), movie_b.to_string()];
    both.sort();

    // 1. Initial insert state
    assert_eq!(fetch_ids(true).await, vec![movie_a.to_string()]);
    assert_eq!(fetch_ids(false).await, vec![movie_b.to_string()]);

    // 2. update_media_info adds subtitle to B -> false -> true
    emby_db::repo::items::update_media_info(
        &pool,
        movie_b,
        &json!([]),
        &json!([
            {"Index": 0, "Type": "Video", "Codec": "hevc"},
            {"Index": 1, "Type": "Subtitle", "Codec": "ass", "Language": "eng"}
        ]),
        Some("hevc"),
        None,
        Some(1920),
        Some(1080),
        None,
        Some("mkv"),
        Some(2048),
        Some(72_000_000_000),
    )
    .await
    .unwrap();
    assert_eq!(fetch_ids(true).await, both);
    assert!(fetch_ids(false).await.is_empty());

    // 3. edit_media_streams removes subtitle from A -> true -> false
    emby_db::repo::items::edit_media_streams(&pool, movie_a, |streams| {
        streams.retain(|s| s.get("Type").and_then(|v| v.as_str()) != Some("Subtitle"));
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(fetch_ids(true).await, vec![movie_b.to_string()]);
    assert_eq!(fetch_ids(false).await, vec![movie_a.to_string()]);

    // 4. invalidate_media_info_for_version clears streams on B -> true -> false
    emby_db::repo::items::invalidate_media_info_for_version(&pool, movie_b)
        .await
        .unwrap();
    assert!(fetch_ids(true).await.is_empty());
    assert_eq!(fetch_ids(false).await, both);

    // 5. Malformed non-array JSONB must not raise a trigger error and must yield has_subtitles = FALSE
    sqlx::query("UPDATE media_versions SET media_streams = '{}'::jsonb WHERE id = $1")
        .bind(movie_a)
        .execute(&pool)
        .await
        .unwrap();
    let flag: bool = sqlx::query_scalar("SELECT has_subtitles FROM media_versions WHERE id = $1")
        .bind(movie_a)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(!flag);
}

// Capture the actual count query from query_items, then plan it in the
// transaction containing the planner test's analyzed catalog.
async fn assert_catalog_search_plans(
    pool: &sqlx::PgPool,
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    library_id: i64,
) {
    for (term, binds) in [
        ("d", vec!["%d%"]),
        ("d.", vec!["%d.%", "%d%"]),
        ("谍影", vec!["谍影", "%谍影%"]),
    ] {
        clear_search_statements(pool).await;
        let query = catalog_search_query(library_id, term, true, 0);
        items::query_items(pool, &query).await.unwrap();
        let sql: String = sqlx::query_scalar(
            "SELECT statement FROM pg_prepared_statements
             WHERE statement LIKE 'SELECT COUNT(*) FROM media_entities media_items %'",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        let explain_sql = sqlx::AssertSqlSafe(format!("EXPLAIN {sql}"));
        let mut explain = sqlx::query_scalar::<_, String>(explain_sql).bind(library_id);
        for value in binds {
            explain = explain.bind(value);
        }
        let plan = explain.fetch_all(&mut **tx).await.unwrap().join("\n");
        if term == "谍影" {
            assert!(
                plan.contains("media_entities_catalog_chinese_search_bigram_idx")
                    || plan.contains("media_entities_chinese_search_bigram_idx"),
                "expected GIN for {term:?}, got:\n{plan}"
            );
        } else {
            assert!(
                !plan.contains("linlang_search_bigrams") && !plan.contains("search_entity"),
                "expected direct LIKE for {term:?}, got:\n{plan}"
            );
        }
    }
}

#[tokio::test]
#[ignore]
async fn test_pg18_planner_uses_pruned_partial_indexes() {
    with_isolated_planner_db(|pool, capture| async move {
    let suffix = Uuid::new_v4().simple().to_string();

    // 1. Structural schema assertions via pg_indexes
    let version_gin_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM pg_indexes WHERE schemaname = 'public' AND tablename = 'media_versions' AND indexdef ILIKE '%USING gin%'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        version_gin_count, 0,
        "media_versions must have 0 GIN indexes after convergence"
    );

    for dropped in [
        "media_entities_studios_idx",
        "media_entities_search_bigram_idx",
        "media_entities_catalog_search_bigram_idx",
        "media_entities_parent_sort_name_idx",
        "media_entities_series_presentation_idx",
        "people_name_bigram_idx",
        "media_versions_streams_idx",
        "media_versions_path_bigram_idx",
        "media_versions_non_episode_path_bigram_idx",
        "person_credits_library_identity_idx",
        "person_credits_library_name_idx",
    ] {
        let exists: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM pg_indexes WHERE schemaname = 'public' AND indexname = $1)",
        )
        .bind(dropped)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(!exists, "dropped index {dropped} must not exist in schema");
    }

    let emby_import_exists: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM pg_indexes WHERE schemaname = 'public' AND indexname = 'media_entities_emby_import_idx')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(
        emby_import_exists,
        "media_entities_emby_import_idx must be preserved"
    );

    // Seed rows + ANALYZE so planner statistics exist
    let lib_id = emby_db::repo::libraries::insert(
        &pool,
        &format!("PlanIdxLib_{suffix}"),
        "movies",
        &json!([format!("/tmp/plan_idx_{suffix}")]),
        &json!({}),
    )
    .await
    .unwrap();
    let movie_id = emby_db::repo::items::insert(
        &pool,
        &movie_insert(
            lib_id,
            "Planner Test Movie",
            format!("/tmp/plan_idx_{suffix}/m.mkv"),
            json!([{"Index": 0, "Type": "Subtitle", "Codec": "srt"}]),
            json!([{"Id": format!("tmdb:plan-{suffix}"), "Name": "Planner Actor", "Type": "Actor"}]),
        ),
    )
    .await
    .unwrap();
    emby_db::repo::people::materialize_item_credits(&pool, movie_id)
        .await
        .unwrap();
    sqlx::query("ANALYZE media_entities, media_versions, people")
        .execute(&pool)
        .await
        .unwrap();

    // 2. Assert PG18 planner naturally selects each retained & partialized index
    //    (seed 500 non-matching filler rows inside a rolled-back transaction so
    //    selectivity mirrors real libraries rather than a 60-row table).
    let mut tx = pool.begin().await.unwrap();
    sqlx::query(
        r#"WITH filler AS (
               SELECT
                   nextval(pg_get_serial_sequence('public.media_entities', 'id')) AS eid,
                   nextval(pg_get_serial_sequence('public.media_presentations', 'id')) AS pid,
                   nextval('public.emby_public_media_id_seq') AS vid,
                   i
               FROM generate_series(1, 2000) AS g(i)
           ),
           ins_e AS (
               INSERT INTO media_entities (id, library_id, name, type, is_folder, genres, tags, search_text)
               SELECT eid, $1, 'Filler Unrelated ' || i, 'Movie', FALSE, '["Documentary"]'::jsonb, '[]'::jsonb, 'filler unrelated ' || i
               FROM filler
           ),
           ins_p AS (
               INSERT INTO media_presentations (id, entity_id, library_id)
               SELECT pid, eid, $1 FROM filler
           )
           INSERT INTO media_versions (id, entity_id, presentation_id, library_id, path, entity_type)
           SELECT vid, eid, pid, $1, '/tmp/filler_' || $2 || '_' || i || '.mkv', 'Movie'
           FROM filler"#,
    )
    .bind(lib_id)
    .bind(&suffix)
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO people (identity_key, name, search_text)
           SELECT 'filler:' || $1 || ':' || i, 'Filler Person ' || i, 'filler person ' || i
           FROM generate_series(1, 300) AS g(i)"#,
    )
    .bind(&suffix)
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query("ANALYZE media_entities, media_versions, people")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("SET LOCAL enable_seqscan = off")
        .execute(&mut *tx)
        .await
        .unwrap();

    assert_catalog_search_plans(&capture, &mut tx, lib_id).await;

    // Catalog search (both chinese=true and chinese=false shapes use catalog partial GIN)
    let p_cat_on = explain_plan(
        &mut tx,
        "SELECT id FROM media_entities search_entity \
         WHERE search_entity.type IN ('Movie', 'Series') \
           AND search_entity.primary_version_id IS NOT NULL \
           AND search_entity.search_text <> '' \
           AND linlang_search_bigrams(search_entity.search_text) @> linlang_search_bigrams('planner')",
    )
    .await;
    assert!(
        p_cat_on.contains("media_entities_catalog_chinese_search_bigram_idx"),
        "expected catalog partial GIN, got:\n{p_cat_on}"
    );

    // Global search uses full search_text GIN
    let p_global = explain_plan(
        &mut tx,
        "SELECT id FROM media_entities search_entity \
         WHERE search_entity.search_text <> '' \
           AND linlang_search_bigrams(search_entity.search_text) @> linlang_search_bigrams('planner')",
    )
    .await;
    assert!(
        p_global.contains("media_entities_chinese_search_bigram_idx"),
        "expected global search_text GIN, got:\n{p_global}"
    );

    // People search uses people_chinese_search_bigram_idx
    let p_people = explain_plan(
        &mut tx,
        "SELECT id FROM people person \
         WHERE person.search_text <> '' \
           AND linlang_search_bigrams(person.search_text) @> linlang_search_bigrams('planner')",
    )
    .await;
    assert!(
        p_people.contains("people_chinese_search_bigram_idx"),
        "expected people_chinese_search_bigram_idx, got:\n{p_people}"
    );

    // get_similar_items partial genres GIN under forced generic prepared plan
    sqlx::query("SET LOCAL plan_cache_mode = force_generic_plan")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query(
        "PREPARE similar_genres_plan(text, text[]) AS \
         SELECT id FROM media_entities media_items \
         WHERE media_items.type = $1 \
           AND media_items.type = ANY(ARRAY['Movie'::text, 'Series'::text]) \
           AND jsonb_typeof(media_items.genres) = 'array' \
           AND media_items.genres <> '[]'::jsonb \
           AND media_items.genres ?| $2",
    )
    .execute(&mut *tx)
    .await
    .unwrap();
    let p_genres = explain_plan(
        &mut tx,
        "EXECUTE similar_genres_plan('Movie', ARRAY['Sci-Fi']::text[])",
    )
    .await;
    sqlx::query("DEALLOCATE similar_genres_plan")
        .execute(&mut *tx)
        .await
        .unwrap();
    assert!(
        p_genres.contains("media_entities_genres_idx"),
        "expected partial media_entities_genres_idx under generic plan, got:\n{p_genres}"
    );

    // Positive tags filter + shared inclusive policy_filter_sql use partial
    // media_entities_normalized_tags_idx under forced generic prepared plan
    sqlx::query(
        "PREPARE inclusive_policy_tags_plan(bigint, text[], boolean) AS \
         SELECT id FROM media_entities media_items \
         WHERE media_items.library_id = $1 \
           AND ($3::boolean \
                AND jsonb_typeof(media_items.tags) = 'array' \
                AND media_items.tags <> '[]'::jsonb \
                AND linlang_normalized_text_array(media_items.tags) ?| $2)",
    )
    .execute(&mut *tx)
    .await
    .unwrap();
    let p_tags = explain_plan(
        &mut tx,
        &format!("EXECUTE inclusive_policy_tags_plan({lib_id}, ARRAY['classic']::text[], TRUE)"),
    )
    .await;
    sqlx::query("DEALLOCATE inclusive_policy_tags_plan")
        .execute(&mut *tx)
        .await
        .unwrap();
    assert!(
        p_tags.contains("media_entities_normalized_tags_idx"),
        "expected partial media_entities_normalized_tags_idx under generic plan, got:\n{p_tags}"
    );

    // HasSubtitles = true uses partial media_versions_has_subtitles_idx on the
    // exact items/query.rs join shape (entity_id join without version.library_id
    // filter) even under forced generic prepared plans.
    sqlx::query(
        "PREPARE has_sub_plan(bigint) AS \
         SELECT version.id, media_items.name \
         FROM media_versions version \
         JOIN media_entities media_items ON media_items.id = version.entity_id \
         WHERE media_items.library_id = $1 \
           AND media_items.type = 'Movie' \
           AND version.has_subtitles = TRUE",
    )
    .execute(&mut *tx)
    .await
    .unwrap();
    let p_subs = explain_plan(&mut tx, &format!("EXECUTE has_sub_plan({lib_id})")).await;
    sqlx::query("DEALLOCATE has_sub_plan")
        .execute(&mut *tx)
        .await
        .unwrap();
    assert!(
        p_subs.contains("media_versions_has_subtitles_idx"),
        "expected partial media_versions_has_subtitles_idx under generic prepared plan, got:\n{p_subs}"
    );
    // Also verify the index key leads with entity_id (not library_id) so cross-library
    // and entity-joined queries never skip-scan library_id.
    let sub_idx_def: String = sqlx::query_scalar(
        "SELECT indexdef FROM pg_indexes WHERE schemaname = 'public' AND indexname = 'media_versions_has_subtitles_idx'",
    )
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    assert!(
        sub_idx_def.contains("USING btree (entity_id, id)"),
        "media_versions_has_subtitles_idx must lead with (entity_id, id), got: {sub_idx_def}"
    );

    // Verify counts.rs inclusive tag query matches the partial tags GIN index
    let p_counts_tags = explain_plan(
        &mut tx,
        &format!(
            "SELECT mi.type, COUNT(*) FROM media_entities mi \
             WHERE mi.library_id = {lib_id} \
               AND jsonb_typeof(mi.tags) = 'array' \
               AND mi.tags <> '[]'::jsonb \
               AND linlang_normalized_text_array(mi.tags) ?| ARRAY['classic']::text[] \
             GROUP BY mi.type"
        ),
    )
    .await;
    assert!(
        p_counts_tags.contains("media_entities_normalized_tags_idx"),
        "expected partial media_entities_normalized_tags_idx for counts.rs inclusive tags, got:\n{p_counts_tags}"
    );

    tx.rollback().await.unwrap();
    })
    .await;
}

// Finish each level before inserting its children. The hierarchy points at
// public version IDs, which the primary-version trigger publishes on the entity.
async fn add_plan_versions(tx: &mut sqlx::Transaction<'_, sqlx::Postgres>, libraries: &[i64]) {
    sqlx::query(
        r#"WITH added AS (
               INSERT INTO media_presentations (entity_id, library_id)
               SELECT id, library_id FROM media_entities
               WHERE library_id = ANY($1) AND primary_version_id IS NULL
               RETURNING id, entity_id, library_id
           )
           INSERT INTO media_versions (entity_id, presentation_id, library_id, is_synthetic, path)
           SELECT e.id, p.id, e.library_id, e.is_folder,
                  CASE WHEN NOT e.is_folder THEN '/tmp/plan/' || e.id || '.mkv' END
           FROM added p JOIN media_entities e ON e.id = p.entity_id"#,
    )
    .bind(libraries)
    .execute(&mut **tx)
    .await
    .unwrap();
}

async fn seed_core_plan_media(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    libraries: &[i64; 3],
    prefix: &str,
) {
    let [movies, archive, tv] = *libraries;
    // Each actor has one credit in each movie library. Let the production
    // trigger populate person_credits from the cast, including the library ID.
    sqlx::query(
        r#"INSERT INTO media_entities (library_id, type, name, sort_name, date_created, people)
           SELECT CASE WHEN i % 2 = 0 THEN $1 ELSE $2 END, 'Movie', 'Movie ' || i, 'movie ' || i,
                  now() - i * interval '1 hour',
                  jsonb_build_array(jsonb_build_object(
                      'Id', $3::text || ((i + 1) / 2), 'Name', 'Actor ' || ((i + 1) / 2),
                      'Type', 'Actor'))
           FROM generate_series(1, 4000) AS g(i)"#,
    )
    .bind(movies)
    .bind(archive)
    .bind(prefix)
    .execute(&mut **tx)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO people (identity_key, name)
         SELECT identity_key, name FROM person_credits WHERE library_id = $1",
    )
    .bind(movies)
    .execute(&mut **tx)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO media_entities (library_id, type, name, is_folder)
         SELECT $1, 'Series', 'Show ' || i, TRUE FROM generate_series(1, 100) AS g(i)",
    )
    .bind(tv)
    .execute(&mut **tx)
    .await
    .unwrap();
    add_plan_versions(tx, libraries).await;
    sqlx::query(
        r#"INSERT INTO media_entities
               (library_id, type, name, is_folder, parent_id, series_id, index_number)
           SELECT $1, 'Season', s.name || ' S' || i, TRUE,
                  s.primary_version_id, s.primary_version_id, i
           FROM media_entities s CROSS JOIN generate_series(1, 2) AS g(i)
           WHERE s.library_id = $1 AND s.type = 'Series'"#,
    )
    .bind(tv)
    .execute(&mut **tx)
    .await
    .unwrap();
    add_plan_versions(tx, &[tv]).await;
    // Leave one episode per season reachable only through the parent fallback.
    sqlx::query(
        r#"INSERT INTO media_entities
               (library_id, type, name, parent_id, series_id, season_id,
                parent_index_number, index_number)
           SELECT $1, 'Episode', s.name || ' E' || i, s.primary_version_id, s.series_id,
                  CASE WHEN i > 1 THEN s.primary_version_id END, s.index_number, i
           FROM media_entities s CROSS JOIN generate_series(1, 10) AS g(i)
           WHERE s.library_id = $1 AND s.type = 'Season'"#,
    )
    .bind(tv)
    .execute(&mut **tx)
    .await
    .unwrap();
    add_plan_versions(tx, &[tv]).await;
}

async fn seed_plan_history(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    movies: i64,
    prefix: &str,
) -> Vec<Uuid> {
    let users: Vec<Uuid> = sqlx::query_scalar(
        "INSERT INTO users (name, password_hash)
         SELECT $1::text || i, '' FROM generate_series(1, 64) AS g(i) RETURNING id",
    )
    .bind(prefix)
    .fetch_all(&mut **tx)
    .await
    .unwrap();
    // Only 24 of each user's 160 entries are visible, unfinished movies.
    sqlx::query(
        r#"WITH history AS (
               SELECT user_data_key, row_number() OVER (ORDER BY id) AS n
               FROM media_entities WHERE library_id = $2 ORDER BY id LIMIT 160
           )
           INSERT INTO user_item_data
               (user_id, data_key, last_played_date, playback_position_ticks,
                played, hide_from_resume)
           SELECT u.id, h.user_data_key, now() - h.n * interval '1 hour',
                  CASE WHEN h.n <= 28 THEN 1200000000 ELSE 0 END, h.n > 28, h.n <= 4
           FROM unnest($1::uuid[]) AS u(id) CROSS JOIN history h"#,
    )
    .bind(&users)
    .bind(movies)
    .execute(&mut **tx)
    .await
    .unwrap();
    users
}

fn assert_core_page_plan(
    case: &str,
    plan: &serde_json::Value,
    rows: usize,
    btrees: &[String],
    required: &[&[&str]],
) {
    let root = &plan[0]["Plan"];
    assert_eq!(
        root["Actual Rows"].as_f64(),
        Some(rows as f64),
        "{case} returned an unexpected page\n{plan:#}"
    );
    // Walk the entire page, including the projection joins and both arms of
    // bitmap ORs. Bitmap Index Scan nodes carry the index but no relation name.
    let mut pending = vec![(root, None)];
    let mut used = Vec::new();
    while let Some((node, parent_alias)) = pending.pop() {
        let alias = node["Alias"].as_str().or(parent_alias);
        if node["Node Type"] == "Seq Scan" {
            assert!(
                !matches!(
                    node["Relation Name"].as_str(),
                    Some("media_entities" | "media_versions" | "user_item_data" | "person_credits")
                ),
                "{case} scanned a base table\n{plan:#}"
            );
        }
        // The DatePlayed sort join cannot stand in for the resumable filter.
        if let Some(index) = node["Index Name"].as_str()
            && node["Actual Loops"].as_f64().is_some_and(|n| n > 0.0)
            && alias != Some("sort_user_data")
        {
            if index == "person_credits_identity_library_idx" {
                let cond = node["Index Cond"].as_str().unwrap_or_default();
                assert!(
                    cond.contains("identity_key") && cond.contains("library_id"),
                    "{case} expected credits indexed by identity and library\n{plan:#}"
                );
            }
            used.push(index);
        }
        if let Some(children) = node["Plans"].as_array() {
            pending.extend(children.iter().map(|child| (child, alias)));
        }
    }
    for &choices in required {
        for &name in choices {
            assert!(
                btrees.iter().any(|index| index == name),
                "{case} expected a public btree named {name}"
            );
        }
        assert!(
            choices.iter().any(|name| used.contains(name)),
            "{case} expected one of {choices:?}\n{plan:#}"
        );
    }
}

#[tokio::test]
#[ignore]
async fn test_pg18_core_home_and_credits_explain_plans() {
    use emby_db::repo::{people, playstate, taxonomy};
    use sqlx::Row;

    with_isolated_planner_db(|pool, capture| async move {
    let mut tx = pool.begin().await.unwrap();
    let prefix = format!("core-plan-{}-", Uuid::new_v4().simple());
    let mut libraries = [0_i64; 3];
    for (id, (name, kind)) in libraries.iter_mut().zip([
        ("Movies", "movies"),
        ("Archive", "movies"),
        ("Shows", "tvshows"),
    ]) {
        *id = sqlx::query_scalar("INSERT INTO libraries (name, type) VALUES ($1, $2) RETURNING id")
            .bind(format!("{prefix}{name}"))
            .bind(kind)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
    }
    let [movies, _, tv] = libraries;
    seed_core_plan_media(&mut tx, &libraries, &prefix).await;
    let users = seed_plan_history(&mut tx, movies, &prefix).await;
    let user = users[0];
    let visible = vec![movies, tv];
    let (series, season): (i64, i64) = sqlx::query_as(
        "SELECT series_id, primary_version_id FROM media_entities
         WHERE library_id = $1 AND type = 'Season' LIMIT 1",
    )
    .bind(tv)
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    sqlx::query("SET CONSTRAINTS ALL IMMEDIATE")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query(
        "ANALYZE media_entities, media_presentations, media_versions,
                 people, person_credits, user_item_data",
    )
    .execute(&mut *tx)
    .await
    .unwrap();
    let btrees: Vec<String> = sqlx::query_scalar(
        "SELECT indexname::text FROM pg_indexes WHERE schemaname = 'public'
         AND tablename IN ('media_entities', 'user_item_data', 'person_credits')
         AND indexdef LIKE '% USING btree %'",
    )
    .fetch_all(&mut *tx)
    .await
    .unwrap();

    // The single-connection pool captures only the SQL. Replay its bindings in
    // the transaction that can see the fixtures, with normal planner settings.
    macro_rules! check_page {
        ($case:literal, $call:expr, [$($bind:expr),+ $(,)?], $rows:expr, $indexes:expr $(, $fetch:ident)? $(,)?) => {{
            clear_search_statements(&capture).await;
            $call.await.unwrap();
            let statements: Vec<String> = sqlx::query_scalar(
                "SELECT statement FROM pg_prepared_statements
                 WHERE statement LIKE '%media_entities%'
                   AND statement NOT LIKE '%pg_prepared_statements%'",
            )
            .fetch_all(&capture)
            .await
            .unwrap();
            assert_eq!(statements.len(), 1, "{} SQL {statements:#?}", $case);
            let query = |sql: String| sqlx::query(sqlx::AssertSqlSafe(sql))$(.bind($bind))+;
            let plan = query(format!(
                "EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF, FORMAT JSON) {}",
                statements[0]
            ))
            .fetch_one(&mut *tx)
            .await
            .unwrap();
            assert_core_page_plan($case, &plan.get(0), $rows, &btrees, $indexes);
            $(query(statements[0].clone()).$fetch(&mut *tx).await.unwrap())?
        }};
    }

    let page = ItemQuery {
        collapse_media_versions: true,
        skip_total_count: true,
        limit: Some(20),
        ..Default::default()
    };
    let latest = ItemQuery {
        library_id: Some(movies),
        library_ids: Some(visible.clone()),
        item_types: Some(vec!["Movie".into()]),
        sort_by: Some("DateCreated".into()),
        sort_order: Some("Descending".into()),
        ..page.clone()
    };
    check_page!(
        "Home Latest",
        items::query_items(&capture, &latest),
        [movies, &visible, 0_i64, 20_i64],
        20,
        &[&[
            "media_entities_library_type_created_idx",
            "media_entities_catalog_type_created_idx",
            "media_entities_catalog_created_idx",
        ]],
    );

    // Items joins sort_user_data first and filters user_data with EXISTS.
    // Only the dedicated Resume page also requires a non-null last_played_date,
    // which makes the partial resume index eligible.
    let resumable = ItemQuery {
        user_id: Some(user),
        library_ids: Some(visible.clone()),
        is_resumable: Some(true),
        sort_by: Some("DatePlayed".into()),
        sort_order: Some("Descending".into()),
        ..page.clone()
    };
    check_page!(
        "Items IsResumable",
        items::query_items(&capture, &resumable),
        [user, &visible, user, 0_i64, 20_i64],
        20,
        &[
            &["user_item_data_pkey"],
            &["idx_media_entities_user_data_key"]
        ],
    );
    check_page!(
        "Home Resume",
        playstate::get_resume_item_page(
            &capture, user, &visible, None, None, None, None, false, 0, 20,
        ),
        [
            user,
            &visible,
            None::<i64>,
            None::<Vec<String>>,
            None::<i32>,
            None::<Vec<String>>,
            false,
            0_i64,
            20_i64,
        ],
        20,
        &[
            &["idx_user_item_data_resume_page"],
            &["idx_media_entities_user_data_key"],
        ],
    );

    let credit_index: &[&[&str]] = &[&["person_credits_identity_library_idx"]];
    let person_ids = vec![format!("{prefix}1024")];
    let by_person = ItemQuery {
        person_ids: Some(person_ids.clone()),
        ..latest
    };
    check_page!(
        "Items PersonIds",
        items::query_items(&capture, &by_person),
        [
            movies,
            &visible,
            &person_ids,
            movies,
            &visible,
            0_i64,
            20_i64
        ],
        1,
        credit_index,
    );

    // /Persons searches names via matched_people, then hydrates the visible
    // records for that page. The unfiltered taxonomy has no identity predicate.
    let actor = "actor 1024";
    let pattern = format!("%{actor}%");
    let video_types: &[&str] = &["Movie", "Series", "Season", "Episode", "Video", "Trailer"];
    let person = check_page!(
        "/Persons search",
        taxonomy::list_person_page(
            &capture,
            video_types,
            &visible,
            None,
            None,
            true,
            None,
            None,
            false,
            Some(actor),
            false,
            false,
            0,
            20,
        ),
        [
            video_types,
            &visible,
            None::<Vec<String>>,
            None::<i64>,
            true,
            None::<i32>,
            None::<Vec<String>>,
            false,
            None::<Vec<i64>>,
            actor,
            &pattern,
            0_i64,
            20_i64,
        ],
        1,
        credit_index,
        fetch_one,
    );
    // The totals CTE emits one row even when the page is empty.
    assert_eq!(person.get::<i64, _>("total"), 1);
    assert_eq!(person.get::<String, _>("taxonomy_name"), "Actor 1024");
    let names = vec![actor.to_string()];
    check_page!(
        "/Persons visible records",
        people::get_by_names_in_libraries(&capture, &names, &visible, VisibilityPolicy::default()),
        [&names, &visible, None::<i32>, None::<Vec<String>>, false],
        1,
        credit_index,
    );
    let visible_people = check_page!(
        "Visible people page",
        people::list_page_in_libraries(
            &capture,
            &visible,
            VisibilityPolicy::default(),
            Some(actor),
            false,
            false,
            false,
            0,
            20,
        ),
        [&visible, actor, &pattern, 0_i64, 20_i64],
        1,
        credit_index,
        fetch_all,
    );
    assert_eq!(visible_people.len(), 1);
    assert_eq!(visible_people[0].get::<String, _>("name"), "Actor 1024");

    let browse = ItemQuery {
        library_ids: Some(visible.clone()),
        sort_by: Some("ParentIndexNumber".into()),
        ..page
    };
    let seasons = ItemQuery {
        series_id: Some(series),
        item_type: Some("Season".into()),
        ..browse.clone()
    };
    check_page!(
        "Show seasons",
        items::query_items(&capture, &seasons),
        [&visible, series, "Season", 0_i64, 20_i64],
        2,
        &[&["media_entities_series_idx"]],
    );
    let episodes = ItemQuery {
        season_id: Some(season),
        item_type: Some("Episode".into()),
        ..browse
    };
    // SeasonId also matches episodes linked only by parent_id.
    check_page!(
        "Season episodes",
        items::query_items(&capture, &episodes),
        [&visible, season, season, "Episode", 0_i64, 20_i64],
        10,
        &[
            &[
                "media_entities_season_idx",
                "media_entities_episode_season_created_idx"
            ],
            &["media_entities_parent_idx"],
        ],
    );

    tx.rollback().await.unwrap();
    // Other tests may have committed unrelated rows while this one ran.
    let leftovers: bool = sqlx::query_scalar(
        r#"SELECT EXISTS (
               SELECT 1 FROM libraries WHERE id = ANY($1)
               UNION ALL SELECT 1 FROM media_entities WHERE library_id = ANY($1)
               UNION ALL SELECT 1 FROM media_presentations WHERE library_id = ANY($1)
               UNION ALL SELECT 1 FROM media_versions WHERE library_id = ANY($1)
               UNION ALL SELECT 1 FROM person_credits WHERE library_id = ANY($1)
               UNION ALL SELECT 1 FROM users WHERE id = ANY($2)
               UNION ALL SELECT 1 FROM user_item_data WHERE user_id = ANY($2)
               UNION ALL SELECT 1 FROM people WHERE identity_key LIKE $3
           )"#,
    )
    .bind(&libraries[..])
    .bind(&users)
    .bind(format!("{prefix}%"))
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(!leftovers, "rollback left rows for {prefix}");
    })
    .await;
}
