//! Per-connection feedback for the UDP encoder. Use changes in cumulative
//! counters, never a lifetime percentage. A parked probe is not a loss.
use std::time::{Duration, Instant};

#[derive(Default)]
pub(crate) struct Feedback {
    recovered: u64,
    lost: u64,
    last: Option<Instant>,
    strong: Option<Instant>,
}

impl Feedback {
    pub fn update(&mut self, now: Instant, recovered: u64, lost: u64, requested: usize) -> u8 {
        let repaired = recovered.saturating_sub(self.recovered);
        let missed = lost.saturating_sub(self.lost);
        self.recovered = recovered;
        self.lost = lost;
        let age = |then: Instant| now.saturating_duration_since(then);
        if missed > 0 || repaired > 0 || requested > 0 {
            // A retry and the next report of its success are usually the same
            // incident. Only count distinct episodes towards a sustained burst.
            let repeated = self.last.is_some_and(|t| {
                (Duration::from_millis(250)..Duration::from_millis(1500)).contains(&age(t))
            });
            if missed > 0 || repaired >= 3 || requested >= 3 || repeated {
                self.strong = Some(now);
            }
            self.last = Some(now);
        }
        if self
            .strong
            .is_some_and(|t| age(t) < Duration::from_millis(4500))
        {
            2
        } else if self.last.is_some_and(|t| age(t) < Duration::from_secs(2))
            || self
                .strong
                .is_some_and(|t| age(t) < Duration::from_millis(6500))
        {
            1
        } else {
            0
        }
    }
}

#[test]
fn feedback_escalates_on_new_incidents_and_decays_without_replaying_old_counts() {
    let mut protection = Feedback::default();
    let t = Instant::now();
    for (ms, recovered, lost, requests, level) in [
        (0, 0, 0, 0, 0),
        (50, 0, 0, 1, 1),
        (150, 1, 0, 0, 1),
        (700, 2, 0, 0, 2),
        (5199, 2, 0, 0, 2),
        (5200, 2, 0, 0, 1),
        (7200, 2, 0, 0, 0),
        (7400, 2, 1, 0, 2),
        (14100, 2, 1, 0, 0),
        (14200, 2, 1, 4, 2),
        (21300, 6, 1, 0, 2),
        (28300, 6, 1, 0, 0),
    ] {
        assert_eq!(
            protection.update(t + Duration::from_millis(ms), recovered, lost, requests),
            level
        );
    }
}
