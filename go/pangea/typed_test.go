package pangea_test

import (
	"encoding/json"
	"strings"
	"testing"

	"github.com/pleme-io/pangea-operator/go/pangea"
	"github.com/pleme-io/pangea-operator/go/pangea/aws"
	"github.com/pleme-io/pangea-operator/go/pangea/aws/iam"
	"github.com/pleme-io/pangea-operator/go/pangea/github/repository"
)

func render(t *testing.T, blocks ...pangea.Block) string {
	t.Helper()
	out, err := pangea.Render(blocks...)
	if err != nil {
		t.Fatal(err)
	}
	return strings.TrimSpace(string(out))
}

func TestTypedConstructorsEmitInterpolationsForReferences(t *testing.T) {
	name := pangea.Variable("name").Type("string")
	role := iam.NewRole("r", iam.RoleArgs{Name: name.AsString(), AssumeRolePolicy: pangea.Str("{}")})
	att := iam.NewRolePolicy("p", iam.RolePolicyArgs{
		Role:   role.ID(),
		Name:   pangea.Concat(name.AsString(), "-p"),
		Policy: pangea.Str("{}"),
	})
	got := render(t, role, att, pangea.Output("arn", role.ARN()))
	want := `{"output":{"arn":{"value":"${aws_iam_role.r.arn}"}},"resource":{"aws_iam_role":{"r":{"assume_role_policy":"{}","name":"${var.name}"}},"aws_iam_role_policy":{"p":{"name":"${var.name}-p","policy":"{}","role":"${aws_iam_role.r.id}"}}}}`
	if got != want {
		t.Fatalf("got\n%s\nwant\n%s", got, want)
	}
}

func TestALiteralStringIsEscapedAndATemplateIsNot(t *testing.T) {
	r := iam.NewRole("r", iam.RoleArgs{AssumeRolePolicy: pangea.Str("${not.a.ref} %{if}"), Description: pangea.Template("${var.d}")})
	got := render(t, r)
	if !strings.Contains(got, `"assume_role_policy":"$${not.a.ref} %%{if}"`) || !strings.Contains(got, `"description":"${var.d}"`) {
		t.Fatal(got)
	}
}

func TestARequiredAttributeLeftUnsetIsAnError(t *testing.T) {
	_, err := pangea.Render(iam.NewRolePolicy("p", iam.RolePolicyArgs{Role: pangea.Str("r")}))
	if err == nil || !strings.Contains(err.Error(), "aws_iam_role_policy.p") || !strings.Contains(err.Error(), "policy") {
		t.Fatalf("got %v", err)
	}
	_, err = pangea.Render(iam.NewOpenidConnectProvider("gh", iam.OpenidConnectProviderArgs{}))
	if err == nil || !strings.Contains(err.Error(), "url") {
		t.Fatalf("got %v", err)
	}
}

func TestOneBlockLowersAsAnObjectAndSeveralAsAList(t *testing.T) {
	one := iam.NewDataPolicyDocument("one", iam.DataPolicyDocumentArgs{
		Statement: []iam.DataPolicyDocumentStatement{{Actions: pangea.Strings("a")}},
	})
	two := iam.NewDataPolicyDocument("two", iam.DataPolicyDocumentArgs{
		Statement: []iam.DataPolicyDocumentStatement{{Actions: pangea.Strings("a")}, {Actions: pangea.Strings("b")}},
	})
	got := render(t, one, two)
	want := `{"data":{"aws_iam_policy_document":{"one":{"statement":{"actions":["a"]}},"two":{"statement":[{"actions":["a"]},{"actions":["b"]}]}}}}`
	if got != want {
		t.Fatalf("got\n%s\nwant\n%s", got, want)
	}
}

func TestUnsetOptionalsAreOmittedAndSetZeroValuesKept(t *testing.T) {
	r := iam.NewRole("r", iam.RoleArgs{
		AssumeRolePolicy:    pangea.Str(""),
		ForceDetachPolicies: pangea.B(false),
		MaxSessionDuration:  pangea.Int(0),
		ManagedPolicyARNs:   pangea.ListOf[pangea.String](),
	})
	got := render(t, r)
	want := `{"resource":{"aws_iam_role":{"r":{"assume_role_policy":"","force_detach_policies":false,"managed_policy_arns":[],"max_session_duration":0}}}}`
	if got != want {
		t.Fatalf("got\n%s\nwant\n%s", got, want)
	}
}

func TestMetaArgumentsAndAliasedProviders(t *testing.T) {
	west := aws.NewProvider(aws.ProviderArgs{Region: pangea.Str("us-west-2")}).WithAlias("west")
	oidc := iam.NewOpenidConnectProvider("gh", iam.OpenidConnectProviderArgs{URL: pangea.Str("https://token.actions.githubusercontent.com"), ClientIDList: pangea.Strings("sts.amazonaws.com")})
	oidc.Meta = pangea.Meta{Provider: west.Ref(), Lifecycle: &pangea.Lifecycle{PreventDestroy: true}}
	repo := repository.NewRepository("r", repository.RepositoryArgs{Name: pangea.Str("x")})
	repo.Meta.DependsOn = []pangea.Addresser{oidc}
	got := render(t, aws.RequiredProvider("~> 6.0"), west, oidc, repo)
	want := `{"provider":{"aws":{"alias":"west","region":"us-west-2"}},"resource":{"aws_iam_openid_connect_provider":{"gh":{"client_id_list":["sts.amazonaws.com"],"lifecycle":{"prevent_destroy":true},"provider":"aws.west","url":"https://token.actions.githubusercontent.com"}},"github_repository":{"r":{"depends_on":["aws_iam_openid_connect_provider.gh"],"name":"x"}}},"terraform":{"required_providers":{"aws":{"source":"hashicorp/aws","version":"~> 6.0"}}}}`
	if got != want {
		t.Fatalf("got\n%s\nwant\n%s", got, want)
	}
}

func TestReferencesCarryTheirTerraformType(t *testing.T) {
	r := iam.NewRole("r", iam.RoleArgs{})
	var tags pangea.Map[pangea.String] = r.Tags()
	var arns pangea.List[pangea.String] = r.ManagedPolicyARNs()
	var dur pangea.Number = r.MaxSessionDuration()
	for _, v := range []pangea.Value{tags, arns, dur} {
		got, ok := v.Terraform()
		if !ok || !strings.HasPrefix(got.(string), "${aws_iam_role.r.") {
			t.Fatalf("got %v", got)
		}
	}
}

func TestAnImportBlockAdoptsAResourceByAddressAndID(t *testing.T) {
	name := pangea.Variable("name").Type("string")
	role := iam.NewRole("r", iam.RoleArgs{Name: name.AsString(), AssumeRolePolicy: pangea.Str("{}")})
	out, err := pangea.Render(
		name,
		role,
		pangea.Import(role, pangea.Str("ops-role")),
		pangea.Import(iam.NewRole("q", iam.RoleArgs{AssumeRolePolicy: pangea.Str("{}")}), name.AsString()).WithProvider("aws.east"),
	)
	if err != nil {
		t.Fatal(err)
	}
	var doc map[string]any
	if err := json.Unmarshal(out, &doc); err != nil {
		t.Fatal(err)
	}
	got, _ := json.Marshal(doc["import"])
	want := `[{"id":"ops-role","to":"aws_iam_role.r"},{"id":"${var.name}","provider":"aws.east","to":"aws_iam_role.q"}]`
	if string(got) != want {
		t.Fatalf("import blocks\n got %s\nwant %s", got, want)
	}
	if _, err := pangea.Render(pangea.Import(role, pangea.String{})); err == nil {
		t.Fatal("an import with no id rendered; want a refusal")
	}
}
