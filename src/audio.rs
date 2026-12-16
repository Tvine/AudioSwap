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

pub struct Queue {
    ring: Arc<Ring>,
    next: u64,
    pending: [Option<(u64, [u8; PCM])>; 4],
    pub received: u64,
    pub lost: u64,
}
impl Queue {
    pub fn new(ring: Arc<Ring>) -> Self {
        Self {
            ring,
            next: 0,
            pending: [None; 4],
            received: 0,
            lost: 0,
        }
    }
    fn commit(&mut self) {
        let r = &self.ring;
        let slot = &mut self.pending[self.next as usize % 4];
        let packet = slot.take().filter(|(n, _)| *n == self.next);
        self.next += 1;
        if packet.is_none() {
            self.lost += 1;
        }
        let w = r.write.load(Relaxed);
        if w.wrapping_sub(r.read.load(Acquire)) > SIZE - FRAMES {
            return;
        }
        let tail = r.sample(w.wrapping_sub(1));
        for i in 0..FRAMES {
            let frame = if let Some((_, data)) = &packet {
                let p = i as usize * 4;
                u32::from_le_bytes(data[p..p + 4].try_into().unwrap())
            } else {
                let fade = 1. - (i + 1) as f32 / FRAMES as f32;
                (tail[0] * fade) as i16 as u16 as u32 | (((tail[1] * fade) as i16 as u32) << 16)
            };
            r.samples[(w.wrapping_add(i) % SIZE) as usize].store(frame, Relaxed);
        }
        r.write.store(w.wrapping_add(FRAMES), Release);
    }
    pub fn push(&mut self, n: u64, pcm: &[u8]) {
        if n < self.next || n > u64::MAX - 8 || pcm.len() != PCM {
            return;
        }
        if n - self.next > 32 {
            self.lost += n - self.next;
            self.next = n;
            self.pending.fill(None);
        }
        while n - self.next >= 4 {
            self.commit()
        }
        let slot = &mut self.pending[n as usize % 4];
        if slot.is_some() {
            return;
        }
        *slot = Some((n, pcm.try_into().unwrap()));
        self.received += 1;
        // Allow two subsequent sequence numbers for reordering before concealment.
        while self.pending[self.next as usize % 4].is_some() || n >= self.next + 2 {
            self.commit();
        }
    }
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
