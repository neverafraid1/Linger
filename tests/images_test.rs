use emby_db::repo::{images, items, libraries, users};
use serde_json::Value;
use uuid::Uuid;

use crate::common::{TestApp, empty_media_insert, insert_test_library, test_pool};

#[tokio::test]
#[ignore = "requires PostgreSQL 18"]
async fn listing_after_missing_backdrop_returns_compacted_deletion_indices() {
    let app = TestApp::spawn().await;
    let pool = test_pool().await;
    let suffix = Uuid::new_v4().simple().to_string();
    let (admin, token, _) = app
        .create_and_login_user(&pool, &format!("backdrops-{suffix}"), true)
        .await;
    let library = insert_test_library(&pool, &format!("Artwork {suffix}"), "movies").await;
    let mut movie = empty_media_insert(format!("Movie {suffix}"), "Movie", library);
    movie.path = Some(format!("/media/{suffix}.mkv"));
    let (id, entity, _) = items::insert_with_status(&pool, &movie).await.unwrap();
    let endpoint = format!("/Items/{id}/Images");

    // Three different 1x1 PNGs (red, green, blue) ensure distinct blob paths.
    for png in [
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC",
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGNg+M8AAAICAQB7CYF4AAAAAElFTkSuQmCC",
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGNgYPgPAAEDAQAIicLsAAAAAElFTkSuQmCC",
    ] {
        let response = app
            .post_auth(&format!("{endpoint}/Backdrop"), &token)
            .body(png)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 204);
    }
    let original = images::list_owner_images_ordered(&pool, "Entity", entity)
        .await
        .unwrap();
    let [missing, a, b] = original.as_slice() else {
        panic!("expected three backdrops");
    };
    assert_eq!(
        [missing.image_index, a.image_index, b.image_index],
        [0, 1, 2]
    );
    tokio::fs::remove_file(&missing.path).await.unwrap();

    let response = app.get_auth(&endpoint, &token).send().await.unwrap();
    assert_eq!(response.status(), 200);
    let listed: Vec<Value> = response.json().await.unwrap();
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[0]["Path"], a.path);
    assert_eq!(listed[1]["Path"], b.path);
    let indices: Vec<_> = listed
        .iter()
        .map(|row| row["ImageIndex"].as_i64().unwrap())
        .collect();
    assert_eq!(indices, [0, 1]);

    let response = app
        .delete_auth(&format!("{endpoint}/Backdrop/{}", indices[0]), &token)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 204);
    let remaining = images::list_owner_images_ordered(&pool, "Entity", entity)
        .await
        .unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].id, b.id);
    assert_eq!(remaining[0].image_index, 0);
    assert_eq!(remaining[0].path, b.path);
    assert!(tokio::fs::try_exists(&b.path).await.unwrap());

    libraries::delete(&pool, library).await.unwrap();
    users::delete(&pool, admin).await.unwrap();
}
