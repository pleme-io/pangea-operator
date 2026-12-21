package main

import (
	"encoding/json"
	"go/token"
	"strings"
	"unicode"
)

var initialisms = map[string]string{
	"acl": "ACL", "api": "API", "arn": "ARN", "arns": "ARNs", "cidr": "CIDR", "cpu": "CPU", "dns": "DNS",
	"http": "HTTP", "https": "HTTPS", "iam": "IAM", "id": "ID", "ids": "IDs", "ip": "IP",
	"json": "JSON", "kms": "KMS", "sql": "SQL", "ssh": "SSH", "ssl": "SSL", "tls": "TLS",
	"ttl": "TTL", "uri": "URI", "url": "URL", "vpc": "VPC",
}

func camel(snake string) string {
	var b strings.Builder
	for _, part := range strings.FieldsFunc(snake, func(r rune) bool { return r == '_' || r == '-' || r == '.' }) {
		if up, ok := initialisms[part]; ok {
			b.WriteString(up)
			continue
		}
		r := []rune(part)
		r[0] = unicode.ToUpper(r[0])
		b.WriteString(string(r))
	}
	s := b.String()
	if s == "" {
		return "X"
	}
	if unicode.IsDigit(rune(s[0])) {
		return "N" + s
	}
	return s
}

var reservedDirs = map[string]bool{"internal": true, "vendor": true, "testdata": true, "pangea": true, "main": true, "init": true}

func packageName(token0 string) string {
	var b strings.Builder
	for _, r := range strings.ToLower(token0) {
		if unicode.IsLetter(r) || unicode.IsDigit(r) {
			b.WriteRune(r)
		}
	}
	s := b.String()
	if s == "" || unicode.IsDigit(rune(s[0])) {
		s = "x" + s
	}
	if token.IsKeyword(s) || reservedDirs[s] {
		s += "pkg"
	}
	return s
}

type scope struct {
	used   map[string]bool
	shapes map[string]string
}

func newScope(reserved ...string) *scope {
	s := &scope{used: map[string]bool{}, shapes: map[string]string{}}
	for _, r := range reserved {
		s.used[r] = true
	}
	return s
}

func (s *scope) claim(name string) string {
	for s.used[name] {
		name += "_"
	}
	s.used[name] = true
	return name
}

func (s *scope) claimWith(name, suffix string) string {
	if s.used[name] {
		name += suffix
	}
	return s.claim(name)
}

func (s *scope) shape(name string, b block) (string, string) {
	b.Deprecated = false
	raw, _ := json.Marshal(b)
	key := string(raw)
	got := s.claim(name)
	if have, ok := s.shapes[key]; ok {
		return got, have
	}
	s.shapes[key] = got
	return got, ""
}
