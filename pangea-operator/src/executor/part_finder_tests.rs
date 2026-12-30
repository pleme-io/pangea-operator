use std::sync::Mutex;

use magma_types::{ModulePath, ResourceAddress, ResourceKind, ResourceTypeId};

use super::*;
use crate::source::fetch::Response;

type Answers = Vec<(&'static str, u16, Value)>;

struct Script {
    answers: Mutex<Answers>,
    asked: Mutex<Vec<(String, Value, bool)>>,
}

#[async_trait]
impl Transport for Script {
    async fn send(
        &self,
        req: &Request,
        _: u64,
        _: Duration,
    ) -> Result<Response, TransportError> {
        let header = |n: &str| req.headers.iter().find(|(k, _)| k == n).map(|h| h.1.clone());
        let action = header("x-amz-target").map_or("login".to_string(), |t| {
            t.rsplit('.').next().unwrap().to_string()
        });
        let body = serde_json::from_slice(req.body.as_deref().unwrap()).unwrap_or(Value::Null);
        let session = header("x-amz-security-token").as_deref() == Some("session");
        self.asked.lock().unwrap().push((action.clone(), body, session));
        let mut answers = self.answers.lock().unwrap();
        let at = answers
            .iter()
            .position(|a| a.0 == action)
            .ok_or_else(|| TransportError::Other(format!("nothing answers {action}")))?;
        let (_, status, body) = answers.remove(at);
        Ok(Response {
            status,
            headers: BTreeMap::new(),
            body: body.to_string().into_bytes(),
        })
    }
}

fn keys() -> Value {
    json!({ "region": "eu-west-1", "access_key": "a", "secret_key": "s", "token": "session" })
}

fn intent(kind: &str) -> Intent {
    Intent {
        address: ResourceAddress {
            module: ModulePath::root(),
            kind: ResourceKind::Managed,
            type_id: ResourceTypeId(format!("aws_{kind}")),
            name: "one".into(),
            key: None,
        },
        sent_at: DateTime::from_timestamp(1_000_000, 0).unwrap(),
        prior_id: None,
    }
}

async fn asked(
    kind: &str,
    declared: Value,
    cfg: Value,
    answers: Answers,
) -> (Found, Vec<(String, Value, bool)>) {
    let script = Arc::new(Script {
        answers: Mutex::new(answers),
        asked: Mutex::new(Vec::new()),
    });
    let finder = AwsPartFinder::over(script.clone(), BTreeMap::from([("aws".to_string(), cfg)]));
    let found = finder
        .find(
            &intent(kind),
            &declared,
            &ProviderInstance::implied_by_type("aws_x"),
        )
        .await;
    let asked = script.asked.lock().unwrap().clone();
    (found, asked)
}

fn accelerator(arn: &str, name: &str, born: f64) -> Value {
    json!({ "AcceleratorArn": arn, "Name": name, "CreatedTime": born })
}

fn tags(owner: &str) -> Value {
    json!({ "Tags": [{ "Key": "owner", "Value": owner }, { "Key": "more", "Value": "x" }] })
}

fn these(ids: &[&str]) -> Found {
    Found::These(ids.iter().map(|i| i.to_string()).collect())
}

#[tokio::test]
async fn an_accelerator_is_ours_by_name_time_and_tags_on_every_page() {
    let declared = json!({ "name": "edge", "tags": { "owner": "me" } });
    let (found, asked) = asked(
        "globalaccelerator_accelerator",
        declared,
        keys(),
        vec![
            (
                "ListAccelerators",
                200,
                json!({ "NextToken": "n", "Accelerators": [
                    accelerator("old", "edge", 900_000.0),
                    accelerator("other-name", "edge2", 1_000_001.0),
                    accelerator("other-owner", "edge", 1_000_001.0),
                ]}),
            ),
            (
                "ListAccelerators",
                200,
                json!({ "Accelerators": [accelerator("mine", "edge", 1_000_002.5)] }),
            ),
            ("ListTagsForResource", 200, tags("you")),
            ("ListTagsForResource", 200, tags("me")),
        ],
    )
    .await;
    assert_eq!(found, these(&["mine"]));
    let tagged: Vec<_> = asked
        .iter()
        .filter(|a| a.0 == "ListTagsForResource")
        .map(|a| a.1["ResourceArn"].as_str().unwrap())
        .collect();
    assert_eq!(tagged, ["other-owner", "mine"]);
    let pages: Vec<_> = asked.iter().filter(|a| a.0 == "ListAccelerators").collect();
    assert_eq!(pages[1].1["NextToken"], "n");
    assert!(asked.iter().all(|a| a.2), "the session is sent along");
}

#[tokio::test]
async fn an_accelerator_without_tags_goes_by_name_and_time() {
    let answer = json!({ "Accelerators": [accelerator("mine", "edge", 999_990.0)] });
    let (found, asked) = asked(
        "globalaccelerator_accelerator",
        json!({ "name": "edge" }),
        keys(),
        vec![("ListAccelerators", 200, answer)],
    )
    .await;
    assert_eq!(found, these(&["mine"]));
    assert_eq!(asked.len(), 1);
}

fn listeners() -> Answers {
    vec![(
        "ListListeners",
        200,
        json!({ "Listeners": [
            { "ListenerArn": "udp", "Protocol": "UDP", "PortRanges": [{ "FromPort": 443, "ToPort": 443 }] },
            { "ListenerArn": "more", "Protocol": "TCP", "PortRanges": [
                { "FromPort": 443, "ToPort": 443 }, { "FromPort": 80, "ToPort": 80 }] },
            { "ListenerArn": "mine", "Protocol": "TCP", "PortRanges": [{ "FromPort": 443, "ToPort": 443 }] },
        ]}),
    )]
}

#[tokio::test]
async fn a_listener_is_looked_up_below_its_accelerator_by_ports_and_protocol() {
    for range in [
        json!([{ "from_port": 443, "to_port": 443 }]),
        json!({ "from_port": "443", "to_port": "443" }),
    ] {
        let declared = json!({ "accelerator_arn": "top", "protocol": "TCP", "port_range": range });
        let (found, asked) =
            asked("globalaccelerator_listener", declared, keys(), listeners()).await;
        assert_eq!(found, these(&["mine"]));
        assert_eq!(asked[0].1["AcceleratorArn"], "top");
    }
}

#[tokio::test]
async fn an_endpoint_group_goes_by_its_region_or_the_one_of_the_provider() {
    let groups = json!({ "EndpointGroups": [
        { "EndpointGroupArn": "here", "EndpointGroupRegion": "eu-west-1" },
        { "EndpointGroupArn": "there", "EndpointGroupRegion": "us-east-1" },
    ]});
    for (declared, id) in [
        (json!({ "listener_arn": "l" }), "here"),
        (
            json!({ "listener_arn": "l", "endpoint_group_region": "us-east-1" }),
            "there",
        ),
    ] {
        let answers = vec![("ListEndpointGroups", 200, groups.clone())];
        let (found, _) =
            asked("globalaccelerator_endpoint_group", declared, keys(), answers).await;
        assert_eq!(found, these(&[id]));
    }
}

#[tokio::test]
async fn a_parent_that_is_gone_means_nothing_and_a_refusal_means_unanswered() {
    let declared = json!({ "listener_arn": "l", "endpoint_group_region": "r" });
    let gone = json!({ "__type": "com.x#ListenerNotFoundException" });
    let denied = json!({ "__type": "AccessDeniedException", "Message": "not allowed" });
    let kind = "globalaccelerator_endpoint_group";
    let (found, _) = asked(
        kind,
        declared.clone(),
        keys(),
        vec![("ListEndpointGroups", 400, gone)],
    )
    .await;
    assert_eq!(found, Found::Nothing);
    let (found, _) = asked(
        kind,
        declared.clone(),
        keys(),
        vec![("ListEndpointGroups", 400, denied)],
    )
    .await;
    let Found::Unanswered(why) = found else {
        panic!("{found:?}")
    };
    assert!(why.contains("AccessDeniedException not allowed"), "{why}");
    let (found, _) = asked(
        kind,
        declared,
        keys(),
        vec![("ListEndpointGroups", 200, json!({}))],
    )
    .await;
    assert!(matches!(found, Found::Unanswered(_)), "{found:?}");
}

#[tokio::test]
async fn the_login_of_the_pod_is_traded_for_a_session() {
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(file.path(), "pod-token\n").unwrap();
    let cfg = json!({ "region": "us-east-1", "assume_role_with_web_identity": [{
        "role_arn": "arn:aws:iam::1:role/r",
        "web_identity_token_file": file.path(),
        "session_name": "me",
    }]});
    let session = json!({ "AssumeRoleWithWebIdentityResponse": {
        "AssumeRoleWithWebIdentityResult": { "Credentials": {
            "AccessKeyId": "k", "SecretAccessKey": "s", "SessionToken": "session" }}}});
    let (found, asked) = asked(
        "globalaccelerator_accelerator",
        json!({ "name": "edge" }),
        cfg,
        vec![
            ("login", 200, session),
            ("ListAccelerators", 200, json!({ "Accelerators": [] })),
        ],
    )
    .await;
    assert_eq!(found, Found::Nothing);
    assert_eq!(asked[0].0, "login");
    assert!(asked[1].2);
}

#[tokio::test]
async fn what_cannot_be_looked_up_says_so_and_asks_nothing() {
    let second = json!({ "access_key": "a", "secret_key": "s", "assume_role": [{ "role_arn": "r" }] });
    for (kind, cfg) in [
        ("s3_bucket", keys()),
        ("globalaccelerator_accelerator", json!({})),
        ("globalaccelerator_accelerator", second),
    ] {
        let (found, asked) = asked(kind, json!({ "name": "x" }), cfg, Vec::new()).await;
        assert!(matches!(found, Found::NoRule(_)), "{found:?}");
        assert!(asked.is_empty());
    }
}
