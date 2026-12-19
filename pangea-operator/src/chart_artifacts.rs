use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use k8s_openapi::apiextensions_apiserver::pkg::apis::apiextensions::v1::CustomResourceDefinition;

pub const CRD_DIR: &str = "crds";
pub const VALUES_SCHEMA: &str = "values.schema.json";
pub const RBAC_ACCESS: &str = "rbac/access.yaml";
pub const VALUES: &str = "values.yaml";
const KEEP_ANNOTATION: (&str, &str) = ("helm.sh/resource-policy", "keep");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Yaml,
    Json,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Artifact {
    pub path: PathBuf,
    pub format: Format,
    pub contents: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Drift {
    Missing(PathBuf),
    Differs(PathBuf),
    Orphan(PathBuf),
    Unreadable(PathBuf, String),
    Ungranted(String),
}

impl fmt::Display for Drift {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Drift::Missing(p) => write!(f, "missing  {}", p.display()),
            Drift::Differs(p) => write!(f, "differs  {}", p.display()),
            Drift::Orphan(p) => write!(f, "orphan   {}", p.display()),
            Drift::Unreadable(p, e) => write!(f, "unreadable {}: {e}", p.display()),
            Drift::Ungranted(gap) => write!(f, "ungranted {gap}"),
        }
    }
}

fn chart_crd(mut crd: CustomResourceDefinition) -> CustomResourceDefinition {
    crd.metadata.labels = None;
    crd.metadata.annotations = Some(BTreeMap::from([(
        KEEP_ANNOTATION.0.to_string(),
        KEEP_ANNOTATION.1.to_string(),
    )]));
    crd
}

pub fn render_from(
    crds: Vec<CustomResourceDefinition>,
    values_schema: String,
    rbac_access: String,
) -> Vec<Artifact> {
    let mut out: Vec<Artifact> = crds
        .into_iter()
        .map(chart_crd)
        .map(|crd| Artifact {
            path: Path::new(CRD_DIR).join(format!(
                "{}.yaml",
                crd.spec.names.singular.clone().unwrap_or_else(|| crd
                    .spec
                    .names
                    .kind
                    .to_lowercase())
            )),
            format: Format::Yaml,
            contents: serde_yaml::to_string(&crd).expect("a CRD serializes to YAML"),
        })
        .collect();
    out.push(Artifact {
        path: PathBuf::from(VALUES_SCHEMA),
        format: Format::Json,
        contents: values_schema,
    });
    out.push(Artifact {
        path: PathBuf::from(RBAC_ACCESS),
        format: Format::Yaml,
        contents: rbac_access,
    });
    out.sort_by(|a, b| a.path.cmp(&b.path));
    out
}

pub fn render() -> Vec<Artifact> {
    render_from(
        crate::crd::crd_definitions(),
        crate::chart_values::generate_values_schema_json(),
        crate::rbac::render_access_yaml(),
    )
}

fn parse(format: Format, text: &str) -> Result<serde_json::Value, String> {
    match format {
        Format::Yaml => serde_yaml::from_str(text).map_err(|e| e.to_string()),
        Format::Json => serde_json::from_str(text).map_err(|e| e.to_string()),
    }
}

pub fn check(chart_dir: &Path, artifacts: &[Artifact]) -> io::Result<Vec<Drift>> {
    let crd_dir = chart_dir.join(CRD_DIR);
    if !crd_dir.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("{} is not a chart crds directory", crd_dir.display()),
        ));
    }
    let mut drift = Vec::new();
    for artifact in artifacts {
        let on_disk = chart_dir.join(&artifact.path);
        let text = match fs::read_to_string(&on_disk) {
            Ok(t) => t,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                drift.push(Drift::Missing(artifact.path.clone()));
                continue;
            }
            Err(e) => return Err(e),
        };
        let want = parse(artifact.format, &artifact.contents).expect("a rendered artifact parses");
        match parse(artifact.format, &text) {
            Ok(have) if have == want => {}
            Ok(_) => drift.push(Drift::Differs(artifact.path.clone())),
            Err(e) => drift.push(Drift::Unreadable(artifact.path.clone(), e)),
        }
    }
    let expected: Vec<&PathBuf> = artifacts.iter().map(|a| &a.path).collect();
    let mut present: Vec<PathBuf> = fs::read_dir(&crd_dir)?
        .filter_map(|e| e.ok())
        .map(|e| Path::new(CRD_DIR).join(e.file_name()))
        .filter(|p| !expected.contains(&p))
        .collect();
    present.sort();
    drift.extend(present.into_iter().map(Drift::Orphan));
    drift.extend(rbac_gaps(chart_dir));
    Ok(drift)
}

fn rbac_gaps(chart_dir: &Path) -> Vec<Drift> {
    let read = |rel: &str| -> Result<serde_json::Value, Drift> {
        let path = chart_dir.join(rel);
        let text = fs::read_to_string(&path)
            .map_err(|e| Drift::Unreadable(PathBuf::from(rel), e.to_string()))?;
        parse(Format::Yaml, &text).map_err(|e| Drift::Unreadable(PathBuf::from(rel), e))
    };
    let mut out = Vec::new();
    match read(VALUES).map(|v| {
        serde_json::from_value::<Vec<crate::rbac::Rule>>(v["rbac"]["rules"].clone())
            .map_err(|e| Drift::Unreadable(PathBuf::from(VALUES), format!("rbac.rules: {e}")))
    }) {
        Ok(Ok(rules)) => out.extend(
            crate::rbac::refusing(&crate::rbac::cluster_mode_gaps(&rules))
                .into_iter()
                .map(|g| Drift::Ungranted(g.to_string())),
        ),
        Ok(Err(d)) | Err(d) => out.push(d),
    }
    if let Ok(access) = read(RBAC_ACCESS) {
        match serde_json::from_value(access) {
            Ok(access) => out.extend(
                crate::rbac::refusing(&crate::rbac::namespaced_mode_gaps(&access))
                    .into_iter()
                    .map(|g| Drift::Ungranted(g.to_string())),
            ),
            Err(e) => out.push(Drift::Unreadable(PathBuf::from(RBAC_ACCESS), e.to_string())),
        }
    }
    out
}

pub fn write(chart_dir: &Path, artifacts: &[Artifact]) -> io::Result<Vec<Drift>> {
    let drift = match check(chart_dir, artifacts) {
        Ok(d) => d,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            fs::create_dir_all(chart_dir.join(CRD_DIR))?;
            check(chart_dir, artifacts)?
        }
        Err(e) => return Err(e),
    };
    for d in &drift {
        match d {
            Drift::Missing(p) | Drift::Differs(p) | Drift::Unreadable(p, _) => {
                let Some(artifact) = artifacts.iter().find(|a| &a.path == p) else {
                    continue;
                };
                if let Some(parent) = chart_dir.join(p).parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::write(chart_dir.join(p), &artifact.contents)?;
            }
            Drift::Ungranted(_) => {}
            Drift::Orphan(p) => fs::remove_file(chart_dir.join(p))?,
        }
    }
    Ok(drift)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Write,
    Check,
}

pub fn run(mode: Mode, chart_dir: &Path) -> i32 {
    let artifacts = render();
    let result = match mode {
        Mode::Write => write(chart_dir, &artifacts),
        Mode::Check => check(chart_dir, &artifacts),
    };
    match result {
        Ok(drift) => {
            for d in &drift {
                println!("{d}");
            }
            let receipt = serde_json::json!({
                "mode": match mode { Mode::Write => "write", Mode::Check => "check" },
                "chart": chart_dir.display().to_string(),
                "artifacts": artifacts.len(),
                "drift": drift.iter().map(ToString::to_string).collect::<Vec<_>>(),
            });
            println!("{receipt}");
            match (mode, drift.is_empty()) {
                (Mode::Check, false) => 1,
                _ => 0,
            }
        }
        Err(e) => {
            eprintln!("chart artifacts: {e}");
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Vec<Artifact> {
        render()
    }

    fn written() -> (tempfile::TempDir, Vec<Artifact>) {
        let dir = tempfile::tempdir().unwrap();
        let artifacts = fixture();
        fs::create_dir_all(dir.path().join(CRD_DIR)).unwrap();
        values_granting(dir.path(), |_| true);
        write(dir.path(), &artifacts).unwrap();
        (dir, artifacts)
    }

    fn values_granting(chart: &Path, keep: impl Fn(&crate::rbac::Rule) -> bool) {
        let rules: Vec<crate::rbac::Rule> = crate::rbac::NEEDS
            .iter()
            .filter(|n| n.absent == crate::rbac::Absent::Refuses)
            .map(crate::rbac::Need::rule)
            .filter(|r| keep(r))
            .collect();
        let values = serde_json::json!({"rbac": {"create": true, "rules": rules}});
        fs::write(chart.join(VALUES), serde_yaml::to_string(&values).unwrap()).unwrap();
    }

    fn crds(artifacts: &[Artifact]) -> impl Iterator<Item = &Artifact> {
        artifacts.iter().filter(|a| a.path.starts_with(CRD_DIR))
    }

    #[test]
    fn a_values_cluster_role_missing_a_needed_verb_is_ungranted() {
        let (dir, artifacts) = written();
        values_granting(dir.path(), |r| !r.resources.contains(&"leases".to_string()));
        let drift = check(dir.path(), &artifacts).unwrap();
        assert!(!drift.is_empty());
        assert!(
            drift
                .iter()
                .all(|d| matches!(d, Drift::Ungranted(g) if g.contains("leases"))),
            "{drift:?}"
        );
    }

    #[test]
    fn a_narrowed_rbac_access_file_is_drift_and_ungranted() {
        let (dir, artifacts) = written();
        let path = dir.path().join(RBAC_ACCESS);
        let mut v: serde_json::Value =
            serde_yaml::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        v["operator"] = serde_json::json!([]);
        fs::write(&path, serde_yaml::to_string(&v).unwrap()).unwrap();
        let drift = check(dir.path(), &artifacts).unwrap();
        assert!(drift.contains(&Drift::Differs(PathBuf::from(RBAC_ACCESS))));
        assert!(drift.iter().any(|d| matches!(d, Drift::Ungranted(g) if g.contains("operator") && g.contains("leases"))), "{drift:?}");
        assert_eq!(write(dir.path(), &artifacts).unwrap().len(), drift.len());
        assert_eq!(check(dir.path(), &artifacts).unwrap(), vec![]);
    }

    #[test]
    fn every_generated_crd_and_the_values_schema_are_rendered() {
        let artifacts = fixture();
        assert_eq!(artifacts.len(), crate::crd::crd_definitions().len() + 2);
        assert!(artifacts.iter().any(|a| a.path == Path::new(RBAC_ACCESS)));
        assert!(artifacts.iter().any(|a| a.path == Path::new(VALUES_SCHEMA)));
    }

    #[test]
    fn rendered_crds_carry_only_the_keep_annotation() {
        for a in crds(&fixture()) {
            let v = parse(a.format, &a.contents).unwrap();
            assert_eq!(
                v["metadata"]["annotations"],
                serde_json::json!({"helm.sh/resource-policy": "keep"}),
                "{}",
                a.path.display()
            );
            assert!(
                v["metadata"].get("labels").is_none(),
                "{}",
                a.path.display()
            );
        }
    }

    #[test]
    fn crd_specs_equal_the_generator() {
        let gen: Vec<serde_json::Value> = crate::crd::crd_definitions()
            .iter()
            .map(|c| serde_json::to_value(&c.spec).unwrap())
            .collect();
        let artifacts = fixture();
        let rendered: Vec<serde_json::Value> = crds(&artifacts)
            .map(|a| parse(a.format, &a.contents).unwrap()["spec"].clone())
            .collect();
        for spec in &gen {
            assert!(rendered.contains(spec));
        }
        assert_eq!(gen.len(), rendered.len());
    }

    #[test]
    fn write_then_check_is_clean_and_write_is_idempotent() {
        let (dir, artifacts) = written();
        assert_eq!(check(dir.path(), &artifacts).unwrap(), vec![]);
        assert_eq!(write(dir.path(), &artifacts).unwrap(), vec![]);
    }

    #[test]
    fn a_pruned_field_is_drift() {
        let (dir, artifacts) = written();
        let path = dir.path().join(CRD_DIR).join("infrastructuretemplate.yaml");
        let text = fs::read_to_string(&path).unwrap();
        let mut v: serde_json::Value = serde_yaml::from_str(&text).unwrap();
        let props = v["spec"]["versions"][0]["schema"]["openAPIV3Schema"]["properties"]["status"]
            ["properties"]
            .as_object_mut()
            .unwrap();
        assert!(props.remove("destroyLatch").is_some());
        fs::write(&path, serde_yaml::to_string(&v).unwrap()).unwrap();
        assert_eq!(
            check(dir.path(), &artifacts).unwrap(),
            vec![Drift::Differs(PathBuf::from(
                "crds/infrastructuretemplate.yaml"
            ))]
        );
    }

    #[test]
    fn a_changed_values_schema_is_drift() {
        let (dir, artifacts) = written();
        fs::write(dir.path().join(VALUES_SCHEMA), "{}").unwrap();
        assert_eq!(
            check(dir.path(), &artifacts).unwrap(),
            vec![Drift::Differs(PathBuf::from(VALUES_SCHEMA))]
        );
    }

    #[test]
    fn missing_and_orphan_crds_are_drift() {
        let (dir, artifacts) = written();
        fs::remove_file(dir.path().join(CRD_DIR).join("amitest.yaml")).unwrap();
        fs::write(dir.path().join(CRD_DIR).join("retired.yaml"), "a: 1").unwrap();
        assert_eq!(
            check(dir.path(), &artifacts).unwrap(),
            vec![
                Drift::Missing(PathBuf::from("crds/amitest.yaml")),
                Drift::Orphan(PathBuf::from("crds/retired.yaml")),
            ]
        );
        write(dir.path(), &artifacts).unwrap();
        assert_eq!(check(dir.path(), &artifacts).unwrap(), vec![]);
    }

    #[test]
    fn an_absent_chart_is_an_error_not_clean() {
        let dir = tempfile::tempdir().unwrap();
        assert!(check(dir.path(), &fixture()).is_err());
        assert_eq!(run(Mode::Check, dir.path()), 2);
    }

    #[test]
    fn check_mode_exits_one_on_drift_and_zero_when_clean() {
        let (dir, _) = written();
        assert_eq!(run(Mode::Check, dir.path()), 0);
        fs::write(dir.path().join(VALUES_SCHEMA), "{}").unwrap();
        assert_eq!(run(Mode::Check, dir.path()), 1);
        assert_eq!(run(Mode::Write, dir.path()), 0);
        assert_eq!(run(Mode::Check, dir.path()), 0);
    }
}
