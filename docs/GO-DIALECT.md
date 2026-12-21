# The go dialect

Up: [SOURCES.md](SOURCES.md) · Across: [AUTHORING.md](AUTHORING.md) · Code: `pangea-go-compiler/`, `go/pangea/`, `pangea-operator/src/source/go.rs` · Example: [`examples/go-dialect/`](../examples/go-dialect/)

```mermaid
flowchart LR
  B["bundle<br/>go.mod · main.go · vendor/"] --> D{"dialect go<br/>(or auto: go.mod)"}
  D -->|"dialects.go.backend_url unset"| X["DialectUnconfigured<br/>this template only"]
  D --> C["POST /compile<br/>pangea-go-compiler"]
  C --> P["go list: import policy"] --> BLD["go build<br/>-mod=vendor · GOPROXY=off<br/>GOTOOLCHAIN=local · CGO_ENABLED=0"]
  BLD --> R["run ×2, bounded<br/>wall time · memory · stdout"] --> K["canonical JSON<br/>(sorted keys)"]
  K --> N["normalize_json_text<br/>(the json dialect)"] --> M["magma plan → apply"]
```

| | |
|---|---|
| Stakes | Go authors get the same plan as HCL, byte for byte, from a typed program |
| Input | a Go module: `go.mod` at the entry directory, `main.go`, every dependency in `vendor/` |
| Output | the program's stdout, which must be one Terraform JSON object |
| Off by default | ✅ no URL, no dialect: a go template is refused, others proceed |
| Proof | `examples/go-dialect/`: the Go and HCL twins lower to one `expected.tf.json` |

## Author a template

```go
package main

import "github.com/pleme-io/pangea-operator/go/pangea"

func main() {
	name := pangea.Variable("name").Type("string").Default("app")
	role := pangea.Resource("aws_iam_role", "this", pangea.Attrs{"name": name.Ref()})
	pangea.Emit(name, role, pangea.Output("role_arn", role.Ref("arn")))
}
```

| Builder | Terraform JSON |
|---|---|
| `Resource(type, name, attrs)` · `.Ref(attr)` | `resource.<type>.<name>` · `${<type>.<name>.<attr>}` |
| `Data(type, name, attrs)` · `.Ref(attr)` | `data.<type>.<name>` · `${data.<type>.<name>.<attr>}` |
| `Provider(name, attrs)` · `.WithAlias(a)` | `provider.<name>` (a list when repeated) |
| `Variable(name).Type().Default().Description().Sensitive()` · `.Ref()` | `variable.<name>` · `${var.<name>}` |
| `Output(name, value).Description().Sensitive()` | `output.<name>` |
| `RequiredProvider(name, source, version)` | `terraform.required_providers.<name>` |
| `Emit(blocks...)` / `Render(blocks...)` | stdout / bytes; a duplicate address is an error |

Vendor before you ship: `go mod vendor`. The compiler never fetches a module.
Run it locally: `nix run .#pangea-go-compiler -- compile ./infra`.

## Determinism rules

| Rule | Enforced by |
|---|---|
| Same blocks, same bytes | `pangea.Render`: sorted keys, no HTML escaping |
| Key order cannot leak | the compiler re-encodes stdout canonically |
| No clock, randomness, environment or map-order output | the compiler runs the program twice (`-determinism-runs 2`) and refuses a difference: `Nondeterministic` |
| No network, no host | `go list -deps`: a non-standard package that imports `net`, `net/http…`, `net/rpc…`, `net/smtp`, `crypto/tls`, `log/syslog`, `golang.org/x/net/…` is `NetworkRefused`; `os/exec`, `syscall`, `unsafe`, `plugin`, `C`, `runtime/cgo`, `golang.org/x/sys/…` is `ImportRefused` |
| One toolchain | the image's fleet-pinned Go (`GOTOOLCHAIN=local`) |
| No ambient input | the program runs with an empty environment (`TZ=UTC`, `LANG=C`), no stdin, an empty working directory |

## Compiler service

`pangea-go-compiler` serves the Ruby compiler's contract: `POST /compile` returns `{terraform_json, template_count, errors}`.
The request adds `files` (path to text) and `template_path` (the entry).
A refusal is `{"error": {"kind", "message"}}` with status 400 (request), 422 (template) or 500.

| Kind | When |
|---|---|
| `RequestInvalid` / `NotAModule` | bad path, too large, no `go.mod` |
| `NetworkRefused` / `ImportRefused` | the import policy above |
| `BuildFailed` | `go list` or `go build` failed (output included) |
| `TimedOut` | past `-build-timeout` (120s) or `-run-timeout` (30s) |
| `MemoryExceeded` | past `-memory-bytes` (1 GiB): address-space limit on Linux, `GOMEMLIMIT` everywhere. The Go runtime reserves address space at start, so a bound far below 1 GiB refuses every template |
| `RunFailed` / `OutputTooLarge` / `OutputInvalid` | non-zero exit, past `-max-output-bytes` (16 MiB), stdout not one JSON object |
| `Nondeterministic` | two runs printed different JSON |

<details><summary>Flags and environment</summary>

| Flag | Env | Default |
|---|---|---|
| `-listen` | `PANGEA_GO_LISTEN` | `:3000` |
| `-go` | `PANGEA_GO_BIN` | `go` on `PATH` (the image sets the pinned toolchain) |
| `-cache-dir` / `-work-dir` | `PANGEA_GO_CACHE_DIR` / `PANGEA_GO_WORK_DIR` | under `$TMPDIR` |
| `-max-concurrent` | `PANGEA_GO_MAX_CONCURRENT` | 2 |
| `-build-timeout` / `-run-timeout` | `PANGEA_GO_BUILD_TIMEOUT` / `PANGEA_GO_RUN_TIMEOUT` | 120s / 30s |
| `-memory-bytes` | `PANGEA_GO_MEMORY_BYTES` | 1073741824 |
| `-max-output-bytes` / `-max-request-bytes` | `PANGEA_GO_MAX_OUTPUT_BYTES` / `PANGEA_GO_MAX_REQUEST_BYTES` | 16 MiB / 32 MiB |
| `-determinism-runs` | `PANGEA_GO_DETERMINISM_RUNS` | 2 (1 turns the check off) |

The image (`dockerImage-go-compiler-<arch>`) sets `PANGEA_GO_BIN` and `TMPDIR=/tmp`; mount a writable `emptyDir` at `/tmp`.
</details>

## Operator configuration

```yaml
dialects:
  go:
    backend_url: http://pangea-go-compiler:3000
    timeout_secs: 180
```

Env tier: `PANGEA_GO_COMPILER_URL`, `PANGEA_GO_COMPILER_TIMEOUT_SECS`.
An unreachable compiler is transient (`CompilerUnreachable`, requeued); a refusal is a compile failure of that template.

## Detection (`dialect: auto`)

| Bundle | Resolves |
|---|---|
| a top-level `.tf` in the entry directory | `hcl` (unchanged; wins over `go.mod`) |
| `go.mod` in the entry directory | `go` |
| entrypoint `*.go`, or a git entry that is a directory with `go.mod` and no `.tf` | `go` |
| `.go` files with no `go.mod` | ignored, as before |
| a single text body (`inline`, `configMapRef`, `secretRef`) | never `go`; declaring `dialect: go` on one is `SourceMalformed` |

## Later rungs

- Typed per-provider constructors generated from provider schemas (`aws.IamRole{Name: …}`), replacing `Attrs`.
- A tagged release of `go/pangea` so authors `require` a version instead of a `replace`.
- Network isolation by namespace at run time, beside the import policy.
- A Deployment for the compiler in the helmworks chart.
