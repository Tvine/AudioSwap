//! Per-session ciphertext cache. Never re-encrypt a sequence number.
use super::*;

const TTL: Duration = Duration::from_millis(150);
const LENGTH: usize = 30;

struct Cached {
    seq: u64,
    sent: Instant,
    packet: [u8; PACKET],
    retried: bool,
}

pub(crate) struct History {
    slots: Box<[Option<Cached>]>,
    pub next: u64,
}

impl History {
    pub fn new() -> Self {
        Self {
            slots: (0..LENGTH).map(|_| None).collect(),
            next: 0,
        }
    }

    pub fn insert(&mut self, seq: u64, packet: [u8; PACKET], now: Instant) {
        self.next = seq + 1;
        self.slots[seq as usize % LENGTH] = Some(Cached {
            retried: false,
            seq,
            sent: now,
            packet,
        });
    }

    // A packet already retried on UDP can still be part of the cutover.
    // Copy only a contiguous suffix. Never replay a stale tail after a pause.
    pub fn live(&self, from: u64, now: Instant, bytes: &mut Vec<u8>, limit: usize) -> u64 {
        bytes.clear();
        // Preserve the entire missed poll when feasible. For a longer outage
        // jump back to 40 ms of fresh PCM instead of replaying the full cache.
        let start = if self.next.saturating_sub(from) > MAX_LIVE as u64 {
            self.next - 8
        } else {
            from
        };
        for n in start..self.next {
            // A partial window must resume at the first unsent packet.
            if bytes.len() / PACKET == limit {
                return n;
            }
            let item = self.slots[n as usize % LENGTH].as_ref();
            if let Some(c) =
                item.filter(|c| c.seq == n && now.saturating_duration_since(c.sent) < TTL)
            {
                bytes.extend_from_slice(&c.packet);
            } else {
                bytes.clear();
            }
        }
        self.next
    }

    // One resend at most. A stale request must never evict a newer slot.
    pub fn take(&mut self, seq: u64, now: Instant) -> Option<[u8; PACKET]> {
        let cached = self.slots[seq as usize % LENGTH].as_mut()?;
        if cached.seq != seq || cached.retried {
            return None;
        }
        cached.retried = true;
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

#[test]
fn fallback_keeps_only_recent_authenticated_audio() {
    let now = Instant::now();
    let mut history = History::new();
    let session = Session::new([3; 36]);
    for n in 0..100 {
        history.insert(n, session.seal(n, &[n as u8; PCM]), now);
    }
    assert!(history.take(98, now).is_some());
    let mut bytes = Vec::new();
    history.live(7, now, &mut bytes, MAX_LIVE);
    assert_eq!(bytes.len(), 8 * PACKET);
    bytes.clear();
    history.live(76, now, &mut bytes, MAX_LIVE);
    assert_eq!(bytes.len(), MAX_LIVE * PACKET);
    for (n, packet) in (76..100).zip(bytes.as_chunks_mut::<PACKET>().0.iter_mut()) {
        let (seq, pcm) = session.open(packet).unwrap();
        assert_eq!(seq, n);
        assert_eq!(pcm, [n as u8; PCM]);
    }
    bytes.clear();
    history.live(90, now + TTL, &mut bytes, MAX_LIVE);
    assert!(bytes.is_empty());
}

#[test]
fn late_live_poll_keeps_every_packet_across_wasapi_batches() {
    let base = Instant::now();
    for delay_ms in (10..=120).step_by(10) {
        let mut history = History::new();
        let mut cursor = 0;
        for round in 0..50 {
            let time = base + Duration::from_millis(delay_ms * round);
            for k in 0..delay_ms / 5 {
                let seq = cursor + k;
                history.insert(
                    seq,
                    [seq as u8; PACKET],
                    time + Duration::from_millis((k / 2) * 10),
                );
            }
            let mut bytes = Vec::new();
            history.live(
                cursor,
                time + Duration::from_millis(delay_ms),
                &mut bytes,
                MAX_LIVE,
            );
            assert_eq!(bytes.len(), PACKET * (delay_ms / 5) as usize);
            for packet in bytes.as_chunks::<PACKET>().0 {
                assert_eq!(packet[0], cursor as u8);
                cursor += 1;
            }
        }
    }
}

#[test]
fn partial_credit_preserves_order_without_growing_the_backlog() {
    let now = Instant::now();
    let mut history = History::new();
    for seq in 0..50 {
        history.insert(seq, [seq as u8; PACKET], now);
    }
    let mut bytes = Vec::new();
    let next = history.live(30, now, &mut bytes, 2);
    assert_eq!(next, 32);
    assert_eq!(bytes.len(), 2 * PACKET);
    assert_eq!(bytes[PACKET], 31);
    assert_eq!(history.live(next, now, &mut bytes, MAX_LIVE), 50);
    assert_eq!(bytes[0], 32);
    // When seriously behind, skip stale data and deliver only the fresh suffix.
    assert_eq!(history.live(0, now, &mut bytes, 3), 45);
    assert_eq!(bytes.len(), 3 * PACKET);
    assert_eq!(bytes[0], 42);
}
