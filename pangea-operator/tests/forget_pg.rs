use std::sync::Arc;

use pangea_operator::backend::forget::{ForgetOutcome, ForgetStore, Kept, Proof, RecordedState};
use pangea_operator::backend::ArtifactStore;
use pangea_operator::controller::template::destroy_receipt::DestroyReceipt;
use pangea_operator::controller::template::forget::{
    latest_receipts, sweep, Forget, ForgetAfterDestroy, Live, Spared, StateConfig, SweepReport,
};
use pangea_operator::crd::InfrastructureTemplate;
use pangea_operator::scope::WatchScope;
use serde_json::json;
use sqlx::PgPool;

const PASSWORD: &str = "pw-Zq8-not-in-any-output";
const EMPTY: &str = r#"{"version":4,"serial":3,"lineage":"l","outputs":{},"resources":[]}"#;
const WITH_DB: &str = r#"{"version":4,"serial":3,"lineage":"l","outputs":{},"resources":[{"mode":"managed","type":"aws_db_instance","name":"db","instances":[{"attributes":{"password":"pw-Zq8-not-in-any-output"}}]}]}"#;
const KINDS: [&str; 6] = [
    "plan",
    "bundle",
    "rendered_config",
    "apply_cursor",
    "applied_declaration",
    "destroy_refusals",
];
const DAY: u64 = 86_400;

async fn pool() -> Option<PgPool> {
    let required = std::env::var("PANGEA_REQUIRE_TEST_DATABASE").is_ok_and(|v| v == "1");
    let url = match std::env::var("PANGEA_TEST_DATABASE_URL") {
        Ok(u) => u,
        Err(_) if required => {
            panic!("PANGEA_REQUIRE_TEST_DATABASE=1 and no PANGEA_TEST_DATABASE_URL")
        }
        Err(_) => return None,
    };
    Some(
        PgPool::connect(&url)
            .await
            .expect("PANGEA_TEST_DATABASE_URL connects"),
    )
}

struct Db {
    pool: PgPool,
    store: Arc<ArtifactStore>,
    schema: String,
}

impl Db {
    async fn new(ns: &str) -> Option<Self> {
        let pool = pool().await?;
        let store = Arc::new(ArtifactStore::new(Arc::new(pool.clone())));
        store.ensure_table().await.unwrap();
        let schema = format!("pangea_{ns}");
        sqlx::query("DELETE FROM pangea_meta.artifacts WHERE schema_name = $1")
            .bind(&schema)
            .execute(&pool)
            .await
            .unwrap();
        let old: Vec<String> = sqlx::query_scalar(
            "SELECT nspname::text FROM pg_catalog.pg_namespace WHERE starts_with(nspname::text, $1)",
        )
        .bind(&schema)
        .fetch_all(&pool)
        .await
        .unwrap();
        for s in old {
            sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA \"{s}\" CASCADE")))
                .execute(&pool)
                .await
                .unwrap();
        }
        Some(Self {
            pool,
            store,
            schema,
        })
    }

    async fn seed(&self, template: &str, state: Option<&str>, age_secs: u64) {
        for kind in KINDS {
            sqlx::query(
                "INSERT INTO pangea_meta.artifacts \
                 (schema_name, template_name, kind, content_hash, data, updated_at) \
                 VALUES ($1, $2, $3, '', $4, NOW() - make_interval(secs => $5))",
            )
            .bind(&self.schema)
            .bind(template)
            .bind(kind)
            .bind(format!("{{\"password\":\"{PASSWORD}\"}}").into_bytes())
            .bind(age_secs as f64)
            .execute(&self.pool)
            .await
            .unwrap();
        }
        if let Some(data) = state {
            self.state_row(template, "default", data).await;
        }
    }

    async fn state_row(&self, template: &str, name: &str, data: &str) {
        self.store
            .ensure_tofu_states_table(&self.schema, template)
            .await
            .unwrap();
        let table = ArtifactStore::live_state_table(&self.schema, template).unwrap();
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO {table} (name, data) VALUES ($1, $2)"
        )))
        .bind(name)
        .bind(data)
        .execute(&self.pool)
        .await
        .unwrap();
    }

    async fn artifacts(&self, template: &str) -> i64 {
        sqlx::query_scalar(
            "SELECT count(*) FROM pangea_meta.artifacts WHERE schema_name = $1 AND template_name = $2",
        )
        .bind(&self.schema)
        .bind(template)
        .fetch_one(&self.pool)
        .await
        .unwrap()
    }

    async fn rows_with_the_password(&self) -> i64 {
        sqlx::query_scalar(
            "SELECT count(*) FROM pangea_meta.artifacts \
             WHERE schema_name = $1 AND position($2::bytea in data) > 0",
        )
        .bind(&self.schema)
        .bind(PASSWORD.as_bytes())
        .fetch_one(&self.pool)
        .await
        .unwrap()
    }

    async fn has_state_schema(&self, template: &str) -> bool {
        let table = ArtifactStore::live_state_table(&self.schema, template).unwrap();
        sqlx::query_scalar("SELECT to_regclass($1) IS NOT NULL")
            .bind(table)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    async fn sweep(
        &self,
        policy: ForgetAfterDestroy,
        scope: &WatchScope,
        live: &[InfrastructureTemplate],
        receipts: Vec<DestroyReceipt>,
    ) -> SweepReport {
        let forget = Forget {
            config: StateConfig {
                forget_after_destroy: policy,
                ..StateConfig::default()
            },
            store: self.store.clone(),
        };
        let mine = |s: &str| s.starts_with(&self.schema);
        let mut remembered = self.store.remembered(DAY).await.unwrap();
        remembered.retain(|r| mine(&r.schema));
        let mut schemas = self.store.state_schemas().await.unwrap();
        schemas.retain(|s| mine(s));
        sweep(
            &forget,
            scope,
            &remembered,
            &schemas,
            &Live::of(live),
            &latest_receipts(receipts),
        )
        .await
    }

    fn receipt(&self, template: &str, lifecycle: Option<&str>) -> DestroyReceipt {
        let mut r = json!({
            "templateNamespace": "apps", "templateName": template, "templateUid": "u",
            "executor": "magma", "outcome": "destroyed", "authorizedBy": null, "reason": null,
            "plannedAt": chrono::Utc::now(), "completedAt": chrono::Utc::now(),
            "stateObserved": true, "planned": [], "destroyed": [], "remaining": [], "error": null,
        });
        if let Some(l) = lifecycle {
            r["schemaName"] = json!(self.schema);
            r["lifecycle"] = json!(l);
        }
        serde_json::from_value(r).unwrap()
    }
}

fn template(k8s_ns: &str, pangea_ns: &str, name: &str) -> InfrastructureTemplate {
    serde_json::from_value(json!({
        "apiVersion": "pangea.pleme.io/v1alpha1",
        "kind": "InfrastructureTemplate",
        "metadata": {"name": name, "namespace": k8s_ns},
        "spec": {"source": {"inline": "{}"}, "pangeaNamespace": pangea_ns},
    }))
    .unwrap()
}

#[tokio::test]
async fn a_proven_destroy_leaves_no_row_no_schema_and_no_password() {
    let Some(db) = Db::new("fg-destroy").await else {
        return;
    };
    db.seed("env-1-db", Some(EMPTY), 0).await;
    db.seed("env-2-db", Some(WITH_DB), 0).await;
    assert_eq!(db.rows_with_the_password().await, 12);

    let out = db
        .store
        .forget(&db.schema, "env-1-db", Proof::Destroyed)
        .await
        .unwrap();
    assert_eq!(out, ForgetOutcome::Forgotten { artifacts: 6 });
    assert_eq!(db.artifacts("env-1-db").await, 0);
    assert!(!db.has_state_schema("env-1-db").await);
    assert_eq!(
        db.artifacts("env-2-db").await,
        6,
        "a sibling is not touched"
    );
    assert!(db.has_state_schema("env-2-db").await);
    assert_eq!(db.rows_with_the_password().await, 6);

    let again = db
        .store
        .forget(&db.schema, "env-1-db", Proof::Destroyed)
        .await
        .unwrap();
    assert_eq!(again, ForgetOutcome::Forgotten { artifacts: 0 });
}

#[tokio::test]
async fn a_forget_refuses_while_any_state_row_lists_a_resource_or_cannot_be_read() {
    let Some(db) = Db::new("fg-refuse").await else {
        return;
    };
    db.seed("listed", Some(WITH_DB), 0).await;
    db.seed("archived", Some(EMPTY), 0).await;
    db.state_row("archived", "pre-leaf", WITH_DB).await;
    db.seed("torn", Some("{"), 0).await;
    let listed = ForgetOutcome::Kept(Kept::Resources(vec!["aws_db_instance.db".into()]));
    for (name, want) in [
        ("listed", listed.clone()),
        ("archived", listed),
        ("torn", ForgetOutcome::Kept(Kept::StateUnreadable)),
    ] {
        let out = db
            .store
            .forget(&db.schema, name, Proof::Destroyed)
            .await
            .unwrap();
        assert_eq!(out, want, "{name}");
        assert_eq!(db.artifacts(name).await, 6, "{name}");
        assert!(db.has_state_schema(name).await, "{name}");
    }
}

#[tokio::test]
async fn a_delete_that_fails_half_way_deletes_nothing() {
    let Some(db) = Db::new("fg-atomic").await else {
        return;
    };
    db.seed("held", Some(EMPTY), 0).await;
    let schema = ArtifactStore::live_state_schema(&db.schema, "held").unwrap();
    let mut holder = db.pool.acquire().await.unwrap().detach();
    for sql in [
        format!("CREATE TABLE {schema}.other (id int)"),
        "BEGIN".to_string(),
        format!("LOCK TABLE {schema}.other IN ACCESS SHARE MODE"),
    ] {
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .execute(&mut holder)
            .await
            .unwrap();
    }
    assert!(db
        .store
        .forget(&db.schema, "held", Proof::Destroyed)
        .await
        .is_err());
    sqlx::query("ROLLBACK").execute(&mut holder).await.unwrap();
    assert_eq!(db.artifacts("held").await, 6);
    assert_eq!(
        db.store.recorded_state(&db.schema, "held").await.unwrap(),
        RecordedState::Empty
    );
}

#[tokio::test]
async fn the_sweep_removes_only_an_old_orphan_whose_state_is_empty() {
    let Some(db) = Db::new("fg-sweep").await else {
        return;
    };
    db.seed("gone", Some(EMPTY), 2 * DAY).await;
    db.seed("still-has-a-db", Some(WITH_DB), 2 * DAY).await;
    db.seed("young", Some(EMPTY), DAY / 2).await;
    db.seed("alive", Some(EMPTY), 2 * DAY).await;
    db.seed("stateless", None, 2 * DAY).await;
    db.state_row("no-artifacts", "default", EMPTY).await;
    let live = [
        template("apps", "fg-sweep", "alive"),
        template("apps", "another", "gone"),
    ];

    let report = db
        .sweep(
            ForgetAfterDestroy::Always,
            &WatchScope::Cluster,
            &live,
            vec![],
        )
        .await;
    assert_eq!(report.forgotten, vec!["pangea_fg-sweep/gone".to_string()]);
    let spared: std::collections::BTreeMap<_, _> = report.spared.into_iter().collect();
    assert_eq!(
        spared["pangea_fg-sweep/still-has-a-db"],
        Spared::Kept(Kept::Resources(vec!["aws_db_instance.db".into()]))
    );
    assert_eq!(spared["pangea_fg-sweep/young"], Spared::Kept(Kept::Young));
    assert_eq!(
        spared["pangea_fg-sweep/stateless"],
        Spared::Kept(Kept::StateAbsent)
    );
    assert_eq!(
        spared["pangea_fg-sweep_no-artifacts_states"],
        Spared::NoArtifacts
    );
    assert_eq!(
        spared.len(),
        4,
        "a live template is not an orphan: {spared:?}"
    );

    assert_eq!(db.artifacts("gone").await, 0);
    assert!(!db.has_state_schema("gone").await);
    for kept in ["still-has-a-db", "young", "alive", "stateless"] {
        assert_eq!(db.artifacts(kept).await, 6, "{kept}");
    }
    assert!(db.has_state_schema("alive").await);
}

#[tokio::test]
async fn an_ephemeral_sweep_needs_a_receipt_that_says_ephemeral_and_covers_the_rows() {
    let Some(db) = Db::new("fg-ephemeral").await else {
        return;
    };
    for name in ["eph", "keep", "old-receipt", "no-receipt", "reborn"] {
        db.seed(name, Some(EMPTY), 2 * DAY).await;
    }
    let mut stale = db.receipt("reborn", Some("ephemeral"));
    stale.completed_at -= chrono::Duration::days(9);
    let receipts = vec![
        db.receipt("eph", Some("ephemeral")),
        db.receipt("keep", Some("persistent")),
        db.receipt("old-receipt", None),
        stale,
    ];
    let report = db
        .sweep(
            ForgetAfterDestroy::Ephemeral,
            &WatchScope::Cluster,
            &[],
            receipts,
        )
        .await;
    assert_eq!(
        report.forgotten,
        vec!["pangea_fg-ephemeral/eph".to_string()]
    );
    let spared: std::collections::BTreeMap<_, _> = report.spared.into_iter().collect();
    assert_eq!(spared["pangea_fg-ephemeral/keep"], Spared::Persistent);
    for name in ["old-receipt", "no-receipt", "reborn"] {
        assert_eq!(
            spared[&format!("pangea_fg-ephemeral/{name}")],
            Spared::LifecycleUnknown,
            "{name}"
        );
    }
}

#[tokio::test]
async fn a_scoped_sweep_leaves_an_orphan_it_cannot_place_in_a_watched_namespace() {
    let Some(db) = Db::new("fg-scoped").await else {
        return;
    };
    db.seed("placed", Some(EMPTY), 2 * DAY).await;
    db.seed("unplaced", Some(EMPTY), 2 * DAY).await;
    let receipts = vec![db.receipt("placed", Some("ephemeral"))];
    let elsewhere = WatchScope::Namespaces(vec!["other".into()]);
    let report = db
        .sweep(
            ForgetAfterDestroy::Always,
            &elsewhere,
            &[],
            receipts.clone(),
        )
        .await;
    assert!(report.forgotten.is_empty(), "{report:?}");
    let watched = WatchScope::Namespaces(vec!["apps".into()]);
    let report = db
        .sweep(ForgetAfterDestroy::Always, &watched, &[], receipts)
        .await;
    assert_eq!(
        report.forgotten,
        vec!["pangea_fg-scoped/placed".to_string()]
    );
    assert_eq!(
        report.spared,
        vec![(
            "pangea_fg-scoped/unplaced".to_string(),
            Spared::OwnerUnknown
        )]
    );

    db.seed("before", Some(EMPTY), 2 * DAY).await;
    let report = db
        .sweep(
            ForgetAfterDestroy::Always,
            &watched,
            &[],
            vec![db.receipt("before", None)],
        )
        .await;
    assert_eq!(
        report.forgotten,
        vec!["pangea_fg-scoped/before".to_string()],
        "a receipt written before schemaName existed places its orphan"
    );
}

#[tokio::test]
async fn a_sweep_leaves_an_orphan_whose_state_lock_is_held() {
    let Some(db) = Db::new("fg-locked").await else {
        return;
    };
    db.seed("busy", Some(EMPTY), 2 * DAY).await;
    let single = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&std::env::var("PANGEA_TEST_DATABASE_URL").unwrap())
        .await
        .unwrap();
    let locks = pangea_operator::backend::StateLock::new(Arc::new(single));
    let guard = locks.try_acquire(&db.schema, "busy", "test").await.unwrap();
    let orphan = Proof::Orphaned { grace_secs: DAY };
    assert_eq!(
        db.store.forget(&db.schema, "busy", orphan).await.unwrap(),
        ForgetOutcome::Kept(Kept::Busy)
    );
    guard.release().await.unwrap();
    assert_eq!(
        db.store.forget(&db.schema, "busy", orphan).await.unwrap(),
        ForgetOutcome::Forgotten { artifacts: 6 }
    );
}
