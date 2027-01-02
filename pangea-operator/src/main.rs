//! Pangea Operator - Kubernetes operator for Pangea infrastructure management.

use pangea_operator::capabilities::Capabilities;
use pangea_operator::drain::DrainOutcome;
use pangea_operator::{
    controller::{
        AmiTestController, ComplianceBindingController, ComplianceScheduleController,
        ControllerState, DashboardController, FlowController, ImagePipelineController,
        NamespaceController, OperatorPolicyController, PackerBuildController,
        SynthesizerFormatController, TemplateController,
    },
    crd::generate_crds,
    error::Result,
    executor::ExecutorConfig,
    leader::{LeaderConfig, LeaderElector, Leadership},
    observability::{init_tracing, run_health_server, Metrics, ShuttingDown},
};

#[cfg(feature = "graphql")]
use pangea_operator::run_graphql_server;

use kube::Client;
use std::{env, net::SocketAddr, sync::Arc};
use tracing::{error, info, warn};
use tsunagu::ShutdownController;

/// Server listen addresses, projected from the typed
/// [`pangea_operator::config::OperatorConfig`] `servers` section. The parse
/// (+ panic-on-invalid) semantics match the legacy `env::var(...).parse()`.
struct Config {
    /// Health server address.
    health_addr: SocketAddr,

    /// Metrics server address (can be same as health).
    metrics_addr: SocketAddr,

    /// GraphQL server address.
    #[cfg(feature = "graphql")]
    graphql_addr: SocketAddr,

    /// gRPC server address.
    #[cfg(feature = "grpc")]
    grpc_addr: SocketAddr,
}

impl Config {
    /// Project the server addresses out of the resolved typed config.
    fn from_operator(cfg: &pangea_operator::config::OperatorConfig) -> Self {
        Self {
            health_addr: cfg
                .servers
                .health_addr
                .parse()
                .expect("Invalid HEALTH_ADDR"),
            metrics_addr: cfg
                .servers
                .metrics_addr
                .parse()
                .expect("Invalid METRICS_ADDR"),
            #[cfg(feature = "graphql")]
            graphql_addr: cfg
                .servers
                .graphql_addr
                .parse()
                .expect("Invalid GRAPHQL_ADDR"),
            #[cfg(feature = "grpc")]
            grpc_addr: cfg.servers.grpc_addr.parse().expect("Invalid GRPC_ADDR"),
        }
    }
}

/// Leader election is ON by default; `LEADER_ELECTION=false|0|off|no` disables
/// it (single-instance deployments, local runs, tests).
fn leader_election_enabled() -> bool {
    match std::env::var("LEADER_ELECTION") {
        Ok(v) => {
            let v = v.trim().to_ascii_lowercase();
            !(v == "false" || v == "0" || v == "off" || v == "no")
        }
        Err(_) => true,
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    // Install a single process-wide rustls CryptoProvider FIRST. The
    // executor_magma deps (tonic → rustls) feature-unify BOTH aws-lc-rs
    // and ring, so rustls 0.23 can no longer auto-select and panics at
    // first TLS use ("Could not automatically determine the
    // process-level CryptoProvider from Rustls crate features"). Pick
    // aws-lc-rs explicitly. Idempotent — ignore the already-installed Err.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

    // Handle CRD generation (a CLI arg, not env config — checked before
    // tracing so the output stays clean for redirection).
    {
        let args: Vec<String> = env::args().collect();
        for (flag, mode) in [
            ("--write-chart", pangea_operator::chart_artifacts::Mode::Write),
            ("--check-chart", pangea_operator::chart_artifacts::Mode::Check),
        ] {
            if let Some(i) = args.iter().position(|a| a == flag) {
                let Some(dir) = args.get(i + 1) else {
                    eprintln!("{flag} <chart-dir>");
                    std::process::exit(2);
                };
                std::process::exit(pangea_operator::chart_artifacts::run(
                    mode,
                    std::path::Path::new(dir),
                ));
            }
        }
    }

    if env::args().any(|arg| arg == "--generate-crds") {
        print!("{}", generate_crds());
        return Ok(());
    }

    // The API's contract, from the same structs. The committed copy is
    // contracts/operator-api.json, and a test holds the two together.
    if env::args().any(|arg| arg == "--generate-api-contract") {
        #[cfg(feature = "graphql")]
        {
            print!("{}", pangea_operator::api::contract::generate_api_contract());
            return Ok(());
        }
        #[cfg(not(feature = "graphql"))]
        {
            eprintln!("--generate-api-contract: this build has no API (feature graphql is off)");
            std::process::exit(2);
        }
    }

    // Handle values.schema.json generation. Use:
    //
    //   cargo run --bin pangea-operator -- --generate-values-schema \
    //     > helmworks/charts/pangea-operator/values.schema.json
    //
    // The schema is sourced from `chart_values::ChartValues` (typed
    // mirror of values.yaml) via schemars + a hand-spliced
    // useEmbeddedRuby/gemAuth conditional.
    if env::args().any(|arg| arg == "--generate-values-schema") {
        print!(
            "{}",
            pangea_operator::chart_values::generate_values_schema_json()
        );
        return Ok(());
    }

    // What can this binary actually DO? Printed before tracing so the JSON
    // stays clean for redirection, exactly like the two generator flags above.
    //
    // This exists because the artifact's NAME is not evidence of its contents:
    // the image tagged `embedded-ruby` shipped the Ruby-free binary for months
    // (`rootFeatures` is not honored on the lockfile-builder path, so the
    // non-default feature never reached the compiler). Asking the binary is a
    // measurement; reading the tag is an inference, and the inference was wrong.
    //
    //   pangea-operator --capabilities | jq .embedded_ruby
    if env::args().any(|arg| arg == "--capabilities") {
        println!(
            "{}",
            serde_json::to_string_pretty(&Capabilities::current())
                .expect("Capabilities is a plain struct of bools and strings")
        );
        return Ok(());
    }

    // ── RESOLVE: the half lava deliberately cannot do ────────────────────
    //
    // `github-org-repos.tlisp` states the split in its own header: RESOLVE
    // (read org.yaml, call the GitHub API, decide adopt-vs-create and learn
    // live visibility) and RENDER (turn each resolved row into resources).
    // lava is a pure evaluator with no I/O — deliberately, because an
    // architecture that can reach the network produces output depending on
    // WHEN it was rendered, which is the opposite of what a plan is for.
    //
    // So resolution belongs to "the caller, which already holds a credential
    // and already does API work". This is that caller. The records printed
    // here are exactly the record fields the architecture reads — verified
    // 2026-09-06: all 12 fields it consumes are among the 18 emitted.
    //
    //   pangea-operator --resolve-org --owner pleme-io --catalogue org.yaml
    //     > variables.json
    //
    // Output is the `repos` value for an InfrastructureTemplate's
    // `spec.variables`, so the boundary between this and the architecture is a
    // committed artifact rather than a live call at plan time.
    if env::args().any(|arg| arg == "--resolve-org") {
        return run_resolve_org().await;
    }

    if env::args().any(|arg| arg == "--reconcile-repo-settings") {
        return run_reconcile_repo_settings().await;
    }

    // Initialize tracing
    init_tracing()?;

    // One-shot schema-migration mode (M1). Checked right after tracing so failures log normally
    // rather than needing clean-stdout redirection like the two
    // generator flags above.
    if env::args().any(|arg| arg == "--migrate") {
        return run_migrate().await;
    }

    info!(
        version = env!("CARGO_PKG_VERSION"),
        "Starting Pangea Operator"
    );

    // Resolve the whole operator configuration through the shikumi progressive
    // fold (bare → discovered[pod identity] → prescribed_default → env
    // overlay) and log which tier set each value. This is the typed successor
    // to the scattered `std::env::var` reads; see src/config.rs. Provenance
    // logging is a real operability win — "why is the executor magma / the
    // namespace X?" becomes a boot log line.
    let reporting = pangea_operator::config::OperatorConfig::resolve_reporting();
    let file_tier = reporting.file;
    let resolved = reporting.resolution;
    info!(file_tier = ?file_tier, "operator config file tier");
    pangea_operator::config::OperatorConfig::log_provenance(resolved.provenance());
    let op_cfg = resolved.into_value();
    pangea_operator::controller::generation_filter::set_honor_reconcile_requests(
        op_cfg.reactive.honor_reconcile_requests,
    );
    pangea_operator::controller::template::pass_driver::set_resume_on_heartbeat(
        op_cfg.reactive.resume_stalled_on_heartbeat,
    );
    pangea_operator::controller::template::pass_driver::set_preempt_stalled_pass(
        op_cfg.reactive.preempt_stalled_pass,
    );
    pangea_operator::controller::template::pass_driver::set_adopt_orphaned_pass(
        op_cfg.reactive.adopt_orphaned_pass,
    );
    pangea_operator::controller::template::pass_driver::set_parked_pass_alive(
        op_cfg.reactive.parked_pass_alive,
    );
    pangea_operator::controller::template::pass_driver::set_watchdog_from_store(
        op_cfg.reactive.watchdog_from_store,
    );
    pangea_operator::controller::template::pass_driver::set_held_pass_beats(
        op_cfg.reactive.held_pass_beats,
    );
    pangea_operator::controller::template::pass_driver::set_approval_wait_alive(
        op_cfg.reactive.approval_wait_alive,
    );
    pangea_operator::controller::template::status::set_settled_check_restores_ready(
        op_cfg.reactive.settled_check_restores_ready,
    );
    pangea_operator::controller::template::pass_driver::set_watchdog_fresh_view(
        op_cfg.reactive.watchdog_fresh_view,
    );
    pangea_operator::controller::template::pass_driver::set_watchdog_width(
        op_cfg.reactive.watchdog_width,
    );
    pangea_operator::controller::template::leaf::configure(&op_cfg.leaf);
    pangea_operator::leaf_work::configure(&op_cfg.workers);
    pangea_operator::controller::template::inputs::configure(&op_cfg.inputs);
    pangea_operator::controller::template::approval::configure(&op_cfg.approval);
    pangea_operator::scope::configure(&op_cfg.scope);
    pangea_operator::source::config::configure(&op_cfg.sources, &op_cfg.dialects);
    tracing::info!(
        scope = ?pangea_operator::scope::watch_scope(),
        enforce_resource_policy = op_cfg.scope.enforce_resource_policy,
        "template scope"
    );
    if let Some(refusal) =
        pangea_operator::executor::provider_guard::configure(&op_cfg.provider_guard)
    {
        tracing::warn!(%refusal, "provider_guard refused");
    }
    if let Some(refusal) = op_cfg.provider_guard.apply_width.refusal() {
        tracing::warn!(%refusal, "provider_guard.apply_width refused");
    }
    if let Some(refusal) = pangea_operator::github_app::configure(
        &op_cfg.github_app,
        pangea_operator::executor::provider_guard::settings().enabled,
    ) {
        tracing::warn!(%refusal, "github_app.token_mint refused");
    }
    if let Some(refusal) = pangea_operator::leaf_engine::configure(op_cfg.leaf.engine) {
        tracing::warn!(%refusal, "leaf.engine refused");
    }
    pangea_operator::observability::projection::configure_series(
        op_cfg.observability.leaf_series,
        op_cfg.observability.leaf_series_max,
    );
    pangea_operator::observability::projection::configure_catalog_series(
        op_cfg.observability.catalog_suspended_series,
    );

    // ── EARLY DETECTION: refuse an incompatible (build, run) pair ──────────
    //
    // Placed HERE deliberately: after config resolution (so we know what was
    // asked for) and before `Client::try_default()` below (the first I/O). The
    // process has connected to nothing, opened no pool, elected no leader and
    // claimed no lease when it refuses, so the failure is a clean non-start
    // rather than a half-initialized operator.
    //
    // This supersedes the `panic!` in the backend match ~50 lines down, which
    // fired far later — after the k8s client, the metrics registry and the
    // DB probe pool were already up. Same class caught, ~200 lines earlier,
    // with an error that names both halves and the fix instead of a backtrace.
    //
    // The panic arm is KEPT as the unreachable backstop it now is: if a future
    // edit moves or drops this call, that arm still refuses to fall back to a
    // silently-different backend. Two guards for one class is deliberate here —
    // the silent HTTP fallback this replaced is exactly how the operator once
    // shipped serving a backend nobody selected.
    if let Err(incompatible) = Capabilities::current().check(&op_cfg.compiler.backend) {
        error!(
            requested = %incompatible.requested.as_str(),
            missing_feature = %incompatible.missing_feature,
            available = %incompatible.available.join(","),
            // The Display carries the actionable half — which of the two
            // configurations to change. `return Err(..)` from main prints the
            // DEBUG form, so without this line the operator sees a struct dump
            // and none of the guidance.
            "{incompatible}"
        );
        return Err(incompatible.into());
    }

    let config = Config::from_operator(&op_cfg);

    // Create Kubernetes client
    let client = Client::try_default()
        .await
        .map_err(|e| pangea_operator::Error::Kube(e))?;

    info!("Connected to Kubernetes cluster");

    {
        let status = pangea_operator::config_status::ConfigStatus::observe(
            file_tier,
            &op_cfg.network.resolve(),
            &pangea_operator::config_status::NoObserver,
        );
        let status_client = client.clone();
        let namespace = op_cfg.identity.namespace.clone();
        tokio::spawn(async move {
            if let Err(e) = status.publish(status_client, &namespace).await {
                warn!(error = %e, "config status ConfigMap publish failed");
            }
        });
    }

    // Initialize metrics
    let metrics = Arc::new(Metrics::new());

    // Load executor configuration from the typed config (was
    // ExecutorConfig::from_env() — byte-identical, pinned by config parity
    // tests).
    let executor_config = ExecutorConfig::from_operator_config(&op_cfg);
    info!(
        tofu_binary = ?executor_config.tofu_binary,
        workspace_base = ?executor_config.workspace_base,
        timeout_secs = executor_config.timeout_secs,
        "Executor configuration loaded"
    );

    // Construct the compiler backend. Selection:
    //   PANGEA_COMPILER_BACKEND unset     (DEFAULT)  → lava: tatara-lisp,
    //                                                  in-process, no Ruby,
    //                                                  no subprocess
    //   PANGEA_COMPILER_BACKEND=lava                 → the same, named
    //   PANGEA_COMPILER_BACKEND=embedded             → magnus + GemCache
    //                                                  (only when feature
    //                                                  `embedded_ruby` is
    //                                                  compiled in)
    //   PANGEA_COMPILER_BACKEND=http                 → sidecar (LEGACY/sunset,
    //                                                  explicit opt-in only)
    let compiler_endpoint = op_cfg.compiler.endpoint.clone();
    // Sidecar sunset (2026-06-02): default to in-process magnus. The HTTP
    // sidecar is legacy; embedded is the strategy. An explicit
    // PANGEA_COMPILER_BACKEND=http remains only as a migration escape hatch.
    let backend_kind = op_cfg.compiler.backend.clone();
    let compiler_backend: std::sync::Arc<dyn pangea_operator::ruby::CompilerBackend> =
        match backend_kind.as_str() {
            #[cfg(feature = "embedded_ruby")]
            "embedded" => {
                // S2: pool of N ruby owner threads. PANGEA_RUBY_WORKERS
                // env knob defaults to 1 (= today's behavior). S3
                // surfaces this in helm values + flips the rio
                // default to 4 once the metrics from S1 confirm
                // the pool is healthy.
                let n_workers: usize = op_cfg.compiler.ruby_workers;
                info!(
                    workers = n_workers,
                    "Compiler backend: embedded magnus + gem cache"
                );
                let cache = pangea_operator::ruby::GemCache::from_env();
                let pool = pangea_operator::ruby::RubyPool::spawn(n_workers, vec![])
                    .await
                    .expect("spawn ruby pool");
                let pool = std::sync::Arc::new(pool);
                // Attach metrics so every dispatcher call emits
                // pangea_compile_queue_depth + pangea_compile_request_seconds
                // — see observability/metrics.rs S1 docstring.
                let backend =
                    pangea_operator::ruby::EmbeddedCompilerBackend::with_cache(pool, cache)
                        .with_metrics(metrics.clone());
                std::sync::Arc::new(backend)
            }
            // Fail loud: embedded was requested but the feature isn't compiled
            // in. Do NOT silently fall back to the sunset HTTP sidecar — that
            // silent fallback is exactly how the operator shipped HTTP-only
            // despite PANGEA_COMPILER_BACKEND=embedded (the build-spec dropped
            // the non-default embedded_ruby feature). embedded_ruby is now a
            // default feature; if it's somehow absent, that's a build bug.
            #[cfg(not(feature = "embedded_ruby"))]
            "embedded" => panic!(
                "PANGEA_COMPILER_BACKEND=embedded but the embedded_ruby feature is not \
                 compiled in. The HTTP compiler sidecar is sunset — rebuild with the \
                 embedded_ruby feature (now default). Refusing to fall back to HTTP."
            ),
            // Dashboards only, no Ruby in the process. The FedRAMP
            // boundary cannot receive Ruby at all, and pangea-ruby-eval
            // is unrestricted in-process CRuby — no $SAFE, no timeout,
            // no restricted binding — sharing this operator's address
            // space and credentials on the fleet control plane.
            "lava" | "" => {
                info!(
                    lava_ruby = op_cfg.compiler.lava_ruby,
                    "Compiler backend: lava (tatara-lisp, no CRuby, no subprocess)"
                );
                std::sync::Arc::new(
                    pangea_operator::ruby::LavaCompilerBackend::from_env()
                        .with_ruby(op_cfg.compiler.lava_ruby),
                )
            }
            "http" => {
                info!(endpoint = %compiler_endpoint, "Compiler backend: HTTP sidecar (LEGACY/sunset — explicitly requested)");
                pangea_operator::controller::architecture_gem_controller::http_backend(
                    compiler_endpoint.clone(),
                )
            }
            // ── THE DEFAULT IS LAVA ───────────────────────────────────────
            //
            // It used to be this arm, falling through to the HTTP sidecar the
            // comment two screens up already called sunset — so an operator
            // that named no backend got the one nobody wanted. An unrecognized
            // value landed there too, which turned a typo into a silent
            // downgrade onto legacy transport.
            //
            // lava is the default because it is the only backend that shells
            // out for nothing: tatara-lisp evaluated in-process by lava_eval,
            // rendered to terraform JSON, handed to magma over provider gRPC.
            // The embedded Ruby backend reaches git 14 times to fetch gems and
            // embeds unrestricted CRuby — no $SAFE, no taint, no timeout — in
            // this operator's address space, where `Kernel#system` is reachable
            // from CR content on the fleet control plane.
            //
            // An unrecognized value now warns and still lands on lava rather
            // than silently choosing anything else.
            other => {
                if !other.is_empty() {
                    tracing::warn!(
                        requested = %other,
                        "unrecognized PANGEA_COMPILER_BACKEND; using lava (the default).                          Known values: lava, embedded, http"
                    );
                }
                info!(
                    lava_ruby = op_cfg.compiler.lava_ruby,
                    "Compiler backend: lava (tatara-lisp, no CRuby, no subprocess)"
                );
                std::sync::Arc::new(
                    pangea_operator::ruby::LavaCompilerBackend::from_env()
                        .with_ruby(op_cfg.compiler.lava_ruby),
                )
            }
        };

    // Create controller state
    let state = ControllerState::new(
        client.clone(),
        metrics.clone(),
        executor_config,
        compiler_backend.clone(),
        pangea_operator::controller::workspace_budget::BudgetConfig {
            per_scope: op_cfg.reconcile.budget_per_workspace,
            global: op_cfg.reconcile.budget_global,
        },
    )
    .await?;

    // Wire the shared Postgres pool to the `pangea_state` DB so magma's
    // state backend (`ControllerState::state_backend`) goes live. Without
    // this, `state_backend` stays `None` and `executor_for` always falls
    // back to tofu regardless of a CR's `spec.executor`. Connection params
    // come from the standard libpq env names (PGHOST/PGPORT/PGUSER/
    // PGDATABASE/PGPASSWORD); the deploy sets these. PGPASSWORD is the
    // gate: with no password we never attempt a connection and magma
    // simply falls back to tofu — identical to today's behavior. A
    // connect failure logs + continues with the un-pooled `state` (never
    // crashes the operator). See `ControllerState::with_db_pool` +
    // docs/design/0005-autonomic-convergence-on-magma.md.
    // Dedicated readiness-probe pool, deliberately NOT the workload pool.
    //
    // /readyz ran on a clone of the magma pool, which caps at 5 connections.
    // A plan/apply wave holds those 5, so the probe's schema check queued
    // behind real work and blew its own 2s bound — measured on camelot-eks
    // 2026-08-05, "readiness probe: schema-presence check timed out after 2s"
    // interleaved with "magma: state saved" from the same process. The
    // operator reported itself unready precisely BECAUSE it was busy doing
    // its job, which is the same false-signal asymmetry the helmrelease
    // already corrected for liveness (10s x 6) without reaching the shared
    // pool underneath readiness.
    //
    // One connection is enough: the probe is two `LIMIT 0` schema reads.
    // Isolation is the point, not throughput.
    let mut probe_pool: Option<Arc<tokio::sync::RwLock<sqlx::PgPool>>> = None;

    // ── ★ PGPASSWORD IS A CREDENTIAL, NOT A FEATURE GATE ────────────────
    // This used to be `match env::var("PGPASSWORD") { None => …falls back to
    // tofu… }`, which conflated "has a password" with "can connect". Those are
    // not the same thing, and the difference is not academic: a postgres
    // reached over a unix socket under PEER authentication needs no password at
    // all — the kernel vouches for the uid — so the MOST secure configuration
    // was the one that silently disabled magma.
    //
    // Measured on plo 2026-09-06, where the operator runs as a system daemon
    // against a peer-authenticated socket exactly as its node config intends:
    //
    //   INFO no PGPASSWORD; magma state backend not wired, magma falls back to
    //        tofu
    //
    // with PANGEA_EXECUTOR=magma and PANGEA_FORBID_TOFU=true both set. The
    // forbid gate could not catch it either: `resolve_and_check` reads
    // `cfg!(feature = "executor_magma")`, a BUILD feature that was of course
    // present, so it passed and a tofu executor was constructed one call later.
    // The node advertised MAGMA-NATIVE and served tofu.
    //
    // So: always attempt the connection, and attach a password only when one
    // exists. A genuine connection failure still falls back to tofu, loudly and
    // with the error — which is a real diagnosis rather than an inferred one.
    let pg_password = env::var("PGPASSWORD").ok().filter(|p| !p.is_empty());

    let state = {
        {
            // Non-secret coordinates come from the typed config; PGPASSWORD
            // stays a direct env read (a secret, deliberately absent from the
            // serialized config surface).
            let pg_host = op_cfg.database.host.clone();
            let pg_port: u16 = op_cfg.database.port;
            let pg_user = op_cfg.database.user.clone();
            let pg_database = op_cfg.database.database.clone();

            let mut connect_options = sqlx::postgres::PgConnectOptions::new()
                .host(&pg_host)
                .port(pg_port)
                .username(&pg_user)
                .database(&pg_database);
            // Absent password = peer/trust auth over the socket. sqlx omits the
            // password field entirely rather than sending an empty one, which is
            // what lets a peer-authenticated connection succeed.
            if let Some(pw) = pg_password.as_deref() {
                connect_options = connect_options.password(pw);
            }

            info!(
                pg_host = %pg_host,
                pg_port,
                pg_user = %pg_user,
                pg_database = %pg_database,
                // Whether a password was supplied, never the password. An
                // operator reading this needs to know WHICH auth path was
                // taken when diagnosing a refusal.
                password_supplied = pg_password.is_some(),
                "Wiring Postgres pool for magma state backend"
            );

            let probe_options = connect_options.clone();

            match sqlx::postgres::PgPoolOptions::new()
                .max_connections(op_cfg.database.pool_max_connections.max(1))
                .connect_with(connect_options)
                .await
            {
                Ok(pool) => {
                    info!("Connected to pangea_state; magma state backend wired");
                    // Best-effort, exactly like the table ensures below: if
                    // the probe pool cannot be built we fall back to the
                    // shared pool at the health-server wiring, which is the
                    // pre-existing behaviour rather than a regression.
                    match sqlx::postgres::PgPoolOptions::new()
                        .max_connections(1)
                        .acquire_timeout(std::time::Duration::from_secs(2))
                        .connect_with(probe_options)
                        .await
                    {
                        Ok(p) => {
                            probe_pool = Some(Arc::new(tokio::sync::RwLock::new(p)));
                            info!("Readiness probe pool wired (isolated from the magma pool)");
                        }
                        Err(e) => warn!(
                            error = %e,
                            "failed to wire the dedicated readiness pool; \
                             /readyz falls back to sharing the magma pool"
                        ),
                    }
                    let state = state.with_db_pool(pool).with_forget(&op_cfg.state);
                    // Ensure the durable artifact table exists before any
                    // magma plan/apply persists rendered config / plan /
                    // bundle (zero-disk path). Best-effort: a failure here
                    // logs + continues — the magma executor's per-op typed
                    // errors surface the gap loudly rather than silently
                    // writing to disk. Per ★★ MAGMA-NATIVE EXECUTION.
                    if let Some(store) = state.artifact_store.as_ref() {
                        if let Err(e) = store.ensure_table().await {
                            warn!(error = %e, "failed to ensure pangea_meta.artifacts table");
                        }
                    }
                    // Same best-effort pattern for the advisory-lock
                    // tracking table: `pg_try_advisory_lock` itself needs
                    // no table (it's a built-in Postgres session
                    // primitive), so a failure here only loses the
                    // `pangea_meta.state_locks` observability rows, never
                    // the actual mutual-exclusion guarantee `handle_applying`
                    // / `handle_destroying` depend on.
                    if let Some(lock_mgr) = state.state_lock.as_ref() {
                        if let Err(e) = lock_mgr.ensure_lock_table().await {
                            warn!(error = %e, "failed to ensure pangea_meta.state_locks table");
                        }
                    }
                    state
                }
                Err(e) => {
                    warn!(
                        error = %e,
                        "failed to connect to pangea_state; magma state backend not wired, \
                         magma falls back to tofu"
                    );
                    state
                }
            }
        }
    };

    // Shared shutdown-in-progress flag (M2, Gap D) — flipped true the moment a drain signal is
    // received, before any controller is aborted, so /readyz on every
    // health server this process runs reflects "draining" immediately
    // rather than waiting on a DB probe (or a DB-less deploy's
    // unconditional 200) to notice.
    let shutting_down: ShuttingDown = Arc::new(std::sync::atomic::AtomicBool::new(false));

    // Spawn health server (8080) — /healthz + /readyz; also serves
    // /metrics for back-compat with scrape configs that hit the
    // health port. /readyz probes the magma state-backend pool (when
    // wired) with a bounded schema-presence check, so the pod is
    // pulled from the Service endpoints while Postgres — or its
    // schema — is unavailable.
    let health_metrics = metrics.clone();
    // Prefer the isolated probe pool; fall back to the shared magma pool so a
    // probe-pool failure degrades to the previous behaviour rather than
    // leaving /readyz with no DB to check at all.
    let health_ready_pool = probe_pool.clone().or_else(|| state.db_pool.clone());
    let health_addr = config.health_addr;
    let health_shutting_down = shutting_down.clone();
    pangea_operator::observability::set_sparse_series(op_cfg.servers.metrics_sparse);
    let bind_retry =
        pangea_operator::observability::BindRetry::from_setting(op_cfg.servers.bind_retry);
    tokio::spawn(async move {
        if let Err(e) = run_health_server(
            health_addr,
            health_metrics,
            health_ready_pool,
            health_shutting_down,
            bind_retry,
        )
        .await
        {
            error!(error = %e, "Health server error");
        }
    });

    // Spawn dedicated metrics server (9090) so the container/service
    // declared "metrics" port actually has something behind it. Same
    // handler shape as health_addr; ServiceMonitor scrapes hit this.
    // No DB readiness probe here — a scrape endpoint's readiness is
    // liveness, and adding a DB probe to it adds no signal — but it
    // still shares the shutdown flag for consistency.
    let metrics_only = metrics.clone();
    let metrics_addr = config.metrics_addr;
    let metrics_shutting_down = shutting_down.clone();
    tokio::spawn(async move {
        if let Err(e) = run_health_server(
            metrics_addr,
            metrics_only,
            None,
            metrics_shutting_down,
            bind_retry,
        )
        .await
        {
            error!(error = %e, "Metrics server error");
        }
    });

    info!(%config.health_addr, %config.metrics_addr, "Health + metrics servers started");

    // Install the SIGTERM/SIGINT drain handler EARLY — before leader election —
    // so a follower pod still waiting for the lease exits promptly when
    // Kubernetes scales it down or rolls it.
    let shutdown = ShutdownController::install();

    // ── Leader election ────────────────────────────────────────────────────
    // Exactly one pod reconciles at a time (magma/tofu hold per-workspace state
    // locks). The health/readiness servers above are ALREADY live and do NOT
    // depend on the lease, so under a RollingUpdate a broken new image never
    // becomes Ready while the old leader keeps the lease and keeps reconciling
    // — a bad rollout is a no-op, not an outage. Only when the new pod is Ready
    // does k8s terminate the old one, releasing the lease for a clean handoff.
    // Set LEADER_ELECTION=false to disable (single-instance / local / tests).
    let leader_handle = if leader_election_enabled() {
        let cfg = LeaderConfig::from_env();
        let elector = LeaderElector::new(client.clone(), cfg);
        info!(
            identity = %elector.identity(),
            lease = %elector.lease_name(),
            "Leader election enabled — acquiring lease before starting controllers"
        );
        // Acquire leadership, but bail cleanly if we are drained while still a
        // follower waiting for the lease.
        let mut acquire_drain = shutdown.token();
        let outcome = tokio::select! {
            _ = acquire_drain.wait_ref() => None,
            o = elector.acquire() => Some(o),
        };
        match outcome {
            None => {
                info!("Shutdown received while awaiting leadership — exiting without starting controllers");
                return Ok(());
            }
            // RBAC/Lease API unavailable — run as a singleton (pre-leader-
            // election behavior). No renew task; nothing to step down from.
            Some(Leadership::Unavailable) => None,
            Some(Leadership::Acquired) => {
                info!("Acquired leadership — starting controllers");
                // Keep the lease renewed in the background; the task returns if
                // leadership is ever lost, which we treat as a shutdown trigger.
                let renew = elector.clone();
                Some(tokio::spawn(async move {
                    renew.keep_renewed().await;
                }))
            }
        }
    } else {
        info!(
            "Leader election disabled (LEADER_ELECTION=false) — starting controllers immediately"
        );
        None
    };

    tokio::spawn(pangea_operator::observability::projection::run(
        client.clone(),
        metrics.clone(),
        op_cfg.identity.namespace.clone(),
    ));
    tokio::spawn(pangea_operator::controller::template::forget::run(
        state.clone(),
    ));

    // Spawn controllers
    let template_state = state.clone();
    let template_controller = tokio::spawn(async move {
        let controller = TemplateController::new(template_state);
        if let Err(e) = controller.run().await {
            error!(error = %e, "Template controller error");
        }
    });

    let namespace_state = state.clone();
    let namespace_controller = tokio::spawn(async move {
        let controller = NamespaceController::new(namespace_state);
        if let Err(e) = controller.run().await {
            error!(error = %e, "Namespace controller error");
        }
    });

    let flow_state = state.clone();
    let flow_controller = tokio::spawn(async move {
        let controller = FlowController::new(flow_state);
        if let Err(e) = controller.run().await {
            error!(error = %e, "Flow controller error");
        }
    });

    let packer_build_state = state.clone();
    let packer_build_controller = tokio::spawn(async move {
        let controller = PackerBuildController::new(packer_build_state);
        if let Err(e) = controller.run().await {
            error!(error = %e, "PackerBuild controller error");
        }
    });

    let ami_test_state = state.clone();
    let ami_test_controller = tokio::spawn(async move {
        let controller = AmiTestController::new(ami_test_state);
        if let Err(e) = controller.run().await {
            error!(error = %e, "AmiTest controller error");
        }
    });

    let image_pipeline_state = state.clone();
    let image_pipeline_controller = tokio::spawn(async move {
        let controller = ImagePipelineController::new(image_pipeline_state);
        if let Err(e) = controller.run().await {
            error!(error = %e, "ImagePipeline controller error");
        }
    });

    let synth_format_state = state.clone();
    let synth_format_controller = tokio::spawn(async move {
        let controller = SynthesizerFormatController::new(synth_format_state);
        if let Err(e) = controller.run().await {
            error!(error = %e, "SynthesizerFormat controller error");
        }
    });

    let compliance_schedule_state = state.clone();
    let compliance_schedule_controller = tokio::spawn(async move {
        let controller = ComplianceScheduleController::new(compliance_schedule_state);
        if let Err(e) = controller.run().await {
            error!(error = %e, "ComplianceSchedule controller error");
        }
    });

    let compliance_binding_state = state.clone();
    let compliance_binding_controller = tokio::spawn(async move {
        let controller = ComplianceBindingController::new(compliance_binding_state);
        if let Err(e) = controller.run().await {
            error!(error = %e, "ComplianceBinding controller error");
        }
    });

    // PangeaDashboard reconciler — renders a dashboard CR's inline Pangea
    // Ruby through the shared (embedded) compiler backend into Grafana
    // JSON, then upserts a sidecar-labelled ConfigMap the vm-stack Grafana
    // dashboard sidecar loads. See docs/DASHBOARD-AS-CODE.md.
    let dashboard_state = state.clone();
    let dashboard_controller = tokio::spawn(async move {
        let controller = DashboardController::new(dashboard_state);
        if let Err(e) = controller.run().await {
            error!(error = %e, "PangeaDashboard controller error");
        }
    });

    // M1 — ArchitectureGem reconciler. Reuses the shared compiler
    // backend already in state — same dispatch as every other
    // controller (template, packer, synthesizer-format).
    let arch_gem_client = state.client.clone();
    let arch_gem_backend = state.compiler_backend.clone();
    let arch_gem_policy = state.operator_policy.clone();
    let arch_gem_metrics = state.metrics.clone();
    let architecture_gem_controller = tokio::spawn(async move {
        pangea_operator::controller::architecture_gem_controller::run(
            arch_gem_client,
            arch_gem_backend,
            arch_gem_policy,
            arch_gem_metrics,
        )
        .await;
        error!("ArchitectureGem controller exited");
    });

    // M1+ — WorkspaceCatalog reconciler. Watches WorkspaceCatalog CRs;
    // populates status.{templateCount, verified, conditions} based on
    // (a) the readiness of every required ArchitectureGem and (b) the
    // count of InfrastructureTemplate CRs labeled with this catalog.
    // The cascade root for workspace-level policy.
    let wsc_client = state.client.clone();
    let wsc_policy = state.operator_policy.clone();
    let wsc_metrics = state.metrics.clone();
    let wsc_artifacts = state.artifact_store.clone();
    let workspace_catalog_controller = tokio::spawn(async move {
        pangea_operator::controller::workspace_catalog_controller::run(
            wsc_client,
            wsc_policy,
            wsc_metrics,
            wsc_artifacts,
        )
        .await;
        error!("WorkspaceCatalog controller exited");
    });

    // ReconciliationLoop (roda) reconciler — the loop-granularity axis
    // of reconciliation topology. Watches ReconciliationLoop CRs;
    // resolves each loop's label selector against the fleet's
    // InfrastructureTemplates and reports membership + ticks at the loop's
    // cadence. First increment: membership + observation + cadence; cadence-
    // ownership + the malha one-per-resource axis are the next increment.
    let roda_client = state.client.clone();
    let roda_metrics = state.metrics.clone();
    let reconciliation_loop_controller = tokio::spawn(async move {
        pangea_operator::controller::reconciliation_loop_controller::run(roda_client, roda_metrics)
            .await;
        error!("ReconciliationLoop controller exited");
    });

    // OperatorPolicy controller — propagates `OperatorPolicy/default`
    // spec into the in-memory cache that every other controller reads
    // via `policy_gate`, and mirrors spec → status. Started before any
    // other controller's first reconcile would benefit from a faster
    // policy lookup, but order doesn't actually matter — the cache
    // initializes to permissive so worst case is a few extra reconciles
    // before the policy propagates.
    let operator_policy_state = state.clone();
    let operator_policy_controller = tokio::spawn(async move {
        let controller = OperatorPolicyController::new(operator_policy_state);
        if let Err(e) = controller.run().await {
            error!(error = %e, "OperatorPolicy controller error");
        }
    });

    // PangeaFleetStatus controller — refreshes the cluster-scoped
    // singleton with per-CRD-class aggregations every 30s. Bypasses
    // OperatorPolicy.globalSuspend so fleet visibility stays live
    // even while user-resource reconciles are paused. Self-creates
    // the `default` CR on startup.
    let fleet_status_client = state.client.clone();
    let fleet_status_metrics = state.metrics.clone();
    let fleet_status_controller = tokio::spawn(async move {
        pangea_operator::controller::fleet_status_controller::run(
            fleet_status_client,
            fleet_status_metrics,
        )
        .await;
        error!("PangeaFleetStatus controller exited");
    });

    info!("Controllers started");

    // Start GraphQL server
    #[cfg(feature = "graphql")]
    {
        let graphql_client = client.clone();
        let graphql_addr = config.graphql_addr;
        tokio::spawn(async move {
            if let Err(e) = run_graphql_server(graphql_addr, graphql_client).await {
                error!(error = %e, "GraphQL server error");
            }
        });
        info!(%config.graphql_addr, "GraphQL server started");
    }

    // Wait for either a SIGTERM/SIGINT drain OR loss of leadership (another pod
    // took the lease). Either way, stop the controllers and exit; Kubernetes
    // restarts us as a follower if it was a leadership loss.
    match leader_handle {
        Some(handle) => {
            let mut drain = shutdown.token();
            tokio::select! {
                _ = drain.wait_ref() => info!("Shutdown signal received, stopping operator"),
                _ = handle => warn!(
                    "Lost leadership lease — stopping controllers so a single reconciler is preserved"
                ),
            }
        }
        None => {
            shutdown.token().wait().await;
            info!("Shutdown signal received, stopping operator");
        }
    }

    // Gap D (M2): flip /readyz to
    // failing on every health server FIRST, before touching a single
    // controller — the Service should pull this pod's endpoint before
    // any in-flight or new work routes to it, not after.
    shutting_down.store(true, std::sync::atomic::Ordering::Relaxed);
    info!("Readiness flipped to failing; draining before controller shutdown");

    // Give in-flight magma applies a bounded window to reach their next
    // checkpoint boundary (state + bundle committed atomically to
    // Postgres, an atomicity invariant) before their task is cancelled. Postgres itself rolls
    // back an uncommitted transaction on connection loss either way (no
    // half-applied state can persist), but a hard `.abort()` mid-cycle
    // still discards otherwise-complete work that a grace window lets
    // finish and commit instead of being wastefully retried after restart.
    //
    // This used to be an unconditional `sleep(5s)`, which was wrong in both
    // directions: three orders of magnitude too short for a real cycle (a
    // measured ~11m plan + ~11m apply on pleme-io-opensource), and pure
    // latency for the far more common idle shutdown. It waits on the
    // admission budget now — see `drain` for the incident that motivated it.
    let in_order = op_cfg.provider_guard.stop_in_order;
    if in_order {
        pangea_operator::executor::stopping::raise();
    }
    let drain_budget = std::time::Duration::from_secs(op_cfg.reconcile.drain_max_wait_secs);
    let in_flight_budgets = state.workspace_budgets.clone();
    match pangea_operator::drain::await_in_flight(
        move || {
            pangea_operator::executor::stopping::awaited(
                in_order,
                in_flight_budgets.total_in_flight(),
            )
        },
        drain_budget,
        std::time::Duration::from_secs(1),
    )
    .await
    {
        DrainOutcome::Idle => info!("No expensive phases in flight; draining immediately"),
        DrainOutcome::Drained { waited } => info!(
            waited_secs = waited.as_secs(),
            "In-flight reconcile work committed before shutdown"
        ),
        // The case the old code hit on every single eviction, silently.
        DrainOutcome::Deadline {
            still_in_flight,
            waited,
        } => warn!(
            still_in_flight,
            waited_secs = waited.as_secs(),
            drain_budget_secs = op_cfg.reconcile.drain_max_wait_secs,
            "Drain deadline reached with work still running; aborting will discard these cycles \
             and they will restart from the top. Raise podDisruptionBudget/terminationGracePeriod \
             or shard the workspace if this recurs."
        ),
    }

    // Abort controllers (they run forever)
    template_controller.abort();
    namespace_controller.abort();
    flow_controller.abort();
    packer_build_controller.abort();
    ami_test_controller.abort();
    image_pipeline_controller.abort();
    synth_format_controller.abort();
    compliance_schedule_controller.abort();
    compliance_binding_controller.abort();
    dashboard_controller.abort();
    architecture_gem_controller.abort();
    reconciliation_loop_controller.abort();
    workspace_catalog_controller.abort();
    operator_policy_controller.abort();
    fleet_status_controller.abort();

    // Explicit pool.close() — confirmed absent before this change; the
    // pool previously just died with the process. Closing signals every
    // idle connection to terminate and refuses new acquisitions, so the
    // CNPG primary sees a clean disconnect rather than a dropped-socket
    // ambiguity on the next connection-count/idle-timeout check.
    if let Some(pool) = state.db_pool.as_ref() {
        pool.read().await.close().await;
        info!("magma Postgres pool closed");
    }

    info!("Pangea Operator stopped");
    Ok(())
}

/// One-shot schema-migration mode (`--migrate`). Connects the PG pool
/// using the same `PGHOST`/`PGUSER`/`PGDATABASE`/`PGPASSWORD` coordinates
/// the normal startup path reads, runs the same idempotent
/// [`pangea_operator::backend::ArtifactStore::ensure_table`] /
/// [`pangea_operator::backend::StateLock::ensure_lock_table`] calls, then
/// exits.
///
/// Milestone M1 — meant to be invoked as a
/// shinka `DatabaseMigration`'s migrator command, so the schema-ready
/// signal becomes an explicit, observable step a `shinka-wait` init
/// container can poll, rather than the best-effort ensure buried inside
/// the main process's happy path (which logs a warning and continues on
/// failure — the right posture for a long-running process that must
/// keep converging, wrong for a discrete migration step whose entire
/// job is to surface a schema problem loudly before the main container
/// ever starts). Every failure path here returns `Err` (non-zero exit),
/// the inverse of the main path's converge-don't-crash posture.
async fn run_migrate() -> Result<()> {
    info!(
        version = env!("CARGO_PKG_VERSION"),
        "Running pangea-operator --migrate"
    );

    let pg_password = env::var("PGPASSWORD")
        .ok()
        .filter(|p| !p.is_empty())
        .ok_or_else(|| {
            pangea_operator::error::Error::Config("--migrate requires PGPASSWORD to be set".into())
        })?;

    let resolved = pangea_operator::config::OperatorConfig::resolve();
    let op_cfg = resolved.into_value();

    let connect_options = sqlx::postgres::PgConnectOptions::new()
        .host(&op_cfg.database.host)
        .port(op_cfg.database.port)
        .username(&op_cfg.database.user)
        .password(&pg_password)
        .database(&op_cfg.database.database);

    info!(
        pg_host = %op_cfg.database.host,
        pg_port = op_cfg.database.port,
        pg_user = %op_cfg.database.user,
        pg_database = %op_cfg.database.database,
        "Connecting for --migrate"
    );

    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect_with(connect_options)
        .await?;
    let pool = Arc::new(pool);

    pangea_operator::backend::ArtifactStore::new(pool.clone())
        .ensure_table()
        .await?;
    pangea_operator::backend::StateLock::new(pool)
        .ensure_lock_table()
        .await?;

    info!("--migrate: schema ensured successfully");
    Ok(())
}

async fn run_reconcile_repo_settings() -> Result<()> {
    let args: Vec<String> = env::args().collect();
    let value_of = |flag: &str| -> Option<String> {
        args.iter()
            .position(|a| a == flag)
            .and_then(|i| args.get(i + 1))
            .cloned()
    };
    let config_err = |m: String| pangea_operator::Error::Config(m);
    let owner = value_of("--owner").unwrap_or_else(|| "pleme-io".to_string());
    let catalogue_path = value_of("--catalogue").ok_or_else(|| {
        config_err("--reconcile-repo-settings needs --catalogue <path to org.yaml>".into())
    })?;
    let token = github_credential(&args)?.ok_or_else(|| {
        config_err(
            "--reconcile-repo-settings needs --app-token-file <path> or --token-file <path>: it writes repository settings"
                .into(),
        )
    })?;
    let raw = std::fs::read_to_string(&catalogue_path)
        .map_err(|e| config_err(format!("reading {catalogue_path}: {e}")))?;
    let catalogue: pangea_operator::org_resolve::OrgCatalogue = serde_yaml::from_str(&raw)
        .map_err(|e| config_err(format!("parsing {catalogue_path}: {e}")))?;
    let only: Option<Vec<String>> =
        value_of("--only").map(|s| s.split(',').map(|p| p.trim().to_string()).collect());
    let dry_run = args.iter().any(|a| a == "--dry-run");
    let outcomes = pangea_operator::org_settings::reconcile_repo_settings(
        &catalogue,
        &owner,
        &token,
        only.as_deref(),
        dry_run,
    )
    .await
    .map_err(config_err)?;
    println!(
        "{}",
        serde_json::to_string_pretty(&outcomes).map_err(pangea_operator::Error::Serialization)?
    );
    Ok(())
}

/// The one place the org resolver and settings reconciler pick a credential.
/// `--app-token-file` names a GitHub App installation token minted outside this
/// binary; `--token-file` and `GITHUB_TOKEN` are PATs, which `--pat-enabled false`
/// configures off.
fn github_credential(args: &[String]) -> Result<Option<String>> {
    let value_of = |flag: &str| -> Option<String> {
        args.iter()
            .position(|a| a == flag)
            .and_then(|i| args.get(i + 1))
            .cloned()
    };
    let policy = pangea_operator::github_credential::CredentialPolicy::parse(
        value_of("--pat-enabled").as_deref(),
    )
    .map_err(pangea_operator::Error::Config)?;
    pangea_operator::github_credential::resolve(
        pangea_operator::github_credential::CredentialRequest {
            app_token_file: value_of("--app-token-file"),
            token_file: value_of("--token-file"),
            env_token: env::var("GITHUB_TOKEN").ok(),
            policy,
        },
    )
    .map_err(pangea_operator::Error::Config)
}

/// One-shot org resolution — see the `--resolve-org` flag in `main`.
///
/// Reads the catalogue YAML, resolves each row against the live GitHub API, and
/// prints the record list as JSON on stdout.
///
/// ── CREDENTIAL ──
/// `GITHUB_TOKEN` if present, anonymous otherwise. Anonymous is a legitimate
/// mode, not a degraded one: repository existence and visibility are public
/// facts for public repos, and `look_up` maps 404 to `Ok(None)` (absent) while
/// 403 stays an error — so a rate-limited anonymous run FAILS rather than
/// reporting every repo as absent. That distinction is the whole reason this
/// can be trusted without a credential.
async fn run_resolve_org() -> Result<()> {
    let args: Vec<String> = env::args().collect();
    let value_of = |flag: &str| -> Option<String> {
        args.iter()
            .position(|a| a == flag)
            .and_then(|i| args.get(i + 1))
            .cloned()
    };

    let owner = value_of("--owner").unwrap_or_else(|| "pleme-io".to_string());
    let catalogue_path = value_of("--catalogue").ok_or_else(|| {
        pangea_operator::Error::Config(
            "--resolve-org needs --catalogue <path to org.yaml>".to_string(),
        )
    })?;

    let raw = std::fs::read_to_string(&catalogue_path)
        .map_err(|e| pangea_operator::Error::Config(format!("reading {catalogue_path}: {e}")))?;
    let catalogue: pangea_operator::org_resolve::OrgCatalogue = serde_yaml::from_str(&raw)
        .map_err(|e| pangea_operator::Error::Config(format!("parsing {catalogue_path}: {e}")))?;

    // ── `--emit overlays`: THE TIER FOLD, OFFLINE ─────────────────────────
    // `resolved_rows` is pure — it folds repo_defaults, the named profiles and
    // the row, and touches no network. So this dumps exactly what each row
    // RESOLVES TO, plus which tier supplied each setting, in milliseconds and
    // with no credential.
    //
    // It exists to be a migration ORACLE. Moving a workspace onto the tiers
    // means deleting thousands of restated lines from `org.yaml`, and the only
    // honest way to do that is a differential: dump the overlays before, dump
    // them after, and require the diff to be exactly the rows whose inherited
    // value was WRONG. Without it, a reduction is a hope.
    //
    // Ordered before the credential handling below on purpose: an offline
    // question must not require a token.
    if value_of("--emit").as_deref() == Some("overlays") {
        let rows = catalogue
            .resolved_rows()
            .map_err(pangea_operator::Error::Config)?;
        let dump: Vec<serde_json::Value> = rows
            .iter()
            .map(|(row, prov)| {
                serde_json::json!({
                    "name": row.name,
                    "inherits": row.inherits,
                    "resolved": row.overlay,
                    // ── THE RECORD IS WHAT THE ARCHITECTURE ACTUALLY READS ──
                    // The overlay is the folded DECLARATION; `record_for`
                    // then applies the gem defaults to whatever is still
                    // unset. So two catalogues can differ in their overlays
                    // and render IDENTICAL records — which is exactly the
                    // common case when hoisting a value that already matched
                    // the gem. A migration differential taken on overlays
                    // alone would report changes that do not exist, and
                    // (worse) could miss one that does. `live: None` because
                    // this is offline; it affects only `live_visibility` and
                    // `exists_on_github`, which no catalogue edit can move.
                    "record": pangea_operator::org_resolve::record_for(row, None),
                    "from": prov
                        .iter()
                        .map(|(k, t)| {
                            (
                                k.clone(),
                                match t {
                                    pangea_operator::org_resolve::Tier::WorkspaceDefaults => {
                                        "workspace".to_string()
                                    }
                                    pangea_operator::org_resolve::Tier::Profile(n) => {
                                        format!("profile:{n}")
                                    }
                                    pangea_operator::org_resolve::Tier::Row => "row".to_string(),
                                },
                            )
                        })
                        .collect::<std::collections::BTreeMap<_, _>>(),
                })
            })
            .collect();
        info!(
            catalogue = %catalogue_path,
            rows = dump.len(),
            "tier fold complete (offline — no API calls, no credential)"
        );
        println!(
            "{}",
            serde_json::to_string_pretty(&dump).map_err(pangea_operator::Error::Serialization)?
        );
        return Ok(());
    }

    // `only` narrows the run to named repos — a subset is a legitimate plan
    // rather than a partial one, which is why resolve() takes it explicitly.
    let only: Option<Vec<String>> =
        value_of("--only").map(|s| s.split(',').map(|p| p.trim().to_string()).collect());

    // ── CREDENTIAL SOURCE: a FILE is preferred over the environment ──────
    // cofre's zero-plaintext discipline is explicit that a secret never enters
    // argv, env or logs. A systemd unit reading a sops-materialized secret has
    // to get it in somehow, and `export GITHUB_TOKEN=$(cat …)` puts it in this
    // process's environment where `/proc/<pid>/environ` and any child inherit
    // it. `--token-file` names the PATH — argv-safe — and the bytes are read
    // here and never re-exported.
    //
    // `GITHUB_TOKEN` still works, so nothing that already used it breaks. The
    // file wins when both are present: an explicit flag beats an ambient
    // variable, and silently preferring the ambient one is how a caller ends
    // up authenticating as somebody else.
    let token = github_credential(&args)?;

    let records = pangea_operator::org_resolve::resolve(
        &catalogue,
        &owner,
        token.as_deref(),
        only.as_deref(),
    )
    .await
    .map_err(pangea_operator::Error::Config)?;

    info!(
        owner = %owner,
        catalogue = %catalogue_path,
        resolved = records.len(),
        authenticated = token.is_some(),
        emit = %value_of("--emit").unwrap_or_else(|| "records".to_string()),
        "org resolution complete"
    );

    // ── ★ A RESOLUTION THAT RESOLVED NOTHING IS NOT AN ANSWER ─────────────
    // An empty record list serialized to stdout is a perfectly well-formed
    // document that a downstream `kubectl patch` would apply, replacing a
    // converged 1005-repo spec with nothing — and every layer would report
    // success. This is the defect family that dominated the 2026-09-06/07
    // convergence work (an absent result read as a successful answer), so the
    // refusal is here rather than left to the consumer.
    //
    // A genuinely-empty catalogue is not a thing we have: `org.yaml` with zero
    // repos would be a deleted file, which the read above already fails on.
    if records.is_empty() {
        return Err(pangea_operator::Error::Config(format!(
            "resolved 0 repositories from {catalogue_path} — refusing to emit. \
             An empty result would apply as a spec with no repositories and \
             report success. Check that the catalogue path is the intended one \
             and that `--only` (if given) names repositories that exist in it."
        )));
    }

    // ── EMIT SHAPE ────────────────────────────────────────────────────────
    // `records` (the default) is the raw list, for a human or a committed
    // artifact. `cr-patch` is a merge-patch document for an
    // InfrastructureTemplate's `spec.variables`, so the node-local
    // materialization unit is `pangea-operator … | kubectl patch -p -` with no
    // shell logic between them — the NO-SHELL law's requirement that the glue
    // carry no conditionals, no loops and no assembly.
    //
    // The variable NAMES here are the lava architecture's interpolation
    // contract (`github-org-repos.tlisp` reads `{owner}`, `{repo_count}` and
    // loops `repos`), not a free choice. `labels` is present-and-empty
    // deliberately: the architecture indexes it, and an ABSENT key and an
    // EMPTY list are different things to the interpolator.
    match value_of("--emit").as_deref() {
        None | Some("records") => {
            println!(
                "{}",
                serde_json::to_string_pretty(&records)
                    .map_err(pangea_operator::Error::Serialization)?
            );
        }
        Some("cr-patch") => {
            // The shape lives in `org_resolve::cr_patch`, beside the records
            // it describes and where its contract with the lava architecture
            // is unit-tested. Two copies of a shape are two shapes.
            let patch = pangea_operator::org_resolve::cr_patch(&owner, &records);
            println!(
                "{}",
                serde_json::to_string(&patch).map_err(pangea_operator::Error::Serialization)?
            );
        }
        Some(other) => {
            // A typo must not be indistinguishable from silence — the same
            // reasoning `Dialect` records for not copying `spec.executor`'s
            // `_ => None` fall-through.
            return Err(pangea_operator::Error::Config(format!(
                "--emit {other}: unknown emit shape. Known: `records` (default, the raw list), \
                 `cr-patch` (a merge patch for spec.variables), \
                 `overlays` (the tier fold, offline — no network, no credential)."
            )));
        }
    }
    Ok(())
}
