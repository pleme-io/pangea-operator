package main

import (
	"bytes"
	"context"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

var cacheDir string

func TestMain(m *testing.M) {
	if len(os.Args) > 1 && os.Args[1] == boundedVerb {
		runBounded(os.Args[2:])
		return
	}
	dir, err := os.MkdirTemp("", "pangea-go-compiler-cache")
	if err != nil {
		panic(err)
	}
	cacheDir = dir
	code := m.Run()
	os.RemoveAll(dir)
	os.Exit(code)
}

func compiler(t *testing.T, tune func(*Limits)) *Compiler {
	t.Helper()
	goBin, err := exec.LookPath("go")
	if err != nil {
		t.Fatalf("the tests need the pinned go toolchain on PATH: %v", err)
	}
	self, err := os.Executable()
	if err != nil {
		t.Fatal(err)
	}
	l := Limits{
		BuildTimeout:    5 * time.Minute,
		RunTimeout:      30 * time.Second,
		MemoryBytes:     1 << 30,
		MaxOutputBytes:  16 << 20,
		MaxRequestBytes: 32 << 20,
		DeterminismRuns: 2,
	}
	if tune != nil {
		tune(&l)
	}
	return &Compiler{GoBin: goBin, CacheDir: cacheDir, WorkRoot: t.TempDir(), Self: self, Limits: l}
}

func copyTree(t *testing.T, from, to string) {
	t.Helper()
	files, err := readModule(from)
	if err != nil {
		t.Fatal(err)
	}
	for rel, body := range files {
		dst := filepath.Join(to, filepath.FromSlash(rel))
		if err := os.MkdirAll(filepath.Dir(dst), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(dst, []byte(body), 0o644); err != nil {
			t.Fatal(err)
		}
	}
}

func exampleModule(t *testing.T) map[string]string {
	t.Helper()
	root := t.TempDir()
	mod := filepath.Join(root, "examples", "go-dialect", "go")
	copyTree(t, filepath.Join("..", "examples", "go-dialect", "go"), mod)
	copyTree(t, filepath.Join("..", "go", "pangea"), filepath.Join(root, "go", "pangea"))
	goBin, _ := exec.LookPath("go")
	cmd := exec.Command(goBin, "mod", "vendor")
	cmd.Dir = mod
	cmd.Env = append(os.Environ(),
		"GOFLAGS=-mod=mod", "GOPROXY=off", "GOSUMDB=off", "GOWORK=off", "GOTOOLCHAIN=local",
		"GOCACHE="+cacheDir, "HOME="+root, "GOPATH="+filepath.Join(root, "gopath"))
	if out, err := cmd.CombinedOutput(); err != nil {
		t.Fatalf("go mod vendor: %v\n%s", err, out)
	}
	files, err := readModule(mod)
	if err != nil {
		t.Fatal(err)
	}
	if _, ok := files["vendor/modules.txt"]; !ok {
		t.Fatal("the example vendored nothing")
	}
	return files
}

func single(main string) map[string]string {
	return map[string]string{"go.mod": "module example.com/t\n\ngo 1.26.0\n", "main.go": main}
}

func expectRefusal(t *testing.T, c *Compiler, files map[string]string, want Kind) *Refusal {
	t.Helper()
	out, ref := c.Compile(context.Background(), &Request{TemplatePath: "main.go", Files: files})
	if ref == nil {
		t.Fatalf("compiled, want %s refusal; output %s", want, out)
	}
	if ref.Kind != want {
		t.Fatalf("refused %s (%s), want %s", ref.Kind, ref.Message, want)
	}
	return ref
}

func TestTheExampleCompilesToTheCommittedTerraformJSON(t *testing.T) {
	want, err := os.ReadFile(filepath.Join("..", "examples", "go-dialect", "expected.tf.json"))
	if err != nil {
		t.Fatal(err)
	}
	out, ref := compiler(t, nil).Compile(context.Background(), &Request{TemplatePath: "main.go", Files: exampleModule(t)})
	if ref != nil {
		t.Fatal(ref)
	}
	if out != strings.TrimSpace(string(want)) {
		t.Fatalf("got\n%s\nwant\n%s", out, want)
	}
}

func TestCompilingTheSameTemplateTwiceIsByteIdentical(t *testing.T) {
	files := exampleModule(t)
	c := compiler(t, func(l *Limits) { l.DeterminismRuns = 1 })
	first, ref := c.Compile(context.Background(), &Request{TemplatePath: "main.go", Files: files})
	if ref != nil {
		t.Fatal(ref)
	}
	second, ref := compiler(t, func(l *Limits) { l.DeterminismRuns = 1 }).Compile(context.Background(), &Request{TemplatePath: "main.go", Files: files})
	if ref != nil {
		t.Fatal(ref)
	}
	if first != second {
		t.Fatalf("two compiles differ:\n%s\n%s", first, second)
	}
}

func TestATemplateThatReachesForTheNetworkIsRefused(t *testing.T) {
	ref := expectRefusal(t, compiler(t, nil), single(`package main

import (
	"fmt"
	"net/http"
)

func main() {
	resp, err := http.Get("http://169.254.169.254/latest/meta-data/")
	fmt.Println(resp, err)
}
`), NetworkRefused)
	if !strings.Contains(ref.Message, "net/http") {
		t.Fatal(ref.Message)
	}
	expectRefusal(t, compiler(t, nil), single(`package main

import "net"

func main() { net.Dial("tcp", "example.com:80") }
`), NetworkRefused)
	expectRefusal(t, compiler(t, nil), single(`package main

import "os/exec"

func main() { exec.Command("curl", "example.com").Run() }
`), ImportRefused)
}

func TestATemplatePastTheRunBoundIsRefused(t *testing.T) {
	c := compiler(t, func(l *Limits) { l.RunTimeout = 2 * time.Second })
	started := time.Now()
	ref := expectRefusal(t, c, single("package main\n\nfunc main() {\n\tfor {\n\t}\n}\n"), TimedOut)
	if !strings.Contains(ref.Message, "run bound") {
		t.Fatal(ref.Message)
	}
	if time.Since(started) > 4*time.Minute {
		t.Fatal("the run bound did not stop the template")
	}
}

func TestATemplatePastTheMemoryBoundIsRefused(t *testing.T) {
	if !memoryBoundEnforced {
		t.Skip("the address-space bound is enforced on Linux only")
	}
	c := compiler(t, func(l *Limits) { l.MemoryBytes = 1 << 30 })
	expectRefusal(t, c, single(`package main

import "fmt"

func main() {
	b := make([]byte, 3<<30)
	for i := range b {
		b[i] = 1
	}
	fmt.Println("{}", len(b))
}
`), MemoryExceeded)
}

func TestAnOutputThatChangesBetweenRunsIsRefused(t *testing.T) {
	expectRefusal(t, compiler(t, nil), single(`package main

import (
	"fmt"
	"time"
)

func main() { fmt.Printf("{\"locals\":{\"now\":%d}}\n", time.Now().UnixNano()) }
`), Nondeterministic)
}

func TestAnOutputThatIsNotATerraformObjectIsRefused(t *testing.T) {
	for _, body := range []string{`[1, 2]`, `not json`, `{} {}`} {
		expectRefusal(t, compiler(t, nil), single("package main\n\nimport \"fmt\"\n\nfunc main() { fmt.Print(`"+body+"`) }\n"), OutputInvalid)
	}
}

func TestABuildErrorIsBuildFailed(t *testing.T) {
	ref := expectRefusal(t, compiler(t, nil), single("package main\n\nfunc main() { undefined() }\n"), BuildFailed)
	if !strings.Contains(ref.Message, "undefined") {
		t.Fatal(ref.Message)
	}
}

func TestMalformedRequestsAreRefusedBeforeAnyBuild(t *testing.T) {
	c := compiler(t, nil)
	expectRefusal(t, c, map[string]string{"main.go": "package main"}, NotAModule)
	files := single("package main\n\nfunc main() {}\n")
	files["../escape.go"] = "package main"
	expectRefusal(t, c, files, RequestInvalid)
	files = single("package main\n\nfunc main() {}\n")
	files["/abs.go"] = "package main"
	expectRefusal(t, c, files, RequestInvalid)
	c.Limits.MaxRequestBytes = 10
	expectRefusal(t, c, single("package main\n\nfunc main() {}\n"), RequestInvalid)
}

func TestABoundBelowTheGoRuntimeReservationIsReportedAsMemory(t *testing.T) {
	if !memoryBoundEnforced {
		t.Skip("the address-space bound is enforced on Linux only")
	}
	c := compiler(t, func(l *Limits) { l.MemoryBytes = 64 << 20 })
	ref := expectRefusal(t, c, single("package main\n\nimport \"fmt\"\n\nfunc main() { fmt.Println(`{}`) }\n"), MemoryExceeded)
	if !strings.Contains(ref.Message, "memory bound") {
		t.Fatal(ref.Message)
	}
}

func TestTheHTTPContractMatchesTheRubyCompiler(t *testing.T) {
	c := compiler(t, nil)
	srv := httptest.NewServer(handler(c, make(chan struct{}, 1), "test"))
	defer srv.Close()
	post := func(files map[string]string) (int, map[string]any) {
		body, _ := json.Marshal(map[string]any{"template_path": "main.go", "files": files, "variables": map[string]any{}})
		resp, err := http.Post(srv.URL+"/compile", "application/json", bytes.NewReader(body))
		if err != nil {
			t.Fatal(err)
		}
		defer resp.Body.Close()
		var v map[string]any
		if err := json.NewDecoder(resp.Body).Decode(&v); err != nil {
			t.Fatal(err)
		}
		return resp.StatusCode, v
	}
	status, v := post(single("package main\n\nimport \"fmt\"\n\nfunc main() { fmt.Println(`{\"output\":{\"x\":{\"value\":1}}}`) }\n"))
	if status != http.StatusOK || v["terraform_json"] != `{"output":{"x":{"value":1}}}` || v["template_count"] != float64(1) {
		t.Fatalf("%d %v", status, v)
	}
	status, v = post(single("package main\n\nimport \"net\"\n\nfunc main() { net.Dial(\"tcp\", \"x:1\") }\n"))
	if status != http.StatusUnprocessableEntity || v["error"].(map[string]any)["kind"] != string(NetworkRefused) {
		t.Fatalf("%d %v", status, v)
	}
	resp, err := http.Get(srv.URL + "/v1/architectures?gem=x")
	if err != nil {
		t.Fatal(err)
	}
	resp.Body.Close()
	if resp.StatusCode != http.StatusNotImplemented {
		t.Fatalf("%d", resp.StatusCode)
	}
}
