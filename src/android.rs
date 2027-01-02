//! Platform boundary. Kotlin owns UI, permissions and the foreground service.
use super::*;
use audio::{Renderer, Ring};
use jni::{
    JNIEnv,
    objects::{JIntArray, JObject, JString},
    sys::{jboolean, jint, jstring},
};
use journal::{Journal, Platform};
use std::sync::OnceLock;
use std::{cell::UnsafeCell, ffi::c_void, ptr::null_mut};

type Handle = *mut c_void;
#[link(name = "aaudio")]
unsafe extern "C" {
    fn AAudio_createStreamBuilder(builder: *mut Handle) -> i32;
    fn AAudioStreamBuilder_delete(builder: Handle) -> i32;
    fn AAudioStreamBuilder_setDirection(builder: Handle, direction: i32);
    fn AAudioStreamBuilder_setFormat(builder: Handle, format: i32);
    fn AAudioStreamBuilder_setChannelCount(builder: Handle, channels: i32);
    fn AAudioStreamBuilder_setSampleRate(builder: Handle, rate: i32);
    fn AAudioStreamBuilder_setUsage(builder: Handle, usage: i32);
    fn AAudioStreamBuilder_setPerformanceMode(builder: Handle, mode: i32);
    fn AAudioStreamBuilder_setDataCallback(
        builder: Handle,
        callback: unsafe extern "C" fn(Handle, Handle, Handle, i32) -> i32,
        user: Handle,
    );
    fn AAudioStreamBuilder_setErrorCallback(
        builder: Handle,
        callback: unsafe extern "C" fn(Handle, Handle, i32),
        user: Handle,
    );
    fn AAudioStreamBuilder_openStream(builder: Handle, stream: *mut Handle) -> i32;
    fn AAudioStream_getXRunCount(stream: Handle) -> i32;
    fn AAudioStream_getDeviceId(stream: Handle) -> i32;
    fn AAudioStream_getFramesPerBurst(stream: Handle) -> i32;
    fn AAudioStream_getBufferSizeInFrames(stream: Handle) -> i32;
    fn AAudioStream_setBufferSizeInFrames(stream: Handle, frames: i32) -> i32;
    fn AAudioStream_requestStart(stream: Handle) -> i32;
    fn AAudioStream_requestStop(stream: Handle) -> i32;
    fn AAudioStream_close(stream: Handle) -> i32;
}

struct Callback {
    ring: Arc<Ring>,
    renderer: UnsafeCell<Renderer>,
}
unsafe extern "C" fn render(_: Handle, user: Handle, data: Handle, n: i32) -> i32 {
    // AAudio serializes callbacks, supplies n stereo I16 frames and never owns user.
    unsafe {
        let c = &*user.cast::<Callback>();
        (&mut *c.renderer.get()).render(
            &c.ring,
            std::slice::from_raw_parts_mut(data.cast::<i16>(), n as usize * 2),
        );
    }
    0
}
unsafe extern "C" fn disconnected(_: Handle, user: Handle, _: i32) {
    unsafe {
        (*user.cast::<Ring>()).disconnected.store(true, Release);
    }
}

struct Stream {
    handle: Handle,
    callback: Box<Callback>,
    device: i32,
    burst: i32,
    xruns: i32,
    tuner: adaptive::OutputTuner,
}
impl Stream {
    fn open(ring: Arc<Ring>) -> Result<Self> {
        let callback = Box::new(Callback {
            ring,
            renderer: UnsafeCell::new(Renderer::default()),
        });
        let mut b = null_mut();
        let mut handle = null_mut();
        // Both callback addresses remain stable until AAudioStream_close returns.
        unsafe {
            ensure!(AAudio_createStreamBuilder(&mut b) == 0);
            AAudioStreamBuilder_setDirection(b, 0); // output
            AAudioStreamBuilder_setFormat(b, 1); // PCM I16
            AAudioStreamBuilder_setChannelCount(b, 2);
            AAudioStreamBuilder_setSampleRate(b, 48000);
            AAudioStreamBuilder_setUsage(b, 1); // media
            AAudioStreamBuilder_setPerformanceMode(b, 12); // low latency
            AAudioStreamBuilder_setErrorCallback(
                b,
                disconnected,
                Arc::as_ptr(&callback.ring).cast_mut().cast(),
            );
            AAudioStreamBuilder_setDataCallback(
                b,
                render,
                (&*callback as *const Callback).cast_mut().cast(),
            );
            let rc = AAudioStreamBuilder_openStream(b, &mut handle);
            AAudioStreamBuilder_delete(b);
            ensure!(rc == 0);
            let burst = AAudioStream_getFramesPerBurst(handle);
            let mut player = Self {
                handle,
                callback,
                burst,
                device: AAudioStream_getDeviceId(handle),
                xruns: AAudioStream_getXRunCount(handle).max(0),
                tuner: adaptive::OutputTuner::new(Instant::now()),
            };
            player.update_route(Instant::now(), true);
            ensure!(AAudioStream_requestStart(handle) == 0);
            Ok(player)
        }
    }

    // Runs only on the stream owner. Never lock, query Android or
    // change the device buffer in the real-time render callback.
    fn update_route(&mut self, now: Instant, opening: bool) {
        let bluetooth = ROUTES.lock().unwrap().bluetooth(self.device);
        let old = self.callback.ring.bluetooth.swap(bluetooth, Relaxed);
        if opening || bluetooth != old {
            self.callback.ring.app.trace.route(bluetooth);
            let size = self.tuner.route(bluetooth, self.burst);
            if self.burst > 0 {
                self.resize(now, size);
            }
        }
    }

    fn resize(&mut self, now: Instant, size: i32) {
        let actual = unsafe {
            let result =
                AAudioStream_setBufferSizeInFrames(self.handle, self.burst.saturating_mul(size));
            let measured = AAudioStream_getBufferSizeInFrames(self.handle);
            if measured > 0 { measured } else { result }
        };
        self.tuner.applied(now, self.burst, size, actual);
    }
}
impl client::Output for Stream {
    fn poll(&mut self, now: Instant) {
        if self.callback.ring.stalled(now) {
            self.callback.ring.app.trace.event(Event::OutputStalled);
            self.callback.ring.disconnected.store(true, Release);
            return;
        }
        // The stream owner is the only thread allowed to resize or reopen it.
        unsafe {
            let device = AAudioStream_getDeviceId(self.handle);
            if device > 0 {
                if self.device > 0 && device != self.device {
                    self.callback.ring.app.trace.event(Event::DeviceChange);
                    self.callback.ring.disconnected.store(true, Release);
                    return;
                }
                self.device = device;
            }
            self.update_route(now, false);
            let count = AAudioStream_getXRunCount(self.handle);
            if count >= 0 {
                let delta = count.saturating_sub(self.xruns).max(0) as u32;
                self.xruns = count;
                self.callback.ring.xruns.fetch_add(delta, Relaxed);
                self.tuner
                    .observe(self.burst, AAudioStream_getBufferSizeInFrames(self.handle));
                if let Some(size) = self.tuner.sample(now, delta)
                    && self.burst > 0
                {
                    self.resize(now, size);
                }
            }
        }
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        unsafe {
            AAudioStream_requestStop(self.handle);
            AAudioStream_close(self.handle);
        }
    }
}

static ROUTES: Mutex<adaptive::Routes> = Mutex::new(adaptive::Routes {
    bluetooth_ids: Vec::new(),
    media_bluetooth: false,
});

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_tvine_audioswap_Native_routes(
    env: JNIEnv,
    _: JObject,
    ids: JIntArray,
    media_bluetooth: jboolean,
) {
    if let Ok(len) = env.get_array_length(&ids) {
        let mut bluetooth_ids = vec![0; len as usize];
        if env
            .get_int_array_region(&ids, 0, &mut bluetooth_ids)
            .is_ok()
        {
            *ROUTES.lock().unwrap() = adaptive::Routes {
                bluetooth_ids,
                media_bluetooth: media_bluetooth != 0,
            };
        }
    }
}

// The playback service can be stopped when a report is requested. Keep one
// writer across activity recreations and consecutive playback sessions.
static JOURNAL: OnceLock<Arc<Journal>> = OnceLock::new();
fn journal_at(path: &Path, api: jint) -> Arc<Journal> {
    JOURNAL
        .get_or_init(|| Journal::open(path, Platform::Android { api: api as u16 }))
        .clone()
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_tvine_audioswap_Native_report(
    mut env: JNIEnv,
    _: JObject,
    folder: JString,
    api: jint,
    action: jint,
    cache: JString,
) -> jstring {
    let mut run = || -> Result<String> {
        let path: String = env.get_string(&folder)?.into();
        let log = journal_at(Path::new(&path), api);
        match action {
            1 => log.mark()?,
            2 => {
                let folder: String = env.get_string(&cache)?.into();
                let name = Journal::filename();
                log.export(&Path::new(&folder).join(&name))?;
                return Ok(name);
            }
            3 => log.clear()?,
            _ => bail!("Unknown action"),
        }
        Ok(String::new())
    };
    match run() {
        Ok(value) => env
            .new_string(value)
            .map(|s| s.into_raw())
            .unwrap_or(null_mut()),
        Err(_) => null_mut(),
    }
}

static ACTIVE: Mutex<Option<Arc<App>>> = Mutex::new(None);
fn json(env: JNIEnv, value: impl Serialize) -> jstring {
    env.new_string(serde_json::to_string(&value).unwrap())
        .map(|s| s.into_raw())
        .unwrap_or(null_mut())
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_tvine_audioswap_Native_search(env: JNIEnv, _: JObject) -> jstring {
    json(env, client::discover().unwrap_or_default())
}
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_tvine_audioswap_Native_start(
    mut env: JNIEnv,
    _: JObject,
    dir: JString,
    info: JString,
    model: JString,
    api: jint,
) -> jboolean {
    let mut parse = || -> Result<(Arc<App>, Peer, String)> {
        let path: String = env.get_string(&dir)?.into();
        let peer: String = env.get_string(&info)?.into();
        Ok((
            App::logged(PathBuf::from(&path), journal_at(Path::new(&path), api)),
            serde_json::from_str(&peer)?,
            env.get_string(&model)?.into(),
        ))
    };
    let Ok((app, peer, phone)) = parse() else {
        return 0;
    };
    app.focus_change(-2); // muted until the service obtains media focus
    let mut slot = ACTIVE.lock().unwrap();
    if let Some(old) = slot.replace(app.clone()) {
        old.stop();
    }
    thread::spawn(move || client::run(app, peer, &phone, Stream::open));
    1
}
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_tvine_audioswap_Native_stop(_: JNIEnv, _: JObject) {
    if let Some(a) = ACTIVE.lock().unwrap().take() {
        a.stop();
    }
}
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_tvine_audioswap_Native_focus(_: JNIEnv, _: JObject, event: jint) {
    if let Some(app) = ACTIVE.lock().unwrap().as_ref() {
        app.trace.focus(event);
        app.focus_change(event);
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_tvine_audioswap_Native_status(
    env: JNIEnv,
    _: JObject,
    mode: jint,
    volume: jint,
) -> jstring {
    let slot = ACTIVE.lock().unwrap();
    if let Some(app) = &*slot {
        app.mode.store(mode.clamp(0, AUTO.into()) as u8, Relaxed);
        app.volume.store(volume.clamp(0, 100) as u8, Relaxed);
        json(env, (app.running(), app.status()))
    } else {
        json(env, (false, State::default()))
    }
}
