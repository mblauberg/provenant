//! The time one command may spend on advisory reads: hints and reports that
//! never change its answer, such as a host process census behind a repair hint.
use provenant_core::{CancelToken, Clock, DurationMicros, Pause, ThreadPause};

/// Advisory reads scan every process and checkout on the host, so their cost
/// follows the host's load rather than the question asked.
const ADVISORY_MICROS: u64 = 2_000_000;

pub(crate) struct AdvisoryBudget {
    remaining: u64,
}

impl Default for AdvisoryBudget {
    fn default() -> Self {
        Self {
            remaining: ADVISORY_MICROS,
        }
    }
}

impl AdvisoryBudget {
    /// A smaller allowance for the live-first graph overview.
    pub fn status_listing() -> Self {
        Self { remaining: 200_000 }
    }

    /// Run one advisory read, cancelling its token when the allowance ends.
    /// Returns the read's value, if any allowance was left to start it, and
    /// whether the read finished inside the allowance.
    pub fn run<T>(
        &mut self,
        clock: &(dyn Clock + Sync),
        read: impl FnOnce(&CancelToken) -> T,
    ) -> (Option<T>, bool) {
        if self.remaining == 0 {
            return (None, false);
        }
        let allowed = self.remaining;
        let started = clock.mono_now().as_micros();
        let spent = || clock.mono_now().as_micros().saturating_sub(started);
        let expired = CancelToken::new();
        let finished = CancelToken::new();
        let (value, used) = std::thread::scope(|scope| {
            scope.spawn(|| {
                while !finished.is_cancelled() {
                    let left = allowed.saturating_sub(spent());
                    if left == 0 {
                        expired.cancel();
                        break;
                    }
                    ThreadPause.wait(DurationMicros::from_micros(left), &finished);
                }
            });
            let value = read(&expired);
            let used = spent();
            finished.cancel();
            (value, used)
        });
        self.remaining = allowed.saturating_sub(used);
        // The watcher may wake after the allowance ended, so the time decides too.
        let complete = self.remaining > 0 && !expired.is_cancelled();
        (Some(value), complete)
    }
}

#[cfg(test)]
mod tests {
    use super::AdvisoryBudget;

    #[test]
    fn an_expired_read_is_cancelled_and_leaves_no_allowance() {
        let clock = provenant_os::clock::SystemClock;
        let mut budget = AdvisoryBudget { remaining: 20_000 };
        let (value, complete) = budget.run(&clock, |cancel| {
            provenant_test_support::wait_for(
                "the allowance to end",
                std::time::Duration::from_secs(30),
                || cancel.is_cancelled(),
                |cancelled| *cancelled,
            )
            .unwrap();
            7
        });
        assert_eq!((value, complete), (Some(7), false));
        let (value, complete) = budget.run(&clock, |_| 8);
        assert_eq!((value, complete), (None, false));
    }

    #[test]
    fn a_quick_read_completes_and_keeps_the_rest_of_the_allowance() {
        let clock = provenant_os::clock::SystemClock;
        let mut budget = AdvisoryBudget::default();
        assert_eq!(budget.run(&clock, |_| 1), (Some(1), true));
        assert_eq!(budget.run(&clock, |_| 2), (Some(2), true));
    }
}
