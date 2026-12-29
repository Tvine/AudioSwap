#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
mod capture;
#[cfg(windows)]
mod desktop;
#[cfg(any(windows, test))]
mod packetizer;

#[cfg(windows)]
fn main() {
    desktop::run()
}

#[cfg(not(windows))]
fn main() {
    eprintln!("AudioSwap requires Windows. Use cargo test --lib on this platform.")
}
