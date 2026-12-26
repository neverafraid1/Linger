use crate::common::{
    TestApp, empty_media_insert, insert_test_library, test_database_url, test_pool,
};
use emby_db::repo::{items, libraries, people, taxonomy, users};
use serde_json::{Value, json};
use sqlx::{Connection, Executor, Row};
use uuid::Uuid;

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn person_credit_trigger_skips_noop_updates_and_tolerates_imported_values() {
    let pool = test_pool().await;

    let suffix = Uuid::new_v4().simple().to_string();
    let library_id: i64 =
        sqlx::query_scalar("INSERT INTO libraries (name, type) VALUES ($1, 'movies') RETURNING id")
            .bind(format!("Person credit trigger {suffix}"))
            .fetch_one(&pool)
            .await
            .expect("Cannot create test library");
    let entity_id: i64 = sqlx::query_scalar(
        r#"INSERT INTO media_entities (library_id, name, type, people)
           VALUES ($1, 'Trigger test', 'Movie',
                   '[{"Id":"tmdb-person-1","Name":"Actor","Type":"Actor","SortOrder":"bad"}]')
           RETURNING id"#,
    )
    .bind(library_id)
    .fetch_one(&pool)
    .await
    .expect("Malformed imported sort order should fall back to array order");

    let sort_order: i32 =
        sqlx::query_scalar("SELECT sort_order FROM person_credits WHERE entity_id = $1")
            .bind(entity_id)
            .fetch_one(&pool)
            .await
            .expect("Cannot query synchronized credit");
    assert_eq!(sort_order, 0);

    sqlx::query("UPDATE person_credits SET role = 'preserved' WHERE entity_id = $1")
        .bind(entity_id)
        .execute(&pool)
        .await
        .expect("Cannot mark synchronized credit");
    sqlx::query("UPDATE media_entities SET people = people WHERE id = $1")
        .bind(entity_id)
        .execute(&pool)
        .await
        .expect("No-op people update failed");
    let role: String = sqlx::query_scalar("SELECT role FROM person_credits WHERE entity_id = $1")
        .bind(entity_id)
        .fetch_one(&pool)
        .await
        .expect("Cannot query preserved credit");
    assert_eq!(role, "preserved");

    sqlx::query("UPDATE media_entities SET people = '{}'::jsonb WHERE id = $1")
        .bind(entity_id)
        .execute(&pool)
        .await
        .expect("Non-array imported people value should be accepted");
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM person_credits WHERE entity_id = $1")
        .bind(entity_id)
        .fetch_one(&pool)
        .await
        .expect("Cannot count synchronized credits");
    assert_eq!(count, 0);

    sqlx::query("DELETE FROM libraries WHERE id = $1")
        .bind(library_id)
        .execute(&pool)
        .await
        .expect("Cannot remove test library");
}

fn response_names(body: &Value) -> Vec<String> {
    body["Items"]
        .as_array()
        .expect("response must include Items array")
        .iter()
        .map(|item| {
            item["Name"]
                .as_str()
                .expect("person item must include Name")
                .to_string()
        })
        .collect()
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn persons_fast_path_ordering_dedup_visibility_paging_and_fallbacks() {
    let app = TestApp::spawn().await;
    let pool = test_pool().await;
    let suffix = Uuid::new_v4().simple().to_string();

    let lib_a = insert_test_library(&pool, &format!("PersonsFastA_{suffix}"), "movies").await;
    let lib_b = insert_test_library(&pool, &format!("PersonsFastB_{suffix}"), "tvshows").await;
    let lib_hidden =
        insert_test_library(&pool, &format!("PersonsFastHidden_{suffix}"), "movies").await;

    let username = format!("persons_fast_{suffix}");
    let policy = json!({
        "IsAdministrator": false,
        "IsDisabled": false,
        "EnableAllFolders": false,
        "EnabledFolders": [lib_a.to_string(), lib_b.to_string()],
        "EnableAllDevices": true,
    });
    let user_id = users::insert(&pool, &username, "", &policy, &json!({}))
        .await
        .expect("Cannot create restricted user");
    let token = app
        .authenticate_token(&username, &format!("dev-{username}"))
        .await;

    let key_alice_1 = format!("pf-{suffix}-alice-1");
    let key_alice_2 = format!("pf-{suffix}-alice-2");
    let key_alice_hidden = format!("pf-{suffix}-alice-3");
    let key_bravo = format!("pf-{suffix}-bravo");
    let key_charlie = format!("pf-{suffix}-charlie");
    let key_delta = format!("pf-{suffix}-delta");
    let key_edith_1 = format!("pf-{suffix}-edith-1");
    let key_edith_2 = format!("pf-{suffix}-edith-2");
    let key_hidden = format!("pf-{suffix}-hidden");
    let key_orphan = format!("pf-{suffix}-orphan");

    let mut movie_1 = empty_media_insert(format!("MovieOne_{suffix}"), "Movie", lib_a);
    movie_1.path = Some(format!("/media/pf_{suffix}/m1.mkv"));
    movie_1.people = json!([
        {"Id": key_charlie, "Name": "Charlie", "Type": "Actor"},
        {"Id": key_alice_1, "Name": "Alice", "Type": "Actor"}
    ]);
    let movie_1_id = items::insert(&pool, &movie_1).await.unwrap();
    people::materialize_item_credits(&pool, movie_1_id)
        .await
        .unwrap();

    // Separate identities with different ASCII and Unicode casing for case-insensitive dedup.
    let mut movie_2 = empty_media_insert(format!("MovieTwo_{suffix}"), "Movie", lib_a);
    movie_2.path = Some(format!("/media/pf_{suffix}/m2.mkv"));
    movie_2.people = json!([
        {"Id": key_alice_2, "Name": "alice", "Type": "Actor"},
        {"Id": key_edith_1, "Name": "Édith Piaf", "Type": "Actor"},
        {"Id": key_edith_2, "Name": "édith piaf", "Type": "Actor"}
    ]);
    let movie_2_id = items::insert(&pool, &movie_2).await.unwrap();
    people::materialize_item_credits(&pool, movie_2_id)
        .await
        .unwrap();

    // Non-Movie video type in lib_a to verify IncludeItemTypes=Movie fallback.
    let mut trailer_1 = empty_media_insert(format!("TrailerOne_{suffix}"), "Trailer", lib_a);
    trailer_1.path = Some(format!("/media/pf_{suffix}/t1.mkv"));
    trailer_1.people = json!([
        {"Id": key_bravo, "Name": "Bravo", "Type": "Actor"}
    ]);
    let trailer_1_id = items::insert(&pool, &trailer_1).await.unwrap();
    people::materialize_item_credits(&pool, trailer_1_id)
        .await
        .unwrap();

    // Second visible library with a shared actor and a library-exclusive actor.
    let mut series_1 = empty_media_insert(format!("SeriesOne_{suffix}"), "Series", lib_b);
    series_1.is_folder = true;
    series_1.path = Some(format!("/media/pf_{suffix}/series_one"));
    series_1.people = json!([
        {"Id": key_delta, "Name": "Delta", "Type": "Actor"},
        {"Id": key_alice_1, "Name": "Alice", "Type": "Actor"}
    ]);
    let series_1_id = items::insert(&pool, &series_1).await.unwrap();
    people::materialize_item_credits(&pool, series_1_id)
        .await
        .unwrap();

    // Hidden library actor (sorts before Alice) must stay invisible and uncounted.
    let mut hidden_movie = empty_media_insert(format!("HiddenMovie_{suffix}"), "Movie", lib_hidden);
    hidden_movie.path = Some(format!("/media/pf_{suffix}/hidden.mkv"));
    hidden_movie.people = json!([
        {"Id": key_hidden, "Name": "Aardvark Hidden", "Type": "Actor"},
        {"Id": key_alice_hidden, "Name": "ALICE", "Type": "Actor"}
    ]);
    let hidden_movie_id = items::insert(&pool, &hidden_movie).await.unwrap();
    people::materialize_item_credits(&pool, hidden_movie_id)
        .await
        .unwrap();

    // Orphan person with no credits must never appear.
    sqlx::query("INSERT INTO people (identity_key, name) VALUES ($1, 'Aaa Orphan')")
        .bind(&key_orphan)
        .execute(&pool)
        .await
        .unwrap();

    let fetch_persons = |query: &str| {
        let app_client = app.client.clone();
        let url = format!("{}/Persons?UserId={user_id}{query}", app.base_url);
        let token = token.clone();
        async move {
            let resp = app_client
                .get(&url)
                .header("X-Emby-Token", &token)
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), 200, "GET {url} failed");
            resp.json::<Value>().await.unwrap()
        }
    };

    let expected_asc = vec![
        "Alice".to_string(),
        "Bravo".to_string(),
        "Charlie".to_string(),
        "Delta".to_string(),
        "Édith Piaf".to_string(),
    ];
    let mut expected_desc = expected_asc.clone();
    expected_desc.reverse();

    // 1. Cold-cache EnableTotalRecordCount=false must return items with TotalRecordCount=0
    //    and must not poison the cached total count for subsequent requests.
    let no_total = fetch_persons("&StartIndex=0&Limit=2&EnableTotalRecordCount=false").await;
    assert_eq!(no_total["TotalRecordCount"], 0);
    assert_eq!(response_names(&no_total), vec!["Alice", "Bravo"]);

    let no_total_mixed = fetch_persons("&StartIndex=2&Limit=2&EnableTotalRecordCount=False").await;
    assert_eq!(no_total_mixed["TotalRecordCount"], 0);
    assert_eq!(response_names(&no_total_mixed), vec!["Charlie", "Delta"]);

    // 2. Unfiltered ASC and DESC ordering, dedup, and multi-library visibility isolation.
    let asc = fetch_persons("&SortOrder=Ascending").await;
    assert_eq!(asc["TotalRecordCount"], 5);
    assert_eq!(response_names(&asc), expected_asc);

    let desc = fetch_persons("&SortOrder=Descending").await;
    assert_eq!(desc["TotalRecordCount"], 5);
    assert_eq!(response_names(&desc), expected_desc);

    // 3. Pagination across pages shares TotalRecordCount and returns exact slices.
    let page_1 = fetch_persons("&StartIndex=0&Limit=2").await;
    assert_eq!(page_1["TotalRecordCount"], 5);
    assert_eq!(response_names(&page_1), vec!["Alice", "Bravo"]);

    let page_2 = fetch_persons("&StartIndex=2&Limit=2").await;
    assert_eq!(page_2["TotalRecordCount"], 5);
    assert_eq!(response_names(&page_2), vec!["Charlie", "Delta"]);

    let page_3 = fetch_persons("&StartIndex=4&Limit=2").await;
    assert_eq!(page_3["TotalRecordCount"], 5);
    assert_eq!(response_names(&page_3), vec!["Édith Piaf"]);

    let past_end = fetch_persons("&StartIndex=10&Limit=2").await;
    assert_eq!(past_end["TotalRecordCount"], 5);
    assert!(response_names(&past_end).is_empty());

    let zero_limit = fetch_persons("&Limit=0").await;
    assert_eq!(zero_limit["TotalRecordCount"], 5);
    assert!(response_names(&zero_limit).is_empty());

    let desc_page_1 = fetch_persons("&SortOrder=Descending&StartIndex=0&Limit=2").await;
    assert_eq!(desc_page_1["TotalRecordCount"], 5);
    assert_eq!(response_names(&desc_page_1), vec!["Édith Piaf", "Delta"]);

    // Warm-cache EnableTotalRecordCount=false must still report 0.
    let no_total_warm = fetch_persons("&StartIndex=0&Limit=2&EnableTotalRecordCount=false").await;
    assert_eq!(no_total_warm["TotalRecordCount"], 0);
    assert_eq!(response_names(&no_total_warm), vec!["Alice", "Bravo"]);

    // 4. Filtered fallbacks: ParentId, SearchTerm, and IncludeItemTypes.
    let parent_a = fetch_persons(&format!("&ParentId={lib_a}")).await;
    assert_eq!(parent_a["TotalRecordCount"], 4);
    assert_eq!(
        response_names(&parent_a),
        vec!["Alice", "Bravo", "Charlie", "Édith Piaf"]
    );

    let parent_b = fetch_persons(&format!("&ParentId={lib_b}")).await;
    assert_eq!(parent_b["TotalRecordCount"], 2);
    assert_eq!(response_names(&parent_b), vec!["Alice", "Delta"]);

    let searched = fetch_persons("&SearchTerm=charl").await;
    assert_eq!(searched["TotalRecordCount"], 1);
    assert_eq!(response_names(&searched), vec!["Charlie"]);

    let movies_only = fetch_persons("&IncludeItemTypes=Movie").await;
    assert_eq!(movies_only["TotalRecordCount"], 3);
    assert_eq!(
        response_names(&movies_only),
        vec!["Alice", "Charlie", "Édith Piaf"]
    );

    let series_only = fetch_persons("&IncludeItemTypes=Series").await;
    assert_eq!(series_only["TotalRecordCount"], 2);
    assert_eq!(response_names(&series_only), vec!["Alice", "Delta"]);

    // 5. Direct repository fast-path and backwards-compatible list_person_page_scoped parity.
    let visible = [lib_a, lib_b];
    let fast_total = taxonomy::count_person_taxonomy_fast(&pool, &visible)
        .await
        .unwrap();
    assert_eq!(fast_total, 5);
    let fast_page = taxonomy::list_person_page_fast(&pool, &visible, false, 1, 2)
        .await
        .unwrap();
    assert_eq!(fast_page, vec!["Bravo", "Charlie"]);
    let video_types = ["Movie", "Series", "Season", "Episode", "Video", "Trailer"];
    let scoped_empty_page = taxonomy::list_person_page_scoped(
        &pool,
        &video_types,
        &visible,
        None,
        None,
        true,
        None,
        None,
        false,
        None,
        None,
        false,
        false,
        10,
        2,
    )
    .await
    .unwrap();
    assert_eq!(scoped_empty_page, vec![(None, 5)]);

    // 6. Refreshed localized people.name differing from person_credits.name must stay
    //    aligned across TotalRecordCount, Items, and GET /Persons/{name}.
    sqlx::query("UPDATE people SET name = 'Tom Cruise' WHERE identity_key = $1")
        .bind(&key_charlie)
        .execute(&pool)
        .await
        .unwrap();
    // Bust taxonomy cache via a quick direct query + uncached route check:
    // Use a fresh restricted user with identical library scope to bypass any cached key.
    let username_2 = format!("persons_fast_loc_{suffix}");
    let user_id_2 = users::insert(&pool, &username_2, "", &policy, &json!({}))
        .await
        .expect("Cannot create localized test user");
    let token_2 = app
        .authenticate_token(&username_2, &format!("dev-{username_2}"))
        .await;
    let loc_resp = app
        .client
        .get(format!("{}/Persons?UserId={user_id_2}", app.base_url))
        .header("X-Emby-Token", &token_2)
        .send()
        .await
        .unwrap();
    assert_eq!(loc_resp.status(), 200);
    let loc_body: Value = loc_resp.json().await.unwrap();
    let loc_names = response_names(&loc_body);
    assert_eq!(loc_body["TotalRecordCount"], loc_names.len() as i64);
    assert_eq!(
        loc_names,
        vec!["Alice", "Bravo", "Delta", "Tom Cruise", "Édith Piaf"]
    );
    let detail_resp = app
        .client
        .get(format!(
            "{}/Persons/Tom%20Cruise?UserId={user_id_2}",
            app.base_url
        ))
        .header("X-Emby-Token", &token_2)
        .send()
        .await
        .unwrap();
    assert_eq!(
        detail_resp.status(),
        200,
        "GET /Persons/{{name}} must resolve refreshed people.name"
    );
    let detail_body: Value = detail_resp.json().await.unwrap();
    assert_eq!(detail_body["Name"], "Tom Cruise");

    // Cleanup test fixtures.
    users::delete(&pool, user_id_2).await.unwrap();
    users::delete(&pool, user_id).await.unwrap();
    for lib_id in [lib_a, lib_b, lib_hidden] {
        libraries::delete(&pool, lib_id).await.unwrap();
    }
    sqlx::query("DELETE FROM people WHERE identity_key LIKE $1")
        .bind(format!("pf-{suffix}-%"))
        .execute(&pool)
        .await
        .unwrap();
}

async fn with_isolated_person_planner_db<F>(
    test: impl FnOnce(sqlx::PgPool, sqlx::PgPool) -> F + Send + 'static,
) where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    let maintenance = test_pool().await;
    let name = format!("linlang_person_plan_test_{}", Uuid::new_v4().simple());
    let mut url = reqwest::Url::parse(&test_database_url()).unwrap();
    url.set_path(&name);
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE {name}")))
        .execute(&maintenance)
        .await
        .unwrap();

    let result = tokio::spawn(async move {
        let pool = emby_db::pool::create_pool(url.as_str(), 2).await.unwrap();
        emby_db::pool::run_migrations(&pool).await.unwrap();
        let capture = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect(url.as_str())
            .await
            .unwrap();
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

fn collect_plan_nodes(root: &Value) -> Vec<&Value> {
    let mut out = Vec::new();
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        out.push(node);
        if let Some(children) = node["Plans"].as_array() {
            stack.extend(children.iter());
        }
    }
    out
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn persons_fast_path_explain_uses_ascii_sort_index_without_seq_scans() {
    with_isolated_person_planner_db(|pool, capture| async move {
        let prefix = format!("plan-person-{}-", Uuid::new_v4().simple());
        let movies: i64 = sqlx::query_scalar(
            "INSERT INTO libraries (name, type) VALUES ($1, 'movies') RETURNING id",
        )
        .bind(format!("{prefix}movies"))
        .fetch_one(&pool)
        .await
        .unwrap();
        let archive: i64 = sqlx::query_scalar(
            "INSERT INTO libraries (name, type) VALUES ($1, 'movies') RETURNING id",
        )
        .bind(format!("{prefix}archive"))
        .fetch_one(&pool)
        .await
        .unwrap();

        // Seed 2,000 visible actors in `movies` (also credited in `archive`) plus
        // 500 archive-only actors so visibility filtering is non-trivial.
        sqlx::query(
            r#"INSERT INTO media_entities (library_id, type, name, sort_name, people)
               SELECT $1, 'Movie', 'Visible Movie ' || i, 'visible movie ' || i,
                      jsonb_build_array(jsonb_build_object(
                          'Id', $2::text || lpad(i::text, 5, '0'),
                          'Name', 'Actor ' || lpad(i::text, 5, '0'),
                          'Type', 'Actor'
                      ))
               FROM generate_series(1, 2000) AS g(i)"#,
        )
        .bind(movies)
        .bind(&prefix)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO media_entities (library_id, type, name, sort_name, people)
               SELECT $1, 'Movie', 'Archive Movie ' || i, 'archive movie ' || i,
                      jsonb_build_array(jsonb_build_object(
                          'Id', $2::text || lpad(i::text, 5, '0'),
                          'Name', 'Actor ' || lpad(i::text, 5, '0'),
                          'Type', 'Actor'
                      ))
               FROM generate_series(1, 2500) AS g(i)"#,
        )
        .bind(archive)
        .bind(&prefix)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO people (identity_key, name, overview)
             SELECT DISTINCT identity_key, name, repeat('biography ', 60) FROM person_credits",
        )
        .execute(&pool)
        .await
        .unwrap();
        // Committed VACUUM (ANALYZE) via simple query protocol sets visibility map
        // bits so PG18 uses Index Only Scans just as it does on a production catalog.
        pool.execute(
            "VACUUM (ANALYZE) media_entities, people, person_credits, person_library_credits",
        )
        .await
        .unwrap();

        let visible = vec![movies];

        for (label, descending) in [("fast page ASC", false), ("fast page DESC", true)] {
            {
                let mut conn = capture.acquire().await.unwrap();
                conn.clear_cached_statements().await.unwrap();
            }
            let page = taxonomy::list_person_page_fast(&capture, &visible, descending, 0, 50)
                .await
                .unwrap();
            assert_eq!(page.len(), 50, "{label} must return 50 names");

            let statements: Vec<String> = sqlx::query_scalar(
                "SELECT statement FROM pg_prepared_statements
                 WHERE statement LIKE '%FROM people p%'
                   AND statement NOT LIKE '%pg_prepared_statements%'",
            )
            .fetch_all(&capture)
            .await
            .unwrap();
            assert_eq!(statements.len(), 1, "{label} SQL: {statements:#?}");

            let explain_row = sqlx::query(sqlx::AssertSqlSafe(format!(
                "EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF, FORMAT JSON) {}",
                statements[0]
            )))
            .bind(&visible)
            .bind(0_i64)
            .bind(50_i64)
            .fetch_one(&pool)
            .await
            .unwrap();
            let plan: Value = explain_row.get(0);
            let root = &plan[0]["Plan"];
            assert_eq!(
                root["Actual Rows"].as_f64(),
                Some(50.0),
                "{label} unexpected row count:\n{plan:#}"
            );

            let nodes = collect_plan_nodes(root);
            let used_ascii_idx = nodes.iter().any(|node| {
                node["Index Name"].as_str() == Some("people_ascii_sort_name_idx")
                    && node["Actual Loops"].as_f64().is_some_and(|n| n > 0.0)
            });
            assert!(
                used_ascii_idx,
                "{label} must use people_ascii_sort_name_idx:\n{plan:#}"
            );

            let used_credit_idx = nodes.iter().any(|node| {
                node["Index Name"].as_str() == Some("person_credits_identity_library_idx")
                    && node["Actual Loops"].as_f64().is_some_and(|n| n > 0.0)
            });
            assert!(
                used_credit_idx,
                "{label} must use person_credits_identity_library_idx:\n{plan:#}"
            );

            for node in &nodes {
                let rel = node["Relation Name"].as_str();
                assert_ne!(
                    rel,
                    Some("media_entities"),
                    "{label} must not touch media_entities:\n{plan:#}"
                );
                if node["Node Type"] == "Seq Scan" {
                    assert!(
                        !matches!(rel, Some("person_credits" | "media_entities" | "people")),
                        "{label} must not Seq Scan {rel:?}:\n{plan:#}"
                    );
                }
            }
        }

        // Verify fast count uses the single-table reference-counted
        // `person_library_credits` rollup + `Index Only Scan` on
        // `people_identity_name_cover_idx` (`Heap Fetches == 0`), never scanning
        // `media_entities`, `person_credits`, or the `people` heap.
        {
            let mut conn = capture.acquire().await.unwrap();
            conn.clear_cached_statements().await.unwrap();
        }
        let total = taxonomy::count_person_taxonomy_fast(&capture, &visible)
            .await
            .unwrap();
        assert_eq!(total, 2000);

        let count_statements: Vec<String> = sqlx::query_scalar(
            "SELECT statement FROM pg_prepared_statements
             WHERE statement LIKE '%FROM person_library_credits%'
               AND statement NOT LIKE '%pg_prepared_statements%'",
        )
        .fetch_all(&capture)
        .await
        .unwrap();
        assert_eq!(
            count_statements.len(),
            1,
            "fast count SQL: {count_statements:#?}"
        );

        let count_explain_row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "EXPLAIN (ANALYZE, BUFFERS, COSTS OFF, TIMING OFF, SUMMARY OFF, FORMAT JSON) {}",
            count_statements[0]
        )))
        .bind(&visible)
        .fetch_one(&pool)
        .await
        .unwrap();
        let count_plan: Value = count_explain_row.get(0);
        let count_nodes = collect_plan_nodes(&count_plan[0]["Plan"]);
        assert!(
            count_nodes
                .iter()
                .any(|node| node["Relation Name"].as_str() == Some("person_library_credits")),
            "fast count must query person_library_credits:\n{count_plan:#}"
        );
        let used_people_cover_ios = count_nodes.iter().any(|node| {
            node["Node Type"].as_str() == Some("Index Only Scan")
                && node["Index Name"].as_str() == Some("people_identity_name_cover_idx")
                && node["Heap Fetches"].as_f64() == Some(0.0)
        });
        assert!(
            used_people_cover_ios,
            "fast count must use Index Only Scan (0 heap fetches) on people_identity_name_cover_idx:\n{count_plan:#}"
        );
        for node in &count_nodes {
            let rel = node["Relation Name"].as_str();
            assert!(
                !matches!(rel, Some("media_entities" | "person_credits")),
                "fast count must not touch {rel:?}:\n{count_plan:#}"
            );
            if rel == Some("people") {
                assert_eq!(
                    node["Node Type"].as_str(),
                    Some("Index Only Scan"),
                    "fast count must never heap-scan people:\n{count_plan:#}"
                );
            }
            assert_ne!(
                node["Node Type"].as_str(),
                Some("Sort"),
                "fast count must aggregate via HashAggregate without external Sort:\n{count_plan:#}"
            );
        }
    })
    .await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn person_library_set_counts_serves_clean_buckets_and_dirty_fallback() {
    with_isolated_person_planner_db(|pool, capture| async move {
        let lib_a = insert_test_library(&pool, "BucketLibA", "movies").await;
        let lib_b = insert_test_library(&pool, "BucketLibB", "movies").await;
        let movie_a: i64 = sqlx::query_scalar(
            "INSERT INTO media_entities (library_id, type, name, is_folder) VALUES ($1, 'Movie', 'Bucket Movie A', FALSE) RETURNING id",
        )
        .bind(lib_a)
        .fetch_one(&pool)
        .await
        .unwrap();
        let movie_b: i64 = sqlx::query_scalar(
            "INSERT INTO media_entities (library_id, type, name, is_folder) VALUES ($1, 'Movie', 'Bucket Movie B', FALSE) RETURNING id",
        )
        .bind(lib_b)
        .fetch_one(&pool)
        .await
        .unwrap();

        let shared_name_suffix = Uuid::new_v4().simple().to_string();
        let shared_name_upper = format!("Shared Actor {shared_name_suffix}");
        let shared_name_lower = shared_name_upper.to_lowercase();
        let ikey_a1 = format!("tmdb:bucket-a1-{shared_name_suffix}");
        let ikey_b1 = format!("tmdb:bucket-b1-{shared_name_suffix}");
        let ikey_only_b = format!("tmdb:bucket-b2-{shared_name_suffix}");

        // Two distinct identities sharing the same case-insensitive name across lib_a and lib_b,
        // plus one distinct actor only in lib_b.
        for (ikey, name) in [
            (&ikey_a1, shared_name_upper.as_str()),
            (&ikey_b1, shared_name_lower.as_str()),
            (&ikey_only_b, "Unique Bucket B Actor"),
        ] {
            sqlx::query(
                "INSERT INTO people (identity_key, name, search_text) VALUES ($1, $2, LOWER($2))",
            )
            .bind(ikey)
            .bind(name)
            .execute(&pool)
            .await
            .unwrap();
        }
        sqlx::query(
            r#"INSERT INTO person_credits (entity_id, library_id, identity_key, name, person_type, sort_order)
               VALUES ($1, $2, $3, $4, 'Actor', 0),
                      ($5, $6, $7, $8, 'Actor', 0),
                      ($5, $6, $9, 'Unique Bucket B Actor', 'Actor', 1)"#,
        )
        .bind(movie_a)
        .bind(lib_a)
        .bind(&ikey_a1)
        .bind(&shared_name_upper)
        .bind(movie_b)
        .bind(lib_b)
        .bind(&ikey_b1)
        .bind(&shared_name_lower)
        .bind(&ikey_only_b)
        .execute(&pool)
        .await
        .unwrap();

        // 1. Before refresh_library_item_counts, person_count_dirty is non-empty -> dirty fallback is exact.
        assert_eq!(
            emby_db::repo::taxonomy::count_person_taxonomy_fast(&pool, &[lib_a])
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            emby_db::repo::taxonomy::count_person_taxonomy_fast(&pool, &[lib_b])
                .await
                .unwrap(),
            2
        );
        assert_eq!(
            emby_db::repo::taxonomy::count_person_taxonomy_fast(&pool, &[lib_a, lib_b])
                .await
                .unwrap(),
            2,
            "case-insensitive duplicate actor names across libraries must not be double-counted"
        );

        // 2. Refreshing library item counts rebuilds person_library_set_counts and clears dirty slots.
        emby_db::repo::items::refresh_library_item_counts(&pool, lib_a)
            .await
            .unwrap();
        let dirty_after_refresh: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM person_count_dirty LIMIT 1)")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(!dirty_after_refresh, "refresh must clear person_count_dirty");

        // Clean read must execute person_library_set_counts without executing person_library_credits.
        {
            let mut conn = capture.acquire().await.unwrap();
            conn.clear_cached_statements().await.unwrap();
        }
        let _ = emby_db::repo::taxonomy::count_person_taxonomy_fast(&capture, &[lib_a, lib_b])
            .await
            .unwrap();
        let stmts: Vec<String> = sqlx::query_scalar(
            "SELECT statement FROM pg_prepared_statements
             WHERE statement LIKE '%person_library_credits%'
               AND statement NOT LIKE '%pg_prepared_statements%'",
        )
        .fetch_all(&capture)
        .await
        .unwrap();
        assert_eq!(stmts.len(), 1);
        let explain_row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF, FORMAT JSON) {}",
            stmts[0]
        )))
        .bind(vec![lib_a, lib_b])
        .fetch_one(&pool)
        .await
        .unwrap();
        let plan: Value = explain_row.get(0);
        let nodes = collect_plan_nodes(&plan[0]["Plan"]);
        let scanned_buckets = nodes.iter().any(|n| {
            n["Relation Name"].as_str() == Some("person_library_set_counts")
                && n["Actual Loops"].as_f64().unwrap_or(0.0) >= 1.0
        });
        assert!(
            scanned_buckets,
            "clean count must read person_library_set_counts:\n{plan:#}"
        );
        let executed_raw_credits = nodes.iter().any(|n| {
            n["Relation Name"].as_str() == Some("person_library_credits")
                && n["Actual Loops"].as_f64().unwrap_or(0.0) > 0.0
        });
        assert!(
            !executed_raw_credits,
            "clean count must short-circuit and never execute person_library_credits scan:\n{plan:#}"
        );

        assert_eq!(
            emby_db::repo::taxonomy::count_person_taxonomy_fast(&pool, &[lib_a, lib_b])
                .await
                .unwrap(),
            2
        );
        let (_, people_total_both) = emby_db::repo::people::people_page(
            &pool,
            &[lib_a, lib_b],
            emby_db::repo::VisibilityPolicy::default(),
            None,
            None,
            true,
            false,
            false,
            false,
            0,
            10,
            true,
        )
        .await
        .unwrap();
        assert_eq!(
            people_total_both, 3,
            "identity-keyed people_page count must return 3 distinct identities"
        );

        // 3. Renaming ikey_b1 to a new name marks dirty immediately and updates taxonomy count 2 -> 3.
        sqlx::query("UPDATE people SET name = 'Renamed Distinct Actor' WHERE identity_key = $1")
            .bind(&ikey_b1)
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(
            emby_db::repo::taxonomy::count_person_taxonomy_fast(&pool, &[lib_a, lib_b])
                .await
                .unwrap(),
            3
        );
    })
    .await;
}
