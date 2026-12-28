use audioswap::{PCM, server::Sender};
use std::{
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
        return;
    }
    // Give only the WASAPI worker the standard Windows multimedia profile.
    // MMCSS is optional: a disabled service leaves ordinary scheduling intact.
    let mut index = 0;
    let task = unsafe { AvSetMmThreadCharacteristicsW(w!("Audio"), &mut index) };
    while sender.running() {
        if record(&mut sender).is_err() {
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

fn record(sender: &mut Sender) -> anyhow::Result<()> {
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
    let mut frame = [0; PCM];
    let mut position = 0;
    client.start_stream()?;
    sender.app.set(|s| s.source = name);
    let mut last_check = Instant::now();
    while sender.running() {
        if event.wait_for_event(80).is_err() {
            sender.app.set(|s| s.peak = 0);
            if position > 0 {
                frame[position..].fill(0);
                sender.send(&frame)?;
                position = 0;
            }
        }
        while sender.running() && input.get_next_packet_size()?.unwrap_or(0) > 0 {
            let (n, info) = input.read_from_device(&mut buffer)?;
            if n == 0 {
                break;
            }
            let mut data = &mut buffer[..n as usize * 4];
            if info.flags.silent {
                data.fill(0)
            }
            if info.flags.data_discontinuity {
                position = 0
            }
            while !data.is_empty() {
                let size = (PCM - position).min(data.len());
                frame[position..position + size].copy_from_slice(&data[..size]);
                position += size;
                data = &mut data[size..];
                if position == PCM {
                    sender.send(&frame)?;
                    position = 0;
                }
            }
        }
        if last_check.elapsed() >= Duration::from_millis(800) {
            if endpoint()?.get_id()? != id {
                break;
            }
            last_check = Instant::now();
        }
    }
    client.stop_stream()?;
    Ok(())
}
