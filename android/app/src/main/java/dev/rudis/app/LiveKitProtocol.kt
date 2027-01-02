package dev.rudis.app

import android.media.AudioManager
import kotlinx.coroutines.Job
import kotlinx.coroutines.joinAll
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withTimeoutOrNull
import java.nio.ByteBuffer
import kotlin.math.roundToInt

// ---- Pure JVM-testable protocol parsers, video packing, and refresh_token state machine ----

internal data class ParsedPlayoutVolumes(
    val deafened: Boolean,
    val audioFocusMuted: Boolean,
    val masterVolume: Float,
    val peerVolumes: Map<String, Float>,
    val screenVolumes: Map<String, Float>,
)

internal const val EFFECTIVE_MODE_NORMAL = "normal"
internal const val EFFECTIVE_MODE_SURVIVAL = "survival"
internal const val AUDIO_BITRATE_NORMAL_BPS = 48_000
internal const val AUDIO_BITRATE_LOW_BW_BPS = 12_000

internal data class AudioPublishProfileSpec(
    val bitrateBps: Int,
    val dtx: Boolean,
    val red: Boolean,
)

internal fun resolveAudioPublishProfileSpec(lowBw: Boolean): AudioPublishProfileSpec =
    if (lowBw) {
        AudioPublishProfileSpec(
            bitrateBps = AUDIO_BITRATE_LOW_BW_BPS,
            dtx = true,
            red = false,
        )
    } else {
        AudioPublishProfileSpec(
            bitrateBps = AUDIO_BITRATE_NORMAL_BPS,
            dtx = true,
            red = true,
        )
    }

internal fun normalizeEffectiveNetworkMode(raw: String?): String = when (raw?.trim()?.lowercase()) {
    EFFECTIVE_MODE_SURVIVAL -> EFFECTIVE_MODE_SURVIVAL
    else -> EFFECTIVE_MODE_NORMAL
}

internal fun shouldAutoSubscribe(effectiveMode: String, probePending: Boolean): Boolean =
    !probePending && normalizeEffectiveNetworkMode(effectiveMode) != EFFECTIVE_MODE_SURVIVAL

internal fun shouldUseLowBwAudioProfile(effectiveMode: String, probePending: Boolean): Boolean =
    probePending || normalizeEffectiveNetworkMode(effectiveMode) == EFFECTIVE_MODE_SURVIVAL

internal data class ProfileUpdateAction(
    val effectiveMode: String,
    val probePending: Boolean,
    val useLowBwAudio: Boolean,
    val isSurvival: Boolean,
    val audioProfileChanged: Boolean,
    val videoProfileChanged: Boolean,
    val startDeferredCamera: Boolean,
)

/**
 * Pure JVM-testable state machine tracking the active call's `EffectiveNetworkMode`,
 * `probePending` flag, `autoSubscribe` invariant, and deferred camera start during `Probe`.
 */
internal class CallNetworkProfileState {
    private var effectiveMode: String = EFFECTIVE_MODE_NORMAL
    private var probePending: Boolean = false
    private var initialConnectCompleted: Boolean = false
    private var pendingCameraStart: Boolean = false
    private var appInBackground: Boolean = false

    @Synchronized
    fun onJoinStarted(effectiveMode: String, probePending: Boolean, withVideo: Boolean) {
        this.effectiveMode = normalizeEffectiveNetworkMode(effectiveMode)
        this.probePending = probePending
        this.initialConnectCompleted = false
        this.pendingCameraStart = withVideo && !appInBackground
    }

    @Synchronized
    fun reset() {
        effectiveMode = EFFECTIVE_MODE_NORMAL
        probePending = false
        initialConnectCompleted = false
        pendingCameraStart = false
    }

    @Synchronized
    fun onAppForegroundChanged(foreground: Boolean) {
        appInBackground = !foreground
        if (appInBackground) {
            pendingCameraStart = false
        }
    }

    @Synchronized
    fun isAppInBackground(): Boolean = appInBackground

    @Synchronized
    fun currentMode(): String = effectiveMode

    @Synchronized
    fun isProbePending(): Boolean = probePending

    @Synchronized
    fun isInitialConnectCompleted(): Boolean = initialConnectCompleted

    @Synchronized
    fun isSurvival(): Boolean = effectiveMode == EFFECTIVE_MODE_SURVIVAL

    @Synchronized
    fun shouldAutoSubscribe(): Boolean = shouldAutoSubscribe(effectiveMode, probePending)

    @Synchronized
    fun shouldUseLowBwAudio(): Boolean = shouldUseLowBwAudioProfile(effectiveMode, probePending)

    @Synchronized
    fun shouldStartCameraOnInitialConnect(): Boolean {
        initialConnectCompleted = true
        if (appInBackground) {
            pendingCameraStart = false
            return false
        }
        if (!pendingCameraStart || probePending) {
            return false
        }
        pendingCameraStart = false
        return true
    }

    @Synchronized
    fun consumePendingCameraStartIfReady(): Boolean {
        if (appInBackground) {
            pendingCameraStart = false
            return false
        }
        if (!initialConnectCompleted || probePending || !pendingCameraStart) {
            return false
        }
        pendingCameraStart = false
        return true
    }

    @Synchronized
    fun hasDeferredCamera(): Boolean = pendingCameraStart

    @Synchronized
    fun onCameraRequested(enabled: Boolean): Boolean {
        if (!enabled || appInBackground) {
            pendingCameraStart = false
            return false
        }
        if (probePending || !initialConnectCompleted) {
            pendingCameraStart = true
            return true
        }
        pendingCameraStart = false
        return false
    }

    @Synchronized
    fun onNetworkProfileUpdated(
        mode: String,
        probePending: Boolean,
        consumeDeferredCamera: Boolean = true,
    ): ProfileUpdateAction {
        val prevLowBwAudio = shouldUseLowBwAudioProfile(this.effectiveMode, this.probePending)
        val prevSurvival = this.effectiveMode == EFFECTIVE_MODE_SURVIVAL
        val normalizedMode = normalizeEffectiveNetworkMode(mode)
        this.effectiveMode = normalizedMode
        this.probePending = probePending

        val newLowBwAudio = shouldUseLowBwAudioProfile(normalizedMode, probePending)
        val newSurvival = normalizedMode == EFFECTIVE_MODE_SURVIVAL
        val startDeferred = !appInBackground && initialConnectCompleted && pendingCameraStart && !probePending
        if (startDeferred && consumeDeferredCamera) {
            pendingCameraStart = false
        }
        return ProfileUpdateAction(
            effectiveMode = normalizedMode,
            probePending = probePending,
            useLowBwAudio = newLowBwAudio,
            isSurvival = newSurvival,
            audioProfileChanged = (newLowBwAudio != prevLowBwAudio),
            videoProfileChanged = (newSurvival != prevSurvival),
            startDeferredCamera = startDeferred,
        )
    }
}

/**
 * Tracks all active session coroutines (connect, profile updates, camera ops, reconnects, pollers)
 * so teardown can cancel and await them before releasing `Room`.
 */
internal class SessionJobTracker {
    private val lock = Any()
    private val jobs = LinkedHashSet<Job>()

    fun track(job: Job): Job {
        synchronized(lock) {
            if (!job.isCompleted) {
                jobs.add(job)
            }
        }
        job.invokeOnCompletion {
            synchronized(lock) {
                jobs.remove(job)
            }
        }
        return job
    }

    fun cancelAndDrain(): List<Job> {
        val snapshot = synchronized(lock) {
            val copy = jobs.toList()
            jobs.clear()
            copy
        }
        for (job in snapshot) {
            job.cancel()
        }
        return snapshot
    }

    fun activeCount(): Int = synchronized(lock) { jobs.size }
}

/**
 * Coordinates cancelling and awaiting session jobs plus acquiring `mediaPublishMutex` (with
 * bounded timeouts) before invoking `disconnectRoom` and `releaseRoom`.
 */
internal suspend fun cleanupRoomWithSessionSync(
    drainedJobs: List<Job>,
    mediaPublishMutex: Mutex,
    joinTimeoutMs: Long = 1_500L,
    mutexTimeoutMs: Long = 1_000L,
    disconnectRoom: () -> Unit,
    releaseRoom: () -> Unit,
) {
    for (job in drainedJobs) {
        job.cancel()
    }
    if (drainedJobs.isNotEmpty()) {
        withTimeoutOrNull(joinTimeoutMs) {
            drainedJobs.joinAll()
        }
    }
    val locked = withTimeoutOrNull(mutexTimeoutMs) {
        mediaPublishMutex.withLock {
            disconnectRoom()
            releaseRoom()
        }
        true
    } ?: false
    if (!locked) {
        disconnectRoom()
        releaseRoom()
    }
}

internal const val MAX_INCOMING_DATA_PACKET_BYTES: Int = 2048

/**
 * Validates an incoming LiveKit DataChannel packet and packs it into an exact-capacity
 * direct `ByteBuffer` matching Rust's `GetDirectBufferCapacity` JNI contract.
 */
internal fun prepareIncomingDataPacket(
    sessionId: Long,
    senderUuid: String?,
    topic: String?,
    data: ByteArray?,
): ByteBuffer? {
    if (sessionId <= 0L) return null
    if (senderUuid.isNullOrBlank() || topic.isNullOrBlank()) return null
    if (data == null || data.isEmpty() || data.size > MAX_INCOMING_DATA_PACKET_BYTES) return null
    val directBuf = ByteBuffer.allocateDirect(data.size)
    directBuf.put(data)
    directBuf.flip()
    return directBuf
}

internal fun parseDestinationIdentitiesJson(json: String): List<String> {
    if (json.isBlank()) return emptyList()
    val trimmed = json.trim()
    if (!trimmed.startsWith("[")) return emptyList()
    val wrapped = MiniJson.parseObject("{\"d\":$trimmed}") ?: return emptyList()
    val arr = wrapped["d"] as? List<*> ?: return emptyList()
    val out = ArrayList<String>(arr.size)
    for (item in arr) {
        val s = (item as? String)?.trim()
        if (!s.isNullOrEmpty()) {
            out.add(s)
        }
    }
    return out
}

internal data class ParsedJoinRoomCommand(
    val callSessionId: Long,
    val url: String,
    val token: String,
    val localUserId: String,
    val withVideo: Boolean,
    val camera: String,
    val audioOutput: String?,
    val micMuted: Boolean,
    val deafened: Boolean,
    val desiredWebRtcNs: Boolean,
    val playoutVolumes: ParsedPlayoutVolumes,
    val effectiveMode: String = EFFECTIVE_MODE_NORMAL,
    val probePending: Boolean = false,
)

/**
 * Minimal pure-Kotlin JSON parser so `parseJoinRoomCommand` and `parsePlayoutVolumes` are 100%
 * JVM unit-testable without Android `org.json` stubs.
 */
internal object MiniJson {
    fun parseObject(input: String): Map<String, Any?>? {
        if (input.isBlank()) return null
        val p = Parser(input)
        val value = p.parseValue() ?: return null
        p.skipWs()
        if (p.pos != input.length) return null
        @Suppress("UNCHECKED_CAST")
        return value as? Map<String, Any?>
    }

    private class Parser(private val s: String) {
        var pos: Int = 0

        fun skipWs() {
            while (pos < s.length && s[pos].isWhitespace()) pos++
        }

        fun parseValue(): Any? {
            skipWs()
            if (pos >= s.length) return null
            return when (s[pos]) {
                '{' -> parseObj()
                '[' -> parseArr()
                '"' -> parseStr()
                't', 'f' -> parseBool()
                'n' -> parseNull()
                '-', in '0'..'9' -> parseNum()
                else -> null
            }
        }

        private fun parseObj(): Map<String, Any?>? {
            pos++ // '{'
            skipWs()
            val map = LinkedHashMap<String, Any?>()
            if (pos < s.length && s[pos] == '}') {
                pos++
                return map
            }
            while (pos < s.length) {
                skipWs()
                if (pos >= s.length || s[pos] != '"') return null
                val key = parseStr() ?: return null
                skipWs()
                if (pos >= s.length || s[pos] != ':') return null
                pos++
                val hasVal = run {
                    skipWs()
                    pos < s.length
                }
                if (!hasVal) return null
                val v = if (s.startsWith("null", pos)) {
                    parseNull()
                    null
                } else {
                    parseValue() ?: return null
                }
                map[key] = v
                skipWs()
                if (pos >= s.length) return null
                when (s[pos]) {
                    ',' -> pos++
                    '}' -> {
                        pos++
                        return map
                    }
                    else -> return null
                }
            }
            return null
        }

        private fun parseArr(): List<Any?>? {
            pos++ // '['
            skipWs()
            val list = ArrayList<Any?>()
            if (pos < s.length && s[pos] == ']') {
                pos++
                return list
            }
            while (pos < s.length) {
                skipWs()
                if (pos >= s.length) return null
                val v = if (s.startsWith("null", pos)) {
                    parseNull()
                    null
                } else {
                    parseValue() ?: return null
                }
                list.add(v)
                skipWs()
                if (pos >= s.length) return null
                when (s[pos]) {
                    ',' -> pos++
                    ']' -> {
                        pos++
                        return list
                    }
                    else -> return null
                }
            }
            return null
        }

        private fun parseStr(): String? {
            if (pos >= s.length || s[pos] != '"') return null
            pos++
            val sb = StringBuilder()
            while (pos < s.length) {
                val ch = s[pos++]
                when (ch) {
                    '"' -> return sb.toString()
                    '\\' -> {
                        if (pos >= s.length) return null
                        when (val esc = s[pos++]) {
                            '"', '\\', '/' -> sb.append(esc)
                            'b' -> sb.append('\b')
                            'f' -> sb.append('\u000C')
                            'n' -> sb.append('\n')
                            'r' -> sb.append('\r')
                            't' -> sb.append('\t')
                            'u' -> {
                                if (pos + 4 > s.length) return null
                                val code = s.substring(pos, pos + 4).toIntOrNull(16) ?: return null
                                sb.append(code.toChar())
                                pos += 4
                            }
                            else -> return null
                        }
                    }
                    else -> sb.append(ch)
                }
            }
            return null
        }

        private fun parseBool(): Boolean? = when {
            s.startsWith("true", pos) -> {
                pos += 4
                true
            }
            s.startsWith("false", pos) -> {
                pos += 5
                false
            }
            else -> null
        }

        private fun parseNull(): Any? {
            if (!s.startsWith("null", pos)) return null
            pos += 4
            return null
        }

        private fun parseNum(): Number? {
            val start = pos
            if (s[pos] == '-') pos++
            var hasDigits = false
            while (pos < s.length && s[pos] in '0'..'9') {
                pos++
                hasDigits = true
            }
            if (!hasDigits) return null
            var isFloat = false
            if (pos < s.length && s[pos] == '.') {
                isFloat = true
                pos++
                while (pos < s.length && s[pos] in '0'..'9') pos++
            }
            if (pos < s.length && (s[pos] == 'e' || s[pos] == 'E')) {
                isFloat = true
                pos++
                if (pos < s.length && (s[pos] == '+' || s[pos] == '-')) pos++
                while (pos < s.length && s[pos] in '0'..'9') pos++
            }
            val token = s.substring(start, pos)
            return if (isFloat) token.toDoubleOrNull() else token.toLongOrNull() ?: token.toDoubleOrNull()
        }
    }
}

internal fun parsePlayoutVolumesFromMap(map: Map<String, Any?>?): ParsedPlayoutVolumes? {
    if (map == null) return null
    val deafened = map["deafened"] as? Boolean ?: false
    val audioFocusMuted = map["audio_focus_muted"] as? Boolean ?: false
    val master = (map["master_volume"] as? Number)?.toFloat()?.takeIf { it.isFinite() } ?: 1.0f
    val peerVolumes = parseVolumePairs(map["peer_volumes"] as? List<*>)
    val screenVolumes = parseVolumePairs(map["screen_volumes"] as? List<*>)
    return ParsedPlayoutVolumes(
        deafened = deafened,
        audioFocusMuted = audioFocusMuted,
        masterVolume = master.coerceIn(0f, 4f),
        peerVolumes = peerVolumes,
        screenVolumes = screenVolumes,
    )
}

private fun parseVolumePairs(raw: List<*>?): Map<String, Float> {
    if (raw == null) return emptyMap()
    val out = HashMap<String, Float>(raw.size)
    for (entry in raw) {
        val pair = entry as? List<*> ?: continue
        if (pair.size < 2) continue
        val key = pair[0] as? String ?: continue
        val value = (pair[1] as? Number)?.toFloat()?.takeIf { it.isFinite() } ?: continue
        out[key] = value.coerceIn(0f, 4f)
    }
    return out
}

internal fun parsePlayoutVolumesJson(json: String): ParsedPlayoutVolumes? =
    parsePlayoutVolumesFromMap(MiniJson.parseObject(json))

internal fun parseJoinRoomCommandJson(json: String): ParsedJoinRoomCommand? {
    val map = MiniJson.parseObject(json) ?: return null
    val sessionId = (map["call_session_id"] as? Number)?.toLong() ?: return null
    if (sessionId <= 0L) return null
    val url = (map["url"] as? String)?.trim().orEmpty()
    val token = (map["token"] as? String)?.trim().orEmpty()
    if (url.isEmpty() || token.isEmpty()) return null
    val localUserId = (map["local_user_id"] as? String).orEmpty()
    val withVideo = map["with_video"] as? Boolean ?: false
    val camera = (map["camera"] as? String)?.ifBlank { "front" } ?: "front"
    val audioOutput = (map["audio_output"] as? String)?.takeIf { it.isNotBlank() }
    val micMuted = map["mic_muted"] as? Boolean ?: false
    val deafened = map["deafened"] as? Boolean ?: false
    val desiredWebRtcNs = map["desired_webrtc_ns"] as? Boolean ?: false
    val effectiveMode = normalizeEffectiveNetworkMode(map["effective_mode"] as? String)
    val probePending = map["probe_pending"] as? Boolean ?: false
    @Suppress("UNCHECKED_CAST")
    val volumes = parsePlayoutVolumesFromMap(map["playout_volumes"] as? Map<String, Any?>)
        ?: ParsedPlayoutVolumes(
            deafened = deafened,
            audioFocusMuted = false,
            masterVolume = 1.0f,
            peerVolumes = emptyMap(),
            screenVolumes = emptyMap(),
        )
    return ParsedJoinRoomCommand(
        callSessionId = sessionId,
        url = url,
        token = token,
        localUserId = localUserId,
        withVideo = withVideo,
        camera = camera,
        audioOutput = audioOutput,
        micMuted = micMuted,
        deafened = deafened,
        desiredWebRtcNs = desiredWebRtcNs,
        playoutVolumes = volumes,
        effectiveMode = effectiveMode,
        probePending = probePending,
    )
}

internal enum class DisconnectHandling {
    IgnoreStale,
    KeepRoomForReconnect,
    ReleaseRoom,
}

internal sealed class RefreshTokenDecision {
    data object IgnoreStale : RefreshTokenDecision()
    data object TokenCachedOnly : RefreshTokenDecision()
    data object AlreadyInFlight : RefreshTokenDecision()
    data class ReconnectNow(
        val callSessionId: Long,
        val url: String,
        val token: String,
    ) : RefreshTokenDecision()
}

/**
 * Pure JVM-testable state machine for `refresh_token`, network disconnects (without `Room.release`),
 * explicit `leave_room`, and stale `call_session_id` protection across `join -> leave -> join` races.
 */
internal class RefreshTokenStateMachine {
    private var activeSessionId: Long = 0L
    private var currentUrl: String = ""
    private var latestToken: String = ""
    private var connectionState: String = "disconnected"
    private var localLeaveRequested: Boolean = false
    private var reconnectInFlight: Boolean = false

    val sessionId: Long
        get() = activeSessionId

    val cachedToken: String
        get() = latestToken

    val isReconnectInFlight: Boolean
        get() = reconnectInFlight

    @Synchronized
    fun onJoinStarted(callSessionId: Long, url: String, token: String) {
        activeSessionId = callSessionId
        currentUrl = url
        latestToken = token
        connectionState = "reconnecting"
        localLeaveRequested = false
        reconnectInFlight = false
    }

    @Synchronized
    fun onRoomConnected(callSessionId: Long): Boolean {
        if (callSessionId <= 0L || callSessionId != activeSessionId || localLeaveRequested) {
            return false
        }
        connectionState = "connected"
        reconnectInFlight = false
        return true
    }

    @Synchronized
    fun onRoomReconnecting(callSessionId: Long): Boolean {
        if (callSessionId <= 0L || callSessionId != activeSessionId || localLeaveRequested) {
            return false
        }
        connectionState = "reconnecting"
        return true
    }

    @Synchronized
    fun onRoomDisconnected(callSessionId: Long, isLocalLeave: Boolean): DisconnectHandling {
        if (callSessionId <= 0L || callSessionId != activeSessionId) {
            return DisconnectHandling.IgnoreStale
        }
        connectionState = "disconnected"
        reconnectInFlight = false
        return if (isLocalLeave || localLeaveRequested) {
            DisconnectHandling.ReleaseRoom
        } else {
            DisconnectHandling.KeepRoomForReconnect
        }
    }

    @Synchronized
    fun onRefreshToken(
        callSessionId: Long,
        url: String,
        token: String,
        reportedState: String,
    ): RefreshTokenDecision {
        if (callSessionId <= 0L || callSessionId != activeSessionId || localLeaveRequested) {
            return RefreshTokenDecision.IgnoreStale
        }
        if (url.isNotBlank()) {
            currentUrl = url
        }
        if (token.isNotBlank()) {
            latestToken = token
        }
        val effectiveDisconnected =
            connectionState == "disconnected" || reportedState == "disconnected"
        if (!effectiveDisconnected) {
            return RefreshTokenDecision.TokenCachedOnly
        }
        if (reconnectInFlight) {
            return RefreshTokenDecision.AlreadyInFlight
        }
        reconnectInFlight = true
        return RefreshTokenDecision.ReconnectNow(
            callSessionId = callSessionId,
            url = currentUrl,
            token = latestToken,
        )
    }

    @Synchronized
    fun onReconnectFinished(callSessionId: Long, success: Boolean): Boolean {
        if (callSessionId <= 0L || callSessionId != activeSessionId) {
            return false
        }
        reconnectInFlight = false
        if (success && !localLeaveRequested) {
            connectionState = "connected"
        }
        return !localLeaveRequested
    }

    @Synchronized
    fun onLeaveRequested(callSessionId: Long): Boolean {
        if (callSessionId <= 0L || callSessionId != activeSessionId) {
            return false
        }
        localLeaveRequested = true
        reconnectInFlight = false
        connectionState = "disconnected"
        return true
    }

    @Synchronized
    fun clearSessionIfMatches(callSessionId: Long) {
        if (activeSessionId == callSessionId) {
            activeSessionId = 0L
            currentUrl = ""
            latestToken = ""
            connectionState = "disconnected"
            localLeaveRequested = false
            reconnectInFlight = false
        }
    }
}

internal const val AUDIO_FOCUS_STATE_GAINED = "gained"

internal fun mapAudioFocusChangeToState(focusChange: Int): String? = when (focusChange) {
    AudioManager.AUDIOFOCUS_GAIN,
    AudioManager.AUDIOFOCUS_GAIN_TRANSIENT,
    AudioManager.AUDIOFOCUS_GAIN_TRANSIENT_MAY_DUCK,
    AudioManager.AUDIOFOCUS_GAIN_TRANSIENT_EXCLUSIVE,
    -> AUDIO_FOCUS_STATE_GAINED
    AudioManager.AUDIOFOCUS_LOSS_TRANSIENT,
    AudioManager.AUDIOFOCUS_LOSS_TRANSIENT_CAN_DUCK,
    -> "lost_transient"
    AudioManager.AUDIOFOCUS_LOSS -> "lost"
    else -> null
}

internal fun serializeAudioFocusChangedEventJson(state: String): String =
    "{\"type\":\"audio_focus_changed\",\"state\":\"$state\"}"

internal fun resetPlayoutAudioFocus(volumes: ParsedPlayoutVolumes): ParsedPlayoutVolumes =
    if (volumes.audioFocusMuted) volumes.copy(audioFocusMuted = false) else volumes

internal fun shouldStopFgsAfterLeave(activeSessionId: Long): Boolean = activeSessionId == 0L

internal fun shouldMutateCameraStateForSession(
    activeSessionId: Long,
    callSessionId: Long,
): Boolean = callSessionId > 0L && activeSessionId == callSessionId

internal fun executeRefreshTokenReconnect(
    refreshMachine: RefreshTokenStateMachine,
    decision: RefreshTokenDecision.ReconnectNow,
    isSessionActive: (Long) -> Boolean,
    hasRoom: Boolean,
    connectAndRepublish: () -> Unit,
    onError: (String) -> Unit,
) {
    if (!hasRoom) {
        refreshMachine.onReconnectFinished(decision.callSessionId, false)
        if (isSessionActive(decision.callSessionId)) {
            throw IllegalStateException("Active room is unavailable for reconnect")
        }
        return
    }
    var ok = false
    try {
        if (!isSessionActive(decision.callSessionId)) return
        connectAndRepublish()
        if (!isSessionActive(decision.callSessionId)) return
        ok = true
    } catch (e: Exception) {
        if (isSessionActive(decision.callSessionId)) {
            val message = e.message ?: "Reconnect failed"
            onError(message)
            throw IllegalStateException(message, e)
        }
    } finally {
        refreshMachine.onReconnectFinished(decision.callSessionId, ok)
    }
}

/**
 * Pure JVM-testable YUV I420 frame sizing, validation, and tight-plane packing (`O3`).
 */
internal object VideoFramePacker {
    const val MAX_DIM_GRID = 1280
    const val MAX_DIM_SCREEN_SHARE = 1920

    const val SLOT_LOCAL_PREVIEW = 0
    const val SLOT_REMOTE = 1
    const val SLOT_REMOTE_SCREEN = 3

    const val COLOR_SPACE_BT601_LIMITED = 0
    const val COLOR_SPACE_BT709_LIMITED = 1

    fun computeScaledDimensions(srcWidth: Int, srcHeight: Int, maxDim: Int): Pair<Int, Int>? {
        if (srcWidth <= 0 || srcHeight <= 0 || maxDim <= 0) return null
        if (srcWidth <= maxDim && srcHeight <= maxDim) {
            return srcWidth to srcHeight
        }
        val scale = maxDim.toDouble() / maxOf(srcWidth, srcHeight).toDouble()
        val dstW = (srcWidth * scale).roundToInt().coerceIn(1, maxDim)
        val dstH = (srcHeight * scale).roundToInt().coerceIn(1, maxDim)
        return dstW to dstH
    }

    fun expectedI420ByteLength(width: Int, height: Int): Int {
        if (width <= 0 || height <= 0) return 0
        val yLen = width.toLong() * height.toLong()
        val uvW = (width + 1) / 2
        val uvH = (height + 1) / 2
        val uvLen = uvW.toLong() * uvH.toLong()
        val total = yLen + 2L * uvLen
        return if (total > Int.MAX_VALUE) 0 else total.toInt()
    }

    fun normalizeRotationDeg(rotationDeg: Int): Int {
        val norm = ((rotationDeg % 360) + 360) % 360
        return when (norm) {
            0, 90, 180, 270 -> norm
            else -> 0
        }
    }

    fun selectYuvColorSpace(width: Int, height: Int): Int =
        if (maxOf(width, height) >= 1280) COLOR_SPACE_BT709_LIMITED else COLOR_SPACE_BT601_LIMITED

    /**
     * Packs potentially strided Y, U, V planes into a tightly packed I420 `DirectByteBuffer`
     * (`Y` of `w * h`, `U` of `ceil(w/2) * ceil(h/2)`, `V` of `ceil(w/2) * ceil(h/2)`).
     * Never panics on invalid dimensions, odd sizes, short buffers, or invalid strides.
     */
    fun packI420Planes(
        width: Int,
        height: Int,
        dataY: ByteBuffer,
        strideY: Int,
        dataU: ByteBuffer,
        strideU: Int,
        dataV: ByteBuffer,
        strideV: Int,
        dst: ByteBuffer,
    ): Boolean {
        if (width <= 0 || height <= 0) return false
        val uvW = (width + 1) / 2
        val uvH = (height + 1) / 2
        if (strideY < width || strideU < uvW || strideV < uvW) return false
        val total = expectedI420ByteLength(width, height)
        if (total <= 0 || dst.capacity() < total) return false

        val minY = (height - 1).toLong() * strideY.toLong() + width.toLong()
        val minU = (uvH - 1).toLong() * strideU.toLong() + uvW.toLong()
        val minV = (uvH - 1).toLong() * strideV.toLong() + uvW.toLong()
        if (dataY.capacity().toLong() < minY ||
            dataU.capacity().toLong() < minU ||
            dataV.capacity().toLong() < minV
        ) {
            return false
        }

        dst.clear()
        copyPlane(dataY, strideY, width, height, dst)
        copyPlane(dataU, strideU, uvW, uvH, dst)
        copyPlane(dataV, strideV, uvW, uvH, dst)
        dst.flip()
        return dst.limit() == total
    }

    private fun copyPlane(
        src: ByteBuffer,
        stride: Int,
        rowWidth: Int,
        rows: Int,
        dst: ByteBuffer,
    ) {
        val dup = src.duplicate()
        if (stride == rowWidth) {
            dup.position(0)
            dup.limit(rowWidth * rows)
            dst.put(dup)
            return
        }
        for (row in 0 until rows) {
            val start = row * stride
            dup.limit(start + rowWidth)
            dup.position(start)
            dst.put(dup)
        }
    }
}

/**
 * Ping-pong pair of `DirectByteBuffer`s for one video slot to avoid per-frame allocations.
 */
internal class PingPongDirectBuffers {
    private var slotA: ByteBuffer? = null
    private var slotB: ByteBuffer? = null
    private var useA: Boolean = true

    @Synchronized
    fun acquire(requiredBytes: Int): ByteBuffer? {
        if (requiredBytes <= 0) return null
        val current = if (useA) slotA else slotB
        val buf = if (current != null && current.capacity() == requiredBytes) {
            current
        } else {
            ByteBuffer.allocateDirect(requiredBytes)
        }
        if (useA) {
            slotA = buf
        } else {
            slotB = buf
        }
        useA = !useA
        buf.clear()
        return buf
    }
}

internal data class RtcQualitySnapshot(
    val rttMs: Int,
    val jitterMs: Int,
    val lossPct: Float,
    val transport: String,
    val availableIncomingBitrateKbps: Int? = null,
    val totalBytesReceived: Long = 0L,
    val bytesReceivedDelta: Long? = null,
    val totalPacketsLost: Long = 0L,
    val totalPacketsReceived: Long = 0L,
    val hasInboundRtp: Boolean = false,
)

private data class CandidatePairStats(
    val rttMs: Int? = null,
    val transport: String? = null,
    val availableIncomingBitrateKbps: Int? = null,
    val bytesReceived: Long? = null,
)

private fun extractCandidatePairStats(
    statsById: Map<String, Pair<String, Map<String, Any>>>,
): CandidatePairStats {
    var selectedMembers: Map<String, Any>? = null
    var selectedIsNominated = false
    var selectedHasRtt = false

    for ((_, entry) in statsById) {
        val (type, members) = entry
        if (type != "candidate-pair") continue
        val state = members["state"] as? String
        val nominated = members["nominated"] as? Boolean ?: false
        if (!nominated && state != "succeeded") continue

        val rttSec = (members["currentRoundTripTime"] as? Number)?.toDouble()
        val hasValidRtt = rttSec != null && rttSec.isFinite() && rttSec >= 0.0

        if (nominated) {
            selectedMembers = members
            selectedIsNominated = true
            selectedHasRtt = hasValidRtt
            if (state == "succeeded") break
        } else if (!selectedIsNominated && (selectedMembers == null || (!selectedHasRtt && hasValidRtt))) {
            selectedMembers = members
            selectedHasRtt = hasValidRtt
        }
    }

    val members = selectedMembers ?: return CandidatePairStats()

    val rttSec = (members["currentRoundTripTime"] as? Number)?.toDouble()
    val rttMs = if (rttSec != null && rttSec.isFinite() && rttSec >= 0.0) {
        (rttSec * 1000.0).roundToInt().coerceAtLeast(0)
    } else {
        null
    }

    val availBps = (members["availableIncomingBitrate"] as? Number)?.toDouble()
    val availableIncomingBitrateKbps = if (availBps != null && availBps.isFinite() && availBps >= 0.0) {
        (availBps / 1000.0).roundToInt().coerceAtLeast(0)
    } else {
        null
    }

    val bytesNum = (members["bytesReceived"] as? Number)?.toDouble()
    val bytesReceived = if (
        bytesNum != null &&
        bytesNum.isFinite() &&
        bytesNum >= 0.0 &&
        bytesNum <= Long.MAX_VALUE.toDouble()
    ) {
        bytesNum.toLong()
    } else {
        null
    }

    val localId = members["localCandidateId"] as? String
    val transport = if (localId != null) {
        val localCand = statsById[localId]?.second
        val candType = (localCand?.get("candidateType") as? String)?.lowercase()
        val proto = (localCand?.get("protocol") as? String)?.lowercase()
        when {
            candType == "relay" -> "relay"
            proto == "tcp" -> "tcp"
            else -> "udp"
        }
    } else {
        null
    }

    return CandidatePairStats(
        rttMs = rttMs,
        transport = transport,
        availableIncomingBitrateKbps = availableIncomingBitrateKbps,
        bytesReceived = bytesReceived,
    )
}

/**
 * Pure JVM-testable parser for WebRTC `RTCStatsReport` maps into `ConnectionQualityChanged` fields.
 *
 * `statsById` is the subscriber PeerConnection stats map (priority for `inbound-rtp`,
 * `availableIncomingBitrate`, and `candidate-pair.bytesReceived`). `publisherStatsById` is an
 * optional publisher PeerConnection stats map used strictly as a fallback for `rttMs`/`transport`
 * when no remote tracks are present or the subscriber pair lacks RTT.
 */
internal fun extractRtcQualityFromStatsMap(
    statsById: Map<String, Pair<String, Map<String, Any>>>,
    previousBytesReceived: Long? = null,
    elapsedMs: Long? = null,
    publisherStatsById: Map<String, Pair<String, Map<String, Any>>>? = null,
    previousPacketsLost: Long? = null,
    previousPacketsReceived: Long? = null,
): RtcQualitySnapshot? {
    val subPair = extractCandidatePairStats(statsById)
    val pubPair = if (publisherStatsById != null && (subPair.rttMs == null || subPair.transport == null)) {
        extractCandidatePairStats(publisherStatsById)
    } else {
        null
    }

    val finalRtt = subPair.rttMs ?: pubPair?.rttMs ?: return null
    val transport = subPair.transport ?: pubPair?.transport ?: "udp"
    val availableIncomingBitrateKbps = subPair.availableIncomingBitrateKbps

    var jitterMs = 0
    var packetsLost = 0L
    var packetsReceived = 0L
    var sawInboundRtp = false
    var inboundBytesReceived = 0L
    var sawInboundBytes = false

    for ((_, entry) in statsById) {
        val (type, members) = entry
        if (type == "inbound-rtp") {
            sawInboundRtp = true
            val jitterSec = (members["jitter"] as? Number)?.toDouble()
            if (jitterSec != null && jitterSec.isFinite() && jitterSec >= 0.0) {
                jitterMs = maxOf(jitterMs, (jitterSec * 1000.0).roundToInt())
            }
            val lost = (members["packetsLost"] as? Number)?.toLong() ?: 0L
            val recv = (members["packetsReceived"] as? Number)?.toLong() ?: 0L
            if (lost > 0L) packetsLost += lost
            if (recv > 0L) packetsReceived += recv

            val bytesNum = (members["bytesReceived"] as? Number)?.toDouble()
            if (bytesNum != null && bytesNum.isFinite() && bytesNum >= 0.0 &&
                bytesNum <= Long.MAX_VALUE.toDouble()
            ) {
                val bytes = bytesNum.toLong()
                inboundBytesReceived = if (Long.MAX_VALUE - inboundBytesReceived < bytes) {
                    Long.MAX_VALUE
                } else {
                    inboundBytesReceived + bytes
                }
                sawInboundBytes = true
            }
        }
    }

    // Use candidate-pair.bytesReceived alongside inbound-rtp.bytesReceived so querying a single
    // RemoteAudioTrack still reflects total subscriber PC incoming bytes when video is active.
    val pairBytes = subPair.bytesReceived
    val sawBytesReceived = sawInboundBytes || pairBytes != null
    val totalBytesReceived = when {
        sawInboundBytes && pairBytes != null -> maxOf(inboundBytesReceived, pairBytes)
        sawInboundBytes -> inboundBytesReceived
        pairBytes != null -> pairBytes
        else -> 0L
    }

    val bytesReceivedDelta = if (
        sawBytesReceived &&
        previousBytesReceived != null &&
        previousBytesReceived >= 0L &&
        totalBytesReceived >= previousBytesReceived
    ) {
        totalBytesReceived - previousBytesReceived
    } else {
        null
    }

    val effectiveBitrateKbps = availableIncomingBitrateKbps ?: if (
        bytesReceivedDelta != null &&
        elapsedMs != null &&
        elapsedMs > 0L
    ) {
        ((bytesReceivedDelta.toDouble() * 8.0) / elapsedMs.toDouble()).roundToInt().coerceAtLeast(0)
    } else {
        null
    }

    val lossPct = if (
        sawInboundRtp &&
        previousPacketsLost != null &&
        previousPacketsReceived != null &&
        previousPacketsLost >= 0L &&
        previousPacketsReceived >= 0L &&
        packetsLost >= previousPacketsLost &&
        packetsReceived >= previousPacketsReceived
    ) {
        val deltaLost = packetsLost - previousPacketsLost
        val deltaRecv = packetsReceived - previousPacketsReceived
        val deltaTotal = deltaLost + deltaRecv
        if (deltaTotal > 0L) {
            ((deltaLost.toDouble() / deltaTotal.toDouble()) * 100.0).toFloat().coerceIn(0f, 100f)
        } else {
            0f
        }
    } else {
        0f
    }

    return RtcQualitySnapshot(
        rttMs = finalRtt,
        jitterMs = jitterMs,
        lossPct = lossPct,
        transport = transport,
        availableIncomingBitrateKbps = effectiveBitrateKbps,
        totalBytesReceived = totalBytesReceived,
        bytesReceivedDelta = bytesReceivedDelta,
        totalPacketsLost = packetsLost,
        totalPacketsReceived = packetsReceived,
        hasInboundRtp = sawInboundRtp,
    )
}
