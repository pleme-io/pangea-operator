use std::collections::BTreeMap;

use async_trait::async_trait;
use k8s_openapi::api::core::v1::{ConfigMap, Secret};
use kube::Api;
use serde_json::Value;

use super::SourceError;
use crate::crd::ParametersFrom;

#[async_trait]
pub trait ClusterReads: Send + Sync {
    async fn config_map(
        &self,
        ns: &str,
        name: &str,
    ) -> Result<Option<BTreeMap<String, String>>, SourceError>;
    async fn secret(
        &self,
        ns: &str,
        name: &str,
    ) -> Result<Option<BTreeMap<String, Vec<u8>>>, SourceError>;
}

pub struct KubeReads(pub kube::Client);

#[async_trait]
impl ClusterReads for KubeReads {
    async fn config_map(
        &self,
        ns: &str,
        name: &str,
    ) -> Result<Option<BTreeMap<String, String>>, SourceError> {
        let api: Api<ConfigMap> = Api::namespaced(self.0.clone(), ns);
        api.get_opt(name)
            .await
            .map(|o| o.map(|cm| cm.data.unwrap_or_default()))
            .map_err(|e| SourceError::NotFound(format!("ConfigMap {ns}/{name}: {e}")))
    }

    async fn secret(
        &self,
        ns: &str,
        name: &str,
    ) -> Result<Option<BTreeMap<String, Vec<u8>>>, SourceError> {
        let api: Api<Secret> = Api::namespaced(self.0.clone(), ns);
        api.get_opt(name)
            .await
            .map(|o| {
                o.map(|s| {
                    s.data
                        .unwrap_or_default()
                        .into_iter()
                        .map(|(k, v)| (k, v.0))
                        .collect()
                })
            })
            .map_err(|e| SourceError::NotFound(format!("Secret {ns}/{name}: {e}")))
    }
}

pub async fn read_key(
    reads: &dyn ClusterReads,
    secret: bool,
    ns: &str,
    name: &str,
    key: &str,
) -> Result<Vec<u8>, SourceError> {
    let what = if secret { "Secret" } else { "ConfigMap" };
    let data: Option<BTreeMap<String, Vec<u8>>> = if secret {
        reads.secret(ns, name).await?
    } else {
        reads
            .config_map(ns, name)
            .await?
            .map(|m| m.into_iter().map(|(k, v)| (k, v.into_bytes())).collect())
    };
    let data = data.ok_or_else(|| SourceError::NotFound(format!("{what} {ns}/{name}")))?;
    data.get(key)
        .cloned()
        .ok_or_else(|| SourceError::NotFound(format!("key {key:?} in {what} {ns}/{name}")))
}

fn as_vars(text: &str, what: &str) -> Result<BTreeMap<String, Value>, SourceError> {
    let v: Value = serde_yaml::from_str(text)
        .map_err(|e| SourceError::Malformed(format!("parameters {what}: {e}")))?;
    match v {
        Value::Object(o) => Ok(o.into_iter().collect()),
        Value::Null => Ok(BTreeMap::new()),
        _ => Err(SourceError::Malformed(format!(
            "parameters {what} is not a map of variables"
        ))),
    }
}

pub async fn resolve(
    params: &[ParametersFrom],
    default_ns: &str,
    reads: &dyn ClusterReads,
) -> Result<BTreeMap<String, Value>, SourceError> {
    let mut out = BTreeMap::new();
    for p in params {
        let (secret, r) = match (&p.config_map_ref, &p.secret_ref) {
            (Some(r), None) => (false, r),
            (None, Some(r)) => (true, r),
            _ => {
                return Err(SourceError::Malformed(
                    "parameters entry needs exactly one of configMapRef or secretRef".into(),
                ))
            }
        };
        let ns = r.namespace.as_deref().unwrap_or(default_ns);
        let what = format!("{}/{}", ns, r.name);
        let layer: BTreeMap<String, Value> = match &r.key {
            Some(key) => {
                let bytes = read_key(reads, secret, ns, &r.name, key).await?;
                let text = String::from_utf8(bytes).map_err(|_| {
                    SourceError::Malformed(format!("parameters {what} key {key} is not UTF-8"))
                })?;
                as_vars(&text, &what)?
            }
            None => {
                let data: BTreeMap<String, Vec<u8>> = if secret {
                    reads.secret(ns, &r.name).await?
                } else {
                    reads
                        .config_map(ns, &r.name)
                        .await?
                        .map(|m| m.into_iter().map(|(k, v)| (k, v.into_bytes())).collect())
                }
                .ok_or_else(|| SourceError::NotFound(format!("parameters {what}")))?;
                data.into_iter()
                    .map(|(k, v)| (k, Value::String(String::from_utf8_lossy(&v).to_string())))
                    .collect()
            }
        };
        for (k, v) in layer {
            out.entry(k).or_insert(v);
        }
    }
    Ok(out)
}

pub fn fill_absent<M>(vars: &mut M, params: BTreeMap<String, Value>)
where
    M: Extend<(String, Value)> + ParamTarget,
{
    let missing: Vec<(String, Value)> = params.into_iter().filter(|(k, _)| !vars.has(k)).collect();
    vars.extend(missing);
}

pub trait ParamTarget {
    fn has(&self, key: &str) -> bool;
}

impl ParamTarget for BTreeMap<String, Value> {
    fn has(&self, key: &str) -> bool {
        self.contains_key(key)
    }
}

impl ParamTarget for std::collections::HashMap<String, Value> {
    fn has(&self, key: &str) -> bool {
        self.contains_key(key)
    }
}

#[cfg(test)]
pub(crate) mod fake {
    use super::*;

    #[derive(Default)]
    pub struct FakeReads {
        pub config_maps: BTreeMap<(String, String), BTreeMap<String, String>>,
        pub secrets: BTreeMap<(String, String), BTreeMap<String, Vec<u8>>>,
    }

    #[async_trait]
    impl ClusterReads for FakeReads {
        async fn config_map(
            &self,
            ns: &str,
            name: &str,
        ) -> Result<Option<BTreeMap<String, String>>, SourceError> {
            Ok(self
                .config_maps
                .get(&(ns.to_string(), name.to_string()))
                .cloned())
        }
        async fn secret(
            &self,
            ns: &str,
            name: &str,
        ) -> Result<Option<BTreeMap<String, Vec<u8>>>, SourceError> {
            Ok(self
                .secrets
                .get(&(ns.to_string(), name.to_string()))
                .cloned())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fake::FakeReads;
    use super::*;
    use crate::crd::ParametersObjectRef;
    use serde_json::json;

    fn obj(name: &str, key: Option<&str>) -> ParametersObjectRef {
        ParametersObjectRef {
            name: name.into(),
            namespace: None,
            key: key.map(str::to_string),
        }
    }

    #[tokio::test]
    async fn parameters_fill_only_absent_keys_and_earlier_entries_win() {
        let mut reads = FakeReads::default();
        reads.config_maps.insert(
            ("env".into(), "values".into()),
            [(
                "values.yaml".to_string(),
                "instance_class: db.t4g.small\nallocated_storage: 50\nname: from-cm\n".to_string(),
            )]
            .into(),
        );
        reads.secrets.insert(
            ("env".into(), "creds".into()),
            [
                ("master_username".to_string(), b"admin".to_vec()),
                ("name".to_string(), b"from-secret".to_vec()),
            ]
            .into(),
        );
        let params = vec![
            ParametersFrom {
                config_map_ref: Some(obj("values", Some("values.yaml"))),
                secret_ref: None,
            },
            ParametersFrom {
                config_map_ref: None,
                secret_ref: Some(obj("creds", None)),
            },
        ];
        let got = resolve(&params, "env", &reads).await.unwrap();
        assert_eq!(got["instance_class"], json!("db.t4g.small"));
        assert_eq!(got["allocated_storage"], json!(50));
        assert_eq!(got["name"], json!("from-cm"));
        assert_eq!(got["master_username"], json!("admin"));

        let mut vars: BTreeMap<String, Value> =
            [("instance_class".to_string(), json!("db.r6g.large"))].into();
        fill_absent(&mut vars, got);
        assert_eq!(vars["instance_class"], json!("db.r6g.large"));
        assert_eq!(vars["allocated_storage"], json!(50));
    }

    #[tokio::test]
    async fn a_missing_parameters_object_is_a_typed_refusal() {
        let reads = FakeReads::default();
        let params = vec![ParametersFrom {
            config_map_ref: Some(obj("gone", None)),
            secret_ref: None,
        }];
        assert!(matches!(
            resolve(&params, "env", &reads).await,
            Err(SourceError::NotFound(_))
        ));
        let both = vec![ParametersFrom {
            config_map_ref: Some(obj("a", None)),
            secret_ref: Some(obj("b", None)),
        }];
        assert!(matches!(
            resolve(&both, "env", &reads).await,
            Err(SourceError::Malformed(_))
        ));
    }
}
