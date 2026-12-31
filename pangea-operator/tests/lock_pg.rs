use std::sync::Arc;
use std::time::Duration;

use pangea_operator::backend::StateLock;
use pangea_operator::error::Error;
use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;

static TABLE: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();

async fn pool(connections: u32) -> Option<PgPool> {
    let required = std::env::var("PANGEA_REQUIRE_TEST_DATABASE").is_ok_and(|v| v == "1");
    let url = match std::env::var("PANGEA_TEST_DATABASE_URL") {
        Ok(u) => u,
        Err(_) if required => {
            panic!("PANGEA_REQUIRE_TEST_DATABASE=1 and no PANGEA_TEST_DATABASE_URL")
        }
        Err(_) => return None,
    };
    Some(
        PgPoolOptions::new()
            .max_connections(connections)
            .acquire_timeout(Duration::from_secs(5))
            .connect(&url)
            .await
            .expect("PANGEA_TEST_DATABASE_URL connects"),
    )
}

async fn locks(connections: u32) -> Option<(PgPool, StateLock)> {
    let pool = pool(connections).await?;
    let locks = StateLock::new(Arc::new(pool.clone()));
    TABLE
        .get_or_init(|| async { locks.ensure_lock_table().await.unwrap() })
        .await;
    Some((pool, locks))
}

fn is_contended<T>(r: Result<T, Error>) -> bool {
    matches!(r, Err(Error::LockFailed(_)))
}

#[tokio::test]
async fn one_process_is_not_given_the_same_lock_twice() {
    let Some((_pool, locks)) = locks(4).await else {
        return;
    };
    let held = locks.try_acquire("pangea_lk", "twice", "a").await.unwrap();
    for _ in 0..5 {
        assert!(is_contended(
            locks.try_acquire("pangea_lk", "twice", "b").await
        ));
    }
    held.release().await.unwrap();
    let again = locks.try_acquire("pangea_lk", "twice", "b").await.unwrap();
    again.release().await.unwrap();
}

#[tokio::test]
async fn a_released_lock_is_free_whatever_connection_the_pool_hands_out() {
    let Some((pool, locks)) = locks(4).await else {
        return;
    };
    let held = locks.try_acquire("pangea_lk", "moved", "a").await.unwrap();
    let first = pool.acquire().await.unwrap();
    held.release().await.unwrap();
    assert!(!locks.is_locked("pangea_lk", "moved").await.unwrap());
    let other = locks.try_acquire("pangea_lk", "moved", "b").await.unwrap();
    assert!(locks.is_locked("pangea_lk", "moved").await.unwrap());
    other.release().await.unwrap();
    drop(first);
}

#[tokio::test]
async fn a_dropped_guard_frees_its_lock() {
    let Some((pool, locks)) = locks(4).await else {
        return;
    };
    let held = locks
        .try_acquire("pangea_lk", "dropped", "a")
        .await
        .unwrap();
    let first = pool.acquire().await.unwrap();
    drop(held);
    let again = locks
        .acquire_with_timeout("pangea_lk", "dropped", "b", 10)
        .await
        .unwrap();
    again.release().await.unwrap();
    drop(first);
}

#[tokio::test]
async fn held_locks_take_no_connection_from_the_pool() {
    let Some((pool, locks)) = locks(1).await else {
        return;
    };
    let mut held = Vec::new();
    for name in ["a", "b", "c"] {
        held.push(
            locks
                .try_acquire("pangea_lk_pool", name, "x")
                .await
                .unwrap(),
        );
    }
    let one: i32 = sqlx::query_scalar("SELECT 1")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(one, 1);
    for g in held {
        g.release().await.unwrap();
    }
}
