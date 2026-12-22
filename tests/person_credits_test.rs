use emby_db::pool::{create_pool, run_migrations};
use uuid::Uuid;

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn person_credit_trigger_skips_noop_updates_and_tolerates_imported_values() {
    let database_url = std::env::var("TEST_DATABASE_URL")
        .or_else(|_| std::env::var("DATABASE_URL"))
        .unwrap_or_else(|_| "postgres://linlang:password@localhost:5432/linlang_test".into());
    let pool = create_pool(&database_url, 2)
        .await
        .expect("Cannot connect to test database");
    run_migrations(&pool)
        .await
        .expect("Test database migration failed");

    let library_id = Uuid::new_v4();
    let entity_id = Uuid::new_v4();
    sqlx::query("INSERT INTO libraries (id, name, type) VALUES ($1, $2, 'movies')")
        .bind(library_id)
        .bind(format!("Person credit trigger {library_id}"))
        .execute(&pool)
        .await
        .expect("Cannot create test library");
    sqlx::query(
        r#"INSERT INTO media_entities (id, library_id, name, type, people)
           VALUES ($1, $2, 'Trigger test', 'Movie',
                   '[{"Id":"tmdb-person-1","Name":"Actor","Type":"Actor","SortOrder":"bad"}]')"#,
    )
    .bind(entity_id)
    .bind(library_id)
    .execute(&pool)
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
