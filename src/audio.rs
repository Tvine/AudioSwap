//! Single producer, single consumer. The callback never allocates, locks or waits.
use super::*;
use adaptive::Adaptive;
use std::sync::atomic::{AtomicU32, AtomicU64};
const FRAMES: u32 = 240;
const SIZE: u32 = 16384;
pub struct Ring {
    samples: Box<[AtomicU32]>,
    write: AtomicU32,
    read: AtomicU32,
    pub target: AtomicU32,
    auto_ms: AtomicU32,
    playing: AtomicBool,
    origin: Instant,
    rendered_us: AtomicU32,
    burst: AtomicU32,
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
            samples: (0..SIZE).map(|_| AtomicU32::new(0)).collect(),
            write: 0.into(),
            read: 0.into(),
            target: 35.into(),
            auto_ms: 35.into(),
            playing: false.into(),
            origin: Instant::now(),
            rendered_us: 0.into(),
            burst: FRAMES.into(),
            underruns: 0.into(),
            thin: false.into(),
            xruns: 0.into(),
            sent: std::array::from_fn(|_| AtomicU64::new(u64::MAX)),
            peak: 0.into(),
            disconnected: false.into(),
            app,
        })
    }
    fn sample(&self, pos: u32) -> [f32; 2] {
        let v = self.samples[(pos % SIZE) as usize].load(Relaxed);
        [v as i16 as f32, (v >> 16) as i16 as f32]
    }
    pub(crate) fn mark_requested(&self, seq: u64) {
        self.sent[seq as usize % HISTORY].store(seq, Release);
    }

    fn micros(&self, now: Instant) -> u32 {
        now.saturating_duration_since(self.origin).as_micros() as u32
    }

    // The next callback consumes a whole burst at once. Even if the
    // ring holds only half a burst, it has until that next call to refill.
    // Leave 2 ms of material for the renderer’s end-of-buffer fade.
    fn remaining(&self, now: Instant, ahead: u64) -> Duration {
        // The callback can publish a timestamp newer than this receive tick.
        // A signed wrapping delta avoids treating it as 71 minutes of silence.
        let age = (self
            .micros(now)
            .wrapping_sub(self.rendered_us.load(Acquire)) as i32)
            .max(0) as u32;
        let burst = u64::from(self.burst.load(Relaxed).max(1));
        let frames = u64::from(self.queued()) + ahead * u64::from(FRAMES);
        let full = frames.saturating_sub(96) / burst;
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
        self.write
            .load(Acquire)
            .wrapping_sub(self.read.load(Acquire))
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
    ring: Arc<Ring>,
    next: u64,
    end: u64,
    // Keep committed originals long enough to reconstruct their partner.
    data: Box<[Slot]>,
    parity: Box<[Slot]>,
    gaps: [Option<Gap>; HISTORY],
    fade_in: bool,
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
        Self {
            ring,
            next: 0,
            end: 0,
            data: vec![None; HISTORY].into_boxed_slice(),
            parity: vec![None; HISTORY].into_boxed_slice(),
            gaps: [None; HISTORY],
            fade_in: false,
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

    fn recover(&self, n: u64) -> Option<repair::Block> {
        let parity = Self::lookup(&self.parity, n & !2)?;
        let other = Self::lookup(&self.data, n ^ 2)?;
        Some(repair::xor(parity, other))
    }

    fn commit(&mut self, pcm: Option<&repair::Block>, repaired: bool) {
        let id = self.next;
        self.gaps[id as usize % HISTORY] = None;
        self.next += 1;
        let r = &self.ring;
        let w = r.write.load(Relaxed);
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
        if w.wrapping_sub(r.read.load(Acquire)) > SIZE - FRAMES {
            self.overflows += 1;
            self.fade_in = true;
            return;
        }
        let period = if pcm.is_none() && !self.fade_in {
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
                    let sample = r.sample(w.wrapping_sub(period).wrapping_add(i % period));
                    scale_stereo(sample, 1. - smooth((i + 1) as f32 / FRAMES as f32))
                }
            };
            r.samples[(w.wrapping_add(i) % SIZE) as usize].store(frame, Relaxed);
        }
        self.fade_in = pcm.is_none();
        r.write.store(w.wrapping_add(FRAMES), Release);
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

    fn drain(&mut self, expire: bool, now: Instant) {
        self.drain_until(self.end, expire, now);
    }

    fn drain_until(&mut self, end: u64, expire: bool, now: Instant) {
        while self.next < end {
            if let Some(data) = Self::lookup(&self.data, self.next).copied() {
                self.commit(Some(&data), false);
            } else if let Some(pcm) = self.recover(self.next) {
                self.commit(Some(&pcm), true);
            } else if expire
                || self.end - self.next > self.window()
                || self.gap(self.next).is_some_and(|g| g.deadline <= now)
            {
                self.commit(None, false);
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
        if first <= self.next {
            return;
        }
        self.drain_until(first.min(self.end), true, now);
        if first > self.next {
            self.lost += first - self.next;
            self.next = first;
            self.end = first;
            self.fade_in = true;
            self.adaptive.interrupt();
        }
        self.drain(false, now);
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
        r.playing.store(false, Release);
        r.rendered_us.store(r.micros(Instant::now()), Release);
        r.read.store(r.write.load(Acquire), Release);
        r.auto_ms.store(35, Relaxed);
        r.thin.store(false, Relaxed);
        self.last_underruns = r.underruns.load(Relaxed);
        self.next = self.end;
        self.gaps.fill(None);
        self.fade_in = true;
        self.adaptive = Adaptive::new(Instant::now());
    }

    pub fn expire(&mut self) {
        self.tick(Instant::now());
    }

    pub(crate) fn tick(&mut self, now: Instant) {
        let r = &self.ring;
        let underruns = r.underruns.load(Relaxed);
        let floor = adaptive::floor_ms(r.burst.load(Relaxed));
        if self.last_underruns != underruns {
            r.thin.store(false, Relaxed);
            self.last_underruns = underruns;
            self.adaptive.starved(now, floor);
        }
        self.adaptive.update(now, floor);
        r.auto_ms.store(self.adaptive.target, Relaxed);
        // Release a gap before the renderer runs out of material. Even when
        // playback is paused, release the tail after a bounded wait.
        if let Some(gap) = self.gap(self.next) {
            let low = r.playing.load(Acquire) && r.remaining(now, 0) <= Duration::from_millis(2);
            if low && now.saturating_duration_since(gap.seen) >= Duration::from_millis(1) {
                self.commit(None, false);
            }
            // Expiry applies only to frames whose own deadline was reached.
            self.drain(false, now);
        }
    }

    pub(crate) fn retries(&self, now: Instant, rtt: u32) -> RetryBatch {
        let mut batch = Vec::new();
        let r = &self.ring;
        let cost = Duration::from_millis(u64::from(rtt.max(1)) + 2);
        for n in self.next..self.end {
            let Some(gap) = self.gap(n) else {
                continue;
            };
            if self.requested[n as usize % HISTORY] == Some(n)
                || r.sent[n as usize % HISTORY].load(Acquire) == n
                || now.saturating_duration_since(gap.seen) < Duration::from_millis(1)
                || Self::lookup(&self.data, n).is_some()
                || self.recover(n).is_some()
            {
                continue;
            }
            let mut deadline = gap.deadline;
            if r.playing.load(Acquire) {
                deadline = deadline.min(now + r.remaining(now, n - self.next));
            }
            if now + cost < deadline {
                batch.push((n, deadline - cost));
                if batch.len() >= MAX_RETRIES {
                    break;
                }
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
        if pcm.len() != PCM || (parity && n & 2 != 0) {
            return;
        }
        let last = if parity { n + 2 } else { n };
        if last < self.next {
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
        }
        if !parity {
            // A bridge can also mark the end of a movie or a user pause.
            // Increase the reserve only once the source has sent more audio.
            let thin = self.ring.thin.swap(false, Relaxed);
            let resumed = self.adaptive.resuming(now);
            self.adaptive.note(n, now);
            if thin && !resumed {
                self.adaptive
                    .starved(now, adaptive::floor_ms(self.ring.burst.load(Relaxed)));
            }
        }
        // Each hole gets an independent deadline, spaced by 5 ms within a
        // burst. A packet arriving later never restarts another hole's clock.
        let missing_end = if parity { last + 1 } else { last };
        for seq in self.end..missing_end {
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
        self.end = self.end.max(last + 1);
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

// Only bridge a brief shortage during continuous playback. Fold a matching
// piece of recent stereo history into the next callback without moving the
// consumer cursor backwards. Never loop across a prolonged pause.
const MAX_BRIDGE: u32 = 480;
#[derive(Default)]
struct Bridge {
    left: u32,
    span: u32,
    overlap: u32,
    cooldown: u32,
}

impl Bridge {
    fn prepare(&mut self, ring: &Ring, pos: u32, available: u32, count: u32) {
        let needed = (count + 96).saturating_sub(available);
        if self.left > 0
            || needed == 0
            || available < 2
            || self.cooldown > 0
            || needed > MAX_BRIDGE + 96
        {
            return;
        }
        self.overlap = 96.min(available - 1);
        let period = match_period(
            ring,
            pos.wrapping_add(self.overlap),
            needed.clamp(FRAMES, MAX_BRIDGE),
            MAX_BRIDGE,
        );
        // Avoid replaying an isolated transient into a quiet or silent tail.
        let peak = |end: u32, length: u32| {
            (1..=length).fold(0.0f32, |peak, i| {
                let [l, r] = ring.sample(end.wrapping_sub(i));
                peak.max(l.abs()).max(r.abs())
            })
        };
        let near = peak(pos.wrapping_add(self.overlap), self.overlap + 48);
        if peak(pos, period) > (3. * near).max(64.) {
            return;
        }
        self.span = period;
        self.left = period;
        // Limit sustained expansion to the 0.5% playback-rate correction
        // budget. The bridge cannot continuously repeat a failing source.
        self.cooldown = period * 200;
        ring.thin.store(true, Relaxed);
    }

    fn sample(&mut self, ring: &Ring, pos: u32, fraction: f32) -> [f32; 2] {
        let k = self.span - self.left;
        let before = pos.wrapping_sub(self.left);
        let a = ring.sample(before);
        let b = ring.sample(before.wrapping_add(1));
        self.left -= 1;
        let mut sample = [
            a[0] + (b[0] - a[0]) * fraction,
            a[1] + (b[1] - a[1]) * fraction,
        ];
        if k < self.overlap {
            let at = pos.wrapping_add(k);
            let x = ring.sample(at);
            let y = ring.sample(at.wrapping_add(1));
            let t = smooth((k + 1) as f32 / self.overlap as f32);
            for j in 0..2 {
                let v = x[j] + (y[j] - x[j]) * fraction;
                sample[j] = v + (sample[j] - v) * t;
            }
        }
        sample
    }
}

#[derive(Default)]
pub struct Renderer {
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
}
impl Renderer {
    pub fn render(&mut self, ring: &Ring, out: &mut [i16]) {
        self.render_at(ring, out, Instant::now());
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
            ring.auto_ms.load(Relaxed).max(adaptive::floor_ms(count))
        } else {
            [15, 35, 105][mode as usize] + self.adaptive
        };
        let target = ms * 48;
        ring.target.store(ms, Relaxed);
        let mut r = ring.read.load(Relaxed);
        let w = ring.write.load(Acquire);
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
        let prefill = if self.quick_refill {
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
        // Slow feedback compensates sound card clock drift independently of Wi-Fi jitter.
        self.average += 0.015 * (w.wrapping_sub(r) as f32 - target as f32 - 120. - self.average);
        let speed = if mode == AUTO {
            1. + (self.average / 96000.).clamp(-0.005, 0.005)
        } else {
            1. + (self.average / 192000.).clamp(-0.003, 0.003)
        };
        let volume = if ring.app.audible.load(Acquire) {
            ring.app.volume.load(Relaxed).min(100) as f32 / 100.
        } else {
            0.
        };
        self.bridge.cooldown = self.bridge.cooldown.saturating_sub(count);
        if mode == AUTO && self.playing && self.stable >= 4800 && blend == 0 {
            self.bridge.prepare(ring, r, w.wrapping_sub(r), count);
        }
        let mut peak = 0;
        out.fill(0);
        for (i, dst) in out.as_chunks_mut::<2>().0.iter_mut().enumerate() {
            if !self.playing {
                break;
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
            let a = ring.sample(r);
            let b = ring.sample(r.wrapping_add(1));
            self.gain += (volume - self.gain) * 0.015;
            // If the producer refills a nearly empty ring between callbacks,
            // continue the envelope instead of jumping to full volume on
            // the next sample. The release and attack each span up to 2 ms.
            let headroom = (w.wrapping_sub(r) + self.bridge.left - 1) as f32 / 96.;
            self.edge = (self.edge + 1. / 96.).min(headroom).min(1.);
            let scale = self.gain * smooth(self.edge);
            let bridge = self.bridge.left > 0;
            let extra = if bridge {
                self.bridge.sample(ring, r, self.fraction)
            } else {
                [0.; 2]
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
                let mut value = if bridge {
                    extra[j]
                } else {
                    a[j] + (b[j] - a[j]) * self.fraction
                };
                if let Some((before, t)) = mix {
                    value = before[j] + (value - before[j]) * t;
                }
                dst[j] = (value * scale) as i16;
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
        ring.rendered_us.store(ring.micros(now), Release);
        ring.playing.store(self.playing, Release);
        ring.peak.store(peak.into(), Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_audio_after_two_consecutive_drops() {
        for mode in 0..=2 {
            for drop_at in 0..=3 {
                let app = App::new(PathBuf::new());
                app.mode.store(mode, Relaxed);
                let ring = Ring::new(app);
                let mut queue = Queue::new(ring.clone());
                let mut encoder = repair::Encoder::new();
                let mut expected = Vec::new();
                for n in 0..16 {
                    let pcm = std::array::from_fn(|i| (n * 71 + i as u64 * 29) as u8);
                    expected.extend_from_slice(&pcm);
                    if n != drop_at && n != drop_at + 1 {
                        queue.push(n, &pcm);
                    }
                    if let Some((seq, bytes)) = encoder.push(n, &pcm, mode == 0) {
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
            let sample = bridge.sample(&ring, 0, 0.);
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
