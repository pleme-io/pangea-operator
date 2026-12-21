package pangea

import (
	"bytes"
	"strings"
	"testing"
)

func blocks() []Block {
	name := Variable("name").Type("string").Default("x")
	role := Resource("aws_iam_role", "this", Attrs{"name": name.Ref(), "tags": Attrs{"b": "2", "a": "1", "z": "<&>"}})
	return []Block{
		RequiredProvider("aws", "hashicorp/aws", "~> 5.0"),
		Provider("aws", Attrs{"region": "us-east-1"}),
		Provider("aws", Attrs{"region": "eu-west-1"}).WithAlias("eu"),
		name,
		role,
		Data("aws_caller_identity", "me", Attrs{}),
		Output("arn", role.Ref("arn")).Description("role"),
	}
}

func TestRenderIsByteIdenticalAcrossRuns(t *testing.T) {
	first, err := Render(blocks()...)
	if err != nil {
		t.Fatal(err)
	}
	for i := 0; i < 200; i++ {
		again, err := Render(blocks()...)
		if err != nil {
			t.Fatal(err)
		}
		if !bytes.Equal(first, again) {
			t.Fatalf("run %d differs:\n%s\n%s", i, first, again)
		}
	}
}

func TestRenderSortsKeysAndKeepsHTMLCharacters(t *testing.T) {
	out, err := Render(blocks()...)
	if err != nil {
		t.Fatal(err)
	}
	s := string(out)
	want := `{"data":{"aws_caller_identity":{"me":{}}},"output":{"arn":{"description":"role","value":"${aws_iam_role.this.arn}"}},"provider":{"aws":[{"region":"us-east-1"},{"alias":"eu","region":"eu-west-1"}]},"resource":{"aws_iam_role":{"this":{"name":"${var.name}","tags":{"a":"1","b":"2","z":"<&>"}}}},"terraform":{"required_providers":{"aws":{"source":"hashicorp/aws","version":"~> 5.0"}}},"variable":{"name":{"default":"x","type":"string"}}}` + "\n"
	if s != want {
		t.Fatalf("got\n%s\nwant\n%s", s, want)
	}
}

func TestADuplicateAddressIsRefused(t *testing.T) {
	_, err := Render(Resource("a", "b", nil), Resource("a", "b", nil))
	if err == nil || !strings.Contains(err.Error(), "resource a.b is declared twice") {
		t.Fatalf("got %v", err)
	}
	_, err = Render(Variable("v"), Variable("v"))
	if err == nil {
		t.Fatal("duplicate variable accepted")
	}
}
