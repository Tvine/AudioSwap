//! Own the device on one thread for its entire life. AAudio can block for
//! hundreds of milliseconds in open, stop or close during a route change.
//! The network receiver must keep consuming UDP and TLS throughout.
use super::*;
use std::sync::mpsc::{Receiver, RecvTimeoutError, TryRecvError};

const POLL: Duration = Duration::from_millis(50);
const RETRY: Duration = Duration::from_millis(150);
const MAX_ATTEMPTS: u32 = 12;

pub(super) fn play<P: Output>(
    ring: Arc<Ring>,
    open: &impl Fn(Arc<Ring>) -> Result<P>,
    stop: Receiver<()>,
) -> Result<()> {
    let mut attempts = 0;
    while ring.app.running() && stop.try_recv() == Err(TryRecvError::Empty) {
        ensure!(attempts < MAX_ATTEMPTS, "Ошибка аудиовыхода");
        attempts += 1;
        let mut output = match open(ring.clone()) {
            Ok(output) => output,
            Err(err) => {
                ring.app.trace.output_error(Event::OutputError);
                if attempts == MAX_ATTEMPTS {
                    return Err(err);
                }
                // Both the initial device and a replacement route can take
                // time to become available. Shutdown interrupts the backoff.
                ring.begin_output();
                if stop.recv_timeout(RETRY) != Err(RecvTimeoutError::Timeout) {
                    break;
                }
                continue;
            }
        };
        let opened = Instant::now();
        ring.output_ready(opened);
        while !ring.disconnected.load(Acquire) {
            if stop.recv_timeout(POLL) != Err(RecvTimeoutError::Timeout) || !ring.app.running() {
                return Ok(());
            }
            if !ring.disconnected.load(Acquire) {
                output.poll(Instant::now());
            }
        }
        ring.app.trace.output_error(Event::OutputDisconnected);
        if opened.elapsed() >= 5 * SECOND {
            attempts = 0;
        }
        // Never move the consumer cursor underneath a running callback.
        drop(output);
        ring.begin_output();
        // AAudio can report a successful open and immediately disconnect
        // while Android is still moving the route. Space those retries too.
        let delay = RETRY.saturating_sub(opened.elapsed());
        if !delay.is_zero() && stop.recv_timeout(delay) != Err(RecvTimeoutError::Timeout) {
            break;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{atomic::AtomicU32, mpsc};

    #[test]
    fn temporary_device_failure_and_disconnect_are_retried_on_the_same_owner() {
        let ring = Ring::new(App::new(PathBuf::new()));
        ring.begin_output();
        let (shutdown, stop) = mpsc::channel();
        let calls = AtomicU32::new(0);
        let owner = thread::current().id();
        play(
            ring,
            &|r| {
                assert_eq!(owner, thread::current().id());
                assert!(!r.disconnected.load(Acquire));
                match calls.fetch_add(1, Relaxed) {
                    0 => bail!("route not ready"),
                    1 => r.disconnected.store(true, Release),
                    _ => shutdown.send(()).unwrap(),
                }
                Ok(r)
            },
            stop,
        )
        .unwrap();
        assert_eq!(calls.load(Relaxed), 3);
    }

    #[test]
    fn repeated_device_disconnects_terminate_and_shutdown_interrupts_retry() {
        let ring = Ring::new(App::new(PathBuf::new()));
        let (_shutdown, stop) = mpsc::channel();
        let calls = AtomicU32::new(0);
        let res = play(
            ring.clone(),
            &|r| {
                calls.fetch_add(1, Relaxed);
                r.disconnected.store(true, Release);
                Ok(r)
            },
            stop,
        );
        assert!(res.is_err());
        assert_eq!(calls.load(Relaxed), MAX_ATTEMPTS);
        let (shutdown, stop) = mpsc::channel();
        play::<Arc<Ring>>(
            ring,
            &|_| {
                shutdown.send(()).unwrap();
                bail!("shutdown during open")
            },
            stop,
        )
        .unwrap();
    }
}
