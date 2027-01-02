package dev.rudis.app

import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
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
}
