//! WASAPI packets need not end on 5 ms boundaries. Carry the exact tail
//! across reads, but never splice two different streams into one packet.
use anyhow::Result;
use audioswap::PCM;
use std::time::Duration;

pub struct Packetizer {
    bytes: [u8; PCM],
    used: usize,
}

impl Packetizer {
    pub fn new() -> Self {
        Self {
            bytes: [0; PCM],
            used: 0,
        }
    }

    pub fn push(
        &mut self,
        mut data: &[u8],
        discontinuity: bool,
        mut emit: impl FnMut(&[u8; PCM]) -> Result<()>,
    ) -> Result<()> {
        debug_assert!(data.len().is_multiple_of(4));
        if discontinuity {
            self.finish(&mut emit)?;
        }
        while !data.is_empty() {
            let count = (PCM - self.used).min(data.len());
            self.bytes[self.used..self.used + count].copy_from_slice(&data[..count]);
            self.used += count;
            data = &data[count..];
            if self.used == PCM {
                self.used = 0;
                emit(&self.bytes)?;
            }
        }
        Ok(())
    }

    pub fn finish(&mut self, mut emit: impl FnMut(&[u8; PCM]) -> Result<()>) -> Result<()> {
        if self.used == 0 {
            return Ok(());
        }
        // Only the padding is synthetic. Preserve even the last stereo frame,
        // then ramp to silence within the unused space (at most one ms).
        let used = std::mem::take(&mut self.used);
        let (body, pad) = self.bytes.split_at_mut(used);
        let last = &body[used - 4..];
        pad.fill(0);
        let fade = (pad.len() / 4).min(48);
        for (i, dst) in pad.as_chunks_mut::<4>().0.iter_mut().take(fade).enumerate() {
            for c in [0, 2] {
                let v = i16::from_le_bytes([last[c], last[c + 1]]);
                let x = i32::from(v) * (fade - 1 - i) as i32 / fade as i32;
                dst[c..c + 2].copy_from_slice(&(x as i16).to_le_bytes());
            }
        }
        emit(&self.bytes)
    }
}

// Wait two default mix periods on an active endpoint. GetDevicePeriod
// reports 100 ns units. Unavailable or invalid values use the usual 10 ms.
pub fn idle_timeout(period: Option<i64>) -> Duration {
    let ticks = period.filter(|p| *p > 0).unwrap_or(100_000) as u64;
    Duration::from_millis(ticks.div_ceil(5000).clamp(15, 80))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn varying_capture_sizes_keep_every_byte_and_flush_once() {
        let signal: Vec<_> = (0..4 * PCM + 44).map(|i| (i * 37) as u8).collect();
        let mut p = Packetizer::new();
        let mut actual = vec![];
        let mut emit = |frame: &[u8; PCM]| {
            actual.extend_from_slice(frame);
            Ok(())
        };
        let mut at = 0;
        for n in [4, 488, 1560, 960, 872] {
            p.push(&signal[at..at + n], false, &mut emit).unwrap();
            at += n;
        }
        assert_eq!(at, signal.len());
        p.finish(&mut emit).unwrap();
        p.finish(&mut emit).unwrap();
        assert_eq!(actual.len(), 5 * PCM);
        assert_eq!(&actual[..signal.len()], signal);
        assert!(actual[signal.len() + 48 * 4..].iter().all(|&v| v == 0));
    }

    #[test]
    fn discontinuity_keeps_a_short_tail_separate_from_the_next_device() {
        let mut p = Packetizer::new();
        let mut actual = vec![];
        let mut emit = |data: &[u8; PCM]| {
            actual.push(*data);
            Ok(())
        };
        let last = [0xff, 0x7f, 0x00, 0x80];
        p.push(&last, false, &mut emit).unwrap();
        p.push(&[42; PCM], true, &mut emit).unwrap();
        p.finish(&mut emit).unwrap();
        assert_eq!(actual.len(), 2);
        assert_eq!(actual[1], [42; PCM]);
        assert_eq!(actual[0][..4], last);
        let mut prev = [i16::MAX, i16::MIN];
        for f in actual[0].as_chunks::<4>().0 {
            let l = i16::from_le_bytes([f[0], f[1]]);
            let r = i16::from_le_bytes([f[2], f[3]]);
            assert!((0..=prev[0]).contains(&l) && (prev[1]..=0).contains(&r));
            prev = [l, r];
        }
        assert_eq!(prev, [0, 0]);
    }

    #[test]
    fn capture_timeout_tracks_endpoint_period_and_is_bounded() {
        assert_eq!(idle_timeout(None).as_millis(), 20);
        assert_eq!(idle_timeout(Some(-1)).as_millis(), 20);
        assert_eq!(idle_timeout(Some(30_000)).as_millis(), 15);
        assert_eq!(idle_timeout(Some(100_000)).as_millis(), 20);
        assert_eq!(idle_timeout(Some(170_001)).as_millis(), 35);
        assert_eq!(idle_timeout(Some(i64::MAX)).as_millis(), 80);
    }
}
