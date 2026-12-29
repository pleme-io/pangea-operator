use async_trait::async_trait;
use serde_json::Value;
use sqlx::{Postgres, Transaction};

use super::ArtifactStore;
use crate::error::{Error, Result};

const LOCK_TIMEOUT: &str = "SET LOCAL lock_timeout = '10s'";
const LIVE_STATE_ROW: &str = "default";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Proof {
    Destroyed,
    Orphaned { grace_secs: u64 },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecordedState {
    Absent,
    Empty,
    Resources(Vec<String>),
    Unreadable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kept {
    Resources(Vec<String>),
    StateAbsent,
    StateUnreadable,
    Young,
    Busy,
}

impl std::fmt::Display for Kept {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Resources(names) => write!(
                f,
                "its state still lists {} resource(s): {}",
                names.len(),
                names.join(", ")
            ),
            Self::StateAbsent => f.write_str("no state row proves that nothing is left"),
            Self::StateUnreadable => f.write_str("its state cannot be read"),
            Self::Young => f.write_str("a row is younger than the grace"),
            Self::Busy => f.write_str("another operation holds its state lock"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForgetOutcome {
    Forgotten { artifacts: u64 },
    Kept(Kept),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Remembered {
    pub schema: String,
    pub template: String,
    pub past_grace: bool,
    pub updated_at: chrono::DateTime<chrono::Utc>,
}

#[async_trait]
pub trait ForgetStore: Send + Sync {
    async fn remembered(&self, grace_secs: u64) -> Result<Vec<Remembered>>;

    async fn state_schemas(&self) -> Result<Vec<String>>;

    async fn recorded_state(&self, schema: &str, template: &str) -> Result<RecordedState>;

    async fn forget(&self, schema: &str, template: &str, proof: Proof) -> Result<ForgetOutcome>;
}

fn resource_name(resource: &Value) -> String {
    let field = |k: &str| resource.get(k).and_then(Value::as_str);
    match (field("type"), field("name")) {
        (Some(t), Some(n)) => [
            field("module"),
            (field("mode") == Some("data")).then_some("data"),
            Some(t),
            Some(n),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join("."),
        _ => "(unnamed)".to_string(),
    }
}

#[must_use]
pub fn read_state(rows: &[(String, Option<String>)]) -> RecordedState {
    let mut names = Vec::new();
    let mut unreadable = false;
    for (_, data) in rows {
        let parsed = data
            .as_deref()
            .and_then(|d| serde_json::from_str::<Value>(d).ok());
        match parsed
            .as_ref()
            .and_then(|v| v.get("resources"))
            .and_then(Value::as_array)
        {
            Some(resources) => names.extend(resources.iter().map(resource_name)),
            None => unreadable = true,
        }
    }
    if !names.is_empty() {
        RecordedState::Resources(names)
    } else if unreadable {
        RecordedState::Unreadable
    } else if rows.iter().any(|(name, _)| name == LIVE_STATE_ROW) {
        RecordedState::Empty
    } else {
        RecordedState::Absent
    }
}

#[must_use]
pub fn objection(state: RecordedState, proof: Proof) -> Option<Kept> {
    match (state, proof) {
        (RecordedState::Empty, _) | (RecordedState::Absent, Proof::Destroyed) => None,
        (RecordedState::Absent, Proof::Orphaned { .. }) => Some(Kept::StateAbsent),
        (RecordedState::Resources(names), _) => Some(Kept::Resources(names)),
        (RecordedState::Unreadable, _) => Some(Kept::StateUnreadable),
    }
}

async fn state_rows(
    tx: &mut Transaction<'_, Postgres>,
    table: &str,
    exclusive: bool,
) -> Result<Vec<(String, Option<String>)>> {
    let exists: bool = sqlx::query_scalar("SELECT to_regclass($1) IS NOT NULL")
        .bind(table)
        .fetch_one(&mut **tx)
        .await
        .map_err(Error::Database)?;
    if !exists {
        return Ok(Vec::new());
    }
    if exclusive {
        let lock = format!("LOCK TABLE {table} IN ACCESS EXCLUSIVE MODE");
        sqlx::query(sqlx::AssertSqlSafe(lock))
            .execute(&mut **tx)
            .await
            .map_err(Error::Database)?;
    }
    let select = format!("SELECT COALESCE(name, ''), data FROM {table}");
    sqlx::query_as(sqlx::AssertSqlSafe(select))
        .fetch_all(&mut **tx)
        .await
        .map_err(Error::Database)
}

#[async_trait]
impl ForgetStore for ArtifactStore {
    async fn remembered(&self, grace_secs: u64) -> Result<Vec<Remembered>> {
        self.ensure_ready().await?;
        let rows: Vec<(String, String, bool, chrono::DateTime<chrono::Utc>)> = sqlx::query_as(
            "SELECT schema_name, template_name, \
                    max(updated_at) < NOW() - make_interval(secs => $1), max(updated_at) \
             FROM pangea_meta.artifacts GROUP BY schema_name, template_name \
             ORDER BY schema_name, template_name",
        )
        .bind(grace_secs as f64)
        .fetch_all(self.pool())
        .await
        .map_err(Error::Database)?;
        Ok(rows
            .into_iter()
            .map(|(schema, template, past_grace, updated_at)| Remembered {
                schema,
                template,
                past_grace,
                updated_at,
            })
            .collect())
    }

    async fn state_schemas(&self) -> Result<Vec<String>> {
        sqlx::query_scalar(
            "SELECT n.nspname::text FROM pg_catalog.pg_class c \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             WHERE c.relname = 'states' AND c.relkind = 'r' AND starts_with(n.nspname::text, $1) \
             ORDER BY 1",
        )
        .bind(crate::crd::schema_identity::DEFAULT_SCHEMA_PREFIX)
        .fetch_all(self.pool())
        .await
        .map_err(Error::Database)
    }

    async fn recorded_state(&self, schema: &str, template: &str) -> Result<RecordedState> {
        let table = Self::live_state_table(schema, template)?;
        let mut tx = self.pool().begin().await.map_err(Error::Database)?;
        Ok(read_state(&state_rows(&mut tx, &table, false).await?))
    }

    async fn forget(&self, schema: &str, template: &str, proof: Proof) -> Result<ForgetOutcome> {
        self.ensure_ready().await?;
        let table = Self::live_state_table(schema, template)?;
        let state_schema = Self::live_state_schema(schema, template)?;
        let mut tx = self.pool().begin().await.map_err(Error::Database)?;
        sqlx::query(LOCK_TIMEOUT)
            .execute(&mut *tx)
            .await
            .map_err(Error::Database)?;

        if let Proof::Orphaned { grace_secs } = proof {
            let free: bool = sqlx::query_scalar("SELECT pg_try_advisory_xact_lock($1)")
                .bind(super::lock::compute_lock_id(schema, template))
                .fetch_one(&mut *tx)
                .await
                .map_err(Error::Database)?;
            if !free {
                return Ok(ForgetOutcome::Kept(Kept::Busy));
            }
            let past_grace: Vec<bool> = sqlx::query_scalar(
                "SELECT updated_at < NOW() - make_interval(secs => $3) \
                 FROM pangea_meta.artifacts \
                 WHERE schema_name = $1 AND template_name = $2 FOR UPDATE",
            )
            .bind(schema)
            .bind(template)
            .bind(grace_secs as f64)
            .fetch_all(&mut *tx)
            .await
            .map_err(Error::Database)?;
            if past_grace.is_empty() || past_grace.contains(&false) {
                return Ok(ForgetOutcome::Kept(Kept::Young));
            }
        }

        let recorded = read_state(&state_rows(&mut tx, &table, true).await?);
        if let Some(kept) = objection(recorded, proof) {
            return Ok(ForgetOutcome::Kept(kept));
        }

        let artifacts = sqlx::query(
            "DELETE FROM pangea_meta.artifacts WHERE schema_name = $1 AND template_name = $2",
        )
        .bind(schema)
        .bind(template)
        .execute(&mut *tx)
        .await
        .map_err(Error::Database)?
        .rows_affected();
        let drop_schema = format!("DROP SCHEMA IF EXISTS {state_schema} CASCADE");
        sqlx::query(sqlx::AssertSqlSafe(drop_schema))
            .execute(&mut *tx)
            .await
            .map_err(Error::Database)?;
        tx.commit().await.map_err(Error::Database)?;
        Ok(ForgetOutcome::Forgotten { artifacts })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(name: &str, data: &str) -> (String, Option<String>) {
        (name.to_string(), Some(data.to_string()))
    }

    const EMPTY: &str = r#"{"version":4,"resources":[]}"#;
    const DB: &str = r#"{"version":4,"resources":[{"mode":"managed","type":"aws_db_instance","name":"db","instances":[]}]}"#;

    #[test]
    fn only_a_live_row_that_lists_nothing_reads_as_empty() {
        assert_eq!(read_state(&[row("default", EMPTY)]), RecordedState::Empty);
        assert_eq!(read_state(&[]), RecordedState::Absent);
        assert_eq!(read_state(&[row("reverted", EMPTY)]), RecordedState::Absent);
        assert_eq!(
            read_state(&[row("default", EMPTY), row("pre-leaf", DB)]),
            RecordedState::Resources(vec!["aws_db_instance.db".into()])
        );
        for torn in ["", "{", "{}", r#"{"resources":null}"#, "null"] {
            assert_eq!(
                read_state(&[row("default", torn)]),
                RecordedState::Unreadable
            );
        }
        assert_eq!(
            read_state(&[("default".to_string(), None)]),
            RecordedState::Unreadable
        );
    }

    #[test]
    fn an_orphan_needs_a_recorded_empty_state_and_nothing_overrides_a_listed_resource() {
        let orphan = Proof::Orphaned { grace_secs: 1 };
        assert_eq!(objection(RecordedState::Empty, orphan), None);
        assert_eq!(
            objection(RecordedState::Absent, orphan),
            Some(Kept::StateAbsent)
        );
        assert_eq!(objection(RecordedState::Absent, Proof::Destroyed), None);
        for proof in [orphan, Proof::Destroyed] {
            assert!(objection(RecordedState::Resources(vec!["a.b".into()]), proof).is_some());
            assert_eq!(
                objection(RecordedState::Unreadable, proof),
                Some(Kept::StateUnreadable)
            );
        }
    }
}
