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
    recent_gap: Option<(Instant, u32)>,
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
            recent_gap: None,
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
                // Missing originals can leave zero timing jitter: the next
                // packet is on time for its own sequence number. Do not count
                // such a gap towards a fast reduction of the safety margin.
                let missing = seq - prev - 1;
                if missing > 0 {
                    self.calm_since = now;
                }
                // A burst beyond the two-packet FEC capacity can need a
                // retry. Cover the measured delivery break plus one 10 ms
                // capture batch. Ignore reordering without a timing gap.
                if missing >= 3 && delta >= Duration::from_millis(20) {
                    // The last good packet may share a WASAPI batch with the
                    // first lost one. Wall time alone then misses up to one
                    // packet. Also cover the source timeline up to this arrival.
                    let source_ms = ((missing + 1).min(13) as u32) * 5;
                    let pause_ms = (delta.as_millis() as u32).max(source_ms);
                    self.recent_gap = Some((now, pause_ms));
                    let margin = (pause_ms.div_ceil(5) * 5 + 10).min(65);
                    if self.target <= margin {
                        self.target = margin;
                        self.stable = now;
                    }
                }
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
                self.recent_gap = None;
                self.stable = now;
                self.calm_since = now;
                self.interrupted = false;
            }
        }
        self.last = Some((seq, now));
    }

    // A missing run may be fixed by parity alone. Only budget an extra
    // round trip when a retry is considered for a fresh gap. The next
    // packet cannot change the deadline of an already outstanding request.
    // Return true for a newly observed burst beyond FEC capacity. The
    // receiver can request it immediately, even before the next socket tick.
    pub fn allow_retry(&mut self, now: Instant, rtt_ms: u32) -> bool {
        let Some((seen, pause_ms)) = self.recent_gap.take() else {
            return false;
        };
        let age = now.saturating_duration_since(seen);
        if age >= Duration::from_millis(20) {
            return false;
        }
        // Budget normal reordering and dispatch even if we can send early.
        self.reserve_for_retry(now, pause_ms, rtt_ms);
        age < Duration::from_millis(1)
    }

    pub fn reserve_for_retry(&mut self, now: Instant, pause_ms: u32, rtt_ms: u32) {
        let margin = ((pause_ms + rtt_ms.min(65) + 3).div_ceil(5) * 5).min(65);
        if self.target < margin {
            self.target = margin;
            self.stable = now;
        }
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
    minimum: i32,
    blocked: Option<(i32, Instant)>,
    last_fault: Option<Instant>,
    stable: Instant,
}

#[cfg(any(test, target_os = "android"))]
impl OutputTuner {
    pub fn new(now: Instant) -> Self {
        Self {
            bursts: 2,
            minimum: 2,
            blocked: None,
            last_fault: None,
            stable: now,
        }
    }

    // One extra short burst absorbs irregular Bluetooth mixer wakeups.
    // Avoid adding a whole 20–30 ms burst on devices with large quanta.
    pub fn route(&mut self, bluetooth: bool, burst: i32) -> i32 {
        self.minimum = if bluetooth && (1..=480).contains(&burst) {
            3
        } else {
            2
        };
        self.blocked = None;
        self.last_fault = None;
        self.minimum
    }

    // AAudio can round or clamp a request, especially on Bluetooth.
    // Keep the last confirmed value when the device reports an error.
    pub fn observe(&mut self, burst: i32, frames: i32) {
        if burst > 0 && frames > 0 {
            self.bursts = (frames as u32).div_ceil(burst as u32).clamp(2, 4) as i32;
        }
    }

    pub fn applied(&mut self, now: Instant, burst: i32, requested: i32, frames: i32) {
        self.observe(burst, frames);
        self.blocked =
            (frames != burst.saturating_mul(requested)).then_some((requested, now + 5 * SECOND));
    }

    pub fn sample(&mut self, now: Instant, faults: u32) -> Option<i32> {
        let desired = if faults > 0 {
            self.stable = now;
            let repeated = self
                .last_fault
                .replace(now)
                .is_some_and(|t| now.duration_since(t) <= 5 * SECOND);
            if !repeated && faults < 2 {
                return None;
            }
            (self.bursts + 1).min(4)
        } else if now.duration_since(self.stable) >= 30 * SECOND {
            self.stable = now;
            (self.bursts - 1).max(self.minimum.min(self.bursts))
        } else {
            return None;
        };
        if self
            .blocked
            .is_some_and(|(size, until)| size == desired && now < until)
        {
            return None;
        }
        (self.bursts != desired).then_some(desired)
    }
}

#[test]
fn output_recovers_gradually() {
    let now = Instant::now();
    let mut tuner = OutputTuner::new(now);
    assert_eq!(tuner.sample(now, 1), None);
    assert_eq!(tuner.sample(now + SECOND, 1), Some(3));
    tuner.applied(now + SECOND, 192, 3, 3 * 192);
    assert_eq!(tuner.sample(now + 2 * SECOND, 1), Some(4));
    tuner.applied(now + 2 * SECOND, 192, 4, 4 * 192);
    assert_eq!(tuner.sample(now + 3 * SECOND, 7), None);
    assert_eq!(tuner.sample(now + 32 * SECOND, 0), None);
    assert_eq!(tuner.sample(now + 33 * SECOND, 0), Some(3));
    tuner.applied(now + 33 * SECOND, 192, 3, 3 * 192);
    assert_eq!(tuner.sample(now + 63 * SECOND, 0), Some(2));
    tuner.applied(now + 63 * SECOND, 192, 2, 2 * 192);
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

#[test]
fn timely_packet_after_a_gap_is_not_evidence_of_a_clean_link() {
    let start = Instant::now();
    let mut ctl = Adaptive::new(start);
    ctl.target = 65;
    for i in 0..=1600 {
        let now = start + Duration::from_millis(i * 5);
        if i != 800 {
            ctl.note(i, now);
        }
        ctl.update(now, 25);
    }
    assert_eq!(ctl.jitter, 0);
    assert_eq!(ctl.target, 65);
}

#[test]
fn retry_reserve_tracks_missing_batches_but_ignores_reordering_and_pauses() {
    let start = Instant::now();
    for (lost, delay_ms, expected) in [
        (2, 20, 35),
        (4, 10, 35),
        (4, 30, 40),
        (8, 40, 55), // second packet of a batch was the first one lost
        (8, 50, 60),
        (16, 90, 65),
        (32, 170, 35),
    ] {
        let mut ctl = Adaptive::new(start);
        ctl.note(1, start);
        ctl.note(2 + lost, start + Duration::from_millis(delay_ms));
        assert_eq!(ctl.target, expected);
    }
}

#[test]
fn spare_time_tracks_retry_rtt_once_and_expires_with_the_gap() {
    let now = Instant::now();
    for (rtt, wait, expected) in [
        (5, 1, 40),
        (8, 1, 45),
        (14, 1, 50),
        (u32::MAX, 1, 65),
        (14, 21, 40),
    ] {
        let mut ctl = Adaptive::new(now);
        ctl.note(1, now);
        let arrival = now + Duration::from_millis(30);
        ctl.note(6, arrival);
        assert_eq!(ctl.target, 40);
        let at = arrival + Duration::from_millis(wait);
        ctl.allow_retry(at, rtt);
        assert_eq!(ctl.target, expected);
        ctl.allow_retry(at, 60);
        assert_eq!(ctl.target, expected);
    }
}

#[test]
fn output_uses_actual_capacity_and_backs_off_on_rejected_resizes() {
    let now = Instant::now();
    let mut tuner = OutputTuner::new(now);
    tuner.applied(now, 192, 2, 576);
    assert_eq!(tuner.sample(now, 2), Some(4));
    tuner.applied(now, 192, 4, 576);
    assert_eq!(tuner.sample(now + SECOND, 2), None);
    assert_eq!(tuner.sample(now + 5 * SECOND, 2), Some(4));
    tuner.applied(now + 5 * SECOND, 192, 4, -899);
    assert_eq!(tuner.bursts, 3);
    tuner.observe(192, 384);
    assert_eq!(tuner.sample(now + 6 * SECOND, 2), Some(3));
    tuner.observe(192, 0);
    tuner.observe(0, 100);
    assert_eq!(tuner.bursts, 2);
}

#[cfg(any(test, target_os = "android"))]
#[derive(Default)]
pub(crate) struct Routes {
    pub bluetooth_ids: Vec<i32>,
    pub media_bluetooth: bool,
}

#[cfg(any(test, target_os = "android"))]
impl Routes {
    pub fn bluetooth(&self, device: i32) -> bool {
        if device > 0 {
            self.bluetooth_ids.contains(&device)
        } else {
            self.media_bluetooth
        }
    }
}

#[test]
fn bluetooth_reserve_follows_the_playing_device_and_obeys_clamps() {
    let now = Instant::now();
    let mut tuner = OutputTuner::new(now);
    let mut routes = Routes {
        bluetooth_ids: vec![8, 11],
        media_bluetooth: false,
    };
    assert!(!routes.bluetooth(0));
    assert!(routes.bluetooth(8));
    routes.media_bluetooth = true;
    assert!(routes.bluetooth(0));
    assert!(!routes.bluetooth(3));
    assert_eq!(tuner.route(true, 192), 3);
    tuner.applied(now, 192, 3, 576);
    assert_eq!(tuner.sample(now + 30 * SECOND, 0), None);
    assert_eq!(tuner.sample(now + 31 * SECOND, 2), Some(4));
    tuner.applied(now + 31 * SECOND, 192, 4, 768);
    assert_eq!(tuner.sample(now + 61 * SECOND, 0), Some(3));
    tuner.applied(now + 61 * SECOND, 192, 3, 384);
    assert_eq!(tuner.sample(now + 91 * SECOND, 0), None);
    assert_eq!(tuner.route(false, 192), 2);
    assert_eq!(tuner.route(true, 960), 2);
}
