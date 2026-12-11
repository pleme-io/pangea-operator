use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{mpsc, Mutex, OnceLock};

use blue_lang_host::{Embedded, Entry, Loader, Program};
use pangea_leaf::admit::{Candidate, Caps, InFlight};
use pangea_leaf::drift::DriftLeaf;
use pangea_leaf::memory::{MemoryInputs, WorkerMemory, WorkerMemoryStatus};
use pangea_leaf::rollup::{Held, LeafView, LeavesRollup, Transition};
use pangea_leaf::rows;
use pangea_leaf::series::{Selection, SeriesMode, SeriesRow};
use pangea_leaf::work::{LeafWorkStatus, PendingLeaf};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EngineKind {
    #[default]
    Rust,
    Blue,
}

impl EngineKind {
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "rust" => Some(Self::Rust),
            "blue" => Some(Self::Blue),
            _ => None,
        }
    }
}

pub trait LeafEngine: Send + Sync {
    fn name(&self) -> &'static str;

    fn admit(&self, candidates: &[Candidate], caps: &Caps, in_flight: &InFlight) -> Vec<String>;

    fn drift_due(&self, leaves: &[DriftLeaf], now: u64, interval_secs: u64) -> Vec<String>;

    fn drift_wait(
        &self,
        leaf: &DriftLeaf,
        siblings: &[String],
        now: u64,
        interval_secs: u64,
    ) -> u64;

    fn judge(&self, leaves: &[LeafView], cap: usize) -> LeavesRollup;

    fn transitions(&self, prev: &BTreeMap<String, Held>, leaves: &[LeafView]) -> Vec<Transition>;

    fn series(&self, rows: &[SeriesRow], mode: SeriesMode, max: usize) -> Selection;

    fn work(
        &self,
        pending: &[PendingLeaf],
        rates: &BTreeMap<String, f64>,
        horizon_secs: u64,
        target: u64,
        bounds: (u32, u32),
    ) -> LeafWorkStatus;

    fn memory(&self, setting: WorkerMemory, inputs: &MemoryInputs) -> WorkerMemoryStatus;
}

pub struct RustEngine;

impl LeafEngine for RustEngine {
    fn name(&self) -> &'static str {
        "rust"
    }

    fn admit(&self, candidates: &[Candidate], caps: &Caps, in_flight: &InFlight) -> Vec<String> {
        pangea_leaf::admit::admit(candidates, caps, in_flight)
    }

    fn drift_due(&self, leaves: &[DriftLeaf], now: u64, interval_secs: u64) -> Vec<String> {
        pangea_leaf::drift::drift_due(leaves, now, interval_secs)
    }

    fn drift_wait(
        &self,
        leaf: &DriftLeaf,
        siblings: &[String],
        now: u64,
        interval_secs: u64,
    ) -> u64 {
        let placed = pangea_leaf::drift::offsets(
            siblings
                .iter()
                .map(String::as_str)
                .chain(std::iter::once(leaf.name.as_str())),
            interval_secs,
        );
        placed.get(&leaf.name).map_or(0, |offset| {
            pangea_leaf::drift::next_due_in(*offset, now, interval_secs, leaf.last_check)
        })
    }

    fn judge(&self, leaves: &[LeafView], cap: usize) -> LeavesRollup {
        pangea_leaf::rollup::judge(leaves, cap)
    }

    fn transitions(&self, prev: &BTreeMap<String, Held>, leaves: &[LeafView]) -> Vec<Transition> {
        pangea_leaf::rollup::transitions(prev, leaves)
    }

    fn series(&self, rows: &[SeriesRow], mode: SeriesMode, max: usize) -> Selection {
        pangea_leaf::series::select(rows, mode, max)
    }

    fn work(
        &self,
        pending: &[PendingLeaf],
        rates: &BTreeMap<String, f64>,
        horizon_secs: u64,
        target: u64,
        bounds: (u32, u32),
    ) -> LeafWorkStatus {
        pangea_leaf::work::status(pending, rates, horizon_secs, target, bounds.0, bounds.1)
    }

    fn memory(&self, setting: WorkerMemory, inputs: &MemoryInputs) -> WorkerMemoryStatus {
        pangea_leaf::memory::derive(setting, inputs)
    }
}

pub const HAPPA: &str = include_str!("../blue/shiryou/happa/happa.b");

pub const ADAPTER: &str = include_str!("../blue/leaf_engine.b");

pub const SHIRYOU_BLUEFILE: &str = include_str!("../blue/shiryou/Bluefile");

pub const HAPPA_KINDS: &str = include_str!("../blue/shiryou/happa/kinds/kinds.b");

pub const HAPPA_SEKKEIZU: &str = include_str!("../blue/shiryou/happa/sekkeizu/sekkeizu.b");

const SHIRYOU_HAPPA: Embedded<'static> = Embedded {
    name: "shiryou/happa",
    files: &[("shiryou/happa/happa.b", HAPPA)],
};

const SHIRYOU_LEVELS: [Embedded<'static>; 2] = [
    Embedded {
        name: "shiryou/happa/kinds",
        files: &[("shiryou/happa/kinds/kinds.b", HAPPA_KINDS)],
    },
    Embedded {
        name: "shiryou/happa/sekkeizu",
        files: &[("shiryou/happa/sekkeizu/sekkeizu.b", HAPPA_SEKKEIZU)],
    },
];

#[must_use]
pub fn shiryou_version() -> Option<&'static str> {
    let rest = SHIRYOU_BLUEFILE
        .lines()
        .find_map(|l| l.trim().strip_prefix("package(\"shiryou\", \""))?;
    rest.split('"').next()
}

struct Shiryou;

impl Loader for Shiryou {
    fn load(&self, name: &str) -> Result<Vec<(String, String)>, String> {
        match SHIRYOU_LEVELS.iter().find(|level| level.name == name) {
            Some(level) => level.load(name),
            None => SHIRYOU_HAPPA.load(name),
        }
    }

    fn needs(&self, package: &str, entry_dir: Option<&Path>) -> Option<BTreeSet<String>> {
        SHIRYOU_HAPPA.needs(package, entry_dir)
    }

    fn version(&self, package: &str, entry_dir: Option<&Path>) -> Option<String> {
        if package == "shiryou" || package.starts_with("shiryou/") {
            shiryou_version().map(str::to_string)
        } else {
            SHIRYOU_HAPPA.version(package, entry_dir)
        }
    }

    fn children(&self, name: &str) -> Vec<String> {
        SHIRYOU_HAPPA.children(name)
    }
}

struct Job {
    word: &'static str,
    row: String,
    reply: mpsc::Sender<Result<String, String>>,
}

pub struct BlueEngine {
    jobs: mpsc::Sender<Job>,
}

impl BlueEngine {
    pub fn start() -> Result<Self, String> {
        Self::start_with(ADAPTER)
    }

    pub fn start_with(adapter: &'static str) -> Result<Self, String> {
        let (jobs, inbox) = mpsc::channel::<Job>();
        let (ready, loaded) = mpsc::channel::<Result<(), String>>();
        std::thread::Builder::new()
            .name("leaf-engine-blue".into())
            .spawn(move || {
                let mut host = ();
                let loaded = Program::builder(Entry::anonymous(adapter))
                    .loader(&Shiryou)
                    .posture(&[])
                    .load(&mut host);
                let mut program = match loaded {
                    Ok(p) => p,
                    Err(e) => {
                        let _ = ready.send(Err(e.to_string()));
                        return;
                    }
                };
                let _ = ready.send(Ok(()));
                for job in inbox {
                    let answer = program
                        .call::<String>(job.word, (job.row,), &mut host)
                        .map_err(|e| e.to_string());
                    let _ = job.reply.send(answer);
                }
            })
            .map_err(|e| e.to_string())?;
        loaded
            .recv()
            .map_err(|_| "the blue leaf engine stopped while loading".to_string())??;
        Ok(Self { jobs })
    }

    pub fn decide<T: DeserializeOwned>(
        &self,
        word: &'static str,
        row: &Value,
    ) -> Result<T, String> {
        let (reply, answer) = mpsc::channel();
        self.jobs
            .send(Job {
                word,
                row: row.to_string(),
                reply,
            })
            .map_err(|_| "the blue leaf engine stopped".to_string())?;
        let text = answer
            .recv()
            .map_err(|_| "the blue leaf engine stopped".to_string())??;
        serde_json::from_str(&text).map_err(|e| format!("{word} returned {text}: {e}"))
    }

    fn or_rust<T: DeserializeOwned>(
        &self,
        word: &'static str,
        row: &Value,
        rust: impl FnOnce() -> T,
    ) -> T {
        self.decide(word, row).unwrap_or_else(|refusal| {
            tracing::warn!(word, %refusal, "leaf.engine blue refused one decision; the rust engine answers it");
            rust()
        })
    }
}

impl LeafEngine for BlueEngine {
    fn name(&self) -> &'static str {
        "blue"
    }

    fn admit(&self, candidates: &[Candidate], caps: &Caps, in_flight: &InFlight) -> Vec<String> {
        self.or_rust(
            "admit_row",
            &rows::admit_json(candidates, caps, in_flight),
            || RUST.admit(candidates, caps, in_flight),
        )
    }

    fn drift_due(&self, leaves: &[DriftLeaf], now: u64, interval_secs: u64) -> Vec<String> {
        self.or_rust(
            "drift_due_row",
            &rows::drift_json(leaves, now, interval_secs),
            || RUST.drift_due(leaves, now, interval_secs),
        )
    }

    fn drift_wait(
        &self,
        leaf: &DriftLeaf,
        siblings: &[String],
        now: u64,
        interval_secs: u64,
    ) -> u64 {
        self.or_rust(
            "drift_wait_row",
            &rows::drift_wait_json(leaf, siblings, now, interval_secs),
            || RUST.drift_wait(leaf, siblings, now, interval_secs),
        )
    }

    fn judge(&self, leaves: &[LeafView], cap: usize) -> LeavesRollup {
        self.or_rust("judge_row", &rows::judge_json(leaves, cap), || {
            RUST.judge(leaves, cap)
        })
    }

    fn transitions(&self, prev: &BTreeMap<String, Held>, leaves: &[LeafView]) -> Vec<Transition> {
        RUST.transitions(prev, leaves)
    }

    fn series(&self, rows: &[SeriesRow], mode: SeriesMode, max: usize) -> Selection {
        RUST.series(rows, mode, max)
    }

    fn work(
        &self,
        pending: &[PendingLeaf],
        rates: &BTreeMap<String, f64>,
        horizon_secs: u64,
        target: u64,
        bounds: (u32, u32),
    ) -> LeafWorkStatus {
        RUST.work(pending, rates, horizon_secs, target, bounds)
    }

    fn memory(&self, setting: WorkerMemory, inputs: &MemoryInputs) -> WorkerMemoryStatus {
        RUST.memory(setting, inputs)
    }
}

static RUST: RustEngine = RustEngine;

static BLUE: OnceLock<BlueEngine> = OnceLock::new();

static SELECTED: Mutex<EngineKind> = Mutex::new(EngineKind::Rust);

fn blue() -> Result<&'static BlueEngine, String> {
    if let Some(loaded) = BLUE.get() {
        return Ok(loaded);
    }
    let started = BlueEngine::start()?;
    Ok(BLUE.get_or_init(|| started))
}

#[must_use]
pub fn choose(kind: EngineKind) -> (EngineKind, Option<String>) {
    match kind {
        EngineKind::Rust => (EngineKind::Rust, None),
        EngineKind::Blue => match blue() {
            Ok(_) => (EngineKind::Blue, None),
            Err(e) => (
                EngineKind::Rust,
                Some(format!("leaf.engine blue did not load happa ({e}); the entry is refused and the rust engine judges")),
            ),
        },
    }
}

pub fn configure(kind: EngineKind) -> Option<String> {
    let (chosen, refusal) = choose(kind);
    *SELECTED.lock().expect("leaf engine mutex poisoned") = chosen;
    refusal
}

#[must_use]
pub fn engine() -> &'static dyn LeafEngine {
    match *SELECTED.lock().expect("leaf engine mutex poisoned") {
        EngineKind::Rust => &RUST,
        EngineKind::Blue => BLUE.get().map_or(&RUST as &'static dyn LeafEngine, |b| {
            b as &'static dyn LeafEngine
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pangea_leaf::admit::{PriorityMode, WorkClass};
    use pangea_leaf::rollup::{LeafState, Verdict};

    fn loaded() -> &'static BlueEngine {
        blue().expect("happa loads into the blue engine")
    }

    struct Seed(u64);

    impl Seed {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        }

        fn below(&mut self, n: u64) -> u64 {
            self.next() % n.max(1)
        }

        fn odds(&mut self, n: u64) -> bool {
            self.below(n) == 0
        }

        fn names(&mut self, most: u64) -> Vec<String> {
            let mut out: Vec<String> = (0..self.below(most + 1))
                .map(|_| format!("leaf-{:02}", self.below(16)))
                .collect();
            out.sort();
            out.dedup();
            out
        }

        fn counts(&mut self, keys: &[&str]) -> BTreeMap<String, usize> {
            let mut out = BTreeMap::new();
            for k in keys {
                if self.odds(2) {
                    out.insert((*k).to_string(), self.below(3) as usize);
                }
            }
            out
        }
    }

    const SCOPES: [&str; 3] = ["ws-a", "ws-b", "ws-c"];
    const CREDENTIALS: [&str; 2] = ["cred-x", "cred-y"];
    const CLASSES: [WorkClass; 5] = [
        WorkClass::Apply,
        WorkClass::Change,
        WorkClass::Unblocked,
        WorkClass::Retry,
        WorkClass::Drift,
    ];

    fn admit_case(r: &mut Seed) -> (Vec<Candidate>, Caps, InFlight) {
        let candidates = r
            .names(12)
            .into_iter()
            .map(|name| Candidate {
                name,
                scope: SCOPES[r.below(3) as usize].to_string(),
                credential: (!r.odds(3)).then(|| CREDENTIALS[r.below(2) as usize].to_string()),
                class: CLASSES[r.below(5) as usize],
                depth: r.below(3) as u32,
                since: r.below(40),
            })
            .collect();
        let caps = Caps {
            global: 1 + r.below(8) as usize,
            per_scope: 1 + r.below(4) as usize,
            scope_caps: r.counts(&SCOPES),
            per_credential: r.below(3) as usize,
            drift_share_permille: [0, 1, 250, 500, 999][r.below(5) as usize],
            priority: if r.odds(4) {
                PriorityMode::Off
            } else {
                PriorityMode::On
            },
        };
        let in_flight = InFlight {
            total: r.below(3) as usize,
            by_scope: r.counts(&SCOPES),
            drift_by_scope: r.counts(&SCOPES),
            by_credential: r.counts(&CREDENTIALS),
        };
        (candidates, caps, in_flight)
    }

    fn drift_case(r: &mut Seed) -> (Vec<DriftLeaf>, u64, u64) {
        let interval = [1, 60, 300, 3600][r.below(4) as usize];
        let now = r.below(4 * interval + 1);
        let leaves = r
            .names(10)
            .into_iter()
            .map(|name| DriftLeaf {
                name,
                last_check: (!r.odds(3)).then(|| r.below(now + 1)),
            })
            .collect();
        (leaves, now, interval)
    }

    fn judge_case(r: &mut Seed) -> (Vec<LeafView>, usize) {
        let names = r.names(10);
        let leaves = names
            .iter()
            .map(|name| LeafView {
                name: name.clone(),
                state: match r.below(6) {
                    0 => LeafState::Ready,
                    1 => LeafState::Planning,
                    2 => LeafState::Applying,
                    3 => LeafState::Failed {
                        reason: "ImportAbsent".into(),
                        since: r.odds(2).then(|| "t1".to_string()),
                    },
                    4 => LeafState::Stalled {
                        state: "Planning".into(),
                        since: r.odds(2).then(|| "t2".to_string()),
                    },
                    _ => LeafState::RateLimited { until: "t3".into() },
                },
                upstreams: r.names(3),
            })
            .collect();
        (leaves, 1 + r.below(4) as usize)
    }

    fn differential_inputs() -> Option<Value> {
        std::env::var("BLUE_PATH")
            .unwrap_or_default()
            .split(':')
            .filter(|root| !root.is_empty())
            .map(|root| std::path::Path::new(root).join("shiryou/happa/differential/inputs.json"))
            .find(|p| p.is_file())
            .map(|p| serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap())
    }

    #[test]
    fn blue_is_chosen_when_happa_loads_and_rust_stays_the_default() {
        assert_eq!(EngineKind::default(), EngineKind::Rust);
        assert_eq!(choose(EngineKind::Rust), (EngineKind::Rust, None));
        assert_eq!(choose(EngineKind::Blue), (EngineKind::Blue, None));
        assert_eq!(loaded().name(), "blue");
        assert_eq!(EngineKind::parse("BLUE"), Some(EngineKind::Blue));
        assert_eq!(EngineKind::parse("lisp"), None);
    }

    #[test]
    fn empty_inputs_give_the_same_empty_decisions_on_both_engines() {
        let b = loaded();
        let caps = Caps {
            global: 4,
            per_scope: 4,
            scope_caps: BTreeMap::new(),
            per_credential: 0,
            drift_share_permille: 500,
            priority: PriorityMode::On,
        };
        let admitted: Vec<String> = b
            .decide(
                "admit_row",
                &rows::admit_json(&[], &caps, &InFlight::default()),
            )
            .unwrap();
        assert_eq!(admitted, RustEngine.admit(&[], &caps, &InFlight::default()));
        assert!(admitted.is_empty());
        let due: Vec<String> = b
            .decide("drift_due_row", &rows::drift_json(&[], 0, 3600))
            .unwrap();
        assert_eq!(due, RustEngine.drift_due(&[], 0, 3600));
        assert!(due.is_empty());
        let rollup: LeavesRollup = b.decide("judge_row", &rows::judge_json(&[], 50)).unwrap();
        assert_eq!(rollup, RustEngine.judge(&[], 50));
        assert_eq!((rollup.verdict, rollup.total), (Verdict::Converged, 0));
        let lone = DriftLeaf {
            name: "a".into(),
            last_check: None,
        };
        let wait: u64 = b
            .decide(
                "drift_wait_row",
                &rows::drift_wait_json(&lone, &[], 0, 3600),
            )
            .unwrap();
        assert_eq!(wait, RustEngine.drift_wait(&lone, &[], 0, 3600));
    }

    #[test]
    fn every_decision_reaches_the_engine_through_the_trait() {
        let views = vec![LeafView {
            name: "a".into(),
            state: LeafState::Ready,
            upstreams: vec![],
        }];
        let engines: [&dyn LeafEngine; 2] = [&RustEngine, loaded()];
        for e in engines {
            assert_eq!(e.judge(&views, 50).counts.ready, 1, "{}", e.name());
            assert!(e.transitions(&BTreeMap::new(), &views).is_empty());
            assert_eq!(
                e.series(&[], SeriesMode::Unhealthy, 256),
                Selection::default()
            );
            assert_eq!(e.work(&[], &BTreeMap::new(), 300, 600, (0, 4)).metric, 0);
        }
    }

    #[test]
    fn blue_and_rust_agree_on_every_generated_case_and_the_differential_rows() {
        let b = loaded();
        let mut r = Seed(0x5eed_1eaf);
        for i in 0..300 {
            let (cands, caps, in_flight) = admit_case(&mut r);
            let blue: Vec<String> = b
                .decide("admit_row", &rows::admit_json(&cands, &caps, &in_flight))
                .unwrap();
            assert_eq!(
                blue,
                RustEngine.admit(&cands, &caps, &in_flight),
                "admit case {i}: {cands:?} {caps:?} {in_flight:?}"
            );

            let (leaves, now, interval) = drift_case(&mut r);
            let blue: Vec<String> = b
                .decide("drift_due_row", &rows::drift_json(&leaves, now, interval))
                .unwrap();
            assert_eq!(
                blue,
                RustEngine.drift_due(&leaves, now, interval),
                "drift case {i}: {leaves:?} {now} {interval}"
            );
            if let Some((leaf, rest)) = leaves.split_first() {
                let siblings: Vec<String> = rest.iter().map(|l| l.name.clone()).collect();
                let blue: u64 = b
                    .decide(
                        "drift_wait_row",
                        &rows::drift_wait_json(leaf, &siblings, now, interval),
                    )
                    .unwrap();
                assert_eq!(
                    blue,
                    RustEngine.drift_wait(leaf, &siblings, now, interval),
                    "drift_wait case {i}: {leaf:?} {siblings:?} {now} {interval}"
                );
            }

            let (views, cap) = judge_case(&mut r);
            let blue: LeavesRollup = b
                .decide("judge_row", &rows::judge_json(&views, cap))
                .unwrap();
            assert_eq!(
                blue,
                RustEngine.judge(&views, cap),
                "judge case {i}: {views:?} {cap}"
            );
        }
        let Some(input) = differential_inputs() else {
            eprintln!(
                "the happa differential rows are not on BLUE_PATH; the generated cases ran alone"
            );
            return;
        };
        for row in input["admit"].as_array().unwrap() {
            let (cands, caps, in_flight) = rows::admit_row(row);
            assert_eq!(
                b.admit(&cands, &caps, &in_flight),
                RustEngine.admit(&cands, &caps, &in_flight)
            );
        }
        for row in input["drift"].as_array().unwrap() {
            let (leaves, now, interval) = rows::drift_row(row);
            let blue: Vec<String> = b
                .decide("drift_due_row", &rows::drift_json(&leaves, now, interval))
                .unwrap();
            assert_eq!(blue, RustEngine.drift_due(&leaves, now, interval));
        }
        for row in input["judge"].as_array().unwrap() {
            let (views, cap) = rows::judge_row(row);
            let blue: LeavesRollup = b
                .decide("judge_row", &rows::judge_json(&views, cap))
                .unwrap();
            assert_eq!(blue, RustEngine.judge(&views, cap));
        }
    }

    #[test]
    fn a_broken_adapter_is_refused_alone_and_a_missing_word_falls_back_to_rust() {
        assert!(BlueEngine::start_with("def broken(\n").is_err());
        let partial = BlueEngine::start_with(
            "use(\"shiryou/happa\", [:admit])\n\ndef admit_row(text)\n  \"[]\"\nend\n",
        )
        .unwrap();
        let cands = vec![Candidate {
            name: "a".into(),
            scope: "s".into(),
            credential: None,
            class: WorkClass::Change,
            depth: 0,
            since: 0,
        }];
        let caps = Caps {
            global: 1,
            per_scope: 1,
            scope_caps: BTreeMap::new(),
            per_credential: 0,
            drift_share_permille: 500,
            priority: PriorityMode::On,
        };
        assert_eq!(
            RustEngine.admit(&cands, &caps, &InFlight::default()),
            vec!["a"]
        );
        assert!(partial
            .admit(&cands, &caps, &InFlight::default())
            .is_empty());
        let views = vec![LeafView {
            name: "b".into(),
            state: LeafState::Failed {
                reason: "x".into(),
                since: None,
            },
            upstreams: vec![],
        }];
        assert!(partial
            .decide::<LeavesRollup>("judge_row", &rows::judge_json(&views, 50))
            .is_err());
        assert_eq!(partial.judge(&views, 50), RustEngine.judge(&views, 50));
    }
}
