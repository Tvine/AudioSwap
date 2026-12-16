//! Single producer, single consumer. The callback never allocates, locks or waits.
use super::*;
use std::sync::atomic::AtomicU32;
const FRAMES: u32 = 240;
const SIZE: u32 = 16384;
pub struct Ring {
    samples: Box<[AtomicU32]>,
    write: AtomicU32,
    read: AtomicU32,
    pub target: AtomicU32,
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
            peak: 0.into(),
            disconnected: false.into(),
            app,
        })
    }
    fn sample(&self, pos: u32) -> [f32; 2] {
        let v = self.samples[(pos % SIZE) as usize].load(Relaxed);
        [v as i16 as f32, (v >> 16) as i16 as f32]
    }
    pub fn queued(&self) -> u32 {
        self.write
            .load(Acquire)
            .wrapping_sub(self.read.load(Acquire))
    }
}

const HISTORY: usize = 32;
type Slot = Option<(u64, repair::Block)>;

pub struct Queue {
    ring: Arc<Ring>,
    next: u64,
    end: u64,
    // Keep committed originals long enough to reconstruct their partner.
    data: Box<[Slot]>,
    parity: Box<[Slot]>,
    waiting: Option<Instant>,
    fade_in: bool,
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
            waiting: None,
            fade_in: false,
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
        self.next += 1;
        let r = &self.ring;
        let w = r.write.load(Relaxed);
        if w.wrapping_sub(r.read.load(Acquire)) > SIZE - FRAMES {
            self.lost += 1;
            self.fade_in = true;
            return;
        }
        if pcm.is_none() {
            self.lost += 1;
        } else if repaired {
            self.recovered += 1;
        } else {
            self.received += 1;
        }
        let tail = r.sample(w.wrapping_sub(1));
        for i in 0..FRAMES {
            let frame = if let Some(data) = pcm {
                let p = i as usize * 4;
                let frame = u32::from_le_bytes(data[p..p + 4].try_into().unwrap());
                if self.fade_in && i < 48 {
                    scale_stereo(
                        [frame as i16 as f32, (frame >> 16) as i16 as f32],
                        (i + 1) as f32 / 48.,
                    )
                } else {
                    frame
                }
            } else {
                scale_stereo(tail, 1. - (i + 1) as f32 / FRAMES as f32)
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
            _ => 12,
        }
    }

    fn drain(&mut self, expire: bool) {
        while self.next < self.end {
            if let Some(data) = Self::lookup(&self.data, self.next).copied() {
                self.commit(Some(&data), false);
            } else if let Some(pcm) = self.recover(self.next) {
                self.commit(Some(&pcm), true);
            } else if expire || self.end - self.next > self.window() {
                self.commit(None, false);
            } else {
                self.waiting.get_or_insert_with(Instant::now);
                return;
            }
        }
        self.waiting = None;
    }

    pub fn waiting(&self) -> bool {
        self.waiting.is_some()
    }

    // Do not strand the end of a clip when WASAPI stops producing packets.
    pub fn expire(&mut self) {
        if let Some(start) = self.waiting
            && start.elapsed() >= Duration::from_millis(self.window() * 5)
        {
            self.drain(true);
        }
    }

    pub fn push(&mut self, id: u64, pcm: &[u8]) {
        let parity = id & repair::REPAIR != 0;
        let n = id & !repair::REPAIR;
        if pcm.len() != PCM || (parity && n & 2 != 0) {
            return;
        }
        let last = if parity { n + 2 } else { n };
        if last < self.next {
            return;
        }
        if last - self.next > 32 {
            // Bounded work even after a long Wi-Fi outage. Account for queued
            // data before skipping the rest of the gap.
            self.drain(true);
            self.lost += last - self.next;
            self.next = last;
            self.fade_in = true;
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
        self.drain(false);
    }
}

fn scale_stereo(samples: [f32; 2], gain: f32) -> u32 {
    (samples[0] * gain) as i16 as u16 as u32 | (((samples[1] * gain) as i16 as u32) << 16)
}

#[derive(Default)]
pub struct Renderer {
    playing: bool,
    prefill_frames: u32,
    fraction: f32,
    gain: f32,
    average: f32,
    stable: u32,
    adaptive: u32,
    last_mode: u8,
}
impl Renderer {
    pub fn render(&mut self, ring: &Ring, out: &mut [i16]) {
        let mode = ring.app.mode.load(Relaxed).min(2);
        if mode != self.last_mode {
            *self = Self {
                last_mode: mode,
                ..Default::default()
            };
        }
        let ms = [15, 35, 105][mode as usize] + self.adaptive;
        let target = ms * 48;
        ring.target.store(ms, Relaxed);
        let mut r = ring.read.load(Relaxed);
        let w = ring.write.load(Acquire);
        if w.wrapping_sub(r) > target + 1440 {
            r = w.wrapping_sub(target);
            self.gain = 0.;
            self.fraction = 0.;
        }
        // Windows loopback may stop producing packets immediately after a short
        // notification. Never hold it indefinitely while waiting for a full buffer.
        if !self.playing && w.wrapping_sub(r) > 1 {
            self.prefill_frames += (out.len() / 2) as u32;
        }
        if !self.playing && (w.wrapping_sub(r) >= target || self.prefill_frames >= target) {
            self.prefill_frames = 0;
            self.playing = true;
            self.average = 0.;
            self.fraction = 0.;
        }
        // Slow feedback compensates sound card clock drift independently of Wi-Fi jitter.
        self.average += 0.015 * (w.wrapping_sub(r) as f32 - target as f32 - 120. - self.average);
        let speed = 1. + (self.average / 192000.).clamp(-0.003, 0.003);
        let volume = ring.app.volume.load(Relaxed).min(100) as f32 / 100.;
        let mut peak = 0;
        out.fill(0);
        for dst in out.as_chunks_mut::<2>().0 {
            if !self.playing {
                break;
            }
            if w.wrapping_sub(r) < 2 {
                if self.stable > 4800 {
                    self.adaptive = (self.adaptive + 5).min(if mode == 0 { 10 } else { 30 });
                }
                self.stable = 0;
                self.playing = false;
                self.gain = 0.;
                break;
            }
            let a = ring.sample(r);
            let b = ring.sample(r.wrapping_add(1));
            self.gain += (volume - self.gain) * 0.015;
            let scale = self.gain * (w.wrapping_sub(r) as f32 / 96.).min(1.);
            for j in 0..2 {
                dst[j] = ((a[j] + (b[j] - a[j]) * self.fraction) * scale) as i16;
                peak = peak.max(dst[j].unsigned_abs());
            }
            self.fraction += speed;
            r = r.wrapping_add(self.fraction as u32);
            self.fraction = self.fraction.fract();
            self.stable += 1;
            if self.stable >= 480000 {
                self.stable = 0;
                self.adaptive = self.adaptive.saturating_sub(5);
            }
        }
        ring.read.store(r, Release);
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
        queue.waiting = Some(Instant::now() - SECOND);
        queue.expire();
        assert!(!queue.waiting());
        assert_eq!((queue.received, queue.lost, queue.recovered), (2, 1, 0));
        assert_eq!(ring.sample(FRAMES * 2 - 1), [0., 0.]);
        assert!(ring.sample(FRAMES * 2)[0] < 500.);
        assert_eq!(ring.sample(FRAMES * 2 + 48), ring.sample(0));
    }
}
