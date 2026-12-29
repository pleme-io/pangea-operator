use std::fmt;
use std::sync::Mutex;

use kube::Api;
use serde::{Deserialize, Serialize};

use crate::crd::{DriftDetail, InfrastructureTemplate, ResourcePolicy};

pub const WATCH_NAMESPACES_ENV: &str = "PANGEA_WATCH_NAMESPACES";
pub const ENFORCE_RESOURCE_POLICY_ENV: &str = "PANGEA_ENFORCE_RESOURCE_POLICY";
pub const ENFORCE_WATCH_NAMESPACES_ENV: &str = "PANGEA_ENFORCE_WATCH_NAMESPACES";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ScopeConfig {
    #[serde(default)]
    pub watch_namespaces: Vec<String>,
    #[serde(default = "default_on")]
    pub enforce_watch_namespaces: bool,
    #[serde(default)]
    pub default_resource_policy: ResourcePolicy,
    #[serde(default = "default_on")]
    pub enforce_resource_policy: bool,
}

fn default_on() -> bool {
    true
}

impl Default for ScopeConfig {
    fn default() -> Self {
        Self {
            watch_namespaces: Vec::new(),
            enforce_watch_namespaces: true,
            default_resource_policy: ResourcePolicy::default(),
            enforce_resource_policy: true,
        }
    }
}

impl ScopeConfig {
    #[must_use]
    pub fn watched(&self) -> WatchScope {
        let mut names: Vec<String> = self
            .watch_namespaces
            .iter()
            .map(|n| n.trim().to_string())
            .filter(|n| !n.is_empty())
            .collect();
        names.sort();
        names.dedup();
        if !self.enforce_watch_namespaces || names.is_empty() {
            WatchScope::Cluster
        } else {
            WatchScope::Namespaces(names)
        }
    }
}

#[must_use]
pub fn parse_namespace_list(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

static SETTINGS: Mutex<Option<ScopeConfig>> = Mutex::new(None);

pub fn configure(cfg: &ScopeConfig) {
    *SETTINGS.lock().expect("scope settings mutex poisoned") = Some(cfg.clone());
}

#[must_use]
pub fn settings() -> ScopeConfig {
    SETTINGS
        .lock()
        .expect("scope settings mutex poisoned")
        .clone()
        .unwrap_or_default()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WatchScope {
    Cluster,
    Namespaces(Vec<String>),
}

impl WatchScope {
    #[must_use]
    pub fn admits(&self, namespace: &str) -> bool {
        match self {
            WatchScope::Cluster => true,
            WatchScope::Namespaces(names) => names.iter().any(|n| n == namespace),
        }
    }

    #[must_use]
    pub fn lanes(&self) -> Vec<Option<String>> {
        match self {
            WatchScope::Cluster => vec![None],
            WatchScope::Namespaces(names) => names.iter().cloned().map(Some).collect(),
        }
    }

    #[must_use]
    pub fn apis<K>(&self, client: &kube::Client) -> Vec<Api<K>>
    where
        K: kube::Resource<Scope = kube::core::NamespaceResourceScope, DynamicType = ()>,
    {
        self.lanes()
            .into_iter()
            .map(|lane| match lane {
                None => Api::all(client.clone()),
                Some(ns) => Api::namespaced(client.clone(), &ns),
            })
            .collect()
    }
}

#[must_use]
pub fn watch_scope() -> WatchScope {
    settings().watched()
}

pub async fn list<K>(client: &kube::Client, params: &kube::api::ListParams) -> kube::Result<Vec<K>>
where
    K: kube::Resource<Scope = kube::core::NamespaceResourceScope, DynamicType = ()>
        + Clone
        + serde::de::DeserializeOwned
        + fmt::Debug,
{
    let mut out = Vec::new();
    for api in watch_scope().apis::<K>(client) {
        out.extend(api.list(params).await?.items);
    }
    Ok(out)
}

pub const PAGE_SIZE: u32 = 500;

pub async fn every_page<K>(
    api: &Api<K>,
    params: &kube::api::ListParams,
) -> crate::error::Result<Vec<K>>
where
    K: kube::Resource<DynamicType = ()> + Clone + serde::de::DeserializeOwned + fmt::Debug,
{
    let incomplete = |why: &str| {
        crate::error::Error::Config(format!(
            "the list of {} is incomplete: {why}",
            K::plural(&())
        ))
    };
    let mut page = params.clone().limit(PAGE_SIZE);
    let mut out = Vec::new();
    loop {
        let list = api.list(&page).await.map_err(crate::error::Error::Kube)?;
        out.extend(list.items);
        let next = list.metadata.continue_.filter(|t| !t.is_empty());
        match next {
            Some(token) if page.continue_token.as_ref() == Some(&token) => {
                return Err(incomplete("the server repeats its continue token"));
            }
            Some(token) => page.continue_token = Some(token),
            None if list.metadata.remaining_item_count.unwrap_or(0) > 0 => {
                return Err(incomplete("items remain and no continue token was given"));
            }
            None => return Ok(out),
        }
    }
}

pub async fn list_every_page<K>(
    client: &kube::Client,
    scope: &WatchScope,
    params: &kube::api::ListParams,
) -> crate::error::Result<Vec<K>>
where
    K: kube::Resource<Scope = kube::core::NamespaceResourceScope, DynamicType = ()>
        + Clone
        + serde::de::DeserializeOwned
        + fmt::Debug,
{
    let mut out = Vec::new();
    for api in scope.apis::<K>(client) {
        out.extend(every_page(&api, params).await?);
    }
    Ok(out)
}

pub async fn list_templates(
    client: &kube::Client,
    params: &kube::api::ListParams,
) -> kube::Result<Vec<InfrastructureTemplate>> {
    list::<InfrastructureTemplate>(client, params).await
}

pub async fn list_template_names(
    client: &kube::Client,
    params: &kube::api::ListParams,
) -> kube::Result<Vec<String>> {
    let mut out = Vec::new();
    for api in watch_scope().apis::<InfrastructureTemplate>(client) {
        out.extend(
            api.list_metadata(params)
                .await?
                .items
                .iter()
                .map(kube::ResourceExt::name_any),
        );
    }
    Ok(out)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Layer {
    Operator,
    Namespace,
    Template,
}

impl Layer {
    #[must_use]
    pub fn key(self) -> &'static str {
        match self {
            Layer::Operator => "scope.default_resource_policy",
            Layer::Namespace => "PangeaNamespace.spec.resourcePolicy",
            Layer::Template => "InfrastructureTemplate.spec.resourcePolicy",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Breach {
    TypeNotAllowed,
    TypeDenied(String),
    ProviderNotAllowed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Violation {
    pub address: String,
    pub resource_type: String,
    pub provider: String,
    pub action: String,
    pub layer: Layer,
    pub breach: Breach,
}

impl fmt::Display for Violation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.breach {
            Breach::TypeNotAllowed => write!(
                f,
                "{} ({} {}: type {} not in {}.allowedResourceTypes)",
                self.address,
                self.action,
                self.resource_type,
                self.resource_type,
                self.layer.key()
            ),
            Breach::TypeDenied(glob) => write!(
                f,
                "{} ({} {}: type matches {}.deniedResourceTypes {glob})",
                self.address,
                self.action,
                self.resource_type,
                self.layer.key()
            ),
            Breach::ProviderNotAllowed => write!(
                f,
                "{} ({} {}: provider {} not in {}.allowedProviders)",
                self.address,
                self.action,
                self.resource_type,
                self.provider,
                self.layer.key()
            ),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refusal {
    pub violations: Vec<Violation>,
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "ResourcePolicyRefused: {} change(s) outside the resource policy, nothing applied: ",
            self.violations.len()
        )?;
        for (i, v) in self.violations.iter().enumerate() {
            if i > 0 {
                f.write_str("; ")?;
            }
            write!(f, "{v}")?;
        }
        Ok(())
    }
}

#[must_use]
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star, mut mark) = (None::<usize>, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            mark = ti;
            pi += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn split_address(address: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut cur = String::new();
    let mut depth = 0usize;
    let mut quoted = false;
    for c in address.chars() {
        match c {
            '"' => {
                quoted = !quoted;
                cur.push(c);
            }
            '[' if !quoted => {
                depth += 1;
                cur.push(c);
            }
            ']' if !quoted => {
                depth = depth.saturating_sub(1);
                cur.push(c);
            }
            '.' if !quoted && depth == 0 => parts.push(std::mem::take(&mut cur)),
            _ => cur.push(c),
        }
    }
    parts.push(cur);
    parts
        .into_iter()
        .map(|p| match p.find('[') {
            Some(i) => p[..i].to_string(),
            None => p,
        })
        .collect()
}

#[must_use]
pub fn resource_type_of(address: &str) -> Option<String> {
    let parts = split_address(address);
    let mut i = 0usize;
    let mut found = None;
    while i < parts.len() {
        match parts[i].as_str() {
            "module" => i += 2,
            "data" => {
                found = parts.get(i + 1).cloned();
                i += 3;
            }
            t if i + 1 < parts.len() => {
                found = Some(t.to_string());
                i += 2;
            }
            _ => i += 1,
        }
    }
    found.filter(|t| !t.is_empty())
}

#[must_use]
pub fn provider_of(resource_type: &str) -> String {
    resource_type
        .split_once('_')
        .map_or(resource_type, |(p, _)| p)
        .to_string()
}

fn is_change(action: &str) -> bool {
    !matches!(
        action.to_ascii_lowercase().as_str(),
        "noop" | "no-op" | "no_op" | "read" | ""
    )
}

fn breach_of(policy: &ResourcePolicy, resource_type: &str, provider: &str) -> Option<Breach> {
    if let Some(glob) = policy
        .denied_resource_types
        .iter()
        .find(|g| glob_match(g, resource_type))
    {
        return Some(Breach::TypeDenied(glob.clone()));
    }
    if !policy.allowed_resource_types.is_empty()
        && !policy
            .allowed_resource_types
            .iter()
            .any(|g| glob_match(g, resource_type))
    {
        return Some(Breach::TypeNotAllowed);
    }
    if !policy.allowed_providers.is_empty()
        && !policy.allowed_providers.iter().any(|p| p == provider)
    {
        return Some(Breach::ProviderNotAllowed);
    }
    None
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EffectivePolicy {
    layers: Vec<(Layer, ResourcePolicy)>,
}

impl EffectivePolicy {
    #[must_use]
    pub fn new(
        operator: &ResourcePolicy,
        namespace: Option<&ResourcePolicy>,
        template: Option<&ResourcePolicy>,
    ) -> Self {
        let mut layers = Vec::new();
        for (layer, p) in [
            (Layer::Operator, Some(operator)),
            (Layer::Namespace, namespace),
            (Layer::Template, template),
        ] {
            if let Some(p) = p.filter(|p| !p.is_empty()) {
                layers.push((layer, p.clone()));
            }
        }
        Self { layers }
    }

    #[must_use]
    pub fn is_unbounded(&self) -> bool {
        self.layers.is_empty()
    }

    #[must_use]
    pub fn breach(&self, resource_type: &str) -> Option<(Layer, Breach)> {
        let provider = provider_of(resource_type);
        self.layers
            .iter()
            .find_map(|(layer, p)| breach_of(p, resource_type, &provider).map(|b| (*layer, b)))
    }

    #[must_use]
    pub fn admits(&self, resource_type: &str) -> bool {
        self.breach(resource_type).is_none()
    }

    pub fn evaluate(&self, changes: &[DriftDetail]) -> Result<(), Refusal> {
        let violations: Vec<Violation> = changes
            .iter()
            .filter(|c| is_change(&c.action))
            .filter_map(|c| {
                let resource_type =
                    resource_type_of(&c.address).unwrap_or_else(|| c.address.clone());
                self.breach(&resource_type)
                    .map(|(layer, breach)| Violation {
                        address: c.address.clone(),
                        provider: provider_of(&resource_type),
                        resource_type,
                        action: c.action.clone(),
                        layer,
                        breach,
                    })
            })
            .collect();
        if violations.is_empty() {
            Ok(())
        } else {
            Err(Refusal { violations })
        }
    }
}

pub async fn effective_policy_for(
    template: &InfrastructureTemplate,
    client: &kube::Client,
) -> crate::error::Result<EffectivePolicy> {
    let cfg = settings();
    let pns: Api<crate::crd::PangeaNamespace> = Api::all(client.clone());
    let ns = pns
        .get_opt(&template.spec.pangea_namespace)
        .await
        .map_err(|e| {
            crate::error::Error::Config(format!(
                "resource policy: PangeaNamespace {} unreadable, refusing to plan blind: {e}",
                template.spec.pangea_namespace
            ))
        })?;
    Ok(EffectivePolicy::new(
        &cfg.default_resource_policy,
        ns.as_ref().and_then(|n| n.spec.resource_policy.as_ref()),
        template.spec.resource_policy.as_ref(),
    ))
}

pub async fn check_plan(
    template: &InfrastructureTemplate,
    client: &kube::Client,
    changes: &[DriftDetail],
) -> crate::error::Result<Result<(), Refusal>> {
    if !settings().enforce_resource_policy {
        return Ok(Ok(()));
    }
    let policy = effective_policy_for(template, client).await?;
    Ok(decide(true, &policy, changes))
}

pub fn decide(
    enforce: bool,
    policy: &EffectivePolicy,
    changes: &[DriftDetail],
) -> Result<(), Refusal> {
    if enforce {
        policy.evaluate(changes)
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn change(address: &str, action: &str) -> DriftDetail {
        DriftDetail {
            address: address.to_string(),
            action: action.to_string(),
            risk: String::new(),
            attributes: Vec::new(),
            policy_decision: None,
            matched_policy: None,
        }
    }

    fn policy(allowed: &[&str], denied: &[&str], providers: &[&str]) -> ResourcePolicy {
        ResourcePolicy {
            allowed_resource_types: allowed.iter().map(|s| (*s).to_string()).collect(),
            denied_resource_types: denied.iter().map(|s| (*s).to_string()).collect(),
            allowed_providers: providers.iter().map(|s| (*s).to_string()).collect(),
        }
    }

    fn rds_only() -> ResourcePolicy {
        policy(
            &[
                "aws_db_*",
                "aws_rds_*",
                "aws_security_group",
                "aws_vpc_security_group_*",
            ],
            &[],
            &["aws"],
        )
    }

    #[test]
    fn glob_matches_star_and_question_mark() {
        assert!(glob_match("aws_db_*", "aws_db_instance"));
        assert!(glob_match("aws_db_*", "aws_db_"));
        assert!(!glob_match("aws_db_*", "aws_dbx_instance"));
        assert!(glob_match("aws_?3_bucket", "aws_s3_bucket"));
        assert!(glob_match("*", "anything"));
        assert!(!glob_match("aws_iam_role", "aws_iam_role_policy"));
        assert!(glob_match("*_policy", "aws_iam_role_policy"));
    }

    #[test]
    fn the_resource_type_is_read_through_modules_indexes_and_data() {
        assert_eq!(
            resource_type_of("aws_db_instance.main").as_deref(),
            Some("aws_db_instance")
        );
        assert_eq!(
            resource_type_of("module.db.aws_db_proxy.this[0]").as_deref(),
            Some("aws_db_proxy")
        );
        assert_eq!(
            resource_type_of("module.a[\"x.y\"].module.b.aws_iam_role.r[\"k.v\"]").as_deref(),
            Some("aws_iam_role")
        );
        assert_eq!(
            resource_type_of("data.aws_vpc.main").as_deref(),
            Some("aws_vpc")
        );
        assert_eq!(provider_of("aws_db_instance"), "aws");
        assert_eq!(provider_of("random"), "random");
    }

    #[test]
    fn an_rds_scoped_plan_passes_and_an_iam_role_is_refused_by_name() {
        let p = EffectivePolicy::new(&ResourcePolicy::default(), Some(&rds_only()), None);
        let ok = [
            change("aws_db_instance.main", "create"),
            change("aws_db_proxy.main", "create"),
            change("aws_security_group.db", "update"),
            change("aws_db_parameter_group.pg", "replace"),
        ];
        assert_eq!(p.evaluate(&ok), Ok(()));
        let mut bad = ok.to_vec();
        bad.push(change("aws_iam_role.escalate", "create"));
        bad.push(change("google_sql_database_instance.x", "delete"));
        let r = p.evaluate(&bad).unwrap_err();
        let addrs: Vec<&str> = r.violations.iter().map(|v| v.address.as_str()).collect();
        assert_eq!(
            addrs,
            vec!["aws_iam_role.escalate", "google_sql_database_instance.x"]
        );
        let text = r.to_string();
        assert!(text.starts_with("ResourcePolicyRefused: 2 change(s)"));
        assert!(text.contains("aws_iam_role.escalate (create aws_iam_role: type aws_iam_role not in PangeaNamespace.spec.resourcePolicy.allowedResourceTypes)"));
    }

    #[test]
    fn a_noop_or_read_outside_policy_is_not_a_change() {
        let p = EffectivePolicy::new(&ResourcePolicy::default(), Some(&rds_only()), None);
        assert_eq!(
            p.evaluate(&[
                change("aws_iam_role.existing", "noop"),
                change("data.aws_iam_policy_document.x", "read"),
            ]),
            Ok(())
        );
    }

    #[test]
    fn a_deny_wins_over_an_allow_in_the_same_layer() {
        let p = EffectivePolicy::new(
            &ResourcePolicy::default(),
            Some(&policy(&["aws_*"], &["aws_iam_*"], &[])),
            None,
        );
        assert!(p.admits("aws_db_instance"));
        assert_eq!(
            p.breach("aws_iam_role"),
            Some((Layer::Namespace, Breach::TypeDenied("aws_iam_*".into())))
        );
    }

    #[test]
    fn allowed_providers_bound_the_provider_prefix() {
        let p = EffectivePolicy::new(&policy(&[], &[], &["aws"]), None, None);
        assert!(p.admits("aws_db_instance"));
        assert_eq!(
            p.breach("random_password"),
            Some((Layer::Operator, Breach::ProviderNotAllowed))
        );
    }

    #[test]
    fn no_policy_anywhere_admits_everything() {
        let p = EffectivePolicy::new(&ResourcePolicy::default(), None, None);
        assert!(p.is_unbounded());
        assert_eq!(p.evaluate(&[change("aws_iam_role.r", "create")]), Ok(()));
    }

    #[test]
    fn conformance_a_template_layer_can_never_widen_the_namespace_or_operator_layer() {
        let types = [
            "aws_db_instance",
            "aws_db_proxy",
            "aws_iam_role",
            "aws_s3_bucket",
            "random_password",
            "google_sql_database_instance",
            "aws_security_group",
        ];
        let narrowings = [
            ResourcePolicy::default(),
            policy(&["*"], &[], &[]),
            policy(&["aws_*", "random_*", "google_*"], &[], &[]),
            policy(&[], &[], &["aws", "random", "google"]),
            policy(&["aws_iam_role"], &[], &["aws"]),
            policy(&["*"], &["aws_db_*"], &[]),
        ];
        let outers = [
            ResourcePolicy::default(),
            rds_only(),
            policy(&[], &["aws_iam_*"], &[]),
            policy(&[], &[], &["aws"]),
        ];
        for operator in &outers {
            for namespace in &outers {
                let outer = EffectivePolicy::new(operator, Some(namespace), None);
                for template in &narrowings {
                    let inner = EffectivePolicy::new(operator, Some(namespace), Some(template));
                    for t in types {
                        assert!(
                            !inner.admits(t) || outer.admits(t),
                            "template {template:?} widened {t} past operator {operator:?} / namespace {namespace:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn conformance_operator_policy_carries_no_resource_policy_surface() {
        use schemars::JsonSchema;
        let mut gen = schemars::gen::SchemaGenerator::default();
        let schema = serde_json::to_string(
            &crate::crd::operator_policy::OperatorPolicySpec::json_schema(&mut gen),
        )
        .expect("schema serializes")
        .to_ascii_lowercase();
        for forbidden in [
            "resourcepolicy",
            "allowedresourcetypes",
            "deniedresourcetypes",
            "allowedproviders",
        ] {
            assert!(
                !schema.contains(forbidden),
                "OperatorPolicy grew a {forbidden} field: a fleet pause surface must never widen a resource policy"
            );
        }
    }

    #[test]
    fn the_enforcement_switch_refuses_when_on_and_passes_when_off() {
        let p = EffectivePolicy::new(&ResourcePolicy::default(), Some(&rds_only()), None);
        let plan = [change("aws_iam_role.r", "create")];
        assert!(decide(true, &p, &plan).is_err());
        assert_eq!(decide(false, &p, &plan), Ok(()));
    }

    #[test]
    fn enforcement_switch_and_watch_scope_resolve_both_ways() {
        let mut c = ScopeConfig::default();
        assert!(c.enforce_resource_policy);
        assert_eq!(c.watched(), WatchScope::Cluster);
        c.watch_namespaces = vec!["db-env".into(), " ".into(), "db-env".into(), "other".into()];
        assert_eq!(
            c.watched(),
            WatchScope::Namespaces(vec!["db-env".into(), "other".into()])
        );
        assert!(c.watched().admits("db-env"));
        assert!(!c.watched().admits("kube-system"));
        c.enforce_watch_namespaces = false;
        assert_eq!(c.watched(), WatchScope::Cluster);
        assert_eq!(
            parse_namespace_list("a, b,,c"),
            vec!["a".to_string(), "b".into(), "c".into()]
        );
    }
}
