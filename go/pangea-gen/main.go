package main

import (
	"bytes"
	"encoding/json"
	"flag"
	"fmt"
	"io/fs"
	"os"
	"path/filepath"
	"sort"
	"strings"
)

func load(p string, v any) error {
	raw, err := os.ReadFile(p)
	if err != nil {
		return err
	}
	return json.Unmarshal(raw, v)
}

func render(cfg config, sf schemaFile, versions map[string]string) (map[string][]byte, error) {
	all := map[string][]byte{}
	for _, pc := range cfg.Providers {
		ps, ok := sf.ProviderSchemas[pc.Address]
		if !ok {
			return nil, fmt.Errorf("the schema carries no provider %s", pc.Address)
		}
		v, ok := versions[pc.Name]
		if !ok {
			return nil, fmt.Errorf("no version for provider %s", pc.Name)
		}
		files, err := generate(pc, ps, v, cfg.Generator)
		if err != nil {
			return nil, err
		}
		for k, b := range files {
			all[k] = b
		}
	}
	return all, nil
}

func existing(out string, cfg config) (map[string][]byte, error) {
	have := map[string][]byte{}
	for _, pc := range cfg.Providers {
		root := filepath.Join(out, pc.Name)
		err := filepath.WalkDir(root, func(p string, d fs.DirEntry, err error) error {
			if err != nil {
				if os.IsNotExist(err) {
					return nil
				}
				return err
			}
			if d.IsDir() || !strings.HasSuffix(p, "_gen.go") {
				return nil
			}
			rel, err := filepath.Rel(out, p)
			if err != nil {
				return err
			}
			b, err := os.ReadFile(p)
			if err != nil {
				return err
			}
			have[filepath.ToSlash(rel)] = b
			return nil
		})
		if err != nil {
			return nil, err
		}
	}
	return have, nil
}

type drift struct {
	missing, stale, differ []string
}

func compare(want, have map[string][]byte) drift {
	var d drift
	for k, w := range want {
		h, ok := have[k]
		switch {
		case !ok:
			d.missing = append(d.missing, k)
		case !bytes.Equal(w, h):
			d.differ = append(d.differ, k)
		}
	}
	for k := range have {
		if _, ok := want[k]; !ok {
			d.stale = append(d.stale, k)
		}
	}
	sort.Strings(d.missing)
	sort.Strings(d.stale)
	sort.Strings(d.differ)
	return d
}

func (d drift) clean() bool { return len(d.missing)+len(d.stale)+len(d.differ) == 0 }

func write(out string, want, have map[string][]byte) error {
	for k := range have {
		if _, ok := want[k]; !ok {
			if err := os.Remove(filepath.Join(out, filepath.FromSlash(k))); err != nil {
				return err
			}
		}
	}
	for k, b := range want {
		if h, ok := have[k]; ok && bytes.Equal(h, b) {
			continue
		}
		dst := filepath.Join(out, filepath.FromSlash(k))
		if err := os.MkdirAll(filepath.Dir(dst), 0o755); err != nil {
			return err
		}
		if err := os.WriteFile(dst, b, 0o644); err != nil {
			return err
		}
	}
	return nil
}

func run(args []string) int {
	fl := flag.NewFlagSet("pangea-gen", flag.ContinueOnError)
	schemaPath := fl.String("schema", "", "terraform providers schema -json output")
	configPath := fl.String("config", "", "generator config (providers, module, includes)")
	versionsPath := fl.String("versions", "", "JSON object of provider name to version")
	out := fl.String("out", "", "the go/pangea module root the provider trees live under")
	check := fl.Bool("check", false, "compare instead of write; exit 1 on drift")
	if err := fl.Parse(args); err != nil {
		return 2
	}
	if *schemaPath == "" || *configPath == "" || *versionsPath == "" || *out == "" {
		fmt.Fprintln(os.Stderr, "pangea-gen: -schema, -config, -versions and -out are required")
		return 2
	}
	var cfg config
	var sf schemaFile
	versions := map[string]string{}
	for p, v := range map[string]any{*configPath: &cfg, *schemaPath: &sf, *versionsPath: &versions} {
		if err := load(p, v); err != nil {
			fmt.Fprintf(os.Stderr, "pangea-gen: %s: %v\n", p, err)
			return 2
		}
	}
	want, err := render(cfg, sf, versions)
	if err != nil {
		fmt.Fprintln(os.Stderr, "pangea-gen:", err)
		return 1
	}
	have, err := existing(*out, cfg)
	if err != nil {
		fmt.Fprintln(os.Stderr, "pangea-gen:", err)
		return 1
	}
	d := compare(want, have)
	if *check {
		if d.clean() {
			fmt.Printf("pangea-gen: %d generated files match\n", len(want))
			return 0
		}
		for _, k := range d.missing {
			fmt.Println("missing ", k)
		}
		for _, k := range d.stale {
			fmt.Println("stale   ", k)
		}
		for _, k := range d.differ {
			fmt.Println("differs ", k)
		}
		fmt.Fprintf(os.Stderr, "pangea-gen: generated code drifted from the schema (%d missing, %d stale, %d differ); regenerate with nix run .#pangea-go-generate\n", len(d.missing), len(d.stale), len(d.differ))
		return 1
	}
	if err := write(*out, want, have); err != nil {
		fmt.Fprintln(os.Stderr, "pangea-gen:", err)
		return 1
	}
	fmt.Printf("pangea-gen: wrote %d files (%d missing, %d stale removed, %d changed)\n", len(want), len(d.missing), len(d.stale), len(d.differ))
	return 0
}

func main() { os.Exit(run(os.Args[1:])) }
