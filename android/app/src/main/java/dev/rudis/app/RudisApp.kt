package dev.rudis.app

import android.app.Activity
import android.app.Application
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.content.Intent
import android.net.ConnectivityManager
import android.net.Network
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.util.Log
import org.json.JSONObject
import java.io.File

/**
 * Pure JVM-testable state machine for `ConnectivityManager.NetworkCallback`.
 *
 * Rules:
 * - While inactive, all callbacks are ignored.
 * - Upon activation with an active default network (`initialHandle != null`), the immediate
 *   baseline `onAvailable(initialHandle)` emitted by Android upon registration is ignored,
 *   while a different handle or `onLost -> onAvailable` emits `NetworkChanged`.
 * - Upon activation while offline (`initialHandle == null`), baseline is already known to be
 *   offline so the very first `onAvailable` (`offline -> online`) emits `NetworkChanged`.
 */
internal class NetworkMonitorLogic {
    private var active: Boolean = false
    private var hasReceivedInitial: Boolean = false
    private var lastNetworkHandle: Long? = null

    val isActive: Boolean
        get() = active

    fun setActive(enabled: Boolean, initialHandle: Long? = null): Boolean {
        if (active == enabled) return false
        active = enabled
        if (enabled) {
            hasReceivedInitial = (initialHandle == null)
            lastNetworkHandle = initialHandle
        } else {
            hasReceivedInitial = false
            lastNetworkHandle = null
        }
        return true
    }

    /** Returns `true` when `NetworkChanged(force_reconnect = true)` should be emitted. */
    fun onAvailable(networkHandle: Long): Boolean {
        if (!active) return false
        if (!hasReceivedInitial) {
            hasReceivedInitial = true
            if (lastNetworkHandle == networkHandle) {
                return false
            }
            lastNetworkHandle = networkHandle
            return true
        }
        if (lastNetworkHandle == networkHandle) {
            return false
        }
        lastNetworkHandle = networkHandle
        return true
    }

    fun onLost(networkHandle: Long) {
        if (!active) return
        if (lastNetworkHandle == networkHandle) {
            lastNetworkHandle = null
            hasReceivedInitial = true
        }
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

    /** Returns `true` if local camera capture is currently active in a call. */
    fun isCameraActive(): Boolean = false

    /** Synchronously stops local camera capture when the Activity leaves foreground. */
    fun stopCameraForBackground() {}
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
            val handle = network.networkHandle
            if (networkLogic.onAvailable(handle)) {
                val payload = JSONObject()
                    .put("type", "network_changed")
                    .put("force_reconnect", true)
                NativeBridge.sendHostEventJson(payload)
            }
        }

        override fun onLost(network: Network) {
            networkLogic.onLost(network.networkHandle)
        }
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
            val initialHandle = cm.activeNetwork?.networkHandle
            if (!networkLogic.setActive(true, initialHandle) && networkRegistered) {
                return
            }
            if (!networkRegistered) {
                try {
                    cm.registerDefaultNetworkCallback(networkCallback, mainHandler)
                    networkRegistered = true
                } catch (e: RuntimeException) {
                    networkLogic.setActive(false)
                    Log.w(TAG, "registerDefaultNetworkCallback failed: $e")
                }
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
