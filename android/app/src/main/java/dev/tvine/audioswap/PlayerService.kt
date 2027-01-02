package dev.tvine.audioswap

import android.app.*
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.media.*
import android.net.wifi.WifiManager
import android.os.*
import kotlinx.coroutines.flow.MutableStateFlow
import org.json.JSONArray
import org.json.JSONObject

internal object Native {
    init { System.loadLibrary("audioswap") }
    external fun search(): String
    external fun start(folder: String, peer: String, phone: String, api: Int): Boolean
    external fun report(folder: String, api: Int, action: Int, cache: String): String?
    external fun status(mode: Int, gain: Int): String
    external fun routes(ids: IntArray, mediaBluetooth: Boolean)
    external fun focus(event: Int)
    external fun stop()
}

internal const val AUTO = 3

internal data class Diagnostics(
    val jitter: Int, val afterRequest: Long, val overflows: Long,
    val underruns: Long, val xruns: Long, val retry: Boolean, val reliable: Boolean
)

internal data class Link(
    val active: Boolean = false, val connected: Boolean = false, val message: String = "",
    val name: String = "", val ip: String = "", val code: String = "",
    val peak: Int = 0, val buffer: Int = 0, val rtt: Int = 0,
    val received: Long = 0, val lost: Long = 0, val recovered: Long = 0,
    val diagnostics: Diagnostics? = null
)

internal object Controls {
    val state = MutableStateFlow(Link())
    var volume = 90
    var mode = AUTO

    fun connect(context: Context, peer: JSONObject) {
        state.value = Link(active = true, message = "Подключение…", name = peer.optString("name"), ip = peer.getString("ip"))
        context.startForegroundService(Intent(context, PlayerService::class.java).putExtra("peer", peer.toString()))
    }
}

class PlayerService : Service() {
    private val handler = Handler(Looper.getMainLooper())
    private val audio by lazy { getSystemService(AudioManager::class.java) }
    private var cpu: PowerManager.WakeLock? = null
    private var wifi: WifiManager.WifiLock? = null
    private var focus: AudioFocusRequest? = null
    private var previous = ""
    private var renewAt = 0L

    private val media = AudioAttributes.Builder()
        .setUsage(AudioAttributes.USAGE_MEDIA)
        .setContentType(AudioAttributes.CONTENT_TYPE_MUSIC).build()

    private fun AudioDeviceInfo.isBluetoothOutput(): Boolean = when (type) {
        AudioDeviceInfo.TYPE_BLUETOOTH_A2DP, AudioDeviceInfo.TYPE_BLUETOOTH_SCO,
        AudioDeviceInfo.TYPE_HEARING_AID, AudioDeviceInfo.TYPE_BLE_HEADSET,
        AudioDeviceInfo.TYPE_BLE_SPEAKER, AudioDeviceInfo.TYPE_BLE_BROADCAST -> true
        else -> false
    }

    private fun refreshOutputs() {
        // Match AAudio's real route by ID. The media routing hint is used
        // only if the driver reports an unspecified device during startup.
        val ids = audio.getDevices(AudioManager.GET_DEVICES_OUTPUTS)
            .filter { it.isBluetoothOutput() }.map { it.id }.toIntArray()
        val mediaBluetooth = if (Build.VERSION.SDK_INT >= 33) runCatching {
            audio.getAudioDevicesForAttributes(media).any { it.isBluetoothOutput() }
        }.getOrDefault(false) else false
        Native.routes(ids, mediaBluetooth)
    }

    private val devices = object : AudioDeviceCallback() {
        override fun onAudioDevicesAdded(added: Array<out AudioDeviceInfo>) = refreshOutputs()
        override fun onAudioDevicesRemoved(removed: Array<out AudioDeviceInfo>) = refreshOutputs()
    }

    private fun keepAwake() {
        val now = SystemClock.elapsedRealtime()
        if (now >= renewAt) {
            cpu?.acquire(10 * 60_000L)
            renewAt = now + 8 * 60_000L
        }
    }
    private fun acquireFocus(): Boolean {
        lateinit var request: AudioFocusRequest
        request = AudioFocusRequest.Builder(AudioManager.AUDIOFOCUS_GAIN)
            .setAudioAttributes(media)
            // Request callbacks instead of Android's automatic volume duck.
            // The live stream can mix with a notification but must yield to calls.
            .setWillPauseWhenDucked(true)
            .setOnAudioFocusChangeListener({ change ->
                if (focus === request) {
                    Native.focus(change)
                    if (change == AudioManager.AUDIOFOCUS_LOSS) stopSelf()
                }
            }, handler).build()
        if (audio.requestAudioFocus(request) != AudioManager.AUDIOFOCUS_REQUEST_GRANTED) return false
        focus = request
        Native.focus(AudioManager.AUDIOFOCUS_GAIN)
        return true
    }

    private fun releaseFocus() {
        val current = focus ?: return
        focus = null
        Native.focus(AudioManager.AUDIOFOCUS_LOSS_TRANSIENT)
        audio.abandonAudioFocusRequest(current)
    }

    override fun onBind(intent: Intent?) = null
    override fun onCreate() {
        super.onCreate()
        audio.registerAudioDeviceCallback(devices, handler)
        getSystemService(NotificationManager::class.java).createNotificationChannel(
            NotificationChannel("play", "Передача звука", NotificationManager.IMPORTANCE_LOW)
        )
    }

    private fun notification(text: String): Notification {
        val open = PendingIntent.getActivity(this, 1, Intent(this, MainActivity::class.java)
            .addFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP), PendingIntent.FLAG_IMMUTABLE)
        val stop = PendingIntent.getService(this, 2, Intent(this, PlayerService::class.java)
            .setAction("disconnect"), PendingIntent.FLAG_IMMUTABLE)
        return Notification.Builder(this, "play")
            .setSmallIcon(R.drawable.wave).setContentTitle("AudioSwap").setContentText(text)
            .setContentIntent(open).setOnlyAlertOnce(true).setOngoing(true)
            .addAction(Notification.Action.Builder(null, "Отключить", stop).build()).build()
    }

    @Suppress("DEPRECATION")
    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        val peer = intent?.getStringExtra("peer")
        if (peer == null) {
            stopSelf()
            return START_NOT_STICKY
        }
        startForeground(17, notification("Подключение…"), ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PLAYBACK)
        handler.removeCallbacks(poll)
        if (cpu == null) cpu = getSystemService(PowerManager::class.java)
            .newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "AudioSwap:Playback")
            .apply { setReferenceCounted(false) }
        keepAwake()
        if (wifi == null) wifi = applicationContext.getSystemService(WifiManager::class.java)
            .createWifiLock(WifiManager.WIFI_MODE_FULL_HIGH_PERF, "AudioSwap:WiFi")
            .apply { setReferenceCounted(false); acquire() }
        releaseFocus()
        refreshOutputs()
        if (Native.start(noBackupFilesDir.absolutePath, peer, Build.MODEL, Build.VERSION.SDK_INT)) handler.post(poll)
        else stopSelf()
        return START_NOT_STICKY
    }

    private val poll = object : Runnable {
        override fun run() {
            keepAwake()
            val result = JSONArray(Native.status(Controls.mode, Controls.volume))
            val v = result.getJSONObject(1)
            val state = Link(result.getBoolean(0), v.getBoolean("connected"), v.getString("message"),
                v.getString("name"), v.getString("ip"), v.getString("code"), v.getInt("peak"),
                v.getInt("buffer"), v.getInt("rtt"), v.getLong("received"), v.getLong("lost"),
                v.getLong("recovered"), v.optJSONObject("diagnostics")?.let { d ->
                    Diagnostics(d.getInt("jitter"), d.getLong("after_request"), d.getLong("overflows"),
                        d.getLong("underruns"), d.getLong("xruns"), d.getBoolean("retry_enabled"),
                        d.optBoolean("reliable"))
                })
            Controls.state.value = state
            if (!state.active) { stopSelf(); return }
            if (!state.connected) releaseFocus()
            if (state.connected && focus == null && !acquireFocus()) {
                Controls.state.value = Link(message = "Другое приложение заняло аудиовыход")
                stopSelf()
                return
            }
            val text = state.message + "  ·  " + state.name.ifBlank { state.ip }
            if (text != previous) {
                getSystemService(NotificationManager::class.java).notify(17, notification(text))
                previous = text
            }
            handler.postDelayed(this, if (visible) 75 else 350)
        }
    }

    override fun onDestroy() {
        audio.unregisterAudioDeviceCallback(devices)
        handler.removeCallbacksAndMessages(null)
        releaseFocus()
        Native.stop()
        wifi?.let { if (it.isHeld) it.release() }
        cpu?.let { if (it.isHeld) it.release() }
        if (Controls.state.value.active) Controls.state.value = Link()
        stopForeground(STOP_FOREGROUND_REMOVE)
        super.onDestroy()
    }
    companion object { var visible = false }
}
