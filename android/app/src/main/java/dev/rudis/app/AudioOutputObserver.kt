package dev.rudis.app

import android.content.Context
import android.media.AudioDeviceCallback
import android.media.AudioDeviceInfo
import android.media.AudioManager
import android.os.Handler
import android.os.Looper
import android.util.Log
import com.twilio.audioswitch.AudioDevice

/**
 * Pure JVM-testable descriptor for an Android `AudioDeviceInfo` output entry.
 */
internal data class AudioDeviceDescriptor(
    val type: Int,
    val name: String,
    val address: String = "",
)

/**
 * Pure JVM-testable canonical audio output entry matching Rust `rudis_core::MediaDevice`.
 */
internal data class CanonicalAudioOutput(
    val id: String,
    val name: String,
    val isDefault: Boolean = false,
)

internal object AudioOutputIds {
    const val SPEAKER = "speaker"
    const val EARPIECE = "earpiece"
    const val WIRED = "wired"
    const val BLUETOOTH = "bluetooth"
    const val BLUETOOTH_PREFIX = "bluetooth:"

    const val NAME_SPEAKER = "Динамик"
    const val NAME_EARPIECE = "Разговорный динамик"
    const val NAME_WIRED = "Проводная гарнитура"
    const val NAME_BLUETOOTH = "Bluetooth"
}

/**
 * Normalizes a Bluetooth device name or address into a stable canonical ID:
 * `"bluetooth:<key>"` when a non-empty key can be derived, or `"bluetooth"` otherwise.
 */
internal fun canonicalBluetoothId(name: String, address: String = ""): String {
    val raw = name.trim().ifEmpty { address.trim() }
    if (raw.isEmpty()) return AudioOutputIds.BLUETOOTH
    val sb = StringBuilder(raw.length)
    var prevUnderscore = false
    for (ch in raw.lowercase()) {
        if ((ch in 'a'..'z') || (ch in '0'..'9')) {
            sb.append(ch)
            prevUnderscore = false
        } else if (!prevUnderscore && sb.isNotEmpty()) {
            sb.append('_')
            prevUnderscore = true
        }
    }
    val key = sb.toString().trim('_')
    return if (key.isEmpty()) {
        AudioOutputIds.BLUETOOTH
    } else {
        "${AudioOutputIds.BLUETOOTH_PREFIX}$key"
    }
}

/**
 * Validates and normalizes an external audio output ID before routing.
 * Returns `null` for null, blank, or unrecognized IDs.
 */
internal fun validateAudioOutputId(deviceId: String?): String? {
    val trimmed = deviceId?.trim() ?: return null
    if (trimmed.isEmpty()) return null
    return when {
        trimmed == AudioOutputIds.SPEAKER -> AudioOutputIds.SPEAKER
        trimmed == AudioOutputIds.EARPIECE -> AudioOutputIds.EARPIECE
        trimmed == AudioOutputIds.WIRED -> AudioOutputIds.WIRED
        trimmed == AudioOutputIds.BLUETOOTH -> AudioOutputIds.BLUETOOTH
        trimmed.startsWith(AudioOutputIds.BLUETOOTH_PREFIX) &&
            trimmed.length > AudioOutputIds.BLUETOOTH_PREFIX.length -> trimmed
        else -> null
    }
}

/**
 * Pure JVM-testable mapping of Android `AudioManager.getDevices(GET_DEVICES_OUTPUTS)` entries
 * into deduplicated canonical `MediaDevice` records in priority order (Bluetooth -> Wired ->
 * Speaker -> Earpiece). Unknown/unsupported device types are ignored.
 */
internal fun mapAndroidOutputsToCanonical(
    devices: List<AudioDeviceDescriptor>,
): List<CanonicalAudioOutput> {
    if (devices.isEmpty()) return emptyList()

    val byId = LinkedHashMap<String, Pair<Int, CanonicalAudioOutput>>()
    for (dev in devices) {
        val mapped: Pair<Int, CanonicalAudioOutput>? = when (dev.type) {
            AudioDeviceInfo.TYPE_BLUETOOTH_SCO,
            AudioDeviceInfo.TYPE_BLUETOOTH_A2DP,
            AudioDeviceInfo.TYPE_BLE_HEADSET,
            AudioDeviceInfo.TYPE_BLE_SPEAKER,
            AudioDeviceInfo.TYPE_HEARING_AID,
            -> {
                val id = canonicalBluetoothId(dev.name, dev.address)
                val label = dev.name.trim().ifEmpty { AudioOutputIds.NAME_BLUETOOTH }
                0 to CanonicalAudioOutput(id = id, name = label)
            }
            AudioDeviceInfo.TYPE_WIRED_HEADSET,
            AudioDeviceInfo.TYPE_WIRED_HEADPHONES,
            AudioDeviceInfo.TYPE_USB_HEADSET,
            AudioDeviceInfo.TYPE_USB_DEVICE,
            AudioDeviceInfo.TYPE_LINE_ANALOG,
            AudioDeviceInfo.TYPE_LINE_DIGITAL,
            -> {
                val label = dev.name.trim().ifEmpty { AudioOutputIds.NAME_WIRED }
                1 to CanonicalAudioOutput(id = AudioOutputIds.WIRED, name = label)
            }
            AudioDeviceInfo.TYPE_BUILTIN_SPEAKER -> {
                2 to CanonicalAudioOutput(
                    id = AudioOutputIds.SPEAKER,
                    name = AudioOutputIds.NAME_SPEAKER,
                )
            }
            AudioDeviceInfo.TYPE_BUILTIN_EARPIECE -> {
                3 to CanonicalAudioOutput(
                    id = AudioOutputIds.EARPIECE,
                    name = AudioOutputIds.NAME_EARPIECE,
                )
            }
            else -> null
        }

        if (mapped != null && !byId.containsKey(mapped.second.id)) {
            byId[mapped.second.id] = mapped
        }
    }

    if (byId.isEmpty()) return emptyList()

    val sorted = byId.values.sortedBy { it.first }.map { it.second }
    return sorted.mapIndexed { index, item ->
        if (index == 0) item.copy(isDefault = true) else item
    }
}

/**
 * Pure JVM-testable mapping from a Twilio `AudioSwitch` device to its canonical ID and label.
 */
internal fun mapAudioSwitchDevice(device: AudioDevice): CanonicalAudioOutput {
    return when (device) {
        is AudioDevice.BluetoothHeadset -> {
            val label = device.name.trim().ifEmpty { AudioOutputIds.NAME_BLUETOOTH }
            CanonicalAudioOutput(id = canonicalBluetoothId(device.name), name = label)
        }
        is AudioDevice.WiredHeadset -> {
            val label = device.name.trim().ifEmpty { AudioOutputIds.NAME_WIRED }
            CanonicalAudioOutput(id = AudioOutputIds.WIRED, name = label)
        }
        is AudioDevice.Speakerphone -> {
            CanonicalAudioOutput(
                id = AudioOutputIds.SPEAKER,
                name = AudioOutputIds.NAME_SPEAKER,
            )
        }
        is AudioDevice.Earpiece -> {
            CanonicalAudioOutput(
                id = AudioOutputIds.EARPIECE,
                name = AudioOutputIds.NAME_EARPIECE,
            )
        }
        else -> {
            CanonicalAudioOutput(
                id = AudioOutputIds.SPEAKER,
                name = device.name.trim().ifEmpty { AudioOutputIds.NAME_SPEAKER },
            )
        }
    }
}

/**
 * Maps `AudioSwitchHandler`'s available + selected devices to canonical outputs and active ID.
 */
internal fun mapAudioSwitchDevicesToCanonical(
    devices: List<AudioDevice>,
    selected: AudioDevice?,
): Pair<List<CanonicalAudioOutput>, String?> {
    val activeId = selected?.let { mapAudioSwitchDevice(it).id }
    val seen = LinkedHashMap<String, CanonicalAudioOutput>()
    for (dev in devices) {
        val mapped = mapAudioSwitchDevice(dev)
        if (!seen.containsKey(mapped.id)) {
            seen[mapped.id] = mapped.copy(isDefault = mapped.id == activeId)
        }
    }
    val list = seen.values.toList()
    val finalList = if (list.isNotEmpty() && list.none { it.isDefault }) {
        list.mapIndexed { idx, item -> if (idx == 0) item.copy(isDefault = true) else item }
    } else {
        list
    }
    return finalList to activeId
}

/**
 * Matches a canonical `deviceId` (`"speaker"`, `"earpiece"`, `"wired"`, `"bluetooth"`, or
 * `"bluetooth:<key>"`) against the currently available `AudioSwitch` devices.
 */
internal fun findAudioSwitchDeviceById(
    devices: List<AudioDevice>,
    deviceId: String?,
): AudioDevice? {
    val normalized = validateAudioOutputId(deviceId) ?: return null
    for (dev in devices) {
        if (mapAudioSwitchDevice(dev).id == normalized) {
            return dev
        }
    }
    if (normalized == AudioOutputIds.BLUETOOTH || normalized.startsWith(AudioOutputIds.BLUETOOTH_PREFIX)) {
        return devices.firstOrNull { it is AudioDevice.BluetoothHeadset }
    }
    return null
}

private fun escapeJsonStr(value: String): String {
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
 * Pure JVM-testable JSON serializer for `Vec<MediaDevice>` returned by `listAudioOutputsJson`.
 */
internal fun serializeAudioOutputsJson(outputs: List<CanonicalAudioOutput>): String {
    if (outputs.isEmpty()) return "[]"
    val sb = StringBuilder(outputs.size * 48)
    sb.append('[')
    outputs.forEachIndexed { idx, item ->
        if (idx > 0) sb.append(',')
        sb.append("{\"id\":")
        sb.append(escapeJsonStr(item.id))
        sb.append(",\"name\":")
        sb.append(escapeJsonStr(item.name))
        sb.append(",\"is_default\":")
        sb.append(item.isDefault)
        sb.append('}')
    }
    sb.append(']')
    return sb.toString()
}

/**
 * Pure JVM-testable serializer for `HostEvent::AudioOutputsChanged`.
 */
internal fun serializeAudioOutputsChangedEvent(
    outputs: List<CanonicalAudioOutput>,
    activeId: String?,
): String {
    val activeField = if (activeId != null) escapeJsonStr(activeId) else "null"
    return "{\"type\":\"audio_outputs_changed\",\"outputs\":${serializeAudioOutputsJson(outputs)},\"active_id\":$activeField}"
}

/**
 * Enumerates and observes Android audio output devices via `AudioManager` WITHOUT ever
 * initializing LiveKit or WebRTC.
 */
class AudioOutputObserver(private val appContext: Context) {

    companion object {
        private const val TAG = "AudioOutputObserver"
    }

    private val mainHandler = Handler(Looper.getMainLooper())

    @Volatile
    private var registered = false

    @Volatile
    private var liveCallActive = false

    private val deviceCallback = object : AudioDeviceCallback() {
        override fun onAudioDevicesAdded(addedDevices: Array<out AudioDeviceInfo>?) {
            if (!liveCallActive) {
                emitOutputsSnapshot()
            }
        }

        override fun onAudioDevicesRemoved(removedDevices: Array<out AudioDeviceInfo>?) {
            if (!liveCallActive) {
                emitOutputsSnapshot()
            }
        }
    }

    /** Marks whether LiveKit's `AudioSwitchHandler` currently owns hot-plug notifications. */
    fun setLiveCallActive(active: Boolean) {
        liveCallActive = active
    }

    fun startObserving() {
        if (registered) return
        val am = appContext.getSystemService(AudioManager::class.java) ?: return
        try {
            am.registerAudioDeviceCallback(deviceCallback, mainHandler)
            registered = true
        } catch (e: RuntimeException) {
            Log.w(TAG, "registerAudioDeviceCallback failed: $e")
        }
    }

    fun stopObserving() {
        if (!registered) return
        val am = appContext.getSystemService(AudioManager::class.java) ?: return
        registered = false
        try {
            am.unregisterAudioDeviceCallback(deviceCallback)
        } catch (e: RuntimeException) {
            Log.w(TAG, "unregisterAudioDeviceCallback failed: $e")
        }
    }

    /**
     * Enumerates available audio outputs via `AudioManager.getDevices(GET_DEVICES_OUTPUTS)`.
     * Never creates or touches LiveKit.
     */
    internal fun listCanonicalOutputs(): List<CanonicalAudioOutput> {
        val am = appContext.getSystemService(AudioManager::class.java) ?: return emptyList()
        val rawDevices = try {
            am.getDevices(AudioManager.GET_DEVICES_OUTPUTS)
        } catch (e: RuntimeException) {
            Log.w(TAG, "getDevices(GET_DEVICES_OUTPUTS) failed: $e")
            return emptyList()
        }
        val descriptors = rawDevices.map { info ->
            AudioDeviceDescriptor(
                type = info.type,
                name = info.productName?.toString().orEmpty(),
                address = info.address.orEmpty(),
            )
        }
        return mapAndroidOutputsToCanonical(descriptors)
    }

    fun listAudioOutputsJson(): String = serializeAudioOutputsJson(listCanonicalOutputs())

    private fun emitOutputsSnapshot() {
        if (!RudisApp.hostInitialized) return
        val outputs = listCanonicalOutputs()
        val activeId = outputs.firstOrNull { it.isDefault }?.id
        val payload = serializeAudioOutputsChangedEvent(outputs, activeId)
            .toByteArray(Charsets.UTF_8)
        NativeBridge.nativeHostEvent(payload)
    }
}
