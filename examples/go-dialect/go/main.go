package main

import "github.com/pleme-io/pangea-operator/go/pangea"

func main() {
	name := pangea.Variable("name").Type("string").Default("pangea-go-example")

	assume := pangea.Data("aws_iam_policy_document", "assume", pangea.Attrs{
		"statement": pangea.Attrs{
			"actions": []string{"sts:AssumeRole"},
			"principals": pangea.Attrs{
				"type":        "Service",
				"identifiers": []string{"lambda.amazonaws.com"},
			},
		},
	})

	logs := pangea.Data("aws_iam_policy_document", "logs", pangea.Attrs{
		"statement": pangea.Attrs{
			"actions":   []string{"logs:CreateLogStream", "logs:PutLogEvents"},
			"resources": []string{"arn:aws:logs:*:*:*"},
		},
	})

	role := pangea.Resource("aws_iam_role", "this", pangea.Attrs{
		"name":               name.Ref(),
		"assume_role_policy": assume.Ref("json"),
		"tags":               pangea.Attrs{"ManagedBy": "pangea"},
	})

	policy := pangea.Resource("aws_iam_role_policy", "logs", pangea.Attrs{
		"name":   name.Ref() + "-logs",
		"role":   role.Ref("id"),
		"policy": logs.Ref("json"),
	})

	pangea.Emit(
		pangea.RequiredProvider("aws", "hashicorp/aws", "~> 5.0"),
		pangea.Provider("aws", pangea.Attrs{"region": "us-east-1"}),
		name,
		assume,
		logs,
		role,
		policy,
		pangea.Output("role_arn", role.Ref("arn")),
	)
}
