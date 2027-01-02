//! Shared transport, pairing and audio engine for both AudioSwap applications.
use anyhow::{Result, bail, ensure};
use ring::{
    aead, digest,
    rand::{SecureRandom, SystemRandom},
};
use rustls::{ClientConnection, StreamOwned, pki_types::CertificateDer};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{Read, Write},
    net::{Ipv4Addr, SocketAddr, TcpStream, UdpSocket},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU8, Ordering::*},
    },
    thread,
    time::{Duration, Instant},
};

mod adaptive;
pub mod journal;
use journal::Event;
#[cfg(target_os = "android")]
mod android;
pub mod audio;
pub mod client;
#[cfg(not(target_os = "android"))]
mod history;
mod repair;
#[cfg(not(target_os = "android"))]
pub mod server;

pub const PORT: u16 = 48531;
pub const PCM: usize = 960;
pub const AUTO: u8 = 3;
const MAX_RETRIES: usize = 8;
// Tolerate a delayed poll even when Auto is already at 65 ms. This is a
// response limit, not a prefill: available data is always returned immediately.
const MAX_LIVE: usize = 24;
const PACKET: usize = 8 + PCM + 16;
const FIND: &[u8] = b"AudioSwap/1?";
const SECOND: Duration = Duration::from_secs(1);

#[derive(Default, Clone, Serialize, Deserialize, Debug)]
pub struct Peer {
    pub ip: String,
    pub name: String,
    pub fingerprint: String,
}

#[derive(Default, Clone, Serialize, Deserialize, Debug)]
pub struct Diagnostics {
    pub jitter: u32,
    pub after_request: u64,
    pub overflows: u64,
    pub underruns: u32,
    pub xruns: u32,
    pub retry_enabled: bool,
    #[serde(default)]
    pub reliable: bool,
}

#[derive(Default, Clone, Serialize, Deserialize, Debug)]
pub struct State {
    pub message: String,
    pub code: String,
    pub name: String,
    pub ip: String,
    pub source: String,
    pub connected: bool,
    pub listening: bool,
    pub received: u64,
    pub lost: u64,
    pub recovered: u64,
    pub buffer: u32,
    pub mode: u8,
    pub peak: u32,
    pub rtt: u32,
    pub diagnostics: Option<Diagnostics>,
}

pub struct App {
    pub trace: journal::Trace,
    pub dir: PathBuf,
    pub state: Mutex<State>,
    pub stopped: AtomicBool,
    socket: Mutex<Option<TcpStream>>,
    pub answer: AtomicU8,
    pub mode: AtomicU8,
    pub volume: AtomicU8,
    audible: AtomicBool,
}

impl App {
    pub fn new(dir: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            dir,
            trace: journal::Trace::default(),
            state: Mutex::default(),
            stopped: AtomicBool::new(false),
            socket: Mutex::new(None),
            answer: AtomicU8::new(0),
            mode: AtomicU8::new(AUTO),
            volume: AtomicU8::new(90),
            audible: AtomicBool::new(true),
        })
    }
    // AudioManager focus callbacks are independent of the UI polling rate
    // and never overwrite the volume chosen by the listener.
    #[cfg(any(target_os = "android", test))]
    fn focus_change(&self, event: i32) {
        match event {
            1 => self.audible.store(true, Release), // AUDIOFOCUS_GAIN
            -1 | -2 => self.audible.store(false, Release), // LOSS, LOSS_TRANSIENT
            // CAN_DUCK does not require a pause. Do not lift an existing
            // interruption (e.g. a call) when another notification arrives.
            _ => {}
        }
    }

    pub fn stop(&self) {
        self.stopped.store(true, Release);
        self.close_control();
    }

    fn close_control(&self) {
        if let Some(tcp) = self.socket.lock().unwrap().take() {
            let _ = tcp.shutdown(std::net::Shutdown::Both);
        }
    }
    pub fn running(&self) -> bool {
        !self.stopped.load(Acquire)
    }
    pub fn set(&self, f: impl FnOnce(&mut State)) {
        f(&mut self.state.lock().unwrap())
    }
    pub fn status(&self) -> State {
        self.state.lock().unwrap().clone()
    }
}

pub fn addresses() -> Vec<if_addrs::Ifv4Addr> {
    if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|i| match i.addr {
            if_addrs::IfAddr::V4(a) if !a.ip.is_loopback() => Some(a),
            _ => None,
        })
        .collect()
}
fn local(ip: Ipv4Addr) -> bool {
    (cfg!(test) && ip.is_loopback())
        || (!ip.is_broadcast()
            && !ip.is_multicast()
            && !ip.is_unspecified()
            && addresses().iter().any(|a| {
                !a.netmask.is_unspecified()
                    && ((u32::from(a.ip) ^ u32::from(ip)) & u32::from(a.netmask)) == 0
            }))
}
fn clean(name: &str) -> String {
    name.chars()
        .filter(|c| c.is_alphanumeric() || " .-_".contains(*c))
        .take(40)
        .collect()
}
fn random() -> Result<[u8; 32]> {
    let mut b = [0; 32];
    SystemRandom::new()
        .fill(&mut b)
        .map_err(|_| anyhow::anyhow!("Ошибка генератора ключей"))?;
    Ok(b)
}
fn hash(data: &[u8]) -> String {
    hex::encode(digest::digest(&digest::SHA256, data).as_ref())
}
fn settings(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, bytes)?;
    fs::rename(tmp, path)?;
    Ok(())
}
fn send(w: &mut impl Write, data: &impl Serialize) -> Result<()> {
    let mut buf = vec![0; 2];
    serde_json::to_writer(&mut buf, data)?;
    let len = buf.len() - 2;
    ensure!(len <= 1024);
    buf[..2].copy_from_slice(&(len as u16).to_be_bytes());
    w.write_all(&buf)?;
    w.flush()?;
    Ok(())
}
fn receive<T: serde::de::DeserializeOwned>(r: &mut impl Read) -> Result<T> {
    let mut len = [0; 2];
    r.read_exact(&mut len)?;
    let size = u16::from_be_bytes(len) as usize;
    ensure!(size <= 1024);
    let mut buf = vec![0; size];
    r.read_exact(&mut buf)?;
    Ok(serde_json::from_slice(&buf)?)
}

#[derive(Serialize, Deserialize)]
struct Join {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    log: Option<journal::Hello>,
    phone: String,
    token: String,
    port: u16,
    #[serde(default)]
    xor_pairs: bool,
    #[serde(default)]
    retry_v1: bool,
    #[serde(default)]
    live_v1: bool,
    #[serde(default)]
    push_v1: bool,
    #[serde(default)]
    fec_4_2: bool,
    #[serde(default)]
    sliding_v1: bool,
}
#[derive(Serialize, Deserialize)]
enum Reply {
    Compare,
    Denied,
    Ready,
    ReadyRetry,
    ReadyLive,
    ReadyPush,
    ReadyFec,
    ReadySliding,
    Flow {
        next: u64,
        count: u8,
        ack: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pc: Option<journal::Pc>,
    },
    Live {
        next: u64,
        count: u8,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pc: Option<journal::Pc>,
    },
    Pong,
}
#[derive(Serialize, Deserialize)]
struct Stats {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    phone: Option<journal::Phone>,
    mode: u8,
    received: u64,
    lost: u64,
    #[serde(default)]
    recovered: u64,
    buffer: u32,
    rtt: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    diagnostics: Option<Diagnostics>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    retry: Vec<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    live_from: Option<u64>,
    // Optional on the wire. Earlier PCs answer the probe immediately.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    wait_from: Option<u64>,
}

// Independent TLS 1.3 exporter bytes bind the displayed code and the UDP key
// to this handshake. Neither value is sent as part of the application protocol.
// ring provides a small portable TLS 1.3 backend on Windows and Android.
// This build uses classical key exchange, without a post-quantum group.
#[allow(deprecated)]
fn tls_provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}
const LABEL: &[u8] = b"EXPORTER-AudioSwap-v1";
struct Session {
    code: String,
    cipher: aead::LessSafeKey,
}
impl Session {
    fn new(secret: [u8; 36]) -> Self {
        let n = u32::from_be_bytes(secret[32..].try_into().unwrap()) % 1_000_000;
        let key = aead::UnboundKey::new(&aead::AES_256_GCM, &secret[..32]).unwrap();
        Self {
            code: format!("{:06}", n),
            cipher: aead::LessSafeKey::new(key),
        }
    }
    fn nonce(seq: u64) -> aead::Nonce {
        let mut bytes = [0; 12];
        bytes[4..].copy_from_slice(&seq.to_be_bytes());
        aead::Nonce::assume_unique_for_key(bytes)
    }
    #[cfg(not(target_os = "android"))]
    fn seal(&self, seq: u64, pcm: &[u8; PCM]) -> [u8; PACKET] {
        let mut buf = [0; PACKET];
        buf[..8].copy_from_slice(&seq.to_be_bytes());
        buf[8..8 + PCM].copy_from_slice(pcm);
        let tag = self
            .cipher
            .seal_in_place_separate_tag(Self::nonce(seq), aead::Aad::empty(), &mut buf[8..8 + PCM])
            .unwrap();
        buf[8 + PCM..].copy_from_slice(tag.as_ref());
        buf
    }
    fn open<'a>(&self, packet: &'a mut [u8]) -> Option<(u64, &'a [u8])> {
        if packet.len() != PACKET {
            return None;
        }
        let seq = u64::from_be_bytes(packet[..8].try_into().ok()?);
        let pcm = self
            .cipher
            .open_in_place(Self::nonce(seq), aead::Aad::empty(), &mut packet[8..])
            .ok()?;
        Some((seq, pcm))
    }
}
#[cfg(test)]
mod tests;
