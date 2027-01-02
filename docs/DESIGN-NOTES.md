---
kind: explanation
checked: 2026-12-29
---

# Operator design notes

Detail moved out of CLAUDE.md. The rules stay in CLAUDE.md.

## Two Postgres credential routes — probe the one that executes

The operator reaches Postgres by **two independent routes**, and they
resolve credentials from completely different places. Conflating them
produced a permanent false negative on `PangeaNamespace.status.backendReady`
(fixed 2026-07-28; `controller/namespace_controller.rs`).

| Route | Credentials from | Who uses it |
|---|---|---|
| **Operator pool** | process env `PGHOST`/`PGPORT`/`PGUSER`/`PGDATABASE`/`PGPASSWORD`, wired at startup in `main.rs` (`PGPASSWORD` is the gate) | **magma** — every plan, apply, state row and `pangea_meta.artifacts` row, via `ControllerState`'s `state_backend` / `artifact_store` / `state_lock` |
| **secretRef** | a Kubernetes Secret named by `PangeaNamespace.spec.backend.pg.secretRef` | the legacy **tofu** executor, which renders those coordinates into `backend.tf.json` |

**On the magma path the CR's `secretRef` is never used to connect.** So a
readiness probe that resolves `secretRef` is asking about a connection
nothing exercises. `verify_postgres_backend_with` therefore picks its
route by comparing `PgCoordinates` (host/port/database) — the operator's
pool when it addresses the same database the CR declares, `secretRef`
otherwise — and liveness-probes whichever one it picked.

**Why the `secretRef` fallback namespace cannot be repaired instead.**
`PangeaNamespace` is cluster-scoped, so a `secretRef` with no `namespace`
has no defensible default. `resolve_secret_namespace` falls back
`secretRef.namespace` → `POD_NAMESPACE` → `"pangea-system"`, and
`POD_NAMESPACE` is not in the deployment env, so every lookup landed in
`pangea-system` — which holds no Secrets at all. Setting `POD_NAMESPACE`
would *not* have fixed it: on camelot-eks the two CRs' Secrets live in
two different namespaces (`pangea-database-superuser` in `camelot`,
`pangea-db-creds` in `pleme-io-opensource`), so any single fallback is
wrong for at least one of them. Following the executor is the only fix
that works for both.

**A readiness probe must be able to say both things.** Never make one
unconditionally true to clear a false negative — that trades it for a
false positive, which is strictly worse for a health signal. `backendReady`
feeds `fleet_status_controller::aggregate_pangea_namespaces`, so a probe
stuck on one answer silently mis-reports fleet-wide backend health. Both
directions are pinned in `namespace_controller::backend_probe_tests` via
the `NamespaceBackendEnv` seam, including the case where a healthy but
unrelated operator pool must NOT be borrowed as proof.

## The `plan` / `bundle` artifact rows are rewritten every cycle — on purpose

`MagmaExecutor::plan` calls `put_plan` + `put_bundle` unconditionally,
before the `has_changes` branch. On a large workspace that is multiple MB
of TOAST + WAL per cycle (measured on camelot-eks 2026-07-28:
`pleme-io-opensource`'s `plan` row is 3,077,001 B and its `bundle`
3,064,303 B, against a table holding 2.3 MB of real data), and it looks
like obvious dead work. It is not safely skippable, and the reasons are
non-obvious enough to be worth stating (investigated + rejected
2026-07-28):

- **A `content_hash` skip can never fire.** `magma_types::Plan.created_at`
  and `magma_bundle::Bundle.built_at` (plus six more nested timestamps)
  are serialized fields, so the bytes — and their BLAKE3 — differ every
  cycle over an unchanged world. Such a gate would look like it worked
  while doing nothing. Use `plan.id` (`PlanId`, `Copy + Eq`, excludes
  `created_at`) or `Bundle.bundle_id` if you ever need a semantic key.
- **`put_plan` also re-stamps `source_revision`,** which
  `plan_reuse_is_current` (`executor/magma.rs:209`) compares against the
  `rendered_config` row's revision. Freeze it and a source change that
  doesn't alter the plan makes the gate permanently false: cache-miss →
  regenerate → still frozen → the hard error at `executor/magma.rs:1637`.
  A wedge, on the largest workspace, plus a doubled plan cost per cycle
  on the way there (plan measured at 651s on that workspace).
- **`put_bundle` is also the lifecycle-FSM reset.** `plan()` writes a
  fresh `LifecycleState` (Idle→Planning, `executor/magma.rs:1510`);
  `apply()` inherits `prev_bundle.lifecycle` (`:1750`) and appends to a
  `history` vec that is never truncated. Skip the write and that history
  grows without bound inside the very blob the skip was meant to stop
  rewriting — and `status.lastCycle.lifecyclePhase` reports a stale phase
  during Planning.

`updated_at` on that table, by contrast, is genuinely write-only — no
SELECT anywhere reads it — so freshness is not what makes the rewrite
load-bearing. The revision stamp and the FSM reset are.

Two documented soundness arguments name the unconditional re-persist
explicitly (`controller/template_controller.rs:2287` and `:6013`); one of
them closed a live cross-template `pendingPlanHash` collision. Any future
attempt must rewrite both. The clean version of this optimization is to
split the small lifecycle handoff out of the large compliance bundle
first, so the bundle write can be `bundle_id`-gated without touching FSM
semantics — a design change, not a write-skip.

## Stalled-pass recovery

A stalled pass is released, not waited on. kube-runtime never runs two
reconciles of one template at once, so the watchdog's re-dispatch annotation
(`template/pass_driver.rs`) waits behind whatever reconcile still holds it. Every
template reconcile runs inside `template/pass_registry.rs`: the re-dispatch first
aborts the in-process pass (dropping its budget permit, heartbeat task and state
lock) unless its own reconcile signed within the heartbeat deadline (`noProgress`
preempts regardless), a pass whose beat lands again withdraws a `heartbeatLost`
stall, and the first reconcile of a new incarnation adopts the pass its
predecessor died in (Pending, own incarnation) instead of leaving it for the
`orphanedPhase` verdict. All three are on by default:
`reactive.preempt_stalled_pass` (`PANGEA_PREEMPT_STALLED_PASS`),
`reactive.resume_stalled_on_heartbeat` (`PANGEA_RESUME_STALLED_ON_HEARTBEAT`) and
`reactive.adopt_orphaned_pass` (`PANGEA_ADOPT_ORPHANED_PASS`).
Receipt: ryn 2026-10-27, `pleme-io-github-repos` read Stalled heartbeatLost for
13 minutes while its 11:55 drift plan was still beating; three nudges queued
behind it until the pod restarted.

## Stale inputs

A template whose `spec.variables` another job writes (a CronJob that lists repos,
a sync that renders hosts) cannot tell a quiet world from a dead writer: the
operator reconciles the last variables it was given and reads Ready either way.
A writer that stamps `pangea.pleme.io/variables-updated-at` (RFC 3339) on each
write gets an `InputsStale` condition (`template/inputs.rs`): `False`
VariablesFresh inside the window, `True` VariablesNotUpdated past it, `Unknown`
UnreadableTimestamp when the stamp does not parse. A template without the
annotation gets no condition. The condition is projected like every other one
(`pangea_template_condition`), so an alert reads it with no new series. The
window is `inputs.stale_after_secs` (`PANGEA_INPUTS_STALE_AFTER_SECONDS`;
default 7200); `0` is off and removes the condition. Suspended templates are not
judged.

## Forgetting a destroyed template

The stored plan carries values read back from state, so a password outlives the
thing it opened: the `plan` row, a Ruby template's `rendered_config` and the state
schema all stayed after the CR and its infrastructure were gone (measured
2026-12-29). `state.*` turns the forgetting on; the default keeps the old behaviour.

| Setting | Env | Default |
|---|---|---|
| `state.forget_after_destroy`: `never`, `ephemeral` (`spec.lifecycle`), `always` | `PANGEA_FORGET_AFTER_DESTROY` | `never` |
| `state.forget_sweep_interval_secs`, held between 60 and 86400 | `PANGEA_FORGET_SWEEP_INTERVAL_SECS` | `3600` |
| `state.forget_grace_secs` | `PANGEA_FORGET_GRACE_SECS` | `86400` |
| `state.destroy_receipt_keep_secs`: the sweep deletes a destroy receipt after this time; `0` keeps it for ever | `PANGEA_DESTROY_RECEIPT_KEEP_SECS` | `0` |

A receipt is also the proof the sweep reads, so it goes only when it says
`destroyed` with nothing remaining, no stored state has the name of its template,
and it did not change since it was read. A failed, partial or unreadable one stays.
It needs `state.forget_after_destroy` on, which starts the sweep.

**At a destroy** (`template/forget.rs::after_destroy`) the receipt must say
`destroyed`, `stateObserved: true` and nothing remaining, and no other watched CR
may share the key `(pangea_<pangeaNamespace>, <name>)`, which does not carry the
Kubernetes namespace. An orphaned, retained, partial or unobserved destroy forgets nothing.

**The sweep** (leader only, at start and then per interval) looks at each key with
no CR. It deletes only when every row is older than the grace, the state row exists
and lists no resource, and nobody holds the state lock. All of it is checked again
in the deleting transaction. Everything else is left and logged by name:

| Left | Why |
|---|---|
| state lists resources | an orphan with resources, a warning on every sweep |
| no state row, or unreadable state | nothing proves that nothing is left |
| `ephemeral`, and no receipt newer than the rows says `lifecycle: ephemeral` | the lifecycle is not recorded anywhere else; receipts written before this setting lack it |
| `scope.watch_namespaces` set, and no receipt places it in a watched namespace | its CR may live in a namespace the operator does not read |
| a state schema with no artifact row | it carries no timestamp, so its age is unknown |

A receipt written before `schemaName` existed places an orphan by its name alone,
and only when the latest such receipt is in a watched namespace, proves an empty
destroy and is newer than the rows, and no CR, no receipt of another namespace, no
second stored key and no unreadable receipt could be a namesake.

A list of CRs or receipts that fails, stops half way or does not parse ends the
sweep with nothing deleted: a failed list never reads as "no CR exists".

The sweep assumes one operator per database. A deleted row leaves the live table at
once; dead tuples, WAL and backups keep it until Postgres vacuums and they expire.

**Why the plan row is not redacted.** `after` already keeps `${var.x}`; the value
sits in `before`, which is the state read at plan time. The apply sends `before` to
the provider as the prior state, after a rotation it holds the old value that the
Secret no longer has, and re-reading it from state would change it under a resumed
apply. The live state row holds the same value in the same database anyway.
A Ruby body is the exception: it binds the value at compile time, so its
`rendered_config` and `after` hold the literal.

## `status.planSummary` receipt

**Receipt, 2026-09-18 (the house router's repeater template).** Status read:
`planSummary: "+76 ~0 -0"`, `autoApprove: false`, `lastPlannedAt 17:40:32`,
`lastAppliedAt 17:42:26`. The obvious reading — "76 creates are pending
against a live router" — is the exact opposite of what happened. Ground truth
on the device: **no file under `/etc/config` modified today** (newest is
`Sep 17 11:36`), `uci changes` empty, uptime 1 day 8:50, hostname and
`network.lan.ipaddr` unchanged. The router was never written to.

What actually ran: plan at 17:40 against empty state → `+76`; the pre-apply
`run_import_prepass` (`:3699`) adopted all 76 via `importHints`; because
`imported_addresses` was non-empty the stale plan file was **discarded**
(`:3705` sets `plan_file = None`) and re-planned against the now-populated
state; the re-plan was empty, so the apply wrote nothing. `driftTotal: 0`
on every drift check since. **Import-first worked exactly as designed — only
the reporting lied.**

## Status-write diff-gate example

Example shape:

```rust
async fn update_full_status(...) -> Result<()> {
    let new_conditions = build_conditions();
    let needs_patch = my_status_needs_patch(
        cr.status.as_ref(),
        new_phase, new_observed_gen, &new_conditions, ...
    );
    if !needs_patch {
        debug!("status unchanged; skipping patch (avoids self-trigger watch loop)");
        return Ok(());
    }
    let patch = serde_json::json!({ "status": ... });
    crate::controller::status_patch::patch_status(cr, &state.client, patch).await?;
    Ok(())
}

fn my_status_needs_patch(
    prev: Option<&MyStatus>,
    new_phase: MyPhase,
    new_observed_gen: i64,
    new_conditions: &[crate::crd::Condition],
) -> bool {
    let prev_phase = prev.and_then(|s| s.phase);
    let prev_observed_gen = prev.map(|s| s.observed_generation).unwrap_or(0);
    let prev_conditions: &[_] = prev.map(|s| s.conditions.as_slice()).unwrap_or(&[]);
    let conditions_match = crate::controller::status::conditions_observably_equal(
        prev_conditions, new_conditions,
    );
    !conditions_match
        || prev_phase != Some(new_phase)
        || prev_observed_gen != new_observed_gen
        || prev.is_none()  // first reconcile must always patch
}
```

The helper is pure (no I/O), trivially testable. Each one comes
with 4-5 unit tests pinning: first-reconcile-must-patch, observable-
field-change-must-patch, timestamp-only-churn-must-skip.

## Compiler backend: lava-ruby gem path and gem cache

Moved from `CLAUDE.md` (Compiler backend) for the context budget.

lava-ruby finds gems on `PANGEA_LAVA_RUBY_LOAD_PATH` (chart `lavaRuby.loadPath`),
and with it unset on every `<gem>/lib` under `/usr/share/lava/ruby`. The image
bakes `packages.<system>.lava-ruby-gems` there: the 14 public pangea gem
inputs plus terraform-synthesizer and abstract-synthesizer as published on
rubygems.org (the versions `pangea-compiler/gemset.nix` pins), read-only and
with no CRuby. A git-sourced template's own clone `lib/` comes first. Private
gem repos are never baked into the public image; a template that needs one
gets it from its own clone or from an explicit load path.

`PANGEA_GEM_CACHE_DIR` (default `/var/pangea/gems`) is the per-CR
git-clone cache for the embedded path; `prepare_gem` clones each
ArchitectureGem's `gitRepository` source into `{cacheDir}/{name}-{ref}/`
and prepends `lib/` to `$LOAD_PATH`. Bundler-resolved gems (dry-struct,
terraform-synthesizer, …) come from the operator image's runtime
closure via `RUBYLIB`.

## Applying progress predicate: three honest limits

Moved from `CLAUDE.md` (ReactivePolicy, `applying` is judged by PROGRESS) for the context budget.

**Three honest limits, none of them rounded up.**

1. **This is a better predicate, not an impossibility proof.** Nothing here
   makes a wedge unrepresentable. Tier: *only-mitigated*.
2. **Planning is NOT covered.** `apply_quantum_secs` is apply-only and
   `magma_plan::plan` is one non-resumable call, so a plan has no partial
   frontier to report and `PhaseTimeout:Planning` remains purely
   wall-clock-judged — which is exactly the 651s shape of the 2026-07-27
   wedge. Giving plan a frontier means making magma's planner resumable;
   that is a magma change, not an operator one.
3. **Absence of a signal is never read as presence of progress.** No cursor
   (tofu, DB-less, first apply of a plan, unreadable row) falls back to the
   pre-existing `phaseEnteredAt` rule. `liveness_witness` takes the LATER of
   the two witnesses, so the change can only ever extend the window, never
   shorten it. Deliberate: a false "alive" costs one slow cycle, a false
   "wedged" force-resets real work (see `template/reactive_policy.rs`'s
   force-reset, and its `is_awaiting_plan_approval` sibling guard).

## Status-write loop receipts

Moved from CLAUDE.md (2026-12-15, context budget).

Every kube-rs controller in this operator MUST follow this two-layer
pattern when writing its own resource's `.status`. Pre-2026-05-07 the
shape was inconsistent across controllers; the rio firefighting wave
(commits c02ab09 → 6a9663f → 4f421cb → ab859b0 → 8a6ccb7 → a0c1370 →
9ccb221) standardized it. New controllers MUST follow the established
shape; existing controllers that drift back to direct `Controller::new`
or unconditional `patch_status` will be caught by the
`PangeaControllerReconcileRateHigh` alert (chart 0.8.14+) within ~1
minute of the regression.

**Why:** any status field built with `Utc::now()` (condition
`lastTransitionTime`, custom `lastUpdatedAt`, etc.) restamps on every
reconcile, so a byte-equal status check ALWAYS reports "differs" — the
PATCH refires the controller's own watch and creates a closed loop at
apiserver-event speed. Observed peaks on rio: 123 PATCH/sec on a
single template, 76 reconciles/sec on OperatorPolicy/default, 10/sec on
PangeaFleetStatus — collectively burning ~7.5 cores via amplified k3s
API churn.

## A pass that is cut

A pod can be asked to stop, or its node can die. The first is orderly: nothing
new is sent, the provider is asked to stop, and the id it hands back is saved.
The second leaves no time, so each create is written down before it is sent.

| Moment | What is stored |
|---|---|
| before a create | one open record: address, time, the id it had before; no attributes |
| after the answer | the state first, then the record is closed |
| the answer never came | the record stays open |

Before a plan, an apply and a destroy each open record is looked up
(`executor/part_finder.rs`, one row per type; `magma_apply::intent`).

| Found | Then |
|---|---|
| exactly one | it is taken into the state; a destroy then removes it |
| none | the record is closed and the part is made |
| more than one, or the lookup failed | the part is refused by name, and a destroy is no success |
| a type without a row, or a login the lookup cannot use | it is made as before, and the log names it |

An accelerator matches by name, by its tags and by a birth time not before the
record; a listener and an endpoint group match below their own parent.

| Setting | Env | Default |
|---|---|---|
| `provider_guard.stop_in_order` | `PANGEA_STOP_IN_ORDER` | `true` |
| `provider_guard.stop_reply_secs`: how long a provider has to answer a stop | `PANGEA_STOP_REPLY_SECS` | `5` |
| `provider_guard.record_creates` | `PANGEA_RECORD_CREATES` | `true` |
| `provider_guard.save_each_create_up_to`: above this many resources the state is saved at most every 5 seconds, and records stay open in between | `PANGEA_SAVE_EACH_CREATE_UP_TO` | `500` |
| `provider_guard.finish_half_made`: a part whose create ended in an error after it was made is `tainted` in the state; the next plan goes on with it as an update that sends what the provider does not show, it is never made twice, and never replaced for it | `PANGEA_FINISH_HALF_MADE` | `true` |
| `provider_guard.apply_width`: how many independent changes of one apply are in flight at the same time, 1 to 16, in one provider process; anything else is refused alone and means 1; a destroy stays at 1 | `PANGEA_MAGMA_APPLY_WIDTH` | `1` |

## The GraphQL API

It is served only to a caller who sends the token. Without a token set it is closed:
every call is refused before anything is read. Before 0.8.33 an unset token meant
that anybody who reached the port could read plans and pause a template.

| Setting | Env | Default |
|---|---|---|
| the token a caller sends as `Authorization: Bearer` | `PANGEA_API_TOKEN` | unset: closed |
| serve it without a login | `PANGEA_GRAPHQL_OPEN` | `false` |

`apply` asks for a pass (`reactive.honor_reconcile_requests` must be on) and
`suspend` pauses. `approve`, `unlock` and `destroy` wrote an annotation that no
part of the operator reads and answered with success; they are refused now and say
what to do instead.

## The state lock

An apply and a destroy hold a Postgres advisory lock on their template, so two of
them never change the same resources at once. Such a lock belongs to the connection
that took it: only that connection can release it, and it gets the same lock again
whenever it asks. Each lock has a connection of its own that lives as long as the
lock. When the holder ends, Postgres frees the lock, so there is no unlock.

Before 0.8.34 the lock was taken and released on whatever connection the pool gave.
A release on another connection left it held, and a second request on the same
connection was granted.

One running apply or destroy takes one connection beside the pool
(`PANGEA_DB_POOL_MAX`); size the database for the pool plus
`PANGEA_RECONCILE_WORKERS`.
