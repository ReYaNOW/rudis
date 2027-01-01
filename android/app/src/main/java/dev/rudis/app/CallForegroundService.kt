package dev.rudis.app

import android.Manifest
import android.app.ForegroundServiceStartNotAllowedException
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.content.pm.ServiceInfo
import android.os.Build
import android.os.IBinder
import android.util.Log
import org.json.JSONObject

/**
 * Pure JVM-testable result of attempting to start or upgrade `CallForegroundService`.
 */
internal sealed class CallFgsStartResult {
    data object Started : CallFgsStartResult()
    data class Unavailable(val reason: String) : CallFgsStartResult()
}

/**
 * Pure JVM-testable FGS type resolver for `CallForegroundService`.
 *
 * Returns `FOREGROUND_SERVICE_TYPE_MICROPHONE | FOREGROUND_SERVICE_TYPE_CAMERA` only when
 * video is requested AND `CAMERA` permission is granted; otherwise `FOREGROUND_SERVICE_TYPE_MICROPHONE`.
 */
internal fun resolveCallFgsType(withVideo: Boolean, hasCameraPermission: Boolean): Int {
    return if (withVideo && hasCameraPermission) {
        ServiceInfo.FOREGROUND_SERVICE_TYPE_MICROPHONE or ServiceInfo.FOREGROUND_SERVICE_TYPE_CAMERA
    } else {
        ServiceInfo.FOREGROUND_SERVICE_TYPE_MICROPHONE
    }
}

/**
 * Ongoing foreground service keeping the Rudis voice/video call alive in the background.
 *
 * - Starts with `MICROPHONE | CAMERA` when `withVideo && CAMERA granted`, else `MICROPHONE`.
 * - Dynamically upgrades to `MICROPHONE | CAMERA` when camera is enabled from visible Activity,
 *   and downgrades back to `MICROPHONE` when camera is disabled or Activity enters `onStop`.
 * - Notification buttons ("Микрофон", "Выйти") dispatch `set_muted` / `leave_call` directly
 *   to `Application`-scope `RudisCoreHost` via `NativeBridge.nativeHostEvent`.
 */
class CallForegroundService : Service() {

    companion object {
        private const val TAG = "CallForegroundService"

        const val CHANNEL_CALL = "rudis_call"
        const val CHANNEL_CALL_NAME = "Звонки"
        const val NOTIFICATION_ID = 1001

        const val ACTION_START = "dev.rudis.app.call.START"
        const val ACTION_UPGRADE_CAMERA = "dev.rudis.app.call.UPGRADE_CAMERA"
        const val ACTION_DOWNGRADE_MICROPHONE = "dev.rudis.app.call.DOWNGRADE_MICROPHONE"
        const val ACTION_UPDATE_STATE = "dev.rudis.app.call.UPDATE_STATE"
        const val ACTION_TOGGLE_MUTE = "dev.rudis.app.call.TOGGLE_MUTE"
        const val ACTION_LEAVE_CALL = "dev.rudis.app.call.LEAVE_CALL"
        const val ACTION_STOP = "dev.rudis.app.call.STOP"

        const val EXTRA_WITH_VIDEO = "with_video"
        const val EXTRA_MUTED = "muted"

        const val LABEL_TITLE_AUDIO = "Звонок Rudis"
        const val LABEL_TITLE_VIDEO = "Видеозвонок Rudis"
        const val LABEL_STATUS_ACTIVE = "Идёт звонок"
        const val LABEL_STATUS_MUTED = "Микрофон выключен"
        const val LABEL_ACTION_MIC = "Микрофон"
        const val LABEL_ACTION_LEAVE = "Выйти"

        private const val REQ_OPEN_APP = 101
        private const val REQ_TOGGLE_MUTE = 102
        private const val REQ_LEAVE_CALL = 103

        @Volatile
        private var running: Boolean = false

        @Volatile
        private var currentMuted: Boolean = false

        @Volatile
        private var currentWithVideo: Boolean = false

        @Volatile
        private var desiredWithVideo: Boolean = false

        fun isRunning(): Boolean = running

        internal fun isDesiredWithVideo(): Boolean = desiredWithVideo

        internal fun onStartRequested(effectiveVideo: Boolean) {
            desiredWithVideo = effectiveVideo
        }

        internal fun onUpgradeCameraRequested(): Boolean {
            val prev = desiredWithVideo
            desiredWithVideo = true
            return prev
        }

        internal fun restoreDesiredWithVideo(prev: Boolean) {
            desiredWithVideo = prev
        }

        internal fun onDowngradeMicrophoneRequested() {
            desiredWithVideo = false
        }

        internal fun onStopRequested() {
            desiredWithVideo = false
            running = false
            currentWithVideo = false
            currentMuted = false
        }

        internal fun resolveStartWithVideo(intentWithVideo: Boolean): Boolean =
            intentWithVideo && desiredWithVideo

        internal fun resolveDowngradeWithVideo(): Boolean = desiredWithVideo

        fun hasCameraPermission(context: Context): Boolean =
            context.checkSelfPermission(Manifest.permission.CAMERA) == PackageManager.PERMISSION_GRANTED

        /**
         * Starts the call foreground service inside `try/catch (SecurityException |
         * ForegroundServiceStartNotAllowedException)` without crashing the process.
         */
        internal fun tryStart(
            context: Context,
            withVideo: Boolean,
            muted: Boolean = false,
        ): CallFgsStartResult {
            val effectiveVideo = withVideo && hasCameraPermission(context)
            onStartRequested(effectiveVideo)
            val intent = Intent(context, CallForegroundService::class.java).apply {
                action = ACTION_START
                putExtra(EXTRA_WITH_VIDEO, effectiveVideo)
                putExtra(EXTRA_MUTED, muted)
            }
            val result = startServiceSafely(context, intent)
            if (result is CallFgsStartResult.Unavailable && !running) {
                desiredWithVideo = false
            }
            return result
        }

        /**
         * Upgrades the running FGS to `MICROPHONE | CAMERA`.
         * Propagates `SecurityException` or `ForegroundServiceStartNotAllowedException`
         * so `MainActivity.handleCameraEnableDecision` can roll back camera activation.
         */
        fun upgradeToCameraOrThrow(context: Context) {
            if (!hasCameraPermission(context)) {
                throw SecurityException("CAMERA permission not granted")
            }
            val prevDesiredVideo = onUpgradeCameraRequested()
            val intent = Intent(context, CallForegroundService::class.java).apply {
                action = ACTION_UPGRADE_CAMERA
                putExtra(EXTRA_WITH_VIDEO, true)
                putExtra(EXTRA_MUTED, currentMuted)
            }
            try {
                context.startForegroundService(intent)
            } catch (t: Throwable) {
                restoreDesiredWithVideo(prevDesiredVideo)
                throw t
            }
        }

        /** Downgrades the running FGS back to `MICROPHONE`. */
        fun downgradeToMicrophone(context: Context) {
            onDowngradeMicrophoneRequested()
            if (!running) return
            val intent = Intent(context, CallForegroundService::class.java).apply {
                action = ACTION_DOWNGRADE_MICROPHONE
                putExtra(EXTRA_WITH_VIDEO, false)
                putExtra(EXTRA_MUTED, currentMuted)
            }
            updateRunningServiceSafely(context, intent)
        }

        /** Updates mute state shown in the ongoing call notification. */
        fun updateMuteState(context: Context, muted: Boolean) {
            currentMuted = muted
            if (!running) return
            val intent = Intent(context, CallForegroundService::class.java).apply {
                action = ACTION_UPDATE_STATE
                putExtra(EXTRA_WITH_VIDEO, currentWithVideo && desiredWithVideo)
                putExtra(EXTRA_MUTED, muted)
            }
            updateRunningServiceSafely(context, intent)
        }

        /** Stops the foreground service and removes the call notification. */
        fun stop(context: Context) {
            onStopRequested()
            try {
                context.stopService(Intent(context, CallForegroundService::class.java))
            } catch (e: RuntimeException) {
                Log.w(TAG, "stopService failed: $e")
            }
        }

        private fun updateRunningServiceSafely(context: Context, intent: Intent) {
            try {
                context.startService(intent)
            } catch (e: SecurityException) {
                Log.w(TAG, "startService SecurityException: $e")
            } catch (e: IllegalStateException) {
                Log.w(TAG, "startService IllegalStateException: $e")
            }
        }

        private fun startServiceSafely(context: Context, intent: Intent): CallFgsStartResult {
            return try {
                context.startForegroundService(intent)
                CallFgsStartResult.Started
            } catch (e: SecurityException) {
                Log.w(TAG, "startForegroundService SecurityException: $e")
                CallFgsStartResult.Unavailable(e.message ?: "SecurityException")
            } catch (e: Exception) {
                if (Build.VERSION.SDK_INT >= 31 && e is ForegroundServiceStartNotAllowedException) {
                    Log.w(TAG, "startForegroundService not allowed: $e")
                    CallFgsStartResult.Unavailable(e.message ?: "ForegroundServiceStartNotAllowedException")
                } else {
                    Log.w(TAG, "startForegroundService failed: $e")
                    CallFgsStartResult.Unavailable(e.message ?: e.javaClass.simpleName)
                }
            }
        }
    }

    private var channelCreated = false

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        val action = intent?.action ?: ACTION_START
        when (action) {
            ACTION_STOP -> {
                stopForegroundAndSelf()
                return START_NOT_STICKY
            }
            ACTION_TOGGLE_MUTE -> {
                val nextMuted = !currentMuted
                currentMuted = nextMuted
                val payload = JSONObject()
                    .put("type", "set_muted")
                    .put("muted", nextMuted)
                NativeBridge.sendHostEventJson(payload)
                promoteForeground(resolveStartWithVideo(currentWithVideo), currentMuted)
                return START_NOT_STICKY
            }
            ACTION_LEAVE_CALL -> {
                val payload = JSONObject().put("type", "leave_call")
                NativeBridge.sendHostEventJson(payload)
                stopForegroundAndSelf()
                return START_NOT_STICKY
            }
            ACTION_UPGRADE_CAMERA -> {
                val intentWantVideo = intent?.getBooleanExtra(EXTRA_WITH_VIDEO, true) ?: true
                val wantVideo = resolveStartWithVideo(intentWantVideo)
                val muted = intent?.getBooleanExtra(EXTRA_MUTED, currentMuted) ?: currentMuted
                promoteForeground(withVideo = wantVideo, muted = muted)
                return START_NOT_STICKY
            }
            ACTION_DOWNGRADE_MICROPHONE -> {
                val muted = intent?.getBooleanExtra(EXTRA_MUTED, currentMuted) ?: currentMuted
                promoteForeground(withVideo = resolveDowngradeWithVideo(), muted = muted)
                return START_NOT_STICKY
            }
            ACTION_UPDATE_STATE -> {
                val intentWithVideo = intent?.getBooleanExtra(EXTRA_WITH_VIDEO, currentWithVideo) ?: currentWithVideo
                val withVideo = resolveStartWithVideo(intentWithVideo)
                val muted = intent?.getBooleanExtra(EXTRA_MUTED, currentMuted) ?: currentMuted
                promoteForeground(withVideo = withVideo, muted = muted)
                return START_NOT_STICKY
            }
            else -> {
                val intentWithVideo = intent?.getBooleanExtra(EXTRA_WITH_VIDEO, false) ?: false
                val withVideo = resolveStartWithVideo(intentWithVideo)
                val muted = intent?.getBooleanExtra(EXTRA_MUTED, false) ?: false
                promoteForeground(withVideo = withVideo, muted = muted)
                return START_NOT_STICKY
            }
        }
    }

    override fun onDestroy() {
        running = false
        currentWithVideo = false
        desiredWithVideo = false
        super.onDestroy()
    }

    private fun promoteForeground(withVideo: Boolean, muted: Boolean) {
        val camPerm = hasCameraPermission(this)
        val effectiveVideo = withVideo && camPerm
        val fgsType = resolveCallFgsType(effectiveVideo, camPerm)
        val notification = buildCallNotification(effectiveVideo, muted)

        try {
            startForeground(NOTIFICATION_ID, notification, fgsType)
            running = true
            currentWithVideo = effectiveVideo
            currentMuted = muted
            return
        } catch (e: SecurityException) {
            Log.w(TAG, "startForeground(type=$fgsType) SecurityException: $e")
        } catch (e: Exception) {
            if (Build.VERSION.SDK_INT >= 31 && e is ForegroundServiceStartNotAllowedException) {
                Log.w(TAG, "startForeground not allowed: $e")
            } else {
                Log.w(TAG, "startForeground failed: $e")
            }
        }

        // If MICROPHONE | CAMERA failed, retry with MICROPHONE only before giving up.
        if (effectiveVideo) {
            try {
                val micOnlyNotification = buildCallNotification(withVideo = false, muted = muted)
                startForeground(
                    NOTIFICATION_ID,
                    micOnlyNotification,
                    ServiceInfo.FOREGROUND_SERVICE_TYPE_MICROPHONE,
                )
                running = true
                currentWithVideo = false
                desiredWithVideo = false
                currentMuted = muted
                return
            } catch (e: Exception) {
                Log.w(TAG, "startForeground microphone fallback failed: $e")
            }
        }

        stopForegroundAndSelf()
    }

    private fun stopForegroundAndSelf() {
        running = false
        currentWithVideo = false
        desiredWithVideo = false
        try {
            stopForeground(STOP_FOREGROUND_REMOVE)
        } catch (_: RuntimeException) {
        }
        stopSelf()
    }

    private fun ensureCallChannel() {
        if (channelCreated) return
        val nm = getSystemService(NotificationManager::class.java) ?: return
        val channel = NotificationChannel(
            CHANNEL_CALL,
            CHANNEL_CALL_NAME,
            NotificationManager.IMPORTANCE_LOW,
        ).apply {
            setSound(null, null)
            enableVibration(false)
            setShowBadge(false)
        }
        nm.createNotificationChannel(channel)
        channelCreated = true
    }

    private fun buildCallNotification(withVideo: Boolean, muted: Boolean): Notification {
        ensureCallChannel()

        val openIntent = Intent(this, MainActivity::class.java).apply {
            flags = Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_CLEAR_TOP
            putExtra(MainActivity.EXTRA_OPEN_CALL, true)
        }
        val openPending = PendingIntent.getActivity(
            this,
            REQ_OPEN_APP,
            openIntent,
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )

        val toggleMuteIntent = Intent(this, CallForegroundService::class.java).apply {
            action = ACTION_TOGGLE_MUTE
        }
        val toggleMutePending = PendingIntent.getService(
            this,
            REQ_TOGGLE_MUTE,
            toggleMuteIntent,
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )

        val leaveIntent = Intent(this, CallForegroundService::class.java).apply {
            action = ACTION_LEAVE_CALL
        }
        val leavePending = PendingIntent.getService(
            this,
            REQ_LEAVE_CALL,
            leaveIntent,
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )

        val micAction = Notification.Action.Builder(
            null,
            LABEL_ACTION_MIC,
            toggleMutePending,
        ).build()

        val leaveAction = Notification.Action.Builder(
            null,
            LABEL_ACTION_LEAVE,
            leavePending,
        ).build()

        val title = if (withVideo) LABEL_TITLE_VIDEO else LABEL_TITLE_AUDIO
        val status = if (muted) LABEL_STATUS_MUTED else LABEL_STATUS_ACTIVE

        return Notification.Builder(this, CHANNEL_CALL)
            .setSmallIcon(R.drawable.ic_call_notification)
            .setContentTitle(title)
            .setContentText(status)
            .setCategory(Notification.CATEGORY_CALL)
            .setOngoing(true)
            .setOnlyAlertOnce(true)
            .setContentIntent(openPending)
            .addAction(micAction)
            .addAction(leaveAction)
            .build()
    }
}
