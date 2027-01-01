package dev.rudis.app

import android.app.Activity
import android.content.Context
import android.media.AudioManager
import android.util.Log
import com.twilio.audioswitch.AudioDevice
import io.livekit.android.AudioOptions
import io.livekit.android.ConnectOptions
import io.livekit.android.LiveKit
import io.livekit.android.LiveKitOverrides
import io.livekit.android.RoomOptions
import io.livekit.android.audio.AudioProcessorInterface
import io.livekit.android.audio.AudioProcessorOptions
import io.livekit.android.audio.AudioSwitchHandler
import io.livekit.android.events.RoomEvent
import io.livekit.android.events.collect
import io.livekit.android.room.Room
import io.livekit.android.room.track.CameraPosition
import io.livekit.android.room.track.LocalAudioTrack
import io.livekit.android.room.track.LocalAudioTrackOptions
import io.livekit.android.room.track.LocalVideoTrack
import io.livekit.android.room.track.LocalVideoTrackOptions
import io.livekit.android.room.track.RemoteAudioTrack
import io.livekit.android.room.track.RemoteVideoTrack
import io.livekit.android.room.track.Track
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.delay
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeout
import livekit.org.webrtc.RTCStatsReport
import livekit.org.webrtc.VideoFrame
import livekit.org.webrtc.VideoSink
import org.json.JSONArray
import org.json.JSONObject
import java.nio.ByteBuffer
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicLong

// ---- LiveKitBridge (lazy LiveKit 2.32.0 runtime + CallMediaDelegate + CallServiceController) ----

/**
 * Lazy LiveKit Android SDK (`2.32.0`) bridge owning Room lifecycle, `AudioSwitchHandler` +
 * `AudioFocus`, RT capture `AudioProcessorInterface`, out-of-band WebRTC NS polling, YUV I420
 * `VideoSink`s, `Track.getRTCStats()`, and `CallForegroundService` coordination.
 *
 * `LiveKit.create()` is strictly deferred until `joinRoom()` is called.
 */
class LiveKitBridge(
    private val appContext: Context,
    private val audioOutputObserver: AudioOutputObserver,
) : CallMediaDelegate, CallServiceController {

    companion object {
        private const val TAG = "LiveKitBridge"
        private const val NS_POLL_INTERVAL_MS = 250L
        private const val RTC_STATS_INTERVAL_MS = 2000L
        private const val RECONNECT_TIMEOUT_MS = 15_000L
    }

    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.IO)
    private val roomLock = Any()

    private val activeSessionId = AtomicLong(0L)
    private val refreshMachine = RefreshTokenStateMachine()

    @Volatile
    private var activeRoom: Room? = null

    @Volatile
    private var activeAudioHandler: AudioSwitchHandler? = null

    @Volatile
    private var latestVolumes: ParsedPlayoutVolumes = ParsedPlayoutVolumes(
        deafened = false,
        audioFocusMuted = false,
        masterVolume = 1.0f,
        peerVolumes = emptyMap(),
        screenVolumes = emptyMap(),
    )

    @Volatile
    private var desiredAudioOutputId: String? = null

    @Volatile
    private var cameraActive: Boolean = false

    @Volatile
    private var currentCameraFacing: CameraPosition = CameraPosition.FRONT

    @Volatile
    private var lastAppliedWebRtcNs: Boolean = false

    private var sessionJobs: MutableList<Job> = ArrayList()
    private val attachedSinks = ConcurrentHashMap<String, Pair<Track, VideoSink>>()
    private val slotBuffers = ConcurrentHashMap<String, PingPongDirectBuffers>()

    // ---- RT Capture AudioProcessorInterface ----

    private val captureAudioProcessor = object : AudioProcessorInterface {
        @Volatile
        private var sampleRateHz: Int = 48_000

        @Volatile
        private var numChannels: Int = 1

        private val loggedFormatOnce = AtomicBoolean(false)

        override fun isEnabled(): Boolean = true

        override fun getName(): String = "rudis_capture_processor"

        override fun initializeAudioProcessing(sampleRateHz: Int, numChannels: Int) {
            this.sampleRateHz = if (sampleRateHz > 0) sampleRateHz else 48_000
            this.numChannels = if (numChannels > 0) numChannels else 1
            loggedFormatOnce.set(false)
        }

        override fun resetAudioProcessing(newRate: Int) {
            if (newRate > 0) {
                this.sampleRateHz = newRate
            }
            loggedFormatOnce.set(false)
        }

        override fun processAudio(numBands: Int, numFrames: Int, buffer: ByteBuffer) {
            val sid = activeSessionId.get()
            if (sid <= 0L) return
            if (loggedFormatOnce.compareAndSet(false, true)) {
                Log.i(
                    TAG,
                    "Capture audio format: sampleRateHz=$sampleRateHz numChannels=$numChannels numBands=$numBands capacity=${buffer.capacity()} isDirect=${buffer.isDirect}",
                )
            }
            if (!buffer.isDirect || numFrames <= 0 || numBands <= 0) return
            // Always invoke Rust RT pipeline on any sampleRate/channels/bands (mute/deafen/VAD/gain/limiter);
            // FastEnhancer is gated inside Rust on 48 kHz single-band PCM. Never switch WebRTC NS here.
            NativeBridge.nativeAudioProcessFrame(
                sid,
                buffer,
                numFrames,
                sampleRateHz,
                numChannels,
                numBands,
            )
        }
    }

    private val audioFocusListener = AudioManager.OnAudioFocusChangeListener { focusChange ->
        val state = mapAudioFocusChangeToState(focusChange) ?: return@OnAudioFocusChangeListener
        emitAudioFocusChanged(state)
    }

    private val audioDeviceChangeListener: (List<AudioDevice>, AudioDevice?) -> Unit =
        { devices, selected ->
            val (canonical, activeId) = mapAudioSwitchDevicesToCanonical(devices, selected)
            val payload = serializeAudioOutputsChangedEvent(canonical, activeId)
                .toByteArray(Charsets.UTF_8)
            NativeBridge.nativeHostEvent(payload)
        }

    // ---- CallServiceController ----

    override fun startForCall(
        activity: Activity,
        chatId: String,
        withVideo: Boolean,
        acceptCallId: String?,
    ) {
        val result = CallForegroundService.tryStart(activity, withVideo = withVideo, muted = false)
        if (result is CallFgsStartResult.Unavailable) {
            throw SecurityException("CallForegroundService unavailable: ${result.reason}")
        }
    }

    override fun upgradeToCamera(activity: Activity) {
        CallForegroundService.upgradeToCameraOrThrow(activity)
    }

    override fun downgradeToMicrophone(context: Context) {
        CallForegroundService.downgradeToMicrophone(context)
    }

    override fun isCameraActive(): Boolean = cameraActive

    override fun stopCameraForBackground() {
        val sid = activeSessionId.get()
        if (sid <= 0L) {
            cameraActive = false
            return
        }
        cameraActive = false
        val room = activeRoom ?: return
        detachSinkByKey("local_preview")
        scope.launch {
            if (activeSessionId.get() != sid) return@launch
            try {
                room.localParticipant.setCameraEnabled(false)
            } catch (e: Exception) {
                Log.w(TAG, "stopCameraForBackground failed: $e")
            }
        }
    }

    // ---- CallMediaDelegate ----

    override fun listAudioOutputsJson(context: Context): String {
        val handler = activeAudioHandler
        if (activeSessionId.get() > 0L && handler != null) {
            val (canonical, _) = mapAudioSwitchDevicesToCanonical(
                handler.availableAudioDevices,
                handler.selectedAudioDevice,
            )
            if (canonical.isNotEmpty()) {
                return serializeAudioOutputsJson(canonical)
            }
        }
        // Strictly without touching LiveKit when outside a call.
        return audioOutputObserver.listAudioOutputsJson()
    }

    override fun joinRoom(context: Context, commandJson: String) {
        val cmd = parseJoinRoomCommandJson(commandJson)
            ?: throw IllegalArgumentException("Invalid joinRoom command JSON")

        val previousRoom: Room?
        val previousHandler: AudioSwitchHandler?
        synchronized(roomLock) {
            // Start foreground service inside roomLock so a concurrent leaveRoom cleanup
            // cannot observe activeSessionId == 0L and stop the newly started FGS.
            val fgsResult = CallForegroundService.tryStart(
                context = context,
                withVideo = cmd.withVideo,
                muted = cmd.micMuted,
            )
            if (fgsResult is CallFgsStartResult.Unavailable) {
                throw IllegalStateException("Unavailable: ${fgsResult.reason}")
            }
            cancelSessionJobsLocked()
            detachAllSinksLocked()
            previousRoom = activeRoom
            previousHandler = activeAudioHandler
            activeRoom = null
            activeAudioHandler = null
            cameraActive = false
            currentCameraFacing = if (cmd.camera == "back") CameraPosition.BACK else CameraPosition.FRONT
            latestVolumes = resetPlayoutAudioFocus(cmd.playoutVolumes)
            desiredAudioOutputId = validateAudioOutputId(cmd.audioOutput)
            lastAppliedWebRtcNs = cmd.desiredWebRtcNs
            activeSessionId.set(cmd.callSessionId)
            refreshMachine.onJoinStarted(cmd.callSessionId, cmd.url, cmd.token)
        }

        // Clear any stale audio_focus_muted state in Rust from a previous call before connecting.
        emitAudioFocusChanged(AUDIO_FOCUS_STATE_GAINED)

        // Release any stale previous room before creating the new one.
        cleanupRoomResources(previousRoom, previousHandler)

        val audioHandler = AudioSwitchHandler(appContext).apply {
            manageAudioFocus = true
            registerOnAudioFocusChangeListener(this@LiveKitBridge.audioFocusListener)
            registerAudioDeviceChangeListener(this@LiveKitBridge.audioDeviceChangeListener)
        }
        val overrides = LiveKitOverrides(
            audioOptions = AudioOptions(
                audioHandler = audioHandler,
                javaAudioDeviceModuleCustomizer = { builder ->
                    builder.setUseHardwareNoiseSuppressor(false)
                },
                audioProcessorOptions = AudioProcessorOptions(
                    capturePostProcessor = captureAudioProcessor,
                    capturePostBypass = false,
                ),
                disableAudioPrewarming = true,
            ),
        )
        val roomOptions = RoomOptions(
            adaptiveStream = true,
            dynacast = true,
            audioTrackCaptureDefaults = LocalAudioTrackOptions(
                noiseSuppression = cmd.desiredWebRtcNs,
                echoCancellation = true,
                autoGainControl = false,
            ),
            videoTrackCaptureDefaults = LocalVideoTrackOptions(
                position = currentCameraFacing,
            ),
        )

        val room = LiveKit.create(appContext, roomOptions, overrides)
        synchronized(roomLock) {
            if (activeSessionId.get() != cmd.callSessionId) {
                // Superseded by a newer join/leave before creation finished.
                cleanupRoomResources(room, audioHandler)
                return
            }
            activeRoom = room
            activeAudioHandler = audioHandler
            audioOutputObserver.setLiveCallActive(true)
            startSessionCoroutinesLocked(cmd.callSessionId, room)
        }

        scope.launch {
            connectAndPublishInitial(cmd, room, audioHandler)
        }
    }

    override fun refreshToken(
        context: Context,
        callSessionId: Long,
        url: String,
        token: String,
        state: String,
    ) {
        val decision = refreshMachine.onRefreshToken(callSessionId, url, token, state)
        when (decision) {
            RefreshTokenDecision.IgnoreStale,
            RefreshTokenDecision.TokenCachedOnly,
            RefreshTokenDecision.AlreadyInFlight,
            -> return
            is RefreshTokenDecision.ReconnectNow -> {
                val room = synchronized(roomLock) {
                    if (activeSessionId.get() == decision.callSessionId) activeRoom else null
                }
                executeRefreshTokenReconnect(
                    refreshMachine = refreshMachine,
                    decision = decision,
                    isSessionActive = { sid -> activeSessionId.get() == sid },
                    hasRoom = room != null,
                    connectAndRepublish = {
                        runBlocking(Dispatchers.IO) {
                            withTimeout(RECONNECT_TIMEOUT_MS) {
                                if (activeSessionId.get() != decision.callSessionId) return@withTimeout
                                room!!.connect(
                                    decision.url,
                                    decision.token,
                                    ConnectOptions(autoSubscribe = true),
                                )
                                if (activeSessionId.get() != decision.callSessionId) return@withTimeout
                                republishAfterReconnect(decision.callSessionId, room)
                            }
                        }
                    },
                    onError = { message ->
                        Log.w(TAG, "refreshToken reconnect failed: $message")
                        emitRoomEvent(
                            decision.callSessionId,
                            JSONObject()
                                .put("kind", "error")
                                .put("message", message),
                        )
                    },
                )
            }
        }
    }

    override fun leaveRoom(context: Context, callSessionId: Long) {
        val accepted = refreshMachine.onLeaveRequested(callSessionId)
        val roomToRelease: Room?
        val handlerToStop: AudioSwitchHandler?
        synchronized(roomLock) {
            if (!accepted && activeSessionId.get() != callSessionId) {
                // Still send leave_ack so Rust never stalls waiting 3s on an already-ended session.
                emitLeaveAck(callSessionId)
                return
            }
            cancelSessionJobsLocked()
            detachAllSinksLocked()
            roomToRelease = activeRoom
            handlerToStop = activeAudioHandler
            activeRoom = null
            activeAudioHandler = null
            cameraActive = false
            activeSessionId.compareAndSet(callSessionId, 0L)
            refreshMachine.clearSessionIfMatches(callSessionId)
            audioOutputObserver.setLiveCallActive(false)
        }

        // Reset Rust audio_focus_muted so leaving during AUDIOFOCUS_LOSS* never sticks to future calls.
        emitAudioFocusChanged(AUDIO_FOCUS_STATE_GAINED)

        scope.launch {
            cleanupRoomResources(roomToRelease, handlerToStop)
            synchronized(roomLock) {
                if (shouldStopFgsAfterLeave(activeSessionId.get())) {
                    CallForegroundService.stop(appContext)
                }
            }
            emitLeaveAck(callSessionId)
        }
    }

    override fun setMicMuted(context: Context, callSessionId: Long, muted: Boolean) {
        if (callSessionId <= 0L || activeSessionId.get() != callSessionId) return
        CallForegroundService.updateMuteState(appContext, muted)
    }

    override fun setCameraEnabled(
        context: Context,
        callSessionId: Long,
        enabled: Boolean,
        deviceId: String,
    ) {
        if (callSessionId <= 0L || activeSessionId.get() != callSessionId) return
        val room = synchronized(roomLock) {
            if (activeSessionId.get() == callSessionId) activeRoom else null
        } ?: return

        val targetPosition = if (deviceId == "back") CameraPosition.BACK else CameraPosition.FRONT
        scope.launch {
            if (activeSessionId.get() != callSessionId) return@launch
            try {
                if (enabled) {
                    val existing = room.localParticipant
                        .getTrackPublication(Track.Source.CAMERA)?.track as? LocalVideoTrack
                    if (cameraActive && existing != null && currentCameraFacing != targetPosition) {
                        existing.switchCamera(position = targetPosition)
                        if (activeSessionId.get() == callSessionId) {
                            currentCameraFacing = targetPosition
                        }
                        return@launch
                    }
                    room.localParticipant.videoTrackCaptureDefaults =
                        room.localParticipant.videoTrackCaptureDefaults.copy(position = targetPosition)
                    val ok = room.localParticipant.setCameraEnabled(true)
                    if (!shouldMutateCameraStateForSession(activeSessionId.get(), callSessionId)) return@launch
                    if (ok) {
                        currentCameraFacing = targetPosition
                        cameraActive = true
                        attachLocalCameraSink(callSessionId, room)
                    } else {
                        rollbackFailedCameraStart(callSessionId)
                    }
                } else {
                    cameraActive = false
                    detachSinkByKey("local_preview")
                    room.localParticipant.setCameraEnabled(false)
                    if (shouldMutateCameraStateForSession(activeSessionId.get(), callSessionId)) {
                        CallForegroundService.downgradeToMicrophone(appContext)
                    }
                }
            } catch (e: Exception) {
                Log.w(TAG, "setCameraEnabled($enabled) failed: $e")
                if (shouldMutateCameraStateForSession(activeSessionId.get(), callSessionId) &&
                    (!enabled || !cameraActive)
                ) {
                    if (enabled) {
                        rollbackFailedCameraStart(callSessionId)
                    } else {
                        cameraActive = false
                        CallForegroundService.downgradeToMicrophone(appContext)
                    }
                }
            }
        }
    }

    override fun switchCamera(context: Context, callSessionId: Long, deviceId: String) {
        if (callSessionId <= 0L || activeSessionId.get() != callSessionId) return
        val room = synchronized(roomLock) {
            if (activeSessionId.get() == callSessionId) activeRoom else null
        } ?: return

        val targetPosition = if (deviceId == "back") CameraPosition.BACK else CameraPosition.FRONT
        scope.launch {
            if (activeSessionId.get() != callSessionId) return@launch
            val track = room.localParticipant
                .getTrackPublication(Track.Source.CAMERA)?.track as? LocalVideoTrack
            if (track == null) {
                if (activeSessionId.get() == callSessionId) {
                    currentCameraFacing = targetPosition
                }
                return@launch
            }
            try {
                track.switchCamera(position = targetPosition)
                if (activeSessionId.get() == callSessionId) {
                    currentCameraFacing = targetPosition
                }
            } catch (e: Exception) {
                // Do not flip currentCameraFacing if switchCamera was rejected/failed.
                Log.w(TAG, "switchCamera($targetPosition) failed: $e")
            }
        }
    }

    override fun setAudioOutput(context: Context, deviceId: String?) {
        val normalized = validateAudioOutputId(deviceId)
        desiredAudioOutputId = normalized
        val handler = activeAudioHandler ?: return
        if (normalized == null) return
        val match = findAudioSwitchDeviceById(handler.availableAudioDevices, normalized) ?: return
        try {
            handler.selectDevice(match)
        } catch (e: Exception) {
            Log.w(TAG, "selectDevice($normalized) failed: $e")
        }
    }

    override fun setPlayoutVolumes(context: Context, callSessionId: Long, volumesJson: String) {
        if (callSessionId <= 0L || activeSessionId.get() != callSessionId) return
        val parsed = parsePlayoutVolumesJson(volumesJson) ?: return
        latestVolumes = parsed
        val room = synchronized(roomLock) {
            if (activeSessionId.get() == callSessionId) activeRoom else null
        } ?: return
        applyPlayoutVolumes(room, parsed)
    }

    // ---- Internal Room / Coroutine helpers ----

    private suspend fun connectAndPublishInitial(
        cmd: ParsedJoinRoomCommand,
        room: Room,
        audioHandler: AudioSwitchHandler,
    ) {
        try {
            if (activeSessionId.get() != cmd.callSessionId) return
            room.connect(cmd.url, cmd.token, ConnectOptions(autoSubscribe = true))
            if (activeSessionId.get() != cmd.callSessionId) return

            room.localParticipant.audioTrackCaptureDefaults = LocalAudioTrackOptions(
                noiseSuppression = cmd.desiredWebRtcNs,
                echoCancellation = true,
                autoGainControl = false,
            )
            room.localParticipant.setMicrophoneEnabled(true)
            if (activeSessionId.get() != cmd.callSessionId) return

            desiredAudioOutputId?.let { targetId ->
                findAudioSwitchDeviceById(audioHandler.availableAudioDevices, targetId)?.let { dev ->
                    try {
                        audioHandler.selectDevice(dev)
                    } catch (e: Exception) {
                        Log.w(TAG, "Initial selectDevice($targetId) failed: $e")
                    }
                }
            }

            applyPlayoutVolumes(room, latestVolumes)

            if (cmd.withVideo) {
                if (CallForegroundService.hasCameraPermission(appContext)) {
                    val ok = try {
                        room.localParticipant.setCameraEnabled(true)
                    } catch (e: Exception) {
                        if (e is CancellationException) throw e
                        Log.w(TAG, "Initial setCameraEnabled(true) failed: $e")
                        false
                    }
                    if (activeSessionId.get() == cmd.callSessionId) {
                        if (ok) {
                            cameraActive = true
                            attachLocalCameraSink(cmd.callSessionId, room)
                        } else {
                            rollbackFailedCameraStart(cmd.callSessionId)
                        }
                    }
                } else if (activeSessionId.get() == cmd.callSessionId) {
                    rollbackFailedCameraStart(cmd.callSessionId)
                }
            }

            if (refreshMachine.onRoomConnected(cmd.callSessionId)) {
                emitRoomEvent(cmd.callSessionId, JSONObject().put("kind", "connected"))
                pollRtcStatsOnce(cmd.callSessionId, room)
            }
        } catch (e: Exception) {
            if (e is CancellationException) throw e
            Log.w(TAG, "joinRoom connect failed: $e")
            handleConnectFailure(cmd.callSessionId, e.message ?: "Connection failed")
        }
    }

    private fun handleConnectFailure(callSessionId: Long, message: String) {
        if (activeSessionId.get() != callSessionId) return
        val handling = refreshMachine.onRoomDisconnected(callSessionId, isLocalLeave = false)
        if (handling != DisconnectHandling.KeepRoomForReconnect) return
        val reason = message.ifBlank { "Connection failed" }
        emitRoomEvent(
            callSessionId,
            JSONObject()
                .put("kind", "error")
                .put("message", reason),
        )
        emitRoomEvent(
            callSessionId,
            JSONObject()
                .put("kind", "disconnected")
                .put("reason", reason)
                .put("is_local_leave", false),
        )
    }

    private suspend fun republishAfterReconnect(callSessionId: Long, room: Room) {
        if (activeSessionId.get() != callSessionId) return
        val desiredNs = NativeBridge.nativeDesiredWebRtcNs()
        lastAppliedWebRtcNs = desiredNs
        room.localParticipant.audioTrackCaptureDefaults = LocalAudioTrackOptions(
            noiseSuppression = desiredNs,
            echoCancellation = true,
            autoGainControl = false,
        )
        room.localParticipant.setMicrophoneEnabled(true)
        if (activeSessionId.get() != callSessionId) return
        applyPlayoutVolumes(room, latestVolumes)
        if (cameraActive) {
            if (CallForegroundService.hasCameraPermission(appContext)) {
                val ok = try {
                    room.localParticipant.setCameraEnabled(true)
                } catch (e: Exception) {
                    if (e is CancellationException) throw e
                    Log.w(TAG, "Reconnect setCameraEnabled(true) failed: $e")
                    false
                }
                if (activeSessionId.get() == callSessionId) {
                    if (ok) {
                        attachLocalCameraSink(callSessionId, room)
                    } else {
                        rollbackFailedCameraStart(callSessionId)
                    }
                }
            } else if (activeSessionId.get() == callSessionId) {
                rollbackFailedCameraStart(callSessionId)
            }
        }
    }

    private fun startSessionCoroutinesLocked(callSessionId: Long, room: Room) {
        // 1. LiveKit RoomEvent collector
        sessionJobs += scope.launch {
            room.events.collect { event ->
                if (activeSessionId.get() != callSessionId) return@collect
                handleRoomEvent(callSessionId, room, event)
            }
        }

        // 2. Out-of-band WebRTC NS toggle observer (never called from RT audio thread)
        sessionJobs += scope.launch {
            while (isActive && activeSessionId.get() == callSessionId) {
                val desired = NativeBridge.nativeDesiredWebRtcNs()
                if (desired != lastAppliedWebRtcNs) {
                    lastAppliedWebRtcNs = desired
                    val options = LocalAudioTrackOptions(
                        noiseSuppression = desired,
                        echoCancellation = true,
                        autoGainControl = false,
                    )
                    room.localParticipant.audioTrackCaptureDefaults = options
                    val localAudio = room.localParticipant
                        .getTrackPublication(Track.Source.MICROPHONE)?.track as? LocalAudioTrack
                    if (localAudio != null) {
                        try {
                            localAudio.applyOptions(options)
                        } catch (e: Exception) {
                            Log.w(TAG, "applyOptions(noiseSuppression=$desired) failed: $e")
                        }
                    }
                }
                delay(NS_POLL_INTERVAL_MS)
            }
        }

        // 3. Periodic Track.getRTCStats() polling every 2 seconds
        sessionJobs += scope.launch {
            while (isActive && activeSessionId.get() == callSessionId) {
                delay(RTC_STATS_INTERVAL_MS)
                if (activeSessionId.get() != callSessionId) break
                if (room.state == Room.State.CONNECTED) {
                    pollRtcStatsOnce(callSessionId, room)
                }
            }
        }
    }

    private fun handleRoomEvent(callSessionId: Long, room: Room, event: RoomEvent) {
        when (event) {
            is RoomEvent.Connected -> {
                if (refreshMachine.onRoomConnected(callSessionId)) {
                    applyPlayoutVolumes(room, latestVolumes)
                    emitRoomEvent(callSessionId, JSONObject().put("kind", "connected"))
                }
            }
            is RoomEvent.Reconnecting -> {
                if (refreshMachine.onRoomReconnecting(callSessionId)) {
                    emitRoomEvent(callSessionId, JSONObject().put("kind", "reconnecting"))
                }
            }
            is RoomEvent.Reconnected -> {
                if (refreshMachine.onRoomConnected(callSessionId)) {
                    applyPlayoutVolumes(room, latestVolumes)
                    emitRoomEvent(callSessionId, JSONObject().put("kind", "reconnected"))
                }
            }
            is RoomEvent.Disconnected -> {
                val handling = refreshMachine.onRoomDisconnected(callSessionId, isLocalLeave = false)
                if (handling == DisconnectHandling.IgnoreStale) return
                // Never call room.release() on network Disconnected: preserve Room for refresh_token reconnect.
                val reason = event.reason?.name?.lowercase()
                    ?: event.error?.message
                    ?: "disconnected"
                emitRoomEvent(
                    callSessionId,
                    JSONObject()
                        .put("kind", "disconnected")
                        .put("reason", reason)
                        .put("is_local_leave", handling == DisconnectHandling.ReleaseRoom),
                )
            }
            is RoomEvent.FailedToConnect -> {
                handleConnectFailure(
                    callSessionId,
                    event.error.message ?: "Failed to connect",
                )
            }
            is RoomEvent.ActiveSpeakersChanged -> {
                val arr = JSONArray()
                for (speaker in event.speakers) {
                    val id = speaker.identity?.value
                    if (!id.isNullOrBlank()) {
                        arr.put(id)
                    }
                }
                emitRoomEvent(
                    callSessionId,
                    JSONObject()
                        .put("kind", "active_speakers_changed")
                        .put("identities", arr),
                )
            }
            is RoomEvent.TrackSubscribed -> {
                val identity = event.participant.identity?.value ?: return
                val source = event.publication.source
                when (val track = event.track) {
                    is RemoteAudioTrack -> {
                        applyPlayoutVolumes(room, latestVolumes)
                        if (source == Track.Source.SCREEN_SHARE_AUDIO) {
                            emitRoomEvent(
                                callSessionId,
                                JSONObject()
                                    .put("kind", "remote_screen_audio_changed")
                                    .put("identity", identity)
                                    .put("active", true),
                            )
                        }
                    }
                    is RemoteVideoTrack -> {
                        val isScreen = source == Track.Source.SCREEN_SHARE
                        val slotKind = if (isScreen) {
                            VideoFramePacker.SLOT_REMOTE_SCREEN
                        } else {
                            VideoFramePacker.SLOT_REMOTE
                        }
                        val maxDim = if (isScreen) {
                            VideoFramePacker.MAX_DIM_SCREEN_SHARE
                        } else {
                            VideoFramePacker.MAX_DIM_GRID
                        }
                        val sinkKey = "remote:${slotKind}:$identity"
                        attachVideoSink(
                            key = sinkKey,
                            track = track,
                            sessionId = callSessionId,
                            slotKind = slotKind,
                            peerUuid = identity,
                            maxDim = maxDim,
                            mirrorProvider = { false },
                        )
                        if (isScreen) {
                            val dims = event.publication.dimensions
                            emitRoomEvent(
                                callSessionId,
                                JSONObject()
                                    .put("kind", "remote_screen_share_changed")
                                    .put("identity", identity)
                                    .put("active", true)
                                    .put("width", dims?.width ?: 0)
                                    .put("height", dims?.height ?: 0)
                                    .put("fps", 0),
                            )
                        }
                    }
                }
                emitRoomEvent(
                    callSessionId,
                    JSONObject()
                        .put("kind", "track_subscribed")
                        .put("identity", identity),
                )
            }
            is RoomEvent.TrackUnsubscribed -> {
                val identity = event.participant.identity?.value ?: return
                val source = event.publications.source
                when (source) {
                    Track.Source.SCREEN_SHARE -> {
                        detachSinkByKey("remote:${VideoFramePacker.SLOT_REMOTE_SCREEN}:$identity")
                        emitRoomEvent(
                            callSessionId,
                            JSONObject()
                                .put("kind", "remote_screen_share_changed")
                                .put("identity", identity)
                                .put("active", false)
                                .put("width", 0)
                                .put("height", 0)
                                .put("fps", 0),
                        )
                    }
                    Track.Source.SCREEN_SHARE_AUDIO -> {
                        emitRoomEvent(
                            callSessionId,
                            JSONObject()
                                .put("kind", "remote_screen_audio_changed")
                                .put("identity", identity)
                                .put("active", false),
                        )
                    }
                    Track.Source.CAMERA -> {
                        detachSinkByKey("remote:${VideoFramePacker.SLOT_REMOTE}:$identity")
                    }
                    else -> Unit
                }
            }
            else -> Unit
        }
    }

    private fun applyPlayoutVolumes(room: Room, volumes: ParsedPlayoutVolumes) {
        val mutedAll = volumes.deafened || volumes.audioFocusMuted
        for (participant in room.remoteParticipants.values) {
            val identity = participant.identity?.value ?: continue
            for ((pub, track) in participant.audioTrackPublications) {
                val remoteAudio = track as? RemoteAudioTrack ?: continue
                val gain = if (mutedAll) {
                    0.0
                } else if (pub.source == Track.Source.SCREEN_SHARE_AUDIO) {
                    val base = volumes.screenVolumes[identity] ?: 1.0f
                    (base * volumes.masterVolume).toDouble().coerceIn(0.0, 4.0)
                } else {
                    val base = volumes.peerVolumes[identity] ?: 1.0f
                    (base * volumes.masterVolume).toDouble().coerceIn(0.0, 4.0)
                }
                try {
                    remoteAudio.setVolume(gain)
                } catch (e: Exception) {
                    Log.w(TAG, "RemoteAudioTrack.setVolume failed: $e")
                }
            }
        }
    }

    private suspend fun pollRtcStatsOnce(callSessionId: Long, room: Room) {
        val track: Track = room.localParticipant
            .getTrackPublication(Track.Source.MICROPHONE)?.track
            ?: room.remoteParticipants.values
                .asSequence()
                .flatMap { it.audioTrackPublications.asSequence() }
                .mapNotNull { it.second as? RemoteAudioTrack }
                .firstOrNull()
            ?: return

        val report: RTCStatsReport = try {
            track.getRTCStats() ?: return
        } catch (e: Exception) {
            Log.w(TAG, "Track.getRTCStats failed: $e")
            return
        }
        if (activeSessionId.get() != callSessionId) return

        val rawMap = HashMap<String, Pair<String, Map<String, Any>>>(report.statsMap.size)
        for ((id, stats) in report.statsMap) {
            rawMap[id] = stats.type to stats.members
        }
        val quality = extractRtcQualityFromStatsMap(rawMap) ?: return
        emitRoomEvent(
            callSessionId,
            JSONObject()
                .put("kind", "connection_quality_changed")
                .put("rtt_ms", quality.rttMs)
                .put("jitter_ms", quality.jitterMs)
                .put("loss_pct", quality.lossPct.toDouble())
                .put("transport", quality.transport),
        )
    }

    private fun attachLocalCameraSink(callSessionId: Long, room: Room) {
        val localVideo = room.localParticipant
            .getTrackPublication(Track.Source.CAMERA)?.track as? LocalVideoTrack
            ?: return
        attachVideoSink(
            key = "local_preview",
            track = localVideo,
            sessionId = callSessionId,
            slotKind = VideoFramePacker.SLOT_LOCAL_PREVIEW,
            peerUuid = null,
            maxDim = VideoFramePacker.MAX_DIM_GRID,
            mirrorProvider = { currentCameraFacing == CameraPosition.FRONT },
        )
    }

    private fun attachVideoSink(
        key: String,
        track: Track,
        sessionId: Long,
        slotKind: Int,
        peerUuid: String?,
        maxDim: Int,
        mirrorProvider: () -> Boolean,
    ) {
        detachSinkByKey(key)
        val buffers = slotBuffers.getOrPut(key) { PingPongDirectBuffers() }
        val sink = VideoSink { frame: VideoFrame ->
            if (activeSessionId.get() != sessionId) return@VideoSink
            val rawBuf = frame.buffer
            val target = VideoFramePacker.computeScaledDimensions(
                rawBuf.width,
                rawBuf.height,
                maxDim,
            ) ?: return@VideoSink

            val scaledBuf = if (target.first != rawBuf.width || target.second != rawBuf.height) {
                rawBuf.cropAndScale(
                    0,
                    0,
                    rawBuf.width,
                    rawBuf.height,
                    target.first,
                    target.second,
                )
            } else {
                null
            }

            var i420: VideoFrame.I420Buffer? = null
            try {
                i420 = (scaledBuf ?: rawBuf).toI420() ?: return@VideoSink
                val w = i420.width
                val h = i420.height
                val required = VideoFramePacker.expectedI420ByteLength(w, h)
                val direct = buffers.acquire(required) ?: return@VideoSink
                val packed = VideoFramePacker.packI420Planes(
                    width = w,
                    height = h,
                    dataY = i420.dataY,
                    strideY = i420.strideY,
                    dataU = i420.dataU,
                    strideU = i420.strideU,
                    dataV = i420.dataV,
                    strideV = i420.strideV,
                    dst = direct,
                )
                if (packed && activeSessionId.get() == sessionId) {
                    val rot = VideoFramePacker.normalizeRotationDeg(frame.rotation)
                    val colorSpace = VideoFramePacker.selectYuvColorSpace(w, h)
                    NativeBridge.nativeVideoFrameYuv(
                        sessionId,
                        slotKind,
                        peerUuid,
                        w,
                        h,
                        rot,
                        mirrorProvider(),
                        colorSpace,
                        direct,
                    )
                }
            } finally {
                i420?.release()
                scaledBuf?.release()
            }
        }

        when (track) {
            is LocalVideoTrack -> track.addRenderer(sink)
            is RemoteVideoTrack -> track.addRenderer(sink)
            else -> return
        }
        attachedSinks[key] = track to sink
    }

    private fun detachSinkByKey(key: String) {
        val removed = attachedSinks.remove(key) ?: return
        val (track, sink) = removed
        try {
            when (track) {
                is LocalVideoTrack -> track.removeRenderer(sink)
                is RemoteVideoTrack -> track.removeRenderer(sink)
            }
        } catch (e: Exception) {
            Log.w(TAG, "removeRenderer($key) failed: $e")
        }
    }

    private fun detachAllSinksLocked() {
        val keys = attachedSinks.keys.toList()
        for (key in keys) {
            detachSinkByKey(key)
        }
        slotBuffers.clear()
    }

    private fun cancelSessionJobsLocked() {
        for (job in sessionJobs) {
            job.cancel()
        }
        sessionJobs.clear()
    }

    private fun cleanupRoomResources(room: Room?, audioHandler: AudioSwitchHandler?) {
        try {
            audioHandler?.unregisterOnAudioFocusChangeListener(audioFocusListener)
            audioHandler?.unregisterAudioDeviceChangeListener(audioDeviceChangeListener)
        } catch (e: Exception) {
            Log.w(TAG, "audioHandler unregister failed: $e")
        }
        if (room != null) {
            try {
                room.disconnect()
            } catch (e: Exception) {
                Log.w(TAG, "room.disconnect failed: $e")
            }
            try {
                room.release()
            } catch (e: Exception) {
                Log.w(TAG, "room.release failed: $e")
            }
        }
    }

    private fun rollbackFailedCameraStart(callSessionId: Long) {
        if (!shouldMutateCameraStateForSession(activeSessionId.get(), callSessionId)) return
        cameraActive = false
        detachSinkByKey("local_preview")
        CallForegroundService.downgradeToMicrophone(appContext)
        emitCameraFailed(callSessionId)
    }

    private fun emitCameraFailed(callSessionId: Long) {
        if (activeSessionId.get() != callSessionId) return
        val payload = JSONObject()
            .put("type", "camera_failed")
            .put("call_session_id", callSessionId)
        NativeBridge.sendHostEventJson(payload)
    }

    private fun emitRoomEvent(callSessionId: Long, eventJson: JSONObject) {
        if (activeSessionId.get() != callSessionId) return
        val payload = JSONObject()
            .put("type", "room_event")
            .put("call_session_id", callSessionId)
            .put("event", eventJson)
        NativeBridge.sendHostEventJson(payload)
    }

    private fun emitLeaveAck(callSessionId: Long) {
        val payload = JSONObject()
            .put("type", "leave_ack")
            .put("call_session_id", callSessionId)
        NativeBridge.sendHostEventJson(payload)
    }

    private fun emitAudioFocusChanged(state: String) {
        val payload = JSONObject()
            .put("type", "audio_focus_changed")
            .put("state", state)
        NativeBridge.sendHostEventJson(payload)
    }
}
