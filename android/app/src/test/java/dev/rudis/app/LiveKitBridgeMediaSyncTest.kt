package dev.rudis.app

import io.livekit.android.room.participant.BackupVideoCodec
import io.livekit.android.room.track.CameraPosition
import io.livekit.android.room.track.LocalVideoTrackOptions
import io.livekit.android.room.track.VideoCaptureParameter
import io.livekit.android.room.track.VideoCodec
import io.livekit.android.room.track.VideoEncoding
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import java.util.Collections

class LiveKitBridgeMediaSyncTest {

    // ---- Bug #5: setNetworkProfile microphone republish failure handling ----

    @Test
    fun micRepublishAppliesTargetProfileOnSuccess() = runBlocking {
        val appliedDefaults = mutableListOf<Boolean>()
        val warnings = mutableListOf<String>()
        val errors = mutableListOf<String>()
        var unpublished = false

        val outcome = republishMicrophoneForProfile(
            isSessionActive = { true },
            targetLowBwAudio = true,
            previousLowBwAudio = false,
            applyAudioPublishDefaults = { appliedDefaults.add(it) },
            unpublishExistingMic = { unpublished = true },
            enableMicrophone = { true },
            hasActiveMicTrack = { true },
            onWarning = { warnings.add(it) },
            onMicLostError = { errors.add(it) },
        )

        assertEquals(MicRepublishOutcome.APPLIED, outcome)
        assertTrue(unpublished)
        assertEquals(listOf(true), appliedDefaults)
        assertTrue(warnings.isEmpty())
        assertTrue(errors.isEmpty())
    }

    @Test
    fun micRepublishRollsBackWhenEnableReturnsFalse() = runBlocking {
        val appliedDefaults = mutableListOf<Boolean>()
        val warnings = mutableListOf<String>()
        val errors = mutableListOf<String>()
        var enableCalls = 0

        val outcome = republishMicrophoneForProfile(
            isSessionActive = { true },
            targetLowBwAudio = true,
            previousLowBwAudio = false,
            applyAudioPublishDefaults = { appliedDefaults.add(it) },
            unpublishExistingMic = {},
            enableMicrophone = {
                enableCalls += 1
                enableCalls > 1
            },
            hasActiveMicTrack = { false },
            onWarning = { warnings.add(it) },
            onMicLostError = { errors.add(it) },
        )

        assertEquals(MicRepublishOutcome.ROLLED_BACK, outcome)
        assertEquals(2, enableCalls)
        assertEquals(listOf(true, false), appliedDefaults)
        assertTrue(warnings.isNotEmpty())
        assertTrue(errors.isEmpty())
    }

    @Test
    fun micRepublishRollsBackWhenEnableThrowsException() = runBlocking {
        val appliedDefaults = mutableListOf<Boolean>()
        val warnings = mutableListOf<String>()
        val errors = mutableListOf<String>()
        var enableCalls = 0

        val outcome = republishMicrophoneForProfile(
            isSessionActive = { true },
            targetLowBwAudio = true,
            previousLowBwAudio = false,
            applyAudioPublishDefaults = { appliedDefaults.add(it) },
            unpublishExistingMic = {},
            enableMicrophone = {
                enableCalls += 1
                if (enableCalls == 1) {
                    throw IllegalStateException("publish failed")
                }
                true
            },
            hasActiveMicTrack = { false },
            onWarning = { warnings.add(it) },
            onMicLostError = { errors.add(it) },
        )

        assertEquals(MicRepublishOutcome.ROLLED_BACK, outcome)
        assertEquals(2, enableCalls)
        assertEquals(listOf(true, false), appliedDefaults)
        assertTrue(warnings.any { it.contains("publish failed") })
        assertTrue(errors.isEmpty())
    }

    @Test
    fun micRepublishEmitsErrorWhenBothTargetAndRollbackFail() = runBlocking {
        val appliedDefaults = mutableListOf<Boolean>()
        val warnings = mutableListOf<String>()
        val errors = mutableListOf<String>()
        var enableCalls = 0

        val outcome = republishMicrophoneForProfile(
            isSessionActive = { true },
            targetLowBwAudio = true,
            previousLowBwAudio = false,
            applyAudioPublishDefaults = { appliedDefaults.add(it) },
            unpublishExistingMic = {},
            enableMicrophone = {
                enableCalls += 1
                if (enableCalls == 1) {
                    throw IllegalStateException("audio capture busy")
                }
                false
            },
            hasActiveMicTrack = { false },
            onWarning = { warnings.add(it) },
            onMicLostError = { errors.add(it) },
        )

        assertEquals(MicRepublishOutcome.FAILED, outcome)
        assertEquals(2, enableCalls)
        assertEquals(listOf(true, false), appliedDefaults)
        assertTrue(warnings.isNotEmpty())
        assertEquals(1, errors.size)
        assertTrue(errors[0].contains("audio capture busy"))
    }

    @Test
    fun micRepublishKeepsPreviousWhenUnpublishThrowsAndTrackRemainsActive() = runBlocking {
        val appliedDefaults = mutableListOf<Boolean>()
        val warnings = mutableListOf<String>()
        val errors = mutableListOf<String>()
        var enableCalled = false

        val outcome = republishMicrophoneForProfile(
            isSessionActive = { true },
            targetLowBwAudio = true,
            previousLowBwAudio = false,
            applyAudioPublishDefaults = { appliedDefaults.add(it) },
            unpublishExistingMic = { throw IllegalStateException("unpublish rejected") },
            enableMicrophone = {
                enableCalled = true
                true
            },
            hasActiveMicTrack = { true },
            onWarning = { warnings.add(it) },
            onMicLostError = { errors.add(it) },
        )

        assertEquals(MicRepublishOutcome.ROLLED_BACK, outcome)
        assertFalse(enableCalled)
        assertEquals(listOf(true, false), appliedDefaults)
        assertTrue(warnings.any { it.contains("unpublish rejected") })
        assertTrue(errors.isEmpty())
    }

    @Test
    fun micRepublishAbortsWithoutErrorWhenSessionBecomesStale() = runBlocking {
        var sessionActive = true
        val errors = mutableListOf<String>()
        var enableCalls = 0

        val outcome = republishMicrophoneForProfile(
            isSessionActive = { sessionActive },
            targetLowBwAudio = true,
            previousLowBwAudio = false,
            applyAudioPublishDefaults = {},
            unpublishExistingMic = { sessionActive = false },
            enableMicrophone = {
                enableCalls += 1
                false
            },
            hasActiveMicTrack = { false },
            onWarning = {},
            onMicLostError = { errors.add(it) },
        )

        assertEquals(MicRepublishOutcome.STALE_SESSION, outcome)
        assertEquals(0, enableCalls)
        assertTrue(errors.isEmpty())
    }

    // ---- Bug #7: switchCamera synchronization with mediaPublishMutex ----

    @Test
    fun switchCameraSerializesWithMediaPublishMutex() = runBlocking {
        val mutex = Mutex()
        val events = Collections.synchronizedList(mutableListOf<String>())
        val profileLocked = CompletableDeferred<Unit>()
        val releaseProfile = CompletableDeferred<Unit>()
        var facing = "front"

        val profileJob = launch(Dispatchers.Default) {
            mutex.withLock {
                events.add("profile_start")
                profileLocked.complete(Unit)
                releaseProfile.await()
                events.add("profile_end")
            }
        }

        profileLocked.await()

        val switchJob = launch(Dispatchers.Default) {
            val outcome = switchCameraWithSync(
                mediaPublishMutex = mutex,
                isSessionActive = { true },
                isInitialConnectCompleted = { true },
                isCameraActive = { true },
                getLiveCameraTrack = { "live-camera-track" },
                switchLiveTrack = { track -> events.add("switch:$track") },
                updateCameraFacing = {
                    facing = "back"
                    events.add("facing:$facing")
                },
                onWarning = { events.add("warn:$it") },
            )
            assertEquals(SwitchCameraOutcome.SWITCHED_TRACK, outcome)
        }

        // Release profile lock and wait for both operations to complete.
        releaseProfile.complete(Unit)
        profileJob.join()
        switchJob.join()

        assertEquals("back", facing)
        assertEquals(
            listOf("profile_start", "profile_end", "switch:live-camera-track", "facing:back"),
            events.toList(),
        )
    }

    @Test
    fun switchCameraUpdatesFacingOnlyBeforeConnectOrWhenCameraInactive() = runBlocking {
        val mutex = Mutex()
        var trackLookupCalled = false
        var switchCalled = false
        var facing = "front"

        val preConnect = switchCameraWithSync(
            mediaPublishMutex = mutex,
            isSessionActive = { true },
            isInitialConnectCompleted = { false },
            isCameraActive = { true },
            getLiveCameraTrack = {
                trackLookupCalled = true
                "live-track"
            },
            switchLiveTrack = { switchCalled = true },
            updateCameraFacing = { facing = "back" },
            onWarning = {},
        )

        assertEquals(SwitchCameraOutcome.UPDATED_FACING_ONLY, preConnect)
        assertFalse(trackLookupCalled)
        assertFalse(switchCalled)
        assertEquals("back", facing)

        val inactiveCam = switchCameraWithSync(
            mediaPublishMutex = mutex,
            isSessionActive = { true },
            isInitialConnectCompleted = { true },
            isCameraActive = { false },
            getLiveCameraTrack = {
                trackLookupCalled = true
                "live-track"
            },
            switchLiveTrack = { switchCalled = true },
            updateCameraFacing = { facing = "front" },
            onWarning = {},
        )

        assertEquals(SwitchCameraOutcome.UPDATED_FACING_ONLY, inactiveCam)
        assertFalse(trackLookupCalled)
        assertFalse(switchCalled)
        assertEquals("front", facing)
    }

    @Test
    fun switchCameraPreservesFacingWhenLiveSwitchFails() = runBlocking {
        val mutex = Mutex()
        val warnings = mutableListOf<String>()
        var facing = "front"

        val outcome = switchCameraWithSync(
            mediaPublishMutex = mutex,
            isSessionActive = { true },
            isInitialConnectCompleted = { true },
            isCameraActive = { true },
            getLiveCameraTrack = { "live-track" },
            switchLiveTrack = { throw IllegalStateException("camera busy") },
            updateCameraFacing = { facing = "back" },
            onWarning = { warnings.add(it) },
        )

        assertEquals(SwitchCameraOutcome.FAILED, outcome)
        assertEquals("front", facing)
        assertEquals(1, warnings.size)
        assertTrue(warnings[0].contains("camera busy"))
    }

    @Test
    fun switchCameraSkipsMutationWhenSessionBecomesStaleWhileWaitingForMutex() = runBlocking {
        val mutex = Mutex()
        val leaveLocked = CompletableDeferred<Unit>()
        val finishLeave = CompletableDeferred<Unit>()
        var sessionActive = true
        var trackLookupCalled = false
        var facingUpdated = false

        val leaveJob = launch(Dispatchers.Default) {
            mutex.withLock {
                leaveLocked.complete(Unit)
                finishLeave.await()
                sessionActive = false
            }
        }

        leaveLocked.await()

        val switchJob = launch(Dispatchers.Default) {
            val outcome = switchCameraWithSync(
                mediaPublishMutex = mutex,
                isSessionActive = { sessionActive },
                isInitialConnectCompleted = { true },
                isCameraActive = { true },
                getLiveCameraTrack = {
                    trackLookupCalled = true
                    "live-track"
                },
                switchLiveTrack = {},
                updateCameraFacing = { facingUpdated = true },
                onWarning = {},
            )
            assertEquals(SwitchCameraOutcome.STALE_SESSION, outcome)
        }

        finishLeave.complete(Unit)
        leaveJob.join()
        switchJob.join()

        assertFalse(trackLookupCalled)
        assertFalse(facingUpdated)
    }

    // ---- Wave 3 Bug #1: republishAfterReconnect defers camera while Probe is pending ----

    @Test
    fun reconnectDefersCameraWhenProbePendingAndCameraWasActive() {
        val state = CallNetworkProfileState()
        state.onJoinStarted(
            effectiveMode = EFFECTIVE_MODE_NORMAL,
            probePending = false,
            withVideo = false,
        )
        assertFalse(state.shouldStartCameraOnInitialConnect())

        // Airplane -> Cellular enters Probe before refreshToken reconnect completes.
        state.onNetworkProfileUpdated(
            mode = EFFECTIVE_MODE_NORMAL,
            probePending = true,
            consumeDeferredCamera = false,
        )

        val action = resolveReconnectCameraAction(
            networkProfileState = state,
            cameraActive = true,
        )

        assertEquals(ReconnectCameraAction.DEFERRED_FOR_PROBE, action)
        assertTrue(state.isInitialConnectCompleted())
        assertTrue(state.hasDeferredCamera())

        // Once Probe finishes, deferred camera is ready to start.
        state.onNetworkProfileUpdated(
            mode = EFFECTIVE_MODE_NORMAL,
            probePending = false,
            consumeDeferredCamera = false,
        )
        assertTrue(state.consumePendingCameraStartIfReady())
        assertFalse(state.hasDeferredCamera())
    }

    @Test
    fun reconnectDeferredCameraRespectsCancellationDuringProbe() {
        val state = CallNetworkProfileState()
        state.onJoinStarted(
            effectiveMode = EFFECTIVE_MODE_NORMAL,
            probePending = false,
            withVideo = false,
        )
        state.shouldStartCameraOnInitialConnect()
        state.onNetworkProfileUpdated(
            mode = EFFECTIVE_MODE_NORMAL,
            probePending = true,
            consumeDeferredCamera = false,
        )

        assertEquals(
            ReconnectCameraAction.DEFERRED_FOR_PROBE,
            resolveReconnectCameraAction(state, cameraActive = true),
        )
        assertTrue(state.hasDeferredCamera())

        // User turns camera off while still in Probe.
        assertFalse(state.onCameraRequested(false))
        assertFalse(state.hasDeferredCamera())

        // Probe finishes: camera must stay off.
        state.onNetworkProfileUpdated(
            mode = EFFECTIVE_MODE_NORMAL,
            probePending = false,
            consumeDeferredCamera = false,
        )
        assertFalse(state.consumePendingCameraStartIfReady())
    }

    @Test
    fun reconnectStartsCameraImmediatelyWhenProbeNotPending() {
        val state = CallNetworkProfileState()
        state.onJoinStarted(
            effectiveMode = EFFECTIVE_MODE_NORMAL,
            probePending = false,
            withVideo = false,
        )
        state.shouldStartCameraOnInitialConnect()

        assertEquals(
            ReconnectCameraAction.START_NOW,
            resolveReconnectCameraAction(state, cameraActive = true),
        )
        assertFalse(state.hasDeferredCamera())

        // Pending initial camera also starts when Probe is not pending.
        val pendingState = CallNetworkProfileState()
        pendingState.onJoinStarted(
            effectiveMode = EFFECTIVE_MODE_NORMAL,
            probePending = false,
            withVideo = true,
        )
        assertEquals(
            ReconnectCameraAction.START_NOW,
            resolveReconnectCameraAction(pendingState, cameraActive = false),
        )
        assertFalse(pendingState.hasDeferredCamera())
    }

    @Test
    fun reconnectSkipsCameraWhenBackgroundedOrProbeKeepsPendingCameraDeferred() {
        val bgState = CallNetworkProfileState()
        bgState.onJoinStarted(
            effectiveMode = EFFECTIVE_MODE_NORMAL,
            probePending = false,
            withVideo = true,
        )
        bgState.onAppForegroundChanged(false)
        assertEquals(
            ReconnectCameraAction.NONE,
            resolveReconnectCameraAction(bgState, cameraActive = true),
        )
        assertFalse(bgState.hasDeferredCamera())

        val probePendingOnly = CallNetworkProfileState()
        probePendingOnly.onJoinStarted(
            effectiveMode = EFFECTIVE_MODE_NORMAL,
            probePending = true,
            withVideo = true,
        )
        assertEquals(
            ReconnectCameraAction.NONE,
            resolveReconnectCameraAction(probePendingOnly, cameraActive = false),
        )
        assertTrue(probePendingOnly.hasDeferredCamera())
    }

    // ---- Wave 3 Bug #2: setNetworkProfile skips track republish when room is not CONNECTED ----

    @Test
    fun networkProfileUpdatesDefaultsButSkipsRepublishWhenDisconnectedOrReconnecting() = runBlocking {
        for (roomState in listOf("DISCONNECTED", "RECONNECTING")) {
            val state = CallNetworkProfileState()
            state.onJoinStarted(
                effectiveMode = EFFECTIVE_MODE_NORMAL,
                probePending = true,
                withVideo = true,
            )
            state.shouldStartCameraOnInitialConnect()
            assertTrue(state.hasDeferredCamera())

            // Profile changes while offline/reconnecting.
            state.onNetworkProfileUpdated(
                mode = EFFECTIVE_MODE_SURVIVAL,
                probePending = false,
                consumeDeferredCamera = false,
            )

            val appliedDefaults = mutableListOf<Pair<Boolean, Boolean>>()
            var republishCalled = false
            val errors = mutableListOf<String>()

            val outcome = applyNetworkProfileLocked(
                isSessionActive = { true },
                networkProfileState = state,
                hasRoom = true,
                isRoomConnected = { roomState == "CONNECTED" },
                applyPublishDefaults = { lowBw, survival ->
                    appliedDefaults.add(lowBw to survival)
                },
                republishConnectedTracks = { _, _ ->
                    republishCalled = true
                    errors.add("should not emit error while $roomState")
                },
            )

            assertEquals(NetworkProfileRepublishOutcome.SKIPPED_ROOM_NOT_CONNECTED, outcome)
            assertEquals(listOf(true to true), appliedDefaults)
            assertFalse(republishCalled)
            assertTrue(errors.isEmpty())
            // Deferred camera must remain pending for subsequent reconnect.
            assertTrue(state.hasDeferredCamera())
        }
    }

    @Test
    fun networkProfileSkipsRepublishWhenRoomIsNull() = runBlocking {
        val state = CallNetworkProfileState()
        state.onJoinStarted(
            effectiveMode = EFFECTIVE_MODE_NORMAL,
            probePending = false,
            withVideo = false,
        )
        state.shouldStartCameraOnInitialConnect()
        state.onNetworkProfileUpdated(
            mode = EFFECTIVE_MODE_SURVIVAL,
            probePending = false,
            consumeDeferredCamera = false,
        )

        var defaultsCalled = false
        var republishCalled = false

        val outcome = applyNetworkProfileLocked(
            isSessionActive = { true },
            networkProfileState = state,
            hasRoom = false,
            isRoomConnected = { false },
            applyPublishDefaults = { _, _ -> defaultsCalled = true },
            republishConnectedTracks = { _, _ -> republishCalled = true },
        )

        assertEquals(NetworkProfileRepublishOutcome.SKIPPED_ROOM_NOT_CONNECTED, outcome)
        assertFalse(defaultsCalled)
        assertFalse(republishCalled)
        assertTrue(state.isSurvival())
    }

    @Test
    fun networkProfileAppliesDefaultsAndRepublishesWhenConnected() = runBlocking {
        val state = CallNetworkProfileState()
        state.onJoinStarted(
            effectiveMode = EFFECTIVE_MODE_NORMAL,
            probePending = false,
            withVideo = false,
        )
        state.shouldStartCameraOnInitialConnect()
        state.onNetworkProfileUpdated(
            mode = EFFECTIVE_MODE_SURVIVAL,
            probePending = false,
            consumeDeferredCamera = false,
        )

        val appliedDefaults = mutableListOf<Pair<Boolean, Boolean>>()
        val republished = mutableListOf<Pair<Boolean, Boolean>>()

        val outcome = applyNetworkProfileLocked(
            isSessionActive = { true },
            networkProfileState = state,
            hasRoom = true,
            isRoomConnected = { true },
            applyPublishDefaults = { lowBw, survival ->
                appliedDefaults.add(lowBw to survival)
            },
            republishConnectedTracks = { lowBw, survival ->
                republished.add(lowBw to survival)
            },
        )

        assertEquals(NetworkProfileRepublishOutcome.APPLIED, outcome)
        assertEquals(listOf(true to true), appliedDefaults)
        assertEquals(listOf(true to true), republished)
    }

    @Test
    fun networkProfileSkipsWhenSessionStaleOrBeforeInitialConnect() = runBlocking {
        val state = CallNetworkProfileState()
        state.onJoinStarted(
            effectiveMode = EFFECTIVE_MODE_SURVIVAL,
            probePending = false,
            withVideo = false,
        )

        var defaultsCalled = false
        var republishCalled = false

        val preConnect = applyNetworkProfileLocked(
            isSessionActive = { true },
            networkProfileState = state,
            hasRoom = true,
            isRoomConnected = { true },
            applyPublishDefaults = { _, _ -> defaultsCalled = true },
            republishConnectedTracks = { _, _ -> republishCalled = true },
        )
        assertEquals(NetworkProfileRepublishOutcome.PRE_INITIAL_CONNECT, preConnect)
        assertFalse(defaultsCalled)
        assertFalse(republishCalled)

        state.shouldStartCameraOnInitialConnect()
        val stale = applyNetworkProfileLocked(
            isSessionActive = { false },
            networkProfileState = state,
            hasRoom = true,
            isRoomConnected = { true },
            applyPublishDefaults = { _, _ -> defaultsCalled = true },
            republishConnectedTracks = { _, _ -> republishCalled = true },
        )
        assertEquals(NetworkProfileRepublishOutcome.STALE_SESSION, stale)
        assertFalse(defaultsCalled)
        assertFalse(republishCalled)
    }

    // ---- O1 E4: Survival AV1 320x180@6fps@32kbps with VP8 backup vs Normal Zero Degradation ----

    @Test
    fun videoTrackDefaultsSurvivalUsesAv1WithVp8Backup32k6fpsNoSimulcast() {
        val publish = LiveKitBridge.buildVideoTrackPublishDefaults(survival = true)
        val expectedEncoding = VideoEncoding(maxBitrate = 32_000, maxFps = 6)

        assertFalse(publish.simulcast)
        assertNull(publish.simulcastLayers)
        assertEquals(VideoCodec.AV1.codecName, publish.videoCodec)
        assertEquals(expectedEncoding, publish.videoEncoding)
        assertEquals(
            BackupVideoCodec(
                codec = VideoCodec.VP8.codecName,
                encoding = expectedEncoding,
                simulcast = false,
            ),
            publish.backupCodec,
        )

        val capture = LiveKitBridge.buildVideoTrackCaptureDefaults(
            facing = CameraPosition.FRONT,
            survival = true,
        )
        assertEquals(CameraPosition.FRONT, capture.position)
        assertEquals(
            VideoCaptureParameter(width = 320, height = 180, maxFps = 6),
            capture.captureParams,
        )
    }

    @Test
    fun videoTrackDefaultsNormalUsesH264WithVp8BackupAndCappedSimulcastLayers() {
        val publish = LiveKitBridge.buildVideoTrackPublishDefaults(survival = false)
        val expectedTopEncoding = VideoEncoding(maxBitrate = 1_200_000, maxFps = 30)

        assertTrue(publish.simulcast)
        assertEquals(VideoCodec.H264.codecName, publish.videoCodec)
        assertEquals(expectedTopEncoding, publish.videoEncoding)
        assertEquals(
            BackupVideoCodec(
                codec = VideoCodec.VP8.codecName,
                encoding = expectedTopEncoding,
                simulcast = true,
            ),
            publish.backupCodec,
        )

        val layers = publish.simulcastLayers
        assertNotNull(layers)
        assertEquals(3, layers!!.size)
        assertEquals(
            VideoCaptureParameter(width = 320, height = 180, maxFps = 8),
            layers[0].capture,
        )
        assertEquals(
            VideoEncoding(maxBitrate = 48_000, maxFps = 8),
            layers[0].encoding,
        )
        assertEquals(
            VideoCaptureParameter(width = 640, height = 360, maxFps = 30),
            layers[1].capture,
        )
        assertEquals(
            VideoEncoding(maxBitrate = 300_000, maxFps = 30),
            layers[1].encoding,
        )
        assertEquals(
            VideoCaptureParameter(width = 1280, height = 720, maxFps = 30),
            layers[2].capture,
        )
        assertEquals(expectedTopEncoding, layers[2].encoding)

        val capture = LiveKitBridge.buildVideoTrackCaptureDefaults(
            facing = CameraPosition.BACK,
            survival = false,
        )
        assertEquals(LocalVideoTrackOptions(position = CameraPosition.BACK), capture)
    }

    // ---- F2: Reconnected re-applies network profile diff & deferred camera skipped during RECONNECTING ----

    @Test
    fun networkProfileDiffAndDeferredCameraApplyAfterReconnected() = runBlocking {
        val state = CallNetworkProfileState()
        state.onJoinStarted(
            effectiveMode = EFFECTIVE_MODE_NORMAL,
            probePending = true,
            withVideo = true,
        )
        state.shouldStartCameraOnInitialConnect()
        assertTrue(state.hasDeferredCamera())

        var appliedLowBwAudio: Boolean? = false
        var appliedSurvivalVideo: Boolean? = false
        var roomConnected = false
        val appliedDefaults = mutableListOf<Pair<Boolean, Boolean>>()
        val republishedMic = mutableListOf<Boolean>()
        var deferredCameraStarted = 0

        // 1. Profile switches to Survival and Probe ends while room is RECONNECTING.
        state.onNetworkProfileUpdated(
            mode = EFFECTIVE_MODE_SURVIVAL,
            probePending = false,
            consumeDeferredCamera = false,
        )

        suspend fun runApply(): NetworkProfileRepublishOutcome = applyNetworkProfileLocked(
            isSessionActive = { true },
            networkProfileState = state,
            hasRoom = true,
            isRoomConnected = { roomConnected },
            applyPublishDefaults = { lowBw, survival ->
                appliedDefaults.add(lowBw to survival)
            },
            republishConnectedTracks = { lowBw, survival ->
                if (appliedLowBwAudio != lowBw) {
                    republishedMic.add(lowBw)
                    appliedLowBwAudio = lowBw
                }
                val startDeferred = state.consumePendingCameraStartIfReady()
                appliedSurvivalVideo = survival
                if (startDeferred) {
                    deferredCameraStarted += 1
                }
            },
        )

        assertEquals(NetworkProfileRepublishOutcome.SKIPPED_ROOM_NOT_CONNECTED, runApply())
        assertEquals(listOf(true to true), appliedDefaults)
        assertTrue(republishedMic.isEmpty())
        assertEquals(0, deferredCameraStarted)
        assertEquals(false, appliedLowBwAudio)
        assertEquals(false, appliedSurvivalVideo)
        assertTrue(state.hasDeferredCamera())

        // 2. SDK emits RoomEvent.Reconnected (room is now CONNECTED) -> re-run applies diff + deferred camera.
        roomConnected = true
        assertEquals(NetworkProfileRepublishOutcome.APPLIED, runApply())
        assertEquals(listOf(true to true, true to true), appliedDefaults)
        assertEquals(listOf(true), republishedMic)
        assertEquals(1, deferredCameraStarted)
        assertEquals(true, appliedLowBwAudio)
        assertEquals(true, appliedSurvivalVideo)
        assertFalse(state.hasDeferredCamera())

        // 3. Re-running with no further diff is idempotent (no duplicate mic republish or camera start).
        assertEquals(NetworkProfileRepublishOutcome.APPLIED, runApply())
        assertEquals(listOf(true), republishedMic)
        assertEquals(1, deferredCameraStarted)
    }

    // ---- F1: Camera FGS promotion failure stops camera and emits camera_failed for active session ----

    @Test
    fun cameraFgsPromotionFailureStopsCameraAndEmitsCameraFailedForActiveSession() {
        var stopCalls = 0
        val emittedSessions = mutableListOf<Long>()

        handleCameraFgsPromotionFailed(
            activeSessionId = 42L,
            stopCamera = { stopCalls += 1 },
            emitCameraFailed = { sid -> emittedSessions.add(sid) },
        )

        assertEquals(1, stopCalls)
        assertEquals(listOf(42L), emittedSessions)

        // When no call session is active (sid <= 0), camera is still stopped without emitting camera_failed.
        handleCameraFgsPromotionFailed(
            activeSessionId = 0L,
            stopCamera = { stopCalls += 1 },
            emitCameraFailed = { sid -> emittedSessions.add(sid) },
        )

        assertEquals(2, stopCalls)
        assertEquals(listOf(42L), emittedSessions)
    }

    // ---- Wave 4: Backgrounding while setCameraEnabled(true) is in flight ----

    @Test
    fun cameraStartRollsBackWhenAppBackgroundedDuringCameraOpen() = runBlocking {
        val openingStarted = CompletableDeferred<Unit>()
        val finishOpening = CompletableDeferred<Unit>()
        var inBackground = false
        var cameraStarting = false
        var cameraActive = false
        var disableTrackCalls = 0
        var backgroundRollbackCalls = 0
        var failedRollbackCalls = 0
        var observedStartingInFlight = false

        val job = launch(Dispatchers.Default) {
            val outcome = enableCameraWithBackgroundGuard(
                isSessionActive = { true },
                isAppInBackground = { inBackground },
                setCameraStarting = { starting -> cameraStarting = starting },
                enableCameraTrack = {
                    openingStarted.complete(Unit)
                    finishOpening.await()
                    true
                },
                disableCameraTrack = { disableTrackCalls += 1 },
                onCameraEnabled = { cameraActive = true },
                onRollbackBackground = {
                    cameraActive = false
                    backgroundRollbackCalls += 1
                },
                onRollbackFailed = { failedRollbackCalls += 1 },
                onWarning = {},
            )
            assertEquals(CameraEnableOutcome.ROLLED_BACK_BACKGROUND, outcome)
        }

        openingStarted.await()
        observedStartingInFlight = cameraStarting
        inBackground = true
        finishOpening.complete(Unit)
        job.join()

        assertTrue(observedStartingInFlight)
        assertFalse(cameraStarting)
        assertFalse(cameraActive)
        assertEquals(1, disableTrackCalls)
        assertEquals(1, backgroundRollbackCalls)
        assertEquals(0, failedRollbackCalls)
    }

    @Test
    fun cameraStartSucceedsInForegroundAndKeepsStartingFlagUntilActive() = runBlocking {
        var cameraStarting = false
        var cameraActive = false
        var startingWhenActivated = false
        var disableTrackCalls = 0
        var backgroundRollbackCalls = 0

        val outcome = enableCameraWithBackgroundGuard(
            isSessionActive = { true },
            isAppInBackground = { false },
            setCameraStarting = { starting -> cameraStarting = starting },
            enableCameraTrack = { true },
            disableCameraTrack = { disableTrackCalls += 1 },
            onCameraEnabled = {
                startingWhenActivated = cameraStarting
                cameraActive = true
            },
            onRollbackBackground = { backgroundRollbackCalls += 1 },
            onRollbackFailed = {},
            onWarning = {},
        )

        assertEquals(CameraEnableOutcome.ENABLED, outcome)
        assertTrue(startingWhenActivated)
        assertFalse(cameraStarting)
        assertTrue(cameraActive)
        assertEquals(0, disableTrackCalls)
        assertEquals(0, backgroundRollbackCalls)
    }

    // ---- Wave 5: FGS camera upgrade before opening camera (ResumeLocalCamera / auto-resume) ----

    @Test
    fun cameraStartUpgradesFgsWhenNotDesiredWithVideoAndEnablesCamera() = runBlocking {
        val events = mutableListOf<String>()
        var fgsUpgraded = false
        var rollbackFailedCalls = 0

        val outcome = enableCameraWithBackgroundGuard(
            isSessionActive = { true },
            isAppInBackground = { false },
            setCameraStarting = {},
            isCameraFgsUpgraded = { fgsUpgraded },
            upgradeCameraFgs = {
                fgsUpgraded = true
                events.add("upgrade_fgs")
            },
            enableCameraTrack = {
                assertTrue(fgsUpgraded)
                events.add("enable_track")
                true
            },
            disableCameraTrack = {},
            onCameraEnabled = { events.add("camera_enabled") },
            onRollbackBackground = {},
            onRollbackFailed = { rollbackFailedCalls += 1 },
            onWarning = {},
        )

        assertEquals(CameraEnableOutcome.ENABLED, outcome)
        assertTrue(fgsUpgraded)
        assertEquals(listOf("upgrade_fgs", "enable_track", "camera_enabled"), events)
        assertEquals(0, rollbackFailedCalls)
    }

    @Test
    fun cameraStartSkipsFgsUpgradeWhenAlreadyDesiredWithVideo() = runBlocking {
        var upgradeCalls = 0
        var enableCalls = 0

        val outcome = enableCameraWithBackgroundGuard(
            isSessionActive = { true },
            isAppInBackground = { false },
            setCameraStarting = {},
            isCameraFgsUpgraded = { true },
            upgradeCameraFgs = { upgradeCalls += 1 },
            enableCameraTrack = {
                enableCalls += 1
                true
            },
            disableCameraTrack = {},
            onCameraEnabled = {},
            onRollbackBackground = {},
            onRollbackFailed = {},
            onWarning = {},
        )

        assertEquals(CameraEnableOutcome.ENABLED, outcome)
        assertEquals(0, upgradeCalls)
        assertEquals(1, enableCalls)
    }

    @Test
    fun cameraStartRollsBackAndDoesNotOpenCameraWhenFgsUpgradeThrowsSecurityException() = runBlocking {
        var enableCalls = 0
        var cameraEnabled = false
        var rollbackFailedCalls = 0
        val warnings = mutableListOf<String>()

        val outcome = enableCameraWithBackgroundGuard(
            isSessionActive = { true },
            isAppInBackground = { false },
            setCameraStarting = {},
            isCameraFgsUpgraded = { false },
            upgradeCameraFgs = { throw SecurityException("CAMERA permission not granted") },
            enableCameraTrack = {
                enableCalls += 1
                true
            },
            disableCameraTrack = {},
            onCameraEnabled = { cameraEnabled = true },
            onRollbackBackground = {},
            onRollbackFailed = { rollbackFailedCalls += 1 },
            onWarning = { warnings.add(it) },
        )

        assertEquals(CameraEnableOutcome.FAILED, outcome)
        assertEquals(0, enableCalls)
        assertFalse(cameraEnabled)
        assertEquals(1, rollbackFailedCalls)
        assertTrue(warnings.any { it.contains("CAMERA permission not granted") })
    }

    @Test
    fun cameraStartRollsBackWhenFgsUpgradeThrowsStartNotAllowed() = runBlocking {
        var enableCalls = 0
        var rollbackFailedCalls = 0
        val warnings = mutableListOf<String>()

        val outcome = enableCameraWithBackgroundGuard(
            isSessionActive = { true },
            isAppInBackground = { false },
            setCameraStarting = {},
            isCameraFgsUpgraded = { false },
            upgradeCameraFgs = { throw IllegalStateException("ForegroundServiceStartNotAllowed") },
            enableCameraTrack = {
                enableCalls += 1
                true
            },
            disableCameraTrack = {},
            onCameraEnabled = {},
            onRollbackBackground = {},
            onRollbackFailed = { rollbackFailedCalls += 1 },
            onWarning = { warnings.add(it) },
        )

        assertEquals(CameraEnableOutcome.FAILED, outcome)
        assertEquals(0, enableCalls)
        assertEquals(1, rollbackFailedCalls)
        assertTrue(warnings.any { it.contains("ForegroundServiceStartNotAllowed") })
    }

    // ---- Wave 5: setNetworkProfile camera republish failure recovery ----

    @Test
    fun cameraRepublishReattachesPreviewWhenErrorLeavesLiveTrack() = runBlocking {
        var detachCalls = 0
        var startCalls = 0
        var reattachCalls = 0
        var rollbackCalls = 0
        val warnings = mutableListOf<String>()

        val outcome = republishCameraForProfile(
            isSessionActive = { true },
            isAppInBackground = { false },
            detachLocalPreview = { detachCalls += 1 },
            unpublishExistingCamera = { throw IllegalStateException("unpublish rejected") },
            startLocalCamera = { startCalls += 1 },
            hasLiveCameraTrack = { true },
            reattachLocalPreview = { reattachCalls += 1 },
            rollbackFailedCameraStart = { rollbackCalls += 1 },
            onWarning = { warnings.add(it) },
        )

        assertEquals(CameraRepublishOutcome.REATTACHED_EXISTING, outcome)
        assertEquals(1, detachCalls)
        assertEquals(0, startCalls)
        assertEquals(1, reattachCalls)
        assertEquals(0, rollbackCalls)
        assertTrue(warnings.any { it.contains("unpublish rejected") })
    }

    @Test
    fun cameraRepublishRollsBackWhenErrorLeavesNoLiveTrack() = runBlocking {
        var detachCalls = 0
        var reattachCalls = 0
        var rollbackCalls = 0
        val warnings = mutableListOf<String>()

        val outcome = republishCameraForProfile(
            isSessionActive = { true },
            isAppInBackground = { false },
            detachLocalPreview = { detachCalls += 1 },
            unpublishExistingCamera = { throw IllegalStateException("track stopped") },
            startLocalCamera = {},
            hasLiveCameraTrack = { false },
            reattachLocalPreview = { reattachCalls += 1 },
            rollbackFailedCameraStart = { rollbackCalls += 1 },
            onWarning = { warnings.add(it) },
        )

        assertEquals(CameraRepublishOutcome.ROLLED_BACK, outcome)
        assertEquals(1, detachCalls)
        assertEquals(0, reattachCalls)
        assertEquals(1, rollbackCalls)
        assertTrue(warnings.any { it.contains("track stopped") })
    }

    @Test
    fun cameraRepublishSucceedsOnNormalTransition() = runBlocking {
        val events = mutableListOf<String>()
        var reattachCalls = 0
        var rollbackCalls = 0

        val outcome = republishCameraForProfile(
            isSessionActive = { true },
            isAppInBackground = { false },
            detachLocalPreview = { events.add("detach") },
            unpublishExistingCamera = { events.add("unpublish") },
            startLocalCamera = { events.add("start") },
            hasLiveCameraTrack = { true },
            reattachLocalPreview = { reattachCalls += 1 },
            rollbackFailedCameraStart = { rollbackCalls += 1 },
            onWarning = {},
        )

        assertEquals(CameraRepublishOutcome.REPUBLISHED, outcome)
        assertEquals(listOf("detach", "unpublish", "start"), events)
        assertEquals(0, reattachCalls)
        assertEquals(0, rollbackCalls)
    }

    @Test
    fun cameraRepublishSkipsErrorRecoveryWhenSessionBecomesStale() = runBlocking {
        var sessionActive = true
        var reattachCalls = 0
        var rollbackCalls = 0

        val outcome = republishCameraForProfile(
            isSessionActive = { sessionActive },
            isAppInBackground = { false },
            detachLocalPreview = {},
            unpublishExistingCamera = {
                sessionActive = false
                throw IllegalStateException("room closed")
            },
            startLocalCamera = {},
            hasLiveCameraTrack = { false },
            reattachLocalPreview = { reattachCalls += 1 },
            rollbackFailedCameraStart = { rollbackCalls += 1 },
            onWarning = {},
        )

        assertEquals(CameraRepublishOutcome.STALE_SESSION, outcome)
        assertEquals(0, reattachCalls)
        assertEquals(0, rollbackCalls)
    }

    // ---- Opt-2A: JavaAudioDeviceModule low-latency audio on Android API 26+ ----

    @Test
    fun configureJavaAudioDeviceModuleEnablesLowLatencyOnApi26AndAbove() {
        val hwNsValues = mutableListOf<Boolean>()
        val lowLatencyValues = mutableListOf<Boolean>()

        configureJavaAudioDeviceModule(
            sdkInt = 26,
            setUseHardwareNoiseSuppressor = { hwNsValues.add(it) },
            setUseLowLatency = { lowLatencyValues.add(it) },
        )

        assertEquals(listOf(false), hwNsValues)
        assertEquals(listOf(true), lowLatencyValues)
    }

    @Test
    fun configureJavaAudioDeviceModuleSkipsLowLatencyBelowApi26() {
        val hwNsValues = mutableListOf<Boolean>()
        val lowLatencyValues = mutableListOf<Boolean>()

        configureJavaAudioDeviceModule(
            sdkInt = 25,
            setUseHardwareNoiseSuppressor = { hwNsValues.add(it) },
            setUseLowLatency = { lowLatencyValues.add(it) },
        )

        assertEquals(listOf(false), hwNsValues)
        assertTrue(lowLatencyValues.isEmpty())
    }
}
