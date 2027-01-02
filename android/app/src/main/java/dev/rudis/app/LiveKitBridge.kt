package dev.rudis.app

import android.app.Activity
import android.content.Context
import android.media.AudioManager
import android.os.Build
import android.os.SystemClock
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
import io.livekit.android.room.participant.AudioTrackPublishDefaults
import io.livekit.android.room.participant.BackupVideoCodec
import io.livekit.android.room.participant.Participant
import io.livekit.android.room.participant.RemoteParticipant
import io.livekit.android.room.participant.VideoTrackPublishDefaults
import io.livekit.android.room.track.CameraPosition
import io.livekit.android.room.track.DataPublishReliability
import io.livekit.android.room.track.LocalAudioTrack
import io.livekit.android.room.track.LocalAudioTrackOptions
import io.livekit.android.room.track.LocalVideoTrack
import io.livekit.android.room.track.LocalVideoTrackOptions
import io.livekit.android.room.track.RemoteAudioTrack
import io.livekit.android.room.track.RemoteTrackPublication
import io.livekit.android.room.track.RemoteVideoTrack
import io.livekit.android.room.track.Track
import io.livekit.android.room.track.TrackPublication
import io.livekit.android.room.track.VideoCaptureParameter
import io.livekit.android.room.track.VideoCodec
import io.livekit.android.room.track.VideoEncoding
import io.livekit.android.room.track.VideoPreset
import io.livekit.android.room.track.VideoQuality
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.delay
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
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
import java.util.concurrent.atomic.AtomicReference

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
        private const val NORMAL_SIMULCAST_LOW_WIDTH = 320
        private const val NORMAL_SIMULCAST_LOW_HEIGHT = 180
        private const val NORMAL_SIMULCAST_LOW_FPS = 8
        private const val NORMAL_SIMULCAST_LOW_BITRATE_BPS = 48_000
        private const val NORMAL_SIMULCAST_MID_WIDTH = 640
        private const val NORMAL_SIMULCAST_MID_HEIGHT = 360
        private const val NORMAL_SIMULCAST_MID_FPS = 30
        private const val NORMAL_SIMULCAST_MID_BITRATE_BPS = 300_000
        private const val NORMAL_SIMULCAST_HIGH_WIDTH = 1280
        private const val NORMAL_SIMULCAST_HIGH_HEIGHT = 720
        private const val NORMAL_SIMULCAST_HIGH_FPS = 30
        private const val NORMAL_SIMULCAST_HIGH_BITRATE_BPS = 1_200_000
        private const val SURVIVAL_VIDEO_WIDTH = 320
        private const val SURVIVAL_VIDEO_HEIGHT = 180
        private const val SURVIVAL_VIDEO_FPS = 6
        private const val SURVIVAL_VIDEO_BITRATE_BPS = 32_000

        private class CustomVideoPreset(
            override val capture: VideoCaptureParameter,
            override val encoding: VideoEncoding,
        ) : VideoPreset

        internal fun buildVideoTrackPublishDefaults(survival: Boolean): VideoTrackPublishDefaults =
            if (survival) {
                val survivalEncoding = VideoEncoding(
                    maxBitrate = SURVIVAL_VIDEO_BITRATE_BPS,
                    maxFps = SURVIVAL_VIDEO_FPS,
                )
                VideoTrackPublishDefaults(
                    videoEncoding = survivalEncoding,
                    simulcast = false,
                    videoCodec = VideoCodec.AV1.codecName,
                    backupCodec = BackupVideoCodec(
                        codec = VideoCodec.VP8.codecName,
                        encoding = survivalEncoding,
                        simulcast = false,
                    ),
                )
            } else {
                val normalHighEncoding = VideoEncoding(
                    maxBitrate = NORMAL_SIMULCAST_HIGH_BITRATE_BPS,
                    maxFps = NORMAL_SIMULCAST_HIGH_FPS,
                )
                VideoTrackPublishDefaults(
                    videoEncoding = normalHighEncoding,
                    simulcast = true,
                    videoCodec = VideoCodec.H264.codecName,
                    backupCodec = BackupVideoCodec(
                        codec = VideoCodec.VP8.codecName,
                        encoding = normalHighEncoding,
                        simulcast = true,
                    ),
                    simulcastLayers = listOf(
                        CustomVideoPreset(
                            capture = VideoCaptureParameter(
                                width = NORMAL_SIMULCAST_LOW_WIDTH,
                                height = NORMAL_SIMULCAST_LOW_HEIGHT,
                                maxFps = NORMAL_SIMULCAST_LOW_FPS,
                            ),
                            encoding = VideoEncoding(
                                maxBitrate = NORMAL_SIMULCAST_LOW_BITRATE_BPS,
                                maxFps = NORMAL_SIMULCAST_LOW_FPS,
                            ),
                        ),
                        CustomVideoPreset(
                            capture = VideoCaptureParameter(
                                width = NORMAL_SIMULCAST_MID_WIDTH,
                                height = NORMAL_SIMULCAST_MID_HEIGHT,
                                maxFps = NORMAL_SIMULCAST_MID_FPS,
                            ),
                            encoding = VideoEncoding(
                                maxBitrate = NORMAL_SIMULCAST_MID_BITRATE_BPS,
                                maxFps = NORMAL_SIMULCAST_MID_FPS,
                            ),
                        ),
                        CustomVideoPreset(
                            capture = VideoCaptureParameter(
                                width = NORMAL_SIMULCAST_HIGH_WIDTH,
                                height = NORMAL_SIMULCAST_HIGH_HEIGHT,
                                maxFps = NORMAL_SIMULCAST_HIGH_FPS,
                            ),
                            encoding = normalHighEncoding,
                        ),
                    ),
                )
            }

        internal fun buildVideoTrackCaptureDefaults(
            facing: CameraPosition,
            survival: Boolean,
        ): LocalVideoTrackOptions =
            if (survival) {
                LocalVideoTrackOptions(
                    position = facing,
                    captureParams = VideoCaptureParameter(
                        width = SURVIVAL_VIDEO_WIDTH,
                        height = SURVIVAL_VIDEO_HEIGHT,
                        maxFps = SURVIVAL_VIDEO_FPS,
                    ),
                )
            } else {
                LocalVideoTrackOptions(
                    position = facing,
                )
            }
    }

    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.IO)
    private val roomLock = Any()
    private val mediaPublishMutex = Mutex()

    private val activeSessionId = AtomicLong(0L)
    private val refreshMachine = RefreshTokenStateMachine()
    private val networkProfileState = CallNetworkProfileState()

    @Volatile
    private var appliedProfileSessionId: Long = 0L

    @Volatile
    private var appliedLowBwAudio: Boolean? = null

    @Volatile
    private var appliedSurvivalVideo: Boolean? = null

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
    private var cameraStarting: Boolean = false

    @Volatile
    private var currentCameraFacing: CameraPosition = CameraPosition.FRONT

    @Volatile
    private var lastAppliedWebRtcNs: Boolean = false

    @Volatile
    private var lastStatsBytesReceived: Long? = null

    @Volatile
    private var lastStatsElapsedMs: Long? = null

    @Volatile
    private var lastStatsPacketsLost: Long? = null

    @Volatile
    private var lastStatsPacketsReceived: Long? = null

    private val sessionJobTracker = SessionJobTracker()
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

    override fun isCameraActive(): Boolean =
        cameraActive || cameraStarting || networkProfileState.hasDeferredCamera()

    override fun onAppForegroundChanged(foreground: Boolean) {
        networkProfileState.onAppForegroundChanged(foreground)
    }

    override fun stopCameraForBackground() {
        val sid = activeSessionId.get()
        networkProfileState.onCameraRequested(false)
        cameraActive = false
        if (sid <= 0L) {
            return
        }
        detachSinkByKey("local_preview")
        launchSessionJob(sid) { room ->
            mediaPublishMutex.withLock {
                if (activeSessionId.get() != sid) return@withLock
                cameraActive = false
                detachSinkByKey("local_preview")
                if (!networkProfileState.isInitialConnectCompleted()) return@withLock
                try {
                    room.localParticipant.setCameraEnabled(false)
                } catch (e: Exception) {
                    if (e is CancellationException) throw e
                    Log.w(TAG, "stopCameraForBackground failed: $e")
                }
            }
        }
    }

    override fun onCameraFgsPromotionFailed() {
        handleCameraFgsPromotionFailed(
            activeSessionId = activeSessionId.get(),
            stopCamera = { stopCameraForBackground() },
            emitCameraFailed = { sid -> emitCameraFailed(sid) },
        )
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
        val previousJobs: List<Job>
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
            previousJobs = sessionJobTracker.cancelAndDrain()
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
            lastStatsBytesReceived = null
            lastStatsElapsedMs = null
            lastStatsPacketsLost = null
            lastStatsPacketsReceived = null
            appliedProfileSessionId = 0L
            appliedLowBwAudio = null
            appliedSurvivalVideo = null
            networkProfileState.onJoinStarted(cmd.effectiveMode, cmd.probePending, cmd.withVideo)
            activeSessionId.set(cmd.callSessionId)
            refreshMachine.onJoinStarted(cmd.callSessionId, cmd.url, cmd.token)
        }

        // Clear any stale audio_focus_muted state in Rust from a previous call before connecting.
        emitAudioFocusChanged(AUDIO_FOCUS_STATE_GAINED)

        // Release any stale previous room before creating the new one.
        if (previousRoom != null || previousHandler != null || previousJobs.isNotEmpty()) {
            runBlocking {
                cleanupRoomResources(previousRoom, previousHandler, previousJobs)
            }
        }

        val audioHandler = AudioSwitchHandler(appContext).apply {
            manageAudioFocus = true
            registerOnAudioFocusChangeListener(this@LiveKitBridge.audioFocusListener)
            registerAudioDeviceChangeListener(this@LiveKitBridge.audioDeviceChangeListener)
        }
        val overrides = LiveKitOverrides(
            audioOptions = AudioOptions(
                audioHandler = audioHandler,
                javaAudioDeviceModuleCustomizer = { builder ->
                    configureJavaAudioDeviceModule(
                        sdkInt = Build.VERSION.SDK_INT,
                        setUseHardwareNoiseSuppressor = { builder.setUseHardwareNoiseSuppressor(it) },
                        setUseLowLatency = { builder.setUseLowLatency(it) },
                    )
                },
                audioProcessorOptions = AudioProcessorOptions(
                    capturePostProcessor = captureAudioProcessor,
                    capturePostBypass = false,
                ),
                disableAudioPrewarming = true,
            ),
        )
        val initialLowBwAudio = networkProfileState.shouldUseLowBwAudio()
        val initialSurvival = networkProfileState.isSurvival()
        val roomOptions = RoomOptions(
            adaptiveStream = false,
            dynacast = true,
            audioTrackCaptureDefaults = LocalAudioTrackOptions(
                noiseSuppression = cmd.desiredWebRtcNs,
                echoCancellation = true,
                autoGainControl = false,
            ),
            videoTrackCaptureDefaults = buildVideoTrackCaptureDefaults(
                facing = currentCameraFacing,
                survival = initialSurvival,
            ),
            audioTrackPublishDefaults = buildAudioTrackPublishDefaults(initialLowBwAudio),
            videoTrackPublishDefaults = buildVideoTrackPublishDefaults(initialSurvival),
        )

        val room = LiveKit.create(appContext, roomOptions, overrides)
        var superseded = false
        synchronized(roomLock) {
            if (activeSessionId.get() != cmd.callSessionId) {
                // Superseded by a newer join/leave before creation finished.
                superseded = true
            } else {
                activeRoom = room
                activeAudioHandler = audioHandler
                audioOutputObserver.setLiveCallActive(true)
                startSessionCoroutinesLocked(cmd.callSessionId, room)
                sessionJobTracker.track(
                    scope.launch {
                        connectAndPublishInitial(cmd, room, audioHandler)
                    },
                )
            }
        }
        if (superseded) {
            scope.launch {
                cleanupRoomResources(room, audioHandler, emptyList())
            }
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
                val reconnectFailure = AtomicReference<Throwable?>(null)
                var reconnectJob: Job? = null
                val hasRoom = synchronized(roomLock) {
                    val room = if (activeSessionId.get() == decision.callSessionId) activeRoom else null
                    if (room != null) {
                        reconnectJob = sessionJobTracker.track(
                            scope.launch(start = CoroutineStart.LAZY) {
                                try {
                                    withTimeout(RECONNECT_TIMEOUT_MS) {
                                        if (activeSessionId.get() != decision.callSessionId) return@withTimeout
                                        val autoSubscribe = networkProfileState.shouldAutoSubscribe()
                                        room.connect(
                                            decision.url,
                                            decision.token,
                                            ConnectOptions(autoSubscribe = autoSubscribe),
                                        )
                                        if (activeSessionId.get() != decision.callSessionId) return@withTimeout
                                        republishAfterReconnect(decision.callSessionId, room)
                                    }
                                } catch (e: Throwable) {
                                    reconnectFailure.set(e)
                                    if (e is CancellationException) throw e
                                }
                            },
                        )
                        true
                    } else {
                        false
                    }
                }
                try {
                    executeRefreshTokenReconnect(
                        refreshMachine = refreshMachine,
                        decision = decision,
                        isSessionActive = { sid -> activeSessionId.get() == sid },
                        hasRoom = hasRoom,
                        connectAndRepublish = {
                            val job = reconnectJob ?: return@executeRefreshTokenReconnect
                            runBlocking {
                                job.start()
                                job.join()
                            }
                            val err = reconnectFailure.get()
                            if (err != null) {
                                if (err is Exception) {
                                    throw err
                                } else {
                                    throw IllegalStateException(err.message ?: "Reconnect failed", err)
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
                } finally {
                    reconnectJob?.let { if (!it.isCompleted) it.cancel() }
                }
            }
        }
    }

    override fun leaveRoom(context: Context, callSessionId: Long) {
        val accepted = refreshMachine.onLeaveRequested(callSessionId)
        val roomToRelease: Room?
        val handlerToStop: AudioSwitchHandler?
        val drainedJobs: List<Job>
        synchronized(roomLock) {
            if (!accepted && activeSessionId.get() != callSessionId) {
                // Still send leave_ack so Rust never stalls waiting 3s on an already-ended session.
                emitLeaveAck(callSessionId)
                return
            }
            drainedJobs = sessionJobTracker.cancelAndDrain()
            detachAllSinksLocked()
            roomToRelease = activeRoom
            handlerToStop = activeAudioHandler
            activeRoom = null
            activeAudioHandler = null
            cameraActive = false
            lastStatsBytesReceived = null
            lastStatsElapsedMs = null
            lastStatsPacketsLost = null
            lastStatsPacketsReceived = null
            appliedProfileSessionId = 0L
            appliedLowBwAudio = null
            appliedSurvivalVideo = null
            networkProfileState.reset()
            activeSessionId.compareAndSet(callSessionId, 0L)
            refreshMachine.clearSessionIfMatches(callSessionId)
            audioOutputObserver.setLiveCallActive(false)
        }

        // Reset Rust audio_focus_muted so leaving during AUDIOFOCUS_LOSS* never sticks to future calls.
        emitAudioFocusChanged(AUDIO_FOCUS_STATE_GAINED)

        scope.launch {
            cleanupRoomResources(roomToRelease, handlerToStop, drainedJobs)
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
        if (enabled && networkProfileState.isAppInBackground()) {
            networkProfileState.onCameraRequested(false)
            rollbackFailedCameraStart(callSessionId)
            return
        }

        val targetPosition = if (deviceId == "back") CameraPosition.BACK else CameraPosition.FRONT
        val deferredDuringProbe = networkProfileState.onCameraRequested(enabled)
        if (enabled && deferredDuringProbe) {
            currentCameraFacing = targetPosition
            return
        }
        launchSessionJob(callSessionId) { room ->
            mediaPublishMutex.withLock {
                if (activeSessionId.get() != callSessionId) return@withLock
                try {
                    if (enabled) {
                        if (networkProfileState.isAppInBackground()) {
                            networkProfileState.onCameraRequested(false)
                            rollbackFailedCameraStart(callSessionId)
                            return@withLock
                        }
                        val existing = room.localParticipant
                            .getTrackPublication(Track.Source.CAMERA)?.track as? LocalVideoTrack
                        if (cameraActive && existing != null) {
                            if (currentCameraFacing == targetPosition) {
                                return@withLock
                            }
                            existing.switchCamera(position = targetPosition)
                            if (activeSessionId.get() == callSessionId) {
                                currentCameraFacing = targetPosition
                            }
                            return@withLock
                        }
                        val survival = networkProfileState.isSurvival()
                        room.localParticipant.videoTrackPublishDefaults =
                            buildVideoTrackPublishDefaults(survival)
                        room.localParticipant.videoTrackCaptureDefaults =
                            buildVideoTrackCaptureDefaults(targetPosition, survival)
                        enableCameraWithBackgroundGuard(
                            isSessionActive = {
                                shouldMutateCameraStateForSession(activeSessionId.get(), callSessionId)
                            },
                            isAppInBackground = { networkProfileState.isAppInBackground() },
                            setCameraStarting = { starting -> cameraStarting = starting },
                            isCameraFgsUpgraded = { CallForegroundService.isDesiredWithVideo() },
                            upgradeCameraFgs = { CallForegroundService.upgradeToCameraOrThrow(appContext) },
                            enableCameraTrack = { room.localParticipant.setCameraEnabled(true) },
                            disableCameraTrack = { room.localParticipant.setCameraEnabled(false) },
                            onCameraEnabled = {
                                currentCameraFacing = targetPosition
                                cameraActive = true
                                appliedProfileSessionId = callSessionId
                                appliedSurvivalVideo = survival
                                attachLocalCameraSink(callSessionId, room)
                            },
                            onRollbackBackground = {
                                networkProfileState.onCameraRequested(false)
                                rollbackFailedCameraStart(callSessionId)
                            },
                            onRollbackFailed = {
                                rollbackFailedCameraStart(callSessionId)
                            },
                            onWarning = { msg -> Log.w(TAG, msg) },
                        )
                    } else {
                        cameraActive = false
                        detachSinkByKey("local_preview")
                        if (networkProfileState.isInitialConnectCompleted()) {
                            room.localParticipant.setCameraEnabled(false)
                        }
                        if (shouldMutateCameraStateForSession(activeSessionId.get(), callSessionId)) {
                            CallForegroundService.downgradeToMicrophone(appContext)
                        }
                    }
                } catch (e: Exception) {
                    if (e is CancellationException) throw e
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
    }

    override fun switchCamera(context: Context, callSessionId: Long, deviceId: String) {
        if (callSessionId <= 0L || activeSessionId.get() != callSessionId) return
        val targetPosition = if (deviceId == "back") CameraPosition.BACK else CameraPosition.FRONT
        launchSessionJob(callSessionId) { room ->
            switchCameraWithSync(
                mediaPublishMutex = mediaPublishMutex,
                isSessionActive = {
                    shouldMutateCameraStateForSession(activeSessionId.get(), callSessionId)
                },
                isInitialConnectCompleted = { networkProfileState.isInitialConnectCompleted() },
                isCameraActive = { cameraActive },
                getLiveCameraTrack = {
                    room.localParticipant
                        .getTrackPublication(Track.Source.CAMERA)?.track as? LocalVideoTrack
                },
                switchLiveTrack = { track -> track.switchCamera(position = targetPosition) },
                updateCameraFacing = { currentCameraFacing = targetPosition },
                onWarning = { msg -> Log.w(TAG, "switchCamera($targetPosition): $msg") },
            )
        }
    }

    override fun setAudioOutput(context: Context, deviceId: String?) {
        val normalized = validateAudioOutputId(deviceId)
        desiredAudioOutputId = normalized
        reapplyDesiredAudioOutput(activeAudioHandler)
    }

    private fun reapplyDesiredAudioOutput(audioHandler: AudioSwitchHandler?) {
        val handler = audioHandler ?: return
        val targetId = desiredAudioOutputId ?: return
        val match = findAudioSwitchDeviceById(handler.availableAudioDevices, targetId) ?: return
        try {
            handler.selectDevice(match)
        } catch (e: Exception) {
            Log.w(TAG, "reapplyDesiredAudioOutput($targetId) failed: $e")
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

    override fun setNetworkProfile(
        context: Context,
        callSessionId: Long,
        mode: String,
        transport: String,
        probePending: Boolean,
    ) {
        if (callSessionId <= 0L || activeSessionId.get() != callSessionId) return
        networkProfileState.onNetworkProfileUpdated(
            mode = mode,
            probePending = probePending,
            consumeDeferredCamera = false,
        )

        launchSessionJob(callSessionId) { room ->
            mediaPublishMutex.withLock {
                applyCurrentNetworkProfileLocked(callSessionId, room)
            }
        }
    }

    private suspend fun applyCurrentNetworkProfileLocked(callSessionId: Long, room: Room) {
        applyNetworkProfileLocked(
            isSessionActive = { activeSessionId.get() == callSessionId },
            networkProfileState = networkProfileState,
            hasRoom = true,
            isRoomConnected = { room.state == Room.State.CONNECTED },
            applyPublishDefaults = { targetLowBwAudio, targetSurvival ->
                room.localParticipant.audioTrackPublishDefaults =
                    buildAudioTrackPublishDefaults(targetLowBwAudio)
                room.localParticipant.videoTrackPublishDefaults =
                    buildVideoTrackPublishDefaults(targetSurvival)
                room.localParticipant.videoTrackCaptureDefaults =
                    buildVideoTrackCaptureDefaults(currentCameraFacing, targetSurvival)
            },
            republishConnectedTracks = { targetLowBwAudio, targetSurvival ->
                if (appliedProfileSessionId != callSessionId) {
                    appliedLowBwAudio = null
                    appliedSurvivalVideo = null
                }

                val audioChanged = appliedLowBwAudio != targetLowBwAudio
                val videoChanged = appliedSurvivalVideo != targetSurvival

                if (audioChanged) {
                    val existingMic = room.localParticipant
                        .getTrackPublication(Track.Source.MICROPHONE)?.track as? LocalAudioTrack
                    if (existingMic != null) {
                        val previousLowBwAudio = appliedLowBwAudio
                        when (
                            republishMicrophoneForProfile(
                                isSessionActive = { activeSessionId.get() == callSessionId },
                                targetLowBwAudio = targetLowBwAudio,
                                previousLowBwAudio = previousLowBwAudio,
                                applyAudioPublishDefaults = { lowBw ->
                                    room.localParticipant.audioTrackPublishDefaults =
                                        buildAudioTrackPublishDefaults(lowBw)
                                },
                                unpublishExistingMic = {
                                    room.localParticipant.unpublishTrack(
                                        existingMic,
                                        stopOnUnpublish = true,
                                    )
                                },
                                enableMicrophone = {
                                    room.localParticipant.setMicrophoneEnabled(true)
                                },
                                hasActiveMicTrack = {
                                    room.localParticipant
                                        .getTrackPublication(Track.Source.MICROPHONE)?.track is LocalAudioTrack
                                },
                                onWarning = { msg -> Log.w(TAG, msg) },
                                onMicLostError = { msg ->
                                    emitRoomEvent(
                                        callSessionId,
                                        JSONObject()
                                            .put("kind", "error")
                                            .put("message", msg),
                                    )
                                },
                            )
                        ) {
                            MicRepublishOutcome.APPLIED -> {
                                appliedProfileSessionId = callSessionId
                                appliedLowBwAudio = targetLowBwAudio
                            }
                            MicRepublishOutcome.ROLLED_BACK -> {
                                appliedProfileSessionId = callSessionId
                                appliedLowBwAudio = previousLowBwAudio ?: !targetLowBwAudio
                            }
                            MicRepublishOutcome.FAILED -> {
                                appliedProfileSessionId = callSessionId
                                appliedLowBwAudio = null
                            }
                            MicRepublishOutcome.STALE_SESSION -> return@applyNetworkProfileLocked
                        }
                    } else {
                        appliedProfileSessionId = callSessionId
                        appliedLowBwAudio = targetLowBwAudio
                    }
                }

                if (activeSessionId.get() != callSessionId) return@applyNetworkProfileLocked
                val startDeferredCamera = networkProfileState.consumePendingCameraStartIfReady()
                if (videoChanged && cameraActive && !networkProfileState.isAppInBackground()) {
                    val existingCam = room.localParticipant
                        .getTrackPublication(Track.Source.CAMERA)?.track as? LocalVideoTrack
                    if (existingCam != null) {
                        val cameraOutcome = republishCameraForProfile(
                            isSessionActive = {
                                shouldMutateCameraStateForSession(activeSessionId.get(), callSessionId)
                            },
                            isAppInBackground = { networkProfileState.isAppInBackground() },
                            detachLocalPreview = { detachSinkByKey("local_preview") },
                            unpublishExistingCamera = {
                                room.localParticipant.unpublishTrack(existingCam, stopOnUnpublish = true)
                            },
                            startLocalCamera = { startLocalCameraLocked(callSessionId, room) },
                            hasLiveCameraTrack = {
                                room.localParticipant
                                    .getTrackPublication(Track.Source.CAMERA)?.track is LocalVideoTrack
                            },
                            reattachLocalPreview = { attachLocalCameraSink(callSessionId, room) },
                            rollbackFailedCameraStart = { rollbackFailedCameraStart(callSessionId) },
                            onWarning = { msg -> Log.w(TAG, msg) },
                        )
                        if (cameraOutcome == CameraRepublishOutcome.STALE_SESSION) {
                            return@applyNetworkProfileLocked
                        }
                    } else {
                        appliedProfileSessionId = callSessionId
                        appliedSurvivalVideo = targetSurvival
                    }
                } else {
                    appliedProfileSessionId = callSessionId
                    appliedSurvivalVideo = targetSurvival
                    if (startDeferredCamera && !cameraActive && !networkProfileState.isAppInBackground()) {
                        startLocalCameraLocked(callSessionId, room)
                    }
                }
            },
        )
    }

    override fun setRemoteTrackSubscription(
        context: Context,
        callSessionId: Long,
        userId: String,
        trackSid: String,
        subscribed: Boolean,
        quality: String?,
        disableFec: Boolean,
    ) {
        if (callSessionId <= 0L || activeSessionId.get() != callSessionId) return
        if (userId.isBlank() || trackSid.isBlank()) return
        val room = synchronized(roomLock) {
            if (activeSessionId.get() == callSessionId) activeRoom else null
        } ?: return

        val participant = room.remoteParticipants.values
            .firstOrNull { it.identity?.value == userId }
            ?: return
        val publication = (participant.trackPublications[trackSid]
            ?: participant.trackPublications.values.firstOrNull { it.sid == trackSid })
            as? RemoteTrackPublication
            ?: return

        // Note: `disableFec` is intentionally a no-op on livekit-android 2.32.0.
        try {
            publication.setSubscribed(subscribed)
            if (subscribed && quality != null) {
                val targetQuality = when (quality.trim().lowercase()) {
                    "low" -> VideoQuality.LOW
                    "medium" -> VideoQuality.MEDIUM
                    "high" -> VideoQuality.HIGH
                    else -> null
                }
                if (targetQuality != null) {
                    publication.setVideoQuality(targetQuality)
                }
            }
        } catch (e: Exception) {
            Log.w(TAG, "setRemoteTrackSubscription($userId, $trackSid, $subscribed, $quality) failed: $e")
        }
    }

    override fun publishData(
        context: Context,
        callSessionId: Long,
        topic: String,
        payload: ByteArray,
        reliable: Boolean,
        destinationIdentitiesJson: String,
    ) {
        if (callSessionId <= 0L || activeSessionId.get() != callSessionId) return
        if (topic.isBlank() || payload.isEmpty()) return

        val reliability = if (reliable) {
            DataPublishReliability.RELIABLE
        } else {
            DataPublishReliability.LOSSY
        }
        val destIds = parseDestinationIdentitiesJson(destinationIdentitiesJson)
        val destinations = if (destIds.isEmpty()) {
            null
        } else {
            destIds.map { Participant.Identity(it) }
        }

        launchSessionJob(callSessionId) { room ->
            if (activeSessionId.get() != callSessionId) return@launchSessionJob
            try {
                room.localParticipant.publishData(
                    payload,
                    reliability,
                    topic,
                    destinations,
                )
            } catch (e: Exception) {
                if (e is CancellationException) throw e
                Log.w(TAG, "publishData(topic=$topic, reliable=$reliable) failed: $e")
            }
        }
    }

    // ---- Internal Room / Coroutine helpers ----

    private fun buildAudioTrackPublishDefaults(lowBw: Boolean): AudioTrackPublishDefaults {
        val spec = resolveAudioPublishProfileSpec(lowBw)
        return AudioTrackPublishDefaults(
            audioBitrate = spec.bitrateBps,
            dtx = spec.dtx,
            red = spec.red,
        )
    }

    private suspend fun startLocalCameraLocked(callSessionId: Long, room: Room) {
        if (activeSessionId.get() != callSessionId) return
        if (networkProfileState.isAppInBackground()) {
            networkProfileState.onCameraRequested(false)
            cameraActive = false
            return
        }
        if (CallForegroundService.hasCameraPermission(appContext)) {
            val survival = networkProfileState.isSurvival()
            room.localParticipant.videoTrackPublishDefaults =
                buildVideoTrackPublishDefaults(survival)
            room.localParticipant.videoTrackCaptureDefaults =
                buildVideoTrackCaptureDefaults(currentCameraFacing, survival)
            enableCameraWithBackgroundGuard(
                isSessionActive = {
                    shouldMutateCameraStateForSession(activeSessionId.get(), callSessionId)
                },
                isAppInBackground = { networkProfileState.isAppInBackground() },
                setCameraStarting = { starting -> cameraStarting = starting },
                isCameraFgsUpgraded = { CallForegroundService.isDesiredWithVideo() },
                upgradeCameraFgs = { CallForegroundService.upgradeToCameraOrThrow(appContext) },
                enableCameraTrack = { room.localParticipant.setCameraEnabled(true) },
                disableCameraTrack = { room.localParticipant.setCameraEnabled(false) },
                onCameraEnabled = {
                    cameraActive = true
                    appliedProfileSessionId = callSessionId
                    appliedSurvivalVideo = survival
                    attachLocalCameraSink(callSessionId, room)
                },
                onRollbackBackground = {
                    networkProfileState.onCameraRequested(false)
                    rollbackFailedCameraStart(callSessionId)
                },
                onRollbackFailed = {
                    rollbackFailedCameraStart(callSessionId)
                },
                onWarning = { msg -> Log.w(TAG, msg) },
            )
        } else if (activeSessionId.get() == callSessionId) {
            rollbackFailedCameraStart(callSessionId)
        }
    }

    private suspend fun connectAndPublishInitial(
        cmd: ParsedJoinRoomCommand,
        room: Room,
        audioHandler: AudioSwitchHandler,
    ) {
        try {
            if (activeSessionId.get() != cmd.callSessionId) return
            val autoSubscribe = networkProfileState.shouldAutoSubscribe()
            room.connect(cmd.url, cmd.token, ConnectOptions(autoSubscribe = autoSubscribe))
            if (activeSessionId.get() != cmd.callSessionId) return

            mediaPublishMutex.withLock {
                if (activeSessionId.get() != cmd.callSessionId) return@withLock
                val targetLowBwAudio = networkProfileState.shouldUseLowBwAudio()
                val targetSurvival = networkProfileState.isSurvival()
                room.localParticipant.audioTrackCaptureDefaults = LocalAudioTrackOptions(
                    noiseSuppression = cmd.desiredWebRtcNs,
                    echoCancellation = true,
                    autoGainControl = false,
                )
                room.localParticipant.audioTrackPublishDefaults =
                    buildAudioTrackPublishDefaults(targetLowBwAudio)
                room.localParticipant.videoTrackPublishDefaults =
                    buildVideoTrackPublishDefaults(targetSurvival)
                room.localParticipant.videoTrackCaptureDefaults =
                    buildVideoTrackCaptureDefaults(currentCameraFacing, targetSurvival)
                room.localParticipant.setMicrophoneEnabled(true)
                if (activeSessionId.get() != cmd.callSessionId) return@withLock
                appliedProfileSessionId = cmd.callSessionId
                appliedLowBwAudio = targetLowBwAudio
                appliedSurvivalVideo = targetSurvival

                if (networkProfileState.shouldStartCameraOnInitialConnect()) {
                    startLocalCameraLocked(cmd.callSessionId, room)
                }
            }
            if (activeSessionId.get() != cmd.callSessionId) return

            reapplyDesiredAudioOutput(audioHandler)

            applyPlayoutVolumes(room, latestVolumes)

            if (refreshMachine.onRoomConnected(cmd.callSessionId)) {
                emitRoomEvent(cmd.callSessionId, JSONObject().put("kind", "connected"))
                emitRemoteParticipantsInventory(cmd.callSessionId, room)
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
        lastStatsBytesReceived = null
        lastStatsElapsedMs = null
        lastStatsPacketsLost = null
        lastStatsPacketsReceived = null
        val desiredNs = NativeBridge.nativeDesiredWebRtcNs()
        lastAppliedWebRtcNs = desiredNs
        mediaPublishMutex.withLock {
            if (activeSessionId.get() != callSessionId) return@withLock
            val lowBwAudio = networkProfileState.shouldUseLowBwAudio()
            val survival = networkProfileState.isSurvival()
            room.localParticipant.audioTrackCaptureDefaults = LocalAudioTrackOptions(
                noiseSuppression = desiredNs,
                echoCancellation = true,
                autoGainControl = false,
            )
            room.localParticipant.audioTrackPublishDefaults =
                buildAudioTrackPublishDefaults(lowBwAudio)
            room.localParticipant.videoTrackPublishDefaults =
                buildVideoTrackPublishDefaults(survival)
            room.localParticipant.videoTrackCaptureDefaults =
                buildVideoTrackCaptureDefaults(currentCameraFacing, survival)
            room.localParticipant.setMicrophoneEnabled(true)
            if (activeSessionId.get() != callSessionId) return@withLock
            appliedProfileSessionId = callSessionId
            appliedLowBwAudio = lowBwAudio
            appliedSurvivalVideo = survival

            when (resolveReconnectCameraAction(networkProfileState, cameraActive)) {
                ReconnectCameraAction.START_NOW -> {
                    startLocalCameraLocked(callSessionId, room)
                }
                ReconnectCameraAction.DEFERRED_FOR_PROBE -> {
                    cameraActive = false
                    detachSinkByKey("local_preview")
                }
                ReconnectCameraAction.NONE -> Unit
            }
        }
        if (activeSessionId.get() != callSessionId) return
        val audioHandler = synchronized(roomLock) {
            if (activeSessionId.get() == callSessionId) activeAudioHandler else null
        }
        reapplyDesiredAudioOutput(audioHandler)
        applyPlayoutVolumes(room, latestVolumes)
        emitRemoteParticipantsInventory(callSessionId, room)
    }

    private fun startSessionCoroutinesLocked(callSessionId: Long, room: Room) {
        // 1. LiveKit RoomEvent collector
        sessionJobTracker.track(
            scope.launch {
                room.events.collect { event ->
                    if (activeSessionId.get() != callSessionId) return@collect
                    handleRoomEvent(callSessionId, room, event)
                }
            },
        )

        // 2. Out-of-band WebRTC NS toggle observer (never called from RT audio thread)
        sessionJobTracker.track(
            scope.launch {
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
            },
        )

        // 3. Periodic Track.getRTCStats() polling every 2 seconds
        sessionJobTracker.track(
            scope.launch {
                while (isActive && activeSessionId.get() == callSessionId) {
                    delay(RTC_STATS_INTERVAL_MS)
                    if (activeSessionId.get() != callSessionId) break
                    if (room.state == Room.State.CONNECTED) {
                        pollRtcStatsOnce(callSessionId, room)
                    }
                }
            },
        )
    }

    private fun handleRoomEvent(callSessionId: Long, room: Room, event: RoomEvent) {
        when (event) {
            is RoomEvent.Connected -> {
                if (refreshMachine.onRoomConnected(callSessionId)) {
                    applyPlayoutVolumes(room, latestVolumes)
                    emitRoomEvent(callSessionId, JSONObject().put("kind", "connected"))
                    emitRemoteParticipantsInventory(callSessionId, room)
                }
            }
            is RoomEvent.Reconnecting -> {
                if (refreshMachine.onRoomReconnecting(callSessionId)) {
                    emitRoomEvent(callSessionId, JSONObject().put("kind", "reconnecting"))
                }
            }
            is RoomEvent.Reconnected -> {
                if (refreshMachine.onRoomConnected(callSessionId)) {
                    lastStatsBytesReceived = null
                    lastStatsElapsedMs = null
                    lastStatsPacketsLost = null
                    lastStatsPacketsReceived = null
                    val audioHandler = synchronized(roomLock) {
                        if (activeSessionId.get() == callSessionId) activeAudioHandler else null
                    }
                    reapplyDesiredAudioOutput(audioHandler)
                    applyPlayoutVolumes(room, latestVolumes)
                    emitRoomEvent(callSessionId, JSONObject().put("kind", "reconnected"))
                    emitRemoteParticipantsInventory(callSessionId, room)
                    launchSessionJob(callSessionId) { active ->
                        mediaPublishMutex.withLock {
                            applyCurrentNetworkProfileLocked(callSessionId, active)
                        }
                    }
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
            is RoomEvent.TrackPublished -> {
                val participant = event.participant as? RemoteParticipant ?: return
                val identity = participant.identity?.value ?: return
                emitRemoteTrackPublished(callSessionId, identity, event.publication)
            }
            is RoomEvent.TrackUnpublished -> {
                val participant = event.participant as? RemoteParticipant ?: return
                val identity = participant.identity?.value ?: return
                val sourceStr = mapTrackSourceToRemoteKind(event.publication.source) ?: return
                val sid = event.publication.sid
                if (sid.isBlank()) return
                emitRoomEvent(
                    callSessionId,
                    JSONObject()
                        .put("kind", "remote_track_unpublished")
                        .put("identity", identity)
                        .put("source", sourceStr)
                        .put("track_sid", sid),
                )
            }
            is RoomEvent.ParticipantDisconnected -> {
                val identity = event.participant.identity?.value ?: return
                detachSinkByKey("remote:${VideoFramePacker.SLOT_REMOTE}:$identity")
                detachSinkByKey("remote:${VideoFramePacker.SLOT_REMOTE_SCREEN}:$identity")
                emitRoomEvent(
                    callSessionId,
                    JSONObject()
                        .put("kind", "participant_disconnected")
                        .put("identity", identity),
                )
            }
            is RoomEvent.DataReceived -> {
                val senderUuid = event.participant?.identity?.value
                    ?: event.participantIdentity
                val topic = event.topic
                val directBuf = prepareIncomingDataPacket(
                    sessionId = callSessionId,
                    senderUuid = senderUuid,
                    topic = topic,
                    data = event.data,
                ) ?: return
                NativeBridge.nativeRoomDataReceived(
                    callSessionId,
                    senderUuid!!.trim(),
                    topic!!.trim(),
                    directBuf,
                )
            }
            else -> Unit
        }
    }

    private fun mapTrackSourceToRemoteKind(source: Track.Source): String? = when (source) {
        Track.Source.MICROPHONE -> "microphone"
        Track.Source.CAMERA -> "camera"
        Track.Source.SCREEN_SHARE -> "screen_share"
        Track.Source.SCREEN_SHARE_AUDIO -> "screen_share_audio"
        else -> null
    }

    private fun emitRemoteTrackPublished(
        callSessionId: Long,
        identity: String,
        publication: TrackPublication,
    ) {
        val sourceStr = mapTrackSourceToRemoteKind(publication.source) ?: return
        val sid = publication.sid
        if (sid.isBlank()) return
        val dims = publication.dimensions
        emitRoomEvent(
            callSessionId,
            JSONObject()
                .put("kind", "remote_track_published")
                .put("identity", identity)
                .put("source", sourceStr)
                .put("track_sid", sid)
                .put("width", dims?.width ?: 0)
                .put("height", dims?.height ?: 0)
                .put("fps", 0),
        )
    }

    private fun emitRemoteParticipantsInventory(callSessionId: Long, room: Room) {
        for (participant in room.remoteParticipants.values) {
            val identity = participant.identity?.value ?: continue
            for (publication in participant.trackPublications.values) {
                emitRemoteTrackPublished(callSessionId, identity, publication)
            }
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

    private suspend fun fetchRtcStatsMap(track: Track): Map<String, Pair<String, Map<String, Any>>>? {
        val report: RTCStatsReport = try {
            track.getRTCStats() ?: return null
        } catch (e: Exception) {
            Log.w(TAG, "Track.getRTCStats failed: $e")
            return null
        }
        val rawMap = HashMap<String, Pair<String, Map<String, Any>>>(report.statsMap.size)
        for ((id, stats) in report.statsMap) {
            rawMap[id] = stats.type to stats.members
        }
        return rawMap
    }

    private suspend fun pollRtcStatsOnce(callSessionId: Long, room: Room) {
        var remoteVideoTrack: Track? = null
        var remoteAudioTrack: Track? = null
        for (participant in room.remoteParticipants.values) {
            for (pub in participant.trackPublications.values) {
                when (val track = pub.track) {
                    is RemoteVideoTrack -> if (remoteVideoTrack == null) remoteVideoTrack = track
                    is RemoteAudioTrack -> if (remoteAudioTrack == null) remoteAudioTrack = track
                    else -> Unit
                }
            }
            if (remoteVideoTrack != null) break
        }
        val subscriberTrack: Track? = remoteVideoTrack ?: remoteAudioTrack
        val publisherTrack: Track? = room.localParticipant
            .getTrackPublication(Track.Source.MICROPHONE)?.track
        if (subscriberTrack == null && publisherTrack == null) return

        val subscriberStats = subscriberTrack?.let { fetchRtcStatsMap(it) }
        val publisherStats = publisherTrack?.let { fetchRtcStatsMap(it) }
        if (activeSessionId.get() != callSessionId) return
        if (subscriberStats == null && publisherStats == null) return

        val nowMs = SystemClock.elapsedRealtime()
        val prevBytes = lastStatsBytesReceived
        val prevTimeMs = lastStatsElapsedMs
        val prevPacketsLost = lastStatsPacketsLost
        val prevPacketsReceived = lastStatsPacketsReceived
        val elapsedMs = if (prevTimeMs != null && nowMs > prevTimeMs) nowMs - prevTimeMs else null
        val quality = extractRtcQualityFromStatsMap(
            statsById = subscriberStats ?: emptyMap(),
            previousBytesReceived = if (subscriberStats != null) prevBytes else null,
            elapsedMs = if (subscriberStats != null) elapsedMs else null,
            publisherStatsById = publisherStats,
            previousPacketsLost = if (subscriberStats != null) prevPacketsLost else null,
            previousPacketsReceived = if (subscriberStats != null) prevPacketsReceived else null,
        ) ?: return
        if (subscriberStats != null) {
            lastStatsBytesReceived = quality.totalBytesReceived
            lastStatsElapsedMs = nowMs
            if (quality.hasInboundRtp) {
                lastStatsPacketsLost = quality.totalPacketsLost
                lastStatsPacketsReceived = quality.totalPacketsReceived
            }
        } else {
            lastStatsBytesReceived = null
            lastStatsElapsedMs = null
            lastStatsPacketsLost = null
            lastStatsPacketsReceived = null
        }
        val eventJson = JSONObject()
            .put("kind", "connection_quality_changed")
            .put("rtt_ms", quality.rttMs)
            .put("jitter_ms", quality.jitterMs)
            .put("loss_pct", quality.lossPct.toDouble())
            .put("transport", quality.transport)
        quality.availableIncomingBitrateKbps?.let { kbps ->
            eventJson.put("available_incoming_bitrate_kbps", kbps)
        }
        emitRoomEvent(callSessionId, eventJson)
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

    private fun launchSessionJob(
        callSessionId: Long,
        block: suspend CoroutineScope.(Room) -> Unit,
    ): Job? {
        return synchronized(roomLock) {
            val room = activeRoom
            if (callSessionId <= 0L || activeSessionId.get() != callSessionId || room == null) {
                return@synchronized null
            }
            val job = scope.launch {
                if (activeSessionId.get() != callSessionId) return@launch
                block(room)
            }
            sessionJobTracker.track(job)
        }
    }

    private suspend fun cleanupRoomResources(
        room: Room?,
        audioHandler: AudioSwitchHandler?,
        drainedJobs: List<Job> = emptyList(),
    ) {
        try {
            audioHandler?.unregisterOnAudioFocusChangeListener(audioFocusListener)
            audioHandler?.unregisterAudioDeviceChangeListener(audioDeviceChangeListener)
        } catch (e: Exception) {
            Log.w(TAG, "audioHandler unregister failed: $e")
        }
        cleanupRoomWithSessionSync(
            drainedJobs = drainedJobs,
            mediaPublishMutex = mediaPublishMutex,
            disconnectRoom = {
                if (room != null) {
                    try {
                        room.disconnect()
                    } catch (e: Exception) {
                        Log.w(TAG, "room.disconnect failed: $e")
                    }
                }
            },
            releaseRoom = {
                if (room != null) {
                    try {
                        room.release()
                    } catch (e: Exception) {
                        Log.w(TAG, "room.release failed: $e")
                    }
                }
            },
        )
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

internal enum class MicRepublishOutcome {
    APPLIED,
    ROLLED_BACK,
    FAILED,
    STALE_SESSION,
}

internal suspend fun republishMicrophoneForProfile(
    isSessionActive: () -> Boolean,
    targetLowBwAudio: Boolean,
    previousLowBwAudio: Boolean?,
    applyAudioPublishDefaults: (Boolean) -> Unit,
    unpublishExistingMic: suspend () -> Unit,
    enableMicrophone: suspend () -> Boolean,
    hasActiveMicTrack: () -> Boolean,
    onWarning: (String) -> Unit,
    onMicLostError: (String) -> Unit,
): MicRepublishOutcome {
    if (!isSessionActive()) return MicRepublishOutcome.STALE_SESSION

    val fallbackLowBw = previousLowBwAudio ?: !targetLowBwAudio
    applyAudioPublishDefaults(targetLowBwAudio)

    val failureReason: String
    try {
        unpublishExistingMic()
    } catch (e: Exception) {
        if (e is CancellationException) throw e
        onWarning("setNetworkProfile mic unpublish failed: $e")
        if (!isSessionActive()) return MicRepublishOutcome.STALE_SESSION
        applyAudioPublishDefaults(fallbackLowBw)
        if (hasActiveMicTrack()) {
            return MicRepublishOutcome.ROLLED_BACK
        }
        failureReason = "unpublish failed: $e"
        return attemptMicRollbackRecovery(
            isSessionActive = isSessionActive,
            fallbackLowBw = fallbackLowBw,
            failureReason = failureReason,
            applyAudioPublishDefaults = applyAudioPublishDefaults,
            enableMicrophone = enableMicrophone,
            onWarning = onWarning,
            onMicLostError = onMicLostError,
        )
    }

    if (!isSessionActive()) return MicRepublishOutcome.STALE_SESSION

    val republishedResult = try {
        if (enableMicrophone()) {
            if (!isSessionActive()) return MicRepublishOutcome.STALE_SESSION
            return MicRepublishOutcome.APPLIED
        }
        "setMicrophoneEnabled(true) returned false"
    } catch (e: Exception) {
        if (e is CancellationException) throw e
        e.toString()
    }

    onWarning("setNetworkProfile mic republish failed (targetLowBw=$targetLowBwAudio): $republishedResult")
    return attemptMicRollbackRecovery(
        isSessionActive = isSessionActive,
        fallbackLowBw = fallbackLowBw,
        failureReason = republishedResult,
        applyAudioPublishDefaults = applyAudioPublishDefaults,
        enableMicrophone = enableMicrophone,
        onWarning = onWarning,
        onMicLostError = onMicLostError,
    )
}

private suspend fun attemptMicRollbackRecovery(
    isSessionActive: () -> Boolean,
    fallbackLowBw: Boolean,
    failureReason: String,
    applyAudioPublishDefaults: (Boolean) -> Unit,
    enableMicrophone: suspend () -> Boolean,
    onWarning: (String) -> Unit,
    onMicLostError: (String) -> Unit,
): MicRepublishOutcome {
    if (!isSessionActive()) return MicRepublishOutcome.STALE_SESSION
    applyAudioPublishDefaults(fallbackLowBw)
    val rollbackFailure = try {
        if (enableMicrophone()) {
            if (!isSessionActive()) return MicRepublishOutcome.STALE_SESSION
            onWarning("setNetworkProfile mic republish rolled back to lowBw=$fallbackLowBw")
            return MicRepublishOutcome.ROLLED_BACK
        }
        "rollback setMicrophoneEnabled(true) returned false"
    } catch (e: Exception) {
        if (e is CancellationException) throw e
        "rollback failed: $e"
    }

    if (!isSessionActive()) return MicRepublishOutcome.STALE_SESSION
    val detail = "$failureReason; $rollbackFailure"
    onWarning("setNetworkProfile mic rollback failed: $detail")
    onMicLostError("Microphone republish failed during network profile switch: $detail")
    return MicRepublishOutcome.FAILED
}

internal enum class SwitchCameraOutcome {
    SWITCHED_TRACK,
    UPDATED_FACING_ONLY,
    FAILED,
    STALE_SESSION,
}

internal suspend fun <T : Any> switchCameraWithSync(
    mediaPublishMutex: Mutex,
    isSessionActive: () -> Boolean,
    isInitialConnectCompleted: () -> Boolean,
    isCameraActive: () -> Boolean,
    getLiveCameraTrack: () -> T?,
    switchLiveTrack: suspend (T) -> Unit,
    updateCameraFacing: () -> Unit,
    onWarning: (String) -> Unit,
): SwitchCameraOutcome = mediaPublishMutex.withLock {
    if (!isSessionActive()) return@withLock SwitchCameraOutcome.STALE_SESSION
    if (!isInitialConnectCompleted() || !isCameraActive()) {
        if (isSessionActive()) {
            updateCameraFacing()
        }
        return@withLock SwitchCameraOutcome.UPDATED_FACING_ONLY
    }
    val track = getLiveCameraTrack()
    if (track == null) {
        if (isSessionActive()) {
            updateCameraFacing()
        }
        return@withLock SwitchCameraOutcome.UPDATED_FACING_ONLY
    }
    try {
        switchLiveTrack(track)
        if (!isSessionActive()) return@withLock SwitchCameraOutcome.STALE_SESSION
        updateCameraFacing()
        SwitchCameraOutcome.SWITCHED_TRACK
    } catch (e: Exception) {
        if (e is CancellationException) throw e
        onWarning("switchCamera failed: $e")
        SwitchCameraOutcome.FAILED
    }
}

internal enum class ReconnectCameraAction {
    NONE,
    DEFERRED_FOR_PROBE,
    START_NOW,
}

internal fun resolveReconnectCameraAction(
    networkProfileState: CallNetworkProfileState,
    cameraActive: Boolean,
): ReconnectCameraAction {
    val shouldStartPendingCamera = networkProfileState.shouldStartCameraOnInitialConnect()
    if (networkProfileState.isAppInBackground()) {
        return ReconnectCameraAction.NONE
    }
    if (cameraActive) {
        if (networkProfileState.isProbePending() && networkProfileState.onCameraRequested(true)) {
            return ReconnectCameraAction.DEFERRED_FOR_PROBE
        }
        return ReconnectCameraAction.START_NOW
    }
    return if (shouldStartPendingCamera) {
        ReconnectCameraAction.START_NOW
    } else {
        ReconnectCameraAction.NONE
    }
}

internal enum class NetworkProfileRepublishOutcome {
    STALE_SESSION,
    PRE_INITIAL_CONNECT,
    SKIPPED_ROOM_NOT_CONNECTED,
    APPLIED,
}

internal suspend fun applyNetworkProfileLocked(
    isSessionActive: () -> Boolean,
    networkProfileState: CallNetworkProfileState,
    hasRoom: Boolean,
    isRoomConnected: () -> Boolean,
    applyPublishDefaults: (targetLowBwAudio: Boolean, targetSurvival: Boolean) -> Unit,
    republishConnectedTracks: suspend (targetLowBwAudio: Boolean, targetSurvival: Boolean) -> Unit,
): NetworkProfileRepublishOutcome {
    if (!isSessionActive()) return NetworkProfileRepublishOutcome.STALE_SESSION
    if (!hasRoom) return NetworkProfileRepublishOutcome.SKIPPED_ROOM_NOT_CONNECTED
    if (!networkProfileState.isInitialConnectCompleted()) {
        return NetworkProfileRepublishOutcome.PRE_INITIAL_CONNECT
    }

    val targetLowBwAudio = networkProfileState.shouldUseLowBwAudio()
    val targetSurvival = networkProfileState.isSurvival()
    applyPublishDefaults(targetLowBwAudio, targetSurvival)

    if (!isRoomConnected()) {
        return NetworkProfileRepublishOutcome.SKIPPED_ROOM_NOT_CONNECTED
    }

    republishConnectedTracks(targetLowBwAudio, targetSurvival)
    return NetworkProfileRepublishOutcome.APPLIED
}

internal fun handleCameraFgsPromotionFailed(
    activeSessionId: Long,
    stopCamera: () -> Unit,
    emitCameraFailed: (Long) -> Unit,
) {
    stopCamera()
    if (activeSessionId > 0L) {
        emitCameraFailed(activeSessionId)
    }
}

internal enum class CameraRepublishOutcome {
    STALE_SESSION,
    BACKGROUNDED,
    REPUBLISHED,
    REATTACHED_EXISTING,
    ROLLED_BACK,
}

internal suspend fun republishCameraForProfile(
    isSessionActive: () -> Boolean,
    isAppInBackground: () -> Boolean,
    detachLocalPreview: () -> Unit,
    unpublishExistingCamera: suspend () -> Unit,
    startLocalCamera: suspend () -> Unit,
    hasLiveCameraTrack: () -> Boolean,
    reattachLocalPreview: () -> Unit,
    rollbackFailedCameraStart: () -> Unit,
    onWarning: (String) -> Unit,
): CameraRepublishOutcome {
    if (!isSessionActive()) return CameraRepublishOutcome.STALE_SESSION
    try {
        detachLocalPreview()
        unpublishExistingCamera()
        if (!isSessionActive()) return CameraRepublishOutcome.STALE_SESSION
        if (isAppInBackground()) return CameraRepublishOutcome.BACKGROUNDED
        startLocalCamera()
        return CameraRepublishOutcome.REPUBLISHED
    } catch (e: Exception) {
        if (e is CancellationException) throw e
        onWarning("setNetworkProfile camera republish failed: $e")
        if (!isSessionActive()) return CameraRepublishOutcome.STALE_SESSION
        return if (hasLiveCameraTrack()) {
            reattachLocalPreview()
            CameraRepublishOutcome.REATTACHED_EXISTING
        } else {
            rollbackFailedCameraStart()
            CameraRepublishOutcome.ROLLED_BACK
        }
    }
}

internal enum class CameraEnableOutcome {
    STALE_SESSION,
    ROLLED_BACK_BACKGROUND,
    ENABLED,
    FAILED,
}

internal suspend fun enableCameraWithBackgroundGuard(
    isSessionActive: () -> Boolean,
    isAppInBackground: () -> Boolean,
    setCameraStarting: (Boolean) -> Unit,
    enableCameraTrack: suspend () -> Boolean,
    disableCameraTrack: suspend () -> Unit,
    onCameraEnabled: () -> Unit,
    onRollbackBackground: () -> Unit,
    onRollbackFailed: () -> Unit,
    onWarning: (String) -> Unit,
    isCameraFgsUpgraded: () -> Boolean = { true },
    upgradeCameraFgs: () -> Unit = {},
): CameraEnableOutcome {
    if (!isSessionActive()) return CameraEnableOutcome.STALE_SESSION
    if (isAppInBackground()) {
        onRollbackBackground()
        return CameraEnableOutcome.ROLLED_BACK_BACKGROUND
    }
    if (!isCameraFgsUpgraded()) {
        try {
            upgradeCameraFgs()
        } catch (e: Exception) {
            if (e is CancellationException) throw e
            onWarning("upgradeToCameraOrThrow failed: $e")
            if (!isSessionActive()) return CameraEnableOutcome.STALE_SESSION
            onRollbackFailed()
            return CameraEnableOutcome.FAILED
        }
        if (!isSessionActive()) return CameraEnableOutcome.STALE_SESSION
        if (isAppInBackground()) {
            onRollbackBackground()
            return CameraEnableOutcome.ROLLED_BACK_BACKGROUND
        }
    }
    setCameraStarting(true)
    try {
        val ok = try {
            enableCameraTrack()
        } catch (e: Exception) {
            if (e is CancellationException) throw e
            onWarning("setCameraEnabled(true) failed: $e")
            false
        }
        if (!isSessionActive()) {
            if (ok) {
                try {
                    disableCameraTrack()
                } catch (e: Exception) {
                    if (e is CancellationException) throw e
                    onWarning("stale session camera rollback failed: $e")
                }
            }
            return CameraEnableOutcome.STALE_SESSION
        }
        if (!ok) {
            onRollbackFailed()
            return CameraEnableOutcome.FAILED
        }
        if (isAppInBackground()) {
            try {
                disableCameraTrack()
            } catch (e: Exception) {
                if (e is CancellationException) throw e
                onWarning("background camera rollback failed: $e")
            }
            onRollbackBackground()
            return CameraEnableOutcome.ROLLED_BACK_BACKGROUND
        }
        onCameraEnabled()
        return CameraEnableOutcome.ENABLED
    } finally {
        setCameraStarting(false)
    }
}

internal fun configureJavaAudioDeviceModule(
    sdkInt: Int,
    setUseHardwareNoiseSuppressor: (Boolean) -> Unit,
    setUseLowLatency: (Boolean) -> Unit,
) {
    setUseHardwareNoiseSuppressor(false)
    if (sdkInt >= Build.VERSION_CODES.O) {
        setUseLowLatency(true)
    }
}
