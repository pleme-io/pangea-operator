//! One lookup for all who ask at once.
//!
//! After a restart every leaf asks for the same list before anyone has an
//! answer. The first caller of a key fetches it, the others wait for that
//! answer. A fallback (the lookup failed) is shared too, for a shorter time,
//! so a slow API server gets one request per key and not one per leaf.

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub enum Looked<V> {
    Found(V),
    Fallback(V),
}

type Slot<V> = Arc<tokio::sync::Mutex<Option<(Instant, V)>>>;

pub struct SharedLookup<V> {
    found_for: Duration,
    fallback_for: Duration,
    slots: Mutex<BTreeMap<String, Slot<V>>>,
}

impl<V: Clone> SharedLookup<V> {
    #[must_use]
    pub const fn new(found_for: Duration, fallback_for: Duration) -> Self {
        Self {
            found_for,
            fallback_for,
            slots: Mutex::new(BTreeMap::new()),
        }
    }

    pub async fn get<F, Fut>(&self, key: &str, fetch: F) -> V
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Looked<V>>,
    {
        let slot = {
            let mut slots = self.slots.lock().expect("shared lookup mutex poisoned");
            Arc::clone(slots.entry(key.to_string()).or_default())
        };
        let mut held = slot.lock().await;
        if let Some((until, v)) = held.as_ref() {
            if Instant::now() < *until {
                return v.clone();
            }
        }
        let (v, keep) = match fetch().await {
            Looked::Found(v) => (v, self.found_for),
            Looked::Fallback(v) => (v, self.fallback_for),
        };
        *held = Some((Instant::now() + keep, v.clone()));
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const LONG: Duration = Duration::from_secs(600);

    async fn ask_at_once(
        shared: &SharedLookup<u32>,
        asked: &AtomicUsize,
        keys: &[&str],
        answer: fn() -> Looked<u32>,
    ) -> Vec<u32> {
        futures::future::join_all((0..2_000).map(|i| {
            shared.get(keys[i % keys.len()], move || async move {
                asked.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(20)).await;
                answer()
            })
        }))
        .await
    }

    #[tokio::test]
    async fn two_thousand_callers_at_once_are_one_lookup() {
        let shared = SharedLookup::new(LONG, LONG);
        let asked = AtomicUsize::new(0);
        let got = ask_at_once(&shared, &asked, &["c"], || Looked::Found(7)).await;
        assert!(got.iter().all(|v| *v == 7));
        assert_eq!(asked.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_failed_lookup_is_one_lookup_too() {
        let shared = SharedLookup::new(Duration::ZERO, LONG);
        let asked = AtomicUsize::new(0);
        let got = ask_at_once(&shared, &asked, &["c"], || Looked::Fallback(0)).await;
        assert!(got.iter().all(|v| *v == 0));
        assert_eq!(asked.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn each_key_has_its_own_lookup() {
        let shared = SharedLookup::new(LONG, LONG);
        let asked = AtomicUsize::new(0);
        ask_at_once(&shared, &asked, &["a", "b", "c"], || Looked::Found(1)).await;
        assert_eq!(asked.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn an_answer_past_its_time_is_looked_up_again() {
        let shared = SharedLookup::new(Duration::ZERO, LONG);
        assert_eq!(shared.get("c", || async { Looked::Found(1) }).await, 1);
        assert_eq!(shared.get("c", || async { Looked::Fallback(2) }).await, 2);
        assert_eq!(shared.get("c", || async { Looked::Found(3) }).await, 2);
    }

    #[tokio::test]
    async fn a_caller_that_gives_up_leaves_the_lookup_to_the_next() {
        let shared = SharedLookup::new(LONG, LONG);
        let gave_up = tokio::time::timeout(
            Duration::from_millis(10),
            shared.get("c", std::future::pending::<Looked<u32>>),
        )
        .await;
        assert!(gave_up.is_err());
        assert_eq!(shared.get("c", || async { Looked::Found(5) }).await, 5);
    }
}
