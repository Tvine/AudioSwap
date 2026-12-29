//! A receiver-side estimate of positive delivery jitter. Only the leading
//! original packets count: reordering, XOR and retries cannot move the clock.
use super::*;
use std::collections::VecDeque;

const LIMIT: usize = 512;
const STEP: Duration = Duration::from_millis(500);
const WINDOW: Duration = Duration::from_secs(2);

pub(crate) fn floor_ms(frames: u32) -> u32 {
    (20 + 5 * frames.div_ceil(240)).clamp(25, 65)
}

// A callback can need a whole burst at once. The existing floor already
// covers 20 ms above that burst, including a normal 10 ms WASAPI batch.
fn reserve(floor: u32, late: u32) -> u32 {
    (floor + late.saturating_sub(10).div_ceil(5) * 5).min(65)
}

pub(crate) struct Adaptive {
    last: Option<(u64, Instant)>,
    samples: VecDeque<(Instant, u32)>,
    check: Instant,
    stable: Instant,
    calm_since: Instant,
    pub jitter: u32,
    pub target: u32,
    interrupted: bool,
    last_shortage: Option<Instant>,
}

impl Adaptive {
    pub fn new(now: Instant) -> Self {
        Self {
            last: None,
            samples: VecDeque::with_capacity(LIMIT),
            check: now,
            stable: now,
            calm_since: now,
            jitter: 0,
            target: 35,
            interrupted: false,
            last_shortage: None,
        }
    }

    pub fn resuming(&self, now: Instant) -> bool {
        self.last
            .is_none_or(|(_, t)| now.saturating_duration_since(t) >= Duration::from_millis(150))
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
                if self.samples.len() == LIMIT {
                    self.samples.pop_front();
                }
                self.samples.push_back((now, late as u32));
            } else {
                // A stopped source has no delivery clock.
                self.samples.clear();
                self.stable = now;
                self.calm_since = now;
                self.interrupted = false;
            }
        }
        self.last = Some((seq, now));
    }

    pub fn interrupt(&mut self) {
        self.interrupted = true;
    }

    pub fn starved(&mut self, now: Instant, floor: u32) {
        // A bridge and the underrun that follows it can be the same incident.
        if self
            .last_shortage
            .is_some_and(|last| now.saturating_duration_since(last) < Duration::from_millis(100))
        {
            return;
        }
        self.last_shortage = Some(now);
        // A real short underrun is an opportunity to refill. Waiting for the
        // next 500 ms estimator tick would restart on the same shallow queue.
        let worst = self
            .samples
            .iter()
            .rev()
            .take_while(|(t, _)| now.saturating_duration_since(*t) <= STEP)
            .map(|&(_, lag)| lag)
            .max()
            .unwrap_or(0);
        self.target = (self.target + 5).min(65).max(reserve(floor, worst));
        self.stable = now;
        self.calm_since = now;
        self.interrupted = false;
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
            self.calm_since = now;
            self.interrupted = false;
            self.jitter = 0;
            return;
        }
        let mut repeated = 0;
        if !self.samples.is_empty() {
            let mut scratch = [0; LIMIT];
            let lags = &mut scratch[..self.samples.len()];
            for (dst, (_, ms)) in lags.iter_mut().zip(self.samples.iter()) {
                *dst = *ms;
            }
            let index = (lags.len() - 1) * 99 / 100;
            self.jitter = *lags.select_nth_unstable(index).1;
            // P99 on 400 packets ignores several isolated stalls. Two peaks
            // in the same window warrant a reserve even when P99 is small.
            if lags.len() > 1 {
                let second = lags.len() - 2;
                repeated = *lags.select_nth_unstable(second).1;
            }
        }
        let needed = (floor + self.jitter.saturating_sub(1).div_ceil(5) * 5)
            .max(reserve(floor, repeated))
            .min(65);
        // Drain excess reserve only after sustained, low-jitter delivery.
        // Leave the last two steps on the conservative schedule. The rate
        // controller still converges gradually, without dropping PCM.
        if self.interrupted || needed > floor || self.samples.iter().any(|&(_, lag)| lag > 10) {
            self.calm_since = now;
        }
        let shrink_after = if self.target > floor + 10
            && now.saturating_duration_since(self.calm_since) >= 5 * SECOND
        {
            Duration::from_millis(2500)
        } else {
            10 * SECOND
        };
        if self.interrupted || self.target < needed {
            self.target = (self.target + 5).min(65);
            self.stable = now;
        } else if self.target == needed {
            self.stable = now;
        } else if now.saturating_duration_since(self.stable) >= shrink_after {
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

#[test]
fn excess_reserve_only_decays_quickly_after_continuous_delivery() {
    let start = Instant::now();
    for interrupted in [false, true] {
        let mut ctl = Adaptive::new(start);
        ctl.target = 65;
        for i in 0..=1600 {
            let time = start + Duration::from_millis(i * 5);
            if interrupted && i == 800 {
                ctl.starved(time, 25);
            }
            ctl.note(i, time);
            ctl.update(time, 25);
            if i < 1000 || interrupted {
                assert_eq!(ctl.target, 65);
            }
        }
        assert_eq!(ctl.target, if interrupted { 65 } else { 55 });
    }
}

#[test]
fn playback_pause_is_not_evidence_of_a_recovered_link() {
    let start = Instant::now();
    let mut ctl = Adaptive::new(start);
    ctl.target = 65;
    ctl.note(0, start);
    ctl.note(1, start + 30 * SECOND);
    ctl.update(start + 30 * SECOND, 25);
    for i in 1..900 {
        let now = start + 30 * SECOND + Duration::from_millis(i * 5);
        ctl.note(i + 1, now);
        ctl.update(now, 25);
    }
    assert_eq!(ctl.target, 65);
}
