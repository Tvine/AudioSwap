//! A receiver-side estimate of positive delivery jitter. Only the leading
//! original packets count: reordering, XOR and retries cannot move the clock.
use super::*;
use std::collections::VecDeque;

const STEP: Duration = Duration::from_millis(500);
const WINDOW: Duration = Duration::from_secs(2);

pub(crate) struct Adaptive {
    last: Option<(u64, Instant)>,
    samples: VecDeque<(Instant, u32)>,
    check: Instant,
    stable: Instant,
    pub jitter: u32,
    pub target: u32,
    interrupted: bool,
}

impl Adaptive {
    pub fn new(now: Instant) -> Self {
        Self {
            last: None,
            samples: VecDeque::with_capacity(400),
            check: now,
            stable: now,
            jitter: 0,
            target: 35,
            interrupted: false,
        }
    }

    pub fn note(&mut self, seq: u64, now: Instant) {
        if let Some((prev, time)) = self.last {
            if seq <= prev {
                return;
            }
            let delta = now.saturating_duration_since(time);
            if delta < Duration::from_millis(150) {
                let elapsed = delta.as_micros() as u64;
                let expected = (seq - prev).saturating_mul(5000);
                // Ignore sub-ms scheduling noise and the normal 10 ms WASAPI
                // cadence (two 5 ms packets often arrive together).
                let late = (elapsed.saturating_sub(expected).saturating_sub(5000) + 500) / 1000;
                self.samples.push_back((now, late as u32));
            } else {
                // A stopped source has no delivery clock.
                self.samples.clear();
                self.stable = now;
                self.interrupted = false;
            }
        }
        self.last = Some((seq, now));
    }

    pub fn interrupt(&mut self) {
        self.interrupted = true;
    }

    pub fn update(&mut self, now: Instant, floor: u32) {
        if now.saturating_duration_since(self.check) < STEP {
            return;
        }
        self.check = now;
        while self
            .samples
            .front()
            .is_some_and(|(t, _)| now.saturating_duration_since(*t) > WINDOW)
        {
            self.samples.pop_front();
        }
        if self
            .last
            .is_none_or(|(_, t)| now.saturating_duration_since(t) > Duration::from_millis(150))
        {
            self.stable = now;
            self.interrupted = false;
            self.jitter = 0;
            return;
        }
        if !self.samples.is_empty() {
            let mut lags: Vec<_> = self.samples.iter().map(|(_, ms)| *ms).collect();
            let index = (lags.len() - 1) * 99 / 100;
            self.jitter = *lags.select_nth_unstable(index).1;
        }
        let needed = (floor + self.jitter.saturating_sub(1).div_ceil(5) * 5).min(65);
        if self.interrupted || self.target < needed {
            self.target = (self.target + 5).min(65);
            self.stable = now;
        } else if self.target == needed {
            self.stable = now;
        } else if now.saturating_duration_since(self.stable) >= 10 * SECOND {
            self.target -= 5;
            self.stable = now;
        }
        self.interrupted = false;
    }
}

// AAudio tuning runs on the stream owner, never on its real-time callback.
#[cfg(any(test, target_os = "android"))]
pub(crate) struct OutputTuner {
    bursts: i32,
    last_fault: Option<Instant>,
    stable: Instant,
}

#[cfg(any(test, target_os = "android"))]
impl OutputTuner {
    pub fn new(now: Instant) -> Self {
        Self {
            bursts: 2,
            last_fault: None,
            stable: now,
        }
    }

    pub fn sample(&mut self, now: Instant, faults: u32) -> Option<i32> {
        let old = self.bursts;
        if faults > 0 {
            self.stable = now;
            if faults >= 2
                || self
                    .last_fault
                    .is_some_and(|t| now.duration_since(t) <= 5 * SECOND)
            {
                self.bursts = (old + 1).min(4);
            }
            self.last_fault = Some(now);
        } else if now.duration_since(self.stable) >= 30 * SECOND {
            self.bursts = (old - 1).max(2);
            self.stable = now;
        }
        (self.bursts != old).then_some(self.bursts)
    }
}

#[test]
fn output_recovers_gradually() {
    let now = Instant::now();
    let mut tuner = OutputTuner::new(now);
    assert_eq!(tuner.sample(now, 1), None);
    assert_eq!(tuner.sample(now + SECOND, 1), Some(3));
    assert_eq!(tuner.sample(now + 2 * SECOND, 1), Some(4));
    assert_eq!(tuner.sample(now + 3 * SECOND, 7), None);
    assert_eq!(tuner.sample(now + 32 * SECOND, 0), None);
    assert_eq!(tuner.sample(now + 33 * SECOND, 0), Some(3));
    assert_eq!(tuner.sample(now + 63 * SECOND, 0), Some(2));
    assert_eq!(tuner.sample(now + 93 * SECOND, 0), None);
}
