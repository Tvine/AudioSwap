//! Read a clocked stream of audio blocks on the existing TLS connection.
//! Feedback is periodic and never gates an individual 5 ms audio packet.
use super::*;
use std::sync::mpsc::SyncSender;

const REPORT: Duration = Duration::from_millis(35);

pub(super) fn receive_audio(
    tls: &mut Control,
    app: &App,
    mut cursor: u64,
    start: Instant,
    batches: SyncSender<Batch>,
) -> Result<()> {
    let mut last_report = start;
    let mut confirmed = cursor;
    let mut pending = true;
    while app.running() {
        let Reply::Flow {
            next,
            count,
            ack,
            pc,
        } = receive::<Reply>(tls)?
        else {
            bail!("Неверный ответ ПК");
        };
        ensure!(
            usize::from(count) <= MAX_LIVE
                && next.saturating_sub(cursor) >= u64::from(count)
                && next >= cursor
        );
        app.trace.receive_pc(pc);
        if ack {
            ensure!(pending);
            pending = false;
            let ms = last_report.elapsed().as_micros().div_ceil(1000) as u32;
            app.set(|s| s.rtt = ms);
        }
        if count > 0 {
            let mut bytes = vec![0; usize::from(count) * PACKET];
            tls.read_exact(&mut bytes)?;
            if batches.send(Batch::Stream(bytes)).is_err() {
                break;
            }
        }
        cursor = next;
        // A cutover or a catch-up batch can consume the whole server window
        // before the next timer tick. Give it credit immediately in that case.
        if !pending
            && (cursor - confirmed >= (MAX_LIVE / 2) as u64 || last_report.elapsed() >= REPORT)
        {
            last_report = Instant::now();
            confirmed = cursor;
            pending = true;
            send(tls, &stats(app, true, Some(cursor), Vec::new()))?;
        }
    }
    Ok(())
}
