//! Platform boundary. Kotlin owns UI, permissions and the foreground service.
use super::*;
use audio::{Renderer, Ring};
use jni::{
    JNIEnv,
    objects::{JObject, JString},
    sys::{jboolean, jint, jstring},
};
use std::{ffi::c_void, ptr::null_mut};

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
    fn AAudioStream_getFramesPerBurst(stream: Handle) -> i32;
    fn AAudioStream_setBufferSizeInFrames(stream: Handle, frames: i32) -> i32;
    fn AAudioStream_requestStart(stream: Handle) -> i32;
    fn AAudioStream_requestStop(stream: Handle) -> i32;
    fn AAudioStream_close(stream: Handle) -> i32;
}

struct Callback {
    ring: Arc<Ring>,
    renderer: Renderer,
}
unsafe extern "C" fn render(_: Handle, user: Handle, data: Handle, n: i32) -> i32 {
    // AAudio serializes callbacks, supplies n stereo I16 frames and never owns user.
    unsafe {
        let c = &mut *user.cast::<Callback>();
        c.renderer.render(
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
    _callback: Box<Callback>,
}
impl Stream {
    fn open(ring: Arc<Ring>) -> Result<Self> {
        let mut callback = Box::new(Callback {
            ring,
            renderer: Renderer::default(),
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
                (&mut *callback as *mut Callback).cast(),
            );
            let rc = AAudioStreamBuilder_openStream(b, &mut handle);
            AAudioStreamBuilder_delete(b);
            ensure!(rc == 0);
            let player = Self {
                handle,
                _callback: callback,
            };
            AAudioStream_setBufferSizeInFrames(handle, 2 * AAudioStream_getFramesPerBurst(handle));
            ensure!(AAudioStream_requestStart(handle) == 0);
            Ok(player)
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
) -> jboolean {
    let mut parse = || -> Result<(Arc<App>, Peer, String)> {
        let path: String = env.get_string(&dir)?.into();
        let peer: String = env.get_string(&info)?.into();
        Ok((
            App::new(PathBuf::from(path)),
            serde_json::from_str(&peer)?,
            env.get_string(&model)?.into(),
        ))
    };
    let Ok((app, peer, phone)) = parse() else {
        return 0;
    };
    app.volume.store(0, Relaxed); // muted until the service obtains media focus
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
pub extern "system" fn Java_dev_tvine_audioswap_Native_status(
    env: JNIEnv,
    _: JObject,
    mode: jint,
    volume: jint,
) -> jstring {
    let slot = ACTIVE.lock().unwrap();
    if let Some(app) = &*slot {
        app.mode.store(mode.clamp(0, 2) as u8, Relaxed);
        app.volume.store(volume.clamp(0, 100) as u8, Relaxed);
        json(env, (app.running(), app.status()))
    } else {
        json(env, (false, State::default()))
    }
}
