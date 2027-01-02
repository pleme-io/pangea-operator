---
kind: reference
watches: pangea-operator/src/source/mod.rs, pangea-operator/src/source/dialect.rs, pangea-operator/src/source/config.rs
checked: 2027-01-02
seal: 670c3a4ddba4
---

# Template sources and dialects

Up: [AUTHORING.md](AUTHORING.md) · Across: [SCOPE.md](SCOPE.md) · Code: `pangea-operator/src/source/`

```mermaid
flowchart LR
  subgraph Source["spec.source (exactly one)"]
    I[inline] & C[configMapRef] & S[secretRef] & G[gitRepository]
    O[ociArtifact] & H[https] & S3[s3] & GC[gcs] & M[terraformModule]
  end
  Source --> F["one fetch/verify module<br/>allowlist · max_bytes · timeout · sha256"]
  F --> B["body or bundle<br/>(entrypoint)"]
  B --> D{"spec.dialect"}
  D -->|ruby| R[Ruby compiler]
  D -->|lava| L[lava]
  D -->|json| J[Terraform JSON]
  D -->|hcl| HC[HCL lowered to JSON]
  D -->|go| GO[Go compiler service]
  R & L & J & HC & GO --> P["magma plan → resourcePolicy → apply"]
```

Two orthogonal axes. A **source** says where the bytes come from. A **dialect** says what the bytes are.
Every source yields a body or a bundle through `source::fetch`, and every dialect compiles it, whatever the source.
`dialect: auto` decides from the entrypoint's extension, then from the content.
The scope policy ([SCOPE.md](SCOPE.md)) applies the same way to every pairing.

| Source | Pin | Credentials | Config key |
|---|---|---|---|
| `inline` | the body | none | `sources.inline` |
| `configMapRef` | the body | none | `sources.config_map_ref` |
| `secretRef` | the body | none | `sources.secret_ref` |
| `gitRepository` | the commit (`status.compiledRevision`) | `secretRef` token | `sources.git_repository` |
| `ociArtifact` | manifest `digest`; every layer verified | `pullSecretRef` (dockerconfigjson) | `sources.oci_artifact` |
| `https` | `sha256` of the bytes | none | `sources.https` |
| `s3` | `sha256` (and optional `versionId`) | `providerCredentials.aws`: secretRef, rolesAnywhere or webIdentity | `sources.s3` |
| `gcs` | `sha256` (and optional `generation`) | `providerCredentials.google`: service_account or external_account JSON | `sources.gcs` |
| `terraformModule` | `version` and `sha256` of the module tree | none | `sources.terraform_module` |

| Dialect | Body | Notes |
|---|---|---|
| `ruby` | Pangea Ruby DSL | a multi-file bundle is unpacked and loaded by path, like git |
| `lava` | `(deflava-architecture …)` | |
| `json` | Terraform JSON | CDK for Terraform `cdk.tf.json` is accepted; its `//` metadata keys are dropped. CloudFormation (AWS CDK) is refused: `CloudFormationTemplate` |
| `hcl` | `.tf` / `.tf.json` | every top-level file of the entrypoint's directory, merged; nested `module` calls are flattened (below) |
| `go` | a Go module: `go.mod`, `main.go`, `vendor/` | built and run by `pangea-go-compiler`; stdout is Terraform JSON, normalized like `json`. Off until `dialects.go.backend_url` is set: [GO-DIALECT.md](GO-DIALECT.md) |

The one constraint is data, not a code path: `SourceKind::dialects()` says a `terraformModule` yields only `hcl` (or `auto`).
Any other pairing compiles. `source::matrix` proves it: each source times each dialect plans one fixture to the same magma plan.

## Nested modules

An `hcl` template's `module` calls are flattened at compile time into one root: each module's resources land at `module.<name>.<type>.<name>`, nested calls at `module.<a>.module.<b>.…`, the addresses Terraform plans.
Inputs, locals and outputs are substituted; references inside a module are qualified to its path. `resourcePolicy` reads the flattened address, so it applies to module resources like any other.

| Call source | Resolved from |
|---|---|
| `./x`, `../x` | the template bundle (git, OCI, tar, `terraformModule`); refused for a single-file body: `ModuleLocalUnreachable` |
| `ns/name/provider` + `version` | `spec.modules[]` entry with the same `source`, `version` and `sha256`, fetched like `terraformModule` |
| `git::https://…?ref=v1`, `https://…/x.tgz` | `spec.modules[]` entry with the same `source`, `version` (the ref) and `sha256` |

A remote call without a pin is refused: `ModuleUnpinned`. `count`, `for_each`, `depends_on` and `providers` on a call are refused by name (`ModuleCountUnsupported`, …): the engine expands no count or for_each on resources.
`dialects.hcl_modules: false` restores the refusal of every call: `ModuleCallUnsupported`.

```yaml
spec:
  dialect: hcl
  source:
    inline: |
      module "app" {
        source  = "acme/app/aws"
        version = "2.0.0"
        name    = "web"
      }
  modules:
    - source: acme/app/aws
      version: 2.0.0
      sha256: 4be1…64 hex…
```

## Examples

```yaml
spec:
  dialect: hcl
  source:
    https:
      url: https://artifacts.example.org/db/rds-proxy.tar.gz
      sha256: 9f2c…64 hex…
      entrypoint: rds/main.tf
```

```yaml
spec:
  source:
    ociArtifact:
      ref: ghcr.io/acme/templates/rds
      digest: sha256:4be1…64 hex…
      pullSecretRef: { name: ghcr-pull }
```

```yaml
spec:
  providerCredentials:
    aws:
      webIdentity: { roleArn: arn:aws:iam::111122223333:role/db-provisioner }
      region: us-east-1
  source:
    s3: { bucket: acme-templates, key: db/main.tf, versionId: 3HL4kqtJ…, sha256: 0c1d…64 hex… }
```

```yaml
spec:
  source:
    gcs: { bucket: acme-templates, object: db/main.tf.json, generation: "1734600000000000", sha256: 77ab…64 hex… }
```

```yaml
spec:
  source:
    terraformModule:
      source: registry.terraform.io/acme/rds-proxy/aws
      version: 1.4.2
      sha256: 51e0…64 hex…
  parameters:
    - configMapRef: { name: db-env, key: values.yaml }
    - secretRef: { name: db-master }
```

```yaml
spec:
  source:
    secretRef: { name: db-template, key: main.tf }
```

A first fetch with a wrong `sha256` fails with `DigestMismatch` and names the digest it saw.
For `terraformModule` the digest is the operator's tree digest: sha256 over every file path, its length and its bytes, in path order.

## Parameters

`spec.parameters` reads variables from ConfigMaps and Secrets. Each entry is `configMapRef` or `secretRef`.
With `key`, the value is a YAML or JSON map. Without it, each data key is one string variable.
A parameter fills a variable only where none is set; earlier entries win over later ones.
On a `json` or `hcl` body a parameter binds only if the body declares that `variable`.

## Operator configuration (`config.file.data`)

```yaml
sources:
  enforce: true
  https: { enabled: true, allowed: ["artifacts.example.org"], max_bytes: 16777216, timeout_secs: 60, digest_required: true }
  s3: { enabled: true, allowed: ["acme-templates"] }
  terraform_module: { allowed: ["registry.terraform.io", "github.com", "codeload.github.com"] }
dialects:
  enforce: true
  ruby: true
  lava: true
  json: true
  hcl: true
  json_strip_comment_keys: true
  go: { backend_url: http://pangea-go-compiler:3000, timeout_secs: 180 }
```

| Refusal | When | Switch |
|---|---|---|
| `SourceDisabled` | the kind is `enabled: false` | `sources.<kind>.enabled`, `sources.enforce` |
| `DialectDisabled` | the dialect (declared or picked by `auto`) is off | `dialects.<dialect>`, `dialects.enforce` |
| `DialectUnconfigured` | a `go` template and no `dialects.go.backend_url` | `dialects.go.backend_url` |
| `DialectNotServed` | `terraformModule` with `ruby`, `lava`, `json` or `go` | none: data |
| `DigestRequired` | a remote source has no `sha256`/`digest` | `sources.<kind>.digest_required`, `sources.enforce` |
| `DigestMismatch` | the bytes differ from the pin | none |
| `SourceNotAllowed` | host, registry or bucket outside `allowed` | `sources.<kind>.allowed` |
| `SourceTooLarge` / `SourceTimedOut` | past `max_bytes` / `timeout_secs` | `sources.<kind>.max_bytes`, `.timeout_secs` |
| `SourceAmbiguous` | more than one source set | none: the CRD's CEL rule also refuses it |

Every kind and dialect defaults on, except `go`, which needs its compiler. `gitRepository` keeps its 120 s fetch timeout.
