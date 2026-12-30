use std::sync::atomic::{AtomicUsize, Ordering};

static SENDING: AtomicUsize = AtomicUsize::new(0);

#[must_use]
pub struct Sending(());

impl Sending {
    pub fn begin() -> Self {
        SENDING.fetch_add(1, Ordering::SeqCst);
        Self(())
    }
}

impl Drop for Sending {
    fn drop(&mut self) {
        SENDING.fetch_sub(1, Ordering::SeqCst);
    }
}

#[must_use]
pub fn sending() -> usize {
    SENDING.load(Ordering::SeqCst)
}

#[must_use]
pub fn awaited(in_order: bool, admitted: usize) -> usize {
    if in_order {
        sending()
    } else {
        admitted
    }
}

#[cfg(feature = "executor_magma")]
mod signal {
    use std::sync::LazyLock;

    use magma_apply::stop::{StopSignal, Stopper};

    static STOPPER: LazyLock<Stopper> = LazyLock::new(Stopper::default);

    pub fn raise() {
        STOPPER.raise();
    }

    #[must_use]
    pub fn signal() -> StopSignal {
        STOPPER.signal()
    }

    #[must_use]
    pub fn is_raised() -> bool {
        STOPPER.signal().is_raised()
    }
}

#[cfg(feature = "executor_magma")]
pub use signal::{is_raised, raise, signal};

#[cfg(not(feature = "executor_magma"))]
pub fn raise() {}

#[cfg(not(feature = "executor_magma"))]
#[must_use]
pub fn is_raised() -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stop_in_order_waits_for_what_is_being_sent_and_not_for_plans() {
        let before = sending();
        let running = Sending::begin();
        assert!(awaited(true, 9) > before);
        assert_eq!(awaited(false, 9), 9);
        drop(running);
    }
}
