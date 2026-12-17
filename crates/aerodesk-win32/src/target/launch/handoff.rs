use super::{WindowKey, POLL_INTERVAL};
use std::time::{Duration, Instant};

const HANDOFF_LIMIT: Duration = Duration::from_millis(3_500);

#[derive(Debug, Eq, PartialEq)]
pub(super) enum Decision {
    Verify,
    Wait(Duration),
    Expired,
}

pub(super) struct Handoff {
    deadline: Instant,
    until: Option<Instant>,
    previous: Option<(WindowKey, bool)>,
}

impl Handoff {
    pub(super) fn new(deadline: Instant) -> Self {
        Self {
            deadline,
            until: None,
            previous: None,
        }
    }

    pub(super) fn launcher_exited(&self) -> bool {
        self.until.is_some()
    }

    pub(super) fn start_scan(&mut self, now: Instant, process_alive: bool) -> bool {
        if !process_alive && self.until.is_none() {
            self.until = Some((now + HANDOFF_LIMIT).min(self.deadline));
        }
        now < self.deadline
            && (now < self.until.unwrap_or(self.deadline) || self.previous.is_some())
    }

    pub(super) fn after_scan(
        &mut self,
        now: Instant,
        candidate: Option<(WindowKey, bool)>,
    ) -> Decision {
        if now >= self.deadline {
            return Decision::Expired;
        }
        if candidate.is_some() && self.previous == candidate {
            return Decision::Verify;
        }
        let remaining = self
            .until
            .unwrap_or(self.deadline)
            .saturating_duration_since(now);
        if remaining.is_zero() && (self.previous.is_some() || candidate.is_none()) {
            return Decision::Expired;
        }
        self.previous = candidate;
        if candidate.is_some() {
            if now + POLL_INTERVAL >= self.deadline {
                return Decision::Expired;
            }
            Decision::Wait(POLL_INTERVAL)
        } else {
            Decision::Wait(POLL_INTERVAL.min(remaining))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(started: u64) -> WindowKey {
        WindowKey {
            hwnd: 41,
            pid: 7,
            thread_id: 31,
            started,
            class_atom: 5,
        }
    }

    fn ms(duration: u64) -> Duration {
        Duration::from_millis(duration)
    }

    #[test]
    fn late_standard_and_floating_windows_get_a_full_stability_poll() {
        for floating in [false, true] {
            let start = Instant::now();
            let mut handoff = Handoff::new(start + ms(5_000));
            let candidate = Some((window(1), floating));
            assert!(handoff.start_scan(start, false));
            assert!(handoff.start_scan(start + ms(1_501), false));
            assert_eq!(
                handoff.after_scan(start + ms(1_501), None),
                Decision::Wait(ms(50))
            );
            assert!(handoff.start_scan(start + ms(3_485), false));
            assert_eq!(
                handoff.after_scan(start + ms(3_490), candidate),
                Decision::Wait(ms(50))
            );
            assert!(handoff.start_scan(start + ms(3_540), false));
            assert_eq!(
                handoff.after_scan(start + ms(3_545), candidate),
                Decision::Verify
            );
        }
    }

    #[test]
    fn last_scan_may_finish_after_the_soft_limit_but_cannot_chain_more_retries() {
        let start = Instant::now();
        for changed in [None, Some((window(2), true)), Some((window(1), false))] {
            let mut handoff = Handoff::new(start + ms(8_000));
            assert!(handoff.start_scan(start, false));
            assert!(handoff.start_scan(start + ms(3_499), false));
            assert_eq!(
                handoff.after_scan(start + ms(3_502), Some((window(1), true))),
                Decision::Wait(ms(50))
            );
            assert!(handoff.start_scan(start + ms(3_552), false));
            assert_eq!(
                handoff.after_scan(start + ms(3_558), changed),
                Decision::Expired
            );
        }
    }

    #[test]
    fn launch_timeout_caps_sleep_scan_and_verification() {
        let start = Instant::now();
        let mut handoff = Handoff::new(start + ms(3_520));
        let candidate = Some((window(1), false));
        assert!(handoff.start_scan(start, false));
        assert_eq!(
            handoff.after_scan(start + ms(3_490), candidate),
            Decision::Expired
        );
        let mut short = Handoff::new(start + ms(500));
        assert!(short.start_scan(start, false));
        assert_eq!(
            short.after_scan(start + ms(445), candidate),
            Decision::Wait(ms(50))
        );
        assert!(short.start_scan(start + ms(495), false));
        assert_eq!(
            short.after_scan(start + ms(501), candidate),
            Decision::Expired
        );
        assert!(!short.start_scan(start + ms(502), false));
    }

    #[test]
    fn launcher_exit_starts_one_fixed_budget_and_ambiguity_resets_the_sample() {
        let start = Instant::now();
        let mut handoff = Handoff::new(start + ms(10_000));
        let candidate = Some((window(1), true));
        assert!(handoff.start_scan(start, true));
        assert!(!handoff.launcher_exited());
        assert!(handoff.start_scan(start + ms(4_000), false));
        for (offset, seen) in [(4_010, candidate), (4_060, None), (4_110, candidate)] {
            let now = start + ms(offset);
            assert!(handoff.start_scan(now, false));
            assert_eq!(handoff.after_scan(now, seen), Decision::Wait(ms(50)));
        }
        assert!(handoff.start_scan(start + ms(7_490), false));
        assert_eq!(
            handoff.after_scan(start + ms(7_490), None),
            Decision::Wait(ms(10))
        );
        assert!(!handoff.start_scan(start + ms(7_500), false));
    }
}
