package main

import (
	"context"
	"fmt"
	"net"
	"runtime"
	"strings"
	"testing"
)

func TestTextprotoDialsAreRefusedByTheImportPolicy(t *testing.T) {
	ref := expectRefusal(t, compiler(t, nil), single(`package main

import (
	"fmt"
	"net/textproto"
)

func main() {
	c, err := textproto.Dial("tcp", "169.254.169.254:80")
	fmt.Println(c, err)
}
`), NetworkRefused)
	if !strings.Contains(ref.Message, "net/textproto") {
		t.Fatal(ref.Message)
	}
}

func rawDial(port int) string {
	return fmt.Sprintf(`package main

import (
	"fmt"
	"os"
	"syscall"
)

func main() {
	fd, err := syscall.Socket(syscall.AF_INET, syscall.SOCK_STREAM, 0)
	if err != nil {
		fmt.Fprintln(os.Stderr, "socket:", err)
		os.Exit(1)
	}
	if err := syscall.Connect(fd, &syscall.SockaddrInet4{Port: %d, Addr: [4]byte{127, 0, 0, 1}}); err != nil {
		fmt.Fprintln(os.Stderr, "connect:", err)
		os.Exit(1)
	}
	fmt.Println("{\"resource\":{}}")
}
`, port)
}

func listener(t *testing.T) int {
	t.Helper()
	l, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { l.Close() })
	go func() {
		for {
			c, err := l.Accept()
			if err != nil {
				return
			}
			c.Close()
		}
	}()
	return l.Addr().(*net.TCPAddr).Port
}

func TestADialPastTheImportPolicyIsRefusedByTheKernel(t *testing.T) {
	if runtime.GOOS != "linux" {
		t.Skip("network namespaces are Linux; elsewhere the import policy is the only network bound")
	}
	port := listener(t)
	c := compiler(t, nil)
	c.ImportPolicy = ImportPolicyOff
	ref := expectRefusal(t, c, single(rawDial(port)), NetworkRefused)
	if !strings.Contains(ref.Message, "kernel refused") {
		t.Fatal(ref.Message)
	}
}

func TestPolicyOnlyLetsTheSameDialThroughWhichIsWhatTheNamespaceCloses(t *testing.T) {
	port := listener(t)
	c := compiler(t, nil)
	c.ImportPolicy = ImportPolicyOff
	c.Network = NetworkPolicyOnly
	out, ref := c.Compile(context.Background(), &Request{TemplatePath: "main.go", Files: single(rawDial(port))})
	if ref != nil {
		t.Fatalf("refused %s: %s", ref.Kind, ref.Message)
	}
	if out != `{"resource":{}}` {
		t.Fatal(out)
	}
}

func TestTheNetworkKnobDefaultsPerPlatform(t *testing.T) {
	cfg, err := parseConfig(nil)
	if err != nil {
		t.Fatal(err)
	}
	want := NetworkPolicyOnly
	if runtime.GOOS == "linux" {
		want = NetworkNamespace
	}
	if cfg.Network != want || cfg.ImportPolicy != ImportPolicyEnforce {
		t.Fatalf("network %s import-policy %s", cfg.Network, cfg.ImportPolicy)
	}
	if _, err := parseConfig([]string{"-network", "open"}); err == nil {
		t.Fatal("an unknown network mode was accepted")
	}
	_, err = parseConfig([]string{"-network", string(NetworkNamespace)})
	if runtime.GOOS != "linux" && err == nil {
		t.Fatal("namespace mode was accepted where the kernel has no network namespaces")
	}
	if runtime.GOOS == "linux" && err != nil {
		t.Fatal(err)
	}
}
