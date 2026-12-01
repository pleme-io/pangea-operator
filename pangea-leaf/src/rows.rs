use std::collections::BTreeMap;

use serde_json::{json, Map, Value};

use crate::admit::{Candidate, Caps, InFlight, PriorityMode, WorkClass};
use crate::drift::DriftLeaf;
use crate::rollup::{LeafState, LeafView};

#[must_use]
pub fn text(v: &Value) -> String {
    v.as_str().expect("text").to_string()
}

#[must_use]
pub fn texts(v: &Value) -> Vec<String> {
    v.as_array().expect("list").iter().map(text).collect()
}

#[must_use]
pub fn class_of(v: &Value) -> WorkClass {
    match v.as_str().expect("class") {
        "apply" => WorkClass::Apply,
        "change" => WorkClass::Change,
        "unblocked" => WorkClass::Unblocked,
        "retry" => WorkClass::Retry,
        _ => WorkClass::Drift,
    }
}

#[must_use]
pub fn counts(v: &Value) -> BTreeMap<String, usize> {
    v.as_object()
        .map(|m| {
            m.iter()
                .map(|(k, n)| (k.clone(), n.as_u64().expect("count") as usize))
                .collect()
        })
        .unwrap_or_default()
}

#[must_use]
pub fn state_of(v: &Value) -> LeafState {
    let text = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
    match v["kind"].as_str().expect("state kind") {
        "ready" => LeafState::Ready,
        "planning" => LeafState::Planning,
        "applying" => LeafState::Applying,
        "failed" => LeafState::Failed {
            reason: text("reason").unwrap_or_default(),
            since: text("since"),
        },
        "stalled" => LeafState::Stalled {
            state: text("state").unwrap_or_default(),
            since: text("since"),
        },
        _ => LeafState::RateLimited {
            until: text("until").unwrap_or_default(),
        },
    }
}

#[must_use]
pub fn admit_row(row: &Value) -> (Vec<Candidate>, Caps, InFlight) {
    let candidates = row["candidates"]
        .as_array()
        .expect("candidates")
        .iter()
        .map(|x| Candidate {
            name: text(&x["name"]),
            scope: text(&x["scope"]),
            credential: x["credential"].as_str().map(str::to_string),
            class: class_of(&x["class"]),
            depth: x["depth"].as_u64().unwrap_or(0) as u32,
            since: x["since"].as_u64().unwrap_or(0),
        })
        .collect();
    let k = &row["caps"];
    let caps = Caps {
        global: k["global"].as_u64().expect("global") as usize,
        per_scope: k["per_scope"].as_u64().expect("per_scope") as usize,
        scope_caps: counts(&k["scope_caps"]),
        per_credential: k["per_credential"].as_u64().unwrap_or(0) as usize,
        drift_share_permille: k["drift_share_permille"].as_u64().unwrap_or(500) as u16,
        priority: PriorityMode::parse(k["priority"].as_str().unwrap_or("on")).expect("priority"),
    };
    let f = &row["in_flight"];
    let in_flight = InFlight {
        total: f["total"].as_u64().unwrap_or(0) as usize,
        by_scope: counts(&f["by_scope"]),
        drift_by_scope: counts(&f["drift_by_scope"]),
        by_credential: counts(&f["by_credential"]),
    };
    (candidates, caps, in_flight)
}

#[must_use]
pub fn drift_row(row: &Value) -> (Vec<DriftLeaf>, u64, u64) {
    let leaves = row["leaves"]
        .as_array()
        .expect("leaves")
        .iter()
        .map(|l| DriftLeaf {
            name: text(&l["name"]),
            last_check: l["last_check"].as_u64(),
        })
        .collect();
    (
        leaves,
        row["now"].as_u64().expect("now"),
        row["interval"].as_u64().expect("interval"),
    )
}

#[must_use]
pub fn judge_row(row: &Value) -> (Vec<LeafView>, usize) {
    let leaves = row["leaves"]
        .as_array()
        .expect("leaves")
        .iter()
        .map(|l| LeafView {
            name: text(&l["name"]),
            state: state_of(&l["state"]),
            upstreams: texts(&l["upstreams"]),
        })
        .collect();
    (leaves, row["cap"].as_u64().unwrap_or(50) as usize)
}

fn counts_json(m: &BTreeMap<String, usize>) -> Value {
    Value::Object(m.iter().map(|(k, n)| (k.clone(), json!(n))).collect())
}

#[must_use]
pub fn admit_json(candidates: &[Candidate], caps: &Caps, in_flight: &InFlight) -> Value {
    json!({
        "candidates": candidates.iter().map(|c| json!({
            "name": c.name,
            "scope": c.scope,
            "credential": c.credential,
            "class": c.class.as_str(),
            "depth": c.depth,
            "since": c.since,
        })).collect::<Vec<_>>(),
        "caps": {
            "global": caps.global,
            "per_scope": caps.per_scope,
            "scope_caps": counts_json(&caps.scope_caps),
            "per_credential": caps.per_credential,
            "drift_share_permille": caps.drift_share_permille,
            "priority": match caps.priority {
                PriorityMode::On => "on",
                PriorityMode::Off => "off",
            },
        },
        "in_flight": {
            "total": in_flight.total,
            "by_scope": counts_json(&in_flight.by_scope),
            "drift_by_scope": counts_json(&in_flight.drift_by_scope),
            "by_credential": counts_json(&in_flight.by_credential),
        },
    })
}

fn drift_leaf_json(l: &DriftLeaf) -> Value {
    json!({"name": l.name, "last_check": l.last_check})
}

#[must_use]
pub fn drift_json(leaves: &[DriftLeaf], now: u64, interval_secs: u64) -> Value {
    json!({
        "leaves": leaves.iter().map(drift_leaf_json).collect::<Vec<_>>(),
        "now": now,
        "interval": interval_secs,
    })
}

#[must_use]
pub fn drift_wait_json(
    leaf: &DriftLeaf,
    siblings: &[String],
    now: u64,
    interval_secs: u64,
) -> Value {
    json!({
        "leaf": drift_leaf_json(leaf),
        "siblings": siblings,
        "now": now,
        "interval": interval_secs,
    })
}

#[must_use]
pub fn state_json(s: &LeafState) -> Value {
    let mut m = Map::new();
    let mut put = |k: &str, v: &str| {
        m.insert(k.to_string(), Value::String(v.to_string()));
    };
    match s {
        LeafState::Ready => put("kind", "ready"),
        LeafState::Planning => put("kind", "planning"),
        LeafState::Applying => put("kind", "applying"),
        LeafState::Failed { reason, since } => {
            put("kind", "failed");
            put("reason", reason);
            if let Some(t) = since {
                put("since", t);
            }
        }
        LeafState::Stalled { state, since } => {
            put("kind", "stalled");
            put("state", state);
            if let Some(t) = since {
                put("since", t);
            }
        }
        LeafState::RateLimited { until } => {
            put("kind", "rateLimited");
            put("until", until);
        }
    }
    Value::Object(m)
}

#[must_use]
pub fn judge_json(leaves: &[LeafView], cap: usize) -> Value {
    json!({
        "leaves": leaves.iter().map(|l| json!({
            "name": l.name,
            "state": state_json(&l.state),
            "upstreams": l.upstreams,
        })).collect::<Vec<_>>(),
        "cap": cap,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_row_reads_back_to_the_values_it_was_written_from() {
        let cands = vec![
            Candidate {
                name: "a".into(),
                scope: "s".into(),
                credential: Some("c".into()),
                class: WorkClass::Unblocked,
                depth: 2,
                since: 9,
            },
            Candidate {
                name: "b".into(),
                scope: "t".into(),
                credential: None,
                class: WorkClass::Drift,
                depth: 0,
                since: 1,
            },
        ];
        let caps = Caps {
            global: 7,
            per_scope: 3,
            scope_caps: BTreeMap::from([("s".to_string(), 1)]),
            per_credential: 2,
            drift_share_permille: 250,
            priority: PriorityMode::Off,
        };
        let in_flight = InFlight {
            total: 1,
            by_scope: BTreeMap::from([("s".to_string(), 1)]),
            drift_by_scope: BTreeMap::new(),
            by_credential: BTreeMap::from([("c".to_string(), 1)]),
        };
        assert_eq!(
            admit_row(&admit_json(&cands, &caps, &in_flight)),
            (cands, caps, in_flight)
        );
        let leaves = vec![
            DriftLeaf {
                name: "x".into(),
                last_check: None,
            },
            DriftLeaf {
                name: "y".into(),
                last_check: Some(5),
            },
        ];
        assert_eq!(drift_row(&drift_json(&leaves, 10, 60)), (leaves, 10, 60));
        let views: Vec<LeafView> = [
            LeafState::Ready,
            LeafState::Planning,
            LeafState::Applying,
            LeafState::Failed {
                reason: "r".into(),
                since: None,
            },
            LeafState::Stalled {
                state: "Planning".into(),
                since: Some("t".into()),
            },
            LeafState::RateLimited { until: "u".into() },
        ]
        .into_iter()
        .enumerate()
        .map(|(i, state)| LeafView {
            name: format!("l{i}"),
            state,
            upstreams: vec![format!("l{}", i + 1)],
        })
        .collect();
        assert_eq!(judge_row(&judge_json(&views, 3)), (views, 3));
    }
}
