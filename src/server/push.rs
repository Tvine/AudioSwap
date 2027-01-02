//! After a negotiated UDP failover, the capture clock paces TCP too. Only
//! this worker owns TLS. The capture thread updates the short history and
//! wakes us, never waiting on socket I/O or on the phone's control messages.
use super::*;
use std::collections::VecDeque;
use std::io::ErrorKind;
use std::sync::mpsc::{Receiver, RecvTimeoutError};

const KEEPALIVE: Duration = Duration::from_millis(200);
const FEEDBACK_TIMEOUT: Duration = Duration::from_secs(4);
// A report from Android is an application-level progress notification.
// A slow return path must not stop a writable TCP stream every 120 ms.
// Allow up to 480 ms of outstanding audio, without waiting to prefill it.
// A single message is still limited to MAX_LIVE (120 ms) on the wire.
const CREDIT: usize = 4 * MAX_LIVE;

// Track actual sent PCM, not the numerical distance between cursors. After
// trimming stale audio, skipped sequence numbers consume no transport credit.
struct Flight {
    sent: VecDeque<u64>,
}

impl Flight {
    fn new() -> Self {
        Self {
            sent: VecDeque::with_capacity(CREDIT),
        }
    }

    fn allowance(&self) -> usize {
        (CREDIT - self.sent.len()).min(MAX_LIVE)
    }

    fn record(&mut self, next: u64, count: usize) {
        debug_assert!(count <= self.allowance());
        self.sent.extend(next - count as u64..next);
    }

    fn confirm(&mut self, consumed: u64) {
        while self.sent.front().is_some_and(|&n| n < consumed) {
            self.sent.pop_front();
        }
    }
}

// A TCP read can split either the length prefix or the JSON body. Preserve
// both across WouldBlock; never read more than the current message.
struct Inbox {
    data: [u8; 1026],
    filled: usize,
}

impl Inbox {
    fn new() -> Self {
        Self {
            data: [0; 1026],
            filled: 0,
        }
    }

    fn poll(&mut self, r: &mut impl Read) -> Result<Option<Stats>> {
        loop {
            let end = if self.filled < 2 {
                2
            } else {
                let size = u16::from_be_bytes([self.data[0], self.data[1]]) as usize;
                ensure!((1..=1024).contains(&size));
                2 + size
            };
            if self.filled == end {
                self.filled = 0;
                return Ok(Some(serde_json::from_slice(&self.data[2..end])?));
            }
            match r.read(&mut self.data[self.filled..end]) {
                Ok(0) => bail!("Телефон отключился"),
                Ok(n) => self.filled += n,
                Err(e) if e.kind() == ErrorKind::WouldBlock => return Ok(None),
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(e.into()),
            }
        }
    }
}

impl Server {
    pub(super) fn push_audio(
        &self,
        tls: &mut StreamOwned<ServerConnection, TcpStream>,
        id: &str,
        history: &Mutex<History>,
        wake: &Receiver<()>,
        mut cursor: u64,
        mut bytes: Vec<u8>,
    ) -> Result<()> {
        tls.sock.set_nonblocking(true)?;
        let mut inbox = Inbox::new();
        let mut record = Vec::with_capacity(MAX_LIVE * PACKET + 128);
        let mut confirmed = cursor;
        let mut flight = Flight::new();
        let mut last_feedback = Instant::now();
        let mut last_send = last_feedback;
        let mut ack = true; // acknowledge the initial request for live audio
        while self.app.running() && self.phones.lock().unwrap().contains_key(id) {
            if let Some(stat) = inbox.poll(tls)? {
                let Some(consumed) = stat.live_from else {
                    bail!("Ожидается номер пакета");
                };
                ensure!((confirmed..=cursor).contains(&consumed));
                confirmed = consumed;
                flight.confirm(consumed);
                last_feedback = Instant::now();
                ack = true;
                let mode = stat.mode.min(AUTO);
                self.report(stat, mode);
            }
            ensure!(
                last_feedback.elapsed() < FEEDBACK_TIMEOUT,
                "Нет ответа от телефона"
            );

            // Limit both application and kernel backlog. Under a slow receiver
            // the next transmit takes a fresh suffix directly from the cache.
            if !tls.conn.wants_write() {
                bytes.clear();
                let mut next = cursor;
                let remaining = flight.allowance();
                if remaining > 0 {
                    let cache = history.lock().unwrap();
                    ensure!(cursor <= cache.next);
                    next = cache.live(cursor, Instant::now(), &mut bytes, remaining);
                }
                if ack || !bytes.is_empty() || last_send.elapsed() >= KEEPALIVE {
                    let count = (bytes.len() / PACKET) as u8;
                    record.clear();
                    send(
                        &mut record,
                        &Reply::Flow {
                            next,
                            count,
                            ack,
                            pc: if ack {
                                self.app.trace.pc_report()
                            } else {
                                None
                            },
                        },
                    )?;
                    record.extend_from_slice(&bytes);
                    // Only queue a new frame when rustls's previous buffer is
                    // empty. A partial socket write stays in rustls until flush.
                    tls.conn.writer().write_all(&record)?;
                    flight.record(next, usize::from(count));
                    cursor = next;
                    ack = false;
                    last_send = Instant::now();
                }
            }
            if tls.conn.wants_write() {
                match tls.flush() {
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {
                        self.app.trace.capture.backpressure.fetch_add(1, Relaxed);
                    }
                    other => other?,
                }
            }
            let delay = if tls.conn.wants_write() || flight.allowance() == 0 {
                Duration::from_millis(2)
            } else if cursor == confirmed {
                Duration::from_millis(20)
            } else {
                Duration::from_millis(5)
            };
            if matches!(
                wake.recv_timeout(delay),
                Err(RecvTimeoutError::Disconnected)
            ) {
                break;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;

    #[test]
    fn throttled_feedback_does_not_gate_audio_or_enlarge_wire_batches() {
        let mut flight = Flight::new();
        // 35 ms before reporting, 260 ms reverse delay, plus a 20 ms RTT.
        for n in 0..64 {
            assert_eq!(flight.allowance(), MAX_LIVE);
            flight.record(n + 1, 1);
        }
        flight.confirm(7);
        flight.confirm(63);
        assert_eq!(flight.sent.len(), 1);
        for n in 64..64 + CREDIT as u64 - 1 {
            flight.record(n + 1, 1);
        }
        assert_eq!(flight.allowance(), 0);
        flight.confirm(64);
        assert_eq!(flight.allowance(), 1);
        flight.confirm(64 + CREDIT as u64 - 1);
        assert!(flight.sent.is_empty());
    }

    #[test]
    fn skipping_stale_history_never_charges_unsent_pcm() {
        let mut flight = Flight::new();
        flight.record(12, 12);
        flight.record(5000, 8);
        flight.confirm(10);
        assert_eq!(flight.sent.len(), 10);
        assert_eq!(flight.allowance(), MAX_LIVE);
        flight.confirm(4994);
        assert_eq!(flight.sent.len(), 6);
        flight.confirm(5000);
        flight.record(6000, 0);
        assert!(flight.sent.is_empty());
    }

    struct Available<'a>(&'a [u8]);
    impl Read for Available<'_> {
        fn read(&mut self, dst: &mut [u8]) -> io::Result<usize> {
            if self.0.is_empty() {
                Err(ErrorKind::WouldBlock.into())
            } else {
                self.0.read(dst)
            }
        }
    }

    #[test]
    fn feedback_survives_every_split_and_preserves_next_record() {
        let mut bytes = vec![];
        let message = |cursor| {
            serde_json::json!({
                "mode": AUTO, "received": cursor, "lost": 2, "buffer": 35, "rtt": 4,
                "live_from": cursor,
            })
        };
        send(&mut bytes, &message(27)).unwrap();
        let len = bytes.len();
        send(&mut bytes, &message(35)).unwrap();
        for split in 0..len {
            let mut reader = Inbox::new();
            let first = &mut Available(&bytes[..split]);
            assert!(reader.poll(first).unwrap().is_none());
            let rest = &mut Available(&bytes[split..]);
            assert_eq!(reader.poll(rest).unwrap().unwrap().live_from, Some(27));
            assert_eq!(reader.poll(rest).unwrap().unwrap().live_from, Some(35));
            assert!(reader.poll(rest).unwrap().is_none());
        }
    }

    #[test]
    fn invalid_length_or_partial_disconnect_ends_feedback() {
        for prefix in [0_u16, 1025, u16::MAX] {
            assert!(
                Inbox::new()
                    .poll(&mut Available(&prefix.to_be_bytes()))
                    .is_err()
            );
        }
        let mut reader = Inbox::new();
        assert!(
            reader
                .poll(&mut Available(&[0, 3, b'{']))
                .unwrap()
                .is_none()
        );
        assert!(reader.poll(&mut io::empty()).is_err());
    }
}
