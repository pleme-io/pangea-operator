---
kind: howto
watches: pangea-operator/src/crd/infrastructure_template.rs, pangea-operator/src/crd/workspace_catalog.rs, pangea-operator/src/crd/architecture_gem.rs
checked: 2027-01-02
seal: eff8fe0241bc
---

# Authoring infrastructure with pangea-operator

Practical recipes for using the operator. For the full operator
reference, read [`../CLAUDE.md`](../CLAUDE.md).

> **New work is authored in blue** and reaches the operator as `dialect: json` leaves
> ([LEAVES](LEAVES.md), and the top of [`../CLAUDE.md`](../CLAUDE.md)). The recipes below use the
> Ruby form, which stays supported. What they say about cycles, policies, routing and adoption
> holds for both.

## Mental model

You declare three things in YAML:

1. **What gems exist** — `ArchitectureGem` CRs (cluster-scoped). The
   operator clones each gem's git source, loads its Pangea-Ruby DSL
   classes, runs smoke fixtures, and refuses to advance any template
   that needs an unloaded class.
2. **What workspaces exist** — `WorkspaceCatalog` CRs (cluster-scoped).
   A workspace is a logical grouping of templates that share a
   git source + required gems + workspace-level reactive policy.
3. **What infrastructure exists** — `InfrastructureTemplate` CRs
   (namespaced). Each one is a Pangea Ruby template the operator
   compiles + reconciles. Templates label themselves with
   `pangea.pleme.io/workspace=<catalog-name>` to opt into a workspace.

The operator handles everything else: gem loading + smoke testing,
template compilation, plan and apply by magma in memory,
drift detection, settling, reactive escalation, cycle receipts.

## The minimal recipe — provision a Cloudflare Worker

```yaml
# 1. Declare the gem (cluster-scoped; one-time)
apiVersion: pangea.pleme.io/v1alpha1
kind: ArchitectureGem
metadata:
  name: pangea-architectures
spec:
  gemName: pangea-architectures
  version: "0.x"
  source:
    kind: Ruby
    gitRepository:
      url: https://github.com/pleme-io/pangea-architectures.git
      ref: main
      path: .
  expectedClasses:
    - Pangea::Architectures::CloudflareTunnel
    - Pangea::Architectures::CloudflareWorker
  fixtures:
    - className: Pangea::Architectures::CloudflareWorker
      fixturePath: spec/fixtures/cloudflare_worker.yaml
  refreshInterval: 5m
---
# 2. Declare the workspace (cluster-scoped; one per logical grouping)
apiVersion: pangea.pleme.io/v1alpha1
kind: WorkspaceCatalog
metadata:
  name: my-workspace
spec:
  source:
    gitRepository:
      url: https://github.com/myorg/myrepo.git
      ref: main
      path: workspaces/my-workspace
  requiredGems:
    - pangea-architectures
  policy:
    driftReaction: autoApply
    reactive:
      failureEscalation:
        maxConsecutiveFailures: 3
        onExhaustion: Page
        routing:
          ntfyTopic: my-workspace-critical
---
# 3. Declare the namespace (cluster-scoped; one per state isolation boundary)
apiVersion: pangea.pleme.io/v1alpha1
kind: PangeaNamespace
metadata:
  name: my-infra
spec:
  backend:
    pg:
      host: pangea-database-rw.pangea-system.svc.cluster.local
      database: pangea
      schemaName: my_infra
      secretRef:
        name: pangea-database-credentials
        namespace: pangea-system
---
# 4. Declare the template (namespaced)
apiVersion: pangea.pleme.io/v1alpha1
kind: InfrastructureTemplate
metadata:
  name: my-worker
  namespace: my-infra
  labels:
    pangea.pleme.io/workspace: my-workspace      # opts into the catalog
spec:
  source:
    gitRepository:
      url: https://github.com/myorg/myrepo.git
      ref: main
      path: workspaces/my-workspace/worker.rb
  pangeaNamespace: my-infra
  destroyProtection: true                         # destroy posture: deletes only when the declaration caused them
  refreshInterval: 10m
  variables:
    cf_account_id: "0123abcd"
    worker_name:   "hello-world"
  providerCredentials:
    cloudflare:
      secretRef:
        name: cloudflare-api-token
```

That's the whole author surface. The operator owns the rest.

## Verifying the deploy

```sh
# Did the gem load + smoke?
kubectl get architecturegem pangea-architectures
# NAME                   PHASE    LOADED   SMOKE    AGE
# pangea-architectures   Loaded   80       Passed   27h

# Is the workspace verified?
kubectl get workspacecatalog my-workspace
# NAME           SOURCE                          TEMPLATES   VERIFIED   AGE
# my-workspace   https://github.com/.../...      1           true       7h

# Is the template progressing through phases?
kubectl get infrastructuretemplate -A
# NAMESPACE   NAME       PHASE    RESOURCES  CYCLE  MATCHED  UPDATED  DRIFTED  HEALTHY  SUSPENDED  ...
# my-infra    my-worker  Ready    3          5      2        1        0
```

## Reading what the operator did

After every reconcile, `status.lastCycle` holds a typed receipt:

```sh
kubectl get infrastructuretemplate -n my-infra my-worker \
  -o jsonpath='{.status.lastCycle}' | jq
```

```json
{
  "cycle": 5,
  "startedAt": "2026-05-02T00:00:00Z",
  "completedAt": "2026-05-02T00:00:30Z",
  "planSummary": "+0 ~1 -0",
  "summary": {
    "matched": 2,
    "updated": 1,
    "created": 0,
    "destroyed": 0,
    "imported": 0,
    "driftedUncorrected": 0,
    "failed": 0
  },
  "outcomes": [
    {
      "address": "cloudflare_workers_script.hello_world",
      "outcome": "Updated",
      "action": "update"
    }
  ]
}
```

Outcome enum: `Matched | Updated | Created | Destroyed | Imported |
Drifted | Failed`. The aggregate counts answer "what happened?";
per-resource outcomes answer "to what?".

## Adopting an existing cloud resource (importHints)

If the resource already exists out-of-band, declare an import hint to
adopt it instead of creating a duplicate:

```yaml
spec:
  importHints:
    "cloudflare_dns_record.foo":  "{{ .zone_id }}/{{ .foo_record_id }}"
    "aws_iam_role.bar":           "my-role-name"
  variables:
    zone_id:        "0123abcd"
    foo_record_id:  "4567beef"
```

Before each apply, the operator imports the live resource for every
`create` action whose address has a hint. Successful imports surface
as `Outcome::Imported` in the next cycle receipt.

`{{ .var }}` (or `{{ var }}`) substitutes from `spec.variables`.
Hints with unresolved tokens emit a Warning event and are skipped.

## Reacting when things don't reach a good state

`ReactivePolicy` declares what to do when:
- consecutive failed reconciles exceed a threshold (`failureEscalation`)
- a template is stuck in a non-terminal phase (`phaseTimeout`)
- the `Verified` gate stays blocked (`verifiedBlocked`)

```yaml
spec:
  reactivePolicy:
    failureEscalation:
      maxConsecutiveFailures: 3
      onExhaustion: Suspend       # circuit-break: halt reconcile
      routing:
        ntfyTopic: my-critical
    phaseTimeout:
      compiling: 5m
      planning:  10m
      applying:  30m
      onTimeout: Alert            # event + Healthy=False, keep trying
    verifiedBlocked:
      timeout:    10m
      onBlocked:  Page             # urgent ntfy, no halt
```

**Actions** (worst-action-wins on multi-trigger: Suspend > Page > Alert):

| Action | What happens |
|---|---|
| `Alert` | Warning event + `conditions[Healthy]=False` + ntfy at default priority + structured log line. Reconcile loop continues unchanged. |
| `Suspend` | Set `status.autoSuspended=true`. Halt reconcile until manually cleared. **Typed circuit breaker.** |
| `Page` | ntfy at urgent priority + `Healthy=False`. No other state change. |

**Defaults when unset everywhere** (cascade resolves to):
- `failureEscalation`: 5 retries → Alert
- `phaseTimeout`: 5m / 10m / 30m → Alert
- `verifiedBlocked`: 10m → Alert

To resume an auto-suspended template:
```sh
kubectl patch infrastructuretemplate -n <ns> <name> \
  --subresource status --type merge \
  -p '{"status":{"autoSuspended":false}}'
```

## The four-level cascade

`ReactivePolicy` (and `driftReaction`, `settlingPolicy`) live at every
level. Innermost-set wins per field:

```
ArchitectureGem.spec.policy.reactive          (gem-level fallback)
  → WorkspaceCatalog.spec.policy.reactive     (workspace-level fallback)
    → InfrastructureTemplate.spec.reactivePolicy   (template-level)
      → resource-level (M2; not yet wired)
```

`refuse > requireApproval > autoApply` for safety precedence on
`driftReaction`. `Suspend > Page > Alert` for reactive actions.

A workspace declares "be aggressive" once; templates inherit unless
they explicitly opt out:

```yaml
# WorkspaceCatalog
spec:
  policy:
    driftReaction: autoApply
    reactive:
      failureEscalation:
        maxConsecutiveFailures: 5
        onExhaustion: Page
        routing:
          ntfyTopic: my-workspace
```

```yaml
# Template — inherits everything from workspace
spec:
  source: { ... }
  pangeaNamespace: my-infra
  # no reactivePolicy → uses workspace's
```

```yaml
# Different template — overrides the workspace's onExhaustion
spec:
  source: { ... }
  reactivePolicy:
    failureEscalation:
      maxConsecutiveFailures: 5      # inherited via cascade
      onExhaustion: Suspend           # template-level override
```

## Per-resource policy rules

For finer-grained control over which changes auto-apply vs require
approval, declare `spec.policies`:

```yaml
spec:
  policies:
    - name: refuse-zone-destroy
      match:
        resourceTypes: ["cloudflare_zone"]
        actions:       ["delete"]
      decision: refuse                  # hard block
    - name: approve-dns-deletes
      match:
        resourceTypes: ["cloudflare_dns_record"]
        actions:       ["delete"]
      decision: requireApproval         # wait for approvedPlanHash
    - name: approve-secret-changes
      match:
        attributes: ["secret*", "token*"]
      decision: requireApproval
  defaultDecision: autoApply             # everything else
```

Aggregation: any `refuse` → operator marks plan Failed; else any
`requireApproval` → wait for `approvedPlanHash`; else apply.

**A template's own `defaultDecision` is a floor.** No derived decision goes
below it: not the `<default-nondestructive>` relaxation, not the destroy
posture's attributed delete or replace, not a WorkspaceCatalog `driftReaction`,
not a clean proof. With `defaultDecision: requireApproval`, create, update,
replace and delete all wait for `approvedPlanHash`. Only a rule the template
writes itself decides below it for what that rule matches. OperatorPolicy has
no decision field. Off switch: `approval.explicit_default_floor: false`
(`PANGEA_EXPLICIT_DEFAULT_FLOOR`), which restores the relaxations. Lock:
`template_controller::require_approval_conformance`.

## Destroy posture (`destroyProtection: true`, the default)

```
plan entry ──► create / update ──────────────────────────► policies decide
          ├──► replace ── declaration sets prevent_destroy? ── yes ► withheld
          │                                               └─ no ──► applies
          └──► delete ─── declared at last applied rev AND absent now?
                                       ├─ yes ► applies, receipt names rev A -> rev B
                                       └─ no ─► withheld (this entry only)
```

| Change | Outcome | Approvable |
|---|---|---|
| create, update | the policies decide | per policy |
| replace | applies | no approval needed |
| replace of a resource with `lifecycle.prevent_destroy = true` | withheld | ❌ never |
| delete of an address the declaration removed since the last successful apply | applies; the cycle receipt names `attributed delete: declaration change <rev A> -> <rev B>` | no approval needed |
| any other delete (drift, provider-side, import, no recorded baseline) | withheld | ❌ never |

- A withheld entry is removed from the plan the apply executes; every sibling change still applies.
- The template then sits in `Refused`: a `DestroyRefused` condition, a Warning event and `pangea_template_destroy_refused` name each address and why. It re-plans every `refreshInterval`, so later sibling changes keep applying.
- `approvedPlanHash` never authorizes a withheld change. The only exit is a code change: remove the address from the declaration so the delete is attributed, or drop its `prevent_destroy`.
- The baseline is the declared address set recorded after each successful apply (`pangea_meta.artifacts`, kind `applied_declaration`). With no baseline, a delete is unattributed; the first successful apply records it.
- Per-entry withholding needs the DB-backed magma path. Elsewhere a refusal holds the whole plan.
- An explicit `refuse` rule still refuses what it names. An anchored `autoApply` rule naming a delete still consents to it (`destroyProtectionPolicyConsent`).
- `lifecycle.prevent_destroy` is honoured with `destroyProtection: false` too; magma never sees the key.
- Code: `executor/destroy_posture.rs`, `executor::policy::evaluate_destroy_posture`, `withhold_refused` in `executor/magma.rs`.
- Under a template's own `defaultDecision: requireApproval` the "applies" rows above wait for approval (the floor in Per-resource policy rules).

### Destroying a template: plan, latch, receipt

1. Entering `Destroying` copies the valid `spec.destroyAuthorization` into `status.destroyLatch`. From then on its expiry does not withdraw the destroy: it finishes or fails loudly (`Failed`, retried). Removing or changing the authorization mid-destroy holds the finalizer with a `DestroyAuthorizationWithdrawn` event; nothing is released.
2. Before the first destroy call the operator reads state into `status.destroyPlan` (every address) and emits a `DestroyPlanned` event. An executor that cannot list state says so (`observed: false`).
3. After each destroy attempt it writes `ConfigMap destroy-receipt-<ns>-<name>-<uid8>` in the operator namespace (label `pangea.pleme.io/destroy-receipt=true`, key `receipt.json`): planned, destroyed and remaining addresses, outcome, who authorized it and why. It has no owner, so it outlives the template and its namespace. The finalizer is released only after the receipt is written; a destroy that reports success but leaves state behind is `Failed`.
4. With `state.forget_after_destroy: ephemeral | always` (default `never`), a destroy that the receipt proves empty also deletes the template's rows in `pangea_meta.artifacts` and drops its state schema, in one transaction, before the finalizer is released. A delete that fails keeps the finalizer (`ForgetFailed`, retried): [DESIGN-NOTES.md](DESIGN-NOTES.md#forgetting-a-destroyed-template).

## Template sources, dialects and scope

A template body can come from `inline`, `configMapRef`, `secretRef`, `gitRepository`, `ociArtifact`, `https`, `s3`, `gcs` or `terraformModule`, in any dialect (`ruby`, `lava`, `json`, `hcl`, `go`, `auto`): [SOURCES.md](SOURCES.md); Go templates: [GO-DIALECT.md](GO-DIALECT.md).
Which namespaces the operator watches and which resource types a plan may change: [SCOPE.md](SCOPE.md).

## AWS credentials: `webIdentity` (IRSA)

```yaml
providerCredentials:
  aws:
    region: us-east-1
    webIdentity:
      roleArn: arn:aws:iam::<account>:role/<provisioner>
      # tokenFile: /var/run/secrets/eks.amazonaws.com/serviceaccount/token   (default)
      # sessionName: pangea-operator                                           (default)
```

Exactly one of `secretRef`, `rolesAnywhere`, `webIdentity`. The operator hands
the AWS provider an explicit `assume_role_with_web_identity` block (magma and
the legacy executor alike) and gives the template `AWS_ROLE_ARN`,
`AWS_WEB_IDENTITY_TOKEN_FILE` and `AWS_ROLE_SESSION_NAME`. The role is named in
the CR; the pod's ambient chain is still never the source. The pod must mount
the projected token at `tokenFile`. `kubernetes.eks` cannot sign its token from
this source: give it `awsSecretRef`.

A role of another account often asks for an external id. Give it with `roleArn`:

```yaml
    roleArn: arn:aws:iam::<other account>:role/<role>
    externalIdSecretRef: {name: site, key: external-id}   # or externalId: <value>
```

The Secret is in the template's own namespace and is read on every pass, so a
changed value counts from the next one. The value goes to the provider only: it is
masked in provider errors, the bundle and the status, and no stored row holds it.
Both fields together, or the reference without `roleArn`, are refused.

## Google and Azure without a stored key

```yaml
providerCredentials:
  google:
    secretRef: {name: google-federation}   # its key `credentials` holds the JSON
    keyless: true                  # default false: a stored service-account key keeps working
  azurerm:                         # magma executor only
    clientId: <uuid of the application or managed identity>
    tenantId: <uuid of its directory>
    subscriptionId: <uuid>
    tokenFile: /var/run/secrets/azure/tokens/azure-identity-token
```

| | Accepts | Refuses by name |
|---|---|---|
| `google.keyless: true` | an `external_account` JSON that takes its token from a file, by its absolute path | a service-account key, a command that makes a token |
| `azurerm` | the four fields above; there is no field for a client secret or a certificate | an id that is no UUID, a `tokenFile` that is not absolute or not there |

The pod must mount the projected token at the file that is named. For Azure its audience is `api://AzureADTokenExchange`.

## Namespace tags: `PangeaNamespace.spec.defaultTags`

Every template in the namespace hands its AWS provider these tags as
`default_tags`: merged into each rendered `provider "aws"` block (aliases
included) and into the operator-side AWS provider config. A template's own
`default_tags` win per key.

## Approving a pending plan

When a policy requires approval, the operator computes a plan hash and
sets `status.pendingPlanHash`:

```sh
kubectl patch infrastructuretemplate -n <ns> <name> \
  --subresource status --type merge \
  -p '{"status":{"approvedPlanHash":"abc1234..."}}'
```

The next reconcile sees `pendingPlanHash == approvedPlanHash` and
applies.

## Suspending reconciliation

Three ways to suspend (most-specific wins):

```yaml
# Per-template (in spec)
spec:
  suspend: true

# Per-workspace (in WorkspaceCatalog spec) — cascades to every template
spec:
  suspend: true

# Auto-suspend (set by ReactivePolicy in status)
status:
  autoSuspended: true
```

Manual `spec.suspend` is for planned outages. `status.autoSuspended` is
the typed circuit breaker fired by `ReactivePolicy.onExhaustion: Suspend`.

## Routing delivery (ntfy today; Slack + GitHub coming)

Every routing destination uses the same `ApprovalRouting` shape:

```yaml
routing:
  ntfyTopic:           rio-critical
  slackChannel:        "#oncall"
  githubIssueTemplate: stuck-template
```

| Channel | Status | Behavior |
|---|---|---|
| `ntfyTopic` | **live** | POST to `{base}/{topic}` with `Title:` `Priority:` `Tags:` headers. Priority maps from action: `Alert→default`, `Suspend→high`, `Page→urgent`. Base from `PANGEA_NTFY_BASE_URL` env (default `https://ntfy.sh`). |
| `slackChannel` | stub | Logs a warning when set. Real delivery requires a Slack webhook URL secret-resolution surface (samba pattern follow-up). |
| `githubIssueTemplate` | stub | Logs a warning when set. Real delivery requires gh app token (samba pattern follow-up). |

Routing fires once per **entry into the bad state** (debounced by
`status.lastEscalationReason`). When the state clears + re-enters, it
fires again. Steady-state crashloops don't re-page every reconcile.

## Lifecycle summary

```
Author writes YAML  →  kubectl apply  →  Operator reconciles
                                              │
                                              ├── Pending → Verifying → Verified
                                              │              ↑
                                              │   (gate: every requiredGem is Loaded)
                                              │
                                              ├── Compiling → Initializing → Planning
                                              │
                                              ├── (importHints pre-pass)
                                              │
                                              ├── (policy evaluation)
                                              │       ↓
                                              │     Refuse → Failed
                                              │     unattributed delete → withheld; siblings apply → Refused
                                              │     RequireApproval → wait for approvedPlanHash
                                              │     AutoApply → continue
                                              │
                                              ├── Applying → Ready
                                              │       │
                                              │       └── (status.lastCycle written)
                                              │
                                              └── (Ready → drift check → Ready | Drifted)
                                                  (settling counter; cycle counter)
                                                  (reactive evaluation if anything's wrong)
```

## When things go wrong

| Symptom | Where to look | What to do |
|---|---|---|
| Template stuck in `Verifying` | `kubectl describe archgem <gem>` | Check `status.missingClasses` + fixture results |
| Template stuck in `Planning` for >10m | `kubectl describe infra <name>` | `status.lastError`; if `phaseTimeout` reactive set, escalation should have fired |
| Same drift cycle repeating | `kubectl get infra <name> -o yaml \| yq .status` | `consecutiveDriftCycles` + `stuckResources`; usually a provider known-after-apply churn (use `lifecycle.ignore_changes` in the gem) |
| Auto-suspended | `status.lastEscalationReason` | Investigate cause; clear via `kubectl patch ... 'autoSuspended:false'` |
| `Healthy=False` but no escalation | Operator log around `apply_reactive_policy` | Reactive cascade resolution; effective defaults applied |
| Apply error keeps happening | `status.lastError` + `failureCount` | If `failureCount >= maxConsecutiveFailures`, Alert/Suspend/Page should have fired |

## Common idioms

### Workspace-driven fleet rollout
Every cluster gets a `WorkspaceCatalog` per logical grouping; templates
label themselves with the catalog. Workspace policy is the cascade root
— templates inherit unless they explicitly override. Adding a new
template = one labeled `InfrastructureTemplate` CR.

### Bootstrap-tier templates
Use `destroyProtection: true` for anything the cluster needs in order
to function (the cluster's own DNS, the cluster's own ingress tunnel,
the cluster's own state backend). The operator refuses to destroy it
even when the CR is deleted.

### Out-of-band-resource adoption
Use `importHints` for resources created manually before pangea took
over, OR resources owned by a different IaC tool that's being
decommissioned. The cycle receipt records `Outcome::Imported` so audits
clearly show which resources were adopted vs created fresh.

### Escalation routing per cluster
ntfy topics by convention: `<cluster>-critical` / `<cluster>-warning` /
`<cluster>-info`. WorkspaceCatalog declares the workspace's default
routing; templates can override per-resource via `policies[].routing`.

### Suspend before maintenance
Workspace-level `suspend: true` on a `WorkspaceCatalog` halts every
template under it. Use during cluster maintenance to avoid
auto-applying during a known-disrupted window.

## Cross-references

- [`../CLAUDE.md`](../CLAUDE.md) — full operator reference
- [`docs/design/`](./design/) — ADR-style design records (CRD shape,
  FluxCD integration, helmworks chart, breathability)
