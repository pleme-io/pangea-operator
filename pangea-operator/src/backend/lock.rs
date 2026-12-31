//! PostgreSQL advisory locks for state locking.
//!
//! Uses PostgreSQL's advisory lock mechanism to prevent concurrent
//! modifications to the same template's state.
//!
//! A session advisory lock belongs to the connection that took it: only that
//! connection can release it, and it is granted again to that connection
//! however often it asks. So every lock has a connection of its own, outside
//! the pool, which lives exactly as long as its [`LockGuard`]. A lock whose
//! holder is gone is freed by Postgres when that connection ends, so there is
//! nothing to unlock by hand.

use crate::error::{Error, Result};
use sqlx::{Connection, PgConnection, PgPool};
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::time::Duration;
use tracing::{debug, info, warn};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// Manages state locks using PostgreSQL advisory locks.
#[derive(Clone)]
pub struct StateLock {
    pool: Arc<PgPool>,
}

/// Lock information for tracking.
///
/// Reserved for an upcoming admin/inspect API surface that lists
/// currently-held state locks fleet-wide. Suppress the dead-code
/// warning until the consumer lands.
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct LockInfo {
    pub lock_id: i64,
    pub schema_name: String,
    pub template_name: String,
    pub holder: String,
    pub acquired_at: chrono::DateTime<chrono::Utc>,
}

/// RAII guard for automatic lock release.
pub struct LockGuard {
    session: Option<PgConnection>,
    lock_id: i64,
}

impl StateLock {
    /// Create a new state lock manager.
    pub fn new(pool: Arc<PgPool>) -> Self {
        Self { pool }
    }

    async fn session(&self) -> Result<PgConnection> {
        let options = self.pool.connect_options();
        tokio::time::timeout(CONNECT_TIMEOUT, PgConnection::connect_with(&options))
            .await
            .map_err(|_| Error::Database(sqlx::Error::PoolTimedOut))?
            .map_err(Error::Database)
    }

    /// Try to acquire a lock for a template.
    ///
    /// Returns a LockGuard if successful, or an error if the lock is held.
    pub async fn try_acquire(
        &self,
        schema_name: &str,
        template_name: &str,
        holder: &str,
    ) -> Result<LockGuard> {
        let lock_id = compute_lock_id(schema_name, template_name);

        debug!(
            lock_id,
            schema_name, template_name, holder, "Trying to acquire lock"
        );

        let mut session = self.session().await?;
        let granted: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
            .bind(lock_id)
            .fetch_one(&mut session)
            .await
            .map_err(Error::Database)?;

        if granted {
            info!(lock_id, schema_name, template_name, "Lock acquired");

            // Record lock in tracking table (best effort)
            let _ = self
                .record_lock(lock_id, schema_name, template_name, holder)
                .await;

            Ok(LockGuard {
                session: Some(session),
                lock_id,
            })
        } else {
            let _ = session.close().await;
            warn!(
                lock_id,
                schema_name, template_name, "Lock held by another process"
            );
            Err(Error::LockFailed(format!(
                "State lock for {}/{} is held by another process",
                schema_name, template_name
            )))
        }
    }

    /// Wait to acquire a lock with timeout.
    pub async fn acquire_with_timeout(
        &self,
        schema_name: &str,
        template_name: &str,
        holder: &str,
        timeout_secs: u64,
    ) -> Result<LockGuard> {
        let lock_id = compute_lock_id(schema_name, template_name);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(timeout_secs);

        debug!(
            lock_id,
            schema_name, template_name, timeout_secs, "Waiting for lock"
        );

        while std::time::Instant::now() < deadline {
            match self.try_acquire(schema_name, template_name, holder).await {
                Ok(guard) => return Ok(guard),
                Err(Error::LockFailed(_)) => {
                    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                }
                Err(e) => return Err(e),
            }
        }

        Err(Error::Timeout(timeout_secs))
    }

    /// Check if a lock is held.
    pub async fn is_locked(&self, schema_name: &str, template_name: &str) -> Result<bool> {
        let lock_id = compute_lock_id(schema_name, template_name);

        let mut tx = self.pool.begin().await.map_err(Error::Database)?;
        let free: bool = sqlx::query_scalar("SELECT pg_try_advisory_xact_lock($1)")
            .bind(lock_id)
            .fetch_one(&mut *tx)
            .await
            .map_err(Error::Database)?;
        tx.rollback().await.map_err(Error::Database)?;
        Ok(!free)
    }

    /// Record lock acquisition in tracking table.
    async fn record_lock(
        &self,
        lock_id: i64,
        schema_name: &str,
        template_name: &str,
        holder: &str,
    ) -> Result<()> {
        sqlx::query(
            r#"
            INSERT INTO pangea_meta.state_locks (lock_id, schema_name, template_name, holder, acquired_at)
            VALUES ($1, $2, $3, $4, NOW())
            ON CONFLICT (lock_id) DO UPDATE SET
                holder = EXCLUDED.holder,
                acquired_at = NOW()
            "#,
        )
        .bind(lock_id)
        .bind(schema_name)
        .bind(template_name)
        .bind(holder)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| Error::Database(e))?;

        Ok(())
    }

    /// Ensure the lock tracking table exists.
    pub async fn ensure_lock_table(&self) -> Result<()> {
        // Create meta schema if not exists
        sqlx::query("CREATE SCHEMA IF NOT EXISTS pangea_meta")
            .execute(self.pool.as_ref())
            .await
            .map_err(|e| Error::Database(e))?;

        // Create lock tracking table
        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS pangea_meta.state_locks (
                lock_id BIGINT PRIMARY KEY,
                schema_name VARCHAR(63) NOT NULL,
                template_name VARCHAR(253) NOT NULL,
                holder VARCHAR(255) NOT NULL,
                acquired_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
            )
            "#,
        )
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| Error::Database(e))?;

        Ok(())
    }
}

impl LockGuard {
    /// Release the lock now, and wait until it is free.
    pub async fn release(mut self) -> Result<()> {
        match self.session.take() {
            Some(session) => end(session, self.lock_id).await,
            None => Ok(()),
        }
    }
}

impl Drop for LockGuard {
    fn drop(&mut self) {
        let Some(session) = self.session.take() else {
            return;
        };
        let lock_id = self.lock_id;
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                if let Err(e) = end(session, lock_id).await {
                    warn!(lock_id, error = %e, "Lock ends with its connection");
                }
            });
        }
    }
}

async fn end(mut session: PgConnection, lock_id: i64) -> Result<()> {
    sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(lock_id)
        .execute(&mut session)
        .await
        .map_err(Error::Database)?;
    debug!(lock_id, "Lock released");
    session.close().await.map_err(Error::Database)
}

/// Compute a stable lock ID from schema and template names.
pub(super) fn compute_lock_id(schema_name: &str, template_name: &str) -> i64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    schema_name.hash(&mut hasher);
    template_name.hash(&mut hasher);
    hasher.finish() as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_compute_lock_id() {
        let id1 = compute_lock_id("pangea_prod", "web_server");
        let id2 = compute_lock_id("pangea_prod", "web_server");
        let id3 = compute_lock_id("pangea_staging", "web_server");

        assert_eq!(id1, id2); // Same inputs = same ID
        assert_ne!(id1, id3); // Different inputs = different ID
    }

    #[test]
    fn test_compute_lock_id_different_template_same_schema() {
        let id1 = compute_lock_id("pangea_prod", "web_server");
        let id2 = compute_lock_id("pangea_prod", "database");
        assert_ne!(id1, id2);
    }

    #[test]
    fn test_compute_lock_id_order_matters() {
        let id1 = compute_lock_id("a", "b");
        let id2 = compute_lock_id("b", "a");
        assert_ne!(id1, id2);
    }

    #[test]
    fn test_compute_lock_id_empty_strings() {
        let id1 = compute_lock_id("", "");
        let id2 = compute_lock_id("", "something");
        assert_ne!(id1, id2);
    }

    #[test]
    fn test_compute_lock_id_similar_names() {
        let id1 = compute_lock_id("pangea_production", "web");
        let id2 = compute_lock_id("pangea_prod", "uction_web");
        assert_ne!(id1, id2);
    }

    /// Regression test for the finding this module's wiring closes: a
    /// caller (`template_controller::acquire_mutation_lock`) MUST be
    /// able to tell "someone else holds this lock" (`Error::LockFailed`
    /// — expected contention, safe to requeue) apart from "the lock
    /// manager itself is broken" (any other `Error` — must propagate,
    /// never be silently swallowed as ordinary contention). This proves
    /// `try_acquire`'s REAL failure shape on a genuine connectivity
    /// problem, not a hand-constructed stand-in for one.
    ///
    /// No live Postgres needed: `connect_lazy` builds the pool without
    /// touching the network (lazy — the first query dials), and
    /// `127.0.0.1:1` refuses instantly (no DNS lookup, no timeout wait),
    /// so this is deterministic and fast.
    #[tokio::test]
    async fn try_acquire_surfaces_connection_failure_as_database_error_not_lock_failed() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://user:pass@127.0.0.1:1/pangea_test")
            .expect("connect_lazy must not touch the network");
        let lock = StateLock::new(Arc::new(pool));

        // Not `.expect_err(...)` / `.unwrap_err(...)`: both require the
        // `Ok` side (`LockGuard`) to be `Debug`, which it deliberately
        // isn't (it wraps a live connection). Match explicitly instead.
        let err = match lock
            .try_acquire("pangea_test", "unreachable-template", "test-holder")
            .await
        {
            Ok(_) => panic!(
                "a refused connection must surface as an Err, not a successful lock acquisition"
            ),
            Err(e) => e,
        };

        assert!(
            matches!(err, Error::Database(_)),
            "a connection failure must surface as Error::Database — a caller \
             that only treats Error::LockFailed as retryable contention would \
             otherwise misclassify a real Postgres outage as ordinary lock \
             contention and requeue silently forever instead of surfacing \
             it: got {err:?}"
        );
        assert!(
            !matches!(err, Error::LockFailed(_)),
            "must never be misclassified as LockFailed: got {err:?}"
        );
    }
}
