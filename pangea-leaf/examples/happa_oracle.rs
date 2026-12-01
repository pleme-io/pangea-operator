use std::collections::BTreeSet;

use pangea_leaf::address::{leaf_key, LeafKey};
use pangea_leaf::admission::{decide_with, skip_declaration, Admission, AdmissionMode, Fix};
use pangea_leaf::admit::admit;
use pangea_leaf::classify::classify;
use pangea_leaf::dag::{DagError, TemplateDag};
use pangea_leaf::drift::drift_due;
use pangea_leaf::names::leaf_names;
use pangea_leaf::partition::Partition;
use pangea_leaf::ratchet::{next_status, CycleWindow, LeafStatus};
use pangea_leaf::rollup::judge;
use pangea_leaf::rows::{admit_row, drift_row, judge_row, text as s, texts as strs};
use pangea_leaf::schedule::{blocked_by, inputs_digest, stale_leaves, Upstream};
use serde_json::{json, Value};

fn opt_u64(v: &Value) -> Option<u64> {
    v.as_u64()
}

fn key_of(v: &Value) -> LeafKey {
    let raw = s(&v["value"]);
    match v["kind"].as_str().expect("kind") {
        "keyed" => LeafKey::Keyed(raw),
        "module" => LeafKey::Module(raw),
        _ => LeafKey::Address(raw),
    }
}

fn key_json(k: &LeafKey) -> Value {
    json!({"kind": k.tag(), "value": k.raw()})
}

fn admission_json(a: &Admission) -> Value {
    match a {
        Admission::Admit => json!({"verdict": "admit"}),
        Admission::AdmitOff => json!({"verdict": "admitOff"}),
        Admission::AdmitGrandfathered => json!({"verdict": "admitGrandfathered"}),
        Admission::AdmitSkipped(r) => json!({"verdict": "admitSkipped", "reason": r.as_str()}),
        Admission::Refuse(m) => json!({"verdict": "refuse", "message": m}),
    }
}

fn main() {
    let path = std::env::args()
        .nth(1)
        .expect("usage: happa_oracle INPUTS.json");
    let input: Value = serde_json::from_str(&std::fs::read_to_string(path).expect("read inputs"))
        .expect("inputs are JSON");
    println!(
        "{}",
        serde_json::to_string_pretty(&answer(&input)).expect("json")
    );
}

fn answer(input: &Value) -> Value {
    let addresses = strs(&input["addresses"]);
    let keys: Vec<Value> = addresses
        .iter()
        .map(|a| key_json(&leaf_key(a).expect("fixture addresses are well formed")))
        .collect();
    let bad: Vec<Value> = strs(&input["bad_addresses"])
        .iter()
        .map(|a| json!(leaf_key(a).expect_err("a bad address").to_string()))
        .collect();

    let mut partition = Partition::build(&addresses).expect("partition");
    let refs: Vec<(LeafKey, LeafKey)> = input["refs"]
        .as_array()
        .expect("refs")
        .iter()
        .map(|p| (key_of(&p[0]), key_of(&p[1])))
        .collect();
    partition.merge(&refs);
    let leaves: Vec<Value> = partition
        .leaves()
        .map(|l| {
            json!({
                "key": key_json(&l.key),
                "merged_from": l.merged_from.iter().map(key_json).collect::<Vec<_>>(),
                "addresses": l.addresses,
            })
        })
        .collect();
    let b = partition.bijection(&addresses);
    let leaf_keys: Vec<LeafKey> = partition.leaves().map(|l| l.key.clone()).collect();
    let names = leaf_names(&s(&input["base"]), &leaf_keys);
    let names_json: Vec<Value> = leaf_keys
        .iter()
        .map(|k| json!([key_json(k), names[k]]))
        .collect();

    let classified: Vec<Value> = input["classify"]
        .as_array()
        .expect("classify")
        .iter()
        .map(|c| {
            let addrs = strs(&c["addresses"]);
            let r = classify(
                addrs.iter().map(String::as_str),
                opt_u64(&c["p95"]),
                opt_u64(&c["budget"]),
            )
            .expect("classify");
            serde_json::to_value(r).expect("classification")
        })
        .collect();

    let named: Vec<Value> = input["names"]
        .as_array()
        .expect("names")
        .iter()
        .map(|n| {
            let ks: Vec<LeafKey> = n["keys"]
                .as_array()
                .expect("keys")
                .iter()
                .map(key_of)
                .collect();
            let m = leaf_names(&s(&n["base"]), &ks);
            json!(ks.iter().map(|k| m[k].clone()).collect::<Vec<_>>())
        })
        .collect();

    let digests: Vec<Value> = input["digests"]
        .as_array()
        .expect("digests")
        .iter()
        .map(|d| {
            let part = |i: usize| d.get(i).filter(|v| !v.is_null());
            json!(inputs_digest(part(0), part(1), part(2)))
        })
        .collect();

    let changed: Vec<Value> = input["changed"]
        .as_array()
        .expect("changed")
        .iter()
        .map(|rows| {
            let rows: Vec<(String, Option<String>, String)> = rows
                .as_array()
                .expect("rows")
                .iter()
                .map(|r| (s(&r[0]), r[1].as_str().map(str::to_string), s(&r[2])))
                .collect();
            json!(stale_leaves(rows.iter().map(|(n, rec, cur)| (
                n.as_str(),
                rec.as_deref(),
                cur.as_str()
            ))))
        })
        .collect();

    let blocked: Vec<Value> = input["blocked"]
        .as_array()
        .expect("blocked")
        .iter()
        .map(|c| {
            let ups: Vec<Upstream> = c["upstreams"]
                .as_array()
                .expect("upstreams")
                .iter()
                .map(|u| Upstream {
                    template: s(&u["template"]),
                    has_mock: u["has_mock"].as_bool().unwrap_or(false),
                })
                .collect();
            let ready: BTreeSet<String> = strs(&c["ready"]).into_iter().collect();
            json!(blocked_by(
                &s(&c["leaf"]),
                &ups,
                &ready,
                c["applying"].as_bool().unwrap_or(false)
            ))
        })
        .collect();

    let admissions: Vec<Value> = input["admission"]
        .as_array()
        .expect("admission")
        .iter()
        .map(|c| {
            let mode = AdmissionMode::parse(&s(&c["mode"])).expect("mode");
            let cls = pangea_leaf::classify::classify_counts(
                c["leaf_keys"].as_u64().expect("leaf_keys") as usize,
                None,
                None,
            );
            let skip = skip_declaration(c["skip"].as_str());
            let fix = Fix {
                workspace: c["workspace"].as_str().map(str::to_string),
                draft: c["draft"].as_str().map(str::to_string),
            };
            admission_json(&decide_with(
                mode,
                c["never_reconciled"].as_bool().expect("never_reconciled"),
                &cls,
                &skip,
                &fix,
            ))
        })
        .collect();

    let ratchets: Vec<Value> = input["ratchet"]
        .as_array()
        .expect("ratchet")
        .iter()
        .map(|c| {
            let prev: Option<LeafStatus> = if c["prev"].is_null() {
                None
            } else {
                Some(serde_json::from_value(c["prev"].clone()).expect("prev status"))
            };
            let st = next_status(
                prev.as_ref(),
                c["leaf_keys"].as_u64().expect("leaf_keys") as u32,
                c["fat"].as_bool().unwrap_or(false),
                opt_u64(&c["p95"]),
                c["tolerance"].as_u64().expect("tolerance") as u32,
                None,
                None,
            );
            serde_json::to_value(st).expect("status")
        })
        .collect();

    let p95s: Vec<Value> = input["p95"]
        .as_array()
        .expect("p95")
        .iter()
        .map(|w| {
            let mut win = CycleWindow::default();
            for ms in w.as_array().expect("samples") {
                win.push(ms.as_u64().expect("ms"));
            }
            json!(win.p95_ms())
        })
        .collect();

    let dags: Vec<Value> = input["dags"]
        .as_array()
        .expect("dags")
        .iter()
        .map(|d| {
            let mut dag = TemplateDag::new();
            for row in d.as_array().expect("rows") {
                dag.add(&s(&row[0]), &strs(&row[1]));
            }
            match dag.apply_order() {
                Ok(o) => json!({"order": o}),
                Err(DagError::Cycle(c)) => json!({"stuck": c}),
            }
        })
        .collect();

    let admitted: Vec<Value> = input["admit"]
        .as_array()
        .expect("admit")
        .iter()
        .map(|c| {
            let (cands, caps, in_flight) = admit_row(c);
            json!(admit(&cands, &caps, &in_flight))
        })
        .collect();

    let judged: Vec<Value> = input["judge"]
        .as_array()
        .expect("judge")
        .iter()
        .map(|c| {
            let (views, cap) = judge_row(c);
            serde_json::to_value(judge(&views, cap)).expect("rollup")
        })
        .collect();

    let drifted: Vec<Value> = input["drift"]
        .as_array()
        .expect("drift")
        .iter()
        .map(|c| {
            let (leaves, now, interval) = drift_row(c);
            json!(drift_due(&leaves, now, interval))
        })
        .collect();

    json!({
        "keys": keys,
        "bad_addresses": bad,
        "leaves": leaves,
        "bijection": b,
        "names_of_leaves": names_json,
        "classify": classified,
        "names": named,
        "digests": digests,
        "changed": changed,
        "blocked": blocked,
        "admission": admissions,
        "ratchet": ratchets,
        "p95": p95s,
        "dags": dags,
        "admit": admitted,
        "judge": judged,
        "drift": drifted,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inputs() -> Value {
        json!({
            "base": "repos",
            "addresses": [
                "github_repository.repos[\"acude\"]",
                "github_branch_protection.main[\"acude\"]",
            ],
            "bad_addresses": ["", "a.b[\"x"],
            "refs": [],
            "classify": [{"addresses": ["a.b[\"x\"]", "c.d[\"x\"]"], "p95": null, "budget": null}],
            "names": [{
                "base": "repos",
                "keys": [
                    {"kind": "keyed", "value": "Akeyless_Cursor"},
                    {"kind": "module", "value": "module.vpc"},
                ],
            }],
            "digests": [[{"x": 1, "y": {"b": 2, "a": 3}}, null, null]],
            "changed": [[["new", null, "d1"], ["same", "d1", "d1"], ["moved", "d0", "d1"]]],
            "blocked": [{
                "leaf": "a",
                "upstreams": [
                    {"template": "u1", "has_mock": false},
                    {"template": "u2", "has_mock": false},
                ],
                "ready": ["u1"],
                "applying": false,
            }],
            "admission": [{"mode": "enforce", "never_reconciled": true, "leaf_keys": 1, "skip": null}],
            "ratchet": [{"prev": null, "leaf_keys": 5, "fat": true, "p95": 1000, "tolerance": 10}],
            "p95": [[7]],
            "dags": [[["app", ["db"]], ["db", ["vpc"]]]],
            "admit": [{
                "candidates": [
                    {"name": "drift-00", "scope": "ws", "class": "drift", "since": 0},
                    {"name": "drift-01", "scope": "ws", "class": "drift", "since": 1},
                    {"name": "drift-02", "scope": "ws", "class": "drift", "since": 2},
                    {"name": "changed", "scope": "ws", "class": "change", "since": 100},
                ],
                "caps": {"global": 4, "per_scope": 4},
                "in_flight": {},
            }],
            "judge": [{
                "leaves": [
                    {"name": "a", "state": {"kind": "ready"}, "upstreams": []},
                    {
                        "name": "b",
                        "state": {"kind": "failed", "reason": "ImportAbsent", "since": "t1"},
                        "upstreams": [],
                    },
                    {"name": "c", "state": {"kind": "ready"}, "upstreams": ["b"]},
                    {"name": "d", "state": {"kind": "planning"}, "upstreams": ["c"]},
                    {"name": "e", "state": {"kind": "ready"}, "upstreams": []},
                ],
                "cap": 50,
            }],
            "drift": [{"leaves": [{"name": "a", "last_check": null}], "now": 3600, "interval": 3600}],
        })
    }

    #[test]
    fn each_section_answers_what_happas_differential_recorded_for_that_row() {
        let out = answer(&inputs());
        let acude = json!({"kind": "keyed", "value": "acude"});
        assert_eq!(out["keys"], json!([acude, acude]));
        assert_eq!(
            out["bad_addresses"],
            json!(["empty address", "unterminated string in `a.b[\"x`"])
        );
        assert_eq!(
            out["leaves"],
            json!([{
                "key": acude,
                "merged_from": [],
                "addresses": [
                    "github_branch_protection.main[\"acude\"]",
                    "github_repository.repos[\"acude\"]",
                ],
            }])
        );
        assert_eq!(out["bijection"]["ok"], json!(true));
        assert_eq!(out["bijection"]["countAfter"], json!(2));
        assert_eq!(out["names_of_leaves"], json!([[acude, "repos-acude"]]));
        assert_eq!(
            out["classify"],
            json!([{"budgetMs": null, "cycleP95Ms": null, "fat": false, "leafKeys": 1, "reasons": []}])
        );
        assert_eq!(
            out["names"],
            json!([["repos-akeyless-cursor", "repos-module-vpc"]])
        );
        assert_eq!(out["digests"], json!(["bae585be24c22004c5dee0ee975a5313"]));
        assert_eq!(out["changed"], json!([["moved"]]));
        assert_eq!(out["blocked"], json!([["u2"]]));
        assert_eq!(out["admission"], json!([{"verdict": "admit"}]));
        assert_eq!(
            out["ratchet"],
            json!([{
                "cycleP95Ms": 1000,
                "fat": true,
                "floor": {"cycleP95Ms": 1000, "leafKeys": 5},
                "leafKeys": 5,
                "refusal": null,
            }])
        );
        assert_eq!(out["p95"], json!([7]));
        assert_eq!(out["dags"], json!([{"order": ["vpc", "db", "app"]}]));
        assert_eq!(out["admit"], json!([["changed", "drift-00", "drift-01"]]));
        assert_eq!(
            out["judge"],
            json!([{
                "blocked": [{"by": ["b"], "leaf": "c"}, {"by": ["b"], "leaf": "d"}],
                "counts": {
                    "applying": 0,
                    "blocked": 2,
                    "failed": 1,
                    "planning": 0,
                    "rateLimited": 0,
                    "ready": 2,
                    "stalled": 0,
                },
                "failed": [{"leaf": "b", "reason": "ImportAbsent", "since": "t1"}],
                "total": 5,
                "truncated": 0,
                "verdict": "Partial",
            }])
        );
        assert_eq!(out["drift"], json!([["a"]]));
    }
}
