//! Single producer, single consumer. The callback never allocates, locks or waits.
mod bridge;
#[cfg(test)]
mod clock_tests;
mod conceal;
#[cfg(test)]
mod fec_tests;
mod resample;
#[cfg(test)]
mod rolling_tests;
#[cfg(test)]
mod signal_tests;

use super::*;
use adaptive::Adaptive;
use bridge::{Bridge, MAX_BRIDGE};
use std::sync::atomic::{AtomicU32, AtomicU64};
const FRAMES: u32 = 240;
// "Auto" can consume at most one extra input frame per 200 output frames.
const DRIFT_DIVISOR: u32 = 200;
// Keep the full playback capacity and a protected history for the filter
// and short bridges. The power-of-two storage also spans u32 cursor wraps.
const CAPACITY: u32 = 16384;
const SIZE: u32 = (CAPACITY + 2 * MAX_BRIDGE + resample::RADIUS).next_power_of_two();
pub struct Ring {
    kernel: resample::Kernel,
    samples: Box<[AtomicU32]>,
    // Low 32 bits: frame cursor. High 32 bits: receiver timestamp in
    // microseconds. Publish both together so a callback never combines two
    // different arrival events.
    write: AtomicU64,
    read: AtomicU32,
    pub target: AtomicU32,
    auto_ms: AtomicU32,
    tcp: AtomicBool,
    pub(crate) bluetooth: AtomicBool,
    playing: AtomicBool,
    priming: AtomicBool,
    origin: Instant,
    rendered_us: AtomicU32,
    burst: AtomicU32,
    // Observed extra frames requested together by the Bluetooth mixer.
    // Only the probe timer uses this hint, never a playout deadline.
    grouped_extra: AtomicU32,
    // The control worker revalidates queued requests after a slow reply.
    // Only the network receiver publishes gaps and the receive frontier.
    wanted: [AtomicU64; HISTORY],
    frontier: AtomicU64,
    // At most one control exchange is active. A probe covers a range,
    // but only the PC knows which of its packets already exist.
    probe: AtomicU64,
    // Output already scheduled across the callback boundary. The source
    // cursor stays pinned until these extra frames have been played.
    bridge_left: AtomicU32,
    // Observed upper control round trip, never includes a parked probe.
    pub(crate) retry_tail_ms: AtomicU32,
    underruns: AtomicU32,
    thin: AtomicBool,
    pub xruns: AtomicU32,
    sent: [AtomicU64; HISTORY],
    pub peak: AtomicU32,
    pub disconnected: AtomicBool,
    pub app: Arc<App>,
}
impl Ring {
    pub fn new(app: Arc<App>) -> Arc<Self> {
        Arc::new(Self {
            kernel: resample::Kernel::new(),
            samples: (0..SIZE).map(|_| AtomicU32::new(0)).collect(),
            write: 0.into(),
            read: 0.into(),
            target: 35.into(),
            auto_ms: 35.into(),
            tcp: false.into(),
            bluetooth: false.into(),
            playing: false.into(),
            priming: false.into(),
            origin: Instant::now(),
            rendered_us: 0.into(),
            burst: FRAMES.into(),
            grouped_extra: 0.into(),
            wanted: std::array::from_fn(|_| AtomicU64::new(u64::MAX)),
            frontier: 0.into(),
            probe: u64::MAX.into(),
            bridge_left: 0.into(),
            retry_tail_ms: 0.into(),
            underruns: 0.into(),
            thin: false.into(),
            xruns: 0.into(),
            sent: std::array::from_fn(|_| AtomicU64::new(u64::MAX)),
            peak: 0.into(),
            disconnected: false.into(),
            app,
        })
    }
    // Called only by the output owner with the previous stream closed.
    // No consumer is reading the ring until the new device's first callback.
    pub(crate) fn begin_output(&self) {
        self.playing.store(false, Release);
        self.peak.store(0, Relaxed);
        self.thin.store(false, Relaxed);
        self.grouped_extra.store(0, Relaxed);
        self.bridge_left.store(0, Relaxed);
        self.disconnected.store(false, Release);
        self.read.store(self.write.load(Acquire) as u32, Release);
        self.priming.store(true, Release);
    }

    pub(crate) fn output_ready(&self, now: Instant) {
        // A slow device open is not a stalled callback. Start its watchdog
        // when open returns, including streams which never issue a callback.
        self.rendered_us.store(self.micros(now), Release);
    }

    fn sample(&self, pos: u32) -> [f32; 2] {
        let v = self.samples[(pos % SIZE) as usize].load(Relaxed);
        [v as i16 as f32, (v >> 16) as i16 as f32]
    }
    // In a byte stream one late segment holds up all following PCM.
    // The usual 25 ms minimum on small Android callbacks is too short
    // for that path. Never impose the TCP reserve on the UDP session.
    fn floor_ms(&self, burst: u32) -> u32 {
        let floor = adaptive::floor_ms(burst);
        if self.bluetooth.load(Relaxed) {
            // Bluetooth mixers may request several short callbacks back
            // to back. Leave room for two large blocks and a delivery gap.
            (15 + 10 * burst.div_ceil(FRAMES)).clamp(50, 65)
        } else if self.tcp.load(Relaxed) {
            floor.max(40)
        } else {
            floor
        }
    }

    pub(crate) fn mark_requested(&self, seq: u64) {
        self.sent[seq as usize % HISTORY].store(seq, Release);
    }

    pub(crate) fn wants(&self, seq: u64) -> bool {
        self.wanted[seq as usize % HISTORY].load(Acquire) == seq
            && self.sent[seq as usize % HISTORY].load(Acquire) != seq
    }

    pub(crate) fn needs_probe(&self, seq: u64) -> bool {
        self.frontier.load(Acquire) == seq
    }

    pub(crate) fn set_probe(&self, from: Option<u64>) {
        self.probe.store(from.unwrap_or(u64::MAX), Release);
    }

    fn probing(&self, seq: u64) -> bool {
        let from = self.probe.load(Acquire);
        seq >= from && seq - from < MAX_RETRIES as u64
    }

    fn micros(&self, now: Instant) -> u32 {
        now.saturating_duration_since(self.origin).as_micros() as u32
    }

    // The next callback consumes a whole burst at once. Even if the
    // ring holds only half a burst, it has until that next call to refill.
    // The deadline here is when the next missing packet would actually
    // be consumed. The long-term clock controller has a separate margin.
    fn remaining(&self, now: Instant, ahead: u64) -> Duration {
        // The callback can publish a timestamp newer than this receive tick.
        // A signed wrapping delta avoids treating it as 71 minutes of silence.
        let age = (self
            .micros(now)
            .wrapping_sub(self.rendered_us.load(Acquire)) as i32)
            .max(0) as u32;
        let burst = u64::from(self.burst.load(Relaxed).max(1));
        let frames = u64::from(self.queued()) + ahead * u64::from(FRAMES);
        let usable = if self.app.mode.load(Relaxed) == AUTO {
            // Reserve two source frames for the fractional cursor and
            // interpolation plus the largest possible positive clock drift.
            // Count only an already started bridge, never a speculative one.
            let guard = 2 + frames.div_ceil(u64::from(DRIFT_DIVISOR));
            frames.saturating_sub(guard) + u64::from(self.bridge_left.load(Relaxed))
        } else {
            frames.saturating_sub(72)
        };
        let full = usable / burst;
        let due = (full + 1) * burst * 1000 / 48;
        Duration::from_micros(due.saturating_sub(u64::from(age)))
    }

    #[cfg(any(test, target_os = "android"))]
    pub(crate) fn stalled(&self, now: Instant) -> bool {
        // Only while audio is permitted and waiting to be played. AAudio
        // sometimes stops issuing callbacks without a disconnect notification.
        let age = self
            .micros(now)
            .wrapping_sub(self.rendered_us.load(Acquire));
        self.app.audible.load(Acquire)
            && self.queued() >= FRAMES
            && (1_000_000..(1 << 31)).contains(&age)
    }

    pub fn queued(&self) -> u32 {
        (self.write.load(Acquire) as u32).wrapping_sub(self.read.load(Acquire))
    }
}

const HISTORY: usize = 32;
type Slot = Option<(u64, repair::Block)>;

#[derive(Copy, Clone)]
struct Gap {
    seq: u64,
    seen: Instant,
    deadline: Instant,
}

pub(crate) type RetryBatch = Vec<(u64, Instant)>;

#[derive(Debug)]
pub(crate) enum Request {
    Wake,
    Retry(RetryBatch),
    Probe(u64),
}

pub struct Queue {
    fec: repair::Scheme,
    ring: Arc<Ring>,
    next: u64,
    end: u64,
    // Keep committed originals long enough to reconstruct their partner.
    data: Box<[Slot]>,
    parity: Box<[Slot]>,
    gaps: [Option<Gap>; HISTORY],
    fade_in: bool,
    clean_blocks: u8,
    pending_prediction: Option<(u64, repair::Block)>,
    requested: [Option<u64>; HISTORY],
    adaptive: Adaptive,
    last_underruns: u32,
    pub after_request: u64,
    pub overflows: u64,
    pub received: u64,
    pub recovered: u64,
    pub lost: u64,
}

impl Queue {
    pub fn new(ring: Arc<Ring>) -> Self {
        Self::with_scheme(ring, repair::Scheme::Pairs)
    }

    #[cfg(test)]
    pub(crate) fn with_fec(ring: Arc<Ring>, dual: bool) -> Self {
        Self::with_scheme(
            ring,
            if dual {
                repair::Scheme::Dual
            } else {
                repair::Scheme::Pairs
            },
        )
    }

    pub(crate) fn with_scheme(ring: Arc<Ring>, fec: repair::Scheme) -> Self {
        Self {
            fec,
            ring,
            next: 0,
            end: 0,
            data: vec![None; HISTORY].into_boxed_slice(),
            parity: vec![None; HISTORY].into_boxed_slice(),
            gaps: [None; HISTORY],
            fade_in: false,
            clean_blocks: 0,
            pending_prediction: None,
            requested: [None; HISTORY],
            adaptive: Adaptive::new(Instant::now()),
            last_underruns: 0,
            after_request: 0,
            overflows: 0,
            received: 0,
            recovered: 0,
            lost: 0,
        }
    }

    fn lookup(slots: &[Slot], n: u64) -> Option<&repair::Block> {
        slots[n as usize % HISTORY]
            .as_ref()
            .filter(|(id, _)| *id == n)
            .map(|(_, data)| data)
    }

    // base is the start of the newer four-packet group. IDs in the
    // history must match exactly, including after a ring wrap or a pause.
    fn overlapping(&self, base: u64, slot: usize) -> Option<repair::Block> {
        let parity = |id| Self::lookup(&self.parity, id);
        let r = parity(base + 2);
        let s = parity(base + 3);
        if r.is_none() && s.is_none() {
            return None;
        }
        let previous = base.checked_sub(4);
        let rows = [
            previous.and_then(parity),
            previous.and_then(|id| parity(id + 1)),
            parity(base),
            parity(base + 1),
            r,
            s,
        ];
        static ZERO: repair::Block = [0; PCM];
        let data = std::array::from_fn(|i| match (base + i as u64).checked_sub(4) {
            Some(id) => Self::lookup(&self.data, id),
            None => Some(&ZERO),
        });
        repair::sliding::recover(slot, data, rows)
    }

    fn recover(&self, n: u64) -> Option<repair::Block> {
        if self.fec.dual() {
            let base = n & !3;
            let slot = (n % 4) as usize;
            let p = Self::lookup(&self.parity, base);
            let q = Self::lookup(&self.parity, base + 1);
            if p.is_some() || q.is_some() {
                let data = std::array::from_fn(|i| Self::lookup(&self.data, base + i as u64));
                if let Some(pcm) = repair::dual::recover(slot, data, p, q) {
                    return Some(pcm);
                }
            }
            if self.fec == repair::Scheme::Sliding {
                // A forward row can also rescue the preceding group.
                return self
                    .overlapping(base, slot + 4)
                    .or_else(|| self.overlapping(base + 4, slot));
            }
            return None;
        }
        let parity = Self::lookup(&self.parity, n & !2)?;
        let other = Self::lookup(&self.data, n ^ 2)?;
        Some(repair::xor(parity, other))
    }

    fn commit(&mut self, pcm: Option<&repair::Block>, repaired: bool, now: Instant) {
        let id = self.next;
        self.gaps[id as usize % HISTORY] = None;
        self.ring.wanted[id as usize % HISTORY].store(u64::MAX, Release);
        self.next += 1;
        let r = &self.ring;
        let w = r.write.load(Relaxed) as u32;
        if pcm.is_none() {
            self.lost += 1;
            self.adaptive.interrupt();
        } else if repaired {
            self.recovered += 1;
        } else if r.sent[id as usize % HISTORY].load(Acquire) == id {
            self.after_request += 1;
            self.recovered += 1;
        } else {
            self.received += 1;
        }
        // Local output failures do not count as lost datagrams.
        // While a device is opening, keep a rolling history of the latest
        // audio. No active renderer's samples can be overwritten.
        if w.wrapping_sub(r.read.load(Acquire)) > CAPACITY - FRAMES && !r.priming.load(Acquire) {
            self.overflows += 1;
            self.fade_in = true;
            self.pending_prediction = None;
            return;
        }
        // A late original or an exact FEC repair always wins, including
        // between the two commits of a predicted 10 ms gap. Synthetic
        // PCM never enters data[], never counts as recovered.
        let pending = self.pending_prediction.take();
        let prediction = if pcm.is_some() || self.fade_in {
            None
        } else if let Some((seq, block)) = pending
            && seq == id
        {
            Some(block)
        } else if self.clean_blocks < conceal::HISTORY_BLOCKS {
            None
        } else if let Some(next) = Self::lookup(&self.data, self.next) {
            conceal::fill(r, w, next)
        } else if r.app.mode.load(Relaxed) == AUTO
            && let Some(next) = Self::lookup(&self.data, self.next + 1)
            && self.recover(self.next).is_none()
            && let Some([first, second]) = conceal::pair(r, w, next)
        {
            self.pending_prediction = Some((self.next, second));
            Some(first)
        } else {
            None
        };
        self.clean_blocks = if pcm.is_some() && !self.fade_in {
            self.clean_blocks.saturating_add(1)
        } else {
            0
        };
        let pcm = pcm.or(prediction.as_ref());
        let period = if pcm.is_none()
            && !self.fade_in
            && (1..=16).any(|i| r.sample(w.wrapping_sub(i)).iter().any(|v| v.abs() > 8.))
        {
            match_period(r, w, 48, FRAMES)
        } else {
            0
        };
        for i in 0..FRAMES {
            let frame = if let Some(data) = pcm {
                let p = i as usize * 4;
                let frame = u32::from_le_bytes(data[p..p + 4].try_into().unwrap());
                if self.fade_in && i < 48 {
                    scale_stereo(
                        [frame as i16 as f32, (frame >> 16) as i16 as f32],
                        smooth((i + 1) as f32 / 48.),
                    )
                } else {
                    frame
                }
            } else {
                if period == 0 {
                    0
                } else {
                    let mut sample = r.sample(w.wrapping_sub(period).wrapping_add(i % period));
                    // A weak match in nonperiodic material can start far
                    // from the last known sample. Round off that splice.
                    if i < 16 {
                        let before = r.sample(w.wrapping_sub(1));
                        let t = smooth((i + 1) as f32 / 16.);
                        for c in 0..2 {
                            sample[c] = before[c] + t * (sample[c] - before[c]);
                        }
                    }
                    scale_stereo(sample, 1. - smooth((i + 1) as f32 / FRAMES as f32))
                }
            };
            r.samples[(w.wrapping_add(i) % SIZE) as usize].store(frame, Relaxed);
        }
        self.fade_in = pcm.is_none();
        let stamp = u64::from(r.micros(now)) << 32;
        r.write
            .store(stamp | u64::from(w.wrapping_add(FRAMES)), Release);
    }

    fn window(&self) -> u64 {
        // Leave headroom for the output callback in each playback profile.
        match self.ring.app.mode.load(Relaxed) {
            0 => 3,
            1 => 5,
            AUTO => u64::from(self.ring.auto_ms.load(Relaxed) / 5),
            _ => 12,
        }
    }

    fn gap(&self, seq: u64) -> Option<Gap> {
        self.gaps[seq as usize % HISTORY].filter(|g| g.seq == seq)
    }

    // A clump of late packets can cross the reorder window in one receive
    // event. Keep a repairable hole while a complete output callback still
    // fits, or while prefilling. Its original time limit never moves. Cap the
    // span below HISTORY so the decoder retains preceding group members.
    fn outside_window(&self, now: Instant) -> bool {
        let span = self.end - self.next;
        // In the fixed video profile the final interleaved row can
        // arrive alongside the eighth original. Keep reordered packets
        // until then, without moving the gap deadline or low-water mark.
        let min_span = match self.fec {
            repair::Scheme::Sliding if self.ring.app.mode.load(Relaxed) == 1 => 8,
            repair::Scheme::Sliding | repair::Scheme::Dual => 4,
            repair::Scheme::Pairs => 0,
        };
        if span <= self.window().max(min_span) {
            return false;
        }
        let r = &self.ring;
        if !self.fec.dual() || r.app.mode.load(Relaxed) != AUTO || span > MAX_LIVE as u64 {
            return true;
        }
        let callback = Duration::from_micros(u64::from(r.burst.load(Relaxed)) * 1000 / 48);
        // A later interleaved row can still arrive before the first
        // short callback. Keep the hole until the dispatch guard, but
        // release enough PCM now if that callback is already imminent.
        let guard = if self.fec == repair::Scheme::Sliding {
            Duration::from_millis(2)
        } else {
            callback
        };
        r.playing.load(Acquire) && r.remaining(now, 0) <= guard
    }

    fn drain(&mut self, expire: bool, now: Instant) {
        self.drain_until(self.end, expire, now);
    }

    fn drain_until(&mut self, end: u64, expire: bool, now: Instant) {
        while self.next < end {
            if let Some(data) = Self::lookup(&self.data, self.next).copied() {
                self.commit(Some(&data), false, now);
            } else if let Some(pcm) = self.recover(self.next) {
                if self.fec == repair::Scheme::Sliding {
                    // Preserve exact repairs for later windows, never a
                    // prediction, gain ramp, or anything read from playback.
                    self.data[self.next as usize % HISTORY] = Some((self.next, pcm));
                }
                self.commit(Some(&pcm), true, now);
            } else if expire
                || self.outside_window(now)
                || self.gap(self.next).is_some_and(|g| g.deadline <= now)
            {
                self.commit(None, false, now);
            } else {
                return;
            }
        }
    }

    pub(crate) fn cursor(&self) -> u64 {
        self.next
    }

    pub(crate) fn frontier(&self) -> u64 {
        self.end
    }

    // TCP delivers an ordered suffix. If the sender trimmed a long backlog,
    // account for the omitted audio once, without queuing a wall of silence.
    pub(crate) fn resume_at(&mut self, first: u64, now: Instant) {
        // Only a new authenticated stream packet reaches this point.
        // Leave the read cursor untouched and grow the reserve smoothly.
        if !self.ring.tcp.load(Relaxed) {
            self.ring.tcp.store(true, Relaxed);
            self.adaptive.target = self
                .adaptive
                .target
                .max(self.ring.floor_ms(self.ring.burst.load(Relaxed)));
            self.ring.auto_ms.store(self.adaptive.target, Relaxed);
        }
        if first <= self.next {
            return;
        }
        self.drain_until(first.min(self.end), true, now);
        if first > self.next {
            self.lost += first - self.next;
            self.next = first;
            self.end = first;
            self.fade_in = true;
            self.pending_prediction = None;
            self.adaptive.interrupt();
        }
        self.drain(false, now);
    }

    // Time still available before we need to ask the PC for new audio.
    // A group of short Bluetooth callbacks can spend several blocks at
    // once. Budget the additional frames, plus two ms for dispatch.
    pub(crate) fn probe_slack(&self, now: Instant, rtt: u32) -> Option<Duration> {
        let r = &self.ring;
        if r.app.mode.load(Relaxed) != AUTO || !r.playing.load(Acquire) {
            return None;
        }
        let extra = if r.bluetooth.load(Relaxed) {
            r.grouped_extra.load(Relaxed).div_ceil(48)
        } else {
            0
        };
        let trip = r.retry_tail_ms.load(Relaxed).max(rtt).max(1);
        let budget = Duration::from_millis(u64::from(trip) + u64::from(extra) + 2);
        Some(r.remaining(now, 0).saturating_sub(budget))
    }

    // A successful forward repair can hide a burst from Adaptive::note:
    // sequence numbers are continuous even though UDP stopped arriving.
    // Budget the next probe and any part of a second trip not covered
    // by the first reply. Do not extend an outstanding gap's deadline.
    pub(crate) fn repaired_ahead(&mut self, now: Instant, packets: u32, check_ms: u32) {
        let r = &self.ring;
        if packets < 3
            || self.fec != repair::Scheme::Sliding
            || r.app.mode.load(Relaxed) != AUTO
            || !r.playing.load(Acquire)
        {
            return;
        }
        let rtt = r.retry_tail_ms.load(Relaxed).min(65);
        let short = rtt.saturating_sub(packets * 5);
        let callback = (r.burst.load(Relaxed) / 96).min(15);
        self.adaptive
            .reserve_for_retry(now, check_ms + short, rtt + callback);
    }

    pub fn waiting(&self) -> bool {
        self.next < self.end
    }

    pub fn diagnostics(&self, retry_enabled: bool) -> Diagnostics {
        Diagnostics {
            jitter: self.adaptive.jitter,
            after_request: self.after_request,
            overflows: self.overflows,
            underruns: self.ring.underruns.load(Relaxed),
            xruns: self.ring.xruns.load(Relaxed),
            retry_enabled,
            reliable: false,
        }
    }

    // Only call after the old output stream has been stopped and closed.
    pub fn reset_output(&mut self) {
        let r = &self.ring;
        r.begin_output();
        r.output_ready(Instant::now());
        r.auto_ms.store(35, Relaxed);
        self.last_underruns = r.underruns.load(Relaxed);
        self.next = self.end;
        self.gaps.fill(None);
        for id in &r.wanted {
            id.store(u64::MAX, Release);
        }
        self.fade_in = true;
        self.pending_prediction = None;
        self.adaptive = Adaptive::new(Instant::now());
    }

    pub fn expire(&mut self) {
        self.tick(Instant::now());
    }

    pub(crate) fn tick(&mut self, now: Instant) {
        let r = &self.ring;
        let underruns = r.underruns.load(Relaxed);
        let floor = r.floor_ms(r.burst.load(Relaxed));
        if r.bluetooth.load(Relaxed) {
            self.adaptive.target = self.adaptive.target.max(floor);
        }
        if self.last_underruns != underruns {
            r.thin.store(false, Relaxed);
            self.last_underruns = underruns;
            self.adaptive.starved(now, floor);
        }
        self.adaptive.update(now, floor);
        r.auto_ms.store(self.adaptive.target, Relaxed);
        // Release a gap before the renderer runs out of material. Even when
        // playback is paused, release the tail after a bounded wait.
        let sliding = self.fec == repair::Scheme::Sliding && r.app.mode.load(Relaxed) == AUTO;
        while let Some(gap) = self.gap(self.next) {
            let cursor = self.next;
            let r = &self.ring;
            let in_flight = sliding
                && (r.sent[self.next as usize % HISTORY].load(Acquire) == self.next
                    || r.probing(self.next));
            let guard = Duration::from_millis(if in_flight { 1 } else { 2 });
            let low = r.playing.load(Acquire) && r.remaining(now, 0) <= guard;
            if low && now.saturating_duration_since(gap.seen) >= Duration::from_millis(1) {
                self.commit(None, false, now);
            }
            // One callback may need several blocks at the same deadline.
            // Re-evaluate the playable reserve after each exact repair.
            self.drain(false, now);
            if !low || !sliding || self.next == cursor {
                break;
            }
        }
    }

    pub(crate) fn retries(&mut self, now: Instant, rtt: u32) -> RetryBatch {
        let r = &self.ring;
        let auto = r.app.mode.load(Relaxed) == AUTO;
        // The target has to cover the response plus the part of a callback
        // already submitted to AAudio. Use this extra margin only to size
        // the next reserve; urgent retries still use the current RTT.
        let tail = r.retry_tail_ms.load(Relaxed).max(rtt);
        let margin = if self.fec == repair::Scheme::Sliding && r.playing.load(Acquire) {
            (r.burst.load(Relaxed) / 96).min(15)
        } else {
            0
        };
        let fresh = auto && self.adaptive.allow_retry(now, tail.saturating_add(margin));
        let burst = auto && self.fec.dual() && self.end - self.next >= 4;
        let mut batch = Vec::new();
        let trip = Duration::from_millis(u64::from(rtt.max(1)));
        let cost = trip + Duration::from_millis(2);
        for n in self.next..self.end {
            let Some(gap) = self.gap(n) else {
                continue;
            };
            if self.requested[n as usize % HISTORY] == Some(n)
                || r.probing(n)
                || r.sent[n as usize % HISTORY].load(Acquire) == n
                || (!(burst && fresh)
                    && now.saturating_duration_since(gap.seen) < Duration::from_millis(1))
                || Self::lookup(&self.data, n).is_some()
                || self.recover(n).is_some()
            {
                continue;
            }
            let mut deadline = gap.deadline;
            if r.playing.load(Acquire) {
                deadline = deadline.min(now + r.remaining(now, n - self.next));
            }
            let send_by = if now + cost < deadline {
                deadline - cost
            } else if burst && now + cost < gap.deadline && now + trip <= deadline {
                // A zero-queue TLS dispatch might still make the callback.
                // Give the worker at most 1 ms to start. Never postpone the
                // renderer or the low-water release in tick().
                now + Duration::from_millis(1)
            } else {
                continue;
            };
            batch.push((n, send_by));
            if batch.len() >= MAX_RETRIES {
                break;
            }
        }
        batch
    }

    pub(crate) fn request_missing(
        &mut self,
        now: Instant,
        rtt: u32,
        wake: &std::sync::mpsc::SyncSender<Request>,
    ) {
        let batch = self.retries(now, rtt);
        if batch.is_empty() {
            return;
        }
        // Only reserve a retry when the TLS worker actually accepted it.
        // On backpressure the next tick re-evaluates the remaining budget.
        let mut ids = [0; MAX_RETRIES];
        let count = batch.len();
        for (dst, (seq, _)) in ids.iter_mut().zip(&batch) {
            *dst = *seq;
        }
        if wake.try_send(Request::Retry(batch)).is_ok() {
            for &seq in &ids[..count] {
                self.requested[seq as usize % HISTORY] = Some(seq);
            }
        }
    }

    pub fn push(&mut self, id: u64, pcm: &[u8]) {
        self.push_at(id, pcm, Instant::now());
    }
    pub(crate) fn push_at(&mut self, id: u64, pcm: &[u8], now: Instant) {
        let parity = id & repair::REPAIR != 0;
        let n = id & !repair::REPAIR;
        let Some(last) = self.fec.last_data(id) else {
            return;
        };
        if pcm.len() != PCM {
            return;
        }
        if last < self.next {
            // A late original can still unlock the rest of the same group.
            // Never play it again or replace a newer entry after wraparound.
            let useful = match self.fec {
                repair::Scheme::Sliding => (n | 3) + 4 >= self.next,
                repair::Scheme::Dual => !parity && (n | 3) >= self.next,
                repair::Scheme::Pairs => false,
            };
            if useful {
                let slots = if parity {
                    &mut self.parity
                } else {
                    &mut self.data
                };
                let slot = &mut slots[n as usize % HISTORY];
                if slot.as_ref().is_none_or(|(id, _)| *id < n) {
                    *slot = Some((n, pcm.try_into().unwrap()));
                    self.drain(false, now);
                }
            }
            return;
        }
        if last - self.next >= HISTORY as u64 {
            // Bounded work even after a long Wi-Fi outage. Account for queued
            // data before skipping the rest of the gap.
            self.drain(true, now);
            self.lost += last - self.next;
            self.adaptive.interrupt();
            self.next = last;
            self.end = last;
            self.fade_in = true;
            self.pending_prediction = None;
        }
        if !parity {
            // A bridge can also mark the end of a movie or a user pause.
            // Increase the reserve only once the source has sent more audio.
            let thin = self.ring.thin.swap(false, Relaxed);
            let resumed = self.adaptive.resuming(now);
            self.adaptive.note(n, now);
            if thin && !resumed {
                self.adaptive
                    .starved(now, self.ring.floor_ms(self.ring.burst.load(Relaxed)));
            }
        }
        // Each hole gets an independent deadline, spaced by 5 ms within a
        // burst. A packet arriving later never restarts another hole's clock.
        let missing_end = if parity { last + 1 } else { last };
        for seq in self.end..missing_end {
            self.ring.wanted[seq as usize % HISTORY].store(seq, Release);
            self.gaps[seq as usize % HISTORY] = Some(Gap {
                seq,
                seen: now,
                deadline: now + Duration::from_millis((self.window() + seq - self.end) * 5),
            });
        }
        let slots = if parity {
            &mut self.parity
        } else {
            &mut self.data
        };
        let slot = &mut slots[n as usize % HISTORY];
        if slot.as_ref().is_some_and(|(seq, _)| *seq >= n) {
            return;
        }
        *slot = Some((n, pcm.try_into().unwrap()));
        if !parity {
            self.ring.wanted[n as usize % HISTORY].store(u64::MAX, Release);
        }
        if last >= self.end {
            self.end = last + 1;
            self.ring.frontier.store(self.end, Release);
        }
        self.drain(false, now);
    }
}

// Choose a single lag for both channels to preserve the stereo image.
// The work is bounded even when the ring is full or the source is silent.
fn match_period(ring: &Ring, w: u32, min: u32, max: u32) -> u32 {
    let mut best = (f32::INFINITY, 0);
    for lag in min..=max {
        let mut error = 0.;
        for k in 1..=16 {
            let a = ring.sample(w.wrapping_sub(k));
            let b = ring.sample(w.wrapping_sub(k + lag));
            error += (a[0] - b[0]).abs() + (a[1] - b[1]).abs();
            if error >= best.0 {
                break;
            }
        }
        if error < best.0 {
            best = (error, lag);
        }
    }
    best.1
}

// Zero slope at both ends reduces transients at a concealed gap.
fn smooth(t: f32) -> f32 {
    t * t * (3. - 2. * t)
}

fn scale_stereo(samples: [f32; 2], gain: f32) -> u32 {
    (samples[0] * gain) as i16 as u16 as u32 | (((samples[1] * gain) as i16 as u32) << 16)
}

#[derive(Default)]
struct CallbackGroups {
    // At 48 kHz one entry per ms is sufficient for the probe timer.
    // Fixed storage on the audio thread, no locks or allocations.
    seen: [Option<Instant>; 30],
    frames: u32,
    previous: Option<(Instant, u32)>,
}

impl CallbackGroups {
    fn observe(&mut self, now: Instant, count: u32) -> u32 {
        // Count only closely batched callbacks. A regular 2 ms mixer
        // must not look like a continuous group of small callbacks.
        let joined = self
            .previous
            .replace((now, count))
            .is_some_and(|(t, frames)| {
                let half = u64::from(frames) * 1000 / 96;
                now.saturating_duration_since(t) <= Duration::from_micros(half.min(2000))
            });
        self.frames = if joined {
            self.frames.saturating_add(count)
        } else {
            count
        }
        .min(1440);
        if joined && self.frames > 0 {
            self.seen[(self.frames.div_ceil(48) - 1) as usize] = Some(now);
        }
        let largest = self
            .seen
            .iter()
            .rposition(|last| last.is_some_and(|t| now.saturating_duration_since(t) < SECOND));
        largest.map_or(0, |i| ((i as u32 + 1) * 48).saturating_sub(count))
    }
}

#[derive(Default)]
pub struct Renderer {
    groups: CallbackGroups,
    playing: bool,
    prefill_frames: u32,
    fraction: f32,
    gain: f32,
    edge: f32,
    bridge: Bridge,
    average: f32,
    stable: u32,
    adaptive: u32,
    last_mode: u8,
    empty_frames: Option<u32>,
    quick_refill: bool,
    early_frames: u32,
    last_callback: Option<u32>,
}
impl Renderer {
    pub fn render(&mut self, ring: &Ring, out: &mut [i16]) {
        self.render_at(ring, out, Instant::now());
    }

    fn speed(&mut self, auto: bool, ms: u32, queued: u32, count: u32, age_us: i32) -> f32 {
        // A 10 ms WASAPI batch is an instantaneous jump in queue depth,
        // not a clock change. Project the cursor forward by at most one
        // capture period. A concurrent arrival can be newer than the callback.
        let depth = queued as f32 + age_us.clamp(0, 10000) as f32 * 0.048 - self.fraction;
        // Allow 5 ms for the mean phase of the batch and 1.5 ms of headroom.
        let error = depth - (ms * 48 + 312) as f32;
        // Filter by elapsed audio frames, independently of AAudio burst size.
        // On unsteady links, follow the long-term clock more slowly so that
        // a delayed delivery and its catch-up do not modulate the pitch.
        let (window, rate, limit) = if auto {
            let weight = (ms.saturating_sub(40) as f32 / 20.).min(1.);
            // 1.2–2.5 seconds of smoothing, 5–10 seconds of correction.
            (
                57600. + weight * 62400.,
                240000. + weight * 240000.,
                1. / DRIFT_DIVISOR as f32,
            )
        } else {
            (48000., 192000., 0.003)
        };
        let alpha = count as f32 / (count as f32 + window);
        self.average += alpha * (error - self.average);
        1. + (self.average / rate).clamp(-limit, limit)
    }

    pub(crate) fn render_at(&mut self, ring: &Ring, out: &mut [i16], now: Instant) {
        let mode = ring.app.mode.load(Relaxed).min(AUTO);
        let count = (out.len() / 2) as u32;
        ring.burst.store(count, Relaxed);
        if mode != self.last_mode {
            *self = Self {
                last_mode: mode,
                ..Default::default()
            };
        }
        let ms = if mode == AUTO {
            ring.auto_ms.load(Relaxed).max(ring.floor_ms(count))
        } else {
            [15, 35, 105][mode as usize] + self.adaptive
        };
        let target = ms * 48;
        ring.target.store(ms, Relaxed);
        // Pin the latest window before taking the write snapshot. During a
        // long open even the oldest physical slot may already have wrapped.
        let first = ring.priming.load(Acquire);
        let bt = ring.bluetooth.load(Relaxed);
        if first || (!bt && self.groups.previous.is_some()) {
            self.groups = CallbackGroups::default();
        }
        let extra = if bt {
            self.groups.observe(now, count)
        } else {
            0
        };
        ring.grouped_extra.store(extra, Relaxed);
        if first {
            ring.priming.store(false, Release);
        }
        let mut r = ring.read.load(Relaxed);
        let published = ring.write.load(Acquire);
        let w = published as u32;
        let arrival = (published >> 32) as u32;
        if first && w.wrapping_sub(r) > target {
            r = w.wrapping_sub(target);
            ring.read.store(r, Release);
        }
        // Only resync a seriously stale queue. Blend both positions while
        // read is still pinned, so the producer cannot overwrite either one.
        let old = r;
        let mut blend = 0;
        if w.wrapping_sub(r) > target + 2880 {
            r = w.wrapping_sub(target);
            blend = count.min(FRAMES);
            self.bridge = Bridge::default();
            self.fraction = 0.;
            self.average = 0.;
        }
        // An intentional stop in WASAPI delivery also empties the queue.
        // Count only short interruptions followed by a resumption.
        if let Some(empty) = self.empty_frames {
            if w.wrapping_sub(r) > 1 {
                ring.underruns.fetch_add(1, Relaxed);
                self.empty_frames = None;
            } else {
                self.empty_frames = (empty < 4800).then_some(empty + count);
                self.quick_refill &= self.empty_frames.is_some();
            }
        }
        // Windows loopback may stop producing packets immediately after a short
        // notification. Never hold it indefinitely while waiting for a full buffer.
        if !self.playing && w.wrapping_sub(r) > 1 {
            self.prefill_frames += (out.len() / 2) as u32;
        }
        // The current callback has not played yet. Counting its duration
        // too early can start a large Bluetooth burst short of audio.
        let elapsed = if mode == AUTO {
            self.prefill_frames.saturating_sub(count)
        } else {
            self.prefill_frames
        };
        // After an isolated interruption, resume as soon as the normal
        // device reserve is present. Grow the remaining adaptive margin
        // during playback. Repeated interruptions use the full target.
        let prefill =
            if self.quick_refill && !ring.tcp.load(Relaxed) && !ring.bluetooth.load(Relaxed) {
                target.min(adaptive::floor_ms(count) * 48)
            } else {
                target
            };
        if !self.playing && (w.wrapping_sub(r) >= prefill || elapsed >= prefill) {
            self.quick_refill = false;
            self.prefill_frames = 0;
            self.playing = true;
            self.average = 0.;
            self.fraction = 0.;
        }
        let age = ring.micros(now).wrapping_sub(arrival) as i32;
        let speed = self.speed(mode == AUTO, ms, w.wrapping_sub(r), count, age);
        let volume = if ring.app.audible.load(Acquire) {
            ring.app.volume.load(Relaxed).min(100) as f32 / 100.
        } else {
            0.
        };
        self.bridge.advance(count);
        let mut check_tail = false;
        // Predict how far the queue will drain before the next callback.
        // Include early calls, but never let a single scheduler anomaly add
        // more than a packet. Two normal 5 ms packets share a WASAPI batch.
        let stamp = ring.micros(now);
        if let Some(last) = self.last_callback.replace(stamp) {
            let interval = u64::from(stamp.wrapping_sub(last)) * 48 / 1000;
            let early = u64::from(count)
                .saturating_sub(interval)
                .min(u64::from(FRAMES));
            self.early_frames = (self.early_frames * 7 / 8).max(early as u32);
        }
        if mode == AUTO && self.playing && self.stable >= 4800 && blend == 0 {
            let available = w.wrapping_sub(r);
            if self.bridge.left == 0 {
                let after = available.saturating_sub(count);
                // Two missed 10 ms capture periods on a slow return path.
                // Give an active probe one extra chance before the next
                // callback forces Queue to commit a missing packet. Ignore
                // old probes parked on the PC during an intentional pause.
                let tail = ring.retry_tail_ms.load(Relaxed);
                if tail >= 20
                    && (20_000..=(tail as i32 + 16) * 1000).contains(&age)
                    && ring.probe.load(Acquire) != u64::MAX
                    && ring.app.audible.load(Acquire)
                {
                    self.bridge.cover_probe(ring, r, available, count);
                }
                if age >= 12_000
                    && after >= bridge::FADE
                    && after < count.max(2 * FRAMES) + bridge::FADE + self.early_frames
                    && ring.app.audible.load(Acquire)
                {
                    self.bridge.anticipate(ring, r, available);
                }
                self.bridge.prepare(ring, r, available, count);
            } else {
                // A bridge from the last callback may cover only the first
                // part of this one. Delay the single search until its end.
                check_tail = self.bridge.left + available < count + bridge::FADE;
            }
        }
        let mut peak = 0;
        out.fill(0);
        for (i, dst) in out.as_chunks_mut::<2>().0.iter_mut().enumerate() {
            if !self.playing {
                break;
            }
            // A bridge holds the read cursor still. Wait for fresh PCM to
            // advance it before considering a different splice. The original
            // per-stall and aggregate budgets still apply, even across wrap.
            if check_tail && r != old {
                check_tail = false;
                self.bridge
                    .prepare(ring, r, w.wrapping_sub(r), count - i as u32);
            }
            if w.wrapping_sub(r) < 2 {
                self.empty_frames = Some(0);
                if mode != AUTO && self.stable > 4800 {
                    self.adaptive = (self.adaptive + 5).min(if mode == 0 { 10 } else { 30 });
                }
                self.quick_refill = mode == AUTO && self.stable >= 24000;
                self.stable = 0;
                self.playing = false;
                self.gain = 0.;
                self.edge = 0.;
                break;
            }
            self.gain += (volume - self.gain) * 0.015;
            // If the producer refills a nearly empty ring between callbacks,
            // continue the envelope instead of jumping to full volume on
            // the next sample. The release and attack each span up to 2 ms.
            let headroom = (w.wrapping_sub(r) + self.bridge.left - 1) as f32 / bridge::FADE as f32;
            self.edge = (self.edge + 1. / bridge::FADE as f32).min(headroom).min(1.);
            let scale = self.gain * smooth(self.edge);
            let bridge = self.bridge.left > 0;
            let frame = if bridge {
                self.bridge.sample(ring, r, self.fraction, w)
            } else {
                ring.interpolate(r, self.fraction, w)
            };
            let mix = if i < blend as usize {
                Some((
                    ring.sample(old.wrapping_add(i as u32)),
                    smooth((i + 1) as f32 / blend as f32),
                ))
            } else {
                None
            };
            for j in 0..2 {
                let mut value = frame[j];
                if let Some((before, t)) = mix {
                    value = before[j] + (value - before[j]) * t;
                }
                dst[j] = (value * scale).round() as i16;
                peak = peak.max(dst[j].unsigned_abs());
            }
            if !bridge {
                self.fraction += speed;
                r = r.wrapping_add(self.fraction as u32);
                self.fraction = self.fraction.fract();
            }
            self.stable += 1;
            if mode == AUTO {
                self.stable = self.stable.min(24000);
            } else if self.stable >= 480000 {
                self.stable = 0;
                self.adaptive = self.adaptive.saturating_sub(5);
            }
        }
        ring.read.store(r, Release);
        ring.bridge_left.store(self.bridge.left, Relaxed);
        ring.rendered_us.store(ring.micros(now), Release);
        ring.playing.store(self.playing, Release);
        ring.peak.store(peak.into(), Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bluetooth_groups_expire_and_reset_when_the_route_changes() {
        let ring = Ring::new(App::new(PathBuf::new()));
        let mut render = Renderer::default();
        let t = ring.origin;
        let mut samples = [0; 384];
        ring.bluetooth.store(true, Relaxed);
        for _ in 0..5 {
            render.render_at(&ring, &mut samples, t);
        }
        assert_eq!(ring.grouped_extra.load(Relaxed), 16 * 48);
        render.render_at(&ring, &mut samples, t + Duration::from_millis(999));
        assert_eq!(ring.grouped_extra.load(Relaxed), 16 * 48);
        render.render_at(&ring, &mut samples, t + Duration::from_millis(1004));
        assert_eq!(ring.grouped_extra.load(Relaxed), 0);
        for _ in 0..12 {
            render.render_at(&ring, &mut samples, t + 2 * SECOND);
        }
        assert_eq!(ring.grouped_extra.load(Relaxed), (30 - 4) * 48);
        ring.bluetooth.store(false, Relaxed);
        render.render_at(&ring, &mut samples, t + 2 * SECOND);
        ring.bluetooth.store(true, Relaxed);
        render.render_at(&ring, &mut samples, t + 2 * SECOND);
        assert_eq!(ring.grouped_extra.load(Relaxed), 0);
        for i in 1..50 {
            render.render_at(
                &ring,
                &mut samples,
                t + 2 * SECOND + Duration::from_millis(4 * i),
            );
        }
        assert_eq!(ring.grouped_extra.load(Relaxed), 0);
    }

    #[test]
    fn probe_budget_accounts_for_grouped_output_without_moving_playout() {
        let ring = Ring::new(App::new(PathBuf::new()));
        let queue = Queue::with_scheme(ring.clone(), repair::Scheme::Sliding);
        let now = ring.origin;
        assert!(queue.probe_slack(now, 8).is_none());
        ring.playing.store(true, Release);
        ring.write.store(48 * 40, Release);
        ring.retry_tail_ms.store(14, Relaxed);
        let deadline = ring.remaining(now, 0);
        assert_eq!(deadline, Duration::from_millis(40));
        assert_eq!(queue.probe_slack(now, 8), Some(Duration::from_millis(24)));
        ring.bluetooth.store(true, Relaxed);
        ring.grouped_extra.store(15 * 48, Relaxed);
        assert_eq!(queue.probe_slack(now, 8), Some(Duration::from_millis(9)));
        assert_eq!(queue.probe_slack(now, 25), Some(Duration::ZERO));
        assert_eq!(ring.remaining(now, 0), deadline);
        ring.app.mode.store(1, Relaxed);
        assert!(queue.probe_slack(now, 8).is_none());
    }

    #[test]
    fn exact_audio_after_two_consecutive_drops() {
        for mode in 0..=2 {
            for drop_at in 0..=3 {
                let app = App::new(PathBuf::new());
                app.mode.store(mode, Relaxed);
                let ring = Ring::new(app);
                let mut queue = Queue::new(ring.clone());
                let mut encoder = repair::Encoder::new(false);
                let mut expected = Vec::new();
                for n in 0..16 {
                    let pcm = std::array::from_fn(|i| (n * 71 + i as u64 * 29) as u8);
                    expected.extend_from_slice(&pcm);
                    if n != drop_at && n != drop_at + 1 {
                        queue.push(n, &pcm);
                    }
                    for (seq, bytes) in encoder.push(n, &pcm, mode == 0) {
                        queue.push(seq, &bytes);
                    }
                }
                let actual: Vec<_> = ring
                    .samples
                    .iter()
                    .take(ring.queued() as usize)
                    .flat_map(|frame| frame.load(Relaxed).to_le_bytes())
                    .collect();
                assert_eq!((queue.received, queue.lost, queue.recovered), (14, 0, 2));
                assert_eq!(actual, expected);
            }
        }
    }

    #[test]
    fn only_tcp_auto_keeps_a_reserve_even_after_a_clean_minute() {
        let ring = Ring::new(App::new(PathBuf::new()));
        let mut q = Queue::new(ring.clone());
        let mut renderer = Renderer::default();
        let start = ring.origin;
        let mut out = [0; 480];
        for n in 0..18000 {
            let at = start + Duration::from_millis(n * 5);
            if n == 6000 {
                assert_eq!(ring.target.load(Relaxed), 25);
                q.resume_at(n, at);
            }
            q.push_at(n, &[12; PCM], at);
            q.tick(at);
            renderer.render_at(&ring, &mut out, at);
            if n >= 6000 {
                assert!((40..=65).contains(&ring.target.load(Relaxed)));
            }
        }
        assert_eq!((q.lost, q.diagnostics(true).underruns), (0, 0));
        for (mode, ms) in [(0, 15), (1, 35), (2, 105), (AUTO, 40)] {
            ring.app.mode.store(mode, Relaxed);
            renderer.render_at(&ring, &mut out, start + 91 * SECOND);
            assert_eq!(ring.target.load(Relaxed), ms);
        }
    }

    #[test]
    fn timed_out_gap_releases_tail_and_smooths_return() {
        let ring = Ring::new(App::new(PathBuf::new()));
        let mut queue = Queue::new(ring.clone());
        queue.push(0, &[64; PCM]);
        queue.push(2, &[64; PCM]);
        assert!(queue.waiting());
        queue.tick(Instant::now() + SECOND);
        assert!(!queue.waiting());
        assert_eq!((queue.received, queue.lost, queue.recovered), (2, 1, 0));
        assert_eq!(ring.sample(FRAMES * 2 - 1), [0., 0.]);
        assert!(ring.sample(FRAMES * 2)[0] < 500.);
        assert_eq!(ring.sample(FRAMES * 2 + 48), ring.sample(0));
    }

    #[test]
    fn capture_phase_does_not_modulate_speed_or_depend_on_burst_size() {
        for burst in [192, 240, 480, 576, 768, 960, 1152, 1440] {
            let mut r = Renderer::default();
            for i in 0..4000 {
                // In a perfectly paced session a ten-millisecond batch can
                // arrive at any phase of the output callback.
                let age = i * 125 % 10000;
                let queued = 35 * 48 + 312 - (age as u32 * 48 / 1000);
                assert_eq!(r.speed(true, 35, queued, burst, age), 1.);
            }
            // Neither future-dated commits nor a long pause may create
            // an unbounded speed excursion.
            assert_eq!(r.speed(true, 35, 35 * 48 + 312, burst, -1000), 1.);
            assert_eq!(r.speed(true, 35, 35 * 48 + 312 - 480, burst, i32::MAX), 1.);
        }
    }

    #[test]
    fn long_open_starts_at_recent_pcm_even_after_storage_and_cursor_wrap() {
        let ring = Ring::new(App::new(PathBuf::new()));
        let mut queue = Queue::new(ring.clone());
        let start = u32::MAX - 96;
        ring.write.store(u64::from(start), Release);
        ring.begin_output();
        for n in 0..400 {
            let now = ring.origin + Duration::from_millis(n * 5);
            let block = if n < 390 { [1; PCM] } else { [48; PCM] };
            queue.push_at(n, &block, now);
            queue.tick(now);
        }
        let ready = ring.origin + 2 * SECOND;
        ring.output_ready(ready);
        assert!(!ring.stalled(ready));
        let mut out = [0; 480];
        let mut renderer = Renderer::default();
        renderer.render_at(&ring, &mut out, ready);
        assert!(out[479] > 8000);
        let expected = (ring.target.load(Relaxed) * 48 - FRAMES) as f32;
        let remaining = ring.queued() as f32 - renderer.fraction;
        assert!((remaining - expected).abs() < 0.01);
        assert_eq!((queue.received, queue.lost, queue.overflows), (400, 0, 0));
        // Once the device is active its unread frames are protected again.
        for n in 400..500 {
            queue.push_at(n, &[1; PCM], ready);
        }
        assert!(queue.overflows > 0);
        assert_eq!(queue.lost, 0);
    }

    #[test]
    fn stalled_callback_requires_queued_audio_and_permitted_focus() {
        let ring = Ring::new(App::new(PathBuf::new()));
        let mut q = Queue::new(ring.clone());
        let t = ring.origin;
        assert!(!ring.stalled(t + 2 * SECOND));
        q.push(0, &[1; PCM]);
        assert!(ring.stalled(t + 2 * SECOND));
        ring.app.focus_change(-2);
        assert!(!ring.stalled(t + 2 * SECOND));
        ring.app.focus_change(1);
        let mut render = Renderer::default();
        render.render_at(&ring, &mut [0; 480], t + 2 * SECOND);
        let earlier = t + 2 * SECOND - Duration::from_micros(1);
        assert!(!ring.stalled(earlier));
        assert!(ring.remaining(earlier, 0) >= Duration::from_millis(5));
        assert!(!ring.stalled(t + 2 * SECOND));
        assert!(ring.stalled(t + 3 * SECOND));
    }

    #[test]
    fn switch_skips_backlog_but_counts_missing_and_preserves_pending_pcm() {
        let ring = Ring::new(App::new(PathBuf::new()));
        let mut q = Queue::new(ring.clone());
        let now = Instant::now();
        q.push_at(0, &[1; PCM], now);
        q.push_at(2, &[1; PCM], now);
        q.resume_at(500, now);
        q.push_at(500, &[1; PCM], now);
        assert_eq!((q.received, q.lost, q.cursor()), (3, 498, 501));
        assert_eq!(ring.queued(), 4 * FRAMES);
        assert!(!q.waiting());
    }

    #[test]
    fn refill_during_fade_keeps_a_continuous_envelope() {
        for mode in 0..=AUTO {
            let ring = Ring::new(App::new(PathBuf::new()));
            ring.app.mode.store(mode, Relaxed);
            let mut queue = Queue::new(ring.clone());
            let mut renderer = Renderer {
                playing: true,
                gain: 0.9,
                edge: 1.,
                last_mode: mode,
                ..Renderer::default()
            };
            for n in 0..2 {
                queue.push(n, &[64; PCM]);
            }
            // Leave a partial fade, then refill between two AAudio callbacks.
            let mut tail = [0; 860];
            renderer.render(&ring, &mut tail);
            assert!((2000..12000).contains(&tail[858]));
            queue.push(2, &[64; PCM]);
            queue.push(3, &[64; PCM]);
            let mut out = [0; 480];
            renderer.render(&ring, &mut out);
            assert!(out[0].abs_diff(tail[858]) < 300);
            assert!(out.windows(3).all(|s| s[0].abs_diff(s[2]) < 300));
            assert!(out[478] > 14000);
            assert_eq!(queue.diagnostics(true).underruns, 0);
        }
    }

    #[test]
    fn small_callbacks_can_cover_a_partial_bridge_then_stop_at_the_stall_limit() {
        let ring = Ring::new(App::new(PathBuf::new()));
        // Start just before the u32 cursor wraps, with less than 4 ms of
        // real PCM left. The first 5 ms bridge spans two 4 ms callbacks.
        for value in ring.samples.iter() {
            value.store(scale_stereo([10000., -10000.], 1.), Relaxed);
        }
        let start = u32::MAX;
        ring.read.store(start, Release);
        ring.write.store(130, Release);
        let mut renderer = Renderer {
            playing: true,
            stable: 24000,
            last_mode: AUTO,
            gain: 1.,
            edge: 1.,
            ..Renderer::default()
        };
        let mut out = [0; 384];
        let t = ring.origin;
        let ms = Duration::from_millis;
        renderer.render_at(&ring, &mut out, t);
        assert_eq!(ring.bridge_left.load(Relaxed), 48);
        assert_eq!(ring.read.load(Relaxed), start);
        renderer.render_at(&ring, &mut out, t + ms(4));
        assert!(
            out.as_chunks::<2>()
                .0
                .iter()
                .all(|lr| lr[0] > 9000 && lr[0] == -lr[1])
        );
        assert!(ring.bridge_left.load(Relaxed) > 0);
        assert!(ring.read.load(Relaxed) < 3);
        assert_eq!(ring.queued() + ring.read.load(Relaxed), 130);
        // No more packets: neither a loop of old sound nor unbounded
        // expansion is allowed.
        let mut audible = 384;
        for i in 2..9 {
            renderer.render_at(&ring, &mut out, t + ms(i * 4));
            audible += out.iter().step_by(2).filter(|&&s| s != 0).count();
        }
        assert!(audible <= (131 + MAX_BRIDGE + 1) as usize);
        assert_eq!(ring.bridge_left.load(Relaxed), 0);
        assert!(out.iter().all(|&s| s == 0));
    }

    #[test]
    fn short_bridge_matches_opposite_phase_channels_and_stops() {
        let ring = Ring::new(App::new(PathBuf::new()));
        // A 400 Hz calibration signal with opposite polarities in L and R.
        // Straddle the ring's u32 cursor boundary at the splice.
        for offset in -600_i32..240 {
            let phase = offset.rem_euclid(120) as f32 * std::f32::consts::TAU / 120.;
            let sample = 12000. * phase.sin();
            ring.samples[(offset as u32 % SIZE) as usize]
                .store(scale_stereo([sample, -sample], 1.), Relaxed);
        }
        let mut bridge = Bridge::default();
        bridge.prepare(&ring, 0, 240, 240);
        assert!(bridge.span >= 96 && bridge.span <= MAX_BRIDGE);
        assert_eq!(bridge.span % 120, 0);
        for i in 0..bridge.span {
            let sample = bridge.sample(&ring, 0, 0., 240);
            let expected = ring.sample(i % 120);
            assert!((sample[0] - expected[0]).abs() < 1.);
            assert_eq!(sample[0], -sample[1]);
        }
        assert_eq!(bridge.left, 0);
        bridge.prepare(&ring, 0, 240, 240);
        assert_eq!(bridge.left, 0, "cannot continuously loop history");
    }

    #[test]
    fn bridge_does_not_repeat_an_isolated_impulse_in_silence() {
        let ring = Ring::new(App::new(PathBuf::new()));
        ring.samples[(SIZE - 60) as usize].store(scale_stereo([0., 24000.], 1.), Relaxed);
        let mut bridge = Bridge::default();
        bridge.prepare(&ring, 0, 240, 240);
        assert_eq!(bridge.left, 0);
        assert!(!ring.thin.load(Relaxed));
    }

    #[test]
    fn long_pause_does_not_inflate_auto_target_or_repeat_the_tail() {
        let ring = Ring::new(App::new(PathBuf::new()));
        let mut q = Queue::new(ring.clone());
        let mut render = Renderer::default();
        let start = Instant::now();
        let mut out = [0; 480];
        for n in 0..300 {
            let now = start + Duration::from_millis(n * 5);
            if n < 200 {
                q.push_at(n, &[64; PCM], now);
            }
            q.tick(now);
            render.render_at(&ring, &mut out, now);
            if n >= 214 {
                assert_eq!(out, [0; 480]);
            }
        }
        let now = start + 2 * SECOND;
        q.push_at(200, &[64; PCM], now);
        q.tick(now);
        render.render_at(&ring, &mut out, now);
        assert_eq!(ring.target.load(Relaxed), 35);
        assert_eq!(q.diagnostics(true).underruns, 0);
        assert_eq!(out, [0; 480]);
    }

    #[test]
    fn in_flight_repair_gets_until_the_guard_then_fills_a_whole_callback() {
        let ring = Ring::new(App::new(PathBuf::new()));
        let mut q = Queue::with_scheme(ring.clone(), repair::Scheme::Sliding);
        let ms = Duration::from_millis(1);
        let t = ring.origin;
        ring.playing.store(true, Release);
        ring.burst.store(16 * 48, Relaxed);
        q.push_at(4, &[4; PCM], t);
        ring.mark_requested(0);
        q.tick(t + 14 * ms);
        assert_eq!((q.lost, q.cursor()), (0, 0));
        q.tick(t + 15 * ms);
        assert_eq!((q.lost, q.cursor()), (4, 5));
        assert!(ring.queued() >= 16 * 48);
    }

    #[test]
    fn rtt_reserve_is_for_the_next_burst_only_and_output_xruns_are_local() {
        let ring = Ring::new(App::new(PathBuf::new()));
        let mut q = Queue::with_scheme(ring.clone(), repair::Scheme::Sliding);
        let t = ring.origin;
        let ms = Duration::from_millis(1);
        q.push_at(0, &[1; PCM], t);
        ring.xruns.store(10, Relaxed);
        q.tick(t + 5 * ms);
        assert_eq!((q.lost, q.adaptive.target), (0, 35));
        q.push_at(4, &[4; PCM], t + 20 * ms);
        let deadline = q.gap(1).unwrap().deadline;
        ring.retry_tail_ms.store(25, Relaxed);
        let retries = q.retries(t + 20 * ms, 4);
        assert_eq!(retries[0].0, 1);
        assert_eq!(retries[0].1, deadline - 6 * ms);
        assert_eq!(q.adaptive.target, 50);
        assert_eq!(q.gap(1).unwrap().deadline, deadline);
    }

    #[test]
    fn deadlines_cross_the_microsecond_wrap_without_false_stalls() {
        let ring = Ring::new(App::new(PathBuf::new()));
        let mut q = Queue::new(ring.clone());
        let mut render = Renderer::default();
        let t = ring.origin + Duration::from_micros(u64::from(u32::MAX) - 1000);
        q.push_at(0, &[20; PCM], t);
        render.render_at(&ring, &mut [0; 480], t);
        let later = t + Duration::from_millis(3);
        assert_eq!(ring.remaining(later, 0), Duration::from_millis(2));
        assert!(!ring.stalled(later));
        assert!(ring.stalled(t + SECOND));
    }
}
