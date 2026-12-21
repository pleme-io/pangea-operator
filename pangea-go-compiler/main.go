package main

import (
	"context"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"log"
	"net/http"
	"os"
	"os/exec"
	"path/filepath"
	"strconv"
	"strings"
	"time"
)

func envOr(key, def string) string {
	if v := os.Getenv(key); v != "" {
		return v
	}
	return def
}

func envDuration(key string, def time.Duration) time.Duration {
	if v := os.Getenv(key); v != "" {
		if d, err := time.ParseDuration(v); err == nil {
			return d
		}
	}
	return def
}

func envInt(key string, def int64) int64 {
	if v := os.Getenv(key); v != "" {
		if n, err := strconv.ParseInt(v, 10, 64); err == nil {
			return n
		}
	}
	return def
}

type Config struct {
	Listen        string
	GoBin         string
	CacheDir      string
	WorkRoot      string
	MaxConcurrent int
	Limits        Limits
	Network       Network
	ImportPolicy  ImportPolicy
}

func parseConfig(args []string) (Config, error) {
	fs := flag.NewFlagSet("pangea-go-compiler", flag.ContinueOnError)
	var c Config
	var mem int64
	fs.StringVar(&c.Listen, "listen", envOr("PANGEA_GO_LISTEN", ":3000"), "address to serve /compile on")
	fs.StringVar(&c.GoBin, "go", envOr("PANGEA_GO_BIN", "go"), "go binary of the pinned toolchain")
	fs.StringVar(&c.CacheDir, "cache-dir", envOr("PANGEA_GO_CACHE_DIR", filepath.Join(os.TempDir(), "pangea-go-compiler", "cache")), "GOCACHE shared by every compile")
	fs.StringVar(&c.WorkRoot, "work-dir", envOr("PANGEA_GO_WORK_DIR", filepath.Join(os.TempDir(), "pangea-go-compiler", "work")), "scratch root for one directory per compile")
	fs.IntVar(&c.MaxConcurrent, "max-concurrent", int(envInt("PANGEA_GO_MAX_CONCURRENT", 2)), "compiles run at once; the rest wait")
	fs.DurationVar(&c.Limits.BuildTimeout, "build-timeout", envDuration("PANGEA_GO_BUILD_TIMEOUT", 120*time.Second), "wall-time bound on go list and go build")
	fs.DurationVar(&c.Limits.RunTimeout, "run-timeout", envDuration("PANGEA_GO_RUN_TIMEOUT", 30*time.Second), "wall-time bound on one run of the template")
	fs.Int64Var(&mem, "memory-bytes", envInt("PANGEA_GO_MEMORY_BYTES", 1<<30), "address-space bound on the template (Linux) and its GOMEMLIMIT")
	fs.Int64Var(&c.Limits.MaxOutputBytes, "max-output-bytes", envInt("PANGEA_GO_MAX_OUTPUT_BYTES", 16<<20), "bound on the template's stdout")
	fs.Int64Var(&c.Limits.MaxRequestBytes, "max-request-bytes", envInt("PANGEA_GO_MAX_REQUEST_BYTES", 32<<20), "bound on the files of one request")
	fs.IntVar(&c.Limits.DeterminismRuns, "determinism-runs", int(envInt("PANGEA_GO_DETERMINISM_RUNS", 2)), "times the template runs; outputs must match byte for byte (1 turns the check off)")
	network := fs.String("network", envOr("PANGEA_GO_NETWORK", string(defaultNetwork)), "namespace: go list, go build and every run sit in an empty network namespace (Linux); policy-only: the import policy alone")
	imports := fs.String("import-policy", envOr("PANGEA_GO_IMPORT_POLICY", string(ImportPolicyEnforce)), "enforce: refuse network and host imports before the build; off: skip the check")
	if err := fs.Parse(args); err != nil {
		return c, err
	}
	c.Network, c.ImportPolicy = Network(*network), ImportPolicy(*imports)
	if c.Network != NetworkNamespace && c.Network != NetworkPolicyOnly {
		return c, fmt.Errorf("-network %q: want %s or %s", c.Network, NetworkNamespace, NetworkPolicyOnly)
	}
	if !networkSupported(c.Network) {
		return c, fmt.Errorf("-network %s needs Linux network namespaces; this platform runs %s", c.Network, NetworkPolicyOnly)
	}
	if c.ImportPolicy != ImportPolicyEnforce && c.ImportPolicy != ImportPolicyOff {
		return c, fmt.Errorf("-import-policy %q: want %s or %s", c.ImportPolicy, ImportPolicyEnforce, ImportPolicyOff)
	}
	if mem < 0 || c.MaxConcurrent < 1 || c.Limits.BuildTimeout <= 0 || c.Limits.RunTimeout <= 0 || c.Limits.MaxOutputBytes <= 0 || c.Limits.MaxRequestBytes <= 0 {
		return c, errors.New("bounds must be positive")
	}
	c.Limits.MemoryBytes = uint64(mem)
	return c, nil
}

func newCompiler(c Config) (*Compiler, error) {
	goBin, err := exec.LookPath(c.GoBin)
	if err != nil {
		return nil, fmt.Errorf("go toolchain %q: %w", c.GoBin, err)
	}
	goBin, err = filepath.Abs(goBin)
	if err != nil {
		return nil, err
	}
	self, err := os.Executable()
	if err != nil {
		return nil, err
	}
	for _, d := range []string{c.CacheDir, c.WorkRoot} {
		if err := os.MkdirAll(d, 0o755); err != nil {
			return nil, err
		}
	}
	return &Compiler{GoBin: goBin, CacheDir: c.CacheDir, WorkRoot: c.WorkRoot, Self: self, Limits: c.Limits, Network: c.Network, ImportPolicy: c.ImportPolicy}, nil
}

type compileResponse struct {
	TerraformJSON string   `json:"terraform_json"`
	TemplateCount int      `json:"template_count"`
	Errors        []string `json:"errors"`
}

type refusalResponse struct {
	Error  *Refusal `json:"error"`
	Errors []string `json:"errors"`
}

func writeJSON(w http.ResponseWriter, status int, v any) {
	w.Header().Set("Content-Type", "application/json")
	w.WriteHeader(status)
	_ = json.NewEncoder(w).Encode(v)
}

func refusalStatus(k Kind) int {
	switch k {
	case RequestInvalid, NotAModule:
		return http.StatusBadRequest
	case Internal, SandboxUnavailable:
		return http.StatusInternalServerError
	default:
		return http.StatusUnprocessableEntity
	}
}

func handler(c *Compiler, slots chan struct{}, version string) http.Handler {
	mux := http.NewServeMux()
	mux.HandleFunc("GET /health", func(w http.ResponseWriter, _ *http.Request) {
		writeJSON(w, http.StatusOK, map[string]any{"status": "ok", "go": version, "memory_bound_enforced": memoryBoundEnforced, "network": c.network(), "import_policy": c.ImportPolicy})
	})
	mux.HandleFunc("POST /compile", func(w http.ResponseWriter, r *http.Request) {
		body := http.MaxBytesReader(w, r.Body, c.Limits.MaxRequestBytes*2+(1<<20))
		var req Request
		dec := json.NewDecoder(body)
		if err := dec.Decode(&req); err != nil {
			ref := refuse(RequestInvalid, "body is not a compile request: %v", err)
			writeJSON(w, refusalStatus(ref.Kind), refusalResponse{Error: ref, Errors: []string{ref.Error()}})
			return
		}
		select {
		case slots <- struct{}{}:
			defer func() { <-slots }()
		case <-r.Context().Done():
			return
		}
		out, ref := c.Compile(r.Context(), &req)
		if ref != nil {
			log.Printf("compile refused: %s", ref.Kind)
			writeJSON(w, refusalStatus(ref.Kind), refusalResponse{Error: ref, Errors: []string{ref.Error()}})
			return
		}
		writeJSON(w, http.StatusOK, compileResponse{TerraformJSON: out, TemplateCount: 1, Errors: []string{}})
	})
	mux.HandleFunc("/", func(w http.ResponseWriter, r *http.Request) {
		ref := refuse(RequestInvalid, "%s %s is not served; the go compiler serves POST /compile and GET /health", r.Method, r.URL.Path)
		writeJSON(w, http.StatusNotImplemented, refusalResponse{Error: ref, Errors: []string{ref.Error()}})
	})
	return mux
}

func toolchainVersion(goBin string) string {
	out, err := exec.Command(goBin, "env", "GOVERSION").Output()
	if err != nil {
		return "unknown"
	}
	return strings.TrimSpace(string(out))
}

func main() {
	if len(os.Args) > 1 && os.Args[1] == boundedVerb {
		runBounded(os.Args[2:])
		return
	}
	if len(os.Args) > 1 && os.Args[1] == "compile" {
		os.Exit(compileOnce(os.Args[2:]))
	}
	cfg, err := parseConfig(os.Args[1:])
	if err != nil {
		log.Fatal(err)
	}
	c, err := newCompiler(cfg)
	if err != nil {
		log.Fatal(err)
	}
	version := toolchainVersion(c.GoBin)
	srv := &http.Server{
		Addr:              cfg.Listen,
		Handler:           handler(c, make(chan struct{}, cfg.MaxConcurrent), version),
		ReadHeaderTimeout: 10 * time.Second,
	}
	log.Printf("pangea-go-compiler on %s, %s, memory bound enforced: %v", cfg.Listen, version, memoryBoundEnforced)
	if err := srv.ListenAndServe(); err != nil && !errors.Is(err, http.ErrServerClosed) {
		log.Fatal(err)
	}
}

func readModule(dir string) (map[string]string, error) {
	files := map[string]string{}
	err := filepath.WalkDir(dir, func(p string, d os.DirEntry, err error) error {
		if err != nil {
			return err
		}
		if d.IsDir() {
			if p != dir && strings.HasPrefix(d.Name(), ".") {
				return filepath.SkipDir
			}
			return nil
		}
		rel, err := filepath.Rel(dir, p)
		if err != nil {
			return err
		}
		b, err := os.ReadFile(p)
		if err != nil {
			return err
		}
		files[filepath.ToSlash(rel)] = string(b)
		return nil
	})
	return files, err
}

func compileOnce(args []string) int {
	if len(args) < 1 {
		fmt.Fprintln(os.Stderr, "usage: pangea-go-compiler compile [flags] <module-dir>")
		return 2
	}
	dir := args[len(args)-1]
	cfg, err := parseConfig(args[:len(args)-1])
	if err != nil {
		fmt.Fprintln(os.Stderr, err)
		return 2
	}
	c, err := newCompiler(cfg)
	if err != nil {
		fmt.Fprintln(os.Stderr, err)
		return 2
	}
	files, err := readModule(dir)
	if err != nil {
		fmt.Fprintln(os.Stderr, err)
		return 2
	}
	out, ref := c.Compile(context.Background(), &Request{TemplatePath: "main.go", Files: files})
	if ref != nil {
		fmt.Fprintln(os.Stderr, ref.Error())
		return 1
	}
	fmt.Println(out)
	return 0
}
