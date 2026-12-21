package main

import (
	"github.com/pleme-io/pangea-operator/go/pangea"
	"github.com/pleme-io/pangea-operator/go/pangea/aws"
	"github.com/pleme-io/pangea-operator/go/pangea/aws/iam"
)

func main() {
	name := pangea.Variable("name").Type("string").Default("pangea-go-example")

	assume := iam.NewDataPolicyDocument("assume", iam.DataPolicyDocumentArgs{
		Statement: []iam.DataPolicyDocumentStatement{{
			Actions: pangea.Strings("sts:AssumeRole"),
			Principals: []iam.DataPolicyDocumentStatementPrincipals{{
				Type:        pangea.Str("Service"),
				Identifiers: pangea.Strings("lambda.amazonaws.com"),
			}},
		}},
	})

	logs := iam.NewDataPolicyDocument("logs", iam.DataPolicyDocumentArgs{
		Statement: []iam.DataPolicyDocumentStatement{{
			Actions:   pangea.Strings("logs:CreateLogStream", "logs:PutLogEvents"),
			Resources: pangea.Strings("arn:aws:logs:*:*:*"),
		}},
	})

	role := iam.NewRole("this", iam.RoleArgs{
		Name:             name.AsString(),
		AssumeRolePolicy: assume.JSON(),
		Tags:             pangea.StringMap(map[string]string{"ManagedBy": "pangea"}),
	})

	policy := iam.NewRolePolicy("logs", iam.RolePolicyArgs{
		Name:   pangea.Concat(name.AsString(), "-logs"),
		Role:   role.ID(),
		Policy: logs.JSON(),
	})

	pangea.Emit(
		aws.RequiredProvider("~> 5.0"),
		aws.NewProvider(aws.ProviderArgs{Region: pangea.Str("us-east-1")}),
		name,
		assume,
		logs,
		role,
		policy,
		pangea.Output("role_arn", role.ARN()),
	)
}
