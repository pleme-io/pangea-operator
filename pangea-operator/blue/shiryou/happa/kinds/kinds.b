@moduledoc """
kinds: the custom resource kinds of pangea-operator, as records. engenho-kube-codegen writes this file from their CustomResourceDefinitions, reading each storage version's openAPIV3Schema; edit the generator or the CRDs, never this file.

A record refuses an unknown field and a missing one. A field the schema marks required is a typed field the call must give; every other field is in `unset`, so a call spreads `**unset.<record>` and names only what it sets. A list or map field keeps its type and starts empty; any other optional field starts nil. Every kind also carries `metadata`, which the CRD schema leaves out. A nested object is a record named for its field, singular for a list's items and widened by its parents' names where two shapes would share a name; one shape found at several fields is one record. Field names are snake_case; `wire_names` gives each one's spelling on the wire, and `catalog` the apiVersion, kind, plural and scope of each kind.

    catalog.architecture_gem.plural #=> "architecturegems"
    wire_names.acknowledged_generation #=> "acknowledgedGeneration"
"""

@doc """
action_distribution: the `InfrastructureTemplate.status.lastCycle.actionDistribution` shape. Distribution of plan action verbs across ALL planned changes (including no-op). The compact answer to "what would this cycle actually do?" — replaces having to `kubectl exec` into the pod + parse `magma-bundle.json plan.changes` by hand.

    action_distribution?(action_distribution(**unset.action_distribution)) #=> true
"""
record action_distribution(create, delete, no_op, other, replace, update)

@doc """
secret_ref: the `InfrastructureTemplate.spec.providerCredentials.akeyless.secretRef` shape. Secret containing the Akeyless access-id/access-key pair.

    secret_ref?({}) #=> false
"""
record secret_ref(name: Str, namespace)

@doc """
akeyless: the `InfrastructureTemplate.spec.providerCredentials.akeyless` shape. Akeyless credentials configuration. Used by templates whose Ruby workspace declares an inline `provider :akeyless do api_key_login( access_id:, access_key:) end` block (e.g. a workspace built on a `Pangea::Architectures::*` composition that provisions Akeyless auth methods and secrets). Ruby-side authority model, same as GitHub: the referenced Secret's data keys (typically `AKEYLESS_ACCESS_ID` / `AKEYLESS_ACCESS_KEY` / optionally `AKEYLESS_API_GATEWAY`) are installed verbatim as env vars by the generic `iter_secret_refs` injection loop; the Ruby workspace reads them via `ENV.fetch(…)`. The operator never renders its own `provider "akeyless" { … }` block.

    akeyless?({}) #=> false
"""
record akeyless(secret_ref: secret_ref)

@doc """
architecture_gem_spec_source: the `ArchitectureGem.spec.source` shape. Where the gem source lives. M1 supports gitRepository only; future: published-gem (RubyGems.org) and OCI-artifact modes.

    architecture_gem_spec_source?(architecture_gem_spec_source(**unset.architecture_gem_spec_source)) #=> true
"""
record architecture_gem_spec_source(git_repository, kind)

@doc """
dependency_git_repository: the `ArchitectureGem.spec.dependencies[].gitRepository` shape. Git repository to clone the dependency from. The operator clones it into the gem cache + prepends its `lib/` to `$LOAD_PATH` (embedded Ruby) at reconcile, before the main gem.

    dependency_git_repository?({}) #=> false
"""
record dependency_git_repository(path: Str, ref, secret_ref, url: Str)

@doc """
dependency: the `ArchitectureGem.spec.dependencies[]` shape. A runtime gem dependency the operator clones + `lib/`-prepends to the live `$LOAD_PATH` before the main architecture gem. The typed border for "the operator manages a gem's own dependencies in-memory, for itself."

    dependency?({}) #=> false
"""
record dependency(
  gem_name: Str,
  git_repository: dependency_git_repository,
  kind
)

@doc """
fixture: the `ArchitectureGem.spec.fixtures[]` shape. Smoke-test fixture for one architecture class. The compiler runs the architecture's `.build(…)` method against the inputs and confirms the result compiles to valid Terraform JSON.

    fixture?({}) #=> false
"""
record fixture(class_name: Str, description, fixture_path: Str)

@doc """
architecture_gem_spec: the `ArchitectureGem.spec` shape. ArchitectureGem declares a Pangea architecture gem to be loaded + smoke-tested by the operator's compiler sidecar.

    architecture_gem_spec?({}) #=> false
"""
record architecture_gem_spec(
  dependencies: List(dependency),
  expected_classes: List(Str),
  fixtures: List(fixture),
  gem_name: Str,
  policy,
  refresh_interval,
  source: architecture_gem_spec_source,
  suspend,
  version: Str
)

@doc """
architecture_gem: the pangea.pleme.io/v1alpha1 ArchitectureGem kind. Auto-generated derived type for ArchitectureGemSpec via `CustomResource`

    architecture_gem?({}) #=> false
"""
record architecture_gem(metadata, spec: architecture_gem_spec, status)

@doc """
architecture_gem_spec_policy: the `ArchitectureGem.spec.policy` shape. Gem-level policy defaults — root of the four-level cascade (gem → workspace → template → resource). Lower levels can override with safety precedence (`refuse > requireApproval > autoApply`).

    architecture_gem_spec_policy?(architecture_gem_spec_policy(**unset.architecture_gem_spec_policy)) #=> true
"""
record architecture_gem_spec_policy(
  approval_routing,
  destroy_protection,
  drift_reaction,
  reactive,
  settling_policy
)

@doc """
condition: the `ArchitectureGem.status.conditions[]` shape. Standard kube condition shape.

    condition?({}) #=> false
"""
record condition(
  last_transition_time: Str,
  message: Str,
  reason: Str,
  status: Str,
  type: Str
)

@doc """
fixture_result: the `ArchitectureGem.status.fixtureResults[]` shape. Per-fixture smoke-test result.

    fixture_result?({}) #=> false
"""
record fixture_result(
  class_name: Str,
  error,
  input_hash,
  last_run: Str,
  passed: Bool
)

@doc """
architecture_gem_status: the `ArchitectureGem.status` shape. Status reflecting the loader's view of this gem.

    architecture_gem_status?(architecture_gem_status(**unset.architecture_gem_status)) #=> true
"""
record architecture_gem_status(
  conditions: List(condition),
  fixture_results: List(fixture_result),
  last_reconcile_time,
  loaded_class_count,
  loaded_classes: List(Str),
  missing_classes: List(Str),
  observed_version,
  phase,
  smoke_status
)

@doc """
aws: the `InfrastructureTemplate.spec.providerCredentials.aws` shape. AWS credentials configuration.

    aws?(aws(**unset.aws)) #=> true
"""
record aws(region, role_arn, roles_anywhere, secret_ref)

@doc """
backend: the `PangeaNamespace.spec.backend` shape. State backend configuration.

    backend?({}) #=> false
"""
record backend(pg, s3, type: Str)

@doc """
blocked: the `WorkspaceCatalog.status.leaves.blocked[]` shape.

    blocked?({}) #=> false
"""
record blocked(by: List(Str), leaf: Str)

@doc """
bundle_ref: the `InfrastructureTemplate.status.lastCycle.bundleRef` shape. Reference to the `magma-bundle.json` artifact this cycle produced. Today the bundle lives in the operator pod's emptyDir at `/var/pangea/workspaces/<ns>/<name>/magma-bundle.json` and is only readable via `kubectl exec`. Carrying its `bundleId` + `sha256` here lets observers verify the bundle they fetched matches the cycle they read about. A follow-up slice publishes the bundle as a ConfigMap and extends this struct with `name`/`namespace` fields.

    bundle_ref?({}) #=> false
"""
record bundle_ref(bundle_id: Str, kind: Str, size_bytes: Int)

@doc """
check: the `InfrastructureTemplate.status.preflight.checks[]` shape.

    check?({}) #=> false
"""
record check(check: Str, message, outcome: Str, reason)

@doc """
profile: the `InfrastructureTemplate.status.compliance.profiles[]` shape. Result for a single compliance profile.

    profile?({}) #=> false
"""
record profile(
  failed_control_ids: List(Str),
  profile: Str,
  score: Float,
  status: Str
)

@doc """
compliance: the `InfrastructureTemplate.status.compliance` shape. Compliance check results.

    compliance?({}) #=> false
"""
record compliance(
  failed_controls: Int,
  last_check_at: Str,
  passed_controls: Int,
  profiles: List(profile),
  score: Float,
  skipped_controls: Int,
  status: Str
)

@doc """
config_map_ref: the `InfrastructureTemplate.spec.source.configMapRef` shape. Reference to a ConfigMap containing the template.

    config_map_ref?({}) #=> false
"""
record config_map_ref(key: Str, name: Str, namespace)

@doc """
rule: the `InfrastructureTemplate.spec.conflictPolicy.rules[]` shape. One typed conflict-resolution rule — the *specific* layer. Evaluated top-to-bottom; the first rule whose `resourceTypes` (empty = any) and `kinds` (empty = any) match the conflict wins.

    rule?({}) #=> false
"""
record rule(kinds: List(Str), resolution: Str, resource_types: List(Str))

@doc """
conflict_policy: the `InfrastructureTemplate.spec.conflictPolicy` shape. Typed, cascading conflict-resolution policy — the operator's answer to "apply hit a provider conflict (the resource already exists / is already protected) that the pre-apply import sweep didn't catch." Rather than failing the cycle, the operator classifies each conflict and, for `import`-resolution conflicts, adopts the out-of-band resource via `tofu import` then re-applies (up to `maxRounds`).

    conflict_policy?(conflict_policy(**unset.conflict_policy)) #=> true
"""
record conflict_policy(
  default_resolution,
  enabled,
  max_rounds,
  rules: List(rule)
)

@doc """
counts: the `WorkspaceCatalog.status.leaves.counts` shape.

    counts?({}) #=> false
"""
record counts(
  applying: Int,
  blocked: Int,
  failed: Int,
  planning: Int,
  rate_limited: Int,
  ready: Int,
  stalled: Int
)

@doc """
default_providers: the `PangeaNamespace.spec.defaultProviders` shape. Default provider configuration for templates in this namespace.

    default_providers?(default_providers(**unset.default_providers)) #=> true
"""
record default_providers(aws_region, aws_secret_ref, cloudflare_secret_ref)

@doc """
destroy_authorization: the `InfrastructureTemplate.spec.destroyAuthorization` shape. The break-glass half of a destroy. Absent means no destroy, ever.

    destroy_authorization?({}) #=> false
"""
record destroy_authorization(
  authorized_by: Str,
  expires_at: Str,
  reason: Str,
  template: Str
)

@doc """
drift_detail: the `InfrastructureTemplate.status.driftDetails[]` shape. Per-resource drift / change detail from a plan.

    drift_detail?({}) #=> false
"""
record drift_detail(
  action: Str,
  address: Str,
  attributes: List(Str),
  matched_policy,
  policy_decision,
  risk: Str
)

@doc """
eks: the `InfrastructureTemplate.spec.providerCredentials.kubernetes.eks` shape. EKS cluster whose endpoint, CA and token the operator resolves per run. Mutually exclusive with `secretRef`.

    eks?({}) #=> false
"""
record eks(aws_secret_ref, cluster_name: Str, region: Str)

@doc """
failed: the `WorkspaceCatalog.status.leaves.failed[]` shape.

    failed?({}) #=> false
"""
record failed(leaf: Str, reason: Str, since)

@doc """
failure_escalation: the `ArchitectureGem.spec.policy.reactive.failureEscalation` shape. What to do when consecutive Failed reconciles exceed threshold.

    failure_escalation?(failure_escalation(**unset.failure_escalation)) #=> true
"""
record failure_escalation(max_consecutive_failures, on_exhaustion, routing)

@doc """
floor: the `InfrastructureTemplate.status.leaf.floor` shape.

    floor?({}) #=> false
"""
record floor(cycle_p95_ms, leaf_keys: Int)

@doc """
git_repository: the `ArchitectureGem.spec.source.gitRepository` shape. Git repository — clone the gem at the given ref. Operator (embedded mode) clones into the gem cache + prepends to $LOAD_PATH (Ruby) or registers with the lisp/wasm evaluator per `kind`.

    git_repository?({}) #=> false
"""
record git_repository(path: Str, ref, secret_ref, url: Str)

@doc """
git_repository_secret_ref: the `ArchitectureGem.spec.dependencies[].gitRepository.secretRef` shape. Reference to a Secret containing Git credentials.

    git_repository_secret_ref?({}) #=> false
"""
record git_repository_secret_ref(name: Str, namespace)

@doc """
import_policy: the `InfrastructureTemplate.spec.importPolicy` shape. Automatic-import policy — when set with `autoOnConflict: true`, the operator runs `tofu import` for EVERY plan `create`-action whose resource-type has a natural-ID rule (declared in `naturalIds`, fallback to operator-bundled defaults), substituting against the planned attribute values from `tofu show -json plan`. Resources that already exist in the cloud provider get adopted into state instead of failing the apply with "already exists".

    import_policy?(import_policy(**unset.import_policy)) #=> true
"""
record import_policy(
  adopt_on_already_exists,
  auto_on_conflict,
  natural_ids: Map
)

@doc """
in_flight: the `InfrastructureTemplate.status.progress.inFlight` shape.

    in_flight?({}) #=> false
"""
record in_flight(address: Str, rpc, since: Str)

@doc """
match: the `InfrastructureTemplate.spec.policies[].match` shape. Match criteria. All set fields must match (AND); within each list, any entry counts (OR).

    match?(match(**unset.match)) #=> true
"""
record match(
  actions: List(Str),
  address_patterns: List(Str),
  attributes: List(Str),
  resource_types: List(Str),
  risk_levels: List(Str)
)

@doc """
infrastructure_template_spec_policy: the `InfrastructureTemplate.spec.policies[]` shape. One policy rule. Match clauses use AND semantics (all set fields must match the change); within a clause, list entries use OR semantics (any list entry that matches counts). Empty / omitted clauses are wildcards.

    infrastructure_template_spec_policy?({}) #=> false
"""
record infrastructure_template_spec_policy(
  decision: Str,
  match: match,
  name: Str
)

@doc """
infrastructure_template_spec_source: the `InfrastructureTemplate.spec.source` shape. Source of the infrastructure template.

    infrastructure_template_spec_source?(infrastructure_template_spec_source(**unset.infrastructure_template_spec_source)) #=> true
"""
record infrastructure_template_spec_source(
  config_map_ref,
  git_repository,
  inline
)

@doc """
output_binding_secret_ref: the `InfrastructureTemplate.spec.outputBindings[].secretRef` shape. Where to write the value.

    output_binding_secret_ref?({}) #=> false
"""
record output_binding_secret_ref(key: Str, name: Str, namespace: Str, sensitive)

@doc """
output_binding: the `InfrastructureTemplate.spec.outputBindings[]` shape. One binding of a tofu output to a K8s Secret key. Authored by the user on `InfrastructureTemplate.spec.outputBindings`; consumed by `controller/template/output_bindings.rs::apply_output_bindings` after every successful apply.

    output_binding?({}) #=> false
"""
record output_binding(output: Str, secret_ref: output_binding_secret_ref)

@doc """
secret_file: the `InfrastructureTemplate.spec.secretFiles[]` shape. One named secret resolved into a workspace file. See `InfrastructureTemplateSpec::secret_files`.

    secret_file?({}) #=> false
"""
record secret_file(key: Str, name: Str, secret_ref: secret_ref)

@doc """
secret_key_ref: the `InfrastructureTemplate.spec.secretVariables[].valueFrom.secretKeyRef` shape.

    secret_key_ref?({}) #=> false
"""
record secret_key_ref(key: Str, name: Str)

@doc """
value_from: the `InfrastructureTemplate.spec.secretVariables[].valueFrom` shape.

    value_from?({}) #=> false
"""
record value_from(secret_key_ref: secret_key_ref)

@doc """
secret_variable: the `InfrastructureTemplate.spec.secretVariables[]` shape.

    secret_variable?({}) #=> false
"""
record secret_variable(name: Str, value_from: value_from)

@doc """
infrastructure_template_spec: the `InfrastructureTemplate.spec` shape.

    infrastructure_template_spec?({}) #=> false
"""
record infrastructure_template_spec(
  approved_plan_hash,
  auto_approve,
  clean_proof_applies,
  compliance_profiles: List(Str),
  conflict_policy,
  default_decision,
  destroy_authorization,
  destroy_protection,
  destroy_protection_policy_consent,
  dialect,
  executor,
  import_hints: Map,
  import_policy,
  lifecycle,
  output_bindings: List(output_binding),
  output_publication,
  pangea_namespace: Str,
  plan_posture,
  policies: List(infrastructure_template_spec_policy),
  provider_credentials,
  reactive_policy,
  refresh_interval,
  retry_policy,
  secret_files: List(secret_file),
  secret_variables: List(secret_variable),
  settling_policy,
  source: infrastructure_template_spec_source,
  suspend,
  template_name,
  variable_refs: Map,
  variables
)

@doc """
infrastructure_template: the pangea.pleme.io/v1alpha1 InfrastructureTemplate kind. Auto-generated derived type for InfrastructureTemplateSpec via `CustomResource`

    infrastructure_template?({}) #=> false
"""
record infrastructure_template(
  metadata,
  spec: infrastructure_template_spec,
  status
)

@doc """
recent_event: the `InfrastructureTemplate.status.recentEvents[]` shape.

    recent_event?({}) #=> false
"""
record recent_event(at: Str, count, message: Str, reason: Str, type: Str)

@doc """
status_condition: the `InfrastructureTemplate.status.conditions[]` shape. Kubernetes-style condition.

    status_condition?({}) #=> false
"""
record status_condition(
  last_transition_time: Str,
  message: Str,
  observed_generation,
  reason: Str,
  status: Str,
  type: Str
)

@doc """
infrastructure_template_status: the `InfrastructureTemplate.status` shape. Status of an InfrastructureTemplate.

    infrastructure_template_status?(infrastructure_template_status(**unset.infrastructure_template_status)) #=> true
"""
record infrastructure_template_status(
  acknowledged_generation,
  apply_cursor_advanced_at,
  apply_cursor_count,
  approved_plan_hash,
  auto_suspended,
  backend,
  compiled_at,
  compiled_revision,
  compliance,
  conditions: List(status_condition),
  consecutive_compile_failures,
  consecutive_drift_cycles,
  cycle_count,
  drift_details: List(drift_detail),
  drift_fingerprint,
  drift_total,
  executor,
  failure_count,
  generation_lag_since,
  last_applied_at,
  last_applied_revision,
  last_cycle,
  last_drift_check_at,
  last_error,
  last_escalated_at,
  last_escalation_reason,
  last_freshness_check_at,
  last_planned_at,
  last_reconcile_request_handled,
  leaf,
  observed_generation,
  observed_head_revision,
  observed_spec_digest,
  outputs,
  pass,
  pending_creates,
  pending_plan_hash,
  phase,
  phase_entered_at,
  plan_summary,
  policy_evaluation,
  preflight,
  progress,
  proof,
  rate_limited_until,
  reactions,
  recent_events: List(recent_event),
  resources,
  state_key,
  stuck_resources: List(Str),
  verified_blocked_since
)

@doc """
kubernetes: the `InfrastructureTemplate.spec.providerCredentials.kubernetes` shape. Kubernetes API credentials for the `kubernetes` provider (magma executor). Exactly one source: `secretRef`, a Secret holding `host`, `cluster_ca_certificate` (PEM or base64 of PEM) and `token`; or `eks`, where the operator reads the endpoint and CA with eks:DescribeCluster and mints a presigned STS token (`k8s-aws-v1.`) on every run, with no exec credential plugin.

    kubernetes?(kubernetes(**unset.kubernetes)) #=> true
"""
record kubernetes(eks, secret_ref)

@doc """
last: the `InfrastructureTemplate.status.reactions.last` shape.

    last?({}) #=> false
"""
record last(age_seconds, at: Str, notified, trigger: Str)

@doc """
outcome: the `InfrastructureTemplate.status.lastCycle.outcomes[]` shape. Per-resource cycle outcome. The typed answer to "what happened to THIS resource this cycle?".

    outcome?({}) #=> false
"""
record outcome(action, address: Str, message, outcome: Str)

@doc """
last_cycle: the `InfrastructureTemplate.status.lastCycle` shape. Receipt for the most recent reconcile cycle: per-resource outcomes (Matched / Updated / Created / Destroyed / Imported / Drifted / Failed) plus aggregate counts. The shape the user reads to answer "what did the operator just do, and to what?"

    last_cycle?({}) #=> false
"""
record last_cycle(
  action_distribution,
  applied_count,
  bundle_ref,
  completed_at: Str,
  cycle: Int,
  executor,
  lifecycle_phase,
  outcomes: List(outcome),
  plan_summary,
  severity_rollup,
  source_revision,
  started_at: Str,
  summary
)

@doc """
regression: the `InfrastructureTemplate.status.leaf.regressions[]` shape.

    regression?({}) #=> false
"""
record regression(floor: Int, metric: Str, now: Int, tolerance_percent)

@doc """
leaf: the `InfrastructureTemplate.status.leaf` shape. Leaf-by-default receipt: the leaf key-set count, whether the template is fat, the planning-phase p95, and the ratchet floor those two numbers may only fall from. `regressions` names every number that rose past it.

    leaf?({}) #=> false
"""
record leaf(
  cycle_p95_ms,
  fat: Bool,
  floor,
  inputs_digest,
  leaf_keys: Int,
  peak_rss_bytes,
  refusal,
  regressions: List(regression),
  skip_reason
)

@doc """
rate_limited: the `WorkspaceCatalog.status.leaves.rateLimited[]` shape.

    rate_limited?({}) #=> false
"""
record rate_limited(leaf: Str, until: Str)

@doc """
stalled: the `WorkspaceCatalog.status.leaves.stalled[]` shape.

    stalled?({}) #=> false
"""
record stalled(leaf: Str, since, state: Str)

@doc """
leaves: the `WorkspaceCatalog.status.leaves` shape. Rollup of the declared leaves this catalog owns: verdict `Converged | Progressing | Partial`, counts per state, and the failed, stalled, rate-limited and blocked leaves by name.

    leaves?({}) #=> false
"""
record leaves(
  blocked: List(blocked),
  counts: counts,
  failed: List(failed),
  rate_limited: List(rate_limited),
  stalled: List(stalled),
  total: Int,
  truncated,
  verdict: Str
)

@doc """
pangea_namespace_spec: the `PangeaNamespace.spec` shape. PangeaNamespace is a cluster-scoped resource that configures a Pangea namespace with backend and default settings.

    pangea_namespace_spec?({}) #=> false
"""
record pangea_namespace_spec(
  backend: backend,
  default_compliance_profiles: List(Str),
  default_providers,
  default_tags: Map,
  default_variables,
  description,
  suspend
)

@doc """
pangea_namespace: the pangea.pleme.io/v1alpha1 PangeaNamespace kind. Auto-generated derived type for PangeaNamespaceSpec via `CustomResource`

    pangea_namespace?({}) #=> false
"""
record pangea_namespace(metadata, spec: pangea_namespace_spec, status)

@doc """
pangea_namespace_status: the `PangeaNamespace.status` shape. Status of a PangeaNamespace.

    pangea_namespace_status?(pangea_namespace_status(**unset.pangea_namespace_status)) #=> true
"""
record pangea_namespace_status(
  backend_ready,
  error,
  last_verified_at,
  resource_stats,
  schema_name,
  template_count
)

@doc """
pass: the `InfrastructureTemplate.status.pass` shape.

    pass?({}) #=> false
"""
record pass(
  generation: Int,
  heartbeat_at,
  incarnation,
  kind: Str,
  queued_generation,
  queued_since,
  reason,
  since,
  stall
)

@doc """
pending_creates: the `InfrastructureTemplate.status.pendingCreates` shape.

    pending_creates?({}) #=> false
"""
record pending_creates(
  count: Int,
  names: List(Str),
  since: Str,
  sources: List(Str)
)

@doc """
pg: the `PangeaNamespace.spec.backend.pg` shape. PostgreSQL backend configuration.

    pg?({}) #=> false
"""
record pg(
  database: Str,
  host: Str,
  pool,
  port,
  schema_prefix,
  secret_ref,
  ssl_mode,
  user
)

@doc """
pg_secret_ref: the `PangeaNamespace.spec.backend.pg.secretRef` shape. Reference to a Secret containing credentials.

    pg_secret_ref?({}) #=> false
"""
record pg_secret_ref(
  ca_cert_key,
  name: Str,
  namespace,
  password_key,
  username_key
)

@doc """
phase_timeout: the `ArchitectureGem.spec.policy.reactive.phaseTimeout` shape. What to do when stuck in a non-terminal phase too long.

    phase_timeout?(phase_timeout(**unset.phase_timeout)) #=> true
"""
record phase_timeout(applying, compiling, on_timeout, planning, routing)

@doc """
policy_evaluation: the `InfrastructureTemplate.status.policyEvaluation` shape. Aggregate result of evaluating `spec.policies` against the last plan's drift details. Drives the plan→apply gate. Absent when the template uses legacy `autoApprove`-only mode (no `policies` and no `defaultDecision`).

    policy_evaluation?({}) #=> false
"""
record policy_evaluation(
  aggregate: Str,
  auto_apply_count,
  evaluated_count,
  refuse_count,
  refused_addresses: List(Str),
  require_approval_count
)

@doc """
pool: the `PangeaNamespace.spec.backend.pg.pool` shape. Connection pool settings.

    pool?(pool(**unset.pool)) #=> true
"""
record pool(
  acquire_timeout_secs,
  idle_timeout_secs,
  max_connections,
  min_connections
)

@doc """
preflight: the `InfrastructureTemplate.status.preflight` shape.

    preflight?({}) #=> false
"""
record preflight(at: Str, checks: List(check), passed: Bool)

@doc """
progress: the `InfrastructureTemplate.status.progress` shape.

    progress?({}) #=> false
"""
record progress(
  credential_expires_at,
  finished_at,
  in_flight,
  last_progress_at: Str,
  phase: Str,
  phase_started_at: Str,
  pod,
  resources_done,
  resources_total,
  resumed,
  step,
  step_started_at
)

@doc """
proof: the `InfrastructureTemplate.status.proof` shape. The last proof plan (spec.planPosture: proof): counts from the post-import, post-refresh magma plan, its approval hash and when it was computed.

    proof?({}) #=> false
"""
record proof(
  add: Int,
  change: Int,
  destroy: Int,
  imported: Int,
  not_imported: Int,
  not_imported_addresses: List(Str),
  plan_hash: Str,
  proved_at: Str
)

@doc """
provider_credentials: the `InfrastructureTemplate.spec.providerCredentials` shape. Provider credentials configuration.

    provider_credentials?(provider_credentials(**unset.provider_credentials)) #=> true
"""
record provider_credentials(
  akeyless,
  aws,
  cloudflare,
  datadog,
  discord,
  github,
  google,
  kubernetes,
  one_password,
  porkbun,
  purelymail,
  tailscale
)

@doc """
reactions: the `InfrastructureTemplate.status.reactions` shape.

    reactions?(reactions(**unset.reactions)) #=> true
"""
record reactions(active_since: Map, counts: Map, last)

@doc """
reactive: the `ArchitectureGem.spec.policy.reactive` shape. Reactive policy — declarative responses to "things didn't go to a good state". Cascade root for downstream workspaces + templates. See `ReactivePolicy` for the shape.

    reactive?(reactive(**unset.reactive)) #=> true
"""
record reactive(failure_escalation, phase_timeout, verified_blocked)

@doc """
refusal: the `InfrastructureTemplate.status.leaf.refusal` shape.

    refusal?({}) #=> false
"""
record refusal(inputs: Str, reason: Str)

@doc """
resource_stats: the `PangeaNamespace.status.resourceStats` shape. Resource statistics.

    resource_stats?({}) #=> false
"""
record resource_stats(
  drifted_templates: Int,
  failed_templates: Int,
  ready_templates: Int,
  total_resources: Int
)

@doc """
resources: the `InfrastructureTemplate.status.resources` shape. Summary of managed resources.

    resources?(resources(**unset.resources)) #=> true
"""
record resources(added, changed, destroyed, total)

@doc """
resumed: the `InfrastructureTemplate.status.progress.resumed` shape.

    resumed?({}) #=> false
"""
record resumed(at: Str, phase: Str, previous_phase_started_at, previous_pod)

@doc """
retry_policy: the `InfrastructureTemplate.spec.retryPolicy` shape. Retry policy for failed operations.

    retry_policy?(retry_policy(**unset.retry_policy)) #=> true
"""
record retry_policy(backoff_seconds, max_retries)

@doc """
roles_anywhere: the `InfrastructureTemplate.spec.providerCredentials.aws.rolesAnywhere` shape. IAM Roles Anywhere session source. Mutually exclusive with `secretRef`.

    roles_anywhere?({}) #=> false
"""
record roles_anywhere(
  cert_secret_ref: secret_ref,
  profile_arn: Str,
  role_arn: Str,
  session_duration_seconds,
  trust_anchor_arn: Str
)

@doc """
routing: the `ArchitectureGem.spec.policy.reactive.failureEscalation.routing` shape. Approval routing for `requireApproval` reactions.

    routing?(routing(**unset.routing)) #=> true
"""
record routing(github_issue_template, ntfy_topic, slack_channel)

@doc """
s3: the `PangeaNamespace.spec.backend.s3` shape. S3 backend configuration (legacy, for migration).

    s3?({}) #=> false
"""
record s3(bucket: Str, dynamodb_table, key_prefix, region: Str, secret_ref)

@doc """
settling_policy: the `ArchitectureGem.spec.policy.settlingPolicy` shape. Settling policy — what to do if the gem keeps drifting.

    settling_policy?(settling_policy(**unset.settling_policy)) #=> true
"""
record settling_policy(max_consecutive_drift_cycles, on_exhaustion)

@doc """
severity_rollup: the `InfrastructureTemplate.status.lastCycle.severityRollup` shape. Severity rollup across this cycle's resource changes — `{cosmetic, functional, breaking}`. The user-facing answer to "how scary is this plan?". Magma populates from its native drift-classifier severities; tofu populates from the pure `action_to_severity` mapping (Cosmetic for no-op, Functional for create/update, Breaking for delete/replace). The sum equals the total change count.

    severity_rollup?(severity_rollup(**unset.severity_rollup)) #=> true
"""
record severity_rollup(breaking, cosmetic, functional)

@doc """
spec_settling_policy: the `InfrastructureTemplate.spec.settlingPolicy` shape. Bounds on how long the operator may keep cycling through drift→apply→drift loops before declaring the template stuck. State settling is the operator's primary success metric — when it can't reach a settled state after the configured number of cycles, this is escalated loudly via a `Settled=False` condition + Warning event.

    spec_settling_policy?(spec_settling_policy(**unset.spec_settling_policy)) #=> true
"""
record spec_settling_policy(max_consecutive_drift_cycles, on_exhaustion)

@doc """
summary: the `InfrastructureTemplate.status.lastCycle.summary` shape. Aggregate outcome counts for the cycle. `matched` = total managed resources minus everything that planned a change. Other counts are per-Outcome variant.

    summary?(summary(**unset.summary)) #=> true
"""
record summary(
  created,
  destroyed,
  drifted_uncorrected,
  failed,
  imported,
  matched,
  updated
)

@doc """
variable_ref: the `InfrastructureTemplate.spec.variableRefs{}` shape. Cross-template variable reference. Fetches an output from another template.

    variable_ref?({}) #=> false
"""
record variable_ref(mock_output, output_key: Str, template_ref: secret_ref)

@doc """
verified_blocked: the `ArchitectureGem.spec.policy.reactive.verifiedBlocked` shape. What to do when `Verified=False` persists past timeout.

    verified_blocked?(verified_blocked(**unset.verified_blocked)) #=> true
"""
record verified_blocked(on_blocked, routing, timeout)

@doc """
workspace_catalog_spec_source: the `WorkspaceCatalog.spec.source` shape. Where the workspace lives.

    workspace_catalog_spec_source?(workspace_catalog_spec_source(**unset.workspace_catalog_spec_source)) #=> true
"""
record workspace_catalog_spec_source(git_repository, path)

@doc """
workspace_catalog_spec: the `WorkspaceCatalog.spec` shape.

    workspace_catalog_spec?({}) #=> false
"""
record workspace_catalog_spec(
  max_concurrent_leaves,
  policy,
  required_gems: List(Str),
  source: workspace_catalog_spec_source,
  suspend,
  variables
)

@doc """
workspace_catalog: the pangea.pleme.io/v1alpha1 WorkspaceCatalog kind. Auto-generated derived type for WorkspaceCatalogSpec via `CustomResource`

    workspace_catalog?({}) #=> false
"""
record workspace_catalog(metadata, spec: workspace_catalog_spec, status)

@doc """
workspace_catalog_spec_policy: the `WorkspaceCatalog.spec.policy` shape. Workspace-level policy — applied to every template in the workspace unless overridden at template or resource level (cascade with safety precedence).

    workspace_catalog_spec_policy?(workspace_catalog_spec_policy(**unset.workspace_catalog_spec_policy)) #=> true
"""
record workspace_catalog_spec_policy(
  approval_routing,
  drift_reaction,
  reactive,
  reconcile_interval,
  settling_policy
)

@doc """
workspace_catalog_status: the `WorkspaceCatalog.status` shape.

    workspace_catalog_status?(workspace_catalog_status(**unset.workspace_catalog_status)) #=> true
"""
record workspace_catalog_status(
  conditions: List(condition),
  last_reconcile_time,
  leaves,
  recent_events: List(recent_event),
  template_count,
  verified
)

@doc """
catalog: each kind's apiVersion, kind, plural and scope, keyed by its record.

    catalog.architecture_gem.api_version #=> "pangea.pleme.io/v1alpha1"
    catalog.architecture_gem.scope #=> :cluster
"""
def catalog()
  {
    architecture_gem: {
      api_version: "pangea.pleme.io/v1alpha1",
      kind: "ArchitectureGem",
      plural: "architecturegems",
      scope: :cluster
    },
    infrastructure_template: {
      api_version: "pangea.pleme.io/v1alpha1",
      kind: "InfrastructureTemplate",
      plural: "infrastructuretemplates",
      scope: :namespaced
    },
    pangea_namespace: {
      api_version: "pangea.pleme.io/v1alpha1",
      kind: "PangeaNamespace",
      plural: "pangeanamespaces",
      scope: :cluster
    },
    workspace_catalog: {
      api_version: "pangea.pleme.io/v1alpha1",
      kind: "WorkspaceCatalog",
      plural: "workspacecatalogs",
      scope: :cluster
    }
  }
end

@doc """
unset: each record's optional fields at their empty value, keyed by the record: an empty list, an empty map, or nil.

    unset.architecture_gem_spec.dependencies #=> []
    unset.action_distribution.create #=> nil
"""
def unset()
  {
    action_distribution: {
      create: nil,
      delete: nil,
      no_op: nil,
      other: nil,
      replace: nil,
      update: nil
    },
    secret_ref: {namespace: nil},
    akeyless: {},
    architecture_gem_spec_source: {git_repository: nil, kind: nil},
    dependency_git_repository: {ref: nil, secret_ref: nil},
    dependency: {kind: nil},
    fixture: {description: nil},
    architecture_gem_spec: {
      dependencies: [],
      fixtures: [],
      policy: nil,
      refresh_interval: nil,
      suspend: nil
    },
    architecture_gem: {metadata: nil, status: nil},
    architecture_gem_spec_policy: {
      approval_routing: nil,
      destroy_protection: nil,
      drift_reaction: nil,
      reactive: nil,
      settling_policy: nil
    },
    condition: {},
    fixture_result: {error: nil, input_hash: nil},
    architecture_gem_status: {
      conditions: [],
      fixture_results: [],
      last_reconcile_time: nil,
      loaded_class_count: nil,
      loaded_classes: [],
      missing_classes: [],
      observed_version: nil,
      phase: nil,
      smoke_status: nil
    },
    aws: {region: nil, role_arn: nil, roles_anywhere: nil, secret_ref: nil},
    backend: {pg: nil, s3: nil},
    blocked: {},
    bundle_ref: {},
    check: {message: nil, reason: nil},
    profile: {failed_control_ids: []},
    compliance: {profiles: []},
    config_map_ref: {namespace: nil},
    rule: {kinds: [], resource_types: []},
    conflict_policy: {
      default_resolution: nil,
      enabled: nil,
      max_rounds: nil,
      rules: []
    },
    counts: {},
    default_providers: {
      aws_region: nil,
      aws_secret_ref: nil,
      cloudflare_secret_ref: nil
    },
    destroy_authorization: {},
    drift_detail: {attributes: [], matched_policy: nil, policy_decision: nil},
    eks: {aws_secret_ref: nil},
    failed: {since: nil},
    failure_escalation: {
      max_consecutive_failures: nil,
      on_exhaustion: nil,
      routing: nil
    },
    floor: {cycle_p95_ms: nil},
    git_repository: {ref: nil, secret_ref: nil},
    git_repository_secret_ref: {namespace: nil},
    import_policy: {
      adopt_on_already_exists: nil,
      auto_on_conflict: nil,
      natural_ids: {}
    },
    in_flight: {rpc: nil},
    match: {
      actions: [],
      address_patterns: [],
      attributes: [],
      resource_types: [],
      risk_levels: []
    },
    infrastructure_template_spec_policy: {},
    infrastructure_template_spec_source: {
      config_map_ref: nil,
      git_repository: nil,
      inline: nil
    },
    output_binding_secret_ref: {sensitive: nil},
    output_binding: {},
    secret_file: {},
    secret_key_ref: {},
    value_from: {},
    secret_variable: {},
    infrastructure_template_spec: {
      approved_plan_hash: nil,
      auto_approve: nil,
      clean_proof_applies: nil,
      compliance_profiles: [],
      conflict_policy: nil,
      default_decision: nil,
      destroy_authorization: nil,
      destroy_protection: nil,
      destroy_protection_policy_consent: nil,
      dialect: nil,
      executor: nil,
      import_hints: {},
      import_policy: nil,
      lifecycle: nil,
      output_bindings: [],
      output_publication: nil,
      plan_posture: nil,
      policies: [],
      provider_credentials: nil,
      reactive_policy: nil,
      refresh_interval: nil,
      retry_policy: nil,
      secret_files: [],
      secret_variables: [],
      settling_policy: nil,
      suspend: nil,
      template_name: nil,
      variable_refs: {},
      variables: nil
    },
    infrastructure_template: {metadata: nil, status: nil},
    recent_event: {count: nil},
    status_condition: {observed_generation: nil},
    infrastructure_template_status: {
      acknowledged_generation: nil,
      apply_cursor_advanced_at: nil,
      apply_cursor_count: nil,
      approved_plan_hash: nil,
      auto_suspended: nil,
      backend: nil,
      compiled_at: nil,
      compiled_revision: nil,
      compliance: nil,
      conditions: [],
      consecutive_compile_failures: nil,
      consecutive_drift_cycles: nil,
      cycle_count: nil,
      drift_details: [],
      drift_fingerprint: nil,
      drift_total: nil,
      executor: nil,
      failure_count: nil,
      generation_lag_since: nil,
      last_applied_at: nil,
      last_applied_revision: nil,
      last_cycle: nil,
      last_drift_check_at: nil,
      last_error: nil,
      last_escalated_at: nil,
      last_escalation_reason: nil,
      last_freshness_check_at: nil,
      last_planned_at: nil,
      last_reconcile_request_handled: nil,
      leaf: nil,
      observed_generation: nil,
      observed_head_revision: nil,
      observed_spec_digest: nil,
      outputs: nil,
      pass: nil,
      pending_creates: nil,
      pending_plan_hash: nil,
      phase: nil,
      phase_entered_at: nil,
      plan_summary: nil,
      policy_evaluation: nil,
      preflight: nil,
      progress: nil,
      proof: nil,
      rate_limited_until: nil,
      reactions: nil,
      recent_events: [],
      resources: nil,
      state_key: nil,
      stuck_resources: [],
      verified_blocked_since: nil
    },
    kubernetes: {eks: nil, secret_ref: nil},
    last: {age_seconds: nil, notified: nil},
    outcome: {action: nil, message: nil},
    last_cycle: {
      action_distribution: nil,
      applied_count: nil,
      bundle_ref: nil,
      executor: nil,
      lifecycle_phase: nil,
      outcomes: [],
      plan_summary: nil,
      severity_rollup: nil,
      source_revision: nil,
      summary: nil
    },
    regression: {tolerance_percent: nil},
    leaf: {
      cycle_p95_ms: nil,
      floor: nil,
      inputs_digest: nil,
      peak_rss_bytes: nil,
      refusal: nil,
      regressions: [],
      skip_reason: nil
    },
    rate_limited: {},
    stalled: {since: nil},
    leaves: {
      blocked: [],
      failed: [],
      rate_limited: [],
      stalled: [],
      truncated: nil
    },
    pangea_namespace_spec: {
      default_compliance_profiles: [],
      default_providers: nil,
      default_tags: {},
      default_variables: nil,
      description: nil,
      suspend: nil
    },
    pangea_namespace: {metadata: nil, status: nil},
    pangea_namespace_status: {
      backend_ready: nil,
      error: nil,
      last_verified_at: nil,
      resource_stats: nil,
      schema_name: nil,
      template_count: nil
    },
    pass: {
      heartbeat_at: nil,
      incarnation: nil,
      queued_generation: nil,
      queued_since: nil,
      reason: nil,
      since: nil,
      stall: nil
    },
    pending_creates: {names: [], sources: []},
    pg: {
      pool: nil,
      port: nil,
      schema_prefix: nil,
      secret_ref: nil,
      ssl_mode: nil,
      user: nil
    },
    pg_secret_ref: {
      ca_cert_key: nil,
      namespace: nil,
      password_key: nil,
      username_key: nil
    },
    phase_timeout: {
      applying: nil,
      compiling: nil,
      on_timeout: nil,
      planning: nil,
      routing: nil
    },
    policy_evaluation: {
      auto_apply_count: nil,
      evaluated_count: nil,
      refuse_count: nil,
      refused_addresses: [],
      require_approval_count: nil
    },
    pool: {
      acquire_timeout_secs: nil,
      idle_timeout_secs: nil,
      max_connections: nil,
      min_connections: nil
    },
    preflight: {checks: []},
    progress: {
      credential_expires_at: nil,
      finished_at: nil,
      in_flight: nil,
      pod: nil,
      resources_done: nil,
      resources_total: nil,
      resumed: nil,
      step: nil,
      step_started_at: nil
    },
    proof: {not_imported_addresses: []},
    provider_credentials: {
      akeyless: nil,
      aws: nil,
      cloudflare: nil,
      datadog: nil,
      discord: nil,
      github: nil,
      google: nil,
      kubernetes: nil,
      one_password: nil,
      porkbun: nil,
      purelymail: nil,
      tailscale: nil
    },
    reactions: {active_since: {}, counts: {}, last: nil},
    reactive: {
      failure_escalation: nil,
      phase_timeout: nil,
      verified_blocked: nil
    },
    refusal: {},
    resource_stats: {},
    resources: {added: nil, changed: nil, destroyed: nil, total: nil},
    resumed: {previous_phase_started_at: nil, previous_pod: nil},
    retry_policy: {backoff_seconds: nil, max_retries: nil},
    roles_anywhere: {session_duration_seconds: nil},
    routing: {github_issue_template: nil, ntfy_topic: nil, slack_channel: nil},
    s3: {dynamodb_table: nil, key_prefix: nil, secret_ref: nil},
    settling_policy: {max_consecutive_drift_cycles: nil, on_exhaustion: nil},
    severity_rollup: {breaking: nil, cosmetic: nil, functional: nil},
    spec_settling_policy: {
      max_consecutive_drift_cycles: nil,
      on_exhaustion: nil
    },
    summary: {
      created: nil,
      destroyed: nil,
      drifted_uncorrected: nil,
      failed: nil,
      imported: nil,
      matched: nil,
      updated: nil
    },
    variable_ref: {mock_output: nil},
    verified_blocked: {on_blocked: nil, routing: nil, timeout: nil},
    workspace_catalog_spec_source: {git_repository: nil, path: nil},
    workspace_catalog_spec: {
      max_concurrent_leaves: nil,
      policy: nil,
      required_gems: [],
      suspend: nil,
      variables: nil
    },
    workspace_catalog: {metadata: nil, status: nil},
    workspace_catalog_spec_policy: {
      approval_routing: nil,
      drift_reaction: nil,
      reactive: nil,
      reconcile_interval: nil,
      settling_policy: nil
    },
    workspace_catalog_status: {
      conditions: [],
      last_reconcile_time: nil,
      leaves: nil,
      recent_events: [],
      template_count: nil,
      verified: nil
    }
  }
end

@doc """
wire_names: the wire spelling of every field whose blue name differs from it.

    wire_names.acknowledged_generation #=> "acknowledgedGeneration"
    wire_names.acquire_timeout_secs #=> "acquireTimeoutSecs"
"""
def wire_names()
  {
    acknowledged_generation: "acknowledgedGeneration",
    acquire_timeout_secs: "acquireTimeoutSecs",
    action_distribution: "actionDistribution",
    active_since: "activeSince",
    address_patterns: "addressPatterns",
    adopt_on_already_exists: "adoptOnAlreadyExists",
    age_seconds: "ageSeconds",
    applied_count: "appliedCount",
    apply_cursor_advanced_at: "applyCursorAdvancedAt",
    apply_cursor_count: "applyCursorCount",
    approval_routing: "approvalRouting",
    approved_plan_hash: "approvedPlanHash",
    authorized_by: "authorizedBy",
    auto_apply_count: "autoApplyCount",
    auto_approve: "autoApprove",
    auto_on_conflict: "autoOnConflict",
    auto_suspended: "autoSuspended",
    aws_region: "awsRegion",
    aws_secret_ref: "awsSecretRef",
    backend_ready: "backendReady",
    backoff_seconds: "backoffSeconds",
    bundle_id: "bundleId",
    bundle_ref: "bundleRef",
    ca_cert_key: "caCertKey",
    cert_secret_ref: "certSecretRef",
    class_name: "className",
    clean_proof_applies: "cleanProofApplies",
    cloudflare_secret_ref: "cloudflareSecretRef",
    cluster_name: "clusterName",
    compiled_at: "compiledAt",
    compiled_revision: "compiledRevision",
    completed_at: "completedAt",
    compliance_profiles: "complianceProfiles",
    config_map_ref: "configMapRef",
    conflict_policy: "conflictPolicy",
    consecutive_compile_failures: "consecutiveCompileFailures",
    consecutive_drift_cycles: "consecutiveDriftCycles",
    credential_expires_at: "credentialExpiresAt",
    cycle_count: "cycleCount",
    cycle_p95_ms: "cycleP95Ms",
    default_compliance_profiles: "defaultComplianceProfiles",
    default_decision: "defaultDecision",
    default_providers: "defaultProviders",
    default_resolution: "defaultResolution",
    default_tags: "defaultTags",
    default_variables: "defaultVariables",
    destroy_authorization: "destroyAuthorization",
    destroy_protection: "destroyProtection",
    destroy_protection_policy_consent: "destroyProtectionPolicyConsent",
    drift_details: "driftDetails",
    drift_fingerprint: "driftFingerprint",
    drift_reaction: "driftReaction",
    drift_total: "driftTotal",
    drifted_templates: "driftedTemplates",
    drifted_uncorrected: "driftedUncorrected",
    dynamodb_table: "dynamodbTable",
    evaluated_count: "evaluatedCount",
    expected_classes: "expectedClasses",
    expires_at: "expiresAt",
    failed_control_ids: "failedControlIds",
    failed_controls: "failedControls",
    failed_templates: "failedTemplates",
    failure_count: "failureCount",
    failure_escalation: "failureEscalation",
    finished_at: "finishedAt",
    fixture_path: "fixturePath",
    fixture_results: "fixtureResults",
    gem_name: "gemName",
    generation_lag_since: "generationLagSince",
    git_repository: "gitRepository",
    github_issue_template: "githubIssueTemplate",
    heartbeat_at: "heartbeatAt",
    idle_timeout_secs: "idleTimeoutSecs",
    import_hints: "importHints",
    import_policy: "importPolicy",
    in_flight: "inFlight",
    input_hash: "inputHash",
    inputs_digest: "inputsDigest",
    key_prefix: "keyPrefix",
    last_applied_at: "lastAppliedAt",
    last_applied_revision: "lastAppliedRevision",
    last_check_at: "lastCheckAt",
    last_cycle: "lastCycle",
    last_drift_check_at: "lastDriftCheckAt",
    last_error: "lastError",
    last_escalated_at: "lastEscalatedAt",
    last_escalation_reason: "lastEscalationReason",
    last_freshness_check_at: "lastFreshnessCheckAt",
    last_planned_at: "lastPlannedAt",
    last_progress_at: "lastProgressAt",
    last_reconcile_request_handled: "lastReconcileRequestHandled",
    last_reconcile_time: "lastReconcileTime",
    last_run: "lastRun",
    last_transition_time: "lastTransitionTime",
    last_verified_at: "lastVerifiedAt",
    leaf_keys: "leafKeys",
    lifecycle_phase: "lifecyclePhase",
    loaded_class_count: "loadedClassCount",
    loaded_classes: "loadedClasses",
    matched_policy: "matchedPolicy",
    max_concurrent_leaves: "maxConcurrentLeaves",
    max_connections: "maxConnections",
    max_consecutive_drift_cycles: "maxConsecutiveDriftCycles",
    max_consecutive_failures: "maxConsecutiveFailures",
    max_retries: "maxRetries",
    max_rounds: "maxRounds",
    min_connections: "minConnections",
    missing_classes: "missingClasses",
    mock_output: "mockOutput",
    natural_ids: "naturalIds",
    no_op: "noOp",
    not_imported: "notImported",
    not_imported_addresses: "notImportedAddresses",
    ntfy_topic: "ntfyTopic",
    observed_generation: "observedGeneration",
    observed_head_revision: "observedHeadRevision",
    observed_spec_digest: "observedSpecDigest",
    observed_version: "observedVersion",
    on_blocked: "onBlocked",
    on_exhaustion: "onExhaustion",
    on_timeout: "onTimeout",
    one_password: "onePassword",
    output_bindings: "outputBindings",
    output_key: "outputKey",
    output_publication: "outputPublication",
    pangea_namespace: "pangeaNamespace",
    passed_controls: "passedControls",
    password_key: "passwordKey",
    peak_rss_bytes: "peakRssBytes",
    pending_creates: "pendingCreates",
    pending_plan_hash: "pendingPlanHash",
    phase_entered_at: "phaseEnteredAt",
    phase_started_at: "phaseStartedAt",
    phase_timeout: "phaseTimeout",
    plan_hash: "planHash",
    plan_posture: "planPosture",
    plan_summary: "planSummary",
    policy_decision: "policyDecision",
    policy_evaluation: "policyEvaluation",
    previous_phase_started_at: "previousPhaseStartedAt",
    previous_pod: "previousPod",
    profile_arn: "profileArn",
    proved_at: "provedAt",
    provider_credentials: "providerCredentials",
    queued_generation: "queuedGeneration",
    queued_since: "queuedSince",
    rate_limited: "rateLimited",
    rate_limited_until: "rateLimitedUntil",
    reactive_policy: "reactivePolicy",
    ready_templates: "readyTemplates",
    recent_events: "recentEvents",
    reconcile_interval: "reconcileInterval",
    refresh_interval: "refreshInterval",
    refuse_count: "refuseCount",
    refused_addresses: "refusedAddresses",
    require_approval_count: "requireApprovalCount",
    required_gems: "requiredGems",
    resource_stats: "resourceStats",
    resource_types: "resourceTypes",
    resources_done: "resourcesDone",
    resources_total: "resourcesTotal",
    retry_policy: "retryPolicy",
    risk_levels: "riskLevels",
    role_arn: "roleArn",
    roles_anywhere: "rolesAnywhere",
    schema_name: "schemaName",
    schema_prefix: "schemaPrefix",
    secret_files: "secretFiles",
    secret_key_ref: "secretKeyRef",
    secret_ref: "secretRef",
    secret_variables: "secretVariables",
    session_duration_seconds: "sessionDurationSeconds",
    settling_policy: "settlingPolicy",
    severity_rollup: "severityRollup",
    size_bytes: "sizeBytes",
    skip_reason: "skipReason",
    skipped_controls: "skippedControls",
    slack_channel: "slackChannel",
    smoke_status: "smokeStatus",
    source_revision: "sourceRevision",
    ssl_mode: "sslMode",
    started_at: "startedAt",
    state_key: "stateKey",
    step_started_at: "stepStartedAt",
    stuck_resources: "stuckResources",
    template_count: "templateCount",
    template_name: "templateName",
    template_ref: "templateRef",
    tolerance_percent: "tolerancePercent",
    total_resources: "totalResources",
    trust_anchor_arn: "trustAnchorArn",
    username_key: "usernameKey",
    value_from: "valueFrom",
    variable_refs: "variableRefs",
    verified_blocked: "verifiedBlocked",
    verified_blocked_since: "verifiedBlockedSince"
  }
end

test "action_distribution builds from unset"
  assert action_distribution?(action_distribution(**unset.action_distribution))
end

test "secret_ref builds from unset and its required fields"
  assert secret_ref?(secret_ref(**unset.secret_ref, name: "x"))
end

test "akeyless is not an empty map"
  assert not akeyless?({})
end

test "architecture_gem_spec_source builds from unset"
  assert architecture_gem_spec_source?(
    architecture_gem_spec_source(**unset.architecture_gem_spec_source)
  )
end

test "dependency_git_repository builds from unset and its required fields"
  assert dependency_git_repository?(
    dependency_git_repository(
      **unset.dependency_git_repository,
      path: "x",
      url: "x"
    )
  )
end

test "dependency is not an empty map"
  assert not dependency?({})
end

test "fixture builds from unset and its required fields"
  assert fixture?(fixture(**unset.fixture, class_name: "x", fixture_path: "x"))
end

test "architecture_gem_spec is not an empty map"
  assert not architecture_gem_spec?({})
end

test "architecture_gem is not an empty map"
  assert not architecture_gem?({})
end

test "architecture_gem_spec_policy builds from unset"
  assert architecture_gem_spec_policy?(
    architecture_gem_spec_policy(**unset.architecture_gem_spec_policy)
  )
end

test "condition builds from unset and its required fields"
  assert condition?(
    condition(
      **unset.condition,
      last_transition_time: "x",
      message: "x",
      reason: "x",
      status: "x",
      type: "x"
    )
  )
end

test "fixture_result builds from unset and its required fields"
  assert fixture_result?(
    fixture_result(
      **unset.fixture_result,
      class_name: "x",
      last_run: "x",
      passed: true
    )
  )
end

test "architecture_gem_status builds from unset"
  assert architecture_gem_status?(
    architecture_gem_status(**unset.architecture_gem_status)
  )
end

test "aws builds from unset"
  assert aws?(aws(**unset.aws))
end

test "backend builds from unset and its required fields"
  assert backend?(backend(**unset.backend, type: "x"))
end

test "blocked builds from unset and its required fields"
  assert blocked?(blocked(**unset.blocked, by: [], leaf: "x"))
end

test "bundle_ref builds from unset and its required fields"
  assert bundle_ref?(
    bundle_ref(**unset.bundle_ref, bundle_id: "x", kind: "x", size_bytes: 1)
  )
end

test "check builds from unset and its required fields"
  assert check?(check(**unset.check, check: "x", outcome: "x"))
end

test "profile builds from unset and its required fields"
  assert profile?(
    profile(**unset.profile, profile: "x", score: 1.0, status: "x")
  )
end

test "compliance builds from unset and its required fields"
  assert compliance?(
    compliance(
      **unset.compliance,
      failed_controls: 1,
      last_check_at: "x",
      passed_controls: 1,
      score: 1.0,
      skipped_controls: 1,
      status: "x"
    )
  )
end

test "config_map_ref builds from unset and its required fields"
  assert config_map_ref?(
    config_map_ref(**unset.config_map_ref, key: "x", name: "x")
  )
end

test "rule builds from unset and its required fields"
  assert rule?(rule(**unset.rule, resolution: "x"))
end

test "conflict_policy builds from unset"
  assert conflict_policy?(conflict_policy(**unset.conflict_policy))
end

test "counts builds from unset and its required fields"
  assert counts?(
    counts(
      **unset.counts,
      applying: 1,
      blocked: 1,
      failed: 1,
      planning: 1,
      rate_limited: 1,
      ready: 1,
      stalled: 1
    )
  )
end

test "default_providers builds from unset"
  assert default_providers?(default_providers(**unset.default_providers))
end

test "destroy_authorization builds from unset and its required fields"
  assert destroy_authorization?(
    destroy_authorization(
      **unset.destroy_authorization,
      authorized_by: "x",
      expires_at: "x",
      reason: "x",
      template: "x"
    )
  )
end

test "drift_detail builds from unset and its required fields"
  assert drift_detail?(
    drift_detail(**unset.drift_detail, action: "x", address: "x", risk: "x")
  )
end

test "eks builds from unset and its required fields"
  assert eks?(eks(**unset.eks, cluster_name: "x", region: "x"))
end

test "failed builds from unset and its required fields"
  assert failed?(failed(**unset.failed, leaf: "x", reason: "x"))
end

test "failure_escalation builds from unset"
  assert failure_escalation?(failure_escalation(**unset.failure_escalation))
end

test "floor builds from unset and its required fields"
  assert floor?(floor(**unset.floor, leaf_keys: 1))
end

test "git_repository builds from unset and its required fields"
  assert git_repository?(
    git_repository(**unset.git_repository, path: "x", url: "x")
  )
end

test "git_repository_secret_ref builds from unset and its required fields"
  assert git_repository_secret_ref?(
    git_repository_secret_ref(**unset.git_repository_secret_ref, name: "x")
  )
end

test "import_policy builds from unset"
  assert import_policy?(import_policy(**unset.import_policy))
end

test "in_flight builds from unset and its required fields"
  assert in_flight?(in_flight(**unset.in_flight, address: "x", since: "x"))
end

test "match builds from unset"
  assert match?(match(**unset.match))
end

test "infrastructure_template_spec_policy is not an empty map"
  assert not infrastructure_template_spec_policy?({})
end

test "infrastructure_template_spec_source builds from unset"
  assert infrastructure_template_spec_source?(
    infrastructure_template_spec_source(
      **unset.infrastructure_template_spec_source
    )
  )
end

test "output_binding_secret_ref builds from unset and its required fields"
  assert output_binding_secret_ref?(
    output_binding_secret_ref(
      **unset.output_binding_secret_ref,
      key: "x",
      name: "x",
      namespace: "x"
    )
  )
end

test "output_binding is not an empty map"
  assert not output_binding?({})
end

test "secret_file is not an empty map"
  assert not secret_file?({})
end

test "secret_key_ref builds from unset and its required fields"
  assert secret_key_ref?(
    secret_key_ref(**unset.secret_key_ref, key: "x", name: "x")
  )
end

test "value_from is not an empty map"
  assert not value_from?({})
end

test "secret_variable is not an empty map"
  assert not secret_variable?({})
end

test "infrastructure_template_spec is not an empty map"
  assert not infrastructure_template_spec?({})
end

test "infrastructure_template is not an empty map"
  assert not infrastructure_template?({})
end

test "recent_event builds from unset and its required fields"
  assert recent_event?(
    recent_event(
      **unset.recent_event,
      at: "x",
      message: "x",
      reason: "x",
      type: "x"
    )
  )
end

test "status_condition builds from unset and its required fields"
  assert status_condition?(
    status_condition(
      **unset.status_condition,
      last_transition_time: "x",
      message: "x",
      reason: "x",
      status: "x",
      type: "x"
    )
  )
end

test "infrastructure_template_status builds from unset"
  assert infrastructure_template_status?(
    infrastructure_template_status(**unset.infrastructure_template_status)
  )
end

test "kubernetes builds from unset"
  assert kubernetes?(kubernetes(**unset.kubernetes))
end

test "last builds from unset and its required fields"
  assert last?(last(**unset.last, at: "x", trigger: "x"))
end

test "outcome builds from unset and its required fields"
  assert outcome?(outcome(**unset.outcome, address: "x", outcome: "x"))
end

test "last_cycle builds from unset and its required fields"
  assert last_cycle?(
    last_cycle(**unset.last_cycle, completed_at: "x", cycle: 1, started_at: "x")
  )
end

test "regression builds from unset and its required fields"
  assert regression?(
    regression(**unset.regression, floor: 1, metric: "x", now: 1)
  )
end

test "leaf builds from unset and its required fields"
  assert leaf?(leaf(**unset.leaf, fat: true, leaf_keys: 1))
end

test "rate_limited builds from unset and its required fields"
  assert rate_limited?(
    rate_limited(**unset.rate_limited, leaf: "x", until: "x")
  )
end

test "stalled builds from unset and its required fields"
  assert stalled?(stalled(**unset.stalled, leaf: "x", state: "x"))
end

test "leaves is not an empty map"
  assert not leaves?({})
end

test "pangea_namespace_spec is not an empty map"
  assert not pangea_namespace_spec?({})
end

test "pangea_namespace is not an empty map"
  assert not pangea_namespace?({})
end

test "pangea_namespace_status builds from unset"
  assert pangea_namespace_status?(
    pangea_namespace_status(**unset.pangea_namespace_status)
  )
end

test "pass builds from unset and its required fields"
  assert pass?(pass(**unset.pass, generation: 1, kind: "x"))
end

test "pending_creates builds from unset and its required fields"
  assert pending_creates?(
    pending_creates(**unset.pending_creates, count: 1, since: "x")
  )
end

test "pg builds from unset and its required fields"
  assert pg?(pg(**unset.pg, database: "x", host: "x"))
end

test "pg_secret_ref builds from unset and its required fields"
  assert pg_secret_ref?(pg_secret_ref(**unset.pg_secret_ref, name: "x"))
end

test "phase_timeout builds from unset"
  assert phase_timeout?(phase_timeout(**unset.phase_timeout))
end

test "policy_evaluation builds from unset and its required fields"
  assert policy_evaluation?(
    policy_evaluation(**unset.policy_evaluation, aggregate: "x")
  )
end

test "pool builds from unset"
  assert pool?(pool(**unset.pool))
end

test "preflight builds from unset and its required fields"
  assert preflight?(preflight(**unset.preflight, at: "x", passed: true))
end

test "progress builds from unset and its required fields"
  assert progress?(
    progress(
      **unset.progress,
      last_progress_at: "x",
      phase: "x",
      phase_started_at: "x"
    )
  )
end

test "proof builds from unset and its required fields"
  assert proof?(
    proof(
      **unset.proof,
      add: 1,
      change: 1,
      destroy: 1,
      imported: 1,
      not_imported: 1,
      plan_hash: "x",
      proved_at: "x"
    )
  )
end

test "provider_credentials builds from unset"
  assert provider_credentials?(
    provider_credentials(**unset.provider_credentials)
  )
end

test "reactions builds from unset"
  assert reactions?(reactions(**unset.reactions))
end

test "reactive builds from unset"
  assert reactive?(reactive(**unset.reactive))
end

test "refusal builds from unset and its required fields"
  assert refusal?(refusal(**unset.refusal, inputs: "x", reason: "x"))
end

test "resource_stats builds from unset and its required fields"
  assert resource_stats?(
    resource_stats(
      **unset.resource_stats,
      drifted_templates: 1,
      failed_templates: 1,
      ready_templates: 1,
      total_resources: 1
    )
  )
end

test "resources builds from unset"
  assert resources?(resources(**unset.resources))
end

test "resumed builds from unset and its required fields"
  assert resumed?(resumed(**unset.resumed, at: "x", phase: "x"))
end

test "retry_policy builds from unset"
  assert retry_policy?(retry_policy(**unset.retry_policy))
end

test "roles_anywhere is not an empty map"
  assert not roles_anywhere?({})
end

test "routing builds from unset"
  assert routing?(routing(**unset.routing))
end

test "s3 builds from unset and its required fields"
  assert s3?(s3(**unset.s3, bucket: "x", region: "x"))
end

test "settling_policy builds from unset"
  assert settling_policy?(settling_policy(**unset.settling_policy))
end

test "severity_rollup builds from unset"
  assert severity_rollup?(severity_rollup(**unset.severity_rollup))
end

test "spec_settling_policy builds from unset"
  assert spec_settling_policy?(
    spec_settling_policy(**unset.spec_settling_policy)
  )
end

test "summary builds from unset"
  assert summary?(summary(**unset.summary))
end

test "variable_ref is not an empty map"
  assert not variable_ref?({})
end

test "verified_blocked builds from unset"
  assert verified_blocked?(verified_blocked(**unset.verified_blocked))
end

test "workspace_catalog_spec_source builds from unset"
  assert workspace_catalog_spec_source?(
    workspace_catalog_spec_source(**unset.workspace_catalog_spec_source)
  )
end

test "workspace_catalog_spec is not an empty map"
  assert not workspace_catalog_spec?({})
end

test "workspace_catalog is not an empty map"
  assert not workspace_catalog?({})
end

test "workspace_catalog_spec_policy builds from unset"
  assert workspace_catalog_spec_policy?(
    workspace_catalog_spec_policy(**unset.workspace_catalog_spec_policy)
  )
end

test "workspace_catalog_status builds from unset"
  assert workspace_catalog_status?(
    workspace_catalog_status(**unset.workspace_catalog_status)
  )
end
