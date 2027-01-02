package dev.rudis.app

import android.content.pm.ActivityInfo
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Assert.fail
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder
import java.io.File
import java.security.SecureRandom
import javax.crypto.AEADBadTagException
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec

class CoreShellLogicTest {

    @get:Rule
    val tempFolder = TemporaryFolder()

    // ---- 1. Call pre-flight permission gate ----

    @Test
    fun callJoinBlockedWhenRecordAudioDenied() {
        val granted = mutableSetOf<String>()
        val gate = CallPermissionGate(sdkInt = 34) { it in granted }

        val first = gate.onCallJoinRequested(
            CallJoinRequest(chatId = "chat-1", withVideo = false, acceptCallId = null),
        )
        assertTrue(first is CallJoinDecision.RequestPermissions)
        val perms = (first as CallJoinDecision.RequestPermissions).permissions
        assertTrue(CallPermissionGate.PERM_RECORD_AUDIO in perms)
        assertTrue(CallPermissionGate.PERM_BLUETOOTH_CONNECT in perms)
        assertTrue(CallPermissionGate.PERM_POST_NOTIFICATIONS in perms)
        assertFalse(CallPermissionGate.PERM_CAMERA in perms)

        val result = gate.onCallJoinPermissionResult(
            mapOf(
                CallPermissionGate.PERM_RECORD_AUDIO to false,
                CallPermissionGate.PERM_BLUETOOTH_CONNECT to true,
                CallPermissionGate.PERM_POST_NOTIFICATIONS to true,
            ),
        )
        assertTrue(result is CallJoinDecision.Blocked)
        assertEquals(CallPermissionGate.MSG_MIC_REQUIRED, (result as CallJoinDecision.Blocked).toastMessage)
    }

    @Test
    fun callJoinDowngradesToAudioOnlyWhenCameraDenied() {
        val granted = mutableSetOf<String>()
        val gate = CallPermissionGate(sdkInt = 34) { it in granted }

        val first = gate.onCallJoinRequested(
            CallJoinRequest(chatId = "chat-2", withVideo = true, acceptCallId = "call-99"),
        )
        assertTrue(first is CallJoinDecision.RequestPermissions)
        val perms = (first as CallJoinDecision.RequestPermissions).permissions
        assertTrue(CallPermissionGate.PERM_RECORD_AUDIO in perms)
        assertTrue(CallPermissionGate.PERM_CAMERA in perms)

        val result = gate.onCallJoinPermissionResult(
            mapOf(
                CallPermissionGate.PERM_RECORD_AUDIO to true,
                CallPermissionGate.PERM_CAMERA to false,
                CallPermissionGate.PERM_BLUETOOTH_CONNECT to false,
                CallPermissionGate.PERM_POST_NOTIFICATIONS to false,
            ),
        )
        assertTrue(result is CallJoinDecision.Proceed)
        val proceed = result as CallJoinDecision.Proceed
        assertEquals("chat-2", proceed.chatId)
        assertEquals("call-99", proceed.acceptCallId)
        assertFalse(proceed.withVideo)
        assertEquals(CallPermissionGate.MSG_CAMERA_DOWNGRADED, proceed.toastMessage)
    }

    @Test
    fun bluetoothAndNotificationsRequestedOnlyOnce() {
        val granted = mutableSetOf(CallPermissionGate.PERM_RECORD_AUDIO)
        val gate = CallPermissionGate(sdkInt = 34) { it in granted }

        val first = gate.onCallJoinRequested(
            CallJoinRequest(chatId = "chat-3", withVideo = false, acceptCallId = null),
        )
        assertTrue(first is CallJoinDecision.RequestPermissions)
        val firstPerms = (first as CallJoinDecision.RequestPermissions).permissions
        assertEquals(
            listOf(
                CallPermissionGate.PERM_BLUETOOTH_CONNECT,
                CallPermissionGate.PERM_POST_NOTIFICATIONS,
            ),
            firstPerms,
        )
        gate.onCallJoinPermissionResult(
            mapOf(
                CallPermissionGate.PERM_BLUETOOTH_CONNECT to false,
                CallPermissionGate.PERM_POST_NOTIFICATIONS to false,
            ),
        )

        // Second call join must NOT ask BLUETOOTH_CONNECT or POST_NOTIFICATIONS again.
        val second = gate.onCallJoinRequested(
            CallJoinRequest(chatId = "chat-3", withVideo = false, acceptCallId = null),
        )
        assertTrue(second is CallJoinDecision.Proceed)
        assertEquals(false, (second as CallJoinDecision.Proceed).withVideo)
    }

    @Test
    fun api30SkipsBluetoothAndNotificationsRequests() {
        val granted = mutableSetOf(CallPermissionGate.PERM_RECORD_AUDIO)
        val gate = CallPermissionGate(sdkInt = 30) { it in granted }

        val decision = gate.onCallJoinRequested(
            CallJoinRequest(chatId = "chat-4", withVideo = false, acceptCallId = null),
        )
        assertTrue(decision is CallJoinDecision.Proceed)
    }

    @Test
    fun cameraEnableRequiresVisibleActivityAndPermission() {
        val granted = mutableSetOf<String>()
        val gate = CallPermissionGate(sdkInt = 34) { it in granted }

        // Background activity -> denied immediately without prompt.
        val bg = gate.onCameraEnableRequested(isActivityVisible = false)
        assertTrue(bg is CameraEnableDecision.Denied)
        assertNull((bg as CameraEnableDecision.Denied).toastMessage)

        // Foreground activity without CAMERA -> requests permission.
        val ask = gate.onCameraEnableRequested(isActivityVisible = true)
        assertTrue(ask is CameraEnableDecision.RequestPermission)
        assertEquals(listOf(CallPermissionGate.PERM_CAMERA), (ask as CameraEnableDecision.RequestPermission).permissions)

        // Denied by user -> Denied with Russian toast.
        val denied = gate.onCameraPermissionResult(granted = false, isActivityVisible = true)
        assertTrue(denied is CameraEnableDecision.Denied)
        assertNotNull((denied as CameraEnableDecision.Denied).toastMessage)

        // Granted + visible -> ReadyToUpgradeFgs.
        gate.onCameraEnableRequested(isActivityVisible = true)
        val ready = gate.onCameraPermissionResult(granted = true, isActivityVisible = true)
        assertEquals(CameraEnableDecision.ReadyToUpgradeFgs, ready)
    }

    @Test
    fun callJoinDoubleTapWhilePendingDoesNotReRequestOrReset() {
        val granted = mutableSetOf<String>()
        val gate = CallPermissionGate(sdkInt = 34) { it in granted }

        val first = gate.onCallJoinRequested(
            CallJoinRequest(chatId = "chat-1", withVideo = false, acceptCallId = null),
        )
        assertTrue(first is CallJoinDecision.RequestPermissions)
        assertTrue(gate.hasPendingRequest())

        // Second tap while dialog is still open must return Pending without overwriting request.
        val second = gate.onCallJoinRequested(
            CallJoinRequest(chatId = "chat-2", withVideo = true, acceptCallId = "call-2"),
        )
        assertEquals(CallJoinDecision.Pending, second)
        assertTrue(gate.hasPendingRequest())

        // Original dialog result must still resolve the first request.
        val proceed = gate.onCallJoinPermissionResult(
            mapOf(
                CallPermissionGate.PERM_RECORD_AUDIO to true,
                CallPermissionGate.PERM_BLUETOOTH_CONNECT to true,
                CallPermissionGate.PERM_POST_NOTIFICATIONS to true,
            ),
        )
        assertTrue(proceed is CallJoinDecision.Proceed)
        val resolved = proceed as CallJoinDecision.Proceed
        assertEquals("chat-1", resolved.chatId)
        assertFalse(resolved.withVideo)
        assertNull(resolved.acceptCallId)
        assertFalse(gate.hasPendingRequest())
    }

    @Test
    fun cameraEnableDoubleTapWhilePendingDoesNotReRequestOrReset() {
        val granted = mutableSetOf<String>()
        val gate = CallPermissionGate(sdkInt = 34) { it in granted }

        val first = gate.onCameraEnableRequested(isActivityVisible = true)
        assertTrue(first is CameraEnableDecision.RequestPermission)
        assertTrue(gate.hasPendingRequest())

        val second = gate.onCameraEnableRequested(isActivityVisible = true)
        assertEquals(CameraEnableDecision.Pending, second)
        assertTrue(gate.hasPendingRequest())

        val ready = gate.onCameraPermissionResult(granted = true, isActivityVisible = true)
        assertEquals(CameraEnableDecision.ReadyToUpgradeFgs, ready)
        assertFalse(gate.hasPendingRequest())
    }

    @Test
    fun emptyPermissionResultCancelsPendingWithoutFalseError() {
        val granted = mutableSetOf<String>()
        val gate = CallPermissionGate(sdkInt = 34) { it in granted }

        val firstCall = gate.onCallJoinRequested(
            CallJoinRequest(chatId = "chat-1", withVideo = false, acceptCallId = null),
        )
        assertTrue(firstCall is CallJoinDecision.RequestPermissions)
        assertNull(gate.onCallJoinPermissionResult(emptyMap()))
        assertFalse(gate.hasPendingRequest())

        // After cancellation, a new tap can request permissions again.
        val retryCall = gate.onCallJoinRequested(
            CallJoinRequest(chatId = "chat-1", withVideo = false, acceptCallId = null),
        )
        assertTrue(retryCall is CallJoinDecision.RequestPermissions)
        assertNull(gate.onCallJoinPermissionResult(emptyMap()))

        val firstCam = gate.onCameraEnableRequested(isActivityVisible = true)
        assertTrue(firstCam is CameraEnableDecision.RequestPermission)
        gate.onCameraPermissionCancelled()
        assertFalse(gate.hasPendingRequest())
        assertTrue(gate.onCameraEnableRequested(isActivityVisible = true) is CameraEnableDecision.RequestPermission)
    }

    private class InMemoryPermissionState(
        val map: MutableMap<String, Any?> = LinkedHashMap(),
    ) : PermissionStateWriter, PermissionStateReader {
        override fun putBoolean(key: String, value: Boolean) {
            map[key] = value
        }

        override fun putString(key: String, value: String) {
            map[key] = value
        }

        override fun getBoolean(key: String, defaultValue: Boolean): Boolean =
            map[key] as? Boolean ?: defaultValue

        override fun getString(key: String): String? =
            map[key] as? String
    }

    @Test
    fun callPermissionGateSaveRestorePreservesPendingCallJoinAndCamera() {
        val granted = mutableSetOf<String>()
        val original = CallPermissionGate(sdkInt = 34) { it in granted }

        val callAsk = original.onCallJoinRequested(
            CallJoinRequest(chatId = "chat-77", withVideo = true, acceptCallId = "call-55"),
        )
        assertTrue(callAsk is CallJoinDecision.RequestPermissions)
        val camAsk = original.onCameraEnableRequested(isActivityVisible = true)
        assertTrue(camAsk is CameraEnableDecision.RequestPermission)

        val state = InMemoryPermissionState()
        original.saveState(state)

        // Simulate Activity recreation while permission dialog is visible.
        val restored = CallPermissionGate(sdkInt = 34) { it in granted }
        restored.restoreState(state)
        assertTrue(restored.hasPendingRequest())

        val callResult = restored.onCallJoinPermissionResult(
            mapOf(
                CallPermissionGate.PERM_RECORD_AUDIO to true,
                CallPermissionGate.PERM_CAMERA to true,
                CallPermissionGate.PERM_BLUETOOTH_CONNECT to false,
                CallPermissionGate.PERM_POST_NOTIFICATIONS to false,
            ),
        )
        assertTrue(callResult is CallJoinDecision.Proceed)
        val proceed = callResult as CallJoinDecision.Proceed
        assertEquals("chat-77", proceed.chatId)
        assertTrue(proceed.withVideo)
        assertEquals("call-55", proceed.acceptCallId)

        val camResult = restored.onCameraPermissionResult(granted = true, isActivityVisible = true)
        assertEquals(CameraEnableDecision.ReadyToUpgradeFgs, camResult)
        assertFalse(restored.hasPendingRequest())

        // askedBluetoothOnce and askedNotificationsOnce were also restored: do not re-ask.
        granted.add(CallPermissionGate.PERM_RECORD_AUDIO)
        val nextCall = restored.onCallJoinRequested(
            CallJoinRequest(chatId = "chat-78", withVideo = false, acceptCallId = null),
        )
        assertTrue(nextCall is CallJoinDecision.Proceed)
    }

    @Test
    fun callPermissionGateRestoreHandlesEmptyAndCorruptBundleSafely() {
        val granted = mutableSetOf<String>()

        // Null state -> clean defaults.
        val nullGate = CallPermissionGate(sdkInt = 34) { it in granted }
        nullGate.restoreState(null)
        assertFalse(nullGate.hasPendingRequest())
        assertNull(nullGate.onCallJoinPermissionResult(mapOf(CallPermissionGate.PERM_RECORD_AUDIO to true)))

        // Empty state -> clean defaults.
        val emptyGate = CallPermissionGate(sdkInt = 34) { it in granted }
        emptyGate.restoreState(InMemoryPermissionState())
        assertFalse(emptyGate.hasPendingRequest())

        // Corrupt state: blank chatId with extra fields -> pendingCallJoin stays null.
        val blankChatState = InMemoryPermissionState(
            linkedMapOf(
                CallPermissionGate.STATE_PENDING_CALL_CHAT_ID to "   ",
                CallPermissionGate.STATE_PENDING_CALL_WITH_VIDEO to true,
                CallPermissionGate.STATE_PENDING_CALL_ACCEPT_ID to "call-1",
            ),
        )
        val blankChatGate = CallPermissionGate(sdkInt = 34) { it in granted }
        blankChatGate.restoreState(blankChatState)
        assertFalse(blankChatGate.hasPendingRequest())
        assertNull(blankChatGate.onCallJoinPermissionResult(mapOf(CallPermissionGate.PERM_RECORD_AUDIO to true)))

        // Corrupt state: wrong value types -> safely ignored.
        val wrongTypesState = InMemoryPermissionState(
            linkedMapOf(
                CallPermissionGate.STATE_PENDING_CALL_CHAT_ID to 12345,
                CallPermissionGate.STATE_PENDING_CAMERA to "not-a-bool",
                CallPermissionGate.STATE_ASKED_BLUETOOTH to 1,
            ),
        )
        val wrongTypesGate = CallPermissionGate(sdkInt = 34) { it in granted }
        wrongTypesGate.restoreState(wrongTypesState)
        assertFalse(wrongTypesGate.hasPendingRequest())

        // Blank acceptCallId normalized to null.
        val blankAcceptState = InMemoryPermissionState(
            linkedMapOf(
                CallPermissionGate.STATE_PENDING_CALL_CHAT_ID to "chat-ok",
                CallPermissionGate.STATE_PENDING_CALL_WITH_VIDEO to false,
                CallPermissionGate.STATE_PENDING_CALL_ACCEPT_ID to "  ",
            ),
        )
        val blankAcceptGate = CallPermissionGate(sdkInt = 34) { it in granted }
        blankAcceptGate.restoreState(blankAcceptState)
        assertTrue(blankAcceptGate.hasPendingRequest())
        val proceed = blankAcceptGate.onCallJoinPermissionResult(
            mapOf(CallPermissionGate.PERM_RECORD_AUDIO to true),
        ) as? CallJoinDecision.Proceed
        assertNotNull(proceed)
        assertEquals("chat-ok", proceed!!.chatId)
        assertFalse(proceed.withVideo)
        assertNull(proceed.acceptCallId)
    }

    @Test
    fun surfaceRecoveryControllerBacksOffCapsAndResets() {
        val controller = SurfaceRecoveryController(maxAttempts = 4, baseDelayMs = 100L, maxDelayMs = 250L)
        assertEquals(0L, controller.nextDelayMs())
        assertEquals(100L, controller.nextDelayMs())
        assertEquals(200L, controller.nextDelayMs())
        assertEquals(250L, controller.nextDelayMs())
        assertNull(controller.nextDelayMs())
        assertEquals(4, controller.attemptsCount())

        controller.reset()
        assertEquals(0, controller.attemptsCount())
        assertEquals(0L, controller.nextDelayMs())
    }

    // ---- 2. NetworkCallback filtering ----

    @Test
    fun networkCallbackIgnoresInitialAndEmitsOnSwitchOrReconnect() {
        val monitor = NetworkMonitorLogic()

        // Inactive: ignores everything.
        assertFalse(monitor.onAvailable(100L))
        monitor.onLost(100L)

        // Activate with current active network handle: initial onAvailable for same handle is ignored.
        assertTrue(monitor.setActive(true, initialHandle = 100L))
        assertFalse(monitor.onAvailable(100L))

        // Same handle again -> ignored.
        assertFalse(monitor.onAvailable(100L))

        // Switch to a different network handle -> triggers NetworkChanged(force_reconnect=true).
        assertTrue(monitor.onAvailable(200L))
        assertFalse(monitor.onAvailable(200L))

        // Lose current network, then regain same handle -> triggers NetworkChanged.
        monitor.onLost(200L)
        assertTrue(monitor.onAvailable(200L))

        // Deactivate -> ignores subsequent callbacks.
        assertTrue(monitor.setActive(false))
        assertFalse(monitor.onAvailable(300L))
        monitor.onLost(300L)
        assertFalse(monitor.onAvailable(400L))
    }

    @Test
    fun networkCallbackEmitsOnOfflineToOnlineTransition() {
        val monitor = NetworkMonitorLogic()

        // Activate while offline (no active network at registration time).
        assertTrue(monitor.setActive(true, initialHandle = null))

        // First onAvailable (offline -> online) must emit NetworkChanged(force_reconnect=true).
        assertTrue(monitor.onAvailable(100L))
        // Duplicate callback for same handle is ignored.
        assertFalse(monitor.onAvailable(100L))

        // Immediate switch to a different handle before initial callback -> emits.
        assertTrue(monitor.setActive(false))
        assertTrue(monitor.setActive(true, initialHandle = 100L))
        assertTrue(monitor.onAvailable(200L))
    }

    @Test
    fun networkMonitorDeduplicatesCapabilitiesChangesWithSameHandle() {
        val monitor = NetworkMonitorLogic()

        // Activate with known cellular network on handle 100.
        assertTrue(
            monitor.setActive(
                enabled = true,
                initialHandle = 100L,
                initialTransport = NetworkMonitorLogic.TRANSPORT_CELLULAR,
            ),
        )
        // Baseline onAvailable / repeated RSSI onCapabilitiesChanged with same (handle, transport) are ignored.
        assertNull(monitor.onAvailableEvent(100L, NetworkMonitorLogic.TRANSPORT_CELLULAR))
        assertNull(monitor.onCapabilitiesChanged(100L, NetworkMonitorLogic.TRANSPORT_CELLULAR))
        assertNull(monitor.onCapabilitiesChanged(100L, NetworkMonitorLogic.TRANSPORT_CELLULAR))

        // Transport change on the SAME handle emits force_reconnect=false with the new transport.
        assertEquals(
            NetworkChangeEvent(
                forceReconnect = false,
                transport = NetworkMonitorLogic.TRANSPORT_WIFI_OR_ETHERNET,
            ),
            monitor.onCapabilitiesChanged(100L, NetworkMonitorLogic.TRANSPORT_WIFI_OR_ETHERNET),
        )
        // Subsequent identical capabilities updates are deduplicated.
        assertNull(monitor.onCapabilitiesChanged(100L, NetworkMonitorLogic.TRANSPORT_WIFI_OR_ETHERNET))

        // Negative case: unknown/garbage transport normalizes safely and deduplicates on repeat.
        assertEquals(
            NetworkChangeEvent(
                forceReconnect = false,
                transport = NetworkMonitorLogic.TRANSPORT_UNKNOWN,
            ),
            monitor.onCapabilitiesChanged(100L, "invalid_transport_xyz"),
        )
        assertNull(monitor.onCapabilitiesChanged(100L, "another_garbage_value"))
    }

    @Test
    fun networkMonitorForcesReconnectOnHandleChangeOrOfflineRecovery() {
        val monitor = NetworkMonitorLogic()

        assertTrue(
            monitor.setActive(
                enabled = true,
                initialHandle = 100L,
                initialTransport = NetworkMonitorLogic.TRANSPORT_WIFI_OR_ETHERNET,
            ),
        )
        assertNull(monitor.onCapabilitiesChanged(100L, NetworkMonitorLogic.TRANSPORT_WIFI_OR_ETHERNET))

        // Switching to a new network handle forces reconnect and reports new transport.
        assertEquals(
            NetworkChangeEvent(
                forceReconnect = true,
                transport = NetworkMonitorLogic.TRANSPORT_CELLULAR,
            ),
            monitor.onCapabilitiesChanged(200L, NetworkMonitorLogic.TRANSPORT_CELLULAR),
        )
        assertNull(monitor.onCapabilitiesChanged(200L, NetworkMonitorLogic.TRANSPORT_CELLULAR))

        // Losing active network emits offline without force_reconnect; duplicate onLost is ignored.
        assertEquals(
            NetworkChangeEvent(
                forceReconnect = false,
                transport = NetworkMonitorLogic.TRANSPORT_OFFLINE,
            ),
            monitor.onLostEvent(200L),
        )
        assertNull(monitor.onLostEvent(200L))

        // Recovering from offline (even with the same handle 200L) forces reconnect.
        assertEquals(
            NetworkChangeEvent(
                forceReconnect = true,
                transport = NetworkMonitorLogic.TRANSPORT_CELLULAR,
            ),
            monitor.onAvailableEvent(200L, NetworkMonitorLogic.TRANSPORT_CELLULAR),
        )

        // Starting while offline -> first capabilities callback forces reconnect.
        assertTrue(monitor.setActive(false))
        assertTrue(monitor.setActive(enabled = true, initialHandle = null))
        assertEquals(
            NetworkChangeEvent(
                forceReconnect = true,
                transport = NetworkMonitorLogic.TRANSPORT_WIFI_OR_ETHERNET,
            ),
            monitor.onCapabilitiesChanged(300L, NetworkMonitorLogic.TRANSPORT_WIFI_OR_ETHERNET),
        )
    }

    // ---- 3. O2 Orientation controller ----

    @Test
    fun orientationControllerMapsAndDeduplicates() {
        val applied = mutableListOf<Int>()
        val controller = OrientationController { applied.add(it) }

        controller.update("portrait")
        controller.update("portrait")
        controller.update("landscape_allowed")
        controller.update("landscape_allowed")
        controller.update("portrait")

        assertEquals(
            listOf(
                ActivityInfo.SCREEN_ORIENTATION_PORTRAIT,
                ActivityInfo.SCREEN_ORIENTATION_USER,
                ActivityInfo.SCREEN_ORIENTATION_PORTRAIT,
            ),
            applied,
        )
    }

    // ---- 4. KeystoreBridge (KeystoreEngine) corruption & recovery ----

    private class FakeJvmKeystoreBackend(
        private val failDecryptWith: (() -> Throwable)? = null,
    ) : KeystoreBackend {
        val keys = HashMap<String, SecretKey>()
        val deletedAliases = mutableListOf<String>()
        private val rng = SecureRandom()

        override fun hasAlias(alias: String): Boolean = alias in keys

        override fun deleteAlias(alias: String) {
            deletedAliases.add(alias)
            keys.remove(alias)
        }

        override fun encrypt(alias: String, plaintext: ByteArray): Pair<ByteArray, ByteArray> {
            val key = keys.getOrPut(alias) {
                KeyGenerator.getInstance("AES").apply { init(256) }.generateKey()
            }
            val iv = ByteArray(KeystoreEngine.IV_LEN).also { rng.nextBytes(it) }
            val cipher = Cipher.getInstance("AES/GCM/NoPadding")
            cipher.init(Cipher.ENCRYPT_MODE, key, GCMParameterSpec(KeystoreEngine.GCM_TAG_BITS, iv))
            return Pair(iv, cipher.doFinal(plaintext))
        }

        override fun decrypt(alias: String, iv: ByteArray, ciphertext: ByteArray): ByteArray {
            failDecryptWith?.let { throw it() }
            val key = keys[alias] ?: throw KeystoreCorruptedException("Corrupted: missing key")
            val cipher = Cipher.getInstance("AES/GCM/NoPadding")
            cipher.init(Cipher.DECRYPT_MODE, key, GCMParameterSpec(KeystoreEngine.GCM_TAG_BITS, iv))
            return cipher.doFinal(ciphertext)
        }
    }

    @Test
    fun keystoreSaveLoadDeleteRoundtrip() {
        val dir = tempFolder.newFolder("ks-roundtrip")
        val backend = FakeJvmKeystoreBackend()
        val engine = KeystoreEngine(dir, backend)

        assertNull(engine.loadSecret("session_token"))
        val secret = "super-secret-refresh-token".toByteArray(Charsets.UTF_8)
        engine.saveSecret("session_token", secret)

        val loaded = engine.loadSecret("session_token")
        assertArrayEquals(secret, loaded)

        engine.deleteSecret("session_token")
        assertNull(engine.loadSecret("session_token"))
        assertTrue(KeystoreEngine.aliasForKey("session_token") in backend.deletedAliases)
    }

    @Test
    fun keystoreAeadBadTagDeletesFileAndAliasAndThrowsCorrupted() {
        val dir = tempFolder.newFolder("ks-aead")
        val backend = FakeJvmKeystoreBackend()
        val engine = KeystoreEngine(dir, backend)

        engine.saveSecret("auth_secret", "token-123".toByteArray())
        val file = File(dir, KeystoreEngine.fileNameForKey("auth_secret"))
        val alias = KeystoreEngine.aliasForKey("auth_secret")
        assertTrue(file.exists())
        assertTrue(backend.hasAlias(alias))

        // Corrupt ciphertext byte so real AES/GCM throws AEADBadTagException.
        val bytes = file.readBytes()
        bytes[bytes.lastIndex] = (bytes[bytes.lastIndex].toInt() xor 0xFF).toByte()
        file.writeBytes(bytes)

        try {
            engine.loadSecret("auth_secret")
            fail("Expected KeystoreCorruptedException on AEADBadTagException")
        } catch (e: KeystoreCorruptedException) {
            assertTrue(e.javaClass.name.contains("Corrupted"))
            assertTrue(e.cause is AEADBadTagException)
        }

        // Both the file AND the keystore alias must be removed.
        assertFalse("Corrupted secret file must be deleted", file.exists())
        assertFalse("Corrupted keystore alias must be deleted", backend.hasAlias(alias))
        assertTrue(alias in backend.deletedAliases)
    }

    @Test
    fun keystoreKeyPermanentlyInvalidatedDeletesFileAndAliasAndThrowsCorrupted() {
        val dir = tempFolder.newFolder("ks-invalidated")
        // First save with a working backend.
        val setupBackend = FakeJvmKeystoreBackend()
        val setupEngine = KeystoreEngine(dir, setupBackend)
        setupEngine.saveSecret("auth_secret", "token-456".toByteArray())

        val alias = KeystoreEngine.aliasForKey("auth_secret")
        val file = File(dir, KeystoreEngine.fileNameForKey("auth_secret"))
        assertTrue(file.exists())

        // Simulate KeyPermanentlyInvalidatedException on decrypt.
        class KeyPermanentlyInvalidatedException : RuntimeException("Simulated key invalidation")
        val failingBackend = FakeJvmKeystoreBackend(
            failDecryptWith = { KeyPermanentlyInvalidatedException() },
        )
        failingBackend.keys[alias] = setupBackend.keys[alias]!!
        val engine = KeystoreEngine(dir, failingBackend)

        try {
            engine.loadSecret("auth_secret")
            fail("Expected KeystoreCorruptedException on KeyPermanentlyInvalidatedException")
        } catch (e: KeystoreCorruptedException) {
            assertTrue(e.javaClass.name.contains("Corrupted"))
        }

        assertFalse("Secret file must be deleted after key invalidation", file.exists())
        assertFalse("Keystore alias must be deleted after key invalidation", failingBackend.hasAlias(alias))
        assertTrue(alias in failingBackend.deletedAliases)
    }

    @Test
    fun keystoreTruncatedFileBelowIvLenDeletesFileAndAliasAndThrowsCorrupted() {
        val dir = tempFolder.newFolder("ks-truncated")
        val backend = FakeJvmKeystoreBackend()
        val engine = KeystoreEngine(dir, backend)

        engine.saveSecret("auth_secret", "token-789".toByteArray())
        val file = File(dir, KeystoreEngine.fileNameForKey("auth_secret"))
        val alias = KeystoreEngine.aliasForKey("auth_secret")
        assertTrue(backend.hasAlias(alias))

        // Overwrite with truncated payload (< IV_LEN = 12 bytes).
        file.writeBytes(byteArrayOf(1, 2, 3, 4, 5))

        try {
            engine.loadSecret("auth_secret")
            fail("Expected KeystoreCorruptedException on truncated payload")
        } catch (e: KeystoreCorruptedException) {
            assertTrue(e.javaClass.name.contains("Corrupted"))
        }

        assertFalse("Truncated secret file must be deleted", file.exists())
        assertFalse("Keystore alias must be deleted on truncated file", backend.hasAlias(alias))
        assertTrue(alias in backend.deletedAliases)
    }

    @Test
    fun systemFontsBridgeFiltersLargeTtcFiles() {
        val smallTtf = tempFolder.newFile("Roboto-Regular.ttf").apply { writeBytes(ByteArray(1024)) }
        val smallTtc = tempFolder.newFile("NotoSans.ttc").apply { writeBytes(ByteArray(1024)) }
        assertTrue(SystemFontsBridge.shouldIncludeFontFile(smallTtf))
        assertTrue(SystemFontsBridge.shouldIncludeFontFile(smallTtc))
        assertFalse(SystemFontsBridge.shouldIncludeFontFile(File(tempFolder.root, "missing.ttf")))
    }

    // ---- 5. CallJoinApproved payload serialization & ExitApp shell effect ----

    @Test
    fun callJoinApprovedPayloadSerialization() {
        val startJson = serializeCallJoinApprovedEvent(
            CallJoinDecision.Proceed(
                chatId = "11111111-1111-1111-1111-111111111111",
                withVideo = false,
                acceptCallId = null,
            ),
        )
        assertEquals(
            "{\"type\":\"call_join_approved\",\"chat_id\":\"11111111-1111-1111-1111-111111111111\",\"with_video\":false}",
            startJson,
        )

        val acceptJson = serializeCallJoinApprovedEvent(
            CallJoinDecision.Proceed(
                chatId = "22222222-2222-2222-2222-222222222222",
                withVideo = true,
                acceptCallId = "33333333-3333-3333-3333-333333333333",
            ),
        )
        assertEquals(
            "{\"type\":\"call_join_approved\",\"chat_id\":\"22222222-2222-2222-2222-222222222222\",\"with_video\":true,\"accept_call_id\":\"33333333-3333-3333-3333-333333333333\"}",
            acceptJson,
        )
    }

    @Test
    fun exitAppShellEffectDispatchesMoveTaskToBack() {
        var exitCount = 0
        assertFalse(dispatchExitAppEffect("open_photo_picker") { exitCount++ })
        assertEquals(0, exitCount)

        assertTrue(dispatchExitAppEffect("exit_app") { exitCount++ })
        assertEquals(1, exitCount)
    }

    // ---- 6. Keystore exception classifier contract & R8 keep rules ----

    @Test
    fun keystoreExceptionsCarryClassifierKeywordsAndKeepRules() {
        val unavailable = KeystoreUnavailableException("AndroidKeyStore unavailable: test")
        assertTrue(unavailable.javaClass.name.contains("Unavailable"))
        assertTrue(
            "KeystoreUnavailableException message must contain 'Unavailable'",
            unavailable.message?.contains("Unavailable") == true,
        )

        val corrupted = KeystoreCorruptedException("bad keystore entry")
        assertTrue(corrupted.javaClass.name.contains("Corrupted"))
        assertTrue(
            "KeystoreCorruptedException message must contain 'Corrupted'",
            corrupted.message?.contains("Corrupted") == true,
        )

        val proguard = File("proguard-rules.pro")
        assertTrue("proguard-rules.pro must exist in app module", proguard.exists())
        val rules = proguard.readText()
        assertTrue(rules.contains("-keep class dev.rudis.app.KeystoreCorruptedException"))
        assertTrue(rules.contains("-keep class dev.rudis.app.KeystoreUnavailableException"))
    }

    // ---- 7. Fields IME text sync decision ----

    @Test
    fun shouldApplyRustTextHandlesProgrammaticMutationsDuringComposing() {
        // (a) Composer cleared by Rust after Send while Gboard composing span is active -> apply.
        assertTrue(
            shouldApplyRustText(
                rustText = "",
                currentText = "привет",
                lastSentText = "привет",
            ),
        )

        // (b) Emoji inserted by Rust picker while composing span is active -> apply.
        assertTrue(
            shouldApplyRustText(
                rustText = "слово👍",
                currentText = "слово",
                lastSentText = "слово",
            ),
        )

        // (c) Echo matching lastSentText during composing -> ignore (do not disrupt IME).
        assertFalse(
            shouldApplyRustText(
                rustText = "слово",
                currentText = "слово1",
                lastSentText = "слово",
            ),
        )

        // (d) Identical to currentText -> ignore.
        assertFalse(
            shouldApplyRustText(
                rustText = "слово",
                currentText = "слово",
                lastSentText = "пред",
            ),
        )
    }
}
