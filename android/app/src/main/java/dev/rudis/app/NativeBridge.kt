package dev.rudis.app

import android.app.Activity
import android.content.Context
import android.view.Surface
import org.json.JSONObject
import java.nio.ByteBuffer

/**
 * Kotlin -> Rust JNI entrypoints matching `crates/rudis-android/src/jni_entry.rs`.
 * Kept by `android/app/proguard-rules.pro`.
 */
object NativeBridge {

    /** Touch action codes matching `parse_touch_action` in `jni_entry.rs`. */
    const val TOUCH_DOWN = 0
    const val TOUCH_UP = 1
    const val TOUCH_MOVE = 2
    const val TOUCH_CANCEL = 3

    @JvmStatic
    external fun nativePrewarm()

    @JvmStatic
    external fun nativeInitHost(
        app: Context,
        filesDir: String,
        cacheDir: String,
        osVersion: String,
        systemFontPaths: Array<String>,
    ): Boolean

    @JvmStatic
    external fun nativeHostEvent(payloadUtf8: ByteArray): Boolean

    @JvmStatic
    external fun nativeAttachActivity(activity: Activity, activityGen: Long): Boolean

    @JvmStatic
    external fun nativeDetachActivity(activityGen: Long): Boolean

    @JvmStatic
    external fun nativeSurfaceCreated(activityGen: Long, surface: Surface): Boolean

    @JvmStatic
    external fun nativeSurfaceChanged(
        activityGen: Long,
        width: Int,
        height: Int,
        density: Float,
    ): Boolean

    @JvmStatic
    external fun nativeSurfaceDestroyed(activityGen: Long): Boolean

    @JvmStatic
    external fun nativeTouch(
        activityGen: Long,
        action: Int,
        pointerId: Int,
        x: Float,
        y: Float,
        timeNanos: Long,
    ): Boolean

    @JvmStatic
    external fun nativeFrame(activityGen: Long, frameTimeNanos: Long): ByteArray

    @JvmStatic
    external fun nativeSetInsets(
        activityGen: Long,
        top: Int,
        bottom: Int,
        left: Int,
        right: Int,
        ime: Int,
    ): Boolean

    @JvmStatic
    external fun nativeFieldHeight(
        activityGen: Long,
        fieldId: String,
        heightPx: Float,
    ): Boolean

    @JvmStatic
    external fun nativeFieldFocus(
        activityGen: Long,
        fieldId: String,
        focused: Boolean,
    ): Boolean

    @JvmStatic
    external fun nativeActivityEvent(activityGen: Long, payloadUtf8: ByteArray): Boolean

    @JvmStatic
    external fun nativeVideoFrameYuv(
        sessionId: Long,
        slotKind: Int,
        peerUuid: String?,
        width: Int,
        height: Int,
        rotationDeg: Int,
        mirror: Boolean,
        colorSpace: Int,
        yuvDirectBuf: ByteBuffer,
    ): Boolean

    @JvmStatic
    external fun nativeVideoFrame(
        sessionId: Long,
        slotKind: Int,
        peerUuid: String?,
        width: Int,
        height: Int,
        rotationDeg: Int,
        mirror: Boolean,
        rgbaDirectBuf: ByteBuffer,
    ): Boolean

    @JvmStatic
    external fun nativeAudioProcessFrame(
        sessionId: Long,
        pcmDirectBuf: ByteBuffer,
        frames: Int,
        sampleRate: Int,
        channels: Int,
        bands: Int,
    ): Boolean

    @JvmStatic
    external fun nativeDesiredWebRtcNs(): Boolean

    @JvmStatic
    external fun nativeRoomDataReceived(
        sessionId: Long,
        senderUuid: String,
        topic: String,
        directBuf: ByteBuffer,
    ): Boolean

    fun sendHostEventJson(json: JSONObject): Boolean =
        nativeHostEvent(json.toString().toByteArray(Charsets.UTF_8))

    fun sendActivityEventJson(activityGen: Long, json: JSONObject): Boolean {
        if (activityGen <= 0L) return false
        return nativeActivityEvent(activityGen, json.toString().toByteArray(Charsets.UTF_8))
    }
}
