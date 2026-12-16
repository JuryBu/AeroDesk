use std::time::{Duration, Instant};

use windows::Win32::System::Threading::INFINITE;

const FRAME_INTERVAL: Duration = Duration::from_millis(100);
const MIN_FRAME_GAP: Duration = Duration::from_nanos(83_333_334);

pub(super) struct FrameClock {
    origin: Instant,
    due_at: Duration,
}

impl FrameClock {
    pub(super) fn new(origin: Instant) -> Self {
        Self {
            origin,
            due_at: Duration::ZERO,
        }
    }

    pub(super) fn elapsed_at(&self, now: Instant) -> Duration {
        now.saturating_duration_since(self.origin)
    }

    pub(super) fn due(&self, elapsed: Duration) -> bool {
        elapsed >= self.due_at
    }

    pub(super) fn drawn(&mut self, now: Instant) {
        let elapsed = self.elapsed_at(now);
        let remainder =
            Duration::from_nanos((elapsed.as_nanos() % FRAME_INTERVAL.as_nanos()) as u64);
        let until_slot = FRAME_INTERVAL - remainder;
        let delay = if until_slot < MIN_FRAME_GAP {
            until_slot + FRAME_INTERVAL
        } else {
            until_slot
        };
        self.due_at = elapsed.saturating_add(delay);
    }
}

pub(super) fn wait_millis(clock: Option<&FrameClock>, now: impl FnOnce() -> Instant) -> u32 {
    let Some(clock) = clock else {
        return INFINITE;
    };
    let remaining = clock.due_at.saturating_sub(clock.elapsed_at(now()));
    remaining
        .as_nanos()
        .div_ceil(1_000_000)
        .clamp(1, u128::from(INFINITE - 1)) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn static_wait_is_indefinite_without_sampling_time() {
        assert_eq!(
            wait_millis(None, || panic!("static mode sampled animation time")),
            INFINITE
        );
    }

    #[test]
    fn an_early_message_does_not_rearm_the_deadline_and_no_timeout_is_zero() {
        let origin = Instant::now();
        let mut clock = FrameClock::new(origin);
        clock.drawn(origin);
        assert_eq!(wait_millis(Some(&clock), || origin), 100);
        assert_eq!(
            wait_millis(Some(&clock), || origin + Duration::from_millis(65)),
            35
        );
        let near_due = Duration::from_micros(99_999);
        assert!(!clock.due(near_due));
        assert_eq!(wait_millis(Some(&clock), || origin + near_due), 1);
        assert!(clock.due(FRAME_INTERVAL));
        assert_eq!(wait_millis(Some(&clock), || origin + FRAME_INTERVAL), 1);
    }

    #[test]
    fn delayed_render_skips_missed_slots_without_a_burst() {
        let origin = Instant::now();
        let mut clock = FrameClock::new(origin);
        clock.drawn(origin + Duration::from_millis(306));
        assert_eq!(clock.due_at, Duration::from_millis(400));
        let late_finish = Duration::from_millis(795);
        assert!(clock.due(late_finish));
        clock.drawn(origin + late_finish);
        assert_eq!(clock.due_at, Duration::from_millis(900));
        assert!(!clock.due(late_finish + Duration::from_millis(5)));
        assert_eq!(wait_millis(Some(&clock), || origin + late_finish), 105);
        clock.drawn(origin + Duration::from_millis(903));
        assert_eq!(clock.due_at, Duration::from_secs(1));
    }
}
