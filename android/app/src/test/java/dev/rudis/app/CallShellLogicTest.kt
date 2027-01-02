package dev.rudis.app

import android.content.pm.ServiceInfo
import android.media.AudioDeviceInfo
import android.media.AudioManager
import com.twilio.audioswitch.AudioDevice
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import java.nio.ByteBuffer
import java.util.Collections

class CallShellLogicTest {

    // ---- 1. CallForegroundService FGS type resolution ----

    @Test
    fun fgsTypeUsesCameraOnlyWhenVideoAndPermissionGranted() {
        val micOnly = ServiceInfo.FOREGROUND_SERVICE_TYPE_MICROPHONE
        val micAndCam =
            ServiceInfo.FOREGROUND_SERVICE_TYPE_MICROPHONE or ServiceInfo.FOREGROUND_SERVICE_TYPE_CAMERA

        assertEquals(micAndCam, resolveCallFgsType(withVideo = true, hasCameraPermission = true))
        assertEquals(micOnly, resolveCallFgsType(withVideo = true, hasCameraPermission = false))
        assertEquals(micOnly, resolveCallFgsType(withVideo = false, hasCameraPermission = true))
        assertEquals(micOnly, resolveCallFgsType(withVideo = false, hasCameraPermission = false))
    }

    @Test
    fun fgsDowngradeBeforeOnStartCommandCancelsPendingCameraPromotion() {
        CallForegroundService.onStopRequested()
        assertFalse(CallForegroundService.isDesiredWithVideo())

        // 1. tryStart(withVideo = true) queues ACTION_START(EXTRA_WITH_VIDEO = true) while running == false.
        CallForegroundService.onStartRequested(effectiveVideo = true)
        assertTrue(CallForegroundService.isDesiredWithVideo())
        assertTrue(CallForegroundService.resolveStartWithVideo(intentWithVideo = true))

        // 2. downgradeToMicrophone() arrives before onStartCommand runs (running is still false).
        CallForegroundService.onDowngradeMicrophoneRequested()
        assertFalse(CallForegroundService.isDesiredWithVideo())

        // 3. Queued ACTION_START(EXTRA_WITH_VIDEO = true) must NOT promote CAMERA.
        val effectiveVideo = CallForegroundService.resolveStartWithVideo(intentWithVideo = true)
        assertFalse(effectiveVideo)
        assertEquals(
            ServiceInfo.FOREGROUND_SERVICE_TYPE_MICROPHONE,
            resolveCallFgsType(withVideo = effectiveVideo, hasCameraPermission = true),
        )

        // 4. upgradeToCamera sets desiredWithVideo = true, and stop resets it back to false.
        CallForegroundService.onUpgradeCameraRequested()
        assertTrue(CallForegroundService.resolveStartWithVideo(intentWithVideo = true))
        CallForegroundService.onStopRequested()
        assertFalse(CallForegroundService.resolveStartWithVideo(intentWithVideo = true))
    }

    @Test
    fun fgsDowngradeThenUpgradeBeforeDowngradeIntentKeepsCameraDesired() {
        CallForegroundService.onStopRequested()
        CallForegroundService.onStartRequested(effectiveVideo = true)

        // 1. Normal downgrade without subsequent upgrade resolves to microphone-only.
        CallForegroundService.onDowngradeMicrophoneRequested()
        assertFalse(CallForegroundService.isDesiredWithVideo())
        assertFalse(CallForegroundService.resolveDowngradeWithVideo())
        assertEquals(
            ServiceInfo.FOREGROUND_SERVICE_TYPE_MICROPHONE,
            resolveCallFgsType(
                withVideo = CallForegroundService.resolveDowngradeWithVideo(),
                hasCameraPermission = true,
            ),
        )

        // 2. Race: downgradeToMicrophone() queues ACTION_DOWNGRADE_MICROPHONE, then
        // upgradeToCameraOrThrow() runs before onStartCommand processes ACTION_DOWNGRADE_MICROPHONE.
        CallForegroundService.onStartRequested(effectiveVideo = true)
        CallForegroundService.onDowngradeMicrophoneRequested()
        CallForegroundService.onUpgradeCameraRequested()
        assertTrue(CallForegroundService.isDesiredWithVideo())

        // 3. Delayed ACTION_DOWNGRADE_MICROPHONE must preserve desiredWithVideo == true.
        val downgradeEffectiveVideo = CallForegroundService.resolveDowngradeWithVideo()
        assertTrue(downgradeEffectiveVideo)
        assertTrue(CallForegroundService.isDesiredWithVideo())

        // 4. Subsequent ACTION_UPGRADE_CAMERA still promotes MICROPHONE | CAMERA.
        val upgradeEffectiveVideo = CallForegroundService.resolveStartWithVideo(intentWithVideo = true)
        assertTrue(upgradeEffectiveVideo)
        assertEquals(
            ServiceInfo.FOREGROUND_SERVICE_TYPE_MICROPHONE or ServiceInfo.FOREGROUND_SERVICE_TYPE_CAMERA,
            resolveCallFgsType(withVideo = upgradeEffectiveVideo, hasCameraPermission = true),
        )

        CallForegroundService.onStopRequested()
    }

    @Test
    fun fgsUpdateMuteStateBeforeOnStartCommandIsNotOverwrittenByStaleStartExtra() {
        CallForegroundService.onStopRequested()
        assertFalse(CallForegroundService.isDesiredMuted())

        // 1. tryStart(muted = false) queues ACTION_START(EXTRA_MUTED = false) while running == false.
        CallForegroundService.onStartRequested(effectiveVideo = false, muted = false)
        assertFalse(CallForegroundService.isDesiredMuted())

        // 2. updateMuteState(muted = true) arrives before onStartCommand(ACTION_START) runs.
        CallForegroundService.onMuteStateUpdated(true)
        assertTrue(CallForegroundService.isDesiredMuted())

        // 3. Delayed ACTION_START must resolve desiredMuted == true, not stale EXTRA_MUTED == false.
        assertTrue(CallForegroundService.resolveEffectiveMuted())
        assertEquals(
            CallForegroundService.LABEL_STATUS_MUTED,
            CallForegroundService.resolveNotificationStatus(CallForegroundService.resolveEffectiveMuted()),
        )

        // 4. Subsequent unmute before ACTION_UPDATE_STATE also wins via desiredMuted.
        CallForegroundService.onMuteStateUpdated(false)
        assertFalse(CallForegroundService.resolveEffectiveMuted())
        assertEquals(
            CallForegroundService.LABEL_STATUS_ACTIVE,
            CallForegroundService.resolveNotificationStatus(CallForegroundService.resolveEffectiveMuted()),
        )

        CallForegroundService.onStopRequested()
        assertFalse(CallForegroundService.isDesiredMuted())
    }

    @Test
    fun fgsToggleMuteWaitsForRustConfirmationInsteadOfOptimisticStatusFlip() {
        CallForegroundService.onStopRequested()
        CallForegroundService.onStartRequested(effectiveVideo = false, muted = false)

        // User is deafened -> Rust pushes effective mute = true.
        CallForegroundService.onMuteStateUpdated(true)
        assertTrue(CallForegroundService.isDesiredMuted())
        assertTrue(CallForegroundService.isCurrentMuted())

        // Tapping notification mute button dispatches set_muted(false) to Rust without
        // optimistically flipping notification state to unmuted.
        val dispatchedTargets = mutableListOf<Boolean>()
        val sent = CallForegroundService.onToggleMuteRequested { targetMuted ->
            dispatchedTargets.add(targetMuted)
            true
        }
        assertTrue(sent)
        assertEquals(listOf(false), dispatchedTargets)
        assertTrue(CallForegroundService.isDesiredMuted())
        assertTrue(CallForegroundService.isCurrentMuted())
        assertEquals(
            CallForegroundService.LABEL_STATUS_MUTED,
            CallForegroundService.resolveNotificationStatus(CallForegroundService.resolveEffectiveMuted()),
        )

        // If Rust keeps effective mute == true (e.g. still deafened), state stays muted.
        CallForegroundService.onMuteStateUpdated(true)
        assertTrue(CallForegroundService.resolveEffectiveMuted())

        // Once Rust confirms effective mute == false, notification state updates.
        CallForegroundService.onMuteStateUpdated(false)
        assertFalse(CallForegroundService.resolveEffectiveMuted())
        assertEquals(
            CallForegroundService.LABEL_STATUS_ACTIVE,
            CallForegroundService.resolveNotificationStatus(CallForegroundService.resolveEffectiveMuted()),
        )

        CallForegroundService.onStopRequested()
    }

    @Test
    fun fgsCameraPromotionFallbackToMicrophoneNotifiesAndResetsDesiredVideo() {
        CallForegroundService.onStopRequested()
        CallForegroundService.onUpgradeCameraRequested()
        assertTrue(CallForegroundService.isDesiredWithVideo())

        val startedTypes = mutableListOf<Int>()
        var stopped = false
        var cameraFailNotifications = 0

        val outcome = CallForegroundService.promoteWithFallback(
            withVideo = true,
            hasCameraPermission = true,
            muted = false,
            startForegroundFn = { effectiveVideo, _, fgsType ->
                startedTypes.add(fgsType)
                if (effectiveVideo) {
                    throw SecurityException("CAMERA FGS denied in background")
                }
            },
            stopSelfFn = { stopped = true },
            onCameraPromotionFailed = { cameraFailNotifications += 1 },
        )

        assertEquals(CallForegroundService.Companion.PromoteOutcome.FELL_BACK_TO_MICROPHONE, outcome)
        assertEquals(
            listOf(
                ServiceInfo.FOREGROUND_SERVICE_TYPE_MICROPHONE or ServiceInfo.FOREGROUND_SERVICE_TYPE_CAMERA,
                ServiceInfo.FOREGROUND_SERVICE_TYPE_MICROPHONE,
            ),
            startedTypes,
        )
        assertFalse(stopped)
        assertFalse(CallForegroundService.isDesiredWithVideo())
        assertTrue(CallForegroundService.isRunning())
        assertEquals(1, cameraFailNotifications)

        // If both CAMERA and MICROPHONE fallback fail, service stops AND still notifies camera failure.
        CallForegroundService.onUpgradeCameraRequested()
        assertTrue(CallForegroundService.isDesiredWithVideo())
        var bothFailedStopped = false
        var bothFailedCameraNotifications = 0

        val failedOutcome = CallForegroundService.promoteWithFallback(
            withVideo = true,
            hasCameraPermission = true,
            muted = false,
            startForegroundFn = { _, _, _ ->
                throw SecurityException("FGS start not allowed")
            },
            stopSelfFn = { bothFailedStopped = true },
            onCameraPromotionFailed = { bothFailedCameraNotifications += 1 },
        )

        assertEquals(CallForegroundService.Companion.PromoteOutcome.FAILED_STOPPED, failedOutcome)
        assertTrue(bothFailedStopped)
        assertFalse(CallForegroundService.isDesiredWithVideo())
        assertEquals(1, bothFailedCameraNotifications)

        CallForegroundService.onStopRequested()
    }

    @Test
    fun fgsNotifyCameraPromotionFailedInvokesControllerEvenWithoutActivityCallback() {
        val prevController = RudisApp.callServiceController
        val prevCallback = CallForegroundService.cameraPromotionFailedCallback
        var controllerPromotionFailedCalls = 0
        var legacyStopCalls = 0
        var activityCallbackCalls = 0
        try {
            RudisApp.callServiceController = object : CallServiceController {
                override fun onCameraFgsPromotionFailed() {
                    controllerPromotionFailedCalls += 1
                }

                override fun stopCameraForBackground() {
                    legacyStopCalls += 1
                }
            }
            CallForegroundService.cameraPromotionFailedCallback = null

            // Destroyed Activity (null callback): controller still stops camera and emits camera_failed.
            CallForegroundService.notifyCameraPromotionFailed()
            assertEquals(1, controllerPromotionFailedCalls)
            assertEquals(0, legacyStopCalls)
            assertEquals(0, activityCallbackCalls)

            // Active Activity: both controller and Activity UI callback are invoked.
            CallForegroundService.cameraPromotionFailedCallback = { activityCallbackCalls += 1 }
            CallForegroundService.notifyCameraPromotionFailed()
            assertEquals(2, controllerPromotionFailedCalls)
            assertEquals(0, legacyStopCalls)
            assertEquals(1, activityCallbackCalls)
        } finally {
            RudisApp.callServiceController = prevController
            CallForegroundService.cameraPromotionFailedCallback = prevCallback
        }
    }

    // ---- 2. AudioOutputObserver canonical mapping ----

    @Test
    fun audioOutputMappingProducesCanonicalIdsAndPriorityOrder() {
        val mapped = mapAndroidOutputsToCanonical(
            listOf(
                AudioDeviceDescriptor(AudioDeviceInfo.TYPE_BUILTIN_EARPIECE, "Earpiece"),
                AudioDeviceDescriptor(AudioDeviceInfo.TYPE_BUILTIN_SPEAKER, "Speaker"),
                AudioDeviceDescriptor(AudioDeviceInfo.TYPE_WIRED_HEADSET, "USB-C Headset"),
                AudioDeviceDescriptor(AudioDeviceInfo.TYPE_BLUETOOTH_SCO, "AirPods Pro", "AA:BB"),
                // Duplicate Bluetooth A2DP with same name should deduplicate cleanly
                AudioDeviceDescriptor(AudioDeviceInfo.TYPE_BLUETOOTH_A2DP, "AirPods Pro", "AA:BB"),
                // Unsupported types must be ignored
                AudioDeviceDescriptor(AudioDeviceInfo.TYPE_HDMI, "TV HDMI"),
                AudioDeviceDescriptor(-42, "Bogus"),
            ),
        )

        assertEquals(4, mapped.size)
        assertEquals("bluetooth:airpods_pro", mapped[0].id)
        assertEquals("AirPods Pro", mapped[0].name)
        assertTrue(mapped[0].isDefault)

        assertEquals("wired", mapped[1].id)
        assertEquals("USB-C Headset", mapped[1].name)
        assertFalse(mapped[1].isDefault)

        assertEquals("speaker", mapped[2].id)
        assertEquals(AudioOutputIds.NAME_SPEAKER, mapped[2].name)

        assertEquals("earpiece", mapped[3].id)
        assertEquals(AudioOutputIds.NAME_EARPIECE, mapped[3].name)

        val json = serializeAudioOutputsJson(mapped)
        assertTrue(json.contains("\"id\":\"bluetooth:airpods_pro\""))
        assertTrue(json.contains("\"is_default\":true"))
    }

    @Test
    fun audioOutputMappingHandlesEmptyAndUnknownInputs() {
        assertTrue(mapAndroidOutputsToCanonical(emptyList()).isEmpty())
        assertEquals("[]", serializeAudioOutputsJson(emptyList()))
        assertTrue(
            mapAndroidOutputsToCanonical(
                listOf(
                    AudioDeviceDescriptor(AudioDeviceInfo.TYPE_HDMI, "HDMI"),
                    AudioDeviceDescriptor(9999, "Unknown"),
                ),
            ).isEmpty(),
        )
        assertEquals("bluetooth", canonicalBluetoothId("", ""))
        assertEquals("bluetooth:sony_wh_1000xm5", canonicalBluetoothId("Sony WH-1000XM5"))
    }

    @Test
    fun validateAudioOutputIdRejectsUnknownValues() {
        assertEquals("speaker", validateAudioOutputId("speaker"))
        assertEquals("earpiece", validateAudioOutputId(" earpiece "))
        assertEquals("wired", validateAudioOutputId("wired"))
        assertEquals("bluetooth", validateAudioOutputId("bluetooth"))
        assertEquals("bluetooth:buds", validateAudioOutputId("bluetooth:buds"))

        assertNull(validateAudioOutputId(null))
        assertNull(validateAudioOutputId(""))
        assertNull(validateAudioOutputId("   "))
        assertNull(validateAudioOutputId("bluetooth:"))
        assertNull(validateAudioOutputId("hdmi_out"))
        assertNull(validateAudioOutputId("unknown_device"))
    }

    @Test
    fun audioSwitchDeviceMatchingSupportsExactAndPrefixBluetooth() {
        val bt = AudioDevice.BluetoothHeadset::class.java
            .getDeclaredConstructor(String::class.java)
            .newInstance("Pixel Buds")
        val speaker = AudioDevice.Speakerphone::class.java
            .getDeclaredConstructor()
            .newInstance()
        val earpiece = AudioDevice.Earpiece::class.java
            .getDeclaredConstructor()
            .newInstance()
        val devices = listOf<AudioDevice>(bt, speaker, earpiece)

        val (canonical, activeId) = mapAudioSwitchDevicesToCanonical(devices, bt)
        assertEquals("bluetooth:pixel_buds", activeId)
        assertEquals(3, canonical.size)
        assertTrue(canonical[0].isDefault)

        assertEquals(bt, findAudioSwitchDeviceById(devices, "bluetooth:pixel_buds"))
        assertEquals(bt, findAudioSwitchDeviceById(devices, "bluetooth"))
        assertEquals(speaker, findAudioSwitchDeviceById(devices, "speaker"))
        assertNull(findAudioSwitchDeviceById(devices, "nonexistent_output"))
    }

    // ---- 3. refresh_token state machine & stale session protection ----

    @Test
    fun refreshTokenKeepsRoomOnNetworkDisconnectAndReconnects() {
        val sm = RefreshTokenStateMachine()
        sm.onJoinStarted(callSessionId = 10L, url = "wss://lk.example", token = "tok-1")
        assertTrue(sm.onRoomConnected(10L))

        // While connected, refresh_token only caches token without disconnecting.
        val cached = sm.onRefreshToken(10L, "wss://lk.example", "tok-2", "connected")
        assertEquals(RefreshTokenDecision.TokenCachedOnly, cached)
        assertEquals("tok-2", sm.cachedToken)

        // Network disconnect must keep Room alive for reconnect (no release).
        assertEquals(
            DisconnectHandling.KeepRoomForReconnect,
            sm.onRoomDisconnected(10L, isLocalLeave = false),
        )

        // refresh_token on Disconnected triggers reconnect with latest token.
        val reconnect = sm.onRefreshToken(10L, "wss://lk.example", "tok-3", "disconnected")
        assertEquals(
            RefreshTokenDecision.ReconnectNow(10L, "wss://lk.example", "tok-3"),
            reconnect,
        )
        assertTrue(sm.isReconnectInFlight)

        // Duplicate refresh_token while in-flight is deduplicated.
        val dup = sm.onRefreshToken(10L, "wss://lk.example", "tok-4", "disconnected")
        assertEquals(RefreshTokenDecision.AlreadyInFlight, dup)
        assertEquals("tok-4", sm.cachedToken)

        // First attempt fails -> clears in-flight so retry succeeds.
        assertTrue(sm.onReconnectFinished(10L, success = false))
        assertFalse(sm.isReconnectInFlight)

        val retry = sm.onRefreshToken(10L, "wss://lk.example", "tok-5", "disconnected")
        assertEquals(
            RefreshTokenDecision.ReconnectNow(10L, "wss://lk.example", "tok-5"),
            retry,
        )
        assertTrue(sm.onReconnectFinished(10L, success = true))
        assertFalse(sm.isReconnectInFlight)
    }

    @Test
    fun joinLeaveJoinRaceIgnoresStaleCallSessionCallbacks() {
        val sm = RefreshTokenStateMachine()
        sm.onJoinStarted(callSessionId = 1L, url = "wss://lk.example", token = "tok-a")
        assertTrue(sm.onRoomConnected(1L))
        assertTrue(sm.onLeaveRequested(1L))
        assertEquals(DisconnectHandling.ReleaseRoom, sm.onRoomDisconnected(1L, isLocalLeave = true))
        sm.clearSessionIfMatches(1L)

        // New call session starts immediately (join -> leave -> join).
        sm.onJoinStarted(callSessionId = 2L, url = "wss://lk.example", token = "tok-b")

        // Stale callbacks from session 1 must be ignored and must not mutate session 2.
        assertFalse(sm.onRoomConnected(1L))
        assertFalse(sm.onRoomReconnecting(1L))
        assertEquals(DisconnectHandling.IgnoreStale, sm.onRoomDisconnected(1L, isLocalLeave = false))
        assertEquals(
            RefreshTokenDecision.IgnoreStale,
            sm.onRefreshToken(1L, "wss://lk.example", "tok-stale", "disconnected"),
        )
        assertFalse(sm.onLeaveRequested(1L))
        assertEquals(2L, sm.sessionId)
        assertEquals("tok-b", sm.cachedToken)
    }

    // ---- 4. YUV I420 packing (O3), odd dimensions, and negative inputs ----

    @Test
    fun yuvI420PackerHandlesOddDimensionsAndStridesWithoutPaddingLeak() {
        val w = 5
        val h = 3
        // uvW = ceil(5/2) = 3, uvH = ceil(3/2) = 2 -> y=15, u=6, v=6, total=27
        assertEquals(27, VideoFramePacker.expectedI420ByteLength(w, h))

        val strideY = 8
        val strideU = 4
        val strideV = 4

        val srcY = ByteBuffer.allocate(strideY * h)
        for (r in 0 until h) {
            for (c in 0 until w) {
                srcY.put(r * strideY + c, (r * 10 + c + 1).toByte())
            }
            for (c in w until strideY) {
                srcY.put(r * strideY + c, 0x7F.toByte()) // padding poison
            }
        }
        val srcU = ByteBuffer.allocate(strideU * 2)
        val srcV = ByteBuffer.allocate(strideV * 2)
        for (r in 0 until 2) {
            for (c in 0 until 3) {
                srcU.put(r * strideU + c, (100 + r * 3 + c).toByte())
                srcV.put(r * strideV + c, (200 + r * 3 + c).toByte())
            }
            srcU.put(r * strideU + 3, 0x55.toByte())
            srcV.put(r * strideV + 3, 0x66.toByte())
        }

        val dst = ByteBuffer.allocateDirect(27)
        assertTrue(
            VideoFramePacker.packI420Planes(w, h, srcY, strideY, srcU, strideU, srcV, strideV, dst),
        )
        assertEquals(27, dst.limit())
        val out = ByteArray(27)
        dst.get(out)
        val expectedY = byteArrayOf(
            1, 2, 3, 4, 5,
            11, 12, 13, 14, 15,
            21, 22, 23, 24, 25,
        )
        assertArrayEquals(expectedY, out.copyOfRange(0, 15))
        assertArrayEquals(byteArrayOf(100, 101, 102, 103, 104, 105), out.copyOfRange(15, 21))
        assertArrayEquals(
            byteArrayOf(200.toByte(), 201.toByte(), 202.toByte(), 203.toByte(), 204.toByte(), 205.toByte()),
            out.copyOfRange(21, 27),
        )
    }

    @Test
    fun yuvI420PackerRejectsInvalidDimensionsAndShortBuffers() {
        assertNull(VideoFramePacker.computeScaledDimensions(0, 720, 1280))
        assertNull(VideoFramePacker.computeScaledDimensions(1280, -1, 1280))
        assertNull(VideoFramePacker.computeScaledDimensions(1280, 720, 0))
        assertEquals(1280 to 720, VideoFramePacker.computeScaledDimensions(2560, 1440, 1280))
        assertEquals(1920 to 1080, VideoFramePacker.computeScaledDimensions(3840, 2160, 1920))

        val tiny = ByteBuffer.allocate(4)
        val dst = ByteBuffer.allocateDirect(4)
        assertFalse(VideoFramePacker.packI420Planes(0, 4, tiny, 4, tiny, 2, tiny, 2, dst))
        assertFalse(VideoFramePacker.packI420Planes(4, -2, tiny, 4, tiny, 2, tiny, 2, dst))
        assertFalse(VideoFramePacker.packI420Planes(4, 4, tiny, 4, tiny, 2, tiny, 2, dst))

        assertEquals(VideoFramePacker.COLOR_SPACE_BT601_LIMITED, VideoFramePacker.selectYuvColorSpace(640, 480))
        assertEquals(VideoFramePacker.COLOR_SPACE_BT709_LIMITED, VideoFramePacker.selectYuvColorSpace(1280, 720))
        assertEquals(90, VideoFramePacker.normalizeRotationDeg(90))
        assertEquals(270, VideoFramePacker.normalizeRotationDeg(-90))
        assertEquals(0, VideoFramePacker.normalizeRotationDeg(45))
    }

    // ---- 5. Malformed / empty JSON negative cases & RTC stats parsing ----

    @Test
    fun jsonParsersRejectEmptyAndBrokenPayloads() {
        assertNull(parseJoinRoomCommandJson(""))
        assertNull(parseJoinRoomCommandJson("{broken"))
        assertNull(parseJoinRoomCommandJson("[]"))
        assertNull(parseJoinRoomCommandJson("{\"call_session_id\":0,\"url\":\"wss://x\",\"token\":\"t\"}"))
        assertNull(parseJoinRoomCommandJson("{\"call_session_id\":1,\"url\":\"\",\"token\":\"t\"}"))
        assertNull(parsePlayoutVolumesJson(""))
        assertNull(parsePlayoutVolumesJson("{bad json"))

        val valid = parseJoinRoomCommandJson(
            """
            {
              "call_session_id": 42,
              "url": "wss://lk.rudis.dev",
              "token": "jwt-token",
              "local_user_id": "11111111-1111-1111-1111-111111111111",
              "with_video": true,
              "camera": "back",
              "audio_output": "speaker",
              "mic_muted": false,
              "deafened": false,
              "desired_webrtc_ns": true,
              "playout_volumes": {
                "deafened": false,
                "audio_focus_muted": false,
                "master_volume": 1.25,
                "peer_volumes": [["22222222-2222-2222-2222-222222222222", 0.8]],
                "screen_volumes": []
              }
            }
            """.trimIndent(),
        )
        assertNotNull(valid)
        assertEquals(42L, valid!!.callSessionId)
        assertEquals("back", valid.camera)
        assertEquals("speaker", valid.audioOutput)
        assertTrue(valid.desiredWebRtcNs)
        assertEquals(1.25f, valid.playoutVolumes.masterVolume, 0.001f)
        assertEquals(0.8f, valid.playoutVolumes.peerVolumes["22222222-2222-2222-2222-222222222222"]!!, 0.001f)
    }

    @Test
    fun rtcStatsParserExtractsRttJitterLossAndTransport() {
        val stats = mapOf(
            "pair-1" to (
                "candidate-pair" to mapOf<String, Any>(
                    "state" to "succeeded",
                    "nominated" to true,
                    "currentRoundTripTime" to 0.042,
                    "localCandidateId" to "cand-1",
                )
            ),
            "cand-1" to (
                "local-candidate" to mapOf<String, Any>(
                    "candidateType" to "relay",
                    "protocol" to "udp",
                )
            ),
            "in-1" to (
                "inbound-rtp" to mapOf<String, Any>(
                    "jitter" to 0.015,
                    "packetsLost" to 5L,
                    "packetsReceived" to 195L,
                )
            ),
        )
        val parsed = extractRtcQualityFromStatsMap(
            statsById = stats,
            previousPacketsLost = 0L,
            previousPacketsReceived = 0L,
        )
        assertNotNull(parsed)
        assertEquals(42, parsed!!.rttMs)
        assertEquals(15, parsed.jitterMs)
        assertEquals(2.5f, parsed.lossPct, 0.01f)
        assertEquals("relay", parsed.transport)
    }

    // ---- 6. I1: synchronous refreshToken reconnect & failure propagation ----

    @Test
    fun refreshTokenReconnectRunsSynchronouslyAndPropagatesFailureForRetry() {
        val sm = RefreshTokenStateMachine()
        sm.onJoinStarted(callSessionId = 7L, url = "wss://lk.example", token = "tok-1")
        assertTrue(sm.onRoomConnected(7L))
        assertEquals(DisconnectHandling.KeepRoomForReconnect, sm.onRoomDisconnected(7L, isLocalLeave = false))

        // Failure path: throws IllegalStateException synchronously and clears in-flight so 10s retry works.
        val dec1 = sm.onRefreshToken(7L, "wss://lk.example", "tok-2", "disconnected")
        assertTrue(dec1 is RefreshTokenDecision.ReconnectNow)
        var reportedError: String? = null
        var threw = false
        try {
            executeRefreshTokenReconnect(
                refreshMachine = sm,
                decision = dec1 as RefreshTokenDecision.ReconnectNow,
                isSessionActive = { it == 7L },
                hasRoom = true,
                connectAndRepublish = { throw RuntimeException("network unreachable") },
                onError = { reportedError = it },
            )
        } catch (e: IllegalStateException) {
            threw = true
            assertTrue(e.message!!.contains("network unreachable"))
        }
        assertTrue(threw)
        assertEquals("network unreachable", reportedError)
        assertFalse(sm.isReconnectInFlight)

        // Missing room while active also clears in-flight and throws.
        val decMissingRoom = sm.onRefreshToken(7L, "wss://lk.example", "tok-3", "disconnected")
        assertTrue(decMissingRoom is RefreshTokenDecision.ReconnectNow)
        var missingRoomThrew = false
        try {
            executeRefreshTokenReconnect(
                refreshMachine = sm,
                decision = decMissingRoom as RefreshTokenDecision.ReconnectNow,
                isSessionActive = { it == 7L },
                hasRoom = false,
                connectAndRepublish = {},
                onError = {},
            )
        } catch (_: IllegalStateException) {
            missingRoomThrew = true
        }
        assertTrue(missingRoomThrew)
        assertFalse(sm.isReconnectInFlight)

        // Success path: connectAndRepublish completes synchronously before returning.
        val dec2 = sm.onRefreshToken(7L, "wss://lk.example", "tok-4", "disconnected")
        assertTrue(dec2 is RefreshTokenDecision.ReconnectNow)
        var completed = false
        executeRefreshTokenReconnect(
            refreshMachine = sm,
            decision = dec2 as RefreshTokenDecision.ReconnectNow,
            isSessionActive = { it == 7L },
            hasRoom = true,
            connectAndRepublish = { completed = true },
            onError = { throw AssertionError("unexpected error: $it") },
        )
        assertTrue(completed)
        assertFalse(sm.isReconnectInFlight)
        assertEquals(
            RefreshTokenDecision.TokenCachedOnly,
            sm.onRefreshToken(7L, "wss://lk.example", "tok-5", "connected"),
        )
    }

    @Test
    fun refreshTokenReconnectIgnoresErrorWhenSessionBecameStale() {
        val sm = RefreshTokenStateMachine()
        sm.onJoinStarted(callSessionId = 1L, url = "wss://lk.example", token = "tok-1")
        assertEquals(DisconnectHandling.KeepRoomForReconnect, sm.onRoomDisconnected(1L, isLocalLeave = false))
        val dec = sm.onRefreshToken(1L, "wss://lk.example", "tok-2", "disconnected")
        assertTrue(dec is RefreshTokenDecision.ReconnectNow)

        // Session 1 is replaced by session 2 mid-reconnect.
        var activeSid = 1L
        var errorCalled = false
        executeRefreshTokenReconnect(
            refreshMachine = sm,
            decision = dec as RefreshTokenDecision.ReconnectNow,
            isSessionActive = { it == activeSid },
            hasRoom = true,
            connectAndRepublish = {
                activeSid = 2L
                sm.onJoinStarted(callSessionId = 2L, url = "wss://lk.example", token = "tok-new")
                throw RuntimeException("disconnected due to leave")
            },
            onError = { errorCalled = true },
        )
        assertFalse(errorCalled)
        assertEquals(2L, sm.sessionId)
    }

    // ---- 7. I2: session-scoped guards for FGS stop and camera mutations ----

    @Test
    fun sessionGuardsPreventStaleLeaveAndCameraFromAffectingNewSession() {
        // leaveRoom FGS stop only allowed when no new session is active (activeSessionId == 0L).
        assertTrue(shouldStopFgsAfterLeave(activeSessionId = 0L))
        assertFalse(shouldStopFgsAfterLeave(activeSessionId = 2L))

        // setCameraEnabled mutations/downgrades only allowed for the matching active session.
        assertTrue(shouldMutateCameraStateForSession(activeSessionId = 2L, callSessionId = 2L))
        assertFalse(shouldMutateCameraStateForSession(activeSessionId = 2L, callSessionId = 1L))
        assertFalse(shouldMutateCameraStateForSession(activeSessionId = 0L, callSessionId = 1L))
        assertFalse(shouldMutateCameraStateForSession(activeSessionId = 0L, callSessionId = 0L))
    }

    // ---- 8. I3: AudioFocus mapping and reset state on leave/join ----

    @Test
    fun audioFocusMappingAndResetPayloadClearMutedState() {
        assertEquals(AUDIO_FOCUS_STATE_GAINED, mapAudioFocusChangeToState(AudioManager.AUDIOFOCUS_GAIN))
        assertEquals(
            AUDIO_FOCUS_STATE_GAINED,
            mapAudioFocusChangeToState(AudioManager.AUDIOFOCUS_GAIN_TRANSIENT),
        )
        assertEquals("lost_transient", mapAudioFocusChangeToState(AudioManager.AUDIOFOCUS_LOSS_TRANSIENT))
        assertEquals(
            "lost_transient",
            mapAudioFocusChangeToState(AudioManager.AUDIOFOCUS_LOSS_TRANSIENT_CAN_DUCK),
        )
        assertEquals("lost", mapAudioFocusChangeToState(AudioManager.AUDIOFOCUS_LOSS))
        assertNull(mapAudioFocusChangeToState(9999))

        val resetJson = serializeAudioFocusChangedEventJson(AUDIO_FOCUS_STATE_GAINED)
        val parsed = MiniJson.parseObject(resetJson)
        assertNotNull(parsed)
        assertEquals("audio_focus_changed", parsed!!["type"])
        assertEquals("gained", parsed["state"])

        val mutedVolumes = ParsedPlayoutVolumes(
            deafened = true,
            audioFocusMuted = true,
            masterVolume = 0.75f,
            peerVolumes = mapOf("peer-1" to 0.5f),
            screenVolumes = mapOf("peer-2" to 1.0f),
        )
        val cleared = resetPlayoutAudioFocus(mutedVolumes)
        assertFalse(cleared.audioFocusMuted)
        assertTrue(cleared.deafened)
        assertEquals(0.75f, cleared.masterVolume, 0.001f)
        assertEquals(0.5f, cleared.peerVolumes["peer-1"]!!, 0.001f)
        assertEquals(1.0f, cleared.screenVolumes["peer-2"]!!, 0.001f)
    }

    // ---- 9. S3-I2: initial connect failure transitions to Disconnected for retry ----

    @Test
    fun initialConnectFailureTransitionsToDisconnectedAndTriggersReconnectOnRefresh() {
        val sm = RefreshTokenStateMachine()
        sm.onJoinStarted(callSessionId = 9L, url = "wss://lk.example", token = "tok-initial")

        // Before onRoomConnected ever runs, initial connect fails -> non-local disconnect.
        assertEquals(
            DisconnectHandling.KeepRoomForReconnect,
            sm.onRoomDisconnected(callSessionId = 9L, isLocalLeave = false),
        )
        assertFalse(sm.isReconnectInFlight)

        // Subsequent refresh_token must trigger ReconnectNow instead of TokenCachedOnly.
        val decision = sm.onRefreshToken(
            callSessionId = 9L,
            url = "wss://lk.example",
            token = "tok-retry",
            reportedState = "disconnected",
        )
        assertEquals(
            RefreshTokenDecision.ReconnectNow(
                callSessionId = 9L,
                url = "wss://lk.example",
                token = "tok-retry",
            ),
            decision,
        )
        assertTrue(sm.isReconnectInFlight)

        // If local leave was requested before connect failure callback arrives, do not reconnect.
        val smLeaving = RefreshTokenStateMachine()
        smLeaving.onJoinStarted(callSessionId = 10L, url = "wss://lk.example", token = "tok-1")
        assertTrue(smLeaving.onLeaveRequested(10L))
        assertEquals(
            DisconnectHandling.ReleaseRoom,
            smLeaving.onRoomDisconnected(callSessionId = 10L, isLocalLeave = false),
        )
        assertEquals(
            RefreshTokenDecision.IgnoreStale,
            smLeaving.onRefreshToken(10L, "wss://lk.example", "tok-2", "disconnected"),
        )
    }

    // ---- 10. Stage 4B: RTC quality availableIncomingBitrate + bytesReceived delta ----

    @Test
    fun extractRtcQualityReadsAvailableIncomingBitrateAndBytesDelta() {
        val statsWithBitrate = mapOf(
            "pair-1" to (
                "candidate-pair" to mapOf<String, Any>(
                    "state" to "succeeded",
                    "nominated" to true,
                    "currentRoundTripTime" to 0.055,
                    "availableIncomingBitrate" to 420_000.0,
                    "localCandidateId" to "cand-1",
                )
            ),
            "cand-1" to (
                "local-candidate" to mapOf<String, Any>(
                    "candidateType" to "host",
                    "protocol" to "udp",
                )
            ),
            "in-audio" to (
                "inbound-rtp" to mapOf<String, Any>(
                    "jitter" to 0.012,
                    "packetsLost" to 2L,
                    "packetsReceived" to 98L,
                    "bytesReceived" to 18_000L,
                )
            ),
            "in-video" to (
                "inbound-rtp" to mapOf<String, Any>(
                    "jitter" to 0.008,
                    "packetsLost" to 0L,
                    "packetsReceived" to 100L,
                    "bytesReceived" to 7_000L,
                )
            ),
        )
        val parsed = extractRtcQualityFromStatsMap(
            statsById = statsWithBitrate,
            previousBytesReceived = 10_000L,
            elapsedMs = 2_000L,
        )
        assertNotNull(parsed)
        assertEquals(55, parsed!!.rttMs)
        assertEquals(420, parsed.availableIncomingBitrateKbps)
        assertEquals(25_000L, parsed.totalBytesReceived)
        assertEquals(15_000L, parsed.bytesReceivedDelta)

        // Fallback to bytesReceived delta when availableIncomingBitrate is absent.
        val statsFallback = mapOf(
            "pair-1" to (
                "candidate-pair" to mapOf<String, Any>(
                    "state" to "succeeded",
                    "nominated" to true,
                    "currentRoundTripTime" to 0.040,
                )
            ),
            "in-1" to (
                "inbound-rtp" to mapOf<String, Any>(
                    "bytesReceived" to 35_000L,
                )
            ),
        )
        val fallback = extractRtcQualityFromStatsMap(
            statsById = statsFallback,
            previousBytesReceived = 10_000L,
            elapsedMs = 2_000L,
        )
        assertNotNull(fallback)
        assertEquals(25_000L, fallback!!.bytesReceivedDelta)
        // 25_000 bytes * 8 / 2_000 ms = 100 kbps
        assertEquals(100, fallback.availableIncomingBitrateKbps)

        // Negative cases: garbage, NaN, Infinity, negative numbers, and counter reset/wrap.
        val statsMalformed = mapOf(
            "pair-1" to (
                "candidate-pair" to mapOf<String, Any>(
                    "state" to "succeeded",
                    "nominated" to true,
                    "currentRoundTripTime" to 0.030,
                    "availableIncomingBitrate" to -5000.0,
                )
            ),
            "in-bad-1" to (
                "inbound-rtp" to mapOf<String, Any>(
                    "jitter" to Double.NaN,
                    "packetsLost" to -10L,
                    "packetsReceived" to "not-a-number",
                    "bytesReceived" to -100L,
                )
            ),
            "in-bad-2" to (
                "inbound-rtp" to mapOf<String, Any>(
                    "bytesReceived" to Double.POSITIVE_INFINITY,
                )
            ),
            "in-ok" to (
                "inbound-rtp" to mapOf<String, Any>(
                    "bytesReceived" to 500L,
                )
            ),
        )
        val malformed = extractRtcQualityFromStatsMap(
            statsById = statsMalformed,
            previousBytesReceived = 1_000L, // counter reset (500 < 1000) -> delta must be null
            elapsedMs = 2_000L,
        )
        assertNotNull(malformed)
        assertEquals(30, malformed!!.rttMs)
        assertEquals(0, malformed.jitterMs)
        assertNull(malformed.availableIncomingBitrateKbps)
        assertEquals(500L, malformed.totalBytesReceived)
        assertNull(malformed.bytesReceivedDelta)
    }

    // ---- 11. Stage 4B: autoSubscribe invariant, Probe/Survival profile, deferred camera, DataReceived ----

    @Test
    fun connectOptionsDisablesAutoSubscribeInProbeAndSurvivalIncludingRefreshTokenAndDefersCamera() {
        // 1. Probe on Cellular with video requested -> autoSubscribe=false, 16k audio, camera deferred.
        val probeJoin = parseJoinRoomCommandJson(
            """
            {
              "call_session_id": 51,
              "url": "wss://lk.rudis.dev",
              "token": "jwt-probe",
              "local_user_id": "11111111-1111-1111-1111-111111111111",
              "with_video": true,
              "effective_mode": "survival",
              "probe_pending": true
            }
            """.trimIndent(),
        )
        assertNotNull(probeJoin)
        assertEquals(EFFECTIVE_MODE_SURVIVAL, probeJoin!!.effectiveMode)
        assertTrue(probeJoin.probePending)

        val profile = CallNetworkProfileState()
        profile.onJoinStarted(probeJoin.effectiveMode, probeJoin.probePending, probeJoin.withVideo)
        assertFalse(profile.shouldAutoSubscribe())
        assertTrue(profile.shouldUseLowBwAudio())
        assertFalse(profile.shouldStartCameraOnInitialConnect())
        assertTrue(profile.hasDeferredCamera())

        // Reconnect via refreshToken while still in Probe MUST keep autoSubscribe=false.
        val sm = RefreshTokenStateMachine()
        sm.onJoinStarted(51L, probeJoin.url, probeJoin.token)
        assertEquals(DisconnectHandling.KeepRoomForReconnect, sm.onRoomDisconnected(51L, isLocalLeave = false))
        val reconnectInProbe = sm.onRefreshToken(51L, probeJoin.url, "jwt-probe-2", "disconnected")
        assertTrue(reconnectInProbe is RefreshTokenDecision.ReconnectNow)
        assertFalse(profile.shouldAutoSubscribe())
        assertTrue(sm.onReconnectFinished(51L, true))

        // Probe resolves to Survival -> still autoSubscribe=false, audio profile unchanged (no republish),
        // deferred camera released to start.
        val toSurvival = profile.onNetworkProfileUpdated(EFFECTIVE_MODE_SURVIVAL, probePending = false)
        assertFalse(profile.shouldAutoSubscribe())
        assertTrue(toSurvival.useLowBwAudio)
        assertFalse(toSurvival.audioProfileChanged)
        assertTrue(toSurvival.startDeferredCamera)
        assertFalse(profile.hasDeferredCamera())

        // Reconnect via refreshToken in Survival MUST still keep autoSubscribe=false.
        assertEquals(DisconnectHandling.KeepRoomForReconnect, sm.onRoomDisconnected(51L, isLocalLeave = false))
        val reconnectInSurvival = sm.onRefreshToken(51L, probeJoin.url, "jwt-surv-2", "disconnected")
        assertTrue(reconnectInSurvival is RefreshTokenDecision.ReconnectNow)
        assertFalse(profile.shouldAutoSubscribe())

        // Cancelling camera during Probe prevents deferred camera start when Probe finishes to Normal.
        profile.onJoinStarted(EFFECTIVE_MODE_NORMAL, probePending = true, withVideo = true)
        assertFalse(profile.shouldAutoSubscribe())
        assertTrue(profile.hasDeferredCamera())
        profile.onCameraRequested(false)
        assertFalse(profile.hasDeferredCamera())
        val toNormal = profile.onNetworkProfileUpdated(EFFECTIVE_MODE_NORMAL, probePending = false)
        assertTrue(profile.shouldAutoSubscribe())
        assertFalse(toNormal.useLowBwAudio)
        assertTrue(toNormal.audioProfileChanged)
        assertFalse(toNormal.startDeferredCamera)

        // Negative case 1: unknown effective_mode in join_room JSON safely defaults to normal.
        val unknownModeJoin = parseJoinRoomCommandJson(
            """
            {
              "call_session_id": 52,
              "url": "wss://lk.rudis.dev",
              "token": "jwt-normal",
              "effective_mode": "unknown_turbo_mode",
              "probe_pending": false
            }
            """.trimIndent(),
        )
        assertNotNull(unknownModeJoin)
        assertEquals(EFFECTIVE_MODE_NORMAL, unknownModeJoin!!.effectiveMode)
        assertFalse(unknownModeJoin.probePending)
        assertTrue(shouldAutoSubscribe(unknownModeJoin.effectiveMode, unknownModeJoin.probePending))

        // Negative case 2: DataReceived guard rejects empty/blank senderUuid, topic, empty data, or bad session.
        assertNull(prepareIncomingDataPacket(51L, "", "rudis.screen_tile.v1", byteArrayOf(1, 2)))
        assertNull(prepareIncomingDataPacket(51L, "   ", "rudis.screen_tile.v1", byteArrayOf(1, 2)))
        assertNull(prepareIncomingDataPacket(51L, "peer-1", "", byteArrayOf(1, 2)))
        assertNull(prepareIncomingDataPacket(51L, "peer-1", "   ", byteArrayOf(1, 2)))
        assertNull(prepareIncomingDataPacket(51L, "peer-1", "rudis.lowbw.v1", ByteArray(0)))
        assertNull(prepareIncomingDataPacket(0L, "peer-1", "rudis.lowbw.v1", byteArrayOf(1)))

        // Valid DataReceived produces exact-capacity direct ByteBuffer for JNI GetDirectBufferCapacity.
        val payload = byteArrayOf(0x10, 0x20, 0x30, 0x40, 0x50)
        val directBuf = prepareIncomingDataPacket(51L, "peer-1", "rudis.screen_tile.v1", payload)
        assertNotNull(directBuf)
        assertTrue(directBuf!!.isDirect)
        assertEquals(payload.size, directBuf.capacity())
        assertEquals(payload.size, directBuf.remaining())
        val extracted = ByteArray(payload.size)
        directBuf.get(extracted)
        assertArrayEquals(payload, extracted)

        // Destination identities JSON parser handles valid, empty, and malformed inputs.
        assertEquals(
            listOf("u1", "u2"),
            parseDestinationIdentitiesJson("""["u1", " u2 ", ""]"""),
        )
        assertEquals(emptyList<String>(), parseDestinationIdentitiesJson("[]"))
        assertEquals(emptyList<String>(), parseDestinationIdentitiesJson("not-json"))
    }

    // ---- 12. Stage 4B Fix 1: I1 (Probe/initialConnect camera races) & I4 (Normal DTX) ----

    @Test
    fun probeExitBeforeInitialConnectDefersCameraUntilConnectCompletes() {
        val profile = CallNetworkProfileState()
        profile.onJoinStarted(
            effectiveMode = EFFECTIVE_MODE_SURVIVAL,
            probePending = true,
            withVideo = true,
        )
        assertFalse(profile.isInitialConnectCompleted())
        assertTrue(profile.hasDeferredCamera())

        // Probe exits before room.connect() finishes -> must NOT start camera prematurely
        // and must preserve pendingCameraStart for connectAndPublishInitial().
        val beforeConnect = profile.onNetworkProfileUpdated(
            mode = EFFECTIVE_MODE_NORMAL,
            probePending = false,
            consumeDeferredCamera = false,
        )
        assertFalse(beforeConnect.startDeferredCamera)
        assertFalse(profile.isInitialConnectCompleted())
        assertTrue(profile.hasDeferredCamera())
        assertFalse(profile.consumePendingCameraStartIfReady())

        // Once room.connect() completes, connectAndPublishInitial() consumes the pending camera start.
        assertTrue(profile.shouldStartCameraOnInitialConnect())
        assertTrue(profile.isInitialConnectCompleted())
        assertFalse(profile.hasDeferredCamera())
        // Idempotent: a second call must not double-start the camera.
        assertFalse(profile.shouldStartCameraOnInitialConnect())
    }

    @Test
    fun cameraCancelDuringProbeOrBeforeConnectPreventsDeferredAndInitialStart() {
        val profile = CallNetworkProfileState()

        // Case 1: user/background cancels camera during Probe, then Probe finishes BEFORE connect.
        profile.onJoinStarted(
            effectiveMode = EFFECTIVE_MODE_SURVIVAL,
            probePending = true,
            withVideo = true,
        )
        assertFalse(profile.onCameraRequested(false))
        assertFalse(profile.hasDeferredCamera())
        val probeDoneBeforeConnect = profile.onNetworkProfileUpdated(
            mode = EFFECTIVE_MODE_NORMAL,
            probePending = false,
            consumeDeferredCamera = false,
        )
        assertFalse(probeDoneBeforeConnect.startDeferredCamera)
        // Even though join had withVideo=true and Probe is done, initial connect MUST respect cancellation.
        assertFalse(profile.shouldStartCameraOnInitialConnect())
        assertFalse(profile.consumePendingCameraStartIfReady())

        // Case 2: connect finishes during Probe, then Probe exits, then background cancels before
        // setNetworkProfile coroutine acquires mediaPublishMutex and consumes pendingCameraStart.
        profile.onJoinStarted(
            effectiveMode = EFFECTIVE_MODE_SURVIVAL,
            probePending = true,
            withVideo = true,
        )
        assertFalse(profile.shouldStartCameraOnInitialConnect())
        assertTrue(profile.isInitialConnectCompleted())
        assertTrue(profile.hasDeferredCamera())
        val probeDoneAfterConnect = profile.onNetworkProfileUpdated(
            mode = EFFECTIVE_MODE_NORMAL,
            probePending = false,
            consumeDeferredCamera = false,
        )
        assertTrue(probeDoneAfterConnect.startDeferredCamera)
        assertTrue(profile.hasDeferredCamera())
        // Background/user cancels before mutex consumer runs -> consumePendingCameraStartIfReady() is false.
        assertFalse(profile.onCameraRequested(false))
        assertFalse(profile.consumePendingCameraStartIfReady())

        // Case 3: normal join (no Probe) where user/background cancels camera before connect finishes.
        profile.onJoinStarted(
            effectiveMode = EFFECTIVE_MODE_NORMAL,
            probePending = false,
            withVideo = true,
        )
        assertFalse(profile.onCameraRequested(false))
        assertFalse(profile.shouldStartCameraOnInitialConnect())
    }

    @Test
    fun audioPublishProfileDisablesRedAndLowersBitrateInLowBwMode() {
        val normal = resolveAudioPublishProfileSpec(lowBw = false)
        assertEquals(48_000, normal.bitrateBps)
        assertTrue(normal.dtx)
        assertTrue(normal.red)

        val lowBw = resolveAudioPublishProfileSpec(lowBw = true)
        assertEquals(12_000, lowBw.bitrateBps)
        assertTrue(lowBw.dtx)
        assertFalse(lowBw.red)
    }

    @Test
    fun rtcStatsParserCombinesSubscriberAndPublisherStatsWithSubscriberPriority() {
        val subscriberStats = mapOf(
            "sub-pair" to (
                "candidate-pair" to mapOf<String, Any>(
                    "state" to "succeeded",
                    "nominated" to true,
                    "currentRoundTripTime" to 0.065,
                    "availableIncomingBitrate" to 180_000.0,
                    "localCandidateId" to "sub-cand",
                )
            ),
            "sub-cand" to (
                "local-candidate" to mapOf<String, Any>(
                    "candidateType" to "host",
                    "protocol" to "udp",
                )
            ),
            "in-audio" to (
                "inbound-rtp" to mapOf<String, Any>(
                    "jitter" to 0.021,
                    "packetsLost" to 4L,
                    "packetsReceived" to 96L,
                    "bytesReceived" to 22_000L,
                )
            ),
        )
        val publisherStats = mapOf(
            "pub-pair" to (
                "candidate-pair" to mapOf<String, Any>(
                    "state" to "succeeded",
                    "nominated" to true,
                    "currentRoundTripTime" to 0.025,
                    "availableIncomingBitrate" to 999_000.0,
                    "localCandidateId" to "pub-cand",
                )
            ),
            "pub-cand" to (
                "local-candidate" to mapOf<String, Any>(
                    "candidateType" to "relay",
                    "protocol" to "tcp",
                )
            ),
        )

        // Subscriber PC wins for RTT, transport, availableIncomingBitrate, jitter, and loss.
        val combined = extractRtcQualityFromStatsMap(
            statsById = subscriberStats,
            publisherStatsById = publisherStats,
            previousPacketsLost = 0L,
            previousPacketsReceived = 0L,
        )
        assertNotNull(combined)
        assertEquals(65, combined!!.rttMs)
        assertEquals("udp", combined.transport)
        assertEquals(180, combined.availableIncomingBitrateKbps)
        assertEquals(21, combined.jitterMs)
        assertEquals(4.0f, combined.lossPct, 0.01f)

        // Subscriber PC lacks RTT -> falls back to publisher PC for RTT/transport while keeping subscriber bitrate & inbound-rtp.
        val subscriberNoRtt = mapOf(
            "sub-pair" to (
                "candidate-pair" to mapOf<String, Any>(
                    "state" to "succeeded",
                    "nominated" to true,
                    "availableIncomingBitrate" to 95_000.0,
                )
            ),
            "in-audio" to (
                "inbound-rtp" to mapOf<String, Any>(
                    "jitter" to 0.018,
                    "packetsLost" to 1L,
                    "packetsReceived" to 99L,
                )
            ),
        )
        val fallbackRtt = extractRtcQualityFromStatsMap(
            statsById = subscriberNoRtt,
            publisherStatsById = publisherStats,
            previousPacketsLost = 0L,
            previousPacketsReceived = 0L,
        )
        assertNotNull(fallbackRtt)
        assertEquals(25, fallbackRtt!!.rttMs)
        assertEquals("relay", fallbackRtt.transport)
        assertEquals(95, fallbackRtt.availableIncomingBitrateKbps)
        assertEquals(18, fallbackRtt.jitterMs)
        assertEquals(1.0f, fallbackRtt.lossPct, 0.01f)

        // No remote tracks in room (subscriber stats empty) -> publisher PC supplies RTT/transport only,
        // without reporting publisher STUN/RTCP bytesReceived as incoming media bitrate.
        val publisherOnly = extractRtcQualityFromStatsMap(
            statsById = emptyMap(),
            previousBytesReceived = 0L,
            elapsedMs = 2_000L,
            publisherStatsById = mapOf(
                "pub-pair" to (
                    "candidate-pair" to mapOf<String, Any>(
                        "state" to "succeeded",
                        "nominated" to true,
                        "currentRoundTripTime" to 0.032,
                        "bytesReceived" to 400L,
                        "localCandidateId" to "pub-cand",
                    )
                ),
                "pub-cand" to (
                    "local-candidate" to mapOf<String, Any>(
                        "candidateType" to "relay",
                        "protocol" to "udp",
                    )
                ),
            ),
        )
        assertNotNull(publisherOnly)
        assertEquals(32, publisherOnly!!.rttMs)
        assertEquals("relay", publisherOnly.transport)
        assertNull(publisherOnly.availableIncomingBitrateKbps)
        assertEquals(0L, publisherOnly.totalBytesReceived)
        assertNull(publisherOnly.bytesReceivedDelta)
    }

    @Test
    fun rtcStatsParserUsesCandidatePairBytesReceivedFallbackOnSingleAudioTrack() {
        // Single RemoteAudioTrack stats: inbound-rtp only sees audio (10 KB) while subscriber
        // candidate-pair.bytesReceived captures total incoming audio+video (120 KB).
        val singleAudioWithActiveVideo = mapOf(
            "pair-1" to (
                "candidate-pair" to mapOf<String, Any>(
                    "state" to "succeeded",
                    "nominated" to true,
                    "currentRoundTripTime" to 0.050,
                    "bytesReceived" to 120_000L,
                )
            ),
            "in-audio" to (
                "inbound-rtp" to mapOf<String, Any>(
                    "jitter" to 0.010,
                    "packetsLost" to 0L,
                    "packetsReceived" to 100L,
                    "bytesReceived" to 10_000L,
                )
            ),
        )
        val parsed = extractRtcQualityFromStatsMap(
            statsById = singleAudioWithActiveVideo,
            previousBytesReceived = 20_000L,
            elapsedMs = 2_000L,
        )
        assertNotNull(parsed)
        assertEquals(120_000L, parsed!!.totalBytesReceived)
        assertEquals(100_000L, parsed.bytesReceivedDelta)
        // 100_000 bytes * 8 / 2_000 ms = 400 kbps
        assertEquals(400, parsed.availableIncomingBitrateKbps)

        // When inbound-rtp has no bytesReceived at all, candidate-pair.bytesReceived still drives delta.
        val pairBytesOnly = mapOf(
            "pair-1" to (
                "candidate-pair" to mapOf<String, Any>(
                    "state" to "succeeded",
                    "nominated" to true,
                    "currentRoundTripTime" to 0.045,
                    "bytesReceived" to 60_000L,
                )
            ),
            "in-audio" to (
                "inbound-rtp" to mapOf<String, Any>(
                    "jitter" to 0.005,
                )
            ),
        )
        val fallback = extractRtcQualityFromStatsMap(
            statsById = pairBytesOnly,
            previousBytesReceived = 10_000L,
            elapsedMs = 2_000L,
        )
        assertNotNull(fallback)
        assertEquals(60_000L, fallback!!.totalBytesReceived)
        assertEquals(50_000L, fallback.bytesReceivedDelta)
        // 50_000 bytes * 8 / 2_000 ms = 200 kbps
        assertEquals(200, fallback.availableIncomingBitrateKbps)
    }

    // ---- 13. Bug-High fixes: background deferred camera, delta loss_pct, leaveRoom/release sync ----

    @Test
    fun backgroundDuringProbeCancelsDeferredCameraAndPreventsBackgroundStart() {
        val profile = CallNetworkProfileState()
        profile.onJoinStarted(
            effectiveMode = EFFECTIVE_MODE_SURVIVAL,
            probePending = true,
            withVideo = true,
        )
        // Deferred camera is armed during Probe (LiveKitBridge.isCameraActive() observes this).
        assertTrue(profile.hasDeferredCamera())
        assertFalse(profile.isAppInBackground())

        // User backgrounds the app before Probe finishes.
        profile.onAppForegroundChanged(false)
        assertTrue(profile.isAppInBackground())
        assertFalse(profile.hasDeferredCamera())

        // Initial connect completing in background must NOT start camera.
        assertFalse(profile.shouldStartCameraOnInitialConnect())
        assertTrue(profile.isInitialConnectCompleted())

        // Probe finishing in background must NOT start deferred camera.
        val probeDone = profile.onNetworkProfileUpdated(
            mode = EFFECTIVE_MODE_NORMAL,
            probePending = false,
            consumeDeferredCamera = false,
        )
        assertFalse(probeDone.startDeferredCamera)
        assertFalse(profile.consumePendingCameraStartIfReady())

        // Requesting camera while in background must not arm pendingCameraStart.
        assertFalse(profile.onCameraRequested(true))
        assertFalse(profile.hasDeferredCamera())

        // Joining a new video call while already in background must not arm deferred camera.
        profile.onJoinStarted(
            effectiveMode = EFFECTIVE_MODE_NORMAL,
            probePending = false,
            withVideo = true,
        )
        assertFalse(profile.hasDeferredCamera())
        assertFalse(profile.shouldStartCameraOnInitialConnect())

        // Returning to foreground clears background flag without auto-starting cancelled camera.
        profile.onAppForegroundChanged(true)
        assertFalse(profile.isAppInBackground())
        assertFalse(profile.hasDeferredCamera())
        assertFalse(profile.consumePendingCameraStartIfReady())
    }

    @Test
    fun rtcStatsParserComputesIntervalDeltaLossPctAndHandlesResets() {
        fun makeStats(lost: Long, recv: Long): Map<String, Pair<String, Map<String, Any>>> = mapOf(
            "pair-1" to (
                "candidate-pair" to mapOf<String, Any>(
                    "state" to "succeeded",
                    "nominated" to true,
                    "currentRoundTripTime" to 0.040,
                )
            ),
            "in-audio" to (
                "inbound-rtp" to mapOf<String, Any>(
                    "jitter" to 0.010,
                    "packetsLost" to lost,
                    "packetsReceived" to recv,
                )
            ),
        )

        // Tick 1: 5-10 min on Wi-Fi baseline (no previous counters -> 0% and seeds counters).
        val tick1 = extractRtcQualityFromStatsMap(makeStats(lost = 10L, recv = 50_000L))
        assertNotNull(tick1)
        assertTrue(tick1!!.hasInboundRtp)
        assertEquals(0.0f, tick1.lossPct, 0.001f)
        assertEquals(10L, tick1.totalPacketsLost)
        assertEquals(50_000L, tick1.totalPacketsReceived)

        // Tick 2: switched to 12-15 KB/s Cellular with 15% loss (+15 lost, +85 recv).
        // Cumulative would be 25/50110 (~0.05%), delta must be 15.0%.
        val tick2 = extractRtcQualityFromStatsMap(
            statsById = makeStats(lost = 25L, recv = 50_085L),
            previousPacketsLost = tick1.totalPacketsLost,
            previousPacketsReceived = tick1.totalPacketsReceived,
        )
        assertNotNull(tick2)
        assertEquals(15.0f, tick2!!.lossPct, 0.01f)

        // Tick 3: no new packets in interval -> 0%.
        val tick3 = extractRtcQualityFromStatsMap(
            statsById = makeStats(lost = 25L, recv = 50_085L),
            previousPacketsLost = tick2.totalPacketsLost,
            previousPacketsReceived = tick2.totalPacketsReceived,
        )
        assertNotNull(tick3)
        assertEquals(0.0f, tick3!!.lossPct, 0.001f)

        // Tick 4: WebRTC counter reset (negative delta) -> clamped safely to 0%, never negative.
        val tick4 = extractRtcQualityFromStatsMap(
            statsById = makeStats(lost = 2L, recv = 40L),
            previousPacketsLost = tick3.totalPacketsLost,
            previousPacketsReceived = tick3.totalPacketsReceived,
        )
        assertNotNull(tick4)
        assertEquals(0.0f, tick4!!.lossPct, 0.001f)

        // Tick 5: subsequent interval after counter reset computes accurate 10% delta (+10 lost, +90 recv).
        val tick5 = extractRtcQualityFromStatsMap(
            statsById = makeStats(lost = 12L, recv = 130L),
            previousPacketsLost = tick4.totalPacketsLost,
            previousPacketsReceived = tick4.totalPacketsReceived,
        )
        assertNotNull(tick5)
        assertEquals(10.0f, tick5!!.lossPct, 0.01f)

        // Reconnect / new call reset (previous = null) -> 0% even with large cumulative counters.
        val afterReconnect = extractRtcQualityFromStatsMap(
            statsById = makeStats(lost = 500L, recv = 1_000L),
            previousPacketsLost = null,
            previousPacketsReceived = null,
        )
        assertNotNull(afterReconnect)
        assertEquals(0.0f, afterReconnect!!.lossPct, 0.001f)
    }

    @Test
    fun cleanupRoomWithSessionSyncCancelsAndAwaitsJobsAndMutexBeforeRelease() = runBlocking {
        val scope = CoroutineScope(SupervisorJob() + Dispatchers.IO)
        try {
            val tracker = SessionJobTracker()
            val mutex = Mutex()
            val events = Collections.synchronizedList(mutableListOf<String>())
            val connectStarted = CompletableDeferred<Unit>()
            val profileLocked = CompletableDeferred<Unit>()

            // Simulate long-running connectAndPublishInitial tracked in SessionJobTracker.
            tracker.track(
                scope.launch {
                    try {
                        connectStarted.complete(Unit)
                        delay(10_000L)
                    } finally {
                        events.add("connect_done")
                    }
                },
            )
            // Simulate setNetworkProfile holding mediaPublishMutex.
            tracker.track(
                scope.launch {
                    mutex.withLock {
                        try {
                            profileLocked.complete(Unit)
                            delay(10_000L)
                        } finally {
                            events.add("profile_done")
                        }
                    }
                },
            )

            connectStarted.await()
            profileLocked.await()
            assertEquals(2, tracker.activeCount())

            val drained = tracker.cancelAndDrain()
            assertEquals(0, tracker.activeCount())
            assertEquals(2, drained.size)

            cleanupRoomWithSessionSync(
                drainedJobs = drained,
                mediaPublishMutex = mutex,
                joinTimeoutMs = 1_500L,
                mutexTimeoutMs = 1_000L,
                disconnectRoom = { events.add("disconnect") },
                releaseRoom = { events.add("release") },
            )

            val snapshot = events.toList()
            val connectIdx = snapshot.indexOf("connect_done")
            val profileIdx = snapshot.indexOf("profile_done")
            val disconnectIdx = snapshot.indexOf("disconnect")
            val releaseIdx = snapshot.indexOf("release")
            assertTrue("expected all events, got $snapshot", connectIdx >= 0 && profileIdx >= 0 && disconnectIdx >= 0 && releaseIdx >= 0)
            assertTrue("connect must finish before disconnect: $snapshot", connectIdx < disconnectIdx)
            assertTrue("profile must finish before disconnect: $snapshot", profileIdx < disconnectIdx)
            assertTrue("disconnect must happen before release: $snapshot", disconnectIdx < releaseIdx)

            // Bounded timeout fallback: even if mutex is held externally, cleanup still completes.
            val busyMutex = Mutex(locked = true)
            var fallbackDisconnected = false
            var fallbackReleased = false
            cleanupRoomWithSessionSync(
                drainedJobs = emptyList(),
                mediaPublishMutex = busyMutex,
                joinTimeoutMs = 50L,
                mutexTimeoutMs = 50L,
                disconnectRoom = { fallbackDisconnected = true },
                releaseRoom = { fallbackReleased = true },
            )
            assertTrue(fallbackDisconnected)
            assertTrue(fallbackReleased)
        } finally {
            scope.cancel()
        }
    }
}
