use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use magma_apply::intent::{Found, Intent, PartFinder};
use magma_types::ProviderInstance;
use roles_anywhere::eks::{HeaderRequest, StaticCredentials, sign_header_request};
use serde_json::{Value, json};

use crate::controller::adopt::aws_keys;
use crate::source::creds::{parse_sts_json, sts_web_identity_request};
use crate::source::fetch::{HttpTransport, Request, Transport, TransportError};

const LIMIT: u64 = 4 * 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(20);
const MAX_PAGES: usize = 100;
const CLOCK_SKEW_SECS: i64 = 300;

struct Service {
    host: &'static str,
    region: &'static str,
    signed_as: &'static str,
    target: &'static str,
}

const GLOBAL_ACCELERATOR: Service = Service {
    host: "globalaccelerator.us-west-2.amazonaws.com",
    region: "us-west-2",
    signed_as: "globalaccelerator",
    target: "GlobalAccelerator_V20180706",
};

struct Parent {
    declared: &'static str,
    asked: &'static str,
}

struct Rule {
    type_name: &'static str,
    service: &'static Service,
    list: &'static str,
    parent: Option<Parent>,
    items: &'static str,
    id: &'static str,
    born: Option<&'static str>,
    tags: Option<&'static str>,
    same: fn(&Value, &Value, Option<&str>) -> Result<bool, String>,
}

const RULES: &[Rule] = &[
    Rule {
        type_name: "aws_globalaccelerator_accelerator",
        service: &GLOBAL_ACCELERATOR,
        list: "ListAccelerators",
        parent: None,
        items: "Accelerators",
        id: "AcceleratorArn",
        born: Some("CreatedTime"),
        tags: Some("ListTagsForResource"),
        same: |declared, found, _| {
            let name = text(declared, "name").ok_or("it declares no name")?;
            Ok(found["Name"].as_str() == Some(name))
        },
    },
    Rule {
        type_name: "aws_globalaccelerator_listener",
        service: &GLOBAL_ACCELERATOR,
        list: "ListListeners",
        parent: Some(Parent {
            declared: "accelerator_arn",
            asked: "AcceleratorArn",
        }),
        items: "Listeners",
        id: "ListenerArn",
        born: None,
        tags: None,
        same: |declared, found, _| {
            let protocol = text(declared, "protocol").ok_or("it declares no protocol")?;
            let want = ports(&declared["port_range"], "from_port", "to_port")
                .ok_or("its port ranges are not known")?;
            let have = ports(&found["PortRanges"], "FromPort", "ToPort");
            Ok(found["Protocol"].as_str() == Some(protocol) && have == Some(want))
        },
    },
    Rule {
        type_name: "aws_globalaccelerator_endpoint_group",
        service: &GLOBAL_ACCELERATOR,
        list: "ListEndpointGroups",
        parent: Some(Parent {
            declared: "listener_arn",
            asked: "ListenerArn",
        }),
        items: "EndpointGroups",
        id: "EndpointGroupArn",
        born: None,
        tags: None,
        same: |declared, found, region| {
            let region = text(declared, "endpoint_group_region")
                .or(region)
                .ok_or("its region is not known")?;
            Ok(found["EndpointGroupRegion"].as_str() == Some(region))
        },
    },
];

fn text<'v>(v: &'v Value, key: &str) -> Option<&'v str> {
    v.get(key)?.as_str().filter(|s| !s.is_empty())
}

fn number(v: &Value) -> Option<i64> {
    v.as_i64().or_else(|| v.as_str()?.parse().ok())
}

fn ports(v: &Value, from: &str, to: &str) -> Option<Vec<(i64, i64)>> {
    let one = |r: &Value| Some((number(&r[from])?, number(&r[to])?));
    let mut out = match v {
        Value::Array(all) => all.iter().map(one).collect::<Option<Vec<_>>>()?,
        Value::Object(_) => vec![one(v)?],
        _ => return None,
    };
    out.sort_unstable();
    (!out.is_empty()).then_some(out)
}

enum Refused {
    ParentGone,
    Other(String),
}

pub struct AwsPartFinder {
    transport: Arc<dyn Transport>,
    provider_configs: BTreeMap<String, Value>,
}

impl AwsPartFinder {
    #[must_use]
    pub fn new(provider_configs: BTreeMap<String, Value>) -> Self {
        Self::over(Arc::new(HttpTransport::new()), provider_configs)
    }

    #[must_use]
    pub fn over(
        transport: Arc<dyn Transport>,
        provider_configs: BTreeMap<String, Value>,
    ) -> Self {
        Self {
            transport,
            provider_configs,
        }
    }

    async fn send(&self, req: &Request) -> Result<(u16, Value), String> {
        let resp = self
            .transport
            .send(req, LIMIT, TIMEOUT)
            .await
            .map_err(|e| match e {
                TransportError::TooLarge => "the answer is too large".to_string(),
                TransportError::TimedOut => "no answer in time".to_string(),
                TransportError::Other(why) => why,
            })?;
        let body = serde_json::from_slice(&resp.body).unwrap_or(Value::Null);
        Ok((resp.status, body))
    }

    async fn login(&self, cfg: &Value) -> Result<StaticCredentials, String> {
        let wi = &cfg["assume_role_with_web_identity"][0];
        let (Some(role), Some(file)) =
            (text(wi, "role_arn"), text(wi, "web_identity_token_file"))
        else {
            return aws_keys(cfg).ok_or_else(|| "it has no keys".to_string());
        };
        let token = tokio::fs::read_to_string(file)
            .await
            .map_err(|e| format!("token file {file}: {e}"))?;
        let session = text(wi, "session_name").unwrap_or("pangea");
        let req = sts_web_identity_request(role, session, token.trim(), text(cfg, "region"));
        let (status, body) = self.send(&req).await?;
        if status != 200 {
            return Err(format!("the login answered {status}"));
        }
        parse_sts_json(body.to_string().as_bytes())
            .map(|session| session.signing())
            .map_err(|e| e.to_string())
    }

    async fn call(
        &self,
        creds: &StaticCredentials,
        service: &Service,
        action: &str,
        body: &Value,
    ) -> Result<Value, Refused> {
        let body = body.to_string();
        let signed = sign_header_request(
            creds,
            &HeaderRequest {
                method: "POST",
                host: service.host,
                path: "/",
                headers: vec![
                    (
                        "content-type".into(),
                        "application/x-amz-json-1.1".into(),
                    ),
                    (
                        "x-amz-target".into(),
                        format!("{}.{action}", service.target),
                    ),
                ],
                body: &body,
            },
            service.region,
            service.signed_as,
            Utc::now(),
        );
        let req = Request {
            method: "POST",
            url: signed.url,
            headers: signed
                .headers
                .into_iter()
                .filter(|(k, _)| k != "host")
                .collect(),
            body: Some(signed.body.into_bytes()),
        };
        let (status, answer) = self.send(&req).await.map_err(Refused::Other)?;
        if status == 200 {
            return Ok(answer);
        }
        let kind = answer["__type"].as_str().unwrap_or("no type");
        let kind = kind.rsplit('#').next().unwrap_or(kind);
        if kind.ends_with("NotFoundException") {
            return Err(Refused::ParentGone);
        }
        let said = answer["message"]
            .as_str()
            .or(answer["Message"].as_str())
            .unwrap_or("");
        Err(Refused::Other(format!("{action}: {status} {kind} {said}")))
    }

    async fn look(
        &self,
        rule: &Rule,
        intent: &Intent,
        declared: &Value,
        cfg: &Value,
    ) -> Result<Vec<String>, Refused> {
        let creds = self.login(cfg).await.map_err(Refused::Other)?;
        let mut ask = json!({ "MaxResults": 100 });
        if let Some(parent) = &rule.parent {
            let id = text(declared, parent.declared)
                .ok_or_else(|| Refused::Other(format!("{} is not known", parent.declared)))?;
            ask[parent.asked] = json!(id);
        }
        let mut ids = Vec::new();
        for _ in 0..MAX_PAGES {
            let page = self.call(&creds, rule.service, rule.list, &ask).await?;
            let items = page[rule.items].as_array().ok_or_else(|| {
                Refused::Other(format!("{} answered without {}", rule.list, rule.items))
            })?;
            for item in items {
                if !(rule.same)(declared, item, text(cfg, "region")).map_err(Refused::Other)?
                    || !born_after(rule, item, intent.sent_at)?
                {
                    continue;
                }
                let id = text(item, rule.id)
                    .ok_or_else(|| Refused::Other(format!("a part without {}", rule.id)))?;
                if self.tagged(rule, &creds, declared, id).await? {
                    ids.push(id.to_string());
                }
            }
            match text(&page, "NextToken") {
                Some(next) => ask["NextToken"] = json!(next),
                None => return Ok(ids),
            }
        }
        Err(Refused::Other(format!("{} has no end", rule.list)))
    }

    async fn tagged(
        &self,
        rule: &Rule,
        creds: &StaticCredentials,
        declared: &Value,
        id: &str,
    ) -> Result<bool, Refused> {
        let (Some(action), Some(want)) = (rule.tags, declared["tags"].as_object()) else {
            return Ok(true);
        };
        let ask = json!({ "ResourceArn": id });
        let answer = match self.call(creds, rule.service, action, &ask).await {
            Ok(answer) => answer,
            Err(Refused::ParentGone) => return Ok(false),
            Err(e) => return Err(e),
        };
        let have = answer["Tags"].as_array().cloned().unwrap_or_default();
        Ok(want
            .iter()
            .all(|(k, v)| have.iter().any(|t| t["Key"] == **k && t["Value"] == *v)))
    }
}

fn born_after(rule: &Rule, item: &Value, sent_at: DateTime<Utc>) -> Result<bool, Refused> {
    let Some(key) = rule.born else {
        return Ok(true);
    };
    let born = item[key]
        .as_f64()
        .ok_or_else(|| Refused::Other(format!("a part without {key}")))?;
    Ok(born >= (sent_at.timestamp() - CLOCK_SKEW_SECS) as f64)
}

fn no_login(cfg: &Value) -> Option<&'static str> {
    if cfg["assume_role"][0].is_object() {
        return Some("its login goes through a second role, which the lookup cannot take");
    }
    let keys = aws_keys(cfg).is_some();
    let token = text(&cfg["assume_role_with_web_identity"][0], "role_arn").is_some();
    (!keys && !token).then_some("its login is not one the lookup can use")
}

#[async_trait]
impl PartFinder for AwsPartFinder {
    async fn find(&self, intent: &Intent, declared: &Value, provider: &ProviderInstance) -> Found {
        let type_name = &intent.address.type_id.0;
        let Some(rule) = RULES.iter().find(|r| r.type_name == type_name) else {
            return Found::NoRule(format!("there is no rule to look up a {type_name}"));
        };
        if provider.alias().is_some() {
            return Found::NoRule("it uses a second login of its provider".to_string());
        }
        let cfg = self
            .provider_configs
            .get(provider.name())
            .unwrap_or(&Value::Null);
        if let Some(why) = no_login(cfg) {
            return Found::NoRule(why.to_string());
        }
        match self.look(rule, intent, declared, cfg).await {
            Ok(ids) if ids.is_empty() => Found::Nothing,
            Ok(ids) => Found::These(ids),
            Err(Refused::ParentGone) => Found::Nothing,
            Err(Refused::Other(why)) => Found::Unanswered(why),
        }
    }
}

#[cfg(test)]
#[path = "part_finder_tests.rs"]
mod tests;
