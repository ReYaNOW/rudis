package dev.rudis.app

import android.app.Activity
import android.app.Application
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.content.Intent
import android.net.ConnectivityManager
import android.net.Network
import android.net.NetworkCapabilities
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.util.Log
import org.json.JSONObject
import java.io.File

internal data class NetworkChangeEvent(
    val forceReconnect: Boolean,
    val transport: String,
)

/**
 * Pure JVM-testable state machine for `ConnectivityManager.NetworkCallback`.
 *
 * Rules:
 * - While inactive, all callbacks are ignored.
 * - Upon activation with an active default network (`initialHandle != null`), the immediate
 *   baseline `onAvailable(initialHandle)` / `onCapabilitiesChanged(initialHandle, initialTransport)`
 *   emitted by Android upon registration is ignored, while a different handle or `onLost -> onAvailable`
 *   emits `NetworkChanged(force_reconnect = true, transport)`.
 * - `onCapabilitiesChanged` deduplicates `(networkHandle, transport)`: repeated RSSI/link-speed
 *   updates with the same handle and transport are ignored, while a transport change on the same
 *   handle emits `NetworkChanged(force_reconnect = false, transport)`.
 * - Upon activation while offline (`initialHandle == null`), baseline is already known to be
 *   offline so the very first `onAvailable`/`onCapabilitiesChanged` (`offline -> online`) emits
 *   `NetworkChanged(force_reconnect = true, transport)`.
 */
internal class NetworkMonitorLogic {
    companion object {
        const val TRANSPORT_UNKNOWN = "unknown"
        const val TRANSPORT_WIFI_OR_ETHERNET = "wifi_or_ethernet"
        const val TRANSPORT_CELLULAR = "cellular"
        const val TRANSPORT_OFFLINE = "offline"

        fun normalizeTransport(raw: String?): String = when (raw?.trim()?.lowercase()) {
            TRANSPORT_WIFI_OR_ETHERNET -> TRANSPORT_WIFI_OR_ETHERNET
            TRANSPORT_CELLULAR -> TRANSPORT_CELLULAR
            TRANSPORT_OFFLINE -> TRANSPORT_OFFLINE
            else -> TRANSPORT_UNKNOWN
        }
    }

    private var active: Boolean = false
    private var hasReceivedInitial: Boolean = false
    private var lastNetworkHandle: Long? = null
    private var lastTransport: String = TRANSPORT_UNKNOWN

    val isActive: Boolean
        get() = active

    val currentTransport: String
        get() = lastTransport

    fun setActive(
        enabled: Boolean,
        initialHandle: Long? = null,
        initialTransport: String = if (initialHandle == null) TRANSPORT_OFFLINE else TRANSPORT_UNKNOWN,
    ): Boolean {
        if (active == enabled) return false
        active = enabled
        if (enabled) {
            hasReceivedInitial = (initialHandle == null)
            lastNetworkHandle = initialHandle
            lastTransport = normalizeTransport(initialTransport)
        } else {
            hasReceivedInitial = false
            lastNetworkHandle = null
            lastTransport = TRANSPORT_UNKNOWN
        }
        return true
    }

    /** Returns `true` when `NetworkChanged(force_reconnect = true)` should be emitted. */
    fun onAvailable(networkHandle: Long): Boolean =
        onAvailableEvent(networkHandle, TRANSPORT_UNKNOWN)?.forceReconnect == true

    /**
     * Handles `NetworkCallback.onAvailable` with optional classified transport.
     * Returns a [NetworkChangeEvent] when Rust should be notified, or `null` if deduplicated.
     */
    fun onAvailableEvent(
        networkHandle: Long,
        transport: String = TRANSPORT_UNKNOWN,
    ): NetworkChangeEvent? {
        if (!active) return null
        val normTransport = normalizeTransport(transport)
        if (!hasReceivedInitial) {
            hasReceivedInitial = true
            if (lastNetworkHandle == networkHandle) {
                if (normTransport != TRANSPORT_UNKNOWN && normTransport != lastTransport) {
                    lastTransport = normTransport
                    return NetworkChangeEvent(forceReconnect = false, transport = normTransport)
                }
                return null
            }
            lastNetworkHandle = networkHandle
            lastTransport = normTransport
            return NetworkChangeEvent(forceReconnect = true, transport = normTransport)
        }
        if (lastNetworkHandle == networkHandle) {
            if (normTransport != TRANSPORT_UNKNOWN && normTransport != lastTransport) {
                lastTransport = normTransport
                return NetworkChangeEvent(forceReconnect = false, transport = normTransport)
            }
            return null
        }
        lastNetworkHandle = networkHandle
        lastTransport = normTransport
        return NetworkChangeEvent(forceReconnect = true, transport = normTransport)
    }

    /**
     * Handles `NetworkCallback.onCapabilitiesChanged` with deduplication on `(networkHandle, transport)`.
     * - Same handle + same transport -> `null` (ignore frequent RSSI updates).
     * - Same handle + different transport -> `NetworkChangeEvent(forceReconnect = false, transport)`.
     * - Handle changed or recovering from offline (`lastNetworkHandle == null`) ->
     *   `NetworkChangeEvent(forceReconnect = true, transport)`.
     */
    fun onCapabilitiesChanged(networkHandle: Long, transport: String): NetworkChangeEvent? {
        if (!active) return null
        val normTransport = normalizeTransport(transport)
        if (!hasReceivedInitial) {
            hasReceivedInitial = true
            if (lastNetworkHandle == networkHandle) {
                if (lastTransport == normTransport) {
                    return null
                }
                lastTransport = normTransport
                return NetworkChangeEvent(forceReconnect = false, transport = normTransport)
            }
            lastNetworkHandle = networkHandle
            lastTransport = normTransport
            return NetworkChangeEvent(forceReconnect = true, transport = normTransport)
        }
        if (lastNetworkHandle == null || lastNetworkHandle != networkHandle) {
            lastNetworkHandle = networkHandle
            lastTransport = normTransport
            return NetworkChangeEvent(forceReconnect = true, transport = normTransport)
        }
        if (lastTransport == normTransport) {
            return null
        }
        lastTransport = normTransport
        return NetworkChangeEvent(forceReconnect = false, transport = normTransport)
    }

    fun onLost(networkHandle: Long) {
        onLostEvent(networkHandle)
    }

    fun onLostEvent(networkHandle: Long): NetworkChangeEvent? {
        if (!active) return null
        if (lastNetworkHandle == networkHandle) {
            lastNetworkHandle = null
            hasReceivedInitial = true
            val changed = lastTransport != TRANSPORT_OFFLINE
            lastTransport = TRANSPORT_OFFLINE
            return if (changed) {
                NetworkChangeEvent(forceReconnect = false, transport = TRANSPORT_OFFLINE)
            } else {
                null
            }
        }
        return null
    }
}

internal fun classifyNetworkCapabilities(caps: NetworkCapabilities?): String {
    if (caps == null) return NetworkMonitorLogic.TRANSPORT_UNKNOWN
    return when {
        caps.hasTransport(NetworkCapabilities.TRANSPORT_WIFI) ||
            caps.hasTransport(NetworkCapabilities.TRANSPORT_ETHERNET) ->
            NetworkMonitorLogic.TRANSPORT_WIFI_OR_ETHERNET
        caps.hasTransport(NetworkCapabilities.TRANSPORT_CELLULAR) ->
            NetworkMonitorLogic.TRANSPORT_CELLULAR
        else -> NetworkMonitorLogic.TRANSPORT_UNKNOWN
    }
}

/** Delegate for `NotificationBridge` (implemented in Task 15: `AndroidNotificationSink`). */
interface NotificationDelegate {
    fun notifyMessage(context: Context, chatId: String, title: String, body: String) {}
    fun startRingtone(context: Context, callId: String, callerName: String) {}
    fun stopRingtone(context: Context) {}
    fun playMessageSound(context: Context) {}
    fun setUnreadBadge(context: Context, count: Int) {}
    fun playMuteSound(context: Context) {}
    fun playUnmuteSound(context: Context) {}
    fun playDeafenSound(context: Context) {}
    fun playUndeafenSound(context: Context) {}
    fun playCallJoinSound(context: Context) {}
    fun playCallLeaveSound(context: Context) {}
}

/** Delegate for `CallMediaBridge` (implemented in Task 16: `LiveKitBridge` + `AudioOutputObserver`). */
interface CallMediaDelegate {
    fun joinRoom(context: Context, commandJson: String) {}
    fun refreshToken(context: Context, callSessionId: Long, url: String, token: String, state: String) {}
    fun leaveRoom(context: Context, callSessionId: Long) {}
    fun setMicMuted(context: Context, callSessionId: Long, muted: Boolean) {}
    fun setCameraEnabled(context: Context, callSessionId: Long, enabled: Boolean, deviceId: String) {}
    fun switchCamera(context: Context, callSessionId: Long, deviceId: String) {}
    fun setAudioOutput(context: Context, deviceId: String?) {}
    fun setPlayoutVolumes(context: Context, callSessionId: Long, volumesJson: String) {}
    fun listAudioOutputsJson(context: Context): String = "[]"
    fun setNetworkProfile(
        context: Context,
        callSessionId: Long,
        mode: String,
        transport: String,
        probePending: Boolean,
    ) {}
    fun setRemoteTrackSubscription(
        context: Context,
        callSessionId: Long,
        userId: String,
        trackSid: String,
        subscribed: Boolean,
        quality: String?,
        disableFec: Boolean,
    ) {}
    fun publishData(
        context: Context,
        callSessionId: Long,
        topic: String,
        payload: ByteArray,
        reliable: Boolean,
        destinationIdentitiesJson: String,
    ) {}
}

/** Delegate for `HostShellBridge.clearUploadCache` (extended in Task 15: `PickersBridge`). */
interface HostShellDelegate {
    fun clearUploadCache(context: Context) {
        val dir = File(context.cacheDir, "uploads")
        if (dir.exists()) {
            dir.deleteRecursively()
        }
    }
}

/** Delegate for system photo/file/avatar pickers (implemented in Task 15: `PickersBridge`). */
interface PickersDelegate {
    fun openPhotoPicker(
        activity: Activity,
        chatId: String = "",
        maxAttachmentBytes: Long = PickersBridge.DEFAULT_MAX_ATTACHMENT_BYTES,
    ) {}
    fun openFilePicker(
        activity: Activity,
        chatId: String = "",
        maxAttachmentBytes: Long = PickersBridge.DEFAULT_MAX_ATTACHMENT_BYTES,
    ) {}
    fun openAvatarPicker(
        activity: Activity,
        maxAttachmentBytes: Long = PickersBridge.DEFAULT_MAX_AVATAR_BYTES,
    ) {}
    fun onActivityResult(activity: Activity, requestCode: Int, resultCode: Int, data: Intent?): Boolean = false
    fun saveInstanceState(outState: Bundle) {}
    fun restoreInstanceState(savedInstanceState: Bundle?) {}
    fun flushPendingPickedEvents(activity: MainActivity) {}
}

/** Delegate for saving downloads, opening files, and clipboard operations (extended in Task 15: `MediaBridge`). */
interface MediaDelegate {
    fun saveToDownloads(context: Context, localPath: String, filename: String, mime: String) {}
    fun openFile(context: Context, path: String, mime: String) {}
    fun copyToClipboard(context: Context, text: String) {
        if (text.isEmpty()) return
        val clipboard = context.getSystemService(ClipboardManager::class.java) ?: return
        clipboard.setPrimaryClip(ClipData.newPlainText("Rudis", text))
    }
}

/**
 * Delegate for `CallForegroundService` and camera FGS type transitions
 * (implemented in Task 16: `CallForegroundService` + `LiveKitBridge`).
 */
interface CallServiceController {
    /**
     * Starts call FGS before joining a call. May throw `SecurityException` or
     * `ForegroundServiceStartNotAllowedException` (API 31+).
     */
    fun startForCall(activity: Activity, chatId: String, withVideo: Boolean, acceptCallId: String?) {}

    /**
     * Upgrades running call FGS to `MICROPHONE | CAMERA`. May throw `SecurityException`
     * or `ForegroundServiceStartNotAllowedException` (API 31+).
     */
    fun upgradeToCamera(activity: Activity) {}

    /** Downgrades running call FGS back to `MICROPHONE`. */
    fun downgradeToMicrophone(context: Context) {}

    /** Returns `true` if local camera capture is currently active or deferred for start in a call. */
    fun isCameraActive(): Boolean = false

    /** Tracks whether the Activity is in foreground so deferred camera never starts in background. */
    fun onAppForegroundChanged(foreground: Boolean) {}

    /** Synchronously stops local camera capture when the Activity leaves foreground. */
    fun stopCameraForBackground() {}

    /**
     * Stops local camera capture and notifies Rust (`camera_failed` host event) when
     * `CallForegroundService` fails to promote `FOREGROUND_SERVICE_TYPE_CAMERA`.
     */
    fun onCameraFgsPromotionFailed() {}
}

/**
 * Process-lifetime `Application` host for Rudis.
 *
 * Loads `librudis_android.so`, initializes `RudisCoreHost`, and owns
 * `ConnectivityManager.NetworkCallback`. Never holds any reference to an `Activity`.
 * EGL prewarm is started lazily from `MainActivity` so background service processes
 * never initialize EGL.
 */
class RudisApp : Application() {

    companion object {
        private const val TAG = "RudisApp"

        @Volatile
        private var instance: RudisApp? = null

        @Volatile
        var hostInitialized: Boolean = false
            private set

        @Volatile
        var notificationDelegate: NotificationDelegate = object : NotificationDelegate {}

        @Volatile
        var callMediaDelegate: CallMediaDelegate = object : CallMediaDelegate {}

        @Volatile
        var hostShellDelegate: HostShellDelegate = object : HostShellDelegate {}

        @Volatile
        var pickersDelegate: PickersDelegate = object : PickersDelegate {}

        @Volatile
        var mediaDelegate: MediaDelegate = object : MediaDelegate {}

        @Volatile
        var callServiceController: CallServiceController = object : CallServiceController {}

        internal fun setNetworkCallbackActive(context: Context, active: Boolean) {
            val app = instance ?: (context.applicationContext as? RudisApp) ?: return
            app.updateNetworkCallback(active)
        }
    }

    private val mainHandler = Handler(Looper.getMainLooper())
    private val networkLogic = NetworkMonitorLogic()
    private var networkRegistered = false
    private lateinit var audioOutputObserver: AudioOutputObserver
    private lateinit var liveKitBridge: LiveKitBridge

    private val networkCallback = object : ConnectivityManager.NetworkCallback() {
        override fun onAvailable(network: Network) {
            val cm = getSystemService(ConnectivityManager::class.java)
            val transport = classifyNetworkCapabilities(
                try {
                    cm?.getNetworkCapabilities(network)
                } catch (_: RuntimeException) {
                    null
                },
            )
            networkLogic.onAvailableEvent(network.networkHandle, transport)?.let { event ->
                emitNetworkChanged(event)
            }
        }

        override fun onCapabilitiesChanged(
            network: Network,
            networkCapabilities: NetworkCapabilities,
        ) {
            val transport = classifyNetworkCapabilities(networkCapabilities)
            networkLogic.onCapabilitiesChanged(network.networkHandle, transport)?.let { event ->
                emitNetworkChanged(event)
            }
        }

        override fun onLost(network: Network) {
            networkLogic.onLostEvent(network.networkHandle)?.let { event ->
                emitNetworkChanged(event)
            }
        }
    }

    private fun emitNetworkChanged(event: NetworkChangeEvent) {
        val payload = JSONObject()
            .put("type", "network_changed")
            .put("force_reconnect", event.forceReconnect)
            .put("transport", event.transport)
        NativeBridge.sendHostEventJson(payload)
    }

    override fun onCreate() {
        super.onCreate()
        instance = this
        val pickers = PickersBridge()
        pickersDelegate = pickers
        hostShellDelegate = pickers
        mediaDelegate = MediaBridge()
        notificationDelegate = AndroidNotificationSink()
        audioOutputObserver = AudioOutputObserver(applicationContext)
        audioOutputObserver.startObserving()
        liveKitBridge = LiveKitBridge(applicationContext, audioOutputObserver)
        callMediaDelegate = liveKitBridge
        callServiceController = liveKitBridge
        initNativeHost()
    }

    private fun initNativeHost() {
        if (hostInitialized) return
        try {
            System.loadLibrary("rudis_android")
            val osVersion = "Android ${Build.VERSION.RELEASE} (API ${Build.VERSION.SDK_INT})"
            val fontPaths = SystemFontsBridge.listPaths()
            hostInitialized = NativeBridge.nativeInitHost(
                this,
                filesDir.absolutePath,
                cacheDir.absolutePath,
                osVersion,
                fontPaths,
            )
        } catch (t: Throwable) {
            Log.e(TAG, "Failed to initialize native host: $t", t)
        }
    }

    private fun updateNetworkCallback(active: Boolean) {
        if (Looper.myLooper() == Looper.getMainLooper()) {
            applyNetworkCallbackOnMain(active)
        } else {
            mainHandler.post { applyNetworkCallbackOnMain(active) }
        }
    }

    private fun applyNetworkCallbackOnMain(active: Boolean) {
        val cm = getSystemService(ConnectivityManager::class.java) ?: return
        if (active) {
            val activeNetwork = cm.activeNetwork
            val initialHandle = activeNetwork?.networkHandle
            val initialTransport = if (activeNetwork == null) {
                NetworkMonitorLogic.TRANSPORT_OFFLINE
            } else {
                classifyNetworkCapabilities(
                    try {
                        cm.getNetworkCapabilities(activeNetwork)
                    } catch (_: RuntimeException) {
                        null
                    },
                )
            }
            val newlyActivated = networkLogic.setActive(true, initialHandle, initialTransport)
            if (!newlyActivated && networkRegistered) {
                return
            }
            if (!networkRegistered) {
                try {
                    cm.registerDefaultNetworkCallback(networkCallback, mainHandler)
                    networkRegistered = true
                } catch (e: RuntimeException) {
                    networkLogic.setActive(false)
                    Log.w(TAG, "registerDefaultNetworkCallback failed: $e")
                    return
                }
            }
            if (newlyActivated && initialTransport != NetworkMonitorLogic.TRANSPORT_UNKNOWN) {
                emitNetworkChanged(
                    NetworkChangeEvent(
                        forceReconnect = false,
                        transport = initialTransport,
                    ),
                )
            }
        } else {
            networkLogic.setActive(false)
            if (networkRegistered) {
                networkRegistered = false
                try {
                    cm.unregisterNetworkCallback(networkCallback)
                } catch (e: RuntimeException) {
                    Log.w(TAG, "unregisterNetworkCallback failed: $e")
                }
            }
        }
    }
}

/**
 * Rust -> Kotlin JNI callback bridge for notifications and sounds.
 * All method signatures match `crates/rudis-android/src/jni_entry.rs` and `proguard-rules.pro`.
 */
object NotificationBridge {
    @JvmStatic
    fun notifyMessage(context: Context, chatId: String, title: String, body: String) {
        RudisApp.notificationDelegate.notifyMessage(context, chatId, title, body)
    }

    @JvmStatic
    fun startRingtone(context: Context, callId: String, callerName: String) {
        RudisApp.notificationDelegate.startRingtone(context, callId, callerName)
    }

    @JvmStatic
    fun stopRingtone(context: Context) {
        RudisApp.notificationDelegate.stopRingtone(context)
    }

    @JvmStatic
    fun playMessageSound(context: Context) {
        RudisApp.notificationDelegate.playMessageSound(context)
    }

    @JvmStatic
    fun setUnreadBadge(context: Context, count: Int) {
        RudisApp.notificationDelegate.setUnreadBadge(context, count)
    }

    @JvmStatic
    fun playMuteSound(context: Context) {
        RudisApp.notificationDelegate.playMuteSound(context)
    }

    @JvmStatic
    fun playUnmuteSound(context: Context) {
        RudisApp.notificationDelegate.playUnmuteSound(context)
    }

    @JvmStatic
    fun playDeafenSound(context: Context) {
        RudisApp.notificationDelegate.playDeafenSound(context)
    }

    @JvmStatic
    fun playUndeafenSound(context: Context) {
        RudisApp.notificationDelegate.playUndeafenSound(context)
    }

    @JvmStatic
    fun playCallJoinSound(context: Context) {
        RudisApp.notificationDelegate.playCallJoinSound(context)
    }

    @JvmStatic
    fun playCallLeaveSound(context: Context) {
        RudisApp.notificationDelegate.playCallLeaveSound(context)
    }
}

/**
 * Rust -> Kotlin JNI callback bridge for LiveKit call media control.
 * All method signatures match `crates/rudis-android/src/jni_entry.rs` and `proguard-rules.pro`.
 */
object CallMediaBridge {
    @JvmStatic
    fun joinRoom(context: Context, commandJson: String) {
        RudisApp.callMediaDelegate.joinRoom(context, commandJson)
    }

    @JvmStatic
    fun refreshToken(
        context: Context,
        callSessionId: Long,
        url: String,
        token: String,
        state: String,
    ) {
        RudisApp.callMediaDelegate.refreshToken(context, callSessionId, url, token, state)
    }

    @JvmStatic
    fun leaveRoom(context: Context, callSessionId: Long) {
        RudisApp.callMediaDelegate.leaveRoom(context, callSessionId)
    }

    @JvmStatic
    fun setMicMuted(context: Context, callSessionId: Long, muted: Boolean) {
        RudisApp.callMediaDelegate.setMicMuted(context, callSessionId, muted)
    }

    @JvmStatic
    fun setCameraEnabled(
        context: Context,
        callSessionId: Long,
        enabled: Boolean,
        deviceId: String,
    ) {
        RudisApp.callMediaDelegate.setCameraEnabled(context, callSessionId, enabled, deviceId)
    }

    @JvmStatic
    fun switchCamera(context: Context, callSessionId: Long, deviceId: String) {
        RudisApp.callMediaDelegate.switchCamera(context, callSessionId, deviceId)
    }

    @JvmStatic
    fun setAudioOutput(context: Context, deviceId: String?) {
        RudisApp.callMediaDelegate.setAudioOutput(context, deviceId)
    }

    @JvmStatic
    fun setPlayoutVolumes(context: Context, callSessionId: Long, volumesJson: String) {
        RudisApp.callMediaDelegate.setPlayoutVolumes(context, callSessionId, volumesJson)
    }

    @JvmStatic
    fun listAudioOutputsJson(context: Context): String =
        RudisApp.callMediaDelegate.listAudioOutputsJson(context)

    @JvmStatic
    fun setNetworkProfile(
        context: Context,
        callSessionId: Long,
        mode: String,
        transport: String,
        probePending: Boolean,
    ) {
        RudisApp.callMediaDelegate.setNetworkProfile(
            context,
            callSessionId,
            mode,
            transport,
            probePending,
        )
    }

    @JvmStatic
    fun setRemoteTrackSubscription(
        context: Context,
        callSessionId: Long,
        userId: String,
        trackSid: String,
        subscribed: Boolean,
        quality: String?,
        disableFec: Boolean,
    ) {
        RudisApp.callMediaDelegate.setRemoteTrackSubscription(
            context,
            callSessionId,
            userId,
            trackSid,
            subscribed,
            quality,
            disableFec,
        )
    }

    @JvmStatic
    fun publishData(
        context: Context,
        callSessionId: Long,
        topic: String,
        payload: ByteArray,
        reliable: Boolean,
        destinationIdentitiesJson: String,
    ) {
        RudisApp.callMediaDelegate.publishData(
            context,
            callSessionId,
            topic,
            payload,
            reliable,
            destinationIdentitiesJson,
        )
    }
}

/**
 * Rust -> Kotlin JNI callback bridge for `Application`-scope host shell control.
 * All method signatures match `crates/rudis-android/src/jni_entry.rs` and `proguard-rules.pro`.
 */
object HostShellBridge {
    @JvmStatic
    fun setNetworkCallbackActive(context: Context, active: Boolean) {
        RudisApp.setNetworkCallbackActive(context, active)
    }

    @JvmStatic
    fun clearUploadCache(context: Context) {
        RudisApp.hostShellDelegate.clearUploadCache(context)
    }
}
