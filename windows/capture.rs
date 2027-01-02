use super::packetizer::{Packetizer, idle_timeout};
use audioswap::{journal::Event, server::Sender};
use std::sync::atomic::Ordering::Relaxed;
use std::{
    sync::mpsc::{self, RecvTimeoutError},
    thread,
    time::{Duration, Instant},
};
use wasapi::*;
use windows_sys::{
    Win32::System::Threading::{AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW},
    core::w,
};

pub fn run(mut sender: Sender) {
    if initialize_mta().is_err() {
        sender.app.trace.capture.errors.fetch_add(1, Relaxed);
        sender.app.trace.event(Event::CaptureError);
        return;
    }
    // Give only the WASAPI worker the standard Windows multimedia profile.
    // MMCSS is optional: a disabled service leaves ordinary scheduling intact.
    let mut index = 0;
    let task = unsafe { AvSetMmThreadCharacteristicsW(w!("Audio"), &mut index) };
    while sender.running() {
        let mut packets = Packetizer::new();
        let result = record(&mut sender, &mut packets);
        if !sender.running() {
            break;
        }
        // Device changes and invalidations can end capture mid-packet.
        if packets.finish(|block| sender.send(block)).is_err() {
            break;
        }
        sender.flush_repairs();
        if result.is_err() {
            sender.app.trace.capture.errors.fetch_add(1, Relaxed);
            sender.app.trace.event(Event::CaptureError);
            sender.app.set(|s| {
                s.source = "Проверьте устройство вывода Windows".into();
                s.peak = 0;
            });
            // The output may be temporarily absent during a device switch.
            // Notice Stop promptly so a reconnect can take over the listener.
            for _ in 0..15 {
                if !sender.running() {
                    break;
                }
                thread::sleep(Duration::from_millis(50));
            }
        }
    }
    if !task.is_null() {
        // The registration must be reverted by the registering thread.
        unsafe { AvRevertMmThreadCharacteristics(task) };
    }
    deinitialize();
}

// A COM query for the default device may block behind driver or audio
// service work. Keep it off the capture thread. Each watcher owns its own
// COM apartment. Dropping the stop sender wakes it even on an early error.
fn watch_device(id: String) -> (mpsc::Sender<()>, mpsc::Receiver<()>) {
    let (stop, wait) = mpsc::channel();
    let (notify, switched) = mpsc::channel();
    let _ = thread::Builder::new()
        .name("AudioSwap devices".into())
        .spawn(move || {
            if initialize_mta().is_err() {
                return;
            }
            if let Ok(devices) = DeviceEnumerator::new() {
                while let Err(RecvTimeoutError::Timeout) =
                    wait.recv_timeout(Duration::from_millis(800))
                {
                    let current = devices
                        .get_default_device_for_role(&Direction::Render, &Role::Multimedia)
                        .and_then(|d| d.get_id());
                    if current.is_ok_and(|value| value != id) {
                        let _ = notify.send(());
                        break;
                    }
                }
            }
            deinitialize();
        });
    (stop, switched)
}

fn record(sender: &mut Sender, packets: &mut Packetizer) -> anyhow::Result<()> {
    let enumerator = DeviceEnumerator::new()?;
    let endpoint = || enumerator.get_default_device_for_role(&Direction::Render, &Role::Multimedia);
    let device = endpoint()?;
    let id = device.get_id()?;
    let name = device.get_friendlyname()?;
    let mut client = device.get_iaudioclient()?;
    let format = WaveFormat::new(16, 16, &SampleType::Int, 48000, 2, None);
    // Render endpoint + Capture direction selects WASAPI loopback. Windows mixes
    // and downconverts the native endpoint format to stereo PCM at 48 kHz.
    client.initialize_client(
        &format,
        &Direction::Capture,
        &StreamMode::EventsShared {
            autoconvert: true,
            buffer_duration_hns: 0,
        },
    )?;
    let event = client.set_get_eventhandle()?;
    let input = client.get_audiocaptureclient()?;
    let mut buffer = vec![0; client.get_buffer_size()? as usize * 4];
    let idle = idle_timeout(client.get_device_period().ok().map(|p| p.0));
    let mut last_input = None;
    client.start_stream()?;
    sender.app.set(|s| s.source = name);
    let (_stop_watcher, switched) = watch_device(id);
    while sender.running() {
        let wait = last_input.map_or(80, |last: Instant| {
            idle.saturating_sub(last.elapsed()).as_millis().max(1) as u32
        });
        let _ = event.wait_for_event(wait);
        // Drain the driver first. A late wakeup must not insert padding in
        // the middle of continuous audio already waiting in WASAPI.
        while sender.running() && input.get_next_packet_size()?.unwrap_or(0) > 0 {
            let (n, info) = input.read_from_device(&mut buffer)?;
            if n == 0 {
                break;
            }
            let data = &mut buffer[..n as usize * 4];
            if info.flags.silent {
                data.fill(0)
            }
            if info.flags.data_discontinuity {
                sender
                    .app
                    .trace
                    .capture
                    .discontinuities
                    .fetch_add(1, Relaxed);
                sender.app.trace.event(Event::Discontinuity);
            }
            packets.push(data, info.flags.data_discontinuity, |block| {
                sender.send(block)
            })?;
            last_input = Some(Instant::now());
        }
        if last_input.is_some_and(|t| t.elapsed() >= idle) {
            packets.finish(|block| sender.send(block))?;
            sender.flush_repairs();
            sender.app.set(|s| s.peak = 0);
            last_input = None;
        }
        if switched.try_recv().is_ok() {
            sender.app.trace.capture.changes.fetch_add(1, Relaxed);
            sender.app.trace.event(Event::CaptureChange);
            break;
        }
    }
    client.stop_stream()?;
    Ok(())
}
