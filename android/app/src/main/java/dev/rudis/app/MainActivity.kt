package dev.rudis.app

import android.Manifest
import android.annotation.SuppressLint
import android.app.Activity
import android.app.ForegroundServiceStartNotAllowedException
import android.content.ComponentCallbacks2
import android.content.Intent
import android.content.pm.ActivityInfo
import android.content.pm.PackageManager
import android.content.res.Configuration
import android.graphics.Color
import android.graphics.PixelFormat
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.util.Log
import android.view.Choreographer
import android.view.MotionEvent
import android.view.SurfaceHolder
import android.view.SurfaceView
import android.view.View
import android.view.ViewGroup
import android.view.WindowInsets
import android.view.WindowInsetsAnimation
import android.view.WindowInsetsController
import android.view.WindowManager
import android.widget.FrameLayout
import android.widget.Toast
import android.window.OnBackInvokedCallback
import android.window.OnBackInvokedDispatcher
import org.json.JSONArray
import org.json.JSONObject
import java.util.concurrent.atomic.AtomicLong

/**
 * Pure JVM-testable `O2` orientation controller with deduplication.
 *
 * Maps `"landscape_allowed"` -> `SCREEN_ORIENTATION_USER`, `"portrait"` -> `SCREEN_ORIENTATION_PORTRAIT`.
 */
internal class OrientationController(
    private val applyOrientation: (Int) -> Unit,
) {
    private var lastApplied: Int? = null

    fun update(orientationName: String) {
        val target = when (orientationName) {
            "landscape_allowed" -> ActivityInfo.SCREEN_ORIENTATION_USER
            else -> ActivityInfo.SCREEN_ORIENTATION_PORTRAIT
        }
        if (lastApplied == target) return
        lastApplied = target
        applyOrientation(target)
    }
}

internal class SurfaceRecoveryController(
    private val maxAttempts: Int = MAX_ATTEMPTS,
    private val baseDelayMs: Long = BASE_DELAY_MS,
    private val maxDelayMs: Long = MAX_DELAY_MS,
) {
    companion object {
        const val MAX_ATTEMPTS = 5
        const val BASE_DELAY_MS = 100L
        const val MAX_DELAY_MS = 1600L
    }

    private var attempts: Int = 0

    fun nextDelayMs(): Long? {
        if (attempts >= maxAttempts) return null
        val attempt = attempts++
        return if (attempt == 0) {
            0L
        } else {
            (baseDelayMs shl (attempt - 1).coerceAtMost(10)).coerceAtMost(maxDelayMs)
        }
    }

    fun reset() {
        attempts = 0
    }

    fun attemptsCount(): Int = attempts
}

internal data class CallJoinRequest(
    val chatId: String,
    val withVideo: Boolean,
    val acceptCallId: String?,
)

internal sealed class CallJoinDecision {
    data class RequestPermissions(
        val requestCode: Int,
        val permissions: List<String>,
    ) : CallJoinDecision()

    data class Proceed(
        val chatId: String,
        val withVideo: Boolean,
        val acceptCallId: String?,
        val toastMessage: String? = null,
    ) : CallJoinDecision()

    data class Blocked(
        val toastMessage: String,
    ) : CallJoinDecision()

    data object Pending : CallJoinDecision()
}

internal sealed class CameraEnableDecision {
    data class RequestPermission(
        val requestCode: Int,
        val permissions: List<String>,
    ) : CameraEnableDecision()

    data object ReadyToUpgradeFgs : CameraEnableDecision()

    data class Denied(
        val toastMessage: String?,
    ) : CameraEnableDecision()

    data object Pending : CameraEnableDecision()
}

private fun escapeJsonString(value: String): String {
    val sb = StringBuilder(value.length + 2)
    sb.append('"')
    for (ch in value) {
        when (ch) {
            '\\' -> sb.append("\\\\")
            '"' -> sb.append("\\\"")
            '\b' -> sb.append("\\b")
            '\u000C' -> sb.append("\\f")
            '\n' -> sb.append("\\n")
            '\r' -> sb.append("\\r")
            '\t' -> sb.append("\\t")
            else -> if (ch.code < 0x20) {
                sb.append(String.format("\\u%04x", ch.code))
            } else {
                sb.append(ch)
            }
        }
    }
    sb.append('"')
    return sb.toString()
}

/**
 * Pure JVM-testable serializer for `ActivityEvent::CallJoinApproved`.
 */
internal fun serializeCallJoinApprovedEvent(decision: CallJoinDecision.Proceed): String {
    val acceptField = if (decision.acceptCallId != null) {
        ",\"accept_call_id\":${escapeJsonString(decision.acceptCallId)}"
    } else {
        ""
    }
    return "{\"type\":\"call_join_approved\",\"chat_id\":${escapeJsonString(decision.chatId)},\"with_video\":${decision.withVideo}$acceptField}"
}

/**
 * Pure JVM-testable dispatcher for the `exit_app` shell effect (`BackResult::ExitApp`).
 */
internal fun dispatchExitAppEffect(effectType: String, onExitApp: () -> Unit): Boolean {
    if (effectType == "exit_app") {
        onExitApp()
        return true
    }
    return false
}

internal interface PermissionStateWriter {
    fun putBoolean(key: String, value: Boolean)
    fun putString(key: String, value: String)
}

internal interface PermissionStateReader {
    fun getBoolean(key: String, defaultValue: Boolean): Boolean
    fun getString(key: String): String?
}

/**
 * Pure JVM-testable pre-flight permission gate for calls and camera.
 *
 * Runs strictly BEFORE sending `StartCall` / `AcceptCall` / `JoinCall` / `SetCameraEnabled(true)`.
 */
internal class CallPermissionGate(
    private val sdkInt: Int,
    private val hasPermission: (String) -> Boolean,
) {
    companion object {
        const val REQ_CALL_JOIN = 0x4101
        const val REQ_CAMERA_ENABLE = 0x4102

        const val PERM_RECORD_AUDIO = Manifest.permission.RECORD_AUDIO
        const val PERM_CAMERA = Manifest.permission.CAMERA
        const val PERM_BLUETOOTH_CONNECT = Manifest.permission.BLUETOOTH_CONNECT
        const val PERM_POST_NOTIFICATIONS = Manifest.permission.POST_NOTIFICATIONS

        const val MSG_MIC_REQUIRED = "Чтобы позвонить, нужен доступ к микрофону"
        const val MSG_CAMERA_DOWNGRADED = "Камера недоступна — подключаем звонок только со звуком"
        const val MSG_CAMERA_DENIED = "Чтобы включить видео, нужен доступ к камере"
        const val MSG_CAMERA_START_FAILED = "Не удалось включить камеру"

        internal const val STATE_ASKED_BLUETOOTH = "rudis.perm.asked_bluetooth"
        internal const val STATE_ASKED_NOTIFICATIONS = "rudis.perm.asked_notifications"
        internal const val STATE_PENDING_CAMERA = "rudis.perm.pending_camera"
        internal const val STATE_PENDING_CALL_CHAT_ID = "rudis.perm.pending_call_chat_id"
        internal const val STATE_PENDING_CALL_WITH_VIDEO = "rudis.perm.pending_call_with_video"
        internal const val STATE_PENDING_CALL_ACCEPT_ID = "rudis.perm.pending_call_accept_id"
    }

    private var askedBluetoothOnce: Boolean = false
    private var askedNotificationsOnce: Boolean = false
    private var pendingCallJoin: CallJoinRequest? = null
    private var pendingCameraEnable: Boolean = false

    fun saveInstanceState(outState: Bundle) {
        saveState(object : PermissionStateWriter {
            override fun putBoolean(key: String, value: Boolean) = outState.putBoolean(key, value)
            override fun putString(key: String, value: String) = outState.putString(key, value)
        })
    }

    fun restoreInstanceState(savedInstanceState: Bundle?) {
        if (savedInstanceState == null) return
        restoreState(object : PermissionStateReader {
            override fun getBoolean(key: String, defaultValue: Boolean): Boolean =
                savedInstanceState.getBoolean(key, defaultValue)
            override fun getString(key: String): String? =
                savedInstanceState.getString(key)
        })
    }

    internal fun saveState(writer: PermissionStateWriter) {
        writer.putBoolean(STATE_ASKED_BLUETOOTH, askedBluetoothOnce)
        writer.putBoolean(STATE_ASKED_NOTIFICATIONS, askedNotificationsOnce)
        writer.putBoolean(STATE_PENDING_CAMERA, pendingCameraEnable)
        val pending = pendingCallJoin
        if (pending != null) {
            writer.putString(STATE_PENDING_CALL_CHAT_ID, pending.chatId)
            writer.putBoolean(STATE_PENDING_CALL_WITH_VIDEO, pending.withVideo)
            if (pending.acceptCallId != null) {
                writer.putString(STATE_PENDING_CALL_ACCEPT_ID, pending.acceptCallId)
            }
        }
    }

    internal fun restoreState(reader: PermissionStateReader?) {
        if (reader == null) return
        askedBluetoothOnce = reader.getBoolean(STATE_ASKED_BLUETOOTH, false)
        askedNotificationsOnce = reader.getBoolean(STATE_ASKED_NOTIFICATIONS, false)
        pendingCameraEnable = reader.getBoolean(STATE_PENDING_CAMERA, false)
        val chatId = reader.getString(STATE_PENDING_CALL_CHAT_ID)
        pendingCallJoin = if (!chatId.isNullOrBlank()) {
            val withVideo = reader.getBoolean(STATE_PENDING_CALL_WITH_VIDEO, false)
            val acceptCallId = reader.getString(STATE_PENDING_CALL_ACCEPT_ID)
                ?.takeIf { it.isNotBlank() }
            CallJoinRequest(
                chatId = chatId,
                withVideo = withVideo,
                acceptCallId = acceptCallId,
            )
        } else {
            null
        }
    }

    fun hasPendingRequest(): Boolean = pendingCallJoin != null || pendingCameraEnable

    fun onCallJoinRequested(request: CallJoinRequest): CallJoinDecision {
        if (pendingCallJoin != null) {
            return CallJoinDecision.Pending
        }
        val toAsk = ArrayList<String>()
        if (!hasPermission(PERM_RECORD_AUDIO)) {
            toAsk.add(PERM_RECORD_AUDIO)
        }
        if (request.withVideo && !hasPermission(PERM_CAMERA)) {
            toAsk.add(PERM_CAMERA)
        }
        if (sdkInt >= 31 && !askedBluetoothOnce && !hasPermission(PERM_BLUETOOTH_CONNECT)) {
            askedBluetoothOnce = true
            toAsk.add(PERM_BLUETOOTH_CONNECT)
        }
        if (sdkInt >= 33 && !askedNotificationsOnce && !hasPermission(PERM_POST_NOTIFICATIONS)) {
            askedNotificationsOnce = true
            toAsk.add(PERM_POST_NOTIFICATIONS)
        }
        if (toAsk.isNotEmpty()) {
            pendingCallJoin = request
            return CallJoinDecision.RequestPermissions(REQ_CALL_JOIN, toAsk)
        }
        return CallJoinDecision.Proceed(
            chatId = request.chatId,
            withVideo = request.withVideo,
            acceptCallId = request.acceptCallId,
        )
    }

    fun onCallJoinPermissionResult(grantMap: Map<String, Boolean>): CallJoinDecision? {
        val request = pendingCallJoin ?: return null
        pendingCallJoin = null
        if (grantMap.isEmpty()) {
            return null
        }

        val micGranted = grantMap[PERM_RECORD_AUDIO] ?: hasPermission(PERM_RECORD_AUDIO)
        if (!micGranted) {
            return CallJoinDecision.Blocked(MSG_MIC_REQUIRED)
        }
        if (request.withVideo) {
            val camGranted = grantMap[PERM_CAMERA] ?: hasPermission(PERM_CAMERA)
            if (!camGranted) {
                return CallJoinDecision.Proceed(
                    chatId = request.chatId,
                    withVideo = false,
                    acceptCallId = request.acceptCallId,
                    toastMessage = MSG_CAMERA_DOWNGRADED,
                )
            }
        }
        return CallJoinDecision.Proceed(
            chatId = request.chatId,
            withVideo = request.withVideo,
            acceptCallId = request.acceptCallId,
        )
    }

    fun onCameraEnableRequested(isActivityVisible: Boolean): CameraEnableDecision {
        if (!isActivityVisible) {
            return CameraEnableDecision.Denied(toastMessage = null)
        }
        if (pendingCameraEnable) {
            return CameraEnableDecision.Pending
        }
        if (hasPermission(PERM_CAMERA)) {
            return CameraEnableDecision.ReadyToUpgradeFgs
        }
        pendingCameraEnable = true
        return CameraEnableDecision.RequestPermission(REQ_CAMERA_ENABLE, listOf(PERM_CAMERA))
    }

    fun onCameraPermissionCancelled() {
        pendingCameraEnable = false
    }

    fun onCameraPermissionResult(granted: Boolean, isActivityVisible: Boolean): CameraEnableDecision? {
        if (!pendingCameraEnable) return null
        pendingCameraEnable = false
        if (!granted) {
            return CameraEnableDecision.Denied(MSG_CAMERA_DENIED)
        }
        if (!isActivityVisible) {
            return CameraEnableDecision.Denied(toastMessage = null)
        }
        return CameraEnableDecision.ReadyToUpgradeFgs
    }
}

/**
 * Pure `android.app.Activity` hosting the OpenGL `SurfaceView`, native `EditText` overlay,
 * `Choreographer` damage-driven loop (0/30/native Hz), touch history forwarding, insets,
 * pre-flight permissions, and `O2` orientation switching.
 */
class MainActivity : Activity(), SurfaceHolder.Callback2, Choreographer.FrameCallback {

    companion object {
        private const val TAG = "RudisMainActivity"
        private val NEXT_GENERATION = AtomicLong(0L)
        private const val IMMEDIATE_FRAME_THRESHOLD_MS = 16
        private const val PALETTE_BG_COLOR = 0xFF282A36.toInt()
        private const val PREFS_NAME = "rudis_prefs"
        private const val KEY_ASKED_NOTIFICATIONS = "asked_notifications"
        private const val REQ_POST_NOTIFICATIONS = 0x4103

        const val EXTRA_CHAT_ID = "dev.rudis.app.extra.CHAT_ID"
        const val EXTRA_OPEN_CALL = "dev.rudis.app.extra.OPEN_CALL"

        @Volatile
        private var currentInstance: MainActivity? = null

        internal fun currentActive(): MainActivity? = currentInstance

        init {
            try {
                System.loadLibrary("rudis_android")
                NativeBridge.nativePrewarm()
            } catch (t: Throwable) {
                Log.w(TAG, "nativePrewarm skipped: $t")
            }
        }
    }

    private var activityGen: Long = 0L
    private val mainHandler = Handler(Looper.getMainLooper())
    private lateinit var choreographer: Choreographer
    private lateinit var root: FrameLayout
    private lateinit var surfaceView: SurfaceView
    private lateinit var fields: Fields
    private lateinit var orientationController: OrientationController
    private lateinit var permissionGate: CallPermissionGate

    private var density: Float = 2f
    private var started: Boolean = false
    private var surfaceReady: Boolean = false
    private var framePosted: Boolean = false
    private val surfaceRecovery = SurfaceRecoveryController()

    private var barsTop: Int = 0
    private var barsBottom: Int = 0
    private var barsLeft: Int = 0
    private var barsRight: Int = 0
    private var imeBottom: Int = 0
    private var sentTop: Int = -1
    private var sentBottom: Int = -1
    private var sentLeft: Int = -1
    private var sentRight: Int = -1
    private var sentIme: Int = -1
    private var imeAnimating: Boolean = false

    private var backCallback: OnBackInvokedCallback? = null
    private var backInterceptActive: Boolean = false
    private var backRegistered: Boolean = false
    private var notificationsPromptChecked: Boolean = false

    private val delayedFrameRunnable = Runnable {
        if (started && surfaceReady && activityGen > 0L) {
            requestFrameOnMain()
        }
    }

    private val surfaceRecoveryRunnable = Runnable {
        attemptSurfaceRecovery()
    }

    @SuppressLint("ClickableViewAccessibility")
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)

        currentInstance = this
        CallForegroundService.cameraPromotionFailedCallback = {
            mainHandler.post {
                onCameraFgsPromotionFailed()
            }
        }
        RudisApp.pickersDelegate.restoreInstanceState(savedInstanceState)
        activityGen = NEXT_GENERATION.incrementAndGet()
        density = resources.displayMetrics.density
        choreographer = Choreographer.getInstance()
        orientationController = OrientationController { target ->
            requestedOrientation = target
        }
        permissionGate = CallPermissionGate(Build.VERSION.SDK_INT) { perm ->
            checkSelfPermission(perm) == PackageManager.PERMISSION_GRANTED
        }
        permissionGate.restoreInstanceState(savedInstanceState)

        NativeBridge.nativeAttachActivity(this, activityGen)
        RudisApp.pickersDelegate.flushPendingPickedEvents(this)

        window.setDecorFitsSystemWindows(false)
        @Suppress("DEPRECATION")
        run {
            window.statusBarColor = Color.TRANSPARENT
            window.navigationBarColor = Color.TRANSPARENT
        }
        window.isNavigationBarContrastEnforced = false
        @Suppress("DEPRECATION")
        window.setSoftInputMode(WindowManager.LayoutParams.SOFT_INPUT_ADJUST_RESIZE)

        root = FrameLayout(this).apply {
            setBackgroundColor(PALETTE_BG_COLOR)
            isFocusable = true
            isFocusableInTouchMode = true
        }

        surfaceView = SurfaceView(this).apply {
            holder.setFormat(PixelFormat.RGBX_8888)
            holder.addCallback(this@MainActivity)
            setOnTouchListener { _, event ->
                onSurfaceTouch(event)
                true
            }
        }
        root.addView(
            surfaceView,
            FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.MATCH_PARENT,
            ),
        )

        fields = Fields(this, root, density, object : Fields.Listener {
            override fun onTextInput(
                fieldId: String,
                text: String,
                selectionStart: Int,
                selectionEnd: Int,
            ) {
                val payload = JSONObject()
                    .put("type", "text_input")
                    .put("field_id", fieldId)
                    .put("text", text)
                    .put("selection_start", selectionStart)
                    .put("selection_end", selectionEnd)
                NativeBridge.sendActivityEventJson(activityGen, payload)
                requestFrameOnMain()
            }

            override fun onTextSubmit(fieldId: String) {
                val payload = JSONObject()
                    .put("type", "text_submit")
                    .put("field_id", fieldId)
                NativeBridge.sendActivityEventJson(activityGen, payload)
                requestFrameOnMain()
            }

            override fun onFieldHeight(fieldId: String, heightPx: Float) {
                if (activityGen > 0L && NativeBridge.nativeFieldHeight(activityGen, fieldId, heightPx)) {
                    requestFrameOnMain()
                }
            }

            override fun onFieldFocus(fieldId: String, focused: Boolean) {
                if (activityGen > 0L && NativeBridge.nativeFieldFocus(activityGen, fieldId, focused)) {
                    requestFrameOnMain()
                }
            }
        })

        setupInsets()
        setContentView(root)
        applyDarkSystemBarsAppearance()
        handleLaunchIntent(intent)
    }

    override fun onSaveInstanceState(outState: Bundle) {
        super.onSaveInstanceState(outState)
        RudisApp.pickersDelegate.saveInstanceState(outState)
        permissionGate.saveInstanceState(outState)
    }

    override fun onConfigurationChanged(newConfig: Configuration) {
        super.onConfigurationChanged(newConfig)
        applyDarkSystemBarsAppearance()
        val newDensity = resources.displayMetrics.density
        val densityChanged = newDensity > 0f && newDensity.isFinite() && newDensity != density
        if (densityChanged) {
            density = newDensity
            fields.updateDensity(newDensity)
        }
        if (surfaceReady && activityGen > 0L) {
            val w = surfaceView.width
            val h = surfaceView.height
            if (densityChanged && w > 0 && h > 0) {
                NativeBridge.nativeSurfaceChanged(activityGen, w, h, density)
            }
            requestFrameOnMain()
        }
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        setIntent(intent)
        handleLaunchIntent(intent)
    }

    override fun onWindowFocusChanged(hasFocus: Boolean) {
        super.onWindowFocusChanged(hasFocus)
        if (hasFocus) {
            applyDarkSystemBarsAppearance()
        }
    }

    override fun onStart() {
        super.onStart()
        started = true
        if (backInterceptActive) {
            registerBackCallback()
        }
        RudisApp.callServiceController.onAppForegroundChanged(true)
        sendAppForeground(true)
        RudisApp.pickersDelegate.flushPendingPickedEvents(this)
        requestFrameOnMain()
    }

    override fun onStop() {
        started = false
        mainHandler.removeCallbacks(delayedFrameRunnable)
        mainHandler.removeCallbacks(surfaceRecoveryRunnable)
        choreographer.removeFrameCallback(this)
        framePosted = false

        if (!isChangingConfigurations) {
            val controller = RudisApp.callServiceController
            val hadCamera = controller.isCameraActive() || CallForegroundService.isDesiredWithVideo()
            controller.onAppForegroundChanged(false)
            if (hadCamera) {
                controller.stopCameraForBackground()
                sendSetCameraEnabled(false)
                controller.downgradeToMicrophone(this)
            }
            sendAppForeground(false)
        }
        super.onStop()
    }

    override fun onDestroy() {
        mainHandler.removeCallbacks(delayedFrameRunnable)
        mainHandler.removeCallbacks(surfaceRecoveryRunnable)
        choreographer.removeFrameCallback(this)
        framePosted = false
        fields.hideAll()
        unregisterBackCallback()
        backCallback = null

        val gen = activityGen
        activityGen = 0L
        surfaceReady = false
        if (currentInstance === this) {
            currentInstance = null
            CallForegroundService.cameraPromotionFailedCallback = null
        }
        if (gen > 0L) {
            NativeBridge.nativeDetachActivity(gen)
        }
        super.onDestroy()
    }

    @Suppress("DEPRECATION")
    override fun onBackPressed() {
        if (Build.VERSION.SDK_INT < 33 && backInterceptActive) {
            sendBackPressed()
            return
        }
        super.onBackPressed()
    }

    @Suppress("DEPRECATION")
    override fun onTrimMemory(level: Int) {
        super.onTrimMemory(level)
        val trimLevel = when (level) {
            ComponentCallbacks2.TRIM_MEMORY_RUNNING_CRITICAL,
            ComponentCallbacks2.TRIM_MEMORY_COMPLETE,
            -> "critical"
            ComponentCallbacks2.TRIM_MEMORY_RUNNING_MODERATE,
            ComponentCallbacks2.TRIM_MEMORY_RUNNING_LOW,
            ComponentCallbacks2.TRIM_MEMORY_UI_HIDDEN,
            ComponentCallbacks2.TRIM_MEMORY_BACKGROUND,
            ComponentCallbacks2.TRIM_MEMORY_MODERATE,
            -> "moderate"
            else -> return
        }
        sendTrimMemory(trimLevel)
    }

    override fun onLowMemory() {
        super.onLowMemory()
        sendTrimMemory("critical")
    }

    override fun onRequestPermissionsResult(
        requestCode: Int,
        permissions: Array<out String>,
        grantResults: IntArray,
    ) {
        super.onRequestPermissionsResult(requestCode, permissions, grantResults)
        when (requestCode) {
            CallPermissionGate.REQ_CALL_JOIN -> {
                val map = HashMap<String, Boolean>(permissions.size)
                for (i in permissions.indices) {
                    val granted = i < grantResults.size &&
                        grantResults[i] == PackageManager.PERMISSION_GRANTED
                    map[permissions[i]] = granted
                }
                val decision = permissionGate.onCallJoinPermissionResult(map) ?: return
                handleCallJoinDecision(decision)
            }
            CallPermissionGate.REQ_CAMERA_ENABLE -> {
                if (permissions.isEmpty() && grantResults.isEmpty()) {
                    permissionGate.onCameraPermissionCancelled()
                    return
                }
                val granted = grantResults.isNotEmpty() &&
                    grantResults[0] == PackageManager.PERMISSION_GRANTED
                val decision = permissionGate.onCameraPermissionResult(granted, isActivityVisible())
                    ?: return
                handleCameraEnableDecision(decision)
            }
        }
    }

    @Suppress("DEPRECATION")
    override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {
        if (RudisApp.pickersDelegate.onActivityResult(this, requestCode, resultCode, data)) {
            return
        }
        super.onActivityResult(requestCode, resultCode, data)
    }

    /**
     * Called from Rust `UiWaker` via JNI (may run on any thread).
     * Kept by `android/app/proguard-rules.pro`.
     */
    fun requestRender() {
        if (Looper.myLooper() == Looper.getMainLooper()) {
            requestFrameOnMain()
        } else {
            mainHandler.post { requestFrameOnMain() }
        }
    }

    // ---- SurfaceHolder.Callback2 ----

    override fun surfaceCreated(holder: SurfaceHolder) {
        if (activityGen <= 0L) return
        mainHandler.removeCallbacks(surfaceRecoveryRunnable)
        surfaceRecovery.reset()
        surfaceReady = NativeBridge.nativeSurfaceCreated(activityGen, holder.surface)
        if (surfaceReady) {
            requestFrameOnMain()
        } else {
            Log.e(TAG, "nativeSurfaceCreated failed")
        }
    }

    override fun surfaceChanged(holder: SurfaceHolder, format: Int, width: Int, height: Int) {
        if (activityGen <= 0L || width <= 0 || height <= 0) return
        val newDensity = resources.displayMetrics.density
        if (newDensity != density) {
            density = newDensity
            fields.updateDensity(newDensity)
        }
        if (NativeBridge.nativeSurfaceChanged(activityGen, width, height, density)) {
            requestFrameOnMain()
        }
    }

    override fun surfaceRedrawNeeded(holder: SurfaceHolder) {
        renderFrame(System.nanoTime())
    }

    override fun surfaceDestroyed(holder: SurfaceHolder) {
        surfaceReady = false
        mainHandler.removeCallbacks(delayedFrameRunnable)
        mainHandler.removeCallbacks(surfaceRecoveryRunnable)
        surfaceRecovery.reset()
        choreographer.removeFrameCallback(this)
        framePosted = false
        if (activityGen > 0L) {
            NativeBridge.nativeSurfaceDestroyed(activityGen)
        }
    }

    private fun scheduleSurfaceRecovery() {
        if (!started || activityGen <= 0L || surfaceReady) return
        val surface = surfaceView.holder.surface
        if (surface == null || !surface.isValid) return
        val delayMs = surfaceRecovery.nextDelayMs()
        if (delayMs == null) {
            Log.e(TAG, "EGL surface recovery exhausted after ${surfaceRecovery.attemptsCount()} attempts")
            return
        }
        mainHandler.removeCallbacks(surfaceRecoveryRunnable)
        if (delayMs == 0L) {
            mainHandler.post(surfaceRecoveryRunnable)
        } else {
            mainHandler.postDelayed(surfaceRecoveryRunnable, delayMs)
        }
    }

    private fun attemptSurfaceRecovery() {
        if (!started || activityGen <= 0L || surfaceReady) return
        val holder = surfaceView.holder
        val surface = holder.surface
        if (surface == null || !surface.isValid) return
        if (!NativeBridge.nativeSurfaceCreated(activityGen, surface)) {
            Log.e(TAG, "EGL recovery: nativeSurfaceCreated failed (attempt ${surfaceRecovery.attemptsCount()})")
            scheduleSurfaceRecovery()
            return
        }
        surfaceReady = true
        val frame = holder.surfaceFrame
        val width = if (surfaceView.width > 0) surfaceView.width else frame.width()
        val height = if (surfaceView.height > 0) surfaceView.height else frame.height()
        if (width > 0 && height > 0) {
            NativeBridge.nativeSurfaceChanged(activityGen, width, height, density)
        }
        requestFrameOnMain()
    }

    // ---- Choreographer.FrameCallback ----

    override fun doFrame(frameTimeNanos: Long) {
        framePosted = false
        renderFrame(frameTimeNanos)
    }

    private fun requestFrameOnMain() {
        if (!started || !surfaceReady || activityGen <= 0L || framePosted) {
            return
        }
        mainHandler.removeCallbacks(delayedFrameRunnable)
        framePosted = true
        choreographer.postFrameCallback(this)
    }

    private fun renderFrame(frameTimeNanos: Long) {
        if (!surfaceReady || activityGen <= 0L) return
        val bytes = NativeBridge.nativeFrame(activityGen, frameTimeNanos)
        if (bytes.isEmpty()) return

        val json = try {
            JSONObject(String(bytes, Charsets.UTF_8))
        } catch (e: Exception) {
            Log.w(TAG, "Failed to parse nativeFrame JSON: $e")
            return
        }

        if (json.optBoolean("surface_lost", false)) {
            surfaceReady = false
            mainHandler.removeCallbacks(delayedFrameRunnable)
            scheduleSurfaceRecovery()
            return
        }
        surfaceRecovery.reset()

        // O2 orientation switch (deduplicated).
        val orientation = json.optString("orientation", "portrait")
        orientationController.update(orientation)

        // Dynamic predictive back registration (API 33+) and legacy fallback flag.
        updateBackIntercept(json.optBoolean("back_intercept", false))

        // Layer-scoped native EditText sync (only when changed on the Rust side).
        val imeFields = if (json.has("ime_fields")) json.optJSONArray("ime_fields") else null
        if (json.has("ime_fields")) {
            fields.sync(imeFields)
        }

        // Request POST_NOTIFICATIONS (API 33+) once upon entering an authorized session outside Auth.
        if (!notificationsPromptChecked) {
            val inAuthorizedSession = json.optBoolean("authenticated", false) ||
                hasNonAuthImeField(imeFields)
            if (inAuthorizedSession) {
                maybeRequestNotificationsPermissionOnce()
            }
        }

        // Dispatch shell effects (call join pre-flight, camera enable, pickers, downloads, clipboard).
        val effects = json.optJSONArray("shell_effects")
        if (effects != null) {
            for (i in 0 until effects.length()) {
                val effect = effects.optJSONObject(i) ?: continue
                handleShellEffect(effect)
            }
        }

        // Schedule next frame: 0 FPS idle when null, native Hz when <= 16 ms, 30 FPS timer when > 16 ms.
        if (!json.isNull("next_frame_ms")) {
            val delayMs = json.optInt("next_frame_ms", 0).coerceAtLeast(0)
            if (delayMs <= IMMEDIATE_FRAME_THRESHOLD_MS) {
                requestFrameOnMain()
            } else if (started && surfaceReady && !framePosted) {
                mainHandler.removeCallbacks(delayedFrameRunnable)
                mainHandler.postDelayed(delayedFrameRunnable, delayMs.toLong())
            }
        } else {
            mainHandler.removeCallbacks(delayedFrameRunnable)
        }
    }

    // ---- ShellEffect handling ----

    private fun handleShellEffect(effect: JSONObject) {
        val effectType = effect.optString("type", "")
        if (dispatchExitAppEffect(effectType) { moveTaskToBack(true) }) {
            return
        }
        when (effectType) {
            "request_call_join" -> {
                val chatId = effect.optString("chat_id", "")
                if (chatId.isEmpty()) return
                val withVideo = effect.optBoolean("with_video", false)
                val acceptCallId = if (effect.isNull("accept_call_id")) {
                    null
                } else {
                    effect.optString("accept_call_id", "").ifEmpty { null }
                }
                val decision = permissionGate.onCallJoinRequested(
                    CallJoinRequest(chatId, withVideo, acceptCallId),
                )
                handleCallJoinDecision(decision)
            }
            "request_camera_enable" -> {
                val decision = permissionGate.onCameraEnableRequested(isActivityVisible())
                handleCameraEnableDecision(decision)
            }
            "open_photo_picker" -> {
                val chatId = effect.optString("chat_id", "")
                val maxBytes = effect.optLong(
                    "max_attachment_bytes",
                    PickersBridge.DEFAULT_MAX_ATTACHMENT_BYTES,
                )
                RudisApp.pickersDelegate.openPhotoPicker(this, chatId, maxBytes)
            }
            "open_file_picker" -> {
                val chatId = effect.optString("chat_id", "")
                val maxBytes = effect.optLong(
                    "max_attachment_bytes",
                    PickersBridge.DEFAULT_MAX_ATTACHMENT_BYTES,
                )
                RudisApp.pickersDelegate.openFilePicker(this, chatId, maxBytes)
            }
            "open_avatar_picker" -> {
                val maxBytes = effect.optLong(
                    "max_attachment_bytes",
                    PickersBridge.DEFAULT_MAX_AVATAR_BYTES,
                )
                RudisApp.pickersDelegate.openAvatarPicker(this, maxBytes)
            }
            "save_to_downloads" -> {
                val localPath = effect.optString("local_path", "")
                val filename = effect.optString("filename", "")
                val mime = effect.optString("mime", "application/octet-stream")
                if (localPath.isNotEmpty() && filename.isNotEmpty()) {
                    RudisApp.mediaDelegate.saveToDownloads(this, localPath, filename, mime)
                }
            }
            "open_file" -> {
                val path = effect.optString("local_path", "").ifEmpty {
                    effect.optString("path", "")
                }
                val mime = effect.optString("mime", "application/octet-stream")
                if (path.isNotEmpty()) {
                    RudisApp.mediaDelegate.openFile(this, path, mime)
                }
            }
            "copy_to_clipboard" -> {
                val text = effect.optString("text", "")
                RudisApp.mediaDelegate.copyToClipboard(this, text)
            }
        }
    }

    private fun handleCallJoinDecision(decision: CallJoinDecision) {
        when (decision) {
            is CallJoinDecision.RequestPermissions -> {
                requestPermissions(decision.permissions.toTypedArray(), decision.requestCode)
            }
            is CallJoinDecision.Blocked -> {
                showToast(decision.toastMessage)
            }
            CallJoinDecision.Pending -> Unit
            is CallJoinDecision.Proceed -> {
                if (decision.toastMessage != null) {
                    showToast(decision.toastMessage)
                }
                val payloadUtf8 = serializeCallJoinApprovedEvent(decision).toByteArray(Charsets.UTF_8)
                if (activityGen > 0L) {
                    NativeBridge.nativeActivityEvent(activityGen, payloadUtf8)
                }
                requestFrameOnMain()
            }
        }
    }

    private fun handleCameraEnableDecision(decision: CameraEnableDecision) {
        when (decision) {
            is CameraEnableDecision.RequestPermission -> {
                requestPermissions(decision.permissions.toTypedArray(), decision.requestCode)
            }
            is CameraEnableDecision.Denied -> {
                if (decision.toastMessage != null) {
                    showToast(decision.toastMessage)
                }
                sendSetCameraEnabled(false)
            }
            CameraEnableDecision.Pending -> Unit
            CameraEnableDecision.ReadyToUpgradeFgs -> {
                if (!isActivityVisible()) {
                    sendSetCameraEnabled(false)
                    return
                }
                val upgraded = try {
                    RudisApp.callServiceController.upgradeToCamera(this)
                    true
                } catch (e: SecurityException) {
                    Log.w(TAG, "upgradeToCamera SecurityException: $e")
                    false
                } catch (e: Exception) {
                    if (Build.VERSION.SDK_INT >= 31 && e is ForegroundServiceStartNotAllowedException) {
                        Log.w(TAG, "upgradeToCamera ForegroundServiceStartNotAllowedException: $e")
                        false
                    } else {
                        throw e
                    }
                }
                if (upgraded) {
                    sendSetCameraEnabled(true)
                } else {
                    showToast(CallPermissionGate.MSG_CAMERA_START_FAILED)
                    sendSetCameraEnabled(false)
                }
            }
        }
    }

    private fun onCameraFgsPromotionFailed() {
        if (activityGen <= 0L) return
        if (isActivityVisible()) {
            showToast(CallPermissionGate.MSG_CAMERA_START_FAILED)
        }
        requestFrameOnMain()
    }

    // ---- Insets ----

    private fun setupInsets() {
        root.setOnApplyWindowInsetsListener { _, insets ->
            readBars(insets)
            if (!imeAnimating) {
                imeBottom = insets.getInsets(WindowInsets.Type.ime()).bottom
            }
            pushInsets()
            WindowInsets.CONSUMED
        }

        root.setWindowInsetsAnimationCallback(
            object : WindowInsetsAnimation.Callback(DISPATCH_MODE_STOP) {
                override fun onPrepare(animation: WindowInsetsAnimation) {
                    if ((animation.typeMask and WindowInsets.Type.ime()) != 0) {
                        imeAnimating = true
                    }
                }

                override fun onProgress(
                    insets: WindowInsets,
                    runningAnimations: MutableList<WindowInsetsAnimation>,
                ): WindowInsets {
                    if (imeAnimating) {
                        readBars(insets)
                        imeBottom = insets.getInsets(WindowInsets.Type.ime()).bottom
                        pushInsets()
                    }
                    return insets
                }

                override fun onEnd(animation: WindowInsetsAnimation) {
                    if ((animation.typeMask and WindowInsets.Type.ime()) != 0) {
                        imeAnimating = false
                        val now = root.rootWindowInsets
                        if (now != null) {
                            readBars(now)
                            imeBottom = now.getInsets(WindowInsets.Type.ime()).bottom
                        }
                        pushInsets()
                    }
                }
            },
        )
    }

    private fun readBars(insets: WindowInsets?) {
        if (insets == null) return
        val bars = insets.getInsets(
            WindowInsets.Type.systemBars() or WindowInsets.Type.displayCutout(),
        )
        barsTop = bars.top
        barsBottom = bars.bottom
        barsLeft = bars.left
        barsRight = bars.right
    }

    private fun pushInsets() {
        if (activityGen <= 0L) return
        if (barsTop == sentTop &&
            barsBottom == sentBottom &&
            barsLeft == sentLeft &&
            barsRight == sentRight &&
            imeBottom == sentIme
        ) return
        sentTop = barsTop
        sentBottom = barsBottom
        sentLeft = barsLeft
        sentRight = barsRight
        sentIme = imeBottom
        if (NativeBridge.nativeSetInsets(activityGen, barsTop, barsBottom, barsLeft, barsRight, imeBottom)) {
            requestFrameOnMain()
        }
    }

    // ---- Touch ----

    private fun eventTimeNs(event: MotionEvent): Long =
        if (Build.VERSION.SDK_INT >= 34) event.eventTimeNanos else event.eventTime * 1_000_000L

    private fun historicalTimeNs(event: MotionEvent, index: Int): Long =
        if (Build.VERSION.SDK_INT >= 34) {
            event.getHistoricalEventTimeNanos(index)
        } else {
            event.getHistoricalEventTime(index) * 1_000_000L
        }

    private fun onSurfaceTouch(event: MotionEvent) {
        if (activityGen <= 0L) return
        var want = false
        val action = event.actionMasked
        val count = event.pointerCount
        when (action) {
            MotionEvent.ACTION_MOVE -> {
                val history = event.historySize
                for (h in 0 until history) {
                    val t = historicalTimeNs(event, h)
                    for (p in 0 until count) {
                        want = want or NativeBridge.nativeTouch(
                            activityGen,
                            NativeBridge.TOUCH_MOVE,
                            event.getPointerId(p),
                            event.getHistoricalX(p, h),
                            event.getHistoricalY(p, h),
                            t,
                        )
                    }
                }
                val t = eventTimeNs(event)
                for (p in 0 until count) {
                    want = want or NativeBridge.nativeTouch(
                        activityGen,
                        NativeBridge.TOUCH_MOVE,
                        event.getPointerId(p),
                        event.getX(p),
                        event.getY(p),
                        t,
                    )
                }
            }
            MotionEvent.ACTION_DOWN,
            MotionEvent.ACTION_POINTER_DOWN,
            MotionEvent.ACTION_UP,
            MotionEvent.ACTION_POINTER_UP,
            -> {
                val i = event.actionIndex
                val phase = if (action == MotionEvent.ACTION_DOWN ||
                    action == MotionEvent.ACTION_POINTER_DOWN
                ) {
                    NativeBridge.TOUCH_DOWN
                } else {
                    NativeBridge.TOUCH_UP
                }
                want = want or NativeBridge.nativeTouch(
                    activityGen,
                    phase,
                    event.getPointerId(i),
                    event.getX(i),
                    event.getY(i),
                    eventTimeNs(event),
                )
            }
            MotionEvent.ACTION_CANCEL -> {
                val t = eventTimeNs(event)
                for (p in 0 until count) {
                    want = want or NativeBridge.nativeTouch(
                        activityGen,
                        NativeBridge.TOUCH_CANCEL,
                        event.getPointerId(p),
                        event.getX(p),
                        event.getY(p),
                        t,
                    )
                }
            }
        }
        if (want) {
            requestFrameOnMain()
        }
    }

    // ---- Back navigation & system bars ----

    private fun applyDarkSystemBarsAppearance() {
        val mask = WindowInsetsController.APPEARANCE_LIGHT_STATUS_BARS or
            WindowInsetsController.APPEARANCE_LIGHT_NAVIGATION_BARS
        window.insetsController?.setSystemBarsAppearance(0, mask)
    }

    private fun updateBackIntercept(intercept: Boolean) {
        backInterceptActive = intercept
        if (Build.VERSION.SDK_INT >= 33) {
            if (intercept) {
                registerBackCallback()
            } else {
                unregisterBackCallback()
            }
        }
    }

    private fun registerBackCallback() {
        if (Build.VERSION.SDK_INT >= 33 && !backRegistered) {
            val cb = backCallback ?: OnBackInvokedCallback { sendBackPressed() }.also {
                backCallback = it
            }
            onBackInvokedDispatcher.registerOnBackInvokedCallback(
                OnBackInvokedDispatcher.PRIORITY_DEFAULT,
                cb,
            )
            backRegistered = true
        }
    }

    private fun unregisterBackCallback() {
        if (Build.VERSION.SDK_INT >= 33 && backRegistered) {
            backCallback?.let { onBackInvokedDispatcher.unregisterOnBackInvokedCallback(it) }
            backRegistered = false
        }
    }

    private fun handleLaunchIntent(intent: Intent?) {
        if (intent == null || activityGen <= 0L) return
        val openCall = intent.getBooleanExtra(EXTRA_OPEN_CALL, false)
        val chatId = intent.getStringExtra(EXTRA_CHAT_ID)?.takeIf { it.isNotEmpty() }
        if (!openCall && chatId == null) return
        intent.removeExtra(EXTRA_OPEN_CALL)
        intent.removeExtra(EXTRA_CHAT_ID)
        val payload = JSONObject().put("type", "open_from_notification")
        if (openCall) {
            payload.put("open_call", true)
        }
        if (chatId != null) {
            payload.put("chat_id", chatId)
        }
        NativeBridge.sendActivityEventJson(activityGen, payload)
        requestFrameOnMain()
    }

    // ---- Activity event helpers ----

    internal fun sendPickedEventUtf8(payloadUtf8: ByteArray): Boolean {
        if (activityGen <= 0L) return false
        val dispatched = NativeBridge.nativeActivityEvent(activityGen, payloadUtf8)
        if (dispatched) {
            requestFrameOnMain()
        }
        return dispatched
    }

    private fun isActivityVisible(): Boolean = started && !isFinishing && !isDestroyed

    private fun hasNonAuthImeField(imeFields: JSONArray?): Boolean {
        if (imeFields == null) return false
        for (i in 0 until imeFields.length()) {
            val id = imeFields.optJSONObject(i)?.optString("id", "").orEmpty()
            if (id.isNotEmpty() && !id.startsWith("auth_")) {
                return true
            }
        }
        return false
    }

    private fun maybeRequestNotificationsPermissionOnce() {
        if (notificationsPromptChecked || !isActivityVisible() || permissionGate.hasPendingRequest()) {
            return
        }
        notificationsPromptChecked = true
        if (Build.VERSION.SDK_INT < 33) return
        if (checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) == PackageManager.PERMISSION_GRANTED) {
            return
        }
        val prefs = getSharedPreferences(PREFS_NAME, MODE_PRIVATE)
        if (prefs.getBoolean(KEY_ASKED_NOTIFICATIONS, false)) {
            return
        }
        prefs.edit().putBoolean(KEY_ASKED_NOTIFICATIONS, true).apply()
        requestPermissions(arrayOf(Manifest.permission.POST_NOTIFICATIONS), REQ_POST_NOTIFICATIONS)
    }

    private fun sendAppForeground(foreground: Boolean) {
        val payload = JSONObject()
            .put("type", "set_app_foreground")
            .put("foreground", foreground)
        NativeBridge.sendActivityEventJson(activityGen, payload)
    }

    private fun sendBackPressed() {
        val payload = JSONObject().put("type", "back_pressed")
        NativeBridge.sendActivityEventJson(activityGen, payload)
        requestFrameOnMain()
    }

    private fun sendSetCameraEnabled(enabled: Boolean) {
        val payload = JSONObject()
            .put("type", "set_camera_enabled")
            .put("enabled", enabled)
        NativeBridge.sendActivityEventJson(activityGen, payload)
        requestFrameOnMain()
    }

    private fun sendTrimMemory(level: String) {
        val payload = JSONObject()
            .put("type", "trim_memory")
            .put("level", level)
        NativeBridge.sendActivityEventJson(activityGen, payload)
    }

    private fun showToast(message: String) {
        Toast.makeText(this, message, Toast.LENGTH_SHORT).show()
    }
}
