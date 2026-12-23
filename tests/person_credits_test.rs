use crate::common::test_pool;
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
