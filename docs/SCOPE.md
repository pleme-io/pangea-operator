---
kind: reference
watches: pangea-operator/src/scope.rs, pangea-operator/src/crd/resource_policy.rs
checked: 2027-01-02
seal: f44f684df0eb
---

# Scope: watched namespaces and resource policy

Up: [AUTHORING.md](AUTHORING.md) · Across: [SOURCES.md](SOURCES.md) · Code: `pangea-operator/src/scope.rs`

```mermaid
flowchart TD
  OP["operator floor<br/>scope.default_resource_policy"] --> NS["PangeaNamespace.spec.resourcePolicy"]
  NS --> T["InfrastructureTemplate.spec.resourcePolicy"]
  T --> E{"every change<br/>passes every layer?"}
  E -->|yes| A[approval and apply as usual]
  E -->|no| R["Failed: ResourcePolicyRefused<br/>names each address; nothing applies"]
```

**Stakes.** Anything that can create a template gets the operator's full reach, bounded only by its cloud identity.
Two controls bound it: which namespaces the operator reads, and which resource changes a plan may carry.

## Watched namespaces

| Setting | Effect |
|---|---|
| chart `watchNamespaces: [db-env]` | renders `PANGEA_WATCH_NAMESPACES=db-env` |
| `scope.watch_namespaces` | the same list in `config.file.data` |
| empty (default) | every namespace, as before |
| `scope.enforce_watch_namespaces: false` | ignores the list |

When set, the template controller lists and watches only those namespaces: one controller lane per namespace, with its own watchdog, ConfigMap watch and sibling listing.
Every controller of a namespaced kind runs one lane per watched namespace, and every list of a namespaced kind goes through `scope::list`, so the operator never reads a namespaced kind cluster-wide. A list reads every page; a sweep that deletes stops with nothing deleted when its list fails.

### RBAC follows the list

| Chart values | Renders |
|---|---|
| `watchNamespaces` empty | the `rbac.rules` ClusterRole, as before |
| `watchNamespaces: [a, b]` | a Role + RoleBinding in `a`, `b` and the release namespace; a ClusterRole for cluster-scoped kinds only, and `namespaces get` named to `a`, `b` |
| `rbac.scopeToWatchNamespaces: false` | the `rbac.rules` ClusterRole even with a list |

The rules come from one declaration, `rbac::NEEDS` (group, resources, verbs, reach), rendered by `chart-generate` into the chart's `rbac/access.yaml`.
`chart-check` refuses a chart whose `rbac.rules` or `rbac/access.yaml` miss a need (`ungranted …`); `rbac::tests` refuse a typed `Api<K>` the declaration does not name, and a namespaced kind reached cluster-wide.

## Resource policy

```yaml
apiVersion: pangea.pleme.io/v1alpha1
kind: PangeaNamespace
metadata: { name: db-env }
spec:
  backend: { type: pg }
  resourcePolicy:
    allowedProviders: [aws]
    allowedResourceTypes:
      - aws_db_instance
      - aws_db_proxy*
      - aws_db_parameter_group
      - aws_rds_cluster_parameter_group
      - aws_db_subnet_group
      - aws_security_group
      - aws_vpc_security_group_*
    deniedResourceTypes: [aws_iam_*]
```

```yaml
kind: InfrastructureTemplate
spec:
  pangeaNamespace: db-env
  resourcePolicy:
    allowedResourceTypes: [aws_db_instance, aws_db_parameter_group, aws_security_group]
```

| Field | Meaning |
|---|---|
| `allowedResourceTypes` | globs (`*`, `?`); when set, a type must match one |
| `deniedResourceTypes` | globs; a match refuses, whatever any allow says |
| `allowedProviders` | provider local names; the provider is the type's prefix before the first `_` |

- A change must pass **every** layer that sets a policy, so a template can only narrow. An empty layer bounds nothing.
- Enforced at plan time, before approval, and again on the change set the apply consumes. `no-op` and `read` are not changes.
- The refusal is typed and names each offending address, its type, and the layer and field that refused it:
  `ResourcePolicyRefused: 1 change(s) outside the resource policy, nothing applied: aws_iam_role.x (create aws_iam_role: type aws_iam_role not in PangeaNamespace.spec.resourcePolicy.allowedResourceTypes)`
- `OperatorPolicy` has no resource-policy field and cannot widen one (`conformance_operator_policy_carries_no_resource_policy_surface`).
- `scope.enforce_resource_policy: false` (`PANGEA_ENFORCE_RESOURCE_POLICY=false`) turns enforcement off without removing any declared policy.

Conformance tests: `scope::tests::conformance_a_template_layer_can_never_widen_the_namespace_or_operator_layer`,
`scope::tests::conformance_operator_policy_carries_no_resource_policy_surface`,
`source::matrix::every_source_times_every_dialect_renders_the_same_plan_or_refuses_by_data` (the policy bites identically in every cell).
