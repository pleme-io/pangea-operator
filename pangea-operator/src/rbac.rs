use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::Serialize;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Reach {
    Cluster,
    Watched,
    Operator,
    WatchedNamespaceObjects,
}

impl Reach {
    pub const ALL: [Reach; 4] = [
        Reach::Cluster,
        Reach::Watched,
        Reach::Operator,
        Reach::WatchedNamespaceObjects,
    ];

    #[must_use]
    pub fn key(self) -> &'static str {
        match self {
            Reach::Cluster => "cluster",
            Reach::Watched => "watched",
            Reach::Operator => "operator",
            Reach::WatchedNamespaceObjects => "watchedNamespaceObjects",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Absent {
    Refuses,
    FailsOpen,
}

#[derive(Clone, Copy, Debug)]
pub struct Need {
    pub group: &'static str,
    pub resources: &'static [&'static str],
    pub verbs: &'static [&'static str],
    pub reach: &'static [Reach],
    pub absent: Absent,
    pub kinds: &'static [&'static str],
}

const FULL: &[&str] = &[
    "get", "list", "watch", "create", "update", "patch", "delete",
];
const READ: &[&str] = &["get", "list", "watch"];
const STATUS: &[&str] = &["get", "list", "watch", "patch", "update"];
const UPSERT: &[&str] = &["get", "list", "watch", "create", "patch", "update"];
const WATCHED: &[Reach] = &[Reach::Watched];
const WATCHED_AND_OPERATOR: &[Reach] = &[Reach::Watched, Reach::Operator];
const OPERATOR: &[Reach] = &[Reach::Operator];
const CLUSTER: &[Reach] = &[Reach::Cluster];
const GROUP: &str = "pangea.pleme.io";

const fn need(
    group: &'static str,
    resources: &'static [&'static str],
    verbs: &'static [&'static str],
    reach: &'static [Reach],
    kinds: &'static [&'static str],
) -> Need {
    Need {
        group,
        resources,
        verbs,
        reach,
        absent: Absent::Refuses,
        kinds,
    }
}

pub const NEEDS: &[Need] = &[
    need(
        GROUP,
        &[
            "infrastructuretemplates",
            "infrastructuretemplates/status",
            "infrastructuretemplates/finalizers",
        ],
        FULL,
        WATCHED,
        &["InfrastructureTemplate", "CrdTemplate"],
    ),
    need(
        GROUP,
        &[
            "infrastructureflows",
            "infrastructureflows/status",
            "infrastructureflows/finalizers",
        ],
        FULL,
        WATCHED,
        &["InfrastructureFlow"],
    ),
    need(
        GROUP,
        &[
            "packerbuilds",
            "packerbuilds/status",
            "packerbuilds/finalizers",
        ],
        FULL,
        WATCHED,
        &["PackerBuild"],
    ),
    need(
        GROUP,
        &["amitests", "amitests/status", "amitests/finalizers"],
        FULL,
        WATCHED,
        &["AmiTest"],
    ),
    need(
        GROUP,
        &[
            "imagepipelines",
            "imagepipelines/status",
            "imagepipelines/finalizers",
        ],
        FULL,
        WATCHED,
        &["ImagePipeline"],
    ),
    need(
        GROUP,
        &[
            "complianceschedules",
            "complianceschedules/status",
            "complianceschedules/finalizers",
        ],
        FULL,
        WATCHED,
        &["ComplianceSchedule"],
    ),
    need(
        GROUP,
        &["compliancebindings", "compliancebindings/status"],
        FULL,
        WATCHED,
        &["ComplianceBinding"],
    ),
    need(
        GROUP,
        &["pangeadashboards", "pangeadashboards/status"],
        STATUS,
        WATCHED,
        &["PangeaDashboard"],
    ),
    need(
        "",
        &["configmaps"],
        FULL,
        WATCHED_AND_OPERATOR,
        &["ConfigMap"],
    ),
    need("", &["secrets"], UPSERT, WATCHED_AND_OPERATOR, &["Secret"]),
    need(
        "",
        &["events"],
        &["create", "patch"],
        WATCHED_AND_OPERATOR,
        &["CoreEvent"],
    ),
    need(
        "events.k8s.io",
        &["events"],
        &["create", "patch", "update"],
        WATCHED_AND_OPERATOR,
        &[],
    ),
    need("batch", &["jobs"], FULL, WATCHED, &["Job"]),
    need("batch", &["cronjobs"], READ, WATCHED, &["CronJob"]),
    need("", &["pods"], READ, OPERATOR, &["Pod"]),
    need(
        "coordination.k8s.io",
        &["leases"],
        FULL,
        OPERATOR,
        &["Lease"],
    ),
    need(
        GROUP,
        &[
            "architecturegems",
            "architecturegems/status",
            "architecturegems/finalizers",
        ],
        FULL,
        CLUSTER,
        &["ArchitectureGem"],
    ),
    need(
        GROUP,
        &[
            "workspacecatalogs",
            "workspacecatalogs/status",
            "workspacecatalogs/finalizers",
        ],
        FULL,
        CLUSTER,
        &["WorkspaceCatalog"],
    ),
    need(
        GROUP,
        &["pangeanamespaces", "pangeanamespaces/status"],
        FULL,
        CLUSTER,
        &["PangeaNamespace", "CrdNamespace"],
    ),
    need(
        GROUP,
        &["synthesizerformats", "synthesizerformats/status"],
        FULL,
        CLUSTER,
        &["SynthesizerFormat"],
    ),
    need(
        GROUP,
        &["operatorpolicies", "operatorpolicies/status"],
        STATUS,
        CLUSTER,
        &["OperatorPolicy"],
    ),
    need(
        GROUP,
        &["pangeafleetstatuses", "pangeafleetstatuses/status"],
        UPSERT,
        CLUSTER,
        &["PangeaFleetStatus"],
    ),
    need(
        GROUP,
        &[
            "reconciliationloops",
            "reconciliationloops/status",
            "reconciliationloops/finalizers",
        ],
        UPSERT,
        CLUSTER,
        &["ReconciliationLoop"],
    ),
    Need {
        group: "",
        resources: &["namespaces"],
        verbs: &["get"],
        reach: &[Reach::WatchedNamespaceObjects],
        absent: Absent::FailsOpen,
        kinds: &["Namespace"],
    },
];

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Rule {
    pub api_groups: Vec<String>,
    pub resources: Vec<String>,
    pub verbs: Vec<String>,
}

impl Need {
    #[must_use]
    pub fn rule(&self) -> Rule {
        Rule {
            api_groups: vec![self.group.to_string()],
            resources: self.resources.iter().map(|s| (*s).to_string()).collect(),
            verbs: self.verbs.iter().map(|s| (*s).to_string()).collect(),
        }
    }

    #[must_use]
    pub fn is_namespaced(&self) -> bool {
        self.reach
            .iter()
            .any(|r| matches!(r, Reach::Watched | Reach::Operator))
    }
}

#[must_use]
pub fn rules_for(reach: Reach) -> Vec<Rule> {
    NEEDS
        .iter()
        .filter(|n| n.reach.contains(&reach))
        .map(Need::rule)
        .collect()
}

#[must_use]
pub fn access_document() -> BTreeMap<&'static str, Vec<Rule>> {
    Reach::ALL
        .iter()
        .map(|r| (r.key(), rules_for(*r)))
        .collect()
}

#[must_use]
pub fn render_access_yaml() -> String {
    serde_yaml::to_string(&access_document()).expect("rbac access serializes")
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Gap {
    pub mode: &'static str,
    pub reach: Reach,
    pub group: String,
    pub resource: String,
    pub verb: String,
    pub fails_open: bool,
}

impl fmt::Display for Gap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let g = if self.group.is_empty() {
            "core"
        } else {
            &self.group
        };
        write!(
            f,
            "{} mode: {} {}/{} {} not granted{}",
            self.mode,
            self.reach.key(),
            g,
            self.resource,
            self.verb,
            if self.fails_open { " (fails open)" } else { "" }
        )
    }
}

fn granted(rules: &[Rule], group: &str, resource: &str, verb: &str) -> bool {
    rules.iter().any(|r| {
        (r.api_groups.iter().any(|g| g == group || g == "*"))
            && r.resources.iter().any(|x| x == resource || x == "*")
            && r.verbs.iter().any(|v| v == verb || v == "*")
    })
}

fn gaps_against(mode: &'static str, rules_by_reach: &dyn Fn(Reach) -> Vec<Rule>) -> Vec<Gap> {
    let mut out = BTreeSet::new();
    for n in NEEDS {
        for reach in n.reach {
            let rules = rules_by_reach(*reach);
            for resource in n.resources {
                for verb in n.verbs {
                    if !granted(&rules, n.group, resource, verb) {
                        out.insert(Gap {
                            mode,
                            reach: *reach,
                            group: n.group.to_string(),
                            resource: (*resource).to_string(),
                            verb: (*verb).to_string(),
                            fails_open: n.absent == Absent::FailsOpen,
                        });
                    }
                }
            }
        }
    }
    out.into_iter().collect()
}

#[must_use]
pub fn cluster_mode_gaps(cluster_role: &[Rule]) -> Vec<Gap> {
    gaps_against("cluster", &|_| cluster_role.to_vec())
}

#[must_use]
pub fn namespaced_mode_gaps(access: &BTreeMap<String, Vec<Rule>>) -> Vec<Gap> {
    gaps_against("namespaced", &|reach| {
        access.get(reach.key()).cloned().unwrap_or_default()
    })
}

#[must_use]
pub fn refusing(gaps: &[Gap]) -> Vec<&Gap> {
    gaps.iter().filter(|g| !g.fails_open).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(yaml: &str) -> BTreeMap<String, Vec<Rule>> {
        serde_yaml::from_str(yaml).expect("access yaml parses")
    }

    #[test]
    fn the_rendered_access_document_grants_every_need_in_namespaced_mode() {
        assert!(namespaced_mode_gaps(&parsed(&render_access_yaml())).is_empty());
    }

    #[test]
    fn a_missing_verb_in_the_rendered_access_is_a_gap() {
        let mut access = parsed(&render_access_yaml());
        for rule in access.get_mut("watched").expect("watched rules") {
            if rule.resources.contains(&"configmaps".to_string()) {
                rule.verbs.retain(|v| v != "delete");
            }
        }
        let gaps = namespaced_mode_gaps(&access);
        assert_eq!(gaps.len(), 1, "{gaps:?}");
        assert_eq!(gaps[0].resource, "configmaps");
        assert_eq!(gaps[0].verb, "delete");
        assert_eq!(gaps[0].reach, Reach::Watched);
    }

    #[test]
    fn a_cluster_role_missing_a_namespaced_kind_refuses_and_a_fail_open_need_only_degrades() {
        let all: Vec<Rule> = NEEDS
            .iter()
            .filter(|n| n.absent == Absent::Refuses)
            .map(Need::rule)
            .collect();
        let gaps = cluster_mode_gaps(&all);
        assert!(refusing(&gaps).is_empty(), "{gaps:?}");
        assert!(gaps
            .iter()
            .all(|g| g.fails_open && g.resource == "namespaces"));
        let without_jobs: Vec<Rule> = all
            .into_iter()
            .filter(|r| !r.resources.contains(&"jobs".to_string()))
            .collect();
        assert!(refusing(&cluster_mode_gaps(&without_jobs))
            .iter()
            .any(|g| g.resource == "jobs" && g.verb == "create"));
    }

    #[test]
    fn cluster_rules_carry_no_namespaced_kind_and_namespaced_rules_no_cluster_kind() {
        let cluster: BTreeSet<String> = rules_for(Reach::Cluster)
            .into_iter()
            .flat_map(|r| r.resources)
            .collect();
        for n in NEEDS.iter().filter(|n| n.is_namespaced()) {
            for r in n.resources {
                assert!(
                    !cluster.contains(*r),
                    "{r} is namespaced but in the cluster rules"
                );
            }
        }
    }

    fn crate_sources() -> Vec<(String, String)> {
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut out = Vec::new();
        let mut stack = vec![src.clone()];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).expect("crate src is readable") {
                let path = entry.expect("dir entry").path();
                if path.is_dir() {
                    stack.push(path);
                } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
                    let rel = path
                        .strip_prefix(&src)
                        .unwrap_or(&path)
                        .display()
                        .to_string();
                    out.push((rel, std::fs::read_to_string(&path).expect("utf-8 source")));
                }
            }
        }
        out
    }

    fn kinds_by_reach(namespaced: bool) -> BTreeSet<&'static str> {
        NEEDS
            .iter()
            .filter(|n| n.is_namespaced() == namespaced)
            .flat_map(|n| n.kinds.iter().copied())
            .collect()
    }

    #[test]
    fn every_typed_api_in_the_source_names_a_declared_need() {
        let declared: BTreeSet<&str> = NEEDS.iter().flat_map(|n| n.kinds.iter().copied()).collect();
        let typed = regex::Regex::new(r"Api(?:::)?<([A-Z][A-Za-z]+)>").expect("regex");
        let sources = crate_sources();
        assert!(sources.len() > 100, "scanned only {} files", sources.len());
        let mut undeclared = BTreeSet::new();
        for (path, text) in &sources {
            for c in typed.captures_iter(text) {
                let kind = &c[1];
                if kind.len() > 1 && !declared.contains(kind) {
                    undeclared.insert(format!("{path}: Api<{kind}>"));
                }
            }
        }
        assert!(
            undeclared.is_empty(),
            "kinds the code reaches with no rbac need: {undeclared:?}"
        );
    }

    #[test]
    fn no_namespaced_kind_is_listed_or_watched_cluster_wide_outside_the_scope() {
        let namespaced = kinds_by_reach(true);
        let annotated =
            regex::Regex::new(r"Api<([A-Za-z]+)>\s*=\s*(?:kube::)?Api::all\(").expect("regex");
        let turbofish = regex::Regex::new(r"Api::<([A-Za-z]+)>::all\(").expect("regex");
        let controller = regex::Regex::new(r"filtered_controller::<([A-Za-z]+)>\(").expect("regex");
        let mut offenders = Vec::new();
        for (path, text) in crate_sources() {
            if path == "scope.rs" {
                continue;
            }
            for re in [&annotated, &turbofish, &controller] {
                for c in re.captures_iter(&text) {
                    if namespaced.contains(&c[1]) {
                        offenders.push(format!("{path}: {}", &c[0]));
                    }
                }
            }
        }
        assert!(
            offenders.is_empty(),
            "a namespaced kind reached cluster-wide bypasses watchNamespaces and needs a ClusterRole: {offenders:?}"
        );
    }
}
