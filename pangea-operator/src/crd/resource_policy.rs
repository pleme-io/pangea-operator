use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
#[schemars(
    description = "Which resource changes a plan may carry. Enforced at plan time: a plan with any change outside the policy is refused before approval and never applies. Empty lists place no bound."
)]
pub struct ResourcePolicy {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(
        description = "Resource type globs a change may target, e.g. `aws_db_*`. When set, a change whose type matches none is refused."
    )]
    pub allowed_resource_types: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(
        description = "Resource type globs no change may target. A deny wins over every allow."
    )]
    pub denied_resource_types: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(
        description = "Provider local names a change may use, e.g. `aws`. The provider is the resource type's prefix before its first underscore. When set, a change on any other provider is refused."
    )]
    pub allowed_providers: Vec<String>,
}

impl ResourcePolicy {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.allowed_resource_types.is_empty()
            && self.denied_resource_types.is_empty()
            && self.allowed_providers.is_empty()
    }
}
