//! Per-session ciphertext cache. Never re-encrypt a sequence number.
use super::*;

const TTL: Duration = Duration::from_millis(150);
const LENGTH: usize = 30;

struct Cached {
    seq: u64,
    sent: Instant,
    packet: [u8; PACKET],
}

pub(crate) struct History(Box<[Option<Cached>]>);

impl History {
    pub fn new() -> Self {
        Self((0..LENGTH).map(|_| None).collect())
    }

    pub fn insert(&mut self, seq: u64, packet: [u8; PACKET], now: Instant) {
        self.0[seq as usize % LENGTH] = Some(Cached {
            seq,
            sent: now,
            packet,
        });
    }

    // One resend at most. A stale request must never evict a newer slot.
    pub fn take(&mut self, seq: u64, now: Instant) -> Option<[u8; PACKET]> {
        let slot = &mut self.0[seq as usize % LENGTH];
        if slot.as_ref()?.seq != seq {
            return None;
        }
        let cached = slot.take()?;
        (now.saturating_duration_since(cached.sent) < TTL).then_some(cached.packet)
    }
}

#[test]
fn one_exact_retry_per_packet_with_expiry_and_wrap() {
    let now = Instant::now();
    let mut history = History::new();
    let session = Session::new([2; 36]);
    let bytes = session.seal(30, &[42; PCM]);
    history.insert(0, [0; PACKET], now);
    history.insert(30, bytes, now);
    assert!(history.take(0, now).is_none());
    assert_eq!(history.take(30, now), Some(bytes));
    assert!(history.take(30, now).is_none());
    history.insert(1, [1; PACKET], now);
    assert!(history.take(1, now + TTL).is_none());
}
