package main

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"os/exec"
	"path"
	"path/filepath"
	"sort"
	"strings"
	"syscall"
	"time"
)

type Kind string

const (
	RequestInvalid     Kind = "RequestInvalid"
	NotAModule         Kind = "NotAModule"
	NetworkRefused     Kind = "NetworkRefused"
	ImportRefused      Kind = "ImportRefused"
	BuildFailed        Kind = "BuildFailed"
	TimedOut           Kind = "TimedOut"
	MemoryExceeded     Kind = "MemoryExceeded"
	RunFailed          Kind = "RunFailed"
	OutputTooLarge     Kind = "OutputTooLarge"
	OutputInvalid      Kind = "OutputInvalid"
	Nondeterministic   Kind = "Nondeterministic"
	SandboxUnavailable Kind = "SandboxUnavailable"
	Internal           Kind = "Internal"
)

type Network string

const (
	NetworkNamespace  Network = "namespace"
	NetworkPolicyOnly Network = "policy-only"
)

type ImportPolicy string

const (
	ImportPolicyEnforce ImportPolicy = "enforce"
	ImportPolicyOff     ImportPolicy = "off"
)

type Refusal struct {
	Kind    Kind   `json:"kind"`
	Message string `json:"message"`
}

func (r *Refusal) Error() string { return string(r.Kind) + ": " + r.Message }

func refuse(k Kind, format string, args ...any) *Refusal {
	return &Refusal{Kind: k, Message: fmt.Sprintf(format, args...)}
}

type Request struct {
	TemplatePath string                     `json:"template_path"`
	Files        map[string]string          `json:"files"`
	Variables    map[string]json.RawMessage `json:"variables,omitempty"`
}

type Limits struct {
	BuildTimeout    time.Duration
	RunTimeout      time.Duration
	MemoryBytes     uint64
	MaxOutputBytes  int64
	MaxRequestBytes int64
	DeterminismRuns int
}

type Compiler struct {
	GoBin        string
	CacheDir     string
	WorkRoot     string
	Self         string
	Limits       Limits
	Network      Network
	ImportPolicy ImportPolicy
}

func (c *Compiler) network() Network {
	if c.Network == "" {
		return defaultNetwork
	}
	return c.Network
}

func (c *Compiler) procAttr() *syscall.SysProcAttr {
	attr := &syscall.SysProcAttr{Setpgid: true}
	isolate(attr, c.network())
	return attr
}

func (c *Compiler) sandboxRefusal(stage string, err error) *Refusal {
	return refuse(SandboxUnavailable, "%s could not start in a network namespace (%v); the kernel or the pod's security profile refuses unprivileged user and network namespaces. Allow them, or set -network policy-only (PANGEA_GO_NETWORK) to rely on the import policy alone", stage, err)
}

func startFailed(err error) bool {
	var ee *exec.ExitError
	return err != nil && !errors.As(err, &ee)
}

var networkImports = map[string]bool{
	"net":           true,
	"crypto/tls":    true,
	"net/http":      true,
	"net/rpc":       true,
	"net/smtp":      true,
	"net/textproto": true,
	"log/syslog":    true,
}

var networkPrefixes = []string{"net/http/", "net/rpc/", "golang.org/x/net/"}

var refusedImports = map[string]bool{
	"os/exec":     true,
	"syscall":     true,
	"plugin":      true,
	"unsafe":      true,
	"C":           true,
	"runtime/cgo": true,
}

var refusedPrefixes = []string{"golang.org/x/sys/"}

func classify(imp string) (Kind, bool) {
	if networkImports[imp] {
		return NetworkRefused, true
	}
	for _, p := range networkPrefixes {
		if strings.HasPrefix(imp, p) {
			return NetworkRefused, true
		}
	}
	if refusedImports[imp] {
		return ImportRefused, true
	}
	for _, p := range refusedPrefixes {
		if strings.HasPrefix(imp, p) {
			return ImportRefused, true
		}
	}
	return "", false
}

func cleanRel(p string) (string, bool) {
	if p == "" || strings.Contains(p, "\\") || strings.HasPrefix(p, "/") {
		return "", false
	}
	c := path.Clean(p)
	if c == "." || c == ".." || strings.HasPrefix(c, "../") {
		return "", false
	}
	return c, true
}

func (c *Compiler) validate(req *Request) *Refusal {
	if len(req.Files) == 0 {
		return refuse(RequestInvalid, "files is empty")
	}
	if _, ok := req.Files["go.mod"]; !ok {
		return refuse(NotAModule, "files carry no go.mod at the module root")
	}
	if req.TemplatePath != "" {
		tp, ok := cleanRel(req.TemplatePath)
		if !ok || strings.Contains(tp, "/") || !strings.HasSuffix(tp, ".go") {
			return refuse(RequestInvalid, "template_path %q must name a .go file at the module root", req.TemplatePath)
		}
		if _, ok := req.Files[tp]; !ok {
			return refuse(RequestInvalid, "template_path %q is not among files", req.TemplatePath)
		}
	}
	var total int64
	for p, body := range req.Files {
		if _, ok := cleanRel(p); !ok {
			return refuse(RequestInvalid, "file path %q is not a clean relative path", p)
		}
		total += int64(len(body))
	}
	if total > c.Limits.MaxRequestBytes {
		return refuse(RequestInvalid, "files total %d bytes, over the %d byte bound", total, c.Limits.MaxRequestBytes)
	}
	return nil
}

func (c *Compiler) env(work string) []string {
	return []string{
		"PATH=" + filepath.Dir(c.GoBin),
		"HOME=" + filepath.Join(work, "home"),
		"TMPDIR=" + filepath.Join(work, "tmp"),
		"GOCACHE=" + c.CacheDir,
		"GOPATH=" + filepath.Join(work, "gopath"),
		"GOMODCACHE=" + filepath.Join(work, "gopath", "pkg", "mod"),
		"GOFLAGS=-mod=vendor",
		"GOPROXY=off",
		"GOSUMDB=off",
		"GOTOOLCHAIN=local",
		"GOWORK=off",
		"GOENV=off",
		"GOTELEMETRY=off",
		"CGO_ENABLED=0",
	}
}

func (c *Compiler) Compile(ctx context.Context, req *Request) (string, *Refusal) {
	if r := c.validate(req); r != nil {
		return "", r
	}
	work, err := os.MkdirTemp(c.WorkRoot, "compile-")
	if err != nil {
		return "", refuse(Internal, "scratch: %v", err)
	}
	defer os.RemoveAll(work)
	src := filepath.Join(work, "src")
	for _, d := range []string{src, filepath.Join(work, "home"), filepath.Join(work, "tmp"), filepath.Join(work, "run"), filepath.Join(work, "bin")} {
		if err := os.MkdirAll(d, 0o755); err != nil {
			return "", refuse(Internal, "scratch: %v", err)
		}
	}
	names := make([]string, 0, len(req.Files))
	for p := range req.Files {
		names = append(names, p)
	}
	sort.Strings(names)
	for _, p := range names {
		rel, _ := cleanRel(p)
		dst := filepath.Join(src, filepath.FromSlash(rel))
		if err := os.MkdirAll(filepath.Dir(dst), 0o755); err != nil {
			return "", refuse(Internal, "write %s: %v", p, err)
		}
		if err := os.WriteFile(dst, []byte(req.Files[p]), 0o644); err != nil {
			return "", refuse(Internal, "write %s: %v", p, err)
		}
	}
	env := c.env(work)
	if r := c.policy(ctx, src, env); r != nil {
		return "", r
	}
	bin := filepath.Join(work, "bin", "template")
	if r := c.build(ctx, src, bin, env); r != nil {
		return "", r
	}
	runs := c.Limits.DeterminismRuns
	if runs < 1 {
		runs = 1
	}
	var first string
	for i := 0; i < runs; i++ {
		out, r := c.run(ctx, bin, filepath.Join(work, "run"))
		if r != nil {
			return "", r
		}
		canon, r := canonical(out)
		if r != nil {
			return "", r
		}
		if i == 0 {
			first = canon
		} else if canon != first {
			return "", refuse(Nondeterministic, "run %d printed different Terraform JSON than run 1; a template must not read the clock, randomness, the environment or map order into its output", i+1)
		}
	}
	return first, nil
}

func (c *Compiler) goCmd(ctx context.Context, dir string, env []string, args ...string) ([]byte, error) {
	cmd := exec.CommandContext(ctx, c.GoBin, args...)
	cmd.Dir = dir
	cmd.Env = env
	cmd.SysProcAttr = c.procAttr()
	cmd.Cancel = func() error { return syscall.Kill(-cmd.Process.Pid, syscall.SIGKILL) }
	cmd.WaitDelay = 5 * time.Second
	var out bytes.Buffer
	cmd.Stdout = &out
	cmd.Stderr = &out
	err := cmd.Run()
	return out.Bytes(), err
}

type listed struct {
	ImportPath string
	Standard   bool
	Imports    []string
}

func (c *Compiler) policy(ctx context.Context, src string, env []string) *Refusal {
	ctx, cancel := context.WithTimeout(ctx, c.Limits.BuildTimeout)
	defer cancel()
	out, err := c.goCmd(ctx, src, env, "list", "-deps", "-json=ImportPath,Standard,Imports", ".")
	if c.network() == NetworkNamespace && startFailed(err) {
		return c.sandboxRefusal("go list", err)
	}
	if ctx.Err() == context.DeadlineExceeded {
		return refuse(TimedOut, "go list exceeded the %s build bound", c.Limits.BuildTimeout)
	}
	if err != nil {
		return refuse(BuildFailed, "go list: %s", clip(out))
	}
	dec := json.NewDecoder(bytes.NewReader(out))
	for {
		var p listed
		if err := dec.Decode(&p); err == io.EOF {
			return nil
		} else if err != nil {
			return refuse(Internal, "decode go list: %v", err)
		}
		if p.Standard || c.ImportPolicy == ImportPolicyOff {
			continue
		}
		for _, imp := range p.Imports {
			if k, bad := classify(imp); bad {
				return refuse(k, "package %s imports %s; a template is a pure function from source to Terraform JSON and may not reach the network, the host or the runtime's unsafe surface", p.ImportPath, imp)
			}
		}
	}
}

func (c *Compiler) build(ctx context.Context, src, bin string, env []string) *Refusal {
	ctx, cancel := context.WithTimeout(ctx, c.Limits.BuildTimeout)
	defer cancel()
	out, err := c.goCmd(ctx, src, env, "build", "-trimpath", "-buildvcs=false", "-o", bin, ".")
	if c.network() == NetworkNamespace && startFailed(err) {
		return c.sandboxRefusal("go build", err)
	}
	if ctx.Err() == context.DeadlineExceeded {
		return refuse(TimedOut, "go build exceeded the %s build bound", c.Limits.BuildTimeout)
	}
	if err != nil {
		return refuse(BuildFailed, "go build: %s", clip(out))
	}
	return nil
}

type capped struct {
	buf   bytes.Buffer
	limit int64
	over  bool
}

func (w *capped) Write(p []byte) (int, error) {
	room := w.limit - int64(w.buf.Len())
	if int64(len(p)) > room {
		w.over = true
		if room > 0 {
			w.buf.Write(p[:room])
		}
		return 0, errors.New("output bound exceeded")
	}
	return w.buf.Write(p)
}

func (c *Compiler) run(ctx context.Context, bin, dir string) ([]byte, *Refusal) {
	ctx, cancel := context.WithTimeout(ctx, c.Limits.RunTimeout)
	defer cancel()
	cmd := exec.CommandContext(ctx, c.Self, boundedVerb, fmt.Sprint(c.Limits.MemoryBytes), bin)
	cmd.Dir = dir
	cmd.Env = []string{
		"PATH=",
		"HOME=" + dir,
		"TMPDIR=" + dir,
		"TZ=UTC",
		"LANG=C",
		fmt.Sprintf("GOMEMLIMIT=%d", c.Limits.MemoryBytes),
		"GOMAXPROCS=1",
	}
	cmd.Stdin = nil
	cmd.SysProcAttr = c.procAttr()
	cmd.Cancel = func() error { return syscall.Kill(-cmd.Process.Pid, syscall.SIGKILL) }
	cmd.WaitDelay = 2 * time.Second
	stdout := &capped{limit: c.Limits.MaxOutputBytes}
	stderr := &capped{limit: 64 << 10}
	cmd.Stdout = stdout
	cmd.Stderr = stderr
	err := cmd.Run()
	if c.network() == NetworkNamespace && startFailed(err) {
		return nil, c.sandboxRefusal("the template", err)
	}
	if ctx.Err() == context.DeadlineExceeded {
		return nil, refuse(TimedOut, "the template ran past the %s run bound", c.Limits.RunTimeout)
	}
	if stdout.over {
		return nil, refuse(OutputTooLarge, "the template printed more than %d bytes", c.Limits.MaxOutputBytes)
	}
	if err != nil {
		msg := stderr.buf.String()
		if c.network() == NetworkNamespace && strings.Contains(msg, "network is unreachable") {
			return nil, refuse(NetworkRefused, "the template tried to reach the network and the kernel refused it: it runs in an empty network namespace: %s", clip([]byte(msg)))
		}
		if strings.Contains(msg, "out of memory") || strings.Contains(msg, "cannot allocate memory") || strings.Contains(msg, "failed to reserve") || strings.Contains(msg, "cannot reserve") {
			return nil, refuse(MemoryExceeded, "the template exceeded the %d byte memory bound: %s", c.Limits.MemoryBytes, clip([]byte(msg)))
		}
		return nil, refuse(RunFailed, "the template exited with %v: %s", err, clip([]byte(msg)))
	}
	return stdout.buf.Bytes(), nil
}

func canonical(out []byte) (string, *Refusal) {
	dec := json.NewDecoder(bytes.NewReader(out))
	dec.UseNumber()
	var v any
	if err := dec.Decode(&v); err != nil {
		return "", refuse(OutputInvalid, "stdout is not JSON: %v", err)
	}
	if _, err := dec.Token(); err != io.EOF {
		return "", refuse(OutputInvalid, "stdout carries more than one JSON value")
	}
	if _, ok := v.(map[string]any); !ok {
		return "", refuse(OutputInvalid, "stdout is JSON but not an object; Terraform JSON is an object of block kinds")
	}
	var buf bytes.Buffer
	enc := json.NewEncoder(&buf)
	enc.SetEscapeHTML(false)
	if err := enc.Encode(v); err != nil {
		return "", refuse(Internal, "encode: %v", err)
	}
	return strings.TrimSuffix(buf.String(), "\n"), nil
}

func clip(b []byte) string {
	const max = 8 << 10
	s := strings.TrimSpace(string(b))
	if len(s) > max {
		return s[:max] + "…"
	}
	return s
}
